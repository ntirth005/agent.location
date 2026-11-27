use std::collections::HashMap;
use std::time::Duration;

use anyhow::Result;
use chrono::{Datelike, NaiveDateTime, NaiveTime, Utc, Weekday};
use serde_json::{Value, json};
use tracing::warn;

use crate::config::EnrichmentConfig;
use crate::feeds::{EnrichedPoiMeta, WebEnricher};
use crate::memory::{MemoryStore, time_in_hours_window};
use crate::types::{OsmPoi, WebCacheEntry};

/// Default zero-network enricher relying exclusively on local OSM metadata.
#[derive(Debug, Clone, Default)]
pub struct OfflineWebEnricher;

impl WebEnricher for OfflineWebEnricher {
    async fn enrich_poi(
        &self,
        _name: &str,
        _category: &str,
        _lat: f64,
        _lon: f64,
    ) -> Result<EnrichedPoiMeta> {
        Ok(EnrichedPoiMeta {
            summary_json: "{}".to_string(),
            ..EnrichedPoiMeta::default()
        })
    }
}

/// Deterministic test enricher returning pre-configured metadata per POI name (with optional delay).
#[derive(Debug, Clone, Default)]
pub struct StaticWebEnricher {
    by_name: HashMap<String, EnrichedPoiMeta>,
    delay_ms: u64,
}

impl StaticWebEnricher {
    pub fn new(entries: Vec<(String, EnrichedPoiMeta)>, delay_ms: u64) -> Self {
        let mut by_name = HashMap::new();
        for (name, meta) in entries {
            by_name.insert(name.to_lowercase(), meta);
        }
        Self { by_name, delay_ms }
    }
}

impl WebEnricher for StaticWebEnricher {
    async fn enrich_poi(
        &self,
        name: &str,
        _category: &str,
        _lat: f64,
        _lon: f64,
    ) -> Result<EnrichedPoiMeta> {
        if self.delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(self.delay_ms)).await;
        }
        Ok(self
            .by_name
            .get(&name.to_lowercase())
            .cloned()
            .unwrap_or_else(|| EnrichedPoiMeta {
                summary_json: "{}".to_string(),
                ..EnrichedPoiMeta::default()
            }))
    }
}

/// Self-hosted SearXNG JSON metasearch enricher.
#[derive(Clone)]
pub struct SearxngEnricher {
    endpoint_url: String,
    http: reqwest::Client,
}

impl SearxngEnricher {
    pub fn new(endpoint_url: String, timeout_ms: u64) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_millis(timeout_ms.clamp(250, 5000)))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            endpoint_url: endpoint_url.trim_end_matches('/').to_string(),
            http,
        }
    }
}

impl WebEnricher for SearxngEnricher {
    async fn enrich_poi(
        &self,
        name: &str,
        category: &str,
        lat: f64,
        lon: f64,
    ) -> Result<EnrichedPoiMeta> {
        let q = format!("{name} {category} opening hours {lat:.3},{lon:.3}");
        let url = format!("{}/search", self.endpoint_url);
        let resp = self
            .http
            .get(&url)
            .query(&[("format", "json"), ("q", q.as_str())])
            .send()
            .await?;
        if !resp.status().is_success() {
            anyhow::bail!("SearXNG returned HTTP {}", resp.status());
        }
        let val: Value = resp.json().await?;
        let first = val
            .get("results")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first());
        let snippet = first
            .and_then(|r| r.get("content"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let source_url = first
            .and_then(|r| r.get("url"))
            .and_then(Value::as_str)
            .map(ToString::to_string);

        Ok(extract_facts_from_snippet(snippet, source_url))
    }
}

/// Brave Web Search API enricher (`X-Subscription-Token`).
#[derive(Clone)]
pub struct BraveSearchEnricher {
    api_key: String,
    http: reqwest::Client,
}

impl BraveSearchEnricher {
    pub fn new(api_key: String, timeout_ms: u64) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_millis(timeout_ms.clamp(250, 5000)))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self { api_key, http }
    }
}

