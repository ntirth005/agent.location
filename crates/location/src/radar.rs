use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};

use chrono::{DateTime, Datelike, Local, Timelike, Utc};
use h3o::{CellIndex, LatLng, Resolution};
use serde_json::json;
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info};
use uuid::Uuid;

use crate::executor::lookup::pm25_level;
use crate::config::AppConfig;
use crate::executor::{ActiveGuidedRoute, EngineRuntimeState, InferredDestination};
use crate::feeds::{CachedTrafficService, CachedWeatherAqiService, LazyWebEnrichmentService};
use crate::geofence::evaluate_geofences;
use crate::memory::{
    MemoryStore, cell_to_i64, corridor_hash, i64_to_cell, lat_lon_to_h3_i64, lat_lon_to_h3_res8_i64,
};
use crate::navigation::evaluate_turn_by_turn;
use crate::ports::{EventSink, deterministic_alert_id};
use crate::types::{
    AlertEventType, AlertUrgency, BoundingBox, HabitTrip, MotionState, RouteWaypoint, SpatialAlert,
    TelemetryFix, TripLogEntry, VehicleProfile, haversine_m, point_to_polyline_distance_m,
    project_point, signed_along_track_m,
};
use crate::valhalla::{RouteRequest, RoutingClient, sample_polyline_h3_res9};

const RADAR_CHANNEL_CAPACITY: usize = 64;
const FREE_ROAM_MIN_MOVING_MS: i64 = 30_000;
const STATIONARY_THRESHOLD_MS: i64 = 90_000;
const MAP_MATCH_INTERVAL_MS: i64 = 10_000;
const MAP_MATCH_DIST_M: f64 = 150.0;
const AMBIENT_PUBLISH_INTERVAL_MS: i64 = 15_000;
const STALE_PASSED_BEHIND_M: f64 = -200.0;
const CORRIDOR_ALERT_TTL_S: i64 = 120;
const HAZARD_ALERT_TTL_S: i64 = 180;
const CONDITIONS_ALERT_TTL_S: i64 = 1800;
const RAIN_SOON_MM: f64 = 5.0;
/// Top of the "poor" band; above it India's AQI calls the air "very poor".
const BAD_AIR_PM25: f64 = 120.0;
const POTHOLE_ACCEL_Z_THRESHOLD_G: f64 = 2.2;
const POTHOLE_MIN_SPEED_MPS: f64 = 4.0;
const POTHOLE_REQUIRED_TRIPS: usize = 2;
const REFUEL_DWELL_THRESHOLD_MS: i64 = 180_000; // > 3 minutes inside fuel/ev_charge H3 Res 10 cell
const DEAD_RECKON_MIN_DROPOUT_S: f64 = 3.0;
const DEAD_RECKON_MAX_DROPOUT_S: f64 = 45.0;

pub(crate) enum RadarCommand {
    Fix(TelemetryFix),
    Flush(oneshot::Sender<()>),
}

/// Handle to the asynchronous Lookahead Radar actor (`mpsc::channel(64)`).
#[derive(Clone)]
pub struct RadarHandle {
    tx: mpsc::Sender<RadarCommand>,
}

impl RadarHandle {
    pub(crate) fn spawn<S: EventSink>(ctx: RadarContext<S>) -> Self {
        let (tx, rx) = mpsc::channel(RADAR_CHANNEL_CAPACITY);
        tokio::spawn(run_radar_actor(ctx, rx));
        Self { tx }
    }

    pub(crate) async fn send_fix(&self, fix: TelemetryFix) {
        let _ = self.tx.send(RadarCommand::Fix(fix)).await;
    }

    /// Wait until all previously queued GPS fixes have been processed by the Radar actor.
    pub async fn flush(&self) {
        let (tx, rx) = oneshot::channel();
        if self.tx.send(RadarCommand::Flush(tx)).await.is_ok() {
            let _ = rx.await;
        }
    }
}

pub(crate) struct RadarContext<S: EventSink> {
    pub config: AppConfig,
    pub memory: MemoryStore,
    pub valhalla: RoutingClient,
    pub sink: Arc<S>,
    pub runtime: Arc<RwLock<EngineRuntimeState>>,
    pub traffic: Arc<CachedTrafficService>,
    pub weather_aqi: Arc<CachedWeatherAqiService>,
    pub enrichment: Arc<LazyWebEnrichmentService>,
}

#[derive(Debug, Clone)]
struct TrackedCorridorAlert {
    lat: f64,
    lon: f64,
    expires_at: i64,
}

struct RadarState {
    trip_id: String,
    trip_started_ms: Option<i64>,
    trip_origin: Option<(f64, f64, String)>,
    trip_vehicle: VehicleProfile,
    trip_distance_km: f64,
    trip_predicted_s: Option<f64>,
    trip_h3_path: Vec<String>,
    trip_h3_set: HashSet<String>,
    moving_since_ms: Option<i64>,
    low_speed_since_ms: Option<i64>,
    last_fix: Option<TelemetryFix>,
    last_map_match_ms: i64,
    dist_since_map_match_m: f64,
    last_ambient_publish_ms: i64,
    emitted_alert_ids: HashSet<String>,
    tracked_corridor_alerts: HashMap<String, TrackedCorridorAlert>,
    inferred_polyline: Vec<(f64, f64)>,
    /// Distinct trip IDs that observed an IMU Z-axis spike (>2.2g, >4 m/s) per H3 Res 10 cell.
    pothole_trip_hits: HashMap<i64, HashSet<String>>,
    /// Dwell tracking for automatic Fuel / EV odometer reset (>3 min in a fuel/ev_charge Res 10 cell).
    refuel_dwell_cell: Option<i64>,
    refuel_dwell_since_ms: Option<i64>,
    refuel_reset_done: bool,
    /// Active turn-by-turn maneuver index and pending cue alert IDs for the current guided route.
    current_maneuver_idx: usize,
    active_nav_cues: HashMap<String, usize>,
    active_stop_cues: HashMap<String, usize>,
    passed_stop_orders: HashSet<usize>,
    last_guided_polyline: String,
    /// Windowed projection hint & off-route detection state for active guided route.
    last_projected_idx: Option<usize>,
    off_route_streak: u8,
    off_route_alert_active: Option<String>,
    /// Last TomTom traffic report timestamp that already triggered baseline+detour Valhalla checks.
    last_traffic_detour_report_ts: i64,
}

impl RadarState {
    fn new(default_vehicle: VehicleProfile) -> Self {
        Self {
            trip_id: Uuid::new_v4().to_string(),
            trip_started_ms: None,
            trip_origin: None,
            trip_vehicle: default_vehicle,
            trip_distance_km: 0.0,
            trip_predicted_s: None,
            trip_h3_path: Vec::new(),
            trip_h3_set: HashSet::new(),
            moving_since_ms: None,
            low_speed_since_ms: None,
            last_fix: None,
            last_map_match_ms: 0,
            dist_since_map_match_m: 0.0,
            last_ambient_publish_ms: 0,
            emitted_alert_ids: HashSet::new(),
            tracked_corridor_alerts: HashMap::new(),
            inferred_polyline: Vec::new(),
            pothole_trip_hits: HashMap::new(),
            refuel_dwell_cell: None,
            refuel_dwell_since_ms: None,
            refuel_reset_done: false,
            current_maneuver_idx: 0,
            active_nav_cues: HashMap::new(),
            active_stop_cues: HashMap::new(),
            passed_stop_orders: HashSet::new(),
            last_guided_polyline: String::new(),
            last_projected_idx: None,
            off_route_streak: 0,
            off_route_alert_active: None,
            last_traffic_detour_report_ts: 0,
        }
    }
}

