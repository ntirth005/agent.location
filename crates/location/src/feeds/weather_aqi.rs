use std::collections::HashMap;
use std::sync::RwLock;
use std::time::Duration;

use anyhow::Result;
use chrono::Utc;
use h3o::{LatLng, Resolution};
use serde_json::Value;
use tracing::warn;

use crate::config::FeedsConfig;
use crate::feeds::{AqiSnapshot, WeatherAqiProvider, WeatherSnapshot};
use crate::memory::cell_to_i64;

const WEATHER_CACHE_TTL_S: i64 = 900; // 15 minutes per H3 Res 6 cell
const AQI_CACHE_TTL_S: i64 = 1800; // 30 minutes per H3 Res 7 cell

/// Disabled weather/AQI provider returning dry/clean defaults with zero network calls.
#[derive(Debug, Clone, Default)]
pub struct NoopWeatherAqiProvider;

impl WeatherAqiProvider for NoopWeatherAqiProvider {
    async fn fetch_weather(&self, _lat: f64, _lon: f64) -> Result<WeatherSnapshot> {
        Ok(WeatherSnapshot {
            rain_mm_hr: 0.0,
            fetched_at: Utc::now().timestamp(),
            ..WeatherSnapshot::default()
        })
    }

    async fn fetch_aqi(&self, _lat: f64, _lon: f64) -> Result<AqiSnapshot> {
        Ok(AqiSnapshot {
            fetched_at: Utc::now().timestamp(),
            ..AqiSnapshot::default()
        })
    }
}

/// Deterministic weather/AQI test provider (supports simulating monsoon rain or spatially varying PM2.5 plumes).
#[derive(Debug, Clone)]
pub struct StaticWeatherAqiProvider {
    weather: WeatherSnapshot,
    aqi: AqiSnapshot,
    /// Optional spatial PM2.5 overrides: `(lat, lon, radius_m, pm2_5)`.
    aqi_zones: Vec<(f64, f64, f64, f64)>,
}

impl StaticWeatherAqiProvider {
    pub fn new(rain_mm_hr: f64, pm2_5: f64) -> Self {
        Self {
            weather: WeatherSnapshot {
                rain_mm_hr,
                precipitation_mm_hr: rain_mm_hr,
                ..WeatherSnapshot::default()
            },
            aqi: AqiSnapshot {
                pm2_5,
                pm10: pm2_5 * 1.4,
                nitrogen_dioxide: 20.0,
                ozone: 40.0,
                european_aqi: pm2_5 * 2.0,
                fetched_at: 0,
            },
            aqi_zones: Vec::new(),
        }
    }

    pub fn with_aqi_zones(mut self, zones: Vec<(f64, f64, f64, f64)>) -> Self {
        self.aqi_zones = zones;
        self
    }
}

impl WeatherAqiProvider for StaticWeatherAqiProvider {
    async fn fetch_weather(&self, _lat: f64, _lon: f64) -> Result<WeatherSnapshot> {
        let mut w = self.weather;
        w.fetched_at = Utc::now().timestamp();
        Ok(w)
    }

    async fn fetch_aqi(&self, lat: f64, lon: f64) -> Result<AqiSnapshot> {
        let mut a = self.aqi;
        for &(zlat, zlon, radius_m, pm2_5) in &self.aqi_zones {
            if crate::types::haversine_m(lat, lon, zlat, zlon) <= radius_m {
                a.pm2_5 = pm2_5;
                a.pm10 = pm2_5 * 1.4;
                a.european_aqi = pm2_5 * 2.0;
                break;
            }
        }
        a.fetched_at = Utc::now().timestamp();
        Ok(a)
    }
}

/// Keyless Open-Meteo Forecast & Air Quality client.
#[derive(Clone)]
pub struct OpenMeteoProvider {
    forecast_base_url: String,
    aqi_base_url: String,
    http: reqwest::Client,
}

impl Default for OpenMeteoProvider {
    fn default() -> Self {
        Self::new(
            "https://api.open-meteo.com/v1/forecast",
            "https://air-quality-api.open-meteo.com/v1/air-quality",
        )
    }
}

impl OpenMeteoProvider {
    pub fn new(forecast_base_url: impl Into<String>, aqi_base_url: impl Into<String>) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_millis(2000))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            forecast_base_url: forecast_base_url.into().trim_end_matches('/').to_string(),
            aqi_base_url: aqi_base_url.into().trim_end_matches('/').to_string(),
            http,
        }
    }
}

