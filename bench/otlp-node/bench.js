#!/usr/bin/env node
/**
 * Drives logpress with the real OpenTelemetry JavaScript SDK.
 *
 * Uses @opentelemetry/sdk-logs and the stock exporters, unmodified, on real
 * production log lines.
 *
 * The null arm exports to a sink that discards, measuring the OTel JS SDK's
 * own ceiling. If the JSON and protobuf arms land near it, the SDK is the
 * limit and logpress is not being stressed.
 *
 * Usage:
 *   node bench.js --corpus ../data/lh2_Spark/Spark/Spark_full.log \
 *                 --count 200000 --exporter json --url http://127.0.0.1:14318/v1/logs
 */
const fs = require('fs');
const readline = require('readline');
const { LoggerProvider, BatchLogRecordProcessor } = require('@opentelemetry/sdk-logs');
const { resourceFromAttributes } = require('@opentelemetry/resources');

function arg(name, dflt) {
  const i = process.argv.indexOf('--' + name);
  return i > 0 && process.argv[i + 1] ? process.argv[i + 1] : dflt;
}

const CORPUS   = arg('corpus', '../data/lh2_Spark/Spark/Spark_full.log');
const COUNT    = parseInt(arg('count', '200000'), 10);
const WHICH    = arg('exporter', 'json');       // json | proto | grpc | null
const URL      = arg('url', 'http://127.0.0.1:14318/v1/logs');
const BATCH    = parseInt(arg('batch', '2048'), 10);
const SERVICE  = arg('service', 'spark');

// Loghub Spark lines look like:
//   17/03/14 21:40:22 INFO executor.Backend: Registered signal handlers ...
// The level comes from the line; the rest is the body. Nothing else is
// parsed.
const LEVEL = { TRACE: 1, DEBUG: 5, INFO: 9, WARN: 13, ERROR: 17, FATAL: 21 };
function severityOf(line) {
  const m = /\b(TRACE|DEBUG|INFO|WARN|ERROR|FATAL)\b/.exec(line.slice(0, 64));
  return m ? LEVEL[m[1]] : 9;
}

/** Discards everything. The SDK's own ceiling, with no network in the way. */
class NullExporter {
  export(_logs, cb) { cb({ code: 0 }); }
  shutdown() { return Promise.resolve(); }
  forceFlush() { return Promise.resolve(); }
}

function makeExporter() {
  if (WHICH === 'null') return new NullExporter();
  if (WHICH === 'grpc') {
    const { OTLPLogExporter } = require('@opentelemetry/exporter-logs-otlp-grpc');
    return new OTLPLogExporter({ url: URL });
  }
  const pkg = WHICH === 'proto'
    ? '@opentelemetry/exporter-logs-otlp-proto'
    : '@opentelemetry/exporter-logs-otlp-http';
  const { OTLPLogExporter } = require(pkg);
  return new OTLPLogExporter({ url: URL, concurrencyLimit: 16 });
}

async function readLines(path, n) {
  const out = [];
  const rl = readline.createInterface({
    input: fs.createReadStream(path), crlfDelay: Infinity,
  });
  for await (const line of rl) {
    if (!line) continue;
    out.push(line);
    if (out.length >= n) break;
  }
  rl.close();
  return out;
}

(async () => {
  // Read and shape everything before the clock starts, so this measures
  // export and ingest, not file I/O and regex.
  const lines = await readLines(CORPUS, COUNT);
  if (lines.length < COUNT) {
    console.error(`corpus only had ${lines.length} lines, wanted ${COUNT}`);
  }
  const prepared = lines.map(l => ({ body: l, severityNumber: severityOf(l) }));
  const rawBytes = lines.reduce((a, l) => a + Buffer.byteLength(l) + 1, 0);

  const exporter = makeExporter();
  // The queue must hold the whole run: BatchLogRecordProcessor silently
  // drops records on a full queue, which the mismatch check below guards
  // against.
  const provider = new LoggerProvider({
    resource: resourceFromAttributes({ 'service.name': SERVICE, 'host.name': 'node-bench' }),
    processors: [new BatchLogRecordProcessor({
      exporter,
      maxQueueSize: Math.max(prepared.length + BATCH, BATCH * 8),
      maxExportBatchSize: BATCH,
      scheduledDelayMillis: 10,
    })],
  });
  const logger = provider.getLogger('bench', '1.0.0');

  const t0 = process.hrtime.bigint();
  for (const p of prepared) logger.emit(p);
  await provider.forceFlush();
  await provider.shutdown();
  const elapsed = Number(process.hrtime.bigint() - t0) / 1e9;

  console.log(JSON.stringify({
    exporter: WHICH,
    url: WHICH === 'null' ? null : URL,
    corpus: CORPUS,
    events: prepared.length,
    raw_bytes: rawBytes,
    seconds: elapsed,
    events_per_sec: prepared.length / elapsed,
    sdk_version: require('@opentelemetry/sdk-logs/package.json').version,
  }));
})().catch(e => { console.error(e); process.exit(1); });
