import http from 'node:http';
import { decodePolyline6, encodePolyline6, haversineMeters, type LatLon } from '../ui/lib/polyline';

export interface ValhallaBridgeHandle {
  url: string;
  port: number;
  close: () => Promise<void>;
}

interface ValhallaLocation {
  lat: number;
  lon: number;
  type?: 'break' | 'through' | 'via' | 'break_through';
  radius?: number;
}

interface ValhallaRouteRequest {
  locations?: ValhallaLocation[];
  costing?: string;
  alternates?: number;
  exclude_locations?: ValhallaLocation[];
  exclude_polygons?: number[][][];
  costing_options?: Record<string, Record<string, unknown>>;
}

function pointInLonLatRing(pt: LatLon, ring: number[][]): boolean {
  if (ring.length < 3) return false;
  let inside = false;
  for (let i = 0, j = ring.length - 1; i < ring.length; j = i++) {
    const xi = ring[i][0];
    const yi = ring[i][1];
    const xj = ring[j][0];
    const yj = ring[j][1];
    const intersect =
      yi > pt.lat !== yj > pt.lat &&
      pt.lon < ((xj - xi) * (pt.lat - yi)) / (yj - yi + 1e-12) + xi;
    if (intersect) inside = !inside;
  }
  return inside;
}

function ringCentroid(ring: number[][]): LatLon | null {
  if (ring.length === 0) return null;
  let sumLat = 0;
  let sumLon = 0;
  let n = 0;
  for (const c of ring) {
    if (c.length >= 2 && Number.isFinite(c[0]) && Number.isFinite(c[1])) {
      sumLon += c[0];
      sumLat += c[1];
      n++;
    }
  }
  return n > 0 ? { lat: sumLat / n, lon: sumLon / n } : null;
}

function osrmModifierToValhallaType(type?: string, modifier?: string): number {
  const t = (type ?? '').toLowerCase();
  const m = (modifier ?? '').toLowerCase();
  if (t === 'depart') return 1;
  if (t === 'arrive') return 4;
  if (t === 'roundabout' || t === 'rotary' || t === 'exit roundabout') return 26;
  if (t === 'merge') return 21;
  if (t === 'off ramp' || t === 'on ramp') {
    return m.includes('left') ? 19 : 17;
  }
  if (m === 'uturn') return 13;
  if (m === 'sharp left') return 14;
  if (m === 'left') return 15;
  if (m === 'slight left') return 16;
  if (m === 'sharp right') return 11;
  if (m === 'right') return 10;
  if (m === 'slight right') return 9;
  return 8;
}

function buildInstruction(type?: string, modifier?: string, name?: string): string {
  const road = name && name.trim().length > 0 ? ` onto ${name.trim()}` : '';
  const t = (type ?? '').toLowerCase();
  const m = (modifier ?? '').toLowerCase();
  if (t === 'depart') return `Head out${name ? ` on ${name.trim()}` : ''}`;
  if (t === 'arrive') return 'Arrive at destination';
  if (t === 'roundabout' || t === 'rotary') return `Enter roundabout${road}`;
  if (m === 'uturn') return `Make a U-turn${road}`;
  if (m === 'sharp left') return `Make a sharp left${road}`;
  if (m === 'left') return `Turn left${road}`;
  if (m === 'slight left') return `Keep left${road}`;
  if (m === 'sharp right') return `Make a sharp right${road}`;
  if (m === 'right') return `Turn right${road}`;
  if (m === 'slight right') return `Keep right${road}`;
  return `Continue straight${road}`;
}

function nearestShapeIndex(shape: LatLon[], target: LatLon, minIdx: number): number {
  if (shape.length === 0) return 0;
  let bestIdx = Math.min(minIdx, shape.length - 1);
  let bestDist = Infinity;
  for (let i = Math.min(minIdx, shape.length - 1); i < shape.length; i++) {
    const d = haversineMeters(shape[i], target);
    if (d < bestDist) {
      bestDist = d;
      bestIdx = i;
    }
  }
  return bestIdx;
}

/**
 * Generates a realistic multi-turn L-shaped / stepped road fallback when OSRM is unreachable,
 * ensuring speed-adaptive turn-by-turn guidance always receives multi-maneuver routes.
 */
