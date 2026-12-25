//! On-demand OpenStreetMap road hydration for the pure-Rust `EmbeddedRouter`.
//!
//! The embedded router routes over the `osm_roads` table. Deployments without a pre-ingested
//! `.osm.pbf` extract (e.g. a single Docker container on Render) fill that table lazily: before
//! the router loads a graph for a set of waypoints, [`RoadSource::ensure_coverage`] makes sure
//! every ~5 km tile touching the route corridor has been fetched from the Overpass API and
//! upserted into SQLite. Tiles already fetched are never requested twice.

use std::collections::HashSet;
use std::sync::Mutex as StdMutex;
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::Value;
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

use crate::executor::normalize::{extract_highway_ref, normalize_road_name};
use crate::memory::{MemoryStore, lat_lon_to_h3_i64};
use crate::ports::EngineError;
use crate::types::{OsmRoad, haversine_m};
use crate::valhalla::encode_polyline6;

/// Tile edge in degrees (~5.5 km).
const TILE_DEG: f64 = 0.05;
/// Upper bound of tiles fetched for a single routing request.
const MAX_TILES_PER_REQUEST: usize = 64;
/// When the bbox would exceed `MAX_TILES_PER_REQUEST` only tiles within this many degrees of the
/// straight-line corridor between waypoints are fetched.
const CORRIDOR_RADIUS_DEG: f64 = 0.09;

pub const DEFAULT_OVERPASS_ENDPOINTS: &[&str] = &[
    "https://overpass-api.de/api/interpreter",
    "https://overpass.kumi.systems/api/interpreter",
    "https://overpass.private.coffee/api/interpreter",
];

pub const OSM_USER_AGENT: &str = "locationd/0.1 (standalone-rust-backend)";

/// Optional tags that influence how an OSM highway segment is stored.
#[derive(Debug, Clone, Default)]
pub struct RoadBuildOpts {
    pub ref_code: Option<String>,
    pub highway_class: Option<String>,
    pub locality: Option<String>,
    pub oneway: i8,
    pub bridge: bool,
    pub surface: Option<String>,
    pub lit: Option<bool>,
}

/// Builds an `osm_roads` record from an ordered `(lat, lon)` polyline.
pub fn build_road_record(
    way_id: &str,
    name: &str,
    pts: &[(f64, f64)],
    opts: RoadBuildOpts,
) -> Option<OsmRoad> {
    let valid: Vec<(f64, f64)> = pts
        .iter()
        .copied()
        .filter(|(lat, lon)| lat.is_finite() && lon.is_finite())
        .collect();
    let name = name.trim();
    if valid.len() < 2 || name.is_empty() {
        return None;
    }

    let (mut min_lat, mut max_lat) = (f64::INFINITY, f64::NEG_INFINITY);
    let (mut min_lon, mut max_lon) = (f64::INFINITY, f64::NEG_INFINITY);
    let mut length_m = 0.0;
    for (i, &(lat, lon)) in valid.iter().enumerate() {
        min_lat = min_lat.min(lat);
        max_lat = max_lat.max(lat);
        min_lon = min_lon.min(lon);
        max_lon = max_lon.max(lon);
        if i > 0 {
            length_m += haversine_m(valid[i - 1].0, valid[i - 1].1, lat, lon);
        }
    }
    let mid = valid[valid.len() / 2];
    let (h3_mid, _) = lat_lon_to_h3_i64(mid.0, mid.1).ok()?;
    let polyline6 = encode_polyline6(&valid).ok()?;

    Some(OsmRoad {
        way_id: way_id.to_string(),
        name: name.to_string(),
        name_norm: normalize_road_name(name),
        ref_code: opts
            .ref_code
            .filter(|r| !r.trim().is_empty())
            .or_else(|| extract_highway_ref(name).map(|r| r.to_uppercase())),
        highway_class: opts.highway_class.unwrap_or_else(|| "road".to_string()),
        locality: opts.locality,
        oneway: opts.oneway,
        bridge: opts.bridge,
        surface: opts.surface,
        lit: opts.lit,
        min_lat,
        max_lat,
        min_lon,
        max_lon,
        centroid_lat: mid.0,
        centroid_lon: mid.1,
        length_m: length_m.max(1.0),
        polyline6,
        h3_res9_mid: h3_mid,
    })
}

/// Highway classes that are never routable roads for this engine.
pub const EXCLUDED_HIGHWAY_CLASSES: &[&str] = &[
    "service",
    "track",
    "footway",
    "path",
    "steps",
    "cycleway",
    "construction",
    "proposed",
    "pedestrian",
    "bridleway",
    "corridor",
    "raceway",
    "elevator",
    "platform",
];

