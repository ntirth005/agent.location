# 04 — Mobile Telemetry, Lookahead Radar, 3-Tier Traffic & Lazy Enrichment

> **Goal:** Specify how mobile GPS/IMU data enters `locationd`, how the Lookahead Radar infers destinations and emits/withdraws alerts through `EventSink`, and how 3-tier traffic, Open-Meteo rain/AQI, lazy web enrichment, and geofences operate behind clean Rust traits.

---

## 1. Mobile Telemetry Intake (`src/telemetry.rs`)

Runs inside the same `axum 0.8` server on `config.server.bind_addr` (intended for private LAN or Tailscale mesh).

### 1.1 Authentication & Endpoints
Every request **MUST** include `Authorization: Bearer <config.server.bearer_token>` (constant-time comparison; reject with `401 Unauthorized`).
* **`POST /v1/telemetry`** — Accepts a single `TelemetryFix` JSON object or a JSON array batch.
* **`GET /v1/telemetry/ws`** — Persistent WebSocket stream receiving `TelemetryFix` JSON frames every 3–5 seconds.

### 1.2 Telemetry Payload Schema
```json
{
  "device_id": "phone_primary",
  "ts_unix_ms": 1795678900000,
  "lat": 19.076012,
  "lon": 72.877741,
  "accuracy_m": 8.5,
  "speed_mps": 11.2,
  "heading_deg": 352.0,
  "vehicle_hint": "two_wheeler",
  "imu": {
    "accel_z_peak_g": 1.42,
    "gyro_z_dps": 2.1
  }
}
```
* **Filtering Rules:**
  * Discard fixes where `accuracy_m > config.radar.max_gps_accuracy_m` (default 75 m).
  * Reject impossible teleportation jumps ($> 60\text{ m/s}$ for road vehicles) and duplicate/out-of-order timestamps.
  * `imu` is optional (ignored in Phase 1; consumed in Phase 2).

---

## 2. Real-Time Lookahead Radar (`src/radar.rs`)

The Radar runs as an async actor receiving validated fixes via `tokio::sync::mpsc::channel(64)` and pushing outputs exclusively to `Arc<dyn EventSink>`.

### 2.1 Motion State Machine
* **`STATIONARY`:** Speed $< 1.0\text{ m/s}$ for $> 90\text{ s}$. Closes active trip, commits compressed H3 trail to `habit_trips`, writes a compact summary row to `trip_log`, auto-upserts `"last_parked"` in `private_overlay` when ending a `two_wheeler` or `car` trip, logs regret ratio (Phase 2), and calls `sink.publish_ambient(...)`.
* **`MOVING_GUIDED`:** Active route set via `LocationEngine::execute` (`start_guidance: true`) or spliced via `resolve_alert`.
* **`MOVING_FREE_ROAM`:** Moving ($> 2.0\text{ m/s}$ for $> 30\text{ s}$) with no explicit destination.

### 2.2 Per-Tick Pipeline (Target Latency: $< 20\text{ ms}$)
1. **Map-Matching (Throttled):** Every 10 seconds (or 150 m moved), call Valhalla `/trace_attributes` (`shape_match: "map_snap"`) with the last 5 fixes to get snapped road name, OSM `way_id`, and heading.
2. **Offline Speed Learning (Tier 2 Traffic):** Update `edge_speed_history` per matched `way_id` using EWMA ($\alpha = 0.25$):
   $$v_{\text{new}} = 0.25 \cdot v_{\text{observed}} + 0.75 \cdot v_{\text{prev}}$$
