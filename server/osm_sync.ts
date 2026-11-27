import { DatabaseSync } from 'node:sqlite';
import { latLngToCell } from 'h3-js';

export interface MapPoi {
  osm_id: string;
  name: string;
  category: string;
  lat: number;
  lon: number;
  tags: Record<string, string>;
}

export interface BuildingFootprint {
  osm_id: string;
  name: string;
  buildingType: string;
  levels?: string;
  address?: string;
  coordinates: [number, number][]; // [lat, lon] ring for Leaflet polygon
}

export interface OsmSyncResult {
  source: 'osm_v06_live' | 'seed_fallback';
  center: { lat: number; lon: number };
  poisIngested: number;
  pois: MapPoi[];
  buildings: BuildingFootprint[];
  note: string;
}

function h3HexToSignedI64(hex: string): bigint {
  return BigInt.asIntN(64, BigInt(`0x${hex}`));
}

/**
 * Curated all-India seed hubs & landmarks so immediate routing and spatial queries work
 * across major Indian cities even before live OSM v0.6 sync around a dropped pin.
 */
export const DEFAULT_INDIA_POIS: MapPoi[] = [
  {
    osm_id: 'node:mumbai_south',
    name: 'South Mumbai',
    category: 'place',
    lat: 18.922,
    lon: 72.8347,
    tags: { place: 'suburb', name: 'South Mumbai', 'addr:city': 'Mumbai' },
  },
  {
    osm_id: 'node:colaba',
    name: 'Colaba',
    category: 'place',
    lat: 18.9067,
    lon: 72.8147,
    tags: { place: 'neighbourhood', name: 'Colaba', 'addr:city': 'Mumbai' },
  },
  {
    osm_id: 'node:bandra_west',
    name: 'Bandra West',
    category: 'place',
    lat: 19.0596,
    lon: 72.8295,
    tags: { place: 'suburb', name: 'Bandra West', 'addr:city': 'Mumbai' },
  },
  {
    osm_id: 'node:andheri_west',
    name: 'Andheri West',
    category: 'place',
    lat: 19.1197,
    lon: 72.8468,
    tags: { place: 'suburb', name: 'Andheri West', 'addr:city': 'Mumbai' },
  },
  {
    osm_id: 'node:bkc',
    name: 'Bandra Kurla Complex',
    category: 'place',
    lat: 19.0653,
    lon: 72.8685,
    tags: { place: 'neighbourhood', name: 'Bandra Kurla Complex', 'addr:city': 'Mumbai' },
  },
  {
    osm_id: 'node:dadar_station',
    name: 'Dadar Station',
    category: 'station',
    lat: 19.0178,
    lon: 72.8478,
    tags: { railway: 'station', name: 'Dadar Station', 'addr:city': 'Mumbai' },
  },
  {
    osm_id: 'node:andheri_subway',
    name: 'Andheri Subway',
    category: 'landmark',
    lat: 19.1197,
    lon: 72.8468,
    tags: { highway: 'road', name: 'Andheri Subway', 'addr:city': 'Mumbai' },
  },
  {
    osm_id: 'node:reliance_fresh_dadar',
    name: 'Reliance Fresh Dadar',
    category: 'supermarket',
    lat: 19.0215,
    lon: 72.8432,
    tags: { shop: 'supermarket', opening_hours: '24/7' },
  },
  {
    osm_id: 'node:natures_basket_bandra',
    name: 'Natures Basket Hill Road',
    category: 'supermarket',
    lat: 19.0568,
    lon: 72.8318,
    tags: { shop: 'supermarket', opening_hours: '08:00-22:30' },
  },
  {
    osm_id: 'node:apollo_pharmacy_mahim',
    name: 'Apollo Pharmacy Mahim',
    category: 'pharmacy',
    lat: 19.0398,
    lon: 72.8405,
    tags: { amenity: 'pharmacy', opening_hours: '24/7' },
  },
  {
    osm_id: 'node:wellness_forever_bandra',
    name: 'Wellness Forever Bandra',
    category: 'pharmacy',
    lat: 19.0604,
    lon: 72.8326,
    tags: { amenity: 'pharmacy', opening_hours: '24/7' },
  },
  {
    osm_id: 'node:hp_fuel_worli',
    name: 'HP Petrol Pump Worli',
    category: 'fuel',
    lat: 19.0042,
    lon: 72.8189,
    tags: { amenity: 'fuel', opening_hours: '24/7' },
  },
  {
    osm_id: 'node:delhi_cp',
    name: 'Connaught Place',
    category: 'place',
    lat: 28.6315,
    lon: 77.2167,
    tags: { place: 'suburb', name: 'Connaught Place', 'addr:city': 'New Delhi' },
  },
  {
    osm_id: 'node:delhi_india_gate',
    name: 'India Gate',
    category: 'landmark',
    lat: 28.6129,
    lon: 77.2295,
    tags: { tourism: 'monument', name: 'India Gate', 'addr:city': 'New Delhi' },
  },
  {
    osm_id: 'node:blr_mg_road',
    name: 'MG Road Bengaluru',
    category: 'place',
    lat: 12.9716,
    lon: 77.5946,
    tags: { place: 'suburb', name: 'MG Road Bengaluru', 'addr:city': 'Bengaluru' },
  },
  {
    osm_id: 'node:blr_indiranagar',
    name: 'Indiranagar',
    category: 'place',
    lat: 12.9784,
    lon: 77.6408,
    tags: { place: 'suburb', name: 'Indiranagar', 'addr:city': 'Bengaluru' },
  },
  {
    osm_id: 'node:blr_koramangala',
    name: 'Koramangala',
    category: 'place',
    lat: 12.9352,
    lon: 77.6245,
    tags: { place: 'suburb', name: 'Koramangala', 'addr:city': 'Bengaluru' },
  },
  {
    osm_id: 'node:hyd_hitec',
    name: 'HITEC City Hyderabad',
    category: 'place',
    lat: 17.4435,
    lon: 78.3772,
    tags: { place: 'suburb', name: 'HITEC City Hyderabad', 'addr:city': 'Hyderabad' },
  },
  {
    osm_id: 'node:pune_kp',
    name: 'Koregaon Park Pune',
    category: 'place',
    lat: 18.5362,
    lon: 73.894,
    tags: { place: 'suburb', name: 'Koregaon Park Pune', 'addr:city': 'Pune' },
  },
  {
    osm_id: 'node:chennai_tnagar',
    name: 'T Nagar Chennai',
    category: 'place',
    lat: 13.0418,
    lon: 80.2341,
    tags: { place: 'suburb', name: 'T Nagar Chennai', 'addr:city': 'Chennai' },
  },
  {
    osm_id: 'node:kolkata_park_st',
    name: 'Park Street Kolkata',
    category: 'place',
    lat: 22.5529,
    lon: 88.3526,
    tags: { place: 'suburb', name: 'Park Street Kolkata', 'addr:city': 'Kolkata' },
  },
];

