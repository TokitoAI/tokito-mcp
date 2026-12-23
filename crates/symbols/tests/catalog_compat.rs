//! Compare two built catalogs: no `lib:name` may stop resolving. The release
//! step runs this against the previous release.
//!
//! ```sh
//! OLD_CATALOG=released.sqlite NEW_CATALOG=ci-out/symbols.sqlite \
//!   cargo test -p tokito-symbols --test catalog_compat -- --ignored --nocapture
//! ```

mod common;

use std::path::PathBuf;

use rusqlite::Connection;
use tokito_symbols::{
    db,
    model::ResolvedSymbol,
    resolver::Resolver,
    search::{search, SearchOpts},
};

#[derive(Default)]
struct Comparison {
    ids: usize,
    retired: usize,
    pins_changed: usize,
    renamed: usize,
    lost: Vec<String>,
    emptied: Vec<String>,
    retired_with_new_pins: Vec<String>,
    searchable_retired: Vec<String>,
}

#[test]
#[ignore = "needs OLD_CATALOG and NEW_CATALOG"]
fn every_released_id_still_resolves() {
    let open = |name: &str| {
        let path = PathBuf::from(std::env::var_os(name).unwrap_or_else(|| panic!("set {name}")));
        db::open_read_only(&path).unwrap()
    };
    let found = compare(&open("OLD_CATALOG"), &open("NEW_CATALOG"));
    println!(
        "{} released ids: {} lost, {} lost their pins, {} retired, {} retired but searchable, \
         {} found under a corrected name, {} with changed pin names or numbers",
        found.ids,
        found.lost.len(),
        found.emptied.len(),
        found.retired,
        found.searchable_retired.len(),
        found.renamed,
        found.pins_changed,
    );
    assert!(found.ids > 0);
    let none: [&str; 0] = [];
    assert_eq!(found.lost, none, "lost");
    assert_eq!(found.emptied, none, "lost their pins");
    assert_eq!(found.retired_with_new_pins, none, "must keep old pins");
    assert_eq!(found.searchable_retired, none, "retired but searchable");
}

fn compare(old: &Connection, new: &Connection) -> Comparison {
    let (old_resolver, new_resolver) = (Resolver::new(1), Resolver::new(1));
    let mut result = Comparison::default();
    for (lib, name) in released_ids(old) {
        let label = format!("{lib}:{name}");
        result.ids += 1;
        let before = old_resolver.resolve(old, &lib, &name).unwrap();
        let Ok(after) = new_resolver.resolve(new, &lib, &name) else {
            result.lost.push(label);
            continue;
        };
        result.renamed += usize::from(after.name != name);
        if after.body.pins.is_empty() && !before.body.pins.is_empty() {
            result.emptied.push(label.clone());
        }
        let changed = pinout(&before) != pinout(&after);
        result.pins_changed += usize::from(changed);
        let origin = after.origin.as_ref();
        if origin.is_some_and(|origin| origin.source.ends_with("-retired")) {
            result.retired += 1;
            if changed {
                result.retired_with_new_pins.push(label.clone());
            }
            let phrase = format!("name : \"{}\"", name.replace('"', "\"\""));
            let opts = SearchOpts {
                query: &phrase,
                limit: 200,
                lib_filter: Some(&lib),
            };
            let hits = search(new, opts).unwrap();
            if hits.iter().any(|hit| hit.name == name) {
                result.searchable_retired.push(label);
            }
        }
    }
    result
}

