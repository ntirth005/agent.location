use std::collections::HashSet;
use std::time::Duration;

use anyhow::{Context, Result};
use geo::Coord;
use h3o::{LatLng, Resolution};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::AppConfig;
use crate::memory::{MemoryStore, cell_to_i64};
use crate::ports::EngineError;
use crate::router::EmbeddedRouter;
use crate::types::{
    RouteManeuver, RoutePreference, RouteWaypoint, TurnDirection, VehicleProfile, haversine_m,
};

/// Decode a Valhalla precision-6 encoded polyline into `(lat, lon)` coordinate pairs.
pub fn decode_polyline6(shape: &str) -> Result<Vec<(f64, f64)>> {
    let line = polyline::decode_polyline(shape, 6)
        .map_err(|e| anyhow::anyhow!("failed to decode Valhalla precision-6 polyline: {e}"))?;
    Ok(line.0.into_iter().map(|c| (c.y, c.x)).collect())
}

/// Encode `(lat, lon)` coordinate pairs into a Valhalla precision-6 polyline string.
pub fn encode_polyline6(points: &[(f64, f64)]) -> Result<String> {
    let coords: Vec<Coord<f64>> = points
        .iter()
        .map(|&(lat, lon)| Coord { x: lon, y: lat })
        .collect();
    polyline::encode_coordinates(coords, 6)
        .map_err(|e| anyhow::anyhow!("failed to encode Valhalla precision-6 polyline: {e}"))
}

/// Sample a polyline every `step_m` meters (optionally capped at `max_lookahead_m`),
/// convert each point to H3 Resolution 9, expand by `grid_disk(halo_k)`, and return unique SQLite `i64` cells.
pub fn sample_polyline_h3_res9(
    points: &[(f64, f64)],
    max_lookahead_m: Option<f64>,
    step_m: f64,
    halo_k: u32,
) -> Vec<i64> {
    if points.is_empty() {
        return Vec::new();
    }
    let step = step_m.max(10.0);
    let mut cells: HashSet<i64> = HashSet::new();

    let mut add_point = |lat: f64, lon: f64| {
        if let Ok(ll) = LatLng::new(lat, lon) {
            let cell = ll.to_cell(Resolution::Nine);
            for neighbor in cell.grid_disk::<Vec<_>>(halo_k) {
                cells.insert(cell_to_i64(neighbor));
            }
        }
    };

    add_point(points[0].0, points[0].1);
    let mut total_m = 0.0;
    let mut next_sample_m = step;

    for seg in points.windows(2) {
        let (lat1, lon1) = seg[0];
        let (lat2, lon2) = seg[1];
        let seg_len = haversine_m(lat1, lon1, lat2, lon2);
        if seg_len <= 1e-3 {
            continue;
        }
        let seg_start = total_m;
        let seg_end = total_m + seg_len;

        while next_sample_m <= seg_end {
            if let Some(limit) = max_lookahead_m
                && next_sample_m > limit
            {
                return cells.into_iter().collect();
            }
            let frac = ((next_sample_m - seg_start) / seg_len).clamp(0.0, 1.0);
            let lat = lat1 + frac * (lat2 - lat1);
            let lon = lon1 + frac * (lon2 - lon1);
            add_point(lat, lon);
            next_sample_m += step;
        }

        total_m = seg_end;
        if let Some(limit) = max_lookahead_m
            && total_m >= limit
        {
            break;
        }
    }

    if max_lookahead_m.is_none_or(|limit| total_m < limit)
        && let Some(&(last_lat, last_lon)) = points.last()
    {
        add_point(last_lat, last_lon);
    }

    cells.into_iter().collect()
}

/// Build Valhalla `costing_options` JSON for the given vehicle profile (Doc 03 §3.2).
pub fn vehicle_costing_options(vehicle: VehicleProfile, after_sunset: bool) -> Value {
    vehicle_costing_options_with_prefs(vehicle, after_sunset, &[])
}

