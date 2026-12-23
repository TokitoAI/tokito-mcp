//! Minimal S-expression parser for `.kicad_sym` files.
//!
//! Atoms are barewords, `Str`s are double-quoted (with `\"` and `\\` escapes),
//! lists are paren-delimited. Whitespace (including newlines) separates tokens.
//! Comments aren't used in the KiCad library — none seen across 22,756 files,
//! so we don't bother parsing them.

#[derive(Debug, Clone)]
pub enum Sexpr {
    Atom(String),
    Str(String),
    List(Vec<Sexpr>),
}

#[derive(Debug, thiserror::Error)]
pub enum ParseError {
    #[error("unexpected end of input")]
    Eof,
    #[error("expected '(' at byte {0}")]
    ExpectedOpen(usize),
    #[error("unbalanced ')' at byte {0}")]
    UnbalancedClose(usize),
    #[error("unterminated string starting at byte {0}")]
    UnterminatedString(usize),
    #[error("trailing garbage after root expression at byte {0}")]
    Trailing(usize),
    #[error("nesting too deep (exceeded {MAX_DEPTH}) at byte {0}")]
    TooDeep(usize),
}

/// Maximum list-nesting depth. The parser is recursive, so an attacker-supplied
/// file with N open parens would recurse N frames and overflow the stack. Real
/// `.kicad_sym` symbols nest only a handful of levels deep; 1024 is far beyond
/// any legitimate input but well under the stack-overflow threshold.
const MAX_DEPTH: u32 = 1024;

pub fn parse(src: &str) -> Result<Sexpr, ParseError> {
    let mut cur = 0;
    skip_ws(src.as_bytes(), &mut cur);
    let root = parse_one(src.as_bytes(), &mut cur, 0)?;
    skip_ws(src.as_bytes(), &mut cur);
    if cur != src.len() {
        return Err(ParseError::Trailing(cur));
    }
    Ok(root)
}

fn parse_one(b: &[u8], cur: &mut usize, depth: u32) -> Result<Sexpr, ParseError> {
    if depth > MAX_DEPTH {
        return Err(ParseError::TooDeep(*cur));
    }
    if *cur >= b.len() {
        return Err(ParseError::Eof);
    }
    match b[*cur] {
        b'(' => parse_list(b, cur, depth),
        b'"' => parse_str(b, cur).map(Sexpr::Str),
        b')' => Err(ParseError::UnbalancedClose(*cur)),
        _ => Ok(Sexpr::Atom(parse_atom(b, cur))),
    }
}

fn parse_list(b: &[u8], cur: &mut usize, depth: u32) -> Result<Sexpr, ParseError> {
    if *cur >= b.len() || b[*cur] != b'(' {
        return Err(ParseError::ExpectedOpen(*cur));
    }
    *cur += 1;
    let mut items = Vec::new();
    loop {
        skip_ws(b, cur);
        if *cur >= b.len() {
            return Err(ParseError::Eof);
        }
        if b[*cur] == b')' {
            *cur += 1;
            return Ok(Sexpr::List(items));
        }
        // Each nested list is one level deeper; `parse_one` rejects past MAX_DEPTH.
        items.push(parse_one(b, cur, depth + 1)?);
    }
}

fn parse_str(b: &[u8], cur: &mut usize) -> Result<String, ParseError> {
    let start = *cur;
    debug_assert_eq!(b[*cur], b'"');
    *cur += 1;
    let mut out = Vec::new();
    while *cur < b.len() {
        match b[*cur] {
            b'\\' => {
                let Some(&esc) = b.get(*cur + 1) else {
                    return Err(ParseError::UnterminatedString(start));
                };
                // KiCad escapes: \\ \" \n \r \t. Anything else passes through.
                out.push(match esc {
                    b'n' => b'\n',
                    b'r' => b'\r',
                    b't' => b'\t',
                    other => other,
                });
                *cur += 2;
            }
            b'"' => {
                *cur += 1;
                // The input is a `&str`, and only ASCII bytes are dropped or swapped.
                return Ok(String::from_utf8(out).expect("escapes preserve UTF-8"));
            }
            c => {
                out.push(c);
                *cur += 1;
            }
        }
    }
    Err(ParseError::UnterminatedString(start))
}

