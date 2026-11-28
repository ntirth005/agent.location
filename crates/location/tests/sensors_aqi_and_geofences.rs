//! Integration tests for passive IMU pothole auto-mapping (2-trip threshold),
//! BreathBudget AQI alternate route scoring, GNSS+IMU tunnel dead reckoning,
//! shadow-route regret ETA calibration, fuel/EV range guard with dwell reset,
//! and approval-gated dynamic ETA geofence webhooks.

use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use location::feeds::{
    AnyGeocoderProvider, AnyTrafficProvider, AnyWeatherAqiProvider, AnyWebEnricher,
    CachedGeocoderService, CachedTrafficService, CachedWeatherAqiService, LazyWebEnrichmentService,
    NoopGeocoder, NoopTrafficProvider, NoopWeatherAqiProvider, OfflineWebEnricher,
    StaticWeatherAqiProvider,
};
use location::types::{
    AlertEventType, AlertResolution, ImuSample, IntentAction, MemoryMutation, MemoryOp, OsmPoi,
    ResolutionAction, SpatialIntent, TelemetryFix, VehicleProfile, haversine_m,
};
use location::{
    AppConfig, EventBufferSink, LocationEngine, MemoryStore, corridor_hash, encode_polyline6,
    lat_lon_to_h3_i64, project_dead_reckoning_fix,
};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::net::TcpListener;

#[derive(Default)]
struct MockValhallaState {
    return_aqi_alternates: Mutex<bool>,
    fixed_route_duration_s: Mutex<Option<f64>>,
    fixed_route_distance_km: Mutex<Option<f64>>,
}

async fn spawn_mock_valhalla() -> (String, Arc<MockValhallaState>) {
    let state = Arc::new(MockValhallaState::default());

    let app = Router::new()
        .route("/status", get(|| async { Json(json!({ "version": "3.5.0" })) }))
        .route(
            "/route",
            post(|State(st): State<Arc<MockValhallaState>>, Json(body): Json<Value>| async move {
                let locs = body["locations"].as_array().cloned().unwrap_or_default();
                let mut pts = Vec::new();
                for loc in &locs {
                    if let (Some(lat), Some(lon)) = (loc["lat"].as_f64(), loc["lon"].as_f64()) {
                        pts.push((lat, lon));
                    }
                }
                let mut dist_km = 0.0;
                for w in pts.windows(2) {
                    dist_km += haversine_m(w[0].0, w[0].1, w[1].0, w[1].1) / 1000.0;
                }
                if let Some(fixed_km) = *st.fixed_route_distance_km.lock().unwrap() {
                    dist_km = fixed_km;
                }
                let time_s = (*st.fixed_route_duration_s.lock().unwrap())
                    .unwrap_or_else(|| (dist_km * 120.0).max(60.0));

                if *st.return_aqi_alternates.lock().unwrap() {
                    // Primary route: faster (10 min = 600 s), runs through polluted highway plume near (19.080, 72.880).
                    let primary_pts = vec![
                        (19.050, 72.875),
                        (19.065, 72.878),
                        (19.080, 72.880),
                        (19.095, 72.882),
                        (19.120, 72.885),
                    ];
                    let primary_shape = encode_polyline6(&primary_pts).unwrap();

                    // Alternate route: slightly slower (12 min = 720 s), swings east through clean parkway near (19.085, 72.945).
                    let alt_pts = vec![
                        (19.050, 72.875),
                        (19.068, 72.935),
                        (19.085, 72.945),
                        (19.105, 72.940),
                        (19.120, 72.885),
                    ];
                    let alt_shape = encode_polyline6(&alt_pts).unwrap();

                    return Json(json!({
                        "trip": {
                            "summary": { "time": 600.0, "length": 8.2 },
                            "legs": [{
                                "shape": primary_shape,
                                "maneuvers": [{ "instruction": "Take Highway North", "length": 8.2 }]
                            }]
                        },
                        "alternates": [{
                            "trip": {
                                "summary": { "time": 720.0, "length": 9.4 },
                                "legs": [{
                                    "shape": alt_shape,
                                    "maneuvers": [{ "instruction": "Take Green Parkway", "length": 9.4 }]
                                }]
                            }
                        }]
                    }));
                }

                let shape = encode_polyline6(&pts).unwrap_or_default();
                Json(json!({
                    "trip": {
                        "summary": { "time": time_s, "length": dist_km },
                        "legs": [{
                            "shape": shape,
                            "maneuvers": [{ "instruction": "Continue along corridor", "length": dist_km }]
                        }]
                    }
                }))
            }),
        )
        .route(
            "/trace_attributes",
            post(|| async {
                Json(json!({
                    "edges": [{
                        "way_id": 551122_u64,
                        "names": ["Coastal Road"],
                        "speed": 45.0
                    }]
                }))
            }),
        )
        .route(
            "/sources_to_targets",
            post(|Json(body): Json<Value>| async move {
                let sources = body["sources"].as_array().cloned().unwrap_or_default();
                let targets = body["targets"].as_array().cloned().unwrap_or_default();
                let mut matrix = Vec::new();
                for s in &sources {
                    let slat = s["lat"].as_f64().unwrap_or(0.0);
                    let slon = s["lon"].as_f64().unwrap_or(0.0);
                    let mut row = Vec::new();
                    for t in &targets {
                        let tlat = t["lat"].as_f64().unwrap_or(0.0);
                        let tlon = t["lon"].as_f64().unwrap_or(0.0);
                        let km = haversine_m(slat, slon, tlat, tlon) / 1000.0;
                        row.push(json!({ "time": km * 120.0, "distance": km }));
                    }
                    matrix.push(row);
                }
                Json(json!({ "sources_to_targets": matrix }))
            }),
        )
        .with_state(Arc::clone(&state));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    (format!("http://{addr}"), state)
}

