# 03 — Spatial Core, SQLite Memory Schemas, Valhalla & Single-Shot Compiler

> **Goal:** Specify the exact SQLite WAL schemas, Uber H3 (`h3o 0.11`) indexing strategy, Valhalla loopback HTTP client, deterministic Single-Shot Intent Compiler (`executor.rs`), and Phase 2 VRP constraint solver (`vrp.rs`).

---

## 1. SQLite WAL Database Schema (`src/memory.rs`)

All persistent state lives in a single SQLite database (`data/location.db`) opened with:
```sql
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA foreign_keys = ON;
PRAGMA busy_timeout = 3000;
PRAGMA cache_size = -16384; -- 16 MiB cap
```
**Concurrency Rule:** Run SQLite operations via a dedicated worker thread or `tokio::task::spawn_blocking` with a small read/write connection split (`1` writer connection + `2` read-only connections) so concurrent `execute` requests and live GPS radar lookups never block the Tokio executor.

### 1.1 Table Definitions (Exact DDL)

```sql
-- 1. Static Public World (Populated by osm_ingest from .osm.pbf)
CREATE TABLE IF NOT EXISTS osm_pois (
    osm_id        TEXT PRIMARY KEY,        -- e.g. "node:123456789" or "way:987654"
    name          TEXT NOT NULL,
    category      TEXT NOT NULL,           -- normalized: supermarket, pharmacy, fuel, ev_charge, food, mechanic, atm, hospital, bakery, hardware, place, transit, airport, mall, park, parking, cinema, gym, hotel, education, civic, landmark
    raw_tags_json TEXT NOT NULL,           -- compact JSON subset (opening_hours, brand, phone, cuisine, place)
    lat           REAL NOT NULL,
    lon           REAL NOT NULL,
    h3_res9       INTEGER NOT NULL,        -- u64 stored as signed i64 (cell ~174m edge)
    h3_res10      INTEGER NOT NULL         -- u64 stored as signed i64 (cell ~66m edge)
);
CREATE INDEX IF NOT EXISTS idx_pois_h3_res9_cat ON osm_pois(h3_res9, category);
CREATE INDEX IF NOT EXISTS idx_pois_h3_res10 ON osm_pois(h3_res10);
CREATE INDEX IF NOT EXISTS idx_pois_name_nocase ON osm_pois(name COLLATE NOCASE);

-- 1b. External-Content FTS5 Full-Text Index (Sub-ms substring/token search over names & categories; enabled in bundled rusqlite)
CREATE VIRTUAL TABLE IF NOT EXISTS osm_pois_fts USING fts5(
    name,
    category,
    content='osm_pois',
    content_rowid='rowid'
);
CREATE TRIGGER IF NOT EXISTS osm_pois_ai AFTER INSERT ON osm_pois BEGIN
    INSERT INTO osm_pois_fts(rowid, name, category) VALUES (new.rowid, new.name, new.category);
END;
CREATE TRIGGER IF NOT EXISTS osm_pois_ad AFTER DELETE ON osm_pois BEGIN
    INSERT INTO osm_pois_fts(osm_pois_fts, rowid, name, category) VALUES('delete', old.rowid, old.name, old.category);
END;
CREATE TRIGGER IF NOT EXISTS osm_pois_au AFTER UPDATE ON osm_pois BEGIN
    INSERT INTO osm_pois_fts(osm_pois_fts, rowid, name, category) VALUES('delete', old.rowid, old.name, old.category);
    INSERT INTO osm_pois_fts(rowid, name, category) VALUES (new.rowid, new.name, new.category);
END;

-- 2. Private Overlay (Personal Ground Truth — ALWAYS read BEFORE public OSM!)
CREATE TABLE IF NOT EXISTS private_overlay (
    id            TEXT PRIMARY KEY,        -- UUID
    target_label  TEXT NOT NULL,           -- e.g. "Home", "My Mechanic", "Andheri Subway"
    osm_id        TEXT,                    -- nullable link to osm_pois.osm_id
    rule_type     TEXT NOT NULL,           -- "place_alias" | "poi_note" | "avoid_point" | "avoid_polygon" | "rough_surface"
    lat           REAL,
    lon           REAL,
    h3_res9       INTEGER,
    polygon_json  TEXT,                    -- GeoJSON ring [[lon, lat], ...] for avoid_polygon
    tags_json     TEXT NOT NULL,           -- e.g. ["waterlogged_rain", "pothole_severe", "preferred"]
    valid_hours   TEXT,                    -- nullable HH:MM-HH:MM local time window (e.g. "18:00-20:00")
    weight_delta  REAL NOT NULL DEFAULT 0.0, -- positive boosts POI rank; negative penalizes/excludes
    note          TEXT NOT NULL DEFAULT '',
    updated_at    INTEGER NOT NULL         -- Unix epoch seconds
);
CREATE INDEX IF NOT EXISTS idx_overlay_label ON private_overlay(target_label COLLATE NOCASE);
CREATE INDEX IF NOT EXISTS idx_overlay_h3 ON private_overlay(h3_res9);
CREATE INDEX IF NOT EXISTS idx_overlay_type ON private_overlay(rule_type);

-- 3. Active Corridor Watches (Decoupled Grocery / Errand Hooks)
CREATE TABLE IF NOT EXISTS active_watches (
    watch_id      TEXT PRIMARY KEY,        -- e.g. "watch:grocery"
    owner_module  TEXT NOT NULL,           -- e.g. "grocery", "tasks"
    categories_json TEXT NOT NULL,         -- e.g. ["supermarket", "bakery"]
    max_detour_m  INTEGER NOT NULL DEFAULT 250,
    expires_at    INTEGER,                 -- nullable Unix epoch; NULL = persistent until removed
    updated_at    INTEGER NOT NULL
);

-- 4. Lazy Web Enrichment Cache (30-day TTL)
CREATE TABLE IF NOT EXISTS web_cache (
    osm_id        TEXT PRIMARY KEY,
    open_hours    TEXT,                    -- normalized schedule or human summary
    rating        REAL,
    phone         TEXT,
    summary_json  TEXT NOT NULL,           -- structured facts (parking, stock hints, status)
    source_url    TEXT,
    fetched_at    INTEGER NOT NULL,
    expires_at    INTEGER NOT NULL
);

-- 5. Habit Graph (Compressed Past Trips for Zero-Input Destination Inference)
CREATE TABLE IF NOT EXISTS habit_trips (
    trip_id       TEXT PRIMARY KEY,
    origin_h3_8   INTEGER NOT NULL,
    dest_h3_8     INTEGER NOT NULL,
    dest_label    TEXT NOT NULL,
    weekday_mask  INTEGER NOT NULL,        -- bitmask Mon=1 .. Sun=64
    time_bucket   INTEGER NOT NULL,        -- 30-min bucket of day (0..47)
    h3_res9_path  TEXT NOT NULL,           -- JSON array of unique ordered H3 Res 9 cell strings
    trip_count    INTEGER NOT NULL DEFAULT 1,
    last_seen_at  INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_habit_origin_bucket ON habit_trips(origin_h3_8, time_bucket);

-- 6. Self-Learning Offline Traffic History (5-min Speed Bins per OSM Way/Edge)
CREATE TABLE IF NOT EXISTS edge_speed_history (
    way_id        INTEGER NOT NULL,
    day_of_week   INTEGER NOT NULL,        -- 0=Mon .. 6=Sun
    slot_5min     INTEGER NOT NULL,        -- 0..287
    ewma_kph      REAL NOT NULL,           -- exponentially weighted moving average
    sample_count  INTEGER NOT NULL DEFAULT 1,
    PRIMARY KEY (way_id, day_of_week, slot_5min)
);

-- 7. Dynamic ETA Geofence Rules (Phase 2)
CREATE TABLE IF NOT EXISTS geofence_rules (
    rule_id       TEXT PRIMARY KEY,
    target_label  TEXT NOT NULL,
    lat           REAL NOT NULL,
    lon           REAL NOT NULL,
    eta_threshold_min INTEGER NOT NULL,
    min_speed_kph REAL NOT NULL DEFAULT 10.0,
    webhook_action TEXT NOT NULL,          -- logical action name sent in GEOFENCE_ACTION alert
    enabled       INTEGER NOT NULL DEFAULT 1,
    last_fired_at INTEGER NOT NULL DEFAULT 0
);

-- 8. Shadow-Route Regret Audit Log (Phase 2)
CREATE TABLE IF NOT EXISTS regret_log (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    trip_id       TEXT NOT NULL,
    vehicle       TEXT NOT NULL,
    predicted_s   REAL NOT NULL,
    actual_s      REAL NOT NULL,
    ratio         REAL NOT NULL,           -- actual_s / predicted_s
    corridor_hash TEXT NOT NULL,
    recorded_at   INTEGER NOT NULL
);

-- 9. Lazy External Geocode Cache (30-day TTL for arbitrary street addresses)
CREATE TABLE IF NOT EXISTS geocode_cache (
    query_norm    TEXT PRIMARY KEY,        -- lowercased trimmed query
    display_name  TEXT NOT NULL,
    locality      TEXT,
    lat           REAL NOT NULL,
    lon           REAL NOT NULL,
    fetched_at    INTEGER NOT NULL,
    expires_at    INTEGER NOT NULL
);

-- 10. Compact Personal Trip Log (Enables "Where was I yesterday?" / weekly distance recall)
CREATE TABLE IF NOT EXISTS trip_log (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    trip_id       TEXT NOT NULL UNIQUE,
    vehicle       TEXT NOT NULL,
    origin_label  TEXT NOT NULL,
    dest_label    TEXT NOT NULL,
    origin_lat    REAL NOT NULL,
    origin_lon    REAL NOT NULL,
    dest_lat      REAL NOT NULL,
    dest_lon      REAL NOT NULL,
    started_at    INTEGER NOT NULL,
    ended_at      INTEGER NOT NULL,
    duration_s    REAL NOT NULL,
    distance_km   REAL NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_trip_log_ended ON trip_log(ended_at DESC);
```