/// Build Valhalla `costing_options` JSON incorporating road-class, comfort, and safety preferences.
pub fn vehicle_costing_options_with_prefs(
    vehicle: VehicleProfile,
    after_sunset: bool,
    prefs: &[RoutePreference],
) -> Value {
    let mut base = match vehicle {
        VehicleProfile::TwoWheeler => json!({
            "motorcycle": {
                "use_highways": 0.4,
                "use_trails": 0.1,
                "use_tolls": 0.2,
                "use_living_streets": 0.6
            }
        }),
        VehicleProfile::Car => json!({
            "auto": {
                "use_highways": 0.85,
                "use_tolls": 0.7,
                "use_living_streets": 0.1,
                "service_penalty": 30
            }
        }),
        VehicleProfile::Walk => {
            if after_sunset {
                json!({
                    "pedestrian": {
                        "walking_speed": 5.1,
                        "use_lit": 0.8
                    }
                })
            } else {
                json!({
                    "pedestrian": {
                        "walking_speed": 5.1
                    }
                })
            }
        }
        VehicleProfile::Run => json!({
            "pedestrian": {
                "walking_speed": 11.0,
                "walkway_factor": 0.8,
                "use_roads": 0.2
            }
        }),
    };

    let key = vehicle.valhalla_costing();
    if let Some(obj) = base.get_mut(key).and_then(Value::as_object_mut) {
        let is_ped = matches!(vehicle, VehicleProfile::Walk | VehicleProfile::Run);
        for pref in prefs {
            match pref {
                RoutePreference::MainRoads => {
                    if !is_ped {
                        obj.insert("use_living_streets".to_string(), json!(0.0));
                        obj.insert("alley_factor".to_string(), json!(10.0));
                        obj.insert("service_penalty".to_string(), json!(120));
                        obj.insert("use_highways".to_string(), json!(0.9));
                        obj.insert("use_tracks".to_string(), json!(0.0));
                    } else {
                        obj.insert("use_roads".to_string(), json!(0.9));
                        obj.insert("alley_factor".to_string(), json!(8.0));
                    }
                }
                RoutePreference::NoAlleys => {
                    obj.insert("use_living_streets".to_string(), json!(0.0));
                    obj.insert("alley_factor".to_string(), json!(12.0));
                    if !is_ped {
                        obj.insert("service_penalty".to_string(), json!(150));
                        obj.insert("use_tracks".to_string(), json!(0.0));
                    }
                }
                RoutePreference::NoHighways => {
                    if !is_ped {
                        obj.insert("use_highways".to_string(), json!(0.0));
                    } else {
                        obj.insert("use_roads".to_string(), json!(0.1));
                    }
                }
                RoutePreference::NoTolls => {
                    if !is_ped {
                        obj.insert("use_tolls".to_string(), json!(0.0));
                        obj.insert("toll_booth_penalty".to_string(), json!(3600));
                    }
                }
                RoutePreference::NoFerries => {
                    obj.insert("use_ferry".to_string(), json!(0.0));
                }
                RoutePreference::NoUnpaved => {
                    if !is_ped {
                        obj.insert("use_tracks".to_string(), json!(0.0));
                        obj.insert("exclude_unpaved".to_string(), json!(true));
                    } else {
                        obj.insert("use_tracks".to_string(), json!(0.0));
                    }
                }
                RoutePreference::NoFlyovers => {
                    if !is_ped {
                        obj.insert("exclude_bridges".to_string(), json!(true));
                    }
                }
                RoutePreference::WellLit => {
                    if is_ped {
                        obj.insert("use_lit".to_string(), json!(1.0));
                        obj.insert("alley_factor".to_string(), json!(8.0));
                    } else {
                        obj.insert("use_living_streets".to_string(), json!(0.0));
                        obj.insert("alley_factor".to_string(), json!(8.0));
                        obj.insert("use_highways".to_string(), json!(0.85));
                    }
                }
                RoutePreference::FewerTurns => {
                    obj.insert("maneuver_penalty".to_string(), json!(30));
                }
                RoutePreference::Shortest => {
                    obj.insert("shortest".to_string(), json!(true));
                }
                RoutePreference::Scenic => {
                    if is_ped {
                        obj.insert("walkway_factor".to_string(), json!(0.7));
                        obj.insert("use_roads".to_string(), json!(0.15));
                    } else {
                        obj.insert("use_highways".to_string(), json!(0.2));
                    }
                }
                RoutePreference::RoundTrip => {}
            }
        }
    }

    base
}

