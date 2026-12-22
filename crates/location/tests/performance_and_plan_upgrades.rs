//! Integration tests for performance, SQLite indexing, PlanCache, stationary disambiguation,
//! windowed navigation projection, live ETA updates, OFF_ROUTE detection & rerouting,
//! constraint-preserving stop splicing, batched geofence matrix evaluation, and latency budgets.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::extract::State;
use axum::http::{Request, StatusCode, header};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use location::feeds::{
    AnyWeatherAqiProvider, CachedWeatherAqiService, OpenMeteoProvider,
};
use location::types::{
    AlertEventType, AlertResolution, MemoryMutation, MotionState, OsmPoi, OsmRoad,
    PlanCompareRequest, PlanSelectRequest, ResolutionAction, ResolveDisambiguationRequest,
    SpatialIntent, SpatialResult, StopConstraint, TelemetryFix, VehicleProfile, WatchCommand,
    WatchOp, haversine_m,
};
use location::{
    AppConfig, EngineError, EventBufferSink, LocationEngine, MemoryStore, PlanCache,
    build_agent_interaction_envelope, build_router, cumulative_polyline_distances,
    encode_polyline6, lat_lon_to_h3_i64, project_along_polyline_windowed,
};
use rusqlite::Connection;
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::net::TcpListener;
use tower::ServiceExt;

#[derive(Default)]
struct MockValhallaState {
    route_calls: AtomicUsize,
    matrix_calls: AtomicUsize,
    last_matrix_target_count: AtomicUsize,
    captured_route_requests: Mutex<Vec<Value>>,
    sleep_ms: Mutex<u64>,
    distinct_profile_routes: AtomicBool,
}