3. **Windowed Projection, Dynamic ETA, Turn Guidance & Off-Route Detection (`src/navigation.rs`, when `MOVING_GUIDED`):**
   * Precomputes cumulative vertex distances (`cum_dist_m`) once when a route is activated or spliced, and projects each GPS fix in $O(1)$ around `last_projected_idx` (`project_along_polyline_windowed`, with hint-proximity tie-breaking within `5 m` so self-intersecting loops never jump prematurely to the return leg, falling back to a global scan only when cross-track error exceeds threshold).
   * Decrements `AmbientContext.eta_min` dynamically on every tick from exact remaining along-route distance rather than holding the initial static trip estimate.
   * Tracks `off_route_streak`: when moving and `cross_track_m > config.radar.off_route_threshold_m` (default `75 m`) for `off_route_consecutive_ticks` (default `2`) consecutive fixes, emits a deterministic UUIDv5 `OFF_ROUTE` alert (`requires_action: true`, options `["Yes, reroute", "Keep going"]`); automatically withdraws it if the rider returns onto the active polyline.
   * Assigns vehicle- and sharpness-aware target turn speeds (`two_wheeler` / `car`: `15 km/h` for sharp/U-turns, `20 km/h` for left/right/roundabout turns, `35 km/h` for slight turns/ramps, `5 km/h` for arrival; `None` for `walk`/`run`).
   * Computes a dynamic braking envelope from live speed $v$:
     $$d_{\text{brake}} = \frac{\max(0, v^2 - v_{\text{turn}}^2)}{2 \cdot a_{\text{comfort}}}$$
     using comfortable dry deceleration $a_{\text{comfort}} = 1.8\text{ m/s}^2$ (`two_wheeler`) or $2.2\text{ m/s}^2$ (`car`), scaled by a $0.72\times$ wet-road traction multiplier whenever `rain_hazard_active == true`, plus a $4.5\text{ s}$ reaction + voice-preview window.
   * Updates `AmbientContext.next_turn` (`UpcomingTurn`) including back-to-back turn lookahead (`then_direction` when a follow-up maneuver lies within `250 m`) and `AmbientContext.next_stop` (`UpcomingStop`) for scheduled waypoints.
   * Emits deterministic UUIDv5 `NAVIGATION_CUE` alerts (`"{trip_id}:NAVIGATION_CUE:maneuver_{index}:{stage}"`, `requires_action: false`) across stages `prepare`, `slow_down`, `turn_now`, and `arrived`, escalating urgency from `"timely_window"` to `"critical_interrupt"` if live speed leaves a tight braking margin. Automatically withdraws prior maneuver cues via `sink.withdraw_alert(..., "passed_turn")` (or `"route_updated"` on route change/splice).
4. **Silent Ambient Context Publish:** Every 15 seconds while moving (or immediately on state transitions like `rain_hazard` flipping), call `sink.publish_ambient(snapshot)` carrying motion state, vehicle, speed, current road, nearest `locality` and `nearest_landmark` (resolved via SQL category-filtered queries and cached in RAM by H3 Res 10 cell), active/inferred destination, live `eta_min`, `next_turn`/`next_stop` (when guided), rain hazard flag, and `hands_free_recommended: speed_kph > 15`.
5. **Zero-Input Destination Inference (`MOVING_FREE_ROAM`):**
   * After $\ge 4$ distinct H3 Res 9 cells ($\sim 60\text{--}90\text{ s}$), query `habit_trips` matching `(origin_h3_8, time_bucket ± 2, weekday_mask)`.
   * For each candidate trip $i$, compute prefix overlap $O_i = \frac{|P_{\text{live}} \cap P_{\text{hist},i}|}{|P_{\text{live}}|}$ and Bayesian posterior weight over overlapping candidates:
     $$\text{posterior}_i = \frac{O_i \cdot \text{trip\_count}_i}{\sum_{j} O_j \cdot \text{trip\_count}_j}, \quad \text{confidence}_i = O_i \cdot \text{posterior}_i$$
     *(Normalizing by overlap-weighted counts prevents two equally frequent diverging commutes from being permanently capped at $0.50$ once the live trajectory diverges onto one branch.)*
   * At `O_i >= 0.75` and `confidence_i >= 0.75`, lock `inferred_destination`, project a silent Valhalla route corridor, and emit a `TRIP_INFERRED` alert (`urgency: "silent_log"`).
6. **Lookahead Corridor Projection:**
   * Guided or inferred destination: slice the active polyline forward from `last_projected_idx` up to `corridor_lookahead_m` (1,500 m) into H3 Res 9 cells + 1-ring disk.
   * Free-roam: project forward cone (`heading_deg ± 30°`, `free_roam_lookahead_m = 1,000 m`) into H3 Res 9 cells.
