//! Search — FTS5 ranks, library filter, list_libraries.

mod common;

use tokito_symbols::search;

#[test]
fn fts_finds_opamp_via_description_and_keywords() {
    let conn = common::fixture_db();
    let hits = search::search(
        &conn,
        search::SearchOpts {
            query: "opamp",
            limit: 10,
            lib_filter: None,
        },
    )
    .unwrap();
    assert!(!hits.is_empty(), "opamp query should match the fixture");
    let names: Vec<String> = hits.iter().map(|r| r.name.clone()).collect();
    assert!(names.iter().any(|n| n == "ROOT_OP"));
    assert!(names.iter().any(|n| n == "LMxxx_A"));
}

#[test]
fn fts_filters_by_library() {
    let conn = common::fixture_db();
    let any = search::search(
        &conn,
        search::SearchOpts {
            query: "opamp",
            limit: 10,
            lib_filter: None,
        },
    )
    .unwrap();
    let scoped = search::search(
        &conn,
        search::SearchOpts {
            query: "opamp",
            limit: 10,
            lib_filter: Some("Device"),
        },
    )
    .unwrap();
    assert!(
        any.len() > scoped.len(),
        "scoped should drop non-Device hits"
    );
    for h in &scoped {
        assert_eq!(h.lib, "Device");
    }
}

#[test]
fn fts_returns_resistor_for_keyword_match() {
    let conn = common::fixture_db();
    let hits = search::search(
        &conn,
        search::SearchOpts {
            query: "resistor",
            limit: 10,
            lib_filter: None,
        },
    )
    .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].name, "R");
    assert_eq!(hits[0].pin_count, 2);
}

// --- TokitoAI/tokito-mcp#105: generic connector / pin header resolution ---
//
// `Connector_Generic:Conn_01x02` was always in the catalog; the four query
// forms from the issue came back empty because of two independent
// search-layer bugs, not a missing-from-db gap:
//   1. FTS5 `MATCH` is exact-token equality, so an unpadded "1x02" never
//      lined up with the indexed "01x02" token.
//   2. A single underscore-joined bareword like "Pin_Header_1x02" tokenizes
//      into more than one token, which FTS5 silently reinterprets as an
//      implicit *phrase* (adjacent, same column) rather than an AND of
//      independent terms — impossible to satisfy across the `name` and
//      `keywords` columns.
// See `crates/symbols/src/search.rs::match_all` and
// `crates/pack/src/emit.rs::enrich_keywords` for the fixes.

fn hit_names(hits: &[tokito_symbols::model::SymbolRef]) -> Vec<String> {
    hits.iter()
        .map(|r| format!("{}:{}", r.lib, r.name))
        .collect()
}

#[test]
fn resolves_conn_01x02_via_all_four_issue_queries() {
    let conn = common::fixture_db_with_connectors();
    for query in ["1x02", "Pin_Header_1x02", "header 2 pin", "Conn_01x02"] {
        let hits = search::search(
            &conn,
            search::SearchOpts {
                query,
                limit: 20,
                lib_filter: None,
            },
        )
        .unwrap();
        let names = hit_names(&hits);
        assert!(
            names.contains(&"Connector_Generic:Conn_01x02".to_string()),
            "query {query:?} should resolve Connector_Generic:Conn_01x02, got {names:?}"
        );
    }
}

#[test]
fn resolves_conn_01x04_family_too() {
    let conn = common::fixture_db_with_connectors();
    for query in ["1x04", "Pin_Header_1x04", "Conn_01x04"] {
        let hits = search::search(
            &conn,
            search::SearchOpts {
                query,
                limit: 20,
                lib_filter: None,
            },
        )
        .unwrap();
        let names = hit_names(&hits);
        assert!(
            names.contains(&"Connector_Generic:Conn_01x04".to_string()),
            "query {query:?} should resolve Connector_Generic:Conn_01x04, got {names:?}"
        );
    }
}

#[test]
fn header_2_pin_query_picks_the_2_pin_variant_not_just_any_header() {
    let conn = common::fixture_db_with_connectors();
    let hits = search::search(
        &conn,
        search::SearchOpts {
            query: "header 2 pin",
            limit: 20,
            lib_filter: None,
        },
    )
    .unwrap();
    let names = hit_names(&hits);
    assert!(names.contains(&"Connector_Generic:Conn_01x02".to_string()));
    // The 4-pin sibling only carries a "4-pin" token, so a "2 pin" query
    // must not conflate it with the part actually asked for.
    assert!(!names.contains(&"Connector_Generic:Conn_01x04".to_string()));
}