async fn run_radar_actor<S: EventSink>(ctx: RadarContext<S>, mut rx: mpsc::Receiver<RadarCommand>) {
    let mut state = RadarState::new(ctx.config.runtime.default_vehicle);
    while let Some(cmd) = rx.recv().await {
        match cmd {
            RadarCommand::Fix(fix) => {
                process_fix(&ctx, &mut state, fix).await;
            }
            RadarCommand::Flush(ack) => {
                let _ = ack.send(());
            }
        }
    }
}

async fn process_fix<S: EventSink>(
    ctx: &RadarContext<S>,
    state: &mut RadarState,
    fix: TelemetryFix,
) {
    let fix_ts_s = fix.ts_unix_ms / 1000;
    let local_dt = DateTime::from_timestamp_millis(fix.ts_unix_ms)
        .map(|dt| dt.with_timezone(&Local).naive_local())
        .unwrap_or_else(|| Local::now().naive_local());

    let step_m = state
        .last_fix
        .as_ref()
        .map(|prev| haversine_m(prev.lat, prev.lon, fix.lat, fix.lon))
        .unwrap_or(0.0);
    state.dist_since_map_match_m += step_m;

    // Another engine on the same database may have changed watches or geofences.
    let rules_version = ctx.memory.rules_version();
    if let Ok(mut rt) = ctx.runtime.write()
        && rt.rules_seen != rules_version
    {
        rt.cached_watches = None;
        rt.cached_geofences = None;
        rt.rules_seen = rules_version;
    }

    let (prev_motion, vehicle, guided_route) = ctx
        .runtime
        .read()
        .map(|rt| {
            (
                rt.ambient.motion_state,
                fix.vehicle_hint.unwrap_or(rt.ambient.vehicle),
                rt.active_guided_route.clone(),
            )
        })
        .unwrap_or((MotionState::Stationary, ctx.config.runtime.default_vehicle, None));

    // 1. Update motion state machine & trip accumulator.
    let mut motion_transitioned = false;
    let mut new_motion = prev_motion;

    if fix.speed_mps > 2.0 {
        state.low_speed_since_ms = None;
        if state.moving_since_ms.is_none() {
            state.moving_since_ms = Some(fix.ts_unix_ms);
        }
        if state.trip_started_ms.is_none() {
            let origin_label = ctx
                .memory
                .nearest_locality_and_landmark(fix.lat, fix.lon)
                .await
                .ok()
                .and_then(|(loc, lm)| lm.or(loc))
                .unwrap_or_else(|| format!("{:.4},{:.4}", fix.lat, fix.lon));
            state.trip_id = Uuid::new_v4().to_string();
            state.trip_started_ms = Some(fix.ts_unix_ms);
            state.trip_origin = Some((fix.lat, fix.lon, origin_label));
            state.trip_vehicle = vehicle;
            state.trip_distance_km = 0.0;
            state.trip_predicted_s = guided_route.as_ref().map(|r| r.duration_min * 60.0);
            state.trip_h3_path.clear();
            state.trip_h3_set.clear();
            state.emitted_alert_ids.clear();
            state.inferred_polyline.clear();
        }
        if state.trip_predicted_s.is_none()
            && let Some(ref r) = guided_route
        {
            state.trip_predicted_s = Some(r.duration_min * 60.0);
        }
        state.trip_distance_km += step_m / 1000.0;
        record_live_h3_cell(state, fix.lat, fix.lon);

        if guided_route.is_some() {
            new_motion = MotionState::MovingGuided;
        } else if let Some(since) = state.moving_since_ms
            && (fix.ts_unix_ms - since) >= FREE_ROAM_MIN_MOVING_MS
        {
            new_motion = MotionState::MovingFreeRoam;
        } else if prev_motion == MotionState::Stationary {
            // Stay stationary until sustained movement > 30s unless already guided.
            new_motion = MotionState::Stationary;
        }
    } else if fix.speed_mps < 1.0 {
        state.moving_since_ms = None;
        if state.low_speed_since_ms.is_none() {
            state.low_speed_since_ms = Some(fix.ts_unix_ms);
        }
        if let Some(low_since) = state.low_speed_since_ms
            && (fix.ts_unix_ms - low_since) > STATIONARY_THRESHOLD_MS
            && (prev_motion != MotionState::Stationary || state.trip_started_ms.is_some())
        {
            new_motion = MotionState::Stationary;
            motion_transitioned = true;
            close_active_trip(ctx, state, &fix, &guided_route).await;
        }
    } else {
        state.low_speed_since_ms = None;
        if state.trip_started_ms.is_some() {
            state.trip_distance_km += step_m / 1000.0;
            record_live_h3_cell(state, fix.lat, fix.lon);
        }
        if guided_route.is_some() {
            new_motion = MotionState::MovingGuided;
        }
    }

    // 1b. Accumulate Fuel/EV distance on genuine moving segments & detect >3 min dwell inside a fuel/ev_charge cell.
    // Ignore stationary fixes or multi-km relocation jumps (e.g. opening the app in another city) so odometer doesn't spike.
    const MAX_CONTIGUOUS_DRIVE_STEP_M: f64 = 5_000.0;
    if matches!(vehicle, VehicleProfile::TwoWheeler | VehicleProfile::Car)
        && fix.speed_mps >= 1.0
        && step_m > 0.0
        && step_m <= MAX_CONTIGUOUS_DRIVE_STEP_M
        && let Ok(mut rt) = ctx.runtime.write()
    {
        rt.distance_since_refuel_km += step_m / 1000.0;
    }
    check_refuel_dwell_reset(ctx, state, &fix, vehicle).await;

    // 1c. Passive 2-trip IMU Z-axis pothole auto-mapping (accel_z_peak_g > 2.2, speed_mps > 4.0).
    check_passive_pothole_spike(ctx, state, &fix).await;

    if new_motion != prev_motion {
        motion_transitioned = true;
    }

    // 2. Throttled Valhalla map-matching (/trace_attributes) + Tier 2 offline EWMA speed learning.
    let should_map_match = new_motion != MotionState::Stationary
        && (state.last_map_match_ms == 0
            || (fix.ts_unix_ms - state.last_map_match_ms) >= MAP_MATCH_INTERVAL_MS
            || state.dist_since_map_match_m >= MAP_MATCH_DIST_M);

    if should_map_match {
        let recent_points: Vec<(f64, f64)> = ctx
            .runtime
            .read()
            .map(|rt| {
                rt.breadcrumbs
                    .iter()
                    .rev()
                    .take(5)
                    .map(|f| (f.lat, f.lon))
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect()
            })
            .unwrap_or_else(|_| vec![(fix.lat, fix.lon)]);

        if !recent_points.is_empty()
            && let Ok(matched) = ctx.valhalla.trace_attributes(&recent_points, vehicle).await
        {
            state.last_map_match_ms = fix.ts_unix_ms;
            state.dist_since_map_match_m = 0.0;

            if let Ok(mut rt) = ctx.runtime.write()
                && matched.road_name.is_some()
            {
                rt.ambient.current_road = matched.road_name.clone();
            }

            let speed_kph = fix.speed_mps.max(0.0) * 3.6;
            if let Some(way_id) = matched.way_id
                && speed_kph >= 3.0
            {
                let day_of_week = local_dt.weekday().num_days_from_monday() as i64;
                let slot_5min = ((local_dt.hour() * 60 + local_dt.minute()) / 5) as i64;
                let _ = ctx
                    .memory
                    .update_edge_speed_ewma(way_id, day_of_week, slot_5min, speed_kph)
                    .await;
            }
        }
    }

    // 3. Tier 3 Weather rain-hazard polling (cached 15 min per H3 Res 6 cell).
    let mut rain_flipped = false;
    if let Some(rain_active) = ctx.weather_aqi.is_rain_hazard(fix.lat, fix.lon).await
        && let Ok(mut rt) = ctx.runtime.write()
        && rt.rain_hazard_manual_override.is_none()
        && rt.rain_hazard_active != rain_active
    {
        rt.rain_hazard_active = rain_active;
        rt.ambient.rain_hazard_active = rain_active;
        rain_flipped = true;
    }

    if guided_route.is_some() || new_motion != MotionState::Stationary {
        warn_about_conditions(ctx, state, &fix, vehicle, fix_ts_s).await;
    }

    // Update motion state & ambient fields in shared runtime state.
    let speed_kph = fix.speed_mps.max(0.0) * 3.6;
    let current_rain_hazard = if let Ok(mut rt) = ctx.runtime.write() {
        rt.ambient.motion_state = new_motion;
        rt.ambient.vehicle = vehicle;
        rt.ambient.speed_kph = speed_kph;
        rt.ambient.heading_deg = fix.heading_deg.rem_euclid(360.0);
        rt.ambient.hands_free_recommended = speed_kph > 15.0;
        rt.ambient.updated_at = fix_ts_s;
        rt.rain_hazard_active
    } else {
        false
    };

    // 3b. Speed-adaptive Turn-by-Turn & Scheduled-Stop Arrival Guidance whenever an active guided route exists.
    if let Some(ref route) = guided_route {
        if state.last_guided_polyline != route.encoded_polyline6 {
            for (old_id, _) in state.active_nav_cues.drain() {
                ctx.sink.withdraw_alert(&old_id, "route_updated").await;
            }
            for (old_id, _) in state.active_stop_cues.drain() {
                ctx.sink.withdraw_alert(&old_id, "route_updated").await;
            }
            if let Some(old_off_route) = state.off_route_alert_active.take() {
                if let Ok(mut rt) = ctx.runtime.write() {
                    rt.pending_alerts.remove(&old_off_route);
                }
                ctx.sink.withdraw_alert(&old_off_route, "route_updated").await;
            }
            state.current_maneuver_idx = 0;
            state.passed_stop_orders.clear();
            state.last_projected_idx = None;
            state.off_route_streak = 0;
            state.last_traffic_detour_report_ts = 0;
            state.last_guided_polyline = route.encoded_polyline6.clone();
        }
        evaluate_turn_by_turn(
            &ctx.sink,
            &ctx.runtime,
            &state.trip_id,
            &mut state.emitted_alert_ids,
            &mut state.active_nav_cues,
            &mut state.current_maneuver_idx,
            &mut state.active_stop_cues,
            &mut state.passed_stop_orders,
            &mut state.last_projected_idx,
            &mut state.off_route_streak,
            &mut state.off_route_alert_active,
            ctx.config.radar.off_route_threshold_m,
            ctx.config.radar.off_route_consecutive_ticks,
            &fix,
            route,
            vehicle,
            current_rain_hazard,
            fix_ts_s,
        )
        .await;
    }

    // 4. Silent Ambient Context Publish every 15 s while moving OR immediately on transitions/rain flip.
    let should_publish_ambient = motion_transitioned
        || rain_flipped
        || (new_motion != MotionState::Stationary
            && (state.last_ambient_publish_ms == 0
                || (fix.ts_unix_ms - state.last_ambient_publish_ms) >= AMBIENT_PUBLISH_INTERVAL_MS));

    if should_publish_ambient {
        let cell_key = lat_lon_to_h3_i64(fix.lat, fix.lon).ok().map(|(_, r10)| r10);
        let cached_loc = cell_key.and_then(|key| {
            ctx.runtime
                .read()
                .ok()
                .and_then(|rt| rt.locality_cache.get(&key).cloned())
        });
        let (locality, landmark) = if let Some(pair) = cached_loc {
            pair
        } else {
            let pair = ctx
                .memory
                .nearest_locality_and_landmark(fix.lat, fix.lon)
                .await
                .unwrap_or((None, None));
            if let Some(key) = cell_key
                && let Ok(mut rt) = ctx.runtime.write()
            {
                if rt.locality_cache.len() >= 128 {
                    rt.locality_cache.clear();
                }
                rt.locality_cache.insert(key, pair.clone());
            }
            pair
        };
        let snapshot = {
            if let Ok(mut rt) = ctx.runtime.write() {
                rt.ambient.locality = locality;
                rt.ambient.nearest_landmark = landmark;
                rt.ambient.clone()
            } else {
                Default::default()
            }
        };
        state.last_ambient_publish_ms = fix.ts_unix_ms;
        ctx.sink.publish_ambient(snapshot).await;
    }

    // 5. Automatic Stale Alert Withdrawal (signed along-track < -200 m or expired).
    withdraw_stale_corridor_alerts(ctx, state, &fix, fix_ts_s).await;

    // 6. Moving-only intelligence: habit inference, lookahead corridor, watches, live traffic.
    if new_motion != MotionState::Stationary {
        let has_inferred = ctx
            .runtime
            .read()
            .map(|rt| rt.inferred_destination.is_some())
            .unwrap_or(false);

        if new_motion == MotionState::MovingFreeRoam
            && guided_route.is_none()
            && !has_inferred
            && state.trip_h3_path.len() >= 4
        {
            attempt_habit_destination_inference(ctx, state, &fix, vehicle, fix_ts_s).await;
        }

        // Refresh guided/inferred polyline for lookahead & traffic polling.
        let active_polyline: Option<Vec<(f64, f64)>> = guided_route
            .as_ref()
            .map(|r| r.polyline.clone())
            .or_else(|| {
                if !state.inferred_polyline.is_empty() {
                    Some(state.inferred_polyline.clone())
                } else {
                    None
                }
            });

        // Tier 1 corridor-only traffic polling when enabled.
        if ctx.traffic.is_enabled()
            && let Some(ref poly) = active_polyline
        {
            poll_corridor_traffic(ctx, state, &fix, poly, vehicle, fix_ts_s).await;
        }

        // Lookahead watch intersection & CORRIDOR_MATCH emission.
        let projected_hint = if guided_route.is_some() {
            state.last_projected_idx
        } else {
            None
        };
        evaluate_corridor_watches(
            ctx,
            state,
            &fix,
            active_polyline.as_deref(),
            projected_hint,
            local_dt,
            fix_ts_s,
        )
        .await;

        // Dynamic ETA geofence automations (approval-gated GEOFENCE_ACTION alerts).
        evaluate_geofences(
            &ctx.memory,
            &ctx.valhalla,
            &ctx.sink,
            &ctx.runtime,
            &state.trip_id,
            &mut state.emitted_alert_ids,
            &fix,
            vehicle,
            fix_ts_s,
        )
        .await;
    }

    state.last_fix = Some(fix);
}

