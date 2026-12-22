import { useState } from 'react';
import { Shield, Trash2 } from 'lucide-react';
import type { ActiveWatch, AuthPreset, GeofenceRule, OverlayEntry } from '../types';

type ActionTab = 'memory' | 'watch' | 'route';

interface MemoryWatchesPanelProps {
  memory: OverlayEntry[];
  geofences: GeofenceRule[];
  watches: ActiveWatch[];
  currentPin: { lat: number; lon: number; label: string };
  authPreset: AuthPreset;
  onAuthPresetChange: (preset: AuthPreset) => void;
  onCallTool: (
    tool: 'execute' | 'memory' | 'watch' | 'snapshot',
    args: Record<string, unknown>,
  ) => Promise<Record<string, unknown>>;
}

export function MemoryWatchesPanel({
  memory,
  geofences,
  watches,
  currentPin,
  authPreset,
  onAuthPresetChange,
  onCallTool,
}: MemoryWatchesPanelProps) {
  const [actionTab, setActionTab] = useState<ActionTab>('memory');
  const [targetLabel, setTargetLabel] = useState('Andheri Subway');
  const [ruleType, setRuleType] = useState<'add_avoid_rule' | 'upsert_note'>('add_avoid_rule');
  const [tagsInput, setTagsInput] = useState('waterlogged_rain');
  const [noteInput, setNoteInput] = useState(
    'Floods heavily during monsoon rain; detour around it.',
  );
  const [watchCategories, setWatchCategories] = useState('supermarket, pharmacy');
  const [watchDetourM, setWatchDetourM] = useState(350);
  const [routeDest, setRouteDest] = useState('Bandra West');
  const [routeVehicle, setRouteVehicle] = useState<'two_wheeler' | 'car' | 'walk'>('two_wheeler');
  const [statusMessage, setStatusMessage] = useState<{
    ok: boolean;
    text: string;
  } | null>(null);
  const [busy, setBusy] = useState(false);

  const runTool = async (
    tool: 'execute' | 'memory' | 'watch',
    args: Record<string, unknown>,
    successLabel: string,
  ) => {
    setBusy(true);
    setStatusMessage(null);
    try {
      const reply = await onCallTool(tool, args);
      if (reply.ok) {
        setStatusMessage({ ok: true, text: successLabel });
      } else {
        const errCode = typeof reply.error_code === 'string' ? reply.error_code : 'error';
        const errMsg = typeof reply.error === 'string' ? reply.error : JSON.stringify(reply);
        setStatusMessage({ ok: false, text: `[${errCode}] ${errMsg}` });
      }
    } catch (err) {
      setStatusMessage({ ok: false, text: err instanceof Error ? err.message : String(err) });
    } finally {
      setBusy(false);
    }
  };

  const handleSaveMemory = async (e: React.FormEvent) => {
    e.preventDefault();
    const tags = tagsInput
      .split(',')
      .map((s) => s.trim())
      .filter(Boolean);
    await runTool(
      'memory',
      {
        op: ruleType,
        target: targetLabel.trim(),
        lat: currentPin.lat,
        lon: currentPin.lon,
        tags,
        note: noteInput.trim(),
        weight_delta: ruleType === 'add_avoid_rule' ? -10 : 3,
      },
      `Saved ${ruleType} for "${targetLabel.trim()}"`,
    );
  };

  const handleAddWatch = async (e: React.FormEvent) => {
    e.preventDefault();
    const categories = watchCategories
      .split(',')
      .map((s) => s.trim())
      .filter(Boolean);
    await runTool(
      'watch',
      {
        op: 'set',
        watch_id: `watch_${Date.now().toString(36)}`,
        owner_module: 'workbench_ui',
        categories,
        max_detour_m: watchDetourM,
      },
      `Registered corridor watch for ${categories.join(', ')}`,
    );
  };

  const handleDirectRoute = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!routeDest.trim()) return;
    await runTool(
      'execute',
      {
        action: 'route',
        vehicle: routeVehicle,
        destination: routeDest.trim(),
        start_guidance: true,
      },
      `Route to "${routeDest.trim()}" computed — view it on Map & Agent.`,
    );
  };

  return (
    <div className="space-y-8">
      {/* Editorial Header Row */}
      <div className="flex flex-wrap items-end justify-between gap-4 pb-6 border-b border-[var(--border-hairline)]">
        <div className="space-y-1.5">
          <h1 className="text-2xl font-semibold tracking-tight text-[var(--text-primary)]">
            Spatial memory &amp; watches
          </h1>
          <p className="text-sm text-[var(--text-muted)] max-w-[60ch]">
            Manage private SQLite overlay rules, passive corridor watches, and direct tool calls.
            Writes require <span className="font-mono text-[var(--text-primary)]">owner_typed + preapproved</span>.
          </p>
        </div>

        <label className="flex items-center gap-2 text-xs text-[var(--text-muted)]">
          <Shield className="w-3.5 h-3.5 shrink-0" />
          <select
            aria-label="Caller Policy"
            value={authPreset}
            onChange={(e) => onAuthPresetChange(e.target.value as AuthPreset)}
            className="px-3 py-2 text-xs font-medium bg-[var(--surface)] border border-[var(--border-hairline)] rounded-lg text-[var(--text-primary)]"
          >
            <option value="owner_preapproved">Owner · Preapproved</option>
            <option value="owner_review">Owner · Review (blocks writes)</option>
            <option value="guest_untrusted">Guest · Read Only</option>
          </select>
        </label>
      </div>

      {statusMessage && (
        <div
          className={`px-4 py-3 rounded-lg border text-xs font-medium ${
            statusMessage.ok
              ? 'bg-teal-50 border-teal-200 text-teal-950 dark:bg-teal-950/50 dark:border-teal-800 dark:text-teal-100'
              : 'bg-red-50 border-red-200 text-red-950 dark:bg-red-950/50 dark:border-red-900 dark:text-red-200'
          }`}
        >
          {statusMessage.text}
        </div>
      )}

      {/* Clean Asymmetric 2-Column Workspace: Left Form Rail + Right Ledger */}
      <div className="grid grid-cols-1 lg:grid-cols-12 gap-10 items-start">
        {/* Left: Single Focused Segmented Composer */}
        <div className="lg:col-span-4 space-y-5 lg:sticky lg:top-20">
          <div className="flex items-center gap-1 p-1 rounded-lg bg-[var(--surface-subtle)] border border-[var(--border-hairline)]">
            {(
              [
                { id: 'memory', label: 'Rule' },
                { id: 'watch', label: 'Watch' },
                { id: 'route', label: 'Route' },
              ] as const
            ).map((tab) => (
              <button
                key={tab.id}
                type="button"
                onClick={() => setActionTab(tab.id)}
                className={`flex-1 py-1.5 text-xs font-medium rounded-md transition-colors ${
                  actionTab === tab.id
                    ? 'bg-[var(--surface)] text-[var(--text-primary)] shadow-sm'
                    : 'text-[var(--text-muted)] hover:text-[var(--text-primary)]'
                }`}
              >
                {tab.label}
              </button>
            ))}
          </div>

          {actionTab === 'memory' && (
            <form onSubmit={handleSaveMemory} className="space-y-4">
              <div className="space-y-1">
                <h2 className="text-sm font-semibold text-[var(--text-primary)]">
                  Add private overlay rule
                </h2>
                <p className="text-xs text-[var(--text-muted)] tabular-nums">
                  Anchored at {currentPin.lat.toFixed(4)}, {currentPin.lon.toFixed(4)}
                </p>
              </div>
              <label className="block space-y-1.5 text-xs text-[var(--text-muted)]">
                <span>Target label</span>
                <input
                  type="text"
                  value={targetLabel}
                  onChange={(e) => setTargetLabel(e.target.value)}
                  className="w-full px-3 py-2 text-sm bg-[var(--surface)] border border-[var(--border-hairline)] rounded-lg text-[var(--text-primary)]"
                />
              </label>
              <label className="block space-y-1.5 text-xs text-[var(--text-muted)]">
                <span>Action</span>
                <select
                  value={ruleType}
                  onChange={(e) => setRuleType(e.target.value as 'add_avoid_rule' | 'upsert_note')}
                  className="w-full px-3 py-2 text-sm bg-[var(--surface)] border border-[var(--border-hairline)] rounded-lg text-[var(--text-primary)]"
                >
                  <option value="add_avoid_rule">Avoid rule</option>
                  <option value="upsert_note">Saved place note</option>
                </select>
              </label>
              <label className="block space-y-1.5 text-xs text-[var(--text-muted)]">
                <span>Condition tags</span>
                <input
                  type="text"
                  value={tagsInput}
                  onChange={(e) => setTagsInput(e.target.value)}
                  className="w-full px-3 py-2 text-xs font-mono bg-[var(--surface)] border border-[var(--border-hairline)] rounded-lg text-[var(--text-primary)]"
                />
              </label>
              <label className="block space-y-1.5 text-xs text-[var(--text-muted)]">
                <span>Note</span>
                <input
                  type="text"
                  value={noteInput}
                  onChange={(e) => setNoteInput(e.target.value)}
                  className="w-full px-3 py-2 text-sm bg-[var(--surface)] border border-[var(--border-hairline)] rounded-lg text-[var(--text-primary)]"
                />
              </label>
              <button
                type="submit"
                disabled={busy}
                className="w-full py-2.5 text-xs font-medium rounded-lg bg-slate-900 text-white hover:bg-slate-800 dark:bg-teal-500 dark:text-slate-950 dark:hover:bg-teal-400 disabled:opacity-50 transition-colors"
              >
                Save rule
              </button>
            </form>
          )}

          {actionTab === 'watch' && (
            <form onSubmit={handleAddWatch} className="space-y-4">
              <div className="space-y-1">
                <h2 className="text-sm font-semibold text-[var(--text-primary)]">
                  Register corridor watch
                </h2>
                <p className="text-xs text-[var(--text-muted)]">
                  Alerts proactively when open matching POIs lie along your path.
                </p>
              </div>
              <label className="block space-y-1.5 text-xs text-[var(--text-muted)]">
                <span>OSM categories</span>
                <input
                  type="text"
                  value={watchCategories}
                  onChange={(e) => setWatchCategories(e.target.value)}
                  className="w-full px-3 py-2 text-xs font-mono bg-[var(--surface)] border border-[var(--border-hairline)] rounded-lg text-[var(--text-primary)]"
                />
              </label>
              <label className="block space-y-1.5 text-xs text-[var(--text-muted)]">
                <span>Max detour (meters)</span>
                <input
                  type="number"
                  min={50}
                  max={2000}
                  step={50}
                  value={watchDetourM}
                  onChange={(e) => setWatchDetourM(Number(e.target.value))}
                  className="w-full px-3 py-2 text-xs font-mono bg-[var(--surface)] border border-[var(--border-hairline)] rounded-lg text-[var(--text-primary)]"
                />
              </label>
              <button
                type="submit"
                disabled={busy}
                className="w-full py-2.5 text-xs font-medium rounded-lg bg-slate-900 text-white hover:bg-slate-800 dark:bg-teal-500 dark:text-slate-950 dark:hover:bg-teal-400 disabled:opacity-50 transition-colors"
              >
                Activate watch
              </button>
            </form>
          )}

          {actionTab === 'route' && (
            <form onSubmit={handleDirectRoute} className="space-y-4">
              <div className="space-y-1">
                <h2 className="text-sm font-semibold text-[var(--text-primary)]">
                  Direct route call
                </h2>
                <p className="text-xs text-[var(--text-muted)]">
                  Bypasses the LLM and invokes <span className="font-mono">execute</span> directly.
                </p>
              </div>
              <label className="block space-y-1.5 text-xs text-[var(--text-muted)]">
                <span>Destination</span>
                <input
                  type="text"
                  value={routeDest}
                  onChange={(e) => setRouteDest(e.target.value)}
                  className="w-full px-3 py-2 text-sm bg-[var(--surface)] border border-[var(--border-hairline)] rounded-lg text-[var(--text-primary)]"
                />
              </label>
              <label className="block space-y-1.5 text-xs text-[var(--text-muted)]">
                <span>Vehicle</span>
                <select
                  value={routeVehicle}
                  onChange={(e) =>
                    setRouteVehicle(e.target.value as 'two_wheeler' | 'car' | 'walk')
                  }
                  className="w-full px-3 py-2 text-sm bg-[var(--surface)] border border-[var(--border-hairline)] rounded-lg text-[var(--text-primary)]"
                >
                  <option value="two_wheeler">Two-Wheeler</option>
                  <option value="car">Car</option>
                  <option value="walk">Walk</option>
                </select>
              </label>
              <button
                type="submit"
                disabled={busy}
                className="w-full py-2.5 text-xs font-medium rounded-lg bg-slate-900 text-white hover:bg-slate-800 dark:bg-teal-500 dark:text-slate-950 dark:hover:bg-teal-400 disabled:opacity-50 transition-colors"
              >
                Compute route
              </button>
            </form>
          )}
        </div>

        {/* Right: Clean Hairline Ledgers (zero card boxing!) */}
        <div className="lg:col-span-8 space-y-10">
          <section className="space-y-3">
            <div className="flex items-baseline justify-between">
              <h2 className="text-sm font-semibold text-[var(--text-primary)]">
                Overlay entries
              </h2>
              <span className="text-xs font-mono text-[var(--text-muted)] tabular-nums">
                {memory.length} stored
              </span>
            </div>
            {memory.length === 0 ? (
              <p className="py-8 text-xs text-[var(--text-muted)] border-t border-b border-[var(--border-hairline)]">
                No saved places or avoid rules yet. Use the form on the left to add your first entry.
              </p>
            ) : (
              <div className="border-t border-[var(--border-hairline)] divide-y divide-[var(--border-hairline)]">
                {memory.map((entry) => (
                  <div
                    key={entry.id}
                    className="py-3.5 flex items-start justify-between gap-4 text-xs"
                  >
                    <div className="min-w-0 space-y-1">
                      <div className="flex flex-wrap items-baseline gap-2">
                        <span className="font-semibold text-sm text-[var(--text-primary)]">
                          {entry.target_label}
                        </span>
                        <span className="font-mono text-[11px] text-teal-700 dark:text-teal-400">
                          {entry.rule_type}
                        </span>
                        {entry.tags.length > 0 && (
                          <span className="font-mono text-[11px] text-[var(--text-muted)]">
                            {entry.tags.join(' · ')}
                          </span>
                        )}
                      </div>
                      <p className="text-[var(--text-muted)] leading-relaxed">{entry.note}</p>
                    </div>
                    <button
                      type="button"
                      disabled={busy}
                      onClick={() =>
                        void runTool(
                          'memory',
                          { op: 'delete', target: entry.target_label },
                          `Deleted "${entry.target_label}"`,
                        )
                      }
                      aria-label={`Delete ${entry.target_label}`}
                      className="text-[var(--text-muted)] hover:text-red-700 dark:hover:text-red-400 p-1 shrink-0 disabled:opacity-40"
                    >
                      <Trash2 className="w-3.5 h-3.5" />
                    </button>
                  </div>
                ))}
              </div>
            )}
          </section>

          <section className="space-y-3">
            <div className="flex items-baseline justify-between">
              <h2 className="text-sm font-semibold text-[var(--text-primary)]">
                Corridor watches
              </h2>
              <span className="text-xs font-mono text-[var(--text-muted)] tabular-nums">
                {watches.length} active
              </span>
            </div>
            {watches.length === 0 ? (
              <p className="py-6 text-xs text-[var(--text-muted)] border-t border-b border-[var(--border-hairline)]">
                No passive corridor watches registered.
              </p>
            ) : (
              <div className="border-t border-[var(--border-hairline)] divide-y divide-[var(--border-hairline)]">
                {watches.map((w) => (
                  <div
                    key={w.watch_id}
                    className="py-3 flex items-center justify-between gap-4 text-xs"
                  >
                    <div>
                      <div className="font-mono font-medium text-[var(--text-primary)]">
                        {w.categories.join(', ')}
                      </div>
                      <div className="text-[var(--text-muted)] mt-0.5 tabular-nums">
                        Max detour {w.max_detour_m} m · owner {w.owner_module}
                      </div>
                    </div>
                    <button
                      type="button"
                      disabled={busy}
                      onClick={() =>
                        void runTool(
                          'watch',
                          { op: 'remove', watch_id: w.watch_id },
                          `Removed watch ${w.watch_id}`,
                        )
                      }
                      className="text-red-700 dark:text-red-400 hover:underline"
                    >
                      Remove
                    </button>
                  </div>
                ))}
              </div>
            )}
          </section>

          <section className="space-y-3">
            <div className="flex items-baseline justify-between">
              <h2 className="text-sm font-semibold text-[var(--text-primary)]">ETA geofences</h2>
              <span className="text-xs font-mono text-[var(--text-muted)] tabular-nums">
                {geofences.length} configured
              </span>
            </div>
            {geofences.length === 0 ? (
              <p className="py-6 text-xs text-[var(--text-muted)] border-t border-b border-[var(--border-hairline)]">
                No predictive ETA geofences configured yet.
              </p>
            ) : (
              <div className="border-t border-[var(--border-hairline)] divide-y divide-[var(--border-hairline)]">
                {geofences.map((g) => (
                  <div key={g.rule_id} className="py-3 text-xs">
                    <div className="font-medium text-[var(--text-primary)]">{g.target_label}</div>
                    <div className="font-mono text-[var(--text-muted)] mt-0.5 tabular-nums">
                      ETA &le; {g.eta_threshold_min} min · action {g.webhook_action}
                    </div>
                  </div>
                ))}
              </div>
            )}
          </section>
        </div>
      </div>
    </div>
  );
}
