//! Combine the parsed sources into one catalog and check it.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use tokito_symbols::MAX_EXTENDS_DEPTH;

use crate::{
    ingest::Ingested,
    kicad::{ParsedGraphic, ParsedGraphicKind, ParsedPin, ParsedSymbol},
    sources::SourceSpec,
};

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

/// What a reviewer must see. Collisions, duplicates and dangling extends fail
/// the build.
#[derive(Default)]
pub struct Findings {
    pub library_collisions: Vec<String>,
    pub duplicate_ids: Vec<String>,
    pub dangling_extends: Vec<String>,
    /// Symbols without pins that are not power symbols, graphics, or kept off
    /// the board or the BOM.
    pub pinless: Vec<String>,
    /// Left out: official KiCad symbols in a source under another licence.
    pub kicad_copies: Vec<String>,
    /// Packed without the alternate drawing, whose pins contradict the primary.
    pub dropped_alternates: Vec<String>,
}

impl Findings {
    pub fn is_fatal(&self) -> bool {
        !(self.library_collisions.is_empty()
            && self.duplicate_ids.is_empty()
            && self.dangling_extends.is_empty())
    }
}

type Id = (String, String);

/// `parsed` holds one list of symbols per entry of `sources`. The first source
/// and its retired pins are the official KiCad library.
pub fn assemble(sources: &[SourceSpec], parsed: Vec<Vec<Ingested>>) -> Catalog {
    let mut findings = Findings::default();
    let mut live = Vec::new();
    let mut retired = Vec::new();
    let mut taken: HashSet<Id> = HashSet::new();
    let mut lib_owner: BTreeMap<String, usize> = BTreeMap::new();
    let official: HashSet<_> = parsed
        .iter()
        .enumerate()
        .filter(|(source, _)| *source == 0 || sources[*source].retired)
        .flat_map(|(_, items)| items)
        .filter_map(|item| drawing(&item.symbol))
        .collect();
    let (retired_sources, live_sources): (Vec<_>, Vec<_>) = parsed
        .into_iter()
        .enumerate()
        .partition(|(source, _)| sources[*source].retired);

    for (source, mut items) in live_sources {
        items.sort_by(|a, b| (&a.lib, &a.symbol.name).cmp(&(&b.lib, &b.symbol.name)));
        if sources[source].license != sources[0].license {
            let copies = ids_with_root(&items, |root| {
                drawing(root).is_some_and(|drawing| official.contains(&drawing))
            });
            items.retain(|item| !copies.contains(&id(item)));
            findings.kicad_copies.extend(labels(&copies));
        }
        // Official bodies are already released and stay as they are.
        if source != 0 {
            let wrong = ids_with_root(&items, |root| !wrong_alternates(root).is_empty());
            for item in &mut items {
                drop_wrong_alternates(&mut item.symbol);
            }
            findings.dropped_alternates.extend(labels(&wrong));
        }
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

fn labels(ids: &BTreeSet<Id>) -> impl Iterator<Item = String> + '_ {
    ids.iter().map(|(lib, name)| format!("{lib}:{name}"))
}

/// The ids whose body, their own or the inherited one, satisfies `test`.
fn ids_with_root(items: &[Ingested], test: impl Fn(&ParsedSymbol) -> bool) -> BTreeSet<Id> {
    let by_id = index(items);
    items
        .iter()
        .filter(|item| root_of(item, &by_id).is_ok_and(&test))
        .map(id)
        .collect()
}

/// KiCad 6 files write an empty pin name as `~`.
fn pin_name(pin: &ParsedPin) -> &str {
    if pin.name == "~" {
        ""
    } else {
        &pin.name
    }
}

/// Pins and graphics in a form that compares equal for the same drawing.
/// `None` when there is nothing to compare.
fn drawing(symbol: &ParsedSymbol) -> Option<Vec<String>> {
    // Number 0 means every unit, or every body style. With only one of them, 0
    // and 1 draw the same.
    let one_unit = symbol.units.iter().all(|&(unit, _)| unit <= 1);
    let one_style = symbol.units.iter().all(|&(_, style)| style <= 1);
    let block = |unit, style| {
        (
            if one_unit { 1 } else { unit },
            if one_style { 1 } else { style },
        )
    };
    let pins = symbol.pins.iter().map(|pin| {
        let name = pin_name(pin).to_owned();
        let (unit, body_style) = block(pin.unit, pin.body_style);
        format!(
            "{:?}",
            ParsedPin {
                name,
                unit,
                body_style,
                ..pin.clone()
            }
        )
    });
    let visible = symbol.graphics.iter().filter(|g| !is_empty_text(g));
    let graphics = visible.map(|g| {
        let (unit, body_style) = block(g.unit, g.body_style);
        format!(
            "{:?}",
            ParsedGraphic {
                unit,
                body_style,
                ..g.clone()
            }
        )
    });
    let mut parts: Vec<_> = pins.chain(graphics).collect();
    parts.sort();
    (!parts.is_empty()).then_some(parts)
}

fn is_empty_text(graphic: &ParsedGraphic) -> bool {
    matches!(&graphic.kind, ParsedGraphicKind::Text { content, .. } if content.is_empty())
}

/// Alternate body styles whose pin numbers or names differ from the primary
/// drawing. Body style 0 belongs to every drawing.
fn wrong_alternates(symbol: &ParsedSymbol) -> BTreeSet<u8> {
    let pins = |style| -> BTreeSet<(&str, &str)> {
        let drawn = symbol.pins.iter();
        drawn
            .filter(|pin| pin.body_style == 0 || pin.body_style == style)
            .map(|pin| (pin.number.as_str(), pin_name(pin)))
            .collect()
    };
    let styles = symbol.units.iter().map(|&(_, style)| style);
    styles
        .filter(|&style| style > 1 && pins(style) != pins(1))
        .collect()
}

fn drop_wrong_alternates(symbol: &mut ParsedSymbol) {
    let wrong = wrong_alternates(symbol);
    symbol.pins.retain(|pin| !wrong.contains(&pin.body_style));
    symbol.graphics.retain(|g| !wrong.contains(&g.body_style));
    symbol.units.retain(|(_, style)| !wrong.contains(style));
}

/// The end of a symbol's `extends` chain, or what breaks the chain.
fn root_of<'a>(
    item: &'a Ingested,
    by_id: &HashMap<(&str, &str), &'a ParsedSymbol>,
) -> Result<&'a ParsedSymbol, String> {
    let mut root = &item.symbol;
    let mut depth = 1;
    while let Some(parent) = &root.extends {
        depth += 1;
        root = by_id
            .get(&(item.lib.as_str(), parent.as_str()))
            .ok_or_else(|| parent.clone())?;
        if depth > MAX_EXTENDS_DEPTH {
            return Err(format!("{parent} (chain too deep)"));
        }
    }
    Ok(root)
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
    let root = match root_of(item, by_id) {
        Ok(root) => root,
        Err(broken) => {
            findings
                .dangling_extends
                .push(format!("{label} -> {broken}"));
            return None;
        }
    };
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
            license_url: "https://example.invalid/l".into(),
            changes: "C".into(),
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

    /// A two-pin symbol with an alternate drawing, and a symbol derived from it.
    fn two_drawings(name: &str, alternate: [(&str, &str); 2]) -> String {
        let block = |style: u8, pins: [(&str, &str); 2]| {
            let pins = pins.map(|(number, name)| {
                format!(r#"(pin passive line (at 0 0 0) (length 1) (name "{name}") (number "{number}"))"#)
            });
            let circle = "(circle (center 0 0) (radius 1))";
            format!(r#"(symbol "{name}_1_{style}" {circle} {})"#, pins.concat())
        };
        format!(
            r#"(symbol "{name}" {} {}) (symbol "{name}_D" (extends "{name}"))"#,
            block(1, [("1", "A"), ("2", "~")]),
            block(2, alternate),
        )
    }

    #[test]
    fn drops_an_alternate_drawing_that_contradicts_the_primary() {
        let lib = [
            two_drawings("GOOD", [("2", ""), ("1", "A")]),
            two_drawings("RENAMED", [("1", "K"), ("2", "")]),
            two_drawings("RENUMBERED", [("1", "A"), ("3", "")]),
        ]
        .concat();
        let sources = [source("official", false), source("other", false)];
        let parsed = vec![items("Official", &lib), items("Other", &lib)];
        let catalog = assemble(&sources, parsed);
        for (source, item) in &catalog.live {
            let symbol = &item.symbol;
            if symbol.extends.is_some() {
                continue;
            }
            let kept = *source == 0 || symbol.name == "GOOD";
            let drawings = if kept { 2 } else { 1 };
            assert_eq!(symbol.pins.len(), 2 * drawings, "{source} {}", symbol.name);
            assert_eq!(symbol.graphics.len(), drawings);
            assert_eq!(symbol.units.len(), drawings);
            assert_eq!(symbol.pin_count(), 2);
        }
        assert_eq!(
            catalog.findings.dropped_alternates,
            ["RENAMED", "RENAMED_D", "RENUMBERED", "RENUMBERED_D"].map(|n| format!("Other:{n}"))
        );
    }

    #[test]
    fn drops_kicad_copies_from_sources_under_another_licence() {
        let lib = |mine: usize| {
            format!(
                r#"{} {} (symbol "COPY_D" (extends "COPY")) (symbol "EMPTY")"#,
                part("COPY", 3),
                part("OWN", mine)
            )
        };
        let mut other = source("other", false);
        other.license = "CC-BY-SA-4.0".into();
        let sources = [
            source("official", false),
            source("old", true),
            source("same-licence", false),
            other,
        ];
        let parsed = vec![
            items("Official", r#"(symbol "EMPTY")"#),
            items("Official", &part("X", 3)),
            items("Same", &lib(4)),
            items("Other", &lib(5).replace("(name \"\")", "(name \"~\")")),
        ];
        let catalog = assemble(&sources, parsed);
        assert!(!catalog.findings.is_fatal());
        let live: Vec<_> = catalog
            .live
            .iter()
            .map(|(_, item)| format!("{}:{}", item.lib, item.symbol.name))
            .collect();
        assert_eq!(
            live,
            [
                "Official:EMPTY",
                "Same:COPY",
                "Same:COPY_D",
                "Same:EMPTY",
                "Same:OWN",
                "Other:EMPTY",
                "Other:OWN"
            ]
        );
        let copies = &catalog.findings.kicad_copies;
        assert_eq!(copies, &["Other:COPY", "Other:COPY_D"]);
    }

    #[test]
    fn a_copy_stored_in_other_blocks_or_with_empty_text_is_still_a_copy() {
        const BOX: &str = "(rectangle (start 0 0) (end 5 5))";
        const PIN: &str = r#"(pin passive line (at 0 0 0) (length 1) (name "A") (number "1"))"#;
        let symbol = |name: &str, blocks: &[(&str, &str)]| {
            let blocks = blocks.iter();
            let blocks: String = blocks
                .map(|(block, body)| format!(r#"(symbol "{name}_{block}" {body})"#))
                .collect();
            format!(r#"(symbol "{name}" {blocks})"#)
        };
        let both = format!("{BOX} {PIN}");
        let official = [
            symbol("ONE", &[("0_1", BOX), ("1_1", PIN)]),
            symbol("TWO_UNITS", &[("0_1", BOX), ("1_1", PIN), ("2_1", PIN)]),
            symbol("TWO_STYLES", &[("1_0", BOX), ("1_1", PIN), ("1_2", PIN)]),
        ]
        .concat();
        let empty_text = format!(r#"{both} (text "" (at 0 0 0))"#);
        let real_text = format!(r#"{both} (text "+" (at 0 0 0))"#);
        let other_lib = [
            symbol("COPY_BOX_IN_1", &[("1_1", &both)]),
            symbol("COPY_EMPTY_TEXT", &[("1_1", &empty_text)]),
            symbol("COPY_PIN_IN_0", &[("0_1", &both)]),
            symbol("COPY_STYLE_0", &[("1_0", &both)]),
            symbol("TEXT", &[("1_1", &real_text)]),
            symbol("BOX_IN_1_OF_2_UNITS", &[("1_1", &both), ("2_1", PIN)]),
            symbol("BOX_IN_1_OF_2_STYLES", &[("1_1", &both), ("1_2", PIN)]),
        ]
        .concat();
        let mut other = source("other", false);
        other.license = "CC-BY-SA-4.0".into();
        let sources = [source("official", false), other];
        let parsed = vec![items("Official", &official), items("Other", &other_lib)];
        assert_eq!(
            assemble(&sources, parsed).findings.kicad_copies,
            ["BOX_IN_1", "EMPTY_TEXT", "PIN_IN_0", "STYLE_0"].map(|n| format!("Other:COPY_{n}"))
        );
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
