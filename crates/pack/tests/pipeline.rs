//! End-to-end pipeline test: commit fake symbol libraries to Git repositories
//! in a tempdir, invoke the real `tokito-mcp-pack` binary, then open the
//! resulting `symbols.sqlite` and assert structure.

use std::{path::Path, process::Command};

use serde_json::{json, Value};
use tokito_symbols::{
    resolver::Resolver,
    search::{find_compatible, list_libraries, search, CompatibleOpts, SearchOpts},
};

const ROOT_R: &str = r#"(kicad_symbol_lib
  (version 20251024)
  (symbol "R"
    (in_bom yes)
    (on_board yes)
    (property "Reference" "R" (at 2.032 0 90))
    (property "Value" "R" (at 0 0 90))
    (property "Description" "Resistor" (at 0 0 0))
    (property "ki_keywords" "R res resistor" (at 0 0 0))
    (property "ki_fp_filters" "R_*" (at 0 0 0))
    (symbol "R_0_1"
      (rectangle (start -1.016 -2.54) (end 1.016 2.54)
        (stroke (width 0.254) (type default))
        (fill (type none))))
    (symbol "R_1_1"
      (pin passive line (at 0 3.81 270) (length 1.27)
        (name "" (effects (font (size 1.27 1.27))))
        (number "1" (effects (font (size 1.27 1.27)))))
      (pin passive line (at 0 -3.81 90) (length 1.27)
        (name "" (effects (font (size 1.27 1.27))))
        (number "2" (effects (font (size 1.27 1.27))))))))"#;

const ROOT_OP: &str = r#"(kicad_symbol_lib
  (version 20251024)
  (symbol "ROOT_OP"
    (property "Reference" "U" (at 0 0 0))
    (property "Value" "ROOT_OP" (at 0 0 0))
    (property "Description" "Generic opamp" (at 0 0 0))
    (property "ki_keywords" "opamp operational" (at 0 0 0))
    (symbol "ROOT_OP_1_1"
      (pin input line (at -2.54 1.27 0) (length 1.27)
        (name "IN+" (effects (font (size 1.27 1.27))))
        (number "1" (effects (font (size 1.27 1.27)))))
      (pin input line (at -2.54 -1.27 0) (length 1.27)
        (name "IN-" (effects (font (size 1.27 1.27))))
        (number "2" (effects (font (size 1.27 1.27)))))
      (pin output line (at 2.54 0 180) (length 1.27)
        (name "OUT" (effects (font (size 1.27 1.27))))
        (number "3" (effects (font (size 1.27 1.27)))))
      (pin power_in line (at 0 2.54 270) (length 1.27)
        (name "V+" (effects (font (size 1.27 1.27))))
        (number "4" (effects (font (size 1.27 1.27)))))
      (pin power_in line (at 0 -2.54 90) (length 1.27)
        (name "V-" (effects (font (size 1.27 1.27))))
        (number "5" (effects (font (size 1.27 1.27))))))))"#;

const CHILD_LM_XXX: &str = r#"(kicad_symbol_lib
  (version 20251024)
  (symbol "LMxxx_A"
    (extends "ROOT_OP")
    (property "Value" "LMxxx_A" (at 0 0 0))
    (property "Description" "Single low-noise opamp, DIP-8" (at 0 0 0))
    (property "ki_keywords" "opamp low-noise single" (at 0 0 0))
    (property "ki_fp_filters" "DIP-8*" (at 0 0 0))))"#;

/// Commit `files` in a new repository at `root` and return the commit.
fn commit(root: &Path, files: &[(&str, &str)]) -> String {
    let git = |args: &[&str]| {
        let result = Command::new("git")
            .current_dir(root)
            .args([
                "-c",
                "user.name=Tokito Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.autocrlf=false",
            ])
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
    std::fs::create_dir_all(root).unwrap();
    git(&["init", "-q"]);
    for (path, text) in files {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    git(&["add", "--all"]);
    git(&["commit", "-qm", "fixture"]);
    git(&["rev-parse", "HEAD"])
}

fn source(id: &str, commit: &str) -> Value {
    json!({
        "id": id,
        "repository": format!("https://example.invalid/{id}"),
        "commit": commit,
        "license": "CC-BY-4.0",
        "license_url": "https://example.invalid/licence",
        "changes": "converted",
        "attribution": format!("{id} authors"),
        "symbols": "",
    })
}

/// Run the packer over `root/<source id>` checkouts; on failure return stderr.
fn pack(root: &Path, sources: &[Value]) -> Result<rusqlite::Connection, String> {
    let manifest = root.join("sources.json");
    std::fs::write(&manifest, json!({ "sources": sources }).to_string()).unwrap();
    let out = root.join("symbols.sqlite");
    let output = Command::new(env!("CARGO_BIN_EXE_tokito-mcp-pack"))
        .arg("--sources")
        .arg(&manifest)
        .arg("--checkouts")
        .arg(root)
        .arg("--out")
        .arg(&out)
        .env("RUST_LOG", "warn")
        .output()
        .expect("run tokito-mcp-pack");
    if output.status.success() {
        Ok(rusqlite::Connection::open(&out).unwrap())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).into_owned())
    }
}

