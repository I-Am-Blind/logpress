/**
 * A mock logpress agent for the test suite.
 *
 * An independent implementation of docs/WIRE.md: it does its own framing
 * and payload decoding, not the SDK's, so a bug symmetric in the SDK's
 * encoder and decoder cannot hide from these tests.
 */
import net from "node:net";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

export const T = {
  HELLO: 0x01,
  TEMPLATE_REG: 0x02,
  KEY_REG: 0x03,
  LOG_BATCH: 0x04,
  PING: 0x10,
  ACK: 0x81,
  CONTROL: 0x82,
  PONG: 0x90,
};

export const TAG = { NULL: 0, INT: 1, DOUBLE: 2, BOOL: 3, STR: 4, BYTES: 5 };

/** Cursor over a frame payload implementing the WIRE.md primitives. */
export class Reader {
  constructor(buf) {
    this.buf = buf;
    this.pos = 0;
  }
  u8() {
    return this.buf[this.pos++];
  }
  /** Fixed-width slice, for the trace and span ids, which carry no length. */
  raw(n) {
    const v = this.buf.subarray(this.pos, this.pos + n);
    this.pos += n;
    return v;
  }
  u64() {
    const v = this.buf.readBigUInt64LE(this.pos);
    this.pos += 8;
    return v;
  }
  f64() {
    const v = this.buf.readDoubleLE(this.pos);
    this.pos += 8;
    return v;
  }
  /** Exact in BigInt; the caller narrows to a Number when it is safe to. */
  uvarintBig() {
    let shift = 0n;
    let result = 0n;
    for (let i = 0; i < 10; i++) {
      const b = this.buf[this.pos++];
      result |= BigInt(b & 0x7f) << shift;
      if ((b & 0x80) === 0) return result;
      shift += 7n;
    }
    throw new Error("uvarint longer than 10 bytes");
  }
  uvarint() {
    const v = this.uvarintBig();
    return v <= 9007199254740991n ? Number(v) : v;
  }
  svarint() {
    const u = this.uvarintBig();
    const s = (u >> 1n) ^ -(u & 1n);
    return s <= 9007199254740991n && s >= -9007199254740991n ? Number(s) : s;
  }
  str() {
    const n = this.uvarint();
    const s = this.buf.toString("utf8", this.pos, this.pos + n);
    this.pos += n;
    return s;
  }
  bytes() {
    const n = this.uvarint();
    const b = Buffer.from(this.buf.subarray(this.pos, this.pos + n));
    this.pos += n;
    return b;
  }
  /** Tagged value -> { tag, value }. */
  value() {
    const tag = this.u8();
    switch (tag) {
      case TAG.NULL:
        return { tag, value: null };
      case TAG.INT:
        return { tag, value: this.svarint() };
      case TAG.DOUBLE:
        return { tag, value: this.f64() };
      case TAG.BOOL:
        return { tag, value: this.u8() === 1 };
      case TAG.STR:
        return { tag, value: this.str() };
      case TAG.BYTES:
        return { tag, value: this.bytes() };
      default:
        throw new Error(`unknown value tag ${tag}`);
    }
  }
  get done() {
    return this.pos >= this.buf.length;
  }
}

/** One client connection's decoded state. */
class Conn {
  constructor(socket, agent) {
    this.socket = socket;
    this.agent = agent;
    this.buf = Buffer.alloc(0);
    this.hello = null;
    this.templates = new Map(); // site_id -> { template, params }
    this.keys = new Map(); // key_id -> name
    this.batches = [];
    this.records = [];
    this.frameTypes = [];
    this.errors = [];
    this.closed = false;
  }

  onData(chunk) {
    this.buf = this.buf.length === 0 ? chunk : Buffer.concat([this.buf, chunk]);
    for (;;) {
      if (this.buf.length < 4) return;
      const len = this.buf.readUInt32LE(0);
      if (len < 2 || len > 16 * 1024 * 1024) {
        this.errors.push(`bad frame length ${len}`);
        this.socket.destroy();
        return;
      }
      if (this.buf.length < 4 + len) return;
      const flags = this.buf[4];
      const type = this.buf[5];
      const payload = this.buf.subarray(6, 4 + len);
      this.buf = this.buf.subarray(4 + len);
      if ((flags & 0xfe) !== 0) this.errors.push(`reserved flag bits set: ${flags}`);
      if ((flags & 1) !== 0) this.errors.push("client sent a frame with the agent->client direction bit");
      try {
        this.onFrame(type, payload);
      } catch (err) {
        this.errors.push(`decode ${type}: ${err.message}`);
      }
    }
  }

