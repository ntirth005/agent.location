use std::sync::Arc;

use location::sinks::EventBufferSink;
use location::types::{
    IntentAction, OsmPoi, OsmRoad, RoutePreference, RouteWaypoint, SpatialIntent, VehicleProfile,
};
use location::valhalla::{RouteRequest, RoutingBackend};
use location::{
    AppConfig, EmbeddedRouter, LocationEngine, MemoryStore, encode_polyline6, lat_lon_to_h3_i64,
};
use tempfile::tempdir;

#[allow(clippy::too_many_arguments)]
fn make_road(
    way_id: &str,
    name: &str,
    highway_class: &str,
    pts: &[(f64, f64)],
    oneway: i8,
    bridge: bool,
    surface: Option<&str>,
    lit: Option<bool>,
) -> OsmRoad {
    let min_lat = pts.iter().map(|p| p.0).fold(f64::INFINITY, f64::min);
    let max_lat = pts.iter().map(|p| p.0).fold(f64::NEG_INFINITY, f64::max);
    let min_lon = pts.iter().map(|p| p.1).fold(f64::INFINITY, f64::min);
    let max_lon = pts.iter().map(|p| p.1).fold(f64::NEG_INFINITY, f64::max);
    let mid = pts[pts.len() / 2];
    OsmRoad {
        way_id: way_id.to_string(),
        name: name.to_string(),
        name_norm: name.to_lowercase(),
        ref_code: None,
        highway_class: highway_class.to_string(),
        locality: Some("Test Grid".to_string()),
        oneway,
        bridge,
        surface: surface.map(ToString::to_string),
        lit,
        min_lat,
        max_lat,
        min_lon,
        max_lon,
        centroid_lat: mid.0,
        centroid_lon: mid.1,
        length_m: 1000.0,
        polyline6: encode_polyline6(pts).unwrap(),
        h3_res9_mid: lat_lon_to_h3_i64(mid.0, mid.1).unwrap().0,
    }
}

fn seed_grid(store: &MemoryStore) {
    // Simple diamond / grid from A(23.340, 85.280) to D(23.340, 85.294):
    // - Direct center flyover: A -> Flyover -> D (fast, bridge=true)
    // - Ground bypass via North Street: A -> N1 -> N2 -> D (bridge=false, lit=true)
    // - One-way South Lane: D -> S1 -> A (oneway=1, reversed for cars going A->D)
    let a = (23.340, 85.280);
    let d = (23.340, 85.294);
    let f1 = (23.340, 85.287);
    let n1 = (23.345, 85.284);
    let n2 = (23.345, 85.290);
    let s1 = (23.336, 85.287);

    let roads = vec![
        make_road(
            "way:1001",
            "Center Flyover",
            "primary",
            &[a, f1, d],
            0,
            true,
            Some("asphalt"),
            Some(true),
        ),
        make_road(
            "way:1002",
            "North Ground Road",
            "secondary",
            &[a, n1, n2, d],
            0,
            false,
            Some("asphalt"),
            Some(true),
        ),
        make_road(
            "way:1003",
            "South One-Way Lane",
            "residential",
            &[d, s1, a],
            1,
            false,
            Some("asphalt"),
            Some(false),
        ),
    ];
    store.bulk_upsert_roads_sync(&roads).unwrap();
}