#[test]
fn resistor_query_does_not_rank_generic_connectors() {
    let conn = common::fixture_db_with_connectors();
    let hits = search::search(
        &conn,
        search::SearchOpts {
            query: "resistor",
            limit: 20,
            lib_filter: None,
        },
    )
    .unwrap();
    let names = hit_names(&hits);
    assert_eq!(names, vec!["Device:R".to_string()]);
}

#[test]
fn screw_terminal_barrel_jack_and_jumper_families_resolve() {
    let conn = common::fixture_db_with_connectors();

    let screw = search::search(
        &conn,
        search::SearchOpts {
            query: "screw terminal",
            limit: 10,
            lib_filter: None,
        },
    )
    .unwrap();
    assert!(hit_names(&screw).contains(&"Connector:Screw_Terminal_01x02".to_string()));

    // Bonus: the same underscore/padding normalization generalizes to this
    // family too, since it isn't special-cased to `Conn_*` names.
    let screw_by_name = search::search(
        &conn,
        search::SearchOpts {
            query: "Screw_Terminal_1x02",
            limit: 10,
            lib_filter: None,
        },
    )
    .unwrap();
    assert!(hit_names(&screw_by_name).contains(&"Connector:Screw_Terminal_01x02".to_string()));

    let jack = search::search(
        &conn,
        search::SearchOpts {
            query: "barrel jack",
            limit: 10,
            lib_filter: None,
        },
    )
    .unwrap();
    assert!(hit_names(&jack).contains(&"Connector:Barrel_Jack".to_string()));

    let jumper = search::search(
        &conn,
        search::SearchOpts {
            query: "jumper",
            limit: 10,
            lib_filter: None,
        },
    )
    .unwrap();
    assert!(hit_names(&jumper).contains(&"Connector:Jumper_2_Open".to_string()));
}

#[test]
fn find_compatible_also_benefits_from_query_normalization() {
    let conn = common::fixture_db_with_connectors();
    let hits = search::find_compatible(
        &conn,
        search::CompatibleOpts {
            pins: None,
            fp_pattern: None,
            query: Some("Pin_Header_1x02"),
            limit: 10,
            lib_filter: None,
        },
    )
    .unwrap();
    assert!(hit_names(&hits).contains(&"Connector_Generic:Conn_01x02".to_string()));
}

// --- TokitoAI/tokito-mcp#106 review (P2a): padding must not lose literal
// unpadded hits ---
//
// Character LCDs, keypad matrices, and LED matrices are real symbols named
// with a row/column-shaped count that KiCad does *not* zero-pad — unlike
// the generic connector family. Padding "16x2" to "16x02" unconditionally
// would silently return zero hits for all of these; `match_all` must
// match both the as-typed and padded forms.

#[test]
fn padding_does_not_lose_literal_unpadded_lcd_and_matrix_hits() {
    let conn = common::fixture_db_with_connectors();
    let cases = [
        ("16x2", "Display_Character:HD44780_16x2"),
        ("20x4", "Display_Character:HD44780_20x4"),
        ("4x4", "Switch:Keypad_4x4"),
        ("8x8", "Display_LED:LED_Matrix_8x8"),
    ];
    for (query, expected) in cases {
        let hits = search::search(
            &conn,
            search::SearchOpts {
                query,
                limit: 10,
                lib_filter: None,
            },
        )
        .unwrap();
        let names = hit_names(&hits);
        assert!(
            names.contains(&expected.to_string()),
            "query {query:?} should still resolve {expected}, got {names:?}"
        );
    }
}

#[test]
fn padding_still_resolves_the_padded_connector_form_alongside_literal_hits() {
    // Both fixture families coexist in the same catalog; padding one must
    // not come at the expense of the other.
    let conn = common::fixture_db_with_connectors();
    let hits = search::search(
        &conn,
        search::SearchOpts {
            query: "1x02",
            limit: 10,
            lib_filter: None,
        },
    )
    .unwrap();
    assert!(hit_names(&hits).contains(&"Connector_Generic:Conn_01x02".to_string()));
}

// --- TokitoAI/tokito-mcp#106 review (P1): hostile-input hardening ---
//
// None of these may return an `Err` from `search::search` at all other than
// `Error::InvalidQuery` — no panics, no generic SQL failures that would
// surface as a 500 through the REST/MCP layer (see
// `crates/server/tests/search_hostile_input.rs` for the HTTP-status-level
// version of this same probe table).

