use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};

use serde_json::json;
use tracing::debug;

use crate::executor::{ActiveGuidedRoute, EngineRuntimeState};
use crate::ports::{EventSink, deterministic_alert_id};
use crate::types::{
    AlertEventType, AlertUrgency, CueStage, RouteManeuver, SelectedStop, SpatialAlert,
    TelemetryFix, TurnDirection, UpcomingStop, UpcomingTurn, VehicleProfile, haversine_m,
};

/// Comfortable dry-road braking deceleration (m/s²) by vehicle profile.
const COMFORT_DECEL_TWO_WHEELER_MPS2: f64 = 1.8;
const COMFORT_DECEL_CAR_MPS2: f64 = 2.2;
/// Wet-road traction multiplier applied when `rain_hazard_active` is true (prompts earlier).
const WET_ROAD_DECEL_FACTOR: f64 = 0.72;
/// Human reaction + spoken-instruction preview time (seconds) for deceleration warnings.
const REACTION_AND_SPEECH_S: f64 = 4.5;
/// Lead time (seconds) for imminent turn execution ("Turn left now").
const TURN_NOW_LEAD_S: f64 = 3.5;
/// Lead time (seconds) for early heads-up preparation ("In 300 m, turn left").
const PREPARE_LEAD_S: f64 = 15.0;
/// Maximum gap (meters) between two consecutive maneuvers to announce "then <direction>".
const BACK_TO_BACK_TURN_GAP_M: f64 = 250.0;
/// Distance past a turn vertex (meters) before advancing to the next maneuver.
const TURN_PASSED_CLEARANCE_M: f64 = 20.0;
/// Arrival radius (meters) around the final destination maneuver.
const ARRIVAL_RADIUS_M: f64 = 25.0;
/// Arrival radius (meters) around a scheduled intermediate stop (e.g., pharmacy, flower shop).
const STOP_ARRIVAL_RADIUS_M: f64 = 65.0;
/// Distance past a scheduled stop (meters) before advancing to the next stop.
const STOP_PASSED_CLEARANCE_M: f64 = 55.0;
/// TTL (seconds) for proactive `NAVIGATION_CUE` alerts.
const NAV_CUE_TTL_S: i64 = 60;

/// Speed-adaptive braking and cue lead distances derived from current speed, turn geometry,
/// vehicle profile, and wet-road rain conditions.
#[derive(Debug, Clone, Copy)]
pub struct BrakingEnvelope {
    pub braking_distance_m: f64,
    pub reaction_distance_m: f64,
    pub prepare_lead_m: f64,
    pub slow_down_lead_m: f64,
    pub turn_now_lead_m: f64,
    pub should_slow_down: bool,
    pub braking_margin_tight: bool,
}

/// Compute physics-based speed-adaptive braking & turn-prompt lead distances.
///
/// Uses $d_{\text{brake}} = \frac{\max(0, v^2 - v_{\text{turn}}^2)}{2 a_{\text{comfort}}}$ with
/// reduced comfortable deceleration on wet roads (`rain_hazard_active == true`) so riders and
/// drivers receive earlier slow-down advisories before sharp turns at higher speeds.
pub fn compute_braking_envelope(
    speed_mps: f64,
    recommended_turn_speed_kph: Option<f64>,
    distance_to_turn_m: f64,
    rain_hazard_active: bool,
    vehicle: VehicleProfile,
) -> BrakingEnvelope {
    let v = speed_mps.max(0.0);
    let current_kph = v * 3.6;

    if matches!(vehicle, VehicleProfile::Walk | VehicleProfile::Run) {
        return BrakingEnvelope {
            braking_distance_m: 0.0,
            reaction_distance_m: v * 2.0,
            prepare_lead_m: (v * PREPARE_LEAD_S).clamp(40.0, 120.0),
            slow_down_lead_m: 0.0,
            turn_now_lead_m: (v * 4.0).clamp(15.0, 35.0),
            should_slow_down: false,
            braking_margin_tight: false,
        };
    }

    let base_decel = match vehicle {
        VehicleProfile::TwoWheeler => COMFORT_DECEL_TWO_WHEELER_MPS2,
        VehicleProfile::Car => COMFORT_DECEL_CAR_MPS2,
        VehicleProfile::Walk | VehicleProfile::Run => COMFORT_DECEL_CAR_MPS2,
    };
    let effective_decel = if rain_hazard_active {
        base_decel * WET_ROAD_DECEL_FACTOR
    } else {
        base_decel
    };

    let (braking_distance_m, should_slow_down) = match recommended_turn_speed_kph {
        Some(target_kph) => {
            let v_turn = (target_kph / 3.6).max(0.0);
            let d_brake = ((v * v) - (v_turn * v_turn)).max(0.0) / (2.0 * effective_decel);
            let needs_decel = current_kph > target_kph + 6.0;
            (d_brake, needs_decel)
        }
        None => (0.0, false),
    };

    let reaction_distance_m = v * REACTION_AND_SPEECH_S;
    let slow_down_lead_m = if should_slow_down {
        (reaction_distance_m + braking_distance_m + 20.0).clamp(70.0, 500.0)
    } else {
        0.0
    };
    let prepare_lead_m = (v * PREPARE_LEAD_S + braking_distance_m).clamp(180.0, 1200.0);
    let turn_now_lead_m = (v * TURN_NOW_LEAD_S).clamp(30.0, 100.0);
    let braking_margin_tight =
        should_slow_down && distance_to_turn_m <= (braking_distance_m + v * 2.0).max(35.0);

    BrakingEnvelope {
        braking_distance_m,
        reaction_distance_m,
        prepare_lead_m,
        slow_down_lead_m,
        turn_now_lead_m,
        should_slow_down,
        braking_margin_tight,
    }
}

