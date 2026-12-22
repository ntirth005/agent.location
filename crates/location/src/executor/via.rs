use std::collections::HashSet;

use crate::ports::{EngineError, EventSink};
use crate::types::{
    BoundingBox, OsmPoi, OsmRoad, RouteWaypoint, bearing_deg, haversine_m,
    point_to_polyline_distance_m, project_point,
};
use crate::valhalla::decode_polyline6;

use super::LocationEngine;
use super::road_match::{expand_local_alias, names_road, plausibly_named};
use super::normalize::{
    distinctive_road_tokens, extract_highway_ref, extract_road_number, extract_search_tokens,
    fuzzy_token_matches, is_junction_query, normalize_road_name, parse_landmark_road_phrase,
    split_via_chain,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViaKind {
    Road,
    Junction,
    Area,
    LandmarkRoad,
}

#[derive(Debug, Clone)]
pub struct ResolvedVia {
    pub query: String,
    pub label: String,
    pub kind: ViaKind,
    pub waypoints: Vec<RouteWaypoint>,
    pub anchor: (f64, f64),
    pub tolerance_m: f64,
}

impl<S: EventSink> LocationEngine<S> {
    /// Resolve all `via_roads` entries (including multi-road chains like `"A -> B -> C"`,
    /// landmark-anchored roads like `"road beside Ashok Nagar Park"`, junctions/chowks,
    /// and multi-segment Ring Roads / NH highways).
    pub(super) async fn resolve_via_roads(
        &self,
        raw_entries: &[String],
        origin: (f64, f64),
        dest: (f64, f64),
        allow_web_lookup: bool,
    ) -> Result<(Vec<ResolvedVia>, Vec<String>), EngineError> {
        let mut resolved = Vec::new();
        let mut missing = Vec::new();

        for raw in raw_entries {
            for seg in split_via_chain(raw) {
                if let Some(via) = self
                    .resolve_single_via_road(&seg, origin, dest, allow_web_lookup)
                    .await?
                {
                    resolved.push(via);
                } else {
                    missing.push(seg);
                }
            }
        }
        Ok((resolved, missing))
    }

    /// Resolve all `via_areas` entries (broad neighborhoods/localities like `"Doranda"` or `"Kanke"`).
    /// Emits a wide-radius (`350 m`) `through` waypoint or snaps to the corridor-closest arterial inside the area.
    pub(super) async fn resolve_via_areas(
        &self,
        raw_entries: &[String],
        origin: (f64, f64),
        dest: (f64, f64),
        allow_web_lookup: bool,
    ) -> Result<(Vec<ResolvedVia>, Vec<String>), EngineError> {
        let mut resolved = Vec::new();
        let mut missing = Vec::new();

        for raw in raw_entries {
            for area_q in split_via_chain(raw) {
                if let Some(via) = self
                    .resolve_single_via_area(&area_q, origin, dest, allow_web_lookup)
                    .await?
                {
                    resolved.push(via);
                } else {
                    missing.push(area_q);
                }
            }
        }
        Ok((resolved, missing))
    }

    async fn resolve_single_via_area(
        &self,
        area_q: &str,
        origin: (f64, f64),
        dest: (f64, f64),
        allow_web_lookup: bool,
    ) -> Result<Option<ResolvedVia>, EngineError> {
        let mid = ((origin.0 + dest.0) * 0.5, (origin.1 + dest.1) * 0.5);

        // Priority 1: Private overlay alias
        let mut anchor: Option<(String, f64, f64)> = None;
        if let Some(ov) = self.memory.find_overlay_by_label(area_q).await?
            && let (Some(lat), Some(lon)) = (ov.lat, ov.lon)
        {
            anchor = Some((ov.target_label, lat, lon));
        }

        // Priority 2: `osm_pois` with `category = 'place'`
        if anchor.is_none() {
            let place_hits = self
                .memory
                .search_pois_fts(area_q, Some("place".to_string()), Some(mid), 10)
                .await?;
            if let Some(best) = place_hits.into_iter().next() {
                anchor = Some((best.name, best.lat, best.lon));
            }
        }

        // Priority 3: General place resolution (any POI or geocoder)
        if anchor.is_none()
            && let Ok(place) = self
                .resolve_place_text(area_q, Some(mid), allow_web_lookup)
                .await
        {
            anchor = Some((place.label, place.lat, place.lon));
        }

        let Some((label, lat, lon)) = anchor else {
            return Ok(None);
        };

        // Prefer a corridor-closest arterial road (`primary`/`secondary`/`tertiary`/`trunk`)
        // passing inside 650 m of the area centroid so routing stays on smooth main roads,
        // while keeping a wide 350 m through radius so Valhalla never forces a center-pin U-turn.
        let nearby_roads = self
            .memory
            .query_roads_near_point(lat, lon, 650.0, 15)
            .await
            .unwrap_or_default();

        let best_arterial = nearby_roads
            .into_iter()
            .filter(|(r, _)| {
                matches!(
                    r.highway_class.as_str(),
                    "trunk" | "primary" | "secondary" | "tertiary" | "trunk_link" | "primary_link"
                )
            })
            .min_by(|(a, _), (b, _)| {
                let da = haversine_m(origin.0, origin.1, a.centroid_lat, a.centroid_lon)
                    + haversine_m(a.centroid_lat, a.centroid_lon, dest.0, dest.1);
                let db = haversine_m(origin.0, origin.1, b.centroid_lat, b.centroid_lon)
                    + haversine_m(b.centroid_lat, b.centroid_lon, dest.0, dest.1);
                da.total_cmp(&db)
            });

        let wp_pt = best_arterial
            .map(|(r, _)| (r.centroid_lat, r.centroid_lon))
            .unwrap_or((lat, lon));

        Ok(Some(ResolvedVia {
            query: area_q.to_string(),
            label,
            kind: ViaKind::Area,
            waypoints: vec![RouteWaypoint::through(wp_pt.0, wp_pt.1, Some(350))],
            anchor: wp_pt,
            tolerance_m: 750.0,
        }))
    }

    async fn resolve_single_via_road(
        &self,
        road_query: &str,
        origin: (f64, f64),
        dest: (f64, f64),
        allow_web_lookup: bool,
    ) -> Result<Option<ResolvedVia>, EngineError> {
        let alias = expand_local_alias(road_query, origin);
        let road_query = alias.as_str();
        let mid = ((origin.0 + dest.0) * 0.5, (origin.1 + dest.1) * 0.5);

        // Case A: Landmark-anchored road phrase ("road beside Ashok Nagar Park", "behind Firayalal").
        if let Some((_rel, landmark_text)) = parse_landmark_road_phrase(road_query)
            && let Ok(landmark) = self
                .resolve_place_text(&landmark_text, Some(mid), allow_web_lookup)
                .await
        {
            let nearby_roads = self
                .memory
                .query_roads_near_point(landmark.lat, landmark.lon, 220.0, 10)
                .await
                .unwrap_or_default();

            if let Some((road, _)) = nearby_roads.into_iter().min_by(|(a, da), (b, db)| {
                let ca = haversine_m(origin.0, origin.1, a.centroid_lat, a.centroid_lon)
                    + haversine_m(a.centroid_lat, a.centroid_lon, dest.0, dest.1)
                    + da * 3.0;
                let cb = haversine_m(origin.0, origin.1, b.centroid_lat, b.centroid_lon)
                    + haversine_m(b.centroid_lat, b.centroid_lon, dest.0, dest.1)
                    + db * 3.0;
                ca.total_cmp(&cb)
            }) {
                let pts = sample_oriented_road_points(&road, origin, dest, 2);
                let anchor = pts
                    .get(pts.len() / 2)
                    .copied()
                    .unwrap_or((road.centroid_lat, road.centroid_lon));
                return Ok(Some(ResolvedVia {
                    query: road_query.to_string(),
                    label: format!("{} (by {})", road.name, landmark.label),
                    kind: ViaKind::LandmarkRoad,
                    waypoints: pts
                        .into_iter()
                        .map(|(la, lo)| RouteWaypoint::through(la, lo, Some(40)))
                        .collect(),
                    anchor,
                    tolerance_m: 150.0,
                }));
            }

            // Fallback when no named road is adjacent in osm_roads: offset 35 m toward corridor midpoint.
            let bdg = bearing_deg(landmark.lat, landmark.lon, mid.0, mid.1);
            let offset_pt = project_point(landmark.lat, landmark.lon, bdg, 35.0);
            return Ok(Some(ResolvedVia {
                query: road_query.to_string(),
                label: format!("road near {}", landmark.label),
                kind: ViaKind::LandmarkRoad,
                waypoints: vec![RouteWaypoint::through(offset_pt.0, offset_pt.1, Some(80))],
                anchor: offset_pt,
                tolerance_m: 180.0,
            }));
        }

        // Case B: Junction / Chowk / More / Crossing — emit SINGLE 45 m through point
        // so routing passes cleanly through the intersection without snapping onto a wrong leg.
        if is_junction_query(road_query) {
            if let Some(ov) = self.memory.find_overlay_by_label(road_query).await?
                && let (Some(lat), Some(lon)) = (ov.lat, ov.lon)
            {
                return Ok(Some(ResolvedVia {
                    query: road_query.to_string(),
                    label: ov.target_label,
                    kind: ViaKind::Junction,
                    waypoints: vec![RouteWaypoint::through(lat, lon, Some(45))],
                    anchor: (lat, lon),
                    tolerance_m: 140.0,
                }));
            }

            let norm_q = normalize_road_name(road_query);
            let mut poi_hits = self
                .memory
                .search_pois_fts(&norm_q, None, Some(mid), 15)
                .await?;
            if poi_hits.is_empty() && norm_q != road_query.to_lowercase() {
                poi_hits = self
                    .memory
                    .search_pois_fts(road_query, None, Some(mid), 15)
                    .await?;
            }
            poi_hits.retain(|p| plausibly_named(&p.name, road_query));
            if let Some(best_poi) = pick_best_junction_poi(road_query, poi_hits, origin, dest) {
                return Ok(Some(ResolvedVia {
                    query: road_query.to_string(),
                    label: best_poi.name,
                    kind: ViaKind::Junction,
                    waypoints: vec![RouteWaypoint::through(best_poi.lat, best_poi.lon, Some(45))],
                    anchor: (best_poi.lat, best_poi.lon),
                    tolerance_m: 140.0,
                }));
            }

            if let Ok(place) = self
                .resolve_place_text(&norm_q, Some(mid), allow_web_lookup)
                .await
            {
                return Ok(Some(ResolvedVia {
                    query: road_query.to_string(),
                    label: place.label,
                    kind: ViaKind::Junction,
                    waypoints: vec![RouteWaypoint::through(place.lat, place.lon, Some(45))],
                    anchor: (place.lat, place.lon),
                    tolerance_m: 140.0,
                }));
            }
        }

        // Case C: Linear road / highway / street — query `osm_roads` first!
        let bbox = corridor_search_bbox(origin, dest);
        if let Some(via) = self
            .resolve_from_osm_roads(road_query, bbox, origin, dest)
            .await?
        {
            return Ok(Some(via));
        }

        // Case D: Legacy fallback — `osm_pois` where `category = 'road'` (preserves existing fixtures/hydration).
        if let Some(via) = self
            .resolve_from_legacy_road_pois(road_query, bbox, origin, dest)
            .await?
        {
            return Ok(Some(via));
        }

        // Case E: Final fallback — if user put a locality or landmark into `via_roads`,
        // resolve via `resolve_place_text` with a soft single through waypoint.
        let norm_q = normalize_road_name(road_query);
        if let Ok(place) = self
            .resolve_place_text(&norm_q, Some(mid), allow_web_lookup)
            .await
            && plausibly_named(&place.label, road_query)
        {
            // Enforce strict numeric lock even on fallback so Road 9 never resolves to Road 1/2 or an unnumbered POI.
            if let Some(req_num) = extract_road_number(road_query)
                && extract_road_number(&place.label) != Some(req_num)
            {
                return Ok(None);
            }
            return Ok(Some(ResolvedVia {
                query: road_query.to_string(),
                label: place.label,
                kind: ViaKind::Road,
                waypoints: vec![RouteWaypoint::through(place.lat, place.lon, Some(60))],
                anchor: (place.lat, place.lon),
                tolerance_m: 180.0,
            }));
        }

        Ok(None)
    }

    async fn resolve_from_osm_roads(
        &self,
        road_query: &str,
        bbox: BoundingBox,
        origin: (f64, f64),
        dest: (f64, f64),
    ) -> Result<Option<ResolvedVia>, EngineError> {
        let norm_q = normalize_road_name(road_query);
        let q_tokens = distinctive_road_tokens(road_query);
        let req_num = extract_road_number(road_query);
        let req_ref = extract_highway_ref(road_query);

        let mut candidates = self
            .memory
            .search_roads_fts(&norm_q, Some(bbox), 80)
            .await?;

        // Also pull corridor bbox roads when FTS had few/no hits so typo/fuzzy queries still match!
        if candidates.is_empty() {
            let bbox_roads = self
                .memory
                .query_roads_by_bbox(bbox.min_lat, bbox.max_lat, bbox.min_lon, bbox.max_lon, 600)
                .await?;
            candidates = bbox_roads;
        }

        if candidates.is_empty() {
            return Ok(None);
        }

        let mut scored: Vec<(i64, f64, OsmRoad)> = Vec::new();
        for road in candidates.into_iter().filter(|r| names_road(r, road_query)) {
            if let Some(score) = score_osm_road_match(&road, &norm_q, &q_tokens, &req_num, &req_ref)
            {
                let corridor_cost = corridor_detour_cost_m(&road, origin, dest);
                scored.push((score, corridor_cost, road));
            }
        }

        if scored.is_empty() {
            return Ok(None);
        }

        // Keep top relevance tier (within 20 score points of best match), then pick minimum corridor detour!
        // This guarantees a 30 km Ring Road / NH-33 selects the segment closest to (origin, dest).
        let max_score = scored.iter().map(|s| s.0).max().unwrap_or(0);
        scored.retain(|s| s.0 >= max_score - 20);
        scored.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| b.0.cmp(&a.0)));

        let primary = scored[0].2.clone();
        let mut combined_pts = decode_polyline6(&primary.polyline6)
            .ok()
            .filter(|pts| !pts.is_empty())
            .unwrap_or_else(|| vec![(primary.centroid_lat, primary.centroid_lon)]);

        // If another matching segment of the SAME road sits adjacent (< 120 m) and lowers/continues along
        // the corridor, stitch it so short OSM splits behave as one smooth road.
        if scored.len() > 1
            && let Some(second) = scored.iter().skip(1).find(|(_, _, r)| {
                r.way_id != primary.way_id
                    && r.name_norm == primary.name_norm
                    && haversine_m(
                        primary.centroid_lat,
                        primary.centroid_lon,
                        r.centroid_lat,
                        r.centroid_lon,
                    ) <= 1_500.0
            })
            && let Ok(pts2) = decode_polyline6(&second.2.polyline6)
            && !pts2.is_empty()
        {
            stitch_if_adjacent(&mut combined_pts, &pts2, 120.0);
        }

        orient_polyline_toward(&mut combined_pts, origin, dest);
        let sampled = sample_polyline_waypoints(&combined_pts, 3);
        let anchor = sampled
            .get(sampled.len() / 2)
            .copied()
            .unwrap_or((primary.centroid_lat, primary.centroid_lon));

        Ok(Some(ResolvedVia {
            query: road_query.to_string(),
            label: primary.name,
            kind: ViaKind::Road,
            waypoints: sampled
                .into_iter()
                .map(|(la, lo)| RouteWaypoint::through(la, lo, Some(30)))
                .collect(),
            anchor,
            tolerance_m: 120.0,
        }))
    }

    async fn resolve_from_legacy_road_pois(
        &self,
        road_query: &str,
        bbox: BoundingBox,
        origin: (f64, f64),
        dest: (f64, f64),
    ) -> Result<Option<ResolvedVia>, EngineError> {
        let mid = ((origin.0 + dest.0) * 0.5, (origin.1 + dest.1) * 0.5);
        let mut candidates: Vec<OsmPoi> = self
            .memory
            .query_pois_by_bbox(
                bbox.min_lat,
                bbox.max_lat,
                bbox.min_lon,
                bbox.max_lon,
                vec!["road".to_string()],
                200,
            )
            .await?;

        let norm_q = normalize_road_name(road_query);
        let fts_hits = self
            .memory
            .search_pois_fts(&norm_q, Some("road".to_string()), Some(mid), 25)
            .await?;
        let mut seen: HashSet<String> = candidates.iter().map(|p| p.osm_id.clone()).collect();
        for p in fts_hits {
            if bbox.contains(p.lat, p.lon) && seen.insert(p.osm_id.clone()) {
                candidates.push(p);
            }
        }

        if candidates.is_empty() {
            return Ok(None);
        }

        let ql = road_query.trim().to_lowercase();
        let q_tokens = distinctive_road_tokens(road_query);
        let requested_num = extract_road_number(road_query);

        let mut best: Option<(i64, f64, OsmPoi)> = None;
        for poi in candidates {
            let name_norm = normalize_road_name(&poi.name);
            let name_l = poi.name.to_lowercase();
            let tags_l = poi.raw_tags_json.to_lowercase();

            if let Some(ref req_num) = requested_num
                && let Some(pnum) = extract_road_number(&poi.name)
                && &pnum != req_num
            {
                continue;
            }

            let target_tokens: Vec<String> =
                name_norm.split_whitespace().map(ToString::to_string).collect();
            let mut score: i64 = 0;
            if name_norm == norm_q
                || name_l == ql
                || tags_l.contains(&format!("\"query_hint\":\"{ql}\""))
            {
                score += 100;
            }
            if name_norm.contains(&norm_q) || name_l.contains(&ql) {
                score += 60;
            }
            if let Some(ref req_num) = requested_num
                && extract_road_number(&poi.name).as_deref() == Some(req_num.as_str())
            {
                score += 80;
            }
            let token_hits = q_tokens
                .iter()
                .filter(|t| {
                    fuzzy_token_matches(t, &target_tokens) || tags_l.contains(t.as_str())
                })
                .count() as i64;
            if !q_tokens.is_empty() && token_hits == 0 {
                continue;
            }
            score += token_hits * 25;
            if tags_l.contains("\"via_points\"") {
                score += 30;
            }
            if score <= 0 {
                continue;
            }

            let dist = haversine_m(origin.0, origin.1, poi.lat, poi.lon)
                + haversine_m(poi.lat, poi.lon, dest.0, dest.1);
            let replace = match &best {
                None => true,
                Some((best_score, best_dist, _)) => {
                    score > *best_score || (score == *best_score && dist < *best_dist)
                }
            };
            if replace {
                best = Some((score, dist, poi));
            }
        }

        let Some((_, _, chosen)) = best else {
            return Ok(None);
        };

        let mut pts: Vec<(f64, f64)> =
            serde_json::from_str::<serde_json::Value>(&chosen.raw_tags_json)
                .ok()
                .and_then(|v| v.get("via_points").cloned())
                .and_then(|vp| serde_json::from_value::<Vec<[f64; 2]>>(vp).ok())
                .map(|arr| {
                    arr.into_iter()
                        .filter(|p| p[0].is_finite() && p[1].is_finite())
                        .map(|p| (p[0], p[1]))
                        .collect()
                })
                .unwrap_or_default();

        if pts.is_empty() {
            pts.push((chosen.lat, chosen.lon));
        } else {
            orient_polyline_toward(&mut pts, origin, dest);
        }

        let anchor = pts
            .get(pts.len() / 2)
            .copied()
            .unwrap_or((chosen.lat, chosen.lon));

        Ok(Some(ResolvedVia {
            query: road_query.to_string(),
            label: chosen.name,
            kind: ViaKind::Road,
            waypoints: pts
                .into_iter()
                .map(|(la, lo)| RouteWaypoint::through(la, lo, Some(30)))
                .collect(),
            anchor,
            tolerance_m: 120.0,
        }))
    }
}

