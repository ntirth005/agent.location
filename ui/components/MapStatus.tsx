import { useState } from 'react';
import { AlertTriangle, CheckCircle2, RefreshCw } from 'lucide-react';
import { apiFetch } from '../lib/api';
import type { MapDownload } from '../types';

function progress(map: MapDownload): string {
  if (map.places === 'waiting') return 'Waiting for another download to finish';
  if (map.places === 'downloading') return 'Downloading places, then roads';
  const done = map.road_areas_downloaded + map.road_areas_failed;
  return `${map.places_stored.toLocaleString()} places stored · roads ${done} of ${map.road_areas_total}`;
}

function missing(map: MapDownload): string {
  if (map.problem) return map.problem;
  const parts: string[] = [];
  if (map.places === 'failed') parts.push('places did not download');
  if (map.places === 'partly_ready') parts.push('only the places closest to the pin downloaded');
  if (map.road_areas_failed > 0) {
    parts.push(`${map.road_areas_failed} of ${map.road_areas_total} road areas did not download`);
  }
  const text = parts.join('; ');
  const again =
    map.retry_in_s === null
      ? ''
      : map.retry_in_s < 60
        ? '. Trying again in under a minute'
        : `. Trying again in about ${Math.round(map.retry_in_s / 60)} min`;
  return text.charAt(0).toUpperCase() + text.slice(1) + again;
}

/** Whether the places and roads around the pin are all downloaded, so searching can start. */
export function MapStatus({ map, moving }: { map: MapDownload | null; moving: boolean }) {
  const [retrying, setRetrying] = useState(false);
  if (!map && !moving) return null;

  const busy = moving || !map || map.status === 'downloading';
  const ready = !busy && map.status === 'ready';

  const retry = async () => {
    setRetrying(true);
    try {
      await apiFetch('/api/map/retry', { method: 'POST' });
    } catch {
      // The status stays as it is, with the button still there.
    } finally {
      setRetrying(false);
    }
  };

  const title = busy
    ? 'Map is downloading'
    : ready
      ? 'Map ready'
      : map.status === 'failed'
        ? 'Map not downloaded'
        : 'Map partly downloaded';
  const detail = busy
    ? map && !moving
      ? progress(map)
      : 'Moving the pin'
    : ready
      ? `${map.places_stored.toLocaleString()} places and all roads stored`
      : missing(map);

  return (
    <div
      role="status"
      data-map-status={busy ? 'downloading' : map.status}
      className="flex items-center gap-2 max-w-full px-3 py-1.5 rounded-lg text-xs bg-[var(--surface)]/95 border border-[var(--border-hairline)] text-[var(--text-primary)] shadow-sm"
    >
      {busy ? (
        <RefreshCw className="w-4 h-4 shrink-0 animate-spin text-[var(--text-muted)]" />
      ) : ready ? (
        <CheckCircle2 className="w-4 h-4 shrink-0 text-emerald-700 dark:text-emerald-400" />
      ) : (
        <AlertTriangle className="w-4 h-4 shrink-0 text-amber-700 dark:text-amber-400" />
      )}
      <div className="min-w-0">
        <div className="font-semibold">{title}</div>
        <div className="text-[var(--text-muted)] tabular-nums">{detail}</div>
      </div>
      {!busy && !ready && (
        <button
          type="button"
          onClick={() => void retry()}
          disabled={retrying}
          className="ml-1 px-2 py-1 rounded-md font-medium border border-[var(--border-hairline)] hover:bg-[var(--surface-subtle)] disabled:opacity-50"
        >
          Retry
        </button>
      )}
    </div>
  );
}
