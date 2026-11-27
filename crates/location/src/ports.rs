use thiserror::Error;
use uuid::Uuid;

use crate::types::{AmbientContext, SpatialAlert};

/// Fixed UUIDv5 namespace for deterministic alert IDs across terminal logs, webhooks, and future bridges.
pub const ALERT_ID_NAMESPACE: Uuid = Uuid::from_bytes([
    0x6b, 0xa7, 0xb8, 0x10, 0x9d, 0xad, 0x11, 0xd1, 0x80, 0xb4, 0x00, 0xc0, 0x4f, 0xd4, 0x30,
    0xc8,
]);

/// Deterministic UUIDv5 alert ID over `{trip_id}:{event}:{subject_id}:{poi_id}`.
pub fn deterministic_alert_id(
    trip_id: &str,
    event: &str,
    subject_id: &str,
    poi_id: &str,
) -> String {
    let key = format!("{trip_id}:{event}:{subject_id}:{poi_id}");
    Uuid::new_v5(&ALERT_ID_NAMESPACE, key.as_bytes()).to_string()
}

/// Outbound hexagonal port for proactive spatial alerts, withdrawals, and ambient context updates.
#[trait_variant::make(EventSink: Send)]
pub trait LocalEventSink: Sync + 'static {
    /// Proactive alert (`CORRIDOR_MATCH`, `HAZARD_ALERT`, `TRIP_INFERRED`, `GEOFENCE_ACTION`).
    async fn emit_alert(&self, alert: SpatialAlert);

    /// Retracts a previously emitted pending alert (e.g., user drove past the shop or window expired).
    async fn withdraw_alert(&self, alert_id: &str, reason: &str);

    /// Silent periodic ambient context update (non-interrupting state for external consumers).
    async fn publish_ambient(&self, ctx: AmbientContext);
}

/// Standardized engine error enum mapped cleanly onto HTTP status codes at the transport edge.
#[derive(Debug, Error)]
pub enum EngineError {
    #[error("invalid arguments: {0}")]
    BadArgs(String),

    #[error("operation refused: {0}")]
    Refused(String),

    #[error("resource not found: {0}")]
    NotFound(String),

    #[error("upstream service unavailable: {0}")]
    Unavailable(String),

    #[error("internal engine error: {0}")]
    Internal(#[from] anyhow::Error),
}
