pub mod enricher;
pub mod geocoder;
pub mod traffic;
pub mod weather_aqi;

use serde::{Deserialize, Serialize};

use crate::types::BoundingBox;

pub use enricher::{
    AnyWebEnricher, BraveSearchEnricher, GeminiGroundingEnricher, LazyWebEnrichmentService,
    OfflineWebEnricher, SearxngEnricher, StaticWebEnricher, parse_osm_opening_hours_is_open,
};
pub use geocoder::{
    AnyGeocoderProvider, CachedGeocoderService, NominatimGeocoder, NoopGeocoder, PhotonGeocoder,
    StaticGeocoder,
};
pub use traffic::{
    AnyTrafficProvider, CachedTrafficService, HereProvider, MapplsProvider, NoopTrafficProvider,
    StaticTrafficProvider, TomTomProvider,
};
pub use weather_aqi::{
    AnyWeatherAqiProvider, CachedWeatherAqiService, NoopWeatherAqiProvider, OpenMeteoProvider,
    StaticWeatherAqiProvider,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrafficClosure {
    pub lat: f64,
    pub lon: f64,
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrafficJam {
    pub lat: f64,
    pub lon: f64,
    pub current_speed_kph: f64,
    pub free_flow_speed_kph: f64,
    pub description: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CorridorTrafficReport {
    pub closures: Vec<TrafficClosure>,
    pub severe_jams: Vec<TrafficJam>,
    pub avg_speed_ratio: f64,
    pub fetched_at: i64,
}

#[trait_variant::make(TrafficProvider: Send)]
pub trait LocalTrafficProvider: Sync {
    async fn fetch_corridor_status(
        &self,
        bbox: BoundingBox,
        sample_points: &[(f64, f64)],
    ) -> anyhow::Result<CorridorTrafficReport>;
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct WeatherSnapshot {
    pub rain_mm_hr: f64,
    pub precipitation_mm_hr: f64,
    #[serde(default)]
    pub temperature_c: Option<f64>,
    #[serde(default)]
    pub rain_next_3h_mm: Option<f64>,
    pub fetched_at: i64,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct AqiSnapshot {
    pub pm2_5: f64,
    pub pm10: f64,
    pub nitrogen_dioxide: f64,
    pub ozone: f64,
    pub european_aqi: f64,
    pub fetched_at: i64,
}

#[trait_variant::make(WeatherAqiProvider: Send)]
pub trait LocalWeatherAqiProvider: Sync {
    async fn fetch_weather(&self, lat: f64, lon: f64) -> anyhow::Result<WeatherSnapshot>;
    async fn fetch_aqi(&self, lat: f64, lon: f64) -> anyhow::Result<AqiSnapshot>;
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EnrichedPoiMeta {
    pub open_hours: Option<String>,
    pub open_now: Option<bool>,
    pub rating: Option<f64>,
    pub phone: Option<String>,
    pub summary_json: String,
    pub source_url: Option<String>,
}

#[trait_variant::make(WebEnricher: Send)]
pub trait LocalWebEnricher: Sync {
    async fn enrich_poi(
        &self,
        name: &str,
        category: &str,
        lat: f64,
        lon: f64,
    ) -> anyhow::Result<EnrichedPoiMeta>;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeocodedPlace {
    pub display_name: String,
    pub locality: Option<String>,
    pub lat: f64,
    pub lon: f64,
}

#[trait_variant::make(GeocoderProvider: Send)]
pub trait LocalGeocoderProvider: Sync {
    async fn geocode(
        &self,
        query: &str,
        bias: Option<(f64, f64)>,
    ) -> anyhow::Result<Option<GeocodedPlace>>;
}