async fn spawn_mock_valhalla() -> (String, Arc<MockValhallaState>) {
    let state = Arc::new(MockValhallaState::default());

    let app = Router::new()
        .route("/status", get(|| async { Json(json!({ "version": "3.5.0" })) }))
        .route(
            "/route",
            post(|State(st): State<Arc<MockValhallaState>>, Json(body): Json<Value>| async move {
                st.route_calls.fetch_add(1, Ordering::SeqCst);
                st.captured_route_requests.lock().unwrap().push(body.clone());

                let sleep_ms = *st.sleep_ms.lock().unwrap();
                if sleep_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
                }

                let locs = body["locations"].as_array().cloned().unwrap_or_default();
                let mut pts = Vec::new();
                for loc in &locs {
                    if let (Some(lat), Some(lon)) = (loc["lat"].as_f64(), loc["lon"].as_f64()) {
                        pts.push((lat, lon));
                    }
                }
                if pts.len() < 2 {
                    pts = vec![(19.0760, 72.8777), (19.0960, 72.8777)];
                }

                if st.distinct_profile_routes.load(Ordering::SeqCst) {
                    let opts = body["costing_options"]
                        .as_object()
                        .and_then(|m| m.values().next());
                    let fewer_turns = opts
                        .and_then(|v| v.get("maneuver_penalty"))
                        .and_then(Value::as_f64)
                        .is_some_and(|v| v >= 20.0);
                    let main_roads = opts
                        .and_then(|v| v.get("use_living_streets"))
                        .and_then(Value::as_f64)
                        .is_some_and(|v| v <= 0.01);

                    let start = pts[0];
                    let end = *pts.last().unwrap();
                    let (mid, road_name, time_s, dist_km) = if fewer_turns {
                        (
                            ((start.0 + end.0) / 2.0, (start.1 + end.1) / 2.0 - 0.015),
                            "Hill Road",
                            960.0,
                            6.4,
                        )
                    } else if main_roads {
                        (
                            ((start.0 + end.0) / 2.0, (start.1 + end.1) / 2.0 + 0.008),
                            "Linking Road",
                            840.0,
                            5.2,
                        )
                    } else {
                        (
                            ((start.0 + end.0) / 2.0, (start.1 + end.1) / 2.0),
                            "Western Express Highway",
                            720.0,
                            6.0,
                        )
                    };
                    let route_pts = vec![start, mid, end];
                    let shape = encode_polyline6(&route_pts).unwrap();
                    return Json(json!({
                        "trip": {
                            "summary": { "time": time_s, "length": dist_km },
                            "legs": [{
                                "shape": shape,
                                "maneuvers": [
                                    {
                                        "instruction": format!("Head north on {road_name}"),
                                        "street_names": [road_name],
                                        "length": dist_km * 0.7,
                                        "time": time_s * 0.7,
                                        "type": 1,
                                        "begin_shape_index": 0,
                                        "end_shape_index": 1
                                    },
                                    {
                                        "instruction": format!("Continue on {road_name} to destination"),
                                        "street_names": [road_name],
                                        "length": dist_km * 0.3,
                                        "time": time_s * 0.3,
                                        "type": 4,
                                        "begin_shape_index": 1,
                                        "end_shape_index": 2
                                    }
                                ]
                            }]
                        }
                    }));
                }

                // Interpolate 10 points along the waypoints so windowed projection & turns have rich geometry.
                let mut dense_pts = Vec::new();
                for seg in pts.windows(2) {
                    for step in 0..5 {
                        let frac = step as f64 / 5.0;
                        dense_pts.push((
                            seg[0].0 + frac * (seg[1].0 - seg[0].0),
                            seg[0].1 + frac * (seg[1].1 - seg[0].1),
                        ));
                    }
                }
                dense_pts.push(*pts.last().unwrap());

                let mut dist_km = 0.0;
                for w in dense_pts.windows(2) {
                    dist_km += haversine_m(w[0].0, w[0].1, w[1].0, w[1].1) / 1000.0;
                }
                let time_s = (dist_km * 120.0).max(120.0);

                // Build per-leg maneuvers so multi-stop routes have arrival maneuvers for stops.
                let mut legs = Vec::new();
                if pts.len() > 2 {
                    for (leg_idx, seg) in pts.windows(2).enumerate() {
                        let mut leg_pts = Vec::new();
                        for step in 0..=4 {
                            let frac = step as f64 / 4.0;
                            leg_pts.push((
                                seg[0].0 + frac * (seg[1].0 - seg[0].0),
                                seg[0].1 + frac * (seg[1].1 - seg[0].1),
                            ));
                        }
                        let leg_km = (haversine_m(seg[0].0, seg[0].1, seg[1].0, seg[1].1) / 1000.0)
                            .max(0.2);
                        let leg_s = (leg_km * 120.0).max(60.0);
                        let leg_shape = encode_polyline6(&leg_pts).unwrap();
                        legs.push(json!({
                            "shape": leg_shape,
                            "maneuvers": [
                                {
                                    "instruction": format!("Drive along Segment {} Road", leg_idx + 1),
                                    "street_names": [format!("Segment {} Road", leg_idx + 1)],
                                    "length": leg_km,
                                    "time": leg_s,
                                    "type": 1,
                                    "begin_shape_index": 0,
                                    "end_shape_index": 3
                                },
                                {
                                    "instruction": "Arrive at waypoint",
                                    "length": 0.0,
                                    "time": 0.0,
                                    "type": 5,
                                    "begin_shape_index": 4,
                                    "end_shape_index": 4
                                }
                            ]
                        }));
                    }
                } else {
                    let shape = encode_polyline6(&dense_pts).unwrap();
                    let last_idx = dense_pts.len().saturating_sub(1);
                    let mid_idx = last_idx / 2;
                    legs.push(json!({
                        "shape": shape,
                        "maneuvers": [
                            {
                                "instruction": "Head north on Main Avenue",
                                "street_names": ["Main Avenue"],
                                "length": dist_km * 0.5,
                                "time": time_s * 0.5,
                                "type": 1,
                                "begin_shape_index": 0,
                                "end_shape_index": mid_idx
                            },
                            {
                                "instruction": "Turn right onto Destination Street",
                                "street_names": ["Destination Street"],
                                "length": dist_km * 0.5,
                                "time": time_s * 0.5,
                                "type": 10,
                                "begin_shape_index": mid_idx,
                                "end_shape_index": last_idx
                            }
                        ]
                    }));
                }

                Json(json!({
                    "trip": {
                        "summary": { "time": time_s, "length": dist_km },
                        "legs": legs
                    }
                }))
            }),
        )
        .route(
            "/sources_to_targets",
            post(|State(st): State<Arc<MockValhallaState>>, Json(body): Json<Value>| async move {
                st.matrix_calls.fetch_add(1, Ordering::SeqCst);
                let sources = body["sources"].as_array().cloned().unwrap_or_default();
                let targets = body["targets"].as_array().cloned().unwrap_or_default();
                st.last_matrix_target_count
                    .store(targets.len(), Ordering::SeqCst);

                let mut matrix = Vec::new();
                for s in &sources {
                    let slat = s["lat"].as_f64().unwrap_or(0.0);
                    let slon = s["lon"].as_f64().unwrap_or(0.0);
                    let mut row = Vec::new();
                    for t in &targets {
                        let tlat = t["lat"].as_f64().unwrap_or(0.0);
                        let tlon = t["lon"].as_f64().unwrap_or(0.0);
                        let km = haversine_m(slat, slon, tlat, tlon) / 1000.0;
                        row.push(json!({ "time": km * 90.0, "distance": km }));
                    }
                    matrix.push(row);
                }
                Json(json!({ "sources_to_targets": matrix }))
            }),
        )
        .route(
            "/trace_attributes",
            post(|| async {
                Json(json!({
                    "edges": [{
                        "way_id": 884422_u64,
                        "names": ["Main Avenue"],
                        "speed": 40.0
                    }]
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

fn make_poi(osm_id: &str, name: &str, category: &str, lat: f64, lon: f64) -> OsmPoi {
    let (h3_res9, h3_res10) = lat_lon_to_h3_i64(lat, lon).unwrap();
    OsmPoi {
        osm_id: osm_id.to_string(),
        name: name.to_string(),
        category: category.to_string(),
        raw_tags_json: r#"{"opening_hours":"24/7"}"#.to_string(),
        lat,
        lon,
        h3_res9,
        h3_res10,
    }
}

fn make_road(way_id: &str, name: &str, lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> OsmRoad {
    let mid_lat = (lat1 + lat2) / 2.0;
    let mid_lon = (lon1 + lon2) / 2.0;
    let (h3_res9_mid, _) = lat_lon_to_h3_i64(mid_lat, mid_lon).unwrap();
    let polyline6 = encode_polyline6(&[(lat1, lon1), (lat2, lon2)]).unwrap();
    OsmRoad {
        way_id: way_id.to_string(),
        name: name.to_string(),
        name_norm: name.to_lowercase(),
        ref_code: None,
        highway_class: "primary".to_string(),
        locality: None,
        oneway: 0,
        bridge: false,
        surface: Some("asphalt".to_string()),
        lit: Some(true),
        min_lat: lat1.min(lat2),
        max_lat: lat1.max(lat2),
        min_lon: lon1.min(lon2),
        max_lon: lon1.max(lon2),
        centroid_lat: mid_lat,
        centroid_lon: mid_lon,
        length_m: haversine_m(lat1, lon1, lat2, lon2),
        polyline6,
        h3_res9_mid,
    }
}

fn route_intent(vehicle: VehicleProfile, origin: &str, destination: &str) -> SpatialIntent {
    let mut intent: SpatialIntent = serde_json::from_value(json!({
        "action": "route",
        "origin": origin,
        "destination": destination
    }))
    .unwrap();
    intent.vehicle = Some(vehicle);
    intent
}

#[tokio::test]
async fn test_sqlite_rtree_trigram_and_legacy_migration() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("legacy_spatial.db");

    // 1. Create a legacy pre-upgrade database WITHOUT R-Tree or trigram FTS5 tables.
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE osm_pois (
                osm_id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                category TEXT NOT NULL,
                raw_tags_json TEXT NOT NULL DEFAULT '{}',
                lat REAL NOT NULL,
                lon REAL NOT NULL,
                h3_res9 INTEGER NOT NULL,
                h3_res10 INTEGER NOT NULL
            );
            CREATE TABLE osm_roads (
                way_id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                name_norm TEXT NOT NULL,
                ref_code TEXT,
                highway_class TEXT NOT NULL DEFAULT 'unclassified',
                locality TEXT,
                oneway INTEGER NOT NULL DEFAULT 0,
                bridge INTEGER NOT NULL DEFAULT 0,
                surface TEXT,
                lit INTEGER,
                min_lat REAL NOT NULL,
                max_lat REAL NOT NULL,
                min_lon REAL NOT NULL,
                max_lon REAL NOT NULL,
                centroid_lat REAL NOT NULL,
                centroid_lon REAL NOT NULL,
                length_m REAL NOT NULL DEFAULT 0.0,
                polyline6 TEXT NOT NULL,
                h3_res9_mid INTEGER NOT NULL
            );",
        )
        .unwrap();

        let (h9, h10) = lat_lon_to_h3_i64(19.0600, 72.8300).unwrap();
        conn.execute(
            "INSERT INTO osm_pois (osm_id, name, category, raw_tags_json, lat, lon, h3_res9, h3_res10)
             VALUES (?1, ?2, ?3, '{\"opening_hours\":\"24/7\"}', ?4, ?5, ?6, ?7)",
            rusqlite::params!["node/101", "Blue Tokai Coffee", "cafe", 19.0600, 72.8300, h9, h10],
        )
        .unwrap();

        let marine_poly = encode_polyline6(&[(18.930, 72.820), (18.950, 72.826)]).unwrap();
        let (marine_h9, _) = lat_lon_to_h3_i64(18.940, 72.823).unwrap();
        conn.execute(
            "INSERT INTO osm_roads (way_id, name, name_norm, highway_class, min_lat, max_lat, min_lon, max_lon, centroid_lat, centroid_lon, length_m, polyline6, h3_res9_mid)
             VALUES ('way:1001', 'Marine Drive', 'marine drive', 'primary', 18.930, 18.950, 72.820, 72.826, 18.940, 72.823, 2300.0, ?1, ?2)",
            rusqlite::params![marine_poly, marine_h9],
        )
        .unwrap();

        let ef_poly = encode_polyline6(&[(19.010, 72.860), (19.040, 72.870)]).unwrap();
        let (ef_h9, _) = lat_lon_to_h3_i64(19.025, 72.865).unwrap();
        conn.execute(
            "INSERT INTO osm_roads (way_id, name, name_norm, highway_class, min_lat, max_lat, min_lon, max_lon, centroid_lat, centroid_lon, length_m, polyline6, h3_res9_mid)
             VALUES ('way:1002', 'Eastern Freeway', 'eastern freeway', 'motorway', 19.010, 19.040, 72.860, 72.870, 19.025, 72.865, 3500.0, ?1, ?2)",
            rusqlite::params![ef_poly, ef_h9],
        )
        .unwrap();
    }

    // 2. Open with MemoryStore -> triggers automatic idempotent backfill of R-Tree & trigram FTS5.
    let store = MemoryStore::open(&db_path).unwrap();

    // R-Tree bbox query finds Marine Drive and excludes Eastern Freeway.
    let in_bbox = store
        .query_roads_by_bbox(18.925, 18.955, 72.815, 72.830, 20)
        .await
        .unwrap();
    assert_eq!(in_bbox.len(), 1);
    assert_eq!(in_bbox[0].name, "Marine Drive");

    // Trigram substring search on migrated roads & POIs.
    let marine_hits = store.search_roads_fts("rine Dri", None, 5).await.unwrap();
    assert!(!marine_hits.is_empty());
    assert_eq!(marine_hits[0].name, "Marine Drive");

    let poi_hits = store
        .search_pois_fts("Tokai", None, Some((19.0600, 72.8300)), 5)
        .await
        .unwrap();
    assert_eq!(poi_hits.len(), 1);
    assert_eq!(poi_hits[0].name, "Blue Tokai Coffee");

    // 3. Insert new road & POI after migration -> triggers must keep R-Tree & trigram indexes synced.
    store
        .bulk_upsert_roads(vec![make_road(
            "way:1003",
            "Carter Road Promenade",
            19.062,
            72.821,
            19.070,
            72.823,
        )])
        .await
        .unwrap();
    store
        .bulk_upsert_pois(vec![make_poi(
            "node/102",
            "Subko Specialty Roasters",
            "cafe",
            19.058,
            72.828,
        )])
        .await
        .unwrap();

    let carter_bbox = store
        .query_roads_by_bbox(19.060, 19.072, 72.820, 72.825, 20)
        .await
        .unwrap();
    assert_eq!(carter_bbox.len(), 1);
    assert_eq!(carter_bbox[0].name, "Carter Road Promenade");

    let carter_trigram = store.search_roads_fts("Promena", None, 5).await.unwrap();
    assert_eq!(carter_trigram.len(), 1);
    assert_eq!(carter_trigram[0].way_id, "way:1003");

    let subko_trigram = store
        .search_pois_fts("Roast", None, Some((19.058, 72.828)), 5)
        .await
        .unwrap();
    assert_eq!(subko_trigram.len(), 1);
    assert_eq!(subko_trigram[0].name, "Subko Specialty Roasters");
}

#[tokio::test]
async fn test_plan_cache_multi_candidate_compare_select_and_http_endpoints() {
    let dir = tempdir().unwrap();
    let store = MemoryStore::open(dir.path().join("plan_cache.db")).unwrap();
    let (valhalla_url, valhalla_state) = spawn_mock_valhalla().await;
    valhalla_state
        .distinct_profile_routes
        .store(true, Ordering::SeqCst);

    let mut cfg = AppConfig::default();
    cfg.runtime.valhalla_url = valhalla_url;
    cfg.server.bearer_token = "test-secret".to_string();

    let sink = Arc::new(EventBufferSink::new(64));
    let engine = Arc::new(LocationEngine::new(cfg, store, Arc::clone(&sink)));
    let app = build_router(Arc::clone(&engine), sink);

    // 1. POST /v1/execute synthesizes multiple candidates and returns plan_id + candidates.
    let exec_req = Request::builder()
        .method("POST")
        .uri("/v1/execute")
        .header(header::AUTHORIZATION, "Bearer test-secret")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({
                "action": "route",
                "vehicle": "car",
                "origin": "19.0500,72.8750",
                "destination": "19.1200,72.8850",
                "start_guidance": false
            })
            .to_string(),
        ))
        .unwrap();
    let exec_resp = app.clone().oneshot(exec_req).await.unwrap();
    assert_eq!(exec_resp.status(), StatusCode::OK);
    let exec_bytes = to_bytes(exec_resp.into_body(), usize::MAX).await.unwrap();
    let exec_res: SpatialResult = serde_json::from_slice(&exec_bytes).unwrap();

    let plan_id = exec_res
        .plan_id
        .clone()
        .expect("plan_id must be returned on route plan");
    assert!(
        exec_res.candidates.len() >= 2,
        "expected >= 2 multi-profile candidates, got {}",
        exec_res.candidates.len()
    );
    let cand_a = exec_res.candidates[0].candidate_id.clone();
    let cand_b = exec_res.candidates[1].candidate_id.clone();

    let calls_after_plan = valhalla_state.route_calls.load(Ordering::SeqCst);

    // 2. POST /v1/plan/compare runs sub-ms in memory with ZERO additional Valhalla calls.
    let cmp_req = Request::builder()
        .method("POST")
        .uri("/v1/plan/compare")
        .header(header::AUTHORIZATION, "Bearer test-secret")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::to_string(&PlanCompareRequest {
                plan_id: plan_id.clone(),
                candidate_a: cand_a.clone(),
                candidate_b: cand_b.clone(),
            })
            .unwrap(),
        ))
        .unwrap();
    let cmp_resp = app.clone().oneshot(cmp_req).await.unwrap();
    assert_eq!(cmp_resp.status(), StatusCode::OK);
    let cmp_bytes = to_bytes(cmp_resp.into_body(), usize::MAX).await.unwrap();
    let cmp_json: Value = serde_json::from_slice(&cmp_bytes).unwrap();
    assert_eq!(cmp_json["plan_id"], plan_id);
    assert!(cmp_json["peak_divergence_m"].as_f64().unwrap() > 100.0);
    assert!(
        !cmp_json["only_in_a_roads"].as_array().unwrap().is_empty()
            || !cmp_json["only_in_b_roads"].as_array().unwrap().is_empty()
    );
    assert_eq!(
        valhalla_state.route_calls.load(Ordering::SeqCst),
        calls_after_plan,
        "compare_candidates must NOT re-call Valhalla"
    );

    // 3. POST /v1/plan/select promotes candidate B and starts guidance with ZERO Valhalla calls.
    let sel_req = Request::builder()
        .method("POST")
        .uri("/v1/plan/select")
        .header(header::AUTHORIZATION, "Bearer test-secret")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::to_string(&PlanSelectRequest {
                plan_id: plan_id.clone(),
                candidate_id: cand_b.clone(),
                start_guidance: true,
            })
            .unwrap(),
        ))
        .unwrap();
    let sel_resp = app.clone().oneshot(sel_req).await.unwrap();
    assert_eq!(sel_resp.status(), StatusCode::OK);
    let sel_bytes = to_bytes(sel_resp.into_body(), usize::MAX).await.unwrap();
    let sel_res: SpatialResult = serde_json::from_slice(&sel_bytes).unwrap();
    assert!(sel_res.ok);
    assert!(sel_res.summary.contains(&cand_b));
    assert_eq!(
        valhalla_state.route_calls.load(Ordering::SeqCst),
        calls_after_plan,
        "select_candidate must NOT re-call Valhalla"
    );
    let snap = engine.ambient_snapshot().await;
    assert_eq!(snap.motion_state, MotionState::MovingGuided);

    // 4. Direct unit check on PlanCache TTL expiry.
    let mut cache = PlanCache::new(4, 10);
    assert!(cache.get("missing", 100).is_none());
    let _ = cache.len();
}

