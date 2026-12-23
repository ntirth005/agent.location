use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use location::executor::normalize::{
    extract_road_number, is_junction_query, normalize_road_name, parse_landmark_road_phrase,
    split_via_chain,
};
use location::sinks::EventBufferSink;
use location::types::{
    IntentAction, OsmPoi, OsmRoad, SpatialIntent, StopConstraint, StopOrder, TelemetryFix,
    VehicleProfile, haversine_m,
};
use location::{
    AppConfig, LocationEngine, MemoryStore, build_agent_card, encode_polyline6, lat_lon_to_h3_i64,
    validate_agent_card,
};
use serde_json::{Value, json};
use tempfile::tempdir;

#[derive(Default)]
struct MockState {
    route_requests: Mutex<Vec<Value>>,
    /// If true, the first route returns a trip that crosses `forced_avoid_street` unless
    /// `exclude_locations` already contains a point near `forced_avoid_point`.
    simulate_avoid_violation_once: Mutex<Option<(String, (f64, f64))>>,
    /// Return a second alternate with fewer maneuvers when `alternates > 0`.
    return_simpler_alternate: Mutex<bool>,
}

async fn spawn_mock_valhalla() -> (String, Arc<MockState>) {
    let state = Arc::new(MockState::default());

    let app = Router::new()
        .route("/status", get(|| async { Json(json!({ "version": "3.4.0" })) }))
        .route(
            "/route",
            post(|State(st): State<Arc<MockState>>, Json(body): Json<Value>| async move {
                st.route_requests.lock().unwrap().push(body.clone());
                let locs = body["locations"].as_array().cloned().unwrap_or_default();
                let mut pts: Vec<(f64, f64)> = locs
                    .iter()
                    .map(|l| (l["lat"].as_f64().unwrap(), l["lon"].as_f64().unwrap()))
                    .collect();

                let mut street_override: Option<String> = None;
                let violation_cfg = st.simulate_avoid_violation_once.lock().unwrap().clone();
                if let Some((street, (vlat, vlon))) = violation_cfg {
                    let excludes = body["exclude_locations"]
                        .as_array()
                        .cloned()
                        .unwrap_or_default();
                    let blocked = excludes.iter().any(|e| {
                        let ela = e["lat"].as_f64().unwrap_or(0.0);
                        let elo = e["lon"].as_f64().unwrap_or(0.0);
                        haversine_m(ela, elo, vlat, vlon) < 30.0
                    });
                    if !blocked && pts.len() >= 2 {
                        pts.insert(1, (vlat, vlon));
                        street_override = Some(street);
                    }
                }

                let mut dist_km = 0.0;
                for w in pts.windows(2) {
                    dist_km += haversine_m(w[0].0, w[0].1, w[1].0, w[1].1) / 1000.0;
                }
                let time_s = (dist_km / 30.0 * 3600.0).max(60.0);
                let shape = encode_polyline6(&pts).unwrap();

                let primary_maneuvers = if let Some(ref st_name) = street_override {
                    json!([
                        { "instruction": "Head east", "length": dist_km * 0.4, "time": time_s * 0.4, "type": 1, "begin_shape_index": 0, "end_shape_index": 1 },
                        { "instruction": format!("Turn onto {st_name}"), "street_names": [st_name], "length": dist_km * 0.4, "time": time_s * 0.4, "type": 10, "begin_shape_index": 1, "end_shape_index": pts.len().saturating_sub(1) },
                        { "instruction": "Arrive", "length": 0.0, "time": 0.0, "type": 4, "begin_shape_index": pts.len().saturating_sub(1), "end_shape_index": pts.len().saturating_sub(1) }
                    ])
                } else {
                    json!([
                        { "instruction": "Head east", "length": dist_km * 0.3, "time": time_s * 0.3, "type": 1, "begin_shape_index": 0, "end_shape_index": 0 },
                        { "instruction": "Turn left", "length": dist_km * 0.25, "time": time_s * 0.25, "type": 15, "begin_shape_index": 0, "end_shape_index": 0 },
                        { "instruction": "Turn right", "length": dist_km * 0.25, "time": time_s * 0.25, "type": 10, "begin_shape_index": 0, "end_shape_index": 0 },
                        { "instruction": "Turn left", "length": dist_km * 0.2, "time": time_s * 0.2, "type": 15, "begin_shape_index": 0, "end_shape_index": 0 },
                        { "instruction": "Arrive", "length": 0.0, "time": 0.0, "type": 4, "begin_shape_index": pts.len().saturating_sub(1), "end_shape_index": pts.len().saturating_sub(1) }
                    ])
                };

                let mut resp = json!({
                    "trip": {
                        "summary": { "time": time_s, "length": dist_km },
                        "legs": [{
                            "shape": shape,
                            "maneuvers": primary_maneuvers
                        }]
                    }
                });

                if *st.return_simpler_alternate.lock().unwrap()
                    && body["alternates"].as_u64().unwrap_or(0) > 0
                {
                    resp["alternates"] = json!([{
                        "trip": {
                            "summary": { "time": time_s * 1.05, "length": dist_km * 1.02 },
                            "legs": [{
                                "shape": shape,
                                "maneuvers": [
                                    { "instruction": "Head straight on Main Arterial", "length": dist_km * 1.02, "time": time_s * 1.05, "type": 1, "begin_shape_index": 0, "end_shape_index": pts.len().saturating_sub(1) },
                                    { "instruction": "Arrive", "length": 0.0, "time": 0.0, "type": 4, "begin_shape_index": pts.len().saturating_sub(1), "end_shape_index": pts.len().saturating_sub(1) }
                                ]
                            }]
                        }
                    }]);
                }

                Json(resp)
            }),
        )
        .route(
            "/sources_to_targets",
            post(|Json(body): Json<Value>| async move {
                let srcs = body["sources"].as_array().cloned().unwrap_or_default();
                let tgts = body["targets"].as_array().cloned().unwrap_or_default();
                let mut rows = Vec::with_capacity(srcs.len());
                for s in &srcs {
                    let slat = s["lat"].as_f64().unwrap();
                    let slon = s["lon"].as_f64().unwrap();
                    let mut row = Vec::with_capacity(tgts.len());
                    for t in &tgts {
                        let tlat = t["lat"].as_f64().unwrap();
                        let tlon = t["lon"].as_f64().unwrap();
                        let d_km = haversine_m(slat, slon, tlat, tlon) / 1000.0;
                        row.push(json!({ "time": (d_km / 30.0) * 3600.0, "distance": d_km }));
                    }
                    rows.push(row);
                }
                Json(json!({ "sources_to_targets": rows }))
            }),
        )
        .with_state(Arc::clone(&state));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    (format!("http://{addr}"), state)
}

