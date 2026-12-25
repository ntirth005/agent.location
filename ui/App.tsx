import { useCallback, useEffect, useState } from 'react';
import { apiFetch } from './lib/api';
import { Moon, RotateCcw, Sun } from 'lucide-react';
import { AdvancedQuestionsPanel } from './components/AdvancedQuestionsPanel';
import { AgentChatPanel } from './components/AgentChatPanel';
import { ArchitecturePanel } from './components/ArchitecturePanel';
import { FeedbackButton } from './components/FeedbackButton';
import { MemoryWatchesPanel } from './components/MemoryWatchesPanel';
import { ProtocolInspectorPanel } from './components/ProtocolInspectorPanel';
import { SpatialMap, type CustomLocation } from './components/SpatialMap';
import { haversineMeters, RANCHI_ANCHOR_PIN } from './lib/polyline';
import {
  authPresetToContext,
  type AuthPreset,
  type ChatMessage,
  type WorkbenchState,
} from './types';

type ActiveTab = 'map' | 'architecture' | 'memory' | 'protocols' | 'prompts';
type ThemeMode = 'light' | 'dark';

const NAV_TABS: Array<{ id: ActiveTab; label: string }> = [
  { id: 'map', label: 'Map & Agent' },
  { id: 'architecture', label: 'Architecture' },
  { id: 'memory', label: 'Memory' },
  { id: 'protocols', label: 'Protocols' },
  { id: 'prompts', label: 'Prompts' },
];

const THEME_STORAGE_KEY = 'agent-location-theme';
const CUSTOM_PINS_SESSION_KEY = 'agent-location-custom-pins';

function readInitialTheme(): ThemeMode {
  try {
    return localStorage.getItem(THEME_STORAGE_KEY) === 'dark' ? 'dark' : 'light';
  } catch {
    return 'light';
  }
}

function readSessionCustomLocations(): CustomLocation[] {
  try {
    const raw = sessionStorage.getItem(CUSTOM_PINS_SESSION_KEY);
    if (!raw) return [];
    const parsed = JSON.parse(raw);
    if (!Array.isArray(parsed)) return [];
    return parsed.filter(
      (item): item is CustomLocation =>
        Boolean(item) &&
        typeof item.id === 'string' &&
        typeof item.label === 'string' &&
        typeof item.lat === 'number' &&
        Number.isFinite(item.lat) &&
        typeof item.lon === 'number' &&
        Number.isFinite(item.lon),
    );
  } catch {
    return [];
  }
}