/// Speaks up once per trip about heavy rain now, rain on the way, and bad air for open vehicles.
async fn warn_about_conditions<S: EventSink>(
    ctx: &RadarContext<S>,
    state: &mut RadarState,
    fix: &TelemetryFix,
    vehicle: VehicleProfile,
    fix_ts_s: i64,
) {
    let (weather, air) = tokio::join!(
        ctx.weather_aqi.get_weather(fix.lat, fix.lon),
        ctx.weather_aqi.get_aqi(fix.lat, fix.lon)
    );
    let heavy = ctx.config.feeds.rain_flood_threshold_mm_hr;
    let mut warnings: Vec<(&str, &str, String)> = Vec::new();
    if let Some(w) = weather {
        let now = w.rain_mm_hr.max(w.precipitation_mm_hr);
        let soon = w.rain_next_3h_mm.unwrap_or(0.0);
        if now >= heavy {
            warnings.push(("rain_now", "Heavy rain", format!("Heavy rain here now ({now:.0} mm per hour).")));
        } else if soon >= RAIN_SOON_MM {
            warnings.push((
                "rain_soon",
                "Rain expected",
                format!("About {soon:.0} mm of rain expected in the next 3 hours."),
            ));
        }
    }
    if let Some(a) = air
        && vehicle != VehicleProfile::Car
        && a.pm2_5 > BAD_AIR_PM25
    {
        warnings.push((
            "bad_air",
            "Bad air",
            format!("Air quality is {} (PM2.5 {:.0}). Consider a mask.", pm25_level(a.pm2_5), a.pm2_5),
        ));
    }
    for (subject, title, text) in warnings {
        let alert_id = deterministic_alert_id(
            &state.trip_id,
            AlertEventType::HazardAlert.as_str(),
            subject,
            "conditions",
        );
        if !state.emitted_alert_ids.insert(alert_id.clone()) {
            continue;
        }
        ctx.sink
            .emit_alert(SpatialAlert {
                alert_id,
                event: AlertEventType::HazardAlert,
                urgency: AlertUrgency::TimelyWindow,
                requires_action: false,
                subject_id: subject.to_string(),
                title: title.to_string(),
                summary: text.clone(),
                spoken_brief: text,
                created_at: fix_ts_s,
                expires_at: fix_ts_s + CONDITIONS_ALERT_TTL_S,
                payload: json!({ "lat": fix.lat, "lon": fix.lon }),
            })
            .await;
    }
}