---

## 2. Uber H3 Indexing Strategy (`h3o 0.11`)

* **POI Indexing:** Every POI is indexed at both `Resolution::Nine` ($\approx 174\text{ m}$ edge) and `Resolution::Ten` ($\approx 66\text{ m}$ edge).
* **Corridor Expansion Algorithm ($O(1)$ per cell):**
  1. Decode Valhalla's `shape` (**precision 6** encoded polyline!) into a `Vec<(f64, f64)>`.
  2. Sample points along the polyline every **100 meters** up to `corridor_lookahead_m` (default 1,500 m).
  3. Convert each sample point to `h3o::CellIndex` at `Resolution::Nine`.
  4. Expand each cell by `grid_disk(1)` (1-ring halo $\approx 350\text{ m}$ capture width) and deduplicate into a `HashSet<u64>`.
  5. Query SQLite: `SELECT ... FROM osm_pois WHERE h3_res9 IN (?, ?, ...) AND category IN (?, ...)`.
  6. Filter exact perpendicular distance to the route polyline in Rust using `geo` / Haversine approximation to strictly honor `max_detour_m` before computing exact Valhalla detour times for top candidates.
* **SQLite Integer Storage:** H3 cell indices are `u64`. Cast cleanly via `u64::from(cell) as i64` on write and `col_i64 as u64` on read so zero bits are lost.

