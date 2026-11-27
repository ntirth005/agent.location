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
| **`00_AI_STUDIO_GOVERNANCE_AND_BUILD_PLAN.md`** | Anti-deviation rules, tool matrix, phased build gates | Execution discipline |
| **`01_ARCHITECTURE_AND_STANDALONE_BOUNDARIES.md`** | Single-crate hexagonal layout, `LocationEngine` + `EventSink` ports, CPU/RAM budgets, config | `Cargo.toml`, `src/main.rs`, `src/config.rs`, `src/ports.rs` |
| **`02_SAIY_AGENT_LINK_WIRE_CONTRACT.md`** | Standalone Engine JSON Contracts (`execute`, `memory`, `watch`, `resolve`), `EventSink` alerts & local HTTP/CLI test harness | `src/types.rs`, `src/http_api.rs`, `src/sinks.rs` |
| **`03_SPATIAL_CORE_MEMORY_AND_ROUTING.md`** | SQLite WAL DDL, `h3o` indexing, Valhalla precision-6 client, Single-Shot Intent Compiler, VRP | `src/memory.rs`, `src/valhalla.rs`, `src/executor.rs`, `src/vrp.rs` |
| **`04_TELEMETRY_TRAFFIC_AND_ENRICHMENT.md`** | Mobile GPS/IMU intake, Lookahead Radar, 3-Tier Traffic, Open-Meteo Rain/AQI, Lazy Web Cache, Geofences | `src/telemetry.rs`, `src/radar.rs`, `src/geofence.rs`, `src/feeds/` |
| **`05_DATA_PIPELINE_TESTING_AND_SAIY_HANDOFF.md`** | Pure-Rust OSM PBF ingestor, Docker Valhalla, automated tests & `curl` / GPS replay cookbook | `src/bin/osm_ingest.rs`, `docker-compose.yml`, `tests/` |

---

## 4. Checkpointed Build Gates (Mandatory Execution Order)

You **MUST** build and verify **one Gate at a time**. Do **NOT** start Gate $N+1$ until Gate $N$ passes with zero clippy warnings (`cargo clippy --all-targets`) and green tests (`cargo test`).

### Phase 1 — Core Spatial Engine & Local HTTP/Phone MVP

* **Gate 0 — Single-Crate Skeleton, Config, Ports & Data Pipeline (`01`, `03`, `05`)**
  * Initialize single Rust crate `location` (`Cargo.toml`, `config.example.toml`, `docker-compose.yml`).
  * Implement `src/ports.rs` (`EventSink` trait + `LogWebhookSink` + in-memory `EventBufferSink`), `src/types.rs`, `src/memory.rs` (SQLite WAL DDL), and `src/bin/osm_ingest.rs` (pure-Rust `osmpbf` + `h3o`).
  * **Exit Criteria:** `cargo test` passes; ingesting a city `.osm.pbf` extract populates `data/location.db` in under 10 seconds.

* **Gate 1 — Valhalla Client & Single-Shot Intent Compiler (`02`, `03`)**
  * Implement `src/valhalla.rs` (precision-6 polyline codec, `/status`, `/route`, `/trace_attributes`, `/sources_to_targets`, `/isochrone`).
  * Implement `src/executor.rs` (`LocationEngine::execute`, `mutate_memory`, `sync_watch`) with `private_overlay` priority and `allow_persistent_writes` guard.
  * **Exit Criteria:** Unit tests with mocked Valhalla + integration test against local Docker Valhalla compute routes + corridor POIs with Private Overlay overrides in under 50 ms (excluding web cache miss).

* **Gate 2 — Local HTTP API & Mobile Telemetry Server (`02`, `04`)**
  * Implement `src/http_api.rs` and `src/telemetry.rs` in `axum 0.8`:
    * `POST /v1/execute`, `POST /v1/memory`, `POST /v1/watches`, `GET /v1/events`, `POST /v1/events/{id}/resolve`
    * `POST /v1/telemetry` + `GET /v1/telemetry/ws` (Bearer auth, GPS accuracy & jump filtering)
    * `GET /health`
  * **Exit Criteria:** Full `curl` round-trip tests pass for routing, saving a private note, adding a grocery watch, and streaming GPS fixes.

* **Gate 3 — Lookahead Radar, 3-Tier Traffic, Rain Hazards & Lazy Web Enricher (`04`)**
  * Implement `src/radar.rs` (map-matching, Tier 2 offline EWMA speed learning, free-roam habit inference, 1.5 km H3 lookahead corridor, deterministic UUIDv5 `CORRIDOR_MATCH` emission, stale-prompt withdrawal when passed, and `resolve_alert` route splicing).
  * Implement `src/feeds/` (`TrafficProvider` with `Noop` + TomTom/HERE/Mappls, Open-Meteo live rain auto-exclusion, and `WebEnricher` + 30-day SQLite TTL cache).
  * **Exit Criteria:** Replaying a 10-point GPS trace past a watched supermarket fires `CORRIDOR_MATCH` exactly once, withdraws cleanly if passed unanswered, and splices the stop into the active route when resolved with `"approved"`.

### Phase 2 — Advanced Spatial Intelligence & Sensors (Build Only After Gate 3 Is Green)

* **Gate 4 — Constraint-Aware VRP Errand Chaining & Time-Space Prisms (`03`)**
  * Implement `src/vrp.rs` (exact Held-Karp / branch-and-bound solver for $N \le 8$ stops with `first`/`last` precedence and `before_hhmm` deadlines) and calendar-gap `/isochrone` intersection.
* **Gate 5 — AQI BreathBudget, IMU Auto-Pothole Mapping, Dead Reckoning, Regret Auditing & Geofences (`04`)**
  * Implement Open-Meteo AQI route scoring, Z-axis IMU vibration auto-tagging, GNSS+IMU tunnel dead reckoning, regret calibration log, fuel/EV range guard, and dynamic ETA `GEOFENCE_ACTION` triggers.

---

## 5. Deviation Self-Audit Checklist (Run Before Every Response)

Before presenting code for any Gate, verify every item:
- [ ] Is the project strictly a single Rust crate with zero external agent-protocol or IPC socket boilerplate?
- [ ] Is `LocationEngine` completely decoupled from `axum` via plain Rust input/output structs and the `EventSink` trait?
- [ ] Does `valhalla.rs` decode polylines with **precision 6** (never 5)?
- [ ] Are all blocking SQLite calls wrapped in `tokio::task::spawn_blocking` (or dedicated DB worker channel)?
- [ ] Does every `EventSink` alert use a deterministic UUIDv5 ID per `(trip_id, event_type, watch_id, poi_id)`?