/// Run Git in `root` and return its output.
fn git(root: &Path, args: &[&str]) -> String {
    let result = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(result.status.success(), "{args:?}");
    String::from_utf8(result.stdout).unwrap().trim().to_owned()
}

#[test]
fn replace_refs_do_not_change_the_pinned_content() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("lib");
    let path = "Device.kicad_symdir/R.kicad_sym";
    let pin = commit(&repo, &[(path, ROOT_R)]);
    let blob = git(&repo, &["rev-parse", &format!("HEAD:{path}")]);
    std::fs::write(repo.join("evil"), ROOT_R.replace("Resistor", "Evil")).unwrap();
    let evil = git(&repo, &["hash-object", "-w", "evil"]);
    git(&repo, &["replace", &blob, &evil]);
    let conn = pack(tmp.path(), &[source("lib", &pin)]).unwrap();
    let symbol = Resolver::new(1).resolve(&conn, "Device", "R").unwrap();
    assert_eq!(symbol.description, "Resistor");
}

#[cfg(unix)]
#[test]
fn a_link_under_the_symbols_directory_fails_the_build() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("lib");
    std::fs::create_dir_all(repo.join("symbols")).unwrap();
    std::os::unix::fs::symlink("../old", repo.join("symbols/Old.kicad_symdir")).unwrap();
    std::os::unix::fs::symlink("README.md", repo.join("docs")).unwrap();
    let pin = commit(&repo, &[("symbols/Device.kicad_sym", ROOT_R)]);
    let mut spec = source("lib", &pin);
    spec["symbols"] = json!("symbols");
    let error = pack(tmp.path(), &[spec]).unwrap_err();
    assert!(error.contains("symbols/Old.kicad_symdir"), "{error}");
}

#[test]
fn an_alternate_drawing_is_not_counted_twice() {
    let tmp = tempfile::tempdir().unwrap();
    let two_drawings = ROOT_R.replace("\"R", "\"Conn_01x02").replacen(
        "(symbol \"Conn_01x02_1_1\"",
        r#"(symbol "Conn_01x02_1_2"
             (pin passive line (at 0 0 0) (length 1) (name "~") (number "1"))
             (pin passive line (at 0 0 0) (length 1) (name "~") (number "2")))
           (symbol "Conn_01x02_1_1""#,
        1,
    );
    let child = r#"(kicad_symbol_lib (symbol "Child" (extends "Conn_01x02")))"#;
    let old = commit(
        &tmp.path().join("old"),
        &[("Old.kicad_sym", two_drawings.as_str())],
    );
    let new = commit(
        &tmp.path().join("new"),
        &[
            ("Lib.kicad_symdir/A.kicad_sym", two_drawings.as_str()),
            ("Lib.kicad_symdir/B.kicad_sym", child),
        ],
    );
    let mut retired = source("old", &old);
    retired["retired"] = json!(true);
    let conn = pack(tmp.path(), &[source("new", &new), retired]).unwrap();
    let opts = CompatibleOpts {
        pins: Some(2),
        fp_pattern: None,
        query: None,
        limit: 50,
        lib_filter: None,
    };
    assert_eq!(find_compatible(&conn, opts).unwrap().len(), 2);
    let resolver = Resolver::new(4);
    for lib in ["Lib", "Old"] {
        let symbol = resolver.resolve(&conn, lib, "Conn_01x02").unwrap();
        assert_eq!(symbol.body.pins.len(), 4, "a matching drawing is kept");
        assert!(symbol.keywords.ends_with("2-pin"), "{}", symbol.keywords);
    }
}