#[derive(Debug, Clone)]
pub struct RouteRequest {
    pub waypoints: Vec<RouteWaypoint>,
    pub vehicle: VehicleProfile,
    pub alternates: u8,
    pub exclude_locations: Vec<(f64, f64)>,
    pub exclude_polygons: Vec<Vec<[f64; 2]>>,
    pub after_sunset: bool,
    pub route_prefs: Vec<RoutePreference>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ValhallaRouteOption {
    pub duration_s: f64,
    pub distance_km: f64,
    pub encoded_polyline6: String,
    pub points: Vec<(f64, f64)>,
    pub maneuvers: Vec<String>,
    #[serde(default)]
    pub rich_maneuvers: Vec<RouteManeuver>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceMatch {
    pub road_name: Option<String>,
    pub way_id: Option<i64>,
    pub speed_limit_kph: Option<f64>,
    pub heading_deg: Option<f64>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct MatrixCell {
    pub duration_s: Option<f64>,
    pub distance_km: Option<f64>,
}

/// Hexagonal routing backend port decoupling `LocationEngine` from concrete Valhalla HTTP transport.
pub trait RoutingBackend: Send + Sync {
    fn status(&self) -> impl std::future::Future<Output = bool> + Send;

    fn route(
        &self,
        req: &RouteRequest,
    ) -> impl std::future::Future<Output = Result<Vec<ValhallaRouteOption>, EngineError>> + Send;

    fn trace_attributes(
        &self,
        points: &[(f64, f64)],
        vehicle: VehicleProfile,
    ) -> impl std::future::Future<Output = Result<TraceMatch, EngineError>> + Send;

    fn sources_to_targets(
        &self,
        sources: &[(f64, f64)],
        targets: &[(f64, f64)],
        vehicle: VehicleProfile,
    ) -> impl std::future::Future<Output = Result<Vec<Vec<MatrixCell>>, EngineError>> + Send;

    fn isochrone_with_direction(
        &self,
        lat: f64,
        lon: f64,
        minutes: f64,
        vehicle: VehicleProfile,
        reverse: bool,
    ) -> impl std::future::Future<Output = Result<Value, EngineError>> + Send;
}

#[derive(Clone)]
pub struct ValhallaClient {
    base_url: String,
    http: reqwest::Client,
}

impl ValhallaClient {
    pub fn new(base_url: impl Into<String>, timeout_ms: u64) -> Self {
        let base = base_url.into().trim_end_matches('/').to_string();
        let http = reqwest::Client::builder()
            .timeout(Duration::from_millis(timeout_ms.max(100)))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            base_url: base,
            http,
        }
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub async fn status(&self) -> bool {
        let url = format!("{}/status", self.base_url);
        matches!(self.http.get(&url).send().await, Ok(resp) if resp.status().is_success())
    }

    pub async fn route(&self, req: &RouteRequest) -> Result<Vec<ValhallaRouteOption>, EngineError> {
        if req.waypoints.len() < 2 {
            return Err(EngineError::BadArgs(
                "Valhalla route requires at least 2 waypoints".to_string(),
            ));
        }

        let locations: Vec<Value> = req
            .waypoints
            .iter()
            .map(|wp| {
                let mut loc = json!({
                    "lat": wp.lat,
                    "lon": wp.lon,
                    "type": wp.kind.as_valhalla_str(),
                });
                if let Some(radius) = wp.radius_m
                    && radius > 0
                {
                    loc["radius"] = json!(radius);
                }
                loc
            })
            .collect();

        let mut body = json!({
            "locations": locations,
            "costing": req.vehicle.valhalla_costing(),
            "costing_options": vehicle_costing_options_with_prefs(
                req.vehicle,
                req.after_sunset,
                &req.route_prefs
            ),
            "alternates": req.alternates,
            "units": "kilometers"
        });

        if !req.exclude_locations.is_empty() {
            let excludes: Vec<Value> = req
                .exclude_locations
                .iter()
                .take(50)
                .map(|&(lat, lon)| json!({ "lat": lat, "lon": lon }))
                .collect();
            body["exclude_locations"] = Value::Array(excludes);
        }

        if !req.exclude_polygons.is_empty() {
            body["exclude_polygons"] =
                serde_json::to_value(&req.exclude_polygons).unwrap_or(Value::Array(Vec::new()));
        }

        let url = format!("{}/route", self.base_url);
        let resp = self
            .http
            .post(&url)
            .json(&body)
            .send()
            .await
            .map_err(|e| EngineError::Unavailable(format!("Valhalla /route unreachable: {e}")))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            if status.is_client_error() {
                return Err(EngineError::BadArgs(format!(
                    "Valhalla /route rejected request (HTTP {status}): {text}"
                )));
            }
            return Err(EngineError::Unavailable(format!(
                "Valhalla /route HTTP {status}: {text}"
            )));
        }

        let val: Value = resp
            .json()
            .await
            .context("invalid JSON from Valhalla /route")?;

        let mut options = Vec::new();
        if let Some(trip) = val.get("trip") {
            options.push(parse_valhalla_trip(trip, req.vehicle)?);
        }
        if let Some(alts) = val.get("alternates").and_then(Value::as_array) {
            for alt in alts {
                if let Some(trip) = alt.get("trip")
                    && let Ok(opt) = parse_valhalla_trip(trip, req.vehicle)
                {
                    options.push(opt);
                }
            }
        }

        if options.is_empty() {
            return Err(EngineError::Unavailable(
                "Valhalla /route returned no trip".to_string(),
            ));
        }

        Ok(options)
    }

    pub async fn trace_attributes(
        &self,
        points: &[(f64, f64)],
        vehicle: VehicleProfile,
    ) -> Result<TraceMatch, EngineError> {
        if points.is_empty() {
            return Err(EngineError::BadArgs(
                "trace_attributes requires at least 1 point".to_string(),
            ));
        }
        let shape: Vec<Value> = points
            .iter()
            .map(|&(lat, lon)| json!({ "lat": lat, "lon": lon }))
            .collect();
        let body = json!({
            "shape": shape,
            "costing": vehicle.valhalla_costing(),
            "shape_match": "map_snap",
            "filters": {
                "attributes": ["edge.names", "edge.way_id", "edge.speed_limit", "edge.begin_heading"],
                "action": "include"
            }
        });

        let url = format!("{}/trace_attributes", self.base_url);
        let resp = self
            .http
            .post(&url)
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                EngineError::Unavailable(format!("Valhalla /trace_attributes unreachable: {e}"))
            })?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(EngineError::Unavailable(format!(
                "Valhalla /trace_attributes HTTP {status}: {text}"
            )));
        }

