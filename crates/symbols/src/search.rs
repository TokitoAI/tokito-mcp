//! FTS5-backed keyword search and structured capability search over the
//! official catalog (the CERN-derived `symbol` table). Every row is
//! `source = official`; generated symbols are searched in tokito-api and
//! merged by the server.

use std::collections::HashSet;

use rusqlite::{types::ToSql, Connection, Row};
use unicode_normalization::char::is_combining_mark;

use crate::{
    model::{Source, SymbolRef},
    Result,
};

pub struct SearchOpts<'a> {
    pub query: &'a str,
    pub limit: u32,
    pub lib_filter: Option<&'a str>,
}

/// Capability search — combines structured filters (pin count, footprint
/// pattern) with optional FTS5 keyword ranking.
///
/// When `query` is `None`, results are ordered by `(pin_count, lib, name)`
/// for determinism. When present, results are ranked as in [`search`].
pub struct CompatibleOpts<'a> {
    pub pins: Option<u32>,
    /// Matched as `%pattern%` against both `fp_filters` and `footprint`.
    pub fp_pattern: Option<&'a str>,
    pub query: Option<&'a str>,
    pub limit: u32,
    pub lib_filter: Option<&'a str>,
}

/// Keyword search. A query written in FTS5 syntax (see [`has_fts5_syntax`])
/// reaches FTS5 untouched and ranks by BM25. Any other text is a plain query
/// and ranks as described on [`plain_search`].
pub fn search(conn: &Connection, opts: SearchOpts<'_>) -> Result<Vec<SymbolRef>> {
    let filters = Filters {
        lib: opts.lib_filter,
        ..Filters::default()
    };
    run_match_query(conn, opts.query, &filters, opts.limit)
}

pub fn find_compatible(conn: &Connection, opts: CompatibleOpts<'_>) -> Result<Vec<SymbolRef>> {
    let filters = Filters {
        pins: opts.pins,
        fp_pattern: opts.fp_pattern,
        lib: opts.lib_filter,
    };
    match opts.query {
        Some(query) => run_match_query(conn, query, &filters, opts.limit),
        None => Ok(select(
            conn,
            Rows::All,
            &filters,
            opts.limit.into(),
            |_| true,
        )?),
    }
}

/// Runs a keyword query. Only FTS5 rejecting the syntax of a caller-written
/// query becomes [`Error::InvalidQuery`](crate::Error::InvalidQuery) (a 400).
/// Any other failure, such as a corrupt row, stays an internal fault (a 500)
/// that is logged and never shown to the client.
fn run_match_query(
    conn: &Connection,
    query: &str,
    filters: &Filters<'_>,
    limit: u32,
) -> Result<Vec<SymbolRef>> {
    if has_fts5_syntax(query) {
        select(conn, Rows::Fts5(query), filters, limit.into(), |_| true).map_err(query_error)
    } else {
        Ok(plain_search(conn, query, filters, limit)?)
    }
}

/// Searches for the words of a plain query, in three tiers:
///
/// 1. symbols whose whole name is the query, ignoring case and separators;
/// 2. symbols containing every term as a whole token, best BM25 first;
/// 3. if those leave room under `limit`, symbols containing every term as a
///    token prefix, best BM25 first.
///
/// A query with no terms in it (`_`, `--`) matches nothing.
fn plain_search(
    conn: &Connection,
    query: &str,
    filters: &Filters<'_>,
    limit: u32,
) -> rusqlite::Result<Vec<SymbolRef>> {
    let terms = split_terms(query);
    if terms.is_empty() {
        return Ok(Vec::new());
    }
    let limit_rows = limit as usize;

    let name = NameQuery::new(&terms);
    let mut rows = select(
        conn,
        Rows::Plain(&name.candidates),
        filters,
        NO_LIMIT,
        |n| name.keys.contains(&name_key(n)),
    )?;
    // `+3.3V` and `-3.3V` share a key: the one spelled as typed goes first.
    let typed = query.trim().to_lowercase();
    rows.sort_by_cached_key(|row| row.name.to_lowercase() != typed);
    let named = rows.len();

    let mut seen: HashSet<(String, String)> = rows.iter().map(row_key).collect();
    for prefix in [false, true] {
        // One-character terms stay exact in the prefix tier (see `match_all`),
        // so without a longer term it would only repeat the token tier.
        let repeats = prefix && !terms.iter().any(|term| takes_prefix(term));
        if repeats || rows.len() >= limit_rows {
            break;
        }
        let expr = match_all(&terms, prefix);
        let tier = select(conn, Rows::Plain(&expr), filters, limit.into(), |_| true)?;
        rows.extend(tier.into_iter().filter(|row| seen.insert(row_key(row))));
    }
    rows.truncate(limit_rows);
    order_scores(&mut rows, named);
    Ok(rows)
}

