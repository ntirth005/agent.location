import { useState } from 'react';
import {
  ArrowRight,
  ArrowUpRight,
  Bell,
  Check,
  ChevronDown,
  ChevronUp,
  CloudRain,
  Compass,
  Copy,
  Cpu,
  Database,
  Layers,
  MessageSquare,
  Navigation,
  Route,
  ShieldCheck,
  Wind,
} from 'lucide-react';
import { ADVANCED_SPATIAL_PROMPTS, RANCHI_ANCHOR_PIN } from '../lib/polyline';

type ProtocolTab = 'discovery' | 'call' | 'notice' | 'ask' | 'withdraw' | 'blackboard';
type CapabilityId = 'avoid' | 'stops' | 'rain' | 'radar' | 'reach' | 'modes';
type ChannelHighlight = 'all' | 'request' | 'alert' | 'live';

interface ArchitecturePanelProps {
  onNavigateTab: (tab: 'map' | 'memory' | 'protocols' | 'prompts') => void;
  onTryPrompt: (prompt: string, pin?: { lat: number; lon: number; label: string }) => void;
}

const CAPABILITIES: Array<{
  id: CapabilityId;
  icon: typeof Route;
  title: string;
  shortLine: string;
  benefit: string;
  ctaLabel: string;
  actionType: 'prompt' | 'memory' | 'prompts';
  promptIndex?: number;
  useRanchi?: boolean;
}> = [
  {
    id: 'avoid',
    icon: Route,
    title: 'Smart road choices',
    shortLine: 'Skip flyovers, narrow lanes, or blocked roads.',
    benefit:
      'Ask in plain words—like "skip Kadru Road today" or "no flyovers"—and your route bends smoothly around it.',
    ctaLabel: 'Try smart route live',
    actionType: 'prompt',
    promptIndex: 0,
    useRanchi: true,
  },
  {
    id: 'stops',
    icon: Layers,
    title: 'Stops in exact order',
    shortLine: 'Pharmacy first, flowers later, back home.',
    benefit:
      'Tell it what you need before or after a landmark and it finds the best ordered path inside your extra time budget.',
    ctaLabel: 'Try multi-stop route',
    actionType: 'prompt',
    promptIndex: 1,
    useRanchi: true,
  },
  {
    id: 'rain',
    icon: CloudRain,
    title: 'Weather & braking alerts',
    shortLine: 'Detours around flooded spots when it rains.',
    benefit:
      'Remembers personal spots that flood during heavy rain and warns earlier so you can slow down safely before sharp turns.',
    ctaLabel: 'Open memory rules',
    actionType: 'memory',
  },
  {
    id: 'radar',
    icon: Bell,
    title: 'Hands-free lookahead',
    shortLine: 'Spots an open shop ahead and stays quiet after.',
    benefit:
      'Quietly checks along your path for watches you set—asks once if you want to stop, then drops the alert if you drive past.',
    ctaLabel: 'Try corridor watch',
    actionType: 'prompt',
    promptIndex: 9,
  },
  {
    id: 'reach',
    icon: Wind,
    title: 'Clean air & reach zones',
    shortLine: 'See everywhere reachable in 15 minutes.',
    benefit:
      'Compare faster vs cleaner-air routes for riders, or highlight every cafe and pharmacy within a set travel time.',
    ctaLabel: 'Try 15-min reach zone',
    actionType: 'prompt',
    promptIndex: 11,
  },
  {
    id: 'modes',
    icon: Cpu,
    title: 'Private, laptop-friendly',
    shortLine: 'One small server, no ad tracking.',
    benefit:
      'Use the built-in Rust router with no extra setup, or attach a full city map container when you need region-wide routing.',
    ctaLabel: 'Browse test prompts',
    actionType: 'prompts',
  },
];

const PROTOCOL_ENVELOPES: Record<
  ProtocolTab,
  {
    label: string;
    channel: string;
    direction: string;
    summary: string;
    invariants: string[];
    payload: string;
  }
> = {
  discovery: {
    label: 'Discovery',
    channel: 'agent.sock -> location.sock',
    direction: 'Handshake',
    summary:
      'On startup, locationd acquires location.pid, binds location.sock (0600), and sends agent_offer. The host probes agent.describe and validates the returned AgentCard.',
    invariants: [
      '7 offered tools + 1 hidden internal resolve_alert callback (offered: false)',
      'Descriptions <= 400 chars · schema depth <= 6 · props <= 24 · card <= 64 KiB',
      'Sanitized ASCII/NFKC text with no control characters',
    ],
    payload: `{
  "op": "agent_offer",
  "agent_id": "location"
}

{ "op": "agent.describe", "v": 1 }

{
  "ok": true,
  "v": 1,
  "card": {
    "agent_id": "location",
    "contract": 1,
    "tools": [
      "execute", "memory", "watch", "snapshot",
      "compare_candidates", "select_candidate",
      "resolve_disambiguation", "resolve_alert (offered: false)"
    ],
    "interactions": ["notice", "question", "approval"]
  }
}`,
  },
  call: {
    label: 'Tool Call',
    channel: 'location.sock',
    direction: 'Inbound Sync',
    summary:
      'Each invocation arrives as one UTF-8 JSON line with a required request_id and tightening-only CallContext. locationd enforces strict schema filtering and LRU idempotency.',
    invariants: [
      'request_id cached (capacity >= 256) on ok: true replies only',
      'authorization stays "preapproved" only for untainted admin/owner_typed callers',
      'Unauthorized memory mutations return error_code: "forbidden"',
    ],
    payload: `{
  "op": "agent.call",
  "v": 1,
  "request_id": "9f2a8c4e1b0d4c77a8e1",
  "tool": "execute",
  "args": {
    "action": "route",
    "vehicle": "two_wheeler",
    "destination": "home",
    "start_guidance": true
  },
  "context": {
    "episode_id": "ep_1",
    "turn_id": "turn_42",
    "caller": "owner_typed",
    "authorization": "review",
    "tainted": false
  }
}`,
  },
  notice: {
    label: 'Notice',
    channel: 'agent.sock',
    direction: 'Outbound Async',
    summary:
      'Non-actionable alerts flow out over a bounded retry queue as op: "announce" with payload.notice for durable storage before ack.',
    invariants: [
      'critical_interrupt -> now/high, timely_window -> now/medium, deferrable -> later/low, silent_log -> quiet/low',
      'Expired NAVIGATION_CUE alerts are dropped before sending',
      '<= 12-word spoken_brief strings avoid LLM rewording latency',
    ],
    payload: `{
  "op": "announce",
  "v": 1,
  "agent_id": "location",
  "interaction_id": "n-f3c18a20-7e44-5b91-a210",
  "kind": "notice",
  "event": "HAZARD_ALERT",
  "summary": "Standstill traffic ahead (+12 min).",
  "payload": {
    "spoken_brief": "Traffic jam ahead, expect 12 minute delay.",
    "expires_at": 1795679070,
    "notice": { "kind": "warning", "severity": "high", "importance": "now" }
  }
}`,
  },
  ask: {
    label: 'Ask',
    channel: 'agent.sock',
    direction: 'Outbound Async',
    summary:
      'Actionable prompts carry deterministic UUIDv5 alert_id values so retries deduplicate cleanly across the host.',
    invariants: [
      'event matches ^[A-Z][A-Z0-9_]{0,47}$',
      'User choices return via hidden resolve_alert callback',
      'Rejection suppresses that POI on the same watch for 4 hours',
    ],
    payload: `{
  "op": "ask",
  "v": 1,
  "agent_id": "location",
  "interaction_id": "f3c18a20-7e44-5b91-a210-91b7c32a881e",
  "kind": "question",
  "event": "CORRIDOR_MATCH",
  "summary": "Reliance Fresh is 600 m ahead (+3 min detour). Want to stop?",
  "payload": {
    "spoken_brief": "Reliance Fresh 600 meters ahead, stop for groceries?",
    "options": ["Yes, add stop", "No, skip"],
    "detour_min": 3.0,
    "open_now": true
  }
}`,
  },
  withdraw: {
    label: 'Withdraw',
    channel: 'agent.sock',
    direction: 'Outbound Async',
    summary:
      'When passing a shop (> 200 m) or changing routes, locationd purges its local retry queue and tells the host to dismiss the prompt.',
    invariants: [
      'Local queue purge runs even when the host socket is offline',
      'Eliminates stale prompts after the location window passes',
    ],
    payload: `{
  "op": "withdraw_interaction",
  "v": 1,
  "agent_id": "location",
  "interaction_id": "f3c18a20-7e44-5b91-a210-91b7c32a881e",
  "reason": "passed_poi"
}`,
  },
  blackboard: {
    label: 'Blackboard',
    channel: 'board.sock',
    direction: 'Outbound Telemetry',
    summary:
      'Publishes only bounded scalar values (enum, float, bool, timestamp) with TTL expiry—no free-text strings allowed.',
    invariants: [
      'Road names and landmarks never touch board.sock',
      'Throttled so stationary ticks never spam the channel',
    ],
    payload: `{
  "op": "board.set_many",
  "v": 1,
  "namespace": "location",
  "values": {
    "motion_state": "moving_guided",
    "vehicle": "two_wheeler",
    "speed_kph": 44.5,
    "eta_min": 14.2,
    "rain_hazard_active": false,
    "hands_free_recommended": true,
    "updated_at": 1795678920
  }
}`,
  },
};