function buildFallbackTrip(
  locations: ValhallaLocation[],
  costing: string,
  excludeLocations: ValhallaLocation[],
): Record<string, unknown> {
  const start = locations[0] ?? { lat: 19.076, lon: 72.8777 };
  const end = locations[locations.length - 1] ?? { lat: 19.0596, lon: 72.8295 };

  const waypoints: LatLon[] = [];
  for (let i = 0; i < locations.length - 1; i++) {
    const a = locations[i];
    const b = locations[i + 1];
    // Insert two turns per leg so turn-by-turn deceleration works realistically even offline.
    const mid1: LatLon = {
      lat: a.lat + (b.lat - a.lat) * 0.55,
      lon: a.lon + (b.lon - a.lon) * 0.12,
    };
    const mid2: LatLon = {
      lat: a.lat + (b.lat - a.lat) * 0.65,
      lon: a.lon + (b.lon - a.lon) * 0.85,
    };
    if (excludeLocations.length > 0) {
      mid1.lon += 0.0025;
      mid2.lat += 0.002;
    }
    if (waypoints.length === 0) waypoints.push({ lat: a.lat, lon: a.lon });
    waypoints.push(mid1, mid2, { lat: b.lat, lon: b.lon });
  }

  // Subdivide segments so polyline projection and distance tracking stay smooth.
  const dense: LatLon[] = [];
  const keyIndices: number[] = [];
  for (let i = 0; i < waypoints.length - 1; i++) {
    const a = waypoints[i];
    const b = waypoints[i + 1];
    keyIndices.push(dense.length);
    const steps = 8;
    for (let s = 0; s < steps; s++) {
      const t = s / steps;
      dense.push({
        lat: a.lat + (b.lat - a.lat) * t,
        lon: a.lon + (b.lon - a.lon) * t,
      });
    }
  }
  keyIndices.push(dense.length);
  dense.push(waypoints[waypoints.length - 1]);

  let totalMeters = 0;
  for (let i = 0; i < dense.length - 1; i++) {
    totalMeters += haversineMeters(dense[i], dense[i + 1]);
  }
  const speedMps = costing === 'pedestrian' ? 1.4 : costing === 'auto' ? 8.5 : 10.5;
  const totalTime = Math.max(60, totalMeters / speedMps);
  const totalKm = Math.max(0.2, totalMeters / 1000);

  const maneuvers: Record<string, unknown>[] = [];
  const streetNames = ['Link Road', 'Western Express Hwy', 'Hill Road', 'Pali Mala Road'];
  for (let k = 0; k < keyIndices.length; k++) {
    const beginIdx = keyIndices[k];
    const endIdx = k + 1 < keyIndices.length ? keyIndices[k + 1] : dense.length - 1;
    let segM = 0;
    for (let i = beginIdx; i < endIdx; i++) {
      segM += haversineMeters(dense[i], dense[i + 1]);
    }
    const isFirst = k === 0;
    const isLast = k === keyIndices.length - 1;
    const road = streetNames[k % streetNames.length];
    const vType = isFirst ? 1 : isLast ? 4 : k % 2 === 1 ? 15 : 10;
    const instruction = isFirst
      ? `Head out on ${road}`
      : isLast
        ? 'Arrive at destination'
        : k % 2 === 1
          ? `Turn left onto ${road}`
          : `Turn right onto ${road}`;
    maneuvers.push({
      type: vType,
      instruction,
      street_names: [road],
      length: Number((segM / 1000).toFixed(3)),
      time: Number((segM / speedMps).toFixed(1)),
      begin_shape_index: beginIdx,
      end_shape_index: endIdx,
    });
  }

  // Keep lint happy on start/end usage.
  void start;
  void end;

  return {
    summary: { time: Number(totalTime.toFixed(1)), length: Number(totalKm.toFixed(3)) },
    legs: [
      {
        shape: encodePolyline6(dense),
        maneuvers,
      },
    ],
  };
}

interface OsrmRouteRaw {
  geometry: string;
  distance: number;
  duration: number;
  legs: Array<{
    steps: Array<{
      name?: string;
      distance: number;
      duration: number;
      maneuver?: { type?: string; modifier?: string; location?: [number, number] };
    }>;
  }>;
}

