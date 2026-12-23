//! The landing page: what `/` and `/assets/...` serve, and that they leave the
//! two API faces alone.

use std::collections::BTreeSet;

use axum::{
    body::Body,
    http::{header, HeaderMap, Method, Request, StatusCode},
    Router,
};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tokito_mcp_server::build_app;
use tower::ServiceExt;

mod common;

struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Answer {
    fn header(&self, name: header::HeaderName) -> &str {
        self.headers
            .get(&name)
            .unwrap_or_else(|| panic!("no {name} header"))
            .to_str()
            .unwrap()
    }

    fn text(&self) -> &str {
        std::str::from_utf8(&self.body).unwrap()
    }
}

async fn send(app: &Router, request: Request<Body>) -> Answer {
    let response = app.clone().oneshot(request).await.unwrap();
    Answer {
        status: response.status(),
        headers: response.headers().clone(),
        body: response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    }
}

async fn request(method: Method, path: &str) -> Answer {
    let app = build_app(common::fixture_app_state());
    let request = Request::builder().method(method).uri(path);
    send(&app, request.body(Body::empty()).unwrap()).await
}

async fn fetch(path: &str) -> Answer {
    request(Method::GET, path).await
}

/// Every `/assets/...` path that a page, stylesheet or script names.
fn asset_paths(text: &str) -> BTreeSet<String> {
    text.split("/assets/")
        .skip(1)
        .map(|rest| {
            let end = rest.find(['"', '\'', ')', '`']).expect("a closing quote");
            format!("/assets/{}", &rest[..end])
        })
        .collect()
}

fn assert_security_headers(answer: &Answer) {
    let policy = answer.header(header::CONTENT_SECURITY_POLICY);
    assert!(policy.starts_with("default-src 'none';"), "{policy}");
    assert!(!policy.contains("unsafe"), "{policy}");
    assert!(!policy.contains("http"), "no other host: {policy}");
    assert_eq!(answer.header(header::X_CONTENT_TYPE_OPTIONS), "nosniff");
    assert_eq!(
        answer.header(header::REFERRER_POLICY),
        "strict-origin-when-cross-origin"
    );
    assert!(answer.headers.get(header::SET_COOKIE).is_none());
}

#[tokio::test]
async fn root_serves_the_page_with_its_headers() {
    let page = fetch("/").await;
    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(
        page.header(header::CONTENT_TYPE),
        "text/html; charset=utf-8"
    );
    assert_eq!(page.header(header::CACHE_CONTROL), "no-cache");
    assert_security_headers(&page);
    assert!(page.text().starts_with("<!DOCTYPE html>"));
    assert!(page.text().contains("https://mcp.tokito.dev/mcp"));
}

#[tokio::test]
async fn page_has_nothing_the_policy_would_block() {
    let page = fetch("/").await;
    let html = page.text();
    assert!(!html.contains("<style"), "inline stylesheet");
    assert!(!html.contains(" style="), "inline style attribute");
    for script in html.split("<script").skip(1) {
        let (attributes, rest) = script.split_once('>').unwrap();
        assert!(attributes.contains("src=\"/assets/"), "{attributes}");
        assert!(rest.starts_with("</script>"), "inline script");
    }
}

#[tokio::test]
async fn unchanged_page_is_not_sent_again() {
    let etag = fetch("/").await.header(header::ETAG).to_owned();
    let app = build_app(common::fixture_app_state());
    for (sent, expected) in [
        (etag.clone(), StatusCode::NOT_MODIFIED),
        (format!("\"other\", W/{etag}"), StatusCode::NOT_MODIFIED),
        ("\"other\"".to_owned(), StatusCode::OK),
    ] {
        let conditional = Request::builder()
            .uri("/")
            .header(header::IF_NONE_MATCH, &sent)
            .body(Body::empty())
            .unwrap();
        let answer = send(&app, conditional).await;
        assert_eq!(answer.status, expected, "If-None-Match: {sent}");
        assert_eq!(answer.body.is_empty(), expected != StatusCode::OK);
        assert_security_headers(&answer);
    }
}

