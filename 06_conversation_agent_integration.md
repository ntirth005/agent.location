# 06 — `location` ↔ `conversation_agent` Communication Contract

> **STATUS: DRAFT — WILL BE UPDATED BEFORE IMPLEMENTATION (STAGE 6 HOLD)**
> **MANDATORY RULE:** Do **NOT** implement Stage 6 (`conversation_agent`-specific bridge, IPC adapter, or protocol wiring beyond the generic standalone HTTP/Webhook ports in Stages 0–5) without first **stopping and asking the user**. This document will be updated with final `conversation_agent` details before Stage 6 begins.
>
> **Goal:** Define the baseline bidirectional boundary between the `location` spatial engine and `conversation_agent` (voice/text LLM orchestrator) without violating the hexagonal standalone core.

---

## 1. Communication Topology

`location` never generates conversational prose or talks directly to the user, and `conversation_agent` never computes geometry, H3 cells, or Valhalla routes. They communicate strictly through two decoupled channels:

```text
                    ┌──────────────────────────────────────────┐
                    │           conversation_agent             │
                    │  • LLM dialog, TTS/STT, user intent      │
                    │  • Urgency gating & hands-free voice UX  │
                    │  • Holds system-prompt AmbientContext    │
                    └───────┬──────────────────────────▲───────┘
                            │                          │
      1. Synchronous Tool   │                          │ 2. Asynchronous Push
         Calls (Inbound)    │                          │    Events (Outbound)
   • execute(SpatialIntent) │                          │ • alert (SpatialAlert)
   • mutate_memory(cmd)     │                          │ • withdraw (alert_id)
   • sync_watch(cmd)        │                          │ • ambient (AmbientContext)
   • ambient_snapshot()     │                          │
   • resolve_alert(res)     │                          │
                            ▼                          │
                    ┌──────────────────────────────────┴───────┐
                    │       locationd (LocationEngine)         │
                    │  • Inbound: HTTP /v1/* (or direct Rust)  │
                    │  • Outbound: trait EventSink             │
                    │    (Webhook POST today / IPC tomorrow)   │
                    └──────────────────────────────────────────┘
```

### Transport Modes (Zero Core Changes)
1. **Local HTTP + Webhook Mode (Ready Today):**
   * `conversation_agent` calls `locationd`'s loopback HTTP endpoints (`http://127.0.0.1:8765/v1/*`) with `Authorization: Bearer <bearer_token>`.
   * `locationd` pushes outbound `EventSink` envelopes (`alert`, `withdraw`, `ambient`) via HTTP `POST` to `config.events.webhook_url` (e.g., `http://127.0.0.1:9000/hooks/location`), with `GET /v1/events` and `GET /v1/snapshot` as pull fallbacks on restart/reconnect.
2. **In-Process / Future IPC Mode (Zero Refactoring):**
   * Because `LocationEngine` is a pure Rust library (`src/lib.rs`), a Rust host can either embed `Arc<LocationEngine>` directly or wrap it in one thin Unix-socket / gRPC / message-bus adapter implementing `trait EventSink`—zero changes to routing, memory, or radar code.

---

## 2. Direction A: `conversation_agent` → `location` (Tool Calls)

Expose exactly **five** compact tools to `conversation_agent`'s LLM tool registry. Every request schema stays flat (depth $\le 3$, size $\le 4\text{ KiB}$) and returns compact, LLM-ready summaries (never raw multi-MB GeoJSON).

| Tool Name | `locationd` Endpoint | `LocationEngine` Method | When `conversation_agent` Calls It |
| :--- | :--- | :--- | :--- |
| **`location_execute`** | `POST /v1/execute` | `engine.execute(intent)` | User asks for a route (`start_guidance: true`), quick ETA (`eta`), nearby places (`search_nearby`), corridor POIs, time-space isochrone, departure planning (`depart_at`/`arrive_by`), trip history (`trip_history`), or live snapshot. |
| **`location_memory`** | `POST /v1/memory` | `engine.mutate_memory(cmd, allow)` | User says *"Remember this is Home"*, *"Avoid Andheri Subway when it rains"*, or *"Notify me 10 min before home"*. |
| **`location_watch`** | `POST /v1/watches` | `engine.sync_watch(cmd)` | Grocery/task skill adds or clears a passive category watch (`supermarket`, `pharmacy`, etc.). |
| **`location_snapshot`** | `GET /v1/snapshot` | `engine.ambient_snapshot()` | Pull current road, neighborhood (`locality`), nearest landmark, speed, ETA, rain flag, and `hands_free_recommended` on cold start or context refresh. |
| **`location_resolve_alert`** | `POST /v1/events/{alert_id}/resolve` | `engine.resolve_alert(res)` | User answers *"Yes, stop there"*, *"No, skip it"*, or stays silent past `expires_at`. |

### Write-Safety Policy (`X-Allow-Persistent-Writes`)
* Read-only speculative LLM turns or unconfirmed tool proposals **MUST** send `X-Allow-Persistent-Writes: false` on `POST /v1/memory`.
* `LocationEngine` enforces this at the core boundary (`allow_persistent_writes == false` returns `403 Forbidden` / `EngineError::Refused`).
* Only after explicit user confirmation (or a trusted direct user command like *"Save this as Home"*) should `conversation_agent` send `X-Allow-Persistent-Writes: true`.

