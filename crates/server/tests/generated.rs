//! Generated symbols come from tokito-api on demand (tokito#1370).
//!
//! A stub tokito-api, in-process on an ephemeral port, serves
//! `fixtures/generated-chain.golden.json`: the chain test's tokito-mcp half.
//! That file is a byte-identical copy of tokito-api's
//! `crates/catalog-ingestion/tests/golden/generated-chain.golden.json`
//! (`scripts/check-generated-golden.sh` compares them).
//!
//! The golden records the chain in phases, in order: `1_published`,
//! `2_withdrawn`, `3_superseded`. Each phase is an object keyed by request
//! line (`"GET /v1/generated/search?q=TPS5430DDAR&limit=20"`) whose values are
//! `{status, body}`. A test picks the phase the stub answers from. (A flat
//! object keyed by request line also loads: its non-GET entries, such as the
//! withdrawal, start each new phase.)

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::{
    body::Body,
    extract::{Request, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use http_body_util::BodyExt;
use serde::de::{Deserialize, Deserializer, MapAccess, Visitor};
use serde_json::{json, Value};
use tokito_mcp_server::{build_app, generated_api::GeneratedApi, state::AppState};
use tower::ServiceExt;

mod common;

const TOKEN: &str = "stub-read-token-0123456789abcdef0123456789";
const MPN: &str = "TPS5430DDAR";
const PACKAGE: &str = "SO-PowerPAD-8";
const LIB: &str = "generated:texas-instruments";
const GOLDEN: &str = include_str!("fixtures/generated-chain.golden.json");

// ---------------------------------------------------------------- golden

#[derive(Clone)]
struct Entry {
    method: String,
    path: String,
    query: Vec<(String, String)>,
    status: u16,
    body: Value,
}

/// An object's entries in document order (a plain `Value` map would sort
/// them).
struct Ordered(Vec<(String, Value)>);

impl<'de> Deserialize<'de> for Ordered {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Ordered;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("an object keyed by request line")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Ordered, A::Error> {
                let mut entries = Vec::new();
                while let Some(entry) = map.next_entry::<String, Value>()? {
                    entries.push(entry);
                }
                Ok(Ordered(entries))
            }
        }
        deserializer.deserialize_map(V)
    }
}

/// The golden's phases, in chain order.
fn golden() -> Vec<Vec<Entry>> {
    let Ordered(top) = serde_json::from_str(GOLDEN).expect("golden parses");
    let mut phases: Vec<Vec<Entry>> = Vec::new();
    let mut flat: Vec<Entry> = Vec::new();
    for (key, value) in top {
        match entry(&key, &value) {
            Some(entry) => flat.push(entry),
            None => phases.push(
                value
                    .as_object()
                    .unwrap_or_else(|| panic!("golden phase {key:?} is not an object"))
                    .iter()
                    .map(|(key, value)| {
                        entry(key, value).unwrap_or_else(|| panic!("bad golden key {key:?}"))
                    })
                    .collect(),
            ),
        }
    }
    for entry in flat {
        if entry.method != "GET" || phases.is_empty() {
            phases.push(Vec::new());
        }
        phases.last_mut().unwrap().push(entry);
    }
    phases
}

/// `key` as a request line (an ordinal or label before the method is
/// ignored) with its `{status, body}`.
fn entry(key: &str, value: &Value) -> Option<Entry> {
    let tokens: Vec<&str> = key.split_whitespace().collect();
    let at = tokens.windows(2).position(|w| {
        matches!(w[0], "GET" | "POST" | "PUT" | "PATCH" | "DELETE") && w[1].starts_with('/')
    })?;
    let (path, query) = split_target(tokens[at + 1]);
    Some(Entry {
        method: tokens[at].to_string(),
        path,
        query,
        status: value["status"].as_u64().expect("status") as u16,
        body: value["body"].clone(),
    })
}

