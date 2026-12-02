import test from "node:test";
import assert from "node:assert/strict";
import {
  MAX_STR_BYTES,
  writeStr,
  writeUvarint,
  writeSvarint,
  writeValue,
  uvarintLen,
} from "../dist/esm/internal.js";
import { Reader, TAG } from "../testkit/mock-agent.mjs";

const scratch = Buffer.alloc(4096);

function roundTripStr(s, maxBytes) {
  const end = maxBytes === undefined ? writeStr(scratch, 0, s) : writeStr(scratch, 0, s, maxBytes);
  const r = new Reader(scratch.subarray(0, end));
  const out = r.str();
  assert.equal(r.pos, end, "the length prefix must match the bytes written");
  return out;
}

function encodedValue(v) {
  const end = writeValue(scratch, 0, v);
  const r = new Reader(scratch.subarray(0, end));
  const out = r.value();
  assert.equal(r.pos, end, "value must consume exactly what was written");
  return out;
}

test("uvarint round trips, including past 2^32", () => {
  const cases = [
    0, 1, 127, 128, 129, 255, 256, 16383, 16384, 2 ** 21 - 1, 2 ** 21, 2 ** 28,
    2 ** 31 - 1, 2 ** 31, 2 ** 32 - 1, 2 ** 32, 2 ** 40, 2 ** 49 + 12345,
    Number.MAX_SAFE_INTEGER,
  ];
  for (const v of cases) {
    const end = writeUvarint(scratch, 0, v);
    assert.equal(end, uvarintLen(v), `uvarintLen disagrees for ${v}`);
    const r = new Reader(scratch.subarray(0, end));
    assert.equal(r.uvarint(), v, `uvarint round trip failed for ${v}`);
    assert.equal(r.pos, end);
  }
});

test("svarint round trips both signs", () => {
  const cases = [
    0, -1, 1, -2, 2, 63, -64, 64, -65, 1e6, -1e6, 2 ** 31, -(2 ** 31),
    2 ** 45, -(2 ** 45), Number.MAX_SAFE_INTEGER, -Number.MAX_SAFE_INTEGER,
  ];
  for (const v of cases) {
    const end = writeSvarint(scratch, 0, v);
    const r = new Reader(scratch.subarray(0, end));
    assert.equal(r.svarint(), v, `svarint round trip failed for ${v}`);
    assert.equal(r.pos, end);
  }
});

test("strings shorter than the cap survive unchanged", () => {
  for (const s of ["", "a", "hello world", "ünïcødé", "😀😀😀", "a".repeat(255), "a".repeat(256)]) {
    assert.equal(roundTripStr(s), s, `mangled ${JSON.stringify(s)}`);
  }
});

test("strings are truncated to 256 bytes at a UTF-8 boundary", () => {
  const check = (input, expectBytes, why) => {
    const out = roundTripStr(input);
    const bytes = Buffer.byteLength(out, "utf8");
    assert.equal(bytes, expectBytes, `${why}: expected ${expectBytes} bytes, got ${bytes}`);
    assert.ok(bytes <= MAX_STR_BYTES, "never exceeds the 256 byte cap");
    assert.ok(input.startsWith(out), "truncation only ever removes a suffix");
    // Re-encoding is stable, which is only true if no code point was split.
    assert.equal(Buffer.from(out, "utf8").toString("utf8"), out, "output is valid UTF-8");
    assert.ok(!out.includes("�"), "no replacement character was introduced");
    return out;
  };

  check("a".repeat(300), 256, "ascii over the cap");
  check("a".repeat(256), 256, "ascii exactly at the cap");

  // A 4 byte emoji straddling the limit: bytes 254..257 do not fit, so it goes.
  const straddle4 = "a".repeat(254) + "\u{1F600}" + "tail";
  const out4 = check(straddle4, 254, "4 byte emoji straddling byte 256");
  assert.ok(!out4.includes("\u{1F600}"), "the straddling emoji is dropped whole");

  // The same emoji ending exactly on the boundary is kept.
  const exact4 = "a".repeat(252) + "\u{1F600}" + "tail";
  const outExact = check(exact4, 256, "4 byte emoji ending exactly at 256");
  assert.ok(outExact.endsWith("\u{1F600}"), "an emoji that fits exactly is kept");

  // 3 byte code point straddling the limit.
  check("a".repeat(254) + "€€", 254, "3 byte euro sign straddling");
  check("a".repeat(253) + "€€", 256, "3 byte euro sign ending exactly at 256");

  // 2 byte code point straddling the limit.
  check("a".repeat(255) + "éé", 255, "2 byte e-acute straddling");

  // All multi-byte: 128 emoji = 512 bytes, cap lands on a code point boundary.
  const emoji = "\u{1F600}".repeat(128);
  const outEmoji = check(emoji, 256, "all emoji");
  assert.equal([...outEmoji].length, 64, "exactly 64 emoji fit in 256 bytes");
});

