//! Live OpenStreetMap hydration for the workbench: resolves place names, roads/junctions,
//! POI queries and the area around a dropped pin into `locationd`'s own SQLite store.
//!
//! This is the pure-Rust replacement for the former TypeScript `osm_sync.ts` / `osm_roads_sync.ts`
//! sidecars, which wrote into `location.db` out-of-process.

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::sync::Mutex;
use tracing::{debug, warn};

use crate::executor::normalize::{
    extract_highway_ref, extract_road_number, is_junction_query, parse_landmark_road_phrase,
    split_via_chain,
};
use crate::memory::{MemoryStore, lat_lon_to_h3_i64};
use crate::ports::EngineError;
use crate::road_source::{
    OSM_USER_AGENT, RoadBuildOpts, build_road_record, road_from_osm_way,
};
use crate::types::{OsmPoi, OsmRoad};

const SEED_POIS_JSON: &str = include_str!("seed_pois.json");

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MapPoi {
    pub osm_id: String,
    pub name: String,
    pub category: String,
    pub lat: f64,
    pub lon: f64,
    #[serde(default)]
    pub tags: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BuildingFootprint {
    pub osm_id: String,
    pub name: String,
    #[serde(rename = "buildingType")]
    pub building_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub levels: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    /// `[lat, lon]` ring for Leaflet polygons.
    pub coordinates: Vec<[f64; 2]>,
}

#[derive(Debug, Clone, Serialize)]
pub struct OsmSyncResult {
    pub source: &'static str,
    pub center: Value,
    #[serde(rename = "poisIngested")]
    pub pois_ingested: usize,
    pub pois: Vec<MapPoi>,
    pub buildings: Vec<BuildingFootprint>,
    pub note: String,
}

#[derive(Default)]
pub(super) struct OsmBox {
    pub(super) pois: Vec<MapPoi>,
    buildings: Vec<BuildingFootprint>,
    roads: Vec<OsmRoad>,
    junctions: Vec<MapPoi>,
}

pub struct OsmHydrator {
    pub(super) http: reqwest::Client,
    memory: MemoryStore,
    nominatim_url: String,
    osm_api_url: String,
    min_interval: Duration,
    last_call: Mutex<Option<Instant>>,
    /// Nearby lookups answered recently, so repeat searches skip the throttled public server.
    recent_queries: std::sync::Mutex<std::collections::HashMap<String, Instant>>,
    /// Names looked up online recently, found or not.
    asked_names: std::sync::Mutex<std::collections::HashMap<String, Instant>>,
    enabled: bool,
    pub(super) photon_url: String,
    pub(super) overpass_urls: Vec<String>,
    /// Where all named places were downloaded, and when.
    pub(super) areas: std::sync::Mutex<Vec<super::places::Area>>,
    pub(super) place_download: Mutex<()>,
    /// Nominatim turned us away; ask the second name server until then.
    refused_until: std::sync::Mutex<Option<Instant>>,
}

/// Nominatim country restriction: keeps searches in India and its neighbours while the user is there.
fn country_filter(near: Option<(f64, f64)>) -> Option<(&'static str, String)> {
    near.is_none_or(|(lat, lon)| (6.0..=37.0).contains(&lat) && (68.0..=97.5).contains(&lon))
        .then(|| ("countrycodes", "in,np,bd,lk,bt,pk".to_string()))
}

pub fn seed_pois() -> Vec<MapPoi> {
    serde_json::from_str(SEED_POIS_JSON).unwrap_or_default()
}

fn str_tag<'a>(tags: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    tags.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn tags_to_map(v: Option<&Value>) -> Map<String, Value> {
    v.and_then(Value::as_object).cloned().unwrap_or_default()
}

pub(super) fn normalize_osm_category(tags: &Map<String, Value>) -> Option<&'static str> {
    let t = |k: &str| str_tag(tags, k);
    let shop = t("shop");
    let amenity = t("amenity");
    if matches!(shop, Some("supermarket" | "convenience" | "greengrocer")) {
        return Some("supermarket");
    }
    if amenity == Some("pharmacy") || t("healthcare") == Some("pharmacy") || shop == Some("chemist")
    {
        return Some("pharmacy");
    }
    if matches!(amenity, Some("fuel" | "charging_station")) {
        return Some("fuel");
    }
    if matches!(amenity, Some("hospital" | "clinic" | "doctors")) {
        return Some("hospital");
    }
    if matches!(amenity, Some("cafe" | "restaurant" | "fast_food")) {
        return Some("cafe");
    }
    if matches!(amenity, Some("bank" | "atm")) {
        return Some("bank");
    }
    if amenity == Some("parking") {
        return Some("parking");
    }
    if matches!(amenity, Some("school" | "college" | "university")) {
        return Some("school");
    }
    if amenity == Some("place_of_worship") {
        return Some("landmark");
    }
    if shop == Some("florist") {
        return Some("florist");
    }
    if shop == Some("bakery") {
        return Some("bakery");
    }
    if matches!(shop, Some("mall" | "department_store")) {
        return Some("mall");
    }
    if shop.is_some() {
        return Some("shop");
    }
    if t("railway") == Some("station") || t("public_transport") == Some("station") {
        return Some("station");
    }
    if t("place").is_some() {
        return Some("place");
    }
    if matches!(t("tourism"), Some("hotel" | "guest_house" | "hostel")) {
        return Some("hotel");
    }
    if t("tourism").is_some() {
        return Some("landmark");
    }
    if t("leisure") == Some("park") {
        return Some("park");
    }
    if t("office").is_some() {
        return Some("office");
    }
    None
}

fn viewbox(lat: f64, lon: f64, deg: f64) -> String {
    format!(
        "{:.4},{:.4},{:.4},{:.4}",
        lon - deg,
        lat + deg,
        lon + deg,
        lat - deg
    )
}

