//! Emit `manifest.json` + `build.log` alongside the SQLite artifacts.
//!
//! These are the human-reviewable artifacts when CERN updates roll in: the
//! manifest pins source commit + sizes + checksums; the build log is the
//! text reviewers actually diff in PRs.

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::Serialize;

use tokito_symbols::model::CatalogSource;

use crate::{catalog::Findings, emit::Stats};

#[derive(Debug, Clone, Serialize)]
pub struct Manifest {
    pub source_commit: String,
    pub generator_version: String,
    pub schema_version: u32,
    pub generated_at: String,
    pub lib_count: u64,
    pub symbol_count: u64,
    pub root_count: u64,
    pub extends_count: u64,
    pub sources: Vec<CatalogSource>,
    pub artifacts: Vec<Artifact>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Artifact {
    pub name: String,
    pub size_bytes: u64,
    pub blake3: String,
}

pub struct Report {
    pub manifest: Manifest,
    pub top_libs: Vec<(String, u64)>,
    /// Per source, live symbols naming a footprint this catalog lacks. Empty
    /// when the build packed no footprints.
    pub missing_footprints: Vec<(String, u64)>,
}

impl Report {
    pub fn new(
        stats: &Stats,
        source_commit: String,
        generator_version: String,
        generated_at: String,
        schema_version: u32,
        sources: Vec<CatalogSource>,
    ) -> Self {
        Self {
            manifest: Manifest {
                source_commit,
                generator_version,
                schema_version,
                generated_at,
                lib_count: stats.lib_count as u64,
                symbol_count: stats.symbol_count as u64,
                root_count: stats.root_count as u64,
                extends_count: stats.extends_count as u64,
                sources,
                artifacts: vec![],
            },
            top_libs: vec![],
            missing_footprints: vec![],
        }
    }
}

/// Compute size + blake3 for one file and add it to the manifest.
pub fn record_artifact(manifest: &mut Manifest, path: &Path) -> std::io::Result<()> {
    let bytes = std::fs::read(path)?;
    let hash = blake3::hash(&bytes);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    manifest.artifacts.push(Artifact {
        name,
        size_bytes: bytes.len() as u64,
        blake3: hash.to_hex().to_string(),
    });
    Ok(())
}

/// Query the catalog for the largest libraries by symbol count.
pub fn collect_top_libs(
    conn: &rusqlite::Connection,
    limit: u32,
) -> rusqlite::Result<Vec<(String, u64)>> {
    let mut stmt = conn.prepare(
        "SELECT l.name, COUNT(s.id) AS n FROM lib l \
         LEFT JOIN symbol s ON s.lib_id = l.id \
         GROUP BY l.id ORDER BY n DESC, l.name LIMIT ?1",
    )?;
    let rows = stmt
        .query_map([limit], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Count live symbols whose `Footprint` is not among the packed footprints.
pub fn collect_missing_footprints(
    conn: &rusqlite::Connection,
) -> rusqlite::Result<Vec<(String, u64)>> {
    let mut stmt = conn.prepare(
        "SELECT o.name, COUNT(*) FROM symbol s
           JOIN lib l ON l.id = s.lib_id JOIN source o ON o.id = l.source_id
          WHERE s.footprint <> '' AND NOT EXISTS (
                SELECT 1 FROM footprint_source f
                 WHERE f.library = substr(s.footprint, 1, instr(s.footprint, ':') - 1)
                   AND f.name = substr(s.footprint, instr(s.footprint, ':') + 1))
          GROUP BY o.id ORDER BY o.id",
    )?;
    let rows = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get::<_, i64>(1)? as u64)))?
        .collect();
    rows
}

pub fn write_manifest(out_dir: &Path, manifest: &Manifest) -> std::io::Result<PathBuf> {
    let path = out_dir.join("manifest.json");
    let text = serde_json::to_string_pretty(manifest)?;
    std::fs::write(&path, text)?;
    Ok(path)
}

