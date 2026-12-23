//! Turn one tokito-api generated revision into the served `ResolvedSymbol`.
//!
//! tokito-api stores the canonical `.tokito_sym` text a revision was compiled
//! to. The server fetches that revision over HTTP, and this module checks it
//! and parses it with the same KiCad reader the official catalog uses:
//!
//! - the text hashes to `content_hash`, and the revision id is that hash
//!   (`gen_sha256_<hex>`), so a revision id always names the same bytes and a
//!   cache keyed by it is sound;
//! - it holds exactly one symbol whose name and pin count match the row;
//! - the denormalized row fields agree with the symbol's own properties.
//!
//! The exact text is returned as `tokito_sym`, so clients never rebuild a
//! lossy copy.

use sha2::{Digest, Sha256};
use tokito_symbols::{
    model::ResolvedSymbol,
    part_id::{normalize_manufacturer, PartId},
};

use crate::{emit, kicad, sexpr};

const MAX_SYMBOL_TEXT_BYTES: usize = 4 * 1024 * 1024;
const REVISION_PREFIX: &str = "gen_sha256_";
const GENERATED_LIB_PREFIX: &str = "generated:";

/// The fields of a tokito-api `GET /v1/generated/{revision_id}` response
/// that determine the served symbol.
#[derive(Debug, Clone, Copy)]
pub struct GeneratedRevision<'a> {
    pub revision_id: &'a str,
    pub content_hash: &'a str,
    pub manufacturer_norm: &'a str,
    pub mpn: &'a str,
    pub package: &'a str,
    pub lib: &'a str,
    pub name: &'a str,
    pub reference_prefix: &'a str,
    pub description: &'a str,
    pub keywords: &'a str,
    pub datasheet: &'a str,
    pub footprint: &'a str,
    pub pin_count: i64,
    pub symbol_text: &'a str,
}

