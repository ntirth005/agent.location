# 00 — AI Studio Governance, Anti-Deviation Contract & Standalone Build Plan

> **Document Role:** Master System Prompt & Execution Contract for building the standalone Rust **`location`** spatial intelligence engine independently using Google AI Studio (with web search / internet access enabled).
> **Scope:** Pure standalone single-crate Rust application (`locationd` + `osm_ingest`) tested locally via HTTP (`curl`), CLI replay, and mobile GPS/IMU streams. External agent-fleet / IPC integration is intentionally **out of scope** for this build and deferred until the core spatial engine is proven.

---

## 1. Prime Directive (Strict Anti-Deviation Contract)

You are implementing a single-crate, headless, low-CPU, 2D **Spatial Intelligence Engine** in Rust (`location`). It owns local OpenStreetMap POI data, Valhalla routing, Uber H3 lookahead corridors, personal spatial memory, 3-tier traffic/weather/AQI awareness, and proactive alert generation behind a clean **hexagonal (ports-and-adapters)** boundary.

The keywords **MUST**, **MUST NOT**, **REQUIRED**, **SHOULD**, and **MAY** across all six documents are interpreted strictly per **RFC 2119**.

### 1.1 Non-Negotiable Invariants (DO NOT VIOLATE)
1. **Single-Crate Pure Rust Lock:** The entire project (`locationd` server binary, `osm_ingest` CLI binary, and core library) **MUST** be written in 100% Rust (Edition 2021 or 2024, matching host `rustc`). You **MUST NOT** create multi-crate SDK workspaces, Python/Node.js/Go wrappers, or external IPC socket layers.
2. **Hexagonal Core Lock:** All spatial logic (`LocationEngine`: Valhalla, H3, SQLite memory, Lookahead Radar, VRP, feeds) **MUST** live inside a transport-agnostic Rust library (`src/engine/`). It **MUST NOT** depend on `axum`, HTTP types, or external agent protocols. Inbound requests enter via typed Rust methods; outbound proactive alerts leave exclusively through an `EventSink` trait.
3. **Headless / Zero-3D Lock:** You **MUST NOT** add 3D navigation, MapLibre frontend code, WebGL/GPU shaders, raster tile renderers, or Valhalla elevation tiles.
4. **Database Lock:** You **MUST** use embedded **SQLite in WAL mode** (`rusqlite` with `bundled`) + pure-Rust **Uber H3** (`h3o`). You **MUST NOT** introduce PostgreSQL, PostGIS, MongoDB, Cosmos DB, or Redis as mandatory runtime dependencies.
5. **Single-Shot Intent Lock:** Complex spatial queries (routing + multi-stop constraints + corridor POIs + detours + traffic/weather avoidance) **MUST** execute in one deterministic call via a flat, compact `SpatialIntent` JSON structure (depth $\le 3$) rather than multi-round-trip chatty APIs.
6. **Integration-Ready Habits (Lightweight & Zero-Boilerplate):**
   * Keep `SpatialIntent` and `MemoryMutation` JSON schemas flat and bounded ($\le 4\text{ KiB}$ schema size) so any LLM or future orchestrator can call them cleanly.
   * Gate all persistent writes to `private_overlay` and `geofence_rules` behind an explicit `allow_persistent_writes: bool` parameter on the engine boundary.
   * Generate deterministic **UUIDv5** alert IDs over `(trip_id, event_type, watch_id, poi_id)` so duplicate suppression works identically in terminal logs, webhooks, or future agent hubs.
7. **No Silent Stubs:** You **MUST NOT** leave `todo!()`, `unimplemented!()`, or fake hardcoded coordinates in any Gate declared complete. Missing external API keys **MUST** fall back cleanly to `NoopTrafficProvider` and `OfflineWebEnricher`.

---

## 2. Explicit Tool-Use Matrix for Google AI Studio

Follow this deterministic policy on **when** to invoke external tools (Google Search / URL Fetch / Code Execution) versus when to trust these specification documents strictly:

| Situation | Action Required | Source of Truth |
| :--- | :--- | :--- |
| **Hexagonal architecture, `SpatialIntent` / `MemoryMutation` / `WatchOp` JSON shapes, `EventSink` trait, SQLite DDL, and resource limits** | **DO NOT SEARCH THE WEB.** Follow these specs verbatim. | **Documents 01, 02, 03** |
| **Crate versions, Cargo feature flags, Rust API signatures (`h3o 0.11`, `axum 0.8`, `reqwest 0.13`, `rusqlite`, `osmpbf 0.3`, `polyline`, `trait-variant`)** | **MUST SEARCH** `docs.rs` / `crates.io` before writing `Cargo.toml` or calling unfamiliar methods (e.g., `axum 0.8` `/{id}` path params, `reqwest 0.13` default `rustls`). | Live `docs.rs` + `crates.io` matching host `rustc --version`. |
| **Valhalla HTTP endpoint JSON payloads (`/route`, `/trace_attributes`, `/sources_to_targets`, `/isochrone`, `costing_options`, `exclude_locations`)** | **MUST SEARCH** official `valhalla.github.io/valhalla/api/` docs before coding `valhalla.rs` if any field name is uncertain. | Official Valhalla API Docs + Document 03. |
| **External HTTP APIs (Open-Meteo Weather & Air Quality, TomTom Flow/Incidents, HERE Traffic, Mappls, SearXNG/Brave)** | **MUST SEARCH** current endpoint URLs, query parameters, and response schemas before coding `feeds/`. | Official provider docs + Document 04. |
| **Docker Valhalla image tags & environment variables** | **MUST SEARCH** `github.com/nilsnolde/docker-valhalla` if Docker Compose fails to pull or build tiles. | `nilsnolde/docker-valhalla` + Document 05. |
| **Compiler errors, borrow-checker failures, or test failures** | **MUST INSPECT** exact error message; search `docs.rs` only for API signature mismatches, never blindly rewrite unrelated modules. | Local `cargo check` / `cargo test` output. |

---

## 3. Document Index & Dependency Order

Read all six documents before writing the first line of code:

| File | Scope | Governs |
| :--- | :--- | :--- |
| **`00_ai_studio_governance_standalone_build_plan.md`** | Anti-deviation rules, tool matrix, phased build gates | Execution discipline |
| **`01_architecture_standalone_boundaries.md`** | Single-crate hexagonal layout, `LocationEngine` + `EventSink` ports, CPU/RAM budgets, config | `Cargo.toml`, `src/main.rs`, `src/config.rs`, `src/ports.rs` |
| **`02_standalone_engine_api_http_harness.md`** | Standalone Engine JSON Contracts (`execute`, `memory`, `watch`, `resolve`), `EventSink` alerts & local HTTP/CLI test harness | `src/types.rs`, `src/http_api.rs`, `src/sinks.rs` |
| **`03_spatial_core_memory_routing.md`** | SQLite WAL DDL, `h3o` indexing, Valhalla precision-6 client, Single-Shot Intent Compiler, VRP | `src/memory.rs`, `src/valhalla.rs`, `src/executor.rs`, `src/vrp.rs` |
| **`04_telemetry_traffic_enrichment.md`** | Mobile GPS/IMU intake, Lookahead Radar, 3-Tier Traffic, Open-Meteo Rain/AQI, Lazy Web Cache, Geofences | `src/telemetry.rs`, `src/radar.rs`, `src/geofence.rs`, `src/feeds/` |
| **`05_data_pipeline_testing_local_verification.md`** | Pure-Rust OSM PBF ingestor, Docker Valhalla, automated tests & `curl` / GPS replay cookbook | `src/bin/osm_ingest.rs`, `docker-compose.yml`, `tests/` |
| **`06_conversation_agent_integration.md`** | Bidirectional contract between `location` and `conversation_agent` (HTTP/Webhook + future thin `EventSink` / IPC adapter) | Integration contract & tool definitions |

---

## 4. Checkpointed Build Stages (Mandatory One-by-One Execution Order)

