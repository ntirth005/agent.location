//! Access control for `/api/*`: the shared bearer token, plus a rate limit on chat (each chat
//! turn spends Gemini quota).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde_json::json;
use subtle::ConstantTimeEq;

/// Sliding one-minute window shared by all callers. `per_min = 0` disables the limit.
pub struct RateLimiter {
    per_min: usize,
    hits: Mutex<VecDeque<Instant>>,
}

impl RateLimiter {
    pub fn new(per_min: usize) -> Self {
        Self { per_min, hits: Mutex::new(VecDeque::new()) }
    }

    fn allow(&self, now: Instant) -> bool {
        if self.per_min == 0 {
            return true;
        }
        let mut hits = self.hits.lock().unwrap_or_else(|e| e.into_inner());
        while hits.front().is_some_and(|t| now.duration_since(*t) >= Duration::from_secs(60)) {
            hits.pop_front();
        }
        if hits.len() >= self.per_min {
            return false;
        }
        hits.push_back(now);
        true
    }
}

pub struct ApiGuard {
    pub token: String,
    pub chat: RateLimiter,
}

fn reject(status: StatusCode, msg: &str) -> Response {
    (status, Json(json!({ "ok": false, "error": msg }))).into_response()
}

pub async fn require_token(State(guard): State<Arc<ApiGuard>>, req: Request, next: Next) -> Response {
    let provided = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .unwrap_or("");
    let expected = guard.token.as_bytes();
    let authorized = !expected.is_empty()
        && expected.len() == provided.len()
        && bool::from(expected.ct_eq(provided.as_bytes()));
    if !authorized {
        return reject(StatusCode::UNAUTHORIZED, "missing or invalid access token");
    }
    if req.uri().path().ends_with("/chat") && !guard.chat.allow(Instant::now()) {
        return reject(StatusCode::TOO_MANY_REQUESTS, "too many chat messages; wait a minute");
    }
    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_limit_window_slides() {
        let limiter = RateLimiter::new(2);
        let t0 = Instant::now();
        assert!(limiter.allow(t0));
        assert!(limiter.allow(t0));
        assert!(!limiter.allow(t0 + Duration::from_secs(59)));
        assert!(limiter.allow(t0 + Duration::from_secs(61)));
    }
}
