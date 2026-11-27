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
1. Stream `Element::Node` and `Element::DenseNode` via `osmpbf 0.3` (optional second pass for building/way centroids of major supermarkets and hospitals).
2. Filter to named elements matching normalized categories:
   * `shop=supermarket|convenience|grocery` $\to$ `"supermarket"`
   * `shop=bakery` $\to$ `"bakery"`
   * `amenity=pharmacy` $\to$ `"pharmacy"`
   * `amenity=fuel` $\to$ `"fuel"`
   * `amenity=charging_station` $\to$ `"ev_charge"`
   * `shop=car_repair|motorcycle_repair` $\to$ `"mechanic"`
   * `amenity=hospital|clinic` $\to$ `"hospital"`
   * `amenity=cafe|restaurant` $\to$ `"food"`
   * `amenity=atm|bank` $\to$ `"atm"`
   * `shop=hardware` $\to$ `"hardware"`
3. Compute `h3_res9` and `h3_res10` with `h3o::LatLng::new(lat, lon)?.to_cell(...)` and store as `i64`.
4. Bulk-insert inside one SQLite transaction using `INSERT OR REPLACE INTO osm_pois ...` so re-ingesting updated PBFs preserves `private_overlay`, `web_cache`, and `habit_trips`.

---

## 3. Automated Test Suite (`tests/spatial_pipeline.rs`)

Every test **MUST** pass via `cargo test` with zero external internet API keys (using mock Valhalla HTTP responses via a local test listener and `NoopTrafficProvider` / `OfflineWebEnricher`):

* `test_valhalla_polyline_precision6`: Confirms decoding a Valhalla precision-6 shape matches expected lat/lon within $10^{-5}$ degrees.
* `test_private_overlay_priority`: Confirms a saved `"Home"` alias and `"My Mechanic"` note override public OSM POIs in `LocationEngine::execute`.
* `test_write_safety_guard`: Confirms `mutate_memory(..., allow_persistent_writes = false)` returns `EngineError::Refused` and leaves SQLite untouched.
* `test_rain_hazard_auto_exclusion`: Simulates rain $\ge 10\text{ mm/hr}$ and asserts `waterlogged_rain` coordinates are injected into Valhalla's `exclude_locations`.
* `test_corridor_watch_single_fire_and_withdraw`: Replays 10 synthetic GPS ticks (`tests/fixtures/sample_trace.json`) approaching and passing a watched supermarket; asserts `CORRIDOR_MATCH` fires **exactly once** (UUIDv5) and triggers `sink.withdraw_alert(..., "passed_poi")` once $> 200\text{ m}$ past.
* `test_resolve_approved_splices_stop`: Calls `resolve_alert(approved)` on a pending `CORRIDOR_MATCH` and verifies the active guided route updates with the new waypoint.
* `test_habit_destination_inference`: Seeds 3 past trips in `habit_trips`, replays 5 live GPS ticks along the prefix, and verifies free-roam locks `inferred_destination` at confidence $\ge 0.75$.
* `test_vrp_precedence_and_deadline` *(Phase 2)*: Verifies `"last"` stop ordering and `before_hhmm` deadline feasibility checks.
* `test_pothole_two_trip_threshold` *(Phase 2)*: Verifies a single IMU Z-spike does not write to `private_overlay`, while a second spike on the same H3 Res 10 cell on a separate trip auto-inserts `rough_surface`.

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

## 5. Future Integration Note (Deferred Until Standalone Is Proven)

Because `LocationEngine` is strictly isolated behind `src/ports.rs` (`execute`, `mutate_memory`, `sync_watch`, `ingest_telemetry`, `resolve_alert`, and `trait EventSink`), plugging this crate into any external agent host later only requires adding **one thin adapter file** at the edge—with zero rewrites to routing, H3 corridors, SQLite memory, or radar logic.