export interface LatLon {
  lat: number;
  lon: number;
}

/**
 * Decodes a Valhalla precision-6 encoded polyline string into [lat, lon] points.
 */
export function decodePolyline6(encoded: string): LatLon[] {
  if (!encoded) return [];
  const points: LatLon[] = [];
  let index = 0;
  let lat = 0;
  let lon = 0;

  while (index < encoded.length) {
    let result = 0;
    let shift = 0;
    let b: number;
    do {
      if (index >= encoded.length) break;
      b = encoded.charCodeAt(index++) - 63;
      result |= (b & 0x1f) << shift;
      shift += 5;
    } while (b >= 0x20);
    const dlat = (result & 1) !== 0 ? ~(result >> 1) : result >> 1;
    lat += dlat;

    result = 0;
    shift = 0;
    do {
      if (index >= encoded.length) break;
      b = encoded.charCodeAt(index++) - 63;
      result |= (b & 0x1f) << shift;
      shift += 5;
    } while (b >= 0x20);
    const dlon = (result & 1) !== 0 ? ~(result >> 1) : result >> 1;
    lon += dlon;

    points.push({ lat: lat / 1e6, lon: lon / 1e6 });
  }
  return points;
}

/**
 * Encodes an array of [lat, lon] points into Valhalla precision-6 polyline format.
 */
export function encodePolyline6(points: LatLon[]): string {
  let out = '';
  let prevLat = 0;
  let prevLon = 0;

  const encodeValue = (v: number): string => {
    let val = v < 0 ? ~(v << 1) : v << 1;
    let chunkStr = '';
    while (val >= 0x20) {
      chunkStr += String.fromCharCode((0x20 | (val & 0x1f)) + 63);
      val >>= 5;
    }
    chunkStr += String.fromCharCode(val + 63);
    return chunkStr;
  };

  for (const pt of points) {
    const latE6 = Math.round(pt.lat * 1e6);
    const lonE6 = Math.round(pt.lon * 1e6);
    out += encodeValue(latE6 - prevLat);
    out += encodeValue(lonE6 - prevLon);
    prevLat = latE6;
    prevLon = lonE6;
  }
  return out;
}

/**
 * Computes great-circle Haversine distance in meters between two WGS84 coordinates.
 */
export function haversineMeters(a: LatLon, b: LatLon): number {
  const R = 6_371_000;
  const dLat = ((b.lat - a.lat) * Math.PI) / 180;
  const dLon = ((b.lon - a.lon) * Math.PI) / 180;
  const lat1 = (a.lat * Math.PI) / 180;
  const lat2 = (b.lat * Math.PI) / 180;
  const sinLat = Math.sin(dLat / 2);
  const sinLon = Math.sin(dLon / 2);
  const h = sinLat * sinLat + Math.cos(lat1) * Math.cos(lat2) * sinLon * sinLon;
  return 2 * R * Math.atan2(Math.sqrt(h), Math.sqrt(Math.max(0, 1 - h)));
}

/**
 * Computes forward compass bearing in degrees [0, 360) from point a to point b.
 */
export function bearingDegrees(a: LatLon, b: LatLon): number {
  const lat1 = (a.lat * Math.PI) / 180;
  const lat2 = (b.lat * Math.PI) / 180;
  const dLon = ((b.lon - a.lon) * Math.PI) / 180;
  const y = Math.sin(dLon) * Math.cos(lat2);
  const x =
    Math.cos(lat1) * Math.sin(lat2) -
    Math.sin(lat1) * Math.cos(lat2) * Math.cos(dLon);
  return ((Math.atan2(y, x) * 180) / Math.PI + 360) % 360;
}

export interface InterpolatedPosition {
  lat: number;
  lon: number;
  headingDeg: number;
  distanceAlongM: number;
  totalLengthM: number;
  progress: number;
}

/**
 * Samples a point and compass heading at a given distance along a polyline.
 */
export function sampleAlongPolyline(
  points: LatLon[],
  targetDistanceM: number,
): InterpolatedPosition | null {
  if (points.length === 0) return null;
  if (points.length === 1) {
    return {
      lat: points[0].lat,
      lon: points[0].lon,
      headingDeg: 0,
      distanceAlongM: 0,
      totalLengthM: 0,
      progress: 1,
    };
  }

  let totalLengthM = 0;
  const segLengths: number[] = [];
  for (let i = 0; i < points.length - 1; i++) {
    const len = haversineMeters(points[i], points[i + 1]);
    segLengths.push(len);
    totalLengthM += len;
  }

  const clamped = Math.max(0, Math.min(targetDistanceM, totalLengthM));
  let acc = 0;
  for (let i = 0; i < segLengths.length; i++) {
    const segLen = segLengths[i];
    if (acc + segLen >= clamped || i === segLengths.length - 1) {
      const t = segLen > 0.001 ? Math.max(0, Math.min(1, (clamped - acc) / segLen)) : 0;
      const a = points[i];
      const b = points[i + 1];
      return {
        lat: a.lat + (b.lat - a.lat) * t,
        lon: a.lon + (b.lon - a.lon) * t,
        headingDeg: bearingDegrees(a, b),
        distanceAlongM: clamped,
        totalLengthM,
        progress: totalLengthM > 0 ? clamped / totalLengthM : 1,
      };
    }
    acc += segLen;
  }

  const last = points[points.length - 1];
  const prev = points[points.length - 2];
  return {
    lat: last.lat,
    lon: last.lon,
    headingDeg: bearingDegrees(prev, last),
    distanceAlongM: totalLengthM,
    totalLengthM,
    progress: 1,
  };
}

