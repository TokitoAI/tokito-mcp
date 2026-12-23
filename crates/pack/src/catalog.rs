//! Combine the parsed sources into one catalog and check it.

use std::collections::{BTreeMap, HashMap, HashSet};

use tokito_symbols::MAX_EXTENDS_DEPTH;

use crate::{ingest::Ingested, kicad::ParsedSymbol, sources::SourceSpec};

/// Symbols are paired with the index of their source.
pub struct Catalog {
    /// Searchable symbols, in source order, then by library and name.
    pub live: Vec<(usize, Ingested)>,
    pub retired: Vec<(usize, Retired)>,
    pub findings: Findings,
}

/// A symbol only an old pin has. It carries its own root because the current
/// pin may have changed or dropped the symbol it extends.
pub struct Retired {
    pub item: Ingested,
    /// `None` when the symbol is itself a root.
    pub root: Option<ParsedSymbol>,
}

impl Retired {
    pub fn root(&self) -> &ParsedSymbol {
        self.root.as_ref().unwrap_or(&self.item.symbol)
    }
}

/// Problems a reviewer must see. Everything but `pinless` fails the build.
#[derive(Default)]
pub struct Findings {
    pub library_collisions: Vec<String>,
    pub duplicate_ids: Vec<String>,
    pub dangling_extends: Vec<String>,
    /// Symbols without pins that are not power symbols, graphics, or kept off
    /// the board or the BOM.
    pub pinless: Vec<String>,
}

impl Findings {
    pub fn is_fatal(&self) -> bool {
        !(self.library_collisions.is_empty()
            && self.duplicate_ids.is_empty()
            && self.dangling_extends.is_empty())
    }
}

type Id = (String, String);

/// `parsed` holds one list of symbols per entry of `sources`.
pub fn assemble(sources: &[SourceSpec], parsed: Vec<Vec<Ingested>>) -> Catalog {
    let mut findings = Findings::default();
    let mut live = Vec::new();
    let mut retired = Vec::new();
    let mut taken: HashSet<Id> = HashSet::new();
    let mut lib_owner: BTreeMap<String, usize> = BTreeMap::new();
    let (retired_sources, live_sources): (Vec<_>, Vec<_>) = parsed
        .into_iter()
        .enumerate()
        .partition(|(source, _)| sources[*source].retired);

    for (source, mut items) in live_sources {
        items.sort_by(|a, b| (&a.lib, &a.symbol.name).cmp(&(&b.lib, &b.symbol.name)));
        let libs: HashSet<&String> = items.iter().map(|item| &item.lib).collect();
        for lib in libs {
            if let Some(owner) = lib_owner.insert(lib.clone(), source) {
                findings.library_collisions.push(format!(
                    "{lib}: {} and {}",
                    sources[owner].id, sources[source].id
                ));
            }
        }
        let by_id = index(&items);
        for item in &items {
            check(item, &by_id, &mut taken, &mut findings);
        }
        live.extend(items.into_iter().map(|item| (source, item)));
    }

    for (source, mut items) in retired_sources {
        items.sort_by(|a, b| (&a.lib, &a.symbol.name).cmp(&(&b.lib, &b.symbol.name)));
        let by_id = index(&items);
        let earlier = taken.clone();
        let mut roots = HashMap::new();
        for item in &items {
            let id = id(item);
            if !earlier.contains(&id) {
                if let Some(root) = check(item, &by_id, &mut taken, &mut findings) {
                    let root = item.symbol.extends.is_some().then(|| root.clone());
                    roots.insert(id, root);
                }
            }
        }
        retired.extend(items.into_iter().filter_map(|item| {
            let root = roots.remove(&id(&item))?;
            Some((source, Retired { item, root }))
        }));
    }
    findings.library_collisions.sort();
    Catalog {
        live,
        retired,
        findings,
    }
}

fn id(item: &Ingested) -> Id {
    (item.lib.clone(), item.symbol.name.clone())
}

fn index(items: &[Ingested]) -> HashMap<(&str, &str), &ParsedSymbol> {
    items
        .iter()
        .map(|item| ((item.lib.as_str(), item.symbol.name.as_str()), &item.symbol))
        .collect()
}

