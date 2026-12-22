use std::collections::{HashMap, HashSet, VecDeque};

use crate::ports::EngineError;
use crate::types::{
    DisambiguationCandidate, PlanCompareResult, RouteCandidateSummary, RoutePreference,
    SelectedStop, SpatialIntent, VehicleProfile, point_to_polyline_distance_m,
};
use crate::valhalla::{ValhallaRouteOption, sample_polyline_h3_res9};

use super::sample_route_points;

#[derive(Debug, Clone)]
pub struct CachedCandidate {
    pub candidate_id: String,
    pub profile_label: String,
    pub option: ValhallaRouteOption,
    pub adjusted_duration_min: f64,
    pub distance_km: f64,
    pub avg_aqi: Option<f64>,
    pub score: f64,
    pub road_names: Vec<String>,
    pub h3_res9_cells: HashSet<i64>,
}

impl CachedCandidate {
    pub fn to_summary(&self, include_polyline: bool) -> RouteCandidateSummary {
        RouteCandidateSummary {
            candidate_id: self.candidate_id.clone(),
            profile_label: self.profile_label.clone(),
            total_duration_min: (self.adjusted_duration_min * 10.0).round() / 10.0,
            total_distance_km: (self.distance_km * 10.0).round() / 10.0,
            maneuver_count: self
                .option
                .rich_maneuvers
                .len()
                .max(self.option.maneuvers.len()),
            key_roads: self.road_names.iter().take(6).cloned().collect(),
            avg_aqi: self.avg_aqi.map(|v| (v * 10.0).round() / 10.0),
            score: (self.score * 100.0).round() / 100.0,
            encoded_polyline6: if include_polyline {
                Some(self.option.encoded_polyline6.clone())
            } else {
                None
            },
        }
    }
}

#[derive(Debug, Clone)]
pub struct CachedPlan {
    pub plan_id: String,
    pub created_at: i64,
    pub expires_at: i64,
    pub vehicle: VehicleProfile,
    pub origin_label: String,
    pub origin: (f64, f64),
    pub destination_label: String,
    pub destination: (f64, f64),
    pub hazards_avoided: Vec<String>,
    pub selected_stops: Vec<SelectedStop>,
    pub exclude_locations: Vec<(f64, f64)>,
    pub exclude_polygons: Vec<Vec<[f64; 2]>>,
    pub after_sunset: bool,
    pub route_prefs: Vec<RoutePreference>,
    pub candidates: Vec<CachedCandidate>,
}

#[derive(Debug)]
pub struct PlanCache {
    capacity: usize,
    ttl_s: i64,
    entries: HashMap<String, CachedPlan>,
    order: VecDeque<String>,
}

impl Default for PlanCache {
    fn default() -> Self {
        Self::new(32, 900)
    }
}

impl PlanCache {
    pub fn new(capacity: usize, ttl_s: i64) -> Self {
        Self {
            capacity: capacity.max(1),
            ttl_s: ttl_s.max(30),
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    pub fn ttl_s(&self) -> i64 {
        self.ttl_s
    }

    pub fn insert(&mut self, plan: CachedPlan, now_unix: i64) {
        self.purge_expired(now_unix);
        let id = plan.plan_id.clone();
        if self.entries.contains_key(&id) {
            self.order.retain(|k| k != &id);
        }
        while self.entries.len() >= self.capacity {
            if let Some(evicted) = self.order.pop_front() {
                self.entries.remove(&evicted);
            } else {
                break;
            }
        }
        self.order.push_back(id.clone());
        self.entries.insert(id, plan);
    }

    pub fn get(&mut self, plan_id: &str, now_unix: i64) -> Option<CachedPlan> {
        self.purge_expired(now_unix);
        let plan = self.entries.get(plan_id)?.clone();
        if plan.expires_at <= now_unix {
            self.entries.remove(plan_id);
            self.order.retain(|k| k != plan_id);
            return None;
        }
        self.order.retain(|k| k != plan_id);
        self.order.push_back(plan_id.to_string());
        Some(plan)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn purge_expired(&mut self, now_unix: i64) {
        let expired: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, p)| p.expires_at <= now_unix)
            .map(|(k, _)| k.clone())
            .collect();
        if expired.is_empty() {
            return;
        }
        for key in &expired {
            self.entries.remove(key);
        }
        self.order.retain(|k| self.entries.contains_key(k));
    }
}

/// Extract ordered unique street names from a route's maneuvers for Venn road comparisons.
pub fn extract_road_names(option: &ValhallaRouteOption) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for m in &option.rich_maneuvers {
        if let Some(ref s) = m.street_name {
            let trimmed = s.trim();
            if !trimmed.is_empty() && seen.insert(trimmed.to_lowercase()) {
                out.push(trimmed.to_string());
            }
        }
    }
    if out.is_empty() {
        for m in &option.rich_maneuvers {
            if let Some(road) = infer_road_from_instruction(&m.instruction)
                && seen.insert(road.to_lowercase())
            {
                out.push(road);
            }
        }
    }
    out
}