export interface AdvancedTestPrompt {
  id: string;
  group: 'ranchi_stress' | 'core_spatial';
  category: string;
  label: string;
  prompt: string;
  whyBeyondGoogleMaps: string;
  recommendedPin?: { lat: number; lon: number; label: string };
}

export const RANCHI_ANCHOR_PIN = {
  lat: 23.3463,
  lon: 85.2841,
  label: 'Ranchi · Pundag / Argora',
};

/**
 * Curated prompts exercising capabilities that standard Google Maps does not represent natively.
 */
export const ADVANCED_SPATIAL_PROMPTS: AdvancedTestPrompt[] = [
  {
    id: 'ranchi-chain-abbrev-avoid',
    group: 'ranchi_stress',
    category: 'Chained Paths + Ephemeral Avoid',
    label: 'Chained Roads + Abbreviation + Strict Road Number + Ephemeral Avoid',
    prompt:
      "Take me to Birsa Munda Airport via Argora Chwk -> Ashok Ngr Rd 1, just don't take Kadru Road today.",
    whyBeyondGoogleMaps:
      'Splits chained paths (->), expands Indian road abbreviations (Chwk, Ngr, Rd 1), enforces strict road-number locking (never substitutes Road No. 2), uses continuous through waypoints, and applies one-shot ephemeral avoid_places without writing to permanent memory.',
    recommendedPin: RANCHI_ANCHOR_PIN,
  },
  {
    id: 'ranchi-before-after-via-stops',
    group: 'ranchi_stress',
    category: 'Partial-Order VRP + Stop Guidance',
    label: 'Relative Stop Ordering (before_via + after_via) + Exact Road Pass-Through',
    prompt:
      "I'm heading to Birsa Munda Airport via Ashok Nagar Road Number 1. Stop at a pharmacy before Argora Chowk, and grab flowers after Ashok Nagar — I have 30 minutes extra.",
    whyBeyondGoogleMaps:
      'Jointly solves partial-order VRP (prereq_masks) across mixed stops and via_roads with prefix/suffix corridor search, pins numbered stops on the map, and fires live approaching/arrived stop alerts during turn-by-turn drive simulation.',
    recommendedPin: RANCHI_ANCHOR_PIN,
  },
  {
    id: 'ranchi-landmark-area-noflyover',
    group: 'ranchi_stress',
    category: 'Landmark Road + Area + No Flyovers',
    label: 'Landmark-Anchored Unnamed Road + Area Pass-Through + No Flyovers',
    prompt:
      'Go to Ranchi Railway Station using the road right beside Ashok Nagar Park, cut through the Doranda side, and skip any flyovers.',
    whyBeyondGoogleMaps:
      'Resolves relative spatial prepositions ("road right beside Ashok Nagar Park") to adjacent osm_roads geometry, threads smoothly through neighborhood via_areas (Doranda) on arterials, and penalizes bridge/flyover edges via route_prefs: ["no_flyovers"].',
    recommendedPin: RANCHI_ANCHOR_PIN,
  },
  {
    id: 'ranchi-ring-road-comfort',
    group: 'ranchi_stress',
    category: 'Corridor Segment + Comfort Prefs',
    label: 'Long Highway / Ring Road + Comfort & Safety Preferences',
    prompt:
      'Take me to Birsa Munda Airport via Ranchi Ring Road — stick to wide main roads with the fewest turns, no narrow lanes.',
    whyBeyondGoogleMaps:
      'Selects the corridor-closest multi-segment span of Ranchi Ring Road from osm_roads instead of a random midpoint, and applies main_roads + fewer_turns router costing and fewest-maneuver alternate scoring.',
    recommendedPin: RANCHI_ANCHOR_PIN,
  },
  {
    id: 'ranchi-night-safety-multi-avoid',
    group: 'ranchi_stress',
    category: 'Night Safety + Multi-Avoid + Anchor',
    label: 'Night Safety + Multi-Place Ephemeral Avoidance + Nearby Stop Anchor',
    prompt:
      "I'm riding a two-wheeler at night to Ranchi Railway Station — avoid Main Road and Kantatoli Chowk, stick to well-lit main roads, and stop at an ATM near Hinoo.",
    whyBeyondGoogleMaps:
      'Combines multi-entry ephemeral road/chowk avoidance polygons, lit_only + main_roads night-safety costing, and stops[].near landmark biasing in a single deterministic execution.',
    recommendedPin: RANCHI_ANCHOR_PIN,
  },
  {
    id: 'ranchi-distance-loop',
    group: 'ranchi_stress',
    category: 'Calibrated Distance Loop',
    label: 'Target-Distance Round-Trip Loop + Highway Avoidance',
    prompt:
      'Plan a 5 km morning run loop starting and ending right here, avoiding main highways.',
    whyBeyondGoogleMaps:
      'Detects round-trip loop intent, generates a calibrated multi-waypoint running loop with automatic radius retry to match the 5 km target, and avoids main highways.',
    recommendedPin: RANCHI_ANCHOR_PIN,
  },
  {
    id: 'ranchi-roundtrip-ephemeral-boundary',
    group: 'ranchi_stress',
    category: 'Round-Trip VRP + Memory Boundary',
    label: 'Round-Trip Errand Run + Multi-Stop VRP + Persistent vs Ephemeral Memory Boundary',
    prompt:
      'Take me to pick up flowers and medicines and come back here, and avoid Kadru Road for this trip only.',
    whyBeyondGoogleMaps:
      'Plans a round-trip multi-stop errand chain back to origin while strictly separating one-shot per-trip avoidances from persistent personal memory (Memory & Watches stays clean unless you explicitly say "always avoid").',
    recommendedPin: RANCHI_ANCHOR_PIN,
  },
  {
    id: 'errand-chain-order',
    group: 'core_spatial',
    category: 'Constraint VRP',
    label: 'Ordered errand chain + detour cap',
    prompt:
      'Route me by two-wheeler to Bandra West, stop at a pharmacy first and a supermarket last so groceries stay fresh, keeping total detour under 10 minutes.',
    whyBeyondGoogleMaps:
      'Solves precedence-constrained multi-stop VRP (first/last ordering + max detour budget) in one deterministic tool call.',
  },
  {
    id: 'rain-avoid-memory',
    group: 'core_spatial',
    category: 'Personal Spatial Memory',
    label: 'Teach personal rain-flood avoid rule',
    prompt:
      'Remember that Andheri Subway floods during heavy monsoon rain and should be avoided when raining.',
    whyBeyondGoogleMaps:
      'Stores a tagged private overlay rule ("waterlogged_rain") that auto-injects into routing only when live rain >= 10 mm/hr.',
  },
  {
    id: 'corridor-watch',
    group: 'core_spatial',
    category: 'Passive Lookahead Radar',
    label: 'Set passive grocery corridor watch',
    prompt:
      'Set a passive corridor watch for supermarkets within 300 meters of my route so you can proactively ask me when I pass one.',
    whyBeyondGoogleMaps:
      'Decoupled H3 Res 9 lookahead radar detects open shops along your path and fires a single anti-nagging UUIDv5 prompt, auto-withdrawing if you ride past.',
  },
  {
    id: 'clean-air-route',
    group: 'core_spatial',
    category: 'BreathBudget AQI',
    label: 'Cleanest-air two-wheeler route',
    prompt:
      'Plan an AQI-aware two-wheeler route to Bandra West prioritizing cleaner air exposure.',
    whyBeyondGoogleMaps:
      'Scores candidate routes by duration + cumulative PM2.5 inhalation exposure rather than raw travel time alone.',
  },
  {
    id: 'time-space-prism',
    group: 'core_spatial',
    category: 'Time-Space Isochrone',
    label: '15-minute reachable isochrone',
    prompt:
      'What supermarkets or cafes can I reach within a 15-minute time budget from my current location?',
    whyBeyondGoogleMaps:
      'Computes a true Valhalla time-space isochrone polygon, tiles it to H3 Res 9 cells, and intersects local OSM POIs.',
  },
  {
    id: 'arrive-by-history',
    group: 'core_spatial',
    category: 'Offline Speed History',
    label: 'Arrive-by departure planning',
    prompt:
      'I need to arrive at Bandra West by 18:30 on my two-wheeler. When should I leave?',
    whyBeyondGoogleMaps:
      'Computes recommended departure time using self-learned EWMA road segment speeds from your own past trips.',
  },
  {
    id: 'nearby-open',
    group: 'core_spatial',
    category: 'Local OSM Search',
    label: 'Nearby pharmacies around dropped pin',
    prompt: 'What pharmacies or cafes are nearby my current location right now?',
    whyBeyondGoogleMaps:
      'Searches local H3-indexed SQLite OSM POIs + Private Overlay notes instantaneously without leaking location queries to cloud ad networks.',
  },
  {
    id: 'ambient-context',
    group: 'core_spatial',
    category: 'Live Spatial Awareness',
    label: 'Live road, speed, turn & stop arrival check',
    prompt:
      'Where am I right now, what is my next turn or scheduled stop, and do I need to slow down?',
    whyBeyondGoogleMaps:
      'Reads live AmbientContext with physics-based speed-adaptive braking distance, wet-road safety margin, next maneuver stage, and upcoming stop arrival countdown.',
  },
];
