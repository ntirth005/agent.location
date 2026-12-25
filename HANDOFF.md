# Handoff: agent.location (as of 2026-12-23)

Goal: 100% Rust backend (`locationd`) plus the TypeScript/React UI in `ui/`, deployed as **one
Docker container on Render** (`$PORT`). No TS fallback anywhere. The `rust-only-backend` and
`per-user-sessions` work is merged into `main`, which is live.

## Done

- Node backend and the extra Dockerfiles/nginx files deleted.
- Jharkhand OSM extract baked into the image (unnamed drivable roads included); database seeded on
  first boot. `road_hydration = "off"`. Default pin: Argora, Ranchi.
- Access token required on `/api/*` and `/v1/*`; refuses to start on a public address with an empty
  or placeholder token; chat limited to 20/min. UI asks for the token once.
- "Explore <city>" chat tool: moves the pin and downloads ~16 km square of roads from Overpass in
  the background.
- Refused roads: the whole road is excluded by OSM way id (crossing it is still allowed), including
  on reroute. "Main Road" is aliased to Mahatma Gandhi Road in Ranchi
  (`executor/road_match.rs`).
- Unknown/misspelled names no longer resolve to unrelated places; road destinations pick the
  nearest match.
- "Always avoid <road>" by name; watches no longer need an id.
- Per-user sessions (`workbench/session.rs`): each browser sends `X-Session-Id` and gets its own
  engine, pin, route, alerts and chat history. At most 20, dropped after 6 idle hours, in memory
  only (a restart returns everyone to the default pin). Requests without the header, `/v1/*` and
  the local socket share a default session. Saved places, avoids, watches, geofences and trip
  history are shared on purpose.
- A requested stop order is kept, and the reply names a quicker order when it saves 2+ minutes. If
  the user accepts, the model sends `accept_offer=true` and the server reruns the offered request.
- Only `action="route"` results replace the route on the map; searches and ETA checks do not.
- The backend has no assistant name: `[agent_link]`, `LOCATION_AGENT_LINK_ENABLED`, and
  `LOCATION_RUNTIME_DIR` (else `$XDG_RUNTIME_DIR/agent.location`, else `/tmp/agent.location-<uid>`).
- Refused roads are remembered per session in Rust (`workbench/refused.rs`); `allow_places` or
  Reset lifts them. Reset also ends guidance.

- The agent can look before it acts: `lookup` (find, near, conditions; also on the local socket),
  `preview=true` on `execute` (map, guidance and refusals untouched), `compare_candidates`,
  `select_candidate` and `resolve_alert`. A chat turn has up to 8 tool rounds; no new round starts
  after 30 s, and the last call has tools off so it always answers.
- The agent chooses how far to look for stops (`max_detour_min`). If it does not, the engine uses 10
  min, or 45 on a trip that ends where it starts.
- Each chat turn tells the agent how busy the server is and how much memory and storage is free
  (`workbench/server.rs`), so it can do less work when needed. With under 200 MB of storage the
  engine itself refuses another city's map.
- Trips with stops, via roads or refusals also get up to 3 routes (up to 60 km, embedded router).
- Moving the pin reruns the current route unless it had an explicit origin; on failure the old
  route stays and `routeNote` says why.
- Weather and air come from Open-Meteo (no key; free for non-commercial use only). Traffic is
  TomTom, needs `TRAFFIC_API_KEY`, and is off until switched on per session: the cone button on the
  map or the agent's `location_live_traffic` tool. Switching on reworks the route on the map around
  closures and standstills; it does not change the travel time. Reset switches it off. `/v1/*` has no
  switch, so it runs without traffic. Warnings: heavy rain, rain soon, bad air for open
  vehicles; each once per trip.
- Places away from the baked map: moving the pin (or the first search there) downloads all named
  places within ~3 km (`workbench/places.rs`; Overpass, else the OpenStreetMap API), then the roads
  of a ~16 km square. Nominatim refuses Render's address, so names go to Photon when it does not
  answer; no answer is no longer remembered as "not found".
