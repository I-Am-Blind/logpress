// Time windows: presets, the window a query covers, histogram widths, and how
// times are written for a reader. Pure; every function takes "now" or a zone
// explicitly so it can be tested.

export const SECOND = 1_000;
export const MINUTE = 60 * SECOND;
export const HOUR = 60 * MINUTE;
export const DAY = 24 * HOUR;

/** The engine's own lower bound for "everything": the Unix epoch. */
export const EPOCH_ISO = "1970-01-01T00:00:00Z";

export const PRESETS = [
  { id: "15m", label: "15m", ms: 15 * MINUTE, words: "the last 15 minutes" },
  { id: "1h", label: "1h", ms: HOUR, words: "the last hour" },
  { id: "24h", label: "24h", ms: DAY, words: "the last 24 hours" },
  { id: "7d", label: "7d", ms: 7 * DAY, words: "the last 7 days" },
  { id: "all", label: "All", ms: null, words: "all time" },
];

/** Histogram widths the engine accepts, narrowest first. */
export const ENGINE_WIDTHS = [
  { width: "30s", ms: 30 * SECOND },
  { width: "1m", ms: MINUTE },
  { width: "5m", ms: 5 * MINUTE },
  { width: "1h", ms: HOUR },
  { width: "1d", ms: DAY },
];

export function preset(id) {
  return PRESETS.find((p) => p.id === id) ?? null;
}

export function toIso(ms) {
  return new Date(ms).toISOString();
}

/**
 * The window a range covers.
 *
 * `range` is `{ preset }` or `{ from, to }` in epoch milliseconds. `extent` is
 * the store's first and last line (`{ from, to }`), when known; for "All" it
 * should be read when the window is wanted, since a store can still be
 * growing. The result has the `since`/`until` strings to send to the engine
 * and the `from`/`to` the chart draws. "All" asks the engine from the epoch
 * with no upper bound, so every line is found, and draws the span the store
 * holds. When that span is unknown, `unknown` is set and `from`/`to` are only
 * a day ending now, to draw an axis.
 */
export function resolveRange(range, now, extent) {
  if (range && Number.isFinite(range.from) && Number.isFinite(range.to)) {
    const from = Math.min(range.from, range.to);
    const to = Math.max(range.from, range.to);
    return { since: toIso(from), until: toIso(to), from, to };
  }
  const p = preset(range?.preset) ?? preset("24h");
  if (p.ms === null) {
    if (extent && Number.isFinite(extent.from) && Number.isFinite(extent.to)) {
      // One millisecond past the last line, so it falls inside the last bucket.
      return { since: EPOCH_ISO, until: null, from: extent.from, to: Math.max(extent.to + 1, extent.from + SECOND) };
    }
    return { since: EPOCH_ISO, until: null, from: now - DAY, to: now, unknown: true };
  }
  const from = now - p.ms;
  return { since: toIso(from), until: null, from, to: now };
}

/**
 * Engine bounds that close a window at both ends: the span drawn, or for
 * "All" over a store whose span is unknown, everything.
 */
export function closedBounds(win) {
  return win.unknown ? { since: EPOCH_ISO, until: null } : { since: toIso(win.from), until: toIso(win.to) };
}

/**
 * The window of the same length that ends just before `win` begins. The
 * engine counts both ends of a window, so this one ends a nanosecond before
 * `win.from`, and no line is counted in both.
 */
export function windowBefore(win) {
  const from = win.from - (win.to - win.from);
  return { since: toIso(from), until: `${toIso(win.from - 1).slice(0, -1)}999999Z`, from, to: win.from };
}

/**
 * The window a `rate` answer counted, `to` exclusive. The minute counters
 * hold whole minutes, so it runs from the start of the minute the window
 * asked for begins in to the end of the minute it ends in: it can begin
 * before that window and end after it. Null when the answer names no window.
 */
export function answeredWindow(rate) {
  const from = parseEngineTime(rate?.since);
  const last = parseEngineTime(rate?.until);
  return from === null || last === null ? null : { from, to: last + 1 };
}

/**
 * The store's span from a `facets` answer over all time: the first and last
 * line of the blocks it counted, or null when it counted none.
 */
