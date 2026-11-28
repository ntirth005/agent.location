use chrono::{Duration as ChronoDuration, Local, NaiveDateTime, NaiveTime, Timelike};

use crate::memory::corridor_hash;
use crate::ports::{EngineError, EventSink};
use crate::types::{
    BoundingBox, IntentAction, MotionState, RoutePreference, RouteWaypoint, SelectedStop,
    SpatialIntent, SpatialResult, StopOrder, VehicleProfile, haversine_m,
};
use crate::valhalla::{RouteRequest, ValhallaRouteOption};
use crate::vrp::{DEFAULT_STOP_SERVICE_MIN, VrpStop, solve_vrp_with_prereqs};

use super::avoid::find_avoid_violations;
use super::loops::{is_round_trip_dest_sentinel, is_round_trip_request, target_loop_distance_km};
use super::search::{find_matching_via_index, nearest_point_index};
use super::via::{ResolvedVia, verify_via_compliance};
use super::{
    ActiveGuidedRoute, EXCLUSION_BBOX_MARGIN_DEG, LocationEngine, MAX_VALHALLA_EXCLUDE_LOCATIONS,
    filter_and_cap_exclusions, parse_local_time_or_datetime, sample_route_points,
};

impl<S: EventSink> LocationEngine<S> {
    pub(super) async fn execute_routing_intent(
        &self,
        intent: &SpatialIntent,
        vehicle: VehicleProfile,
    ) -> Result<SpatialResult, EngineError> {
        let route_prefs = RoutePreference::parse_list(&intent.route_prefs);
        let round_trip = is_round_trip_request(intent, &route_prefs);

        let origin = self
            .resolve_origin(intent.origin.as_deref(), intent.allow_web_lookup)
            .await?;

        let dest = if round_trip && is_round_trip_dest_sentinel(intent.destination.as_deref()) {
            let mut d = origin.clone();
            d.label = format!("{} (round trip)", origin.label);
            d
        } else {
            self.resolve_destination(
                intent.destination.as_deref(),
                (origin.lat, origin.lon),
                intent.allow_web_lookup,
            )
            .await?
        };

        // Check manual rain override first, otherwise poll cached Open-Meteo weather.
        let manual_rain = self
            .runtime
            .read()
            .ok()
            .and_then(|rt| rt.rain_hazard_manual_override);
        let rain_active = if let Some(forced) = manual_rain {
            forced
        } else if let Some(live_rain) = self.weather_aqi.is_rain_hazard(origin.lat, origin.lon).await
        {
            if let Ok(mut rt) = self.runtime.write() {
                rt.rain_hazard_active = live_rain;
                rt.ambient.rain_hazard_active = live_rain;
            }
            live_rain
        } else {
            self.runtime
                .read()
                .map(|rt| rt.rain_hazard_active)
                .unwrap_or(false)
        };

        let local_now = Local::now();
        let after_sunset = local_now.hour() >= 18
            || local_now.hour() < 6
            || route_prefs.contains(&RoutePreference::WellLit);

        // 1. Gather persistent Private Overlay exclusions + spatial bbox pre-filtering + 50-pt cap.
        let active_exclusions = self
            .memory
            .query_active_exclusions(intent.avoid_tags.clone(), rain_active, local_now.time())
            .await?;
        let mut filtered = filter_and_cap_exclusions(
            &active_exclusions,
            (origin.lat, origin.lon),
            (dest.lat, dest.lon),
        );

        // 2. Merge Tier 1 live traffic closures / standstill jams.
        if self.traffic.is_enabled()
            && let Some(bbox) = BoundingBox::from_points(
                &[(origin.lat, origin.lon), (dest.lat, dest.lon)],
                EXCLUSION_BBOX_MARGIN_DEG,
            )
        {
            let mid = ((origin.lat + dest.lat) * 0.5, (origin.lon + dest.lon) * 0.5);
            let report = self
                .traffic
                .get_corridor_status(bbox, &[(origin.lat, origin.lon), mid, (dest.lat, dest.lon)])
                .await;
            for c in report.closures {
                if filtered.locations.len() < MAX_VALHALLA_EXCLUDE_LOCATIONS {
                    filtered.locations.push((c.lat, c.lon));
                    filtered
                        .hazards
                        .push(format!("Traffic closure ({})", c.description));
                }
            }
            for j in report.severe_jams {
                if filtered.locations.len() < MAX_VALHALLA_EXCLUDE_LOCATIONS {
                    filtered.locations.push((j.lat, j.lon));
                    filtered
                        .hazards
                        .push(format!("Standstill jam ({})", j.description));
                }
            }
        }
        let runtime_closures = self
            .runtime
            .read()
            .map(|rt| rt.live_traffic_closures.clone())
            .unwrap_or_default();
        for (clat, clon, cdesc) in runtime_closures {
            if filtered.locations.len() < MAX_VALHALLA_EXCLUDE_LOCATIONS
                && !filtered
                    .locations
                    .iter()
                    .any(|&(la, lo)| haversine_m(la, lo, clat, clon) < 25.0)
            {
                filtered.locations.push((clat, clon));
                filtered.hazards.push(format!("Live closure ({cdesc})"));
            }
        }

        // 3. Resolve EPHEMERAL one-trip `avoid_places` + `no_flyovers` (never touches `private_overlay`!).
        let ephemeral_avoid = self
            .resolve_ephemeral_avoids(
                &intent.avoid_places,
                &route_prefs,
                (origin.lat, origin.lon),
                (dest.lat, dest.lon),
                intent.allow_web_lookup,
            )
            .await?;
        for pt in &ephemeral_avoid.exclude_locations {
            if filtered.locations.len() < MAX_VALHALLA_EXCLUDE_LOCATIONS
                && !filtered
                    .locations
                    .iter()
                    .any(|&(la, lo)| haversine_m(la, lo, pt.0, pt.1) < 20.0)
            {
                filtered.locations.push(*pt);
            }
        }
        filtered
            .polygons
            .extend(ephemeral_avoid.exclude_polygons.iter().cloned());
        filtered
            .hazards
            .extend(ephemeral_avoid.avoided_labels.iter().cloned());

        // 4. Resolve typed `via_roads` (roads, chains, chowks, landmark-roads) & `via_areas` (wide areas).
        let (mut resolved_vias, mut missing_vias) = self
            .resolve_via_roads(
                &intent.via_roads,
                (origin.lat, origin.lon),
                (dest.lat, dest.lon),
                intent.allow_web_lookup,
            )
            .await?;
        let (area_vias, missing_areas) = self
            .resolve_via_areas(
                &intent.via_areas,
                (origin.lat, origin.lon),
                (dest.lat, dest.lon),
                intent.allow_web_lookup,
            )
            .await?;
        resolved_vias.extend(area_vias);
        missing_vias.extend(missing_areas);

        // 5. Base route — handle calibrated distance/time loop if round-trip has no explicit stops/vias.
        let mut loop_note: Option<String> = None;
        let mut alt_note: Option<String> = None;
        let (mut chosen_route, mut active_waypoints) = if round_trip
            && intent.stops.is_empty()
            && resolved_vias.is_empty()
            && let Some(target_km) = target_loop_distance_km(intent, vehicle)
        {
            let (loop_route, note) = self
                .build_calibrated_loop_route(
                    (origin.lat, origin.lon),
                    target_km,
                    vehicle,
                    &route_prefs,
                    &filtered.locations,
                    &filtered.polygons,
                    after_sunset,
                )
                .await?;
            loop_note = note;
            let loop_wps = vec![
                RouteWaypoint::break_pt(origin.lat, origin.lon),
                RouteWaypoint::break_pt(dest.lat, dest.lon),
            ];
            (loop_route, loop_wps)
        } else {
            let mut base_waypoints = Vec::with_capacity(resolved_vias.len() * 3 + 2);
            base_waypoints.push(RouteWaypoint::break_pt(origin.lat, origin.lon));
            for via in &resolved_vias {
                base_waypoints.extend(via.waypoints.iter().copied());
            }
            base_waypoints.push(RouteWaypoint::break_pt(dest.lat, dest.lon));
            let active_wps = base_waypoints.clone();

            let want_alternates = resolved_vias.is_empty();
            let base_req = RouteRequest {
                waypoints: base_waypoints,
                vehicle,
                alternates: if want_alternates { 2 } else { 0 },
                exclude_locations: filtered.locations.clone(),
                exclude_polygons: filtered.polygons.clone(),
                after_sunset,
                route_prefs: route_prefs.clone(),
            };
            let base_options = self.valhalla.route(&base_req).await?;
            let (selected, note) = self
                .select_preferred_alternate(&base_options, intent.aqi_aware, &route_prefs)
                .await;
            alt_note = note;
            (selected, active_wps)
        };

        // 6. Corridor stops & joint partial-order VRP sequencing (`before_via`, `after_via`, `First`/`Last`, `before_hhmm`, via chains).
        let mut selected_stops: Vec<SelectedStop> = Vec::new();
        let mut feasible = missing_vias.is_empty();
        let mut missing_stops: Vec<String> = Vec::new();
        let mut positional_notes: Vec<String> = Vec::new();
        let mut vrp_conflict: Option<String> = None;
        let max_detour_min = intent.max_detour_min.unwrap_or(10.0).max(0.5);

        let trip_start_dt = if let Some(ref da) = intent.depart_at {
            parse_local_time_or_datetime(da).unwrap_or_else(|| local_now.naive_local())
        } else {
            local_now.naive_local()
        };

        if !intent.stops.is_empty() {
            let (matched_stops, unfulfilled, pos_notes) = self
                .match_corridor_stop_specs(
                    &origin,
                    &dest,
                    &chosen_route,
                    &intent.stops,
                    &resolved_vias,
                    max_detour_min,
                    vehicle,
                    intent.allow_web_lookup,
                )
                .await?;
            positional_notes = pos_notes;
            if !unfulfilled.is_empty() {
                feasible = false;
                missing_stops = unfulfilled;
            }

            if !matched_stops.is_empty() {
                let (ordered_stops, final_waypoints, conflict) = self
                    .sequence_stops_and_vias(
                        (origin.lat, origin.lon),
                        (dest.lat, dest.lon),
                        &chosen_route.points,
                        &matched_stops,
                        &intent.stops,
                        &resolved_vias,
                        vehicle,
                        trip_start_dt,
                        intent.allow_web_lookup,
                    )
                    .await?;
                selected_stops = ordered_stops;
                if let Some(reason) = conflict {
                    feasible = false;
                    vrp_conflict = Some(reason);
                }

                if intent.action != IntentAction::SearchCorridor {
                    active_waypoints = final_waypoints.clone();
                    let final_req = RouteRequest {
                        waypoints: final_waypoints,
                        vehicle,
                        alternates: 0,
                        exclude_locations: filtered.locations.clone(),
                        exclude_polygons: filtered.polygons.clone(),
                        after_sunset,
                        route_prefs: route_prefs.clone(),
                    };
                    if let Ok(mut rerouted) = self.valhalla.route(&final_req).await
                        && !rerouted.is_empty()
                    {
                        chosen_route = rerouted.remove(0);
                    }
                }
            }
        } else if intent.action == IntentAction::SearchCorridor
            && let Some(ref cat) = intent.category
        {
            let limit = intent.limit.unwrap_or(5).clamp(1, 15);
            selected_stops = self
                .search_corridor_candidates(
                    &origin,
                    &dest,
                    &chosen_route,
                    cat,
                    intent.query.as_deref(),
                    max_detour_min,
                    limit,
                    vehicle,
                    intent.allow_web_lookup,
                    None,
                    None,
                )
                .await?;
            if selected_stops.is_empty() {
                feasible = false;
            }
        }

        // 7. Post-Route Compliance Verifier:
        //    (a) Verify ephemeral `avoid_places` were not traversed; retry once with offending points injected.
        let mut compliance_warnings: Vec<String> = Vec::new();
        if !ephemeral_avoid.targets.is_empty() && intent.action != IntentAction::SearchCorridor {
            let mut violations = find_avoid_violations(
                &chosen_route,
                &ephemeral_avoid.targets,
                (origin.lat, origin.lon),
                (dest.lat, dest.lon),
            );
            if !violations.is_empty() && active_waypoints.len() >= 2 {
                let mut retry_excludes = filtered.locations.clone();
                for (_, coord) in &violations {
                    if retry_excludes.len() < MAX_VALHALLA_EXCLUDE_LOCATIONS
                        && !retry_excludes
                            .iter()
                            .any(|&(la, lo)| haversine_m(la, lo, coord.0, coord.1) < 15.0)
                    {
                        retry_excludes.push(*coord);
                    }
                }
                let retry_req = RouteRequest {
                    waypoints: active_waypoints.clone(),
                    vehicle,
                    alternates: 0,
                    exclude_locations: retry_excludes,
                    exclude_polygons: filtered.polygons.clone(),
                    after_sunset,
                    route_prefs: route_prefs.clone(),
                };
                if let Ok(mut retried) = self.valhalla.route(&retry_req).await
                    && !retried.is_empty()
                {
                    let candidate = retried.remove(0);
                    let remaining = find_avoid_violations(
                        &candidate,
                        &ephemeral_avoid.targets,
                        (origin.lat, origin.lon),
                        (dest.lat, dest.lon),
                    );
                    if remaining.len() < violations.len() {
                        chosen_route = candidate;
                        violations = remaining;
                    }
                }
            }
            if !violations.is_empty() {
                feasible = false;
                let names: Vec<String> = violations.into_iter().map(|(n, _)| n).collect();
                compliance_warnings.push(format!(
                    "could not fully avoid {} (no bypass available)",
                    names.join(", ")
                ));
            }
        }

        if !ephemeral_avoid.unresolved.is_empty() {
            compliance_warnings.push(format!(
                "could not locate place/road to avoid: {}",
                ephemeral_avoid.unresolved.join(", ")
            ));
        }

        //    (b) Verify all resolved `via_roads` / `via_areas` were actually traversed within tolerance.
        if !resolved_vias.is_empty() && intent.action != IntentAction::SearchCorridor {
            let missed = verify_via_compliance(&chosen_route.points, &resolved_vias);
            if !missed.is_empty() {
                feasible = false;
                compliance_warnings.push(format!(
                    "route could not stay on requested path(s): {}",
                    missed.join(", ")
                ));
            }
        }

        let hazards_avoided = filtered.hazards;

        // 8. Apply Tier 2 edge_speed_history congestion multiplier & regret_log ETA calibration.
        let (time_multiplier, target_time_opt, is_arrive_by) =
            self.compute_time_slot_adjustment(intent).await?;
        let chash = corridor_hash(origin.lat, origin.lon, dest.lat, dest.lon);
        let regret_multiplier = self
            .memory
            .average_regret_ratio(vehicle.as_str(), &chash)
            .await
            .unwrap_or(1.0);
        let adjusted_duration_min =
            (chosen_route.duration_s / 60.0) * time_multiplier * regret_multiplier;
        let distance_km = (chosen_route.distance_km * 10.0).round() / 10.0;

        // Fuel / EV range guard for motorized vehicles.
        let range_warning = if matches!(vehicle, VehicleProfile::TwoWheeler | VehicleProfile::Car) {
            let driven_km = self.distance_since_refuel_km();
            let remaining_km = (self.config.radar.fuel_range_km - driven_km).max(0.0);
            if remaining_km - distance_km < self.config.radar.fuel_reserve_km {
                Some(format!(
                    "Low fuel/EV range: ~{remaining_km:.0} km remaining for {distance_km:.1} km route (reserve {:.0} km).",
                    self.config.radar.fuel_reserve_km
                ))
            } else {
                None
            }
        } else {
            None
        };

        let (eta_local, recommended_depart_local) = match (target_time_opt, is_arrive_by) {
            (Some(arrive_dt), true) => {
                let depart_dt = arrive_dt
                    - ChronoDuration::seconds((adjusted_duration_min * 60.0).round() as i64);
                (
                    Some(arrive_dt.format("%H:%M").to_string()),
                    Some(depart_dt.format("%H:%M").to_string()),
                )
            }
            (Some(depart_dt), false) => {
                let eta_dt = depart_dt
                    + ChronoDuration::seconds((adjusted_duration_min * 60.0).round() as i64);
                (Some(eta_dt.format("%H:%M").to_string()), None)
            }
            (None, _) => {
                let eta_dt = local_now
                    + ChronoDuration::seconds((adjusted_duration_min * 60.0).round() as i64);
                (Some(eta_dt.format("%H:%M").to_string()), None)
            }
        };

        // Annotate intermediate Arrive maneuvers with scheduled stop names (e.g. "Arrive at Stop 1: Pharmacy")
        // and final Arrive maneuver with the resolved destination label.
        annotate_stop_arrival_maneuvers(
            &mut chosen_route.rich_maneuvers,
            &mut chosen_route.maneuvers,
            &selected_stops,
            &dest.label,
        );

        // Non-hijacking rule: update active guided route ONLY when action == Route AND start_guidance == true.
        if intent.action == IntentAction::Route && intent.start_guidance {
            let mut waypoints = vec![(origin.lat, origin.lon)];
            for s in &selected_stops {
                waypoints.push((s.lat, s.lon));
            }
            waypoints.push((dest.lat, dest.lon));

            if let Ok(mut rt) = self.runtime.write() {
                rt.active_guided_route = Some(ActiveGuidedRoute {
                    destination_label: dest.label.clone(),
                    destination: (dest.lat, dest.lon),
                    waypoints,
                    polyline: chosen_route.points.clone(),
                    encoded_polyline6: chosen_route.encoded_polyline6.clone(),
                    maneuvers: chosen_route.rich_maneuvers.clone(),
                    stops: selected_stops.clone(),
                    vehicle,
                    duration_min: adjusted_duration_min,
                    distance_km,
                });
                rt.ambient.motion_state = MotionState::MovingGuided;
                rt.ambient.destination_label = Some(dest.label.clone());
                rt.ambient.inferred_destination = false;
                rt.ambient.eta_min = Some(adjusted_duration_min);
                rt.ambient.vehicle = vehicle;
                rt.ambient.next_turn = None;
                rt.ambient.next_stop = None;
            }
        }

        let mut summary_parts = vec![format!(
            "{:.0} min ({:.1} km) to {}",
            adjusted_duration_min, distance_km, dest.label
        )];
        if !resolved_vias.is_empty() {
            let via_labels: Vec<&str> = resolved_vias.iter().map(|v| v.label.as_str()).collect();
            summary_parts.push(format!("via {}", via_labels.join(" -> ")));
        }
        if !missing_vias.is_empty() {
            summary_parts.push(format!(
                "could not locate road/area: {}",
                missing_vias.join(", ")
            ));
        }
        if !selected_stops.is_empty() {
            let stop_names: Vec<&str> = selected_stops.iter().map(|s| s.name.as_str()).collect();
            summary_parts.push(format!(
                "with {} stop(s) ({})",
                selected_stops.len(),
                stop_names.join(", ")
            ));
        }
        if !missing_stops.is_empty() {
            summary_parts.push(format!(
                "no corridor match within {:.1} min detour for: {}",
                max_detour_min,
                missing_stops.join(", ")
            ));
        }
        for pnote in &positional_notes {
            summary_parts.push(pnote.clone());
        }
        if let Some(ref conflict) = vrp_conflict {
            summary_parts.push(conflict.clone());
        }
        if let Some(ref note) = loop_note {
            summary_parts.push(note.clone());
        }
        if let Some(ref note) = alt_note {
            summary_parts.push(note.clone());
        }
        for warn in compliance_warnings {
            summary_parts.push(warn);
        }
        if !hazards_avoided.is_empty() {
            summary_parts.push(format!("avoided {} hazard(s)", hazards_avoided.len()));
        }
        if let Some(ref dep) = recommended_depart_local {
            summary_parts.push(format!("leave by {dep}"));
        }
        if !dest.personal_note.is_empty() {
            summary_parts.push(format!("note: {}", dest.personal_note));
        }

        Ok(SpatialResult {
            ok: true,
            action: intent.action,
            vehicle,
            feasible,
            summary: format!("{}.", summary_parts.join("; ")),
            total_duration_min: (adjusted_duration_min * 10.0).round() / 10.0,
            total_distance_km: distance_km,
            eta_local,
            recommended_depart_local,
            hazards_avoided,
            selected_stops,
            next_maneuvers: chosen_route.maneuvers.into_iter().take(5).collect(),
            maneuvers: chosen_route.rich_maneuvers,
            encoded_polyline6: chosen_route.encoded_polyline6,
            trips: Vec::new(),
            range_warning,
            ambient: None,
        })
    }

