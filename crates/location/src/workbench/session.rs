//! One [`Workbench`] per browser, so position, route, chat history, alerts and refused roads are
//! not shared. Saved places, avoid rules, watches and geofences live in the database and are.
//!
//! The browser names itself with `X-Session-Id`. That only separates users; access control is
//! still the bearer token. Sessions are held in memory and do not survive a restart.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::FromRequestParts;
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::response::Response;
use tokio::sync::OnceCell;

use super::{Workbench, fail};

const HEADER: &str = "x-session-id";
const MAX_SESSIONS: usize = 20;
const IDLE_LIMIT: Duration = Duration::from_secs(6 * 60 * 60);

struct Entry {
    /// Filled once, however many requests arrive for a new id at the same time.
    cell: Arc<OnceCell<Arc<Workbench>>>,
    used: Instant,
}

pub(super) struct Sessions {
    /// Serves requests that send no id, and is what the others are forked from.
    base: Arc<Workbench>,
    entries: Mutex<HashMap<String, Entry>>,
}

impl Sessions {
    pub(super) fn new(base: Arc<Workbench>) -> Self {
        Self { base, entries: Mutex::new(HashMap::new()) }
    }

    async fn get(&self, id: &str) -> anyhow::Result<Arc<Workbench>> {
        let cell = {
            let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            claim(&mut entries, id, Instant::now())
        };
        cell.get_or_try_init(|| self.base.fork()).await.cloned()
    }
}

/// Marks `id` as just used, first dropping idle sessions and, when full, the oldest one.
fn claim(
    entries: &mut HashMap<String, Entry>,
    id: &str,
    now: Instant,
) -> Arc<OnceCell<Arc<Workbench>>> {
    entries.retain(|_, e| now.saturating_duration_since(e.used) < IDLE_LIMIT);
    if !entries.contains_key(id)
        && entries.len() >= MAX_SESSIONS
        && let Some(oldest) = entries.iter().min_by_key(|(_, e)| e.used).map(|(k, _)| k.clone())
    {
        entries.remove(&oldest);
    }
    let entry = entries
        .entry(id.to_string())
        .or_insert_with(|| Entry { cell: Arc::default(), used: now });
    entry.used = now;
    Arc::clone(&entry.cell)
}

fn valid_id(id: &str) -> bool {
    (8..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Extractor: the caller's own workbench.
pub(super) struct Session(pub Arc<Workbench>);

impl FromRequestParts<Arc<Sessions>> for Session {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        sessions: &Arc<Sessions>,
    ) -> Result<Self, Self::Rejection> {
        let Some(raw) = parts.headers.get(HEADER) else {
            return Ok(Self(Arc::clone(&sessions.base)));
        };
        let id = raw
            .to_str()
            .ok()
            .filter(|id| valid_id(id))
            .ok_or_else(|| fail(StatusCode::BAD_REQUEST, "invalid X-Session-Id"))?;
        sessions
            .get(id)
            .await
            .map(Self)
            .map_err(|err| fail(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_and_surplus_sessions_are_dropped() {
        let mut entries = HashMap::new();
        let t0 = Instant::now();
        for i in 0..MAX_SESSIONS {
            claim(&mut entries, &format!("session-{i}"), t0 + Duration::from_secs(i as u64));
        }
        claim(&mut entries, "session-new", t0 + Duration::from_secs(100));
        assert_eq!(entries.len(), MAX_SESSIONS);
        assert!(!entries.contains_key("session-0"), "the oldest makes room");

        claim(&mut entries, "session-late", t0 + Duration::from_secs(100) + IDLE_LIMIT);
        assert_eq!(entries.len(), 1);
    }
}
