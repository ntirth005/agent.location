//! Read-only questions about the map: "is there a road called ...?", "what is around here?",
//! "what are the weather, air and traffic like?". Nothing here changes the current route.

use std::collections::{HashMap, HashSet};

use serde::Deserialize;
use serde_json::{Value, json};

use super::LocationEngine;
use super::normalize::name_rank;
use super::search::misspelt_name;
use super::road_match::{expand_local_alias, names_road, plausibly_named};
use crate::ports::{EngineError, EventSink};
use crate::types::{BoundingBox, OsmPoi, OsmRoad, haversine_m};

const MAX_RESULTS: usize = 20;
const NEARBY_M: f64 = 25_000.0;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LookupOp {
    Find,
    Near,
    Conditions,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LookupRequest {
    pub op: LookupOp,
    /// `find`: the road or place name. `near`: optional filter on name or category.
    #[serde(default)]
    pub query: Option<String>,
    /// `near` / `conditions`: a place name or `lat,lon`; the live position when absent.
    #[serde(default)]
    pub place: Option<String>,
    #[serde(default)]
    pub radius_m: Option<f64>,
    #[serde(default)]
    pub limit: Option<usize>,
}

impl<S: EventSink> LocationEngine<S> {
    pub async fn lookup(&self, req: LookupRequest) -> Result<Value, EngineError> {
        let limit = req.limit.unwrap_or(8).clamp(1, MAX_RESULTS);
        match req.op {
            LookupOp::Find => {
                self.lookup_find(req.query.as_deref().unwrap_or(""), limit)
                    .await
            }
            LookupOp::Near => self.lookup_near(&req, limit).await,
            LookupOp::Conditions => {
                let at = self.resolve_origin(req.place.as_deref(), false).await?;
                let mut out = self.conditions(at.lat, at.lon, true).await;
                out["place"] = json!(at.label);
                Ok(out)
            }
        }
    }

    async fn lookup_find(&self, query: &str, limit: usize) -> Result<Value, EngineError> {
        let query = query.trim();
        if query.is_empty() {
            return Err(EngineError::BadArgs("find needs a query".to_string()));
        }
        let here = self
            .resolve_origin(None, false)
            .await
            .ok()
            .map(|p| (p.lat, p.lon));
        let wanted = here.map_or_else(|| query.to_string(), |p| expand_local_alias(query, p));
        let (roads, places) = tokio::join!(
            self.memory
                .search_roads_fts(&wanted, here.map(|p| around(p, 40_000.0)), 200),
            self.memory.search_pois_fts(query, None, here, 40),
        );
        let (roads, mut places) = (roads?, places?);
        if let Some(here) = here {
            // Names nearby that are only spelt differently ("Apollo Pharmacy" / "appolo pharmcy"),
            // and nothing from another city while there is a match here.
            let b = around(here, NEARBY_M);
            let nearby = self
                .memory
                .query_pois_by_bbox(b.min_lat, b.max_lat, b.min_lon, b.max_lon, Vec::new(), 500)
                .await?;
            places.extend(nearby.into_iter().filter(|p| is_match(p, query)));
            let mut seen = HashSet::new();
            places.retain(|p| seen.insert(p.osm_id.clone()));
            let far = |p: &OsmPoi| haversine_m(here.0, here.1, p.lat, p.lon) > NEARBY_M;
            if places.iter().any(|p| !far(p) && is_match(p, query)) {
                places.retain(|p| !far(p));
            }
        }

        let (hits, near_misses): (Vec<OsmRoad>, Vec<OsmRoad>) = roads
            .into_iter()
            .filter(|r| !r.name.starts_with("Unnamed "))
            .partition(|r| names_road(r, &wanted));
        let (place_hits, place_misses): (Vec<OsmPoi>, Vec<OsmPoi>) = distinct_places(places)
            .into_iter()
            .partition(|p| is_match(p, query));
        // The name itself first, then names with all its words; loose matches only without those.
        let mut place_hits = place_hits;
        let away = |p: &OsmPoi| here.map_or(0.0, |h| haversine_m(h.0, h.1, p.lat, p.lon));
        place_hits.sort_by(|a, b| {
            (name_rank(&a.name, query), away(a))
                .partial_cmp(&(name_rank(&b.name, query), away(b)))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        if place_hits.first().is_some_and(|p| name_rank(&p.name, query) < 2) {
            place_hits.retain(|p| name_rank(&p.name, query) < 2);
        }
        let exact = place_hits.first().is_some_and(|p| name_rank(&p.name, query) == 0)
            || hits.iter().any(|r| name_rank(&r.name, &wanted) == 0);

        let found = !hits.is_empty() || !place_hits.is_empty();
        let mut out = json!({
            "query": query,
            "found": found,
            "exact_name": exact,
            "roads": group_roads(hits, here, limit),
            "places": place_hits.iter().take(limit).map(|p| place_json(p, here)).collect::<Vec<_>>(),
        });
        if !found {
            let mut names: Vec<String> = near_misses.into_iter().map(|r| r.name).collect();
            names.extend(place_misses.into_iter().map(|p| p.name));
            let mut seen = HashSet::new();
            names.retain(|n| alike(query, n) && seen.insert(n.to_lowercase()));
            names.truncate(5);
            out["similar_names"] = json!(names);
        }
        Ok(out)
    }

    async fn lookup_near(&self, req: &LookupRequest, limit: usize) -> Result<Value, EngineError> {
        let at = self.resolve_origin(req.place.as_deref(), false).await?;
        let centre = (at.lat, at.lon);
        let radius = req.radius_m.unwrap_or(500.0).clamp(50.0, 5_000.0);
        let bbox = around(centre, radius);
        let (roads, places, locality) = tokio::join!(
            self.memory
                .query_roads_near_point(at.lat, at.lon, radius, 300),
            self.memory.query_pois_by_bbox(
                bbox.min_lat,
                bbox.max_lat,
                bbox.min_lon,
                bbox.max_lon,
                Vec::new(),
                400,
            ),
            self.memory.nearest_locality_and_landmark(at.lat, at.lon),
        );
        let (locality, landmark) = locality.unwrap_or((None, None));
        let wanted = req
            .query
            .as_deref()
            .map(|q| q.trim().to_lowercase())
            .filter(|q| !q.is_empty());
        let keep = |name: &str, kind: &str| {
            wanted
                .as_ref()
                .is_none_or(|q| name.to_lowercase().contains(q) || kind.contains(q.as_str()))
        };
        let roads: Vec<OsmRoad> = roads?
            .into_iter()
            .map(|(r, _)| r)
            .filter(|r| !r.name.starts_with("Unnamed ") && keep(&r.name, &r.highway_class))
            .collect();
        let mut places: Vec<OsmPoi> = places?
            .into_iter()
            .filter(|p| {
                haversine_m(at.lat, at.lon, p.lat, p.lon) <= radius && keep(&p.name, &p.category)
            })
            .collect();
        places.sort_by(|a, b| {
            haversine_m(at.lat, at.lon, a.lat, a.lon)
                .total_cmp(&haversine_m(at.lat, at.lon, b.lat, b.lon))
        });
        Ok(json!({
            "centre": { "name": at.label, "lat": at.lat, "lon": at.lon },
            "radius_m": radius,
            "locality": locality,
            "landmark": landmark,
            "roads": group_roads(roads, Some(centre), limit),
            "places": distinct_places(places).iter().take(limit)
                .map(|p| place_json(p, Some(centre))).collect::<Vec<_>>(),
        }))
    }

    /// Weather, air quality and (when asked) traffic at a point. A part is `null` when its feed
    /// is off or did not answer, which is not the same as "clear".
    pub async fn conditions(&self, lat: f64, lon: f64, with_traffic: bool) -> Value {
        let traffic = async {
            if !with_traffic {
                return Value::Null;
            }
            if !self.traffic.is_configured() {
                return json!({ "available": false, "reason": "no traffic provider is set up" });
            }
            if !self.traffic.is_enabled() {
                return json!({ "available": false, "reason": "live traffic is switched off" });
            }
            let report = self
                .traffic
                .get_corridor_status(around((lat, lon), 2_000.0), &[(lat, lon)])
                .await;
            if report.fetched_at == 0 {
                return json!({ "available": false, "reason": "the traffic provider did not answer" });
            }
            json!({
                "available": true,
                "speed_vs_free_flow": (report.avg_speed_ratio * 100.0).round() / 100.0,
                "closures": report.closures.iter().map(|c| &c.description).collect::<Vec<_>>(),
                "jams": report.severe_jams.iter().map(|j| &j.description).collect::<Vec<_>>(),
            })
        };
        let (weather, air, traffic) = tokio::join!(
            self.weather_aqi.get_weather(lat, lon),
            self.weather_aqi.get_aqi(lat, lon),
            traffic
        );
        json!({
            "weather": weather.map(|w| json!({
                "temperature_c": w.temperature_c,
                "rain_mm_per_hour": w.rain_mm_hr.max(w.precipitation_mm_hr),
                "rain_next_3h_mm": w.rain_next_3h_mm,
            })),
            "air": air.map(|a| json!({
                "pm2_5": a.pm2_5,
                "level": pm25_level(a.pm2_5),
            })),
            "traffic": traffic,
        })
    }
}

/// India's National AQI bands for PM2.5 (µg/m³).
pub fn pm25_level(pm2_5: f64) -> &'static str {
    match pm2_5 {
        v if v <= 30.0 => "good",
        v if v <= 60.0 => "satisfactory",
        v if v <= 90.0 => "moderate",
        v if v <= 120.0 => "poor",
        v if v <= 250.0 => "very poor",
        _ => "severe",
    }
}

/// Shares at least one word with `query`, give or take a typo or two.
fn alike(query: &str, name: &str) -> bool {
    let name = name.to_lowercase();
    query.to_lowercase().split_whitespace().any(|w| w.len() >= 4 && misspelt_name(w, &name))
}

fn is_match(p: &OsmPoi, query: &str) -> bool {
    plausibly_named(&p.name, query) || misspelt_name(&query.to_lowercase(), &p.name.to_lowercase())
}

fn around(p: (f64, f64), radius_m: f64) -> BoundingBox {
    let d_lat = radius_m / 111_320.0;
    let d_lon = d_lat / p.0.to_radians().cos().abs().max(0.2);
    BoundingBox {
        min_lat: p.0 - d_lat,
        max_lat: p.0 + d_lat,
        min_lon: p.1 - d_lon,
        max_lon: p.1 + d_lon,
    }
}

/// The map often holds one shop twice (a node and a building, or two uploads). Keeps the first.
pub(super) fn distinct_places(places: Vec<OsmPoi>) -> Vec<OsmPoi> {
    let mut kept: Vec<OsmPoi> = Vec::with_capacity(places.len());
    for p in places {
        let repeat = kept.iter().any(|k| {
            k.name.eq_ignore_ascii_case(&p.name) && haversine_m(k.lat, k.lon, p.lat, p.lon) < 60.0
        });
        if !repeat {
            kept.push(p);
        }
    }
    kept
}

fn place_json(p: &OsmPoi, from: Option<(f64, f64)>) -> Value {
    let tags: Value = serde_json::from_str(&p.raw_tags_json).unwrap_or(Value::Null);
    json!({
        "name": p.name,
        "category": p.category,
        "lat": p.lat,
        "lon": p.lon,
        "distance_m": from.map(|f| haversine_m(f.0, f.1, p.lat, p.lon).round()),
        "opening_hours": tags.get("opening_hours"),
        "phone": tags.get("phone"),
    })
}

/// OSM splits a road into many pieces; the caller wants one entry per road, nearest first.
fn group_roads(roads: Vec<OsmRoad>, from: Option<(f64, f64)>, limit: usize) -> Vec<Value> {
    struct Group {
        first: OsmRoad,
        length_m: f64,
        nearest_m: f64,
        bridge: bool,
    }
    let mut groups: HashMap<String, Group> = HashMap::new();
    for r in roads {
        let d = from.map_or(0.0, |f| {
            haversine_m(f.0, f.1, r.centroid_lat, r.centroid_lon)
        });
        match groups.get_mut(&r.name_norm) {
            Some(g) => {
                g.length_m += r.length_m;
                g.bridge |= r.bridge;
                if d < g.nearest_m {
                    g.nearest_m = d;
                    g.first = r;
                }
            }
            None => {
                groups.insert(
                    r.name_norm.clone(),
                    Group {
                        length_m: r.length_m,
                        nearest_m: d,
                        bridge: r.bridge,
                        first: r,
                    },
                );
            }
        }
    }
    let mut groups: Vec<Group> = groups.into_values().collect();
    groups.sort_by(|a, b| {
        a.nearest_m
            .total_cmp(&b.nearest_m)
            .then_with(|| a.first.name.cmp(&b.first.name))
    });
    groups
        .into_iter()
        .take(limit)
        .map(|g| {
            json!({
                "name": g.first.name,
                "ref": g.first.ref_code,
                "class": g.first.highway_class,
                "mapped_length_m": g.length_m.round(),
                "distance_m": from.map(|_| g.nearest_m.round()),
                "lat": g.first.centroid_lat,
                "lon": g.first.centroid_lon,
                "one_way": g.first.oneway != 0,
                "has_bridge": g.bridge,
                "surface": g.first.surface,
                "lit": g.first.lit,
            })
        })
        .collect()
}
