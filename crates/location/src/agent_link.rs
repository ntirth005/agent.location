use std::collections::{HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::io::AsRawFd;

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::watch;
use tracing::{debug, info, warn};

use crate::executor::lookup::LookupRequest;
use crate::board::verify_peer_uid;
use crate::executor::LocationEngine;
use crate::ports::{EngineError, EventSink};
use crate::types::{
    AlertResolution, MemoryMutation, MemoryOp, PlanCompareRequest, PlanSelectRequest,
    ResolveDisambiguationRequest, SpatialIntent, SpatialResult, WatchCommand,
};

pub const WIRE_VERSION: u64 = 1;
pub const SUPPORTED_VERSIONS: [u64; 2] = [1, 2];
pub const MAX_LINE_BYTES: usize = 1_048_576;
pub const MAX_ARGS_BYTES: usize = 262_144;
pub const MAX_REQUEST_ID: usize = 128;
pub const MAX_CARD_BYTES: usize = 65_536;
pub const MAX_DESCRIPTION: usize = 400;
pub const MAX_SCHEMA_BYTES: usize = 4096;
pub const MAX_SCHEMA_DEPTH: usize = 6;
pub const MAX_SCHEMA_PROPERTIES: usize = 24;
pub const IDEMPOTENCY_CACHE_CAPACITY: usize = 512;

/// Resolves the runtime directory:
/// 1. Explicit override (if non-empty)
/// 2. `$LOCATION_RUNTIME_DIR`
/// 3. `$XDG_RUNTIME_DIR/agent.location`
/// 4. `/tmp/agent.location-<uid>`
pub fn resolve_runtime_dir(explicit_override: Option<&str>) -> PathBuf {
    if let Some(dir) = explicit_override
        && !dir.trim().is_empty()
    {
        return PathBuf::from(dir.trim());
    }
    if let Ok(dir) = std::env::var("LOCATION_RUNTIME_DIR")
        && !dir.trim().is_empty()
    {
        return PathBuf::from(dir.trim());
    }
    if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR")
        && !xdg.trim().is_empty()
    {
        return PathBuf::from(xdg.trim()).join("agent.location");
    }
    #[cfg(unix)]
    let uid = crate::board::current_uid();
    #[cfg(not(unix))]
    let uid = 0u32;
    PathBuf::from(format!("/tmp/agent.location-{uid}"))
}

/// Ensures the runtime directory exists with restrictive `0750` permissions.
pub fn ensure_runtime_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)
        .with_context(|| format!("failed to create runtime dir {}", dir.display()))?;
    #[cfg(unix)]
    {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o750))
            .with_context(|| format!("failed to chmod 0750 on {}", dir.display()))?;
    }
    Ok(())
}

/// Exclusive process lock guarding `location.pid` and socket lifecycle cleanup.
pub struct PidLock {
    pid_path: PathBuf,
    sock_path: Option<PathBuf>,
    _file: File,
}

impl PidLock {
    /// Acquires an exclusive non-blocking lock on `pid_path` and writes the current PID.
    pub fn acquire(pid_path: PathBuf) -> Result<Self> {
        if let Some(parent) = pid_path.parent() {
            ensure_runtime_dir(parent)?;
        }

        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&pid_path)
            .with_context(|| format!("failed to open PID lock {}", pid_path.display()))?;

        #[cfg(unix)]
        {
            // SAFETY: `file.as_raw_fd()` is a valid open descriptor owned by `file`.
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc != 0 {
                let err = std::io::Error::last_os_error();
                bail!(
                    "another locationd instance holds PID lock {} ({err})",
                    pid_path.display()
                );
            }
        }

        file.set_len(0)?;
        writeln!(file, "{}", std::process::id())?;
        file.sync_all()?;

        Ok(Self {
            pid_path,
            sock_path: None,
            _file: file,
        })
    }

    pub fn attach_socket(&mut self, sock_path: PathBuf) {
        self.sock_path = Some(sock_path);
    }

    pub fn pid_path(&self) -> &Path {
        &self.pid_path
    }
}

