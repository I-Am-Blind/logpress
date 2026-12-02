import { test } from "node:test";
import assert from "node:assert/strict";
import { shapeChange } from "../ui/js/lib/change.js";
import { change } from "../ui/js/lib/format.js";

test("a change is named only where it is too large to be chance", () => {
  assert.deepEqual(shapeChange(0, 0), { kind: "steady" });
  assert.deepEqual(shapeChange(100, 100), { kind: "steady" });
  assert.deepEqual(shapeChange(100, 160), { kind: "steady" });
  assert.deepEqual(shapeChange(100, 200), { kind: "change", relative: 1 });
  assert.deepEqual(shapeChange(200, 100), { kind: "change", relative: -0.5 });
  assert.deepEqual(shapeChange(0, 10), { kind: "steady" });
  assert.deepEqual(shapeChange(0, 30), { kind: "new" });
});

test("the change named always has the sign of its two counts", () => {
  const up = shapeChange(18796, 24289);
  assert.equal(up.kind, "change");
  assert.equal(change(up.relative), "+29%");
  for (const [a, b] of [[1, 900], [900, 1], [5000, 7000], [7000, 5000], [40, 400]]) {
    const v = shapeChange(a, b);
    assert.equal(v.kind, "change", `${a} → ${b}`);
    assert.equal(Math.sign(v.relative), Math.sign(b - a), `${a} → ${b}`);
  }
});
