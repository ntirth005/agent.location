# 02 — Standalone Engine Contracts, Alert Schemas & Local HTTP Harness

> **Goal:** Define the exact, compact JSON contracts for `LocationEngine` (`SpatialIntent`, `MemoryMutation`, `WatchCommand`, `SpatialAlert`, `AlertResolution`) and the standalone `axum` HTTP test harness so you can exercise every single capability locally via `curl` and your phone.
> **Design Discipline:** All request schemas stay flat (nesting depth $\le 3$, schema size $\le 4\text{ KiB}$) and every proactive alert uses a deterministic UUIDv5 ID so plugging into any LLM or external agent bus later requires zero refactoring of these types.

---

## 1. Local HTTP API Overview (`src/http_api.rs`)

All endpoints (except `GET /health`) **MUST** require `Authorization: Bearer <config.server.bearer_token>` using constant-time token comparison.

| Method & Route | Maps To (`LocationEngine`) | Purpose |
| :--- | :--- | :--- |
| **`GET /health`** | Health check | Returns `{"status": "ok", "valhalla": true, "pois_loaded": 18420}` (unauthenticated). |
| **`POST /v1/execute`** | `engine.execute(intent)` | Single-shot route, corridor POI search, ambient snapshot, or time-space isochrone. |
| **`POST /v1/plan/compare`** | `engine.compare_candidates(req)` | Sub-millisecond Venn road diff, H3 Res 9 overlap, and peak divergence between two cached candidates (`r1..r3`). |
| **`POST /v1/plan/select`** | `engine.select_candidate(req)` | Activates/returns a cached candidate from `PlanCache` by `plan_id` + `candidate_id` without re-calling Valhalla. |
| **`POST /v1/plan/disambiguate`** | `engine.resolve_disambiguation(req)` | Resolves a stationary ambiguity prompt using `disambiguation_token` + `option_id` and executes the original intent. |
| **`POST /v1/memory`** | `engine.mutate_memory(cmd, allow)` | Save, update, list, or delete Private Overlay notes, avoid rules, or geofences. |
| **`POST /v1/watches`** | `engine.sync_watch(cmd)` | Register, remove, or list decoupled corridor watches (e.g., grocery/errands). |
| **`GET /v1/snapshot`** | `engine.ambient_snapshot()` | Instant read-only ambient state (motion, road, speed, dynamic ETA, next turn/stop, rain flag). |
| **`GET /v1/events`** | `EventBufferSink::list()` | Lists recent proactive alerts & withdrawals emitted by the Lookahead Radar. |
| **`POST /v1/events/{alert_id}/resolve`** | `engine.resolve_alert(res)` | Approves or rejects a pending proactive alert (e.g., constraint-preserving stop splice or off-route reroute). |
| **`POST /v1/telemetry`** | `engine.ingest_telemetry(fix)` | Ingests single GPS/IMU fix or JSON array batch from phone or replay script. |
| **`GET /v1/telemetry/ws`** | `engine.ingest_telemetry(fix)` | Persistent WebSocket stream for live mobile GPS/IMU fixes. |

---

## 2. Command Contracts (`src/types.rs`)

### 2.1 Single-Shot `SpatialIntent` (`POST /v1/execute`)

```json
{
  "action": "route",
  "vehicle": "two_wheeler",
  "origin": "live_gps",
  "destination": "home",
  "start_guidance": true,
  "stops": [
    {
      "category": "pharmacy",
      "query": "Apollo",
      "order": "any",
      "before_hhmm": "20:00",
      "before_via": null,
      "after_via": null,
      "near": null
    },
    {
      "category": "supermarket",
      "order": "last"
    }
  ],
  "via_roads": [],
  "via_areas": [],
  "avoid_places": [],
  "route_prefs": [],
  "target_distance_km": null,
  "category": null,
  "query": null,
  "radius_m": null,
  "limit": null,
  "depart_at": null,
  "arrive_by": null,
  "history_days": null,
  "avoid_tags": ["waterlogged_rain", "pothole_severe"],
  "max_detour_min": 8.0,
  "time_budget_min": null,
  "aqi_aware": false,
  "allow_web_lookup": true
}
```

