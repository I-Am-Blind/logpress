// The window: opens a store, routes between views, and owns the keyboard.

import { api, preview } from "./backend.js";
import { state, on, setFilters, setLimit, setZone, track, nextSeq, recents, remember } from "./state.js";
import { byId, h, fill, store as saved } from "./dom.js";
import { setStatus, setEngine } from "./status.js";
import { createQueryBar } from "./querybar.js";
import { createWelcomeView } from "./views/welcome.js";
import { createLogsView } from "./views/logs.js";
import { createPatternsView } from "./views/patterns.js";
import { createOverviewView } from "./views/overview.js";
import { createTraceView } from "./views/trace.js";
import { DEFAULT_FILTERS } from "./lib/query.js";
import { EPOCH_ISO, DAY, resolveRange, storeSpan } from "./lib/time.js";
import { sentence } from "./lib/format.js";

const VIEWS = ["logs", "patterns", "overview", "trace"];
const MODES = { logs: "full", patterns: "full", overview: "time", trace: "none", welcome: "none" };
const params = preview ? new URLSearchParams(location.search) : new URLSearchParams();

let current = "welcome";
const dirty = new Set(VIEWS);
let samples = [];
let problem = null;

const querybar = createQueryBar({ onPreset: () => views.logs.clearHistory() });

const ctx = {
  api,
  go,
  openStore,
  chooseStore,
  openTrace(id, around) {
    state.trace = { id, around: Number.isFinite(around) ? around : null };
    dirty.add("trace");
    go("trace");
  },
  narrowToShape(shape) {
    setFilters({ shape });
    go("logs");
  },
  /**
   * The window a range covers now. "All" is the store as it is at this
   * moment, which may have grown since it was opened, so its span is read
   * again first. When that fails the last span is kept, and the view's own
   * calls report what is wrong.
   */
  async currentWindow(range, call) {
    const store = state.store;
    if (store && range?.preset === "all") {
      try {
        const svc = await track(api.facets({ store: store.path, field: "service", since: EPOCH_ISO, until: null, limit: 1 }, call));
        store.extent = storeSpan(svc);
      } catch {
        // Kept as it was.
      }
    }
    return resolveRange(range, Date.now(), state.store?.extent);
  },
};

const views = {
  welcome: createWelcomeView(byId("view-welcome"), ctx),
  logs: createLogsView(byId("view-logs"), ctx),
  patterns: createPatternsView(byId("view-patterns"), ctx),
  overview: createOverviewView(byId("view-overview"), ctx),
  trace: createTraceView(byId("view-trace"), ctx),
};

/* Theme: follows the system until toggled. Toggling to what the system
   already shows goes back to following it. */
const systemDark = matchMedia("(prefers-color-scheme: dark)");

function effectiveDark() {
  const t = document.documentElement.dataset.theme;
  return t ? t === "dark" : systemDark.matches;
}

function applyTheme(mode) {
  if (mode === "light" || mode === "dark") document.documentElement.dataset.theme = mode;
  else delete document.documentElement.dataset.theme;
  const dark = effectiveDark();
  const label = `${dark ? "Dark" : "Light"} theme${mode === "light" || mode === "dark" ? "" : ", following the system"}. Switch to ${dark ? "light" : "dark"}.`;
  byId("theme-button").title = label;
  byId("theme-label").textContent = label;
}

byId("theme-button").addEventListener("click", () => {
  const next = effectiveDark() ? "light" : "dark";
  const mode = (next === "dark") === systemDark.matches ? "auto" : next;
  saved.set("logpress.theme", mode);
  applyTheme(mode);
});
systemDark.addEventListener("change", () => applyTheme(saved.get("logpress.theme", "auto")));
applyTheme(params.get("theme") ?? saved.get("logpress.theme", "auto"));

/* Routing */
function go(name) {
  if (location.hash.slice(1) !== name) location.hash = name;
  else show(name);
}