async fn check_passive_pothole_spike<S: EventSink>(
    ctx: &RadarContext<S>,
    state: &mut RadarState,
    fix: &TelemetryFix,
) {
    let Some(imu) = fix.imu else {
        return;
    };
    if !imu.accel_z_peak_g.is_finite()
        || imu.accel_z_peak_g <= POTHOLE_ACCEL_Z_THRESHOLD_G
        || fix.speed_mps <= POTHOLE_MIN_SPEED_MPS
    {
        return;
    }

    let Ok((h3_res9, h3_res10)) = lat_lon_to_h3_i64(fix.lat, fix.lon) else {
        return;
    };

    let trips = state.pothole_trip_hits.entry(h3_res10).or_default();
    let inserted = trips.insert(state.trip_id.clone());
    if inserted && trips.len() >= POTHOLE_REQUIRED_TRIPS {
        let _ = ctx
            .memory
            .upsert_auto_pothole(fix.lat, fix.lon, h3_res9, h3_res10)
            .await;
        info!(
            h3_res10 = format_args!("{:x}", h3_res10 as u64),
            trips = trips.len(),
            "auto-mapped severe pothole to private_overlay"
        );
    }
}

async fn check_refuel_dwell_reset<S: EventSink>(
    ctx: &RadarContext<S>,
    state: &mut RadarState,
    fix: &TelemetryFix,
    vehicle: VehicleProfile,
) {
    if !matches!(vehicle, VehicleProfile::TwoWheeler | VehicleProfile::Car) {
        return;
    }
    if fix.speed_mps >= 1.5 {
        state.refuel_dwell_cell = None;
        state.refuel_dwell_since_ms = None;
        state.refuel_reset_done = false;
        return;
    }
    let Ok((_, h3_res10)) = lat_lon_to_h3_i64(fix.lat, fix.lon) else {
        return;
    };

    if state.refuel_dwell_cell != Some(h3_res10) {
        state.refuel_dwell_cell = Some(h3_res10);
        state.refuel_dwell_since_ms = Some(fix.ts_unix_ms);
        state.refuel_reset_done = false;
        return;
    }

    if !state.refuel_reset_done
        && let Some(since_ms) = state.refuel_dwell_since_ms
        && (fix.ts_unix_ms - since_ms) > REFUEL_DWELL_THRESHOLD_MS
        && ctx
            .memory
            .has_poi_in_h3_res10(h3_res10, &["fuel", "ev_charge"])
            .await
            .unwrap_or(false)
    {
        if let Ok(mut rt) = ctx.runtime.write() {
            rt.distance_since_refuel_km = 0.0;
        }
        state.refuel_reset_done = true;
        info!(
            h3_res10 = format_args!("{:x}", h3_res10 as u64),
            "reset cumulative fuel/EV distance after >3 min station dwell"
        );
    }
}

fn record_live_h3_cell(state: &mut RadarState, lat: f64, lon: f64) {
    if let Ok(ll) = LatLng::new(lat, lon) {
        let cell_str = ll.to_cell(Resolution::Nine).to_string();
        if state.trip_h3_set.insert(cell_str.clone()) {
            state.trip_h3_path.push(cell_str);
        }
    }
}

