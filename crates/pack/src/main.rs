//! tokito-mcp-pack — builds `symbols.sqlite` from the pinned symbol libraries
//! listed in `sources.json`, plus a `manifest.json` + `build.log` for PR review.
//!
//! `symbols.sqlite` is the single shipped catalog: symbol bodies (geometry)
//! together with the FTS index. It is the one artifact the hosted server
//! consumes.

use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::Context;
use clap::Parser;
use tracing_subscriber::EnvFilter;

mod catalog;
mod emit;
mod footprint_source;
mod git_source;
mod ingest;
mod kicad;
mod report;
mod sexpr;
mod sources;

#[derive(Debug, Parser)]
#[command(name = "tokito-mcp-pack", version)]
struct Args {
    /// Source manifest: repositories, pins, licences, in priority order.
    #[arg(long)]
    sources: PathBuf,

    /// Directory with one Git checkout per source, named by its id. See
    /// scripts/fetch-sources.sh.
    #[arg(long)]
    checkouts: PathBuf,

    /// Output path for the built `symbols.sqlite`.
    #[arg(long)]
    out: PathBuf,

    /// Clean kicad-footprints checkout at an exact reviewed revision.
    #[arg(long, requires = "footprints_commit")]
    footprints_src: Option<PathBuf>,

    #[arg(long, requires = "footprints_src")]
    footprints_commit: Option<String>,
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let args = Args::parse();
    let out_dir = args.out.parent().unwrap_or(Path::new("."));
    let t_total = Instant::now();

    let sources = sources::load(&args.sources)?;
    let mut parsed = Vec::with_capacity(sources.len());
    for spec in &sources {
        let items = ingest::ingest_source(spec, &args.checkouts.join(&spec.id))
            .with_context(|| format!("source {}", spec.id))?;
        tracing::info!(source = %spec.id, symbols = items.len(), "ingested");
        parsed.push(items);
    }
    let catalog = catalog::assemble(&sources, parsed);
    let findings = &catalog.findings;
    if findings.is_fatal() {
        let log = report::write_failed_build_log(out_dir, findings)?;
        anyhow::bail!(
            "{} library collisions, {} duplicate ids, {} dangling extends; see {log:?}",
            findings.library_collisions.len(),
            findings.duplicate_ids.len(),
            findings.dangling_extends.len(),
        );
    }
    tracing::info!(secs = t_total.elapsed().as_secs_f32(), "ingest done");

    if args.out.exists() {
        std::fs::remove_file(&args.out)?;
    }
    let t_emit = Instant::now();
    let mut conn = tokito_symbols::db::open_for_build(&args.out)?;
    let stats = emit::build(&mut conn, &sources, &catalog)?;
    let mut missing_footprints = Vec::new();
    if let Some((source, revision)) = args.footprints_src.zip(args.footprints_commit) {
        let count = footprint_source::pack(&mut conn, &source, &revision)?;
        tracing::info!(count, %revision, "packed exact KiCad footprints");
        missing_footprints = report::collect_missing_footprints(&conn)?;
    }

    // Write generator metadata into the meta table. `source_commit` is the
    // first source's pin, as it was when there was only one source.
    let source_commit = &sources[0].commit;
    let generated_at = time::OffsetDateTime::now_utc()
        .replace_nanosecond(0)?
        .format(&time::format_description::well_known::Rfc3339)?;
    let generator_version = env!("CARGO_PKG_VERSION");
    write_meta(&conn, "source_commit", source_commit)?;
    write_meta(&conn, "generator_version", generator_version)?;
    write_meta(&conn, "generated_at", &generated_at)?;
    write_meta(&conn, "symbol_count", &stats.symbol_count.to_string())?;
    write_meta(&conn, "lib_count", &stats.lib_count.to_string())?;

    // Compact the file so the released artifact is minimal.
    conn.execute_batch("VACUUM;")?;

    let top_libs = report::collect_top_libs(&conn, 15)?;
    let packed_sources = tokito_symbols::db::sources(&conn)?;
    drop(conn);

    tracing::info!(
        libs = stats.lib_count,
        symbols = stats.symbol_count,
        roots = stats.root_count,
        extending = stats.extends_count,
        retired = catalog.retired.len(),
        pinless = findings.pinless.len(),
        kicad_copies = findings.kicad_copies.len(),
        dropped_alternates = findings.dropped_alternates.len(),
        secs = t_emit.elapsed().as_secs_f32(),
        "emit done"
    );

    // --- report ---
    let mut rep = report::Report::new(
        &stats,
        source_commit.clone(),
        generator_version.to_string(),
        generated_at,
        tokito_symbols::CURRENT_SCHEMA_VERSION,
        packed_sources,
    );
    rep.top_libs = top_libs;
    rep.missing_footprints = missing_footprints;
    report::record_artifact(&mut rep.manifest, &args.out)?;

    let manifest_path = report::write_manifest(out_dir, &rep.manifest)?;
    let log_path = report::write_build_log(out_dir, &rep, findings)?;
    tracing::info!(manifest = ?manifest_path, log = ?log_path, "report written");

    let size = std::fs::metadata(&args.out)?.len();
    tracing::info!(
        out = ?args.out,
        size_mb = size as f32 / 1_048_576.0,
        total_secs = t_total.elapsed().as_secs_f32(),
        "build complete"
    );

    Ok(())
}

fn write_meta(conn: &rusqlite::Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO meta(key, value) VALUES(?1, ?2)",
        rusqlite::params![key, value],
    )?;
    Ok(())
}
