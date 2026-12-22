# agent.location

A map assistant you talk to: "take me to the airport, skip Kadru Road, pick up medicines on the
way". A **Rust** engine (`locationd`) does the routing, search, alerts and memory over
OpenStreetMap data; a **React/TypeScript** page shows the map and chat; Gemini turns plain
language into engine calls. It ships as one Docker container.

| Tab | What it shows |
| --- | --- |
| Map & Agent | The live map and chat |
| Architecture | How it works, in pictures |
| Memory | Saved avoids, shop watches and arrival reminders |
| Protocols | Live messages between the assistant and the engine |
| Prompts | Example requests you can run |

Code: the engine is in `crates/location/src/`, the web page in `ui/`.

## Quick Start

```bash
# Build & test the Rust spatial engine
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --bin locationd

# Run the backend (serves /api/*; reads GEMINI_API_KEY from .env)
cargo run --bin locationd

# Frontend dev server on port 5173, proxying /api to locationd
npm install
npm run dev
```

## Docker

```bash
# Local: keeps the OSM extract in MAP_DIR and downloads it only once
MAP_DIR=/path/to/maps scripts/docker-build.sh
docker run --rm -p 8765:8765 -e PORT=8765 --env-file .env locationd
```

On Render, deploy the `Dockerfile` as is: the build downloads the extract (Jharkhand by default,
override with the `OSM_PBF_URL` build arg) and bakes roads and places into the image.
Set `LOCATION_BEARER_TOKEN` (`openssl rand -hex 32`): the server will not start on a public
interface without it, and the web page asks for it once.

Asking the agent to explore another city ("explore Manhattan") moves the pin there and downloads
about 16 km square of roads from the public Overpass servers in the background. That takes
minutes, some squares can fail (ask again to fetch them), and on a temporary disk it repeats
after a restart.

---

## Path & Routing Robustness Test Prompt Suite

Default evaluation anchor (Ranchi):
- **Pin / Origin:** Near Pundag Road / Argora `(23.3463, 85.2841)`
- **Primary Destination:** Birsa Munda Airport, Ranchi

### Baseline Regression Prompts (Currently Working)

- [x] **Exact Named Road Pass-Through (`via_roads`)**
  - `"I need to go to Birsa Munda airport via Ashok Nagar, Road Number 1."`
  - **Expected:** Continuous 1-leg route physically traversing `ashok nagar road no. 1` (not Kadru Road, not Road No. 2), with `selected_stops: []` and no dwell stop.
- [x] **Multi-Stop Corridor Errands**
  - `"Take me to Birsa Munda Airport, I need to pick up flowers and medicines on the way."`
  - **Expected:** Finds local flower shop + pharmacy along the corridor within detour budget without false `0 km` low-fuel warnings.

---

### Copy-Paste Workbench Stress-Test Prompts (Ranchi · `23.3463, 85.2841`)

Drop the pin near **Pundag Road / Argora (`23.3463, 85.2841`)** and paste any of these straight into the workbench (or launch them one-click from the **Prompts** tab) to stress-test multiple upgrade layers at once:

1. **Chained Roads + Abbreviation + Strict Road Number + Ephemeral Avoid**
   > `"Take me to Birsa Munda Airport via Argora Chwk -> Ashok Ngr Rd 1, just don't take Kadru Road today."`
   - **Tests together:** Chain splitting (`->`), Indian abbreviations (`Chwk`, `Ngr`, `Rd 1`), strict road-number lock (won't substitute Road No. 2), continuous `through` waypoints, and one-shot `avoid_places` without writing to personal memory.

2. **Relative Stop Ordering (`before_via` + `after_via`) + Exact Road Pass-Through**
   > `"I'm heading to Birsa Munda Airport via Ashok Nagar Road Number 1. Stop at a pharmacy before Argora Chowk, and grab flowers after Ashok Nagar — I have 30 minutes extra."`
   - **Tests together:** Joint partial-order VRP (`prereq_masks`) across mixed stops and `via_roads`, prefix/suffix corridor search, generous `max_detour_min`, numbered map stop markers, and live drive-simulation stop approach/arrival alerts.

3. **Landmark-Anchored Unnamed Road + Area Pass-Through + No Flyovers**
   > `"Go to Ranchi Railway Station using the road right beside Ashok Nagar Park, cut through the Doranda side, and skip any flyovers."`
   - **Tests together:** Landmark-anchored road resolution (`beside Ashok Nagar Park` → adjacent road in `osm_roads`), `via_areas` (`Doranda`) with wide arterial pass-through, and `route_prefs: ["no_flyovers"]`.

4. **Long Highway / Ring Road + Comfort & Safety Preferences**
   > `"Take me to Birsa Munda Airport via Ranchi Ring Road — stick to wide main roads with the fewest turns, no narrow lanes."`
   - **Tests together:** Multi-segment corridor-closest Ring Road selection (`osm_roads`), `route_prefs: ["main_roads", "fewer_turns"]`, and fewest-maneuver alternate selection.

5. **Night Safety + Multi-Place Ephemeral Avoidance + Nearby Stop Anchor**
   > `"I'm riding a two-wheeler at night to Ranchi Railway Station — avoid Main Road and Kantatoli Chowk, stick to well-lit main roads, and stop at an ATM near Hinoo."`
   - **Tests together:** Multi-entry ephemeral `avoid_places` (road polygon + chowk exclusion), `route_prefs: ["lit_only", "main_roads"]`, and `stops[].near` anchor biasing.

6. **Target-Distance Round-Trip Loop + Highway Avoidance**
   > `"Plan a 5 km morning run loop starting and ending right here, avoiding main highways."`
   - **Tests together:** Round-trip sentinel detection, calibrated loop generation with radius retry, `vehicle: "run"`, and `route_prefs: ["avoid_highways"]`.

7. **Round-Trip Errand Run + Multi-Stop VRP + Persistent vs Ephemeral Memory Boundary**
   > `"Take me to pick up flowers and medicines and come back here, and avoid Kadru Road for this trip only."`
   - **Tests together:** Round-trip return to origin with multi-stop VRP + verifying **Memory & Watches** stays clean (no permanent avoid rule saved because you didn't say `"always avoid"`).

---

### Vague Human Path Queries — Robustness Evaluation Matrix

These 9 categories represent natural, underspecified, or complex human path requests designed to stress-test the spatial engine.

#### 1. Ad-Hoc Road / Flyover / Area Avoidance (`avoid_places`)
- [x] `"Take me to Birsa Munda airport, just don't take Kadru Road."`
- [x] `"Go to the airport without going through Main Road or Kanta Toli."`
- [x] `"Avoid the flyover on the way to the station."`
- **Expected:** One-shot route exclusion for the current trip without mutating permanent memory; route polyline and maneuvers must stay off the avoided road/area (or explicitly report if no bypass exists).

#### 2. Neighborhood / Area Pass-Throughs (Not a Single Street)
- [x] `"Go to the airport from the Doranda side."`
- [x] `"Take me to Ranchi Railway Station cutting through Hinoo."`
- [x] `"Head to the airport via the Harmu area."`
- **Expected:** Passes naturally through the requested neighborhood along sensible arterial roads rather than failing to find a highway name or diving into a dead-end lane to touch a suburb centroid pin.

#### 3. Junction / Chowk / Roundabout Pass-Throughs
- [x] `"Take me to Birsa Munda airport via Argora Chowk."`
- [x] `"Go to the station passing through Sujata Chowk and Overbridge."`
- **Expected:** Routes cleanly through the named chowk/intersection as a single continuous `through` shaping point without splitting legs or mis-snapping onto a side street.

#### 4. Long Highways & Ring Roads (Corridor-Closest Segment Selection)
- [x] `"Take the Ring Road to the airport even if it's a bit longer."`
- [x] `"Go towards Namkum via NH-33."`
- **Expected:** Selects the segment(s) of the long road/ring road that best align with `origin -> destination`, instead of snapping to an arbitrary far-away segment returned first by geocoding.

#### 5. Landmark-Anchored Unnamed Roads (Relative Spatial Prepositions)
- [x] `"Go to the airport using the road right beside Ashok Nagar Park."`
- [x] `"Take the back road behind HDFC Bank Ashok Nagar to reach the airport."`
- [x] `"Go past Ranchi Lake on the way to Kanke."`
- **Expected:** Resolves the anchor landmark first, then identifies the adjacent/parallel road segment (or soft pass-through radius past the landmark) without treating the landmark as a dwell stop.

#### 6. Road-Class, Comfort & Safety Preferences (`route_prefs`)
- [x] `"Take me to the airport, stick to wide main roads — no narrow galis or shortcuts."`
- [x] `"Give me the simplest route to the airport with the fewest turns."`
- [x] `"I'm riding a two-wheeler at night, take well-lit main roads to the station."`
- [x] `"No tolls and no unpaved roads on the way to Patratu Valley."`
- **Expected:** Translates human comfort/safety language into router costing penalties (`use_living_streets`, `alley_factor`, `maneuver_penalty`, `use_tolls`, `use_lit`, `exclude_unpaved`) and alternate scoring.

#### 7. Relative Ordering Between Stops and Paths
- [x] `"Pick up flowers before Ashok Nagar, then go via Ashok Nagar Road Number 1, and grab medicines after that on the way to the airport."`
- [x] `"Go through Argora Chowk first, then stop at an ATM before reaching Hinoo."`
- **Expected:** Enforces strict partial order across mixed `stops` and `via_roads` (searching prefix/suffix corridor segments for `before_via` / `after_via` stops) instead of sorting everything by straight-line distance from origin.

#### 8. Colloquial Spelling, Abbreviations & Multi-Road Chains
- [x] `"Airport via Ashok Ngr Rd 1 and Hinoo Chowk."`
- [x] `"Go via Argora Chwk -> Ashok Nagar Rd no 1 -> Hinoo."`
- [x] `"Take me via Kadruu Rd to the station."` *(fuzzy typo matching works offline against local `osm_roads`)*
- **Expected:** Expands common Indian road abbreviations (`Ngr`, `Rd`, `Chwk`, `No`), tolerates minor typos on non-numeric tokens, splits chained paths in order, and still strictly enforces road numbers (`Road 1` never becomes `Road 2`).

#### 9. Round-Trips, Target-Distance Loops & Conditional Fallback Routes
- [x] `"Plan a 5 km morning run loop from here avoiding main highways."`
- [x] `"Take me to pick up flowers and medicines and come back home."`
- [ ] `"Take Main Road to the airport unless there's heavy traffic, otherwise go via Harmu."` *(live traffic closures auto-exclude when a Tier-1 feed is active; declarative multi-branch `if/else` routing stays in the caller/conversation agent rather than adding an LLM wrapper to `locationd`)*
- **Expected:** Supports returning to origin, generating approximate target-distance/time loops, and evaluating conditional live-traffic/weather fallback branches with transparent explanation of why a route was chosen.