test("lone surrogates become U+FFFD rather than invalid UTF-8", () => {
  const out = roundTripStr("ab\uD83D");
  assert.equal(out, "ab�");
  assert.equal(Buffer.byteLength(out, "utf8"), 5);
});

test("tagged values follow the WIRE.md type rules", () => {
  assert.deepEqual(encodedValue(42), { tag: TAG.INT, value: 42 });
  assert.deepEqual(encodedValue(-42), { tag: TAG.INT, value: -42 });
  assert.deepEqual(encodedValue(0), { tag: TAG.INT, value: 0 });
  assert.deepEqual(encodedValue(Number.MAX_SAFE_INTEGER), {
    tag: TAG.INT,
    value: Number.MAX_SAFE_INTEGER,
  });
  // Not a safe integer -> double.
  assert.deepEqual(encodedValue(1.5), { tag: TAG.DOUBLE, value: 1.5 });
  assert.deepEqual(encodedValue(2 ** 53), { tag: TAG.DOUBLE, value: 2 ** 53 });
  assert.deepEqual(encodedValue(NaN).tag, TAG.DOUBLE);
  assert.ok(Number.isNaN(encodedValue(NaN).value));
  assert.deepEqual(encodedValue(Infinity), { tag: TAG.DOUBLE, value: Infinity });
  assert.deepEqual(encodedValue(-0).tag, TAG.INT);

  assert.deepEqual(encodedValue(true), { tag: TAG.BOOL, value: true });
  assert.deepEqual(encodedValue(false), { tag: TAG.BOOL, value: false });
  assert.deepEqual(encodedValue(null), { tag: TAG.NULL, value: null });
  assert.deepEqual(encodedValue(undefined), { tag: TAG.NULL, value: null });
  assert.deepEqual(encodedValue("hi"), { tag: TAG.STR, value: "hi" });

  // bigint inside the safe range is an int, outside it is text.
  assert.deepEqual(encodedValue(7n), { tag: TAG.INT, value: 7 });
  assert.deepEqual(encodedValue(2n ** 70n), { tag: TAG.STR, value: (2n ** 70n).toString() });

  // Uint8Array uses the bytes tag.
  const b = encodedValue(Uint8Array.from([1, 2, 3]));
  assert.equal(b.tag, TAG.BYTES);
  assert.deepEqual([...b.value], [1, 2, 3]);

  // Everything else takes the cheap String() fallback, never JSON.
  assert.deepEqual(encodedValue({ a: 1 }), { tag: TAG.STR, value: "[object Object]" });
  assert.deepEqual(encodedValue([1, 2]), { tag: TAG.STR, value: "1,2" });
  assert.deepEqual(encodedValue(new Error("boom")), { tag: TAG.STR, value: "Error: boom" });
  assert.deepEqual(encodedValue(Symbol("s")), { tag: TAG.STR, value: "Symbol(s)" });
  assert.equal(encodedValue(() => {}).tag, TAG.STR);
});

test("hostile values do not throw and do not produce garbage lengths", () => {
  const hostile = [
    Object.create(null),
    { toString() { throw new Error("no"); } },
    new Proxy({}, { get() { throw new Error("nope"); } }),
    { a: { b: { c: {} } } },
  ];
  for (const v of hostile) {
    const out = encodedValue(v);
    assert.equal(out.tag, TAG.STR);
    assert.equal(typeof out.value, "string");
  }
});
