import crypto from 'node:crypto';
import fs from 'node:fs';
import http from 'node:http';
import net from 'node:net';
import { DatabaseSync } from 'node:sqlite';
import { latLngToCell } from 'h3-js';
import {
  bearingDegrees,
  decodePolyline6,
  haversineMeters,
  type LatLon,
} from '../ui/lib/polyline';
import { normalizeRoadName, splitViaChain } from './osm_roads_sync';

export interface EmbeddedLocationdConfig {
  dbPath: string;
  locationSockPath: string;
  agentSockPath: string;
  boardSockPath: string;
  httpPort: number;
  bearerToken: string;
  valhallaUrl: string;
}

export type CallerKind = 'admin' | 'owner_typed' | 'guest' | 'unauthorized' | 'unknown';
export type AuthorizationLevel = 'preapproved' | 'review';

export interface ParsedCallContext {
  episode_id: string;
  turn_id: string;
  origin_ref: string;
  caller: CallerKind;
  voice_band: string;
  authorization: AuthorizationLevel;
  tainted: boolean;
}

export interface BrakingEnvelope {
  braking_distance_m: number;
  reaction_distance_m: number;
  prepare_lead_m: number;
  slow_down_lead_m: number;
  turn_now_lead_m: number;
  should_slow_down: boolean;
  braking_margin_tight: boolean;
}

interface RouteManeuver {
  index: number;
  direction: string;
  instruction: string;
  street_name?: string;
  lat: number;
  lon: number;
  begin_shape_index: number;
  end_shape_index: number;
  length_m: number;
  time_s: number;
  recommended_turn_speed_kph?: number;
}

interface SelectedStop {
  order: number;
  osm_id: string;
  name: string;
  category: string;
  lat: number;
  lon: number;
  detour_min: number;
  open_now?: boolean;
  personal_note: string;
}

interface UpcomingTurn {
  maneuver_index: number;
  direction: string;
  instruction: string;
  street_name?: string;
  distance_m: number;
  eta_s: number;
  turn_lat: number;
  turn_lon: number;
  recommended_speed_kph?: number;
  should_slow_down: boolean;
  braking_distance_m: number;
  wet_road_margin: boolean;
  stage: 'prepare' | 'slow_down' | 'turn_now' | 'arrived';
  deceleration_advisory?: string;
  then_direction?: string;
}

interface UpcomingStop {
  order: number;
  name: string;
  category: string;
  distance_m: number;
  eta_s: number;
  lat: number;
  lon: number;
  stage: 'prepare' | 'slow_down' | 'turn_now' | 'arrived';
  total_stops: number;
}

interface AmbientContext {
  motion_state: 'STATIONARY' | 'MOVING_GUIDED' | 'MOVING_FREE_ROAM';
  vehicle: 'two_wheeler' | 'car' | 'walk' | 'run';
  speed_kph: number;
  heading_deg: number;
  lat?: number;
  lon?: number;
  current_road?: string;
  locality?: string;
  nearest_landmark?: string;
  destination_label?: string;
  inferred_destination: boolean;
  eta_min?: number;
  rain_hazard_active: boolean;
  hands_free_recommended: boolean;
  next_turn?: UpcomingTurn;
  next_stop?: UpcomingStop;
  updated_at: number;
}

interface ActiveGuidedRoute {
  tripId: string;
  destinationLabel: string;
  destinationLat: number;
  destinationLon: number;
  vehicle: 'two_wheeler' | 'car' | 'walk' | 'run';
  polyline: LatLon[];
  cumDistM: number[];
  durationMin: number;
  distanceKm: number;
  maneuvers: RouteManeuver[];
  stops: SelectedStop[];
  currentManeuverIdx: number;
  passedStopOrders: Set<number>;
  emittedAlerts: Set<string>;
  activeNavCues: Map<string, number>;
  activeStopCues: Map<string, number>;
}

interface PendingAlertRecord {
  alert_id: string;
  interaction_id: string;
  event: string;
  poi?: {
    osm_id: string;
    name: string;
    category: string;
    lat: number;
    lon: number;
  };
}

const WIRE_VERSION = 1;
const SUPPORTED_VERSIONS = [1, 2];

const SCHEMA_SQL = `
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA foreign_keys = ON;
PRAGMA busy_timeout = 5000;

CREATE TABLE IF NOT EXISTS osm_pois (
    osm_id        TEXT PRIMARY KEY,
    name          TEXT NOT NULL,
    category      TEXT NOT NULL,
    raw_tags_json TEXT NOT NULL,
    lat           REAL NOT NULL,
    lon           REAL NOT NULL,
    h3_res9       INTEGER NOT NULL,
    h3_res10      INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_pois_h3_res9_cat ON osm_pois(h3_res9, category);
CREATE INDEX IF NOT EXISTS idx_pois_h3_res10 ON osm_pois(h3_res10);
CREATE INDEX IF NOT EXISTS idx_pois_name_nocase ON osm_pois(name COLLATE NOCASE);
CREATE INDEX IF NOT EXISTS idx_pois_lat_lon ON osm_pois(lat, lon);

CREATE TABLE IF NOT EXISTS osm_roads (
    way_id        TEXT PRIMARY KEY,
    name          TEXT NOT NULL,
    name_norm     TEXT NOT NULL,
    ref_code      TEXT,
    highway_class TEXT NOT NULL,
    locality      TEXT,
    oneway        INTEGER NOT NULL DEFAULT 0,
    bridge        INTEGER NOT NULL DEFAULT 0,
    surface       TEXT,
    lit           INTEGER,
    min_lat       REAL NOT NULL,
    max_lat       REAL NOT NULL,
    min_lon       REAL NOT NULL,
    max_lon       REAL NOT NULL,
    centroid_lat  REAL NOT NULL,
    centroid_lon  REAL NOT NULL,
    length_m      REAL NOT NULL,
    polyline6     TEXT NOT NULL,
    h3_res9_mid   INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_roads_name_norm ON osm_roads(name_norm);
CREATE INDEX IF NOT EXISTS idx_roads_ref ON osm_roads(ref_code COLLATE NOCASE);
CREATE INDEX IF NOT EXISTS idx_roads_bbox ON osm_roads(min_lat, max_lat, min_lon, max_lon);

CREATE TABLE IF NOT EXISTS private_overlay (
    id            TEXT PRIMARY KEY,
    target_label  TEXT NOT NULL,
    osm_id        TEXT,
    rule_type     TEXT NOT NULL,
    lat           REAL,
    lon           REAL,
    h3_res9       INTEGER,
    polygon_json  TEXT,
    tags_json     TEXT NOT NULL,
    valid_hours   TEXT,
    weight_delta  REAL NOT NULL DEFAULT 0.0,
    note          TEXT NOT NULL DEFAULT '',
    updated_at    INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_overlay_label ON private_overlay(target_label COLLATE NOCASE);

CREATE TABLE IF NOT EXISTS active_watches (
    watch_id        TEXT PRIMARY KEY,
    owner_module    TEXT NOT NULL,
    categories_json TEXT NOT NULL,
    max_detour_m    INTEGER NOT NULL DEFAULT 250,
    expires_at      INTEGER,
    updated_at      INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS geofence_rules (
    rule_id           TEXT PRIMARY KEY,
    target_label      TEXT NOT NULL,
    lat               REAL NOT NULL,
    lon               REAL NOT NULL,
    eta_threshold_min INTEGER NOT NULL,
    min_speed_kph     REAL NOT NULL DEFAULT 10.0,
    webhook_action    TEXT NOT NULL,
    enabled           INTEGER NOT NULL DEFAULT 1,
    last_fired_at     INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS trip_log (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    trip_id       TEXT NOT NULL UNIQUE,
    vehicle       TEXT NOT NULL,
    origin_label  TEXT NOT NULL,
    dest_label    TEXT NOT NULL,
    origin_lat    REAL NOT NULL,
    origin_lon    REAL NOT NULL,
    dest_lat      REAL NOT NULL,
    dest_lon      REAL NOT NULL,
    started_at    INTEGER NOT NULL,
    ended_at      INTEGER NOT NULL,
    duration_s    REAL NOT NULL,
    distance_km   REAL NOT NULL
);
`;

