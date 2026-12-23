#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::routing::{get, post};
use axum::Json;
use chrono::Utc;
use location::types::{
    AlertEventType, AlertUrgency, AmbientContext, CueStage, MotionState, OsmPoi, SpatialAlert,
    TelemetryFix, TurnDirection, UpcomingTurn, VehicleProfile,
};
use location::{
    AgentLinkServer, AppConfig, AuthorizationLevel, CallContext, CallerKind, CompositeSink,
    EventBufferSink, EventSink, LocationEngine, MemoryStore, PidLock, AgentEventSink,
    build_agent_card, build_board_set_many_payload, encode_polyline6, lat_lon_to_h3_i64,
    send_agent_offer, validate_agent_card,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, UnixListener, UnixStream};
use tokio::sync::watch;

async fn uds_roundtrip(sock_path: &Path, request: &Value) -> Value {
    let stream = UnixStream::connect(sock_path)
        .await
        .expect("connect to unix socket");
    let (reader, mut writer) = stream.into_split();
    let mut line = serde_json::to_string(request).unwrap();
    line.push('\n');
    writer.write_all(line.as_bytes()).await.unwrap();
    writer.flush().await.unwrap();

    let mut buf_reader = BufReader::new(reader);
    let mut reply_line = String::new();
    let n = buf_reader.read_line(&mut reply_line).await.unwrap();
    assert!(n > 0, "expected newline-JSON reply from unix socket");
    serde_json::from_str(&reply_line).expect("parse JSON reply")
}

async fn spawn_mock_uds_collector(
    sock_path: &Path,
    reply_json: Value,
) -> (Arc<Mutex<Vec<Value>>>, watch::Sender<bool>) {
    if sock_path.exists() {
        let _ = std::fs::remove_file(sock_path);
    }
    let listener = UnixListener::bind(sock_path).expect("bind mock unix socket");
    let received = Arc::new(Mutex::new(Vec::<Value>::new()));
    let (stop_tx, mut stop_rx) = watch::channel(false);

    let rec_clone = Arc::clone(&received);
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = stop_rx.changed() => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { break };
                    let rec = Arc::clone(&rec_clone);
                    let reply = reply_json.clone();
                    tokio::spawn(async move {
                        let (reader, mut writer) = stream.into_split();
                        let mut buf_reader = BufReader::new(reader);
                        let mut line = String::new();
                        if let Ok(n) = buf_reader.read_line(&mut line).await
                            && n > 0
                            && let Ok(val) = serde_json::from_str::<Value>(&line)
                        {
                            rec.lock().unwrap().push(val);
                            let mut resp = serde_json::to_string(&reply).unwrap();
                            resp.push('\n');
                            let _ = writer.write_all(resp.as_bytes()).await;
                            let _ = writer.flush().await;
                        }
                    });
                }
            }
        }
    });

    (received, stop_tx)
}