impl WeatherAqiProvider for OpenMeteoProvider {
    async fn fetch_weather(&self, lat: f64, lon: f64) -> Result<WeatherSnapshot> {
        let url = format!(
            "{}?latitude={lat:.4}&longitude={lon:.4}&current=precipitation,rain,temperature_2m&hourly=precipitation&forecast_hours=3&timezone=auto",
            self.forecast_base_url
        );
        let resp = self.http.get(&url).send().await?;
        if !resp.status().is_success() {
            anyhow::bail!("Open-Meteo forecast HTTP {}", resp.status());
        }
        let val: Value = resp.json().await?;
        if let Some(offset_s) = val.get("utc_offset_seconds").and_then(Value::as_i64) {
            crate::clock::learn(lat, lon, offset_s);
        }
        let current = val.get("current");
        let number = |k: &str| current.and_then(|c| c.get(k)).and_then(Value::as_f64);
        // "current" amounts are totals over `interval` seconds (15 min), not hourly rates.
        let per_hour = 3600.0 / number("interval").filter(|s| *s > 0.0).unwrap_or(3600.0);
        let rain_mm_hr = number("rain").unwrap_or(0.0) * per_hour;
        let precipitation_mm_hr = number("precipitation").map_or(rain_mm_hr, |v| v * per_hour);
        let rain_next_3h_mm = val
            .pointer("/hourly/precipitation")
            .and_then(Value::as_array)
            .map(|hours| hours.iter().filter_map(Value::as_f64).sum());

        Ok(WeatherSnapshot {
            rain_mm_hr,
            precipitation_mm_hr,
            temperature_c: number("temperature_2m"),
            rain_next_3h_mm,
            fetched_at: Utc::now().timestamp(),
        })
    }

    async fn fetch_aqi(&self, lat: f64, lon: f64) -> Result<AqiSnapshot> {
        let url = format!(
            "{}?latitude={lat:.4}&longitude={lon:.4}&current=pm2_5,pm10,nitrogen_dioxide,ozone,european_aqi",
            self.aqi_base_url
        );
        let resp = self.http.get(&url).send().await?;
        if !resp.status().is_success() {
            anyhow::bail!("Open-Meteo air quality HTTP {}", resp.status());
        }
        let val: Value = resp.json().await?;
        let current = val.get("current");

        Ok(AqiSnapshot {
            pm2_5: current
                .and_then(|c| c.get("pm2_5"))
                .and_then(Value::as_f64)
                .unwrap_or(0.0),
            pm10: current
                .and_then(|c| c.get("pm10"))
                .and_then(Value::as_f64)
                .unwrap_or(0.0),
            nitrogen_dioxide: current
                .and_then(|c| c.get("nitrogen_dioxide"))
                .and_then(Value::as_f64)
                .unwrap_or(0.0),
            ozone: current
                .and_then(|c| c.get("ozone"))
                .and_then(Value::as_f64)
                .unwrap_or(0.0),
            european_aqi: current
                .and_then(|c| c.get("european_aqi"))
                .and_then(Value::as_f64)
                .unwrap_or(0.0),
            fetched_at: Utc::now().timestamp(),
        })
    }
}

#[derive(Clone)]
pub enum AnyWeatherAqiProvider {
    Noop(NoopWeatherAqiProvider),
    OpenMeteo(OpenMeteoProvider),
    Static(StaticWeatherAqiProvider),
}

impl AnyWeatherAqiProvider {
    pub fn is_noop(&self) -> bool {
        matches!(self, AnyWeatherAqiProvider::Noop(_))
    }
}

impl WeatherAqiProvider for AnyWeatherAqiProvider {
    async fn fetch_weather(&self, lat: f64, lon: f64) -> Result<WeatherSnapshot> {
        match self {
            AnyWeatherAqiProvider::Noop(p) => p.fetch_weather(lat, lon).await,
            AnyWeatherAqiProvider::OpenMeteo(p) => p.fetch_weather(lat, lon).await,
            AnyWeatherAqiProvider::Static(p) => p.fetch_weather(lat, lon).await,
        }
    }

    async fn fetch_aqi(&self, lat: f64, lon: f64) -> Result<AqiSnapshot> {
        match self {
            AnyWeatherAqiProvider::Noop(p) => p.fetch_aqi(lat, lon).await,
            AnyWeatherAqiProvider::OpenMeteo(p) => p.fetch_aqi(lat, lon).await,
            AnyWeatherAqiProvider::Static(p) => p.fetch_aqi(lat, lon).await,
        }
    }
}

