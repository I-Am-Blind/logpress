import { test } from "node:test";
import assert from "node:assert/strict";
import {
  MINUTE, HOUR, DAY, EPOCH_ISO, resolveRange, engineWidth, barFactor, barWidth, alignDown, widthWords,
  parseUserTime, formatUserTime, clock, day, stamp, nanosToMs, rangeLabel, rangeWords, parseEngineTime,
  closedBounds, storeSpan, answeredWindow, windowBefore,
} from "../ui/js/lib/time.js";

const NOW = Date.UTC(2026, 6, 30, 12, 0, 0); // 30 Jul 2026 12:00:00Z

test("a preset is a window ending now, sent with no upper bound", () => {
  const w = resolveRange({ preset: "1h" }, NOW, null);
  assert.equal(w.from, NOW - HOUR);
  assert.equal(w.to, NOW);
  assert.equal(w.since, "2026-07-30T11:00:00.000Z");
  assert.equal(w.until, null);
});

test("all time asks from the epoch but draws only the store's span", () => {
  const extent = { from: Date.UTC(2026, 6, 1), to: Date.UTC(2026, 6, 30, 23, 59, 59) };
  const w = resolveRange({ preset: "all" }, NOW, extent);
  assert.equal(w.since, EPOCH_ISO);
  assert.equal(w.until, null);
  assert.equal(w.from, extent.from);
  assert.equal(w.to, extent.to + 1);
});

test("all time over a store of unknown span still asks for everything", () => {
  const w = resolveRange({ preset: "all" }, NOW, null);
  assert.equal(w.since, EPOCH_ISO);
  assert.equal(w.until, null);
  assert.equal(w.unknown, true);
  // Only the axis is a day; what is counted is all of it.
  assert.equal(w.to - w.from, DAY);
  assert.deepEqual(closedBounds(w), { since: EPOCH_ISO, until: null });
});

test("a window closed at both ends is the span drawn", () => {
  const extent = { from: Date.UTC(2026, 6, 1), to: Date.UTC(2026, 6, 30, 23, 59, 59) };
  assert.deepEqual(closedBounds(resolveRange({ preset: "all" }, NOW, extent)), {
    since: "2026-07-01T00:00:00.000Z", until: "2026-07-30T23:59:59.001Z",
  });
  assert.deepEqual(closedBounds(resolveRange({ preset: "1h" }, NOW, extent)), {
    since: "2026-07-30T11:00:00.000Z", until: "2026-07-30T12:00:00.000Z",
  });
});

test("the window before has the same length and ends a nanosecond before this one", () => {
  const w = resolveRange({ from: Date.UTC(2026, 6, 30, 18), to: Date.UTC(2026, 6, 31) }, NOW, null);
  assert.deepEqual(windowBefore(w), {
    since: "2026-07-30T12:00:00.000Z",
    until: "2026-07-30T17:59:59.999999999Z",
    from: Date.UTC(2026, 6, 30, 12),
    to: Date.UTC(2026, 6, 30, 18),
  });
  const hour = resolveRange({ preset: "1h" }, NOW, null);
  assert.equal(windowBefore(hour).since, "2026-07-30T10:00:00.000Z");
  assert.equal(windowBefore(hour).until, "2026-07-30T10:59:59.999999999Z");
});

test("a rate answer counted whole minutes, which can be wider than the window asked for", () => {
  // `rate` asked for 22:30:30 to 22:45:30 on spark3m answers this.
  const r = { since: "2023-11-14T22:30:00.000Z", until: "2023-11-14T22:45:59.999Z", minutes: 16 };
  assert.deepEqual(answeredWindow(r), { from: Date.UTC(2023, 10, 14, 22, 30), to: Date.UTC(2023, 10, 14, 22, 46) });
  assert.equal(rangeLabel(answeredWindow(r).from, answeredWindow(r).to, { utc: true }), "14 Nov 22:30–22:46");
  assert.equal(answeredWindow({}), null);
});

test("the store's span is read from a facets answer over all time", () => {
  const facets = {
    coverage: {
      counted: { since: "2026-07-01T00:00:01.216Z", until: "2026-07-30T23:59:59.870Z" },
      rows: 11351504,
    },
  };
  assert.deepEqual(storeSpan(facets), {
    from: Date.UTC(2026, 6, 1, 0, 0, 1, 216), to: Date.UTC(2026, 6, 30, 23, 59, 59, 870),
  });
  assert.equal(storeSpan({ coverage: { counted: null, rows: 0 } }), null);
  assert.equal(storeSpan({ coverage: { ...facets.coverage, rows: 0 } }), null);
  assert.equal(storeSpan(null), null);
});

test("a custom window is pinned at both ends, whichever order it was given", () => {
  const w = resolveRange({ from: NOW, to: NOW - HOUR }, NOW + DAY, null);
  assert.equal(w.from, NOW - HOUR);
  assert.equal(w.to, NOW);
  assert.equal(w.until, "2026-07-30T12:00:00.000Z");
});

test("an unknown preset reads as the last 24 hours", () => {
  assert.equal(resolveRange({ preset: "nope" }, NOW, null).from, NOW - DAY);
});

