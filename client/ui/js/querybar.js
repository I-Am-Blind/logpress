// The query bar: everything that narrows what the views show.

import { byId, h, fill } from "./dom.js";
import { state, setFilters, on } from "./state.js";
import { CHIPS, chipLit, pressChip } from "./lib/query.js";
import { resolveRange, formatUserTime, parseUserTime, rangeLabel } from "./lib/time.js";
import { shapeEl } from "./components/parts.js";

export function createQueryBar({ onPreset }) {
  const bar = byId("querybar");
  const search = byId("search");
  const presets = byId("presets");
  const rangeButton = byId("range-button");
  const popover = byId("range-popover");
  const from = byId("range-from");
  const to = byId("range-to");
  const hint = byId("range-hint");
  const rangeError = byId("range-error");
  const chips = byId("chips");
  const service = byId("service");
  const host = byId("host");
  const trace = byId("trace-id");
  const shapeBox = byId("shape-filter");
  const shapeText = byId("shape-filter-text");

  for (const c of CHIPS) {
    chips.append(h("button", {
      class: "chip", type: "button", "data-min": c.min, "aria-pressed": "false",
      title: `Show ${c.name} and above`,
      onclick: () => setFilters({ minSeverity: pressChip(c.min, state.filters.minSeverity) }),
    }, h("span", { class: `swatch sev-text-${c.cls}` }), c.name));
  }

  search.addEventListener("keydown", (e) => {
    if (e.key === "Enter") {
      e.preventDefault();
      setFilters({ text: search.value });
    } else if (e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      if (search.value || state.filters.text) {
        search.value = "";
        if (state.filters.text) setFilters({ text: "" });
      } else {
        search.blur();
      }
    }
  });

  presets.addEventListener("click", (e) => {
    const b = e.target.closest("[data-preset]");
    if (!b) return;
    onPreset?.();
    setFilters({ range: { preset: b.dataset.preset } });
  });

  function zoneHint() {
    if (state.utc) return "Times are UTC.";
    const zone = Intl.DateTimeFormat().resolvedOptions().timeZone;
    return `Times are in your zone${zone ? `, ${zone}` : ""}. End one with Z for UTC.`;
  }

  function openRange() {
    const win = resolveRange(state.filters.range, Date.now(), state.store?.extent);
    from.value = formatUserTime(win.from, { utc: state.utc });
    to.value = formatUserTime(win.to, { utc: state.utc });
    hint.textContent = zoneHint();
    rangeError.hidden = true;
    popover.hidden = false;
    rangeButton.setAttribute("aria-expanded", "true");
    from.focus();
    from.select();
  }

  function closeRange() {
    if (popover.hidden) return false;
    popover.hidden = true;
    rangeButton.setAttribute("aria-expanded", "false");
    return true;
  }

  rangeButton.addEventListener("click", () => (popover.hidden ? openRange() : closeRange()));
  byId("range-cancel").addEventListener("click", () => {
    closeRange();
    rangeButton.focus();
  });
  byId("range-form").addEventListener("submit", (e) => {
    e.preventDefault();
    const a = parseUserTime(from.value, { utc: state.utc });
    const b = parseUserTime(to.value, { utc: state.utc });
    let problem = null;
    if (a === null || b === null) problem = "Write each time as 2026-07-30 18:00, with seconds if you need them.";
    else if (a >= b) problem = "The start has to be before the end.";
    if (problem) {
      rangeError.textContent = problem;
      rangeError.hidden = false;
      return;
    }
    closeRange();
    onPreset?.();
    setFilters({ range: { from: a, to: b } });
  });

  service.addEventListener("change", () => setFilters({ service: service.value }));
  host.addEventListener("change", () => setFilters({ host: host.value }));

  trace.addEventListener("keydown", (e) => {
    if (e.key === "Enter") {
      e.preventDefault();
      setFilters({ traceId: trace.value.trim() });
    } else if (e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      if (trace.value || state.filters.traceId) {
        trace.value = "";
        if (state.filters.traceId) setFilters({ traceId: "" });
      } else {
        trace.blur();
      }
    }
  });
  trace.addEventListener("change", () => {
    if (trace.value.trim() !== state.filters.traceId) setFilters({ traceId: trace.value.trim() });
  });

  byId("shape-clear").addEventListener("click", () => setFilters({ shape: null }));

  document.addEventListener("pointerdown", (e) => {
    if (!popover.hidden && !popover.contains(e.target) && e.target !== rangeButton) closeRange();
  });

  function options(select, values) {
    const current = select.value;
    fill(select, h("option", { value: "" }, "Any"), values.map((v) => h("option", { value: v }, v)));
    select.value = values.includes(current) ? current : "";
    select.disabled = values.length === 0;
    select.closest(".inline-field").title = values.length === 0 ? "This store records none" : "";
  }

  function sync() {
    const f = state.filters;
    if (document.activeElement !== search) search.value = f.text;
    if (document.activeElement !== trace) trace.value = f.traceId;
    for (const b of presets.querySelectorAll("[data-preset]")) {
      b.setAttribute("aria-pressed", String(f.range.preset === b.dataset.preset));
    }
    const custom = Number.isFinite(f.range.from);
    rangeButton.textContent = custom ? rangeLabel(f.range.from, f.range.to, { utc: state.utc }) : "Custom";
    rangeButton.setAttribute("aria-pressed", String(custom));
    for (const b of chips.querySelectorAll(".chip")) {
      b.setAttribute("aria-pressed", String(chipLit(Number(b.dataset.min), f.minSeverity)));
    }
    service.value = f.service;
    host.value = f.host;
    shapeBox.hidden = !f.shape;
    if (f.shape) fill(shapeText, shapeEl(f.shape));
  }

  function syncStore() {
    options(service, state.store?.services ?? []);
    options(host, state.store?.hosts ?? []);
  }

  /** Which parts apply: "full" for Logs and Patterns, "time" for Overview, "none" otherwise. */
  function setMode(mode) {
    bar.hidden = mode === "none";
    byId("search-field").hidden = mode !== "full";
    byId("qb-filters").hidden = mode !== "full";
    if (mode === "none") closeRange();
  }

  on("filters", sync);
  on("zone", sync);

  return {
    sync,
    syncStore,
    setMode,
    closeRange,
    focusSearch() {
      if (bar.hidden || byId("search-field").hidden) return false;
      search.focus();
      search.select();
      return true;
    },
  };
}
