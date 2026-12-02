import test from "node:test";
import assert from "node:assert/strict";
import path from "node:path";
import { spawn } from "node:child_process";
import { fileURLToPath } from "node:url";
import { MockAgent, waitFor } from "../testkit/mock-agent.mjs";

const here = path.dirname(fileURLToPath(import.meta.url));
const cjsEntry = path.join(here, "..", "dist", "cjs", "index.js");

/** Run a child that logs into `endpoint` and then leaves in `mode`. */
function child(endpoint, mode) {
  const script = `
    const { init } = require(${JSON.stringify(cjsEntry)});
    const c = init({ service: "exiter", endpoint: ${JSON.stringify(endpoint)}, flushIntervalMs: 100_000, onWarn(){} });
    for (let i = 0; i < 50; i++) c.log.info("exit {i}", { i });
    process.stdout.write("logged\\n");
    if (${JSON.stringify(mode)} === "linger") setInterval(() => {}, 1000);
  `;
  return spawn(process.execPath, ["-e", script], { stdio: ["ignore", "pipe", "pipe"] });
}

test("records buffered at natural exit are flushed by the beforeExit hook", async () => {
  const agent = await MockAgent.start();
  try {
    const proc = child(agent.endpoint, "exit");
    const code = await new Promise((resolve) => proc.on("exit", resolve));
    assert.equal(code, 0, "the child exited cleanly on its own");
    await waitFor(() => agent.allRecords.length === 50, "all 50 records at exit");
    assert.deepEqual(agent.allErrors, []);
    assert.deepEqual(agent.allRecords.map((r) => r.args[0]), Array.from({ length: 50 }, (_, i) => i));
  } finally {
    await agent.stop();
  }
});

test("SIGTERM flushes best effort and still terminates the process", async () => {
  const agent = await MockAgent.start();
  try {
    const proc = child(agent.endpoint, "linger");
    await new Promise((resolve) => proc.stdout.once("data", resolve));
    const exited = new Promise((resolve) => proc.on("exit", (code, signal) => resolve({ code, signal })));
    proc.kill("SIGTERM");
    const result = await exited;
    assert.ok(
      result.signal === "SIGTERM" || result.code === 143,
      `the child still died from the signal, got ${JSON.stringify(result)}`,
    );
    await waitFor(() => agent.allRecords.length === 50, "all 50 records at SIGTERM");
    assert.deepEqual(agent.allErrors, []);
  } finally {
    await agent.stop();
  }
});
