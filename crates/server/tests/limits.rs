//! Server-hardening regression tests — body limits, request timeout,
//! concurrency cap, and per-arg length validation.
//!
//! These guard against the v0.1.0 audit findings (CRIT-2, CRIT-3, and the
//! shallow arg validation on the MCP face).

use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use axum::{
    body::{Body, Bytes},
    http::{header, Request, Response, StatusCode},
    Router,
};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokito_mcp_server::{
    build_app, build_app_with_config, pool::Pool, ServerConfig, BODY_LIMIT_BYTES,
    MAX_CONCURRENT_BODY_READS, MAX_CONCURRENT_REQUESTS, REQUEST_TIMEOUT,
};
use tower::ServiceExt;

mod common;

async fn rest_get(uri: &str) -> (StatusCode, Value) {
    let app = build_app(common::fixture_app_state());
    let resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(uri)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let json = serde_json::from_slice(&body).unwrap_or(Value::Null);
    (status, json)
}

#[tokio::test]
async fn search_with_oversize_query_returns_400() {
    let q = "a".repeat(300);
    let (status, v) = rest_get(&format!("/v1/search?q={q}")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "bad_request");
}

#[tokio::test]
async fn search_with_oversize_lib_returns_400() {
    let lib = "x".repeat(100);
    let (status, v) = rest_get(&format!("/v1/search?q=ok&lib={lib}")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "bad_request");
}

#[tokio::test]
async fn get_symbol_with_oversize_name_returns_400() {
    let name = "x".repeat(200);
    let (status, v) = rest_get(&format!("/v1/symbols/Device/{name}")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "bad_request");
}

#[tokio::test]
async fn list_symbols_limit_caps_at_200() {
    // Asking for 5000 must clamp to 200.
    let (status, v) = rest_get("/v1/libraries/Device/symbols?limit=5000").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["limit"], 200);
}

#[tokio::test]
async fn compatible_with_oversize_fp_pattern_returns_400() {
    let pat = "p".repeat(100);
    let (status, v) = rest_get(&format!("/v1/compatible?fp_pattern={pat}")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "bad_request");
}

/// An `initialize` request padded with whitespace to `len` bytes.
fn padded_initialize(len: usize) -> Vec<u8> {
    let mut body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "limits", "version": "0" }
        }
    })
    .to_string()
    .into_bytes();
    body.resize(len, b' ');
    body
}

fn mcp_post(session: Option<&str>, body: Body) -> Request<Body> {
    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("host", "localhost")
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream");
    if let Some(session) = session {
        req = req.header("mcp-session-id", session);
    }
    req.body(body).unwrap()
}

#[tokio::test]
async fn body_limit_is_64_kib_on_mcp() {
    assert_eq!(BODY_LIMIT_BYTES, 64 * 1024);
    let app = build_app(common::fixture_app_state());
    for (len, fits) in [(BODY_LIMIT_BYTES, true), (BODY_LIMIT_BYTES + 1, false)] {
        // With a declared length, and streamed without one.
        for declared in [true, false] {
            let bytes = padded_initialize(len);
            let mut req = mcp_post(None, Body::empty());
            if declared {
                req.headers_mut().insert(header::CONTENT_LENGTH, len.into());
                *req.body_mut() = Body::from(bytes);
            } else {
                let chunk = Ok::<_, std::io::Error>(Bytes::from(bytes));
                *req.body_mut() = Body::from_stream(futures::stream::iter([chunk]));
            }
            let status = app.clone().oneshot(req).await.unwrap().status();
            let expected = if fits {
                StatusCode::OK
            } else {
                StatusCode::PAYLOAD_TOO_LARGE
            };
            assert_eq!(status, expected, "len {len}, declared {declared}");
        }
    }
}

async fn get(app: &Router, uri: &str) -> Response<Body> {
    let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
    app.clone().oneshot(req).await.unwrap()
}