/// Record what is wrong with one symbol, and return the root of its `extends`
/// chain when it has one.
fn check<'a>(
    item: &'a Ingested,
    by_id: &HashMap<(&str, &str), &'a ParsedSymbol>,
    taken: &mut HashSet<Id>,
    findings: &mut Findings,
) -> Option<&'a ParsedSymbol> {
    let label = format!("{}:{}", item.lib, item.symbol.name);
    if !taken.insert(id(item)) {
        findings.duplicate_ids.push(label.clone());
    }
    let mut root = &item.symbol;
    let mut depth = 1;
    while let Some(parent) = &root.extends {
        depth += 1;
        match by_id.get(&(item.lib.as_str(), parent.as_str())) {
            Some(found) if depth <= MAX_EXTENDS_DEPTH => root = found,
            Some(_) => {
                findings
                    .dangling_extends
                    .push(format!("{label} -> {parent} (chain too deep)"));
                return None;
            }
            None => {
                findings
                    .dangling_extends
                    .push(format!("{label} -> {parent}"));
                return None;
            }
        }
    }
    if root.pins.is_empty() && !needs_no_pins(root) {
        findings.pinless.push(label);
    }
    Some(root)
}

fn needs_no_pins(symbol: &ParsedSymbol) -> bool {
    let virtual_part = symbol
        .properties
        .get("Reference")
        .is_some_and(|p| p.value.starts_with('#'));
    virtual_part || symbol.is_power || !symbol.flags.in_bom || !symbol.flags.on_board
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{kicad, sexpr};

    fn source(id: &str, retired: bool) -> SourceSpec {
        SourceSpec {
            id: id.into(),
            repository: "https://example.invalid/r".into(),
            commit: "a".repeat(40),
            license: "CC-BY-4.0".into(),
            license_exception: None,
            attribution: "A".into(),
            symbols: String::new(),
            strip_library_prefix: false,
            retired,
        }
    }

    fn items(lib: &str, symbols: &str) -> Vec<Ingested> {
        let tree = sexpr::parse(&format!("(kicad_symbol_lib {symbols})")).unwrap();
        kicad::extract_lib(&tree)
            .unwrap()
            .into_iter()
            .map(|symbol| Ingested {
                lib: lib.into(),
                symbol,
            })
            .collect()
    }

    fn part(name: &str, pins: usize) -> String {
        let pins: String = (1..=pins)
            .map(|n| {
                format!(r#"(pin passive line (at 0 0 0) (length 1) (name "") (number "{n}"))"#)
            })
            .collect();
        format!(
            r#"(symbol "{name}" (in_bom yes) (on_board yes) (property "Reference" "U") (symbol "{name}_1_1" {pins}))"#
        )
    }

    #[test]
    fn retired_source_adds_only_missing_ids_with_their_old_root() {
        let new = items("Amp", &part("ROOT", 3));
        let old = items(
            "Amp",
            &format!(r#"{} (symbol "GONE" (extends "ROOT"))"#, part("ROOT", 5)),
        );
        let catalog = assemble(&[source("new", false), source("old", true)], vec![new, old]);
        assert!(!catalog.findings.is_fatal());
        assert_eq!(catalog.live.len(), 1);
        let [(1, gone)] = catalog.retired.as_slice() else {
            panic!("only GONE is missing from the new pin");
        };
        assert_eq!(gone.item.symbol.name, "GONE");
        assert_eq!(gone.root().pins.len(), 5, "geometry of the old pin");
    }

    #[test]
    fn reports_collisions_duplicates_dangling_and_pinless() {
        let sources = [source("a", false), source("b", false)];
        let first = items(
            "Lib",
            &format!(
                r##"{x} {x} {empty} (symbol "ORPHAN" (extends "NONE")) (symbol "LOOP" (extends "LOOP"))
                (symbol "PWR" (power) (in_bom yes) (on_board yes))
                (symbol "LOGO" (in_bom no) (on_board yes))
                (symbol "FLAG" (in_bom yes) (on_board yes) (property "Reference" "#FLG"))"##,
                x = part("X", 1),
                empty = part("EMPTY", 0),
            ),
        );
        let catalog = assemble(&sources, vec![first, items("Lib", &part("Y", 1))]);
        let f = catalog.findings;
        assert!(f.is_fatal());
        assert_eq!(f.library_collisions, ["Lib: a and b"]);
        assert_eq!(f.duplicate_ids, ["Lib:X"]);
        assert_eq!(
            f.dangling_extends,
            ["Lib:LOOP -> LOOP (chain too deep)", "Lib:ORPHAN -> NONE"]
        );
        assert_eq!(f.pinless, ["Lib:EMPTY"]);
    }
}