impl Drop for PidLock {
    fn drop(&mut self) {
        if let Some(ref sock) = self.sock_path {
            let _ = std::fs::remove_file(sock);
        }
        let _ = std::fs::remove_file(&self.pid_path);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallerKind {
    Admin,
    OwnerTyped,
    Guest,
    Unauthorized,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthorizationLevel {
    Preapproved,
    Review,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallContext {
    pub episode_id: String,
    pub turn_id: String,
    pub origin_ref: String,
    pub caller: CallerKind,
    pub voice_band: String,
    pub authorization: AuthorizationLevel,
    pub tainted: bool,
}

impl CallContext {
    /// Tightening-only parser matching the agent's `CallContext.from_wire` contract.
    ///
    /// - Unknown/unrecognized `caller` normalizes to `CallerKind::Unauthorized`.
    /// - `authorization` is `Preapproved` ONLY when `raw.authorization == "preapproved"` AND
    ///   `caller` is `Admin` or `OwnerTyped` AND `tainted == false`; otherwise forced to `Review`.
    pub fn from_wire(raw: Option<&Value>) -> Self {
        let Some(Value::Object(obj)) = raw else {
            return Self {
                episode_id: String::new(),
                turn_id: String::new(),
                origin_ref: String::new(),
                caller: CallerKind::Unauthorized,
                voice_band: String::new(),
                authorization: AuthorizationLevel::Review,
                tainted: true,
            };
        };

        let caller = match obj.get("caller").and_then(Value::as_str) {
            Some("admin") => CallerKind::Admin,
            Some("owner_typed") => CallerKind::OwnerTyped,
            Some("guest") => CallerKind::Guest,
            Some("unauthorized") => CallerKind::Unauthorized,
            Some("unknown") => CallerKind::Unknown,
            _ => CallerKind::Unauthorized,
        };

        let tainted = match obj.get("tainted") {
            Some(Value::Bool(b)) => *b,
            None => false,
            Some(_) => true, // Non-boolean tightens to tainted.
        };

        let raw_preapproved =
            obj.get("authorization").and_then(Value::as_str) == Some("preapproved");
        let authorization = if raw_preapproved
            && matches!(caller, CallerKind::Admin | CallerKind::OwnerTyped)
            && !tainted
        {
            AuthorizationLevel::Preapproved
        } else {
            AuthorizationLevel::Review
        };

        Self {
            episode_id: obj
                .get("episode_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            turn_id: obj
                .get("turn_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            origin_ref: obj
                .get("origin_ref")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            caller,
            voice_band: obj
                .get("voice_band")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            authorization,
            tainted,
        }
    }

    pub fn is_trusted_owner(&self) -> bool {
        matches!(self.caller, CallerKind::Admin | CallerKind::OwnerTyped) && !self.tainted
    }

    pub fn allows_persistent_writes(&self) -> bool {
        self.is_trusted_owner() && self.authorization == AuthorizationLevel::Preapproved
    }
}

/// Returns the canonical `AgentCard` for `locationd`.
pub fn build_agent_card() -> Value {
    json!({
        "agent_id": "location",
        "contract": 1,
        "tools": [
            {
                "name": "execute",
                "description": "Compute routes, ETAs, nearby POIs, corridor stops, time-space isochrones, trip history, or live snapshot.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "action": {"type": "string", "enum": ["route", "eta", "search_corridor", "search_nearby", "snapshot", "isochrone", "trip_history"]},
                        "vehicle": {"type": "string", "enum": ["two_wheeler", "car", "walk", "run"]},
                        "origin": {"type": "string"},
                        "destination": {"type": "string"},
                        "start_guidance": {"type": "boolean"},
                        "stops": {"type": "array"},
                        "via_roads": {"type": "array"},
                        "via_areas": {"type": "array"},
                        "avoid_places": {"type": "array"},
                        "route_prefs": {"type": "array"},
                        "target_distance_km": {"type": "number"},
                        "category": {"type": "string"},
                        "query": {"type": "string"},
                        "radius_m": {"type": "number"},
                        "limit": {"type": "integer"},
                        "depart_at": {"type": "string"},
                        "arrive_by": {"type": "string"},
                        "history_days": {"type": "integer"},
                        "avoid_tags": {"type": "array"},
                        "max_detour_min": {"type": "number"},
                        "time_budget_min": {"type": "number"},
                        "aqi_aware": {"type": "boolean"},
                        "allow_web_lookup": {"type": "boolean"}
                    },
                    "required": ["action"]
                },
                "mode": "call",
                "min_risk": "low",
                "context_needs": [],
                "task_kind": "task",
                "offered": true
            },
            {
                "name": "memory",
                "description": "Read or manage saved personal places, avoid rules, or ETA geofences.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "op": {"type": "string", "enum": ["upsert_note", "add_avoid_rule", "set_geofence", "delete", "list"]},
                        "target": {"type": "string"},
                        "rule_type": {"type": "string"},
                        "osm_id": {"type": "string"},
                        "lat": {"type": "number"},
                        "lon": {"type": "number"},
                        "polygon": {"type": "array"},
                        "note": {"type": "string"},
                        "tags": {"type": "array"},
                        "valid_hours": {"type": "string"},
                        "weight_delta": {"type": "number"},
                        "eta_threshold_min": {"type": "integer"},
                        "min_speed_kph": {"type": "number"},
                        "webhook_action": {"type": "string"}
                    },
                    "required": ["op"]
                },
                "mode": "call",
                "min_risk": "low",
                "context_needs": [],
                "task_kind": "task",
                "offered": true
            },
            {
                "name": "watch",
                "description": "Set, remove, or list passive corridor POI watches such as supermarket or pharmacy.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "op": {"type": "string", "enum": ["set", "remove", "list"]},
                        "watch_id": {"type": "string"},
                        "owner_module": {"type": "string"},
                        "categories": {"type": "array"},
                        "max_detour_m": {"type": "integer"},
                        "ttl_s": {"type": "integer"}
                    },
                    "required": ["op"]
                },
                "mode": "call",
                "min_risk": "low",
                "context_needs": [],
                "task_kind": "task",
                "offered": true
            },
            {
                "name": "snapshot",
                "description": "Read current road, locality, landmark, speed, ETA, rain flag, next turn, and hands-free recommendation.",
                "parameters": {"type": "object", "properties": {}, "required": []},
                "mode": "call",
                "min_risk": "read_only",
                "context_needs": [],
                "task_kind": "task",
                "offered": true
            },
            {
                "name": "lookup",
                "description": "Read the map without changing the route. op=find: does a road or place exist, and where. op=near: roads and places around a point. op=conditions: weather, air quality and traffic now.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "op": {"type": "string", "enum": ["find", "near", "conditions"]},
                        "query": {"type": "string"},
                        "place": {"type": "string"},
                        "radius_m": {"type": "number"},
                        "limit": {"type": "integer"}
                    },
                    "required": ["op"]
                },
                "mode": "call",
                "min_risk": "read_only",
                "context_needs": [],
                "task_kind": "task",
                "offered": true
            },
            {
                "name": "resolve_alert",
                "description": "Apply a user outcome (approved, rejected, ignored, expired) to a pending spatial alert.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "alert_id": {"type": "string"},
                        "outcome": {"type": "string", "enum": ["approved", "rejected", "ignored", "expired"]},
                        "user_text": {"type": "string"}
                    },
                    "required": ["alert_id", "outcome"]
                },
                "mode": "call",
                "min_risk": "low",
                "context_needs": [],
                "task_kind": "task",
                "offered": false
            },
            {
                "name": "compare_candidates",
                "description": "Compare two cached route candidates from a previous plan by time, distance, unique roads, and overlap.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "plan_id": {"type": "string"},
                        "candidate_a": {"type": "string"},
                        "candidate_b": {"type": "string"}
                    },
                    "required": ["plan_id", "candidate_a", "candidate_b"]
                },
                "mode": "call",
                "min_risk": "read_only",
                "context_needs": [],
                "task_kind": "task",
                "offered": true
            },
            {
                "name": "select_candidate",
                "description": "Select a cached route candidate from a previous plan and optionally start live turn-by-turn guidance.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "plan_id": {"type": "string"},
                        "candidate_id": {"type": "string"},
                        "start_guidance": {"type": "boolean"}
                    },
                    "required": ["plan_id", "candidate_id"]
                },
                "mode": "call",
                "min_risk": "low",
                "context_needs": [],
                "task_kind": "task",
                "offered": true
            },
            {
                "name": "resolve_disambiguation",
                "description": "Resolve an ambiguous destination or origin prompt by choosing one of the returned option_id candidates.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "disambiguation_token": {"type": "string"},
                        "option_id": {"type": "string"}
                    },
                    "required": ["disambiguation_token", "option_id"]
                },
                "mode": "call",
                "min_risk": "low",
                "context_needs": [],
                "task_kind": "task",
                "offered": true
            }
        ],
        "claims": [
            {"category": "location.query", "tool": "execute"},
            {"category": "location.memory", "tool": "memory"},
            {"category": "location.watch", "tool": "watch"},
            {"category": "location.snapshot", "tool": "snapshot"},
            {"category": "location.lookup", "tool": "lookup"},
            {"category": "location.alert_resolve", "tool": "resolve_alert"},
            {"category": "location.plan_compare", "tool": "compare_candidates"},
            {"category": "location.plan_select", "tool": "select_candidate"},
            {"category": "location.disambiguate", "tool": "resolve_disambiguation"}
        ],
        "interactions": ["notice", "question", "approval"]
    })
}

