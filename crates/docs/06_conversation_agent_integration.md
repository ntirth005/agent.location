# 06 — `location` ↔ Saiy `conversation_agent` Integration Contract (Stage 6)

> **STATUS: APPROVED STAGE 6 SPECIFICATION — READY FOR IMPLEMENTATION**
> **Goal:** Integrate the deterministic pure-Rust `location` spatial engine (`locationd`) into the Saiy host (`AgentDaemon` + `board`) using **Saiy's existing `agent_link` and `board.sock` Unix-domain-socket protocols**—with **zero gRPC**, **zero HTTP webhooks**, and **zero LLM wrapper daemons** around `locationd`.
>
> **RFC 2119 Discipline:** The keywords **MUST**, **MUST NOT**, **REQUIRED**, **SHOULD**, and **MAY** in this document are binding constraints. Any implementer (human or AI) **MUST** satisfy Section 1 and pass Section 7 before declaring Stage 6 complete.

---

## 1. Strict Anti-Deviation Contract (DO NOT VIOLATE)

1. **Deterministic Pure-Rust Core Lock (Zero LLMs in `locationd`):**
   * `LocationEngine` (`src/executor/`, `src/radar.rs`, `src/navigation.rs`, `src/geofence.rs`, `src/memory/`, `src/valhalla.rs`, `src/vrp.rs`, `src/feeds/`) **MUST** remain 100% deterministic Rust.
   * You **MUST NOT** embed LLM clients, prompt templates, or model calls inside `locationd`.
