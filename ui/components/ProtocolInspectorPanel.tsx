import { useMemo, useState } from 'react';
import {
  ArrowLeft,
  ArrowLeftRight,
  ArrowRight,
  ChevronDown,
  ChevronRight,
  Compass,
  Lock,
  Radio,
} from 'lucide-react';
import type { AmbientContext, SpatialResult, WireFrame, WorkbenchState } from '../types';

interface ProtocolInspectorPanelProps {
  runtime: WorkbenchState['runtime'];
  agentCard: Record<string, unknown> | null;
  boardState: Record<string, unknown>;
  snapshot: AmbientContext;
  activeRoute: SpatialResult | null;
  wireLog: WireFrame[];
}

type ChannelFilter = 'all' | WireFrame['channel'];

interface ParsedTool {
  name: string;
  description: string;
  claim: string;
  offered: boolean;
  risk: string;
  actions: string[];
  paramsCount: number;
  wiredInHost: boolean;
}

const HOST_DISPATCHED_TOOLS = new Set(['execute', 'memory', 'watch', 'snapshot', 'resolve_alert']);

const SHORT_TOOL_ROLE: Record<string, string> = {
  execute: 'Plan routes, ETA, nearby, isochrones & history',
  resolve_disambiguation: 'Pick the right match when a place is ambiguous',
  compare_candidates: 'Compare two saved routes side by side',
  select_candidate: 'Lock in a route and start guidance',
  snapshot: 'Read road, speed, heading & next turn',
  memory: 'Store saved places, avoid rules & geofences',
  watch: 'Monitor categories along your corridor',
  resolve_alert: 'Record approve / skip / expire for alerts',
};

const CHANNEL_ROWS: Array<{
  key: WireFrame['channel'];
  title: string;
  from: string;
  to: string;
  bidirectional?: boolean;
  role: string;
}> = [
  {
    key: 'location.sock',
    title: 'location.sock',
    from: 'Host Agent',
    to: 'locationd',
    bidirectional: true,
    role: 'Discovery manifest and tool calls with JSON-schema filtering and idempotency.',
  },
  {
    key: 'agent.sock',
    title: 'agent.sock',
    from: 'locationd',
    to: 'Host Agent',
    role: 'Startup registration (agent_offer), proactive notices, questions, and withdrawals.',
  },
  {
    key: 'board.sock',
    title: 'board.sock',
    from: 'locationd',
    to: 'State Board',
    role: 'Publishes typed ambient scalars (motion, speed, vehicle, ETA, rain, hands-free).',
  },
  {
    key: 'telemetry_http',
    title: 'POST /v1/telemetry',
    from: 'Map / Device',
    to: 'locationd',
    role: 'Authenticated HTTP ingress for GPS fixes, speed, heading, and vehicle hints.',
  },
];

function compassLabel(deg: number): string {
  const dirs = ['N', 'NE', 'E', 'SE', 'S', 'SW', 'W', 'NW'];
  const norm = ((deg % 360) + 360) % 360;
  return `${dirs[Math.round(norm / 45) % 8]} · ${Math.round(norm)}°`;
}

function isPollingFrame(frame: WireFrame): boolean {
  if (frame.channel !== 'location.sock') return false;
  const s = frame.summary.toLowerCase();
  if (s.includes('snapshot')) return true;
  if (s.includes('watch') || s.includes('memory')) {
    const p = frame.payload as Record<string, unknown> | null;
    const args = p?.args as Record<string, unknown> | undefined;
    const result = p?.result as Record<string, unknown> | undefined;
    if (args?.op === 'list' || result?.op === 'list') return true;
  }
  return false;
}