function show(name) {
  const target = state.store && VIEWS.includes(name) ? name : state.store ? "logs" : "welcome";
  current = target;
  for (const [n, v] of Object.entries({ welcome: "view-welcome", logs: "view-logs", patterns: "view-patterns", overview: "view-overview", trace: "view-trace" })) {
    byId(v).hidden = n !== target;
  }
  for (const tab of document.querySelectorAll(".tab")) {
    if (tab.dataset.view === target) tab.setAttribute("aria-current", "page");
    else tab.removeAttribute("aria-current");
    if (state.store) tab.removeAttribute("aria-disabled");
    else tab.setAttribute("aria-disabled", "true");
  }
  querybar.setMode(MODES[target]);
  if (target === "welcome") {
    renderWelcome();
    setStatus(state.engine?.error ? "The engine was not found" : "No store open", []);
    return Promise.resolve();
  }
  if (dirty.has(target)) {
    dirty.delete(target);
    return Promise.resolve(views[target].refresh());
  }
  views[target].shown?.();
  return Promise.resolve();
}

window.addEventListener("hashchange", () => show(location.hash.slice(1)));

/**
 * Every view will ask again when next shown. The current one asks now; the
 * others give up the answers they are still waiting for, which nobody will see.
 */
function askAgain() {
  for (const v of VIEWS) {
    dirty.add(v);
    if (v !== current) views[v].cancel();
  }
  if (VIEWS.includes(current)) {
    dirty.delete(current);
    views[current].refresh();
  }
}

on("filters", askAgain);
on("zone", askAgain);

/* Progress: a rule that grows while any engine call runs. */
const progress = byId("progress");
on("busy", (n) => {
  if (n > 0 && !progress.classList.contains("running")) {
    progress.classList.remove("done");
    void progress.offsetWidth;
    progress.classList.add("running");
  } else if (n === 0) {
    progress.classList.remove("running");
    progress.classList.add("done");
  }
});

/* Stores */
const storeButton = byId("store-button");
const storeMenu = byId("store-menu");

function basename(path) {
  return String(path).replace(/[\\/]+$/, "").split(/[\\/]/).pop() || path;
}

function renderWelcome() {
  views.welcome.render({
    stores: preview ? [] : recents(),
    samples,
    problem: state.engine?.error ?? problem,
    engineMissing: Boolean(state.engine?.error),
  });
}

function renderStoreMenu() {
  const list = preview ? samples : recents();
  fill(byId("store-list"), list.map((r) => h("li", {},
    h("button", {
      class: "store-item", type: "button", "aria-current": String(r.path === state.store?.path),
      onclick: () => {
        closeStoreMenu();
        openStore(r.path);
      },
    }, h("span", { class: "store-item-name" }, r.name), h("span", { class: "store-item-path" }, r.label ?? r.path)))));
}

function openStoreMenu() {
  renderStoreMenu();
  storeMenu.hidden = false;
  storeButton.setAttribute("aria-expanded", "true");
}

function closeStoreMenu() {
  if (storeMenu.hidden) return false;
  storeMenu.hidden = true;
  storeButton.setAttribute("aria-expanded", "false");
  return true;
}

storeButton.addEventListener("click", () => (storeMenu.hidden ? openStoreMenu() : closeStoreMenu()));
byId("store-choose").addEventListener("click", () => {
  closeStoreMenu();
  chooseStore();
});
document.addEventListener("pointerdown", (e) => {
  if (!storeMenu.hidden && !storeMenu.contains(e.target) && !storeButton.contains(e.target)) closeStoreMenu();
});

async function chooseStore() {
  try {
    const path = await api.chooseStore();
    if (path) await openStore(path);
  } catch (err) {
    problem = { message: err?.message ?? String(err) };
    if (!state.store) renderWelcome();
    else setStatus(sentence(problem.message), [], { error: true });
  }
}

let opening = 0;

async function openStore(path) {
  const call = { owner: "store", seq: nextSeq() };
  opening = call.seq;
  setStatus("Opening the store", []);
  try {
    await api.checkStore(path);
    const [svc, hst] = await Promise.all([
      track(api.facets({ store: path, field: "service", since: EPOCH_ISO, until: null, limit: 200 }, call)),
      track(api.facets({ store: path, field: "host", since: EPOCH_ISO, until: null, limit: 200 }, call)),
    ]);
    // Another store was chosen while this one opened.
    if (opening !== call.seq) return;
    for (const v of VIEWS) views[v].cancel();
    const names = (f, none) => (f?.rows ?? []).map((r) => r.name).filter((n) => n && n !== none);
    problem = null;
    state.store = {
      path,
      name: basename(path),
      extent: storeSpan(svc),
      services: names(svc, "(no service)"),
      hosts: names(hst, "(no host)"),
    };
    if (!preview) remember(path, state.store.name);
    byId("store-name").textContent = state.store.name;
    storeButton.title = path;
    const stale = state.store.extent && state.store.extent.to < Date.now() - DAY;
    state.filters = { ...DEFAULT_FILTERS, range: { preset: stale || !state.store.extent ? "all" : "24h" } };
    state.limit = 1000;
    state.trace = null;
    state.shapes = [];
    views.logs.clearHistory();
    querybar.syncStore();
    querybar.sync();
    for (const v of VIEWS) dirty.add(v);
    const want = location.hash.slice(1);
    await show(VIEWS.includes(want) ? want : "logs");
  } catch (err) {
    if (opening !== call.seq) return;
    problem = { message: err?.message ?? String(err), path };
    if (!state.store) {
      show("welcome");
    } else {
      setStatus(`${sentence(problem.message)} (${path})`, [], { error: true });
    }
  }
}

