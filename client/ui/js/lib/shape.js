// A line's shape: the template the engine mined for it. Pure.
//
// The engine replaces each value it recognises in a line (a number, an id, a
// time, a quoted string) with `<*>`, splits what is left into tokens on single
// spaces, and files the line under a template with the same number of tokens.
// A token that differed between the lines of one template became `<#>`. So in
// a shape, `<#>` stands for one whole token, and `<*>` for a value inside one.
//
// Judging a line against a shape here can only approximate the engine, which
// picks one template per line by its own search: a line can fit two shapes.
// `linesOfShape` is the one place lines are judged, so it can give way to a
// filter by template id in the engine.

/** The group the engine reports for lines it could not template. */
export const UNTEMPLATED = "(not templated)";

const SLOT = /<\*>|<#>/g;

/**
 * Splits a shape into fixed text and slots:
 * `[{ text: "took " }, { slot: "*" }, { text: " ms" }]`.
 */
export function tokens(shape) {
  const out = [];
  let last = 0;
  for (const m of String(shape).matchAll(SLOT)) {
    if (m.index > last) out.push({ text: shape.slice(last, m.index) });
    out.push({ slot: m[0] === "<#>" ? "#" : "*" });
    last = m.index + m[0].length;
  }
  if (last < shape.length) out.push({ text: shape.slice(last) });
  return out;
}

/**
 * The longest run of fixed text in a shape, trimmed: the best substring to
 * give `--contains` when narrowing lines to the shape, since the engine has no
 * filter by shape. Null when the shape has no fixed text worth searching for.
 */
export function longestLiteral(shape) {
  if (shape === UNTEMPLATED) return null;
  let best = "";
  for (const t of tokens(shape)) {
    if (t.text !== undefined) {
      const s = t.text.trim();
      if (s.length > best.length) best = s;
    }
  }
  return best.length >= 3 ? best : null;
}

/** How many slots a shape has. */
export function slotCount(shape) {
  return tokens(shape).filter((t) => t.slot).length;
}

// Values the engine replaces whole although they hold spaces, so their spaces
// do not split tokens: the timestamp forms written with a space, and quoted
// strings. Every quantifier here is bounded or stops at one character, so a
// scan is linear in the line's length.
const SPACED_TIMES = [
  String.raw`\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}(?:[.,]\d{1,9})?(?:Z|[+-]\d{2}:?\d{2})?`,
  String.raw`\d{1,2}/[A-Za-z]{3}/\d{4}:\d{2}:\d{2}:\d{2} [+-]\d{4}`,
  String.raw`[A-Z][a-z]{2} [A-Z][a-z]{2} [ \d]\d \d{2}:\d{2}:\d{2}(?:\.\d+)? \d{4}`,
  String.raw`[A-Z][a-z]{2} [ \d]\d \d{2}:\d{2}:\d{2}`,
  String.raw`\b\d{6} \d{6}\b`,
  String.raw`\b\d{2}/\d{2}/\d{2} \d{2}:\d{2}:\d{2}`,
].join("|");
const SPACED = new RegExp(`(${SPACED_TIMES})|("[^"]*"|'[^']*')`, "g");
const TIMES = new RegExp(SPACED_TIMES, "g");

// Whether text holds a value the engine would replace on its own: a number,
// an id, an address, a flag word. A quoted string that holds one keeps its
// words as tokens, with only the values replaced; one that holds none, or has
// more than `QUOTE_TOKENS` tokens, is replaced whole.
const VALUE = new RegExp([
  String.raw`<[*#]>`,
  String.raw`\b\d`,
  String.raw`\B[+\-]\d`,
  String.raw`\b[0-9a-fA-F]{2,}(?:-[0-9a-fA-F]{2,}){2,}\b`,
  String.raw`\b[0-9a-fA-F]{8,}\b`,
  String.raw`[A-Za-z0-9._%+\-]@[A-Za-z0-9.\-]+\.[A-Za-z]{2,}`,
  String.raw`(?:[0-9A-Fa-f]{1,4}:){3,7}(?:[0-9A-Fa-f]{1,4}|:)`,
  String.raw`::`,
  String.raw`\b(?:true|false|True|False|TRUE|FALSE|null|NULL|nil|None)\b`,
].join("|"));
const QUOTE_TOKENS = 24;

/** Where a line's spaces do not split tokens: `[start, end)` pairs, in order. */
function unbroken(line) {
  const spans = [];
  for (const m of line.matchAll(SPACED)) {
    if (m[1] !== undefined) {
      spans.push([m.index, m.index + m[0].length]);
      continue;
    }
    const quote = m[2];
    if (!quote.includes(" ")) continue;
    if (quote.split(" ").length > QUOTE_TOKENS || !VALUE.test(quote)) {
      spans.push([m.index, m.index + quote.length]);
    } else {
      for (const t of quote.matchAll(TIMES)) spans.push([m.index + t.index, m.index + t.index + t[0].length]);
    }
  }
  return spans;
}

