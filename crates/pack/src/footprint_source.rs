use std::path::Path;

use anyhow::{bail, Context};
use rusqlite::{params, Connection};
use sha2::Digest;
use tokito_symbols::footprints::{FootprintId, MAX_SOURCE_BYTES};

use crate::git_source;

pub fn pack(conn: &mut Connection, root: &Path, revision: &str) -> anyhow::Result<usize> {
    let mut entries = git_source::list(root, revision)?;
    entries.retain(|entry| footprint_path(&entry.path).is_some());
    if entries.is_empty() {
        bail!("footprint commit contains no admitted entries");
    }
    let tx = conn.transaction()?;
    {
        let mut insert = tx.prepare("INSERT INTO footprint_source(library, name, revision, source, sha256) VALUES(?1, ?2, ?3, ?4, ?5)")?;
        git_source::read(root, &entries, MAX_SOURCE_BYTES, |entry, source| {
            let path = &entry.path;
            let id = footprint_path(path)
                .and_then(|(library, name)| FootprintId::new(library, name))
                .with_context(|| format!("unsupported footprint ID: {path}"))?;
            let digest = hex::encode(sha2::Sha256::digest(&source));
            insert.execute(params![
                id.library,
                id.name,
                revision,
                String::from_utf8(source)?,
                digest
            ])?;
            Ok(())
        })?;
    }
    tx.commit()?;
    Ok(entries.len())
}

/// `Lib.pretty/Name.kicad_mod` → `(Lib, Name)`.
fn footprint_path(path: &str) -> Option<(&str, &str)> {
    let (library, name) = path.split_once('/')?;
    let library = library.strip_suffix(".pretty")?;
    let name = name.strip_suffix(".kicad_mod")?;
    (!name.contains('/')).then_some((library, name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, process::Command};

    #[test]
    fn packs_committed_bytes_under_exact_case_sensitive_identity() {
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path();
        let git = |args: &[&str]| {
            let result = Command::new("git")
                .current_dir(root)
                .args(args)
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            String::from_utf8(result.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-q"]);
        git(&["config", "core.autocrlf", "false"]);
        fs::create_dir(root.join("Test.pretty")).unwrap();
        let path = root.join("Test.pretty/Chip.kicad_mod");
        let original = "(footprint \"Chip\")\n";
        fs::write(&path, original).unwrap();
        git(&["add", "--all"]);
        git(&[
            "-c",
            "user.name=Tokito Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "fixture",
        ]);
        let revision = git(&["rev-parse", "HEAD"]);
        fs::write(&path, "local edit").unwrap();
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(tokito_symbols::SCHEMA_SQL).unwrap();
        assert!(pack(&mut conn, root, &"0".repeat(40)).is_err());
        assert_eq!(pack(&mut conn, root, &revision).unwrap(), 1);
        let lookup = |id| {
            tokito_symbols::footprints::lookup(&conn, &FootprintId::parse(id).unwrap()).unwrap()
        };
        assert!(lookup("Test:chip").is_none());
        let record = lookup("Test:Chip").unwrap();
        assert_eq!(record.source, original);
        assert_eq!(
            record.sha256,
            hex::encode(sha2::Sha256::digest(original.as_bytes()))
        );
        assert_eq!(record.revision, revision);
    }
}