async function queryOsrmRaw(
  locations: ValhallaLocation[],
  profile: string,
  wantAlternatives: boolean,
): Promise<OsrmRouteRaw[]> {
  if (locations.length < 2) return [];
  const coords = locations.map((l) => `${l.lon.toFixed(6)},${l.lat.toFixed(6)}`).join(';');
  const hasThrough = locations.some((l) => l.type === 'through' || l.type === 'via');
  let waypointsParam = '';
  if (hasThrough && locations.length >= 3) {
    const breakIndices: number[] = [];
    for (let i = 0; i < locations.length; i++) {
      const isEdge = i === 0 || i === locations.length - 1;
      const isThrough = locations[i].type === 'through' || locations[i].type === 'via';
      if (isEdge || !isThrough) {
        breakIndices.push(i);
      }
    }
    waypointsParam = `&waypoints=${breakIndices.join(';')}`;
  }
  const url = `https://router.project-osrm.org/route/v1/${profile}/${coords}?overview=full&geometries=polyline6&steps=true&alternatives=${wantAlternatives && !hasThrough ? 'true' : 'false'}${waypointsParam}`;

  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), 3500);
  try {
    const res = await fetch(url, {
      signal: controller.signal,
      headers: { 'User-Agent': 'saiy-location-workbench/0.1' },
    });
    if (!res.ok) return [];
    const data = (await res.json()) as { code?: string; routes?: OsrmRouteRaw[] };
    if (data.code !== 'Ok' || !Array.isArray(data.routes)) return [];
    return data.routes;
  } catch {
    return [];
  } finally {
    clearTimeout(timer);
  }
}