async fn spawn_mock_webhook() -> (String, Arc<Mutex<Vec<Value>>>) {
    let calls: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route(
            "/hook",
            post(|State(log): State<Arc<Mutex<Vec<Value>>>>, Json(body): Json<Value>| async move {
                log.lock().unwrap().push(body);
                Json(json!({ "ok": true }))
            }),
        )
        .with_state(Arc::clone(&calls));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    (format!("http://{addr}/hook"), calls)
}

fn base_intent(action: IntentAction) -> SpatialIntent {
    SpatialIntent {
        action,
        vehicle: Some(VehicleProfile::TwoWheeler),
        origin: Some("live_gps".to_string()),
        destination: None,
        start_guidance: false,
        stops: vec![],
        via_roads: vec![],
        via_areas: vec![],
        avoid_places: vec![],
        route_prefs: vec![],
        target_distance_km: None,
        category: None,
        query: None,
        radius_m: None,
        limit: None,
        depart_at: None,
        arrive_by: None,
        history_days: None,
        avoid_tags: vec![],
        max_detour_min: None,
        time_budget_min: None,
        aqi_aware: false,
        allow_web_lookup: false,
    }
}

fn build_engine(
    mut cfg: AppConfig,
    valhalla_url: String,
    db_path: std::path::PathBuf,
    weather: AnyWeatherAqiProvider,
) -> (LocationEngine<EventBufferSink>, Arc<EventBufferSink>) {
    cfg.runtime.valhalla_url = valhalla_url;
    cfg.runtime.db_path = db_path.to_string_lossy().to_string();
    let store = MemoryStore::open(&db_path).unwrap();
    let sink = Arc::new(EventBufferSink::new(100));

    let traffic_svc = Arc::new(CachedTrafficService::new(
        AnyTrafficProvider::Noop(NoopTrafficProvider),
        120,
    ));
    let weather_svc = Arc::new(CachedWeatherAqiService::new(
        weather,
        cfg.feeds.rain_flood_threshold_mm_hr,
    ));
    let enrich_svc = Arc::new(LazyWebEnrichmentService::new(
        AnyWebEnricher::Offline(OfflineWebEnricher),
        7,
        2500,
    ));
    let geocoder_svc = Arc::new(CachedGeocoderService::new(
        AnyGeocoderProvider::Noop(NoopGeocoder),
        30,
        2000,
    ));

    let engine = LocationEngine::new_with_feeds(
        cfg,
        store,
        Arc::clone(&sink),
        traffic_svc,
        weather_svc,
        enrich_svc,
        geocoder_svc,
    );
    (engine, sink)
}

