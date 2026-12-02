import { test } from "node:test";
import assert from "node:assert/strict";
import { extent, rows, span, lineCount, durationTicks } from "../ui/js/lib/waterfall.js";

const line = (offset, severity = "INFO") => ({ kind: "log", offset_ns: offset, severity, service: "api", body: `at ${offset}` });

const TREE = {
  window: { duration_ns: 9_000_000 },
  roots: [
    {
      kind: "span", name: "GET /order", service: "api", index: 1, offset_ns: 0, duration_ns: 9_000_000,
      lines: [line(100)],
      children: [
        { kind: "span", name: "db.query", service: "api", index: 2, offset_ns: 1_000_000, duration_ns: 4_000_000, lines: [], children: [] },
        { kind: "unfinished", name: "span ab12", service: "worker", span_id: "ab12", offset_ns: 6_000_000, lines: [line(6_000_000, "ERROR"), line(8_500_000, "ERROR")], children: [] },
      ],
    },
  ],
  loose_lines: [line(50)],
};

test("a finished span runs for its duration", () => {
  assert.deepEqual(extent(TREE.roots[0].children[0]), { start: 1_000_000, end: 5_000_000, open: false });
});

test("an unfinished span runs to its last line and stays open", () => {
  assert.deepEqual(extent(TREE.roots[0].children[1]), { start: 6_000_000, end: 8_500_000, open: true });
});

test("rows follow the tree, with lines under open spans", () => {
  const all = rows(TREE);
  assert.deepEqual(all.map((r) => `${r.type}:${r.depth}`), [
    "span:0", "line:1", "span:1", "span:1", "line:2", "line:2", "loose:0", "line:1",
  ]);
  assert.equal(all[0].key, "#1");
  assert.equal(all[3].key, "ab12");
});

test("closed spans hide their lines but keep their count", () => {
  const closed = rows(TREE, () => false);
  assert.deepEqual(closed.map((r) => r.type), ["span", "span", "span", "loose"]);
  assert.equal(closed[2].lines, 2);
});

test("the trace's length covers its window and every line", () => {
  assert.equal(span(TREE), 9_000_000);
  assert.equal(span({ roots: [], loose_lines: [] }), 1);
  assert.equal(lineCount(TREE), 4);
});

test("duration ticks are round", () => {
  assert.deepEqual(durationTicks(9_000_000, 5), [0, 2_000_000, 4_000_000, 6_000_000, 8_000_000]);
  assert.deepEqual(durationTicks(1_000_000, 4), [0, 500_000, 1_000_000]);
  assert.deepEqual(durationTicks(0, 4), [0]);
});