/// Validates an `AgentCard` against the framing, sanitization, and schema limits.
pub fn validate_agent_card(card: &Value) -> Result<()> {
    let bytes = serde_json::to_vec(card)?;
    if bytes.len() > MAX_CARD_BYTES {
        bail!("agent card exceeds {MAX_CARD_BYTES} bytes ({})", bytes.len());
    }

    let tools = card
        .get("tools")
        .and_then(Value::as_array)
        .context("agent card missing tools array")?;

    for tool in tools {
        let name = tool
            .get("name")
            .and_then(Value::as_str)
            .context("tool missing name")?;
        validate_sanitized_text(name)?;

        let desc = tool
            .get("description")
            .and_then(Value::as_str)
            .context("tool missing description")?;
        if desc.chars().count() > MAX_DESCRIPTION {
            bail!("tool '{name}' description exceeds {MAX_DESCRIPTION} chars");
        }
        validate_sanitized_text(desc)?;

        let params = tool
            .get("parameters")
            .context("tool missing parameters schema")?;
        let schema_bytes = serde_json::to_vec(params)?;
        if schema_bytes.len() > MAX_SCHEMA_BYTES {
            bail!(
                "tool '{name}' parameters schema exceeds {MAX_SCHEMA_BYTES} bytes ({})",
                schema_bytes.len()
            );
        }
        let depth = json_depth(params);
        if depth > MAX_SCHEMA_DEPTH {
            bail!("tool '{name}' parameters schema depth {depth} exceeds {MAX_SCHEMA_DEPTH}");
        }
        let props = params
            .get("properties")
            .and_then(Value::as_object)
            .context("tool parameters missing properties")?;
        if props.len() > MAX_SCHEMA_PROPERTIES {
            bail!(
                "tool '{name}' has {} properties (max {MAX_SCHEMA_PROPERTIES})",
                props.len()
            );
        }
        for key in props.keys() {
            validate_sanitized_text(key)?;
        }
    }

    Ok(())
}

