/**
 * A minimal OTLP/HTTP collector that decodes what it is sent.
 *
 * It exists for the same reason `sdk/node/testkit/mock-agent.mjs` exists: a
 * test that asserts on bytes an independent implementation read is worth more
 * than one that asserts the encoder agrees with itself. Nothing here imports
 * the OpenTelemetry packages, so a change in how they serialise shows up as
 * a failing decode, not as a test that quietly keeps passing.
 *
 * It answers `/v1/logs` and `/v1/traces`, both with the empty
 * `ExportLogsServiceResponse` a real collector returns on full success.
 */
import { spawn } from "node:child_process";
import http from "node:http";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { gunzipSync } from "node:zlib";

const VARINT = 0;
const FIXED64 = 1;
const LEN = 2;
const FIXED32 = 5;

/**
 * Split a protobuf message into `field number -> [value, ...]`.
 *
 * Values are `bigint` for varints, `Buffer` for length-delimited and fixed
 * fields. Repeated fields keep every occurrence, so `attributes` stays
 * readable.
 */
function readMessage(buf) {
  const fields = new Map();
  let p = 0;
  while (p < buf.length) {
    const [key, afterKey] = readVarint(buf, p);
    p = afterKey;
    const field = Number(key >> 3n);
    const wire = Number(key & 7n);
    let value;
    if (wire === VARINT) {
      [value, p] = readVarint(buf, p);
    } else if (wire === LEN) {
      const [len, afterLen] = readVarint(buf, p);
      const end = afterLen + Number(len);
      value = buf.subarray(afterLen, end);
      p = end;
    } else if (wire === FIXED64) {
      value = buf.subarray(p, p + 8);
      p += 8;
    } else if (wire === FIXED32) {
      value = buf.subarray(p, p + 4);
      p += 4;
    } else {
      throw new Error(`unsupported protobuf wire type ${wire} for field ${field}`);
    }
    const existing = fields.get(field);
    if (existing === undefined) fields.set(field, [value]);
    else existing.push(value);
  }
  return fields;
}

function readVarint(buf, p) {
  let result = 0n;
  let shift = 0n;
  for (;;) {
    const byte = buf[p++];
    if (byte === undefined) throw new Error("truncated varint");
    result |= BigInt(byte & 0x7f) << shift;
    if ((byte & 0x80) === 0) return [result, p];
    shift += 7n;
  }
}

const one = (fields, field) => fields.get(field)?.[0];
const many = (fields, field) => fields.get(field) ?? [];
const str = (buf) => (buf === undefined ? undefined : buf.toString("utf8"));
const num = (v) => (v === undefined ? undefined : Number(v));

/** Zig-zag free: OTLP uses plain int64 for `int_value`, so sign comes from the varint. */
function asInt64(v) {
  const signed = BigInt.asIntN(64, v);
  return Number(signed);
}

function decodeAnyValue(buf) {
  if (buf === undefined) return undefined;
  const f = readMessage(buf);
  if (f.has(1)) return str(one(f, 1));
  if (f.has(2)) return one(f, 2) !== 0n;
  if (f.has(3)) return asInt64(one(f, 3));
  if (f.has(4)) return one(f, 4).readDoubleLE(0);
  if (f.has(5)) return many(readMessage(one(f, 5)), 1).map(decodeAnyValue);
  if (f.has(6)) return Object.fromEntries(many(readMessage(one(f, 6)), 1).map(decodeKeyValueEntry));
  if (f.has(7)) return one(f, 7);
  return null;
}

function decodeKeyValueEntry(buf) {
  const f = readMessage(buf);
  return [str(one(f, 1)) ?? "", decodeAnyValue(one(f, 2))];
}

function decodeAttributes(bufs) {
  return Object.fromEntries(bufs.map(decodeKeyValueEntry));
}

function decodeScope(buf) {
  if (buf === undefined) return {};
  const f = readMessage(buf);
  return { name: str(one(f, 1)), version: str(one(f, 2)) };
}

const hex = (buf) => (buf === undefined || buf.length === 0 ? null : buf.toString("hex"));
const fixed64 = (buf) => (buf === undefined ? 0n : buf.readBigUInt64LE(0));

function decodeLogRecord(buf, resource, scope) {
  const f = readMessage(buf);
  return {
    timeUnixNano: fixed64(one(f, 1)),
    observedTimeUnixNano: fixed64(one(f, 11)),
    severityNumber: num(one(f, 2)) ?? 0,
    severityText: str(one(f, 3)) ?? "",
    body: decodeAnyValue(one(f, 5)),
    attributes: decodeAttributes(many(f, 6)),
    traceId: hex(one(f, 9)),
    spanId: hex(one(f, 10)),
    resource,
    scope,
  };
}

function decodeSpan(buf, resource, scope) {
  const f = readMessage(buf);
  return {
    traceId: hex(one(f, 1)),
    spanId: hex(one(f, 2)),
    parentSpanId: hex(one(f, 4)),
    name: str(one(f, 5)) ?? "",
    kind: num(one(f, 6)) ?? 0,
    startTimeUnixNano: fixed64(one(f, 7)),
    endTimeUnixNano: fixed64(one(f, 8)),
    attributes: decodeAttributes(many(f, 9)),
    resource,
    scope,
  };
}

/**
 * `ExportLogsServiceRequest` and `ExportTraceServiceRequest` have the same
 * three-level shape, so one walk reads both: resource, then scope, then the
 * records or spans underneath.
 */
