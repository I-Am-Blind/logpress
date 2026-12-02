// Small pieces several views share: a shape set in type, and the panel that
// says a view is empty or failed.

import { h } from "../dom.js";
import { tokens, UNTEMPLATED } from "../lib/shape.js";
import { sentence } from "../lib/format.js";
import { storeUnreadable } from "../lib/errors.js";

/** A shape as type: fixed text in ink, each variable part a quad. */
export function shapeEl(template, cls = "shape") {
  const el = h("span", { class: cls });
  if (template === UNTEMPLATED) {
    el.classList.add("dim");
    el.textContent = "Lines without a shape";
    return el;
  }
  for (const t of tokens(template)) {
    if (t.slot === "#") el.append(h("span", { class: "quad", title: "A number-like value" }, "#"));
    else if (t.slot) el.append(h("span", { class: "quad", title: "Any value" }, "∗"));
    else el.append(t.text);
  }
  return el;
}

/**
 * The next steps offered beside an error, the first of them primary: "Choose
 * another folder" when the store cannot be read, else `first` when given;
 * then "Try again" when there is a `retry`.
 */
export function errorActions(message, { retry = null, chooseStore, first = null }) {
  const lead = storeUnreadable(message) ? { label: "Choose another folder", run: chooseStore } : first;
  const out = lead ? [lead] : [];
  if (retry) out.push({ label: "Try again", run: retry });
  return out.map((a, i) => ({ ...a, primary: i === 0 }));
}

/**
 * The panel shown in place of results: `kind` is "empty" or "error", `title`
 * is one sentence, `text` an optional second, `actions` a list of
 * `{ label, run, primary }`.
 */
export function statePanel({ kind = "empty", title, text, mono = false, actions = [] }) {
  return h("div", { class: `state ${kind}`, role: kind === "error" ? "alert" : "status" },
    h("p", { class: "state-title" }, sentence(title)),
    text ? h("p", { class: `state-text${mono ? " mono" : ""}` }, text) : null,
    actions.length
      ? h("div", { class: "state-actions" },
        actions.map((a) => h("button", { class: a.primary ? "primary" : "quiet", type: "button", onclick: a.run }, a.label)))
      : null,
  );
}