pub fn parse_oneway(tags: &serde_json::Map<String, Value>) -> i8 {
    match tags.get("oneway").and_then(Value::as_str) {
        Some("yes" | "1" | "true") => 1,
        Some("-1" | "reverse") => -1,
        _ => 0,
    }
}

/// Converts an Overpass/OSM `highway` way (tags + ordered `(lat, lon)` geometry) to a road record.
pub fn road_from_osm_way(
    way_id: i64,
    tags: &serde_json::Map<String, Value>,
    pts: &[(f64, f64)],
) -> Option<OsmRoad> {
    let hw = tags.get("highway").and_then(Value::as_str)?;
    if EXCLUDED_HIGHWAY_CLASSES.contains(&hw) {
        return None;
    }
    let tag = |k: &str| {
        tags.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    // Unnamed drivable ways (links, residential connectors) are stored under a synthetic class
    // label so the routing graph stays connected; they never match user road-name queries.
    let synthetic;
    let name = match tag("name").or_else(|| tag("ref")) {
        Some(n) => n,
        None => {
            synthetic = format!("Unnamed {}", hw.replace('_', " "));
            synthetic.as_str()
        }
    };
    let bridge = tag("bridge").is_some_and(|b| b != "no")
        || {
            let lc = name.to_lowercase();
            lc.contains("flyover") || lc.contains("overbridge") || lc.contains("bridge")
        };
    build_road_record(
        &format!("way:{way_id}"),
        name,
        pts,
        RoadBuildOpts {
            ref_code: tag("ref").map(ToString::to_string),
            highway_class: Some(hw.to_string()),
            locality: tag("addr:suburb")
                .or_else(|| tag("addr:city"))
                .map(ToString::to_string),
            oneway: parse_oneway(tags),
            bridge,
            surface: tag("surface").map(ToString::to_string),
            lit: match tag("lit") {
                Some("yes") => Some(true),
                Some("no") => Some(false),
                _ => None,
            },
        },
    )
}

fn tile_of(lat: f64, lon: f64) -> (i32, i32) {
    (
        (lat / TILE_DEG).floor() as i32,
        (lon / TILE_DEG).floor() as i32,
    )
}

fn dist_point_to_segment_deg(p: (f64, f64), a: (f64, f64), b: (f64, f64)) -> f64 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len2 = dx * dx + dy * dy;
    let t = if len2 < 1e-12 {
        0.0
    } else {
        (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / len2).clamp(0.0, 1.0)
    };
    let (cx, cy) = (a.0 + t * dx, a.1 + t * dy);
    ((p.0 - cx).powi(2) + (p.1 - cy).powi(2)).sqrt()
}

/// Lazy Overpass-backed road hydrator with per-tile coverage tracking.
pub struct RoadSource {
    http: reqwest::Client,
    memory: MemoryStore,
    endpoints: Vec<String>,
    osm_api_url: String,
    covered: StdMutex<HashSet<(i32, i32)>>,
    fetch_lock: Mutex<()>,
}

impl RoadSource {
    pub fn new(memory: MemoryStore, endpoints: Vec<String>) -> Self {
        let http = reqwest::Client::builder()
            .user_agent(OSM_USER_AGENT)
            .timeout(Duration::from_secs(90))
            .build()
            .unwrap_or_default();
        let endpoints = if endpoints.is_empty() {
            DEFAULT_OVERPASS_ENDPOINTS
                .iter()
                .map(ToString::to_string)
                .collect()
        } else {
            endpoints
        };
        Self {
            http,
            memory,
            endpoints,
            osm_api_url: "https://api.openstreetmap.org".to_string(),
            covered: StdMutex::new(HashSet::new()),
            fetch_lock: Mutex::new(()),
        }
    }

    /// Overrides the OpenStreetMap API base used when every Overpass endpoint fails.
    pub fn with_osm_api_url(mut self, url: &str) -> Self {
        self.osm_api_url = url.trim_end_matches('/').to_string();
        self
    }

