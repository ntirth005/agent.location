//! Browser-facing `/api/*` layer of `locationd`.
//!
//! Everything the TypeScript frontend needs lives here, in Rust: workbench state, the Gemini chat
//! agent, live OSM hydration, telemetry pacing and the in-process `agent_link` bridge.
//! The same binary serves the compiled frontend bundle, so one container (one `$PORT`) is enough.

mod auth;
mod explore;
pub mod gemini;
pub mod osm;
mod places;
mod refused;
mod server;
mod session;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use axum::extract::{Path, Query};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Serialize;
use serde_json::{Map, Value, json};
use tower_http::services::{ServeDir, ServeFile};
use tracing::{info, warn};

use crate::executor::routing::FASTER_ORDER_NOTE;
use crate::executor::normalize::name_rank;
use crate::road_source::{DEFAULT_OVERPASS_ENDPOINTS, RoadSource};
use crate::agent_link::AgentLinkServer;
use crate::config::WorkbenchConfig;
use crate::executor::LocationEngine;
use crate::agent_sink::{build_agent_interaction_envelope, build_withdraw_interaction_envelope};
use crate::sinks::{CompositeSink, EventObserver};
use crate::types::{AmbientContext, SpatialAlert, haversine_m};

use gemini::{GeminiAgent, GeminiSettings, ToolExecutor};
use osm::{BuildingFootprint, MapPoi, OsmHydrator, OsmSyncResult};
use refused::RefusedRoads;
use session::{Session, Sessions};

