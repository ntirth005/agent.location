//! Access control for `/api/*`: the shared bearer token, plus a rate limit on chat (each chat
//! turn spends Gemini quota).

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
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

const DAY: Duration = Duration::from_secs(24 * 60 * 60);
/// Chat messages this visitor has left today, as "7/10". The page shows it; the token has no limit
/// and gets no such header.
const CHAT_LEFT: &str = "x-chat-left";

/// Daily chat allowance for people without the access token: per address, and for all together.
/// Kept in memory, so a restart starts everyone afresh.
pub struct VisitorLimiter {
    per_visitor: usize,
    total: usize,
    used: Mutex<HashMap<String, (Instant, usize)>>, // first message of the day, count
}

impl VisitorLimiter {
    pub fn new(per_visitor: usize, total: usize) -> Self {
        Self { per_visitor, total, used: Mutex::default() }
    }

    /// Messages left for `visitor`; `spend` uses one up (`None` when there is none to use).
    fn left(&self, visitor: &str, now: Instant, spend: bool) -> Option<usize> {
        let mut used = self.used.lock().unwrap_or_else(|e| e.into_inner());
        used.retain(|_, (since, _)| now.duration_since(*since) < DAY);
        let everyone: usize = used.values().map(|(_, n)| n).sum();
        let own = used.get(visitor).map_or(0, |(_, n)| *n);
        let left = self.per_visitor.saturating_sub(own).min(self.total.saturating_sub(everyone));
        if !spend {
            return Some(left);
        }
        if left == 0 {
            return None;
        }
        used.entry(visitor.to_string()).or_insert((now, 0)).1 += 1;
        Some(left - 1)
    }
}

/// The caller's address from the header the host's proxy sets. Without it, all share one allowance:
/// too strict rather than open. IPv6 callers count per /64, since each home has a whole one.
fn visitor(headers: &HeaderMap, ip_header: &str) -> String {
    let ip = (!ip_header.is_empty())
        .then(|| headers.get(ip_header)?.to_str().ok()?.trim().parse::<std::net::IpAddr>().ok())
        .flatten();
    match ip {
        Some(std::net::IpAddr::V6(v6)) if v6.to_ipv4_mapped().is_none() => {
            let s = v6.segments();
            format!("{:x}:{:x}:{:x}:{:x}", s[0], s[1], s[2], s[3])
        }
        Some(ip) => ip.to_canonical().to_string(),
        None => "unknown".to_string(),
    }
}

pub struct ApiGuard {
    pub visitors: VisitorLimiter,
    pub ip_header: String,
    /// No token needed; the chat limit still applies.
    pub public: bool,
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
    if !authorized && !guard.public {
        return reject(StatusCode::UNAUTHORIZED, "missing or invalid access token");
    }
    let is_chat = req.uri().path().ends_with("/chat");
    let mut left = None;
    if !authorized {
        let who = visitor(req.headers(), &guard.ip_header);
        left = guard.visitors.left(&who, Instant::now(), is_chat);
        if left.is_none() {
            return reject(
                StatusCode::TOO_MANY_REQUESTS,
                "You have used today's free chat messages. The map still works; chat opens again tomorrow.",
            );
        }
    }
    if is_chat && !guard.chat.allow(Instant::now()) {
        return reject(StatusCode::TOO_MANY_REQUESTS, "too many chat messages; wait a minute");
    }
    let mut res = next.run(req).await;
    if let Some(left) = left {
        let text = format!("{left}/{}", guard.visitors.per_visitor);
        if let Ok(value) = HeaderValue::from_str(&text) {
            res.headers_mut().insert(CHAT_LEFT, value);
        }
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visitors_have_their_own_allowance_and_a_shared_total() {
        let limiter = VisitorLimiter::new(2, 3);
        let t0 = Instant::now();
        assert_eq!(limiter.left("a", t0, false), Some(2));
        assert_eq!(limiter.left("a", t0, true), Some(1));
        assert_eq!(limiter.left("a", t0, true), Some(0));
        assert_eq!(limiter.left("a", t0, true), None);
        assert_eq!(limiter.left("b", t0, true), Some(0), "the shared total is used up");
        assert_eq!(limiter.left("c", t0, true), None);
        assert_eq!(limiter.left("a", t0 + DAY, true), Some(1), "a new day");
    }

    #[test]
    fn visitors_are_told_apart_by_the_proxy_header_only() {
        let who = |value: &str| {
            let mut h = HeaderMap::new();
            h.insert("x-real", HeaderValue::from_str(value).unwrap());
            visitor(&h, "x-real")
        };
        assert_eq!(who("203.0.113.7"), "203.0.113.7");
        assert_eq!(who("2001:db8:1:2:3::4"), who("2001:db8:1:2:ffff::9"));
        assert_eq!(who("not an address"), "unknown");
        assert_eq!(visitor(&HeaderMap::new(), "x-real"), "unknown");
    }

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