    fn tiles_for(&self, points: &[(f64, f64)], pad_deg: f64) -> Vec<(i32, i32)> {
        let (mut min_lat, mut max_lat) = (f64::INFINITY, f64::NEG_INFINITY);
        let (mut min_lon, mut max_lon) = (f64::INFINITY, f64::NEG_INFINITY);
        for &(lat, lon) in points {
            min_lat = min_lat.min(lat);
            max_lat = max_lat.max(lat);
            min_lon = min_lon.min(lon);
            max_lon = max_lon.max(lon);
        }
        let (t_lo_lat, t_lo_lon) = tile_of(min_lat - pad_deg, min_lon - pad_deg);
        let (t_hi_lat, t_hi_lon) = tile_of(max_lat + pad_deg, max_lon + pad_deg);

        let mut tiles = Vec::new();
        for tl in t_lo_lat..=t_hi_lat {
            for tn in t_lo_lon..=t_hi_lon {
                tiles.push((tl, tn));
            }
        }
        if tiles.len() <= MAX_TILES_PER_REQUEST {
            return tiles;
        }

        // Large request: keep only tiles close to the waypoint polyline.
        let mut near: Vec<(f64, (i32, i32))> = tiles
            .into_iter()
            .filter_map(|(tl, tn)| {
                let c = (
                    (f64::from(tl) + 0.5) * TILE_DEG,
                    (f64::from(tn) + 0.5) * TILE_DEG,
                );
                let d = if points.len() == 1 {
                    ((c.0 - points[0].0).powi(2) + (c.1 - points[0].1).powi(2)).sqrt()
                } else {
                    points
                        .windows(2)
                        .map(|w| dist_point_to_segment_deg(c, w[0], w[1]))
                        .fold(f64::INFINITY, f64::min)
                };
                (d <= CORRIDOR_RADIUS_DEG).then_some((d, (tl, tn)))
            })
            .collect();
        near.sort_by(|a, b| a.0.total_cmp(&b.0));
        near.truncate(MAX_TILES_PER_REQUEST);
        near.into_iter().map(|(_, t)| t).collect()
    }

    /// Ensures all tiles around `points` (padded by `pad_deg`) are present in `osm_roads`.
    /// Returns the number of roads ingested by this call (0 when everything was already covered).
    pub async fn ensure_coverage(
        &self,
        points: &[(f64, f64)],
        pad_deg: f64,
    ) -> Result<usize, EngineError> {
        if points.is_empty() {
            return Ok(0);
        }
        let wanted = self.tiles_for(points, pad_deg);
        let missing_of = |this: &Self| -> Vec<(i32, i32)> {
            let guard = this.covered.lock().unwrap_or_else(|e| e.into_inner());
            wanted
                .iter()
                .copied()
                .filter(|t| !guard.contains(t))
                .collect()
        };
        if missing_of(self).is_empty() {
            return Ok(0);
        }

        // Serialize fetches so concurrent requests for overlapping corridors hit Overpass once.
        let _guard = self.fetch_lock.lock().await;
        let missing = missing_of(self);
        if missing.is_empty() {
            return Ok(0);
        }

        let (mut s, mut w) = (i32::MAX, i32::MAX);
        let (mut n, mut e) = (i32::MIN, i32::MIN);
        for &(tl, tn) in &missing {
            s = s.min(tl);
            n = n.max(tl);
            w = w.min(tn);
            e = e.max(tn);
        }
        let bbox = (
            f64::from(s) * TILE_DEG,
            f64::from(w) * TILE_DEG,
            f64::from(n + 1) * TILE_DEG,
            f64::from(e + 1) * TILE_DEG,
        );

        let roads = self.fetch_roads(bbox).await?;
        let count = roads.len();
        if count > 0 {
            self.memory.bulk_upsert_roads(roads).await?;
        }
        {
            let mut guard = self.covered.lock().unwrap_or_else(|e| e.into_inner());
            // Mark the whole fetched bbox as covered, not just the missing tiles.
            for tl in s..=n {
                for tn in w..=e {
                    guard.insert((tl, tn));
                }
            }
        }
        info!(
            roads = count,
            tiles = missing.len(),
            south = bbox.0,
            west = bbox.1,
            north = bbox.2,
            east = bbox.3,
            "hydrated OSM roads"
        );
        Ok(count)
    }

    /// Whether the database already holds roads for a tile (from the baked extract or an earlier
    /// download). Only the tile's inner area counts, so ways spilling over from a neighbouring
    /// tile do not make an empty one look covered.
    async fn has_local_roads(&self, (tl, tn): (i32, i32)) -> Result<bool, EngineError> {
        const MIN_WAYS: usize = 25;
        let (lat, lon) = (f64::from(tl) * TILE_DEG, f64::from(tn) * TILE_DEG);
        let (lo, hi) = (TILE_DEG * 0.2, TILE_DEG * 0.8);
        let found = self
            .memory
            .query_roads_by_bbox(lat + lo, lat + hi, lon + lo, lon + hi, MIN_WAYS)
            .await?;
        Ok(found.len() >= MIN_WAYS)
    }

