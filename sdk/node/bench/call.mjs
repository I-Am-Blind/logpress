/**
 * Microbenchmark for the one number that matters: nanoseconds of host-app time
 * spent inside `log.info`.
 *
 *   node bench/call.mjs [iterations]
 *
 * Two scenarios, because they exercise different paths:
 *   - agent absent: nothing drains the buffer, so it fills and drops oldest.
 *   - mock consumer: a real socket accepts and drains, so the timer and the
 *     buffer-pressure flush run in between calls.
 *
 * Mean comes from a bulk loop (no per-call clock overhead). p50/p99 come from
 * per-call timing with the measured cost of the clock pair subtracted, since
 * two process.hrtime.bigint() calls cost more than the operation being timed.
 */
import { spawn } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { init } from "../dist/esm/index.js";

const N = Number(process.argv[2] ?? 1_000_000);
const WARMUP = Math.min(200_000, N);

function bulk(fn, n) {
  for (let i = 0; i < WARMUP; i++) fn(i);
  const t0 = process.hrtime.bigint();
  for (let i = 0; i < n; i++) fn(i);
  const t1 = process.hrtime.bigint();
  return Number(t1 - t0) / n;
}

/**
 * Same as `bulk`, but yields to the event loop every `chunk` calls so the SDK's
 * flush actually runs. A synchronous million-call loop starves it completely,
 * which would make the "with a consumer" scenario a lie. Only the time inside
 * the chunks is counted, which is exactly the host application's cost.
 */
async function bulkInterleaved(fn, n, chunk = 5000) {
  for (let i = 0; i < WARMUP; i++) fn(i);
  let nanos = 0n;
  let i = 0;
  while (i < n) {
    const end = Math.min(i + chunk, n);
    const t0 = process.hrtime.bigint();
    for (; i < end; i++) fn(i);
    nanos += process.hrtime.bigint() - t0;
    // A timer yield, not setImmediate: the poll phase has to run for queued
    // socket writes to reach the consumer. Time outside the chunk is not counted.
    await new Promise((r) => setTimeout(r, 0));
  }
  return Number(nanos) / n;
}

/** Smallest non-zero tick the platform clock can report. */
function clockGranularity(samples) {
  let min = Infinity;
  for (let i = 0; i < samples; i++) {
    const a = process.hrtime.bigint();
    let b = process.hrtime.bigint();
    while (b === a) b = process.hrtime.bigint();
    const d = Number(b - a);
    if (d > 0 && d < min) min = d;
  }
  return min;
}

/** Cost of the two hrtime calls that bracket each sample. */
function clockOverhead(samples) {
  const s = new Float64Array(samples);
  for (let i = 0; i < samples; i++) {
    const a = process.hrtime.bigint();
    const b = process.hrtime.bigint();
    s[i] = Number(b - a);
  }
  s.sort();
  return s[Math.floor(samples * 0.5)];
}

async function percentiles(fn, n, overhead, chunk = 5000) {
  for (let i = 0; i < WARMUP; i++) fn(i);
  const s = new Float64Array(n);
  for (let i = 0; i < n; i++) {
    const t0 = process.hrtime.bigint();
    fn(i);
    const t1 = process.hrtime.bigint();
    s[i] = Number(t1 - t0) - overhead;
    if (i % chunk === chunk - 1) await new Promise((r) => setTimeout(r, 0));
  }
  s.sort();
  const at = (q) => Math.max(0, s[Math.min(n - 1, Math.floor(n * q))]);
  return { p50: at(0.5), p99: at(0.99), p999: at(0.999), max: s[n - 1] };
}

function fmt(v) {
  return v.toFixed(1).padStart(8);
}

async function scenario(name, endpoint, ready, makeCall) {
  const client = init({
    service: "bench",
    endpoint,
    onWarn: () => {},
    flushOnExit: false,
  });
  if (ready) await ready(client);

  const call = makeCall
    ? makeCall(client)
    : (i) => client.log.info("user {userId} paid {amountCents}", { userId: i, amountCents: i * 3 });

  const before = process.memoryUsage().heapUsed;
  const mean = await bulkInterleaved(call, N);
  const heapPerCall = (process.memoryUsage().heapUsed - before) / N;

  const overhead = clockOverhead(20_000);
  const pct = await percentiles(call, Math.min(N, 500_000), overhead);
  await client.flush();
  const stats = client.stats();
  await client.shutdown();

  console.log(
    `${name.padEnd(16)} ${fmt(mean)} ${fmt(pct.p50)} ${fmt(pct.p99)} ${fmt(pct.p999)} ${fmt(pct.max)}  ` +
      `${(1000 / mean).toFixed(1)} M/s`,
  );
  return { name, mean, ...pct, heapPerCall, stats };
}

let CLOCK_PAIR_NS = 0;

