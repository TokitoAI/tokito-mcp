//! REST face â€” exercise every endpoint through the assembled router via
//! tower::ServiceExt::oneshot. No port binding, no async tasks beyond the
//! single request future.

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use http_body_util::BodyExt;
use serde_json::Value;
use tokito_mcp_server::build_app;
use tower::ServiceExt;

mod common;

#[tokio::test]
async fn footprint_endpoint_returns_only_an_exact_catalog_match() {
    let revision = "a".repeat(40);
    let digest = "b".repeat(64);
    let source = "(footprint \"Chip\")\n";
    let state = common::fixture_app_state_with(|conn| {
        conn.execute(
            "INSERT INTO footprint_source VALUES ('Test', 'Chip', ?1, ?2, ?3)",
            rusqlite::params![revision, source, digest],
        )
        .unwrap();
    });
    let app = build_app(state);
    for (path, status) in [
        ("/v1/footprints/Test/Chip", StatusCode::OK),
        ("/v1/footprints/Test/chip", StatusCode::NOT_FOUND),
        ("/v1/footprints/Test/a%2Fb", StatusCode::BAD_REQUEST),
    ] {
        let response = app
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), status, "{path}");
        if status == StatusCode::OK {
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            let payload: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(payload["footprint_id"], "Test:Chip");
            assert_eq!(payload["source_revision"], revision);
            assert_eq!(payload["source_sha256"], digest);
            assert_eq!(payload["source"], source);
        }
    }
}

async fn request_json(uri: &str) -> (StatusCode, Value) {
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
    let json: Value = serde_json::from_slice(&body)
        .unwrap_or_else(|_| panic!("non-JSON body for {uri}: {:?}", body));
    (status, json)
}

#[tokio::test]
async fn health_endpoint_returns_ok() {
    let app = build_app(common::fixture_app_state());
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/v1/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(body.as_ref(), b"ok");
}

#[tokio::test]
async fn manifest_reports_fixture_counts() {
    let (status, v) = request_json("/v1/manifest").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["source_commit"], "test-fixture");
    assert_eq!(v["schema_version"], 2);
    assert_eq!(v["symbol_count"], 3);
    assert_eq!(v["lib_count"], 2);
}

