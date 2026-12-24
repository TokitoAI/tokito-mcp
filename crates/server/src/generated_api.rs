//! Client for tokito-api's generated-symbol read routes (tokito#1370).
//!
//! Generated symbols live only in tokito-api. This server keeps no copy and
//! runs no background job: each request that needs a generated symbol asks
//! the API, with the read-only catalog token as a bearer.
//!
//! - Search calls `GET /v1/generated/search` with a 2 s budget.
//! - Identity lookups ask `GET /v1/generated/resolve` or
//!   `GET /v1/generated/symbols/{lib}/{name}` which revision is current, then
//!   fetch its body with `GET /v1/generated/{revision_id}`. Bodies are cached
//!   by revision id in a bounded LRU with no expiry: the id is the SHA-256 of
//!   the symbol text (checked on every fetch), so it always names the same
//!   bytes. The identity-to-revision answer is never cached, because a
//!   withdrawal or a supersession can change it.
//! - Provenance always calls the API, so `withdrawn` and `superseded_by` are
//!   fresh.
//!
//! Every failure (transport, timeout, a non-success status, a body that does
//! not decode or fails its checks) is [`Unavailable`]. A 404 counts as "no
//! such revision" only when its body is the API's `{"status":"not_found"}`,
//! so a missing route or a proxy error page is never reported as an unknown
//! part.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::header::{HeaderValue, AUTHORIZATION};
use reqwest::{StatusCode, Url};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;
use tokito_symbols::{
    model::{ResolvedSymbol, Source, SymbolRef},
    part_id::PartId,
};

/// Library-id prefix of every generated symbol.
pub const GENERATED_LIB_PREFIX: &str = "generated:";
/// Budget for the generated half of a search. The base FTS5 query runs
/// concurrently; past this the response carries `degraded`.
pub const SEARCH_BUDGET: Duration = Duration::from_secs(2);
/// Budget for a whole generated lookup (identity call plus body fetch). It
/// sits inside the 5 s request timeout so an outage answers with
/// `generated_unavailable` rather than a 408.
pub const LOOKUP_BUDGET: Duration = Duration::from_secs(4);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const USER_AGENT: &str = concat!("tokito-mcp/", env!("CARGO_PKG_VERSION"));
const SEARCH_SCHEMA: &str = "tokito.generated-search.v1";
const CURRENT_SCHEMA: &str = "tokito.generated-current.v1";
/// The API clamps `limit` to the same range.
const MAX_SEARCH_LIMIT: u32 = 200;

/// The generated catalog could not answer. Details are logged, never sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unavailable;

/// The `generated` object in `/v1/manifest`.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct GeneratedStatus {
    /// Whether the API URL and token are configured.
    pub configured: bool,
    /// Outcome of the most recent API call; `null` before the first one.
    pub api_reachable: Option<bool>,
    /// RFC 3339 time of the most recent successful API call.
    pub last_ok_at: Option<String>,
    /// Requests since start whose generated half failed: searches answered
    /// with `degraded`, and lookups answered with `generated_unavailable`.
    pub degraded_total: u64,
}

