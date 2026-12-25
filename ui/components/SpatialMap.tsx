import { useEffect, useMemo, useRef, useState } from 'react';
import L from 'leaflet';
import {
  CheckCircle2,
  ChevronDown,
  Crosshair,
  Flag,
  Layers,
  LocateFixed,
  MapPin,
  Maximize2,
  Moon,
  Navigation,
  Pause,
  Play,
  Plus,
  RefreshCw,
  SlidersHorizontal,
  StepForward,
  Sun,
  TrafficCone,
  Trash2,
  X,
} from 'lucide-react';
import { ConditionsBar } from './ConditionsBar';
import { MapStatus } from './MapStatus';
import { PlaceSearch } from './PlaceSearch';
import { apiFetch } from '../lib/api';
import { decodePolyline6, haversineMeters, sampleAlongPolyline } from '../lib/polyline';
import type {
  AmbientContext,
  BuildingFootprint,
  Conditions,
  MapDownload,
  MapPoi,
  OverlayEntry,
  SpatialResult,
} from '../types';

export interface CustomLocation {
  id: string;
  label: string;
  lat: number;
  lon: number;
}

interface SpatialMapProps {
  theme: 'light' | 'dark';
  onToggleTheme: () => void;
  currentPin: { lat: number; lon: number; label: string };
  customLocations: CustomLocation[];
  onAddCustomLocation: (location: CustomLocation) => void;
  onRemoveCustomLocation: (id: string) => void;
  snapshot: AmbientContext;
  activeRoute: SpatialResult | null;
  mapPois: MapPoi[];
  mapDownload: MapDownload | null;
  mapBuildings: BuildingFootprint[];
  memory: OverlayEntry[];
  lastOsmNote: string;
  routeNote: string | null;
  conditions: Conditions | null;
  liveTraffic: { configured: boolean; on: boolean };
  onToggleTraffic: (on: boolean) => Promise<void>;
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

const LIGHT_TILE_URL = 'https://tile.openstreetmap.org/{z}/{x}/{y}.png';
const LIGHT_TILE_ATTR = '&copy; OpenStreetMap contributors, Open-Meteo';
const DARK_TILE_URL = 'https://{s}.basemaps.cartocdn.com/dark_all/{z}/{x}/{y}{r}.png';
const DARK_TILE_ATTR = '&copy; OpenStreetMap &copy; CARTO, Open-Meteo';

const QUICK_LOCATIONS = [
  { label: 'Ranchi · Argora', lat: 23.3463, lon: 85.2841 },
  { label: 'Mumbai · Dadar', lat: 19.0178, lon: 72.8478 },
  { label: 'Mumbai · Bandra', lat: 19.0596, lon: 72.8295 },
  { label: 'Delhi · Connaught Place', lat: 28.6315, lon: 77.2167 },
  { label: 'Bengaluru · MG Road', lat: 12.9716, lon: 77.5946 },
  { label: 'Hyderabad · HITEC City', lat: 17.4435, lon: 78.3772 },
  { label: 'Pune · Koregaon Park', lat: 18.5362, lon: 73.894 },
];

const CATEGORY_COLORS: Record<string, string> = {
  supermarket: '#0f766e',
  grocery: '#0f766e',
  pharmacy: '#dc2626',
  florist: '#db2777',
  bakery: '#ea580c',
  fuel: '#d97706',
  hospital: '#b91c1c',
  cafe: '#7c2d12',
  restaurant: '#c2410c',
  atm: '#0284c7',
  bank: '#0369a1',
  station: '#1d4ed8',
  place: '#475569',
  landmark: '#334155',
};

function createPinIcon(headingDeg: number, isMoving: boolean, isDark: boolean) {
  const bg = isDark ? '#f1f5f9' : '#0f172a';
  const border = isDark ? '#090b0e' : '#ffffff';
  const arrow = isMoving ? '#14b8a6' : isDark ? '#0f172a' : '#f8fafc';
  return L.divIcon({
    className: 'custom-rider-pin',
    html: `<div style="width:28px;height:28px;border-radius:9999px;background:${bg};border:3px solid ${border};box-shadow:0 3px 12px rgba(0,0,0,0.32);display:flex;align-items:center;justify-content:center;transform:rotate(${headingDeg}deg);">
      <div style="width:0;height:0;border-left:5px solid transparent;border-right:5px solid transparent;border-bottom:10px solid ${arrow};transform:translateY(-1px);"></div>
    </div>`,
    iconSize: [28, 28],
    iconAnchor: [14, 14],
  });
}

function createStopPinIcon(
  order: number,
  name: string,
  category: string,
  color: string,
  isArriving: boolean,
  isDark: boolean,
  labelSide: 'right' | 'left' = 'right',
) {
  const shortName = name.length > 22 ? `${name.slice(0, 21)}…` : name;
  const ring = isArriving
    ? `box-shadow:0 0 0 5px ${color}40,0 3px 10px rgba(0,0,0,0.35);`
    : 'box-shadow:0 3px 10px rgba(0,0,0,0.3);';
  const badgeHtml = `<div style="width:30px;height:30px;border-radius:9999px;background:${color};color:#ffffff;border:2.5px solid ${isDark ? '#111419' : '#ffffff'};${ring}display:flex;align-items:center;justify-content:center;font-weight:700;font-size:13px;font-family:ui-sans-serif,system-ui,sans-serif;flex-shrink:0;">${order}</div>`;
  const labelPos =
    labelSide === 'left'
      ? 'right:36px;top:50%;transform:translateY(-50%);'
      : 'left:36px;top:50%;transform:translateY(-50%);';
  const cardBg = isDark ? '#111419' : '#ffffff';
  const cardText = isDark ? '#f1f5f9' : '#0f172a';
  const labelHtml = `<div style="position:absolute;${labelPos}background:${cardBg};color:${cardText};border:1.5px solid ${color};border-radius:8px;padding:3px 8px;box-shadow:0 4px 12px rgba(0,0,0,0.18);white-space:nowrap;font-family:ui-sans-serif,system-ui,sans-serif;line-height:1.2;">
        <div style="font-size:11px;font-weight:700;color:${cardText};">${escapeHtml(shortName)}</div>
        <div style="font-size:9px;font-weight:600;text-transform:uppercase;letter-spacing:0.04em;color:${color};">${escapeHtml(category)}</div>
      </div>`;
  return L.divIcon({
    className: 'custom-stop-pin',
    html: `<div style="position:relative;width:30px;height:30px;pointer-events:auto;">${badgeHtml}${labelHtml}</div>`,
    iconSize: [30, 30],
    iconAnchor: [15, 15],
  });
}

function createDestinationPinIcon(label: string) {
  const shortLabel = label.length > 24 ? `${label.slice(0, 23)}…` : label;
  return L.divIcon({
    className: 'custom-dest-pin',
    html: `<div style="position:relative;display:inline-flex;align-items:center;gap:6px;transform:translate(-14px,-14px);pointer-events:auto;">
      <div style="width:28px;height:28px;border-radius:9999px;background:#15803d;color:#ffffff;border:2.5px solid #ffffff;box-shadow:0 3px 10px rgba(0,0,0,0.32);display:flex;align-items:center;justify-content:center;font-weight:700;font-size:12px;font-family:ui-sans-serif,system-ui,sans-serif;flex-shrink:0;">B</div>
      <div style="background:#0f172a;color:#ffffff;border:1.5px solid #15803d;border-radius:8px;padding:3px 8px;box-shadow:0 4px 12px rgba(0,0,0,0.22);white-space:nowrap;font-family:ui-sans-serif,system-ui,sans-serif;font-size:11px;font-weight:600;">${escapeHtml(shortLabel)}</div>
    </div>`,
    iconSize: [28, 28],
    iconAnchor: [0, 0],
  });
}

function formatDistanceLabel(meters: number): string {
  if (meters >= 1000) return `${(meters / 1000).toFixed(2)} km`;
  return `${Math.round(meters)} m`;
}

export function SpatialMap({
  theme,
  onToggleTheme,
  currentPin,
  customLocations,
  onAddCustomLocation,
  onRemoveCustomLocation,
  snapshot,
  activeRoute,
  mapPois,
  mapDownload,
  mapBuildings,
  memory,
  lastOsmNote,
  routeNote,
  conditions,
  liveTraffic,
  onToggleTraffic,
  isSyncingPin,
  onDropPin,
  onSendTelemetry,
}: SpatialMapProps) {
  const isDark = theme === 'dark';
  const mapContainerRef = useRef<HTMLDivElement | null>(null);
  const mapRef = useRef<L.Map | null>(null);
  const tileLayerRef = useRef<L.TileLayer | null>(null);
  const layersRef = useRef<{
    area: L.LayerGroup;
    buildings: L.LayerGroup;
    pois: L.LayerGroup;
    memory: L.LayerGroup;
    route: L.LayerGroup;
    rider: L.LayerGroup;
  } | null>(null);

  const [isSwitchingTraffic, setIsSwitchingTraffic] = useState(false);
  const [customNameInput, setCustomNameInput] = useState('');
  const [latInput, setLatInput] = useState(currentPin.lat.toFixed(6));
  const [lonInput, setLonInput] = useState(currentPin.lon.toFixed(6));
  const [customFormOpen, setCustomFormOpen] = useState(false);
  const [customFormError, setCustomFormError] = useState<string | null>(null);
  const [pinDropMode, setPinDropMode] = useState(false);
  const [showBuildings, setShowBuildings] = useState(true);
  const [showPois, setShowPois] = useState(true);
  const [viewMoves, setViewMoves] = useState(0);
  // Everything stored for the part of the map on screen; null until first loaded.
  const [viewPois, setViewPois] = useState<MapPoi[] | null>(null);

  // Floating popover state (keeps map unobstructed by default!)
  const [locationMenuOpen, setLocationMenuOpen] = useState(false);
  const [layersPopoverOpen, setLayersPopoverOpen] = useState(false);
  const [speedPopoverOpen, setSpeedPopoverOpen] = useState(false);

  const [simSpeedKph, setSimSpeedKph] = useState(52);
  const [simDistanceM, setSimDistanceM] = useState(0);
  const [isPlayingRide, setIsPlayingRide] = useState(false);
  const [simPos, setSimPos] = useState<{ lat: number; lon: number; headingDeg: number } | null>(
    null,
  );

  const popupOpenRef = useRef(false);
  const pinDropModeRef = useRef(pinDropMode);
  pinDropModeRef.current = pinDropMode;
  const onDropPinRef = useRef(onDropPin);
  onDropPinRef.current = onDropPin;
  const lastFittedPolylineRef = useRef<string | null>(null);
  const routeBoundsRef = useRef<L.LatLngBounds | null>(null);
  const stopMarkersRef = useRef<Map<number, L.Marker>>(new Map());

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

  const stopAlongMeters = useMemo(() => {
    const out = new Map<number, number>();
    if (decodedRoute.length < 2 || !activeRoute?.selected_stops?.length) return out;
    const cum: number[] = [0];
    for (let i = 1; i < decodedRoute.length; i++) {
      cum.push(cum[i - 1] + haversineMeters(decodedRoute[i - 1], decodedRoute[i]));
    }
    for (const stop of activeRoute.selected_stops) {
      let bestDist = Infinity;
      let bestAlong = 0;
      for (let i = 0; i < decodedRoute.length; i++) {
        const d = haversineMeters(decodedRoute[i], { lat: stop.lat, lon: stop.lon });
        if (d < bestDist) {
          bestDist = d;
          bestAlong = cum[i];
        }
      }
      out.set(stop.order, bestAlong);
    }
    return out;
  }, [decodedRoute, activeRoute?.selected_stops]);

  useEffect(() => {
    setLatInput(currentPin.lat.toFixed(6));
    setLonInput(currentPin.lon.toFixed(6));
  }, [currentPin.lat, currentPin.lon]);

  useEffect(() => {
    setSimDistanceM(0);
    setIsPlayingRide(false);
    setSimPos(null);
  }, [activeRoute?.encoded_polyline6]);

  useEffect(() => {
    const el = mapContainerRef.current;
    if (!el || mapRef.current) return;

    const map = L.map(el, {
      center: [currentPin.lat, currentPin.lon],
      zoom: 15,
      zoomControl: false,
      preferCanvas: false,
    });

    L.control.zoom({ position: 'bottomright' }).addTo(map);

    const tile = L.tileLayer(isDark ? DARK_TILE_URL : LIGHT_TILE_URL, {
      maxZoom: 19,
      attribution: isDark ? DARK_TILE_ATTR : LIGHT_TILE_ATTR,
    }).addTo(map);
    tileLayerRef.current = tile;

    const area = L.layerGroup().addTo(map);
    const buildings = L.layerGroup().addTo(map);
    const pois = L.layerGroup().addTo(map);
    const memoryLayer = L.layerGroup().addTo(map);
    const route = L.layerGroup().addTo(map);
    const rider = L.layerGroup().addTo(map);

    map.on('moveend', () => setViewMoves((n) => n + 1));
    // Redrawing the places would close an open popup, so that waits until it is closed.
    map.on('popupopen', () => {
      popupOpenRef.current = true;
    });
    map.on('popupclose', () => {
      popupOpenRef.current = false;
      setViewMoves((n) => n + 1);
    });

    map.on('click', (ev: L.LeafletMouseEvent) => {
      if (!pinDropModeRef.current) {
        setLocationMenuOpen(false);
        setLayersPopoverOpen(false);
        setSpeedPopoverOpen(false);
        return;
      }
      const { lat, lng } = ev.latlng;
      setPinDropMode(false);
      void onDropPinRef.current(lat, lng, `Dropped Pin (${lat.toFixed(4)}, ${lng.toFixed(4)})`, true);
    });

    mapRef.current = map;
    layersRef.current = { area, buildings, pois, memory: memoryLayer, route, rider };

    const ro = new ResizeObserver(() => {
      map.invalidateSize({ animate: false });
    });
    ro.observe(el);

    const timer = window.setTimeout(() => map.invalidateSize({ animate: false }), 120);

    return () => {
      window.clearTimeout(timer);
      ro.disconnect();
      map.remove();
      mapRef.current = null;
      tileLayerRef.current = null;
      layersRef.current = null;
    };
  }, []);

  useEffect(() => {
    const map = mapRef.current;
    if (!map) return;
    if (tileLayerRef.current) {
      map.removeLayer(tileLayerRef.current);
    }
    tileLayerRef.current = L.tileLayer(isDark ? DARK_TILE_URL : LIGHT_TILE_URL, {
      maxZoom: 19,
      attribution: isDark ? DARK_TILE_ATTR : LIGHT_TILE_ATTR,
    }).addTo(map);
    tileLayerRef.current.bringToBack();
  }, [isDark]);

  const prevPinRef = useRef<{ lat: number; lon: number }>({
    lat: currentPin.lat,
    lon: currentPin.lon,
  });

  useEffect(() => {
    const map = mapRef.current;
    const prev = prevPinRef.current;
    const moved =
      Math.abs(prev.lat - currentPin.lat) > 1e-6 || Math.abs(prev.lon - currentPin.lon) > 1e-6;
    prevPinRef.current = { lat: currentPin.lat, lon: currentPin.lon };
    if (!map || isPlayingRide || !moved) return;
    map.setView([currentPin.lat, currentPin.lon], Math.max(map.getZoom(), 15), {
      animate: true,
    });
  }, [currentPin.lat, currentPin.lon, isPlayingRide]);

  useEffect(() => {
    const layers = layersRef.current;
    if (!layers) return;
    layers.buildings.clearLayers();
    if (!showBuildings) return;

    for (const b of mapBuildings) {
      const poly = L.polygon(b.coordinates, {
        color: isDark ? '#475569' : '#64748b',
        weight: 1,
        fillColor: isDark ? '#334155' : '#94a3b8',
        fillOpacity: isDark ? 0.35 : 0.25,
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
  }, [mapBuildings, showBuildings, isDark]);

  // Loads the stored places in view after the map moves and when a download brings more.
  const placesStored = mapDownload?.places_stored ?? mapPois.length;
  useEffect(() => {
    const map = mapRef.current;
    if (!map || !showPois) return;
    let stale = false;
    const timer = window.setTimeout(async () => {
      if (popupOpenRef.current) return;
      const b = map.getBounds();
      const view = new URLSearchParams({
        south: String(b.getSouth()),
        west: String(b.getWest()),
        north: String(b.getNorth()),
        east: String(b.getEast()),
      });
      try {
        const res = await apiFetch(`/api/map/places?${view}`);
        const data = await res.json();
        if (!stale && res.ok && !popupOpenRef.current) setViewPois(data.places);
      } catch {
        // Keep what is shown; the next move loads it again.
      }
    }, 250);
    return () => {
      stale = true;
      window.clearTimeout(timer);
    };
  }, [viewMoves, placesStored, showPois, currentPin.lat, currentPin.lon]);

  // Outline of the square whose places are stored.
  const areaKey = mapDownload?.places === 'ready' ? mapDownload.box.join(',') : '';
  useEffect(() => {
    const layer = layersRef.current?.area;
    if (!layer) return;
    layer.clearLayers();
    if (!areaKey) return;
    const [south, west, north, east] = areaKey.split(',').map(Number);
    L.rectangle(
      [
        [south, west],
        [north, east],
      ],
      { color: '#0f766e', weight: 1.5, dashArray: '6 6', fill: false, interactive: false },
    ).addTo(layer);
  }, [areaKey]);

  const shownPois = viewPois ?? mapPois;
  useEffect(() => {
    const layers = layersRef.current;
    if (!layers) return;
    layers.pois.clearLayers();
    if (!showPois) return;

    for (const poi of shownPois) {
      const color = CATEGORY_COLORS[poi.category] ?? '#0f766e';
      const marker = L.circleMarker([poi.lat, poi.lon], {
        radius: poi.category === 'place' ? 4 : 6,
        color: isDark ? '#090b0e' : '#ffffff',
        weight: 1.5,
        fillColor: color,
        fillOpacity: 0.92,
      });
      const hours = poi.tags.opening_hours ? `<br/>Hours: ${escapeHtml(poi.tags.opening_hours)}` : '';
      marker.bindPopup(
        `<div style="font-size:12px;line-height:1.4"><strong>${escapeHtml(poi.name)}</strong><br/>Category: ${escapeHtml(poi.category)}${hours}<br/><span style="font-family:monospace">${poi.lat.toFixed(5)}, ${poi.lon.toFixed(5)}</span></div>`,
      );
      marker.addTo(layers.pois);
    }
  }, [shownPois, showPois, isDark]);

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
          fillOpacity: isDark ? 0.2 : 0.14,
        })
          .bindPopup(
            `<div style="font-size:12px"><strong>Avoid: ${escapeHtml(entry.target_label)}</strong><br/>Tags: ${escapeHtml(entry.tags.join(', ') || 'manual')}<br/>${escapeHtml(entry.note)}</div>`,
          )
          .addTo(layers.memory);
      } else {
        L.circleMarker([entry.lat, entry.lon], {
          radius: 7,
          color: isDark ? '#f1f5f9' : '#0f172a',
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
  }, [memory, isDark]);

  const routePolyline = activeRoute?.encoded_polyline6 ?? '';
  const maneuversKey = useMemo(
    () =>
      (activeRoute?.maneuvers ?? [])
        .map((m) => `${m.index}:${m.lat.toFixed(5)},${m.lon.toFixed(5)}`)
        .join('|'),
    [activeRoute?.maneuvers],
  );
  const selectedStopsKey = useMemo(
    () =>
      (activeRoute?.selected_stops ?? [])
        .map((s) => `${s.order}:${s.name}:${s.lat.toFixed(5)},${s.lon.toFixed(5)}`)
        .join('|'),
    [activeRoute?.selected_stops],
  );
  const activeNextStopOrder = snapshot.next_stop?.order ?? null;
  const activeNextStopStage = snapshot.next_stop?.stage ?? null;
  const destinationLabel = snapshot.destination_label ?? 'Destination';

  useEffect(() => {
    const layers = layersRef.current;
    const map = mapRef.current;
    if (!layers || !map) return;
    layers.route.clearLayers();
    stopMarkersRef.current.clear();

    if (decodedRoute.length >= 2) {
      const latlngs = decodedRoute.map((p) => [p.lat, p.lon] as [number, number]);
      const line = L.polyline(latlngs, {
        color: isDark ? '#14b8a6' : '#0f766e',
        weight: 5,
        opacity: 0.92,
      }).addTo(layers.route);

      for (const m of activeRoute?.maneuvers ?? []) {
        if (m.direction === 'depart') continue;
        const speedNote = m.recommended_turn_speed_kph
          ? `<br/>Safe corner speed: ${m.recommended_turn_speed_kph} km/h`
          : '';
        L.circleMarker([m.lat, m.lon], {
          radius: 5,
          color: isDark ? '#090b0e' : '#0f172a',
          weight: 1.5,
          fillColor: m.direction === 'arrive' ? '#16a34a' : isDark ? '#f1f5f9' : '#f8fafc',
          fillOpacity: 1,
        })
          .bindPopup(
            `<div style="font-size:12px"><strong>${escapeHtml(m.instruction)}</strong><br/>Direction: ${escapeHtml(m.direction)}${speedNote}</div>`,
          )
          .addTo(layers.route);
      }

      const bounds = line.getBounds();

      const endPt = decodedRoute[decodedRoute.length - 1];
      L.marker([endPt.lat, endPt.lon], {
        icon: createDestinationPinIcon(destinationLabel),
        zIndexOffset: 650,
      })
        .bindPopup(
          `<div style="font-size:12px;line-height:1.4"><strong>Destination: ${escapeHtml(destinationLabel)}</strong><br/><span style="font-family:monospace">${endPt.lat.toFixed(5)}, ${endPt.lon.toFixed(5)}</span></div>`,
        )
        .addTo(layers.route);

      const stopsList = activeRoute?.selected_stops ?? [];
      for (let i = 0; i < stopsList.length; i++) {
        const stop = stopsList[i];
        const color = CATEGORY_COLORS[stop.category] ?? '#7c3aed';
        const isArriving =
          activeNextStopOrder === stop.order &&
          (activeNextStopStage === 'arrived' || (snapshot.next_stop?.distance_m ?? 999) <= 250);
        const hasNearbyStop = stopsList.some(
          (other, j) =>
            j !== i &&
            haversineMeters({ lat: stop.lat, lon: stop.lon }, { lat: other.lat, lon: other.lon }) <
              350,
        );
        const labelSide: 'left' | 'right' = hasNearbyStop && i % 2 === 0 ? 'left' : 'right';
        const detourText =
          stop.detour_min > 0 ? `<br/>Detour: +${stop.detour_min.toFixed(1)} min` : '';
        const noteText = stop.personal_note
          ? `<br/>Note: ${escapeHtml(stop.personal_note)}`
          : '';
        const marker = L.marker([stop.lat, stop.lon], {
          icon: createStopPinIcon(
            stop.order,
            stop.name,
            stop.category,
            color,
            isArriving,
            isDark,
            labelSide,
          ),
          zIndexOffset: isArriving ? 800 : 750,
          title: `Stop ${stop.order}: ${stop.name}`,
        })
          .bindPopup(
            `<div style="font-size:12px;line-height:1.45"><strong>Stop ${stop.order}: ${escapeHtml(stop.name)}</strong><br/>Category: ${escapeHtml(stop.category)}${detourText}${noteText}<br/><span style="font-family:monospace">${stop.lat.toFixed(5)}, ${stop.lon.toFixed(5)}</span></div>`,
          )
          .addTo(layers.route);
        stopMarkersRef.current.set(stop.order, marker);
        bounds.extend([stop.lat, stop.lon]);
      }

      routeBoundsRef.current = bounds;
      if (routePolyline && lastFittedPolylineRef.current !== routePolyline) {
        lastFittedPolylineRef.current = routePolyline;
        map.fitBounds(bounds, { padding: [70, 70], maxZoom: 16 });
      }
    } else {
      routeBoundsRef.current = null;
      lastFittedPolylineRef.current = null;
    }
  }, [
    decodedRoute,
    routePolyline,
    maneuversKey,
    selectedStopsKey,
    destinationLabel,
    activeNextStopOrder,
    activeNextStopStage,
    isDark,
  ]);

  useEffect(() => {
    const layers = layersRef.current;
    if (!layers) return;
    layers.rider.clearLayers();

    const posLat = simPos?.lat ?? snapshot.lat ?? currentPin.lat;
    const posLon = simPos?.lon ?? snapshot.lon ?? currentPin.lon;
    const heading = simPos?.headingDeg ?? snapshot.heading_deg ?? 0;
    const moving = snapshot.motion_state !== 'STATIONARY';

    const marker = L.marker([posLat, posLon], {
      icon: createPinIcon(heading, moving, isDark),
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
    isDark,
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

  useEffect(() => {
    if (!isPlayingRide || decodedRoute.length < 2) return;
    const stepPerTickM = Math.max(40, (simSpeedKph / 3.6) * 4);
    const id = setInterval(() => {
      void stepRideForward(stepPerTickM);
    }, 1100);
    return () => clearInterval(id);
  }, [isPlayingRide, simDistanceM, simSpeedKph, decodedRoute, routeTotalMeters]);

  const jumpRideToDistance = async (targetDistM: number) => {
    if (decodedRoute.length < 2) return;
    const clamped = Math.max(0, Math.min(routeTotalMeters, targetDistM));
    const sample = sampleAlongPolyline(decodedRoute, clamped);
    if (!sample) return;
    setIsPlayingRide(false);
    setSimDistanceM(clamped);
    setSimPos({ lat: sample.lat, lon: sample.lon, headingDeg: sample.headingDeg });
    mapRef.current?.setView([sample.lat, sample.lon], 16, { animate: true });
    await onSendTelemetry({
      lat: sample.lat,
      lon: sample.lon,
      speed_mps: simSpeedKph / 3.6,
      heading_deg: sample.headingDeg,
      vehicle_hint: activeRoute?.vehicle || 'two_wheeler',
    });
  };

  const handleCoordinateSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    const lat = Number(latInput.trim());
    const lon = Number(lonInput.trim());
    if (!Number.isFinite(lat) || lat < -90 || lat > 90) {
      setCustomFormError('Enter a valid latitude between -90 and 90.');
      return;
    }
    if (!Number.isFinite(lon) || lon < -180 || lon > 180) {
      setCustomFormError('Enter a valid longitude between -180 and 180.');
      return;
    }
    const label = customNameInput.trim() || `Custom (${lat.toFixed(4)}, ${lon.toFixed(4)})`;
    setCustomFormError(null);
    onAddCustomLocation({
      id: `custom-${Date.now()}-${Math.random().toString(36).slice(2, 6)}`,
      label,
      lat,
      lon,
    });
    setCustomNameInput('');
    setCustomFormOpen(false);
    setLocationMenuOpen(false);
    await onDropPin(lat, lon, label, true);
  };

  const nextTurn = snapshot.next_turn;
  const nextStop = snapshot.next_stop;
  const scheduledStops = activeRoute?.selected_stops ?? [];
  const progressPct =
    routeTotalMeters > 0 ? Math.min(100, Math.round((simDistanceM / routeTotalMeters) * 100)) : 0;

  return (
    <section
      aria-label="Full-bleed interactive spatial map"
      className="relative flex-1 w-full h-full min-h-[520px] overflow-hidden bg-[var(--map-bg)]"
    >
      {/* Full-Bleed Map Canvas */}
      <div
        ref={mapContainerRef}
        data-testid="spatial-map-canvas"
        className={`absolute inset-0 ${pinDropMode ? 'cursor-crosshair' : ''}`}
      />

      {/* TOP-LEFT FLOATING LOCATION BAR (Clean, single compact dock over the map!) */}
      <div className="absolute top-4 left-4 z-[1000] flex flex-col items-start gap-2 max-w-[calc(100%-5rem)]">
        <div className="flex items-center gap-1 p-1 rounded-xl bg-[var(--surface)]/95 backdrop-blur-md border border-[var(--border-hairline)] shadow-[0_8px_28px_rgba(0,0,0,0.10)] dark:shadow-[0_10px_30px_rgba(0,0,0,0.45)]">
          {/* Active Location Switcher */}
          <button
            type="button"
            onClick={() => {
              setLocationMenuOpen((v) => !v);
              setLayersPopoverOpen(false);
              setSpeedPopoverOpen(false);
            }}
            className="flex items-center gap-2 px-3 py-1.5 rounded-lg hover:bg-[var(--surface-subtle)] transition-colors text-left max-w-[240px]"
          >
            <MapPin className="w-4 h-4 text-teal-700 dark:text-teal-400 shrink-0" />
            <span className="text-xs font-semibold text-[var(--text-primary)] truncate">
              {snapshot.locality || currentPin.label}
            </span>
            <ChevronDown className="w-3.5 h-3.5 text-[var(--text-muted)] shrink-0" />
          </button>

          <div className="h-5 w-px bg-[var(--border-hairline)] mx-0.5" aria-hidden="true" />

          {/* Pin Drop Mode Button */}
          <button
            type="button"
            onClick={() => {
              setPinDropMode((v) => !v);
              setLocationMenuOpen(false);
              setLayersPopoverOpen(false);
            }}
            title="Click map to place location pin"
            className={`inline-flex items-center gap-1.5 px-2.5 py-1.5 rounded-lg text-xs font-medium transition-colors whitespace-nowrap shrink-0 ${
              pinDropMode
                ? 'bg-teal-700 text-white dark:bg-teal-500 dark:text-slate-950'
                : 'text-[var(--text-primary)] hover:bg-[var(--surface-subtle)]'
            }`}
          >
            <Crosshair className="w-3.5 h-3.5" />
            <span className="hidden sm:inline">{pinDropMode ? 'Cancel Pin' : 'Drop Pin'}</span>
          </button>

          {/* Layers Popover Button */}
          <button
            type="button"
            onClick={() => {
              setLayersPopoverOpen((v) => !v);
              setLocationMenuOpen(false);
              setSpeedPopoverOpen(false);
            }}
            title="Map layers"
            className={`inline-flex items-center gap-1.5 px-2.5 py-1.5 rounded-lg text-xs font-medium transition-colors whitespace-nowrap shrink-0 ${
              layersPopoverOpen
                ? 'bg-[var(--surface-subtle)] text-[var(--text-primary)]'
                : 'text-[var(--text-muted)] hover:text-[var(--text-primary)] hover:bg-[var(--surface-subtle)]'
            }`}
          >
            <Layers className="w-3.5 h-3.5" />
            <span className="hidden sm:inline">Layers</span>
          </button>
        </div>

        {!locationMenuOpen && !layersPopoverOpen && (
          <PlaceSearch onPick={(lat, lon, label) => onDropPin(lat, lon, label, true)} />
        )}

        {/* Location Preset & Custom Pins Dropdown */}
        {locationMenuOpen && (
          <div className="w-72 sm:w-80 max-h-[70vh] overflow-y-auto rounded-xl bg-[var(--surface)]/98 backdrop-blur-md border border-[var(--border-hairline)] shadow-[0_12px_32px_rgba(0,0,0,0.14)] dark:shadow-[0_12px_32px_rgba(0,0,0,0.55)] p-1.5 space-y-1">
            {customLocations.length > 0 && (
              <div className="space-y-0.5 pb-1 border-b border-[var(--border-hairline)]">
                <div className="px-2.5 py-1 text-[11px] font-medium text-[var(--text-muted)]">
                  Custom pins (this session)
                </div>
                {customLocations.map((loc) => {
                  const isActive =
                    Math.abs(currentPin.lat - loc.lat) < 1e-4 &&
                    Math.abs(currentPin.lon - loc.lon) < 1e-4;
                  return (
                    <div
                      key={loc.id}
                      className={`group flex items-center gap-1 rounded-lg transition-colors ${
                        isActive ? 'bg-[var(--surface-subtle)]' : 'hover:bg-[var(--surface-subtle)]'
                      }`}
                    >
                      <button
                        type="button"
                        onClick={() => {
                          setLocationMenuOpen(false);
                          setCustomFormOpen(false);
                          void onDropPin(loc.lat, loc.lon, loc.label, true);
                        }}
                        className="flex-1 min-w-0 flex items-center justify-between gap-2 px-2.5 py-2 text-left text-xs text-[var(--text-primary)]"
                      >
                        <span className="font-medium truncate flex items-center gap-1.5">
                          <MapPin className="w-3 h-3 text-teal-700 dark:text-teal-400 shrink-0" />
                          <span className="truncate">{loc.label}</span>
                        </span>
                        <span className="font-mono text-[10px] text-[var(--text-muted)] tabular-nums shrink-0">
                          {loc.lat.toFixed(4)}, {loc.lon.toFixed(4)}
                        </span>
                      </button>
                      <button
                        type="button"
                        onClick={(e) => {
                          e.stopPropagation();
                          onRemoveCustomLocation(loc.id);
                        }}
                        title={`Remove ${loc.label}`}
                        aria-label={`Remove ${loc.label}`}
                        className="p-1.5 mr-1 rounded-md text-[var(--text-muted)] hover:text-red-600 dark:hover:text-red-400 opacity-70 hover:opacity-100 transition-colors shrink-0"
                      >
                        <Trash2 className="w-3 h-3" />
                      </button>
                    </div>
                  );
                })}
              </div>
            )}

            <div className="space-y-0.5">
              <div className="px-2.5 py-1 text-[11px] font-medium text-[var(--text-muted)]">
                Saved cities
              </div>
              {QUICK_LOCATIONS.map((loc) => {
                const isActive =
                  Math.abs(currentPin.lat - loc.lat) < 1e-4 &&
                  Math.abs(currentPin.lon - loc.lon) < 1e-4;
                return (
                  <button
                    key={loc.label}
                    type="button"
                    onClick={() => {
                      setLocationMenuOpen(false);
                      setCustomFormOpen(false);
                      void onDropPin(loc.lat, loc.lon, loc.label, true);
                    }}
                    className={`w-full flex items-center justify-between gap-2 px-2.5 py-2 rounded-lg text-left text-xs text-[var(--text-primary)] transition-colors ${
                      isActive ? 'bg-[var(--surface-subtle)]' : 'hover:bg-[var(--surface-subtle)]'
                    }`}
                  >
                    <span className="font-medium">{loc.label}</span>
                    <span className="font-mono text-[10px] text-[var(--text-muted)] tabular-nums">
                      {loc.lat.toFixed(2)}, {loc.lon.toFixed(2)}
                    </span>
                  </button>
                );
              })}
            </div>

            <div className="pt-1 border-t border-[var(--border-hairline)]">
              {!customFormOpen ? (
                <button
                  type="button"
                  onClick={() => {
                    setCustomFormError(null);
                    setCustomFormOpen(true);
                  }}
                  className="w-full flex items-center gap-2 px-2.5 py-2 rounded-lg text-xs font-medium text-teal-700 dark:text-teal-400 hover:bg-[var(--surface-subtle)] transition-colors"
                >
                  <Plus className="w-3.5 h-3.5 shrink-0" />
                  <span>Custom location</span>
                </button>
              ) : (
                <form
                  onSubmit={handleCoordinateSubmit}
                  className="p-2.5 space-y-2.5 bg-[var(--surface-subtle)]/70 rounded-lg"
                >
                  <div className="flex items-center justify-between">
                    <span className="text-[11px] font-semibold text-[var(--text-primary)]">
                      Add custom location
                    </span>
                    <button
                      type="button"
                      onClick={() => {
                        setCustomFormOpen(false);
                        setCustomFormError(null);
                      }}
                      className="text-[var(--text-muted)] hover:text-[var(--text-primary)]"
                      aria-label="Cancel custom location"
                    >
                      <X className="w-3.5 h-3.5" />
                    </button>
                  </div>

                  <label className="block space-y-1 text-[11px] text-[var(--text-muted)]">
                    <span>Name (optional)</span>
                    <input
                      type="text"
                      value={customNameInput}
                      onChange={(e) => setCustomNameInput(e.target.value)}
                      placeholder="e.g. Home, Office, Camp"
                      aria-label="Custom location name"
                      className="w-full px-2 py-1.5 text-xs bg-[var(--surface)] border border-[var(--border-hairline)] rounded-md text-[var(--text-primary)] placeholder:text-[var(--text-muted)]/70"
                    />
                  </label>

                  <div className="grid grid-cols-2 gap-2">
                    <label className="space-y-1 text-[11px] text-[var(--text-muted)]">
                      <span>Latitude</span>
                      <input
                        type="text"
                        value={latInput}
                        onChange={(e) => {
                          setLatInput(e.target.value);
                          setCustomFormError(null);
                        }}
                        aria-label="Latitude"
                        className="w-full px-2 py-1.5 text-xs font-mono bg-[var(--surface)] border border-[var(--border-hairline)] rounded-md text-[var(--text-primary)]"
                      />
                    </label>
                    <label className="space-y-1 text-[11px] text-[var(--text-muted)]">
                      <span>Longitude</span>
                      <input
                        type="text"
                        value={lonInput}
                        onChange={(e) => {
                          setLonInput(e.target.value);
                          setCustomFormError(null);
                        }}
                        aria-label="Longitude"
                        className="w-full px-2 py-1.5 text-xs font-mono bg-[var(--surface)] border border-[var(--border-hairline)] rounded-md text-[var(--text-primary)]"
                      />
                    </label>
                  </div>

                  {customFormError && (
                    <p className="text-[11px] text-red-700 dark:text-red-400">{customFormError}</p>
                  )}

                  <div className="flex items-center gap-2">
                    <button
                      type="submit"
                      disabled={isSyncingPin}
                      className="flex-1 py-1.5 text-xs font-medium rounded-md bg-slate-900 text-white hover:bg-slate-800 dark:bg-teal-500 dark:text-slate-950 dark:hover:bg-teal-400 disabled:opacity-50"
                    >
                      Add &amp; pin
                    </button>
                    <button
                      type="button"
                      onClick={() => {
                        setCustomFormOpen(false);
                        setCustomFormError(null);
                      }}
                      className="px-2.5 py-1.5 text-xs font-medium rounded-md border border-[var(--border-hairline)] bg-[var(--surface)] text-[var(--text-primary)] hover:bg-[var(--canvas)]"
                    >
                      Cancel
                    </button>
                  </div>
                </form>
              )}
            </div>
          </div>
        )}

        {/* Map Layers Popover */}
        {layersPopoverOpen && (
          <div className="w-64 rounded-xl bg-[var(--surface)]/98 backdrop-blur-md border border-[var(--border-hairline)] shadow-[0_12px_32px_rgba(0,0,0,0.14)] dark:shadow-[0_12px_32px_rgba(0,0,0,0.55)] p-4 space-y-3.5">
            <div className="flex items-center justify-between">
              <span className="text-xs font-semibold text-[var(--text-primary)]">Map layers</span>
              <button
                type="button"
                onClick={() => setLayersPopoverOpen(false)}
                className="text-[var(--text-muted)] hover:text-[var(--text-primary)]"
                aria-label="Close layers panel"
              >
                <X className="w-3.5 h-3.5" />
              </button>
            </div>

            <div className="space-y-2.5 text-xs">
              <label className="flex items-center justify-between cursor-pointer text-[var(--text-primary)]">
                <span>2D Building Footprints</span>
                <input
                  type="checkbox"
                  checked={showBuildings}
                  onChange={(e) => setShowBuildings(e.target.checked)}
                  className="accent-teal-700 dark:accent-teal-500"
                />
              </label>
              <label className="flex items-center justify-between cursor-pointer text-[var(--text-primary)]">
                <span>Downloaded places in view ({shownPois.length})</span>
                <input
                  type="checkbox"
                  checked={showPois}
                  onChange={(e) => setShowPois(e.target.checked)}
                  className="accent-teal-700 dark:accent-teal-500"
                />
              </label>
            </div>

            <div className="pt-2.5 border-t border-[var(--border-hairline)] space-y-2">
              <button
                type="button"
                disabled={isSyncingPin}
                onClick={() =>
                  void onDropPin(currentPin.lat, currentPin.lon, currentPin.label, true)
                }
                className="w-full inline-flex items-center justify-center gap-1.5 px-2.5 py-1.5 text-xs font-medium rounded-md border border-[var(--border-hairline)] bg-[var(--surface-subtle)] text-[var(--text-primary)] hover:bg-[var(--canvas)] disabled:opacity-50"
              >
                <RefreshCw className={`w-3 h-3 ${isSyncingPin ? 'animate-spin' : ''}`} />
                Sync nearby map data
              </button>
              {lastOsmNote && (
                <p className="text-[11px] text-[var(--text-muted)] leading-snug">{lastOsmNote}</p>
              )}
            </div>
          </div>
        )}
      </div>

      {/* Pin Drop Helper Banner */}
      {pinDropMode && (
        <div className="absolute top-16 left-1/2 -translate-x-1/2 z-[1000] px-4 py-2 rounded-full bg-slate-900 text-white dark:bg-teal-500 dark:text-slate-950 text-xs font-medium shadow-lg">
          Click anywhere on the map to relocate your pin
        </div>
      )}

      {/* TOP-RIGHT FLOATING TURN & STOP ADVISORY (Only when active route guidance exists!) */}
      {(nextTurn || nextStop) && (
        <div className="absolute top-4 right-4 z-[1000] w-[300px] sm:w-[330px] max-w-[calc(100%-2rem)] space-y-2 pointer-events-none">
          {nextTurn && (
            <div
              className={`rounded-xl p-3.5 shadow-[0_10px_30px_rgba(0,0,0,0.22)] border ${
                nextTurn.should_slow_down
                  ? 'bg-amber-500 text-slate-950 border-amber-400'
                  : 'bg-slate-950/95 text-white border-slate-800'
              }`}
            >
              <div className="flex items-start gap-2.5">
                <Navigation className="w-4 h-4 mt-0.5 shrink-0" />
                <div className="min-w-0 flex-1">
                  <div className="text-xs font-semibold leading-snug">
                    {nextTurn.instruction}
                    {nextTurn.then_direction
                      ? ` · then ${nextTurn.then_direction.replace('_', ' ')}`
                      : ''}
                  </div>
                  <div className="mt-1 flex flex-wrap items-center gap-x-2.5 text-[11px] font-mono tabular-nums opacity-85">
                    <span>{Math.round(nextTurn.distance_m)} m</span>
                    {nextTurn.recommended_speed_kph && (
                      <span>Safe {Math.round(nextTurn.recommended_speed_kph)} km/h</span>
                    )}
                    <span>Brake {Math.round(nextTurn.braking_distance_m)} m</span>
                  </div>
                </div>
              </div>
            </div>
          )}

          {nextStop && (
            <div
              data-testid="next-stop-hud"
              className={`rounded-xl px-3.5 py-2.5 shadow-lg border flex items-center justify-between gap-2 text-xs ${
                nextStop.stage === 'arrived' || nextStop.distance_m <= 65
                  ? 'bg-emerald-700 text-white border-emerald-600'
                  : 'bg-[var(--surface)]/95 text-[var(--text-primary)] border-[var(--border-hairline)]'
              }`}
            >
              <div className="flex items-center gap-2 min-w-0">
                <Flag className="w-3.5 h-3.5 shrink-0" />
                <span className="font-semibold truncate">
                  {nextStop.stage === 'arrived' || nextStop.distance_m <= 65
                    ? `Arrived: ${nextStop.name}`
                    : `Stop ${nextStop.order}: ${nextStop.name}`}
                </span>
              </div>
              <span className="font-mono tabular-nums shrink-0 opacity-85">
                {formatDistanceLabel(nextStop.distance_m)}
              </span>
            </div>
          )}
        </div>
      )}

      {/* RIGHT-EDGE FLOATING MAP UTILITIES (Center, Fit Route, Light/Black Theme) */}
      <div className="absolute right-4 bottom-24 z-[1000] flex flex-col gap-1.5">
        <button
          type="button"
          onClick={() => {
            const map = mapRef.current;
            if (!map) return;
            const lat = simPos?.lat ?? snapshot.lat ?? currentPin.lat;
            const lon = simPos?.lon ?? snapshot.lon ?? currentPin.lon;
            map.setView([lat, lon], 16, { animate: true });
          }}
          title="Center map on current pin"
          aria-label="Center map on current pin"
          className="w-9 h-9 rounded-lg bg-[var(--surface)]/95 backdrop-blur-md border border-[var(--border-hairline)] text-[var(--text-primary)] hover:bg-[var(--surface-subtle)] shadow-md flex items-center justify-center transition-colors"
        >
          <LocateFixed className="w-4 h-4" />
        </button>

        {decodedRoute.length >= 2 && (
          <button
            type="button"
            onClick={() => {
              const map = mapRef.current;
              if (!map || !routeBoundsRef.current) return;
              map.fitBounds(routeBoundsRef.current, { padding: [60, 60], maxZoom: 16 });
            }}
            title="Fit active route in view"
            aria-label="Fit active route in view"
            className="w-9 h-9 rounded-lg bg-[var(--surface)]/95 backdrop-blur-md border border-[var(--border-hairline)] text-[var(--text-primary)] hover:bg-[var(--surface-subtle)] shadow-md flex items-center justify-center transition-colors"
          >
            <Maximize2 className="w-4 h-4" />
          </button>
        )}

        {liveTraffic.configured && (
          <button
            type="button"
            onClick={() => {
              setIsSwitchingTraffic(true);
              void onToggleTraffic(!liveTraffic.on).finally(() => setIsSwitchingTraffic(false));
            }}
            disabled={isSwitchingTraffic}
            title={liveTraffic.on ? 'Live traffic is on' : 'Live traffic is off'}
            aria-label="Live traffic"
            aria-pressed={liveTraffic.on}
            className={`w-9 h-9 rounded-lg backdrop-blur-md border shadow-md flex items-center justify-center transition-colors disabled:opacity-60 ${
              liveTraffic.on
                ? 'bg-teal-700 border-teal-700 text-white hover:bg-teal-800'
                : 'bg-[var(--surface)]/95 border-[var(--border-hairline)] text-[var(--text-primary)] hover:bg-[var(--surface-subtle)]'
            }`}
          >
            <TrafficCone className={`w-4 h-4 ${isSwitchingTraffic ? 'animate-pulse' : ''}`} />
          </button>
        )}

        <button
          type="button"
          onClick={onToggleTheme}
          title={theme === 'dark' ? 'Switch to Light theme' : 'Switch to Black theme'}
          aria-label={theme === 'dark' ? 'Switch to light theme' : 'Switch to black theme'}
          className="w-9 h-9 rounded-lg bg-[var(--surface)]/95 backdrop-blur-md border border-[var(--border-hairline)] text-[var(--text-primary)] hover:bg-[var(--surface-subtle)] shadow-md flex items-center justify-center transition-colors"
        >
          {theme === 'dark' ? <Sun className="w-4 h-4" /> : <Moon className="w-4 h-4" />}
        </button>
      </div>

      {/* BOTTOM-LEFT FLOATING TELEMETRY DOCK + OPTIONAL ROUTE STOPS */}
      <div className="absolute bottom-4 left-4 z-[1000] flex flex-col items-start gap-2 max-w-[calc(100%-5rem)]">
        <MapStatus map={mapDownload} moving={isSyncingPin} />
        <ConditionsBar conditions={conditions} routeNote={routeNote} />

        {/* Route Stops Strip (only when stops exist) */}
        {scheduledStops.length > 0 && (
          <div
            data-testid="scheduled-stops-bar"
            className="flex flex-wrap items-center gap-1.5"
          >
            {scheduledStops.map((stop) => {
              const color = CATEGORY_COLORS[stop.category] ?? '#7c3aed';
              const isCurrent = nextStop?.order === stop.order;
              const isArrived =
                isCurrent && (nextStop.stage === 'arrived' || nextStop.distance_m <= 65);
              const isApproaching = isCurrent && !isArrived && nextStop.distance_m <= 350;
              const isPassed =
                simDistanceM > 0 &&
                ((nextStop && stop.order < nextStop.order) ||
                  (!nextStop && simDistanceM > (stopAlongMeters.get(stop.order) ?? 0) + 60));
              const alongM = stopAlongMeters.get(stop.order);

              return (
                <div
                  key={`${stop.order}-${stop.osm_id}`}
                  className={`inline-flex items-center rounded-lg border text-xs shadow-md backdrop-blur-md overflow-hidden ${
                    isArrived
                      ? 'bg-emerald-700 text-white border-emerald-600'
                      : isApproaching
                        ? 'bg-rose-50/95 border-rose-300 text-rose-950 dark:bg-rose-950/90 dark:border-rose-700 dark:text-rose-100'
                        : 'bg-[var(--surface)]/95 border-[var(--border-hairline)] text-[var(--text-primary)]'
                  }`}
                >
                  <button
                    type="button"
                    onClick={() => {
                      const map = mapRef.current;
                      if (!map) return;
                      map.setView([stop.lat, stop.lon], 17, { animate: true });
                      stopMarkersRef.current.get(stop.order)?.openPopup();
                    }}
                    className="inline-flex items-center gap-1.5 px-2.5 py-1.5 hover:opacity-85 transition-opacity"
                  >
                    <span
                      className="w-4 h-4 rounded-full text-[10px] font-bold text-white inline-flex items-center justify-center shrink-0"
                      style={{ backgroundColor: isPassed ? '#64748b' : color }}
                    >
                      {isPassed ? <CheckCircle2 className="w-3 h-3" /> : stop.order}
                    </span>
                    <span className={`font-medium truncate max-w-[140px] ${isPassed ? 'line-through opacity-70' : ''}`}>
                      {stop.name}
                    </span>
                  </button>
                  {typeof alongM === 'number' && !isPassed && (
                    <button
                      type="button"
                      onClick={() => void jumpRideToDistance(Math.max(0, alongM - 180))}
                      className="px-2 py-1.5 border-l border-[var(--border-hairline)] text-[11px] font-medium text-teal-700 dark:text-teal-400 hover:bg-[var(--surface-subtle)] transition-colors whitespace-nowrap"
                    >
                      Jump
                    </button>
                  )}
                </div>
              );
            })}
          </div>
        )}

        {/* Speed Slider Popover */}
        {speedPopoverOpen && (
          <div className="rounded-xl bg-[var(--surface)]/98 backdrop-blur-md border border-[var(--border-hairline)] shadow-xl px-4 py-3 flex items-center gap-3 text-xs">
            <span className="text-[var(--text-muted)] whitespace-nowrap">Telemetry speed</span>
            <input
              type="range"
              min={15}
              max={75}
              step={5}
              value={simSpeedKph}
              onChange={(e) => setSimSpeedKph(Number(e.target.value))}
              className="w-28 accent-teal-700 dark:accent-teal-500"
            />
            <span className="font-mono font-semibold tabular-nums text-[var(--text-primary)] w-14 text-right">
              {simSpeedKph} km/h
            </span>
          </div>
        )}

        {/* Sleek Single-Row Floating Telemetry Bar */}
        <div className="flex flex-wrap items-center gap-1.5 p-1.5 rounded-xl bg-[var(--surface)]/95 backdrop-blur-md border border-[var(--border-hairline)] shadow-[0_8px_28px_rgba(0,0,0,0.12)] dark:shadow-[0_10px_32px_rgba(0,0,0,0.5)]">
          <button
            type="button"
            disabled={decodedRoute.length < 2}
            onClick={() => setIsPlayingRide((v) => !v)}
            className="inline-flex items-center gap-1.5 px-3 py-1.5 rounded-lg text-xs font-medium bg-teal-700 text-white hover:bg-teal-800 dark:bg-teal-500 dark:text-slate-950 dark:hover:bg-teal-400 disabled:opacity-40 transition-colors whitespace-nowrap shrink-0"
          >
            {isPlayingRide ? <Pause className="w-3.5 h-3.5" /> : <Play className="w-3.5 h-3.5" />}
            {isPlayingRide ? 'Pause' : 'Simulate GPS'}
          </button>

          <button
            type="button"
            disabled={decodedRoute.length < 2}
            onClick={() => void stepRideForward(140)}
            title="Step forward 140 m along route"
            className="inline-flex items-center gap-1 px-2.5 py-1.5 rounded-lg text-xs font-medium text-[var(--text-primary)] hover:bg-[var(--surface-subtle)] disabled:opacity-40 transition-colors whitespace-nowrap shrink-0"
          >
            <StepForward className="w-3.5 h-3.5" />
            <span className="hidden sm:inline">140 m</span>
          </button>

          <button
            type="button"
            onClick={() => setSpeedPopoverOpen((v) => !v)}
            title="Adjust telemetry speed"
            className="inline-flex items-center gap-1 px-2.5 py-1.5 rounded-lg text-xs font-mono tabular-nums text-[var(--text-muted)] hover:text-[var(--text-primary)] hover:bg-[var(--surface-subtle)] transition-colors whitespace-nowrap shrink-0"
          >
            <SlidersHorizontal className="w-3 h-3" />
            {simSpeedKph} km/h
          </button>

          <div className="h-5 w-px bg-[var(--border-hairline)] mx-0.5 hidden sm:block" aria-hidden="true" />

          <div className="hidden sm:flex items-center gap-2.5 px-2 text-xs text-[var(--text-muted)] tabular-nums">
            <span className="font-mono text-[11px] text-[var(--text-primary)]">
              {snapshot.motion_state === 'STATIONARY'
                ? 'Idle'
                : `${Math.round(snapshot.speed_kph)} km/h`}
            </span>
            {decodedRoute.length >= 2 && (
              <>
                <span aria-hidden="true">·</span>
                <div className="flex items-center gap-2">
                  <div className="w-16 h-1.5 rounded-full bg-[var(--surface-subtle)] overflow-hidden">
                    <div
                      className="h-full bg-teal-700 dark:bg-teal-400 transition-transform origin-left"
                      style={{ width: `${progressPct}%` }}
                    />
                  </div>
                  <span className="font-mono text-[11px]">
                    {Math.round(simDistanceM)}/{Math.round(routeTotalMeters)} m
                  </span>
                </div>
              </>
            )}
            {snapshot.rain_hazard_active && (
              <>
                <span aria-hidden="true">·</span>
                <span className="text-amber-700 dark:text-amber-400 font-medium">Rain hazard</span>
              </>
            )}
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