#[test]
fn hostile_queries_never_produce_an_unclassified_sql_error() {
    let conn = common::fixture_db_with_connectors();
    let probes = [
        "fp_filters:Connector*",
        "_",
        "__",
        "AND_gate",
        "OR_gate",
        "NOT_gate",
        "he\"llo",
        "unterminated \"quote",
        "(pin OR header)",
        "NEAR(pin header)",
        "コネクタ",
    ];
    for query in probes {
        let result = search::search(
            &conn,
            search::SearchOpts {
                query,
                limit: 10,
                lib_filter: None,
            },
        );
        match result {
            Ok(_) => {}
            Err(tokito_symbols::Error::InvalidQuery(_)) => {}
            Err(other) => panic!("query {query:?} produced an unclassified error: {other:?}"),
        }
    }
}

/// TokitoAI/tokito-mcp#106 review, round 2: a row that fails to *decode*
/// (a corrupt catalog) must never be classified the same as a query that
/// fails to *parse* (a bad caller input). Corrupts `Device:R`'s
/// `description` column with a raw BLOB — SQLite's per-value typing lets it
/// through a TEXT-affinity column untouched, so the row still inserts and
/// FTS5 still indexes/matches it, but `row_to_ref`'s `String` decode of
/// that column fails with `InvalidColumnType`. An earlier version of
/// `run_match_query`'s error mapping treated this identically to a
/// malformed query (`InvalidQuery`, 400, raw detail leaked); it must stay
/// `Error::Sql` instead.
#[test]
fn row_decode_failure_is_a_generic_sql_error_not_invalid_query() {
    let conn = common::fixture_db();
    conn.execute(
        "UPDATE symbol SET description = X'0011223344' WHERE name = 'R'",
        [],
    )
    .unwrap();
    let err = search::search(
        &conn,
        search::SearchOpts {
            query: "resistor",
            limit: 10,
            lib_filter: None,
        },
    )
    .unwrap_err();
    assert!(
        matches!(err, tokito_symbols::Error::Sql(_)),
        "row-decode failure must stay Error::Sql, got {err:?}"
    );
}

// --- TokitoAI/tokito-mcp#152: finding parts the way people type them ---

/// A catalog of `(lib, name, description, keywords)` rows.
fn catalog(rows: &[(&str, &str, &str, &str)]) -> rusqlite::Connection {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(tokito_symbols::SCHEMA_SQL).unwrap();
    for (lib, name, description, keywords) in rows {
        conn.execute("INSERT OR IGNORE INTO lib(name) VALUES(?1)", [lib])
            .unwrap();
        conn.execute(
            "INSERT INTO symbol(lib_id, name, description, keywords)
             SELECT id, ?2, ?3, ?4 FROM lib WHERE name = ?1",
            [lib, name, description, keywords],
        )
        .unwrap();
    }
    conn
}

fn parts() -> rusqlite::Connection {
    catalog(&[
        ("Timer", "NE555P", "Precision timer, PDIP-8", "single timer"),
        ("Timer", "NE556", "Dual precision timer", "dual timer"),
        ("Connector", "USB_A", "USB Type A connector", "usb c"),
        ("Connector", "USB_C_Plug", "USB Type-C plug", "usb"),
        ("Interface_UART", "MAX485E", "RS-485 transceiver", ""),
        ("Interface_UART", "MAX232", "RS-232 transceiver", ""),
        ("MCU", "STM32F103C8T6-TR", "Cortex-M3 MCU", "arm"),
        ("MCU", "STM32F103C8T6", "Cortex-M3 MCU, tray", "arm"),
        ("power", "+3V3", "Power symbol, 3.3V 3.3V rail", ""),
        ("power", "-3.3V", "Power symbol", ""),
        ("power", "+3.3V", "Power symbol", ""),
        ("Device", "R_Shunt", "Shunt, 1/4W", ""),
        ("Device", "R_Power", "Shunt, 4W", ""),
        ("Transformer", "TR1", "Pulse transformer 1:4", ""),
        ("Kit", "Header_Kit", "01x02 01x02 01x02", ""),
        ("Conn", "Conn_01x02_Pin", "Header", "pin header"),
        (
            "Conn",
            "Conn_01x02",
            "Header, single row, straight, black",
            "",
        ),
        ("Amp", "LM358_DFN", "LM358 op amp", "LM358 LM358"),
        (
            "Amp",
            "LM358",
            "Dual op amp in a much longer description",
            "",
        ),
        ("Logic", "SN7408", "Quad AND gate", ""),
    ])
}

