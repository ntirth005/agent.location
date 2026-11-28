use std::collections::HashSet;

use geo::{Contains, Coord, LineString, Point, Polygon};
use h3o::Resolution;
use h3o::geom::{ContainmentMode, TilerBuilder};
use serde_json::Value;

use crate::memory::cell_to_i64;
use crate::types::StopOrder;

/// Default dwell/service duration per errand stop in minutes.
pub const DEFAULT_STOP_SERVICE_MIN: f64 = 5.0;

/// Maximum stop count solved with exact Held-Karp dynamic programming (`2^N * N` states).
pub const EXACT_VRP_MAX_STOPS: usize = 8;

/// Input specification for a single errand stop in the constraint-aware VRP solver.
#[derive(Debug, Clone)]
pub struct VrpStop {
    pub label: String,
    pub order: StopOrder,
    /// Optional deadline expressed in minutes relative to trip departure (`arrival + service <= deadline`).
    pub deadline_rel_min: Option<f64>,
    /// Original human-readable `HH:MM` deadline string for conflict explanations.
    pub deadline_display: Option<String>,
    /// Expected service dwell time at this stop in minutes.
    pub service_min: f64,
}

/// Output from the constraint-aware VRP solver.
#[derive(Debug, Clone)]
pub struct VrpSolution {
    pub feasible: bool,
    /// Ordered indices into the input `stops` slice (`0..N`).
    pub ordered_indices: Vec<usize>,
    /// Total trip duration in minutes from origin through all stops (including dwell) to destination.
    pub total_duration_min: f64,
    /// Arrival minute (relative to departure) for each stop in `ordered_indices` order.
    pub arrival_times_min: Vec<f64>,
    /// Completion minute (`arrival + service`) for each stop in `ordered_indices` order.
    pub completion_times_min: Vec<f64>,
    /// Explicit human-readable explanation when hard precedence or deadline constraints conflict.
    pub conflict_reason: Option<String>,
}

/// Solve the multi-stop errand sequencing problem with hard `First`/`Last` precedence and
/// `before_hhmm` deadline constraints over an `(N + 2) x (N + 2)` travel-time matrix (in minutes).
///
/// Matrix node indexing:
/// - `0` = origin
/// - `1..=N` = stops `0..N`
/// - `N + 1` = destination
///
/// For `N <= 8`, runs an exact Held-Karp dynamic program minimizing arrival time at destination.
/// If no sequence satisfies all deadlines, computes the fastest precedence-valid sequence and
/// returns `feasible: false` with a concrete conflict explanation.
pub fn solve_vrp(stops: &[VrpStop], travel_min: &[Vec<f64>]) -> VrpSolution {
    let empty_prereqs = vec![0usize; stops.len()];
    solve_vrp_with_prereqs(stops, travel_min, &empty_prereqs)
}

/// General partial-order variant of `solve_vrp` enforcing arbitrary DAG prerequisites:
/// node `v` may only be visited once all nodes in bitmask `prereq_masks[v]` have been visited.
pub fn solve_vrp_with_prereqs(
    stops: &[VrpStop],
    travel_min: &[Vec<f64>],
    prereq_masks: &[usize],
) -> VrpSolution {
    let n = stops.len();
    let expected_dim = n + 2;

    if n == 0 {
        let direct = matrix_get(travel_min, 0, 1).unwrap_or(0.0);
        return VrpSolution {
            feasible: true,
            ordered_indices: Vec::new(),
            total_duration_min: direct,
            arrival_times_min: Vec::new(),
            completion_times_min: Vec::new(),
            conflict_reason: None,
        };
    }

    if travel_min.len() < expected_dim || travel_min.iter().any(|row| row.len() < expected_dim) {
        return VrpSolution {
            feasible: false,
            ordered_indices: (0..n).collect(),
            total_duration_min: 0.0,
            arrival_times_min: vec![0.0; n],
            completion_times_min: vec![0.0; n],
            conflict_reason: Some("travel-time matrix dimensions do not match stop count".to_string()),
        };
    }

    let mut normalized_prereqs = vec![0usize; n];
    let all_mask = if n < usize::BITS as usize {
        (1usize << n) - 1
    } else {
        usize::MAX
    };
    for (i, slot) in normalized_prereqs.iter_mut().enumerate() {
        let raw = prereq_masks.get(i).copied().unwrap_or(0) & all_mask;
        // Strip self-dependency bits defensively.
        let self_bit = if i < usize::BITS as usize { 1usize << i } else { 0 };
        *slot = raw & !self_bit;
    }

    if n <= EXACT_VRP_MAX_STOPS {
        if let Some(exact) = solve_held_karp(stops, travel_min, &normalized_prereqs, true) {
            return exact;
        }
        // Infeasible under hard deadlines: compute fastest precedence-valid schedule and explain conflict.
        let relaxed = solve_held_karp(stops, travel_min, &normalized_prereqs, false);
        return build_infeasible_solution(stops, travel_min, relaxed);
    }

    // Defensive heuristic fallback for N > 8: precedence groups + topological prereqs + earliest-deadline.
    solve_heuristic_large(stops, travel_min, &normalized_prereqs)
}