async fn close_active_trip<S: EventSink>(
    ctx: &RadarContext<S>,
    state: &mut RadarState,
    fix: &TelemetryFix,
    guided_route: &Option<ActiveGuidedRoute>,
) {
    let Some(started_ms) = state.trip_started_ms.take() else {
        return;
    };
    let Some((origin_lat, origin_lon, origin_label)) = state.trip_origin.take() else {
        return;
    };

    let inferred_label = ctx
        .runtime
        .read()
        .ok()
        .and_then(|rt| rt.inferred_destination.as_ref().map(|d| d.label.clone()));

    let dest_label = guided_route
        .as_ref()
        .map(|r| r.destination_label.clone())
        .or(inferred_label);

    let dest_label = match dest_label {
        Some(lbl) => lbl,
        None => ctx
            .memory
            .nearest_locality_and_landmark(fix.lat, fix.lon)
            .await
            .ok()
            .and_then(|(loc, lm)| lm.or(loc))
            .unwrap_or_else(|| format!("{:.4},{:.4}", fix.lat, fix.lon)),
    };

    let started_s = started_ms / 1000;
    let ended_s = fix.ts_unix_ms / 1000;
    let duration_s = ((ended_s - started_s).max(1)) as f64;
    let distance_km = state
        .trip_distance_km
        .max(haversine_m(origin_lat, origin_lon, fix.lat, fix.lon) / 1000.0);

    // 1. Commit compressed H3 trail to `habit_trips`.
    if state.trip_h3_path.len() >= 2
        && let (Ok(origin_h3_8), Ok(dest_h3_8)) = (
            lat_lon_to_h3_res8_i64(origin_lat, origin_lon),
            lat_lon_to_h3_res8_i64(fix.lat, fix.lon),
        )
    {
        let start_dt = DateTime::from_timestamp_millis(started_ms)
            .map(|dt| dt.with_timezone(&Local).naive_local())
            .unwrap_or_else(|| Local::now().naive_local());
        let weekday_bit = 1_i64 << start_dt.weekday().num_days_from_monday();
        let time_bucket = ((start_dt.hour() * 60 + start_dt.minute()) / 30) as i64;
        let _ = ctx
            .memory
            .upsert_habit_trip(HabitTrip {
                trip_id: state.trip_id.clone(),
                origin_h3_8,
                dest_h3_8,
                dest_label: dest_label.clone(),
                weekday_mask: weekday_bit,
                time_bucket,
                h3_res9_path: state.trip_h3_path.clone(),
                trip_count: 1,
                last_seen_at: ended_s,
            })
            .await;
    }

    // 2. Write compact summary row to `trip_log`.
    let _ = ctx
        .memory
        .insert_trip_log(TripLogEntry {
            trip_id: state.trip_id.clone(),
            vehicle: state.trip_vehicle.as_str().to_string(),
            origin_label,
            dest_label: dest_label.clone(),
            origin_lat,
            origin_lon,
            dest_lat: fix.lat,
            dest_lon: fix.lon,
            started_at: started_s,
            ended_at: ended_s,
            duration_s,
            distance_km: (distance_km * 100.0).round() / 100.0,
        })
        .await;

    // 3. Auto-upsert `"last_parked"` in `private_overlay` when ending a two_wheeler or car trip.
    if matches!(
        state.trip_vehicle,
        VehicleProfile::TwoWheeler | VehicleProfile::Car
    ) {
        let note = format!(
            "Auto-parked {} near {}",
            state.trip_vehicle.as_str(),
            dest_label
        );
        let _ = ctx
            .memory
            .upsert_last_parked(fix.lat, fix.lon, &note)
            .await;
    }

    // 3b. Shadow-Route Regret Audit: log actual_s / predicted_s per (vehicle, corridor_hash).
    if let Some(predicted_s) = state.trip_predicted_s.take()
        && predicted_s > 10.0
    {
        let chash = corridor_hash(origin_lat, origin_lon, fix.lat, fix.lon);
        let _ = ctx
            .memory
            .insert_regret(
                &state.trip_id,
                state.trip_vehicle.as_str(),
                predicted_s,
                duration_s,
                &chash,
                ended_s,
            )
            .await;
    }

    // 4. Reset active route / inferred destination & trip accumulators.
    if let Ok(mut rt) = ctx.runtime.write() {
        rt.active_guided_route = None;
        rt.inferred_destination = None;
        rt.ambient.destination_label = None;
        rt.ambient.inferred_destination = false;
        rt.ambient.eta_min = None;
        rt.ambient.next_turn = None;
        rt.ambient.next_stop = None;
    }
    state.trip_distance_km = 0.0;
    state.trip_predicted_s = None;
    state.trip_h3_path.clear();
    state.trip_h3_set.clear();
    state.inferred_polyline.clear();
    state.emitted_alert_ids.clear();
    state.active_nav_cues.clear();
    state.active_stop_cues.clear();
    state.passed_stop_orders.clear();
    state.current_maneuver_idx = 0;
    state.last_guided_polyline.clear();
    state.last_projected_idx = None;
    state.off_route_streak = 0;
    if let Some(old_off_route) = state.off_route_alert_active.take() {
        if let Ok(mut rt) = ctx.runtime.write() {
            rt.pending_alerts.remove(&old_off_route);
        }
        ctx.sink.withdraw_alert(&old_off_route, "trip_closed").await;
    }
    state.last_traffic_detour_report_ts = 0;
    state.trip_id = Uuid::new_v4().to_string();
    info!(dest = %dest_label, "closed trip on transition to STATIONARY");
}

async fn attempt_habit_destination_inference<S: EventSink>(
    ctx: &RadarContext<S>,
    state: &mut RadarState,
    fix: &TelemetryFix,
    vehicle: VehicleProfile,
    fix_ts_s: i64,
) {
    let Some((origin_lat, origin_lon, _)) = state.trip_origin else {
        return;
    };
    let Some(started_ms) = state.trip_started_ms else {
        return;
    };
    let Ok(origin_h3_8) = lat_lon_to_h3_res8_i64(origin_lat, origin_lon) else {
        return;
    };

    let start_dt = DateTime::from_timestamp_millis(started_ms)
        .map(|dt| dt.with_timezone(&Local).naive_local())
        .unwrap_or_else(|| Local::now().naive_local());
    let weekday_bit = 1_i64 << start_dt.weekday().num_days_from_monday();
    let time_bucket = ((start_dt.hour() * 60 + start_dt.minute()) / 30) as i64;

    let Ok(candidates) = ctx
        .memory
        .query_habit_trips(origin_h3_8, time_bucket, weekday_bit)
        .await
    else {
        return;
    };

    let threshold = ctx.config.radar.habit_confidence_threshold;
    let Some((best_trip, overlap, confidence)) =
        infer_habit_destination(&state.trip_h3_path, &candidates, threshold)
    else {
        return;
    };

    // Resolve destination coordinates: prefer Private Overlay label if saved, else H3 Res 8 centroid.
    let (dest_lat, dest_lon) = if let Ok(Some(ov)) =
        ctx.memory.find_overlay_by_label(&best_trip.dest_label).await
        && let (Some(lat), Some(lon)) = (ov.lat, ov.lon)
    {
        (lat, lon)
    } else if let Ok(cell) = i64_to_cell(best_trip.dest_h3_8) {
        let ll = LatLng::from(cell);
        (ll.lat(), ll.lng())
    } else {
        return;
    };

    // Project a silent Valhalla corridor to the inferred destination.
    let mut eta_min = None;
    if let Ok(opts) = ctx
        .valhalla
        .route(&RouteRequest {
            waypoints: vec![
                RouteWaypoint::break_pt(fix.lat, fix.lon),
                RouteWaypoint::break_pt(dest_lat, dest_lon),
            ],
            vehicle,
            alternates: 0,
            exclude_locations: Vec::new(),
            exclude_polygons: Vec::new(),
            after_sunset: false,
            route_prefs: Vec::new(),
        })
        .await
        && let Some(first) = opts.into_iter().next()
    {
        state.inferred_polyline = first.points;
        if state.trip_predicted_s.is_none() {
            state.trip_predicted_s = Some(first.duration_s);
        }
        eta_min = Some((first.duration_s / 60.0 * 10.0).round() / 10.0);
    }

    if let Ok(mut rt) = ctx.runtime.write() {
        rt.inferred_destination = Some(InferredDestination {
            label: best_trip.dest_label.clone(),
            lat: dest_lat,
            lon: dest_lon,
            confidence,
        });
        rt.ambient.destination_label = Some(best_trip.dest_label.clone());
        rt.ambient.inferred_destination = true;
        rt.ambient.eta_min = eta_min;
    }

    let alert_id = deterministic_alert_id(
        &state.trip_id,
        AlertEventType::TripInferred.as_str(),
        "habit",
        &best_trip.dest_label,
    );
    if state.emitted_alert_ids.insert(alert_id.clone()) {
        let alert = SpatialAlert {
            alert_id,
            event: AlertEventType::TripInferred,
            urgency: AlertUrgency::SilentLog,
            requires_action: false,
            subject_id: "habit".to_string(),
            title: format!("Heading to {}", best_trip.dest_label),
            summary: format!(
                "Inferred routine destination '{}' ({:.0}% confidence, {:.0}% prefix overlap).",
                best_trip.dest_label,
                confidence * 100.0,
                overlap * 100.0
            ),
            spoken_brief: format!("Heading toward {}.", best_trip.dest_label),
            created_at: fix_ts_s,
            expires_at: fix_ts_s + 600,
            payload: json!({
                "destination_label": best_trip.dest_label,
                "lat": dest_lat,
                "lon": dest_lon,
                "confidence": confidence,
                "overlap": overlap,
                "eta_min": eta_min
            }),
        };
        ctx.sink.emit_alert(alert).await;
    }
}

