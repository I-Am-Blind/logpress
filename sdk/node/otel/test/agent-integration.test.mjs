// Against the real logpress binary: what was sent is what is stored.
//
// Skips itself when the binary has not been built, the same way
// sdk/node/test/agent-integration.test.mjs does, so a checkout without a
// compiled agent still runs the rest of the suite.
//
// The count is asserted exactly: a difference between what a producer
// emitted and what a store holds (what the assertions below call
// INGEST_MISMATCH) is reported loudly and never divided away, since every
// throughput or compression number computed over a mismatch is meaningless.
import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import fs from "node:fs";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

import { init } from "../dist/esm/index.js";
import { waitFor } from "../testkit/otlp-collector.mjs";

const here = path.dirname(fileURLToPath(import.meta.url));
const target = path.resolve(here, "..", "..", "..", "..", "target");
const binary = ["release", "debug"]
  .map((profile) => path.join(target, profile, "logpress"))
  .find((candidate) => fs.existsSync(candidate));

const skip = binary === undefined ? `no logpress binary under ${target}; run cargo build --release` : false;

async function freePort() {
  const server = net.createServer();
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address();
  await new Promise((resolve) => server.close(resolve));
  return port;
}

/**
 * Start an agent with OTLP/HTTP enabled, and tear it down afterwards. `env` is
 * added to the agent's environment, for a test that needs a setting changed.
 */
async function withAgent(fn, env = {}) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "lp-otel-"));
  const port = await freePort();
  const agent = spawn(
    binary,
    ["--data", dir, "run", "--socket", path.join(dir, "lp.sock"), "--otlp-listen", `tcp:127.0.0.1:${port}`],
    {
      // A short block age so records become queryable in test time, instead
      // of in the default five seconds; `stats` counts sealed blocks only.
      env: { ...process.env, LOGPRESS_BLOCK_MAX_AGE_MS: "200", LOGPRESS_LOG: "warn", ...env },
      stdio: ["ignore", "ignore", "pipe"],
    },
  );
  let stderr = "";
  agent.stderr.on("data", (b) => (stderr += b.toString()));

  // Null until the agent has finished creating its schema: it binds the
  // OTLP port before that, so a `stats` run in between fails with "no such
  // table". Callers poll instead of treating a startup race as a result.
  const stats = () => {
    try {
      return JSON.parse(execFileSync(binary, ["--data", dir, "stats", "--json"], { encoding: "utf8", stdio: ["ignore", "pipe", "ignore"] }));
    } catch {
      return null;
    }
  };
  const query = (...args) =>
    execFileSync(binary, ["--data", dir, "query", "--since", "4000d", "--json", ...args], { encoding: "utf8" })
      .split("\n")
      .filter((line) => line.length > 0)
      .map((line) => JSON.parse(line));
  const waterfall = (traceId) =>
    JSON.parse(
      execFileSync(binary, ["--data", dir, "waterfall", "--trace-id", traceId, "--json"], { encoding: "utf8" }),
    );

  try {
    await waitFor(() => listening(port), `the agent to listen on ${port}`, 20_000);
    await fn({ endpoint: `http://127.0.0.1:${port}`, stats, query, waterfall, dir });
  } finally {
    agent.kill("SIGTERM");
    await new Promise((resolve) => agent.once("exit", resolve));
    fs.rmSync(dir, { recursive: true, force: true });
    if (stderr.includes("panic")) assert.fail(`the agent panicked: ${stderr}`);
  }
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

