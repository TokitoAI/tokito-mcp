// Draws a catalog symbol as SVG. The API gives coordinates in 1/100 mm with y pointing up, and SVG
// has y pointing down, so every y is negated once, here. Catalog text is third-party data: it only
// ever reaches the page through textContent and attributes.
const SVG_NS = "http://www.w3.org/2000/svg";
const DEFAULT_STROKE = 18;
const NAME_SIZE = 130;
// How far below its middle a line of text has its baseline.
const TEXT_MIDDLE = 0.35 * NAME_SIZE;
const NUMBER_SIZE = 105;
const NAME_GAP = 51;
// The largest shape at the end of a pin that counts as its contact and not as the body.
const MAX_CONTACT = 260;
const BUBBLE = 63;
const MARK = 64;
const GRID = 254;
// The smallest area shown, so that a resistor is not blown up to the size of a connector.
const MIN_VIEW = { width: 2900, height: 2200 };
const PADDING = 200;
// Below this many CSS pixels, pin names cannot be read and the page offers the full size.
const READABLE_PX = 9;
const FULL_SIZE_PX = 13;

export const el = (name, attributes = {}, text) => {
  const node = document.createElementNS(SVG_NS, name);
  for (const [key, value] of Object.entries(attributes)) node.setAttribute(key, value);
  if (text !== undefined) node.textContent = text;
  return node;
};

// A unit or body style of 0 is shared by all of them. Only the first body style is drawn.
const inUnit = (unit) => (part) =>
  (part.unit === 0 || part.unit === unit) && (part.body_style === 0 || part.body_style === 1);

export const unitsOf = (body) => {
  const units = new Set([...body.units, ...body.pins].map((part) => part.unit));
  units.delete(0);
  return units.size ? [...units].sort((a, b) => a - b) : [0];
};

export const pinsOf = (body, unit) => body.pins.filter(inUnit(unit));

// The pins of the part itself: one drawing of each unit, and a pin that units share counts once.
export const countPins = (body) =>
  new Set(unitsOf(body).flatMap((unit) => pinsOf(body, unit)).map((pin) => pin.number)).size;

export const pinKind = (electrical) => {
  if (electrical.startsWith("power")) return "power";
  if (["output", "open_collector", "open_emitter", "tri_state"].includes(electrical)) return "output";
  if (["input", "bidirectional"].includes(electrical)) return "input";
  return "passive";
};

const MARKS = { "~": "over", _: "sub", "^": "super" };

const closingBrace = (text, open) => {
  let depth = 0;
  for (let i = open; i < text.length; i += 1) {
    if (text[i] === "{") depth += 1;
    if (text[i] === "}") depth -= 1;
    if (depth === 0) return i;
  }
  return -1;
};

// KiCad markup: ~{OVERBAR}, _{subscript} and ^{superscript}, which can contain each other. Returns
// strings and { mark, parts } nodes. A mark without its closing brace is ordinary text.
export const parseMarkup = (text) => {
  const parts = [];
  let plain = "";
  for (let i = 0; i < text.length; i += 1) {
    const mark = text[i + 1] === "{" ? MARKS[text[i]] : undefined;
    const end = mark ? closingBrace(text, i + 1) : -1;
    if (end === -1) {
      plain += text[i];
      continue;
    }
    if (plain) parts.push(plain);
    plain = "";
    parts.push({ mark, parts: parseMarkup(text.slice(i + 2, end)) });
    i = end;
  }
  if (plain) parts.push(plain);
  return parts;
};

// Fills an SVG text node. Subscripts and superscripts are smaller and shifted, and because `dy` moves
// all the text after it, each run is shifted from where the one before it stood.
const SCRIPT_SCALE = 0.7;
const SHIFTS = { sub: 0.25, super: -0.4 };
const BAR_HEIGHT = 0.86;
const writeMarkup = (node, content, fontSize) => {
  let baseline = 0;
  const write = (parent, parts, size, shift) => {
    for (const part of parts) {
      if (typeof part === "string") {
        parent.append(el("tspan", shift === baseline ? {} : { dy: shift - baseline }, part));
        baseline = shift;
      } else if (part.mark === "over") {
        const over = el("tspan", { class: "over", "data-bar": TEXT_MIDDLE + shift - BAR_HEIGHT * size });
        parent.append(over);
        write(over, part.parts, size, shift);
      } else {
        const script = el("tspan", { "font-size": size * SCRIPT_SCALE });
        parent.append(script);
        write(script, part.parts, size * SCRIPT_SCALE, shift + SHIFTS[part.mark] * size);
      }
    }
  };
  write(node, parseMarkup(content), fontSize, 0);
  return node;
};