* **`action` (required):** `"route" | "eta" | "search_corridor" | "search_nearby" | "snapshot" | "isochrone" | "trip_history"`
* **`vehicle` (optional, default from config):** `"two_wheeler" | "car" | "walk" | "run"`
* **`origin` (optional, default `"live_gps"`):** `"live_gps"`, `"last_parked"`, a Private Overlay alias (`"office"`), `"lat,lon"`, or place/POI name (resolved via FTS5 + optional cached geocoder).
* **`destination` (optional):** Alias (`"home"`, `"last_parked"`), `"lat,lon"`, place/POI name, or omitted to use the Radar's active inferred destination (or `origin` when `route_prefs` includes `"round_trip"` / `"loop"`).
* **`start_guidance` (optional, default `false`):** Only when `action == "route"` **and** `start_guidance == true` does `LocationEngine` update the Radar's active guided route. Casual ETA checks (`action == "eta"` or `start_guidance == false`) **never** hijack an active guided trip.
* **`via_roads` (optional):** Ordered array of named roads, highways/ring roads, chowks/junctions, or landmark-anchored road phrases (`"Ashok Nagar, Road Number 1"`, `"Argora Chowk"`, `"Ring Road"`, `"road beside Ashok Nagar Park"`) to traverse continuously as `through` shaping points without dwelling or splitting legs.
* **`via_areas` (optional):** Ordered array of neighborhoods/localities/suburbs (`"Doranda"`, `"Hinoo"`) to pass through softly via wide-radius (`~350 m`) arterial shaping points without forcing dead-end residential detours.
* **`avoid_places` (optional):** Ephemeral per-trip exclusions for named roads, flyovers, chowks, or areas (`"Kadru Road"`, `"Kanta Toli flyover"`) resolved into corridor-bounded exclusion polygons/points without mutating `private_overlay`.
* **`route_prefs` (optional):** Normalized road-class, comfort, safety, and topology tokens (`"main_roads"`, `"wide_roads"`, `"no_alleys"`, `"no_highways"`, `"no_tolls"`, `"no_ferries"`, `"no_unpaved"`, `"no_flyovers"`, `"well_lit"`, `"night_safe"`, `"fewer_turns"`, `"shortest"`, `"scenic"`, `"round_trip"`, `"loop"`).
* **`target_distance_km` (optional):** Target distance in kilometers for generated round-trip/loop routes (e.g., `5.0` for a 5 km morning run loop).
* **`category` / `query` / `radius_m` / `limit` (optional, for `search_nearby`):** Radial H3 `grid_disk` / progressive bbox discovery around `origin` ranked by real Valhalla travel time, `open_now`, and Private Overlay preference.
* **`depart_at` / `arrive_by` (optional, `"HH:MM"` local or ISO-8601):** Adjusts ETA using Tier 2 `edge_speed_history` multipliers for that weekday/5-min slot; when `arrive_by` is set, returns `recommended_depart_local`.
* **`history_days` (optional, for `trip_history`, default `7`):** Queries compact `trip_log` history (distance totals + recent trips).
* **`stops` (optional):** Array of `{ category, query?, order?: "any"|"first"|"last", before_hhmm?, before_via?, after_via?, near? }`. Relative `before_via` / `after_via` constraints bind stops to prefix/suffix segments around named `via_roads` / `via_areas` anchors inside the Held-Karp partial-order VRP solver.