async fn spawn_mock_valhalla() -> String {
    let route_shape = encode_polyline6(&[
        (19.0760, 72.8777),
        (19.0785, 72.8782),
        (19.0812, 72.8790),
        (19.0900, 72.8790),
    ])
    .unwrap();

    #[derive(Clone)]
    struct MockState {
        shape: String,
    }

    let state = MockState { shape: route_shape };

    let app = Router::new()
        .route("/status", get(|| async { Json(json!({"version": "3.5"})) }))
        .route(
            "/route",
            post(|State(st): State<MockState>, Json(body): Json<Value>| async move {
                let loc_count = body
                    .get("locations")
                    .and_then(Value::as_array)
                    .map(|a| a.len())
                    .unwrap_or(2);
                let time_s = if loc_count > 2 { 780.0 } else { 600.0 };
                Json(json!({
                    "trip": {
                        "summary": {"time": time_s, "length": 3.4},
                        "legs": [{
                            "shape": st.shape,
                            "maneuvers": [
                                {
                                    "type": 1,
                                    "instruction": "Head north on Link Road",
                                    "street_names": ["Link Road"],
                                    "length": 1.6,
                                    "time": 300.0,
                                    "begin_shape_index": 0,
                                    "end_shape_index": 2
                                },
                                {
                                    "type": 4,
                                    "instruction": "Arrive at Home",
                                    "street_names": ["Link Road"],
                                    "length": 0.0,
                                    "time": 0.0,
                                    "begin_shape_index": 3,
                                    "end_shape_index": 3
                                }
                            ]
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
                        "way_id": 445566,
                        "names": ["Link Road"],
                        "begin_heading": 10.0
                    }]
                }))
            }),
        )
        .with_state(state);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

fn setup_test_engine(
    tmp: &TempDir,
    valhalla_url: String,
    agent_sink: Option<Arc<AgentEventSink>>,
) -> (Arc<LocationEngine<CompositeSink>>, Arc<EventBufferSink>) {
    let mut cfg = AppConfig::default();
    cfg.runtime.db_path = tmp.path().join("location.db").to_string_lossy().to_string();
    cfg.runtime.valhalla_url = valhalla_url;
    cfg.feeds.weather_aqi_enabled = false;
    cfg.radar.corridor_lookahead_m = 1500.0;

    let store = MemoryStore::open(&cfg.runtime.db_path).unwrap();
    let buffer = Arc::new(EventBufferSink::new(100));
    let sink = Arc::new(CompositeSink::with_agent(
        Arc::clone(&buffer),
        None,
        agent_sink,
    ));
    let engine = Arc::new(LocationEngine::new(cfg, store, sink));
    (engine, buffer)
}

#[tokio::test]
async fn test_agent_card_bounds_permissions_pid_lock_and_describe() {
    let card = build_agent_card();
    validate_agent_card(&card).expect("canonical AgentCard must satisfy all card rules");

    let tmp = TempDir::new().unwrap();
    let runtime_dir = tmp.path().join("runtime");
    let sock_path = runtime_dir.join("location.sock");
    let pid_path = runtime_dir.join("location.pid");
    let agent_sock = runtime_dir.join("agent.sock");

    let valhalla_url = spawn_mock_valhalla().await;
    let (engine, _buffer) = setup_test_engine(&tmp, valhalla_url, None);

    // Pre-create a stale socket file to confirm bind_socket cleans it up once PID lock is acquired.
    std::fs::create_dir_all(&runtime_dir).unwrap();
    std::fs::write(&sock_path, b"stale").unwrap();

    let (listener, pid_lock) =
        AgentLinkServer::<CompositeSink>::bind_socket(&sock_path, &pid_path).unwrap();

    // Verify restrictive 0750 runtime dir and 0600 socket permissions.
    let dir_mode = std::fs::metadata(&runtime_dir).unwrap().permissions().mode() & 0o777;
    assert_eq!(dir_mode, 0o750, "runtime dir must be 0750");
    let sock_mode = std::fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(sock_mode, 0o600, "location.sock must be 0600");

    // Second PID lock acquisition must fail while first holds flock.
    assert!(
        PidLock::acquire(pid_path.clone()).is_err(),
        "second PidLock on same pid file must be refused"
    );

    let (stop_tx, mut stop_rx) = watch::channel(false);
    let server = Arc::new(AgentLinkServer::new(engine));
    let serve_handle = tokio::spawn(async move {
        let _ = server
            .serve(listener, async move {
                let _ = stop_rx.wait_for(|&v| v).await;
            })
            .await;
    });

    // Mock agent.sock receives best-effort agent_offer.
    let (agent_msgs, agent_stop) =
        spawn_mock_uds_collector(&agent_sock, json!({"ok": true, "accepted": true})).await;
    send_agent_offer(&agent_sock).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    {
        let msgs = agent_msgs.lock().unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["op"], "agent_offer");
        assert_eq!(msgs[0]["agent_id"], "location");
    }

    // Call agent.describe on location.sock.
    let desc = uds_roundtrip(&sock_path, &json!({"op": "agent.describe", "v": 1})).await;
    assert_eq!(desc["ok"], true);
    assert_eq!(desc["v"], 1);
    assert_eq!(desc["card"]["agent_id"], "location");
    assert_eq!(desc["card"]["contract"], 1);

    let tools = desc["card"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 8);
    let resolve_tool = tools
        .iter()
        .find(|t| t["name"] == "resolve_alert")
        .expect("resolve_alert tool present");
    assert_eq!(resolve_tool["offered"], false);
    assert_eq!(desc["card"]["claims"].as_array().unwrap().len(), 8);
    assert_eq!(
        desc["card"]["interactions"],
        json!(["notice", "question", "approval"])
    );

    let _ = agent_stop.send(true);
    let _ = stop_tx.send(true);
    let _ = serve_handle.await;

    // Dropping PidLock removes location.sock and location.pid cleanly.
    drop(pid_lock);
    assert!(!sock_path.exists());
    assert!(!pid_path.exists());
}

#[tokio::test]
async fn test_wire_version_negotiation_and_error_mapping() {
    let tmp = TempDir::new().unwrap();
    let sock_path = tmp.path().join("location.sock");
    let pid_path = tmp.path().join("location.pid");

    let valhalla_url = spawn_mock_valhalla().await;
    let (engine, _buffer) = setup_test_engine(&tmp, valhalla_url, None);
    let (listener, _lock) =
        AgentLinkServer::<CompositeSink>::bind_socket(&sock_path, &pid_path).unwrap();

    let (stop_tx, mut stop_rx) = watch::channel(false);
    let server = Arc::new(AgentLinkServer::new(engine));
    tokio::spawn(async move {
        let _ = server
            .serve(listener, async move {
                let _ = stop_rx.wait_for(|&v| v).await;
            })
            .await;
    });

    // Missing v defaults to 1; v=2 accepted.
    let r_default = uds_roundtrip(&sock_path, &json!({"op": "agent.describe"})).await;
    assert_eq!(r_default["ok"], true);
    let r_v2 = uds_roundtrip(&sock_path, &json!({"op": "agent.describe", "v": 2})).await;
    assert_eq!(r_v2["ok"], true);

    // Boolean v and out-of-range v rejected with unsupported_version + supported: [1, 2].
    let r_bool = uds_roundtrip(&sock_path, &json!({"op": "agent.describe", "v": true})).await;
    assert_eq!(r_bool["ok"], false);
    assert_eq!(r_bool["error_code"], "unsupported_version");
    assert_eq!(r_bool["supported"], json!([1, 2]));
    assert_eq!(r_bool["retryable"], false);

    let r_v99 = uds_roundtrip(&sock_path, &json!({"op": "agent.describe", "v": 99})).await;
    assert_eq!(r_v99["error_code"], "unsupported_version");
    assert_eq!(r_v99["supported"], json!([1, 2]));

    // Missing request_id -> bad_request.
    let r_missing_id = uds_roundtrip(
        &sock_path,
        &json!({"op": "agent.call", "v": 1, "tool": "snapshot", "args": {}}),
    )
    .await;
    assert_eq!(r_missing_id["error_code"], "bad_request");

    // Unknown tool -> unknown_tool.
    let r_unknown = uds_roundtrip(
        &sock_path,
        &json!({"op": "agent.call", "v": 1, "request_id": "req-1", "tool": "teleport", "args": {}}),
    )
    .await;
    assert_eq!(r_unknown["error_code"], "unknown_tool");

    // Unknown alert_id -> NotFound mapped to refused (non-retryable).
    let r_not_found = uds_roundtrip(
        &sock_path,
        &json!({
            "op": "agent.call",
            "v": 1,
            "request_id": "req-2",
            "tool": "resolve_alert",
            "args": {"alert_id": "missing-alert", "outcome": "approved"}
        }),
    )
    .await;
    assert_eq!(r_not_found["ok"], false);
    assert_eq!(r_not_found["error_code"], "refused");
    assert_eq!(r_not_found["retryable"], false);

    let _ = stop_tx.send(true);
}

#[tokio::test]
async fn test_call_context_tightening_and_memory_write_guard() {
    // Pure CallContext tightening checks.
    let bad_caller = CallContext::from_wire(Some(&json!({
        "caller": "superuser",
        "authorization": "preapproved",
        "tainted": false
    })));
    assert_eq!(bad_caller.caller, CallerKind::Unauthorized);
    assert_eq!(bad_caller.authorization, AuthorizationLevel::Review);
    assert!(!bad_caller.allows_persistent_writes());

    let tainted_owner = CallContext::from_wire(Some(&json!({
        "caller": "owner_typed",
        "authorization": "preapproved",
        "tainted": true
    })));
    assert_eq!(tainted_owner.authorization, AuthorizationLevel::Review);
    assert!(!tainted_owner.allows_persistent_writes());

    let approved_owner = CallContext::from_wire(Some(&json!({
        "caller": "owner_typed",
        "authorization": "preapproved",
        "tainted": false
    })));
    assert_eq!(approved_owner.authorization, AuthorizationLevel::Preapproved);
    assert!(approved_owner.allows_persistent_writes());

    // Live socket enforcement on tool == "memory".
    let tmp = TempDir::new().unwrap();
    let sock_path = tmp.path().join("location.sock");
    let pid_path = tmp.path().join("location.pid");

    let valhalla_url = spawn_mock_valhalla().await;
    let (engine, _buffer) = setup_test_engine(&tmp, valhalla_url, None);
    let (listener, _lock) =
        AgentLinkServer::<CompositeSink>::bind_socket(&sock_path, &pid_path).unwrap();

    let (stop_tx, mut stop_rx) = watch::channel(false);
    let server = Arc::new(AgentLinkServer::new(engine));
    tokio::spawn(async move {
        let _ = server
            .serve(listener, async move {
                let _ = stop_rx.wait_for(|&v| v).await;
            })
            .await;
    });

    // 1. Guest claiming preapproved is refused (forbidden).
    let guest_write = uds_roundtrip(
        &sock_path,
        &json!({
            "op": "agent.call",
            "v": 1,
            "request_id": "mem-guest",
            "tool": "memory",
            "args": {"op": "upsert_note", "target": "Home", "lat": 19.1, "lon": 72.8, "note": "Apt"},
            "context": {"caller": "guest", "authorization": "preapproved", "tainted": false}
        }),
    )
    .await;
    assert_eq!(guest_write["ok"], false);
    assert_eq!(guest_write["error_code"], "forbidden");

    // 2. Owner with authorization=review (unconfirmed/speculative) triggers EngineError::Refused -> forbidden.
    let review_write = uds_roundtrip(
        &sock_path,
        &json!({
            "op": "agent.call",
            "v": 1,
            "request_id": "mem-review",
            "tool": "memory",
            "args": {"op": "upsert_note", "target": "Home", "lat": 19.1, "lon": 72.8, "note": "Apt"},
            "context": {"caller": "owner_typed", "authorization": "review", "tainted": false}
        }),
    )
    .await;
    assert_eq!(review_write["ok"], false);
    assert_eq!(review_write["error_code"], "forbidden");

    // 3. Untainted owner with preapproved succeeds, and undeclared extra properties are stripped.
    let ok_write = uds_roundtrip(
        &sock_path,
        &json!({
            "op": "agent.call",
            "v": 1,
            "request_id": "mem-ok",
            "tool": "memory",
            "args": {
                "op": "upsert_note",
                "target": "Home",
                "lat": 19.1136,
                "lon": 72.8697,
                "note": "My apartment",
                "undeclared_injected_field": "should be stripped"
            },
            "context": {"caller": "owner_typed", "authorization": "preapproved", "tainted": false}
        }),
    )
    .await;
    assert_eq!(ok_write["ok"], true);
    assert_eq!(ok_write["result"]["op"], "upsert_note");

    // 4. Read-only memory list succeeds even with authorization=review.
    let list_res = uds_roundtrip(
        &sock_path,
        &json!({
            "op": "agent.call",
            "v": 1,
            "request_id": "mem-list",
            "tool": "memory",
            "args": {"op": "list"},
            "context": {"caller": "owner_typed", "authorization": "review", "tainted": false}
        }),
    )
    .await;
    assert_eq!(list_res["ok"], true);
    assert_eq!(list_res["result"]["entries"].as_array().unwrap().len(), 1);
    assert_eq!(list_res["result"]["entries"][0]["target_label"], "Home");

    let _ = stop_tx.send(true);
}

#[tokio::test]
async fn test_request_id_idempotency_and_non_caching_of_errors() {
    let tmp = TempDir::new().unwrap();
    let sock_path = tmp.path().join("location.sock");
    let pid_path = tmp.path().join("location.pid");

    let valhalla_url = spawn_mock_valhalla().await;
    let (engine, _buffer) = setup_test_engine(&tmp, valhalla_url, None);
    let (listener, _lock) =
        AgentLinkServer::<CompositeSink>::bind_socket(&sock_path, &pid_path).unwrap();

    let (stop_tx, mut stop_rx) = watch::channel(false);
    let server = Arc::new(AgentLinkServer::new(engine));
    tokio::spawn(async move {
        let _ = server
            .serve(listener, async move {
                let _ = stop_rx.wait_for(|&v| v).await;
            })
            .await;
    });

    // Error reply must NOT be cached under the same request_id.
    let err_attempt = uds_roundtrip(
        &sock_path,
        &json!({
            "op": "agent.call",
            "v": 1,
            "request_id": "retryable-id-1",
            "tool": "memory",
            "args": {"op": "upsert_note", "target": "Office", "lat": 19.07, "lon": 72.87},
            "context": {"caller": "owner_typed", "authorization": "review", "tainted": false}
        }),
    )
    .await;
    assert_eq!(err_attempt["ok"], false);

    let ok_retry = uds_roundtrip(
        &sock_path,
        &json!({
            "op": "agent.call",
            "v": 1,
            "request_id": "retryable-id-1",
            "tool": "memory",
            "args": {"op": "upsert_note", "target": "Office", "lat": 19.07, "lon": 72.87},
            "context": {"caller": "owner_typed", "authorization": "preapproved", "tainted": false}
        }),
    )
    .await;
    assert_eq!(ok_retry["ok"], true);
    let first_id = ok_retry["result"]["id"].as_str().unwrap().to_string();

    // Replay same request_id returns cached ok:true reply deterministically.
    let replay = uds_roundtrip(
        &sock_path,
        &json!({
            "op": "agent.call",
            "v": 1,
            "request_id": "retryable-id-1",
            "tool": "memory",
            "args": {"op": "upsert_note", "target": "Office", "lat": 19.07, "lon": 72.87},
            "context": {"caller": "owner_typed", "authorization": "preapproved", "tainted": false}
        }),
    )
    .await;
    assert_eq!(replay["ok"], true);
    assert_eq!(replay["result"]["id"], first_id);

    // Concurrent calls sharing one request_id receive identical reply via in-flight dedup.
    let req_concurrent = json!({
        "op": "agent.call",
        "v": 1,
        "request_id": "concurrent-watch-1",
        "tool": "watch",
        "args": {
            "op": "set",
            "watch_id": "watch:pharmacy",
            "owner_module": "health",
            "categories": ["pharmacy"],
            "max_detour_m": 250
        },
        "context": {"caller": "owner_typed", "authorization": "preapproved", "tainted": false}
    });
    let (r1, r2) = tokio::join!(
        uds_roundtrip(&sock_path, &req_concurrent),
        uds_roundtrip(&sock_path, &req_concurrent),
    );
    assert_eq!(r1["ok"], true);
    assert_eq!(r1, r2);

    let _ = stop_tx.send(true);
}

#[tokio::test]
async fn test_agent_sink_announce_ask_retry_queue_expiry_and_withdrawal() {
    let tmp = TempDir::new().unwrap();
    let agent_sock = tmp.path().join("agent.sock");
    let board_sock = tmp.path().join("board.sock");

    let sink = AgentEventSink::with_backoff(
        agent_sock.clone(),
        board_sock,
        128,
        Duration::from_millis(50),
        Duration::from_millis(150),
    );

    let now = Utc::now().timestamp();

    // 1. Already-expired NAVIGATION_CUE is dropped immediately without enqueueing.
    sink.emit_alert(SpatialAlert {
        alert_id: "nav-expired-1".to_string(),
        event: AlertEventType::NavigationCue,
        urgency: AlertUrgency::TimelyWindow,
        requires_action: false,
        subject_id: "route:maneuver_1".to_string(),
        title: "Turn Left".to_string(),
        summary: "Turn left onto Link Road".to_string(),
        spoken_brief: "Turn left now".to_string(),
        created_at: now - 30,
        expires_at: now - 1,
        payload: json!({"stage": "turn_now"}),
    })
    .await;
    assert_eq!(sink.queued_len(), 0);

    // 2. While agent.sock is offline, enqueue a non-actionable HAZARD_ALERT and a CORRIDOR_MATCH.
    sink.emit_alert(SpatialAlert {
        alert_id: "hazard-1".to_string(),
        event: AlertEventType::HazardAlert,
        urgency: AlertUrgency::CriticalInterrupt,
        requires_action: false,
        subject_id: "corridor:weh".to_string(),
        title: "Severe Traffic Ahead".to_string(),
        summary: "Standstill traffic ahead on Western Express Hwy (+12 min).".to_string(),
        spoken_brief: "Traffic jam ahead, expect 12 minute delay.".to_string(),
        created_at: now,
        expires_at: now + 180,
        payload: json!({"delay_min": 12}),
    })
    .await;

    sink.emit_alert(SpatialAlert {
        alert_id: "unsent-poi-1".to_string(),
        event: AlertEventType::CorridorMatch,
        urgency: AlertUrgency::TimelyWindow,
        requires_action: true,
        subject_id: "watch:grocery".to_string(),
        title: "Grocery Stop".to_string(),
        summary: "Reliance Fresh 400m ahead".to_string(),
        spoken_brief: "Reliance Fresh ahead, stop?".to_string(),
        created_at: now,
        expires_at: now + 120,
        payload: json!({"poi_id": "node:1"}),
    })
    .await;

    // Withdraw unsent-poi-1 BEFORE agent.sock starts -> must purge locally and never be sent.
    sink.withdraw_alert("unsent-poi-1", "passed_poi").await;
    assert_eq!(sink.queued_len(), 1);

    // 3. Bring mock agent.sock online; queued HAZARD_ALERT delivers via retry queue.
    let (agent_msgs, agent_stop) =
        spawn_mock_uds_collector(&agent_sock, json!({"ok": true, "accepted": true})).await;

    for _ in 0..30 {
        if !agent_msgs.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    {
        let msgs = agent_msgs.lock().unwrap();
        assert_eq!(msgs.len(), 1, "only the non-withdrawn HAZARD_ALERT should arrive");
        let m = &msgs[0];
        assert_eq!(m["op"], "announce");
        assert_eq!(m["v"], 1);
        assert_eq!(m["agent_id"], "location");
        assert_eq!(m["interaction_id"], "n-hazard-1");
        assert_eq!(m["kind"], "notice");
        assert_eq!(m["event"], "HAZARD_ALERT");
        assert_eq!(m["payload"]["notice"]["notice_id"], "hazard-1");
        assert_eq!(m["payload"]["notice"]["importance"], "now");
        assert_eq!(m["payload"]["notice"]["severity"], "high");
        assert_eq!(m["payload"]["notice"]["kind"], "warning");
    }

    // 4. Emit live actionable CORRIDOR_MATCH -> arrives as op: "ask", kind: "question";
    //    then withdraw -> arrives as op: "withdraw_interaction" with exact interaction_id.
    sink.emit_alert(SpatialAlert {
        alert_id: "f3c18a20-7e44-5b91-a210-91b7c32a881e".to_string(),
        event: AlertEventType::CorridorMatch,
        urgency: AlertUrgency::TimelyWindow,
        requires_action: true,
        subject_id: "watch:grocery".to_string(),
        title: "Grocery Stop Ahead".to_string(),
        summary: "Reliance Fresh is 600 m ahead (+3 min detour). Want to stop?".to_string(),
        spoken_brief: "Reliance Fresh 600 meters ahead, stop for groceries?".to_string(),
        created_at: now,
        expires_at: now + 120,
        payload: json!({"poi_id": "node:123456789"}),
    })
    .await;

    for _ in 0..30 {
        if agent_msgs.lock().unwrap().len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    sink.withdraw_alert("f3c18a20-7e44-5b91-a210-91b7c32a881e", "passed_poi")
        .await;

    for _ in 0..30 {
        if agent_msgs.lock().unwrap().len() >= 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    {
        let msgs = agent_msgs.lock().unwrap();
        assert_eq!(msgs.len(), 3);
        let ask = &msgs[1];
        assert_eq!(ask["op"], "ask");
        assert_eq!(ask["kind"], "question");
        assert_eq!(ask["interaction_id"], "f3c18a20-7e44-5b91-a210-91b7c32a881e");
        assert_eq!(
            ask["payload"]["options"],
            json!(["Yes, add stop", "No, skip"])
        );

        let withdraw = &msgs[2];
        assert_eq!(withdraw["op"], "withdraw_interaction");
        assert_eq!(
            withdraw["interaction_id"],
            "f3c18a20-7e44-5b91-a210-91b7c32a881e"
        );
        assert_eq!(withdraw["reason"], "passed_poi");
    }

    let _ = agent_stop.send(true);
}

#[tokio::test]
async fn test_board_sock_typed_hygiene_and_no_free_strings() {
    let tmp = TempDir::new().unwrap();
    let agent_sock = tmp.path().join("agent.sock");
    let board_sock = tmp.path().join("board.sock");

    let (board_msgs, board_stop) =
        spawn_mock_uds_collector(&board_sock, json!({"ok": true})).await;

    let sink = AgentEventSink::new(agent_sock, board_sock, 128);
    let ctx = AmbientContext {
        motion_state: MotionState::MovingGuided,
        vehicle: VehicleProfile::TwoWheeler,
        speed_kph: 42.3,
        heading_deg: 350.0,
        lat: Some(19.08),
        lon: Some(72.88),
        current_road: Some("Western Express Hwy".to_string()),
        locality: Some("Andheri West".to_string()),
        nearest_landmark: Some("Infiniti Mall".to_string()),
        destination_label: Some("Home".to_string()),
        inferred_destination: false,
        eta_min: Some(14.5),
        rain_hazard_active: true,
        hands_free_recommended: true,
        next_turn: Some(UpcomingTurn {
            maneuver_index: 1,
            direction: TurnDirection::Left,
            instruction: "Turn left onto Link Road".to_string(),
            street_name: Some("Link Road".to_string()),
            distance_m: 140.0,
            eta_s: 12.0,
            turn_lat: 19.082,
            turn_lon: 72.88,
            recommended_speed_kph: Some(20.0),
            should_slow_down: true,
            braking_distance_m: 38.0,
            wet_road_margin: true,
            stage: CueStage::SlowDown,
            deceleration_advisory: Some("Slow down for left turn".to_string()),
            then_direction: None,
        }),
        next_stop: None,
        updated_at: 1_795_678_950,
    };

    // Pure builder check + live UDS publish check.
    let expected = build_board_set_many_payload(&ctx);
    sink.publish_ambient(ctx).await;

    for _ in 0..20 {
        if !board_msgs.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let msgs = board_msgs.lock().unwrap();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0], expected);
    assert_eq!(msgs[0]["op"], "board.set_many");
    assert_eq!(msgs[0]["namespace"], "location");

    let vals = msgs[0]["values"].as_object().unwrap();
    let allowed = [
        "motion_state",
        "vehicle",
        "speed_kph",
        "eta_min",
        "rain_hazard_active",
        "hands_free_recommended",
        "updated_at",
    ];
    for key in vals.keys() {
        assert!(
            allowed.contains(&key.as_str()),
            "unexpected free-string or undeclared board key: {key}"
        );
    }
    assert_eq!(vals["motion_state"], "moving_guided");
    assert_eq!(vals["vehicle"], "two_wheeler");
    assert_eq!(vals["speed_kph"], 42.3);
    assert_eq!(vals["eta_min"], 14.5);
    assert_eq!(vals["rain_hazard_active"], true);
    assert_eq!(vals["hands_free_recommended"], true);
    assert_eq!(vals["updated_at"], 1_795_678_950);

    let _ = board_stop.send(true);
}

#[tokio::test]
async fn test_end_to_end_closed_loop_grocery_watch_over_uds() {
    let tmp = TempDir::new().unwrap();
    let location_sock = tmp.path().join("location.sock");
    let pid_path = tmp.path().join("location.pid");
    let agent_sock = tmp.path().join("agent.sock");
    let board_sock = tmp.path().join("board.sock");

    let (agent_msgs, agent_stop) =
        spawn_mock_uds_collector(&agent_sock, json!({"ok": true, "accepted": true})).await;
    let (board_msgs, board_stop) =
        spawn_mock_uds_collector(&board_sock, json!({"ok": true})).await;

    let valhalla_url = spawn_mock_valhalla().await;
    let agent_sink = Arc::new(AgentEventSink::with_backoff(
        agent_sock.clone(),
        board_sock.clone(),
        128,
        Duration::from_millis(30),
        Duration::from_millis(100),
    ));
    let (engine, _buffer) = setup_test_engine(&tmp, valhalla_url, Some(agent_sink));

    // Seed Reliance Fresh along the guided route corridor.
    let poi_lat = 19.0812;
    let poi_lon = 72.8790;
    let (h3_res9, h3_res10) = lat_lon_to_h3_i64(poi_lat, poi_lon).unwrap();
    engine
        .memory()
        .bulk_upsert_pois(vec![OsmPoi {
            osm_id: "node:123456789".to_string(),
            name: "Reliance Fresh".to_string(),
            category: "supermarket".to_string(),
            raw_tags_json: r#"{"opening_hours":"24/7"}"#.to_string(),
            lat: poi_lat,
            lon: poi_lon,
            h3_res9,
            h3_res10,
        }])
        .await
        .unwrap();

    let (listener, _lock) =
        AgentLinkServer::<CompositeSink>::bind_socket(&location_sock, &pid_path).unwrap();
    let (stop_tx, mut stop_rx) = watch::channel(false);
    let server = Arc::new(AgentLinkServer::new(Arc::clone(&engine)));
    tokio::spawn(async move {
        let _ = server
            .serve(listener, async move {
                let _ = stop_rx.wait_for(|&v| v).await;
            })
            .await;
    });

    // 1. Register grocery watch over location.sock.
    let watch_resp = uds_roundtrip(
        &location_sock,
        &json!({
            "op": "agent.call",
            "v": 1,
            "request_id": "e2e-watch-1",
            "tool": "watch",
            "args": {
                "op": "set",
                "watch_id": "watch:grocery",
                "owner_module": "grocery",
                "categories": ["supermarket"],
                "max_detour_m": 250
            },
            "context": {"caller": "owner_typed", "authorization": "preapproved", "tainted": false}
        }),
    )
    .await;
    assert_eq!(watch_resp["ok"], true);

    // 2. Save Home alias via memory tool, then start guided route via execute tool.
    let home_resp = uds_roundtrip(
        &location_sock,
        &json!({
            "op": "agent.call",
            "v": 1,
            "request_id": "e2e-home-1",
            "tool": "memory",
            "args": {"op": "upsert_note", "target": "Home", "lat": 19.0900, "lon": 72.8790, "note": "Home"},
            "context": {"caller": "owner_typed", "authorization": "preapproved", "tainted": false}
        }),
    )
    .await;
    assert_eq!(home_resp["ok"], true);

    let route_resp = uds_roundtrip(
        &location_sock,
        &json!({
            "op": "agent.call",
            "v": 1,
            "request_id": "e2e-route-1",
            "tool": "execute",
            "args": {
                "action": "route",
                "vehicle": "two_wheeler",
                "origin": "19.0760,72.8777",
                "destination": "Home",
                "start_guidance": true
            },
            "context": {"caller": "owner_typed", "authorization": "preapproved", "tainted": false}
        }),
    )
    .await;
    assert_eq!(route_resp["ok"], true);

    // 3. Stream live GPS fix moving north toward Reliance Fresh (~600m ahead).
    let now_ms = Utc::now().timestamp_millis();
    engine
        .ingest_telemetry(TelemetryFix {
            device_id: "phone".to_string(),
            ts_unix_ms: now_ms,
            lat: 19.0760,
            lon: 72.8777,
            accuracy_m: 6.0,
            speed_mps: 10.0,
            heading_deg: 10.0,
            vehicle_hint: Some(VehicleProfile::TwoWheeler),
            imu: None,
        })
        .await
        .unwrap();

    // Wait for CORRIDOR_MATCH ask on agent.sock and typed ambient update on board.sock.
    let mut matched_alert_id: Option<String> = None;
    for _ in 0..40 {
        {
            let msgs = agent_msgs.lock().unwrap();
            if let Some(ask) = msgs
                .iter()
                .find(|m| m["op"] == "ask" && m["event"] == "CORRIDOR_MATCH")
            {
                matched_alert_id = ask["interaction_id"].as_str().map(ToString::to_string);
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }

    let alert_id = matched_alert_id.expect("expected CORRIDOR_MATCH ask on agent.sock");
    {
        let bmsgs = board_msgs.lock().unwrap();
        assert!(
            bmsgs
                .iter()
                .any(|m| m["op"] == "board.set_many" && m["values"]["motion_state"] == "moving_guided"),
            "expected moving_guided typed update on board.sock"
        );
    }

    // 4. Approve stop via hidden resolve_alert tool on location.sock -> route splices cleanly.
    let resolve_resp = uds_roundtrip(
        &location_sock,
        &json!({
            "op": "agent.call",
            "v": 1,
            "request_id": "e2e-resolve-1",
            "tool": "resolve_alert",
            "args": {
                "alert_id": alert_id,
                "outcome": "approved",
                "user_text": "Yes, add it"
            },
            "context": {"caller": "owner_typed", "authorization": "preapproved", "tainted": false}
        }),
    )
    .await;
    assert_eq!(resolve_resp["ok"], true);
    assert_eq!(resolve_resp["result"]["outcome"], "approved");
    assert!(
        resolve_resp["result"]["updated_route"].is_object(),
        "approved CORRIDOR_MATCH must splice stop and return updated_route"
    );

    let _ = agent_stop.send(true);
    let _ = board_stop.send(true);
    let _ = stop_tx.send(true);
}

#[tokio::test]
async fn test_uds_plan_compare_select_disambiguate_and_compact_output() {
    let tmp = TempDir::new().unwrap();
    let location_sock = tmp.path().join("location.sock");
    let pid_path = tmp.path().join("location.pid");

    // Mock Valhalla returning distinct routes per costing profile + >4 maneuvers so we verify truncation.
    let valhalla_app = Router::new()
        .route("/status", get(|| async { Json(json!({"version": "3.5.0"})) }))
        .route(
            "/route",
            post(|Json(body): Json<Value>| async move {
                let locs = body["locations"].as_array().cloned().unwrap_or_default();
                let start = (
                    locs.first().and_then(|l| l["lat"].as_f64()).unwrap_or(19.076),
                    locs.first().and_then(|l| l["lon"].as_f64()).unwrap_or(72.877),
                );
                let end = (
                    locs.last().and_then(|l| l["lat"].as_f64()).unwrap_or(19.120),
                    locs.last().and_then(|l| l["lon"].as_f64()).unwrap_or(72.885),
                );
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
                let (mid, road, time_s, dist_km) = if fewer_turns {
                    (((start.0 + end.0) / 2.0, (start.1 + end.1) / 2.0 - 0.012), "Bandra Backroad", 900.0, 5.8)
                } else if main_roads {
                    (((start.0 + end.0) / 2.0, (start.1 + end.1) / 2.0 + 0.010), "Linking Road", 780.0, 5.6)
                } else {
                    (((start.0 + end.0) / 2.0, (start.1 + end.1) / 2.0), "Western Highway", 700.0, 5.4)
                };
                let shape = encode_polyline6(&[start, mid, end]).unwrap();
                let maneuvers: Vec<Value> = (0..8)
                    .map(|i| {
                        json!({
                            "instruction": format!("Step {} on {}", i + 1, road),
                            "street_names": [road],
                            "length": dist_km / 8.0,
                            "time": time_s / 8.0,
                            "type": if i == 7 { 4 } else { 1 },
                            "begin_shape_index": 0,
                            "end_shape_index": 2
                        })
                    })
                    .collect();
                Json(json!({
                    "trip": {
                        "summary": {"time": time_s, "length": dist_km},
                        "legs": [{"shape": shape, "maneuvers": maneuvers}]
                    }
                }))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let vaddr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, valhalla_app).await.unwrap();
    });

    let mut cfg = AppConfig::default();
    cfg.runtime.valhalla_url = format!("http://{vaddr}");
    cfg.agent_output.max_maneuvers_in_agent_brief = 3;
    cfg.agent_output.include_candidate_polylines = false;

    let store = MemoryStore::open(tmp.path().join("uds_plan.db")).unwrap();
    let (h9a, h10a) = lat_lon_to_h3_i64(19.0600, 72.8300).unwrap();
    let (h9b, h10b) = lat_lon_to_h3_i64(19.0000, 72.8300).unwrap();
    store
        .bulk_upsert_pois(vec![
            OsmPoi {
                osm_id: "node:loc_a".to_string(),
                name: "Bandra West".to_string(),
                category: "locality".to_string(),
                raw_tags_json: "{}".to_string(),
                lat: 19.0600,
                lon: 72.8300,
                h3_res9: h9a,
                h3_res10: h10a,
            },
            OsmPoi {
                osm_id: "node:loc_b".to_string(),
                name: "Lower Parel".to_string(),
                category: "locality".to_string(),
                raw_tags_json: "{}".to_string(),
                lat: 19.0000,
                lon: 72.8300,
                h3_res9: h9b,
                h3_res10: h10b,
            },
            OsmPoi {
                osm_id: "node:bt_a".to_string(),
                name: "Blue Tokai".to_string(),
                category: "cafe".to_string(),
                raw_tags_json: r#"{"opening_hours":"24/7"}"#.to_string(),
                lat: 19.0602,
                lon: 72.8302,
                h3_res9: h9a,
                h3_res10: h10a,
            },
            OsmPoi {
                osm_id: "node:bt_b".to_string(),
                name: "Blue Tokai".to_string(),
                category: "cafe".to_string(),
                raw_tags_json: r#"{"opening_hours":"24/7"}"#.to_string(),
                lat: 19.0002,
                lon: 72.8302,
                h3_res9: h9b,
                h3_res10: h10b,
            },
        ])
        .await
        .unwrap();

    let buf = Arc::new(EventBufferSink::new(32));
    let sink = Arc::new(CompositeSink::new(Arc::clone(&buf), None));
    let engine = Arc::new(LocationEngine::new(cfg, store, sink));

    let (uds_listener, _lock) =
        AgentLinkServer::<CompositeSink>::bind_socket(&location_sock, &pid_path).unwrap();
    let (stop_tx, mut stop_rx) = watch::channel(false);
    let server = Arc::new(AgentLinkServer::new(Arc::clone(&engine)));
    tokio::spawn(async move {
        let _ = server
            .serve(uds_listener, async move {
                let _ = stop_rx.wait_for(|&v| v).await;
            })
            .await;
    });

    let ctx = json!({"caller": "owner_typed", "authorization": "preapproved", "tainted": false});

    // 1. Stationary ambiguous destination -> disambiguation prompt -> resolve_disambiguation over UDS.
    let ambig = uds_roundtrip(
        &location_sock,
        &json!({
            "op": "agent.call",
            "v": 1,
            "request_id": "plan-disambig-1",
            "tool": "execute",
            "args": {
                "action": "route",
                "vehicle": "car",
                "origin": "19.0300,72.8300",
                "destination": "Blue Tokai"
            },
            "context": ctx
        }),
    )
    .await;
    assert_eq!(ambig["ok"], true);
    let token = ambig["result"]["disambiguation"]["disambiguation_token"]
        .as_str()
        .expect("disambiguation token returned")
        .to_string();
    let opt_id = ambig["result"]["disambiguation"]["options"][0]["option_id"]
        .as_str()
        .expect("option_id present")
        .to_string();

    let resolved = uds_roundtrip(
        &location_sock,
        &json!({
            "op": "agent.call",
            "v": 1,
            "request_id": "plan-disambig-2",
            "tool": "resolve_disambiguation",
            "args": {
                "disambiguation_token": token,
                "option_id": opt_id
            },
            "context": ctx
        }),
    )
    .await;
    assert_eq!(resolved["ok"], true);
    let plan_id = resolved["result"]["plan_id"]
        .as_str()
        .expect("plan_id returned")
        .to_string();
    let cands = resolved["result"]["candidates"].as_array().unwrap();
    assert!(cands.len() >= 2);
    // Compact agent output: maneuvers truncated to 3, candidate polylines omitted.
    assert!(resolved["result"]["maneuvers"].as_array().unwrap().len() <= 3);
    assert!(resolved["result"]["next_maneuvers"].as_array().unwrap().len() <= 3);
    assert!(cands.iter().all(|c| c.get("encoded_polyline6").is_none()));

    // 2. compare_candidates over UDS.
    let cmp = uds_roundtrip(
        &location_sock,
        &json!({
            "op": "agent.call",
            "v": 1,
            "request_id": "plan-cmp-1",
            "tool": "compare_candidates",
            "args": {
                "plan_id": plan_id,
                "candidate_a": cands[0]["candidate_id"],
                "candidate_b": cands[1]["candidate_id"]
            },
            "context": ctx
        }),
    )
    .await;
    assert_eq!(cmp["ok"], true);
    assert_eq!(cmp["result"]["plan_id"], plan_id);

    // 3. select_candidate over UDS with start_guidance = true.
    let sel = uds_roundtrip(
        &location_sock,
        &json!({
            "op": "agent.call",
            "v": 1,
            "request_id": "plan-sel-1",
            "tool": "select_candidate",
            "args": {
                "plan_id": plan_id,
                "candidate_id": cands[1]["candidate_id"],
                "start_guidance": true
            },
            "context": ctx
        }),
    )
    .await;
    assert_eq!(sel["ok"], true);
    assert!(sel["result"]["maneuvers"].as_array().unwrap().len() <= 3);

    let _ = stop_tx.send(true);
}
