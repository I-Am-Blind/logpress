// Child loggers: the fields must arrive as *attributes*, must not disturb
// `n_args`, and every child must share one call site with its parent. A
// child that registered its own template per binding would exhaust the
// 65,536 site budget fast.
import test from "node:test";
import assert from "node:assert/strict";
import { init } from "../dist/esm/index.js";
import { MockAgent, waitFor } from "../testkit/mock-agent.mjs";

/** Run `fn` against a live mock agent, then tear both down. */
async function withAgent(fn, options = {}) {
  const agent = await MockAgent.start();
  const client = init({
    service: "checkout",
    endpoint: agent.endpoint,
    flushIntervalMs: 5,
    flushOnExit: false,
    onWarn: () => {},
    ...options,
  });
  try {
    await fn(client, agent);
    assert.deepEqual(agent.allErrors, [], "the agent must see no protocol violations");
  } finally {
    await client.shutdown();
    await agent.stop();
  }
}

test("bound fields arrive as attributes, not as template arguments", async () => {
  await withAgent(async (client, agent) => {
    const log = client.log.child({ requestId: "r-1", tenant: "acme" });
    log.info("user {userId} paid {amountCents}", { userId: 7, amountCents: 250 });
    await waitFor(() => agent.allRecords.length >= 1, "the record");

    const [rec] = agent.allRecords;
    assert.deepEqual(rec.args, [7, 250], "arguments are untouched by the binding");
    assert.deepEqual(rec.attrs, { requestId: "r-1", tenant: "acme" });
    // The agent checks n_args === n_params itself; assert the shape too.
    assert.equal(agent.conn.records[0].params.length, 2);
  });
});

test("parent and child share one call site, so children are free of registrations", async () => {
  await withAgent(async (client, agent) => {
    client.log.info("handled {path}", { path: "/a" });
    for (let i = 0; i < 500; i++) {
      client.log.child({ requestId: `r-${i}` }).info("handled {path}", { path: "/a" });
    }
    await waitFor(() => agent.allRecords.length >= 501, "every record");

    assert.equal(agent.conn.templates.size, 1, "one template for 501 records");
    assert.equal(client.stats().sites, 1);
    // requestId is registered once and reused by all 500 children.
    assert.equal(client.stats().keys, 1);
    assert.equal(client.stats().childLoggers, 500);
    const ids = new Set(agent.conn.records.map((r) => r.siteId));
    assert.deepEqual([...ids], [0]);
  });
});

test("child of a child merges, with the deeper binding winning", async () => {
  await withAgent(async (client, agent) => {
    const a = client.log.child({ region: "eu", requestId: "r-1" });
    const b = a.child({ requestId: "r-2", user: "u-9" });
    b.warn("thing {n}", { n: 1 });
    a.warn("thing {n}", { n: 2 });
    await waitFor(() => agent.allRecords.length >= 2, "both records");

    assert.deepEqual(agent.allRecords[0].attrs, { region: "eu", requestId: "r-2", user: "u-9" });
    assert.deepEqual(agent.allRecords[1].attrs, { region: "eu", requestId: "r-1" }, "the parent is not mutated");
  });
});

test("a call attribute overrides a bound field of the same name, exactly once", async () => {
  await withAgent(async (client, agent) => {
    const log = client.log.child({ requestId: "bound", region: "eu" });
    log.info("x {n}", { n: 1 }, { requestId: "per-call" });
    await waitFor(() => agent.allRecords.length >= 1, "the record");

    const rec = agent.conn.records[0];
    assert.deepEqual(agent.allRecords[0].attrs, { requestId: "per-call", region: "eu" });
    // Object.fromEntries would hide a duplicate; count the raw pairs.
    assert.equal(rec.attrs.length, 2, "the shadowed binding is not also written");
    assert.equal(rec.attrs.filter((a) => a.key === "requestId").length, 1);
  });
});

test("bound values are snapshotted at child() time, not read per record", async () => {
  await withAgent(async (client, agent) => {
    const fields = { requestId: "first" };
    const log = client.log.child(fields);
    fields.requestId = "mutated later";
    log.info("x {n}", { n: 1 });
    await waitFor(() => agent.allRecords.length >= 1, "the record");
    assert.deepEqual(agent.allRecords[0].attrs, { requestId: "first" });
  });
});

