// The one place the window talks to the engine. Inside the app every call is
// a Tauri command (src-tauri/src/main.rs). In a plain browser there is no
// Tauri, and the same calls are answered from fixtures by mock.js, so the
// interface can be previewed and checked without building the app.
//
// A call that runs the engine takes a ticket, `{ owner, seq }`: who asked (a
// view, or "store" while one opens) and which of its questions this is. The
// app stops the engine run of any question its owner has since replaced, by
// asking again or by `supersede`.

import { createMock } from "./mock.js";

const tauri = globalThis.window?.__TAURI__;

/** True in a plain browser, where answers come from fixtures. */
export const preview = !tauri?.core?.invoke;

function invoke(cmd, args) {
  return tauri.core.invoke(cmd, args).catch((e) => {
    throw new Error(typeof e === "string" ? e : e?.message ?? String(e));
  });
}

const app = {
  engineInfo: () => invoke("engine_info"),
  chooseStore: () => invoke("choose_store"),
  checkStore: (store) => invoke("check_store", { store }),
  query: (request, call) => invoke("run_query", { request, call }),
  facets: (request, call) => invoke("facets", { request, call }),
  stats: (store, call) => invoke("stats", { store, call }),
  rate: (request, call) => invoke("rate", { request, call }),
  detect: (request, call) => invoke("detect", { request, call }),
  waterfall: (request, call) => invoke("waterfall", { request, call }),
  supersede: (call) => invoke("supersede", { call }),
  sampleStores: async () => [],
};

export const api = preview ? createMock() : app;