/// Pure Bayesian posterior habit destination inference (Doc 04 §2.2):
/// `O_i = |P_live ∩ P_hist,i| / |P_live|`
/// `posterior_i = (O_i * count_i) / Σ(O_j * count_j)`
/// `confidence_i = O_i * posterior_i`
/// Locks only when `O_i >= threshold` AND `confidence_i >= threshold`.
pub fn infer_habit_destination(
    live_h3_path: &[String],
    candidates: &[HabitTrip],
    threshold: f64,
) -> Option<(HabitTrip, f64, f64)> {
    if live_h3_path.is_empty() || candidates.is_empty() {
        return None;
    }
    let live_set: HashSet<&str> = live_h3_path.iter().map(String::as_str).collect();
    let live_len = live_set.len() as f64;
    if live_len <= 0.0 {
        return None;
    }

    let mut scored: Vec<(&HabitTrip, f64, f64)> = Vec::with_capacity(candidates.len());
    let mut weight_sum = 0.0;

    for trip in candidates {
        let hist_set: HashSet<&str> = trip.h3_res9_path.iter().map(String::as_str).collect();
        let intersection = live_set.intersection(&hist_set).count() as f64;
        let overlap = intersection / live_len;
        let weight = overlap * (trip.trip_count.max(1) as f64);
        weight_sum += weight;
        scored.push((trip, overlap, weight));
    }

    if weight_sum <= 1e-9 {
        return None;
    }

    let mut best: Option<(&HabitTrip, f64, f64)> = None;
    for (trip, overlap, weight) in scored {
        let posterior = weight / weight_sum;
        let confidence = overlap * posterior;
        if best.is_none_or(|(_, _, bconf)| confidence > bconf) {
            best = Some((trip, overlap, confidence));
        }
    }

    best.and_then(|(trip, overlap, confidence)| {
        if overlap >= threshold && confidence >= threshold {
            Some((trip.clone(), overlap, confidence))
        } else {
            None
        }
    })
}