- Search box on the map (`ui/components/PlaceSearch.tsx`, `GET /api/places/search?q=`): a city,
  shop or `lat,lon` anywhere; picking a result moves the pin.
- An exact name comes first and is shown even when closed ("closed now"). All times
  (arrival, departure, opening hours, habits) use the clock at the place (`clock.rs`), never the
  server's: India is built in, elsewhere the weather service gives the exact offset, and until it
  answers the longitude does (give or take an hour).
- Search box order: a city or town that the name server puts first stays first, even under a longer
  official name ("Greater London"); then exact names (`is_city_for` in `workbench/places.rs`).
- An incomplete map is tried again by itself after 1.5, 5 and 15 minutes (`AUTO_RETRY` in
  `workbench/explore.rs`) until it is complete or the pin moves; the status mark says when.
- Testing: the public name servers refuse an address that asks too fast (36 cities on two servers at
  once was too much, 2026-12-26). Space searches out by several seconds.
- Memory: map answers go through `osm_json.rs`, one element at a time and at most two answers in
  memory across all visitors. Never read them with `.json::<Value>()`: central New York took
  643 MB that way and Render (512 MB) killed the server; now 184 MB.
- Map status on the page (`ui/components/MapStatus.tsx`, `mapDownload` in `/api/state`,
  `workbench/explore.rs`): "Map ready" only when all places and roads around the pin are stored,
  else progress, or what is missing with a Retry button (`POST /api/map/retry`). The map shows all
  stored places in view (`GET /api/map/places`, up to 500) and outlines the downloaded square.
- Place import keeps useful unnamed places ("Unnamed fuel station") and all named shops.

- The page and the server can live apart: build the page with `VITE_BACKEND_URL=<server>` and set
  `LOCATION_ALLOWED_ORIGINS=<page address>` on the server. Unset, everything is one address.

- Road graphs are cached per database (`router.rs` `GraphCache`), shared by sessions and dropped when
  roads change; avoided roads are a per-request overlay on the shared graph.
- `LOCATION_PUBLIC_WEB=true` (the image default, also in `render.yaml`) opens `/api/*` without the token; `/v1/*` keeps
  it. Visitors without the token get 10 chat messages a day per address (`LOCATION_CLIENT_IP_HEADER`)
  and 200 together (`workbench/auth.rs`); counts are in memory and the
  chat box shows them ("7/10 AI left", from the `x-chat-left` header). The token lifts the limit.
- The chat agent answers only map and trip questions (a rule in the system prompt, `gemini.rs`);
  messages are limited to 1500 characters.
- Live at https://agent-location.onrender.com, deployed from `main`. Work directly on `main`.
- Feedback form: `ui/components/FeedbackButton.tsx` (header) emails entries through Web3Forms. Hidden
  when `VITE_WEB3FORMS_KEY` is empty; the Dockerfile sets it (a public key).
- Target host: Render Free (`render.yaml`; 0.1 CPU, 512 MB, no disk, sleeps after 15 min, so saved
  data is lost). At that size: airport 0.6-1.6 s, Jamshedpur 4.5-7.4 s, repeat trip with stops
  ~5 s, first one with new names ~35 s. Route budget is 25 s for this reason.
- The image is distroless (no shell; `docker exec ... sh` fails). Health check:
  `locationd --healthcheck`.

## Verified in the Docker image (no Gemini, via `/api/tool`)

93 Rust tests pass. 20 sessions used 133 MB; two long routes afterwards left it at 350 MB. Airport 8.2 km; Jamshedpur 134 km; refused roads 0 m; via, stops, loop,
no-flyovers, saved avoid rule, off-route and reroute work.
Real Gemini chat worked earlier for the airport and Manhattan; it has **not** been re-run since the
refused-road fixes. The browser token prompt has never been tried in a real browser.