    /// Tiles of the `(2 * radius + 1)²` square around `center` that still need downloading,
    /// nearest first.
    pub async fn missing_area_tiles(
        &self,
        center: (f64, f64),
        radius: i32,
    ) -> Result<Vec<(i32, i32)>, EngineError> {
        let (cl, cn) = tile_of(center.0, center.1);
        let mut tiles: Vec<(i32, i32)> = (-radius..=radius)
            .flat_map(|a| (-radius..=radius).map(move |b| (cl + a, cn + b)))
            .collect();
        tiles.sort_by_key(|t| (t.0 - cl).pow(2) + (t.1 - cn).pow(2));
        let mut missing = Vec::new();
        for tile in tiles {
            let fetched = self.covered.lock().unwrap_or_else(|e| e.into_inner()).contains(&tile);
            if !fetched && !self.has_local_roads(tile).await? {
                missing.push(tile);
            }
        }
        Ok(missing)
    }

    /// Downloads and stores one tile, retrying once. Returns the number of roads stored.
    pub async fn download_tile(&self, (tl, tn): (i32, i32)) -> Result<usize, EngineError> {
        let (lat, lon) = (f64::from(tl) * TILE_DEG, f64::from(tn) * TILE_DEG);
        let bbox = (lat, lon, lat + TILE_DEG, lon + TILE_DEG);
        let roads = match self.fetch_roads(bbox).await {
            Ok(roads) => roads,
            Err(err) => {
                warn!(error = %err, "map tile download failed; retrying");
                tokio::time::sleep(Duration::from_secs(5)).await;
                self.fetch_roads(bbox).await?
            }
        };
        let count = roads.len();
        if count > 0 {
            self.memory.bulk_upsert_roads(roads).await?;
        }
        self.covered.lock().unwrap_or_else(|e| e.into_inner()).insert((tl, tn));
        info!(roads = count, south = lat, west = lon, "downloaded map tile");
        Ok(count)
    }

    /// Fetches drivable highway ways in `(south, west, north, east)` from Overpass.
    pub async fn fetch_roads(
        &self,
        (south, west, north, east): (f64, f64, f64, f64),
    ) -> Result<Vec<OsmRoad>, EngineError> {
        let excl = EXCLUDED_HIGHWAY_CLASSES.join("|");
        let bbox = format!("{south:.5},{west:.5},{north:.5},{east:.5}");
        let query = format!(
            "[out:json][timeout:60];\
             way[\"highway\"][\"highway\"!~\"^({excl})$\"]({bbox});\
             out tags geom;"
        );

        let mut last_err = String::from("no Overpass endpoint configured");
        let mut empty_answers = 0;
        for endpoint in &self.endpoints {
            match self.overpass_query(endpoint, &query).await {
                Ok(body) => {
                    let roads = parse_overpass_roads(&body);
                    if !roads.is_empty() {
                        return Ok(roads);
                    }
                    // Some mirrors answer 200 with no data; only believe "no roads here" if
                    // no other endpoint failed or has data.
                    empty_answers += 1;
                }
                Err(err) => {
                    warn!(endpoint = %endpoint, error = %err, "Overpass road query failed");
                    last_err = format!("{endpoint}: {err}");
                }
            }
        }
        if empty_answers > 0 && empty_answers == self.endpoints.len() {
            return Ok(Vec::new());
        }
        // Public Overpass servers are frequently at capacity. Fail over to the OSM API
        // (real data, fetched in small concurrent tiles) before giving up.
        match self.fetch_roads_osm_api((south, west, north, east)).await {
            Ok(roads) => Ok(roads),
            Err(err) => Err(EngineError::Unavailable(format!(
                "OpenStreetMap road data unavailable (Overpass: {last_err}; OSM API: {err})"
            ))),
        }
    }

    /// Fetches roads through `GET /api/0.6/map.json` in ~2 km tiles (50k-node API limit).
    async fn fetch_roads_osm_api(
        &self,
        (south, west, north, east): (f64, f64, f64, f64),
    ) -> Result<Vec<OsmRoad>, String> {
        const SUB: f64 = 0.02;
        const MAX_SUBTILES: usize = 160;
        let mut boxes = Vec::new();
        let mut lat = south;
        while lat < north - 1e-9 {
            let mut lon = west;
            while lon < east - 1e-9 {
                boxes.push((lat, lon, (lat + SUB).min(north), (lon + SUB).min(east)));
                lon += SUB;
            }
            lat += SUB;
        }
        if boxes.len() > MAX_SUBTILES {
            return Err(format!("area too large ({} tiles)", boxes.len()));
        }

        let total_tiles = boxes.len();
        let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(6));
        let mut set = tokio::task::JoinSet::new();
        for (s, w, n, e) in boxes {
            let http = self.http.clone();
            let url = format!("{}/api/0.6/map.json", self.osm_api_url);
            let sem = sem.clone();
            set.spawn(async move {
                let _permit = sem.acquire_owned().await.ok()?;
                let resp = http
                    .get(&url)
                    .query(&[("bbox", format!("{w:.5},{s:.5},{e:.5},{n:.5}"))])
                    .send()
                    .await
                    .ok()?;
                if !resp.status().is_success() {
                    return Some(Err(format!("HTTP {}", resp.status())));
                }
                let body: Value = resp.json().await.ok()?;
                Some(Ok(parse_osm_api_roads(&body)))
            });
        }

