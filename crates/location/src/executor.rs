use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, RwLock};

use chrono::{
    DateTime, Datelike, Duration as ChronoDuration, Local, NaiveDateTime, NaiveTime, Timelike, Utc,
};
use h3o::{LatLng, Resolution};

use crate::config::AppConfig;
use crate::feeds::{
    CachedGeocoderService, CachedTrafficService, CachedWeatherAqiService, LazyWebEnrichmentService,
};
use crate::geofence::execute_approved_geofence_webhook;
use crate::memory::{MemoryStore, cell_to_i64, corridor_hash};
use crate::ports::{EngineError, EventSink};
use crate::radar::{RadarContext, RadarHandle, project_dead_reckoning_fix};
use crate::sinks::CompositeSink;
use crate::types::{
    AlertEventType, AlertResolution, AmbientContext, BoundingBox, IntentAction, MemoryMutation,
    MemoryResult, MotionState, OsmPoi, OverlayEntry, ResolutionAction, ResolutionOutcome,
    SelectedStop, SpatialAlert, SpatialIntent, SpatialResult, StopConstraint, TelemetryFix,
    VehicleProfile, WatchCommand, WatchResult, haversine_m, point_to_polyline_distance_m,
};
use crate::valhalla::{RouteRequest, ValhallaClient, ValhallaRouteOption, sample_polyline_h3_res9};
use crate::vrp::{
    DEFAULT_STOP_SERVICE_MIN, VrpStop, geojson_isochrone_to_h3_res9, point_in_any_polygon,
    solve_vrp,
};

const MAX_VALHALLA_EXCLUDE_LOCATIONS: usize = 50;
const EXCLUSION_BBOX_MARGIN_DEG: f64 = 0.05;
const MAX_TELEMETRY_BREADCRUMBS: usize = 500;
const MAX_REALISTIC_ROAD_SPEED_MPS: f64 = 60.0;
const REJECTED_POI_COOLDOWN_S: i64 = 4 * 3600;

#[derive(Debug, Clone)]
pub struct FilteredExclusions {
    pub locations: Vec<(f64, f64)>,
    pub polygons: Vec<Vec<[f64; 2]>>,
    pub hazards: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ResolvedPlace {
    pub label: String,
    pub lat: f64,
    pub lon: f64,
    pub personal_note: String,
    pub from_private_overlay: bool,
}

#[derive(Debug, Clone)]
pub struct ActiveGuidedRoute {
    pub destination_label: String,
    pub destination: (f64, f64),
    pub waypoints: Vec<(f64, f64)>,
    pub polyline: Vec<(f64, f64)>,
    pub encoded_polyline6: String,
    pub maneuvers: Vec<crate::types::RouteManeuver>,
    pub vehicle: VehicleProfile,
    pub duration_min: f64,
    pub distance_km: f64,
}

#[derive(Debug, Clone)]
pub struct InferredDestination {
    pub label: String,
    pub lat: f64,
    pub lon: f64,
    pub confidence: f64,
}

#[derive(Debug, Default)]
pub(crate) struct EngineRuntimeState {
    pub latest_gps: Option<TelemetryFix>,
    pub breadcrumbs: VecDeque<TelemetryFix>,
    pub active_guided_route: Option<ActiveGuidedRoute>,
    pub inferred_destination: Option<InferredDestination>,
    pub pending_alerts: HashMap<String, SpatialAlert>,
    pub poi_cooldowns: HashMap<(String, String), i64>,
    pub live_traffic_closures: Vec<(f64, f64, String)>,
    pub rain_hazard_active: bool,
    pub rain_hazard_manual_override: Option<bool>,
    pub distance_since_refuel_km: f64,
    pub ambient: AmbientContext,
}

/// Transport-agnostic hexagonal core (`LocationEngine`) decoupled from HTTP / external protocols.
pub struct LocationEngine<S: EventSink = CompositeSink> {
    config: AppConfig,
    memory: MemoryStore,
    valhalla: ValhallaClient,
    sink: Arc<S>,
    runtime: Arc<RwLock<EngineRuntimeState>>,
    traffic: Arc<CachedTrafficService>,
    weather_aqi: Arc<CachedWeatherAqiService>,
    enrichment: Arc<LazyWebEnrichmentService>,
    geocoder: Arc<CachedGeocoderService>,
    radar: Option<RadarHandle>,
}

impl<S: EventSink> LocationEngine<S> {
    pub fn new(config: AppConfig, memory: MemoryStore, sink: Arc<S>) -> Self {
        let traffic = Arc::new(CachedTrafficService::from_config(&config.feeds));
        let weather_aqi = Arc::new(CachedWeatherAqiService::from_config(&config.feeds));
        let enrichment = Arc::new(LazyWebEnrichmentService::from_config(&config.enrichment));
        let geocoder = Arc::new(CachedGeocoderService::from_config(&config.geocoding));
        Self::new_with_feeds(
            config,
            memory,
            sink,
            traffic,
            weather_aqi,
            enrichment,
            geocoder,
        )
    }

    pub fn new_with_feeds(
        config: AppConfig,
        memory: MemoryStore,
        sink: Arc<S>,
        traffic: Arc<CachedTrafficService>,
        weather_aqi: Arc<CachedWeatherAqiService>,
        enrichment: Arc<LazyWebEnrichmentService>,
        geocoder: Arc<CachedGeocoderService>,
    ) -> Self {
        let valhalla = ValhallaClient::new(
            config.runtime.valhalla_url.clone(),
            config.runtime.valhalla_timeout_ms,
        );
        let default_ambient = AmbientContext {
            vehicle: config.runtime.default_vehicle,
            ..AmbientContext::default()
        };
        let runtime = Arc::new(RwLock::new(EngineRuntimeState {
            ambient: default_ambient,
            ..EngineRuntimeState::default()
        }));

        let radar = if tokio::runtime::Handle::try_current().is_ok() {
            Some(RadarHandle::spawn(RadarContext {
                config: config.clone(),
                memory: memory.clone(),
                valhalla: valhalla.clone(),
                sink: Arc::clone(&sink),
                runtime: Arc::clone(&runtime),
                traffic: Arc::clone(&traffic),
                weather_aqi: Arc::clone(&weather_aqi),
                enrichment: Arc::clone(&enrichment),
            }))
        } else {
            None
        };

        Self {
            config,
            memory,
            valhalla,
            sink,
            runtime,
            traffic,
            weather_aqi,
            enrichment,
            geocoder,
            radar,
        }
    }

    /// Wait for all queued telemetry fixes in the async Lookahead Radar actor to finish processing.
    pub async fn flush_radar(&self) {
        if let Some(ref radar) = self.radar {
            radar.flush().await;
        }
    }

    pub fn config(&self) -> &AppConfig {
        &self.config
    }

    pub fn memory(&self) -> &MemoryStore {
        &self.memory
    }

    pub fn valhalla(&self) -> &ValhallaClient {
        &self.valhalla
    }

    pub fn sink(&self) -> &Arc<S> {
        &self.sink
    }

    pub async fn valhalla_healthy(&self) -> bool {
        self.valhalla.status().await
    }

    /// Update live GPS coordinates in runtime state (used by telemetry intake and Radar).
    pub fn update_live_gps(&self, fix: TelemetryFix) {
        if let Ok(mut rt) = self.runtime.write() {
            let speed_kph = fix.speed_mps * 3.6;
            rt.ambient.lat = Some(fix.lat);
            rt.ambient.lon = Some(fix.lon);
            rt.ambient.speed_kph = speed_kph;
            rt.ambient.heading_deg = fix.heading_deg.rem_euclid(360.0);
            rt.ambient.hands_free_recommended = speed_kph > 15.0;
            rt.ambient.updated_at = fix.ts_unix_ms / 1000;
            if let Some(v) = fix.vehicle_hint {
                rt.ambient.vehicle = v;
            }
            rt.latest_gps = Some(fix);
        }
    }

    /// Explicitly override whether live precipitation exceeds the rain-flood threshold.
    pub fn set_rain_hazard(&self, active: bool) {
        if let Ok(mut rt) = self.runtime.write() {
            rt.rain_hazard_manual_override = Some(active);
            rt.rain_hazard_active = active;
            rt.ambient.rain_hazard_active = active;
        }
    }

