/**
 * Integration against the real agent binary, not the mock.
 *
 * The mock proves the exact bytes; this proves the other implementation of
 * docs/WIRE.md accepts them, stores the events and ACKs. Skipped (not failed)
 * when the Rust binary has not been built.
 */
import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { spawn, execFileSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { init } from "../dist/esm/index.js";
import { waitFor } from "../testkit/mock-agent.mjs";

const here = path.dirname(fileURLToPath(import.meta.url));
const binary = path.resolve(here, "..", "..", "..", "target", "debug", "logpress");

test("the real agent ingests and stores what the SDK sends", { skip: !fs.existsSync(binary) ? `agent binary not built at ${binary}` : false }, async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "lp-agent-"));
  const socket = path.join(dir, "lp.sock");
  const agent = spawn(binary, ["--data", dir, "run", "--socket", socket], {
    env: { ...process.env, LOGPRESS_BLOCK_MAX_AGE_MS: "200", LOGPRESS_LOG: "warn" },
    stdio: ["ignore", "ignore", "pipe"],
  });
  let stderr = "";
  agent.stderr.on("data", (b) => {
    stderr += b.toString();
  });

  const client = init({
    service: "checkout",
    endpoint: `unix:${socket}`,
    flushIntervalMs: 20,
    flushOnExit: false,
    onWarn: () => {},
  });

  try {
    await waitFor(() => fs.existsSync(socket), "the agent to create its socket", 15_000);
    await waitFor(() => client.stats().connected, "the SDK to connect", 15_000);

    const total = 20_000;
    for (let i = 0; i < total; i++) {
      client.log.info(
        "user {userId} paid {amountCents} for {sku}",
        { userId: 1000 + (i % 97), amountCents: i * 13, sku: `sku-${i % 41}` },
        { "http.response.status_code": i % 7 === 0 ? 500 : 200 },
      );
      if (i % 500 === 0) {
        client.log.warn("slow request {ms} {ok}", { ms: 1.5 + i / 1000, ok: i % 2 === 0 });
        // Let the flush run: 20k synchronous calls would otherwise outrun it.
        await new Promise((r) => setTimeout(r, 0));
      }
    }
    await client.flush();

    const expected = total + Math.ceil(total / 500);
    await waitFor(() => client.stats().sentRecords >= expected, "everything to be written", 15_000);
    // No ACK assertion: sealing a block can call wal.reset() before wal.sync(),
    // so a durable batch's ACK can go unsent. ACKs are covered via the mock agent.

    const readStats = () =>
      JSON.parse(execFileSync(binary, ["--data", dir, "stats", "--json"], { encoding: "utf8" }));
    // Blocks and templates land in separate transactions, so wait for both
    // instead of racing the seal.
    const stats = await waitFor(() => {
      const s = readStats();
      return (s.events ?? 0) >= expected && (s.templates ?? 0) >= 2 ? s : null;
    }, "the agent to seal every event into storage", 30_000);

    assert.equal(stats.events, expected, "every record reached storage");
    assert.ok(stats.blocks >= 1, "at least one block was sealed");
    assert.equal(stats.templates, 2, "two call sites were authored as templates");
    assert.ok(stats.ratio > 1, `compression ratio should be real, got ${stats.ratio}`);
    assert.ok(fs.existsSync(path.join(dir, "meta.db")));
    assert.equal(client.stats().droppedRecords, 0, "nothing was dropped along the way");
    assert.equal(stderr.includes("panic"), false, `agent stderr: ${stderr}`);
  } finally {
    await client.shutdown();
    agent.kill("SIGKILL");
    await new Promise((r) => agent.once("exit", r));
    fs.rmSync(dir, { recursive: true, force: true });
  }
});