export function storeSpan(facets) {
  const counted = facets?.coverage?.counted;
  const from = parseEngineTime(counted?.since);
  const to = parseEngineTime(counted?.until);
  if (from === null || to === null || (facets?.coverage?.rows ?? 1) <= 0) return null;
  return { from, to };
}

/** The narrowest engine width that keeps a span under `maxBuckets` buckets. */
export function engineWidth(spanMs, maxBuckets = 1500) {
  for (const w of ENGINE_WIDTHS) {
    if (spanMs / w.ms <= maxBuckets) return w;
  }
  return ENGINE_WIDTHS[ENGINE_WIDTHS.length - 1];
}

/**
 * How many engine buckets each drawn bar holds, so at most `maxBars` bars
 * cover the span. A whole number, so a bar never splits a bucket.
 */
export function barFactor(spanMs, bucketMs, maxBars) {
  const buckets = Math.max(1, Math.ceil(spanMs / bucketMs));
  return Math.max(1, Math.ceil(buckets / Math.max(1, maxBars)));
}

const BAR_WIDTHS = [
  30 * SECOND, MINUTE, 2 * MINUTE, 5 * MINUTE, 10 * MINUTE, 15 * MINUTE, 30 * MINUTE,
  HOUR, 2 * HOUR, 3 * HOUR, 6 * HOUR, 12 * HOUR, DAY, 2 * DAY, 7 * DAY,
];

/**
 * The width of one drawn bar: the narrowest round width (a minute, five
 * minutes, three hours, a day…) that is a whole number of engine buckets and
 * keeps the bars to `maxBars`.
 */
export function barWidth(spanMs, bucketMs, maxBars) {
  for (const w of BAR_WIDTHS) {
    if (w < bucketMs || w % bucketMs !== 0) continue;
    if (Math.ceil(spanMs / w) <= maxBars) return w;
  }
  return bucketMs * barFactor(spanMs, bucketMs, maxBars);
}

/** `t` rounded down to a multiple of `step` since the epoch. */
export function alignDown(t, step) {
  return Math.floor(t / step) * step;
}

/** A bar width in words: "minute", "5 minutes", "hour", "3 hours", "day". */
export function widthWords(ms) {
  const units = [
    [DAY, "day"],
    [HOUR, "hour"],
    [MINUTE, "minute"],
    [SECOND, "second"],
  ];
  for (const [unit, name] of units) {
    if (ms >= unit && ms % unit === 0) {
      const n = ms / unit;
      return n === 1 ? name : `${n} ${name}s`;
    }
  }
  return `${ms} ms`;
}

/** Epoch milliseconds from an engine timestamp such as `2026-07-30T23:58:38.754Z`. */
export function parseEngineTime(s) {
  const t = Date.parse(s);
  return Number.isFinite(t) ? t : null;
}

/** Epoch milliseconds from a nanosecond count, which may be a number or a string. */
export function nanosToMs(ns) {
  if (ns === null || ns === undefined) return null;
  if (typeof ns === "string") {
    if (!/^\d+$/.test(ns)) return null;
    return Number(BigInt(ns) / 1_000_000n);
  }
  return Math.floor(ns / 1_000_000);
}

const pad2 = (n) => String(n).padStart(2, "0");
const pad3 = (n) => String(n).padStart(3, "0");
const MONTHS = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

function parts(ms, utc) {
  const d = new Date(ms);
  return utc
    ? { y: d.getUTCFullYear(), mo: d.getUTCMonth(), d: d.getUTCDate(), h: d.getUTCHours(), mi: d.getUTCMinutes(), s: d.getUTCSeconds(), ms: d.getUTCMilliseconds() }
    : { y: d.getFullYear(), mo: d.getMonth(), d: d.getDate(), h: d.getHours(), mi: d.getMinutes(), s: d.getSeconds(), ms: d.getMilliseconds() };
}

/** `23:58:38.754` */
export function clock(ms, { utc = false, millis = true } = {}) {
  const p = parts(ms, utc);
  const base = `${pad2(p.h)}:${pad2(p.mi)}:${pad2(p.s)}`;
  return millis ? `${base}.${pad3(p.ms)}` : base;
}

/** `30 Jul` */
export function day(ms, { utc = false, year = false } = {}) {
  const p = parts(ms, utc);
  return year ? `${p.d} ${MONTHS[p.mo]} ${p.y}` : `${p.d} ${MONTHS[p.mo]}`;
}