// Draws one unbroken bar over each ~{...}. An SVG overline would step down at a subscript. The bars
// are measured, so they are drawn again when the font arrives.
const drawBars = (drawing) => {
  for (const bar of drawing.querySelectorAll(".overbar-line")) bar.remove();
  for (const over of drawing.querySelectorAll(".over")) {
    const length = over.getNumberOfChars();
    if (!length) continue;
    const [from, to] = [over.getStartPositionOfChar(0).x, over.getEndPositionOfChar(length - 1).x];
    over.closest("g").append(el("path", { class: "overbar-line", d: `M${from} ${over.dataset.bar}H${to}` }));
  }
};

const at = (point) => `${point.x} ${-point.y}`;
const pathOf = (points) => points.map((p, i) => `${i ? "L" : "M"}${at(p)}`).join("");

// The arc that starts at `start`, passes through `mid` and stops at `end`.
export const arcPath = (start, mid, end) => {
  const a = { x: start.x, y: -start.y };
  const b = { x: mid.x, y: -mid.y };
  const c = { x: end.x, y: -end.y };
  if (a.x === c.x && a.y === c.y) {
    const r = Math.hypot(b.x - a.x, b.y - a.y) / 2;
    return `M${a.x} ${a.y}A${r} ${r} 0 1 1 ${b.x} ${b.y}A${r} ${r} 0 1 1 ${a.x} ${a.y}`;
  }
  const turn = (b.x - a.x) * (c.y - b.y) - (b.y - a.y) * (c.x - b.x);
  if (turn === 0) return `M${a.x} ${a.y}L${c.x} ${c.y}`;
  const sideAB = Math.hypot(b.x - a.x, b.y - a.y);
  const sideBC = Math.hypot(c.x - b.x, c.y - b.y);
  const sideCA = Math.hypot(a.x - c.x, a.y - c.y);
  const r = (sideAB * sideBC * sideCA) / (2 * Math.abs(turn));
  // The angle at `mid` is acute exactly when the arc covers more than half of the circle.
  const large = (a.x - b.x) * (c.x - b.x) + (a.y - b.y) * (c.y - b.y) > 0 ? 1 : 0;
  return `M${a.x} ${a.y}A${r} ${r} 0 ${large} ${turn > 0 ? 1 : 0} ${c.x} ${c.y}`;
};

const DASHES = { dash: "60 40", dot: "15 35", dash_dot: "60 35 15 35" };

const drawGraphic = ({ kind, stroke, fill }) => {
  const [type, shape] = Object.entries(kind)[0];
  if (type === "Text") {
    // Text angles are stored in tenths of a degree.
    const transform = `translate(${at(shape.at)}) rotate(${-shape.rotation / 10})`;
    const text = el("text", { class: "body-text", "font-size": NAME_SIZE, "text-anchor": "middle", y: TEXT_MIDDLE });
    const group = el("g", { transform });
    group.append(writeMarkup(text, shape.content, NAME_SIZE));
    return group;
  }
  const attributes = { class: `body fill-${fill}`, "stroke-width": stroke.width > 0 ? stroke.width : DEFAULT_STROKE };
  if (DASHES[stroke.kind]) attributes["stroke-dasharray"] = DASHES[stroke.kind];
  switch (type) {
    case "Rectangle":
      return el("rect", {
        ...attributes,
        x: Math.min(shape.start.x, shape.end.x),
        y: Math.min(-shape.start.y, -shape.end.y),
        width: Math.abs(shape.end.x - shape.start.x),
        height: Math.abs(shape.end.y - shape.start.y),
      });
    case "Circle":
      return el("circle", { ...attributes, cx: shape.center.x, cy: -shape.center.y, r: shape.radius });
    case "Arc":
      return el("path", { ...attributes, d: arcPath(shape.start, shape.mid, shape.end) });
    case "Bezier": {
      const [p0, p1, p2, p3] = shape.points;
      const d = shape.points.length === 4 ? `M${at(p0)}C${at(p1)} ${at(p2)} ${at(p3)}` : pathOf(shape.points);
      return el("path", { ...attributes, d });
    }
    case "Polyline":
      return el("path", { ...attributes, d: pathOf(shape.points) });
    default:
      return null;
  }
};

