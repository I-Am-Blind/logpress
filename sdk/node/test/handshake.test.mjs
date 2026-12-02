import test from "node:test";
import assert from "node:assert/strict";
import { init } from "../dist/esm/index.js";
import { PROTOCOL_VERSION } from "../dist/esm/wire.js";
import { MockAgent, T, TAG, waitFor } from "../testkit/mock-agent.mjs";

/** Boilerplate: an agent + a client wired to it, torn down after `fn`. */
async function withAgent(fn, options = {}) {
  const agent = await MockAgent.start();
  const client = init({
    service: "checkout",
    endpoint: agent.endpoint,
    flushIntervalMs: 20,
    flushOnExit: false,
    onWarn: () => {},
    ...options,
  });
  try {
    await fn(agent, client);
  } finally {
    await client.shutdown();
    await agent.stop();
  }
}

test("HELLO is the first frame on a connection", async () => {
  await withAgent(async (agent, client) => {
    client.log.info("boot {version}", { version: "1.2.3" });
    await waitFor(() => agent.conn?.records.length >= 1, "the first record");
    const conn = agent.conn;
    assert.equal(conn.frameTypes[0], T.HELLO, "first frame must be HELLO");
    // Not a literal: a hardcoded version here would not catch a real drift.
    assert.equal(conn.hello.version, PROTOCOL_VERSION);
    assert.equal(conn.hello.service, "checkout");
    assert.equal(conn.hello.pid, process.pid);
    assert.ok(conn.hello.instanceId.length > 0, "instance id must be present");
    // start_unix_nanos is process start: plausible, and in the past.
    const nowNanos = BigInt(Date.now()) * 1_000_000n;
    assert.ok(conn.hello.startUnixNanos <= nowNanos, "start time is in the past");
    assert.ok(conn.hello.startUnixNanos > nowNanos - 3_600_000_000_000_000n, "start time is recent");
    assert.deepEqual(conn.errors, []);
  });
});

test("TEMPLATE_REG precedes the first LOG_BATCH that uses the site", async () => {
  await withAgent(async (agent, client) => {
    client.log.info("first {a}", { a: 1 });
    await waitFor(() => agent.conn?.records.length >= 1, "first record");
    // A second call site registered after batches are already flowing.
    client.log.warn("second {b} {c}", { b: 2, c: "x" });
    await waitFor(() => agent.conn.records.length >= 2, "second record");

    const conn = agent.conn;
    const firstBatch = conn.frameTypes.indexOf(T.LOG_BATCH);
    const regs = conn.frameTypes
      .map((t, i) => (t === T.TEMPLATE_REG ? i : -1))
      .filter((i) => i >= 0);
    assert.equal(regs.length, 2, "one registration per call site");
    assert.ok(regs[0] < firstBatch, "site 0 registered before the first batch");
    assert.ok(
      regs[1] < conn.frameTypes.lastIndexOf(T.LOG_BATCH),
      "site 1 registered before the batch that uses it",
    );
    assert.deepEqual(conn.templates.get(0), { template: "first {a}", params: ["a"] });
    assert.deepEqual(conn.templates.get(1), { template: "second {b} {c}", params: ["b", "c"] });
    // The mock flags any use of an unregistered site id.
    assert.deepEqual(conn.errors, []);
  });
});

test("a log call round-trips: site id, severity, arg tags and values", async () => {
  await withAgent(async (agent, client) => {
    client.log.info("user {userId} paid {amountCents}", { userId: 4242, amountCents: 1999 });
    client.log.debug("d {x}", { x: -7 });
    client.log.warn("w {x}", { x: 1.5 });
    client.log.error("e {x} {y} {z}", { x: true, y: null, z: undefined });
    client.log.fatal("f {s}", { s: "boom" });
    client.log.trace("t");
    await waitFor(() => agent.allRecords.length >= 6, "six records");

    const recs = agent.allRecords;
    assert.deepEqual(agent.allErrors, []);

    assert.deepEqual(recs[0], {
      template: "user {userId} paid {amountCents}",
      severity: 9,
      args: [4242, 1999],
      tags: [TAG.INT, TAG.INT],
      attrs: {},
      unixNanos: recs[0].unixNanos,
    });
    assert.equal(recs[1].severity, 5);
    assert.deepEqual(recs[1].args, [-7]);
    assert.deepEqual(recs[1].tags, [TAG.INT]);
    assert.equal(recs[2].severity, 13);
    assert.deepEqual(recs[2].args, [1.5]);
    assert.deepEqual(recs[2].tags, [TAG.DOUBLE], "non-integers use the double tag");
    assert.equal(recs[3].severity, 17);
    assert.deepEqual(recs[3].args, [true, null, null]);
    assert.deepEqual(recs[3].tags, [TAG.BOOL, TAG.NULL, TAG.NULL]);
    assert.equal(recs[4].severity, 21);
    assert.deepEqual(recs[4].args, ["boom"]);
    assert.deepEqual(recs[4].tags, [TAG.STR]);
    assert.equal(recs[5].severity, 1);
    assert.deepEqual(recs[5].args, [], "a template with no placeholders has no args");

    // Sites are dense from 0 in first-use order.
    assert.deepEqual([...agent.conn.templates.keys()], [0, 1, 2, 3, 4, 5]);
  });
});

