import { useState } from 'react';
import type { FormEvent } from 'react';
import { MapPin, RefreshCw, Search, X } from 'lucide-react';
import { apiFetch } from '../lib/api';

interface FoundPlace {
  name: string;
  detail: string;
  lat: number;
  lon: number;
  distance_km: number;
}

interface PlaceSearchProps {
  onPick: (lat: number, lon: number, label: string) => Promise<void>;
}

/** Finds a city, address or shop anywhere by name and moves the pin to the one picked. */
export function PlaceSearch({ onPick }: PlaceSearchProps) {
  const [query, setQuery] = useState('');
  const [places, setPlaces] = useState<FoundPlace[] | null>(null);
  const [note, setNote] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  const clear = () => {
    setPlaces(null);
    setNote(null);
  };

  const search = async (e: FormEvent) => {
    e.preventDefault();
    const q = query.trim();
    if (!q || busy) return;
    clear();
    setBusy(true);
    try {
      const res = await apiFetch(`/api/places/search?q=${encodeURIComponent(q)}`);
      const data = await res.json().catch(() => ({}));
      if (!res.ok) throw new Error(data.error || `HTTP ${res.status}`);
      setPlaces(data.places);
      if (data.places.length === 0) setNote(`Nothing found for "${q}".`);
    } catch (err) {
      setNote(err instanceof Error ? err.message : 'The search failed.');
    } finally {
      setBusy(false);
    }
  };

  const pick = async (p: FoundPlace) => {
    clear();
    setQuery(p.name);
    try {
      await onPick(p.lat, p.lon, p.name);
    } catch (err) {
      setNote(err instanceof Error ? err.message : 'The pin could not be moved.');
    }
  };

  return (
    <div className="w-72 sm:w-80 max-w-full rounded-xl bg-[var(--surface)]/95 backdrop-blur-md border border-[var(--border-hairline)] shadow-[0_8px_28px_rgba(0,0,0,0.10)] dark:shadow-[0_10px_30px_rgba(0,0,0,0.45)]">
      <form onSubmit={search} role="search" className="flex items-center gap-1 p-1">
        <input
          type="text"
          enterKeyHint="search"
          value={query}
          maxLength={200}
          onChange={(e) => {
            setQuery(e.target.value);
            clear();
          }}
          onKeyDown={(e) => e.key === 'Escape' && clear()}
          placeholder="Search a city, place or shop"
          aria-label="Search a city, place or shop"
          className="flex-1 min-w-0 px-2.5 py-1.5 rounded-lg bg-transparent text-xs text-[var(--text-primary)] placeholder:text-[var(--text-muted)]"
        />
        {query && !busy && (
          <button
            type="button"
            onClick={() => {
              setQuery('');
              clear();
            }}
            aria-label="Clear search"
            className="p-1.5 rounded-lg text-[var(--text-muted)] hover:text-[var(--text-primary)]"
          >
            <X className="w-3.5 h-3.5" />
          </button>
        )}
        <button
          type="submit"
          disabled={busy || !query.trim()}
          aria-label="Search"
          className="p-2 rounded-lg text-teal-700 dark:text-teal-400 hover:bg-[var(--surface-subtle)] disabled:opacity-50"
        >
          {busy ? <RefreshCw className="w-3.5 h-3.5 animate-spin" /> : <Search className="w-3.5 h-3.5" />}
        </button>
      </form>
      <div aria-live="polite">
        {note && <p className="px-3.5 pb-2.5 text-xs text-[var(--text-muted)]">{note}</p>}
        {places && places.length > 0 && (
          <ul className="max-h-[45vh] overflow-y-auto p-1 border-t border-[var(--border-hairline)]">
            {places.map((p) => (
              <li key={`${p.lat},${p.lon},${p.name}`}>
                <button
                  type="button"
                  onClick={() => void pick(p)}
                  className="w-full flex items-start gap-2 px-2.5 py-2 rounded-lg text-left text-xs hover:bg-[var(--surface-subtle)]"
                >
                  <MapPin className="w-3.5 h-3.5 mt-0.5 text-teal-700 dark:text-teal-400 shrink-0" />
                  <span className="flex-1 min-w-0">
                    <span className="block font-medium text-[var(--text-primary)] truncate">{p.name}</span>
                    <span className="block text-[11px] text-[var(--text-muted)] truncate">{p.detail}</span>
                  </span>
                  <span className="text-[11px] text-[var(--text-muted)] tabular-nums shrink-0">
                    {p.distance_km < 10 ? p.distance_km.toFixed(1) : Math.round(p.distance_km)} km
                  </span>
                </button>
              </li>
            ))}
          </ul>
        )}
      </div>
    </div>
  );
}
