# 05 — Map Data Pipeline, Automated Tests & Local Verification Cookbook

> **Goal:** Provide the reproducible low-resource Docker Valhalla setup, pure-Rust OSM POI ingestion CLI, automated test suite, and local `curl` / GPS replay verification workflow so you can validate every feature end-to-end on your build machine before worrying about external integration.

---

## 1. Map Data Setup & Docker Valhalla (`docker-compose.yml`)

### 1.1 Obtaining a Regional `.osm.pbf` Extract
Do **NOT** download the entire planet (`88+ GB`). Pick one extract and save it as `./valhalla_data/region.osm.pbf`:
* **Single Metro City (Fastest Dev Loop — 15 to 40 MB):** BBBike (`https://extract.bbbike.org/` or `https://download.bbbike.org/osm/bbbike/`), e.g., Mumbai (~25 MB) or Delhi (~36 MB).
* **Indian Regional Zone (105 to 534 MB):** Geofabrik (`https://download.geofabrik.de/asia/india.html`), e.g., `western-zone-latest.osm.pbf` (~215 MB) or `southern-zone-latest.osm.pbf` (~534 MB).

### 1.2 Low-Resource `docker-compose.yml`
```yaml
services:
  valhalla:
    image: ghcr.io/nilsnolde/docker-valhalla/valhalla:latest
    container_name: location_valhalla
    ports:
      - "127.0.0.1:8002:8002"
    volumes:
      - ./valhalla_data:/custom_files
    environment:
      - server_threads=2
      - serve_tiles=True
      - use_tiles_ignore_pbf=True
      - tileset_name=valhalla_tiles
      - build_tar=True
      - build_elevation=False
      - build_admins=False
      - build_time_zones=False
      - build_transit=False
      - update_existing_config=True
    restart: unless-stopped
    healthcheck:
      test: ["CMD-SHELL", "curl --fail -s http://localhost:8002/status || exit 1"]
      interval: 5s
      timeout: 3s
      retries: 20
      start_period: 15s
```

Start Valhalla and verify:
```bash
docker compose up -d
curl -s http://127.0.0.1:8002/status | jq .
```

---

## 2. Pure-Rust OSM POI Ingestor (`src/bin/osm_ingest.rs`)

```bash
cargo run --release --bin osm_ingest -- \
  --pbf ./valhalla_data/region.osm.pbf \
  --db ./data/location.db
```

### Ingestor Logic
1. Perform a fast two-pass `osmpbf 0.3` scan:
   * **Pass 1:** Stream `Element::Node`, `Element::DenseNode`, and `Element::Way`. Emit matching named nodes immediately; for matching named `Way` polygons/buildings (critical for supermarkets, hospitals, and fuel stations mapped as footprints), record their referenced node IDs.
   * **Pass 2 (only if target ways were found):** Re-scan nodes to resolve coordinates of referenced way nodes and compute each way's arithmetic centroid `(avg_lat, avg_lon)` as `way:<id>`.
2. Filter to named elements matching normalized everyday categories:
   * `shop=supermarket|convenience|grocery` $\to$ `"supermarket"`
   * `shop=bakery` $\to$ `"bakery"`
   * `amenity=pharmacy` $\to$ `"pharmacy"`
   * `amenity=fuel` $\to$ `"fuel"`
   * `amenity=charging_station` $\to$ `"ev_charge"`
   * `shop=car_repair|motorcycle_repair` $\to$ `"mechanic"`
   * `amenity=hospital|clinic|dentist` $\to$ `"hospital"`
   * `amenity=cafe|restaurant|fast_food` $\to$ `"food"`
   * `amenity=atm|bank` $\to$ `"atm"`
   * `shop=hardware` $\to$ `"hardware"`
   * `place=suburb|neighbourhood|quarter|locality|town|city` $\to$ `"place"`
   * `railway=station|halt|subway_entrance`, `public_transport=station`, `amenity=bus_station` $\to$ `"transit"`
   * `aeroway=aerodrome|terminal` $\to$ `"airport"`
   * `shop=mall|department_store` $\to$ `"mall"`
   * `leisure=park|garden` $\to$ `"park"`
   * `amenity=parking` $\to$ `"parking"`
   * `amenity=cinema|theatre` $\to$ `"cinema"`
   * `leisure=fitness_centre|sports_centre` $\to$ `"gym"`
   * `tourism=hotel|guest_house` $\to$ `"hotel"`
   * `amenity=school|college|university` $\to$ `"education"`
   * `amenity=police|post_office` $\to$ `"civic"`
   * `tourism=attraction|monument|viewpoint`, `natural=beach` $\to$ `"landmark"`
