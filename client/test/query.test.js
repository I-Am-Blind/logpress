import { test } from "node:test";
import assert from "node:assert/strict";
import {
  level, rowLevel, chipLit, pressChip, needle, rowsRequest, chartRequests, shapesRequest,
  narrowed, describe, validTraceId, DEFAULT_FILTERS, CHIPS,
} from "../ui/js/lib/query.js";

const WIN = { since: "2026-07-30T00:00:00.000Z", until: null };
const f = (over) => ({ ...DEFAULT_FILTERS, ...over });

test("severity numbers fall into their bands", () => {
  assert.equal(level(9).name, "INFO");
  assert.equal(level(12).name, "INFO");
  assert.equal(level(13).name, "WARN");
  assert.equal(level(24).name, "FATAL");
  assert.equal(level("error").name, "ERROR");
  assert.equal(level("weird").name, "INFO");
  assert.equal(rowLevel({ severity: "INFO", severity_number: 17 }).name, "ERROR");
  assert.equal(rowLevel({ severity: "WARN" }).name, "WARN");
});

test("chips show a threshold: the chosen level and everything above it", () => {
  const [debug, info, warn, error] = CHIPS;
  assert.ok(!chipLit(info.min, null));
  assert.ok(chipLit(warn.min, 13));
  assert.ok(chipLit(error.min, 13));
  assert.ok(!chipLit(info.min, 13));
  assert.ok(chipLit(debug.min, 5));
  assert.equal(pressChip(13, null), 13);
  assert.equal(pressChip(13, 13), null);
  assert.equal(pressChip(17, 13), 17);
});

test("the search needle is the typed text, else the shape's longest fixed run", () => {
  assert.equal(needle(f({ text: "timeout" })), "timeout");
  assert.equal(needle(f({ shape: "declined token for tenant <*> (<*> rows)" })), "declined token for tenant");
  assert.equal(needle(f({ text: "x", shape: "declined token for tenant <*>" })), "x");
  assert.equal(needle(f({})), "");
});

test("the rows request lists the newest lines with every filter", () => {
  const r = rowsRequest("/s", f({ text: "timeout", service: "auth", minSeverity: 17 }), WIN, 1000);
  assert.deepEqual(r, {
    store: "/s", since: WIN.since, until: null, contains: "timeout", service: "auth", host: null,
    traceId: null, minSeverity: 17, order: "desc", limit: 1000, histogram: null, groupBy: null,
  });
});

test("the chart asks for counts only, split by severity", () => {
  const { base, layers } = chartRequests("/s", f({}), WIN, "1h");
  assert.equal(base.limit, 0);
  assert.equal(base.histogram, "1h");
  assert.equal(base.groupBy, "severity");
  assert.deepEqual(layers.map((l) => [l.name, l.request.minSeverity, l.request.groupBy]), [
    ["warnUp", 13, null],
    ["errorUp", 17, null],
  ]);
});

test("a threshold removes the layers it already hides", () => {
  assert.deepEqual(chartRequests("/s", f({ minSeverity: 13 }), WIN, "1m").layers.map((l) => l.name), ["errorUp"]);
  assert.deepEqual(chartRequests("/s", f({ minSeverity: 17 }), WIN, "1m").layers, []);
});

test("shapes are counted with the same filters", () => {
  const r = shapesRequest("/s", f({ host: "web-1" }), WIN);
  assert.equal(r.groupBy, "template");
  assert.equal(r.limit, 0);
  assert.equal(r.host, "web-1");
});

test("filters in words", () => {
  assert.ok(!narrowed(f({})));
  assert.ok(narrowed(f({ minSeverity: 13 })));
  assert.equal(describe(f({ text: "reset", minSeverity: 13, service: "auth" })), "containing “reset”, at WARN or above, from auth");
  assert.equal(describe(f({})), "");
});

test("trace ids", () => {
  assert.ok(validTraceId("10c45352ed87d94d5912e3c6d9d79357"));
  assert.ok(validTraceId("5b8efff7-9803-8103-d269-b633813fc60c"));
  assert.ok(!validTraceId("zz"));
  assert.ok(!validTraceId(""));
});
