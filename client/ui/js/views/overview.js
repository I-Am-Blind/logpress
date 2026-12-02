// Overview: what the store holds, how each service is doing over the chosen
// window, and what is worth attention in it.

import { h, fill } from "../dom.js";
import { state, setFilters, track, nextSeq } from "../state.js";
import { setStatus } from "../status.js";
import { closedBounds, answeredWindow, rangeLabel, rangeWords, nanosToMs, stamp, clock, sameDay, MINUTE } from "../lib/time.js";
import { int, dec, bytes, pct, perSecond, atLeast, sentence } from "../lib/format.js";
import { storeUnreadable, storeGone } from "../lib/errors.js";
import { statePanel, errorActions } from "../components/parts.js";

const KINDS = {
  "rate-shift": "Line rate moved",
  "error-rate": "Failures rose",
  path: "A new request path",
  "new-path": "A new request path",
  metric: "A metric drifted",
  "metric-drift": "A metric drifted",
};

export function createOverviewView(root, ctx) {
  const inner = h("div", { class: "overview" });
  root.append(inner);
  const lede = h("p", { class: "lede" });
  const facts = h("dl", { class: "facts" });
  const servicesNote = h("p", { class: "section-note" });
  const services = h("div", { class: "services" });
  const findingsNote = h("p", { class: "section-note" });
  const findings = h("ol", { class: "findings" });
  inner.append(
    lede,
    facts,
    h("section", { class: "section" }, h("div", { class: "section-head" }, h("h2", { class: "section-title" }, "Services"), servicesNote), services),
    h("section", { class: "section" }, h("div", { class: "section-head" }, h("h2", { class: "section-title" }, "Worth attention"), findingsNote), findings),
  );

  let seq = 0;

  function fact(figure, label, title) {
    return h("div", { class: "fact", title: title ?? null }, h("dt", { class: "sc" }, label), h("dd", { class: "fact-figure" }, figure));
  }

  function renderStats(st) {
    fill(lede, `${int(st.events)} lines, stored in ${bytes(st.db_bytes)}.`);
    fill(facts,
      fact(`${dec(st.ratio, 1)}×`, "Compression", "Unpacked lines divided by the bytes of the blocks that hold them"),
      fact(int(st.templates), "Shapes", "Distinct line shapes the store has seen"),
      fact(int(st.day_files), st.day_files === 1 ? "Day" : "Days", "Days with a file of their own"),
      fact(bytes(st.raw_bytes), "Unpacked", "The lines' size before they were stored"),
      fact(pct(st.trace_coverage ?? 0), "With a trace id", "Share of lines that carry a trace id"));
  }

  function openService(name, win) {
    setFilters({ service: name, range: win });
    ctx.go("logs");
  }

  /**
   * The rows and errors per service. The counters answer in whole minutes, so
   * the note names the minutes counted when they are wider than the window
   * asked for, and says when the counters do not reach back over all of it.
   */
  function renderRate(r, range, win, words) {
    const answered = answeredWindow(r);
    const lower = r.counters_cover_the_whole_range === false;
    const widened = range.preset !== "all" && answered !== null && (answered.from < win.from || answered.to > win.to);
    servicesNote.textContent = [
      widened
        ? `Counted over ${rangeLabel(answered.from, answered.to, { utc: state.utc })}, the whole minutes that hold ${words}.`
        : `Over ${words}.`,
      "Errors are lines at ERROR or above.",
      lower ? "The minute counters do not reach back over all of it, so each count is at least what is shown." : null,
    ].filter(Boolean).join(" ");
    const list = (r.services ?? []).slice().sort((a, b) => b.events - a.events);
    if (!list.length) {
      fill(services, h("p", { class: "quiet-note" }, `No lines in ${words}.`));
      return;
    }
    const worst = Math.max(...list.map((s) => s.error_fraction ?? 0), 1e-9);
    const row = (s, total = false) => {
      const track = h("span", { class: "rate-track" });
      const bar = h("span", { class: "rate-fill" });
      bar.style.width = `${Math.max(s.errors ? 2 : 0, ((s.error_fraction ?? 0) / worst) * 100)}%`;
      track.append(bar);
      const cells = [
        h("span", { class: "svc-name" }, s.service),
        h("span", { class: "right" }, atLeast(perSecond(s.per_second), lower)),
        h("span", { class: "right" }, atLeast(int(s.events), lower)),
        h("span", { class: "right" }, atLeast(int(s.errors), lower)),
        h("span", { class: "right" }, pct(s.error_fraction ?? 0)),
        total ? h("span") : track,
      ];
      return total
        ? h("div", { class: "svc-row svc-total", role: "row" }, cells)
        : h("button", { class: "svc-row", type: "button", title: `Show lines from ${s.service}`, onclick: () => openService(s.service, range) }, cells);
    };
    const seconds = Math.max(1, (r.minutes ?? 0) * 60);
    fill(services,
      h("div", { class: "svc-cols", "aria-hidden": "true" },
        h("span", { class: "sc" }, "Service"),
        h("span", { class: "sc right" }, "Lines/s"),
        h("span", { class: "sc right" }, "Lines"),
        h("span", { class: "sc right" }, "Errors"),
        h("span", { class: "sc right" }, "Error rate"),
        h("span")),
      list.map((s) => row(s)),
      list.length > 1
        ? row({ service: "All services", per_second: (r.events ?? 0) / seconds, events: r.events, errors: r.errors, error_fraction: r.events ? r.errors / r.events : 0 }, true)
        : null);
  }

  function when(f) {
    const a = nanosToMs(f.first_at_nanos);
    const b = nanosToMs(f.last_at_nanos);
    if (a === null) return "";
    const utc = state.utc;
    if (b === null || b === a) return stamp(a, { utc, millis: false });
    return sameDay(a, b, { utc }) ? `${stamp(a, { utc, millis: false })}–${clock(b, { utc, millis: false })}` : `${stamp(a, { utc, millis: false })} – ${stamp(b, { utc, millis: false })}`;
  }

  function renderFindings(list, range) {
    if (!list.length) {
      fill(findings, h("li", { class: "quiet-note finding-none" }, `Nothing stands out in ${rangeWords(range, { utc: state.utc })}.`));
      return;
    }
    fill(findings, list.map((f) => {
      const a = nanosToMs(f.first_at_nanos);
      const b = nanosToMs(f.last_at_nanos) ?? a;
      const svc = f.services ?? [];
      const title = `${KINDS[f.kind] ?? sentence(String(f.kind ?? "").replace(/-/g, " "))}${svc.length ? ` in ${svc.join(", ")}` : ""}`;
      const occurrences = f.occurrences > 1 ? `, ${int(f.occurrences)} times` : "";
      return h("li", {},
        h("button", {
          class: "finding", type: "button", title: "Show the lines around it",
          onclick: () => {
            if (a === null) return;
            setFilters({ service: svc.length === 1 ? svc[0] : "", range: { from: a - 15 * MINUTE, to: b + 15 * MINUTE } });
            ctx.go("logs");
          },
        },
        h("span", { class: "finding-score", title: "How strongly it stands out; higher ranks first" }, dec(f.score, 1)),
        h("span", { class: "finding-main" },
          h("span", { class: "finding-title" }, title),
          h("span", { class: "finding-evidence" }, sentence(f.evidence ?? "")),
          h("span", { class: "finding-meta" }, `${when(f)}${occurrences}`))));
    }));
  }

  function failed(el, err) {
    fill(el, h("p", { class: "field-error" }, sentence(err?.message ?? err)));
  }

  let panel = null;

  function showPanel(el) {
    panel?.remove();
    panel = el;
    if (el) root.append(el);
  }

  async function refresh() {
    if (!state.store) return;
    const my = (seq = nextSeq());
    const call = { owner: "overview", seq: my };
    const path = state.store.path;
    const range = state.filters.range;
    setStatus("Reading the store", []);
    const win = await ctx.currentWindow(range, call);
    if (my !== seq || !state.store) return;
    const req = { store: path, ...closedBounds(win) };
    const words = rangeWords(range, { utc: state.utc });
    servicesNote.textContent = `Over ${words}. Errors are lines at ERROR or above.`;
    findingsNote.textContent = `In ${words}, ranked. Each finding states its own arithmetic.`;
    showPanel(null);
    if (!lede.textContent) lede.textContent = "Reading the store";
    fill(services, h("p", { class: "quiet-note" }, "Counting"));
    fill(findings, h("li", { class: "quiet-note" }, "Looking"));

    // A folder that cannot be read as a store is one failure, not three: a
    // single panel says so and offers the way on.
    let unreadable = null;
    const failure = (el, err, also = () => {}) => {
      if (my !== seq) return;
      const msg = sentence(err?.message ?? err);
      if (storeUnreadable(msg)) {
        unreadable ??= msg;
        return;
      }
      also();
      failed(el, err);
    };
    const statsP = track(ctx.api.stats(path, call))
      .then((st) => {
        // The engine answers for a folder that has gone as if it held nothing.
        if (st?.exists === false) throw new Error(storeGone(path));
        return st;
      })
      .then(
        (st) => my === seq && renderStats(st),
        (err) => failure(facts, err, () => fill(lede, "The store's figures could not be read.")),
      );
    const rateP = track(ctx.api.rate(req, call)).then(
      (r) => my === seq && renderRate(r, range, win, words),
      (err) => failure(services, err),
    );
    const detectP = track(ctx.api.detect(req, call)).then(
      (list) => my === seq && renderFindings(list, range),
      (err) => failure(findings, err),
    );
    await Promise.all([statsP, rateP, detectP]);
    if (my !== seq) return;
    if (unreadable) {
      showPanel(statePanel({
        kind: "error", title: "The store could not be read.", text: unreadable,
        actions: errorActions(unreadable, { retry: refresh, chooseStore: ctx.chooseStore }),
      }));
      setStatus(unreadable, [], { error: true });
      return;
    }
    setStatus(`Overview of ${state.store.name}`, [words]);
  }

  return {
    refresh,
    /** Gives up the answers this view is waiting for, and stops their engine runs. */
    cancel() {
      seq = nextSeq();
      ctx.api.supersede({ owner: "overview", seq }).catch(() => {});
    },
  };
}
