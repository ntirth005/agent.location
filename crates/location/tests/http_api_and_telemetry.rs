//! Integration tests for the Axum 0.8 standalone HTTP API, constant-time Bearer auth,
//! `X-Allow-Persistent-Writes` header enforcement, mobile telemetry HTTP batch & WebSocket
//! streaming, GPS quality filtering, and alert resolution routes.

use std::sync::Arc;

use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt};
use location::types::{
    AlertEventType, AlertUrgency, SpatialAlert, haversine_m,
};
use location::{
    AlertStatus, AppConfig, CompositeSink, EventBufferSink, LocationEngine, MemoryStore,
    build_router, deterministic_alert_id, encode_polyline6,
};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message as WsMessage;

const TEST_TOKEN: &str = "TEST_STRONG_BEARER_TOKEN_99";

async fn spawn_mock_valhalla() -> String {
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
                let shape = encode_polyline6(&pts).unwrap_or_default();
                Json(json!({
                    "trip": {
                        "summary": { "time": (dist_km * 120.0).max(60.0), "length": dist_km },
                        "legs": [{
                            "shape": shape,
                            "maneuvers": [{ "instruction": "Continue straight", "length": dist_km }]
                        }]
                    }
                }))
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

async fn spawn_locationd_server() -> (
    String,
    Arc<LocationEngine<CompositeSink>>,
    Arc<EventBufferSink>,
    tempfile::TempDir,
) {
    let valhalla_url = spawn_mock_valhalla().await;
    let dir = tempdir().unwrap();
    let mut cfg = AppConfig::default();
    cfg.runtime.db_path = dir.path().join("location.db").to_string_lossy().to_string();
    cfg.runtime.valhalla_url = valhalla_url;
    cfg.server.bearer_token = TEST_TOKEN.to_string();
    cfg.feeds.weather_aqi_enabled = false;

    let store = MemoryStore::open(&cfg.runtime.db_path).unwrap();
    let buffer = Arc::new(EventBufferSink::new(50));
    let sink = Arc::new(CompositeSink::new(Arc::clone(&buffer), None));
    let engine = Arc::new(LocationEngine::new(cfg, store, sink));

    let app = build_router(Arc::clone(&engine), Arc::clone(&buffer));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    (format!("http://{addr}"), engine, buffer, dir)
}

/// Verifies `GET /health` is unauthenticated while `/v1/*` routes enforce constant-time Bearer auth.
#[tokio::test]
async fn test_health_unauthenticated_and_bearer_auth_guard() {
    let (base, _engine, _buf, _dir) = spawn_locationd_server().await;
    let client = reqwest::Client::new();

    let health = client.get(format!("{base}/health")).send().await.unwrap();
    assert_eq!(health.status(), 200);
    let body: Value = health.json().await.unwrap();
    assert_eq!(body["status"], "ok");
    assert_eq!(body["valhalla"], true);

    // Missing Bearer token -> 401
    let no_auth = client.get(format!("{base}/v1/snapshot")).send().await.unwrap();
    assert_eq!(no_auth.status(), 401);

    // Wrong Bearer token -> 401
    let bad_auth = client
        .get(format!("{base}/v1/snapshot"))
        .bearer_auth("WRONG_TOKEN")
        .send()
        .await
        .unwrap();
    assert_eq!(bad_auth.status(), 401);

    // Valid Bearer token -> 200
    let ok = client
        .get(format!("{base}/v1/snapshot"))
        .bearer_auth(TEST_TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), 200);
}

