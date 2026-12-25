#![recursion_limit = "256"] // the tool declarations are one large `json!`

pub mod agent_link;
pub mod board;
pub mod clock;
pub mod config;
pub mod executor;
pub mod feeds;
pub mod geofence;
pub mod http_api;
pub mod memory;
pub mod navigation;
pub mod osm_json;
pub mod ports;
pub mod radar;
pub mod road_source;
pub mod router;
pub mod agent_sink;
pub mod sinks;
pub mod telemetry;
pub mod types;
pub mod valhalla;
pub mod vrp;
pub mod workbench;

pub use agent_link::{
    AgentLinkServer, AuthorizationLevel, CallContext, CallerKind, PidLock, build_agent_card,
    ensure_runtime_dir, resolve_runtime_dir, validate_agent_card,
};
pub use board::{BoardClient, build_board_set_many_payload};
pub use config::AppConfig;
pub use executor::{
    ActiveGuidedRoute, CachedCandidate, CachedPlan, InferredDestination, LocationEngine, PlanCache,
    compare_cached_candidates,
};
pub use http_api::{allow_origins, build_router};
pub use memory::{
    MemoryStore, cell_to_i64, corridor_hash, i64_to_cell, lat_lon_to_h3_i64,
    lat_lon_to_h3_res8_i64,
};
pub use navigation::{
    BrakingEnvelope, NavigationCueTrigger, compute_braking_envelope, cumulative_polyline_distances,
    evaluate_upcoming_turn, project_along_polyline_windowed,
};
pub use ports::{EngineError, EventSink, deterministic_alert_id};
pub use radar::{
    RadarHandle, infer_habit_destination, project_dead_reckoning_fix,
    project_free_roam_cone_h3_res9,
};
pub use agent_sink::{
    AgentEventSink, build_agent_interaction_envelope, build_withdraw_interaction_envelope,
    send_agent_offer,
};
pub use sinks::{
    AlertStatus, BufferedAlert, CompositeSink, EventBufferSink, LogWebhookSink, OutboundEnvelope,
};
pub use types::{
    DisambiguationCandidate, DisambiguationPrompt, OsmRoad, PlanCompareRequest, PlanCompareResult,
    PlanSelectRequest, ResolveDisambiguationRequest, RouteCandidateSummary, RoutePreference,
    RouteWaypoint, WaypointKind,
};
pub use router::EmbeddedRouter;
pub use valhalla::{
    RoutingBackend, RoutingClient, ValhallaClient, decode_polyline6, encode_polyline6,
    sample_polyline_h3_res9,
};
pub use vrp::{
    DEFAULT_STOP_SERVICE_MIN, VrpSolution, VrpStop, geojson_isochrone_to_h3_res9, solve_vrp,
    solve_vrp_with_prereqs,
};
