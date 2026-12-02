// The browser preview's backend: the same calls as the app, answered from
// fixtures captured from the real engine (scripts/capture-fixtures.mjs).
//
// Each fixture store is one window of a real store. Within it, the mock
// filters the captured lines by time, text, severity and trace id, and serves
// the captured counts for the chart, so the interface behaves as it would.
// It does not filter by service or host, because the engine's rows do not
// carry them.

import { ENGINE_WIDTHS, parseEngineTime, toIso } from "./lib/time.js";
import { level } from "./lib/query.js";

const NOT_A_STORE = "This folder is not a logpress store. A store folder holds a file called meta.db.";

export function createMock() {
  // `?rows=N` repeats the captured lines up to N, to try the list at scale.
  const repeat = Number(new URLSearchParams(globalThis.location?.search ?? "").get("rows")) || 0;
  const cache = new Map();
  const load = (path) => {
    if (!cache.has(path)) {
      cache.set(
        path,
        fetch(path).then((r) => {
          if (!r.ok) throw new Error(`The preview has no fixture at ${path}.`);
          return r.json();
        }),
      );
    }
    return cache.get(path);
  };
  const index = () => load("fixtures/index.json");
  const nameOf = (store) => String(store ?? "").split("/").filter(Boolean).pop() ?? "";
  const fx = (store, file) => load(`fixtures/${nameOf(store)}/${file}`);
  const wait = (lo, hi) => new Promise((r) => setTimeout(r, lo + Math.random() * (hi - lo)));
  let chosen = 0;

  async function known(store) {
    const i = await index();
    const entry = i.stores.find((s) => s.name === nameOf(store));
    if (!entry) throw new Error(NOT_A_STORE);
    return entry;
  }

  function bounds(req) {
    const since = req.since ? parseEngineTime(req.since) ?? 0 : 0;
    const until = req.until ? parseEngineTime(req.until) ?? Infinity : Infinity;
    return { since, until };
  }

  async function overlaps(req) {
    const entry = await known(req.store);
    const { since, until } = bounds(req);
    return parseEngineTime(entry.extent.until) >= since && parseEngineTime(entry.extent.since) < until;
  }

  function widthMs(width) {
    return ENGINE_WIDTHS.find((w) => w.width === width)?.ms ?? null;
  }

  function bucketRows(rows, ms) {
    const by = new Map();
    for (const r of rows) {
      const t = Math.floor(parseEngineTime(r.time) / ms) * ms;
      by.set(t, (by.get(t) ?? 0) + 1);
    }
    return [...by.entries()].sort((a, b) => a[0] - b[0]).map(([t, n]) => ({ t: toIso(t), n }));
  }

  function severityGroups(rows) {
    const by = new Map();
    for (const r of rows) by.set(r.severity, (by.get(r.severity) ?? 0) + 1);
    return [...by.entries()].sort((a, b) => b[1] - a[1]).map(([key, n]) => ({ key, n }));
  }

  async function query(req) {
    await known(req.store);
    await wait(90, 240);
    const rows = await fx(req.store, "rows.json");
    const hist = await fx(req.store, "histogram.json");
    const { since, until } = bounds(req);
    const trace = req.traceId ? req.traceId.replace(/-/g, "").trim().toLowerCase() : null;
    if (trace !== null && !/^[0-9a-f]{32}$/.test(trace)) {
      throw new Error(`a trace id is 32 hex characters (got ${trace.replace(/[^0-9a-f]/g, "").length} usable of "${req.traceId}")`);
    }
    const min = req.minSeverity ?? 0;
    const source = repeat > rows.length ? Array.from({ length: repeat }, (_, i) => rows[i % rows.length]) : rows;
    const hits = source.filter((r) => {
      const t = parseEngineTime(r.time);
      if (t < since || t >= until) return false;
      if (req.contains && !String(r.body).includes(req.contains)) return false;
      if (min && (r.severity_number ?? level(r.severity).min) < min) return false;
      if (trace && r.trace_id !== trace) return false;
      return true;
    });
    const ordered = req.order === "asc" ? hits.slice().reverse() : hits;
    const out = { rows: ordered.slice(0, req.limit ?? 100), summary: null, partial: null };
    if (!req.histogram && !req.groupBy) return out;

    const filtered = Boolean(req.contains || trace);
    const summary = {
      v: 1, matched: 0, emitted: out.rows.length, scanned: 0, blocks_decoded: 0, blocks_from_cache: 0,
      blocks_pruned: 0, elapsed_ms: Math.round(30 + Math.random() * 90), first_result_ms: null,
      bucket_ns: (widthMs(req.histogram) ?? 0) * 1e6, histogram: [], groups: [],
    };
    if (filtered) {
      summary.matched = hits.length;
      if (req.histogram) summary.histogram = bucketRows(hits, widthMs(req.histogram));
      if (req.groupBy === "severity") summary.groups = severityGroups(hits);
      if (req.groupBy === "template") {
        const shapes = await fx(req.store, "shapes.json");
        const needle = req.contains ?? "";
        summary.groups = shapes.groups
          .filter(([key]) => key.includes(needle) || needle.includes(key.split("<")[0].trim() || "\u0000"))
          .map(([key, n]) => ({ key, n }));
        summary.matched = summary.groups.reduce((a, g) => a + g.n, 0) || hits.length;
      }
      return { ...out, summary };
    }

    const layer = min >= 17 ? "errorUp" : min >= 13 ? "warnUp" : "all";
    const want = widthMs(req.histogram) ?? hist.bucket_ms;
    const by = new Map();
    let matched = 0;
    hist.layers[layer].forEach((n, i) => {
      const t = hist.start_ms + i * hist.bucket_ms;
      if (!n || t + hist.bucket_ms <= since || t >= until) return;
      matched += n;
      const key = Math.floor(t / want) * want;
      by.set(key, (by.get(key) ?? 0) + n);
    });
    summary.matched = matched;
    if (req.histogram) {
      summary.histogram = [...by.entries()].sort((a, b) => a[0] - b[0]).map(([t, n]) => ({ t: toIso(t), n }));
    }
    if (req.groupBy === "severity") {
      // Scale the window's severity split to the part of it asked for.
      const k = hist.matched ? matched / (layer === "all" ? hist.matched : sumOf(hist.layers[layer])) : 0;
      summary.groups = hist.severities
        .filter((g) => level(g.key).min >= min)
        .map((g) => ({ key: g.key, n: Math.round(g.n * k) }));
    }
    if (req.groupBy === "template") {
      const shapes = await fx(req.store, "shapes.json");
      summary.groups = shapes.groups.map(([key, n]) => ({ key, n }));
      summary.matched = shapes.matched;
    }
    return { ...out, summary };
  }

  const sumOf = (a) => a.reduce((x, y) => x + y, 0);

  async function waterfallFromRows(req) {
    const rows = await fx(req.store, "rows.json");
    const id = req.traceId.replace(/-/g, "").trim().toLowerCase();
    const mine = rows.filter((r) => r.trace_id === id).slice().reverse();
    if (!mine.length) {
      return {
        trace_id: id, window: { start_unix_nano: 0, end_unix_nano: 0, duration_ns: 0 }, services: [],
        counts: { rows: 0, spans: 0, log_lines: 0, span_events: 0, links: 0, services: 0, depth: 0 },
        roots: [], loose_lines: [], findings: {},
      };
    }
    const t0 = parseEngineTime(mine[0].time);
    const spans = new Map();
    for (const r of mine) {
      const key = r.span_id ?? "";
      if (!spans.has(key)) spans.set(key, []);
      spans.get(key).push(r);
    }
    const line = (r) => ({
      kind: "log", time_unix_nano: parseEngineTime(r.time) * 1e6, offset_ns: (parseEngineTime(r.time) - t0) * 1e6,
      severity: r.severity, service: "", body: r.body, span_id: r.span_id,
    });
    const roots = [...spans.entries()].filter(([k]) => k).map(([k, rs]) => ({
      kind: "unfinished", name: `span ${k}`, service: "", span_id: k,
      start_unix_nano: parseEngineTime(rs[0].time) * 1e6, offset_ns: (parseEngineTime(rs[0].time) - t0) * 1e6,
      root_because: "no span was stored for this trace at all: either the request died before one finished, or nothing here exports spans",
      lines: rs.map(line), children: [],
    }));
    const last = parseEngineTime(mine[mine.length - 1].time);
    return {
      trace_id: id,
      window: { start_unix_nano: t0 * 1e6, end_unix_nano: last * 1e6, duration_ns: (last - t0) * 1e6 },
      services: [],
      counts: { rows: mine.length, spans: 0, log_lines: mine.length, span_events: 0, links: 0, services: 0, depth: 1 },
      roots, loose_lines: (spans.get("") ?? []).map(line), findings: {},
    };
  }

  return {
    async engineInfo() {
      const i = await index();
      const stats = await fx(i.stores[0].name, "stats.json");
      return { path: "the browser preview, answering from fixtures", version: stats.version };
    },
    async sampleStores() {
      const i = await index();
      return i.stores.map((s) => ({ path: `fixtures/${s.name}`, name: s.name, label: s.label }));
    },
    async chooseStore() {
      const i = await index();
      chosen = (chosen + 1) % i.stores.length;
      return `fixtures/${i.stores[chosen].name}`;
    },
    async checkStore(store) {
      await known(store);
    },
    query,
    async facets(req) {
      await known(req.store);
      await wait(30, 80);
      if (req.field !== "service" && req.field !== "host") throw new Error(`A facet must be one of service, host, not "${req.field}".`);
      return fx(req.store, `facets-${req.field}.json`);
    },
    async stats(store) {
      await known(store);
      await wait(40, 120);
      return fx(store, "stats.json");
    },
    async rate(req) {
      await wait(60, 160);
      if (!(await overlaps(req))) {
        return { since: req.since, until: req.until, minutes: 0, events: 0, errors: 0, error_severity: 17, counters_cover_the_whole_range: true, raw_still_here: true, services: [] };
      }
      return fx(req.store, "rate.json");
    },
    async detect(req) {
      await wait(120, 300);
      return (await overlaps(req)) ? fx(req.store, "detect.json") : [];
    },
    async supersede() {},
    async waterfall(req) {
      const entry = await known(req.store);
      await wait(60, 160);
      const id = String(req.traceId ?? "").replace(/-/g, "").trim().toLowerCase();
      if (!/^[0-9a-f]{32}$/.test(id)) throw new Error(`a trace id is 32 hex characters (got ${id.length} usable of "${req.traceId}")`);
      if (entry.traces.includes(id)) return fx(req.store, `waterfall-${id}.json`);
      return waterfallFromRows({ ...req, traceId: id });
    },
  };
}