#[tokio::test]
async fn test_pothole_two_trip_threshold() {
    let dir = tempdir().unwrap();
    let (valhalla_url, _) = spawn_mock_valhalla().await;
    let mut cfg = AppConfig::default();
    cfg.feeds.weather_aqi_enabled = false;

    let (engine, _sink) = build_engine(
        cfg,
        valhalla_url,
        dir.path().join("pothole.db"),
        AnyWeatherAqiProvider::Noop(NoopWeatherAqiProvider),
    );

    let pothole_lat = 19.0825;
    let pothole_lon = 72.8812;
    let t0: i64 = 1_795_700_000_000;

    // Trip 1: moving with two severe Z-axis spikes (>2.2g, >4 m/s) in the SAME H3 Res 10 cell.
    // Must NOT persist rough_surface yet because both hits occurred in a single trip.
    engine.ingest_telemetry(TelemetryFix {
        device_id: "phone-1".to_string(),
        ts_unix_ms: t0,
        lat: pothole_lat - 0.0005,
        lon: pothole_lon,
        accuracy_m: 6.0,
        speed_mps: 8.5,
        heading_deg: 0.0,
        vehicle_hint: Some(VehicleProfile::TwoWheeler),
        imu: Some(ImuSample {
            accel_z_peak_g: 1.4,
            gyro_z_dps: 0.0,
        }),
    })
    .await
    .unwrap();
    engine.ingest_telemetry(TelemetryFix {
        device_id: "phone-1".to_string(),
        ts_unix_ms: t0 + 2_000,
        lat: pothole_lat,
        lon: pothole_lon,
        accuracy_m: 6.0,
        speed_mps: 8.0,
        heading_deg: 0.0,
        vehicle_hint: Some(VehicleProfile::TwoWheeler),
        imu: Some(ImuSample {
            accel_z_peak_g: 2.6,
            gyro_z_dps: 1.0,
        }),
    })
    .await
    .unwrap();
    engine.ingest_telemetry(TelemetryFix {
        device_id: "phone-1".to_string(),
        ts_unix_ms: t0 + 4_000,
        lat: pothole_lat,
        lon: pothole_lon,
        accuracy_m: 6.0,
        speed_mps: 7.8,
        heading_deg: 0.0,
        vehicle_hint: Some(VehicleProfile::TwoWheeler),
        imu: Some(ImuSample {
            accel_z_peak_g: 2.9,
            gyro_z_dps: 0.5,
        }),
    })
    .await
    .unwrap();
    engine.flush_radar().await;

    let overlay_after_trip1 = engine.memory().list_overlay().await.unwrap();
    assert!(
        !overlay_after_trip1
            .iter()
            .any(|e| e.rule_type == "rough_surface"),
        "single trip must never auto-persist rough_surface even with multiple spikes"
    );

    // Close Trip 1 (> 90 s stationary at 0 m/s).
    engine.ingest_telemetry(TelemetryFix {
        device_id: "phone-1".to_string(),
        ts_unix_ms: t0 + 20_000,
        lat: pothole_lat + 0.0020,
        lon: pothole_lon,
        accuracy_m: 5.0,
        speed_mps: 0.0,
        heading_deg: 0.0,
        vehicle_hint: Some(VehicleProfile::TwoWheeler),
        imu: None,
    })
    .await
    .unwrap();
    engine.ingest_telemetry(TelemetryFix {
        device_id: "phone-1".to_string(),
        ts_unix_ms: t0 + 125_000,
        lat: pothole_lat + 0.0020,
        lon: pothole_lon,
        accuracy_m: 5.0,
        speed_mps: 0.0,
        heading_deg: 0.0,
        vehicle_hint: Some(VehicleProfile::TwoWheeler),
        imu: None,
    })
    .await
    .unwrap();
    engine.flush_radar().await;

    // Trip 2: first send a low-speed spike (speed_mps <= 4.0) — must be ignored.
    let t2 = t0 + 200_000;
    engine.ingest_telemetry(TelemetryFix {
        device_id: "phone-1".to_string(),
        ts_unix_ms: t2,
        lat: pothole_lat,
        lon: pothole_lon,
        accuracy_m: 6.0,
        speed_mps: 3.0,
        heading_deg: 0.0,
        vehicle_hint: Some(VehicleProfile::TwoWheeler),
        imu: Some(ImuSample {
            accel_z_peak_g: 2.8,
            gyro_z_dps: 0.0,
        }),
    })
    .await
    .unwrap();
    engine.flush_radar().await;
    let overlay_after_slow = engine.memory().list_overlay().await.unwrap();
    assert!(
        !overlay_after_slow
            .iter()
            .any(|e| e.rule_type == "rough_surface"),
        "low-speed spike (<= 4 m/s) must not trigger pothole mapping"
    );

    // Now hit the same H3 Res 10 cell at > 4 m/s with > 2.2g on Trip 2 -> auto-maps rough_surface!
    engine.ingest_telemetry(TelemetryFix {
        device_id: "phone-1".to_string(),
        ts_unix_ms: t2 + 5_000,
        lat: pothole_lat,
        lon: pothole_lon,
        accuracy_m: 6.0,
        speed_mps: 7.5,
        heading_deg: 0.0,
        vehicle_hint: Some(VehicleProfile::TwoWheeler),
        imu: Some(ImuSample {
            accel_z_peak_g: 2.5,
            gyro_z_dps: 0.0,
        }),
    })
    .await
    .unwrap();
    engine.flush_radar().await;

    let overlay_after_trip2 = engine.memory().list_overlay().await.unwrap();
    let pothole = overlay_after_trip2
        .iter()
        .find(|e| e.rule_type == "rough_surface")
        .expect("2nd distinct trip IMU Z-spike must auto-persist rough_surface");
    assert!(
        pothole.tags.iter().any(|t| t == "pothole_severe"),
        "expected pothole_severe tag, got {:?}",
        pothole.tags
    );
}