const FRAMING_SPECS = [
  { label: 'Transport', value: 'AF_UNIX · SOCK_STREAM' },
  { label: 'Framing', value: 'UTF-8 JSON + \\n' },
  { label: 'Peer Auth', value: 'SO_PEERCRED (same UID)' },
  { label: 'Lock & Mode', value: 'PID lock · 0600' },
  { label: 'Wire Version', value: 'v: 1 | 2' },
  { label: 'Payload Caps', value: '1 MiB line · 256 KiB args' },
];

const ERROR_MATRIX = [
  { code: 'bad_request', retryable: 'false', meaning: 'Malformed JSON or missing request_id' },
  { code: 'unknown_tool', retryable: 'false', meaning: 'Tool name not declared in AgentCard' },
  { code: 'bad_args', retryable: 'false', meaning: 'Invalid enum, type, or missing required field' },
  { code: 'forbidden', retryable: 'false', meaning: 'Unauthorized or tainted memory mutation' },
  { code: 'refused', retryable: 'false', meaning: 'Unknown alert_id, token, or alias' },
  { code: 'unavailable', retryable: 'true', meaning: 'Routing backend temporarily down' },
  { code: 'internal', retryable: 'true', meaning: 'Unexpected daemon failure' },
  { code: 'unsupported_version', retryable: 'false', meaning: 'Unsupported wire v (returns [1, 2])' },
];

const RUN_MODES = [
  {
    id: 'embedded',
    title: 'Built-in Rust router (no Docker)',
    description: 'Runs straight on your laptop using local SQLite roads.',
    commands: `cargo test --test embedded_router
cargo build --bin locationd
LOCATION_ROUTING_BACKEND=embedded cargo run --bin locationd`,
  },
  {
    id: 'valhalla',
    title: 'Full city map with Valhalla',
    description: 'Swap in Docker Valhalla for city-scale .osm.pbf routing.',
    commands: `docker compose up -d valhalla
cargo run --bin osm_ingest -- --pbf city.osm.pbf --db ./data/location.db
cargo run --bin locationd -- --config config.toml`,
  },
  {
    id: 'http',
    title: 'Phone or script telemetry',
    description: 'Stream live GPS directly to :8765 with a bearer token.',
    commands: `curl -H "Authorization: Bearer $TOKEN" \\
  -X POST http://127.0.0.1:8765/v1/telemetry \\
  -d '{"lat":23.3463,"lon":85.2841,"speed_mps":12.5,"heading_deg":90}'`,
  },
  {
    id: 'uds',
    title: 'Connect a host agent',
    description: 'Mount the three Unix sockets inside one runtime directory.',
    commands: `locationd --config config.toml
# Binds $RUNTIME_DIR/location.sock (mode 0600)
# Connects to agent.sock and board.sock`,
  },
];

const STORY_STEPS = [
  { num: '1', label: 'You ask or drive', detail: 'Say where you are going or set a shopping reminder.' },
  { num: '2', label: 'Local watch runs', detail: 'Checks open shops and road rules on your device.' },
  { num: '3', label: 'Spots a match', detail: 'Finds a store 600 m ahead with only a 3-min detour.' },
  { num: '4', label: 'Asks you once', detail: 'Offers a quick yes/no choice without nagging.' },
  { num: '5', label: 'Updates or drops', detail: 'Adds the stop if yes—clears itself if you drive past.' },
];

