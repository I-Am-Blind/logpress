// Scales and ticks for the charts. Pure.

import { SECOND, MINUTE, HOUR, DAY, clock, day } from "./time.js";

/** A linear map from `domain` to `range`, with `invert` going back. */
export function linear([d0, d1], [r0, r1]) {
  const span = d1 - d0 || 1;
  const k = (r1 - r0) / span;
  const f = (x) => r0 + (x - d0) * k;
  f.invert = (y) => d0 + (y - r0) / (k || 1);
  f.domain = [d0, d1];
  f.range = [r0, r1];
  return f;
}

const TIME_STEPS = [
  SECOND, 5 * SECOND, 15 * SECOND, 30 * SECOND,
  MINUTE, 5 * MINUTE, 15 * MINUTE, 30 * MINUTE,
  HOUR, 3 * HOUR, 6 * HOUR, 12 * HOUR,
  DAY, 2 * DAY, 7 * DAY, 14 * DAY, 30 * DAY, 91 * DAY, 365 * DAY,
];

/** The smallest step that puts at most `max` ticks across `[from, to]`. */
export function timeStep(from, to, max) {
  const span = Math.max(1, to - from);
  for (const s of TIME_STEPS) if (span / s <= max) return s;
  return TIME_STEPS[TIME_STEPS.length - 1];
}

/**
 * Tick positions on whole seconds, minutes, hours or days, with labels.
 * Steps of a day or more are placed on local (or UTC) midnights.
 */
export function timeTicks(from, to, max, { utc = false } = {}) {
  const stepMs = timeStep(from, to, max);
  const out = [];
  let t;
  if (stepMs >= DAY) {
    const d = new Date(from);
    if (utc) d.setUTCHours(0, 0, 0, 0);
    else d.setHours(0, 0, 0, 0);
    t = d.getTime();
    const stepDays = Math.round(stepMs / DAY);
    while (t < from) t = addDays(t, 1, utc);
    for (let guard = 0; t <= to && guard < 1000; guard++) {
      out.push({ t, label: day(t, { utc }) });
      t = addDays(t, stepDays, utc);
    }
    return out;
  }
  const offset = utc ? 0 : new Date(from).getTimezoneOffset() * MINUTE;
  // Align on the zone's own clock, so an hourly tick lands on :00 locally too.
  t = Math.ceil((from - offset) / stepMs) * stepMs + offset;
  if (stepMs >= HOUR && !utc) {
    // Zones with a half-hour offset: snap to the local hour.
    const d = new Date(t);
    if (d.getMinutes() !== 0) t += (60 - d.getMinutes()) * MINUTE;
  }
  const withSeconds = stepMs < MINUTE;
  for (let guard = 0; t <= to && guard < 1000; guard++, t += stepMs) {
    const c = clock(t, { utc, millis: false });
    const midnight = c.startsWith("00:00:00");
    const label = midnight && stepMs >= HOUR ? day(t, { utc }) : withSeconds ? c : c.slice(0, 5);
    out.push({ t, label });
  }
  return out;
}

function addDays(t, n, utc) {
  const d = new Date(t);
  if (utc) d.setUTCDate(d.getUTCDate() + n);
  else d.setDate(d.getDate() + n);
  return d.getTime();
}

/**
 * Puts engine buckets into drawn bars of `barMs`, starting at `from` (which
 * should sit on the bar grid), with empty bars where the engine sent no
 * bucket. Each layer is a list of `{ t, n }` in epoch milliseconds.
 * Returns `[{ t, layers: { name: count } }]`.
 */
export function bin(layers, from, to, barMs) {
  const n = Math.max(1, Math.ceil((to - from) / barMs));
  const bars = Array.from({ length: n }, (_, i) => ({ t: from + i * barMs, layers: {} }));
  for (const [name, buckets] of Object.entries(layers)) {
    for (const b of bars) b.layers[name] = 0;
    for (const { t, n: c } of buckets ?? []) {
      const i = Math.floor((t - from) / barMs);
      if (i >= 0 && i < n) bars[i].layers[name] += c;
    }
  }
  return bars;
}

/**
 * Splits counts at three thresholds into disjoint parts. `all`, `warnUp` and
 * `errorUp` are counts of lines at any severity, at WARN and above, and at
 * ERROR and above; the parts are what a stacked bar draws.
 */
export function stack(all, warnUp, errorUp) {
  const error = Math.max(0, errorUp ?? 0);
  const warn = Math.max(0, (warnUp ?? error) - error);
  const rest = Math.max(0, (all ?? 0) - error - warn);
  return { error, warn, rest, total: error + warn + rest };
}

/** A round number at or above `n`, for the top of a count axis. */
export function niceCeil(n) {
  if (!(n > 0)) return 1;
  const p = 10 ** Math.floor(Math.log10(n));
  for (const m of [1, 1.2, 1.5, 2, 2.5, 3, 4, 5, 6, 8, 10]) if (m * p >= n) return m * p;
  return 10 * p;
}