**Compact `SpatialResult` Response (Never dump raw multi-megabyte GeoJSON):**
```json
{
  "ok": true,
  "action": "route",
  "vehicle": "two_wheeler",
  "feasible": true,
  "summary": "24 min (11.2 km) via Western Express Hwy with 2 stops (Apollo Pharmacy, Reliance Fresh); avoided 1 flood-prone underpass.",
  "total_duration_min": 24.0,
  "total_distance_km": 11.2,
  "eta_local": "19:42",
  "recommended_depart_local": null,
  "hazards_avoided": ["Andheri Subway (waterlogged_rain)"],
  "selected_stops": [
    {
      "order": 1,
      "osm_id": "node:991122",
      "name": "Apollo Pharmacy",
      "category": "pharmacy",
      "detour_min": 2.1,
      "open_now": true,
      "personal_note": "Free parking behind shop"
    },
    {
      "order": 2,
      "osm_id": "node:123456789",
      "name": "Reliance Fresh",
      "category": "supermarket",
      "detour_min": 3.0,
      "open_now": true,
      "personal_note": ""
    }
  ],
  "next_maneuvers": [
    "Head north on Link Road (1.2 km)",
    "Keep left onto Western Express Hwy (6.4 km)",
    "Exit left toward Apollo Pharmacy (400 m)"
  ],
  "maneuvers": [
    {
      "index": 0,
      "direction": "depart",
      "instruction": "Head north on Link Road",
      "street_name": "Link Road",
      "length_m": 1200.0,
      "time_s": 135.0,
      "begin_shape_index": 0,
      "end_shape_index": 18,
      "lat": 19.0760,
      "lon": 72.8777,
      "recommended_turn_speed_kph": null
    },
    {
      "index": 1,
      "direction": "left",
      "instruction": "Turn left onto Western Express Hwy",
      "street_name": "Western Express Hwy",
      "length_m": 6400.0,
      "time_s": 540.0,
      "begin_shape_index": 18,
      "end_shape_index": 95,
      "lat": 19.0868,
      "lon": 72.8777,
      "recommended_turn_speed_kph": 20.0
    }
  ],
  "encoded_polyline6": "...",
  "trips": [],
  "plan_id": "plan_8c2a1f...",
  "candidates": [
    {
      "candidate_id": "r1",
      "profile_label": "fastest",
      "total_duration_min": 24.0,
      "total_distance_km": 11.2,
      "maneuver_count": 6,
      "key_roads": ["Link Road", "Western Express Hwy"],
      "avg_aqi": null,
      "score": 1.0,
      "encoded_polyline6": "..."
    }
  ],
  "disambiguation": null
}
```
* **`maneuvers` (structured):** Mirrors `next_maneuvers` with typed `direction` (`depart`, `straight`, `slight_left`, `left`, `sharp_left`, `slight_right`, `right`, `sharp_right`, `u_turn_left`, `u_turn_right`, `roundabout`, `merge`, `ramp_left`, `ramp_right`, `arrive`), junction coordinates, and safe `recommended_turn_speed_kph` so both the Radar's speed-adaptive turn guidance and any optional HUD/map wrapper share one source of truth.
* **`plan_id` & `candidates` (optional/additive):** Multi-candidate route responses populate `plan_id` and compact `RouteCandidateSummary` entries (`r1..r3`) cached in the engine's bounded `PlanCache` (capacity 32, 15 min TTL). Over Saiy UDS (`agent_link`), `[agent_output]` trims `maneuvers` / `next_maneuvers` to `max_maneuvers_in_agent_brief` (default 8) and strips `candidates[*].encoded_polyline6` when `include_candidate_polylines = false`.
* **`disambiguation` (optional/additive):** When the rider is **stationary** and top place matches fall within `clarification_confidence_gap`, `execute` caches a short-lived `disambiguation_token` (5 min TTL) and returns `disambiguation: { disambiguation_token, field, query, options: [{ option_id, name, category, locality, lat, lon, distance_km, confidence }], prompt }`. When the rider is **moving**, disambiguation pauses are skipped for hands-free safety and the top match is auto-selected.
* **Live Turn & Stop State (`GET /v1/snapshot`):** While `MOVING_GUIDED`, `AmbientContext` updates remaining `eta_min` dynamically on every tick and includes `next_turn` (`UpcomingTurn`) and `next_stop` (`UpcomingStop`).

