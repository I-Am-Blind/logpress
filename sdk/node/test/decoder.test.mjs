import test from "node:test";
import assert from "node:assert/strict";
import { FrameDecoder } from "../dist/esm/internal.js";

/** Build a frame the way the agent would: len = payload + 2, flags, type. */
function frame(type, payload, flags = 1) {
  const f = Buffer.allocUnsafe(6 + payload.length);
  f.writeUInt32LE(payload.length + 2, 0);
  f[4] = flags;
  f[5] = type;
  payload.copy(f, 6);
  return f;
}

function collect() {
  const frames = [];
  const errors = [];
  const dec = new FrameDecoder(
    (flags, type, payload) => frames.push({ flags, type, payload: Buffer.from(payload) }),
    (err) => errors.push(err),
  );
  return { dec, frames, errors };
}

const samples = [
  frame(0x81, Buffer.from([1, 0, 0, 0, 0, 0, 0, 0])),
  frame(0x90, Buffer.alloc(0)),
  frame(0x82, Buffer.from("control payload with some length to it")),
  frame(0x81, Buffer.alloc(9000, 0xab)),
  frame(0x81, Buffer.from([255, 255, 255, 255, 255, 255, 255, 255])),
];
const stream = Buffer.concat(samples);

function assertMatches(frames) {
  assert.equal(frames.length, samples.length, "every frame was decoded");
  for (let i = 0; i < samples.length; i++) {
    assert.equal(frames[i].type, samples[i][5], `frame ${i} type`);
    assert.equal(frames[i].flags, 1, `frame ${i} flags`);
    assert.deepEqual(
      frames[i].payload,
      samples[i].subarray(6),
      `frame ${i} payload`,
    );
  }
}

test("frames split across segments are reassembled: byte at a time", () => {
  const { dec, frames, errors } = collect();
  for (let i = 0; i < stream.length; i++) dec.push(stream.subarray(i, i + 1));
  assert.deepEqual(errors, []);
  assertMatches(frames);
  assert.equal(dec.pending, 0, "nothing is held back at the end");
});

test("frames coalesced into one segment are all decoded", () => {
  const { dec, frames, errors } = collect();
  dec.push(stream);
  assert.deepEqual(errors, []);
  assertMatches(frames);
});

test("arbitrary segment boundaries decode identically", () => {
  // Deterministic splits, including ones that land inside the length field.
  let seed = 12345;
  const rand = (n) => {
    seed = (seed * 1103515245 + 12345) & 0x7fffffff;
    return seed % n;
  };
  for (let trial = 0; trial < 200; trial++) {
    const { dec, frames, errors } = collect();
    let pos = 0;
    while (pos < stream.length) {
      const take = 1 + rand(97);
      dec.push(stream.subarray(pos, pos + take));
      pos += take;
    }
    assert.deepEqual(errors, [], `trial ${trial}`);
    assertMatches(frames);
  }
});

test("a partial frame is held until the rest arrives", () => {
  const { dec, frames } = collect();
  const one = samples[0];
  dec.push(one.subarray(0, 3));
  assert.equal(frames.length, 0);
  assert.equal(dec.pending, 3);
  dec.push(one.subarray(3, 10));
  assert.equal(frames.length, 0);
  dec.push(one.subarray(10));
  assert.equal(frames.length, 1);
  assert.equal(dec.pending, 0);
});

test("an oversized declared length is reported, not allocated", () => {
  const { dec, frames, errors } = collect();
  const bad = Buffer.alloc(6);
  bad.writeUInt32LE(0xffffffff, 0);
  dec.push(bad);
  assert.equal(frames.length, 0);
  assert.equal(errors.length, 1);
  assert.match(errors[0].message, /invalid frame length/);
  // The decoder stays failed instead of resyncing on garbage.
  dec.push(stream);
  assert.equal(frames.length, 0);
});

test("a length below the 2 byte minimum is a protocol error", () => {
  const { dec, errors } = collect();
  const bad = Buffer.alloc(6);
  bad.writeUInt32LE(1, 0);
  dec.push(bad);
  assert.equal(errors.length, 1);
  assert.match(errors[0].message, /invalid frame length/);
});

test("reserved flag bits are a protocol error", () => {
  const { dec, frames, errors } = collect();
  dec.push(frame(0x81, Buffer.alloc(8), 0x03));
  assert.equal(frames.length, 0);
  assert.equal(errors.length, 1);
  assert.match(errors[0].message, /reserved flag bits/);
});

test("a frame at exactly the 16 MiB maximum is accepted", () => {
  const { dec, frames, errors } = collect();
  const payload = Buffer.alloc(16 * 1024 * 1024 - 2, 7);
  const big = frame(0x82, payload);
  for (let pos = 0; pos < big.length; pos += 65536) {
    dec.push(big.subarray(pos, pos + 65536));
  }
  assert.deepEqual(errors, []);
  assert.equal(frames.length, 1);
  assert.equal(frames[0].payload.length, payload.length);
});

test("a handler that throws does not break the decoder", () => {
  const errors = [];
  let n = 0;
  const dec = new FrameDecoder(
    () => {
      n++;
      if (n === 1) throw new Error("handler blew up");
    },
    (err) => errors.push(err),
  );
  dec.push(stream);
  assert.equal(n, samples.length, "later frames still decode");
  assert.equal(errors.length, 1);
  assert.match(errors[0].message, /handler blew up/);
});