fn validate_sanitized_text(s: &str) -> Result<()> {
    for ch in s.chars() {
        if ch.is_control() || matches!(ch, '<' | '>' | '`') {
            bail!("unsanitized character {ch:?} in agent card text");
        }
    }
    Ok(())
}

fn json_depth(v: &Value) -> usize {
    match v {
        Value::Object(map) => 1 + map.values().map(json_depth).max().unwrap_or(0),
        Value::Array(arr) => 1 + arr.iter().map(json_depth).max().unwrap_or(0),
        _ => 1,
    }
}

struct IdempotencyState {
    capacity: usize,
    cached: HashMap<String, Value>,
    order: VecDeque<String>,
    in_flight: HashMap<String, watch::Receiver<Option<Value>>>,
}

impl IdempotencyState {
    fn new(capacity: usize) -> Self {
        let cap = capacity.max(256);
        Self {
            capacity: cap,
            cached: HashMap::with_capacity(cap),
            order: VecDeque::with_capacity(cap),
            in_flight: HashMap::new(),
        }
    }

    fn get_cached(&mut self, request_id: &str) -> Option<Value> {
        let val = self.cached.get(request_id)?.clone();
        if let Some(pos) = self.order.iter().position(|id| id == request_id) {
            self.order.remove(pos);
        }
        self.order.push_back(request_id.to_string());
        Some(val)
    }

    fn insert_cached(&mut self, request_id: String, reply: Value) {
        if self.cached.contains_key(&request_id) {
            if let Some(pos) = self.order.iter().position(|id| id == &request_id) {
                self.order.remove(pos);
            }
        } else if self.order.len() >= self.capacity
            && let Some(oldest) = self.order.pop_front()
        {
            self.cached.remove(&oldest);
        }
        self.order.push_back(request_id.clone());
        self.cached.insert(request_id, reply);
    }
}

enum ClaimSlot {
    Cached(Value),
    InFlight(watch::Receiver<Option<Value>>),
    Execute(watch::Sender<Option<Value>>),
}