#[tokio::test]
async fn embedded_router_routes_avoids_flyover_and_matches_trace() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("location.db");
    let store = MemoryStore::open(&db_path).unwrap();
    seed_grid(&store);

    let router = EmbeddedRouter::new(store.clone());
    assert!(router.status().await);

    // 1. Default route takes Center Flyover (shortest/fastest)
    let base_opts = router
        .route(&RouteRequest {
            waypoints: vec![
                RouteWaypoint::break_pt(23.340, 85.280),
                RouteWaypoint::break_pt(23.340, 85.294),
            ],
            vehicle: VehicleProfile::TwoWheeler,
            alternates: 1,
            exclude_locations: Vec::new(),
            exclude_polygons: Vec::new(),
            after_sunset: false,
            route_prefs: Vec::new(),
        })
        .await
        .unwrap();
    assert!(!base_opts.is_empty());
    assert!(
        base_opts[0]
            .rich_maneuvers
            .iter()
            .any(|m| m.street_name.as_deref() == Some("Center Flyover")),
        "expected default route to use Center Flyover, got {:?}",
        base_opts[0].maneuvers
    );

    // 2. NoFlyovers reroutes onto North Ground Road
    let ground_opts = router
        .route(&RouteRequest {
            waypoints: vec![
                RouteWaypoint::break_pt(23.340, 85.280),
                RouteWaypoint::break_pt(23.340, 85.294),
            ],
            vehicle: VehicleProfile::TwoWheeler,
            alternates: 0,
            exclude_locations: Vec::new(),
            exclude_polygons: Vec::new(),
            after_sunset: false,
            route_prefs: vec![RoutePreference::NoFlyovers],
        })
        .await
        .unwrap();
    assert!(
        ground_opts[0]
            .rich_maneuvers
            .iter()
            .any(|m| m.street_name.as_deref() == Some("North Ground Road")),
        "expected NoFlyovers route to use North Ground Road, got {:?}",
        ground_opts[0].maneuvers
    );

    // 3. exclude_locations blocks Center Flyover mid-point
    let ex_opts = router
        .route(&RouteRequest {
            waypoints: vec![
                RouteWaypoint::break_pt(23.340, 85.280),
                RouteWaypoint::break_pt(23.340, 85.294),
            ],
            vehicle: VehicleProfile::Car,
            alternates: 0,
            exclude_locations: vec![(23.340, 85.287)],
            exclude_polygons: Vec::new(),
            after_sunset: false,
            route_prefs: Vec::new(),
        })
        .await
        .unwrap();
    assert!(
        ex_opts[0]
            .rich_maneuvers
            .iter()
            .all(|m| m.street_name.as_deref() != Some("Center Flyover")),
        "expected excluded Center Flyover to be bypassed, got {:?}",
        ex_opts[0].maneuvers
    );

    // 4. trace_attributes snaps onto North Ground Road
    let matched = router
        .trace_attributes(&[(23.345, 85.284), (23.345, 85.287)], VehicleProfile::Car)
        .await
        .unwrap();
    assert_eq!(matched.road_name.as_deref(), Some("North Ground Road"));
    assert_eq!(matched.way_id, Some(1002));

    // 5. sources_to_targets returns finite matrix cells
    let matrix = router
        .sources_to_targets(
            &[(23.340, 85.280)],
            &[(23.340, 85.294), (23.345, 85.284)],
            VehicleProfile::TwoWheeler,
        )
        .await
        .unwrap();
    assert_eq!(matrix.len(), 1);
    assert_eq!(matrix[0].len(), 2);
    assert!(matrix[0][0].duration_s.unwrap_or(0.0) > 10.0);

    // 6. Forward & reverse isochrones return GeoJSON FeatureCollection Polygon
    let iso_fwd = router
        .isochrone_with_direction(23.340, 85.280, 5.0, VehicleProfile::TwoWheeler, false)
        .await
        .unwrap();
    let iso_rev = router
        .isochrone_with_direction(23.340, 85.294, 5.0, VehicleProfile::TwoWheeler, true)
        .await
        .unwrap();
    assert_eq!(iso_fwd["type"], "FeatureCollection");
    assert_eq!(iso_fwd["features"][0]["geometry"]["type"], "Polygon");
    assert_eq!(iso_rev["features"][0]["properties"]["reverse"], true);
}

#[tokio::test]
async fn location_engine_runs_without_external_valhalla_in_embedded_mode() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("location.db");
    let store = MemoryStore::open(&db_path).unwrap();
    seed_grid(&store);

    let mut cfg = AppConfig::default();
    cfg.runtime.db_path = db_path.to_string_lossy().to_string();
    cfg.runtime.routing_backend = "embedded".to_string();
    cfg.runtime.valhalla_url = "http://127.0.0.1:1".to_string(); // unreachable on purpose
    cfg.feeds.weather_aqi_enabled = false;

    let sink = Arc::new(EventBufferSink::new(16));
    let engine = LocationEngine::new(cfg, store, sink);
    assert!(engine.valhalla().is_embedded());
    assert!(engine.valhalla_healthy().await);

    let res = engine
        .execute(SpatialIntent {
            action: IntentAction::Route,
            vehicle: Some(VehicleProfile::TwoWheeler),
            origin: Some("23.340,85.280".to_string()),
            destination: Some("23.340,85.294".to_string()),
            start_guidance: false,
            stops: Vec::new(),
            via_roads: Vec::new(),
            via_areas: Vec::new(),
            avoid_places: Vec::new(),
            route_prefs: Vec::new(),
            target_distance_km: None,
            category: None,
            query: None,
            radius_m: None,
            limit: None,
            depart_at: None,
            arrive_by: None,
            history_days: None,
            avoid_tags: Vec::new(),
            max_detour_min: None,
            time_budget_min: None,
            aqi_aware: false,
            allow_web_lookup: false,
        })
        .await
        .unwrap();

    assert!(res.ok);
    assert!(res.total_distance_km > 0.5);
    assert!(!res.encoded_polyline6.is_empty());
}