fn make_road(
    way_id: &str,
    name: &str,
    ref_code: Option<&str>,
    highway_class: &str,
    bridge: bool,
    pts: &[(f64, f64)],
) -> OsmRoad {
    let mut min_lat = f64::INFINITY;
    let mut max_lat = f64::NEG_INFINITY;
    let mut min_lon = f64::INFINITY;
    let mut max_lon = f64::NEG_INFINITY;
    for &(la, lo) in pts {
        min_lat = min_lat.min(la);
        max_lat = max_lat.max(la);
        min_lon = min_lon.min(lo);
        max_lon = max_lon.max(lo);
    }
    let length_m: f64 = pts
        .windows(2)
        .map(|w| haversine_m(w[0].0, w[0].1, w[1].0, w[1].1))
        .sum();
    let mid = pts[pts.len() / 2];
    let (h3_res9_mid, _) = lat_lon_to_h3_i64(mid.0, mid.1).unwrap();
    OsmRoad {
        way_id: way_id.to_string(),
        name: name.to_string(),
        name_norm: normalize_road_name(name),
        ref_code: ref_code.map(ToString::to_string),
        highway_class: highway_class.to_string(),
        locality: Some("Ranchi".to_string()),
        oneway: 0,
        bridge,
        surface: Some("asphalt".to_string()),
        lit: Some(true),
        min_lat,
        max_lat,
        min_lon,
        max_lon,
        centroid_lat: mid.0,
        centroid_lon: mid.1,
        length_m,
        polyline6: encode_polyline6(pts).unwrap(),
        h3_res9_mid,
    }
}

fn make_poi(id: &str, name: &str, cat: &str, lat: f64, lon: f64) -> OsmPoi {
    let (r9, r10) = lat_lon_to_h3_i64(lat, lon).unwrap();
    OsmPoi {
        osm_id: id.to_string(),
        name: name.to_string(),
        category: cat.to_string(),
        raw_tags_json: r#"{"opening_hours":"24/7"}"#.to_string(),
        lat,
        lon,
        h3_res9: r9,
        h3_res10: r10,
    }
}

