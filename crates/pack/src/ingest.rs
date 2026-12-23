//! Read the symbol libraries of one pinned source and parse them in parallel.

use std::path::Path;

use anyhow::{bail, Context};
use rayon::prelude::*;

use crate::{
    git_source, kicad,
    sexpr::{self, Sexpr},
    sources::SourceSpec,
};

/// The largest library today is 7 MB.
const MAX_LIBRARY_BYTES: usize = 64 * 1024 * 1024;

/// One parsed symbol with its library name.
#[derive(Debug)]
pub struct Ingested {
    pub lib: String,
    pub symbol: kicad::ParsedSymbol,
}

/// Every symbol committed under `spec.symbols` at the pinned commit. A file
/// that does not parse fails the source: a skipped file is a lost symbol id.
pub fn ingest_source(spec: &SourceSpec, root: &Path) -> anyhow::Result<Vec<Ingested>> {
    let mut libs = Vec::new();
    let mut entries = Vec::new();
    for entry in git_source::list(root, &spec.commit)? {
        let Some(inside) = path_inside(&entry.path, &spec.symbols) else {
            continue;
        };
        if !entry.is_regular() {
            bail!("not a regular committed file: {}", entry.path);
        }
        if let Some(lib) = library_of(inside)? {
            libs.push(lib.to_owned());
            entries.push(entry);
        }
    }
    let mut files = Vec::with_capacity(entries.len());
    git_source::read(root, &entries, MAX_LIBRARY_BYTES, |_, bytes| {
        files.push(bytes);
        Ok(())
    })?;

    let parsed: Vec<anyhow::Result<Vec<Ingested>>> = (libs, &entries, files)
        .into_par_iter()
        .map(|(lib, entry, bytes)| {
            parse_library(&lib, bytes, spec.strip_library_prefix)
                .with_context(|| entry.path.clone())
        })
        .collect();
    let mut symbols = Vec::new();
    let mut errors = Vec::new();
    for result in parsed {
        match result {
            Ok(found) => symbols.extend(found),
            Err(error) => errors.push(format!("{error:#}")),
        }
    }
    if !errors.is_empty() {
        bail!(
            "{} unreadable symbol files:\n{}",
            errors.len(),
            errors.join("\n")
        );
    }
    if symbols.is_empty() {
        bail!("no KiCad symbols under {:?}", spec.symbols);
    }
    Ok(symbols)
}

fn parse_library(lib: &str, bytes: Vec<u8>, strip_prefix: bool) -> anyhow::Result<Vec<Ingested>> {
    let mut tree = sexpr::parse(&String::from_utf8(bytes)?)?;
    if strip_prefix {
        strip_library_prefix(&mut tree, &format!("{lib}:"));
    }
    let symbols = kicad::extract_lib(&tree)?;
    for symbol in &symbols {
        for name in std::iter::once(&symbol.name).chain(&symbol.extends) {
            check_name(name)?;
        }
    }
    Ok(symbols
        .into_iter()
        .map(|symbol| Ingested {
            lib: lib.to_owned(),
            symbol,
        })
        .collect())
}

/// Rename top-level `(symbol "Lib:Name" ...)` to `Name`. This happens before
/// extraction because units are matched against the parent's name, and nested
/// `Name_1_1` blocks never carry the prefix.
fn strip_library_prefix(tree: &mut Sexpr, prefix: &str) {
    let Sexpr::List(items) = tree else { return };
    for item in items {
        let Sexpr::List(symbol) = item else { continue };
        if let [Sexpr::Atom(head), Sexpr::Str(name), ..] = symbol.as_mut_slice() {
            if head == "symbol" {
                if let Some(bare) = name.strip_prefix(prefix) {
                    *name = bare.to_owned();
                }
            }
        }
    }
}

/// Refuse names that cannot be asked for or that forge `build.log` lines. Only
/// ASCII controls: a name whose UTF-8 was misread, such as `π120U30`, holds U+0080.
fn check_name(name: &str) -> anyhow::Result<()> {
    if name.is_empty() || name.contains(|c: char| c.is_ascii_control()) {
        bail!("invalid name {name:?}");
    }
    Ok(())
}

