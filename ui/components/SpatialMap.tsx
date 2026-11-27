import { useEffect, useMemo, useRef, useState } from 'react';
import L from 'leaflet';
import {
  Crosshair,
  MapPin,
  Navigation,
  Pause,
  Play,
  RefreshCw,
  StepForward,
} from 'lucide-react';
import { decodePolyline6, haversineMeters, sampleAlongPolyline } from '../lib/polyline';
import type {
  AmbientContext,
  BuildingFootprint,
  MapPoi,
  OverlayEntry,
  SpatialResult,
} from '../types';

interface SpatialMapProps {
  currentPin: { lat: number; lon: number; label: string };
  snapshot: AmbientContext;
  activeRoute: SpatialResult | null;
  mapPois: MapPoi[];
  mapBuildings: BuildingFootprint[];
  memory: OverlayEntry[];
  lastOsmNote: string;
  isSyncingPin: boolean;
  onDropPin: (lat: number, lon: number, label?: string, syncOsm?: boolean) => Promise<void>;
  onSendTelemetry: (fix: {
    lat: number;
    lon: number;
    speed_mps: number;
    heading_deg: number;
    vehicle_hint: string;
  }) => Promise<void>;
}

const QUICK_LOCATIONS = [
  { label: 'Mumbai · Dadar', lat: 19.0178, lon: 72.8478 },
  { label: 'Mumbai · Bandra', lat: 19.0596, lon: 72.8295 },
  { label: 'Delhi · CP', lat: 28.6315, lon: 77.2167 },
  { label: 'Bengaluru · MG Rd', lat: 12.9716, lon: 77.5946 },
  { label: 'Hyderabad · HITEC', lat: 17.4435, lon: 78.3772 },
  { label: 'Pune · Koregaon', lat: 18.5362, lon: 73.894 },
];

const CATEGORY_COLORS: Record<string, string> = {
  supermarket: '#0f766e',
  pharmacy: '#dc2626',
  fuel: '#d97706',
  hospital: '#b91c1c',
  cafe: '#7c2d12',
  station: '#1d4ed8',
  place: '#475569',
  landmark: '#334155',
};

function createPinIcon(headingDeg: number, isMoving: boolean) {
  return L.divIcon({
    className: 'custom-rider-pin',
    html: `<div style="width:28px;height:28px;border-radius:9999px;background:#0f172a;border:3px solid #ffffff;box-shadow:0 2px 8px rgba(15,23,42,0.35);display:flex;align-items:center;justify-content:center;transform:rotate(${headingDeg}deg);">
      <div style="width:0;height:0;border-left:5px solid transparent;border-right:5px solid transparent;border-bottom:10px solid ${isMoving ? '#14b8a6' : '#f8fafc'};transform:translateY(-1px);"></div>
    </div>`,
    iconSize: [28, 28],
    iconAnchor: [14, 14],
  });
}