### 2.1b Plan Comparison, Selection & Disambiguation (`POST /v1/plan/*`)
* **`POST /v1/plan/compare`** (`PlanCompareRequest` → `PlanCompareResult`):
  * Request: `{"plan_id": "plan_...", "candidate_a": "r1", "candidate_b": "r2"}`
  * Response: `{"ok": true, "plan_id": "...", "candidate_a": "r1", "candidate_b": "r2", "duration_delta_min": 2.4, "distance_delta_km": 0.8, "aqi_delta": null, "shared_roads": [...], "only_in_a_roads": [...], "only_in_b_roads": [...], "h3_overlap_pct": 62.5, "peak_divergence_m": 410.0, "summary": "..."}`
* **`POST /v1/plan/select`** (`PlanSelectRequest` → `SpatialResult`):
  * Request: `{"plan_id": "plan_...", "candidate_id": "r2", "start_guidance": true}`
  * Immediately returns/activates the cached candidate without calling Valhalla.
* **`POST /v1/plan/disambiguate`** (`ResolveDisambiguationRequest` → `SpatialResult`):
  * Request: `{"disambiguation_token": "disambig_...", "option_id": "opt_1"}`
  * Consumes the cached token, injects the chosen place coordinates into the stored `SpatialIntent`, and runs `execute`.

---

### 2.2 Private Overlay & Geofence `MemoryMutation` (`POST /v1/memory`)

```json
{
  "op": "add_avoid_rule",
  "target": "Andheri Subway",
  "rule_type": "avoid_point",
  "osm_id": null,
  "lat": 19.1197,
  "lon": 72.8468,
  "polygon": null,
  "note": "Floods quickly during heavy monsoon rain",
  "tags": ["waterlogged_rain"],
  "valid_hours": null,
  "weight_delta": -100.0,
  "eta_threshold_min": null,
  "min_speed_kph": null,
  "webhook_action": null
}
```
* **`op` (required):** `"upsert_note" | "add_avoid_rule" | "set_geofence" | "delete" | "list"`
* **Rule-Type Inference Defaults:**
  * `upsert_note`: defaults `rule_type` to `"poi_note"` when `osm_id` is present, or `"place_alias"` when `lat`/`lon` are provided without `osm_id` (so `"Home"` saved via `upsert_note` immediately resolves as a routable alias).
  * `add_avoid_rule`: defaults `rule_type` to `"avoid_polygon"` when `polygon` is provided, otherwise `"avoid_point"`.
  * `set_geofence`: writes to `geofence_rules` requiring `lat`, `lon`, `eta_threshold_min`, and `webhook_action` (`min_speed_kph` defaults to `10.0`).
* **Write-Safety Guard:** The HTTP handler reads optional header `X-Allow-Persistent-Writes` (defaults to `true` for authenticated local testing; passing `false` lets you unit-test the `EngineError::Refused` write guard). When `allow_persistent_writes == false` on any non-`list` op, `LocationEngine::mutate_memory` **MUST** reject the write with HTTP `403` / `EngineError::Refused`.

---

### 2.3 Decoupled Corridor `WatchCommand` (`POST /v1/watches`)

```json
{
  "op": "set",
  "watch_id": "watch:grocery",
  "owner_module": "grocery",
  "categories": ["supermarket", "bakery"],
  "max_detour_m": 250,
  "ttl_s": 86400
}
```
* **`op` (required):** `"set" | "remove" | "list"`
* Keeping watches generic (`categories` + `watch_id`) ensures `location` never needs to know what items sit on your grocery or errand lists.

---

## 3. Proactive Alerts (`SpatialAlert`) & Resolution (`AlertResolution`)

