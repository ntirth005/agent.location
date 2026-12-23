//! Two browsers on one server must not see each other's pin, route, alerts, refused roads or chat.
//! Gemini is a local stub: nothing leaves the machine.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{Json, Router, extract::State, routing::post};
use location::feeds::{
    AnyTrafficProvider, CachedGeocoderService, CachedTrafficService, CachedWeatherAqiService,
    CorridorTrafficReport, LazyWebEnrichmentService, StaticTrafficProvider, TrafficClosure,
};
use location::sinks::{CompositeSink, EventBufferSink};
use location::types::{OsmPoi, OsmRoad};
use location::workbench::{Workbench, build_workbench_router};
use location::{AppConfig, LocationEngine, MemoryStore, encode_polyline6, lat_lon_to_h3_i64};
use serde_json::{Value, json};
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

type Seen = Arc<Mutex<Vec<String>>>;

async fn stub_gemini(State(seen): State<Seen>, Json(body): Json<Value>) -> Json<Value> {
    seen.lock().unwrap().push(body["contents"].to_string());
    Json(json!({ "candidates": [{ "content": { "role": "model", "parts": [{ "text": "ok" }] } }] }))
}

async fn serve(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    url
}

struct Browser {
    base: String,
    id: &'static str,
    http: reqwest::Client,
}

impl Browser {
    async fn post(&self, path: &str, body: Value) -> Value {
        let res = self
            .http
            .post(format!("{}{path}", self.base))
            .bearer_auth("test-token")
            .header("x-session-id", self.id)
            .json(&body)
            .send()
            .await
            .unwrap();
        res.json().await.unwrap()
    }

    async fn state(&self) -> Value {
        let res = self
            .http
            .get(format!("{}/api/state", self.base))
            .bearer_auth("test-token")
            .header("x-session-id", self.id)
            .send()
            .await
            .unwrap();
        res.json().await.unwrap()
    }

    async fn route(&self, extra: Value) -> Value {
        let mut args = json!({ "action": "route", "destination": "23.340,85.294" });
        args.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        self.post("/api/tool", json!({ "tool": "execute", "args": args })).await
    }
}