/// Verify a generated revision and build its `ResolvedSymbol`. Any mismatch
/// is an error: a revision that fails these checks is never served.
pub fn resolve_generated_revision(r: &GeneratedRevision<'_>) -> anyhow::Result<ResolvedSymbol> {
    let id = r.revision_id;
    if r.symbol_text.is_empty() || r.symbol_text.len() > MAX_SYMBOL_TEXT_BYTES {
        anyhow::bail!(
            "revision {id} has invalid symbol text size {}",
            r.symbol_text.len()
        );
    }
    let digest = hex::encode(Sha256::digest(r.symbol_text.as_bytes()));
    if r.content_hash != format!("sha256:{digest}") {
        anyhow::bail!("revision {id} content hash mismatch");
    }
    if id != format!("{REVISION_PREFIX}{digest}") {
        anyhow::bail!("revision {id} id does not name its content hash");
    }
    let part = PartId::new(r.manufacturer_norm, r.mpn, r.package)?;
    if part.manufacturer_norm != r.manufacturer_norm
        || part.mpn != r.mpn
        || part.package != r.package
        || !r.lib.starts_with(GENERATED_LIB_PREFIX)
    {
        anyhow::bail!("revision {id} has non-canonical identity");
    }
    if !(0..=i64::from(u16::MAX)).contains(&r.pin_count) {
        anyhow::bail!("revision {id} has invalid pin count {}", r.pin_count);
    }

    let tree = sexpr::parse(r.symbol_text)?;
    let mut symbols = kicad::extract_lib(&tree)?;
    if symbols.len() != 1 {
        anyhow::bail!("revision {id} must contain exactly one symbol");
    }
    let parsed = symbols.pop().expect("length checked");
    if parsed.name != r.name || parsed.pins.len() as i64 != r.pin_count {
        anyhow::bail!("revision {id} symbol identity or pin count drift");
    }
    let property = |key: &str| {
        parsed
            .properties
            .get(key)
            .map(|p| p.value.as_str())
            .unwrap_or("")
    };
    let identities_match = property("Value") == r.name
        && property("MPN") == r.mpn
        && normalize_manufacturer(property("Manufacturer")) == r.manufacturer_norm
        && property("package") == r.package
        && property("Reference") == r.reference_prefix
        && property("Datasheet") == r.datasheet
        && property("Description") == r.description
        && property("Footprint") == r.footprint;
    if !identities_match {
        anyhow::bail!("revision {id} row fields disagree with the symbol's properties");
    }

    Ok(ResolvedSymbol {
        lib: r.lib.to_string(),
        name: r.name.to_string(),
        ref_des: r.reference_prefix.to_string(),
        description: r.description.to_string(),
        keywords: r.keywords.to_string(),
        fp_filters: property("ki_fp_filters").to_string(),
        datasheet: r.datasheet.to_string(),
        footprint: r.footprint.to_string(),
        parent: None,
        body: emit::build_body(&parsed),
        tokito_sym: Some(r.symbol_text.to_string()),
        origin: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str = r#"(tokito_symbol_lib
  (version 20251024)
  (generator "tokito_cache")
  (symbol "TPS5430DDAR"
    (property "Reference" "U" (at 0 0 0))
    (property "Value" "TPS5430DDAR" (at 0 0 0))
    (property "Datasheet" "https://example.test/ds.pdf" (at 0 0 0))
    (property "Description" "buck converter" (at 0 0 0))
    (property "Footprint" "Package_SO:PowerPAD-8" (at 0 0 0))
    (property "MPN" "TPS5430DDAR" (at 0 0 0))
    (property "Manufacturer" "Texas Instruments" (at 0 0 0))
    (property "package" "SO-PowerPAD-8" (at 0 0 0))
    (property "ki_fp_filters" "SO*PowerPAD*" (at 0 0 0))
    (symbol "TPS5430DDAR_1_1"
      (pin power_in line (at -5.08 2.54 0) (length 2.54) (name "VIN") (number "1"))
      (pin power_in line (at 0 -6.35 90) (length 2.54) (name "GND") (number "2"))))
)
"#;

    fn check(
        text: &str,
        edit: impl FnOnce(&mut GeneratedRevision<'_>),
    ) -> anyhow::Result<ResolvedSymbol> {
        let digest = hex::encode(Sha256::digest(text.as_bytes()));
        let revision_id = format!("gen_sha256_{digest}");
        let content_hash = format!("sha256:{digest}");
        let mut revision = GeneratedRevision {
            revision_id: &revision_id,
            content_hash: &content_hash,
            manufacturer_norm: "texas instruments",
            mpn: "TPS5430DDAR",
            package: "SO-PowerPAD-8",
            lib: "generated:texas-instruments",
            name: "TPS5430DDAR",
            reference_prefix: "U",
            description: "buck converter",
            keywords: "buck",
            datasheet: "https://example.test/ds.pdf",
            footprint: "Package_SO:PowerPAD-8",
            pin_count: 2,
            symbol_text: text,
        };
        edit(&mut revision);
        resolve_generated_revision(&revision)
    }

    #[test]
    fn valid_revision_resolves_with_body_and_exact_text() {
        let symbol = check(TEXT, |_| {}).unwrap();
        assert_eq!(symbol.lib, "generated:texas-instruments");
        assert_eq!(symbol.body.pins.len(), 2);
        assert_eq!(symbol.body.pins[0].name, "VIN");
        assert_eq!(symbol.fp_filters, "SO*PowerPAD*");
        assert_eq!(symbol.tokito_sym.as_deref(), Some(TEXT));
        assert!(symbol.parent.is_none());
    }

    #[test]
    fn content_hash_and_revision_id_must_name_the_text() {
        assert!(check(TEXT, |r| r.content_hash = "sha256:00").is_err());
        assert!(check(TEXT, |r| r.revision_id = "gen_sha256_other").is_err());
    }

    #[test]
    fn row_fields_must_match_the_symbol() {
        assert!(check(TEXT, |r| r.pin_count = 3).is_err());
        assert!(check(TEXT, |r| r.description = "drift").is_err());
        assert!(check(TEXT, |r| r.lib = "official:Device").is_err());
    }
}