test("200,000 records are sent and exactly 200,000 are stored", { skip }, async () => {
  await withAgent(async ({ endpoint, stats }) => {
    const warnings = [];
    const client = init({
      service: "checkout",
      endpoint,
      instrumentations: false,
      traces: false,
      flushIntervalMs: 10,
      flushOnExit: false,
      onWarn: (m) => warnings.push(m),
    });
    try {
      const total = 200_000;
      const highWater = 16_000;
      for (let i = 0; i < total; i++) {
        client.log.info("user {userId} paid {amountCents}", { userId: i, amountCents: i * 7 });
        if (i % 500 !== 499) continue;
        // A yield every 500 calls, so exports get a turn: a fully synchronous
        // loop outruns any bounded queue, because export needs the event loop.
        await new Promise((resolve) => setImmediate(resolve));
        // This is what the queue gauge is for: this loop can emit faster
        // than OTLP/HTTP can carry records while every response waits on
        // the agent's fsync. Skipping this check, a run can drop thousands
        // of records, counted and warned, but dropped.
        if (client.stats().bufferedRecords > highWater) await client.flush();
      }
      await client.flush();

      const sent = client.stats();
      assert.equal(sent.droppedRecords, 0, "the SDK dropped nothing");
      assert.equal(sent.exportFailures, 0, "and every export was accepted");
      assert.equal(sent.sentRecords, total, `the SDK sent ${total}`);
      assert.deepEqual(warnings, [], "a clean run is a silent one");

      const stored = await waitFor(
        () => {
          const s = stats();
          return (s?.events ?? 0) >= total ? s : null;
        },
        `the agent to seal ${total} events`,
        120_000,
      );

      // The assertion this test exists for.
      assert.equal(
        stored.events,
        total,
        `INGEST_MISMATCH: sent ${total}, stored ${stored.events} — any ratio or ` +
          `throughput computed across this difference is not comparable and must not be quoted`,
      );
      assert.equal(stored.dropped_records, 0, "and the agent dropped nothing either");
      assert.ok(stored.templates >= 1, "the message template was stored once, not once per line");
    } finally {
      await client.shutdown();
    }
  });
});

/** The bodies of the two lines `logInsideSpan` writes inside its span. */
const INSIDE_SPAN = ["charging 1999", "checkpoint cart.validated"];

/**
 * A client that exports spans as well as log records. A log line carries a
 * trace id and a span id only while a span is active, and the agent stores that
 * span from `/v1/traces` beside the lines that name it.
 */
function tracingClient(endpoint) {
  return init({
    service: "checkout",
    endpoint,
    instrumentations: false,
    traces: true,
    flushIntervalMs: 10,
    flushOnExit: false,
    onWarn: () => {},
  });
}

/**
 * Writes the `INSIDE_SPAN` lines inside one span named "checkout" and one more
 * line after that span has ended, flushes the lines and the span, and returns
 * the span's context.
 */
async function logInsideSpan(client) {
  const { trace, context } = await import("@opentelemetry/api");
  const span = trace.getTracer("test").startSpan("checkout");
  await context.with(trace.setSpan(context.active(), span), async () => {
    client.log.info("charging {amountCents}", { amountCents: 1999 });
    client.log.checkpoint("cart.validated");
  });
  span.end();
  client.log.info("outside the request", {});
  await client.flush();
  return span.spanContext();
}

test("a log line is queryable by the trace it belongs to", { skip }, async () => {
  await withAgent(async ({ endpoint, query, stats, waterfall }) => {
    const client = tracingClient(endpoint);
    try {
      const { traceId } = await logInsideSpan(client);
      await waitFor(() => (stats()?.events ?? 0) >= 4, "the agent to seal three log lines and the span", 60_000);

      const rows = query("--trace-id", traceId);
      const bodies = rows.map((r) => r.body);

      // Asserted by content, not by row count: the span's own row belongs
      // to this trace as well.
      assert.ok(bodies.includes("charging 1999"), "the log line written inside the span");
      assert.ok(bodies.includes("checkpoint cart.validated"), "and the checkpoint");
      assert.ok(!bodies.includes("outside the request"), "and nothing written outside it");
      for (const row of rows) {
        assert.equal(row.trace_id, traceId, "every row belongs to the trace that was asked for");
      }

      // A line's span is stored by number, not by the id the SDK sent,
      // unless `ingest.span_ids_original` is on (docs/CONFIGURATION.md,
      // "Span id renumbering"), which is not the default. A row has
      // `span_id` only when the event holds one (docs/QUERY-API.md), so
      // these rows have none; the waterfall joins a line to its span by
      // that number instead.
      for (const body of INSIDE_SPAN) {
        const row = rows.find((r) => r.body === body);
        assert.equal(row.span_id, undefined, `${body} holds no span id on the default configuration`);
      }
      const report = waterfall(traceId);
      const span = report.roots.find((n) => n.kind === "span" && n.name === "checkout");
      assert.ok(span, "the span the lines were written inside is stored");
      assert.deepEqual(
        span.lines.filter((l) => l.kind === "log").map((l) => l.body).sort(),
        [...INSIDE_SPAN].sort(),
        "and each line is attached to the span it was written inside",
      );
      assert.equal(report.findings.lines_not_attached, 0, "and no line of the trace is left unattached");
    } finally {
      await client.shutdown();
    }
  });
});

