use std::path::Path;

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::types::VehicleProfile;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AppConfig {
    pub runtime: RuntimeConfig,
    pub server: ServerConfig,
    pub radar: RadarConfig,
    pub events: EventsConfig,
    pub feeds: FeedsConfig,
    pub enrichment: EnrichmentConfig,
    pub geocoding: GeocodingConfig,
    pub agent_link: AgentLinkConfig,
    pub routing: RoutingConfig,
    pub scoring: ScoringConfig,
    pub spatial_index: SpatialIndexConfig,
    pub agent_output: AgentOutputConfig,
    pub workbench: WorkbenchConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RuntimeConfig {
    pub worker_threads: usize,
    pub db_path: String,
    pub routing_backend: String,
    pub valhalla_url: String,
    pub valhalla_timeout_ms: u64,
    pub default_vehicle: VehicleProfile,
    /// `"off"` (use only roads already in SQLite) or `"overpass"` (lazily fetch OSM roads for
    /// every routed corridor; required on deployments without a pre-ingested `.osm.pbf`).
    pub road_hydration: String,
    /// Overpass API endpoints tried in order (empty = built-in public defaults).
    pub overpass_urls: Vec<String>,
    /// Opt-in: return a synthetic curve when no real road path exists. Off by default.
    pub allow_synthetic_route: bool,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            worker_threads: 2,
            db_path: "./data/location.db".to_string(),
            routing_backend: "valhalla".to_string(),
            valhalla_url: "http://127.0.0.1:8002".to_string(),
            valhalla_timeout_ms: 1500,
            default_vehicle: VehicleProfile::TwoWheeler,
            road_hydration: "off".to_string(),
            overpass_urls: Vec::new(),
            allow_synthetic_route: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    pub bind_addr: String,
    pub bearer_token: String,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind_addr: "0.0.0.0:8765".to_string(),
            bearer_token: "CHANGE_ME_STRONG_SECRET".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RadarConfig {
    pub max_gps_accuracy_m: f64,
    pub corridor_lookahead_m: f64,
    pub corridor_width_m: f64,
    pub free_roam_cone_deg: f64,
    pub free_roam_lookahead_m: f64,
    pub habit_confidence_threshold: f64,
    pub poi_cooldown_min: u64,
    pub fuel_range_km: f64,
    pub fuel_reserve_km: f64,
    pub off_route_threshold_m: f64,
    pub off_route_consecutive_ticks: u8,
}

impl Default for RadarConfig {
    fn default() -> Self {
        Self {
            max_gps_accuracy_m: 75.0,
            corridor_lookahead_m: 1500.0,
            corridor_width_m: 150.0,
            free_roam_cone_deg: 30.0,
            free_roam_lookahead_m: 1000.0,
            habit_confidence_threshold: 0.75,
            poi_cooldown_min: 45,
            fuel_range_km: 250.0,
            fuel_reserve_km: 40.0,
            off_route_threshold_m: 75.0,
            off_route_consecutive_ticks: 2,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EventsConfig {
    pub ring_buffer_capacity: usize,
    pub webhook_url: String,
}

impl Default for EventsConfig {
    fn default() -> Self {
        Self {
            ring_buffer_capacity: 100,
            webhook_url: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct FeedsConfig {
    pub traffic_provider: String,
    pub traffic_api_key_env: String,
    pub traffic_poll_interval_s: u64,
    pub weather_aqi_enabled: bool,
    pub rain_flood_threshold_mm_hr: f64,
    pub aqi_exposure_lambda: f64,
}

impl Default for FeedsConfig {
    fn default() -> Self {
        Self {
            traffic_provider: "noop".to_string(),
            traffic_api_key_env: "TRAFFIC_API_KEY".to_string(),
            traffic_poll_interval_s: 240,
            weather_aqi_enabled: true,
            rain_flood_threshold_mm_hr: 10.0,
            aqi_exposure_lambda: 0.05,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EnrichmentConfig {
    pub provider: String,
    pub endpoint_url: String,
    pub api_key_env: String,
    pub cache_ttl_days: i64,
    pub request_timeout_ms: u64,
}

impl Default for EnrichmentConfig {
    fn default() -> Self {
        Self {
            provider: "noop".to_string(),
            endpoint_url: String::new(),
            api_key_env: "ENRICH_API_KEY".to_string(),
            cache_ttl_days: 30,
            request_timeout_ms: 2500,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GeocodingConfig {
    pub provider: String,
    pub endpoint_url: String,
    pub user_agent: String,
    pub cache_ttl_days: i64,
    pub request_timeout_ms: u64,
}

impl Default for GeocodingConfig {
    fn default() -> Self {
        Self {
            provider: "noop".to_string(),
            endpoint_url: String::new(),
            user_agent: "locationd/0.1 (local-personal-assistant)".to_string(),
            cache_ttl_days: 30,
            request_timeout_ms: 2000,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentLinkConfig {
    pub enabled: bool,
    pub runtime_dir: String,
    pub socket_name: String,
    pub pid_file: String,
    pub agent_socket: String,
    pub board_socket: String,
    pub queue_capacity: usize,
}

impl Default for AgentLinkConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            runtime_dir: String::new(),
            socket_name: "location.sock".to_string(),
            pid_file: "location.pid".to_string(),
            agent_socket: "agent.sock".to_string(),
            board_socket: "board.sock".to_string(),
            queue_capacity: 1000,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RoutingConfig {
    pub total_plan_budget_ms: u64,
    pub parallel_profiles_max: usize,
    pub plan_cache_capacity: usize,
    pub plan_cache_ttl_s: i64,
    pub disambiguation_ttl_s: i64,
    pub clarification_confidence_gap: f64,
}

impl Default for RoutingConfig {
    fn default() -> Self {
        Self {
            total_plan_budget_ms: 3500,
            parallel_profiles_max: 3,
            plan_cache_capacity: 32,
            plan_cache_ttl_s: 900,
            disambiguation_ttl_s: 300,
            clarification_confidence_gap: 0.15,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ScoringConfig {
    pub max_candidates: usize,
}

impl Default for ScoringConfig {
    fn default() -> Self {
        Self { max_candidates: 3 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SpatialIndexConfig {
    pub enable_rtree: bool,
    pub enable_trigram_fts: bool,
}

impl Default for SpatialIndexConfig {
    fn default() -> Self {
        Self {
            enable_rtree: true,
            enable_trigram_fts: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentOutputConfig {
    pub max_maneuvers_in_agent_brief: usize,
    pub include_candidate_polylines: bool,
}

impl Default for AgentOutputConfig {
    fn default() -> Self {
        Self {
            max_maneuvers_in_agent_brief: 8,
            include_candidate_polylines: false,
        }
    }
}

/// Settings for the browser-facing `/api/*` layer (chat agent, map pin, OSM hydration) and the
/// static TypeScript frontend bundle served by `locationd` itself.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkbenchConfig {
    /// Mount `/api/*` and the static frontend.
    pub enabled: bool,
    /// Directory holding the built frontend (`index.html` + assets). Empty = API only.
    pub static_dir: String,
    /// Environment variable holding the Gemini API key.
    pub gemini_api_key_env: String,
    pub gemini_base_url: String,
    pub default_model: String,
    pub secondary_model: String,
    pub gemini_timeout_ms: u64,
    /// Nominatim-compatible geocoder endpoint base (no trailing slash).
    pub nominatim_url: String,
    /// Photon geocoder base, asked when Nominatim does not answer.
    pub photon_url: String,
    /// OpenStreetMap API base used for building footprints and nearby POIs.
    pub osm_api_url: String,
    /// Minimum spacing between Nominatim requests (public instance policy: 1 req/s).
    pub nominatim_min_interval_ms: u64,
    /// Fetch live OSM data (POIs, buildings, roads) around pins and queried places.
    pub osm_hydration: bool,
    pub default_pin_lat: f64,
    pub default_pin_lon: f64,
    pub default_pin_label: String,
    /// Chat messages accepted per minute across all callers (0 = unlimited).
    pub chat_rate_per_min: usize,
    /// Let anyone who can open the page use `/api/*` without the access token. `/v1/*` keeps it.
    pub public: bool,
    /// Chat messages a day for each visitor without the token, and for all of them together.
    pub chat_per_visitor: usize,
    pub chat_visitors_total: usize,
    /// Request header in which the hosting proxy puts the visitor's address.
    pub client_ip_header: String,
}

impl Default for WorkbenchConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            static_dir: String::new(),
            gemini_api_key_env: "GEMINI_API_KEY".to_string(),
            gemini_base_url: "https://generativelanguage.googleapis.com".to_string(),
            default_model: "gemini-3.1-flash-lite".to_string(),
            secondary_model: "gemini-4-hydrogen".to_string(),
            gemini_timeout_ms: 14_000,
            nominatim_url: "https://nominatim.openstreetmap.org".to_string(),
            photon_url: "https://photon.komoot.io".to_string(),
            osm_api_url: "https://api.openstreetmap.org".to_string(),
            nominatim_min_interval_ms: 1_100,
            osm_hydration: true,
            default_pin_lat: 19.0178,
            default_pin_lon: 72.8478,
            default_pin_label: "Dadar / South-Central Mumbai".to_string(),
            chat_rate_per_min: 20,
            public: false,
            chat_per_visitor: 10,
            chat_visitors_total: 200,
            client_ip_header: String::new(),
        }
    }
}

impl AppConfig {
    pub fn load(path: Option<&Path>) -> anyhow::Result<Self> {
        let mut cfg = if let Some(p) = path {
            let content = std::fs::read_to_string(p)
                .with_context(|| format!("failed to read config file {}", p.display()))?;
            toml::from_str::<AppConfig>(&content)
                .with_context(|| format!("failed to parse TOML config {}", p.display()))?
        } else {
            AppConfig::default()
        };

        if let Ok(db_path) = std::env::var("LOCATION_DB_PATH") {
            cfg.runtime.db_path = db_path;
        }
        if let Ok(backend) = std::env::var("LOCATION_ROUTING_BACKEND") {
            cfg.runtime.routing_backend = backend;
        }
        if let Ok(valhalla_url) = std::env::var("LOCATION_VALHALLA_URL") {
            cfg.runtime.valhalla_url = valhalla_url;
        }
        if let Ok(bind_addr) = std::env::var("LOCATION_BIND_ADDR") {
            cfg.server.bind_addr = bind_addr;
        }
        if let Ok(token) = std::env::var("LOCATION_BEARER_TOKEN") {
            cfg.server.bearer_token = token;
        }
        if let Ok(public) = std::env::var("LOCATION_PUBLIC_WEB") {
            cfg.workbench.public = matches!(public.trim(), "1" | "true" | "yes");
        }
        let number = |key: &str| std::env::var(key).ok().and_then(|v| v.trim().parse().ok());
        if let Some(n) = number("LOCATION_CHAT_PER_VISITOR") {
            cfg.workbench.chat_per_visitor = n;
        }
        if let Some(n) = number("LOCATION_CHAT_VISITORS_TOTAL") {
            cfg.workbench.chat_visitors_total = n;
        }
        if let Ok(name) = std::env::var("LOCATION_CLIENT_IP_HEADER") {
            cfg.workbench.client_ip_header = name.trim().to_lowercase();
        }
        if let Ok(webhook) = std::env::var("LOCATION_WEBHOOK_URL") {
            cfg.events.webhook_url = webhook;
        }
        // Render / Heroku-style platforms hand the public port over `PORT`; bind all interfaces.
        if std::env::var("LOCATION_BIND_ADDR").is_err()
            && let Ok(port) = std::env::var("PORT")
            && let Ok(port) = port.trim().parse::<u16>()
        {
            cfg.server.bind_addr = format!("0.0.0.0:{port}");
        }
        if let Ok(mode) = std::env::var("LOCATION_ROAD_HYDRATION")
            && !mode.trim().is_empty()
        {
            cfg.runtime.road_hydration = mode;
        }
        if let Ok(dir) = std::env::var("LOCATION_STATIC_DIR") {
            cfg.workbench.static_dir = dir;
        }
        if let Ok(enabled) = std::env::var("LOCATION_AGENT_LINK_ENABLED") {
            let trimmed = enabled.trim().to_ascii_lowercase();
            cfg.agent_link.enabled = matches!(trimmed.as_str(), "1" | "true" | "yes" | "on");
        }
        if let Ok(runtime_dir) = std::env::var("LOCATION_RUNTIME_DIR")
            && !runtime_dir.trim().is_empty()
        {
            cfg.agent_link.runtime_dir = runtime_dir;
        }
        Ok(cfg)
    }
}