async function fetchOsrmRouteAsValhalla(
  locations: ValhallaLocation[],
  costing: string,
  excludeLocations: ValhallaLocation[],
  excludePolygons: number[][][],
  alternates: number,
  costingOptions?: Record<string, Record<string, unknown>>,
): Promise<Record<string, unknown> | null> {
  if (locations.length < 2) return null;
  const profile = costing === 'pedestrian' ? 'foot' : 'driving';
  const opts = costingOptions?.[costing] ?? {};
  const preferFewerTurns = typeof opts.maneuver_penalty === 'number' && opts.maneuver_penalty >= 15;
  const preferShortest = opts.shortest === true;
  const hasExclusions = excludeLocations.length > 0 || excludePolygons.length > 0;
  const wantAlternatives =
    alternates > 0 || hasExclusions || preferFewerTurns || preferShortest;

  const baseRoutes = await queryOsrmRaw(locations, profile, wantAlternatives);
  if (baseRoutes.length === 0) return null;

  // Score exclusion penalty across both `exclude_locations` and `exclude_polygons`.
  const scoreExclusionPenalty = (shape: LatLon[]): number => {
    if (!hasExclusions) return 0;
    let penalty = 0;
    for (const ex of excludeLocations) {
      let minD = Infinity;
      for (const pt of shape) {
        const d = haversineMeters(pt, ex);
        if (d < minD) minD = d;
      }
      if (minD < 120) penalty += (120 - minD) * 2;
    }
    for (const ring of excludePolygons) {
      let hits = 0;
      for (const pt of shape) {
        if (pointInLonLatRing(pt, ring)) hits++;
      }
      if (hits > 0) penalty += 300 + hits * 40;
    }
    return penalty;
  };

  const convertRoute = (route: OsrmRouteRaw) => {
    const shapePts = decodePolyline6(route.geometry);
    const maneuvers: Record<string, unknown>[] = [];
    let cursor = 0;

    const allSteps = route.legs.flatMap((leg) => leg.steps ?? []);
    for (let i = 0; i < allSteps.length; i++) {
      const step = allSteps[i];
      const mLoc = step.maneuver?.location;
      const beginIdx =
        mLoc && shapePts.length > 0
          ? nearestShapeIndex(shapePts, { lat: mLoc[1], lon: mLoc[0] }, cursor)
          : cursor;
      cursor = beginIdx;
      const nextStep = allSteps[i + 1];
      const nextLoc = nextStep?.maneuver?.location;
      const endIdx =
        nextLoc && shapePts.length > 0
          ? Math.max(beginIdx, nearestShapeIndex(shapePts, { lat: nextLoc[1], lon: nextLoc[0] }, beginIdx))
          : Math.max(beginIdx, shapePts.length - 1);

      const vType = osrmModifierToValhallaType(step.maneuver?.type, step.maneuver?.modifier);
      const instruction = buildInstruction(
        step.maneuver?.type,
        step.maneuver?.modifier,
        step.name,
      );
      const streetNames = step.name && step.name.trim().length > 0 ? [step.name.trim()] : [];
      const durationFactor = costing === 'motorcycle' ? 0.85 : 1.0;

      maneuvers.push({
        type: vType,
        instruction,
        street_names: streetNames,
        length: Number((step.distance / 1000).toFixed(3)),
        time: Number((step.duration * durationFactor).toFixed(1)),
        begin_shape_index: beginIdx,
        end_shape_index: endIdx,
      });
    }

    const durationFactor = costing === 'motorcycle' ? 0.85 : 1.0;
    return {
      penalty: scoreExclusionPenalty(shapePts),
      maneuverCount: maneuvers.length,
      distanceM: route.distance,
      durationS: route.duration * durationFactor,
      trip: {
        summary: {
          time: Number((route.duration * durationFactor).toFixed(1)),
          length: Number((route.distance / 1000).toFixed(3)),
        },
        legs: [
          {
            shape: route.geometry,
            maneuvers,
          },
        ],
      },
    };
  };

  let converted = baseRoutes.map(convertRoute);

  // If every base route violates an avoid polygon/location on a simple A->B trip,
  // probe perpendicular bypass waypoints (~800m left/right of the avoided target) via OSRM!
  if (hasExclusions && converted.every((c) => c.penalty > 0) && locations.length === 2) {
    const start = locations[0];
    const end = locations[1];
    const avoidCenter =
      (excludePolygons.length > 0 ? ringCentroid(excludePolygons[0]) : null) ??
      excludeLocations[0];
    if (avoidCenter) {
      const cosLat = Math.max(0.25, Math.cos((avoidCenter.lat * Math.PI) / 180));
      const dx = (end.lon - start.lon) * cosLat;
      const dy = end.lat - start.lat;
      const mag = Math.hypot(dx, dy);
      if (mag > 1e-6) {
        const perpLat = dx / mag;
        const perpLon = -dy / mag / cosLat;
        const offsetDeg = 0.0075; // ~830 m lateral bypass
        const leftWp: ValhallaLocation = {
          lat: avoidCenter.lat + perpLat * offsetDeg,
          lon: avoidCenter.lon + perpLon * offsetDeg,
          type: 'via',
        };
        const rightWp: ValhallaLocation = {
          lat: avoidCenter.lat - perpLat * offsetDeg,
          lon: avoidCenter.lon - perpLon * offsetDeg,
          type: 'via',
        };
        const [leftRoutes, rightRoutes] = await Promise.all([
          queryOsrmRaw([start, leftWp, end], profile, false),
          queryOsrmRaw([start, rightWp, end], profile, false),
        ]);
        for (const r of [...leftRoutes, ...rightRoutes]) {
          converted.push(convertRoute(r));
        }
      }
    }
  }

  converted.sort((a, b) => {
    if (a.penalty !== b.penalty) return a.penalty - b.penalty;
    if (preferFewerTurns && a.maneuverCount !== b.maneuverCount) {
      return a.maneuverCount - b.maneuverCount;
    }
    if (preferShortest && Math.abs(a.distanceM - b.distanceM) > 10) {
      return a.distanceM - b.distanceM;
    }
    return a.durationS - b.durationS;
  });

  const primary = converted[0].trip;
  const altTrips = converted.slice(1, 4).map((c) => ({ trip: c.trip }));
  return altTrips.length > 0 ? { trip: primary, alternates: altTrips } : { trip: primary };
}

function buildIsochroneGeoJson(center: ValhallaLocation, minutes: number, costing: string) {
  const speedKph = costing === 'pedestrian' ? 4.8 : costing === 'auto' ? 22 : 28;
  const radiusKm = Math.max(0.4, (speedKph * minutes) / 60 * 0.72);
  const dLat = radiusKm / 111.0;
  const dLon = radiusKm / (111.0 * Math.max(0.2, Math.cos((center.lat * Math.PI) / 180)));
  const ring: [number, number][] = [];
  const vertices = 16;
  for (let i = 0; i <= vertices; i++) {
    const theta = (i / vertices) * Math.PI * 2;
    const wobble = 0.88 + 0.14 * Math.sin(theta * 3);
    ring.push([
      Number((center.lon + Math.cos(theta) * dLon * wobble).toFixed(6)),
      Number((center.lat + Math.sin(theta) * dLat * wobble).toFixed(6)),
    ]);
  }
  return {
    type: 'FeatureCollection',
    features: [
      {
        type: 'Feature',
        properties: { contour: minutes, metric: 'time' },
        geometry: {
          type: 'Polygon',
          coordinates: [ring],
        },
      },
    ],
  };
}