        let val: Value = resp
            .json()
            .await
            .context("invalid JSON from Valhalla /trace_attributes")?;

        let last_edge = val
            .get("edges")
            .and_then(Value::as_array)
            .and_then(|arr| arr.last());

        let road_name = last_edge
            .and_then(|e| e.get("names"))
            .and_then(Value::as_array)
            .and_then(|names| names.first())
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let way_id = last_edge.and_then(|e| e.get("way_id")).and_then(Value::as_i64);
        let speed_limit_kph = last_edge
            .and_then(|e| e.get("speed_limit"))
            .and_then(Value::as_f64);
        let heading_deg = last_edge
            .and_then(|e| e.get("begin_heading"))
            .and_then(Value::as_f64);

        Ok(TraceMatch {
            road_name,
            way_id,
            speed_limit_kph,
            heading_deg,
        })
    }

    pub async fn sources_to_targets(
        &self,
        sources: &[(f64, f64)],
        targets: &[(f64, f64)],
        vehicle: VehicleProfile,
    ) -> Result<Vec<Vec<MatrixCell>>, EngineError> {
        if sources.is_empty() || targets.is_empty() {
            return Ok(Vec::new());
        }
        let src_json: Vec<Value> = sources
            .iter()
            .map(|&(lat, lon)| json!({ "lat": lat, "lon": lon }))
            .collect();
        let tgt_json: Vec<Value> = targets
            .iter()
            .map(|&(lat, lon)| json!({ "lat": lat, "lon": lon }))
            .collect();

        let body = json!({
            "sources": src_json,
            "targets": tgt_json,
            "costing": vehicle.valhalla_costing(),
            "costing_options": vehicle_costing_options(vehicle, false),
            "units": "kilometers"
        });

        let url = format!("{}/sources_to_targets", self.base_url);
        let resp = self
            .http
            .post(&url)
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                EngineError::Unavailable(format!("Valhalla /sources_to_targets unreachable: {e}"))
            })?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            if status.is_client_error() {
                return Err(EngineError::BadArgs(format!(
                    "Valhalla /sources_to_targets rejected request (HTTP {status}): {text}"
                )));
            }
            return Err(EngineError::Unavailable(format!(
                "Valhalla /sources_to_targets HTTP {status}: {text}"
            )));
        }

        let val: Value = resp
            .json()
            .await
            .context("invalid JSON from Valhalla /sources_to_targets")?;

        let rows = val
            .get("sources_to_targets")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                EngineError::Unavailable("missing sources_to_targets matrix in response".to_string())
            })?;

        let mut matrix = Vec::with_capacity(rows.len());
        for row in rows {
            let cells_arr = row.as_array().cloned().unwrap_or_default();
            let mut row_vec = Vec::with_capacity(cells_arr.len());
            for cell in cells_arr {
                row_vec.push(MatrixCell {
                    duration_s: cell.get("time").and_then(Value::as_f64),
                    distance_km: cell.get("distance").and_then(Value::as_f64),
                });
            }
            matrix.push(row_vec);
        }
        Ok(matrix)
    }

    pub async fn isochrone(
        &self,
        lat: f64,
        lon: f64,
        minutes: f64,
        vehicle: VehicleProfile,
    ) -> Result<Value, EngineError> {
        self.isochrone_with_direction(lat, lon, minutes, vehicle, false)
            .await
    }

    pub async fn isochrone_with_direction(
        &self,
        lat: f64,
        lon: f64,
        minutes: f64,
        vehicle: VehicleProfile,
        reverse: bool,
    ) -> Result<Value, EngineError> {
        let mut body = json!({
            "locations": [{ "lat": lat, "lon": lon }],
            "costing": vehicle.valhalla_costing(),
            "costing_options": vehicle_costing_options(vehicle, false),
            "contours": [{ "time": minutes.max(1.0) }],
            "polygons": true
        });
        if reverse {
            body["reverse"] = Value::Bool(true);
        }

        let url = format!("{}/isochrone", self.base_url);
        let resp = self
            .http
            .post(&url)
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                EngineError::Unavailable(format!("Valhalla /isochrone unreachable: {e}"))
            })?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            if status.is_client_error() {
                return Err(EngineError::BadArgs(format!(
                    "Valhalla /isochrone rejected request (HTTP {status}): {text}"
                )));
            }
            return Err(EngineError::Unavailable(format!(
                "Valhalla /isochrone HTTP {status}: {text}"
            )));
        }

        let val: Value = resp
            .json()
            .await
            .context("invalid JSON from Valhalla /isochrone")?;
        Ok(val)
    }
}

