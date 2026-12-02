import { test } from "node:test";
import assert from "node:assert/strict";
import { tokens, longestLiteral, matcher, fits, slotCount, lineTokens, linesOfShape, UNTEMPLATED } from "../ui/js/lib/shape.js";

const SHAPE = "declined token for tenant <*> (<*> rows, <*> bytes)";

test("a shape splits into fixed text and slots", () => {
  assert.deepEqual(tokens("took <*> ms on <#>"), [
    { text: "took " }, { slot: "*" }, { text: " ms on " }, { slot: "#" },
  ]);
  assert.deepEqual(tokens("no slots"), [{ text: "no slots" }]);
  assert.deepEqual(tokens("<*>"), [{ slot: "*" }]);
  assert.equal(slotCount(SHAPE), 3);
});

test("the longest fixed run is the search needle", () => {
  assert.equal(longestLiteral(SHAPE), "declined token for tenant");
  assert.equal(longestLiteral("<*> INFO executor.Executor: Running task <*> in stage <*> (TID <*>)"), "INFO executor.Executor: Running task");
  assert.equal(longestLiteral("<*> <#>"), null);
  assert.equal(longestLiteral(UNTEMPLATED), null);
});

test("a line fits its shape and not another", () => {
  assert.ok(fits(SHAPE, "declined token for tenant a4174ed7 (8424 rows, 487888 bytes)"));
  assert.ok(!fits(SHAPE, "declined token for tenant a4174ed7"));
  assert.ok(!fits("declined token for tenant <*>", "settled token for tenant a"));
  assert.ok(fits("updated invoice <*>, lag <*> <#>", "updated invoice 3847, lag 4235 messages"));
});

test("a slot never swallows the tokens of a longer shape, and is never empty", () => {
  assert.ok(!fits("declined token for tenant <*>", "declined token for tenant a4174ed7 (8424 rows, 487888 bytes)"));
  assert.ok(!fits("price list <*> retried; next retry in <*>", "price list 7 retried; next retry in 5s, then 10s"));
  assert.ok(!fits("payload dump follows: <#>", "payload dump follows: a b"));
  assert.ok(fits("payload dump follows: <#>", "payload dump follows: ab"));
  assert.ok(!fits("took <*> ms", "took  ms"));
});

test("fixed text around a value lines up inside its token", () => {
  const shape = "snapshot <*> throttled by node-<*>.eu-west-<*>.internal in <*>";
  assert.ok(fits(shape, "snapshot 4 throttled by node-12.eu-west-3.internal in 9ms"));
  assert.ok(!fits(shape, "snapshot 4 throttled by node-12.us-east-3.internal in 9ms"));
  assert.ok(!fits(shape, "snapshot 4 throttled by node-.eu-west-3.internal in 9ms"));
  assert.ok(!fits("rebalanced coupon <#> (<*> bytes, <*>)", "rebalanced coupon 7 ( bytes, 2s)"));
  assert.ok(fits("key=<*><*> done", "key=ab done"));
  assert.ok(!fits("key=<*><*> done", "key=a done"));
});

test("regex characters in fixed text are literal", () => {
  assert.ok(fits("rate (p99) is <*>.<*>s [ok]", "rate (p99) is 1.25s [ok]"));
  assert.ok(!fits("rate (p99) is <*>.<*>s [ok]", "rate p99 is 1.25s ok"));
  assert.ok(!fits("a.b <*>", "axb 1"));
});

