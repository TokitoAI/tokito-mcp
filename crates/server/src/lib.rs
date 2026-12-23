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

use axum::body::{Body, Bytes};
use axum::extract::{FromRequest, Request, State};
use axum::http::{header, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::Router;
use error::AppError;
use state::AppState;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tower::{Layer, ServiceBuilder, ServiceExt};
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

/// Budget for one MCP tool call. It is shorter than `REQUEST_TIMEOUT` because a
/// sessionless call sends no response headers until the tool is done: the tool
/// error has to arrive before the HTTP timeout answers an empty 408.
const TOOL_CALL_TIMEOUT: Duration = Duration::from_millis(4500);

/// Maximum requests in flight across REST and `/mcp` together. The next one is
/// answered 503 at once, so a burst never waits without bound. `/v1/health` is
/// not counted, and exact-model requests have a cap of their own.
pub const MAX_CONCURRENT_REQUESTS: usize = 64;

/// Maximum `/v1/footprint-models` requests in flight. They wait on an upstream
/// fetch, so a stalled upstream must fill this cap and not the one above.
pub const MAX_CONCURRENT_MODEL_REQUESTS: usize = 64;

/// Maximum `/mcp` request bodies being read at once. They are read before a
/// request slot is taken, so slow uploads cannot fill the cap above.
pub const MAX_CONCURRENT_BODY_READS: usize = 256;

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
/// Exact model downloads have a separate bounded timeout to accommodate their
/// pinned upstream fetch.
pub fn build_app_with_config(state: AppState, cfg: ServerConfig) -> Router {
    let mcp_service = ServiceBuilder::new()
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

    let rest = rest::routes()
        .with_state(state)
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            REQUEST_TIMEOUT,
        ))
        .merge(rest::model_routes().layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            Duration::from_secs(14),
        )));

    // Add every route here, inside `guard`.
    let routes = Router::new()
        .merge(rest)
        .merge(landing::routes())
        .nest_service("/mcp", mcp_service);
    guard(routes, &cfg.allowed_origins)
}

/// The body limit, concurrency cap and CORS that every route gets. A route
/// added to the returned router would have none of them.
fn guard(routes: Router, allowed_origins: &[String]) -> Router {
    let gates = Gates {
        slots: Arc::new(Semaphore::new(MAX_CONCURRENT_REQUESTS)),
        models: Arc::new(Semaphore::new(MAX_CONCURRENT_MODEL_REQUESTS)),
        reads: Arc::new(Semaphore::new(MAX_CONCURRENT_BODY_READS)),
    };
    // The last layer is the outermost.
    let router = routes
        .layer(middleware::from_fn_with_state(gates, limit))
        .layer(RequestBodyLimitLayer::new(BODY_LIMIT_BYTES));
    if allowed_origins.is_empty() {
        return router;
    }
    router.layer(middleware::from_fn_with_state(
        cors_layer(allowed_origins),
        cors_outside_mcp,
    ))
}

fn is_mcp(path: &str) -> bool {
    path == "/mcp" || path.starts_with("/mcp/")
}

#[derive(Clone)]
struct Gates {
    slots: Arc<Semaphore>,
    models: Arc<Semaphore>,
    reads: Arc<Semaphore>,
}

/// A place under one of the request caps, freed when the last copy drops.
/// It rides in the request's extensions so that an MCP tool call, which runs
/// after its response headers are sent, can keep it.
#[derive(Clone)]
pub(crate) struct Slot {
    _permit: Arc<OwnedSemaphorePermit>,
}

/// Take a process-wide request slot, or answer 503.
async fn limit(State(gates): State<Gates>, mut request: Request, next: Next) -> Response {
    // Docker's health check must answer however busy the server is.
    if request.uri().path() == "/v1/health" {
        return next.run(request).await;
    }
    if request.method() == Method::POST && is_mcp(request.uri().path()) {
        request = match read_body(&gates.reads, request).await {
            Ok(request) => request,
            Err(refused) => return refused,
        };
    }
    let cap = if request.uri().path().starts_with("/v1/footprint-models/") {
        gates.models
    } else {
        gates.slots
    };
    let Ok(slot) = cap.try_acquire_owned() else {
        // `/mcp` gets this REST-shaped body too, not a JSON-RPC error: the
        // message is never parsed, and clients go by the HTTP status.
        return AppError::Overloaded.into_response();
    };
    let slot = Slot {
        _permit: Arc::new(slot),
    };
    request.extensions_mut().insert(slot.clone());
    let response = next.run(request).await;
    // Freed at response headers, so no response body or event stream holds a
    // slot. rmcp keeps a copy with the message until its handler ends: briefly,
    // except for a tool call, which `TOOL_CALL_TIMEOUT` bounds.
    drop(slot);
    response
}