/// Every id a release answers, including the ones it had already retired.
fn released_ids(conn: &Connection) -> Vec<(String, String)> {
    let mut sql = String::from("SELECT l.name, s.name FROM symbol s JOIN lib l ON l.id = s.lib_id");
    if !db::sources(conn).unwrap().is_empty() {
        sql += " UNION SELECT lib, name FROM retired_symbol";
    }
    conn.prepare(&sql)
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn pinout(symbol: &ResolvedSymbol) -> Vec<(&str, &str)> {
    let pins = symbol.body.pins.iter();
    let mut pins: Vec<_> = pins.map(|p| (p.number.as_str(), p.name.as_str())).collect();
    pins.sort();
    pins
}

#[test]
fn a_missing_id_is_lost_unless_its_garbled_spelling_was_corrected() {
    let catalog = |names: [&str; 3]| {
        let conn = common::fixture_db();
        conn.execute("INSERT INTO lib(id, name) VALUES (90, 'Isolator')", [])
            .unwrap();
        for name in names {
            conn.execute("INSERT INTO symbol(lib_id, name) VALUES (90, ?1)", [name])
                .unwrap();
        }
        conn
    };
    let old = catalog(["Ï\u{80}120U30", "Î¼A702", "ISO7720"]);
    let found = compare(&old, &catalog(["π120U30", "Î¼A702", "ISO7720"]));
    assert_eq!(found.renamed, 1);
    assert!(found.lost.is_empty(), "{:?}", found.lost);
    let found = compare(&old, &catalog(["π120U31", "μA702", "ISO7721"]));
    assert_eq!(
        found.lost,
        ["Isolator:ISO7720", "Isolator:Ï\u{80}120U30"],
        "another part is not a corrected spelling"
    );
}

#[test]
fn an_id_the_previous_release_had_retired_must_stay() {
    let old = common::fixture_db();
    old.execute_batch(
        "INSERT INTO source(id, name, repository, revision, license, attribution, retired)
         VALUES (1, 'old-retired', 'r', printf('%040d', 1), 'CC-BY-4.0', 'A', 1);
         INSERT INTO retired_symbol
         SELECT 1, 1, 'Device', 'R_Old', '', '', '', '', '', '', NULL, body, body_format
           FROM symbol WHERE name = 'R';",
    )
    .unwrap();
    assert_eq!(compare(&old, &old).retired, 1);
    let found = compare(&old, &common::fixture_db());
    assert_eq!(found.lost, ["Device:R_Old"]);
}

/// Run scripts/previous-catalog.sh for `tag` with a `gh` that lists `releases`
/// and finds no catalog in v0.9.9. Returns what it printed, or its error.
#[cfg(unix)]
fn previous_release(tag: &str, releases: &str) -> (bool, String) {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let gh = dir.path().join("gh");
    let stub = format!(
        "#!/bin/sh\ncase \"$1\" in api) {releases};; \
         release) [ \"$3\" != v0.9.9 ] || exit 1; \
         for a; do last=$a; done; echo \"$3\" > \"$last\";; esac\n"
    );
    std::fs::write(&gh, stub).unwrap();
    std::fs::set_permissions(&gh, PermissionsExt::from_mode(0o755)).unwrap();
    let file = dir.path().join("old.sqlite");
    let path = format!(
        "{}:{}",
        dir.path().display(),
        std::env::var("PATH").unwrap()
    );
    let output = std::process::Command::new("bash")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../scripts/previous-catalog.sh"
        ))
        .arg(tag)
        .arg(&file)
        .env("PATH", path)
        .output()
        .unwrap();
    let printed = String::from_utf8(output.stdout).unwrap();
    let downloaded = std::fs::read_to_string(&file).unwrap_or_default();
    assert_eq!(printed, downloaded, "prints the release it downloaded");
    if output.status.success() {
        (true, printed.trim().to_owned())
    } else {
        (false, String::from_utf8(output.stderr).unwrap())
    }
}

#[cfg(unix)]
#[test]
fn the_previous_release_is_the_newest_other_one() {
    let found = |tag, releases| previous_release(tag, releases);
    let list = "printf 'v0.2.9\\nv0.2.10\\nnightly\\nv0.3.0-rc1\\n'";
    assert_eq!(found("v0.3.0", list), (true, "v0.2.10".into()));
    assert_eq!(found("v0.2.10", list), (true, "v0.2.9".into()), "a rerun");
    assert_eq!(found("v0.2.9", "echo v0.2.9"), (true, String::new()));
    assert_eq!(found("v0.1.0", ":"), (true, String::new()), "no release");
    assert!(
        !found("v0.3.0", "exit 1").0,
        "an error is not \"no release\""
    );
    let (ok, error) = found("v1.0.0", "printf 'v0.9.8\\nv0.9.9\\n'");
    assert!(!ok, "v0.9.8 lacks the ids v0.9.9 added");
    assert!(error.contains("release v0.9.9"), "{error}");
}