fn found(conn: &rusqlite::Connection, query: &str, limit: u32) -> Vec<String> {
    let hits = search::search(
        conn,
        search::SearchOpts {
            query,
            limit,
            lib_filter: None,
        },
    )
    .unwrap_or_else(|e| panic!("{query:?}: {e}"));
    assert!(
        hits.windows(2).all(|w| w[0].score <= w[1].score),
        "{query:?}: scores disagree with the order: {hits:?}"
    );
    hit_names(&hits)
}

#[test]
fn relevance_table() {
    let conn = parts();
    let cases = [
        // A part number without its suffix.
        ("NE555", Some("Timer:NE555P")),
        ("ne555", Some("Timer:NE555P")),
        // Punctuation separates terms.
        ("USB-C", Some("Connector:USB_C_Plug")),
        ("RS-485", Some("Interface_UART:MAX485E")),
        ("STM32F103C8T6-TR", Some("MCU:STM32F103C8T6-TR")),
        ("1/4W", Some("Device:R_Shunt")),
        ("AND-gate", Some("Logic:SN7408")),
        // A colon that is not a column filter.
        ("1:4", Some("Transformer:TR1")),
        // The name as typed beats one that differs in a separator.
        ("3.3V", Some("power:-3.3V")),
        ("+3.3V", Some("power:+3.3V")),
        // A name hit beats repeated description hits.
        ("1x02", Some("Conn:Conn_01x02_Pin")),
        // An exact name beats a better BM25 score, however it is separated.
        ("LM358", Some("Amp:LM358")),
        ("lm-358", Some("Amp:LM358")),
        ("Conn 1x02", Some("Conn:Conn_01x02")),
        // A symbol id beats rows that merely contain its words.
        ("Amp:LM358", Some("Amp:LM358")),
        ("amp:lm358", Some("Amp:LM358")),
        // An id that does not exist is plain text.
        ("Dual:LM358", Some("Amp:LM358")),
        // Nothing to search for.
        ("_", None),
        (" -./+ ", None),
    ];
    for (query, top) in cases {
        let names = found(&conn, query, 10);
        assert_eq!(
            names.first().map(String::as_str),
            top,
            "{query:?}: {names:?}"
        );
    }
}

#[test]
fn prefix_matches_only_fill_the_room_left_by_exact_ones() {
    let conn = catalog(&[
        ("A", "OPA2134PA", "", ""),
        ("A", "OPA2134UA", "", ""),
        (
            "Z",
            "Socket",
            "A long description of a board carrying an OPA2134",
            "",
        ),
        ("Z", "OPA2134", "", ""),
    ]);
    let all = found(&conn, "OPA2134", 10);
    assert_eq!(all[..2], ["Z:OPA2134", "Z:Socket"]);
    assert_eq!(all.len(), 4, "no row may repeat: {all:?}");
    for limit in 1..=4 {
        assert_eq!(
            found(&conn, "OPA2134", limit),
            all[..limit as usize],
            "limit {limit}"
        );
    }
}

#[test]
fn library_filter_applies_to_every_tier() {
    let conn = catalog(&[
        ("A", "OPA2134", "", ""),
        ("A", "OPA2134UA", "", ""),
        ("B", "OPA2134PA", "", ""),
    ]);
    let hits = search::search(
        &conn,
        search::SearchOpts {
            query: "opa-2134",
            limit: 10,
            lib_filter: Some("A"),
        },
    )
    .unwrap();
    assert_eq!(hit_names(&hits), ["A:OPA2134"]);
    let hits = search::search(
        &conn,
        search::SearchOpts {
            query: "opa2134",
            limit: 10,
            lib_filter: Some("B"),
        },
    )
    .unwrap();
    assert_eq!(hit_names(&hits), ["B:OPA2134PA"]);
}