#[tokio::test]
async fn test_breath_budget_aqi_route_selection() {
    let dir = tempdir().unwrap();
    let (valhalla_url, mock_state) = spawn_mock_valhalla().await;
    *mock_state.return_aqi_alternates.lock().unwrap() = true;

    let mut cfg = AppConfig::default();
    cfg.feeds.weather_aqi_enabled = true;
    cfg.feeds.aqi_exposure_lambda = 0.008;

    // Default clean air (PM2.5 = 15), with a heavy highway pollution plume (PM2.5 = 250) covering the primary corridor.
    let weather_provider = AnyWeatherAqiProvider::Static(
        StaticWeatherAqiProvider::new(0.0, 15.0).with_aqi_zones(vec![
            (19.080, 72.880, 3_500.0, 250.0),
        ]),
    );

    let (engine, _sink) = build_engine(
        cfg,
        valhalla_url,
        dir.path().join("aqi.db"),
        weather_provider,
    );

    // 1. With aqi_aware = false -> selects faster primary 10-min highway route.
    let mut fast_intent = base_intent(IntentAction::Route);
    fast_intent.origin = Some("19.050,72.875".to_string());
    fast_intent.destination = Some("19.120,72.885".to_string());
    fast_intent.aqi_aware = false;

    let fast_res = engine.execute(fast_intent).await.unwrap();
    assert!(
        (fast_res.total_duration_min - 10.0).abs() < 0.2,
        "non-AQI route should choose faster 10 min primary, got {}",
        fast_res.total_duration_min
    );

    // 2. With aqi_aware = true -> BreathBudget J(r) = T(r) + lambda * sum(PM2.5 * dt) picks cleaner 12-min alternate.
    let mut clean_intent = base_intent(IntentAction::Route);
    clean_intent.origin = Some("19.050,72.875".to_string());
    clean_intent.destination = Some("19.120,72.885".to_string());
    clean_intent.aqi_aware = true;

    let clean_res = engine.execute(clean_intent).await.unwrap();
    assert!(
        (clean_res.total_duration_min - 12.0).abs() < 0.2,
        "AQI-aware BreathBudget should select 12 min cleaner alternate, got {}",
        clean_res.total_duration_min
    );
    assert!(
        clean_res.summary.to_lowercase().contains("cleaner-air"),
        "expected cleaner-air rationale in summary, got: {}",
        clean_res.summary
    );
}