#[tokio::test]
async fn sessions_are_isolated_but_share_saved_data() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("location.db");
    let store = MemoryStore::open(&db_path).unwrap();
    seed_grid(&store);

    let seen = Seen::default();
    let gemini = serve(
        Router::new().route("/v1beta/models/{model}", post(stub_gemini)).with_state(seen.clone()),
    )
    .await;

    let mut cfg = AppConfig::default();
    cfg.runtime.db_path = db_path.to_string_lossy().to_string();
    cfg.runtime.routing_backend = "embedded".to_string();
    cfg.runtime.valhalla_url = "http://127.0.0.1:1".to_string();
    cfg.feeds.weather_aqi_enabled = false;
    cfg.server.bearer_token = "test-token".to_string();
    cfg.workbench.osm_hydration = false;
    cfg.workbench.static_dir = String::new();
    cfg.workbench.default_pin_lat = 23.340;
    cfg.workbench.default_pin_lon = 85.280;
    cfg.workbench.gemini_base_url = gemini;
    // Any variable cargo always sets: the stub does not check the key.
    cfg.workbench.gemini_api_key_env = "CARGO_PKG_NAME".to_string();

    let workbench_cfg = cfg.workbench.clone();
    let wb_state = Workbench::state_handle(&workbench_cfg);
    let sink = CompositeSink::new(Arc::new(EventBufferSink::new(16)), None)
        .with_observer(wb_state.clone());
    let engine = Arc::new(LocationEngine::new(cfg, store, Arc::new(sink)));
    let base = serve(build_workbench_router(Workbench::new(engine, wb_state, workbench_cfg))).await;

    let browser = |id| Browser { base: base.clone(), id, http: reqwest::Client::new() };
    let (a, b) = (browser("session-aaaa"), browser("session-bbbb"));

    // Refused road: remembered for A, unknown to B.
    let first = a.route(json!({ "avoid_places": ["Center Flyover"], "start_guidance": true })).await;
    assert_eq!(first["ok"], true, "{first}");
    let again = a.route(json!({})).await;
    assert!(again["result"]["hazards_avoided"].to_string().contains("Center Flyover"), "{again}");
    let other = b.route(json!({})).await;
    assert!(!other["result"]["hazards_avoided"].to_string().contains("Center Flyover"), "{other}");

    let (sa, sb) = (a.state().await, b.state().await);
    assert_eq!(sa["refusedRoads"], json!(["Center Flyover"]));
    assert_eq!(sb["refusedRoads"], json!([]));

    // Off-route alerts stay with the driver who left the route.
    let a2 = browser("session-cccc");
    a2.route(json!({ "start_guidance": true })).await;
    for i in 0..6 {
        let lat = 23.350 + f64::from(i) * 0.0002;
        a2.post("/api/telemetry", json!({ "lat": lat, "lon": 85.282, "speed_mps": 8.0 })).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let off_route = |s: &Value| s["interactions"].to_string().contains("OFF_ROUTE");
    assert!(off_route(&a2.state().await));
    assert!(!off_route(&b.state().await));

    // Pin.
    a.post("/api/location/drop-pin", json!({ "lat": 23.345, "lon": 85.284, "syncOsm": false })).await;
    assert_eq!(a.state().await["currentPin"]["lat"], 23.345);
    assert_eq!(b.state().await["currentPin"]["lat"], 23.340);

    // Chat history.
    a.post("/api/chat", json!({ "message": "alpha-question" })).await;
    b.post("/api/chat", json!({ "message": "bravo-question" })).await;
    a.post("/api/chat", json!({ "message": "alpha-follow-up" })).await;
    let sent = seen.lock().unwrap().clone();
    assert_eq!(sent.len(), 3);
    assert!(!sent[1].contains("alpha-question"));
    assert!(sent[2].contains("alpha-question") && !sent[2].contains("bravo-question"));

    // Saved data is shared.
    a.post("/api/tool", json!({ "tool": "watch", "args": { "op": "set", "categories": ["pharmacy"] } })).await;
    assert_eq!(b.state().await["watches"].as_array().map(Vec::len), Some(1));

    // Reset ends guidance and forgets refusals.
    assert!(!a.state().await["snapshot"]["eta_min"].is_null());
    a.post("/api/reset", json!({})).await;
    let after = a.state().await;
    assert_eq!(after["refusedRoads"], json!([]));
    assert!(after["activeRoute"].is_null());
    assert!(after["snapshot"]["eta_min"].is_null(), "{}", after["snapshot"]);

    let bad = browser("no spaces allowed").state().await;
    assert_eq!(bad["ok"], false);
}