/// Proactive cue trigger returned when the rider crosses a turn's `Prepare`, `SlowDown`,
/// `TurnNow`, or `Arrived` threshold.
#[derive(Debug, Clone)]
pub struct NavigationCueTrigger {
    pub maneuver_index: usize,
    pub stage: CueStage,
    pub urgency: AlertUrgency,
    pub title: String,
    pub summary: String,
    pub spoken_brief: String,
}

/// Proactive cue trigger returned when approaching or arriving at a scheduled intermediate stop.
#[derive(Debug, Clone)]
pub struct StopCueTrigger {
    pub stop_order: usize,
    pub stage: CueStage,
    pub urgency: AlertUrgency,
    pub title: String,
    pub summary: String,
    pub spoken_brief: String,
}

/// Pure scheduled-stop evaluator: projects the rider and each scheduled stop onto the active
/// polyline, marks passed stops, and returns the next `UpcomingStop` plus an optional
/// `StopCueTrigger` when approaching (`<= 240–500 m`) or arriving (`<= 65 m`).
pub fn evaluate_upcoming_stop(
    fix: &TelemetryFix,
    polyline: &[(f64, f64)],
    stops: &[SelectedStop],
    passed_stop_orders: &mut HashSet<usize>,
    vehicle: VehicleProfile,
) -> Option<(UpcomingStop, Option<StopCueTrigger>)> {
    if polyline.len() < 2 || stops.is_empty() {
        return None;
    }

    let cum_dist = cumulative_polyline_distances(polyline);
    let (rider_along_m, _, _) = project_along_polyline_windowed(fix.lat, fix.lon, polyline, &cum_dist, None);
    evaluate_upcoming_stop_with_projection(
        fix,
        polyline,
        &cum_dist,
        rider_along_m,
        stops,
        passed_stop_orders,
        vehicle,
    )
}