async fn assert_overloaded(app: &Router) {
    let resp = get(app, "/v1/libraries").await;
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(resp.headers()[header::RETRY_AFTER], "1");
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["error"]["code"], "overloaded");
}

/// Occupy every connection until the returned senders drop.
async fn block_pool(pool: &Pool) -> Vec<std::sync::mpsc::Sender<()>> {
    let (inside, mut entered) = mpsc::unbounded_channel();
    let mut releases = Vec::new();
    for _ in 0..pool.size() {
        let (release, released) = std::sync::mpsc::channel::<()>();
        let (pool, inside) = (pool.clone(), inside.clone());
        releases.push(release);
        tokio::spawn(async move {
            pool.run(move |_| {
                inside.send(()).unwrap();
                let _ = released.recv();
            })
            .await
        });
        tokio::time::timeout(STUCK, entered.recv())
            .await
            .expect("a connection never came free");
    }
    releases
}

type Pending = Pin<Box<dyn Future<Output = Result<Response<Body>, Infallible>>>>;

/// Send `count` requests and poll each once, so it is inside the server and
/// stays there, unfinished, until dropped.
async fn hold(app: &Router, count: usize, request: impl Fn() -> Request<Body>) -> Vec<Pending> {
    let mut held = Vec::new();
    for n in 0..count {
        let mut call: Pending = Box::pin(app.clone().oneshot(request()));
        assert!(
            futures::poll!(&mut call).is_pending(),
            "request {n} of {count} was answered at once"
        );
        held.push(call);
    }
    held
}

fn get_libraries() -> Request<Body> {
    Request::builder()
        .uri("/v1/libraries")
        .body(Body::empty())
        .unwrap()
}

/// Fill every slot with REST requests. The pool must already be blocked.
async fn fill_slots(app: &Router) -> Vec<Pending> {
    hold(app, MAX_CONCURRENT_REQUESTS, get_libraries).await
}

/// A `/mcp` POST whose body never arrives.
fn stalled_upload() -> Request<Body> {
    let body = futures::stream::pending::<Result<Bytes, std::io::Error>>();
    mcp_post(None, Body::from_stream(body))
}

/// The response, failing the test rather than waiting for one that is stuck.
async fn answer(app: &Router, request: Request<Body>, within: Duration) -> Response<Body> {
    tokio::time::timeout(within, app.clone().oneshot(request))
        .await
        .expect("no answer in time")
        .unwrap()
}

const STUCK: Duration = Duration::from_secs(2);

#[tokio::test]
async fn one_cap_covers_every_route_except_health() {
    let state = common::fixture_app_state();
    let blocked = block_pool(&state.pool).await;
    let app = build_app(state);
    let held = fill_slots(&app).await;

    assert_overloaded(&app).await;
    let init = mcp_post(None, Body::from(padded_initialize(512)));
    let status = answer(&app, init, STUCK).await.status();
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(get(&app, "/v1/health").await.status(), StatusCode::OK);

    drop(held);
    drop(blocked);
    assert_eq!(get(&app, "/v1/libraries").await.status(), StatusCode::OK);
}

#[tokio::test]
async fn a_browser_can_read_a_503_but_mcp_gets_no_cors() {
    let state = common::fixture_app_state();
    let blocked = block_pool(&state.pool).await;
    let origin = "https://app.example";
    let app = build_app_with_config(
        state,
        ServerConfig {
            allowed_origins: vec![origin.into()],
            ..ServerConfig::default()
        },
    );
    let _held = fill_slots(&app).await;

    let mut req = get_libraries();
    req.headers_mut()
        .insert(header::ORIGIN, origin.parse().unwrap());
    let resp = answer(&app, req, STUCK).await;
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(resp.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], origin);
    assert_eq!(
        resp.headers()[header::ACCESS_CONTROL_EXPOSE_HEADERS],
        "retry-after"
    );

    let mut req = mcp_post(None, Body::from(padded_initialize(512)));
    req.headers_mut()
        .insert(header::ORIGIN, origin.parse().unwrap());
    let resp = answer(&app, req, STUCK).await;
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(!resp
        .headers()
        .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN));
    drop(blocked);
}