export function SpatialMap({
  currentPin,
  snapshot,
  activeRoute,
  mapPois,
  mapBuildings,
  memory,
  lastOsmNote,
  isSyncingPin,
  onDropPin,
  onSendTelemetry,
}: SpatialMapProps) {
  const mapContainerRef = useRef<HTMLDivElement | null>(null);
  const mapRef = useRef<L.Map | null>(null);
  const layersRef = useRef<{
    buildings: L.LayerGroup;
    pois: L.LayerGroup;
    memory: L.LayerGroup;
    route: L.LayerGroup;
    rider: L.LayerGroup;
  } | null>(null);

  const [latInput, setLatInput] = useState(currentPin.lat.toFixed(6));
  const [lonInput, setLonInput] = useState(currentPin.lon.toFixed(6));
  const [pinDropMode, setPinDropMode] = useState(false);
  const [showBuildings, setShowBuildings] = useState(true);
  const [showPois, setShowPois] = useState(true);

  // Live ride simulator state along the active decoded polyline.
  const [simSpeedKph, setSimSpeedKph] = useState(52);
  const [simDistanceM, setSimDistanceM] = useState(0);
  const [isPlayingRide, setIsPlayingRide] = useState(false);
  const [simPos, setSimPos] = useState<{ lat: number; lon: number; headingDeg: number } | null>(
    null,
  );

  const pinDropModeRef = useRef(pinDropMode);
  pinDropModeRef.current = pinDropMode;
  const onDropPinRef = useRef(onDropPin);
  onDropPinRef.current = onDropPin;
  const lastFittedPolylineRef = useRef<string | null>(null);
  const routeBoundsRef = useRef<L.LatLngBounds | null>(null);

  const decodedRoute = useMemo(
    () => (activeRoute?.encoded_polyline6 ? decodePolyline6(activeRoute.encoded_polyline6) : []),
    [activeRoute?.encoded_polyline6],
  );

  const routeTotalMeters = useMemo(() => {
    let total = 0;
    for (let i = 0; i < decodedRoute.length - 1; i++) {
      total += haversineMeters(decodedRoute[i], decodedRoute[i + 1]);
    }
    return total;
  }, [decodedRoute]);

  useEffect(() => {
    setLatInput(currentPin.lat.toFixed(6));
    setLonInput(currentPin.lon.toFixed(6));
  }, [currentPin.lat, currentPin.lon]);

  // Reset simulator distance when route polyline changes.
  useEffect(() => {
    setSimDistanceM(0);
    setIsPlayingRide(false);
    setSimPos(null);
  }, [activeRoute?.encoded_polyline6]);

  // Initialize Leaflet 2D map once.
  useEffect(() => {
    if (!mapContainerRef.current || mapRef.current) return;

    const map = L.map(mapContainerRef.current, {
      center: [currentPin.lat, currentPin.lon],
      zoom: 15,
      zoomControl: true,
      preferCanvas: false,
    });

    L.tileLayer('https://tile.openstreetmap.org/{z}/{x}/{y}.png', {
      maxZoom: 19,
      attribution: '&copy; OpenStreetMap contributors',
    }).addTo(map);

    const buildings = L.layerGroup().addTo(map);
    const pois = L.layerGroup().addTo(map);
    const memoryLayer = L.layerGroup().addTo(map);
    const route = L.layerGroup().addTo(map);
    const rider = L.layerGroup().addTo(map);

    map.on('click', (ev: L.LeafletMouseEvent) => {
      if (!pinDropModeRef.current) return;
      const { lat, lng } = ev.latlng;
      setPinDropMode(false);
      void onDropPinRef.current(lat, lng, `Dropped Pin (${lat.toFixed(4)}, ${lng.toFixed(4)})`, true);
    });

    mapRef.current = map;
    layersRef.current = { buildings, pois, memory: memoryLayer, route, rider };

    return () => {
      map.remove();
      mapRef.current = null;
      layersRef.current = null;
    };
  }, []);

  // Recenter map when drop-in pin updates.
  useEffect(() => {
    const map = mapRef.current;
    if (!map || isPlayingRide) return;
    map.setView([currentPin.lat, currentPin.lon], Math.max(map.getZoom(), 15), {
      animate: true,
    });
  }, [currentPin.lat, currentPin.lon, isPlayingRide]);

  // Render 2D OSM building footprints.
  useEffect(() => {
    const layers = layersRef.current;
    if (!layers) return;
    layers.buildings.clearLayers();
    if (!showBuildings) return;

    for (const b of mapBuildings) {
      const poly = L.polygon(b.coordinates, {
        color: '#475569',
        weight: 1,
        fillColor: '#94a3b8',
        fillOpacity: 0.32,
      });
      const meta = [
        b.buildingType && b.buildingType !== 'yes' ? `Type: ${b.buildingType}` : null,
        b.levels ? `Levels: ${b.levels}` : null,
        b.address ? `Address: ${b.address}` : null,
      ]
        .filter(Boolean)
        .join('<br/>');
      poly.bindPopup(
        `<div style="font-size:12px;line-height:1.4"><strong>${escapeHtml(b.name)}</strong>${meta ? `<br/>${escapeHtml(meta)}` : ''}</div>`,
      );
      poly.addTo(layers.buildings);
    }
  }, [mapBuildings, showBuildings]);

  // Render nearby OSM POIs ingested into locationd SQLite.
  useEffect(() => {
    const layers = layersRef.current;
    if (!layers) return;
    layers.pois.clearLayers();
    if (!showPois) return;

    for (const poi of mapPois) {
      const color = CATEGORY_COLORS[poi.category] ?? '#0f766e';
      const marker = L.circleMarker([poi.lat, poi.lon], {
        radius: poi.category === 'place' ? 4 : 6,
        color: '#ffffff',
        weight: 1.5,
        fillColor: color,
        fillOpacity: 0.9,
      });
      const hours = poi.tags.opening_hours ? `<br/>Hours: ${escapeHtml(poi.tags.opening_hours)}` : '';
      marker.bindPopup(
        `<div style="font-size:12px;line-height:1.4"><strong>${escapeHtml(poi.name)}</strong><br/>Category: ${escapeHtml(poi.category)}${hours}<br/><span style="font-family:monospace">${poi.lat.toFixed(5)}, ${poi.lon.toFixed(5)}</span></div>`,
      );
      marker.addTo(layers.pois);
    }
  }, [mapPois, showPois]);

  // Render Private Overlay entries (personal places & avoid rules).
  useEffect(() => {
    const layers = layersRef.current;
    if (!layers) return;
    layers.memory.clearLayers();

    for (const entry of memory) {
      if (typeof entry.lat !== 'number' || typeof entry.lon !== 'number') continue;
      const isAvoid = entry.rule_type.includes('avoid');
      if (isAvoid) {
        L.circle([entry.lat, entry.lon], {
          radius: 140,
          color: '#dc2626',
          weight: 2,
          dashArray: '4 4',
          fillColor: '#dc2626',
          fillOpacity: 0.14,
        })
          .bindPopup(
            `<div style="font-size:12px"><strong>Avoid: ${escapeHtml(entry.target_label)}</strong><br/>Tags: ${escapeHtml(entry.tags.join(', ') || 'manual')}<br/>${escapeHtml(entry.note)}</div>`,
          )
          .addTo(layers.memory);
      } else {
        L.circleMarker([entry.lat, entry.lon], {
          radius: 7,
          color: '#0f172a',
          weight: 2,
          fillColor: '#f59e0b',
          fillOpacity: 0.95,
        })
          .bindPopup(
            `<div style="font-size:12px"><strong>Saved Place: ${escapeHtml(entry.target_label)}</strong><br/>${escapeHtml(entry.note)}</div>`,
          )
          .addTo(layers.memory);
      }
    }
  }, [memory]);

  // Render active decoded precision-6 route + turn maneuver points.
  const routePolyline = activeRoute?.encoded_polyline6 ?? '';
  const maneuversKey = useMemo(
    () =>
      (activeRoute?.maneuvers ?? [])
        .map((m) => `${m.index}:${m.lat.toFixed(5)},${m.lon.toFixed(5)}`)
        .join('|'),
    [activeRoute?.maneuvers],
  );

  useEffect(() => {
    const layers = layersRef.current;
    const map = mapRef.current;
    if (!layers || !map) return;
    layers.route.clearLayers();

    if (decodedRoute.length >= 2) {
      const latlngs = decodedRoute.map((p) => [p.lat, p.lon] as [number, number]);
      const line = L.polyline(latlngs, {
        color: '#0f766e',
        weight: 5,
        opacity: 0.88,
      }).addTo(layers.route);

      for (const m of activeRoute?.maneuvers ?? []) {
        if (m.direction === 'depart') continue;
        const speedNote = m.recommended_turn_speed_kph
          ? `<br/>Safe corner speed: ${m.recommended_turn_speed_kph} km/h`
          : '';
        L.circleMarker([m.lat, m.lon], {
          radius: 5,
          color: '#0f172a',
          weight: 1.5,
          fillColor: m.direction === 'arrive' ? '#16a34a' : '#f8fafc',
          fillOpacity: 1,
        })
          .bindPopup(
            `<div style="font-size:12px"><strong>${escapeHtml(m.instruction)}</strong><br/>Direction: ${escapeHtml(m.direction)}${speedNote}</div>`,
          )
          .addTo(layers.route);
      }

      const bounds = line.getBounds();
      routeBoundsRef.current = bounds;
      // Only auto-fit bounds once when a brand-new route polyline arrives so user zoom/pan is never reset.
      if (routePolyline && lastFittedPolylineRef.current !== routePolyline) {
        lastFittedPolylineRef.current = routePolyline;
        map.fitBounds(bounds, { padding: [36, 36], maxZoom: 16 });
      }
    } else {
      routeBoundsRef.current = null;
      lastFittedPolylineRef.current = null;
    }
  }, [decodedRoute, routePolyline, maneuversKey]);

  // Render draggable current drop-in pin / live rider position.
  useEffect(() => {
    const layers = layersRef.current;
    if (!layers) return;
    layers.rider.clearLayers();

    const posLat = simPos?.lat ?? snapshot.lat ?? currentPin.lat;
    const posLon = simPos?.lon ?? snapshot.lon ?? currentPin.lon;
    const heading = simPos?.headingDeg ?? snapshot.heading_deg ?? 0;
    const moving = snapshot.motion_state !== 'STATIONARY';

    const marker = L.marker([posLat, posLon], {
      icon: createPinIcon(heading, moving),
      draggable: !isPlayingRide,
      title: 'Current Location Pin (drag to relocate)',
    });

    marker.on('dragend', () => {
      const ll = marker.getLatLng();
      void onDropPinRef.current(
        ll.lat,
        ll.lng,
        `Pinned (${ll.lat.toFixed(4)}, ${ll.lng.toFixed(4)})`,
        true,
      );
    });

    marker.addTo(layers.rider);
  }, [
    currentPin.lat,
    currentPin.lon,
    snapshot.lat,
    snapshot.lon,
    snapshot.heading_deg,
    snapshot.motion_state,
    simPos,
    isPlayingRide,
  ]);

  const stepRideForward = async (stepMeters: number) => {
    if (decodedRoute.length < 2) return;
    const nextDist = Math.min(routeTotalMeters, simDistanceM + stepMeters);
    const sample = sampleAlongPolyline(decodedRoute, nextDist);
    if (!sample) return;
    setSimDistanceM(nextDist);
    setSimPos({ lat: sample.lat, lon: sample.lon, headingDeg: sample.headingDeg });
    await onSendTelemetry({
      lat: sample.lat,
      lon: sample.lon,
      speed_mps: simSpeedKph / 3.6,
      heading_deg: sample.headingDeg,
      vehicle_hint: activeRoute?.vehicle || 'two_wheeler',
    });
    if (nextDist >= routeTotalMeters) {
      setIsPlayingRide(false);
    }
  };

  // Interval driver for live ride playback.
  useEffect(() => {
    if (!isPlayingRide || decodedRoute.length < 2) return;
    const stepPerTickM = Math.max(40, (simSpeedKph / 3.6) * 4);
    const id = setInterval(() => {
      void stepRideForward(stepPerTickM);
    }, 1100);
    return () => clearInterval(id);
  }, [isPlayingRide, simDistanceM, simSpeedKph, decodedRoute, routeTotalMeters]);

  const handleCoordinateSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    const lat = Number(latInput);
    const lon = Number(lonInput);
    if (!Number.isFinite(lat) || !Number.isFinite(lon)) return;
    await onDropPin(lat, lon, `Custom (${lat.toFixed(4)}, ${lon.toFixed(4)})`, true);
  };

  const nextTurn = snapshot.next_turn;

  return (
    <section
      aria-label="Interactive 2D Spatial Map and Location Controls"
      className="flex flex-col bg-white border border-slate-200 rounded-lg overflow-hidden"
    >
      {/* Coordinates & Pin Drop-In Toolbar */}
      <div className="p-4 border-b border-slate-200 space-y-3">
        <div className="flex flex-wrap items-center justify-between gap-3">
          <div>
            <h2 className="text-sm font-semibold text-slate-900">
              Live 2D OpenStreetMap View & Drop-In Location
            </h2>
            <p className="text-xs text-slate-500 mt-0.5">
              {mapPois.length} local SQLite POIs · {mapBuildings.length} 2D building footprints ·{' '}
              <span className="font-mono">{currentPin.lat.toFixed(5)}, {currentPin.lon.toFixed(5)}</span>
            </p>
          </div>
          <div className="flex items-center gap-2">
            <button
              type="button"
              onClick={() => setPinDropMode((v) => !v)}
              className={`inline-flex items-center gap-1.5 px-3 py-1.5 text-xs font-medium rounded-md border transition-colors whitespace-nowrap shrink-0 ${
                pinDropMode
                  ? 'bg-teal-700 text-white border-teal-700'
                  : 'bg-white text-slate-700 border-slate-300 hover:bg-slate-50'
              }`}
            >
              <MapPin className="w-3.5 h-3.5" />
              {pinDropMode ? 'Click Map to Drop Pin' : 'Drop Pin on Map'}
            </button>
            <button
              type="button"
              disabled={isSyncingPin}
              onClick={() => void onDropPin(currentPin.lat, currentPin.lon, currentPin.label, true)}
              className="inline-flex items-center gap-1.5 px-3 py-1.5 text-xs font-medium rounded-md border border-slate-300 bg-white text-slate-700 hover:bg-slate-50 disabled:opacity-50 whitespace-nowrap shrink-0"
            >
              <RefreshCw className={`w-3.5 h-3.5 ${isSyncingPin ? 'animate-spin' : ''}`} />
              Sync OSM Buildings
            </button>
          </div>
        </div>

        <form onSubmit={handleCoordinateSubmit} className="flex flex-wrap items-end gap-2">
          <label className="flex flex-col gap-1 text-xs text-slate-600">
            <span>Latitude</span>
            <input
              type="text"
              value={latInput}
              onChange={(e) => setLatInput(e.target.value)}
              aria-label="Latitude"
              className="w-32 px-2.5 py-1.5 text-xs font-mono bg-slate-50 border border-slate-300 rounded-md focus:outline-none focus:ring-2 focus:ring-teal-600"
            />
          </label>
          <label className="flex flex-col gap-1 text-xs text-slate-600">
            <span>Longitude</span>
            <input
              type="text"
              value={lonInput}
              onChange={(e) => setLonInput(e.target.value)}
              aria-label="Longitude"
              className="w-32 px-2.5 py-1.5 text-xs font-mono bg-slate-50 border border-slate-300 rounded-md focus:outline-none focus:ring-2 focus:ring-teal-600"
            />
          </label>
          <button
            type="submit"
            disabled={isSyncingPin}
            className="inline-flex items-center gap-1.5 px-3.5 py-1.5 text-xs font-medium text-white bg-slate-900 rounded-md hover:bg-slate-800 disabled:opacity-50 whitespace-nowrap shrink-0"
          >
            <Crosshair className="w-3.5 h-3.5" />
            {isSyncingPin ? 'Syncing...' : 'Set Coordinates'}
          </button>

          <div className="flex flex-wrap items-center gap-1 ml-auto">
            {QUICK_LOCATIONS.map((loc) => (
              <button
                key={loc.label}
                type="button"
                onClick={() => void onDropPin(loc.lat, loc.lon, loc.label, true)}
                className="px-2 py-1 text-xs text-slate-600 hover:text-slate-900 hover:bg-slate-100 rounded transition-colors whitespace-nowrap shrink-0"
              >
                {loc.label}
              </button>
            ))}
          </div>
        </form>
      </div>

      {/* Turn-Ahead Speed-Adaptive Deceleration HUD Strip */}
      {nextTurn && (
        <div
          className={`px-4 py-3 border-b flex flex-wrap items-center justify-between gap-3 ${
            nextTurn.should_slow_down
              ? 'bg-amber-50 border-amber-200 text-amber-950'
              : 'bg-slate-900 border-slate-800 text-white'
          }`}
        >
          <div className="flex items-center gap-3 min-w-0">
            <Navigation className="w-5 h-5 shrink-0" />
            <div className="min-w-0">
              <div className="text-sm font-semibold truncate">
                {nextTurn.instruction}
                {nextTurn.then_direction ? ` · then ${nextTurn.then_direction.replace('_', ' ')}` : ''}
              </div>
              <div className="text-xs opacity-85 mt-0.5">
                {nextTurn.deceleration_advisory || `Stage: ${nextTurn.stage.replace('_', ' ')}`}
                {nextTurn.wet_road_margin ? ' · Wet-road braking margin active' : ''}
              </div>
            </div>
          </div>
          <div className="flex items-center gap-4 text-xs font-mono tabular-nums shrink-0">
            <div>
              <span className="opacity-70">Ahead </span>
              <span className="font-semibold">{Math.round(nextTurn.distance_m)} m</span>
            </div>
            {nextTurn.recommended_speed_kph && (
              <div>
                <span className="opacity-70">Safe Turn </span>
                <span className="font-semibold">{Math.round(nextTurn.recommended_speed_kph)} km/h</span>
              </div>
            )}
            <div>
              <span className="opacity-70">Brake </span>
              <span className="font-semibold">{Math.round(nextTurn.braking_distance_m)} m</span>
            </div>
          </div>
        </div>
      )}

      {/* Leaflet 2D Map Container */}
      <div className="relative h-[440px] w-full">
        <div
          ref={mapContainerRef}
          data-testid="spatial-map-canvas"
          className={`h-full w-full ${pinDropMode ? 'cursor-crosshair' : ''}`}
        />
        <div className="absolute top-3 right-3 z-[1000] flex items-center gap-1.5">
          <button
            type="button"
            onClick={() => {
              const map = mapRef.current;
              if (!map) return;
              const lat = simPos?.lat ?? snapshot.lat ?? currentPin.lat;
              const lon = simPos?.lon ?? snapshot.lon ?? currentPin.lon;
              map.setView([lat, lon], 16, { animate: true });
            }}
            className="px-2.5 py-1.5 text-xs font-medium bg-white/95 text-slate-800 border border-slate-300 rounded-md shadow-sm hover:bg-slate-50"
          >
            Center on Me
          </button>
          {decodedRoute.length >= 2 && (
            <button
              type="button"
              onClick={() => {
                const map = mapRef.current;
                if (!map || !routeBoundsRef.current) return;
                map.fitBounds(routeBoundsRef.current, { padding: [36, 36], maxZoom: 16 });
              }}
              className="px-2.5 py-1.5 text-xs font-medium bg-white/95 text-slate-800 border border-slate-300 rounded-md shadow-sm hover:bg-slate-50"
            >
              Fit Route
            </button>
          )}
        </div>
        {pinDropMode && (
          <div className="absolute top-3 left-1/2 -translate-x-1/2 z-[1000] px-3 py-1.5 bg-slate-900 text-white text-xs font-medium rounded-md shadow-sm">
            Click anywhere on the 2D map to drop your current location pin
          </div>
        )}
      </div>

      {/* Map Layer Toggles + Live Ride Simulator Controls */}
      <div className="p-4 border-t border-slate-200 bg-slate-50/70 space-y-3">
        <div className="flex flex-wrap items-center justify-between gap-3 text-xs text-slate-600">
          <div className="flex items-center gap-4">
            <label className="inline-flex items-center gap-1.5 cursor-pointer">
              <input
                type="checkbox"
                checked={showBuildings}
                onChange={(e) => setShowBuildings(e.target.checked)}
                className="rounded border-slate-300 text-teal-700"
              />
              <span>2D Building Footprints ({mapBuildings.length})</span>
            </label>
            <label className="inline-flex items-center gap-1.5 cursor-pointer">
              <input
                type="checkbox"
                checked={showPois}
                onChange={(e) => setShowPois(e.target.checked)}
                className="rounded border-slate-300 text-teal-700"
              />
              <span>SQLite OSM POIs ({mapPois.length})</span>
            </label>
          </div>
          <span className="text-slate-500 truncate max-w-md">{lastOsmNote}</span>
        </div>

        {/* Live Telemetry Simulator for Active Guided Route */}
        <div className="pt-3 border-t border-slate-200 flex flex-wrap items-center justify-between gap-3">
          <div className="flex items-center gap-2">
            <button
              type="button"
              disabled={decodedRoute.length < 2}
              onClick={() => setIsPlayingRide((v) => !v)}
              className="inline-flex items-center gap-1.5 px-3 py-1.5 text-xs font-medium text-white bg-teal-700 rounded-md hover:bg-teal-800 disabled:opacity-40 whitespace-nowrap shrink-0"
            >
              {isPlayingRide ? <Pause className="w-3.5 h-3.5" /> : <Play className="w-3.5 h-3.5" />}
              {isPlayingRide ? 'Pause Ride' : 'Simulate Ride'}
            </button>
            <button
              type="button"
              disabled={decodedRoute.length < 2}
              onClick={() => void stepRideForward(140)}
              className="inline-flex items-center gap-1.5 px-3 py-1.5 text-xs font-medium text-slate-700 bg-white border border-slate-300 rounded-md hover:bg-slate-50 disabled:opacity-40 whitespace-nowrap shrink-0"
            >
              <StepForward className="w-3.5 h-3.5" />
              Step 140 m
            </button>
          </div>

          <div className="flex items-center gap-3 text-xs text-slate-700">
            <label className="flex items-center gap-2">
              <span className="whitespace-nowrap">Ride Speed</span>
              <input
                type="range"
                min={15}
                max={75}
                step={5}
                value={simSpeedKph}
                onChange={(e) => setSimSpeedKph(Number(e.target.value))}
                className="w-24 accent-teal-700"
              />
              <span className="font-mono font-medium w-14 tabular-nums">{simSpeedKph} km/h</span>
            </label>
            <span className="text-slate-400">·</span>
            <span className="font-mono tabular-nums text-slate-600">
              {decodedRoute.length >= 2
                ? `${Math.round(simDistanceM)} / ${Math.round(routeTotalMeters)} m`
                : 'Ask agent for a route to simulate turns'}
            </span>
          </div>
        </div>
      </div>
    </section>
  );
}

function escapeHtml(text: string): string {
  return text
    .replaceAll('&', '&amp;')
    .replaceAll('<', '&lt;')
    .replaceAll('>', '&gt;')
    .replaceAll('"', '&quot;')
    .replaceAll("'", '&#39;');
}