fn grid_engine(dir: &std::path::Path) -> LocationEngine<EventBufferSink> {
    let store = MemoryStore::open(&dir.join("location.db")).unwrap();
    seed_grid(&store);
    let mut cfg = AppConfig::default();
    cfg.runtime.db_path = dir.join("location.db").to_string_lossy().to_string();
    cfg.runtime.routing_backend = "embedded".to_string();
    cfg.feeds.weather_aqi_enabled = false;
    LocationEngine::new(cfg, store, Arc::new(EventBufferSink::new(16)))
}

#[tokio::test]
async fn lookup_finds_roads_and_says_when_a_name_or_feed_is_missing() {
    let dir = tempdir().unwrap();
    let engine = grid_engine(dir.path());
    let ask = |v: serde_json::Value| engine.lookup(serde_json::from_value(v).unwrap());

    let hit = ask(serde_json::json!({ "op": "find", "query": "North Ground Road" }))
        .await
        .unwrap();
    assert_eq!(hit["found"], true);
    assert_eq!(hit["roads"][0]["name"], "North Ground Road");

    let miss = ask(serde_json::json!({ "op": "find", "query": "Zebra Crescent" }))
        .await
        .unwrap();
    assert_eq!(miss["found"], false);

    let near = ask(serde_json::json!({ "op": "near", "place": "23.340,85.287", "radius_m": 1500 }))
        .await
        .unwrap();
    assert!(near["roads"].as_array().unwrap().len() >= 2, "{near}");

    let now = ask(serde_json::json!({ "op": "conditions", "place": "23.340,85.287" }))
        .await
        .unwrap();
    assert!(
        now["weather"].is_null(),
        "an absent feed must read as unknown: {now}"
    );
    assert_eq!(now["traffic"]["available"], false);
}

#[tokio::test]
async fn trips_with_a_via_road_never_offer_an_alternative_that_skips_it() {
    let dir = tempdir().unwrap();
    let engine = grid_engine(dir.path());
    let intent: SpatialIntent = serde_json::from_value(serde_json::json!({
        "action": "route",
        "origin": "23.340,85.280",
        "destination": "23.340,85.294",
        "via_roads": ["North Ground Road"],
    }))
    .unwrap();
    let res = engine.execute(intent).await.unwrap();
    assert!(!res.candidates.is_empty());
    for c in &res.candidates {
        assert!(
            c.key_roads.iter().any(|r| r == "North Ground Road"),
            "{c:?}"
        );
    }
}

#[tokio::test]
async fn a_city_name_means_the_city_not_its_airport() {
    let dir = tempdir().unwrap();
    let engine = grid_engine(dir.path());
    let store = MemoryStore::open(&dir.path().join("location.db")).unwrap();
    let place = |id: &str, name: &str, category: &str, lat: f64, lon: f64| {
        let (h3_res9, h3_res10) = lat_lon_to_h3_i64(lat, lon).unwrap();
        OsmPoi {
            osm_id: id.to_string(),
            name: name.to_string(),
            category: category.to_string(),
            raw_tags_json: "{}".to_string(),
            lat,
            lon,
            h3_res9,
            h3_res10,
        }
    };
    store
        .bulk_upsert_pois(vec![
            place("node:1", "Gridville Airport", "airport", 23.345, 85.290),
            place("node:2", "Gridville", "place", 23.340, 85.294),
        ])
        .await
        .unwrap();
    let intent: SpatialIntent = serde_json::from_value(serde_json::json!({
        "action": "route", "origin": "23.340,85.280", "destination": "Gridville",
    }))
    .unwrap();
    let res = engine.execute(intent).await.unwrap();
    assert!(res.disambiguation.is_none(), "{}", res.summary);
    assert!(res.summary.contains("Gridville") && !res.summary.contains("Airport"), "{}", res.summary);
}
