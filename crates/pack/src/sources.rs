//! The committed source manifest: which repositories the catalog is built
//! from, at which commits and under which licences, in priority order.

use std::{collections::HashSet, path::Path};

use anyhow::{ensure, Context};
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceSpec {
    /// Stable name, and the directory name of its checkout.
    pub id: String,
    pub repository: String,
    pub commit: String,
    /// SPDX licence expression.
    pub license: String,
    /// Text of the exception a `WITH` expression names.
    pub license_exception: Option<String>,
    pub license_url: String,
    /// How the packed data differs from the original, as the licences ask.
    pub changes: String,
    pub attribution: String,
    /// Directory holding the symbol libraries; empty for the repository root.
    pub symbols: String,
    /// Remove a leading `<library>:` from symbol names. Some old files carry
    /// it on the name but not in the `extends` that points at the name.
    #[serde(default)]
    pub strip_library_prefix: bool,
    /// Contribute only ids that no other source has, resolvable by exact id
    /// but absent from search and listings.
    #[serde(default)]
    pub retired: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SourceManifest {
    sources: Vec<SourceSpec>,
}

pub fn load(path: &Path) -> anyhow::Result<Vec<SourceSpec>> {
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {path:?}"))?;
    parse(&text).with_context(|| format!("invalid source manifest {path:?}"))
}

fn parse(text: &str) -> anyhow::Result<Vec<SourceSpec>> {
    let sources = serde_json::from_str::<SourceManifest>(text)?.sources;
    let first = sources.first().context("no sources")?;
    ensure!(!first.retired, "the first source must not be retired");
    let mut ids = HashSet::new();
    for s in &sources {
        let id = &s.id;
        ensure!(
            !id.is_empty()
                && id
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
            "invalid source id {id:?}"
        );
        ensure!(ids.insert(id), "duplicate source id {id}");
        ensure!(
            s.commit.len() == 40
                && s.commit
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
            "{id}: commit must be 40 lowercase hex digits"
        );
        ensure!(
            s.repository.starts_with("https://"),
            "{id}: repository must be an https URL"
        );
        ensure!(
            ![&s.license, &s.attribution, &s.changes]
                .iter()
                .any(|text| text.is_empty())
                && s.license_url.starts_with("https://"),
            "{id}: license, license_url, attribution and changes are required"
        );
        ensure!(
            s.license.contains(" WITH ") == s.license_exception.is_some(),
            "{id}: a WITH licence needs its exception text, and only a WITH licence has one"
        );
    }
    Ok(sources)
}

#[cfg(test)]
mod tests {
    use super::parse;

    #[test]
    fn committed_manifest_is_valid_and_ordered() {
        let sources = parse(include_str!("../sources.json")).unwrap();
        let ids: Vec<_> = sources.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "kicad-official",
                "kicad-official-retired",
                "akl",
                "sparkfun",
                "espressif",
                "nordic"
            ]
        );
    }

    #[test]
    fn every_licence_text_is_in_the_repository() {
        let licenses = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../licenses");
        for source in parse(include_str!("../sources.json")).unwrap() {
            let id = source.license.split(' ').next().unwrap();
            let text = std::fs::read_to_string(licenses.join(format!("{id}.txt"))).unwrap();
            assert!(text.len() > 5_000, "{id}");
        }
    }

    #[test]
    fn rejects_unpinned_or_unlicensed_sources() {
        let entry = |commit: &str, license: &str| {
            format!(
                r#"{{"sources":[{{"id":"a","repository":"https://example.invalid/a","commit":"{commit}","license":"{license}","license_url":"https://example.invalid/l","changes":"C","attribution":"A","symbols":""}}]}}"#
            )
        };
        let pin = "a".repeat(40);
        assert!(parse(&entry(&pin, "CC-BY-4.0")).is_ok());
        for (commit, license) in [
            ("main", "CC-BY-4.0"),
            (pin.as_str(), ""),
            (pin.as_str(), "CC-BY-SA-4.0 WITH KiCad-libraries-exception"),
        ] {
            assert!(
                parse(&entry(commit, license)).is_err(),
                "{commit} {license}"
            );
        }
    }
}