    pub fn set_inferred_destination(&self, inferred: Option<InferredDestination>) {
        if let Ok(mut rt) = self.runtime.write() {
            if let Some(ref dest) = inferred {
                rt.ambient.destination_label = Some(dest.label.clone());
                rt.ambient.inferred_destination = true;
            }
            rt.inferred_destination = inferred;
        }
    }

    pub fn inferred_destination(&self) -> Option<InferredDestination> {
        self.runtime
            .read()
            .ok()
            .and_then(|rt| rt.inferred_destination.clone())
    }

    pub fn active_guided_route(&self) -> Option<ActiveGuidedRoute> {
        self.runtime
            .read()
            .ok()
            .and_then(|rt| rt.active_guided_route.clone())
    }

    pub fn distance_since_refuel_km(&self) -> f64 {
        self.runtime
            .read()
            .map(|rt| rt.distance_since_refuel_km)
            .unwrap_or(0.0)
    }

    pub fn set_distance_since_refuel_km(&self, km: f64) {
        if let Ok(mut rt) = self.runtime.write() {
            rt.distance_since_refuel_km = km.max(0.0);
        }
    }

    /// Project a GNSS + IMU dead-reckoned fix during a 3–45 s tunnel/flyover GPS dropout.
    pub fn project_dead_reckoning(&self, now_unix_ms: i64) -> Option<TelemetryFix> {
        let rt = self.runtime.read().ok()?;
        let last_fix = rt.latest_gps.as_ref()?;
        let poly = rt
            .active_guided_route
            .as_ref()
            .map(|r| r.polyline.as_slice());
        project_dead_reckoning_fix(last_fix, now_unix_ms, poly)
    }

    /// Returns a compact real-time ambient snapshot (seamlessly applying tunnel dead reckoning
    /// during 3–45 s GPS dropouts while moving).
    pub async fn ambient_snapshot(&self) -> AmbientContext {
        self.ambient_snapshot_at(Utc::now().timestamp_millis()).await
    }

    /// Deterministic variant of `ambient_snapshot` evaluated at `now_unix_ms`.
    pub async fn ambient_snapshot_at(&self, now_unix_ms: i64) -> AmbientContext {
        let mut ctx = self
            .runtime
            .read()
            .map(|rt| rt.ambient.clone())
            .unwrap_or_default();

        if let Some(dr) = self.project_dead_reckoning(now_unix_ms) {
            ctx.lat = Some(dr.lat);
            ctx.lon = Some(dr.lon);
            ctx.heading_deg = dr.heading_deg;
            ctx.updated_at = dr.ts_unix_ms / 1000;
        }

        if let (Some(lat), Some(lon)) = (ctx.lat, ctx.lon)
            && let Ok((locality, landmark)) =
                self.memory.nearest_locality_and_landmark(lat, lon).await
        {
            ctx.locality = locality;
            ctx.nearest_landmark = landmark;
        }
        ctx
    }

    /// Reads or mutates Private Overlay notes, road avoid rules, or ETA geofences.
    /// Enforces `allow_persistent_writes == false` -> `EngineError::Refused`.
    pub async fn mutate_memory(
        &self,
        cmd: MemoryMutation,
        allow_persistent_writes: bool,
    ) -> Result<MemoryResult, EngineError> {
        self.memory
            .mutate_memory(cmd, allow_persistent_writes)
            .await
    }

    /// Validate and ingest a mobile GPS/IMU fix (accuracy, out-of-order, and teleport jump filtering).
    /// Returns `Ok(true)` if accepted or `Ok(false)` if discarded by quality filters.
    pub async fn ingest_telemetry(&self, fix: TelemetryFix) -> Result<bool, EngineError> {
        if !fix.lat.is_finite()
            || !fix.lon.is_finite()
            || !(-90.0..=90.0).contains(&fix.lat)
            || !(-180.0..=180.0).contains(&fix.lon)
            || !fix.speed_mps.is_finite()
            || !fix.heading_deg.is_finite()
        {
            return Err(EngineError::BadArgs(
                "telemetry fix has invalid lat/lon, speed, or heading".to_string(),
            ));
        }

        if !fix.accuracy_m.is_finite()
            || fix.accuracy_m < 0.0
            || fix.accuracy_m > self.config.radar.max_gps_accuracy_m
        {
            return Ok(false);
        }

        let normalized_heading = fix.heading_deg.rem_euclid(360.0);

        let accepted = if let Ok(mut rt) = self.runtime.write() {
            if let Some(ref prev) = rt.latest_gps {
                // Reject duplicate or out-of-order timestamps.
                if fix.ts_unix_ms <= prev.ts_unix_ms {
                    return Ok(false);
                }
                // Reject impossible road-vehicle teleportation jumps (> 60 m/s).
                let dt_s = (fix.ts_unix_ms - prev.ts_unix_ms) as f64 / 1000.0;
                let dist_m = haversine_m(prev.lat, prev.lon, fix.lat, fix.lon);
                if dt_s > 0.0 && (dist_m / dt_s) > MAX_REALISTIC_ROAD_SPEED_MPS {
                    return Ok(false);
                }
            }

            let speed_kph = fix.speed_mps.max(0.0) * 3.6;
            rt.ambient.lat = Some(fix.lat);
            rt.ambient.lon = Some(fix.lon);
            rt.ambient.speed_kph = speed_kph;
            rt.ambient.heading_deg = normalized_heading;
            rt.ambient.hands_free_recommended = speed_kph > 15.0;
            rt.ambient.updated_at = fix.ts_unix_ms / 1000;
            if let Some(v) = fix.vehicle_hint {
                rt.ambient.vehicle = v;
            }
            if self.radar.is_none() {
                if rt.active_guided_route.is_some() && fix.speed_mps >= 1.0 {
                    rt.ambient.motion_state = MotionState::MovingGuided;
                } else if fix.speed_mps > 2.0 {
                    rt.ambient.motion_state = MotionState::MovingFreeRoam;
                }
            }

            if rt.breadcrumbs.len() >= MAX_TELEMETRY_BREADCRUMBS {
                rt.breadcrumbs.pop_front();
            }
            rt.breadcrumbs.push_back(fix.clone());
            rt.latest_gps = Some(fix.clone());
            true
        } else {
            false
        };

        if accepted && let Some(ref radar) = self.radar {
            radar.send_fix(fix).await;
        }

        Ok(accepted)
    }

    pub fn breadcrumb_count(&self) -> usize {
        self.runtime
            .read()
            .map(|rt| rt.breadcrumbs.len())
            .unwrap_or(0)
    }

    /// Track a pending proactive alert so `resolve_alert` can act on user decisions.
    pub async fn register_pending_alert(&self, alert: SpatialAlert) {
        if let Ok(mut rt) = self.runtime.write() {
            rt.pending_alerts.insert(alert.alert_id.clone(), alert.clone());
        }
        self.sink.emit_alert(alert).await;
    }

