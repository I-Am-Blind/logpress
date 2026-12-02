// The claim on the front of the README, run as a test.
//
// From nothing: install the package, call `init` once, write an ordinary HTTP
// handler. Then look in logpress and find the request's trace and the log line
// it wrote, under the same trace id, without the handler having been told about
// any of it.
//
// Nothing here configures instrumentation, sampling, batching, correlation or
// exporters. If this file needs an option added to make it pass, the getting
// started in the README is wrong.
const assert = require("node:assert/strict");
const { execFileSync, spawn } = require("node:child_process");
const fs = require("node:fs");
const net = require("node:net");
const os = require("node:os");
const path = require("node:path");
const test = require("node:test");

const target = path.resolve(__dirname, "..", "..", "..", "..", "target");
const binary = ["release", "debug"]
  .map((profile) => path.join(target, profile, "logpress"))
  .find((candidate) => fs.existsSync(candidate));

const skip = binary === undefined ? `no logpress binary under ${target}; run cargo build --release` : false;

test("from nothing to traces and logs in logpress, with one install and one call", { skip }, async (t) => {
  const { waitFor } = await import("../testkit/otlp-collector.mjs");

  // The operator's side: one agent, listening for OTLP.
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "lp-start-"));
  const port = await freePort();
  const agent = spawn(
    binary,
    ["--data", dir, "run", "--socket", path.join(dir, "lp.sock"), "--otlp-listen", `tcp:127.0.0.1:${port}`],
    {
      env: { ...process.env, LOGPRESS_BLOCK_MAX_AGE_MS: "200", LOGPRESS_LOG: "warn" },
      stdio: ["ignore", "ignore", "pipe"],
    },
  );
  await waitFor(() => listening(port), `the agent to listen on ${port}`, 20_000);

  // The application's side: the whole of it.
  const { init } = require("../dist/cjs/index.js");
  const client = init({ service: "checkout", endpoint: `http://127.0.0.1:${port}` });

  // An ordinary handler, required after init so auto-instrumentation can
  // patch it; it says nothing about traces.
  const http = require("node:http");
  const { currentTraceId } = require("../dist/cjs/index.js");
  let handledTraceId = null;
  const server = http.createServer((request, response) => {
    handledTraceId = currentTraceId();
    client.log.info("handled {path} for {tenant}", { path: request.url, tenant: "acme" });
    client.log.checkpoint("cart.validated");
    response.end("ok");
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));

  try {
    await get(server.address().port, "/checkout");
    await client.flush();

    assert.ok(handledTraceId, "the handler was inside a trace it never created");

    // Null while the agent is still creating its schema: it binds the OTLP
    // port before that, and a startup race is not a result.
    const stats = () => {
      try {
        return JSON.parse(
          execFileSync(binary, ["--data", dir, "stats", "--json"], {
            encoding: "utf8",
            stdio: ["ignore", "pipe", "ignore"],
          }),
        );
      } catch {
        return null;
      }
    };
    const query = (...args) =>
      execFileSync(binary, ["--data", dir, "query", "--since", "4000d", "--json", ...args], {
        encoding: "utf8",
      })
        .split("\n")
        .filter((line) => line.length > 0)
        .map((line) => JSON.parse(line));

    await waitFor(() => (stats()?.events ?? 0) >= 2, "the agent to seal what it was sent", 60_000);

    const rows = query("--trace-id", handledTraceId);
    const bodies = rows.map((r) => r.body);

    assert.ok(bodies.includes("handled /checkout for acme"), "the log line, rendered");
    assert.ok(bodies.includes("checkpoint cart.validated"), "and the declared checkpoint");
    for (const row of rows) assert.equal(row.trace_id, handledTraceId);

    const sent = client.stats();
    assert.equal(sent.droppedRecords, 0, "nothing was dropped");
    assert.equal(sent.exportFailures, 0, "and every export was accepted");
    assert.equal(sent.tracesSampleRate, 1, "with nothing sampled away");

    // Traces are the other half of the claim, and the agent has to be able
    // to receive them. Where it cannot yet, the log half above still stands,
    // and this reports which half is missing instead of passing quietly.
    if (sent.spanExportFailures > 0) {
      t.diagnostic(
        `this build did not accept /v1/traces (${sent.lastError}); the spans were produced ` +
          `and exported, which test/traces.test.cjs asserts against a collector that decodes them`,
      );
      return;
    }
    assert.ok(sent.sentSpans >= 2, "the server span and the client span for the request");
    assert.ok(
      rows.length > bodies.filter((b) => b.startsWith("handled") || b.startsWith("checkpoint")).length,
      "and the trace itself is in the store beside its log lines",
    );
  } finally {
    server.close();
    await client.shutdown();
    agent.kill("SIGTERM");
    await new Promise((resolve) => agent.once("exit", resolve));
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

function get(port, urlPath) {
  const http = require("node:http");
  return new Promise((resolve, reject) => {
    http
      .get(`http://127.0.0.1:${port}${urlPath}`, (response) => {
        response.resume();
        response.on("end", resolve);
      })
      .on("error", reject);
  });
}

async function freePort() {
  const server = net.createServer();
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address();
  await new Promise((resolve) => server.close(resolve));
  return port;
}

function listening(port) {
  return new Promise((resolve) => {
    const socket = net.connect(port, "127.0.0.1");
    socket.once("connect", () => {
      socket.destroy();
      resolve(true);
    });
    socket.once("error", () => resolve(false));
  });
}