fn evaluate_upcoming_stop_with_projection(
    fix: &TelemetryFix,
    polyline: &[(f64, f64)],
    cum_dist: &[f64],
    rider_along_m: f64,
    stops: &[SelectedStop],
    passed_stop_orders: &mut HashSet<usize>,
    vehicle: VehicleProfile,
) -> Option<(UpcomingStop, Option<StopCueTrigger>)> {
    if polyline.len() < 2 || stops.is_empty() {
        return None;
    }

    let mut ordered: Vec<&SelectedStop> = stops.iter().collect();
    ordered.sort_by_key(|s| s.order);
    let total_stops = ordered.len();

    let speed_mps = fix.speed_mps.max(0.0);
    let approach_lead_m = if matches!(vehicle, VehicleProfile::Walk | VehicleProfile::Run) {
        (speed_mps * 20.0).clamp(90.0, 180.0)
    } else {
        (speed_mps * 18.0).clamp(240.0, 500.0)
    };

    let mut next_candidate: Option<(&SelectedStop, f64)> = None;
    for stop in ordered {
        if passed_stop_orders.contains(&stop.order) {
            continue;
        }
        let (stop_along_m, _, _) =
            project_along_polyline_windowed(stop.lat, stop.lon, polyline, cum_dist, None);
        let direct_m = haversine_m(fix.lat, fix.lon, stop.lat, stop.lon);
        if rider_along_m > stop_along_m + STOP_PASSED_CLEARANCE_M
            && direct_m > STOP_ARRIVAL_RADIUS_M
        {
            passed_stop_orders.insert(stop.order);
            continue;
        }
        let along_ahead_m = (stop_along_m - rider_along_m).max(0.0);
        let dist_m = if direct_m <= STOP_ARRIVAL_RADIUS_M {
            direct_m.min(along_ahead_m)
        } else {
            along_ahead_m
        };
        next_candidate = Some((stop, dist_m));
        break;
    }

    let (stop, dist_m) = next_candidate?;
    let effective_speed_mps = speed_mps.max(1.4);
    let eta_s = dist_m / effective_speed_mps;

    let (stage, trigger) = if dist_m <= STOP_ARRIVAL_RADIUS_M {
        let title = format!("Arrived at Stop {}: {}", stop.order, stop.name);
        let summary = format!(
            "Stop {}/{}: {} ({}) is right here",
            stop.order, total_stops, stop.name, stop.category
        );
        let spoken_brief = format!(
            "You have arrived at stop {}, {}.",
            stop.order, stop.name
        );
        (
            CueStage::Arrived,
            Some(StopCueTrigger {
                stop_order: stop.order,
                stage: CueStage::Arrived,
                urgency: AlertUrgency::TimelyWindow,
                title,
                summary,
                spoken_brief,
            }),
        )
    } else if dist_m <= approach_lead_m {
        let rounded_m = round_display_meters(dist_m);
        let title = format!("Stop {} Ahead: {}", stop.order, stop.name);
        let summary = format!(
            "Stop {}/{}: {} ({}) in {} m",
            stop.order, total_stops, stop.name, stop.category, rounded_m
        );
        let spoken_brief = format!(
            "Approaching stop {}, {}, in {} meters.",
            stop.order, stop.name, rounded_m
        );
        (
            CueStage::Prepare,
            Some(StopCueTrigger {
                stop_order: stop.order,
                stage: CueStage::Prepare,
                urgency: AlertUrgency::TimelyWindow,
                title,
                summary,
                spoken_brief,
            }),
        )
    } else {
        (CueStage::Prepare, None)
    };

    let upcoming = UpcomingStop {
        order: stop.order,
        name: stop.name.clone(),
        category: stop.category.clone(),
        distance_m: (dist_m * 10.0).round() / 10.0,
        eta_s: (eta_s * 10.0).round() / 10.0,
        lat: stop.lat,
        lon: stop.lon,
        stage,
        total_stops,
    };

    Some((upcoming, trigger))
}

/// Pure turn-by-turn evaluator: projects `(fix.lat, fix.lon)` onto the active polyline, advances
/// `current_maneuver_idx` past completed junctions, computes speed-adaptive braking envelopes, and
/// returns the live `UpcomingTurn` (for `AmbientContext` / optional HUD) plus an optional proactive
/// `NavigationCueTrigger` to emit.
pub fn evaluate_upcoming_turn(
    fix: &TelemetryFix,
    polyline: &[(f64, f64)],
    maneuvers: &[RouteManeuver],
    current_maneuver_idx: usize,
    vehicle: VehicleProfile,
    rain_hazard_active: bool,
) -> Option<(usize, UpcomingTurn, Option<NavigationCueTrigger>)> {
    if polyline.len() < 2 || maneuvers.is_empty() {
        return None;
    }

    let cum_dist = cumulative_polyline_distances(polyline);
    let (rider_along_m, _cross_track_m, _) =
        project_along_polyline_windowed(fix.lat, fix.lon, polyline, &cum_dist, None);
    evaluate_upcoming_turn_with_projection(
        fix,
        &cum_dist,
        rider_along_m,
        maneuvers,
        current_maneuver_idx,
        vehicle,
        rain_hazard_active,
    )
}