/// Post-route compliance verifier: checks whether the returned polyline actually passes
/// within `tolerance_m` of every resolved via target. Returns labels of any missed vias.
pub fn verify_via_compliance(route_points: &[(f64, f64)], vias: &[ResolvedVia]) -> Vec<String> {
    if route_points.is_empty() {
        return vias.iter().map(|v| v.label.clone()).collect();
    }
    let mut missed = Vec::new();
    for via in vias {
        let effective_tol = match via.kind {
            ViaKind::Road => via.tolerance_m,
            ViaKind::Junction => via.tolerance_m.max(150.0),
            ViaKind::Area => via.tolerance_m.max(450.0),
            ViaKind::LandmarkRoad => via.tolerance_m.max(160.0),
        };
        let min_dist = via
            .waypoints
            .iter()
            .map(|wp| point_to_polyline_distance_m(wp.lat, wp.lon, route_points))
            .fold(f64::INFINITY, f64::min);
        if min_dist > effective_tol {
            missed.push(via.label.clone());
        }
    }
    missed
}

pub(super) fn corridor_search_bbox(origin: (f64, f64), dest: (f64, f64)) -> BoundingBox {
    let mid_lat = (origin.0 + dest.0) * 0.5;
    let span_m = haversine_m(origin.0, origin.1, dest.0, dest.1);
    let margin_m = (span_m * 0.5).clamp(15_000.0, 40_000.0);
    let d_lat = margin_m / 111_320.0;
    let cos_lat = mid_lat.to_radians().cos().abs().max(0.2);
    let d_lon = d_lat / cos_lat;
    BoundingBox {
        min_lat: origin.0.min(dest.0) - d_lat,
        max_lat: origin.0.max(dest.0) + d_lat,
        min_lon: origin.1.min(dest.1) - d_lon,
        max_lon: origin.1.max(dest.1) + d_lon,
    }
}