fn infer_road_from_instruction(instr: &str) -> Option<String> {
    for marker in [" onto ", " on ", " along "] {
        if let Some(pos) = instr.to_lowercase().find(marker) {
            let rest = instr[pos + marker.len()..].trim();
            let clean = rest.trim_end_matches('.').trim();
            if !clean.is_empty() && clean.len() <= 64 {
                return Some(clean.to_string());
            }
        }
    }
    None
}

/// Sample H3 Res 9 cells along a route candidate for overlap comparisons.
pub fn candidate_h3_res9_set(points: &[(f64, f64)]) -> HashSet<i64> {
    sample_polyline_h3_res9(points, None, 120.0, 0)
        .into_iter()
        .collect()
}

/// Compute sub-millisecond Venn road differences, H3 Res 9 overlap %, peak divergence, and metric deltas.
pub fn compare_cached_candidates(
    plan: &CachedPlan,
    candidate_a_id: &str,
    candidate_b_id: &str,
) -> Result<PlanCompareResult, EngineError> {
    let cand_a = plan
        .candidates
        .iter()
        .find(|c| c.candidate_id.eq_ignore_ascii_case(candidate_a_id.trim()))
        .ok_or_else(|| {
            EngineError::NotFound(format!(
                "candidate '{}' not found in plan '{}'",
                candidate_a_id, plan.plan_id
            ))
        })?;
    let cand_b = plan
        .candidates
        .iter()
        .find(|c| c.candidate_id.eq_ignore_ascii_case(candidate_b_id.trim()))
        .ok_or_else(|| {
            EngineError::NotFound(format!(
                "candidate '{}' not found in plan '{}'",
                candidate_b_id, plan.plan_id
            ))
        })?;

    let set_a_norm: HashSet<String> = cand_a
        .road_names
        .iter()
        .map(|s| s.to_lowercase())
        .collect();
    let set_b_norm: HashSet<String> = cand_b
        .road_names
        .iter()
        .map(|s| s.to_lowercase())
        .collect();

    let mut shared_roads = Vec::new();
    let mut only_in_a_roads = Vec::new();
    for r in &cand_a.road_names {
        if set_b_norm.contains(&r.to_lowercase()) {
            shared_roads.push(r.clone());
        } else {
            only_in_a_roads.push(r.clone());
        }
    }
    let only_in_b_roads: Vec<String> = cand_b
        .road_names
        .iter()
        .filter(|r| !set_a_norm.contains(&r.to_lowercase()))
        .cloned()
        .collect();

    let union_len = cand_a.h3_res9_cells.union(&cand_b.h3_res9_cells).count();
    let inter_len = cand_a
        .h3_res9_cells
        .intersection(&cand_b.h3_res9_cells)
        .count();
    let h3_overlap_pct = if union_len == 0 {
        100.0
    } else {
        ((inter_len as f64 / union_len as f64) * 1000.0).round() / 10.0
    };

    let sample_a = sample_route_points(&cand_a.option.points, 24);
    let sample_b = sample_route_points(&cand_b.option.points, 24);
    let mut peak_divergence_m = 0.0_f64;
    for &(lat, lon) in &sample_a {
        let d = point_to_polyline_distance_m(lat, lon, &cand_b.option.points);
        if d.is_finite() && d > peak_divergence_m {
            peak_divergence_m = d;
        }
    }
    for &(lat, lon) in &sample_b {
        let d = point_to_polyline_distance_m(lat, lon, &cand_a.option.points);
        if d.is_finite() && d > peak_divergence_m {
            peak_divergence_m = d;
        }
    }
    peak_divergence_m = peak_divergence_m.round();

    let duration_delta_min =
        ((cand_b.adjusted_duration_min - cand_a.adjusted_duration_min) * 10.0).round() / 10.0;
    let distance_delta_km = ((cand_b.distance_km - cand_a.distance_km) * 10.0).round() / 10.0;
    let aqi_delta = match (cand_a.avg_aqi, cand_b.avg_aqi) {
        (Some(a), Some(b)) => Some(((b - a) * 10.0).round() / 10.0),
        _ => None,
    };

    let time_phrase = if duration_delta_min.abs() < 0.1 {
        "same ETA".to_string()
    } else if duration_delta_min > 0.0 {
        format!("{:.1} min slower", duration_delta_min)
    } else {
        format!("{:.1} min faster", duration_delta_min.abs())
    };
    let dist_phrase = if distance_delta_km.abs() < 0.1 {
        "same distance".to_string()
    } else if distance_delta_km > 0.0 {
        format!("{:.1} km longer", distance_delta_km)
    } else {
        format!("{:.1} km shorter", distance_delta_km.abs())
    };
    let unique_b = if only_in_b_roads.is_empty() {
        String::new()
    } else {
        format!(" via {}", only_in_b_roads.iter().take(3).cloned().collect::<Vec<_>>().join(", "))
    };
    let summary = format!(
        "{} ({}) vs {} ({}): {}, {}, {:.0}% corridor overlap (peak divergence {:.0} m){unique_b}.",
        cand_b.candidate_id,
        cand_b.profile_label,
        cand_a.candidate_id,
        cand_a.profile_label,
        time_phrase,
        dist_phrase,
        h3_overlap_pct,
        peak_divergence_m
    );

    Ok(PlanCompareResult {
        ok: true,
        plan_id: plan.plan_id.clone(),
        candidate_a: cand_a.candidate_id.clone(),
        candidate_b: cand_b.candidate_id.clone(),
        duration_delta_min,
        distance_delta_km,
        aqi_delta,
        shared_roads,
        only_in_a_roads,
        only_in_b_roads,
        h3_overlap_pct,
        peak_divergence_m,
        summary,
    })
}

