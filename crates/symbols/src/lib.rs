//! tokito-symbols — shared crate for the KiCad symbol catalog.
//!
//! Storage: SQLite (+ FTS5) for catalog and search; postcard-encoded BLOBs
//! for symbol bodies. Extends children carry NULL body — the resolver walks
//! `parent_id` until a non-NULL body is found, then overlays the child's
//! property columns onto the parent's body.

pub mod db;
pub mod footprints;
pub mod model;
pub mod part_id;
pub mod resolver;
pub mod search;

/// Embedded canonical schema. The builder runs this on a fresh database;
/// the server expects it to already exist.
pub const SCHEMA_SQL: &str = include_str!("schema.sql");

/// Bump on any breaking schema or body-format change. Version 2 added the
/// generated-symbol tables. Generated symbols are now served by tokito-api
/// and no reader ever required those tables (v1 artifacts never had them),
/// so dropping them from the schema is not a breaking change: artifacts with
/// or without them read identically. The `source` and `retired_symbol` tables
/// are additive in the same way: older readers never query them, and this
/// build reads artifacts without them (no origin, no retired ids).
pub const CURRENT_SCHEMA_VERSION: u32 = 2;

/// Oldest schema version this build still understands.
pub const MIN_COMPATIBLE_VERSION: u32 = 1;

/// Maximum `extends` chain depth the resolver will walk before giving up.
/// Max observed depth in the CERN library is 4; this is 2× headroom.
pub const MAX_EXTENDS_DEPTH: u32 = 8;

/// Current body-blob format tag. Stored in `symbol.body_format`.
pub const BODY_FORMAT_POSTCARD_V1: &str = "postcard-v1";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("sqlite: {0}")]
    Sql(#[from] rusqlite::Error),
    #[error("postcard decode: {0}")]
    Postcard(#[from] postcard::Error),
    #[error("schema version mismatch: artifact={artifact} supported={min}..={current}")]
    SchemaVersionMismatch {
        artifact: u32,
        min: u32,
        current: u32,
    },
    #[error("symbol {lib:?}:{name:?} not found")]
    SymbolNotFound { lib: String, name: String },
    #[error("search query is not valid FTS5 syntax: {0}")]
    InvalidQuery(String),
    #[error("search query has too many terms or `*` prefixes")]
    QueryTooBroad,
    #[error("extends chain exceeds depth cap of {0}")]
    ExtendsDepthExceeded(u32),
    #[error("body has unknown format tag: {0:?}")]
    UnknownBodyFormat(String),
}

pub type Result<T> = std::result::Result<T, Error>;

/// Fixed, client-safe message for [`Error::InvalidQuery`]. The variant's own
/// `Display` embeds the raw rusqlite detail (useful server-side — logs,
/// `Debug` output, `Display` in this crate's own tests) but that detail must
/// never reach the client: it's free-form, SQLite-version-dependent text
/// that can name real schema internals (e.g. `"no such column: filters"`).
/// REST and MCP both surface this constant instead of `Error::to_string()`
/// (TokitoAI/tokito-mcp#106 review, round 2).
pub const INVALID_QUERY_CLIENT_MESSAGE: &str = "search query is not valid FTS5 syntax";