impl RoutingBackend for ValhallaClient {
    async fn status(&self) -> bool {
        ValhallaClient::status(self).await
    }

    async fn route(&self, req: &RouteRequest) -> Result<Vec<ValhallaRouteOption>, EngineError> {
        ValhallaClient::route(self, req).await
    }

    async fn trace_attributes(
        &self,
        points: &[(f64, f64)],
        vehicle: VehicleProfile,
    ) -> Result<TraceMatch, EngineError> {
        ValhallaClient::trace_attributes(self, points, vehicle).await
    }

    async fn sources_to_targets(
        &self,
        sources: &[(f64, f64)],
        targets: &[(f64, f64)],
        vehicle: VehicleProfile,
    ) -> Result<Vec<Vec<MatrixCell>>, EngineError> {
        ValhallaClient::sources_to_targets(self, sources, targets, vehicle).await
    }

    async fn isochrone_with_direction(
        &self,
        lat: f64,
        lon: f64,
        minutes: f64,
        vehicle: VehicleProfile,
        reverse: bool,
    ) -> Result<Value, EngineError> {
        ValhallaClient::isochrone_with_direction(self, lat, lon, minutes, vehicle, reverse).await
    }
}

/// Unified routing client supporting either external Valhalla HTTP or the pure-Rust
/// in-process `EmbeddedRouter` (configured via `runtime.routing_backend = "embedded"`
/// or `runtime.valhalla_url = "embedded"`).
#[derive(Clone)]
pub enum RoutingClient {
    Valhalla(ValhallaClient),
    Embedded(EmbeddedRouter),
}

impl RoutingClient {
    pub fn from_config(config: &AppConfig, memory: &MemoryStore) -> Self {
        let mode = config.runtime.routing_backend.trim().to_ascii_lowercase();
        let url_lc = config.runtime.valhalla_url.trim().to_ascii_lowercase();
        if mode == "embedded" || mode == "rust" || url_lc == "embedded" {
            let mut router = EmbeddedRouter::new(memory.clone())
                .with_synthetic_route(config.runtime.allow_synthetic_route);
            if config
                .runtime
                .road_hydration
                .trim()
                .eq_ignore_ascii_case("overpass")
            {
                let endpoints = config
                    .runtime
                    .overpass_urls
                    .iter()
                    .filter(|u| !u.trim().is_empty())
                    .cloned()
                    .collect();
                router = router.with_road_source(std::sync::Arc::new(
                    crate::road_source::RoadSource::new(memory.clone(), endpoints)
                        .with_osm_api_url(&config.workbench.osm_api_url),
                ));
            }
            Self::Embedded(router)
        } else {
            Self::Valhalla(ValhallaClient::new(
                config.runtime.valhalla_url.clone(),
                config.runtime.valhalla_timeout_ms,
            ))
        }
    }