/// Queries in FTS5 syntax get FTS5's answer: no prefix matches are added, and
/// neither the exact name nor the name column is favoured.
#[test]
fn fts5_syntax_keeps_its_meaning() {
    let conn = parts();
    assert!(found(&conn, "\"NE555\"", 10).is_empty());
    assert!(found(&conn, "name:NE555", 10).is_empty());
    assert_eq!(found(&conn, "NE555*", 10), ["Timer:NE555P"]);
    assert_eq!(found(&conn, "\"LM358\"", 10)[0], "Amp:LM358_DFN");
    assert_eq!(found(&conn, "timer NOT dual", 10), ["Timer:NE555P"]);
    // `^` matches at the start of a column.
    assert_eq!(found(&conn, "^precision", 10), ["Timer:NE555P"]);
    for query in [
        "he\"llo",
        "AND gate",
        "name:",
        "(pin",
        "nosuch:foo*",
        "^",
        "{name} resistor",
        "-name resistor",
    ] {
        let result = search::search(
            &conn,
            search::SearchOpts {
                query,
                limit: 10,
                lib_filter: None,
            },
        );
        assert!(
            matches!(result, Err(tokito_symbols::Error::InvalidQuery(_))),
            "{query:?}: {result:?}"
        );
    }
}

/// Every ASCII character, and some others, between and around two words.
#[test]
fn no_separator_breaks_a_plain_query() {
    let conn = parts();
    let others = ['\u{a0}', '\u{301}', '™', 'Ω', '²', 'Ⓐ', '–', '😀'];
    for c in (0..128u8).map(char::from).chain(others) {
        if ['"', '(', ')', '{', '*', '^'].contains(&c) {
            continue; // FTS5 syntax
        }
        for query in [format!("{c}"), format!("RS{c}485"), format!("{c}RS 485{c}")] {
            let names = found(&conn, &query, 10);
            if c.is_ascii_punctuation() && query.len() > 1 {
                assert_eq!(names, ["Interface_UART:MAX485E"], "{query:?}");
            }
        }
    }
}

/// A prefix makes FTS5 read every row under it, so short terms stay exact and
/// only the first eight distinct terms of a query are expanded.
#[test]
fn prefix_matching_is_bounded() {
    let conn = catalog(&[(
        "Kit",
        "Board",
        "",
        "aaa1 bbb1 ccc1 ddd1 eee1 fff1 ggg1 hhh1 iii1",
    )]);
    let board = ["Kit:Board"];
    assert_eq!(found(&conn, "aaa", 10), board);
    assert!(found(&conn, "aa", 10).is_empty());
    assert_eq!(found(&conn, "aaa bbb ccc ddd eee fff ggg hhh", 10), board);
    assert!(found(&conn, "aaa bbb ccc ddd eee fff ggg hhh iii", 10).is_empty());
    // Spellings the index folds together are one term.
    assert_eq!(
        found(&conn, "aaa áaa Àaa âaa ãaa äaa åaa aáa aàa bbb", 10),
        board
    );
}

#[test]
fn characters_the_index_drops_are_ignored() {
    let conn = parts();
    let expected = found(&conn, "1x2", 10);
    assert!(!expected.is_empty());
    for dropped in ["Ⓐ", "\u{301}", "\u{5b0}", "\u{378}"] {
        assert_eq!(
            found(&conn, &format!("{dropped} 1x2"), 10),
            expected,
            "{dropped:?}"
        );
        assert!(found(&conn, dropped, 10).is_empty(), "{dropped:?}");
    }
}

