use std::collections::HashSet;
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;

use serde_json::json;
use tracing::{info, warn};

use crate::executor::EngineRuntimeState;
use crate::memory::MemoryStore;
use crate::ports::{EventSink, deterministic_alert_id};
use crate::types::{
    AlertEventType, AlertUrgency, GeofenceRule, SpatialAlert, TelemetryFix, VehicleProfile,
    haversine_m,
};
use crate::valhalla::ValhallaClient;

/// Minimum cooldown between consecutive fires of the same geofence rule (1 hour).
pub const GEOFENCE_COOLDOWN_S: i64 = 3600;

/// Expiry window for pending `GEOFENCE_ACTION` confirmation alerts (5 minutes).
pub const GEOFENCE_ALERT_TTL_S: i64 = 300;

static WEBHOOK_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

fn webhook_client() -> &'static reqwest::Client {
    WEBHOOK_CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_millis(2500))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

/// Evaluate enabled dynamic ETA geofence rules against the current moving GPS fix.
///
/// Emits a `GEOFENCE_ACTION` alert (`requires_action: true`, `expires_at = now + 300`) when
/// `speed_kph >= min_speed_kph`, Valhalla ETA drops to or below `eta_threshold_min`, and the
/// 1-hour rule cooldown has elapsed. Never executes webhooks directly; execution is strictly gated
/// on `LocationEngine::resolve_alert(ResolutionAction::Approved)`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn evaluate_geofences<S: EventSink>(
    memory: &MemoryStore,
    valhalla: &ValhallaClient,
    sink: &Arc<S>,
    runtime: &Arc<RwLock<EngineRuntimeState>>,
    trip_id: &str,
    emitted_alert_ids: &mut HashSet<String>,
    fix: &TelemetryFix,
    vehicle: VehicleProfile,
    fix_ts_s: i64,
) {
    let cached = runtime
        .read()
        .ok()
        .and_then(|rt| rt.cached_geofences.clone());
    let rules = if let Some(list) = cached {
        list
    } else {
        let Ok(loaded) = memory.list_geofences().await else {
            return;
        };
        if let Ok(mut rt) = runtime.write() {
            rt.cached_geofences = Some(loaded.clone());
        }
        loaded
    };
    if rules.is_empty() {
        return;
    }

    let speed_kph = fix.speed_mps.max(0.0) * 3.6;

    // Pre-filter eligible rules before issuing a single batched 1-to-N Valhalla matrix call.
    let mut eligible: Vec<(GeofenceRule, f64)> = Vec::new();
    for rule in rules {
        if !rule.enabled {
            continue;
        }
        if speed_kph < rule.min_speed_kph {
            continue;
        }
        if rule.last_fired_at > 0 && (fix_ts_s - rule.last_fired_at) < GEOFENCE_COOLDOWN_S {
            continue;
        }
        // Skip very distant geofences (> 50 km straight-line) to avoid unnecessary Valhalla calls.
        let dist_m = haversine_m(fix.lat, fix.lon, rule.lat, rule.lon);
        if dist_m > 50_000.0 {
            continue;
        }
        eligible.push((rule, dist_m));
    }

    if eligible.is_empty() {
        return;
    }

    let targets: Vec<(f64, f64)> = eligible.iter().map(|(r, _)| (r.lat, r.lon)).collect();
    let matrix_row = valhalla
        .sources_to_targets(&[(fix.lat, fix.lon)], &targets, vehicle)
        .await
        .ok()
        .and_then(|mut m| m.drain(..).next());

    let fallback_speed_mps = fix.speed_mps.max(5.0);

    for (idx, (rule, dist_m)) in eligible.into_iter().enumerate() {
        let eta_min = matrix_row
            .as_ref()
            .and_then(|row| row.get(idx))
            .and_then(|cell| cell.duration_s)
            .map(|secs| secs / 60.0)
            .unwrap_or_else(|| (dist_m / fallback_speed_mps) / 60.0);

        if eta_min > rule.eta_threshold_min as f64 {
            continue;
        }

        let alert_id = deterministic_alert_id(
            trip_id,
            AlertEventType::GeofenceAction.as_str(),
            &rule.rule_id,
            &rule.webhook_action,
        );
        if !emitted_alert_ids.insert(alert_id.clone()) {
            continue;
        }

        let _ = memory.mark_geofence_fired(&rule.rule_id, fix_ts_s).await;

        let rounded_eta = (eta_min * 10.0).round() / 10.0;
        let alert = SpatialAlert {
            alert_id: alert_id.clone(),
            event: AlertEventType::GeofenceAction,
            urgency: AlertUrgency::TimelyWindow,
            requires_action: true,
            subject_id: rule.rule_id.clone(),
            title: format!("Approaching {}", rule.target_label),
            summary: format!(
                "{:.1} min from {}. Trigger '{}'?",
                rounded_eta, rule.target_label, rule.webhook_action
            ),
            spoken_brief: format!(
                "{:.0} minutes from {}, run {}?",
                rounded_eta.ceil(),
                rule.target_label,
                rule.webhook_action
            ),
            created_at: fix_ts_s,
            expires_at: fix_ts_s + GEOFENCE_ALERT_TTL_S,
            payload: json!({
                "rule_id": rule.rule_id,
                "target_label": rule.target_label,
                "webhook_action": rule.webhook_action,
                "eta_min": rounded_eta,
                "lat": rule.lat,
                "lon": rule.lon
            }),
        };

        if let Ok(mut rt) = runtime.write() {
            if let Some(ref mut cached_rules) = rt.cached_geofences {
                for cached_rule in cached_rules.iter_mut() {
                    if cached_rule.rule_id == rule.rule_id {
                        cached_rule.last_fired_at = fix_ts_s;
                    }
                }
            }
            rt.pending_alerts.insert(alert_id, alert.clone());
        }
        sink.emit_alert(alert).await;
    }
}

