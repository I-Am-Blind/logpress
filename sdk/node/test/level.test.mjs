// Severity threshold and the guard that goes with it.
//
// The threshold is the first branch in the call, so a filtered record costs
// one compare; nothing is formatted first. `isEnabled` exists for the one
// case that remains: argument construction the caller pays for.
import test from "node:test";
import assert from "node:assert/strict";
import { init } from "../dist/esm/index.js";
import { MockAgent, waitFor } from "../testkit/mock-agent.mjs";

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

test("everything is recorded by default: the premise is that a record is cheap", async () => {
  await withAgent(async (client, agent) => {
    client.log.trace("t {n}", { n: 1 });
    client.log.debug("d {n}", { n: 1 });
    await waitFor(() => agent.allRecords.length >= 2, "both records");
    assert.equal(client.stats().level, 1);
    assert.equal(client.stats().filteredRecords, 0);
    assert.equal(client.log.isEnabled("trace"), true);
  });
});

test("a threshold drops records below it, and counts them", async () => {
  await withAgent(
    async (client, agent) => {
      client.log.trace("t {n}", { n: 1 });
      client.log.debug("d {n}", { n: 1 });
      client.log.info("i {n}", { n: 1 });
      client.log.error("e {n}", { n: 1 });
      await waitFor(() => agent.allRecords.length >= 2, "the two kept records");
      await new Promise((r) => setTimeout(r, 30));

      assert.deepEqual(
        agent.allRecords.map((r) => r.template),
        ["i {n}", "e {n}"],
      );
      assert.equal(client.stats().filteredRecords, 2);
      // A filtered call site is never registered: nothing was encoded at all.
      assert.equal(agent.conn.templates.size, 2);
      assert.equal(client.stats().sites, 2);
    },
    { level: "info" },
  );
});

test("isEnabled answers for names and for severity numbers", async () => {
  await withAgent(
    async (client) => {
      const log = client.log;
      assert.equal(log.level, 13);
      assert.equal(log.isEnabled("trace"), false);
      assert.equal(log.isEnabled("debug"), false);
      assert.equal(log.isEnabled("info"), false);
      assert.equal(log.isEnabled("warn"), true);
      assert.equal(log.isEnabled("error"), true);
      assert.equal(log.isEnabled("fatal"), true);
      assert.equal(log.isEnabled(1), false);
      assert.equal(log.isEnabled(13), true);
      assert.equal(log.isEnabled(24), true);
      // Nonsense is treated as INFO instead of throwing at a log site.
      assert.equal(log.isEnabled("nonsense"), false);
      // A name that happens to exist on Object.prototype must resolve to
      // nothing, not to Object.prototype.constructor.
      assert.equal(log.isEnabled("constructor"), false);
      assert.equal(log.isEnabled("toString"), false);
      client.setLevel("__proto__");
      assert.equal(client.stats().level, 13, "an unknown name leaves the threshold alone");
      assert.equal(typeof client.stats().level, "number");
    },
    { level: "warn" },
  );
});

test("setLevel takes effect immediately, on children too", async () => {
  await withAgent(async (client, agent) => {
    const child = client.log.child({ requestId: "r" });
    client.setLevel("error");
    assert.equal(child.level, 17, "a child reads the one shared threshold");
    assert.equal(child.isEnabled("info"), false);

    child.info("suppressed {n}", { n: 1 });
    child.error("kept {n}", { n: 1 });
    await waitFor(() => agent.allRecords.length >= 1, "the kept record");
    await new Promise((r) => setTimeout(r, 30));
    assert.deepEqual(
      agent.allRecords.map((r) => r.template),
      ["kept {n}"],
    );

    client.setLevel("trace");
    child.info("kept now {n}", { n: 1 });
    await waitFor(() => agent.allRecords.length >= 2, "the record after re-enabling");
    assert.equal(agent.allRecords[1].template, "kept now {n}");
  });
});

test("`off` silences everything, including at()", async () => {
  await withAgent(
    async (client, agent) => {
      for (const m of ["trace", "debug", "info", "warn", "error", "fatal"]) client.log[m]("x {n}", { n: 1 });
      client.log.at(24, "highest {n}", { n: 1 });
      await new Promise((r) => setTimeout(r, 40));
      assert.equal(agent.allRecords.length, 0);
      assert.equal(client.stats().filteredRecords, 7);
      assert.equal(client.log.isEnabled(24), false);
    },
    { level: "off" },
  );
});

test("LOGPRESS_LEVEL configures the threshold, and the option beats it", async () => {
  const saved = process.env.LOGPRESS_LEVEL;
  try {
    process.env.LOGPRESS_LEVEL = "warn";
    await withAgent(async (client) => {
      assert.equal(client.stats().level, 13, "the environment set it");
    });
    await withAgent(
      async (client) => {
        assert.equal(client.stats().level, 5, "the option wins over the environment");
      },
      { level: "debug" },
    );
    // A typo must not silently mute the application.
    process.env.LOGPRESS_LEVEL = "lowd";
    await withAgent(async (client) => {
      assert.equal(client.stats().level, 1, "an unparseable level falls back to everything");
    });
  } finally {
    if (saved === undefined) delete process.env.LOGPRESS_LEVEL;
    else process.env.LOGPRESS_LEVEL = saved;
  }
});

test("at() is clamped before it is filtered", async () => {
  await withAgent(
    async (client, agent) => {
      client.log.at(999, "clamped to info {n}", { n: 1 }); // out of range -> INFO -> kept
      client.log.at(5, "debug {n}", { n: 1 }); // below the threshold -> dropped
      await waitFor(() => agent.allRecords.length >= 1, "the kept record");
      await new Promise((r) => setTimeout(r, 30));
      assert.equal(agent.allRecords.length, 1);
      assert.equal(agent.allRecords[0].severity, 9);
    },
    { level: "info" },
  );
});