/**
 * Starts a local Valhalla-compatible HTTP adapter that translates locationd's Valhalla requests
 * to real OSRM street routing (with graceful offline fallback).
 */
export async function startValhallaBridge(): Promise<ValhallaBridgeHandle> {
  const server = http.createServer(async (req, res) => {
    const urlPath = (req.url ?? '/').split('?')[0];
    res.setHeader('Content-Type', 'application/json');

    if (req.method === 'GET' && urlPath === '/status') {
      res.writeHead(200);
      res.end(JSON.stringify({ version: '3.5-osrm-bridge', tileset_last_modified: Date.now() }));
      return;
    }

    const chunks: Buffer[] = [];
    for await (const chunk of req) {
      chunks.push(Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk));
    }
    const rawBody = Buffer.concat(chunks).toString('utf8');
    let body: Record<string, unknown> = {};
    try {
      body = rawBody ? (JSON.parse(rawBody) as Record<string, unknown>) : {};
    } catch {
      res.writeHead(400);
      res.end(JSON.stringify({ error: 'invalid JSON' }));
      return;
    }

    if (urlPath === '/route') {
      const r = body as ValhallaRouteRequest;
      const locations = r.locations ?? [];
      const costing = r.costing ?? 'motorcycle';
      const excludes = r.exclude_locations ?? [];
      const excludePolygons = Array.isArray(r.exclude_polygons) ? r.exclude_polygons : [];
      const alternates = r.alternates ?? 0;

      const osrmResp = await fetchOsrmRouteAsValhalla(
        locations,
        costing,
        excludes,
        excludePolygons,
        alternates,
        r.costing_options,
      );
      if (osrmResp) {
        res.writeHead(200);
        res.end(JSON.stringify(osrmResp));
        return;
      }

      const fallbackTrip = buildFallbackTrip(locations, costing, excludes);
      res.writeHead(200);
      res.end(JSON.stringify({ trip: fallbackTrip }));
      return;
    }

    if (urlPath === '/trace_attributes') {
      const shape = (body.shape as ValhallaLocation[] | undefined) ?? [];
      const last = shape[shape.length - 1] ?? { lat: 19.076, lon: 72.8777 };
      const wayId = Math.abs(Math.round(last.lat * 10000) * 1000 + Math.round(last.lon * 10000));
      res.writeHead(200);
      res.end(
        JSON.stringify({
          edges: [
            {
              way_id: wayId,
              names: ['Local Arterial Road'],
              begin_heading: 15,
            },
          ],
        }),
      );
      return;
    }

    if (urlPath === '/sources_to_targets') {
      const sources = (body.sources as ValhallaLocation[] | undefined) ?? [];
      const targets = (body.targets as ValhallaLocation[] | undefined) ?? [];
      const costing = (body.costing as string | undefined) ?? 'motorcycle';
      const speedMps = costing === 'pedestrian' ? 1.4 : costing === 'auto' ? 7.5 : 9.5;
      const rows = sources.map((src, sIdx) =>
        targets.map((tgt, tIdx) => {
          const distM = haversineMeters(src, tgt) * 1.25;
          return {
            from_index: sIdx,
            to_index: tIdx,
            distance: Number((distM / 1000).toFixed(3)),
            time: Number((distM / speedMps).toFixed(1)),
          };
        }),
      );
      res.writeHead(200);
      res.end(JSON.stringify({ sources_to_targets: rows }));
      return;
    }

    if (urlPath === '/isochrone') {
      const locations = (body.locations as ValhallaLocation[] | undefined) ?? [];
      const contours = (body.contours as Array<{ time?: number }> | undefined) ?? [{ time: 15 }];
      const costing = (body.costing as string | undefined) ?? 'motorcycle';
      const center = locations[0] ?? { lat: 19.076, lon: 72.8777 };
      const mins = contours[0]?.time ?? 15;
      res.writeHead(200);
      res.end(JSON.stringify(buildIsochroneGeoJson(center, mins, costing)));
      return;
    }

    res.writeHead(404);
    res.end(JSON.stringify({ error: `unsupported path ${urlPath}` }));
  });

  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', () => resolve()));
  const addr = server.address();
  const port = typeof addr === 'object' && addr ? addr.port : 0;

  return {
    url: `http://127.0.0.1:${port}`,
    port,
    close: () =>
      new Promise<void>((resolve) => {
        server.close(() => resolve());
      }),
  };
}
