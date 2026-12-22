//! Integration and unit tests for constraint-aware multi-stop VRP errand sequencing
//! (exact Held-Karp DP for N <= 8 with First/Last precedence and before_hhmm deadlines)
//! and GeoJSON-to-H3 Resolution 9 Dynamic Time-Space Prism isochrone reachability.

use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use location::types::{
    IntentAction, OsmPoi, SpatialIntent, StopConstraint, StopOrder, TelemetryFix, VehicleProfile,
    WatchCommand, WatchOp, haversine_m,
};
use location::{
    AppConfig, DEFAULT_STOP_SERVICE_MIN, EventBufferSink, LocationEngine, MemoryStore, VrpStop,
    encode_polyline6, geojson_isochrone_to_h3_res9, lat_lon_to_h3_i64, solve_vrp,
};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::net::TcpListener;

#[derive(Default)]
struct MockValhallaState {
    isochrone_requests: Mutex<Vec<Value>>,
}

async fn spawn_mock_valhalla() -> (String, Arc<MockValhallaState>) {
    let state = Arc::new(MockValhallaState::default());

    let app = Router::new()
        .route("/status", get(|| async { Json(json!({ "version": "3.5.0" })) }))
        .route(
            "/route",
            post(|Json(body): Json<Value>| async move {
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
                                { "instruction": "Continue along corridor", "length": dist_km }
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
                        // 30 km/h => 120 s/km
                        row.push(json!({ "time": km * 120.0, "distance": km }));
                    }
                    matrix.push(row);
                }
                Json(json!({ "sources_to_targets": matrix }))
            }),
        )
        .route(
            "/isochrone",
            post(|State(st): State<Arc<MockValhallaState>>, Json(body): Json<Value>| async move {
                st.isochrone_requests.lock().unwrap().push(body.clone());
                let loc = &body["locations"][0];
                let lat = loc["lat"].as_f64().unwrap_or(19.0760);
                let lon = loc["lon"].as_f64().unwrap_or(72.8777);
                let minutes = body["contours"][0]["time"].as_f64().unwrap_or(10.0);
                // Build a realistic bounding diamond/box (~0.0025 deg per minute ~275 m/min)
                let delta = (minutes * 0.0022).clamp(0.004, 0.05);

                Json(json!({
                    "type": "FeatureCollection",
                    "features": [{
                        "type": "Feature",
                        "properties": { "contour": minutes },
                        "geometry": {
                            "type": "Polygon",
                            "coordinates": [[
                                [lon - delta, lat - delta],
                                [lon + delta, lat - delta],
                                [lon + delta, lat + delta],
                                [lon - delta, lat + delta],
                                [lon - delta, lat - delta]
                            ]]
                        }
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

fn seed_engine(valhalla_url: String, db_path: std::path::PathBuf) -> LocationEngine<EventBufferSink> {
    let mut cfg = AppConfig::default();
    cfg.runtime.valhalla_url = valhalla_url;
    cfg.runtime.db_path = db_path.to_string_lossy().to_string();
    cfg.feeds.weather_aqi_enabled = false;
    let store = MemoryStore::open(&db_path).unwrap();
    let sink = Arc::new(EventBufferSink::new(50));
    let engine = LocationEngine::new(cfg, store, sink);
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

/// Verifies First/Last precedence constraints, `before_hhmm` deadline sequencing with 5-min dwell,
/// and explicit conflict explanations when a deadline is infeasible (both pure VRP and end-to-end).
#[tokio::test]
async fn test_vrp_precedence_and_deadline() {
    // 1. Pure VRP solver check:
    // Nodes: 0=Origin, 1=Supermarket(Last), 2=Bakery(Any, no deadline), 3=Pharmacy(Any, deadline 18 min), 4=Dest
    // Bakery is closer to origin (2 min) than Pharmacy (8 min), but visiting Bakery first (2 + 5 dwell + 8 + 5 = 20 min)
    // would miss Pharmacy's 18-minute deadline. Exact DP must visit Pharmacy first (8 + 5 = 13 <= 18), then Bakery, then Supermarket (Last).
    let stops = vec![
        VrpStop {
            label: "Cold Groceries".to_string(),
            order: StopOrder::Last,
            deadline_rel_min: None,
            deadline_display: None,
            service_min: DEFAULT_STOP_SERVICE_MIN,
        },
        VrpStop {
            label: "Corner Bakery".to_string(),
            order: StopOrder::Any,
            deadline_rel_min: None,
            deadline_display: None,
            service_min: DEFAULT_STOP_SERVICE_MIN,
        },
        VrpStop {
            label: "Apollo Pharmacy".to_string(),
            order: StopOrder::Any,
            deadline_rel_min: Some(18.0),
            deadline_display: Some("17:18".to_string()),
            service_min: DEFAULT_STOP_SERVICE_MIN,
        },
    ];
    let matrix = vec![
        // to:  O    S0   S1   S2   D
        vec![0.0, 1.0, 2.0, 8.0, 20.0], // Origin
        vec![1.0, 0.0, 4.0, 6.0, 3.0],  // S0: Cold Groceries (Last)
        vec![2.0, 4.0, 0.0, 8.0, 12.0], // S1: Corner Bakery
        vec![8.0, 6.0, 5.0, 0.0, 10.0], // S2: Apollo Pharmacy (deadline 18)
        vec![20.0, 3.0, 12.0, 10.0, 0.0],
    ];

    let sol = solve_vrp(&stops, &matrix);
    assert!(sol.feasible, "expected feasible schedule, got {:?}", sol.conflict_reason);
    assert_eq!(sol.ordered_indices, vec![2, 1, 0], "Pharmacy -> Bakery -> Cold Groceries(Last)");
    assert!(sol.completion_times_min[0] <= 18.0);

    // Tightening Pharmacy's deadline to 10 min makes it impossible (8 min travel + 5 min dwell = 13 min)
    let mut impossible_stops = stops.clone();
    impossible_stops[2].deadline_rel_min = Some(10.0);
    impossible_stops[2].deadline_display = Some("17:10".to_string());
    let bad = solve_vrp(&impossible_stops, &matrix);
    assert!(!bad.feasible);
    let reason = bad.conflict_reason.expect("infeasible VRP must explain conflict");
    assert!(reason.contains("Apollo Pharmacy"));
    assert!(reason.contains("17:10"));

    // 2. End-to-end LocationEngine::execute test with 3 corridor stops & deterministic depart_at = 17:00
    let (valhalla_url, _) = spawn_mock_valhalla().await;
    let dir = tempdir().unwrap();
    let engine = seed_engine(valhalla_url, dir.path().join("vrp.db"));

    // Corridor from (19.0760, 72.8777) north to (19.1160, 72.8777)
    let (f_r9, f_r10) = lat_lon_to_h3_i64(19.0840, 72.8777).unwrap();
    let (p_r9, p_r10) = lat_lon_to_h3_i64(19.0940, 72.8777).unwrap();
    let (s_r9, s_r10) = lat_lon_to_h3_i64(19.1040, 72.8777).unwrap();
    engine
        .memory()
        .bulk_upsert_pois(vec![
            OsmPoi {
                osm_id: "node:fuel_1".to_string(),
                name: "HP Petrol Pump".to_string(),
                category: "fuel".to_string(),
                raw_tags_json: "{}".to_string(),
                lat: 19.0840,
                lon: 72.8777,
                h3_res9: f_r9,
                h3_res10: f_r10,
            },
            OsmPoi {
                osm_id: "node:pharm_1".to_string(),
                name: "Apollo Pharmacy".to_string(),
                category: "pharmacy".to_string(),
                raw_tags_json: "{}".to_string(),
                lat: 19.0940,
                lon: 72.8777,
                h3_res9: p_r9,
                h3_res10: p_r10,
            },
            OsmPoi {
                osm_id: "node:mart_1".to_string(),
                name: "Nature Basket".to_string(),
                category: "supermarket".to_string(),
                raw_tags_json: "{}".to_string(),
                lat: 19.1040,
                lon: 72.8777,
                h3_res9: s_r9,
                h3_res10: s_r10,
            },
        ])
        .await
        .unwrap();

    // Feasible multi-stop errand request (input order intentionally scrambled)
    let mut intent = base_intent(IntentAction::Route);
    intent.destination = Some("19.1160,72.8777".to_string());
    intent.depart_at = Some("17:00".to_string());
    intent.max_detour_min = Some(10.0);
    intent.stops = vec![
        StopConstraint {
            category: "supermarket".to_string(),
            order: StopOrder::Last,
            ..Default::default()
        },
        StopConstraint {
            category: "pharmacy".to_string(),
            order: StopOrder::Any,
            before_hhmm: Some("17:30".to_string()),
            ..Default::default()
        },
        StopConstraint {
            category: "fuel".to_string(),
            order: StopOrder::First,
            ..Default::default()
        },
    ];

    let ok_res = engine.execute(intent.clone()).await.unwrap();
    assert!(ok_res.ok);
    assert!(ok_res.feasible, "expected feasible errand chain, got: {}", ok_res.summary);
    let names: Vec<&str> = ok_res.selected_stops.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, vec!["HP Petrol Pump", "Apollo Pharmacy", "Nature Basket"]);

    // Infeasible deadline (17:02 cannot satisfy fuel first + travel + 5-min dwell at pharmacy)
    intent.stops[1].before_hhmm = Some("17:02".to_string());
    let fail_res = engine.execute(intent).await.unwrap();
    assert!(fail_res.ok);
    assert!(!fail_res.feasible, "impossible deadline must set feasible = false");
    assert!(fail_res.summary.contains("Apollo Pharmacy"));
    assert!(fail_res.summary.contains("17:02"));
}

/// Verifies exact Held-Karp DP outperforms greedy nearest-neighbor on a multi-stop asymmetric graph.
#[test]
fn test_vrp_exact_optimal_multi_stop_order() {
    // 4 stops where greedy from Origin picks S0 (cost 1) then faces expensive jump (20),
    // while optimal order visits S1 -> S2 -> S3 -> S0 -> Dest cleanly.
    let stops: Vec<VrpStop> = (0..4)
        .map(|i| VrpStop {
            label: format!("Stop {i}"),
            order: StopOrder::Any,
            deadline_rel_min: None,
            deadline_display: None,
            service_min: 2.0,
        })
        .collect();

    let matrix = vec![
        // to:   O     0     1     2     3     D
        vec![0.0,  1.0,  2.0, 15.0, 15.0, 50.0], // Origin
        vec![1.0,  0.0, 20.0, 20.0, 20.0,  2.0], // S0 (cheap to Dest, expensive to others)
        vec![2.0, 20.0,  0.0,  2.0, 20.0, 20.0], // S1 -> S2
        vec![15.0, 20.0, 2.0,  0.0,  2.0, 20.0], // S2 -> S3
        vec![15.0,  2.0, 20.0, 2.0,  0.0, 20.0], // S3 -> S0
        vec![50.0,  2.0, 20.0, 20.0, 20.0,  0.0],
    ];

    let sol = solve_vrp(&stops, &matrix);
    assert!(sol.feasible);
    assert_eq!(sol.ordered_indices, vec![1, 2, 3, 0]);
    // Travel: 2 + 2 + 2 + 2 + 2 = 10 min + 4 * 2 min dwell = 18.0 min
    assert!((sol.total_duration_min - 18.0).abs() < 1e-6);
}

/// Verifies GeoJSON-to-H3 Res 9 polyfill, single-anchor isochrone intersection with `active_watches`,
/// and dual-anchor A-to-B Time-Space Prism intersection (forward + reverse isochrone).
#[tokio::test]
async fn test_isochrone_time_space_prism_and_watch_intersection() {
    let (valhalla_url, mock_state) = spawn_mock_valhalla().await;
    let dir = tempdir().unwrap();
    let engine = seed_engine(valhalla_url, dir.path().join("prism.db"));

    // Sanity-check pure GeoJSON -> H3 Res 9 polyfill helper
    let sample_poly = json!({
        "type": "FeatureCollection",
        "features": [{
            "type": "Feature",
            "geometry": {
                "type": "Polygon",
                "coordinates": [[
                    [72.870, 19.070],
                    [72.885, 19.070],
                    [72.885, 19.085],
                    [72.870, 19.085],
                    [72.870, 19.070]
                ]]
            }
        }]
    });
    let (cells, polys) = geojson_isochrone_to_h3_res9(&sample_poly);
    assert!(!cells.is_empty(), "GeoJSON polygon should tile into H3 Res 9 cells");
    assert_eq!(polys.len(), 1);

    // Seed 3 supermarkets:
    // - "Midpoint Mart" at (19.0830, 72.8777): inside BOTH A (19.0760) and B (19.0900) 10-min contours
    // - "South Mart" at (19.0660, 72.8777): inside A only, outside B's reverse contour
    // - "Far North Mart" at (19.1600, 72.8777): outside both contours
    let (m_r9, m_r10) = lat_lon_to_h3_i64(19.0830, 72.8777).unwrap();
    let (s_r9, s_r10) = lat_lon_to_h3_i64(19.0660, 72.8777).unwrap();
    let (f_r9, f_r10) = lat_lon_to_h3_i64(19.1600, 72.8777).unwrap();
    engine
        .memory()
        .bulk_upsert_pois(vec![
            OsmPoi {
                osm_id: "node:mid_mart".to_string(),
                name: "Midpoint Mart".to_string(),
                category: "supermarket".to_string(),
                raw_tags_json: r#"{"opening_hours":"24/7"}"#.to_string(),
                lat: 19.0830,
                lon: 72.8777,
                h3_res9: m_r9,
                h3_res10: m_r10,
            },
            OsmPoi {
                osm_id: "node:south_mart".to_string(),
                name: "South Mart".to_string(),
                category: "supermarket".to_string(),
                raw_tags_json: r#"{"opening_hours":"24/7"}"#.to_string(),
                lat: 19.0660,
                lon: 72.8777,
                h3_res9: s_r9,
                h3_res10: s_r10,
            },
            OsmPoi {
                osm_id: "node:far_mart".to_string(),
                name: "Far North Mart".to_string(),
                category: "supermarket".to_string(),
                raw_tags_json: r#"{"opening_hours":"24/7"}"#.to_string(),
                lat: 19.1600,
                lon: 72.8777,
                h3_res9: f_r9,
                h3_res10: f_r10,
            },
        ])
        .await
        .unwrap();

    // Register active grocery watch so category-less isochrone automatically intersects watched categories
    engine
        .sync_watch(WatchCommand {
            op: WatchOp::Set,
            watch_id: Some("watch:grocery".to_string()),
            owner_module: Some("grocery".to_string()),
            categories: vec!["supermarket".to_string()],
            max_detour_m: Some(500),
            ttl_s: None,
        })
        .await
        .unwrap();

    // 1. Single-anchor isochrone (origin A only, 20-min round-trip budget -> 10-min one-way contour)
    let mut single_iso = base_intent(IntentAction::Isochrone);
    single_iso.time_budget_min = Some(20.0);
    let single_res = engine.execute(single_iso).await.unwrap();
    assert!(single_res.feasible);
    let single_names: Vec<&str> = single_res
        .selected_stops
        .iter()
        .map(|s| s.name.as_str())
        .collect();
    assert!(single_names.contains(&"Midpoint Mart"));
    assert!(single_names.contains(&"South Mart"));
    assert!(
        !single_names.contains(&"Far North Mart"),
        "POI outside isochrone contour must be excluded"
    );

    // 2. Dual-anchor Time-Space Prism (origin A -> destination B, 14-min budget -> 7-min contour each)
    // At 7 min, delta ~ 0.0154 deg:
    // A (19.0760) covers [19.0606, 19.0914]
    // B (19.0900) covers [19.0746, 19.1054] -> intersection is [19.0746, 19.0914]
    // Only "Midpoint Mart" (19.0830) lies inside A ∩ B!
    mock_state.isochrone_requests.lock().unwrap().clear();
    let mut prism_iso = base_intent(IntentAction::Isochrone);
    prism_iso.destination = Some("19.0900,72.8777".to_string());
    prism_iso.time_budget_min = Some(14.0);
    let prism_res = engine.execute(prism_iso).await.unwrap();
    assert!(prism_res.feasible);
    assert_eq!(prism_res.selected_stops.len(), 1);
    assert_eq!(prism_res.selected_stops[0].name, "Midpoint Mart");

    let reqs = mock_state.isochrone_requests.lock().unwrap().clone();
    assert_eq!(reqs.len(), 2, "dual-anchor prism must call forward and reverse /isochrone");
    assert!(
        reqs.iter().any(|r| r["reverse"] == true)
            && reqs.iter().any(|r| r["reverse"] != true),
        "dual-anchor prism must issue both a forward and a reverse /isochrone request: {reqs:?}"
    );
}