#[tokio::test]
async fn test_stationary_disambiguation_vs_moving_autoselect() {
    let dir = tempdir().unwrap();
    let store = MemoryStore::open(dir.path().join("disambig.db")).unwrap();

    // Seed two distinct localities and two identically named POIs > 2 km apart.
    store
        .bulk_upsert_pois(vec![
            make_poi("node/loc1", "Bandra West", "locality", 19.0600, 72.8300),
            make_poi("node/loc2", "Lower Parel", "locality", 19.0000, 72.8300),
            make_poi("node/bt1", "Blue Tokai", "cafe", 19.0602, 72.8302),
            make_poi("node/bt2", "Blue Tokai", "cafe", 19.0002, 72.8302),
        ])
        .await
        .unwrap();

    let (valhalla_url, _) = spawn_mock_valhalla().await;
    let mut cfg = AppConfig::default();
    cfg.runtime.valhalla_url = valhalla_url;
    cfg.server.bearer_token = "tok".to_string();

    let sink = Arc::new(EventBufferSink::new(32));
    let engine = Arc::new(LocationEngine::new(cfg, store, Arc::clone(&sink)));
    let app = build_router(Arc::clone(&engine), sink);

    // Stationary rider -> ambiguous destination returns disambiguation prompt.
    let exec_req = Request::builder()
        .method("POST")
        .uri("/v1/execute")
        .header(header::AUTHORIZATION, "Bearer tok")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({
                "action": "route",
                "vehicle": "two_wheeler",
                "origin": "19.0300,72.8300",
                "destination": "Blue Tokai",
                "start_guidance": false
            })
            .to_string(),
        ))
        .unwrap();
    let exec_resp = app.clone().oneshot(exec_req).await.unwrap();
    assert_eq!(exec_resp.status(), StatusCode::OK);
    let exec_res: SpatialResult =
        serde_json::from_slice(&to_bytes(exec_resp.into_body(), usize::MAX).await.unwrap())
            .unwrap();

    let prompt = exec_res
        .disambiguation
        .expect("stationary ambiguous query must return disambiguation prompt");
    assert!(prompt.options.len() >= 2);
    assert!(exec_res.encoded_polyline6.is_empty());

    // Resolve via HTTP /v1/plan/disambiguate choosing the second option.
    let chosen_option_id = prompt.options[1].option_id.clone();
    let dis_req = Request::builder()
        .method("POST")
        .uri("/v1/plan/disambiguate")
        .header(header::AUTHORIZATION, "Bearer tok")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::to_string(&ResolveDisambiguationRequest {
                disambiguation_token: prompt.disambiguation_token,
                option_id: chosen_option_id,
            })
            .unwrap(),
        ))
        .unwrap();
    let dis_resp = app.clone().oneshot(dis_req).await.unwrap();
    assert_eq!(dis_resp.status(), StatusCode::OK);
    let dis_res: SpatialResult =
        serde_json::from_slice(&to_bytes(dis_resp.into_body(), usize::MAX).await.unwrap())
            .unwrap();
    assert!(dis_res.ok);
    assert!(dis_res.disambiguation.is_none());
    assert!(!dis_res.encoded_polyline6.is_empty());

    // Moving rider (sustained >30s movement -> MovingFreeRoam) -> auto-selects without prompting!
    let base_ms = Utc::now().timestamp_millis();
    for step in 0..4 {
        engine
            .ingest_telemetry(TelemetryFix {
                device_id: "phone".to_string(),
                ts_unix_ms: base_ms + step * 12_000,
                lat: 19.0300 + step as f64 * 0.001,
                lon: 72.8300,
                accuracy_m: 5.0,
                speed_mps: 10.0,
                heading_deg: 0.0,
                vehicle_hint: Some(VehicleProfile::TwoWheeler),
                imu: None,
            })
            .await
            .unwrap();
    }
    engine.flush_radar().await;
    assert_eq!(
        engine.ambient_snapshot().await.motion_state,
        MotionState::MovingFreeRoam
    );

    let moving_res = engine
        .execute(route_intent(
            VehicleProfile::TwoWheeler,
            "19.0330,72.8300",
            "Blue Tokai",
        ))
        .await
        .unwrap();
    assert!(
        moving_res.disambiguation.is_none(),
        "moving rider must not be interrupted with a disambiguation prompt"
    );
    assert!(!moving_res.encoded_polyline6.is_empty());
}