function normalizeOsmCategory(tags: Record<string, string>): string | null {
  if (tags.shop === 'supermarket' || tags.shop === 'convenience' || tags.shop === 'greengrocer') {
    return 'supermarket';
  }
  if (
    tags.amenity === 'pharmacy' ||
    tags.healthcare === 'pharmacy' ||
    tags.shop === 'chemist'
  ) {
    return 'pharmacy';
  }
  if (tags.amenity === 'fuel' || tags.amenity === 'charging_station') return 'fuel';
  if (tags.amenity === 'hospital' || tags.amenity === 'clinic' || tags.amenity === 'doctors') {
    return 'hospital';
  }
  if (tags.amenity === 'cafe' || tags.amenity === 'restaurant' || tags.amenity === 'fast_food') {
    return 'cafe';
  }
  if (tags.amenity === 'bank' || tags.amenity === 'atm') return 'bank';
  if (tags.amenity === 'parking') return 'parking';
  if (tags.amenity === 'school' || tags.amenity === 'college' || tags.amenity === 'university') {
    return 'school';
  }
  if (tags.amenity === 'place_of_worship') return 'landmark';
  if (tags.shop === 'florist') return 'florist';
  if (tags.shop === 'bakery') return 'bakery';
  if (tags.shop === 'mall' || tags.shop === 'department_store') return 'mall';
  if (tags.shop) return 'shop';
  if (tags.railway === 'station' || tags.public_transport === 'station') return 'station';
  if (tags.place) return 'place';
  if (tags.tourism) return 'landmark';
  if (tags.leisure === 'park') return 'park';
  if (tags.office) return 'office';
  return null;
}

/**
 * Inserts or updates POIs directly into locationd's SQLite WAL `osm_pois` table
 * using bit-exact H3 Res 9 and Res 10 signed 64-bit integer keys.
 */
export function upsertPoisIntoLocationDb(dbPath: string, pois: MapPoi[]): number {
  if (pois.length === 0) return 0;
  const db = new DatabaseSync(dbPath);
  try {
    db.exec('PRAGMA busy_timeout = 5000;');
    const stmt = db.prepare(`
      INSERT INTO osm_pois (osm_id, name, category, raw_tags_json, lat, lon, h3_res9, h3_res10)
      VALUES (?, ?, ?, ?, ?, ?, ?, ?)
      ON CONFLICT(osm_id) DO UPDATE SET
        name = excluded.name,
        category = excluded.category,
        raw_tags_json = excluded.raw_tags_json,
        lat = excluded.lat,
        lon = excluded.lon,
        h3_res9 = excluded.h3_res9,
        h3_res10 = excluded.h3_res10
    `);
    let count = 0;
    db.exec('BEGIN IMMEDIATE;');
    try {
      for (const poi of pois) {
        if (!Number.isFinite(poi.lat) || !Number.isFinite(poi.lon) || !poi.name.trim()) continue;
        const h3_9 = h3HexToSignedI64(latLngToCell(poi.lat, poi.lon, 9));
        const h3_10 = h3HexToSignedI64(latLngToCell(poi.lat, poi.lon, 10));
        stmt.run(
          poi.osm_id,
          poi.name.trim(),
          poi.category,
          JSON.stringify(poi.tags),
          poi.lat,
          poi.lon,
          h3_9,
          h3_10,
        );
        count++;
      }
      db.exec('COMMIT;');
    } catch (err) {
      db.exec('ROLLBACK;');
      throw err;
    }
    return count;
  } finally {
    db.close();
  }
}