fn evaluate_upcoming_turn_with_projection(
    fix: &TelemetryFix,
    cum_dist: &[f64],
    rider_along_m: f64,
    maneuvers: &[RouteManeuver],
    current_maneuver_idx: usize,
    vehicle: VehicleProfile,
    rain_hazard_active: bool,
) -> Option<(usize, UpcomingTurn, Option<NavigationCueTrigger>)> {
    if cum_dist.len() < 2 || maneuvers.is_empty() {
        return None;
    }

    let mut idx = current_maneuver_idx.min(maneuvers.len() - 1);

    // Advance past leading Depart or already-passed maneuvers.
    while idx + 1 < maneuvers.len() {
        let m = &maneuvers[idx];
        let turn_along_m = cum_dist
            .get(m.begin_shape_index.min(cum_dist.len() - 1))
            .copied()
            .unwrap_or(0.0);
        if m.direction == TurnDirection::Depart
            || rider_along_m > turn_along_m + TURN_PASSED_CLEARANCE_M
        {
            idx += 1;
        } else {
            break;
        }
    }

    let active = &maneuvers[idx];
    let turn_along_m = cum_dist
        .get(active.begin_shape_index.min(cum_dist.len() - 1))
        .copied()
        .unwrap_or(0.0);

    let dist_to_turn_m = if active.begin_shape_index == 0 && maneuvers.len() == 1 {
        // Single-segment fallback without intermediate turn coordinates.
        return None;
    } else {
        (turn_along_m - rider_along_m).max(0.0)
    };

    // Look ahead for a rapid back-to-back turn within 250 m after this maneuver.
    let then_direction = maneuvers.get(idx + 1).and_then(|next| {
        let next_along_m = cum_dist
            .get(next.begin_shape_index.min(cum_dist.len() - 1))
            .copied()
            .unwrap_or(turn_along_m);
        if (next_along_m - turn_along_m) <= BACK_TO_BACK_TURN_GAP_M
            && !matches!(next.direction, TurnDirection::Depart | TurnDirection::Straight)
        {
            Some(next.direction)
        } else {
            None
        }
    });

    let speed_mps = fix.speed_mps.max(0.0);
    let current_kph = speed_mps * 3.6;
    let effective_speed_mps = speed_mps.max(1.4);
    let eta_s = dist_to_turn_m / effective_speed_mps;

    let recommended_speed_kph = active
        .recommended_turn_speed_kph
        .or_else(|| active.direction.safe_turn_speed_kph(vehicle));

    let envelope = compute_braking_envelope(
        speed_mps,
        recommended_speed_kph,
        dist_to_turn_m,
        rain_hazard_active,
        vehicle,
    );

    let actionable_turn = !matches!(active.direction, TurnDirection::Depart | TurnDirection::Straight);

    let (stage, cue_trigger) = if active.direction == TurnDirection::Arrive && dist_to_turn_m <= ARRIVAL_RADIUS_M {
        let spoken = format!("You have arrived at {}.", active.instruction.trim_end_matches('.'));
        (
            CueStage::Arrived,
            Some(NavigationCueTrigger {
                maneuver_index: active.index,
                stage: CueStage::Arrived,
                urgency: AlertUrgency::TimelyWindow,
                title: "Arrived".to_string(),
                summary: active.instruction.clone(),
                spoken_brief: spoken,
            }),
        )
    } else if actionable_turn && dist_to_turn_m <= envelope.turn_now_lead_m {
        let urgency = if envelope.braking_margin_tight {
            AlertUrgency::CriticalInterrupt
        } else {
            AlertUrgency::TimelyWindow
        };
        let spoken = format_turn_now_spoken(
            active,
            then_direction,
            envelope.should_slow_down,
            recommended_speed_kph,
            rain_hazard_active,
        );
        (
            CueStage::TurnNow,
            Some(NavigationCueTrigger {
                maneuver_index: active.index,
                stage: CueStage::TurnNow,
                urgency,
                title: format_turn_title(active.direction, CueStage::TurnNow),
                summary: format!(
                    "{} ({:.0} m)",
                    active.instruction,
                    dist_to_turn_m.round()
                ),
                spoken_brief: spoken,
            }),
        )
    } else if actionable_turn && envelope.should_slow_down && dist_to_turn_m <= envelope.slow_down_lead_m {
        let urgency = if envelope.braking_margin_tight {
            AlertUrgency::CriticalInterrupt
        } else {
            AlertUrgency::TimelyWindow
        };
        let target_kph = recommended_speed_kph.unwrap_or(20.0);
        let rounded_m = round_display_meters(dist_to_turn_m);
        let spoken = format_slow_down_spoken(active, rounded_m, target_kph, rain_hazard_active);
        (
            CueStage::SlowDown,
            Some(NavigationCueTrigger {
                maneuver_index: active.index,
                stage: CueStage::SlowDown,
                urgency,
                title: format_turn_title(active.direction, CueStage::SlowDown),
                summary: format!(
                    "Slow down from {:.0} to {:.0} km/h for {} in {} m",
                    current_kph.round(),
                    target_kph.round(),
                    active.direction.spoken_label(),
                    rounded_m
                ),
                spoken_brief: spoken,
            }),
        )
    } else if actionable_turn && dist_to_turn_m <= envelope.prepare_lead_m {
        let rounded_m = round_display_meters(dist_to_turn_m);
        let spoken = format_prepare_spoken(active, rounded_m, then_direction);
        (
            CueStage::Prepare,
            Some(NavigationCueTrigger {
                maneuver_index: active.index,
                stage: CueStage::Prepare,
                urgency: AlertUrgency::Deferrable,
                title: format_turn_title(active.direction, CueStage::Prepare),
                summary: format!("In {} m: {}", rounded_m, active.instruction),
                spoken_brief: spoken,
            }),
        )
    } else {
        (CueStage::Prepare, None)
    };

    let deceleration_advisory = if envelope.should_slow_down && dist_to_turn_m <= envelope.slow_down_lead_m.max(envelope.turn_now_lead_m) {
        let target_kph = recommended_speed_kph.unwrap_or(20.0);
        Some(if rain_hazard_active {
            format!(
                "Wet road: ease down from {:.0} to {:.0} km/h ({:.0} m braking margin)",
                current_kph.round(),
                target_kph.round(),
                envelope.braking_distance_m.ceil()
            )
        } else {
            format!(
                "Slow down from {:.0} to {:.0} km/h ({:.0} m braking distance)",
                current_kph.round(),
                target_kph.round(),
                envelope.braking_distance_m.ceil()
            )
        })
    } else {
        None
    };

    let upcoming = UpcomingTurn {
        maneuver_index: active.index,
        direction: active.direction,
        instruction: active.instruction.clone(),
        street_name: active.street_name.clone(),
        distance_m: (dist_to_turn_m * 10.0).round() / 10.0,
        eta_s: (eta_s * 10.0).round() / 10.0,
        turn_lat: active.lat,
        turn_lon: active.lon,
        recommended_speed_kph,
        should_slow_down: envelope.should_slow_down
            && dist_to_turn_m <= envelope.slow_down_lead_m.max(envelope.turn_now_lead_m),
        braking_distance_m: (envelope.braking_distance_m * 10.0).round() / 10.0,
        wet_road_margin: rain_hazard_active,
        stage,
        deceleration_advisory,
        then_direction,
    };

    Some((idx, upcoming, cue_trigger))
}

