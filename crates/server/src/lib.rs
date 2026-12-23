//! tokito-mcp-server — library surface used by `main.rs` and integration tests.
//!
//! Holds the axum router assembly. Keeping it in a library makes the same
//! routes testable end-to-end without binding a TCP port.

pub mod error;
pub mod generated_api;
mod landing;
pub mod mcp;
pub mod part_offer_query;
pub mod pool;
pub mod rest;
pub mod state;

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Request, State};
use axum::http::{header, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::Router;
use error::AppError;
use state::AppState;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tower::ServiceBuilder;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::timeout::TimeoutLayer;

/// Largest request body either face accepts. Every REST endpoint is a GET and
/// an MCP message is one small JSON-RPC call.
pub const BODY_LIMIT_BYTES: usize = 64 * 1024;

/// Wall-clock budget for any one request. SQLite read-only mmap queries are
/// sub-millisecond; FTS5 on hostile input can spend seconds. 5s is generous
/// without leaving room for a head-of-line attack.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum requests in flight across REST and `/mcp` together. The next one is
/// answered 503 at once, so a burst never waits without bound. `/v1/health` is
/// not counted.
pub const MAX_CONCURRENT_REQUESTS: usize = 64;

/// Default cap on concurrent MCP sessions (see `ServerConfig::max_sessions`).
pub const DEFAULT_MAX_SESSIONS: usize = 256;

/// Network-exposure config plumbed from the CLI / env (see `main.rs`).
///
/// Both faces are public-facing, so each guards a different vector:
/// `allowed_hosts` is the MCP DNS-rebinding `Host` allowlist; `allowed_origins`
/// gates browser `Origin` (MCP `Origin` validation + the REST CORS layer);
/// `max_sessions` bounds the MCP session map against an `initialize`-loop DoS.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// MCP `Host` authorities. `None` keeps rmcp's safe default (loopback only);
    /// `Some(list)` overrides it — public deployments set their real host(s).
    pub allowed_hosts: Option<Vec<String>>,
    /// Browser origins allowed for REST CORS *and* MCP `Origin` validation.
    /// Empty = no CORS layer and MCP `Origin` checking stays disabled.
    pub allowed_origins: Vec<String>,
    /// Maximum concurrent MCP sessions; `create_session` past this is rejected.
    pub max_sessions: usize,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            allowed_hosts: None,
            allowed_origins: Vec::new(),
            max_sessions: DEFAULT_MAX_SESSIONS,
        }
    }
}

/// Build the router with default exposure config (loopback-only MCP host
/// allowlist, no CORS). Convenience for tests and local runs.
pub fn build_app(state: AppState) -> Router {
    build_app_with_config(state, ServerConfig::default())
}

/// Build the fully-assembled router with both REST and MCP faces.
///
/// The concurrency cap and the body limit cover both faces. Exact model
/// downloads have a separate bounded timeout to accommodate their pinned
/// upstream fetch. CORS is applied to the REST face only, outside the cap, so a
/// browser can read a 503; the MCP service does its own `Origin` validation.
pub fn build_app_with_config(state: AppState, cfg: ServerConfig) -> Router {
    let slots = Arc::new(Semaphore::new(MAX_CONCURRENT_REQUESTS));
    // rmcp enforces `BODY_LIMIT_BYTES` itself on `/mcp` (see
    // `mcp::build_mcp_service`), answering 413 with or without a declared length.
    let mcp_service = ServiceBuilder::new()
        .layer(middleware::from_fn_with_state(slots.clone(), limit))
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            REQUEST_TIMEOUT,
        ))
        .service(mcp::build_mcp_service(
            state.clone(),
            cfg.allowed_hosts.clone(),
            cfg.allowed_origins.clone(),
            cfg.max_sessions,
        ));

    let mut rest = rest::routes()
        .with_state(state)
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            REQUEST_TIMEOUT,
        ))
        .merge(rest::model_routes().layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            Duration::from_secs(14),
        )))
        .layer(RequestBodyLimitLayer::new(BODY_LIMIT_BYTES))
        .layer(middleware::from_fn_with_state(slots, limit));
    if !cfg.allowed_origins.is_empty() {
        rest = rest.layer(cors_layer(&cfg.allowed_origins));
    }

    Router::new()
        .merge(rest)
        .merge(landing::routes())
        .nest_service("/mcp", mcp_service)
}

/// One of the `MAX_CONCURRENT_REQUESTS` slots, freed when the last copy drops.
/// It rides in the request's extensions so that an MCP tool call, which runs
/// after its response headers are sent, can keep it.
#[derive(Clone)]
pub(crate) struct Slot {
    _permit: Arc<OwnedSemaphorePermit>,
}

/// Take one of the process-wide request slots, or answer 503.
async fn limit(State(slots): State<Arc<Semaphore>>, mut request: Request, next: Next) -> Response {
    // Docker's health check must answer however busy the server is.
    if request.uri().path() == "/v1/health" {
        return next.run(request).await;
    }
    let Ok(slot) = slots.try_acquire_owned() else {
        return AppError::Overloaded.into_response();
    };
    // Freed at response headers, so no response body or event stream holds a slot; only a running tool call keeps its copy longer.
    let slot = Slot {
        _permit: Arc::new(slot),
    };
    request.extensions_mut().insert(slot.clone());
    let response = next.run(request).await;
    drop(slot);
    response
}

/// CORS for the REST face. REST is read-only (GET), so we allow only GET and the
/// `Content-Type` header, scoped to the configured origins. Unparseable origin
/// entries are dropped (a misconfig narrows access rather than widening it).
fn cors_layer(origins: &[String]) -> CorsLayer {
    let list: Vec<HeaderValue> = origins.iter().filter_map(|o| o.parse().ok()).collect();
    CorsLayer::new()
        .allow_origin(AllowOrigin::list(list))
        .allow_methods([Method::GET])
        .allow_headers([header::CONTENT_TYPE])
}
