use crate::ports::{EngineError, EventSink};
use crate::types::{
    OsmRoad, RoutePreference, haversine_m, point_to_polyline_distance_m,
};
use crate::valhalla::{ValhallaRouteOption, decode_polyline6};

use super::LocationEngine;
use super::road_match::{expand_local_alias, names_road, plausibly_named, segment_key, way_exclusion};
use super::normalize::{
    distinctive_road_tokens, extract_highway_ref, extract_road_number, fuzzy_token_matches,
    normalize_road_name, split_via_chain,
};
use super::via::{corridor_search_bbox, interpolate_at_distance, score_osm_road_match};

const AVOID_POLYGON_HALF_WIDTH_M: f64 = 28.0;
const AVOID_SAMPLE_STEP_M: f64 = 180.0;
const AVOID_PROXIMITY_VIOLATION_M: f64 = 25.0;

#[derive(Debug, Clone)]
pub struct AvoidTarget {
    pub label: String,
    pub norm_tokens: Vec<String>,
    pub road_number: Option<String>,
    pub sampled_points: Vec<(f64, f64)>,
    /// Every segment of the avoided road (embedded router only).
    pub segments: std::collections::HashSet<[(i64, i64); 2]>,
}

#[derive(Debug, Default)]
pub struct EphemeralAvoidPlan {
    pub targets: Vec<AvoidTarget>,
    pub exclude_locations: Vec<(f64, f64)>,
    pub exclude_polygons: Vec<Vec<[f64; 2]>>,
    pub avoided_labels: Vec<String>,
    pub unresolved: Vec<String>,
}