impl WebEnricher for BraveSearchEnricher {
    async fn enrich_poi(
        &self,
        name: &str,
        category: &str,
        lat: f64,
        lon: f64,
    ) -> Result<EnrichedPoiMeta> {
        let q = format!("{name} {category} opening hours {lat:.3},{lon:.3}");
        let resp = self
            .http
            .get("https://api.search.brave.com/res/v1/web/search")
            .header("X-Subscription-Token", &self.api_key)
            .header("Accept", "application/json")
            .query(&[("q", q.as_str()), ("count", "3")])
            .send()
            .await?;
        if !resp.status().is_success() {
            anyhow::bail!("Brave Search returned HTTP {}", resp.status());
        }
        let val: Value = resp.json().await?;
        let first = val
            .get("web")
            .and_then(|w| w.get("results"))
            .and_then(Value::as_array)
            .and_then(|arr| arr.first());
        let snippet = first
            .and_then(|r| r.get("description"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let source_url = first
            .and_then(|r| r.get("url"))
            .and_then(Value::as_str)
            .map(ToString::to_string);

        Ok(extract_facts_from_snippet(snippet, source_url))
    }
}

/// Gemini Search Grounding enricher using REST `generateContent` with `google_search` tool.
#[derive(Clone)]
pub struct GeminiGroundingEnricher {
    api_key: String,
    endpoint_url: String,
    http: reqwest::Client,
}

impl GeminiGroundingEnricher {
    pub fn new(api_key: String, endpoint_url: String, timeout_ms: u64) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_millis(timeout_ms.clamp(250, 5000)))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let endpoint = if endpoint_url.trim().is_empty() {
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash:generateContent"
                .to_string()
        } else {
            endpoint_url
        };
        Self {
            api_key,
            endpoint_url: endpoint,
            http,
        }
    }
}

impl WebEnricher for GeminiGroundingEnricher {
    async fn enrich_poi(
        &self,
        name: &str,
        category: &str,
        lat: f64,
        lon: f64,
    ) -> Result<EnrichedPoiMeta> {
        let prompt = format!(
            "Return concise opening hours (HH:MM-HH:MM or 24/7) and whether '{name}' ({category} near {lat:.4},{lon:.4}) is permanently closed."
        );
        let body = json!({
            "contents": [{ "parts": [{ "text": prompt }] }],
            "tools": [{ "google_search": {} }]
        });
        let resp = self
            .http
            .post(&self.endpoint_url)
            .header("x-goog-api-key", &self.api_key)
            .json(&body)
            .send()
            .await?;
        if !resp.status().is_success() {
            anyhow::bail!("Gemini grounding returned HTTP {}", resp.status());
        }
        let val: Value = resp.json().await?;
        let text = val
            .get("candidates")
            .and_then(Value::as_array)
            .and_then(|c| c.first())
            .and_then(|c| c.get("content"))
            .and_then(|c| c.get("parts"))
            .and_then(Value::as_array)
            .and_then(|p| p.first())
            .and_then(|p| p.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("");
        Ok(extract_facts_from_snippet(text, None))
    }
}

#[derive(Clone)]
pub enum AnyWebEnricher {
    Offline(OfflineWebEnricher),
    Searxng(SearxngEnricher),
    Brave(BraveSearchEnricher),
    Gemini(GeminiGroundingEnricher),
    Static(StaticWebEnricher),
}

impl AnyWebEnricher {
    pub fn is_offline(&self) -> bool {
        matches!(self, AnyWebEnricher::Offline(_))
    }
}

impl WebEnricher for AnyWebEnricher {
    async fn enrich_poi(
        &self,
        name: &str,
        category: &str,
        lat: f64,
        lon: f64,
    ) -> Result<EnrichedPoiMeta> {
        match self {
            AnyWebEnricher::Offline(e) => e.enrich_poi(name, category, lat, lon).await,
            AnyWebEnricher::Searxng(e) => e.enrich_poi(name, category, lat, lon).await,
            AnyWebEnricher::Brave(e) => e.enrich_poi(name, category, lat, lon).await,
            AnyWebEnricher::Gemini(e) => e.enrich_poi(name, category, lat, lon).await,
            AnyWebEnricher::Static(e) => e.enrich_poi(name, category, lat, lon).await,
        }
    }
}

/// Lazy enrichment service combining SQLite `web_cache` (30-day TTL), OSM `opening_hours`
/// parsing, and hard 2,500 ms external search timeouts.
pub struct LazyWebEnrichmentService {
    provider: AnyWebEnricher,
    cache_ttl_s: i64,
    timeout_ms: u64,
}

impl LazyWebEnrichmentService {
    pub fn from_config(cfg: &EnrichmentConfig) -> Self {
        let key = std::env::var(&cfg.api_key_env)
            .ok()
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty());

