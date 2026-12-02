// Patterns: the shapes lines are printed from, most common first.
//
// Each shape is stored once and every line of it adds only its values, so
// this view is the store as the engine sees it.

import { h, fill, icon } from "../dom.js";
import { VirtualList } from "../components/list.js";
import { shapeEl, statePanel, errorActions } from "../components/parts.js";
import { state, setFilters, track, nextSeq } from "../state.js";
import { setStatus } from "../status.js";
import { resolveRange, rangeWords, windowBefore } from "../lib/time.js";
import { shapesRequest, narrowed, describe } from "../lib/query.js";
import { UNTEMPLATED } from "../lib/shape.js";
import { shapeChange } from "../lib/change.js";
import { int, pct, count, change, millis, sentence } from "../lib/format.js";

const TOP = 10;

export function createPatternsView(root, ctx) {
  const lede = h("p", { class: "lede" });
  const coverage = h("div", { class: "coverage", role: "list", "aria-label": "The ten most common shapes, by share of lines" });
  const filterInput = h("input", {
    class: "search-input mono", type: "text", placeholder: "Filter shapes", spellcheck: "false", autocomplete: "off",
  });
  const filterField = h("label", { class: "search" }, icon("search"), h("span", { class: "visually-hidden" }, "Filter shapes"), filterInput);
  const note = h("span", { class: "patterns-note" });
  const head = h("div", { class: "patterns-head" }, lede, coverage, h("div", { class: "patterns-tools" }, filterField, note));
  const cols = h("div", { class: "shape-cols", "aria-hidden": "true" },
    h("span", { class: "sc right" }, "Lines"),
    h("span", { class: "sc right" }, "Share"),
    h("span"),
    h("span", {
      class: "sc col-change",
      title: "Against the window before this one, of the same length and with the same filters. A change is named only where it is too large to be chance.",
    }, "Change"),
    h("span", { class: "sc" }, "Shape"));
  const listEl = h("div");
  const body = h("div", { class: "logs-body" }, listEl);
  root.append(head, cols, body);

  let seq = 0;
  let groups = [];
  let total = 0;
  let top = 1;
  // Each shape's lines in the window before (`a`) and in this one (`b`).
  let changes = new Map();
  // Why no change is shown, when the window has one before it.
  let changeNote = "";
  let panel = null;

  const list = new VirtualList(listEl, {
    rowHeight: 34,
    label: "Line shapes, most common first",
    render: renderRow,
    onActivate: (_, g) => g && ctx.narrowToShape(g.key),
  });

  function changeCell(key) {
    const c = changes.get(key);
    if (!c) return h("span", { class: "shape-change" });
    const counts = `${count(c.a, "line", "lines")} in the window before this one, ${int(c.b)} in this one`;
    const v = shapeChange(c.a, c.b);
    if (v.kind === "new") return h("span", { class: "shape-change new", title: `${counts}.` }, "New");
    if (v.kind === "change") return h("span", { class: "shape-change", title: `${counts}.` }, change(v.relative));
    return h("span", { class: "shape-change", title: `${counts}: no clear change.` });
  }

  function renderRow(el, g) {
    el.className = "shape-row";
    const track = h("span", { class: "share-track" });
    const bar = h("span", { class: "share-fill" });
    bar.style.width = `${Math.max(1, (g.n / top) * 100)}%`;
    track.append(bar);
    fill(el,
      h("span", { class: "shape-count right" }, int(g.n)),
      h("span", { class: "shape-share right" }, total ? pct(g.n / total) : ""),
      track,
      changeCell(g.key),
      shapeEl(g.key));
    el.title = "Show these lines";
  }

  function applyFilter() {
    const q = filterInput.value.trim().toLowerCase();
    const shown = q ? groups.filter((g) => g.key.toLowerCase().includes(q)) : groups;
    list.setItems(shown);
    const main = q ? `${int(shown.length)} of ${int(groups.length)} shapes contain “${filterInput.value.trim()}”.` : "Choose a shape to see its lines.";
    note.textContent = changeNote ? `${main} ${changeNote}` : main;
  }

  let pending = 0;
  filterInput.addEventListener("input", () => {
    cancelAnimationFrame(pending);
    pending = requestAnimationFrame(applyFilter);
  });
  filterInput.addEventListener("keydown", (e) => {
    if (e.key === "Escape" && filterInput.value) {
      e.preventDefault();
      e.stopPropagation();
      filterInput.value = "";
      applyFilter();
    } else if (e.key === "ArrowDown") {
      e.preventDefault();
      listEl.focus();
      list.move(1);
    }
  });

  function renderCoverage() {
    const shaped = groups.filter((g) => g.key !== UNTEMPLATED);
    const head10 = shaped.slice(0, TOP);
    const covered = head10.reduce((a, g) => a + g.n, 0);
    const rest = Math.max(0, total - covered);
    fill(coverage,
      head10.map((g, i) => {
        const seg = h("button", {
          class: `coverage-seg ${i === 0 ? "c0" : i % 2 ? "c1" : "c2"}`, type: "button", role: "listitem",
          title: `${pct(g.n / total)}: ${g.key}`, "aria-label": `${pct(g.n / total)} of lines: ${g.key}`,
          onclick: () => ctx.narrowToShape(g.key),
        });
        seg.style.flexGrow = String(g.n);
        return seg;
      }),
      (() => {
        if (!rest) return null;
        const r = h("span", { class: "coverage-rest", role: "listitem", title: `${pct(rest / total)} in every other shape` });
        r.style.flexGrow = String(rest);
        return r;
      })());
    return { shaped: shaped.length, covered };
  }

  function showPanel(el) {
    panel?.remove();
    panel = el;
    if (el) body.append(el);
  }

  async function refresh() {
    if (!state.store) return;
    const my = (seq = nextSeq());
    const call = { owner: "patterns", seq: my };
    const f = state.filters;
    const win = resolveRange(f.range, Date.now(), state.store.extent);
    listEl.classList.add("stale");
    setStatus("Counting shapes", []);
    if (!groups.length) lede.textContent = "Counting shapes";
    const t0 = performance.now();
    const shapesP = track(ctx.api.query(shapesRequest(state.store.path, f, win), call));
    // The change is the same count, with the same filters, over the window of
    // the same length just before this one. It is shown only where the store
    // holds all of that window, since a window it holds part of would count
    // short and make every shape look as if it rose.
    const before = f.range.preset === "all" ? null : windowBefore(win);
    const ext = state.store.extent;
    const compared = before !== null && ext !== null && ext.from <= before.from;
    changeNote = before !== null && !compared
      ? "No change is shown: the store does not hold all of the window before this one."
      : "";
    root.classList.toggle("no-change", !compared);
    const beforeP = compared
      ? track(ctx.api.query(shapesRequest(state.store.path, f, before), call)).catch(() => null)
      : Promise.resolve(null);
    try {
      const r = await shapesP;
      if (my !== seq) return;
      const s = r.summary ?? { groups: [], matched: 0 };
      groups = (s.groups ?? []).slice().sort((a, b) => b.n - a.n);
      state.shapes = groups.map((g) => g.key);
      total = s.matched ?? groups.reduce((a, g) => a + g.n, 0);
      top = groups[0]?.n || 1;
      changes = new Map();
      listEl.classList.remove("stale");
      const words = rangeWords(f.range, { utc: state.utc });
      if (!groups.length) {
        fill(lede, "No lines to group.");
        fill(coverage);
        list.setItems([]);
        note.textContent = "";
        showPanel(statePanel({
          kind: "empty",
          title: narrowed(f) ? `No lines ${describe(f)} in ${words}.` : `No lines in ${words}.`,
          actions: f.range.preset !== "all" ? [{ label: "Show all time", primary: true, run: () => setFilters({ range: { preset: "all" } }) }] : [],
        }));
        setStatus("No shapes", []);
        return;
      }
      showPanel(null);
      const { shaped, covered } = renderCoverage();
      const untemplated = groups.find((g) => g.key === UNTEMPLATED)?.n ?? 0;
      fill(lede,
        `${int(shaped)} ${shaped === 1 ? "shape makes" : "shapes make"} up ${int(total)} lines. `,
        shaped > TOP ? `The ten most common cover ${pct(covered / total)} of them.` : `Together they cover ${pct(covered / total)}.`);
      applyFilter();
      setStatus(`${int(shaped)} shapes`, [
        `${int(total)} lines ${narrowed(f) ? describe(f) : "in the window"}`,
        untemplated ? `${int(untemplated)} without a shape` : null,
        `counted in ${millis(s.elapsed_ms ?? performance.now() - t0)}`,
      ]);
    } catch (err) {
      if (my !== seq) return;
      listEl.classList.remove("stale");
      groups = [];
      list.setItems([]);
      fill(lede, "The shapes could not be counted.");
      fill(coverage);
      const msg = sentence(err?.message ?? err);
      showPanel(statePanel({
        kind: "error", title: "The shapes could not be counted.", text: msg,
        actions: errorActions(msg, { retry: refresh, chooseStore: ctx.chooseStore }),
      }));
      setStatus(sentence(err?.message ?? err), [], { error: true });
      return;
    }
    if (!compared) return;
    const prev = await beforeP;
    if (my !== seq) return;
    if (!prev) {
      changeNote = "No change is shown: the window before this one could not be counted.";
      root.classList.add("no-change");
      applyFilter();
      return;
    }
    const was = new Map((prev.summary?.groups ?? []).map((g) => [g.key, g.n]));
    changes = new Map(groups.map((g) => [g.key, { a: was.get(g.key) ?? 0, b: g.n }]));
    list.invalidate();
  }

  return {
    refresh,
    /** Gives up the answers this view is waiting for, and stops their engine runs. */
    cancel() {
      seq = nextSeq();
      ctx.api.supersede({ owner: "patterns", seq }).catch(() => {});
    },
    move: (d) => list.move(d),
    activate: () => list.activate(),
    escape() {
      if (filterInput.value) {
        filterInput.value = "";
        applyFilter();
        return true;
      }
      return false;
    },
  };
}
