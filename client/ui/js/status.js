// The status line: what the current view found, and which engine answered.

import { byId, fill, h } from "./dom.js";

/**
 * Sets the left side: `main` is the headline fact, `extra` the rest, in order.
 * Each item is its own element, so the line's spacing falls between them.
 */
export function setStatus(main, extra = [], { error = false } = {}) {
  fill(byId("status-main"), error ? h("span", { class: "error-text" }, main) : main);
  fill(byId("status-extra"), extra.filter(Boolean).map((x) => (x instanceof Node ? x : h("span", {}, x))));
}

/** Sets the right side. */
export function setEngine(text, title) {
  const el = byId("status-engine");
  el.textContent = text;
  if (title) el.title = title;
  else el.removeAttribute("title");
}