test("bound values keep their wire types", async () => {
  await withAgent(async (client, agent) => {
    const log = client.log.child({ n: 42, ratio: 0.5, ok: true, missing: null, name: "x" });
    log.info("t {v}", { v: 1 });
    await waitFor(() => agent.allRecords.length >= 1, "the record");
    const byKey = Object.fromEntries(agent.conn.records[0].attrs.map((a) => [a.key, a.tag]));
    assert.deepEqual(byKey, { n: 1, ratio: 2, ok: 3, missing: 0, name: 4 }, "int/double/bool/null/str");
  });
});

test("a child works with no template arguments and with none of its own", async () => {
  await withAgent(async (client, agent) => {
    const log = client.log.child({ requestId: "r" });
    log.info("nothing interesting");
    // An empty binding is a no-op that still returns a usable logger.
    log.child({}).info("still nothing");
    await waitFor(() => agent.allRecords.length >= 2, "both records");
    assert.deepEqual(agent.allRecords[0].attrs, { requestId: "r" });
    assert.deepEqual(agent.allRecords[1].attrs, { requestId: "r" });
    assert.deepEqual(agent.allRecords[0].args, []);
  });
});

test("children survive a reconnect, because keys are re-registered with them", async () => {
  await withAgent(async (client, agent) => {
    const log = client.log.child({ requestId: "r-1" });
    log.info("before {n}", { n: 1 });
    await waitFor(() => agent.allRecords.length >= 1, "the first record");

    agent.dropConnections();
    await waitFor(() => client.stats().connected === false, "the disconnect");
    await waitFor(() => client.stats().connected === true, "the reconnect");

    log.info("before {n}", { n: 2 });
    await waitFor(() => agent.connections.length >= 2 && agent.conn.records.length >= 1, "the record after");
    assert.deepEqual(agent.conn.simpleRecords[0].attrs, { requestId: "r-1" });
  });
});

test("every level, at() and isEnabled are present on a child", async () => {
  await withAgent(async (client, agent) => {
    const log = client.log.child({ requestId: "r" });
    log.trace("a {n}", { n: 1 });
    log.debug("b {n}", { n: 1 });
    log.info("c {n}", { n: 1 });
    log.warn("d {n}", { n: 1 });
    log.error("e {n}", { n: 1 });
    log.fatal("f {n}", { n: 1 });
    log.at(11, "g {n}", { n: 1 });
    await waitFor(() => agent.allRecords.length >= 7, "all seven");
    assert.deepEqual(
      agent.allRecords.slice(0, 7).map((r) => r.severity),
      [1, 5, 9, 13, 17, 21, 11],
    );
    for (const r of agent.allRecords.slice(0, 7)) {
      assert.deepEqual(r.attrs, { requestId: "r" }, "every level carries the binding");
    }
    assert.equal(typeof log.isEnabled, "function");
    assert.equal(log.level, 1);
  });
});

test("a field named __proto__ is a field, not a prototype assignment", async () => {
  await withAgent(async (client, agent) => {
    // A computed key is used because the `{ __proto__: v }` literal form sets
    // the prototype instead of a property, which this test must avoid.
    const fields = { ["__proto__"]: "sneaky", requestId: "r" };
    assert.deepEqual(Object.keys(fields), ["__proto__", "requestId"], "precondition");
    const log = client.log.child(fields);
    log.info("x {n}", { n: 1 });
    await waitFor(() => agent.allRecords.length >= 1, "the record");

    const pairs = agent.conn.records[0].attrs;
    assert.equal(pairs.length, 2, "the field survived as a field");
    assert.deepEqual(
      pairs.map((a) => [a.key, a.value]),
      [
        ["__proto__", "sneaky"],
        ["requestId", "r"],
      ],
    );
  });
});

test("binding more than the attribute cap truncates rather than corrupting the record", async () => {
  await withAgent(async (client, agent) => {
    const many = {};
    for (let i = 0; i < 200; i++) many[`k${i}`] = i;
    const log = client.log.child(many);
    log.info("x {n}", { n: 1 });
    await waitFor(() => agent.allRecords.length >= 1, "the record");
    const rec = agent.conn.records[0];
    assert.ok(rec.attrs.length <= 128, `attrs capped, got ${rec.attrs.length}`);
    assert.deepEqual(rec.args.map((a) => a.value), [1], "the arguments still decode");
  });
});
