use std::collections::{HashMap, HashSet};

use chrono::{Duration as ChronoDuration, NaiveDateTime, NaiveTime, Timelike, Utc};
use h3o::{LatLng, Resolution};
use tokio::task::JoinSet;
use uuid::Uuid;

use crate::feeds::AqiSnapshot;
use crate::memory::{cell_to_i64, corridor_hash};
use crate::navigation::cumulative_polyline_distances;
use crate::ports::{EngineError, EventSink};
use crate::types::{
    BoundingBox, IntentAction, MotionState, RoutePreference, RouteWaypoint, SelectedStop,
    SpatialIntent, SpatialResult, StopOrder, VehicleProfile, haversine_m,
};
use crate::valhalla::{RouteRequest, ValhallaRouteOption};
use crate::vrp::{DEFAULT_STOP_SERVICE_MIN, VrpStop, solve_vrp_with_prereqs};

use super::avoid::find_avoid_violations;
use super::loops::{is_round_trip_dest_sentinel, is_round_trip_request, target_loop_distance_km};
use super::plan_cache::{
    CachedCandidate, CachedPlan, candidate_h3_res9_set, extract_road_names,
};
use super::search::{find_matching_via_index, nearest_point_index};
use super::via::{ResolvedVia, verify_via_compliance};
use super::{
    ActiveGuidedRoute, EXCLUSION_BBOX_MARGIN_DEG, LocationEngine, MAX_VALHALLA_EXCLUDE_LOCATIONS,
    ResolvedPlace, filter_and_cap_exclusions, parse_local_time_or_datetime, sample_route_points,
};

/// Weather and traffic may delay a route by this much at most.
const LIVE_FEED_WAIT: std::time::Duration = std::time::Duration::from_millis(1000);
/// Extra alternatives are skipped on long trips (memory) and when they take too long.
const ALTERNATIVES_MAX_KM: f64 = 60.0;
const ALTERNATIVES_WAIT: std::time::Duration = std::time::Duration::from_millis(900);
/// Smallest saving worth suggesting a different stop order for.
const FASTER_ORDER_MIN_SAVING: f64 = 2.0;
/// Start of that suggestion in a route summary; the workbench looks for it.
pub(crate) const FASTER_ORDER_NOTE: &str = "a different order is about";
impl<S: EventSink> LocationEngine<S> {
    pub(super) async fn execute_routing_intent(
        &self,
        intent: &SpatialIntent,
        vehicle: VehicleProfile,
    ) -> Result<SpatialResult, EngineError> {
        self.execute_routing_intent_with_overrides(intent, vehicle, None, None)
            .await
    }

