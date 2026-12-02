import { test } from "node:test";
import assert from "node:assert/strict";
import { storeUnreadable, storeGone } from "../ui/js/lib/errors.js";

test("a folder that cannot be read as a store is told apart from other failures", () => {
  for (const m of [
    storeGone("/data/store"),
    "This folder is not a logpress store. Its meta.db file is empty or is not a logpress database.",
    "This folder is not a logpress store. A store folder holds a file called meta.db.",
    "That folder does not exist.",
    "/data/store is not a logpress data directory (no meta.db)",
  ]) {
    assert.ok(storeUnreadable(m), m);
  }
  for (const m of [
    "The engine took longer than 2 minutes and was stopped. Try a shorter time window or a narrower search.",
    "Cannot read \"banana\" as a time; try 15m",
    "The engine crashed: attempt to subtract with overflow (at src/a.rs:1:1)",
    "",
    undefined,
  ]) {
    assert.ok(!storeUnreadable(m), String(m));
  }
  assert.equal(storeGone("/data/my store "), "The store folder is gone. It was at /data/my store .");
});