export function buildAgentCard(): Record<string, unknown> {
  return {
    agent_id: 'location',
    contract: 1,
    tools: [
      {
        name: 'execute',
        description:
          'Compute routes, ETAs, nearby POIs, corridor stops, time-space isochrones, trip history, or live snapshot.',
        parameters: {
          type: 'object',
          properties: {
            action: {
              type: 'string',
              enum: [
                'route',
                'eta',
                'search_corridor',
                'search_nearby',
                'snapshot',
                'isochrone',
                'trip_history',
              ],
            },
            vehicle: { type: 'string', enum: ['two_wheeler', 'car', 'walk', 'run'] },
            origin: { type: 'string' },
            destination: { type: 'string' },
            start_guidance: { type: 'boolean' },
            stops: { type: 'array' },
            via_roads: { type: 'array' },
            via_areas: { type: 'array' },
            avoid_places: { type: 'array' },
            route_prefs: { type: 'array' },
            target_distance_km: { type: 'number' },
            category: { type: 'string' },
            query: { type: 'string' },
            radius_m: { type: 'number' },
            limit: { type: 'integer' },
            depart_at: { type: 'string' },
            arrive_by: { type: 'string' },
            history_days: { type: 'integer' },
            avoid_tags: { type: 'array' },
            max_detour_min: { type: 'number' },
            time_budget_min: { type: 'number' },
            aqi_aware: { type: 'boolean' },
            allow_web_lookup: { type: 'boolean' },
          },
          required: ['action'],
        },
        mode: 'call',
        min_risk: 'low',
        context_needs: [],
        task_kind: 'task',
        offered: true,
      },
      {
        name: 'memory',
        description: 'Read or manage saved personal places, avoid rules, or ETA geofences.',
        parameters: {
          type: 'object',
          properties: {
            op: {
              type: 'string',
              enum: ['upsert_note', 'add_avoid_rule', 'set_geofence', 'delete', 'list'],
            },
            target: { type: 'string' },
            rule_type: { type: 'string' },
            osm_id: { type: 'string' },
            lat: { type: 'number' },
            lon: { type: 'number' },
            polygon: { type: 'array' },
            note: { type: 'string' },
            tags: { type: 'array' },
            valid_hours: { type: 'string' },
            weight_delta: { type: 'number' },
            eta_threshold_min: { type: 'integer' },
            min_speed_kph: { type: 'number' },
            webhook_action: { type: 'string' },
          },
          required: ['op'],
        },
        mode: 'call',
        min_risk: 'low',
        context_needs: [],
        task_kind: 'task',
        offered: true,
      },
      {
        name: 'watch',
        description:
          'Set, remove, or list passive corridor POI watches such as supermarket or pharmacy.',
        parameters: {
          type: 'object',
          properties: {
            op: { type: 'string', enum: ['set', 'remove', 'list'] },
            watch_id: { type: 'string' },
            owner_module: { type: 'string' },
            categories: { type: 'array' },
            max_detour_m: { type: 'integer' },
            ttl_s: { type: 'integer' },
          },
          required: ['op'],
        },
        mode: 'call',
        min_risk: 'low',
        context_needs: [],
        task_kind: 'task',
        offered: true,
      },
      {
        name: 'snapshot',
        description:
          'Read current road, locality, landmark, speed, ETA, rain flag, next turn, and hands-free recommendation.',
        parameters: { type: 'object', properties: {}, required: [] },
        mode: 'call',
        min_risk: 'read_only',
        context_needs: [],
        task_kind: 'task',
        offered: true,
      },
      {
        name: 'resolve_alert',
        description:
          'Apply a user outcome (approved, rejected, ignored, expired) to a pending spatial alert.',
        parameters: {
          type: 'object',
          properties: {
            alert_id: { type: 'string' },
            outcome: { type: 'string', enum: ['approved', 'rejected', 'ignored', 'expired'] },
            user_text: { type: 'string' },
          },
          required: ['alert_id', 'outcome'],
        },
        mode: 'call',
        min_risk: 'low',
        context_needs: [],
        task_kind: 'task',
        offered: false,
      },
      {
        name: 'compare_candidates',
        description:
          'Compare two cached route candidates from a previous plan by time, distance, unique roads, and overlap.',
        parameters: {
          type: 'object',
          properties: {
            plan_id: { type: 'string' },
            candidate_a: { type: 'string' },
            candidate_b: { type: 'string' },
          },
          required: ['plan_id', 'candidate_a', 'candidate_b'],
        },
        mode: 'call',
        min_risk: 'read_only',
        context_needs: [],
        task_kind: 'task',
        offered: true,
      },
      {
        name: 'select_candidate',
        description:
          'Select a cached route candidate from a previous plan and optionally start live turn-by-turn guidance.',
        parameters: {
          type: 'object',
          properties: {
            plan_id: { type: 'string' },
            candidate_id: { type: 'string' },
            start_guidance: { type: 'boolean' },
          },
          required: ['plan_id', 'candidate_id'],
        },
        mode: 'call',
        min_risk: 'low',
        context_needs: [],
        task_kind: 'task',
        offered: true,
      },
      {
        name: 'resolve_disambiguation',
        description:
          'Resolve an ambiguous destination or origin prompt by choosing one of the returned option_id candidates.',
        parameters: {
          type: 'object',
          properties: {
            disambiguation_token: { type: 'string' },
            option_id: { type: 'string' },
          },
          required: ['disambiguation_token', 'option_id'],
        },
        mode: 'call',
        min_risk: 'low',
        context_needs: [],
        task_kind: 'task',
        offered: true,
      },
    ],
    claims: [
      { category: 'location.query', tool: 'execute' },
      { category: 'location.memory', tool: 'memory' },
      { category: 'location.watch', tool: 'watch' },
      { category: 'location.snapshot', tool: 'snapshot' },
      { category: 'location.alert_resolve', tool: 'resolve_alert' },
      { category: 'location.plan_compare', tool: 'compare_candidates' },
      { category: 'location.plan_select', tool: 'select_candidate' },
      { category: 'location.disambiguate', tool: 'resolve_disambiguation' },
    ],
    interactions: ['notice', 'question', 'approval'],
  };
}

/**
 * Tightening-only CallContext parser matching Saiy's `CallContext.from_wire` contract.
 */
export function parseCallContext(raw: unknown): ParsedCallContext {
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) {
    return {
      episode_id: '',
      turn_id: '',
      origin_ref: '',
      caller: 'unauthorized',
      voice_band: '',
      authorization: 'review',
      tainted: true,
    };
  }
  const obj = raw as Record<string, unknown>;
  const rawCaller = typeof obj.caller === 'string' ? obj.caller : '';
  const caller: CallerKind =
    rawCaller === 'admin' ||
    rawCaller === 'owner_typed' ||
    rawCaller === 'guest' ||
    rawCaller === 'unauthorized' ||
    rawCaller === 'unknown'
      ? rawCaller
      : 'unauthorized';

  const tainted =
    obj.tainted === undefined ? false : typeof obj.tainted === 'boolean' ? obj.tainted : true;

  const isTrustedOwner = (caller === 'admin' || caller === 'owner_typed') && !tainted;
  const authorization: AuthorizationLevel =
    obj.authorization === 'preapproved' && isTrustedOwner ? 'preapproved' : 'review';

  return {
    episode_id: typeof obj.episode_id === 'string' ? obj.episode_id : '',
    turn_id: typeof obj.turn_id === 'string' ? obj.turn_id : '',
    origin_ref: typeof obj.origin_ref === 'string' ? obj.origin_ref : '',
    caller,
    voice_band: typeof obj.voice_band === 'string' ? obj.voice_band : '',
    authorization,
    tainted,
  };
}

export function allowsPersistentWrites(ctx: ParsedCallContext): boolean {
  return (
    (ctx.caller === 'admin' || ctx.caller === 'owner_typed') &&
    !ctx.tainted &&
    ctx.authorization === 'preapproved'
  );
}

/**
 * Physics-based speed-adaptive braking & cue lead distances matching `crates/location/src/navigation.rs`.
 */
export function computeBrakingEnvelope(
  speedMps: number,
  recommendedTurnSpeedKph: number | undefined,
  distanceToTurnM: number,
  rainHazardActive: boolean,
  vehicle: 'two_wheeler' | 'car' | 'walk' | 'run',
): BrakingEnvelope {
  const v = Math.max(0, speedMps);
  const currentKph = v * 3.6;

  if (vehicle === 'walk' || vehicle === 'run') {
    return {
      braking_distance_m: 0,
      reaction_distance_m: v * 2,
      prepare_lead_m: Math.min(120, Math.max(40, v * 15)),
      slow_down_lead_m: 0,
      turn_now_lead_m: Math.min(35, Math.max(15, v * 4)),
      should_slow_down: false,
      braking_margin_tight: false,
    };
  }

  const baseDecel = vehicle === 'two_wheeler' ? 1.8 : 2.2;
  const effectiveDecel = rainHazardActive ? baseDecel * 0.72 : baseDecel;

  let brakingDistanceM = 0;
  let shouldSlowDown = false;
  if (typeof recommendedTurnSpeedKph === 'number') {
    const vTurn = Math.max(0, recommendedTurnSpeedKph / 3.6);
    brakingDistanceM = Math.max(0, v * v - vTurn * vTurn) / (2 * effectiveDecel);
    shouldSlowDown = currentKph > recommendedTurnSpeedKph + 6;
  }

  const reactionDistanceM = v * 4.5;
  const slowDownLeadM = shouldSlowDown
    ? Math.min(500, Math.max(70, reactionDistanceM + brakingDistanceM + 20))
    : 0;
  const prepareLeadM = Math.min(1200, Math.max(180, v * 15 + brakingDistanceM));
  const turnNowLeadM = Math.min(100, Math.max(30, v * 3.5));
  const brakingMarginTight =
    shouldSlowDown && distanceToTurnM <= Math.max(35, brakingDistanceM + v * 2);

  return {
    braking_distance_m: brakingDistanceM,
    reaction_distance_m: reactionDistanceM,
    prepare_lead_m: prepareLeadM,
    slow_down_lead_m: slowDownLeadM,
    turn_now_lead_m: turnNowLeadM,
    should_slow_down: shouldSlowDown,
    braking_margin_tight: brakingMarginTight,
  };
}

function valhallaTypeToDirection(code: number): string {
  if (code >= 1 && code <= 3) return 'depart';
  if (code >= 4 && code <= 6) return 'arrive';
  if (code === 9 || code === 23) return 'slight_right';
  if (code === 10) return 'right';
  if (code === 11) return 'sharp_right';
  if (code === 12) return 'u_turn_right';
  if (code === 13) return 'u_turn_left';
  if (code === 14) return 'sharp_left';
  if (code === 15) return 'left';
  if (code === 16 || code === 24) return 'slight_left';
  if (code === 17 || code === 18) return 'ramp_right';
  if (code === 19 || code === 20) return 'ramp_left';
  if (code === 21) return 'merge';
  if (code === 26 || code === 27) return 'roundabout';
  return 'straight';
}

function safeTurnSpeedKph(
  direction: string,
  vehicle: 'two_wheeler' | 'car' | 'walk' | 'run',
): number | undefined {
  if (vehicle === 'walk' || vehicle === 'run') return undefined;
  switch (direction) {
    case 'sharp_left':
    case 'sharp_right':
    case 'u_turn_left':
    case 'u_turn_right':
      return 15;
    case 'left':
    case 'right':
    case 'roundabout':
      return 20;
    case 'slight_left':
    case 'slight_right':
    case 'ramp_left':
    case 'ramp_right':
      return 35;
    case 'arrive':
      return 5;
    default:
      return undefined;
  }
}

function normalizeVehicle(raw: unknown): 'two_wheeler' | 'car' | 'walk' | 'run' {
  if (raw === 'car' || raw === 'walk' || raw === 'run' || raw === 'two_wheeler') return raw;
  return 'two_wheeler';
}

function vehicleToValhallaCosting(v: 'two_wheeler' | 'car' | 'walk' | 'run'): string {
  if (v === 'car') return 'auto';
  if (v === 'walk' || v === 'run') return 'pedestrian';
  return 'motorcycle';
}

function h3HexToSignedI64(hex: string): bigint {
  return BigInt.asIntN(64, BigInt(`0x${hex}`));
}

function parseLatLonString(raw: string): LatLon | null {
  const m = raw.trim().match(/^(-?\d+(?:\.\d+)?)\s*,\s*(-?\d+(?:\.\d+)?)$/);
  if (!m) return null;
  const lat = Number(m[1]);
  const lon = Number(m[2]);
  if (!Number.isFinite(lat) || !Number.isFinite(lon) || lat < -90 || lat > 90 || lon < -180 || lon > 180) {
    return null;
  }
  return { lat, lon };
}

function cumulativeDistances(poly: LatLon[]): number[] {
  const cum: number[] = [0];
  let total = 0;
  for (let i = 1; i < poly.length; i++) {
    total += haversineMeters(poly[i - 1], poly[i]);
    cum.push(total);
  }
  return cum;
}

