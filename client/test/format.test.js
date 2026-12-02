import { test } from "node:test";
import assert from "node:assert/strict";
import { int, dec, compact, bytes, millis, nanos, pct, perSecond, count, change, sentence, atLeast } from "../ui/js/lib/format.js";

test("integers are grouped in the given locale", () => {
  assert.equal(int(11351504, "en-US"), "11,351,504");
  assert.equal(int(0, "en-US"), "0");
  assert.equal(int(NaN), "–");
  assert.equal(dec(3.505, 1, "en-US"), "3.5");
  assert.equal(dec(12, 1, "en-US"), "12");
});

test("compact counts", () => {
  assert.equal(compact(950), "950");
  assert.equal(compact(3200), "3.2k");
  assert.equal(compact(45_000), "45k");
  assert.equal(compact(11_351_504), "11.4M");
  assert.equal(compact(2_000_000_000), "2B");
});

test("sizes are decimal, as a file browser counts them", () => {
  assert.equal(bytes(512), "512 bytes");
  assert.equal(bytes(4_574_050), "4.6 MB");
  assert.equal(bytes(458_145_796), "458 MB");
  assert.equal(bytes(1_455_952_962), "1.5 GB");
  assert.equal(bytes(-1), "–");
});

test("durations", () => {
  assert.equal(millis(0.4), "under 1 ms");
  assert.equal(millis(80.9), "81 ms");
  assert.equal(millis(1681), "1.7 s");
  assert.equal(millis(61_000), "1 min 1 s");
  assert.equal(nanos(250), "250 ns");
  assert.equal(nanos(250_000), "250 µs");
  assert.equal(nanos(1_000_000), "1 ms");
  assert.equal(nanos(1_450_000), "1.4 ms");
  assert.equal(nanos(3_200_000_000), "3.2 s");
});

test("shares and rates", () => {
  assert.equal(pct(0), "0%");
  assert.equal(pct(0.000565), "<0.1%");
  assert.equal(pct(0.027935), "2.8%");
  assert.equal(pct(0.398897), "40%");
  assert.equal(pct(0.9999), ">99.9%");
  assert.equal(pct(1), "100%");
  assert.equal(perSecond(413.2231), "413/s");
  assert.equal(perSecond(1.883), "1.9/s");
  assert.equal(perSecond(0.0938), "0.094/s");
  assert.equal(perSecond(0), "0/s");
});

test("only exactly 0 is 0%, and only exactly 1 is 100%", () => {
  assert.equal(pct(0), "0%");
  assert.equal(pct(Number.MIN_VALUE), "<0.1%");
  assert.equal(pct(0.0009), "<0.1%");
  assert.equal(pct(0.0011), "0.1%");
  assert.equal(pct(0.9949), "99%");
  assert.equal(pct(0.995), "99.5%");
  assert.equal(pct(0.9994), "99.9%");
  assert.equal(pct(0.99949), "99.9%");
  assert.equal(pct(0.9995), ">99.9%");
  assert.equal(pct(1 - Number.EPSILON), ">99.9%");
  assert.equal(pct(1), "100%");
  for (let i = 1; i < 10_000; i += 1) {
    assert.notEqual(pct(i / 10_000), "100%", `${i} / 10000`);
    assert.notEqual(pct(i / 10_000), "0%", `${i} / 10000`);
  }
});

test("a figure that is only a lower bound says so", () => {
  assert.equal(atLeast(int(960000, "en-US"), true), "≥ 960,000");
  assert.equal(atLeast(int(960000, "en-US"), false), "960,000");
  assert.equal(atLeast(perSecond(1.883), true), "≥ 1.9/s");
});

test("counts, changes and sentences", () => {
  assert.equal(count(1, "line", "lines", "en-US"), "1 line");
  assert.equal(count(3000000, "line", "lines", "en-US"), "3,000,000 lines");
  assert.equal(change(0.202314), "+20%");
  assert.equal(change(-0.15), "−15%");
  assert.equal(change(0.001), "±0%");
  assert.equal(change(null), "");
  assert.equal(change(1), "2×");
  assert.equal(change(1.5), "2.5×");
  assert.equal(change(13.7), "15×");
  assert.equal(change(131.34), "132×");
  assert.equal(sentence("cannot read \"x\" as a time"), "Cannot read \"x\" as a time");
  assert.equal(sentence(""), "");
});