const NEGATIVE_BACKOFF_S: i64 = 60;

#[derive(Debug, Clone, Copy)]
struct TimedCacheEntry<T> {
    value: Option<T>,
    fetched_at: i64,
}

impl<T: Copy> TimedCacheEntry<T> {
    fn is_fresh(&self, now: i64, positive_ttl_s: i64) -> bool {
        let ttl = if self.value.is_some() {
            positive_ttl_s
        } else {
            NEGATIVE_BACKOFF_S
        };
        (now - self.fetched_at) < ttl
    }
}

/// Cached Open-Meteo Weather (15-min H3 Res 6) and Air Quality (30-min H3 Res 7) service.
pub struct CachedWeatherAqiService {
    provider: AnyWeatherAqiProvider,
    rain_flood_threshold_mm_hr: f64,
    weather_cache: RwLock<HashMap<i64, TimedCacheEntry<WeatherSnapshot>>>,
    aqi_cache: RwLock<HashMap<i64, TimedCacheEntry<AqiSnapshot>>>,
}

impl CachedWeatherAqiService {
    pub fn from_config(cfg: &FeedsConfig) -> Self {
        let provider = if cfg.weather_aqi_enabled {
            AnyWeatherAqiProvider::OpenMeteo(OpenMeteoProvider::default())
        } else {
            AnyWeatherAqiProvider::Noop(NoopWeatherAqiProvider)
        };
        Self::new(provider, cfg.rain_flood_threshold_mm_hr)
    }

    pub fn new(provider: AnyWeatherAqiProvider, rain_flood_threshold_mm_hr: f64) -> Self {
        Self {
            provider,
            rain_flood_threshold_mm_hr,
            weather_cache: RwLock::new(HashMap::new()),
            aqi_cache: RwLock::new(HashMap::new()),
        }
    }

    pub fn is_enabled(&self) -> bool {
        !self.provider.is_noop()
    }

    pub async fn get_weather(&self, lat: f64, lon: f64) -> Option<WeatherSnapshot> {
        if self.provider.is_noop() {
            return None;
        }
        let ll = LatLng::new(lat, lon).ok()?;
        let cell = ll.to_cell(Resolution::Six);
        let key = cell_to_i64(cell);
        let now = Utc::now().timestamp();

        if let Ok(guard) = self.weather_cache.read()
            && let Some(entry) = guard.get(&key)
            && entry.is_fresh(now, WEATHER_CACHE_TTL_S)
        {
            return entry.value;
        }

        let center = LatLng::from(cell);
        match self.provider.fetch_weather(center.lat(), center.lng()).await {
            Ok(snap) => {
                self.insert_weather_entry(
                    key,
                    TimedCacheEntry {
                        value: Some(snap),
                        fetched_at: now,
                    },
                    now,
                );
                Some(snap)
            }
            Err(err) => {
                warn!(error = %err, "weather fetch failed; applying short negative backoff");
                self.insert_weather_entry(
                    key,
                    TimedCacheEntry {
                        value: None,
                        fetched_at: now,
                    },
                    now,
                );
                None
            }
        }
    }

    fn insert_weather_entry(
        &self,
        key: i64,
        entry: TimedCacheEntry<WeatherSnapshot>,
        now: i64,
    ) {
        if let Ok(mut guard) = self.weather_cache.write() {
            if guard.len() >= 128 {
                guard.retain(|_, v| v.is_fresh(now, WEATHER_CACHE_TTL_S));
                if guard.len() >= 128 {
                    let mut by_age: Vec<(i64, i64)> =
                        guard.iter().map(|(&k, v)| (k, v.fetched_at)).collect();
                    by_age.sort_by_key(|&(_, ts)| ts);
                    for (old_k, _) in by_age.into_iter().take(32) {
                        guard.remove(&old_k);
                    }
                }
            }
            guard.insert(key, entry);
        }
    }

    pub async fn is_rain_hazard(&self, lat: f64, lon: f64) -> Option<bool> {
        let snap = self.get_weather(lat, lon).await?;
        let intensity = snap.rain_mm_hr.max(snap.precipitation_mm_hr);
        Some(intensity >= self.rain_flood_threshold_mm_hr)
    }

