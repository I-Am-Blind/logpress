// The window's state, and a small event bus so views learn when it changes.
//
// Events: "store" (a store opens), "filters" (a filter changes), "zone"
// (local time or UTC), "busy" (how many engine calls are in flight).

import { DEFAULT_FILTERS } from "./lib/query.js";
import { store as saved } from "./dom.js";

export const state = {
  /** `{ path, name, extent: { from, to } | null, services: [], hosts: [] }` or null. */
  store: null,
  /** `{ version, path }` or `{ error }`. */
  engine: null,
  filters: { ...DEFAULT_FILTERS, range: { ...DEFAULT_FILTERS.range } },
  /** How many rows the list asks for: 1,000, then 10,000, then 100,000. */
  limit: 1000,
  utc: saved.get("logpress.utc", false) === true,
  /** A trace to open: `{ id, around }` where `around` is a time in ms or null. */
  trace: null,
  /** The shapes Patterns last counted, for telling which listed lines also fit another. */
  shapes: [],
};

const listeners = new Map();

export function on(event, fn) {
  if (!listeners.has(event)) listeners.set(event, new Set());
  listeners.get(event).add(fn);
  return () => listeners.get(event).delete(fn);
}

export function emit(event, detail) {
  for (const fn of listeners.get(event) ?? []) fn(detail);
}

/** Changes some filters and tells every view. A new search lists 1,000 rows again. */
export function setFilters(patch) {
  state.filters = { ...state.filters, ...patch };
  state.limit = 1000;
  emit("filters", state.filters);
}

/** Asks for more rows with the same filters. */
export function setLimit(n) {
  state.limit = n;
  emit("filters", state.filters);
}

export function setZone(utc) {
  state.utc = utc;
  saved.set("logpress.utc", utc);
  emit("zone", utc);
}

let lastSeq = Date.now();

/**
 * The `seq` for a new engine ticket: above every one handed out before, by
 * this page or by an earlier load of it, so a newer question always outranks
 * an older one.
 */
export function nextSeq() {
  lastSeq = Math.max(lastSeq + 1, Date.now());
  return lastSeq;
}

let busy = 0;

/** Wraps an engine call so the progress rule shows while any call runs. */
export async function track(promise) {
  busy += 1;
  emit("busy", busy);
  try {
    return await promise;
  } finally {
    busy -= 1;
    emit("busy", busy);
  }
}

/** Recently opened stores, newest first. */
export function recents() {
  const list = saved.get("logpress.recents", []);
  return Array.isArray(list) ? list.filter((r) => r && typeof r.path === "string") : [];
}

export function remember(path, name) {
  const list = [{ path, name }, ...recents().filter((r) => r.path !== path)].slice(0, 8);
  saved.set("logpress.recents", list);
  return list;
}

export function forget(path) {
  const list = recents().filter((r) => r.path !== path);
  saved.set("logpress.recents", list);
  return list;
}