---

## 3. Valhalla Loopback HTTP Client (`src/valhalla.rs`)

> **CRITICAL VALHALLA GOTCHA:** Valhalla encodes shapes using **6 digits of precision** (`polyline::decode_polyline(shape, 6)`), NOT Google's default 5! AI Studio **MUST** use precision `6`.

### 3.1 Required Endpoints
1. **`GET /status`** — Health check on startup and `/health`.
2. **`POST /route`** — Turn-by-turn routing with `alternates: 2`, `costing`, `costing_options`, `exclude_locations`, and `exclude_polygons`.
3. **`POST /trace_attributes`** — Map-matching recent GPS breadcrumbs (`shape_match: "map_snap"`) to get snapped road name, OSM `way_id`, speed limit, and heading.
4. **`POST /sources_to_targets`** — Millisecond many-to-many travel time/distance matrix for scoring candidate stops and feeding the VRP solver.
5. **`POST /isochrone`** — Reachability polygons (`contours: [{"time": N}]`) for Phase 2 Time-Space Prisms.

### 3.2 Vehicle Costing Profiles (AI-Editable Routing Physics)

| Logical Profile | Valhalla `costing` | Default `costing_options` Overrides |
| :--- | :--- | :--- |
| **`two_wheeler`** | `"motorcycle"` | `use_highways: 0.4`, `use_trails: 0.1`, `use_tolls: 0.2`, `use_living_streets: 0.6` (nimble city shortcuts while avoiding rough unpaved trails) |
| **`car`** | `"auto"` | `use_highways: 0.85`, `use_tolls: 0.7`, `use_living_streets: 0.1`, `service_penalty: 30` (prioritizes divided highways and wide lanes for highway/family driving) |
| **`walk`** | `"pedestrian"` | `walking_speed: 5.1`, `use_lit: 0.8` (after sunset) |
| **`run`** | `"pedestrian"` | `walking_speed: 11.0`, `walkway_factor: 0.8`, `use_roads: 0.2` (prefers parks/paths over arterial roads) |