fn base_intent() -> SpatialIntent {
    SpatialIntent {
        action: IntentAction::Route,
        vehicle: Some(VehicleProfile::TwoWheeler),
        origin: Some("live_gps".to_string()),
        destination: Some("23.3143,85.3217".to_string()),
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
        max_detour_min: Some(15.0),
        time_budget_min: None,
        aqi_aware: false,
        allow_web_lookup: false,
    }
}

fn seed_ranchi_engine(valhalla_url: String, db_path: std::path::PathBuf) -> LocationEngine<EventBufferSink> {
    let mut cfg = AppConfig::default();
    cfg.runtime.valhalla_url = valhalla_url;
    cfg.runtime.db_path = db_path.to_string_lossy().to_string();
    cfg.feeds.weather_aqi_enabled = false;
    let store = MemoryStore::open(&db_path).unwrap();
    let sink = Arc::new(EventBufferSink::new(50));
    let engine = LocationEngine::new(cfg, store, sink);
    engine.update_live_gps(TelemetryFix {
        device_id: "ranchi-bike".to_string(),
        ts_unix_ms: 1_795_900_000_000,
        lat: 23.3500,
        lon: 85.2700,
        accuracy_m: 6.0,
        speed_mps: 0.0,
        heading_deg: 90.0,
        vehicle_hint: Some(VehicleProfile::TwoWheeler),
        imu: None,
    });
    engine
}

#[test]
fn test_normalization_chains_and_agent_card_limits() {
    assert_eq!(normalize_road_name("Ashok Ngr Rd No. 1"), "ashok nagar road number 1");
    assert_eq!(normalize_road_name("Argora Chwk"), "argora chowk");
    assert_eq!(normalize_road_name("NH-33"), "nh33");
    assert_eq!(extract_road_number("Ashok Nagar, Road Number 1").as_deref(), Some("1"));
    assert_eq!(extract_road_number("Ashok Ngr Rd 2").as_deref(), Some("2"));
    assert!(is_junction_query("Argora Chwk"));
    assert!(is_junction_query("Albert Ekka More"));
    assert!(!is_junction_query("Ashok Nagar Road Number 1"));

    let chain = split_via_chain("Argora Chowk -> Ashok Nagar, Road Number 1 -> Hinoo");
    assert_eq!(
        chain,
        vec!["Argora Chowk", "Ashok Nagar, Road Number 1", "Hinoo"]
    );

    let (_, anchor) = parse_landmark_road_phrase("the road beside Ashok Nagar Park").unwrap();
    assert_eq!(anchor, "Ashok Nagar Park");

    // Verify upgraded AgentCard stays strictly within the 24-property / 4 KiB limits.
    let card = build_agent_card();
    validate_agent_card(&card).expect("AgentCard must stay within schema limits");
}

/// Category 1: Ephemeral one-trip `avoid_places` builds exclude_polygons + exclude_locations,
/// NEVER writes to `private_overlay`, and retries once if Valhalla violates the avoid target.
#[tokio::test]
async fn test_cat1_ephemeral_avoid_places_and_compliance_retry() {
    let (url, mock) = spawn_mock_valhalla().await;
    let dir = tempdir().unwrap();
    let engine = seed_ranchi_engine(url, dir.path().join("cat1.db"));

    engine
        .memory()
        .bulk_upsert_roads(vec![make_road(
            "way:kadru",
            "Kadru Road",
            None,
            "secondary",
            false,
            &[(23.3500, 85.3000), (23.3470, 85.3060), (23.3440, 85.3120)],
        )])
        .await
        .unwrap();

    // Simulate a first-pass violation on an unmapped extension of Kadru Road not in initial samples.
    *mock.simulate_avoid_violation_once.lock().unwrap() =
        Some(("Kadru Road".to_string(), (23.3410, 85.3160)));

    let mut intent = base_intent();
    intent.avoid_places = vec!["Kadru Rd".to_string()];

    let res = engine.execute(intent).await.unwrap();
    assert!(res.feasible, "retry should clear avoid violation: {}", res.summary);
    assert!(
        res.hazards_avoided.iter().any(|h| h.contains("Kadru Road")),
        "expected Kadru Road in hazards_avoided: {:?}",
        res.hazards_avoided
    );

    // Must be strictly ephemeral: private_overlay MUST remain empty!
    assert!(
        engine.memory().list_overlay().await.unwrap().is_empty(),
        "one-shot avoid_places must NEVER mutate private_overlay"
    );

    // Verify Valhalla received exclude_polygons and performed a compliance retry.
    let reqs = mock.route_requests.lock().unwrap();
    assert_eq!(reqs.len(), 2, "expected initial route + 1 compliance retry");
    assert!(reqs[0]["exclude_polygons"].as_array().is_some_and(|a| !a.is_empty()));
}

