import { readSource, readSources } from "/assets/sources.js";
import { countPins, drawSymbol, parseMarkup, pinKind, pinsOf, unitsOf } from "/assets/symbol.js";

const RESULT_LIMIT = 12;
const DEBOUNCE_MS = 250;
const TIMEOUT_MS = 10000;

const $ = (id) => document.getElementById(id);
const make = (name, className, text) => {
  const node = document.createElement(name);
  if (className) node.className = className;
  if (text !== undefined) node.textContent = text;
  return node;
};
const number = new Intl.NumberFormat("en");
const plural = (count, one, many = `${one}s`) => `${number.format(count)} ${count === 1 ? one : many}`;

// A link only for http(s) addresses, because the catalog's text decides where it goes.
// Datasheets are often written as "www.example.com/part.pdf".
const externalLink = (address, text) => {
  let url;
  try { url = new URL(address.trim().replace(/^www\./i, "https://$&")); } catch { return null; }
  if (url.protocol !== "https:" && url.protocol !== "http:") return null;
  const link = make("a", "", text);
  link.href = url.href;
  link.rel = "noopener noreferrer";
  return link;
};

/* Requests */

class RequestFailed extends Error {}

const explain = async (response) => {
  let code;
  try { code = (await response.json()).error.code; } catch { /* not the API's own error body */ }
  if (code === "generated_unavailable") return "Tokito's generated symbols are unavailable right now. Try again in a minute.";
  if (code === "not_found") return "The catalog has no such symbol.";
  if (code === "bad_request") return "The server could not read that search. Try it without punctuation.";
  return `The server answered with an error (${response.status}). Try again in a minute.`;
};

// Rejects with an AbortError when `signal` cancels it, and with RequestFailed for everything else.
const getJson = async (path, signal) => {
  const timeout = new AbortController();
  const cancel = () => timeout.abort();
  signal?.addEventListener("abort", cancel);
  const timer = setTimeout(cancel, TIMEOUT_MS);
  try {
    const response = await fetch(path, { signal: timeout.signal, headers: { accept: "application/json" } });
    if (!response.ok) throw new RequestFailed(await explain(response));
    return await response.json();
  } catch (error) {
    if (signal?.aborted) throw new DOMException("Cancelled", "AbortError");
    if (error instanceof RequestFailed) throw error;
    if (timeout.signal.aborted) throw new RequestFailed("The server took too long to answer. Try again.");
    throw new RequestFailed("The request did not reach the server. Check your connection, then try again.");
  } finally {
    clearTimeout(timer);
    signal?.removeEventListener("abort", cancel);
  }
};

// Runs one request at a time: a new one cancels the one before it.
const latest = () => {
  let controller;
  return () => {
    controller?.abort();
    controller = new AbortController();
    return controller.signal;
  };
};

/* Copy buttons */

const copyStatus = $("copy-status");
for (const button of document.querySelectorAll("[data-copy]")) {
  const source = $(button.dataset.copy);
  const label = button.textContent;
  let timer;
  button.hidden = false;
  button.addEventListener("click", async () => {
    let result = "Copied";
    try {
      await navigator.clipboard.writeText(source.textContent.trim());
    } catch {
      getSelection().selectAllChildren(source);
      result = "Selected";
    }
    button.textContent = result;
    copyStatus.textContent = result === "Copied" ? "Copied to the clipboard." : "Copying is blocked. The text is selected, so you can copy it yourself.";
    clearTimeout(timer);
    timer = setTimeout(() => { button.textContent = label; copyStatus.textContent = ""; }, 2500);
  });
}

/* The drawing */

const stage = $("stage");
const drawing = $("drawing");
const stageNote = $("stage-note");
const unitBar = $("units");
const sizeButton = $("full-size");
const pinList = $("pin-list");
let fit = null;
let fullSize = false;

// Runs again when the units or the size button change the height that is left for the drawing.
const refit = () => {
  if (!fit) return;
  const tooSmall = fit(fullSize);
  sizeButton.hidden = !tooSmall;
  sizeButton.textContent = fullSize ? "Fit to view" : "Show full size";
};
new ResizeObserver(() => requestAnimationFrame(refit)).observe(stage);
document.fonts.addEventListener("loadingdone", refit);
sizeButton.addEventListener("click", () => {
  fullSize = !fullSize;
  refit();
  stage.scrollTo((stage.scrollWidth - stage.clientWidth) / 2, 0);
});

// Removing a focused "Try again" button would drop the focus, so it moves to what takes its place.
const note = (text, retry) => {
  const hadFocus = stageNote.contains(document.activeElement);
  stageNote.replaceChildren();
  stageNote.hidden = !text;
  if (text) stageNote.append(make("p", "", text));
  if (retry) stageNote.append(retryButton(retry));
  if (hadFocus) (stageNote.querySelector("button") ?? stage).focus({ preventScroll: true });
};

const retryButton = (action) => {
  const button = make("button", "button", "Try again");
  button.type = "button";
  button.addEventListener("click", action);
  return button;
};