// The marks at the body end of a pin, for a pin that points right with its body end at 0,0.
const pinMarks = (style) => {
  const clock = `M0 ${-MARK}L${MARK} 0L0 ${MARK}`;
  const low = `M${-2 * MARK} 0V${-MARK}L0 0`;
  switch (style) {
    case "clock": return [clock];
    case "inverted_clock": return [clock];
    case "input_low": return [low];
    case "clock_low": return [clock, low];
    case "output_low": return [`M0 ${-MARK}L${-2 * MARK} 0`];
    case "edge_clock_high": return [`M0 ${-MARK}L${-MARK} 0L0 ${MARK}`];
    case "non_logic": return [`M${-MARK / 2} ${-MARK / 2}L${MARK / 2} ${MARK / 2}M${-MARK / 2} ${MARK / 2}L${MARK / 2} ${-MARK / 2}`];
    default: return [];
  }
};

// The points that bound a shape, or none for a shape that never sits at a pin.
const cornersOf = (kind) => {
  const [type, shape] = Object.entries(kind)[0];
  if (type === "Rectangle" || type === "Arc") return [shape.start, shape.end];
  return type === "Polyline" ? shape.points : [];
};

// How far names start from the body edge. Some connectors draw a small contact where each pin meets
// the body, and the API does not carry the wider gap KiCad uses there, so it is measured.
const nameGap = (graphics, pins) => {
  let contact = 0;
  for (const { kind } of graphics) {
    const corners = cornersOf(kind);
    if (!corners.length) continue;
    const xs = corners.map((p) => p.x);
    const ys = corners.map((p) => p.y);
    const [left, right, bottom, top] = [Math.min(...xs), Math.max(...xs), Math.min(...ys), Math.max(...ys)];
    if (right - left > MAX_CONTACT || top - bottom > MAX_CONTACT) continue;
    for (const pin of pins) {
      const angle = (pin.rotation * Math.PI) / 180;
      const [dx, dy] = [Math.round(Math.cos(angle)), Math.round(Math.sin(angle))];
      const [x, y] = [pin.x + dx * pin.length, pin.y + dy * pin.length];
      if (x < left || x > right || y < bottom || y > top) continue;
      contact = Math.max(contact, dx > 0 ? right - x : dx < 0 ? x - left : dy > 0 ? top - y : y - bottom);
    }
  }
  return NAME_GAP + contact;
};

// Pins stacked on one point are drawn once, with the first number and how many more there are.
const drawPin = (pins, { showNames, showNumbers, gap }) => {
  const [pin] = pins;
  const rotation = ((pin.rotation % 360) + 360) % 360;
  const forward = rotation === 0 || rotation === 90;
  const group = el("g", { class: `pin pin-${pinKind(pin.electrical)}`, "data-pins": pins.map((p) => p.number).join(" ") });
  const inverted = pin.style === "inverted" || pin.style === "inverted_clock";
  const line = el("g", { transform: `translate(${pin.x} ${-pin.y}) rotate(${-pin.rotation})` });
  line.append(el("path", { class: "pin-line", d: `M0 0H${pin.length - (inverted ? 2 * BUBBLE : 0)}` }));
  // Marks lean towards the top or the left of the page, whichever way the pin points.
  const marks = el("g", { transform: `translate(${pin.length} 0) scale(1 ${forward ? 1 : -1})` });
  for (const d of pinMarks(pin.style)) marks.append(el("path", { class: "pin-line", d }));
  if (inverted) marks.append(el("circle", { class: "pin-line", cx: -BUBBLE, cy: 0, r: BUBBLE }));
  line.append(marks);
  if (pin.electrical === "no_connect") {
    line.append(el("path", { class: "pin-line", d: "M-40 -40L40 40M-40 40L40 -40" }));
  } else {
    line.append(el("circle", { class: "pin-end", cx: 0, cy: 0, r: 26 }));
  }
  group.append(line);

  // Text always reads left to right or bottom to top, whichever way the pin points.
  const upright = rotation === 90 || rotation === 270 ? -90 : 0;
  const text = el("g", { transform: `translate(${pin.x} ${-pin.y}) rotate(${upright})` });
  const along = (distance) => (forward ? distance : -distance);
  if (showNumbers && pin.length > 0) {
    const label = pins.length > 1 ? `${pin.number} +${pins.length - 1}` : pin.number;
    text.append(el("text", { class: "pin-number", "font-size": NUMBER_SIZE, "text-anchor": "middle", x: along(pin.length / 2), y: -32 }, label));
  }
  if (showNames && pin.name && pin.name !== `Pin_${pin.number}`) {
    const name = el("text", {
      class: "pin-name", "font-size": NAME_SIZE, "text-anchor": forward ? "start" : "end",
      x: along(pin.length + gap), y: TEXT_MIDDLE,
    });
    text.append(writeMarkup(name, pin.name, NAME_SIZE));
  }
  group.append(text);
  return group;
};

