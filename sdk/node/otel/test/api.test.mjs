// The public surface, and its agreement with @logpress/node.
//
// A native SDK is meant to take over what is underneath `init` without a
// user editing anything but the import, which is only true if the two
// surfaces are the same shape. These tests compare them member by member
// against the sibling package's built output, so a method added to one
// and not the other fails here, not in somebody's migration.
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

import { init, SEV_ERROR, SEV_INFO, SEV_WARN } from "../dist/esm/index.js";
import { OtlpCollector } from "../testkit/otlp-collector.mjs";

const here = path.dirname(fileURLToPath(import.meta.url));
const nativeIndex = path.resolve(here, "..", "..", "dist", "esm", "index.js");

/** The three helpers this package defines first; the native SDK gains them in v2. */
const DECLARED_ANOMALY_METHODS = ["expect_", "checkpoint", "baseline"];

async function withClient(fn, options = {}) {
  const collector = await OtlpCollector.start();
  const client = init({
    service: "checkout",
    endpoint: collector.url,
    instrumentations: false,
    traces: false,
    flushIntervalMs: 5,
    flushOnExit: false,
    onWarn: () => {},
    ...options,
  });
  try {
    await fn(client, collector);
    assert.deepEqual(collector.errors, [], "the collector must decode every export");
  } finally {
    await client.shutdown();
    await collector.stop();
  }
}

test("init returns the same client shape as @logpress/node", async () => {
  await withClient((client) => {
    assert.deepEqual(Object.keys(client).sort(), ["flush", "log", "setLevel", "shutdown", "stats"]);
    assert.equal(typeof client.flush, "function");
    assert.equal(typeof client.shutdown, "function");
    assert.equal(typeof client.stats, "function");
    assert.equal(typeof client.setLevel, "function");
    assert.ok(client.flush() instanceof Promise, "flush returns a promise");
    assert.ok(client.shutdown() instanceof Promise, "shutdown returns a promise");
  });
});

test("the methods are bound, so destructuring works", async () => {
  await withClient(async (client, collector) => {
    const { log, flush, stats } = client;
    log.info("started", { port: 8080 });
    await flush();
    assert.equal(stats().sentRecords, 1, "a destructured flush and stats still see the client");
    assert.equal(collector.logs.length, 1);
  });
});

test("the logger has every member @logpress/node's logger has", async (t) => {
  if (!fs.existsSync(nativeIndex)) {
    t.skip(`@logpress/node is not built at ${nativeIndex}; run npm run build in sdk/node`);
    return;
  }
  const native = await import(nativeIndex);
  const nativeClient = native.init({ service: "checkout", autoConnect: false, flushOnExit: false, onWarn: () => {} });
  try {
    const nativeMembers = memberNames(nativeClient.log);
    await withClient((client) => {
      const ourMembers = memberNames(client.log);
      const missing = nativeMembers.filter((name) => !ourMembers.includes(name));
      assert.deepEqual(missing, [], "every @logpress/node logger member must exist here");

      const extra = ourMembers.filter((name) => !nativeMembers.includes(name));
      assert.deepEqual(
        extra.sort(),
        [...DECLARED_ANOMALY_METHODS].sort(),
        "the only additions may be the declared-anomaly helpers",
      );
    });
  } finally {
    await nativeClient.shutdown();
  }
});

test("the client has every member @logpress/node's client has", async (t) => {
  if (!fs.existsSync(nativeIndex)) {
    t.skip(`@logpress/node is not built at ${nativeIndex}`);
    return;
  }
  const native = await import(nativeIndex);
  const nativeClient = native.init({ service: "checkout", autoConnect: false, flushOnExit: false, onWarn: () => {} });
  try {
    await withClient((client) => {
      assert.deepEqual(Object.keys(client).sort(), Object.keys(nativeClient).sort());
    });
  } finally {
    await nativeClient.shutdown();
  }
});