/// Evaluate real-time turn-by-turn, scheduled-stop arrival guidance, live remaining ETA, and
/// off-route detection during `MOVING_GUIDED`, using precomputed cumulative distances and
/// windowed polyline projection.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn evaluate_turn_by_turn<S: EventSink>(
    sink: &Arc<S>,
    runtime: &Arc<RwLock<EngineRuntimeState>>,
    trip_id: &str,
    emitted_alert_ids: &mut HashSet<String>,
    active_nav_cues: &mut HashMap<String, usize>,
    current_maneuver_idx: &mut usize,
    active_stop_cues: &mut HashMap<String, usize>,
    passed_stop_orders: &mut HashSet<usize>,
    last_projected_idx: &mut Option<usize>,
    off_route_streak: &mut u8,
    off_route_alert_active: &mut Option<String>,
    off_route_threshold_m: f64,
    off_route_consecutive_ticks: u8,
    fix: &TelemetryFix,
    guided_route: &ActiveGuidedRoute,
    vehicle: VehicleProfile,
    rain_hazard_active: bool,
    fix_ts_s: i64,
) {
    if guided_route.polyline.len() < 2 {
        return;
    }

    let fallback_cum: Vec<f64>;
    let cum_dist: &[f64] = if guided_route.cum_dist_m.len() == guided_route.polyline.len() {
        &guided_route.cum_dist_m
    } else {
        fallback_cum = cumulative_polyline_distances(&guided_route.polyline);
        &fallback_cum
    };

    let (rider_along_m, cross_track_m, seg_idx) = project_along_polyline_windowed(
        fix.lat,
        fix.lon,
        &guided_route.polyline,
        cum_dist,
        *last_projected_idx,
    );
    *last_projected_idx = Some(seg_idx);

    // 0. Update live remaining ETA continuously as the rider advances along the route.
    let total_route_m = cum_dist.last().copied().unwrap_or(0.0);
    let remaining_m = (total_route_m - rider_along_m).max(0.0);
    if total_route_m > 1.0 {
        let planned_mps =
            (total_route_m / (guided_route.duration_min.max(0.1) * 60.0)).clamp(1.0, 40.0);
        let est_mps = if fix.speed_mps >= 2.0 {
            (0.4 * fix.speed_mps + 0.6 * planned_mps).clamp(1.0, 45.0)
        } else {
            planned_mps
        };
        let live_eta_min = ((remaining_m / est_mps) / 60.0 * 10.0).round() / 10.0;
        if let Ok(mut rt) = runtime.write() {
            rt.ambient.eta_min = Some(live_eta_min);
        }
    }

    // 0b. Off-route detection: sustained cross-track error above threshold while moving.
    let threshold = off_route_threshold_m.max(20.0);
    let required_ticks = off_route_consecutive_ticks.max(1);
    if fix.speed_mps >= 2.0 && cross_track_m > threshold {
        *off_route_streak = off_route_streak.saturating_add(1);
        if *off_route_streak >= required_ticks && off_route_alert_active.is_none() {
            let alert_id = deterministic_alert_id(
                trip_id,
                AlertEventType::OffRoute.as_str(),
                "route_deviation",
                &format!("seg_{}", seg_idx / 5),
            );
            if emitted_alert_ids.insert(alert_id.clone()) {
                let alert = SpatialAlert {
                    alert_id: alert_id.clone(),
                    event: AlertEventType::OffRoute,
                    urgency: AlertUrgency::TimelyWindow,
                    requires_action: true,
                    subject_id: "route_deviation".to_string(),
                    title: "Off Route".to_string(),
                    summary: format!(
                        "You are {:.0} m off the planned route to {}. Reroute from here?",
                        cross_track_m.round(),
                        guided_route.destination_label
                    ),
                    spoken_brief: format!(
                        "You appear off route to {}. Want me to reroute from here?",
                        guided_route.destination_label
                    ),
                    created_at: fix_ts_s,
                    expires_at: fix_ts_s + 120,
                    payload: json!({
                        "cross_track_m": cross_track_m.round(),
                        "lat": fix.lat,
                        "lon": fix.lon,
                        "destination_label": guided_route.destination_label,
                        "remaining_km": (remaining_m / 1000.0 * 10.0).round() / 10.0,
                    }),
                };
                if let Ok(mut rt) = runtime.write() {
                    rt.pending_alerts.insert(alert_id.clone(), alert.clone());
                }
                *off_route_alert_active = Some(alert_id);
                sink.emit_alert(alert).await;
            }
        }
    } else if cross_track_m <= threshold * 0.6 {
        *off_route_streak = 0;
        if let Some(active_id) = off_route_alert_active.take() {
            if let Ok(mut rt) = runtime.write() {
                rt.pending_alerts.remove(&active_id);
            }
            sink.withdraw_alert(&active_id, "back_on_route").await;
            debug!(alert_id = %active_id, "withdrew OFF_ROUTE alert after returning to corridor");
        }
    }

    // 1. Evaluate upcoming scheduled intermediate stops (e.g. Pharmacy, Flower Shop) independently
    //    so stop arrival cues fire reliably even alongside left/right turn instructions.
    if !guided_route.stops.is_empty() {
        let stop_eval = evaluate_upcoming_stop_with_projection(
            fix,
            &guided_route.polyline,
            cum_dist,
            rider_along_m,
            &guided_route.stops,
            passed_stop_orders,
            vehicle,
        );

        // Withdraw pending stop cues belonging to already-passed stops.
        let stale_stop_ids: Vec<String> = active_stop_cues
            .iter()
            .filter(|&(_, &stop_order)| passed_stop_orders.contains(&stop_order))
            .map(|(id, _)| id.clone())
            .collect();
        for id in stale_stop_ids {
            active_stop_cues.remove(&id);
            sink.withdraw_alert(&id, "passed_stop").await;
            debug!(alert_id = %id, "withdrew passed stop cue");
        }

        if let Some((upcoming_stop, trigger_opt)) = stop_eval {
            if let Ok(mut rt) = runtime.write() {
                rt.ambient.next_stop = Some(upcoming_stop.clone());
            }
            if let Some(trigger) = trigger_opt {
                let alert_id = deterministic_alert_id(
                    trip_id,
                    AlertEventType::NavigationCue.as_str(),
                    &format!("stop_{}", trigger.stop_order),
                    trigger.stage.as_str(),
                );
                if emitted_alert_ids.insert(alert_id.clone()) {
                    let alert = SpatialAlert {
                        alert_id: alert_id.clone(),
                        event: AlertEventType::NavigationCue,
                        urgency: trigger.urgency,
                        requires_action: false,
                        subject_id: format!("stop_{}", trigger.stop_order),
                        title: trigger.title,
                        summary: trigger.summary,
                        spoken_brief: trigger.spoken_brief,
                        created_at: fix_ts_s,
                        expires_at: fix_ts_s + NAV_CUE_TTL_S,
                        payload: json!({
                            "is_stop": true,
                            "stop_order": upcoming_stop.order,
                            "total_stops": upcoming_stop.total_stops,
                            "stop_name": upcoming_stop.name,
                            "stop_category": upcoming_stop.category,
                            "stage": upcoming_stop.stage,
                            "distance_m": upcoming_stop.distance_m,
                            "eta_s": upcoming_stop.eta_s,
                            "lat": upcoming_stop.lat,
                            "lon": upcoming_stop.lon,
                        }),
                    };
                    active_stop_cues.insert(alert_id, upcoming_stop.order);
                    sink.emit_alert(alert).await;
                }
            }
        } else if let Ok(mut rt) = runtime.write() {
            rt.ambient.next_stop = None;
        }
    }

    // 2. Evaluate upcoming turn-by-turn maneuver + speed-adaptive braking envelope.
    let Some((next_idx, upcoming, trigger_opt)) = evaluate_upcoming_turn_with_projection(
        fix,
        cum_dist,
        rider_along_m,
        &guided_route.maneuvers,
        *current_maneuver_idx,
        vehicle,
        rain_hazard_active,
    ) else {
        return;
    };

    *current_maneuver_idx = next_idx;

    // Withdraw any pending navigation cues belonging to earlier passed maneuvers.
    let stale_ids: Vec<String> = active_nav_cues
        .iter()
        .filter(|&(_, &m_idx)| m_idx < upcoming.maneuver_index)
        .map(|(id, _)| id.clone())
        .collect();
    for id in stale_ids {
        active_nav_cues.remove(&id);
        sink.withdraw_alert(&id, "passed_turn").await;
        debug!(alert_id = %id, "withdrew passed navigation cue");
    }

    // Update AmbientContext.next_turn immediately so voice & optional HUD polls stay live.
    if let Ok(mut rt) = runtime.write() {
        rt.ambient.next_turn = Some(upcoming.clone());
    }

    if let Some(trigger) = trigger_opt {
        let alert_id = deterministic_alert_id(
            trip_id,
            AlertEventType::NavigationCue.as_str(),
            &format!("maneuver_{}", trigger.maneuver_index),
            trigger.stage.as_str(),
        );
        if emitted_alert_ids.insert(alert_id.clone()) {
            let alert = SpatialAlert {
                alert_id: alert_id.clone(),
                event: AlertEventType::NavigationCue,
                urgency: trigger.urgency,
                requires_action: false,
                subject_id: format!("maneuver_{}", trigger.maneuver_index),
                title: trigger.title,
                summary: trigger.summary,
                spoken_brief: trigger.spoken_brief,
                created_at: fix_ts_s,
                expires_at: fix_ts_s + NAV_CUE_TTL_S,
                payload: json!({
                    "maneuver_index": upcoming.maneuver_index,
                    "stage": upcoming.stage,
                    "direction": upcoming.direction,
                    "instruction": upcoming.instruction,
                    "street_name": upcoming.street_name,
                    "distance_m": upcoming.distance_m,
                    "eta_s": upcoming.eta_s,
                    "turn_lat": upcoming.turn_lat,
                    "turn_lon": upcoming.turn_lon,
                    "current_speed_kph": ((fix.speed_mps.max(0.0) * 3.6) * 10.0).round() / 10.0,
                    "recommended_speed_kph": upcoming.recommended_speed_kph,
                    "should_slow_down": upcoming.should_slow_down,
                    "braking_distance_m": upcoming.braking_distance_m,
                    "wet_road_margin": upcoming.wet_road_margin,
                    "deceleration_advisory": upcoming.deceleration_advisory,
                    "then_direction": upcoming.then_direction,
                }),
            };
            active_nav_cues.insert(alert_id, upcoming.maneuver_index);
            sink.emit_alert(alert).await;
        }
    }
}

