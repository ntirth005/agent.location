import { useState } from 'react';
import { Bell, Compass, Plus, Shield, Trash2 } from 'lucide-react';
import type {
  ActiveWatch,
  AuthPreset,
  GeofenceRule,
  OverlayEntry,
} from '../types';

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
  const [targetLabel, setTargetLabel] = useState('Andheri Subway');
  const [ruleType, setRuleType] = useState<'add_avoid_rule' | 'upsert_note'>('add_avoid_rule');
  const [tagsInput, setTagsInput] = useState('waterlogged_rain');
  const [noteInput, setNoteInput] = useState('Floods heavily during monsoon rain; detour around it.');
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
        const errMsg =
          typeof reply.error === 'string'
            ? reply.error
            : JSON.stringify(reply);
        setStatusMessage({
          ok: false,
          text: `[${errCode}] ${errMsg}`,
        });
      }
    } catch (err) {
      setStatusMessage({
        ok: false,
        text: err instanceof Error ? err.message : String(err),
      });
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
      `Saved ${ruleType} for "${targetLabel.trim()}" via location.sock`,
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
      `Registered passive corridor watch for ${categories.join(', ')}`,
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
      `Computed guided route to "${routeDest.trim()}" via location.sock — view on Map & Agent tab.`,
    );
  };

  return (
    <div className="space-y-6">
      {/* Write-Safety Authorization Header + Live Feedback */}
      <div className="bg-white border border-slate-200 rounded-lg p-4 flex flex-wrap items-center justify-between gap-4">
        <div>
          <h2 className="text-sm font-semibold text-slate-900">
            Private Spatial Memory, Corridor Watches & Direct <span className="font-mono">location.sock</span> Test
          </h2>
          <p className="text-xs text-slate-500 mt-0.5">
            Switch authorization below to verify that <span className="font-mono">locationd</span> rejects
            mutations with <span className="font-mono">forbidden</span> unless{' '}
            <span className="font-mono">owner_typed + preapproved</span>.
          </p>
        </div>

        <label className="flex items-center gap-2 text-xs text-slate-700">
          <Shield className="w-4 h-4 text-slate-500" />
          <span>Caller Policy</span>
          <select
            value={authPreset}
            onChange={(e) => onAuthPresetChange(e.target.value as AuthPreset)}
            className="px-2.5 py-1.5 text-xs font-medium bg-slate-50 border border-slate-300 rounded-md text-slate-900 focus:outline-none focus:ring-2 focus:ring-teal-600"
          >
            <option value="owner_preapproved">Owner · Preapproved (Writes Allowed)</option>
            <option value="owner_review">Owner · Review (Returns forbidden)</option>
            <option value="guest_untrusted">Guest · Read Only (Returns forbidden)</option>
          </select>
        </label>
      </div>

      {statusMessage && (
        <div
          className={`px-4 py-3 rounded-lg border text-xs font-medium ${
            statusMessage.ok
              ? 'bg-teal-50 border-teal-200 text-teal-900'
              : 'bg-red-50 border-red-200 text-red-900'
          }`}
        >
          {statusMessage.text}
        </div>
      )}

      {/* Forms Grid */}
      <div className="grid grid-cols-1 lg:grid-cols-3 gap-6">
        {/* Direct Route Execute Form */}
        <form
          onSubmit={handleDirectRoute}
          className="bg-white border border-slate-200 rounded-lg p-5 space-y-3.5"
        >
          <div className="flex items-center gap-2">
            <Compass className="w-4 h-4 text-teal-700" />
            <h3 className="text-sm font-semibold text-slate-900">
              Direct Route via <span className="font-mono">execute</span>
            </h3>
          </div>
          <p className="text-xs text-slate-500">
            Calls <span className="font-mono">location.sock</span> directly from your current drop-in
            pin (<span className="font-mono">{currentPin.lat.toFixed(4)}, {currentPin.lon.toFixed(4)}</span>).
          </p>
          <label className="block space-y-1 text-xs text-slate-700">
            <span>Destination Name or Landmark</span>
            <input
              type="text"
              value={routeDest}
              onChange={(e) => setRouteDest(e.target.value)}
              className="w-full px-3 py-1.5 text-xs bg-slate-50 border border-slate-300 rounded-md focus:outline-none focus:ring-2 focus:ring-teal-600"
            />
          </label>
          <label className="block space-y-1 text-xs text-slate-700">
            <span>Vehicle Profile</span>
            <select
              value={routeVehicle}
              onChange={(e) =>
                setRouteVehicle(e.target.value as 'two_wheeler' | 'car' | 'walk')
              }
              className="w-full px-3 py-1.5 text-xs bg-slate-50 border border-slate-300 rounded-md focus:outline-none focus:ring-2 focus:ring-teal-600"
            >
              <option value="two_wheeler">Two-Wheeler</option>
              <option value="car">Car</option>
              <option value="walk">Walk</option>
            </select>
          </label>
          <button
            type="submit"
            disabled={busy}
            className="w-full inline-flex items-center justify-center gap-1.5 px-3 py-2 text-xs font-medium text-white bg-slate-900 rounded-md hover:bg-slate-800 disabled:opacity-50"
          >
            Compute Route on 2D Map
          </button>
        </form>

        {/* Add Private Overlay Rule Form */}
        <form
          onSubmit={handleSaveMemory}
          className="bg-white border border-slate-200 rounded-lg p-5 space-y-3.5"
        >
          <div className="flex items-center gap-2">
            <Plus className="w-4 h-4 text-teal-700" />
            <h3 className="text-sm font-semibold text-slate-900">
              Add Personal Spatial Memory
            </h3>
          </div>
          <div className="grid grid-cols-2 gap-2.5">
            <label className="block space-y-1 text-xs text-slate-700">
              <span>Target Label</span>
              <input
                type="text"
                value={targetLabel}
                onChange={(e) => setTargetLabel(e.target.value)}
                className="w-full px-2.5 py-1.5 text-xs bg-slate-50 border border-slate-300 rounded-md focus:outline-none focus:ring-2 focus:ring-teal-600"
              />
            </label>
            <label className="block space-y-1 text-xs text-slate-700">
              <span>Rule Action</span>
              <select
                value={ruleType}
                onChange={(e) =>
                  setRuleType(e.target.value as 'add_avoid_rule' | 'upsert_note')
                }
                className="w-full px-2.5 py-1.5 text-xs bg-slate-50 border border-slate-300 rounded-md focus:outline-none focus:ring-2 focus:ring-teal-600"
              >
                <option value="add_avoid_rule">Avoid Rule</option>
                <option value="upsert_note">Saved Place Note</option>
              </select>
            </label>
          </div>
          <label className="block space-y-1 text-xs text-slate-700">
            <span>Condition Tags (comma-separated)</span>
            <input
              type="text"
              value={tagsInput}
              onChange={(e) => setTagsInput(e.target.value)}
              className="w-full px-2.5 py-1.5 text-xs font-mono bg-slate-50 border border-slate-300 rounded-md focus:outline-none focus:ring-2 focus:ring-teal-600"
            />
          </label>
          <label className="block space-y-1 text-xs text-slate-700">
            <span>Personal Note</span>
            <input
              type="text"
              value={noteInput}
              onChange={(e) => setNoteInput(e.target.value)}
              className="w-full px-2.5 py-1.5 text-xs bg-slate-50 border border-slate-300 rounded-md focus:outline-none focus:ring-2 focus:ring-teal-600"
            />
          </label>
          <button
            type="submit"
            disabled={busy}
            className="w-full inline-flex items-center justify-center gap-1.5 px-3 py-2 text-xs font-medium text-white bg-teal-700 rounded-md hover:bg-teal-800 disabled:opacity-50"
          >
            Save to Private Overlay DB
          </button>
        </form>

        {/* Register Passive Corridor Watch Form */}
        <form
          onSubmit={handleAddWatch}
          className="bg-white border border-slate-200 rounded-lg p-5 space-y-3.5"
        >
          <div className="flex items-center gap-2">
            <Bell className="w-4 h-4 text-teal-700" />
            <h3 className="text-sm font-semibold text-slate-900">
              Register Passive Corridor Watch
            </h3>
          </div>
          <p className="text-xs text-slate-500">
            Triggers a proactive <span className="font-mono">agent.sock</span> ask when you ride
            past matching open POIs.
          </p>
          <label className="block space-y-1 text-xs text-slate-700">
            <span>OSM Categories</span>
            <input
              type="text"
              value={watchCategories}
              onChange={(e) => setWatchCategories(e.target.value)}
              className="w-full px-2.5 py-1.5 text-xs font-mono bg-slate-50 border border-slate-300 rounded-md focus:outline-none focus:ring-2 focus:ring-teal-600"
            />
          </label>
          <label className="block space-y-1 text-xs text-slate-700">
            <span>Max Detour Radius (meters)</span>
            <input
              type="number"
              min={50}
              max={2000}
              step={50}
              value={watchDetourM}
              onChange={(e) => setWatchDetourM(Number(e.target.value))}
              className="w-full px-2.5 py-1.5 text-xs font-mono bg-slate-50 border border-slate-300 rounded-md focus:outline-none focus:ring-2 focus:ring-teal-600"
            />
          </label>
          <button
            type="submit"
            disabled={busy}
            className="w-full inline-flex items-center justify-center gap-1.5 px-3 py-2 text-xs font-medium text-white bg-teal-700 rounded-md hover:bg-teal-800 disabled:opacity-50"
          >
            Activate Corridor Watch
          </button>
        </form>
      </div>

      {/* Stored Private Overlay Entries Table */}
      <div className="bg-white border border-slate-200 rounded-lg overflow-hidden">
        <div className="px-5 py-3.5 border-b border-slate-200 flex items-center justify-between">
          <h3 className="text-sm font-semibold text-slate-900">
            Private Overlay Entries ({memory.length})
          </h3>
          <span className="text-xs text-slate-500">Stored in local SQLite overlay table</span>
        </div>
        {memory.length === 0 ? (
          <div className="p-6 text-xs text-slate-500">
            No personal spatial notes or avoid rules saved yet.
          </div>
        ) : (
          <div className="overflow-x-auto">
            <table className="w-full text-left text-xs">
              <thead className="bg-slate-50 border-b border-slate-200 text-slate-600">
                <tr>
                  <th className="px-4 py-2.5 font-medium">Target</th>
                  <th className="px-4 py-2.5 font-medium">Rule</th>
                  <th className="px-4 py-2.5 font-medium">Tags</th>
                  <th className="px-4 py-2.5 font-medium">Note</th>
                  <th className="px-4 py-2.5 font-medium text-right">Action</th>
                </tr>
              </thead>
              <tbody className="divide-y divide-slate-200">
                {memory.map((entry) => (
                  <tr key={entry.id} className="hover:bg-slate-50/60">
                    <td className="px-4 py-2.5 font-medium text-slate-900">
                      {entry.target_label}
                    </td>
                    <td className="px-4 py-2.5 font-mono text-slate-700">{entry.rule_type}</td>
                    <td className="px-4 py-2.5 font-mono text-slate-600">
                      {entry.tags.join(', ') || '—'}
                    </td>
                    <td className="px-4 py-2.5 text-slate-600 max-w-md truncate">{entry.note}</td>
                    <td className="px-4 py-2.5 text-right">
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
                        className="inline-flex items-center gap-1 text-red-700 hover:text-red-900 disabled:opacity-40"
                      >
                        <Trash2 className="w-3.5 h-3.5" />
                        Delete
                      </button>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
      </div>

      {/* Active Watches & Geofences */}
      <div className="grid grid-cols-1 lg:grid-cols-2 gap-6">
        <div className="bg-white border border-slate-200 rounded-lg overflow-hidden">
          <div className="px-5 py-3.5 border-b border-slate-200">
            <h3 className="text-sm font-semibold text-slate-900">
              Active Corridor Watches ({watches.length})
            </h3>
          </div>
          {watches.length === 0 ? (
            <div className="p-5 text-xs text-slate-500">No corridor watches registered.</div>
          ) : (
            <div className="divide-y divide-slate-200">
              {watches.map((w) => (
                <div
                  key={w.watch_id}
                  className="px-5 py-3 flex items-center justify-between gap-3 text-xs"
                >
                  <div>
                    <div className="font-mono font-medium text-slate-900">
                      {w.categories.join(', ')}
                    </div>
                    <div className="text-slate-500 mt-0.5">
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
                    className="inline-flex items-center gap-1 text-red-700 hover:text-red-900"
                  >
                    <Trash2 className="w-3.5 h-3.5" />
                    Remove
                  </button>
                </div>
              ))}
            </div>
          )}
        </div>

        <div className="bg-white border border-slate-200 rounded-lg overflow-hidden">
          <div className="px-5 py-3.5 border-b border-slate-200">
            <h3 className="text-sm font-semibold text-slate-900">
              ETA Geofences ({geofences.length})
            </h3>
          </div>
          {geofences.length === 0 ? (
            <div className="p-5 text-xs text-slate-500">
              No predictive ETA geofences configured yet.
            </div>
          ) : (
            <div className="divide-y divide-slate-200">
              {geofences.map((g) => (
                <div key={g.rule_id} className="px-5 py-3 text-xs">
                  <div className="font-medium text-slate-900">{g.target_label}</div>
                  <div className="text-slate-500 font-mono mt-0.5">
                    ETA &le; {g.eta_threshold_min} min · action: {g.webhook_action}
                  </div>
                </div>
              ))}
            </div>
          )}
        </div>
      </div>
    </div>
  );
}