fn row_key(row: &SymbolRef) -> (String, String) {
    (row.lib.clone(), row.name.clone())
}

/// Makes `score` agree with the row order. Each tier is scored by its own
/// BM25 query, so a row can score better than one from the tier above it.
/// The `named` rows at the front take the best score that follows them; every
/// later row scores no better than the row before it.
fn order_scores(rows: &mut [SymbolRef], named: usize) {
    for i in (1..rows.len().min(named + 1)).rev() {
        rows[i - 1].score = rows[i - 1].score.min(rows[i].score);
    }
    for i in 1..rows.len() {
        rows[i].score = rows[i].score.max(rows[i - 1].score);
    }
}

/// Splits text where the index's `unicode61` tokenizer does: at everything
/// that is not a letter, a number or a mark on one of those.
fn split_terms(query: &str) -> Vec<&str> {
    query
        .split(|c: char| !c.is_alphanumeric() && !is_combining_mark(c))
        .filter(|term| term.contains(char::is_alphanumeric))
        .collect()
}

/// An FTS5 expression matching rows that contain every term, in any column
/// and order. A row/column count matches its zero-padded form too: KiCad pads
/// connector names (`Conn_01x02`) but not displays (`HD44780_16x2`), and
/// people type either.
///
/// With `prefix`, a term also matches tokens that start with it. A single
/// character starts too many tokens to say anything, so it stays exact.
fn match_all(terms: &[&str], prefix: bool) -> String {
    let mut seen = HashSet::new();
    let (mut words, mut groups) = (Vec::new(), Vec::new());
    for term in terms {
        if !seen.insert(term.to_lowercase()) {
            continue;
        }
        let star = if prefix && takes_prefix(term) {
            "*"
        } else {
            ""
        };
        match padded_row_col(term) {
            Some(padded) if padded != *term => {
                groups.push(format!(
                    "({}{star} OR {}{star})",
                    quote(term),
                    quote(&padded)
                ));
            }
            _ => words.push(format!("{}{star}", quote(term))),
        }
    }
    // Juxtaposed strings rather than `AND`: FTS5 then ignores a string its
    // tokenizer finds no token in. Its grammar needs `AND` next to a group.
    if !words.is_empty() {
        groups.insert(0, words.join(" "));
    }
    groups.join(" AND ")
}

fn takes_prefix(term: &str) -> bool {
    term.chars().nth(1).is_some()
}

/// An FTS5 string, which FTS5 tokenizes but never parses. Terms cannot
/// contain a quote: [`split_terms`] splits on it.
fn quote(text: &str) -> String {
    format!("\"{text}\"")
}

/// Finds symbols by whole name through the FTS index, which avoids a scan.
struct NameQuery {
    /// FTS5 expression for names that begin with the query.
    candidates: String,
    /// The [`name_key`]s that count as the name asked for.
    keys: [String; 2],
}

impl NameQuery {
    fn new(terms: &[&str]) -> Self {
        let padded: Vec<String> = terms
            .iter()
            .map(|term| padded_row_col(term).unwrap_or_else(|| term.to_string()))
            .collect();
        // As typed, zero-padded, and as one word (`LM-358` for `LM358`).
        let mut spellings = vec![terms.join(" "), padded.join(" "), terms.concat()];
        spellings.dedup();
        let starts: Vec<String> = spellings
            .iter()
            .map(|name| format!("^{}", quote(name)))
            .collect();
        Self {
            candidates: format!("name : ({})", starts.join(" OR ")),
            keys: [name_key(&terms.concat()), name_key(&padded.concat())],
        }
    }
}

/// A name without case or separators.
fn name_key(name: &str) -> String {
    split_terms(name).concat().to_lowercase()
}