async fn withdraw_stale_corridor_alerts<S: EventSink>(
    ctx: &RadarContext<S>,
    state: &mut RadarState,
    fix: &TelemetryFix,
    fix_ts_s: i64,
) {
    let mut to_remove: Vec<(String, Option<&'static str>)> = Vec::new();
    let heading = fix.heading_deg.rem_euclid(360.0);

    for (id, tracked) in &state.tracked_corridor_alerts {
        let still_pending = ctx
            .runtime
            .read()
            .map(|rt| rt.pending_alerts.contains_key(id))
            .unwrap_or(false);
        if !still_pending {
            to_remove.push((id.clone(), None));
            continue;
        }

        let along_m = signed_along_track_m(fix.lat, fix.lon, heading, tracked.lat, tracked.lon);
        if along_m < STALE_PASSED_BEHIND_M {
            to_remove.push((id.clone(), Some("passed_poi")));
        } else if fix_ts_s >= tracked.expires_at {
            to_remove.push((id.clone(), Some("expired")));
        }
    }

    for (id, reason_opt) in to_remove {
        state.tracked_corridor_alerts.remove(&id);
        if let Some(reason) = reason_opt {
            if let Ok(mut rt) = ctx.runtime.write() {
                rt.pending_alerts.remove(&id);
            }
            ctx.sink.withdraw_alert(&id, reason).await;
            debug!(alert_id = %id, reason, "withdrew stale corridor alert");
        }
    }
}

async fn evaluate_corridor_watches<S: EventSink>(
    ctx: &RadarContext<S>,
    state: &mut RadarState,
    fix: &TelemetryFix,
    active_polyline: Option<&[(f64, f64)]>,
    projected_hint: Option<usize>,
    local_dt: chrono::NaiveDateTime,
    fix_ts_s: i64,
) {
    // Load non-expired active watches from in-memory cache (invalidated by sync_watch);
    // skip POI lookups completely if none exist.
    let now_s = Utc::now().timestamp();
    let cached = ctx
        .runtime
        .read()
        .ok()
        .and_then(|rt| rt.cached_watches.clone());
    let all_watches = if let Some(list) = cached {
        list
    } else {
        let Ok(loaded) = ctx.memory.list_active_watches(now_s).await else {
            return;
        };
        if let Ok(mut rt) = ctx.runtime.write() {
            rt.cached_watches = Some(loaded.clone());
        }
        loaded
    };
    let watches: Vec<_> = all_watches
        .into_iter()
        .filter(|w| w.expires_at.is_none_or(|exp| exp == 0 || exp > now_s))
        .collect();
    if watches.is_empty() {
        return;
    }

    let heading = fix.heading_deg.rem_euclid(360.0);
    let (lookahead_cells, remaining_poly, max_lookahead_m) = if let Some(poly) = active_polyline {
        let rem = if let Some(idx) = projected_hint
            && idx < poly.len()
        {
            let mut sliced = Vec::with_capacity(poly.len() - idx + 1);
            sliced.push((fix.lat, fix.lon));
            sliced.extend_from_slice(&poly[idx..]);
            sliced
        } else {
            remaining_polyline_from(poly, fix.lat, fix.lon)
        };
        let cells =
            sample_polyline_h3_res9(&rem, Some(ctx.config.radar.corridor_lookahead_m), 100.0, 1);
        (cells, Some(rem), ctx.config.radar.corridor_lookahead_m)
    } else {
        let cells = project_free_roam_cone_h3_res9(
            fix.lat,
            fix.lon,
            heading,
            ctx.config.radar.free_roam_cone_deg,
            ctx.config.radar.free_roam_lookahead_m,
        );
        (cells, None, ctx.config.radar.free_roam_lookahead_m)
    };

    if lookahead_cells.is_empty() {
        return;
    }

    let mut all_categories: HashSet<String> = HashSet::new();
    for w in &watches {
        for c in &w.categories {
            all_categories.insert(c.trim().to_lowercase());
        }
    }
    let cat_vec: Vec<String> = all_categories.into_iter().collect();
    let Ok(pois) = ctx
        .memory
        .query_pois_by_h3_res9(lookahead_cells, cat_vec)
        .await
    else {
        return;
    };
    if pois.is_empty() {
        return;
    }

    let cooldown_s = (ctx.config.radar.poi_cooldown_min * 60) as i64;

    for watch in &watches {
        let watch_cats: HashSet<String> = watch
            .categories
            .iter()
            .map(|c| c.trim().to_lowercase())
            .collect();

        for poi in &pois {
            if !watch_cats.contains(&poi.category.to_lowercase()) {
                continue;
            }

            let along_m = signed_along_track_m(fix.lat, fix.lon, heading, poi.lat, poi.lon);
            if along_m <= 20.0 || along_m > max_lookahead_m {
                continue;
            }

            let detour_m = if let Some(ref rem) = remaining_poly {
                point_to_polyline_distance_m(poi.lat, poi.lon, rem)
            } else {
                let dist_m = haversine_m(fix.lat, fix.lon, poi.lat, poi.lon);
                (dist_m * dist_m - along_m * along_m).max(0.0).sqrt()
            };

            if detour_m > watch.max_detour_m as f64 {
                continue;
            }

            let alert_id = deterministic_alert_id(
                &state.trip_id,
                AlertEventType::CorridorMatch.as_str(),
                &watch.watch_id,
                &poi.osm_id,
            );
            if state.emitted_alert_ids.contains(&alert_id) {
                continue;
            }

            let cooldown_key = (watch.watch_id.clone(), poi.osm_id.clone());
            let in_cooldown = ctx
                .runtime
                .read()
                .ok()
                .and_then(|rt| rt.poi_cooldowns.get(&cooldown_key).copied())
                .is_some_and(|until| fix_ts_s < until);
            if in_cooldown {
                continue;
            }

            // Check web_cache + OSM opening_hours (+ lazy enricher if enabled).
            let open_now = ctx
                .enrichment
                .resolve_open_status(&ctx.memory, poi, local_dt, true)
                .await;
            if open_now == Some(false) {
                continue;
            }

            let dist_ahead_m = along_m.round() as i64;
            let detour_min = (((detour_m * 2.0) / 400.0).max(0.5) * 10.0).round() / 10.0;
            let spoken_brief = format!(
                "{} {} meters ahead, want to stop?",
                poi.name, dist_ahead_m
            );
            let expires_at = fix_ts_s + CORRIDOR_ALERT_TTL_S;

            let alert = SpatialAlert {
                alert_id: alert_id.clone(),
                event: AlertEventType::CorridorMatch,
                urgency: AlertUrgency::TimelyWindow,
                requires_action: true,
                subject_id: watch.watch_id.clone(),
                title: format!("{} Stop Ahead", capitalize_first(&watch.owner_module)),
                summary: format!(
                    "{} is {} m ahead (+{:.1} min detour). Want to stop?",
                    poi.name, dist_ahead_m, detour_min
                ),
                spoken_brief,
                created_at: fix_ts_s,
                expires_at,
                payload: json!({
                    "poi_id": poi.osm_id,
                    "poi_name": poi.name,
                    "category": poi.category,
                    "lat": poi.lat,
                    "lon": poi.lon,
                    "distance_ahead_m": dist_ahead_m,
                    "detour_min": detour_min,
                    "open_now": open_now
                }),
            };

            state.emitted_alert_ids.insert(alert_id.clone());
            state.tracked_corridor_alerts.insert(
                alert_id.clone(),
                TrackedCorridorAlert {
                    lat: poi.lat,
                    lon: poi.lon,
                    expires_at,
                },
            );
            if let Ok(mut rt) = ctx.runtime.write() {
                rt.pending_alerts.insert(alert_id, alert.clone());
                rt.poi_cooldowns.insert(cooldown_key, fix_ts_s + cooldown_s);
            }
            ctx.sink.emit_alert(alert).await;
        }
    }
}

async fn poll_corridor_traffic<S: EventSink>(
    ctx: &RadarContext<S>,
    state: &mut RadarState,
    fix: &TelemetryFix,
    polyline: &[(f64, f64)],
    vehicle: VehicleProfile,
    fix_ts_s: i64,
) {
    let rem = remaining_polyline_from(polyline, fix.lat, fix.lon);
    let Some(bbox) = BoundingBox::from_points(&rem, 0.01) else {
        return;
    };

    // Sample up to 4 points along the next 3 km of corridor.
    let mut samples = Vec::new();
    let step = (rem.len() / 4).max(1);
    for pt in rem.iter().step_by(step).take(4) {
        samples.push(*pt);
    }

    let report = ctx.traffic.get_corridor_status(bbox, &samples).await;
    let mut hazards: Vec<(f64, f64, String)> = Vec::new();
    for c in &report.closures {
        hazards.push((c.lat, c.lon, c.description.clone()));
    }
    for j in &report.severe_jams {
        hazards.push((j.lat, j.lon, j.description.clone()));
    }

    if let Ok(mut rt) = ctx.runtime.write() {
        rt.live_traffic_closures = hazards.clone();
    }

    if hazards.is_empty() {
        return;
    }

    // Avoid firing duplicate Valhalla baseline + detour evaluations when the cached
    // traffic report has not refreshed since the last tick.
    if report.fetched_at > 0 && report.fetched_at == state.last_traffic_detour_report_ts {
        return;
    }
    state.last_traffic_detour_report_ts = report.fetched_at;

    let Some(&(dest_lat, dest_lon)) = rem.last() else {
        return;
    };

    let exclude_pts: Vec<(f64, f64)> = hazards.iter().map(|&(lat, lon, _)| (lat, lon)).collect();
    let baseline_req = RouteRequest {
        waypoints: vec![
            RouteWaypoint::break_pt(fix.lat, fix.lon),
            RouteWaypoint::break_pt(dest_lat, dest_lon),
        ],
        vehicle,
        alternates: 0,
        exclude_locations: Vec::new(),
        exclude_polygons: Vec::new(),
        after_sunset: false,
        route_prefs: Vec::new(),
    };
    let detour_req = RouteRequest {
        waypoints: vec![
            RouteWaypoint::break_pt(fix.lat, fix.lon),
            RouteWaypoint::break_pt(dest_lat, dest_lon),
        ],
        vehicle,
        alternates: 0,
        exclude_locations: exclude_pts,
        exclude_polygons: Vec::new(),
        after_sunset: false,
        route_prefs: Vec::new(),
    };

    let (baseline_res, detour_res) = tokio::join!(
        ctx.valhalla.route(&baseline_req),
        ctx.valhalla.route(&detour_req),
    );
    let baseline = baseline_res.ok().and_then(|v| v.into_iter().next());
    let detour = detour_res.ok().and_then(|v| v.into_iter().next());

    if let (Some(base), Some(alt)) = (baseline, detour) {
        // Estimate jammed baseline time vs alternate; emit HAZARD_ALERT if alternate saves > 5 min.
        let jammed_s = if report.avg_speed_ratio > 0.05 && report.avg_speed_ratio < 0.8 {
            base.duration_s / report.avg_speed_ratio
        } else {
            base.duration_s + 420.0
        };
        let saved_min = (jammed_s - alt.duration_s) / 60.0;
        if saved_min > 5.0 {
            let (hlat, hlon, hdesc) = &hazards[0];
            let alert_id = deterministic_alert_id(
                &state.trip_id,
                AlertEventType::HazardAlert.as_str(),
                "traffic",
                &format!("{hlat:.4},{hlon:.4}"),
            );
            if state.emitted_alert_ids.insert(alert_id.clone()) {
                let alert = SpatialAlert {
                    alert_id: alert_id.clone(),
                    event: AlertEventType::HazardAlert,
                    urgency: AlertUrgency::CriticalInterrupt,
                    requires_action: true,
                    subject_id: "traffic".to_string(),
                    title: "Traffic Hazard Ahead".to_string(),
                    summary: format!(
                        "{hdesc} ahead. Alternate route saves ~{saved_min:.0} min."
                    ),
                    spoken_brief: format!("Traffic closure ahead, reroute saves {saved_min:.0} minutes?"),
                    created_at: fix_ts_s,
                    expires_at: fix_ts_s + HAZARD_ALERT_TTL_S,
                    payload: json!({
                        "lat": hlat,
                        "lon": hlon,
                        "description": hdesc,
                        "saved_min": (saved_min * 10.0).round() / 10.0
                    }),
                };
                if let Ok(mut rt) = ctx.runtime.write() {
                    rt.pending_alerts.insert(alert_id, alert.clone());
                }
                ctx.sink.emit_alert(alert).await;
            }
        }
    }
}

/// Slice a polyline starting from the vertex closest to `(lat, lon)`, prepending `(lat, lon)`.
pub fn remaining_polyline_from(poly: &[(f64, f64)], lat: f64, lon: f64) -> Vec<(f64, f64)> {
    if poly.is_empty() {
        return vec![(lat, lon)];
    }
    let mut best_idx = 0usize;
    let mut best_d = f64::INFINITY;
    for (idx, &(plat, plon)) in poly.iter().enumerate() {
        let d = haversine_m(lat, lon, plat, plon);
        if d < best_d {
            best_d = d;
            best_idx = idx;
        }
    }
    let mut out = Vec::with_capacity(poly.len() - best_idx + 1);
    out.push((lat, lon));
    out.extend_from_slice(&poly[best_idx..]);
    out
}

/// Project a forward cone (`heading_deg ± half_angle_deg`, out to `lookahead_m`) into unique H3 Res 9 cells.
pub fn project_free_roam_cone_h3_res9(
    lat: f64,
    lon: f64,
    heading_deg: f64,
    half_angle_deg: f64,
    lookahead_m: f64,
) -> Vec<i64> {
    let mut cells: HashSet<i64> = HashSet::new();
    let angles = [
        -half_angle_deg,
        -half_angle_deg * 0.5,
        0.0,
        half_angle_deg * 0.5,
        half_angle_deg,
    ];
    let steps = ((lookahead_m / 100.0).ceil() as usize).max(1);

    for &offset in &angles {
        let ray_heading = (heading_deg + offset).rem_euclid(360.0);
        for s in 1..=steps {
            let dist = (s as f64 * 100.0).min(lookahead_m);
            let (plat, plon) = project_point(lat, lon, ray_heading, dist);
            if let Ok(ll) = LatLng::new(plat, plon) {
                let cell: CellIndex = ll.to_cell(Resolution::Nine);
                cells.insert(cell_to_i64(cell));
                if offset == 0.0 {
                    for n in cell.grid_disk::<Vec<_>>(1) {
                        cells.insert(cell_to_i64(n));
                    }
                }
            }
        }
    }
    cells.into_iter().collect()
}

fn capitalize_first(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
        None => "Corridor".to_string(),
    }
}