3. Compute `h3_res9` and `h3_res10` with `h3o::LatLng::new(lat, lon)?.to_cell(...)` and store as `i64`.
4. Bulk-insert inside one SQLite transaction using `INSERT OR REPLACE INTO osm_pois ...` (sync triggers keep `osm_pois_fts` updated; re-ingesting updated PBFs preserves `private_overlay`, `web_cache`, `geocode_cache`, `habit_trips`, and `trip_log`).

---

## 3. Automated Test Suite (`crates/location/tests/`, 69 Tests Across 11 Binaries)

Every test **MUST** pass via `cargo test` with zero external internet API keys (using mock Valhalla HTTP responses via a local test listener and `NoopTrafficProvider` / `OfflineWebEnricher` / `NoopGeocoder`):

* `src/bin/osm_ingest.rs` (3 unit tests): Tag normalization, way centroid calculation, and road ingestion helpers.
* `tests/memory_and_ports.rs` (6 tests): SQLite WAL DDL, FTS5 substring matching, H3 `u64 <-> i64` round-trip, `EventBufferSink` dedup/ring cap, `MemoryMutation` write guard, and `osm_ingest` tag normalization.
* `tests/routing_and_intent_compiler.rs` (10 tests): Precision-6 polyline codec, Private Overlay priority, write-safety guard, FTS5 place/station lookup, `search_nearby` + non-hijacking `start_guidance`, `arrive_by` departure planning via `edge_speed_history`, exclusion bbox/50-point cap enforcement, and route preference costing.
* `tests/path_robustness_suite.rs` (7 tests): Vague Indian road/chowk/area pass-throughs, `before_via`/`after_via` stop ordering, strict road-number locking, ephemeral `avoid_places`, calibrated `target_distance_km` loops, and post-route compliance verification.
* `tests/http_api_and_telemetry.rs` (5 tests): Constant-time Bearer auth (`401`), `X-Allow-Persistent-Writes` (`403`), HTTP control endpoints, and telemetry REST/WebSocket ingestion & filtering.
* `tests/radar_and_external_feeds.rs` (8 tests): Rain hazard auto-exclusion, `sample_trace.json` corridor watch single-fire & `>200 m` `"passed_poi"` withdrawal, `resolve_alert(approved)` stop splicing, Bayesian habit destination inference, `"last_parked"` + `trip_log`, and lazy web/geocoder caches.
* `tests/vrp_and_isochrone_prism.rs` (3 tests): Held-Karp partial-order VRP precedence + `before_hhmm` deadlines, and concurrent forward/reverse `/isochrone` Time-Space Prism watch intersection.
* `tests/sensors_aqi_and_geofences.rs` (6 tests): BreathBudget AQI scoring, 2-trip IMU pothole auto-tagging, GNSS+IMU dead reckoning, `regret_log` ETA calibration, fuel/EV range guard, and approval-gated `GEOFENCE_ACTION`.
* `tests/turn_by_turn_speed_guidance.rs` (4 tests): Speed/sharpness/rain braking envelope, live `AmbientContext.next_turn` stages (`slow_down` $\to$ `turn_now`) & `"passed_turn"` withdrawal, and wet-road `critical_interrupt` escalation.
* `tests/saiy_agent_link_integration.rs` (8 tests): `0750`/`0600` runtime/socket permissions, `PidLock` exclusivity, `SO_PEERCRED` UDS framing, 8-tool `AgentCard` bounds, wire version negotiation, tightening-only `CallContext` write guard, `request_id` LRU + in-flight idempotency, `SaiyEventSink` (`announce`/`ask`/`withdraw_interaction`/retry queue/expired `NAVIGATION_CUE` drop), typed-only `board.sock` hygiene, closed-loop grocery watch approval splicing, and UDS `compare_candidates` / `select_candidate` / `resolve_disambiguation` + compact output truncation.
* `tests/performance_and_plan_upgrades.rs` (9 tests): SQLite R-Tree road bbox queries, trigram FTS5 typo/substring matching & legacy DB idempotent migration/backfill, multi-candidate synthesis + `PlanCache` hit/expiry + `<1 ms` Venn/H3 `compare_candidates` + `select_candidate` (HTTP & engine), stationary vs. moving `resolve_disambiguation`, concurrent H3 Res 7 deduplicated AQI batching, windowed polyline projection on self-intersecting loops + dynamic live ETA + 2-tick `OFF_ROUTE` detection & approval rerouting, constraint-preserving stop splicing, batched 1-to-N geofence ETA evaluation, and `"food"` / `"atm"` corridor synonyms.