    pub async fn get_aqi(&self, lat: f64, lon: f64) -> Option<AqiSnapshot> {
        if self.provider.is_noop() {
            return None;
        }
        let ll = LatLng::new(lat, lon).ok()?;
        let cell = ll.to_cell(Resolution::Seven);
        let key = cell_to_i64(cell);
        let now = Utc::now().timestamp();

        if let Ok(guard) = self.aqi_cache.read()
            && let Some(entry) = guard.get(&key)
            && entry.is_fresh(now, AQI_CACHE_TTL_S)
        {
            return entry.value;
        }

        let center = LatLng::from(cell);
        match self.provider.fetch_aqi(center.lat(), center.lng()).await {
            Ok(snap) => {
                self.insert_aqi_entry(
                    key,
                    TimedCacheEntry {
                        value: Some(snap),
                        fetched_at: now,
                    },
                    now,
                );
                Some(snap)
            }
            Err(err) => {
                warn!(error = %err, "AQI fetch failed; applying short negative backoff");
                self.insert_aqi_entry(
                    key,
                    TimedCacheEntry {
                        value: None,
                        fetched_at: now,
                    },
                    now,
                );
                None
            }
        }
    }

    /// Deduplicate arbitrary `(lat, lon)` points by H3 Resolution 7 cell and fetch all uncached
    /// cells concurrently, returning a map keyed by H3 Resolution 7 `i64` cell index.
    pub async fn get_aqi_batch(&self, points: &[(f64, f64)]) -> HashMap<i64, AqiSnapshot> {
        let mut results = HashMap::new();
        if self.provider.is_noop() || points.is_empty() {
            return results;
        }

        let now = Utc::now().timestamp();
        let mut unique_cells: HashMap<i64, (f64, f64)> = HashMap::new();
        for &(lat, lon) in points {
            if let Ok(ll) = LatLng::new(lat, lon) {
                let cell = ll.to_cell(Resolution::Seven);
                let key = cell_to_i64(cell);
                unique_cells.entry(key).or_insert_with(|| {
                    let center = LatLng::from(cell);
                    (center.lat(), center.lng())
                });
            }
        }

        let mut missing: Vec<(i64, f64, f64)> = Vec::new();
        if let Ok(guard) = self.aqi_cache.read() {
            for (key, (clat, clon)) in unique_cells {
                if let Some(entry) = guard.get(&key)
                    && entry.is_fresh(now, AQI_CACHE_TTL_S)
                {
                    if let Some(snap) = entry.value {
                        results.insert(key, snap);
                    }
                } else {
                    missing.push((key, clat, clon));
                }
            }
        } else {
            missing.extend(
                unique_cells
                    .into_iter()
                    .map(|(k, (la, lo))| (k, la, lo)),
            );
        }

        if missing.is_empty() {
            return results;
        }

        let mut join_set = tokio::task::JoinSet::new();
        for (key, clat, clon) in missing {
            let provider = self.provider.clone();
            join_set.spawn(async move {
                let fetched = provider.fetch_aqi(clat, clon).await;
                (key, fetched)
            });
        }

        while let Some(res) = join_set.join_next().await {
            let Ok((key, fetched)) = res else {
                continue;
            };
            match fetched {
                Ok(snap) => {
                    self.insert_aqi_entry(
                        key,
                        TimedCacheEntry {
                            value: Some(snap),
                            fetched_at: now,
                        },
                        now,
                    );
                    results.insert(key, snap);
                }
                Err(err) => {
                    warn!(error = %err, "batch AQI fetch failed; applying short negative backoff");
                    self.insert_aqi_entry(
                        key,
                        TimedCacheEntry {
                            value: None,
                            fetched_at: now,
                        },
                        now,
                    );
                }
            }
        }

        results
    }

    fn insert_aqi_entry(&self, key: i64, entry: TimedCacheEntry<AqiSnapshot>, now: i64) {
        if let Ok(mut guard) = self.aqi_cache.write() {
            if guard.len() >= 256 {
                guard.retain(|_, v| v.is_fresh(now, AQI_CACHE_TTL_S));
                if guard.len() >= 256 {
                    let mut by_age: Vec<(i64, i64)> =
                        guard.iter().map(|(&k, v)| (k, v.fetched_at)).collect();
                    by_age.sort_by_key(|&(_, ts)| ts);
                    for (old_k, _) in by_age.into_iter().take(64) {
                        guard.remove(&old_k);
                    }
                }
            }
            guard.insert(key, entry);
        }
    }
}
