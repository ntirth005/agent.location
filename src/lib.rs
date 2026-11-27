pub mod config;
pub mod executor;
pub mod feeds;
pub mod geofence;
pub mod http_api;
pub mod memory;
pub mod navigation;
pub mod ports;
pub mod radar;
pub mod sinks;
pub mod telemetry;
pub mod types;
pub mod valhalla;
pub mod vrp;

pub use config::AppConfig;
pub use executor::{ActiveGuidedRoute, InferredDestination, LocationEngine};
pub use http_api::build_router;
pub use memory::{
    MemoryStore, cell_to_i64, corridor_hash, i64_to_cell, lat_lon_to_h3_i64,
    lat_lon_to_h3_res8_i64,
};
pub use navigation::{
    BrakingEnvelope, NavigationCueTrigger, compute_braking_envelope, evaluate_upcoming_turn,
};
pub use ports::{EngineError, EventSink, deterministic_alert_id};
pub use radar::{
    RadarHandle, infer_habit_destination, project_dead_reckoning_fix,
    project_free_roam_cone_h3_res9,
};
pub use sinks::{
    AlertStatus, BufferedAlert, CompositeSink, EventBufferSink, LogWebhookSink, OutboundEnvelope,
};
pub use valhalla::{ValhallaClient, decode_polyline6, encode_polyline6, sample_polyline_h3_res9};
pub use vrp::{
    DEFAULT_STOP_SERVICE_MIN, VrpSolution, VrpStop, geojson_isochrone_to_h3_res9, solve_vrp,
};
