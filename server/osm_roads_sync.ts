import { DatabaseSync } from 'node:sqlite';
import { latLngToCell } from 'h3-js';
import { encodePolyline6, haversineMeters, type LatLon } from '../ui/lib/polyline';
import {
  ensureIndiaPlaceInLocationDb,
  upsertPoisIntoLocationDb,
  type MapPoi,
} from './osm_sync';

export interface OsmRoadRecord {
  way_id: string;
  name: string;
  name_norm: string;
  ref_code: string | null;
  highway_class: string;
  locality: string | null;
  oneway: boolean;
  bridge: boolean;
  surface: string | null;
  lit: boolean | null;
  min_lat: number;
  max_lat: number;
  min_lon: number;
  max_lon: number;
  centroid_lat: number;
  centroid_lon: number;
  length_m: number;
  polyline6: string;
  h3_res9_mid: bigint;
}

function h3HexToSignedI64(hex: string): bigint {
  return BigInt.asIntN(64, BigInt(`0x${hex}`));
}

/**
 * Exact TypeScript mirror of Rust `executor::normalize::normalize_road_name`
 * so `osm_roads.name_norm` written by the workbench matches Rust lookups 1:1.
 */
export function normalizeRoadName(raw: string): string {
  const pre = raw
    .trim()
    .toLowerCase()
    .replace(/[’'.,()/]/g, ' ')
    .replace(/#/g, ' number ');

  const rawTokens = pre.split(/[^a-z0-9]+/).filter(Boolean);
  const out: string[] = [];

  for (let i = 0; i < rawTokens.length; i++) {
    const tok = rawTokens[i];
    if ((tok === 'nh' || tok === 'sh' || tok === 'ah') && i + 1 < rawTokens.length && /^\d+$/.test(rawTokens[i + 1])) {
      out.push(`${tok}${rawTokens[i + 1]}`);
      i += 1;
      continue;
    }
    if (tok.startsWith('rd') && tok.length > 2 && /^\d+$/.test(tok.slice(2))) {
      out.push('road', tok.slice(2));
      continue;
    }
    if (tok.startsWith('no') && tok.length > 2 && /^\d+$/.test(tok.slice(2))) {
      out.push('number', tok.slice(2));
      continue;
    }
    const map: Record<string, string> = {
      rd: 'road',
      st: 'street',
      str: 'street',
      ln: 'lane',
      ave: 'avenue',
      blvd: 'boulevard',
      ngr: 'nagar',
      nagr: 'nagar',
      chk: 'chowk',
      chwk: 'chowk',
      chok: 'chowk',
      mr: 'more',
      mor: 'more',
      no: 'number',
      num: 'number',
      nbr: 'number',
      sec: 'sector',
      blk: 'block',
      jcn: 'junction',
      jn: 'junction',
      jct: 'junction',
      flyovr: 'flyover',
      flvr: 'flyover',
      byp: 'bypass',
      stn: 'station',
      hosp: 'hospital',
      mkt: 'market',
      clg: 'college',
      univ: 'university',
      hwy: 'highway',
      mrg: 'marg',
    };
    out.push(map[tok] ?? tok);
  }
  return out.join(' ');
}

function extractRoadNumber(raw: string): string | null {
  const norm = normalizeRoadName(raw);
  const tokens = norm.split(' ').filter(Boolean);
  for (let i = 0; i < tokens.length - 1; i++) {
    if (
      ['number', 'road', 'lane', 'sector', 'cross', 'street', 'phase', 'block', 'gate'].includes(
        tokens[i],
      ) &&
      /^\d+$/.test(tokens[i + 1])
    ) {
      return tokens[i + 1];
    }
  }
  for (let i = tokens.length - 1; i >= 0; i--) {
    if (tokens[i].length <= 3 && /^\d+$/.test(tokens[i])) {
      return tokens[i];
    }
  }
  return null;
}

function extractHighwayRef(raw: string): string | null {
  const norm = normalizeRoadName(raw);
  for (const tok of norm.split(' ')) {
    if ((tok.startsWith('nh') || tok.startsWith('sh') || tok.startsWith('ah')) && tok.length >= 3 && /^\d+$/.test(tok.slice(2))) {
      return tok.toUpperCase();
    }
  }
  return null;
}

export function splitViaChain(raw: string): string[] {
  const trimmed = raw.trim();
  if (!trimmed) return [];
  const normalized = trimmed
    .replace(/->|→|=>|[;|]/g, '\n');

  const out: string[] = [];
  for (const chunk of normalized.split('\n')) {
    const c = chunk.trim();
    if (!c) continue;
    if (/\s+and\s+then\s+/i.test(c)) {
      out.push(...c.split(/\s+and\s+then\s+/i).map((s) => s.trim()).filter(Boolean));
    } else if (/\s+then\s+/i.test(c)) {
      out.push(...c.split(/\s+then\s+/i).map((s) => s.trim()).filter(Boolean));
    } else if (/\s+and\s+/i.test(c)) {
      const parts = c.split(/\s+and\s+/i).map((s) => s.trim()).filter(Boolean);
      if (parts.length > 1 && parts.every((p) => p.length >= 3)) {
        out.push(...parts);
      } else {
        out.push(c);
      }
    } else {
      out.push(c);
    }
  }
  return out;
}

export function extractLandmarkAnchor(raw: string): string | null {
  const trimmed = raw.trim();
  const lower = trimmed.toLowerCase();
  const patterns = [
    ' in front of ',
    ' right beside ',
    ' right next to ',
    ' next to ',
    ' beside ',
    ' alongside ',
    ' along ',
    ' behind ',
    ' opposite to ',
    ' opposite ',
    ' near ',
    ' past ',
    'in front of ',
    'next to ',
    'beside ',
    'behind ',
    'opposite ',
    'past ',
  ];
  for (const pat of patterns) {
    const idx = lower.indexOf(pat);
    if (idx !== -1) {
      const after = trimmed
        .slice(idx + pat.length)
        .replace(/^[\s,-]+|[\s.,]+$/g, '')
        .replace(/^the\s+/i, '')
        .trim();
      if (after.length >= 3) return after;
    }
  }
  return null;
}

function buildRoadRecord(
  wayId: string,
  name: string,
  ptsLatLon: LatLon[],
  opts: {
    refCode?: string | null;
    highwayClass?: string;
    locality?: string | null;
    oneway?: boolean;
    bridge?: boolean;
    surface?: string | null;
    lit?: boolean | null;
  } = {},
): OsmRoadRecord | null {
  const valid = ptsLatLon.filter((p) => Number.isFinite(p.lat) && Number.isFinite(p.lon));
  if (valid.length < 2 || !name.trim()) return null;

  let minLat = Infinity;
  let maxLat = -Infinity;
  let minLon = Infinity;
  let maxLon = -Infinity;
  let totalM = 0;

  for (let i = 0; i < valid.length; i++) {
    const p = valid[i];
    if (p.lat < minLat) minLat = p.lat;
    if (p.lat > maxLat) maxLat = p.lat;
    if (p.lon < minLon) minLon = p.lon;
    if (p.lon > maxLon) maxLon = p.lon;
    if (i > 0) totalM += haversineMeters(valid[i - 1], p);
  }

  const mid = valid[Math.floor(valid.length / 2)];
  const h3Mid = h3HexToSignedI64(latLngToCell(mid.lat, mid.lon, 9));

  return {
    way_id: wayId,
    name: name.trim(),
    name_norm: normalizeRoadName(name),
    ref_code: opts.refCode ?? extractHighwayRef(name),
    highway_class: opts.highwayClass || 'road',
    locality: opts.locality ?? null,
    oneway: Boolean(opts.oneway),
    bridge: Boolean(opts.bridge),
    surface: opts.surface ?? null,
    lit: opts.lit ?? null,
    min_lat: minLat,
    max_lat: maxLat,
    min_lon: minLon,
    max_lon: maxLon,
    centroid_lat: mid.lat,
    centroid_lon: mid.lon,
    length_m: Math.max(1, totalM),
    polyline6: encodePolyline6(valid),
    h3_res9_mid: h3Mid,
  };
}

/**
 * Bulk-upserts named OSM highway segments into `locationd`'s SQLite WAL `osm_roads` table.
 */
export function upsertRoadsIntoLocationDb(dbPath: string, roads: OsmRoadRecord[]): number {
  if (roads.length === 0) return 0;
  const db = new DatabaseSync(dbPath);
  try {
    db.exec('PRAGMA busy_timeout = 5000;');
    const stmt = db.prepare(`
      INSERT INTO osm_roads (
        way_id, name, name_norm, ref_code, highway_class, locality,
        oneway, bridge, surface, lit,
        min_lat, max_lat, min_lon, max_lon,
        centroid_lat, centroid_lon, length_m, polyline6, h3_res9_mid
      ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
      ON CONFLICT(way_id) DO UPDATE SET
        name = excluded.name,
        name_norm = excluded.name_norm,
        ref_code = excluded.ref_code,
        highway_class = excluded.highway_class,
        locality = excluded.locality,
        oneway = excluded.oneway,
        bridge = excluded.bridge,
        surface = excluded.surface,
        lit = excluded.lit,
        min_lat = excluded.min_lat,
        max_lat = excluded.max_lat,
        min_lon = excluded.min_lon,
        max_lon = excluded.max_lon,
        centroid_lat = excluded.centroid_lat,
        centroid_lon = excluded.centroid_lon,
        length_m = excluded.length_m,
        polyline6 = excluded.polyline6,
        h3_res9_mid = excluded.h3_res9_mid
    `);
    let count = 0;
    db.exec('BEGIN IMMEDIATE;');
    try {
      for (const r of roads) {
        stmt.run(
          r.way_id,
          r.name,
          r.name_norm,
          r.ref_code,
          r.highway_class,
          r.locality,
          r.oneway ? 1 : 0,
          r.bridge ? 1 : 0,
          r.surface,
          r.lit === null ? null : r.lit ? 1 : 0,
          r.min_lat,
          r.max_lat,
          r.min_lon,
          r.max_lon,
          r.centroid_lat,
          r.centroid_lon,
          r.length_m,
          r.polyline6,
          r.h3_res9_mid,
        );
        count++;
      }
      db.exec('COMMIT;');
    } catch (err) {
      db.exec('ROLLBACK;');
      throw err;
    }
    return count;
  } catch {
    return 0;
  } finally {
    db.close();
  }
}

/**
 * Fetches an OSM v0.6 bounding box around `(lat, lon)` and ingests all named or `ref`-tagged
 * `highway=*` ways into `osm_roads` (and named chowks/junctions into `osm_pois`).
 */
export async function hydrateNamedRoadsFromOsmV06(
  dbPath: string,
  lat: number,
  lon: number,
  halfDeg = 0.004,
): Promise<number> {
  const dLat = halfDeg;
  const dLon = halfDeg / Math.max(0.25, Math.cos((lat * Math.PI) / 180));
  const bbox = `${(lon - dLon).toFixed(5)},${(lat - dLat).toFixed(5)},${(lon + dLon).toFixed(5)},${(lat + dLat).toFixed(5)}`;
  const url = `https://api.openstreetmap.org/api/0.6/map.json?bbox=${bbox}`;

  try {
    const res = await fetch(url, {
      headers: { 'User-Agent': 'saiy-location-workbench/0.1 (all-india)' },
      signal: AbortSignal.timeout(7000),
    });
    if (!res.ok) return 0;

    const data = (await res.json()) as {
      elements?: Array<{
        type: 'node' | 'way' | 'relation';
        id: number;
        lat?: number;
        lon?: number;
        nodes?: number[];
        tags?: Record<string, string>;
      }>;
    };

    const nodeCoords = new Map<number, LatLon>();
    const junctionPois: MapPoi[] = [];

    for (const el of data.elements ?? []) {
      if (el.type === 'node' && typeof el.lat === 'number' && typeof el.lon === 'number') {
        nodeCoords.set(el.id, { lat: el.lat, lon: el.lon });
        const tags = el.tags ?? {};
        if (
          tags.name &&
          (tags.junction ||
            tags.highway === 'mini_roundabout' ||
            tags.highway === 'traffic_signals' ||
            /\b(chowk|more|circle|crossing|square|roundabout|chauraha)\b/i.test(tags.name))
        ) {
          junctionPois.push({
            osm_id: `node:${el.id}`,
            name: tags.name,
            category: 'junction',
            lat: el.lat,
            lon: el.lon,
            tags,
          });
        }
      }
    }

    const roads: OsmRoadRecord[] = [];
    for (const el of data.elements ?? []) {
      if (el.type !== 'way' || !Array.isArray(el.nodes) || el.nodes.length < 2) continue;
      const tags = el.tags ?? {};
      const hw = tags.highway;
      if (!hw || ['service', 'track', 'footway', 'path', 'steps', 'cycleway', 'construction'].includes(hw)) {
        continue;
      }
      const name = tags.name?.trim() || tags.ref?.trim() || '';
      if (!name) continue;

      const pts: LatLon[] = [];
      for (const nid of el.nodes) {
        const pt = nodeCoords.get(nid);
        if (pt) pts.push(pt);
      }
      if (pts.length < 2) continue;

      const rec = buildRoadRecord(`way:${el.id}`, name, pts, {
        refCode: tags.ref?.trim() || null,
        highwayClass: hw,
        locality: tags['addr:suburb'] || tags['addr:city'] || null,
        oneway: tags.oneway === 'yes' || tags.oneway === '1' || tags.oneway === 'true',
        bridge:
          Boolean(tags.bridge && tags.bridge !== 'no') ||
          /\b(flyover|overbridge|bridge)\b/i.test(name),
        surface: tags.surface || null,
        lit: tags.lit === 'yes' ? true : tags.lit === 'no' ? false : null,
      });
      if (rec) roads.push(rec);
    }

    if (junctionPois.length > 0) {
      upsertPoisIntoLocationDb(dbPath, junctionPois);
    }
    return upsertRoadsIntoLocationDb(dbPath, roads);
  } catch {
    return 0;
  }
}

function lookupPoiCoordsInDb(dbPath: string, query: string): LatLon | null {
  const db = new DatabaseSync(dbPath);
  try {
    db.exec('PRAGMA busy_timeout = 3000;');
    const row = db
      .prepare(
        `SELECT lat, lon FROM osm_pois WHERE lower(name) LIKE lower(?) ORDER BY length(name) ASC LIMIT 1`,
      )
      .get(`%${query.trim()}%`) as { lat?: number; lon?: number } | undefined;
    if (row && typeof row.lat === 'number' && typeof row.lon === 'number') {
      return { lat: row.lat, lon: row.lon };
    }
    return null;
  } catch {
    return null;
  } finally {
    db.close();
  }
}

async function hydrateSingleRoadOrJunction(
  dbPath: string,
  roadQuery: string,
  near?: { lat: number; lon: number },
): Promise<boolean> {
  const trimmed = roadQuery.trim();
  if (!trimmed) return false;

  // Handle landmark-anchored phrases ("road beside Ashok Nagar Park", "lane behind Firayalal"):
  // hydrate the anchor landmark AND pull named roads in a ~450m OSM v0.6 box around it.
  const anchor = extractLandmarkAnchor(trimmed);
  if (anchor) {
    await ensureIndiaPlaceInLocationDb(dbPath, anchor, near);
    const anchorPt = lookupPoiCoordsInDb(dbPath, anchor);
    if (anchorPt) {
      await hydrateNamedRoadsFromOsmV06(dbPath, anchorPt.lat, anchorPt.lon, 0.0045);
      return true;
    }
  }

  const requestedNum = extractRoadNumber(trimmed);
  const hwRef = extractHighwayRef(trimmed);
  const variants: string[] = [];
  const addVariant = (v: string) => {
    const clean = v.replace(/\s+/g, ' ').trim();
    if (clean && !variants.some((x) => x.toLowerCase() === clean.toLowerCase())) {
      variants.push(clean);
    }
  };

  addVariant(
    trimmed
      .replace(/\broad\s+number\s*(\d+)/gi, 'Road No. $1')
      .replace(/\bnumber\s*(\d+)/gi, 'No. $1')
      .replace(/\brd\.?\s*no\.?\s*(\d+)/gi, 'Road No. $1')
      .replace(/\bngr\b/gi, 'Nagar')
      .replace(/\bchwk\b|\bchk\b/gi, 'Chowk')
      .replace(/,\s*/g, ' '),
  );
  addVariant(
    trimmed
      .replace(/\broad\s+number\s*(\d+)/gi, 'Road No $1')
      .replace(/\bnumber\s*(\d+)/gi, 'No $1')
      .replace(/,\s*/g, ' '),
  );
  if (hwRef) {
    const digits = hwRef.slice(2);
    const prefix = hwRef.slice(0, 2);
    addVariant(`${prefix}-${digits}`);
    addVariant(`${prefix} ${digits}`);
  }
  if (trimmed.includes(',')) {
    const parts = trimmed.split(',').map((p) => p.trim()).filter(Boolean);
    if (parts.length >= 2) {
      addVariant(`${parts[1].replace(/\broad\s+number\s*(\d+)/gi, 'Road No. $1')} ${parts[0]}`);
    }
  }
  addVariant(trimmed);

  type NominatimGeoHit = {
    osm_type?: string;
    osm_id?: number;
    name?: string;
    display_name?: string;
    lat?: string;
    lon?: string;
    type?: string;
    category?: string;
    geojson?: {
      type?: string;
      coordinates?: unknown;
    };
  };

  const fetchHits = async (q: string, boundedNear?: { lat: number; lon: number }): Promise<NominatimGeoHit[]> => {
    try {
      const deg = 0.35;
      const box = boundedNear
        ? `&bounded=1&viewbox=${(boundedNear.lon - deg).toFixed(4)},${(boundedNear.lat + deg).toFixed(4)},${(boundedNear.lon + deg).toFixed(4)},${(boundedNear.lat - deg).toFixed(4)}`
        : '';
      const url = `https://nominatim.openstreetmap.org/search?format=jsonv2&countrycodes=in&polygon_geojson=1${box}&limit=10&q=${encodeURIComponent(
        q,
      )}`;
      const res = await fetch(url, {
        headers: { 'User-Agent': 'saiy-location-workbench/0.1 (all-india)' },
        signal: AbortSignal.timeout(4500),
      });
      if (!res.ok) return [];
      const rows = (await res.json()) as NominatimGeoHit[];
      return Array.isArray(rows) ? rows : [];
    } catch {
      return [];
    }
  };

  const collected: NominatimGeoHit[] = [];
  const seen = new Set<string>();
  const addHits = (hits: NominatimGeoHit[]) => {
    for (const h of hits) {
      const k = `${h.osm_type ?? 'way'}:${h.osm_id ?? `${h.lat}_${h.lon}`}`;
      if (!seen.has(k)) {
        seen.add(k);
        collected.push(h);
      }
    }
  };

  if (near) {
    for (const v of variants.slice(0, 3)) {
      addHits(await fetchHits(v, near));
      const hasGoodHighway = collected.some((h) => {
        if (h.category !== 'highway') return false;
        if (!requestedNum) return true;
        return extractRoadNumber(h.name || h.display_name || '') === requestedNum;
      });
      if (hasGoodHighway && collected.length >= 2) break;
    }
  }
  if (collected.length === 0) {
    for (const v of variants.slice(0, 2)) {
      addHits(await fetchHits(v));
      if (collected.length > 0) break;
    }
  }

  const roadsToInsert: OsmRoadRecord[] = [];
  const poisToInsert: MapPoi[] = [];

  for (const h of collected) {
    const name = h.name?.trim() || h.display_name?.split(',')[0]?.trim() || trimmed;
    const hitNum = extractRoadNumber(name);
    if (requestedNum && hitNum && hitNum !== requestedNum) {
      continue; // Strict road-number discipline: never confuse Road 1 with Road 2!
    }

    const lat = Number(h.lat);
    const lon = Number(h.lon);
    if (!Number.isFinite(lat) || !Number.isFinite(lon)) continue;

    // Extract LineString / MultiLineString geometries directly into `osm_roads`
    const lineGroups: [number, number][][] = [];
    if (h.geojson?.type === 'LineString' && Array.isArray(h.geojson.coordinates)) {
      lineGroups.push(h.geojson.coordinates as [number, number][]);
    } else if (h.geojson?.type === 'MultiLineString' && Array.isArray(h.geojson.coordinates)) {
      for (const seg of h.geojson.coordinates as [number, number][][]) {
        if (Array.isArray(seg) && seg.length >= 2) lineGroups.push(seg);
      }
    }

    if (lineGroups.length > 0 && (h.category === 'highway' || !/\b(chowk|more|circle|square)\b/i.test(trimmed))) {
      lineGroups.forEach((rawLine, idx) => {
        const pts: LatLon[] = rawLine
          .filter((c) => Array.isArray(c) && Number.isFinite(c[0]) && Number.isFinite(c[1]))
          .map((c) => ({ lat: c[1], lon: c[0] }));
        const wayId = `way:${h.osm_id ?? Date.now()}${lineGroups.length > 1 ? `_${idx}` : ''}`;
        const locality =
          h.display_name
            ?.split(',')
            .slice(1, 3)
            .map((s) => s.trim())
            .filter(Boolean)
            .join(', ') || null;
        const rec = buildRoadRecord(wayId, name, pts, {
          refCode: hwRef,
          highwayClass: h.type || 'road',
          locality,
          bridge: /\b(flyover|overbridge|bridge)\b/i.test(name),
        });
        if (rec) roadsToInsert.push(rec);
      });
    } else {
      const isJunc = /\b(chowk|more|circle|crossing|junction|square|roundabout|chauraha)\b/i.test(
        `${trimmed} ${name}`,
      );
      poisToInsert.push({
        osm_id: `${isJunc ? 'junc' : 'nom'}:${h.osm_type ?? 'node'}:${h.osm_id ?? Date.now()}`,
        name,
        category: isJunc ? 'junction' : h.category === 'highway' ? 'road' : 'place',
        lat,
        lon,
        tags: {
          name,
          query_hint: trimmed.toLowerCase(),
          display_name: h.display_name || name,
          source: 'nominatim_in',
        },
      });
    }
  }

  let inserted = 0;
  if (roadsToInsert.length > 0) {
    inserted += upsertRoadsIntoLocationDb(dbPath, roadsToInsert);
  }
  if (poisToInsert.length > 0) {
    inserted += upsertPoisIntoLocationDb(dbPath, poisToInsert);
  }
  return inserted > 0;
}

/**
 * Hydrates a `via_roads` entry (supporting multi-road chains like `"Argora Chowk -> Ashok Nagar Rd 1"`
 * as well as landmark-anchored phrases like `"road beside Ashok Nagar Park"`).
 */
export async function ensureIndiaRoadOrJunctionInLocationDb(
  dbPath: string,
  roadQuery: string,
  near?: { lat: number; lon: number },
): Promise<boolean> {
  const segments = splitViaChain(roadQuery);
  if (segments.length === 0) return false;
  const results = await Promise.all(
    segments.slice(0, 5).map((seg) => hydrateSingleRoadOrJunction(dbPath, seg, near)),
  );
  return results.some(Boolean);
}

/**
 * Hydrates all spatial-intent entities (`via_roads`, `via_areas`, `avoid_places`,
 * `stops[].near`, `stops[].before_via`, `stops[].after_via`) into `osm_roads` / `osm_pois`
 * before forwarding `agent.call(execute)` to `location.sock`.
 */
export async function hydrateSpatialIntentEntities(
  dbPath: string,
  args: Record<string, unknown>,
  currentPin: { lat: number; lon: number },
): Promise<boolean> {
  const tasks: Array<Promise<boolean>> = [];

  if (Array.isArray(args.via_roads)) {
    for (const r of args.via_roads.slice(0, 5)) {
      if (typeof r === 'string' && r.trim()) {
        tasks.push(ensureIndiaRoadOrJunctionInLocationDb(dbPath, r, currentPin));
      }
    }
  }

  if (Array.isArray(args.via_areas)) {
    for (const area of args.via_areas.slice(0, 4)) {
      if (typeof area === 'string' && area.trim()) {
        tasks.push(ensureIndiaPlaceInLocationDb(dbPath, area, currentPin));
      }
    }
  }

  if (Array.isArray(args.avoid_places)) {
    for (const place of args.avoid_places.slice(0, 5)) {
      if (typeof place === 'string' && place.trim()) {
        tasks.push(ensureIndiaRoadOrJunctionInLocationDb(dbPath, place, currentPin));
        tasks.push(ensureIndiaPlaceInLocationDb(dbPath, place, currentPin));
      }
    }
  }

  if (Array.isArray(args.stops)) {
    for (const stop of args.stops.slice(0, 5)) {
      if (!stop || typeof stop !== 'object') continue;
      const s = stop as Record<string, unknown>;
      for (const field of ['near', 'before_via', 'after_via'] as const) {
        const val = s[field];
        if (typeof val === 'string' && val.trim()) {
          tasks.push(ensureIndiaPlaceInLocationDb(dbPath, val, currentPin));
          tasks.push(ensureIndiaRoadOrJunctionInLocationDb(dbPath, val, currentPin));
        }
      }
    }
  }

  if (tasks.length === 0) return false;
  const settled = await Promise.allSettled(tasks);
  return settled.some((r) => r.status === 'fulfilled' && r.value);
}