impl<S: EventSink> LocationEngine<S> {
    /// Resolve ephemeral one-shot `avoid_places` (plus `no_flyovers` bridge segments)
    /// into narrow Valhalla `exclude_polygons` and `exclude_locations`.
    ///
    /// STRICTLY EPHEMERAL: NEVER writes to `private_overlay`!
    pub(super) async fn resolve_ephemeral_avoids(
        &self,
        avoid_places: &[String],
        route_prefs: &[RoutePreference],
        origin: (f64, f64),
        dest: (f64, f64),
        allow_web_lookup: bool,
    ) -> Result<EphemeralAvoidPlan, EngineError> {
        let mut plan = EphemeralAvoidPlan::default();
        let bbox = corridor_search_bbox(origin, dest);
        let mid = ((origin.0 + dest.0) * 0.5, (origin.1 + dest.1) * 0.5);

        let mut want_bridges = route_prefs.contains(&RoutePreference::NoFlyovers);

        for raw in avoid_places {
            for item in split_via_chain(&raw.replace(" or ", " and ")) {
                let item = expand_local_alias(&item, mid);
                let norm = normalize_road_name(&item);
                if norm.is_empty() {
                    continue;
                }
                if matches!(norm.as_str(), "flyover" | "flyovers" | "bridge" | "bridges" | "overbridge") {
                    want_bridges = true;
                    continue;
                }

                // Step 1: Match against named `osm_roads` in corridor bbox.
                let q_tokens = distinctive_road_tokens(&item);
                let req_num = extract_road_number(&item);
                let req_ref = extract_highway_ref(&item);

                let mut road_cands = self
                    .memory
                    .search_roads_fts(&norm, Some(bbox), 200)
                    .await?;
                if road_cands.is_empty() {
                    road_cands = self
                        .memory
                        .query_roads_by_bbox(
                            bbox.min_lat,
                            bbox.max_lat,
                            bbox.min_lon,
                            bbox.max_lon,
                            500,
                        )
                        .await?;
                }

                let mut matched_roads: Vec<(i64, OsmRoad)> = road_cands
                    .into_iter()
                    .filter(|r| names_road(r, &item))
                    .filter_map(|r| {
                        score_osm_road_match(&r, &norm, &q_tokens, &req_num, &req_ref)
                            .map(|sc| (sc, r))
                    })
                    .collect();

                if !matched_roads.is_empty() {
                    let top_score = matched_roads.iter().map(|m| m.0).max().unwrap_or(0);
                    matched_roads.retain(|m| m.0 >= top_score - 25);
                    matched_roads.sort_by(|a, b| {
                        let da = haversine_m(mid.0, mid.1, a.1.centroid_lat, a.1.centroid_lon);
                        let db = haversine_m(mid.0, mid.1, b.1.centroid_lat, b.1.centroid_lon);
                        da.total_cmp(&db)
                    });
                    // The embedded router excludes the whole road by way id, which still lets
                    // routes cross it. Valhalla only takes geometry, capped to stay compact.
                    let embedded = self.valhalla.is_embedded();
                    let mut segments = std::collections::HashSet::new();
                    if embedded {
                        for (_, road) in &matched_roads {
                            plan.exclude_polygons.extend(way_exclusion(&road.way_id));
                            if let Ok(pts) = decode_polyline6(&road.polyline6) {
                                segments.extend(pts.windows(2).map(|w| segment_key(w[0], w[1])));
                            }
                        }
                    } else {
                        matched_roads.truncate(6);
                    }

                    let display_label = matched_roads[0].1.name.clone();
                    let mut all_samples: Vec<(f64, f64)> = Vec::new();
                    for (_, road) in matched_roads.iter().filter(|_| !embedded) {
                        let pts = decode_polyline6(&road.polyline6)
                            .ok()
                            .filter(|p| !p.is_empty())
                            .unwrap_or_else(|| vec![(road.centroid_lat, road.centroid_lon)]);
                        if let Some(poly) =
                            build_road_buffer_polygon(&pts, AVOID_POLYGON_HALF_WIDTH_M)
                        {
                            plan.exclude_polygons.push(poly);
                        }
                        let samples = sample_avoid_points(&pts, AVOID_SAMPLE_STEP_M, 6);
                        for pt in samples {
                            // Never drop an exclusion directly on top of origin or destination!
                            if haversine_m(pt.0, pt.1, origin.0, origin.1) > 80.0
                                && haversine_m(pt.0, pt.1, dest.0, dest.1) > 80.0
                            {
                                plan.exclude_locations.push(pt);
                                all_samples.push(pt);
                            }
                        }
                    }

                    plan.targets.push(AvoidTarget {
                        label: display_label.clone(),
                        norm_tokens: distinctive_road_tokens(&display_label),
                        road_number: extract_road_number(&display_label),
                        sampled_points: all_samples,
                        segments,
                    });
                    plan.avoided_labels.push(format!("{display_label} (one-trip avoid)"));
                    continue;
                }

                // Step 2: Fallback to `osm_pois` (e.g., legacy `category='road'`, chowks, neighborhoods) or geocoder.
                if let Ok(place) = self
                    .resolve_place_text(&norm, Some(mid), allow_web_lookup)
                    .await
                    && plausibly_named(&place.label, &item)
                {
                    if haversine_m(place.lat, place.lon, origin.0, origin.1) > 80.0
                        && haversine_m(place.lat, place.lon, dest.0, dest.1) > 80.0
                    {
                        plan.exclude_locations.push((place.lat, place.lon));
                        if let Some(poly) = build_point_box_polygon(place.lat, place.lon, 65.0) {
                            plan.exclude_polygons.push(poly);
                        }
                        plan.targets.push(AvoidTarget {
                            label: place.label.clone(),
                            norm_tokens: distinctive_road_tokens(&place.label),
                            road_number: extract_road_number(&place.label),
                            sampled_points: vec![(place.lat, place.lon)],
                            segments: Default::default(),
                        });
                        plan.avoided_labels
                            .push(format!("{} (one-trip avoid)", place.label));
                    }
                } else {
                    plan.unresolved.push(item);
                }
            }
        }

        // Inject known bridge/flyover segments when `no_flyovers` preference or "avoid flyover" is active.
        if want_bridges {
            let bridges = self
                .memory
                .query_bridge_roads_by_bbox(
                    bbox.min_lat,
                    bbox.max_lat,
                    bbox.min_lon,
                    bbox.max_lon,
                    12,
                )
                .await
                .unwrap_or_default();
            for br in bridges {
                if haversine_m(br.centroid_lat, br.centroid_lon, origin.0, origin.1) > 100.0
                    && haversine_m(br.centroid_lat, br.centroid_lon, dest.0, dest.1) > 100.0
                {
                    plan.exclude_locations.push((br.centroid_lat, br.centroid_lon));
                    if let Ok(pts) = decode_polyline6(&br.polyline6)
                        && let Some(poly) =
                            build_road_buffer_polygon(&pts, AVOID_POLYGON_HALF_WIDTH_M)
                    {
                        plan.exclude_polygons.push(poly);
                    }
                    plan.avoided_labels.push(format!("{} (flyover/bridge)", br.name));
                }
            }
        }

        Ok(plan)
    }
}