/// Write the findings alone, for a build they stop.
pub fn write_failed_build_log(out_dir: &Path, findings: &Findings) -> std::io::Result<PathBuf> {
    let path = out_dir.join("build.log");
    let mut f = std::fs::File::create(&path)?;
    writeln!(f, "tokito-mcp-pack build FAILED")?;
    writeln!(f, "=====================================")?;
    writeln!(f)?;
    write_findings(&mut f, findings)?;
    Ok(path)
}

fn write_findings(f: &mut impl Write, findings: &Findings) -> std::io::Result<()> {
    for (title, list) in [
        ("Library name collisions", &findings.library_collisions),
        ("Duplicate ids", &findings.duplicate_ids),
        ("Dangling extends", &findings.dangling_extends),
        ("Symbols without pins", &findings.pinless),
        (
            "Left out as copies of official KiCad symbols",
            &findings.kicad_copies,
        ),
        (
            "Packed without a contradicting alternate drawing",
            &findings.dropped_alternates,
        ),
    ] {
        writeln!(f, "{title}: {}", list.len())?;
        for item in list {
            writeln!(f, "  - {item}")?;
        }
    }
    writeln!(f)
}

pub fn write_build_log(
    out_dir: &Path,
    report: &Report,
    findings: &Findings,
) -> std::io::Result<PathBuf> {
    let path = out_dir.join("build.log");
    let mut f = std::fs::File::create(&path)?;
    let m = &report.manifest;

    writeln!(f, "tokito-mcp-pack build report")?;
    writeln!(f, "=====================================")?;
    writeln!(f)?;
    writeln!(f, "Generated:  {}", m.generated_at)?;
    writeln!(f, "Generator:  tokito-mcp-pack {}", m.generator_version)?;
    writeln!(f, "Schema:     v{}", m.schema_version)?;
    writeln!(f)?;
    writeln!(f, "Totals")?;
    writeln!(f, "------")?;
    writeln!(f, "  Libraries:        {}", m.lib_count)?;
    writeln!(
        f,
        "  Symbols:          {}  ({} root + {} extending)",
        m.symbol_count, m.root_count, m.extends_count
    )?;
    writeln!(f)?;

    writeln!(f, "Sources")?;
    writeln!(f, "-------")?;
    for s in &m.sources {
        let origin = &s.origin;
        writeln!(
            f,
            "  {:24}  {:>6}  {}{}",
            origin.source,
            s.symbol_count,
            origin.license,
            if s.retired {
                "  (retired: resolvable, not searched or in the totals)"
            } else {
                ""
            }
        )?;
        writeln!(f, "    {} @ {}", origin.repository, origin.commit)?;
    }
    writeln!(f)?;

    if !report.top_libs.is_empty() {
        writeln!(f, "Top libraries by symbol count")?;
        writeln!(f, "-----------------------------")?;
        for (name, n) in &report.top_libs {
            writeln!(f, "  {:35}  {:>6}", name, n)?;
        }
        writeln!(f)?;
    }

    if !m.artifacts.is_empty() {
        writeln!(f, "Artifacts")?;
        writeln!(f, "---------")?;
        for a in &m.artifacts {
            let mb = a.size_bytes as f64 / 1_048_576.0;
            writeln!(
                f,
                "  {:24}  {:>7.2} MB   blake3:{}…",
                a.name,
                mb,
                &a.blake3[..16]
            )?;
        }
        writeln!(f)?;
    }

    if !report.missing_footprints.is_empty() {
        writeln!(f, "Symbols naming a footprint this catalog lacks")?;
        writeln!(f, "---------------------------------------------")?;
        for (source, n) in &report.missing_footprints {
            writeln!(f, "  {source:24}  {n:>6}")?;
        }
        writeln!(f)?;
    }

    write_findings(&mut f, findings)?;

    Ok(path)
}