/// Decode a request target into its path and sorted query pairs. The
/// manufacturer is compared the way tokito-api normalises it.
fn split_target(target: &str) -> (String, Vec<(String, String)>) {
    let url = reqwest::Url::parse(&format!("http://stub{target}")).expect("request target");
    let path = percent_decode(url.path());
    let mut query: Vec<(String, String)> = url
        .query_pairs()
        .map(|(k, v)| {
            let v = if k == "manufacturer" {
                tokito_symbols::part_id::normalize_manufacturer(&v)
            } else {
                v.into_owned()
            };
            (k.into_owned(), v)
        })
        .collect();
    query.sort();
    (path, query)
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(b) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).expect("utf-8 path")
}

/// The first phase's published revision.
fn revision_a() -> Value {
    golden()[0]
        .iter()
        .find(|e| e.method == "GET" && e.body.get("symbol_tokito_sym").is_some())
        .expect("golden has a revision body")
        .body
        .clone()
}

// ---------------------------------------------------------------- stub API

struct StubState {
    phases: Vec<Vec<Entry>>,
    extra: Mutex<Vec<Entry>>,
    phase: AtomicUsize,
    slow: AtomicBool,
    hits: Mutex<HashMap<String, usize>>,
    user_agents: Mutex<Vec<String>>,
}

struct Stub {
    url: String,
    state: Arc<StubState>,
}

impl Stub {
    async fn start() -> Self {
        let state = Arc::new(StubState {
            phases: golden(),
            extra: Mutex::new(Vec::new()),
            phase: AtomicUsize::new(0),
            slow: AtomicBool::new(false),
            hits: Mutex::new(HashMap::new()),
            user_agents: Mutex::new(Vec::new()),
        });
        let app = axum::Router::new()
            .fallback(stub_handler)
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { url, state }
    }

    /// Answer `GET target` with `status` and `body` ahead of the golden.
    fn serve(&self, target: &str, status: u16, body: Value) {
        let (path, query) = split_target(target);
        self.state.extra.lock().unwrap().push(Entry {
            method: "GET".into(),
            path,
            query,
            status,
            body,
        });
    }

    fn set_phase(&self, phase: usize) {
        self.state.phase.store(phase, Ordering::SeqCst);
    }

    fn hits(&self, path: &str) -> usize {
        *self.state.hits.lock().unwrap().get(path).unwrap_or(&0)
    }

    fn app_state(&self) -> AppState {
        common::fixture_app_state().with_generated(GeneratedApi::new(&self.url, TOKEN, 64).unwrap())
    }
}

async fn stub_handler(State(stub): State<Arc<StubState>>, request: Request) -> Response {
    let target = request
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str().to_string())
        .unwrap_or_default();
    let (path, query) = split_target(&target);
    *stub.hits.lock().unwrap().entry(path.clone()).or_default() += 1;
    if let Some(ua) = request.headers().get("user-agent") {
        stub.user_agents
            .lock()
            .unwrap()
            .push(ua.to_str().unwrap_or_default().to_string());
    }
    let bearer = request
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok());
    if bearer != Some(&format!("Bearer {TOKEN}")) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"status": "unauthorized"})),
        )
            .into_response();
    }
    if stub.slow.load(Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
    let method = request.method().as_str().to_string();
    let matches = |e: &&Entry| e.method == method && e.path == path && e.query == query;
    let extra = stub.extra.lock().unwrap().iter().find(matches).cloned();
    let entry = extra.or_else(|| {
        let phase = &stub.phases[stub.phase.load(Ordering::SeqCst)];
        phase.iter().rev().find(matches).cloned()
    });
    match entry {
        Some(entry) => (
            StatusCode::from_u16(entry.status).unwrap(),
            Json(entry.body),
        )
            .into_response(),
        // tokito-api answers a search with no match as an empty list.
        None if path == "/v1/generated/search" => Json(json!({
            "schema_version": "tokito.generated-search.v1",
            "items": [],
        }))
        .into_response(),
        None => (StatusCode::NOT_FOUND, Json(json!({"status": "not_found"}))).into_response(),
    }
}