const clearSymbol = () => {
  fit = null;
  drawing.replaceChildren();
  drawing.removeAttribute("aria-label");
  $("symbol-head").hidden = true;
  $("pins").hidden = true;
  sizeButton.hidden = true;
  unitBar.replaceChildren();
};

const highlight = (row, on) => {
  for (const pin of drawing.querySelectorAll("[data-pins]")) {
    pin.classList.toggle("is-lit", on && pin.dataset.pins.split(" ").includes(row.dataset.number));
  }
};

const MARK_ELEMENTS = { over: "span", sub: "sub", super: "sup" };
const markupNodes = (parts) => parts.map((part) => {
  if (typeof part === "string") return part;
  const node = make(MARK_ELEMENTS[part.mark], part.mark === "over" ? "overbar" : "");
  node.append(...markupNodes(part.parts));
  return node;
});

const pinRow = (pin) => {
  const row = make("tr", `pin-${pinKind(pin.electrical)}`);
  row.dataset.number = pin.number;
  const name = make("td", "pin-label");
  name.append(...(pin.name ? markupNodes(parseMarkup(pin.name)) : ["unnamed"]));
  row.append(make("th", "", pin.number), name, make("td", "pin-type", pin.electrical.replaceAll("_", " ")));
  row.firstChild.scope = "row";
  row.addEventListener("pointerenter", () => highlight(row, true));
  row.addEventListener("pointerleave", () => highlight(row, false));
  return row;
};

const unitName = (unit) => (unit <= 26 ? String.fromCharCode(64 + unit) : String(unit));

const showUnit = (symbol, unit, units) => {
  fullSize = false;
  fit = drawSymbol(drawing, symbol.body, unit);
  refit();
  stage.scrollTo(0, 0);
  const pins = pinsOf(symbol.body, unit);
  const label = units.length > 1 ? `${symbol.name}, unit ${unitName(unit)}` : symbol.name;
  drawing.setAttribute("aria-label", `Schematic symbol for ${label}, ${plural(pins.length, "pin")}. The pins are listed next to it.`);
  $("pins-title").textContent = units.length > 1 ? `Pins in unit ${unitName(unit)}` : "Pins";
  pinList.replaceChildren(...pins.map(pinRow));
  for (const button of unitBar.querySelectorAll("button")) button.setAttribute("aria-pressed", String(Number(button.dataset.unit) === unit));
};

const licenseNodes = (license) =>
  license.flatMap(({ text, href }, i) => [i ? " with " : "", (href && externalLink(href, text)) || text]);

const showSymbol = (symbol, item) => {
  $("symbol-name").textContent = symbol.name;
  $("symbol-about").textContent = symbol.description || "No description in the catalog.";
  const facts = $("symbol-facts");
  facts.replaceChildren(make("span", "", symbol.lib), make("span", "", plural(countPins(symbol.body), "pin")));
  const datasheet = externalLink(symbol.datasheet, "Datasheet");
  if (datasheet) facts.append(datasheet);
  const origin = readSource(symbol.origin ?? item.origin);
  const credit = $("symbol-origin");
  credit.hidden = !origin;
  if (origin) {
    credit.replaceChildren("From ", externalLink(origin.repository, origin.name) ?? origin.name);
    if (origin.license.length) credit.append(", ", ...licenseNodes(origin.license));
  }
  const units = unitsOf(symbol.body);
  unitBar.replaceChildren();
  if (units.length > 1) {
    unitBar.append(make("span", "", "Unit"), ...units.map((unit) => {
      const button = make("button", "unit", unitName(unit));
      button.type = "button";
      button.setAttribute("aria-label", `Unit ${unitName(unit)}`);
      button.dataset.unit = unit;
      button.addEventListener("click", () => showUnit(symbol, unit, units));
      return button;
    }));
  }
  $("symbol-head").hidden = false;
  $("pins").hidden = false;
  note("");
  showUnit(symbol, units[0], units);
};

const nextSymbol = latest();
const openSymbol = async (item) => {
  const signal = nextSymbol();
  for (const button of results.querySelectorAll("button")) {
    const chosen = button.dataset.lib === item.lib && button.dataset.name === item.name;
    if (chosen) button.setAttribute("aria-current", "true"); else button.removeAttribute("aria-current");
  }
  stage.setAttribute("aria-busy", "true");
  try {
    const symbol = await getJson(`/v1/symbols/${encodeURIComponent(item.lib)}/${encodeURIComponent(item.name)}`, signal);
    showSymbol(symbol, item);
  } catch (error) {
    if (error.name === "AbortError") return;
    clearSymbol();
    note(error instanceof RequestFailed ? error.message : "This symbol could not be drawn.", () => openSymbol(item));
  }
  stage.removeAttribute("aria-busy");
};

/* Search */

const form = $("search");
const input = $("q");
const results = $("results");
const status = $("search-status");
const warning = $("search-warning");
const request = $("search-request");
const nextSearch = latest();
let debounce;
let lastQuery;