fn solve_held_karp(
    stops: &[VrpStop],
    travel_min: &[Vec<f64>],
    prereq_masks: &[usize],
    enforce_deadlines: bool,
) -> Option<VrpSolution> {
    let n = stops.len();
    let dest_node = n + 1;
    let total_masks = 1usize << n;
    let all_mask = total_masks - 1;

    let mut first_mask = 0usize;
    let mut last_mask = 0usize;
    for (i, s) in stops.iter().enumerate() {
        match s.order {
            StopOrder::First => first_mask |= 1 << i,
            StopOrder::Last => last_mask |= 1 << i,
            StopOrder::Any => {}
        }
    }
    let non_last_mask = all_mask & !last_mask;

    // dp[mask][last] = minimum completion time (arrival + service) after visiting `mask` ending at `last`.
    let mut dp = vec![vec![f64::INFINITY; n]; total_masks];
    let mut parent = vec![vec![None::<usize>; n]; total_masks];

    // Base cases: first stop visited directly from origin (node 0).
    for (i, stop) in stops.iter().enumerate() {
        let bit = 1usize << i;
        if prereq_masks[i] != 0 {
            continue;
        }
        if first_mask != 0 && (first_mask & bit) == 0 {
            continue;
        }
        if (last_mask & bit) != 0 && non_last_mask != 0 {
            continue;
        }
        let leg = matrix_get(travel_min, 0, i + 1)?;
        if !leg.is_finite() {
            continue;
        }
        let finish = leg + stop.service_min;
        if enforce_deadlines
            && let Some(dl) = stop.deadline_rel_min
            && finish > dl + 1e-6
        {
            continue;
        }
        dp[bit][i] = finish;
    }

    // DP transitions in increasing bitmask order.
    for mask in 1..total_masks {
        let all_first_done = (mask & first_mask) == first_mask;
        let all_non_last_done = (mask & non_last_mask) == non_last_mask;

        for u in 0..n {
            let cur_depart = dp[mask][u];
            if !cur_depart.is_finite() {
                continue;
            }

            let remaining = all_mask & !mask;
            let mut rem_iter = remaining;
            while rem_iter != 0 {
                let v = rem_iter.trailing_zeros() as usize;
                let v_bit = 1usize << v;
                rem_iter &= rem_iter - 1;

                // Enforce explicit partial-order DAG prerequisites (e.g. before_via / after_via / ordered vias).
                if (mask & prereq_masks[v]) != prereq_masks[v] {
                    continue;
                }
                // Enforce First prefix before any non-First stop.
                if !all_first_done && (first_mask & v_bit) == 0 {
                    continue;
                }
                // Enforce Last suffix only after all non-Last stops are visited.
                if (last_mask & v_bit) != 0 && !all_non_last_done {
                    continue;
                }

                let leg = match matrix_get(travel_min, u + 1, v + 1) {
                    Some(t) if t.is_finite() => t,
                    _ => continue,
                };
                let finish = cur_depart + leg + stops[v].service_min;

                if enforce_deadlines
                    && let Some(dl) = stops[v].deadline_rel_min
                    && finish > dl + 1e-6
                {
                    continue;
                }

                let next_mask = mask | v_bit;
                if finish < dp[next_mask][v] {
                    dp[next_mask][v] = finish;
                    parent[next_mask][v] = Some(u);
                }
            }
        }
    }

    // Pick ending stop minimizing arrival time at destination.
    let mut best_end: Option<usize> = None;
    let mut best_total = f64::INFINITY;
    for (u, &depart_u) in dp[all_mask].iter().enumerate() {
        if !depart_u.is_finite() {
            continue;
        }
        let to_dest = match matrix_get(travel_min, u + 1, dest_node) {
            Some(t) if t.is_finite() => t,
            _ => continue,
        };
        let total = depart_u + to_dest;
        if total < best_total {
            best_total = total;
            best_end = Some(u);
        }
    }

    let end_idx = best_end?;

    // Reconstruct optimal stop sequence.
    let mut rev_order = Vec::with_capacity(n);
    let mut cur_mask = all_mask;
    let mut cur_u = end_idx;
    loop {
        rev_order.push(cur_u);
        if let Some(prev) = parent[cur_mask][cur_u] {
            cur_mask &= !(1usize << cur_u);
            cur_u = prev;
        } else {
            break;
        }
    }
    rev_order.reverse();

    let (arrivals, completions, total_min) = evaluate_sequence(stops, travel_min, &rev_order);

    Some(VrpSolution {
        feasible: true,
        ordered_indices: rev_order,
        total_duration_min: total_min,
        arrival_times_min: arrivals,
        completion_times_min: completions,
        conflict_reason: None,
    })
}

