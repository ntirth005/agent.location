import { useState } from 'react';
import { Bell, Eye, MapPinOff, Shield, Trash2 } from 'lucide-react';
import type { ActiveWatch, AuthPreset, GeofenceRule, OverlayEntry } from '../types';
import { CARD, INPUT, PageHeader, PRIMARY_BUTTON, Segmented } from './page';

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
  const [targetLabel, setTargetLabel] = useState('Harmu Road');
  const [ruleType, setRuleType] = useState<'add_avoid_rule' | 'upsert_note'>('add_avoid_rule');
  const [tagsInput, setTagsInput] = useState('waterlogged_rain');
  const [noteInput, setNoteInput] = useState(
    'Floods heavily during monsoon rain; detour around it.',
  );
  const [watchCategories, setWatchCategories] = useState('supermarket, pharmacy');
  const [watchDetourM, setWatchDetourM] = useState(350);
  const [routeDest, setRouteDest] = useState('Ranchi Railway Station');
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
      `Saved "${targetLabel.trim()}"`,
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

  const remove = (
    args: Record<string, unknown>,
    tool: 'memory' | 'watch',
    label: string,
    done: string,
  ) => (
    <button
      type="button"
      disabled={busy}
      onClick={() => void runTool(tool, args, done)}
      aria-label={label}
      className="text-[var(--text-muted)] hover:text-red-700 dark:hover:text-red-400 p-1 shrink-0 disabled:opacity-40"
    >
      <Trash2 className="w-4 h-4" />
    </button>
  );

  const lists = [
    {
      icon: MapPinOff,
      title: 'Places and roads to avoid',
      empty: 'Nothing saved yet. Try "always avoid Harmu Road" in the chat, or use the form.',
      rows: memory.map((entry) => ({
        key: entry.id,
        name: entry.target_label,
        detail: [entry.rule_type === 'upsert_note' ? 'Saved place' : 'Avoid', entry.note]
          .filter(Boolean)
          .join(' · '),
        action: remove({ op: 'delete', target: entry.target_label }, 'memory', `Delete ${entry.target_label}`, `Deleted ${entry.target_label}`),
      })),
    },
    {
      icon: Eye,
      title: 'Shops to watch for',
      empty: 'No watches yet. A watch tells you when a matching shop is coming up on your way.',
      rows: watches.map((w) => ({
        key: w.watch_id,
        name: w.categories.join(', '),
        detail: `Within a ${w.max_detour_m} m detour`,
        action: remove({ op: 'remove', watch_id: w.watch_id }, 'watch', `Remove watch for ${w.categories.join(', ')}`, `Stopped watching for ${w.categories.join(', ')}`),
      })),
    },
    {
      icon: Bell,
      title: 'Arrival reminders',
      empty: 'No reminders yet. One fires when you are a set number of minutes from a place.',
      rows: geofences.map((g) => ({
        key: g.rule_id,
        name: g.target_label,
        detail: `${g.eta_threshold_min} min before arrival · ${g.webhook_action}`,
        action: null,
      })),
    },
  ];

  return (
    <div className="space-y-10 pb-12">
      <PageHeader
        title="What the map remembers for you."
        aside={
          <label className="flex items-center gap-2 text-xs text-[var(--text-muted)]">
            <Shield className="w-4 h-4 shrink-0" />
            <span>Acting as</span>
            <select
              value={authPreset}
              onChange={(e) => onAuthPresetChange(e.target.value as AuthPreset)}
              className={INPUT}
            >
              <option value="owner_preapproved">Owner (can save)</option>
              <option value="owner_review">Owner, review (saving blocked)</option>
              <option value="guest_untrusted">Guest (read only)</option>
            </select>
          </label>
        }
      >
        Save a road to avoid or a shop to watch for, and every future route takes it into account.
        This list is shared by everyone who uses this server.
      </PageHeader>

      {statusMessage && (
        <div
          role="status"
          className={`px-4 py-3 rounded-lg border text-sm ${
            statusMessage.ok
              ? 'bg-teal-50 border-teal-200 text-teal-950 dark:bg-teal-950/50 dark:border-teal-800 dark:text-teal-100'
              : 'bg-red-50 border-red-200 text-red-950 dark:bg-red-950/50 dark:border-red-900 dark:text-red-200'
          }`}
        >
          {statusMessage.text}
        </div>
      )}

      <div className="grid grid-cols-1 lg:grid-cols-12 gap-8 items-start">
        <div className={`lg:col-span-5 p-6 space-y-5 ${CARD}`}>
          <Segmented
            value={actionTab}
            onChange={setActionTab}
            options={[
              { id: 'memory', label: 'Avoid or save' },
              { id: 'watch', label: 'Watch' },
              { id: 'route', label: 'Test a route' },
            ]}
          />

          {actionTab === 'memory' && (
            <form onSubmit={handleSaveMemory} className="space-y-4">
              <label className="block space-y-1.5 text-xs font-medium text-[var(--text-muted)]">
                <span>Road or place name</span>
                <input type="text" value={targetLabel} onChange={(e) => setTargetLabel(e.target.value)} className={INPUT} />
              </label>
              <label className="block space-y-1.5 text-xs font-medium text-[var(--text-muted)]">
                <span>What to do</span>
                <select
                  value={ruleType}
                  onChange={(e) => setRuleType(e.target.value as 'add_avoid_rule' | 'upsert_note')}
                  className={INPUT}
                >
                  <option value="add_avoid_rule">Always avoid it</option>
                  <option value="upsert_note">Save it as a place (at the current pin)</option>
                </select>
              </label>
              <label className="block space-y-1.5 text-xs font-medium text-[var(--text-muted)]">
                <span>Only when (optional tag)</span>
                <input type="text" value={tagsInput} onChange={(e) => setTagsInput(e.target.value)} className={INPUT} />
              </label>
              <label className="block space-y-1.5 text-xs font-medium text-[var(--text-muted)]">
                <span>Note</span>
                <input type="text" value={noteInput} onChange={(e) => setNoteInput(e.target.value)} className={INPUT} />
              </label>
              <button type="submit" disabled={busy} className={`w-full ${PRIMARY_BUTTON}`}>
                Save
              </button>
            </form>
          )}

          {actionTab === 'watch' && (
            <form onSubmit={handleAddWatch} className="space-y-4">
              <label className="block space-y-1.5 text-xs font-medium text-[var(--text-muted)]">
                <span>Kinds of shop, separated by commas</span>
                <input type="text" value={watchCategories} onChange={(e) => setWatchCategories(e.target.value)} className={INPUT} />
              </label>
              <label className="block space-y-1.5 text-xs font-medium text-[var(--text-muted)]">
                <span>Longest detour in metres</span>
                <input
                  type="number"
                  min={50}
                  max={2000}
                  step={50}
                  value={watchDetourM}
                  onChange={(e) => setWatchDetourM(Number(e.target.value))}
                  className={INPUT}
                />
              </label>
              <button type="submit" disabled={busy} className={`w-full ${PRIMARY_BUTTON}`}>
                Start watching
              </button>
            </form>
          )}

          {actionTab === 'route' && (
            <form onSubmit={handleDirectRoute} className="space-y-4">
              <p className="text-xs text-[var(--text-muted)]">
                Asks the routing engine directly, without the chat model.
              </p>
              <label className="block space-y-1.5 text-xs font-medium text-[var(--text-muted)]">
                <span>Destination</span>
                <input type="text" value={routeDest} onChange={(e) => setRouteDest(e.target.value)} className={INPUT} />
              </label>
              <label className="block space-y-1.5 text-xs font-medium text-[var(--text-muted)]">
                <span>Vehicle</span>
                <select
                  value={routeVehicle}
                  onChange={(e) => setRouteVehicle(e.target.value as 'two_wheeler' | 'car' | 'walk')}
                  className={INPUT}
                >
                  <option value="two_wheeler">Two-wheeler</option>
                  <option value="car">Car</option>
                  <option value="walk">Walk</option>
                </select>
              </label>
              <button type="submit" disabled={busy} className={`w-full ${PRIMARY_BUTTON}`}>
                Plan route
              </button>
            </form>
          )}
        </div>

        <div className="lg:col-span-7 space-y-4">
          {lists.map(({ icon: Icon, title, empty, rows }) => (
            <section key={title} className={`p-6 ${CARD}`}>
              <div className="flex items-center gap-3">
                <Icon className="w-5 h-5 text-teal-700 dark:text-teal-400 shrink-0" />
                <h2 className="flex-1 text-base font-semibold text-[var(--text-primary)]">{title}</h2>
                <span className="text-xs text-[var(--text-muted)] tabular-nums">{rows.length}</span>
              </div>
              {rows.length === 0 ? (
                <p className="mt-3 text-sm text-[var(--text-muted)] leading-relaxed">{empty}</p>
              ) : (
                <ul className="mt-3 divide-y divide-[var(--border-hairline)]">
                  {rows.map((row) => (
                    <li key={row.key} className="py-3 flex items-center justify-between gap-4">
                      <div className="min-w-0">
                        <div className="text-sm font-semibold text-[var(--text-primary)] break-words">{row.name}</div>
                        <div className="text-xs text-[var(--text-muted)]">{row.detail}</div>
                      </div>
                      {row.action}
                    </li>
                  ))}
                </ul>
              )}
            </section>
          ))}
        </div>
      </div>
    </div>
  );
}
