use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::Utc;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::Notify;
use tracing::{debug, info, warn};

use crate::board::{BoardClient, verify_peer_uid};
use crate::ports::EventSink;
use crate::types::{AlertEventType, AlertUrgency, AmbientContext, SpatialAlert};

const MAX_TEXT_FIELD_CHARS: usize = 4000;
const MAX_SUBJECT_ID_CHARS: usize = 160;
const MAX_INTERACTION_ID_CHARS: usize = 128;
const MAX_PAYLOAD_BYTES: usize = 262_144;
const MAX_REPLY_BYTES: usize = 65_536;
const DELIVERED_HISTORY_CAP: usize = 512;
const INITIAL_BACKOFF_MS: u64 = 500;
const MAX_BACKOFF_MS: u64 = 15_000;
const AGENT_SOCK_IO_TIMEOUT: Duration = Duration::from_millis(2000);

#[derive(Debug, Clone)]
struct QueuedInteraction {
    /// Original `SpatialAlert::alert_id` (present for `announce`/`ask`, `None` for `withdraw_interaction`).
    alert_id: Option<String>,
    interaction_id: String,
    event: Option<AlertEventType>,
    expires_at: Option<i64>,
    wire_json: String,
}

#[derive(Debug)]
struct QueueState {
    capacity: usize,
    queue: VecDeque<QueuedInteraction>,
    /// Bounded record of `alert_id -> delivered interaction_id` so withdrawals target the exact ID.
    delivered_ids: HashMap<String, String>,
    delivered_order: VecDeque<String>,
}

impl QueueState {
    fn new(capacity: usize) -> Self {
        let cap = capacity.clamp(64, 2000);
        Self {
            capacity: cap,
            queue: VecDeque::with_capacity(cap.min(256)),
            delivered_ids: HashMap::new(),
            delivered_order: VecDeque::with_capacity(DELIVERED_HISTORY_CAP),
        }
    }

    fn record_delivered(&mut self, alert_id: String, interaction_id: String) {
        if !self.delivered_ids.contains_key(&alert_id) {
            if self.delivered_order.len() >= DELIVERED_HISTORY_CAP
                && let Some(oldest) = self.delivered_order.pop_front()
            {
                self.delivered_ids.remove(&oldest);
            }
            self.delivered_order.push_back(alert_id.clone());
        }
        self.delivered_ids.insert(alert_id, interaction_id);
    }

    fn enqueue(&mut self, item: QueuedInteraction) {
        if let Some(ref alert_id) = item.alert_id
            && self
                .queue
                .iter()
                .any(|existing| existing.alert_id.as_deref() == Some(alert_id.as_str()))
        {
            return;
        }
        if self.queue.len() >= self.capacity {
            self.queue.pop_front();
        }
        self.queue.push_back(item);
    }
}

/// Outbound `EventSink` implementation bridging `LocationEngine` to the agent's `agent.sock`
/// (`announce`, `ask`, `withdraw_interaction`) and `board.sock` (`board.set_many`).
pub struct AgentEventSink {
    agent_sock_path: PathBuf,
    board: Arc<BoardClient>,
    state: Arc<Mutex<QueueState>>,
    notify: Arc<Notify>,
    worker_handle: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl AgentEventSink {
    pub fn new(agent_sock_path: PathBuf, board_sock_path: PathBuf, queue_capacity: usize) -> Self {
        Self::with_backoff(
            agent_sock_path,
            board_sock_path,
            queue_capacity,
            Duration::from_millis(INITIAL_BACKOFF_MS),
            Duration::from_millis(MAX_BACKOFF_MS),
        )
    }

    /// Creates a `AgentEventSink` with custom retry backoff bounds (useful in deterministic tests).
    pub fn with_backoff(
        agent_sock_path: PathBuf,
        board_sock_path: PathBuf,
        queue_capacity: usize,
        initial_backoff: Duration,
        max_backoff: Duration,
    ) -> Self {
        let state = Arc::new(Mutex::new(QueueState::new(queue_capacity)));
        let notify = Arc::new(Notify::new());
        let board = Arc::new(BoardClient::new(board_sock_path));

        let worker_state = Arc::clone(&state);
        let worker_notify = Arc::clone(&notify);
        let worker_sock = agent_sock_path.clone();

        let handle = tokio::spawn(async move {
            run_delivery_worker(
                worker_sock,
                worker_state,
                worker_notify,
                initial_backoff,
                max_backoff,
            )
            .await;
        });

        Self {
            agent_sock_path,
            board,
            state,
            notify,
            worker_handle: Mutex::new(Some(handle)),
        }
    }

    pub fn agent_sock_path(&self) -> &Path {
        &self.agent_sock_path
    }

    pub fn board_client(&self) -> &BoardClient {
        &self.board
    }

    /// Returns the number of queued outbound interactions currently awaiting delivery.
    pub fn queued_len(&self) -> usize {
        self.state.lock().map(|s| s.queue.len()).unwrap_or(0)
    }

    /// Sends a best-effort `{"op":"agent_offer","agent_id":"location"}` discovery ping to `agent.sock`.
    pub async fn send_agent_offer(&self) -> anyhow::Result<()> {
        send_agent_offer(&self.agent_sock_path).await
    }
}

impl Drop for AgentEventSink {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.worker_handle.lock()
            && let Some(handle) = guard.take()
        {
            handle.abort();
        }
    }
}

