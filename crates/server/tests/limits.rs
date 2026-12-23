//! Server-hardening regression tests — body limits, request timeout,
//! concurrency cap, and per-arg length validation.
//!
//! These guard against the v0.1.0 audit findings (CRIT-2, CRIT-3, and the
//! shallow arg validation on the MCP face).

use axum::{
    body::{Body, Bytes},
    http::{header, Request, Response, StatusCode},
    Router,
};
use futures::StreamExt;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};
use tokito_mcp_server::{build_app, BODY_LIMIT_BYTES, MAX_CONCURRENT_REQUESTS};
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
    for (len, fits) in [(BODY_LIMIT_BYTES - 1, true), (BODY_LIMIT_BYTES + 1, false)] {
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

/// Fill every slot with a `/mcp` POST whose body does not end until the
/// returned senders fire. Returns once all of them are inside the server.
async fn hold_every_slot(app: &Router) -> Vec<(oneshot::Sender<()>, tokio::task::JoinHandle<()>)> {
    let (inside, mut entered) = mpsc::unbounded_channel();
    let mut held = Vec::new();
    for _ in 0..MAX_CONCURRENT_REQUESTS {
        let (release, released) = oneshot::channel::<()>();
        let inside = inside.clone();
        let body = Body::from_stream(
            futures::stream::once(async move {
                inside.send(()).unwrap();
                let _ = released.await;
                Ok::<_, std::io::Error>(Bytes::from_static(b"{}"))
            })
            .boxed(),
        );
        let app = app.clone();
        let task = tokio::spawn(async move {
            let status = app.oneshot(mcp_post(None, body)).await.unwrap().status();
            assert_ne!(status, StatusCode::SERVICE_UNAVAILABLE);
        });
        held.push((release, task));
    }
    for _ in 0..MAX_CONCURRENT_REQUESTS {
        entered.recv().await.unwrap();
    }
    held
}

async fn release_all(held: Vec<(oneshot::Sender<()>, tokio::task::JoinHandle<()>)>) {
    for (release, task) in held {
        release.send(()).unwrap();
        task.await.unwrap();
    }
}

#[tokio::test]
async fn one_cap_covers_every_route_except_health() {
    let app = build_app(common::fixture_app_state());
    let held = hold_every_slot(&app).await;

    assert_overloaded(&app).await;
    assert_eq!(get(&app, "/v1/health").await.status(), StatusCode::OK);

    release_all(held).await;
    assert_eq!(get(&app, "/v1/libraries").await.status(), StatusCode::OK);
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

#[tokio::test]
async fn an_open_event_stream_holds_no_slot() {
    let app = build_app(common::fixture_app_state());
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
    release_all(hold_every_slot(&app).await).await;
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

    // Occupy every connection so no tool call can finish.
    let (inside, mut entered) = mpsc::unbounded_channel();
    let (mut releases, mut blockers) = (Vec::new(), Vec::new());
    for _ in 0..pool.size() {
        let (release, released) = std::sync::mpsc::channel::<()>();
        let (pool, inside) = (pool.clone(), inside.clone());
        releases.push(release);
        blockers.push(tokio::spawn(async move {
            pool.run(move |_| {
                inside.send(()).unwrap();
                let _ = released.recv();
            })
            .await
            .unwrap();
        }));
        entered.recv().await.unwrap();
    }

    let mut calls = Vec::new();
    for id in 0..MAX_CONCURRENT_REQUESTS {
        let call = json!({
            "jsonrpc": "2.0",
            "id": id + 2,
            "method": "tools/call",
            "params": { "name": "list_libraries", "arguments": {} }
        });
        let req = mcp_post(Some(&session), Body::from(call.to_string()));
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        calls.push(resp);
    }
    assert_overloaded(&app).await;

    drop(releases);
    for blocker in blockers {
        blocker.await.unwrap();
    }
    for call in calls {
        call.into_body().collect().await.unwrap();
    }
    assert_eq!(get(&app, "/v1/libraries").await.status(), StatusCode::OK);
    release_all(hold_every_slot(&app).await).await;
}