function decodeExport(body, { scopeField, recordField, decodeLeaf }) {
  const out = [];
  for (const resourceBuf of many(readMessage(body), 1)) {
    const resourceFields = readMessage(resourceBuf);
    const resource = decodeAttributes(many(readMessage(one(resourceFields, 1) ?? Buffer.alloc(0)), 1));
    for (const scopeBuf of many(resourceFields, scopeField)) {
      const scopeFields = readMessage(scopeBuf);
      const scope = decodeScope(one(scopeFields, 1));
      for (const leaf of many(scopeFields, recordField)) {
        out.push(decodeLeaf(leaf, resource, scope));
      }
    }
  }
  return out;
}

export class OtlpCollector {
  constructor() {
    this.logs = [];
    this.spans = [];
    this.requests = { logs: 0, traces: 0 };
    this.errors = [];
    /** Set to a status code to make the collector reject everything it is sent. */
    this.failWith = null;
    this.server = null;
    this.url = null;
  }

  static async start() {
    const collector = new OtlpCollector();
    collector.server = http.createServer((req, res) => collector.#handle(req, res));
    await new Promise((resolve) => collector.server.listen(0, "127.0.0.1", resolve));
    collector.url = `http://127.0.0.1:${collector.server.address().port}`;
    return collector;
  }

  async stop() {
    if (this.server === null) return;
    await new Promise((resolve) => this.server.close(resolve));
    this.server = null;
  }

  #handle(req, res) {
    const chunks = [];
    req.on("data", (c) => chunks.push(c));
    req.on("end", () => {
      if (this.failWith !== null) {
        res.writeHead(this.failWith, { "Content-Type": "application/x-protobuf" });
        res.end();
        return;
      }
      if (req.url === "/__captured") {
        res.writeHead(200, { "Content-Type": "application/json" });
        res.end(
          JSON.stringify(
            { logs: this.logs, spans: this.spans, requests: this.requests, errors: this.errors },
            (_key, value) => (typeof value === "bigint" ? value.toString() : value),
          ),
        );
        return;
      }
      try {
        let body = Buffer.concat(chunks);
        if (req.headers["content-encoding"] === "gzip") body = gunzipSync(body);
        if (req.url === "/v1/logs") {
          this.requests.logs++;
          this.logs.push(
            ...decodeExport(body, { scopeField: 2, recordField: 2, decodeLeaf: decodeLogRecord }),
          );
        } else if (req.url === "/v1/traces") {
          this.requests.traces++;
          this.spans.push(...decodeExport(body, { scopeField: 2, recordField: 2, decodeLeaf: decodeSpan }));
        } else {
          res.writeHead(404).end();
          return;
        }
      } catch (error) {
        // A decode failure is a real finding, not a reason to fail the request:
        // the test asserts on `errors` and gets to say what it means.
        this.errors.push(String(error));
      }
      res.writeHead(200, { "Content-Type": "application/x-protobuf" });
      res.end();
    });
  }
}

/**
 * The same collector, in a child process.
 *
 * Auto-instrumentation traces the HTTP server it is running in, so a
 * collector sharing a process with the application under test would have
 * its own `POST /v1/logs` traced, exported, traced again. A real collector
 * is always another process, so these tests use one too, instead of
 * special-casing the instrumentation to paper over the difference.
 */
export class CollectorProcess {
  constructor(child, url) {
    this.child = child;
    this.url = url;
  }

  static async start() {
    const here = dirname(fileURLToPath(import.meta.url));
    const child = spawn(process.execPath, [join(here, "otlp-collector.mjs")], {
      stdio: ["ignore", "pipe", "inherit"],
    });
    const url = await new Promise((resolve, reject) => {
      let out = "";
      child.stdout.on("data", (b) => {
        out += b.toString();
        const line = out.indexOf("\n");
        if (line >= 0) resolve(JSON.parse(out.slice(0, line)).url);
      });
      child.once("error", reject);
      child.once("exit", (code) => reject(new Error(`collector exited with ${code} before listening`)));
    });
    return new CollectorProcess(child, url);
  }

  /**
   * Everything the collector has decoded so far.
   *
   * Uses `http.get`, not `fetch`: fetch goes through undici, which the
   * auto-instrumentation traces, and this call would then add a span to the
   * very set the caller is about to count. `http` requests to this host and
   * port are already excluded as the exporter's own endpoint.
   */
  captured() {
    return new Promise((resolve, reject) => {
      http
        .get(`${this.url}/__captured`, (response) => {
          let body = "";
          response.setEncoding("utf8");
          response.on("data", (chunk) => (body += chunk));
          response.on("end", () => resolve(JSON.parse(body)));
        })
        .on("error", reject);
    });
  }

  async stop() {
    this.child.kill("SIGKILL");
    await new Promise((resolve) => this.child.once("exit", resolve));
  }
}

// Run as a script: start a collector and announce its URL on stdout.
if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const collector = await OtlpCollector.start();
  process.stdout.write(JSON.stringify({ url: collector.url }) + "\n");
}

/** Poll until `fn` returns something truthy, or fail with `message`. */
export async function waitFor(fn, message, timeoutMs = 10_000) {
  const deadline = Date.now() + timeoutMs;
  for (;;) {
    const value = await fn();
    if (value) return value;
    if (Date.now() > deadline) throw new Error(`timed out waiting for ${message}`);
    await new Promise((resolve) => setTimeout(resolve, 5));
  }
}