/// An `AppState` whose generated API URL refuses connections.
async fn down_state() -> AppState {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    common::fixture_app_state().with_generated(GeneratedApi::new(&url, TOKEN, 64).unwrap())
}

// ---------------------------------------------------------------- clients

async fn rest(state: &AppState, uri: &str) -> (StatusCode, Value) {
    let resp = build_app(state.clone())
        .oneshot(
            axum::http::Request::builder()
                .uri(uri)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    (status, value)
}

fn parse_sse_message(s: &str) -> Value {
    s.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .find(|rest| rest.trim().starts_with('{'))
        .map(|rest| serde_json::from_str(rest).expect("SSE JSON"))
        .unwrap_or_else(|| panic!("no SSE data message in body: {s}"))
}

async fn mcp_post(app: &axum::Router, sid: Option<&str>, body: Value) -> (Option<String>, Value) {
    let mut request = axum::http::Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("host", "localhost")
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream");
    if let Some(sid) = sid {
        request = request.header("mcp-session-id", sid);
    }
    let resp = app
        .clone()
        .oneshot(request.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let sid = resp
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (sid, parse_sse_message(std::str::from_utf8(&bytes).unwrap()))
}

/// One MCP session over an assembled router.
struct Mcp {
    app: axum::Router,
    sid: String,
}

impl Mcp {
    async fn open(state: &AppState) -> Self {
        let app = build_app(state.clone());
        let (sid, _) = mcp_post(
            &app,
            None,
            json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": {},
                    "clientInfo": {"name": "t", "version": "0"}
                }
            }),
        )
        .await;
        Self {
            app,
            sid: sid.expect("session id"),
        }
    }

    /// The raw JSON-RPC message.
    async fn call(&self, name: &str, args: Value) -> Value {
        let (_, message) = mcp_post(
            &self.app,
            Some(&self.sid),
            json!({
                "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": {"name": name, "arguments": args}
            }),
        )
        .await;
        message
    }

    /// The tool's JSON payload; panics on a JSON-RPC error.
    async fn payload(&self, name: &str, args: Value) -> Value {
        let message = self.call(name, args).await;
        let text = message["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("{name} returned no text: {message}"));
        serde_json::from_str(text).unwrap()
    }
}

fn resolve_args() -> Value {
    json!({"manufacturer": "Texas Instruments", "mpn": MPN, "package": PACKAGE})
}

fn assert_generated_unavailable(message: &Value) {
    assert_eq!(message["error"]["code"], -32603, "{message}");
    assert_eq!(
        message["error"]["data"]["code"], "generated_unavailable",
        "{message}"
    );
    assert!(message.get("result").is_none(), "{message}");
}

// ---------------------------------------------------------------- search

