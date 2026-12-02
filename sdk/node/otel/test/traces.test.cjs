// Traces, from nothing but one init call.
//
// CommonJS: auto-instrumentation patches modules as they are required, so
// it can only patch what is required after `init` runs, and an ESM
// `import` of a builtin is not something require-in-the-middle can hook.
// A user writing ESM needs Node's `--import` loader hooks; a user writing
// CommonJS needs nothing, which is the case this file covers.
//
// One `init` for the whole file, because that is how a process uses it. A
// second `init` after a `shutdown` cannot re-instrument modules already in
// the require cache: a limitation of patching a loaded module, not
// something this package can paper over.
//
// The collector runs in a child process because a real one always does.
// Sharing a process would have the collector's own `POST /v1/logs` traced,
// exported and traced again: an artefact of the setup, not of the product.
const assert = require("node:assert/strict");
const test = require("node:test");

const { init } = require("../dist/cjs/index.js");

let collector;
let client;
let server;
let waitFor;
let get;

test.before(async () => {
  const testkit = await import("../testkit/otlp-collector.mjs");
  waitFor = testkit.waitFor;
  collector = await testkit.CollectorProcess.start();

  client = init({
    service: "checkout",
    endpoint: collector.url,
    flushIntervalMs: 10,
    flushOnExit: false,
    onWarn: () => {},
  });

  // Required after init, so auto-instrumentation can patch it.
  const http = require("node:http");
  server = http.createServer((request, response) => {
    client.log.info("handled {path}", { path: request.url });
    response.end("ok");
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const port = server.address().port;
  get = (path) =>
    new Promise((resolve, reject) => {
      http
        .get(`http://127.0.0.1:${port}${path}`, (response) => {
          response.resume();
          response.on("end", resolve);
        })
        .on("error", reject);
    });
});

test.after(async () => {
  server?.close();
  await client?.shutdown();
  await collector?.stop();
});

/** Wait until the collector holds at least this many spans and logs. */
async function captured(spans, logs) {
  return await waitFor(
    async () => {
      const c = await collector.captured();
      return c.spans.length >= spans && c.logs.length >= logs ? c : null;
    },
    `${spans} spans and ${logs} log records`,
    20_000,
  );
}

test("one init call turns an ordinary HTTP handler into traces and logs", async () => {
  await get("/checkout");
  await client.flush();
  const c = await captured(2, 1);

  assert.deepEqual(c.errors, [], "the collector decoded every export");

  const serverSpan = c.spans.find((s) => s.kind === 2);
  const clientSpan = c.spans.find((s) => s.kind === 3);
  assert.ok(serverSpan, "an HTTP server span, from auto-instrumentation alone");
  assert.ok(clientSpan, "and the client span for the request that caused it");
  assert.equal(serverSpan.traceId, clientSpan.traceId, "both sides of one request, one trace");
  assert.equal(serverSpan.attributes["url.path"], "/checkout");
  assert.equal(serverSpan.resource["service.name"], "checkout");
  assert.equal(serverSpan.resource["telemetry.distro.name"], "@logpress/otel");
});

test("a log written inside a request carries that request's trace id", async () => {
  await get("/pay");
  await client.flush();
  const c = await captured(4, 2);

  const record = c.logs.find((r) => r.body === "handled /pay");
  assert.ok(record, "the handler's own log line");
  assert.ok(record.traceId, "it has a trace id without the handler passing one");
  assert.ok(record.spanId, "and the span it was written inside");

  const serverSpan = c.spans.find((s) => s.kind === 2 && s.attributes["url.path"] === "/pay");
  assert.ok(serverSpan);
  assert.equal(record.traceId, serverSpan.traceId, "the same trace as the request that emitted it");
  assert.equal(record.spanId, serverSpan.spanId, "and the same span");
});

test("the exporter's own requests are not traced", async () => {
  // Without this, posting a span produces a client span, which is itself
  // posted, recursively: one instrumented request would never stop growing.
  const before = (await collector.captured()).spans.length;
  await get("/settle");
  await client.flush();
  await captured(before + 2, 3);

  await new Promise((resolve) => setTimeout(resolve, 750));
  await client.flush();

  const c = await collector.captured();
  assert.equal(c.spans.length, before + 2, "one request is exactly two spans, and there is no feedback loop");
  assert.equal(client.stats().droppedSpans, 0);
  assert.equal(client.stats().spanExportFailures, 0);
});

test("nothing is sampled away", async () => {
  const before = (await collector.captured()).spans.length;
  for (let i = 0; i < 20; i++) await get(`/item/${i}`);
  await client.flush();
  const c = await captured(before + 40, 0);

  assert.equal(client.stats().tracesSampleRate, 1);
  assert.equal(
    c.spans.length,
    before + 40,
    "twenty requests, forty spans: every one of them, because none is sampled away",
  );
});