#[test]
fn full_part_numbers_find_the_symbol_that_stands_for_them() {
    let conn = catalog(&[
        ("MCU", "STM32F103C8Tx", "", ""),
        ("MCU", "STM32G0B1KBTxN", "", ""),
        ("MCU", "nRF52832-QFxx", "", ""),
        ("MCU", "ATxmega128A1-A", "", ""),
        ("Timer", "LM555xN", "", ""),
        ("Timer", "NE555P", "", ""),
        ("Regulator", "MAX38908xTD", "", ""),
        ("Regulator", "TC2014-3.3VxCTTR", "", ""),
        ("Interface", "LTC2856xMS8-1", "", ""),
        ("Diode", "1N47xxA", "", ""),
        ("Conn", "Conn_01x02", "", ""),
        ("Switch", "SW_DIP_x08", "", ""),
    ]);
    let cases = [
        ("STM32F103C8T6", Some("MCU:STM32F103C8Tx")),
        ("stm32f103c8t6", Some("MCU:STM32F103C8Tx")),
        ("STM32F103C8T6-TR", Some("MCU:STM32F103C8Tx")),
        ("MCU:STM32F103C8T6", Some("MCU:STM32F103C8Tx")),
        ("STM32F103C8T6, tray", Some("MCU:STM32F103C8Tx")),
        ("nRF52832-QFAA-R7", Some("MCU:nRF52832-QFxx")),
        ("LM555CN", Some("Timer:LM555xN")),
        ("LM555CN/NOPB", Some("Timer:LM555xN")),
        ("NE555P-TR", Some("Timer:NE555P")),
        ("MAX38908ATD", Some("Regulator:MAX38908xTD")),
        ("LTC2856CMS8-1#PBF", Some("Interface:LTC2856xMS8-1")),
        ("TC2014-3.3VECTTR", Some("Regulator:TC2014-3.3VxCTTR")),
        // Another part of the family, or no such part.
        ("STM32F103CBT6", None),
        ("STM32F103C8U6", None),
        ("STM32F999Z9T9", None),
        ("LTC2856CMS8-2", None),
        ("LTC2856CMS8", None),
        ("TC2014-1.8VECTTR", None),
        ("LM5555N", None),
        // Longer than the name, or shorter.
        ("STM32F103C8T6A", None),
        ("LM555CN-5", None),
        ("STM32G0B1KBT6", None),
        // Too little in common before the wildcard.
        ("1N4733A", None),
        // An `x` that is a count or a letter.
        ("Conn_01102", None),
        ("SW_DIP_108", None),
        ("ATAmega128A1-A", None),
    ];
    for (query, expected) in cases {
        let names = found(&conn, query, 10);
        assert_eq!(names, expected.into_iter().collect::<Vec<_>>(), "{query:?}");
    }
}

/// A whole part number typed alone goes before rows that only mention it, but
/// never next to the part itself, and among other words it only fills a miss.
#[test]
fn a_part_number_beats_rows_that_mention_it() {
    let conn = catalog(&[
        ("A", "LM555xN", "", ""),
        ("B", "LM555CN", "", ""),
        ("C", "Socket", "", "for LM555IN"),
    ]);
    assert_eq!(found(&conn, "LM555CN", 10), ["B:LM555CN"]);
    assert_eq!(found(&conn, "LM555IN", 10), ["A:LM555xN", "C:Socket"]);
    assert_eq!(found(&conn, "LM555IN", 1), ["A:LM555xN"]);
    assert_eq!(found(&conn, "for LM555IN", 10), ["C:Socket"]);
    assert_eq!(found(&conn, "LM555HN", 10), ["A:LM555xN"]);
    assert_eq!(found(&conn, "for LM555HN", 10), ["A:LM555xN"]);
}

/// `MCP6L01R` has its supply pins swapped, so `MCP6L01x` must not stand for it
/// even though no symbol fits the full number.
#[test]
fn a_wildcard_does_not_cover_a_variant_with_its_own_symbol() {
    let conn = catalog(&[
        ("Amp", "MCP6L01x-xOT", "", ""),
        ("Amp", "MCP6L01x-xLT", "", ""),
        ("Amp", "MCP6L01Rx-xOT", "", ""),
        ("Amp", "MCP6L01Ux-xOT", "", ""),
        ("Reg", "MCP16301x-xCH", "", ""),
        ("Reg", "MCP16301Hx-xCH", "", ""),
        ("Reg", "MCP1640x-xCHY", "", ""),
        ("Reg", "MCP1640Bx-xCHY", "", ""),
        // Its second wildcard has the variant.
        ("Ref", "LT1634xxS8", "", ""),
        ("Ref", "LT1634xCZ", "", ""),
        // Another library's name says nothing about this one's.
        ("Other", "MCP6L01T-E-OT", "", ""),
    ]);
    for query in [
        "MCP6L01R-EOT",
        "mcp6l01r-eot",
        "MCP6L01R-EOT-TR",
        "MCP6L01U-ELT",
        "MCP16301H-ECH",
        "MCP1640B-ICHY",
        "LT1634ACS8",
    ] {
        assert!(found(&conn, query, 10).is_empty(), "{query:?}");
    }
    for (query, expected) in [
        ("MCP6L01T-EOT", "Amp:MCP6L01x-xOT"),
        ("MCP6L01T-ELT", "Amp:MCP6L01x-xLT"),
        ("MCP16301T-ECH", "Reg:MCP16301x-xCH"),
        ("LT1634AIS8", "Ref:LT1634xxS8"),
    ] {
        assert_eq!(found(&conn, query, 10), [expected], "{query:?}");
    }
}