    /// Lazy OSM road hydrator of the embedded router, when `runtime.road_hydration = "overpass"`.
    pub fn road_source(&self) -> Option<std::sync::Arc<crate::road_source::RoadSource>> {
        match self {
            Self::Embedded(r) => r.road_source(),
            Self::Valhalla(_) => None,
        }
    }

    pub fn is_embedded(&self) -> bool {
        matches!(self, Self::Embedded(_))
    }

    pub async fn status(&self) -> bool {
        match self {
            Self::Valhalla(c) => ValhallaClient::status(c).await,
            Self::Embedded(r) => RoutingBackend::status(r).await,
        }
    }

    pub async fn route(&self, req: &RouteRequest) -> Result<Vec<ValhallaRouteOption>, EngineError> {
        match self {
            Self::Valhalla(c) => ValhallaClient::route(c, req).await,
            Self::Embedded(r) => RoutingBackend::route(r, req).await,
        }
    }

    pub async fn trace_attributes(
        &self,
        points: &[(f64, f64)],
        vehicle: VehicleProfile,
    ) -> Result<TraceMatch, EngineError> {
        match self {
            Self::Valhalla(c) => ValhallaClient::trace_attributes(c, points, vehicle).await,
            Self::Embedded(r) => RoutingBackend::trace_attributes(r, points, vehicle).await,
        }
    }

    pub async fn sources_to_targets(
        &self,
        sources: &[(f64, f64)],
        targets: &[(f64, f64)],
        vehicle: VehicleProfile,
    ) -> Result<Vec<Vec<MatrixCell>>, EngineError> {
        match self {
            Self::Valhalla(c) => ValhallaClient::sources_to_targets(c, sources, targets, vehicle).await,
            Self::Embedded(r) => RoutingBackend::sources_to_targets(r, sources, targets, vehicle).await,
        }
    }

    pub async fn isochrone(
        &self,
        lat: f64,
        lon: f64,
        minutes: f64,
        vehicle: VehicleProfile,
    ) -> Result<Value, EngineError> {
        self.isochrone_with_direction(lat, lon, minutes, vehicle, false)
            .await
    }

    pub async fn isochrone_with_direction(
        &self,
        lat: f64,
        lon: f64,
        minutes: f64,
        vehicle: VehicleProfile,
        reverse: bool,
    ) -> Result<Value, EngineError> {
        match self {
            Self::Valhalla(c) => {
                ValhallaClient::isochrone_with_direction(c, lat, lon, minutes, vehicle, reverse)
                    .await
            }
            Self::Embedded(r) => {
                RoutingBackend::isochrone_with_direction(r, lat, lon, minutes, vehicle, reverse)
                    .await
            }
        }
    }
}

impl RoutingBackend for RoutingClient {
    async fn status(&self) -> bool {
        RoutingClient::status(self).await
    }

    async fn route(&self, req: &RouteRequest) -> Result<Vec<ValhallaRouteOption>, EngineError> {
        RoutingClient::route(self, req).await
    }

    async fn trace_attributes(
        &self,
        points: &[(f64, f64)],
        vehicle: VehicleProfile,
    ) -> Result<TraceMatch, EngineError> {
        RoutingClient::trace_attributes(self, points, vehicle).await
    }

    async fn sources_to_targets(
        &self,
        sources: &[(f64, f64)],
        targets: &[(f64, f64)],
        vehicle: VehicleProfile,
    ) -> Result<Vec<Vec<MatrixCell>>, EngineError> {
        RoutingClient::sources_to_targets(self, sources, targets, vehicle).await
    }

    async fn isochrone_with_direction(
        &self,
        lat: f64,
        lon: f64,
        minutes: f64,
        vehicle: VehicleProfile,
        reverse: bool,
    ) -> Result<Value, EngineError> {
        RoutingClient::isochrone_with_direction(self, lat, lon, minutes, vehicle, reverse).await
    }
}