pub(super) fn score_osm_road_match(
    road: &OsmRoad,
    norm_q: &str,
    q_tokens: &[String],
    req_num: &Option<String>,
    req_ref: &Option<String>,
) -> Option<i64> {
    let road_norm = if road.name_norm.is_empty() {
        normalize_road_name(&road.name)
    } else {
        road.name_norm.clone()
    };
    let ref_norm = road
        .ref_code
        .as_deref()
        .map(normalize_road_name)
        .unwrap_or_default();
    let loc_norm = road
        .locality
        .as_deref()
        .map(normalize_road_name)
        .unwrap_or_default();

    // Strict road-number lock: Road 1 NEVER matches Road 2!
    if let Some(rn) = req_num
        && let Some(cand_num) = extract_road_number(&road_norm)
        && &cand_num != rn
    {
        return None;
    }

    // Strict highway ref lock: NH-33 NEVER matches NH-20!
    if let Some(rr) = req_ref {
        let cand_ref = extract_highway_ref(&ref_norm).or_else(|| extract_highway_ref(&road_norm));
        if let Some(cr) = cand_ref
            && &cr != rr
        {
            return None;
        }
    }

    let mut target_tokens: Vec<String> = road_norm
        .split_whitespace()
        .chain(ref_norm.split_whitespace())
        .chain(loc_norm.split_whitespace())
        .map(ToString::to_string)
        .collect();
    target_tokens.sort();
    target_tokens.dedup();

    let mut score: i64 = 0;
    if road_norm == norm_q || (!ref_norm.is_empty() && ref_norm == norm_q) {
        score += 120;
    } else if road_norm.contains(norm_q) || (!ref_norm.is_empty() && ref_norm.contains(norm_q)) {
        score += 75;
    }

    if let Some(rr) = req_ref
        && (ref_norm.contains(rr.as_str()) || road_norm.contains(rr.as_str()))
    {
        score += 95;
    }

    if let Some(rn) = req_num
        && extract_road_number(&road_norm).as_deref() == Some(rn.as_str())
    {
        score += 80;
    }

    let hits = q_tokens
        .iter()
        .filter(|qt| fuzzy_token_matches(qt, &target_tokens))
        .count();

    if !q_tokens.is_empty() {
        if hits == 0 {
            return None;
        }
        // Require at least half of distinctive tokens to match for multi-word queries
        // (unless highway ref matched directly).
        if q_tokens.len() >= 2 && hits * 2 < q_tokens.len() && score < 95 {
            return None;
        }
        score += (hits as i64) * 28;
        if hits == q_tokens.len() {
            score += 35;
        }
    }

    if score <= 0 {
        None
    } else {
        Some(score)
    }
}