#[derive(Debug, thiserror::Error)]
enum ApiError {
    #[error("transport: {0}")]
    Transport(#[from] reqwest::Error),
    #[error("budget of {0:?} exceeded")]
    Timeout(Duration),
    #[error("unexpected status {0}")]
    Status(StatusCode),
    #[error("response body over {MAX_RESPONSE_BYTES} bytes")]
    TooLarge,
    #[error("decode: {0}")]
    Decode(#[from] serde_json::Error),
    #[error("invalid response: {0}")]
    Invalid(String),
}

pub struct GeneratedApi {
    client: reqwest::Client,
    base: Url,
    authorization: HeaderValue,
    bodies: moka::sync::Cache<String, Arc<ResolvedSymbol>>,
    health: Mutex<Health>,
    degraded_total: AtomicU64,
}

#[derive(Default)]
struct Health {
    api_reachable: Option<bool>,
    last_ok_at: Option<String>,
}

impl GeneratedApi {
    /// `base_url` is the API origin, e.g. `http://ai:8080`. `body_cache` bounds
    /// the number of revision bodies kept in memory.
    pub fn new(base_url: &str, token: &str, body_cache: u64) -> anyhow::Result<Self> {
        let base = Url::parse(base_url.trim())?;
        if !matches!(base.scheme(), "http" | "https") || base.cannot_be_a_base() {
            anyhow::bail!("generated API URL must be an http(s) origin");
        }
        let token = token.trim();
        if token.is_empty() {
            anyhow::bail!("generated API token is empty");
        }
        let mut authorization = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| anyhow::anyhow!("generated API token is not a valid header value"))?;
        authorization.set_sensitive(true);
        let client = reqwest::Client::builder()
            .https_only(base.scheme() == "https")
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(USER_AGENT)
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(LOOKUP_BUDGET)
            .build()?;
        Ok(Self {
            client,
            base,
            authorization,
            bodies: moka::sync::Cache::new(body_cache.max(1)),
            health: Mutex::new(Health::default()),
            degraded_total: AtomicU64::new(0),
        })
    }

    pub fn status(&self) -> GeneratedStatus {
        let health = self.health.lock().unwrap_or_else(|p| p.into_inner());
        GeneratedStatus {
            configured: true,
            api_reachable: health.api_reachable,
            last_ok_at: health.last_ok_at.clone(),
            degraded_total: self.degraded_total.load(Ordering::Relaxed),
        }
    }

    /// Generated search hits, best first. `score` is left at 0; the caller
    /// fuses ranks. A query with no plain terms matches nothing and makes no
    /// call.
    pub async fn search(&self, query: &str, limit: u32) -> Result<Vec<SymbolRef>, Unavailable> {
        let terms = plain_terms(query);
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        let limit = limit.clamp(1, MAX_SEARCH_LIMIT).to_string();
        let mut url = self.url(&["v1", "generated", "search"]);
        url.query_pairs_mut()
            .append_pair("q", &terms)
            .append_pair("limit", &limit);
        self.observe("search", SEARCH_BUDGET, async {
            let body: SearchResponse = self
                .get_json(url)
                .await?
                .ok_or(ApiError::Status(StatusCode::NOT_FOUND))?;
            if body.schema_version != SEARCH_SCHEMA {
                return Err(ApiError::Invalid(format!(
                    "search schema {:?}",
                    body.schema_version
                )));
            }
            Ok(body
                .items
                .into_iter()
                .map(|item| SymbolRef {
                    lib: item.lib,
                    name: item.name,
                    ref_des: item.reference_prefix,
                    description: item.description,
                    keywords: item.keywords,
                    pin_count: item.pin_count,
                    score: 0.0,
                    source: Source::Generated,
                    preferred: false,
                })
                .collect())
        })
        .await
    }

    /// The current revision of an exact part identity.
    pub async fn resolve_by_mpn(
        &self,
        part: &PartId,
    ) -> Result<Option<Arc<ResolvedSymbol>>, Unavailable> {
        let mut url = self.url(&["v1", "generated", "resolve"]);
        url.query_pairs_mut()
            .append_pair("manufacturer", &part.manufacturer_norm)
            .append_pair("mpn", &part.mpn)
            .append_pair("package", &part.package);
        self.observe("resolve", LOOKUP_BUDGET, async {
            let Some(id) = self.current(url).await? else {
                return Ok(None);
            };
            let symbol = self
                .body(&id, |r| {
                    r.part_id.manufacturer_norm == part.manufacturer_norm
                        && r.part_id.mpn == part.mpn
                        && r.part_id.package == part.package
                })
                .await?;
            Ok(Some(symbol))
        })
        .await
    }

    /// The current revision of a `generated:` library symbol.
    pub async fn symbol(
        &self,
        lib: &str,
        name: &str,
    ) -> Result<Option<Arc<ResolvedSymbol>>, Unavailable> {
        let url = self.url(&["v1", "generated", "symbols", lib, name]);
        self.observe("symbol", LOOKUP_BUDGET, async {
            let Some(id) = self.current(url).await? else {
                return Ok(None);
            };
            let symbol = self
                .body(&id, |r| {
                    r.library_id.lib == lib && r.library_id.name == name
                })
                .await?;
            Ok(Some(symbol))
        })
        .await
    }

    /// Provenance of an exact revision, withdrawn and superseded ones
    /// included. Never cached.
    pub async fn provenance_for_revision(
        &self,
        revision_id: &str,
    ) -> Result<Option<Value>, Unavailable> {
        self.observe("provenance", LOOKUP_BUDGET, async {
            self.provenance(revision_id).await
        })
        .await
    }

    /// Provenance of the current revision of a `generated:` library symbol.
    pub async fn provenance_for_symbol(
        &self,
        lib: &str,
        name: &str,
    ) -> Result<Option<Value>, Unavailable> {
        let url = self.url(&["v1", "generated", "symbols", lib, name]);
        self.observe("provenance", LOOKUP_BUDGET, async {
            match self.current(url).await? {
                Some(id) => self.provenance(&id).await,
                None => Ok(None),
            }
        })
        .await
    }

    /// Run one API operation under `budget`, record its outcome for the
    /// manifest, and log the failure detail server-side.
    async fn observe<T>(
        &self,
        operation: &'static str,
        budget: Duration,
        call: impl std::future::Future<Output = Result<T, ApiError>>,
    ) -> Result<T, Unavailable> {
        let result = match tokio::time::timeout(budget, call).await {
            Ok(result) => result,
            Err(_) => Err(ApiError::Timeout(budget)),
        };
        let mut health = self.health.lock().unwrap_or_else(|p| p.into_inner());
        match result {
            Ok(value) => {
                health.api_reachable = Some(true);
                health.last_ok_at = Some(now_rfc3339());
                Ok(value)
            }
            Err(error) => {
                health.api_reachable = Some(false);
                self.degraded_total.fetch_add(1, Ordering::Relaxed);
                tracing::warn!(operation, %error, "generated API call failed");
                Err(Unavailable)
            }
        }
    }

    async fn current(&self, url: Url) -> Result<Option<String>, ApiError> {
        let Some(current) = self.get_json::<Current>(url).await? else {
            return Ok(None);
        };
        if current.schema_version != CURRENT_SCHEMA {
            return Err(ApiError::Invalid(format!(
                "current schema {:?}",
                current.schema_version
            )));
        }
        Ok(Some(current.revision_id))
    }

    /// The body of `revision_id`, from the cache or fetched, verified and
    /// parsed. `matches` checks that the revision is the one the identity
    /// call named; a revision the API serves for another identity is refused.
    async fn body(
        &self,
        revision_id: &str,
        matches: impl FnOnce(&Revision) -> bool,
    ) -> Result<Arc<ResolvedSymbol>, ApiError> {
        if let Some(hit) = self.bodies.get(revision_id) {
            return Ok(hit);
        }
        let revision = self.revision(revision_id).await?.ok_or_else(|| {
            ApiError::Invalid(format!("current revision {revision_id} is missing"))
        })?;
        if !matches(&revision) {
            return Err(ApiError::Invalid(format!(
                "revision {revision_id} does not match the requested identity"
            )));
        }
        let symbol =
            tokito_mcp_pack::resolve_generated_revision(&tokito_mcp_pack::GeneratedRevision {
                revision_id: &revision.revision_id,
                content_hash: &revision.content_hash,
                manufacturer_norm: &revision.part_id.manufacturer_norm,
                mpn: &revision.part_id.mpn,
                package: &revision.part_id.package,
                lib: &revision.library_id.lib,
                name: &revision.library_id.name,
                reference_prefix: &revision.reference_prefix,
                description: &revision.description,
                keywords: &revision.keywords,
                datasheet: &revision.datasheet,
                footprint: &revision.footprint,
                pin_count: revision.pin_count,
                symbol_text: &revision.symbol_tokito_sym,
            })
            .map_err(|error| ApiError::Invalid(error.to_string()))?;
        let symbol = Arc::new(symbol);
        self.bodies.insert(revision_id.to_string(), symbol.clone());
        Ok(symbol)
    }

    async fn provenance(&self, revision_id: &str) -> Result<Option<Value>, ApiError> {
        let Some(revision) = self.revision(revision_id).await? else {
            return Ok(None);
        };
        public_provenance(
            revision_id,
            &revision.provenance,
            revision.withdrawn.as_ref(),
            revision.superseded_by,
        )
        .map(Some)
    }

    async fn revision(&self, revision_id: &str) -> Result<Option<Revision>, ApiError> {
        let url = self.url(&["v1", "generated", revision_id]);
        let Some(revision) = self.get_json::<Revision>(url).await? else {
            return Ok(None);
        };
        if revision.revision_id != revision_id {
            return Err(ApiError::Invalid(format!(
                "asked for revision {revision_id}, got {}",
                revision.revision_id
            )));
        }
        Ok(Some(revision))
    }

    /// GET a JSON body. `Ok(None)` is the API's own 404 `not_found`.
    async fn get_json<T: DeserializeOwned>(&self, url: Url) -> Result<Option<T>, ApiError> {
        let mut response = self
            .client
            .get(url)
            .header(AUTHORIZATION, self.authorization.clone())
            .send()
            .await?;
        let status = response.status();
        if status != StatusCode::OK && status != StatusCode::NOT_FOUND {
            return Err(ApiError::Status(status));
        }
        if response
            .content_length()
            .is_some_and(|n| n > MAX_RESPONSE_BYTES as u64)
        {
            return Err(ApiError::TooLarge);
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if bytes.len() + chunk.len() > MAX_RESPONSE_BYTES {
                return Err(ApiError::TooLarge);
            }
            bytes.extend_from_slice(&chunk);
        }
        if status == StatusCode::NOT_FOUND {
            return match serde_json::from_slice::<NotFound>(&bytes) {
                Ok(body) if body.status == "not_found" => Ok(None),
                _ => Err(ApiError::Status(status)),
            };
        }
        Ok(Some(serde_json::from_slice(&bytes)?))
    }

    fn url(&self, segments: &[&str]) -> Url {
        let mut url = self.base.clone();
        url.set_query(None);
        url.path_segments_mut()
            .expect("checked in new: the base URL has a path")
            .pop_if_empty()
            .extend(segments);
        url
    }
}

/// One allowlisted key of the public provenance record.
enum Keep {
    /// Copied when it holds no object: a string, number, bool, null, or an
    /// array of those.
    Leaf,
    /// Rebuilt from its own allowlist when it is an object.
    Object(&'static [(&'static str, Keep)]),
}