    /// Jointly order corridor stops AND resolved `via_roads` / `via_areas` in a single
    /// partial-order VRP (`solve_vrp_with_prereqs`), enforcing `before_via`, `after_via`,
    /// `StopOrder::First`/`Last`, `before_hhmm`, and ordered via chains simultaneously.
    #[allow(clippy::too_many_arguments)]
    async fn sequence_stops_and_vias(
        &self,
        origin: (f64, f64),
        dest: (f64, f64),
        base_route_points: &[(f64, f64)],
        matched_stops: &[(SelectedStop, usize)],
        all_specs: &[crate::types::StopConstraint],
        resolved_vias: &[ResolvedVia],
        vehicle: VehicleProfile,
        trip_start_dt: NaiveDateTime,
        allow_web_lookup: bool,
    ) -> Result<(Vec<SelectedStop>, Vec<RouteWaypoint>, Option<String>), EngineError> {
        let s_count = matched_stops.len();
        let v_count = resolved_vias.len();
        let total_nodes = s_count + v_count;

        let mut all_pts: Vec<(f64, f64)> = Vec::with_capacity(total_nodes + 2);
        all_pts.push(origin);
        for (stop, _) in matched_stops {
            all_pts.push((stop.lat, stop.lon));
        }
        for via in resolved_vias {
            all_pts.push(via.anchor);
        }
        all_pts.push(dest);

        let raw_matrix = self
            .valhalla
            .sources_to_targets(&all_pts, &all_pts, vehicle)
            .await
            .ok();

        let dim = total_nodes + 2;
        let mut travel_min = vec![vec![0.0; dim]; dim];
        for i in 0..dim {
            for j in 0..dim {
                if i == j {
                    continue;
                }
                let valhalla_min = raw_matrix
                    .as_ref()
                    .and_then(|m| m.get(i))
                    .and_then(|row| row.get(j))
                    .and_then(|cell| cell.duration_s)
                    .map(|s| s / 60.0);
                travel_min[i][j] = valhalla_min.unwrap_or_else(|| {
                    haversine_m(all_pts[i].0, all_pts[i].1, all_pts[j].0, all_pts[j].1) / 500.0
                });
            }
        }

        let mut vrp_nodes: Vec<VrpStop> = Vec::with_capacity(total_nodes);
        let mut prereq_masks: Vec<usize> = vec![0usize; total_nodes];

        for (stop, spec_idx) in matched_stops {
            let spec = &all_specs[*spec_idx];
            let (deadline_rel_min, deadline_display) = if let Some(ref hhmm) = spec.before_hhmm {
                let parsed_time = NaiveTime::parse_from_str(hhmm.trim(), "%H:%M")
                    .or_else(|_| NaiveTime::parse_from_str(hhmm.trim(), "%H:%M:%S"))
                    .map_err(|_| {
                        EngineError::BadArgs(format!(
                            "invalid stop before_hhmm '{}'; expected HH:MM",
                            hhmm
                        ))
                    })?;
                let deadline_dt = trip_start_dt.date().and_time(parsed_time);
                let rel_min = (deadline_dt - trip_start_dt).num_seconds() as f64 / 60.0;
                (Some(rel_min), Some(hhmm.trim().to_string()))
            } else {
                (None, None)
            };

            vrp_nodes.push(VrpStop {
                label: stop.name.clone(),
                order: spec.order,
                deadline_rel_min,
                deadline_display,
                service_min: DEFAULT_STOP_SERVICE_MIN,
            });
        }

        for via in resolved_vias {
            vrp_nodes.push(VrpStop {
                label: via.label.clone(),
                order: StopOrder::Any,
                deadline_rel_min: None,
                deadline_display: None,
                service_min: 0.0,
            });
        }

        // Ordered via chain: via[k] must follow via[k - 1]
        for k in 1..v_count {
            let curr = s_count + k;
            let prev = s_count + k - 1;
            if prev < usize::BITS as usize {
                prereq_masks[curr] |= 1usize << prev;
            }
        }

        let mid = ((origin.0 + dest.0) * 0.5, (origin.1 + dest.1) * 0.5);
        let via_proj_indices: Vec<Option<usize>> = resolved_vias
            .iter()
            .map(|v| nearest_point_index(base_route_points, v.anchor))
            .collect();

        // Stop relative constraints: `before_via` / `after_via` (both direct matches in `resolved_vias`
        // AND transitive ordering against `resolved_vias` when the anchor is another landmark/chowk on the corridor).
        for (i, (_, spec_idx)) in matched_stops.iter().enumerate() {
            let spec = &all_specs[*spec_idx];
            if let Some(ref bv) = spec.before_via
                && i < usize::BITS as usize
            {
                if let Some(v_idx) = find_matching_via_index(bv, resolved_vias) {
                    prereq_masks[s_count + v_idx] |= 1usize << i;
                } else if let Some(anchor) = self
                    .resolve_positional_anchor(bv, resolved_vias, mid, allow_web_lookup)
                    .await
                    && let Some(anchor_idx) = nearest_point_index(base_route_points, anchor)
                {
                    for (v_idx, via_idx_opt) in via_proj_indices.iter().enumerate() {
                        if via_idx_opt.is_some_and(|vi| anchor_idx <= vi) {
                            prereq_masks[s_count + v_idx] |= 1usize << i;
                        }
                    }
                }
            }
            if let Some(ref av) = spec.after_via {
                if let Some(v_idx) = find_matching_via_index(av, resolved_vias)
                    && (s_count + v_idx) < usize::BITS as usize
                {
                    prereq_masks[i] |= 1usize << (s_count + v_idx);
                } else if let Some(anchor) = self
                    .resolve_positional_anchor(av, resolved_vias, mid, allow_web_lookup)
                    .await
                    && let Some(anchor_idx) = nearest_point_index(base_route_points, anchor)
                {
                    for (v_idx, via_idx_opt) in via_proj_indices.iter().enumerate() {
                        if (s_count + v_idx) < usize::BITS as usize
                            && via_idx_opt.is_some_and(|vi| anchor_idx >= vi)
                        {
                            prereq_masks[i] |= 1usize << (s_count + v_idx);
                        }
                    }
                }
            }
        }

        let solution = solve_vrp_with_prereqs(&vrp_nodes, &travel_min, &prereq_masks);

        let mut ordered_stops = Vec::with_capacity(s_count);
        let mut waypoints = Vec::with_capacity(total_nodes * 2 + 2);
        waypoints.push(RouteWaypoint::break_pt(origin.0, origin.1));

        for &node_idx in &solution.ordered_indices {
            if node_idx < s_count {
                let mut stop = matched_stops[node_idx].0.clone();
                stop.order = ordered_stops.len() + 1;
                waypoints.push(RouteWaypoint::break_pt(stop.lat, stop.lon));
                ordered_stops.push(stop);
            } else {
                let via = &resolved_vias[node_idx - s_count];
                waypoints.extend(via.waypoints.iter().copied());
            }
        }
        waypoints.push(RouteWaypoint::break_pt(dest.0, dest.1));

        let conflict = if solution.feasible {
            None
        } else {
            solution.conflict_reason
        };

        Ok((ordered_stops, waypoints, conflict))
    }

