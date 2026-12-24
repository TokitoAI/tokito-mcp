//! App state shared across handlers.
//!
//! Handlers reach SQLite only through [`Pool::run`], which keeps queries off
//! the async workers and lets them run side by side.
//!
//! The official catalog is the baked SQLite artifact. Generated symbols come
//! from tokito-api on demand through [`GeneratedApi`]; without one configured
//! there is no generated catalog, so search returns official rows and
//! generated lookups find nothing.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use rusqlite::Connection;
use serde::Serialize;
use serde_json::Value;
use tokito_symbols::{
    model::{CatalogSource, ResolvedSymbol, SymbolRef},
    part_id::PartId,
    Error as SymErr,
};

use crate::error::AppError;
use crate::generated_api::{GeneratedApi, GeneratedStatus, GENERATED_LIB_PREFIX};
use crate::pool::Pool;

/// Reciprocal-rank-fusion constant, as in tokito-api's `fuse`.
const RRF_K: f64 = 60.0;
/// `degraded` marker for a search whose generated half failed.
pub const GENERATED_UNAVAILABLE: &str = "generated_unavailable";

#[derive(Clone)]
pub struct AppState {
    pub pool: Pool,
    pub resolver: tokito_symbols::resolver::Resolver,
    pub manifest: Arc<Manifest>,
    /// tokito-api's generated catalog, when configured.
    pub generated: Option<Arc<GeneratedApi>>,
}

/// What `/v1/manifest` returns. Loaded from the artifact at boot. The counts
/// cover the searchable catalog; retired symbols are counted only in `sources`.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Manifest {
    pub source_commit: String,
    pub generator_version: String,
    pub schema_version: u32,
    pub symbol_count: u64,
    pub lib_count: u64,
    pub generated_at: Option<String>,
    /// Omitted for an artifact that does not record its sources.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<CatalogSource>,
}

/// A merged search answer. `degraded` lists what could not be searched.
#[derive(Debug)]
pub struct SearchResult {
    pub items: Vec<SymbolRef>,
    pub degraded: Vec<&'static str>,
}

/// The two ways `get_symbol_provenance` names a revision.
pub enum ProvenanceKey {
    Revision(String),
    Symbol { lib: String, name: String },
}

impl AppState {
    pub fn open(db_path: &Path, cache_capacity: u64) -> Result<Self, AppError> {
        let connections = (0..Pool::default_size())
            .map(|_| tokito_symbols::db::open_read_only(db_path))
            .collect::<Result<Vec<_>, _>>()?;
        let manifest = load_manifest(&connections[0]);
        Ok(Self {
            pool: Pool::new(connections),
            resolver: tokito_symbols::resolver::Resolver::new(cache_capacity),
            manifest: Arc::new(manifest),
            generated: None,
        })
    }

    pub fn with_generated(mut self, api: GeneratedApi) -> Self {
        self.generated = Some(Arc::new(api));
        self
    }

    pub fn generated_status(&self) -> GeneratedStatus {
        self.generated
            .as_ref()
            .map(|api| api.status())
            .unwrap_or_default()
    }

    /// Search the official catalog and, concurrently, tokito-api's generated
    /// catalog, then fuse the two rankings (see [`fuse`]). A `lib` filter
    /// reaches the generated catalog only when it names a `generated:`
    /// library. If the generated half fails or runs past its budget, the
    /// official rows come back with `degraded: ["generated_unavailable"]`.
    pub async fn search(
        &self,
        query: String,
        limit: u32,
        lib: Option<String>,
    ) -> Result<SearchResult, AppError> {
        let generated = self.generated.clone().filter(|_| {
            lib.as_deref()
                .is_none_or(|lib| lib.starts_with(GENERATED_LIB_PREFIX))
        });
        let official = {
            let (query, lib) = (query.clone(), lib.clone());
            self.pool.run(move |conn| {
                tokito_symbols::search::search(
                    conn,
                    tokito_symbols::search::SearchOpts {
                        query: &query,
                        limit,
                        lib_filter: lib.as_deref(),
                    },
                )
            })
        };
        // With a lib filter the API cannot narrow, so ask for its full page
        // and keep that library's rows.
        let generated_limit = if lib.is_some() { 200 } else { limit };
        let generated = async {
            match generated {
                Some(api) => Some(api.search(&query, generated_limit).await),
                None => None,
            }
        };
        let (official, generated) = tokio::join!(official, generated);
        let official = official??;
        let mut degraded = Vec::new();
        let generated = match generated {
            Some(Ok(mut rows)) => {
                if let Some(lib) = lib.as_deref() {
                    rows.retain(|row| row.lib == lib);
                }
                rows
            }
            Some(Err(_)) => {
                degraded.push(GENERATED_UNAVAILABLE);
                Vec::new()
            }
            None => Vec::new(),
        };
        Ok(SearchResult {
            items: fuse([official, generated], limit as usize),
            degraded,
        })
    }

    /// One symbol by `(lib, name)`: `generated:` libraries from tokito-api,
    /// every other library from the official catalog.
    pub async fn get_symbol(
        &self,
        lib: String,
        name: String,
    ) -> Result<Arc<ResolvedSymbol>, AppError> {
        if lib.starts_with(GENERATED_LIB_PREFIX) {
            let found = match &self.generated {
                Some(api) => api
                    .symbol(&lib, &name)
                    .await
                    .map_err(|_| AppError::GeneratedUnavailable)?,
                None => None,
            };
            return found.ok_or(AppError::Symbols(SymErr::SymbolNotFound { lib, name }));
        }
        let resolver = self.resolver.clone();
        let resolved = self
            .pool
            .run(move |conn| resolver.resolve(conn, &lib, &name))
            .await??;
        Ok(resolved)
    }

