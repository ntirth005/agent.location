import { useEffect, useRef, useState } from 'react';
import {
  AlertTriangle,
  ArrowRight,
  ArrowUp,
  Check,
  ChevronDown,
  ChevronRight,
  Loader2,
  SlidersHorizontal,
  X,
} from 'lucide-react';
import { ADVANCED_SPATIAL_PROMPTS } from '../lib/polyline';
import type {
  AgentInteractionRecord,
  AuthPreset,
  ChatMessage,
  SpatialResult,
} from '../types';

interface AgentChatPanelProps {
  messages: ChatMessage[];
  isSending: boolean;
  geminiConfigured: boolean;
  chatLeft: string | null;
  agentModel: 'gemini-4-hydrogen' | 'gemini-3.1-flash-lite';
  onAgentModelChange: (model: 'gemini-4-hydrogen' | 'gemini-3.1-flash-lite') => void;
  authPreset: AuthPreset;
  onAuthPresetChange: (preset: AuthPreset) => void;
  interactions: AgentInteractionRecord[];
  activeRoute: SpatialResult | null;
  onSendMessage: (message: string) => Promise<void>;
  onOpenPrompts: () => void;
  onOpenArchitecture: () => void;
  onResolveAlert: (
    alertId: string,
    outcome: 'approved' | 'rejected' | 'ignored',
    userText?: string,
  ) => Promise<void>;
}

const STARTER_PROMPTS = [
  {
    id: ADVANCED_SPATIAL_PROMPTS[0].id,
    title: 'Via specific roads, skipping one',
    prompt: ADVANCED_SPATIAL_PROMPTS[0].prompt,
  },
  {
    id: ADVANCED_SPATIAL_PROMPTS[1].id,
    title: 'Stops ordered along the route',
    prompt: ADVANCED_SPATIAL_PROMPTS[1].prompt,
  },
  {
    id: ADVANCED_SPATIAL_PROMPTS[6].id,
    title: 'Round trip with quick errands',
    prompt: ADVANCED_SPATIAL_PROMPTS[6].prompt,
  },
  {
    id: ADVANCED_SPATIAL_PROMPTS[9].id,
    title: 'Watch for shops ahead',
    prompt: ADVANCED_SPATIAL_PROMPTS[9].prompt,
  },
];

const SHORT_AUTH_LABEL: Record<AuthPreset, string> = {
  owner_preapproved: 'Owner',
  owner_review: 'Review',
  guest_untrusted: 'Guest',
};

