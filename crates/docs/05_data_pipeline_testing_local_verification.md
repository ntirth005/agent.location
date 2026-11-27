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

## 3. Automated Test Suite (`tests/spatial_pipeline.rs`)

Every test **MUST** pass via `cargo test` with zero external internet API keys (using mock Valhalla HTTP responses via a local test listener and `NoopTrafficProvider` / `OfflineWebEnricher` / `NoopGeocoder`):

* `test_valhalla_polyline_precision6`: Confirms decoding a Valhalla precision-6 shape matches expected lat/lon within $10^{-5}$ degrees.
* `test_private_overlay_priority`: Confirms a saved `"Home"` alias and `"My Mechanic"` note override public OSM POIs in `LocationEngine::execute`.
* `test_write_safety_guard`: Confirms `mutate_memory(..., allow_persistent_writes = false)` returns `EngineError::Refused` and leaves SQLite untouched.
* `test_fts5_place_and_station_lookup`: Confirms substring/multi-token queries like `"Terminal 2"` and `"Andheri Station"` resolve cleanly via `osm_pois_fts`.
* `test_search_nearby_and_no_guidance_hijack`: Confirms `search_nearby` returns nearest open POIs ranked by travel time and `eta` / `start_guidance: false` never overwrites an active guided route.
* `test_arrive_by_departure_planning`: Seeds `edge_speed_history` congestion for a weekday time slot and confirms `arrive_by` returns an adjusted `recommended_depart_local`.
* `test_rain_hazard_auto_exclusion`: Simulates rain $\ge 10\text{ mm/hr}$ and asserts `waterlogged_rain` coordinates are injected into Valhalla's `exclude_locations`.
* `test_corridor_watch_single_fire_and_withdraw`: Replays 10 synthetic GPS ticks (`tests/fixtures/sample_trace.json`) approaching and passing a watched supermarket; asserts `CORRIDOR_MATCH` fires **exactly once** (UUIDv5) and triggers `sink.withdraw_alert(..., "passed_poi")` once $> 200\text{ m}$ past.
* `test_resolve_approved_splices_stop`: Calls `resolve_alert(approved)` on a pending `CORRIDOR_MATCH` and verifies the active guided route updates with the new waypoint.
* `test_habit_destination_inference`: Seeds 3 past trips in `habit_trips` (including a competing commute branch), replays 5 live GPS ticks along the prefix, and verifies free-roam locks `inferred_destination` at confidence $\ge 0.75$.
* `test_auto_last_parked_and_trip_log`: Confirms transitioning `MOVING -> STATIONARY` on `two_wheeler` pins `"last_parked"` in `private_overlay` and records a retrievable `trip_log` entry via `action: "trip_history"`.
* `test_vrp_precedence_and_deadline` *(Phase 2)*: Verifies `"last"` stop ordering and `before_hhmm` deadline feasibility checks.
* `test_pothole_two_trip_threshold` *(Phase 2)*: Verifies a single IMU Z-spike does not write to `private_overlay`, while a second spike on the same H3 Res 10 cell on a separate trip auto-inserts `rough_surface`.
* `test_braking_envelope_scales_with_speed_turn_sharpness_and_rain` (`tests/turn_by_turn_speed_guidance.rs`): Verifies speed-scaled braking distance, tighter target speeds for sharp vs. slight turns, and longer wet-road lead margins under `rain_hazard_active`.
* `test_speed_adaptive_left_turn_slow_down_turn_now_and_passed_withdrawal` (`tests/turn_by_turn_speed_guidance.rs`): Replays a live GPS trace approaching a left turn at 54 km/h, asserting `AmbientContext.next_turn`, deterministic `NAVIGATION_CUE` stages (`slow_down` $\to$ `turn_now`), and automatic `"passed_turn"` withdrawal once past the junction.
* `test_wet_road_rain_prompts_earlier_deceleration_and_escalates_critical_when_too_fast` (`tests/turn_by_turn_speed_guidance.rs`): Confirms wet-road mode triggers earlier deceleration advisories and escalates `NAVIGATION_CUE` urgency to `critical_interrupt` when approaching a sharp turn too fast.
* `tests/saiy_agent_link_integration.rs` (7 tests): Verifies `0750`/`0600` runtime/socket permissions, `PidLock` exclusivity, `SO_PEERCRED` UDS framing, `AgentCard` bounds, wire version negotiation, tightening-only `CallContext` memory write guard, `request_id` LRU + in-flight idempotency, `SaiyEventSink` (`announce`/`ask`/`withdraw_interaction`/retry queue/expired `NAVIGATION_CUE` drop), typed-only `board.sock` hygiene, and closed-loop grocery watch approval splicing over `location.sock` ↔ `agent.sock` + `board.sock`.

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

# 5. Run a single-shot spatial route + errand query
curl -s -X POST "$BASE/v1/execute" \
  -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
  -d '{"action":"route","vehicle":"two_wheeler","destination":"Home","stops":[{"category":"supermarket","order":"last"}],"max_detour_min":8}'

# 6. Inspect emitted proactive alerts & approve one
curl -s -H "Authorization: Bearer $TOKEN" "$BASE/v1/events"
```

---

## 5. Integrating With `conversation_agent`

Because `LocationEngine` is strictly isolated behind `src/ports.rs` (`execute`, `mutate_memory`, `sync_watch`, `ingest_telemetry`, `ambient_snapshot`, `resolve_alert`, and `trait EventSink`), connecting `location` to `conversation_agent` requires zero changes to core spatial code. See **`06_conversation_agent_integration.md`** for the complete bidirectional protocol (tool calls, proactive alert delivery, ambient context injection, alert withdrawal, and closed-loop resolution).