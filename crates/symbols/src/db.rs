//! Database open / migration / version-check.

use rusqlite::{Connection, OpenFlags};
use std::path::Path;

use crate::{
    model::{CatalogSource, Origin},
    Error, Result, CURRENT_SCHEMA_VERSION, MIN_COMPATIBLE_VERSION, SCHEMA_SQL,
};

/// Open the artifact read-only with mmap enabled. Used by the server at boot
/// and by the desktop's catalog loader (`tokito-catalog`).
pub fn open_read_only(path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.pragma_update(None, "mmap_size", 268_435_456_i64)?; // 256 MB
    conn.pragma_update(None, "query_only", true)?;
    check_schema_version(&conn)?;
    Ok(conn)
}

/// Open (or create) a database for writing — used by the builder. Applies the
/// canonical schema if the tables don't exist.
pub fn open_for_build(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path)?;
    conn.execute_batch(SCHEMA_SQL)?;
    conn.execute(
        "INSERT OR REPLACE INTO meta(key, value) VALUES('schema_version', ?1)",
        rusqlite::params![CURRENT_SCHEMA_VERSION.to_string()],
    )?;
    Ok(conn)
}

/// Whether the artifact records sources and retired symbols. Both tables were
/// added together without a schema bump, so older artifacts have neither.
pub(crate) fn has_sources(conn: &Connection) -> rusqlite::Result<bool> {
    conn.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'source')",
    )?
    .query_row([], |row| row.get(0))
}

/// The catalog's sources in priority order; empty for an older artifact.
pub fn sources(conn: &Connection) -> Result<Vec<CatalogSource>> {
    if !has_sources(conn)? {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(
        "SELECT name, repository, revision, license, attribution, license_exception, retired,
                (SELECT COUNT(*) FROM symbol s JOIN lib l ON l.id = s.lib_id
                  WHERE l.source_id = source.id)
              + (SELECT COUNT(*) FROM retired_symbol r WHERE r.source_id = source.id),
                license_url, changes
           FROM source ORDER BY id",
    )?;
    let sources = stmt
        .query_map([], |row| {
            Ok(CatalogSource {
                origin: origin_from_row(row)?,
                license_exception: row.get(5)?,
                license_url: row.get(8)?,
                changes: row.get(9)?,
                retired: row.get(6)?,
                symbol_count: row.get::<_, i64>(7)? as u64,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(sources)
}

/// Reads columns 0..5: `name, repository, revision, license, attribution`.
pub(crate) fn origin_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Origin> {
    Ok(Origin {
        source: row.get(0)?,
        repository: row.get(1)?,
        commit: row.get(2)?,
        license: row.get(3)?,
        attribution: row.get(4)?,
    })
}

fn check_schema_version(conn: &Connection) -> Result<()> {
    let v: u32 = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'schema_version'",
            [],
            |r| r.get::<_, String>(0),
        )?
        .parse()
        .unwrap_or(0);
    if !(MIN_COMPATIBLE_VERSION..=CURRENT_SCHEMA_VERSION).contains(&v) {
        return Err(Error::SchemaVersionMismatch {
            artifact: v,
            min: MIN_COMPATIBLE_VERSION,
            current: CURRENT_SCHEMA_VERSION,
        });
    }
    Ok(())
}