const stacks = (pins) => {
  const byPoint = new Map();
  for (const pin of pins) {
    const key = `${pin.x},${pin.y},${pin.rotation}`;
    byPoint.set(key, [...(byPoint.get(key) ?? []), pin]);
  }
  return [...byPoint.values()];
};

// Draws one unit into `svg` and returns `fit(fullSize)`, which sizes the view to its box and says
// whether the pin names are too small to read there.
export const drawSymbol = (svg, body, unit) => {
  const graphics = body.graphics.filter(inUnit(unit));
  const pins = pinsOf(body, unit);
  // The API does not say when KiCad hides pin names. Open shapes, such as a transistor, have no
  // room for them, so names are drawn only inside a filled body or when there is no body at all.
  const showNames = graphics.length === 0 || graphics.some((graphic) => graphic.fill === "background");
  const gap = nameGap(graphics, pins);
  const showNumbers = !body.flags.hide_pin_numbers;

  const pattern = el("pattern", { id: "grid", width: GRID, height: GRID, patternUnits: "userSpaceOnUse", x: -GRID / 2, y: -GRID / 2 });
  pattern.append(el("circle", { class: "grid-dot", cx: GRID / 2, cy: GRID / 2, r: 9 }));
  const defs = el("defs");
  defs.append(pattern);
  const backdrop = el("rect", { fill: "url(#grid)" });
  const drawing = el("g", { class: "drawing" });
  // Filled bodies go first so that they never cover a line drawn inside them.
  const filledFirst = [...graphics].sort((a, b) => (b.fill === "background") - (a.fill === "background"));
  drawing.append(...filledFirst.map(drawGraphic).filter(Boolean));
  drawing.append(...stacks(pins).map((stack) => drawPin(stack, { showNames, showNumbers, gap })));
  svg.replaceChildren(defs, backdrop, drawing);

  return (fullSize) => {
    const frame = svg.parentElement;
    const { clientWidth, clientHeight } = frame;
    if (!clientWidth || !clientHeight) return false;
    drawBars(drawing);
    const box = drawing.getBBox();
    let width = Math.max(box.width + 2 * PADDING, MIN_VIEW.width);
    let height = Math.max(box.height + 2 * PADDING, MIN_VIEW.height);
    const fitted = Math.min(clientWidth / width, clientHeight / height);
    const tooSmall = fitted * NAME_SIZE < READABLE_PX;
    const scale = fullSize && tooSmall ? FULL_SIZE_PX / NAME_SIZE : fitted;
    width = Math.max(width, clientWidth / scale);
    height = Math.max(height, clientHeight / scale);
    const view = { x: box.x + box.width / 2 - width / 2, y: box.y + box.height / 2 - height / 2, width, height };
    const scrolls = scale !== fitted;
    svg.setAttribute("viewBox", `${view.x} ${view.y} ${width} ${height}`);
    // Fitted, the browser sizes the view to the frame: pixel sizes from the rounded clientWidth and
    // clientHeight can overflow it by a fraction and bring in scrollbars.
    svg.setAttribute("width", scrolls ? Math.floor(width * scale) : "100%");
    svg.setAttribute("height", scrolls ? Math.floor(height * scale) : "100%");
    frame.classList.toggle("is-fitted", !scrolls);
    for (const [key, value] of Object.entries(view)) backdrop.setAttribute(key, value);
    return tooSmall;
  };
};