function projectAlongPolyline(
  pt: LatLon,
  poly: LatLon[],
  cum: number[],
): { alongM: number; crossM: number } {
  if (poly.length < 2) return { alongM: 0, crossM: Infinity };
  let bestAlong = 0;
  let bestDist = Infinity;
  const cosLat = Math.max(1e-6, Math.cos((pt.lat * Math.PI) / 180));

  for (let i = 0; i < poly.length - 1; i++) {
    const a = poly[i];
    const b = poly[i + 1];
    const x1 = (a.lon - pt.lon) * 111_320 * cosLat;
    const y1 = (a.lat - pt.lat) * 110_540;
    const x2 = (b.lon - pt.lon) * 111_320 * cosLat;
    const y2 = (b.lat - pt.lat) * 110_540;
    const dx = x2 - x1;
    const dy = y2 - y1;
    const lenSq = dx * dx + dy * dy;
    const t = lenSq > 1e-6 ? Math.max(0, Math.min(1, (-x1 * dx - y1 * dy) / lenSq)) : 0;
    const px = x1 + t * dx;
    const py = y1 + t * dy;
    const crossM = Math.hypot(px, py);
    if (crossM < bestDist) {
      bestDist = crossM;
      const segLen = Math.max(0, cum[i + 1] - cum[i]);
      bestAlong = cum[i] + t * segLen;
    }
  }
  return { alongM: bestAlong, crossM: bestDist };
}

function projectPoint(origin: LatLon, headingDeg: number, distanceM: number): LatLon {
  const rad = (headingDeg * Math.PI) / 180;
  const dLat = (distanceM * Math.cos(rad)) / 111_320;
  const dLon = (distanceM * Math.sin(rad)) / (111_320 * Math.max(0.1, Math.cos((origin.lat * Math.PI) / 180)));
  return { lat: origin.lat + dLat, lon: origin.lon + dLon };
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
    if (tokens[i].length <= 3 && /^\d+$/.test(tokens[i])) return tokens[i];
  }
  return null;
}

function sendUdsLine(sockPath: string, payload: Record<string, unknown>): Promise<void> {
  return new Promise((resolve) => {
    if (!fs.existsSync(sockPath)) {
      resolve();
      return;
    }
    const client = net.createConnection(sockPath);
    const timer = setTimeout(() => {
      client.destroy();
      resolve();
    }, 1500);
    client.on('connect', () => {
      client.write(`${JSON.stringify(payload)}\n`);
    });
    client.on('data', () => {
      clearTimeout(timer);
      client.end();
      resolve();
    });
    client.on('error', () => {
      clearTimeout(timer);
      resolve();
    });
  });
}

function okReply(result: unknown): Record<string, unknown> {
  return { ok: true, v: WIRE_VERSION, result };
}

function errReply(code: string, error: string, retryable = false): Record<string, unknown> {
  return { ok: false, v: WIRE_VERSION, error_code: code, error, retryable };
}

/**
 * Pure-TypeScript Saiy `locationd` daemon fallback used when the compiled Rust binary
 * is unavailable (e.g., Node.js-only runtime containers without Cargo/rustc).
 *
 * Implements real Unix domain sockets (`location.sock`, `agent.sock`, `board.sock`),
 * HTTP telemetry (`POST /v1/telemetry`), SQLite WAL storage, Valhalla/OSRM routing,
 * CallContext write-safety enforcement, and turn-by-turn deceleration physics.
 */
export class EmbeddedLocationDaemon {
  private readonly cfg: EmbeddedLocationdConfig;
  private db: DatabaseSync | null = null;
  private udsServer: net.Server | null = null;
  private httpServer: http.Server | null = null;
  private readonly agentCard = buildAgentCard();
  private readonly idempotencyCache = new Map<string, Record<string, unknown>>();
  private readonly pendingAlerts = new Map<string, PendingAlertRecord>();
  private readonly emittedWatchPois = new Set<string>();

  private activeRoute: ActiveGuidedRoute | null = null;
  private ambient: AmbientContext = {
    motion_state: 'STATIONARY',
    vehicle: 'two_wheeler',
    speed_kph: 0,
    heading_deg: 0,
    inferred_destination: false,
    rain_hazard_active: false,
    hands_free_recommended: false,
    updated_at: Math.floor(Date.now() / 1000),
  };

  constructor(cfg: EmbeddedLocationdConfig) {
    this.cfg = cfg;
  }

  async start(): Promise<void> {
    this.db = new DatabaseSync(this.cfg.dbPath);
    this.db.exec(SCHEMA_SQL);

    await this.startLocationSock();
    await this.startTelemetryHttp();

    // Send Saiy agent_offer discovery handshake to agent.sock
    await sendUdsLine(this.cfg.agentSockPath, {
      op: 'agent_offer',
      agent_id: 'location',
    });
    await this.publishBoard();
  }

  async stop(): Promise<void> {
    if (this.udsServer) {
      await new Promise<void>((resolve) => this.udsServer!.close(() => resolve()));
      this.udsServer = null;
    }
    if (this.httpServer) {
      await new Promise<void>((resolve) => this.httpServer!.close(() => resolve()));
      this.httpServer = null;
    }
    if (fs.existsSync(this.cfg.locationSockPath)) {
      try {
        fs.unlinkSync(this.cfg.locationSockPath);
      } catch {
        // Ignore cleanup errors.
      }
    }
    if (this.db) {
      this.db.close();
      this.db = null;
    }
  }

  private async startLocationSock(): Promise<void> {
    if (fs.existsSync(this.cfg.locationSockPath)) {
      fs.unlinkSync(this.cfg.locationSockPath);
    }

    this.udsServer = net.createServer((socket) => {
      let buf = '';
      socket.on('data', (chunk) => {
        buf += chunk.toString('utf8');
        let idx = buf.indexOf('\n');
        while (idx !== -1) {
          const line = buf.slice(0, idx).trim();
          buf = buf.slice(idx + 1);
          idx = buf.indexOf('\n');
          if (!line) continue;

          void this.handleRawLine(line).then((reply) => {
            if (!socket.destroyed) {
              socket.write(`${JSON.stringify(reply)}\n`);
            }
          });
        }
      });
    });

    await new Promise<void>((resolve) => {
      this.udsServer!.listen(this.cfg.locationSockPath, () => resolve());
    });
    fs.chmodSync(this.cfg.locationSockPath, 0o600);
  }

  private async startTelemetryHttp(): Promise<void> {
    this.httpServer = http.createServer(async (req, res) => {
      res.setHeader('Content-Type', 'application/json');
      const urlPath = (req.url ?? '/').split('?')[0];

      if (req.method === 'GET' && urlPath === '/health') {
        res.writeHead(200);
        res.end(JSON.stringify({ ok: true, engine: 'ts-locationd' }));
        return;
      }

      if (req.method === 'POST' && urlPath === '/v1/telemetry') {
        const auth = req.headers.authorization ?? '';
        if (auth !== `Bearer ${this.cfg.bearerToken}`) {
          res.writeHead(401);
          res.end(JSON.stringify({ ok: false, error: 'unauthorized' }));
          return;
        }
        const chunks: Buffer[] = [];
        for await (const chunk of req) {
          chunks.push(Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk));
        }
        try {
          const fix = JSON.parse(Buffer.concat(chunks).toString('utf8')) as Record<string, unknown>;
          const result = await this.ingestTelemetryFix(fix);
          res.writeHead(200);
          res.end(JSON.stringify(result));
        } catch (err) {
          res.writeHead(400);
          res.end(
            JSON.stringify({
              ok: false,
              error: err instanceof Error ? err.message : String(err),
            }),
          );
        }
        return;
      }

      res.writeHead(404);
      res.end(JSON.stringify({ ok: false, error: 'not found' }));
    });