**Dynamic Exclusions Injection:**
Before calling `/route`, query `private_overlay` for active rules matching:
* Any requested `avoid_tags` (e.g., `"pothole_severe"`, `"waterlogged_rain"`), OR
* Auto-activated weather tags (if live rain $\ge$ `rain_flood_threshold_mm_hr`, automatically include `"waterlogged_rain"`), OR
* Rules whose `valid_hours` window contains the current local time (e.g., `"18:00-20:00"` police barricade).

Map `avoid_point` rows into Valhalla `exclude_locations: [{"lat": ..., "lon": ...}]` and `avoid_polygon` rows into `exclude_polygons: [[[lon, lat], ...]]`.

**Spatial Pre-Filtering & Valhalla Limit Guard:**
Valhalla enforces a hard cap on `exclude_locations` (default 50 points) and polygon count/perimeter. Before sending exclusions to `/route`, `executor.rs` **MUST** spatially pre-filter candidate exclusion points/polygons to the origin–destination bounding box expanded by a `0.05°` (~5.5 km) margin, prioritize severe closures and weather/flood tags over minor surface notes, and cap `exclude_locations` at `50` entries so accumulated overlay/pothole history never triggers a Valhalla `400` error.

---

## 4. Single-Shot Declarative Intent Compiler (`src/executor.rs`)

When `LocationEngine::execute(intent)` runs, it compiles the entire mission in one deterministic pass:

1. **Fast-Path Non-Routing Actions:**
   * `action == "snapshot"`: returns enriched `AmbientContext` (including nearest `locality` and `nearest_landmark` via H3 lookup).
   * `action == "trip_history"`: queries `trip_log` for the last `history_days` (default `7`), returning compact per-trip summaries plus total distance and trip count.
   * `action == "search_nearby"`: resolves `origin`, expands H3 Res 9 `grid_disk(k)` covering `radius_m` (default `2000 m`), filters by `category` / FTS5 `query`, joins `private_overlay` boosts & `web_cache`, ranks top candidates via Valhalla `/sources_to_targets` (one-to-many travel time), and returns the top `limit` (default `5`) stops without mutating active guidance.
2. **Resolve Origin & Destination (`route`, `eta`, `search_corridor`, `isochrone`):**
   * `"live_gps"` (or omitted `origin`): read latest valid GPS fix from `radar.rs`.
   * `"lat,lon"`: parse coordinates directly.
   * **Priority 1 — Private Overlay:** exact/case-insensitive match on `private_overlay.target_label` (including auto-maintained `"last_parked"`, `"Home"`, `"Office"`, `"My Mechanic"`).
   * **Priority 2 — Local SQLite FTS5 (`osm_pois_fts`):** multi-token prefix/substring match over `osm_pois` (covering neighborhoods, transit stations, airports, malls, parks, and POIs), ranked by FTS5 relevance + proximity to origin.
   * **Priority 3 — Lazy Geocoder Fallback:** if local lookup misses and `allow_web_lookup == true`, check `geocode_cache` (`expires_at > now`) then call `GeocoderProvider` (2 s timeout) and cache for 30 days.
   * If `destination` is omitted for `route`/`eta`, check `radar.rs` for an active inferred destination (confidence $\ge 75\%$). If none exists, return `EngineError::BadArgs`.