        let provider = match cfg.provider.trim().to_lowercase().as_str() {
            "searxng" if !cfg.endpoint_url.trim().is_empty() => AnyWebEnricher::Searxng(
                SearxngEnricher::new(cfg.endpoint_url.clone(), cfg.request_timeout_ms),
            ),
            "brave" => match key {
                Some(k) => {
                    AnyWebEnricher::Brave(BraveSearchEnricher::new(k, cfg.request_timeout_ms))
                }
                None => {
                    warn!(
                        env_var = %cfg.api_key_env,
                        "Brave API key missing; falling back to OfflineWebEnricher"
                    );
                    AnyWebEnricher::Offline(OfflineWebEnricher)
                }
            },
            "gemini_grounding" => match key {
                Some(k) => AnyWebEnricher::Gemini(GeminiGroundingEnricher::new(
                    k,
                    cfg.endpoint_url.clone(),
                    cfg.request_timeout_ms,
                )),
                None => {
                    warn!(
                        env_var = %cfg.api_key_env,
                        "Gemini grounding API key missing; falling back to OfflineWebEnricher"
                    );
                    AnyWebEnricher::Offline(OfflineWebEnricher)
                }
            },
            _ => AnyWebEnricher::Offline(OfflineWebEnricher),
        };

        Self::new(provider, cfg.cache_ttl_days, cfg.request_timeout_ms)
    }

    pub fn new(provider: AnyWebEnricher, cache_ttl_days: i64, timeout_ms: u64) -> Self {
        Self {
            provider,
            cache_ttl_s: cache_ttl_days.max(1) * 86_400,
            timeout_ms: timeout_ms.clamp(100, 2500),
        }
    }

    /// Resolve whether a POI is currently open using `web_cache`, local OSM `opening_hours`,
    /// and (if allowed and configured) lazy web enrichment under a hard timeout.
    pub async fn resolve_open_status(
        &self,
        memory: &MemoryStore,
        poi: &OsmPoi,
        now_local: NaiveDateTime,
        allow_web_lookup: bool,
    ) -> Option<bool> {
        let now_unix = Utc::now().timestamp();

        // 1. Check SQLite `web_cache` (30-day TTL) first.
        if let Ok(Some(cached)) = memory.get_web_cache(&poi.osm_id, now_unix).await {
            if let Ok(summary) = serde_json::from_str::<Value>(&cached.summary_json)
                && let Some(explicit) = summary.get("open_now").and_then(Value::as_bool)
            {
                return Some(explicit);
            }
            if let Some(ref hrs) = cached.open_hours
                && let Some(open) = parse_osm_opening_hours_is_open(hrs, now_local)
            {
                return Some(open);
            }
        }

        // 2. Parse local OSM `opening_hours` tag from `raw_tags_json`.
        let osm_open_hours = serde_json::from_str::<Value>(&poi.raw_tags_json)
            .ok()
            .and_then(|v| {
                v.get("opening_hours")
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
            });
        let osm_open_now = osm_open_hours
            .as_deref()
            .and_then(|hrs| parse_osm_opening_hours_is_open(hrs, now_local));

        if osm_open_now.is_some() || !allow_web_lookup || self.provider.is_offline() {
            return osm_open_now;
        }

        // 3. Lazy external web enrichment with strict timeout (max 2,500 ms).
        let fetch_res = tokio::time::timeout(
            Duration::from_millis(self.timeout_ms),
            self.provider
                .enrich_poi(&poi.name, &poi.category, poi.lat, poi.lon),
        )
        .await;

        match fetch_res {
            Ok(Ok(meta)) => {
                let mut summary_val: Value =
                    serde_json::from_str(&meta.summary_json).unwrap_or_else(|_| json!({}));
                if let Some(open) = meta.open_now
                    && let Some(obj) = summary_val.as_object_mut()
                {
                    obj.insert("open_now".to_string(), Value::Bool(open));
                }
                let entry = WebCacheEntry {
                    osm_id: poi.osm_id.clone(),
                    open_hours: meta.open_hours.clone(),
                    rating: meta.rating,
                    phone: meta.phone.clone(),
                    summary_json: summary_val.to_string(),
                    source_url: meta.source_url.clone(),
                    fetched_at: now_unix,
                    expires_at: now_unix + self.cache_ttl_s,
                };
                let _ = memory.put_web_cache(entry).await;

                meta.open_now.or_else(|| {
                    meta.open_hours
                        .as_deref()
                        .and_then(|h| parse_osm_opening_hours_is_open(h, now_local))
                })
            }
            Ok(Err(err)) => {
                warn!(poi = %poi.name, error = %err, "lazy web enrichment failed; falling back to OSM");
                osm_open_now
            }
            Err(_) => {
                warn!(poi = %poi.name, timeout_ms = self.timeout_ms, "lazy web enrichment timed out");
                osm_open_now
            }
        }
    }
}

