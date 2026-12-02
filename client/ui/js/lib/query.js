// What the window asks the engine, built from the filters the person set.
// Pure: filters in, request objects out. The backend turns a request into a
// command line (src-tauri/src/args.rs) or answers it from fixtures (mock.js).

import { longestLiteral } from "./shape.js";

/** OpenTelemetry severity bands, lowest first. */
export const LEVELS = [
  { name: "TRACE", min: 1, cls: "trace" },
  { name: "DEBUG", min: 5, cls: "debug" },
  { name: "INFO", min: 9, cls: "info" },
  { name: "WARN", min: 13, cls: "warn" },
  { name: "ERROR", min: 17, cls: "error" },
  { name: "FATAL", min: 21, cls: "fatal" },
];

/** The levels offered as chips. ERROR includes FATAL, as the engine's threshold does. */
export const CHIPS = ["DEBUG", "INFO", "WARN", "ERROR"].map((n) => LEVELS.find((l) => l.name === n));

/** The band a severity number or name falls in. Unknown values read as INFO. */
export function level(sev) {
  if (typeof sev === "number" && Number.isFinite(sev)) {
    let found = LEVELS[0];
    for (const l of LEVELS) if (sev >= l.min) found = l;
    return found;
  }
  const name = String(sev ?? "").toUpperCase();
  return LEVELS.find((l) => l.name === name) ?? LEVELS[2];
}

/** The row's band: its number when present, else its name. */
export function rowLevel(row) {
  return Number.isFinite(row?.severity_number) && row.severity_number > 0
    ? level(row.severity_number)
    : level(row?.severity);
}

/** A chip is lit when it is at or above the threshold. No threshold lights none. */
export function chipLit(chipMin, minSeverity) {
  return minSeverity !== null && minSeverity !== undefined && chipMin >= minSeverity;
}

/**
 * The threshold after a chip is pressed: pressing the lowest lit chip clears
 * the threshold, pressing any other chip makes it the threshold.
 */
export function pressChip(chipMin, minSeverity) {
  return minSeverity === chipMin ? null : chipMin;
}

export const DEFAULT_FILTERS = Object.freeze({
  text: "",
  range: { preset: "24h" },
  minSeverity: null,
  service: "",
  host: "",
  traceId: "",
  shape: null,
});

/**
 * The substring sent as `--contains`: what was typed, or else the longest
 * fixed run of the chosen shape, since the engine cannot filter by shape.
 */
export function needle(filters) {
  if (filters.text) return filters.text;
  if (filters.shape) return longestLiteral(filters.shape) ?? "";
  return "";
}

function common(store, filters, win) {
  return {
    store,
    since: win.since,
    until: win.until ?? null,
    contains: needle(filters) || null,
    service: filters.service || null,
    host: filters.host || null,
    traceId: filters.traceId || null,
    minSeverity: filters.minSeverity ?? null,
  };
}

/** The newest `limit` lines in the window. */
export function rowsRequest(store, filters, win, limit) {
  return { ...common(store, filters, win), order: "desc", limit, histogram: null, groupBy: null };
}

/**
 * The counts behind the chart: one request for every matching line, bucketed
 * and split by severity, and one more per severity layer the threshold leaves
 * visible. Layers count lines at WARN and above, and at ERROR and above; the
 * chart takes differences to stack them.
 */
export function chartRequests(store, filters, win, width) {
  const base = { ...common(store, filters, win), histogram: width, groupBy: "severity", order: null, limit: 0 };
  const min = filters.minSeverity ?? 0;
  const layers = [];
  if (min < 13) layers.push({ name: "warnUp", request: { ...base, minSeverity: 13, groupBy: null } });
  if (min < 17) layers.push({ name: "errorUp", request: { ...base, minSeverity: 17, groupBy: null } });
  return { base, layers };
}

/** The shapes of every matching line, with their counts. */
export function shapesRequest(store, filters, win) {
  return { ...common(store, filters, win), groupBy: "template", histogram: null, order: null, limit: 0 };
}

/** Whether any filter narrows the lines beyond the time window. */
export function narrowed(filters) {
  return Boolean(filters.text || filters.shape || filters.service || filters.host || filters.traceId || filters.minSeverity);
}

/** The filters as a phrase for an empty or status message. */
export function describe(filters) {
  const bits = [];
  if (filters.text) bits.push(`containing “${filters.text}”`);
  else if (filters.shape) bits.push("of the chosen shape");
  if (filters.minSeverity) bits.push(`at ${level(filters.minSeverity).name} or above`);
  if (filters.service) bits.push(`from ${filters.service}`);
  if (filters.host) bits.push(`on ${filters.host}`);
  if (filters.traceId) bits.push("in the trace");
  return bits.join(", ");
}

/** A trace id as the engine accepts it: 32 hex characters once dashes go. */
export function validTraceId(s) {
  return /^[0-9a-f]{32}$/i.test(String(s ?? "").replace(/-/g, "").trim());
}