fn corridor_detour_cost_m(road: &OsmRoad, origin: (f64, f64), dest: (f64, f64)) -> f64 {
    if let Ok(pts) = decode_polyline6(&road.polyline6)
        && pts.len() >= 2
    {
        let a = pts[0];
        let b = *pts.last().unwrap();
        let fwd = haversine_m(origin.0, origin.1, a.0, a.1)
            + road.length_m.min(3_000.0) * 0.25
            + haversine_m(b.0, b.1, dest.0, dest.1);
        let rev = haversine_m(origin.0, origin.1, b.0, b.1)
            + road.length_m.min(3_000.0) * 0.25
            + haversine_m(a.0, a.1, dest.0, dest.1);
        return fwd.min(rev);
    }
    haversine_m(origin.0, origin.1, road.centroid_lat, road.centroid_lon)
        + haversine_m(road.centroid_lat, road.centroid_lon, dest.0, dest.1)
}

fn pick_best_junction_poi(
    road_query: &str,
    pois: Vec<OsmPoi>,
    origin: (f64, f64),
    dest: (f64, f64),
) -> Option<OsmPoi> {
    let norm_q = normalize_road_name(road_query);
    let q_tokens = extract_search_tokens(&norm_q);

    pois.into_iter()
        .filter(|p| {
            let pn = normalize_road_name(&p.name);
            let p_toks: Vec<String> = pn.split_whitespace().map(ToString::to_string).collect();
            pn.contains(&norm_q)
                || q_tokens.is_empty()
                || q_tokens.iter().any(|qt| fuzzy_token_matches(qt, &p_toks))
        })
        .min_by(|a, b| {
            let a_exact = normalize_road_name(&a.name) == norm_q;
            let b_exact = normalize_road_name(&b.name) == norm_q;
            b_exact.cmp(&a_exact).then_with(|| {
                let da = haversine_m(origin.0, origin.1, a.lat, a.lon)
                    + haversine_m(a.lat, a.lon, dest.0, dest.1);
                let db = haversine_m(origin.0, origin.1, b.lat, b.lon)
                    + haversine_m(b.lat, b.lon, dest.0, dest.1);
                da.total_cmp(&db)
            })
        })
}