fn build_infeasible_solution(
    stops: &[VrpStop],
    travel_min: &[Vec<f64>],
    relaxed: Option<VrpSolution>,
) -> VrpSolution {
    let fallback_order = relaxed
        .as_ref()
        .map(|s| s.ordered_indices.clone())
        .unwrap_or_else(|| (0..stops.len()).collect());

    let (arrivals, completions, total_min) = evaluate_sequence(stops, travel_min, &fallback_order);

    // Identify exact violated deadlines in the fastest precedence-valid schedule.
    let mut conflicts: Vec<String> = Vec::new();
    for (pos, &stop_idx) in fallback_order.iter().enumerate() {
        let stop = &stops[stop_idx];
        if let Some(dl) = stop.deadline_rel_min {
            let comp = completions[pos];
            if comp > dl + 1e-6 {
                let overrun = comp - dl;
                let direct_finish =
                    matrix_get(travel_min, 0, stop_idx + 1).unwrap_or(f64::INFINITY) + stop.service_min;
                let dl_tag = stop
                    .deadline_display
                    .as_deref()
                    .map(|s| format!("before {s}"))
                    .unwrap_or_else(|| format!("within {dl:.0} min"));

                if direct_finish > dl + 1e-6 {
                    conflicts.push(format!(
                        "'{}' cannot finish {} (needs {:.1} min direct travel + {:.0} min dwell, exceeds budget by {:.1} min)",
                        stop.label,
                        dl_tag,
                        direct_finish - stop.service_min,
                        stop.service_min,
                        direct_finish - dl
                    ));
                } else if stop.order == StopOrder::Last {
                    conflicts.push(format!(
                        "'{}' constrained to 'last' misses deadline {} by {:.1} min (earliest completion {:.1} min)",
                        stop.label, dl_tag, overrun, comp
                    ));
                } else {
                    conflicts.push(format!(
                        "'{}' misses deadline {} by {:.1} min (earliest completion {:.1} min)",
                        stop.label, dl_tag, overrun, comp
                    ));
                }
            }
        }
    }

    let reason = if conflicts.is_empty() {
        "no feasible stop sequence satisfies all precedence and deadline constraints".to_string()
    } else {
        format!("infeasible deadline conflict: {}", conflicts.join("; "))
    };

    VrpSolution {
        feasible: false,
        ordered_indices: fallback_order,
        total_duration_min: total_min,
        arrival_times_min: arrivals,
        completion_times_min: completions,
        conflict_reason: Some(reason),
    }
}

