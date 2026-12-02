// Small DOM helpers. Text always goes in as text nodes, never as HTML, so a
// log line can never become markup.

const SVG_NS = "http://www.w3.org/2000/svg";

export const byId = (id) => document.getElementById(id);

/**
 * `h("div", { class: "row", onclick: fn }, "text", child)`. Attributes named
 * `on…` become listeners; `false`, `null` and `undefined` attributes are left off.
 */
export function h(tag, attrs = {}, ...children) {
  const el = document.createElement(tag);
  setAttrs(el, attrs);
  append(el, children);
  return el;
}

/** The same for SVG elements. */
export function s(tag, attrs = {}, ...children) {
  const el = document.createElementNS(SVG_NS, tag);
  setAttrs(el, attrs);
  append(el, children);
  return el;
}

function setAttrs(el, attrs) {
  for (const [k, v] of Object.entries(attrs ?? {})) {
    if (v === false || v === null || v === undefined) continue;
    if (k.startsWith("on") && typeof v === "function") el.addEventListener(k.slice(2), v);
    else el.setAttribute(k, v === true ? "" : String(v));
  }
}

function append(el, children) {
  for (const c of children.flat(Infinity)) {
    if (c === null || c === undefined || c === false) continue;
    el.append(c instanceof Node ? c : document.createTextNode(String(c)));
  }
}

/** Removes every child. */
export function clear(el) {
  while (el.firstChild) el.firstChild.remove();
  return el;
}

/** Replaces every child with the given ones. */
export function fill(el, ...children) {
  clear(el);
  append(el, children);
  return el;
}

/** An icon from the four in DESIGN.md, drawn on a 16px grid. */
export function icon(name) {
  const svg = s("svg", { width: 16, height: 16, viewBox: "0 0 16 16", "aria-hidden": "true" });
  const stroke = { fill: "none", stroke: "currentColor", "stroke-width": 1.5, "stroke-linecap": "round", "stroke-linejoin": "round" };
  if (name === "chevron") svg.append(s("path", { d: "M4.5 6.5 8 10l3.5-3.5", ...stroke }));
  if (name === "close") svg.append(s("path", { d: "m4.5 4.5 7 7m0-7-7 7", ...stroke }));
  if (name === "search") {
    svg.append(s("circle", { cx: 7, cy: 7, r: 4.25, ...stroke }), s("path", { d: "m10.25 10.25 3 3", ...stroke }));
  }
  return svg;
}

/** Local storage that never throws: a private window or a full disk simply forgets. */
export const store = {
  get(key, fallback) {
    try {
      const v = localStorage.getItem(key);
      return v === null ? fallback : JSON.parse(v);
    } catch {
      return fallback;
    }
  },
  set(key, value) {
    try {
      localStorage.setItem(key, JSON.stringify(value));
    } catch {
      // Remembering is a convenience; the app works without it.
    }
  },
};

/** Copies text to the clipboard, falling back to a hidden text area. */
export async function copyText(text) {
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch {
    const ta = h("textarea", { class: "visually-hidden", readonly: true });
    ta.value = text;
    document.body.append(ta);
    ta.select();
    let ok = false;
    try {
      ok = document.execCommand("copy");
    } catch {
      ok = false;
    }
    ta.remove();
    return ok;
  }
}
