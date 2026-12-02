// Numbers, sizes and durations written for a reader. Pure. Each formatter
// takes an optional locale so tests are not at the mercy of the machine's.

const intFormats = new Map();

function intFormat(locale) {
  const key = locale ?? "";
  if (!intFormats.has(key)) intFormats.set(key, new Intl.NumberFormat(locale, { maximumFractionDigits: 0 }));
  return intFormats.get(key);
}

/** `11,351,504` */
export function int(n, locale) {
  if (!Number.isFinite(n)) return "–";
  return intFormat(locale).format(Math.round(n));
}

/** A number with at most `digits` decimals, trailing zeros dropped: `3.5`, `12`. */
export function dec(n, digits = 1, locale) {
  if (!Number.isFinite(n)) return "–";
  return new Intl.NumberFormat(locale, { maximumFractionDigits: digits }).format(n);
}

/** `11.4M`, `3.2k`, `950`. */
export function compact(n) {
  if (!Number.isFinite(n)) return "–";
  const a = Math.abs(n);
  if (a >= 1e9) return `${trim(n / 1e9)}B`;
  if (a >= 1e6) return `${trim(n / 1e6)}M`;
  if (a >= 1e4) return `${Math.round(n / 1e3)}k`;
  if (a >= 1e3) return `${trim(n / 1e3)}k`;
  return String(Math.round(n));
}

function trim(x) {
  return x >= 100 ? String(Math.round(x)) : x.toFixed(1).replace(/\.0$/, "");
}

/** Decimal units, as the operating system's file browser counts them: `458 MB`. */
export function bytes(n) {
  if (!Number.isFinite(n) || n < 0) return "–";
  const units = ["bytes", "kB", "MB", "GB", "TB"];
  let v = n;
  let u = 0;
  while (v >= 1000 && u < units.length - 1) {
    v /= 1000;
    u += 1;
  }
  if (u === 0) return `${Math.round(v)} bytes`;
  return `${v >= 100 ? Math.round(v) : v.toFixed(1).replace(/\.0$/, "")} ${units[u]}`;
}

/** Milliseconds as `81 ms` or `1.2 s`. */
export function millis(ms) {
  if (!Number.isFinite(ms)) return "–";
  if (ms < 1) return "under 1 ms";
  if (ms < 1000) return `${Math.round(ms)} ms`;
  if (ms < 60_000) return `${(ms / 1000).toFixed(ms < 10_000 ? 1 : 0)} s`;
  return `${Math.floor(ms / 60_000)} min ${Math.round((ms % 60_000) / 1000)} s`;
}

/** Nanoseconds as `250 µs`, `1.4 ms`, `3.2 s`. */
export function nanos(ns) {
  if (!Number.isFinite(ns)) return "–";
  if (ns < 1_000) return `${Math.round(ns)} ns`;
  if (ns < 1_000_000) return `${trimDuration(ns / 1_000)} µs`;
  if (ns < 1_000_000_000) return `${trimDuration(ns / 1_000_000)} ms`;
  return `${trimDuration(ns / 1_000_000_000)} s`;
}

function trimDuration(x) {
  return x >= 100 ? String(Math.round(x)) : x.toFixed(1).replace(/\.0$/, "");
}

/**
 * A share between 0 and 1 as `2.8%`, `<0.1%`, `99.6%`, `100%`. Only exactly 0
 * prints `0%` and only exactly 1 prints `100%`: a share just under 1 keeps a
 * decimal instead of rounding up to all of it.
 */
export function pct(x) {
  if (!Number.isFinite(x)) return "–";
  const p = x * 100;
  if (p === 0) return "0%";
  if (p < 0.1) return "<0.1%";
  if (p < 100 && p >= 99.95) return ">99.9%";
  if (p < 100 && p >= 99.5) return `${p.toFixed(1)}%`;
  return `${p >= 10 ? Math.round(p) : p.toFixed(1).replace(/\.0$/, "")}%`;
}

/** A rate per second as `413/s`, `1.9/s`, `0.09/s`. */
export function perSecond(x) {
  if (!Number.isFinite(x)) return "–";
  if (x === 0) return "0/s";
  if (x >= 100) return `${int(x)}/s`;
  if (x >= 1) return `${x.toFixed(1).replace(/\.0$/, "")}/s`;
  return `${x.toPrecision(2).replace(/0+$/, "").replace(/\.$/, "")}/s`;
}

/** A figure that may be only a lower bound: `≥ 960,000` when it is one. */
export function atLeast(text, lower) {
  return lower ? `≥ ${text}` : text;
}

/** `1 line`, `2 lines`. */
export function count(n, one, many, locale) {
  return `${int(n, locale)} ${n === 1 ? one : many}`;
}

/**
 * A relative change as `+20%` or `−15%`, with a true minus sign. A rise of
 * 100% or more reads better as a multiple: `2×`, `15×`, `132×`.
 */
export function change(relative) {
  if (!Number.isFinite(relative)) return "";
  if (relative >= 1) {
    const m = relative + 1;
    return `${m < 10 ? m.toFixed(1).replace(/\.0$/, "") : Math.round(m)}×`;
  }
  const p = Math.round(relative * 100);
  if (p === 0) return "±0%";
  return p > 0 ? `+${p}%` : `−${Math.abs(p)}%`;
}

/** First character upper case, the rest untouched. Engine messages start lower case. */
export function sentence(s) {
  const t = String(s ?? "").trim();
  if (!t) return t;
  return t[0].toUpperCase() + t.slice(1);
}