/// Newline-JSON Unix-domain-socket server implementing the agent's `agent_link` protocol
/// (`agent.describe`, `agent.call`) over a `0600` socket with `SO_PEERCRED` peer UID auth.
pub struct AgentLinkServer<S: EventSink> {
    engine: Arc<LocationEngine<S>>,
    idempotency: Arc<Mutex<IdempotencyState>>,
    card: Value,
    tool_properties: HashMap<&'static str, &'static [&'static str]>,
}

impl<S: EventSink> AgentLinkServer<S> {
    pub fn new(engine: Arc<LocationEngine<S>>) -> Self {
        let mut tool_properties: HashMap<&'static str, &'static [&'static str]> = HashMap::new();
        tool_properties.insert(
            "execute",
            &[
                "action",
                "vehicle",
                "origin",
                "destination",
                "start_guidance",
                "stops",
                "via_roads",
                "via_areas",
                "avoid_places",
                "route_prefs",
                "target_distance_km",
                "category",
                "query",
                "radius_m",
                "limit",
                "depart_at",
                "arrive_by",
                "history_days",
                "avoid_tags",
                "max_detour_min",
                "time_budget_min",
                "aqi_aware",
                "allow_web_lookup",
            ],
        );
        tool_properties.insert(
            "memory",
            &[
                "op",
                "target",
                "rule_type",
                "osm_id",
                "lat",
                "lon",
                "polygon",
                "note",
                "tags",
                "valid_hours",
                "weight_delta",
                "eta_threshold_min",
                "min_speed_kph",
                "webhook_action",
            ],
        );
        tool_properties.insert(
            "watch",
            &[
                "op",
                "watch_id",
                "owner_module",
                "categories",
                "max_detour_m",
                "ttl_s",
            ],
        );
        tool_properties.insert("snapshot", &[]);
        tool_properties.insert("lookup", &["op", "query", "place", "radius_m", "limit"]);
        tool_properties.insert("resolve_alert", &["alert_id", "outcome", "user_text"]);
        tool_properties.insert(
            "compare_candidates",
            &["plan_id", "candidate_a", "candidate_b"],
        );
        tool_properties.insert(
            "select_candidate",
            &["plan_id", "candidate_id", "start_guidance"],
        );
        tool_properties.insert(
            "resolve_disambiguation",
            &["disambiguation_token", "option_id"],
        );

        Self {
            engine,
            idempotency: Arc::new(Mutex::new(IdempotencyState::new(
                IDEMPOTENCY_CACHE_CAPACITY,
            ))),
            card: build_agent_card(),
            tool_properties,
        }
    }

    /// Acquires `pid_path`, removes any stale `sock_path`, binds `sock_path` (`0600`),
    /// and returns `(UnixListener, PidLock)`.
    pub fn bind_socket(sock_path: &Path, pid_path: &Path) -> Result<(UnixListener, PidLock)> {
        if let Some(parent) = sock_path.parent() {
            ensure_runtime_dir(parent)?;
        }
        let mut pid_lock = PidLock::acquire(pid_path.to_path_buf())?;

        // Safe to remove stale socket only after acquiring the exclusive PID lock.
        if sock_path.exists() {
            std::fs::remove_file(sock_path).with_context(|| {
                format!("failed to remove stale socket {}", sock_path.display())
            })?;
        }

        let listener = UnixListener::bind(sock_path)
            .with_context(|| format!("failed to bind agent_link socket {}", sock_path.display()))?;

        #[cfg(unix)]
        {
            std::fs::set_permissions(sock_path, std::fs::Permissions::from_mode(0o600))
                .with_context(|| format!("failed to chmod 0600 on {}", sock_path.display()))?;
        }

        pid_lock.attach_socket(sock_path.to_path_buf());
        Ok((listener, pid_lock))
    }

    /// Accepts and handles `agent_link` connections until `shutdown` resolves.
    pub async fn serve(
        self: Arc<Self>,
        listener: UnixListener,
        shutdown: impl std::future::Future<Output = ()>,
    ) -> Result<()> {
        tokio::pin!(shutdown);
        info!("agent_link Unix socket server accepting connections");

        loop {
            tokio::select! {
                _ = &mut shutdown => {
                    info!("agent_link server shutting down");
                    break;
                }
                accept_res = listener.accept() => {
                    match accept_res {
                        Ok((stream, _addr)) => {
                            if let Err(err) = verify_peer_uid(&stream) {
                                warn!(error = %err, "dropping unauthorized peer on location.sock");
                                continue;
                            }
                            let server = Arc::clone(&self);
                            tokio::spawn(async move {
                                if let Err(err) = server.handle_stream(stream).await {
                                    debug!(error = %err, "agent_link peer connection closed");
                                }
                            });
                        }
                        Err(err) => {
                            warn!(error = %err, "agent_link accept error");
                        }
                    }
                }
            }
        }
        Ok(())
    }

    async fn handle_stream(&self, stream: UnixStream) -> Result<()> {
        let (reader, mut writer) = stream.into_split();
        let mut buf_reader = BufReader::new(reader);

        loop {
            let mut line_buf = Vec::new();
            let read_res = read_bounded_line(&mut buf_reader, &mut line_buf, MAX_LINE_BYTES).await;
            let (reply, close_after) = match read_res {
                Ok(0) => break,
                Ok(_) => (self.handle_raw_line(&line_buf).await, false),
                Err(LineReadError::TooLong) => (
                    error_reply(
                        "bad_request",
                        format!("request line exceeds {MAX_LINE_BYTES} bytes"),
                        false,
                    ),
                    true,
                ),
                Err(LineReadError::Io(err)) => return Err(err.into()),
            };

            let mut encoded = serde_json::to_string(&reply)?;
            encoded.push('\n');
            writer.write_all(encoded.as_bytes()).await?;
            writer.flush().await?;
            if close_after {
                break;
            }
        }
        Ok(())
    }

    /// Processes a single newline-JSON request line and returns the reply object.
    pub async fn handle_raw_line(&self, line_bytes: &[u8]) -> Value {
        let Ok(line_str) = std::str::from_utf8(line_bytes) else {
            return error_reply("bad_request", "request line is not valid UTF-8", false);
        };
        let trimmed = line_str.trim();
        if trimmed.is_empty() {
            return error_reply("bad_request", "empty request line", false);
        }

        let Ok(req) = serde_json::from_str::<Value>(trimmed) else {
            return error_reply("bad_request", "malformed JSON request", false);
        };
        let Some(obj) = req.as_object() else {
            return error_reply("bad_request", "request must be a JSON object", false);
        };

        if let Err(err_reply) = validate_wire_version(obj.get("v")) {
            return err_reply;
        }

        let Some(op) = obj.get("op").and_then(Value::as_str) else {
            return error_reply("bad_request", "missing string field 'op'", false);
        };

        match op {
            "agent.describe" => json!({
                "ok": true,
                "v": WIRE_VERSION,
                "card": self.card,
            }),
            "agent.call" => self.handle_agent_call(obj).await,
            other => error_reply(
                "bad_request",
                format!("unsupported op '{other}' on location.sock"),
                false,
            ),
        }
    }

    async fn handle_agent_call(&self, req: &Map<String, Value>) -> Value {
        let Some(request_id) = req.get("request_id").and_then(Value::as_str) else {
            return error_reply("bad_request", "missing string field 'request_id'", false);
        };
        if request_id.is_empty() || request_id.len() > MAX_REQUEST_ID {
            return error_reply(
                "bad_request",
                format!("request_id must be 1..={MAX_REQUEST_ID} bytes"),
                false,
            );
        }

        let Some(tool) = req.get("tool").and_then(Value::as_str) else {
            return error_reply("bad_request", "missing string field 'tool'", false);
        };
        let Some(&allowed_props) = self.tool_properties.get(tool) else {
            return error_reply("unknown_tool", format!("unknown tool '{tool}'"), false);
        };

        let raw_args = match req.get("args") {
            Some(Value::Object(map)) => map,
            None if tool == "snapshot" => {
                // Allow omitted args for parameterless snapshot tool.
                static EMPTY: std::sync::OnceLock<Map<String, Value>> = std::sync::OnceLock::new();
                EMPTY.get_or_init(Map::new)
            }
            _ => {
                return error_reply("bad_args", "field 'args' must be a JSON object", false);
            }
        };

        let args_bytes = serde_json::to_vec(raw_args).map(|v| v.len()).unwrap_or(0);
        if args_bytes > MAX_ARGS_BYTES {
            return error_reply(
                "bad_args",
                format!("args exceeds {MAX_ARGS_BYTES} bytes ({args_bytes})"),
                false,
            );
        }

        // Strip undeclared properties strictly per tool schema.
        let mut filtered_args = Map::new();
        for (k, v) in raw_args {
            if allowed_props.contains(&k.as_str()) {
                filtered_args.insert(k.clone(), v.clone());
            }
        }

        let ctx = CallContext::from_wire(req.get("context"));

        // Check LRU idempotency cache and in-flight deduplication table.
        let claim = {
            let mut guard = match self.idempotency.lock() {
                Ok(g) => g,
                Err(_) => return error_reply("internal", "idempotency lock poisoned", true),
            };
            if let Some(cached) = guard.get_cached(request_id) {
                ClaimSlot::Cached(cached)
            } else if let Some(rx) = guard.in_flight.get(request_id) {
                ClaimSlot::InFlight(rx.clone())
            } else {
                let (tx, rx) = watch::channel(None);
                guard.in_flight.insert(request_id.to_string(), rx);
                ClaimSlot::Execute(tx)
            }
        };

        match claim {
            ClaimSlot::Cached(cached) => cached,
            ClaimSlot::InFlight(mut rx) => {
                if rx.wait_for(|v| v.is_some()).await.is_ok()
                    && let Some(shared_reply) = rx.borrow().clone()
                {
                    return shared_reply;
                }
                error_reply(
                    "unavailable",
                    "in-flight request terminated unexpectedly",
                    true,
                )
            }
            ClaimSlot::Execute(tx) => {
                let reply = self
                    .dispatch_tool(tool, Value::Object(filtered_args), &ctx)
                    .await;
                let succeeded = reply.get("ok").and_then(Value::as_bool) == Some(true);

                if let Ok(mut guard) = self.idempotency.lock() {
                    guard.in_flight.remove(request_id);
                    if succeeded {
                        guard.insert_cached(request_id.to_string(), reply.clone());
                    }
                }
                let _ = tx.send(Some(reply.clone()));
                reply
            }
        }
    }

    async fn dispatch_tool(&self, tool: &str, args: Value, ctx: &CallContext) -> Value {
        match tool {
            "execute" => {
                let Some(action) = args.get("action").and_then(Value::as_str) else {
                    return error_reply("bad_args", "missing required string field 'action'", false);
                };
                if action.is_empty() {
                    return error_reply("bad_args", "field 'action' must not be empty", false);
                }
                let intent: SpatialIntent = match serde_json::from_value(args) {
                    Ok(i) => i,
                    Err(err) => {
                        return error_reply(
                            "bad_args",
                            format!("invalid execute args: {err}"),
                            false,
                        );
                    }
                };
                match self.engine.execute(intent).await {
                    Ok(result) => ok_reply(self.compact_spatial_result_for_agent(result)),
                    Err(err) => map_engine_error(err),
                }
            }
            "memory" => {
                if args.get("op").and_then(Value::as_str).is_none() {
                    return error_reply("bad_args", "missing required string field 'op'", false);
                }
                let cmd: MemoryMutation = match serde_json::from_value(args) {
                    Ok(c) => c,
                    Err(err) => {
                        return error_reply(
                            "bad_args",
                            format!("invalid memory args: {err}"),
                            false,
                        );
                    }
                };

                let allow_persistent_writes = if cmd.op == MemoryOp::List {
                    false
                } else {
                    if !ctx.is_trusted_owner() {
                        return error_reply(
                            "forbidden",
                            "persistent memory mutation requires untainted admin or owner_typed caller",
                            false,
                        );
                    }
                    ctx.allows_persistent_writes()
                };

                match self.engine.mutate_memory(cmd, allow_persistent_writes).await {
                    Ok(result) => ok_reply(result),
                    Err(err) => map_engine_error(err),
                }
            }
            "watch" => {
                if args.get("op").and_then(Value::as_str).is_none() {
                    return error_reply("bad_args", "missing required string field 'op'", false);
                }
                let cmd: WatchCommand = match serde_json::from_value(args) {
                    Ok(c) => c,
                    Err(err) => {
                        return error_reply("bad_args", format!("invalid watch args: {err}"), false);
                    }
                };
                match self.engine.sync_watch(cmd).await {
                    Ok(result) => ok_reply(result),
                    Err(err) => map_engine_error(err),
                }
            }
            "snapshot" => {
                let ambient = self.engine.ambient_snapshot().await;
                ok_reply(ambient)
            }
            "lookup" => {
                let req: LookupRequest = match serde_json::from_value(args) {
                    Ok(r) => r,
                    Err(err) => {
                        return error_reply("bad_args", format!("invalid lookup args: {err}"), false);
                    }
                };
                match self.engine.lookup(req).await {
                    Ok(result) => ok_reply(result),
                    Err(err) => map_engine_error(err),
                }
            }
            "resolve_alert" => {
                let alert_id = args
                    .get("alert_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .trim();
                if alert_id.is_empty() {
                    return error_reply(
                        "bad_args",
                        "missing required non-empty string field 'alert_id'",
                        false,
                    );
                }
                if args.get("outcome").and_then(Value::as_str).is_none() {
                    return error_reply(
                        "bad_args",
                        "missing required string field 'outcome'",
                        false,
                    );
                }
                let res: AlertResolution = match serde_json::from_value(args) {
                    Ok(r) => r,
                    Err(err) => {
                        return error_reply(
                            "bad_args",
                            format!("invalid resolve_alert args: {err}"),
                            false,
                        );
                    }
                };
                match self.engine.resolve_alert(res).await {
                    Ok(outcome) => ok_reply(outcome),
                    Err(err) => map_engine_error(err),
                }
            }
            "compare_candidates" => {
                let req: PlanCompareRequest = match serde_json::from_value(args) {
                    Ok(r) => r,
                    Err(err) => {
                        return error_reply(
                            "bad_args",
                            format!("invalid compare_candidates args: {err}"),
                            false,
                        );
                    }
                };
                match self.engine.compare_candidates(req) {
                    Ok(result) => ok_reply(result),
                    Err(err) => map_engine_error(err),
                }
            }
            "select_candidate" => {
                let req: PlanSelectRequest = match serde_json::from_value(args) {
                    Ok(r) => r,
                    Err(err) => {
                        return error_reply(
                            "bad_args",
                            format!("invalid select_candidate args: {err}"),
                            false,
                        );
                    }
                };
                match self.engine.select_candidate(req) {
                    Ok(result) => ok_reply(self.compact_spatial_result_for_agent(result)),
                    Err(err) => map_engine_error(err),
                }
            }
            "resolve_disambiguation" => {
                let req: ResolveDisambiguationRequest = match serde_json::from_value(args) {
                    Ok(r) => r,
                    Err(err) => {
                        return error_reply(
                            "bad_args",
                            format!("invalid resolve_disambiguation args: {err}"),
                            false,
                        );
                    }
                };
                match self.engine.resolve_disambiguation(req).await {
                    Ok(result) => ok_reply(self.compact_spatial_result_for_agent(result)),
                    Err(err) => map_engine_error(err),
                }
            }
            other => error_reply("unknown_tool", format!("unknown tool '{other}'"), false),
        }
    }

    fn compact_spatial_result_for_agent(&self, mut result: SpatialResult) -> SpatialResult {
        let cfg = &self.engine.config().agent_output;
        if cfg.max_maneuvers_in_agent_brief > 0 {
            result.maneuvers.truncate(cfg.max_maneuvers_in_agent_brief);
            result
                .next_maneuvers
                .truncate(cfg.max_maneuvers_in_agent_brief);
        }
        if !cfg.include_candidate_polylines {
            for cand in &mut result.candidates {
                cand.encoded_polyline6 = None;
            }
        }
        result
    }
}

fn validate_wire_version(raw: Option<&Value>) -> std::result::Result<u64, Value> {
    match raw {
        None => Ok(WIRE_VERSION),
        Some(Value::Number(num)) => {
            if let Some(v) = num.as_u64()
                && SUPPORTED_VERSIONS.contains(&v)
            {
                return Ok(v);
            }
            Err(json!({
                "ok": false,
                "v": WIRE_VERSION,
                "error_code": "unsupported_version",
                "error": format!("unsupported wire version {num}"),
                "retryable": false,
                "supported": SUPPORTED_VERSIONS,
            }))
        }
        Some(other) => Err(json!({
            "ok": false,
            "v": WIRE_VERSION,
            "error_code": "unsupported_version",
            "error": format!("invalid wire version {other}"),
            "retryable": false,
            "supported": SUPPORTED_VERSIONS,
        })),
    }
}

fn ok_reply<T: serde::Serialize>(result: T) -> Value {
    match serde_json::to_value(result) {
        Ok(val) => json!({
            "ok": true,
            "v": WIRE_VERSION,
            "result": val,
        }),
        Err(err) => error_reply("internal", format!("failed to serialize result: {err}"), true),
    }
}

fn error_reply(code: &str, msg: impl Into<String>, retryable: bool) -> Value {
    json!({
        "ok": false,
        "v": WIRE_VERSION,
        "error_code": code,
        "error": msg.into(),
        "retryable": retryable,
    })
}

fn map_engine_error(err: EngineError) -> Value {
    match err {
        EngineError::BadArgs(msg) => error_reply("bad_args", msg, false),
        EngineError::Refused(msg) => error_reply("forbidden", msg, false),
        EngineError::NotFound(msg) => error_reply("refused", msg, false),
        EngineError::Unavailable(msg) => error_reply("unavailable", msg, true),
        EngineError::Internal(err) => error_reply("internal", err.to_string(), true),
    }
}

enum LineReadError {
    TooLong,
    Io(std::io::Error),
}

async fn read_bounded_line<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> std::result::Result<usize, LineReadError> {
    let mut total = 0usize;
    loop {
        let buf = reader.fill_buf().await.map_err(LineReadError::Io)?;
        if buf.is_empty() {
            return Ok(total);
        }
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if total + take > max_bytes {
                reader.consume(take);
                return Err(LineReadError::TooLong);
            }
            out.extend_from_slice(&buf[..take]);
            reader.consume(take);
            return Ok(total + take);
        }
        let len = buf.len();
        if total + len > max_bytes {
            // Drain the remainder of the oversized line or terminate cleanly.
            reader.consume(len);
            return Err(LineReadError::TooLong);
        }
        out.extend_from_slice(buf);
        reader.consume(len);
        total += len;
    }
}