const MAX_WIRE_LOG: usize = 80;
/// Plans whose alternatives can still be chosen.
const MAX_PLANS: usize = 16;
const MAX_MESSAGE_CHARS: usize = 1500;
const CONDITIONS_EVERY: std::time::Duration = std::time::Duration::from_secs(300);
const MAX_INTERACTIONS: usize = 60;
/// How long a search waits for the places around the pin to download.
const PLACES_WAIT: std::time::Duration = std::time::Duration::from_secs(20);

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[derive(Debug, Clone, Serialize)]
pub struct WireFrame {
    pub id: String,
    pub ts: i64,
    pub channel: &'static str,
    pub direction: &'static str,
    pub summary: String,
    pub payload: Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentInteractionRecord {
    pub interaction_id: String,
    pub alert_id: String,
    pub op: String,
    pub kind: String,
    pub event: String,
    pub subject_id: String,
    pub title: String,
    pub summary: String,
    pub spoken_brief: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<String>>,
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub withdraw_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolution_outcome: Option<String>,
    pub received_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    pub payload: Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct Pin {
    pub lat: f64,
    pub lon: f64,
    pub label: String,
}

struct Inner {
    agent_card: Option<Value>,
    agent_offer_received: bool,
    board_state: Value,
    interactions: Vec<AgentInteractionRecord>,
    wire_log: VecDeque<WireFrame>,
    active_route: Option<Value>,
    /// The request that produced `active_route`, so the agent can change it.
    route_args: Option<Value>,
    /// The request for a faster stop order offered with `active_route`.
    offer: Option<Value>,
    /// Requests behind recent plans (`plan_id`, request), so a chosen alternative keeps its request.
    plans: VecDeque<(String, Value)>,
    /// What happened to the route when the pin last moved.
    route_note: Option<String>,
    /// Weather and air at the pin, and when they were last asked for.
    conditions: Option<Value>,
    conditions_asked: Option<std::time::Instant>,
    pin: Pin,
    map_pois: Vec<MapPoi>,
    map_buildings: Vec<BuildingFootprint>,
    map_download: Option<explore::MapDownload>,
    last_osm_note: String,
    last_telemetry_ts_ms: i64,
    last_accepted_fix: Option<(f64, f64)>,
}

/// Mutable workbench state; also the in-process stand-in for the agent's `agent.sock` / `board.sock`.
pub struct WorkbenchState {
    inner: Mutex<Inner>,
}

impl WorkbenchState {
    fn new(pin: Pin) -> Self {
        Self {
            inner: Mutex::new(Inner {
                agent_card: None,
                agent_offer_received: false,
                board_state: json!({}),
                interactions: Vec::new(),
                wire_log: VecDeque::new(),
                active_route: None,
                route_args: None,
                offer: None,
                plans: VecDeque::new(),
                route_note: None,
                conditions: None,
                conditions_asked: None,
                pin,
                map_pois: Vec::new(),
                map_buildings: Vec::new(),
                map_download: None,
                last_osm_note: "All-India OpenStreetMap (live OSM v0.6 + SQLite H3)".to_string(),
                last_telemetry_ts_ms: now_ms(),
                last_accepted_fix: None,
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn push_wire(&self, channel: &'static str, direction: &'static str, summary: String, payload: Value) {
        let mut g = self.lock();
        g.wire_log.push_front(WireFrame {
            id: uuid::Uuid::new_v4().to_string(),
            ts: now_ms(),
            channel,
            direction,
            summary,
            payload,
        });
        g.wire_log.truncate(MAX_WIRE_LOG);
    }

    /// Mirrors what the agent's `agent.sock` would do with an `announce` / `ask` / `withdraw` envelope.
    fn handle_agent_message(&self, msg: &Value) {
        let s = |k: &str| msg.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        match s("op").as_str() {
            "agent_offer" => {
                self.lock().agent_offer_received = true;
                self.push_wire("agent.sock", "inbound", "agent_offer (location)".into(), msg.clone());
            }
            "withdraw_interaction" => {
                let id = s("interaction_id");
                let reason = if s("reason").is_empty() { "withdrawn".to_string() } else { s("reason") };
                self.push_wire(
                    "agent.sock",
                    "inbound",
                    format!("withdraw_interaction ({reason})"),
                    msg.clone(),
                );
                let mut g = self.lock();
                for item in g.interactions.iter_mut() {
                    if (item.interaction_id == id || item.alert_id == id) && item.status == "pending" {
                        item.status = "withdrawn";
                        item.withdraw_reason = Some(reason.clone());
                    }
                }
            }
            op @ ("announce" | "ask") => {
                let interaction_id = {
                    let id = s("interaction_id");
                    if id.is_empty() { uuid::Uuid::new_v4().to_string() } else { id }
                };
                let payload = msg.get("payload").cloned().filter(Value::is_object).unwrap_or_else(|| json!({}));
                let alert_id = payload
                    .get("alert_id")
                    .and_then(Value::as_str)
                    .map_or_else(|| interaction_id.clone(), ToString::to_string);
                let event = if s("event").is_empty() { "LOCATION_EVENT".to_string() } else { s("event") };
                self.push_wire("agent.sock", "inbound", format!("{op} · {event}"), msg.clone());

                let mut g = self.lock();
                if g.interactions.iter().any(|i| i.interaction_id == interaction_id) {
                    return;
                }
                let summary = s("summary");
                let rec = AgentInteractionRecord {
                    interaction_id,
                    alert_id,
                    op: op.to_string(),
                    kind: if s("kind").is_empty() { "notice".into() } else { s("kind") },
                    title: if s("title").is_empty() { event.clone() } else { s("title") },
                    event,
                    subject_id: s("subject_id"),
                    spoken_brief: payload
                        .get("spoken_brief")
                        .and_then(Value::as_str)
                        .map_or_else(|| summary.clone(), ToString::to_string),
                    summary,
                    options: payload.get("options").and_then(Value::as_array).map(|a| {
                        a.iter()
                            .map(|x| x.as_str().map_or_else(|| x.to_string(), ToString::to_string))
                            .collect()
                    }),
                    status: "pending",
                    withdraw_reason: None,
                    resolution_outcome: None,
                    received_at: now_ms(),
                    expires_at: payload.get("expires_at").and_then(Value::as_i64),
                    payload,
                };
                g.interactions.insert(0, rec);
                g.interactions.truncate(MAX_INTERACTIONS);
            }
            _ => {}
        }
    }

    fn handle_board_message(&self, msg: &Value) {
        if msg.get("op").and_then(Value::as_str) != Some("board.set_many") {
            return;
        }
        let Some(values) = msg.get("values").and_then(Value::as_object) else {
            return;
        };
        let mut state = values.clone();
        state.insert(
            "_namespace".into(),
            msg.get("namespace").cloned().unwrap_or_else(|| json!("location")),
        );
        state.insert("_received_at".into(), json!(now_ms()));
        let label = values
            .get("motion_state")
            .and_then(Value::as_str)
            .unwrap_or("update")
            .to_string();
        self.lock().board_state = Value::Object(state);
        self.push_wire("board.sock", "inbound", format!("board.set_many ({label})"), msg.clone());
    }
}

impl EventObserver for WorkbenchState {
    fn on_alert(&self, alert: &SpatialAlert) {
        let (_, envelope) = build_agent_interaction_envelope(alert);
        self.handle_agent_message(&envelope);
    }

    fn on_withdraw(&self, alert_id: &str, reason: &str) {
        self.handle_agent_message(&build_withdraw_interaction_envelope(alert_id, reason));
    }

    fn on_ambient(&self, ctx: &AmbientContext) {
        self.handle_board_message(&crate::board::build_board_set_many_payload(ctx));
    }
}

pub struct Workbench {
    engine: Arc<LocationEngine<CompositeSink>>,
    link: Arc<AgentLinkServer<CompositeSink>>,
    pub state: Arc<WorkbenchState>,
    osm: Arc<OsmHydrator>,
    agent: GeminiAgent,
    roads: Arc<RoadSource>,
    cfg: WorkbenchConfig,
    telemetry_lock: tokio::sync::Mutex<()>,
    refused: RefusedRoads,
    /// One recalculation at a time when the pin moves; the last one sees the latest pin.
    reroute_lock: tokio::sync::Mutex<()>,
    /// Shared by all sessions: one city download at a time.
    download_gate: Arc<tokio::sync::Semaphore>,
    /// Buildings and map note from the start-up sync, copied into new sessions.
    boot_map: Arc<Mutex<Option<(Vec<BuildingFootprint>, String)>>>,
}

impl Workbench {
    /// `state` must be the same `Arc` that was attached to the engine's `CompositeSink` as observer.
    pub fn new(
        engine: Arc<LocationEngine<CompositeSink>>,
        state: Arc<WorkbenchState>,
        cfg: WorkbenchConfig,
    ) -> Arc<Self> {
        let custom: Vec<String> = engine.config().runtime.overpass_urls.iter()
            .filter(|u| !u.trim().is_empty()).cloned().collect();
        let overpass = if custom.is_empty() {
            DEFAULT_OVERPASS_ENDPOINTS.iter().map(ToString::to_string).collect()
        } else {
            custom.clone()
        };
        let osm = Arc::new(OsmHydrator::new(
            engine.memory().clone(),
            &cfg.nominatim_url,
            &cfg.photon_url,
            &cfg.osm_api_url,
            overpass,
            cfg.nominatim_min_interval_ms,
            cfg.osm_hydration,
        ));
        let agent = GeminiAgent::new(GeminiSettings {
            api_key: std::env::var(&cfg.gemini_api_key_env).ok(),
            base_url: cfg.gemini_base_url.clone(),
            default_model: cfg.default_model.clone(),
            secondary_model: cfg.secondary_model.clone(),
            timeout: std::time::Duration::from_millis(cfg.gemini_timeout_ms),
        });
        let link = Arc::new(AgentLinkServer::new(Arc::clone(&engine)));
        let roads = Arc::new(
            RoadSource::new(
                engine.memory().clone(),
                custom,
            )
            .with_osm_api_url(&cfg.osm_api_url),
        );

        Arc::new(Self {
            engine,
            link,
            state,
            osm,
            agent,
            roads,
            cfg,
            telemetry_lock: tokio::sync::Mutex::new(()),
            refused: RefusedRoads::default(),
            reroute_lock: tokio::sync::Mutex::new(()),
            download_gate: Arc::new(tokio::sync::Semaphore::new(1)),
            boot_map: Arc::default(),
        })
    }

    /// A new session: its own engine, chat history and view, starting at the default pin.
    async fn fork(&self) -> anyhow::Result<Arc<Self>> {
        let state = Self::state_handle(&self.cfg);
        let sink = Arc::new(self.engine.sink().for_session(state.clone()));
        let engine = Arc::new(self.engine.fork(sink));
        let wb = Arc::new(Self {
            link: Arc::new(AgentLinkServer::new(Arc::clone(&engine))),
            engine,
            state,
            osm: Arc::clone(&self.osm),
            agent: self.agent.fresh(),
            roads: Arc::clone(&self.roads),
            cfg: self.cfg.clone(),
            telemetry_lock: tokio::sync::Mutex::new(()),
            refused: RefusedRoads::default(),
            reroute_lock: tokio::sync::Mutex::new(()),
            download_gate: Arc::clone(&self.download_gate),
            boot_map: Arc::clone(&self.boot_map),
        });
        if let Some((buildings, note)) = wb.boot_map.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            let mut g = wb.state.lock();
            g.map_buildings = buildings;
            g.last_osm_note = note;
        }
        wb.join().await?;
        wb.prepare_map().await;
        Ok(wb)
    }

    /// Agent handshake, nearby POIs and a first position fix at the pin.
    async fn join(&self) -> anyhow::Result<()> {
        let describe = json!({ "op": "agent.describe", "v": 1 });
        let reply = self.send_location(describe).await;
        if reply.get("ok").and_then(Value::as_bool) == Some(true)
            && let Some(card) = reply.get("card").cloned()
        {
            let mut g = self.state.lock();
            g.agent_card = Some(card);
            g.agent_offer_received = true;
        }
        let pin = self.pin();
        self.refresh_map_pois((pin.lat, pin.lon)).await;
        self.send_telemetry(pin.lat, pin.lon, 0.0, 0.0, Some(6.0), "two_wheeler").await?;
        Ok(())
    }

    pub fn state_handle(cfg: &WorkbenchConfig) -> Arc<WorkbenchState> {
        Arc::new(WorkbenchState::new(Pin {
            lat: cfg.default_pin_lat,
            lon: cfg.default_pin_lon,
            label: cfg.default_pin_label.clone(),
        }))
    }

    /// Alerts still on screen, for the chat agent.
    fn open_alerts(&self) -> Vec<Value> {
        let now = now_ms() / 1000;
        self.state
            .lock()
            .interactions
            .iter()
            .filter(|i| i.status == "pending" && i.expires_at.is_none_or(|t| t > now))
            .take(5)
            .map(|i| {
                json!({
                    "alert_id": i.alert_id,
                    "event": i.event,
                    "text": i.summary,
                    "needs_answer": i.op == "ask",
                })
            })
            .collect()
    }

    fn pin(&self) -> Pin {
        self.state.lock().pin.clone()
    }

    /// Handshake, seed data, initial fix. Called once before serving requests.
    pub async fn start(self: &Arc<Self>) -> anyhow::Result<()> {
        let seeded = self.osm.seed().await.unwrap_or(0);
        let pin = self.pin();
        self.osm.trust_built_in_places((pin.lat, pin.lon)).await;
        self.join().await?;

        // Non-blocking live OSM sync around the initial pin.
        let wb = Arc::clone(self);
        tokio::spawn(async move {
            let res = wb.osm.sync_live_osm_around_point(pin.lat, pin.lon).await;
            wb.apply_sync(&res);
            wb.prepare_map().await;
            *wb.boot_map.lock().unwrap_or_else(|e| e.into_inner()) =
                Some((res.buildings, res.note));
        });

        info!(seeded_pois = seeded, gemini = self.agent.configured(), "workbench ready");
        Ok(())
    }

    fn apply_sync(&self, res: &OsmSyncResult) {
        let mut g = self.state.lock();
        g.map_pois = res.pois.clone();
        g.map_buildings = res.buildings.clone();
        g.last_osm_note = res.note.clone();
    }

    // ----- agent_link bridge ----------------------------------------------------------------

    async fn send_location(&self, request: Value) -> Value {
        let label = if request.get("op").and_then(Value::as_str) == Some("agent.call") {
            format!(
                "agent.call · {}",
                request.get("tool").and_then(Value::as_str).unwrap_or("")
            )
        } else {
            request.get("op").and_then(Value::as_str).unwrap_or("req").to_string()
        };
        self.state.push_wire("location.sock", "outbound", label.clone(), request.clone());
        let bytes = serde_json::to_vec(&request).unwrap_or_default();
        let reply = self.link.handle_raw_line(&bytes).await;
        let verdict = if reply.get("ok").and_then(Value::as_bool) == Some(true) {
            "ok".to_string()
        } else {
            reply.get("error_code").and_then(Value::as_str).unwrap_or("error").to_string()
        };
        self.state.push_wire("location.sock", "inbound", format!("{label} -> {verdict}"), reply.clone());
        reply
    }

    fn build_context(ctx: Option<&Value>) -> Value {
        let g = |k: &str, d: &str| {
            ctx.and_then(|c| c.get(k))
                .and_then(Value::as_str)
                .map_or_else(|| d.to_string(), ToString::to_string)
        };
        json!({
            "episode_id": g("episode_id", "workbench"),
            "turn_id": ctx.and_then(|c| c.get("turn_id")).and_then(Value::as_str)
                .map_or_else(|| format!("turn_{}", now_ms()), ToString::to_string),
            "origin_ref": g("origin_ref", "ui/workbench"),
            "caller": g("caller", "owner_typed"),
            "voice_band": g("voice_band", ""),
            "authorization": g("authorization", "preapproved"),
            "tainted": ctx.and_then(|c| c.get("tainted")).and_then(Value::as_bool).unwrap_or(false),
        })
    }

    /// Calls one `agent_link` tool (`execute|memory|watch|snapshot|resolve_alert`) in-process.
    pub async fn call_tool(&self, tool: &str, args: Value, ctx: Option<&Value>) -> Value {
        self.run_tool(tool, args, ctx, true).await
    }

    /// `new_names`: look up names in the request online first; not needed when repeating a request.
    async fn run_tool(
        &self,
        tool: &str,
        mut args: Value,
        ctx: Option<&Value>,
        new_names: bool,
    ) -> Value {
        if tool == "explore_area" {
            return self.explore_area(&args).await;
        }
        if tool == "live_traffic" {
            return Box::pin(self.live_traffic(&args)).await;
        }
        let pin = self.pin();
        let pin_pt = (pin.lat, pin.lon);

        // A preview is worked out in full but changes neither the map, guidance nor refusals.
        let preview = tool == "execute"
            && args
                .as_object_mut()
                .and_then(|a| a.remove("preview"))
                .and_then(|v| v.as_bool())
                == Some(true);

        if tool == "execute" {
            if args.get("accept_offer").and_then(Value::as_bool) == Some(true) {
                let Some(offered) = self.state.lock().offer.clone() else {
                    return json!({
                        "ok": false,
                        "error_code": "no_offer",
                        "error": "No faster order is on offer; send the full route request instead.",
                    });
                };
                args = offered;
            }
            if preview {
                args["start_guidance"] = json!(false);
                self.refused.copy().apply(&mut args, pin_pt);
            } else {
                self.refused.apply(&mut args, pin_pt);
            }
            if new_names {
                self.hydrate_for_execute(&args, pin_pt).await;
            } else {
                self.prewarm_corridor(&args, pin_pt).await;
            }
        }

        let request = json!({
            "op": "agent.call",
            "v": 1,
            "request_id": format!("req_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]),
            "tool": tool,
            "args": args,
            "context": Self::build_context(ctx),
        });
        let mut reply = self.send_location(request).await;
        if tool == "lookup" {
            reply = self.widen_lookup(&args, pin_pt, reply).await;
        }
        // A route that fails while the city is still downloading should say why.
        if tool == "execute"
            && reply.get("ok").and_then(Value::as_bool) != Some(true)
            && let Some(download) = self.active_download()
        {
            reply["map_download"] = download;
        }
        let ok = reply.get("ok").and_then(Value::as_bool) == Some(true);

        // Searches and ETA checks leave the route on the map alone.
        if ok && tool == "execute"
            && let Some(result) = reply.get("result")
            && is_map_route(result)
        {
            let mut g = self.state.lock();
            if let Some(id) = result.get("plan_id").and_then(Value::as_str) {
                g.plans.push_front((id.to_string(), args.clone()));
                g.plans.truncate(MAX_PLANS);
            }
            if !preview {
                g.active_route = Some(result.clone());
                g.offer = offers_faster_order(result).then(|| without_stop_order(&args));
                g.route_args = Some(args.clone());
                g.route_note = None;
            }
        }
        if ok && tool == "select_candidate"
            && let Some(result) = reply.get("result")
            && is_map_route(result)
        {
            let mut g = self.state.lock();
            let request = g
                .plans
                .iter()
                .find(|(id, _)| args.get("plan_id").and_then(Value::as_str) == Some(id))
                .map(|(_, request)| with_route_style(request, result, &args));
            g.active_route = Some(result.clone());
            g.offer = None;
            g.route_args = request;
            g.route_note = None;
        }
        if ok && tool == "resolve_alert" {
            let alert_id = args.get("alert_id").and_then(Value::as_str).unwrap_or("");
            let outcome = args.get("outcome").and_then(Value::as_str).unwrap_or("");
            let mut g = self.state.lock();
            for item in g.interactions.iter_mut() {
                if item.alert_id == alert_id || item.interaction_id == alert_id {
                    item.status = "resolved";
                    item.resolution_outcome = Some(outcome.to_string());
                }
            }
            if let Some(route) = reply.pointer("/result/updated_route").filter(|r| r.is_object()) {
                g.active_route = Some(route.clone());
            }
        }
        reply
    }

    /// A name missing from the places around the pin is looked up online once, then searched again.
    async fn widen_lookup(&self, args: &Value, pin: (f64, f64), reply: Value) -> Value {
        let query = args.get("query").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if reply.pointer("/result/exact_name") != Some(&json!(false)) || !self.osm.enabled() {
            return reply;
        }
        self.load_places(pin, PLACES_WAIT).await;
        if !self.has_exact_name(query, pin).await {
            self.osm.ensure_place(query, Some(pin)).await;
        }
        let request = json!({
            "op": "agent.call",
            "v": 1,
            "request_id": format!("req_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]),
            "tool": "lookup",
            "args": args,
            "context": Self::build_context(None),
        });
        self.send_location(request).await
    }

    /// Switches live traffic for this session. Turning it on works the route on the map out again,
    /// so closures and standstills count.
    async fn live_traffic(&self, args: &Value) -> Value {
        let Some(on) = args.get("on").and_then(Value::as_bool) else {
            return json!({ "ok": false, "error_code": "invalid_args", "error": "`on` must be true or false." });
        };
        let (configured, was_on) = self.engine.live_traffic();
        if !configured {
            return json!({ "ok": false, "error_code": "not_set_up", "error": "Live traffic is not set up on this server." });
        }
        self.engine.set_live_traffic(on);
        let pin = self.pin();
        let now = self.engine.conditions(pin.lat, pin.lon, on).await;
        let traffic = now["traffic"].clone();
        {
            let mut g = self.state.lock();
            g.conditions = Some(now);
            g.conditions_asked = Some(std::time::Instant::now());
        }
        let route = if on && !was_on { self.reroute_for_traffic().await } else { Value::Null };
        json!({ "ok": true, "result": { "on": on, "traffic_at_pin": traffic, "route_on_map": route } })
    }

    async fn reroute_for_traffic(&self) -> Value {
        let _one = self.reroute_lock.lock().await;
        let args = {
            let g = self.state.lock();
            g.active_route.as_ref().and(g.route_args.clone())
        };
        let Some(args) = args else { return Value::Null };
        let reply = self.run_tool("execute", args, None, false).await;
        if reply.get("ok").and_then(Value::as_bool) != Some(true) {
            self.state.lock().route_note =
                Some("The route could not be checked against live traffic.".to_string());
            return json!({ "updated": false, "error": reply.get("error") });
        }
        self.state.lock().route_note = Some("Route checked against live traffic.".to_string());
        json!({ "updated": true, "summary": reply.pointer("/result/summary") })
    }

    /// Works the route on the map out again from the new pin.
    async fn reroute_from_pin(&self) {
        let _one = self.reroute_lock.lock().await;
        let args = {
            let g = self.state.lock();
            g.active_route.as_ref().and(g.route_args.clone())
        };
        let Some(args) = args.filter(starts_at_pin) else { return };
        let reply = self.run_tool("execute", args, None, false).await;
        let note = if reply.get("ok").and_then(Value::as_bool) == Some(true) {
            "Route updated to start from the new pin.".to_string()
        } else {
            let why = reply.get("error").and_then(Value::as_str).unwrap_or("no route found");
            format!("The route still starts from the old pin: {why}.")
        };
        self.state.lock().route_note = Some(note);
    }

    /// Refreshes weather, air and (when on) traffic at the pin in the background, so no page load waits for it.
    fn refresh_conditions(self: &Arc<Self>) {
        let pin = {
            let mut g = self.state.lock();
            if g.conditions_asked.is_some_and(|t| t.elapsed() < CONDITIONS_EVERY) {
                return;
            }
            g.conditions_asked = Some(std::time::Instant::now());
            (g.pin.lat, g.pin.lon)
        };
        let wb = Arc::clone(self);
        tokio::spawn(async move {
            let on = wb.engine.live_traffic().1;
            let now = wb.engine.conditions(pin.0, pin.1, on).await;
            let mut g = wb.state.lock();
            // Not if the pin moved or traffic was switched meanwhile.
            if (g.pin.lat, g.pin.lon) == pin && wb.engine.live_traffic().1 == on {
                g.conditions = Some(now);
            }
        });
    }

    /// Resolves every named place/road/POI query of an `execute` intent into SQLite first.
    async fn hydrate_for_execute(&self, args: &Value, pin: (f64, f64)) {
        if !self.osm.enabled() {
            return;
        }
        let skip = |s: &str| {
            matches!(
                s.trim().to_lowercase().as_str(),
                "round trip" | "round_trip" | "roundtrip" | "loop" | "back here" | "here"
                    | "origin" | "start" | "same" | "current location" | "my location" | "return"
            )
        };
        let text = |k: &str| {
            args.get(k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        };

        let searches = matches!(text("action"), Some("search_nearby" | "search_corridor"));
        if searches || text("destination").is_some_and(|d| !skip(d)) || args.get("stops").is_some() {
            self.load_places(pin, PLACES_WAIT).await;
        }
        if let Some(d) = text("destination")
            && !skip(d)
        {
            self.osm.ensure_place(d, Some(pin)).await;
        }
        if let Some(o) = text("origin") {
            self.osm.ensure_place(o, Some(pin)).await;
        }
        self.osm.hydrate_spatial_intent(args, pin).await;
        self.prewarm_corridor(args, pin).await;

        let action = text("action").unwrap_or("");
        if action == "search_nearby" || action == "search_corridor" {
            let (q, c) = (text("query"), text("category"));
            let known = match q {
                Some(q) => self.has_exact_name(q, pin).await,
                None => false,
            };
            if !known && (q.is_some() || c.is_some()) && self.osm.hydrate_query_pois(pin.0, pin.1, q, c).await > 0 {
                self.refresh_map_pois(pin).await;
            }
        }
        if let Some(stops) = args.get("stops").and_then(Value::as_array) {
            let mut added = 0;
            for stop in stops.iter().take(5) {
                let sq = stop.get("query").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
                let sc = stop.get("category").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
                if sq.is_none() && sc.is_none() {
                    continue;
                }
                added += self.osm.hydrate_query_pois(pin.0, pin.1, sq, sc).await;
                if let Some(q) = sq
                    && self.osm.ensure_place(q, Some(pin)).await
                {
                    added += 1;
                }
            }
            if added > 0 {
                self.refresh_map_pois(pin).await;
            }
        }
    }

    /// Fetches road tiles for the pin→destination corridor *before* the engine's latency budget
    /// starts, so the embedded router finds the graph already stored.
    async fn prewarm_corridor(&self, args: &Value, pin: (f64, f64)) {
        let Some(source) = self.engine.valhalla().road_source() else { return };
        let mut points = vec![pin];
        for key in ["origin", "destination"] {
            let Some(q) = args.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
            else {
                continue;
            };
            if let Some((a, b)) = q.split_once(',')
                && let (Ok(lat), Ok(lon)) = (a.trim().parse::<f64>(), b.trim().parse::<f64>())
            {
                points.push((lat, lon));
            } else if let Ok(Some(pt)) = self.osm.memory().lookup_poi_coords(q).await {
                points.push(pt);
            }
        }
        if points.len() < 2 {
            return;
        }
        let fut = source.ensure_coverage(&points, 0.03);
        match tokio::time::timeout(std::time::Duration::from_secs(60), fut).await {
            Ok(Ok(_)) => {}
            Ok(Err(err)) => warn!(error = %err, "corridor road pre-warm failed"),
            Err(_) => warn!("corridor road pre-warm timed out"),
        }
    }

    async fn refresh_map_pois(&self, pin: (f64, f64)) {
        let pois = self.osm.list_pois(160, Some(pin)).await;
        self.state.lock().map_pois = pois;
    }

    // ----- Telemetry & pin --------------------------------------------------------------------

    pub async fn send_telemetry(
        &self,
        lat: f64,
        lon: f64,
        speed_mps: f64,
        heading_deg: f64,
        accuracy_m: Option<f64>,
        vehicle_hint: &str,
    ) -> anyhow::Result<Value> {
        // Pace fixes so the radar never sees physically impossible jumps (same rule as before).
        let _g = self.telemetry_lock.lock().await;
        let ts = {
            let mut g = self.state.lock();
            let mut min_gap_ms: i64 = 1000;
            if let Some((plat, plon)) = g.last_accepted_fix {
                let dist = haversine_m(plat, plon, lat, lon);
                let ref_speed = if speed_mps > 1.0 { speed_mps.min(35.0) } else { 20.0 };
                min_gap_ms = ((dist / ref_speed) * 1000.0).ceil().max(1000.0) as i64;
            }
            let ts = now_ms().max(g.last_telemetry_ts_ms + min_gap_ms);
            g.last_telemetry_ts_ms = ts;
            ts
        };

        let fix = json!({
            "device_id": "workbench-phone",
            "ts_unix_ms": ts,
            "lat": lat,
            "lon": lon,
            "accuracy_m": accuracy_m.unwrap_or(6.0),
            "speed_mps": speed_mps,
            "heading_deg": heading_deg,
            "vehicle_hint": vehicle_hint,
        });
        self.state.push_wire(
            "telemetry_http",
            "outbound",
            format!("POST /v1/telemetry ({:.0} km/h)", speed_mps * 3.6),
            fix.clone(),
        );
        let parsed: crate::types::TelemetryFix = serde_json::from_value(fix)?;
        let accepted = self.engine.ingest_telemetry(parsed).await.map_err(|e| anyhow::anyhow!("{e}"))?;
        if accepted {
            self.state.lock().last_accepted_fix = Some((lat, lon));
        }
        Ok(json!({
            "ok": true,
            "accepted": usize::from(accepted),
            "discarded": usize::from(!accepted),
        }))
    }

    pub async fn drop_pin(
        &self,
        lat: f64,
        lon: f64,
        label: Option<String>,
        sync_osm: bool,
    ) -> anyhow::Result<Option<OsmSyncResult>> {
        let pin = Pin {
            lat,
            lon,
            label: label
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .unwrap_or_else(|| format!("{lat:.5}, {lon:.5}")),
        };
        {
            let mut g = self.state.lock();
            g.pin = pin;
            g.map_download = None;
            g.conditions = None;
            g.conditions_asked = None;
        }

        self.send_telemetry(lat, lon, 0.0, 0.0, Some(5.0), "two_wheeler").await?;
        if !sync_osm {
            return Ok(None);
        }
        Ok(Some(self.sync_map(lat, lon).await))
    }

    async fn sync_map(&self, lat: f64, lon: f64) -> OsmSyncResult {
        let sync = self.osm.sync_live_osm_around_point(lat, lon).await;
        self.apply_sync(&sync);
        sync
    }

    /// Downloads all named places around a point, waiting at most `wait` for them.
    async fn load_places(&self, at: (f64, f64), wait: std::time::Duration) {
        if !server::storage_is_low(&self.engine.config().runtime.db_path) {
            self.osm.load_places_around(at, wait).await;
        }
    }

    /// Whether a place with exactly this name is stored within reach of the pin.
    async fn has_exact_name(&self, name: &str, pin: (f64, f64)) -> bool {
        let hits = self.engine.memory().search_pois_fts(name, None, Some(pin), 5).await;
        hits.unwrap_or_default().iter().any(|p| {
            name_rank(&p.name, name) == 0 && haversine_m(pin.0, pin.1, p.lat, p.lon) < 25_000.0
        })
    }

    async fn snapshot(&self) -> Value {
        self.call_tool("snapshot", json!({}), None)
            .await
            .get("result")
            .cloned()
            .unwrap_or_else(|| json!({}))
    }
}

impl ToolExecutor for Workbench {
    fn call_tool<'a>(
        &'a self,
        tool: &'a str,
        args: Value,
        ctx: Option<&'a Value>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Value> + Send + 'a>> {
        Box::pin(async move { Workbench::call_tool(self, tool, args, ctx).await })
    }
}

/// Requests with an explicit origin are not tied to the pin.
fn starts_at_pin(args: &Value) -> bool {
    args.get("origin").and_then(Value::as_str).map(str::trim).is_none_or(|o| {
        matches!(
            o.to_lowercase().as_str(),
            "" | "live_gps" | "here" | "current location" | "my location"
        )
    })
}

/// The request for a chosen alternative: the plan's request plus that alternative's road style.
fn with_route_style(request: &Value, result: &Value, choice: &Value) -> Value {
    let mut request = request.clone();
    let id = choice.get("candidate_id").and_then(Value::as_str).unwrap_or("");
    let style = result
        .get("candidates")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|c| c.get("candidate_id").and_then(Value::as_str).is_some_and(|c| c.eq_ignore_ascii_case(id)))
        .and_then(|c| c.get("profile_label"))
        .and_then(Value::as_str);
    if let Some(style @ ("main_roads" | "fewer_turns")) = style {
        request["route_prefs"] = json!([style]);
    }
    request["start_guidance"] = choice.get("start_guidance").cloned().unwrap_or(json!(true)); // the engine's default
    request
}

/// Only a `route` result with a shape replaces what the map shows.
fn is_map_route(result: &Value) -> bool {
    result.get("action").and_then(Value::as_str) == Some("route")
        && result
            .get("encoded_polyline6")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
}

fn offers_faster_order(result: &Value) -> bool {
    result
        .get("summary")
        .and_then(Value::as_str)
        .is_some_and(|s| s.contains(FASTER_ORDER_NOTE))
}

fn without_stop_order(args: &Value) -> Value {
    let mut args = args.clone();
    if let Some(stops) = args.get_mut("stops").and_then(Value::as_array_mut) {
        for stop in stops.iter_mut().filter_map(Value::as_object_mut) {
            stop.remove("before_via");
            stop.remove("after_via");
        }
    }
    args
}

// ----- HTTP layer ---------------------------------------------------------------------------

fn fail(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "ok": false, "error": msg.into() }))).into_response()
}

async fn api_state(Session(wb): Session) -> Response {
    wb.refresh_conditions();
    let (traffic_configured, traffic_on) = wb.engine.live_traffic();
    let review_ctx = json!({ "authorization": "review" });
    let ((snapshot, mem), watch) = tokio::join!(
        async {
            tokio::join!(
                wb.snapshot(),
                wb.call_tool("memory", json!({ "op": "list" }), Some(&review_ctx))
            )
        },
        wb.call_tool("watch", json!({ "op": "list" }), None)
    );
    let arr = |v: &Value, ptr: &str| v.pointer(ptr).cloned().filter(Value::is_array).unwrap_or_else(|| json!([]));
    let g = wb.state.lock();
    let bind_port = wb
        .engine
        .config()
        .server
        .bind_addr
        .rsplit(':')
        .next()
        .and_then(|p| p.parse::<u16>().ok())
        .unwrap_or(0);
    Json(json!({
        "ok": true,
        "runtime": {
            "locationSock": "in-process://location.sock (agent_link)",
            "agentSock": "in-process://agent.sock",
            "boardSock": "in-process://board.sock",
            "httpPort": bind_port,
            "agentOfferReceived": g.agent_offer_received,
            "geminiConfigured": wb.agent.configured(),
        },
        "agentCard": g.agent_card,
        "snapshot": snapshot,
        "boardState": g.board_state,
        "interactions": g.interactions,
        "activeRoute": g.active_route,
        "routeNote": g.route_note,
        "conditions": g.conditions,
        "liveTraffic": { "configured": traffic_configured, "on": traffic_on },
        "refusedRoads": wb.refused.list(),
        "memory": arr(&mem, "/result/entries"),
        "geofences": arr(&mem, "/result/geofences"),
        "watches": arr(&watch, "/result/watches"),
        "currentPin": g.pin,
        "mapPois": g.map_pois,
        "mapBuildings": g.map_buildings,
        "mapDownload": g.map_download.as_ref().map(explore::MapDownload::report),
        "lastOsmNote": g.last_osm_note,
        "simulatedRain": false,
        "wireLog": g.wire_log.iter().take(40).collect::<Vec<_>>(),
    }))
    .into_response()
}

async fn api_chat(Session(wb): Session, Json(body): Json<Value>) -> Response {
    let message = body.get("message").and_then(Value::as_str).map(str::trim).unwrap_or("");
    if message.is_empty() {
        return fail(StatusCode::BAD_REQUEST, "Message is required.");
    }
    if message.chars().count() > MAX_MESSAGE_CHARS {
        return fail(StatusCode::BAD_REQUEST, "Please keep a message under 1500 characters.");
    }
    let ctx = body.get("context").filter(|c| c.is_object());
    let model = body.get("model").and_then(Value::as_str);
    let pin = wb.pin();
    let mut snapshot = wb.snapshot().await;
    {
        let g = wb.state.lock();
        if let (Some(route), Some(args)) = (&g.active_route, &g.route_args) {
            snapshot["map_route"] = json!({
                "summary": route.get("summary"),
                "request": args,
                "faster_order_on_offer": g.offer.is_some(),
            });
        }
    }
    let known = wb.state.lock().conditions.clone();
    snapshot["conditions"] = match known {
        Some(c) => c,
        None => wb.engine.conditions(pin.lat, pin.lon, wb.engine.live_traffic().1).await,
    };
    snapshot["server"] = server::status(&wb.engine.config().runtime.db_path);
    snapshot["live_traffic"] = json!(match wb.engine.live_traffic() {
        (false, _) => "not set up",
        (_, true) => "on",
        _ => "off",
    });
    let alerts = wb.open_alerts();
    if !alerts.is_empty() {
        snapshot["alerts"] = json!(alerts);
    }
    if let Some(download) = wb.active_download() {
        snapshot["map_download"] = download;
    }
    let refused = wb.refused.list();
    if !refused.is_empty() {
        snapshot["refused_roads"] = json!(refused);
    }
    match wb
        .agent
        .run_turn(message, wb.as_ref(), (pin.lat, pin.lon, pin.label), &snapshot, ctx, model)
        .await
    {
        Ok(turn) => {
            let mut v = serde_json::to_value(&turn).unwrap_or_else(|_| json!({}));
            v["ok"] = json!(true);
            Json(v).into_response()
        }
        Err(err) => fail(StatusCode::INTERNAL_SERVER_ERROR, err),
    }
}

async fn api_drop_pin(Session(wb): Session, Json(body): Json<Value>) -> Response {
    let lat = body.get("lat").and_then(Value::as_f64);
    let lon = body.get("lon").and_then(Value::as_f64);
    let (Some(lat), Some(lon)) = (lat, lon) else {
        return fail(StatusCode::BAD_REQUEST, "Valid latitude (-90..90) and longitude (-180..180) are required.");
    };
    if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
        return fail(StatusCode::BAD_REQUEST, "Valid latitude (-90..90) and longitude (-180..180) are required.");
    }
    let label = body.get("label").and_then(Value::as_str).map(ToString::to_string);
    let sync_osm = body.get("syncOsm").and_then(Value::as_bool) != Some(false);
    let old = wb.pin();
    match wb.drop_pin(lat, lon, label, false).await {
        Ok(_) => {
            // The route first: the map sync below can take seconds.
            if haversine_m(old.lat, old.lon, lat, lon) > 5.0 {
                wb.reroute_from_pin().await;
            }
            let sync = if sync_osm { Some(wb.sync_map(lat, lon).await) } else { None };
            if sync_osm {
                wb.prepare_map().await;
            }
            let snapshot = wb.snapshot().await;
            Json(json!({ "ok": true, "currentPin": wb.pin(), "sync": sync, "snapshot": snapshot })).into_response()
        }
        Err(err) => fail(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

#[derive(serde::Deserialize)]
struct View {
    south: f64,
    west: f64,
    north: f64,
    east: f64,
}

/// The stored places in the part of the map on screen.
async fn api_map_places(Session(wb): Session, Query(v): Query<View>) -> Response {
    let places = wb.osm.places_in_view([v.south, v.west, v.north, v.east]).await;
    Json(json!({ "ok": true, "places": places })).into_response()
}

/// Downloads again what is missing around the pin.
async fn api_map_retry(Session(wb): Session) -> Response {
    let pin = wb.pin();
    wb.osm.ask_again((pin.lat, pin.lon));
    Json(json!({ "ok": true, "mapDownload": wb.prepare_map().await })).into_response()
}

#[derive(serde::Deserialize)]
struct PlaceQuery {
    #[serde(default)]
    q: String,
}

/// The search box: cities, addresses and shops anywhere, by name.
async fn api_search_places(Session(wb): Session, Query(ask): Query<PlaceQuery>) -> Response {
    let q = ask.q.trim();
    if q.is_empty() || q.chars().count() > 200 {
        return fail(StatusCode::BAD_REQUEST, "Type a name of up to 200 characters.");
    }
    let pin = wb.pin();
    match wb.osm.search_places(q, (pin.lat, pin.lon)).await {
        Some(places) => Json(json!({ "ok": true, "places": places })).into_response(),
        None => fail(
            StatusCode::SERVICE_UNAVAILABLE,
            "The map search servers are not answering. Try again in a minute.",
        ),
    }
}

async fn api_telemetry(Session(wb): Session, Json(body): Json<Value>) -> Response {
    let f = |k: &str, d: f64| body.get(k).and_then(Value::as_f64).filter(|v| v.is_finite()).unwrap_or(d);
    let (Some(lat), Some(lon)) = (
        body.get("lat").and_then(Value::as_f64).filter(|v| v.is_finite()),
        body.get("lon").and_then(Value::as_f64).filter(|v| v.is_finite()),
    ) else {
        return fail(StatusCode::BAD_REQUEST, "Valid lat/lon required for telemetry.");
    };
    let vehicle = body.get("vehicle_hint").and_then(Value::as_str).unwrap_or("two_wheeler");
    match wb.send_telemetry(lat, lon, f("speed_mps", 0.0), f("heading_deg", 0.0), None, vehicle).await {
        Ok(ingest) => {
            // Give the radar actor a brief tick to evaluate turns/corridors/board updates.
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
            let snapshot = wb.snapshot().await;
            let g = wb.state.lock();
            Json(json!({
                "ok": true,
                "ingest": ingest,
                "snapshot": snapshot,
                "interactions": g.interactions,
                "boardState": g.board_state,
            }))
            .into_response()
        }
        Err(err) => fail(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

async fn api_tool(Session(wb): Session, Json(body): Json<Value>) -> Response {
    let tool = body.get("tool").and_then(Value::as_str).unwrap_or("");
    if ![
        "execute", "memory", "watch", "snapshot", "resolve_alert", "lookup", "compare_candidates",
        "select_candidate", "live_traffic",
    ]
    .contains(&tool) {
        return fail(StatusCode::BAD_REQUEST, "Invalid tool name.");
    }
    let args = body.get("args").filter(|a| a.is_object()).cloned().unwrap_or_else(|| json!({}));
    let ctx = body.get("context").filter(|c| c.is_object());
    Json(wb.call_tool(tool, args, ctx).await).into_response()
}

async fn api_resolve_alert(Session(wb): Session, Path(alert_id): Path<String>, Json(body): Json<Value>) -> Response {
    let outcome = body.get("outcome").and_then(Value::as_str).unwrap_or("");
    if !["approved", "rejected", "ignored", "expired"].contains(&outcome) {
        return fail(StatusCode::BAD_REQUEST, "Invalid outcome.");
    }
    let mut args = Map::new();
    args.insert("alert_id".into(), json!(alert_id));
    args.insert("outcome".into(), json!(outcome));
    if let Some(t) = body.get("user_text").and_then(Value::as_str) {
        args.insert("user_text".into(), json!(t));
    }
    Json(wb.call_tool("resolve_alert", Value::Object(args), None).await).into_response()
}

async fn api_reset(Session(wb): Session) -> Response {
    wb.agent.reset().await;
    wb.refused.clear();
    wb.engine.clear_trip();
    wb.engine.set_live_traffic(false);
    {
        let mut g = wb.state.lock();
        g.active_route = None;
        g.route_args = None;
        g.offer = None;
        g.plans.clear();
        g.route_note = None;
        g.conditions = None;
        g.conditions_asked = None;
        g.interactions.clear();
        g.wire_log.clear();
    }
    Json(json!({ "ok": true })).into_response()
}

/// `/api/*` routes plus the static frontend (SPA fallback to `index.html`).
pub fn build_workbench_router(wb: Arc<Workbench>) -> Router {
    let static_dir = wb.cfg.static_dir.trim().to_string();
    let guard = Arc::new(auth::ApiGuard {
        public: wb.cfg.public,
        visitors: auth::VisitorLimiter::new(wb.cfg.chat_per_visitor, wb.cfg.chat_visitors_total),
        ip_header: wb.cfg.client_ip_header.clone(),
        token: wb.engine.config().server.bearer_token.clone(),
        chat: auth::RateLimiter::new(wb.cfg.chat_rate_per_min),
    });
    let sessions = Arc::new(Sessions::new(wb));
    let mut router = Router::new()
        .route("/api/state", get(api_state))
        .route("/api/chat", post(api_chat))
        .route("/api/map/places", get(api_map_places))
        .route("/api/map/retry", post(api_map_retry))
        .route("/api/places/search", get(api_search_places))
        .route("/api/location/drop-pin", post(api_drop_pin))
        .route("/api/telemetry", post(api_telemetry))
        .route("/api/tool", post(api_tool))
        .route("/api/alerts/{alert_id}/resolve", post(api_resolve_alert))
        .route("/api/reset", post(api_reset))
        .layer(tower_http::limit::RequestBodyLimitLayer::new(1024 * 1024))
        // `route_layer` guards the API routes only; the static frontend stays public.
        .route_layer(axum::middleware::from_fn_with_state(guard, auth::require_token))
        .with_state(sessions);

    if !static_dir.is_empty() {
        let index = std::path::Path::new(&static_dir).join("index.html");
        if index.exists() {
            router = router.fallback_service(ServeDir::new(&static_dir).fallback(ServeFile::new(index)));
        } else {
            warn!(dir = %static_dir, "workbench static_dir has no index.html; serving API only");
        }
    }
    router
}

#[cfg(test)]
mod map_route_tests {
    use super::*;

    #[test]
    fn searches_keep_the_route_and_offers_drop_the_stop_order() {
        assert!(is_map_route(&json!({ "action": "route", "encoded_polyline6": "ab" })));
        assert!(!is_map_route(&json!({ "action": "search_nearby", "encoded_polyline6": "" })));
        assert!(!is_map_route(&json!({ "action": "eta", "encoded_polyline6": "ab" })));
        assert!(starts_at_pin(&json!({})) && !starts_at_pin(&json!({ "origin": "Hinoo" })));
        let result = json!({ "candidates": [{ "candidate_id": "r2", "profile_label": "main_roads" }] });
        let request = with_route_style(
            &json!({ "destination": "x" }),
            &result,
            &json!({ "candidate_id": "R2", "start_guidance": true }),
        );
        assert_eq!(request["route_prefs"], json!(["main_roads"]));
        assert_eq!(request["start_guidance"], json!(true));
        let args = json!({ "stops": [{ "query": "flowers", "before_via": "x", "after_via": "y" }] });
        assert_eq!(without_stop_order(&args), json!({ "stops": [{ "query": "flowers" }] }));
    }
}