## Known limits

- Response times in Docker (no Gemini): city route ~0.1 s; several others ~1.1 s; the first nearby
  or stop search takes 2.5-5 s on public OpenStreetMap lookups (repeats are reused for 1 h).
- Dhanbad and Tatanagar Junction return "no drivable path" (Jamshedpur city works, 135 km).
- An existing `/data` database keeps its old place data; new place data only comes with a fresh one.
- The agent has not been tested with real Gemini since the topic rule and the traffic switch.
- The first request with new names can take ~20 s (public server, one request per second); repeats
  within 10 min take under 1 s.
- "Kantatoli Chowk" is not in the map data (user is told). "Kanta Toli" matches a health centre
  there, so only a small box around it is avoided.
- In the biggest city centres the first search can wait up to 20 s for the places to download.
- City download is slow and flaky (public Overpass 502s; >10 min seen) and is lost on restart.
- Memory: two long routes at once used ~190 MB with the shared graph (was ~420 MB).
- Router loads at most 20,000 roads per request.
- A saved "always avoid" road is listed in replies as "(one-trip avoid)".
- A reroute reply has an empty `hazards_avoided`, though the exclusions are applied.
- On Render without a persistent disk at `/data`, saved data is lost on redeploy.
- `config.backend.toml` is unused.

Memory, Protocols and Prompts tabs share `ui/components/page.tsx` with a look matching
Architecture; checked in Chromium at 1440 px and 390 px, light and dark (Protocols).

## Next (proposed, not yet approved)

1. ~~Per-user sessions~~ (done).
2. ~~Longer agent loop, compare/select, inspection tools~~ (done). `resolve_disambiguation` is not
   exposed to Gemini yet.
3. ~~Live weather, air quality, rain and air warnings~~ (done).
4. Structured "not found" / "can't avoid" results the agent can act on.
5. Proactive: start a chat message by itself on alerts, suggest permanent avoids after repeated
   refusals, departure reminders, remember parking.

## How to run

```bash
# Rust builds go to the Windows drive via .cargo/config.toml (gitignored)
cargo test

MAP_DIR=/media/ntirth005/Windows1/Users/ntirt/agent-location-build/maps scripts/docker-build.sh
docker run --rm -m 512m -p 8765:8765 -e PORT=8765 --env-file .env locationd
```

- `.env` (gitignored) holds `GEMINI_API_KEY` and `LOCATION_BEARER_TOKEN`. Never print them.
- On Render: New → Blueprint, pick the repo (`render.yaml`), enter both secrets.
- Feature testing: run with `-e GEMINI_API_KEY=` so Gemini cannot be called; the user asked for
  this.
- Backup of uncommitted edits in the deleted `server.ts`/`uds_host.ts`:
  `/media/ntirth005/Windows1/Users/ntirt/agent-location-build/deleted-node-backend.patch`

## Live test results (2026-12-26, version 4fc9fc6)

One city at a time on the Render site, without Gemini.

- Search box: 27 of 27 cities correct. Shops by exact name: 36 of 36 (four in each city below).
- **Open problem: no roads, so no routes**, in Paris, Tokyo, London, Dubai, Singapore, Sydney,
  Nairobi, São Paulo and Berlin (0 road areas downloaded in each). All nine ended "partly
  downloaded", with places from the area nearest the pin only. The first automatic retry brought
  no roads; the 5 and 15 minute ones were not waited for.
- The cause is not confirmed. The main map servers may refuse Render, perhaps partly because of
  that day's heavy testing. The backup rejects very dense blocks (seen for central New York), but
  that hardly explains all nine. Start with Render's logs: `Overpass road query failed` and
  `map tile download failed`.
- Routes did work live in Jabalpur and New York earlier that night, and in Lucknow, whose map later
  became complete ("Map ready": 700 places, 9 of 9 road areas).
- Memory: no restart during the test, with about 38,000 places stored.