    pub(super) async fn execute_routing_intent_with_overrides(
        &self,
        intent: &SpatialIntent,
        vehicle: VehicleProfile,
        origin_override: Option<ResolvedPlace>,
        dest_override: Option<ResolvedPlace>,
    ) -> Result<SpatialResult, EngineError> {
        let route_prefs = RoutePreference::parse_list(&intent.route_prefs);
        let round_trip = is_round_trip_request(intent, &route_prefs);

        // Stationary-only disambiguation for ambiguous origin text (never interrupts moving riders).
        if origin_override.is_none()
            && let Some(prompt) = self
                .check_stationary_disambiguation("origin", intent.origin.as_deref(), None, intent)
                .await?
        {
            return Ok(disambiguation_result(intent.action, vehicle, prompt));
        }

        let origin = match origin_override {
            Some(o) => o,
            None => {
                self.resolve_origin(intent.origin.as_deref(), intent.allow_web_lookup)
                    .await?
            }
        };

        let is_round_trip_sentinel =
            round_trip && is_round_trip_dest_sentinel(intent.destination.as_deref());
        if dest_override.is_none()
            && !is_round_trip_sentinel
            && let Some(prompt) = self
                .check_stationary_disambiguation(
                    "destination",
                    intent.destination.as_deref(),
                    Some((origin.lat, origin.lon)),
                    intent,
                )
                .await?
        {
            return Ok(disambiguation_result(intent.action, vehicle, prompt));
        }

        let dest = if let Some(d) = dest_override {
            d
        } else if is_round_trip_sentinel {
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

        let local_now = crate::clock::now_at(origin.lat, origin.lon);
        let after_sunset = local_now.hour() >= 18
            || local_now.hour() < 6
            || route_prefs.contains(&RoutePreference::WellLit);

        // Concurrent pre-checks: weather rain check, Tier 1 traffic, ephemeral avoids,
        // via_roads, via_areas, historical time-slot multiplier, and regret calibration.
        let manual_rain = self
            .runtime
            .read()
            .ok()
            .and_then(|rt| rt.rain_hazard_manual_override);
        let traffic_enabled = self.traffic.is_enabled();
        let corridor_bbox = BoundingBox::from_points(
            &[(origin.lat, origin.lon), (dest.lat, dest.lon)],
            EXCLUSION_BBOX_MARGIN_DEG,
        );
        let mid_pt = ((origin.lat + dest.lat) * 0.5, (origin.lon + dest.lon) * 0.5);
        let chash = corridor_hash(origin.lat, origin.lon, dest.lat, dest.lon);

        let rain_fut = async {
            if let Some(forced) = manual_rain {
                Some(forced)
            } else {
                tokio::time::timeout(
                    LIVE_FEED_WAIT,
                    self.weather_aqi.is_rain_hazard(origin.lat, origin.lon),
                )
                .await
                .ok()
                .flatten()
            }
        };
        let traffic_fut = async {
            if traffic_enabled
                && let Some(bbox) = corridor_bbox
            {
                let points = [(origin.lat, origin.lon), mid_pt, (dest.lat, dest.lon)];
                tokio::time::timeout(LIVE_FEED_WAIT, self.traffic.get_corridor_status(bbox, &points))
                    .await
                    .ok()
            } else {
                None
            }
        };
        // Roads the user saved with "always avoid" join this trip's one-off avoids.
        let mut avoid_places = intent.avoid_places.clone();
        avoid_places.extend(
            self.memory
                .query_active_exclusions(intent.avoid_tags.clone(), false, local_now.time())
                .await?
                .into_iter()
                .filter(|e| e.rule_type == "avoid_road")
                .map(|e| e.target_label),
        );
        let avoid_fut = self.resolve_ephemeral_avoids(
            &avoid_places,
            &route_prefs,
            (origin.lat, origin.lon),
            (dest.lat, dest.lon),
            intent.allow_web_lookup,
        );
        let via_roads_fut = self.resolve_via_roads(
            &intent.via_roads,
            (origin.lat, origin.lon),
            (dest.lat, dest.lon),
            intent.allow_web_lookup,
        );
        let via_areas_fut = self.resolve_via_areas(
            &intent.via_areas,
            (origin.lat, origin.lon),
            (dest.lat, dest.lon),
            intent.allow_web_lookup,
        );
        let time_slot_fut = self.compute_time_slot_adjustment(intent, (origin.lat, origin.lon));
        let regret_fut = self.memory.average_regret_ratio(vehicle.as_str(), &chash);

        let (
            rain_opt,
            traffic_report_opt,
            ephemeral_avoid_res,
            via_roads_res,
            via_areas_res,
            time_slot_res,
            regret_res,
        ) = tokio::join!(
            rain_fut,
            traffic_fut,
            avoid_fut,
            via_roads_fut,
            via_areas_fut,
            time_slot_fut,
            regret_fut
        );

        let rain_active = if let Some(forced) = manual_rain {
            forced
        } else if let Some(live_rain) = rain_opt {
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

        let ephemeral_avoid = ephemeral_avoid_res?;
        let (mut resolved_vias, mut missing_vias) = via_roads_res?;
        let (area_vias, missing_areas) = via_areas_res?;
        resolved_vias.extend(area_vias);
        missing_vias.extend(missing_areas);
        let (time_multiplier, target_time_opt, is_arrive_by) = time_slot_res?;
        let regret_multiplier = regret_res.unwrap_or(1.0);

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
        if let Some(report) = traffic_report_opt {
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

        // 3. Merge EPHEMERAL one-trip `avoid_places` + `no_flyovers` (never touches `private_overlay`!).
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

        // 5. Base route & multi-candidate synthesis.
        let mut loop_note: Option<String> = None;
        let mut alt_note: Option<String> = None;
        let mut synthesized_pool: Vec<(String, ValhallaRouteOption)> = Vec::new();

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
                waypoints: base_waypoints.clone(),
                vehicle,
                alternates: if want_alternates { 2 } else { 0 },
                exclude_locations: filtered.locations.clone(),
                exclude_polygons: filtered.polygons.clone(),
                after_sunset,
                route_prefs: route_prefs.clone(),
            };

            // Fan out secondary profiles concurrently when no explicit user profile/avoid/via/stop
            // constraints restrict the request, keeping single-call semantics for constrained tests.
            let allow_multi_profile = intent.action != IntentAction::SearchCorridor
                && !round_trip
                && intent.stops.is_empty()
                && resolved_vias.is_empty()
                && intent.avoid_places.is_empty()
                && route_prefs.is_empty()
                && self.config.routing.parallel_profiles_max > 1;

            let mut labeled_options: Vec<(String, ValhallaRouteOption)> = Vec::new();
            let primary_options = if allow_multi_profile {
                let extra_profiles: Vec<(&'static str, Vec<RoutePreference>)> = vec![
                    ("main_roads", vec![RoutePreference::MainRoads]),
                    ("fewer_turns", vec![RoutePreference::FewerTurns]),
                ]
                .into_iter()
                .take(self.config.routing.parallel_profiles_max.saturating_sub(1))
                .collect();

                let mut join_set = JoinSet::new();
                for (prof_idx, (prof_label, prof_prefs)) in extra_profiles.into_iter().enumerate() {
                    let client = self.valhalla.clone();
                    let req = RouteRequest {
                        waypoints: base_waypoints.clone(),
                        vehicle,
                        alternates: 0,
                        exclude_locations: filtered.locations.clone(),
                        exclude_polygons: filtered.polygons.clone(),
                        after_sunset,
                        route_prefs: prof_prefs,
                    };
                    join_set.spawn(async move { (prof_idx, prof_label, client.route(&req).await) });
                }

                let primary_res = self.valhalla.route(&base_req).await;
                let mut secondary_results: Vec<(usize, &'static str, Vec<ValhallaRouteOption>)> =
                    Vec::new();
                while let Some(joined) = join_set.join_next().await {
                    if let Ok((p_idx, p_label, Ok(opts))) = joined {
                        secondary_results.push((p_idx, p_label, opts));
                    }
                }
                secondary_results.sort_by_key(|(idx, _, _)| *idx);

                let primary_opts = primary_res?;
                let mut seen_sigs: HashSet<(String, usize, i64)> = HashSet::new();
                for (i, opt) in primary_opts.iter().enumerate() {
                    let sig = (
                        opt.encoded_polyline6.clone(),
                        opt.rich_maneuvers.len(),
                        (opt.duration_s / 5.0).round() as i64,
                    );
                    if seen_sigs.insert(sig) {
                        let label = if i == 0 {
                            "balanced".to_string()
                        } else {
                            format!("alternate_{i}")
                        };
                        labeled_options.push((label, opt.clone()));
                    }
                }
                for (_, p_label, opts) in secondary_results {
                    for opt in opts {
                        let sig = (
                            opt.encoded_polyline6.clone(),
                            opt.rich_maneuvers.len(),
                            (opt.duration_s / 5.0).round() as i64,
                        );
                        if seen_sigs.insert(sig) {
                            labeled_options.push((p_label.to_string(), opt));
                        }
                    }
                }
                primary_opts
            } else {
                let opts = self.valhalla.route(&base_req).await?;
                let mut seen_sigs: HashSet<(String, usize, i64)> = HashSet::new();
                for (i, opt) in opts.iter().enumerate() {
                    let sig = (
                        opt.encoded_polyline6.clone(),
                        opt.rich_maneuvers.len(),
                        (opt.duration_s / 5.0).round() as i64,
                    );
                    if seen_sigs.insert(sig) {
                        let label = if i == 0 {
                            if route_prefs.is_empty() {
                                "balanced".to_string()
                            } else {
                                "preferred".to_string()
                            }
                        } else {
                            format!("alternate_{i}")
                        };
                        labeled_options.push((label, opt.clone()));
                    }
                }
                opts
            };

            let all_opts: Vec<ValhallaRouteOption> = if !labeled_options.is_empty() {
                labeled_options.iter().map(|(_, o)| o.clone()).collect()
            } else {
                primary_options
            };
            let (selected, note) = self
                .select_preferred_alternate(&all_opts, intent.aqi_aware, &route_prefs)
                .await;
            alt_note = note;
            synthesized_pool = labeled_options;
            (selected, active_wps)
        };

        // 6. Corridor stops & joint partial-order VRP sequencing (`before_via`, `after_via`, `First`/`Last`, `before_hhmm`, via chains).
        let mut selected_stops: Vec<SelectedStop> = Vec::new();
        let mut feasible = missing_vias.is_empty();
        let mut missing_stops: Vec<String> = Vec::new();
        let mut positional_notes: Vec<String> = Vec::new();
        let mut vrp_conflict: Option<String> = None;
        // A trip that ends where it starts is all detour, so its stops need more room.
        let ends_at_start = haversine_m(origin.lat, origin.lon, dest.lat, dest.lon) < 500.0;
        let default_detour_min = if ends_at_start { 45.0 } else { 10.0 };
        let max_detour_min = intent.max_detour_min.unwrap_or(default_detour_min).max(0.5);

        let trip_start_dt = if let Some(ref da) = intent.depart_at {
            parse_local_time_or_datetime(da, local_now).unwrap_or_else(|| local_now.naive_local())
        } else {
            local_now.naive_local()
        };

        let mut stops_rerouted = false;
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
                let (ordered_stops, final_waypoints, conflict, faster_order) = self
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
                positional_notes.extend(faster_order);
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
                        stops_rerouted = true;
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
        let mut compliance_retried = false;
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
                        compliance_retried = true;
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
                "could not locate place/road to avoid: {} (save that spot by name to avoid it)",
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

        // Trips with stops, via roads or refused roads get their alternatives here, through the same
        // points and with the same exclusions. Only the in-process router: a remote one would
        // spend the latency budget.
        let mut constrained_pool: Vec<(String, ValhallaRouteOption)> = Vec::new();
        if self.valhalla.is_embedded()
            && intent.action == IntentAction::Route
            && feasible
            && loop_note.is_none()
            && route_prefs.is_empty()
            && (stops_rerouted || compliance_retried || synthesized_pool.len() < 2)
            && chosen_route.distance_km <= ALTERNATIVES_MAX_KM
        {
            let request = |prefs: Vec<RoutePreference>| RouteRequest {
                waypoints: active_waypoints.clone(),
                vehicle,
                alternates: 0,
                exclude_locations: filtered.locations.clone(),
                exclude_polygons: filtered.polygons.clone(),
                after_sunset,
                route_prefs: prefs,
            };
            let (main, simple) = (
                request(vec![RoutePreference::MainRoads]),
                request(vec![RoutePreference::FewerTurns]),
            );
            let both = async { tokio::join!(self.valhalla.route(&main), self.valhalla.route(&simple)) };
            if let Ok((main, simple)) = tokio::time::timeout(ALTERNATIVES_WAIT, both).await {
                for (label, result) in [("main_roads", main), ("fewer_turns", simple)] {
                    let Some(opt) = result.ok().and_then(|v| v.into_iter().next()) else { continue };
                    let breaks_rules = !find_avoid_violations(
                        &opt,
                        &ephemeral_avoid.targets,
                        (origin.lat, origin.lon),
                        (dest.lat, dest.lon),
                    )
                    .is_empty()
                        || !verify_via_compliance(&opt.points, &resolved_vias).is_empty();
                    if !breaks_rules {
                        constrained_pool.push((label.to_string(), opt));
                    }
                }
            }
        }

        let hazards_avoided = filtered.hazards;
        let saved_exclude_locations = filtered.locations;
        let saved_exclude_polygons = filtered.polygons;

        // 8. Apply Tier 2 edge_speed_history congestion multiplier & regret_log ETA calibration.
        let eta_scale = time_multiplier * regret_multiplier;
        let adjusted_duration_min = (chosen_route.duration_s / 60.0) * eta_scale;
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

        // 9. Build & cache multi-candidate plan (`plan_id` + `r1..rN`) in `PlanCache` for
        //    sub-ms `compare_candidates` and zero-Valhalla `select_candidate`.
        let (plan_id_opt, candidate_summaries) = if intent.action != IntentAction::SearchCorridor {
            let max_cands = self.config.scoring.max_candidates.clamp(1, 5);
            let mut candidate_inputs: Vec<(String, ValhallaRouteOption)> = Vec::new();
            candidate_inputs.push(("selected".to_string(), chosen_route.clone()));
            if !stops_rerouted && !compliance_retried {
                for (label, mut opt) in synthesized_pool {
                    if opt.encoded_polyline6 == chosen_route.encoded_polyline6 {
                        candidate_inputs[0].0 = label;
                        continue;
                    }
                    annotate_stop_arrival_maneuvers(
                        &mut opt.rich_maneuvers,
                        &mut opt.maneuvers,
                        &selected_stops,
                        &dest.label,
                    );
                    candidate_inputs.push((label, opt));
                }
            }
            for (label, mut opt) in constrained_pool {
                if candidate_inputs.iter().any(|(_, c)| c.encoded_polyline6 == opt.encoded_polyline6) {
                    continue;
                }
                annotate_stop_arrival_maneuvers(
                    &mut opt.rich_maneuvers,
                    &mut opt.maneuvers,
                    &selected_stops,
                    &dest.label,
                );
                candidate_inputs.push((label, opt));
            }
            candidate_inputs.truncate(max_cands);

            // Batch-fetch AQI once across all candidate sample points if aqi_aware is enabled.
            let aqi_map: HashMap<i64, AqiSnapshot> =
                if intent.aqi_aware && self.weather_aqi.is_enabled() {
                    let mut all_samples = Vec::new();
                    for (_, opt) in &candidate_inputs {
                        all_samples.extend(sample_route_points(&opt.points, 5));
                    }
                    self.weather_aqi.get_aqi_batch(&all_samples).await
                } else {
                    HashMap::new()
                };

            let lambda = self.config.feeds.aqi_exposure_lambda.max(0.0);
            let cached_candidates: Vec<CachedCandidate> = candidate_inputs
                .into_iter()
                .enumerate()
                .map(|(idx, (profile_label, opt))| {
                    let dur_min = (opt.duration_s / 60.0) * eta_scale;
                    let dist_km = (opt.distance_km * 10.0).round() / 10.0;
                    let (avg_aqi, score) = if !aqi_map.is_empty() {
                        let samples = sample_route_points(&opt.points, 5);
                        let dt_k = dur_min / (samples.len().max(1) as f64);
                        let mut pm_sum = 0.0;
                        let mut exposure = 0.0;
                        let mut cnt = 0usize;
                        for (la, lo) in samples {
                            if let Ok(ll) = LatLng::new(la, lo) {
                                let cell = cell_to_i64(ll.to_cell(Resolution::Seven));
                                if let Some(snap) = aqi_map.get(&cell) {
                                    pm_sum += snap.pm2_5;
                                    exposure += snap.pm2_5 * dt_k;
                                    cnt += 1;
                                }
                            }
                        }
                        if cnt > 0 {
                            (Some(pm_sum / cnt as f64), dur_min + lambda * exposure)
                        } else {
                            (None, dur_min)
                        }
                    } else {
                        (None, dur_min)
                    };
                    let road_names = extract_road_names(&opt);
                    let h3_res9_cells = candidate_h3_res9_set(&opt.points);
                    CachedCandidate {
                        candidate_id: format!("r{}", idx + 1),
                        profile_label,
                        option: opt,
                        adjusted_duration_min: dur_min,
                        distance_km: dist_km,
                        avg_aqi,
                        score,
                        road_names,
                        h3_res9_cells,
                    }
                })
                .collect();

            let summaries = cached_candidates
                .iter()
                .map(|c| c.to_summary(self.config.agent_output.include_candidate_polylines))
                .collect();

            let plan_id = format!("plan_{}", Uuid::new_v4().simple());
            let now_unix = Utc::now().timestamp();
            let ttl_s = self.config.routing.plan_cache_ttl_s.max(30);
            if let Ok(mut rt) = self.runtime.write() {
                rt.plan_cache.insert(
                    CachedPlan {
                        plan_id: plan_id.clone(),
                        created_at: now_unix,
                        expires_at: now_unix + ttl_s,
                        vehicle,
                        origin_label: origin.label.clone(),
                        origin: (origin.lat, origin.lon),
                        destination_label: dest.label.clone(),
                        destination: (dest.lat, dest.lon),
                        hazards_avoided: hazards_avoided.clone(),
                        selected_stops: selected_stops.clone(),
                        exclude_locations: saved_exclude_locations.clone(),
                        exclude_polygons: saved_exclude_polygons.clone(),
                        after_sunset,
                        route_prefs: route_prefs.clone(),
                        candidates: cached_candidates,
                    },
                    now_unix,
                );
            }
            (Some(plan_id), summaries)
        } else {
            (None, Vec::new())
        };

        // Non-hijacking rule: update active guided route ONLY when action == Route AND start_guidance == true.
        if intent.action == IntentAction::Route && intent.start_guidance {
            let mut waypoints = vec![(origin.lat, origin.lon)];
            for s in &selected_stops {
                waypoints.push((s.lat, s.lon));
            }
            waypoints.push((dest.lat, dest.lon));
            let cum_dist_m = cumulative_polyline_distances(&chosen_route.points);

            if let Ok(mut rt) = self.runtime.write() {
                rt.active_guided_route = Some(ActiveGuidedRoute {
                    destination_label: dest.label.clone(),
                    destination: (dest.lat, dest.lon),
                    waypoints,
                    polyline: chosen_route.points.clone(),
                    cum_dist_m,
                    encoded_polyline6: chosen_route.encoded_polyline6.clone(),
                    maneuvers: chosen_route.rich_maneuvers.clone(),
                    stops: selected_stops.clone(),
                    vehicle,
                    duration_min: adjusted_duration_min,
                    distance_km,
                    route_prefs,
                    exclude_locations: saved_exclude_locations,
                    exclude_polygons: saved_exclude_polygons,
                    after_sunset,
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
            plan_id: plan_id_opt,
            candidates: candidate_summaries,
            disambiguation: None,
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
    ) -> Result<(Vec<SelectedStop>, Vec<RouteWaypoint>, Option<String>, Option<String>), EngineError>
    {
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

        // Only the via chain, without the `before_via` / `after_via` stop constraints.
        let chain_masks: Vec<usize> = (0..total_nodes)
            .map(|i| if i > s_count { (1usize << (i - 1)) & prereq_masks[i] } else { 0 })
            .collect();
        let solution = solve_vrp_with_prereqs(&vrp_nodes, &travel_min, &prereq_masks);

        // Keep the requested order, but say so when another order is clearly quicker.
        let faster_order = if v_count > 0 && chain_masks != prereq_masks {
            let free = solve_vrp_with_prereqs(&vrp_nodes, &travel_min, &chain_masks);
            let saved_min = solution.total_duration_min - free.total_duration_min;
            (free.feasible && saved_min >= FASTER_ORDER_MIN_SAVING).then(|| {
                let order: Vec<&str> = free
                    .ordered_indices
                    .iter()
                    .map(|&i| vrp_nodes[i].label.as_str())
                    .collect();
                format!(
                    "{FASTER_ORDER_NOTE} {saved_min:.0} min faster: {} (offer this to the user; if they accept, send accept_offer=true)",
                    order.join(" -> ")
                )
            })
        } else {
            None
        };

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

        Ok((ordered_stops, waypoints, conflict, faster_order))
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

    /// Score route alternates with the BreathBudget AQI objective using batched H3 Res 7
    /// concurrent AQI fetches:
    /// `J(r) = T(r) + lambda * sum(PM2.5(k) * dt_k)` where `T(r)` is travel time in minutes.
    async fn select_breath_budget_route(
        &self,
        options: &[ValhallaRouteOption],
    ) -> (ValhallaRouteOption, Option<String>) {
        let lambda = self.config.feeds.aqi_exposure_lambda.max(0.0);
        let sampled_per_opt: Vec<Vec<(f64, f64)>> = options
            .iter()
            .map(|opt| sample_route_points(&opt.points, 5))
            .collect();
        let all_pts: Vec<(f64, f64)> = sampled_per_opt
            .iter()
            .flat_map(|pts| pts.iter().copied())
            .collect();
        let aqi_map = self.weather_aqi.get_aqi_batch(&all_pts).await;

        let mut best_idx = 0usize;
        let mut best_score = f64::INFINITY;
        let mut best_avg_pm25 = 0.0;

        for (idx, (opt, sample_pts)) in options.iter().zip(sampled_per_opt.iter()).enumerate() {
            let t_min = opt.duration_s / 60.0;
            let m = sample_pts.len().max(1) as f64;
            let dt_k = t_min / m;

            let mut exposure_sum = 0.0;
            let mut pm_sum = 0.0;
            let mut pm_cnt = 0usize;
            for &(lat, lon) in sample_pts {
                if let Ok(ll) = LatLng::new(lat, lon) {
                    let cell = cell_to_i64(ll.to_cell(Resolution::Seven));
                    if let Some(aqi) = aqi_map.get(&cell) {
                        exposure_sum += aqi.pm2_5 * dt_k;
                        pm_sum += aqi.pm2_5;
                        pm_cnt += 1;
                    }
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

fn disambiguation_result(
    action: IntentAction,
    vehicle: VehicleProfile,
    prompt: crate::types::DisambiguationPrompt,
) -> SpatialResult {
    SpatialResult {
        ok: true,
        action,
        vehicle,
        feasible: false,
        summary: prompt.prompt.clone(),
        total_duration_min: 0.0,
        total_distance_km: 0.0,
        eta_local: None,
        recommended_depart_local: None,
        hazards_avoided: Vec::new(),
        selected_stops: Vec::new(),
        next_maneuvers: Vec::new(),
        maneuvers: Vec::new(),
        encoded_polyline6: String::new(),
        trips: Vec::new(),
        range_warning: None,
        ambient: None,
        plan_id: None,
        candidates: Vec::new(),
        disambiguation: Some(prompt),
    }
}

/// Rewrite generic multi-leg `"Arrive at destination"` instructions from Valhalla/OSRM so
/// intermediate stop legs clearly announce `"Arrive at Stop 1: Pharmacy (pharmacy)"` and the
/// final leg announces `"Arrive at <destination>"`, while preserving leg distance suffixes.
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

    // Keep string maneuvers in sync with rich_maneuvers while preserving distance suffixes.
    *maneuver_texts = rich_maneuvers
        .iter()
        .map(|m| {
            if m.length_m >= 1000.0 {
                format!("{} ({:.1} km)", m.instruction, m.length_m / 1000.0)
            } else if m.length_m > 0.0 {
                format!("{} ({:.0} m)", m.instruction, m.length_m.round())
            } else {
                m.instruction.clone()
            }
        })
        .collect();
}

