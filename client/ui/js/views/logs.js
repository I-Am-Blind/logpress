// Logs: the volume chart, the newest matching lines, and one line in full.

import { h, clear, fill, icon, copyText } from "../dom.js";
import { VirtualList } from "../components/list.js";
import { VolumeChart } from "../components/chart.js";
import { statePanel, errorActions } from "../components/parts.js";
import { state, setFilters, setLimit, track, nextSeq } from "../state.js";
import { setStatus } from "../status.js";
import {
  engineWidth, barWidth, parseEngineTime, clock, day, stamp, sameDay, rangeWords, HOUR,
} from "../lib/time.js";
import { rowsRequest, chartRequests, rowLevel, level, narrowed, describe, needle as needleText } from "../lib/query.js";
import { segments, firstLine } from "../lib/highlight.js";
import { linesOfShape, longestLiteral } from "../lib/shape.js";
import { int, millis, count, sentence } from "../lib/format.js";

const STEPS = [1_000, 10_000, 100_000];
const SKIP = new Set(["time", "severity", "severity_number", "body", "trace_id", "span_id", "host"]);

export function createLogsView(root, ctx) {
  const chartEl = h("section", { class: "chart", "aria-label": "Lines over time" });
  const listEl = h("div", { class: "list" });
  const detailEl = h("aside", { class: "detail", hidden: true, "aria-label": "The selected line" });
  const body = h("div", { class: "logs-body" }, listEl, detailEl);
  root.append(chartEl, body);

  let seq = 0;
  let rows = [];
  // How many of the rows listed for a shape also fit a more specific one.
  let elsewhere = 0;
  let needle = "";
  let withDate = false;
  let panel = null;
  const history = [];

  const list = new VirtualList(listEl, {
    rowHeight: 22,
    label: "Log lines, newest first",
    render: renderRow,
    onActivate: (i) => openDetail(i),
    onSelect: (i) => {
      if (!detailEl.hidden) renderDetail(rows[i]);
    },
  });

  const chart = new VolumeChart(chartEl, {
    onZoom: (from, to) => {
      history.push(state.filters.range);
      setFilters({ range: { from, to } });
    },
    onZoomOut: () => {
      if (!history.length) return;
      setFilters({ range: history.pop() });
    },
  });

  function renderRow(el, row) {
    el.className = "row";
    clear(el);
    const lv = rowLevel(row);
    if (lv.min >= 13) el.append(h("span", { class: `row-mark sev-mark-${lv.cls}` }));
    const t = parseEngineTime(row.time);
    const utc = state.utc;
    el.append(h("span", { class: "row-time" }, t === null ? row.time : withDate ? `${day(t, { utc })} ${clock(t, { utc })}` : clock(t, { utc })));
    el.append(h("span", { class: `row-sev sev-text-${lv.cls}` }, row.severity || lv.name));
    const { line, more } = firstLine(row.body);
    const text = h("span", { class: "row-body" });
    for (const seg of segments(line, needle)) text.append(seg.hit ? h("mark", {}, seg.text) : seg.text);
    el.append(text);
    if (more) el.append(h("span", { class: "row-more" }, `+${more} ${more === 1 ? "line" : "lines"}`));
  }

  function openDetail(i) {
    if (!rows[i]) return;
    detailEl.hidden = false;
    renderDetail(rows[i]);
  }

  function closeDetail() {
    if (detailEl.hidden) return false;
    detailEl.hidden = true;
    listEl.focus();
    return true;
  }

  function copyButton(label, text) {
    const b = h("button", { class: "quiet", type: "button" }, label);
    b.addEventListener("click", async () => {
      const ok = await copyText(text());
      b.textContent = ok ? "Copied" : "Could not copy";
      setTimeout(() => (b.textContent = label), 1400);
    });
    return b;
  }

  function renderDetail(row) {
    if (!row) return;
    const lv = rowLevel(row);
    const t = parseEngineTime(row.time);
    const fields = [];
    const field = (label, value, { mono = false } = {}) => {
      fields.push(h("dt", { class: "sc" }, label), h("dd", { class: mono ? "mono" : null }, value));
    };
    if (t !== null) {
      field("Local time", stamp(t));
      field("UTC", `${stamp(t, { utc: true })}`);
    } else {
      field("Time", row.time);
    }
    field("Severity", row.severity_number ? `${row.severity} (${row.severity_number})` : row.severity);
    if (row.trace_id) {
      field("Trace id", h("button", {
        class: "link-button mono", type: "button", title: "Open this trace",
        onclick: () => ctx.openTrace(row.trace_id, t),
      }, row.trace_id));
    }
    if (row.span_id) field("Span id", row.span_id, { mono: true });
    if (row.host) field("Host", row.host);
    for (const [k, v] of Object.entries(row)) {
      if (!SKIP.has(k)) field(k.replace(/_/g, " "), typeof v === "string" ? v : JSON.stringify(v), { mono: true });
    }
    fill(detailEl,
      h("div", { class: "detail-head" },
        h("span", { class: `row-sev sev-text-${lv.cls}` }, row.severity || lv.name),
        h("span", { class: "detail-time" }, t === null ? row.time : stamp(t, { utc: state.utc })),
        h("button", { class: "icon-button detail-close", type: "button", title: "Close (Esc)", onclick: closeDetail },
          icon("close"), h("span", { class: "visually-hidden" }, "Close"))),
      h("pre", { class: "detail-body" }, row.body ?? ""),
      h("dl", { class: "fields" }, fields),
      h("div", { class: "detail-actions" },
        copyButton("Copy line", () => row.body ?? ""),
        copyButton("Copy as JSON", () => JSON.stringify(row)),
        row.trace_id ? h("button", { class: "quiet", type: "button", onclick: () => ctx.openTrace(row.trace_id, t) }, "Open trace") : null,
      ),
    );
  }

  function showPanel(el) {
    panel?.remove();
    panel = el;
    if (el) body.append(el);
  }

  function emptyPanel(win, fetched) {
    const f = state.filters;
    const ext = state.store?.extent;
    const words = rangeWords(f.range, { utc: state.utc });
    const actions = [];
    let title;
    let text = null;
    const outside = ext && (ext.to < win.from || ext.from > win.to);
    if (f.shape && fetched > 0) {
      // The engine found lines with the shape's text; none of them fit it.
      const next = STEPS.find((n) => n > state.limit);
      title = `None of the newest ${int(fetched)} lines with this text fit the shape.`;
      text = `They contain “${needleText(f)}” but are set differently.`;
      if (next) actions.push({ label: `Look through ${int(next)}`, primary: true, run: () => setLimit(next) });
      actions.push({ label: "Show every shape", run: () => setFilters({ shape: null }) });
    } else if (outside) {
      title = `No lines in ${words}.`;
      text = `This store holds lines from ${stamp(ext.from, { utc: state.utc, millis: false })} to ${stamp(ext.to, { utc: state.utc, millis: false })}.`;
      actions.push({ label: "Show the last hour of data", primary: true, run: () => setFilters({ range: { from: ext.to - HOUR, to: ext.to + 1 } }) });
      actions.push({ label: "Show all time", run: () => setFilters({ range: { preset: "all" } }) });
    } else if (narrowed(f)) {
      title = `No lines ${describe(f)} in ${words}.`;
      actions.push({
        label: "Clear filters",
        primary: true,
        run: () => setFilters({ text: "", shape: null, minSeverity: null, service: "", host: "", traceId: "" }),
      });
      if (f.range.preset !== "all") actions.push({ label: "Show all time", run: () => setFilters({ range: { preset: "all" } }) });
    } else {
      title = `No lines in ${words}.`;
      if (f.range.preset !== "all") actions.push({ label: "Show all time", primary: true, run: () => setFilters({ range: { preset: "all" } }) });
    }
    return statePanel({ kind: "empty", title, text, actions });
  }

  function errorPanel(err) {
    const msg = sentence(err?.message ?? String(err));
    const first = /trace id/i.test(msg) && state.filters.traceId
      ? { label: "Clear the trace id", run: () => setFilters({ traceId: "" }) }
      : null;
    const actions = errorActions(msg, { retry: () => refresh(), chooseStore: ctx.chooseStore, first });
    return statePanel({ kind: "error", title: "The search did not run.", text: msg, actions });
  }

  function toMs(hist) {
    return (hist ?? []).map((b) => ({ t: parseEngineTime(b.t), n: b.n })).filter((b) => b.t !== null);
  }

  function updateStatus({ summary, roundTrip, partial }) {
    const f = state.filters;
    const extra = [];
    let main;
    if (summary) {
      const lit = !f.text && f.shape ? longestLiteral(f.shape) : null;
      main = lit
        ? `${int(summary.matched)} ${summary.matched === 1 ? "line contains" : "lines contain"} “${lit}”`
        : `${count(summary.matched, "line", "lines")} matched`;
    } else {
      main = "Counting";
    }
    if (rows.length) {
      extra.push(f.shape ? `${int(rows.length)} of the newest fit the shape` : `newest ${int(rows.length)} listed`);
    }
    if (f.shape && elsewhere) {
      extra.push(h("span", {
        title: "The engine counts a line under the most specific shape it fits, so it has probably counted these under that other shape.",
      }, `${int(elsewhere)} of them also fit a more specific shape`));
    }
    const next = STEPS.find((n) => n > state.limit);
    if (summary && next && summary.matched > state.limit && rows.length >= Math.min(state.limit, summary.matched) - 1) {
      extra.push(h("button", { class: "link-button", type: "button", onclick: () => setLimit(next) }, `List ${int(next)}`));
    }
    if (Number.isFinite(roundTrip)) extra.push(`answered in ${millis(roundTrip)}`);
    if (partial) extra.push(h("span", { class: "error-text" }, `${int(partial.blocks_skipped ?? 0)} unreadable blocks skipped`));
    setStatus(main, extra);
  }

  async function refresh() {
    if (!state.store) return;
    const f = state.filters;
    const my = (seq = nextSeq());
    const call = { owner: "logs", seq: my };
    listEl.classList.add("stale");
    setStatus("Searching", []);
    const win = await ctx.currentWindow(f.range, call);
    if (my !== seq || !state.store) return;
    const span = win.to - win.from;
    const eng = engineWidth(span);
    const barMs = barWidth(span, eng.ms, Math.max(24, Math.floor((chartEl.clientWidth || 1200) / 4)));
    const utc = state.utc;
    // Only what the person typed is marked; a shape's fixed text is in every
    // row it lists, so marking it would say nothing.
    needle = f.text;
    withDate = !sameDay(win.from, win.to - 1, { utc });
    listEl.classList.toggle("with-date", withDate);
    chart.set({ from: win.from, to: win.to, barMs, layers: null, failed: false, utc, zoomed: Number.isFinite(f.range.from) && history.length > 0 });

    const t0 = performance.now();
    const { base, layers: layerReqs } = chartRequests(state.store.path, f, win, eng.width);
    const rowsP = track(ctx.api.query(rowsRequest(state.store.path, f, win, state.limit), call));
    const baseP = track(ctx.api.query(base, call));
    // Awaited below unless the rows fail first or a newer refresh starts; a
    // rejection left behind then is expected, not unhandled.
    baseP.catch(() => {});
    let summary = null;
    let roundTrip;
    let partial = null;

    try {
      const r = await rowsP;
      if (my !== seq) return;
      roundTrip = performance.now() - t0;
      partial = r.partial;
      ({ rows, elsewhere } = f.shape ? linesOfShape(f.shape, r.rows, state.shapes) : { rows: r.rows, elsewhere: 0 });
      list.setItems(rows);
      listEl.classList.remove("stale");
      detailEl.hidden = true;
      showPanel(rows.length ? null : emptyPanel(win, r.rows.length));
      updateStatus({ summary, roundTrip, partial });
    } catch (err) {
      if (my !== seq) return;
      rows = [];
      elsewhere = 0;
      list.setItems([]);
      listEl.classList.remove("stale");
      showPanel(errorPanel(err));
      setStatus(sentence(err?.message ?? String(err)), [], { error: true });
      chart.set({ layers: null, failed: true });
      return;
    }

    try {
      const b = await baseP;
      if (my !== seq) return;
      summary = b.summary ?? { matched: rows.length, histogram: [], groups: [] };
      const all = toMs(summary.histogram);
      const min = f.minSeverity ?? 0;
      const layers = { all };
      if (min >= 13) layers.warnUp = all;
      if (min >= 17) layers.errorUp = all;
      chart.set({ layers });
      updateStatus({ summary, roundTrip, partial });
      const warned = (summary.groups ?? []).some((g) => level(g.key).min >= 13 && g.n > 0);
      if (!layerReqs.length || !warned) return;
      const res = await Promise.all(layerReqs.map((l) => track(ctx.api.query(l.request, call))));
      if (my !== seq) return;
      layerReqs.forEach((l, k) => {
        layers[l.name] = toMs(res[k].summary?.histogram);
      });
      chart.set({ layers: { ...layers } });
    } catch (err) {
      if (my !== seq) return;
      chart.set({ layers: null, failed: true });
      setStatus(rows.length ? `newest ${int(rows.length)} listed` : "No lines", [
        h("span", { class: "error-text" }, `The chart could not be counted: ${err?.message ?? err}`),
      ]);
    }
  }

  return {
    refresh,
    /** Gives up the answers this view is waiting for, and stops their engine runs. */
    cancel() {
      seq = nextSeq();
      ctx.api.supersede({ owner: "logs", seq }).catch(() => {});
    },
    rerender() {
      list.invalidate();
      if (!detailEl.hidden && list.selected >= 0) renderDetail(rows[list.selected]);
    },
    move: (d) => list.move(d),
    activate: () => list.activate(),
    escape: () => closeDetail(),
    focus: () => listEl.focus(),
    canZoomOut: () => history.length > 0,
    clearHistory: () => {
      history.length = 0;
    },
    debugSelect(i) {
      list.select(i);
      openDetail(i);
    },
  };
}