const resultRow = (item) => {
  const button = make("button", "result");
  button.type = "button";
  button.dataset.lib = item.lib;
  button.dataset.name = item.name;
  button.append(make("span", "result-name", item.name), make("span", "result-lib", item.lib));
  if (item.source === "generated") button.append(make("span", "result-generated", "Generated by Tokito"));
  if (item.description) button.append(make("span", "result-about", item.description));
  button.addEventListener("click", () => openSymbol(item));
  const row = make("li");
  row.append(button);
  return row;
};

const showSearchRequest = (path) => {
  const link = make("a", "", path);
  link.href = path;
  request.replaceChildren("GET ", link);
};

const search = async (force) => {
  clearTimeout(debounce);
  const query = input.value.trim();
  if (query === lastQuery && !force) return;
  lastQuery = query;
  const signal = nextSearch();
  nextSymbol();
  stage.removeAttribute("aria-busy");
  warning.hidden = true;
  if (!query) {
    results.replaceChildren();
    results.removeAttribute("aria-busy");
    request.replaceChildren();
    status.textContent = "Type a part number or a few words.";
    clearSymbol();
    note("Search for a part to draw its symbol.");
    return;
  }
  const path = `/v1/search?${new URLSearchParams({ q: query, limit: RESULT_LIMIT })}`;
  status.textContent = "Searching…";
  results.setAttribute("aria-busy", "true");
  let answer;
  try {
    answer = await getJson(path, signal);
  } catch (error) {
    if (error.name === "AbortError") return;
    results.replaceChildren();
    results.removeAttribute("aria-busy");
    request.replaceChildren();
    status.textContent = "Search failed.";
    lastQuery = undefined;
    clearSymbol();
    note(error.message, () => search(true));
    return;
  }
  results.removeAttribute("aria-busy");
  results.replaceChildren(...answer.items.map(resultRow));
  results.scrollTop = 0;
  showSearchRequest(path);
  if (answer.degraded?.length) {
    warning.textContent = "Tokito's generated symbols could not be searched. These results are from the main catalog only.";
    warning.hidden = false;
  }
  if (!answer.items.length) {
    status.textContent = `No symbols match “${query}”.`;
    clearSymbol();
    note("Nothing to draw. Try a part number such as NE555P, or fewer words.");
    return;
  }
  status.textContent = answer.items.length === RESULT_LIMIT ? `Best ${RESULT_LIMIT} matches` : plural(answer.items.length, "match", "matches");
  const exact = answer.items.find((item) => item.name.toLowerCase() === query.toLowerCase());
  openSymbol(exact ?? answer.items[0]);
};

const clear = $("clear");
const showClear = () => { clear.hidden = !input.value; };
clear.addEventListener("click", () => {
  input.value = "";
  showClear();
  input.focus();
  search(true);
});

form.addEventListener("submit", (event) => { event.preventDefault(); search(true); });
input.addEventListener("input", () => {
  showClear();
  clearTimeout(debounce);
  debounce = setTimeout(search, DEBOUNCE_MS);
});

// Arrow keys move between the search box and the results. Tab still works as usual.
$("bench").addEventListener("keydown", (event) => {
  if (event.key !== "ArrowDown" && event.key !== "ArrowUp") return;
  const buttons = [...results.querySelectorAll("button")];
  const from = event.target === input ? -1 : buttons.indexOf(event.target);
  if ((from === -1 && event.target !== input) || !buttons.length) return;
  const to = from + (event.key === "ArrowDown" ? 1 : -1);
  if (to < -1 || to >= buttons.length) return;
  event.preventDefault();
  (to === -1 ? input : buttons[to]).focus();
});

$("examples").hidden = false;
for (const button of document.querySelectorAll("[data-example]")) {
  button.addEventListener("click", () => { input.value = button.textContent; showClear(); search(true); });
}

showClear();
search();

/* Counts and sources */

const sourceRow = (source) => {
  const row = make("li", "source");
  const title = make("h3");
  title.append(externalLink(source.repository, source.name) ?? source.name);
  const license = make("p", "source-license");
  license.append(...(source.license.length ? licenseNodes(source.license) : ["The manifest does not state a licence."]));
  const facts = make("p", "source-facts");
  if (source.count !== null) facts.append(make("span", "", plural(source.count, "symbol")));
  if (source.commit) facts.append(make("span", "", `commit ${source.commit}`));
  row.append(title, license);
  if (source.attribution) row.append(make("p", "", source.attribution));
  if (facts.hasChildNodes()) row.append(facts);
  for (const older of source.older) {
    const count = older.count === null ? "Some symbols" : plural(older.count, "more symbol");
    const commit = older.commit ? ` (commit ${older.commit})` : "";
    row.append(make("p", "", `${count} from an older version${commit} can still be fetched by exact library and name. Search does not list them.`));
  }
  return row;
};

const counts = $("counts");
try {
  const manifest = await getJson("/v1/manifest");
  counts.textContent = `The catalog holds ${plural(manifest.symbol_count, "symbol")} in ${plural(manifest.lib_count, "library", "libraries")}.`;
  const sources = readSources(manifest.sources);
  if (sources.length) $("sources-list").replaceChildren(...sources.map(sourceRow));
} catch {
  counts.textContent = "The catalog size could not be loaded.";
}
counts.hidden = false;