#[tokio::test]
async fn body_limit_is_64_kib_on_rest() {
    let app = build_app(common::fixture_app_state());
    for (len, expected) in [
        (BODY_LIMIT_BYTES, StatusCode::OK),
        (BODY_LIMIT_BYTES + 1, StatusCode::PAYLOAD_TOO_LARGE),
    ] {
        let mut req = get_libraries();
        req.headers_mut().insert(header::CONTENT_LENGTH, len.into());
        *req.body_mut() = Body::from(vec![b' '; len]);
        assert_eq!(answer(&app, req, STUCK).await.status(), expected, "{len}");
    }
}

#[tokio::test]
async fn an_oversized_declared_length_on_mcp_is_refused_without_reading() {
    let app = build_app(common::fixture_app_state());
    let mut req = stalled_upload();
    req.headers_mut()
        .insert(header::CONTENT_LENGTH, 1_000_000_000.into());
    let status = answer(&app, req, STUCK).await.status();
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn stalled_uploads_hold_no_slot_and_are_bounded_and_timed_out() {
    let app = build_app(common::fixture_app_state());
    let mut held = hold(&app, MAX_CONCURRENT_BODY_READS, stalled_upload).await;

    assert_eq!(get(&app, "/v1/libraries").await.status(), StatusCode::OK);
    let next = answer(&app, stalled_upload(), STUCK).await;
    assert_eq!(next.status(), StatusCode::SERVICE_UNAVAILABLE);

    let first = tokio::time::timeout(REQUEST_TIMEOUT + STUCK, held.remove(0))
        .await
        .expect("a stalled upload has no deadline")
        .unwrap();
    assert_eq!(first.status(), StatusCode::REQUEST_TIMEOUT);
}

async fn open_session(app: &Router) -> String {
    let init = mcp_post(None, Body::from(padded_initialize(512)));
    let resp = app.clone().oneshot(init).await.unwrap();
    let session = resp.headers()["mcp-session-id"]
        .to_str()
        .unwrap()
        .to_owned();
    resp.into_body().collect().await.unwrap();
    let initialized = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
    let req = mcp_post(Some(&session), Body::from(initialized.to_string()));
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    session
}

fn list_libraries_call(session: &str, id: usize) -> Request<Body> {
    let call = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": { "name": "list_libraries", "arguments": {} }
    });
    mcp_post(Some(session), Body::from(call.to_string()))
}

#[tokio::test]
async fn an_open_event_stream_holds_no_slot() {
    let state = common::fixture_app_state();
    let pool = state.pool.clone();
    let app = build_app(state);
    let session = open_session(&app).await;
    let req = Request::builder()
        .uri("/mcp")
        .header("host", "localhost")
        .header("accept", "text/event-stream")
        .header("mcp-session-id", &session)
        .body(Body::empty())
        .unwrap();
    let stream = app.clone().oneshot(req).await.unwrap();
    assert_eq!(stream.status(), StatusCode::OK);

    // Every slot is still free while the stream is open.
    let _blocked = block_pool(&pool).await;
    fill_slots(&app).await;
    drop(stream);
}

/// `/mcp` sends response headers before the tool has run, so the slot has to
/// follow the call rather than the response.
#[tokio::test]
async fn an_mcp_call_holds_its_slot_until_the_tool_returns() {
    let state = common::fixture_app_state();
    let pool = state.pool.clone();
    let app = build_app(state);
    let session = open_session(&app).await;
    let blocked = block_pool(&pool).await;

    let mut calls = Vec::new();
    for id in 0..MAX_CONCURRENT_REQUESTS {
        let resp = answer(&app, list_libraries_call(&session, id + 2), STUCK).await;
        assert_eq!(resp.status(), StatusCode::OK);
        calls.push(resp);
    }
    assert_overloaded(&app).await;

    drop(blocked);
    for call in calls {
        call.into_body().collect().await.unwrap();
    }
    let _blocked = block_pool(&pool).await;
    fill_slots(&app).await;
}

