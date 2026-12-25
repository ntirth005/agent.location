mod avoid;
pub(crate) mod road_match;
pub mod lookup;
mod loops;
pub mod normalize;
mod plan_cache;
pub(crate) mod routing;
mod search;
mod via;

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use chrono::{DateTime, Datelike, Duration as ChronoDuration, FixedOffset, NaiveDateTime, NaiveTime, Timelike, Utc};
use uuid::Uuid;

pub use plan_cache::{
    CachedCandidate, CachedPlan, DisambiguationCache, PendingDisambiguation, PlanCache,
    candidate_h3_res9_set, compare_cached_candidates, extract_road_names,
};

use crate::config::AppConfig;
use crate::feeds::{
    CachedGeocoderService, CachedTrafficService, CachedWeatherAqiService, LazyWebEnrichmentService,
};
use crate::geofence::execute_approved_geofence_webhook;
use crate::memory::{MemoryStore, lat_lon_to_h3_i64};
use crate::navigation::{cumulative_polyline_distances, project_along_polyline_windowed};
use crate::clock;
use crate::ports::{EngineError, EventSink};
use crate::radar::{RadarContext, RadarHandle, project_dead_reckoning_fix};
use crate::sinks::CompositeSink;
use crate::types::{
    ActiveWatch, AlertEventType, AlertResolution, AmbientContext, BoundingBox,
    DisambiguationCandidate, DisambiguationPrompt, GeofenceRule, IntentAction, MemoryMutation,
    MemoryOp, MemoryResult, MotionState, OsmPoi, OverlayEntry, PlanCompareRequest,
    PlanCompareResult, PlanSelectRequest, ResolutionAction, ResolutionOutcome,
    ResolveDisambiguationRequest, RoutePreference, RouteWaypoint, SelectedStop, SpatialAlert,
    SpatialIntent, SpatialResult, TelemetryFix, VehicleProfile, WatchCommand, WatchOp, WatchResult,
    haversine_m,
};
use crate::valhalla::{RouteRequest, RoutingClient};

pub(super) const MAX_VALHALLA_EXCLUDE_LOCATIONS: usize = 50;
pub(super) const EXCLUSION_BBOX_MARGIN_DEG: f64 = 0.05;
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
    pub cum_dist_m: Vec<f64>,
    pub encoded_polyline6: String,
    pub maneuvers: Vec<crate::types::RouteManeuver>,
    pub stops: Vec<SelectedStop>,
    pub vehicle: VehicleProfile,
    pub duration_min: f64,
    pub distance_km: f64,
    pub route_prefs: Vec<RoutePreference>,
    pub exclude_locations: Vec<(f64, f64)>,
    pub exclude_polygons: Vec<Vec<[f64; 2]>>,
    pub after_sunset: bool,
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
    pub plan_cache: PlanCache,
    pub disambiguation_cache: DisambiguationCache,
    pub cached_watches: Option<Vec<ActiveWatch>>,
    pub cached_geofences: Option<Vec<GeofenceRule>>,
    /// [`MemoryStore::rules_version`] the two caches above were loaded at.
    pub rules_seen: u64,
    pub locality_cache: HashMap<i64, (Option<String>, Option<String>)>,
}