pub(super) fn hit_f64(hit: &Value, key: &str) -> Option<f64> {
    match hit.get(key)? {
        Value::String(s) => s.parse().ok(),
        Value::Number(n) => n.as_f64(),
        _ => None,
    }
    .filter(|v: &f64| v.is_finite())
}

pub(super) fn hit_str<'a>(hit: &'a Value, key: &str) -> Option<&'a str> {
    hit.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub(super) fn hit_name(hit: &Value, fallback: &str) -> String {
    hit_str(hit, "name")
        .map(ToString::to_string)
        .or_else(|| {
            hit_str(hit, "display_name")
                .and_then(|d| d.split(',').next())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| fallback.to_string())
}

fn hit_key(hit: &Value, default_type: &str) -> String {
    let osm_type = hit_str(hit, "osm_type").unwrap_or(default_type);
    let id = hit
        .get("osm_id")
        .and_then(Value::as_i64)
        .map(|i| i.to_string())
        .unwrap_or_else(|| {
            format!(
                "{}_{}",
                hit_str(hit, "lat").unwrap_or("0"),
                hit_str(hit, "lon").unwrap_or("0")
            )
        });
    format!("{osm_type}:{id}")
}

fn replace_ci(haystack: &str, pat: &str, with: &str) -> String {
    let lower = haystack.to_lowercase();
    let pat_l = pat.to_lowercase();
    let mut out = String::with_capacity(haystack.len());
    let mut i = 0;
    while let Some(pos) = lower[i..].find(&pat_l) {
        out.push_str(&haystack[i..i + pos]);
        out.push_str(with);
        i += pos + pat_l.len();
    }
    out.push_str(&haystack[i..]);
    out
}

/// Indian-OSM naming variants: "Ashok Nagar, Road Number 1" → "Ashok Nagar Road No. 1" etc.
fn road_query_variants(trimmed: &str, hw_ref: Option<&str>) -> Vec<String> {
    fn number_to(s: &str, dotted: bool) -> String {
        // "road number 1" -> "Road No. 1"/"Road No 1"; "number 1" -> "No. 1"/"No 1"
        let no = if dotted { "No." } else { "No" };
        let mut out = String::new();
        let lower = s.to_lowercase();
        let mut i = 0;
        let bytes = lower.as_bytes();
        while i < lower.len() {
            let rest = &lower[i..];
            if let Some(after) = rest.strip_prefix("road number") {
                out.push_str(&format!("Road {no}"));
                i += "road number".len();
                let _ = after;
                continue;
            }
            if let Some(_after) = rest.strip_prefix("number") {
                // Only treat as a road number when followed by digits.
                let tail = rest["number".len()..].trim_start();
                if tail.chars().next().is_some_and(|c| c.is_ascii_digit()) {
                    out.push_str(no);
                    i += "number".len();
                    continue;
                }
            }
            let ch = s[i..].chars().next().unwrap_or(' ');
            out.push(ch);
            i += ch.len_utf8();
            let _ = bytes;
        }
        out
    }

    let mut variants: Vec<String> = Vec::new();
    let mut add = |v: String| {
        let clean = v.split_whitespace().collect::<Vec<_>>().join(" ");
        if !clean.is_empty() && !variants.iter().any(|x| x.eq_ignore_ascii_case(&clean)) {
            variants.push(clean);
        }
    };

    let expanded = replace_ci(&replace_ci(trimmed, " ngr", " Nagar"), "chwk", "Chowk");
    add(number_to(&expanded, true).replace(',', " "));
    add(number_to(trimmed, false).replace(',', " "));
    if let Some(r) = hw_ref
        && r.len() > 2
    {
        let (prefix, digits) = r.split_at(2);
        add(format!("{prefix}-{digits}"));
        add(format!("{prefix} {digits}"));
    }
    if trimmed.contains(',') {
        let parts: Vec<&str> = trimmed
            .split(',')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .collect();
        if parts.len() >= 2 {
            add(format!("{} {}", number_to(parts[1], true), parts[0]));
        }
    }
    add(trimmed.to_string());
    variants
}

fn asked_key(kind: &str, name: &str, near: Option<(f64, f64)>) -> String {
    let (lat, lon) = near.unwrap_or_default();
    format!("{kind}|{}|{lat:.1}|{lon:.1}", name.to_lowercase())
}

/// How long a nearby lookup is trusted before asking the public server again.
const QUERY_REUSE: Duration = Duration::from_secs(60 * 60);
/// How long to leave Nominatim alone after it refused us.
const REFUSED_PAUSE: Duration = Duration::from_secs(10 * 60);
/// Shorter for names: an empty answer may only mean the server was unreachable.
const NAME_REUSE: Duration = Duration::from_secs(10 * 60);

impl OsmHydrator {
    pub fn new(
        memory: MemoryStore,
        nominatim_url: &str,
        photon_url: &str,
        osm_api_url: &str,
        overpass_urls: Vec<String>,
        min_interval_ms: u64,
        enabled: bool,
    ) -> Self {
        let http = reqwest::Client::builder()
            .user_agent(OSM_USER_AGENT)
            .build()
            .unwrap_or_default();
        Self {
            http,
            memory,
            nominatim_url: nominatim_url.trim_end_matches('/').to_string(),
            osm_api_url: osm_api_url.trim_end_matches('/').to_string(),
            min_interval: Duration::from_millis(min_interval_ms),
            last_call: Mutex::new(None),
            recent_queries: std::sync::Mutex::default(),
            asked_names: std::sync::Mutex::default(),
            enabled,
            photon_url: photon_url.trim_end_matches('/').to_string(),
            overpass_urls,
            areas: std::sync::Mutex::default(),
            place_download: Mutex::default(),
            refused_until: std::sync::Mutex::default(),
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Honors the public Nominatim usage policy (one request at a time, spaced apart).
    async fn throttle(&self) {
        let mut last = self.last_call.lock().await;
        if let Some(prev) = *last {
            let elapsed = prev.elapsed();
            if elapsed < self.min_interval {
                tokio::time::sleep(self.min_interval - elapsed).await;
            }
        }
        *last = Some(Instant::now());
    }

    /// Asks Nominatim, then Photon when that one does not answer. `None`: neither did, which is not
    /// the same as "no such place".
    pub(super) async fn name_search(&self, params: &[(&str, String)], timeout_ms: u64) -> Option<Vec<Value>> {
        if !self.enabled {
            return Some(Vec::new());
        }
        let timeout = Duration::from_millis(timeout_ms);
        if let Some(body) = self.nominatim_get("search", params, timeout).await
            && let Value::Array(rows) = body
        {
            return Some(rows);
        }
        self.photon_search(params, timeout).await
    }

    async fn nominatim_get(
        &self,
        path: &str,
        params: &[(&str, String)],
        timeout: Duration,
    ) -> Option<Value> {
        let refused = || self.refused_until.lock().unwrap_or_else(|p| p.into_inner());
        self.throttle().await;
        if refused().is_some_and(|until| Instant::now() < until) {
            return None;
        }
        let mut query: Vec<(&str, String)> = vec![("format", "jsonv2".to_string())];
        query.extend(params.iter().map(|(k, v)| (*k, v.clone())));
        let url = format!("{}/{path}", self.nominatim_url);
        match self.http.get(&url).query(&query).timeout(timeout).send().await {
            Ok(r) if r.status().is_success() => r.json().await.ok(),
            Ok(r) => {
                warn!(status = %r.status(), "Nominatim refused");
                if matches!(r.status().as_u16(), 403 | 429) {
                    *refused() = Some(Instant::now() + REFUSED_PAUSE);
                }
                None
            }
            Err(err) => {
                warn!(error = %err, "Nominatim failed");
                None
            }
        }
    }

    /// Resolves a city or region anywhere in the world to `(lat, lon, display name)`.
    pub async fn geocode_area(&self, place: &str) -> Option<(f64, f64, String)> {
        let params = [("limit", "1".to_string()), ("q", place.to_string())];
        let hit = self.name_search(&params, 6000).await?.into_iter().next()?;
        let name = hit_str(&hit, "display_name").unwrap_or(place).to_string();
        Some((hit_f64(&hit, "lat")?, hit_f64(&hit, "lon")?, name))
    }

    // ----- SQLite bridge -------------------------------------------------------------------

    pub async fn upsert_pois(&self, pois: &[MapPoi]) -> usize {
        let rows: Vec<OsmPoi> = pois
            .iter()
            .filter(|p| p.lat.is_finite() && p.lon.is_finite() && !p.name.trim().is_empty())
            .filter_map(|p| {
                let (h9, h10) = lat_lon_to_h3_i64(p.lat, p.lon).ok()?;
                Some(OsmPoi {
                    osm_id: p.osm_id.clone(),
                    name: p.name.trim().to_string(),
                    category: p.category.clone(),
                    raw_tags_json: serde_json::to_string(&p.tags).unwrap_or_else(|_| "{}".into()),
                    lat: p.lat,
                    lon: p.lon,
                    h3_res9: h9,
                    h3_res10: h10,
                })
            })
            .collect();
        if rows.is_empty() {
            return 0;
        }
        match self.memory.bulk_upsert_pois(rows).await {
            Ok(n) => n,
            Err(err) => {
                warn!(error = %err, "failed to upsert POIs");
                0
            }
        }
    }

    pub async fn upsert_roads(&self, roads: Vec<OsmRoad>) -> usize {
        if roads.is_empty() {
            return 0;
        }
        match self.memory.bulk_upsert_roads(roads).await {
            Ok(n) => n,
            Err(err) => {
                warn!(error = %err, "failed to upsert roads");
                0
            }
        }
    }

    pub async fn list_pois(&self, limit: usize, near: Option<(f64, f64)>) -> Vec<MapPoi> {
        match self.memory.list_pois_near(limit, near).await {
            Ok(rows) => rows
                .into_iter()
                .map(|r| MapPoi {
                    osm_id: r.osm_id,
                    name: r.name,
                    category: r.category,
                    lat: r.lat,
                    lon: r.lon,
                    tags: serde_json::from_str(&r.raw_tags_json).unwrap_or_default(),
                })
                .collect(),
            Err(err) => {
                warn!(error = %err, "failed to list POIs");
                Vec::new()
            }
        }
    }

    /// True when this name was already looked up online around here; whatever came back is stored.
    fn asked_lately(&self, kind: &str, name: &str, near: Option<(f64, f64)>) -> bool {
        let key = asked_key(kind, name, near);
        let mut asked = self.asked_names.lock().unwrap_or_else(|p| p.into_inner());
        asked.retain(|_, at| at.elapsed() < NAME_REUSE);
        if asked.contains_key(&key) {
            return true;
        }
        asked.insert(key, Instant::now());
        false
    }

    /// The servers did not answer, so the name may be asked for again at once.
    fn forget_asked(&self, kind: &str, name: &str, near: Option<(f64, f64)>) {
        let mut asked = self.asked_names.lock().unwrap_or_else(|p| p.into_inner());
        asked.remove(&asked_key(kind, name, near));
    }

    // ----- Place resolution ----------------------------------------------------------------

    /// Ensures `place_query` exists in `osm_pois` / the personal overlay; otherwise resolves it via
    /// Nominatim (biased to ~38 km around `near` first, then all-India) and stores the hits.
    pub async fn ensure_place(&self, place_query: &str, near: Option<(f64, f64)>) -> bool {
        let trimmed = place_query.trim();
        if trimmed.is_empty() || is_lat_lon_literal(trimmed) {
            return false;
        }
        if self.memory.overlay_label_exists(trimmed).await.unwrap_or(false) {
            return true;
        }
        let local = near.map(|(lat, lon)| (lat, lon, 0.6));
        if self.memory.poi_name_exists(trimmed, local).await.unwrap_or(false) {
            return true;
        }
        if !self.enabled || self.asked_lately("place", trimmed, near) {
            return false;
        }

        let variants = road_query_variants(trimmed, None);
        let search = |q: String, bounded: Option<(f64, f64)>| async move {
            let mut p: Vec<(&str, String)> = vec![("limit", "3".to_string()), ("q", q)];
            p.extend(country_filter(near));
            if let Some((lat, lon)) = bounded {
                p.push(("bounded", "1".to_string()));
                p.push(("viewbox", viewbox(lat, lon, 0.35)));
            }
            self.name_search(&p, 4000).await
        };

        let mut results: Vec<Value> = Vec::new();
        let mut unanswered = false;
        if near.is_some() {
            for v in &variants {
                let answer = search(v.clone(), near).await;
                unanswered |= answer.is_none();
                results = answer.unwrap_or_default();
                if !results.is_empty() {
                    break;
                }
            }
        }
        if results.is_empty() {
            for v in variants.iter().take(2) {
                let answer = search(v.clone(), None).await;
                unanswered |= answer.is_none();
                results = answer.unwrap_or_default();
                if !results.is_empty() {
                    break;
                }
            }
        }
        if results.is_empty() {
            if unanswered {
                self.forget_asked("place", trimmed, near);
            }
            return false;
        }

        let mut to_insert = Vec::new();
        for item in &results {
            let (Some(lat), Some(lon)) = (hit_f64(item, "lat"), hit_f64(item, "lon")) else {
                continue;
            };
            let best = hit_name(item, trimmed);
            let name = if trimmed.eq_ignore_ascii_case(&best) {
                best.clone()
            } else {
                format!("{trimmed} ({best})")
            };
            let mut kind = Map::new();
            if let (Some(k), Some(v)) = (hit_str(item, "category"), hit_str(item, "type")) {
                kind.insert(k.to_string(), json!(v));
            }
            let category = normalize_osm_category(&kind).unwrap_or("place").to_string();
            let mut tags = Map::new();
            tags.insert("name".into(), json!(best));
            tags.insert("query_hint".into(), json!(trimmed));
            tags.insert(
                "display_name".into(),
                json!(hit_str(item, "display_name").unwrap_or(&best)),
            );
            tags.insert("source".into(), json!("nominatim_in"));
            to_insert.push(MapPoi {
                osm_id: format!("nominatim:{}", hit_key(item, "node")),
                name,
                category,
                lat,
                lon,
                tags,
            });
        }
        if to_insert.is_empty() {
            return false;
        }
        self.upsert_pois(&to_insert).await > 0
    }

    /// Hydrates one road/junction/landmark-anchored phrase.
    async fn hydrate_single_road_or_junction(&self, query: &str, near: Option<(f64, f64)>) -> bool {
        let trimmed = query.trim();
        if trimmed.is_empty() || !self.enabled || self.asked_lately("road", trimmed, near) {
            return false;
        }

        // "road beside Ashok Nagar Park": resolve the anchor, then pull named roads around it.
        if let Some((_, anchor)) = parse_landmark_road_phrase(trimmed) {
            self.ensure_place(&anchor, near).await;
            if let Ok(Some((alat, alon))) = self.memory.lookup_poi_coords(&anchor).await {
                self.hydrate_box(alat, alon, 0.0045).await;
                return true;
            }
        }

        let requested_num = extract_road_number(trimmed);
        let hw_ref = extract_highway_ref(trimmed);
        let variants = road_query_variants(trimmed, hw_ref.as_deref());

        let fetch = |q: String, bounded: Option<(f64, f64)>| async move {
            let mut p: Vec<(&str, String)> = vec![
                ("polygon_geojson", "1".to_string()),
                ("limit", "10".to_string()),
                ("q", q),
            ];
            p.extend(country_filter(near));
            if let Some((lat, lon)) = bounded {
                p.push(("bounded", "1".to_string()));
                p.push(("viewbox", viewbox(lat, lon, 0.35)));
            }
            self.name_search(&p, 4500).await.unwrap_or_default()
        };

        let good_highway = |collected: &[Value]| {
            collected.iter().any(|h| {
                if hit_str(h, "category") != Some("highway") {
                    return false;
                }
                match &requested_num {
                    None => true,
                    Some(n) => {
                        extract_road_number(&hit_name(h, "")).as_deref() == Some(n.as_str())
                    }
                }
            })
        };

        let mut collected: Vec<Value> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut add = |hits: Vec<Value>, collected: &mut Vec<Value>| {
            for h in hits {
                if seen.insert(hit_key(&h, "way")) {
                    collected.push(h);
                }
            }
        };

        if near.is_some() {
            for v in variants.iter().take(3) {
                add(fetch(v.clone(), near).await, &mut collected);
                if good_highway(&collected) && collected.len() >= 2 {
                    break;
                }
            }
        }
        if collected.is_empty() {
            for v in variants.iter().take(2) {
                add(fetch(v.clone(), None).await, &mut collected);
                if !collected.is_empty() {
                    break;
                }
            }
        }

        let mut roads: Vec<OsmRoad> = Vec::new();
        let mut pois: Vec<MapPoi> = Vec::new();
        let junction_query = is_junction_query(trimmed);

        for h in &collected {
            let name = hit_name(h, trimmed);
            let hit_num = extract_road_number(&name);
            if let (Some(req), Some(hit)) = (&requested_num, &hit_num)
                && req != hit
            {
                continue; // never confuse Road No. 1 with Road No. 2
            }
            let (Some(lat), Some(lon)) = (hit_f64(h, "lat"), hit_f64(h, "lon")) else {
                continue;
            };

            let mut line_groups: Vec<Vec<(f64, f64)>> = Vec::new();
            if let Some(geo) = h.get("geojson") {
                let to_line = |arr: &Value| -> Vec<(f64, f64)> {
                    arr.as_array()
                        .map(|pts| {
                            pts.iter()
                                .filter_map(|c| {
                                    let c = c.as_array()?;
                                    Some((c.get(1)?.as_f64()?, c.first()?.as_f64()?))
                                })
                                .collect()
                        })
                        .unwrap_or_default()
                };
                match geo.get("type").and_then(Value::as_str) {
                    Some("LineString") => {
                        if let Some(c) = geo.get("coordinates") {
                            line_groups.push(to_line(c));
                        }
                    }
                    Some("MultiLineString") => {
                        if let Some(segs) = geo.get("coordinates").and_then(Value::as_array) {
                            for seg in segs {
                                let l = to_line(seg);
                                if l.len() >= 2 {
                                    line_groups.push(l);
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }

            let osm_id = h.get("osm_id").and_then(Value::as_i64);
            if !line_groups.is_empty()
                && (hit_str(h, "category") == Some("highway") || !junction_query)
            {
                let multi = line_groups.len() > 1;
                for (idx, pts) in line_groups.iter().enumerate() {
                    let way_id = format!(
                        "way:{}{}",
                        osm_id.map_or_else(|| chrono::Utc::now().timestamp_millis().to_string(), |i| i.to_string()),
                        if multi { format!("_{idx}") } else { String::new() }
                    );
                    let locality = hit_str(h, "display_name").map(|d| {
                        d.split(',')
                            .skip(1)
                            .take(2)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .collect::<Vec<_>>()
                            .join(", ")
                    });
                    let lc = name.to_lowercase();
                    if let Some(rec) = build_road_record(
                        &way_id,
                        &name,
                        pts,
                        RoadBuildOpts {
                            ref_code: hw_ref.as_ref().map(|r| r.to_uppercase()),
                            highway_class: Some(hit_str(h, "type").unwrap_or("road").to_string()),
                            locality: locality.filter(|s| !s.is_empty()),
                            bridge: lc.contains("flyover")
                                || lc.contains("overbridge")
                                || lc.contains("bridge"),
                            ..Default::default()
                        },
                    ) {
                        roads.push(rec);
                    }
                }
            } else {
                let is_junc = junction_query || is_junction_query(&name);
                let mut tags = Map::new();
                tags.insert("name".into(), json!(name));
                tags.insert("query_hint".into(), json!(trimmed.to_lowercase()));
                tags.insert(
                    "display_name".into(),
                    json!(hit_str(h, "display_name").unwrap_or(&name)),
                );
                tags.insert("source".into(), json!("nominatim_in"));
                pois.push(MapPoi {
                    osm_id: format!("{}:{}", if is_junc { "junc" } else { "nom" }, hit_key(h, "node")),
                    name: name.clone(),
                    category: if is_junc {
                        "junction"
                    } else if hit_str(h, "category") == Some("highway") {
                        "road"
                    } else {
                        "place"
                    }
                    .to_string(),
                    lat,
                    lon,
                    tags,
                });
            }
        }

        let mut inserted = 0;
        inserted += self.upsert_roads(roads).await;
        inserted += self.upsert_pois(&pois).await;
        inserted > 0
    }

    /// Hydrates a `via_roads`/`avoid_places` entry, including `->` chains and landmark phrases.
    pub async fn ensure_road_or_junction(&self, query: &str, near: Option<(f64, f64)>) -> bool {
        let segments = split_via_chain(query);
        let mut any = false;
        for seg in segments.iter().take(5) {
            if self.hydrate_single_road_or_junction(seg, near).await {
                any = true;
            }
        }
        any
    }

    /// Hydrates all spatial entities named in an `execute` intent before it reaches the engine.
    pub async fn hydrate_spatial_intent(&self, args: &Value, pin: (f64, f64)) -> bool {
        let near = Some(pin);
        let mut any = false;
        let strings = |key: &str, take: usize| -> Vec<String> {
            args.get(key)
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .take(take)
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default()
        };

        for r in strings("via_roads", 5) {
            any |= self.ensure_road_or_junction(&r, near).await;
        }
        for a in strings("via_areas", 4) {
            any |= self.ensure_place(&a, near).await;
        }
        for p in strings("avoid_places", 5) {
            any |= self.ensure_road_or_junction(&p, near).await;
            any |= self.ensure_place(&p, near).await;
        }
        if let Some(stops) = args.get("stops").and_then(Value::as_array) {
            for stop in stops.iter().take(5) {
                for field in ["near", "before_via", "after_via"] {
                    if let Some(val) = stop
                        .get(field)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        any |= self.ensure_place(val, near).await;
                        any |= self.ensure_road_or_junction(val, near).await;
                    }
                }
            }
        }
        any
    }

    // ----- OSM API v0.6 bounding box ---------------------------------------------------------

    pub(super) async fn fetch_osm_box(&self, lat: f64, lon: f64, half_deg: f64) -> Option<OsmBox> {
        if !self.enabled {
            return None;
        }
        let d_lat = half_deg;
        let d_lon = half_deg / (lat.to_radians().cos()).max(0.25);
        let bbox = format!(
            "{:.5},{:.5},{:.5},{:.5}",
            lon - d_lon,
            lat - d_lat,
            lon + d_lon,
            lat + d_lat
        );
        let res = self
            .http
            .get(format!("{}/api/0.6/map.json", self.osm_api_url))
            .query(&[("bbox", bbox)])
            .timeout(Duration::from_secs(10))
            .send()
            .await;
        let data: Value = match res {
            Ok(r) if r.status().is_success() => r.json().await.ok()?,
            Ok(r) => {
                debug!(status = %r.status(), "OSM map API returned non-success");
                return None;
            }
            Err(err) => {
                debug!(error = %err, "OSM map API request failed");
                return None;
            }
        };
        let elements = data.get("elements")?.as_array()?;

        let mut out = OsmBox::default();
        let mut node_coords: std::collections::HashMap<i64, (f64, f64)> =
            std::collections::HashMap::new();

        for el in elements {
            if el.get("type").and_then(Value::as_str) != Some("node") {
                continue;
            }
            let (Some(id), Some(nlat), Some(nlon)) = (
                el.get("id").and_then(Value::as_i64),
                el.get("lat").and_then(Value::as_f64),
                el.get("lon").and_then(Value::as_f64),
            ) else {
                continue;
            };
            node_coords.insert(id, (nlat, nlon));
            let tags = tags_to_map(el.get("tags"));
            let Some(name) = str_tag(&tags, "name").map(ToString::to_string) else {
                continue;
            };
            out.pois.push(MapPoi {
                osm_id: format!("node:{id}"),
                name: super::places::shown_name(&tags).unwrap_or_else(|| name.clone()),
                category: normalize_osm_category(&tags).unwrap_or("landmark").to_string(),
                lat: nlat,
                lon: nlon,
                tags: tags.clone(),
            });
            let hw = str_tag(&tags, "highway");
            if tags.contains_key("junction")
                || matches!(hw, Some("mini_roundabout" | "traffic_signals"))
                || is_junction_query(&name)
            {
                out.junctions.push(MapPoi {
                    osm_id: format!("node:{id}"),
                    name,
                    category: "junction".to_string(),
                    lat: nlat,
                    lon: nlon,
                    tags,
                });
            }
        }

        for el in elements {
            if el.get("type").and_then(Value::as_str) != Some("way") {
                continue;
            }
            let Some(id) = el.get("id").and_then(Value::as_i64) else {
                continue;
            };
            let Some(node_ids) = el.get("nodes").and_then(Value::as_array) else {
                continue;
            };
            let tags = tags_to_map(el.get("tags"));
            let coords: Vec<(f64, f64)> = node_ids
                .iter()
                .filter_map(Value::as_i64)
                .filter_map(|n| node_coords.get(&n).copied())
                .collect();

            if tags.contains_key("highway") && coords.len() >= 2 {
                if let Some(rec) = road_from_osm_way(id, &tags, &coords) {
                    out.roads.push(rec);
                }
            }

            if node_ids.len() < 3 || coords.len() < 3 {
                continue;
            }

            if let Some(btype) = str_tag(&tags, "building") {
                let address = ["addr:housenumber", "addr:street", "addr:city"]
                    .iter()
                    .filter_map(|k| str_tag(&tags, k))
                    .collect::<Vec<_>>()
                    .join(", ");
                out.buildings.push(BuildingFootprint {
                    osm_id: format!("way:{id}"),
                    name: str_tag(&tags, "name")
                        .map(ToString::to_string)
                        .unwrap_or_else(|| {
                            if btype == "yes" { "Building".into() } else { btype.to_string() }
                        }),
                    building_type: btype.to_string(),
                    levels: str_tag(&tags, "building:levels").map(ToString::to_string),
                    address: (!address.is_empty()).then_some(address),
                    coordinates: coords.iter().map(|&(a, b)| [a, b]).collect(),
                });
            }

            if let Some(name) = str_tag(&tags, "name")
                && ["building", "amenity", "shop", "leisure", "tourism"]
                    .iter()
                    .any(|k| tags.contains_key(*k))
            {
                let n = coords.len() as f64;
                out.pois.push(MapPoi {
                    osm_id: format!("way:{id}"),
                    name: super::places::shown_name(&tags).unwrap_or_else(|| name.to_string()),
                    category: normalize_osm_category(&tags).unwrap_or("landmark").to_string(),
                    lat: coords.iter().map(|c| c.0).sum::<f64>() / n,
                    lon: coords.iter().map(|c| c.1).sum::<f64>() / n,
                    tags,
                });
            }
        }
        Some(out)
    }

    /// Ingests named/ref-tagged roads and junction POIs found in a small OSM box.
    pub async fn hydrate_box(&self, lat: f64, lon: f64, half_deg: f64) -> usize {
        let Some(b) = self.fetch_osm_box(lat, lon, half_deg).await else {
            return 0;
        };
        self.upsert_pois(&b.junctions).await;
        self.upsert_roads(b.roads).await
    }

    // ----- Pin sync ---------------------------------------------------------------------------

    async fn regional_pois(&self, lat: f64, lon: f64) -> Vec<MapPoi> {
        let vb = viewbox(lat, lon, 0.14);
        let mut merged = Vec::new();
        for (q, category) in [
            ("pharmacy", "pharmacy"),
            ("hospital", "hospital"),
            ("supermarket", "supermarket"),
            ("fuel", "fuel"),
            ("cafe", "cafe"),
        ] {
            let rows = self
                .name_search(
                    &[
                        ("bounded", "1".into()),
                        ("viewbox", vb.clone()),
                        ("limit", "4".into()),
                        ("q", q.to_string()),
                    ],
                    4500,
                )
                .await
                .unwrap_or_default();
            for item in rows {
                let (Some(plat), Some(plon)) = (hit_f64(&item, "lat"), hit_f64(&item, "lon"))
                else {
                    continue;
                };
                let name = hit_name(&item, "");
                if name.is_empty() {
                    continue;
                }
                let id = item
                    .get("osm_id")
                    .and_then(Value::as_i64)
                    .map(|i| i.to_string())
                    .unwrap_or_else(|| format!("{plat:.4}_{plon:.4}"));
                let mut tags = Map::new();
                tags.insert("name".into(), json!(name));
                tags.insert(
                    "display_name".into(),
                    json!(hit_str(&item, "display_name").unwrap_or(&name)),
                );
                tags.insert("source".into(), json!("nominatim_regional"));
                merged.push(MapPoi {
                    osm_id: format!("nom:{category}:{id}"),
                    name,
                    category: category.to_string(),
                    lat: plat,
                    lon: plon,
                    tags,
                });
            }
        }
        merged
    }

    /// Fetches live OSM building footprints + POIs + roads around `(lat, lon)`, widening the box
    /// for sparse (campus / rural) areas, and stores them in SQLite.
    pub async fn sync_live_osm_around_point(&self, lat: f64, lon: f64) -> OsmSyncResult {
        let center = json!({ "lat": lat, "lon": lon });
        if !self.enabled {
            return OsmSyncResult {
                source: "osm_disabled",
                center,
                pois_ingested: 0,
                pois: self.list_pois(160, Some((lat, lon))).await,
                buildings: Vec::new(),
                note: "Live OSM hydration disabled; showing stored POIs.".to_string(),
            };
        }

        let (small, reverse) = tokio::join!(
            self.fetch_osm_box(lat, lon, 0.0024),
            self.reverse_locality(lat, lon)
        );

        let mut pois: Vec<MapPoi> = Vec::new();
        let mut roads: Vec<OsmRoad> = Vec::new();
        let mut buildings: Vec<BuildingFootprint> = Vec::new();
        let mut live_ok = false;

        let reverse_locality = reverse.as_ref().map(|r| r.1.clone()).unwrap_or_default();
        if let Some((poi, _)) = reverse {
            pois.push(MapPoi {
                osm_id: format!("place:rev:{lat:.4}_{lon:.4}"),
                ..poi
            });
        }

        if let Some(b) = small {
            live_ok = true;
            pois.extend(b.pois);
            roads.extend(b.roads);
            buildings = b.buildings;
        }

        if buildings.len() < 8 || pois.len() < 10 {
            let wide = if buildings.len() < 8 {
                self.fetch_osm_box(lat, lon, 0.012).await
            } else {
                None
            };
            let regional = if pois.len() < 10 {
                self.regional_pois(lat, lon).await
            } else {
                Vec::new()
            };
            if let Some(w) = wide {
                live_ok = true;
                pois.extend(w.pois);
                roads.extend(w.roads);
                if w.buildings.len() > buildings.len() {
                    buildings = w.buildings;
                }
            }
            if !regional.is_empty() {
                live_ok = true;
                pois.extend(regional);
            }
        }

        let list_near = Some((lat, lon));
        if live_ok {
            let ingested = self.upsert_pois(&pois).await;
            self.upsert_roads(roads).await;
            let area = if reverse_locality.is_empty() {
                String::new()
            } else {
                format!(" near {reverse_locality}")
            };
            let shown = buildings.len().min(180);
            buildings.truncate(180);
            return OsmSyncResult {
                source: "osm_v06_live",
                center,
                pois_ingested: ingested,
                pois: self.list_pois(160, list_near).await,
                buildings,
                note: format!(
                    "Live OSM{area}: {ingested} POIs ingested into SQLite + {shown} 2D building footprints."
                ),
            };
        }

        let ingested = self.upsert_pois(&pois).await;
        let stored = self.list_pois(160, list_near).await;
        OsmSyncResult {
            source: "osm_unavailable",
            center,
            pois_ingested: ingested,
            note: format!(
                "OpenStreetMap API unavailable right now; showing {} POIs already stored in SQLite.",
                stored.len()
            ),
            pois: stored,
            buildings: Vec::new(),
        }
    }

    async fn reverse_locality(&self, lat: f64, lon: f64) -> Option<(MapPoi, String)> {
        if !self.enabled {
            return None;
        }
        let at = [("lat", lat.to_string()), ("lon", lon.to_string())];
        let rev = match self.nominatim_get("reverse", &at, Duration::from_millis(4500)).await {
            Some(rev) => rev,
            None => self.photon_reverse(lat, lon).await?,
        };
        let addr = rev.get("address").and_then(Value::as_object)?;
        let pick = |keys: &[&str]| {
            keys.iter()
                .find_map(|k| addr.get(*k).and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
        };
        let locality = pick(&[
            "suburb",
            "neighbourhood",
            "village",
            "town",
            "city_district",
            "city",
        ])?
        .to_string();
        let city = pick(&["city", "state_district", "state"])
            .unwrap_or_default()
            .to_string();
        let summary = [locality.as_str(), city.as_str()]
            .iter()
            .filter(|s| !s.is_empty())
            .copied()
            .collect::<Vec<_>>()
            .join(", ");
        let mut tags = Map::new();
        tags.insert("place".into(), json!("suburb"));
        tags.insert("name".into(), json!(locality));
        tags.insert("city".into(), json!(city));
        tags.insert(
            "display_name".into(),
            json!(rev
                .get("display_name")
                .and_then(Value::as_str)
                .unwrap_or(&summary)),
        );
        Some((
            MapPoi {
                osm_id: String::new(),
                name: locality,
                category: "place".to_string(),
                lat,
                lon,
                tags,
            },
            summary,
        ))
    }

    // ----- Free-text / category POI hydration -------------------------------------------------

    /// Fetches POIs for a free-text/category query (e.g. "biryani houses") from Nominatim in
    /// 60 km (and, if sparse, 180 km) bounded boxes around `(lat, lon)`.
    pub async fn hydrate_query_pois(
        &self,
        lat: f64,
        lon: f64,
        query: Option<&str>,
        category: Option<&str>,
    ) -> usize {
        let mut raw_terms: Vec<String> = Vec::new();
        let mut push = |raw: &str| {
            let clean = raw.trim();
            if clean.is_empty() {
                return;
            }
            let lc = clean.to_lowercase();
            match lc.as_str() {
                "flowers" | "flower" | "florist" | "florists" | "flower_shop" => {
                    raw_terms.extend(["flower shop".to_string(), "florist".to_string()]);
                }
                "medicines" | "medicine" | "medical" | "pharmacy" | "chemist" => {
                    raw_terms.extend(["pharmacy".to_string(), "medical store".to_string()]);
                }
                "petrol" | "fuel" | "gas" | "petrol_pump" => {
                    raw_terms.extend(["petrol pump".to_string(), "fuel".to_string()]);
                }
                _ => {
                    raw_terms.push(clean.to_string());
                    let core: Vec<&str> = lc
                        .split(|c: char| !c.is_ascii_alphanumeric())
                        .filter(|t| {
                            t.len() >= 3
                                && !matches!(
                                    *t,
                                    "house" | "houses" | "shop" | "shops" | "near" | "nearby"
                                        | "place" | "places" | "find" | "best"
                                )
                        })
                        .collect();
                    if !core.is_empty() && core.join(" ") != lc {
                        raw_terms.push(core.join(" "));
                    }
                }
            }
        };
        if let Some(q) = query.filter(|q| !q.trim().is_empty()) {
            push(q);
        } else if let Some(c) = category.filter(|c| !c.trim().is_empty()) {
            push(c.split(',').next().unwrap_or(c));
        }

        let mut terms: Vec<String> = Vec::new();
        for t in raw_terms {
            if !terms.contains(&t) {
                terms.push(t);
            }
        }
        terms.truncate(2);
        if terms.is_empty() {
            return 0;
        }

        let cat_hint = category
            .and_then(|c| c.split(',').next())
            .map(|c| c.trim().to_lowercase())
            .filter(|c| !c.is_empty());

        // Results are stored in SQLite, so the same search from about the same spot (~1 km) needs
        // no new request for a while.
        let key = format!("{}|{lat:.2}|{lon:.2}", terms.join("|"));
        let seen = |map: &std::collections::HashMap<String, Instant>| {
            map.get(&key).is_some_and(|at| at.elapsed() < QUERY_REUSE)
        };
        if seen(&self.recent_queries.lock().unwrap_or_else(|e| e.into_inner()))
            || self.asked_lately("nearby", &key, None)
        {
            return 0;
        }

        let mut all: Vec<MapPoi> = Vec::new();
        for (label, deg) in [("60km", 0.55_f64), ("180km", 1.65_f64)] {
            // The wider band only matters when the near band came back (nearly) empty.
            if label == "180km" && all.len() >= 4 {
                break;
            }
            for term in &terms {
                let mut params: Vec<(&str, String)> = vec![
                            ("bounded", "1".into()),
                            ("viewbox", viewbox(lat, lon, deg)),
                            ("limit", "8".into()),
                            ("q", term.clone()),
                ];
                params.extend(country_filter(Some((lat, lon))));
                let rows = self.name_search(&params, 3500).await.unwrap_or_default();
                for item in rows {
                    let (Some(plat), Some(plon)) = (hit_f64(&item, "lat"), hit_f64(&item, "lon"))
                    else {
                        continue;
                    };
                    let name = hit_name(&item, "");
                    if name.is_empty() {
                        continue;
                    }
                    let inferred = cat_hint.clone().unwrap_or_else(|| {
                        match hit_str(&item, "type") {
                            Some("restaurant" | "fast_food" | "cafe") => "cafe".to_string(),
                            Some(t) => t.to_string(),
                            None => "landmark".to_string(),
                        }
                    });
                    let id = item
                        .get("osm_id")
                        .and_then(Value::as_i64)
                        .map(|i| i.to_string())
                        .unwrap_or_else(|| format!("{plat:.4}_{plon:.4}"));
                    let mut tags = Map::new();
                    tags.insert("name".into(), json!(name));
                    tags.insert("query_hint".into(), json!(term));
                    tags.insert(
                        "display_name".into(),
                        json!(hit_str(&item, "display_name").unwrap_or(&name)),
                    );
                    tags.insert("source".into(), json!(format!("nominatim_{label}")));
                    all.push(MapPoi {
                        osm_id: format!(
                            "nomq:{}:{id}",
                            hit_str(&item, "osm_type").unwrap_or("node")
                        ),
                        name,
                        category: inferred,
                        lat: plat,
                        lon: plon,
                        tags,
                    });
                }
            }
        }
        // An empty answer may just be a failed request, so only successful ones are remembered this
        // long; `asked_lately` keeps the others from being repeated at once.
        if !all.is_empty() {
            let mut recent = self.recent_queries.lock().unwrap_or_else(|e| e.into_inner());
            recent.retain(|_, at| at.elapsed() < QUERY_REUSE);
            recent.insert(key, Instant::now());
        }
        self.upsert_pois(&all).await
    }

    pub fn memory(&self) -> &MemoryStore {
        &self.memory
    }

    pub async fn seed(&self) -> Result<usize, EngineError> {
        Ok(self.upsert_pois(&seed_pois()).await)
    }
}

pub(super) fn is_lat_lon_literal(s: &str) -> bool {
    let mut it = s.split(',');
    match (it.next(), it.next(), it.next()) {
        (Some(a), Some(b), None) => {
            a.trim().parse::<f64>().is_ok() && b.trim().parse::<f64>().is_ok()
        }
        _ => false,
    }
}