        let (mut roads, mut ok_tiles, mut last_err) = (Vec::new(), 0usize, String::new());
        while let Some(joined) = set.join_next().await {
            match joined {
                Ok(Some(Ok(mut r))) => {
                    ok_tiles += 1;
                    roads.append(&mut r);
                }
                Ok(Some(Err(e))) => last_err = e,
                _ => last_err = "request failed".to_string(),
            }
        }
        // A partial answer would leave holes that look like coverage, so it counts as failure.
        if ok_tiles < total_tiles {
            return Err(if last_err.is_empty() { "no tiles fetched".into() } else { last_err });
        }
        // Ways crossing tile borders are returned by each tile; keep one record per way id.
        let mut seen = HashSet::new();
        roads.retain(|r| seen.insert(r.way_id.clone()));
        Ok(roads)
    }

    async fn overpass_query(&self, endpoint: &str, query: &str) -> Result<Value> {
        let resp = self
            .http
            .post(endpoint)
            .form(&[("data", query)])
            .send()
            .await
            .context("request failed")?;
        let status = resp.status();
        if !status.is_success() {
            anyhow::bail!("HTTP {status}");
        }
        let body: Value = resp.json().await.context("invalid JSON")?;
        // Overpass reports query timeouts and overload as `remark` on an HTTP 200.
        if let Some(remark) = body.get("remark").and_then(Value::as_str)
            && remark.contains("error")
        {
            anyhow::bail!("{remark}");
        }
        debug!(endpoint = %endpoint, "Overpass responded");
        Ok(body)
    }
}

/// Parses an Overpass `out tags geom;` JSON response into road records.
pub fn parse_overpass_roads(body: &Value) -> Vec<OsmRoad> {
    let Some(elements) = body.get("elements").and_then(Value::as_array) else {
        return Vec::new();
    };
    let empty = serde_json::Map::new();
    elements
        .iter()
        .filter(|el| el.get("type").and_then(Value::as_str) == Some("way"))
        .filter_map(|el| {
            let id = el.get("id").and_then(Value::as_i64)?;
            let tags = el.get("tags").and_then(Value::as_object).unwrap_or(&empty);
            let pts: Vec<(f64, f64)> = el
                .get("geometry")
                .and_then(Value::as_array)?
                .iter()
                .filter_map(|p| Some((p.get("lat")?.as_f64()?, p.get("lon")?.as_f64()?)))
                .collect();
            road_from_osm_way(id, tags, &pts)
        })
        .collect()
}

/// Parses an OSM API v0.6 `map.json` response (nodes + ways) into road records.
pub fn parse_osm_api_roads(body: &Value) -> Vec<OsmRoad> {
    let Some(elements) = body.get("elements").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut nodes: std::collections::HashMap<i64, (f64, f64)> = std::collections::HashMap::new();
    for el in elements {
        if el.get("type").and_then(Value::as_str) == Some("node")
            && let (Some(id), Some(lat), Some(lon)) = (
                el.get("id").and_then(Value::as_i64),
                el.get("lat").and_then(Value::as_f64),
                el.get("lon").and_then(Value::as_f64),
            )
        {
            nodes.insert(id, (lat, lon));
        }
    }
    let empty = serde_json::Map::new();
    elements
        .iter()
        .filter(|el| el.get("type").and_then(Value::as_str) == Some("way"))
        .filter_map(|el| {
            let id = el.get("id").and_then(Value::as_i64)?;
            let tags = el.get("tags").and_then(Value::as_object).unwrap_or(&empty);
            let pts: Vec<(f64, f64)> = el
                .get("nodes")
                .and_then(Value::as_array)?
                .iter()
                .filter_map(|n| nodes.get(&n.as_i64()?).copied())
                .collect();
            road_from_osm_way(id, tags, &pts)
        })
        .collect()
}