async function main() {
  console.log(`node ${process.version} on ${os.platform()}/${os.arch()} — ${os.cpus()[0].model}`);
  console.log(`${N.toLocaleString()} calls per scenario, clock pair overhead subtracted from percentiles\n`);
  console.log(`${"scenario".padEnd(16)} ${"mean".padStart(8)} ${"p50".padStart(8)} ${"p99".padStart(8)} ${"p99.9".padStart(8)} ${"max".padStart(8)}  throughput`);
  console.log("-".repeat(78));

  CLOCK_PAIR_NS = clockOverhead(20_000);
  const granularity = clockGranularity(2_000);
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "lp-bench-"));
  const sinkPath = path.join(dir, "sink.sock");

  // The consumer runs in a child process. An in-process server would share this
  // thread with the benchmark loop and would measure Node's scheduler, not the SDK.
  const consumer = spawn(
    process.execPath,
    [
      "-e",
      [
        'const net = require("node:net");',
        "let n = 0;",
        'const s = net.createServer((c) => { c.on("data", (b) => { n += b.length; }); c.on("error", () => {}); });',
        's.listen(process.argv[1], () => process.stdout.write("up"));',
        'process.on("SIGTERM", () => { process.stdout.write("|" + n); process.exit(0); });',
      ].join("\n"),
      sinkPath,
    ],
    { stdio: ["ignore", "pipe", "inherit"] },
  );
  let consumerOut = "";
  consumer.stdout.on("data", (b) => {
    consumerOut += b.toString();
  });
  await new Promise((resolve, reject) => {
    consumer.stdout.once("data", resolve);
    consumer.once("exit", () => reject(new Error("the bench consumer died")));
  });

  const absent = await scenario("agent absent", `unix:${path.join(dir, "absent.sock")}`);
  const sink = await scenario("mock consumer", `unix:${sinkPath}`, async (client) => {
    for (let i = 0; i < 200 && !client.stats().connected; i++) {
      await new Promise((r) => setTimeout(r, 5));
    }
    if (!client.stats().connected) throw new Error("bench consumer never connected");
  });

  // Bound context vs. passing the same fields per call: a child costs one
  // memcpy per record; passing fields each time costs Object.keys plus encodes.
  const T = "user {userId} paid {amountCents}";
  const absentPath = `unix:${path.join(dir, "absent.sock")}`;
  const ctx = { requestId: "r-8f3c1b2a", tenant: "acme" };
  const child = await scenario("child logger", absentPath, null, (c) => {
    const log = c.log.child(ctx);
    return (i) => log.info(T, { userId: i, amountCents: i * 3 });
  });
  const perCall = await scenario("same as attrs", absentPath, null, (c) => (i) =>
    c.log.info(T, { userId: i, amountCents: i * 3 }, ctx));
  const filtered = await scenario("below the level", absentPath, null, (c) => {
    c.setLevel("warn");
    return (i) => c.log.debug(T, { userId: i, amountCents: i * 3 });
  });

  consumer.kill("SIGTERM");
  await new Promise((resolve) => consumer.once("exit", resolve));
  const received = Number(consumerOut.slice(consumerOut.indexOf("|") + 1)) || 0;
  fs.rmSync(dir, { recursive: true, force: true });

  // Reference points for reading the numbers above.
  let sink2 = 0;
  const clockOnly = bulk(() => {
    sink2 += performance.now();
  }, N);
  const jsonRef = bulk((i) => {
    sink2 += JSON.stringify({ userId: i, amountCents: i * 3 }).length;
  }, Math.min(N, 200_000));
  const templateRef = bulk((i) => {
    sink2 += `user ${i} paid ${i * 3}`.length;
  }, N);
  console.log("-".repeat(78));
  console.log(`${"performance.now()".padEnd(16)} ${fmt(clockOnly)}  (the timestamp every record needs)`);
  console.log(`${"hrtime pair".padEnd(16)} ${fmt(CLOCK_PAIR_NS)}  (subtracted from every percentile sample)`);
  console.log(`${"clock tick".padEnd(16)} ${fmt(granularity)}  (percentiles quantise to multiples of this)`);
  console.log(`${"template string".padEnd(16)} ${fmt(templateRef)}  (formatting the same message eagerly)`);
  console.log(`${"JSON.stringify".padEnd(16)} ${fmt(jsonRef)}  (what a JSON logger pays before any I/O)`);

  console.log(
    `\nheap growth: ${absent.heapPerCall.toFixed(2)} B/call (agent absent), ` +
      `${sink.heapPerCall.toFixed(2)} B/call (mock consumer), ` +
      `${child.heapPerCall.toFixed(2)} B/call (child logger)`,
  );
  console.log(
    `bound context: ${child.mean.toFixed(1)} ns as a child vs ` +
      `${perCall.mean.toFixed(1)} ns passing the same two fields per call ` +
      `(${(perCall.mean / child.mean).toFixed(2)}x); a record below the level is ` +
      `${filtered.mean.toFixed(1)} ns, ${filtered.stats.filteredRecords.toLocaleString()} filtered`,
  );
  console.log(
    `agent absent: ${absent.stats.bufferedRecords.toLocaleString()} buffered, ` +
      `${absent.stats.droppedRecords.toLocaleString()} dropped (bounded 8 MiB buffer, drop oldest)`,
  );
  console.log(
    `mock consumer: ${sink.stats.sentRecords.toLocaleString()} records in ` +
      `${sink.stats.sentBatches.toLocaleString()} batches, ${(received / 1e6).toFixed(1)} MB over the socket, ` +
      `${sink.stats.droppedRecords.toLocaleString()} dropped`,
  );
  if (Number.isNaN(sink2)) console.log("unreachable, keeps the reference loops alive");
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