impl EventSink for AgentEventSink {
    async fn emit_alert(&self, alert: SpatialAlert) {
        let now = Utc::now().timestamp();
        if alert.event == AlertEventType::NavigationCue
            && alert.expires_at > 0
            && now >= alert.expires_at
        {
            debug!(
                alert_id = %alert.alert_id,
                "dropping already-expired NAVIGATION_CUE before enqueue"
            );
            return;
        }

        let (interaction_id, envelope) = build_agent_interaction_envelope(&alert);
        let Ok(mut wire_json) = serde_json::to_string(&envelope) else {
            warn!(alert_id = %alert.alert_id, "failed to serialize interaction envelope");
            return;
        };
        wire_json.push('\n');

        if let Ok(mut guard) = self.state.lock() {
            guard.enqueue(QueuedInteraction {
                alert_id: Some(alert.alert_id),
                interaction_id,
                event: Some(alert.event),
                expires_at: if alert.expires_at > 0 {
                    Some(alert.expires_at)
                } else {
                    None
                },
                wire_json,
            });
        }
        self.notify.notify_one();
    }

    async fn withdraw_alert(&self, alert_id: &str, reason: &str) {
        let mut purged_unsent = false;

        if let Ok(mut guard) = self.state.lock() {
            let before = guard.queue.len();
            guard
                .queue
                .retain(|item| item.alert_id.as_deref() != Some(alert_id));
            purged_unsent = guard.queue.len() < before;
            let delivered_interaction_id = guard.delivered_ids.get(alert_id).cloned();

            // Send `withdraw_interaction` whenever the alert was already delivered (or unknown
            // to the local queue), while skipping redundant wire traffic if purged before send.
            if delivered_interaction_id.is_some() || !purged_unsent {
                let target_id = delivered_interaction_id
                    .unwrap_or_else(|| sanitize_interaction_id(alert_id));
                let withdraw_msg = build_withdraw_interaction_envelope(&target_id, reason);
                if let Ok(mut wire_json) = serde_json::to_string(&withdraw_msg) {
                    wire_json.push('\n');
                    guard.enqueue(QueuedInteraction {
                        alert_id: None,
                        interaction_id: target_id,
                        event: None,
                        expires_at: None,
                        wire_json,
                    });
                }
            }
        }

        if purged_unsent {
            debug!(
                alert_id = %alert_id,
                reason = %reason,
                "purged unsent spatial alert from outbound queue"
            );
        }
        self.notify.notify_one();
    }

    async fn publish_ambient(&self, ctx: AmbientContext) {
        // Strictly route ambient state to `board.sock` with typed keys only; never `agent.sock`.
        self.board.publish_ambient(&ctx).await;
    }
}

/// Sends a best-effort `agent_offer` notification to `agent.sock` after `location.sock` binds.
pub async fn send_agent_offer(agent_sock_path: &Path) -> anyhow::Result<()> {
    let offer = json!({
        "op": "agent_offer",
        "agent_id": "location",
    });
    let mut line = serde_json::to_string(&offer)?;
    line.push('\n');

    let stream =
        tokio::time::timeout(AGENT_SOCK_IO_TIMEOUT, UnixStream::connect(agent_sock_path)).await??;
    verify_peer_uid(&stream)?;

    let (reader, mut writer) = stream.into_split();
    tokio::time::timeout(AGENT_SOCK_IO_TIMEOUT, writer.write_all(line.as_bytes())).await??;
    tokio::time::timeout(AGENT_SOCK_IO_TIMEOUT, writer.flush()).await??;

    let mut buf_reader = BufReader::new(reader);
    let mut reply_buf = Vec::new();
    let _ = tokio::time::timeout(
        Duration::from_millis(500),
        read_line_bounded(&mut buf_reader, &mut reply_buf, MAX_REPLY_BYTES),
    )
    .await;

    info!(
        agent_sock = %agent_sock_path.display(),
        "sent agent_offer for location"
    );
    Ok(())
}

