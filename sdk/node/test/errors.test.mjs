// Error ergonomics.
//
// `Error.message` and `Error.stack` are non-enumerable, so a naive
// JSON-shaped logger turns an Error into `{}`. Here there is no magic key
// and no position rule: an Error anywhere in the arguments or the
// attributes is expanded, since the SDK sees the values before anything is
// formatted.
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

test("an Error argument keeps its name, message and stack", async () => {
  await withAgent(async (client, agent) => {
    const err = new TypeError("card declined");
    client.log.error("charge failed {code} {err}", { code: 402, err });
    await waitFor(() => agent.allRecords.length >= 1, "the record");

    const [rec] = agent.allRecords;
    assert.deepEqual(rec.args, [402, "TypeError: card declined"], "the placeholder still renders");
    assert.equal(rec.attrs["exception.type"], "TypeError");
    assert.equal(rec.attrs["exception.message"], "card declined");
    assert.ok(
      rec.attrs["exception.stacktrace"].startsWith("TypeError: card declined"),
      "the stack is captured, not discarded",
    );
    assert.ok(
      rec.attrs["exception.stacktrace"].includes("errors.test.mjs"),
      "and it names the frame that threw",
    );
    assert.ok(!("exception.cause" in rec.attrs), "no cause key when there is no cause");
  });
});

test("an Error passed as an attribute is expanded too", async () => {
  await withAgent(async (client, agent) => {
    client.log.error("charge failed {code}", { code: 402 }, { err: new RangeError("nope") });
    await waitFor(() => agent.allRecords.length >= 1, "the record");
    const [rec] = agent.allRecords;
    assert.equal(rec.attrs.err, "RangeError: nope", "the attribute itself is still written");
    assert.equal(rec.attrs["exception.type"], "RangeError");
    assert.equal(rec.attrs["exception.message"], "nope");
  });
});

test("Error.cause travels, which winston still does not do", async () => {
  await withAgent(async (client, agent) => {
    const err = new Error("outer", { cause: new Error("inner") });
    client.log.error("failed {err}", { err });
    await waitFor(() => agent.allRecords.length >= 1, "the record");
    assert.equal(agent.allRecords[0].attrs["exception.cause"], "Error: inner");
  });
});

test("a subclass with extra properties reports its own name", async () => {
  await withAgent(async (client, agent) => {
    class PaymentError extends Error {
      constructor(msg) {
        super(msg);
        this.name = "PaymentError";
      }
    }
    client.log.error("failed {err}", { err: new PaymentError("declined") });
    await waitFor(() => agent.allRecords.length >= 1, "the record");
    assert.equal(agent.allRecords[0].attrs["exception.type"], "PaymentError");
    assert.equal(agent.allRecords[0].attrs["exception.message"], "declined");
  });
});

test("the first Error wins, so two of them cannot double the attribute set", async () => {
  await withAgent(async (client, agent) => {
    client.log.error("a {x} b {y}", { x: new Error("first"), y: new Error("second") });
    await waitFor(() => agent.allRecords.length >= 1, "the record");
    const rec = agent.conn.records[0];
    assert.equal(rec.attrs.filter((a) => a.key === "exception.message").length, 1);
    assert.equal(agent.allRecords[0].attrs["exception.message"], "first");
    // Both still render in the message; only the structured expansion is one.
    assert.deepEqual(agent.allRecords[0].args, ["Error: first", "Error: second"]);
  });
});

test("the exception keys are registered once, not once per error", async () => {
  await withAgent(async (client, agent) => {
    for (let i = 0; i < 50; i++) client.log.error("failed {err}", { err: new Error(`e${i}`) });
    await waitFor(() => agent.allRecords.length >= 50, "every record");
    const excKeys = [...agent.conn.keys.values()].filter((k) => k.startsWith("exception."));
    assert.deepEqual(excKeys.sort(), [
      "exception.cause",
      "exception.message",
      "exception.stacktrace",
      "exception.type",
    ]);
    assert.equal(client.stats().keys, 4);
  });
});

test("an error combines with a child logger's bound fields", async () => {
  await withAgent(async (client, agent) => {
    const log = client.log.child({ requestId: "r-1" });
    log.error("failed {err}", { err: new Error("boom") });
    await waitFor(() => agent.allRecords.length >= 1, "the record");
    const { attrs } = agent.allRecords[0];
    assert.equal(attrs.requestId, "r-1");
    assert.equal(attrs["exception.message"], "boom");
  });
});

test("a stack longer than the 256 byte value cap is truncated, not dropped", async () => {
  await withAgent(async (client, agent) => {
    // Deep recursion makes a stack far longer than any single wire value.
    function deep(n) {
      if (n === 0) throw new Error("deep");
      return deep(n - 1);
    }
    let err;
    try {
      deep(60);
    } catch (e) {
      err = e;
    }
    assert.ok(err.stack.length > 256, "precondition: the stack really is long");
    client.log.error("failed {err}", { err });
    await waitFor(() => agent.allRecords.length >= 1, "the record");
    const stack = agent.allRecords[0].attrs["exception.stacktrace"];
    assert.ok(Buffer.byteLength(stack, "utf8") <= 256, "capped like every other string value");
    assert.ok(err.stack.startsWith(stack), "truncation only removes a suffix");
    assert.ok(stack.length > 0, "the top frames survive");
  });
});

test("an Error with no stack still yields its type and message", async () => {
  await withAgent(async (client, agent) => {
    const err = new Error("stackless");
    delete err.stack;
    client.log.error("failed {err}", { err });
    await waitFor(() => agent.allRecords.length >= 1, "the record");
    const rec = agent.conn.records[0];
    assert.equal(agent.allRecords[0].attrs["exception.type"], "Error");
    const stack = rec.attrs.find((a) => a.key === "exception.stacktrace");
    assert.equal(stack.tag, 0, "an absent stack is a null, not a missing key");
  });
});

test("a plain object that is not an Error is untouched", async () => {
  await withAgent(async (client, agent) => {
    client.log.info("thing {t}", { t: { name: "Error", message: "impostor", stack: "fake" } });
    await waitFor(() => agent.allRecords.length >= 1, "the record");
    assert.deepEqual(agent.allRecords[0].attrs, {}, "no exception attributes were invented");
    assert.equal(agent.allRecords[0].args[0], "[object Object]");
  });
});

test("an Error bound to a child is expanded once, at child() time", async () => {
  await withAgent(async (client, agent) => {
    const log = client.log.child({ cause: new Error("startup failed") });
    log.error("retrying {n}", { n: 1 });
    log.error("retrying {n}", { n: 2 });
    await waitFor(() => agent.allRecords.length >= 2, "both records");
    for (const rec of agent.allRecords.slice(0, 2)) {
      assert.equal(rec.attrs["exception.type"], "Error");
      assert.equal(rec.attrs["exception.message"], "startup failed");
      assert.equal(rec.attrs.cause, "Error: startup failed");
    }
  });
});