    async fn select_preferred_alternate(
        &self,
        options: &[ValhallaRouteOption],
        aqi_aware: bool,
        prefs: &[RoutePreference],
    ) -> (ValhallaRouteOption, Option<String>) {
        if options.len() <= 1 {
            return (options[0].clone(), None);
        }

        if aqi_aware && self.weather_aqi.is_enabled() {
            return self.select_breath_budget_route(options).await;
        }

        if prefs.contains(&RoutePreference::FewerTurns) {
            let (best_idx, best_turns) = options
                .iter()
                .enumerate()
                .map(|(i, o)| (i, o.rich_maneuvers.len().max(o.maneuvers.len())))
                .min_by(|a, b| {
                    a.1.cmp(&b.1)
                        .then_with(|| options[a.0].duration_s.total_cmp(&options[b.0].duration_s))
                })
                .unwrap_or((0, 0));
            let note = if best_idx > 0 {
                Some(format!(
                    "selected simpler alternate ({best_turns} maneuvers)"
                ))
            } else {
                None
            };
            return (options[best_idx].clone(), note);
        }

        if prefs.contains(&RoutePreference::Shortest) {
            let best_idx = options
                .iter()
                .enumerate()
                .min_by(|(_, a), (_, b)| a.distance_km.total_cmp(&b.distance_km))
                .map(|(i, _)| i)
                .unwrap_or(0);
            let note = if best_idx > 0 {
                Some(format!(
                    "selected shortest alternate ({:.1} km)",
                    options[best_idx].distance_km
                ))
            } else {
                None
            };
            return (options[best_idx].clone(), note);
        }

        (options[0].clone(), None)
    }