export function App() {
  const [activeTab, setActiveTab] = useState<ActiveTab>('map');
  const [theme, setTheme] = useState<ThemeMode>(readInitialTheme);
  const [state, setState] = useState<WorkbenchState | null>(null);
  /** Chat messages left today, as "7/10"; null when there is no limit. */
  const [chatLeft, setChatLeft] = useState<string | null>(null);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [authPreset, setAuthPreset] = useState<AuthPreset>('owner_preapproved');
  const [agentModel, setAgentModel] = useState<'gemini-4-hydrogen' | 'gemini-3.1-flash-lite'>(
    'gemini-3.1-flash-lite',
  );
  const [messages, setMessages] = useState<ChatMessage[]>([]);
  const [customLocations, setCustomLocations] = useState<CustomLocation[]>(readSessionCustomLocations);
  const [isSending, setIsSending] = useState(false);
  const [isSyncingPin, setIsSyncingPin] = useState(false);

  useEffect(() => {
    try {
      sessionStorage.setItem(CUSTOM_PINS_SESSION_KEY, JSON.stringify(customLocations));
    } catch {
      // Ignore storage failures in restricted contexts.
    }
  }, [customLocations]);

  const handleAddCustomLocation = useCallback((loc: CustomLocation) => {
    setCustomLocations((prev) => {
      const exists = prev.some(
        (item) => Math.abs(item.lat - loc.lat) < 1e-6 && Math.abs(item.lon - loc.lon) < 1e-6,
      );
      if (exists) {
        return prev.map((item) =>
          Math.abs(item.lat - loc.lat) < 1e-6 && Math.abs(item.lon - loc.lon) < 1e-6
            ? { ...item, label: loc.label }
            : item,
        );
      }
      return [loc, ...prev];
    });
  }, []);

  const handleRemoveCustomLocation = useCallback((id: string) => {
    setCustomLocations((prev) => prev.filter((item) => item.id !== id));
  }, []);

  useEffect(() => {
    const root = document.documentElement;
    if (theme === 'dark') {
      root.classList.add('dark');
    } else {
      root.classList.remove('dark');
    }
    try {
      localStorage.setItem(THEME_STORAGE_KEY, theme);
    } catch {
      // Ignore storage failures in restricted contexts.
    }
  }, [theme]);

  const toggleTheme = useCallback(() => {
    setTheme((prev) => (prev === 'dark' ? 'light' : 'dark'));
  }, []);

  const fetchState = useCallback(async () => {
    try {
      const res = await apiFetch('/api/state');
      const data = await res.json();
      if (!res.ok || !data.ok) {
        throw new Error(data.error || `HTTP ${res.status}`);
      }
      setState(data as WorkbenchState);
      setChatLeft(res.headers.get('x-chat-left'));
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
        const res = await apiFetch('/api/location/drop-pin', {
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
      await apiFetch('/api/telemetry', {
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
      const timeoutId = setTimeout(() => controller.abort(), 80_000);
      try {
        const res = await apiFetch('/api/chat', {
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
            ? 'Request timed out after 80s. Please try again or switch model.'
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
      tool: 'execute' | 'memory' | 'watch' | 'snapshot' | 'live_traffic',
      args: Record<string, unknown>,
    ): Promise<Record<string, unknown>> => {
      const res = await apiFetch('/api/tool', {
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

  const handleToggleTraffic = useCallback(
    async (on: boolean) => {
      try {
        await handleCallTool('live_traffic', { on });
      } catch (err) {
        setLoadError(err instanceof Error ? err.message : String(err));
      }
    },
    [handleCallTool],
  );

  const handleResolveAlert = useCallback(
    async (
      alertId: string,
      outcome: 'approved' | 'rejected' | 'ignored',
      userText?: string,
    ) => {
      await apiFetch(`/api/alerts/${encodeURIComponent(alertId)}/resolve`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ outcome, user_text: userText }),
      });
      await fetchState();
    },
    [fetchState],
  );

  const handleReset = useCallback(async () => {
    await apiFetch('/api/reset', { method: 'POST' });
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

  const handleNavigateTab = useCallback((tab: ActiveTab) => {
    setActiveTab(tab);
    if (tab !== 'map') {
      window.scrollTo({ top: 0, behavior: 'smooth' });
    }
  }, []);

  const isMapView = activeTab === 'map';

  return (
    <div
      className={`${isMapView ? 'h-screen overflow-hidden' : 'min-h-screen'} bg-[var(--canvas)] text-[var(--text-primary)] flex flex-col`}
    >
      {/* Ultra-Clean 3-Zone Top Bar */}
      <header className="sticky top-0 z-30 md:h-14 bg-[var(--surface)] border-b border-[var(--border-hairline)] px-4 lg:px-6 shrink-0">
        <div className="h-full max-w-[1600px] mx-auto flex flex-wrap md:flex-nowrap items-center justify-between gap-x-8">
          <a
            href="#map"
            onClick={(e) => {
              e.preventDefault();
              handleNavigateTab('map');
            }}
            className="h-12 md:h-auto inline-flex items-center font-display text-base font-bold tracking-tight text-[var(--text-primary)] whitespace-nowrap shrink-0"
          >
            agent.location
          </a>

          <nav
            aria-label="Primary sections"
            className="order-last md:order-none w-full md:w-auto h-10 md:h-full flex items-center justify-between md:justify-start gap-3 md:gap-5 lg:gap-7 overflow-x-auto"
          >
            {NAV_TABS.map((tab) => {
              const active = activeTab === tab.id;
              return (
                <button
                  key={tab.id}
                  type="button"
                  onClick={() => handleNavigateTab(tab.id)}
                  className={`relative h-full inline-flex items-center text-xs sm:text-sm font-medium transition-colors whitespace-nowrap shrink-0 ${
                    active
                      ? 'text-[var(--text-primary)]'
                      : 'text-[var(--text-muted)] hover:text-[var(--text-primary)]'
                  }`}
                >
                  {tab.label}
                  {active && (
                    <span
                      aria-hidden="true"
                      className="absolute bottom-0 left-0 right-0 h-[2px] bg-teal-700 dark:bg-teal-400"
                    />
                  )}
                </button>
              );
            })}
          </nav>

          <div className="flex items-center gap-1 shrink-0">
            <FeedbackButton />
            <button
              type="button"
              onClick={() => void handleReset()}
              className="inline-flex items-center gap-1.5 px-3 py-1.5 text-xs font-medium text-[var(--text-muted)] hover:text-[var(--text-primary)] hover:bg-[var(--surface-subtle)] rounded-md transition-colors whitespace-nowrap shrink-0"
            >
              <RotateCcw className="w-3.5 h-3.5" />
              Reset
            </button>
          </div>
        </div>
      </header>

      {/* Main Content */}
      {isMapView ? (
        <main className="flex-1 min-h-0 flex flex-col lg:flex-row">
          {loadError && !state ? (
            <div className="m-6 p-6 bg-[var(--surface)] border border-red-300 dark:border-red-900 rounded-lg text-sm text-red-900 dark:text-red-200">
              Failed to connect to the local location engine: {loadError}
            </div>
          ) : !state ? (
            <div className="flex-1 flex items-center justify-center text-sm text-[var(--text-muted)]">
              Connecting to local <span className="font-mono mx-1.5">locationd</span>…
            </div>
          ) : (
            <>
              <div className="flex-1 min-w-0 min-h-[460px] lg:min-h-0">
                <SpatialMap
                  theme={theme}
                  onToggleTheme={toggleTheme}
                  currentPin={state.currentPin}
                  customLocations={customLocations}
                  onAddCustomLocation={handleAddCustomLocation}
                  onRemoveCustomLocation={handleRemoveCustomLocation}
                  snapshot={state.snapshot}
                  activeRoute={state.activeRoute}
                  mapPois={state.mapPois}
                  mapDownload={state.mapDownload}
                  mapBuildings={state.mapBuildings}
                  memory={state.memory}
                  lastOsmNote={state.lastOsmNote}
                  routeNote={state.routeNote}
                  conditions={state.conditions}
                  liveTraffic={state.liveTraffic}
                  onToggleTraffic={handleToggleTraffic}
                  isSyncingPin={isSyncingPin}
                  onDropPin={handleDropPin}
                  onSendTelemetry={handleSendTelemetry}
                />
              </div>
              <div className="w-full lg:w-[400px] xl:w-[430px] shrink-0 h-[440px] lg:h-full">
                <AgentChatPanel
                  messages={messages}
                  isSending={isSending}
                  chatLeft={chatLeft}
                  geminiConfigured={state.runtime.geminiConfigured}
                  agentModel={agentModel}
                  onAgentModelChange={setAgentModel}
                  authPreset={authPreset}
                  onAuthPresetChange={setAuthPreset}
                  interactions={state.interactions}
                  activeRoute={state.activeRoute}
                  onSendMessage={handleSendMessage}
                  onOpenPrompts={() => handleNavigateTab('prompts')}
                  onOpenArchitecture={() => handleNavigateTab('architecture')}
                  onResolveAlert={handleResolveAlert}
                />
              </div>
            </>
          )}
        </main>
      ) : (
        <main className="flex-1 w-full max-w-[1280px] mx-auto px-5 lg:px-8 py-8 space-y-6">
          {/* Quiet Theme Toggle inside Page Canvas (keeps header strictly 3 zones) */}
          <div className="flex justify-end">
            <button
              type="button"
              onClick={toggleTheme}
              aria-label={theme === 'dark' ? 'Switch to light theme' : 'Switch to black theme'}
              className="inline-flex items-center gap-1.5 px-3 py-1.5 text-xs font-medium rounded-lg border border-[var(--border-hairline)] bg-[var(--surface)] text-[var(--text-primary)] hover:bg-[var(--surface-subtle)] transition-colors whitespace-nowrap"
            >
              {theme === 'dark' ? (
                <>
                  <Sun className="w-3.5 h-3.5" />
                  Light theme
                </>
              ) : (
                <>
                  <Moon className="w-3.5 h-3.5" />
                  Black theme
                </>
              )}
            </button>
          </div>

          {activeTab === 'architecture' ? (
            <ArchitecturePanel
              onNavigateTab={handleNavigateTab}
              onTryPrompt={(prompt, pin) => void handleAskAdvancedQuestion(prompt, pin)}
            />
          ) : activeTab === 'prompts' ? (
            <AdvancedQuestionsPanel
              onAskQuestion={(prompt, pin) => void handleAskAdvancedQuestion(prompt, pin)}
              onDropRanchiPin={handleDropRanchiPin}
            />
          ) : loadError && !state ? (
            <div className="bg-[var(--surface)] border border-red-300 dark:border-red-900 rounded-lg p-6 text-sm text-red-900 dark:text-red-200">
              Failed to connect to the local location engine: {loadError}
            </div>
          ) : !state ? (
            <div className="text-sm text-[var(--text-muted)]">
              Connecting to local <span className="font-mono">locationd</span>…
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
          ) : (
            <ProtocolInspectorPanel
              runtime={state.runtime}
              agentCard={state.agentCard}
              boardState={state.boardState}
              snapshot={state.snapshot}
              activeRoute={state.activeRoute}
              wireLog={state.wireLog}
            />
          )}
        </main>
      )}
    </div>
  );
}

export default App;
