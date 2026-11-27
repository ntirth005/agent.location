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
            precipitation_mm_hr: 0.0,
            fetched_at: Utc::now().timestamp(),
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
                fetched_at: 0,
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
            "{}?latitude={lat:.4}&longitude={lon:.4}&current=precipitation,rain",
            self.forecast_base_url
        );
        let resp = self.http.get(&url).send().await?;
        if !resp.status().is_success() {
            anyhow::bail!("Open-Meteo forecast HTTP {}", resp.status());
        }
        let val: Value = resp.json().await?;
        let current = val.get("current");
        let rain_mm_hr = current
            .and_then(|c| c.get("rain"))
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let precipitation_mm_hr = current
            .and_then(|c| c.get("precipitation"))
            .and_then(Value::as_f64)
            .unwrap_or(rain_mm_hr);

        Ok(WeatherSnapshot {
            rain_mm_hr,
            precipitation_mm_hr,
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

/// Cached Open-Meteo Weather (15-min H3 Res 6) and Air Quality (30-min H3 Res 7) service.
pub struct CachedWeatherAqiService {
    provider: AnyWeatherAqiProvider,
    rain_flood_threshold_mm_hr: f64,
    weather_cache: RwLock<HashMap<i64, WeatherSnapshot>>,
    aqi_cache: RwLock<HashMap<i64, AqiSnapshot>>,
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
            && let Some(snap) = guard.get(&key)
            && (now - snap.fetched_at) < WEATHER_CACHE_TTL_S
        {
            return Some(*snap);
        }

        let center = LatLng::from(cell);
        match self.provider.fetch_weather(center.lat(), center.lng()).await {
            Ok(snap) => {
                if let Ok(mut guard) = self.weather_cache.write() {
                    if guard.len() > 128 {
                        guard.clear();
                    }
                    guard.insert(key, snap);
                }
                Some(snap)
            }
            Err(err) => {
                warn!(error = %err, "weather fetch failed; degrading gracefully");
                None
            }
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
            && let Some(snap) = guard.get(&key)
            && (now - snap.fetched_at) < AQI_CACHE_TTL_S
        {
            return Some(*snap);
        }

        let center = LatLng::from(cell);
        match self.provider.fetch_aqi(center.lat(), center.lng()).await {
            Ok(snap) => {
                if let Ok(mut guard) = self.aqi_cache.write() {
                    if guard.len() > 256 {
                        guard.clear();
                    }
                    guard.insert(key, snap);
                }
                Some(snap)
            }
            Err(err) => {
                warn!(error = %err, "AQI fetch failed; degrading gracefully");
                None
            }
        }
    }
}