/// Live traffic is off until switched on, for one visitor only, and then changes their route.
#[tokio::test]
async fn live_traffic_is_a_switch_per_visitor() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("location.db");
    let store = MemoryStore::open(&db).unwrap();
    seed_grid(&store);

    let mut cfg = AppConfig::default();
    cfg.runtime.db_path = db.to_string_lossy().to_string();
    cfg.runtime.routing_backend = "embedded".to_string();
    cfg.server.bearer_token = "test-token".to_string();
    cfg.feeds.weather_aqi_enabled = false;
    cfg.workbench.osm_hydration = false;
    cfg.workbench.default_pin_lat = 23.340;
    cfg.workbench.default_pin_lon = 85.280;
    let web = cfg.workbench.clone();
    let state = Workbench::state_handle(&web);
    let sink =
        CompositeSink::new(Arc::new(EventBufferSink::new(16)), None).with_observer(state.clone());
    let closed = StaticTrafficProvider::new(CorridorTrafficReport {
        closures: vec![TrafficClosure {
            lat: 23.340,
            lon: 85.287,
            description: "flyover shut".to_string(),
        }],
        avg_speed_ratio: 0.4,
        fetched_at: chrono::Utc::now().timestamp(),
        ..CorridorTrafficReport::default()
    });
    let feeds = cfg.feeds.clone();
    let (enrich, geo) = (cfg.enrichment.clone(), cfg.geocoding.clone());
    let engine = Arc::new(LocationEngine::new_with_feeds(
        cfg,
        store,
        Arc::new(sink),
        Arc::new(CachedTrafficService::new(AnyTrafficProvider::Static(closed), 120)),
        Arc::new(CachedWeatherAqiService::from_config(&feeds)),
        Arc::new(LazyWebEnrichmentService::from_config(&enrich)),
        Arc::new(CachedGeocoderService::from_config(&geo)),
    ));
    let base = serve(build_workbench_router(Workbench::new(engine, state, web))).await;
    let browser = |id| Browser { base: base.clone(), id, http: reqwest::Client::new() };
    let (a, b) = (browser("session-aaaa"), browser("session-bbbb"));
    let switch = |on: bool| json!({ "tool": "live_traffic", "args": { "on": on } });
    let shut = |s: &Value| s["activeRoute"]["hazards_avoided"].to_string().contains("flyover shut");

    a.route(json!({})).await;
    b.route(json!({})).await;
    let before = a.state().await;
    assert_eq!(before["liveTraffic"], json!({ "configured": true, "on": false }));
    assert!(!shut(&before), "{}", before["activeRoute"]);

    let reply = a.post("/api/tool", switch(true)).await;
    assert_eq!(reply["result"]["route_on_map"]["updated"], true, "{reply}");
    let (sa, sb) = (a.state().await, b.state().await);
    assert_eq!(sa["liveTraffic"]["on"], true);
    assert_eq!(sa["conditions"]["traffic"]["closures"], json!(["flyover shut"]));
    assert!(shut(&sa), "{}", sa["activeRoute"]);
    assert_ne!(sa["activeRoute"]["encoded_polyline6"], before["activeRoute"]["encoded_polyline6"]);
    assert_eq!(sb["liveTraffic"]["on"], false, "only for the visitor who asked");
    assert!(!shut(&sb));

    a.post("/api/tool", switch(false)).await;
    let off = a.state().await;
    assert_eq!(off["liveTraffic"]["on"], false);
    assert!(off["conditions"]["traffic"].is_null());
    a.route(json!({})).await;
    assert!(!shut(&a.state().await));

    let bad = a.post("/api/tool", json!({ "tool": "live_traffic", "args": {} })).await;
    assert_eq!(bad["ok"], false);
}

/// "Get medicines and come back here": the shop is 5 km away, and "here" may arrive as the name of
/// the area, which another area far away shares.
#[tokio::test]
async fn errands_that_end_where_they_began_find_their_shops() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("location.db");
    let store = MemoryStore::open(&db).unwrap();
    let pts: Vec<(f64, f64)> = (0..=10).map(|i| (23.340, 85.280 + f64::from(i) * 0.005)).collect();
    let lane: Vec<OsmRoad> = pts
        .windows(2)
        .enumerate()
        .map(|(i, p)| {
            make_road(&format!("way:{i}"), "Long Lane", "residential", p, 0, false, None, None)
        })
        .collect();
    store.bulk_upsert_roads_sync(&lane).unwrap();
    let poi = |id: &str, name: &str, category: &str, lat: f64, lon: f64| OsmPoi {
        osm_id: id.to_string(),
        name: name.to_string(),
        category: category.to_string(),
        raw_tags_json: "{}".to_string(),
        lat,
        lon,
        h3_res9: 0,
        h3_res10: 0,
    };
    store
        .bulk_upsert_pois(vec![
            poi("node/1", "Chaputoli", "place", 23.3401, 85.2801),
            poi("node/2", "Chaputoli", "place", 23.600, 85.280),
            poi("node/3", "City Pharmacy", "pharmacy", 23.3401, 85.329),
        ])
        .await
        .unwrap();

    let mut cfg = AppConfig::default();
    cfg.runtime.db_path = db.to_string_lossy().to_string();
    cfg.runtime.routing_backend = "embedded".to_string();
    cfg.server.bearer_token = "test-token".to_string();
    cfg.feeds.weather_aqi_enabled = false;
    cfg.workbench.osm_hydration = false;
    cfg.workbench.default_pin_lat = 23.340;
    cfg.workbench.default_pin_lon = 85.280;
    let web = cfg.workbench.clone();
    let state = Workbench::state_handle(&web);
    let sink =
        CompositeSink::new(Arc::new(EventBufferSink::new(16)), None).with_observer(state.clone());
    let engine = Arc::new(LocationEngine::new(cfg, store, Arc::new(sink)));
    let base = serve(build_workbench_router(Workbench::new(engine, state, web))).await;
    let me = Browser { base, id: "session-aaaa", http: reqwest::Client::new() };

    for destination in ["round trip", "Chaputoli"] {
        let stops = json!([{ "category": "pharmacy" }]);
        let reply = me.route(json!({ "destination": destination, "stops": stops })).await;
        let summary = reply["result"]["summary"].to_string();
        assert!(summary.contains("City Pharmacy"), "{destination}: {reply}");
    }
}

