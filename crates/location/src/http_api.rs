use std::sync::Arc;

use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::trace::TraceLayer;

use crate::executor::LocationEngine;
use crate::ports::{EngineError, EventSink};
use crate::sinks::{BufferedAlert, EventBufferSink};
use crate::telemetry::{post_telemetry, ws_telemetry};
use crate::types::{
    AlertResolution, AmbientContext, MemoryMutation, MemoryResult, PlanCompareRequest,
    PlanCompareResult, PlanSelectRequest, ResolutionOutcome, ResolveDisambiguationRequest,
    SpatialIntent, SpatialResult, WatchCommand, WatchResult,
};

pub struct HttpState<S: EventSink> {
    pub engine: Arc<LocationEngine<S>>,
    pub event_buffer: Arc<EventBufferSink>,
    pub bearer_token: String,
}

/// Maps `EngineError` strictly to the standardized HTTP status codes in Doc 02 §4.
pub struct ApiError(pub EngineError);

impl From<EngineError> for ApiError {
    fn from(err: EngineError) -> Self {
        Self(err)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, message) = match self.0 {
            EngineError::BadArgs(msg) => (StatusCode::BAD_REQUEST, msg),
            EngineError::Refused(msg) => (StatusCode::FORBIDDEN, msg),
            EngineError::NotFound(msg) => (StatusCode::NOT_FOUND, msg),
            EngineError::Unavailable(msg) => (StatusCode::SERVICE_UNAVAILABLE, msg),
            EngineError::Internal(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
        };
        (status, Json(json!({ "ok": false, "error": message }))).into_response()
    }
}

/// Lets web pages on other addresses call this server. `origins` is a comma-separated list such as
/// `https://my-app.example`, or `*` for any; empty changes nothing. The access token is still
/// required, and it travels in a header, so another site cannot borrow a visitor's login.
pub fn allow_origins(router: Router, origins: &str) -> Router {
    use axum::http::{HeaderName, HeaderValue, Method, header};
    use tower_http::cors::{AllowOrigin, CorsLayer};

    let list: Vec<&str> =
        origins.split(',').map(|o| o.trim().trim_end_matches('/')).filter(|o| !o.is_empty()).collect();
    if list.is_empty() {
        return router;
    }
    let allowed = if list.contains(&"*") {
        AllowOrigin::any()
    } else {
        AllowOrigin::list(list.iter().filter_map(|o| HeaderValue::from_str(o).ok()))
    };
    router.layer(
        CorsLayer::new()
            .allow_origin(allowed)
            .allow_methods([Method::GET, Method::POST])
            .allow_headers([
                header::AUTHORIZATION,
                header::CONTENT_TYPE,
                HeaderName::from_static("x-session-id"),
            ])
            .max_age(std::time::Duration::from_secs(3600)),
    )
}

/// Build the complete Axum 0.8 standalone HTTP + WebSocket router.
pub fn build_router<S: EventSink>(
    engine: Arc<LocationEngine<S>>,
    event_buffer: Arc<EventBufferSink>,
) -> Router {
    let bearer_token = engine.config().server.bearer_token.clone();
    let state = Arc::new(HttpState {
        engine,
        event_buffer,
        bearer_token,
    });

    let protected = Router::new()
        .route("/v1/execute", post(post_execute::<S>))
        .route("/v1/plan/compare", post(post_plan_compare::<S>))
        .route("/v1/plan/select", post(post_plan_select::<S>))
        .route("/v1/plan/disambiguate", post(post_plan_disambiguate::<S>))
        .route("/v1/memory", post(post_memory::<S>))
        .route("/v1/watches", post(post_watches::<S>))
        .route("/v1/snapshot", get(get_snapshot::<S>))
        .route("/v1/events", get(get_events::<S>))
        .route("/v1/events/{alert_id}/resolve", post(post_resolve_alert::<S>))
        .route("/v1/telemetry", post(post_telemetry::<S>))
        .route("/v1/telemetry/ws", get(ws_telemetry::<S>))
        .layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            require_bearer_auth::<S>,
        ));

    Router::new()
        .route("/health", get(get_health::<S>))
        .merge(protected)
        .layer(RequestBodyLimitLayer::new(1024 * 1024))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

