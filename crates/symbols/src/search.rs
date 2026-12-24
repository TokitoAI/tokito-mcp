//! FTS5-backed keyword search and structured capability search over the
//! official catalog (the CERN-derived `symbol` table). Every row is
//! `source = official`; generated symbols are searched in tokito-api and
//! merged by the server.

use std::{cell::OnceCell, collections::HashSet};

use rusqlite::{types::ToSql, Connection, Row};
use unicode_normalization::{char::is_combining_mark, UnicodeNormalization};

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

/// Keyword search. A query written in FTS5 syntax (see [`fts5_query`]) goes to
/// FTS5 and ranks by BM25. Any other text is a plain query and ranks as
/// described on [`plain_search`].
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
            |_, _| true,
        )?),
    }
}

/// Runs a keyword query. Only FTS5 rejecting the syntax of a caller-written
/// query becomes [`Error::InvalidQuery`](crate::Error::InvalidQuery) (a 400).
/// One that would cost too much is [`Error::QueryTooBroad`](crate::Error::QueryTooBroad),
/// also a 400. Any other failure, such as a corrupt row, stays an internal
/// fault (a 500) that is logged and never shown to the client.
fn run_match_query(
    conn: &Connection,
    query: &str,
    filters: &Filters<'_>,
    limit: u32,
) -> Result<Vec<SymbolRef>> {
    match fts5_query(query) {
        Some(expr) => {
            if is_too_broad(&expr)? {
                return Err(crate::Error::QueryTooBroad);
            }
            select(conn, Rows::Fts5(&expr), filters, limit.into(), |_, _| true).map_err(query_error)
        }
        None => Ok(plain_search(conn, query, filters, limit)?),
    }
}

/// Searches for the words of a plain query, in tiers:
///
/// 1. the symbol whose `library:name` id is the whole query, ignoring case;
/// 2. symbols whose whole name is the query (see [`NameQuery`]);
/// 3. if there is none and the query is one word, the symbols whose name stands
///    for that full part number (see [`PartNumber`]);
/// 4. symbols containing every term as a whole token, best BM25 first;
/// 5. if those leave room under `limit`, symbols containing every term, with
///    longer terms matching as prefixes (see [`match_all`]), best BM25 first;
/// 6. if there is still nothing and the query is several words, the symbols
///    whose name stands for the longest part number among them.
///
/// A query the index tokenizer finds no term in (`_`, `Ⓐ`) matches nothing.
fn plain_search(
    conn: &Connection,
    query: &str,
    filters: &Filters<'_>,
    limit: u32,
) -> rusqlite::Result<Vec<SymbolRef>> {
    let terms = tokenize(query)?;
    if terms.is_empty() {
        return Ok(Vec::new());
    }
    let limit_rows = limit as usize;

    let mut rows = find_by_id(conn, query, filters)?;
    let mut seen: HashSet<(String, String)> = rows.iter().map(row_key).collect();
    if let Some(name) = NameQuery::new(&terms) {
        let mut tier = select(
            conn,
            Rows::Plain(&name.candidates),
            filters,
            NO_LIMIT,
            |_, n| name.keys.contains(&name_key(n)),
        )?;
        // `+3.3V` and `-3.3V` share a key: the one spelled as typed goes first,
        // and of the symbols spelled alike, a preferred one.
        let typed = query.trim().to_lowercase();
        tier.sort_by_cached_key(|row| (row.name.to_lowercase() != typed, !row.preferred));
        rows.extend(tier.into_iter().filter(|row| seen.insert(row_key(row))));
    }
    let one_word = !query.trim().contains(char::is_whitespace);
    if rows.is_empty() && one_word {
        rows = find_by_part_number(conn, query, filters)?;
        seen.extend(rows.iter().map(row_key));
    }
    let named = rows.len();

    for prefix in [false, true] {
        // Without a term to expand, the prefix tier would repeat the token tier.
        let repeats = prefix && !terms.iter().any(|term| takes_prefix(term));
        if repeats || rows.len() >= limit_rows {
            break;
        }
        let expr = match_all(&terms, prefix);
        let tier = select(conn, Rows::Plain(&expr), filters, limit.into(), |_, _| true)?;
        rows.extend(tier.into_iter().filter(|row| seen.insert(row_key(row))));
    }
    if rows.is_empty() && !one_word {
        rows = find_by_part_number(conn, query, filters)?;
    }
    rows.truncate(limit_rows);
    order_scores(&mut rows, named);
    Ok(rows)
}