fn path_inside<'a>(path: &'a str, dir: &str) -> Option<&'a str> {
    if dir.is_empty() {
        return Some(path);
    }
    path.strip_prefix(dir)?.strip_prefix('/')
}

/// The library a file under the symbols directory belongs to, for both layouts:
/// `Device.kicad_symdir/R.kicad_sym` and `Device.kicad_sym` → `Device`.
/// `None` for files that are not symbol libraries of this source.
fn library_of(path: &str) -> anyhow::Result<Option<&str>> {
    let Some(stem) = path.strip_suffix(".kicad_sym") else {
        return Ok(None);
    };
    let lib = match stem.split_once('/') {
        None => Some(stem),
        Some((lib, name)) if !name.contains('/') => lib.strip_suffix(".kicad_symdir"),
        Some(_) => None,
    }
    .with_context(|| format!("symbol file outside a library: {path}"))?;
    check_name(lib)?;
    // `Library:Name` splits at the first colon, and `generated:` libraries are
    // not packed ones.
    if lib.contains(':') {
        bail!("invalid library name {lib:?}");
    }
    Ok(Some(lib))
}

#[cfg(test)]
mod tests {
    use super::{library_of, parse_library, path_inside};

    #[test]
    fn both_layouts_name_their_library() {
        let lib = |path, dir| path_inside(path, dir).and_then(|p| library_of(p).unwrap());
        assert_eq!(lib("Device.kicad_symdir/R.kicad_sym", ""), Some("Device"));
        assert_eq!(
            lib("symbols/Triac_AKL.kicad_sym", "symbols"),
            Some("Triac_AKL")
        );
        assert_eq!(lib("other/Triac_AKL.kicad_sym", "symbols"), None);
        assert_eq!(lib("symbols/README.md", "symbols"), None);
        assert!(library_of("nested/X.kicad_sym").is_err());
        assert!(library_of("a/b.kicad_symdir/X.kicad_sym").is_err());
    }

    #[test]
    fn refuses_names_that_cannot_be_asked_for() {
        for lib in ["", "a:b", "generated:ti", "a\tb", "a\nb"] {
            for path in [
                format!("{lib}.kicad_sym"),
                format!("{lib}.kicad_symdir/X.kicad_sym"),
            ] {
                assert!(library_of(&path).is_err(), "{path:?}");
            }
        }
        let parse = |symbol: &str| {
            let text = format!("(kicad_symbol_lib {symbol})");
            parse_library("Lib", text.into_bytes(), true)
        };
        for symbol in [
            r#"(symbol "")"#,
            r#"(symbol "Lib:")"#,
            r#"(symbol "A\nDuplicate ids: 0")"#,
            r#"(symbol "A" (extends "B\nC"))"#,
        ] {
            assert!(parse(symbol).is_err(), "{symbol}");
        }
        for name in ["A:B", "74LS00 (DIP)", "a/b", "{slash}", "π120U30", "~{RST}"] {
            assert!(parse(&format!(r#"(symbol "{name}")"#)).is_ok(), "{name}");
        }
    }

    #[test]
    fn prefix_is_stripped_only_by_rule_and_only_for_the_own_library() {
        let source = r#"(kicad_symbol_lib
          (symbol "Lib:ROOT" (symbol "ROOT_2_1"
            (pin passive line (at 0 0 0) (length 1) (name "A") (number "1"))))
          (symbol "Lib:CHILD" (extends "ROOT"))
          (symbol "MCP65R41T-1202E/CHY:X"))"#;
        let parse = |strip| parse_library("Lib", source.as_bytes().to_vec(), strip).unwrap();
        let names =
            |strip| -> Vec<String> { parse(strip).into_iter().map(|i| i.symbol.name).collect() };
        assert_eq!(names(true), ["ROOT", "CHILD", "MCP65R41T-1202E/CHY:X"]);
        assert_eq!(names(false)[0], "Lib:ROOT");
        // The unit number comes from the nested name, so it needs the bare parent.
        assert_eq!(parse(true)[0].symbol.pins[0].unit, 2);
    }
}