/**
 * A line's tokens as the engine counts them: split on single spaces, except
 * the spaces inside a value the engine replaces whole.
 */
export function lineTokens(line) {
  const text = String(line ?? "");
  const spans = unbroken(text);
  const out = [];
  let start = 0;
  let k = 0;
  for (let i = text.indexOf(" "); i >= 0; i = text.indexOf(" ", i + 1)) {
    while (k < spans.length && spans[k][1] <= i) k += 1;
    if (k < spans.length && spans[k][0] <= i) continue;
    out.push(text.slice(start, i));
    start = i + 1;
  }
  out.push(text.slice(start));
  return out;
}

/**
 * One token of a shape: `word` is fixed text the line's token must equal;
 * `any` (`<#>`) takes any token; `value` (`<*>` alone) takes any token that
 * is not empty; `mixed` is fixed text around values, each value at least one
 * character, as in `(<*>` or `node-<*>.internal`.
 */
function compileToken(tok) {
  if (tok === "<#>") return { kind: "any" };
  if (tok === "<*>") return { kind: "value" };
  if (!tok.includes("<*>") && !tok.includes("<#>")) return { kind: "word", text: tok };
  return { kind: "mixed", pieces: tok.split(/<\*>|<#>/) };
}

/**
 * Whether `s` is `pieces` joined by values of at least one character each.
 * Anchored at both ends; each middle piece is taken at its first place that
 * leaves room for the rest, which is where any match can put it.
 */
function mixedFits(pieces, s) {
  const first = pieces[0];
  const last = pieces[pieces.length - 1];
  if (!s.startsWith(first) || !s.endsWith(last)) return false;
  const end = s.length - last.length;
  let at = first.length;
  for (let i = 1; i < pieces.length - 1; i += 1) {
    const found = s.indexOf(pieces[i], at + 1);
    if (found < 0 || found + pieces[i].length > end - 1) return false;
    at = found + pieces[i].length;
  }
  return end - at >= 1;
}

const compiled = new Map();

/**
 * A shape compiled for judging lines, or null for the lines without one.
 * `specific` counts the tokens that pin a line down: the engine files a line
 * that fits two shapes under the one with more of them.
 */
export function matcher(shape) {
  if (shape === UNTEMPLATED || shape === null || shape === undefined) return null;
  let m = compiled.get(shape);
  if (!m) {
    const parts = String(shape).split(" ").map(compileToken);
    m = { parts, specific: parts.filter((p) => p.kind === "word" || p.kind === "mixed").length };
    if (compiled.size > 10_000) compiled.clear();
    compiled.set(shape, m);
  }
  return m;
}

function tokenFits(p, t) {
  switch (p.kind) {
    case "word":
      return t === p.text;
    case "value":
      return t !== "";
    case "mixed":
      return mixedFits(p.pieces, t);
    default:
      return true;
  }
}

function fitsTokens(m, toks) {
  if (toks.length !== m.parts.length) return false;
  for (let i = 0; i < toks.length; i += 1) {
    if (!tokenFits(m.parts[i], toks[i])) return false;
  }
  return true;
}

/**
 * The ways a body can be read as one line: a body with a stack under its
 * first line is templated by that line, any other by the whole body.
 */
function readings(body) {
  const text = String(body ?? "");
  const nl = text.indexOf("\n");
  return nl < 0 ? [lineTokens(text)] : [lineTokens(text.slice(0, nl)), lineTokens(text)];
}

/** Whether a body is a line of this shape. */
export function fits(shape, body) {
  const m = matcher(shape);
  if (!m) return true;
  return readings(body).some((toks) => fitsTokens(m, toks));
}

/**
 * The rows that fit `shape`, and how many of them also fit a more specific
 * shape among `others`. The engine counts such a line under the more specific
 * shape, so those rows are probably not among the shape's own count.
 */
export function linesOfShape(shape, rows, others = []) {
  const m = matcher(shape);
  if (!m) return { rows, elsewhere: 0 };
  const rivals = [];
  for (const o of others) {
    const r = o === shape ? null : matcher(o);
    if (r && r.parts.length === m.parts.length && r.specific > m.specific) rivals.push(r);
  }
  const out = [];
  let elsewhere = 0;
  for (const row of rows) {
    const ways = readings(row.body).filter((toks) => fitsTokens(m, toks));
    if (!ways.length) continue;
    out.push(row);
    if (rivals.some((r) => ways.some((toks) => fitsTokens(r, toks)))) elsewhere += 1;
  }
  return { rows: out, elsewhere };
}