7. **Watch Intersection, Freshness & Stale Withdrawal:**
   * Read non-expired `active_watches` from the write-invalidated in-memory watch cache. If empty, skip POI lookups completely.
   * Intersect corridor H3 cells with `osm_pois` + `private_overlay`. Verify exact detour $\le$ `max_detour_m` and `poi_cooldown_min` (45 min).
   * Check `web_cache` (async lazy lookup on miss, 2.5 s timeout). If not confirmed closed, emit `CORRIDOR_MATCH` via `sink.emit_alert(...)` with:
     * Deterministic UUIDv5 `alert_id` over `"{trip_id}:CORRIDOR_MATCH:{watch_id}:{poi_id}"`
     * `expires_at = now + 120`, `urgency = "timely_window"`, and `spoken_brief` ($\le 12$ words)
   * **Automatic Stale Withdrawal:** Track active unanswered `CORRIDOR_MATCH` alerts with their POI coordinates. Compute the signed along-track projection of `(poi - user)` onto the user's unit heading vector (in meters). When the POI is behind the user (`along_track_m < -200.0`) or `now >= expires_at` before `resolve_alert` arrives, call `sink.withdraw_alert(&alert_id, "passed_poi")` (or `"expired"`).
8. **Closed-Loop Resolution (`LocationEngine::resolve_alert`):**
   * `outcome == "approved"` on `CORRIDOR_MATCH` $\implies$ immediately splice the POI ahead of remaining unvisited stops into the active Valhalla route while preserving saved `route_prefs`, `exclude_locations`, `exclude_polygons`, and vehicle profile, update `MOVING_GUIDED`, and return the revised ETA summary.
   * `outcome == "approved"` on `OFF_ROUTE` $\implies$ reroute from the live GPS position through remaining unvisited stops to the active destination while preserving all saved trip constraints.
   * `outcome == "rejected"` $\implies$ suppress that `poi_id` for 4 hours for the current watch.
   * `outcome == "ignored" | "expired"` $\implies$ keep default 45-minute cooldown.

---

## 3. Three-Tier Traffic & Hazard Architecture (`src/feeds/traffic.rs`)

```rust
#[trait_variant::make(TrafficProvider: Send)]
pub trait LocalTrafficProvider: Sync {
    async fn fetch_corridor_status(
        &self,
        bbox: BoundingBox,
        sample_points: &[(f64, f64)],
    ) -> anyhow::Result<CorridorTrafficReport>;
}
```

* **Tier 1 — Corridor-Only Live Polling (TomTom / HERE / Mappls):**
  * **NEVER** poll an entire city. Poll only sample points along the active route or 3 km lookahead corridor concurrently (`JoinSet`), throttled to once per `traffic_poll_interval_s` (default 240 s) and cached in RAM by H3 Res 7 tile key with automatic stale-entry eviction.
  * AI Studio **MUST** verify live API endpoint URLs via Google Search before writing concrete clients (`TomTomProvider`, `HereProvider`, `MapplsProvider`). Default when no API key is set: `NoopTrafficProvider`.
  * Hard road closures and severe standstill jams (`current_speed < 0.2 * free_flow_speed`) inject runtime `exclude_locations` / `exclude_polygons` into Valhalla. Radar deduplicates corridor detour evaluations by traffic-report timestamp (`last_traffic_detour_report_ts`), evaluates baseline and detour routes concurrently via `tokio::join!`, and emits `HAZARD_ALERT` (`urgency: "critical_interrupt"`, `expires_at = now + 180`) if an alternate saves $> 5$ min.
* **Tier 2 — Self-Learning Offline Traffic (`edge_speed_history`):**
  * 100% offline. Subcommand `locationd export-predicted-traffic` exports Valhalla predicted-traffic CSVs; `executor.rs` also applies runtime ETA correction multipliers immediately.
* **Tier 3 — Weather & Rain-Flood Hazard Injection (`src/feeds/weather_aqi.rs`):**
  * Polls keyless **Open-Meteo Forecast API** (`https://api.open-meteo.com/v1/forecast`) every 15 minutes for current H3 Res 6 centroid (`current=precipitation,rain`).
  * When `rain >= rain_flood_threshold_mm_hr` (default 10 mm/hr), sets `rain_hazard_active = true`, auto-excluding all `private_overlay` records tagged `"waterlogged_rain"`.

