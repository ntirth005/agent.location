import { useEffect, useRef, useState } from 'react';
import {
  AlertTriangle,
  Check,
  ChevronDown,
  ChevronRight,
  CornerDownLeft,
  Loader2,
  Send,
  Shield,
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
  agentModel: 'gemini-4-hydrogen' | 'gemini-3.1-flash-lite';
  onAgentModelChange: (model: 'gemini-4-hydrogen' | 'gemini-3.1-flash-lite') => void;
  authPreset: AuthPreset;
  onAuthPresetChange: (preset: AuthPreset) => void;
  interactions: AgentInteractionRecord[];
  activeRoute: SpatialResult | null;
  onSendMessage: (message: string) => Promise<void>;
  onResolveAlert: (
    alertId: string,
    outcome: 'approved' | 'rejected' | 'ignored',
    userText?: string,
  ) => Promise<void>;
}

const QUICK_STARTERS = [
  ADVANCED_SPATIAL_PROMPTS[0],
  ADVANCED_SPATIAL_PROMPTS[6],
  ADVANCED_SPATIAL_PROMPTS[7],
];

export function AgentChatPanel({
  messages,
  isSending,
  geminiConfigured,
  agentModel,
  onAgentModelChange,
  authPreset,
  onAuthPresetChange,
  interactions,
  activeRoute,
  onSendMessage,
  onResolveAlert,
}: AgentChatPanelProps) {
  const [draft, setDraft] = useState('');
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
    .slice(0, 3);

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
    <section
      aria-label="Conversation Agent and Proactive Alerts"
      className="flex flex-col bg-white border border-slate-200 rounded-lg overflow-hidden h-full min-h-[640px]"
    >
      {/* Header + CallContext Auth Selector */}
      <div className="p-4 border-b border-slate-200 flex flex-wrap items-center justify-between gap-3">
        <div>
          <h2 className="text-sm font-semibold text-slate-900">
            Saiy Conversation Agent
          </h2>
          <p className="text-xs text-slate-500 mt-0.5">
            Gemini tool-calling over live <span className="font-mono">location.sock</span>
          </p>
        </div>

        <div className="flex flex-wrap items-center gap-2">
          <select
            aria-label="Gemini Model"
            value={agentModel}
            onChange={(e) =>
              onAgentModelChange(e.target.value as 'gemini-4-hydrogen' | 'gemini-3.1-flash-lite')
            }
            className="px-2 py-1.5 text-xs font-mono bg-slate-50 border border-slate-300 rounded-md text-slate-800 focus:outline-none focus:ring-2 focus:ring-teal-600"
          >
            <option value="gemini-3.1-flash-lite">gemini-3.1-flash-lite (Fast)</option>
            <option value="gemini-4-hydrogen">gemini-4-hydrogen</option>
          </select>

          <label className="flex items-center gap-1.5 text-xs text-slate-600">
            <Shield className="w-3.5 h-3.5 text-slate-500" />
            <span className="sr-only">CallContext Authorization</span>
            <select
              aria-label="CallContext Authorization"
              value={authPreset}
              onChange={(e) => onAuthPresetChange(e.target.value as AuthPreset)}
              className="px-2 py-1.5 text-xs font-medium bg-slate-50 border border-slate-300 rounded-md text-slate-800 focus:outline-none focus:ring-2 focus:ring-teal-600"
            >
              <option value="owner_preapproved">Owner · Preapproved</option>
              <option value="owner_review">Owner · Review</option>
              <option value="guest_untrusted">Guest · Read Only</option>
            </select>
          </label>
        </div>
      </div>

      {/* Pending agent.sock Ask Interactions (Approve / Skip) */}
      {pendingAsks.length > 0 && (
        <div className="p-3.5 bg-amber-50 border-b border-amber-200 space-y-2.5">
          {pendingAsks.map((ask) => (
            <div key={ask.interaction_id} className="space-y-2">
              <div className="flex items-start justify-between gap-2">
                <div>
                  <div className="text-xs font-semibold text-amber-900 uppercase tracking-wide">
                    Proactive Ask · {ask.event}
                  </div>
                  <div className="text-sm font-semibold text-slate-900 mt-0.5">
                    {ask.title}
                  </div>
                  <p className="text-xs text-slate-700 mt-0.5">{ask.spoken_brief || ask.summary}</p>
                </div>
              </div>
              <div className="flex items-center gap-2">
                <button
                  type="button"
                  disabled={resolvingId === ask.alert_id}
                  onClick={() => void handleResolve(ask.alert_id, 'approved', 'Approve')}
                  className="inline-flex items-center gap-1.5 px-3 py-1.5 text-xs font-medium text-white bg-teal-700 rounded-md hover:bg-teal-800 disabled:opacity-50"
                >
                  <Check className="w-3.5 h-3.5" />
                  Approve
                </button>
                <button
                  type="button"
                  disabled={resolvingId === ask.alert_id}
                  onClick={() => void handleResolve(ask.alert_id, 'rejected', 'Skip')}
                  className="inline-flex items-center gap-1.5 px-3 py-1.5 text-xs font-medium text-slate-700 bg-white border border-slate-300 rounded-md hover:bg-slate-50 disabled:opacity-50"
                >
                  <X className="w-3.5 h-3.5" />
                  Skip
                </button>
              </div>
            </div>
          ))}
        </div>
      )}

      {/* Active Route Compact Summary Bar */}
      {activeRoute && (
        <div className="px-4 py-2.5 bg-slate-50 border-b border-slate-200 flex flex-wrap items-center justify-between gap-2 text-xs">
          <div className="font-medium text-slate-800 truncate max-w-[68%]">
            {activeRoute.summary}
          </div>
          <div className="font-mono tabular-nums text-slate-600 shrink-0">
            {activeRoute.total_distance_km.toFixed(1)} km · {Math.round(activeRoute.total_duration_min)} min
          </div>
        </div>
      )}

      {/* Recent Proactive Voice Announcements */}
      {recentAnnouncements.length > 0 && (
        <div className="px-4 py-2.5 bg-slate-50/70 border-b border-slate-200 space-y-1.5">
          <div className="text-[11px] font-semibold uppercase tracking-wide text-slate-500">
            Recent <span className="font-mono lowercase">agent.sock</span> Cues
          </div>
          {recentAnnouncements.map((cue) => (
            <div
              key={cue.interaction_id}
              className="flex items-baseline justify-between gap-2 text-xs text-slate-700"
            >
              <span className="truncate">{cue.spoken_brief || cue.summary}</span>
              <span className="text-[11px] font-mono text-slate-500 shrink-0">
                {cue.status === 'withdrawn' ? `withdrawn (${cue.withdraw_reason ?? 'stale'})` : cue.event}
              </span>
            </div>
          ))}
        </div>
      )}

      {/* Missing API Key Notice (no input field per environment policy) */}
      {!geminiConfigured && (
        <div className="mx-4 mt-3 px-3 py-2.5 rounded-md bg-amber-50 border border-amber-200 text-xs text-amber-900 flex items-start gap-2">
          <AlertTriangle className="w-4 h-4 shrink-0 mt-0.5 text-amber-700" />
          <span>
            <strong className="font-semibold">GEMINI_API_KEY</strong> is not configured in server
            environment secrets. Configure it to enable LLM chat, or test{' '}
            <span className="font-mono">location.sock</span> tools directly in{' '}
            <strong>Memory &amp; Watches</strong>.
          </span>
        </div>
      )}

      {/* Conversation Transcript */}
      <div className="flex-1 overflow-y-auto p-4 space-y-4">
        {messages.length === 0 ? (
          <div className="space-y-4 py-4">
            <div className="space-y-1">
              <p className="text-sm font-medium text-slate-900">
                Test live spatial reasoning over your dropped pin
              </p>
              <p className="text-xs text-slate-600 leading-relaxed">
                Ask for multi-stop errand routing, nearby local SQLite OSM POIs, rain-flood
                avoidance memory, passive corridor watches, or live turn-by-turn deceleration status.
              </p>
            </div>

            <div className="space-y-2">
              <div className="text-[11px] font-semibold uppercase tracking-wide text-slate-500">
                Quick Test Prompts
              </div>
              {QUICK_STARTERS.map((item) => (
                <button
                  key={item.id}
                  type="button"
                  disabled={isSending}
                  onClick={() => void onSendMessage(item.prompt)}
                  className="w-full text-left p-3 rounded-md border border-slate-200 bg-slate-50/70 hover:bg-slate-100/80 transition-colors disabled:opacity-50"
                >
                  <div className="text-xs font-semibold text-slate-900">{item.label}</div>
                  <div className="text-xs text-slate-600 mt-0.5 line-clamp-2">{item.prompt}</div>
                </button>
              ))}
            </div>
          </div>
        ) : (
          messages.map((msg) => (
            <div
              key={msg.id}
              className={`flex flex-col ${
                msg.role === 'user' ? 'items-end' : 'items-start'
              }`}
            >
              <div
                className={`max-w-[92%] rounded-lg px-3.5 py-2.5 text-sm leading-relaxed whitespace-pre-wrap ${
                  msg.role === 'user'
                    ? 'bg-slate-900 text-white'
                    : msg.role === 'error'
                      ? 'bg-red-50 text-red-900 border border-red-200'
                      : 'bg-slate-100 text-slate-900 border border-slate-200/80'
                }`}
              >
                {msg.text}
                {msg.model && (
                  <div className="mt-1.5 text-[10px] font-mono text-slate-400">
                    served by {msg.model}
                  </div>
                )}
              </div>

              {msg.toolCalls && msg.toolCalls.length > 0 && (
                <div className="mt-1.5 w-full max-w-[92%] space-y-1">
                  {msg.toolCalls.map((tc, idx) => {
                    const traceKey = `${msg.id}-${idx}`;
                    const isOpen = expandedTraceId === traceKey;
                    return (
                      <div
                        key={traceKey}
                        className="border border-slate-200 rounded-md bg-white text-xs overflow-hidden"
                      >
                        <button
                          type="button"
                          onClick={() => setExpandedTraceId(isOpen ? null : traceKey)}
                          className="w-full px-2.5 py-1.5 flex items-center justify-between gap-2 text-left hover:bg-slate-50"
                        >
                          <span className="inline-flex items-center gap-1.5 font-mono text-slate-800 truncate">
                            {isOpen ? (
                              <ChevronDown className="w-3.5 h-3.5 text-slate-500 shrink-0" />
                            ) : (
                              <ChevronRight className="w-3.5 h-3.5 text-slate-500 shrink-0" />
                            )}
                            <span>{tc.tool}</span>
                            <span className="text-slate-400">&rarr;</span>
                            <span className="text-teal-700">{tc.locationTool}</span>
                          </span>
                          <span className="font-mono tabular-nums text-[11px] shrink-0">
                            <span className={tc.ok ? 'text-teal-700' : 'text-red-700'}>
                              {tc.ok ? 'ok' : tc.errorCode || 'error'}
                            </span>
                            <span className="text-slate-400"> · {tc.durationMs} ms</span>
                          </span>
                        </button>
                        {isOpen && (
                          <div className="px-2.5 py-2 border-t border-slate-200 bg-slate-50 space-y-2 font-mono text-[11px] text-slate-700 overflow-x-auto">
                            <div>
                              <div className="text-slate-500 mb-0.5">args</div>
                              <pre className="whitespace-pre-wrap break-all">
                                {JSON.stringify(tc.args, null, 2)}
                              </pre>
                            </div>
                            <div>
                              <div className="text-slate-500 mb-0.5">location.sock reply</div>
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
          ))
        )}

        {isSending && (
          <div className="inline-flex items-center gap-2 px-3 py-2 rounded-md bg-slate-100 border border-slate-200 text-xs text-slate-700 font-medium">
            <Loader2 className="w-3.5 h-3.5 animate-spin text-teal-700 shrink-0" />
            <span>
              Querying <span className="font-mono">{agentModel}</span> &amp;{' '}
              <span className="font-mono">location.sock</span>
              {elapsedSec > 0 ? ` (${elapsedSec}s)` : '...'}
            </span>
          </div>
        )}
        <div ref={transcriptEndRef} />
      </div>

      {/* Chat Composer */}
      <form
        onSubmit={handleSubmit}
        className="p-3.5 border-t border-slate-200 bg-slate-50/70 flex items-center gap-2"
      >
        <input
          type="text"
          value={draft}
          onChange={(e) => setDraft(e.target.value)}
          placeholder="Ask for a route, nearby POIs, memory rule, or turn status..."
          aria-label="Ask the Saiy location agent"
          disabled={isSending}
          className="flex-1 px-3 py-2 text-sm bg-white border border-slate-300 rounded-md text-slate-900 placeholder:text-slate-400 focus:outline-none focus:ring-2 focus:ring-teal-600 disabled:opacity-50"
        />
        <button
          type="submit"
          disabled={isSending || !draft.trim()}
          className="inline-flex items-center gap-1.5 px-3.5 py-2 text-sm font-medium text-white bg-teal-700 rounded-md hover:bg-teal-800 disabled:opacity-40 whitespace-nowrap shrink-0"
        >
          <Send className="w-3.5 h-3.5" />
          Ask
          <CornerDownLeft className="w-3 h-3 opacity-70" />
        </button>
      </form>
    </section>
  );
}
