import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { execFileSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { init } from "../dist/esm/index.js";
import { MockAgent, T, waitFor, deadSocketPath } from "../testkit/mock-agent.mjs";

const here = path.dirname(fileURLToPath(import.meta.url));

/** Capture console.warn for the duration of `fn`. */
async function captureWarnings(fn) {
  const warnings = [];
  const original = console.warn;
  console.warn = (...args) => warnings.push(args.join(" "));
  try {
    await fn(warnings);
  } finally {
    console.warn = original;
  }
}

test("agent absent at init: no throw, exactly one warning, still healthy", async () => {
  await captureWarnings(async (warnings) => {
    const client = init({
      service: "checkout",
      endpoint: `unix:${deadSocketPath()}`,
      flushIntervalMs: 10,
      reconnectInitialMs: 5,
      reconnectMaxMs: 20,
      flushOnExit: false,
    });
    try {
      for (let i = 0; i < 10_000; i++) {
        client.log.info("user {userId} paid {amountCents}", { userId: i, amountCents: i * 3 });
      }
      await client.flush();
      // Give the reconnect loop several attempts; each failure must stay quiet.
      await new Promise((r) => setTimeout(r, 200));
      for (let i = 0; i < 100; i++) client.log.error("late {i}", { i });
      await client.flush();

      assert.equal(warnings.length, 1, `expected exactly one warning, got ${warnings.length}`);
      assert.match(warnings[0], /logpress/);
      assert.match(warnings[0], /once/);

      const s = client.stats();
      assert.equal(s.connected, false);
      assert.ok(s.connectAttempts >= 2, `keeps retrying, saw ${s.connectAttempts} attempts`);
      assert.equal(s.sentRecords, 0);
      assert.equal(s.encodeErrors, 0);
      assert.ok(s.bufferedRecords > 0, "records are buffered, not lost");
      assert.ok(s.bufferedBytes <= s.bufferCapacityBytes, "buffer stays inside its bound");
    } finally {
      await client.shutdown();
    }
  });
});

test("a refused TCP endpoint is handled the same way", async () => {
  await captureWarnings(async (warnings) => {
    const client = init({
      service: "checkout",
      endpoint: "tcp:127.0.0.1:1",
      flushIntervalMs: 10,
      reconnectInitialMs: 5,
      reconnectMaxMs: 20,
      flushOnExit: false,
    });
    try {
      client.log.info("x {a}", { a: 1 });
      await new Promise((r) => setTimeout(r, 150));
      assert.equal(warnings.length, 1);
      assert.equal(client.stats().connected, false);
      assert.equal(client.stats().endpoint, "tcp:127.0.0.1:1");
    } finally {
      await client.shutdown();
    }
  });
});

test("buffer overflow drops the oldest records, counts them, and never throws", async () => {
  const client = init({
    service: "checkout",
    endpoint: `unix:${deadSocketPath()}`,
    maxBufferBytes: 8192,
    flushIntervalMs: 10,
    reconnectInitialMs: 50,
    flushOnExit: false,
    onWarn: () => {},
  });
  try {
    for (let i = 0; i < 20_000; i++) client.log.info("overflow {i} {s}", { i, s: "payload-string" });
    const s = client.stats();
    assert.ok(s.droppedRecords > 0, "overflow dropped records");
    assert.equal(s.droppedRecords + s.bufferedRecords, 20_000, "every record is dropped or buffered");
    assert.ok(s.bufferedBytes <= 8192, `buffer stayed within its bound, saw ${s.bufferedBytes}`);
    assert.equal(s.encodeErrors, 0, "nothing threw on the log path");
  } finally {
    await client.shutdown();
  }
});

test("the records that survive an overflow are the newest ones", async () => {
  // No listener yet: the client buffers, overflows, and drops oldest.
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "lp-late-"));
  const socketPath = path.join(dir, "late.sock");
  const client = init({
    service: "checkout",
    endpoint: `unix:${socketPath}`,
    maxBufferBytes: 8192,
    flushIntervalMs: 10,
    reconnectInitialMs: 5,
    reconnectMaxMs: 25,
    flushOnExit: false,
    onWarn: () => {},
  });
  const total = 5000;
  for (let i = 0; i < total; i++) client.log.info("seq {i}", { i });
  const dropped = client.stats().droppedRecords;
  assert.ok(dropped > 0, "the small buffer overflowed");

  // Now the agent shows up. The client reconnects and delivers what is left.
  const agent = await MockAgent.start({ socketPath });
  try {
    await waitFor(() => agent.allRecords.length >= total - dropped, "the surviving records");
    const ids = agent.allRecords.map((r) => r.args[0]);
    assert.deepEqual(agent.allErrors, []);
    const expected = Array.from({ length: ids.length }, (_, k) => total - ids.length + k);
    assert.deepEqual(ids, expected, "the surviving records are the newest, in order");
    assert.equal(dropped + ids.length, total);
  } finally {
    await client.shutdown();
    await agent.stop();
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test("reconnect re-sends HELLO and every registration before any batch", async () => {
  const agent = await MockAgent.start();
  const client = init({
    service: "checkout",
    endpoint: agent.endpoint,
    flushIntervalMs: 10,
    reconnectInitialMs: 5,
    reconnectMaxMs: 25,
    flushOnExit: false,
    onWarn: () => {},
  });
  try {
    client.log.info("site A {a}", { a: 1 });
    client.log.warn("site B {b}", { b: 2 });
    await waitFor(() => agent.conn?.records.length >= 2, "records on the first connection");
    assert.equal(agent.connections.length, 1);

    // The agent goes away mid-stream; logging resumes only after the reconnect
    // completes, since records into the dying socket are at-most-once by design.
    agent.dropConnections();
    await waitFor(() => agent.connections.length >= 2, "a reconnect");
    const conn2 = agent.connections[1];

    client.log.error("site C {c}", { c: 3 });
    client.log.info("site A {a}", { a: 4 });
    await waitFor(() => conn2.records.length >= 2, "records on the second connection");

    assert.equal(conn2.frameTypes[0], T.HELLO, "HELLO is first on the new connection");
    assert.equal(conn2.hello.service, "checkout");
    assert.equal(
      conn2.hello.instanceId,
      agent.connections[0].hello.instanceId,
      "instance id is stable across reconnects",
    );

    const firstBatch = conn2.frameTypes.indexOf(T.LOG_BATCH);
    const regsBefore = conn2.frameTypes.slice(0, firstBatch).filter((t) => t === T.TEMPLATE_REG);
    assert.equal(regsBefore.length, 3, "all three known sites re-registered before the first batch");
    assert.deepEqual([...conn2.templates.keys()], [0, 1, 2]);
    assert.equal(conn2.templates.get(0).template, "site A {a}");
    assert.equal(conn2.templates.get(2).template, "site C {c}");
    assert.equal(conn2.batches[0].batchSeq, 1n, "batch_seq restarts at 1 per connection");
    assert.deepEqual(agent.allErrors, []);

    const ids = conn2.simpleRecords.map((r) => r.args[0]);
    assert.deepEqual(ids, [3, 4]);
    assert.ok(client.stats().connects >= 2);
  } finally {
    await client.shutdown();
    await agent.stop();
  }
});

test("attribute keys are re-registered on reconnect too", async () => {
  const agent = await MockAgent.start();
  const client = init({
    service: "checkout",
    endpoint: agent.endpoint,
    flushIntervalMs: 10,
    reconnectInitialMs: 5,
    flushOnExit: false,
    onWarn: () => {},
  });
  try {
    client.log.info("req {p}", { p: "/a" }, { "http.status": 200 });
    await waitFor(() => agent.conn?.records.length >= 1, "first record");
    agent.dropConnections();
    await waitFor(() => agent.connections.length >= 2, "a reconnect");
    client.log.info("req {p}", { p: "/b" }, { "http.status": 404 });
    await waitFor(() => agent.connections[1].records.length >= 1, "a record on the new connection");
    const conn2 = agent.connections[1];
    assert.deepEqual([...conn2.keys.entries()], [[0, "http.status"]]);
    assert.deepEqual(conn2.simpleRecords[0].attrs, { "http.status": 404 });
    assert.deepEqual(agent.allErrors, []);
  } finally {
    await client.shutdown();
    await agent.stop();
  }
});

test("hostile input never throws into the caller", async () => {
  const client = init({
    service: "checkout",
    endpoint: `unix:${deadSocketPath()}`,
    flushOnExit: false,
    onWarn: () => {},
  });
  try {
    const circular = { name: "loop" };
    circular.self = circular;
    const calls = [
      () => client.log.info("unclosed {brace", { brace: 1 }),
      () => client.log.info("{}"),
      () => client.log.info("{{escaped}} {real}", { real: 1 }),
      () => client.log.info("dup {a} {a}", { a: 1 }),
      () => client.log.info("missing {a} {b}", { a: 1 }),
      () => client.log.info("circular {c}", { c: circular }),
      () => client.log.info("thrower {t}", { t: { toString() { throw new Error("no"); } } }),
      () => client.log.info("symbol {s}", { s: Symbol("x") }),
      () => client.log.info("big {b}", { b: 10n ** 30n }),
      () => client.log.info("huge {h}", { h: "x".repeat(1_000_000) }),
      () => client.log.info("many {a}", Object.fromEntries(Array.from({ length: 500 }, (_, i) => [`k${i}`, i]))),
      () => client.log.info("attrs {a}", { a: 1 }, Object.fromEntries(Array.from({ length: 500 }, (_, i) => [`k${i}`, i]))),
      () => client.log.info("proto {p}", Object.create(null)),
      () => client.log.info("nullargs {a}", null),
      () => client.log.at(24, "custom severity {a}", { a: 1 }),
      () => client.log.info(""),
      () => client.log.info("x".repeat(200_000) + " {a}", { a: 1 }),
    ];
    for (const call of calls) assert.doesNotThrow(call);
    assert.equal(client.stats().encodeErrors, 0, "no internal encode errors either");
    assert.ok(client.stats().sites >= calls.length - 2);
  } finally {
    await client.shutdown();
  }
});

test("the agent dying mid-stream does not take the process with it", async () => {
  const agent = await MockAgent.start();
  const client = init({
    service: "checkout",
    endpoint: agent.endpoint,
    flushIntervalMs: 5,
    reconnectInitialMs: 5,
    flushOnExit: false,
    onWarn: () => {},
  });
  try {
    for (let i = 0; i < 2000; i++) client.log.info("churn {i}", { i });
    agent.dropConnections();
    for (let i = 0; i < 2000; i++) client.log.info("churn {i}", { i });
    await agent.stop(); // the listener goes away entirely
    for (let i = 0; i < 2000; i++) client.log.info("churn {i}", { i });
    await new Promise((r) => setTimeout(r, 120));
    assert.equal(client.stats().encodeErrors, 0);
    assert.ok(client.stats().bufferedRecords > 0);
  } finally {
    await client.shutdown();
  }
});

test("shutdown is idempotent and silences further logging", async () => {
  const agent = await MockAgent.start();
  const client = init({
    service: "checkout",
    endpoint: agent.endpoint,
    flushIntervalMs: 10,
    flushOnExit: false,
    onWarn: () => {},
  });
  client.log.info("before {a}", { a: 1 });
  await waitFor(() => agent.conn?.records.length >= 1, "the record");
  await client.shutdown();
  await client.shutdown();
  client.log.info("after {a}", { a: 2 });
  await client.flush();
  await new Promise((r) => setTimeout(r, 50));
  assert.equal(agent.allRecords.length, 1, "nothing is emitted after shutdown");
  assert.equal(client.stats().bufferedRecords, 0);
  await agent.stop();
});

test("the SDK never holds the host process open", () => {
  // A child that logs with no agent present must still exit on its own.
  const script = `
    const { init } = require(${JSON.stringify(path.join(here, "..", "dist", "cjs", "index.js"))});
    const c = init({ service: "exiting", endpoint: "unix:/tmp/logpress-absent-${process.pid}.sock", onWarn(){} });
    for (let i = 0; i < 1000; i++) c.log.info("x {i}", { i });
    process.stdout.write("done");
  `;
  const started = Date.now();
  const out = execFileSync(process.execPath, ["-e", script], { timeout: 10_000, encoding: "utf8" });
  assert.equal(out, "done");
  assert.ok(Date.now() - started < 9_000, "the child exited promptly");
});

test("dynamically built templates hit a site budget instead of leaking", async () => {
  const client = init({
    service: "checkout",
    endpoint: `unix:${deadSocketPath()}`,
    maxBufferBytes: 65536,
    flushOnExit: false,
    onWarn: () => {},
  });
  try {
    // The wrong way to use the API: a fresh template string per call.
    for (let i = 0; i < 70_000; i++) client.log.info(`built ${i} {a}`, { a: i });
    const s = client.stats();
    assert.equal(s.sites, 65_536, "the site map is capped");
    assert.ok(s.rejectedSites > 0, "calls past the cap are counted");
    assert.equal(s.encodeErrors, 0, "and nothing threw");
  } finally {
    await client.shutdown();
  }
});

test("attribute keys are capped and the record survives without them", async () => {
  const agent = await MockAgent.start();
  const client = init({
    service: "checkout",
    endpoint: agent.endpoint,
    flushIntervalMs: 10,
    flushOnExit: false,
    onWarn: () => {},
  });
  try {
    for (let i = 0; i < 9000; i++) client.log.info("attr churn {i}", { i }, { [`k${i}`]: i });
    await waitFor(() => client.stats().droppedAttrSets > 0, "the key budget to bite");
    const s = client.stats();
    assert.equal(s.keys, 8192, "keys are capped");
    assert.equal(s.encodeErrors, 0);
    await client.flush();
    await waitFor(() => agent.allRecords.length > 0, "records to arrive");
    // Records still carry their args; only the attributes were shed.
    assert.deepEqual(agent.allErrors, []);
    assert.ok(agent.allRecords.every((r) => r.args.length === 1));
  } finally {
    await client.shutdown();
    await agent.stop();
  }
});

test("a non-string template is coerced, not thrown on", async () => {
  const agent = await MockAgent.start();
  const client = init({
    service: "checkout",
    endpoint: agent.endpoint,
    flushIntervalMs: 10,
    flushOnExit: false,
    onWarn: () => {},
  });
  try {
    assert.doesNotThrow(() => client.log.info(42));
    assert.doesNotThrow(() => client.log.info(undefined));
    await waitFor(() => agent.allRecords.length >= 2, "both records");
    assert.deepEqual(agent.allErrors, [], "the frames are still well formed");
    assert.deepEqual(agent.conn.templates.get(0), { template: "42", params: [] });
    assert.equal(client.stats().encodeErrors, 0);
  } finally {
    await client.shutdown();
    await agent.stop();
  }
});