/// What the public faces serve of tokito-api's stored provenance
/// (tokito#1370). Everything else is dropped, including any key the API adds
/// later: the model ids (`pipeline.extractor_model`,
/// `pipeline.dsvire_model_ids`, `pipeline.dsvire_index_version`) are never
/// public. tokito-api's authenticated by-id route keeps the full record.
const PUBLIC_PROVENANCE: &[(&str, Keep)] = &[
    ("revision_id", Keep::Leaf),
    (
        "part_id",
        Keep::Object(&[
            ("manufacturer_norm", Keep::Leaf),
            ("mpn", Keep::Leaf),
            ("package", Keep::Leaf),
        ]),
    ),
    (
        "library_id",
        Keep::Object(&[("lib", Keep::Leaf), ("name", Keep::Leaf)]),
    ),
    (
        "evidence",
        Keep::Object(&[
            ("datasheet_id", Keep::Leaf),
            ("content_sha256", Keep::Leaf),
            ("region_ids", Keep::Leaf),
        ]),
    ),
    (
        "pipeline",
        Keep::Object(&[
            ("extractor_version", Keep::Leaf),
            ("compiler_version", Keep::Leaf),
            ("layout_policy_version", Keep::Leaf),
        ]),
    ),
    ("status", Keep::Leaf),
    ("published_at", Keep::Leaf),
    ("content_hash", Keep::Leaf),
];

