use std::collections::HashMap;
use std::sync::RwLock;
use std::time::Duration;

use anyhow::Result;
use chrono::Utc;
use h3o::{LatLng, Resolution};
use serde_json::Value;
use tracing::warn;

use crate::config::FeedsConfig;
use crate::feeds::{CorridorTrafficReport, TrafficClosure, TrafficJam, TrafficProvider};
use crate::memory::cell_to_i64;
use crate::types::BoundingBox;

/// Default offline traffic provider returning empty corridor hazard reports.
#[derive(Debug, Clone, Default)]
pub struct NoopTrafficProvider;

impl TrafficProvider for NoopTrafficProvider {
    async fn fetch_corridor_status(
        &self,
        _bbox: BoundingBox,
        _sample_points: &[(f64, f64)],
    ) -> Result<CorridorTrafficReport> {
        Ok(CorridorTrafficReport {
            closures: Vec::new(),
            severe_jams: Vec::new(),
            avg_speed_ratio: 1.0,
            fetched_at: Utc::now().timestamp(),
        })
    }
}

/// Deterministic in-memory traffic provider for automated testing.
#[derive(Debug, Clone)]
pub struct StaticTrafficProvider {
    report: CorridorTrafficReport,
}

impl StaticTrafficProvider {
    pub fn new(report: CorridorTrafficReport) -> Self {
        Self { report }
    }
}

impl TrafficProvider for StaticTrafficProvider {
    async fn fetch_corridor_status(
        &self,
        _bbox: BoundingBox,
        _sample_points: &[(f64, f64)],
    ) -> Result<CorridorTrafficReport> {
        let mut r = self.report.clone();
        if r.fetched_at == 0 {
            r.fetched_at = Utc::now().timestamp();
        }
        Ok(r)
    }
}

/// TomTom Flow Segment Data corridor poller (`flowSegmentData/absolute/10/json`).
#[derive(Clone)]
pub struct TomTomProvider {
    api_key: String,
    http: reqwest::Client,
}

impl TomTomProvider {
    pub fn new(api_key: String) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_millis(2500))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self { api_key, http }
    }
}

impl TrafficProvider for TomTomProvider {
    async fn fetch_corridor_status(
        &self,
        _bbox: BoundingBox,
        sample_points: &[(f64, f64)],
    ) -> Result<CorridorTrafficReport> {
        let mut closures = Vec::new();
        let mut severe_jams = Vec::new();
        let mut ratio_sum = 0.0;
        let mut ratio_count = 0usize;

        let mut join_set = tokio::task::JoinSet::new();
        for &(lat, lon) in sample_points.iter().take(4) {
            let http = self.http.clone();
            let api_key = self.api_key.clone();
            join_set.spawn(async move {
                let url = format!(
                    "https://api.tomtom.com/traffic/services/4/flowSegmentData/absolute/10/json?point={lat:.5},{lon:.5}&key={api_key}"
                );
                let resp = http.get(&url).send().await.ok()?;
                if !resp.status().is_success() {
                    return None;
                }
                let val = resp.json::<Value>().await.ok()?;
                let seg = val.get("flowSegmentData")?;
                let current = seg
                    .get("currentSpeed")
                    .and_then(Value::as_f64)
                    .unwrap_or(30.0);
                let free_flow = seg
                    .get("freeFlowSpeed")
                    .and_then(Value::as_f64)
                    .unwrap_or(30.0)
                    .max(1.0);
                let road_closure = seg
                    .get("roadClosure")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                Some((lat, lon, current, free_flow, road_closure))
            });
        }

        while let Some(res) = join_set.join_next().await {
            let Ok(Some((lat, lon, current, free_flow, road_closure))) = res else {
                continue;
            };
            let ratio = (current / free_flow).clamp(0.0, 1.5);
            ratio_sum += ratio;
            ratio_count += 1;

            if road_closure {
                closures.push(TrafficClosure {
                    lat,
                    lon,
                    description: "TomTom reported road closure".to_string(),
                });
            } else if current < 0.2 * free_flow {
                severe_jams.push(TrafficJam {
                    lat,
                    lon,
                    current_speed_kph: current,
                    free_flow_speed_kph: free_flow,
                    description: format!(
                        "Standstill jam ({current:.0} km/h vs {free_flow:.0} km/h free-flow)"
                    ),
                });
            }
        }

        let avg_speed_ratio = if ratio_count > 0 {
            ratio_sum / ratio_count as f64
        } else {
            1.0
        };

        Ok(CorridorTrafficReport {
            closures,
            severe_jams,
            avg_speed_ratio,
            fetched_at: Utc::now().timestamp(),
        })
    }
}

/// HERE Traffic API v7 incidents corridor poller (`data.traffic.hereapi.com/v7/incidents`).
#[derive(Clone)]
pub struct HereProvider {
    api_key: String,
    http: reqwest::Client,
}