    /// Score route alternates with the BreathBudget AQI objective:
    /// `J(r) = T(r) + lambda * sum(PM2.5(k) * dt_k)` where `T(r)` is travel time in minutes.
    async fn select_breath_budget_route(
        &self,
        options: &[ValhallaRouteOption],
    ) -> (ValhallaRouteOption, Option<String>) {
        let lambda = self.config.feeds.aqi_exposure_lambda.max(0.0);
        let mut best_idx = 0usize;
        let mut best_score = f64::INFINITY;
        let mut best_avg_pm25 = 0.0;

        for (idx, opt) in options.iter().enumerate() {
            let t_min = opt.duration_s / 60.0;
            let sample_pts = sample_route_points(&opt.points, 5);
            let m = sample_pts.len().max(1) as f64;
            let dt_k = t_min / m;

            let mut exposure_sum = 0.0;
            let mut pm_sum = 0.0;
            let mut pm_cnt = 0usize;
            for (lat, lon) in sample_pts {
                if let Some(aqi) = self.weather_aqi.get_aqi(lat, lon).await {
                    exposure_sum += aqi.pm2_5 * dt_k;
                    pm_sum += aqi.pm2_5;
                    pm_cnt += 1;
                }
            }
            let score = t_min + lambda * exposure_sum;
            let avg_pm25 = if pm_cnt > 0 {
                pm_sum / pm_cnt as f64
            } else {
                0.0
            };
            if score < best_score {
                best_score = score;
                best_idx = idx;
                best_avg_pm25 = avg_pm25;
            }
        }

        let note = if best_idx > 0 {
            Some(format!(
                "selected cleaner-air alternate (avg PM2.5 {:.0} ug/m3)",
                best_avg_pm25
            ))
        } else {
            None
        };
        (options[best_idx].clone(), note)
    }
}

