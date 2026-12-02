// Trace: one request's spans as a waterfall, with the lines it wrote.

import { h, fill, icon } from "../dom.js";
import { statePanel, errorActions } from "../components/parts.js";
import { state, track, nextSeq } from "../state.js";
import { setStatus } from "../status.js";
import { resolveRange, rangeWords, toIso, nanosToMs, stamp, HOUR, EPOCH_ISO } from "../lib/time.js";
import { rows as layoutRows, span as traceSpan, lineCount, durationTicks } from "../lib/waterfall.js";
import { level, validTraceId } from "../lib/query.js";
import { firstLine } from "../lib/highlight.js";
import { int, nanos, sentence } from "../lib/format.js";

export function createTraceView(root, ctx) {
  const input = h("input", {
    class: "text-input mono", id: "trace-input", type: "text", placeholder: "32 hex characters", spellcheck: "false", autocomplete: "off",
    "aria-label": "Trace id",
  });
  const form = h("form", { class: "trace-form", novalidate: true },
    h("label", { class: "inline-field" }, h("span", { class: "sc" }, "Trace id"), input),
    h("button", { class: "primary", type: "submit" }, "Open trace"));
  const facts = h("p", { class: "trace-facts" });
  const note = h("p", { class: "trace-note" });
  const head = h("div", { class: "trace-head" }, form, facts, note);
  const fall = h("div", { class: "waterfall" });
  const body = h("div", { class: "logs-body" }, fall);
  root.append(head, body);

  let seq = 0;
  let report = null;
  let open = new Set();
  let panel = null;

  form.addEventListener("submit", (e) => {
    e.preventDefault();
    const id = input.value.trim();
    state.trace = { id, around: null };
    refresh();
  });

  function showPanel(el) {
    panel?.remove();
    panel = el;
    if (el) body.append(el);
  }

  function windowFor(t) {
    if (Number.isFinite(t?.around)) return { since: toIso(t.around - HOUR), until: toIso(t.around + HOUR), words: "the two hours around that line" };
    if (t?.everywhere) return { since: EPOCH_ISO, until: null, words: "all time" };
    const win = resolveRange(state.filters.range, Date.now(), state.store?.extent);
    return { since: win.since, until: win.until, words: rangeWords(state.filters.range, { utc: state.utc }) };
  }

  function draw() {
    // Times are stored to the millisecond, so a trace shorter than that is
    // drawn on a one-millisecond axis, not a scale of nanoseconds.
    const total = Math.max(traceSpan(report), 1_000_000);
    const all = layoutRows(report, (k) => open.has(k));
    const width = Math.max(200, fall.clientWidth - 300 - 24);
    const ticks = durationTicks(total, Math.max(2, Math.floor(width / 96)));
    const pctOf = (ns) => `${Math.max(0, Math.min(100, (ns / total) * 100))}%`;
    const grid = () => ticks.slice(1).map((t) => {
      const g = h("span", { class: "wf-grid" });
      g.style.left = pctOf(t);
      return g;
    });

    const scale = h("div", { class: "wf-scale" });
    ticks.forEach((t, i) => {
      const label = h("span", { class: `wf-scale-tick${i === 0 ? " first" : ""}${i === ticks.length - 1 && t / total > 0.9 ? " last" : ""}` }, i === 0 ? "0" : nanos(t));
      label.style.left = pctOf(t);
      scale.append(label);
    });

    const out = [h("div", { class: "wf-axis" }, h("span", { class: "sc wf-axis-label" }, "Span"), scale)];
    for (const r of all) {
      if (r.type === "span" || r.type === "loose") {
        const node = r.node;
        const isOpen = open.has(r.key);
        const name = h("span", { class: "wf-name" },
          r.lines ? h("span", { class: "wf-toggle" }, icon("chevron")) : h("span", { class: "wf-toggle" }),
          h("span", { class: "wf-span-name", title: [node?.name, node?.span_id, node?.root_because && sentence(node.root_because)].filter(Boolean).join("\n") },
            r.type === "loose" ? "Lines with no span" : node.kind === "unfinished" ? `span ${(node.span_id ?? "").slice(0, 8)}`.trim() : node.name),
          node?.service ? h("span", { class: "wf-service" }, node.service) : null);
        name.style.paddingLeft = `calc(var(--gutter) + ${r.depth * 12}px)`;
        const trackEl = h("div", { class: "wf-track" }, grid());
        if (r.type === "span") {
          const bar = h("span", { class: `wf-bar${r.open ? " open" : ""}${/error/i.test(node.status ?? "") ? " error" : ""}` });
          bar.style.left = pctOf(r.start);
          bar.style.width = `max(2px, ${Math.max(0, ((r.end - r.start) / total) * 100)}%)`;
          trackEl.append(bar);
          if (r.open) bar.title = "This span never finished: nothing recorded its end, so the bar runs to its last line";
          for (const l of node.lines ?? []) {
            const tick = h("span", { class: `wf-tick sev-${level(l.severity).cls}`, title: firstLine(l.body).line });
            tick.style.left = pctOf(l.offset_ns ?? 0);
            trackEl.append(tick);
          }
        }
        const row = h("div", {
          class: `wf-row span${isOpen ? "" : " closed"}`, role: "button", tabindex: r.lines ? "0" : "-1",
          "aria-expanded": r.lines ? String(isOpen) : null,
          title: r.lines ? `${int(r.lines)} ${r.lines === 1 ? "line" : "lines"}` : null,
        }, name, trackEl);
        const toggle = () => {
          if (!r.lines) return;
          if (open.has(r.key)) open.delete(r.key);
          else open.add(r.key);
          draw();
        };
        row.addEventListener("click", toggle);
        row.addEventListener("keydown", (e) => {
          if (e.key === "Enter" || e.key === " ") {
            e.preventDefault();
            e.stopPropagation();
            toggle();
          }
        });
        out.push(row);
      } else {
        const l = r.line;
        const lv = level(l.severity);
        const meta = h("span", { class: "wf-line-meta" },
          h("span", { class: "wf-offset" }, l.offset_ns ? `+${nanos(l.offset_ns)}` : "0"),
          h("span", { class: `row-sev sev-text-${lv.cls}` }, l.severity || lv.name));
        meta.style.paddingLeft = `calc(var(--gutter) + ${r.depth * 12}px)`;
        out.push(h("div", { class: "wf-row line" }, meta, h("span", { class: "wf-line-body", title: l.body }, firstLine(l.body).line)));
      }
    }
    fill(fall, out);
  }

  async function refresh() {
    if (!state.store) return;
    const t = state.trace;
    input.value = t?.id ?? "";
    if (!t?.id) {
      report = null;
      fill(facts);
      fill(note);
      fill(fall);
      showPanel(statePanel({ kind: "empty", title: "Enter a trace id, or open one from a line in Logs.", text: "A trace id is 32 hex characters; dashes are ignored." }));
      setStatus("No trace open", []);
      return;
    }
    if (!validTraceId(t.id)) {
      showPanel(statePanel({ kind: "error", title: "That is not a trace id.", text: "A trace id is 32 hex characters; dashes are ignored, so a traceparent or a UUID pastes in as it is." }));
      setStatus("No trace open", []);
      return;
    }
    const my = (seq = nextSeq());
    const call = { owner: "trace", seq: my };
    const w = windowFor(t);
    setStatus("Rebuilding the trace", []);
    try {
      const r = await track(ctx.api.waterfall({ store: state.store.path, traceId: t.id, since: w.since, until: w.until }, call));
      if (my !== seq) return;
      report = r;
      if (!r.counts?.rows) {
        fill(facts);
        fill(note);
        fill(fall);
        showPanel(statePanel({
          kind: "empty",
          title: `No line in ${w.words} carries this trace id.`,
          actions: t.everywhere ? [] : [{ label: "Look across all time", primary: true, run: () => { state.trace = { ...t, around: null, everywhere: true }; refresh(); } }],
        }));
        setStatus("No lines in this trace", []);
        return;
      }
      showPanel(null);
      const lines = lineCount(r);
      open = new Set(lines <= 80 ? layoutRows(r, () => false).filter((x) => x.lines).map((x) => x.key) : []);
      const started = nanosToMs(r.window?.start_unix_nano);
      const rebuilt = layoutRows(r, () => false).filter((x) => x.type === "span").length;
      const spans = r.counts.spans
        ? `${int(r.counts.spans)} ${r.counts.spans === 1 ? "span" : "spans"}`
        : `${int(rebuilt)} ${rebuilt === 1 ? "span" : "spans"} rebuilt from lines`;
      const took = r.window?.duration_ns ?? 0;
      fill(facts,
        h("span", {}, `${int(lines)} ${lines === 1 ? "line" : "lines"}`),
        h("span", {}, spans),
        h("span", {}, (r.services ?? []).join(", ") || "No service named"),
        h("span", {}, took >= 1_000_000 ? nanos(took) : "under 1 ms"),
        started ? h("span", {}, stamp(started, { utc: state.utc })) : null);
      const unfinished = (r.roots ?? []).some((n) => n.kind === "unfinished");
      fill(note, r.counts.spans === 0
        ? "No spans were stored for this trace, so each span here is rebuilt from the span id its lines carry. Their bars run to their last line."
        : unfinished
          ? "Some spans never finished; their bars run to their last line."
          : "");
      draw();
      setStatus(`Trace ${t.id.replace(/-/g, "").slice(0, 8)}`, [
        `${int(lines)} lines`,
        r.scan?.truncated ? h("span", { class: "error-text" }, "Stopped at the row limit: the tree may be incomplete") : null,
      ]);
    } catch (err) {
      if (my !== seq) return;
      fill(fall);
      const msg = sentence(err?.message ?? err);
      showPanel(statePanel({
        kind: "error", title: "The trace could not be rebuilt.", text: msg,
        actions: errorActions(msg, { chooseStore: ctx.chooseStore }),
      }));
      setStatus(sentence(err?.message ?? err), [], { error: true });
    }
  }

  new ResizeObserver(() => report && report.counts?.rows && draw()).observe(fall);

  return {
    refresh,
    /** Gives up the answer this view is waiting for, and stops its engine run. */
    cancel() {
      seq = nextSeq();
      ctx.api.supersede({ owner: "trace", seq }).catch(() => {});
    },
  };
}