fn stitch_if_adjacent(base: &mut Vec<(f64, f64)>, other: &[(f64, f64)], max_gap_m: f64) {
    if base.is_empty() || other.is_empty() {
        return;
    }
    let b_first = base[0];
    let b_last = *base.last().unwrap();
    let o_first = other[0];
    let o_last = *other.last().unwrap();

    if haversine_m(b_last.0, b_last.1, o_first.0, o_first.1) <= max_gap_m {
        base.extend_from_slice(&other[1..]);
    } else if haversine_m(b_last.0, b_last.1, o_last.0, o_last.1) <= max_gap_m {
        base.extend(other.iter().rev().skip(1).copied());
    } else if haversine_m(o_last.0, o_last.1, b_first.0, b_first.1) <= max_gap_m {
        let mut merged = other.to_vec();
        merged.extend_from_slice(&base[1..]);
        *base = merged;
    } else if haversine_m(o_first.0, o_first.1, b_first.0, b_first.1) <= max_gap_m {
        let mut merged: Vec<(f64, f64)> = other.iter().rev().copied().collect();
        merged.extend_from_slice(&base[1..]);
        *base = merged;
    }
}

pub(super) fn orient_polyline_toward(
    pts: &mut [(f64, f64)],
    origin: (f64, f64),
    dest: (f64, f64),
) {
    if pts.len() < 2 {
        return;
    }
    let first = pts[0];
    let last = *pts.last().unwrap();
    let fwd =
        haversine_m(origin.0, origin.1, first.0, first.1) + haversine_m(last.0, last.1, dest.0, dest.1);
    let rev =
        haversine_m(origin.0, origin.1, last.0, last.1) + haversine_m(first.0, first.1, dest.0, dest.1);
    if rev < fwd {
        pts.reverse();
    }
}

