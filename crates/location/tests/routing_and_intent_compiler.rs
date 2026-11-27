//! Integration tests for Valhalla precision-6 polyline handling, Private Overlay priority,
//! FTS5 place/station lookup, radial nearby search, non-hijacking ETA checks, departure-time
//! planning, spatial exclusion capping, and corridor stop detour ranking.

use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{Datelike, Local};
use location::types::{
    IntentAction, MemoryMutation, MemoryOp, OsmPoi, SpatialIntent, StopConstraint, StopOrder,
    TelemetryFix, VehicleProfile, haversine_m,
};
use location::{
    AppConfig, EngineError, EventBufferSink, LocationEngine, MemoryStore, decode_polyline6,
    encode_polyline6, lat_lon_to_h3_i64,
};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::net::TcpListener;

#[derive(Default)]
struct MockValhallaState {
    last_route_request: Mutex<Option<Value>>,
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
                // ~30 km/h average urban two-wheeler speed => 120 s/km
                let time_s = (dist_km * 120.0).max(60.0);
                let shape = encode_polyline6(&pts).unwrap_or_default();

                Json(json!({
                    "trip": {
                        "summary": { "time": time_s, "length": dist_km },
                        "legs": [{
                            "shape": shape,
                            "maneuvers": [
                                { "instruction": "Head north on Link Road", "length": dist_km }
                            ]
                        }]
                    }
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
        .route(
            "/isochrone",
            post(|| async {
                Json(json!({
                    "type": "FeatureCollection",
                    "features": []
                }))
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

fn seed_engine(
    valhalla_url: String,
    db_path: std::path::PathBuf,
) -> (LocationEngine<EventBufferSink>, Arc<EventBufferSink>) {
    let mut cfg = AppConfig::default();
    cfg.runtime.valhalla_url = valhalla_url;
    cfg.runtime.db_path = db_path.to_string_lossy().to_string();
    cfg.feeds.weather_aqi_enabled = false;
    let store = MemoryStore::open(&db_path).unwrap();
    let sink = Arc::new(EventBufferSink::new(50));
    let engine = LocationEngine::new(cfg, store, Arc::clone(&sink));
    engine.update_live_gps(TelemetryFix {
        device_id: "phone".to_string(),
        ts_unix_ms: 1_795_678_900_000,
        lat: 19.0760,
        lon: 72.8777,
        accuracy_m: 8.0,
        speed_mps: 10.0,
        heading_deg: 0.0,
        vehicle_hint: Some(VehicleProfile::TwoWheeler),
        imu: None,
    });
    (engine, sink)
}

/// Verifies Valhalla precision-6 polyline encoding and decoding accuracy within 1e-5 degrees.
#[test]
fn test_valhalla_polyline_precision6() {
    let expected = vec![(19.076012, 72.877741), (19.095120, 72.873210), (19.113600, 72.869700)];
    let encoded = encode_polyline6(&expected).unwrap();
    let decoded = decode_polyline6(&encoded).unwrap();

    assert_eq!(decoded.len(), expected.len());
    for ((elat, elon), (dlat, dlon)) in expected.iter().zip(decoded.iter()) {
        assert!((elat - dlat).abs() < 1e-5, "lat mismatch: {elat} vs {dlat}");
        assert!((elon - dlon).abs() < 1e-5, "lon mismatch: {elon} vs {dlon}");
    }

    // Decoding the same precision-6 string at precision 5 overflows [-90, 90] and errors out.
    assert!(polyline::decode_polyline(&encoded, 5).is_err());
}

/// Verifies Private Overlay aliases ("Home", "My Mechanic") override public OSM POIs in execute().
#[tokio::test]
async fn test_private_overlay_priority() {
    let (valhalla_url, mock_state) = spawn_mock_valhalla().await;
    let dir = tempdir().unwrap();
    let (engine, _) = seed_engine(valhalla_url, dir.path().join("loc.db"));

    // Seed a public OSM POI named "Home" far away from personal Home
    let (r9, r10) = lat_lon_to_h3_i64(19.2500, 72.9500).unwrap();
    engine
        .memory()
        .bulk_upsert_pois(vec![OsmPoi {
            osm_id: "node:public-home".to_string(),
            name: "Home".to_string(),
            category: "landmark".to_string(),
            raw_tags_json: "{}".to_string(),
            lat: 19.2500,
            lon: 72.9500,
            h3_res9: r9,
            h3_res10: r10,
        }])
        .await
        .unwrap();

    // Save personal "Home" alias in Private Overlay
    engine
        .mutate_memory(
            MemoryMutation {
                op: MemoryOp::UpsertNote,
                target: Some("Home".to_string()),
                rule_type: None,
                osm_id: None,
                lat: Some(19.1136),
                lon: Some(72.8697),
                polygon: None,
                note: Some("Gate 2 entrance".to_string()),
                tags: vec![],
                valid_hours: None,
                weight_delta: None,
                eta_threshold_min: None,
                min_speed_kph: None,
                webhook_action: None,
            },
            true,
        )
        .await
        .unwrap();

    let mut intent = base_intent(IntentAction::Route);
    intent.destination = Some("Home".to_string());
    let res = engine.execute(intent).await.unwrap();

    assert!(res.ok);
    assert!(res.summary.contains("Gate 2 entrance"));
    let req = mock_state.last_route_request.lock().unwrap().clone().unwrap();
    let dest_lat = req["locations"][1]["lat"].as_f64().unwrap();
    assert!((dest_lat - 19.1136).abs() < 1e-4, "must route to Private Overlay Home, not public OSM");
}

/// Verifies mutate_memory rejects persistent writes when allow_persistent_writes is false.
#[tokio::test]
async fn test_write_safety_guard() {
    let (valhalla_url, _) = spawn_mock_valhalla().await;
    let dir = tempdir().unwrap();
    let (engine, _) = seed_engine(valhalla_url, dir.path().join("loc.db"));

    let err = engine
        .mutate_memory(
            MemoryMutation {
                op: MemoryOp::UpsertNote,
                target: Some("Office".to_string()),
                rule_type: None,
                osm_id: None,
                lat: Some(19.0600),
                lon: Some(72.8650),
                polygon: None,
                note: Some("BKC".to_string()),
                tags: vec![],
                valid_hours: None,
                weight_delta: None,
                eta_threshold_min: None,
                min_speed_kph: None,
                webhook_action: None,
            },
            false,
        )
        .await
        .expect_err("persistent write must be refused");

    assert!(matches!(err, EngineError::Refused(_)));
    assert!(engine.memory().list_overlay().await.unwrap().is_empty());
}

/// Verifies FTS5 substring/multi-token destination lookup for airports and transit stations.
#[tokio::test]
async fn test_fts5_place_and_station_lookup() {
    let (valhalla_url, mock_state) = spawn_mock_valhalla().await;
    let dir = tempdir().unwrap();
    let (engine, _) = seed_engine(valhalla_url, dir.path().join("loc.db"));

    let (t2_r9, t2_r10) = lat_lon_to_h3_i64(19.0974, 72.8745).unwrap();
    let (st_r9, st_r10) = lat_lon_to_h3_i64(19.1197, 72.8468).unwrap();
    engine
        .memory()
        .bulk_upsert_pois(vec![
            OsmPoi {
                osm_id: "node:t2".to_string(),
                name: "Chhatrapati Shivaji Maharaj International Airport Terminal 2".to_string(),
                category: "airport".to_string(),
                raw_tags_json: "{}".to_string(),
                lat: 19.0974,
                lon: 72.8745,
                h3_res9: t2_r9,
                h3_res10: t2_r10,
            },
            OsmPoi {
                osm_id: "node:andheri".to_string(),
                name: "Andheri Railway Station".to_string(),
                category: "transit".to_string(),
                raw_tags_json: "{}".to_string(),
                lat: 19.1197,
                lon: 72.8468,
                h3_res9: st_r9,
                h3_res10: st_r10,
            },
        ])
        .await
        .unwrap();

    let mut intent = base_intent(IntentAction::Eta);
    intent.destination = Some("Terminal 2".to_string());
    let res = engine.execute(intent).await.unwrap();
    assert!(res.ok);
    assert!(res.summary.contains("Terminal 2"));
    let req = mock_state.last_route_request.lock().unwrap().clone().unwrap();
    assert!((req["locations"][1]["lat"].as_f64().unwrap() - 19.0974).abs() < 1e-4);

    let mut intent2 = base_intent(IntentAction::Eta);
    intent2.destination = Some("Andheri Station".to_string());
    let res2 = engine.execute(intent2).await.unwrap();
    assert!(res2.ok);
    assert!(res2.summary.contains("Andheri Railway Station"));
}

/// Verifies radial search_nearby ranking and guarantees eta / start_guidance=false never hijacks active guidance.
#[tokio::test]
async fn test_search_nearby_and_no_guidance_hijack() {
    let (valhalla_url, _) = spawn_mock_valhalla().await;
    let dir = tempdir().unwrap();
    let (engine, _) = seed_engine(valhalla_url, dir.path().join("loc.db"));

    // Start active guided route to Home
    engine
        .mutate_memory(
            MemoryMutation {
                op: MemoryOp::UpsertNote,
                target: Some("Home".to_string()),
                rule_type: None,
                osm_id: None,
                lat: Some(19.1136),
                lon: Some(72.8697),
                polygon: None,
                note: None,
                tags: vec![],
                valid_hours: None,
                weight_delta: None,
                eta_threshold_min: None,
                min_speed_kph: None,
                webhook_action: None,
            },
            true,
        )
        .await
        .unwrap();

    let mut start_home = base_intent(IntentAction::Route);
    start_home.destination = Some("Home".to_string());
    start_home.start_guidance = true;
    engine.execute(start_home).await.unwrap();
    assert_eq!(
        engine.active_guided_route().unwrap().destination_label,
        "Home"
    );

    // Casual ETA check to another point must NOT overwrite active guided route
    let mut eta_check = base_intent(IntentAction::Eta);
    eta_check.destination = Some("19.0974,72.8745".to_string());
    engine.execute(eta_check).await.unwrap();
    assert_eq!(
        engine.active_guided_route().unwrap().destination_label,
        "Home"
    );

    // Seed two pharmacies near live_gps (19.0760, 72.8777)
    let (p1_r9, p1_r10) = lat_lon_to_h3_i64(19.0775, 72.8777).unwrap();
    let (p2_r9, p2_r10) = lat_lon_to_h3_i64(19.0820, 72.8777).unwrap();
    engine
        .memory()
        .bulk_upsert_pois(vec![
            OsmPoi {
                osm_id: "node:ph1".to_string(),
                name: "Apollo Pharmacy".to_string(),
                category: "pharmacy".to_string(),
                raw_tags_json: "{}".to_string(),
                lat: 19.0775,
                lon: 72.8777,
                h3_res9: p1_r9,
                h3_res10: p1_r10,
            },
            OsmPoi {
                osm_id: "node:ph2".to_string(),
                name: "MedPlus Pharmacy".to_string(),
                category: "pharmacy".to_string(),
                raw_tags_json: "{}".to_string(),
                lat: 19.0820,
                lon: 72.8777,
                h3_res9: p2_r9,
                h3_res10: p2_r10,
            },
        ])
        .await
        .unwrap();

    let mut nearby = base_intent(IntentAction::SearchNearby);
    nearby.category = Some("pharmacy".to_string());
    nearby.radius_m = Some(1500.0);
    nearby.limit = Some(2);
    let res = engine.execute(nearby).await.unwrap();
    assert_eq!(res.selected_stops.len(), 2);
    assert_eq!(res.selected_stops[0].name, "Apollo Pharmacy");
    assert_eq!(
        engine.active_guided_route().unwrap().destination_label,
        "Home"
    );
}

/// Verifies arrive_by planning uses edge_speed_history congestion multipliers and computes recommended_depart_local.
#[tokio::test]
async fn test_arrive_by_departure_planning() {
    let (valhalla_url, _) = spawn_mock_valhalla().await;
    let dir = tempdir().unwrap();
    let (engine, _) = seed_engine(valhalla_url, dir.path().join("loc.db"));

    let today_dow = Local::now().weekday().num_days_from_monday() as i64;
    // Fast off-peak baseline (40 kph) at slot 120 (10:00), slow evening rush (20 kph) at slot 228 (19:00)
    engine
        .memory()
        .update_edge_speed_ewma(101, today_dow, 120, 40.0)
        .await
        .unwrap();
    engine
        .memory()
        .update_edge_speed_ewma(101, today_dow, 228, 20.0)
        .await
        .unwrap();

    let mut now_intent = base_intent(IntentAction::Eta);
    now_intent.destination = Some("19.1136,72.8697".to_string());
    let base_res = engine.execute(now_intent).await.unwrap();

    let mut rush_intent = base_intent(IntentAction::Eta);
    rush_intent.destination = Some("19.1136,72.8697".to_string());
    rush_intent.arrive_by = Some("19:00".to_string());
    let rush_res = engine.execute(rush_intent).await.unwrap();

    assert!(rush_res.total_duration_min > base_res.total_duration_min);
    assert_eq!(rush_res.eta_local.as_deref(), Some("19:00"));
    assert!(rush_res.recommended_depart_local.is_some());
}

/// Verifies rain-hazard auto-exclusion, bbox pre-filtering, and Valhalla's 50-point exclude_locations cap.
#[tokio::test]
async fn test_rain_hazard_and_bbox_exclusion_cap() {
    let (valhalla_url, mock_state) = spawn_mock_valhalla().await;
    let dir = tempdir().unwrap();
    let (engine, _) = seed_engine(valhalla_url, dir.path().join("loc.db"));

    // 1. Add a flood-prone underpass inside the route bbox
    engine
        .mutate_memory(
            MemoryMutation {
                op: MemoryOp::AddAvoidRule,
                target: Some("Andheri Subway".to_string()),
                rule_type: None,
                osm_id: None,
                lat: Some(19.0950),
                lon: Some(72.8740),
                polygon: None,
                note: Some("Floods in monsoon".to_string()),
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

    // 2. Add 60 minor pothole points inside bbox + 1 far-away point outside bbox
    for i in 0..60 {
        let lat = 19.078 + (i as f64) * 0.0005;
        let lon = 72.875 + (i as f64) * 0.0001;
        engine
            .mutate_memory(
                MemoryMutation {
                    op: MemoryOp::AddAvoidRule,
                    target: Some(format!("Pothole {i}")),
                    rule_type: Some("rough_surface".to_string()),
                    osm_id: None,
                    lat: Some(lat),
                    lon: Some(lon),
                    polygon: None,
                    note: None,
                    tags: vec!["pothole_severe".to_string()],
                    valid_hours: None,
                    weight_delta: Some(-20.0),
                    eta_threshold_min: None,
                    min_speed_kph: None,
                    webhook_action: None,
                },
                true,
            )
            .await
            .unwrap();
    }
    engine
        .mutate_memory(
            MemoryMutation {
                op: MemoryOp::AddAvoidRule,
                target: Some("Far City Hazard".to_string()),
                rule_type: None,
                osm_id: None,
                lat: Some(28.6139),
                lon: Some(77.2090),
                polygon: None,
                note: None,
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

    engine.set_rain_hazard(true);

    let mut intent = base_intent(IntentAction::Route);
    intent.destination = Some("19.1136,72.8697".to_string());
    intent.avoid_tags = vec!["pothole_severe".to_string()];
    let res = engine.execute(intent).await.unwrap();

    let req = mock_state.last_route_request.lock().unwrap().clone().unwrap();
    let excludes = req["exclude_locations"].as_array().unwrap();
    assert_eq!(excludes.len(), 50, "exclude_locations must be capped at 50");
    // Flood-prone Andheri Subway must be prioritized first!
    assert!((excludes[0]["lat"].as_f64().unwrap() - 19.0950).abs() < 1e-4);
    assert!(
        !res.hazards_avoided
            .iter()
            .any(|h| h.contains("Far City Hazard")),
        "far-away hazard outside bbox must be filtered out"
    );
}

/// Verifies corridor POI stop selection respects detour limits, Private Overlay notes, and 'last' ordering.
#[tokio::test]
async fn test_corridor_stops_detour_and_order() {
    let (valhalla_url, _) = spawn_mock_valhalla().await;
    let dir = tempdir().unwrap();
    let (engine, _) = seed_engine(valhalla_url, dir.path().join("loc.db"));

    // Route runs roughly north from (19.0760, 72.8777) -> (19.1136, 72.8697)
    let (ph_r9, ph_r10) = lat_lon_to_h3_i64(19.0920, 72.8740).unwrap();
    let (sm_r9, sm_r10) = lat_lon_to_h3_i64(19.1040, 72.8715).unwrap();
    engine
        .memory()
        .bulk_upsert_pois(vec![
            OsmPoi {
                osm_id: "node:apollo".to_string(),
                name: "Apollo Pharmacy".to_string(),
                category: "pharmacy".to_string(),
                raw_tags_json: "{}".to_string(),
                lat: 19.0920,
                lon: 72.8740,
                h3_res9: ph_r9,
                h3_res10: ph_r10,
            },
            OsmPoi {
                osm_id: "node:reliance".to_string(),
                name: "Reliance Fresh".to_string(),
                category: "supermarket".to_string(),
                raw_tags_json: "{}".to_string(),
                lat: 19.1040,
                lon: 72.8715,
                h3_res9: sm_r9,
                h3_res10: sm_r10,
            },
        ])
        .await
        .unwrap();

    // Attach personal note to Apollo Pharmacy
    engine
        .mutate_memory(
            MemoryMutation {
                op: MemoryOp::UpsertNote,
                target: Some("Apollo Pharmacy".to_string()),
                rule_type: None,
                osm_id: Some("node:apollo".to_string()),
                lat: Some(19.0920),
                lon: Some(72.8740),
                polygon: None,
                note: Some("Free parking behind shop".to_string()),
                tags: vec![],
                valid_hours: None,
                weight_delta: Some(5.0),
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
    intent.max_detour_min = Some(8.0);
    intent.stops = vec![
        StopConstraint {
            category: "supermarket".to_string(),
            query: None,
            order: StopOrder::Last,
            before_hhmm: None,
        },
        StopConstraint {
            category: "pharmacy".to_string(),
            query: Some("Apollo".to_string()),
            order: StopOrder::Any,
            before_hhmm: None,
        },
    ];

    let res = engine.execute(intent).await.unwrap();
    assert_eq!(res.selected_stops.len(), 2);
    assert_eq!(res.selected_stops[0].name, "Apollo Pharmacy");
    assert_eq!(res.selected_stops[0].personal_note, "Free parking behind shop");
    assert_eq!(res.selected_stops[1].name, "Reliance Fresh");
    assert_eq!(res.selected_stops[1].order, 2);

    // search_corridor with category should return multiple ranked corridor POIs up to limit
    let (ph2_r9, ph2_r10) = lat_lon_to_h3_i64(19.0980, 72.8728).unwrap();
    engine
        .memory()
        .bulk_upsert_pois(vec![OsmPoi {
            osm_id: "node:medplus".to_string(),
            name: "MedPlus Pharmacy".to_string(),
            category: "pharmacy".to_string(),
            raw_tags_json: "{}".to_string(),
            lat: 19.0980,
            lon: 72.8728,
            h3_res9: ph2_r9,
            h3_res10: ph2_r10,
        }])
        .await
        .unwrap();

    let mut corridor_search = base_intent(IntentAction::SearchCorridor);
    corridor_search.destination = Some("19.1136,72.8697".to_string());
    corridor_search.category = Some("pharmacy".to_string());
    corridor_search.limit = Some(5);
    let corridor_res = engine.execute(corridor_search).await.unwrap();
    assert_eq!(corridor_res.selected_stops.len(), 2);

    // Explicit stop with no corridor match must report feasible = false clearly
    let mut missing_stop = base_intent(IntentAction::Route);
    missing_stop.destination = Some("19.1136,72.8697".to_string());
    missing_stop.stops = vec![StopConstraint {
        category: "ev_charge".to_string(),
        query: None,
        order: StopOrder::Any,
        before_hhmm: None,
    }];
    let missing_res = engine.execute(missing_stop).await.unwrap();
    assert!(!missing_res.feasible);
    assert!(missing_res.summary.contains("ev_charge"));

    // RFC3339 arrive_by timestamp must parse cleanly
    let mut rfc_intent = base_intent(IntentAction::Eta);
    rfc_intent.destination = Some("19.1136,72.8697".to_string());
    rfc_intent.arrive_by = Some("2026-11-26T19:00:00+05:30".to_string());
    let rfc_res = engine.execute(rfc_intent).await.unwrap();
    assert!(rfc_res.recommended_depart_local.is_some());
}

#[tokio::test]
async fn test_corridor_stops_match_detour_bbox_synonyms_and_ignore_stationary_teleport_fuel() {
    let dir = tempdir().unwrap();
    let (valhalla_url, _mock_state) = spawn_mock_valhalla().await;
    let (engine, _sink) = seed_engine(valhalla_url, dir.path().join("ranchi_errands.db"));

    // Simulate initial stationary fix in Mumbai, then stationary pin relocation to Ranchi (~1350 km away).
    let t0 = 1_795_800_000_000_i64;
    engine
        .ingest_telemetry(TelemetryFix {
            device_id: "phone-1".to_string(),
            ts_unix_ms: t0,
            lat: 19.0178,
            lon: 72.8478,
            accuracy_m: 6.0,
            speed_mps: 0.0,
            heading_deg: 0.0,
            vehicle_hint: Some(VehicleProfile::TwoWheeler),
            imu: None,
        })
        .await
        .unwrap();
    engine
        .ingest_telemetry(TelemetryFix {
            device_id: "phone-1".to_string(),
            ts_unix_ms: t0 + 70_000_000,
            lat: 23.3500,
            lon: 85.2700,
            accuracy_m: 6.0,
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
        "stationary cross-city relocation must not consume fuel odometer, got {}",
        engine.distance_since_refuel_km()
    );

    // Seed a flower shop tagged generically as `shop` (~2.2 km off-route) and a pharmacy (~1.8 km off-route).
    let (fl_r9, fl_r10) = lat_lon_to_h3_i64(23.3420, 85.2910).unwrap();
    let (ph_r9, ph_r10) = lat_lon_to_h3_i64(23.3360, 85.2860).unwrap();
    engine
        .memory()
        .bulk_upsert_pois(vec![
            OsmPoi {
                osm_id: "node:ranchi_flower".to_string(),
                name: "Flower Shop".to_string(),
                category: "shop".to_string(),
                raw_tags_json: r#"{"shop":"florist","opening_hours":"24/7"}"#.to_string(),
                lat: 23.3420,
                lon: 85.2910,
                h3_res9: fl_r9,
                h3_res10: fl_r10,
            },
            OsmPoi {
                osm_id: "node:ranchi_apollo".to_string(),
                name: "Appolo pharmcy".to_string(),
                category: "pharmacy".to_string(),
                raw_tags_json: r#"{"amenity":"pharmacy","opening_hours":"24/7"}"#.to_string(),
                lat: 23.3360,
                lon: 85.2860,
                h3_res9: ph_r9,
                h3_res10: ph_r10,
            },
        ])
        .await
        .unwrap();

    // Route to Birsa Munda Airport with both stops using colloquial categories & generous detour.
    let mut intent = base_intent(IntentAction::Route);
    intent.destination = Some("23.3143,85.3217".to_string());
    intent.max_detour_min = Some(25.0);
    intent.stops = vec![
        StopConstraint {
            category: "flowers".to_string(),
            query: None,
            order: StopOrder::Any,
            before_hhmm: None,
        },
        StopConstraint {
            category: "pharmacy".to_string(),
            query: Some("Appolo pharmcy".to_string()),
            order: StopOrder::Any,
            before_hhmm: None,
        },
    ];

    let res = engine.execute(intent).await.unwrap();
    assert!(res.feasible, "expected multi-stop route to be feasible: {}", res.summary);
    assert_eq!(res.selected_stops.len(), 2, "expected both stops selected: {:?}", res.selected_stops);
    assert!(
        res.range_warning.is_none(),
        "stationary cross-city relocation must not emit low-fuel warning: {:?}",
        res.range_warning
    );
}

#[tokio::test]
async fn test_via_roads_routes_through_exact_road_number_not_stop() {
    let dir = tempdir().unwrap();
    let (valhalla_url, mock_state) = spawn_mock_valhalla().await;
    let (engine, _sink) = seed_engine(valhalla_url, dir.path().join("via_roads.db"));

    // Seed both Road No. 1 and Road No. 2 in Ashok Nagar with real linear `via_points` geometries.
    let (r1_r9, r1_r10) = lat_lon_to_h3_i64(23.3492, 85.3095).unwrap();
    let (r2_r9, r2_r10) = lat_lon_to_h3_i64(23.3495, 85.3059).unwrap();
    engine
        .memory()
        .bulk_upsert_pois(vec![
            OsmPoi {
                osm_id: "road:way:2".to_string(),
                name: "Ashok Nagar road no.2".to_string(),
                category: "road".to_string(),
                raw_tags_json: r#"{"highway":"residential","via_road":true,"via_points":[[23.3500,85.3059],[23.3489,85.3059]]}"#.to_string(),
                lat: 23.3495,
                lon: 85.3059,
                h3_res9: r2_r9,
                h3_res10: r2_r10,
            },
            OsmPoi {
                osm_id: "road:way:1".to_string(),
                name: "ashok nagar road no. 1".to_string(),
                category: "road".to_string(),
                raw_tags_json: r#"{"highway":"unclassified","via_road":true,"via_points":[[23.3498,85.3095],[23.3486,85.3094]]}"#.to_string(),
                lat: 23.3492,
                lon: 85.3095,
                h3_res9: r1_r9,
                h3_res10: r1_r10,
            },
        ])
        .await
        .unwrap();

    let mut intent = base_intent(IntentAction::Route);
    intent.origin = Some("23.3463,85.2841".to_string());
    intent.destination = Some("23.3146,85.3255".to_string());
    intent.via_roads = vec!["Ashok Nagar, Road Number 1".to_string()];

    let res = engine.execute(intent).await.unwrap();
    assert!(res.feasible, "expected via_roads route to be feasible: {}", res.summary);
    assert!(
        res.summary.to_lowercase().contains("via ashok nagar road no. 1"),
        "summary must report exact road no. 1 (not road no. 2): {}",
        res.summary
    );
    assert!(
        res.selected_stops.is_empty(),
        "a via-road path must NOT be emitted as a landmark stop: {:?}",
        res.selected_stops
    );
    // Verify Valhalla received 4 locations: origin (break), 2 road shaping pts (through), dest (break).
    let last_req = mock_state.last_route_request.lock().unwrap().clone().unwrap();
    let locs = last_req["locations"].as_array().unwrap();
    assert_eq!(locs.len(), 4);
    assert_eq!(locs[0]["type"], "break");
    assert_eq!(locs[1]["type"], "through");
    assert_eq!(locs[2]["type"], "through");
    assert_eq!(locs[3]["type"], "break");
}