---

## 3. Direction B: `location` → `conversation_agent` (Outbound `EventSink` Envelope)

Every outbound event delivered to `config.events.webhook_url` uses a uniform tagged JSON envelope (`OutboundEnvelope` in `src/sinks.rs`):

### 3.1 Proactive Alert (`"kind": "alert"`)
```json
{
  "kind": "alert",
  "alert": {
    "alert_id": "f3c18a20-7e44-5b91-a210-91b7c32a881e",
    "event": "CORRIDOR_MATCH",
    "urgency": "timely_window",
    "requires_action": true,
    "subject_id": "watch:grocery",
    "title": "Grocery Stop Ahead",
    "summary": "Reliance Fresh is 600 m ahead (+3 min detour, open until 10 PM). Want to stop?",
    "spoken_brief": "Reliance Fresh 600 meters ahead, stop for groceries?",
    "created_at": 1795678950,
    "expires_at": 1795679070,
    "payload": {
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
}
```

### 3.2 Stale Alert Withdrawal (`"kind": "withdraw"`)
```json
{
  "kind": "withdraw",
  "alert_id": "f3c18a20-7e44-5b91-a210-91b7c32a881e",
  "reason": "passed_poi",
  "ts_unix": 1795679012
}
```
* **Mandatory Behavior in `conversation_agent`:** If `alert_id` is still queued for speech or shown as a pending prompt, cancel/dismiss it immediately without speaking. Never ask the user to stop at a shop they already passed.

### 3.3 Silent Ambient Context Update (`"kind": "ambient"`)
```json
{
  "kind": "ambient",
  "context": {
    "motion_state": "MOVING_GUIDED",
    "vehicle": "two_wheeler",
    "speed_kph": 38.5,
    "heading_deg": 352.0,
    "current_road": "Western Express Hwy",
    "locality": "Andheri West",
    "nearest_landmark": "Infiniti Mall",
    "destination_label": "Home",
    "inferred_destination": false,
    "eta_min": 14.2,
    "rain_hazard_active": false,
    "hands_free_recommended": true,
    "updated_at": 1795678950
  }
}
```
* **Mandatory Behavior in `conversation_agent`:** Never speak or interrupt on `"ambient"` updates. Simply overwrite the agent's compact runtime context block so the LLM already knows where the user is, whether it is raining, and whether to enforce short hands-free TTS replies (`hands_free_recommended == true`).

---

## 4. Urgency Gating & Closed-Loop Dialog Flow

`conversation_agent` applies deterministic interruption rules based on `alert.urgency` and `ambient.hands_free_recommended`:

| `urgency` | `conversation_agent` Delivery Rule |
| :--- | :--- |
| **`critical_interrupt`** | Interrupt immediately (e.g., severe standstill jam or flood ahead). If `hands_free_recommended`, speak `spoken_brief` verbatim ($\le 12$ words). |
| **`timely_window`** | Speak at the next natural pause before `expires_at`. Use `spoken_brief` when moving; use `summary` in text chat. |
| **`deferrable`** | Hold until stationary or next user turn; never interrupt active riding/driving. |
| **`silent_log`** | Update internal state only (e.g., `TRIP_INFERRED`); do not speak. |

### Complete End-to-End Handshake (Example: Grocery Stop While Riding)
1. **Watch Registration:** Grocery module (via `conversation_agent`) calls `POST /v1/watches` with `{"op":"set","watch_id":"watch:grocery","owner_module":"grocery","categories":["supermarket"],"max_detour_m":250}`.
2. **Detection:** Phone streams GPS to `locationd`. Lookahead Radar projects 1.5 km H3 corridor, finds *Reliance Fresh* open with a 3 min detour, computes deterministic UUIDv5 `alert_id`, and pushes `{"kind":"alert", ...}` via `EventSink`.
3. **Deduplication & Speech:** `conversation_agent` deduplicates by `alert_id`, sees `hands_free_recommended: true`, and speaks `spoken_brief`: *"Reliance Fresh 600 meters ahead, stop for groceries?"*
4. **Branch A — User Approves (*"Yes, add it"*):**
   * `conversation_agent` calls `POST /v1/events/{alert_id}/resolve` with `{"outcome":"approved","user_text":"Yes, add it"}`.
   * `locationd` splices *Reliance Fresh* into the active Valhalla route and returns the updated ETA & maneuver summary for `conversation_agent` to confirm concisely.
5. **Branch B — User Rejects (*"Not today"*):**
   * `conversation_agent` calls `POST /v1/events/{alert_id}/resolve` with `{"outcome":"rejected","user_text":"Not today"}`.
   * `locationd` suppresses `node:123456789` for 4 hours on `watch:grocery`.
6. **Branch C — User Stays Silent & Rides Past:**
   * Once the shop is $> 200\text{ m}$ behind the user's heading, `locationd` emits `{"kind":"withdraw","alert_id":"...","reason":"passed_poi"}` so `conversation_agent` silently clears the pending question.
