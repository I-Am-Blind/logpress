// Nothing is lost quietly.
//
// The OpenTelemetry JS batch processors discard on a full queue and say
// nothing. The queue in front of the exporter here is this package's own,
// and these tests are the guarantee: what is sent arrives, and what
// cannot be sent is counted and announced, not silently gone.
import assert from "node:assert/strict";
import test from "node:test";

import { init } from "../dist/esm/index.js";
import { OtlpCollector, waitFor } from "../testkit/otlp-collector.mjs";

/** Emit `total` records, yielding to the event loop so exports can complete. */
async function emit(client, total, every = 500) {
  for (let i = 0; i < total; i++) {
    client.log.info("record {i}", { i });
    if (i % every === every - 1) await new Promise((resolve) => setImmediate(resolve));
  }
}

test("50,000 records emitted at speed all arrive, none dropped", async () => {
  const collector = await OtlpCollector.start();
  const warnings = [];
  const client = init({
    service: "checkout",
    endpoint: collector.url,
    instrumentations: false,
    traces: false,
    flushIntervalMs: 10,
    flushOnExit: false,
    onWarn: (m) => warnings.push(m),
  });
  try {
    const total = 50_000;
    await emit(client, total);
    await client.flush();
    await waitFor(() => collector.logs.length >= total, `${total} records at the collector`, 60_000);

    const stats = client.stats();
    assert.equal(stats.droppedRecords, 0, "nothing dropped");
    assert.equal(stats.exportFailures, 0, "nothing failed to export");
    assert.equal(stats.encodeErrors, 0);
    assert.equal(stats.sentRecords, total, `sent ${total}`);
    assert.equal(collector.logs.length, total, "and the collector decoded exactly that many");
    assert.deepEqual(warnings, [], "a run that loses nothing says nothing");

    // Well past 18,432, the point at which the stock processor started
    // dropping; this assertion checks an exact number, not an approximate one.
    assert.ok(total > 18_432, "at a volume the stock processor would have dropped at");
  } finally {
    await client.shutdown();
    await collector.stop();
  }
});

test("a queue that does overflow counts every drop and warns once", async () => {
  const collector = await OtlpCollector.start();
  const warnings = [];
  const client = init({
    service: "checkout",
    endpoint: collector.url,
    instrumentations: false,
    traces: false,
    // Small enough that a synchronous burst cannot fit: export needs a turn
    // of the event loop, and a synchronous loop never gives it one.
    maxBufferRecords: 64,
    maxBatchRecords: 16,
    flushIntervalMs: 10,
    flushOnExit: false,
    onWarn: (m) => warnings.push(m),
  });
  try {
    const total = 5_000;
    for (let i = 0; i < total; i++) client.log.info("record {i}", { i });
    await client.flush();
    await new Promise((resolve) => setTimeout(resolve, 200));

    const stats = client.stats();
    assert.ok(stats.droppedRecords > 0, "the overflow is real");
    assert.equal(
      stats.sentRecords + stats.droppedRecords + stats.bufferedRecords,
      total,
      "every emitted record is accounted for: sent, dropped, or still queued",
    );
    assert.equal(collector.logs.length, stats.sentRecords, "and the collector agrees with the counter");

    assert.equal(warnings.length, 1, "one warning, not one per record");
    assert.match(warnings[0], /full and the oldest are being dropped/);
    assert.match(warnings[0], /maxBufferRecords/, "it names the option that fixes it");
  } finally {
    await client.shutdown();
    await collector.stop();
  }
});

test("the newest records survive an overflow, not the oldest", async () => {
  const collector = await OtlpCollector.start();
  const client = init({
    service: "checkout",
    endpoint: collector.url,
    instrumentations: false,
    traces: false,
    maxBufferRecords: 32,
    maxBatchRecords: 8,
    // One export at a time, so the queue genuinely fills, instead of being
    // emptied into eight concurrent batches before it can.
    maxConcurrentExports: 1,
    flushIntervalMs: 5,
    flushOnExit: false,
    onWarn: () => {},
  });
  try {
    for (let i = 0; i < 200; i++) client.log.info("record {i}", { i });
    await client.flush();
    await new Promise((resolve) => setTimeout(resolve, 200));

    const seen = collector.logs.map((r) => r.attributes.i);
    assert.ok(client.stats().droppedRecords > 0, "the queue really did overflow");
    assert.ok(seen.includes(199), "the last record written is one of the survivors");
    assert.ok(!seen.includes(100), "and a record from the middle of the burst is the one given up");
  } finally {
    await client.shutdown();
    await collector.stop();
  }
});

test("an unreachable endpoint is counted and announced, not swallowed", async () => {
  const collector = await OtlpCollector.start();
  const warnings = [];
  const client = init({
    service: "checkout",
    endpoint: collector.url,
    instrumentations: false,
    traces: false,
    flushIntervalMs: 5,
    flushOnExit: false,
    onWarn: (m) => warnings.push(m),
  });
  try {
    collector.failWith = 503;
    for (let i = 0; i < 10; i++) client.log.info("record {i}", { i });
    await client.flush();
    await waitFor(() => client.stats().exportFailures > 0, "an export failure", 30_000);

    const stats = client.stats();
    assert.equal(stats.connected, false, "connected reflects what the exports actually did");
    assert.ok(stats.lastError !== null, "and the reason is kept");
    assert.equal(warnings.length, 1, "said once");
    assert.match(warnings[0], /cannot export to/);
    assert.match(warnings[0], /--otlp-listen/, "it names what to check");
  } finally {
    collector.failWith = null;
    await client.shutdown();
    await collector.stop();
  }
});

test("records below the level threshold are counted, never queued", async () => {
  const collector = await OtlpCollector.start();
  const client = init({
    service: "checkout",
    endpoint: collector.url,
    instrumentations: false,
    traces: false,
    level: "warn",
    flushIntervalMs: 5,
    flushOnExit: false,
    onWarn: () => {},
  });
  try {
    for (let i = 0; i < 1_000; i++) client.log.debug("record {i}", { i });
    client.log.error("kept {i}", { i: 1 });
    await client.flush();

    const stats = client.stats();
    assert.equal(stats.filteredRecords, 1_000, "filtered is a different number from dropped");
    assert.equal(stats.droppedRecords, 0);
    assert.equal(stats.sentRecords, 1);
    assert.equal(collector.logs.length, 1);
  } finally {
    await client.shutdown();
    await collector.stop();
  }
});
