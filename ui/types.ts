export interface RouteManeuver {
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

export interface UpcomingTurn {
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

export interface UpcomingStop {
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

export interface AmbientContext {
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

export interface SelectedStop {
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

export interface SpatialResult {
  ok: boolean;
  action: string;
  vehicle: string;
  feasible: boolean;
  summary: string;
  total_duration_min: number;
  total_distance_km: number;
  eta_local?: string;
  recommended_depart_local?: string;
  hazards_avoided: string[];
  selected_stops: SelectedStop[];
  next_maneuvers: string[];
  maneuvers?: RouteManeuver[];
  encoded_polyline6: string;
  range_warning?: string;
}

export interface OverlayEntry {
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
}

export interface GeofenceRule {
  rule_id: string;
  target_label: string;
  lat: number;
  lon: number;
  eta_threshold_min: number;
  min_speed_kph: number;
  webhook_action: string;
  enabled: boolean;
  last_fired_at: number;
}

export interface ActiveWatch {
  watch_id: string;
  owner_module: string;
  categories: string[];
  max_detour_m: number;
  expires_at?: number;
  updated_at: number;
}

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
  coordinates: [number, number][];
}

export interface AgentInteractionRecord {
  interaction_id: string;
  alert_id: string;
  op: 'announce' | 'ask';
  kind: string;
  event: string;
  subject_id: string;
  title: string;
  summary: string;
  spoken_brief: string;
  options?: string[];
  status: 'pending' | 'withdrawn' | 'resolved';
  withdraw_reason?: string;
  resolution_outcome?: string;
  received_at: number;
  expires_at?: number;
  payload: Record<string, unknown>;
}

export interface WireFrame {
  id: string;
  ts: number;
  channel: 'location.sock' | 'agent.sock' | 'board.sock' | 'telemetry_http';
  direction: 'outbound' | 'inbound';
  summary: string;
  payload: unknown;
}

export interface ToolCallTrace {
  tool: string;
  locationTool: string;
  args: Record<string, unknown>;
  ok: boolean;
  errorCode?: string;
  reply: Record<string, unknown>;
  durationMs: number;
}

export interface ChatMessage {
  id: string;
  role: 'user' | 'assistant' | 'error';
  text: string;
  ts: number;
  model?: string;
  toolCalls?: ToolCallTrace[];
}

/** Weather and air at the pin; a part is null when unknown. */
export interface Conditions {
  weather: {
    temperature_c: number | null;
    rain_mm_per_hour: number;
    rain_next_3h_mm: number | null;
  } | null;
  air: { pm2_5: number; level: string } | null;
  /** Only filled while live traffic is on. */
  traffic: {
    available: boolean;
    speed_vs_free_flow?: number;
    closures?: string[];
    jams?: string[];
  } | null;
}

/** What is stored of the map around the pin, and what is still on its way. */
export interface MapDownload {
  place: string;
  status: 'downloading' | 'ready' | 'partly_ready' | 'failed';
  places: 'waiting' | 'downloading' | 'ready' | 'partly_ready' | 'failed';
  places_stored: number;
  road_areas_downloaded: number;
  road_areas_failed: number;
  road_areas_total: number;
  /** South, west, north, east of the square whose places are downloaded. */
  box: [number, number, number, number];
  problem: string | null;
  /** Seconds until what is missing is tried again; null when no try is planned. */
  retry_in_s: number | null;
}

export interface WorkbenchState {
  runtime: {
    locationSock: string;
    agentSock: string;
    boardSock: string;
    httpPort: number;
    agentOfferReceived: boolean;
    geminiConfigured: boolean;
  };
  agentCard: Record<string, unknown> | null;
  snapshot: AmbientContext;
  boardState: Record<string, unknown>;
  interactions: AgentInteractionRecord[];
  activeRoute: SpatialResult | null;
  /** What happened to the route when the pin last moved. */
  routeNote: string | null;
  conditions: Conditions | null;
  liveTraffic: { configured: boolean; on: boolean };
  memory: OverlayEntry[];
  geofences: GeofenceRule[];
  watches: ActiveWatch[];
  currentPin: { lat: number; lon: number; label: string };
  mapPois: MapPoi[];
  mapDownload: MapDownload | null;
  mapBuildings: BuildingFootprint[];
  lastOsmNote: string;
  wireLog: WireFrame[];
}

export type AuthPreset = 'owner_preapproved' | 'owner_review' | 'guest_untrusted';

export function authPresetToContext(preset: AuthPreset) {
  switch (preset) {
    case 'owner_preapproved':
      return { caller: 'owner_typed' as const, authorization: 'preapproved' as const, tainted: false };
    case 'owner_review':
      return { caller: 'owner_typed' as const, authorization: 'review' as const, tainted: false };
    case 'guest_untrusted':
      return { caller: 'guest' as const, authorization: 'preapproved' as const, tainted: false };
  }
}
