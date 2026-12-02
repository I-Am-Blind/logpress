/**
 * Severity numbers, level names, and the threshold every logger shares.
 *
 * The numbers are OpenTelemetry's, so they travel in `severityNumber` and
 * mean the same thing to any collector. The names, the aliases, and the
 * rule that a typo keeps the current threshold instead of throwing are
 * `@logpress/node`'s: both packages spell them the same way, so a service
 * moving from one to the other does not relearn `warn`.
 */

/** OTel severity numbers. */
export const SEV_TRACE = 1;
export const SEV_DEBUG = 5;
export const SEV_INFO = 9;
export const SEV_WARN = 13;
export const SEV_ERROR = 17;
export const SEV_FATAL = 21;

/** Lowest and highest OTel severity numbers; `off` sits one past the top. */
export const SEV_MIN = 1;
export const SEV_MAX = 24;
export const LEVEL_OFF = 25;

export type LevelName = "trace" | "debug" | "info" | "warn" | "error" | "fatal" | "off";

// A Map, not an object literal: `setLevel("constructor")` must look up
// nothing, not Object.prototype.constructor.
const LEVEL_NAMES = new Map<string, number>([
  ["trace", SEV_TRACE],
  ["debug", SEV_DEBUG],
  ["info", SEV_INFO],
  ["warn", SEV_WARN],
  ["warning", SEV_WARN],
  ["error", SEV_ERROR],
  ["fatal", SEV_FATAL],
  ["off", LEVEL_OFF],
  ["silent", LEVEL_OFF],
  ["all", SEV_MIN],
]);

/**
 * A level is a severity number or one of the usual names. Anything else
 * keeps the current threshold instead of throwing: a typo in
 * `LOGPRESS_LEVEL` must not take the host application down, or silently
 * mute it either.
 */
export function resolveLevel(v: unknown, dflt: number): number {
  if (typeof v === "number" && Number.isFinite(v)) {
    const n = Math.floor(v);
    return n < SEV_MIN ? SEV_MIN : n > LEVEL_OFF ? LEVEL_OFF : n;
  }
  if (typeof v === "string") {
    const k = v.trim().toLowerCase();
    const named = LEVEL_NAMES.get(k);
    if (named !== undefined) return named;
    if (k.length > 0) {
      const n = Number(k);
      if (Number.isFinite(n)) return resolveLevel(n, dflt);
    }
  }
  return dflt;
}

const SEVERITY_TEXT = ["TRACE", "DEBUG", "INFO", "WARN", "ERROR", "FATAL"];

/**
 * The `severityText` to send alongside a severity number.
 *
 * OTel's own spelling for severity 10 is `INFO2`, but logpress re-derives
 * the band name from the number when it reads a record back, and stores
 * `severityText` only when it differs. The band name is a valid, if less
 * precise, label on any other backend. An out-of-range number gets no text,
 * not a guess.
 */
export function severityText(severity: number): string {
  if (severity < SEV_MIN || severity > SEV_MAX) return "";
  return SEVERITY_TEXT[Math.floor((severity - 1) / 4)]!;
}