#[tokio::test]
async fn test_gnss_imu_tunnel_dead_reckoning() {
    let dir = tempdir().unwrap();
    let (valhalla_url, _) = spawn_mock_valhalla().await;
    let mut cfg = AppConfig::default();
    cfg.feeds.weather_aqi_enabled = false;

    let (engine, _sink) = build_engine(
        cfg,
        valhalla_url,
        dir.path().join("dead_reckon.db"),
        AnyWeatherAqiProvider::Noop(NoopWeatherAqiProvider),
    );

    let t0: i64 = 1_795_710_000_000;
    let last_fix = TelemetryFix {
        device_id: "phone-1".to_string(),
        ts_unix_ms: t0,
        lat: 19.0700,
        lon: 72.8777,
        accuracy_m: 6.0,
        speed_mps: 15.0,
        heading_deg: 0.0,
        vehicle_hint: Some(VehicleProfile::Car),
        imu: Some(ImuSample {
            accel_z_peak_g: 1.0,
            gyro_z_dps: 2.0,
        }),
    };

    // Dropout < 3 s and > 45 s must return None.
    assert!(project_dead_reckoning_fix(&last_fix, t0 + 2_000, None).is_none());
    assert!(project_dead_reckoning_fix(&last_fix, t0 + 46_000, None).is_none());

    // Stationary fix must return None.
    let mut stopped_fix = last_fix.clone();
    stopped_fix.speed_mps = 0.4;
    assert!(project_dead_reckoning_fix(&stopped_fix, t0 + 10_000, None).is_none());

    // Free-roam projection: 10 s at 15 m/s = 150 m along heading 0 + 2.0*10 = 20 deg.
    let free_proj = project_dead_reckoning_fix(&last_fix, t0 + 10_000, None).unwrap();
    assert!((free_proj.heading_deg - 20.0).abs() < 0.5);
    let moved_m = haversine_m(last_fix.lat, last_fix.lon, free_proj.lat, free_proj.lon);
    assert!(
        (moved_m - 150.0).abs() < 5.0,
        "expected ~150 m free-roam dead reckoning, got {moved_m:.1} m"
    );

    // Active guided polyline tunnel bend: 100 m north then 300 m east.
    let tunnel_poly = vec![
        (19.0700, 72.8777),
        (19.0709, 72.8777), // ~100 m north
        (19.0709, 72.8806), // ~305 m east
    ];
    let guided_proj =
        project_dead_reckoning_fix(&last_fix, t0 + 15_000, Some(&tunnel_poly)).unwrap();
    // 15 s * 15 m/s = 225 m -> 100 m north, then ~125 m east along the second segment.
    assert!(
        guided_proj.lon > 72.8785 && (guided_proj.lat - 19.0709).abs() < 0.0002,
        "expected guided tunnel dead reckoning around bend, got ({}, {})",
        guided_proj.lat,
        guided_proj.lon
    );
    assert!(
        (guided_proj.heading_deg - 90.0).abs() < 5.0,
        "heading should follow eastbound tunnel segment, got {}",
        guided_proj.heading_deg
    );

    // Verify ambient_snapshot_at applies dead reckoning seamlessly during tunnel dropout.
    engine.update_live_gps(last_fix.clone());
    let snap = engine.ambient_snapshot_at(t0 + 10_000).await;
    let snap_moved_m = haversine_m(
        last_fix.lat,
        last_fix.lon,
        snap.lat.unwrap(),
        snap.lon.unwrap(),
    );
    assert!(
        (snap_moved_m - 150.0).abs() < 5.0,
        "ambient_snapshot_at should seamlessly reflect dead-reckoned position (moved {snap_moved_m:.1} m)"
    );
}

