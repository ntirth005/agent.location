use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use chrono::Utc;
use serde_json::Value;
use tokio::sync::Mutex;
use tracing::warn;

use crate::config::GeocodingConfig;
use crate::feeds::{GeocodedPlace, GeocoderProvider};
use crate::memory::MemoryStore;
use crate::types::GeocodeCacheEntry;

/// Default offline geocoder (returns `Ok(None)` with zero network calls).
#[derive(Debug, Clone, Default)]
pub struct NoopGeocoder;

impl GeocoderProvider for NoopGeocoder {
    async fn geocode(
        &self,
        _query: &str,
        _bias: Option<(f64, f64)>,
    ) -> Result<Option<GeocodedPlace>> {
        Ok(None)
    }
}

/// Deterministic test geocoder mapping lowercase query strings to coordinates.
#[derive(Debug, Clone, Default)]
pub struct StaticGeocoder {
    entries: HashMap<String, GeocodedPlace>,
}

impl StaticGeocoder {
    pub fn new(items: Vec<(String, GeocodedPlace)>) -> Self {
        let mut entries = HashMap::new();
        for (q, place) in items {
            entries.insert(q.trim().to_lowercase(), place);
        }
        Self { entries }
    }
}

impl GeocoderProvider for StaticGeocoder {
    async fn geocode(
        &self,
        query: &str,
        _bias: Option<(f64, f64)>,
    ) -> Result<Option<GeocodedPlace>> {
        Ok(self.entries.get(&query.trim().to_lowercase()).cloned())
    }
}

/// Photon geocoder (`https://photon.komoot.io/api` with optional location bias).
#[derive(Clone)]
pub struct PhotonGeocoder {
    endpoint_url: String,
    http: reqwest::Client,
}

impl PhotonGeocoder {
    pub fn new(endpoint_url: String, user_agent: String, timeout_ms: u64) -> Self {
        let endpoint = if endpoint_url.trim().is_empty() {
            "https://photon.komoot.io/api".to_string()
        } else {
            endpoint_url.trim_end_matches('/').to_string()
        };
        let http = reqwest::Client::builder()
            .user_agent(user_agent)
            .timeout(Duration::from_millis(timeout_ms.clamp(250, 5000)))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            endpoint_url: endpoint,
            http,
        }
    }
}

impl GeocoderProvider for PhotonGeocoder {
    async fn geocode(
        &self,
        query: &str,
        bias: Option<(f64, f64)>,
    ) -> Result<Option<GeocodedPlace>> {
        let mut params = vec![("q", query.to_string()), ("limit", "1".to_string())];
        if let Some((lat, lon)) = bias {
            params.push(("lat", format!("{lat:.5}")));
            params.push(("lon", format!("{lon:.5}")));
        }

        let resp = self.http.get(&self.endpoint_url).query(&params).send().await?;
        if !resp.status().is_success() {
            anyhow::bail!("Photon geocoder HTTP {}", resp.status());
        }
        let val: Value = resp.json().await?;
        let Some(feat) = val
            .get("features")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
        else {
            return Ok(None);
        };

        let coords = feat
            .get("geometry")
            .and_then(|g| g.get("coordinates"))
            .and_then(Value::as_array);
        let (Some(lon), Some(lat)) = (
            coords.and_then(|c| c.first()).and_then(Value::as_f64),
            coords.and_then(|c| c.get(1)).and_then(Value::as_f64),
        ) else {
            return Ok(None);
        };

        let props = feat.get("properties");
        let name = props.and_then(|p| p.get("name")).and_then(Value::as_str);
        let street = props.and_then(|p| p.get("street")).and_then(Value::as_str);
        let district = props
            .and_then(|p| p.get("district"))
            .or_else(|| props.and_then(|p| p.get("locality")))
            .or_else(|| props.and_then(|p| p.get("city")))
            .and_then(Value::as_str);

        let parts: Vec<&str> = [name, street, district].into_iter().flatten().collect();
        let display_name = if parts.is_empty() {
            query.trim().to_string()
        } else {
            parts.join(", ")
        };

        Ok(Some(GeocodedPlace {
            display_name,
            locality: district.map(ToString::to_string),
            lat,
            lon,
        }))
    }
}

/// Nominatim geocoder enforcing OSM Foundation's 1 req/s rate limit and custom `User-Agent`.
#[derive(Clone)]
pub struct NominatimGeocoder {
    endpoint_url: String,
    http: reqwest::Client,
    last_request: Arc<Mutex<Option<Instant>>>,
}

impl NominatimGeocoder {
    pub fn new(endpoint_url: String, user_agent: String, timeout_ms: u64) -> Self {
        let endpoint = if endpoint_url.trim().is_empty() {
            "https://nominatim.openstreetmap.org/search".to_string()
        } else {
            endpoint_url.trim_end_matches('/').to_string()
        };
        let ua = if user_agent.trim().is_empty() {
            "locationd/0.1 (local-personal-assistant)".to_string()
        } else {
            user_agent
        };
        let http = reqwest::Client::builder()
            .user_agent(ua)
            .timeout(Duration::from_millis(timeout_ms.clamp(250, 5000)))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            endpoint_url: endpoint,
            http,
            last_request: Arc::new(Mutex::new(None)),
        }
    }
}