### 3.1 `SpatialAlert` Schema (Emitted via `EventSink::emit_alert`)
```json
{
  "alert_id": "f3c18a20-7e44-5b91-a210-91b7c32a881e",
  "event": "CORRIDOR_MATCH",
  "urgency": "timely_window",
  "requires_action": true,
  "subject_id": "watch:grocery",
  "title": "Grocery Stop Ahead",
  "summary": "Reliance Fresh is 600 m ahead (+3 min detour, open until 10 PM). Want to stop?",
  "spoken_brief": "Reliance Fresh 600 meters ahead, stop for groceries?",
  "created_at": 1795678950,
  "expires_at": 1795679070,
  "payload": {
    "poi_id": "node:123456789",
    "poi_name": "Reliance Fresh",
    "category": "supermarket",
    "lat": 19.0812,
    "lon": 72.8790,
    "distance_ahead_m": 600,
    "detour_min": 3.0,
    "open_now": true
  }
}
```
* **Event Types:** `CORRIDOR_MATCH`, `HAZARD_ALERT`, `TRIP_INFERRED`, `GEOFENCE_ACTION`, `NAVIGATION_CUE`, `OFF_ROUTE`.
* **Urgency Tiers:** `"critical_interrupt" | "timely_window" | "deferrable" | "silent_log"`.
* **Deterministic Anti-Nagging ID:** `alert_id` **MUST** be generated via UUIDv5 (fixed namespace UUID) over `"{trip_id}:{event}:{subject_id}:{poi_id}"` (or `"{trip_id}:NAVIGATION_CUE:maneuver_{index}:{stage}"` for turn-by-turn cues). Repeated GPS ticks approaching the same shop or maneuver stage produce the exact same `alert_id` and are suppressed after the first emission.
* **`NAVIGATION_CUE` Semantics:** Always `requires_action: false` (informational guidance). Escalates from `"timely_window"` to `"critical_interrupt"` when the rider's live speed requires immediate deceleration (`braking_margin_tight == true`).
* **`OFF_ROUTE` Semantics:** Emitted (`requires_action: true`, `urgency: "timely_window"`, default options `["Yes, reroute", "Keep going"]`) when a moving guided rider stays $> \text{off\_route\_threshold\_m}$ (default `75 m`) off the active polyline for `off_route_consecutive_ticks` (default `2`) consecutive fixes; automatically withdrawn if the rider returns onto the active route.
* **Automatic Stale Withdrawal:** When an unanswered `CORRIDOR_MATCH` shop falls $> 200\text{ m}$ behind the user's heading (or past `expires_at`), the Radar calls `sink.withdraw_alert(&alert_id, "passed_poi")`, marking the alert `"withdrawn"` in `GET /v1/events`. Likewise, when the rider passes a guided maneuver ($> 20\text{ m}$ past the junction) or the route changes/splices, active `NAVIGATION_CUE` alerts for prior maneuvers are automatically withdrawn with `"passed_turn"` or `"route_updated"`.

### 3.2 `AlertResolution` (`POST /v1/events/{alert_id}/resolve`)
```json
{
  "outcome": "approved",
  "user_text": "Yes, add it to the route"
}
```
* **`outcome`:** `"approved" | "rejected" | "ignored" | "expired"`
* On `"approved"` for `CORRIDOR_MATCH`, `LocationEngine` immediately splices the shop ahead of remaining unvisited stops into the active Valhalla route while preserving saved `route_prefs`, `exclude_locations`, `exclude_polygons`, and vehicle profile, and returns the updated ETA.
* On `"approved"` for `OFF_ROUTE`, `LocationEngine` reroutes from the rider's live GPS fix through remaining unvisited stops to the active destination while preserving all saved exclusions and route preferences.
* On `"rejected"`, `LocationEngine` suppresses that `poi_id` for 4 hours on the current watch.

---

## 4. Standardized Error Mapping (`EngineError`)

| `EngineError` Variant | HTTP Status | Meaning |
| :--- | :--- | :--- |
| `BadArgs(String)` | `400 Bad Request` | Invalid action, missing destination, bad coordinates, invalid time format. |
| `Refused(String)` | `403 Forbidden` | Persistent memory write attempted with `allow_persistent_writes == false`. |
| `NotFound(String)` | `404 Not Found` | Unknown `alert_id`, alias, or watch ID. |
| `Unavailable(String)` | `503 Service Unavailable` | Valhalla unreachable or starting up (retryable). |
| `Internal(anyhow::Error)` | `500 Internal Server Error` | Unexpected SQLite or internal failure. |