impl HereProvider {
    pub fn new(api_key: String) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_millis(2500))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self { api_key, http }
    }
}

impl TrafficProvider for HereProvider {
    async fn fetch_corridor_status(
        &self,
        bbox: BoundingBox,
        _sample_points: &[(f64, f64)],
    ) -> Result<CorridorTrafficReport> {
        let url = format!(
            "https://data.traffic.hereapi.com/v7/incidents?in=bbox:{:.5},{:.5},{:.5},{:.5}&locationReferencing=shape&apiKey={}",
            bbox.min_lon, bbox.min_lat, bbox.max_lon, bbox.max_lat, self.api_key
        );
        let resp = self.http.get(&url).send().await?;
        if !resp.status().is_success() {
            anyhow::bail!("HERE traffic API returned HTTP {}", resp.status());
        }
        let val: Value = resp.json().await?;

        let mut closures = Vec::new();
        let mut severe_jams = Vec::new();

        if let Some(results) = val.get("results").and_then(Value::as_array) {
            for item in results {
                let details = item.get("incidentDetails");
                let road_closed = details
                    .and_then(|d| d.get("roadClosed"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let criticality = details
                    .and_then(|d| d.get("criticality"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let desc = details
                    .and_then(|d| d.get("summary"))
                    .and_then(|s| s.get("value"))
                    .and_then(Value::as_str)
                    .unwrap_or("Traffic incident")
                    .to_string();

                let point = item
                    .get("location")
                    .and_then(|l| l.get("shape"))
                    .and_then(|s| s.get("links"))
                    .and_then(Value::as_array)
                    .and_then(|links| links.first())
                    .and_then(|link| link.get("points"))
                    .and_then(Value::as_array)
                    .and_then(|pts| pts.first())
                    .and_then(|p| Some((p.get("lat")?.as_f64()?, p.get("lng")?.as_f64()?)));

                if let Some((lat, lon)) = point {
                    if road_closed {
                        closures.push(TrafficClosure {
                            lat,
                            lon,
                            description: desc,
                        });
                    } else if criticality.eq_ignore_ascii_case("critical") {
                        severe_jams.push(TrafficJam {
                            lat,
                            lon,
                            current_speed_kph: 5.0,
                            free_flow_speed_kph: 40.0,
                            description: desc,
                        });
                    }
                }
            }
        }

        let avg_speed_ratio = if !closures.is_empty() || !severe_jams.is_empty() {
            0.6
        } else {
            1.0
        };

        Ok(CorridorTrafficReport {
            closures,
            severe_jams,
            avg_speed_ratio,
            fetched_at: Utc::now().timestamp(),
        })
    }
}

/// Mappls corridor traffic provider (uses configured API token from environment).
#[derive(Clone)]
pub struct MapplsProvider {
    api_key: String,
    http: reqwest::Client,
}

impl MapplsProvider {
    pub fn new(api_key: String) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_millis(2500))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self { api_key, http }
    }
}

impl TrafficProvider for MapplsProvider {
    async fn fetch_corridor_status(
        &self,
        bbox: BoundingBox,
        _sample_points: &[(f64, f64)],
    ) -> Result<CorridorTrafficReport> {
        let url = format!(
            "https://apis.mappls.com/advancedmaps/v1/{}/traffic_incidents?bbox={:.5},{:.5},{:.5},{:.5}",
            self.api_key, bbox.min_lat, bbox.min_lon, bbox.max_lat, bbox.max_lon
        );
        let resp = self.http.get(&url).send().await?;
        if !resp.status().is_success() {
            anyhow::bail!("Mappls traffic API returned HTTP {}", resp.status());
        }
        let val: Value = resp.json().await?;
        let mut closures = Vec::new();
        if let Some(items) = val.get("incidents").and_then(Value::as_array) {
            for item in items {
                if let (Some(lat), Some(lon)) = (
                    item.get("latitude").and_then(Value::as_f64),
                    item.get("longitude").and_then(Value::as_f64),
                ) {
                    let desc = item
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or("Mappls road incident")
                        .to_string();
                    closures.push(TrafficClosure {
                        lat,
                        lon,
                        description: desc,
                    });
                }
            }
        }
        Ok(CorridorTrafficReport {
            closures,
            severe_jams: Vec::new(),
            avg_speed_ratio: 1.0,
            fetched_at: Utc::now().timestamp(),
        })
    }
}

/// Static enum dispatch over concrete `TrafficProvider` implementations.
#[derive(Clone)]
pub enum AnyTrafficProvider {
    Noop(NoopTrafficProvider),
    TomTom(TomTomProvider),
    Here(HereProvider),
    Mappls(MapplsProvider),
    Static(StaticTrafficProvider),
}

impl AnyTrafficProvider {
    pub fn is_noop(&self) -> bool {
        matches!(self, AnyTrafficProvider::Noop(_))
    }
}

impl TrafficProvider for AnyTrafficProvider {
    async fn fetch_corridor_status(
        &self,
        bbox: BoundingBox,
        sample_points: &[(f64, f64)],
    ) -> Result<CorridorTrafficReport> {
        match self {
            AnyTrafficProvider::Noop(p) => p.fetch_corridor_status(bbox, sample_points).await,
            AnyTrafficProvider::TomTom(p) => p.fetch_corridor_status(bbox, sample_points).await,
            AnyTrafficProvider::Here(p) => p.fetch_corridor_status(bbox, sample_points).await,
            AnyTrafficProvider::Mappls(p) => p.fetch_corridor_status(bbox, sample_points).await,
            AnyTrafficProvider::Static(p) => p.fetch_corridor_status(bbox, sample_points).await,
        }
    }
}

/// Corridor-only traffic service with H3 Resolution 7 RAM caching and strict poll throttling.
pub struct CachedTrafficService {
    provider: AnyTrafficProvider,
    poll_interval_s: i64,
    cache: RwLock<HashMap<i64, CorridorTrafficReport>>,
}

impl CachedTrafficService {
    pub fn from_config(cfg: &FeedsConfig) -> Self {
        let key = std::env::var(&cfg.traffic_api_key_env)
            .ok()
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty());

        let provider = match (cfg.traffic_provider.trim().to_lowercase().as_str(), key) {
            ("tomtom", Some(k)) => AnyTrafficProvider::TomTom(TomTomProvider::new(k)),
            ("here", Some(k)) => AnyTrafficProvider::Here(HereProvider::new(k)),
            ("mappls", Some(k)) => AnyTrafficProvider::Mappls(MapplsProvider::new(k)),
            (other, None) if other != "noop" && !other.is_empty() => {
                warn!(
                    provider = other,
                    env_var = %cfg.traffic_api_key_env,
                    "traffic API key missing; falling back to NoopTrafficProvider"
                );
                AnyTrafficProvider::Noop(NoopTrafficProvider)
            }
            _ => AnyTrafficProvider::Noop(NoopTrafficProvider),
        };

        Self::new(provider, cfg.traffic_poll_interval_s)
    }

    pub fn new(provider: AnyTrafficProvider, poll_interval_s: u64) -> Self {
        Self {
            provider,
            poll_interval_s: (poll_interval_s.max(30)) as i64,
            cache: RwLock::new(HashMap::new()),
        }
    }

    pub fn is_enabled(&self) -> bool {
        !self.provider.is_noop()
    }

    /// Fetch corridor traffic status using the center H3 Resolution 7 tile key and poll throttle.
    pub async fn get_corridor_status(
        &self,
        bbox: BoundingBox,
        sample_points: &[(f64, f64)],
    ) -> CorridorTrafficReport {
        if self.provider.is_noop() {
            return CorridorTrafficReport {
                avg_speed_ratio: 1.0,
                ..CorridorTrafficReport::default()
            };
        }

        let center_lat = (bbox.min_lat + bbox.max_lat) * 0.5;
        let center_lon = (bbox.min_lon + bbox.max_lon) * 0.5;
        let tile_key = LatLng::new(center_lat, center_lon)
            .map(|ll| cell_to_i64(ll.to_cell(Resolution::Seven)))
            .unwrap_or(0);
        let now = Utc::now().timestamp();

        if let Ok(guard) = self.cache.read()
            && let Some(cached) = guard.get(&tile_key)
            && (now - cached.fetched_at) < self.poll_interval_s
        {
            return cached.clone();
        }

        match self.provider.fetch_corridor_status(bbox, sample_points).await {
            Ok(report) => {
                if let Ok(mut guard) = self.cache.write() {
                    if guard.len() >= 256 {
                        let poll_interval = self.poll_interval_s;
                        guard.retain(|_, v| (now - v.fetched_at) < poll_interval);
                        if guard.len() >= 256 {
                            let mut by_age: Vec<(i64, i64)> = guard
                                .iter()
                                .map(|(&k, v)| (k, v.fetched_at))
                                .collect();
                            by_age.sort_by_key(|&(_, ts)| ts);
                            for (old_key, _) in by_age.into_iter().take(64) {
                                guard.remove(&old_key);
                            }
                        }
                    }
                    guard.insert(tile_key, report.clone());
                }
                report
            }
            Err(err) => {
                warn!(error = %err, "corridor traffic fetch failed; degrading gracefully");
                CorridorTrafficReport {
                    avg_speed_ratio: 1.0,
                    ..CorridorTrafficReport::default()
                }
            }
        }
    }
}