You **MUST** build, verify, and get green checks **one Stage at a time**. Do **NOT** start Stage $N+1$ until Stage $N$ passes with zero clippy warnings (`cargo clippy --all-targets -- -D warnings`) and green tests (`cargo test`).

### Phase 1 — Core Standalone Spatial Engine & Local HTTP/Phone MVP

* **Stage 0 — Crate Skeleton, Config, Hexagonal Ports, SQLite WAL & Two-Pass OSM Ingestor (`01`, `03`, `05`)**
  * Initialize single Rust crate `location` (`Cargo.toml`, `config.example.toml`, `docker-compose.yml`).
  * Implement `src/lib.rs`, `src/config.rs`, `src/ports.rs` (`EventSink` trait + `EngineError` + deterministic UUIDv5), `src/types.rs`, `src/sinks.rs` (`EventBufferSink` + `LogWebhookSink` + `CompositeSink`), `src/memory.rs` (all 10 SQLite WAL tables + `osm_pois_fts` FTS5 external-content index with sync triggers, read/write connection split via `spawn_blocking`, `MemoryMutation` rule-type/geofence mapping, `allow_persistent_writes` guard), and `src/bin/osm_ingest.rs` (two-pass pure-Rust `osmpbf` node + way centroid ingestor covering everyday POI categories, neighborhoods, transit stations, airports, malls, parks, parking, and landmarks).
  * **Exit Criteria:** `cargo clippy` clean; unit tests pass for SQLite WAL DDL, FTS5 substring matching, H3 `u64 <-> i64` round-trip, `EventBufferSink` dedup/ring cap, `MemoryMutation` write guard, and `osm_ingest` tag normalization.

* **Stage 1 — Valhalla Client & Single-Shot Intent Compiler (`02`, `03`)**
  * Implement `src/valhalla.rs` (precision-6 polyline codec, `/status`, `/route`, `/trace_attributes`, `/sources_to_targets`, `/isochrone`, 4 vehicle costing profiles).
  * Implement `src/executor.rs` (`LocationEngine::execute`, `mutate_memory`, `sync_watch`, Private Overlay priority, FTS5 name resolution, non-hijacking `start_guidance` flag + `action: "eta"`, radial H3 `action: "search_nearby"`, `depart_at`/`arrive_by` time-slot planning via `edge_speed_history`, `action: "trip_history"`, origin–destination bbox pre-filtered & 50-point capped exclusions, H3 Res 9 corridor expansion, Phase-1 greedy stop ordering).
  * **Exit Criteria:** Mocked Valhalla HTTP listener tests pass (`test_valhalla_polyline_precision6`, `test_private_overlay_priority`, `test_write_safety_guard`, `test_fts5_place_and_station_lookup`, `test_search_nearby_and_no_guidance_hijack`, `test_arrive_by_departure_planning`, exclusion bbox/cap enforcement).

* **Stage 2 — Local Axum 0.8 HTTP API & Mobile Telemetry Server (`02`, `04`)**
  * Implement `src/http_api.rs`, `src/telemetry.rs`, and `src/main.rs` (`locationd` with explicit Tokio worker thread cap):
    * `GET /health` (unauthenticated)
    * `POST /v1/execute`, `POST /v1/memory` (`X-Allow-Persistent-Writes` header), `POST /v1/watches`, `GET /v1/snapshot`, `GET /v1/events`, `POST /v1/events/{alert_id}/resolve`
    * `POST /v1/telemetry` (single or batch) + `GET /v1/telemetry/ws` (constant-time Bearer auth, GPS accuracy/jump/timestamp filtering)
  * **Exit Criteria:** Full HTTP + WebSocket router integration tests pass (401 auth rejection, 403 write-guard refusal, routing, memory, watch, and telemetry streaming).

