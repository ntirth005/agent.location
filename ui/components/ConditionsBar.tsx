import type { Conditions } from '../types';

function trafficText(traffic: NonNullable<Conditions['traffic']>): string {
  if (!traffic.available) return 'Traffic unavailable';
  if (traffic.closures?.length) return 'Road closed nearby';
  if (traffic.jams?.length) return 'Traffic at a standstill';
  const speed = traffic.speed_vs_free_flow ?? 1;
  return `Traffic ${speed >= 0.85 ? 'clear' : speed >= 0.5 ? 'slow' : 'heavy'}`;
}

/** Weather, air and (when on) traffic at the pin, plus a line when moving the pin changed the route. */
export function ConditionsBar({
  conditions,
  routeNote,
}: {
  conditions: Conditions | null;
  routeNote: string | null;
}) {
  const weather = conditions?.weather;
  const air = conditions?.air;
  const parts: string[] = [];
  if (weather) {
    if (weather.temperature_c !== null) parts.push(`${Math.round(weather.temperature_c)} °C`);
    if (weather.rain_mm_per_hour > 0) {
      parts.push(`Rain ${weather.rain_mm_per_hour.toFixed(1)} mm/h`);
    } else if ((weather.rain_next_3h_mm ?? 0) > 0) {
      parts.push('Rain within 3 h');
    } else {
      parts.push('No rain');
    }
  }
  if (air) parts.push(`Air ${air.level} (PM2.5 ${Math.round(air.pm2_5)})`);
  if (conditions?.traffic) parts.push(trafficText(conditions.traffic));
  if (parts.length === 0 && !routeNote) return null;

  return (
    <div
      role="status"
      className="max-w-full space-y-1 px-3 py-1.5 rounded-lg text-xs bg-[var(--surface)]/95 border border-[var(--border-hairline)] text-[var(--text-primary)] shadow-sm pointer-events-none"
    >
      {parts.length > 0 && <div className="tabular-nums">{parts.join(' · ')}</div>}
      {routeNote && <div className="text-[var(--text-muted)]">{routeNote}</div>}
    </div>
  );
}