    /// The current generated revision of an exact part identity.
    pub async fn resolve_by_mpn(
        &self,
        part: &PartId,
    ) -> Result<Option<Arc<ResolvedSymbol>>, AppError> {
        match &self.generated {
            Some(api) => api
                .resolve_by_mpn(part)
                .await
                .map_err(|_| AppError::GeneratedUnavailable),
            None => Ok(None),
        }
    }

    /// The provenance record, plus `withdrawn` and `superseded_by`.
    pub async fn provenance(&self, key: &ProvenanceKey) -> Result<Option<Value>, AppError> {
        let Some(api) = &self.generated else {
            return Ok(None);
        };
        match key {
            ProvenanceKey::Revision(id) => api.provenance_for_revision(id).await,
            ProvenanceKey::Symbol { lib, name } => api.provenance_for_symbol(lib, name).await,
        }
        .map_err(|_| AppError::GeneratedUnavailable)
    }
}

/// Merge ranked lists by reciprocal rank fusion: a row at 1-based rank `r`
/// in a list scores `1 / (60 + r)`, summed over the lists it appears in.
/// BM25 and Postgres ranks are not comparable, so only positions are used.
/// Rows dedupe on `(lib, name)`; ties sort by `lib`, then `name`. `score` is
/// set to the negated fused value, so it stays lower-is-better and is
/// comparable only within one response.
pub fn fuse<const N: usize>(lists: [Vec<SymbolRef>; N], limit: usize) -> Vec<SymbolRef> {
    let mut fused: HashMap<(String, String), (f64, SymbolRef)> = HashMap::new();
    for list in lists {
        let mut seen = HashSet::new();
        let mut rank = 0usize;
        for row in list {
            let key = (row.lib.clone(), row.name.clone());
            if !seen.insert(key.clone()) {
                continue;
            }
            rank += 1;
            let rrf = 1.0 / (RRF_K + rank as f64);
            fused.entry(key).or_insert((0.0, row)).0 += rrf;
        }
    }
    let mut rows: Vec<(f64, SymbolRef)> = fused.into_values().collect();
    rows.sort_by(|(a_score, a), (b_score, b)| {
        b_score
            .total_cmp(a_score)
            .then_with(|| a.lib.cmp(&b.lib))
            .then_with(|| a.name.cmp(&b.name))
    });
    rows.truncate(limit);
    rows.into_iter()
        .map(|(score, mut row)| {
            row.score = -score as f32;
            row
        })
        .collect()
}

fn load_manifest(conn: &Connection) -> Manifest {
    let mut m = Manifest::default();
    let mut stmt = match conn.prepare("SELECT key, value FROM meta") {
        Ok(s) => s,
        Err(_) => return m,
    };
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)));
    if let Ok(rows) = rows {
        for r in rows.flatten() {
            match r.0.as_str() {
                "source_commit" => m.source_commit = r.1,
                "generator_version" => m.generator_version = r.1,
                "schema_version" => m.schema_version = r.1.parse().unwrap_or(0),
                "symbol_count" => m.symbol_count = r.1.parse().unwrap_or(0),
                "lib_count" => m.lib_count = r.1.parse().unwrap_or(0),
                "generated_at" => m.generated_at = Some(r.1),
                _ => {}
            }
        }
    }
    m.sources = tokito_symbols::db::sources(conn).unwrap_or_else(|error| {
        tracing::error!(%error, "cannot read the catalog's sources");
        Vec::new()
    });
    m
}

#[cfg(test)]
mod tests {
    use super::fuse;
    use tokito_symbols::model::{Source, SymbolRef};

    fn row(lib: &str, name: &str, source: Source) -> SymbolRef {
        SymbolRef {
            lib: lib.into(),
            name: name.into(),
            ref_des: "U".into(),
            description: String::new(),
            keywords: String::new(),
            pin_count: 8,
            score: 0.0,
            preferred: source == Source::Official,
            source,
        }
    }

    #[test]
    fn fuse_interleaves_by_rank_and_scores_lower_is_better() {
        let official = vec![
            row("Amp", "A1", Source::Official),
            row("Amp", "A2", Source::Official),
        ];
        let generated = vec![row("generated:ti", "G1", Source::Generated)];
        let merged = fuse([official, generated], 10);
        let names: Vec<_> = merged.iter().map(|r| r.name.as_str()).collect();
        // A1 and G1 tie at rank 1 (1/61); the tie breaks on lib.
        assert_eq!(names, ["A1", "G1", "A2"]);
        assert!((merged[0].score + 1.0 / 61.0).abs() < 1e-6);
        assert!(merged[0].score <= merged[1].score && merged[1].score < merged[2].score);
        assert_eq!(merged[1].source, Source::Generated);
    }

    #[test]
    fn fuse_dedupes_on_lib_and_name_and_truncates() {
        let a = vec![
            row("L", "X", Source::Official),
            row("L", "Y", Source::Official),
        ];
        let b = vec![
            row("L", "Y", Source::Official),
            row("L", "Z", Source::Official),
        ];
        let merged = fuse([a, b], 2);
        let names: Vec<_> = merged.iter().map(|r| r.name.as_str()).collect();
        // Y is rank 2 in one list and rank 1 in the other: 1/62 + 1/61.
        assert_eq!(names, ["Y", "X"]);
    }
}