/// The symbol a `library:name` query names, if it exists. Only case may differ.
fn find_by_id(
    conn: &Connection,
    query: &str,
    filters: &Filters<'_>,
) -> rusqlite::Result<Vec<SymbolRef>> {
    let Some((lib, name)) = query.trim().split_once(':') else {
        return Ok(Vec::new());
    };
    let Some(candidates) = NameQuery::new(&tokenize(name)?) else {
        return Ok(Vec::new());
    };
    let (lib, name) = (lib.to_lowercase(), name.to_lowercase());
    select(
        conn,
        Rows::Plain(&candidates.candidates),
        filters,
        NO_LIMIT,
        |l, n| l.to_lowercase() == lib && n.to_lowercase() == name,
    )
}

/// The symbols whose name stands for the longest part number in `query`, those
/// that assume the least about it first.
///
/// A name is dropped when its library has a closer one: `MCP6L01x-xOT` does not
/// stand for `MCP6L01R-EOT` next to `MCP6L01Rx-xOT`, which has other pins.
fn find_by_part_number(
    conn: &Connection,
    query: &str,
    filters: &Filters<'_>,
) -> rusqlite::Result<Vec<SymbolRef>> {
    let Some(part) = PartNumber::longest_in(query)? else {
        return Ok(Vec::new());
    };
    let rows = select(
        conn,
        Rows::Plain(&part.candidates()),
        filters,
        NO_LIMIT,
        |lib, name| part.may_be_in(lib) && part.closer_starts(name).is_some(),
    )?;
    let mut matches: Vec<(Vec<String>, SymbolRef)> = rows
        .into_iter()
        .filter_map(|row| Some((part.closer_starts(&row.name)?, row)))
        .collect();

    let starts: HashSet<&String> = matches.iter().flat_map(|(starts, _)| starts).collect();
    if !starts.is_empty() {
        let starts: Vec<String> = starts
            .into_iter()
            .map(|start| format!("^{}*", quote(start)))
            .collect();
        // Unfiltered: a closer name counts even if the caller filtered it out.
        let closer = select(
            conn,
            Rows::Plain(&format!("name : ({})", starts.join(" OR "))),
            &Filters::default(),
            NO_LIMIT,
            |_, _| true,
        )?;
        matches.retain(|(starts, row)| {
            !closer.iter().any(|other| {
                let name = other.name.to_lowercase();
                other.lib == row.lib && starts.iter().any(|start| name.starts_with(start))
            })
        });
    }
    matches.sort_by_key(|(starts, _)| starts.len());
    Ok(matches.into_iter().map(|(_, row)| row).collect())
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

/// The tokenizer `schema.sql` gives `symbol_fts`.
const TOKENIZER: &str = "unicode61 remove_diacritics 2";

/// The terms the index's tokenizer finds in `text`, in order and folded as the
/// index stores them: `Cö-1` is `co`, `1`. FTS5 does the work, because its
/// Unicode tables are its own: unlike Rust's, they have no letter in `Ⓐ` or in
/// a lone combining mark.
///
/// FTS5 also takes a character it does not know, such as a new emoji, for a
/// letter. No one searches for those, so they separate terms here.
fn tokenize(text: &str) -> rusqlite::Result<Vec<String>> {
    let text = text.replace(|c: char| !c.is_alphanumeric() && !is_combining_mark(c), " ");
    thread_local! {
        static SCRATCH: OnceCell<Connection> = const { OnceCell::new() };
    }
    SCRATCH.with(|cell| {
        let conn = match cell.get() {
            Some(conn) => conn,
            None => {
                let conn = Connection::open_in_memory()?;
                conn.execute_batch(&format!(
                    "CREATE VIRTUAL TABLE doc USING fts5(text, content='', tokenize='{TOKENIZER}');
                     CREATE VIRTUAL TABLE term USING fts5vocab(doc, instance);"
                ))?;
                cell.get_or_init(|| conn)
            }
        };
        // Rolled back when dropped, which empties the table for the next text.
        let _scratch = conn.unchecked_transaction()?;
        conn.prepare_cached("INSERT INTO doc(text) VALUES(?)")?
            .execute([&text])?;
        let mut stmt = conn.prepare_cached("SELECT term FROM term ORDER BY offset")?;
        let terms = stmt.query_map([], |row| row.get(0))?.collect();
        terms
    })
}

/// The most terms of one query that match as prefixes. FTS5 reads every row
/// under a prefix, so each one adds to the cost of a query.
const MAX_PREFIX_TERMS: usize = 8;

/// An FTS5 expression matching rows that contain every term, in any column
/// and order. A row/column count matches its zero-padded form too: KiCad pads
/// connector names (`Conn_01x02`) but not displays (`HD44780_16x2`), and
/// people type either.
///
/// With `prefix`, the first [`MAX_PREFIX_TERMS`] terms that [`takes_prefix`]
/// allows also match tokens that start with them. The others stay exact.
fn match_all(terms: &[String], prefix: bool) -> String {
    let mut seen = HashSet::new();
    let mut prefixes_left = if prefix { MAX_PREFIX_TERMS } else { 0 };
    let (mut words, mut groups) = (Vec::new(), Vec::new());
    for term in terms {
        if !seen.insert(term) {
            continue;
        }
        let star = if prefixes_left > 0 && takes_prefix(term) {
            prefixes_left -= 1;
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
    // FTS5's grammar needs `AND` next to a group.
    if !words.is_empty() {
        groups.insert(0, words.join(" "));
    }
    groups.join(" AND ")
}

/// Shorter terms start too many tokens to say anything.
fn takes_prefix(term: &str) -> bool {
    term.chars().count() >= 3
}

/// An FTS5 string, which FTS5 tokenizes but never parses. `text` must not
/// contain a quote. No term does, and a query with one is FTS5 syntax.
fn quote(text: &str) -> String {
    format!("\"{text}\"")
}

/// The most terms a name can have: the longest names in the catalog are about
/// 50 characters.
const MAX_NAME_TERMS: usize = 16;

/// Finds symbols by whole name through the FTS index, which avoids a scan.
///
/// Separators in the query are ignored, so `LM-358` finds `LM358`. The reverse
/// does not hold: when the name has a separator the query lacks, as in `LM380N8`
/// for `LM380N-8`, the index holds two tokens and neither is the typed term.
struct NameQuery {
    /// FTS5 expression for names that begin with the query.
    candidates: String,
    /// The [`name_key`]s that count as the name asked for.
    keys: [String; 2],
}

impl NameQuery {
    /// `None` when no name can have these terms.
    fn new(terms: &[String]) -> Option<Self> {
        if terms.is_empty() || terms.len() > MAX_NAME_TERMS {
            return None;
        }
        let padded: Vec<String> = terms
            .iter()
            .map(|term| padded_row_col(term).unwrap_or_else(|| term.clone()))
            .collect();
        // As typed, zero-padded, and as one word (`LM-358` for `LM358`).
        let mut spellings = vec![terms.join(" "), padded.join(" "), terms.concat()];
        spellings.dedup();
        let starts: Vec<String> = spellings
            .iter()
            .map(|name| format!("^{}", quote(name)))
            .collect();
        Some(Self {
            candidates: format!("name : ({})", starts.join(" OR ")),
            keys: [name_key(&terms.concat()), name_key(&padded.concat())],
        })
    }
}

/// A name without case, accents or separators.
fn name_key(name: &str) -> String {
    name.nfkd()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// A full part number typed for a symbol whose name covers several parts.
/// KiCad writes a lowercase `x` in such a name for "any character":
/// `STM32F103C8Tx` stands for `STM32F103C8T6`.
struct PartNumber<'a> {
    /// The library in front of the number, as in `MCU_ST_STM32F1:STM32F103C8T6`.
    lib: Option<&'a str>,
    typed: &'a str,
    /// The number without its packing suffix, if it ends in one.
    unpacked: Option<&'a str>,
}

/// Endings that say how a part is packed or plated, not which part it is.
/// Anything else after a separator can name another part (`-3.3`), so it is
/// never dropped.
const PACKING_SUFFIXES: [&str; 14] = [
    "-TR", "/TR", "-REEL", "-REEL7", "-RL", "-RL7", "-R7", "-TRL", "/NOPB", "#PBF", "#TRPBF",
    "-TUBE", "-TRAY", "+T",
];

impl<'a> PartNumber<'a> {
    /// The fewest characters in a typed part number.
    const MIN_CHARS: usize = 6;
    /// The most characters and terms in one. No KiCad name is longer or has
    /// more, and each adds to the cost of [`candidates`](Self::candidates).
    const MAX_CHARS: usize = 50;
    const MAX_TERMS: usize = 10;
    /// The fewest characters that must match before a wildcard.
    const MIN_LITERAL: usize = 5;

    /// The longest word of `query` that looks like a part number: letters and
    /// digits, maybe with separators between them.
    fn longest_in(query: &'a str) -> rusqlite::Result<Option<Self>> {
        let numbers = query
            .split(|c: char| c.is_whitespace() || c.is_control())
            .map(|word| {
                let word = trim_separators(word);
                match word.rsplit_once(':') {
                    Some((lib, number)) => (Some(lib), trim_separators(number)),
                    None => (None, word),
                }
            })
            .filter(|(_, number)| {
                (Self::MIN_CHARS..=Self::MAX_CHARS).contains(&number.chars().count())
                    && number.contains(char::is_alphabetic)
                    && number.contains(char::is_numeric)
            });
        let mut longest: Option<(Option<&str>, &str)> = None;
        for (lib, number) in numbers {
            let is_longer =
                longest.is_none_or(|(_, best)| number.chars().count() > best.chars().count());
            if is_longer && tokenize(number)?.len() <= Self::MAX_TERMS {
                longest = Some((lib, number));
            }
        }
        let Some((lib, typed)) = longest else {
            return Ok(None);
        };
        let unpacked = PACKING_SUFFIXES
            .iter()
            .find_map(|suffix| strip_suffix_ignore_case(typed, suffix))
            .or_else(|| Self::without_bare_reel(typed));
        Ok(Some(Self {
            lib,
            typed,
            unpacked,
        }))
    }

    /// `number` without a `TR` that no separator sets off. After a letter the
    /// `T` can belong to a package code (`TC2014-3.3VxCTTR`), so it stays.
    fn without_bare_reel(number: &str) -> Option<&str> {
        strip_suffix_ignore_case(number, "TR").filter(|part| part.ends_with(char::is_numeric))
    }

    /// Whether the query allows a symbol of the library `lib`.
    fn may_be_in(&self, lib: &str) -> bool {
        self.lib
            .is_none_or(|typed| typed.to_lowercase() == lib.to_lowercase())
    }

    /// An FTS5 expression for the names [`closer_starts`](Self::closer_starts)
    /// can accept: the number itself, and every start of it followed by an `x`.
    /// Spelling out the `x` keeps the rest of a large family from being read.
    fn candidates(&self) -> String {
        let mut starts = Vec::new();
        // The unpacked number is a start of the typed one.
        for (end, _) in self.typed.char_indices().skip(Self::MIN_LITERAL) {
            starts.push(format!("^{}*", quote(&format!("{}x", &self.typed[..end]))));
        }
        for part in std::iter::once(self.typed).chain(self.unpacked) {
            starts.push(format!("^{}", quote(part)));
        }
        format!("name : ({})", starts.join(" OR "))
    }

    /// `None` if `name` does not stand for this part number. Otherwise the
    /// lowercase starts of the names that would be closer to it, one for each
    /// thing the match assumes: that a wildcard covers the character typed
    /// there, or that a bare `TR` is packing.
    ///
    /// Every other character has to be the same, ignoring case: a wrong part in
    /// a schematic is worse than no result.
    fn closer_starts(&self, name: &str) -> Option<Vec<String>> {
        let name: Vec<char> = name.chars().collect();
        Self::starts_past_wildcards(self.typed, &name).or_else(|| {
            let mut starts = Self::starts_past_wildcards(self.unpacked?, &name)?;
            if Self::without_bare_reel(self.typed) == self.unpacked {
                starts.push(self.typed.to_lowercase());
            }
            Some(starts)
        })
    }

    fn starts_past_wildcards(part: &str, name: &[char]) -> Option<Vec<String>> {
        if part.chars().count() != name.len() {
            return None;
        }
        let mut starts = Vec::new();
        for (i, typed) in part.chars().enumerate() {
            if typed.to_lowercase().eq(name[i].to_lowercase()) {
                continue;
            }
            if i < Self::MIN_LITERAL || !typed.is_alphanumeric() || !is_wildcard(name, i) {
                return None;
            }
            // A digit after a digit makes a longer number, so another part:
            // `LM5555N` is not an `LM555xN`.
            if typed.is_numeric() && name[i - 1].is_numeric() {
                return None;
            }
            let start: String = name[..i].iter().chain([&typed]).collect();
            starts.push(start.to_lowercase());
        }
        Some(starts)
    }
}

fn trim_separators(word: &str) -> &str {
    word.trim_matches(|c: char| !c.is_alphanumeric())
}

fn strip_suffix_ignore_case<'a>(text: &'a str, suffix: &str) -> Option<&'a str> {
    let (rest, end) = text.split_at_checked(text.len().checked_sub(suffix.len())?)?;
    end.eq_ignore_ascii_case(suffix).then_some(rest)
}

/// Whether the character at `i` is an `x` for "any character". It is a letter
/// next to another lowercase letter (`ATxmega`, `Coaxial`), and part of a count
/// between a digit or underscore and a digit (`Conn_01x02`, `SW_DIP_x08`).
fn is_wildcard(name: &[char], i: usize) -> bool {
    if name[i] != 'x' {
        return false;
    }
    let run_start = name[..i]
        .iter()
        .rposition(|&c| c != 'x')
        .map_or(0, |p| p + 1);
    let run_end = i + name[i..].iter().take_while(|&&c| c == 'x').count();
    let before = run_start.checked_sub(1).map(|p| name[p]);
    let after = name.get(run_end).copied();

    let in_word = [before, after]
        .into_iter()
        .flatten()
        .any(char::is_lowercase);
    let in_count = run_end - run_start == 1
        && before.is_some_and(|c| c.is_ascii_digit() || c == '_')
        && after.is_some_and(|c| c.is_ascii_digit());
    !in_word && !in_count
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

/// The most `*` prefixes in a query written in FTS5 syntax. It is lower than
/// [`MAX_PREFIX_TERMS`] because these can be a single letter.
const MAX_FTS5_PREFIXES: usize = 4;

/// The most terms in a query written in FTS5 syntax, not counting operators.
/// The names in a column filter and the distance in a `NEAR` count.
const MAX_FTS5_TERMS: usize = 16;

/// Whether an FTS5 expression would hold the catalog for too long. FTS5 reads
/// every row of every term, even of one repeated, and a prefix has the most.
fn is_too_broad(expr: &str) -> rusqlite::Result<bool> {
    // Every other piece is inside a string, where a `*` or `AND` is only text.
    let syntax = || expr.split('"').step_by(2);
    let prefixes = syntax().flat_map(|text| text.matches('*')).count();
    let operators: usize = syntax().map(count_operators).sum();
    Ok(prefixes > MAX_FTS5_PREFIXES || tokenize(expr)?.len() - operators > MAX_FTS5_TERMS)
}

/// How many words of `syntax`, a piece of an FTS5 expression outside any
/// string, FTS5 reads as operators and not as terms. `OR_OR` is one word and
/// two terms, and `NEAR` is a term unless a parenthesis follows.
fn count_operators(syntax: &str) -> usize {
    let mut operators = 0;
    let mut rest = syntax;
    while !rest.is_empty() {
        let (word, after) = rest.split_at(rest.find(ends_bareword).unwrap_or(rest.len()));
        let opens_group = || after.trim_start_matches(is_fts5_space).starts_with('(');
        if is_operator(word) && (word != "NEAR" || opens_group()) {
            operators += 1;
        }
        rest = after.strip_prefix(ends_bareword).unwrap_or(after);
    }
    operators
}

/// The columns of `symbol_fts`, the only names FTS5 accepts in a column filter.
const FTS_COLUMNS: [&str; 4] = ["name", "description", "keywords", "fp_filters"];

/// The FTS5 expression for a query written in FTS5 syntax, or `None` for plain
/// text.
fn fts5_query(query: &str) -> Option<String> {
    if has_fts5_syntax(query) {
        return Some(query.to_string());
    }
    let mut words = query.split(is_fts5_space);
    words
        .any(|word| word.starts_with('^'))
        .then(|| initial_token_query(query))
}

/// True when `query` is written in FTS5 syntax: it has a quote, a parenthesis,
/// a brace, a `*`, a column filter, or `AND`/`OR`/`NOT`/`NEAR` as a word of its
/// own (FTS5 operators are upper case). `AND-gate` and `NOT_gate` are plain
/// text.
fn has_fts5_syntax(query: &str) -> bool {
    query.contains(['"', '(', ')', '{', '*'])
        || has_column_filter(query)
        || query.split(is_fts5_space).any(is_operator)
}

fn is_operator(word: &str) -> bool {
    matches!(word, "AND" | "OR" | "NOT" | "NEAR")
}

/// A query whose only FTS5 syntax is `^` in front of a word, which matches at
/// the start of a column. Underscores separate its terms and row/column counts
/// match both forms, as in plain text, but its other punctuation is FTS5's.
fn initial_token_query(query: &str) -> String {
    let words = || {
        query
            .split(|c: char| c == '_' || c.is_whitespace())
            .filter(|word| !word.is_empty())
    };
    if words().any(is_operator) {
        return query.to_string(); // `AND_gate`, which is not an operator yet
    }
    words()
        .map(|word| match padded_row_col(word) {
            Some(padded) if padded != word => format!("({word} OR {padded})"),
            _ => word.to_string(),
        })
        .collect::<Vec<_>>()
        .join(" AND ")
}

/// True for a column filter: a colon after a column of the index, or a word
/// that excludes one (`-name`), which FTS5 rejects unless a colon follows. A
/// `{...}` column list is caught by its brace.
///
/// Any other colon or hyphen is punctuation, as in a `1:4` ratio or a
/// `Device:R` symbol id, which FTS5 would reject as an unknown column.
fn has_column_filter(query: &str) -> bool {
    let is_column = |word: &str| FTS_COLUMNS.iter().any(|c| c.eq_ignore_ascii_case(word));
    let after_column = query.match_indices(':').any(|(colon, _)| {
        let before = query[..colon].trim_end_matches(is_fts5_space);
        is_column(before.rsplit(ends_bareword).next().unwrap_or_default())
    });
    let excludes_column = query
        .split(is_fts5_space)
        .filter_map(|word| word.strip_prefix('-'))
        .any(|word| is_column(word.split(ends_bareword).next().unwrap_or_default()));
    after_column || excludes_column
}

fn is_fts5_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r')
}

/// Whether `c` cannot be part of an unquoted FTS5 word. The control character
/// is one FTS5 allows there.
fn ends_bareword(c: char) -> bool {
    c.is_ascii() && !c.is_ascii_alphanumeric() && !matches!(c, '_' | '\x1a')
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
    use super::{
        count_operators, fts5_query, is_wildcard, match_all, padded_row_col, tokenize,
        MAX_PREFIX_TERMS, TOKENIZER,
    };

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
            "{name} resistor",
            "-name resistor",
            "resistor -Name",
        ] {
            assert_eq!(fts5_query(q).as_deref(), Some(q));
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
            "low-name",
            "-name_tag",
            "-40C",
            "10^6",
        ] {
            assert_eq!(fts5_query(q), None, "{q:?} is plain text");
        }
    }

    /// `^` queries keep the rewriting they had before plain text was split at
    /// punctuation: an underscore separates terms, a count matches both forms.
    #[test]
    fn initial_token_queries_split_only_at_underscores() {
        for (query, expr) in [
            ("^NE555P", "^NE555P"),
            ("^conn_1x02", "^conn AND (1x02 OR 01x02)"),
            ("timer ^USB-C", "timer AND ^USB-C"),
            ("^AND_gate", "^AND AND gate"),
            ("^quad AND_gate", "^quad AND_gate"),
        ] {
            assert_eq!(fts5_query(query).as_deref(), Some(expr));
        }
    }

    #[test]
    fn only_whole_words_are_operators() {
        for (syntax, operators) in [
            ("a AND b OR(c)NOT d", 3),
            ("NEAR(a b) NEAR \t(c d)", 2),
            ("a NEAR b NEAR", 0),
            ("AND_AND _OR OR\u{5b0} ANDⒶ NOT\x1aNOT", 0),
            ("and Or near(a)", 0),
            ("", 0),
        ] {
            assert_eq!(count_operators(syntax), operators, "{syntax:?}");
        }
    }

    // --- plain queries: terms and the FTS5 expression built from them ---

    fn terms(query: &str) -> Vec<String> {
        tokenize(query).unwrap()
    }

    #[test]
    fn terms_are_the_index_tokenizers() {
        assert!(crate::SCHEMA_SQL.contains(&format!("tokenize='{TOKENIZER}'")));
        assert_eq!(terms("USB-C"), ["usb", "c"]);
        assert_eq!(
            terms("Pin_Header 3.3V,1/4W"),
            ["pin", "header", "3", "3v", "1", "4w"]
        );
        assert_eq!(
            terms("Re\u{301}sistance 10µF Ⓐ"),
            ["resistance", "10\u{3bc}f"]
        );
        assert!(terms(" _-./\u{301}\0Ⓐ\u{378}").is_empty());
    }

    #[test]
    fn row_col_terms_match_both_forms() {
        assert_eq!(
            match_all(&terms("header 2x5 jumper Header"), false),
            r#""header" "jumper" AND ("2x5" OR "02x05")"#
        );
        assert_eq!(match_all(&terms("01x02"), false), r#""01x02""#);
    }

    #[test]
    fn prefixes_only_terms_of_three_characters_or_more() {
        assert_eq!(
            match_all(&terms("USB C co 1x4"), true),
            r#""usb"* "c" "co" AND ("1x4"* OR "01x04"*)"#
        );
    }

    /// The cost of a query grows with its prefixes, so spellings the tokenizer
    /// folds together count once, and there is a limit however long it is.
    #[test]
    fn long_queries_expand_few_prefixes() {
        assert_eq!(match_all(&terms("con cön CÔN cõn"), true), r#""con"*"#);
        assert_eq!(match_all(&terms("co cö Cô cõ"), true), r#""co""#);
        let many = ('a'..='z').map(|c| format!("ab{c}")).collect::<Vec<_>>();
        let expr = match_all(&terms(&many.join(" ")), true);
        assert_eq!(expr.matches('*').count(), MAX_PREFIX_TERMS);
        assert_eq!(expr.matches("\"ab").count(), 26, "{expr}");
    }

    #[test]
    fn a_wildcard_is_not_a_letter_or_a_count() {
        let wildcards = |name: &str| -> String {
            let chars: Vec<char> = name.chars().collect();
            (0..chars.len())
                .map(|i| {
                    if is_wildcard(&chars, i) {
                        '?'
                    } else {
                        chars[i]
                    }
                })
                .collect()
        };
        for (name, expected) in [
            ("STM32F103C8Tx", "STM32F103C8T?"),
            ("MAX38908xTD", "MAX38908?TD"),
            ("PIC16F19195-x5LX", "PIC16F19195-?5LX"),
            ("AT89x51xxA", "AT89x51??A"),
            ("Conn_01x02", "Conn_01x02"),
            ("SW_DIP_x08", "SW_DIP_x08"),
            ("ATxmega128A1-A", "ATxmega128A1-A"),
            ("Conn_Coaxial", "Conn_Coaxial"),
        ] {
            assert_eq!(wildcards(name), expected);
        }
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
        preferred: true,
    })
}

/// Sets [`SymbolRef::preferred`]: false when a library from an earlier source
/// (`source.id` is priority order) has a symbol of the same name, ignoring
/// ASCII case. An artifact without sources has no order, so every row stays
/// preferred.
fn mark_preferred(conn: &Connection, rows: &mut [SymbolRef]) -> rusqlite::Result<()> {
    if rows.is_empty() || !crate::db::has_sources(conn)? {
        return Ok(());
    }
    const OUTRANKED: &str = "lower(s.name) = lower(:name) \
         AND l.source_id < (SELECT source_id FROM lib WHERE name = :lib))";
    for row in rows.iter_mut() {
        let terms = tokenize(&row.name)?;
        let outranked: bool = if terms.is_empty() || terms.len() > MAX_NAME_TERMS {
            // The index can't find such a name, so look at every symbol.
            conn.prepare_cached(&format!(
                "SELECT EXISTS(SELECT 1 FROM symbol s JOIN lib l ON l.id = s.lib_id \
                 WHERE {OUTRANKED}"
            ))?
            .query_row(
                rusqlite::named_params! { ":name": row.name, ":lib": row.lib },
                |r| r.get(0),
            )?
        } else {
            conn.prepare_cached(&format!(
                "SELECT EXISTS(SELECT 1 FROM symbol_fts JOIN symbol s ON s.id = symbol_fts.rowid \
                 JOIN lib l ON l.id = s.lib_id WHERE symbol_fts MATCH :phrase AND {OUTRANKED}"
            ))?
            .query_row(
                rusqlite::named_params! {
                    ":phrase": format!("name : {}", quote(&terms.join(" "))),
                    ":name": row.name,
                    ":lib": row.lib,
                },
                |r| r.get(0),
            )?
        };
        row.preferred = !outranked;
    }
    Ok(())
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

/// Reads up to `limit` rows, keeping those whose library and name pass `keep`.
fn select(
    conn: &Connection,
    rows: Rows<'_>,
    filters: &Filters<'_>,
    limit: i64,
    keep: impl Fn(&str, &str) -> bool,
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
        if keep(row.get_ref(0)?.as_str()?, row.get_ref(1)?.as_str()?) {
            refs.push(row_to_ref(row)?);
        }
    }
    mark_preferred(conn, &mut refs)?;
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