/// Classifies an error from executing a `MATCH` statement: a query-syntax
/// problem becomes [`Error::InvalidQuery`], anything else passes through as
/// [`Error::Sql`] unchanged (so it gets the usual 500 treatment upstream).
fn query_error(e: rusqlite::Error) -> crate::Error {
    if is_query_syntax_error(&e) {
        crate::Error::InvalidQuery(e.to_string())
    } else {
        crate::Error::Sql(e)
    }
}

/// True when `e` is FTS5/SQLite rejecting a `MATCH` argument's syntax (a bad
/// column filter, unbalanced quotes, a bare `AND`/`OR`/`NOT` with no
/// operand, ...) — narrowly, by primary SQLite result code, not by message
/// text (version-dependent and free-form) or by "any error from this call
/// site" (too broad: a corrupt row must stay a 500).
///
/// SQLite reports every one of these as a generic `SQLITE_ERROR`, which
/// rusqlite classifies as `ErrorCode::Unknown` (it has no dedicated variant
/// for "generic error" — every *other* primary result code SQLite defines
/// gets its own named `ErrorCode`). Checking the enum variant is therefore
/// enough to exclude, structurally, the failure modes this must never
/// swallow:
///   - `rusqlite::Error::FromSqlConversionFailure` /
///     `InvalidColumnType` / `InvalidColumnIndex` / `Utf8Error` — row-decode
///     failures. These aren't even `SqliteFailure`, so the outer `matches!`
///     already excludes them regardless of `ErrorCode`.
///   - `SqliteFailure` with `ErrorCode::DatabaseCorrupt` / `SystemIoFailure`
///     / `DatabaseBusy` / `NotADatabase` (SQLite's `CORRUPT`/`IOERR`/`BUSY`/
///     `NOTADB`) — each has its own dedicated `ErrorCode` variant distinct
///     from `Unknown`, so these fall through to `Error::Sql` (500) too.
fn is_query_syntax_error(e: &rusqlite::Error) -> bool {
    matches!(
        e,
        rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error {
                code: rusqlite::ErrorCode::Unknown,
                ..
            },
            _,
        )
    )
}

/// The columns of `symbol_fts`, the only names FTS5 accepts in a column filter.
const FTS_COLUMNS: [&str; 4] = ["name", "description", "keywords", "fp_filters"];

/// True when `query` is written in FTS5 syntax: it has a quote, a parenthesis,
/// a `*`, a column filter, or `AND`/`OR`/`NOT`/`NEAR` as a word of its own
/// (FTS5 operators are upper case). `AND-gate` and `NOT_gate` are plain text.
fn has_fts5_syntax(query: &str) -> bool {
    query.contains(['"', '(', ')', '*'])
        || has_column_filter(query)
        || query
            .split(is_fts5_space)
            .any(|word| matches!(word, "AND" | "OR" | "NOT" | "NEAR"))
}

/// A colon is a column filter only after a column of the index or a `{...}`
/// column list. Otherwise it is punctuation, as in a `1:4` ratio or a
/// `Device:R` symbol id, which FTS5 would reject as an unknown column.
fn has_column_filter(query: &str) -> bool {
    query.match_indices(':').any(|(colon, _)| {
        let before = query[..colon].trim_end_matches(is_fts5_space);
        let word = before
            .rsplit(|c: char| c.is_ascii() && !c.is_ascii_alphanumeric() && c != '_')
            .next()
            .unwrap_or_default();
        before.ends_with('}') || FTS_COLUMNS.iter().any(|c| c.eq_ignore_ascii_case(word))
    })
}

fn is_fts5_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r')
}

/// Parses `term` as a whole `<1-2 digits>x<1-2 digits>` row/column token and
/// returns its zero-padded form, or `None` if `term` isn't shaped like one —
/// extra characters before/after the digits, or a digit run longer than 2
/// (KiCad's row/column counts never exceed two digits, so e.g. `100x200` or
/// `1x100` is some other kind of numeric token — a part number, a
/// voltage — not a pin count, and must pass through untouched).
fn padded_row_col(term: &str) -> Option<String> {
    let chars: Vec<char> = term.chars().collect();
    let (padded, consumed) = match_row_col(&chars)?;
    (consumed == chars.len()).then_some(padded)
}