/// Precompute cumulative haversine distances (in meters) at every vertex of `poly`.
pub fn cumulative_polyline_distances(poly: &[(f64, f64)]) -> Vec<f64> {
    let mut cum = Vec::with_capacity(poly.len());
    let mut total = 0.0;
    for (i, &(lat, lon)) in poly.iter().enumerate() {
        if i > 0 {
            let (plat, plon) = poly[i - 1];
            total += haversine_m(plat, plon, lat, lon);
        }
        cum.push(total);
    }
    cum
}

/// Project `(lat, lon)` orthogonally onto the closest segment of `poly` using an O(1) local
/// window `[hint - 8 ..= hint + 40]` around `hint_idx` (with global fallback only when
/// `cross_track_m > 120.0`), preventing self-intersecting loop/round-trip jumps.
/// Returns `(along_route_distance_m, cross_track_error_m, matched_segment_idx)`.
pub fn project_along_polyline_windowed(
    lat: f64,
    lon: f64,
    poly: &[(f64, f64)],
    cum_dist: &[f64],
    hint_idx: Option<usize>,
) -> (f64, f64, usize) {
    let seg_count = poly.len().saturating_sub(1);
    if seg_count == 0 || cum_dist.len() < poly.len() {
        return (0.0, f64::INFINITY, 0);
    }

    if let Some(hint) = hint_idx {
        let start = hint.saturating_sub(8).min(seg_count - 1);
        let end = (hint + 40).min(seg_count - 1);
        let (along, cross, idx) =
            project_segment_range(lat, lon, poly, cum_dist, start, end, Some(hint));
        if cross <= 120.0 {
            return (along, cross, idx);
        }
    }

    project_segment_range(lat, lon, poly, cum_dist, 0, seg_count - 1, hint_idx)
}

