use std::collections::VecDeque;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use chrono::Utc;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::ports::EventSink;
use crate::types::{AmbientContext, SpatialAlert};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertStatus {
    Pending,
    Withdrawn,
    Resolved,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BufferedAlert {
    pub status: AlertStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub withdraw_reason: Option<String>,
    pub alert: SpatialAlert,
}

/// Uniform JSON envelope delivered to outbound webhook consumers.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OutboundEnvelope {
    Alert {
        alert: SpatialAlert,
    },
    Withdraw {
        alert_id: String,
        reason: String,
        ts_unix: i64,
    },
    Ambient {
        context: Box<AmbientContext>,
    },
}

/// Bounded in-memory ring buffer sink queryable via `GET /v1/events` and automated tests.
#[derive(Debug)]
pub struct EventBufferSink {
    capacity: usize,
    alerts: RwLock<VecDeque<BufferedAlert>>,
    withdrawals: RwLock<VecDeque<(String, String)>>,
    latest_ambient: RwLock<AmbientContext>,
}

impl EventBufferSink {
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            capacity: cap,
            alerts: RwLock::new(VecDeque::with_capacity(cap)),
            withdrawals: RwLock::new(VecDeque::with_capacity(cap)),
            latest_ambient: RwLock::new(AmbientContext::default()),
        }
    }

    pub fn list(&self) -> Vec<BufferedAlert> {
        self.alerts
            .read()
            .map(|guard| guard.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn withdrawals(&self) -> Vec<(String, String)> {
        self.withdrawals
            .read()
            .map(|guard| guard.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn latest_ambient(&self) -> AmbientContext {
        self.latest_ambient
            .read()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    pub fn mark_resolved(&self, alert_id: &str) {
        if let Ok(mut guard) = self.alerts.write() {
            for item in guard.iter_mut() {
                if item.alert.alert_id == alert_id {
                    item.status = AlertStatus::Resolved;
                }
            }
        }
    }
}

impl EventSink for EventBufferSink {
    async fn emit_alert(&self, alert: SpatialAlert) {
        if let Ok(mut guard) = self.alerts.write() {
            if guard.iter().any(|b| b.alert.alert_id == alert.alert_id) {
                return;
            }
            if guard.len() >= self.capacity {
                guard.pop_front();
            }
            guard.push_back(BufferedAlert {
                status: AlertStatus::Pending,
                withdraw_reason: None,
                alert,
            });
        }
    }

    async fn withdraw_alert(&self, alert_id: &str, reason: &str) {
        if let Ok(mut guard) = self.alerts.write() {
            for item in guard.iter_mut() {
                if item.alert.alert_id == alert_id && item.status == AlertStatus::Pending {
                    item.status = AlertStatus::Withdrawn;
                    item.withdraw_reason = Some(reason.to_string());
                }
            }
        }
        if let Ok(mut wguard) = self.withdrawals.write() {
            if wguard.len() >= self.capacity {
                wguard.pop_front();
            }
            wguard.push_back((alert_id.to_string(), reason.to_string()));
        }
    }

    async fn publish_ambient(&self, ctx: AmbientContext) {
        if let Ok(mut guard) = self.latest_ambient.write() {
            *guard = ctx;
        }
    }
}

/// Standalone tracing + optional HTTP webhook sink.
pub struct LogWebhookSink {
    webhook_url: Option<String>,
    http: reqwest::Client,
}

impl LogWebhookSink {
    pub fn new(webhook_url: Option<String>) -> Self {
        let trimmed = webhook_url
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let http = reqwest::Client::builder()
            .timeout(Duration::from_millis(2000))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            webhook_url: trimmed,
            http,
        }
    }

    async fn post_envelope(&self, envelope: &OutboundEnvelope) {
        let Some(url) = &self.webhook_url else {
            return;
        };
        if let Err(err) = self.http.post(url).json(envelope).send().await {
            warn!(webhook_url = %url, error = %err, "failed to deliver outbound EventSink webhook");
        }
    }
}

impl EventSink for LogWebhookSink {
    async fn emit_alert(&self, alert: SpatialAlert) {
        info!(
            alert_id = %alert.alert_id,
            event = %alert.event.as_str(),
            urgency = ?alert.urgency,
            subject_id = %alert.subject_id,
            title = %alert.title,
            spoken_brief = %alert.spoken_brief,
            "proactive spatial alert emitted"
        );
        self.post_envelope(&OutboundEnvelope::Alert { alert }).await;
    }

    async fn withdraw_alert(&self, alert_id: &str, reason: &str) {
        info!(alert_id = %alert_id, reason = %reason, "proactive spatial alert withdrawn");
        self.post_envelope(&OutboundEnvelope::Withdraw {
            alert_id: alert_id.to_string(),
            reason: reason.to_string(),
            ts_unix: Utc::now().timestamp(),
        })
        .await;
    }

    async fn publish_ambient(&self, ctx: AmbientContext) {
        info!(
            motion = ?ctx.motion_state,
            speed_kph = ctx.speed_kph,
            road = ?ctx.current_road,
            locality = ?ctx.locality,
            dest = ?ctx.destination_label,
            rain = ctx.rain_hazard_active,
            "ambient context published"
        );
        self.post_envelope(&OutboundEnvelope::Ambient {
            context: Box::new(ctx),
        })
            .await;
    }
}

/// Composite sink combining tracing/webhook delivery, an in-memory ring buffer,
/// and an optional `agent_link` + `board.sock` sink.
pub struct CompositeSink {
    buffer: Arc<EventBufferSink>,
    log_webhook: LogWebhookSink,
    agent: Option<Arc<crate::agent_sink::AgentEventSink>>,
    observer: Option<Arc<dyn EventObserver>>,
}

/// Synchronous in-process tap on every alert / withdrawal / ambient update.
/// Used by the workbench API to mirror what the agent would receive on `agent.sock` and `board.sock`
/// without needing Unix sockets (e.g. inside a single Docker container on Render).
pub trait EventObserver: Send + Sync + 'static {
    fn on_alert(&self, alert: &SpatialAlert);
    fn on_withdraw(&self, alert_id: &str, reason: &str);
    fn on_ambient(&self, ctx: &AmbientContext);
}

impl CompositeSink {
    pub fn new(buffer: Arc<EventBufferSink>, webhook_url: Option<String>) -> Self {
        Self {
            buffer,
            log_webhook: LogWebhookSink::new(webhook_url),
            agent: None,
            observer: None,
        }
    }

    /// Attaches an in-process observer that sees every alert, withdrawal and ambient update.
    pub fn with_observer(mut self, observer: Arc<dyn EventObserver>) -> Self {
        self.observer = Some(observer);
        self
    }

    pub fn with_agent(
        buffer: Arc<EventBufferSink>,
        webhook_url: Option<String>,
        agent: Option<Arc<crate::agent_sink::AgentEventSink>>,
    ) -> Self {
        Self {
            buffer,
            log_webhook: LogWebhookSink::new(webhook_url),
            agent,
            observer: None,
        }
    }

    /// A sink for one browser session: its own event buffer and observer, the same webhook,
    /// and no socket (that belongs to the single local device).
    pub fn for_session(&self, observer: Arc<dyn EventObserver>) -> Self {
        Self::new(
            Arc::new(EventBufferSink::new(self.buffer.capacity)),
            self.log_webhook.webhook_url.clone(),
        )
        .with_observer(observer)
    }

    pub fn buffer(&self) -> Arc<EventBufferSink> {
        Arc::clone(&self.buffer)
    }

    pub fn agent(&self) -> Option<Arc<crate::agent_sink::AgentEventSink>> {
        self.agent.as_ref().map(Arc::clone)
    }
}

impl EventSink for CompositeSink {
    async fn emit_alert(&self, alert: SpatialAlert) {
        self.buffer.emit_alert(alert.clone()).await;
        if let Some(ref obs) = self.observer {
            obs.on_alert(&alert);
        }
        if let Some(ref agent) = self.agent {
            agent.emit_alert(alert.clone()).await;
        }
        self.log_webhook.emit_alert(alert).await;
    }

    async fn withdraw_alert(&self, alert_id: &str, reason: &str) {
        self.buffer.withdraw_alert(alert_id, reason).await;
        if let Some(ref obs) = self.observer {
            obs.on_withdraw(alert_id, reason);
        }
        if let Some(ref agent) = self.agent {
            agent.withdraw_alert(alert_id, reason).await;
        }
        self.log_webhook.withdraw_alert(alert_id, reason).await;
    }

    async fn publish_ambient(&self, ctx: AmbientContext) {
        self.buffer.publish_ambient(ctx.clone()).await;
        if let Some(ref obs) = self.observer {
            obs.on_ambient(&ctx);
        }
        if let Some(ref agent) = self.agent {
            agent.publish_ambient(ctx.clone()).await;
        }
        self.log_webhook.publish_ambient(ctx).await;
    }
}
