//! Integration tests for the Lookahead Radar actor, weather/rain auto-exclusion,
//! single-fire corridor watch alerts with stale withdrawal, route splicing on approval,
//! Bayesian habit destination inference, automatic last-parked & trip logging,
//! OSM opening_hours & lazy web enrichment, lazy geocoder caching, EWMA speed learning,
//! and Tier 1 traffic closure hazard alerts.

use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Datelike, NaiveDate, Timelike, Utc};
use h3o::{LatLng, Resolution};
use location::feeds::{
    AnyGeocoderProvider, AnyTrafficProvider, AnyWeatherAqiProvider, AnyWebEnricher,
    CachedGeocoderService, CachedTrafficService, CachedWeatherAqiService, CorridorTrafficReport,
    EnrichedPoiMeta, GeocodedPlace, LazyWebEnrichmentService, NoopGeocoder, NoopTrafficProvider,
    NoopWeatherAqiProvider, OfflineWebEnricher, StaticGeocoder, StaticTrafficProvider,
    StaticWeatherAqiProvider, StaticWebEnricher, TrafficClosure, parse_osm_opening_hours_is_open,
};
use location::types::{
    AlertEventType, AlertResolution, HabitTrip, IntentAction, MemoryMutation, MemoryOp, OsmPoi,
    ResolutionAction, SpatialIntent, TelemetryFix, VehicleProfile, WatchCommand, WatchOp,
    haversine_m,
};
use location::{
    AlertStatus, AppConfig, EventBufferSink, LocationEngine, MemoryStore, encode_polyline6,
    lat_lon_to_h3_i64, lat_lon_to_h3_res8_i64,
};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::net::TcpListener;

#[derive(Default)]
struct MockValhallaState {
    last_route_request: Mutex<Option<Value>>,
    trace_calls: Mutex<usize>,
}