fn parse_atom(b: &[u8], cur: &mut usize) -> String {
    let start = *cur;
    while *cur < b.len() {
        let c = b[*cur];
        if c.is_ascii_whitespace() || c == b'(' || c == b')' {
            break;
        }
        *cur += 1;
    }
    // Atoms end only at ASCII bytes, so the slice is valid UTF-8 and nothing is replaced.
    String::from_utf8_lossy(&b[start..*cur]).into_owned()
}

fn skip_ws(b: &[u8], cur: &mut usize) {
    while *cur < b.len() && b[*cur].is_ascii_whitespace() {
        *cur += 1;
    }
}

// ---------- helpers for downstream consumers ----------

impl Sexpr {
    /// If this is a `(head ...)` list, return `Some(("head", &rest))`.
    pub fn list_head(&self) -> Option<(&str, &[Sexpr])> {
        match self {
            Sexpr::List(items) => match items.first()? {
                Sexpr::Atom(h) => Some((h.as_str(), &items[1..])),
                _ => None,
            },
            _ => None,
        }
    }

    /// Atom-only accessor (rejects strings). Kept for symmetry with `as_str_node`.
    #[allow(dead_code)]
    pub fn as_atom(&self) -> Option<&str> {
        match self {
            Sexpr::Atom(a) => Some(a),
            _ => None,
        }
    }

    /// String-only accessor (rejects atoms). Kept for symmetry with `as_atom`.
    #[allow(dead_code)]
    pub fn as_str_node(&self) -> Option<&str> {
        match self {
            Sexpr::Str(s) => Some(s),
            _ => None,
        }
    }

    /// Either an atom or a string — the format uses both interchangeably for
    /// some keywords (e.g. property names are strings, but flag values like
    /// `yes`/`no` are atoms).
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Sexpr::Atom(a) => Some(a),
            Sexpr::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_list(&self) -> Option<&[Sexpr]> {
        match self {
            Sexpr::List(items) => Some(items),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_simple_list() {
        let s = parse("(a (b c) \"hello world\")").unwrap();
        let items = s.as_list().unwrap();
        assert_eq!(items[0].as_atom(), Some("a"));
        let (h, rest) = items[1].list_head().unwrap();
        assert_eq!(h, "b");
        assert_eq!(rest[0].as_atom(), Some("c"));
        assert_eq!(items[2].as_str_node(), Some("hello world"));
    }

    #[test]
    fn escapes_in_strings() {
        let s = parse(r#"(p "with \"quotes\" and \\slash")"#).unwrap();
        let v = s.as_list().unwrap()[1].as_str_node().unwrap();
        assert_eq!(v, "with \"quotes\" and \\slash");
    }

    #[test]
    fn control_and_unknown_escapes_in_strings() {
        let s = parse(r#"(p "a\nb\rc\td\qe")"#).unwrap();
        let v = s.as_list().unwrap()[1].as_str_node().unwrap();
        assert_eq!(v, "a\nb\rc\tdqe");
        assert!(matches!(
            parse(r#""abc\"#),
            Err(ParseError::UnterminatedString(0))
        ));
    }

    #[test]
    fn multibyte_text_in_strings_is_preserved() {
        for text in ["nV/√Hz, ±5V, 10µA, 45°, 电阻", r"\√Hz"] {
            let s = parse(&format!("(p \"{text}\")")).unwrap();
            let v = s.as_list().unwrap()[1].as_str_node().unwrap();
            assert_eq!(v, text.trim_start_matches('\\'));
        }
    }

    #[test]
    fn fails_on_unbalanced_close() {
        assert!(parse("(a))").is_err());
    }

    #[test]
    fn fails_on_unterminated_string() {
        assert!(parse(r#"("oh no"#).is_err());
    }

    #[test]
    fn deeply_nested_input_errors_instead_of_overflowing() {
        // 10k open parens would blow the stack without the depth cap.
        let bomb = "(".repeat(10_000);
        assert!(matches!(parse(&bomb), Err(ParseError::TooDeep(_))));
    }

    #[test]
    fn nesting_within_limit_still_parses() {
        // Comfortably under MAX_DEPTH — must still parse fine.
        let n = 100;
        let src = format!("{}{}", "(".repeat(n), ")".repeat(n));
        assert!(parse(&src).is_ok());
    }
}