/// The variant rules a name out even when the caller's filters hide it.
#[test]
fn a_filtered_out_variant_still_counts() {
    let conn = catalog(&[
        ("Amp", "MCP6L01x-xOT", "", ""),
        ("Amp", "MCP6L01Rx-xOT", "", ""),
    ]);
    conn.execute(
        "UPDATE symbol SET pin_count = 5 WHERE name = 'MCP6L01x-xOT'",
        [],
    )
    .unwrap();
    let compatible = |query| {
        let opts = search::CompatibleOpts {
            pins: Some(5),
            fp_pattern: None,
            query: Some(query),
            limit: 10,
            lib_filter: None,
        };
        hit_names(&search::find_compatible(&conn, opts).unwrap())
    };
    assert_eq!(compatible("MCP6L01T-EOT"), ["Amp:MCP6L01x-xOT"]);
    assert!(compatible("MCP6L01R-EOT").is_empty());
}

#[test]
fn a_bare_reel_suffix_is_dropped_only_after_a_digit() {
    let conn = catalog(&[
        ("MCU", "STM32F103C8Tx", "", ""),
        ("Reg", "LD1117S33", "", ""),
        ("Reg", "LD1117S50", "", ""),
        ("Reg", "LD1117S50TR_SOT223", "", ""),
        ("Reg", "TC2014-3.3VxCT", "", ""),
        ("Reg", "LK112M33", "", ""),
        ("Reg", "LK112M33TR", "", ""),
    ]);
    for (query, expected) in [
        ("STM32F103C8T6TR", Some("MCU:STM32F103C8Tx")),
        ("stm32f103c8t6tr", Some("MCU:STM32F103C8Tx")),
        ("LD1117S33TR", Some("Reg:LD1117S33")),
        // The library spells the `TR` out, so it is part of the name.
        ("LD1117S50TR", Some("Reg:LD1117S50TR_SOT223")),
        ("LK112M33TR", Some("Reg:LK112M33TR")),
        // `CT` and `CTTR` could be different packages.
        ("TC2014-3.3VECTTR", None),
    ] {
        let names = found(&conn, query, 10);
        assert_eq!(names, expected.into_iter().collect::<Vec<_>>(), "{query:?}");
    }
}

#[test]
fn a_part_number_stays_in_the_library_typed_before_it() {
    let conn = catalog(&[("MCU_ST", "STM32F103C8Tx", "", ""), ("Device", "R", "", "")]);
    for query in [
        "MCU_ST:STM32F103C8T6",
        "mcu_st:STM32F103C8T6-TR",
        "tray, MCU_ST:STM32F103C8T6",
    ] {
        assert_eq!(
            found(&conn, query, 10),
            ["MCU_ST:STM32F103C8Tx"],
            "{query:?}"
        );
    }
    for query in [
        "foo:STM32F103C8T6",
        "Device:STM32F103C8T6",
        "Device:STM32F103C8T6TR",
        "tray, Device:STM32F103C8T6",
    ] {
        assert!(found(&conn, query, 10).is_empty(), "{query:?}");
    }
}

/// Each term of a number adds to the cost of looking it up.
#[test]
fn a_part_number_has_as_many_terms_as_a_name() {
    // The index separates terms at U+05B0 too, though Rust calls it a letter.
    for separator in ["-", "\u{5b0}"] {
        let spell = |name: &str| name.replace('-', separator);
        let (short, long) = (
            spell("AB-1-2-3-4-5-6-7-8x"),
            spell("AB-1-2-3-4-5-6-7-8-9-0x"),
        );
        let conn = catalog(&[("A", &short, "", ""), ("A", &long, "", "")]);
        assert_eq!(
            found(&conn, &spell("AB-1-2-3-4-5-6-7-8C"), 10),
            [format!("A:{short}")]
        );
        assert!(found(&conn, &spell("AB-1-2-3-4-5-6-7-8-9-0C"), 10).is_empty());
    }
    let conn = catalog(&[("A", "AB-1-2-3-4-5-6-7-8x", "", "")]);
    // A word that is too long does not hide a shorter one.
    let query = format!("{}qz9 AB-1-2-3-4-5-6-7-8C", "5-".repeat(29));
    assert_eq!(found(&conn, &query, 10), ["A:AB-1-2-3-4-5-6-7-8x"]);
}