/// Maps a `SpatialAlert` into either `op: "announce"` (non-actionable, with `payload.notice`)
/// or `op: "ask"` (actionable question/approval), returning `(interaction_id, envelope)`.
pub fn build_agent_interaction_envelope(alert: &SpatialAlert) -> (String, Value) {
    let event = sanitize_event_code(alert.event.as_str());
    let subject_id = truncate_chars(&alert.subject_id, MAX_SUBJECT_ID_CHARS);
    let summary = truncate_chars(&alert.summary, MAX_TEXT_FIELD_CHARS);
    let title = truncate_chars(&alert.title, MAX_TEXT_FIELD_CHARS);
    let base_id = sanitize_interaction_id(&alert.alert_id);

    if !alert.requires_action {
        let interaction_id = truncate_chars(&format!("n-{base_id}"), MAX_INTERACTION_ID_CHARS);
        let (importance, severity, notice_kind) = map_urgency_to_notice(alert.urgency, alert.event);
        let notice_text = if !alert.spoken_brief.trim().is_empty() {
            truncate_chars(&alert.spoken_brief, MAX_TEXT_FIELD_CHARS)
        } else {
            summary.clone()
        };

        let notice = json!({
            "notice_id": alert.alert_id,
            "kind": notice_kind,
            "text": notice_text,
            "subject": {
                "id": subject_id,
                "event": event,
            },
            "severity": severity,
            "late": false,
            "importance": importance,
        });

        let mut payload = extract_payload_object(&alert.payload);
        payload.insert("alert_id".to_string(), Value::String(alert.alert_id.clone()));
        payload.insert(
            "spoken_brief".to_string(),
            Value::String(truncate_chars(&alert.spoken_brief, MAX_TEXT_FIELD_CHARS)),
        );
        payload.insert("expires_at".to_string(), json!(alert.expires_at));
        payload.insert("notice".to_string(), notice.clone());
        enforce_payload_budget(&mut payload, Some(notice));

        let envelope = json!({
            "op": "announce",
            "v": 1,
            "agent_id": "location",
            "interaction_id": interaction_id,
            "kind": "notice",
            "event": event,
            "subject_id": subject_id,
            "summary": summary,
            "title": title,
            "detail": "",
            "payload": Value::Object(payload),
        });
        (interaction_id, envelope)
    } else {
        let interaction_id = base_id;
        let kind = match alert.event {
            AlertEventType::GeofenceAction => "approval",
            _ => "question",
        };
        let default_options: Vec<Value> = match alert.event {
            AlertEventType::CorridorMatch => vec![json!("Yes, add stop"), json!("No, skip")],
            AlertEventType::HazardAlert => vec![json!("Yes, reroute"), json!("Keep current")],
            AlertEventType::OffRoute => vec![json!("Yes, reroute"), json!("Keep going")],
            AlertEventType::GeofenceAction => vec![json!("Approve"), json!("Dismiss")],
            _ => vec![json!("Yes"), json!("No")],
        };

        let mut payload = extract_payload_object(&alert.payload);
        payload.insert("alert_id".to_string(), Value::String(alert.alert_id.clone()));
        payload.insert(
            "spoken_brief".to_string(),
            Value::String(truncate_chars(&alert.spoken_brief, MAX_TEXT_FIELD_CHARS)),
        );
        payload.insert("expires_at".to_string(), json!(alert.expires_at));
        if !payload.contains_key("options") {
            payload.insert("options".to_string(), Value::Array(default_options));
        }
        enforce_payload_budget(&mut payload, None);

        let envelope = json!({
            "op": "ask",
            "v": 1,
            "agent_id": "location",
            "interaction_id": interaction_id,
            "kind": kind,
            "event": event,
            "subject_id": subject_id,
            "summary": summary,
            "title": title,
            "detail": "",
            "payload": Value::Object(payload),
        });
        (interaction_id, envelope)
    }
}

pub fn build_withdraw_interaction_envelope(interaction_id: &str, reason: &str) -> Value {
    json!({
        "op": "withdraw_interaction",
        "v": 1,
        "agent_id": "location",
        "interaction_id": sanitize_interaction_id(interaction_id),
        "reason": truncate_chars(reason, MAX_SUBJECT_ID_CHARS),
    })
}