fn sample_oriented_road_points(
    road: &OsmRoad,
    origin: (f64, f64),
    dest: (f64, f64),
    max_pts: usize,
) -> Vec<(f64, f64)> {
    let mut pts = decode_polyline6(&road.polyline6)
        .ok()
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| vec![(road.centroid_lat, road.centroid_lon)]);
    orient_polyline_toward(&mut pts, origin, dest);
    sample_polyline_waypoints(&pts, max_pts)
}

/// Sample 2–3 interior shaping points along an oriented road polyline (15%, 50%, 85% or 25%, 75%)
/// avoiding raw endpoints so junctions at road ends don't cause off-road snapping.
pub(super) fn sample_polyline_waypoints(pts: &[(f64, f64)], max_pts: usize) -> Vec<(f64, f64)> {
    if pts.is_empty() {
        return Vec::new();
    }
    if pts.len() == 1 || max_pts <= 1 {
        return vec![pts[pts.len() / 2]];
    }

    let mut cum = vec![0.0; pts.len()];
    for i in 1..pts.len() {
        cum[i] = cum[i - 1] + haversine_m(pts[i - 1].0, pts[i - 1].1, pts[i].0, pts[i].1);
    }
    let total = *cum.last().unwrap_or(&0.0);
    if total < 80.0 {
        return vec![pts[pts.len() / 2]];
    }

    let fracs: &[f64] = if total >= 500.0 && max_pts >= 3 {
        &[0.18, 0.50, 0.82]
    } else {
        &[0.25, 0.75]
    };

    fracs
        .iter()
        .map(|&f| interpolate_at_distance(pts, &cum, total * f))
        .collect()
}

pub(super) fn interpolate_at_distance(
    pts: &[(f64, f64)],
    cum: &[f64],
    target_m: f64,
) -> (f64, f64) {
    for i in 1..pts.len() {
        if cum[i] >= target_m {
            let seg_len = (cum[i] - cum[i - 1]).max(1e-6);
            let t = ((target_m - cum[i - 1]) / seg_len).clamp(0.0, 1.0);
            return (
                pts[i - 1].0 + t * (pts[i].0 - pts[i - 1].0),
                pts[i - 1].1 + t * (pts[i].1 - pts[i - 1].1),
            );
        }
    }
    *pts.last().unwrap()
}