/// Category 2 & 3: `via_areas` emits a wide 350 m through radius; chowk/junction emits 1 45 m through point.
#[tokio::test]
async fn test_cat2_cat3_via_areas_and_chowk_junction() {
    let (url, mock) = spawn_mock_valhalla().await;
    let dir = tempdir().unwrap();
    let engine = seed_ranchi_engine(url, dir.path().join("cat23.db"));

    engine
        .memory()
        .bulk_upsert_pois(vec![
            make_poi("node:doranda", "Doranda", "place", 23.3340, 85.3180),
            make_poi("node:argora", "Argora Chowk", "landmark", 23.3485, 85.2980),
        ])
        .await
        .unwrap();

    // Area pass-through
    let mut area_intent = base_intent();
    area_intent.via_areas = vec!["Doranda".to_string()];
    let area_res = engine.execute(area_intent).await.unwrap();
    assert!(area_res.feasible);
    {
        let reqs = mock.route_requests.lock().unwrap();
        let last = reqs.last().unwrap();
        let locs = last["locations"].as_array().unwrap();
        assert_eq!(locs.len(), 3);
        assert_eq!(locs[1]["type"], "through");
        assert_eq!(locs[1]["radius"], 350);
    }

    // Chowk / junction pass-through
    let mut chowk_intent = base_intent();
    chowk_intent.via_roads = vec!["Argora Chwk".to_string()];
    let chowk_res = engine.execute(chowk_intent).await.unwrap();
    assert!(chowk_res.feasible);
    {
        let reqs = mock.route_requests.lock().unwrap();
        let last = reqs.last().unwrap();
        let locs = last["locations"].as_array().unwrap();
        assert_eq!(locs.len(), 3, "junction must emit exactly 1 through point");
        assert_eq!(locs[1]["type"], "through");
        assert_eq!(locs[1]["radius"], 45);
    }
}

/// Category 4 & 5: Long Ring Road picks corridor-closest segment; landmark-anchored road snaps to adjacent road.
#[tokio::test]
async fn test_cat4_cat5_ring_road_segment_and_landmark_anchored_road() {
    let (url, mock) = spawn_mock_valhalla().await;
    let dir = tempdir().unwrap();
    let engine = seed_ranchi_engine(url, dir.path().join("cat45.db"));

    // Seed two distant segments of Ranchi Ring Road (north far away vs south near corridor)
    // and Road Number 1 right beside Ashok Nagar Park.
    engine
        .memory()
        .bulk_upsert_roads(vec![
            make_road(
                "way:ring_north",
                "Ranchi Ring Road",
                Some("NH-33"),
                "trunk",
                false,
                &[(23.4300, 85.3100), (23.4300, 85.3400)],
            ),
            make_road(
                "way:ring_south",
                "Ranchi Ring Road",
                Some("NH-33"),
                "trunk",
                false,
                &[(23.3250, 85.2800), (23.3200, 85.3000), (23.3180, 85.3150)],
            ),
            make_road(
                "way:ashok_r1",
                "Ashok Nagar Road Number 1",
                None,
                "residential",
                false,
                &[(23.3440, 85.3040), (23.3440, 85.3080), (23.3440, 85.3120)],
            ),
        ])
        .await
        .unwrap();

    engine
        .memory()
        .bulk_upsert_pois(vec![make_poi(
            "node:park",
            "Ashok Nagar Park",
            "park",
            23.3442,
            85.3075,
        )])
        .await
        .unwrap();

    // Cat 4: Ring Road must select the southern corridor-closest segment (~23.32) not northern (~23.43)
    let mut ring_intent = base_intent();
    ring_intent.via_roads = vec!["Ring Rd".to_string()];
    let ring_res = engine.execute(ring_intent).await.unwrap();
    assert!(ring_res.feasible);
    {
        let reqs = mock.route_requests.lock().unwrap();
        let last = reqs.last().unwrap();
        let wp1_lat = last["locations"][1]["lat"].as_f64().unwrap();
        assert!(
            wp1_lat < 23.35,
            "Ring Road must select southern corridor segment, got lat {wp1_lat}"
        );
    }

    // Cat 5: "the road beside Ashok Nagar Park" resolves to Ashok Nagar Road Number 1
    let mut park_intent = base_intent();
    park_intent.via_roads = vec!["the road beside Ashok Nagar Park".to_string()];
    let park_res = engine.execute(park_intent).await.unwrap();
    assert!(park_res.feasible);
    assert!(
        park_res.summary.contains("Ashok Nagar Road Number 1"),
        "expected landmark-anchored road summary, got: {}",
        park_res.summary
    );
}