async fn spawn_mock_valhalla() -> (String, Arc<MockValhallaState>) {
    let state = Arc::new(MockValhallaState::default());

    let app = Router::new()
        .route("/status", get(|| async { Json(json!({ "version": "3.5.0" })) }))
        .route(
            "/route",
            post(|State(st): State<Arc<MockValhallaState>>, Json(body): Json<Value>| async move {
                *st.last_route_request.lock().unwrap() = Some(body.clone());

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
                let time_s = (dist_km * 120.0).max(60.0);
                let shape = encode_polyline6(&pts).unwrap_or_default();

                Json(json!({
                    "trip": {
                        "summary": { "time": time_s, "length": dist_km },
                        "legs": [{
                            "shape": shape,
                            "maneuvers": [
                                { "instruction": "Continue north on Link Road", "length": dist_km }
                            ]
                        }]
                    }
                }))
            }),
        )
        .route(
            "/trace_attributes",
            post(|State(st): State<Arc<MockValhallaState>>, Json(_body): Json<Value>| async move {
                *st.trace_calls.lock().unwrap() += 1;
                Json(json!({
                    "edges": [{
                        "way_id": 990042_u64,
                        "names": ["Link Road"],
                        "speed": 40.0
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

fn build_engine_with_feeds(
    valhalla_url: String,
    db_path: std::path::PathBuf,
    traffic: AnyTrafficProvider,
    weather: AnyWeatherAqiProvider,
    enricher: AnyWebEnricher,
    geocoder: AnyGeocoderProvider,
) -> (LocationEngine<EventBufferSink>, Arc<EventBufferSink>) {
    let mut cfg = AppConfig::default();
    cfg.runtime.valhalla_url = valhalla_url;
    cfg.runtime.db_path = db_path.to_string_lossy().to_string();
    cfg.feeds.weather_aqi_enabled = false;
    let store = MemoryStore::open(&db_path).unwrap();
    let sink = Arc::new(EventBufferSink::new(100));

    let traffic_svc = Arc::new(CachedTrafficService::new(traffic, 120));
    let weather_svc = Arc::new(CachedWeatherAqiService::new(weather, 10.0));
    let enrich_svc = Arc::new(LazyWebEnrichmentService::new(enricher, 30, 500));
    let geo_svc = Arc::new(CachedGeocoderService::new(geocoder, 30, 500));

    let engine = LocationEngine::new_with_feeds(
        cfg,
        store,
        Arc::clone(&sink),
        traffic_svc,
        weather_svc,
        enrich_svc,
        geo_svc,
    );
    (engine, sink)
}

/// Verifies heavy rainfall from the weather provider automatically activates rain-hazard exclusions
/// and injects `waterlogged_rain` rules into Valhalla `exclude_locations` without manual overrides.
#[tokio::test]
async fn test_rain_hazard_auto_exclusion() {
    let (valhalla_url, mock_state) = spawn_mock_valhalla().await;
    let dir = tempdir().unwrap();
    let (engine, _) = build_engine_with_feeds(
        valhalla_url,
        dir.path().join("rain.db"),
        AnyTrafficProvider::Noop(NoopTrafficProvider),
        AnyWeatherAqiProvider::Static(StaticWeatherAqiProvider::new(15.2, 22.0)),
        AnyWebEnricher::Offline(OfflineWebEnricher),
        AnyGeocoderProvider::Noop(NoopGeocoder),
    );

    engine.update_live_gps(TelemetryFix {
        device_id: "phone".to_string(),
        ts_unix_ms: 1_795_678_900_000,
        lat: 19.0760,
        lon: 72.8777,
        accuracy_m: 6.0,
        speed_mps: 8.0,
        heading_deg: 0.0,
        vehicle_hint: Some(VehicleProfile::TwoWheeler),
        imu: None,
    });

    engine
        .mutate_memory(
            MemoryMutation {
                op: MemoryOp::AddAvoidRule,
                target: Some("Milan Subway".to_string()),
                rule_type: Some("avoid_point".to_string()),
                osm_id: None,
                lat: Some(19.0920),
                lon: Some(72.8750),
                polygon: None,
                note: Some("Floods during monsoon downpour".to_string()),
                tags: vec!["waterlogged_rain".to_string()],
                valid_hours: None,
                weight_delta: Some(-100.0),
                eta_threshold_min: None,
                min_speed_kph: None,
                webhook_action: None,
            },
            true,
        )
        .await
        .unwrap();

    let mut intent = base_intent(IntentAction::Route);
    intent.destination = Some("19.1136,72.8697".to_string());
    let res = engine.execute(intent).await.unwrap();

    assert!(res.ok);
    assert!(
        res.hazards_avoided
            .iter()
            .any(|h| h.contains("Milan Subway")),
        "expected Milan Subway in hazards_avoided, got {:?}",
        res.hazards_avoided
    );
    let req = mock_state.last_route_request.lock().unwrap().clone().unwrap();
    let excludes = req["exclude_locations"].as_array().unwrap();
    assert_eq!(excludes.len(), 1);
    assert!((excludes[0]["lat"].as_f64().unwrap() - 19.0920).abs() < 1e-4);
    assert!(engine.ambient_snapshot().await.rain_hazard_active);
}

/// Verifies replaying a synthetic GPS trace approaching and passing a watched supermarket emits
/// `CORRIDOR_MATCH` exactly once (deterministic UUIDv5) and automatically withdraws it (`passed_poi`)
/// once the user travels more than 200 m past the shop.
#[tokio::test]
async fn test_corridor_watch_single_fire_and_withdraw() {
    let (valhalla_url, _) = spawn_mock_valhalla().await;
    let dir = tempdir().unwrap();
    let (engine, sink) = build_engine_with_feeds(
        valhalla_url,
        dir.path().join("radar_watch.db"),
        AnyTrafficProvider::Noop(NoopTrafficProvider),
        AnyWeatherAqiProvider::Noop(NoopWeatherAqiProvider),
        AnyWebEnricher::Offline(OfflineWebEnricher),
        AnyGeocoderProvider::Noop(NoopGeocoder),
    );

    // Seed a supermarket right along Link Road at (19.0880, 72.8777)
    let (r9, r10) = lat_lon_to_h3_i64(19.0880, 72.8777).unwrap();
    engine
        .memory()
        .bulk_upsert_pois(vec![OsmPoi {
            osm_id: "node:reliance_link".to_string(),
            name: "Reliance Fresh".to_string(),
            category: "supermarket".to_string(),
            raw_tags_json: r#"{"opening_hours":"24/7"}"#.to_string(),
            lat: 19.0880,
            lon: 72.8777,
            h3_res9: r9,
            h3_res10: r10,
        }])
        .await
        .unwrap();

    // Register a decoupled grocery watch
    engine
        .sync_watch(WatchCommand {
            op: WatchOp::Set,
            watch_id: Some("watch:grocery".to_string()),
            owner_module: Some("grocery".to_string()),
            categories: vec!["supermarket".to_string()],
            max_detour_m: Some(250),
            ttl_s: None,
        })
        .await
        .unwrap();

    // Replay synthetic trace from tests/fixtures/sample_trace.json
    let trace_raw = include_str!("fixtures/sample_trace.json");
    let fixes: Vec<TelemetryFix> = serde_json::from_str(trace_raw).unwrap();
    assert!(fixes.len() >= 8);

    for fix in fixes {
        let accepted = engine.ingest_telemetry(fix).await.unwrap();
        assert!(accepted, "all fixture fixes should pass quality filters");
    }
    engine.flush_radar().await;

    let corridor_events: Vec<_> = sink
        .list()
        .into_iter()
        .filter(|e| e.alert.event == AlertEventType::CorridorMatch)
        .collect();
    assert_eq!(
        corridor_events.len(),
        1,
        "CORRIDOR_MATCH must fire exactly once per POI per trip"
    );
    assert_eq!(corridor_events[0].alert.subject_id, "watch:grocery");
    assert_eq!(
        corridor_events[0].alert.payload["poi_id"],
        "node:reliance_link"
    );
    assert_eq!(
        corridor_events[0].status,
        AlertStatus::Withdrawn,
        "alert must be automatically withdrawn once >200 m past POI"
    );
    assert_eq!(
        corridor_events[0].withdraw_reason.as_deref(),
        Some("passed_poi")
    );
    // Deterministic UUIDv5 format verification
    assert!(uuid::Uuid::parse_str(&corridor_events[0].alert.alert_id).is_ok());
}

/// Verifies approving a pending `CORRIDOR_MATCH` splices the POI into the active guided Valhalla
/// route immediately, and rejecting a `CORRIDOR_MATCH` suppresses that POI for 4 hours.
#[tokio::test]
async fn test_resolve_approved_splices_stop() {
    let (valhalla_url, mock_state) = spawn_mock_valhalla().await;
    let dir = tempdir().unwrap();
    let (engine, sink) = build_engine_with_feeds(
        valhalla_url,
        dir.path().join("splice.db"),
        AnyTrafficProvider::Noop(NoopTrafficProvider),
        AnyWeatherAqiProvider::Noop(NoopWeatherAqiProvider),
        AnyWebEnricher::Offline(OfflineWebEnricher),
        AnyGeocoderProvider::Noop(NoopGeocoder),
    );

    let (r9, r10) = lat_lon_to_h3_i64(19.0860, 72.8778).unwrap();
    engine
        .memory()
        .bulk_upsert_pois(vec![OsmPoi {
            osm_id: "node:apollo_splice".to_string(),
            name: "Apollo Pharmacy".to_string(),
            category: "pharmacy".to_string(),
            raw_tags_json: r#"{"opening_hours":"24/7"}"#.to_string(),
            lat: 19.0860,
            lon: 72.8778,
            h3_res9: r9,
            h3_res10: r10,
        }])
        .await
        .unwrap();

    engine
        .sync_watch(WatchCommand {
            op: WatchOp::Set,
            watch_id: Some("watch:meds".to_string()),
            owner_module: Some("health".to_string()),
            categories: vec!["pharmacy".to_string()],
            max_detour_m: Some(300),
            ttl_s: None,
        })
        .await
        .unwrap();

    // Start active guided route heading north
    engine.update_live_gps(TelemetryFix {
        device_id: "phone".to_string(),
        ts_unix_ms: 1_795_678_900_000,
        lat: 19.0760,
        lon: 72.8777,
        accuracy_m: 6.0,
        speed_mps: 10.0,
        heading_deg: 0.0,
        vehicle_hint: Some(VehicleProfile::TwoWheeler),
        imu: None,
    });
    let mut start = base_intent(IntentAction::Route);
    start.destination = Some("19.1050,72.8777".to_string());
    start.start_guidance = true;
    engine.execute(start).await.unwrap();

    // Send fix ~650 m south of Apollo Pharmacy while guided
    engine
        .ingest_telemetry(TelemetryFix {
            device_id: "phone".to_string(),
            ts_unix_ms: 1_795_678_960_000,
            lat: 19.0800,
            lon: 72.8777,
            accuracy_m: 6.0,
            speed_mps: 10.0,
            heading_deg: 0.0,
            vehicle_hint: Some(VehicleProfile::TwoWheeler),
            imu: None,
        })
        .await
        .unwrap();
    engine.flush_radar().await;

    let alert = sink
        .list()
        .into_iter()
        .find(|e| e.alert.event == AlertEventType::CorridorMatch)
        .expect("expected CORRIDOR_MATCH alert")
        .alert;

    let outcome = engine
        .resolve_alert(AlertResolution {
            alert_id: alert.alert_id.clone(),
            outcome: ResolutionAction::Approved,
            user_text: Some("Yes, stop there".to_string()),
        })
        .await
        .unwrap();

    assert!(outcome.ok);
    let updated = outcome
        .updated_route
        .expect("approving CORRIDOR_MATCH must splice stop and return updated_route");
    assert_eq!(updated.selected_stops.len(), 1);
    assert_eq!(updated.selected_stops[0].name, "Apollo Pharmacy");

    let active = engine.active_guided_route().unwrap();
    assert_eq!(active.waypoints.len(), 3, "origin -> spliced POI -> destination");
    assert!((active.waypoints[1].0 - 19.0860).abs() < 1e-4);

    let last_req = mock_state.last_route_request.lock().unwrap().clone().unwrap();
    assert_eq!(last_req["locations"].as_array().unwrap().len(), 3);

    // Also verify Rejected suppresses the POI for 4 hours on a fresh watch alert
    let (r9_b, r10_b) = lat_lon_to_h3_i64(19.0940, 72.8778).unwrap();
    engine
        .memory()
        .bulk_upsert_pois(vec![OsmPoi {
            osm_id: "node:medplus_reject".to_string(),
            name: "MedPlus".to_string(),
            category: "pharmacy".to_string(),
            raw_tags_json: r#"{"opening_hours":"24/7"}"#.to_string(),
            lat: 19.0940,
            lon: 72.8778,
            h3_res9: r9_b,
            h3_res10: r10_b,
        }])
        .await
        .unwrap();

    engine
        .ingest_telemetry(TelemetryFix {
            device_id: "phone".to_string(),
            ts_unix_ms: 1_795_679_030_000,
            lat: 19.0880,
            lon: 72.8777,
            accuracy_m: 6.0,
            speed_mps: 10.0,
            heading_deg: 0.0,
            vehicle_hint: Some(VehicleProfile::TwoWheeler),
            imu: None,
        })
        .await
        .unwrap();
    engine.flush_radar().await;

    let reject_alert = sink
        .list()
        .into_iter()
        .find(|e| {
            e.alert.event == AlertEventType::CorridorMatch
                && e.alert.payload["poi_id"] == "node:medplus_reject"
        })
        .expect("expected second CORRIDOR_MATCH")
        .alert;

    let rej_out = engine
        .resolve_alert(AlertResolution {
            alert_id: reject_alert.alert_id,
            outcome: ResolutionAction::Rejected,
            user_text: Some("No thanks".to_string()),
        })
        .await
        .unwrap();
    assert!(rej_out.updated_route.is_none());
    assert!(rej_out.summary.contains("4 hours"));
}

/// Verifies Bayesian posterior destination inference in `MOVING_FREE_ROAM` locks onto the habitual
/// commute (`Office`) at confidence >= 0.75 over a competing branch and emits `TRIP_INFERRED`.
#[tokio::test]
async fn test_habit_destination_inference() {
    let (valhalla_url, _) = spawn_mock_valhalla().await;
    let dir = tempdir().unwrap();
    let (engine, sink) = build_engine_with_feeds(
        valhalla_url,
        dir.path().join("habit.db"),
        AnyTrafficProvider::Noop(NoopTrafficProvider),
        AnyWeatherAqiProvider::Noop(NoopWeatherAqiProvider),
        AnyWebEnricher::Offline(OfflineWebEnricher),
        AnyGeocoderProvider::Noop(NoopGeocoder),
    );

    // Choose a deterministic timestamp and compute its local weekday bit & 30-min bucket.
    let base_ts_ms = 1_795_678_900_000_i64;
    let start_local = DateTime::from_timestamp_millis(base_ts_ms)
        .unwrap()
        .with_timezone(&location::clock::offset(19.0760, 72.8777).0)
        .naive_local();
    let weekday_bit = 1_i64 << start_local.weekday().num_days_from_monday();
    let time_bucket = ((start_local.hour() * 60 + start_local.minute()) / 30) as i64;

    // Build a northward 6-step path along Link Road (distinct H3 Res 9 cells every ~350 m).
    let live_coords = [
        (19.0760, 72.8777),
        (19.0792, 72.8777),
        (19.0824, 72.8777),
        (19.0856, 72.8777),
        (19.0888, 72.8777),
        (19.0920, 72.8777),
    ];
    let office_h3_path: Vec<String> = live_coords
        .iter()
        .map(|&(lat, lon)| LatLng::new(lat, lon).unwrap().to_cell(Resolution::Nine).to_string())
        .collect();

    // Competing branch shares only the origin cell then heads east toward Gym.
    let gym_coords = [
        (19.0760, 72.8777),
        (19.0760, 72.8810),
        (19.0760, 72.8845),
        (19.0760, 72.8880),
    ];
    let gym_h3_path: Vec<String> = gym_coords
        .iter()
        .map(|&(lat, lon)| LatLng::new(lat, lon).unwrap().to_cell(Resolution::Nine).to_string())
        .collect();

    let origin_h3_8 = lat_lon_to_h3_res8_i64(19.0760, 72.8777).unwrap();
    let office_h3_8 = lat_lon_to_h3_res8_i64(19.1100, 72.8777).unwrap();
    let gym_h3_8 = lat_lon_to_h3_res8_i64(19.0760, 72.8950).unwrap();

    // Seed 3 past trips to Office and 1 competing trip to Gym
    for _ in 0..3 {
        engine
            .memory()
            .upsert_habit_trip(HabitTrip {
                trip_id: "habit-office".to_string(),
                origin_h3_8,
                dest_h3_8: office_h3_8,
                dest_label: "Office".to_string(),
                weekday_mask: weekday_bit,
                time_bucket,
                h3_res9_path: office_h3_path.clone(),
                trip_count: 1,
                last_seen_at: base_ts_ms / 1000 - 86_400,
            })
            .await
            .unwrap();
    }
    engine
        .memory()
        .upsert_habit_trip(HabitTrip {
            trip_id: "habit-gym".to_string(),
            origin_h3_8,
            dest_h3_8: gym_h3_8,
            dest_label: "Gym".to_string(),
            weekday_mask: weekday_bit,
            time_bucket,
            h3_res9_path: gym_h3_path,
            trip_count: 1,
            last_seen_at: base_ts_ms / 1000 - 86_400,
        })
        .await
        .unwrap();

    // Replay live GPS fixes along the Office corridor (>30 s sustained motion -> MOVING_FREE_ROAM)
    for (idx, &(lat, lon)) in live_coords.iter().enumerate() {
        engine
            .ingest_telemetry(TelemetryFix {
                device_id: "phone".to_string(),
                ts_unix_ms: base_ts_ms + (idx as i64) * 35_000,
                lat,
                lon,
                accuracy_m: 6.0,
                speed_mps: 10.0,
                heading_deg: 0.0,
                vehicle_hint: Some(VehicleProfile::TwoWheeler),
                imu: None,
            })
            .await
            .unwrap();
    }
    engine.flush_radar().await;

    let inferred = engine
        .inferred_destination()
        .expect("free-roam habit inference should lock onto Office");
    assert_eq!(inferred.label, "Office");
    assert!(
        inferred.confidence >= 0.75,
        "expected confidence >= 0.75, got {}",
        inferred.confidence
    );

    let inferred_alerts: Vec<_> = sink
        .list()
        .into_iter()
        .filter(|e| e.alert.event == AlertEventType::TripInferred)
        .collect();
    assert_eq!(inferred_alerts.len(), 1);
    assert_eq!(inferred_alerts[0].alert.payload["destination_label"], "Office");
}

/// Verifies transitioning `MOVING -> STATIONARY` (>90 s at <1 m/s) on a `two_wheeler`
/// auto-upserts `"last_parked"` in `private_overlay` and logs a retrievable `trip_log` entry.
#[tokio::test]
async fn test_auto_last_parked_and_trip_log() {
    let (valhalla_url, _) = spawn_mock_valhalla().await;
    let dir = tempdir().unwrap();
    let (engine, _) = build_engine_with_feeds(
        valhalla_url,
        dir.path().join("parked.db"),
        AnyTrafficProvider::Noop(NoopTrafficProvider),
        AnyWeatherAqiProvider::Noop(NoopWeatherAqiProvider),
        AnyWebEnricher::Offline(OfflineWebEnricher),
        AnyGeocoderProvider::Noop(NoopGeocoder),
    );

    // Anchor timestamps near current UTC time so `trip_history` (`history_days: 7`) returns the trip.
    let start_ms = Utc::now().timestamp_millis() - 300_000;
    let moving_fixes = [
        (start_ms, 19.0760, 72.8777, 9.0),
        (start_ms + 20_000, 19.0778, 72.8777, 9.5),
        (start_ms + 40_000, 19.0796, 72.8777, 9.5),
        (start_ms + 60_000, 19.0814, 72.8777, 9.0),
        // Parked & stationary for > 90 seconds
        (start_ms + 80_000, 19.0820, 72.8777, 0.2),
        (start_ms + 130_000, 19.0820, 72.8777, 0.0),
        (start_ms + 180_000, 19.0820, 72.8777, 0.0),
    ];

    for (ts, lat, lon, speed) in moving_fixes {
        engine
            .ingest_telemetry(TelemetryFix {
                device_id: "phone".to_string(),
                ts_unix_ms: ts,
                lat,
                lon,
                accuracy_m: 6.0,
                speed_mps: speed,
                heading_deg: 0.0,
                vehicle_hint: Some(VehicleProfile::TwoWheeler),
                imu: None,
            })
            .await
            .unwrap();
    }
    engine.flush_radar().await;

    // 1. `"last_parked"` must exist in private_overlay at the parked coordinates
    let parked = engine
        .memory()
        .find_overlay_by_label("last_parked")
        .await
        .unwrap()
        .expect("last_parked should be auto-upserted on two_wheeler stop");
    assert!((parked.lat.unwrap() - 19.0820).abs() < 1e-4);
    assert!((parked.lon.unwrap() - 72.8777).abs() < 1e-4);

    // 2. `action: "trip_history"` must return the logged trip
    let mut history_intent = base_intent(IntentAction::TripHistory);
    history_intent.history_days = Some(7);
    let hist = engine.execute(history_intent).await.unwrap();
    assert!(hist.ok);
    assert_eq!(hist.trips.len(), 1);
    assert_eq!(hist.trips[0].vehicle, "two_wheeler");
    assert!(hist.trips[0].distance_km >= 0.5);
}

/// Verifies OSM `opening_hours` parsing, lazy web enrichment closed-shop filtering, SQLite
/// `web_cache` persistence, and strict timeout fallback.
#[tokio::test]
async fn test_osm_opening_hours_and_lazy_enrichment_filtering() {
    // Pure OSM opening_hours parser checks
    let wed_1430 = NaiveDate::from_ymd_opt(2026, 11, 25)
        .unwrap()
        .and_hms_opt(14, 30, 0)
        .unwrap();
    let sun_2300 = NaiveDate::from_ymd_opt(2026, 11, 29)
        .unwrap()
        .and_hms_opt(23, 0, 0)
        .unwrap();
    let late_0100 = NaiveDate::from_ymd_opt(2026, 11, 26)
        .unwrap()
        .and_hms_opt(1, 0, 0)
        .unwrap();

    assert_eq!(parse_osm_opening_hours_is_open("24/7", wed_1430), Some(true));
    assert_eq!(parse_osm_opening_hours_is_open("closed", wed_1430), Some(false));
    assert_eq!(
        parse_osm_opening_hours_is_open("Mo-Sa 09:00-21:00; Su 10:00-18:00", wed_1430),
        Some(true)
    );
    assert_eq!(
        parse_osm_opening_hours_is_open("Mo-Sa 09:00-21:00; Su 10:00-18:00", sun_2300),
        Some(false)
    );
    assert_eq!(
        parse_osm_opening_hours_is_open("20:00-03:00", late_0100),
        Some(true)
    );

    // Integration: StaticWebEnricher marks "Shuttered Mart" permanently closed, leaving "Fresh Mart"
    let (valhalla_url, _) = spawn_mock_valhalla().await;
    let dir = tempdir().unwrap();
    let enricher = StaticWebEnricher::new(
        vec![
            (
                "Shuttered Mart".to_string(),
                EnrichedPoiMeta {
                    open_hours: Some("closed".to_string()),
                    open_now: Some(false),
                    summary_json: r#"{"permanently_closed":true}"#.to_string(),
                    ..EnrichedPoiMeta::default()
                },
            ),
            (
                "Fresh Mart".to_string(),
                EnrichedPoiMeta {
                    open_hours: Some("24/7".to_string()),
                    open_now: Some(true),
                    summary_json: r#"{"permanently_closed":false}"#.to_string(),
                    ..EnrichedPoiMeta::default()
                },
            ),
        ],
        0,
    );
    let (engine, _) = build_engine_with_feeds(
        valhalla_url,
        dir.path().join("enrich.db"),
        AnyTrafficProvider::Noop(NoopTrafficProvider),
        AnyWeatherAqiProvider::Noop(NoopWeatherAqiProvider),
        AnyWebEnricher::Static(enricher),
        AnyGeocoderProvider::Noop(NoopGeocoder),
    );

    engine.update_live_gps(TelemetryFix {
        device_id: "phone".to_string(),
        ts_unix_ms: 1_795_678_900_000,
        lat: 19.0760,
        lon: 72.8777,
        accuracy_m: 6.0,
        speed_mps: 0.0,
        heading_deg: 0.0,
        vehicle_hint: Some(VehicleProfile::TwoWheeler),
        imu: None,
    });

    let (r9_a, r10_a) = lat_lon_to_h3_i64(19.0770, 72.8777).unwrap();
    let (r9_b, r10_b) = lat_lon_to_h3_i64(19.0785, 72.8777).unwrap();
    engine
        .memory()
        .bulk_upsert_pois(vec![
            OsmPoi {
                osm_id: "node:shuttered".to_string(),
                name: "Shuttered Mart".to_string(),
                category: "supermarket".to_string(),
                raw_tags_json: "{}".to_string(),
                lat: 19.0770,
                lon: 72.8777,
                h3_res9: r9_a,
                h3_res10: r10_a,
            },
            OsmPoi {
                osm_id: "node:fresh".to_string(),
                name: "Fresh Mart".to_string(),
                category: "supermarket".to_string(),
                raw_tags_json: "{}".to_string(),
                lat: 19.0785,
                lon: 72.8777,
                h3_res9: r9_b,
                h3_res10: r10_b,
            },
        ])
        .await
        .unwrap();

    let mut nearby = base_intent(IntentAction::SearchNearby);
    nearby.category = Some("supermarket".to_string());
    nearby.radius_m = Some(1000.0);
    nearby.allow_web_lookup = true;
    let res = engine.execute(nearby).await.unwrap();

    assert_eq!(res.selected_stops.len(), 1);
    assert_eq!(res.selected_stops[0].name, "Fresh Mart");
    assert_eq!(res.selected_stops[0].open_now, Some(true));

    // Verify result was cached in SQLite `web_cache`
    let cached = engine
        .memory()
        .get_web_cache("node:shuttered", Utc::now().timestamp())
        .await
        .unwrap();
    assert!(cached.is_some());

    // Verify timeout guard degrades cleanly instead of hanging
    let slow_service = LazyWebEnrichmentService::new(
        AnyWebEnricher::Static(StaticWebEnricher::new(vec![], 400)),
        30,
        120,
    );
    let timeout_poi = OsmPoi {
        osm_id: "node:slow".to_string(),
        name: "Slow Shop".to_string(),
        category: "supermarket".to_string(),
        raw_tags_json: "{}".to_string(),
        lat: 19.0790,
        lon: 72.8777,
        h3_res9: r9_b,
        h3_res10: r10_b,
    };
    let status = slow_service
        .resolve_open_status(engine.memory(), &timeout_poi, wed_1430, true)
        .await;
    assert_eq!(status, None, "timed-out web enrichment must degrade cleanly to None");
}

/// Verifies Priority 3 lazy geocoder resolves unknown street addresses and caches them in SQLite
/// `geocode_cache` so subsequent offline lookups succeed without network access.
#[tokio::test]
async fn test_lazy_geocoder_fallback_and_cache() {
    let (valhalla_url, mock_state) = spawn_mock_valhalla().await;
    let dir = tempdir().unwrap();
    let geocoder = StaticGeocoder::new(vec![(
        "42 Pali Hill Bandra West".to_string(),
        GeocodedPlace {
            display_name: "42 Pali Hill, Bandra West, Mumbai".to_string(),
            locality: Some("Bandra West".to_string()),
            lat: 19.0645,
            lon: 72.8265,
        },
    )]);
    let (engine, _) = build_engine_with_feeds(
        valhalla_url,
        dir.path().join("geo.db"),
        AnyTrafficProvider::Noop(NoopTrafficProvider),
        AnyWeatherAqiProvider::Noop(NoopWeatherAqiProvider),
        AnyWebEnricher::Offline(OfflineWebEnricher),
        AnyGeocoderProvider::Static(geocoder),
    );

    engine.update_live_gps(TelemetryFix {
        device_id: "phone".to_string(),
        ts_unix_ms: 1_795_678_900_000,
        lat: 19.0760,
        lon: 72.8777,
        accuracy_m: 6.0,
        speed_mps: 0.0,
        heading_deg: 0.0,
        vehicle_hint: Some(VehicleProfile::TwoWheeler),
        imu: None,
    });

    // First call with allow_web_lookup=true resolves via geocoder & caches in SQLite
    let mut intent1 = base_intent(IntentAction::Eta);
    intent1.destination = Some("42 Pali Hill Bandra West".to_string());
    intent1.allow_web_lookup = true;
    let res1 = engine.execute(intent1).await.unwrap();
    assert!(res1.ok);
    assert!(res1.summary.contains("42 Pali Hill"));
    let req = mock_state.last_route_request.lock().unwrap().clone().unwrap();
    assert!((req["locations"][1]["lat"].as_f64().unwrap() - 19.0645).abs() < 1e-4);

    // Second call with allow_web_lookup=false hits SQLite `geocode_cache` offline
    let mut intent2 = base_intent(IntentAction::Eta);
    intent2.destination = Some("42 Pali Hill Bandra West".to_string());
    intent2.allow_web_lookup = false;
    let res2 = engine.execute(intent2).await.unwrap();
    assert!(res2.ok);
    assert!(res2.summary.contains("42 Pali Hill"));
}

/// Verifies throttled `/trace_attributes` map-matching populates `edge_speed_history` EWMA speeds
/// (exportable to CSV) and Tier 1 traffic closures inject into route exclusions & trigger `HAZARD_ALERT`.
#[tokio::test]
async fn test_ewma_speed_learning_and_traffic_closure_hazards() {
    let (valhalla_url, mock_state) = spawn_mock_valhalla().await;
    let dir = tempdir().unwrap();

    let traffic_provider = StaticTrafficProvider::new(CorridorTrafficReport {
        closures: vec![TrafficClosure {
            lat: 19.0900,
            lon: 72.8777,
            description: "Flyover accident closure".to_string(),
        }],
        severe_jams: Vec::new(),
        avg_speed_ratio: 0.25,
        fetched_at: 0,
    });

    let (engine, sink) = build_engine_with_feeds(
        valhalla_url,
        dir.path().join("traffic_ewma.db"),
        AnyTrafficProvider::Static(traffic_provider),
        AnyWeatherAqiProvider::Noop(NoopWeatherAqiProvider),
        AnyWebEnricher::Offline(OfflineWebEnricher),
        AnyGeocoderProvider::Noop(NoopGeocoder),
    );

    engine.update_live_gps(TelemetryFix {
        device_id: "phone".to_string(),
        ts_unix_ms: 1_795_678_900_000,
        lat: 19.0760,
        lon: 72.8777,
        accuracy_m: 6.0,
        speed_mps: 11.0,
        heading_deg: 0.0,
        vehicle_hint: Some(VehicleProfile::TwoWheeler),
        imu: None,
    });

    // 1. Route planning must inject the Tier 1 live traffic closure into exclude_locations
    let mut start = base_intent(IntentAction::Route);
    start.destination = Some("19.1200,72.8777".to_string());
    start.start_guidance = true;
    let res = engine.execute(start).await.unwrap();
    assert!(
        res.hazards_avoided
            .iter()
            .any(|h| h.contains("Flyover accident closure")),
        "expected closure in hazards_avoided, got {:?}",
        res.hazards_avoided
    );

    // 2. Live guided telemetry triggers /trace_attributes EWMA learning and Tier 1 HAZARD_ALERT
    engine
        .ingest_telemetry(TelemetryFix {
            device_id: "phone".to_string(),
            ts_unix_ms: 1_795_678_920_000,
            lat: 19.0780,
            lon: 72.8777,
            accuracy_m: 6.0,
            speed_mps: 10.0,
            heading_deg: 0.0,
            vehicle_hint: Some(VehicleProfile::TwoWheeler),
            imu: None,
        })
        .await
        .unwrap();
    engine.flush_radar().await;

    assert!(*mock_state.trace_calls.lock().unwrap() >= 1);

    let csv_body = engine
        .memory()
        .export_predicted_traffic_csv()
        .await
        .unwrap();
    assert!(
        csv_body.contains("990042"),
        "map-matching should record EWMA edge speed for way_id 990042, got:\n{csv_body}"
    );

    let hazard_alerts: Vec<_> = sink
        .list()
        .into_iter()
        .filter(|e| e.alert.event == AlertEventType::HazardAlert)
        .collect();
    assert_eq!(
        hazard_alerts.len(),
        1,
        "severe corridor closure saving >5 min should emit HAZARD_ALERT"
    );
}

/// Heavy rain is announced once per trip, not on every fix.
#[tokio::test]
async fn test_heavy_rain_is_announced_once_per_trip() {
    let (valhalla_url, _) = spawn_mock_valhalla().await;
    let dir = tempdir().unwrap();
    let (engine, sink) = build_engine_with_feeds(
        valhalla_url,
        dir.path().join("rain_alert.db"),
        AnyTrafficProvider::Noop(NoopTrafficProvider),
        AnyWeatherAqiProvider::Static(StaticWeatherAqiProvider::new(15.2, 22.0)),
        AnyWebEnricher::Offline(OfflineWebEnricher),
        AnyGeocoderProvider::Noop(NoopGeocoder),
    );
    let trace = include_str!("fixtures/sample_trace.json");
    for fix in serde_json::from_str::<Vec<TelemetryFix>>(trace).unwrap() {
        engine.ingest_telemetry(fix).await.unwrap();
    }
    engine.flush_radar().await;

    let rain: Vec<_> = sink
        .list()
        .into_iter()
        .filter(|e| e.alert.subject_id == "rain_now")
        .collect();
    assert_eq!(rain.len(), 1);
    assert_eq!(rain[0].alert.event, AlertEventType::HazardAlert);
}
