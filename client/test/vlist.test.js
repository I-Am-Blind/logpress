import { test } from "node:test";
import assert from "node:assert/strict";
import { visibleWindow, totalHeight, revealScroll, step, rowAt } from "../ui/js/lib/vlist.js";

const ROW = 22;

test("at the top, the window starts at the first row", () => {
  assert.deepEqual(visibleWindow({ scrollTop: 0, viewport: 440, rowHeight: ROW, count: 100_000, overscan: 8 }), {
    start: 0, end: 29, offset: 0,
  });
});

test("in the middle of 100,000 rows only a screenful is drawn", () => {
  const w = visibleWindow({ scrollTop: 50_000 * ROW, viewport: 440, rowHeight: ROW, count: 100_000, overscan: 8 });
  assert.equal(w.start, 49_992);
  assert.equal(w.end, 50_029);
  assert.equal(w.offset, 49_992 * ROW);
  assert.ok(w.end - w.start < 40);
});

test("at the end, the window stops at the last row", () => {
  const count = 1000;
  const w = visibleWindow({ scrollTop: count * ROW - 440, viewport: 440, rowHeight: ROW, count, overscan: 8 });
  assert.equal(w.end, count);
  assert.ok(w.start < count - 20);
});

test("a scroll past the end, as a shrinking list can leave, still draws rows", () => {
  const w = visibleWindow({ scrollTop: 10_000, viewport: 440, rowHeight: ROW, count: 10, overscan: 2 });
  assert.equal(w.end, 10);
  assert.ok(w.start <= 9);
});

test("no rows draws nothing", () => {
  assert.deepEqual(visibleWindow({ scrollTop: 0, viewport: 400, rowHeight: ROW, count: 0 }), { start: 0, end: 0, offset: 0 });
});

test("the content is as tall as its rows", () => {
  assert.equal(totalHeight(100_000, ROW), 2_200_000);
  assert.equal(totalHeight(-1, ROW), 0);
});

test("revealing a row scrolls the least", () => {
  assert.equal(revealScroll({ index: 5, scrollTop: 0, viewport: 440, rowHeight: ROW }), null);
  assert.equal(revealScroll({ index: 30, scrollTop: 0, viewport: 440, rowHeight: ROW }), 31 * ROW - 440);
  assert.equal(revealScroll({ index: 2, scrollTop: 200, viewport: 440, rowHeight: ROW }), 44);
});

test("moving the selection stays inside the list", () => {
  assert.equal(step(-1, 1, 10), 0);
  assert.equal(step(-1, -1, 10), 9);
  assert.equal(step(9, 1, 10), 9);
  assert.equal(step(0, -1, 10), 0);
  assert.equal(step(4, 10, 10), 9);
  assert.equal(step(0, 1, 0), -1);
});

test("a point maps to the row under it", () => {
  assert.equal(rowAt(0, ROW, 3), 0);
  assert.equal(rowAt(43, ROW, 3), 1);
  assert.equal(rowAt(66, ROW, 3), -1);
  assert.equal(rowAt(-1, ROW, 3), -1);
});