test("with ingest.span_ids_original on, a row carries the span id it arrived with", { skip }, async () => {
  await withAgent(
    async ({ endpoint, query, stats }) => {
      const client = tracingClient(endpoint);
      try {
        const { traceId, spanId } = await logInsideSpan(client);
        await waitFor(() => (stats()?.events ?? 0) >= 4, "the agent to seal three log lines and the span", 60_000);

        const rows = query("--trace-id", traceId);
        for (const body of INSIDE_SPAN) {
          const row = rows.find((r) => r.body === body);
          assert.ok(row, `${body} is in the trace`);
          assert.equal(row.span_id, spanId, `${body} carries the id of the span it was written inside`);
        }
      } finally {
        await client.shutdown();
      }
    },
    { LOGPRESS_SPAN_IDS_ORIGINAL: "1" },
  );
});

// Traces: spans exported to the agent's `/v1/traces` reach the store. The
// export side on its own (produced, batched and encoded) is covered by
// test/traces.test.cjs, against a collector that decodes them.
//
// This test asks the running agent whether it accepts `/v1/traces` first,
// and skips with the agent's answer for a build that ingests logs only.
test("spans reach the store once the agent accepts /v1/traces", { skip }, async (t) => {
  await withAgent(async ({ endpoint, stats }) => {
    const accepted = await tracesAccepted(endpoint);
    if (!accepted) {
      t.skip(
        `this build answers ${endpoint}/v1/traces with 404 (logs only), so there is nowhere ` +
          `for spans to land. The export side is covered by test/traces.test.cjs.`,
      );
      return;
    }

    const client = init({
      service: "checkout",
      endpoint,
      instrumentations: false,
      flushIntervalMs: 10,
      flushOnExit: false,
      onWarn: () => {},
    });
    try {
      const { trace, context } = await import("@opentelemetry/api");
      const tracer = trace.getTracer("test");
      const span = tracer.startSpan("checkout");
      await context.with(trace.setSpan(context.active(), span), async () => {
        client.log.info("charging {amountCents}", { amountCents: 1999 });
      });
      span.end();
      await client.flush();

      const sent = client.stats();
      assert.equal(sent.spanExportFailures, 0, "the agent accepted the span export");
      assert.equal(sent.droppedSpans, 0);
      assert.equal(sent.sentSpans, 1);

      const stored = await waitFor(
        () => {
          const s = stats();
          return (s?.events ?? 0) >= 2 ? s : null;
        },
        "the agent to seal the log record and the span",
        60_000,
      );
      assert.ok(stored.events >= 2, "the span is in the store alongside the log line");
    } finally {
      await client.shutdown();
    }
  });
});

/** Does this build answer POST /v1/traces at all? */
async function tracesAccepted(endpoint) {
  const response = await fetch(`${endpoint}/v1/traces`, {
    method: "POST",
    headers: { "Content-Type": "application/x-protobuf" },
    body: new Uint8Array(0),
  });
  return response.status !== 404;
}

test("the message template is stored once for many records", { skip }, async () => {
  await withAgent(async ({ endpoint, stats, query }) => {
    const client = init({
      service: "checkout",
      endpoint,
      instrumentations: false,
      traces: false,
      flushIntervalMs: 10,
      flushOnExit: false,
      onWarn: () => {},
    });
    try {
      const total = 5_000;
      for (let i = 0; i < total; i++) {
        client.log.info("user {userId} paid {amountCents}", { userId: i, amountCents: i * 3 });
        if (i % 500 === 499) await new Promise((resolve) => setImmediate(resolve));
      }
      await client.flush();
      const stored = await waitFor(
        () => {
          const s = stats();
          return (s?.events ?? 0) >= total ? s : null;
        },
        `the agent to seal ${total} events`,
        120_000,
      );

      assert.equal(stored.events, total, "INGEST_MISMATCH: sent and stored must agree");
      assert.equal(stored.templates, 1, `${total} records, one template`);

      // The body still reads back as the line the application meant to write:
      // logpress re-renders the template and refuses the fast path unless it
      // reproduces the message byte for byte.
      const rows = query("--contains", "user 4999 paid", "--limit", "5");
      assert.equal(rows.length, 1);
      assert.equal(rows[0].body, "user 4999 paid 14997");
    } finally {
      await client.shutdown();
    }
  });
});