test("the histogram width is the narrowest that keeps buckets in bounds", () => {
  assert.equal(engineWidth(50 * MINUTE).width, "30s");
  assert.equal(engineWidth(DAY).width, "1m");
  assert.equal(engineWidth(4 * DAY).width, "5m");
  assert.equal(engineWidth(7 * DAY).width, "1h");
  assert.equal(engineWidth(30 * DAY).width, "1h");
  assert.equal(engineWidth(5 * 365 * DAY).width, "1d");
});

test("bars group whole buckets", () => {
  assert.equal(barFactor(30 * DAY, HOUR, 240), 3);
  assert.equal(barFactor(50 * MINUTE, 30_000, 240), 1);
  assert.equal(barFactor(0, MINUTE, 100), 1);
});

test("bars have round widths that hold whole buckets", () => {
  assert.equal(barWidth(6 * HOUR, 30_000, 300), 2 * MINUTE);
  assert.equal(barWidth(30 * DAY, HOUR, 300), 3 * HOUR);
  assert.equal(barWidth(DAY, MINUTE, 300), 5 * MINUTE);
  assert.equal(barWidth(50 * MINUTE, 30_000, 300), 30_000);
  assert.equal(barWidth(7 * DAY, HOUR, 300), HOUR);
  // Past the round widths, whole multiples of the bucket.
  assert.equal(barWidth(3000 * DAY, DAY, 100), 30 * DAY);
});

test("alignment and widths in words", () => {
  assert.equal(alignDown(NOW + 1234, MINUTE), NOW);
  assert.equal(widthWords(MINUTE), "minute");
  assert.equal(widthWords(5 * MINUTE), "5 minutes");
  assert.equal(widthWords(3 * HOUR), "3 hours");
  assert.equal(widthWords(DAY), "day");
  assert.equal(widthWords(30_000), "30 seconds");
});

test("typed times: zones are honoured, and a bare time is local or UTC as asked", () => {
  assert.equal(parseUserTime("2026-07-30 01:00", { utc: true }), Date.UTC(2026, 6, 30, 1));
  assert.equal(parseUserTime("2026-07-30T01:00:15.5Z"), Date.UTC(2026, 6, 30, 1, 0, 15, 500));
  assert.equal(parseUserTime("2026-07-30T03:00:00+02:00"), Date.UTC(2026, 6, 30, 1));
  assert.equal(parseUserTime("2026-07-30T00:00:00-0130"), Date.UTC(2026, 6, 30, 1, 30));
  assert.equal(parseUserTime("2026-07-30"), new Date(2026, 6, 30).getTime());
  assert.equal(parseUserTime("2026-07-30 10:15"), new Date(2026, 6, 30, 10, 15).getTime());
});

test("typed times that are not times are refused", () => {
  for (const bad of ["", "yesterday", "2026-13-01", "2026-02-31", "2026-07-30 25:00", "30/07/2026"]) {
    assert.equal(parseUserTime(bad), null, bad);
  }
});

test("a typed time round-trips through its own format", () => {
  const t = Date.UTC(2026, 6, 30, 1, 2, 3);
  assert.equal(parseUserTime(formatUserTime(t, { utc: true }), { utc: true }), t);
  assert.equal(formatUserTime(t, { utc: true }), "2026-07-30 01:02:03");
});

test("times are written for a reader", () => {
  const t = Date.UTC(2026, 6, 30, 23, 58, 38, 754);
  assert.equal(clock(t, { utc: true }), "23:58:38.754");
  assert.equal(clock(t, { utc: true, millis: false }), "23:58:38");
  assert.equal(day(t, { utc: true }), "30 Jul");
  assert.equal(stamp(t, { utc: true }), "30 Jul 2026, 23:58:38.754");
});

test("window labels say only as much as they need", () => {
  const a = Date.UTC(2026, 6, 30, 1);
  assert.equal(rangeLabel(a, a + 2 * HOUR, { utc: true }), "30 Jul 01:00–03:00");
  assert.equal(rangeLabel(Date.UTC(2026, 6, 1), Date.UTC(2026, 6, 31), { utc: true }), "1 Jul – 30 Jul 2026");
  assert.equal(rangeLabel(a, a + DAY, { utc: true }), "30 Jul 01:00 – 31 Jul 01:00");
});

test("a window in words", () => {
  assert.equal(rangeWords({ preset: "1h" }), "the last hour");
  assert.equal(rangeWords({ preset: "all" }), "all time");
  assert.equal(rangeWords(null), "the last 24 hours");
  const a = Date.UTC(2026, 6, 30, 1);
  assert.equal(rangeWords({ from: a + 2 * HOUR, to: a }, { utc: true }), "30 Jul 01:00–03:00");
});

test("nanoseconds beyond float precision are read exactly from strings", () => {
  assert.equal(nanosToMs("1785455918753000000"), 1785455918753);
  assert.equal(nanosToMs(1785455918753000000), 1785455918753);
  assert.equal(nanosToMs(null), null);
  assert.equal(nanosToMs("12x"), null);
  assert.equal(parseEngineTime("2026-07-30T23:58:38.754Z"), Date.UTC(2026, 6, 30, 23, 58, 38, 754));
  assert.equal(parseEngineTime("not a time"), null);
});
