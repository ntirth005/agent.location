import { useCallback, useEffect, useState } from 'react';
import { RotateCcw } from 'lucide-react';
import { AdvancedQuestionsPanel } from './components/AdvancedQuestionsPanel';
import { AgentChatPanel } from './components/AgentChatPanel';
import { MemoryWatchesPanel } from './components/MemoryWatchesPanel';
import { ProtocolInspectorPanel } from './components/ProtocolInspectorPanel';
import { SpatialMap } from './components/SpatialMap';
import { haversineMeters, RANCHI_ANCHOR_PIN } from './lib/polyline';
import {
  authPresetToContext,
  type AuthPreset,
  type ChatMessage,
  type WorkbenchState,
} from './types';

type ActiveTab = 'map' | 'memory' | 'protocol' | 'questions';

const NAV_TABS: Array<{ id: ActiveTab; label: string }> = [
  { id: 'map', label: 'Map & Agent' },
  { id: 'memory', label: 'Memory & Watches' },
  { id: 'protocol', label: 'Protocol Inspector' },
  { id: 'questions', label: 'Beyond Google Maps' },
];

export function App() {
  const [activeTab, setActiveTab] = useState<ActiveTab>('map');
  const [state, setState] = useState<WorkbenchState | null>(null);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [authPreset, setAuthPreset] = useState<AuthPreset>('owner_preapproved');
  const [agentModel, setAgentModel] = useState<'gemini-4-hydrogen' | 'gemini-3.1-flash-lite'>(
    'gemini-3.1-flash-lite',
  );
  const [messages, setMessages] = useState<ChatMessage[]>([]);
  const [isSending, setIsSending] = useState(false);
  const [isSyncingPin, setIsSyncingPin] = useState(false);

  const fetchState = useCallback(async () => {
    try {
      const res = await fetch('/api/state');
      const data = await res.json();
      if (!res.ok || !data.ok) {
        throw new Error(data.error || `HTTP ${res.status}`);
      }
      setState(data as WorkbenchState);
      setLoadError(null);
    } catch (err) {
      setLoadError(err instanceof Error ? err.message : String(err));
    }
  }, []);

  useEffect(() => {
    void fetchState();
    const id = setInterval(() => {
      void fetchState();
    }, 3000);
    return () => clearInterval(id);
  }, [fetchState]);

  const handleDropPin = useCallback(
    async (lat: number, lon: number, label?: string, syncOsm = true) => {
      setIsSyncingPin(true);
      try {
        const res = await fetch('/api/location/drop-pin', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ lat, lon, label, syncOsm }),
        });
        if (!res.ok) {
          const data = await res.json().catch(() => ({}));
          throw new Error(data.error || `HTTP ${res.status}`);
        }
        await fetchState();
      } finally {
        setIsSyncingPin(false);
      }
    },
    [fetchState],
  );

  const handleSendTelemetry = useCallback(
    async (fix: {
      lat: number;
      lon: number;
      speed_mps: number;
      heading_deg: number;
      vehicle_hint: string;
    }) => {
      await fetch('/api/telemetry', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(fix),
      });
      await fetchState();
    },
    [fetchState],
  );

  const handleSendMessage = useCallback(
    async (prompt: string) => {
      const userMsg: ChatMessage = {
        id: `u-${Date.now()}`,
        role: 'user',
        text: prompt,
        ts: Date.now(),
      };
      setMessages((prev) => [...prev, userMsg]);
      setIsSending(true);
      const controller = new AbortController();
      const timeoutId = setTimeout(() => controller.abort(), 35_000);
      try {
        const res = await fetch('/api/chat', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          signal: controller.signal,
          body: JSON.stringify({
            message: prompt,
            model: agentModel,
            context: authPresetToContext(authPreset),
          }),
        });
        const data = await res.json();
        if (!res.ok || !data.ok) {
          throw new Error(data.error || `HTTP ${res.status}`);
        }
        const assistantMsg: ChatMessage = {
          id: `a-${Date.now()}`,
          role: 'assistant',
          text: data.reply || data.text || '(No text returned)',
          ts: Date.now(),
          model: typeof data.model === 'string' ? data.model : undefined,
          toolCalls: Array.isArray(data.toolCalls) ? data.toolCalls : [],
        };
        setMessages((prev) => [...prev, assistantMsg]);
        await fetchState();
      } catch (err) {
        const isAbort = err instanceof Error && err.name === 'AbortError';
        const errorMsg: ChatMessage = {
          id: `e-${Date.now()}`,
          role: 'error',
          text: isAbort
            ? 'Request timed out after 35s. Please try again or switch model in the header.'
            : err instanceof Error
              ? err.message
              : String(err),
          ts: Date.now(),
        };
        setMessages((prev) => [...prev, errorMsg]);
      } finally {
        clearTimeout(timeoutId);
        setIsSending(false);
      }
    },
    [agentModel, authPreset, fetchState],
  );

  const handleCallTool = useCallback(
    async (
      tool: 'execute' | 'memory' | 'watch' | 'snapshot',
      args: Record<string, unknown>,
    ): Promise<Record<string, unknown>> => {
      const res = await fetch('/api/tool', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          tool,
          args,
          context: authPresetToContext(authPreset),
        }),
      });
      const data = (await res.json()) as Record<string, unknown>;
      await fetchState();
      return data;
    },
    [authPreset, fetchState],
  );

  const handleResolveAlert = useCallback(
    async (
      alertId: string,
      outcome: 'approved' | 'rejected' | 'ignored',
      userText?: string,
    ) => {
      await fetch(`/api/alerts/${encodeURIComponent(alertId)}/resolve`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ outcome, user_text: userText }),
      });
      await fetchState();
    },
    [fetchState],
  );

  const handleReset = useCallback(async () => {
    await fetch('/api/reset', { method: 'POST' });
    setMessages([]);
    await fetchState();
  }, [fetchState]);

  const handleAskAdvancedQuestion = useCallback(
    async (prompt: string, recommendedPin?: { lat: number; lon: number; label: string }) => {
      setActiveTab('map');
      if (recommendedPin && state?.currentPin) {
        const distM = haversineMeters(state.currentPin, recommendedPin);
        if (distM > 5000) {
          await handleDropPin(recommendedPin.lat, recommendedPin.lon, recommendedPin.label, true);
        }
      }
      void handleSendMessage(prompt);
    },
    [handleDropPin, handleSendMessage, state?.currentPin],
  );

  const handleDropRanchiPin = useCallback(() => {
    setActiveTab('map');
    void handleDropPin(
      RANCHI_ANCHOR_PIN.lat,
      RANCHI_ANCHOR_PIN.lon,
      RANCHI_ANCHOR_PIN.label,
      true,
    );
  }, [handleDropPin]);

  const snap = state?.snapshot;

  return (
    <div className="min-h-screen bg-slate-50 text-slate-900 flex flex-col">
      {/* Clean 3-Zone Top Bar */}
      <header className="sticky top-0 z-30 h-14 bg-white border-b border-slate-200 px-4 lg:px-6 flex items-center justify-between gap-4">
        <div className="flex items-center gap-2.5 shrink-0">
          <div className="w-7 h-7 rounded-md bg-teal-700 text-white flex items-center justify-center font-mono text-xs font-semibold">
            SL
          </div>
          <span className="text-sm font-semibold tracking-tight text-slate-900 whitespace-nowrap">
            Saiy Location Workbench
          </span>
        </div>

        <nav aria-label="Primary sections" className="flex items-center gap-1 overflow-x-auto">
          {NAV_TABS.map((tab) => {
            const active = activeTab === tab.id;
            return (
              <button
                key={tab.id}
                type="button"
                onClick={() => setActiveTab(tab.id)}
                className={`px-3 py-1.5 text-xs font-medium rounded-md transition-colors whitespace-nowrap shrink-0 ${
                  active
                    ? 'bg-slate-900 text-white'
                    : 'text-slate-600 hover:text-slate-900 hover:bg-slate-100'
                }`}
              >
                {tab.label}
              </button>
            );
          })}
        </nav>

        <button
          type="button"
          onClick={() => void handleReset()}
          className="inline-flex items-center gap-1.5 px-3 py-1.5 text-xs font-medium text-slate-700 bg-white border border-slate-300 rounded-md hover:bg-slate-50 whitespace-nowrap shrink-0"
        >
          <RotateCcw className="w-3.5 h-3.5" />
          Reset Session
        </button>
      </header>

      {/* Compact Unboxed Ambient Strip */}
      {snap && (
        <div className="bg-white border-b border-slate-200 px-4 lg:px-6 py-2">
          <div className="max-w-[1440px] mx-auto flex flex-wrap items-center gap-x-5 gap-y-1 text-xs text-slate-600">
            <div>
              <span className="text-slate-400">State </span>
              <span className="font-mono font-medium text-slate-900">{snap.motion_state}</span>
            </div>
            <div>
              <span className="text-slate-400">Speed </span>
              <span className="font-mono tabular-nums font-medium text-slate-900">
                {Math.round(snap.speed_kph)} km/h
              </span>
            </div>
            <div>
              <span className="text-slate-400">Pin </span>
              <span className="font-medium text-slate-900">
                {snap.locality || state.currentPin.label}
              </span>
            </div>
            {snap.destination_label && (
              <div>
                <span className="text-slate-400">Destination </span>
                <span className="font-medium text-slate-900">
                  {snap.destination_label}
                  {typeof snap.eta_min === 'number' ? ` (${Math.round(snap.eta_min)} min)` : ''}
                </span>
              </div>
            )}
            <div className="ml-auto font-mono text-[11px] text-slate-500">
              hands_free={String(snap.hands_free_recommended)} · rain={String(snap.rain_hazard_active)}
            </div>
          </div>
        </div>
      )}

      {/* Main Content */}
      <main className="flex-1 w-full max-w-[1440px] mx-auto px-4 lg:px-6 py-5">
        {loadError && !state ? (
          <div className="bg-white border border-red-200 rounded-lg p-6 text-sm text-red-900">
            Failed to connect to TypeScript Saiy testbench: {loadError}
          </div>
        ) : !state ? (
          <div className="bg-white border border-slate-200 rounded-lg p-6 text-sm text-slate-600">
            Starting Rust <span className="font-mono">locationd</span> and connecting over Unix
            domain sockets...
          </div>
        ) : activeTab === 'map' ? (
          <div className="grid grid-cols-1 xl:grid-cols-12 gap-5 items-start">
            <div className="xl:col-span-7">
              <SpatialMap
                currentPin={state.currentPin}
                snapshot={state.snapshot}
                activeRoute={state.activeRoute}
                mapPois={state.mapPois}
                mapBuildings={state.mapBuildings}
                memory={state.memory}
                lastOsmNote={state.lastOsmNote}
                isSyncingPin={isSyncingPin}
                onDropPin={handleDropPin}
                onSendTelemetry={handleSendTelemetry}
              />
            </div>
            <div className="xl:col-span-5">
              <AgentChatPanel
                messages={messages}
                isSending={isSending}
                geminiConfigured={state.runtime.geminiConfigured}
                agentModel={agentModel}
                onAgentModelChange={setAgentModel}
                authPreset={authPreset}
                onAuthPresetChange={setAuthPreset}
                interactions={state.interactions}
                activeRoute={state.activeRoute}
                onSendMessage={handleSendMessage}
                onResolveAlert={handleResolveAlert}
              />
            </div>
          </div>
        ) : activeTab === 'memory' ? (
          <MemoryWatchesPanel
            memory={state.memory}
            geofences={state.geofences}
            watches={state.watches}
            currentPin={state.currentPin}
            authPreset={authPreset}
            onAuthPresetChange={setAuthPreset}
            onCallTool={handleCallTool}
          />
        ) : activeTab === 'protocol' ? (
          <ProtocolInspectorPanel
            runtime={state.runtime}
            agentCard={state.agentCard}
            boardState={state.boardState}
            wireLog={state.wireLog}
          />
        ) : (
          <AdvancedQuestionsPanel
            onAskQuestion={(prompt, pin) => void handleAskAdvancedQuestion(prompt, pin)}
            onDropRanchiPin={handleDropRanchiPin}
          />
        )}
      </main>
    </div>
  );
}

export default App;