#[test]
fn fts5_queries_are_bounded() {
    let conn = parts();
    let run = |query: &str| {
        search::search(
            &conn,
            search::SearchOpts {
                query,
                limit: 10,
                lib_filter: None,
            },
        )
    };
    let prefixes = |n| vec!["a*"; n].join(" ");
    let terms = |n| vec!["timer"; n].join(" OR ");
    let initials = |n| vec!["^a"; n].join(" ");
    for query in [
        prefixes(4),
        terms(16),
        initials(16),
        format!("\"{}\"", "* ".repeat(20)),
        format!("NEAR({}) AND timer", "1 ".repeat(15)),
    ] {
        assert!(run(&query).is_ok(), "{query:?}");
    }
    for query in [
        prefixes(5),
        terms(17),
        initials(17),
        format!("\"{}\"", "1 ".repeat(17)),
        format!("\"{}\"", "AND ".repeat(17)),
        format!("NEAR({})", "1 ".repeat(17)),
        // Operators glued into one word are terms, and so is a bare `NEAR`.
        format!("timer OR {}", ["AND"; 17].join("_")),
        format!("timer OR {}", ["OR"; 17].join("_")),
        format!("timer OR {}", ["OR"; 17].join("\x1a")),
        ["NEAR"; 17].join(" OR "),
        // Letters to Rust, separators to FTS5.
        format!("timer OR {}", "1\u{5b0}".repeat(17)),
        format!("\"{}\"", "aⒶ".repeat(17)),
    ] {
        assert!(
            matches!(run(&query), Err(tokito_symbols::Error::QueryTooBroad)),
            "{query:?}"
        );
    }
    // Plain text has its own bounds and is never refused.
    assert!(run(&vec!["timer"; 40].join(" ")).is_ok());
}

#[test]
fn list_libraries_returns_expected_counts() {
    let conn = common::fixture_db();
    let libs = search::list_libraries(&conn).unwrap();
    assert_eq!(libs.len(), 2);
    let amp = libs.iter().find(|l| l.name == "Amplifier_Op").unwrap();
    assert_eq!(amp.symbol_count, 2);
    let dev = libs.iter().find(|l| l.name == "Device").unwrap();
    assert_eq!(dev.symbol_count, 1);
}

/// Copies `Device:R` into `Device_Alt` and gives `Device` the source at
/// `device_priority` and `Device_Alt` the other one.
fn shared_name_db(device_priority: i64) -> rusqlite::Connection {
    let conn = common::fixture_db();
    conn.execute_batch(&format!(
        "INSERT INTO source(id, name, repository, revision, license, attribution)
         VALUES (1, 'first', 'r', printf('%040d', 1), 'CC-BY-4.0', 'A'),
                (2, 'second', 'r', printf('%040d', 2), 'CC-BY-4.0', 'B');
         UPDATE lib SET source_id = {device_priority} WHERE name = 'Device';
         INSERT INTO lib(name, source_id) VALUES ('Device_Alt', {alt});
         INSERT INTO symbol(lib_id, name, ref_des, description, keywords, fp_filters, datasheet,
                            footprint, pin_count, flags, body, body_format)
         SELECT (SELECT id FROM lib WHERE name = 'Device_Alt'), 'r', ref_des, description,
                keywords, fp_filters, datasheet, footprint, pin_count, flags, body, body_format
           FROM symbol WHERE name = 'R';",
        alt = 3 - device_priority,
    ))
    .unwrap();
    conn
}

fn ids_and_preference(conn: &rusqlite::Connection, query: &str) -> Vec<(String, bool)> {
    search::search(
        conn,
        search::SearchOpts {
            query,
            limit: 10,
            lib_filter: None,
        },
    )
    .unwrap()
    .into_iter()
    .filter(|r| r.name.eq_ignore_ascii_case("R"))
    .map(|r| (format!("{}:{}", r.lib, r.name), r.preferred))
    .collect()
}

#[test]
fn a_shared_name_prefers_the_earlier_source() {
    let conn = shared_name_db(1);
    assert_eq!(
        ids_and_preference(&conn, "R"),
        [("Device:R".into(), true), ("Device_Alt:r".into(), false)]
    );
    let conn = shared_name_db(2);
    assert_eq!(
        ids_and_preference(&conn, "R"),
        [("Device_Alt:r".into(), true), ("Device:R".into(), false)]
    );
}

#[test]
fn without_sources_every_row_is_preferred() {
    let conn = common::fixture_db();
    let hits = search::search(
        &conn,
        search::SearchOpts {
            query: "opamp",
            limit: 10,
            lib_filter: None,
        },
    )
    .unwrap();
    assert!(!hits.is_empty());
    assert!(hits.iter().all(|r| r.preferred));
}