export function listPoisFromLocationDb(
  dbPath: string,
  limit = 180,
  near?: { lat: number; lon: number },
): MapPoi[] {
  const db = new DatabaseSync(dbPath);
  try {
    db.exec('PRAGMA busy_timeout = 3000;');
    const sql = near
      ? `SELECT osm_id, name, category, raw_tags_json, lat, lon
         FROM osm_pois
         ORDER BY ((lat - ?) * (lat - ?) + (lon - ?) * (lon - ?)) ASC
         LIMIT ?`
      : `SELECT osm_id, name, category, raw_tags_json, lat, lon FROM osm_pois LIMIT ?`;
    const rows = (
      near
        ? db.prepare(sql).all(near.lat, near.lat, near.lon, near.lon, limit)
        : db.prepare(sql).all(limit)
    ) as Array<{
      osm_id: string;
      name: string;
      category: string;
      raw_tags_json: string;
      lat: number;
      lon: number;
    }>;

    return rows.map((r) => {
      let tags: Record<string, string> = {};
      try {
        tags = JSON.parse(r.raw_tags_json) as Record<string, string>;
      } catch {
        tags = {};
      }
      return {
        osm_id: r.osm_id,
        name: r.name,
        category: r.category,
        lat: r.lat,
        lon: r.lon,
        tags,
      };
    });
  } catch {
    return [];
  } finally {
    db.close();
  }
}

/**
 * Checks whether a place/road/locality exists in local SQLite `osm_pois` or `private_overlay`;
 * if not, resolves it via OpenStreetMap Nominatim (locally biased near `near` first, then all-India)
 * and ingests it into `osm_pois`.
 */
export async function ensureIndiaPlaceInLocationDb(
  dbPath: string,
  placeQuery: string,
  near?: { lat: number; lon: number },
): Promise<boolean> {
  const trimmed = placeQuery.trim();
  if (!trimmed || /^-?\d+(\.\d+)?\s*,\s*-?\d+(\.\d+)?$/.test(trimmed)) {
    return false;
  }

  const db = new DatabaseSync(dbPath);
  try {
    db.exec('PRAGMA busy_timeout = 3000;');
    const exactOverlay = db
      .prepare('SELECT 1 FROM private_overlay WHERE lower(target_label) = lower(?) LIMIT 1')
      .get(trimmed);
    if (exactOverlay) return true;

    const exactPoi = near
      ? db
          .prepare(
            `SELECT 1 FROM osm_pois
             WHERE lower(name) LIKE lower(?)
               AND abs(lat - ?) < 0.6 AND abs(lon - ?) < 0.6
             LIMIT 1`,
          )
          .get(`%${trimmed}%`, near.lat, near.lon)
      : db
          .prepare('SELECT 1 FROM osm_pois WHERE lower(name) LIKE lower(?) LIMIT 1')
          .get(`%${trimmed}%`);
    if (exactPoi) return true;
  } catch {
    // Continue to Nominatim lookup.
  } finally {
    db.close();
  }

  // Build smart Indian road/locality query variants (e.g. "Ashok Nagar, Road Number 1" -> "Ashok Nagar Road No. 1", "Ashok Nagar").
  const variants: string[] = [trimmed];
  const noNormalized = trimmed
    .replace(/\broad\s+number\s*(\d+)/gi, 'Road No. $1')
    .replace(/\bnumber\s*(\d+)/gi, 'No. $1')
    .replace(/,\s*/g, ' ')
    .trim();
  if (noNormalized.toLowerCase() !== trimmed.toLowerCase()) {
    variants.push(noNormalized);
  }
  const noCompact = trimmed
    .replace(/\broad\s+number\s*(\d+)/gi, 'Road No $1')
    .replace(/,\s*/g, ' ')
    .trim();
  if (!variants.some((v) => v.toLowerCase() === noCompact.toLowerCase())) {
    variants.push(noCompact);
  }
  if (trimmed.includes(',')) {
    const firstPart = trimmed.split(',')[0].trim();
    if (firstPart.length >= 3 && !variants.some((v) => v.toLowerCase() === firstPart.toLowerCase())) {
      variants.push(firstPart);
    }
  }

  type NominatimHit = {
    osm_type?: string;
    osm_id?: number;
    name?: string;
    display_name?: string;
    lat?: string;
    lon?: string;
    type?: string;
    category?: string;
  };

  const queryNominatim = async (q: string, boundedNear?: { lat: number; lon: number }): Promise<NominatimHit[]> => {
    try {
      const deg = 0.35; // ~38 km local search box around current pin
      const boxParam = boundedNear
        ? `&bounded=1&viewbox=${(boundedNear.lon - deg).toFixed(4)},${(boundedNear.lat + deg).toFixed(4)},${(boundedNear.lon + deg).toFixed(4)},${(boundedNear.lat - deg).toFixed(4)}`
        : '';
      const url = `https://nominatim.openstreetmap.org/search?format=jsonv2&countrycodes=in${boxParam}&limit=3&q=${encodeURIComponent(
        q,
      )}`;
      const res = await fetch(url, {
        headers: { 'User-Agent': 'saiy-location-workbench/0.1 (all-india)' },
        signal: AbortSignal.timeout(4000),
      });
      if (!res.ok) return [];
      const rows = (await res.json()) as NominatimHit[];
      return Array.isArray(rows) ? rows : [];
    } catch {
      return [];
    }
  };

  let results: NominatimHit[] = [];
  // 1. Try local bounded search near current pin first across variants so "Ashok Nagar" resolves in Ranchi, not Delhi.
  if (near) {
    for (const v of variants) {
      results = await queryNominatim(v, near);
      if (results.length > 0) break;
    }
  }
  // 2. Fall back to unbounded all-India search if nothing matched locally.
  if (results.length === 0) {
    for (const v of variants.slice(0, 2)) {
      results = await queryNominatim(v);
      if (results.length > 0) break;
    }
  }

  if (results.length === 0) return false;

  const toInsert: MapPoi[] = [];
  for (const item of results) {
    const lat = Number(item.lat);
    const lon = Number(item.lon);
    if (!Number.isFinite(lat) || !Number.isFinite(lon)) continue;
    const bestName =
      item.name?.trim() || item.display_name?.split(',')[0]?.trim() || trimmed;
    toInsert.push({
      osm_id: `nominatim:${item.osm_type ?? 'node'}:${item.osm_id ?? Date.now()}`,
      name: trimmed.toLowerCase() === bestName.toLowerCase() ? bestName : `${trimmed} (${bestName})`,
      category: item.category === 'amenity' ? item.type || 'landmark' : 'place',
      lat,
      lon,
      tags: {
        name: bestName,
        query_hint: trimmed,
        display_name: item.display_name || bestName,
        source: 'nominatim_in',
      },
    });
  }

  if (toInsert.length > 0) {
    upsertPoisIntoLocationDb(dbPath, toInsert);
    return true;
  }
  return false;
}

