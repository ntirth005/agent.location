use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::Utc;
use h3o::{LatLng, Resolution};
use tokio::task::JoinSet;

use super::lookup::distinct_places;
use super::normalize::levenshtein_bounded;
use crate::feeds::LazyWebEnrichmentService;
use crate::memory::{MemoryStore, cell_to_i64};
use crate::ports::{EngineError, EventSink};
use crate::types::{
    IntentAction, OsmPoi, SelectedStop, SpatialIntent, SpatialResult, StopConstraint,
    VehicleProfile, haversine_m, point_to_polyline_distance_m,
};
use crate::valhalla::{RoutingClient, ValhallaRouteOption, sample_polyline_h3_res9};
use crate::vrp::{geojson_isochrone_to_h3_res9, point_in_any_polygon};

use super::normalize::{
    corridor_category_synonyms, name_rank, extract_search_tokens, fuzzy_token_matches, normalize_road_name,
};
use super::via::ResolvedVia;
use super::{LocationEngine, ResolvedPlace};

impl<S: EventSink> LocationEngine<S> {
    pub(super) async fn execute_search_nearby(
        &self,
        intent: &SpatialIntent,
        vehicle: VehicleProfile,
    ) -> Result<SpatialResult, EngineError> {
        let origin = self
            .resolve_origin(intent.origin.as_deref(), intent.allow_web_lookup)
            .await?;
        let has_query = intent
            .query
            .as_deref()
            .is_some_and(|q| !q.trim().is_empty());
        let requested_radius_m = intent
            .radius_m
            .unwrap_or(if has_query { 60_000.0 } else { 5_000.0 })
            .clamp(100.0, 250_000.0);
        let limit = intent.limit.unwrap_or(5).clamp(1, 20);

        let categories: Vec<String> = intent
            .category
            .as_deref()
            .map(|c| {
                c.split(',')
                    .map(|part| part.trim().to_lowercase())
                    .filter(|part| !part.is_empty())
                    // Places come from several sources: a café may be stored as "cafe" or "food".
                    .flat_map(|part| {
                        let (mut same, _) = corridor_category_synonyms(&part);
                        if !same.contains(&part) {
                            same.push(part);
                        }
                        same
                    })
                    .collect()
            })
            .unwrap_or_default();

        // Set when a name is asked for ("Samdariya Mall") and not a kind of place ("petrol pump").
        let named = intent
            .query
            .as_deref()
            .map(str::trim)
            .filter(|q| !q.is_empty() && corridor_category_synonyms(&q.to_lowercase()).1.is_empty());
        let rank = |name: &str| named.map_or(0, |q| name_rank(name, q));

        let mut radius_tiers = vec![requested_radius_m];
        for tier in [60_000.0, 150_000.0, 250_000.0] {
            if tier > requested_radius_m + 1.0 {
                radius_tiers.push(tier);
            }
        }

        let mut query_tokens: Vec<String> = intent
            .query
            .as_deref()
            .map(extract_search_tokens)
            .unwrap_or_default();
        if let Some(ref q) = intent.query {
            let ql = q.trim().to_lowercase();
            let (_, syn_stems) = corridor_category_synonyms(&ql);
            for st in syn_stems {
                if !query_tokens.contains(&st) {
                    query_tokens.push(st);
                }
            }
        }

        let fts_matches = if let Some(ref q) = intent.query {
            if !q.trim().is_empty() {
                self.memory
                    .search_pois_fts(
                        q,
                        if categories.len() == 1 {
                            Some(categories[0].clone())
                        } else {
                            None
                        },
                        Some((origin.lat, origin.lon)),
                        40,
                    )
                    .await?
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };

        let mut candidates: Vec<OsmPoi> = Vec::new();
        let mut effective_radius_m = requested_radius_m;

        for tier_radius_m in radius_tiers {
            effective_radius_m = tier_radius_m;
            let mut tier_candidates: Vec<OsmPoi> = if tier_radius_m <= 5_000.0 {
                let ll = LatLng::new(origin.lat, origin.lon).map_err(|e| {
                    EngineError::BadArgs(format!("invalid origin coordinates: {e}"))
                })?;
                let center_cell = ll.to_cell(Resolution::Nine);
                let k = ((tier_radius_m / 280.0).ceil() as u32).clamp(1, 18);
                let ring_cells: Vec<i64> = center_cell
                    .grid_disk::<Vec<_>>(k)
                    .into_iter()
                    .map(cell_to_i64)
                    .collect();
                self.memory
                    .query_pois_by_h3_res9(ring_cells, categories.clone())
                    .await?
            } else {
                let d_lat = tier_radius_m / 111_320.0;
                let cos_lat = origin.lat.to_radians().cos().abs().max(0.2);
                let d_lon = d_lat / cos_lat;
                self.memory
                    .query_pois_by_bbox(
                        origin.lat - d_lat,
                        origin.lat + d_lat,
                        origin.lon - d_lon,
                        origin.lon + d_lon,
                        categories.clone(),
                        400,
                    )
                    .await?
            };

            if let Some(ref q) = intent.query {
                let q_lower = q.trim().to_lowercase();
                if !q_lower.is_empty() {
                    tier_candidates.retain(|p| {
                        let name_l = p.name.to_lowercase();
                        let tags_l = p.raw_tags_json.to_lowercase();
                        if name_l.contains(&q_lower) || tags_l.contains(&q_lower) {
                            return true;
                        }
                        if query_tokens
                            .iter()
                            .any(|tok| name_l.contains(tok) || tags_l.contains(tok))
                        {
                            return true;
                        }
                        // "Apollo Pharmacy" is mapped as "appolo pharmcy".
                        misspelt_name(&q_lower, &name_l)
                    });

                    let mut seen: HashSet<String> =
                        tier_candidates.iter().map(|p| p.osm_id.clone()).collect();
                    for fts_poi in &fts_matches {
                        if haversine_m(origin.lat, origin.lon, fts_poi.lat, fts_poi.lon)
                            <= tier_radius_m
                            && seen.insert(fts_poi.osm_id.clone())
                        {
                            tier_candidates.push(fts_poi.clone());
                        }
                    }
                }
            }

            tier_candidates
                .retain(|p| haversine_m(origin.lat, origin.lon, p.lat, p.lon) <= tier_radius_m);

            if !tier_candidates.is_empty() {
                candidates = tier_candidates;
                break;
            }
        }

        if candidates.is_empty() && !fts_matches.is_empty() {
            candidates = fts_matches;
            if let Some(furthest) = candidates
                .iter()
                .map(|p| haversine_m(origin.lat, origin.lon, p.lat, p.lon))
                .reduce(f64::max)
            {
                effective_radius_m = furthest.max(effective_radius_m);
            }
        }

        if named.is_some() && candidates.iter().any(|p| rank(&p.name) == 0) {
            candidates.retain(|p| rank(&p.name) < 2);
        }
        candidates.sort_by(|a, b| {
            let da = haversine_m(origin.lat, origin.lon, a.lat, a.lon);
            let db = haversine_m(origin.lat, origin.lon, b.lat, b.lon);
            rank(&a.name).cmp(&rank(&b.name)).then(da.total_cmp(&db))
        });
        let mut candidates = distinct_places(candidates);
        candidates.truncate(15);

        let overlay_map = self.load_overlay_map_for_pois(&candidates).await?;

        let targets: Vec<(f64, f64)> = candidates.iter().map(|p| (p.lat, p.lon)).collect();
        let matrix = if !targets.is_empty() {
            self.valhalla
                .sources_to_targets(&[(origin.lat, origin.lon)], &targets, vehicle)
                .await
                .ok()
        } else {
            None
        };

        let open_statuses = resolve_open_statuses_batch(
            &self.memory,
            &self.enrichment,
            &candidates,
            intent.allow_web_lookup,
        )
        .await;
        let mut ranked: Vec<(f64, SelectedStop)> = Vec::with_capacity(candidates.len());
        for (idx, poi) in candidates.into_iter().enumerate() {
            let straight_km = haversine_m(origin.lat, origin.lon, poi.lat, poi.lon) / 1000.0;
            let travel_min = matrix
                .as_ref()
                .and_then(|m| m.first())
                .and_then(|row| row.get(idx))
                .and_then(|cell| cell.duration_s)
                .map(|s| s / 60.0)
                .unwrap_or_else(|| (straight_km / 40.0) * 60.0);

            let open_now = open_statuses.get(idx).copied().flatten();
            // A place asked for by name is shown even when it is closed.
            let closed = open_now == Some(false);
            if closed && !(named.is_some() && rank(&poi.name) == 0) {
                continue;
            }

            let overlay = overlay_map.get(&poi.osm_id);
            let weight_delta = overlay.map(|o| o.weight_delta).unwrap_or(0.0);
            let note_raw = overlay.map(|o| o.note.clone()).unwrap_or_default();
            let note_raw = match (closed, note_raw.is_empty()) {
                (true, true) => "closed now".to_string(),
                (true, false) => format!("closed now · {note_raw}"),
                (false, _) => note_raw,
            };
            let personal_note = if note_raw.is_empty() {
                format!("{straight_km:.1} km away")
            } else {
                format!("{straight_km:.1} km away · {note_raw}")
            };
            let score = travel_min - (weight_delta * 0.05);

            ranked.push((
                score,
                SelectedStop {
                    order: 0,
                    osm_id: poi.osm_id,
                    name: poi.name,
                    category: poi.category,
                    lat: poi.lat,
                    lon: poi.lon,
                    detour_min: (travel_min * 10.0).round() / 10.0,
                    open_now,
                    personal_note,
                },
            ));
        }

        ranked.sort_by(|a, b| rank(&a.1.name).cmp(&rank(&b.1.name)).then(a.0.total_cmp(&b.0)));
        let selected_stops: Vec<SelectedStop> = ranked
            .into_iter()
            .take(limit)
            .enumerate()
            .map(|(i, (_, mut stop))| {
                stop.order = i + 1;
                stop
            })
            .collect();

        let expanded_note = if effective_radius_m > requested_radius_m + 1.0 {
            format!(
                " (expanded range from {:.0} km to {:.0} km)",
                requested_radius_m / 1000.0,
                effective_radius_m / 1000.0
            )
        } else {
            format!(" within {:.0} km", effective_radius_m / 1000.0)
        };

        let summary = if selected_stops.is_empty() {
            format!(
                "No matching places found around {} even after expanding search to {:.0} km.",
                origin.label,
                effective_radius_m / 1000.0
            )
        } else {
            let names: Vec<String> = selected_stops
                .iter()
                .map(|s| format!("{} ({})", s.name, s.personal_note))
                .collect();
            let found = match named {
                Some(q) if selected_stops.iter().all(|s| rank(&s.name) == 2) => {
                    format!("No place named \"{q}\" was found. Loosely related: ")
                }
                _ => "Found ".to_string(),
            };
            format!(
                "{found}{} place(s) around {}{}: {}.",
                selected_stops.len(),
                origin.label,
                expanded_note,
                names.join(", ")
            )
        };

        Ok(SpatialResult {
            ok: true,
            action: IntentAction::SearchNearby,
            vehicle,
            feasible: !selected_stops.is_empty(),
            summary,
            total_duration_min: selected_stops.first().map(|s| s.detour_min).unwrap_or(0.0),
            total_distance_km: 0.0,
            eta_local: None,
            recommended_depart_local: None,
            hazards_avoided: Vec::new(),
            selected_stops,
            next_maneuvers: Vec::new(),
            maneuvers: Vec::new(),
            encoded_polyline6: String::new(),
            trips: Vec::new(),
            range_warning: None,
            ambient: None,
            plan_id: None,
            candidates: Vec::new(),
            disambiguation: None,
        })
    }

    pub(super) async fn execute_isochrone(
        &self,
        intent: &SpatialIntent,
        vehicle: VehicleProfile,
    ) -> Result<SpatialResult, EngineError> {
        let origin = self
            .resolve_origin(intent.origin.as_deref(), intent.allow_web_lookup)
            .await?;
        let budget_min = intent.time_budget_min.unwrap_or(20.0).max(2.0);
        let one_way_min = budget_min / 2.0;
        let limit = intent.limit.unwrap_or(10).clamp(1, 25);

        let dest_opt = if let Some(ref raw_dest) = intent.destination
            && !raw_dest.trim().is_empty()
        {
            Some(
                self.resolve_place_text(
                    raw_dest.trim(),
                    Some((origin.lat, origin.lon)),
                    intent.allow_web_lookup,
                )
                .await?,
            )
        } else {
            None
        };

        let (polys_a, polys_b, prism_cells) = if let Some(ref dest) = dest_opt
            && haversine_m(origin.lat, origin.lon, dest.lat, dest.lon) > 50.0
        {
            let (geojson_a, geojson_b) = tokio::try_join!(
                self.valhalla.isochrone_with_direction(
                    origin.lat,
                    origin.lon,
                    one_way_min,
                    vehicle,
                    false
                ),
                self.valhalla.isochrone_with_direction(
                    dest.lat,
                    dest.lon,
                    one_way_min,
                    vehicle,
                    true
                ),
            )?;
            let (cells_a, pa) = geojson_isochrone_to_h3_res9(&geojson_a);
            let (cells_b, pb) = geojson_isochrone_to_h3_res9(&geojson_b);
            let set_b: HashSet<i64> = cells_b.into_iter().collect();
            let inter: Vec<i64> = cells_a.into_iter().filter(|c| set_b.contains(c)).collect();
            (pa, pb, inter)
        } else {
            let geojson_a = self
                .valhalla
                .isochrone_with_direction(origin.lat, origin.lon, one_way_min, vehicle, false)
                .await?;
            let (cells_a, pa) = geojson_isochrone_to_h3_res9(&geojson_a);
            (pa, Vec::new(), cells_a)
        };

        let watches = self
            .memory
            .list_active_watches(Utc::now().timestamp())
            .await
            .unwrap_or_default();
        let watched_categories: HashSet<String> = watches
            .iter()
            .flat_map(|w| w.categories.iter().map(|c| c.trim().to_lowercase()))
            .collect();

        let categories: Vec<String> = if let Some(ref cat) = intent.category {
            let trimmed = cat.trim().to_lowercase();
            if trimmed.is_empty() {
                Vec::new()
            } else {
                vec![trimmed]
            }
        } else if !intent.stops.is_empty() {
            intent
                .stops
                .iter()
                .map(|s| s.category.trim().to_lowercase())
                .filter(|s| !s.is_empty())
                .collect::<HashSet<_>>()
                .into_iter()
                .collect()
        } else if !watched_categories.is_empty() {
            watched_categories.iter().cloned().collect()
        } else {
            Vec::new()
        };

        let mut candidates = if prism_cells.is_empty() {
            Vec::new()
        } else {
            self.memory
                .query_pois_by_h3_res9(prism_cells, categories)
                .await?
        };

        if !polys_a.is_empty() {
            candidates.retain(|p| point_in_any_polygon(p.lat, p.lon, &polys_a));
        }
        if !polys_b.is_empty() {
            candidates.retain(|p| point_in_any_polygon(p.lat, p.lon, &polys_b));
        }

        if let Some(ref q) = intent.query {
            let ql = q.trim().to_lowercase();
            if !ql.is_empty() {
                candidates.retain(|p| p.name.to_lowercase().contains(&ql));
            }
        }

        let end_anchor = dest_opt
            .as_ref()
            .map(|d| (d.lat, d.lon))
            .unwrap_or((origin.lat, origin.lon));

        candidates.sort_by(|a, b| {
            let da = haversine_m(origin.lat, origin.lon, a.lat, a.lon)
                + haversine_m(a.lat, a.lon, end_anchor.0, end_anchor.1);
            let db = haversine_m(origin.lat, origin.lon, b.lat, b.lon)
                + haversine_m(b.lat, b.lon, end_anchor.0, end_anchor.1);
            da.total_cmp(&db)
        });
        candidates.truncate(25);

        let overlay_map = self.load_overlay_map_for_pois(&candidates).await?;
        let pts: Vec<(f64, f64)> = candidates.iter().map(|p| (p.lat, p.lon)).collect();

        let (from_origin, to_end) = if !pts.is_empty() {
            let origin_slice = [(origin.lat, origin.lon)];
            let end_slice = [end_anchor];
            let (r1, r2) = tokio::join!(
                self.valhalla
                    .sources_to_targets(&origin_slice, &pts, vehicle),
                self.valhalla.sources_to_targets(&pts, &end_slice, vehicle),
            );
            (r1.ok(), r2.ok())
        } else {
            (None, None)
        };

        let open_statuses = resolve_open_statuses_batch(
            &self.memory,
            &self.enrichment,
            &candidates,
            intent.allow_web_lookup,
        )
        .await;
        let mut ranked: Vec<(f64, SelectedStop)> = Vec::new();
        for (idx, poi) in candidates.into_iter().enumerate() {
            let t1 = from_origin
                .as_ref()
                .and_then(|m| m.first())
                .and_then(|row| row.get(idx))
                .and_then(|cell| cell.duration_s);
            let t2 = to_end
                .as_ref()
                .and_then(|m| m.get(idx))
                .and_then(|row| row.first())
                .and_then(|cell| cell.duration_s);

            let round_trip_min = match (t1, t2) {
                (Some(a), Some(b)) => (a + b) / 60.0,
                _ => {
                    (haversine_m(origin.lat, origin.lon, poi.lat, poi.lon)
                        + haversine_m(poi.lat, poi.lon, end_anchor.0, end_anchor.1))
                        / 500.0
                }
            };

            if round_trip_min > budget_min + 1e-6 {
                continue;
            }

            let open_now = open_statuses.get(idx).copied().flatten();
            if open_now == Some(false) {
                continue;
            }

            let overlay = overlay_map.get(&poi.osm_id);
            let weight_delta = overlay.map(|o| o.weight_delta).unwrap_or(0.0);
            let personal_note = overlay.map(|o| o.note.clone()).unwrap_or_default();
            let watch_boost = if watched_categories.contains(&poi.category.to_lowercase()) {
                1.5
            } else {
                0.0
            };
            let score = round_trip_min - (weight_delta * 0.05) - watch_boost;

            ranked.push((
                score,
                SelectedStop {
                    order: 0,
                    osm_id: poi.osm_id,
                    name: poi.name,
                    category: poi.category,
                    lat: poi.lat,
                    lon: poi.lon,
                    detour_min: (round_trip_min * 10.0).round() / 10.0,
                    open_now,
                    personal_note,
                },
            ));
        }

        ranked.sort_by(|a, b| a.0.total_cmp(&b.0));
        let selected_stops: Vec<SelectedStop> = ranked
            .into_iter()
            .take(limit)
            .enumerate()
            .map(|(i, (_, mut stop))| {
                stop.order = i + 1;
                stop
            })
            .collect();

        let prism_desc = match &dest_opt {
            Some(dest) => format!("between {} and {}", origin.label, dest.label),
            None => format!("from {}", origin.label),
        };
        let summary = if selected_stops.is_empty() {
            format!(
                "No reachable stops found within {:.1} min time-space prism {}.",
                budget_min, prism_desc
            )
        } else {
            let names: Vec<&str> = selected_stops.iter().take(5).map(|s| s.name.as_str()).collect();
            format!(
                "Found {} reachable stop(s) within {:.1} min time-space prism {}: {}.",
                selected_stops.len(),
                budget_min,
                prism_desc,
                names.join(", ")
            )
        };

        Ok(SpatialResult {
            ok: true,
            action: IntentAction::Isochrone,
            vehicle,
            feasible: !selected_stops.is_empty(),
            summary,
            total_duration_min: selected_stops
                .first()
                .map(|s| s.detour_min)
                .unwrap_or(budget_min),
            total_distance_km: 0.0,
            eta_local: None,
            recommended_depart_local: None,
            hazards_avoided: Vec::new(),
            selected_stops,
            next_maneuvers: Vec::new(),
            maneuvers: Vec::new(),
            encoded_polyline6: String::new(),
            trips: Vec::new(),
            range_warning: None,
            ambient: None,
            plan_id: None,
            candidates: Vec::new(),
            disambiguation: None,
        })
    }

    /// Match each `StopConstraint` to its best open corridor POI, honoring `before_via`, `after_via`,
    /// and `near` positional anchors when slicing the corridor polyline.
    /// Returns `(matched_stops, unfulfilled_stops, positional_notes)`.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn match_corridor_stop_specs(
        &self,
        origin: &ResolvedPlace,
        dest: &ResolvedPlace,
        base_route: &ValhallaRouteOption,
        stops: &[StopConstraint],
        resolved_vias: &[ResolvedVia],
        max_detour_min: f64,
        vehicle: VehicleProfile,
        allow_web_lookup: bool,
    ) -> Result<(Vec<(SelectedStop, usize)>, Vec<String>, Vec<String>), EngineError> {
        let mut matched: Vec<(SelectedStop, usize)> = Vec::new();
        let mut used_osm_ids: HashSet<String> = HashSet::new();
        let mut unfulfilled: Vec<String> = Vec::new();
        let mut positional_notes: Vec<String> = Vec::new();

        let mid = ((origin.lat + dest.lat) * 0.5, (origin.lon + dest.lon) * 0.5);
        let last_idx = base_route.points.len().saturating_sub(1);

        // Pre-resolve positional anchors for every stop spec, then fan out corridor searches concurrently.
        struct PreparedStopSpec {
            spec_idx: usize,
            spec: StopConstraint,
            slice_bounds: Option<(usize, usize)>,
            near_anchor: Option<(f64, f64)>,
            positional_anchor_fallback: Option<(f64, f64)>,
            positional_desc: Option<String>,
        }

        let mut prepared = Vec::with_capacity(stops.len());
        for (spec_idx, spec) in stops.iter().enumerate() {
            let mut slice_start = 0usize;
            let mut slice_end = last_idx;
            let mut has_positional_slice = false;
            let mut positional_anchor_fallback: Option<(f64, f64)> = None;
            let mut positional_desc: Option<String> = None;

            if let Some(ref bv) = spec.before_via
                && let Some(anchor) = self
                    .resolve_positional_anchor(bv, resolved_vias, mid, allow_web_lookup)
                    .await
                && let Some(idx) = nearest_point_index(&base_route.points, anchor)
            {
                slice_end = idx.min(last_idx);
                has_positional_slice = true;
                positional_anchor_fallback = Some(anchor);
                positional_desc = Some(format!("before {}", bv.trim()));
            }
            if let Some(ref av) = spec.after_via
                && let Some(anchor) = self
                    .resolve_positional_anchor(av, resolved_vias, mid, allow_web_lookup)
                    .await
                && let Some(idx) = nearest_point_index(&base_route.points, anchor)
            {
                slice_start = idx.min(last_idx);
                has_positional_slice = true;
                if positional_anchor_fallback.is_none() {
                    positional_anchor_fallback = Some(anchor);
                }
                positional_desc = Some(match positional_desc {
                    Some(prev) => format!("{prev} and after {}", av.trim()),
                    None => format!("after {}", av.trim()),
                });
            }

            let slice_bounds =
                if has_positional_slice && slice_start <= slice_end && !base_route.points.is_empty()
                {
                    Some((slice_start, slice_end))
                } else {
                    None
                };

            let near_anchor = if let Some(ref near_q) = spec.near
                && !near_q.trim().is_empty()
            {
                self.resolve_positional_anchor(near_q, resolved_vias, mid, allow_web_lookup)
                    .await
            } else {
                None
            };

            prepared.push(PreparedStopSpec {
                spec_idx,
                spec: spec.clone(),
                slice_bounds,
                near_anchor,
                positional_anchor_fallback,
                positional_desc,
            });
        }

        type SpecCandidateRow = (
            usize,
            StopConstraint,
            Vec<SelectedStop>,
            bool,
            Option<String>,
        );
        let mut per_spec_results: Vec<SpecCandidateRow> = Vec::with_capacity(prepared.len());

        if prepared.len() <= 1 {
            for p in prepared {
                let mut candidates = self
                    .search_corridor_candidates(
                        origin,
                        dest,
                        base_route,
                        &p.spec.category,
                        p.spec.query.as_deref(),
                        max_detour_min,
                        8,
                        vehicle,
                        allow_web_lookup,
                        p.slice_bounds,
                        p.near_anchor,
                    )
                    .await?;
                let mut relaxed_slice = false;
                if candidates.is_empty() && p.slice_bounds.is_some() {
                    relaxed_slice = true;
                    candidates = self
                        .search_corridor_candidates(
                            origin,
                            dest,
                            base_route,
                            &p.spec.category,
                            p.spec.query.as_deref(),
                            max_detour_min,
                            8,
                            vehicle,
                            allow_web_lookup,
                            None,
                            p.near_anchor.or(p.positional_anchor_fallback),
                        )
                        .await?;
                }
                per_spec_results.push((
                    p.spec_idx,
                    p.spec,
                    candidates,
                    relaxed_slice,
                    p.positional_desc,
                ));
            }
        } else {
            let mut join_set = JoinSet::new();
            for p in prepared {
                let memory = self.memory.clone();
                let valhalla = self.valhalla.clone();
                let enrichment = Arc::clone(&self.enrichment);
                let origin_c = origin.clone();
                let dest_c = dest.clone();
                let route_c = base_route.clone();
                join_set.spawn(async move {
                    let mut candidates = search_corridor_candidates_detached(
                        &memory,
                        &valhalla,
                        &enrichment,
                        &origin_c,
                        &dest_c,
                        &route_c,
                        &p.spec.category,
                        p.spec.query.as_deref(),
                        max_detour_min,
                        8,
                        vehicle,
                        allow_web_lookup,
                        p.slice_bounds,
                        p.near_anchor,
                    )
                    .await?;
                    let mut relaxed_slice = false;
                    if candidates.is_empty() && p.slice_bounds.is_some() {
                        relaxed_slice = true;
                        candidates = search_corridor_candidates_detached(
                            &memory,
                            &valhalla,
                            &enrichment,
                            &origin_c,
                            &dest_c,
                            &route_c,
                            &p.spec.category,
                            p.spec.query.as_deref(),
                            max_detour_min,
                            8,
                            vehicle,
                            allow_web_lookup,
                            None,
                            p.near_anchor.or(p.positional_anchor_fallback),
                        )
                        .await?;
                    }
                    Ok::<_, EngineError>((
                        p.spec_idx,
                        p.spec,
                        candidates,
                        relaxed_slice,
                        p.positional_desc,
                    ))
                });
            }
            while let Some(joined) = join_set.join_next().await {
                if let Ok(res) = joined {
                    per_spec_results.push(res?);
                }
            }
            per_spec_results.sort_by_key(|(idx, _, _, _, _)| *idx);
        }

        for (spec_idx, spec, candidates, relaxed_slice, positional_desc) in per_spec_results {
            if let Some(stop) = candidates
                .into_iter()
                .find(|c| used_osm_ids.insert(c.osm_id.clone()))
            {
                if relaxed_slice
                    && let Some(ref pdesc) = positional_desc
                {
                    positional_notes.push(format!(
                        "no {} mapped {}; selected closest near corridor ({})",
                        spec.category, pdesc, stop.name
                    ));
                }
                matched.push((stop, spec_idx));
            } else {
                let desc = match &spec.query {
                    Some(q) if !q.trim().is_empty() => format!("{} ({})", spec.category, q.trim()),
                    _ => spec.category.clone(),
                };
                unfulfilled.push(desc);
            }
        }

        Ok((matched, unfulfilled, positional_notes))
    }