#[tokio::test]
async fn every_asset_the_page_names_is_served_for_good() {
    let mut waiting = asset_paths(fetch("/").await.text());
    let mut seen = BTreeSet::new();
    while let Some(path) = waiting.pop_first() {
        if !seen.insert(path.clone()) {
            continue;
        }
        let asset = fetch(&path).await;
        assert_eq!(asset.status, StatusCode::OK, "{path}");
        assert!(!asset.body.is_empty(), "{path}");
        assert_eq!(
            asset.header(header::CACHE_CONTROL),
            "public, max-age=31536000, immutable"
        );
        assert_security_headers(&asset);
        let content_type = match path.rsplit_once('.').unwrap().1 {
            "css" => "text/css; charset=utf-8",
            "js" => "text/javascript; charset=utf-8",
            "png" => "image/png",
            "svg" => "image/svg+xml",
            "txt" => "text/plain; charset=utf-8",
            "woff2" => "font/woff2",
            other => panic!("unexpected asset type {other}"),
        };
        assert_eq!(asset.header(header::CONTENT_TYPE), content_type, "{path}");
        if path.ends_with(".css") || path.ends_with(".js") {
            waiting.extend(asset_paths(asset.text()));
        }
    }
    for extension in [".css", ".js", ".png", ".svg", ".txt", ".woff2"] {
        assert!(
            seen.iter().any(|path| path.ends_with(extension)),
            "no {extension} asset in {seen:?}"
        );
    }
}

#[tokio::test]
async fn unknown_paths_are_not_found() {
    for path in [
        "/index.html",
        "/nope",
        "/assets/",
        "/assets/nope.css",
        "/assets/site.css",
        "/assets/..%2Findex.html",
        "/v1/nope",
    ] {
        assert_eq!(fetch(path).await.status, StatusCode::NOT_FOUND, "{path}");
    }
}

#[tokio::test]
async fn only_get_and_head_are_allowed() {
    let page = fetch("/").await;
    let asset = asset_paths(page.text()).pop_first().unwrap();
    for path in ["/", &asset] {
        let head = request(Method::HEAD, path).await;
        assert_eq!(head.status, StatusCode::OK, "{path}");
        assert!(head.body.is_empty(), "{path}");
        assert_security_headers(&head);
        for method in [Method::POST, Method::PUT, Method::DELETE] {
            let answer = request(method.clone(), path).await;
            assert_eq!(
                answer.status,
                StatusCode::METHOD_NOT_ALLOWED,
                "{method} {path}"
            );
        }
    }
}

#[tokio::test]
async fn health_is_unchanged() {
    let health = fetch("/v1/health").await;
    assert_eq!(health.status, StatusCode::OK);
    assert_eq!(health.body, b"ok");
    assert!(health
        .headers
        .get(header::CONTENT_SECURITY_POLICY)
        .is_none());
}

/// `/mcp` still answers, and the page describes exactly the tools it offers.
#[tokio::test]
async fn page_lists_the_tools_the_server_offers() {
    let app = build_app(common::fixture_app_state());
    let call = |body: Value, session: Option<&str>| {
        let mut request = Request::builder()
            .method(Method::POST)
            .uri("/mcp")
            .header(header::HOST, "localhost")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream");
        if let Some(session) = session {
            request = request.header("mcp-session-id", session);
        }
        request.body(Body::from(body.to_string())).unwrap()
    };
    let initialize = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": {"name": "test", "version": "0.1"}
        }
    });
    let hello = send(&app, call(initialize, None)).await;
    assert_eq!(hello.status, StatusCode::OK, "{}", hello.text());
    let session = hello.headers["mcp-session-id"].to_str().unwrap();
    let initialized = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    send(&app, call(initialized, Some(session))).await;
    let list = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"});
    let listed = send(&app, call(list, Some(session))).await;
    let message: Value = listed
        .text()
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .find_map(|data| serde_json::from_str(data).ok())
        .unwrap_or_else(|| panic!("no message in {}", listed.text()));
    let offered: BTreeSet<&str> = message["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();

    let page = fetch("/").await;
    let described: BTreeSet<&str> = page
        .text()
        .split("<dt><code>")
        .skip(1)
        .map(|rest| rest.split_once('<').unwrap().0)
        .collect();
    assert_eq!(described, offered);
}