test("timestamps: base is wall clock, deltas are relative and ordered", async () => {
  await withAgent(async (agent, client) => {
    const before = BigInt(Date.now()) * 1_000_000n;
    client.log.info("a {i}", { i: 1 });
    await new Promise((r) => setTimeout(r, 3));
    client.log.info("a {i}", { i: 2 });
    client.log.info("a {i}", { i: 3 });
    await waitFor(() => agent.allRecords.length >= 3, "three records");
    const after = BigInt(Date.now()) * 1_000_000n;

    const conn = agent.conn;
    const batch = conn.batches.find((b) => b.count >= 1);
    assert.equal(batch.batchSeq, 1n, "batch_seq starts at 1");
    assert.equal(batch.records[0].tsDelta, 0, "the first record's delta is from base");
    assert.equal(batch.baseUnixNanos, batch.records[0].unixNanos);

    const recs = agent.allRecords;
    assert.ok(recs[0].unixNanos >= before - 2_000_000n, "base timestamp is not before the call");
    assert.ok(recs[0].unixNanos <= after, "base timestamp is not in the future");
    assert.ok(recs[1].unixNanos > recs[0].unixNanos, "records are ordered");
    assert.ok(recs[2].unixNanos >= recs[1].unixNanos);
    const gap = Number(recs[1].unixNanos - recs[0].unixNanos);
    assert.ok(gap >= 2_000_000, `>=2ms elapsed between the calls, saw ${gap}ns`);
    assert.ok(gap < 2_000_000_000, "delta is nanoseconds, not something else");
    assert.deepEqual(agent.allErrors, []);
  });
});

test("attributes register keys and travel with the record", async () => {
  await withAgent(async (agent, client) => {
    client.log.info("req {path}", { path: "/pay" }, { "http.status": 200, region: "eu-west-1" });
    client.log.info("req {path}", { path: "/x" }, { "http.status": 500 });
    await waitFor(() => agent.allRecords.length >= 2, "two records");
    const conn = agent.conn;
    assert.deepEqual([...conn.keys.entries()], [
      [0, "http.status"],
      [1, "region"],
    ]);
    const recs = agent.allRecords;
    assert.deepEqual(recs[0].attrs, { "http.status": 200, region: "eu-west-1" });
    assert.deepEqual(recs[1].attrs, { "http.status": 500 });
    // KEY_REG must precede the batch that uses the key; the mock checks this.
    assert.deepEqual(conn.errors, []);
    const firstBatch = conn.frameTypes.indexOf(T.LOG_BATCH);
    assert.ok(conn.frameTypes.indexOf(T.KEY_REG) < firstBatch);
  });
});

test("many records batch together and ACKs are accepted", async () => {
  await withAgent(async (agent, client) => {
    for (let i = 0; i < 5000; i++) client.log.info("loop {i} {s}", { i, s: "payload" });
    await waitFor(() => agent.allRecords.length === 5000, "all 5000 records");
    assert.deepEqual(agent.allErrors, []);
    assert.equal(agent.allRecords[4999].args[0], 4999);
    await waitFor(() => client.stats().lastAckedBatchSeq >= 1, "an ACK to come back");
    const s = client.stats();
    assert.equal(s.droppedRecords, 0);
    assert.equal(s.sentRecords, 5000);
    assert.ok(s.sentBatches >= 1);
  });
});

test("log.at takes an explicit severity and clamps nonsense to INFO", async () => {
  await withAgent(async (agent, client) => {
    client.log.at(4, "explicit {a}", { a: 1 });
    client.log.at(0, "too low {a}", { a: 1 });
    client.log.at(99, "too high {a}", { a: 1 });
    client.log.at("nope", "not a number {a}", { a: 1 });
    await waitFor(() => agent.allRecords.length >= 4, "four records");
    assert.deepEqual(agent.allRecords.map((r) => r.severity), [4, 9, 9, 9]);
    assert.deepEqual(agent.allErrors, []);
  });
});

test("buffer pressure flushes without waiting for the timer", async () => {
  // A timer far in the future: anything that arrives got there on pressure alone.
  await withAgent(
    async (agent, client) => {
      // Enough records to cross the pressure threshold, not enough to overflow.
      for (let i = 0; i < 50_000; i++) client.log.info("pressure {i}", { i });
      await waitFor(() => agent.allRecords.length >= 50_000, "a pressure flush", 3000);
      assert.equal(client.stats().droppedRecords, 0, "pressure kept up, nothing was dropped");
      assert.equal(agent.allRecords[49_999].args[0], 49_999);
      assert.deepEqual(agent.allErrors, []);
    },
    { flushIntervalMs: 3_600_000 },
  );
});

test("string arguments are truncated end to end at a UTF-8 boundary", async () => {
  await withAgent(async (agent, client) => {
    const straddling = "a".repeat(254) + "\u{1F600}" + "trailing";
    client.log.info("payload {s}", { s: straddling });
    client.log.info("payload {s}", { s: "x".repeat(1000) });
    await waitFor(() => agent.allRecords.length >= 2, "both records");
    const [first, second] = agent.allRecords;
    assert.equal(Buffer.byteLength(first.args[0], "utf8"), 254, "the emoji did not fit and was dropped whole");
    assert.equal(first.args[0], "a".repeat(254));
    assert.equal(Buffer.byteLength(second.args[0], "utf8"), 256);
    assert.deepEqual(agent.allErrors, []);
  });
});

test("the tcp: endpoint carries the same protocol", async () => {
  const agent = await MockAgent.start({ tcp: true });
  const client = init({
    service: "checkout",
    endpoint: agent.endpoint,
    flushIntervalMs: 10,
    flushOnExit: false,
    onWarn: () => {},
  });
  try {
    assert.match(agent.endpoint, /^tcp:127\.0\.0\.1:\d+$/);
    client.log.info("over tcp {n}", { n: 7 });
    await waitFor(() => agent.allRecords.length >= 1, "the record over tcp");
    assert.equal(agent.conn.frameTypes[0], T.HELLO);
    assert.deepEqual(agent.allRecords[0].args, [7]);
    assert.deepEqual(agent.allErrors, []);
  } finally {
    await client.shutdown();
    await agent.stop();
  }
});