fn solve_heuristic_large(
    stops: &[VrpStop],
    travel_min: &[Vec<f64>],
    prereq_masks: &[usize],
) -> VrpSolution {
    let mut remaining: Vec<usize> = (0..stops.len()).collect();
    let mut visited_mask = 0usize;
    let mut ordered = Vec::with_capacity(stops.len());
    let mut cur_node = 0usize;

    while !remaining.is_empty() {
        let has_first = remaining.iter().any(|&i| stops[i].order == StopOrder::First);
        let has_non_last = remaining.iter().any(|&i| stops[i].order != StopOrder::Last);

        let eligible: Vec<usize> = remaining
            .iter()
            .enumerate()
            .filter(|&(_, &idx)| {
                let prereq_ok = idx >= usize::BITS as usize
                    || (visited_mask & prereq_masks[idx]) == prereq_masks[idx];
                let first_ok = !has_first || stops[idx].order == StopOrder::First;
                let last_ok = !has_non_last || stops[idx].order != StopOrder::Last;
                prereq_ok && first_ok && last_ok
            })
            .map(|(pos, _)| pos)
            .collect();

        let candidates = if eligible.is_empty() {
            (0..remaining.len()).collect::<Vec<_>>()
        } else {
            eligible
        };

        let best_pos = *candidates
            .iter()
            .min_by(|&&pos_a, &&pos_b| {
                let a = remaining[pos_a];
                let b = remaining[pos_b];
                let da = stops[a].deadline_rel_min.unwrap_or(f64::INFINITY);
                let db = stops[b].deadline_rel_min.unwrap_or(f64::INFINITY);
                da.total_cmp(&db).then_with(|| {
                    let ta = matrix_get(travel_min, cur_node, a + 1).unwrap_or(f64::INFINITY);
                    let tb = matrix_get(travel_min, cur_node, b + 1).unwrap_or(f64::INFINITY);
                    ta.total_cmp(&tb)
                })
            })
            .unwrap_or(&0);
        let chosen = remaining.remove(best_pos);
        if chosen < usize::BITS as usize {
            visited_mask |= 1usize << chosen;
        }
        ordered.push(chosen);
        cur_node = chosen + 1;
    }

    let (arrivals, completions, total_min) = evaluate_sequence(stops, travel_min, &ordered);
    let mut violated = Vec::new();
    for (pos, &idx) in ordered.iter().enumerate() {
        if let Some(dl) = stops[idx].deadline_rel_min
            && completions[pos] > dl + 1e-6
        {
            violated.push(format!(
                "'{}' exceeds deadline by {:.1} min",
                stops[idx].label,
                completions[pos] - dl
            ));
        }
    }

    VrpSolution {
        feasible: violated.is_empty(),
        ordered_indices: ordered,
        total_duration_min: total_min,
        arrival_times_min: arrivals,
        completion_times_min: completions,
        conflict_reason: if violated.is_empty() {
            None
        } else {
            Some(format!("infeasible deadline conflict: {}", violated.join("; ")))
        },
    }
}

fn evaluate_sequence(
    stops: &[VrpStop],
    travel_min: &[Vec<f64>],
    order: &[usize],
) -> (Vec<f64>, Vec<f64>, f64) {
    let dest_node = stops.len() + 1;
    let mut cur_node = 0usize;
    let mut cur_t = 0.0;
    let mut arrivals = Vec::with_capacity(order.len());
    let mut completions = Vec::with_capacity(order.len());

    for &idx in order {
        let leg = matrix_get(travel_min, cur_node, idx + 1).unwrap_or(0.0);
        cur_t += if leg.is_finite() { leg } else { 0.0 };
        arrivals.push((cur_t * 10.0).round() / 10.0);
        cur_t += stops[idx].service_min;
        completions.push((cur_t * 10.0).round() / 10.0);
        cur_node = idx + 1;
    }

    let final_leg = matrix_get(travel_min, cur_node, dest_node).unwrap_or(0.0);
    cur_t += if final_leg.is_finite() { final_leg } else { 0.0 };
    (arrivals, completions, (cur_t * 10.0).round() / 10.0)
}

