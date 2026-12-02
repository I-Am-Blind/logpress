/**
 * Wire constants and primitive encoders for the logpress SDK <-> agent protocol.
 * See docs/WIRE.md. Everything here is written for the hot path: no allocation,
 * caller-supplied buffers, offsets in and out.
 */

export const PROTOCOL_VERSION = 3;

/** Maximum declared frame length (docs/WIRE.md "Framing"). */
export const MAX_FRAME_LEN = 16 * 1024 * 1024;

/** Frame header: u32 length + u8 flags + u8 type. */
export const FRAME_HEADER_LEN = 6;

/** flags bit0: 0 = client->agent, 1 = agent->client. */
export const DIR_CLIENT_TO_AGENT = 0;
export const DIR_AGENT_TO_CLIENT = 1;

export const FRAME_HELLO = 0x01;
export const FRAME_TEMPLATE_REG = 0x02;
export const FRAME_KEY_REG = 0x03;
export const FRAME_LOG_BATCH = 0x04;
export const FRAME_PING = 0x10;

export const FRAME_ACK = 0x81;
export const FRAME_CONTROL = 0x82;
export const FRAME_PONG = 0x90;

export const TAG_NULL = 0;
export const TAG_INT = 1;
export const TAG_DOUBLE = 2;
export const TAG_BOOL = 3;
export const TAG_STR = 4;
export const TAG_BYTES = 5;

/** docs/WIRE.md: "Strings are truncated to 256 bytes at a UTF-8 boundary by the SDK". */
export const MAX_STR_BYTES = 256;

/** Worst case bytes a single tagged value can occupy: tag + uvarint(256) + 256. */
export const MAX_VALUE_BYTES = 1 + 2 + MAX_STR_BYTES;

/** OTel severity numbers. */
export const SEV_TRACE = 1;
export const SEV_DEBUG = 5;
export const SEV_INFO = 9;
export const SEV_WARN = 13;
export const SEV_ERROR = 17;
export const SEV_FATAL = 21;

/** Bytes `writeUvarint` will emit for `v` (v >= 0, integer, <= 2^53-1). */
export function uvarintLen(v: number): number {
  let n = 1;
  while (v > 127) {
    v = v > 0xffffffff ? Math.floor(v / 128) : v >>> 7;
    n++;
  }
  return n;
}

/**
 * Unsigned LEB128. `v` must be a non-negative integer <= Number.MAX_SAFE_INTEGER.
 * Returns the offset just past the last byte written.
 */
export function writeUvarint(b: Uint8Array, p: number, v: number): number {
  while (v > 127) {
    if (v > 0xffffffff) {
      b[p++] = (v % 128) | 0x80;
      v = Math.floor(v / 128);
    } else {
      b[p++] = (v & 0x7f) | 0x80;
      v = v >>> 7;
    }
  }
  b[p++] = v;
  return p;
}

/** zigzag(v) = (v << 1) ^ (v >> 63), computed in doubles so it works past 2^31. */
export function zigzag(v: number): number {
  return v < 0 ? -v * 2 - 1 : v * 2;
}

/** Doubling stays exact up to 2^52; past that zigzag needs 64 bit arithmetic. */
const ZIGZAG_EXACT_LIMIT = 4503599627370496; // 2^52

/** Signed LEB128 (zigzag). `v` must be a safe integer. */
export function writeSvarint(b: Uint8Array, p: number, v: number): number {
  if (v >= -ZIGZAG_EXACT_LIMIT && v <= ZIGZAG_EXACT_LIMIT) {
    return writeUvarint(b, p, v < 0 ? -v * 2 - 1 : v * 2);
  }
  // Cold path: |v| > 2^52, where v * 2 would round. Exact in BigInt.
  const x = BigInt(v);
  return writeUvarintBig(b, p, BigInt.asUintN(64, (x << 1n) ^ (x >> 63n)));
}

function writeUvarintBig(b: Uint8Array, p: number, v: bigint): number {
  while (v > 127n) {
    b[p++] = Number(v & 0x7fn) | 0x80;
    v >>= 7n;
  }
  b[p++] = Number(v);
  return p;
}

/**
 * uvarint length prefix + UTF-8 bytes, truncated to `maxBytes` at a UTF-8
 * code point boundary.
 *
 * Buffer#write never emits a partial code point: given a byte budget it stops
 * at the last code point that fits entirely, so truncation is boundary-safe by
 * construction (unit tested in test/encoding.test.mjs). Lone surrogates are
 * replaced with U+FFFD by the same encoder, so the output is always valid UTF-8.
 *
 * The length prefix is one byte for < 128 bytes and two for the rest; the
 * string is written speculatively at p+1 and shifted by one on the rare long
 * path, which keeps the common case free of a length precomputation.
 */
export function writeStr(b: Buffer, p: number, s: string, maxBytes: number = MAX_STR_BYTES): number {
  // Buffer#write throws if the byte budget exceeds the room left in the buffer,
  // so clamp it. Callers size their buffers for the full budget; this is a
  // backstop that turns a would-be throw into a shorter string.
  const room = b.length - p - 2;
  if (room <= 0) {
    b[p] = 0;
    return p + 1;
  }
  const n = b.write(s, p + 1, maxBytes < room ? maxBytes : room, "utf8");
  if (n < 0x80) {
    b[p] = n;
    return p + 1 + n;
  }
  b.copyWithin(p + 2, p + 1, p + 1 + n);
  b[p] = (n & 0x7f) | 0x80;
  b[p + 1] = n >>> 7;
  return p + 2 + n;
}

/**
 * Encode one tagged value (docs/WIRE.md "Tagged value").
 *
 * Type rules: safe integers -> int, other numbers -> double, booleans -> bool,
 * strings -> truncated UTF-8, null/undefined -> null, everything else -> a
 * cheap String() fallback (never JSON.stringify).
 */
export function writeValue(b: Buffer, p: number, v: unknown): number {
  switch (typeof v) {
    case "number":
      if (Number.isSafeInteger(v)) {
        b[p++] = TAG_INT;
        return writeSvarint(b, p, v);
      }
      b[p] = TAG_DOUBLE;
      b.writeDoubleLE(v, p + 1);
      return p + 9;
    case "string":
      b[p++] = TAG_STR;
      return writeStr(b, p, v);
    case "boolean":
      b[p] = TAG_BOOL;
      b[p + 1] = v ? 1 : 0;
      return p + 2;
    case "undefined":
      b[p++] = TAG_NULL;
      return p;
    case "object":
      if (v === null) {
        b[p++] = TAG_NULL;
        return p;
      }
      return writeFallback(b, p, v);
    default:
      return writeFallback(b, p, v);
  }
}

/** Cold path: bigint, symbol, function, object. Never throws. */
function writeFallback(b: Buffer, p: number, v: unknown): number {
  if (typeof v === "bigint") {
    if (v <= 9007199254740991n && v >= -9007199254740991n) {
      b[p++] = TAG_INT;
      return writeSvarint(b, p, Number(v));
    }
    b[p++] = TAG_STR;
    return writeStr(b, p, v.toString());
  }
  if (v instanceof Uint8Array) {
    const n = v.length <= MAX_STR_BYTES ? v.length : MAX_STR_BYTES;
    b[p++] = TAG_BYTES;
    p = writeUvarint(b, p, n);
    b.set(n === v.length ? v : v.subarray(0, n), p);
    return p + n;
  }
  let s: string;
  try {
    s = String(v);
  } catch {
    s = "[unstringifiable]";
  }
  b[p++] = TAG_STR;
  return writeStr(b, p, s);
}