/// Category 6: `route_prefs` injects Valhalla costing options + picks fewer-turn alternate + excludes bridges for `no_flyovers`.
#[tokio::test]
async fn test_cat6_route_prefs_costing_fewer_turns_and_no_flyovers() {
    let (url, mock) = spawn_mock_valhalla().await;
    *mock.return_simpler_alternate.lock().unwrap() = true;
    let dir = tempdir().unwrap();
    let engine = seed_ranchi_engine(url, dir.path().join("cat6.db"));

    engine
        .memory()
        .bulk_upsert_roads(vec![make_road(
            "way:kantatoli_flyover",
            "Kantatoli Flyover",
            None,
            "primary",
            true,
            &[(23.3400, 85.3100), (23.3420, 85.3150)],
        )])
        .await
        .unwrap();

    let mut intent = base_intent();
    intent.vehicle = Some(VehicleProfile::Car);
    intent.route_prefs = vec![
        "main_roads".to_string(),
        "no_tolls".to_string(),
        "no_flyovers".to_string(),
        "fewer_turns".to_string(),
    ];

    let res = engine.execute(intent).await.unwrap();
    assert!(res.feasible);
    assert!(
        res.summary.contains("simpler alternate"),
        "fewer_turns should pick the 2-maneuver alternate: {}",
        res.summary
    );

    let reqs = mock.route_requests.lock().unwrap();
    let last = reqs.last().unwrap();
    let auto_opts = &last["costing_options"]["auto"];
    assert_eq!(auto_opts["use_tolls"], 0.0);
    assert_eq!(auto_opts["exclude_bridges"], true);
    assert_eq!(auto_opts["maneuver_penalty"], 30);
    assert_eq!(auto_opts["use_living_streets"], 0.0);
    assert!(
        last["exclude_locations"]
            .as_array()
            .is_some_and(|a| !a.is_empty()),
        "no_flyovers should also inject known bridge coordinates into exclude_locations"
    );
}

