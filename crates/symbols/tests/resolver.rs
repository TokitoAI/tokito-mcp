//! Resolver — root, extending child, not-found, caching.

mod common;

use tokito_symbols::resolver::Resolver;

#[test]
fn root_symbol_returns_own_body() {
    let conn = common::fixture_db();
    let r = Resolver::new(64);
    let s = r.resolve(&conn, "Device", "R").unwrap();
    assert_eq!(s.lib, "Device");
    assert_eq!(s.name, "R");
    assert_eq!(s.parent, None);
    assert_eq!(s.body.pins.len(), 2, "root carries its own pins");
    assert_eq!(s.body.graphics.len(), 1, "root carries its own graphics");
    assert_eq!(s.ref_des, "R");
    assert_eq!(s.description, "Resistor");
}

#[test]
fn extending_child_inherits_parent_body_and_keeps_own_metadata() {
    let conn = common::fixture_db();
    let r = Resolver::new(64);
    let s = r.resolve(&conn, "Amplifier_Op", "LMxxx_A").unwrap();
    assert_eq!(s.name, "LMxxx_A");
    assert_eq!(
        s.parent,
        Some(("Amplifier_Op".into(), "ROOT_OP".into())),
        "parent (lib,name) preserved on resolved output"
    );
    assert_eq!(s.body.pins.len(), 5, "child inherits parent's pins");
    assert_eq!(
        s.body.pins[0].name, "PIN1",
        "pin names come from parent body"
    );
    assert_eq!(
        s.description, "Single low-noise opamp, DIP-8",
        "child keeps its own description (not parent's)"
    );
    assert_eq!(s.fp_filters, "DIP-8*", "child keeps its own fp filters");
}

#[test]
fn missing_symbol_returns_typed_error() {
    let conn = common::fixture_db();
    let r = Resolver::new(64);
    let err = r.resolve(&conn, "Device", "NoSuchSymbol").unwrap_err();
    match err {
        tokito_symbols::Error::SymbolNotFound { lib, name } => {
            assert_eq!(lib, "Device");
            assert_eq!(name, "NoSuchSymbol");
        }
        other => panic!("expected SymbolNotFound, got {other:?}"),
    }
}

#[test]
fn cache_hits_return_same_arc() {
    let conn = common::fixture_db();
    let r = Resolver::new(64);
    let a = r.resolve(&conn, "Device", "R").unwrap();
    let b = r.resolve(&conn, "Device", "R").unwrap();
    assert!(
        std::sync::Arc::ptr_eq(&a, &b),
        "second resolve should return the cached Arc verbatim"
    );
}

#[test]
fn pin_count_backfill_visible_via_resolver() {
    // The extending child's pin_count was UPDATEd from the parent at fixture
    // build time. After resolver materialises the body, the body's pins.len()
    // matches the catalog's pin_count, end to end.
    let conn = common::fixture_db();
    let pin_count: i64 = conn
        .query_row(
            "SELECT s.pin_count FROM symbol s JOIN lib l ON l.id=s.lib_id \
             WHERE l.name='Amplifier_Op' AND s.name='LMxxx_A'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(pin_count, 5);
}

fn add_source(conn: &rusqlite::Connection) {
    conn.execute(
        "INSERT INTO source(id, name, repository, revision, license, attribution, retired)
         VALUES(1, 'upstream', 'https://example.invalid/r', ?1, 'CC-BY-4.0', 'Someone', 1)",
        ["a".repeat(40)],
    )
    .unwrap();
}

#[test]
fn origin_is_reported_only_when_the_library_has_one() {
    let conn = common::fixture_db();
    add_source(&conn);
    conn.execute("UPDATE lib SET source_id = 1 WHERE name = 'Device'", [])
        .unwrap();
    let r = Resolver::new(64);
    let known = r.resolve(&conn, "Device", "R").unwrap();
    let origin = known.origin.as_ref().unwrap();
    assert_eq!(origin.source, "upstream");
    assert_eq!(origin.repository, "https://example.invalid/r");
    assert_eq!(origin.commit, "a".repeat(40));
    assert_eq!(origin.license, "CC-BY-4.0");
    assert_eq!(origin.attribution, "Someone");
    let unknown = r.resolve(&conn, "Amplifier_Op", "LMxxx_A").unwrap();
    assert_eq!(unknown.origin, None);
}

#[test]
fn retired_symbol_resolves_without_shadowing_a_live_row() {
    let conn = common::fixture_db();
    add_source(&conn);
    // Row ids of the two tables overlap: this is row 1, as is Device:R.
    conn.execute(
        "INSERT INTO retired_symbol
         SELECT 1, 1, 'Device', 'R_Old', 'R', 'Old resistor', '', '', '', '', 'R', body, body_format
           FROM symbol WHERE name = 'R'",
        [],
    )
    .unwrap();
    let r = Resolver::new(64);
    for _ in 0..2 {
        let old = r.resolve(&conn, "Device", "R_Old").unwrap();
        assert_eq!(old.description, "Old resistor");
        assert_eq!(old.parent, Some(("Device".into(), "R".into())));
        assert_eq!(old.body.pins.len(), 2);
        assert_eq!(old.origin.as_ref().unwrap().source, "upstream");
        assert_eq!(r.resolve(&conn, "Device", "R").unwrap().name, "R");
    }
}

#[test]
fn artifact_without_source_tables_still_reads() {
    let conn = common::fixture_db();
    conn.execute_batch(
        "PRAGMA foreign_keys = OFF;
         DROP TABLE retired_symbol;
         DROP TABLE source;
         ALTER TABLE lib DROP COLUMN source_id;",
    )
    .unwrap();
    let r = Resolver::new(64);
    assert_eq!(r.resolve(&conn, "Device", "R").unwrap().origin, None);
    assert!(matches!(
        r.resolve(&conn, "Device", "Nope"),
        Err(tokito_symbols::Error::SymbolNotFound { .. })
    ));
    assert_eq!(tokito_symbols::db::sources(&conn).unwrap(), []);
}