#[tokio::test]
async fn libraries_returns_two_with_counts() {
    let (status, v) = request_json("/v1/libraries").await;
    assert_eq!(status, StatusCode::OK);
    let arr = v.as_array().unwrap();
    assert_eq!(arr.len(), 2);
    let by_name: std::collections::HashMap<_, _> = arr
        .iter()
        .map(|r| {
            (
                r["name"].as_str().unwrap(),
                r["symbol_count"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(by_name["Device"], 1);
    assert_eq!(by_name["Amplifier_Op"], 2);
}

#[tokio::test]
async fn search_opamp_returns_both_op_symbols() {
    let (status, v) = request_json("/v1/search?q=opamp&limit=10").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["query"], "opamp");
    let items = v["items"].as_array().unwrap();
    assert!(items.len() >= 2);
    let names: Vec<&str> = items.iter().map(|i| i["name"].as_str().unwrap()).collect();
    assert!(names.contains(&"ROOT_OP"));
    assert!(names.contains(&"LMxxx_A"));
}

#[tokio::test]
async fn search_scoped_by_lib_drops_others() {
    let (status, v) = request_json("/v1/search?q=opamp&lib=Device&limit=10").await;
    assert_eq!(status, StatusCode::OK);
    let items = v["items"].as_array().unwrap();
    assert!(items.is_empty(), "Device has no opamps");
}

#[tokio::test]
async fn search_empty_query_returns_400() {
    let (status, v) = request_json("/v1/search?q=&limit=10").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "bad_request");
}

#[tokio::test]
async fn get_root_symbol_returns_body() {
    let (status, v) = request_json("/v1/symbols/Device/R").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["name"], "R");
    assert!(v["parent"].is_null());
    assert_eq!(v["body"]["pins"].as_array().unwrap().len(), 2);
    assert_eq!(v["body"]["graphics"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn get_extending_child_returns_parent_body() {
    let (status, v) = request_json("/v1/symbols/Amplifier_Op/LMxxx_A").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["name"], "LMxxx_A");
    let parent = v["parent"].as_array().unwrap();
    assert_eq!(parent[0], "Amplifier_Op");
    assert_eq!(parent[1], "ROOT_OP");
    assert_eq!(
        v["body"]["pins"].as_array().unwrap().len(),
        5,
        "inherits parent pins"
    );
    assert_eq!(v["description"], "Single low-noise opamp, DIP-8");
    assert_eq!(v["fp_filters"], "DIP-8*");
}

#[tokio::test]
async fn get_missing_symbol_returns_404() {
    let (status, v) = request_json("/v1/symbols/Device/NoSuchSymbol").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(v["error"]["code"], "not_found");
}

#[tokio::test]
async fn list_lib_symbols_paginates() {
    let (status, v) = request_json("/v1/libraries/Amplifier_Op/symbols?limit=1&offset=0").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["lib"], "Amplifier_Op");
    assert_eq!(v["total"], 2);
    assert_eq!(v["limit"], 1);
    assert_eq!(v["items"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn part_offer_query_returns_procurement_hint() {
    let (status, v) =
        request_json("/v1/part-offer-query?symbol_id=Device:R&value=330&package=R_0603&market=IN")
            .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["symbol_id"], "Device:R");
    assert_eq!(v["procurement_query"], "330 resistor, 0603 package");
    assert_eq!(v["exact_mpn"], Value::Null);
    let domains = v["distributor_domains"].as_array().unwrap();
    assert!(domains.iter().any(|d| d == "digikey.in"));
}

#[tokio::test]
async fn part_offer_query_requires_symbol_key() {
    let (status, v) = request_json("/v1/part-offer-query?value=330").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "bad_request");
}

#[tokio::test]
async fn manifest_and_symbols_name_their_source() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("symbols.sqlite");
    let conn = tokito_symbols::db::open_for_build(&path).unwrap();
    conn.execute_batch(
        "INSERT INTO source VALUES
           (1, 'new', 'https://example.invalid/r', printf('%040d', 1),
            'CC-BY-SA-4.0 WITH KiCad-libraries-exception', 'exception text', 'Someone', 0,
            'https://example.invalid/l', 'converted'),
           (2, 'old', 'https://example.invalid/r', printf('%040d', 2), 'CC-BY-4.0', NULL, 'Someone', 1, NULL, NULL);
         INSERT INTO lib(id, name, source_id) VALUES (1, 'Device', 1);
         INSERT INTO symbol(lib_id, name) VALUES (1, 'R'), (1, 'C');
         INSERT INTO meta VALUES ('symbol_count', '2');",
    )
    .unwrap();
    let body = postcard::to_stdvec(&tokito_symbols::model::SymbolBody::default()).unwrap();
    conn.execute(
        "INSERT INTO retired_symbol VALUES
           (1, 2, 'Device', 'R_Old', 'R', '', '', '', '', '', NULL, ?1, 'postcard-v1')",
        [body],
    )
    .unwrap();
    drop(conn);
    let app = build_app(tokito_mcp_server::state::AppState::open(&path, 16).unwrap());
    let get = async |uri: &str| -> Value {
        let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{uri}");
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    };

    let manifest = get("/v1/manifest").await;
    assert_eq!(manifest["symbol_count"], 2, "retired ids are not counted");
    assert_eq!(
        manifest["sources"],
        serde_json::json!([
            {
                "source": "new",
                "repository": "https://example.invalid/r",
                "commit": format!("{:040}", 1),
                "license": "CC-BY-SA-4.0 WITH KiCad-libraries-exception",
                "license_exception": "exception text",
                "license_url": "https://example.invalid/l",
                "changes": "converted",
                "attribution": "Someone",
                "retired": false,
                "symbol_count": 2,
            },
            {
                "source": "old",
                "repository": "https://example.invalid/r",
                "commit": format!("{:040}", 2),
                "license": "CC-BY-4.0",
                "attribution": "Someone",
                "retired": true,
                "symbol_count": 1,
            },
        ])
    );

    let live = get("/v1/symbols/Device/R").await;
    assert_eq!(
        live["origin"],
        serde_json::json!({
            "source": "new",
            "repository": "https://example.invalid/r",
            "commit": format!("{:040}", 1),
            "license": "CC-BY-SA-4.0 WITH KiCad-libraries-exception",
            "attribution": "Someone",
        })
    );
    assert_eq!(
        get("/v1/symbols/Device/R_Old").await["origin"]["source"],
        "old"
    );
    assert_eq!(get("/v1/libraries/Device/symbols").await["total"], 2);
    assert_eq!(get("/v1/libraries").await[0]["symbol_count"], 2);
}

#[tokio::test]
async fn unknown_origin_and_sources_are_omitted() {
    let (_, symbol) = request_json("/v1/symbols/Device/R").await;
    assert!(symbol.get("origin").is_none());
    let (_, manifest) = request_json("/v1/manifest").await;
    assert!(manifest.get("sources").is_none());
}