---

## 4. Local Smoke-Test Cookbook (`curl` + Phone Telemetry)

Once `docker compose up -d` and `cargo run --release --bin locationd` are running:

```bash
export TOKEN="CHANGE_ME_STRONG_SECRET"
export BASE="http://127.0.0.1:8765"

# 1. Health check
curl -s "$BASE/health"

# 2. Save a personal place alias & rain-flood avoid rule
curl -s -X POST "$BASE/v1/memory" \
  -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
  -d '{"op":"upsert_note","target":"Home","lat":19.1136,"lon":72.8697,"note":"My apartment"}'

curl -s -X POST "$BASE/v1/memory" \
  -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
  -d '{"op":"add_avoid_rule","target":"Andheri Subway","lat":19.1197,"lon":72.8468,"tags":["waterlogged_rain"],"note":"Floods in heavy rain"}'

# 3. Register a decoupled grocery watch
curl -s -X POST "$BASE/v1/watches" \
  -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
  -d '{"op":"set","watch_id":"watch:grocery","owner_module":"grocery","categories":["supermarket"],"max_detour_m":250}'

# 4. Feed a live GPS fix (or point your phone app to POST /v1/telemetry)
curl -s -X POST "$BASE/v1/telemetry" \
  -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
  -d '{"device_id":"phone","ts_unix_ms":1795678900000,"lat":19.0760,"lon":72.8777,"accuracy_m":8.0,"speed_mps":10.5,"heading_deg":350.0}'

# 5. Run a single-shot spatial route + errand query (returns plan_id & candidates r1..r3)
curl -s -X POST "$BASE/v1/execute" \
  -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
  -d '{"action":"route","vehicle":"two_wheeler","destination":"Home","stops":[{"category":"supermarket","order":"last"}],"max_detour_min":8}'

# 6. Compare two cached route candidates & switch to r2 without re-calling Valhalla
curl -s -X POST "$BASE/v1/plan/compare" \
  -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
  -d '{"plan_id":"<PLAN_ID>","candidate_a":"r1","candidate_b":"r2"}'

curl -s -X POST "$BASE/v1/plan/select" \
  -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
  -d '{"plan_id":"<PLAN_ID>","candidate_id":"r2","start_guidance":true}'

# 7. Inspect emitted proactive alerts & approve one
curl -s -H "Authorization: Bearer $TOKEN" "$BASE/v1/events"
```

---

## 5. Integrating With `conversation_agent`

Because `LocationEngine` is strictly isolated behind `src/ports.rs` (`execute`, `mutate_memory`, `sync_watch`, `ingest_telemetry`, `ambient_snapshot`, `resolve_alert`, and `trait EventSink`), connecting `location` to `conversation_agent` requires zero changes to core spatial code. See **`06_conversation_agent_integration.md`** for the complete bidirectional protocol (tool calls, proactive alert delivery, ambient context injection, alert withdrawal, and closed-loop resolution).