test("stats() reports @logpress/node's field names where the concept exists", async (t) => {
  if (!fs.existsSync(nativeIndex)) {
    t.skip(`@logpress/node is not built at ${nativeIndex}`);
    return;
  }
  const native = await import(nativeIndex);
  const nativeClient = native.init({ service: "checkout", autoConnect: false, flushOnExit: false, onWarn: () => {} });
  try {
    const nativeStats = nativeClient.stats();
    await withClient((client) => {
      const ours = client.stats();
      // The native SDK owns concepts this one has no equivalent for: call
      // sites, attribute-key ids, batch sequence numbers, a socket. A name
      // present in both just needs to mean the same thing, so shared names
      // are compared by type.
      for (const key of Object.keys(ours)) {
        if (!(key in nativeStats)) continue;
        assert.equal(typeof ours[key], typeof nativeStats[key], `stats().${key} has the same type`);
      }
      for (const key of ["service", "instanceId", "endpoint", "connected", "droppedRecords", "sentRecords", "level", "filteredRecords", "childLoggers"]) {
        assert.ok(key in ours, `stats().${key} exists in both`);
        assert.ok(key in nativeStats, `stats().${key} exists in both`);
      }
    });
  } finally {
    await nativeClient.shutdown();
  }
});

test("levels filter before anything is queued, and setLevel moves children too", async () => {
  await withClient(async (client, collector) => {
    const child = client.log.child({ requestId: "r-1" });
    client.setLevel("warn");

    client.log.info("ignored", {});
    child.debug("ignored too", {});
    assert.equal(client.log.isEnabled("info"), false);
    assert.equal(child.isEnabled("info"), false, "setLevel moves an existing child");
    assert.equal(child.level, SEV_WARN, "one threshold, not a copy per logger");

    client.log.warn("kept {n}", { n: 1 });
    child.error("kept too {n}", { n: 2 });
    await client.flush();

    assert.equal(collector.logs.length, 2, "only the records at or above the threshold");
    assert.equal(client.stats().filteredRecords, 2, "the rest are counted, not silently gone");
  });
});

test("at() takes an explicit severity and clamps nonsense to INFO", async () => {
  await withClient(async (client, collector) => {
    client.log.at(SEV_ERROR, "explicit {n}", { n: 1 });
    client.log.at(99, "out of range {n}", { n: 2 });
    client.log.at(Number.NaN, "not a number {n}", { n: 3 });
    await client.flush();

    assert.deepEqual(
      collector.logs.map((r) => r.severityNumber),
      [SEV_ERROR, SEV_INFO, SEV_INFO],
    );
  });
});

test("a bad endpoint warns and falls back instead of throwing", async () => {
  const warnings = [];
  const client = init({
    service: "checkout",
    endpoint: "unix:/tmp/logpress.sock",
    instrumentations: false,
    traces: false,
    flushOnExit: false,
    onWarn: (m) => warnings.push(m),
  });
  try {
    assert.equal(client.stats().endpoint, "http://localhost:4318", "the OTLP default, not a throw");
    assert.equal(warnings.length, 1, "and it says so, once");
    assert.match(warnings[0], /OTLP needs an http\(s\) address/);
  } finally {
    await client.shutdown();
  }
});

test("the agent's own tcp:host:port spelling is accepted", async () => {
  const client = init({
    service: "checkout",
    endpoint: "tcp:127.0.0.1:4318",
    instrumentations: false,
    traces: false,
    flushOnExit: false,
    onWarn: () => {},
  });
  try {
    assert.equal(client.stats().endpoint, "http://127.0.0.1:4318");
  } finally {
    await client.shutdown();
  }
});

test("nothing is sampled away by default", async () => {
  await withClient((client) => {
    assert.equal(client.stats().tracesSampleRate, 1, "the default is the product position");
  });
});

test("either signal can be turned off without touching the other", async () => {
  const collector = await OtlpCollector.start();
  const client = init({
    service: "checkout",
    endpoint: collector.url,
    instrumentations: false,
    traces: false,
    flushIntervalMs: 5,
    flushOnExit: false,
    onWarn: () => {},
  });
  try {
    client.log.info("started", { port: 8080 });
    await client.flush();
    assert.equal(collector.logs.length, 1, "logs still flow");
    assert.equal(collector.requests.traces, 0, "and the trace endpoint is never called");
    assert.equal(client.stats().sentSpans, 0);
  } finally {
    await client.shutdown();
    await collector.stop();
  }
});

/** Own and inherited members, minus the object plumbing. */
function memberNames(object) {
  const names = new Set();
  for (let o = object; o !== null && o !== Object.prototype; o = Object.getPrototypeOf(o)) {
    for (const name of Object.getOwnPropertyNames(o)) {
      if (name !== "constructor") names.add(name);
    }
  }
  return [...names].sort();
}
