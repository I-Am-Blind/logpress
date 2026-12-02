import test from "node:test";
import assert from "node:assert/strict";
import { RecordRing } from "../dist/esm/internal.js";

/** Deterministic pseudo-random lengths so a failure reproduces. */
function lcg(seed) {
  let s = seed >>> 0;
  return () => {
    s = (s * 1664525 + 1013904223) >>> 0;
    return s;
  };
}

/** A record is its 4 byte id followed by `len - 4` bytes of id-derived filler. */
function makeRecord(scratch, id, len) {
  scratch.writeUInt32LE(id, 0);
  scratch.fill(id & 0xff, 4, len);
  return len;
}

function readLive(ring) {
  const out = [];
  for (let i = 0; i < ring.count; i++) {
    const off = ring.offsetAt(i);
    const len = ring.lengthAt(i);
    const id = ring.bytes.readUInt32LE(off);
    let ok = true;
    for (let k = 4; k < len; k++) {
      if (ring.bytes[off + k] !== (id & 0xff)) ok = false;
    }
    out.push({ id, len, ok, ts: ring.tsAt(i) });
  }
  return out;
}

test("records round trip through the ring in order", () => {
  const ring = new RecordRing(4096, 16);
  const scratch = Buffer.alloc(256);
  for (let i = 0; i < 5; i++) assert.equal(ring.push(scratch, makeRecord(scratch, i, 20 + i), i * 1.5), true);
  assert.equal(ring.count, 5);
  assert.equal(ring.usedBytes, 20 + 21 + 22 + 23 + 24);
  const live = readLive(ring);
  assert.deepEqual(live.map((r) => r.id), [0, 1, 2, 3, 4]);
  assert.deepEqual(live.map((r) => r.len), [20, 21, 22, 23, 24]);
  assert.deepEqual(live.map((r) => r.ts), [0, 1.5, 3, 4.5, 6]);
  assert.ok(live.every((r) => r.ok), "record bodies are intact");
  assert.equal(ring.droppedRecords, 0);
});

test("overflow drops the oldest records and counts them", () => {
  const ring = new RecordRing(1024, 1000);
  const scratch = Buffer.alloc(256);
  for (let i = 0; i < 200; i++) ring.push(scratch, makeRecord(scratch, i, 100), i);

  assert.ok(ring.count > 0 && ring.count <= 11, `bounded record count, got ${ring.count}`);
  assert.ok(ring.usedBytes <= 1024, "never exceeds the byte bound");
  assert.equal(ring.droppedRecords, 200 - ring.count, "every record not live was counted as dropped");
  const live = readLive(ring);
  // Drop *oldest*: the survivors are the newest ids, contiguous and in order.
  const expected = Array.from({ length: ring.count }, (_, k) => 200 - ring.count + k);
  assert.deepEqual(live.map((r) => r.id), expected, "the newest records survive");
  assert.ok(live.every((r) => r.ok), "surviving bodies are intact");
});

test("the record slot count is a second bound", () => {
  const ring = new RecordRing(1 << 20, 8);
  const scratch = Buffer.alloc(64);
  for (let i = 0; i < 50; i++) ring.push(scratch, makeRecord(scratch, i, 16), i);
  assert.equal(ring.count, 8);
  assert.equal(ring.droppedRecords, 42);
  assert.deepEqual(readLive(ring).map((r) => r.id), [42, 43, 44, 45, 46, 47, 48, 49]);
});

test("a record larger than the whole buffer is refused, not stored", () => {
  const ring = new RecordRing(4096, 16);
  const scratch = Buffer.alloc(8192);
  assert.equal(ring.push(scratch, 5000, 1), false);
  assert.equal(ring.count, 0);
  assert.equal(ring.oversizeRecords, 1);
  assert.equal(ring.droppedRecords, 0);
  assert.equal(ring.push(scratch, makeRecord(scratch, 7, 64), 1), true);
  assert.equal(ring.count, 1);
});

test("wrap-around holds the newest-N invariant under random sizes and shifts", () => {
  const ring = new RecordRing(2048, 32);
  const scratch = Buffer.alloc(512);
  const rand = lcg(0xc0ffee);
  const model = [];
  let dropped = 0;
  let shifted = 0;

  for (let i = 0; i < 4000; i++) {
    const len = 8 + (rand() % 200);
    ring.push(scratch, makeRecord(scratch, i, len), i);
    model.push(i);

    // The ring must always hold exactly the newest `count` records, intact.
    const live = readLive(ring);
    assert.equal(live.length, ring.count);
    assert.deepEqual(
      live.map((r) => r.id),
      model.slice(model.length - ring.count),
      `newest-N invariant broke at push ${i}`,
    );
    assert.ok(live.every((r) => r.ok), `record body corrupted at push ${i}`);
    assert.ok(ring.usedBytes <= 2048);

    dropped = ring.droppedRecords;
    assert.equal(dropped + shifted + ring.count, i + 1, "every record is live, shifted or dropped");

    // Occasionally drain like a flush would.
    if (i % 37 === 0 && ring.count > 2) {
      const k = 1 + (rand() % (ring.count - 1));
      ring.shift(k);
      shifted += k;
      model.splice(0, model.length - ring.count);
    } else {
      model.splice(0, model.length - ring.count);
    }
  }
});

test("clear resets the ring but keeps the counters", () => {
  const ring = new RecordRing(1024, 16);
  const scratch = Buffer.alloc(128);
  for (let i = 0; i < 40; i++) ring.push(scratch, makeRecord(scratch, i, 100), i);
  const droppedBefore = ring.droppedRecords;
  ring.clear();
  assert.equal(ring.count, 0);
  assert.equal(ring.usedBytes, 0);
  assert.equal(ring.droppedRecords, droppedBefore);
  assert.equal(ring.push(scratch, makeRecord(scratch, 99, 40), 1), true);
  assert.deepEqual(readLive(ring).map((r) => r.id), [99]);
});