/// GNSS + IMU dead-reckoning projector for 3–45 second tunnel/flyover GPS dropouts.
///
/// Advances forward along `active_polyline` when available, or projects along `heading + gyro_z * dt`
/// in free roam. Returns `None` outside the 3–45 s dropout window or when stationary (`< 1.5 m/s`).
pub fn project_dead_reckoning_fix(
    last_fix: &TelemetryFix,
    now_unix_ms: i64,
    active_polyline: Option<&[(f64, f64)]>,
) -> Option<TelemetryFix> {
    let dt_s = (now_unix_ms - last_fix.ts_unix_ms) as f64 / 1000.0;
    if !(DEAD_RECKON_MIN_DROPOUT_S..=DEAD_RECKON_MAX_DROPOUT_S).contains(&dt_s) {
        return None;
    }
    if !last_fix.speed_mps.is_finite() || last_fix.speed_mps < 1.5 {
        return None;
    }

    let dist_m = last_fix.speed_mps * dt_s;
    let gyro_delta = last_fix
        .imu
        .filter(|i| i.gyro_z_dps.is_finite())
        .map(|i| i.gyro_z_dps * dt_s)
        .unwrap_or(0.0);
    let imu_heading = (last_fix.heading_deg + gyro_delta).rem_euclid(360.0);

    let (proj_lat, proj_lon, proj_heading) = if let Some(poly) = active_polyline
        && poly.len() >= 2
    {
        advance_along_polyline(poly, last_fix.lat, last_fix.lon, dist_m, imu_heading)
    } else {
        let (lat, lon) = project_point(last_fix.lat, last_fix.lon, imu_heading, dist_m);
        (lat, lon, imu_heading)
    };

    Some(TelemetryFix {
        device_id: last_fix.device_id.clone(),
        ts_unix_ms: now_unix_ms,
        lat: proj_lat,
        lon: proj_lon,
        accuracy_m: (last_fix.accuracy_m + dt_s * 1.2).min(60.0),
        speed_mps: last_fix.speed_mps,
        heading_deg: proj_heading,
        vehicle_hint: last_fix.vehicle_hint,
        imu: last_fix.imu,
    })
}

fn advance_along_polyline(
    poly: &[(f64, f64)],
    start_lat: f64,
    start_lon: f64,
    advance_m: f64,
    fallback_heading: f64,
) -> (f64, f64, f64) {
    let rem = remaining_polyline_from(poly, start_lat, start_lon);
    let mut left_m = advance_m.max(0.0);
    let mut last_heading = fallback_heading;

    for seg in rem.windows(2) {
        let (lat1, lon1) = seg[0];
        let (lat2, lon2) = seg[1];
        let seg_len = haversine_m(lat1, lon1, lat2, lon2);
        if seg_len < 1e-3 {
            continue;
        }
        last_heading = segment_bearing_deg(lat1, lon1, lat2, lon2);
        if left_m <= seg_len {
            let frac = (left_m / seg_len).clamp(0.0, 1.0);
            let lat = lat1 + frac * (lat2 - lat1);
            let lon = lon1 + frac * (lon2 - lon1);
            return (lat, lon, last_heading);
        }
        left_m -= seg_len;
    }

    // Reached end of polyline; project any small remainder along final segment heading.
    if let Some(&(end_lat, end_lon)) = rem.last() {
        if left_m > 1.0 {
            let (lat, lon) = project_point(end_lat, end_lon, last_heading, left_m);
            (lat, lon, last_heading)
        } else {
            (end_lat, end_lon, last_heading)
        }
    } else {
        project_point(start_lat, start_lon, fallback_heading, advance_m)
            .pipe_with_heading(fallback_heading)
    }
}

trait TupleHeadingExt {
    fn pipe_with_heading(self, heading: f64) -> (f64, f64, f64);
}
impl TupleHeadingExt for (f64, f64) {
    fn pipe_with_heading(self, heading: f64) -> (f64, f64, f64) {
        (self.0, self.1, heading)
    }
}

fn segment_bearing_deg(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let phi1 = lat1.to_radians();
    let phi2 = lat2.to_radians();
    let dlambda = (lon2 - lon1).to_radians();
    let y = dlambda.sin() * phi2.cos();
    let x = phi1.cos() * phi2.sin() - phi1.sin() * phi2.cos() * dlambda.cos();
    y.atan2(x).to_degrees().rem_euclid(360.0)
}