/* Keyboard */
function typing(el) {
  return el && (el.tagName === "INPUT" || el.tagName === "TEXTAREA" || el.tagName === "SELECT" || el.isContentEditable);
}

document.addEventListener("keydown", (e) => {
  if (e.metaKey || e.ctrlKey || e.altKey) return;
  const view = VIEWS.includes(current) ? views[current] : null;
  if (e.key === "Escape") {
    if (querybar.closeRange() || closeStoreMenu()) return e.preventDefault();
    if (typing(e.target)) {
      e.target.blur();
      return;
    }
    if (view?.escape?.()) return e.preventDefault();
    return;
  }
  if (typing(e.target)) return;
  if (e.key === "/") {
    if (querybar.focusSearch()) e.preventDefault();
    return;
  }
  if (!view) return;
  if (e.key === "j" || e.key === "ArrowDown") {
    e.preventDefault();
    view.move?.(1);
  } else if (e.key === "k" || e.key === "ArrowUp") {
    e.preventDefault();
    view.move?.(-1);
  } else if (e.key === "Enter" && !(e.target instanceof HTMLButtonElement) && !(e.target instanceof HTMLAnchorElement)) {
    e.preventDefault();
    view.activate?.();
  }
});

/* Times shown in the reader's zone or in UTC; the status line switches. */
function renderZone() {
  const b = byId("zone-button") ?? h("button", { class: "link-button", id: "zone-button", type: "button", onclick: () => setZone(!state.utc) });
  b.textContent = state.utc ? "UTC" : "Local time";
  b.title = state.utc ? "Times are UTC. Show them in your zone." : "Times are in your zone. Show them in UTC.";
  const end = byId("status-engine");
  if (!b.isConnected) end.before(b);
}
on("zone", renderZone);

/* Start */
async function start() {
  renderZone();
  try {
    state.engine = await api.engineInfo();
    setEngine(`logpress ${String(state.engine.version).split(" ")[0]}`, `${state.engine.version}\n${state.engine.path}`);
  } catch (err) {
    state.engine = { error: err?.message ?? String(err) };
    setEngine("No engine");
  }
  samples = preview ? await api.sampleStores() : [];
  if (state.engine.error) return show("welcome");
  const first = preview ? (params.get("store") ? `fixtures/${params.get("store")}` : samples[1]?.path ?? samples[0]?.path) : recents()[0]?.path;
  if (preview && params.get("view") === "welcome") return show("welcome");
  if (!first) return show("welcome");
  await openStore(first);
  if (preview) await previewHooks();
}

/** Preview only: URL parameters that set a state, so it can be screenshotted. */
async function previewHooks() {
  const patch = {};
  if (params.get("q")) patch.text = params.get("q");
  if (params.get("sev")) patch.minSeverity = Number(params.get("sev"));
  if (params.get("range")) patch.range = { preset: params.get("range") };
  if (params.get("from") && params.get("to")) patch.range = { from: Date.parse(params.get("from")), to: Date.parse(params.get("to")) };
  if (params.get("trace-filter")) patch.traceId = params.get("trace-filter");
  if (params.get("utc") === "1") setZone(true);
  if (Object.keys(patch).length) setFilters(patch);
  if (params.get("limit")) setLimit(Number(params.get("limit")));
  if (params.get("trace")) ctx.openTrace(params.get("trace"), null);
  if (params.get("select") && current === "logs") {
    await new Promise((r) => setTimeout(r, 600));
    views.logs.debugSelect(Number(params.get("select")));
  }
}

start();
