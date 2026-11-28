# Saiy Spatial Engine (`locationd`) & 2D Spatial Workbench

Standalone TypeScript + React 2D spatial workbench wrapping the compiled Rust spatial engine `locationd` (`/crates/location/`) over Saiy's real Unix domain socket protocols (`location.sock`, `agent.sock`, `board.sock`).

## Quick Start

```bash
# Build & test the Rust spatial engine
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --bin locationd

# Run the 2D workbench (Express + Vite on port 3000)
npm install
npm run dev
```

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