/// A private page wants the token. A public one does not, but limits each visitor's chat messages.
#[tokio::test]
async fn a_public_page_needs_no_token_and_limits_chat_per_visitor() {
    for public in [false, true] {
        let dir = tempdir().unwrap();
        let db = dir.path().join("location.db");
        let gemini = serve(
            Router::new()
                .route("/v1beta/models/{model}", post(stub_gemini))
                .with_state(Seen::default()),
        )
        .await;
        let mut cfg = AppConfig::default();
        cfg.runtime.db_path = db.to_string_lossy().to_string();
        cfg.runtime.routing_backend = "embedded".to_string();
        cfg.server.bearer_token = "test-token".to_string();
        cfg.feeds.weather_aqi_enabled = false;
        cfg.workbench.osm_hydration = false;
        cfg.workbench.gemini_base_url = gemini;
        cfg.workbench.gemini_api_key_env = "CARGO_PKG_NAME".to_string();
        cfg.workbench.public = public;
        cfg.workbench.chat_per_visitor = 1;
        cfg.workbench.client_ip_header = "x-visitor".to_string();
        let web = cfg.workbench.clone();
        let state = Workbench::state_handle(&web);
        let sink = CompositeSink::new(Arc::new(EventBufferSink::new(16)), None)
            .with_observer(state.clone());
        let store = MemoryStore::open(&db).unwrap();
        let engine = Arc::new(LocationEngine::new(cfg, store, Arc::new(sink)));
        let base = serve(build_workbench_router(Workbench::new(engine, state, web))).await;

        let http = reqwest::Client::new();
        let chat = |ip: &'static str, token: &'static str| {
            let req = http
                .post(format!("{base}/api/chat"))
                .header("x-visitor", ip)
                .bearer_auth(token)
                .json(&json!({ "message": "hi" }));
            async move { req.send().await.unwrap().status().as_u16() }
        };
        let map = http.get(format!("{base}/api/state")).send().await.unwrap().status().as_u16();
        if !public {
            assert_eq!((map, chat("203.0.113.1", "wrong").await), (401, 401));
            continue;
        }
        assert_eq!(map, 200);
        assert_eq!(chat("203.0.113.1", "").await, 200);
        assert_eq!(chat("203.0.113.1", "").await, 429, "this visitor's message is used up");
        assert_eq!(chat("203.0.113.2", "").await, 200, "another visitor has their own");
        assert_eq!(chat("203.0.113.1", "test-token").await, 200, "the owner is not limited");
        let map = http.get(format!("{base}/api/state")).header("x-visitor", "203.0.113.1");
        let map = map.send().await.unwrap();
        assert_eq!(map.status().as_u16(), 200, "the map stays open");
        assert_eq!(map.headers()["x-chat-left"], "0/1");
        let owner = http.get(format!("{base}/api/state")).bearer_auth("test-token");
        assert!(owner.send().await.unwrap().headers().get("x-chat-left").is_none());
    }
}