/// Verifies `X-Allow-Persistent-Writes: false` returns 403 and valid writes persist aliases cleanly.
#[tokio::test]
async fn test_memory_write_guard_header_and_alias_roundtrip() {
    let (base, _engine, _buf, _dir) = spawn_locationd_server().await;
    let client = reqwest::Client::new();

    let payload = json!({
        "op": "upsert_note",
        "target": "Home",
        "lat": 19.1136,
        "lon": 72.8697,
        "note": "My apartment"
    });

    // Guard header = false -> 403 Forbidden
    let refused = client
        .post(format!("{base}/v1/memory"))
        .bearer_auth(TEST_TOKEN)
        .header("X-Allow-Persistent-Writes", "false")
        .json(&payload)
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), 403);

    // Default / true -> 200 OK
    let saved = client
        .post(format!("{base}/v1/memory"))
        .bearer_auth(TEST_TOKEN)
        .json(&payload)
        .send()
        .await
        .unwrap();
    assert_eq!(saved.status(), 200);

    // List confirms alias saved
    let listed: Value = client
        .post(format!("{base}/v1/memory"))
        .bearer_auth(TEST_TOKEN)
        .json(&json!({ "op": "list" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(listed["entries"].as_array().unwrap().len(), 1);
    assert_eq!(listed["entries"][0]["target_label"], "Home");
    assert_eq!(listed["entries"][0]["rule_type"], "place_alias");
}

/// Verifies single and batch GPS telemetry intake, quality/jump/timestamp filtering, and snapshot updates.
#[tokio::test]
async fn test_telemetry_single_batch_filtering_and_snapshot() {
    let (base, engine, _buf, _dir) = spawn_locationd_server().await;
    let client = reqwest::Client::new();

    // 1. Single valid fix
    let r1: Value = client
        .post(format!("{base}/v1/telemetry"))
        .bearer_auth(TEST_TOKEN)
        .json(&json!({
            "device_id": "phone",
            "ts_unix_ms": 1_795_678_900_000_i64,
            "lat": 19.0760,
            "lon": 72.8777,
            "accuracy_m": 8.0,
            "speed_mps": 10.0,
            "heading_deg": 350.0
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r1["accepted"], 1);
    assert_eq!(r1["discarded"], 0);

    // 2. Batch with: poor accuracy (>75m), out-of-order timestamp, teleport jump (>60m/s), and 1 valid fix
    let r2: Value = client
        .post(format!("{base}/v1/telemetry"))
        .bearer_auth(TEST_TOKEN)
        .json(&json!([
            {
                "device_id": "phone",
                "ts_unix_ms": 1_795_678_905_000_i64,
                "lat": 19.0765,
                "lon": 72.8777,
                "accuracy_m": 120.0,
                "speed_mps": 10.0,
                "heading_deg": 0.0
            },
            {
                "device_id": "phone",
                "ts_unix_ms": 1_795_678_899_000_i64,
                "lat": 19.0762,
                "lon": 72.8777,
                "accuracy_m": 8.0,
                "speed_mps": 10.0,
                "heading_deg": 0.0
            },
            {
                "device_id": "phone",
                "ts_unix_ms": 1_795_678_905_000_i64,
                "lat": 20.0760,
                "lon": 72.8777,
                "accuracy_m": 8.0,
                "speed_mps": 10.0,
                "heading_deg": 0.0
            },
            {
                "device_id": "phone",
                "ts_unix_ms": 1_795_678_905_000_i64,
                "lat": 19.0764,
                "lon": 72.8777,
                "accuracy_m": 7.5,
                "speed_mps": 10.0,
                "heading_deg": 0.0
            }
        ]))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r2["accepted"], 1);
    assert_eq!(r2["discarded"], 3);
    assert_eq!(engine.breadcrumb_count(), 2);

    let snap: Value = client
        .get(format!("{base}/v1/snapshot"))
        .bearer_auth(TEST_TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(snap["hands_free_recommended"], true);
    assert!((snap["lat"].as_f64().unwrap() - 19.0764).abs() < 1e-4);
}

/// Verifies watches, routing execute, event listing, and `POST /v1/events/{alert_id}/resolve` round-trip.
#[tokio::test]
async fn test_execute_watches_and_event_resolution_http_roundtrip() {
    let (base, engine, buf, _dir) = spawn_locationd_server().await;
    let client = reqwest::Client::new();

    // Register watch
    let w_resp: Value = client
        .post(format!("{base}/v1/watches"))
        .bearer_auth(TEST_TOKEN)
        .json(&json!({
            "op": "set",
            "watch_id": "watch:grocery",
            "owner_module": "grocery",
            "categories": ["supermarket"],
            "max_detour_m": 250
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(w_resp["watches"].as_array().unwrap().len(), 1);

    // Seed GPS + execute route
    client
        .post(format!("{base}/v1/telemetry"))
        .bearer_auth(TEST_TOKEN)
        .json(&json!({
            "device_id": "phone",
            "ts_unix_ms": 1_795_678_900_000_i64,
            "lat": 19.0760,
            "lon": 72.8777,
            "accuracy_m": 8.0,
            "speed_mps": 10.0,
            "heading_deg": 0.0
        }))
        .send()
        .await
        .unwrap();

    let route_res: Value = client
        .post(format!("{base}/v1/execute"))
        .bearer_auth(TEST_TOKEN)
        .json(&json!({
            "action": "route",
            "vehicle": "two_wheeler",
            "destination": "19.1136,72.8697",
            "start_guidance": true
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(route_res["ok"], true);
    assert!(route_res["total_distance_km"].as_f64().unwrap() > 1.0);

    // Register a pending alert, inspect via GET /v1/events, and resolve via POST /v1/events/{id}/resolve
    let alert_id = deterministic_alert_id("trip-1", "CORRIDOR_MATCH", "watch:grocery", "node:123");
    engine
        .register_pending_alert(SpatialAlert {
            alert_id: alert_id.clone(),
            event: AlertEventType::CorridorMatch,
            urgency: AlertUrgency::TimelyWindow,
            requires_action: true,
            subject_id: "watch:grocery".to_string(),
            title: "Grocery Stop Ahead".to_string(),
            summary: "Reliance Fresh ahead".to_string(),
            spoken_brief: "Reliance Fresh ahead, stop?".to_string(),
            created_at: 1000,
            expires_at: 1120,
            payload: json!({ "poi_id": "node:123" }),
        })
        .await;

    let events: Value = client
        .get(format!("{base}/v1/events"))
        .bearer_auth(TEST_TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(events.as_array().unwrap().len(), 1);
    assert_eq!(events[0]["alert"]["alert_id"], alert_id);

    let resolved = client
        .post(format!("{base}/v1/events/{alert_id}/resolve"))
        .bearer_auth(TEST_TOKEN)
        .json(&json!({ "outcome": "approved", "user_text": "Yes" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resolved.status(), 200);
    assert_eq!(buf.list()[0].status, AlertStatus::Resolved);

    // Resolving unknown alert_id returns 404 Not Found
    let missing = client
        .post(format!("{base}/v1/events/does-not-exist/resolve"))
        .bearer_auth(TEST_TOKEN)
        .json(&json!({ "outcome": "rejected" }))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);
}

/// Verifies persistent WebSocket GPS fix streaming with Bearer authentication on `GET /v1/telemetry/ws`.
#[tokio::test]
async fn test_telemetry_websocket_streaming() {
    let (base, engine, _buf, _dir) = spawn_locationd_server().await;
    let ws_url = format!("{}/v1/telemetry/ws", base.replacen("http://", "ws://", 1));

    let mut req = ws_url.into_client_request().unwrap();
    req.headers_mut().insert(
        "Authorization",
        HeaderValue::from_str(&format!("Bearer {TEST_TOKEN}")).unwrap(),
    );

    let (mut ws_stream, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    let fix_json = json!({
        "device_id": "phone_ws",
        "ts_unix_ms": 1_795_678_910_000_i64,
        "lat": 19.0801,
        "lon": 72.8782,
        "accuracy_m": 6.5,
        "speed_mps": 9.5,
        "heading_deg": 10.0
    })
    .to_string();

    ws_stream.send(WsMessage::Text(fix_json.into())).await.unwrap();
    let reply = ws_stream.next().await.unwrap().unwrap();
    let ack: Value = serde_json::from_str(reply.to_text().unwrap()).unwrap();
    assert_eq!(ack["ok"], true);
    assert_eq!(ack["accepted"], true);
    assert_eq!(engine.breadcrumb_count(), 1);

    // Batch array over WebSocket (1 valid + 1 poor-accuracy discarded)
    let batch_json = json!([
        {
            "device_id": "phone_ws",
            "ts_unix_ms": 1_795_678_915_000_i64,
            "lat": 19.0805,
            "lon": 72.8782,
            "accuracy_m": 6.0,
            "speed_mps": 9.5,
            "heading_deg": 10.0
        },
        {
            "device_id": "phone_ws",
            "ts_unix_ms": 1_795_678_920_000_i64,
            "lat": 19.0809,
            "lon": 72.8782,
            "accuracy_m": 150.0,
            "speed_mps": 9.5,
            "heading_deg": 10.0
        }
    ])
    .to_string();
    ws_stream.send(WsMessage::Text(batch_json.into())).await.unwrap();
    let batch_reply = ws_stream.next().await.unwrap().unwrap();
    let batch_ack: Value = serde_json::from_str(batch_reply.to_text().unwrap()).unwrap();
    assert_eq!(batch_ack["ok"], true);
    assert_eq!(batch_ack["accepted"], 1);
    assert_eq!(batch_ack["discarded"], 1);
    assert_eq!(engine.breadcrumb_count(), 2);

    let _ = ws_stream.close(None).await;
}

/// A page on another address may call the server only when listed, and still needs the token.
#[tokio::test]
async fn only_listed_origins_are_allowed() {
    use axum::{Router, routing::get};
    for (setting, origin, expected) in [
        ("https://app.example/", "https://app.example", Some("https://app.example")),
        ("https://app.example", "https://evil.example", None),
        ("", "https://app.example", None),
        ("*", "https://any.example", Some("*")),
    ] {
        let app = location::allow_origins(Router::new().route("/x", get(|| async { "ok" })), setting);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/x", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let res = reqwest::Client::new().get(&url).header("Origin", origin).send().await.unwrap();
        let got = res.headers().get("access-control-allow-origin").map(|v| v.to_str().unwrap());
        assert_eq!(got, expected, "setting {setting:?}, origin {origin}");
    }
}