2. **No `evaluator`-Style LLM Wrapper Daemon Lock:**
   * You **MUST NOT** build a separate Python or Rust LLM wrapper daemon around `locationd` (unlike Saiy's `EvaluatorService` wrapping `crates/scheduler`).
   * **Why:**
     * `crates/scheduler` is a blind cron/timer ticker with no user-facing NLU and no cross-system context, whereas `locationd` already receives structured `SpatialIntent` tool arguments directly from `conversation_agent`'s LLM (`location_execute`).
     * `AgentDaemon`'s `Announcer` already uses an LLM to reword outbound notices and gate delivery (`now | later | quiet`) via `PresenceTracker`.
     * Real-time `NAVIGATION_CUE` (braking/turns) and `HAZARD_ALERT` (closures/floods) events are safety/time-critical and **MUST NOT** suffer multi-second extra LLM round-trips.
   * **Cross-Domain Schedule Intelligence:** If schedule/calendar awareness needs live ETA or rain flags (e.g., *"Leave 20 minutes early for your 3 PM meeting"*), Saiy's existing `EvaluatorService` (`FactsBuilder`) **MAY** query `location_snapshot` / `location_execute` (`action: "eta"`) or read `board.sock`—never wrap `locationd` itself in an LLM daemon.
3. **No gRPC Lock:**
   * You **MUST NOT** use gRPC, `.proto` schemas, `tonic`, or `prost` for `location` ↔ `conversation_agent` integration. Saiy retired gRPC for agent-to-conversation communication (`plan_grpc.sock` and `proto/planner_service.proto` were removed in Agent Link L3; only Python `MemoryService` retains gRPC).
4. **No HTTP/Webhook for Agent Bridge Lock:**
   * You **MUST NOT** wire `AgentDaemon` to `locationd` over HTTP (`/v1/execute`, webhook POST) in production Saiy integration.
   * Keep `src/http_api.rs` and `src/telemetry.rs` intact for standalone local harness testing and mobile GPS/IMU intake (`POST /v1/telemetry`, `GET /v1/telemetry/ws`), while **all** `conversation_agent` communication uses Saiy's newline-JSON UDS protocols (`location.sock` ↔ `agent.sock` + `board.sock`).
5. **Hexagonal Boundary Lock:**
   * `LocationEngine` **MUST NOT** import or depend on `agent_link`, `board.sock`, or UDS framing types.
   * Implement Stage 6 exclusively in swappable edge modules:
     * An `agent_link` UDS adapter module (`src/agent_link.rs`) wrapping `Arc<LocationEngine<S>>`,
     * A `AgentEventSink` implementing `location::ports::EventSink` (composed inside `CompositeSink`), and
     * A thin `board.sock` client pushing typed ambient state keys.
6. **Conversation Authority & Untrusted-Text Lock:**
   * `locationd` **MUST NOT** render UI/phone cards, speak directly to TTS, mint approval tokens, or trust unverified context claims. `AgentDaemon` owns all cards, user presence/away policy, `outbox.db`, and token minting.

---

## 2. Communication Topology (`agent_link` + `board.sock`)

`locationd` participates as a first-class Saiy system agent alongside `planner` (`plan.sock`) and `evaluator` (`eval.sock`):

```text
                    ┌──────────────────────────────────────────────────┐
                    │       conversation_agent (Saiy AgentDaemon)      │
                    │  • $RUNTIME_DIR/agent.sock (newline-JSON + UID)  │
                    │  • AgentLinkRegistry & ToolRegistry (allowlist)  │
                    │  • InteractionBroker -> outbox.db -> Announcer   │
                    │  • AgentCalls (hidden offered=false tools)       │
                    └───────┬──────────────────────────▲───────────────┘
                            │                          │
      1. Synchronous UDS    │                          │ 2. Asynchronous UDS
         Calls (Inbound)    │                          │    Interactions (Outbound)
         -> location.sock   │                          │    -> agent.sock
    • agent.describe        │                          │ • agent_offer
    • agent.call            │                          │ • announce (kind: notice)
      (execute, memory,     │                          │ • ask (question / approval)
       watch, snapshot,     │                          │ • withdraw_interaction
       resolve_alert,       │                          │
       compare_candidates,  │                          │
       select_candidate,    │                          │
       resolve_disambiguation)                         │
                            ▼                          │
                    ┌──────────────────────────────────┴───────┐
                    │         locationd (Rust Daemon)          │
                    │  • $RUNTIME_DIR/location.sock (0600)     │
                    │  • Arc<LocationEngine<CompositeSink>>    │
                    │  • HTTP/WS Telemetry (:8765) for phone   │
                    └──────────────────┬───────────────────────┘
                                       │
                                       │ 3. Silent Typed Telemetry (Outbound)
                                       │    board.set_many -> $RUNTIME_DIR/board.sock
                                       ▼
                    ┌──────────────────────────────────────────┐
                    │          Saiy Blackboard (board)         │
                    │  • [namespaces.location] typed keys only │
                    │  • NO free strings; TTL auto-expires     │
                    └──────────────────────────────────────────┘
```

### Transport, Runtime Directory & Socket Security Rules
1. **Runtime Directory:** Resolve `$LOCATION_RUNTIME_DIR`, else `$XDG_RUNTIME_DIR/agent.location`, else `/tmp/agent.location-<uid>` (directory mode `0750`). When integrating, set `LOCATION_RUNTIME_DIR` to the host's runtime directory so both sides share it.
2. **PID Lock & Socket Ownership:**
   * Acquire exclusive PID lock at `$RUNTIME_DIR/location.pid` before binding `$RUNTIME_DIR/location.sock` (mode `0600`).
   * Remove stale `location.sock` only after confirming no live process holds `location.pid`.
3. **Peer Authentication (`SO_PEERCRED`):**
   * On every accepted stream on `location.sock` and every outgoing connection to `agent.sock` / `board.sock`, verify kernel peer credentials (`SO_PEERCRED`): **`peer_uid == getuid()`**. Drop/refuse mismatches immediately.
4. **Line Framing & Limits (Matching `src/shared/agent_link/`):**
   * Protocol: **one UTF-8 JSON object per `\n`-terminated line** over `AF_UNIX` `SOCK_STREAM` (one request line out, one reply line back).
   * Wire version: send `"v": 1` (and `"contract": 1` in `AgentCard`); accept `v` in `{1, 2}` (missing `"v"` defaults to `1`; boolean values are rejected). Reject unsupported versions with `"error_code": "unsupported_version"` and `"supported": [1, 2]`.
   * Bounds: `MAX_LINE_BYTES = 1_048_576` (1 MiB), `MAX_ARGS_BYTES = 262_144` (256 KiB), `MAX_REQUEST_ID = 128`, `MAX_CARD_BYTES = 65_536` (64 KiB), `MAX_DESCRIPTION = 400`, `MAX_SCHEMA_BYTES = 4096`, `MAX_SCHEMA_DEPTH <= 6`, `MAX_SCHEMA_PROPERTIES <= 24`.

---

## 3. Required Saiy Host Configuration (Allowlist, Auth Table, Blackboard)

Before `AgentDaemon` will probe `location.sock` or accept `announce`/`ask` from `locationd`, the Saiy host **MUST** declare `location` in three data files (never bypass these in code):

### 3.1 `config/agent_link.toml` (Development Fallback; `/etc/saiy/agent_link.toml` in Production)
```toml
[agents.location]
socket = "location.sock"
service = "location"
claims = [
  "location.query",
  "location.memory",
  "location.watch",
  "location.snapshot",
  "location.alert_resolve",
  "location.plan_compare",
  "location.plan_select",
  "location.disambiguate",
]
interactions = ["notice", "question", "approval"]

[agents.location.tools.execute]
risk = "low"
guest_ok = false
timeout_s = 15

[agents.location.tools.memory]
risk = "low"
guest_ok = false
timeout_s = 10

[agents.location.tools.watch]
risk = "low"
guest_ok = false
timeout_s = 5

[agents.location.tools.snapshot]
risk = "read_only"
guest_ok = false
timeout_s = 5

# Internal callback for card / voice alert responses; never offered to the LLM directly.
[agents.location.tools.resolve_alert]
risk = "low"
offered = false
timeout_s = 5

[agents.location.tools.compare_candidates]
risk = "read_only"
guest_ok = false
timeout_s = 5

[agents.location.tools.select_candidate]
risk = "low"
guest_ok = false
timeout_s = 5

[agents.location.tools.resolve_disambiguation]
risk = "low"
guest_ok = false
timeout_s = 15
```

### 3.2 `crates/saiy-protocol/src/auth_table.rs` (+ Exported `tests/fixtures/auth_table.json`)
* Permit the `location` process domain to call:
  * `agent.agent_offer`
  * `agent.announce`
  * `agent.ask`
  * `agent.agent_interaction` (legacy alias, if needed)
  * `agent.withdraw_interaction` (Stage 6 addition for §5.2)
  * `board.set`, `board.set_many` (already `ANY_FLEET`)
* Permit `AgentDaemon` (`Mind`) to call `location.agent.describe` and `location.agent.call`.

### 3.3 `config/board.toml` (`[namespaces.location]`)
Saiy's blackboard (`crates/saiy-protocol/src/board.rs`) **forbids free-string keys** (`enum | int | float | bool | id | timestamp` only, so model/untrusted strings never land on the board). Publish **only** bounded typed state here:

```toml
[namespaces.location]
program = ["target/debug/locationd", "target/release/locationd"]
pid_file = "location.pid"
reads = ["sentinel.alert_level"]

[namespaces.location.keys.motion_state]
kind = "enum"
values = ["stationary", "moving_guided", "moving_free_roam"]
reliable = true
heartbeat_s = 15
ttl_s = 45

[namespaces.location.keys.vehicle]
kind = "enum"
values = ["two_wheeler", "car", "walk", "run"]
ttl_s = 60

[namespaces.location.keys.speed_kph]
kind = "float"
min = 0.0
max = 300.0
ttl_s = 30

[namespaces.location.keys.eta_min]
kind = "float"
min = 0.0
max = 1440.0
ttl_s = 60

[namespaces.location.keys.rain_hazard_active]
kind = "bool"
ttl_s = 300

[namespaces.location.keys.hands_free_recommended]
kind = "bool"
reliable = true
heartbeat_s = 15
ttl_s = 45

[namespaces.location.keys.updated_at]
kind = "timestamp"
ttl_s = 60
```
* **Free-text strings (`current_road`, `locality`, `nearest_landmark`, `destination_label`, `next_turn.instruction`) MUST NOT be put on `board.sock`.** Fetch them via `location_snapshot` (`agent.call`) when a turn needs spatial prose context.

---

## 4. Direction A: `conversation_agent` → `locationd` (`location.sock`)

### 4.1 Discovery: `agent_offer` + `agent.describe`
1. After binding `location.sock`, `locationd` connects to `$RUNTIME_DIR/agent.sock` (best-effort) and sends:
   ```json
   {"op":"agent_offer","agent_id":"location"}
   ```
2. `AgentLinkRegistry` connects to `$RUNTIME_DIR/location.sock` and sends:
   ```json
   {"op":"agent.describe","v":1}
   ```
3. `locationd` **MUST** reply with a valid `AgentCard` matching `src/shared/agent_link/card.py` rules (sanitized ASCII/NFKC text, no `<`, `>`, `` ` ``, or control characters, tool description ≤ 400 chars, flat parameter schemas depth ≤ 6 and ≤ 4096 bytes):
   ```json
   {
     "ok": true,
     "v": 1,
     "card": {
       "agent_id": "location",
       "contract": 1,
       "tools": [
         {
           "name": "execute",
           "description": "Compute routes, ETAs, nearby POIs, corridor stops, time-space isochrones, trip history, or live snapshot.",
           "parameters": {
             "type": "object",
             "properties": {
               "action": {"type": "string", "enum": ["route", "eta", "search_corridor", "search_nearby", "snapshot", "isochrone", "trip_history"]},
               "vehicle": {"type": "string", "enum": ["two_wheeler", "car", "walk", "run"]},
               "origin": {"type": "string"},
               "destination": {"type": "string"},
               "start_guidance": {"type": "boolean"},
               "stops": {"type": "array"},
               "via_roads": {"type": "array"},
               "via_areas": {"type": "array"},
               "avoid_places": {"type": "array"},
               "route_prefs": {"type": "array"},
               "target_distance_km": {"type": "number"},
               "category": {"type": "string"},
               "query": {"type": "string"},
               "radius_m": {"type": "number"},
               "limit": {"type": "integer"},
               "depart_at": {"type": "string"},
               "arrive_by": {"type": "string"},
               "history_days": {"type": "integer"},
               "avoid_tags": {"type": "array"},
               "max_detour_min": {"type": "number"},
               "time_budget_min": {"type": "number"},
               "aqi_aware": {"type": "boolean"},
               "allow_web_lookup": {"type": "boolean"}
             },
             "required": ["action"]
           },
           "mode": "call",
           "min_risk": "low",
           "context_needs": [],
           "task_kind": "task",
           "offered": true
         },
         {
           "name": "memory",
           "description": "Read or manage saved personal places, avoid rules, or ETA geofences.",
           "parameters": {
             "type": "object",
             "properties": {
               "op": {"type": "string", "enum": ["upsert_note", "add_avoid_rule", "set_geofence", "delete", "list"]},
               "target": {"type": "string"},
               "rule_type": {"type": "string"},
               "osm_id": {"type": "string"},
               "lat": {"type": "number"},
               "lon": {"type": "number"},
               "polygon": {"type": "array"},
               "note": {"type": "string"},
               "tags": {"type": "array"},
               "valid_hours": {"type": "string"},
               "weight_delta": {"type": "number"},
               "eta_threshold_min": {"type": "integer"},
               "min_speed_kph": {"type": "number"},
               "webhook_action": {"type": "string"}
             },
             "required": ["op"]
           },
           "mode": "call",
           "min_risk": "low",
           "context_needs": [],
           "task_kind": "task",
           "offered": true
         },
         {
           "name": "watch",
           "description": "Set, remove, or list passive corridor POI watches such as supermarket or pharmacy.",
           "parameters": {
             "type": "object",
             "properties": {
               "op": {"type": "string", "enum": ["set", "remove", "list"]},
               "watch_id": {"type": "string"},
               "owner_module": {"type": "string"},
               "categories": {"type": "array"},
               "max_detour_m": {"type": "integer"},
               "ttl_s": {"type": "integer"}
             },
             "required": ["op"]
           },
           "mode": "call",
           "min_risk": "low",
           "context_needs": [],
           "task_kind": "task",
           "offered": true
         },
         {
           "name": "snapshot",
           "description": "Read current road, locality, landmark, speed, ETA, rain flag, next turn, and hands-free recommendation.",
           "parameters": {"type": "object", "properties": {}, "required": []},
           "mode": "call",
           "min_risk": "read_only",
           "context_needs": [],
           "task_kind": "task",
           "offered": true
         },
         {
           "name": "resolve_alert",
           "description": "Apply a user outcome (approved, rejected, ignored, expired) to a pending spatial alert.",
           "parameters": {
             "type": "object",
             "properties": {
               "alert_id": {"type": "string"},
               "outcome": {"type": "string", "enum": ["approved", "rejected", "ignored", "expired"]},
               "user_text": {"type": "string"}
             },
             "required": ["alert_id", "outcome"]
           },
           "mode": "call",
           "min_risk": "low",
           "context_needs": [],
           "task_kind": "task",
           "offered": false
         },
         {
           "name": "compare_candidates",
           "description": "Compare two cached route candidates from a previous plan by time, distance, unique roads, and overlap.",
           "parameters": {
             "type": "object",
             "properties": {
               "plan_id": {"type": "string"},
               "candidate_a": {"type": "string"},
               "candidate_b": {"type": "string"}
             },
             "required": ["plan_id", "candidate_a", "candidate_b"]
           },
           "mode": "call",
           "min_risk": "read_only",
           "context_needs": [],
           "task_kind": "task",
           "offered": true
         },
         {
           "name": "select_candidate",
           "description": "Select a cached route candidate from a previous plan and optionally start live turn-by-turn guidance.",
           "parameters": {
             "type": "object",
             "properties": {
               "plan_id": {"type": "string"},
               "candidate_id": {"type": "string"},
               "start_guidance": {"type": "boolean"}
             },
             "required": ["plan_id", "candidate_id"]
           },
           "mode": "call",
           "min_risk": "low",
           "context_needs": [],
           "task_kind": "task",
           "offered": true
         },
         {
           "name": "resolve_disambiguation",
           "description": "Resolve an ambiguous destination or origin prompt by choosing one of the returned option_id candidates.",
           "parameters": {
             "type": "object",
             "properties": {
               "disambiguation_token": {"type": "string"},
               "option_id": {"type": "string"}
             },
             "required": ["disambiguation_token", "option_id"]
           },
           "mode": "call",
           "min_risk": "low",
           "context_needs": [],
           "task_kind": "task",
           "offered": true
         }
       ],
       "claims": [
         {"category": "location.query", "tool": "execute"},
         {"category": "location.memory", "tool": "memory"},
         {"category": "location.watch", "tool": "watch"},
         {"category": "location.snapshot", "tool": "snapshot"},
         {"category": "location.alert_resolve", "tool": "resolve_alert"},
         {"category": "location.plan_compare", "tool": "compare_candidates"},
         {"category": "location.plan_select", "tool": "select_candidate"},
         {"category": "location.disambiguate", "tool": "resolve_disambiguation"}
       ],
       "interactions": ["notice", "question", "approval"]
     }
   }
   ```
* `AgentLinkRegistry` registers the `offered: true` tools in `ToolRegistry` as **`location_execute`**, **`location_memory`**, **`location_watch`**, **`location_snapshot`**, **`location_compare_candidates`**, **`location_select_candidate`**, and **`location_resolve_disambiguation`**, while **`resolve_alert`** stays hidden (`offered: false`) and is invoked by `AgentDaemon` via `AgentCalls` (`location.alert_resolve`) when the user responds to an `ask` prompt/card.

### 4.2 Tool Invocation: `agent.call`
Inbound calls arrive on `location.sock` as:
```json
{
  "op": "agent.call",
  "v": 1,
  "request_id": "9f2a8c4e1b0d4c77a8e1...",
  "tool": "execute",
  "args": {
    "action": "route",
    "destination": "home",
    "start_guidance": true
  },
  "context": {
    "episode_id": "ep_1",
    "turn_id": "turn_42",
    "origin_ref": "cv1/c42",
    "caller": "owner_typed",
    "voice_band": "",
    "authorization": "review",
    "tainted": false,
    "needs": {}
  }
}
```
**Mandatory Handler Rules in `locationd`:**
1. **Strict Argument Filtering & Validation:** Reject missing `request_id`, unknown `tool`, args > 256 KiB, missing required fields, or invalid enum/type values with `error_code: "bad_args"` / `"bad_request"` / `"unknown_tool"`. Strip undeclared properties.
2. **`request_id` Idempotency & In-Flight Deduplication:** Maintain a bounded LRU cache (capacity ≥ 256) of successful (`ok: true`) replies keyed by `request_id`, and share in-flight execution if the same `request_id` arrives concurrently (never double-execute `memory` or `resolve_alert` on retry). Do **not** cache error replies so transient failures can be retried.
3. **Compact Replies & `[agent_output]` Enforcement (Never Raw Multi-MB GeoJSON):**
   * Success: `{"ok": true, "v": 1, "result": <SpatialResult | PlanCompareResult | MemoryResult | WatchResult | AmbientContext | ResolutionOutcome>}`
   * Before returning any `SpatialResult` over `location.sock` (`execute`, `select_candidate`, `resolve_disambiguation`, or `resolve_alert.updated_route`), `agent_link.rs` applies `[agent_output]` compactness policy: truncates `maneuvers` and `next_maneuvers` to `max_maneuvers_in_agent_brief` (default `8`) and strips `candidates[*].encoded_polyline6` when `include_candidate_polylines == false` (while leaving full geometry intact on the standalone HTTP harness).
   * Error / Refusal: `{"ok": false, "v": 1, "error_code": "...", "error": "...", "retryable": false}`

| `EngineError` / Condition | `error_code` | `retryable` | `AgentLink` Semantics |
| :--- | :--- | :--- | :--- |
| Invalid JSON / missing `request_id` | `"bad_request"` | `false` | Refusal (do not retry) |
| Undeclared tool name | `"unknown_tool"` | `false` | Refusal |
| `EngineError::BadArgs` / schema mismatch | `"bad_args"` | `false` | Refusal |
| `EngineError::Refused` / unauthorized write | `"forbidden"` | `false` | Refusal (explain to user/model) |
| `EngineError::NotFound` | `"refused"` | `false` | Refusal (unknown `alert_id`/alias) |
| `EngineError::Unavailable` (e.g. Valhalla down) | `"unavailable"` | `true` | Outage (retryable) |
| `EngineError::Internal` | `"internal"` | `true` | Outage (retryable) |
| Unsupported wire `v` | `"unsupported_version"` | `false` | Include `"supported": [1, 2]` |

### 4.3 Tightening-Only `CallContext` & Write-Safety Guard (Replaces `X-Allow-Persistent-Writes`)
`locationd` **MUST** validate `context` tightening-only (matching `CallContext.from_wire` in `src/shared/agent_link/envelopes.py`):
* Recognized `caller` values: `"admin" | "owner_typed" | "guest" | "unauthorized" | "unknown"`. Any other value **MUST** normalize to `"unauthorized"`.
* `authorization` is `"preapproved"` **ONLY** when `raw.authorization == "preapproved"` AND `caller in ("admin", "owner_typed")` AND `tainted == false`; otherwise force `"review"`.
* **Persistent Write Policy for `tool == "memory"`:**
  * `op == "list"` is read-only (`allow_persistent_writes = false` succeeds for `MemoryOp::List`).
  * Any mutating `op` (`upsert_note`, `add_avoid_rule`, `set_geofence`, `delete`):
    * **MUST** refuse (`error_code: "forbidden"`) if `caller not in ("admin", "owner_typed")` or `tainted == true`.
    * **MUST** pass `allow_persistent_writes = true` to `LocationEngine::mutate_memory` **only** when the caller is untainted owner/admin (`caller in ("admin", "owner_typed") && !tainted`) **and** either `authorization == "preapproved"` or the call passed `AgentDaemon`'s explicit turn/card approval check. Speculative/unconfirmed calls **MUST** pass `allow_persistent_writes = false` so `LocationEngine::mutate_memory` enforces `EngineError::Refused`.

---

## 5. Direction B: `locationd` → `conversation_agent` (`agent.sock` & `board.sock`)

Implement `AgentEventSink` (`location::ports::EventSink`) to route the three `EventSink` methods strictly onto Saiy's existing outbound channels:

### 5.1 `emit_alert(alert: SpatialAlert)` → `announce` / `ask` on `agent.sock`
`AgentEventSink` **MUST** enqueue outgoing interactions onto a bounded in-memory FIFO retry queue (matching `AgentSendQueue`, capacity e.g. 500–2000, exponential backoff 0.5 s → 15 s) that sends lines to `$RUNTIME_DIR/agent.sock` until `AgentDaemon` replies `{"ok": true, "accepted": true}` (or permanently refuses with `retryable: false`).

#### Branch 1 — Informational / Non-Actionable (`alert.requires_action == false`) → `op: "announce"`
Covers `NAVIGATION_CUE`, `TRIP_INFERRED`, non-actionable `HAZARD_ALERT`, and informational `GEOFENCE_ACTION`. Send with `kind: "notice"` and a `payload.notice` (`notice_record`) object so `AgentDaemon._handle_agent_interaction` commits a durable row into `outbox.db` **before** replying `accepted: true`:

```json
{
  "op": "announce",
  "v": 1,
  "agent_id": "location",
  "interaction_id": "n-f3c18a20-7e44-5b91-a210-91b7c32a881e",
  "kind": "notice",
  "event": "HAZARD_ALERT",
  "subject_id": "corridor:western_express",
  "summary": "Standstill traffic ahead on Western Express Hwy (+12 min).",
  "title": "Severe Traffic Ahead",
  "detail": "",
  "payload": {
    "alert_id": "f3c18a20-7e44-5b91-a210-91b7c32a881e",
    "spoken_brief": "Traffic jam ahead, expect 12 minute delay.",
    "expires_at": 1795679070,
    "notice": {
      "notice_id": "f3c18a20-7e44-5b91-a210-91b7c32a881e",
      "kind": "warning",
      "text": "Traffic jam ahead, expect 12 minute delay.",
      "subject": {"id": "corridor:western_express", "event": "HAZARD_ALERT"},
      "severity": "high",
      "late": false,
      "importance": "now"
    }
  }
}
```

**Deterministic `SpatialAlert.urgency` → Saiy `notice_record` Mapping:**

| `SpatialAlert.urgency` | `notice.importance` | `notice.severity` | `notice.kind` | Conversation Delivery Rule |
| :--- | :--- | :--- | :--- | :--- |
| **`critical_interrupt`** | `"now"` | `"high"` | `"warning"` | Interrupt immediately (`Announcer` floor guarantees `now`). When `hands_free_recommended` is `true` on `board.sock` / snapshot (or for `NAVIGATION_CUE`), speak `spoken_brief` verbatim ($\le 12$ words) without extra LLM rewording delay. |
| **`timely_window`** | `"now"` | `"medium"` | `"warning"` (hazard/nav) or `"intervention"` | Speak at next natural pause if `now < expires_at`. Drop without speaking if expired. |
| **`deferrable`** | `"later"` | `"low"` | `"intervention"` | Held in `outbox.db` when owner is away/riding (`PresenceTracker`), surfaced at return or next stationary turn. |
| **`silent_log`** | `"quiet"` | `"low"` | `"intervention"` | Recorded in `outbox.db` as silent background context (`TRIP_INFERRED`); never spoken aloud. |

> **Important `NAVIGATION_CUE` Fast-Path:** Because `NavigationCue` braking/turn advisories expire within seconds (`expires_at`), `AgentEventSink` **SHOULD** drop queued `NAVIGATION_CUE` items whose `now >= expires_at` before sending, and `AgentDaemon`'s voice door **SHOULD** speak `spoken_brief` directly when `event == "NAVIGATION_CUE"` and `now < expires_at` rather than waiting on a slow LLM reword round-trip.

#### Branch 2 — Actionable Prompt (`alert.requires_action == true`) → `op: "ask"`
Covers `CORRIDOR_MATCH` (*"Reliance Fresh 600m ahead, stop?"*), `OFF_ROUTE` (*"You're off route. Reroute from here?"*, default options `["Yes, reroute", "Keep going"]`), reroute `HAZARD_ALERT` (*"Closure ahead, reroute saves 9 min?"*), and approval-gated `GEOFENCE_ACTION`. Send with `op: "ask"`, `kind: "question"` (with short options for voice/phone card) or `kind: "approval"`:

```json
{
  "op": "ask",
  "v": 1,
  "agent_id": "location",
  "interaction_id": "f3c18a20-7e44-5b91-a210-91b7c32a881e",
  "kind": "question",
  "event": "CORRIDOR_MATCH",
  "subject_id": "watch:grocery",
  "summary": "Reliance Fresh is 600 m ahead (+3 min detour, open until 10 PM). Want to stop?",
  "title": "Grocery Stop Ahead",
  "detail": "",
  "payload": {
    "alert_id": "f3c18a20-7e44-5b91-a210-91b7c32a881e",
    "spoken_brief": "Reliance Fresh 600 meters ahead, stop for groceries?",
    "expires_at": 1795679070,
    "options": ["Yes, add stop", "No, skip"],
    "poi_id": "node:123456789",
    "poi_name": "Reliance Fresh",
    "category": "supermarket",
    "lat": 19.0812,
    "lon": 72.8790,
    "distance_ahead_m": 600,
    "detour_min": 3.0,
    "open_now": true
  }
}
```
* **Constraints (from `src/shared/agent_link/interactions.py`):**
  * `event` **MUST** match `^[A-Z][A-Z0-9_]{0,47}$` (`CORRIDOR_MATCH`, `HAZARD_ALERT`, `TRIP_INFERRED`, `GEOFENCE_ACTION`, `NAVIGATION_CUE`, `OFF_ROUTE`).
  * `interaction_id` **MUST** match `^[A-Za-z0-9_.:\-]{1,128}$` (UUIDv5 `alert_id` fits directly; for `announce` notice records use `"n-" + alert_id` or deterministic hash ≤ 128 chars).
  * `summary`, `title`, `detail` capped at 4000 chars; `subject_id` capped at 160 chars; `payload` ≤ 256 KiB.

### 5.2 `withdraw_alert(alert_id, reason)` → Cancel Queued / Pending Prompt
When the user drives >200 m past a shop (`"passed_poi"`), passes a turn (`"passed_turn"`), or the route changes (`"route_updated"`):
1. **Local Queue Cancel (Mandatory):** `AgentEventSink::withdraw_alert` **MUST** immediately purge any unsent interaction with that `alert_id` from `locationd`'s own outbound send queue so stale prompts never leave `locationd` after withdrawal.
2. **Host Withdraw on `agent.sock` (Stage 6 Saiy Extension):** Because `agent_link` does not yet expose a generic withdraw op, the Saiy-side Stage 6 wiring **MUST** add a small `withdraw_interaction` op on `agent.sock` (plus `agent.withdraw_interaction` in `auth_table.rs` for `location`):
   ```json
   {
     "op": "withdraw_interaction",
     "v": 1,
     "agent_id": "location",
     "interaction_id": "f3c18a20-7e44-5b91-a210-91b7c32a881e",
     "reason": "passed_poi"
   }
   ```
   `AgentDaemon` uses this to cancel any pending unspoken `InteractionBroker` / `outbox.db` entry and dismiss the active card on the phone/voice door without speaking. Until `withdraw_interaction` is wired, `AgentDaemon` **MUST** still check `now < expires_at` before voicing any `location` interaction.

### 5.3 `publish_ambient(ctx: AmbientContext)` → `board.sock` (`board.set_many`)
* `AgentEventSink::publish_ambient` **MUST** publish only the typed fields declared in `[namespaces.location]` (`motion_state`, `vehicle`, `speed_kph`, `eta_min`, `rain_hazard_active`, `hands_free_recommended`, `updated_at`) to `$RUNTIME_DIR/board.sock` (coalesced/throttled so stationary ticks don't spam).
* **MUST NOT** send `"ambient"` envelopes to `agent.sock`, and **MUST NOT** write free-text fields (`current_road`, `locality`, `nearest_landmark`, `destination_label`) to `board.sock`.

---

## 6. Closed-Loop End-to-End Flow (Example: Grocery Stop While Riding)

1. **Startup:** `locationd` acquires `location.pid`, binds `location.sock` (`0600`), starts HTTP/WS telemetry (`:8765`), and sends `{"op":"agent_offer","agent_id":"location"}` to `agent.sock`. `AgentDaemon` calls `agent.describe` on `location.sock`, validates the `AgentCard` against `config/agent_link.toml`, and registers `location_execute`, `location_memory`, `location_watch`, and `location_snapshot` (`resolve_alert` stays internal under `location.alert_resolve`).
2. **Watch Registration:** `conversation_agent` (or grocery skill) calls `location_watch` → `agent.call` (`tool: "watch"`, `args: {"op":"set","watch_id":"watch:grocery","owner_module":"grocery","categories":["supermarket"],"max_detour_m":250}`).
3. **Detection & Ambient State:** Phone streams GPS to `locationd` (`POST /v1/telemetry` or WS). `Radar` updates typed state (`motion_state: "moving_guided"`, `hands_free_recommended: true`) on `board.sock`, spots *Reliance Fresh* 600 m ahead (+3 min detour, open), computes deterministic UUIDv5 `alert_id`, and `AgentEventSink` sends `op: "ask"` (`kind: "question"`) to `agent.sock`.
4. **Delivery:** `InteractionBroker` deduplicates by `location:<interaction_id>`, checks `agent_link.toml` allows `"question"` for `"location"`, and hands it to `AgentEventBridge` → voice/phone asks *"Reliance Fresh 600 meters ahead, stop for groceries?"*.
5. **User Answers or Passes:**
   * **Branch A — Approves (*"Yes, add it"*):** `AgentDaemon` calls `agent.call` on `location.sock` via `AgentCalls` (`tool: "resolve_alert"`, `args: {"alert_id":"...","outcome":"approved","user_text":"Yes, add it"}`). `LocationEngine` splices *Reliance Fresh* into Valhalla and returns the updated ETA & maneuver summary.
   * **Branch B — Rejects (*"Not today"*):** `AgentDaemon` calls `resolve_alert` with `"rejected"`; `locationd` suppresses `node:123456789` for 4 hours on `watch:grocery`.
   * **Branch C — Silent & Rides Past (>200 m):** `locationd` calls `withdraw_alert(&alert_id, "passed_poi")` → purges its send queue and sends `withdraw_interaction` to `agent.sock` so `AgentDaemon` silently dismisses the prompt.

---

## 7. Stage 6 Deviation Self-Audit Checklist (Mandatory Before Marking Stage 6 Done)

- [ ] **No LLMs in `locationd` & no `evaluator`-style LLM wrapper daemon:** `LocationEngine` stays 100% deterministic Rust; no Python/Rust LLM proxy sits between `AgentDaemon` and `locationd`.
- [ ] **Zero gRPC / zero HTTP webhooks for Saiy integration:** All `conversation_agent` traffic uses newline-JSON over `location.sock` ↔ `agent.sock` + `board.sock`.
- [ ] **Core untouched:** `src/executor/`, `src/radar.rs`, `src/memory/`, `src/valhalla.rs`, `src/vrp.rs`, `src/navigation.rs`, and `src/feeds/` contain zero `agent_link` or `board.sock` imports.
- [ ] **Peer auth & tightening enforced:** Every `location.sock` / `agent.sock` connection verifies `SO_PEERCRED` `uid == getuid()`, `CallContext` is parsed tightening-only, and `memory` mutations obey `allow_persistent_writes`.
- [ ] **Idempotency preserved:** `agent.call` caches `ok: true` replies by `request_id`; `announce` embeds `payload.notice` for durable `outbox.db` commit before `accepted: true`; `ask` uses deterministic UUIDv5 `alert_id`.
- [ ] **Board hygiene:** Only typed (`enum`, `float`, `bool`, `timestamp`) keys are sent to `board.sock`; zero free-string fields.
- [ ] **Saiy config updated cleanly:** `[agents.location]` in `config/agent_link.toml`, `[namespaces.location]` in `config/board.toml`, and `crates/saiy-protocol/src/auth_table.rs` + `tests/fixtures/auth_table.json` are updated in lockstep (`cargo test -p saiy-protocol` passes).