export function AgentChatPanel({
  messages,
  isSending,
  geminiConfigured,
  chatLeft,
  agentModel,
  onAgentModelChange,
  authPreset,
  onAuthPresetChange,
  interactions,
  activeRoute,
  onSendMessage,
  onOpenPrompts,
  onOpenArchitecture,
  onResolveAlert,
}: AgentChatPanelProps) {
  const [draft, setDraft] = useState('');
  const [settingsOpen, setSettingsOpen] = useState(false);
  const [expandedTraceId, setExpandedTraceId] = useState<string | null>(null);
  const [resolvingId, setResolvingId] = useState<string | null>(null);
  const [elapsedSec, setElapsedSec] = useState(0);
  const transcriptEndRef = useRef<HTMLDivElement | null>(null);

  useEffect(() => {
    transcriptEndRef.current?.scrollIntoView({ behavior: 'smooth', block: 'end' });
  }, [messages.length, isSending]);

  useEffect(() => {
    if (!isSending) {
      setElapsedSec(0);
      return;
    }
    const start = Date.now();
    const id = setInterval(() => {
      setElapsedSec(Math.floor((Date.now() - start) / 1000));
    }, 500);
    return () => clearInterval(id);
  }, [isSending]);

  const pendingAsks = interactions.filter(
    (item) => item.op === 'ask' && item.status === 'pending',
  );
  const recentAnnouncements = interactions
    .filter((item) => item.op === 'announce')
    .slice(0, 2);

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    const trimmed = draft.trim();
    if (!trimmed || isSending) return;
    setDraft('');
    await onSendMessage(trimmed);
  };

  const handleResolve = async (
    alertId: string,
    outcome: 'approved' | 'rejected',
    label: string,
  ) => {
    setResolvingId(alertId);
    try {
      await onResolveAlert(alertId, outcome, label);
    } finally {
      setResolvingId(null);
    }
  };

  return (
    <aside
      aria-label="Conversation Agent"
      className="flex flex-col h-full bg-[var(--surface)] border-t lg:border-t-0 lg:border-l border-[var(--border-hairline)] relative"
    >
      {/* Minimal Rail Header */}
      <div className="px-5 py-3.5 border-b border-[var(--border-hairline)] flex items-center justify-between gap-3 shrink-0">
        <div className="flex items-baseline gap-2 min-w-0">
          <h2 className="text-sm font-semibold text-[var(--text-primary)] whitespace-nowrap">
            Agent
          </h2>
          <span className="text-[11px] font-mono text-[var(--text-muted)] truncate">
            {agentModel === 'gemini-3.1-flash-lite' ? 'flash-lite' : 'hydrogen'} ·{' '}
            {SHORT_AUTH_LABEL[authPreset]}
          </span>
        </div>

        <button
          type="button"
          onClick={() => setSettingsOpen((v) => !v)}
          aria-label="Agent model and authorization settings"
          className={`inline-flex items-center gap-1.5 px-2 py-1 rounded-md text-xs font-medium transition-colors whitespace-nowrap shrink-0 ${
            settingsOpen
              ? 'bg-[var(--surface-subtle)] text-[var(--text-primary)]'
              : 'text-[var(--text-muted)] hover:text-[var(--text-primary)] hover:bg-[var(--surface-subtle)]'
          }`}
        >
          <SlidersHorizontal className="w-3.5 h-3.5" />
          Configure
        </button>
      </div>

      {/* Collapsible Config Sheet */}
      {settingsOpen && (
        <div className="px-5 py-4 bg-[var(--surface-subtle)] border-b border-[var(--border-hairline)] space-y-3 shrink-0">
          <label className="block space-y-1 text-xs text-[var(--text-muted)]">
            <span>Model</span>
            <select
              aria-label="Agent Model"
              value={agentModel}
              onChange={(e) =>
                onAgentModelChange(e.target.value as 'gemini-4-hydrogen' | 'gemini-3.1-flash-lite')
              }
              className="w-full px-2.5 py-1.5 text-xs font-mono bg-[var(--surface)] border border-[var(--border-hairline)] rounded-md text-[var(--text-primary)]"
            >
              <option value="gemini-3.1-flash-lite">gemini-3.1-flash-lite (Fast)</option>
              <option value="gemini-4-hydrogen">gemini-4-hydrogen</option>
            </select>
          </label>
          <label className="block space-y-1 text-xs text-[var(--text-muted)]">
            <span>CallContext Authorization</span>
            <select
              aria-label="CallContext Authorization"
              value={authPreset}
              onChange={(e) => onAuthPresetChange(e.target.value as AuthPreset)}
              className="w-full px-2.5 py-1.5 text-xs font-medium bg-[var(--surface)] border border-[var(--border-hairline)] rounded-md text-[var(--text-primary)]"
            >
              <option value="owner_preapproved">Owner · Preapproved (Writes allowed)</option>
              <option value="owner_review">Owner · Review (Refuses writes)</option>
              <option value="guest_untrusted">Guest · Read Only (Refuses writes)</option>
            </select>
          </label>
        </div>
      )}

      {/* Pending Proactive Ask */}
      {pendingAsks.length > 0 && (
        <div className="px-5 py-3.5 bg-amber-50 dark:bg-amber-950/50 border-b border-amber-200 dark:border-amber-800/70 space-y-2.5 shrink-0">
          {pendingAsks.map((ask) => (
            <div key={ask.interaction_id} className="space-y-2">
              <div className="text-[11px] font-medium text-amber-900 dark:text-amber-300">
                Proactive alert · {ask.event}
              </div>
              <div className="text-sm font-semibold text-[var(--text-primary)]">{ask.title}</div>
              <p className="text-xs text-[var(--text-muted)] leading-relaxed">
                {ask.spoken_brief || ask.summary}
              </p>
              <div className="flex items-center gap-2 pt-0.5">
                <button
                  type="button"
                  disabled={resolvingId === ask.alert_id}
                  onClick={() => void handleResolve(ask.alert_id, 'approved', 'Approve')}
                  className="inline-flex items-center gap-1.5 px-3 py-1.5 text-xs font-medium text-white bg-teal-700 hover:bg-teal-800 dark:bg-teal-500 dark:text-slate-950 rounded-md disabled:opacity-50"
                >
                  <Check className="w-3.5 h-3.5" />
                  Approve
                </button>
                <button
                  type="button"
                  disabled={resolvingId === ask.alert_id}
                  onClick={() => void handleResolve(ask.alert_id, 'rejected', 'Skip')}
                  className="inline-flex items-center gap-1.5 px-3 py-1.5 text-xs font-medium text-[var(--text-primary)] bg-[var(--surface)] border border-[var(--border-hairline)] hover:bg-[var(--surface-subtle)] rounded-md disabled:opacity-50"
                >
                  <X className="w-3.5 h-3.5" />
                  Skip
                </button>
              </div>
            </div>
          ))}
        </div>
      )}

      {/* Missing API Key Banner */}
      {!geminiConfigured && (
        <div className="mx-5 mt-4 px-3.5 py-2.5 rounded-lg bg-amber-50 dark:bg-amber-950/40 border border-amber-200 dark:border-amber-800/70 text-xs text-amber-950 dark:text-amber-200 flex items-start gap-2 shrink-0">
          <AlertTriangle className="w-4 h-4 shrink-0 mt-0.5 text-amber-700 dark:text-amber-400" />
          <span className="leading-relaxed">
            Set <span className="font-mono font-semibold">GEMINI_API_KEY</span> to enable live chat,
            or run tools directly in <strong>Memory</strong>.
          </span>
        </div>
      )}

      {/* Main Scrollable Area */}
      <div className="flex-1 overflow-y-auto px-5 py-6">
        {messages.length === 0 ? (
          <div className="flex flex-col gap-5">
            <div className="space-y-1">
              <h3 className="text-lg font-semibold tracking-tight text-[var(--text-primary)]">
                Ask for a route
              </h3>
              <p className="text-xs leading-relaxed text-[var(--text-muted)]">
                Type your request below, or click any example prompt to run it right away.
              </p>
            </div>

            <div className="space-y-2.5">
              {STARTER_PROMPTS.map((item) => (
                <button
                  key={item.id}
                  type="button"
                  disabled={isSending}
                  onClick={() => void onSendMessage(item.prompt)}
                  className="w-full p-3.5 text-left group rounded-xl border border-[var(--border-hairline)] bg-[var(--surface-subtle)]/50 hover:bg-[var(--surface-subtle)] hover:border-teal-600/50 dark:hover:border-teal-400/50 transition-colors disabled:opacity-50"
                >
                  <div className="flex items-center justify-between gap-2 mb-1.5">
                    <span className="text-[11px] font-semibold text-teal-700 dark:text-teal-400">
                      {item.title}
                    </span>
                    <ArrowRight className="w-3.5 h-3.5 text-[var(--text-muted)] group-hover:text-teal-700 dark:group-hover:text-teal-400 shrink-0 transition-transform group-hover:translate-x-0.5" />
                  </div>
                  <p className="text-xs leading-relaxed text-[var(--text-primary)]">
                    &ldquo;{item.prompt}&rdquo;
                  </p>
                </button>
              ))}
            </div>

            <div className="flex items-center justify-between pt-2 border-t border-[var(--border-hairline)] text-xs">
              <button
                type="button"
                onClick={onOpenPrompts}
                className="font-medium text-teal-700 dark:text-teal-400 hover:underline underline-offset-4"
              >
                See all 15 prompts →
              </button>
              <button
                type="button"
                onClick={onOpenArchitecture}
                className="text-[var(--text-muted)] hover:text-[var(--text-primary)] transition-colors"
              >
                How it works
              </button>
            </div>
          </div>
        ) : (
          <div className="space-y-6">
            {messages.map((msg) => (
              <div
                key={msg.id}
                className={msg.role === 'user' ? 'flex justify-end' : 'space-y-2'}
              >
                {msg.role === 'user' ? (
                  <div className="max-w-[88%] rounded-2xl rounded-tr-sm px-4 py-2.5 text-sm leading-relaxed bg-slate-900 text-white dark:bg-teal-500 dark:text-slate-950">
                    {msg.text}
                  </div>
                ) : msg.role === 'error' ? (
                  <div className="px-3.5 py-2.5 rounded-lg text-xs text-red-900 dark:text-red-200 bg-red-50 dark:bg-red-950/40 border border-red-200 dark:border-red-900">
                    {msg.text}
                  </div>
                ) : (
                  <div className="space-y-2">
                    <div className="text-sm leading-relaxed text-[var(--text-primary)] whitespace-pre-wrap">
                      {msg.text}
                    </div>
                    {msg.model && (
                      <div className="text-[11px] font-mono text-[var(--text-muted)]">
                        {msg.model}
                      </div>
                    )}
                  </div>
                )}

                {msg.toolCalls && msg.toolCalls.length > 0 && (
                  <div className="space-y-1 pt-0.5">
                    {msg.toolCalls.map((tc, idx) => {
                      const traceKey = `${msg.id}-${idx}`;
                      const isOpen = expandedTraceId === traceKey;
                      return (
                        <div key={traceKey} className="text-xs">
                          <button
                            type="button"
                            onClick={() => setExpandedTraceId(isOpen ? null : traceKey)}
                            className="inline-flex items-center gap-1.5 font-mono text-[11px] text-[var(--text-muted)] hover:text-[var(--text-primary)] transition-colors"
                          >
                            {isOpen ? (
                              <ChevronDown className="w-3 h-3 shrink-0" />
                            ) : (
                              <ChevronRight className="w-3 h-3 shrink-0" />
                            )}
                            <span>{tc.locationTool}</span>
                            <span
                              className={
                                tc.ok
                                  ? 'text-teal-700 dark:text-teal-400'
                                  : 'text-red-700 dark:text-red-400'
                              }
                            >
                              {tc.ok ? 'ok' : tc.errorCode || 'err'}
                            </span>
                            <span className="tabular-nums">· {tc.durationMs} ms</span>
                          </button>
                          {isOpen && (
                            <div className="mt-2 p-3 rounded-lg bg-[var(--surface-subtle)] border border-[var(--border-hairline)] font-mono text-[11px] text-[var(--text-primary)] space-y-2 overflow-x-auto">
                              <div>
                                <div className="text-[var(--text-muted)] mb-0.5">args</div>
                                <pre className="whitespace-pre-wrap break-all">
                                  {JSON.stringify(tc.args, null, 2)}
                                </pre>
                              </div>
                              <div>
                                <div className="text-[var(--text-muted)] mb-0.5">reply</div>
                                <pre className="whitespace-pre-wrap break-all">
                                  {JSON.stringify(tc.reply, null, 2)}
                                </pre>
                              </div>
                            </div>
                          )}
                        </div>
                      );
                    })}
                  </div>
                )}
              </div>
            ))}

            {isSending && (
              <div className="inline-flex items-center gap-2 text-xs text-[var(--text-muted)]">
                <Loader2 className="w-3.5 h-3.5 animate-spin text-teal-700 dark:text-teal-400 shrink-0" />
                <span>
                  Running <span className="font-mono">location.sock</span>
                  {elapsedSec > 0 ? ` (${elapsedSec}s)` : '…'}
                </span>
              </div>
            )}
            <div ref={transcriptEndRef} />
          </div>
        )}
      </div>

      {/* Recent Passive Cues */}
      {recentAnnouncements.length > 0 && (
        <div className="px-5 py-2 border-t border-[var(--border-hairline)] space-y-1 shrink-0 bg-[var(--surface-subtle)]/60">
          {recentAnnouncements.map((cue) => (
            <div
              key={cue.interaction_id}
              className="flex items-baseline justify-between gap-2 text-[11px] text-[var(--text-muted)]"
            >
              <span className="truncate">{cue.spoken_brief || cue.summary}</span>
              <span className="font-mono shrink-0">
                {cue.status === 'withdrawn' ? 'withdrawn' : cue.event}
              </span>
            </div>
          ))}
        </div>
      )}

      {/* Active Route Footer Strip */}
      {activeRoute && (
        <div className="px-5 py-2 border-t border-[var(--border-hairline)] flex items-center justify-between gap-2 text-xs bg-[var(--surface-subtle)] shrink-0">
          <span className="truncate text-[var(--text-primary)] font-medium">
            {activeRoute.summary}
          </span>
          <span className="font-mono tabular-nums text-teal-700 dark:text-teal-400 shrink-0">
            {activeRoute.total_distance_km.toFixed(1)} km ·{' '}
            {Math.round(activeRoute.total_duration_min)} min
          </span>
        </div>
      )}

      {/* Clean Elevated Composer */}
      <form onSubmit={handleSubmit} className="p-4 border-t border-[var(--border-hairline)] shrink-0">
        <div className="flex items-center gap-2 pl-4 pr-2 py-2 rounded-xl bg-[var(--surface-subtle)] border border-[var(--border-hairline)] focus-within:border-teal-600 dark:focus-within:border-teal-400 transition-colors">
          <input
            type="text"
            value={draft}
            onChange={(e) => setDraft(e.target.value)}
            placeholder="Ask for a route, stop, or memory rule..."
            aria-label="Ask the location conversation agent"
            disabled={isSending}
            className="flex-1 bg-transparent text-sm text-[var(--text-primary)] placeholder:text-[var(--text-muted)] focus:outline-none disabled:opacity-50"
          />
          <button
            type="submit"
            disabled={isSending || !draft.trim()}
            aria-label="Send message"
            className="w-8 h-8 rounded-lg flex items-center justify-center bg-slate-900 text-white hover:bg-slate-800 dark:bg-teal-500 dark:text-slate-950 dark:hover:bg-teal-400 disabled:opacity-30 transition-colors shrink-0"
          >
            <ArrowUp className="w-4 h-4" />
          </button>
        </div>
        {chatLeft && (
          <p
            title="Free AI messages left today"
            className="mt-1.5 text-right text-xs tabular-nums text-[var(--text-muted)]"
          >
            {chatLeft} AI left
          </p>
        )}
      </form>
    </aside>
  );
}
