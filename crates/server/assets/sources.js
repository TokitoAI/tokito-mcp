// Turns a source record from `/v1/manifest`, or the `origin` of a symbol, into what the page shows.
// Any field may be missing or have the wrong type.

// The server sends short ids. A source that is not listed here goes by its id.
const NAMES = {
  "kicad-official": "KiCad Symbol Libraries",
  "kicad-official-retired": "KiCad Symbol Libraries, older version",
  akl: "Alternate KiCad Library",
  sparkfun: "SparkFun KiCad Libraries",
  espressif: "Espressif KiCad Libraries",
  nordic: "nordic-lib-kicad",
};

const TERMS = {
  "CC-BY-SA-4.0": { text: "CC-BY-SA-4.0", href: "https://creativecommons.org/licenses/by-sa/4.0/" },
  "CC-BY-4.0": { text: "CC-BY-4.0", href: "https://creativecommons.org/licenses/by/4.0/" },
  "CERN-OHL-P-2.0": { text: "CERN-OHL-P-2.0", href: "https://ohwr.org/cern_ohl_p_v2.txt" },
  "KiCad-libraries-exception": { text: "the KiCad Libraries Exception", href: "https://www.kicad.org/libraries/license/" },
};

const textOf = (value) => (typeof value === "string" ? value.trim() : "");
const lookUp = (table, key) => (Object.hasOwn(table, key) ? table[key] : undefined);

// Returns null for a record that does not name its source.
export const readSource = (record) => {
  const id = textOf(record?.source);
  if (!id) return null;
  return {
    name: lookUp(NAMES, id) ?? id,
    repository: textOf(record.repository),
    commit: textOf(record.commit).slice(0, 8),
    // An SPDX expression, such as "CC-BY-SA-4.0 WITH KiCad-libraries-exception".
    terms: textOf(record.license),
    license: textOf(record.license).split(/\s+WITH\s+/).filter(Boolean).map((term) => lookUp(TERMS, term) ?? { text: term }),
    attribution: textOf(record.attribution),
    count: Number.isInteger(record.symbol_count) && record.symbol_count >= 0 ? record.symbol_count : null,
    retired: record.retired === true,
  };
};

// A retired source is an older commit of a library that is also listed as it is now. It belongs on
// that library's card, as `older`, unless the library is gone or changed its licence.
export const readSources = (records) => {
  const known = (Array.isArray(records) ? records : []).map(readSource).filter(Boolean);
  const cards = known.filter((source) => !source.retired).map((source) => ({ ...source, older: [] }));
  for (const source of known.filter((source) => source.retired)) {
    const current = cards.find((card) =>
      !card.retired && card.repository && card.repository === source.repository && card.terms === source.terms);
    if (current) current.older.push(source); else cards.push({ ...source, older: [] });
  }
  return cards;
};
