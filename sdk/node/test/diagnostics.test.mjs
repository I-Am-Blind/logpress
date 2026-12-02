// What a developer sees when it is not working.
//
// The SDK has exactly two things it can say: it cannot reach the agent, and
// it is throwing records away. Each is said once, with the count and the
// knob that changes it.
import test from "node:test";
import assert from "node:assert/strict";
import { init } from "../dist/esm/index.js";
import { MockAgent, waitFor, deadSocketPath } from "../testkit/mock-agent.mjs";

test("the unreachable warning names the endpoint and how to change it", async () => {
  const warnings = [];
  const client = init({
    service: "checkout",
    endpoint: `unix:${deadSocketPath()}`,
    flushIntervalMs: 5,
    reconnectInitialMs: 5,
    flushOnExit: false,
    onWarn: (m) => warnings.push(m),
  });
  try {
    await waitFor(() => warnings.length >= 1, "the warning");
    await new Promise((r) => setTimeout(r, 60));

    assert.equal(warnings.length, 1, "still exactly one, however many retries happen");
    const [w] = warnings;
    assert.match(w, /\[logpress\]/);
    assert.match(w, /agent unreachable/);
    assert.match(w, /absent\.sock/, "names the endpoint it actually tried");
    assert.match(w, /LOGPRESS_ENDPOINT/, "says how to point it elsewhere");
    assert.match(w, /stats\(\)/, "points at the thing that has the detail");
    assert.match(w, /once/);
  } finally {
    await client.shutdown();
  }
});

test("dropping records earns its own one-time warning, with the count", async () => {
  const warnings = [];
  const client = init({
    service: "checkout",
    endpoint: `unix:${deadSocketPath()}`,
    // Small enough that a modest burst overflows it.
    maxBufferBytes: 4096,
    maxBufferRecords: 32,
    flushIntervalMs: 5,
    reconnectInitialMs: 5,
    flushOnExit: false,
    onWarn: (m) => warnings.push(m),
  });
  try {
    for (let i = 0; i < 5000; i++) client.log.info("user {userId} paid {amountCents}", { userId: i, amountCents: i });
    await waitFor(() => warnings.some((w) => /dropped/.test(w)), "the drop warning");
    await new Promise((r) => setTimeout(r, 60));

    const drops = warnings.filter((w) => /dropped/.test(w));
    assert.equal(drops.length, 1, "printed once, not once per timer tick");
    const [w] = drops;
    assert.match(w, /dropped \d+ log records/);
    assert.match(w, /not connected/, "says why, since a live agent is a different problem");
    assert.match(w, /maxBufferBytes/, "names a knob");
    assert.match(w, /stats\(\)\.droppedRecords/);
    assert.ok(client.stats().droppedRecords > 0);
  } finally {
    await client.shutdown();
  }
});

test("the two warnings are independent: a healthy but slow agent still warns about drops", async () => {
  const agent = await MockAgent.start();
  const warnings = [];
  const client = init({
    service: "checkout",
    endpoint: agent.endpoint,
    maxBufferBytes: 4096,
    maxBufferRecords: 32,
    // Never flush on the timer during the burst, so the buffer is the only sink.
    flushIntervalMs: 20,
    flushOnExit: false,
    onWarn: (m) => warnings.push(m),
  });
  try {
    await waitFor(() => client.stats().connected, "the connection");
    for (let i = 0; i < 20_000; i++) client.log.info("user {userId} paid {amountCents}", { userId: i, amountCents: i });
    await waitFor(() => warnings.some((w) => /dropped/.test(w)), "the drop warning");

    const w = warnings.find((x) => /dropped/.test(x));
    assert.match(w, /connected but not draining/, "the connected case reads differently");
    assert.ok(!warnings.some((x) => /unreachable/.test(x)), "no unreachable warning: it was reachable");
  } finally {
    await client.shutdown();
    await agent.stop();
  }
});

test("a throwing onWarn cannot take the host application down", async () => {
  const client = init({
    service: "checkout",
    endpoint: `unix:${deadSocketPath()}`,
    maxBufferBytes: 4096,
    maxBufferRecords: 32,
    flushIntervalMs: 5,
    reconnectInitialMs: 5,
    flushOnExit: false,
    onWarn: () => {
      throw new Error("the host's logger is broken too");
    },
  });
  try {
    for (let i = 0; i < 5000; i++) client.log.info("x {i}", { i });
    await waitFor(() => client.stats().droppedRecords > 0, "drops");
    await new Promise((r) => setTimeout(r, 60));
    assert.equal(client.stats().encodeErrors, 0);
    client.log.info("still working {n}", { n: 1 });
  } finally {
    await client.shutdown();
  }
});

test("stats() reports the counters the warnings point at", async () => {
  const agent = await MockAgent.start();
  const client = init({
    service: "checkout",
    endpoint: agent.endpoint,
    flushIntervalMs: 5,
    flushOnExit: false,
    onWarn: () => {},
  });
  try {
    client.log.child({ requestId: "r" }).info("x {n}", { n: 1 });
    client.setLevel("error");
    client.log.debug("filtered {n}", { n: 1 });
    await waitFor(() => agent.allRecords.length >= 1, "the record");

    const s = client.stats();
    for (const k of ["level", "filteredRecords", "childLoggers", "droppedRecords", "sentRecords"]) {
      assert.ok(k in s, `stats() reports ${k}`);
    }
    assert.equal(s.level, 17);
    assert.equal(s.filteredRecords, 1);
    assert.equal(s.childLoggers, 1);
  } finally {
    await client.shutdown();
    await agent.stop();
  }
});

test("a template with no placeholders keeps the fields the caller passed", async () => {
  // The alternative, reading by placeholder name and finding none, writes
  // nothing: a silent data loss.
  const agent = await MockAgent.start();
  const client = init({
    service: "checkout",
    endpoint: agent.endpoint,
    flushIntervalMs: 5,
    flushOnExit: false,
    onWarn: () => {},
  });
  try {
    client.log.info("server started", { port: 8080, tls: true });
    client.log.info("also fine", null, { explicit: 1 });
    await waitFor(() => agent.allRecords.length >= 2, "both records");
    assert.deepEqual(agent.allRecords[0].args, [], "n_args still matches n_params");
    assert.deepEqual(agent.allRecords[0].attrs, { port: 8080, tls: true });
    assert.deepEqual(agent.allRecords[1].attrs, { explicit: 1 });
    assert.deepEqual(agent.allErrors, []);
  } finally {
    await client.shutdown();
    await agent.stop();
  }
});