function formatEventDetails(frame: WireFrame): {
  title: string;
  detail: string;
  status: string;
  isError: boolean;
} {
  const payload =
    frame.payload && typeof frame.payload === 'object'
      ? (frame.payload as Record<string, unknown>)
      : {};
  const isError = payload.ok === false;
  const errorCode = typeof payload.error_code === 'string' ? payload.error_code : undefined;

  if (frame.channel === 'telemetry_http') {
    const speedMps = typeof payload.speed_mps === 'number' ? payload.speed_mps : 0;
    const lat = typeof payload.lat === 'number' ? payload.lat.toFixed(4) : null;
    const lon = typeof payload.lon === 'number' ? payload.lon.toFixed(4) : null;
    return {
      title: 'Telemetry fix sent',
      detail:
        lat && lon
          ? `${lat}, ${lon} · ${Math.round(speedMps * 3.6)} km/h`
          : `${Math.round(speedMps * 3.6)} km/h`,
      status: isError ? errorCode || 'error' : 'accepted',
      isError,
    };
  }

  if (frame.channel === 'board.sock') {
    const values =
      payload.values && typeof payload.values === 'object'
        ? (payload.values as Record<string, unknown>)
        : {};
    const motion = String(values.motion_state ?? 'update').toLowerCase();
    const speed = typeof values.speed_kph === 'number' ? `${Math.round(values.speed_kph)} km/h` : null;
    return {
      title: 'Board state updated',
      detail: [motion, speed].filter(Boolean).join(' · '),
      status: 'set_many',
      isError,
    };
  }

  if (frame.channel === 'agent.sock') {
    const op = String(payload.op ?? '');
    if (op === 'agent_offer') {
      return {
        title: 'Engine registered',
        detail: `agent_id: ${String(payload.agent_id ?? 'location')}`,
        status: 'agent_offer',
        isError: false,
      };
    }
    if (op === 'withdraw_interaction') {
      return {
        title: 'Alert withdrawn',
        detail: String(payload.reason ?? 'expired'),
        status: 'withdraw',
        isError: false,
      };
    }
    const event = String(payload.event ?? 'notification');
    return {
      title: op === 'ask' ? 'Proactive prompt requested' : 'Passive notice pushed',
      detail: `${event}${payload.title ? ` · ${String(payload.title)}` : ''}`,
      status: op || 'event',
      isError: false,
    };
  }

  const op = String(payload.op ?? '');
  const tool = typeof payload.tool === 'string' ? payload.tool : undefined;
  const args =
    payload.args && typeof payload.args === 'object'
      ? (payload.args as Record<string, unknown>)
      : undefined;
  const result =
    payload.result && typeof payload.result === 'object'
      ? (payload.result as Record<string, unknown>)
      : undefined;

  if (op === 'agent.describe') {
    return {
      title: 'Protocol capability discovery',
      detail: 'Requested AgentCard manifest',
      status: 'describe',
      isError,
    };
  }
  if (payload.card && typeof payload.card === 'object') {
    const cardTools = Array.isArray((payload.card as Record<string, unknown>).tools)
      ? ((payload.card as Record<string, unknown>).tools as unknown[]).length
      : 0;
    return {
      title: 'AgentCard returned',
      detail: `${cardTools} declared protocol tools`,
      status: 'ok',
      isError: false,
    };
  }

  if (frame.direction === 'outbound' && tool) {
    const subOp = String(args?.action ?? args?.op ?? '').trim();
    const target =
      typeof args?.destination === 'string'
        ? ` → ${args.destination}`
        : typeof args?.target === 'string'
          ? ` · ${args.target}`
          : '';
    return {
      title: subOp ? `Call ${tool} (${subOp})` : `Call ${tool}`,
      detail: `${String(payload.request_id ?? '')}${target}`.trim() || 'Sent over location.sock',
      status: 'request',
      isError: false,
    };
  }

  const match = frame.summary.match(/agent\.call\s*·\s*([a-z_]+)/i);
  const replyTool = match?.[1] ?? tool ?? 'call';
  const replyDetail =
    typeof result?.summary === 'string'
      ? result.summary
      : typeof result?.message === 'string'
        ? result.message
        : Array.isArray(result?.entries)
          ? `${result.entries.length} entries, ${Array.isArray(result?.geofences) ? result.geofences.length : 0} geofences`
          : Array.isArray(result?.watches)
            ? `${result.watches.length} active watches`
            : typeof result?.motion_state === 'string'
              ? `${result.motion_state.toLowerCase()} · ${Math.round(Number(result.speed_kph ?? 0))} km/h`
              : isError
                ? String(payload.error ?? errorCode ?? 'Request failed')
                : 'Completed';

  return {
    title: `Reply from ${replyTool}`,
    detail: replyDetail,
    status: isError ? errorCode || 'error' : 'ok',
    isError,
  };
}

function formatClockTime(ts: number): string {
  return new Date(ts).toLocaleTimeString([], {
    hour12: false,
    hour: '2-digit',
    minute: '2-digit',
    second: '2-digit',
  });
}

