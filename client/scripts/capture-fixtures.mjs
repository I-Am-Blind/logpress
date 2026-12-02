#!/usr/bin/env node
// Captures the browser preview's fixtures from the real engine.
//
//   node client/scripts/capture-fixtures.mjs [--engine PATH] [--data-root DIR]
//
// The engine defaults to LOGPRESS_BIN, then target/release/logpress; the
// stores to bench/data. Each fixture store is one real window of a bench
// store, answered by the engine with its result cache off, so nothing is
// written into the store. Large answers are stored compactly and expanded
// back to the engine's shape by ui/js/mock.js.

import { execFileSync } from "node:child_process";
import { mkdirSync, rmSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { engineWidth, parseEngineTime } from "../ui/js/lib/time.js";

const here = dirname(fileURLToPath(import.meta.url));
const client = resolve(here, "..");
const repo = resolve(client, "..");
const outRoot = join(client, "ui", "fixtures");

function flag(name) {
  const i = process.argv.indexOf(name);
  return i > 0 ? process.argv[i + 1] : undefined;
}

const engine = flag("--engine") ?? process.env.LOGPRESS_BIN ?? join(repo, "target", "release", "logpress");
const dataRoot = flag("--data-root") ?? join(repo, "bench", "data");

const STORES = [
  {
    name: "spark3m-store",
    label: "Spark, 3 million lines",
    window: { since: "2023-11-14T22:13:00Z", until: "2023-11-14T23:04:00Z" },
    traces: [],
  },
  {
    name: "corpus30-store",
    label: "Ten services, six hours",
    window: { since: "2026-07-30T18:00:00Z", until: "2026-07-31T00:00:00Z" },
    traces: ["7547f26f8ac00ff97122b36934170385", "0a83a14f9ce32e64e9ba68de7d6934c8"],
  },
];

function run(store, args) {
  return execFileSync(engine, [`--data=${join(dataRoot, store)}`, ...args], {
    env: { ...process.env, LOGPRESS_QUERY_CACHE: "0" },
    maxBuffer: 256 * 1024 * 1024,
    encoding: "utf8",
    stdio: ["ignore", "pipe", "ignore"],
  });
}

const lines = (text) => text.split("\n").filter((l) => l.trim()).map((l) => JSON.parse(l));

function query(store, args) {
  const all = lines(run(store, ["query", ...args, "--json"]));
  const summary = all.find((o) => o._summary)?._summary ?? null;
  return { rows: all.filter((o) => !o._summary && !o._partial), summary };
}

function capture({ name, label, window, traces }) {
  const dir = join(outRoot, name);
  mkdirSync(dir, { recursive: true });
  const w = [`--since=${window.since}`, `--until=${window.until}`];
  const write = (file, value) => writeFileSync(join(dir, file), `${JSON.stringify(value)}\n`);

  // The newest lines, plus the newest warnings and errors, so filtering by
  // severity in the preview still lists something.
  const newest = query(name, [...w, "--order=desc", "--limit=400"]).rows;
  const warns = query(name, [...w, "--order=desc", "--limit=600", "--min-severity=13"]).rows
    .filter((r) => r.severity_number < 17).slice(0, 120);
  const errors = query(name, [...w, "--order=desc", "--limit=120", "--min-severity=17"]).rows;
  const traced = traces.flatMap((id) => query(name, [...w, "--order=desc", "--limit=200", `--trace-id=${id}`]).rows);
  // A few lines from across the window, so a zoomed preview still lists some.
  const startMs = Date.parse(window.since);
  const spanAll = Date.parse(window.until) - startMs;
  const sampled = Array.from({ length: 12 }, (_, i) => new Date(startMs + ((i + 1) * spanAll) / 13).toISOString())
    .flatMap((until) => query(name, [`--since=${window.since}`, `--until=${until}`, "--order=desc", "--limit=15"]).rows);
  const seen = new Set();
  const rows = [...newest, ...warns, ...errors, ...traced, ...sampled]
    .filter((r) => {
      const k = JSON.stringify(r);
      if (seen.has(k)) return false;
      seen.add(k);
      return true;
    })
    .sort((a, b) => (a.time < b.time ? 1 : a.time > b.time ? -1 : 0));
  write("rows.json", rows);

  // The window's own first and last line: what "All" draws in the preview.
  const first = query(name, [...w, "--order=asc", "--limit=1"]).rows[0];
  const last = newest[0];
  const firstMs = parseEngineTime(first.time);
  const lastMs = parseEngineTime(last.time);

  for (const field of ["service", "host"]) {
    const f = JSON.parse(run(name, ["facets", `--field=${field}`, ...w, "--limit=200", "--json"]));
    f.coverage.counted = {
      ...f.coverage.counted,
      since: first.time,
      until: last.time,
      since_ns: firstMs * 1e6,
      until_ns: lastMs * 1e6,
    };
    delete f.stats;
    write(`facets-${field}.json`, f);
  }

  write("stats.json", JSON.parse(run(name, ["stats", "--json"])));

  // Histograms at the width the app asks for this window, as dense counts
  // from the first bucket: the engine omits empty buckets, the fixture keeps
  // zeros so it stays a plain array.
  const spanMs = Date.parse(window.until) - Date.parse(window.since);
  const { width, ms: bucketMs } = engineWidth(spanMs);
  const start = Math.floor(Date.parse(window.since) / bucketMs) * bucketMs;
  const n = Math.ceil((Date.parse(window.until) - start) / bucketMs);
  const dense = (hist) => {
    const counts = new Array(n).fill(0);
    for (const b of hist) {
      const i = Math.floor((parseEngineTime(b.t) - start) / bucketMs);
      if (i >= 0 && i < n) counts[i] += b.n;
    }
    return counts;
  };
  const base = query(name, [...w, "--limit=0", `--histogram=${width}`, "--group-by=severity"]).summary;
  const warnUp = query(name, [...w, "--limit=0", `--histogram=${width}`, "--min-severity=13"]).summary;
  const errorUp = query(name, [...w, "--limit=0", `--histogram=${width}`, "--min-severity=17"]).summary;
  write("histogram.json", {
    width,
    bucket_ms: bucketMs,
    start_ms: start,
    matched: base.matched,
    severities: base.groups,
    layers: { all: dense(base.histogram), warnUp: dense(warnUp.histogram), errorUp: dense(errorUp.histogram) },
  });

  const shapes = query(name, [...w, "--limit=0", "--group-by=template"]).summary;
  write("shapes.json", { matched: shapes.matched, groups: shapes.groups.map((g) => [g.key, g.n]) });

  write("rate.json", JSON.parse(run(name, ["rate", ...w, "--json"])));
  write("detect.json", lines(run(name, ["detect", ...w, "--json"])));

  for (const id of traces) {
    const report = JSON.parse(run(name, ["waterfall", `--trace-id=${id}`, ...w, "--json"]));
    // What the scan cost differs on every run; the fixture keeps the answer.
    delete report.scan;
    write(`waterfall-${id}.json`, report);
  }

  return { name, label, window, extent: { since: first.time, until: last.time }, traces };
}

rmSync(outRoot, { recursive: true, force: true });
mkdirSync(outRoot, { recursive: true });
const stores = STORES.map(capture);
writeFileSync(join(outRoot, "index.json"), `${JSON.stringify({ stores }, null, 2)}\n`);
console.log(`captured ${stores.map((s) => s.name).join(", ")} into ${outRoot}`);