/// Tries to parse a `<digits>x<digits>` run at the start of `chars`. Returns
/// the zero-padded replacement and how many source chars it consumed.
/// Digit runs are capped at 2 on each side — see [`padded_row_col`].
fn match_row_col(chars: &[char]) -> Option<(String, usize)> {
    let mut idx = 0;
    while idx < chars.len() && idx < 2 && chars[idx].is_ascii_digit() {
        idx += 1;
    }
    if idx == 0 || (idx < chars.len() && chars[idx].is_ascii_digit()) {
        return None; // no leading digits, or a 3rd digit (run too long)
    }
    let first: String = chars[..idx].iter().collect();

    if idx >= chars.len() || (chars[idx] != 'x' && chars[idx] != 'X') {
        return None;
    }
    idx += 1;

    let second_start = idx;
    while idx < chars.len() && idx - second_start < 2 && chars[idx].is_ascii_digit() {
        idx += 1;
    }
    if idx == second_start || (idx < chars.len() && chars[idx].is_ascii_digit()) {
        return None; // no trailing digits, or a 3rd digit (run too long)
    }
    let second: String = chars[second_start..idx].iter().collect();

    Some((format!("{first:0>2}x{second:0>2}"), idx))
}

#[cfg(test)]
mod plain_query_tests {
    use super::{has_fts5_syntax, match_all, padded_row_col, split_terms};

    // --- padded_row_col: the row/col pattern matcher ---

    #[test]
    fn pads_bare_row_col_term() {
        assert_eq!(padded_row_col("1x02").as_deref(), Some("01x02"));
        assert_eq!(padded_row_col("1x2").as_deref(), Some("01x02"));
        assert_eq!(padded_row_col("01x2").as_deref(), Some("01x02"));
        assert_eq!(padded_row_col("2x5").as_deref(), Some("02x05"));
    }

    #[test]
    fn already_padded_round_trips() {
        assert_eq!(padded_row_col("01x02").as_deref(), Some("01x02"));
    }

    #[test]
    fn does_not_touch_longer_digit_runs() {
        // Not a row/col pattern — a 3rd digit on either side means this is
        // some other numeric token (part number, voltage, etc), not a pin
        // count, so it must pass through untouched.
        assert_eq!(padded_row_col("100x200"), None);
        assert_eq!(padded_row_col("1x100"), None);
    }

    #[test]
    fn must_match_the_whole_term() {
        // "R1x02" — glued to a letter, not a standalone row/col term — is
        // left alone rather than guessed at.
        assert_eq!(padded_row_col("R1x02"), None);
        assert_eq!(padded_row_col("resistor"), None);
    }

    // --- has_fts5_syntax: the passthrough detector ---

    #[test]
    fn detects_fts5_syntax() {
        for q in [
            "fp_filters:Connector*",
            "name:LM358",
            "Name : LM358",
            "opamp -description:dual",
            "{name keywords}:LM358",
            "he\"llo",
            "(pin OR header)",
            "NEAR(pin header)",
            "1x02*",
            "foo AND bar",
            "foo\tNOT\nbar",
            "AND gate",
            "NEAR thing",
        ] {
            assert!(has_fts5_syntax(q), "{q:?} is FTS5 syntax");
        }
    }

    #[test]
    fn ordinary_text_is_not_fts5_syntax() {
        for q in [
            "resistor",
            "Pin_Header_1x02",
            "_",
            "USB-C",
            "1/4W",
            "+3.3V",
            "1:4",
            "Device:R",
            "my_name:x",
            "AND_gate",
            "AND-gate",
            "nand or nor",
            "コネクタ",
        ] {
            assert!(!has_fts5_syntax(q), "{q:?} is plain text");
        }
    }

    // --- plain queries: terms and the FTS5 expression built from them ---

    #[test]
    fn splits_where_the_index_tokenizer_does() {
        assert_eq!(split_terms("USB-C"), ["USB", "C"]);
        assert_eq!(
            split_terms("Pin_Header 3.3V,1/4W"),
            ["Pin", "Header", "3", "3V", "1", "4W"]
        );
        assert_eq!(
            split_terms("re\u{301}sistance 10µF"),
            ["re\u{301}sistance", "10µF"]
        );
        assert!(split_terms(" _-./\u{301}\0").is_empty());
    }

