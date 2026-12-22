# 01 — Architecture, Resource Budgets & Hexagonal Boundaries

> **Goal:** Define the clean single-crate **hexagonal (ports-and-adapters)** architecture of `location`, strict CPU/RAM envelopes, and runtime configuration so you can build, run, and test the spatial engine independently today—and bolt on any external agent transport later without touching core spatial code.

---

## 1. Hexagonal Architecture (Zero Transport Coupling)

The core **`LocationEngine`** owns all geospatial data, routing, memory, and real-time radar logic. It knows **nothing** about HTTP frameworks, Unix sockets, or external agent protocols.

```text
                       ┌──────────────────────────────────────┐
                       │   Inbound Adapters (Swappable Edge)  │
                       │  • Axum Local HTTP API (/v1/*)       │
                       │  • Mobile GPS/IMU HTTP & WebSocket   │
                       │  • Future: Any Agent IPC Adapter     │
                       └──────────────────┬───────────────────┘
                                          │ Plain Rust Structs
                                          ▼
┌─────────────────────────────────────────────────────────────────────────┐
│                     LocationEngine (Pure Rust Core)                     │
│                                                                         │
│  ┌───────────────────────┐   ┌────────────────────┐   ┌──────────────┐  │
│  │ Single-Shot Compiler  │   │ Lookahead Radar    │   │ External     │  │
│  │ (executor.rs, vrp.rs) │   │ (radar.rs,         │   │ Feeds        │  │
│  │ • execute(Intent)     │   │  geofence.rs)      │   │ (feeds/)     │  │
│  │ • mutate_memory(...)  │   │ • ingest_gps(Fix)  │   │ • 3-T Traffic│  │
│  │ • sync_watch(...)     │   │ • resolve_alert()  │   │ • Rain / AQI │  │
│  └───────────┬───────────┘   └─────────┬──────────┘   │ • Web Cache  │  │
│              └────────────┬────────────┘              └──────┬───────┘  │
│                           ▼                                  ▼          │
│         ┌───────────────────────────────────────────────────────┐       │
│         │ Local World & Memory (memory.rs + valhalla.rs)        │       │
│         │ • SQLite WAL (osm_pois, private_overlay, habit_trips) │       │
│         │ • Uber H3 (h3o) Res 9 / 10 instant corridor lookup    │       │
│         │ • Valhalla Loopback HTTP (127.0.0.1:8002, 2 threads)  │       │
│         └───────────────────────────────────────────────────────┘       │
└─────────────────────────────────────────┬───────────────────────────────┘
                                          │ trait EventSink
                                          ▼
                       ┌──────────────────────────────────────┐
                       │   Outbound Adapters (Swappable Edge) │
                       │  • Terminal Logger + In-Memory Ring  │
                       │  • Optional Local Webhook POST       │
                       │  • Future: Any Agent Push Sink       │
                       └──────────────────────────────────────┘
```

---

## 2. The Two Clean Ports (`src/ports.rs`)