    pub(super) async fn resolve_positional_anchor(
        &self,
        phrase: &str,
        resolved_vias: &[ResolvedVia],
        bias: (f64, f64),
        allow_web_lookup: bool,
    ) -> Option<(f64, f64)> {
        if let Some(idx) = find_matching_via_index(phrase, resolved_vias) {
            return Some(resolved_vias[idx].anchor);
        }
        self.resolve_place_text(phrase, Some(bias), allow_web_lookup)
            .await
            .ok()
            .map(|p| (p.lat, p.lon))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn search_corridor_candidates(
        &self,
        origin: &ResolvedPlace,
        dest: &ResolvedPlace,
        base_route: &ValhallaRouteOption,
        category: &str,
        query: Option<&str>,
        max_detour_min: f64,
        limit: usize,
        vehicle: VehicleProfile,
        allow_web_lookup: bool,
        slice_bounds: Option<(usize, usize)>,
        near_anchor: Option<(f64, f64)>,
    ) -> Result<Vec<SelectedStop>, EngineError> {
        search_corridor_candidates_detached(
            &self.memory,
            &self.valhalla,
            &self.enrichment,
            origin,
            dest,
            base_route,
            category,
            query,
            max_detour_min,
            limit,
            vehicle,
            allow_web_lookup,
            slice_bounds,
            near_anchor,
        )
        .await
    }
}

async fn resolve_open_statuses_batch(
    memory: &MemoryStore,
    enrichment: &Arc<LazyWebEnrichmentService>,
    candidates: &[OsmPoi],
    allow_web_lookup: bool,
) -> Vec<Option<bool>> {
    if candidates.is_empty() {
        return Vec::new();
    }
    let mut results = vec![None; candidates.len()];
    let web_limit = if allow_web_lookup {
        candidates.len().min(3)
    } else {
        0
    };

    if web_limit > 0 {
        let mut join_set = JoinSet::new();
        for (idx, poi) in candidates.iter().take(web_limit).enumerate() {
            let mem = memory.clone();
            let enr = Arc::clone(enrichment);
            let p = poi.clone();
            join_set.spawn(async move {
                let status = open_status_there(&enr, &mem, &p, true).await;
                (idx, status)
            });
        }
        while let Some(joined) = join_set.join_next().await {
            if let Ok((idx, status)) = joined {
                results[idx] = status;
            }
        }
    }

    for (idx, poi) in candidates.iter().enumerate().skip(web_limit) {
        results[idx] = open_status_there(enrichment, memory, poi, false).await;
    }
    results
}

/// Open or closed by the clock where the place is, not the server's. `None` when not known.
async fn open_status_there(
    enrichment: &LazyWebEnrichmentService,
    memory: &MemoryStore,
    poi: &OsmPoi,
    allow_web_lookup: bool,
) -> Option<bool> {
    let times = crate::clock::possible_times(poi.lat, poi.lon, Utc::now().naive_utc());
    let mut status = None;
    for (i, now) in times.into_iter().enumerate() {
        let then = enrichment.resolve_open_status(memory, poi, now, allow_web_lookup).await;
        if i > 0 && then != status {
            return None;
        }
        status = then;
    }
    status
}

#[allow(clippy::too_many_arguments)]
async fn search_corridor_candidates_detached(
    memory: &MemoryStore,
    valhalla: &RoutingClient,
    enrichment: &Arc<LazyWebEnrichmentService>,
    origin: &ResolvedPlace,
    dest: &ResolvedPlace,
    base_route: &ValhallaRouteOption,
    category: &str,
    query: Option<&str>,
    max_detour_min: f64,
    limit: usize,
    vehicle: VehicleProfile,
    allow_web_lookup: bool,
    slice_bounds: Option<(usize, usize)>,
    near_anchor: Option<(f64, f64)>,
) -> Result<Vec<SelectedStop>, EngineError> {
    let route_points = match slice_bounds {
        Some((s, e)) if s <= e && e < base_route.points.len() => &base_route.points[s..=e],
        _ => &base_route.points,
    };
    let base_duration_s = base_route.duration_s;
    let cat = category.trim().to_lowercase();
    let query_clean = query.map(str::trim).filter(|q| !q.is_empty());

    let mut min_lat = if slice_bounds.is_some() {
        f64::INFINITY
    } else {
        origin.lat.min(dest.lat)
    };
    let mut max_lat = if slice_bounds.is_some() {
        f64::NEG_INFINITY
    } else {
        origin.lat.max(dest.lat)
    };
    let mut min_lon = if slice_bounds.is_some() {
        f64::INFINITY
    } else {
        origin.lon.min(dest.lon)
    };
    let mut max_lon = if slice_bounds.is_some() {
        f64::NEG_INFINITY
    } else {
        origin.lon.max(dest.lon)
    };
    for &(lat, lon) in route_points {
        min_lat = min_lat.min(lat);
        max_lat = max_lat.max(lat);
        min_lon = min_lon.min(lon);
        max_lon = max_lon.max(lon);
    }
    if let Some((nlat, nlon)) = near_anchor {
        min_lat = min_lat.min(nlat);
        max_lat = max_lat.max(nlat);
        min_lon = min_lon.min(nlon);
        max_lon = max_lon.max(nlon);
    }
    if !min_lat.is_finite() {
        min_lat = origin.lat.min(dest.lat);
        max_lat = origin.lat.max(dest.lat);
        min_lon = origin.lon.min(dest.lon);
        max_lon = origin.lon.max(dest.lon);
    }

    let margin_m = (max_detour_min * 450.0).clamp(1_500.0, 25_000.0);
    let d_lat = margin_m / 111_320.0;
    let mid_lat = (min_lat + max_lat) * 0.5;
    let mid_lon = (min_lon + max_lon) * 0.5;
    let cos_lat = mid_lat.to_radians().cos().abs().max(0.2);
    let d_lon = d_lat / cos_lat;
    let bbox_min_lat = min_lat - d_lat;
    let bbox_max_lat = max_lat + d_lat;
    let bbox_min_lon = min_lon - d_lon;
    let bbox_max_lon = max_lon + d_lon;

    let in_expanded_bbox = |p: &OsmPoi| -> bool {
        p.lat >= bbox_min_lat
            && p.lat <= bbox_max_lat
            && p.lon >= bbox_min_lon
            && p.lon <= bbox_max_lon
    };

    let (synonym_cats, stem_keywords) = corridor_category_synonyms(&cat);
    let mut candidates: Vec<OsmPoi> = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut push_unique = |list: Vec<OsmPoi>, out: &mut Vec<OsmPoi>| {
        for p in list {
            if seen_ids.insert(p.osm_id.clone()) {
                out.push(p);
            }
        }
    };

    if let Some(q) = query_clean {
        let ql = q.to_lowercase();
        let mut q_tokens = extract_search_tokens(q);
        let (_, q_syn_stems) = corridor_category_synonyms(&ql);
        for st in q_syn_stems {
            if !q_tokens.contains(&st) {
                q_tokens.push(st);
            }
        }

        let (fts_hits_res, bbox_all_res) = tokio::join!(
            memory.search_pois_fts(q, None, Some(near_anchor.unwrap_or((mid_lat, mid_lon))), 40),
            memory.query_pois_by_bbox(
                bbox_min_lat,
                bbox_max_lat,
                bbox_min_lon,
                bbox_max_lon,
                Vec::new(),
                400,
            ),
        );
        push_unique(
            fts_hits_res?.into_iter().filter(&in_expanded_bbox).collect(),
            &mut candidates,
        );
        let matched_bbox: Vec<OsmPoi> = bbox_all_res?
            .into_iter()
            .filter(|p| {
                let name_l = p.name.to_lowercase();
                let tags_l = p.raw_tags_json.to_lowercase();
                let cat_l = p.category.to_lowercase();
                if name_l.contains(&ql) || tags_l.contains(&ql) {
                    return true;
                }
                !q_tokens.is_empty()
                    && q_tokens.iter().any(|tok| {
                        cat_l.contains(tok) || name_l.contains(tok) || tags_l.contains(tok)
                    })
            })
            .collect();
        push_unique(matched_bbox, &mut candidates);
    }

    if candidates.is_empty() && !cat.is_empty() {
        let corridor_cells = sample_polyline_h3_res9(route_points, None, 100.0, 1);
        let (h3_res, bbox_res) = tokio::join!(
            memory.query_pois_by_h3_res9(corridor_cells, vec![cat.clone()]),
            memory.query_pois_by_bbox(
                bbox_min_lat,
                bbox_max_lat,
                bbox_min_lon,
                bbox_max_lon,
                synonym_cats.clone(),
                250,
            ),
        );
        push_unique(h3_res?, &mut candidates);
        push_unique(bbox_res?, &mut candidates);

        if candidates.is_empty() {
            let search_terms: Vec<String> = if stem_keywords.is_empty() {
                vec![cat.clone()]
            } else {
                stem_keywords.clone()
            };
            for term in &search_terms {
                let fts_hits = memory
                    .search_pois_fts(term, None, Some((mid_lat, mid_lon)), 30)
                    .await?;
                push_unique(
                    fts_hits.into_iter().filter(&in_expanded_bbox).collect(),
                    &mut candidates,
                );
            }
            if candidates.is_empty() {
                let bbox_all = memory
                    .query_pois_by_bbox(
                        bbox_min_lat,
                        bbox_max_lat,
                        bbox_min_lon,
                        bbox_max_lon,
                        Vec::new(),
                        400,
                    )
                    .await?;
                let stem_hits: Vec<OsmPoi> = bbox_all
                    .into_iter()
                    .filter(|p| {
                        let name_l = p.name.to_lowercase();
                        let tags_l = p.raw_tags_json.to_lowercase();
                        let cat_l = p.category.to_lowercase();
                        search_terms.iter().any(|kw| {
                            cat_l.contains(kw) || name_l.contains(kw) || tags_l.contains(kw)
                        })
                    })
                    .collect();
                push_unique(stem_hits, &mut candidates);
            }
        }
    }

    candidates.sort_by(|a, b| {
        if let Some(q) = query_clean {
            let ql = q.to_lowercase();
            let q_tokens = extract_search_tokens(q);
            let rank_poi = |p: &OsmPoi| -> (u8, usize) {
                let name_l = p.name.to_lowercase();
                let tags_l = p.raw_tags_json.to_lowercase();
                let exact = if name_l.contains(&ql) {
                    2
                } else if tags_l.contains(&ql) {
                    1
                } else {
                    0
                };
                let hits = q_tokens
                    .iter()
                    .filter(|t| name_l.contains(t.as_str()) || tags_l.contains(t.as_str()))
                    .count();
                (exact, hits)
            };
            let ra = rank_poi(a);
            let rb = rank_poi(b);
            if ra != rb {
                return rb.cmp(&ra);
            }
        }
        if let Some((nlat, nlon)) = near_anchor {
            let da = haversine_m(nlat, nlon, a.lat, a.lon);
            let db = haversine_m(nlat, nlon, b.lat, b.lon);
            return da.total_cmp(&db);
        }
        let da = point_to_polyline_distance_m(a.lat, a.lon, route_points);
        let db = point_to_polyline_distance_m(b.lat, b.lon, route_points);
        da.total_cmp(&db)
    });

    if let Some(q) = query_clean {
        let ql = q.to_lowercase();
        let dest_l = dest.label.to_lowercase();
        if !dest_l.contains(&ql) {
            candidates.retain(|p| haversine_m(p.lat, p.lon, dest.lat, dest.lon) > 80.0);
        }
        let q_tokens = extract_search_tokens(q);
        if let Some(best_hits) = candidates
            .iter()
            .map(|p| {
                let name_l = p.name.to_lowercase();
                let tags_l = p.raw_tags_json.to_lowercase();
                let exact_bonus = if name_l.contains(&ql) { 10 } else { 0 };
                exact_bonus
                    + q_tokens
                        .iter()
                        .filter(|t| name_l.contains(t.as_str()) || tags_l.contains(t.as_str()))
                        .count()
            })
            .max()
            && best_hits >= 2
        {
            candidates.retain(|p| {
                let name_l = p.name.to_lowercase();
                let tags_l = p.raw_tags_json.to_lowercase();
                let exact_bonus = if name_l.contains(&ql) { 10 } else { 0 };
                let score = exact_bonus
                    + q_tokens
                        .iter()
                        .filter(|t| name_l.contains(t.as_str()) || tags_l.contains(t.as_str()))
                        .count();
                score >= best_hits
            });
        }
    }

    // Enforce strict polyline projection bounds for `before_via` / `after_via` slices
    // so stops located PAST a `before_via` anchor (or BEFORE an `after_via` anchor) are rejected.
    if let Some((s_start, s_end)) = slice_bounds
        && !base_route.points.is_empty()
    {
        candidates.retain(|p| {
            nearest_point_index(&base_route.points, (p.lat, p.lon))
                .is_some_and(|proj| proj >= s_start && proj <= s_end)
        });
    }

    candidates.truncate(20);
    if candidates.is_empty() {
        return Ok(Vec::new());
    }

    let ids: Vec<String> = candidates.iter().map(|p| p.osm_id.clone()).collect();
    let pts: Vec<(f64, f64)> = candidates.iter().map(|p| (p.lat, p.lon)).collect();

    let origin_slice = [(origin.lat, origin.lon)];
    let dest_slice = [(dest.lat, dest.lon)];
    let (overlay_entries_res, from_origin_res, to_dest_res, open_statuses) = tokio::join!(
        memory.find_overlay_by_osm_ids(ids),
        valhalla.sources_to_targets(&origin_slice, &pts, vehicle),
        valhalla.sources_to_targets(&pts, &dest_slice, vehicle),
        resolve_open_statuses_batch(memory, enrichment, &candidates, allow_web_lookup),
    );
    let mut overlay_map = HashMap::new();
    for e in overlay_entries_res? {
        if let Some(ref oid) = e.osm_id {
            overlay_map.insert(oid.clone(), e);
        }
    }
    let from_origin = from_origin_res.ok();
    let to_dest = to_dest_res.ok();

    let mut ranked: Vec<(f64, SelectedStop)> = Vec::new();
    for (idx, poi) in candidates.into_iter().enumerate() {
        let t1 = from_origin
            .as_ref()
            .and_then(|m| m.first())
            .and_then(|r| r.get(idx))
            .and_then(|c| c.duration_s);
        let t2 = to_dest
            .as_ref()
            .and_then(|m| m.get(idx))
            .and_then(|r| r.first())
            .and_then(|c| c.duration_s);

        let detour_min = match (t1, t2) {
            (Some(a), Some(b)) => ((a + b - base_duration_s).max(0.0)) / 60.0,
            _ => point_to_polyline_distance_m(poi.lat, poi.lon, route_points) * 2.0 / 500.0,
        };

        if detour_min > max_detour_min {
            continue;
        }

        let open_now = open_statuses.get(idx).copied().flatten();
        if open_now == Some(false) {
            continue;
        }

        let overlay = overlay_map.get(&poi.osm_id);
        let weight_delta = overlay.map(|o| o.weight_delta).unwrap_or(0.0);
        let personal_note = overlay.map(|o| o.note.clone()).unwrap_or_default();
        let near_penalty = near_anchor
            .map(|(nlat, nlon)| haversine_m(nlat, nlon, poi.lat, poi.lon) / 300.0)
            .unwrap_or(0.0);
        let slice_penalty = if slice_bounds.is_some() {
            point_to_polyline_distance_m(poi.lat, poi.lon, route_points) / 400.0
        } else {
            0.0
        };
        let score = detour_min - (weight_delta * 0.05) + near_penalty + slice_penalty;

        ranked.push((
            score,
            SelectedStop {
                order: 0,
                osm_id: poi.osm_id,
                name: poi.name,
                category: poi.category,
                lat: poi.lat,
                lon: poi.lon,
                detour_min: (detour_min * 10.0).round() / 10.0,
                open_now,
                personal_note,
            },
        ));
    }

    ranked.sort_by(|a, b| a.0.total_cmp(&b.0));
    Ok(ranked
        .into_iter()
        .take(limit)
        .enumerate()
        .map(|(i, (_, mut stop))| {
            stop.order = i + 1;
            stop
        })
        .collect())
}

/// Match a `before_via` / `after_via` string against the list of resolved vias.
pub(super) fn find_matching_via_index(phrase: &str, vias: &[ResolvedVia]) -> Option<usize> {
    let norm = normalize_road_name(phrase);
    if norm.is_empty() {
        return None;
    }
    let q_toks: Vec<String> = norm.split_whitespace().map(ToString::to_string).collect();
    for (idx, via) in vias.iter().enumerate() {
        let vq = normalize_road_name(&via.query);
        let vl = normalize_road_name(&via.label);
        if vq == norm || vl == norm || vl.contains(&norm) || norm.contains(&vq) {
            return Some(idx);
        }
        let target_toks: Vec<String> = vq
            .split_whitespace()
            .chain(vl.split_whitespace())
            .map(ToString::to_string)
            .collect();
        if !q_toks.is_empty()
            && q_toks
                .iter()
                .all(|qt| fuzzy_token_matches(qt, &target_toks))
        {
            return Some(idx);
        }
    }
    None
}

pub(super) fn nearest_point_index(poly: &[(f64, f64)], target: (f64, f64)) -> Option<usize> {
    poly.iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| {
            let da = haversine_m(a.0, a.1, target.0, target.1);
            let db = haversine_m(b.0, b.1, target.0, target.1);
            da.total_cmp(&db)
        })
        .map(|(idx, _)| idx)
}

/// Every word of `query` is in `name`, allowing two typos in words of six letters or more.
pub(super) fn misspelt_name(query: &str, name: &str) -> bool {
    let have: Vec<&str> = name.split_whitespace().collect();
    let mut words = query.split_whitespace().peekable();
    words.peek().is_some()
        && words.all(|w| {
            let typos = if w.len() >= 6 { 2 } else { 0 };
            have.iter().any(|h| levenshtein_bounded(w, h, typos).is_some())
        })
}

#[cfg(test)]
mod tests {
    use super::misspelt_name;

    #[test]
    fn long_words_may_be_misspelt_short_ones_may_not() {
        assert!(misspelt_name("apollo pharmacy", "appolo pharmcy"));
        assert!(!misspelt_name("apollo pharmacy", "apollo tyres"));
        assert!(!misspelt_name("sbi atm", "sbm atm"));
    }
}
