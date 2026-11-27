use std::sync::Arc;

use axum::Json;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::response::IntoResponse;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tracing::{debug, warn};

use crate::http_api::{ApiError, HttpState};
use crate::ports::EventSink;
pub use crate::radar::project_dead_reckoning_fix;
use crate::types::TelemetryFix;

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum TelemetryBatchPayload {
    Single(TelemetryFix),
    Batch(Vec<TelemetryFix>),
}

#[derive(Debug, Serialize)]
pub struct TelemetryIngestResponse {
    pub ok: bool,
    pub accepted: usize,
    pub discarded: usize,
}

/// `POST /v1/telemetry` — Ingests a single GPS/IMU fix or JSON array batch.
pub async fn post_telemetry<S: EventSink>(
    State(state): State<Arc<HttpState<S>>>,
    Json(payload): Json<TelemetryBatchPayload>,
) -> Result<Json<TelemetryIngestResponse>, ApiError> {
    let fixes = match payload {
        TelemetryBatchPayload::Single(fix) => vec![fix],
        TelemetryBatchPayload::Batch(batch) => batch,
    };

    let mut accepted = 0usize;
    let mut discarded = 0usize;
    for fix in fixes {
        if state.engine.ingest_telemetry(fix).await? {
            accepted += 1;
        } else {
            discarded += 1;
        }
    }

    Ok(Json(TelemetryIngestResponse {
        ok: true,
        accepted,
        discarded,
    }))
}

/// `GET /v1/telemetry/ws` — Persistent WebSocket stream for live mobile GPS/IMU fixes.
pub async fn ws_telemetry<S: EventSink>(
    ws: WebSocketUpgrade,
    State(state): State<Arc<HttpState<S>>>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_ws_connection(socket, state))
}

async fn handle_ws_connection<S: EventSink>(mut socket: WebSocket, state: Arc<HttpState<S>>) {
    debug!("mobile telemetry WebSocket connected");
    while let Some(msg_res) = socket.recv().await {
        let msg = match msg_res {
            Ok(m) => m,
            Err(err) => {
                warn!(error = %err, "telemetry WebSocket read error");
                break;
            }
        };

        match msg {
            Message::Text(text) => {
                let ack = match serde_json::from_str::<TelemetryBatchPayload>(&text) {
                    Ok(TelemetryBatchPayload::Single(fix)) => {
                        match state.engine.ingest_telemetry(fix).await {
                            Ok(accepted) => json!({ "ok": true, "accepted": accepted }),
                            Err(err) => json!({ "ok": false, "error": err.to_string() }),
                        }
                    }
                    Ok(TelemetryBatchPayload::Batch(batch)) => {
                        let mut accepted = 0usize;
                        let mut discarded = 0usize;
                        let mut first_err: Option<String> = None;
                        for fix in batch {
                            match state.engine.ingest_telemetry(fix).await {
                                Ok(true) => accepted += 1,
                                Ok(false) => discarded += 1,
                                Err(err) => {
                                    first_err = Some(err.to_string());
                                    break;
                                }
                            }
                        }
                        if let Some(err) = first_err {
                            json!({ "ok": false, "accepted": accepted, "discarded": discarded, "error": err })
                        } else {
                            json!({ "ok": true, "accepted": accepted, "discarded": discarded })
                        }
                    }
                    Err(err) => json!({ "ok": false, "error": format!("invalid JSON fix: {err}") }),
                };
                if socket.send(Message::Text(ack.to_string().into())).await.is_err() {
                    break;
                }
            }
            Message::Ping(payload) => {
                if socket.send(Message::Pong(payload)).await.is_err() {
                    break;
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }
    debug!("mobile telemetry WebSocket disconnected");
}