function extractRoadNumber(raw: string): string | null {
  const m = raw.match(/\b(?:road\s+number|road\s+no\.?|number|no\.?|lane|sector|cross)\s*(\d+)\b/i);
  if (m) return m[1];
  const trailing = raw.trim().match(/\b(\d{1,3})$/);
  return trailing ? trailing[1] : null;
}

function sampleLineStringViaPoints(coordsLonLat: [number, number][]): [number, number][] {
  if (coordsLonLat.length === 0) return [];
  const ptsLatLon: [number, number][] = coordsLonLat
    .filter((c) => Array.isArray(c) && Number.isFinite(c[0]) && Number.isFinite(c[1]))
    .map((c) => [c[1], c[0]]);
  if (ptsLatLon.length <= 2) return ptsLatLon;

  // Compute cumulative arc length along the road polyline.
  const cum: number[] = [0];
  let total = 0;
  for (let i = 1; i < ptsLatLon.length; i++) {
    const dLat = (ptsLatLon[i][0] - ptsLatLon[i - 1][0]) * 111_320;
    const dLon =
      (ptsLatLon[i][1] - ptsLatLon[i - 1][1]) *
      111_320 *
      Math.max(0.2, Math.cos((ptsLatLon[i][0] * Math.PI) / 180));
    total += Math.hypot(dLat, dLon);
    cum.push(total);
  }
  if (total < 15) {
    return [ptsLatLon[Math.floor(ptsLatLon.length / 2)]];
  }

  const sampleAtFraction = (frac: number): [number, number] => {
    const target = total * frac;
    for (let i = 1; i < cum.length; i++) {
      if (cum[i] >= target) {
        const segLen = Math.max(1e-6, cum[i] - cum[i - 1]);
        const t = Math.min(1, Math.max(0, (target - cum[i - 1]) / segLen));
        return [
          Number((ptsLatLon[i - 1][0] + t * (ptsLatLon[i][0] - ptsLatLon[i - 1][0])).toFixed(6)),
          Number((ptsLatLon[i - 1][1] + t * (ptsLatLon[i][1] - ptsLatLon[i - 1][1])).toFixed(6)),
        ];
      }
    }
    return ptsLatLon[ptsLatLon.length - 1];
  };

  // Sample 2 interior points (20%, 80%) on short streets (< 300 m) or 3 interior points (20%, 50%, 80%) on longer roads
  // so the router traverses along the entire road rather than touching only a junction endpoint.
  const fractions = total < 300 ? [0.2, 0.8] : [0.2, 0.5, 0.8];
  return fractions.map(sampleAtFraction);
}