    await new Promise<void>((resolve) => {
      this.httpServer!.listen(this.cfg.httpPort, '127.0.0.1', () => resolve());
    });
  }

  private async handleRawLine(line: string): Promise<Record<string, unknown>> {
    let req: Record<string, unknown>;
    try {
      const parsed = JSON.parse(line);
      if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
        return errReply('bad_request', 'request must be a JSON object');
      }
      req = parsed as Record<string, unknown>;
    } catch {
      return errReply('bad_request', 'malformed JSON request');
    }

    if (req.v !== undefined && (typeof req.v !== 'number' || !SUPPORTED_VERSIONS.includes(req.v))) {
      return {
        ok: false,
        v: WIRE_VERSION,
        error_code: 'unsupported_version',
        error: `unsupported wire version ${String(req.v)}`,
        retryable: false,
        supported: SUPPORTED_VERSIONS,
      };
    }

    const op = typeof req.op === 'string' ? req.op : '';
    if (op === 'agent.describe') {
      return { ok: true, v: WIRE_VERSION, card: this.agentCard };
    }
    if (op === 'agent.call') {
      return this.handleAgentCall(req);
    }
    return errReply('bad_request', `unsupported op '${op}' on location.sock`);
  }

  private async handleAgentCall(req: Record<string, unknown>): Promise<Record<string, unknown>> {
    const requestId = typeof req.request_id === 'string' ? req.request_id : '';
    if (!requestId || requestId.length > 128) {
      return errReply('bad_request', 'missing or invalid request_id');
    }
    const tool = typeof req.tool === 'string' ? req.tool : '';
    if (!tool) {
      return errReply('bad_request', 'missing string field tool');
    }

    const cached = this.idempotencyCache.get(requestId);
    if (cached) return cached;

    const rawArgs =
      req.args && typeof req.args === 'object' && !Array.isArray(req.args)
        ? (req.args as Record<string, unknown>)
        : tool === 'snapshot'
          ? {}
          : null;
    if (!rawArgs) {
      return errReply('bad_args', "field 'args' must be a JSON object");
    }

    const ctx = parseCallContext(req.context);
    let reply: Record<string, unknown>;

    try {
      switch (tool) {
        case 'execute':
          reply = await this.handleExecute(rawArgs);
          break;
        case 'memory':
          reply = this.handleMemory(rawArgs, ctx);
          break;
        case 'watch':
          reply = this.handleWatch(rawArgs);
          break;
        case 'snapshot':
          reply = okReply({ ...this.ambient });
          break;
        case 'resolve_alert':
          reply = await this.handleResolveAlert(rawArgs);
          break;
        default:
          reply = errReply('unknown_tool', `unknown tool '${tool}'`);
      }
    } catch (err) {
      reply = errReply('internal', err instanceof Error ? err.message : String(err), true);
    }

    if (reply.ok) {
      if (this.idempotencyCache.size >= 512) {
        const oldest = this.idempotencyCache.keys().next().value;
        if (oldest) this.idempotencyCache.delete(oldest);
      }
      this.idempotencyCache.set(requestId, reply);
    }
    return reply;
  }

  private async ingestTelemetryFix(fix: Record<string, unknown>): Promise<Record<string, unknown>> {
    const lat = Number(fix.lat);
    const lon = Number(fix.lon);
    if (!Number.isFinite(lat) || !Number.isFinite(lon)) {
      return { ok: false, accepted: 0, error: 'invalid lat/lon' };
    }
    const speedMps = Number.isFinite(Number(fix.speed_mps)) ? Math.max(0, Number(fix.speed_mps)) : 0;
    const headingDeg = Number.isFinite(Number(fix.heading_deg)) ? Number(fix.heading_deg) : 0;
    const vehicle = normalizeVehicle(fix.vehicle_hint);
    const speedKph = Number((speedMps * 3.6).toFixed(1));
    const nowSec = Math.floor(Date.now() / 1000);

    const nearestPoi = this.findNearestPoi(lat, lon);
    const localityPoi = this.findNearestLocality(lat, lon);

    const motionState: AmbientContext['motion_state'] =
      speedMps < 0.8
        ? 'STATIONARY'
        : this.activeRoute
          ? 'MOVING_GUIDED'
          : 'MOVING_FREE_ROAM';

    this.ambient = {
      ...this.ambient,
      motion_state: motionState,
      vehicle,
      speed_kph: speedKph,
      heading_deg: headingDeg,
      lat,
      lon,
      locality: localityPoi?.name ?? this.ambient.locality,
      nearest_landmark: nearestPoi?.name ?? this.ambient.nearest_landmark,
      hands_free_recommended: speedKph >= 12 || motionState === 'MOVING_GUIDED',
      updated_at: nowSec,
    };

    if (this.activeRoute) {
      await this.evaluateActiveGuidance(lat, lon, speedMps, vehicle, nowSec);
    }
    if (speedMps >= 1.5) {
      await this.evaluateCorridorWatches(lat, lon, nowSec);
    }

    await this.publishBoard();
    return { ok: true, accepted: 1, motion_state: this.ambient.motion_state };
  }

  private async evaluateActiveGuidance(
    lat: number,
    lon: number,
    speedMps: number,
    vehicle: 'two_wheeler' | 'car' | 'walk' | 'run',
    nowSec: number,
  ): Promise<void> {
    const route = this.activeRoute;
    if (!route || route.polyline.length < 2) return;

    const { alongM } = projectAlongPolyline({ lat, lon }, route.polyline, route.cumDistM);
    const totalM = route.cumDistM[route.cumDistM.length - 1] || 1;
    const remainingM = Math.max(0, totalM - alongM);
    const plannedMps = Math.min(40, Math.max(1, totalM / (Math.max(0.1, route.durationMin) * 60)));
    const estMps = speedMps >= 2 ? 0.4 * speedMps + 0.6 * plannedMps : plannedMps;
    this.ambient.eta_min = Number((remainingM / estMps / 60).toFixed(1));
    this.ambient.destination_label = route.destinationLabel;

    // 1. Evaluate upcoming scheduled stops
    if (route.stops.length > 0) {
      let nextStop: { stop: SelectedStop; distM: number } | null = null;
      const ordered = [...route.stops].sort((a, b) => a.order - b.order);
      for (const stop of ordered) {
        if (route.passedStopOrders.has(stop.order)) continue;
        const { alongM: stopAlong } = projectAlongPolyline(
          { lat: stop.lat, lon: stop.lon },
          route.polyline,
          route.cumDistM,
        );
        const directM = haversineMeters({ lat, lon }, { lat: stop.lat, lon: stop.lon });
        if (alongM > stopAlong + 55 && directM > 65) {
          route.passedStopOrders.add(stop.order);
          continue;
        }
        const alongAhead = Math.max(0, stopAlong - alongM);
        const distM = directM <= 65 ? Math.min(directM, alongAhead) : alongAhead;
        nextStop = { stop, distM };
        break;
      }

      for (const [alertId, stopOrder] of route.activeStopCues.entries()) {
        if (route.passedStopOrders.has(stopOrder)) {
          route.activeStopCues.delete(alertId);
          await sendUdsLine(this.cfg.agentSockPath, {
            op: 'withdraw_interaction',
            v: 1,
            agent_id: 'location',
            interaction_id: alertId,
            reason: 'passed_stop',
          });
        }
      }

      if (nextStop) {
        const { stop, distM } = nextStop;
        const stage: UpcomingStop['stage'] = distM <= 65 ? 'arrived' : 'prepare';
        this.ambient.next_stop = {
          order: stop.order,
          name: stop.name,
          category: stop.category,
          distance_m: Number(distM.toFixed(1)),
          eta_s: Number((distM / Math.max(1.4, speedMps)).toFixed(1)),
          lat: stop.lat,
          lon: stop.lon,
          stage,
          total_stops: ordered.length,
        };

        const approachLead = Math.min(500, Math.max(240, speedMps * 18));
        if (distM <= 65 || distM <= approachLead) {
          const alertId = `stop-${route.tripId}-${stop.order}-${stage}`;
          if (!route.emittedAlerts.has(alertId)) {
            route.emittedAlerts.add(alertId);
            const interactionId = `n-${alertId}`;
            route.activeStopCues.set(interactionId, stop.order);
            const title =
              stage === 'arrived'
                ? `Arrived at Stop ${stop.order}: ${stop.name}`
                : `Stop ${stop.order} Ahead: ${stop.name}`;
            const spoken =
              stage === 'arrived'
                ? `You have arrived at stop ${stop.order}, ${stop.name}.`
                : `Approaching stop ${stop.order}, ${stop.name}, in ${Math.round(distM)} meters.`;
            await sendUdsLine(this.cfg.agentSockPath, {
              op: 'announce',
              v: 1,
              agent_id: 'location',
              interaction_id: interactionId,
              kind: 'notice',
              event: 'NAVIGATION_CUE',
              subject_id: `stop_${stop.order}`,
              title,
              summary: spoken,
              detail: '',
              payload: {
                alert_id: alertId,
                spoken_brief: spoken,
                expires_at: nowSec + 60,
                is_stop: true,
                stop_order: stop.order,
                stop_name: stop.name,
                distance_m: Math.round(distM),
              },
            });
          }
        }
      } else {
        this.ambient.next_stop = undefined;
      }
    }

    // 2. Evaluate upcoming turn maneuver + speed-adaptive braking envelope
    if (route.maneuvers.length > 0) {
      let idx = Math.min(route.currentManeuverIdx, route.maneuvers.length - 1);
      while (idx + 1 < route.maneuvers.length) {
        const m = route.maneuvers[idx];
        const turnAlong = route.cumDistM[Math.min(m.begin_shape_index, route.cumDistM.length - 1)] ?? 0;
        if (m.direction === 'depart' || alongM > turnAlong + 20) {
          idx++;
        } else {
          break;
        }
      }
      route.currentManeuverIdx = idx;

      const active = route.maneuvers[idx];
      const turnAlong =
        route.cumDistM[Math.min(active.begin_shape_index, route.cumDistM.length - 1)] ?? 0;
      const distToTurnM = Math.max(0, turnAlong - alongM);
      const recSpeed =
        active.recommended_turn_speed_kph ?? safeTurnSpeedKph(active.direction, vehicle);

      const env = computeBrakingEnvelope(
        speedMps,
        recSpeed,
        distToTurnM,
        this.ambient.rain_hazard_active,
        vehicle,
      );

      let stage: UpcomingTurn['stage'] = 'prepare';
      if (active.direction === 'arrive' && distToTurnM <= 25) {
        stage = 'arrived';
      } else if (distToTurnM <= env.turn_now_lead_m) {
        stage = 'turn_now';
      } else if (env.should_slow_down && distToTurnM <= env.slow_down_lead_m) {
        stage = 'slow_down';
      }

      const shouldSlow =
        env.should_slow_down && distToTurnM <= Math.max(env.slow_down_lead_m, env.turn_now_lead_m);
      const decelAdvisory = shouldSlow
        ? `Slow down from ${Math.round(speedMps * 3.6)} to ${Math.round(recSpeed ?? 20)} km/h (${Math.ceil(env.braking_distance_m)} m braking distance)`
        : undefined;

      const nextManeuver = route.maneuvers[idx + 1];
      let thenDir: string | undefined;
      if (nextManeuver && nextManeuver.direction !== 'straight' && nextManeuver.direction !== 'depart') {
        const nextAlong =
          route.cumDistM[Math.min(nextManeuver.begin_shape_index, route.cumDistM.length - 1)] ?? turnAlong;
        if (nextAlong - turnAlong <= 250) {
          thenDir = nextManeuver.direction;
        }
      }

      this.ambient.current_road = active.street_name ?? this.ambient.current_road;
      this.ambient.next_turn = {
        maneuver_index: active.index,
        direction: active.direction,
        instruction: active.instruction,
        street_name: active.street_name,
        distance_m: Number(distToTurnM.toFixed(1)),
        eta_s: Number((distToTurnM / Math.max(1.4, speedMps)).toFixed(1)),
        turn_lat: active.lat,
        turn_lon: active.lon,
        recommended_speed_kph: recSpeed,
        should_slow_down: shouldSlow,
        braking_distance_m: Number(env.braking_distance_m.toFixed(1)),
        wet_road_margin: this.ambient.rain_hazard_active,
        stage,
        deceleration_advisory: decelAdvisory,
        then_direction: thenDir,
      };

      // Withdraw cues for passed maneuvers
      for (const [cueId, mIdx] of route.activeNavCues.entries()) {
        if (mIdx < active.index) {
          route.activeNavCues.delete(cueId);
          await sendUdsLine(this.cfg.agentSockPath, {
            op: 'withdraw_interaction',
            v: 1,
            agent_id: 'location',
            interaction_id: cueId,
            reason: 'passed_turn',
          });
        }
      }

      if (active.direction !== 'depart' && active.direction !== 'straight' && distToTurnM <= env.prepare_lead_m) {
        const alertId = `nav-${route.tripId}-${active.index}-${stage}`;
        if (!route.emittedAlerts.has(alertId)) {
          route.emittedAlerts.add(alertId);
          const interactionId = `n-${alertId}`;
          route.activeNavCues.set(interactionId, active.index);
          const spoken =
            stage === 'arrived'
              ? `You have arrived at ${route.destinationLabel}.`
              : stage === 'slow_down' && decelAdvisory
                ? `${decelAdvisory} — ${active.instruction} in ${Math.round(distToTurnM)} meters.`
                : stage === 'turn_now'
                  ? `${active.instruction} now.`
                  : `In ${Math.round(distToTurnM)} meters, ${active.instruction}.`;
          await sendUdsLine(this.cfg.agentSockPath, {
            op: 'announce',
            v: 1,
            agent_id: 'location',
            interaction_id: interactionId,
            kind: 'notice',
            event: 'NAVIGATION_CUE',
            subject_id: `maneuver_${active.index}`,
            title: active.instruction,
            summary: spoken,
            detail: '',
            payload: {
              alert_id: alertId,
              spoken_brief: spoken,
              expires_at: nowSec + 60,
              maneuver_index: active.index,
              stage,
              distance_m: Math.round(distToTurnM),
            },
          });
        }
      }
    }
  }

  private async evaluateCorridorWatches(lat: number, lon: number, nowSec: number): Promise<void> {
    if (!this.db) return;
    const watches = this.listWatches();
    if (watches.length === 0) return;

    const pois = this.db
      .prepare('SELECT osm_id, name, category, lat, lon FROM osm_pois LIMIT 500')
      .all() as Array<{ osm_id: string; name: string; category: string; lat: number; lon: number }>;

    for (const w of watches) {
      for (const poi of pois) {
        if (!w.categories.some((c) => c.toLowerCase() === poi.category.toLowerCase())) continue;
        const distM = haversineMeters({ lat, lon }, { lat: poi.lat, lon: poi.lon });
        if (distM > w.max_detour_m) continue;

        const key = `${w.watch_id}:${poi.osm_id}`;
        if (this.emittedWatchPois.has(key)) continue;
        this.emittedWatchPois.add(key);

        const alertId = `corridor-${crypto.createHash('sha1').update(key).digest('hex').slice(0, 12)}`;
        this.pendingAlerts.set(alertId, {
          alert_id: alertId,
          interaction_id: alertId,
          event: 'CORRIDOR_MATCH',
          poi,
        });

        await sendUdsLine(this.cfg.agentSockPath, {
          op: 'ask',
          v: 1,
          agent_id: 'location',
          interaction_id: alertId,
          kind: 'question',
          event: 'CORRIDOR_MATCH',
          subject_id: poi.osm_id,
          title: `${poi.name} ahead (${Math.round(distM)} m)`,
          summary: `${poi.name} (${poi.category}) is ${Math.round(distM)} m from your route. Add as a stop?`,
          detail: '',
          payload: {
            alert_id: alertId,
            spoken_brief: `${poi.name} is ${Math.round(distM)} meters away. Want to add it as a stop?`,
            expires_at: nowSec + 180,
            options: ['Yes, add stop', 'No, skip'],
            poi,
          },
        });
        return;
      }
    }
  }

  private async publishBoard(): Promise<void> {
    const motionMap: Record<AmbientContext['motion_state'], string> = {
      STATIONARY: 'stationary',
      MOVING_GUIDED: 'moving_guided',
      MOVING_FREE_ROAM: 'moving_free_roam',
    };
    const values: Record<string, unknown> = {
      motion_state: motionMap[this.ambient.motion_state],
      vehicle: this.ambient.vehicle,
      speed_kph: Number(this.ambient.speed_kph.toFixed(2)),
      rain_hazard_active: this.ambient.rain_hazard_active,
      hands_free_recommended: this.ambient.hands_free_recommended,
      updated_at: this.ambient.updated_at,
    };
    if (typeof this.ambient.eta_min === 'number' && Number.isFinite(this.ambient.eta_min)) {
      values.eta_min = Number(this.ambient.eta_min.toFixed(2));
    }
    await sendUdsLine(this.cfg.boardSockPath, {
      op: 'board.set_many',
      v: 1,
      namespace: 'location',
      values,
    });
  }

  private async handleExecute(args: Record<string, unknown>): Promise<Record<string, unknown>> {
    const action = typeof args.action === 'string' ? args.action : '';
    const vehicle = normalizeVehicle(args.vehicle);
    const originPt: LatLon =
      typeof args.origin === 'string' && args.origin.trim()
        ? (this.resolvePlace(args.origin, this.currentOrigin()) ?? this.currentOrigin())
        : this.currentOrigin();

    if (action === 'snapshot') {
      return okReply({
        ok: true,
        action: 'snapshot',
        vehicle: this.ambient.vehicle,
        feasible: true,
        summary: `Currently ${this.ambient.motion_state} at ${Math.round(this.ambient.speed_kph)} km/h near ${this.ambient.locality ?? 'current pin'}.`,
        total_duration_min: this.ambient.eta_min ?? 0,
        total_distance_km: 0,
        hazards_avoided: [],
        selected_stops: [],
        next_maneuvers: this.ambient.next_turn ? [this.ambient.next_turn.instruction] : [],
        maneuvers: [],
        encoded_polyline6: '',
        ambient: { ...this.ambient },
      });
    }

    if (action === 'trip_history') {
      const trips = this.db
        ? (this.db
            .prepare('SELECT * FROM trip_log ORDER BY ended_at DESC LIMIT 20')
            .all() as Record<string, unknown>[])
        : [];
      return okReply({
        ok: true,
        action: 'trip_history',
        vehicle,
        feasible: true,
        summary: trips.length > 0 ? `Found ${trips.length} recent trips.` : 'No completed trips logged yet.',
        total_duration_min: 0,
        total_distance_km: 0,
        hazards_avoided: [],
        selected_stops: [],
        next_maneuvers: [],
        maneuvers: [],
        encoded_polyline6: '',
        trips,
      });
    }

    if (action === 'search_nearby' || action === 'search_corridor') {
      const query = typeof args.query === 'string' ? args.query.trim() : '';
      const category = typeof args.category === 'string' ? args.category.trim() : '';
      const radiusM = Number.isFinite(Number(args.radius_m)) ? Number(args.radius_m) : 5000;
      const limit = Number.isFinite(Number(args.limit)) ? Math.min(25, Math.max(1, Number(args.limit))) : 10;

      const matches = this.searchPois(originPt, query, category, radiusM, limit);
      const selectedStops: SelectedStop[] = matches.map((m, i) => ({
        order: i + 1,
        osm_id: m.osm_id,
        name: m.name,
        category: m.category,
        lat: m.lat,
        lon: m.lon,
        detour_min: Number(((m.distM / 1000 / 25) * 60).toFixed(1)),
        open_now: true,
        personal_note: `${(m.distM / 1000).toFixed(2)} km away`,
      }));
      const summary =
        selectedStops.length > 0
          ? `Found ${selectedStops.length} matching places near your location: ${selectedStops
              .slice(0, 4)
              .map((s) => `${s.name} (${s.personal_note})`)
              .join(', ')}.`
          : `No local OSM places matched "${query || category || 'nearby'}" within ${(radiusM / 1000).toFixed(1)} km.`;

      return okReply({
        ok: true,
        action,
        vehicle,
        feasible: selectedStops.length > 0,
        summary,
        total_duration_min: 0,
        total_distance_km: selectedStops[0] ? Number((matches[0].distM / 1000).toFixed(2)) : 0,
        hazards_avoided: [],
        selected_stops: selectedStops,
        next_maneuvers: [],
        maneuvers: [],
        encoded_polyline6: '',
      });
    }

    if (action === 'isochrone') {
      const budgetMin = Number.isFinite(Number(args.time_budget_min))
        ? Math.max(2, Math.min(90, Number(args.time_budget_min)))
        : 15;
      const costing = vehicleToValhallaCosting(vehicle);
      let radiusKm = (budgetMin / 60) * (vehicle === 'walk' ? 4.8 : vehicle === 'car' ? 22 : 28) * 0.72;
      try {
        const res = await fetch(`${this.cfg.valhallaUrl}/isochrone`, {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({
            locations: [{ lat: originPt.lat, lon: originPt.lon }],
            costing,
            contours: [{ time: budgetMin }],
          }),
        });
        if (res.ok) {
          const geo = (await res.json()) as {
            features?: Array<{ geometry?: { coordinates?: number[][][] } }>;
          };
          const ring = geo.features?.[0]?.geometry?.coordinates?.[0];
          if (Array.isArray(ring) && ring.length > 2) {
            let maxD = 0;
            for (const c of ring) {
              const d = haversineMeters(originPt, { lat: c[1], lon: c[0] });
              if (d > maxD) maxD = d;
            }
            if (maxD > 100) radiusKm = maxD / 1000;
          }
        }
      } catch {
        // Keep estimated radius.
      }
      const query = typeof args.query === 'string' ? args.query : '';
      const category = typeof args.category === 'string' ? args.category : '';
      const matches = this.searchPois(originPt, query, category, radiusKm * 1000, 12);
      const selectedStops: SelectedStop[] = matches.map((m, i) => ({
        order: i + 1,
        osm_id: m.osm_id,
        name: m.name,
        category: m.category,
        lat: m.lat,
        lon: m.lon,
        detour_min: Number(((m.distM / 1000 / 24) * 60).toFixed(1)),
        open_now: true,
        personal_note: `Reachable within ${budgetMin} min (${(m.distM / 1000).toFixed(2)} km)`,
      }));
      return okReply({
        ok: true,
        action: 'isochrone',
        vehicle,
        feasible: true,
        summary: `Within a ${budgetMin}-minute ${vehicle} isochrone (~${radiusKm.toFixed(1)} km), found ${selectedStops.length} matching places.`,
        total_duration_min: budgetMin,
        total_distance_km: Number(radiusKm.toFixed(2)),
        hazards_avoided: [],
        selected_stops: selectedStops,
        next_maneuvers: [],
        maneuvers: [],
        encoded_polyline6: '',
      });
    }

    if (action === 'route' || action === 'eta') {
      return this.computeRoute(args, action, vehicle, originPt);
    }

    return errReply('bad_args', `unsupported execute action '${action}'`);
  }

  private async computeRoute(
    args: Record<string, unknown>,
    action: 'route' | 'eta',
    vehicle: 'two_wheeler' | 'car' | 'walk' | 'run',
    originPt: LatLon,
  ): Promise<Record<string, unknown>> {
    const rawDest = typeof args.destination === 'string' ? args.destination.trim() : '';
    const routePrefs = Array.isArray(args.route_prefs)
      ? args.route_prefs.filter((x): x is string => typeof x === 'string')
      : [];
    const targetDistanceKm = Number.isFinite(Number(args.target_distance_km))
      ? Number(args.target_distance_km)
      : undefined;

    const isRoundTrip =
      Boolean(targetDistanceKm) ||
      routePrefs.some((p) => /round_?trip|loop/i.test(p)) ||
      /^(round[\s_]?trip|loop|back here|here|origin|start|same|current location|my location|return)$/i.test(
        rawDest,
      );

    let destPt: LatLon & { label: string };
    if (isRoundTrip) {
      destPt = { ...originPt, label: 'Round-Trip Loop' };
    } else if (!rawDest) {
      return errReply('bad_args', 'destination is required for route/eta');
    } else {
      const resolved = this.resolvePlace(rawDest, originPt);
      if (!resolved) {
        return errReply('refused', `Could not resolve destination "${rawDest}" in local OSM database.`);
      }
      destPt = resolved;
    }

    const waypoints: Array<{ lat: number; lon: number; type: 'break' | 'through' }> = [
      { lat: originPt.lat, lon: originPt.lon, type: 'break' },
    ];

    const resolvedViaNames: string[] = [];

    // 1. Round-trip loop waypoint synthesis when no explicit stops/via_roads are provided
    const rawStops = Array.isArray(args.stops)
      ? args.stops.filter((s): s is Record<string, unknown> => Boolean(s && typeof s === 'object'))
      : [];
    const rawViaRoads = Array.isArray(args.via_roads)
      ? args.via_roads.filter((s): s is string => typeof s === 'string' && Boolean(s.trim()))
      : [];
    const rawViaAreas = Array.isArray(args.via_areas)
      ? args.via_areas.filter((s): s is string => typeof s === 'string' && Boolean(s.trim()))
      : [];

    if (isRoundTrip && rawStops.length === 0 && rawViaRoads.length === 0) {
      const desiredKm = targetDistanceKm ?? 5;
      const radiusM = Math.max(300, (desiredKm * 1000) / (2 * Math.PI) * 0.78);
      const wp1 = projectPoint(originPt, 35, radiusM);
      const wp2 = projectPoint(originPt, 145, radiusM);
      const wp3 = projectPoint(originPt, 260, radiusM * 0.9);
      waypoints.push(
        { lat: wp1.lat, lon: wp1.lon, type: 'through' },
        { lat: wp2.lat, lon: wp2.lon, type: 'through' },
        { lat: wp3.lat, lon: wp3.lon, type: 'through' },
      );
    }

    // 2. Resolve via_roads (supporting chains like "Argora Chwk -> Ashok Ngr Rd 1")
    for (const rawVia of rawViaRoads) {
      for (const seg of splitViaChain(rawVia)) {
        const roadPts = this.resolveRoadWaypoints(seg, originPt, destPt);
        if (roadPts.length > 0) {
          resolvedViaNames.push(seg);
          for (const p of roadPts) {
            waypoints.push({ lat: p.lat, lon: p.lon, type: 'through' });
          }
        }
      }
    }

    // 3. Resolve via_areas
    for (const area of rawViaAreas) {
      const areaPt = this.resolvePlace(area, originPt);
      if (areaPt) {
        resolvedViaNames.push(areaPt.label);
        waypoints.push({ lat: areaPt.lat, lon: areaPt.lon, type: 'through' });
      }
    }

    // 4. Resolve intermediate stops (respecting order: first / any / last and near anchor)
    const orderedConstraints = [
      ...rawStops.filter((s) => s.order === 'first'),
      ...rawStops.filter((s) => s.order !== 'first' && s.order !== 'last'),
      ...rawStops.filter((s) => s.order === 'last'),
    ];
    const selectedStops: SelectedStop[] = [];
    const usedOsmIds = new Set<string>();
    const corridorMid: LatLon = {
      lat: (originPt.lat + destPt.lat) / 2,
      lon: (originPt.lon + destPt.lon) / 2,
    };
    const maxDetourMin = Number.isFinite(Number(args.max_detour_min))
      ? Number(args.max_detour_min)
      : 15;
    const searchRadiusM = Math.max(4000, maxDetourMin * 450);

    for (const sc of orderedConstraints) {
      const category = typeof sc.category === 'string' ? sc.category : '';
      const query = typeof sc.query === 'string' ? sc.query : '';
      const nearStr = typeof sc.near === 'string' ? sc.near : '';
      const anchor =
        (nearStr ? this.resolvePlace(nearStr, originPt) : null) ??
        (typeof sc.before_via === 'string' ? originPt : null) ??
        corridorMid;

      const candidates = this.searchPois(anchor, query, category, searchRadiusM, 8).filter(
        (c) => !usedOsmIds.has(c.osm_id),
      );
      if (candidates.length > 0) {
        const pick = candidates[0];
        usedOsmIds.add(pick.osm_id);
        const detourM =
          haversineMeters(originPt, pick) +
          haversineMeters(pick, destPt) -
          haversineMeters(originPt, destPt);
        const detourMin = Math.max(0.5, Number(((Math.max(0, detourM) / 1000 / 24) * 60).toFixed(1)));
        const stop: SelectedStop = {
          order: selectedStops.length + 1,
          osm_id: pick.osm_id,
          name: pick.name,
          category: pick.category,
          lat: pick.lat,
          lon: pick.lon,
          detour_min: detourMin,
          open_now: true,
          personal_note: '',
        };
        selectedStops.push(stop);
        waypoints.push({ lat: stop.lat, lon: stop.lon, type: 'break' });
      }
    }

    waypoints.push({ lat: destPt.lat, lon: destPt.lon, type: 'break' });

    // 5. Gather ephemeral avoid_places + persistent private_overlay avoid rules
    const excludeLocations: Array<{ lat: number; lon: number }> = [];
    const hazardsAvoided: string[] = [];
    const avoidTags = Array.isArray(args.avoid_tags)
      ? args.avoid_tags.filter((t): t is string => typeof t === 'string')
      : [];

    if (Array.isArray(args.avoid_places)) {
      for (const ap of args.avoid_places) {
        if (typeof ap !== 'string' || !ap.trim()) continue;
        const resolved = this.resolvePlace(ap, originPt);
        if (resolved) {
          excludeLocations.push({ lat: resolved.lat, lon: resolved.lon });
          hazardsAvoided.push(`Avoided (trip-only): ${ap.trim()}`);
        }
      }
    }

    const overlayEntries = this.listOverlayEntries();
    for (const entry of overlayEntries) {
      if (!entry.rule_type.includes('avoid')) continue;
      if (typeof entry.lat !== 'number' || typeof entry.lon !== 'number') continue;
      const isRainOnly = entry.tags.some((t) => t.toLowerCase().includes('rain'));
      const explicitlyRequested = entry.tags.some((t) => avoidTags.includes(t));
      if (!isRainOnly || this.ambient.rain_hazard_active || explicitlyRequested) {
        excludeLocations.push({ lat: entry.lat, lon: entry.lon });
        hazardsAvoided.push(`Avoided (memory): ${entry.target_label}`);
      }
    }

    const costing = vehicleToValhallaCosting(vehicle);
    const costingOpts: Record<string, unknown> = {};
    if (routePrefs.some((p) => /fewer_turns/i.test(p))) costingOpts.maneuver_penalty = 20;
    if (routePrefs.some((p) => /shortest/i.test(p))) costingOpts.shortest = true;
    if (routePrefs.some((p) => /avoid_highways|no_highways/i.test(p))) costingOpts.use_highways = 0.05;
    if (routePrefs.some((p) => /avoid_tolls|no_tolls/i.test(p))) costingOpts.use_tolls = 0;

    const valhallaRes = await fetch(`${this.cfg.valhallaUrl}/route`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({
        locations: waypoints,
        costing,
        alternates: 2,
        exclude_locations: excludeLocations,
        costing_options: { [costing]: costingOpts },
      }),
    });
    if (!valhallaRes.ok) {
      return errReply('unavailable', `Router returned HTTP ${valhallaRes.status}`, true);
    }

    const valhallaData = (await valhallaRes.json()) as {
      trip?: {
        summary?: { time?: number; length?: number };
        legs?: Array<{
          shape?: string;
          maneuvers?: Array<{
            type?: number;
            instruction?: string;
            street_names?: string[];
            length?: number;
            time?: number;
            begin_shape_index?: number;
            end_shape_index?: number;
          }>;
        }>;
      };
    };

    const trip = valhallaData.trip;
    const leg = trip?.legs?.[0];
    const encodedPolyline6 = leg?.shape ?? '';
    const decoded = decodePolyline6(encodedPolyline6);
    const totalDurationMin = Number(((trip?.summary?.time ?? 600) / 60).toFixed(1));
    const totalDistanceKm = Number((trip?.summary?.length ?? 2.5).toFixed(2));

    const maneuvers: RouteManeuver[] = (leg?.maneuvers ?? []).map((m, idx) => {
      const beginIdx = Math.min(Math.max(0, m.begin_shape_index ?? 0), Math.max(0, decoded.length - 1));
      const endIdx = Math.min(Math.max(beginIdx, m.end_shape_index ?? beginIdx), Math.max(0, decoded.length - 1));
      const pt = decoded[beginIdx] ?? originPt;
      const direction = valhallaTypeToDirection(m.type ?? 8);
      return {
        index: idx,
        direction,
        instruction: m.instruction ?? 'Continue',
        street_name: m.street_names?.[0],
        lat: pt.lat,
        lon: pt.lon,
        begin_shape_index: beginIdx,
        end_shape_index: endIdx,
        length_m: Number(((m.length ?? 0) * 1000).toFixed(1)),
        time_s: Number((m.time ?? 0).toFixed(1)),
        recommended_turn_speed_kph: safeTurnSpeedKph(direction, vehicle),
      };
    });

    const etaDate = new Date(Date.now() + totalDurationMin * 60_000);
    const etaLocal = etaDate.toTimeString().slice(0, 5);

    let recommendedDepartLocal: string | undefined;
    if (typeof args.arrive_by === 'string' && /^\d{1,2}:\d{2}$/.test(args.arrive_by.trim())) {
      const [hh, mm] = args.arrive_by.trim().split(':').map(Number);
      const target = new Date();
      target.setHours(hh, mm, 0, 0);
      const depart = new Date(target.getTime() - totalDurationMin * 60_000);
      recommendedDepartLocal = depart.toTimeString().slice(0, 5);
    }

    const viaNote = resolvedViaNames.length > 0 ? ` via ${resolvedViaNames.join(' -> ')}` : '';
    const stopsNote =
      selectedStops.length > 0
        ? ` with ${selectedStops.length} stop${selectedStops.length > 1 ? 's' : ''} (${selectedStops.map((s) => s.name).join(', ')})`
        : '';
    const summary = `${action === 'eta' ? 'ETA' : 'Guided route'} to ${destPt.label}${viaNote}${stopsNote}: ${totalDistanceKm.toFixed(1)} km, ~${Math.round(totalDurationMin)} min (${vehicle}).`;

    const startGuidance = args.start_guidance === true || action === 'route';
    if (startGuidance && decoded.length >= 2) {
      const cumDistM = cumulativeDistances(decoded);
      this.activeRoute = {
        tripId: crypto.randomUUID().slice(0, 8),
        destinationLabel: destPt.label,
        destinationLat: destPt.lat,
        destinationLon: destPt.lon,
        vehicle,
        polyline: decoded,
        cumDistM,
        durationMin: totalDurationMin,
        distanceKm: totalDistanceKm,
        maneuvers,
        stops: selectedStops,
        currentManeuverIdx: 0,
        passedStopOrders: new Set(),
        emittedAlerts: new Set(),
        activeNavCues: new Map(),
        activeStopCues: new Map(),
      };
      this.ambient.destination_label = destPt.label;
      this.ambient.eta_min = totalDurationMin;
      this.ambient.vehicle = vehicle;
      if (maneuvers.length > 1) {
        const firstTurn = maneuvers.find((m) => m.direction !== 'depart') ?? maneuvers[0];
        this.ambient.next_turn = {
          maneuver_index: firstTurn.index,
          direction: firstTurn.direction,
          instruction: firstTurn.instruction,
          street_name: firstTurn.street_name,
          distance_m: Number(
            (cumDistM[Math.min(firstTurn.begin_shape_index, cumDistM.length - 1)] ?? 0).toFixed(1),
          ),
          eta_s: Number(firstTurn.time_s.toFixed(1)),
          turn_lat: firstTurn.lat,
          turn_lon: firstTurn.lon,
          recommended_speed_kph: firstTurn.recommended_turn_speed_kph,
          should_slow_down: false,
          braking_distance_m: 0,
          wet_road_margin: this.ambient.rain_hazard_active,
          stage: 'prepare',
        };
      }
      await this.publishBoard();
    }

    return okReply({
      ok: true,
      action,
      vehicle,
      feasible: true,
      summary,
      total_duration_min: totalDurationMin,
      total_distance_km: totalDistanceKm,
      eta_local: etaLocal,
      ...(recommendedDepartLocal ? { recommended_depart_local: recommendedDepartLocal } : {}),
      hazards_avoided: hazardsAvoided,
      selected_stops: selectedStops,
      next_maneuvers: maneuvers.slice(0, 8).map((m) => m.instruction),
      maneuvers: maneuvers.slice(0, 24),
      encoded_polyline6: encodedPolyline6,
    });
  }

  private handleMemory(
    args: Record<string, unknown>,
    ctx: ParsedCallContext,
  ): Record<string, unknown> {
    if (!this.db) return errReply('internal', 'SQLite DB not initialized', true);
    const op = typeof args.op === 'string' ? args.op : '';
    if (!op) return errReply('bad_args', "missing required string field 'op'");

    if (op === 'list') {
      return okReply({
        ok: true,
        op: 'list',
        entries: this.listOverlayEntries(),
        geofences: this.listGeofences(),
        message: 'Listed private spatial overlay entries and geofences.',
      });
    }

    if (!allowsPersistentWrites(ctx)) {
      return errReply(
        'forbidden',
        'persistent memory mutation requires preapproved untainted admin or owner_typed caller',
      );
    }

    const now = Math.floor(Date.now() / 1000);
    const target = typeof args.target === 'string' ? args.target.trim() : '';

    if (op === 'upsert_note' || op === 'add_avoid_rule') {
      if (!target) return errReply('bad_args', "missing required 'target'");
      const id = `ov_${crypto.createHash('sha1').update(target.toLowerCase()).digest('hex').slice(0, 12)}`;
      const lat = typeof args.lat === 'number' && Number.isFinite(args.lat) ? args.lat : this.ambient.lat ?? null;
      const lon = typeof args.lon === 'number' && Number.isFinite(args.lon) ? args.lon : this.ambient.lon ?? null;
      const h3_9 =
        lat !== null && lon !== null ? h3HexToSignedI64(latLngToCell(lat, lon, 9)) : null;
      const tags = Array.isArray(args.tags)
        ? args.tags.filter((t): t is string => typeof t === 'string')
        : [];
      const note = typeof args.note === 'string' ? args.note : '';
      const ruleType =
        typeof args.rule_type === 'string' && args.rule_type.trim()
          ? args.rule_type.trim()
          : op === 'add_avoid_rule'
            ? 'avoid_area'
            : 'saved_place';
      const weightDelta =
        typeof args.weight_delta === 'number'
          ? args.weight_delta
          : op === 'add_avoid_rule'
            ? -10
            : 3;

      this.db
        .prepare(
          `INSERT INTO private_overlay (id, target_label, osm_id, rule_type, lat, lon, h3_res9, polygon_json, tags_json, valid_hours, weight_delta, note, updated_at)
           VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
           ON CONFLICT(id) DO UPDATE SET
             target_label = excluded.target_label,
             rule_type = excluded.rule_type,
             lat = excluded.lat,
             lon = excluded.lon,
             h3_res9 = excluded.h3_res9,
             tags_json = excluded.tags_json,
             valid_hours = excluded.valid_hours,
             weight_delta = excluded.weight_delta,
             note = excluded.note,
             updated_at = excluded.updated_at`,
        )
        .run(
          id,
          target,
          typeof args.osm_id === 'string' ? args.osm_id : null,
          ruleType,
          lat,
          lon,
          h3_9,
          Array.isArray(args.polygon) ? JSON.stringify(args.polygon) : null,
          JSON.stringify(tags),
          typeof args.valid_hours === 'string' ? args.valid_hours : null,
          weightDelta,
          note,
          now,
        );

      return okReply({
        ok: true,
        op,
        id,
        entries: this.listOverlayEntries(),
        geofences: this.listGeofences(),
        message: `Saved ${ruleType} for "${target}".`,
      });
    }

    if (op === 'set_geofence') {
      if (!target) return errReply('bad_args', "missing required 'target'");
      const lat = typeof args.lat === 'number' ? args.lat : this.ambient.lat ?? 19.0178;
      const lon = typeof args.lon === 'number' ? args.lon : this.ambient.lon ?? 72.8478;
      const ruleId = `gf_${crypto.createHash('sha1').update(target.toLowerCase()).digest('hex').slice(0, 10)}`;
      const etaThreshold =
        typeof args.eta_threshold_min === 'number' ? Math.max(1, Math.round(args.eta_threshold_min)) : 10;
      const minSpeed = typeof args.min_speed_kph === 'number' ? args.min_speed_kph : 10;
      const action = typeof args.webhook_action === 'string' ? args.webhook_action : 'notify';

      this.db
        .prepare(
          `INSERT INTO geofence_rules (rule_id, target_label, lat, lon, eta_threshold_min, min_speed_kph, webhook_action, enabled, last_fired_at)
           VALUES (?, ?, ?, ?, ?, ?, ?, 1, 0)
           ON CONFLICT(rule_id) DO UPDATE SET
             lat = excluded.lat,
             lon = excluded.lon,
             eta_threshold_min = excluded.eta_threshold_min,
             min_speed_kph = excluded.min_speed_kph,
             webhook_action = excluded.webhook_action`,
        )
        .run(ruleId, target, lat, lon, etaThreshold, minSpeed, action);

      return okReply({
        ok: true,
        op,
        id: ruleId,
        entries: this.listOverlayEntries(),
        geofences: this.listGeofences(),
        message: `Configured ETA geofence for "${target}".`,
      });
    }

    if (op === 'delete') {
      if (!target) return errReply('bad_args', "missing required 'target'");
      this.db
        .prepare('DELETE FROM private_overlay WHERE lower(target_label) = lower(?) OR id = ?')
        .run(target, target);
      this.db
        .prepare('DELETE FROM geofence_rules WHERE lower(target_label) = lower(?) OR rule_id = ?')
        .run(target, target);
      return okReply({
        ok: true,
        op,
        entries: this.listOverlayEntries(),
        geofences: this.listGeofences(),
        message: `Deleted "${target}".`,
      });
    }

    return errReply('bad_args', `unsupported memory op '${op}'`);
  }

  private handleWatch(args: Record<string, unknown>): Record<string, unknown> {
    if (!this.db) return errReply('internal', 'SQLite DB not initialized', true);
    const op = typeof args.op === 'string' ? args.op : '';
    const now = Math.floor(Date.now() / 1000);

    if (op === 'list') {
      return okReply({ ok: true, op: 'list', watches: this.listWatches() });
    }
    if (op === 'set') {
      const watchId =
        typeof args.watch_id === 'string' && args.watch_id.trim()
          ? args.watch_id.trim()
          : `watch_${crypto.randomUUID().slice(0, 8)}`;
      const owner =
        typeof args.owner_module === 'string' && args.owner_module.trim()
          ? args.owner_module.trim()
          : 'conversation_agent';
      const categories = Array.isArray(args.categories)
        ? args.categories.filter((c): c is string => typeof c === 'string' && Boolean(c.trim()))
        : [];
      if (categories.length === 0) {
        return errReply('bad_args', 'watch set requires non-empty categories array');
      }
      const maxDetourM =
        typeof args.max_detour_m === 'number' && Number.isFinite(args.max_detour_m)
          ? Math.max(50, Math.min(5000, Math.round(args.max_detour_m)))
          : 300;
      const expiresAt =
        typeof args.ttl_s === 'number' && args.ttl_s > 0 ? now + Math.round(args.ttl_s) : null;

      this.db
        .prepare(
          `INSERT INTO active_watches (watch_id, owner_module, categories_json, max_detour_m, expires_at, updated_at)
           VALUES (?, ?, ?, ?, ?, ?)
           ON CONFLICT(watch_id) DO UPDATE SET
             owner_module = excluded.owner_module,
             categories_json = excluded.categories_json,
             max_detour_m = excluded.max_detour_m,
             expires_at = excluded.expires_at,
             updated_at = excluded.updated_at`,
        )
        .run(watchId, owner, JSON.stringify(categories), maxDetourM, expiresAt, now);

      return okReply({ ok: true, op: 'set', watches: this.listWatches() });
    }
    if (op === 'remove') {
      const watchId = typeof args.watch_id === 'string' ? args.watch_id.trim() : '';
      if (!watchId) return errReply('bad_args', 'watch remove requires watch_id');
      this.db.prepare('DELETE FROM active_watches WHERE watch_id = ?').run(watchId);
      return okReply({ ok: true, op: 'remove', watches: this.listWatches() });
    }
    return errReply('bad_args', `unsupported watch op '${op}'`);
  }

  private async handleResolveAlert(args: Record<string, unknown>): Promise<Record<string, unknown>> {
    const alertId = typeof args.alert_id === 'string' ? args.alert_id.trim() : '';
    const outcome = typeof args.outcome === 'string' ? args.outcome.trim() : '';
    if (!alertId || !outcome) {
      return errReply('bad_args', 'alert_id and outcome are required');
    }

    const pending = this.pendingAlerts.get(alertId);
    this.pendingAlerts.delete(alertId);

    let updatedRoute: Record<string, unknown> | undefined;
    if (outcome === 'approved' && pending?.poi && this.activeRoute) {
      const rerouteReply = await this.computeRoute(
        {
          action: 'route',
          vehicle: this.activeRoute.vehicle,
          destination: `${this.activeRoute.destinationLat},${this.activeRoute.destinationLon}`,
          start_guidance: true,
          stops: [
            ...this.activeRoute.stops.map((s) => ({ category: s.category, query: s.name })),
            { category: pending.poi.category, query: pending.poi.name },
          ],
        },
        'route',
        this.activeRoute.vehicle,
        this.currentOrigin(),
      );
      if (rerouteReply.ok && rerouteReply.result && typeof rerouteReply.result === 'object') {
        updatedRoute = rerouteReply.result as Record<string, unknown>;
      }
    }

    return okReply({
      ok: true,
      alert_id: alertId,
      outcome,
      summary: `Alert ${alertId} marked ${outcome}.`,
      ...(updatedRoute ? { updated_route: updatedRoute } : {}),
    });
  }

  private currentOrigin(): LatLon {
    return {
      lat: this.ambient.lat ?? 19.0178,
      lon: this.ambient.lon ?? 72.8478,
    };
  }

  private findNearestPoi(lat: number, lon: number): { name: string; category: string } | null {
    if (!this.db) return null;
    const row = this.db
      .prepare(
        `SELECT name, category FROM osm_pois
         WHERE category != 'place'
         ORDER BY ((lat - ?) * (lat - ?) + (lon - ?) * (lon - ?)) ASC
         LIMIT 1`,
      )
      .get(lat, lat, lon, lon) as { name: string; category: string } | undefined;
    return row ?? null;
  }

  private findNearestLocality(lat: number, lon: number): { name: string } | null {
    if (!this.db) return null;
    const row = this.db
      .prepare(
        `SELECT name FROM osm_pois
         WHERE category = 'place'
         ORDER BY ((lat - ?) * (lat - ?) + (lon - ?) * (lon - ?)) ASC
         LIMIT 1`,
      )
      .get(lat, lat, lon, lon) as { name: string } | undefined;
    return row ?? null;
  }

  private resolvePlace(query: string, near: LatLon): (LatLon & { label: string }) | null {
    const direct = parseLatLonString(query);
    if (direct) return { ...direct, label: `${direct.lat.toFixed(4)}, ${direct.lon.toFixed(4)}` };
    if (!this.db) return null;
    const trimmed = query.trim();
    if (!trimmed) return null;

    // 1. Check private_overlay first (personal ground truth overrides public OSM)
    const ov = this.db
      .prepare(
        `SELECT target_label, lat, lon FROM private_overlay
         WHERE lower(target_label) LIKE lower(?) AND lat IS NOT NULL AND lon IS NOT NULL
         ORDER BY CASE WHEN lower(target_label) = lower(?) THEN 0 ELSE 1 END, updated_at DESC
         LIMIT 1`,
      )
      .get(`%${trimmed}%`, trimmed) as { target_label: string; lat: number; lon: number } | undefined;
    if (ov) return { lat: ov.lat, lon: ov.lon, label: ov.target_label };

    // 2. Check osm_pois (exact or substring match, prioritizing proximity to current pin)
    const rows = this.db
      .prepare(
        `SELECT name, lat, lon FROM osm_pois
         WHERE lower(name) LIKE lower(?) OR lower(raw_tags_json) LIKE lower(?)
         LIMIT 40`,
      )
      .all(`%${trimmed}%`, `%${trimmed}%`) as Array<{ name: string; lat: number; lon: number }>;

    if (rows.length > 0) {
      rows.sort((a, b) => {
        const aExact = a.name.toLowerCase() === trimmed.toLowerCase() ? 0 : 1;
        const bExact = b.name.toLowerCase() === trimmed.toLowerCase() ? 0 : 1;
        if (aExact !== bExact) return aExact - bExact;
        return haversineMeters(near, a) - haversineMeters(near, b);
      });
      return { lat: rows[0].lat, lon: rows[0].lon, label: rows[0].name };
    }

    // 3. Token fallback
    const tokens = trimmed
      .toLowerCase()
      .split(/[^a-z0-9]+/)
      .filter((t) => t.length >= 3);
    for (const tok of tokens) {
      const tokRows = this.db
        .prepare('SELECT name, lat, lon FROM osm_pois WHERE lower(name) LIKE lower(?) LIMIT 20')
        .all(`%${tok}%`) as Array<{ name: string; lat: number; lon: number }>;
      if (tokRows.length > 0) {
        tokRows.sort((a, b) => haversineMeters(near, a) - haversineMeters(near, b));
        return { lat: tokRows[0].lat, lon: tokRows[0].lon, label: tokRows[0].name };
      }
    }

    return null;
  }

  private resolveRoadWaypoints(query: string, origin: LatLon, dest: LatLon): LatLon[] {
    if (!this.db) return [];
    const norm = normalizeRoadName(query);
    const reqNum = extractRoadNumber(query);
    const mid: LatLon = { lat: (origin.lat + dest.lat) / 2, lon: (origin.lon + dest.lon) / 2 };

    const roadRows = this.db
      .prepare(
        `SELECT name, name_norm, centroid_lat, centroid_lon, polyline6 FROM osm_roads
         WHERE name_norm LIKE ? OR lower(name) LIKE lower(?)
         LIMIT 30`,
      )
      .all(`%${norm}%`, `%${query.trim()}%`) as Array<{
      name: string;
      name_norm: string;
      centroid_lat: number;
      centroid_lon: number;
      polyline6: string;
    }>;

    const validRoads = roadRows.filter((r) => {
      if (!reqNum) return true;
      const hitNum = extractRoadNumber(r.name);
      return !hitNum || hitNum === reqNum;
    });

    if (validRoads.length > 0) {
      validRoads.sort(
        (a, b) =>
          haversineMeters(mid, { lat: a.centroid_lat, lon: a.centroid_lon }) -
          haversineMeters(mid, { lat: b.centroid_lat, lon: b.centroid_lon }),
      );
      const pts = decodePolyline6(validRoads[0].polyline6);
      if (pts.length >= 2) {
        return [pts[Math.floor(pts.length * 0.35)], pts[Math.floor(pts.length * 0.7)]];
      }
      return [{ lat: validRoads[0].centroid_lat, lon: validRoads[0].centroid_lon }];
    }

    const fallback = this.resolvePlace(query, mid);
    return fallback ? [{ lat: fallback.lat, lon: fallback.lon }] : [];
  }

  private searchPois(
    center: LatLon,
    query: string,
    category: string,
    radiusM: number,
    limit: number,
  ): Array<{ osm_id: string; name: string; category: string; lat: number; lon: number; distM: number }> {
    if (!this.db) return [];
    const rows = this.db
      .prepare('SELECT osm_id, name, category, raw_tags_json, lat, lon FROM osm_pois')
      .all() as Array<{
      osm_id: string;
      name: string;
      category: string;
      raw_tags_json: string;
      lat: number;
      lon: number;
    }>;

    const qLower = query.trim().toLowerCase();
    const qTokens = qLower.split(/[^a-z0-9]+/).filter((t) => t.length >= 3);
    const cats = category
      .split(',')
      .map((c) => c.trim().toLowerCase())
      .filter(Boolean);

    const matched: Array<{
      osm_id: string;
      name: string;
      category: string;
      lat: number;
      lon: number;
      distM: number;
    }> = [];

    for (const r of rows) {
      const distM = haversineMeters(center, { lat: r.lat, lon: r.lon });
      const catOk = cats.length === 0 || cats.includes(r.category.toLowerCase());
      const haystack = `${r.name} ${r.category} ${r.raw_tags_json}`.toLowerCase();
      const queryOk =
        !qLower ||
        haystack.includes(qLower) ||
        (qTokens.length > 0 && qTokens.some((tok) => haystack.includes(tok)));
      if ((catOk && queryOk) || (qLower && queryOk && cats.length === 0)) {
        matched.push({
          osm_id: r.osm_id,
          name: r.name,
          category: r.category,
          lat: r.lat,
          lon: r.lon,
          distM,
        });
      }
    }

    matched.sort((a, b) => a.distM - b.distM);
    const withinRadius = matched.filter((m) => m.distM <= radiusM);
    if (withinRadius.length > 0) return withinRadius.slice(0, limit);
    // Progressive expansion up to 250 km
    return matched.filter((m) => m.distM <= 250_000).slice(0, limit);
  }

  private listOverlayEntries(): Array<{
    id: string;
    target_label: string;
    osm_id?: string;
    rule_type: string;
    lat?: number;
    lon?: number;
    tags: string[];
    valid_hours?: string;
    weight_delta: number;
    note: string;
    updated_at: number;
  }> {
    if (!this.db) return [];
    const rows = this.db
      .prepare(
        `SELECT id, target_label, osm_id, rule_type, lat, lon, tags_json, valid_hours, weight_delta, note, updated_at
         FROM private_overlay ORDER BY updated_at DESC`,
      )
      .all() as Array<{
      id: string;
      target_label: string;
      osm_id: string | null;
      rule_type: string;
      lat: number | null;
      lon: number | null;
      tags_json: string;
      valid_hours: string | null;
      weight_delta: number;
      note: string;
      updated_at: number;
    }>;
    return rows.map((r) => {
      let tags: string[] = [];
      try {
        const parsed = JSON.parse(r.tags_json);
        if (Array.isArray(parsed)) tags = parsed.map(String);
      } catch {
        tags = [];
      }
      return {
        id: r.id,
        target_label: r.target_label,
        ...(r.osm_id ? { osm_id: r.osm_id } : {}),
        rule_type: r.rule_type,
        ...(r.lat !== null ? { lat: r.lat } : {}),
        ...(r.lon !== null ? { lon: r.lon } : {}),
        tags,
        ...(r.valid_hours ? { valid_hours: r.valid_hours } : {}),
        weight_delta: r.weight_delta,
        note: r.note,
        updated_at: r.updated_at,
      };
    });
  }

  private listGeofences(): Array<{
    rule_id: string;
    target_label: string;
    lat: number;
    lon: number;
    eta_threshold_min: number;
    min_speed_kph: number;
    webhook_action: string;
    enabled: boolean;
    last_fired_at: number;
  }> {
    if (!this.db) return [];
    const rows = this.db.prepare('SELECT * FROM geofence_rules').all() as Array<{
      rule_id: string;
      target_label: string;
      lat: number;
      lon: number;
      eta_threshold_min: number;
      min_speed_kph: number;
      webhook_action: string;
      enabled: number;
      last_fired_at: number;
    }>;
    return rows.map((r) => ({
      rule_id: r.rule_id,
      target_label: r.target_label,
      lat: r.lat,
      lon: r.lon,
      eta_threshold_min: r.eta_threshold_min,
      min_speed_kph: r.min_speed_kph,
      webhook_action: r.webhook_action,
      enabled: r.enabled !== 0,
      last_fired_at: r.last_fired_at,
    }));
  }

  private listWatches(): Array<{
    watch_id: string;
    owner_module: string;
    categories: string[];
    max_detour_m: number;
    expires_at?: number;
    updated_at: number;
  }> {
    if (!this.db) return [];
    const now = Math.floor(Date.now() / 1000);
    const rows = this.db
      .prepare('SELECT * FROM active_watches ORDER BY updated_at DESC')
      .all() as Array<{
      watch_id: string;
      owner_module: string;
      categories_json: string;
      max_detour_m: number;
      expires_at: number | null;
      updated_at: number;
    }>;
    return rows
      .filter((r) => r.expires_at === null || r.expires_at > now)
      .map((r) => {
        let categories: string[] = [];
        try {
          const parsed = JSON.parse(r.categories_json);
          if (Array.isArray(parsed)) categories = parsed.map(String);
        } catch {
          categories = [];
        }
        return {
          watch_id: r.watch_id,
          owner_module: r.owner_module,
          categories,
          max_detour_m: r.max_detour_m,
          ...(r.expires_at !== null ? { expires_at: r.expires_at } : {}),
          updated_at: r.updated_at,
        };
      });
  }
}

export { bearingDegrees };