fn matrix_get(matrix: &[Vec<f64>], row: usize, col: usize) -> Option<f64> {
    matrix.get(row).and_then(|r| r.get(col)).copied()
}

/// Parse a Valhalla GeoJSON `/isochrone` response (`FeatureCollection`, `Feature`, `Polygon`, or
/// `MultiPolygon`) into `geo::Polygon<f64>` geometries and their covering H3 Resolution 9 `i64` cells
/// via `h3o::geom::TilerBuilder`.
pub fn geojson_isochrone_to_h3_res9(geojson: &Value) -> (Vec<i64>, Vec<Polygon<f64>>) {
    let polygons = extract_geojson_polygons(geojson);
    if polygons.is_empty() {
        return (Vec::new(), Vec::new());
    }

    let mut tiler = TilerBuilder::new(Resolution::Nine)
        .containment_mode(ContainmentMode::Covers)
        .build();

    let mut added_any = false;
    for poly in &polygons {
        if tiler.add(poly.clone()).is_ok() {
            added_any = true;
        }
    }

    if !added_any {
        return (Vec::new(), polygons);
    }

    let mut unique: HashSet<i64> = HashSet::new();
    for cell in tiler.into_coverage() {
        unique.insert(cell_to_i64(cell));
    }
    (unique.into_iter().collect(), polygons)
}

/// Returns `true` if `(lat, lon)` lies inside any polygon in `polygons` (GeoJSON `(lon, lat)` coords).
pub fn point_in_any_polygon(lat: f64, lon: f64, polygons: &[Polygon<f64>]) -> bool {
    let pt = Point::new(lon, lat);
    polygons.iter().any(|poly| poly.contains(&pt))
}

fn extract_geojson_polygons(val: &Value) -> Vec<Polygon<f64>> {
    let mut out = Vec::new();
    let kind = val.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "FeatureCollection" => {
            if let Some(features) = val.get("features").and_then(Value::as_array) {
                for feat in features {
                    out.extend(extract_geojson_polygons(feat));
                }
            }
        }
        "Feature" => {
            if let Some(geom) = val.get("geometry") {
                out.extend(extract_geojson_polygons(geom));
            }
        }
        "Polygon" => {
            if let Some(rings) = val.get("coordinates").and_then(Value::as_array)
                && let Some(poly) = parse_polygon_rings(rings)
            {
                out.push(poly);
            }
        }
        "MultiPolygon" => {
            if let Some(polys) = val.get("coordinates").and_then(Value::as_array) {
                for poly_rings in polys {
                    if let Some(rings) = poly_rings.as_array()
                        && let Some(poly) = parse_polygon_rings(rings)
                    {
                        out.push(poly);
                    }
                }
            }
        }
        _ => {}
    }
    out
}

fn parse_polygon_rings(rings: &[Value]) -> Option<Polygon<f64>> {
    let ext = parse_ring(rings.first()?.as_array()?)?;
    let mut interiors = Vec::new();
    for hole in rings.iter().skip(1) {
        if let Some(arr) = hole.as_array()
            && let Some(ls) = parse_ring(arr)
        {
            interiors.push(ls);
        }
    }
    Some(Polygon::new(ext, interiors))
}

fn parse_ring(coords_json: &[Value]) -> Option<LineString<f64>> {
    let mut coords: Vec<Coord<f64>> = Vec::with_capacity(coords_json.len() + 1);
    for pt in coords_json {
        let arr = pt.as_array()?;
        let lon = arr.first()?.as_f64()?;
        let lat = arr.get(1)?.as_f64()?;
        if !lat.is_finite() || !lon.is_finite() || !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
            return None;
        }
        coords.push(Coord { x: lon, y: lat });
    }
    if coords.len() < 3 {
        return None;
    }
    if coords.first() != coords.last() {
        coords.push(coords[0]);
    }
    Some(LineString::from(coords))
}