  onFrame(type, payload) {
    this.frameTypes.push(type);
    if (this.frameTypes.length === 1 && type !== T.HELLO) {
      this.errors.push(`first frame was 0x${type.toString(16)}, not HELLO`);
    }
    const r = new Reader(payload);
    switch (type) {
      case T.HELLO: {
        if (this.hello) this.errors.push("HELLO sent twice on one connection");
        const version = r.uvarint();
        const service = r.str();
        const instanceId = r.str();
        const pid = r.uvarint();
        const startUnixNanos = r.u64();
        this.hello = { version, service, instanceId, pid, startUnixNanos };
        if (version !== 3) this.errors.push(`unsupported protocol version ${version}`);
        if (!r.done) this.errors.push("trailing bytes in HELLO");
        break;
      }
      case T.TEMPLATE_REG: {
        const siteId = r.uvarint();
        const template = r.str();
        const n = r.uvarint();
        const params = [];
        for (let i = 0; i < n; i++) params.push(r.str());
        const prev = this.templates.get(siteId);
        if (prev && prev.template !== template) {
          this.errors.push(`site ${siteId} re-registered with different text`);
        }
        if (siteId !== this.templates.size && !prev) {
          this.errors.push(`site ids are not dense: got ${siteId} with ${this.templates.size} known`);
        }
        this.templates.set(siteId, { template, params });
        if (!r.done) this.errors.push("trailing bytes in TEMPLATE_REG");
        break;
      }
      case T.KEY_REG: {
        const keyId = r.uvarint();
        const name = r.str();
        if (keyId !== this.keys.size && !this.keys.has(keyId)) {
          this.errors.push(`key ids are not dense: got ${keyId} with ${this.keys.size} known`);
        }
        this.keys.set(keyId, name);
        if (!r.done) this.errors.push("trailing bytes in KEY_REG");
        break;
      }
      case T.LOG_BATCH: {
        const batchSeq = r.u64();
        const baseUnixNanos = r.u64();
        const n = r.uvarint();
        const expected = BigInt(this.batches.length + 1);
        if (batchSeq !== expected) {
          this.errors.push(`batch_seq ${batchSeq} is not monotonic from 1 (expected ${expected})`);
        }
        let ts = baseUnixNanos;
        const records = [];
        for (let i = 0; i < n; i++) {
          const delta = r.svarint();
          ts = ts + BigInt(delta);
          const severity = r.u8();
          const siteId = r.uvarint();
          const idFlags = r.u8();
          if (idFlags & 0xfc) this.errors.push(`reserved id flag bits set: ${idFlags}`);
          const traceId = idFlags & 1 ? r.raw(16) : null;
          const spanId = idFlags & 2 ? r.raw(8) : null;
          const nArgs = r.uvarint();
          const site = this.templates.get(siteId);
          if (!site) {
            this.errors.push(`LOG_BATCH used site ${siteId} before TEMPLATE_REG`);
          } else if (site.params.length !== nArgs) {
            this.errors.push(`site ${siteId}: n_args ${nArgs} != n_params ${site.params.length}`);
          }
          const args = [];
          for (let a = 0; a < nArgs; a++) args.push(r.value());
          const nAttrs = r.uvarint();
          const attrs = [];
          for (let a = 0; a < nAttrs; a++) {
            const keyId = r.uvarint();
            if (!this.keys.has(keyId)) this.errors.push(`attr used key ${keyId} before KEY_REG`);
            attrs.push({ keyId, key: this.keys.get(keyId), ...r.value() });
          }
          if (severity < 1 || severity > 24) this.errors.push(`severity ${severity} out of range`);
          const rec = {
            batchSeq,
            unixNanos: ts,
            tsDelta: delta,
            severity,
            siteId,
            template: site ? site.template : null,
            params: site ? site.params : null,
            traceId,
            spanId,
            args,
            attrs,
          };
          records.push(rec);
          this.records.push(rec);
        }
        if (!r.done) this.errors.push("trailing bytes in LOG_BATCH");
        this.batches.push({ batchSeq, baseUnixNanos, count: n, records });
        if (this.agent.autoAck) this.ack(batchSeq);
        break;
      }
      case T.PING:
        this.send(T.PONG, Buffer.alloc(0));
        break;
      default:
        this.errors.push(`unknown client frame type 0x${type.toString(16)}`);
    }
  }