export function ProtocolInspectorPanel({
  runtime,
  agentCard,
  boardState,
  snapshot,
  activeRoute,
  wireLog,
}: ProtocolInspectorPanelProps) {
  const [channelFilter, setChannelFilter] = useState<ChannelFilter>('all');
  const [hidePolls, setHidePolls] = useState(true);
  const [expandedFrameId, setExpandedFrameId] = useState<string | null>(null);
  const [selectedToolName, setSelectedToolName] = useState<string>('execute');
  const [showEndpoints, setShowEndpoints] = useState(false);

  const parsedTools = useMemo<ParsedTool[]>(() => {
    const rawTools = Array.isArray(agentCard?.tools)
      ? (agentCard.tools as Array<Record<string, unknown>>)
      : [];
    const rawClaims = Array.isArray(agentCard?.claims)
      ? (agentCard.claims as Array<Record<string, unknown>>)
      : [];
    const claimByTool = new Map<string, string>();
    for (const c of rawClaims) {
      if (typeof c.tool === 'string' && typeof c.category === 'string') {
        claimByTool.set(c.tool, c.category);
      }
    }
    return rawTools.map((t) => {
      const name = String(t.name ?? '');
      const params =
        t.parameters && typeof t.parameters === 'object'
          ? (t.parameters as Record<string, unknown>)
          : {};
      const props =
        params.properties && typeof params.properties === 'object'
          ? (params.properties as Record<string, Record<string, unknown>>)
          : {};
      const actionEnum = Array.isArray(props.action?.enum)
        ? (props.action.enum as unknown[]).map(String)
        : Array.isArray(props.op?.enum)
          ? (props.op.enum as unknown[]).map(String)
          : Array.isArray(props.outcome?.enum)
            ? (props.outcome.enum as unknown[]).map(String)
            : [];
      return {
        name,
        description: String(t.description ?? ''),
        claim: claimByTool.get(name) ?? '—',
        offered: t.offered !== false,
        risk: String(t.min_risk ?? 'low').replaceAll('_', ' '),
        actions: actionEnum,
        paramsCount: Object.keys(props).length,
        wiredInHost: HOST_DISPATCHED_TOOLS.has(name),
      };
    });
  }, [agentCard]);

  const toolByName = useMemo(() => {
    const m = new Map<string, ParsedTool>();
    for (const t of parsedTools) m.set(t.name, t);
    return m;
  }, [parsedTools]);

  const selectedTool = toolByName.get(selectedToolName) ?? parsedTools[0] ?? null;

  const counts = useMemo(() => {
    const out: Record<WireFrame['channel'], number> = {
      'location.sock': 0,
      'agent.sock': 0,
      'board.sock': 0,
      telemetry_http: 0,
    };
    let polls = 0;
    for (const f of wireLog) {
      out[f.channel] = (out[f.channel] ?? 0) + 1;
      if (isPollingFrame(f)) polls += 1;
    }
    return { ...out, polls };
  }, [wireLog]);

  const visibleFrames = useMemo(() => {
    return wireLog.filter((f) => {
      if (channelFilter !== 'all' && f.channel !== channelFilter) return false;
      if (hidePolls && isPollingFrame(f)) return false;
      return true;
    });
  }, [wireLog, channelFilter, hidePolls]);

  const boardEntries = Object.entries(boardState).filter(([k]) => !k.startsWith('_'));
  const motionState = String(boardState.motion_state ?? 'stationary').toLowerCase();
  const speedKph = typeof boardState.speed_kph === 'number' ? Math.round(boardState.speed_kph) : 0;
  const vehicle = String(boardState.vehicle ?? 'two_wheeler').replaceAll('_', ' ');
  const etaMin =
    typeof boardState.eta_min === 'number' ? `${Math.round(boardState.eta_min)} min` : '—';
  const rainActive = Boolean(boardState.rain_hazard_active);
  const handsFree = Boolean(boardState.hands_free_recommended);
  const contractVer = agentCard?.contract ? `v${String(agentCard.contract)}` : 'v1';

  const renderToolNode = (toolName: string) => {
    const tool = toolByName.get(toolName);
    if (!tool) return null;
    const isSelected = selectedTool?.name === tool.name;
    const statusText = !tool.offered
      ? 'Internal'
      : tool.wiredInHost
        ? 'Active'
        : 'Declared';
    const statusDot = !tool.offered
      ? 'bg-[var(--text-muted)]'
      : tool.wiredInHost
        ? 'bg-teal-600 dark:bg-teal-400'
        : 'bg-amber-500';

    return (
      <button
        key={tool.name}
        type="button"
        onClick={() => setSelectedToolName(tool.name)}
        className={`w-full text-left rounded-lg border p-3.5 transition-colors ${
          isSelected
            ? 'border-teal-700 dark:border-teal-400 bg-[var(--surface-subtle)]'
            : 'border-[var(--border-hairline)] bg-[var(--surface)] hover:bg-[var(--surface-subtle)]/70'
        }`}
      >
        <div className="flex items-center justify-between gap-2">
          <span className="font-mono text-xs font-semibold text-[var(--text-primary)] truncate">
            {tool.name}
          </span>
          <span className="inline-flex items-center gap-1.5 text-[10px] font-medium text-[var(--text-muted)] shrink-0">
            <span className={`w-1.5 h-1.5 rounded-full ${statusDot}`} />
            {statusText}
          </span>
        </div>
        <p className="text-[11px] text-[var(--text-muted)] mt-1.5 leading-snug">
          {SHORT_TOOL_ROLE[tool.name] ?? tool.description}
        </p>
      </button>
    );
  };

  return (
    <div className="space-y-10">
      {/* Header */}
      <section className="flex flex-wrap items-end justify-between gap-4 pb-6 border-b border-[var(--border-hairline)]">
        <div className="space-y-1.5">
          <div className="flex items-center gap-3">
            <h1 className="text-2xl font-semibold tracking-tight text-[var(--text-primary)]">
              Live links
            </h1>
            <span className="inline-flex items-center gap-1.5 text-xs font-mono text-[var(--text-muted)]">
              <span
                className={`w-1.5 h-1.5 rounded-full ${
                  runtime.agentOfferReceived ? 'bg-teal-600 dark:bg-teal-400' : 'bg-amber-500'
                }`}
              />
              {runtime.agentOfferReceived ? 'Connected' : 'Awaiting handshake'}
            </span>
          </div>
          <p className="text-sm text-[var(--text-muted)] max-w-[68ch]">
            Active Unix socket channels, blackboard context, discovered AgentCard workflows, and
            live protocol frames.
          </p>
        </div>

        <button
          type="button"
          onClick={() => setShowEndpoints((v) => !v)}
          className="inline-flex items-center gap-1.5 text-xs font-medium text-[var(--text-muted)] hover:text-[var(--text-primary)] transition-colors"
        >
          <Lock className="w-3.5 h-3.5" />
          {showEndpoints ? 'Hide socket paths' : 'Socket paths'}
        </button>
      </section>

      {showEndpoints && (
        <dl className="grid grid-cols-1 md:grid-cols-3 gap-6 p-4 rounded-lg bg-[var(--surface-subtle)] border border-[var(--border-hairline)] text-xs">
          <div>
            <dt className="font-medium text-[var(--text-muted)]">location.sock (mode 0600)</dt>
            <dd className="font-mono text-[var(--text-primary)] mt-1 break-all">
              {runtime.locationSock}
            </dd>
          </div>
          <div>
            <dt className="font-medium text-[var(--text-muted)]">agent.sock (mode 0600)</dt>
            <dd className="font-mono text-[var(--text-primary)] mt-1 break-all">
              {runtime.agentSock}
            </dd>
          </div>
          <div>
            <dt className="font-medium text-[var(--text-muted)]">board.sock (mode 0600)</dt>
            <dd className="font-mono text-[var(--text-primary)] mt-1 break-all">
              {runtime.boardSock}
            </dd>
          </div>
        </dl>
      )}

      {/* Clean Structured Channel Matrix (Replaces cramped horizontal SVG) */}
      <section className="space-y-3">
        <div className="flex flex-wrap items-baseline justify-between gap-2">
          <h2 className="text-sm font-semibold text-[var(--text-primary)]">Channel topology</h2>
          <span className="text-xs font-mono text-[var(--text-muted)]">
            Contract {contractVer} · AF_UNIX newline-JSON · SO_PEERCRED
          </span>
        </div>

        <div className="border-t border-b border-[var(--border-hairline)] divide-y divide-[var(--border-hairline)] bg-[var(--surface)]">
          {CHANNEL_ROWS.map((ch) => {
            const active = channelFilter === ch.key;
            const count = counts[ch.key];
            return (
              <button
                key={ch.key}
                type="button"
                onClick={() => setChannelFilter(active ? 'all' : ch.key)}
                className={`w-full px-4 py-4 grid grid-cols-1 md:grid-cols-12 gap-3 items-center text-left transition-colors ${
                  active
                    ? 'bg-[var(--surface-subtle)]'
                    : 'hover:bg-[var(--surface-subtle)]/50'
                }`}
              >
                <div className="md:col-span-3 flex items-center gap-2.5 min-w-0">
                  <span
                    className={`w-1.5 h-1.5 rounded-full shrink-0 ${
                      count > 0 || (ch.key === 'agent.sock' && runtime.agentOfferReceived)
                        ? 'bg-teal-600 dark:bg-teal-400'
                        : 'bg-[var(--border-hairline)]'
                    }`}
                  />
                  <span className="font-mono text-xs font-semibold text-[var(--text-primary)] truncate">
                    {ch.title}
                  </span>
                </div>

                <div className="md:col-span-3 flex items-center gap-2 text-xs text-[var(--text-primary)] whitespace-nowrap">
                  <span className="font-medium">{ch.from}</span>
                  {ch.bidirectional ? (
                    <ArrowLeftRight className="w-3.5 h-3.5 text-teal-700 dark:text-teal-400 shrink-0" />
                  ) : (
                    <ArrowRight className="w-3.5 h-3.5 text-teal-700 dark:text-teal-400 shrink-0" />
                  )}
                  <span className="font-medium">{ch.to}</span>
                </div>

                <div className="md:col-span-5 text-xs text-[var(--text-muted)] leading-relaxed">
                  {ch.role}
                </div>

                <div className="md:col-span-1 md:text-right font-mono text-xs tabular-nums text-[var(--text-primary)]">
                  {count}
                </div>
              </button>
            );
          })}
        </div>
      </section>

      {/* Live Blackboard State + Missing Cross-Agent Context Visibility */}
      <section className="space-y-4">
        <div className="flex flex-wrap items-baseline justify-between gap-2">
          <h2 className="text-sm font-semibold text-[var(--text-primary)]">
            Live blackboard state
          </h2>
          <span className="font-mono text-[11px] text-[var(--text-muted)]">
            board.sock currently publishes {boardEntries.length} scalar keys
          </span>
        </div>

        {/* Row 1: Exactly what board.sock publishes today */}
        <div className="rounded-lg border border-[var(--border-hairline)] bg-[var(--surface)] overflow-hidden">
          <div className="px-4 py-2 border-b border-[var(--border-hairline)] bg-[var(--surface-subtle)]/60 flex items-center justify-between text-[11px]">
            <span className="font-medium text-[var(--text-primary)]">
              Published on board.sock now
            </span>
            <span className="font-mono text-teal-700 dark:text-teal-400">
              namespace: location
            </span>
          </div>
          <dl className="grid grid-cols-2 sm:grid-cols-3 lg:grid-cols-6 divide-y sm:divide-y-0 sm:divide-x divide-[var(--border-hairline)]">
            <div className="px-4 py-3">
              <dt className="text-[11px] text-[var(--text-muted)]">Motion</dt>
              <dd className="text-sm font-medium text-[var(--text-primary)] capitalize mt-0.5">
                {motionState.replaceAll('_', ' ')}
              </dd>
            </div>
            <div className="px-4 py-3">
              <dt className="text-[11px] text-[var(--text-muted)]">Speed</dt>
              <dd className="text-sm font-medium font-mono tabular-nums text-[var(--text-primary)] mt-0.5">
                {speedKph} km/h
              </dd>
            </div>
            <div className="px-4 py-3">
              <dt className="text-[11px] text-[var(--text-muted)]">Vehicle</dt>
              <dd className="text-sm font-medium text-[var(--text-primary)] capitalize mt-0.5">
                {vehicle}
              </dd>
            </div>
            <div className="px-4 py-3">
              <dt className="text-[11px] text-[var(--text-muted)]">ETA</dt>
              <dd className="text-sm font-medium font-mono tabular-nums text-[var(--text-primary)] mt-0.5">
                {etaMin}
              </dd>
            </div>
            <div className="px-4 py-3">
              <dt className="text-[11px] text-[var(--text-muted)]">Rain hazard</dt>
              <dd
                className={`text-sm font-medium mt-0.5 ${
                  rainActive ? 'text-amber-700 dark:text-amber-400' : 'text-[var(--text-primary)]'
                }`}
              >
                {rainActive ? 'Active' : 'Clear'}
              </dd>
            </div>
            <div className="px-4 py-3">
              <dt className="text-[11px] text-[var(--text-muted)]">Hands-free</dt>
              <dd className="text-sm font-medium text-[var(--text-primary)] mt-0.5">
                {handsFree ? 'Recommended' : 'Standard'}
              </dd>
            </div>
          </dl>
        </div>

        {/* Row 2: Richer destination/heading/path context (exists in snapshot, NOT yet on board.sock) */}
        <div className="rounded-lg border border-dashed border-[var(--border-hairline)] bg-[var(--surface)] overflow-hidden">
          <div className="px-4 py-2 border-b border-[var(--border-hairline)] flex flex-wrap items-center justify-between gap-2 text-[11px]">
            <span className="font-medium text-[var(--text-primary)]">
              Navigation context for other agents (not yet published on board.sock)
            </span>
            <span className="text-[var(--text-muted)]">
              Currently only returned via <span className="font-mono">snapshot</span>
            </span>
          </div>
          <dl className="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-4 divide-y sm:divide-y-0 sm:divide-x divide-[var(--border-hairline)]">
            <div className="px-4 py-3">
              <dt className="text-[11px] text-[var(--text-muted)] flex items-center gap-1">
                <Compass className="w-3 h-3" />
                Heading
              </dt>
              <dd className="text-xs font-medium font-mono text-[var(--text-primary)] mt-1">
                {compassLabel(snapshot.heading_deg ?? 0)}
              </dd>
            </div>
            <div className="px-4 py-3">
              <dt className="text-[11px] text-[var(--text-muted)]">Area &amp; landmark</dt>
              <dd className="text-xs font-medium text-[var(--text-primary)] mt-1 truncate">
                {snapshot.locality || snapshot.current_road || 'Unknown'}
                {snapshot.nearest_landmark ? ` · ${snapshot.nearest_landmark}` : ''}
              </dd>
            </div>
            <div className="px-4 py-3">
              <dt className="text-[11px] text-[var(--text-muted)]">Destination</dt>
              <dd className="text-xs font-medium text-[var(--text-primary)] mt-1 truncate">
                {snapshot.destination_label || 'No active destination'}
                {snapshot.inferred_destination ? ' (inferred)' : ''}
              </dd>
            </div>
            <div className="px-4 py-3">
              <dt className="text-[11px] text-[var(--text-muted)]">Active / recent path</dt>
              <dd className="text-xs font-medium text-[var(--text-primary)] mt-1 truncate">
                {activeRoute
                  ? `${activeRoute.summary} (${activeRoute.total_distance_km.toFixed(1)} km)`
                  : 'No route planned yet'}
              </dd>
            </div>
          </dl>
        </div>
      </section>

      {/* Visual Protocol Capability Map (All 8 real AgentCard tools grouped by workflow!) */}
      <section className="space-y-4">
        <div className="flex flex-wrap items-baseline justify-between gap-2">
          <div>
            <h2 className="text-sm font-semibold text-[var(--text-primary)]">
              Protocol capabilities (AgentCard)
            </h2>
            <p className="text-xs text-[var(--text-muted)] mt-0.5">
              All {parsedTools.length} tools discovered live from{' '}
              <span className="font-mono">agent.describe</span>, grouped by how an assistant uses
              them. Select any node to inspect operations.
            </p>
          </div>
          <div className="flex items-center gap-4 text-[11px] text-[var(--text-muted)]">
            <span className="inline-flex items-center gap-1.5">
              <span className="w-1.5 h-1.5 rounded-full bg-teal-600 dark:bg-teal-400" />
              Active on host
            </span>
            <span className="inline-flex items-center gap-1.5">
              <span className="w-1.5 h-1.5 rounded-full bg-amber-500" />
              Card declared
            </span>
            <span className="inline-flex items-center gap-1.5">
              <span className="w-1.5 h-1.5 rounded-full bg-[var(--text-muted)]" />
              Internal hook
            </span>
          </div>
        </div>

        <div className="grid grid-cols-1 lg:grid-cols-12 gap-4">
          {/* Lane 1: Planning & Disambiguation Flow */}
          <div className="lg:col-span-6 rounded-lg border border-[var(--border-hairline)] bg-[var(--surface)] p-4 space-y-3">
            <div className="flex items-center justify-between text-[11px]">
              <span className="font-semibold text-[var(--text-primary)]">
                1. Plan &amp; refine a route
              </span>
              <span className="text-[var(--text-muted)] font-mono">location.sock</span>
            </div>

            <div className="grid grid-cols-1 sm:grid-cols-2 gap-3 items-stretch">
              {renderToolNode('execute')}
              {renderToolNode('resolve_disambiguation')}
            </div>

            <div className="flex items-center justify-center gap-2 text-[11px] text-[var(--text-muted)] py-0.5">
              <span className="h-px flex-1 bg-[var(--border-hairline)]" />
              <span>When multiple route options exist</span>
              <span className="h-px flex-1 bg-[var(--border-hairline)]" />
            </div>

            <div className="grid grid-cols-1 sm:grid-cols-2 gap-3 items-stretch">
              {renderToolNode('compare_candidates')}
              {renderToolNode('select_candidate')}
            </div>
          </div>

          {/* Lane 2: Context, Memory & Watches */}
          <div className="lg:col-span-3 rounded-lg border border-[var(--border-hairline)] bg-[var(--surface)] p-4 space-y-3">
            <div className="flex items-center justify-between text-[11px]">
              <span className="font-semibold text-[var(--text-primary)]">2. Context &amp; rules</span>
              <span className="text-[var(--text-muted)] font-mono">state</span>
            </div>
            <div className="space-y-2.5">
              {renderToolNode('snapshot')}
              {renderToolNode('memory')}
              {renderToolNode('watch')}
            </div>
          </div>

          {/* Lane 3: Proactive Alert Feedback Loop */}
          <div className="lg:col-span-3 rounded-lg border border-[var(--border-hairline)] bg-[var(--surface)] p-4 space-y-3 flex flex-col">
            <div className="flex items-center justify-between text-[11px]">
              <span className="font-semibold text-[var(--text-primary)]">3. Proactive alerts</span>
              <span className="text-[var(--text-muted)] font-mono">agent.sock</span>
            </div>

            <div className="rounded-lg border border-dashed border-[var(--border-hairline)] bg-[var(--surface-subtle)]/60 p-3.5 text-xs">
              <div className="font-mono text-[11px] font-semibold text-[var(--text-primary)]">
                notice / question / approval
              </div>
              <p className="text-[11px] text-[var(--text-muted)] mt-1 leading-snug">
                Engine pushes alerts when a hazard or watched stop appears ahead.
              </p>
            </div>

            <div className="flex items-center justify-center text-[11px] text-[var(--text-muted)]">
              <span>↓ user responds</span>
            </div>

            <div className="mt-auto">{renderToolNode('resolve_alert')}</div>
          </div>
        </div>

        {/* Selected Tool Detail Bar */}
        {selectedTool && (
          <div className="rounded-lg border border-[var(--border-hairline)] bg-[var(--surface-subtle)]/60 px-5 py-4 flex flex-col md:flex-row md:items-start md:justify-between gap-4 text-xs">
            <div className="space-y-1 max-w-2xl">
              <div className="flex flex-wrap items-center gap-2.5">
                <span className="font-mono font-semibold text-[var(--text-primary)]">
                  {selectedTool.name}
                </span>
                <span className="font-mono text-[11px] text-[var(--text-muted)]">
                  claim: {selectedTool.claim}
                </span>
              </div>
              <p className="text-[var(--text-muted)] leading-relaxed">{selectedTool.description}</p>
              {selectedTool.actions.length > 0 && (
                <div className="pt-1 text-[11px] text-[var(--text-primary)]">
                  <span className="text-[var(--text-muted)] mr-1.5">Operations:</span>
                  <span className="font-mono">{selectedTool.actions.join(', ')}</span>
                </div>
              )}
            </div>

            <div className="flex md:flex-col items-start md:items-end gap-2 font-mono text-[11px] text-[var(--text-muted)] shrink-0">
              <span>risk: {selectedTool.risk}</span>
              <span>params: {selectedTool.paramsCount}</span>
              <span>
                host:{' '}
                <strong
                  className={
                    !selectedTool.offered
                      ? 'text-[var(--text-muted)]'
                      : selectedTool.wiredInHost
                        ? 'text-teal-700 dark:text-teal-400'
                        : 'text-amber-700 dark:text-amber-400'
                  }
                >
                  {!selectedTool.offered
                    ? 'internal hook'
                    : selectedTool.wiredInHost
                      ? 'wired'
                      : 'not yet wired'}
                </strong>
              </span>
            </div>
          </div>
        )}
      </section>

      {/* Clear Activity Log (Polling separated from real events) */}
      <section className="space-y-4">
        <div className="flex flex-wrap items-center justify-between gap-3 border-b border-[var(--border-hairline)] pb-3">
          <div className="flex items-center gap-5 overflow-x-auto">
            {(['all', 'location.sock', 'agent.sock', 'board.sock', 'telemetry_http'] as const).map(
              (ch) => {
                const active = channelFilter === ch;
                return (
                  <button
                    key={ch}
                    type="button"
                    onClick={() => setChannelFilter(ch)}
                    className={`relative pb-3 -mb-3.5 text-xs font-medium transition-colors whitespace-nowrap shrink-0 ${
                      active
                        ? 'text-[var(--text-primary)]'
                        : 'text-[var(--text-muted)] hover:text-[var(--text-primary)]'
                    }`}
                  >
                    <span className={ch !== 'all' ? 'font-mono' : ''}>
                      {ch === 'all' ? 'All channels' : ch}
                    </span>
                    {active && (
                      <span
                        aria-hidden="true"
                        className="absolute bottom-0 left-0 right-0 h-[2px] bg-teal-700 dark:bg-teal-400"
                      />
                    )}
                  </button>
                );
              },
            )}
          </div>

          <label className="inline-flex items-center gap-2 text-xs text-[var(--text-muted)] cursor-pointer whitespace-nowrap shrink-0">
            <input
              type="checkbox"
              checked={hidePolls}
              onChange={(e) => setHidePolls(e.target.checked)}
              className="accent-teal-700 dark:accent-teal-500"
            />
            <span>
              Hide background polls{' '}
              <span className="font-mono tabular-nums">({counts.polls})</span>
            </span>
          </label>
        </div>

        {visibleFrames.length === 0 ? (
          <div className="py-10 px-6 rounded-lg border border-dashed border-[var(--border-hairline)] text-center space-y-2">
            <Radio className="w-4 h-4 mx-auto text-[var(--text-muted)]" />
            <div className="text-sm font-medium text-[var(--text-primary)]">
              No user or engine events captured yet
            </div>
            <p className="text-xs text-[var(--text-muted)] max-w-md mx-auto">
              Only periodic status sync polls have run so far ({counts.polls} hidden). Drop a pin,
              send a route prompt, or uncheck &ldquo;Hide background polls&rdquo; to inspect raw
              sync traffic.
            </p>
          </div>
        ) : (
          <div className="border-t border-b border-[var(--border-hairline)] divide-y divide-[var(--border-hairline)] bg-[var(--surface)] max-h-[460px] overflow-y-auto">
            {visibleFrames.map((frame) => {
              const info = formatEventDetails(frame);
              const isOpen = expandedFrameId === frame.id;
              return (
                <div key={frame.id}>
                  <button
                    type="button"
                    onClick={() => setExpandedFrameId(isOpen ? null : frame.id)}
                    className="w-full px-4 py-3 grid grid-cols-12 gap-3 items-center text-left hover:bg-[var(--surface-subtle)]/60 transition-colors text-xs"
                  >
                    <span className="col-span-3 sm:col-span-2 flex items-center gap-1.5 font-mono text-[11px] tabular-nums text-[var(--text-muted)] whitespace-nowrap">
                      {isOpen ? (
                        <ChevronDown className="w-3 h-3 shrink-0" />
                      ) : (
                        <ChevronRight className="w-3 h-3 shrink-0" />
                      )}
                      {formatClockTime(frame.ts)}
                    </span>

                    <span className="col-span-3 sm:col-span-2 font-mono text-[11px] text-[var(--text-muted)] truncate">
                      {frame.channel}
                    </span>

                    <span className="hidden sm:inline-flex col-span-2 items-center gap-1 text-[11px] text-[var(--text-muted)] whitespace-nowrap">
                      {frame.direction === 'outbound' ? (
                        <>
                          <span>Host</span>
                          <ArrowRight className="w-3 h-3 shrink-0" />
                          <span>Engine</span>
                        </>
                      ) : (
                        <>
                          <span>Engine</span>
                          <ArrowLeft className="w-3 h-3 shrink-0" />
                          <span>Host</span>
                        </>
                      )}
                    </span>

                    <span className="col-span-4 sm:col-span-4 min-w-0">
                      <span className="block font-medium text-[var(--text-primary)] truncate">
                        {info.title}
                      </span>
                      <span className="block text-[11px] text-[var(--text-muted)] truncate">
                        {info.detail}
                      </span>
                    </span>

                    <span
                      className={`col-span-2 text-right font-mono text-[11px] truncate ${
                        info.isError
                          ? 'text-red-700 dark:text-red-400'
                          : 'text-teal-700 dark:text-teal-400'
                      }`}
                    >
                      {info.status}
                    </span>
                  </button>

                  {isOpen && (
                    <pre className="px-6 py-4 bg-[var(--surface-subtle)] border-t border-[var(--border-hairline)] font-mono text-[11px] text-[var(--text-primary)] overflow-x-auto">
                      {JSON.stringify(frame.payload, null, 2)}
                    </pre>
                  )}
                </div>
              );
            })}
          </div>
        )}
      </section>
    </div>
  );
}