#[derive(Debug, Clone)]
pub struct PendingDisambiguation {
    pub token: String,
    pub field: String,
    pub query: String,
    pub intent: SpatialIntent,
    pub options: Vec<DisambiguationCandidate>,
    pub expires_at: i64,
}

#[derive(Debug)]
pub struct DisambiguationCache {
    capacity: usize,
    ttl_s: i64,
    entries: HashMap<String, PendingDisambiguation>,
    order: VecDeque<String>,
}

impl Default for DisambiguationCache {
    fn default() -> Self {
        Self::new(32, 300)
    }
}

impl DisambiguationCache {
    pub fn new(capacity: usize, ttl_s: i64) -> Self {
        Self {
            capacity: capacity.max(1),
            ttl_s: ttl_s.max(30),
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    pub fn ttl_s(&self) -> i64 {
        self.ttl_s
    }

    pub fn insert(&mut self, item: PendingDisambiguation, now_unix: i64) {
        self.purge_expired(now_unix);
        let tok = item.token.clone();
        while self.entries.len() >= self.capacity {
            if let Some(evicted) = self.order.pop_front() {
                self.entries.remove(&evicted);
            } else {
                break;
            }
        }
        self.order.push_back(tok.clone());
        self.entries.insert(tok, item);
    }

    pub fn take(&mut self, token: &str, now_unix: i64) -> Option<PendingDisambiguation> {
        self.purge_expired(now_unix);
        let item = self.entries.remove(token)?;
        self.order.retain(|k| k != token);
        if item.expires_at <= now_unix {
            return None;
        }
        Some(item)
    }

    fn purge_expired(&mut self, now_unix: i64) {
        let expired: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, p)| p.expires_at <= now_unix)
            .map(|(k, _)| k.clone())
            .collect();
        for key in &expired {
            self.entries.remove(key);
        }
        self.order.retain(|k| self.entries.contains_key(k));
    }
}
