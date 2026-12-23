//! The landing page at `/` and its files under `/assets/`.
//!
//! Everything is embedded in the binary. Each asset is served under a name that
//! carries a hash of its content, so browsers and the edge can cache it for good
//! while the page itself is always revalidated. The files refer to each other by
//! plain name (`/assets/site.css`), and [`SITE`] swaps in the hashed names once.

use std::collections::HashMap;
use std::sync::LazyLock;

use axum::{
    body::Bytes,
    extract::Path,
    http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use sha2::{Digest, Sha256};

const CSS: &str = "text/css; charset=utf-8";
const HTML: &str = "text/html; charset=utf-8";
const JS: &str = "text/javascript; charset=utf-8";
const PNG: &str = "image/png";
const SVG: &str = "image/svg+xml";
const TEXT: &str = "text/plain; charset=utf-8";
const WOFF2: &str = "font/woff2";

const CONTENT_SECURITY_POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; \
     font-src 'self'; img-src 'self'; connect-src 'self'; form-action 'self'; \
     base-uri 'none'; frame-ancestors 'none'";

macro_rules! asset {
    ($name:literal, $content_type:expr) => {
        (
            $name,
            $content_type,
            include_bytes!(concat!("../assets/", $name)).as_slice(),
        )
    };
}

/// A file may refer only to files listed above it.
const ASSETS: &[(&str, &str, &[u8])] = &[
    asset!("ibm-plex-mono-400.woff2", WOFF2),
    asset!("ibm-plex-mono-500.woff2", WOFF2),
    asset!("ibm-plex-sans-400.woff2", WOFF2),
    asset!("ibm-plex-sans-500.woff2", WOFF2),
    asset!("ibm-plex-sans-600.woff2", WOFF2),
    asset!("ibm-plex-OFL.txt", TEXT),
    asset!("tokito-mark.svg", SVG),
    asset!("og.png", PNG),
    asset!("site.css", CSS),
    asset!("sources.js", JS),
    asset!("symbol.js", JS),
    asset!("app.js", JS),
];

const INDEX: &str = include_str!("../assets/index.html");

struct Asset {
    content_type: &'static str,
    body: Bytes,
}

struct Site {
    index: String,
    index_etag: String,
    /// Keyed by hashed name.
    assets: HashMap<String, Asset>,
}

static SITE: LazyLock<Site> = LazyLock::new(|| {
    let mut renames: Vec<(String, String)> = Vec::new();
    let mut assets = HashMap::new();
    for &(name, content_type, source) in ASSETS {
        let body = match std::str::from_utf8(source) {
            Ok(text) => Bytes::from(link(text, &renames)),
            Err(_) => Bytes::from_static(source),
        };
        let (stem, extension) = name
            .rsplit_once('.')
            .expect("asset names have an extension");
        let hashed = format!("{stem}.{}.{extension}", content_hash(&body));
        renames.push((format!("/assets/{name}"), format!("/assets/{hashed}")));
        assets.insert(hashed, Asset { content_type, body });
    }
    let index = link(INDEX, &renames);
    Site {
        index_etag: format!("\"{}\"", content_hash(index.as_bytes())),
        index,
        assets,
    }
});

fn link(text: &str, renames: &[(String, String)]) -> String {
    renames
        .iter()
        .fold(text.to_owned(), |text, (from, to)| text.replace(from, to))
}

fn content_hash(bytes: &[u8]) -> String {
    hex::encode(&Sha256::digest(bytes)[..8])
}

pub fn routes() -> Router {
    Router::new()
        .route("/", get(index))
        .route("/assets/{name}", get(asset))
}

async fn index(headers: HeaderMap) -> Response {
    let site = &*SITE;
    let caching = [
        (header::ETAG, site.index_etag.as_str()),
        (header::CACHE_CONTROL, "no-cache"),
    ];
    if matches_etag(&headers, &site.index_etag) {
        return (StatusCode::NOT_MODIFIED, SECURITY_HEADERS, caching).into_response();
    }
    (
        SECURITY_HEADERS,
        caching,
        [(header::CONTENT_TYPE, HTML)],
        site.index.as_str(),
    )
        .into_response()
}

async fn asset(Path(name): Path<String>) -> Response {
    let Some(asset) = SITE.assets.get(&name) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    (
        SECURITY_HEADERS,
        [
            (header::CONTENT_TYPE, asset.content_type),
            (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
        ],
        asset.body.clone(),
    )
        .into_response()
}

const SECURITY_HEADERS: [(HeaderName, HeaderValue); 3] = [
    (
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CONTENT_SECURITY_POLICY),
    ),
    (
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    ),
    (
        header::REFERRER_POLICY,
        HeaderValue::from_static("strict-origin-when-cross-origin"),
    ),
];

/// `If-None-Match` compares weakly, and the edge may have marked the tag weak.
fn matches_etag(headers: &HeaderMap, etag: &str) -> bool {
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .any(|tag| tag == "*" || tag.trim_start_matches("W/") == etag)
}