#[tokio::test]
async fn search_merges_generated_rows_marked_source_generated() {
    let stub = Stub::start().await;
    let mcp = Mcp::open(&stub.app_state()).await;

    let v = mcp.payload("search_symbols", json!({"query": MPN})).await;
    let items = v["items"].as_array().unwrap();
    let hit = items
        .iter()
        .find(|i| i["name"] == MPN)
        .unwrap_or_else(|| panic!("generated row missing: {v}"));
    assert_eq!(hit["source"], "generated");
    assert_eq!(hit["lib"], LIB);
    assert_eq!(hit["ref_des"], "U");
    assert_eq!(hit["pin_count"], 8);
    assert!(
        hit["score"].as_f64().unwrap() < 0.0,
        "score is the negated RRF"
    );
    assert!(
        v.get("degraded").is_none(),
        "degraded is omitted when empty: {v}"
    );

    let (status, v) = rest(&stub.app_state(), &format!("/v1/search?q={MPN}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["items"][0]["source"], "generated");
}

#[tokio::test]
async fn search_fuses_official_and_generated_ranks() {
    let stub = Stub::start().await;
    stub.serve(
        "/v1/generated/search?q=opamp&limit=20",
        200,
        json!({
            "schema_version": "tokito.generated-search.v1",
            "items": [{
                "revision_id": "gen_sha256_x", "lib": "generated:acme", "name": "OPA1",
                "reference_prefix": "U", "description": "opamp", "keywords": "opamp",
                "pin_count": 5
            }]
        }),
    );
    let (status, v) = rest(&stub.app_state(), "/v1/search?q=opamp").await;
    assert_eq!(status, StatusCode::OK);
    let rows: Vec<(&str, &str, f64)> = v["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| {
            (
                i["name"].as_str().unwrap(),
                i["source"].as_str().unwrap(),
                i["score"].as_f64().unwrap(),
            )
        })
        .collect();
    // Official rank 1 and generated rank 1 tie at 1/61 and sort by lib
    // ("Amplifier_Op" < "generated:acme"); official rank 2 follows at 1/62.
    assert_eq!(rows.len(), 3, "{v}");
    assert_eq!((rows[1].0, rows[1].1), ("OPA1", "generated"));
    assert_eq!(rows[0].1, "official");
    assert_eq!(rows[2].1, "official");
    assert!((rows[0].2 + 1.0 / 61.0).abs() < 1e-6);
    assert!((rows[1].2 + 1.0 / 61.0).abs() < 1e-6);
    assert!((rows[2].2 + 1.0 / 62.0).abs() < 1e-6);
}

#[tokio::test]
async fn search_is_degraded_when_the_api_is_down() {
    let state = down_state().await;
    let mcp = Mcp::open(&state).await;
    let v = mcp
        .payload("search_symbols", json!({"query": "opamp"}))
        .await;
    assert_eq!(v["degraded"], json!(["generated_unavailable"]));
    assert_eq!(v["total"], 2, "official rows still come back: {v}");

    let (status, v) = rest(&state, "/v1/search?q=opamp").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["degraded"], json!(["generated_unavailable"]));
    assert_eq!(v["items"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn search_is_degraded_when_the_api_exceeds_its_budget() {
    let stub = Stub::start().await;
    stub.state.slow.store(true, Ordering::SeqCst);
    let started = Instant::now();
    let (status, v) = rest(&stub.app_state(), "/v1/search?q=opamp").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["degraded"], json!(["generated_unavailable"]));
    assert_eq!(v["items"].as_array().unwrap().len(), 2);
    assert!(
        started.elapsed() < Duration::from_millis(2900),
        "2 s budget"
    );
}

#[tokio::test]
async fn search_without_an_api_is_official_only_and_not_degraded() {
    let (status, v) = rest(&common::fixture_app_state(), "/v1/search?q=opamp").await;
    assert_eq!(status, StatusCode::OK);
    assert!(v.get("degraded").is_none(), "{v}");
    assert!(v["items"]
        .as_array()
        .unwrap()
        .iter()
        .all(|i| i["source"] == "official"));
}

#[tokio::test]
async fn search_lib_filter_reaches_the_api_only_for_generated_libs() {
    let stub = Stub::start().await;
    // The API cannot filter by library, so a filtered search asks for its
    // full page (200) and keeps that library's rows.
    let page = golden()[0]
        .iter()
        .find(|e| e.path == "/v1/generated/search")
        .unwrap()
        .body
        .clone();
    stub.serve(
        &format!("/v1/generated/search?q={MPN}&limit=200"),
        200,
        page,
    );
    let state = stub.app_state();
    let (_, v) = rest(&state, &format!("/v1/search?q={MPN}&lib={LIB}")).await;
    let names: Vec<_> = v["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["name"].clone())
        .collect();
    assert_eq!(names, [json!(MPN)], "{v}");
    let (_, v) = rest(&state, "/v1/search?q=TPS5430DDAR&lib=generated:other").await;
    assert_eq!(v["total"], 0, "{v}");

    let before = stub.hits("/v1/generated/search");
    let (_, v) = rest(&state, "/v1/search?q=opamp&lib=Amplifier_Op").await;
    assert_eq!(v["total"], 2);
    assert_eq!(
        stub.hits("/v1/generated/search"),
        before,
        "official lib skips the API"
    );
}

#[tokio::test]
async fn withdrawn_revision_leaves_search() {
    let stub = Stub::start().await;
    let state = stub.app_state();
    let (_, v) = rest(&state, &format!("/v1/search?q={MPN}")).await;
    assert_eq!(v["items"][0]["name"], MPN);

    stub.set_phase(1);
    let (status, v) = rest(&state, &format!("/v1/search?q={MPN}")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        v["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|i| i["name"] != MPN),
        "withdrawn revision still searchable: {v}"
    );
    assert!(v.get("degraded").is_none());
}

// ---------------------------------------------------------------- lookups

#[tokio::test]
async fn resolve_by_mpn_returns_the_body_from_the_api() {
    let stub = Stub::start().await;
    let mcp = Mcp::open(&stub.app_state()).await;
    let v = mcp.payload("resolve_by_mpn", resolve_args()).await;
    let a = revision_a();
    assert_eq!(v["lib"], LIB);
    assert_eq!(v["name"], MPN);
    assert_eq!(v["ref_des"], "U");
    assert_eq!(v["description"], a["description"]);
    assert_eq!(v["footprint"], a["footprint"]);
    assert_eq!(v["body"]["pins"].as_array().unwrap().len(), 8);
    assert_eq!(v["tokito_sym"], a["symbol_tokito_sym"]);
    assert!(v["parent"].is_null());

    let (status, v) = rest(
        &stub.app_state(),
        &format!(
            "/v1/generated/resolve?manufacturer=texas%20INSTRUMENTS&mpn={MPN}&package={PACKAGE}"
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["name"], MPN);
    assert_eq!(v["body"]["pins"].as_array().unwrap().len(), 8);
}

#[tokio::test]
async fn get_symbol_reads_generated_libraries_from_the_api() {
    let stub = Stub::start().await;
    let state = stub.app_state();
    let mcp = Mcp::open(&state).await;
    let v = mcp
        .payload("get_symbol", json!({"lib": LIB, "name": MPN}))
        .await;
    assert_eq!(v["lib"], LIB);
    assert_eq!(v["body"]["pins"].as_array().unwrap().len(), 8);
    assert!(v["tokito_sym"].as_str().unwrap().contains(MPN));

    let (status, v) = rest(&state, &format!("/v1/symbols/{LIB}/{MPN}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["name"], MPN);

    // An unknown generated symbol is the ordinary unknown-symbol error.
    let (status, v) = rest(&state, &format!("/v1/symbols/{LIB}/NOPE")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(v["error"]["code"], "not_found");
}

#[tokio::test]
async fn generated_lookups_fail_unavailable_not_not_found_when_the_api_is_down() {
    let state = down_state().await;
    let mcp = Mcp::open(&state).await;
    assert_generated_unavailable(&mcp.call("resolve_by_mpn", resolve_args()).await);
    assert_generated_unavailable(
        &mcp.call("get_symbol", json!({"lib": LIB, "name": MPN}))
            .await,
    );
    assert_generated_unavailable(
        &mcp.call(
            "get_symbol_provenance",
            json!({"revision_id": "gen_sha256_00"}),
        )
        .await,
    );
    assert_generated_unavailable(
        &mcp.call("get_symbol_provenance", json!({"lib": LIB, "name": MPN}))
            .await,
    );

    for uri in [
        format!("/v1/generated/resolve?manufacturer=TI&mpn={MPN}&package={PACKAGE}"),
        format!("/v1/symbols/{LIB}/{MPN}"),
        format!("/v1/generated/{LIB}/{MPN}/provenance"),
    ] {
        let (status, v) = rest(&state, &uri).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{uri}: {v}");
        assert_eq!(v["error"]["code"], "generated_unavailable", "{uri}");
    }

    // Official lookups do not depend on the API.
    let (status, _) = rest(&state, "/v1/symbols/Device/R").await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn a_404_without_the_api_not_found_body_is_unavailable() {
    let stub = Stub::start().await;
    // A route the API does not have answers a bare 404, not `not_found`.
    stub.serve(
        &format!(
            "/v1/generated/resolve?manufacturer=texas%20instruments&mpn={MPN}&package={PACKAGE}"
        ),
        404,
        Value::Null,
    );
    let mcp = Mcp::open(&stub.app_state()).await;
    assert_generated_unavailable(&mcp.call("resolve_by_mpn", resolve_args()).await);
}

#[tokio::test]
async fn a_revision_that_fails_its_hash_check_is_unavailable() {
    let stub = Stub::start().await;
    let mut tampered = revision_a();
    let text = tampered["symbol_tokito_sym"]
        .as_str()
        .unwrap()
        .replace("VSENSE", "VSENSF");
    tampered["symbol_tokito_sym"] = json!(text);
    let id = tampered["revision_id"].as_str().unwrap().to_string();
    stub.serve(&format!("/v1/generated/{id}"), 200, tampered);
    let mcp = Mcp::open(&stub.app_state()).await;
    assert_generated_unavailable(&mcp.call("resolve_by_mpn", resolve_args()).await);
}

#[tokio::test]
async fn unknown_parts_are_not_found() {
    let stub = Stub::start().await;
    let args = json!({"manufacturer": "Nobody", "mpn": "NOPE", "package": "X"});
    let mcp = Mcp::open(&stub.app_state()).await;
    assert_eq!(
        mcp.payload("resolve_by_mpn", args.clone()).await,
        json!({"status": "not_found"})
    );
    assert_eq!(
        mcp.payload(
            "get_symbol_provenance",
            json!({"revision_id": "gen_sha256_00"})
        )
        .await,
        json!({"status": "not_found"})
    );
    let (status, v) = rest(
        &stub.app_state(),
        "/v1/generated/resolve?manufacturer=Nobody&mpn=NOPE&package=X",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v, json!({"status": "not_found"}));

    // Without a configured API there is no generated catalog at all.
    let mcp = Mcp::open(&common::fixture_app_state()).await;
    assert_eq!(
        mcp.payload("resolve_by_mpn", args).await,
        json!({"status": "not_found"})
    );
}

#[tokio::test]
async fn second_lookup_of_a_revision_reuses_the_cached_body() {
    let stub = Stub::start().await;
    let mcp = Mcp::open(&stub.app_state()).await;
    let id = revision_a()["revision_id"].as_str().unwrap().to_string();
    let body_path = format!("/v1/generated/{id}");

    mcp.payload("resolve_by_mpn", resolve_args()).await;
    mcp.payload("resolve_by_mpn", resolve_args()).await;
    mcp.payload("get_symbol", json!({"lib": LIB, "name": MPN}))
        .await;

    assert_eq!(
        stub.hits("/v1/generated/resolve"),
        2,
        "identity is asked every time"
    );
    assert_eq!(stub.hits(&format!("/v1/generated/symbols/{LIB}/{MPN}")), 1);
    assert_eq!(
        stub.hits(&body_path),
        1,
        "the body is fetched once per revision"
    );
}

#[tokio::test]
async fn provenance_by_revision_id_shows_withdrawal() {
    let stub = Stub::start().await;
    let mcp = Mcp::open(&stub.app_state()).await;
    let a = revision_a();
    let id = a["revision_id"].as_str().unwrap();

    let v = mcp
        .payload("get_symbol_provenance", json!({"revision_id": id}))
        .await;
    assert_eq!(v["revision_id"], id);
    assert_eq!(
        v["evidence"]["region_ids"],
        a["provenance"]["evidence"]["region_ids"]
    );
    assert_eq!(v["content_hash"], a["content_hash"]);
    assert!(v["withdrawn"].is_null(), "{v}");
    assert!(v["superseded_by"].is_null(), "{v}");

    stub.set_phase(1);
    let v = mcp
        .payload("get_symbol_provenance", json!({"revision_id": id}))
        .await;
    assert_eq!(v["revision_id"], id);
    let withdrawal = golden()[1]
        .iter()
        .find(|e| e.path == format!("/v1/generated/{id}"))
        .expect("golden phase 2 serves the revision")
        .body["withdrawn"]
        .clone();
    assert!(withdrawal["actor"].is_string() && withdrawal["reason"].is_string());
    // Only when, never who or why.
    assert_eq!(v["withdrawn"], json!({"at": withdrawal["at"]}), "{v}");
    assert_eq!(
        stub.hits(&format!("/v1/generated/{id}")),
        2,
        "provenance is never cached"
    );
}

#[tokio::test]
async fn provenance_by_symbol_follows_the_current_revision() {
    let stub = Stub::start().await;
    let a = revision_a();
    let (status, v) = rest(
        &stub.app_state(),
        &format!("/v1/generated/{LIB}/{MPN}/provenance"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["revision_id"], a["revision_id"]);
    assert!(v["withdrawn"].is_null());
}

/// `revision_a()` as the API might serve it with keys the public faces must
/// not pass through: the model ids it has today, a key it might add later,
/// and a full withdrawal record.
fn revision_a_with_private_keys() -> Value {
    let mut a = revision_a();
    let pipeline = &a["provenance"]["pipeline"];
    assert!(
        pipeline["extractor_model"].is_string(),
        "golden has model ids"
    );
    assert!(pipeline["dsvire_model_ids"].is_array());
    assert!(pipeline["dsvire_index_version"].is_string());
    a["provenance"]["added_later"] = json!("not public");
    a["provenance"]["pipeline"]["added_later"] = json!("not public");
    a["provenance"]["evidence"]["added_later"] = json!("not public");
    a["withdrawn"] = json!({
        "actor": "0a0a0a0a-0a0a-4a0a-8a0a-0a0a0a0a0a0a",
        "at": "2026-12-01T09:01:00Z",
        "reason": "an admin's free text",
        "added_later": "not public",
    });
    a
}

#[tokio::test]
async fn public_provenance_is_the_allowlist_on_both_faces() {
    let stub = Stub::start().await;
    let a = revision_a_with_private_keys();
    let id = a["revision_id"].as_str().unwrap().to_string();
    stub.serve(&format!("/v1/generated/{id}"), 200, a.clone());
    let p = &a["provenance"];
    let expected = json!({
        "revision_id": p["revision_id"],
        "part_id": p["part_id"],
        "library_id": p["library_id"],
        "evidence": {
            "datasheet_id": p["evidence"]["datasheet_id"],
            "content_sha256": p["evidence"]["content_sha256"],
            "region_ids": p["evidence"]["region_ids"],
        },
        "pipeline": {
            "extractor_version": p["pipeline"]["extractor_version"],
            "compiler_version": p["pipeline"]["compiler_version"],
            "layout_policy_version": p["pipeline"]["layout_policy_version"],
        },
        "status": p["status"],
        "published_at": p["published_at"],
        "content_hash": p["content_hash"],
        "withdrawn": {"at": "2026-12-01T09:01:00Z"},
        "superseded_by": null,
    });

    let state = stub.app_state();
    let mcp = Mcp::open(&state).await;
    let by_id = mcp
        .payload("get_symbol_provenance", json!({"revision_id": id}))
        .await;
    assert_eq!(by_id, expected, "MCP by revision_id");
    let by_symbol = mcp
        .payload("get_symbol_provenance", json!({"lib": LIB, "name": MPN}))
        .await;
    assert_eq!(by_symbol, expected, "MCP by lib and name");
    let (status, rest_body) = rest(&state, &format!("/v1/generated/{LIB}/{MPN}/provenance")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(rest_body, expected, "REST");
}

#[tokio::test]
async fn a_withdrawal_without_at_is_unavailable_on_both_faces() {
    let stub = Stub::start().await;
    let mut a = revision_a();
    let id = a["revision_id"].as_str().unwrap().to_string();
    a["withdrawn"] = json!({"actor": "0a0a0a0a-0a0a-4a0a-8a0a-0a0a0a0a0a0a", "reason": "r"});
    stub.serve(&format!("/v1/generated/{id}"), 200, a);

    let state = stub.app_state();
    let mcp = Mcp::open(&state).await;
    assert_generated_unavailable(
        &mcp.call("get_symbol_provenance", json!({"revision_id": id}))
            .await,
    );
    let (status, v) = rest(&state, &format!("/v1/generated/{LIB}/{MPN}/provenance")).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{v}");
    assert_eq!(v["error"]["code"], "generated_unavailable");
}

// ---------------------------------------------------------------- client, manifest, arguments

#[tokio::test]
async fn client_sends_the_bearer_and_its_user_agent() {
    let stub = Stub::start().await;
    let mcp = Mcp::open(&stub.app_state()).await;
    // The stub answers 401 to any other bearer, which would fail this call.
    mcp.payload("resolve_by_mpn", resolve_args()).await;
    let agents = stub.state.user_agents.lock().unwrap().clone();
    assert!(!agents.is_empty());
    let expected = format!("tokito-mcp/{}", env!("CARGO_PKG_VERSION"));
    assert!(agents.iter().all(|ua| *ua == expected), "{agents:?}");

    let wrong = common::fixture_app_state()
        .with_generated(GeneratedApi::new(&stub.url, "some-other-token", 4).unwrap());
    let mcp = Mcp::open(&wrong).await;
    assert_generated_unavailable(&mcp.call("resolve_by_mpn", resolve_args()).await);
}

#[tokio::test]
async fn manifest_reports_the_generated_api_state() {
    let (_, v) = rest(&common::fixture_app_state(), "/v1/manifest").await;
    assert_eq!(
        v["generated"],
        json!({"configured": false, "api_reachable": null, "last_ok_at": null, "degraded_total": 0})
    );
    assert_eq!(
        v["schema_version"], 2,
        "the catalog fields stay at the top level"
    );

    let stub = Stub::start().await;
    let state = stub.app_state();
    rest(&state, &format!("/v1/search?q={MPN}")).await;
    let (_, v) = rest(&state, "/v1/manifest").await;
    assert_eq!(v["generated"]["configured"], true);
    assert_eq!(v["generated"]["api_reachable"], true);
    assert!(v["generated"]["last_ok_at"]
        .as_str()
        .unwrap()
        .ends_with('Z'));
    assert_eq!(v["generated"]["degraded_total"], 0);

    let state = down_state().await;
    rest(&state, "/v1/search?q=opamp").await;
    rest(&state, &format!("/v1/symbols/{LIB}/{MPN}")).await;
    let (_, v) = rest(&state, "/v1/manifest").await;
    assert_eq!(v["generated"]["api_reachable"], false);
    assert!(v["generated"]["last_ok_at"].is_null());
    assert_eq!(v["generated"]["degraded_total"], 2);
}

#[tokio::test]
async fn caller_mistakes_stay_invalid_params_without_calling_the_api() {
    let stub = Stub::start().await;
    let state = stub.app_state();
    let mcp = Mcp::open(&state).await;
    let message = mcp
        .call(
            "resolve_by_mpn",
            json!({"manufacturer": "  ", "mpn": MPN, "package": PACKAGE}),
        )
        .await;
    assert_eq!(message["error"]["code"], -32602);
    let message = mcp
        .call(
            "get_symbol_provenance",
            json!({"revision_id": "gen_sha256_00", "lib": LIB, "name": MPN}),
        )
        .await;
    assert_eq!(message["error"]["code"], -32602);
    let message = mcp.call("get_symbol_provenance", json!({"lib": LIB})).await;
    assert_eq!(message["error"]["code"], -32602);

    let (status, v) = rest(
        &state,
        &format!("/v1/generated/resolve?manufacturer=&mpn={MPN}&package={PACKAGE}"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "bad_request");
    // A missing parameter is rejected by axum's extractor (text/plain 400).
    let (status, _) = rest(
        &state,
        &format!("/v1/generated/resolve?manufacturer=TI&mpn={MPN}"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    assert_eq!(
        stub.state.hits.lock().unwrap().len(),
        0,
        "no API call was made"
    );
}