#[tokio::test]
async fn an_mcp_tool_call_that_cannot_finish_times_out_and_frees_its_slot() {
    let state = common::fixture_app_state();
    let pool = state.pool.clone();
    let app = build_app(state);
    let session = open_session(&app).await;
    let _blocked = block_pool(&pool).await;

    let resp = answer(&app, list_libraries_call(&session, 2), STUCK).await;
    let body = tokio::time::timeout(REQUEST_TIMEOUT + STUCK, resp.into_body().collect())
        .await
        .expect("the tool call outlived the request timeout")
        .unwrap()
        .to_bytes();
    let body = String::from_utf8_lossy(&body);
    assert!(
        body.contains(r#""message":"tool call timed out""#),
        "{body}"
    );
    fill_slots(&app).await;
}

/// A sessionless call gets no response headers until the tool is done, so the
/// HTTP timeout is in the race too.
#[tokio::test]
async fn a_sessionless_tool_call_times_out_with_an_mcp_error_not_a_408() {
    let state = common::fixture_app_state();
    let _blocked = block_pool(&state.pool).await;
    let app = build_app(state);
    let call = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "list_libraries",
            "arguments": {},
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientInfo": { "name": "limits", "version": "0" },
                "io.modelcontextprotocol/clientCapabilities": {}
            }
        }
    });
    let mut req = mcp_post(None, Body::from(call.to_string()));
    for (name, value) in [
        ("mcp-protocol-version", "2026-07-28"),
        ("mcp-method", "tools/call"),
        ("mcp-name", "list_libraries"),
    ] {
        req.headers_mut().insert(name, value.parse().unwrap());
    }

    let resp = answer(&app, req, REQUEST_TIMEOUT + STUCK).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let body = String::from_utf8_lossy(&body);
    assert!(
        body.contains(r#""message":"tool call timed out""#),
        "{body}"
    );
}

#[tokio::test]
async fn a_cancelled_mcp_tool_call_frees_its_slot_at_once() {
    let state = common::fixture_app_state();
    let pool = state.pool.clone();
    let app = build_app(state);
    let session = open_session(&app).await;
    let _blocked = block_pool(&pool).await;
    // Two slots are left: one for the call and one for its cancellation.
    let _held = hold(&app, MAX_CONCURRENT_REQUESTS - 2, get_libraries).await;
    let _call = answer(&app, list_libraries_call(&session, 2), STUCK).await;

    let cancel = json!({
        "jsonrpc": "2.0",
        "method": "notifications/cancelled",
        "params": { "requestId": 2 }
    });
    let req = mcp_post(Some(&session), Body::from(cancel.to_string()));
    let status = answer(&app, req, STUCK).await.status();
    assert_eq!(status, StatusCode::ACCEPTED);

    // Both come free well before the tool call would have timed out.
    let both_free = async {
        loop {
            let mut first: Pending = Box::pin(app.clone().oneshot(get_libraries()));
            let mut second: Pending = Box::pin(app.clone().oneshot(get_libraries()));
            if futures::poll!(&mut first).is_pending() && futures::poll!(&mut second).is_pending() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(STUCK, both_free)
        .await
        .expect("the cancelled call kept its slot");
}

#[tokio::test]
async fn the_model_route_takes_no_shared_slot() {
    let state = common::fixture_app_state();
    let _blocked = block_pool(&state.pool).await;
    let app = build_app(state);
    let _held = fill_slots(&app).await;

    // Refused on its name, before any upstream fetch.
    let model = get(&app, "/v1/footprint-models/Device/R.exe").await;
    assert_eq!(model.status(), StatusCode::BAD_REQUEST);
}