fn parse_valhalla_trip(
    trip: &Value,
    vehicle: VehicleProfile,
) -> Result<ValhallaRouteOption, EngineError> {
    let summary = trip
        .get("summary")
        .ok_or_else(|| EngineError::Unavailable("Valhalla trip missing summary".to_string()))?;
    let duration_s = summary
        .get("time")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let distance_km = summary
        .get("length")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);

    let legs = trip
        .get("legs")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut all_points: Vec<(f64, f64)> = Vec::new();
    let mut maneuvers: Vec<String> = Vec::new();
    let mut rich_maneuvers: Vec<RouteManeuver> = Vec::new();
    let mut primary_shape = String::new();

    for (idx, leg) in legs.iter().enumerate() {
        let leg_shape_offset = if all_points.is_empty() {
            0
        } else {
            all_points.len() - 1
        };
        let mut leg_point_count = 0usize;

        if let Some(shape) = leg.get("shape").and_then(Value::as_str) {
            if idx == 0 {
                primary_shape = shape.to_string();
            }
            if let Ok(pts) = decode_polyline6(shape) {
                leg_point_count = pts.len();
                if !all_points.is_empty() && !pts.is_empty() {
                    all_points.extend_from_slice(&pts[1..]);
                } else {
                    all_points.extend(pts);
                }
            }
        }
        if let Some(mans) = leg.get("maneuvers").and_then(Value::as_array) {
            let man_count = mans.len().max(1);
            for (m_pos, m) in mans.iter().enumerate() {
                let Some(instr) = m.get("instruction").and_then(Value::as_str) else {
                    continue;
                };
                let dist_km = m.get("length").and_then(Value::as_f64).unwrap_or(0.0);
                let time_s = m.get("time").and_then(Value::as_f64).unwrap_or(0.0);
                if dist_km >= 1.0 {
                    maneuvers.push(format!("{instr} ({dist_km:.1} km)"));
                } else if dist_km > 0.0 {
                    maneuvers.push(format!("{instr} ({:.0} m)", dist_km * 1000.0));
                } else {
                    maneuvers.push(instr.to_string());
                }

                let direction = m
                    .get("type")
                    .and_then(Value::as_u64)
                    .map(TurnDirection::from_valhalla_type)
                    .unwrap_or_else(|| TurnDirection::infer_from_instruction(instr));

                let street_name = m
                    .get("street_names")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(Value::as_str)
                    .map(ToString::to_string);

                let max_local_idx = leg_point_count.saturating_sub(1);
                let local_begin = m
                    .get("begin_shape_index")
                    .and_then(Value::as_u64)
                    .map(|v| (v as usize).min(max_local_idx))
                    .unwrap_or_else(|| {
                        if man_count <= 1 {
                            0
                        } else {
                            (m_pos * max_local_idx) / (man_count - 1)
                        }
                    });
                let local_end = m
                    .get("end_shape_index")
                    .and_then(Value::as_u64)
                    .map(|v| (v as usize).min(max_local_idx))
                    .unwrap_or(max_local_idx);

                let global_begin = (leg_shape_offset + local_begin)
                    .min(all_points.len().saturating_sub(1));
                let global_end = (leg_shape_offset + local_end)
                    .min(all_points.len().saturating_sub(1));
                let (lat, lon) = all_points.get(global_begin).copied().unwrap_or((0.0, 0.0));

                rich_maneuvers.push(RouteManeuver {
                    index: rich_maneuvers.len(),
                    direction,
                    instruction: instr.to_string(),
                    street_name,
                    lat,
                    lon,
                    begin_shape_index: global_begin,
                    end_shape_index: global_end,
                    length_m: (dist_km * 1000.0).max(0.0),
                    time_s: time_s.max(0.0),
                    recommended_turn_speed_kph: direction.safe_turn_speed_kph(vehicle),
                });
            }
        }
    }

    let encoded_polyline6 = if legs.len() > 1 && !all_points.is_empty() {
        encode_polyline6(&all_points).unwrap_or(primary_shape)
    } else if !primary_shape.is_empty() {
        primary_shape
    } else if !all_points.is_empty() {
        encode_polyline6(&all_points).unwrap_or_default()
    } else {
        String::new()
    };

    Ok(ValhallaRouteOption {
        duration_s,
        distance_km,
        encoded_polyline6,
        points: all_points,
        maneuvers,
        rich_maneuvers,
    })
}