async fn require_bearer_auth<S: EventSink>(
    State(state): State<Arc<HttpState<S>>>,
    req: Request,
    next: Next,
) -> Response {
    let provided = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "));

    let Some(token) = provided else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "ok": false, "error": "missing or malformed Authorization Bearer token" })),
        )
            .into_response();
    };

    let expected = state.bearer_token.as_bytes();
    let actual = token.as_bytes();
    let authorized = expected.len() == actual.len() && bool::from(expected.ct_eq(actual));
    if !authorized {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "ok": false, "error": "invalid bearer token" })),
        )
            .into_response();
    }

    next.run(req).await
}

/// `GET /health` — Unauthenticated liveness & dependency status check.
async fn get_health<S: EventSink>(State(state): State<Arc<HttpState<S>>>) -> Json<Value> {
    let valhalla = state.engine.valhalla_healthy().await;
    let pois_loaded = state.engine.memory().count_pois().await.unwrap_or(0);
    Json(json!({
        "status": "ok",
        "valhalla": valhalla,
        "pois_loaded": pois_loaded
    }))
}

async fn post_execute<S: EventSink>(
    State(state): State<Arc<HttpState<S>>>,
    Json(intent): Json<SpatialIntent>,
) -> Result<Json<SpatialResult>, ApiError> {
    let res = state.engine.execute(intent).await?;
    Ok(Json(res))
}

async fn post_plan_compare<S: EventSink>(
    State(state): State<Arc<HttpState<S>>>,
    Json(req): Json<PlanCompareRequest>,
) -> Result<Json<PlanCompareResult>, ApiError> {
    let res = state.engine.compare_candidates(req)?;
    Ok(Json(res))
}

async fn post_plan_select<S: EventSink>(
    State(state): State<Arc<HttpState<S>>>,
    Json(req): Json<PlanSelectRequest>,
) -> Result<Json<SpatialResult>, ApiError> {
    let res = state.engine.select_candidate(req)?;
    Ok(Json(res))
}

async fn post_plan_disambiguate<S: EventSink>(
    State(state): State<Arc<HttpState<S>>>,
    Json(req): Json<ResolveDisambiguationRequest>,
) -> Result<Json<SpatialResult>, ApiError> {
    let res = state.engine.resolve_disambiguation(req).await?;
    Ok(Json(res))
}

async fn post_memory<S: EventSink>(
    State(state): State<Arc<HttpState<S>>>,
    headers: HeaderMap,
    Json(cmd): Json<MemoryMutation>,
) -> Result<Json<MemoryResult>, ApiError> {
    let allow_writes = headers
        .get("x-allow-persistent-writes")
        .and_then(|v| v.to_str().ok())
        .map(|s| {
            let v = s.trim();
            !(v.eq_ignore_ascii_case("false") || v == "0")
        })
        .unwrap_or(true);

    let res = state.engine.mutate_memory(cmd, allow_writes).await?;
    Ok(Json(res))
}

async fn post_watches<S: EventSink>(
    State(state): State<Arc<HttpState<S>>>,
    Json(cmd): Json<WatchCommand>,
) -> Result<Json<WatchResult>, ApiError> {
    let res = state.engine.sync_watch(cmd).await?;
    Ok(Json(res))
}

async fn get_snapshot<S: EventSink>(
    State(state): State<Arc<HttpState<S>>>,
) -> Json<AmbientContext> {
    Json(state.engine.ambient_snapshot().await)
}

async fn get_events<S: EventSink>(
    State(state): State<Arc<HttpState<S>>>,
) -> Json<Vec<BufferedAlert>> {
    Json(state.event_buffer.list())
}

async fn post_resolve_alert<S: EventSink>(
    State(state): State<Arc<HttpState<S>>>,
    Path(alert_id): Path<String>,
    Json(mut res): Json<AlertResolution>,
) -> Result<Json<ResolutionOutcome>, ApiError> {
    res.alert_id = alert_id.clone();
    let outcome = state.engine.resolve_alert(res).await?;
    state.event_buffer.mark_resolved(&alert_id);
    Ok(Json(outcome))
}
