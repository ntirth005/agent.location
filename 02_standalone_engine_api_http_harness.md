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
| **`POST /v1/memory`** | `engine.mutate_memory(cmd, allow)` | Save, update, list, or delete Private Overlay notes, avoid rules, or geofences. |
| **`POST /v1/watches`** | `engine.sync_watch(cmd)` | Register, remove, or list decoupled corridor watches (e.g., grocery/errands). |
| **`GET /v1/snapshot`** | `engine.ambient_snapshot()` | Instant read-only ambient state (motion, road, speed, ETA, rain flag). |
| **`GET /v1/events`** | `EventBufferSink::list()` | Lists recent proactive alerts & withdrawals emitted by the Lookahead Radar. |
| **`POST /v1/events/{alert_id}/resolve`** | `engine.resolve_alert(res)` | Approves or rejects a pending proactive alert (e.g., splices a shop into active route). |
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
  "stops": [
    {
      "category": "pharmacy",
      "query": "Apollo",
      "order": "any",
      "before_hhmm": "20:00"
    },
    {
      "category": "supermarket",
      "order": "last"
    }
  ],
  "avoid_tags": ["waterlogged_rain", "pothole_severe"],
  "max_detour_min": 8.0,
  "time_budget_min": null,
  "aqi_aware": false,
  "allow_web_lookup": true
}
```

* **`action` (required):** `"route" | "search_corridor" | "snapshot" | "isochrone"`
* **`vehicle` (optional, default from config):** `"two_wheeler" | "car" | "walk" | "run"`
* **`origin` (optional, default `"live_gps"`):** `"live_gps"`, a Private Overlay alias (`"office"`), `"lat,lon"`, or POI name.
* **`destination` (optional):** Alias, `"lat,lon"`, POI name, or omitted to use the Radar's active inferred destination.
* **`stops` (optional):** Array of `{ category, query?, order?: "any"|"first"|"last", before_hhmm? }`.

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
  "encoded_polyline6": "..."
}
```

---

### 2.2 Private Overlay & Geofence `MemoryMutation` (`POST /v1/memory`)

```json
{
  "op": "add_avoid_rule",
  "target": "Andheri Subway",
  "lat": 19.1197,
  "lon": 72.8468,
  "note": "Floods quickly during heavy monsoon rain",
  "tags": ["waterlogged_rain"],
  "valid_hours": null,
  "weight_delta": -100.0
}
```
* **`op` (required):** `"upsert_note" | "add_avoid_rule" | "set_geofence" | "delete" | "list"`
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
* **Event Types:** `CORRIDOR_MATCH`, `HAZARD_ALERT`, `TRIP_INFERRED`, `GEOFENCE_ACTION`.
* **Urgency Tiers:** `"critical_interrupt" | "timely_window" | "deferrable" | "silent_log"`.
* **Deterministic Anti-Nagging ID:** `alert_id` **MUST** be generated via UUIDv5 (fixed namespace UUID) over `"{trip_id}:{event}:{subject_id}:{poi_id}"`. Repeated GPS ticks approaching the same shop produce the exact same `alert_id` and are suppressed after the first emission.
* **Automatic Stale Withdrawal:** When an unanswered `CORRIDOR_MATCH` shop falls $> 200\text{ m}$ behind the user's heading (or past `expires_at`), the Radar calls `sink.withdraw_alert(&alert_id, "passed_poi")`, marking the alert `"withdrawn"` in `GET /v1/events`.

### 3.2 `AlertResolution` (`POST /v1/events/{alert_id}/resolve`)
```json
{
  "outcome": "approved",
  "user_text": "Yes, add it to the route"
}
```
* **`outcome`:** `"approved" | "rejected" | "ignored" | "expired"`
* On `"approved"` for `CORRIDOR_MATCH`, `LocationEngine` immediately splices the shop into the active Valhalla route and returns the updated ETA.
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