/// The public provenance record: the allowlisted part of `provenance`, plus
/// `withdrawn` (null, or only `{at}`: never who withdrew it or why) and
/// `superseded_by`. A withdrawal without a string `at` is an error, never
/// null, so a withdrawn revision cannot look live.
fn public_provenance(
    revision_id: &str,
    provenance: &Value,
    withdrawn: Option<&Value>,
    superseded_by: Option<String>,
) -> Result<Value, ApiError> {
    let Value::Object(provenance) = provenance else {
        return Err(ApiError::Invalid(format!(
            "revision {revision_id} provenance is not an object"
        )));
    };
    let mut public = allowlisted(provenance, PUBLIC_PROVENANCE);
    let withdrawn = match withdrawn {
        None | Some(Value::Null) => Value::Null,
        Some(withdrawal) => match withdrawal.get("at") {
            Some(Value::String(at)) => serde_json::json!({ "at": at }),
            _ => {
                return Err(ApiError::Invalid(format!(
                    "revision {revision_id} withdrawal has no `at`"
                )))
            }
        },
    };
    public.insert("withdrawn".into(), withdrawn);
    public.insert(
        "superseded_by".into(),
        superseded_by.map_or(Value::Null, Value::String),
    );
    Ok(Value::Object(public))
}

fn allowlisted(
    source: &serde_json::Map<String, Value>,
    keep: &[(&str, Keep)],
) -> serde_json::Map<String, Value> {
    let mut out = serde_json::Map::new();
    for (key, rule) in keep {
        let kept = match (rule, source.get(*key)) {
            (Keep::Leaf, Some(value)) if holds_no_object(value) => Some(value.clone()),
            (Keep::Object(inner), Some(Value::Object(value))) => {
                Some(Value::Object(allowlisted(value, inner)))
            }
            _ => None,
        };
        if let Some(value) = kept {
            out.insert((*key).to_string(), value);
        }
    }
    out
}