#[tokio::test]
async fn test_shadow_route_regret_eta_calibration() {
    let dir = tempdir().unwrap();
    let (valhalla_url, mock_state) = spawn_mock_valhalla().await;
    // Baseline Valhalla prediction: 600 s (10 min).
    *mock_state.fixed_route_duration_s.lock().unwrap() = Some(600.0);

    let mut cfg = AppConfig::default();
    cfg.feeds.weather_aqi_enabled = false;
    let (engine, _sink) = build_engine(
        cfg,
        valhalla_url,
        dir.path().join("regret.db"),
        AnyWeatherAqiProvider::Noop(NoopWeatherAqiProvider),
    );

    let origin = (19.0600, 72.8700);
    let dest = (19.0900, 72.8900);

    // Start guided route so Radar records predicted_s = 600 s.
    let mut route_intent = base_intent(IntentAction::Route);
    route_intent.origin = Some(format!("{},{}", origin.0, origin.1));
    route_intent.destination = Some(format!("{},{}", dest.0, dest.1));
    route_intent.start_guidance = true;
    let initial = engine.execute(route_intent).await.unwrap();
    assert!((initial.total_duration_min - 10.0).abs() < 0.2);

    // Simulate actual trip taking 900 s (15 min -> 1.5x predicted), then closing at destination.
    let t0: i64 = 1_795_720_000_000;
    engine.ingest_telemetry(TelemetryFix {
        device_id: "phone-1".to_string(),
        ts_unix_ms: t0,
        lat: origin.0,
        lon: origin.1,
        accuracy_m: 6.0,
        speed_mps: 9.0,
        heading_deg: 30.0,
        vehicle_hint: Some(VehicleProfile::TwoWheeler),
        imu: None,
    })
    .await
    .unwrap();
    engine.ingest_telemetry(TelemetryFix {
        device_id: "phone-1".to_string(),
        ts_unix_ms: t0 + 800_000,
        lat: dest.0,
        lon: dest.1,
        accuracy_m: 6.0,
        speed_mps: 0.0,
        heading_deg: 30.0,
        vehicle_hint: Some(VehicleProfile::TwoWheeler),
        imu: None,
    })
    .await
    .unwrap();
    // Cross the 90 s stationary dwell threshold at t0 + 900_000 ms (actual duration = 900 s).
    engine.ingest_telemetry(TelemetryFix {
        device_id: "phone-1".to_string(),
        ts_unix_ms: t0 + 900_000,
        lat: dest.0,
        lon: dest.1,
        accuracy_m: 6.0,
        speed_mps: 0.0,
        heading_deg: 30.0,
        vehicle_hint: Some(VehicleProfile::TwoWheeler),
        imu: None,
    })
    .await
    .unwrap();
    engine.flush_radar().await;

    let chash = corridor_hash(origin.0, origin.1, dest.0, dest.1);
    let ratio = engine
        .memory()
        .average_regret_ratio("two_wheeler", &chash)
        .await
        .unwrap();
    assert!(
        (ratio - 1.5).abs() < 0.05,
        "expected regret ratio ~1.5 recorded in regret_log, got {ratio:.3}"
    );

    // Subsequent ETA query on same corridor must calibrate upward (~15 min instead of 10 min).
    let mut eta_intent = base_intent(IntentAction::Eta);
    eta_intent.origin = Some(format!("{},{}", origin.0, origin.1));
    eta_intent.destination = Some(format!("{},{}", dest.0, dest.1));
    let calibrated = engine.execute(eta_intent).await.unwrap();
    assert!(
        calibrated.total_duration_min > 14.0 && calibrated.total_duration_min < 16.0,
        "expected regret-calibrated ETA near 15 min, got {}",
        calibrated.total_duration_min
    );
}

#[tokio::test]
async fn test_fuel_ev_range_guard_and_dwell_reset() {
    let dir = tempdir().unwrap();
    let (valhalla_url, mock_state) = spawn_mock_valhalla().await;
    *mock_state.fixed_route_distance_km.lock().unwrap() = Some(15.0);

    let mut cfg = AppConfig::default();
    cfg.feeds.weather_aqi_enabled = false;
    cfg.radar.fuel_range_km = 250.0;
    cfg.radar.fuel_reserve_km = 40.0;

    let (engine, _sink) = build_engine(
        cfg,
        valhalla_url,
        dir.path().join("fuel.db"),
        AnyWeatherAqiProvider::Noop(NoopWeatherAqiProvider),
    );

    // Simulate having already ridden 220 km (30 km remaining; 15 km trip leaves 15 km < 40 km reserve).
    engine.set_distance_since_refuel_km(220.0);

    let mut route_intent = base_intent(IntentAction::Route);
    route_intent.origin = Some("19.070,72.877".to_string());
    route_intent.destination = Some("19.120,72.880".to_string());

    let low_fuel_res = engine.execute(route_intent.clone()).await.unwrap();
    assert!(
        low_fuel_res.range_warning.is_some(),
        "expected range_warning when remaining range minus route drops below reserve"
    );

    // Seed a fuel station POI at (19.0800, 72.8777) in osm_pois.
    let station_lat = 19.0800;
    let station_lon = 72.8777;
    let (station_h3_9, station_h3_10) = lat_lon_to_h3_i64(station_lat, station_lon).unwrap();
    engine
        .memory()
        .bulk_upsert_pois(vec![OsmPoi {
            osm_id: "node/909090".to_string(),
            name: "HP Petrol Pump".to_string(),
            category: "fuel".to_string(),
            lat: station_lat,
            lon: station_lon,
            h3_res9: station_h3_9,
            h3_res10: station_h3_10,
            raw_tags_json: r#"{"amenity":"fuel","opening_hours":"24/7"}"#.to_string(),
        }])
        .await
        .unwrap();

    // Dwell stationary at the fuel station for > 3 minutes (> 180_000 ms).
    let t0: i64 = 1_795_730_000_000;
    engine.ingest_telemetry(TelemetryFix {
        device_id: "phone-1".to_string(),
        ts_unix_ms: t0,
        lat: station_lat,
        lon: station_lon,
        accuracy_m: 5.0,
        speed_mps: 0.0,
        heading_deg: 0.0,
        vehicle_hint: Some(VehicleProfile::TwoWheeler),
        imu: None,
    })
    .await
    .unwrap();
    engine.ingest_telemetry(TelemetryFix {
        device_id: "phone-1".to_string(),
        ts_unix_ms: t0 + 210_000,
        lat: station_lat,
        lon: station_lon,
        accuracy_m: 5.0,
        speed_mps: 0.0,
        heading_deg: 0.0,
        vehicle_hint: Some(VehicleProfile::TwoWheeler),
        imu: None,
    })
    .await
    .unwrap();
    engine.flush_radar().await;

    assert!(
        engine.distance_since_refuel_km() < 1e-6,
        "expected distance_since_refuel_km to reset to 0 after >3 min fuel station dwell, got {}",
        engine.distance_since_refuel_km()
    );

    // Subsequent route must have no range warning.
    let refueled_res = engine.execute(route_intent).await.unwrap();
    assert!(
        refueled_res.range_warning.is_none(),
        "expected no range_warning after refuel dwell reset, got {:?}",
        refueled_res.range_warning
    );
}