fn project_segment_range(
    lat: f64,
    lon: f64,
    poly: &[(f64, f64)],
    cum_dist: &[f64],
    start_seg: usize,
    end_seg_inclusive: usize,
    hint_idx: Option<usize>,
) -> (f64, f64, usize) {
    let mut best_along = 0.0;
    let mut best_dist = f64::INFINITY;
    let mut best_idx = start_seg;
    let cos_lat = lat.to_radians().cos().max(1e-6);

    for i in start_seg..=end_seg_inclusive {
        let (lat1, lon1) = poly[i];
        let (lat2, lon2) = poly[i + 1];

        // Local equirectangular tangent plane projection (accurate at street scale).
        let x1 = (lon1 - lon) * 111_320.0 * cos_lat;
        let y1 = (lat1 - lat) * 110_540.0;
        let x2 = (lon2 - lon) * 111_320.0 * cos_lat;
        let y2 = (lat2 - lat) * 110_540.0;

        let dx = x2 - x1;
        let dy = y2 - y1;
        let len_sq = dx * dx + dy * dy;
        let t = if len_sq > 1e-6 {
            ((-x1 * dx - y1 * dy) / len_sq).clamp(0.0, 1.0)
        } else {
            0.0
        };

        let px = x1 + t * dx;
        let py = y1 + t * dy;
        let cross_m = (px * px + py * py).sqrt();
        let is_better = if let Some(hint) = hint_idx {
            if cross_m + 5.0 < best_dist {
                true
            } else if (cross_m - best_dist).abs() <= 5.0 {
                let d_new = i.abs_diff(hint);
                let d_cur = best_idx.abs_diff(hint);
                d_new < d_cur || (d_new == d_cur && cross_m < best_dist)
            } else {
                false
            }
        } else {
            cross_m < best_dist
        };
        if is_better {
            best_dist = cross_m;
            let seg_len = (cum_dist[i + 1] - cum_dist[i]).max(0.0);
            best_along = cum_dist[i] + t * seg_len;
            best_idx = i;
        }
    }

    (best_along, best_dist, best_idx)
}

