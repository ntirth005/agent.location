# 03 — Spatial Core, SQLite Memory Schemas, Valhalla & Single-Shot Compiler

> **Goal:** Specify the exact SQLite WAL schemas (`src/memory/`), Uber H3 (`h3o 0.11`) indexing strategy, Valhalla loopback HTTP client (`src/valhalla.rs`), deterministic Single-Shot Intent Compiler (`src/executor/`), and constraint-aware partial-order VRP solver (`src/vrp.rs`).

---

## 1. SQLite WAL Database Schema (`src/memory/`)

All persistent state lives in a single SQLite database (`data/location.db`) opened with:
```sql
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA foreign_keys = ON;
PRAGMA busy_timeout = 3000;
PRAGMA cache_size = -16384; -- 16 MiB cap
PRAGMA temp_store = MEMORY;
```
**Concurrency & Query Hygiene Rules:** Run SQLite operations via `tokio::task::spawn_blocking` with a read/write connection split (`1` writer connection + `2` read-only connections with `PRAGMA query_only = ON; PRAGMA temp_store = MEMORY;`), and use `prepare_cached` on fixed hot-path SQL queries so concurrent `execute` requests and live GPS radar lookups never block the Tokio executor.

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

-- 1c. Trigram FTS5 Index for Substring & Typo-Tolerant POI Matching (auto-rebuilt on legacy DB migration)
CREATE VIRTUAL TABLE IF NOT EXISTS osm_pois_trigram USING fts5(
    name,
    category,
    content='osm_pois',
    content_rowid='rowid',
    tokenize='trigram'
);
-- Synced via osm_pois_trigram_ai / _ad / _au triggers.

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
CREATE INDEX IF NOT EXISTS idx_overlay_osm_id ON private_overlay(osm_id);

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
CREATE INDEX IF NOT EXISTS idx_edge_speed_day_slot ON edge_speed_history(day_of_week, slot_5min);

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
CREATE INDEX IF NOT EXISTS idx_regret_veh_corridor_ts ON regret_log(vehicle, corridor_hash, recorded_at DESC);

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

