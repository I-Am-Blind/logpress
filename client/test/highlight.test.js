import { test } from "node:test";
import assert from "node:assert/strict";
import { segments, firstLine } from "../ui/js/lib/highlight.js";

test("every occurrence is marked, left to right", () => {
  assert.deepEqual(segments("a timeout, then a timeout", "timeout"), [
    { text: "a ", hit: false },
    { text: "timeout", hit: true },
    { text: ", then a ", hit: false },
    { text: "timeout", hit: true },
  ]);
});

test("matching is case-sensitive, as the engine's is", () => {
  assert.deepEqual(segments("Timeout", "timeout"), [{ text: "Timeout", hit: false }]);
});

test("occurrences do not overlap", () => {
  assert.deepEqual(segments("aaaa", "aa"), [
    { text: "aa", hit: true },
    { text: "aa", hit: true },
  ]);
});

test("no needle, or no text, marks nothing", () => {
  assert.deepEqual(segments("line", ""), [{ text: "line", hit: false }]);
  assert.deepEqual(segments("", "x"), []);
  assert.deepEqual(segments(null, "x"), []);
});

test("a body's first line and how many follow", () => {
  assert.deepEqual(firstLine("one"), { line: "one", more: 0 });
  assert.deepEqual(firstLine("one\n\tat a\n\tat b"), { line: "one", more: 2 });
  assert.deepEqual(firstLine("one\r\ntwo\n"), { line: "one", more: 1 });
  assert.deepEqual(firstLine(undefined), { line: "", more: 0 });
});
