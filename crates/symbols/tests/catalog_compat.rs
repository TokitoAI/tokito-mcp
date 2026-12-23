//! Compare two built catalogs: no `lib:name` may stop resolving.
//!
//! ```sh
//! OLD_CATALOG=released.sqlite NEW_CATALOG=ci-out/symbols.sqlite \
//!   cargo test -p tokito-symbols --test catalog_compat -- --ignored --nocapture
//! ```

use std::path::PathBuf;

use tokito_symbols::{
    db,
    resolver::Resolver,
    search::{search, SearchOpts},
};

#[test]
#[ignore = "needs OLD_CATALOG and NEW_CATALOG"]
fn every_released_id_still_resolves() {
    let open = |name: &str| {
        let path = PathBuf::from(std::env::var_os(name).unwrap_or_else(|| panic!("set {name}")));
        db::open_read_only(&path).unwrap()
    };
    let (old, new) = (open("OLD_CATALOG"), open("NEW_CATALOG"));
    let (old_resolver, new_resolver) = (Resolver::new(1), Resolver::new(1));
    let ids: Vec<(String, String)> = old
        .prepare("SELECT l.name, s.name FROM symbol s JOIN lib l ON l.id = s.lib_id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(!ids.is_empty());

    let (mut lost, mut emptied, mut leaked) = (Vec::new(), Vec::new(), Vec::new());
    let (mut retired, mut pins_changed, mut ungarbled) = (0, 0, 0);
    for (lib, name) in &ids {
        let before = old_resolver.resolve(&old, lib, name).unwrap();
        let mut found = new_resolver.resolve(&new, lib, name);
        if let (Err(_), Some(fixed)) = (&found, utf8_name(name)) {
            found = new_resolver.resolve(&new, lib, &fixed);
            ungarbled += usize::from(found.is_ok());
        }
        let Ok(after) = found else {
            lost.push(format!("{lib}:{name}"));
            continue;
        };
        if after.body.pins.is_empty() && !before.body.pins.is_empty() {
            emptied.push(format!("{lib}:{name}"));
        }
        let origin = after
            .origin
            .as_ref()
            .expect("a new catalog records origins");
        let pinout = |symbol: &tokito_symbols::model::ResolvedSymbol| {
            let mut pins: Vec<_> = symbol
                .body
                .pins
                .iter()
                .map(|p| (p.number.clone(), p.name.clone()))
                .collect();
            pins.sort();
            pins
        };
        let changed = pinout(&before) != pinout(&after);
        pins_changed += usize::from(changed);
        if origin.source.ends_with("-retired") {
            retired += 1;
            assert!(!changed, "{lib}:{name} must keep its old pins");
            let phrase = format!("name : \"{}\"", name.replace('"', "\"\""));
            let hits = search(
                &new,
                SearchOpts {
                    query: &phrase,
                    limit: 200,
                    lib_filter: Some(lib),
                },
            )
            .unwrap();
            if hits.iter().any(|hit| hit.name == *name) {
                leaked.push(format!("{lib}:{name}"));
            }
        }
    }
    println!(
        "{} released ids: {} lost, {} lost their pins, {retired} retired, \
         {} retired but searchable, {ungarbled} found under their correct UTF-8 name, \
         {pins_changed} with changed pin names or numbers",
        ids.len(),
        lost.len(),
        emptied.len(),
        leaked.len(),
    );
    assert!(lost.is_empty(), "lost: {lost:#?}");
    assert!(emptied.is_empty(), "emptied: {emptied:#?}");
    assert!(leaked.is_empty(), "searchable: {leaked:#?}");
}

/// Releases up to 0.2.3 stored each UTF-8 byte of a name as its own character.
/// Undo that, or `None` if `name` was not garbled.
fn utf8_name(name: &str) -> Option<String> {
    let bytes: Option<Vec<u8>> = name.chars().map(|c| u8::try_from(c).ok()).collect();
    String::from_utf8(bytes?).ok().filter(|fixed| fixed != name)
}