    #[test]
    fn row_col_terms_match_both_forms() {
        assert_eq!(
            match_all(&["header", "2x5", "jumper", "Header"], false),
            r#""header" "jumper" AND ("2x5" OR "02x05")"#
        );
        assert_eq!(match_all(&["01x02"], false), r#""01x02""#);
    }

    #[test]
    fn prefixes_every_term_but_single_characters() {
        assert_eq!(
            match_all(&["USB", "C", "1x4"], true),
            r#""USB"* "C" AND ("1x4"* OR "01x04"*)"#
        );
    }
}

// TokitoAI/tokito-mcp#106 review, round 2: `is_query_syntax_error` /
// `query_error` must classify a genuine FTS5 query-syntax rejection as
// `Error::InvalidQuery` (→ 400) but leave every other kind of
// `rusqlite::Error` — row-decode failures in particular — as `Error::Sql`
// (→ 500), never the other way around. `run_match_query`'s doc comment
// explains why: an earlier version mapped *every* error from that call
// site to `InvalidQuery`, which turned a corrupt catalog into a
// misleading 400 with a leaked raw rusqlite message and no server log.
#[cfg(test)]
mod query_error_tests {
    use super::{is_query_syntax_error, query_error};
    use rusqlite::{ffi, Error as SqlError, ErrorCode};

    /// Behind a function call so the `invalid_from_utf8` lint doesn't flag
    /// the (deliberately) invalid literal at the `from_utf8` call site.
    fn invalid_utf8_bytes() -> Vec<u8> {
        vec![0xff]
    }

    fn sqlite_failure(code: ErrorCode) -> SqlError {
        SqlError::SqliteFailure(
            ffi::Error {
                code,
                extended_code: 1,
            },
            Some("synthetic".to_string()),
        )
    }

    #[test]
    fn generic_sqlite_error_is_a_query_syntax_error() {
        // What FTS5 actually reports for every syntax rejection: unbalanced
        // quotes, a bad column filter, a bare boolean operator, ... — no
        // dedicated SQLite result code, so rusqlite classifies it Unknown.
        let e = sqlite_failure(ErrorCode::Unknown);
        assert!(is_query_syntax_error(&e));
        assert!(matches!(query_error(e), crate::Error::InvalidQuery(_)));
    }

    #[test]
    fn row_decode_failures_are_never_query_syntax_errors() {
        // None of these are even `SqliteFailure` — a corrupt catalog fails
        // to decode a column, which is nothing FTS5's query grammar had any
        // say in.
        let cases = [
            SqlError::FromSqlConversionFailure(0, rusqlite::types::Type::Blob, "synthetic".into()),
            SqlError::InvalidColumnType(3, "description".into(), rusqlite::types::Type::Blob),
            SqlError::InvalidColumnIndex(3),
            SqlError::Utf8Error(3, std::str::from_utf8(&invalid_utf8_bytes()).unwrap_err()),
        ];
        for e in cases {
            assert!(
                !is_query_syntax_error(&e),
                "{e:?} must not be a query-syntax error"
            );
            let mapped = query_error(e);
            assert!(
                matches!(mapped, crate::Error::Sql(_)),
                "must stay Error::Sql (→ 500), got {mapped:?}"
            );
        }
    }

    #[test]
    fn other_sqlite_result_codes_are_never_query_syntax_errors() {
        // Each of these has its own dedicated `ErrorCode` distinct from
        // `Unknown` — corruption, I/O, contention, and "not a database
        // file" are catalog/infra problems, not something a caller's query
        // text could ever cause.
        for code in [
            ErrorCode::DatabaseCorrupt,
            ErrorCode::SystemIoFailure,
            ErrorCode::DatabaseBusy,
            ErrorCode::NotADatabase,
        ] {
            let e = sqlite_failure(code);
            assert!(
                !is_query_syntax_error(&e),
                "{code:?} must not be a query-syntax error"
            );
            assert!(matches!(query_error(e), crate::Error::Sql(_)));
        }
    }
}

fn row_to_ref(r: &Row<'_>) -> rusqlite::Result<SymbolRef> {
    Ok(SymbolRef {
        lib: r.get(0)?,
        name: r.get(1)?,
        ref_des: r.get(2)?,
        description: r.get(3)?,
        keywords: r.get(4)?,
        pin_count: r.get::<_, i64>(5)? as u16,
        score: r.get::<_, f64>(6)? as f32,
        source: Source::Official,
    })
}

/// Structured conditions that narrow any search.
#[derive(Default)]
struct Filters<'a> {
    pins: Option<u32>,
    fp_pattern: Option<&'a str>,
    lib: Option<&'a str>,
}