/// Category 7 & 8: Joint partial-order VRP (`before_via` + `after_via`), fuzzy/abbreviated chain,
/// and strict numeric lock (Road 1 != Road 2).
#[tokio::test]
async fn test_cat7_cat8_before_after_via_ordering_and_fuzzy_numeric_lock() {
    let (url, mock) = spawn_mock_valhalla().await;
    let dir = tempdir().unwrap();
    let engine = seed_ranchi_engine(url, dir.path().join("cat78.db"));

    engine
        .memory()
        .bulk_upsert_roads(vec![
            make_road(
                "way:ashok_r1",
                "Ashok Nagar Road Number 1",
                None,
                "residential",
                false,
                &[(23.3420, 85.2980), (23.3420, 85.3040)],
            ),
            make_road(
                "way:ashok_r2",
                "Ashok Nagar Road Number 2",
                None,
                "residential",
                false,
                &[(23.3435, 85.2980), (23.3435, 85.3040)],
            ),
        ])
        .await
        .unwrap();

    engine
        .memory()
        .bulk_upsert_pois(vec![
            make_poi("node:argora", "Argora Chowk", "landmark", 23.3460, 85.2900),
            make_poi("node:coffee_pre", "Pre-Chowk Coffee", "food", 23.3480, 85.2820),
            make_poi("node:med_post", "Post-Road Pharmacy", "pharmacy", 23.3300, 85.3140),
        ])
        .await
        .unwrap();

    // Cat 7 + 8 combined: abbreviated chain "Argora Chwk -> Ashok Ngr Rd 1" with stop BEFORE Argora and stop AFTER Road 1!
    let mut intent = base_intent();
    intent.via_roads = vec!["Argora Chwk -> Ashok Ngr Rd 1".to_string()];
    intent.stops = vec![
        StopConstraint {
            category: "pharmacy".to_string(),
            after_via: Some("Ashok Ngr Rd 1".to_string()),
            order: StopOrder::Any,
            ..Default::default()
        },
        StopConstraint {
            category: "food".to_string(),
            before_via: Some("Argora Chowk".to_string()),
            order: StopOrder::Any,
            ..Default::default()
        },
    ];

    let res = engine.execute(intent).await.unwrap();
    assert!(res.feasible, "expected feasible ordered stop+via route: {}", res.summary);
    let stop_names: Vec<&str> = res.selected_stops.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(stop_names, vec!["Pre-Chowk Coffee", "Post-Road Pharmacy"]);

    // Verify Valhalla final waypoint sequence puts Coffee (break) -> Argora (through) -> Road 1 (through) -> Pharmacy (break)
    {
        let reqs = mock.route_requests.lock().unwrap();
        let final_req = reqs.last().unwrap();
        let locs = final_req["locations"].as_array().unwrap();
        assert_eq!(locs[1]["type"], "break");
        assert!((locs[1]["lat"].as_f64().unwrap() - 23.3480).abs() < 1e-4);
        assert_eq!(locs[2]["type"], "through");
        assert!((locs[2]["lat"].as_f64().unwrap() - 23.3460).abs() < 1e-4);
        assert_eq!(locs[locs.len() - 2]["type"], "break");
        assert!((locs[locs.len() - 2]["lat"].as_f64().unwrap() - 23.3300).abs() < 1e-4);
    }

    assert!(!res.summary.contains("faster"), "natural order needs no suggestion: {}", res.summary);

    // A stop forced before the road although it lies far past it: keep the order, suggest the other.
    let mut backtrack = base_intent();
    backtrack.via_roads = vec!["Ashok Nagar Road Number 1".to_string()];
    backtrack.stops = vec![StopConstraint {
        category: "pharmacy".to_string(),
        before_via: Some("Ashok Nagar Road Number 1".to_string()),
        order: StopOrder::Any,
        ..Default::default()
    }];
    let back = engine.execute(backtrack.clone()).await.unwrap();
    assert!(back.summary.contains("min faster: "), "{}", back.summary);
    backtrack.stops[0].before_via = None;
    let free = engine.execute(backtrack).await.unwrap();
    assert!(!free.summary.contains("faster"), "{}", free.summary);
    assert!(free.total_distance_km < back.total_distance_km);

    // Strict numeric lock: requesting "Ashok Nagar Road Number 9" must NOT silently pick Road 1 or Road 2!
    let mut bad_num = base_intent();
    bad_num.via_roads = vec!["Ashok Nagar Road Number 9".to_string()];
    let bad_res = engine.execute(bad_num).await.unwrap();
    assert!(!bad_res.feasible, "non-existent Road 9 must fail cleanly rather than picking Road 1/2");
}

/// Category 9: Target-distance round-trip loop without destination calibrates loop around origin.
#[tokio::test]
async fn test_cat9_target_distance_round_trip_loop() {
    let (url, mock) = spawn_mock_valhalla().await;
    let dir = tempdir().unwrap();
    let engine = seed_ranchi_engine(url, dir.path().join("cat9.db"));

    let mut intent = base_intent();
    intent.vehicle = Some(VehicleProfile::Run);
    intent.destination = None;
    intent.route_prefs = vec!["round_trip".to_string(), "scenic".to_string()];
    intent.target_distance_km = Some(5.0);

    let res = engine.execute(intent).await.unwrap();
    assert!(res.feasible, "expected feasible 5 km loop: {}", res.summary);
    assert!(
        res.summary.contains("calibrated loop"),
        "expected calibrated loop note: {}",
        res.summary
    );
    assert!(
        res.total_distance_km >= 3.0 && res.total_distance_km <= 7.5,
        "calibrated 5 km loop should be near 5 km, got {:.2} km",
        res.total_distance_km
    );

    let reqs = mock.route_requests.lock().unwrap();
    let last = reqs.last().unwrap();
    let locs = last["locations"].as_array().unwrap();
    assert_eq!(locs.len(), 4, "loop must emit origin + 2 through pts + origin");
    assert_eq!(locs[0]["lat"], locs[3]["lat"]);
    assert_eq!(locs[1]["type"], "through");
    assert_eq!(locs[2]["type"], "through");
}