/**
 * Resolves a named road/street/path (e.g. "Ashok Nagar, Road Number 1") to its real OSM `highway`
 * LineString geometry near `near`, enforcing strict road-number matching so "Road Number 1"
 * never silently resolves to "Road No. 2" or a neighboring arterial.
 */
export async function ensureIndiaRoadInLocationDb(
  dbPath: string,
  roadQuery: string,
  near?: { lat: number; lon: number },
): Promise<boolean> {
  const trimmed = roadQuery.trim();
  if (!trimmed) return false;

  const requestedNum = extractRoadNumber(trimmed);
  const variants: string[] = [];
  const addVariant = (v: string) => {
    const clean = v.replace(/\s+/g, ' ').trim();
    if (clean && !variants.some((x) => x.toLowerCase() === clean.toLowerCase())) {
      variants.push(clean);
    }
  };

  // Prioritize Indian OSM naming conventions first ("Ashok Nagar Road No. 1", "Ashok Nagar Road No 1").
  addVariant(
    trimmed
      .replace(/\broad\s+number\s*(\d+)/gi, 'Road No. $1')
      .replace(/\bnumber\s*(\d+)/gi, 'No. $1')
      .replace(/,\s*/g, ' '),
  );
  addVariant(
    trimmed
      .replace(/\broad\s+number\s*(\d+)/gi, 'Road No $1')
      .replace(/\bnumber\s*(\d+)/gi, 'No $1')
      .replace(/,\s*/g, ' '),
  );
  if (trimmed.includes(',')) {
    const parts = trimmed.split(',').map((p) => p.trim()).filter(Boolean);
    if (parts.length >= 2) {
      addVariant(
        `${parts[1].replace(/\broad\s+number\s*(\d+)/gi, 'Road No. $1')} ${parts[0]}`,
      );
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
      const url = `https://nominatim.openstreetmap.org/search?format=jsonv2&countrycodes=in&polygon_geojson=1${box}&limit=6&q=${encodeURIComponent(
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
  const seenOsm = new Set<string>();
  const collectFrom = (hits: NominatimGeoHit[]) => {
    for (const h of hits) {
      const key = `${h.osm_type ?? 'way'}:${h.osm_id ?? `${h.lat}_${h.lon}`}`;
      if (!seenOsm.has(key)) {
        seenOsm.add(key);
        collected.push(h);
      }
    }
  };

  // 1. Local bounded search near current pin first.
  if (near) {
    for (const v of variants) {
      const hits = await fetchHits(v, near);
      collectFrom(hits);
      // Stop early once we have a genuine highway hit matching the requested road number.
      const hasExactHighway = collected.some((h) => {
        if (h.category !== 'highway') return false;
        if (!requestedNum) return true;
        return extractRoadNumber(h.name || h.display_name || '') === requestedNum;
      });
      if (hasExactHighway) break;
    }
  }
  // 2. Fallback to unbounded India search if nothing found locally.
  if (collected.length === 0) {
    for (const v of variants.slice(0, 2)) {
      collectFrom(await fetchHits(v));
      if (collected.length > 0) break;
    }
  }

  // Score hits: strictly prefer actual `highway` ways and exact road-number matches; reject mismatched road numbers!
  const scored: Array<{ score: number; hit: NominatimGeoHit }> = [];
  for (const h of collected) {
    const name = h.name?.trim() || h.display_name?.split(',')[0]?.trim() || '';
    const hitNum = extractRoadNumber(name);
    if (requestedNum && hitNum && hitNum !== requestedNum) {
      continue; // Never substitute Road No. 2 for Road Number 1!
    }
    let score = 0;
    if (h.category === 'highway') score += 100;
    if (h.geojson?.type === 'LineString' || h.geojson?.type === 'MultiLineString') score += 50;
    if (requestedNum && hitNum === requestedNum) score += 80;
    scored.push({ score, hit: h });
  }
  scored.sort((a, b) => b.score - a.score);

  const toInsert: MapPoi[] = [];
  for (const { hit } of scored.slice(0, 3)) {
    const lat = Number(hit.lat);
    const lon = Number(hit.lon);
    if (!Number.isFinite(lat) || !Number.isFinite(lon)) continue;
    const roadName = hit.name?.trim() || hit.display_name?.split(',')[0]?.trim() || trimmed;

    let rawLine: [number, number][] = [];
    if (hit.geojson?.type === 'LineString' && Array.isArray(hit.geojson.coordinates)) {
      rawLine = hit.geojson.coordinates as [number, number][];
    } else if (
      hit.geojson?.type === 'MultiLineString' &&
      Array.isArray(hit.geojson.coordinates) &&
      Array.isArray(hit.geojson.coordinates[0])
    ) {
      // Pick longest line segment of MultiLineString
      const segs = hit.geojson.coordinates as [number, number][][];
      rawLine = segs.reduce((best, cur) => (cur.length > best.length ? cur : best), segs[0]);
    }

    const viaPoints = sampleLineStringViaPoints(rawLine);
    const midPt = viaPoints.length > 0 ? viaPoints[Math.floor(viaPoints.length / 2)] : [lat, lon];

    toInsert.push({
      osm_id: `road:${hit.osm_type ?? 'way'}:${hit.osm_id ?? Date.now()}`,
      name: roadName,
      category: 'road',
      lat: midPt[0],
      lon: midPt[1],
      tags: {
        highway: hit.type || 'road',
        via_road: 'true',
        name: roadName,
        query_hint: trimmed.toLowerCase(),
        display_name: hit.display_name || roadName,
        // Store oriented polyline shaping points directly in raw_tags_json (parsed as JSON array by Rust executor).
        via_points: viaPoints as unknown as string,
      },
    });
  }

  if (toInsert.length > 0) {
    upsertPoisIntoLocationDb(dbPath, toInsert);
    return true;
  }
  return false;
}

async function fetchOsmV06Box(
  lat: number,
  lon: number,
  halfDeg: number,
): Promise<{ pois: MapPoi[]; buildings: BuildingFootprint[] } | null> {
  const dLat = halfDeg;
  const dLon = halfDeg / Math.max(0.25, Math.cos((lat * Math.PI) / 180));
  const bbox = `${(lon - dLon).toFixed(5)},${(lat - dLat).toFixed(5)},${(lon + dLon).toFixed(5)},${(lat + dLat).toFixed(5)}`;
  const mapUrl = `https://api.openstreetmap.org/api/0.6/map.json?bbox=${bbox}`;

  const res = await fetch(mapUrl, {
    headers: { 'User-Agent': 'saiy-location-workbench/0.1 (all-india)' },
    signal: AbortSignal.timeout(8000),
  });
  if (!res.ok) return null;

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

  const pois: MapPoi[] = [];
  const buildings: BuildingFootprint[] = [];
  const nodeCoords = new Map<number, [number, number]>();

  for (const el of data.elements ?? []) {
    if (el.type === 'node' && typeof el.lat === 'number' && typeof el.lon === 'number') {
      nodeCoords.set(el.id, [el.lat, el.lon]);
      const tags = el.tags ?? {};
      if (tags.name) {
        const category = normalizeOsmCategory(tags) ?? 'landmark';
        pois.push({
          osm_id: `node:${el.id}`,
          name: tags.name,
          category,
          lat: el.lat,
          lon: el.lon,
          tags,
        });
      }
    }
  }

  for (const el of data.elements ?? []) {
    if (el.type !== 'way' || !Array.isArray(el.nodes) || el.nodes.length < 3) continue;
    const tags = el.tags ?? {};
    const coords: [number, number][] = [];
    for (const nid of el.nodes) {
      const c = nodeCoords.get(nid);
      if (c) coords.push(c);
    }
    if (coords.length < 3) continue;

    if (tags.building) {
      const address = [tags['addr:housenumber'], tags['addr:street'], tags['addr:city']]
        .filter(Boolean)
        .join(', ');
      buildings.push({
        osm_id: `way:${el.id}`,
        name: tags.name || (tags.building === 'yes' ? 'Building' : tags.building),
        buildingType: tags.building,
        levels: tags['building:levels'],
        address: address || undefined,
        coordinates: coords,
      });
    }

    if (tags.name && (tags.building || tags.amenity || tags.shop || tags.leisure || tags.tourism)) {
      const category = normalizeOsmCategory(tags) ?? 'landmark';
      const avgLat = coords.reduce((acc, c) => acc + c[0], 0) / coords.length;
      const avgLon = coords.reduce((acc, c) => acc + c[1], 0) / coords.length;
      pois.push({
        osm_id: `way:${el.id}`,
        name: tags.name,
        category,
        lat: avgLat,
        lon: avgLon,
        tags,
      });
    }
  }

  return { pois, buildings };
}

async function fetchRegionalNominatimPois(lat: number, lon: number): Promise<MapPoi[]> {
  // ~15 km bounded box around pin so rural/campus/tier-2 areas get real nearby pharmacies, hospitals, fuel, supermarkets, cafes.
  const box = 0.14;
  const viewbox = `${(lon - box).toFixed(4)},${(lat + box).toFixed(4)},${(lon + box).toFixed(4)},${(lat - box).toFixed(4)}`;
  const queries: Array<{ q: string; category: string }> = [
    { q: 'pharmacy', category: 'pharmacy' },
    { q: 'hospital', category: 'hospital' },
    { q: 'supermarket', category: 'supermarket' },
    { q: 'fuel', category: 'fuel' },
    { q: 'cafe', category: 'cafe' },
  ];

  const settled = await Promise.allSettled(
    queries.map(async ({ q, category }) => {
      const url = `https://nominatim.openstreetmap.org/search?format=jsonv2&bounded=1&viewbox=${viewbox}&limit=4&q=${encodeURIComponent(
        q,
      )}`;
      const res = await fetch(url, {
        headers: { 'User-Agent': 'saiy-location-workbench/0.1 (all-india)' },
        signal: AbortSignal.timeout(4500),
      });
      if (!res.ok) return [] as MapPoi[];
      const rows = (await res.json()) as Array<{
        osm_type?: string;
        osm_id?: number;
        name?: string;
        display_name?: string;
        lat?: string;
        lon?: string;
      }>;
      const out: MapPoi[] = [];
      for (const item of rows) {
        const plat = Number(item.lat);
        const plon = Number(item.lon);
        const name = item.name?.trim() || item.display_name?.split(',')[0]?.trim();
        if (!Number.isFinite(plat) || !Number.isFinite(plon) || !name) continue;
        out.push({
          osm_id: `nom:${category}:${item.osm_id ?? `${plat.toFixed(4)}_${plon.toFixed(4)}`}`,
          name,
          category,
          lat: plat,
          lon: plon,
          tags: {
            name,
            display_name: item.display_name || name,
            source: 'nominatim_regional',
          },
        });
      }
      return out;
    }),
  );

  const merged: MapPoi[] = [];
  for (const r of settled) {
    if (r.status === 'fulfilled') merged.push(...r.value);
  }
  return merged;
}

/**
 * Fetches live OpenStreetMap 2D building footprints and nearby POIs around ANY coordinate in India.
 * Automatically widens from ~260m (dense urban) to ~1.4km (campus/semi-urban/rural) when sparse,
 * and enriches rural/tier-2 areas with regional (~15km) Nominatim pharmacies, hospitals, fuel,
 * supermarkets, and cafes directly inside `locationd`'s local SQLite H3 DB.
 */
export async function syncLiveOsmAroundPoint(
  dbPath: string,
  lat: number,
  lon: number,
): Promise<OsmSyncResult> {
  const reverseUrl = `https://nominatim.openstreetmap.org/reverse?format=jsonv2&lat=${lat}&lon=${lon}`;

  const [smallBoxRes, reverseRes] = await Promise.allSettled([
    fetchOsmV06Box(lat, lon, 0.0024),
    fetch(reverseUrl, {
      headers: { 'User-Agent': 'saiy-location-workbench/0.1 (all-india)' },
      signal: AbortSignal.timeout(4500),
    }),
  ]);

  const pois: MapPoi[] = [];
  let buildings: BuildingFootprint[] = [];
  let reverseLocality = '';
  let liveOk = false;

  if (reverseRes.status === 'fulfilled' && reverseRes.value.ok) {
    try {
      const rev = (await reverseRes.value.json()) as {
        display_name?: string;
        address?: Record<string, string>;
      };
      const addr = rev.address ?? {};
      const locality =
        addr.suburb ||
        addr.neighbourhood ||
        addr.village ||
        addr.town ||
        addr.city_district ||
        addr.city ||
        '';
      const city = addr.city || addr.state_district || addr.state || '';
      reverseLocality = [locality, city].filter(Boolean).join(', ');
      if (locality) {
        pois.push({
          osm_id: `place:rev:${lat.toFixed(4)}_${lon.toFixed(4)}`,
          name: locality,
          category: 'place',
          lat,
          lon,
          tags: {
            place: 'suburb',
            name: locality,
            city,
            display_name: rev.display_name || reverseLocality,
          },
        });
      }
    } catch {
      // Ignore reverse geocode parse errors.
    }
  }

  if (smallBoxRes.status === 'fulfilled' && smallBoxRes.value) {
    liveOk = true;
    pois.push(...smallBoxRes.value.pois);
    buildings = smallBoxRes.value.buildings;
  }

  // If dense-urban 260m box is sparse (e.g. campus, highway, town outskirts, rural India),
  // automatically widen OSM v0.6 box to ~1.4km AND pull ~15km regional POIs in parallel.
  if (buildings.length < 8 || pois.length < 10) {
    const [wideBoxRes, regionalRes] = await Promise.allSettled([
      buildings.length < 8 ? fetchOsmV06Box(lat, lon, 0.012) : Promise.resolve(null),
      pois.length < 10 ? fetchRegionalNominatimPois(lat, lon) : Promise.resolve([]),
    ]);

    if (wideBoxRes.status === 'fulfilled' && wideBoxRes.value) {
      liveOk = true;
      pois.push(...wideBoxRes.value.pois);
      if (wideBoxRes.value.buildings.length > buildings.length) {
        buildings = wideBoxRes.value.buildings;
      }
    }
    if (regionalRes.status === 'fulfilled' && regionalRes.value.length > 0) {
      liveOk = true;
      pois.push(...regionalRes.value);
    }
  }

  if (liveOk) {
    const ingested = upsertPoisIntoLocationDb(dbPath, pois);
    const areaText = reverseLocality ? ` near ${reverseLocality}` : '';
    return {
      source: 'osm_v06_live',
      center: { lat, lon },
      poisIngested: ingested,
      pois: listPoisFromLocationDb(dbPath, 160, { lat, lon }),
      buildings: buildings.slice(0, 180),
      note: `Live OSM${areaText}: ${ingested} POIs ingested into SQLite + ${Math.min(buildings.length, 180)} 2D building footprints.`,
    };
  }

  const ingested = upsertPoisIntoLocationDb(dbPath, [...DEFAULT_INDIA_POIS, ...pois]);
  return {
    source: 'seed_fallback',
    center: { lat, lon },
    poisIngested: ingested,
    pois: listPoisFromLocationDb(dbPath, 160, { lat, lon }),
    buildings: [],
    note: `OSM API temporarily unavailable; using ${ingested} local SQLite India POIs + live 2D OSM map tiles.`,
  };
}

/**
 * Fast parallel (~0.6-1.0s) live OpenStreetMap query hydrator across 60 km and 180 km bands
 * around `(lat, lon)` for free-text or category searches (e.g. "biryani houses", "hospital",
 * "petrol pump"). Upserts all discovered places straight into `locationd`'s SQLite WAL DB
 * so `location.sock`'s progressive 60 km -> 150 km -> 250 km search finds real matches instantly.
 */
export async function hydrateIndiaQueryPois(
  dbPath: string,
  lat: number,
  lon: number,
  query?: string,
  category?: string,
): Promise<number> {
  const rawTerms: string[] = [];
  const pushWithSynonyms = (raw: string) => {
    const clean = raw.trim();
    if (!clean) return;
    const lc = clean.toLowerCase();
    if (lc === 'flowers' || lc === 'flower' || lc === 'florist' || lc === 'florists' || lc === 'flower_shop') {
      rawTerms.push('flower shop', 'florist');
      return;
    }
    if (lc === 'medicines' || lc === 'medicine' || lc === 'medical' || lc === 'pharmacy' || lc === 'chemist') {
      rawTerms.push('pharmacy', 'medical store');
      return;
    }
    if (lc === 'petrol' || lc === 'fuel' || lc === 'gas' || lc === 'petrol_pump') {
      rawTerms.push('petrol pump', 'fuel');
      return;
    }
    rawTerms.push(clean);
    const core = lc
      .split(/[^a-z0-9]+/)
      .filter(
        (t) =>
          t.length >= 3 &&
          !['house', 'houses', 'shop', 'shops', 'near', 'nearby', 'place', 'places', 'find', 'best'].includes(t),
      );
    if (core.length > 0 && core.join(' ') !== lc) {
      rawTerms.push(core.join(' '));
    }
  };

  if (query && query.trim()) {
    pushWithSynonyms(query);
  } else if (category && category.trim()) {
    pushWithSynonyms(category.split(',')[0]);
  }

  const terms = Array.from(new Set(rawTerms)).slice(0, 2);
  if (terms.length === 0) return 0;

  // Fire 60 km (~0.55 deg) and 180 km (~1.65 deg) bounded searches in parallel for speed!
  const bands: Array<{ label: string; deg: number }> = [
    { label: '60km', deg: 0.55 },
    { label: '180km', deg: 1.65 },
  ];

  const tasks: Array<Promise<MapPoi[]>> = [];
  for (const term of terms) {
    for (const band of bands) {
      const vb = `${(lon - band.deg).toFixed(4)},${(lat + band.deg).toFixed(4)},${(lon + band.deg).toFixed(4)},${(lat - band.deg).toFixed(4)}`;
      const url = `https://nominatim.openstreetmap.org/search?format=jsonv2&countrycodes=in&bounded=1&viewbox=${vb}&limit=8&q=${encodeURIComponent(
        term,
      )}`;
      tasks.push(
        fetch(url, {
          headers: { 'User-Agent': 'saiy-location-workbench/0.1 (all-india)' },
          signal: AbortSignal.timeout(3500),
        })
          .then(async (res) => {
            if (!res.ok) return [] as MapPoi[];
            const rows = (await res.json()) as Array<{
              osm_type?: string;
              osm_id?: number;
              name?: string;
              display_name?: string;
              lat?: string;
              lon?: string;
              type?: string;
              category?: string;
            }>;
            const out: MapPoi[] = [];
            for (const item of rows) {
              const plat = Number(item.lat);
              const plon = Number(item.lon);
              const name = item.name?.trim() || item.display_name?.split(',')[0]?.trim();
              if (!Number.isFinite(plat) || !Number.isFinite(plon) || !name) continue;
              const inferredCat =
                category?.split(',')[0]?.trim().toLowerCase() ||
                (item.type === 'restaurant' || item.type === 'fast_food' || item.type === 'cafe'
                  ? 'cafe'
                  : item.type || 'landmark');
              out.push({
                osm_id: `nomq:${item.osm_type ?? 'node'}:${item.osm_id ?? `${plat.toFixed(4)}_${plon.toFixed(4)}`}`,
                name,
                category: inferredCat,
                lat: plat,
                lon: plon,
                tags: {
                  name,
                  query_hint: term,
                  display_name: item.display_name || name,
                  source: `nominatim_${band.label}`,
                },
              });
            }
            return out;
          })
          .catch(() => [] as MapPoi[]),
      );
    }
  }

  const settled = await Promise.allSettled(tasks);
  const allPois: MapPoi[] = [];
  for (const r of settled) {
    if (r.status === 'fulfilled') allPois.push(...r.value);
  }
  return upsertPoisIntoLocationDb(dbPath, allPois);
}