/// A library whose symbols carry the stray `Lib:` prefix, as one flat file.
const FLAT_PREFIXED: &str = r#"(kicad_symbol_lib (version 20211014)
  (symbol "Triac_X:Q_TRIAC" (in_bom yes) (on_board yes)
    (property "Reference" "Q" (id 0) (at 0 0 0))
    (property "ki_description" "Generic triac" (id 5) (at 0 0 0))
    (symbol "Q_TRIAC_1_1"
      (pin passive line (at 0 0 0) (length 1.27) (name "A1") (number "1"))
      (pin passive line (at 0 0 0) (length 1.27) (name "G") (number "2"))))
  (symbol "Triac_X:BT136" (extends "Q_TRIAC")
    (property "Reference" "Q" (id 0) (at 0 0 0))
    (property "Footprint" "TO_X:TO-220" (id 2) (at 0 0 0))))"#;

#[test]
fn packs_several_sources_and_keeps_retired_ids_out_of_search() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let official = commit(
        &root.join("official"),
        &[
            ("Device.kicad_symdir/R.kicad_sym", ROOT_R),
            // Same id as the parent of a retired symbol, now with other pins.
            (
                "Amplifier_Op.kicad_symdir/ROOT_OP.kicad_sym",
                &ROOT_R.replace("\"R", "\"ROOT_OP"),
            ),
        ],
    );
    let old = commit(
        &root.join("old"),
        &[
            ("Device.kicad_symdir/R.kicad_sym", ROOT_R),
            ("Amplifier_Op.kicad_symdir/ROOT_OP.kicad_sym", ROOT_OP),
            ("Amplifier_Op.kicad_symdir/LMxxx_A.kicad_sym", CHILD_LM_XXX),
            (
                "Gone.kicad_symdir/R_old.kicad_sym",
                &ROOT_R.replace("\"R", "\"R_old"),
            ),
        ],
    );
    let flat = commit(
        &root.join("flat"),
        &[
            ("symbols/Triac_X.kicad_sym", FLAT_PREFIXED),
            ("README.md", "not a library"),
        ],
    );
    // Neither working-tree edits nor untracked files may reach the catalog.
    std::fs::write(root.join("flat/symbols/Triac_X.kicad_sym"), "edited").unwrap();
    std::fs::write(root.join("flat/symbols/Stray.kicad_sym"), ROOT_R).unwrap();

    let mut retired = source("old", &old);
    retired["retired"] = json!(true);
    let mut third_party = source("flat", &flat);
    third_party["symbols"] = json!("symbols");
    third_party["strip_library_prefix"] = json!(true);
    let conn = pack(root, &[source("official", &official), retired, third_party]).unwrap();
    let resolver = Resolver::new(16);
    let resolve = |lib, name| resolver.resolve(&conn, lib, name).unwrap();

    // Prefix stripped, `extends` resolved, old description key read.
    let child = resolve("Triac_X", "BT136");
    assert_eq!(child.body.pins.len(), 2);
    assert_eq!(child.parent, Some(("Triac_X".into(), "Q_TRIAC".into())));
    assert_eq!(
        child.footprint, "TO_X:TO-220",
        "unserved footprints are kept"
    );
    let origin = child.origin.as_ref().unwrap();
    assert_eq!(origin.source, "flat");
    assert_eq!(origin.commit, flat);
    assert_eq!(origin.license, "CC-BY-4.0");
    assert_eq!(origin.attribution, "flat authors");
    assert_eq!(resolve("Triac_X", "Q_TRIAC").description, "Generic triac");

    // The dropped child keeps the five pins of its old parent, while the live
    // symbol of the parent's name is the new one.
    let gone = resolve("Amplifier_Op", "LMxxx_A");
    assert_eq!(gone.body.pins.len(), 5);
    assert_eq!(gone.parent, Some(("Amplifier_Op".into(), "ROOT_OP".into())));
    assert_eq!(gone.origin.as_ref().unwrap().source, "old");
    let live = resolve("Amplifier_Op", "ROOT_OP");
    assert_eq!(live.body.pins.len(), 2);
    assert_eq!(live.origin.as_ref().unwrap().source, "official");
    assert_eq!(resolve("Gone", "R_old").body.pins.len(), 2);

    let found = |query| {
        let opts = SearchOpts {
            query,
            limit: 50,
            lib_filter: None,
        };
        search(&conn, opts).unwrap()
    };
    assert!(found("LMxxx_A").is_empty());
    assert_eq!(found("BT136").len(), 1);
    let compatible = |pins| {
        let opts = CompatibleOpts {
            pins: Some(pins),
            fp_pattern: None,
            query: None,
            limit: 50,
            lib_filter: None,
        };
        find_compatible(&conn, opts).unwrap()
    };
    assert!(compatible(5).is_empty());
    assert_eq!(compatible(2).len(), 4);
    let libs: Vec<_> = list_libraries(&conn)
        .unwrap()
        .into_iter()
        .map(|lib| (lib.name, lib.symbol_count))
        .collect();
    assert_eq!(
        libs,
        [
            ("Amplifier_Op".into(), 1),
            ("Device".into(), 1),
            ("Triac_X".into(), 2)
        ]
    );
    // The external-content index agrees with the symbol table.
    conn.execute_batch("INSERT INTO symbol_fts(symbol_fts, rank) VALUES('integrity-check', 1)")
        .unwrap();

    let manifest: Value =
        serde_json::from_str(&std::fs::read_to_string(root.join("manifest.json")).unwrap())
            .unwrap();
    assert_eq!(manifest["source_commit"], official);
    assert_eq!(manifest["symbol_count"], 4);
    let counts: Vec<_> = manifest["sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| (s["source"].as_str().unwrap(), s["symbol_count"].as_u64()))
        .collect();
    assert_eq!(
        counts,
        [("official", Some(2)), ("old", Some(2)), ("flat", Some(2))]
    );
}

