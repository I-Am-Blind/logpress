// Welcome: no store is open yet. It shows what logpress does with three lines
// and their shape, and offers the folder chooser and recent stores.

import { h, fill } from "../dom.js";
import { shapeEl } from "../components/parts.js";
import { sentence } from "../lib/format.js";

const EXAMPLE = [
  "declined token for tenant 7f3a09c2 (812 rows, 40213 bytes)",
  "declined token for tenant 01c9e5d4 (77 rows, 3381 bytes)",
  "declined token for tenant b2e4f817 (2 rows, 96 bytes)",
];
const SHAPE = "declined token for tenant <*> (<*> rows, <*> bytes)";

export function createWelcomeView(root, ctx) {
  const inner = h("div", { class: "welcome" });
  root.append(inner);

  /**
   * `stores` are `{ path, name, label? }`; `problem` is a sentence about why
   * the last store could not be opened, or about a missing engine.
   */
  function render({ stores = [], samples = [], problem = null, engineMissing = false } = {}) {
    const listOf = (items, heading) =>
      items.length
        ? h("div", { class: "recents" },
          h("h2", { class: "sc" }, heading),
          h("ul", { class: "recent-list" },
            items.map((r) => h("li", {},
              h("button", { class: "recent-item", type: "button", title: r.path, onclick: () => ctx.openStore(r.path) },
                h("span", { class: "recent-name" }, r.name),
                h("span", { class: "recent-path" }, r.label ?? r.path))))))
        : null;

    fill(inner,
      h("div", { class: "press", "aria-hidden": "true" },
        EXAMPLE.map((l) => h("p", { class: "press-line" }, l)),
        h("div", { class: "press-rule" }),
        h("p", { class: "press-shape" }, shapeEl(SHAPE), h("span", { class: "press-count" }, "stored once"))),
      h("h1", { class: "lede" }, "Open a logpress store"),
      h("p", { class: "welcome-text" }, "Choose the folder that holds the store’s meta.db. Every line in it can then be searched, counted and grouped by its shape."),
      problem
        ? h("div", { class: "inline-error", role: "alert" },
          h("p", {}, sentence(problem.message ?? problem)),
          problem.path ? h("p", { class: "hint" }, problem.path) : null,
          engineMissing ? h("p", { class: "hint" }, "In a development checkout, run client/scripts/stage-engine.sh after building the engine.") : null)
        : null,
      h("div", { class: "state-actions" },
        h("button", { class: "primary", type: "button", onclick: ctx.chooseStore, disabled: engineMissing }, "Choose folder")),
      listOf(stores, "Recent"),
      listOf(samples, "Sample stores"),
    );
  }

  return { render, refresh() {} };
}