    /// Apply a user decision (`approved` / `rejected` / `ignored` / `expired`) to a pending alert.
    /// On `approved` for `CORRIDOR_MATCH`, splices the POI into the active Valhalla route immediately.
    /// On `rejected` for `CORRIDOR_MATCH`, suppresses that `poi_id` on the current watch for 4 hours.
    pub async fn resolve_alert(
        &self,
        res: AlertResolution,
    ) -> Result<ResolutionOutcome, EngineError> {
        let alert_id = res.alert_id.trim().to_string();
        if alert_id.is_empty() {
            return Err(EngineError::BadArgs("alert_id is required".to_string()));
        }

        let alert = self
            .runtime
            .write()
            .ok()
            .and_then(|mut rt| rt.pending_alerts.remove(&alert_id))
            .ok_or_else(|| EngineError::NotFound(format!("unknown pending alert_id '{alert_id}'")))?;

        let mut updated_route: Option<SpatialResult> = None;

        let summary = match res.outcome {
            ResolutionAction::Approved => {
                if alert.event == AlertEventType::CorridorMatch
                    && let (Some(poi_lat), Some(poi_lon)) = (
                        alert.payload.get("lat").and_then(|v| v.as_f64()),
                        alert.payload.get("lon").and_then(|v| v.as_f64()),
                    )
                {
                    let poi_name = alert
                        .payload
                        .get("poi_name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("Stop")
                        .to_string();
                    let poi_id = alert
                        .payload
                        .get("poi_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let poi_cat = alert
                        .payload
                        .get("category")
                        .and_then(|v| v.as_str())
                        .unwrap_or("poi")
                        .to_string();

                    let (origin_opt, active_opt, inferred_opt, vehicle) = self
                        .runtime
                        .read()
                        .map(|rt| {
                            (
                                rt.latest_gps.as_ref().map(|g| (g.lat, g.lon)),
                                rt.active_guided_route.clone(),
                                rt.inferred_destination.clone(),
                                rt.ambient.vehicle,
                            )
                        })
                        .unwrap_or((None, None, None, self.config.runtime.default_vehicle));

                    if let Some(origin_pt) = origin_opt
                        .or_else(|| active_opt.as_ref().and_then(|r| r.waypoints.first().copied()))
                    {
                        let (dest_label, dest_pt) = if let Some(ref r) = active_opt {
                            (r.destination_label.clone(), r.destination)
                        } else if let Some(ref inf) = inferred_opt {
                            (inf.label.clone(), (inf.lat, inf.lon))
                        } else {
                            (poi_name.clone(), (poi_lat, poi_lon))
                        };

                        let mut waypoints = vec![origin_pt, (poi_lat, poi_lon)];
                        if haversine_m(poi_lat, poi_lon, dest_pt.0, dest_pt.1) > 25.0 {
                            waypoints.push(dest_pt);
                        }

                        if let Ok(mut options) = self
                            .valhalla
                            .route(&RouteRequest {
                                waypoints: waypoints.clone(),
                                through_indices: Vec::new(),
                                vehicle,
                                alternates: 0,
                                exclude_locations: Vec::new(),
                                exclude_polygons: Vec::new(),
                                after_sunset: false,
                            })
                            .await
                            && !options.is_empty()
                        {
                            let chosen = options.remove(0);
                            let duration_min = (chosen.duration_s / 60.0 * 10.0).round() / 10.0;
                            let distance_km = (chosen.distance_km * 10.0).round() / 10.0;
                            let eta_dt = Local::now()
                                + ChronoDuration::seconds(chosen.duration_s.round() as i64);

                            if let Ok(mut rt) = self.runtime.write() {
                                rt.active_guided_route = Some(ActiveGuidedRoute {
                                    destination_label: dest_label.clone(),
                                    destination: dest_pt,
                                    waypoints,
                                    polyline: chosen.points.clone(),
                                    encoded_polyline6: chosen.encoded_polyline6.clone(),
                                    maneuvers: chosen.rich_maneuvers.clone(),
                                    vehicle,
                                    duration_min,
                                    distance_km,
                                });
                                rt.ambient.motion_state = MotionState::MovingGuided;
                                rt.ambient.destination_label = Some(dest_label.clone());
                                rt.ambient.inferred_destination = false;
                                rt.ambient.eta_min = Some(duration_min);
                                rt.ambient.next_turn = None;
                            }

                            let route_summary = format!(
                                "Spliced {poi_name} into route to {dest_label}: {duration_min:.1} min ({distance_km:.1} km)."
                            );
                            updated_route = Some(SpatialResult {
                                ok: true,
                                action: IntentAction::Route,
                                vehicle,
                                feasible: true,
                                summary: route_summary.clone(),
                                total_duration_min: duration_min,
                                total_distance_km: distance_km,
                                eta_local: Some(eta_dt.format("%H:%M").to_string()),
                                recommended_depart_local: None,
                                hazards_avoided: Vec::new(),
                                selected_stops: vec![SelectedStop {
                                    order: 1,
                                    osm_id: poi_id,
                                    name: poi_name.clone(),
                                    category: poi_cat,
                                    lat: poi_lat,
                                    lon: poi_lon,
                                    detour_min: alert
                                        .payload
                                        .get("detour_min")
                                        .and_then(|v| v.as_f64())
                                        .unwrap_or(0.0),
                                    open_now: alert
                                        .payload
                                        .get("open_now")
                                        .and_then(|v| v.as_bool()),
                                    personal_note: String::new(),
                                }],
                                next_maneuvers: chosen.maneuvers.into_iter().take(5).collect(),
                                maneuvers: chosen.rich_maneuvers,
                                encoded_polyline6: chosen.encoded_polyline6,
                                trips: Vec::new(),
                                range_warning: None,
                                ambient: None,
                            });
                            route_summary
                        } else {
                            format!("Approved alert '{}' (route splice unavailable)", alert.title)
                        }
                    } else {
                        format!("Approved alert '{}'", alert.title)
                    }
                } else if alert.event == AlertEventType::GeofenceAction {
                    execute_approved_geofence_webhook(&self.config.events.webhook_url, &alert).await
                } else {
                    format!("Approved alert '{}'", alert.title)
                }
            }
            ResolutionAction::Rejected => {
                if alert.event == AlertEventType::CorridorMatch
                    && let Some(poi_id) = alert.payload.get("poi_id").and_then(|v| v.as_str())
                    && let Ok(mut rt) = self.runtime.write()
                {
                    let ref_ts_s = rt
                        .latest_gps
                        .as_ref()
                        .map(|g| g.ts_unix_ms / 1000)
                        .unwrap_or_else(|| Utc::now().timestamp());
                    rt.poi_cooldowns.insert(
                        (alert.subject_id.clone(), poi_id.to_string()),
                        ref_ts_s + REJECTED_POI_COOLDOWN_S,
                    );
                }
                format!("Rejected alert '{}' (suppressed for 4 hours)", alert.title)
            }
            ResolutionAction::Ignored => format!("Ignored alert '{}'", alert.title),
            ResolutionAction::Expired => format!("Expired alert '{}'", alert.title),
        };

        Ok(ResolutionOutcome {
            ok: true,
            alert_id,
            outcome: res.outcome,
            summary,
            updated_route,
        })
    }

    /// Registers, removes, or lists decoupled corridor watches.
    pub async fn sync_watch(&self, cmd: WatchCommand) -> Result<WatchResult, EngineError> {
        self.memory.sync_watch(cmd).await
    }

    /// Single-shot declarative spatial intent compiler.
    pub async fn execute(&self, intent: SpatialIntent) -> Result<SpatialResult, EngineError> {
        let vehicle = intent.vehicle.unwrap_or(self.config.runtime.default_vehicle);

        match intent.action {
            IntentAction::Snapshot => self.execute_snapshot(vehicle).await,
            IntentAction::TripHistory => self.execute_trip_history(&intent, vehicle).await,
            IntentAction::SearchNearby => self.execute_search_nearby(&intent, vehicle).await,
            IntentAction::Isochrone => self.execute_isochrone(&intent, vehicle).await,
            IntentAction::Route | IntentAction::Eta | IntentAction::SearchCorridor => {
                self.execute_routing_intent(&intent, vehicle).await
            }
        }
    }

    async fn execute_snapshot(&self, vehicle: VehicleProfile) -> Result<SpatialResult, EngineError> {
        let ambient = self.ambient_snapshot().await;
        let loc_desc = ambient
            .locality
            .as_deref()
            .or(ambient.current_road.as_deref())
            .unwrap_or("unknown location");
        let turn_suffix = if let Some(ref turn) = ambient.next_turn {
            if let Some(ref adv) = turn.deceleration_advisory {
                format!(
                    "; next: {} in {:.0} m ({adv})",
                    turn.instruction, turn.distance_m
                )
            } else {
                format!("; next: {} in {:.0} m", turn.instruction, turn.distance_m)
            }
        } else {
            String::new()
        };
        let summary = format!(
            "State {:?} near {loc_desc} at {:.1} km/h{}{turn_suffix}",
            ambient.motion_state,
            ambient.speed_kph,
            if ambient.rain_hazard_active {
                " (rain hazard active)"
            } else {
                ""
            }
        );
        Ok(SpatialResult {
            ok: true,
            action: IntentAction::Snapshot,
            vehicle,
            feasible: true,
            summary,
            total_duration_min: ambient.eta_min.unwrap_or(0.0),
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
            ambient: Some(ambient),
        })
    }

    async fn execute_trip_history(
        &self,
        intent: &SpatialIntent,
        vehicle: VehicleProfile,
    ) -> Result<SpatialResult, EngineError> {
        let days = intent.history_days.unwrap_or(7).clamp(1, 365);
        let since = Utc::now().timestamp() - days * 86_400;
        let limit = intent.limit.unwrap_or(25).clamp(1, 100);
        let trips = self.memory.query_trip_history(since, limit).await?;
        let total_km: f64 = trips.iter().map(|t| t.distance_km).sum();
        let total_min: f64 = trips.iter().map(|t| t.duration_s / 60.0).sum();
        let summary = format!(
            "{} trip(s) in the last {days} day(s) totaling {:.1} km ({:.0} min).",
            trips.len(),
            total_km,
            total_min
        );

        Ok(SpatialResult {
            ok: true,
            action: IntentAction::TripHistory,
            vehicle,
            feasible: true,
            summary,
            total_duration_min: total_min,
            total_distance_km: total_km,
            eta_local: None,
            recommended_depart_local: None,
            hazards_avoided: Vec::new(),
            selected_stops: Vec::new(),
            next_maneuvers: Vec::new(),
            maneuvers: Vec::new(),
            encoded_polyline6: String::new(),
            trips,
            range_warning: None,
            ambient: None,
        })
    }

    async fn execute_search_nearby(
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
        // Default to 60 km when searching by specific query (e.g. "biryani houses"), or 5 km for generic nearby browse.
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
                    .collect()
            })
            .unwrap_or_default();

        // Progressive search schedule: start at requested radius, then automatically expand
        // to 60 km, 150 km, and 250 km if no matches are found closer.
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

        // Pre-fetch FTS5 matches once if a free-text query is provided (fast indexed lookup across all distances).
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
                let ll = LatLng::new(origin.lat, origin.lon)
                    .map_err(|e| EngineError::BadArgs(format!("invalid origin coordinates: {e}")))?;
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
                        !query_tokens.is_empty()
                            && query_tokens
                                .iter()
                                .any(|tok| name_l.contains(tok) || tags_l.contains(tok))
                    });