fn round_display_meters(m: f64) -> i64 {
    if m >= 100.0 {
        ((m / 10.0).round() as i64) * 10
    } else if m >= 20.0 {
        ((m / 5.0).round() as i64) * 5
    } else {
        m.round() as i64
    }
}

fn format_turn_title(dir: TurnDirection, stage: CueStage) -> String {
    match stage {
        CueStage::SlowDown => format!("Slow Down — {}", capitalize_label(dir.spoken_label())),
        CueStage::TurnNow => format!("{} Now", capitalize_label(dir.spoken_label())),
        CueStage::Prepare => format!("Upcoming {}", capitalize_label(dir.spoken_label())),
        CueStage::Arrived => "Arrived".to_string(),
    }
}

fn spoken_maneuver_phrase(m: &RouteManeuver) -> String {
    if m.direction == TurnDirection::Arrive {
        let trimmed = m.instruction.trim().trim_end_matches('.');
        if !trimmed.is_empty() {
            let mut chars = trimmed.chars();
            if let Some(first) = chars.next() {
                return first.to_lowercase().collect::<String>() + chars.as_str();
            }
        }
    }
    m.direction.spoken_label().to_string()
}

fn format_prepare_spoken(
    m: &RouteManeuver,
    dist_m: i64,
    then_dir: Option<TurnDirection>,
) -> String {
    let action = spoken_maneuver_phrase(m);
    let base = match (&m.street_name, m.direction == TurnDirection::Arrive) {
        (Some(street), false) => format!("In {dist_m} meters, {action} onto {street}"),
        _ => format!("In {dist_m} meters, {action}"),
    };
    match then_dir {
        Some(next) => format!("{base}, then {}.", next.spoken_label()),
        None => format!("{base}."),
    }
}

fn format_slow_down_spoken(
    m: &RouteManeuver,
    dist_m: i64,
    target_kph: f64,
    wet: bool,
) -> String {
    let prefix = if wet {
        "Wet road, slow down early"
    } else {
        "Slow down"
    };
    let action = spoken_maneuver_phrase(m);
    match (&m.street_name, m.direction == TurnDirection::Arrive) {
        (Some(street), false) => format!(
            "{prefix} to {:.0} km/h — {action} onto {street} in {dist_m} meters.",
            target_kph.round()
        ),
        _ => format!(
            "{prefix} to {:.0} km/h — {action} in {dist_m} meters.",
            target_kph.round()
        ),
    }
}

fn format_turn_now_spoken(
    m: &RouteManeuver,
    then_dir: Option<TurnDirection>,
    still_fast: bool,
    target_kph: Option<f64>,
    wet: bool,
) -> String {
    let caution = if still_fast {
        let tgt = target_kph.unwrap_or(20.0).round();
        if wet {
            format!("Brake gently on wet road to {tgt:.0} km/h and ")
        } else {
            format!("Slow to {tgt:.0} km/h and ")
        }
    } else {
        String::new()
    };
    let action = spoken_maneuver_phrase(m);
    let core = match (&m.street_name, m.direction == TurnDirection::Arrive) {
        (Some(street), false) => format!("{caution}{action} now onto {street}"),
        _ => format!("{caution}{action} now"),
    };
    match then_dir {
        Some(next) => format!("{core}, then {}.", next.spoken_label()),
        None => format!("{core}."),
    }
}

fn capitalize_label(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}