/// Rewrite generic multi-leg `"Arrive at destination"` instructions from Valhalla/OSRM so
/// intermediate stop legs clearly announce `"Arrive at Stop 1: Pharmacy (pharmacy)"` and the
/// final leg announces `"Arrive at <destination>"`.
fn annotate_stop_arrival_maneuvers(
    rich_maneuvers: &mut [crate::types::RouteManeuver],
    maneuver_texts: &mut Vec<String>,
    selected_stops: &[SelectedStop],
    dest_label: &str,
) {
    if rich_maneuvers.is_empty() {
        return;
    }

    let arrive_indices: Vec<usize> = rich_maneuvers
        .iter()
        .enumerate()
        .filter(|(_, m)| m.direction == crate::types::TurnDirection::Arrive)
        .map(|(i, _)| i)
        .collect();

    if arrive_indices.is_empty() {
        return;
    }

    let last_arrive_idx = *arrive_indices.last().unwrap();
    let mut used_stops = std::collections::HashSet::new();

    for &m_idx in &arrive_indices {
        let m = &mut rich_maneuvers[m_idx];
        if m_idx == last_arrive_idx {
            let lower = m.instruction.to_lowercase();
            if lower.contains("destination") || lower.trim() == "arrive" {
                m.instruction = format!("Arrive at {dest_label}");
            }
            continue;
        }

        // Match intermediate arrival maneuver to nearest unused selected stop within 300 m.
        let mut best_stop: Option<&SelectedStop> = None;
        let mut best_dist = 300.0_f64;
        for stop in selected_stops {
            if used_stops.contains(&stop.order) {
                continue;
            }
            let d = haversine_m(m.lat, m.lon, stop.lat, stop.lon);
            if d < best_dist {
                best_dist = d;
                best_stop = Some(stop);
            }
        }
        if let Some(stop) = best_stop {
            used_stops.insert(stop.order);
            m.instruction = format!(
                "Arrive at Stop {}: {} ({})",
                stop.order, stop.name, stop.category
            );
        }
    }

    // Keep string maneuvers in sync with rich_maneuvers.
    *maneuver_texts = rich_maneuvers
        .iter()
        .map(|m| m.instruction.clone())
        .collect();
}

