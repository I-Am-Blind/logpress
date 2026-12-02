import { test } from "node:test";
import assert from "node:assert/strict";
import { linear, timeStep, timeTicks, bin, stack, niceCeil } from "../ui/js/lib/scale.js";
import { MINUTE, HOUR, DAY } from "../ui/js/lib/time.js";

test("a linear scale maps and inverts", () => {
  const x = linear([100, 200], [0, 1000]);
  assert.equal(x(150), 500);
  assert.equal(x.invert(250), 125);
  const flat = linear([5, 5], [0, 10]);
  assert.ok(Number.isFinite(flat(5)));
});

test("tick steps are round and bounded", () => {
  assert.equal(timeStep(0, 50 * MINUTE, 8), 15 * MINUTE);
  assert.equal(timeStep(0, DAY, 8), 3 * HOUR);
  assert.equal(timeStep(0, DAY, 6), 6 * HOUR);
  assert.equal(timeStep(0, 30 * DAY, 8), 7 * DAY);
});

test("minute ticks fall on whole minutes", () => {
  const from = Date.UTC(2023, 10, 14, 22, 13, 20);
  const to = Date.UTC(2023, 10, 14, 23, 3, 20);
  const ticks = timeTicks(from, to, 6, { utc: true });
  assert.deepEqual(ticks.map((t) => t.label), ["22:15", "22:30", "22:45", "23:00"]);
  for (const t of ticks) assert.equal(t.t % (15 * MINUTE), 0);
});

test("day ticks fall on midnights and are labelled with the date", () => {
  const ticks = timeTicks(Date.UTC(2026, 6, 1), Date.UTC(2026, 6, 31), 6, { utc: true });
  assert.equal(ticks[0].label, "1 Jul");
  assert.equal(ticks[1].label, "8 Jul");
  for (const t of ticks) assert.equal(t.t % DAY, 0);
});

test("an hourly axis labels midnight with the date", () => {
  const ticks = timeTicks(Date.UTC(2026, 6, 29, 18), Date.UTC(2026, 6, 30, 6), 6, { utc: true });
  assert.ok(ticks.some((t) => t.label === "30 Jul"));
  assert.ok(ticks.some((t) => t.label === "03:00"));
});

test("bars fill gaps with zero and merge buckets", () => {
  const from = 0;
  const bars = bin({ all: [{ t: 0, n: 3 }, { t: 60_000, n: 4 }, { t: 240_000, n: 5 }] }, from, 300_000, 120_000);
  assert.deepEqual(bars.map((b) => b.layers.all), [7, 0, 5]);
  assert.deepEqual(bars.map((b) => b.t), [0, 120_000, 240_000]);
});

test("buckets outside the window are dropped, missing layers are zero", () => {
  const bars = bin({ all: [{ t: -60_000, n: 9 }, { t: 0, n: 1 }], errorUp: [] }, 0, 60_000, 60_000);
  assert.equal(bars.length, 1);
  assert.equal(bars[0].layers.all, 1);
  assert.equal(bars[0].layers.errorUp, 0);
});

test("thresholded counts stack into disjoint parts", () => {
  assert.deepEqual(stack(100, 30, 10), { error: 10, warn: 20, rest: 70, total: 100 });
  assert.deepEqual(stack(5, undefined, undefined), { error: 0, warn: 0, rest: 5, total: 5 });
  // Counts from separate scans can disagree by a line; nothing goes negative.
  assert.deepEqual(stack(10, 9, 12), { error: 12, warn: 0, rest: 0, total: 12 });
});

test("round axis tops", () => {
  assert.equal(niceCeil(8889), 10000);
  assert.equal(niceCeil(1200), 1200);
  assert.equal(niceCeil(0), 1);
  assert.equal(niceCeil(2_799_999), 3_000_000);
});
