use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use chrono::Utc;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tracing::{debug, warn};

use crate::types::{AmbientContext, MotionState, VehicleProfile};

const STATIONARY_HEARTBEAT_S: u64 = 15;
const BOARD_IO_TIMEOUT: Duration = Duration::from_millis(1500);
const MAX_BOARD_REPLY_BYTES: usize = 65_536;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DiscreteBoardSnapshot {
    motion_state: MotionState,
    vehicle: VehicleProfile,
    rain_hazard_active: bool,
    hands_free_recommended: bool,
}

#[derive(Debug)]
struct ThrottleState {
    last_discrete: Option<DiscreteBoardSnapshot>,
    last_sent_at: Option<Instant>,
}

/// Thin Unix-domain-socket client pushing strictly typed `[namespaces.location]` keys to `board.sock`.
///
/// Free-text strings (`current_road`, `locality`, `nearest_landmark`, `destination_label`,
/// `next_turn.instruction`) are intentionally omitted to satisfy Saiy blackboard hygiene.
#[derive(Debug)]
pub struct BoardClient {
    socket_path: PathBuf,
    throttle: Mutex<ThrottleState>,
}

impl BoardClient {
    pub fn new(socket_path: PathBuf) -> Self {
        Self {
            socket_path,
            throttle: Mutex::new(ThrottleState {
                last_discrete: None,
                last_sent_at: None,
            }),
        }
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Publishes bounded, typed ambient telemetry to `board.sock` via `board.set_many`,
    /// coalescing unchanged stationary ticks within the 15-second heartbeat window.
    pub async fn publish_ambient(&self, ctx: &AmbientContext) {
        let discrete = DiscreteBoardSnapshot {
            motion_state: ctx.motion_state,
            vehicle: ctx.vehicle,
            rain_hazard_active: ctx.rain_hazard_active,
            hands_free_recommended: ctx.hands_free_recommended,
        };

        let should_send = {
            let guard = self.throttle.lock().ok();
            match guard {
                Some(state) => !matches!(
                    (state.last_discrete, state.last_sent_at),
                    (Some(prev), Some(sent_at))
                        if prev == discrete
                            && ctx.motion_state == MotionState::Stationary
                            && sent_at.elapsed() < Duration::from_secs(STATIONARY_HEARTBEAT_S)
                ),
                None => true,
            }
        };

        if !should_send {
            return;
        }

        let payload = build_board_set_many_payload(ctx);
        match send_board_line(&self.socket_path, &payload).await {
            Ok(()) => {
                if let Ok(mut state) = self.throttle.lock() {
                    state.last_discrete = Some(discrete);
                    state.last_sent_at = Some(Instant::now());
                }
            }
            Err(err) => {
                debug!(
                    board_sock = %self.socket_path.display(),
                    error = %err,
                    "board.sock ambient update skipped"
                );
            }
        }
    }
}

/// Builds the exact `board.set_many` wire payload containing ONLY typed `[namespaces.location]` keys.
pub fn build_board_set_many_payload(ctx: &AmbientContext) -> Value {
    let motion_str = match ctx.motion_state {
        MotionState::Stationary => "stationary",
        MotionState::MovingGuided => "moving_guided",
        MotionState::MovingFreeRoam => "moving_free_roam",
    };

    let speed_kph = if ctx.speed_kph.is_finite() {
        (ctx.speed_kph.clamp(0.0, 300.0) * 100.0).round() / 100.0
    } else {
        0.0
    };

    let updated_at = if ctx.updated_at > 0 {
        ctx.updated_at
    } else {
        Utc::now().timestamp()
    };

    let mut values = Map::new();
    values.insert(
        "motion_state".to_string(),
        Value::String(motion_str.to_string()),
    );
    values.insert(
        "vehicle".to_string(),
        Value::String(ctx.vehicle.as_str().to_string()),
    );
    values.insert("speed_kph".to_string(), json!(speed_kph));
    if let Some(eta) = ctx.eta_min
        && eta.is_finite()
    {
        let clamped_eta = (eta.clamp(0.0, 1440.0) * 100.0).round() / 100.0;
        values.insert("eta_min".to_string(), json!(clamped_eta));
    }
    values.insert(
        "rain_hazard_active".to_string(),
        Value::Bool(ctx.rain_hazard_active),
    );
    values.insert(
        "hands_free_recommended".to_string(),
        Value::Bool(ctx.hands_free_recommended),
    );
    values.insert("updated_at".to_string(), json!(updated_at));

    json!({
        "op": "board.set_many",
        "v": 1,
        "namespace": "location",
        "values": Value::Object(values),
    })
}

async fn send_board_line(socket_path: &Path, payload: &Value) -> anyhow::Result<()> {
    let mut line = serde_json::to_string(payload)?;
    line.push('\n');

    let stream = tokio::time::timeout(BOARD_IO_TIMEOUT, UnixStream::connect(socket_path)).await??;
    verify_peer_uid(&stream)?;

    let (reader, mut writer) = stream.into_split();
    tokio::time::timeout(BOARD_IO_TIMEOUT, writer.write_all(line.as_bytes())).await??;
    tokio::time::timeout(BOARD_IO_TIMEOUT, writer.flush()).await??;

    let mut buf_reader = BufReader::new(reader);
    let mut reply_buf = Vec::new();
    let _ = tokio::time::timeout(
        BOARD_IO_TIMEOUT,
        read_bounded_reply(&mut buf_reader, &mut reply_buf, MAX_BOARD_REPLY_BYTES),
    )
    .await;

    if !reply_buf.is_empty()
        && let Ok(reply_json) = serde_json::from_slice::<Value>(&reply_buf)
        && reply_json.get("ok").and_then(Value::as_bool) == Some(false)
    {
        warn!(
            board_sock = %socket_path.display(),
            reply = %reply_json,
            "board.sock rejected board.set_many update"
        );
    }
    Ok(())
}

async fn read_bounded_reply<R: AsyncBufReadExt + Unpin>(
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
                    "board reply exceeds maximum line size",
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
                "board reply exceeds maximum line size",
            ));
        }
        out.extend_from_slice(buf);
        reader.consume(len);
        total += len;
    }
}

#[cfg(unix)]
pub(crate) fn current_uid() -> u32 {
    // SAFETY: `libc::getuid()` has no preconditions and always returns the process real UID.
    unsafe { libc::getuid() }
}

#[cfg(unix)]
pub(crate) fn verify_peer_uid(stream: &UnixStream) -> anyhow::Result<()> {
    let cred = stream.peer_cred()?;
    let expected = current_uid();
    if cred.uid() != expected {
        anyhow::bail!(
            "peer UID mismatch on Unix socket: got {}, expected {}",
            cred.uid(),
            expected
        );
    }
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn verify_peer_uid(_stream: &UnixStream) -> anyhow::Result<()> {
    Ok(())
}