fn extract_facts_from_snippet(snippet: &str, source_url: Option<String>) -> EnrichedPoiMeta {
    let lower = snippet.to_lowercase();
    let permanently_closed = lower.contains("permanently closed") || lower.contains("closed down");
    let open_24 = lower.contains("open 24 hours") || lower.contains("24/7");

    let mut open_hours = if open_24 {
        Some("24/7".to_string())
    } else {
        extract_hhmm_range(snippet)
    };
    let open_now = if permanently_closed {
        open_hours = Some("closed".to_string());
        Some(false)
    } else if open_24 {
        Some(true)
    } else {
        None
    };

    EnrichedPoiMeta {
        open_hours,
        open_now,
        rating: None,
        phone: None,
        summary_json: json!({
            "permanently_closed": permanently_closed,
            "snippet": snippet.chars().take(240).collect::<String>()
        })
        .to_string(),
        source_url,
    }
}

fn extract_hhmm_range(text: &str) -> Option<String> {
    for token in text.split_whitespace() {
        let cleaned = token.trim_matches(|c: char| !c.is_ascii_digit() && c != ':' && c != '-');
        if let Some((a, b)) = cleaned.split_once('-')
            && NaiveTime::parse_from_str(a, "%H:%M").is_ok()
            && NaiveTime::parse_from_str(b, "%H:%M").is_ok()
        {
            return Some(format!("{a}-{b}"));
        }
    }
    None
}

/// Parse common OpenStreetMap `opening_hours` strings (e.g., `"24/7"`, `"08:00-22:00"`,
/// `"Mo-Sa 09:00-21:00; Su 10:00-18:00"`, `"closed"`) into `Some(true|false)` at `now`.
pub fn parse_osm_opening_hours_is_open(raw: &str, now: NaiveDateTime) -> Option<bool> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.eq_ignore_ascii_case("24/7") {
        return Some(true);
    }
    if trimmed.eq_ignore_ascii_case("closed") || trimmed.eq_ignore_ascii_case("off") {
        return Some(false);
    }

    let cur_day = now.weekday();
    let cur_time = now.time();
    let mut matched_any_rule = false;
    let mut matched_day_rule = false;

    for rule in trimmed.split(';').map(str::trim).filter(|r| !r.is_empty()) {
        let (days_part, times_part) = split_days_and_times(rule);
        let day_applies = match days_part {
            Some(dp) => weekday_matches_selector(cur_day, dp),
            None => true,
        };
        if !day_applies {
            matched_any_rule = true;
            continue;
        }
        matched_day_rule = true;
        matched_any_rule = true;

        if times_part.eq_ignore_ascii_case("off") || times_part.eq_ignore_ascii_case("closed") {
            return Some(false);
        }
        if times_part.eq_ignore_ascii_case("24/7") {
            return Some(true);
        }

        for span in times_part.split(',').map(str::trim) {
            if time_in_hours_window(cur_time, span) {
                return Some(true);
            }
        }
    }

    if matched_day_rule || matched_any_rule {
        Some(false)
    } else {
        None
    }
}

fn split_days_and_times(rule: &str) -> (Option<&str>, &str) {
    let bytes = rule.as_bytes();
    if let Some(first_digit_idx) = bytes.iter().position(|b| b.is_ascii_digit()) {
        let prefix = rule[..first_digit_idx].trim();
        let rest = rule[first_digit_idx..].trim();
        if prefix.is_empty() {
            (None, rest)
        } else {
            (Some(prefix), rest)
        }
    } else if let Some((left, right)) = rule.rsplit_once(' ') {
        (Some(left.trim()), right.trim())
    } else {
        (None, rule)
    }
}

fn weekday_matches_selector(day: Weekday, selector: &str) -> bool {
    let day_idx = day.num_days_from_monday();
    for part in selector.split(',').map(str::trim) {
        if let Some((start_s, end_s)) = part.split_once('-') {
            if let (Some(s), Some(e)) = (parse_osm_weekday(start_s), parse_osm_weekday(end_s)) {
                if s <= e {
                    if day_idx >= s && day_idx <= e {
                        return true;
                    }
                } else if day_idx >= s || day_idx <= e {
                    return true;
                }
            }
        } else if parse_osm_weekday(part) == Some(day_idx) {
            return true;
        }
    }
    false
}

fn parse_osm_weekday(token: &str) -> Option<u32> {
    match token.trim().to_lowercase().as_str() {
        "mo" | "mon" => Some(0),
        "tu" | "tue" => Some(1),
        "we" | "wed" => Some(2),
        "th" | "thu" => Some(3),
        "fr" | "fri" => Some(4),
        "sa" | "sat" => Some(5),
        "su" | "sun" => Some(6),
        _ => None,
    }
}