-- 11. Named Linear Road Segments (Populated by osm_ingest for named/ref-tagged highway ways only)
CREATE TABLE IF NOT EXISTS osm_roads (
    way_id         TEXT PRIMARY KEY,        -- e.g. "way:123456"
    name           TEXT NOT NULL,           -- original OSM name (or ref when unnamed highway)
    name_norm      TEXT NOT NULL,           -- normalized canonical form ("ashok nagar road 1")
    ref_code       TEXT,                    -- normalized highway ref (e.g. "NH33", "SH1")
    highway_class  TEXT NOT NULL,           -- motorway, trunk, primary, secondary, tertiary, residential, etc.
    locality       TEXT,                    -- optional suburb/locality tag
    oneway         INTEGER NOT NULL DEFAULT 0, -- 0=both, 1=forward, -1=reverse
    bridge         INTEGER NOT NULL DEFAULT 0, -- 1 for flyovers/bridges
    surface        TEXT,                    -- asphalt, paved, unpaved, gravel, dirt
    lit            INTEGER,                 -- 1=yes, 0=no, NULL=unknown
    min_lat        REAL NOT NULL,
    max_lat        REAL NOT NULL,
    min_lon        REAL NOT NULL,
    max_lon        REAL NOT NULL,
    centroid_lat   REAL NOT NULL,
    centroid_lon   REAL NOT NULL,
    length_m       REAL NOT NULL,
    polyline6      TEXT NOT NULL,           -- precision-6 encoded geometry of the way
    h3_res9_mid    INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_roads_bbox ON osm_roads(min_lat, max_lat, min_lon, max_lon);
CREATE INDEX IF NOT EXISTS idx_roads_name_norm ON osm_roads(name_norm);
CREATE INDEX IF NOT EXISTS idx_roads_ref ON osm_roads(ref_code);
CREATE INDEX IF NOT EXISTS idx_roads_h3 ON osm_roads(h3_res9_mid);

CREATE VIRTUAL TABLE IF NOT EXISTS osm_roads_rtree USING rtree(
    id, min_lat, max_lat, min_lon, max_lon
);
-- Synced via osm_roads_rtree_ai / _ad / _au triggers and idempotently backfilled on legacy DB open.

CREATE VIRTUAL TABLE IF NOT EXISTS osm_roads_fts USING fts5(
    name,
    name_norm,
    ref_code,
    locality,
    content='osm_roads',
    content_rowid='rowid'
);
CREATE VIRTUAL TABLE IF NOT EXISTS osm_roads_trigram USING fts5(
    name,
    name_norm,
    ref_code,
    locality,
    content='osm_roads',
    content_rowid='rowid',
    tokenize='trigram'
);
-- Both osm_roads_fts and osm_roads_trigram stay synchronized via AFTER INSERT/DELETE/UPDATE triggers
-- and are idempotently rebuilt on startup when opening pre-upgrade databases.
```

**Modular `src/memory/` Layout:**
* `memory/mod.rs` — `MemoryStore` WAL connection pool, DDL bootstrap + idempotent R-Tree/trigram migration & backfill, H3 helpers, stop-word-filtered trigram FTS5 query builder
* `memory/pois.rs` — `osm_pois` + `osm_pois_fts` + `osm_pois_trigram` queries and SQL category-filtered `nearest_locality_and_landmark`
* `memory/roads.rs` — `osm_roads` bulk upsert, R-Tree-backed `query_roads_by_bbox` & `query_bridge_roads_by_bbox`, proximity, and FTS5/trigram search
* `memory/overlay.rs` — `private_overlay`, exclusions, geofences, and watches
* `memory/history.rs` — `habit_trips`, `trip_log`, `edge_speed_history` (with cached global baseline speed), `regret_log`, and caches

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

## 3. Routing Backend Trait & Valhalla Loopback HTTP Client (`src/valhalla.rs`)

> **CRITICAL VALHALLA GOTCHA:** Valhalla encodes shapes using **6 digits of precision** (`polyline::decode_polyline(shape, 6)`), NOT Google's default 5! AI Studio **MUST** use precision `6`.

`src/valhalla.rs` defines the `RoutingBackend` trait (`status`, `route`, `trace_attributes`, `sources_to_targets`, `isochrone`) implemented by `ValhallaClient` so routing backends stay cleanly abstracted and testable behind a common interface.

### 3.1 Required Endpoints
1. **`GET /status`** — Health check on startup and `/health`.
2. **`POST /route`** — Turn-by-turn routing with `alternates: 2`, `costing`, `costing_options`, `exclude_locations`, and `exclude_polygons` (fanned out concurrently across up to `routing.parallel_profiles_max` route profiles when unconstrained).
3. **`POST /trace_attributes`** — Map-matching recent GPS breadcrumbs (`shape_match: "map_snap"`) to get snapped road name, OSM `way_id`, speed limit, and heading.
4. **`POST /sources_to_targets`** — Millisecond many-to-many travel time/distance matrix for scoring candidate stops, batched 1-to-N geofence ETA evaluation, and feeding the VRP solver.
5. **`POST /isochrone`** — Reachability polygons (`contours: [{"time": N}]`) for Phase 2 Time-Space Prisms (forward and reverse polygons fetched concurrently via `tokio::try_join!`).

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

**Route Waypoints & Costing Preferences (`src/valhalla.rs`):**
* Each waypoint in `RouteRequest.waypoints` is a typed `RouteWaypoint { lat, lon, kind: Break | Through | Via, radius_m: Option<u32> }`. Origin, stops, and destination serialize as `"type": "break"`; road/chowk/area shaping points serialize as `"type": "through"` (with optional `radius` e.g. `45 m` for junctions, `350 m` for neighborhood pass-throughs) so Valhalla routes continuously without splitting legs or dwelling.
* `RouteRequest.route_prefs` translates `SpatialIntent.route_prefs` into Valhalla `costing_options` overrides (`main_roads`/`no_alleys` → `use_living_streets: 0.0`, `alley_factor: 10.0`, `service_penalty: 120`; `no_highways` → `use_highways: 0.0`; `no_tolls` → `use_tolls: 0.0`; `no_ferries` → `use_ferries: 0.0`; `no_unpaved` → `exclude_unpaved: true`, `use_tracks: 0.0`; `no_flyovers` → `use_bridges: 0.0` + bridge segment exclusions; `well_lit`/`night_safe` → `use_lit: 1.0`, `alley_factor: 8.0`; `fewer_turns` → `maneuver_penalty: 30`; `shortest` → `shortest: true`).

---

## 4. Single-Shot Declarative Intent Compiler (`src/executor/`)

`LocationEngine` is decomposed into focused submodules under `src/executor/`:
* `executor/mod.rs` — `LocationEngine` state (including `PlanCache`, `DisambiguationCache`, write-invalidated `cached_watches`/`cached_geofences`, and H3 Res 10 `locality_cache`), `total_plan_budget_ms` Tokio timeout guard, `execute()`, `compare_candidates()`, `select_candidate()`, `resolve_disambiguation()`, telemetry intake, ambient snapshot, and constraint-preserving `resolve_alert()` (for `CORRIDOR_MATCH` stop splicing and `OFF_ROUTE` rerouting)
* `executor/normalize.rs` — Indian road abbreviation expansion (`rd`, `ngr`, `chk`, `no`, `nh`), chained-via splitting (`->`, `and`), strict road-number locking (`Road 1 != Road 2`), bounded Levenshtein typo tolerance on non-numeric tokens $\ge 4$ chars, and spatial preposition parsing (`beside`, `next to`, `behind`, `along`, `past`)
* `executor/via.rs` — typed pass-through resolution (`Road`, `Junction`, `Area`, `LandmarkRoad`): selects corridor-closest `osm_roads` segment(s) for long highways/Ring Roads, enforces strict road-number matching on fallback lookups, emits single `45 m`-radius `through` waypoints for chowks/junctions, emits `350 m`-radius arterial `through` waypoints for `via_areas` neighborhoods, and snaps landmark-anchored phrases to adjacent `osm_roads` segments
* `executor/avoid.rs` — ephemeral per-trip `avoid_places` resolver (never mutates `private_overlay`): converts avoided roads/flyovers/areas into narrow buffered `exclude_polygons` and sampled `exclude_locations` (within Valhalla's 50-point cap) and retries once if post-route inspection detects an unblocked edge
* `executor/loops.rs` — round-trip (`dest = origin`) and `target_distance_km` / `time_budget_min` triangular loop generation with 1-shot distance calibration retry
* `executor/search.rs` — `search_nearby`, concurrent forward/reverse `isochrone` prism queries, and concurrent corridor stop matrix/overlay/open-status resolution (including `"food"` / `"atm"` category synonyms, prefix/suffix polyline slicing for `before_via` / `after_via` stops, and `near` anchor bias)
* `executor/routing.rs` — `execute_routing_intent`, stationary ambiguity detection (`DisambiguationCache`), concurrent multi-profile route synthesis (`main_roads`, `fewer_turns`, primary) + deduplication, concurrent AQI BreathBudget & `route_prefs` scoring, `PlanCache` population, conditional traffic/rain fallback evaluation, ETA/fuel-range calculation, and **Post-Route Compliance Verification**
* `executor/plan_cache.rs` — bounded TTL LRU `PlanCache` (`capacity: 32`, `ttl: 900 s`), `DisambiguationCache` (`ttl: 300 s`), and `<1 ms` `compare_cached_candidates` (Venn road diff, H3 Res 9 overlap ratio, peak divergence, and time/distance/AQI deltas)

---

## 5. Phase 2 — Constraint-Aware Partial-Order VRP & Time-Space Prisms (`src/vrp.rs`)

### 5.1 Multi-Stop & Via-Anchor Sequencing (Exact Held-Karp Solver for $N \le 8$ Nodes)
Pure-Rust Held-Karp dynamic programming solver over the Valhalla `/sources_to_targets` time matrix:
* **Hard Constraints:**
  * `order == "first"` $\implies$ node belongs to the leading prefix.
  * `order == "last"` $\implies$ node belongs to the trailing suffix (e.g., cold groceries right before home).
  * `prereq_mask: usize` $\implies$ arbitrary partial-order DAG edges enforcing ordered `via_roads` / `via_areas` chains ($V_0 \to V_1 \to \dots$) and stop-to-via ordering (`before_via`, `after_via`).
  * `before_hhmm` $\implies$ $t_{\text{arrival}}(i) + \text{service\_min}(i) \le t_{\text{deadline}}(i)$ (default service dwell: 5 min for stops, 0 min for pass-through anchors).
* **Objective:** Minimize total arrival time at `destination`. If infeasible, return `feasible: false` with an explicit explanation of which deadline or precedence conflicted.

### 5.2 Dynamic Time-Space Prism (`action == "isochrone"`)
Given origin $A$, optional next location $B$, and `time_budget_min` $T$:
* Call Valhalla `/isochrone` from $A$ for $T/2$ (and reverse isochrone from $B$ if $B \neq A$).
* Convert the GeoJSON polygon into H3 Res 9 cells via `h3o::geom`.
* Intersect with `osm_pois` and `active_watches` to return only stops physically reachable within the time budget.