/// Which rows to read, and in what order.
enum Rows<'a> {
    /// Every symbol, by pin count, library and name.
    All,
    /// Matches for a caller-written FTS5 query, by BM25.
    Fts5(&'a str),
    /// Matches for an expression built from a plain query, by weighted BM25.
    Plain(&'a str),
}

/// SQLite reads a negative `LIMIT` as no limit.
const NO_LIMIT: i64 = -1;

/// Reads up to `limit` rows, keeping those whose name passes `keep`.
fn select(
    conn: &Connection,
    rows: Rows<'_>,
    filters: &Filters<'_>,
    limit: i64,
    keep: impl Fn(&str) -> bool,
) -> rusqlite::Result<Vec<SymbolRef>> {
    let (score, from, order, expr) = match rows {
        Rows::All => (
            "0.0",
            "symbol s JOIN lib l ON l.id = s.lib_id WHERE 1=1",
            "s.pin_count, l.name, s.name",
            None,
        ),
        Rows::Fts5(expr) => (
            "bm25(symbol_fts)",
            "symbol_fts JOIN symbol s ON s.id = symbol_fts.rowid \
             JOIN lib l ON l.id = s.lib_id WHERE symbol_fts MATCH ?",
            "score",
            Some(expr),
        ),
        // Weights follow the column order in schema.sql: a hit in the name
        // counts most, then keywords, then the description. Sorting on `rank`
        // lets FTS5 sort by itself, and CROSS JOIN keeps it the outer loop, so
        // symbols are read only until `limit` is reached.
        Rows::Plain(expr) => (
            "symbol_fts.rank",
            "symbol_fts CROSS JOIN symbol s ON s.id = symbol_fts.rowid \
             CROSS JOIN lib l ON l.id = s.lib_id WHERE symbol_fts MATCH ? \
             AND symbol_fts.rank MATCH 'bm25(10.0, 2.0, 4.0, 1.0)'",
            "symbol_fts.rank",
            Some(expr),
        ),
    };
    let mut sql = format!(
        "SELECT l.name, s.name, s.ref_des, s.description, s.keywords, s.pin_count, \
         {score} AS score FROM {from}"
    );
    let mut params: Vec<Box<dyn ToSql>> = Vec::new();
    if let Some(expr) = expr {
        params.push(Box::new(expr.to_string()));
    }
    if let Some(pins) = filters.pins {
        sql.push_str(" AND s.pin_count = ?");
        params.push(Box::new(pins));
    }
    if let Some(pattern) = filters.fp_pattern {
        // A literal substring, so LIKE's own wildcards are escaped.
        sql.push_str(" AND (s.fp_filters LIKE ? ESCAPE '\\' OR s.footprint LIKE ? ESCAPE '\\')");
        let pattern = format!("%{}%", escape_like(pattern));
        params.push(Box::new(pattern.clone()));
        params.push(Box::new(pattern));
    }
    if let Some(lib) = filters.lib {
        sql.push_str(" AND l.name = ?");
        params.push(Box::new(lib.to_string()));
    }
    sql.push_str(&format!(" ORDER BY {order} LIMIT ?"));
    params.push(Box::new(limit));

    let mut stmt = conn.prepare_cached(&sql)?;
    let mut found = stmt.query(rusqlite::params_from_iter(params))?;
    let mut refs = Vec::new();
    while let Some(row) = found.next()? {
        if keep(&row.get::<_, String>(1)?) {
            refs.push(row_to_ref(row)?);
        }
    }
    Ok(refs)
}

/// Escape SQL `LIKE` metacharacters so a user-supplied substring matches
/// literally. Pairs with `ESCAPE '\'` in the query. The backslash must be
/// escaped first so we don't double-escape the escapes we add.
fn escape_like(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// Cheap listing of library names + their symbol counts.
pub fn list_libraries(conn: &Connection) -> Result<Vec<LibInfo>> {
    let mut stmt = conn.prepare_cached(
        "SELECT l.name, COUNT(s.id) AS n FROM lib l \
         LEFT JOIN symbol s ON s.lib_id = l.id \
         GROUP BY l.id ORDER BY l.name",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok(LibInfo {
                name: r.get(0)?,
                symbol_count: r.get::<_, i64>(1)? as u32,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct LibInfo {
    pub name: String,
    pub symbol_count: u32,
}