  send(type, payload) {
    if (this.closed) return;
    const frame = Buffer.allocUnsafe(6 + payload.length);
    frame.writeUInt32LE(payload.length + 2, 0);
    frame[4] = 1; // agent -> client
    frame[5] = type;
    payload.copy(frame, 6);
    this.socket.write(frame);
  }

  ack(batchSeq) {
    const p = Buffer.allocUnsafe(8);
    p.writeBigUInt64LE(BigInt(batchSeq));
    this.send(T.ACK, p);
  }

  /** Records grouped as { template, severity, args: [values], attrs: {name: value} }. */
  get simpleRecords() {
    return this.records.map((r) => ({
      template: r.template,
      severity: r.severity,
      args: r.args.map((a) => a.value),
      tags: r.args.map((a) => a.tag),
      attrs: Object.fromEntries(r.attrs.map((a) => [a.key, a.value])),
      unixNanos: r.unixNanos,
    }));
  }
}

export class MockAgent {
  constructor(server, socketPath, dir) {
    this.server = server;
    this.socketPath = socketPath;
    this.dir = dir;
    this.connections = [];
    this.autoAck = true;
  }

  static async start(opts = {}) {
    const dir = opts.socketPath ? null : fs.mkdtempSync(path.join(os.tmpdir(), "lp-"));
    const socketPath = opts.socketPath ?? path.join(dir, "a.sock");
    const agent = new MockAgent(null, socketPath, dir);
    const server = net.createServer((socket) => {
      const conn = new Conn(socket, agent);
      agent.connections.push(conn);
      socket.on("data", (chunk) => conn.onData(chunk));
      socket.on("error", () => {});
      socket.on("close", () => {
        conn.closed = true;
      });
      if (opts.onConnection) opts.onConnection(conn);
    });
    agent.server = server;
    agent.tcp = opts.tcp === true;
    server.on("error", () => {});
    if (agent.tcp) {
      await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
      agent.port = server.address().port;
    } else {
      await new Promise((resolve) => server.listen(socketPath, resolve));
    }
    server.unref();
    return agent;
  }

  get endpoint() {
    return this.tcp ? `tcp:127.0.0.1:${this.port}` : `unix:${this.socketPath}`;
  }

  /** Latest live connection. */
  get conn() {
    return this.connections[this.connections.length - 1];
  }

  get allErrors() {
    return this.connections.flatMap((c) => c.errors);
  }

  get allRecords() {
    return this.connections.flatMap((c) => c.simpleRecords);
  }

  /** Kill every open connection without closing the listener. */
  dropConnections() {
    for (const c of this.connections) {
      if (!c.closed) c.socket.destroy();
    }
  }

  async stop() {
    this.dropConnections();
    await new Promise((resolve) => this.server.close(resolve));
    try {
      if (this.dir) fs.rmSync(this.dir, { recursive: true, force: true });
      else fs.rmSync(this.socketPath, { force: true });
    } catch {
      /* ignore */
    }
  }
}

/** Poll `fn` until it returns truthy, or fail after `timeoutMs`. */
export async function waitFor(fn, message = "condition", timeoutMs = 5000) {
  const deadline = Date.now() + timeoutMs;
  for (;;) {
    const v = await fn();
    if (v) return v;
    if (Date.now() > deadline) throw new Error(`timed out waiting for ${message}`);
    await new Promise((r) => setTimeout(r, 5));
  }
}

/** A path in a fresh temp dir that nothing is listening on. */
export function deadSocketPath() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "lp-dead-"));
  return path.join(dir, "absent.sock");
}