fn holds_no_object(value: &Value) -> bool {
    match value {
        Value::Object(_) => false,
        Value::Array(items) => items.iter().all(holds_no_object),
        _ => true,
    }
}

/// Reduce a query to plain terms, by tokito-catalog's `sanitize_fts_query`
/// rule: alphanumerics and `_` are kept, every other character separates
/// terms. The API matches every term, with prefixes allowed.
pub fn plain_terms(query: &str) -> String {
    let spaced: String = query
        .chars()
        .map(|ch| {
            if ch.is_alphanumeric() || ch == '_' {
                ch
            } else {
                ' '
            }
        })
        .collect();
    spaced.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn now_rfc3339() -> String {
    time::OffsetDateTime::now_utc()
        .replace_nanosecond(0)
        .ok()
        .and_then(|now| {
            now.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
        .unwrap_or_default()
}

#[derive(Deserialize)]
struct NotFound {
    status: String,
}

#[derive(Deserialize)]
struct SearchResponse {
    schema_version: String,
    items: Vec<SearchItem>,
}

#[derive(Deserialize)]
struct SearchItem {
    lib: String,
    name: String,
    reference_prefix: String,
    description: String,
    keywords: String,
    pin_count: u16,
}

#[derive(Deserialize)]
struct Current {
    schema_version: String,
    revision_id: String,
}

#[derive(Deserialize)]
struct Revision {
    revision_id: String,
    content_hash: String,
    part_id: RevisionPartId,
    library_id: RevisionLibraryId,
    reference_prefix: String,
    description: String,
    keywords: String,
    datasheet: String,
    footprint: String,
    pin_count: i64,
    symbol_tokito_sym: String,
    provenance: Value,
    withdrawn: Option<Value>,
    superseded_by: Option<String>,
}

#[derive(Deserialize)]
struct RevisionPartId {
    manufacturer_norm: String,
    mpn: String,
    package: String,
}

#[derive(Deserialize)]
struct RevisionLibraryId {
    lib: String,
    name: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_terms_keeps_alphanumerics_and_underscore_only() {
        assert_eq!(plain_terms("TPS5430*"), "TPS5430");
        assert_eq!(
            plain_terms("name:op-amp \"low noise\""),
            "name op amp low noise"
        );
        assert_eq!(plain_terms("AND_gate  NOT"), "AND_gate NOT");
        assert_eq!(plain_terms("*()\""), "");
    }

    #[test]
    fn urls_encode_each_path_segment() {
        let api = GeneratedApi::new("http://ai:8080", "t", 1).unwrap();
        let url = api.url(&[
            "v1",
            "generated",
            "symbols",
            "generated:texas instruments",
            "A/B",
        ]);
        assert_eq!(
            url.as_str(),
            "http://ai:8080/v1/generated/symbols/generated:texas%20instruments/A%2FB"
        );
    }

    #[test]
    fn new_rejects_a_non_http_url_and_an_empty_token() {
        assert!(GeneratedApi::new("ftp://ai", "t", 1).is_err());
        assert!(GeneratedApi::new("http://ai:8080", "  ", 1).is_err());
    }

    #[test]
    fn public_provenance_keeps_only_the_allowlist() {
        let stored = serde_json::json!({
            "revision_id": "gen_sha256_ab",
            "part_id": {"manufacturer_norm": "ti", "mpn": "X1", "package": "SO-8", "added": "p"},
            "library_id": {"lib": "generated:ti", "name": "X1"},
            "evidence": {"datasheet_id": "d", "content_sha256": "c", "region_ids": ["r_1"]},
            "pipeline": {
                "extractor_version": "tokito-api.symbol-extractor@0.4.1",
                "compiler_version": "c@1",
                "layout_policy_version": "l@1",
                "extractor_model": "model-a",
                "dsvire_index_version": "index@1",
                "dsvire_model_ids": ["model-b"],
            },
            "status": {"nested": "object where a leaf belongs"},
            "published_at": "2026-12-01T09:00:00Z",
            "content_hash": "sha256:ab",
            "added_later": "secret",
        });
        let withdrawal = serde_json::json!({
            "actor": "0a0a0a0a-0a0a-4a0a-8a0a-0a0a0a0a0a0a",
            "at": "2026-12-01T09:01:00Z",
            "reason": "free text",
        });
        let public = public_provenance(
            "gen_sha256_ab",
            &stored,
            Some(&withdrawal),
            Some("gen_sha256_cd".into()),
        )
        .unwrap();
        assert_eq!(
            public,
            serde_json::json!({
                "revision_id": "gen_sha256_ab",
                "part_id": {"manufacturer_norm": "ti", "mpn": "X1", "package": "SO-8"},
                "library_id": {"lib": "generated:ti", "name": "X1"},
                "evidence": {"datasheet_id": "d", "content_sha256": "c", "region_ids": ["r_1"]},
                "pipeline": {
                    "extractor_version": "tokito-api.symbol-extractor@0.4.1",
                    "compiler_version": "c@1",
                    "layout_policy_version": "l@1",
                },
                "published_at": "2026-12-01T09:00:00Z",
                "content_hash": "sha256:ab",
                "withdrawn": {"at": "2026-12-01T09:01:00Z"},
                "superseded_by": "gen_sha256_cd",
            })
        );
    }

    #[test]
    fn public_provenance_refuses_a_withdrawal_without_at() {
        let stored = serde_json::json!({"revision_id": "gen_sha256_ab"});
        for withdrawal in [
            serde_json::json!({"actor": "a", "reason": "r"}),
            serde_json::json!({"at": 7}),
            serde_json::json!("2026-12-01T09:01:00Z"),
        ] {
            assert!(matches!(
                public_provenance("gen_sha256_ab", &stored, Some(&withdrawal), None),
                Err(ApiError::Invalid(_))
            ));
        }
        let live = public_provenance("gen_sha256_ab", &stored, Some(&Value::Null), None).unwrap();
        assert!(live["withdrawn"].is_null());
    }
}