### 2.1 Inbound Port (`LocationEngine` Public Methods)
Every adapter (today's Axum HTTP server, CLI test scripts, or a future agent bridge) calls only these methods on `Arc<LocationEngine>`:

```rust
impl LocationEngine {
    /// Single-shot declarative spatial query (route, corridor POIs, snapshot, isochrone).
    pub async fn execute(&self, intent: SpatialIntent) -> Result<SpatialResult, EngineError>;

    /// Deterministic <1ms Venn set-diff + H3 overlap + peak-divergence comparison between two cached candidates.
    pub async fn compare_candidates(
        &self,
        req: PlanCompareRequest,
    ) -> Result<PlanCompareResult, EngineError>;

    /// Activates/returns a cached route candidate (r1/r2/r3) by plan_id without re-routing.
    pub async fn select_candidate(
        &self,
        req: PlanSelectRequest,
    ) -> Result<SpatialResult, EngineError>;

    /// Resumes an ambiguous planning request using a server-cached disambiguation_token and user choice.
    pub async fn resolve_disambiguation(
        &self,
        req: ResolveDisambiguationRequest,
    ) -> Result<SpatialResult, EngineError>;

    /// Reads or mutates Private Overlay notes, road avoid rules, or ETA geofences.
    /// `allow_persistent_writes == false` refuses any mutating op with EngineError::Refused.
    pub async fn mutate_memory(
        &self,
        cmd: MemoryMutation,
        allow_persistent_writes: bool,
    ) -> Result<MemoryResult, EngineError>;

    /// Registers, removes, or lists decoupled corridor watches (e.g., grocery/errands).
    pub async fn sync_watch(&self, cmd: WatchCommand) -> Result<WatchResult, EngineError>;

    /// Feeds a validated GPS/IMU fix into the Lookahead Radar actor.
    pub async fn ingest_telemetry(&self, fix: TelemetryFix) -> Result<bool, EngineError>;

    /// Returns a compact, real-time ambient snapshot (speed, road, heading, ETA, rain flag).
    pub async fn ambient_snapshot(&self) -> AmbientContext;

    /// Applies a user decision (approved/rejected/expired) to a pending proactive alert.
    pub async fn resolve_alert(&self, res: AlertResolution) -> Result<ResolutionOutcome, EngineError>;
}
```

### 2.2 Outbound Port (`EventSink` Trait)
Use `trait-variant` (`#[trait_variant::make(EventSink: Send)]`) so background tasks (`radar.rs`, `geofence.rs`) emit proactive events without caring who consumes them:

```rust
#[trait_variant::make(EventSink: Send)]
pub trait LocalEventSink: Sync + 'static {
    /// Proactive alert (CORRIDOR_MATCH, HAZARD_ALERT, TRIP_INFERRED, GEOFENCE_ACTION, NAVIGATION_CUE, OFF_ROUTE).
    async fn emit_alert(&self, alert: SpatialAlert);

    /// Retracts a previously emitted pending alert (e.g., user drove past the shop or turn).
    async fn withdraw_alert(&self, alert_id: &str, reason: &str);

    /// Silent periodic ambient context update (non-interrupting state for external consumers).
    async fn publish_ambient(&self, ctx: AmbientContext);
}
```
In standalone mode, wire a `CompositeSink` that writes every alert to:
1. Structured `tracing` logs (human-readable terminal output),
2. An in-memory bounded ring buffer (`VecDeque<SpatialAlert>`, capacity 100) queryable via `GET /v1/events`,
3. An optional HTTP webhook URL (`config.events.webhook_url`) if configured, and
4. When `[saiy].enabled = true`, `SaiyEventSink` (`announce`/`ask`/`withdraw_interaction` on `agent.sock` + typed ambient updates on `board.sock`).

### 2.3 Optional UI / HUD Wrapper Boundary
The `location` crate and `locationd` daemon are strictly **headless by design** (zero bundled UI framework, map renderer, or browser runtime). Instead, the engine exposes structured navigation state so any optional external UI/HUD wrapper (mobile screen, web HUD, handlebar display, or voice assistant) can render live guidance without modifying the Rust core:
* **Route Geometry & Maneuvers:** `SpatialResult` returns `encoded_polyline6`, structured `maneuvers` (`direction`, `instruction`, `street_name`, `lat`/`lon`, `length_m`, `recommended_turn_speed_kph`), optional `plan_id` + `candidates` (`RouteCandidateSummary`), and optional stationary `disambiguation` prompts.
* **Live Turn-Ahead & Stop State:** `GET /v1/snapshot` (and `EventSink::publish_ambient`) includes `next_turn` (`UpcomingTurn`) and `next_stop` (`UpcomingStop`) with live distance, dynamic remaining `eta_min`, braking distance, deceleration advisory, wet-road margin flag, and back-to-back `then_direction`.
* **Event Stream:** `GET /v1/events` (and optional webhook / Saiy `agent.sock`) delivers timed `NAVIGATION_CUE`, `OFF_ROUTE`, `CORRIDOR_MATCH`, `HAZARD_ALERT`, and `GEOFENCE_ACTION` events with concise `spoken_brief` strings.

---

## 3. Hard Resource Budgets (Design Targets)

All architectural choices **MUST** stay within these bounds on a 16 GB RAM, 4–8 core Linux laptop with **0 GPU**:

| Component | Idle RAM | Active Peak RAM | Cold Start | CPU Usage | GPU |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **`locationd` (Rust)** | **15 – 35 MB** | **60 – 120 MB** | < 50 ms | < 1% idle, < 10% burst | **None (0)** |
| **Valhalla (City / Zone)** | **250 MB – 1.2 GB** | **500 MB – 2.0 GB** | ~2 s *(from `.tar`)* | 2 server threads max | **None (0)** |
| **SQLite + H3 DB** | 16 MB cache cap | 32 MB cap | < 5 ms | Negligible | **None (0)** |

### Mandatory Memory Hygiene Rules
* SQLite `PRAGMA cache_size = -16384;` (16 MiB cap), `PRAGMA journal_mode = WAL;`, `PRAGMA temp_store = MEMORY;`, and `prepare_cached` on hot-path SQL queries.
* Cap Tokio worker threads via explicit `tokio::runtime::Builder::new_multi_thread().worker_threads(config.runtime.worker_threads)` (default `2`).
* Never load full `osm_pois` or `osm_roads` into RAM; query strictly via indexed `h3_res9` / `h3_res10`, SQLite 2D R-Tree (`osm_roads_rtree`), and FTS5 / trigram FTS5 virtual tables.
* Bound runtime memory caches: live telemetry breadcrumb ring buffer (**500 fixes**), event ring buffer (**100 alerts**), `PlanCache` (**32 plans**, 15 min TTL), `DisambiguationCache` (5 min TTL), and write-invalidated in-memory snapshots of active watches, geofence rules, and H3 Res 10 locality lookups.

---

## 4. Single-Crate Directory Layout

```text
├── Cargo.toml                        # Single crate `location` (lib + locationd + osm_ingest + 10 integration tests)
├── docker-compose.yml                # Local Valhalla (no elevation, 2 threads)
├── config.example.toml
└── crates/
    ├── docs/                         # These 7 specification documents (00..06)
    └── location/
        ├── src/
        │   ├── lib.rs                # Public re-exports (LocationEngine, ports, types, RoutingBackend, plan_cache)
        │   ├── main.rs               # Loads config, builds LocationEngine + CompositeSink (+ optional Saiy UDS), serves Axum
        │   ├── config.rs             # TOML + env-var configuration loader
        │   ├── ports.rs              # EventSink trait + EngineError + deterministic UUIDv5
        │   ├── types.rs              # SpatialIntent, SpatialResult, PlanCompare/Select, Disambiguation, Alerts, TelemetryFix
        │   ├── sinks.rs              # Standalone sinks: tracing logger, ring buffer, optional webhook POST
        │   ├── agent_link.rs         # Saiy UDS agent_link server (location.sock, SO_PEERCRED, AgentCard, idempotency, compact output)
        │   ├── saiy_sink.rs          # Saiy EventSink adapter (announce/ask/withdraw_interaction to agent.sock)
        │   ├── board.rs              # Thin Saiy board.sock client (typed [namespaces.location] keys only)
        │   ├── http_api.rs           # Axum 0.8 local control API (/v1/execute, /v1/plan/*, /v1/memory, /v1/watches, /v1/events)
        │   ├── telemetry.rs          # Axum 0.8 mobile GPS/IMU intake (POST /v1/telemetry + WebSocket)
        │   ├── valhalla.rs           # RoutingBackend trait + Valhalla HTTP client + precision-6 polyline codec
        │   ├── memory/               # Modular SQLite WAL store (H3 + R-Tree + FTS5 + trigram FTS5)
        │   │   ├── mod.rs            # WAL pool, DDL + idempotent index/R-Tree/trigram migration & backfill, H3 helpers
        │   │   ├── pois.rs           # POI H3/bbox/FTS5/trigram + locality/landmark queries
        │   │   ├── roads.rs          # Linear road polyline6 + R-Tree bbox/bridge + FTS5/trigram queries
        │   │   ├── overlay.rs        # Private overlay aliases, notes, exclusions, geofences, watches
        │   │   └── history.rs        # habit_trips, trip_log, edge_speed_history, regret_log, web/geocode caches
        │   ├── executor/             # Modular Spatial Planning Pipeline
        │   │   ├── mod.rs            # LocationEngine struct, runtime caches, total_plan_budget_ms, execute/compare/select/disambiguate/resolve_alert
        │   │   ├── normalize.rs      # Indian road/place abbreviation expansion, fuzzy match, strict number lock
        │   │   ├── via.rs            # Typed ViaKind (Road, Junction, Area, LandmarkRoad) + corridor segment stitching
        │   │   ├── avoid.rs          # Corridor-clipped avoid polygons/points + iterative bypass retry
        │   │   ├── search.rs         # Radial search_nearby, concurrent isochrone prism, concurrent corridor stop selection & enrichment
        │   │   ├── routing.rs        # Concurrent multi-profile synthesis, stationary disambiguation, post-route compliance, ETA/fuel
        │   │   ├── loops.rs          # Round-trip & calibrated target_distance_km loop generator
        │   │   └── plan_cache.rs     # Bounded TTL LRU PlanCache, DisambiguationCache & <1ms Venn/H3/divergence comparison
        │   ├── vrp.rs                # Exact Held-Karp DP with general partial-order prereq_mask + deadlines
        │   ├── navigation.rs         # Windowed O(1) polyline projection, dynamic ETA, speed-adaptive turn guidance & 2-tick off-route detection
        │   ├── radar.rs              # Lookahead Radar actor: map-match, cached watches/locality, habit inference, watch match, TBT/off-route cues
        │   ├── geofence.rs           # Cached rules + batched 1:N Valhalla matrix ETA threshold automations
        │   ├── feeds/
        │   │   ├── mod.rs            # Traits: TrafficProvider, WeatherAqiProvider, WebEnricher, GeocoderProvider
        │   │   ├── traffic.rs        # Parallel TomTom/HERE/Mappls corridor poller + SQLite predicted speeds + cache eviction
        │   │   ├── weather_aqi.rs    # Open-Meteo rain hazard + H3 Res 7 deduplicated concurrent AQI batching + negative backoff
        │   │   ├── enricher.rs       # Lazy web enricher (Offline / SearXNG / Brave / Gemini Search) + 30-day TTL cache
        │   │   └── geocoder.rs       # Optional lazy address geocoder (Noop / Photon / Nominatim) + 30-day SQLite cache
        │   └── bin/
        │       └── osm_ingest.rs     # Pure-Rust .osm.pbf -> SQLite H3 + R-Tree + FTS5/trigram (POIs & named roads)
        └── tests/
            ├── memory_and_ports.rs
            ├── routing_and_intent_compiler.rs
            ├── path_robustness_suite.rs
            ├── http_api_and_telemetry.rs
            ├── radar_and_external_feeds.rs
            ├── vrp_and_isochrone_prism.rs
            ├── sensors_aqi_and_geofences.rs
            ├── turn_by_turn_speed_guidance.rs
            ├── saiy_agent_link_integration.rs
            ├── performance_and_plan_upgrades.rs
            └── fixtures/
                └── sample_trace.json # Synthetic GPS trace for deterministic radar testing
```

---

## 5. Runtime Configuration (`config.example.toml`)

```toml
[runtime]
worker_threads = 2
db_path = "./data/location.db"
valhalla_url = "http://127.0.0.1:8002"
valhalla_timeout_ms = 1500
default_vehicle = "two_wheeler"

[server]
bind_addr = "0.0.0.0:8765"
bearer_token = "CHANGE_ME_STRONG_SECRET"   # Protects telemetry & control endpoints

[radar]
max_gps_accuracy_m = 75.0
corridor_lookahead_m = 1500.0
corridor_width_m = 150.0
free_roam_cone_deg = 30.0
free_roam_lookahead_m = 1000.0
habit_confidence_threshold = 0.75
poi_cooldown_min = 45
fuel_range_km = 250.0
fuel_reserve_km = 40.0
off_route_threshold_m = 75.0
off_route_consecutive_ticks = 2

[events]
ring_buffer_capacity = 100
webhook_url = ""                           # Optional POST target for proactive alerts

[feeds]
traffic_provider = "noop"                  # "noop" | "tomtom" | "here" | "mappls"
traffic_api_key_env = "TRAFFIC_API_KEY"
traffic_poll_interval_s = 240
weather_aqi_enabled = true
rain_flood_threshold_mm_hr = 10.0
aqi_exposure_lambda = 0.05

[enrichment]
provider = "noop"                          # "noop" | "searxng" | "brave" | "gemini_grounding"
endpoint_url = ""
api_key_env = "ENRICH_API_KEY"
cache_ttl_days = 30
request_timeout_ms = 2500

[geocoding]
provider = "noop"                          # "noop" | "photon" | "nominatim"
endpoint_url = ""                          # Override for self-hosted Photon/Nominatim
user_agent = "locationd/0.1 (local-personal-assistant)"
cache_ttl_days = 30
request_timeout_ms = 2000

[saiy]
enabled = false                            # Enable Saiy agent_link (location.sock <-> agent.sock) + board.sock
runtime_dir = ""                           # Override runtime dir; default: $SAIY_RUNTIME_DIR -> $XDG_RUNTIME_DIR/saiy -> /tmp/saiy_uid_<uid>
socket_name = "location.sock"
pid_file = "location.pid"
agent_socket = "agent.sock"
board_socket = "board.sock"
queue_capacity = 1000

[routing]
total_plan_budget_ms = 3500                # End-to-end latency budget for planning intents
parallel_profiles_max = 3                  # Max route profiles synthesized concurrently
plan_cache_capacity = 32                   # Bounded in-memory PlanCache slots
plan_cache_ttl_s = 900                     # PlanCache TTL in seconds (15 min)
disambiguation_ttl_s = 300                 # Stationary disambiguation token TTL (5 min)
clarification_confidence_gap = 0.15        # Score gap below which stationary requests ask for disambiguation

[scoring]
max_candidates = 3                         # Max route candidates returned and cached per plan

[spatial_index]
enable_rtree = true                        # Use SQLite R-Tree 2D spatial index for road bbox queries
enable_trigram_fts = true                  # Use trigram FTS5 fallback for typo/substring search

[agent_output]
max_maneuvers_in_agent_brief = 8           # Cap maneuvers returned over Saiy UDS agent link
include_candidate_polylines = false        # Omit raw candidate polylines on UDS agent link
```

---

## 6. Recommended Crates (2026 Verified Baseline — Check `docs.rs` Before Coding)

* **Async & HTTP:** `tokio` (`rt-multi-thread`, `macros`, `sync`, `time`, `signal`), `axum = "0.8"` (`ws`), `reqwest = "0.13"` (`json` — uses `rustls` by default), `tower-http` (`trace`, `limit`), `trait-variant = "0.1"`
* **Geospatial:** `h3o = "0.11"`, `geo`, `polyline` *(precision 6!)*, `osmpbf = "0.3"` *(for `osm_ingest`)*
* **Storage & Serialization:** `rusqlite` (`bundled`), `serde` (`derive`), `serde_json`, `toml`, `uuid` (`v4`, `v5`), `chrono`
* **Observability & Errors:** `thiserror`, `anyhow`, `tracing`, `tracing-subscriber`