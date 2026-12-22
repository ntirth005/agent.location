use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum VehicleProfile {
    #[default]
    TwoWheeler,
    Car,
    Walk,
    Run,
}

impl VehicleProfile {
    pub fn as_str(&self) -> &'static str {
        match self {
            VehicleProfile::TwoWheeler => "two_wheeler",
            VehicleProfile::Car => "car",
            VehicleProfile::Walk => "walk",
            VehicleProfile::Run => "run",
        }
    }

    pub fn valhalla_costing(&self) -> &'static str {
        match self {
            VehicleProfile::TwoWheeler => "motorcycle",
            VehicleProfile::Car => "auto",
            VehicleProfile::Walk | VehicleProfile::Run => "pedestrian",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntentAction {
    Route,
    Eta,
    SearchCorridor,
    SearchNearby,
    Snapshot,
    Isochrone,
    TripHistory,
}

impl IntentAction {
    pub fn as_str(&self) -> &'static str {
        match self {
            IntentAction::Route => "route",
            IntentAction::Eta => "eta",
            IntentAction::SearchCorridor => "search_corridor",
            IntentAction::SearchNearby => "search_nearby",
            IntentAction::Snapshot => "snapshot",
            IntentAction::Isochrone => "isochrone",
            IntentAction::TripHistory => "trip_history",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum StopOrder {
    #[default]
    Any,
    First,
    Last,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StopConstraint {
    pub category: String,
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub order: StopOrder,
    #[serde(default)]
    pub before_hhmm: Option<String>,
    #[serde(default)]
    pub before_via: Option<String>,
    #[serde(default)]
    pub after_via: Option<String>,
    #[serde(default)]
    pub near: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutePreference {
    MainRoads,
    NoAlleys,
    NoHighways,
    NoTolls,
    NoFerries,
    NoUnpaved,
    NoFlyovers,
    WellLit,
    FewerTurns,
    Shortest,
    Scenic,
    RoundTrip,
}

impl RoutePreference {
    pub fn parse_token(raw: &str) -> Option<Self> {
        let norm = raw
            .trim()
            .to_lowercase()
            .replace(['-', ' '], "_");
        match norm.as_str() {
            "main_roads" | "wide_roads" | "wide_main_roads" | "arterial" | "arterials" => {
                Some(Self::MainRoads)
            }
            "no_alleys" | "avoid_alleys" | "no_narrow_roads" | "no_galis" | "no_shortcuts" => {
                Some(Self::NoAlleys)
            }
            "no_highways" | "avoid_highways" | "no_freeways" => Some(Self::NoHighways),
            "no_tolls" | "avoid_tolls" => Some(Self::NoTolls),
            "no_ferries" | "avoid_ferries" => Some(Self::NoFerries),
            "no_unpaved" | "avoid_unpaved" | "paved_only" => Some(Self::NoUnpaved),
            "no_flyovers" | "avoid_flyovers" | "no_bridges" | "avoid_bridges" => {
                Some(Self::NoFlyovers)
            }
            "well_lit" | "night_safe" | "lit_roads" | "safe_night" => Some(Self::WellLit),
            "fewer_turns" | "fewest_turns" | "simple" | "simple_route" | "minimal_turns" => {
                Some(Self::FewerTurns)
            }
            "shortest" | "short" => Some(Self::Shortest),
            "scenic" | "quiet" | "park_route" => Some(Self::Scenic),
            "round_trip" | "roundtrip" | "loop" | "return_to_origin" => Some(Self::RoundTrip),
            _ => None,
        }
    }

    pub fn parse_list(raw: &[String]) -> Vec<Self> {
        let mut out = Vec::new();
        for item in raw {
            if let Some(pref) = Self::parse_token(item)
                && !out.contains(&pref)
            {
                out.push(pref);
            }
        }
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum WaypointKind {
    #[default]
    Break,
    Through,
    Via,
}

impl WaypointKind {
    pub fn as_valhalla_str(&self) -> &'static str {
        match self {
            WaypointKind::Break => "break",
            WaypointKind::Through => "through",
            WaypointKind::Via => "via",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct RouteWaypoint {
    pub lat: f64,
    pub lon: f64,
    #[serde(default)]
    pub kind: WaypointKind,
    #[serde(default)]
    pub radius_m: Option<u32>,
}

impl RouteWaypoint {
    pub fn break_pt(lat: f64, lon: f64) -> Self {
        Self {
            lat,
            lon,
            kind: WaypointKind::Break,
            radius_m: None,
        }
    }

    pub fn through(lat: f64, lon: f64, radius_m: Option<u32>) -> Self {
        Self {
            lat,
            lon,
            kind: WaypointKind::Through,
            radius_m,
        }
    }
}

/// Flat single-shot declarative spatial query contract (depth <= 3, schema <= 4 KiB).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpatialIntent {
    pub action: IntentAction,
    #[serde(default)]
    pub vehicle: Option<VehicleProfile>,
    #[serde(default)]
    pub origin: Option<String>,
    #[serde(default)]
    pub destination: Option<String>,
    #[serde(default)]
    pub start_guidance: bool,
    #[serde(default)]
    pub stops: Vec<StopConstraint>,
    #[serde(default)]
    pub via_roads: Vec<String>,
    #[serde(default)]
    pub via_areas: Vec<String>,
    #[serde(default)]
    pub avoid_places: Vec<String>,
    #[serde(default)]
    pub route_prefs: Vec<String>,
    #[serde(default)]
    pub target_distance_km: Option<f64>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub radius_m: Option<f64>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub depart_at: Option<String>,
    #[serde(default)]
    pub arrive_by: Option<String>,
    #[serde(default)]
    pub history_days: Option<i64>,
    #[serde(default)]
    pub avoid_tags: Vec<String>,
    #[serde(default)]
    pub max_detour_min: Option<f64>,
    #[serde(default)]
    pub time_budget_min: Option<f64>,
    #[serde(default)]
    pub aqi_aware: bool,
    #[serde(default = "default_true")]
    pub allow_web_lookup: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelectedStop {
    pub order: usize,
    pub osm_id: String,
    pub name: String,
    pub category: String,
    pub lat: f64,
    pub lon: f64,
    pub detour_min: f64,
    pub open_now: Option<bool>,
    pub personal_note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TripLogEntry {
    pub trip_id: String,
    pub vehicle: String,
    pub origin_label: String,
    pub dest_label: String,
    pub origin_lat: f64,
    pub origin_lon: f64,
    pub dest_lat: f64,
    pub dest_lon: f64,
    pub started_at: i64,
    pub ended_at: i64,
    pub duration_s: f64,
    pub distance_km: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnDirection {
    Depart,
    Straight,
    SlightLeft,
    Left,
    SharpLeft,
    SlightRight,
    Right,
    SharpRight,
    UTurnLeft,
    UTurnRight,
    Roundabout,
    Merge,
    RampLeft,
    RampRight,
    Arrive,
}

impl TurnDirection {
    /// Map official Valhalla maneuver `type` codes to `TurnDirection`.
    pub fn from_valhalla_type(code: u64) -> Self {
        match code {
            1..=3 => TurnDirection::Depart,
            4..=6 => TurnDirection::Arrive,
            7 | 8 | 22 | 25 => TurnDirection::Straight,
            9 | 23 => TurnDirection::SlightRight,
            10 => TurnDirection::Right,
            11 => TurnDirection::SharpRight,
            12 => TurnDirection::UTurnRight,
            13 => TurnDirection::UTurnLeft,
            14 => TurnDirection::SharpLeft,
            15 => TurnDirection::Left,
            16 | 24 => TurnDirection::SlightLeft,
            17 | 18 => TurnDirection::RampRight,
            19 | 20 => TurnDirection::RampLeft,
            21 => TurnDirection::Merge,
            26 | 27 => TurnDirection::Roundabout,
            _ => TurnDirection::Straight,
        }
    }

    /// Fallback inference from instruction text when a Valhalla response omits `type`.
    pub fn infer_from_instruction(instruction: &str) -> Self {
        let lower = instruction.to_lowercase();
        if lower.contains("u-turn") || lower.contains("u turn") {
            if lower.contains("right") {
                TurnDirection::UTurnRight
            } else {
                TurnDirection::UTurnLeft
            }
        } else if lower.contains("roundabout") || lower.contains("traffic circle") {
            TurnDirection::Roundabout
        } else if lower.contains("arrive") || lower.contains("destination") {
            TurnDirection::Arrive
        } else if lower.contains("sharp left") {
            TurnDirection::SharpLeft
        } else if lower.contains("sharp right") {
            TurnDirection::SharpRight
        } else if lower.contains("slight left") || lower.contains("bear left") || lower.contains("keep left") {
            TurnDirection::SlightLeft
        } else if lower.contains("slight right") || lower.contains("bear right") || lower.contains("keep right") {
            TurnDirection::SlightRight
        } else if lower.contains("ramp") && lower.contains("left") {
            TurnDirection::RampLeft
        } else if lower.contains("ramp") || lower.contains("exit") {
            TurnDirection::RampRight
        } else if lower.contains("turn left") || lower.starts_with("left ") {
            TurnDirection::Left
        } else if lower.contains("turn right") || lower.starts_with("right ") {
            TurnDirection::Right
        } else if lower.contains("merge") {
            TurnDirection::Merge
        } else if lower.starts_with("head ") || lower.starts_with("start ") || lower.starts_with("depart") {
            TurnDirection::Depart
        } else {
            TurnDirection::Straight
        }
    }

    /// Recommended safe cornering entry speed (km/h) for speed-adaptive deceleration advisories.
    pub fn safe_turn_speed_kph(&self, vehicle: VehicleProfile) -> Option<f64> {
        if matches!(vehicle, VehicleProfile::Walk | VehicleProfile::Run) {
            return None;
        }
        match self {
            TurnDirection::SharpLeft
            | TurnDirection::SharpRight
            | TurnDirection::UTurnLeft
            | TurnDirection::UTurnRight => Some(15.0),
            TurnDirection::Left | TurnDirection::Right | TurnDirection::Roundabout => Some(20.0),
            TurnDirection::SlightLeft
            | TurnDirection::SlightRight
            | TurnDirection::RampLeft
            | TurnDirection::RampRight => Some(35.0),
            TurnDirection::Arrive => Some(5.0),
            TurnDirection::Depart | TurnDirection::Straight | TurnDirection::Merge => None,
        }
    }

    /// Concise spoken phrase for the turn direction.
    pub fn spoken_label(&self) -> &'static str {
        match self {
            TurnDirection::Depart => "head out",
            TurnDirection::Straight => "continue straight",
            TurnDirection::SlightLeft => "bear left",
            TurnDirection::Left => "turn left",
            TurnDirection::SharpLeft => "sharp left turn",
            TurnDirection::SlightRight => "bear right",
            TurnDirection::Right => "turn right",
            TurnDirection::SharpRight => "sharp right turn",
            TurnDirection::UTurnLeft => "make a left U-turn",
            TurnDirection::UTurnRight => "make a right U-turn",
            TurnDirection::Roundabout => "enter the roundabout",
            TurnDirection::Merge => "merge ahead",
            TurnDirection::RampLeft => "take the left exit",
            TurnDirection::RampRight => "take the right exit",
            TurnDirection::Arrive => "arrive at destination",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouteManeuver {
    pub index: usize,
    pub direction: TurnDirection,
    pub instruction: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub street_name: Option<String>,
    pub lat: f64,
    pub lon: f64,
    pub begin_shape_index: usize,
    pub end_shape_index: usize,
    pub length_m: f64,
    pub time_s: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recommended_turn_speed_kph: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CueStage {
    Prepare,
    SlowDown,
    TurnNow,
    Arrived,
}

impl CueStage {
    pub fn as_str(&self) -> &'static str {
        match self {
            CueStage::Prepare => "prepare",
            CueStage::SlowDown => "slow_down",
            CueStage::TurnNow => "turn_now",
            CueStage::Arrived => "arrived",
        }
    }
}

/// Real-time upcoming turn state for hands-free voice cues and optional HUD/UI overlays.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpcomingTurn {
    pub maneuver_index: usize,
    pub direction: TurnDirection,
    pub instruction: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub street_name: Option<String>,
    pub distance_m: f64,
    pub eta_s: f64,
    pub turn_lat: f64,
    pub turn_lon: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recommended_speed_kph: Option<f64>,
    pub should_slow_down: bool,
    pub braking_distance_m: f64,
    pub wet_road_margin: bool,
    pub stage: CueStage,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deceleration_advisory: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub then_direction: Option<TurnDirection>,
}

/// Real-time upcoming scheduled stop state (e.g. Pharmacy, Flower Shop) along an active guided route.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpcomingStop {
    pub order: usize,
    pub name: String,
    pub category: String,
    pub distance_m: f64,
    pub eta_s: f64,
    pub lat: f64,
    pub lon: f64,
    pub stage: CueStage,
    pub total_stops: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouteCandidateSummary {
    pub candidate_id: String,
    pub profile_label: String,
    pub total_duration_min: f64,
    pub total_distance_km: f64,
    pub maneuver_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub key_roads: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avg_aqi: Option<f64>,
    pub score: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoded_polyline6: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanCompareRequest {
    pub plan_id: String,
    pub candidate_a: String,
    pub candidate_b: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanCompareResult {
    pub ok: bool,
    pub plan_id: String,
    pub candidate_a: String,
    pub candidate_b: String,
    pub duration_delta_min: f64,
    pub distance_delta_km: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aqi_delta: Option<f64>,
    pub shared_roads: Vec<String>,
    pub only_in_a_roads: Vec<String>,
    pub only_in_b_roads: Vec<String>,
    pub h3_overlap_pct: f64,
    pub peak_divergence_m: f64,
    pub summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanSelectRequest {
    pub plan_id: String,
    pub candidate_id: String,
    #[serde(default = "default_true")]
    pub start_guidance: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DisambiguationCandidate {
    pub option_id: String,
    pub name: String,
    pub category: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locality: Option<String>,
    pub lat: f64,
    pub lon: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub distance_km: Option<f64>,
    pub confidence: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DisambiguationPrompt {
    pub disambiguation_token: String,
    pub field: String,
    pub query: String,
    pub options: Vec<DisambiguationCandidate>,
    pub prompt: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolveDisambiguationRequest {
    pub disambiguation_token: String,
    pub option_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpatialResult {
    pub ok: bool,
    pub action: IntentAction,
    pub vehicle: VehicleProfile,
    pub feasible: bool,
    pub summary: String,
    pub total_duration_min: f64,
    pub total_distance_km: f64,
    pub eta_local: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recommended_depart_local: Option<String>,
    pub hazards_avoided: Vec<String>,
    pub selected_stops: Vec<SelectedStop>,
    pub next_maneuvers: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub maneuvers: Vec<RouteManeuver>,
    pub encoded_polyline6: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trips: Vec<TripLogEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub range_warning: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ambient: Option<AmbientContext>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<RouteCandidateSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disambiguation: Option<DisambiguationPrompt>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryOp {
    UpsertNote,
    AddAvoidRule,
    SetGeofence,
    Delete,
    List,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryMutation {
    pub op: MemoryOp,
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub rule_type: Option<String>,
    #[serde(default)]
    pub osm_id: Option<String>,
    #[serde(default)]
    pub lat: Option<f64>,
    #[serde(default)]
    pub lon: Option<f64>,
    #[serde(default)]
    pub polygon: Option<Vec<[f64; 2]>>,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub valid_hours: Option<String>,
    #[serde(default)]
    pub weight_delta: Option<f64>,
    #[serde(default)]
    pub eta_threshold_min: Option<i64>,
    #[serde(default)]
    pub min_speed_kph: Option<f64>,
    #[serde(default)]
    pub webhook_action: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OverlayEntry {
    pub id: String,
    pub target_label: String,
    pub osm_id: Option<String>,
    pub rule_type: String,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    pub h3_res9: Option<i64>,
    pub polygon_json: Option<String>,
    pub tags: Vec<String>,
    pub valid_hours: Option<String>,
    pub weight_delta: f64,
    pub note: String,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeofenceRule {
    pub rule_id: String,
    pub target_label: String,
    pub lat: f64,
    pub lon: f64,
    pub eta_threshold_min: i64,
    pub min_speed_kph: f64,
    pub webhook_action: String,
    pub enabled: bool,
    pub last_fired_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryResult {
    pub ok: bool,
    pub op: MemoryOp,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entries: Vec<OverlayEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub geofences: Vec<GeofenceRule>,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WatchOp {
    Set,
    Remove,
    List,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchCommand {
    pub op: WatchOp,
    #[serde(default)]
    pub watch_id: Option<String>,
    #[serde(default)]
    pub owner_module: Option<String>,
    #[serde(default)]
    pub categories: Vec<String>,
    #[serde(default)]
    pub max_detour_m: Option<i64>,
    #[serde(default)]
    pub ttl_s: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActiveWatch {
    pub watch_id: String,
    pub owner_module: String,
    pub categories: Vec<String>,
    pub max_detour_m: i64,
    pub expires_at: Option<i64>,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchResult {
    pub ok: bool,
    pub op: WatchOp,
    pub watches: Vec<ActiveWatch>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ImuSample {
    pub accel_z_peak_g: f64,
    pub gyro_z_dps: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetryFix {
    pub device_id: String,
    pub ts_unix_ms: i64,
    pub lat: f64,
    pub lon: f64,
    pub accuracy_m: f64,
    pub speed_mps: f64,
    pub heading_deg: f64,
    #[serde(default)]
    pub vehicle_hint: Option<VehicleProfile>,
    #[serde(default)]
    pub imu: Option<ImuSample>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum MotionState {
    #[default]
    Stationary,
    MovingGuided,
    MovingFreeRoam,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AmbientContext {
    pub motion_state: MotionState,
    pub vehicle: VehicleProfile,
    pub speed_kph: f64,
    pub heading_deg: f64,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    pub current_road: Option<String>,
    pub locality: Option<String>,
    pub nearest_landmark: Option<String>,
    pub destination_label: Option<String>,
    pub inferred_destination: bool,
    pub eta_min: Option<f64>,
    pub rain_hazard_active: bool,
    pub hands_free_recommended: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_turn: Option<UpcomingTurn>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_stop: Option<UpcomingStop>,
    pub updated_at: i64,
}

impl Default for AmbientContext {
    fn default() -> Self {
        Self {
            motion_state: MotionState::Stationary,
            vehicle: VehicleProfile::TwoWheeler,
            speed_kph: 0.0,
            heading_deg: 0.0,
            lat: None,
            lon: None,
            current_road: None,
            locality: None,
            nearest_landmark: None,
            destination_label: None,
            inferred_destination: false,
            eta_min: None,
            rain_hazard_active: false,
            hands_free_recommended: false,
            next_turn: None,
            next_stop: None,
            updated_at: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum AlertEventType {
    CorridorMatch,
    HazardAlert,
    TripInferred,
    GeofenceAction,
    NavigationCue,
    OffRoute,
}

impl AlertEventType {
    pub fn as_str(&self) -> &'static str {
        match self {
            AlertEventType::CorridorMatch => "CORRIDOR_MATCH",
            AlertEventType::HazardAlert => "HAZARD_ALERT",
            AlertEventType::TripInferred => "TRIP_INFERRED",
            AlertEventType::GeofenceAction => "GEOFENCE_ACTION",
            AlertEventType::NavigationCue => "NAVIGATION_CUE",
            AlertEventType::OffRoute => "OFF_ROUTE",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertUrgency {
    CriticalInterrupt,
    TimelyWindow,
    Deferrable,
    SilentLog,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpatialAlert {
    pub alert_id: String,
    pub event: AlertEventType,
    pub urgency: AlertUrgency,
    pub requires_action: bool,
    pub subject_id: String,
    pub title: String,
    pub summary: String,
    pub spoken_brief: String,
    pub created_at: i64,
    pub expires_at: i64,
    pub payload: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolutionAction {
    Approved,
    Rejected,
    Ignored,
    Expired,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlertResolution {
    #[serde(default)]
    pub alert_id: String,
    pub outcome: ResolutionAction,
    #[serde(default)]
    pub user_text: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolutionOutcome {
    pub ok: bool,
    pub alert_id: String,
    pub outcome: ResolutionAction,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_route: Option<SpatialResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OsmPoi {
    pub osm_id: String,
    pub name: String,
    pub category: String,
    pub raw_tags_json: String,
    pub lat: f64,
    pub lon: f64,
    pub h3_res9: i64,
    pub h3_res10: i64,
}

/// Named or ref-tagged linear OSM highway segment stored in `osm_roads`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OsmRoad {
    pub way_id: String,
    pub name: String,
    pub name_norm: String,
    pub ref_code: Option<String>,
    pub highway_class: String,
    pub locality: Option<String>,
    pub oneway: i8,
    pub bridge: bool,
    pub surface: Option<String>,
    pub lit: Option<bool>,
    pub min_lat: f64,
    pub max_lat: f64,
    pub min_lon: f64,
    pub max_lon: f64,
    pub centroid_lat: f64,
    pub centroid_lon: f64,
    pub length_m: f64,
    pub polyline6: String,
    pub h3_res9_mid: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebCacheEntry {
    pub osm_id: String,
    pub open_hours: Option<String>,
    pub rating: Option<f64>,
    pub phone: Option<String>,
    pub summary_json: String,
    pub source_url: Option<String>,
    pub fetched_at: i64,
    pub expires_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeocodeCacheEntry {
    pub query_norm: String,
    pub display_name: String,
    pub locality: Option<String>,
    pub lat: f64,
    pub lon: f64,
    pub fetched_at: i64,
    pub expires_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HabitTrip {
    pub trip_id: String,
    pub origin_h3_8: i64,
    pub dest_h3_8: i64,
    pub dest_label: String,
    pub weekday_mask: i64,
    pub time_bucket: i64,
    pub h3_res9_path: Vec<String>,
    pub trip_count: i64,
    pub last_seen_at: i64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct BoundingBox {
    pub min_lat: f64,
    pub min_lon: f64,
    pub max_lat: f64,
    pub max_lon: f64,
}

impl BoundingBox {
    pub fn from_points(points: &[(f64, f64)], margin_deg: f64) -> Option<Self> {
        let mut iter = points.iter();
        let &(first_lat, first_lon) = iter.next()?;
        let mut min_lat = first_lat;
        let mut max_lat = first_lat;
        let mut min_lon = first_lon;
        let mut max_lon = first_lon;
        for &(lat, lon) in iter {
            min_lat = min_lat.min(lat);
            max_lat = max_lat.max(lat);
            min_lon = min_lon.min(lon);
            max_lon = max_lon.max(lon);
        }
        Some(Self {
            min_lat: min_lat - margin_deg,
            min_lon: min_lon - margin_deg,
            max_lat: max_lat + margin_deg,
            max_lon: max_lon + margin_deg,
        })
    }

    pub fn contains(&self, lat: f64, lon: f64) -> bool {
        lat >= self.min_lat && lat <= self.max_lat && lon >= self.min_lon && lon <= self.max_lon
    }
}

/// Haversine distance in meters between two WGS84 points.
pub fn haversine_m(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    const EARTH_RADIUS_M: f64 = 6_371_000.0;
    let d_lat = (lat2 - lat1).to_radians();
    let d_lon = (lon2 - lon1).to_radians();
    let r_lat1 = lat1.to_radians();
    let r_lat2 = lat2.to_radians();
    let a = (d_lat / 2.0).sin().powi(2) + r_lat1.cos() * r_lat2.cos() * (d_lon / 2.0).sin().powi(2);
    let c = 2.0 * a.sqrt().atan2((1.0 - a).sqrt());
    EARTH_RADIUS_M * c
}

/// Signed along-track projection in meters of `(target)` relative to `(origin)` along `heading_deg`
/// (0 = North, 90 = East). Positive = ahead, negative = behind.
pub fn signed_along_track_m(
    origin_lat: f64,
    origin_lon: f64,
    heading_deg: f64,
    target_lat: f64,
    target_lon: f64,
) -> f64 {
    let meters_per_deg_lat = 111_320.0;
    let meters_per_deg_lon = 111_320.0 * origin_lat.to_radians().cos().max(0.01);
    let dy_north = (target_lat - origin_lat) * meters_per_deg_lat;
    let dx_east = (target_lon - origin_lon) * meters_per_deg_lon;
    let rad = heading_deg.to_radians();
    dy_north * rad.cos() + dx_east * rad.sin()
}

/// Bearing in degrees clockwise from true North (0..360).
pub fn bearing_deg(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let phi1 = lat1.to_radians();
    let phi2 = lat2.to_radians();
    let d_lon = (lon2 - lon1).to_radians();
    let y = d_lon.sin() * phi2.cos();
    let x = phi1.cos() * phi2.sin() - phi1.sin() * phi2.cos() * d_lon.cos();
    (y.atan2(x).to_degrees() + 360.0) % 360.0
}

/// Project a point forward from `(lat, lon)` along `heading_deg` by `distance_m` meters.
pub fn project_point(lat: f64, lon: f64, heading_deg: f64, distance_m: f64) -> (f64, f64) {
    let meters_per_deg_lat = 111_320.0;
    let meters_per_deg_lon = 111_320.0 * lat.to_radians().cos().max(0.01);
    let rad = heading_deg.to_radians();
    (
        lat + (distance_m * rad.cos()) / meters_per_deg_lat,
        lon + (distance_m * rad.sin()) / meters_per_deg_lon,
    )
}

/// Minimum perpendicular distance in meters from `(lat, lon)` to a polyline of `(lat, lon)` points.
pub fn point_to_polyline_distance_m(lat: f64, lon: f64, poly: &[(f64, f64)]) -> f64 {
    if poly.is_empty() {
        return f64::INFINITY;
    }
    if poly.len() == 1 {
        return haversine_m(lat, lon, poly[0].0, poly[0].1);
    }
    let meters_per_deg_lat = 111_320.0;
    let meters_per_deg_lon = 111_320.0 * lat.to_radians().cos().max(0.01);
    let mut best = f64::INFINITY;
    for seg in poly.windows(2) {
        let (a_lat, a_lon) = seg[0];
        let (b_lat, b_lon) = seg[1];
        let ax = (a_lon - lon) * meters_per_deg_lon;
        let ay = (a_lat - lat) * meters_per_deg_lat;
        let bx = (b_lon - lon) * meters_per_deg_lon;
        let by = (b_lat - lat) * meters_per_deg_lat;
        let abx = bx - ax;
        let aby = by - ay;
        let len_sq = abx * abx + aby * aby;
        let t = if len_sq <= 1e-9 {
            0.0
        } else {
            (-(ax * abx + ay * aby) / len_sq).clamp(0.0, 1.0)
        };
        let cx = ax + t * abx;
        let cy = ay + t * aby;
        let dist = (cx * cx + cy * cy).sqrt();
        if dist < best {
            best = dist;
        }
    }
    best
}