/// Receive a whole `/mcp` message, under a deadline, before it takes a slot.
async fn read_body(reads: &Semaphore, request: Request) -> Result<Request, Response> {
    let Ok(_read) = reads.try_acquire() else {
        return Err(AppError::Overloaded.into_response());
    };
    let (parts, body) = request.into_parts();
    let whole = Request::from_parts(parts.clone(), body);
    match tokio::time::timeout(REQUEST_TIMEOUT, Bytes::from_request(whole, &())).await {
        Ok(Ok(bytes)) => Ok(Request::from_parts(parts, Body::from(bytes))),
        // 413 past the body limit.
        Ok(Err(rejected)) => Err(rejected.into_response()),
        Err(_) => Err(StatusCode::REQUEST_TIMEOUT.into_response()),
    }
}

/// CORS everywhere but `/mcp`, whose service does its own `Origin` validation.
/// It wraps the cap, so a browser can read a 503.
async fn cors_outside_mcp(State(cors): State<CorsLayer>, request: Request, next: Next) -> Response {
    if is_mcp(request.uri().path()) {
        return next.run(request).await;
    }
    match cors.layer(next).oneshot(request).await {
        Ok(response) => response.into_response(),
        Err(never) => match never {},
    }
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
        .expose_headers([header::RETRY_AFTER])
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;

    #[tokio::test]
    async fn guard_covers_whatever_route_it_is_given() {
        let routes = Router::new().route("/later", get(std::future::pending::<()>));
        let app = guard(routes, &[]);
        let call = |path: &str, length: usize| {
            let request = Request::builder()
                .uri(path)
                .header(header::CONTENT_LENGTH, length)
                .body(Body::empty())
                .unwrap();
            let answer = app.clone().oneshot(request);
            tokio::time::timeout(Duration::from_secs(2), answer)
        };
        let status = |response: Result<Result<Response, _>, _>| {
            response.expect("no answer in time").unwrap().status()
        };

        assert_eq!(status(call("/nope", 0).await), StatusCode::NOT_FOUND);
        let too_long = call("/later", BODY_LIMIT_BYTES + 1).await;
        assert_eq!(status(too_long), StatusCode::PAYLOAD_TOO_LARGE);

        // Each takes its slot on the first poll and keeps it until dropped.
        let mut held = Vec::new();
        for _ in 0..MAX_CONCURRENT_REQUESTS {
            let mut call = Box::pin(call("/later", 0));
            assert!(futures::poll!(&mut call).is_pending());
            held.push(call);
        }
        let mut next = Box::pin(call("/later", 0));
        let std::task::Poll::Ready(refused) = futures::poll!(&mut next) else {
            panic!("a route got past the cap");
        };
        assert_eq!(status(refused), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn stalled_model_requests_fill_only_their_own_cap() {
        let routes = Router::new()
            .route(
                "/v1/footprint-models/{lib}/{name}",
                get(std::future::pending::<()>),
            )
            .route("/later", get(std::future::pending::<()>));
        let app = guard(routes, &[]);
        let call = |path: &str| {
            let request = Request::builder().uri(path).body(Body::empty()).unwrap();
            Box::pin(app.clone().oneshot(request))
        };
        let model = "/v1/footprint-models/Device/R.step";

        let mut held = Vec::new();
        for _ in 0..MAX_CONCURRENT_MODEL_REQUESTS {
            let mut call = call(model);
            assert!(futures::poll!(&mut call).is_pending());
            held.push(call);
        }
        let mut next = call(model);
        let std::task::Poll::Ready(Ok(refused)) = futures::poll!(&mut next) else {
            panic!("a model request got past its cap");
        };
        assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(refused.headers()[header::RETRY_AFTER], "1");

        // Every shared slot is still free.
        for _ in 0..MAX_CONCURRENT_REQUESTS {
            let mut call = call("/later");
            assert!(futures::poll!(&mut call).is_pending());
            held.push(call);
        }
    }
}