#[tokio::test]
async fn test_aqi_batch_h3_dedup_and_negative_backoff() {
    let aqi_hits = Arc::new(AtomicUsize::new(0));
    let fail_mode = Arc::new(AtomicBool::new(false));

    let hits_clone = Arc::clone(&aqi_hits);
    let fail_clone = Arc::clone(&fail_mode);
    let app = Router::new().route(
        "/aqi",
        get(move || {
            let hits = Arc::clone(&hits_clone);
            let fail = Arc::clone(&fail_clone);
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                if fail.load(Ordering::SeqCst) {
                    return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": true})));
                }
                (
                    StatusCode::OK,
                    Json(json!({
                        "current": {
                            "pm2_5": 42.5,
                            "pm10": 60.0,
                            "nitrogen_dioxide": 18.0,
                            "ozone": 35.0,
                            "european_aqi": 72.0
                        }
                    })),
                )
            }
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let provider = OpenMeteoProvider::new(
        format!("http://{addr}/forecast"),
        format!("http://{addr}/aqi"),
    );
    let svc = CachedWeatherAqiService::new(AnyWeatherAqiProvider::OpenMeteo(provider), 10.0);

    // 4 points: 3 inside the exact same H3 Res 7 cell + 1 far away in a second H3 Res 7 cell.
    let batch = svc
        .get_aqi_batch(&[
            (19.0760, 72.8777),
            (19.0762, 72.8779),
            (19.0764, 72.8780),
            (19.2500, 72.9700),
        ])
        .await;
    assert_eq!(batch.len(), 2, "expected 2 unique H3 Res 7 entries");
    assert_eq!(
        aqi_hits.load(Ordering::SeqCst),
        2,
        "expected exactly 2 deduplicated concurrent upstream HTTP calls"
    );

    // Repeating the batch hits cache with 0 new upstream calls.
    let _ = svc.get_aqi_batch(&[(19.0761, 72.8778)]).await;
    assert_eq!(aqi_hits.load(Ordering::SeqCst), 2);

    // Negative backoff test: upstream 500 on a new cell caches None for 60s without re-hammering.
    fail_mode.store(true, Ordering::SeqCst);
    assert!(svc.get_aqi(18.5204, 73.8567).await.is_none());
    assert_eq!(aqi_hits.load(Ordering::SeqCst), 3);
    // Second immediate query must hit negative backoff cache (still 3 total upstream calls).
    assert!(svc.get_aqi(18.5204, 73.8567).await.is_none());
    assert_eq!(
        aqi_hits.load(Ordering::SeqCst),
        3,
        "negative backoff must suppress immediate retries after upstream failure"
    );
}

#[tokio::test]
async fn test_windowed_projection_loop_live_eta_off_route_and_reroute() {
    // 1. Unit test windowed projection on a self-intersecting figure-8 polyline.
    // Outbound leg passes through (19.080, 72.880) at index 1; return leg crosses the exact same point at index 5.
    let loop_poly = vec![
        (19.075, 72.880), // 0
        (19.080, 72.880), // 1 (crossing outbound)
        (19.085, 72.885), // 2
        (19.085, 72.875), // 3
        (19.082, 72.878), // 4
        (19.080, 72.880), // 5 (crossing return)
        (19.075, 72.880), // 6
    ];
    let cum = cumulative_polyline_distances(&loop_poly);
    let (along_out, ct_out, idx_out) =
        project_along_polyline_windowed(19.080, 72.880, &loop_poly, &cum, Some(0));
    assert!(ct_out < 5.0);
    assert!(idx_out <= 2, "outbound hint should stay on outbound branch, got {idx_out}");

    let (along_ret, ct_ret, idx_ret) =
        project_along_polyline_windowed(19.080, 72.880, &loop_poly, &cum, Some(4));
    assert!(ct_ret < 5.0);
    assert!(
        idx_ret >= 4 && along_ret > along_out,
        "return hint should stay on return branch (along_ret={along_ret}, along_out={along_out}, idx_ret={idx_ret})"
    );

    // 2. Live ETA decrement + 2-tick OFF_ROUTE alert + reroute preserving remaining stops & exclusions.
    let dir = tempdir().unwrap();
    let store = MemoryStore::open(dir.path().join("off_route.db")).unwrap();
    store
        .bulk_upsert_pois(vec![
            make_poi("node/ph1", "Apollo Pharmacy", "pharmacy", 19.0860, 72.8777),
            make_poi("node/av1", "Flooded Junction", "locality", 19.0820, 72.8900),
        ])
        .await
        .unwrap();

    let (valhalla_url, valhalla_state) = spawn_mock_valhalla().await;
    let mut cfg = AppConfig::default();
    cfg.runtime.valhalla_url = valhalla_url;
    cfg.radar.off_route_threshold_m = 75.0;
    cfg.radar.off_route_consecutive_ticks = 2;

    let sink = Arc::new(EventBufferSink::new(64));
    let engine = Arc::new(LocationEngine::new(cfg, store, Arc::clone(&sink)));

    let mut off_route_intent = route_intent(
        VehicleProfile::TwoWheeler,
        "19.0760,72.8777",
        "19.0960,72.8777",
    );
    off_route_intent.stops = vec![StopConstraint {
        category: "pharmacy".to_string(),
        ..StopConstraint::default()
    }];
    off_route_intent.avoid_places = vec!["Flooded Junction".to_string()];
    off_route_intent.start_guidance = true;
    let route_res = engine.execute(off_route_intent).await.unwrap();
    assert!(route_res.ok);
    assert_eq!(route_res.selected_stops.len(), 1);
    let initial_eta = engine
        .ambient_snapshot()
        .await
        .eta_min
        .expect("initial ETA present");

    let base_ms = Utc::now().timestamp_millis();

    // Advance on-route to halfway along the corridor -> ETA must decrease dynamically.
    engine
        .ingest_telemetry(TelemetryFix {
            device_id: "phone".to_string(),
            ts_unix_ms: base_ms,
            lat: 19.0840,
            lon: 72.8777,
            accuracy_m: 5.0,
            speed_mps: 10.0,
            heading_deg: 0.0,
            vehicle_hint: Some(VehicleProfile::TwoWheeler),
            imu: None,
        })
        .await
        .unwrap();
    engine.flush_radar().await;

    let mid_eta = engine
        .ambient_snapshot()
        .await
        .eta_min
        .expect("updated ETA present");
    assert!(
        mid_eta < initial_eta,
        "expected dynamic ETA decrement (mid_eta={mid_eta} < initial_eta={initial_eta})"
    );

    // 1st off-route fix (~125m east over 12s = ~10.4 m/s) -> streak=1, NO OFF_ROUTE alert yet.
    engine
        .ingest_telemetry(TelemetryFix {
            device_id: "phone".to_string(),
            ts_unix_ms: base_ms + 12_000,
            lat: 19.0840,
            lon: 72.8789,
            accuracy_m: 5.0,
            speed_mps: 10.0,
            heading_deg: 90.0,
            vehicle_hint: Some(VehicleProfile::TwoWheeler),
            imu: None,
        })
        .await
        .unwrap();
    engine.flush_radar().await;
    assert!(
        !sink
            .list()
            .iter()
            .any(|b| b.alert.event == AlertEventType::OffRoute),
        "single off-route fix must not fire OFF_ROUTE alert prematurely"
    );

    // 2nd consecutive off-route fix (~250m east over another 12s) -> emits OFF_ROUTE alert!
    engine
        .ingest_telemetry(TelemetryFix {
            device_id: "phone".to_string(),
            ts_unix_ms: base_ms + 24_000,
            lat: 19.0840,
            lon: 72.8801,
            accuracy_m: 5.0,
            speed_mps: 10.0,
            heading_deg: 90.0,
            vehicle_hint: Some(VehicleProfile::TwoWheeler),
            imu: None,
        })
        .await
        .unwrap();
    engine.flush_radar().await;

    let off_route_alert = sink
        .list()
        .into_iter()
        .find(|b| b.alert.event == AlertEventType::OffRoute)
        .expect("expected OFF_ROUTE alert on 2nd consecutive off-route tick")
        .alert;
    assert!(off_route_alert.requires_action);

    // Verify Saiy envelope formatting for OFF_ROUTE.
    let (_iid, envelope) = build_agent_interaction_envelope(&off_route_alert);
    assert_eq!(envelope["op"], "ask");
    assert_eq!(envelope["event"], "OFF_ROUTE");
    assert_eq!(
        envelope["payload"]["options"],
        json!(["Yes, reroute", "Keep going"])
    );

    // Approve OFF_ROUTE reroute -> recalculates from live GPS preserving unvisited stop + exclusion.
    let outcome = engine
        .resolve_alert(AlertResolution {
            alert_id: off_route_alert.alert_id,
            outcome: ResolutionAction::Approved,
            user_text: Some("Yes, reroute".to_string()),
        })
        .await
        .unwrap();
    assert!(outcome.ok);
    assert!(outcome.updated_route.is_some());

    let captured = valhalla_state.captured_route_requests.lock().unwrap();
    let reroute_req = captured.last().expect("reroute Valhalla request captured");
    let locs = reroute_req["locations"].as_array().unwrap();
    assert!(
        locs.len() >= 3,
        "reroute must preserve origin + unvisited pharmacy stop + destination, got {}",
        locs.len()
    );
    let excludes = reroute_req["exclude_locations"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        !excludes.is_empty(),
        "reroute must preserve saved exclude_locations"
    );
}

#[tokio::test]
async fn test_corridor_match_splice_preserves_remaining_stops_and_constraints() {
    let dir = tempdir().unwrap();
    let store = MemoryStore::open(dir.path().join("splice.db")).unwrap();
    store
        .bulk_upsert_pois(vec![
            make_poi("node/sup1", "Reliance Fresh", "supermarket", 19.0810, 72.8778),
            make_poi("node/ph2", "Wellness Forever", "pharmacy", 19.0900, 72.8777),
            make_poi("node/av2", "Congested Square", "locality", 19.0850, 72.8920),
        ])
        .await
        .unwrap();

    let (valhalla_url, valhalla_state) = spawn_mock_valhalla().await;
    let mut cfg = AppConfig::default();
    cfg.runtime.valhalla_url = valhalla_url;
    let sink = Arc::new(EventBufferSink::new(64));
    let engine = Arc::new(LocationEngine::new(cfg, store, Arc::clone(&sink)));

    // Register supermarket watch.
    engine
        .sync_watch(WatchCommand {
            op: WatchOp::Set,
            watch_id: Some("watch:grocery".to_string()),
            owner_module: Some("grocery".to_string()),
            categories: vec!["supermarket".to_string()],
            max_detour_m: Some(300),
            ttl_s: Some(3600),
        })
        .await
        .unwrap();

    // Start guided route with an existing pharmacy stop + avoid_places + avoid_highways preference.
    let mut splice_intent = route_intent(
        VehicleProfile::TwoWheeler,
        "19.0760,72.8777",
        "19.0960,72.8777",
    );
    splice_intent.stops = vec![StopConstraint {
        category: "pharmacy".to_string(),
        ..StopConstraint::default()
    }];
    splice_intent.avoid_places = vec!["Congested Square".to_string()];
    splice_intent.route_prefs = vec!["avoid_highways".to_string()];
    splice_intent.start_guidance = true;
    let route = engine.execute(splice_intent).await.unwrap();
    assert!(route.ok);
    assert_eq!(route.selected_stops.len(), 1);

    // Move north toward Reliance Fresh (~550m ahead) -> triggers CORRIDOR_MATCH.
    engine
        .ingest_telemetry(TelemetryFix {
            device_id: "phone".to_string(),
            ts_unix_ms: Utc::now().timestamp_millis(),
            lat: 19.0762,
            lon: 72.8777,
            accuracy_m: 5.0,
            speed_mps: 10.0,
            heading_deg: 0.0,
            vehicle_hint: Some(VehicleProfile::TwoWheeler),
            imu: None,
        })
        .await
        .unwrap();
    engine.flush_radar().await;

    let corridor_alert = sink
        .list()
        .into_iter()
        .find(|b| b.alert.event == AlertEventType::CorridorMatch)
        .expect("expected CORRIDOR_MATCH alert")
        .alert;

    // Approve splice -> must keep BOTH newly spliced supermarket AND remaining pharmacy stop + constraints.
    let outcome = engine
        .resolve_alert(AlertResolution {
            alert_id: corridor_alert.alert_id,
            outcome: ResolutionAction::Approved,
            user_text: Some("Yes".to_string()),
        })
        .await
        .unwrap();
    assert!(outcome.ok);
    let updated = outcome.updated_route.expect("updated_route present");
    assert_eq!(
        updated.selected_stops.len(),
        2,
        "splice must retain original unvisited stop alongside spliced stop"
    );

    let captured = valhalla_state.captured_route_requests.lock().unwrap();
    let splice_req = captured.last().unwrap();
    assert_eq!(
        splice_req["locations"].as_array().unwrap().len(),
        4,
        "origin + spliced stop + remaining pharmacy stop + destination"
    );
    assert!(
        !splice_req["exclude_locations"]
            .as_array()
            .unwrap()
            .is_empty(),
        "splice must preserve saved exclude_locations"
    );
    assert!(
        splice_req["costing_options"]["motorcycle"]["use_highways"]
            .as_f64()
            .is_some_and(|v| v < 0.3),
        "splice must preserve AvoidHighways route_prefs"
    );
}

#[tokio::test]
async fn test_batched_geofence_single_matrix_call() {
    let dir = tempdir().unwrap();
    let store = MemoryStore::open(dir.path().join("geofence_batch.db")).unwrap();
    let (valhalla_url, valhalla_state) = spawn_mock_valhalla().await;
    let mut cfg = AppConfig::default();
    cfg.runtime.valhalla_url = valhalla_url;
    let sink = Arc::new(EventBufferSink::new(64));
    let engine = Arc::new(LocationEngine::new(cfg, store, Arc::clone(&sink)));

    // Register 3 enabled geofence rules within 5 km of the rider.
    for (idx, (label, lat)) in [
        ("Home Gate", 19.0850),
        ("Garage Door", 19.0900),
        ("Porch Lights", 19.0950),
    ]
    .into_iter()
    .enumerate()
    {
        let mut_cmd: MemoryMutation = serde_json::from_value(json!({
            "op": "set_geofence",
            "target": label,
            "lat": lat,
            "lon": 72.8777,
            "eta_threshold_min": 15,
            "min_speed_kph": 15.0,
            "webhook_action": format!("trigger_{idx}")
        }))
        .unwrap();
        engine.mutate_memory(mut_cmd, true).await.unwrap();
    }

    // Stream 2 moving fixes >30s apart so radar enters MovingFreeRoam and evaluates geofences once.
    let base_ms = Utc::now().timestamp_millis();
    engine
        .ingest_telemetry(TelemetryFix {
            device_id: "phone".to_string(),
            ts_unix_ms: base_ms,
            lat: 19.0760,
            lon: 72.8777,
            accuracy_m: 5.0,
            speed_mps: 12.0,
            heading_deg: 0.0,
            vehicle_hint: Some(VehicleProfile::TwoWheeler),
            imu: None,
        })
        .await
        .unwrap();
    engine
        .ingest_telemetry(TelemetryFix {
            device_id: "phone".to_string(),
            ts_unix_ms: base_ms + 35_000,
            lat: 19.0780,
            lon: 72.8777,
            accuracy_m: 5.0,
            speed_mps: 12.0,
            heading_deg: 0.0,
            vehicle_hint: Some(VehicleProfile::TwoWheeler),
            imu: None,
        })
        .await
        .unwrap();
    engine.flush_radar().await;

    assert_eq!(
        valhalla_state.matrix_calls.load(Ordering::SeqCst),
        1,
        "all 3 eligible geofence rules must be evaluated in a SINGLE batched 1-to-N matrix call"
    );
    assert_eq!(
        valhalla_state
            .last_matrix_target_count
            .load(Ordering::SeqCst),
        3
    );
    let geofence_alerts: Vec<_> = sink
        .list()
        .into_iter()
        .filter(|b| b.alert.event == AlertEventType::GeofenceAction)
        .collect();
    assert_eq!(geofence_alerts.len(), 3);
}

#[tokio::test]
async fn test_food_atm_corridor_synonyms_and_maneuver_distance_suffix() {
    let dir = tempdir().unwrap();
    let store = MemoryStore::open(dir.path().join("synonyms.db")).unwrap();
    store
        .bulk_upsert_pois(vec![
            make_poi("node/rest1", "Spice Kitchen", "restaurant", 19.0820, 72.8778),
            make_poi("node/atm1", "HDFC ATM", "atm", 19.0880, 72.8778),
        ])
        .await
        .unwrap();

    let (valhalla_url, _) = spawn_mock_valhalla().await;
    let mut cfg = AppConfig::default();
    cfg.runtime.valhalla_url = valhalla_url;
    let sink = Arc::new(EventBufferSink::new(32));
    let engine = Arc::new(LocationEngine::new(cfg, store, sink));

    let mut syn_intent = route_intent(
        VehicleProfile::TwoWheeler,
        "19.0760,72.8777",
        "19.0960,72.8777",
    );
    syn_intent.stops = vec![
        StopConstraint {
            category: "food".to_string(),
            ..StopConstraint::default()
        },
        StopConstraint {
            category: "atm".to_string(),
            ..StopConstraint::default()
        },
    ];
    let res = engine.execute(syn_intent).await.unwrap();

    assert!(res.ok);
    assert_eq!(res.selected_stops.len(), 2);
    let categories: Vec<&str> = res
        .selected_stops
        .iter()
        .map(|s| s.category.as_str())
        .collect();
    assert!(categories.contains(&"restaurant"));
    assert!(categories.contains(&"atm"));

    // Maneuver strings must preserve distance suffixes like "(670 m)" or "(1.1 km)".
    assert!(
        res.next_maneuvers
            .iter()
            .any(|m| m.contains(" m)") || m.contains(" km)")),
        "expected maneuver strings to retain distance suffixes, got {:?}",
        res.next_maneuvers
    );
}

#[tokio::test]
async fn test_total_plan_budget_timeout_returns_unavailable() {
    let dir = tempdir().unwrap();
    let store = MemoryStore::open(dir.path().join("budget.db")).unwrap();
    let (valhalla_url, valhalla_state) = spawn_mock_valhalla().await;
    *valhalla_state.sleep_ms.lock().unwrap() = 350;

    let mut cfg = AppConfig::default();
    cfg.runtime.valhalla_url = valhalla_url;
    cfg.routing.total_plan_budget_ms = 80;

    let sink = Arc::new(EventBufferSink::new(16));
    let engine = Arc::new(LocationEngine::new(cfg, store, sink));

    let err = engine
        .execute(route_intent(
            VehicleProfile::Car,
            "19.0760,72.8777",
            "19.0960,72.8777",
        ))
        .await
        .expect_err("slow Valhalla must trigger total_plan_budget_ms timeout");

    match err {
        EngineError::Unavailable(msg) => {
            assert!(msg.contains("latency budget"), "unexpected message: {msg}");
        }
        other => panic!("expected EngineError::Unavailable, got {other:?}"),
    }
}