impl GeocoderProvider for NominatimGeocoder {
    async fn geocode(
        &self,
        query: &str,
        _bias: Option<(f64, f64)>,
    ) -> Result<Option<GeocodedPlace>> {
        // Hard 1 req/s rate limit per Nominatim usage policy.
        {
            let mut guard = self.last_request.lock().await;
            if let Some(prev) = *guard {
                let elapsed = prev.elapsed();
                if elapsed < Duration::from_secs(1) {
                    tokio::time::sleep(Duration::from_secs(1) - elapsed).await;
                }
            }
            *guard = Some(Instant::now());
        }

        let resp = self
            .http
            .get(&self.endpoint_url)
            .query(&[
                ("format", "jsonv2"),
                ("addressdetails", "1"),
                ("limit", "1"),
                ("q", query),
            ])
            .send()
            .await?;

        if !resp.status().is_success() {
            anyhow::bail!("Nominatim geocoder HTTP {}", resp.status());
        }

        let val: Value = resp.json().await?;
        let Some(first) = val.as_array().and_then(|arr| arr.first()) else {
            return Ok(None);
        };

        let lat: f64 = first
            .get("lat")
            .and_then(Value::as_str)
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| anyhow::anyhow!("missing Nominatim lat"))?;
        let lon: f64 = first
            .get("lon")
            .and_then(Value::as_str)
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| anyhow::anyhow!("missing Nominatim lon"))?;

        let display_name = first
            .get("display_name")
            .and_then(Value::as_str)
            .unwrap_or(query)
            .to_string();
        let addr = first.get("address");
        let locality = addr
            .and_then(|a| {
                a.get("suburb")
                    .or_else(|| a.get("neighbourhood"))
                    .or_else(|| a.get("city_district"))
                    .or_else(|| a.get("city"))
            })
            .and_then(Value::as_str)
            .map(ToString::to_string);

        Ok(Some(GeocodedPlace {
            display_name,
            locality,
            lat,
            lon,
        }))
    }
}

#[derive(Clone)]
pub enum AnyGeocoderProvider {
    Noop(NoopGeocoder),
    Photon(PhotonGeocoder),
    Nominatim(NominatimGeocoder),
    Static(StaticGeocoder),
}

impl AnyGeocoderProvider {
    pub fn is_noop(&self) -> bool {
        matches!(self, AnyGeocoderProvider::Noop(_))
    }
}

impl GeocoderProvider for AnyGeocoderProvider {
    async fn geocode(
        &self,
        query: &str,
        bias: Option<(f64, f64)>,
    ) -> Result<Option<GeocodedPlace>> {
        match self {
            AnyGeocoderProvider::Noop(p) => p.geocode(query, bias).await,
            AnyGeocoderProvider::Photon(p) => p.geocode(query, bias).await,
            AnyGeocoderProvider::Nominatim(p) => p.geocode(query, bias).await,
            AnyGeocoderProvider::Static(p) => p.geocode(query, bias).await,
        }
    }
}

/// Cached lazy geocoder checking SQLite `geocode_cache` (30-day TTL) before calling external providers.
pub struct CachedGeocoderService {
    provider: AnyGeocoderProvider,
    cache_ttl_s: i64,
    timeout_ms: u64,
}

impl CachedGeocoderService {
    pub fn from_config(cfg: &GeocodingConfig) -> Self {
        let provider = match cfg.provider.trim().to_lowercase().as_str() {
            "photon" => AnyGeocoderProvider::Photon(PhotonGeocoder::new(
                cfg.endpoint_url.clone(),
                cfg.user_agent.clone(),
                cfg.request_timeout_ms,
            )),
            "nominatim" => AnyGeocoderProvider::Nominatim(NominatimGeocoder::new(
                cfg.endpoint_url.clone(),
                cfg.user_agent.clone(),
                cfg.request_timeout_ms,
            )),
            _ => AnyGeocoderProvider::Noop(NoopGeocoder),
        };
        Self::new(provider, cfg.cache_ttl_days, cfg.request_timeout_ms)
    }

    pub fn new(provider: AnyGeocoderProvider, cache_ttl_days: i64, timeout_ms: u64) -> Self {
        Self {
            provider,
            cache_ttl_s: cache_ttl_days.max(1) * 86_400,
            timeout_ms: timeout_ms.clamp(200, 2000),
        }
    }

    /// Resolve a street address via `geocode_cache` first, then external provider under a 2 s timeout.
    pub async fn resolve(
        &self,
        memory: &MemoryStore,
        query: &str,
        bias: Option<(f64, f64)>,
        allow_web_lookup: bool,
    ) -> Option<GeocodedPlace> {
        let now_unix = Utc::now().timestamp();

        // 1. SQLite 30-day cache check works even offline!
        if let Ok(Some(cached)) = memory.get_geocode_cache(query, now_unix).await {
            return Some(GeocodedPlace {
                display_name: cached.display_name,
                locality: cached.locality,
                lat: cached.lat,
                lon: cached.lon,
            });
        }

        if !allow_web_lookup || self.provider.is_noop() {
            return None;
        }

        // 2. External geocoder with hard 2,000 ms timeout.
        let res = tokio::time::timeout(
            Duration::from_millis(self.timeout_ms),
            self.provider.geocode(query, bias),
        )
        .await;

        match res {
            Ok(Ok(Some(place))) => {
                let entry = GeocodeCacheEntry {
                    query_norm: query.trim().to_lowercase(),
                    display_name: place.display_name.clone(),
                    locality: place.locality.clone(),
                    lat: place.lat,
                    lon: place.lon,
                    fetched_at: now_unix,
                    expires_at: now_unix + self.cache_ttl_s,
                };
                let _ = memory.put_geocode_cache(entry).await;
                Some(place)
            }
            Ok(Ok(None)) => None,
            Ok(Err(err)) => {
                warn!(query = %query, error = %err, "external geocoder failed");
                None
            }
            Err(_) => {
                warn!(query = %query, timeout_ms = self.timeout_ms, "external geocoder timed out");
                None
            }
        }
    }
}
