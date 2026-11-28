use std::f64::consts::PI;

use crate::ports::{EngineError, EventSink};
use crate::types::{
    RoutePreference, RouteWaypoint, SpatialIntent, VehicleProfile, bearing_deg, haversine_m,
    project_point,
};
use crate::valhalla::{RouteRequest, ValhallaRouteOption};

use super::LocationEngine;

/// Check whether a destination string is empty or a round-trip/return-to-origin sentinel.
pub fn is_round_trip_dest_sentinel(dest: Option<&str>) -> bool {
    let Some(raw) = dest else {
        return true;
    };
    let lc = raw.trim().to_lowercase();
    lc.is_empty()
        || matches!(
            lc.as_str(),
            "round trip"
                | "round_trip"
                | "roundtrip"
                | "loop"
                | "back here"
                | "here"
                | "origin"
                | "start"
                | "same"
                | "current location"
                | "my location"
                | "return"
        )
}

/// Detect whether the intent asks for a round-trip or target-distance loop back to origin.
pub fn is_round_trip_request(intent: &SpatialIntent, prefs: &[RoutePreference]) -> bool {
    if prefs.contains(&RoutePreference::RoundTrip) || intent.target_distance_km.is_some() {
        return true;
    }
    if let Some(dest) = intent.destination.as_deref()
        && !dest.trim().is_empty()
        && is_round_trip_dest_sentinel(Some(dest))
    {
        return true;
    }
    if let (Some(orig), Some(dest)) = (intent.origin.as_deref(), intent.destination.as_deref()) {
        let ol = orig.trim().to_lowercase();
        let dl = dest.trim().to_lowercase();
        if !ol.is_empty() && ol == dl {
            return true;
        }
    }
    false
}

/// Compute target loop distance in km from `target_distance_km` or `time_budget_min` + vehicle speed.
pub fn target_loop_distance_km(intent: &SpatialIntent, vehicle: VehicleProfile) -> Option<f64> {
    if let Some(km) = intent.target_distance_km
        && km.is_finite()
        && km > 0.2
    {
        return Some(km.clamp(0.5, 100.0));
    }
    if let Some(mins) = intent.time_budget_min
        && mins.is_finite()
        && mins > 2.0
    {
        let speed_kph = match vehicle {
            VehicleProfile::Walk => 4.8,
            VehicleProfile::Run => 9.5,
            VehicleProfile::TwoWheeler => 24.0,
            VehicleProfile::Car => 28.0,
        };
        return Some(((mins / 60.0) * speed_kph).clamp(0.5, 100.0));
    }
    None
}

impl<S: EventSink> LocationEngine<S> {
    /// Generate a calibrated triangular loop returning to `origin` for a target distance (`target_km`).
    /// Runs 1 radius-scaling retry if the first Valhalla loop deviates from `target_km` by > 20%.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn build_calibrated_loop_route(
        &self,
        origin: (f64, f64),
        target_km: f64,
        vehicle: VehicleProfile,
        prefs: &[RoutePreference],
        exclude_locations: &[(f64, f64)],
        exclude_polygons: &[Vec<[f64; 2]>],
        after_sunset: bool,
    ) -> Result<(ValhallaRouteOption, Option<String>), EngineError> {
        let scenic = prefs.contains(&RoutePreference::Scenic);
        let base_bearing = self.pick_loop_bearing(origin, target_km, scenic).await;

        // Road network circuity factor ~1.35: perimeter of 3-point triangle with radius R is ~5.2*R,
        // and road length is ~1.35 * 5.2 * R ≈ 7.0 * R, or R = target_m / (2 * PI * 1.35).
        let mut radius_m = (target_km * 1000.0) / (2.0 * PI * 1.35);
        radius_m = radius_m.clamp(120.0, 25_000.0);

        let mut best_route = self
            .route_loop_at_radius(
                origin,
                base_bearing,
                radius_m,
                vehicle,
                prefs,
                exclude_locations,
                exclude_polygons,
                after_sunset,
            )
            .await?;

        let actual_km = best_route.distance_km.max(0.05);
        let rel_err = (actual_km - target_km).abs() / target_km;
        if rel_err > 0.20 {
            let scale = (target_km / actual_km).clamp(0.4, 2.2);
            let adjusted_r = (radius_m * scale).clamp(100.0, 30_000.0);
            if let Ok(candidate) = self
                .route_loop_at_radius(
                    origin,
                    base_bearing,
                    adjusted_r,
                    vehicle,
                    prefs,
                    exclude_locations,
                    exclude_polygons,
                    after_sunset,
                )
                .await
            {
                let cand_err = (candidate.distance_km - target_km).abs();
                let prev_err = (best_route.distance_km - target_km).abs();
                if cand_err < prev_err {
                    best_route = candidate;
                }
            }
        }

        let note = Some(format!(
            "calibrated loop targeting {target_km:.1} km (actual {:.1} km)",
            best_route.distance_km
        ));
        Ok((best_route, note))
    }

    #[allow(clippy::too_many_arguments)]
    async fn route_loop_at_radius(
        &self,
        origin: (f64, f64),
        base_bearing: f64,
        radius_m: f64,
        vehicle: VehicleProfile,
        prefs: &[RoutePreference],
        exclude_locations: &[(f64, f64)],
        exclude_polygons: &[Vec<[f64; 2]>],
        after_sunset: bool,
    ) -> Result<ValhallaRouteOption, EngineError> {
        let p1 = project_point(origin.0, origin.1, base_bearing, radius_m);
        let p2 = project_point(
            origin.0,
            origin.1,
            (base_bearing + 100.0) % 360.0,
            radius_m * 0.92,
        );
        let snap_r = ((radius_m * 0.25).round() as u32).clamp(60, 400);

        let req = RouteRequest {
            waypoints: vec![
                RouteWaypoint::break_pt(origin.0, origin.1),
                RouteWaypoint::through(p1.0, p1.1, Some(snap_r)),
                RouteWaypoint::through(p2.0, p2.1, Some(snap_r)),
                RouteWaypoint::break_pt(origin.0, origin.1),
            ],
            vehicle,
            alternates: 0,
            exclude_locations: exclude_locations.to_vec(),
            exclude_polygons: exclude_polygons.to_vec(),
            after_sunset,
            route_prefs: prefs.to_vec(),
        };

        let mut opts = self.valhalla.route(&req).await?;
        Ok(opts.remove(0))
    }

    async fn pick_loop_bearing(&self, origin: (f64, f64), target_km: f64, scenic: bool) -> f64 {
        if scenic {
            let search_m = (target_km * 400.0).clamp(1_000.0, 12_000.0);
            let d_lat = search_m / 111_320.0;
            let d_lon = d_lat / origin.0.to_radians().cos().abs().max(0.2);
            if let Ok(parks) = self
                .memory
                .query_pois_by_bbox(
                    origin.0 - d_lat,
                    origin.0 + d_lat,
                    origin.1 - d_lon,
                    origin.1 + d_lon,
                    vec!["park".to_string(), "landmark".to_string()],
                    30,
                )
                .await
                && let Some(best_park) = parks.into_iter().min_by(|a, b| {
                    let da = haversine_m(origin.0, origin.1, a.lat, a.lon);
                    let db = haversine_m(origin.0, origin.1, b.lat, b.lon);
                    da.total_cmp(&db)
                })
                && haversine_m(origin.0, origin.1, best_park.lat, best_park.lon) > 150.0
            {
                return bearing_deg(origin.0, origin.1, best_park.lat, best_park.lon);
            }
        }
        // Default northeast bearing (45 deg)
        45.0
    }
}