/// Execute the configured local automation webhook ONLY after explicit user approval of a
/// `GEOFENCE_ACTION` alert. Returns a human-readable execution outcome.
pub(crate) async fn execute_approved_geofence_webhook(
    configured_webhook_url: &str,
    alert: &SpatialAlert,
) -> String {
    let action_name = alert
        .payload
        .get("webhook_action")
        .and_then(|v| v.as_str())
        .unwrap_or("geofence_action");
    let target_label = alert
        .payload
        .get("target_label")
        .and_then(|v| v.as_str())
        .unwrap_or(&alert.title);

    // Allow either the global configured webhook URL or an explicit loopback URL in webhook_action.
    let endpoint = if action_name.starts_with("http://127.0.0.1")
        || action_name.starts_with("http://localhost")
    {
        Some(action_name.to_string())
    } else if !configured_webhook_url.trim().is_empty() {
        Some(configured_webhook_url.trim().to_string())
    } else {
        None
    };

    let Some(url) = endpoint else {
        info!(
            alert_id = %alert.alert_id,
            action = %action_name,
            "approved geofence action recorded (no webhook URL configured)"
        );
        return format!("Approved geofence action '{action_name}' for {target_label}");
    };

    let body = json!({
        "kind": "geofence_action_approved",
        "alert_id": alert.alert_id,
        "rule_id": alert.subject_id,
        "target_label": target_label,
        "webhook_action": action_name,
        "approved": true,
        "payload": alert.payload
    });

    let client = webhook_client();

    match client.post(&url).json(&body).send().await {
        Ok(resp) if resp.status().is_success() => {
            info!(
                alert_id = %alert.alert_id,
                action = %action_name,
                url = %url,
                "executed approved geofence webhook"
            );
            format!("Executed geofence action '{action_name}' for {target_label}")
        }
        Ok(resp) => {
            warn!(
                alert_id = %alert.alert_id,
                status = %resp.status(),
                "approved geofence webhook returned non-success status"
            );
            format!(
                "Approved geofence action '{action_name}' for {target_label} (webhook HTTP {})",
                resp.status()
            )
        }
        Err(err) => {
            warn!(
                alert_id = %alert.alert_id,
                error = %err,
                "approved geofence webhook request failed"
            );
            format!("Approved geofence action '{action_name}' for {target_label} (webhook unreachable)")
        }
    }
}