                    // Merge proximity-sorted FTS5 matches that fall within this radius tier.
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

        // If a specific query still had 0 hits within 250 km, surface the closest FTS5 hits anywhere in DB.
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

        candidates.sort_by(|a, b| {
            let da = haversine_m(origin.lat, origin.lon, a.lat, a.lon);
            let db = haversine_m(origin.lat, origin.lon, b.lat, b.lon);
            da.total_cmp(&db)
        });
        candidates.truncate(15);

        let overlay_map = self.load_overlay_map_for_pois(&candidates).await?;

        // Score real travel times via Valhalla /sources_to_targets (fallback to Haversine speed if unreachable).
        let targets: Vec<(f64, f64)> = candidates.iter().map(|p| (p.lat, p.lon)).collect();
        let matrix = if !targets.is_empty() {
            self.valhalla
                .sources_to_targets(&[(origin.lat, origin.lon)], &targets, vehicle)
                .await
                .ok()
        } else {
            None
        };

        let local_now = Local::now().naive_local();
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

            let open_now = self
                .enrichment
                .resolve_open_status(&self.memory, &poi, local_now, intent.allow_web_lookup && idx < 3)
                .await;
            if open_now == Some(false) {
                continue;
            }

            let overlay = overlay_map.get(&poi.osm_id);
            let weight_delta = overlay.map(|o| o.weight_delta).unwrap_or(0.0);
            let note_raw = overlay.map(|o| o.note.clone()).unwrap_or_default();
            let personal_note = if note_raw.is_empty() {
                format!("{straight_km:.1} km away")
            } else {
                format!("{straight_km:.1} km away · {note_raw}")
            };
            // Positive personal overlay weight reduces effective score (preferred POI ranks higher).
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
            format!(
                "Found {} place(s) around {}{}: {}.",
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
        })
    }

    async fn execute_isochrone(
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

        let geojson_a = self
            .valhalla
            .isochrone_with_direction(origin.lat, origin.lon, one_way_min, vehicle, false)
            .await?;
        let (cells_a, polys_a) = geojson_isochrone_to_h3_res9(&geojson_a);

        // If a distinct next location B is given, intersect A's forward contour with B's reverse contour.
        let mut polys_b = Vec::new();
        let prism_cells: Vec<i64> = if let Some(ref dest) = dest_opt
            && haversine_m(origin.lat, origin.lon, dest.lat, dest.lon) > 50.0
        {
            let geojson_b = self
                .valhalla
                .isochrone_with_direction(dest.lat, dest.lon, one_way_min, vehicle, true)
                .await?;
            let (cells_b, pb) = geojson_isochrone_to_h3_res9(&geojson_b);
            polys_b = pb;
            let set_b: HashSet<i64> = cells_b.into_iter().collect();
            cells_a.into_iter().filter(|c| set_b.contains(c)).collect()
        } else {
            cells_a
        };

        // Load active watches to filter/boost watched errand categories automatically.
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

        // Strict geometric containment inside GeoJSON contour(s) when polygons are present.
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

        // Pre-sort by geometric prism distance and cap candidate scoring batch to 25 POIs.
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

        let from_origin = if !pts.is_empty() {
            self.valhalla
                .sources_to_targets(&[(origin.lat, origin.lon)], &pts, vehicle)
                .await
                .ok()
        } else {
            None
        };
        let to_end = if !pts.is_empty() {
            self.valhalla
                .sources_to_targets(&pts, &[end_anchor], vehicle)
                .await
                .ok()
        } else {
            None
        };

        let local_now = Local::now().naive_local();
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

            let open_now = self
                .enrichment
                .resolve_open_status(&self.memory, &poi, local_now, intent.allow_web_lookup && idx < 3)
                .await;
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
        })
    }

    async fn execute_routing_intent(
        &self,
        intent: &SpatialIntent,
        vehicle: VehicleProfile,
    ) -> Result<SpatialResult, EngineError> {
        let origin = self
            .resolve_origin(intent.origin.as_deref(), intent.allow_web_lookup)
            .await?;
        let dest = self
            .resolve_destination(
                intent.destination.as_deref(),
                (origin.lat, origin.lon),
                intent.allow_web_lookup,
            )
            .await?;

        // Check manual override first, otherwise poll cached Open-Meteo weather (15-min H3 Res 6 cache).
        let manual_rain = self
            .runtime
            .read()
            .ok()
            .and_then(|rt| rt.rain_hazard_manual_override);
        let rain_active = if let Some(forced) = manual_rain {
            forced
        } else if let Some(live_rain) = self.weather_aqi.is_rain_hazard(origin.lat, origin.lon).await {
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
        let after_sunset = local_now.hour() >= 18 || local_now.hour() < 6;

        // Gather active exclusions and enforce spatial bbox pre-filtering + 50-point Valhalla cap.
        let active_exclusions = self
            .memory
            .query_active_exclusions(intent.avoid_tags.clone(), rain_active, local_now.time())
            .await?;
        let mut filtered = filter_and_cap_exclusions(
            &active_exclusions,
            (origin.lat, origin.lon),
            (dest.lat, dest.lon),
        );

        // Merge Tier 1 live traffic closures / standstill jams (cached by H3 Res 7).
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
                    filtered.hazards.push(format!("Traffic closure ({})", c.description));
                }
            }
            for j in report.severe_jams {
                if filtered.locations.len() < MAX_VALHALLA_EXCLUDE_LOCATIONS {
                    filtered.locations.push((j.lat, j.lon));
                    filtered.hazards.push(format!("Standstill jam ({})", j.description));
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
                && !filtered.locations.iter().any(|&(la, lo)| haversine_m(la, lo, clat, clon) < 25.0)
            {
                filtered.locations.push((clat, clon));
                filtered.hazards.push(format!("Live closure ({cdesc})"));
            }
        }

        // Resolve explicit via-roads (paths/streets to traverse continuously) BEFORE base routing.
        // Unlike landmark stops, via-roads inject oriented `through` shaping waypoints along the road's
        // polyline so the route physically traverses the road without splitting legs or dwelling.
        let mut matched_via_roads: Vec<String> = Vec::new();
        let mut missing_via_roads: Vec<String> = Vec::new();
        let mut via_shaping_pts: Vec<(f64, f64)> = Vec::new();
        for road_q in &intent.via_roads {
            let trimmed = road_q.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some((road_name, pts)) = self
                .resolve_via_road(trimmed, (origin.lat, origin.lon), (dest.lat, dest.lon))
                .await?
            {
                matched_via_roads.push(road_name);
                via_shaping_pts.extend(pts);
            } else {
                missing_via_roads.push(trimmed.to_string());
            }
        }

        // Base route via Valhalla (with continuous `through` waypoints when via_roads are specified).
        let mut base_waypoints = Vec::with_capacity(via_shaping_pts.len() + 2);
        let mut base_through_indices = Vec::with_capacity(via_shaping_pts.len());
        base_waypoints.push((origin.lat, origin.lon));
        for pt in &via_shaping_pts {
            base_through_indices.push(base_waypoints.len());
            base_waypoints.push(*pt);
        }
        base_waypoints.push((dest.lat, dest.lon));

        let base_req = RouteRequest {
            waypoints: base_waypoints,
            through_indices: base_through_indices,
            vehicle,
            alternates: if via_shaping_pts.is_empty() { 2 } else { 0 },
            exclude_locations: filtered.locations.clone(),
            exclude_polygons: filtered.polygons.clone(),
            after_sunset,
        };
        let base_options = self.valhalla.route(&base_req).await?;
        let (mut chosen_route, aqi_note) = if intent.aqi_aware
            && base_options.len() > 1
            && self.weather_aqi.is_enabled()
        {
            self.select_breath_budget_route(&base_options).await
        } else {
            (base_options[0].clone(), None)
        };

        // Resolve corridor stops & optimize multi-stop ordering via VRP if requested
        let mut selected_stops = Vec::new();
        let mut feasible = missing_via_roads.is_empty();
        let mut missing_stops: Vec<String> = Vec::new();
        let mut vrp_conflict: Option<String> = None;
        let max_detour_min = intent.max_detour_min.unwrap_or(10.0).max(0.5);

        let trip_start_dt = if let Some(ref da) = intent.depart_at {
            parse_local_time_or_datetime(da).unwrap_or_else(|| local_now.naive_local())
        } else {
            local_now.naive_local()
        };

        if !intent.stops.is_empty() {
            let (stops_found, unfulfilled, conflict) = self
                .select_corridor_stops(
                    &origin,
                    &dest,
                    &chosen_route,
                    &intent.stops,
                    max_detour_min,
                    vehicle,
                    intent.allow_web_lookup,
                    trip_start_dt,
                )
                .await?;
            selected_stops = stops_found;
            if !unfulfilled.is_empty() {
                feasible = false;
                missing_stops = unfulfilled;
            }
            if let Some(reason) = conflict {
                feasible = false;
                vrp_conflict = Some(reason);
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
                )
                .await?;
            if selected_stops.is_empty() {
                feasible = false;
            }
        }

        // Re-route through ordered stops (preserving any via-road `through` shaping points) for Route / Eta.
        if !selected_stops.is_empty() && intent.action != IntentAction::SearchCorridor {
            let mut combined: Vec<(f64, (f64, f64), bool)> =
                Vec::with_capacity(selected_stops.len() + via_shaping_pts.len());
            for pt in &via_shaping_pts {
                let d = haversine_m(origin.lat, origin.lon, pt.0, pt.1);
                combined.push((d, *pt, true));
            }
            for stop in &selected_stops {
                let d = haversine_m(origin.lat, origin.lon, stop.lat, stop.lon);
                combined.push((d, (stop.lat, stop.lon), false));
            }
            if !via_shaping_pts.is_empty() {
                combined.sort_by(|a, b| a.0.total_cmp(&b.0));
            }

            let mut waypoints = Vec::with_capacity(combined.len() + 2);
            let mut through_indices = Vec::new();
            waypoints.push((origin.lat, origin.lon));
            for (_, pt, is_through) in combined {
                if is_through {
                    through_indices.push(waypoints.len());
                }
                waypoints.push(pt);
            }
            waypoints.push((dest.lat, dest.lon));

            let final_req = RouteRequest {
                waypoints,
                through_indices,
                vehicle,
                alternates: 0,
                exclude_locations: filtered.locations,
                exclude_polygons: filtered.polygons,
                after_sunset,
            };
            if let Ok(mut rerouted) = self.valhalla.route(&final_req).await
                && !rerouted.is_empty()
            {
                chosen_route = rerouted.remove(0);
            }
        }
        let hazards_avoided = filtered.hazards;

        // Apply Tier 2 edge_speed_history congestion multiplier & regret_log ETA calibration.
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
                let depart_dt =
                    arrive_dt - ChronoDuration::seconds((adjusted_duration_min * 60.0).round() as i64);
                (
                    Some(arrive_dt.format("%H:%M").to_string()),
                    Some(depart_dt.format("%H:%M").to_string()),
                )
            }
            (Some(depart_dt), false) => {
                let eta_dt =
                    depart_dt + ChronoDuration::seconds((adjusted_duration_min * 60.0).round() as i64);
                (Some(eta_dt.format("%H:%M").to_string()), None)
            }
            (None, _) => {
                let eta_dt =
                    local_now + ChronoDuration::seconds((adjusted_duration_min * 60.0).round() as i64);
                (Some(eta_dt.format("%H:%M").to_string()), None)
            }
        };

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
            }
        }

        let mut summary_parts = vec![format!(
            "{:.0} min ({:.1} km) to {}",
            adjusted_duration_min, distance_km, dest.label
        )];
        if !matched_via_roads.is_empty() {
            summary_parts.push(format!("via {}", matched_via_roads.join(" -> ")));
        }
        if !missing_via_roads.is_empty() {
            summary_parts.push(format!(
                "could not locate road/path: {}",
                missing_via_roads.join(", ")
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
        if let Some(ref conflict) = vrp_conflict {
            summary_parts.push(conflict.clone());
        }
        if let Some(ref aqi_msg) = aqi_note {
            summary_parts.push(aqi_msg.clone());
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
            let avg_pm25 = if pm_cnt > 0 { pm_sum / pm_cnt as f64 } else { 0.0 };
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

    /// Resolve a linear road/path name (e.g. "Ashok Nagar, Road Number 1") to oriented
    /// drive-through shaping points along its OSM highway polyline.
    async fn resolve_via_road(
        &self,
        road_query: &str,
        origin: (f64, f64),
        dest: (f64, f64),
    ) -> Result<Option<(String, Vec<(f64, f64)>)>, EngineError> {
        let mid_lat = (origin.0 + dest.0) * 0.5;
        let mid_lon = (origin.1 + dest.1) * 0.5;
        let span_m = haversine_m(origin.0, origin.1, dest.0, dest.1);
        let margin_m = (span_m * 0.5).clamp(15_000.0, 40_000.0);
        let d_lat = margin_m / 111_320.0;
        let cos_lat = mid_lat.to_radians().cos().abs().max(0.2);
        let d_lon = d_lat / cos_lat;

        let min_lat = origin.0.min(dest.0) - d_lat;
        let max_lat = origin.0.max(dest.0) + d_lat;
        let min_lon = origin.1.min(dest.1) - d_lon;
        let max_lon = origin.1.max(dest.1) + d_lon;

        let mut candidates: Vec<OsmPoi> = self
            .memory
            .query_pois_by_bbox(
                min_lat,
                max_lat,
                min_lon,
                max_lon,
                vec!["road".to_string()],
                200,
            )
            .await?;

        let fts_hits = self
            .memory
            .search_pois_fts(road_query, Some("road".to_string()), Some((mid_lat, mid_lon)), 25)
            .await?;
        let mut seen: HashSet<String> = candidates.iter().map(|p| p.osm_id.clone()).collect();
        for p in fts_hits {
            if p.lat >= min_lat
                && p.lat <= max_lat
                && p.lon >= min_lon
                && p.lon <= max_lon
                && seen.insert(p.osm_id.clone())
            {
                candidates.push(p);
            }
        }

        if candidates.is_empty() {
            return Ok(None);
        }

        let ql = road_query.trim().to_lowercase();
        let q_tokens = extract_search_tokens(road_query);
        let requested_num = extract_road_number(road_query);

        let mut best: Option<(i64, f64, OsmPoi)> = None;
        for poi in candidates {
            let name_l = poi.name.to_lowercase();
            let tags_l = poi.raw_tags_json.to_lowercase();

            // Strict road-number discipline: if the user asked for "Road Number 1",
            // NEVER substitute "Road No. 2" or a differently-numbered road!
            if let Some(ref req_num) = requested_num {
                let poi_num = extract_road_number(&poi.name);
                if let Some(ref pnum) = poi_num
                    && pnum != req_num
                {
                    continue;
                }
            }

            let mut score: i64 = 0;
            if name_l == ql || tags_l.contains(&format!("\"query_hint\":\"{ql}\"")) {
                score += 100;
            }
            if name_l.contains(&ql) {
                score += 60;
            }
            if let Some(ref req_num) = requested_num
                && extract_road_number(&poi.name).as_deref() == Some(req_num.as_str())
            {
                score += 80;
            }
            let token_hits = q_tokens
                .iter()
                .filter(|t| name_l.contains(t.as_str()) || tags_l.contains(t.as_str()))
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

        // Extract linear geometry shaping points (`via_points`) from raw_tags_json if present.
        let mut pts: Vec<(f64, f64)> = serde_json::from_str::<serde_json::Value>(&chosen.raw_tags_json)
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
        } else if pts.len() >= 2 {
            // Orient road shaping points along travel direction (origin -> dest) to avoid U-turns.
            let first = pts[0];
            let last = *pts.last().unwrap();
            let fwd = haversine_m(origin.0, origin.1, first.0, first.1)
                + haversine_m(last.0, last.1, dest.0, dest.1);
            let rev = haversine_m(origin.0, origin.1, last.0, last.1)
                + haversine_m(first.0, first.1, dest.0, dest.1);
            if rev < fwd {
                pts.reverse();
            }
        }

        Ok(Some((chosen.name, pts)))
    }

    #[allow(clippy::too_many_arguments)]
    async fn search_corridor_candidates(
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
    ) -> Result<Vec<SelectedStop>, EngineError> {
        let route_points = &base_route.points;
        let base_duration_s = base_route.duration_s;
        let cat = category.trim().to_lowercase();
        let query_clean = query.map(str::trim).filter(|q| !q.is_empty());

        // Compute route bounding box expanded proportionally to `max_detour_min`
        // so stops reachable within the detour budget (not only within 350 m H3 ring-1) are found.
        let mut min_lat = origin.lat.min(dest.lat);
        let mut max_lat = origin.lat.max(dest.lat);
        let mut min_lon = origin.lon.min(dest.lon);
        let mut max_lon = origin.lon.max(dest.lon);
        for &(lat, lon) in route_points {
            min_lat = min_lat.min(lat);
            max_lat = max_lat.max(lat);
            min_lon = min_lon.min(lon);
            max_lon = max_lon.max(lon);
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
            // Query-driven corridor stop lookup: match by name/tags/FTS5 across all categories
            // inside the detour-expanded route bbox so OSM tagging differences (e.g. `shop`/`supermarket` vs `florist`) never miss.
            let ql = q.to_lowercase();
            let mut q_tokens = extract_search_tokens(q);
            let (_, q_syn_stems) = corridor_category_synonyms(&ql);
            for st in q_syn_stems {
                if !q_tokens.contains(&st) {
                    q_tokens.push(st);
                }
            }

            let fts_hits = self
                .memory
                .search_pois_fts(q, None, Some((mid_lat, mid_lon)), 40)
                .await?;
            push_unique(
                fts_hits.into_iter().filter(&in_expanded_bbox).collect(),
                &mut candidates,
            );

            let bbox_all = self
                .memory
                .query_pois_by_bbox(
                    bbox_min_lat,
                    bbox_max_lat,
                    bbox_min_lon,
                    bbox_max_lon,
                    Vec::new(),
                    400,
                )
                .await?;
            let matched_bbox: Vec<OsmPoi> = bbox_all
                .into_iter()
                .filter(|p| {
                    let name_l = p.name.to_lowercase();
                    let tags_l = p.raw_tags_json.to_lowercase();
                    let cat_l = p.category.to_lowercase();
                    if name_l.contains(&ql) || tags_l.contains(&ql) {
                        return true;
                    }
                    !q_tokens.is_empty()
                        && q_tokens
                            .iter()
                            .any(|tok| cat_l.contains(tok) || name_l.contains(tok) || tags_l.contains(tok))
                })
                .collect();
            push_unique(matched_bbox, &mut candidates);
        }

        // Category-driven lookup (runs when query was omitted OR when a generic query like "medicines"/"flowers" found 0 literal hits).
        if candidates.is_empty() && !cat.is_empty() {
            let corridor_cells = sample_polyline_h3_res9(route_points, None, 100.0, 1);
            let h3_hits = self
                .memory
                .query_pois_by_h3_res9(corridor_cells, vec![cat.clone()])
                .await?;
            push_unique(h3_hits, &mut candidates);

            let bbox_cat_hits = self
                .memory
                .query_pois_by_bbox(
                    bbox_min_lat,
                    bbox_max_lat,
                    bbox_min_lon,
                    bbox_max_lon,
                    synonym_cats.clone(),
                    250,
                )
                .await?;
            push_unique(bbox_cat_hits, &mut candidates);

            // Fallback: if category is colloquial (e.g. "flower", "flowers", "florist", "medicines")
            // and OSM stored it under a generic category like `shop` or `supermarket`, match by FTS5 & keyword stems inside bbox.
            if candidates.is_empty() {
                let search_terms: Vec<String> = if stem_keywords.is_empty() {
                    vec![cat.clone()]
                } else {
                    stem_keywords.clone()
                };
                for term in &search_terms {
                    let fts_hits = self
                        .memory
                        .search_pois_fts(term, None, Some((mid_lat, mid_lon)), 30)
                        .await?;
                    push_unique(
                        fts_hits.into_iter().filter(&in_expanded_bbox).collect(),
                        &mut candidates,
                    );
                }
                if candidates.is_empty() {
                    let bbox_all = self
                        .memory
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
            // If an explicit query name was requested, rank exact/substring name matches and higher token overlap first.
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
            let da = point_to_polyline_distance_m(a.lat, a.lon, route_points);
            let db = point_to_polyline_distance_m(b.lat, b.lon, route_points);
            da.total_cmp(&db)
        });

        // For an explicit named query stop (e.g. "Ashok Nagar, Road Number 1"), never pick the destination itself
        // as a fake 0-detour intermediate stop, and keep only the top relevance tier when exact/strong matches exist.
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

        candidates.truncate(20);
        if candidates.is_empty() {
            return Ok(Vec::new());
        }

        let overlay_map = self.load_overlay_map_for_pois(&candidates).await?;
        let pts: Vec<(f64, f64)> = candidates.iter().map(|p| (p.lat, p.lon)).collect();
        let from_origin = self
            .valhalla
            .sources_to_targets(&[(origin.lat, origin.lon)], &pts, vehicle)
            .await
            .ok();
        let to_dest = self
            .valhalla
            .sources_to_targets(&pts, &[(dest.lat, dest.lon)], vehicle)
            .await
            .ok();

        let local_now = Local::now().naive_local();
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

            // Enrich top 3 candidates lazily (hard 2.5 s timeout) and drop confirmed-closed shops.
            let open_now = self
                .enrichment
                .resolve_open_status(&self.memory, &poi, local_now, allow_web_lookup && idx < 3)
                .await;
            if open_now == Some(false) {
                continue;
            }

            let overlay = overlay_map.get(&poi.osm_id);
            let weight_delta = overlay.map(|o| o.weight_delta).unwrap_or(0.0);
            let personal_note = overlay.map(|o| o.note.clone()).unwrap_or_default();
            let score = detour_min - (weight_delta * 0.05);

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

    #[allow(clippy::too_many_arguments)]
    async fn select_corridor_stops(
        &self,
        origin: &ResolvedPlace,
        dest: &ResolvedPlace,
        base_route: &ValhallaRouteOption,
        stops: &[StopConstraint],
        max_detour_min: f64,
        vehicle: VehicleProfile,
        allow_web_lookup: bool,
        trip_start_dt: NaiveDateTime,
    ) -> Result<(Vec<SelectedStop>, Vec<String>, Option<String>), EngineError> {
        let mut matched: Vec<(SelectedStop, &StopConstraint)> = Vec::new();
        let mut used_osm_ids: HashSet<String> = HashSet::new();
        let mut unfulfilled: Vec<String> = Vec::new();

        for spec in stops {
            let candidates = self
                .search_corridor_candidates(
                    origin,
                    dest,
                    base_route,
                    &spec.category,
                    spec.query.as_deref(),
                    max_detour_min,
                    5,
                    vehicle,
                    allow_web_lookup,
                )
                .await?;

            if let Some(stop) = candidates
                .into_iter()
                .find(|c| used_osm_ids.insert(c.osm_id.clone()))
            {
                matched.push((stop, spec));
            } else {
                let desc = match &spec.query {
                    Some(q) if !q.trim().is_empty() => format!("{} ({})", spec.category, q.trim()),
                    _ => spec.category.clone(),
                };
                unfulfilled.push(desc);
            }
        }

        if matched.is_empty() {
            return Ok((Vec::new(), unfulfilled, None));
        }

        // Build (N + 2) x (N + 2) travel-time matrix in minutes: [origin, stops..., dest].
        let n = matched.len();
        let mut all_pts: Vec<(f64, f64)> = Vec::with_capacity(n + 2);
        all_pts.push((origin.lat, origin.lon));
        for (stop, _) in &matched {
            all_pts.push((stop.lat, stop.lon));
        }
        all_pts.push((dest.lat, dest.lon));

        let raw_matrix = self
            .valhalla
            .sources_to_targets(&all_pts, &all_pts, vehicle)
            .await
            .ok();

        let dim = n + 2;
        let mut travel_min = vec![vec![0.0; dim]; dim];
        for i in 0..dim {
            for j in 0..dim {
                if i == j {
                    travel_min[i][j] = 0.0;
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

        // Translate `before_hhmm` deadlines relative to `trip_start_dt`.
        let mut vrp_stops: Vec<VrpStop> = Vec::with_capacity(n);
        for (stop, spec) in &matched {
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

            vrp_stops.push(VrpStop {
                label: stop.name.clone(),
                order: spec.order,
                deadline_rel_min,
                deadline_display,
                service_min: DEFAULT_STOP_SERVICE_MIN,
            });
        }

        let solution = solve_vrp(&vrp_stops, &travel_min);

        let mut ordered = Vec::with_capacity(n);
        for (pos, &idx) in solution.ordered_indices.iter().enumerate() {
            let mut stop = matched[idx].0.clone();
            stop.order = pos + 1;
            ordered.push(stop);
        }

        let conflict = if solution.feasible {
            None
        } else {
            solution.conflict_reason
        };

        Ok((ordered, unfulfilled, conflict))
    }

    async fn load_overlay_map_for_pois(
        &self,
        pois: &[OsmPoi],
    ) -> Result<HashMap<String, OverlayEntry>, EngineError> {
        let ids: Vec<String> = pois.iter().map(|p| p.osm_id.clone()).collect();
        let entries = self.memory.find_overlay_by_osm_ids(ids).await?;
        let mut map = HashMap::new();
        for e in entries {
            if let Some(ref oid) = e.osm_id {
                map.insert(oid.clone(), e);
            }
        }
        Ok(map)
    }

    async fn resolve_origin(
        &self,
        raw: Option<&str>,
        allow_web_lookup: bool,
    ) -> Result<ResolvedPlace, EngineError> {
        let text = raw.map(str::trim).filter(|s| !s.is_empty());
        if text.is_none() || text.is_some_and(|s| s.eq_ignore_ascii_case("live_gps")) {
            let gps = self
                .runtime
                .read()
                .ok()
                .and_then(|rt| rt.latest_gps.clone())
                .ok_or_else(|| {
                    EngineError::BadArgs(
                        "origin is 'live_gps' but no GPS fix has been received yet".to_string(),
                    )
                })?;
            return Ok(ResolvedPlace {
                label: "Live GPS".to_string(),
                lat: gps.lat,
                lon: gps.lon,
                personal_note: String::new(),
                from_private_overlay: false,
            });
        }
        self.resolve_place_text(text.unwrap(), None, allow_web_lookup)
            .await
    }

    async fn resolve_destination(
        &self,
        raw: Option<&str>,
        origin_bias: (f64, f64),
        allow_web_lookup: bool,
    ) -> Result<ResolvedPlace, EngineError> {
        let text = raw.map(str::trim).filter(|s| !s.is_empty());
        if let Some(t) = text {
            return self
                .resolve_place_text(t, Some(origin_bias), allow_web_lookup)
                .await;
        }
        let inferred = self
            .runtime
            .read()
            .ok()
            .and_then(|rt| rt.inferred_destination.clone())
            .filter(|d| d.confidence >= self.config.radar.habit_confidence_threshold)
            .ok_or_else(|| {
                EngineError::BadArgs(
                    "destination omitted and no high-confidence inferred destination exists"
                        .to_string(),
                )
            })?;
        Ok(ResolvedPlace {
            label: inferred.label,
            lat: inferred.lat,
            lon: inferred.lon,
            personal_note: String::new(),
            from_private_overlay: false,
        })
    }

    async fn resolve_place_text(
        &self,
        text: &str,
        bias: Option<(f64, f64)>,
        allow_web_lookup: bool,
    ) -> Result<ResolvedPlace, EngineError> {
        if let Some((lat, lon)) = parse_lat_lon(text) {
            return Ok(ResolvedPlace {
                label: format!("{lat:.5},{lon:.5}"),
                lat,
                lon,
                personal_note: String::new(),
                from_private_overlay: false,
            });
        }

        // Priority 1: Private Overlay ALWAYS overrides public OSM!
        if let Some(overlay) = self.memory.find_overlay_by_label(text).await?
            && let (Some(lat), Some(lon)) = (overlay.lat, overlay.lon)
        {
            return Ok(ResolvedPlace {
                label: overlay.target_label,
                lat,
                lon,
                personal_note: overlay.note,
                from_private_overlay: true,
            });
        }

        // Priority 2: Local SQLite FTS5 over osm_pois (everyday POIs, stations, airports, neighborhoods)
        let fts_hits = self.memory.search_pois_fts(text, None, bias, 5).await?;
        if let Some(best) = fts_hits.into_iter().next() {
            let note = self
                .memory
                .find_overlay_by_osm_ids(vec![best.osm_id.clone()])
                .await?
                .into_iter()
                .next()
                .map(|o| o.note)
                .unwrap_or_default();
            return Ok(ResolvedPlace {
                label: best.name,
                lat: best.lat,
                lon: best.lon,
                personal_note: note,
                from_private_overlay: false,
            });
        }

        // Priority 3: Lazy Geocoder Fallback (`geocode_cache` + optional Photon/Nominatim with 2 s timeout)
        if let Some(geocoded) = self
            .geocoder
            .resolve(&self.memory, text, bias, allow_web_lookup)
            .await
        {
            return Ok(ResolvedPlace {
                label: geocoded.display_name,
                lat: geocoded.lat,
                lon: geocoded.lon,
                personal_note: String::new(),
                from_private_overlay: false,
            });
        }

        Err(EngineError::NotFound(format!(
            "could not resolve place '{text}' in private_overlay, local osm_pois, or geocoder"
        )))
    }

    async fn compute_time_slot_adjustment(
        &self,
        intent: &SpatialIntent,
    ) -> Result<(f64, Option<NaiveDateTime>, bool), EngineError> {
        let (raw_time, is_arrive_by) = if let Some(ref ab) = intent.arrive_by {
            (Some(ab.as_str()), true)
        } else if let Some(ref da) = intent.depart_at {
            (Some(da.as_str()), false)
        } else {
            (None, false)
        };

        let Some(raw) = raw_time else {
            return Ok((1.0, None, false));
        };

        let target_dt = parse_local_time_or_datetime(raw).ok_or_else(|| {
            EngineError::BadArgs(format!(
                "invalid time '{raw}'; expected HH:MM or ISO-8601 YYYY-MM-DDTHH:MM"
            ))
        })?;

        let day_of_week = target_dt.weekday().num_days_from_monday() as i64;
        let slot_5min = ((target_dt.hour() * 60 + target_dt.minute()) / 5) as i64;
        let multiplier = self
            .memory
            .get_slot_duration_multiplier(day_of_week, slot_5min)
            .await?;

        Ok((multiplier, Some(target_dt), is_arrive_by))
    }
}

/// Spatially pre-filter candidate exclusion points/polygons to the origin–destination bounding box
/// (+0.05 deg margin), prioritize severe/flood rules, and cap `exclude_locations` at 50 entries.
pub fn filter_and_cap_exclusions(
    entries: &[OverlayEntry],
    origin: (f64, f64),
    dest: (f64, f64),
) -> FilteredExclusions {
    let bbox = BoundingBox::from_points(&[origin, dest], EXCLUSION_BBOX_MARGIN_DEG)
        .expect("two points always yield a bbox");

    let mut point_candidates: Vec<(i32, f64, (f64, f64), String)> = Vec::new();
    let mut polygons: Vec<Vec<[f64; 2]>> = Vec::new();
    let mut hazards: Vec<String> = Vec::new();

    for entry in entries {
        match entry.rule_type.as_str() {
            "avoid_polygon" => {
                if let Some(ref raw) = entry.polygon_json
                    && let Ok(ring) = serde_json::from_str::<Vec<[f64; 2]>>(raw)
                    && ring.len() >= 3
                    && ring.iter().any(|&[lon, lat]| bbox.contains(lat, lon))
                {
                    polygons.push(ring);
                    hazards.push(format_hazard_label(entry));
                }
            }
            "avoid_point" | "rough_surface" => {
                if let (Some(lat), Some(lon)) = (entry.lat, entry.lon)
                    && bbox.contains(lat, lon)
                {
                    // Prioritize closures & waterlogged_rain ahead of minor rough_surface notes.
                    let severity_rank = if entry
                        .tags
                        .iter()
                        .any(|t| t.eq_ignore_ascii_case("waterlogged_rain") || t.eq_ignore_ascii_case("closure"))
                    {
                        0
                    } else if entry.rule_type == "avoid_point" {
                        1
                    } else {
                        2
                    };
                    point_candidates.push((
                        severity_rank,
                        entry.weight_delta,
                        (lat, lon),
                        format_hazard_label(entry),
                    ));
                }
            }
            _ => {}
        }
    }

    point_candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));

    let mut locations = Vec::with_capacity(point_candidates.len().min(MAX_VALHALLA_EXCLUDE_LOCATIONS));
    for (_, _, coord, label) in point_candidates.into_iter().take(MAX_VALHALLA_EXCLUDE_LOCATIONS) {
        locations.push(coord);
        hazards.push(label);
    }

    FilteredExclusions {
        locations,
        polygons,
        hazards,
    }
}

fn format_hazard_label(entry: &OverlayEntry) -> String {
    if entry.tags.is_empty() {
        entry.target_label.clone()
    } else {
        format!("{} ({})", entry.target_label, entry.tags.join(", "))
    }
}

fn parse_lat_lon(s: &str) -> Option<(f64, f64)> {
    let (a, b) = s.split_once(',')?;
    let lat: f64 = a.trim().parse().ok()?;
    let lon: f64 = b.trim().parse().ok()?;
    if (-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon) {
        Some((lat, lon))
    } else {
        None
    }
}

fn parse_local_time_or_datetime(raw: &str) -> Option<NaiveDateTime> {
    let trimmed = raw.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.with_timezone(&Local).naive_local());
    }
    if let Ok(dt) = NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M:%S") {
        return Some(dt);
    }
    if let Ok(dt) = NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M") {
        return Some(dt);
    }
    if let Ok(t) = NaiveTime::parse_from_str(trimmed, "%H:%M") {
        let today = Local::now().date_naive();
        return Some(today.and_time(t));
    }
    if let Ok(t) = NaiveTime::parse_from_str(trimmed, "%H:%M:%S") {
        let today = Local::now().date_naive();
        return Some(today.and_time(t));
    }
    None
}

fn sample_route_points(points: &[(f64, f64)], max_samples: usize) -> Vec<(f64, f64)> {
    if points.is_empty() || max_samples == 0 {
        return Vec::new();
    }
    if points.len() <= max_samples {
        return points.to_vec();
    }
    if max_samples == 1 {
        return vec![points[points.len() / 2]];
    }
    let last_idx = points.len() - 1;
    let mut out = Vec::with_capacity(max_samples);
    for i in 0..max_samples {
        let idx = (i * last_idx) / (max_samples - 1);
        out.push(points[idx]);
    }
    out
}

fn extract_search_tokens(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for tok in raw
        .split(|c: char| !c.is_alphanumeric())
        .map(str::to_lowercase)
        .filter(|t| {
            t.len() >= 3
                && !matches!(
                    t.as_str(),
                    "house"
                        | "houses"
                        | "shop"
                        | "shops"
                        | "store"
                        | "stores"
                        | "near"
                        | "nearby"
                        | "place"
                        | "places"
                        | "road"
                        | "street"
                        | "lane"
                        | "marg"
                        | "path"
                        | "number"
                        | "sector"
                        | "block"
                        | "phase"
                        | "main"
                        | "cross"
                        | "the"
                        | "and"
                        | "via"
                )
        })
    {
        if !out.contains(&tok) {
            out.push(tok.clone());
        }
        // Add simple singular stem for plural nouns (e.g. "flowers" -> "flower", "medicines" -> "medicine").
        if tok.len() >= 5 && tok.ends_with('s') && !tok.ends_with("ss") {
            let singular = tok[..tok.len() - 1].to_string();
            if !out.contains(&singular) {
                out.push(singular);
            }
        }
    }
    out
}

fn corridor_category_synonyms(cat: &str) -> (Vec<String>, Vec<String>) {
    match cat {
        "flower" | "flowers" | "florist" | "florists" | "flower_shop" | "flower shop" => (
            vec!["florist".to_string(), "flower".to_string()],
            vec!["flower".to_string(), "florist".to_string(), "bouquet".to_string()],
        ),
        "pharmacy"
        | "pharmacies"
        | "medicine"
        | "medicines"
        | "medical"
        | "medical store"
        | "chemist"
        | "drugstore" => (
            vec!["pharmacy".to_string(), "medical_supply".to_string()],
            vec![
                "pharm".to_string(),
                "medic".to_string(),
                "chemist".to_string(),
            ],
        ),
        "fuel" | "petrol" | "gas" | "petrol_pump" | "petrol pump" | "gas_station" => (
            vec!["fuel".to_string()],
            vec!["petrol".to_string(), "fuel".to_string(), "diesel".to_string()],
        ),
        "supermarket" | "grocery" | "groceries" | "mart" => (
            vec!["supermarket".to_string()],
            vec!["supermarket".to_string(), "grocery".to_string(), "mart".to_string()],
        ),
        "restaurant" | "food" | "cafe" | "coffee" | "eatery" => (
            vec!["cafe".to_string(), "restaurant".to_string()],
            vec!["restaurant".to_string(), "cafe".to_string(), "biryani".to_string()],
        ),
        "atm" | "bank" => (
            vec!["bank".to_string()],
            vec!["bank".to_string(), "atm".to_string()],
        ),
        "hospital" | "clinic" | "doctor" => (
            vec!["hospital".to_string()],
            vec!["hospital".to_string(), "clinic".to_string()],
        ),
        other => (vec![other.to_string()], Vec::new()),
    }
}

/// Extract an explicit road/lane/sector number token (e.g. "Road Number 1" -> Some("1"),
/// "Ashok Nagar road no.2" -> Some("2")) so differently numbered roads are never confused.
fn extract_road_number(text: &str) -> Option<String> {
    let tokens: Vec<String> = text
        .split(|c: char| !c.is_alphanumeric())
        .map(str::to_lowercase)
        .filter(|t| !t.is_empty())
        .collect();
    for (idx, tok) in tokens.iter().enumerate() {
        if matches!(tok.as_str(), "no" | "number" | "num" | "road" | "lane" | "sector" | "cross")
            && let Some(next) = tokens.get(idx + 1)
            && next.chars().all(|c| c.is_ascii_digit())
        {
            return Some(next.clone());
        }
    }
    // Fallback: standalone numeric token at end (e.g. "Ashok Nagar 1")
    tokens
        .iter()
        .rev()
        .find(|t| t.len() <= 3 && t.chars().all(|c| c.is_ascii_digit()))
        .cloned()
}