---

## 4. Lazy Web Enrichment Cache (`src/feeds/enricher.rs`)

```rust
#[trait_variant::make(WebEnricher: Send)]
pub trait LocalWebEnricher: Sync {
    async fn enrich_poi(
        &self,
        name: &str,
        category: &str,
        lat: f64,
        lon: f64,
    ) -> anyhow::Result<EnrichedPoiMeta>;
}
```

* **Implementations:** `OfflineWebEnricher` (default, parses OSM `opening_hours`), `SearxngEnricher`, `SearchApiEnricher` (Brave / Gemini Search Grounding).
* **Cache Rules:** Check SQLite `web_cache` (`expires_at > now`). On miss, wrap `enrich_poi` in a hard `2,500 ms` timeout; degrade gracefully to OSM metadata on failure. Cache hits for `cache_ttl_days` (30 days).

### 4.1 Optional Lazy Address Geocoder (`src/feeds/geocoder.rs`)

```rust
#[trait_variant::make(GeocoderProvider: Send)]
pub trait LocalGeocoderProvider: Sync {
    async fn geocode(
        &self,
        query: &str,
        bias: Option<(f64, f64)>,
    ) -> anyhow::Result<Option<GeocodedPlace>>;
}
```
* **Implementations:** `NoopGeocoder` (default offline), `PhotonGeocoder` (`https://photon.komoot.io/api` with `lat`/`lon` location bias), and `NominatimGeocoder` (`https://nominatim.openstreetmap.org/search?format=jsonv2&addressdetails=1` enforcing a hard **1 req/s** rate limit and custom `User-Agent` header per OSM Foundation policy).
* **Cache Rules:** Always check `geocode_cache` (`expires_at > now`) before network calls; cache resolved coordinates for `cache_ttl_days` (30 days) with a hard `2,000 ms` timeout.

---

## 5. Phase 2 — Sensors, AQI, Dead Reckoning, Regret & Geofences

Implement **only after Gate 3 passes**:
1. **BreathBudget AQI Routing (`feeds/weather_aqi.rs`):** Open-Meteo Air Quality API (`pm2_5, pm10, nitrogen_dioxide, ozone, european_aqi`) deduplicated by H3 Res 7 cell and fetched concurrently via `get_aqi_batch` (30 min positive cache, 60 s negative backoff on upstream failure); minimizes combined time + $\text{PM}_{2.5}$ exposure when `aqi_aware: true`.
2. **Passive Pothole Auto-Mapping (`radar.rs`):** `imu.accel_z_peak_g > 2.2` while `speed_mps > 4.0` hitting the same H3 Res 10 cell across 2 separate trips auto-inserts a `rough_surface` (`pothole_severe`) Private Overlay entry.
3. **GNSS + IMU Dead Reckoning (`telemetry.rs`):** Projects forward along active Valhalla polyline during 3–45 s tunnel/flyover GPS dropouts using last speed and `gyro_z_dps`.
4. **Shadow-Route Regret Auditing (`memory.rs`):** Logs `actual_s / predicted_s` per `(vehicle, corridor_hash)` to `regret_log` (indexed by `(vehicle, corridor_hash, recorded_at DESC)`) and calibrates future ETAs.
5. **Dynamic ETA Geofence Automations (`geofence.rs`):** Reads enabled geofence rules from the write-invalidated in-memory cache and evaluates all eligible rules (`speed_kph >= min_speed_kph` and outside 1-hour cooldown) in a single batched 1-to-N Valhalla `/sources_to_targets` call. When ETA drops below `eta_threshold_min`, emits `GEOFENCE_ACTION` (`requires_action: true`, `expires_at = now + 300`). Executes configured local webhook via a shared `reqwest::Client` **only** upon receiving `resolve_alert(outcome == "approved")`.
6. **Fuel / EV Range Guard:** Tracks cumulative distance since last $> 3\text{ min}$ dwell inside a `fuel` / `ev_charge` H3 Res 10 cell; attaches `range_warning` when route exceeds reserve.