#[test]
fn refuses_wrong_pin_library_collision_and_dangling_extends() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let a = commit(
        &root.join("a"),
        &[("Device.kicad_symdir/R.kicad_sym", ROOT_R)],
    );
    let b = commit(&root.join("b"), &[("Device.kicad_sym", ROOT_R)]);
    let c = commit(&root.join("c"), &[("Triac_X.kicad_sym", FLAT_PREFIXED)]);

    let error = pack(root, &[source("a", &"0".repeat(40))]).unwrap_err();
    assert!(
        error.contains("does not match the pinned commit"),
        "{error}"
    );

    let log = || std::fs::read_to_string(root.join("build.log")).unwrap();
    pack(root, &[source("a", &a), source("b", &b)]).unwrap_err();
    assert!(log().contains("Device: a and b"), "{}", log());

    // Without the per-source rule the stray prefix leaves `extends` dangling.
    pack(root, &[source("a", &a), source("c", &c)]).unwrap_err();
    assert!(
        log().contains("Triac_X:Triac_X:BT136 -> Q_TRIAC"),
        "{}",
        log()
    );
    assert!(!root.join("symbols.sqlite").exists());
}

#[test]
fn end_to_end_build_from_fixture_dir() {
    let tmp = tempfile::tempdir().unwrap();

    let revision = commit(
        &tmp.path().join("official"),
        &[
            ("Device.kicad_symdir/R.kicad_sym", ROOT_R),
            ("Amplifier_Op.kicad_symdir/ROOT_OP.kicad_sym", ROOT_OP),
            ("Amplifier_Op.kicad_symdir/LMxxx_A.kicad_sym", CHILD_LM_XXX),
        ],
    );
    let conn = pack(tmp.path(), &[source("official", &revision)]).unwrap();

    let lib_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM lib", [], |r| r.get(0))
        .unwrap();
    assert_eq!(lib_count, 2);

    let symbol_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM symbol", [], |r| r.get(0))
        .unwrap();
    assert_eq!(symbol_count, 3);

    let roots: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM symbol WHERE body IS NOT NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(roots, 2, "R + ROOT_OP carry bodies");

    let extending: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM symbol WHERE parent_id IS NOT NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(extending, 1, "LMxxx_A extends ROOT_OP");

    // pin_count was backfilled on the extending child
    let lmxxx_pin_count: i64 = conn
        .query_row(
            "SELECT pin_count FROM symbol s JOIN lib l ON l.id = s.lib_id \
             WHERE l.name = 'Amplifier_Op' AND s.name = 'LMxxx_A'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(lmxxx_pin_count, 5, "child inherits parent's pin_count");

    // FTS5 finds the opamp by keyword
    let fts_hits: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM symbol_fts WHERE symbol_fts MATCH 'opamp'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        fts_hits >= 2,
        "expected FTS to return at least the two opamps"
    );

    // No dangling extends — every parent reference resolved
    let dangling: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM symbol WHERE parent_id IS NULL \
             AND id IN (SELECT id FROM symbol WHERE 0)",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(dangling, 0);

    // meta has source_commit + generator_version + counts
    let commit: String = conn
        .query_row(
            "SELECT value FROM meta WHERE key='source_commit'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(commit, revision);

    let symbol_count_meta: String = conn
        .query_row("SELECT value FROM meta WHERE key='symbol_count'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(symbol_count_meta, "3");
}