/** `30 Jul 2026, 23:58:38.754` */
export function stamp(ms, { utc = false, millis = true } = {}) {
  return `${day(ms, { utc, year: true })}, ${clock(ms, { utc, millis })}`;
}

/** Whether two instants fall on the same calendar day in the zone. */
export function sameDay(a, b, { utc = false } = {}) {
  const pa = parts(a, utc);
  const pb = parts(b, utc);
  return pa.y === pb.y && pa.mo === pb.mo && pa.d === pb.d;
}

/** A short label for a window: `30 Jul 01:00 – 03:00` or `1 Jul – 30 Jul 2026`. */
export function rangeLabel(from, to, { utc = false } = {}) {
  if (sameDay(from, to - 1, { utc })) {
    return `${day(from, { utc })} ${clock(from, { utc, millis: false }).slice(0, 5)}–${clock(to, { utc, millis: false }).slice(0, 5)}`;
  }
  if (to - from >= 2 * DAY) {
    return `${day(from, { utc })} – ${day(to - 1, { utc, year: true })}`;
  }
  return `${day(from, { utc })} ${clock(from, { utc, millis: false }).slice(0, 5)} – ${day(to, { utc })} ${clock(to, { utc, millis: false }).slice(0, 5)}`;
}

/** The window in words for a sentence: "the last hour", "all time", "30 Jul 01:00–03:00". */
export function rangeWords(range, { utc = false } = {}) {
  if (range && Number.isFinite(range.from) && Number.isFinite(range.to)) {
    return rangeLabel(Math.min(range.from, range.to), Math.max(range.from, range.to), { utc });
  }
  return (preset(range?.preset) ?? preset("24h")).words;
}

/**
 * A time the person typed, as epoch milliseconds, or null.
 *
 * Accepts `2026-07-30 01:00`, `2026-07-30T01:00:15`, an optional `.mmm`, and an
 * optional `Z` or `±HH:MM`. A time with no zone is read in the reader's zone,
 * or in UTC when `utc` is set.
 */
export function parseUserTime(text, { utc = false } = {}) {
  const m = /^\s*(\d{4})-(\d{2})-(\d{2})(?:[ T](\d{1,2}):(\d{2})(?::(\d{2})(?:\.(\d{1,3}))?)?)?\s*(Z|[+-]\d{2}:?\d{2})?\s*$/i.exec(text ?? "");
  if (!m) return null;
  const [, y, mo, d, h = "0", mi = "0", s = "0", frac = "0", zone] = m;
  const nums = [y, mo, d, h, mi, s].map(Number);
  const msPart = Number(frac.padEnd(3, "0"));
  if (nums[1] < 1 || nums[1] > 12 || nums[2] < 1 || nums[2] > 31 || nums[3] > 23 || nums[4] > 59 || nums[5] > 59) return null;
  // A calendar date that does not exist, such as 31 February, would roll over
  // into the next month; refuse it instead.
  const asUtc = new Date(Date.UTC(nums[0], nums[1] - 1, nums[2]));
  if (asUtc.getUTCMonth() !== nums[1] - 1 || asUtc.getUTCDate() !== nums[2]) return null;
  if (zone || utc) {
    let t = Date.UTC(nums[0], nums[1] - 1, nums[2], nums[3], nums[4], nums[5], msPart);
    if (zone && zone.toUpperCase() !== "Z") {
      const sign = zone[0] === "-" ? -1 : 1;
      const digits = zone.slice(1).replace(":", "");
      t -= sign * (Number(digits.slice(0, 2)) * 60 + Number(digits.slice(2, 4))) * MINUTE;
    }
    return t;
  }
  return new Date(nums[0], nums[1] - 1, nums[2], nums[3], nums[4], nums[5], msPart).getTime();
}

/** The inverse of parseUserTime: `2026-07-30 01:00:15` in the zone. */
export function formatUserTime(ms, { utc = false } = {}) {
  const p = parts(ms, utc);
  return `${p.y}-${pad2(p.mo + 1)}-${pad2(p.d)} ${pad2(p.h)}:${pad2(p.mi)}:${pad2(p.s)}`;
}