#[tokio::test]
async fn test_dynamic_eta_geofence_approval_gated_webhook() {
    let dir = tempdir().unwrap();
    let (valhalla_url, _) = spawn_mock_valhalla().await;
    let (webhook_url, webhook_calls) = spawn_mock_webhook().await;

    let mut cfg = AppConfig::default();
    cfg.feeds.weather_aqi_enabled = false;
    cfg.events.webhook_url = webhook_url;

    let (engine, sink) = build_engine(
        cfg,
        valhalla_url,
        dir.path().join("geofence.db"),
        AnyWeatherAqiProvider::Noop(NoopWeatherAqiProvider),
    );

    // Register dynamic ETA geofence for Home (ETA <= 10 min, min speed >= 10 kph).
    let home_lat = 19.0900;
    let home_lon = 72.8800;
    let add_res = engine
        .mutate_memory(
            MemoryMutation {
                op: MemoryOp::SetGeofence,
                target: Some("Home".to_string()),
                rule_type: None,
                osm_id: None,
                lat: Some(home_lat),
                lon: Some(home_lon),
                polygon: None,
                note: None,
                tags: vec![],
                valid_hours: None,
                weight_delta: None,
                eta_threshold_min: Some(10),
                min_speed_kph: Some(10.0),
                webhook_action: Some("turn_on_ac".to_string()),
            },
            true,
        )
        .await
        .unwrap();
    assert!(add_res.ok);

    let t0: i64 = 1_795_740_000_000;
    // 1. Enter MovingFreeRoam (>= 30 s sustained movement) just outside the 10-min ETA radius (~5.56 km -> ~11.1 min).
    assert!(
        engine
            .ingest_telemetry(TelemetryFix {
                device_id: "phone-1".to_string(),
                ts_unix_ms: t0,
                lat: 19.0400,
                lon: 72.8800,
                accuracy_m: 6.0,
                speed_mps: 10.0,
                heading_deg: 0.0,
                vehicle_hint: Some(VehicleProfile::Car),
                imu: None,
            })
            .await
            .unwrap()
    );
    assert!(
        engine
            .ingest_telemetry(TelemetryFix {
                device_id: "phone-1".to_string(),
                ts_unix_ms: t0 + 35_000,
                lat: 19.0430,
                lon: 72.8800,
                accuracy_m: 6.0,
                speed_mps: 10.0,
                heading_deg: 0.0,
                vehicle_hint: Some(VehicleProfile::Car),
                imu: None,
            })
            .await
            .unwrap()
    );
    engine.flush_radar().await;
    assert!(
        sink.list().is_empty(),
        "fix outside eta_threshold_min must not fire geofence"
    );

    // 2. Drive inside the 10-min radius (~4.22 km -> ETA ~8.4 min <= 10 min) but crawling below min_speed_kph (~6.5 kph < 10 kph).
    assert!(
        engine
            .ingest_telemetry(TelemetryFix {
                device_id: "phone-1".to_string(),
                ts_unix_ms: t0 + 135_000,
                lat: 19.0520,
                lon: 72.8800,
                accuracy_m: 6.0,
                speed_mps: 1.8,
                heading_deg: 0.0,
                vehicle_hint: Some(VehicleProfile::Car),
                imu: None,
            })
            .await
            .unwrap()
    );
    engine.flush_radar().await;
    assert!(
        sink.list().is_empty(),
        "slow fix below min_speed_kph must not fire geofence"
    );

    // 3. Moving fix (~36 kph) ~4.1 km south of Home -> mock Valhalla ETA ~8.2 min <= 10 min.
    assert!(
        engine
            .ingest_telemetry(TelemetryFix {
                device_id: "phone-1".to_string(),
                ts_unix_ms: t0 + 145_000,
                lat: 19.0530,
                lon: 72.8800,
                accuracy_m: 6.0,
                speed_mps: 10.0,
                heading_deg: 0.0,
                vehicle_hint: Some(VehicleProfile::Car),
                imu: None,
            })
            .await
            .unwrap()
    );
    engine.flush_radar().await;

    let alerts = sink.list();
    assert_eq!(alerts.len(), 1, "expected exactly 1 GEOFENCE_ACTION alert");
    let alert = &alerts[0].alert;
    assert_eq!(alert.event, AlertEventType::GeofenceAction);
    assert!(alert.requires_action);
    assert_eq!(alert.payload["webhook_action"], "turn_on_ac");
    assert_eq!(
        webhook_calls.lock().unwrap().len(),
        0,
        "geofence webhook MUST NOT execute before user approval"
    );

    // 4. Second moving fix 30 s later -> 1-hour cooldown prevents duplicate alert.
    assert!(
        engine
            .ingest_telemetry(TelemetryFix {
                device_id: "phone-1".to_string(),
                ts_unix_ms: t0 + 175_000,
                lat: 19.0560,
                lon: 72.8800,
                accuracy_m: 6.0,
                speed_mps: 10.0,
                heading_deg: 0.0,
                vehicle_hint: Some(VehicleProfile::Car),
                imu: None,
            })
            .await
            .unwrap()
    );
    engine.flush_radar().await;
    assert_eq!(
        sink.list().len(),
        1,
        "1-hour cooldown must prevent duplicate geofence alert"
    );

    // 5. Approve alert -> webhook executes exactly once with turn_on_ac payload.
    let approve_res = engine
        .resolve_alert(AlertResolution {
            alert_id: alert.alert_id.clone(),
            outcome: ResolutionAction::Approved,
            user_text: None,
        })
        .await
        .unwrap();
    assert!(approve_res.ok);
    {
        let calls = webhook_calls.lock().unwrap();
        assert_eq!(calls.len(), 1, "expected webhook POST after user approval");
        assert_eq!(calls[0]["webhook_action"], "turn_on_ac");
        assert_eq!(calls[0]["approved"], true);
    }

    // 6. Add a second geofence rule, trigger it, reject it -> webhook MUST NOT be called.
    engine
        .mutate_memory(
            MemoryMutation {
                op: MemoryOp::SetGeofence,
                target: Some("Garage".to_string()),
                rule_type: None,
                osm_id: None,
                lat: Some(19.0920),
                lon: Some(72.8800),
                polygon: None,
                note: None,
                tags: vec![],
                valid_hours: None,
                weight_delta: None,
                eta_threshold_min: Some(10),
                min_speed_kph: Some(10.0),
                webhook_action: Some("open_gate".to_string()),
            },
            true,
        )
        .await
        .unwrap();

    assert!(
        engine
            .ingest_telemetry(TelemetryFix {
                device_id: "phone-1".to_string(),
                ts_unix_ms: t0 + 185_000,
                lat: 19.0570,
                lon: 72.8800,
                accuracy_m: 6.0,
                speed_mps: 10.0,
                heading_deg: 0.0,
                vehicle_hint: Some(VehicleProfile::Car),
                imu: None,
            })
            .await
            .unwrap()
    );
    engine.flush_radar().await;

    let gate_alert = sink
        .list()
        .into_iter()
        .map(|b| b.alert)
        .find(|a| a.payload["webhook_action"] == "open_gate")
        .expect("expected open_gate GEOFENCE_ACTION alert");

    let reject_res = engine
        .resolve_alert(AlertResolution {
            alert_id: gate_alert.alert_id,
            outcome: ResolutionAction::Rejected,
            user_text: None,
        })
        .await
        .unwrap();
    assert!(reject_res.ok);
    assert_eq!(
        webhook_calls.lock().unwrap().len(),
        1,
        "rejected geofence alert must never invoke webhook"
    );
}