3. **Assemble Exclusions & Costing:**
   * Merge vehicle profile + spatially pre-filtered & 50-point capped `private_overlay` exclusions + live traffic closures from `feeds/traffic.rs` + live rain triggers from `feeds/weather_aqi.rs`.
4. **Compute Base Route(s) & Future-Time Adjustment (`depart_at` / `arrive_by`):**
   * Call Valhalla `/route` with `alternates: 2`.
   * If `depart_at` or `arrive_by` is provided, apply Tier 2 `edge_speed_history` congestion multiplier for that `(day_of_week, slot_5min)` to adjust duration; when `arrive_by` is set, compute `recommended_depart_local = arrive_by - adjusted_duration`.
   * If `aqi_aware == true` (Phase 2), score each alternate using the BreathBudget objective:
     $$J(r) = T(r) + \lambda \cdot \sum_{k \in r} \text{PM}_{2.5}(k) \cdot \Delta t_k$$
     where $T(r)$ is travel time in minutes and $\lambda$ is the configurable exposure weight.
5. **Resolve Stops / Corridor POIs (if `stops` provided or `action == "search_corridor"`):**
   * Expand the chosen route polyline into H3 Res 9 cells.
   * Pull candidate POIs matching each stop's `category` (and optional `query`) + join `private_overlay` notes and `web_cache`.
   * Rank top 15 candidates per stop using Valhalla `/sources_to_targets` to compute exact detour seconds:
     $$\Delta t_{\text{detour}} = t(\text{origin} \to p) + t(p \to \text{dest}) - t(\text{origin} \to \text{dest})$$
   * Reject candidates exceeding `max_detour_min`.
   * If `allow_web_lookup == true` and top 3 candidates have a `web_cache` miss (or expired TTL), fire concurrent enrichment with a hard **2,500 ms** timeout; drop any shop confirmed closed.
   * Sequence multi-stop requests via `vrp.rs` (Phase 1: deterministic `first`/`last` + greedy minimal detour; Phase 2: exact time-window branch-and-bound).
6. **Compile Compact `SpatialResult` (No Accidental Guidance Hijack):**
   * Re-route final ordered waypoints via Valhalla `/route`.
   * Update the Radar's active guided route **ONLY** when `action == "route"` and `start_guidance == true` (so `action == "eta"` or preview calls never overwrite an active trip). Return the compact `SpatialResult` defined in Document 02.

---

## 5. Phase 2 — Constraint-Aware VRP & Time-Space Prisms (`src/vrp.rs`)

### 5.1 Multi-Stop Errand Chaining (Exact Solver for $N \le 8$ Stops)
Implement a pure-Rust Held-Karp dynamic programming / branch-and-bound solver over the Valhalla `/sources_to_targets` time matrix (no heavy C++ OR-Tools):
* **Hard Constraints:**
  * `order == "first"` $\implies$ stop occupies index `0`.
  * `order == "last"` $\implies$ stop occupies index $N - 1$ (e.g., cold groceries right before home).
  * `before_hhmm` $\implies$ $t_{\text{arrival}}(i) + \text{service\_min}(i) \le t_{\text{deadline}}(i)$ (default service dwell: 5 min).
* **Objective:** Minimize total arrival time at `destination`. If infeasible, return `feasible: false` with an explicit explanation of which deadline conflicted.

### 5.2 Dynamic Time-Space Prism (`action == "isochrone"`)
Given origin $A$, optional next location $B$, and `time_budget_min` $T$:
* Call Valhalla `/isochrone` from $A$ for $T/2$ (and reverse isochrone from $B$ if $B \neq A$).
* Convert the GeoJSON polygon into H3 Res 9 cells via `h3o::geom`.
* Intersect with `osm_pois` and `active_watches` to return only stops physically reachable within the time budget.