/* Designed interactive mini-visual for each capability */
function CapabilityVisual({
  activeId,
  rainOn,
  onToggleRain,
  reachMin,
  onReachMinChange,
  routerMode,
  onRouterModeChange,
}: {
  activeId: CapabilityId;
  rainOn: boolean;
  onToggleRain: () => void;
  reachMin: 5 | 10 | 15;
  onReachMinChange: (m: 5 | 10 | 15) => void;
  routerMode: 'embedded' | 'valhalla';
  onRouterModeChange: (m: 'embedded' | 'valhalla') => void;
}) {
  if (activeId === 'avoid') {
    return (
      <svg viewBox="0 0 420 220" className="w-full h-56" aria-label="Animated detour diagram">
        <rect x="0" y="0" width="420" height="220" fill="none" />
        {/* Background subtle street grid */}
        {[55, 110, 165].map((y) => (
          <line key={y} x1="24" y1={y} x2="396" y2={y} stroke="var(--border-hairline)" strokeWidth="1" />
        ))}
        {[95, 180, 265, 345].map((x) => (
          <line key={x} x1={x} y1="20" x2={x} y2="200" stroke="var(--border-hairline)" strokeWidth="1" />
        ))}
        {/* Blocked direct road */}
        <path
          d="M 55 110 L 365 110"
          stroke="currentColor"
          strokeOpacity="0.22"
          strokeWidth="6"
          strokeLinecap="round"
        />
        {/* Avoid zone circle */}
        <circle
          cx="210"
          cy="110"
          r="30"
          fill="#dc2626"
          fillOpacity="0.14"
          stroke="#dc2626"
          strokeWidth="1.5"
          strokeDasharray="4 4"
        />
        <text x="210" y="114" textAnchor="middle" fill="#dc2626" fontSize="10" fontWeight="600">
          Blocked
        </text>
        {/* Detour route */}
        <path
          d="M 55 110 C 120 110, 130 48, 210 48 C 290 48, 300 110, 365 110"
          fill="none"
          stroke="var(--accent)"
          strokeWidth="5"
          strokeLinecap="round"
          strokeOpacity="0.3"
        />
        <path
          d="M 55 110 C 120 110, 130 48, 210 48 C 290 48, 300 110, 365 110"
          fill="none"
          stroke="var(--accent)"
          strokeWidth="3.5"
          strokeLinecap="round"
          className="diagram-flow"
        />
        <circle cx="55" cy="110" r="8" fill="var(--text-primary)" />
        <text x="55" y="138" textAnchor="middle" fill="var(--text-muted)" fontSize="11">Start</text>
        <circle cx="365" cy="110" r="8" fill="var(--accent)" />
        <text x="365" y="138" textAnchor="middle" fill="var(--text-muted)" fontSize="11">Goal</text>
        <text x="210" y="34" textAnchor="middle" fill="var(--accent)" fontSize="11" fontWeight="600">
          Smooth bypass
        </text>
      </svg>
    );
  }

  if (activeId === 'stops') {
    return (
      <svg viewBox="0 0 420 220" className="w-full h-56" aria-label="Ordered multi-stop route diagram">
        <path
          d="M 48 150 Q 130 150 155 82 T 275 118 T 372 70"
          fill="none"
          stroke="var(--accent)"
          strokeOpacity="0.25"
          strokeWidth="5"
          strokeLinecap="round"
        />
        <path
          d="M 48 150 Q 130 150 155 82 T 275 118 T 372 70"
          fill="none"
          stroke="var(--accent)"
          strokeWidth="3.5"
          strokeLinecap="round"
          className="diagram-flow"
        />
        {/* Origin */}
        <circle cx="48" cy="150" r="8" fill="var(--text-primary)" />
        <text x="48" y="176" textAnchor="middle" fill="var(--text-muted)" fontSize="11">Start</text>
        {/* Stop 1 */}
        <circle cx="155" cy="82" r="14" fill="#dc2626" />
        <text x="155" y="86" textAnchor="middle" fill="#fff" fontSize="12" fontWeight="700">1</text>
        <text x="155" y="56" textAnchor="middle" fill="var(--text-primary)" fontSize="11" fontWeight="600">
          Pharmacy
        </text>
        {/* Stop 2 */}
        <circle cx="275" cy="118" r="14" fill="#db2777" />
        <text x="275" y="122" textAnchor="middle" fill="#fff" fontSize="12" fontWeight="700">2</text>
        <text x="275" y="150" textAnchor="middle" fill="var(--text-primary)" fontSize="11" fontWeight="600">
          Flowers
        </text>
        {/* Goal */}
        <circle cx="372" cy="70" r="10" fill="#15803d" />
        <text x="372" y="96" textAnchor="middle" fill="var(--text-muted)" fontSize="11">Home</text>
      </svg>
    );
  }

  if (activeId === 'rain') {
    return (
      <div className="space-y-3">
        <div className="flex items-center justify-end gap-2">
          <button
            type="button"
            onClick={onToggleRain}
            className={`inline-flex items-center gap-1.5 px-3 py-1.5 rounded-lg text-xs font-medium border transition-colors ${
              rainOn
                ? 'bg-sky-600 text-white border-sky-600'
                : 'bg-[var(--surface)] text-[var(--text-primary)] border-[var(--border-hairline)] hover:bg-[var(--canvas)]'
            }`}
          >
            <CloudRain className="w-3.5 h-3.5" />
            {rainOn ? 'Heavy rain: ON' : 'Simulate rain'}
          </button>
        </div>
        <svg viewBox="0 0 420 180" className="w-full h-44" aria-label="Weather-gated flood detour diagram">
          <path
            d="M 50 96 L 370 96"
            fill="none"
            stroke={rainOn ? '#dc2626' : 'var(--accent)'}
            strokeOpacity={rainOn ? '0.28' : '0.35'}
            strokeWidth="5"
          />
          {rainOn ? (
            <>
              <circle
                cx="210"
                cy="96"
                r="28"
                fill="#0284c7"
                fillOpacity="0.18"
                stroke="#0284c7"
                strokeWidth="1.5"
                strokeDasharray="4 3"
              />
              <text x="210" y="100" textAnchor="middle" fill="#0284c7" fontSize="10" fontWeight="700">
                Flood spot
              </text>
              <path
                d="M 50 96 C 125 96, 135 34, 210 34 C 285 34, 295 96, 370 96"
                fill="none"
                stroke="var(--accent)"
                strokeWidth="3.5"
                strokeLinecap="round"
                className="diagram-flow"
              />
              <text x="210" y="22" textAnchor="middle" fill="var(--accent)" fontSize="11" fontWeight="600">
                Auto-detour active
              </text>
            </>
          ) : (
            <>
              <path
                d="M 50 96 L 370 96"
                fill="none"
                stroke="var(--accent)"
                strokeWidth="3.5"
                strokeLinecap="round"
                className="diagram-flow"
              />
              <text x="210" y="76" textAnchor="middle" fill="var(--text-muted)" fontSize="11">
                Dry road — direct route used
              </text>
            </>
          )}
          <circle cx="50" cy="96" r="7" fill="var(--text-primary)" />
          <circle cx="370" cy="96" r="7" fill="var(--accent)" />
        </svg>
      </div>
    );
  }

  if (activeId === 'radar') {
    return (
      <svg viewBox="0 0 420 220" className="w-full h-56" aria-label="Lookahead corridor radar diagram">
        <path
          d="M 40 120 L 380 120"
          fill="none"
          stroke="var(--border-hairline)"
          strokeWidth="12"
          strokeLinecap="round"
        />
        <path
          d="M 40 120 L 380 120"
          fill="none"
          stroke="var(--accent)"
          strokeWidth="3"
          className="diagram-flow"
        />
        {/* Lookahead cone */}
        <path
          d="M 118 120 L 295 62 L 295 178 Z"
          fill="var(--accent)"
          className="diagram-radar-pulse"
        />
        {/* Rider dot */}
        <circle cx="118" cy="120" r="10" fill="var(--text-primary)" />
        <text x="118" y="152" textAnchor="middle" fill="var(--text-muted)" fontSize="11">You</text>
        {/* Shop detected */}
        <circle cx="255" cy="88" r="11" fill="var(--accent)" />
        <text x="255" y="64" textAnchor="middle" fill="var(--text-primary)" fontSize="11" fontWeight="600">
          Open shop (+3 min)
        </text>
        <text x="255" y="176" textAnchor="middle" fill="var(--text-muted)" fontSize="11">
          Auto-clears if you pass
        </text>
      </svg>
    );
  }

  if (activeId === 'reach') {
    const rOuter = reachMin === 15 ? 88 : reachMin === 10 ? 64 : 40;
    const shops = reachMin === 15 ? 18 : reachMin === 10 ? 11 : 5;
    return (
      <div className="space-y-3">
        <div className="flex items-center justify-end gap-1.5">
          {([5, 10, 15] as const).map((m) => (
            <button
              key={m}
              type="button"
              onClick={() => onReachMinChange(m)}
              className={`px-2.5 py-1 rounded-md text-xs font-mono transition-colors ${
                reachMin === m
                  ? 'bg-teal-700 text-white dark:bg-teal-500 dark:text-slate-950'
                  : 'bg-[var(--surface)] border border-[var(--border-hairline)] text-[var(--text-muted)]'
              }`}
            >
              {m}m
            </button>
          ))}
        </div>
        <svg viewBox="0 0 420 180" className="w-full h-44" aria-label="Time-budget reachability ring">
          <circle
            cx="210"
            cy="92"
            r={rOuter}
            fill="var(--accent)"
            fillOpacity="0.14"
            stroke="var(--accent)"
            strokeWidth="2"
            strokeDasharray="6 4"
            style={{ transition: 'r 220ms ease' }}
          />
          <circle cx="210" cy="92" r="8" fill="var(--text-primary)" />
          {[
            [185, 76],
            [236, 80],
            [196, 112],
            [248, 118],
            [162, 102],
          ].map(([x, y], i) => (
            <circle key={i} cx={x} cy={y} r="4.5" fill="var(--accent)" />
          ))}
          <text
            x="210"
            y="168"
            textAnchor="middle"
            fill="var(--text-primary)"
            fontSize="11"
            fontWeight="600"
          >
            ~{shops} matching places within {reachMin} min
          </text>
        </svg>
      </div>
    );
  }

  return (
    <div className="space-y-4">
      <div className="flex items-center justify-end gap-1.5">
        <button
          type="button"
          onClick={() => onRouterModeChange('embedded')}
          className={`px-3 py-1.5 rounded-md text-xs font-medium transition-colors ${
            routerMode === 'embedded'
              ? 'bg-teal-700 text-white dark:bg-teal-500 dark:text-slate-950'
              : 'bg-[var(--surface)] border border-[var(--border-hairline)] text-[var(--text-muted)]'
          }`}
        >
          Built-in Rust
        </button>
        <button
          type="button"
          onClick={() => onRouterModeChange('valhalla')}
          className={`px-3 py-1.5 rounded-md text-xs font-medium transition-colors ${
            routerMode === 'valhalla'
              ? 'bg-teal-700 text-white dark:bg-teal-500 dark:text-slate-950'
              : 'bg-[var(--surface)] border border-[var(--border-hairline)] text-[var(--text-muted)]'
          }`}
        >
          Valhalla Docker
        </button>
      </div>
      <div className="grid grid-cols-3 gap-3 items-center pt-3">
        <div className="p-3.5 rounded-lg bg-[var(--surface)] border border-[var(--border-hairline)] text-center space-y-1">
          <Database className="w-5 h-5 mx-auto text-teal-700 dark:text-teal-400" />
          <div className="text-xs font-semibold text-[var(--text-primary)]">Local SQLite</div>
          <div className="text-[11px] text-[var(--text-muted)]">Roads &amp; places</div>
        </div>
        <div className="flex items-center justify-center">
          <svg viewBox="0 0 80 20" className="w-full h-5">
            <line
              x1="4"
              y1="10"
              x2="76"
              y2="10"
              stroke="var(--accent)"
              strokeWidth="2.5"
              className="diagram-flow"
            />
          </svg>
        </div>
        <div className="p-3.5 rounded-lg bg-[var(--surface)] border border-teal-600/50 dark:border-teal-400/50 text-center space-y-1">
          <Compass className="w-5 h-5 mx-auto text-teal-700 dark:text-teal-400" />
          <div className="text-xs font-semibold text-[var(--text-primary)]">
            {routerMode === 'embedded' ? 'EmbeddedRouter' : 'Valhalla :8002'}
          </div>
          <div className="text-[11px] text-[var(--text-muted)]">
            {routerMode === 'embedded' ? 'Zero extra setup' : 'City-scale graph'}
          </div>
        </div>
      </div>
      <p className="text-xs text-center text-[var(--text-muted)] pt-2">
        {routerMode === 'embedded'
          ? 'Everything runs in one fast Rust binary directly on your laptop.'
          : 'Attaches a dedicated city routing server with zero changes to your app.'}
      </p>
    </div>
  );
}