fn map_urgency_to_notice(
    urgency: AlertUrgency,
    event: AlertEventType,
) -> (&'static str, &'static str, &'static str) {
    match urgency {
        AlertUrgency::CriticalInterrupt => ("now", "high", "warning"),
        AlertUrgency::TimelyWindow => {
            let kind = match event {
                AlertEventType::HazardAlert | AlertEventType::NavigationCue => "warning",
                _ => "intervention",
            };
            ("now", "medium", kind)
        }
        AlertUrgency::Deferrable => ("later", "low", "intervention"),
        AlertUrgency::SilentLog => ("quiet", "low", "intervention"),
    }
}

fn extract_payload_object(raw: &Value) -> Map<String, Value> {
    match raw {
        Value::Object(map) => map.clone(),
        Value::Null => Map::new(),
        other => {
            let mut map = Map::new();
            map.insert("data".to_string(), other.clone());
            map
        }
    }
}

fn enforce_payload_budget(payload: &mut Map<String, Value>, preserved_notice: Option<Value>) {
    let serialized_len = serde_json::to_vec(payload).map(|v| v.len()).unwrap_or(0);
    if serialized_len <= MAX_PAYLOAD_BYTES {
        return;
    }

    let alert_id = payload.remove("alert_id");
    let spoken_brief = payload.remove("spoken_brief");
    let expires_at = payload.remove("expires_at");
    let options = payload.remove("options");
    payload.clear();

    if let Some(v) = alert_id {
        payload.insert("alert_id".to_string(), v);
    }
    if let Some(v) = spoken_brief {
        payload.insert("spoken_brief".to_string(), v);
    }
    if let Some(v) = expires_at {
        payload.insert("expires_at".to_string(), v);
    }
    if let Some(v) = options {
        payload.insert("options".to_string(), v);
    }
    if let Some(n) = preserved_notice {
        payload.insert("notice".to_string(), n);
    }
}

fn sanitize_event_code(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(48));
    for ch in raw.chars() {
        let up = ch.to_ascii_uppercase();
        if out.is_empty() {
            if up.is_ascii_uppercase() {
                out.push(up);
            }
        } else if (up.is_ascii_uppercase() || up.is_ascii_digit() || up == '_') && out.len() < 48 {
            out.push(up);
        }
    }
    if out.is_empty() {
        "LOCATION_EVENT".to_string()
    } else {
        out
    }
}

pub(crate) fn sanitize_interaction_id(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_INTERACTION_ID_CHARS));
    for ch in raw.chars() {
        if out.len() >= MAX_INTERACTION_ID_CHARS {
            break;
        }
        if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | ':' | '-') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        "loc-evt".to_string()
    } else {
        out
    }
}

fn truncate_chars(input: &str, max_chars: usize) -> String {
    if input.chars().count() <= max_chars {
        input.to_string()
    } else {
        input.chars().take(max_chars).collect()
    }
}

enum SendOutcome {
    Accepted,
    PermanentRefusal(String),
    RetryableFailure(String),
}