test("a timestamp written with a space is one value, as the engine reads it", () => {
  const spark = "<*> INFO executor.Executor: Running task <*> in stage <*> (TID <*>)";
  assert.ok(fits(spark, "17/06/09 20:10:40 INFO executor.Executor: Running task 1.0 in stage 0.0 (TID 1)"));
  assert.deepEqual(lineTokens("2026-07-30 12:00:00.5Z took 5 ms"), ["2026-07-30 12:00:00.5Z", "took", "5", "ms"]);
  assert.deepEqual(lineTokens("Jul  3 12:00:00 host cron"), ["Jul  3 12:00:00", "host", "cron"]);
  assert.deepEqual(lineTokens("081109 203615 148 INFO dfs.DataNode"), ["081109 203615", "148", "INFO", "dfs.DataNode"]);
  assert.ok(fits("[<*>] GET <*>", "[10/Oct/2000:13:55:36 -0700] GET /index.html"));
});

test("a quoted string is one value unless it holds values of its own", () => {
  assert.deepEqual(lineTokens('level=info msg="request done ok" took=5ms'), ["level=info", 'msg="request done ok"', "took=5ms"]);
  assert.ok(fits("level=info msg=<*> took=<*>", 'level=info msg="request done ok" took=5ms'));
  // With a value inside, the engine keeps the quote's words and replaces only the value.
  assert.deepEqual(lineTokens('msg="took 5 ms" ok'), ['msg="took', "5", 'ms"', "ok"]);
  assert.ok(fits('msg="took <*> ms" ok', 'msg="took 5 ms" ok'));
  const long = `"${Array.from({ length: 30 }, (_, i) => `w${i}`).join(" ")}"`;
  assert.equal(lineTokens(`say ${long}`).length, 2);
});

test("spaces are the engine's: single, never collapsed", () => {
  assert.deepEqual(lineTokens("a  b"), ["a", "", "b"]);
  assert.ok(fits("a  b", "a  b"));
  assert.ok(!fits("a b", "a  b"));
  assert.ok(!fits("a b <*>", "a\tb 1"));
});

test("a body with a stack under it is judged by its first line", () => {
  assert.ok(fits("gateway rejected token <*>", "gateway rejected token 12ab\n\tat com.example.Foo"));
  assert.ok(!fits("gateway rejected token <*>", "gateway rejected token 12ab and more\n\tat com.example.Foo"));
});

test("judging a line takes time in proportion to it", () => {
  // Lines on which a pattern of lazy wildcards backtracks for minutes.
  const line = `${"a ".repeat(20_000)}c`;
  const t0 = performance.now();
  assert.ok(!fits("<*> a <*> a <*> a <*> a <*> b", line));
  assert.ok(!fits("x<*>ab<*>ac<*>b", `x${"a".repeat(200_000)}b`));
  assert.ok(!fits("<*>", line));
  assert.ok(performance.now() - t0 < 500, `${performance.now() - t0} ms`);
});

test("the untemplated group matches anything", () => {
  assert.equal(matcher(UNTEMPLATED), null);
  assert.ok(fits(UNTEMPLATED, "anything at all"));
});

test("lines that also fit a more specific shape are kept and counted", () => {
  const general = "<#> token for tenant <*> (<*> rows, <*> bytes)";
  const equal = "approved <#> for tenant <*> (<*> rows, <*> bytes)";
  const rows = [
    { body: "declined token for tenant a (1 rows, 2 bytes)" },
    { body: "approved token for tenant b (3 rows, 4 bytes)" },
    { body: "settled token for tenant c" },
  ];
  const r = linesOfShape(general, rows, [general, SHAPE, equal, UNTEMPLATED]);
  assert.deepEqual(r.rows, rows.slice(0, 2));
  // The first also fits SHAPE, which pins down one more token. The second
  // fits a shape exactly as specific, which the engine does not prefer.
  assert.equal(r.elsewhere, 1);
  assert.ok(matcher(SHAPE).specific > matcher(general).specific);
  assert.equal(matcher(equal).specific, matcher(general).specific);
  assert.deepEqual(linesOfShape(UNTEMPLATED, rows, [SHAPE]), { rows, elsewhere: 0 });
  assert.deepEqual(linesOfShape(SHAPE, rows), { rows: rows.slice(0, 1), elsewhere: 0 });
});