* **Stage 3 — Lookahead Radar, 3-Tier Traffic, Rain Hazards, Lazy Web Enricher & Geocoder (`04`)**
  * Implement `src/radar.rs` (async actor, motion state machine, auto-pinning `"last_parked"` & writing `trip_log` on `MOVING -> STATIONARY`, locality + nearest landmark enrichment in `AmbientContext`, throttled `/trace_attributes` map-matching, Tier 2 offline EWMA speed learning, Bayesian posterior habit destination inference, 1.5 km guided / 1 km free-roam cone H3 lookahead, deterministic UUIDv5 `CORRIDOR_MATCH`, signed heading-projected >200 m stale withdrawal, `resolve_alert` route splicing & 4-hour rejection cooldown).
  * Implement `src/feeds/` (`TrafficProvider` with `Noop` + TomTom/HERE/Mappls + H3 Res 7 cache, Open-Meteo rain auto-exclusion, `WebEnricher` with `Offline`/SearXNG/Brave/Gemini + 30-day SQLite TTL cache & 2.5 s timeout, `GeocoderProvider` with `Noop`/Photon/Nominatim + 1 req/s rate limit + `geocode_cache`) and `locationd export-predicted-traffic`.
  * **Exit Criteria:** Deterministic replay of `tests/fixtures/sample_trace.json` passes (`test_rain_hazard_auto_exclusion`, `test_corridor_watch_single_fire_and_withdraw`, `test_resolve_approved_splices_stop`, `test_habit_destination_inference`, `test_auto_last_parked_and_trip_log`).

### Phase 2 — Advanced Spatial Intelligence & Sensors (Start Only After Stage 3 Is Green)

* **Stage 4 — Constraint-Aware VRP Errand Chaining & Time-Space Prisms (`03`)**
  * Implement `src/vrp.rs` (exact Held-Karp / branch-and-bound solver for $N \le 8$ stops with `first`/`last` precedence and `before_hhmm` deadlines + dwell time) and `action == "isochrone"` GeoJSON-to-H3 Res 9 prism intersection via `h3o::geom::TilerBuilder`.
  * **Exit Criteria:** `test_vrp_precedence_and_deadline` (feasible ordering + infeasible deadline explanation) and isochrone reachability tests pass.

* **Stage 5 — BreathBudget AQI, Passive IMU Potholes, Dead Reckoning, Regret Audit, Range Guard & Dynamic Geofences (`04`)**
  * Implement Open-Meteo AQI BreathBudget scoring, Z-axis IMU 2-trip pothole auto-tagging, GNSS+IMU tunnel dead reckoning (3–45 s dropouts), `regret_log` ETA calibration, Fuel/EV range guard, and `src/geofence.rs` (dynamic ETA `GEOFENCE_ACTION` with approval-gated webhook execution).
  * **Exit Criteria:** `test_pothole_two_trip_threshold`, BreathBudget AQI scoring, dead-reckoning continuity, regret calibration, range warning, and geofence trigger/approval tests pass.

### Phase 3 — External Agent Integration (MANDATORY STOP & CONFIRM GATE)

* **Stage 6 — `conversation_agent` Integration (`06`) — *(HOLD: ASK BEFORE IMPLEMENTING)***
  * **STOP RULE:** `06_conversation_agent_integration.md` is scheduled to be updated by the user before this stage begins. Do **NOT** implement Stage 6 automatically after Stage 5. You **MUST** pause, notify the user that Stages 0–5 are complete, and explicitly ask for the updated `06_conversation_agent_integration.md` specification and approval before writing any `conversation_agent` integration bridge or protocol changes.

---

## 5. Deviation Self-Audit Checklist (Run Before Every Response)

Before presenting code for any Gate, verify every item:
- [ ] Is the project strictly a single Rust crate with zero external agent-protocol or IPC socket boilerplate?
- [ ] Is `LocationEngine` completely decoupled from `axum` via plain Rust input/output structs and the `EventSink` trait?
- [ ] Does `valhalla.rs` decode polylines with **precision 6** (never 5)?
- [ ] Are all blocking SQLite calls wrapped in `tokio::task::spawn_blocking` (or dedicated DB worker channel)?
- [ ] Does every `EventSink` alert use a deterministic UUIDv5 ID per `(trip_id, event_type, watch_id, poi_id)`?