/// Inspect a returned Valhalla route against ephemeral `AvoidTarget`s.
/// Returns `(avoided_label, offending_lat_lon)` for any avoided road/place still traversed.
pub fn find_avoid_violations(
    route: &ValhallaRouteOption,
    targets: &[AvoidTarget],
    origin: (f64, f64),
    dest: (f64, f64),
) -> Vec<(String, (f64, f64))> {
    let mut violations = Vec::new();
    for target in targets {
        // Check 1: Maneuver street names
        let mut hit_coord: Option<(f64, f64)> = None;
        if !target.segments.is_empty() {
            let on_road: Vec<&[(f64, f64)]> = route
                .points
                .windows(2)
                .filter(|w| target.segments.contains(&segment_key(w[0], w[1])))
                .collect();
            let metres: f64 = on_road
                .iter()
                .map(|w| haversine_m(w[0].0, w[0].1, w[1].0, w[1].1))
                .sum();
            if metres > 30.0 {
                violations.push((target.label.clone(), on_road[0][0]));
            }
            continue;
        }
        for m in &route.rich_maneuvers {
            let Some(ref street) = m.street_name else {
                continue;
            };
            let s_norm = normalize_road_name(street);
            let s_tokens: Vec<String> = s_norm.split_whitespace().map(ToString::to_string).collect();
            if let Some(ref tnum) = target.road_number
                && let Some(snum) = extract_road_number(&s_norm)
                && &snum != tnum
            {
                continue;
            }
            let matched = !target.norm_tokens.is_empty()
                && target
                    .norm_tokens
                    .iter()
                    .all(|t| fuzzy_token_matches(t, &s_tokens));
            if matched
                && haversine_m(m.lat, m.lon, origin.0, origin.1) > 80.0
                && haversine_m(m.lat, m.lon, dest.0, dest.1) > 80.0
            {
                hit_coord = Some((m.lat, m.lon));
                break;
            }
        }

        // Check 2: Polyline geometric proximity to avoided road sample points
        if hit_coord.is_none() && !route.points.is_empty() {
            for &pt in &target.sampled_points {
                if haversine_m(pt.0, pt.1, origin.0, origin.1) <= 80.0
                    || haversine_m(pt.0, pt.1, dest.0, dest.1) <= 80.0
                {
                    continue;
                }
                if point_to_polyline_distance_m(pt.0, pt.1, &route.points)
                    < AVOID_PROXIMITY_VIOLATION_M
                {
                    hit_coord = Some(pt);
                    break;
                }
            }
        }

        if let Some(coord) = hit_coord {
            violations.push((target.label.clone(), coord));
        }
    }
    violations
}

/// Build a narrow Valhalla `[lon, lat]` exclusion polygon buffering a road polyline by `half_width_m`.
pub fn build_road_buffer_polygon(
    points: &[(f64, f64)],
    half_width_m: f64,
) -> Option<Vec<[f64; 2]>> {
    if points.is_empty() {
        return None;
    }
    if points.len() == 1 {
        return build_point_box_polygon(points[0].0, points[0].1, half_width_m.max(35.0));
    }

    // Subsample to <= 8 vertices so the polygon stays lightweight for Valhalla.
    let sub: Vec<(f64, f64)> = if points.len() <= 8 {
        points.to_vec()
    } else {
        let last = points.len() - 1;
        (0..8).map(|i| points[(i * last) / 7]).collect()
    };

    let mid_lat = sub[sub.len() / 2].0;
    let m_per_lat = 111_320.0;
    let m_per_lon = 111_320.0 * mid_lat.to_radians().cos().abs().max(0.2);

    let mut left_side: Vec<[f64; 2]> = Vec::with_capacity(sub.len());
    let mut right_side: Vec<[f64; 2]> = Vec::with_capacity(sub.len());

    for i in 0..sub.len() {
        let prev = sub[i.saturating_sub(1)];
        let next = sub[(i + 1).min(sub.len() - 1)];
        let dx = (next.1 - prev.1) * m_per_lon;
        let dy = (next.0 - prev.0) * m_per_lat;
        let len = (dx * dx + dy * dy).sqrt();
        let (nx, ny) = if len > 1e-3 {
            (-dy / len, dx / len)
        } else {
            (1.0, 0.0)
        };
        let d_lon = (nx * half_width_m) / m_per_lon;
        let d_lat = (ny * half_width_m) / m_per_lat;
        let (lat, lon) = sub[i];
        left_side.push([lon + d_lon, lat + d_lat]);
        right_side.push([lon - d_lon, lat - d_lat]);
    }

    let mut ring = left_side;
    for pt in right_side.into_iter().rev() {
        ring.push(pt);
    }
    if let Some(&first) = ring.first() {
        ring.push(first);
    }
    (ring.len() >= 4).then_some(ring)
}

fn build_point_box_polygon(lat: f64, lon: f64, half_m: f64) -> Option<Vec<[f64; 2]>> {
    let d_lat = half_m / 111_320.0;
    let d_lon = half_m / (111_320.0 * lat.to_radians().cos().abs().max(0.2));
    Some(vec![
        [lon - d_lon, lat - d_lat],
        [lon + d_lon, lat - d_lat],
        [lon + d_lon, lat + d_lat],
        [lon - d_lon, lat + d_lat],
        [lon - d_lon, lat - d_lat],
    ])
}

fn sample_avoid_points(pts: &[(f64, f64)], step_m: f64, max_pts: usize) -> Vec<(f64, f64)> {
    if pts.is_empty() {
        return Vec::new();
    }
    if pts.len() == 1 {
        return vec![pts[0]];
    }
    let mut cum = vec![0.0; pts.len()];
    for i in 1..pts.len() {
        cum[i] = cum[i - 1] + haversine_m(pts[i - 1].0, pts[i - 1].1, pts[i].0, pts[i].1);
    }
    let total = *cum.last().unwrap_or(&0.0);
    if total < step_m {
        return vec![interpolate_at_distance(pts, &cum, total * 0.5)];
    }
    let count = ((total / step_m).ceil() as usize).clamp(2, max_pts);
    (0..count)
        .map(|i| {
            let frac = (i as f64 + 0.5) / count as f64;
            interpolate_at_distance(pts, &cum, total * frac)
        })
        .collect()
}