async fn run_delivery_worker(
    agent_sock_path: PathBuf,
    state: Arc<Mutex<QueueState>>,
    notify: Arc<Notify>,
    initial_backoff: Duration,
    max_backoff: Duration,
) {
    let mut backoff = initial_backoff;

    loop {
        let next_item = {
            let Ok(mut guard) = state.lock() else {
                tokio::time::sleep(initial_backoff).await;
                continue;
            };
            // Fast-path drop of expired NAVIGATION_CUE items before sending.
            let now = Utc::now().timestamp();
            while let Some(front) = guard.queue.front() {
                if front.event == Some(AlertEventType::NavigationCue)
                    && let Some(exp) = front.expires_at
                    && now >= exp
                {
                    let dropped = guard.queue.pop_front();
                    if let Some(d) = dropped {
                        debug!(
                            interaction_id = %d.interaction_id,
                            "dropped expired NAVIGATION_CUE from outbound queue"
                        );
                    }
                } else {
                    break;
                }
            }
            guard.queue.front().cloned()
        };

        let Some(item) = next_item else {
            backoff = initial_backoff;
            notify.notified().await;
            continue;
        };

        match deliver_line(&agent_sock_path, &item.wire_json).await {
            SendOutcome::Accepted => {
                backoff = initial_backoff;
                if let Ok(mut guard) = state.lock() {
                    if let Some(front) = guard.queue.front()
                        && front.interaction_id == item.interaction_id
                        && front.alert_id == item.alert_id
                    {
                        guard.queue.pop_front();
                    }
                    if let Some(alert_id) = item.alert_id {
                        guard.record_delivered(alert_id, item.interaction_id);
                    }
                }
            }
            SendOutcome::PermanentRefusal(reason) => {
                backoff = initial_backoff;
                warn!(
                    interaction_id = %item.interaction_id,
                    reason = %reason,
                    "agent.sock permanently refused location interaction; dropping"
                );
                if let Ok(mut guard) = state.lock()
                    && let Some(front) = guard.queue.front()
                    && front.interaction_id == item.interaction_id
                    && front.alert_id == item.alert_id
                {
                    guard.queue.pop_front();
                }
            }
            SendOutcome::RetryableFailure(reason) => {
                debug!(
                    agent_sock = %agent_sock_path.display(),
                    interaction_id = %item.interaction_id,
                    retry_in_ms = backoff.as_millis() as u64,
                    reason = %reason,
                    "agent.sock delivery deferred for retry"
                );
                tokio::select! {
                    _ = tokio::time::sleep(backoff) => {}
                    _ = notify.notified() => {
                        // Wake early if queue mutated (e.g., withdrawal), still honor short sleep
                        // before hammering an offline socket.
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                }
                let doubled = backoff.saturating_mul(2);
                backoff = doubled.min(max_backoff);
            }
        }
    }
}

async fn deliver_line(agent_sock_path: &Path, wire_line: &str) -> SendOutcome {
    let stream =
        match tokio::time::timeout(AGENT_SOCK_IO_TIMEOUT, UnixStream::connect(agent_sock_path))
            .await
        {
            Ok(Ok(s)) => s,
            Ok(Err(err)) => return SendOutcome::RetryableFailure(err.to_string()),
            Err(_) => return SendOutcome::RetryableFailure("connect timeout".to_string()),
        };

    if let Err(err) = verify_peer_uid(&stream) {
        return SendOutcome::PermanentRefusal(err.to_string());
    }

    let (reader, mut writer) = stream.into_split();
    if let Err(err) = tokio::time::timeout(
        AGENT_SOCK_IO_TIMEOUT,
        writer.write_all(wire_line.as_bytes()),
    )
    .await
    {
        return SendOutcome::RetryableFailure(format!("write timeout: {err}"));
    }
    if let Err(err) = tokio::time::timeout(AGENT_SOCK_IO_TIMEOUT, writer.flush()).await {
        return SendOutcome::RetryableFailure(format!("flush timeout: {err}"));
    }

    let mut buf_reader = BufReader::new(reader);
    let mut reply_buf = Vec::new();
    match tokio::time::timeout(
        AGENT_SOCK_IO_TIMEOUT,
        read_line_bounded(&mut buf_reader, &mut reply_buf, MAX_REPLY_BYTES),
    )
    .await
    {
        Ok(Ok(0)) => SendOutcome::RetryableFailure("peer closed without reply".to_string()),
        Ok(Ok(_)) => {
            let Ok(reply) = serde_json::from_slice::<Value>(&reply_buf) else {
                return SendOutcome::RetryableFailure("malformed JSON reply from agent.sock".to_string());
            };
            let ok = reply.get("ok").and_then(Value::as_bool).unwrap_or(false);
            let accepted = reply
                .get("accepted")
                .and_then(Value::as_bool)
                .unwrap_or(ok);
            if ok && accepted {
                SendOutcome::Accepted
            } else {
                let retryable = reply
                    .get("retryable")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let msg = reply
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("rejected by agent.sock")
                    .to_string();
                if retryable {
                    SendOutcome::RetryableFailure(msg)
                } else {
                    SendOutcome::PermanentRefusal(msg)
                }
            }
        }
        Ok(Err(err)) => SendOutcome::RetryableFailure(err.to_string()),
        Err(_) => SendOutcome::RetryableFailure("reply read timeout".to_string()),
    }
}

async fn read_line_bounded<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<usize> {
    let mut total = 0usize;
    loop {
        let buf = reader.fill_buf().await?;
        if buf.is_empty() {
            return Ok(total);
        }
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if total + take > max_bytes {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "reply line exceeds maximum size",
                ));
            }
            out.extend_from_slice(&buf[..take]);
            reader.consume(take);
            return Ok(total + take);
        }
        let len = buf.len();
        if total + len > max_bytes {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "reply line exceeds maximum size",
            ));
        }
        out.extend_from_slice(buf);
        reader.consume(len);
        total += len;
    }
}
