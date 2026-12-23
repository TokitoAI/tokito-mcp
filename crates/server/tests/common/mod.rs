//! Test fixture for the server crate — builds an in-memory `symbols.sqlite`
//! equivalent without invoking the packer, then wraps it in `AppState`.

use std::sync::Arc;

use rusqlite::{params, Connection};
use tokito_mcp_server::state::{AppState, Manifest};
use tokito_symbols::{
    model::{
        Fill, Graphic, GraphicKind, Pin, PinElectrical, PinStyle, Point, Stroke, StrokeKind,
        SymbolBody, SymbolFlags, Unit,
    },
    BODY_FORMAT_POSTCARD_V1, CURRENT_SCHEMA_VERSION, SCHEMA_SQL,
};

#[allow(dead_code)]
pub fn fixture_app_state() -> AppState {
    open_fixture("test-fixture", |_| {})
}

/// [`fixture_app_state`] after `mutate` has changed the catalog file.
#[allow(dead_code)]
pub fn fixture_app_state_with(mutate: impl FnOnce(&Connection)) -> AppState {
    open_fixture("test-fixture", mutate)
}

/// Same as [`fixture_app_state`] but `Device:R`'s `description` column has
/// been corrupted to a raw BLOB instead of TEXT. SQLite's per-value (not
/// per-column) typing lets a BLOB literal through a TEXT-affinity column
/// untouched, so the row still inserts fine and FTS5 still indexes/matches
/// it — but decoding that column as a `String` in `row_to_ref` fails with
/// `rusqlite::Error::InvalidColumnType`, a real catalog-corruption case
/// distinct from a malformed caller query.
///
/// TokitoAI/tokito-mcp#106 review, round 2: an earlier version of
/// `run_match_query`'s error mapping treated every error from that call
/// site identically, so this exact failure surfaced as a 400
/// `InvalidQuery` — with the raw `InvalidColumnType` detail leaked to the
/// client and no server-side log — instead of the 500 an internal fault
/// should get.
#[allow(dead_code)]
pub fn fixture_app_state_with_corrupt_description() -> AppState {
    open_fixture("test-fixture-corrupt", |conn| {
        conn.execute(
            "UPDATE symbol SET description = X'0011223344' WHERE name = 'R'",
            [],
        )
        .unwrap();
    })
}

/// Write the fixture to a file and open it the way the server does, so every
/// pooled connection sees it.
fn open_fixture(source_commit: &str, mutate: impl FnOnce(&Connection)) -> AppState {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("symbols.sqlite");
    let conn = build_fixture_conn(&path);
    mutate(&conn);
    drop(conn);
    // The open connections outlive the directory, which is removed here.
    let mut state = AppState::open(&path, 64).unwrap();
    state.manifest = Arc::new(Manifest {
        source_commit: source_commit.into(),
        generator_version: "0.0.0".into(),
        schema_version: CURRENT_SCHEMA_VERSION,
        symbol_count: 3,
        lib_count: 2,
        generated_at: None,
        sources: vec![],
    });
    state
}

fn build_fixture_conn(path: &std::path::Path) -> Connection {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(SCHEMA_SQL).unwrap();
    conn.execute(
        "INSERT INTO meta(key,value) VALUES('schema_version', ?1)",
        params![CURRENT_SCHEMA_VERSION.to_string()],
    )
    .unwrap();

    conn.execute("INSERT INTO lib(name) VALUES('Device')", [])
        .unwrap();
    let device_id: i64 = conn.last_insert_rowid();
    conn.execute("INSERT INTO lib(name) VALUES('Amplifier_Op')", [])
        .unwrap();
    let op_id: i64 = conn.last_insert_rowid();

    let r_body = SymbolBody {
        pins: vec![
            Pin {
                number: "1".into(),
                name: "".into(),
                electrical: PinElectrical::Passive,
                style: PinStyle::Line,
                x: 0,
                y: 381,
                rotation: 270,
                length: 127,
                unit: 1,
                body_style: 1,
            },
            Pin {
                number: "2".into(),
                name: "".into(),
                electrical: PinElectrical::Passive,
                style: PinStyle::Line,
                x: 0,
                y: -381,
                rotation: 90,
                length: 127,
                unit: 1,
                body_style: 1,
            },
        ],
        graphics: vec![Graphic {
            unit: 0,
            body_style: 1,
            kind: GraphicKind::Rectangle {
                start: Point { x: -102, y: -254 },
                end: Point { x: 102, y: 254 },
            },
            stroke: Stroke {
                width: 25,
                kind: StrokeKind::Default,
            },
            fill: Fill::None,
        }],
        units: vec![
            Unit {
                unit: 0,
                body_style: 1,
            },
            Unit {
                unit: 1,
                body_style: 1,
            },
        ],
        props_layout: vec![],
        flags: SymbolFlags::default(),
    };
    insert_symbol(
        &conn,
        device_id,
        "R",
        "R",
        "Resistor",
        "R res resistor",
        "R_*",
        2,
        Some(&r_body),
        None,
    );

    let op_body = SymbolBody {
        pins: (1..=5)
            .map(|n| Pin {
                number: n.to_string(),
                name: format!("PIN{n}"),
                electrical: PinElectrical::Input,
                style: PinStyle::Line,
                x: 0,
                y: n * 100,
                rotation: 0,
                length: 100,
                unit: 1,
                body_style: 1,
            })
            .collect(),
        graphics: vec![],
        units: vec![Unit {
            unit: 1,
            body_style: 1,
        }],
        props_layout: vec![],
        flags: SymbolFlags::default(),
    };
    insert_symbol(
        &conn,
        op_id,
        "ROOT_OP",
        "U",
        "Operational amplifier root",
        "opamp operational amplifier",
        "DIP*",
        5,
        Some(&op_body),
        None,
    );
    insert_symbol(
        &conn,
        op_id,
        "LMxxx_A",
        "U",
        "Single low-noise opamp, DIP-8",
        "opamp low-noise single",
        "DIP-8*",
        0,
        None,
        Some("ROOT_OP"),
    );

    conn.execute(
        "UPDATE symbol SET pin_count = (SELECT pin_count FROM symbol p WHERE p.id = symbol.parent_id) \
         WHERE parent_id IS NOT NULL AND pin_count = 0",
        [],
    )
    .unwrap();

    conn
}

#[allow(clippy::too_many_arguments)]
fn insert_symbol(
    conn: &Connection,
    lib_id: i64,
    name: &str,
    ref_des: &str,
    description: &str,
    keywords: &str,
    fp_filters: &str,
    pin_count: i64,
    body: Option<&SymbolBody>,
    parent_name: Option<&str>,
) {
    let parent_id: Option<i64> = parent_name.map(|n| {
        conn.query_row(
            "SELECT id FROM symbol WHERE lib_id=?1 AND name=?2",
            params![lib_id, n],
            |r| r.get(0),
        )
        .unwrap()
    });
    let body_blob: Option<Vec<u8>> = body.map(|b| postcard::to_stdvec(b).unwrap());
    let body_format = body_blob.as_ref().map(|_| BODY_FORMAT_POSTCARD_V1);
    conn.execute(
        "INSERT INTO symbol(lib_id, name, ref_des, description, keywords, fp_filters, datasheet, footprint, parent_id, pin_count, flags, body, body_format) \
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, '', '', ?7, ?8, 0, ?9, ?10)",
        params![lib_id, name, ref_des, description, keywords, fp_filters, parent_id, pin_count, body_blob, body_format],
    )
    .unwrap();
}