export function ArchitecturePanel({ onNavigateTab, onTryPrompt }: ArchitecturePanelProps) {
  const [activeCap, setActiveCap] = useState<CapabilityId>('avoid');
  const [rainOn, setRainOn] = useState(true);
  const [reachMin, setReachMin] = useState<5 | 10 | 15>(10);
  const [routerMode, setRouterMode] = useState<'embedded' | 'valhalla'>('embedded');

  const [activeChannel, setActiveChannel] = useState<ChannelHighlight>('all');
  const [showEngineerDetails, setShowEngineerDetails] = useState(false);
  const [activeProtoTab, setActiveProtoTab] = useState<ProtocolTab>('discovery');
  const [copiedKey, setCopiedKey] = useState<string | null>(null);

  const handleCopy = async (key: string, text: string) => {
    try {
      await navigator.clipboard.writeText(text);
      setCopiedKey(key);
      setTimeout(() => setCopiedKey((prev) => (prev === key ? null : prev)), 1800);
    } catch {
      // Clipboard API may be unavailable in restricted contexts.
    }
  };

  const currentCap = CAPABILITIES.find((c) => c.id === activeCap) ?? CAPABILITIES[0];
  const activeEnvelope = PROTOCOL_ENVELOPES[activeProtoTab];

  const handleCapAction = () => {
    if (currentCap.actionType === 'memory') {
      onNavigateTab('memory');
      return;
    }
    if (currentCap.actionType === 'prompts') {
      onNavigateTab('prompts');
      return;
    }
    const promptObj = ADVANCED_SPATIAL_PROMPTS[currentCap.promptIndex ?? 0];
    if (promptObj) {
      onTryPrompt(promptObj.prompt, currentCap.useRanchi ? RANCHI_ANCHOR_PIN : undefined);
    }
  };

  return (
    <div className="space-y-14 pb-12">
      {/* 1. CLEAN HERO + DESIGNED ANIMATED FLOW DIAGRAM */}
      <section className="grid grid-cols-1 lg:grid-cols-12 gap-10 items-center pb-10 border-b border-[var(--border-hairline)]">
        <div className="lg:col-span-6 space-y-5">
          <h1 className="text-3xl sm:text-4xl font-bold tracking-tight leading-[1.15] text-[var(--text-primary)]">
            A private local map brain built to work beside your assistant.
          </h1>
          <p className="text-base leading-relaxed text-[var(--text-muted)] max-w-[52ch]">
            <span className="font-mono text-[var(--text-primary)]">agent.location</span> handles
            routes, stops, rain detours, and live turn warnings in its own Rust engine—fast, quiet,
            and with no ad networks. Only the chat model and map lookups go online.
          </p>
          <div className="flex flex-wrap items-center gap-4 pt-1">
            <button
              type="button"
              onClick={() => onNavigateTab('map')}
              className="inline-flex items-center gap-2 px-5 py-2.5 text-sm font-medium rounded-lg bg-slate-900 text-white hover:bg-slate-800 dark:bg-teal-500 dark:text-slate-950 dark:hover:bg-teal-400 transition-colors whitespace-nowrap"
            >
              Try live map
              <ArrowRight className="w-4 h-4" />
            </button>
            <button
              type="button"
              onClick={() => {
                setShowEngineerDetails(true);
                document
                  .getElementById('engineer-details')
                  ?.scrollIntoView({ behavior: 'smooth' });
              }}
              className="inline-flex items-center gap-1.5 text-sm font-medium text-[var(--text-muted)] hover:text-[var(--text-primary)] transition-colors whitespace-nowrap"
            >
              Engineer specs
              <ArrowUpRight className="w-4 h-4" />
            </button>
          </div>
        </div>

        {/* Designed Animated Overview Flow SVG */}
        <div className="lg:col-span-6 rounded-xl bg-[var(--surface)] border border-[var(--border-hairline)] p-6">
          <svg
            viewBox="0 0 540 230"
            className="w-full h-auto"
            aria-label="Animated overview showing how your assistant connects to the local map engine"
          >
            {/* Animated paths */}
            <path
              d="M 148 92 L 210 92"
              stroke="var(--accent)"
              strokeWidth="2.5"
              className="diagram-flow"
            />
            <path
              d="M 210 116 L 148 116"
              stroke="var(--text-muted)"
              strokeWidth="2"
              className="diagram-flow-reverse"
            />
            <path
              d="M 332 104 L 392 104"
              stroke="var(--accent)"
              strokeWidth="2.5"
              className="diagram-flow"
            />

            {/* Node 1: You & Assistant */}
            <rect
              x="16"
              y="56"
              width="130"
              height="96"
              rx="12"
              fill="var(--surface-subtle)"
              stroke="var(--border-hairline)"
              strokeWidth="1.5"
            />
            <text
              x="81"
              y="98"
              textAnchor="middle"
              fill="var(--text-primary)"
              fontSize="13"
              fontWeight="600"
            >
              Your Assistant
            </text>
            <text x="81" y="118" textAnchor="middle" fill="var(--text-muted)" fontSize="11">
              Voice or chat
            </text>

            {/* Node 2: Local Map Engine (highlighted) */}
            <rect
              x="210"
              y="40"
              width="122"
              height="128"
              rx="14"
              fill="var(--surface)"
              stroke="var(--accent)"
              strokeWidth="2"
            />
            <circle cx="271" cy="78" r="16" fill="var(--accent)" className="diagram-radar-pulse" />
            <circle cx="271" cy="78" r="5" fill="var(--accent)" />
            <text
              x="271"
              y="114"
              textAnchor="middle"
              fill="var(--text-primary)"
              fontSize="13"
              fontWeight="700"
            >
              Local Engine
            </text>
            <text x="271" y="132" textAnchor="middle" fill="var(--text-muted)" fontSize="10.5">
              Routes · Rules · Radar
            </text>
            <text x="271" y="148" textAnchor="middle" fill="var(--accent)" fontSize="10" fontWeight="600">
              Pure Rust
            </text>

            {/* Node 3: Live Map & Alerts */}
            <rect
              x="394"
              y="56"
              width="130"
              height="96"
              rx="12"
              fill="var(--surface-subtle)"
              stroke="var(--border-hairline)"
              strokeWidth="1.5"
            />
            <text
              x="459"
              y="98"
              textAnchor="middle"
              fill="var(--text-primary)"
              fontSize="13"
              fontWeight="600"
            >
              Map &amp; Alerts
            </text>
            <text x="459" y="118" textAnchor="middle" fill="var(--text-muted)" fontSize="11">
              Turns · Stops · Safety
            </text>

            {/* Clean small captions */}
            <text x="179" y="82" textAnchor="middle" fill="var(--accent)" fontSize="9.5" fontWeight="600">
              ask
            </text>
            <text x="179" y="132" textAnchor="middle" fill="var(--text-muted)" fontSize="9.5">
              reply
            </text>
            <text x="363" y="92" textAnchor="middle" fill="var(--accent)" fontSize="9.5" fontWeight="600">
              live
            </text>

            {/* Subtle legend row */}
            <text x="270" y="206" textAnchor="middle" fill="var(--text-muted)" fontSize="11">
              Routing runs in the engine · No ad tracking · Chat uses the Gemini API
            </text>
          </svg>
        </div>
      </section>

      {/* 2. INTERACTIVE CAPABILITY EXPLORER (short, visual, clickable!) */}
      <section className="space-y-6">
        <div className="space-y-1">
          <h2 className="text-2xl font-semibold tracking-tight text-[var(--text-primary)]">
            What you can do with it
          </h2>
          <p className="text-sm text-[var(--text-muted)]">
            Pick a feature below to see how it behaves.
          </p>
        </div>

        <div className="grid grid-cols-1 lg:grid-cols-12 gap-8 items-stretch">
          {/* Short Interactive List */}
          <div className="lg:col-span-5 divide-y divide-[var(--border-hairline)] border-t border-b border-[var(--border-hairline)]">
            {CAPABILITIES.map((cap) => {
              const Icon = cap.icon;
              const active = activeCap === cap.id;
              return (
                <button
                  key={cap.id}
                  type="button"
                  onClick={() => setActiveCap(cap.id)}
                  className={`w-full py-3.5 px-3 text-left flex items-center gap-3.5 transition-colors ${
                    active
                      ? 'bg-[var(--surface-subtle)] text-[var(--text-primary)]'
                      : 'hover:bg-[var(--surface-subtle)]/50 text-[var(--text-muted)]'
                  }`}
                >
                  <Icon
                    className={`w-4 h-4 shrink-0 ${
                      active ? 'text-teal-700 dark:text-teal-400' : 'text-[var(--text-muted)]'
                    }`}
                  />
                  <div className="min-w-0 flex-1">
                    <div
                      className={`text-sm font-semibold ${
                        active ? 'text-[var(--text-primary)]' : 'text-[var(--text-primary)]'
                      }`}
                    >
                      {cap.title}
                    </div>
                    <div className="text-xs text-[var(--text-muted)] truncate">{cap.shortLine}</div>
                  </div>
                </button>
              );
            })}
          </div>

          {/* Animated Visual Preview Stage */}
          <div className="lg:col-span-7 rounded-xl bg-[var(--surface)] border border-[var(--border-hairline)] p-6 flex flex-col justify-between gap-5">
            <CapabilityVisual
              activeId={activeCap}
              rainOn={rainOn}
              onToggleRain={() => setRainOn((v) => !v)}
              reachMin={reachMin}
              onReachMinChange={setReachMin}
              routerMode={routerMode}
              onRouterModeChange={setRouterMode}
            />

            <div className="pt-4 border-t border-[var(--border-hairline)] flex flex-wrap items-center justify-between gap-4">
              <p className="text-sm text-[var(--text-muted)] max-w-[46ch] leading-relaxed">
                {currentCap.benefit}
              </p>
              <button
                type="button"
                onClick={handleCapAction}
                className="inline-flex items-center gap-1.5 text-xs font-semibold text-teal-700 dark:text-teal-400 hover:underline underline-offset-4 whitespace-nowrap shrink-0"
              >
                {currentCap.ctaLabel}
                <ArrowRight className="w-3.5 h-3.5" />
              </button>
            </div>
          </div>
        </div>
      </section>

      {/* 3. CLEAR DESIGNED UNIX SOCKET & HOST-AGENT PROTOCOL DIAGRAM */}
      <section className="space-y-6">
        <div className="flex flex-wrap items-end justify-between gap-4">
          <div className="space-y-1">
            <h2 className="text-2xl font-semibold tracking-tight text-[var(--text-primary)]">
              How the three private channels talk
            </h2>
            <p className="text-sm text-[var(--text-muted)]">
              Click a channel filter to trace live messages moving between your assistant and the
              local map engine.
            </p>
          </div>

          <div className="flex items-center gap-1 p-1 rounded-lg bg-[var(--surface-subtle)] border border-[var(--border-hairline)]">
            {(
              [
                { id: 'all', label: 'All' },
                { id: 'request', label: 'Requests' },
                { id: 'alert', label: 'Alerts' },
                { id: 'live', label: 'Live state' },
              ] as const
            ).map((opt) => (
              <button
                key={opt.id}
                type="button"
                onClick={() => setActiveChannel(opt.id)}
                className={`px-3 py-1 text-xs font-medium rounded-md transition-colors whitespace-nowrap ${
                  activeChannel === opt.id
                    ? 'bg-[var(--surface)] text-[var(--text-primary)] shadow-sm'
                    : 'text-[var(--text-muted)] hover:text-[var(--text-primary)]'
                }`}
              >
                {opt.label}
              </button>
            ))}
          </div>
        </div>

        {/* Designed SVG Protocol Architecture Diagram */}
        <div className="rounded-xl bg-[var(--surface)] border border-[var(--border-hairline)] p-5 sm:p-8 overflow-x-auto">
          <svg
            viewBox="0 0 760 280"
            className="w-full min-w-[620px] h-auto"
            aria-label="Three-socket Unix domain socket architecture diagram"
          >
            {/* Top Node: Host Conversation Agent */}
            <rect
              x="210"
              y="14"
              width="340"
              height="68"
              rx="12"
              fill="var(--surface-subtle)"
              stroke="var(--border-hairline)"
              strokeWidth="1.5"
            />
            <text
              x="380"
              y="44"
              textAnchor="middle"
              fill="var(--text-primary)"
              fontSize="14"
              fontWeight="700"
            >
              Host Conversation Agent
            </text>
            <text x="380" y="63" textAnchor="middle" fill="var(--text-muted)" fontSize="11">
              Owns chat, voice, user approvals &amp; notifications
            </text>

            {/* Bottom-Left / Center Node: Pure-Rust locationd */}
            <rect
              x="170"
              y="186"
              width="250"
              height="76"
              rx="12"
              fill="var(--surface)"
              stroke="var(--accent)"
              strokeWidth="2"
            />
            <text
              x="295"
              y="218"
              textAnchor="middle"
              fill="var(--text-primary)"
              fontSize="14"
              fontWeight="700"
            >
              locationd (Rust core)
            </text>
            <text x="295" y="238" textAnchor="middle" fill="var(--text-muted)" fontSize="11">
              Routing · Radar · Saved rules · SQLite
            </text>

            {/* Bottom-Right Node: Shared State Board */}
            <rect
              x="510"
              y="186"
              width="210"
              height="76"
              rx="12"
              fill="var(--surface-subtle)"
              stroke="var(--border-hairline)"
              strokeWidth="1.5"
            />
            <text
              x="615"
              y="218"
              textAnchor="middle"
              fill="var(--text-primary)"
              fontSize="14"
              fontWeight="700"
            >
              Live State Board
            </text>
            <text x="615" y="238" textAnchor="middle" fill="var(--text-muted)" fontSize="11">
              Speed, ETA &amp; rain flag (no text)
            </text>

            {/* Channel 1: location.sock (Inbound Requests) */}
            <g opacity={activeChannel === 'all' || activeChannel === 'request' ? 1 : 0.18}>
              <path
                d="M 270 82 L 240 186"
                stroke="var(--accent)"
                strokeWidth="3"
                className="diagram-flow"
              />
              <rect
                x="62"
                y="112"
                width="172"
                height="42"
                rx="8"
                fill="var(--surface)"
                stroke="var(--accent)"
                strokeWidth="1.2"
              />
              <text x="148" y="130" textAnchor="middle" fill="var(--accent)" fontSize="11" fontFamily="JetBrains Mono, monospace" fontWeight="600">
                location.sock
              </text>
              <text x="148" y="145" textAnchor="middle" fill="var(--text-muted)" fontSize="10">
                1. Questions &amp; route commands
              </text>
            </g>

            {/* Channel 2: agent.sock (Outbound Proactive Alerts) */}
            <g opacity={activeChannel === 'all' || activeChannel === 'alert' ? 1 : 0.18}>
              <path
                d="M 340 186 L 395 82"
                stroke="#d97706"
                strokeWidth="3"
                className="diagram-flow"
              />
              <rect
                x="358"
                y="112"
                width="172"
                height="42"
                rx="8"
                fill="var(--surface)"
                stroke="#d97706"
                strokeWidth="1.2"
              />
              <text x="444" y="130" textAnchor="middle" fill="#d97706" fontSize="11" fontFamily="JetBrains Mono, monospace" fontWeight="600">
                agent.sock
              </text>
              <text x="444" y="145" textAnchor="middle" fill="var(--text-muted)" fontSize="10">
                2. Proactive alerts &amp; asks
              </text>
            </g>

            {/* Channel 3: board.sock (Typed Live State) */}
            <g opacity={activeChannel === 'all' || activeChannel === 'live' ? 1 : 0.18}>
              <path
                d="M 420 224 L 510 224"
                stroke="#64748b"
                strokeWidth="3"
                className="diagram-flow"
              />
              <text x="465" y="212" textAnchor="middle" fill="var(--text-primary)" fontSize="10.5" fontFamily="JetBrains Mono, monospace" fontWeight="600">
                board.sock
              </text>
              <text x="465" y="242" textAnchor="middle" fill="var(--text-muted)" fontSize="9.5">
                3. Live numbers
              </text>
            </g>

            {/* Optional Phone GPS Intake chip */}
            <g opacity={activeChannel === 'all' || activeChannel === 'live' ? 1 : 0.25}>
              <rect
                x="20"
                y="200"
                width="102"
                height="48"
                rx="8"
                fill="var(--surface-subtle)"
                stroke="var(--border-hairline)"
                strokeWidth="1.2"
              />
              <text x="71" y="221" textAnchor="middle" fill="var(--text-primary)" fontSize="11" fontWeight="600">
                Phone GPS
              </text>
              <text x="71" y="236" textAnchor="middle" fill="var(--text-muted)" fontSize="9.5" fontFamily="JetBrains Mono, monospace">
                :8765
              </text>
              <path
                d="M 122 224 L 170 224"
                stroke="var(--accent)"
                strokeWidth="2"
                className="diagram-flow"
              />
            </g>
          </svg>

          {/* Concise 3-item Plain English Key */}
          <div className="mt-6 pt-5 border-t border-[var(--border-hairline)] grid grid-cols-1 md:grid-cols-3 gap-5 text-xs">
            <div className="flex items-start gap-2.5">
              <MessageSquare className="w-4 h-4 text-teal-700 dark:text-teal-400 mt-0.5 shrink-0" />
              <div>
                <div className="font-semibold text-[var(--text-primary)]">Ask &amp; answer</div>
                <p className="text-[var(--text-muted)] mt-0.5">
                  Routes, stops, saved places, and snapshots over <span className="font-mono">location.sock</span>.
                </p>
              </div>
            </div>
            <div className="flex items-start gap-2.5">
              <Bell className="w-4 h-4 text-amber-600 dark:text-amber-400 mt-0.5 shrink-0" />
              <div>
                <div className="font-semibold text-[var(--text-primary)]">Heads-up alerts</div>
                <p className="text-[var(--text-muted)] mt-0.5">
                  Turn cues, hazards, and shop prompts pushed safely on <span className="font-mono">agent.sock</span>.
                </p>
              </div>
            </div>
            <div className="flex items-start gap-2.5">
              <Navigation className="w-4 h-4 text-[var(--text-muted)] mt-0.5 shrink-0" />
              <div>
                <div className="font-semibold text-[var(--text-primary)]">Quiet background stats</div>
                <p className="text-[var(--text-muted)] mt-0.5">
                  Only simple speed, ETA, and rain flags go to <span className="font-mono">board.sock</span>.
                </p>
              </div>
            </div>
          </div>
        </div>
      </section>

      {/* 4. SHORT REAL-LIFE STORY STRIP */}
      <section className="space-y-4">
        <h2 className="text-xl font-semibold tracking-tight text-[var(--text-primary)]">
          Example: picking up groceries on the ride home
        </h2>
        <div className="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-5 gap-4">
          {STORY_STEPS.map((item) => (
            <div
              key={item.num}
              className="pt-3 border-t border-[var(--border-hairline)] space-y-1"
            >
              <div className="font-mono text-xs text-teal-700 dark:text-teal-400">
                0{item.num}.
              </div>
              <div className="text-sm font-semibold text-[var(--text-primary)]">{item.label}</div>
              <p className="text-xs text-[var(--text-muted)] leading-relaxed">{item.detail}</p>
            </div>
          ))}
        </div>
      </section>

      {/* 5. OPTIONAL ENGINEER DEEP DIVE (Collapsed by default so regular users stay uncluttered!) */}
      <section id="engineer-details" className="space-y-5">
        <button
          type="button"
          onClick={() => setShowEngineerDetails((v) => !v)}
          className="w-full px-6 py-4 rounded-xl bg-[var(--surface)] border border-[var(--border-hairline)] flex items-center justify-between gap-4 hover:bg-[var(--surface-subtle)]/60 transition-colors text-left"
        >
          <div className="flex items-center gap-3">
            <ShieldCheck className="w-5 h-5 text-teal-700 dark:text-teal-400 shrink-0" />
            <div>
              <div className="text-sm font-semibold text-[var(--text-primary)]">
                For engineers: socket framing, wire protocols &amp; error codes
              </div>
              <div className="text-xs text-[var(--text-muted)] mt-0.5">
                Optional deep dive — SO_PEERCRED security, payload caps, JSON envelopes, and error table.
              </div>
            </div>
          </div>
          <span className="inline-flex items-center gap-1 text-xs font-medium text-teal-700 dark:text-teal-400 whitespace-nowrap shrink-0">
            {showEngineerDetails ? 'Hide details' : 'Show details'}
            {showEngineerDetails ? (
              <ChevronUp className="w-4 h-4" />
            ) : (
              <ChevronDown className="w-4 h-4" />
            )}
          </span>
        </button>

        {showEngineerDetails && (
          <div className="space-y-6 pt-2">
            {/* Low-Level Framing Spec Strip */}
            <div className="grid grid-cols-2 sm:grid-cols-3 lg:grid-cols-6 gap-3">
              {FRAMING_SPECS.map((spec) => (
                <div
                  key={spec.label}
                  className="p-3.5 rounded-lg bg-[var(--surface)] border border-[var(--border-hairline)] space-y-1"
                >
                  <div className="text-[11px] text-[var(--text-muted)]">{spec.label}</div>
                  <div className="font-mono text-xs font-semibold text-[var(--text-primary)]">
                    {spec.value}
                  </div>
                </div>
              ))}
            </div>

            {/* Interactive Host-Agent Protocol Envelope Explorer */}
            <div className="bg-[var(--surface)] border border-[var(--border-hairline)] rounded-lg overflow-hidden">
              <div className="px-5 py-3.5 border-b border-[var(--border-hairline)] flex flex-wrap items-center justify-between gap-3">
                <div className="flex flex-wrap items-center gap-1 p-1 bg-[var(--surface-subtle)] rounded-md">
                  {(Object.keys(PROTOCOL_ENVELOPES) as ProtocolTab[]).map((tabKey) => {
                    const active = activeProtoTab === tabKey;
                    return (
                      <button
                        key={tabKey}
                        type="button"
                        onClick={() => setActiveProtoTab(tabKey)}
                        className={`px-3 py-1 text-xs font-medium rounded transition-colors whitespace-nowrap shrink-0 ${
                          active
                            ? 'bg-[var(--surface)] text-[var(--text-primary)] border border-[var(--border-hairline)]'
                            : 'text-[var(--text-muted)] hover:text-[var(--text-primary)]'
                        }`}
                      >
                        {PROTOCOL_ENVELOPES[tabKey].label}
                      </button>
                    );
                  })}
                </div>
                <span className="text-xs font-mono text-[var(--text-muted)]">
                  {activeEnvelope.channel} · {activeEnvelope.direction}
                </span>
              </div>

              <div className="grid grid-cols-1 lg:grid-cols-12 divide-y lg:divide-y-0 lg:divide-x divide-[var(--border-hairline)]">
                <div className="lg:col-span-5 p-5 space-y-3">
                  <h3 className="text-sm font-semibold text-[var(--text-primary)]">
                    {activeEnvelope.label} frame contract
                  </h3>
                  <p className="text-xs leading-relaxed text-[var(--text-muted)]">
                    {activeEnvelope.summary}
                  </p>
                  <ul className="space-y-1.5 pt-2 border-t border-[var(--border-hairline)] text-xs text-[var(--text-muted)]">
                    {activeEnvelope.invariants.map((inv) => (
                      <li key={inv} className="flex items-start gap-2">
                        <span className="font-mono text-teal-700 dark:text-teal-400">-</span>
                        <span>{inv}</span>
                      </li>
                    ))}
                  </ul>
                </div>

                <div className="lg:col-span-7 bg-[var(--surface-subtle)] p-5">
                  <div className="flex items-center justify-between pb-2.5">
                    <span className="font-mono text-[11px] text-[var(--text-muted)]">
                      wire_envelope.jsonl
                    </span>
                    <button
                      type="button"
                      onClick={() =>
                        void handleCopy(`proto-${activeProtoTab}`, activeEnvelope.payload)
                      }
                      className="inline-flex items-center gap-1 px-2.5 py-1 text-[11px] font-medium rounded border border-[var(--border-hairline)] bg-[var(--surface)] text-[var(--text-primary)]"
                    >
                      {copiedKey === `proto-${activeProtoTab}` ? (
                        <>
                          <Check className="w-3 h-3 text-teal-600 dark:text-teal-400" />
                          Copied
                        </>
                      ) : (
                        <>
                          <Copy className="w-3 h-3" />
                          Copy
                        </>
                      )}
                    </button>
                  </div>
                  <pre className="font-mono text-xs leading-relaxed text-[var(--text-primary)] overflow-x-auto">
                    {activeEnvelope.payload}
                  </pre>
                </div>
              </div>
            </div>

            {/* Error Semantics Table */}
            <div className="bg-[var(--surface)] border border-[var(--border-hairline)] rounded-lg overflow-hidden">
              <div className="overflow-x-auto">
                <table className="w-full text-left text-xs">
                  <thead className="bg-[var(--surface-subtle)] border-b border-[var(--border-hairline)] text-[var(--text-muted)]">
                    <tr>
                      <th className="px-5 py-2.5 font-medium">error_code</th>
                      <th className="px-5 py-2.5 font-medium">retryable</th>
                      <th className="px-5 py-2.5 font-medium">Meaning</th>
                    </tr>
                  </thead>
                  <tbody className="divide-y divide-[var(--border-hairline)]">
                    {ERROR_MATRIX.map((row) => (
                      <tr key={row.code}>
                        <td className="px-5 py-2 font-mono text-[var(--text-primary)]">
                          {row.code}
                        </td>
                        <td className="px-5 py-2 font-mono text-[var(--text-muted)]">
                          {row.retryable}
                        </td>
                        <td className="px-5 py-2 text-[var(--text-muted)]">{row.meaning}</td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            </div>
          </div>
        )}
      </section>

      {/* 6. HOW TO RUN & INTEGRATE IT (Kept clean & intact as requested!) */}
      <section className="space-y-5">
        <div className="space-y-1">
          <h2 className="text-2xl font-semibold tracking-tight text-[var(--text-primary)]">
            How to run &amp; integrate it
          </h2>
          <p className="text-sm text-[var(--text-muted)]">
            Start locally on your laptop in seconds or connect full city routing.
          </p>
        </div>

        <div className="grid grid-cols-1 md:grid-cols-2 gap-5">
          {RUN_MODES.map((mode) => (
            <div
              key={mode.id}
              className="bg-[var(--surface)] border border-[var(--border-hairline)] rounded-lg p-5 flex flex-col justify-between gap-4"
            >
              <div className="space-y-1">
                <h3 className="text-sm font-semibold text-[var(--text-primary)]">{mode.title}</h3>
                <p className="text-xs text-[var(--text-muted)]">{mode.description}</p>
              </div>
              <div className="bg-[var(--surface-subtle)] border border-[var(--border-hairline)] rounded-md p-3.5 relative">
                <button
                  type="button"
                  onClick={() => void handleCopy(`mode-${mode.id}`, mode.commands)}
                  className="absolute top-2.5 right-2.5 inline-flex items-center gap-1 px-2 py-1 text-[11px] font-medium rounded border border-[var(--border-hairline)] bg-[var(--surface)] text-[var(--text-muted)] hover:text-[var(--text-primary)]"
                >
                  {copiedKey === `mode-${mode.id}` ? (
                    <>
                      <Check className="w-3 h-3 text-teal-600 dark:text-teal-400" />
                      Copied
                    </>
                  ) : (
                    <>
                      <Copy className="w-3 h-3" />
                      Copy
                    </>
                  )}
                </button>
                <pre className="font-mono text-[11px] leading-relaxed text-[var(--text-primary)] pr-16 overflow-x-auto">
                  {mode.commands}
                </pre>
              </div>
            </div>
          ))}
        </div>
      </section>

      {/* Quiet Project Footer */}
      <footer className="border-t border-[var(--border-hairline)] pt-6 flex flex-wrap items-center justify-between gap-4 text-xs text-[var(--text-muted)]">
        <span className="font-display font-semibold text-[var(--text-primary)]">
          agent.location
        </span>
        <div className="flex items-center gap-5">
          <button
            type="button"
            onClick={() => onNavigateTab('map')}
            className="hover:text-[var(--text-primary)] transition-colors"
          >
            Map &amp; Agent
          </button>
          <button
            type="button"
            onClick={() => onNavigateTab('memory')}
            className="hover:text-[var(--text-primary)] transition-colors"
          >
            Memory
          </button>
          <button
            type="button"
            onClick={() => onNavigateTab('protocols')}
            className="hover:text-[var(--text-primary)] transition-colors"
          >
            Protocols
          </button>
          <button
            type="button"
            onClick={() => onNavigateTab('prompts')}
            className="hover:text-[var(--text-primary)] transition-colors"
          >
            Prompts
          </button>
        </div>
      </footer>
    </div>
  );
}