/// Transport-agnostic hexagonal core (`LocationEngine`) decoupled from HTTP / external protocols.
pub struct LocationEngine<S: EventSink = CompositeSink> {
    pub(super) config: AppConfig,
    pub(super) memory: MemoryStore,
    pub(super) valhalla: RoutingClient,
    pub(super) sink: Arc<S>,
    pub(super) runtime: Arc<RwLock<EngineRuntimeState>>,
    pub(super) traffic: Arc<CachedTrafficService>,
    pub(super) weather_aqi: Arc<CachedWeatherAqiService>,
    pub(super) enrichment: Arc<LazyWebEnrichmentService>,
    pub(super) geocoder: Arc<CachedGeocoderService>,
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
        let valhalla = RoutingClient::from_config(&config, &memory);
        let default_ambient = AmbientContext {
            vehicle: config.runtime.default_vehicle,
            ..AmbientContext::default()
        };
        let runtime = Arc::new(RwLock::new(EngineRuntimeState {
            ambient: default_ambient,
            plan_cache: PlanCache::new(
                config.routing.plan_cache_capacity,
                config.routing.plan_cache_ttl_s,
            ),
            disambiguation_cache: DisambiguationCache::new(
                32,
                config.routing.disambiguation_ttl_s,
            ),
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

    /// A second engine with its own live state (position, route, alerts, plans) over the same
    /// database and data feeds.
    pub fn fork(&self, sink: Arc<S>) -> Self {
        Self::new_with_feeds(
            self.config.clone(),
            self.memory.clone(),
            sink,
            Arc::new(self.traffic.fork()),
            Arc::clone(&self.weather_aqi),
            Arc::clone(&self.enrichment),
            Arc::clone(&self.geocoder),
        )
    }

    /// Whether live traffic can be used, and whether it is on.
    pub fn live_traffic(&self) -> (bool, bool) {
        (self.traffic.is_configured(), self.traffic.is_enabled())
    }

    pub fn set_live_traffic(&self, on: bool) {
        self.traffic.set_on(on);
        if !on && let Ok(mut rt) = self.runtime.write() {
            rt.live_traffic_closures.clear();
        }
    }

    /// Ends guidance and forgets saved plans and pending alerts; the position is kept.
    pub fn clear_trip(&self) {
        if let Ok(mut rt) = self.runtime.write() {
            rt.active_guided_route = None;
            rt.inferred_destination = None;
            rt.pending_alerts.clear();
            rt.plan_cache = PlanCache::new(
                self.config.routing.plan_cache_capacity,
                self.config.routing.plan_cache_ttl_s,
            );
            rt.disambiguation_cache =
                DisambiguationCache::new(32, self.config.routing.disambiguation_ttl_s);
            rt.ambient.destination_label = None;
            rt.ambient.inferred_destination = false;
            rt.ambient.eta_min = None;
            rt.ambient.next_turn = None;
            rt.ambient.next_stop = None;
            if rt.ambient.motion_state == MotionState::MovingGuided {
                rt.ambient.motion_state = MotionState::Stationary;
            }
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

    pub fn valhalla(&self) -> &RoutingClient {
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

        if let (Some(lat), Some(lon)) = (ctx.lat, ctx.lon) {
            let cell_key = lat_lon_to_h3_i64(lat, lon).ok().map(|(_, r10)| r10);
            let cached = cell_key.and_then(|k| {
                self.runtime
                    .read()
                    .ok()
                    .and_then(|rt| rt.locality_cache.get(&k).cloned())
            });
            if let Some((locality, landmark)) = cached {
                ctx.locality = locality;
                ctx.nearest_landmark = landmark;
            } else if let Ok((locality, landmark)) =
                self.memory.nearest_locality_and_landmark(lat, lon).await
            {
                if let Some(k) = cell_key
                    && let Ok(mut rt) = self.runtime.write()
                {
                    if rt.locality_cache.len() >= 128 {
                        rt.locality_cache.clear();
                    }
                    rt.locality_cache
                        .insert(k, (locality.clone(), landmark.clone()));
                }
                ctx.locality = locality;
                ctx.nearest_landmark = landmark;
            }
        }
        ctx
    }

    /// Reads or mutates Private Overlay notes, road avoid rules, or ETA geofences.
    /// Enforces `allow_persistent_writes == false` -> `EngineError::Refused`.
    pub async fn mutate_memory(
        &self,
        mut cmd: MemoryMutation,
        allow_persistent_writes: bool,
    ) -> Result<MemoryResult, EngineError> {
        // "Always avoid <road name>": with no spot or area given, remember the road itself.
        if cmd.op == MemoryOp::AddAvoidRule
            && cmd.lat.is_none()
            && cmd.lon.is_none()
            && cmd.polygon.is_none()
            && let Some(target) = cmd.target.clone()
        {
            let near = self
                .runtime
                .read()
                .ok()
                .and_then(|rt| rt.ambient.lat.zip(rt.ambient.lon))
                .unwrap_or_default();
            let name = road_match::expand_local_alias(&target, near);
            let found = self
                .memory
                .search_roads_fts(&normalize::normalize_road_name(&name), None, 20)
                .await?
                .iter()
                .any(|r| road_match::plausibly_named(&r.name, &name));
            if !found {
                return Err(EngineError::NotFound(format!(
                    "no road named '{target}' is known; drop a pin on the spot to avoid it instead"
                )));
            }
            cmd.target = Some(name);
            cmd.rule_type = Some("avoid_road".to_string());
        }
        let op = cmd.op;
        let res = self
            .memory
            .mutate_memory(cmd, allow_persistent_writes)
            .await?;
        if matches!(op, MemoryOp::SetGeofence | MemoryOp::Delete) {
            self.memory.bump_rules_version();
        }
        Ok(res)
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
                if fix.ts_unix_ms <= prev.ts_unix_ms {
                    return Ok(false);
                }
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
            rt.pending_alerts
                .insert(alert.alert_id.clone(), alert.clone());
        }
        self.sink.emit_alert(alert).await;
    }

    /// Apply a user decision (`approved` / `rejected` / `ignored` / `expired`) to a pending alert.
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
            .ok_or_else(|| {
                EngineError::NotFound(format!("unknown pending alert_id '{alert_id}'"))
            })?;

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

                        // Preserve remaining unvisited scheduled stops + active route constraints.
                        let (preserved_stops, exclude_locations, exclude_polygons, after_sunset, route_prefs) =
                            if let Some(ref r) = active_opt {
                                let rem_stops = remaining_unvisited_stops(r, origin_pt, Some(&poi_id));
                                (
                                    rem_stops,
                                    r.exclude_locations.clone(),
                                    r.exclude_polygons.clone(),
                                    r.after_sunset,
                                    r.route_prefs.clone(),
                                )
                            } else {
                                (Vec::new(), Vec::new(), Vec::new(), false, Vec::new())
                            };

                        let mut waypoints = vec![origin_pt, (poi_lat, poi_lon)];
                        for st in &preserved_stops {
                            if haversine_m(poi_lat, poi_lon, st.lat, st.lon) > 25.0 {
                                waypoints.push((st.lat, st.lon));
                            }
                        }
                        if waypoints
                            .last()
                            .is_none_or(|&(la, lo)| haversine_m(la, lo, dest_pt.0, dest_pt.1) > 25.0)
                        {
                            waypoints.push(dest_pt);
                        }

                        let req_waypoints: Vec<RouteWaypoint> = waypoints
                            .iter()
                            .map(|&(la, lo)| RouteWaypoint::break_pt(la, lo))
                            .collect();

                        if let Ok(mut options) = self
                            .valhalla
                            .route(&RouteRequest {
                                waypoints: req_waypoints,
                                vehicle,
                                alternates: 0,
                                exclude_locations: exclude_locations.clone(),
                                exclude_polygons: exclude_polygons.clone(),
                                after_sunset,
                                route_prefs: route_prefs.clone(),
                            })
                            .await
                            && !options.is_empty()
                        {
                            let chosen = options.remove(0);
                            let duration_min = (chosen.duration_s / 60.0 * 10.0).round() / 10.0;
                            let distance_km = (chosen.distance_km * 10.0).round() / 10.0;
                            let eta_dt = clock::now_at(origin_pt.0, origin_pt.1)
                                + ChronoDuration::seconds(chosen.duration_s.round() as i64);

                            let spliced_stop = SelectedStop {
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
                            };

                            let mut all_stops = Vec::with_capacity(1 + preserved_stops.len());
                            all_stops.push(spliced_stop);
                            for mut st in preserved_stops {
                                st.order = all_stops.len() + 1;
                                all_stops.push(st);
                            }

                            let cum_dist_m = cumulative_polyline_distances(&chosen.points);
                            if let Ok(mut rt) = self.runtime.write() {
                                rt.active_guided_route = Some(ActiveGuidedRoute {
                                    destination_label: dest_label.clone(),
                                    destination: dest_pt,
                                    waypoints,
                                    polyline: chosen.points.clone(),
                                    cum_dist_m,
                                    encoded_polyline6: chosen.encoded_polyline6.clone(),
                                    maneuvers: chosen.rich_maneuvers.clone(),
                                    stops: all_stops.clone(),
                                    vehicle,
                                    duration_min,
                                    distance_km,
                                    route_prefs,
                                    exclude_locations,
                                    exclude_polygons,
                                    after_sunset,
                                });
                                rt.ambient.motion_state = MotionState::MovingGuided;
                                rt.ambient.destination_label = Some(dest_label.clone());
                                rt.ambient.inferred_destination = false;
                                rt.ambient.eta_min = Some(duration_min);
                                rt.ambient.next_turn = None;
                                rt.ambient.next_stop = None;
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
                                selected_stops: all_stops,
                                next_maneuvers: chosen.maneuvers.into_iter().take(5).collect(),
                                maneuvers: chosen.rich_maneuvers,
                                encoded_polyline6: chosen.encoded_polyline6,
                                trips: Vec::new(),
                                range_warning: None,
                                ambient: None,
                                plan_id: None,
                                candidates: Vec::new(),
                                disambiguation: None,
                            });
                            route_summary
                        } else {
                            format!("Approved alert '{}' (route splice unavailable)", alert.title)
                        }
                    } else {
                        format!("Approved alert '{}'", alert.title)
                    }
                } else if alert.event == AlertEventType::OffRoute {
                    let (origin_opt, active_opt, vehicle) = self
                        .runtime
                        .read()
                        .map(|rt| {
                            (
                                rt.latest_gps.as_ref().map(|g| (g.lat, g.lon)),
                                rt.active_guided_route.clone(),
                                rt.ambient.vehicle,
                            )
                        })
                        .unwrap_or((None, None, self.config.runtime.default_vehicle));

                    let fallback_origin = alert
                        .payload
                        .get("lat")
                        .and_then(|v| v.as_f64())
                        .zip(alert.payload.get("lon").and_then(|v| v.as_f64()));

                    if let (Some(origin_pt), Some(active)) = (origin_opt.or(fallback_origin), active_opt) {
                        let rem_stops = remaining_unvisited_stops(&active, origin_pt, None);
                        let mut waypoints = vec![origin_pt];
                        for st in &rem_stops {
                            waypoints.push((st.lat, st.lon));
                        }
                        waypoints.push(active.destination);

                        let req_waypoints: Vec<RouteWaypoint> = waypoints
                            .iter()
                            .map(|&(la, lo)| RouteWaypoint::break_pt(la, lo))
                            .collect();

                        if let Ok(mut options) = self
                            .valhalla
                            .route(&RouteRequest {
                                waypoints: req_waypoints,
                                vehicle,
                                alternates: 0,
                                exclude_locations: active.exclude_locations.clone(),
                                exclude_polygons: active.exclude_polygons.clone(),
                                after_sunset: active.after_sunset,
                                route_prefs: active.route_prefs.clone(),
                            })
                            .await
                            && !options.is_empty()
                        {
                            let chosen = options.remove(0);
                            let duration_min = (chosen.duration_s / 60.0 * 10.0).round() / 10.0;
                            let distance_km = (chosen.distance_km * 10.0).round() / 10.0;
                            let eta_dt = clock::now_at(origin_pt.0, origin_pt.1)
                                + ChronoDuration::seconds(chosen.duration_s.round() as i64);
                            let cum_dist_m = cumulative_polyline_distances(&chosen.points);

                            if let Ok(mut rt) = self.runtime.write() {
                                rt.active_guided_route = Some(ActiveGuidedRoute {
                                    destination_label: active.destination_label.clone(),
                                    destination: active.destination,
                                    waypoints,
                                    polyline: chosen.points.clone(),
                                    cum_dist_m,
                                    encoded_polyline6: chosen.encoded_polyline6.clone(),
                                    maneuvers: chosen.rich_maneuvers.clone(),
                                    stops: rem_stops.clone(),
                                    vehicle,
                                    duration_min,
                                    distance_km,
                                    route_prefs: active.route_prefs.clone(),
                                    exclude_locations: active.exclude_locations.clone(),
                                    exclude_polygons: active.exclude_polygons.clone(),
                                    after_sunset: active.after_sunset,
                                });
                                rt.ambient.motion_state = MotionState::MovingGuided;
                                rt.ambient.eta_min = Some(duration_min);
                                rt.ambient.next_turn = None;
                                rt.ambient.next_stop = None;
                            }

                            let route_summary = format!(
                                "Rerouted to {}: {duration_min:.1} min ({distance_km:.1} km).",
                                active.destination_label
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
                                selected_stops: rem_stops,
                                next_maneuvers: chosen.maneuvers.into_iter().take(5).collect(),
                                maneuvers: chosen.rich_maneuvers,
                                encoded_polyline6: chosen.encoded_polyline6,
                                trips: Vec::new(),
                                range_warning: None,
                                ambient: None,
                                plan_id: None,
                                candidates: Vec::new(),
                                disambiguation: None,
                            });
                            route_summary
                        } else {
                            format!("Approved off-route alert '{}' (reroute unavailable)", alert.title)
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
        let op = cmd.op;
        let res = self.memory.sync_watch(cmd).await?;
        if matches!(op, WatchOp::Set | WatchOp::Remove) {
            self.memory.bump_rules_version();
        }
        Ok(res)
    }

    /// Sub-millisecond Venn road & H3 Res 9 overlap comparison between two cached route candidates.
    pub fn compare_candidates(
        &self,
        req: PlanCompareRequest,
    ) -> Result<PlanCompareResult, EngineError> {
        let plan_id = req.plan_id.trim();
        if plan_id.is_empty() {
            return Err(EngineError::BadArgs("plan_id is required".to_string()));
        }
        let now = Utc::now().timestamp();
        let plan = self
            .runtime
            .write()
            .map_err(|_| EngineError::Internal(anyhow::anyhow!("runtime lock poisoned")))?
            .plan_cache
            .get(plan_id, now)
            .ok_or_else(|| {
                EngineError::NotFound(format!("plan '{plan_id}' not found or expired"))
            })?;
        compare_cached_candidates(&plan, &req.candidate_a, &req.candidate_b)
    }

    /// Promote a cached candidate route (`plan_id` + `candidate_id`) without re-calling Valhalla.
    pub fn select_candidate(&self, req: PlanSelectRequest) -> Result<SpatialResult, EngineError> {
        let plan_id = req.plan_id.trim();
        let candidate_id = req.candidate_id.trim();
        if plan_id.is_empty() || candidate_id.is_empty() {
            return Err(EngineError::BadArgs(
                "plan_id and candidate_id are required".to_string(),
            ));
        }

        let now = Utc::now().timestamp();
        let plan = self
            .runtime
            .write()
            .map_err(|_| EngineError::Internal(anyhow::anyhow!("runtime lock poisoned")))?
            .plan_cache
            .get(plan_id, now)
            .ok_or_else(|| {
                EngineError::NotFound(format!("plan '{plan_id}' not found or expired"))
            })?;

        let chosen = plan
            .candidates
            .iter()
            .find(|c| c.candidate_id.eq_ignore_ascii_case(candidate_id))
            .ok_or_else(|| {
                EngineError::NotFound(format!(
                    "candidate '{candidate_id}' not found in plan '{plan_id}'"
                ))
            })?;

        let duration_min = (chosen.adjusted_duration_min * 10.0).round() / 10.0;
        let distance_km = (chosen.distance_km * 10.0).round() / 10.0;
        let eta_dt = clock::now_at(plan.origin.0, plan.origin.1)
            + ChronoDuration::seconds((duration_min * 60.0).round() as i64);

        if req.start_guidance {
            let mut waypoints = vec![plan.origin];
            for s in &plan.selected_stops {
                waypoints.push((s.lat, s.lon));
            }
            waypoints.push(plan.destination);
            let cum_dist_m = cumulative_polyline_distances(&chosen.option.points);

            if let Ok(mut rt) = self.runtime.write() {
                rt.active_guided_route = Some(ActiveGuidedRoute {
                    destination_label: plan.destination_label.clone(),
                    destination: plan.destination,
                    waypoints,
                    polyline: chosen.option.points.clone(),
                    cum_dist_m,
                    encoded_polyline6: chosen.option.encoded_polyline6.clone(),
                    maneuvers: chosen.option.rich_maneuvers.clone(),
                    stops: plan.selected_stops.clone(),
                    vehicle: plan.vehicle,
                    duration_min,
                    distance_km,
                    route_prefs: plan.route_prefs.clone(),
                    exclude_locations: plan.exclude_locations.clone(),
                    exclude_polygons: plan.exclude_polygons.clone(),
                    after_sunset: plan.after_sunset,
                });
                rt.ambient.motion_state = MotionState::MovingGuided;
                rt.ambient.destination_label = Some(plan.destination_label.clone());
                rt.ambient.inferred_destination = false;
                rt.ambient.eta_min = Some(duration_min);
                rt.ambient.vehicle = plan.vehicle;
                rt.ambient.next_turn = None;
                rt.ambient.next_stop = None;
            }
        }

        let summaries = plan
            .candidates
            .iter()
            .map(|c| c.to_summary(self.config.agent_output.include_candidate_polylines))
            .collect();

        let summary = format!(
            "Selected {} ({}) to {}: {:.0} min ({:.1} km){}.",
            chosen.candidate_id,
            chosen.profile_label,
            plan.destination_label,
            duration_min,
            distance_km,
            if req.start_guidance {
                " — guidance started"
            } else {
                ""
            }
        );

        Ok(SpatialResult {
            ok: true,
            action: IntentAction::Route,
            vehicle: plan.vehicle,
            feasible: true,
            summary,
            total_duration_min: duration_min,
            total_distance_km: distance_km,
            eta_local: Some(eta_dt.format("%H:%M").to_string()),
            recommended_depart_local: None,
            hazards_avoided: plan.hazards_avoided.clone(),
            selected_stops: plan.selected_stops.clone(),
            next_maneuvers: chosen.option.maneuvers.iter().take(5).cloned().collect(),
            maneuvers: chosen.option.rich_maneuvers.clone(),
            encoded_polyline6: chosen.option.encoded_polyline6.clone(),
            trips: Vec::new(),
            range_warning: None,
            ambient: None,
            plan_id: Some(plan.plan_id),
            candidates: summaries,
            disambiguation: None,
        })
    }

    /// Resolve a stationary disambiguation prompt (`disambiguation_token` + `option_id`) and
    /// immediately execute the deferred spatial intent with the confirmed coordinates.
    pub async fn resolve_disambiguation(
        &self,
        req: ResolveDisambiguationRequest,
    ) -> Result<SpatialResult, EngineError> {
        let token = req.disambiguation_token.trim();
        let option_id = req.option_id.trim();
        if token.is_empty() || option_id.is_empty() {
            return Err(EngineError::BadArgs(
                "disambiguation_token and option_id are required".to_string(),
            ));
        }

        let now = Utc::now().timestamp();
        let pending = self
            .runtime
            .write()
            .map_err(|_| EngineError::Internal(anyhow::anyhow!("runtime lock poisoned")))?
            .disambiguation_cache
            .take(token, now)
            .ok_or_else(|| {
                EngineError::NotFound(format!(
                    "disambiguation_token '{token}' not found or expired"
                ))
            })?;

        let chosen = pending
            .options
            .iter()
            .find(|o| o.option_id.eq_ignore_ascii_case(option_id))
            .ok_or_else(|| {
                EngineError::BadArgs(format!(
                    "option_id '{option_id}' not found in disambiguation prompt"
                ))
            })?;

        let resolved = ResolvedPlace {
            label: match &chosen.locality {
                Some(loc) if !loc.is_empty() => format!("{} ({loc})", chosen.name),
                _ => chosen.name.clone(),
            },
            lat: chosen.lat,
            lon: chosen.lon,
            personal_note: String::new(),
            from_private_overlay: false,
        };

        let vehicle = pending
            .intent
            .vehicle
            .unwrap_or(self.config.runtime.default_vehicle);
        let (origin_override, dest_override) = if pending.field == "origin" {
            (Some(resolved), None)
        } else {
            (None, Some(resolved))
        };

        let budget_ms = self.config.routing.total_plan_budget_ms.max(1);
        tokio::time::timeout(
            Duration::from_millis(budget_ms),
            self.execute_routing_intent_with_overrides(
                &pending.intent,
                vehicle,
                origin_override,
                dest_override,
            ),
        )
        .await
        .map_err(|_| {
            EngineError::Unavailable(format!(
                "spatial plan exceeded latency budget of {budget_ms} ms"
            ))
        })?
    }

    /// Single-shot declarative spatial intent compiler with end-to-end latency budget enforcement.
    pub async fn execute(&self, intent: SpatialIntent) -> Result<SpatialResult, EngineError> {
        let budget_ms = self.config.routing.total_plan_budget_ms.max(1);
        tokio::time::timeout(Duration::from_millis(budget_ms), self.execute_inner(intent))
            .await
            .map_err(|_| {
                EngineError::Unavailable(format!(
                    "spatial plan exceeded latency budget of {budget_ms} ms"
                ))
            })?
    }

    async fn execute_inner(&self, intent: SpatialIntent) -> Result<SpatialResult, EngineError> {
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
        let stop_suffix = if let Some(ref stop) = ambient.next_stop {
            format!(
                "; stop {}/{}: {} in {:.0} m",
                stop.order, stop.total_stops, stop.name, stop.distance_m
            )
        } else {
            String::new()
        };
        let summary = format!(
            "State {:?} near {loc_desc} at {:.1} km/h{}{turn_suffix}{stop_suffix}",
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
            plan_id: None,
            candidates: Vec::new(),
            disambiguation: None,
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
            plan_id: None,
            candidates: Vec::new(),
            disambiguation: None,
        })
    }

    pub(super) async fn load_overlay_map_for_pois(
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

    pub(super) async fn resolve_origin(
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

    pub(super) async fn resolve_destination(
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

    pub(super) async fn resolve_place_text(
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

        let alias = bias.map(|near| road_match::expand_local_alias(text, near));
        let text = alias.as_deref().unwrap_or(text);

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

        // Priority 2: Local SQLite FTS5 over osm_pois
        // An exact name first: "Jamshedpur" is the city, though its airport is nearer.
        let mut fts_hits = self.memory.search_pois_fts(text, None, bias, 20).await?;
        fts_hits.retain(|p| road_match::plausibly_named(&p.name, text));
        let best = fts_hits.into_iter().min_by_key(|p| normalize::name_rank(&p.name, text));
        if let Some(best) = best {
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

        // Priority 3: Local SQLite FTS5 over osm_roads (e.g., if user asks to route to a named road)
        let norm_road = normalize::normalize_road_name(text);
        if !norm_road.is_empty() {
            // Many towns share road names, so take the matching road nearest to the user.
            let road_hits = self.memory.search_roads_fts(&norm_road, None, 200).await?;
            let away = |r: &crate::types::OsmRoad| {
                bias.map_or(0.0, |(lat, lon)| haversine_m(lat, lon, r.centroid_lat, r.centroid_lon))
            };
            if let Some(best_road) = road_hits
                .into_iter()
                .filter(|r| road_match::plausibly_named(&r.name, text))
                .min_by(|a, b| away(a).total_cmp(&away(b)))
            {
                return Ok(ResolvedPlace {
                    label: best_road.name,
                    lat: best_road.centroid_lat,
                    lon: best_road.centroid_lon,
                    personal_note: String::new(),
                    from_private_overlay: false,
                });
            }
        }

        // Priority 4: Lazy Geocoder Fallback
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
            "could not resolve place '{text}' in private_overlay, local osm_pois, osm_roads, or geocoder"
        )))
    }

    pub(super) async fn compute_time_slot_adjustment(
        &self,
        intent: &SpatialIntent,
        at: (f64, f64),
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

        let target_dt = parse_local_time_or_datetime(raw, clock::now_at(at.0, at.1)).ok_or_else(|| {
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

    /// Stationary-only place disambiguation check (Doc 06):
    /// Only triggers when `motion_state == Stationary`, the query is not coordinates / `live_gps` /
    /// an exact `private_overlay` label, and the top-2 distinct POI hits (>250 m apart) have a
    /// confidence gap `<= config.routing.clarification_confidence_gap`.
    pub(super) async fn check_stationary_disambiguation(
        &self,
        field: &str,
        raw_text: Option<&str>,
        bias: Option<(f64, f64)>,
        intent: &SpatialIntent,
    ) -> Result<Option<DisambiguationPrompt>, EngineError> {
        let motion_state = self
            .runtime
            .read()
            .map(|rt| rt.ambient.motion_state)
            .unwrap_or(MotionState::Stationary);
        if motion_state != MotionState::Stationary {
            return Ok(None);
        }

        let Some(text) = raw_text.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(None);
        };
        if text.eq_ignore_ascii_case("live_gps") || parse_lat_lon(text).is_some() {
            return Ok(None);
        }
        if self.memory.find_overlay_by_label(text).await?.is_some() {
            return Ok(None);
        }

        // A local alias names one specific road, so there is nothing to ask about.
        if bias.is_some_and(|near| road_match::expand_local_alias(text, near) != text) {
            return Ok(None);
        }

        let mut hits = self.memory.search_pois_fts(text, None, bias, 6).await?;
        hits.retain(|p| road_match::plausibly_named(&p.name, text));
        if hits.len() < 2 {
            return Ok(None);
        }

        let q_lower = text.to_lowercase();
        let mut scored: Vec<(f64, OsmPoi, Option<f64>)> = hits
            .into_iter()
            .map(|p| {
                let name_l = p.name.to_lowercase();
                let base = if name_l == q_lower {
                    0.95
                } else if name_l.starts_with(&q_lower) || name_l.contains(&q_lower) {
                    0.85
                } else {
                    0.70
                };
                let dist_km = bias.map(|(blat, blon)| haversine_m(blat, blon, p.lat, p.lon) / 1000.0);
                let prox_penalty = dist_km.map(|d| (d / 200.0).min(0.15)).unwrap_or(0.0);
                let conf = ((base - prox_penalty).clamp(0.1, 1.0) * 100.0).round() / 100.0;
                (conf, p, dist_km)
            })
            .collect();
        scored.sort_by(|a, b| b.0.total_cmp(&a.0));

        // Keep geographically distinct candidates (>= 250 m apart).
        let mut distinct: Vec<(f64, OsmPoi, Option<f64>)> = Vec::new();
        for item in scored {
            if distinct.iter().all(|(_, existing, _)| {
                let apart = haversine_m(existing.lat, existing.lon, item.1.lat, item.1.lon);
                apart >= 250.0 && !(apart < 1000.0 && is_same_place(existing, &item.1))
            }) {
                distinct.push(item);
                if distinct.len() >= 3 {
                    break;
                }
            }
        }
        if distinct.len() < 2 {
            return Ok(None);
        }

        // "Jamshedpur" is the city, not its airport or a college with the city in its name.
        let exact = |p: &OsmPoi| p.name.eq_ignore_ascii_case(text);
        if distinct[0].1.category == "place"
            && exact(&distinct[0].1)
            && !distinct[1..].iter().any(|(_, p, _)| exact(p))
        {
            return Ok(None);
        }

        // Someone standing in "Chaputoli" does not mean the other one 29 km away.
        let km = |i: usize| distinct[i].2.unwrap_or(f64::INFINITY);
        if distinct[0].1.category == "place"
            && exact(&distinct[0].1)
            && km(0) < 1.0
            && (1..distinct.len()).all(|i| km(i) > 5.0 || !exact(&distinct[i].1))
        {
            return Ok(None);
        }

        // The mall in this town, not its namesake in another one.
        if exact(&distinct[0].1)
            && km(0) < 25.0
            && (1..distinct.len()).all(|i| km(i) > 25.0 && km(i) > 5.0 * km(0))
        {
            return Ok(None);
        }

        let gap = (distinct[0].0 - distinct[1].0).abs();
        if gap > self.config.routing.clarification_confidence_gap {
            return Ok(None);
        }

        let options: Vec<DisambiguationCandidate> = distinct
            .into_iter()
            .enumerate()
            .map(|(idx, (conf, poi, dist_km))| DisambiguationCandidate {
                option_id: format!("opt_{}", idx + 1),
                name: poi.name,
                category: poi.category,
                locality: extract_locality_from_tags(&poi.raw_tags_json),
                lat: poi.lat,
                lon: poi.lon,
                distance_km: dist_km.map(|d| (d * 10.0).round() / 10.0),
                confidence: conf,
            })
            .collect();

        let labels: Vec<String> = options
            .iter()
            .enumerate()
            .map(|(i, o)| match (&o.locality, o.distance_km) {
                (Some(loc), Some(d)) => format!("{}) {} in {} ({:.1} km)", i + 1, o.name, loc, d),
                (Some(loc), None) => format!("{}) {} in {}", i + 1, o.name, loc),
                (None, Some(d)) => format!("{}) {} ({:.1} km)", i + 1, o.name, d),
                (None, None) => format!("{}) {}", i + 1, o.name),
            })
            .collect();
        let prompt_text = format!(
            "Multiple matches for '{text}' ({field}): {}. Which one did you mean?",
            labels.join("; ")
        );

        let token = format!("disambig_{}", Uuid::new_v4().simple());
        let now = Utc::now().timestamp();
        let ttl_s = self.config.routing.disambiguation_ttl_s.max(30);
        if let Ok(mut rt) = self.runtime.write() {
            rt.disambiguation_cache.insert(
                PendingDisambiguation {
                    token: token.clone(),
                    field: field.to_string(),
                    query: text.to_string(),
                    intent: intent.clone(),
                    options: options.clone(),
                    expires_at: now + ttl_s,
                },
                now,
            );
        }

        Ok(Some(DisambiguationPrompt {
            disambiguation_token: token,
            field: field.to_string(),
            query: text.to_string(),
            options,
            prompt: prompt_text,
        }))
    }
}

fn remaining_unvisited_stops(
    active: &ActiveGuidedRoute,
    rider_pos: (f64, f64),
    exclude_osm_id: Option<&str>,
) -> Vec<SelectedStop> {
    if active.stops.is_empty() {
        return Vec::new();
    }
    let fallback_cum: Vec<f64>;
    let cum_dist: &[f64] = if active.cum_dist_m.len() == active.polyline.len() && active.polyline.len() >= 2 {
        &active.cum_dist_m
    } else if active.polyline.len() >= 2 {
        fallback_cum = cumulative_polyline_distances(&active.polyline);
        &fallback_cum
    } else {
        return active
            .stops
            .iter()
            .filter(|s| exclude_osm_id != Some(s.osm_id.as_str()))
            .filter(|s| haversine_m(rider_pos.0, rider_pos.1, s.lat, s.lon) > 65.0)
            .cloned()
            .collect();
    };

    let (rider_along_m, _, _) =
        project_along_polyline_windowed(rider_pos.0, rider_pos.1, &active.polyline, cum_dist, None);
    let mut out = Vec::new();
    for st in &active.stops {
        if exclude_osm_id == Some(st.osm_id.as_str()) {
            continue;
        }
        let direct_m = haversine_m(rider_pos.0, rider_pos.1, st.lat, st.lon);
        if direct_m <= 65.0 {
            continue;
        }
        let (stop_along_m, _, _) =
            project_along_polyline_windowed(st.lat, st.lon, &active.polyline, cum_dist, None);
        if stop_along_m + 55.0 >= rider_along_m {
            let mut cloned = st.clone();
            cloned.order = out.len() + 1;
            out.push(cloned);
        }
    }
    out
}

fn extract_locality_from_tags(raw_tags_json: &str) -> Option<String> {
    let parsed: serde_json::Value = serde_json::from_str(raw_tags_json).ok()?;
    for key in ["addr:suburb", "addr:neighbourhood", "addr:district", "addr:city"] {
        if let Some(val) = parsed.get(key).and_then(|v| v.as_str()) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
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
                    let severity_rank = if entry.tags.iter().any(|t| {
                        t.eq_ignore_ascii_case("waterlogged_rain")
                            || t.eq_ignore_ascii_case("closure")
                    }) {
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

    let mut locations =
        Vec::with_capacity(point_candidates.len().min(MAX_VALHALLA_EXCLUDE_LOCATIONS));
    for (_, _, coord, label) in point_candidates
        .into_iter()
        .take(MAX_VALHALLA_EXCLUDE_LOCATIONS)
    {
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

/// `now`: the current time where the trip is.
pub(super) fn parse_local_time_or_datetime(
    raw: &str,
    now: DateTime<FixedOffset>,
) -> Option<NaiveDateTime> {
    let trimmed = raw.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.with_timezone(now.offset()).naive_local());
    }
    if let Ok(dt) = NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M:%S") {
        return Some(dt);
    }
    if let Ok(dt) = NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M") {
        return Some(dt);
    }
    if let Ok(t) = NaiveTime::parse_from_str(trimmed, "%H:%M") {
        let today = now.date_naive();
        return Some(today.and_time(t));
    }
    if let Ok(t) = NaiveTime::parse_from_str(trimmed, "%H:%M:%S") {
        let today = now.date_naive();
        return Some(today.and_time(t));
    }
    None
}

pub(super) fn sample_route_points(points: &[(f64, f64)], max_samples: usize) -> Vec<(f64, f64)> {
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

/// OSM often maps one large site twice (e.g. the airport area and its terminal) with the same
/// words in a different order; such pairs are not worth asking the user to choose between.
fn is_same_place(a: &OsmPoi, b: &OsmPoi) -> bool {
    let words = |name: &str| {
        let mut w: Vec<String> = name
            .to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|t| !t.is_empty())
            .map(ToString::to_string)
            .collect();
        w.sort();
        w
    };
    a.category == b.category && words(&a.name) == words(&b.name)
}
