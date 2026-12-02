import { randomUUID } from "node:crypto";
import { resolveEndpoint, type Endpoint } from "./endpoint.ts";
import { helloFrame, keyRegFrame, parseTemplate, templateRegFrame } from "./frames.ts";
import { RecordRing } from "./ring.ts";
import type { Attrs, LogArgs } from "./template.ts";
import { Transport } from "./transport.ts";
import {
  FRAME_HEADER_LEN,
  FRAME_LOG_BATCH,
  MAX_VALUE_BYTES,
  SEV_DEBUG,
  SEV_ERROR,
  SEV_FATAL,
  SEV_INFO,
  SEV_TRACE,
  SEV_WARN,
  writeSvarint,
  writeUvarint,
  writeValue,
  uvarintLen,
} from "./wire.ts";

/** Most placeholders one call site may have; extras are ignored. */
export const MAX_PARAMS = 128;
/** Most attributes one record may carry; extras are ignored. */
export const MAX_ATTRS = 128;

/**
 * OTel semantic conventions an `Error` is expanded into. All four keys are
 * registered together on first use, so `writeAttrs` checks one budget entry
 * instead of four.
 */
const EXC_TYPE = "exception.type";
const EXC_MESSAGE = "exception.message";
const EXC_STACKTRACE = "exception.stacktrace";
const EXC_CAUSE = "exception.cause";
const N_EXC_KEYS = 4;

/**
 * Room reserved in every record's attribute budget for the exception keys, so
 * that binding a great many fields to a child logger can never be the reason a
 * stack trace is dropped.
 */
const MAX_BOUND_ATTRS = MAX_ATTRS - N_EXC_KEYS;

/** Lowest and highest OTel severity numbers; `off` sits one past the top. */
const SEV_MIN = 1;
const SEV_MAX = 24;
export const LEVEL_OFF = 25;

export type LevelName = "trace" | "debug" | "info" | "warn" | "error" | "fatal" | "off";

// A Map, not an object literal: `setLevel("constructor")` must look up
// nothing, not Object.prototype.constructor.
const LEVEL_NAMES = new Map<string, number>([
  ["trace", SEV_TRACE],
  ["debug", SEV_DEBUG],
  ["info", SEV_INFO],
  ["warn", SEV_WARN],
  ["warning", SEV_WARN],
  ["error", SEV_ERROR],
  ["fatal", SEV_FATAL],
  ["off", LEVEL_OFF],
  ["silent", LEVEL_OFF],
  ["all", SEV_MIN],
]);

/**
 * A level is a severity number or one of the usual names. Anything else
 * keeps the current threshold instead of throwing: a typo in
 * `LOGPRESS_LEVEL` must not take the host application down, or silently
 * mute it either.
 */
function resolveLevel(v: unknown, dflt: number): number {
  if (typeof v === "number" && Number.isFinite(v)) {
    const n = Math.floor(v);
    return n < SEV_MIN ? SEV_MIN : n > LEVEL_OFF ? LEVEL_OFF : n;
  }
  if (typeof v === "string") {
    const k = v.trim().toLowerCase();
    const named = LEVEL_NAMES.get(k);
    if (named !== undefined) return named;
    if (k.length > 0) {
      const n = Number(k);
      if (Number.isFinite(n)) return resolveLevel(n, dflt);
    }
  }
  return dflt;
}
/**
 * Call sites are identified by template identity, so an application that builds
 * its template strings per call would grow the site map without bound. These
 * caps turn that mistake into counted drops instead of a memory leak.
 */
export const MAX_SITES = 65_536;
export const MAX_KEYS = 8_192;

export interface InitOptions {
  /** Service name. Picks the default socket path and goes into HELLO. */
  service: string;
  /** `unix:/path/to.sock` or `tcp:host:port`. Overrides `LOGPRESS_ENDPOINT`. */
  endpoint?: string;
  /** Stable for the process lifetime; defaults to a random UUID. */
  instanceId?: string;
  /** Bounded in-memory buffer. Default 8 MiB. */
  maxBufferBytes?: number;
  /** Record slot count. Default: one slot per 48 buffer bytes. */
  maxBufferRecords?: number;
  /** Timer flush interval. Default 100 ms. */
  flushIntervalMs?: number;
  /** Flush early once this many buffered bytes accumulate. Default: 1/4 of the buffer. */
  flushHighWaterBytes?: number;
  /** Largest LOG_BATCH frame payload. Default 1 MiB (protocol max is 16 MiB). */
  maxBatchBytes?: number;
  /** Install beforeExit/SIGINT/SIGTERM best-effort flush hooks. Default true. */
  flushOnExit?: boolean;
  /** Connect on init. Default true. */
  autoConnect?: boolean;
  reconnectInitialMs?: number;
  reconnectMaxMs?: number;
  connectTimeoutMs?: number;
  /** Stop writing when Node has this much queued on the socket. Default 4 MiB. */
  maxPendingBytes?: number;
  /** Milliseconds `flush()` and `shutdown()` wait for the socket to drain. */
  drainTimeoutMs?: number;
  /**
   * Lowest severity that is recorded, as a name or an OTel severity number.
   * Default: `LOGPRESS_LEVEL`, else `trace` (everything). Records below it cost
   * one comparison and are counted in `stats().filteredRecords`.
   */
  level?: number | LevelName;
  /** Where the SDK's (at most two) diagnostic warnings go. Default console.warn. */
  onWarn?: (message: string) => void;
}

export interface Stats {
  service: string;
  instanceId: string;
  endpoint: string;
  connected: boolean;
  connects: number;
  connectAttempts: number;
  lastError: string | null;
  sites: number;
  keys: number;
  bufferedRecords: number;
  bufferedBytes: number;
  bufferCapacityBytes: number;
  droppedRecords: number;
  oversizeRecords: number;
  encodeErrors: number;
  rejectedSites: number;
  droppedAttrSets: number;
  sentRecords: number;
  sentBatches: number;
  batchSeq: number;
  lastAckedBatchSeq: number;
  /** Current severity threshold; records below it are counted, not encoded. */
  level: number;
  /** Records discarded by the level threshold before any encoding happened. */
  filteredRecords: number;
  /** Child loggers created with `log.child(...)`. */
  childLoggers: number;
}

/**
 * A log call. `template` must be a literal: its identity is the call site.
 * A literal template checks the placeholder names against the keys of
 * `args` at compile time; a template computed at runtime degrades to
 * accepting any object, instead of failing.
 */
export interface LogFn {
  <S extends string>(template: S, ...rest: LogArgs<S>): void;
}

export interface Logger {
  trace: LogFn;
  debug: LogFn;
  info: LogFn;
  warn: LogFn;
  error: LogFn;
  fatal: LogFn;
  /** Explicit OTel severity number, 1-24. Anything else becomes INFO. */
  at<S extends string>(severity: number, template: S, ...rest: LogArgs<S>): void;
  /**
   * A logger that adds `fields` to every record it writes, as attributes.
   *
   * The values are encoded once, here, not once per call; mutating the object
   * afterwards changes nothing. Call sites and their ids are shared with the
   * parent, so ten thousand request-scoped children logging the same line
   * still register one template.
   */
  child(fields: Attrs): Logger;
  /**
   * Whether a record at this severity would be kept. Useful only to guard
   * argument construction that is itself expensive; the log call is not.
   */
  isEnabled(severity: number | LevelName): boolean;
  /** The current severity threshold. */
  readonly level: number;
}

export interface LogpressClient {
  log: Logger;
  flush(): Promise<void>;
  shutdown(): Promise<void>;
  stats(): Stats;
  /** Change the severity threshold for every logger, including existing children. */
  setLevel(level: number | LevelName): void;
}

interface Site {
  id: number;
  names: string[];
  n: number;
}

/**
 * The bound fields of a child logger, pre-encoded once at `child()` time.
 *
 * Bound fields are attributes, not template parameters: they occupy the
 * record's attribute section, in the same dense key space as any other
 * attribute key, and they do not change `n_args`, which the agent checks
 * against the site's `n_params`. Encoding them once turns a child's cost
 * into one `memcpy` per record instead of a re-encode.
 */
interface Bound {
  /** Merged fields, kept so `child()` of a child can re-merge without decoding. */
  fields: Attrs;
  /** Bound key names, in write order. */
  names: string[];
  /** One `uvarint key_id, tagged value` pair per name, for the shadowed path. */
  entries: Buffer[];
  /** Every entry concatenated: what `writeAttrs` copies when nothing is shadowed. */
  pairs: Buffer;
  /** `uvarint(n)` then `pairs`: the whole attribute section when a call adds none. */
  solo: Buffer;
  n: number;
}

const NO_NAMES: string[] = [];

const MiB = 1024 * 1024;

/** Nanoseconds since the Unix epoch at `performance.timeOrigin`, exact to a microsecond. */
const ORIGIN_UNIX_NANOS = BigInt(Math.round(performance.timeOrigin * 1000)) * 1000n;

export class Client implements LogpressClient {
  readonly log: Logger;

  private readonly service: string;
  private readonly instanceId: string;
  private readonly endpoint: Endpoint;
  private readonly transport: Transport;
  private readonly ring: RecordRing;
  private readonly scratch: Buffer;
  private readonly flushIntervalMs: number;
  private readonly highWater: number;
  private readonly highWaterRecords: number;
  private readonly maxBatchBytes: number;
  private readonly drainTimeoutMs: number;
  private readonly onWarn: (message: string) => void;
  private readonly flushOnExit: boolean;

  private readonly sites = new Map<string, Site>();
  private readonly keys = new Map<string, number>();
  private readonly regFrames: Buffer[] = [];
  private pendingRegs: Buffer[] = [];
  /** Scratch for pre-encoding a child's bound fields; never touched on the log path. */
  private readonly boundScratch = Buffer.allocUnsafe(16 + MAX_VALUE_BYTES);
  /** Key ids for EXC_TYPE, EXC_MESSAGE, EXC_STACKTRACE, EXC_CAUSE; null until an Error is logged. */
  private excKeys: number[] | null = null;

  private timer: NodeJS.Timeout | null = null;
  private flushScheduled = false;
  private closed = false;

  /** Severity floor. Read on every call, so it is a plain number, not a lookup. */
  private minSeverity: number;

  private batchSeq = 0;
  private sentRecords = 0;
  private sentBatches = 0;
  private encodeErrors = 0;
  private rejectedSites = 0;
  private droppedAttrSets = 0;
  private filteredRecords = 0;
  private childLoggers = 0;
  private lastAckedBatchSeq = 0;

  constructor(options: InitOptions) {
    const service = typeof options?.service === "string" && options.service.length > 0 ? options.service : "unknown";
    this.service = service;
    this.instanceId = options.instanceId ?? randomUUID();
    this.endpoint = resolveEndpoint(options.endpoint);

    const capBytes = clampInt(options.maxBufferBytes, 8 * MiB, 4096, 1024 * MiB);
    const maxRecords = clampInt(options.maxBufferRecords, Math.max(64, Math.floor(capBytes / 48)), 16, 8_000_000);
    this.ring = new RecordRing(capBytes, maxRecords);
    // Worst case record: severity + ids + MAX_PARAMS args + MAX_ATTRS key/value pairs.
    this.scratch = Buffer.allocUnsafe(32 + (MAX_PARAMS + 2 * MAX_ATTRS) * MAX_VALUE_BYTES);
    this.flushIntervalMs = clampInt(options.flushIntervalMs, 100, 1, 3_600_000);
    this.highWater = clampInt(options.flushHighWaterBytes, Math.max(4096, capBytes >> 2), 512, capBytes);
    // Small records hit the slot bound well before the byte bound, so flush
    // pressure is measured on both, not bytes alone.
    this.highWaterRecords = Math.max(1, maxRecords >> 2);
    this.maxBatchBytes = clampInt(options.maxBatchBytes, 1 * MiB, 4096, 15 * MiB);
    this.drainTimeoutMs = clampInt(options.drainTimeoutMs, 250, 0, 60_000);
    this.onWarn = typeof options.onWarn === "function" ? options.onWarn : (m) => console.warn(m);
    this.flushOnExit = options.flushOnExit !== false;
    // Default: everything is recorded; filtering is opt-in via `level`.
    this.minSeverity = resolveLevel(
      options.level,
      resolveLevel(process.env.LOGPRESS_LEVEL, SEV_MIN),
    );

    this.transport = new Transport({
      endpoint: this.endpoint,
      reconnectInitialMs: clampInt(options.reconnectInitialMs, 100, 1, 60_000),
      reconnectMaxMs: clampInt(options.reconnectMaxMs, 30_000, 1, 3_600_000),
      connectTimeoutMs: clampInt(options.connectTimeoutMs, 5_000, 10, 600_000),
      maxPendingBytes: clampInt(options.maxPendingBytes, 4 * MiB, 4096, 512 * MiB),
      onConnect: () => this.onConnect(),
      onDisconnect: () => this.onDisconnect(),
      onAck: (seq) => {
        const n = Number(seq);
        if (n > this.lastAckedBatchSeq) this.lastAckedBatchSeq = n;
      },
      onFirstFailure: (reason) => this.warnOnce(reason),
    });

    // Bound once so `const { log } = init(...)` and `log.info` both work.
    this.log = this.makeLogger(null);

    this.timer = setInterval(() => this.onTimer(), this.flushIntervalMs);
    if (typeof this.timer.unref === "function") this.timer.unref();
    if (this.flushOnExit) registerExitHooks(this);
    if (options.autoConnect !== false) this.transport.start();
  }

  // Loggers

  /**
   * One logger object, with `bound` captured in its closures. The root logger
   * passes `null`; children pass their pre-encoded fields. The call-site map,
   * the key space and the buffer are shared, so a child costs a few hundred
   * bytes, not another registry.
   */
  private makeLogger(bound: Bound | null): Logger {
    const self = this;
    // Two decisions happen here, not inside `emit`, because the severity is
    // a constant at the call site:
    //  - the threshold comparison, so a filtered call never reaches `emit`.
    //  - the 1-24 range clamp, which only `at()` can violate (docs/WIRE.md).
    return {
      trace: ((t, a, x) => {
        if (SEV_TRACE >= self.minSeverity) self.emit(bound, SEV_TRACE, t, a, x);
        else self.filteredRecords++;
      }) as LogFn,
      debug: ((t, a, x) => {
        if (SEV_DEBUG >= self.minSeverity) self.emit(bound, SEV_DEBUG, t, a, x);
        else self.filteredRecords++;
      }) as LogFn,
      info: ((t, a, x) => {
        if (SEV_INFO >= self.minSeverity) self.emit(bound, SEV_INFO, t, a, x);
        else self.filteredRecords++;
      }) as LogFn,
      warn: ((t, a, x) => {
        if (SEV_WARN >= self.minSeverity) self.emit(bound, SEV_WARN, t, a, x);
        else self.filteredRecords++;
      }) as LogFn,
      error: ((t, a, x) => {
        if (SEV_ERROR >= self.minSeverity) self.emit(bound, SEV_ERROR, t, a, x);
        else self.filteredRecords++;
      }) as LogFn,
      fatal: ((t, a, x) => {
        if (SEV_FATAL >= self.minSeverity) self.emit(bound, SEV_FATAL, t, a, x);
        else self.filteredRecords++;
      }) as LogFn,
      at: ((sev: number, t: string, a?: Attrs | null, x?: Attrs | null) => {
        const s =
          typeof sev === "number" && sev >= SEV_MIN && sev <= SEV_MAX ? Math.floor(sev) : SEV_INFO;
        if (s >= self.minSeverity) self.emit(bound, s, t, a, x);
        else self.filteredRecords++;
      }) as Logger["at"],
      child: (fields: Attrs) => {
        self.childLoggers++;
        return self.makeLogger(self.makeBound(bound, fields));
      },
      isEnabled: (severity: number | LevelName) =>
        resolveLevel(severity, SEV_INFO) >= self.minSeverity,
      get level(): number {
        return self.minSeverity;
      },
    };
  }

  /**
   * Merges `fields` over the parent's and encodes the result once.
   *
   * `child()` runs per request, not per record: every byte it produces is
   * copied verbatim into every record that follows. Returns the parent
   * unchanged when there is nothing to add, or when the key budget cannot
   * cover the new names; a child that loses its context still logs.
   */
  private makeBound(parent: Bound | null, fields: Attrs): Bound | null {
    try {
      if (fields === null || typeof fields !== "object") return parent;
      // Null-prototype: a field named `__proto__` on an ordinary object sets
      // the prototype instead of a key, so it would vanish from Object.keys.
      const merged: Attrs = Object.create(null) as Attrs;
      if (parent !== null) Object.assign(merged, parent.fields);
      const given = Object.keys(fields);
      if (given.length === 0) return parent;
      for (let i = 0; i < given.length; i++) {
        const name = given[i]!;
        const v = fields[name];
        if (isError(v)) {
          // A bound Error is expanded here, once, not on every record.
          merged[name] = String(v);
          merged[EXC_TYPE] = v.name;
          merged[EXC_MESSAGE] = v.message;
          merged[EXC_STACKTRACE] = v.stack;
          if (v.cause !== undefined && v.cause !== null) merged[EXC_CAUSE] = v.cause;
        } else {
          merged[name] = v;
        }
      }

      const names = Object.keys(merged);
      if (names.length > MAX_BOUND_ATTRS) names.length = MAX_BOUND_ATTRS;
      let fresh = 0;
      for (let i = 0; i < names.length; i++) if (!this.keys.has(names[i]!)) fresh++;
      if (this.keys.size + fresh > MAX_KEYS) {
        this.droppedAttrSets++;
        return parent;
      }

      const scratch = this.boundScratch;
      const entries: Buffer[] = [];
      let total = 0;
      for (let i = 0; i < names.length; i++) {
        const name = names[i]!;
        let id = this.keys.get(name);
        if (id === undefined) id = this.registerKey(name);
        let q = writeUvarint(scratch, 0, id);
        q = writeValue(scratch, q, merged[name]);
        const e = Buffer.allocUnsafe(q);
        scratch.copy(e, 0, 0, q);
        entries.push(e);
        total += q;
      }

      const pairs = Buffer.allocUnsafe(total);
      let q = 0;
      for (let i = 0; i < entries.length; i++) {
        entries[i]!.copy(pairs, q);
        q += entries[i]!.length;
      }
      const solo = Buffer.allocUnsafe(uvarintLen(names.length) + total);
      pairs.copy(solo, writeUvarint(solo, 0, names.length));

      return { fields: merged, names, entries, pairs, solo, n: names.length };
    } catch {
      this.encodeErrors++;
      return parent;
    }
  }

  // Hot path

  /**
   * A log call writes a site id and raw typed argument values into a
   * preallocated buffer, then returns. Nothing is formatted or stringified,
   * and nothing is allocated beyond the caller's own argument object.
   */
  private emit(
    bound: Bound | null,
    severity: number,
    template: string,
    args?: Attrs | null,
    attrs?: Attrs | null,
  ): void {
    // The severity threshold is applied by the caller, in makeLogger, where the
    // severity is a literal.
    try {
      if (this.closed) return;
      let site: Site | null | undefined = this.sites.get(template);
      if (site === undefined) {
        site = this.registerSite(template);
        if (site === null) return; // site budget exhausted; counted, not thrown
      }

      const b = this.scratch;
      let p = 0;
      b[p++] = severity;
      p = writeUvarint(b, p, site.id);
      // id_flags: bit0 trace id follows, bit1 span id follows, both currently
      // zero. Required even so, since the agent rejects reserved bits.
      b[p++] = 0;
      const n = site.n;
      p = writeUvarint(b, p, n);
      let err: Error | undefined;
      if (n !== 0) {
        const names = site.names;
        if (args === undefined || args === null) {
          for (let i = 0; i < n; i++) b[p++] = 0; // TAG_NULL
        } else {
          for (let i = 0; i < n; i++) {
            const v = args[names[i]!];
            p = writeValue(b, p, v);
            // String() loses an Error's detail, so name/message/stack ride
            // along as attributes; decided here since n_attrs follows the
            // args on the wire.
            if (typeof v === "object" && v !== null && err === undefined && v instanceof Error) {
              err = v;
            }
          }
        }
      } else if (args !== undefined && args !== null && (attrs === undefined || attrs === null)) {
        // A template with no placeholders takes its attributes as the second
        // parameter, so `log.info("started", { port })` still encodes `port`.
        attrs = args;
      }
      if (err === undefined && (attrs === undefined || attrs === null)) {
        if (bound === null) {
          b[p++] = 0; // n_attrs
        } else {
          // The child's whole attribute section, pre-encoded, copied in one move.
          const solo = bound.solo;
          const len = solo.length;
          if (len < 12) {
            for (let i = 0; i < len; i++) b[p + i] = solo[i]!;
          } else {
            b.set(solo, p);
          }
          p += len;
        }
      } else {
        p = this.writeAttrs(b, p, bound, attrs ?? null, err);
      }

      const ring = this.ring;
      ring.push(b, p, performance.now());
      if (ring.usedBytes >= this.highWater || ring.count >= this.highWaterRecords) {
        this.scheduleFlush();
      }
    } catch {
      // A logging call must never throw into the caller, whatever happens.
      this.encodeErrors++;
    }
  }

  /**
   * Everything in a record that is not a template argument: a child logger's
   * bound fields, the caller's attributes, and the expansion of an Error.
   * Cold path, reached only when one of the three is present.
   *
   * `n_attrs` precedes the pairs on the wire, so the shadowing, the budget
   * and the cap are all resolved before the first byte goes out.
   */
  private writeAttrs(
    b: Buffer,
    p: number,
    bound: Bound | null,
    attrs: Attrs | null,
    err: Error | undefined,
  ): number {
    const names = attrs === null ? NO_NAMES : Object.keys(attrs);
    const nCall = names.length;

    if (err === undefined) {
      for (let i = 0; i < nCall; i++) {
        const v = attrs![names[i]!];
        if (isError(v)) {
          err = v;
          break;
        }
      }
    }
    const cause = err === undefined ? undefined : err.cause;
    const hasCause = cause !== undefined && cause !== null;
    const nErr = err === undefined ? 0 : hasCause ? 4 : 3;

    // A bound field the caller also passes is written once, by the caller.
    let nBound = 0;
    if (bound !== null) {
      if (nCall === 0) {
        nBound = bound.n;
      } else {
        for (let i = 0; i < bound.n; i++) {
          if (!Object.hasOwn(attrs!, bound.names[i]!)) nBound++;
        }
      }
    }

    // If registering these keys would exhaust the key budget, the record
    // keeps its args and drops its attributes instead of going out malformed.
    let fresh = 0;
    for (let i = 0; i < nCall; i++) if (!this.keys.has(names[i]!)) fresh++;
    if (nErr !== 0 && this.excKeys === null) fresh += N_EXC_KEYS;
    if (this.keys.size + fresh > MAX_KEYS) {
      this.droppedAttrSets++;
      b[p++] = 0;
      return p;
    }

    // Over the cap, the caller's own attributes give way first: the exception
    // and the request context are the parts you cannot reconstruct.
    let take = nCall;
    if (nBound + take + nErr > MAX_ATTRS) {
      take = MAX_ATTRS - nBound - nErr;
      if (take < 0) take = 0;
    }
    p = writeUvarint(b, p, nBound + take + nErr);

    if (nBound !== 0) {
      if (nBound === bound!.n) {
        bound!.pairs.copy(b, p);
        p += bound!.pairs.length;
      } else {
        for (let i = 0; i < bound!.n; i++) {
          if (Object.hasOwn(attrs!, bound!.names[i]!)) continue;
          const e = bound!.entries[i]!;
          e.copy(b, p);
          p += e.length;
        }
      }
    }

    for (let i = 0; i < take; i++) {
      const name = names[i]!;
      let id = this.keys.get(name);
      if (id === undefined) id = this.registerKey(name);
      p = writeUvarint(b, p, id);
      p = writeValue(b, p, attrs![name]);
    }

    if (nErr !== 0) {
      const k = this.excKeys ?? this.registerExcKeys();
      p = writeUvarint(b, p, k[0]!);
      p = writeValue(b, p, err!.name);
      p = writeUvarint(b, p, k[1]!);
      p = writeValue(b, p, err!.message);
      p = writeUvarint(b, p, k[2]!);
      // Truncated to the protocol's 256 byte value cap like any other string,
      // so this is the top few frames, not the whole trace.
      p = writeValue(b, p, err!.stack);
      if (hasCause) {
        p = writeUvarint(b, p, k[3]!);
        p = writeValue(b, p, cause);
      }
    }
    return p;
  }

  /** All four exception keys at once, so the budget check has one thing to ask. */
  private registerExcKeys(): number[] {
    const k = [
      this.keyId(EXC_TYPE),
      this.keyId(EXC_MESSAGE),
      this.keyId(EXC_STACKTRACE),
      this.keyId(EXC_CAUSE),
    ];
    this.excKeys = k;
    return k;
  }

  private keyId(name: string): number {
    const id = this.keys.get(name);
    return id === undefined ? this.registerKey(name) : id;
  }

  /**
   * First use of a call site assigns the next dense id and queues TEMPLATE_REG.
   * The id is usable immediately: registration frames are always written before
   * the batch that references them, so there is no round trip (docs/WIRE.md
   * "no round trips on the hot path").
   */
  private registerSite(template: string): Site | null {
    if (this.sites.size >= MAX_SITES) {
      this.rejectedSites++;
      return null;
    }
    const text = typeof template === "string" ? template : String(template);
    const names = parseTemplate(text, MAX_PARAMS);
    const site: Site = { id: this.sites.size, names, n: names.length };
    // Build the frame before mutating anything: if encoding throws, the site
    // id must stay unconsumed, or later records would reference an unknown site.
    const frame = templateRegFrame(site.id, text, names);
    this.sites.set(template, site);
    this.regFrames.push(frame);
    this.pendingRegs.push(frame);
    return site;
  }

  private registerKey(name: string): number {
    const id = this.keys.size;
    const frame = keyRegFrame(id, name);
    this.keys.set(name, id);
    this.regFrames.push(frame);
    this.pendingRegs.push(frame);
    return id;
  }

  // Flush

  private scheduleFlush(): void {
    if (this.flushScheduled || this.closed) return;
    this.flushScheduled = true;
    setImmediate(() => {
      this.flushScheduled = false;
      this.pump();
    });
  }

  private onTimer(): void {
    if (this.closed) return;
    if (!this.transport.connected) this.transport.start();
    this.pump();
    // Checked on the timer so the log path never pays for it: drops are
    // silent otherwise, since the process and connection can look healthy.
    if (!this.warnedDropping && this.ring.droppedRecords > 0) this.warnDropping();
  }

  /** Write registrations then as many batches as the socket will take. */
  private pump(): void {
    if (this.closed) return;
    try {
      if (!this.transport.writable) return;
      if (!this.writeRegs()) return;
      while (this.ring.count > 0 && this.transport.writable) {
        if (!this.writeBatch()) break;
      }
    } catch {
      /* never propagate */
    }
  }

  /** docs/WIRE.md: TEMPLATE_REG precedes the first LOG_BATCH that uses the site. */
  private writeRegs(): boolean {
    while (this.pendingRegs.length > 0) {
      if (!this.transport.writable) return false;
      const frame = this.pendingRegs[0]!;
      if (!this.transport.write(frame)) return false;
      this.pendingRegs.shift();
    }
    return true;
  }

  private writeBatch(): boolean {
    const ring = this.ring;
    const available = ring.count;
    if (available === 0) return false;

    // Pick how many records fit the frame budget; always take at least one.
    let take = 0;
    let bodyBytes = 0;
    const budget = this.maxBatchBytes - 32;
    while (take < available) {
      const need = ring.lengthAt(take) + 10; // + worst case ts_delta varint
      if (take > 0 && bodyBytes + need > budget) break;
      bodyBytes += need;
      take++;
    }

    const size = FRAME_HEADER_LEN + 8 + 8 + uvarintLen(take) + bodyBytes;
    const frame = Buffer.allocUnsafe(size);
    const seq = this.batchSeq + 1;

    let p = FRAME_HEADER_LEN;
    frame.writeBigUInt64LE(BigInt(seq), p);
    p += 8;
    const firstNanos = Math.round(ring.tsAt(0) * 1e6);
    frame.writeBigUInt64LE(ORIGIN_UNIX_NANOS + BigInt(firstNanos), p);
    p += 8;
    p = writeUvarint(frame, p, take);

    let prev = firstNanos;
    const src = ring.bytes;
    for (let i = 0; i < take; i++) {
      const nanos = Math.round(ring.tsAt(i) * 1e6);
      p = writeSvarint(frame, p, nanos - prev);
      prev = nanos;
      const off = ring.offsetAt(i);
      const len = ring.lengthAt(i);
      src.copy(frame, p, off, off + len);
      p += len;
    }

    frame.writeUInt32LE(p - 4, 0);
    frame[4] = 0;
    frame[5] = FRAME_LOG_BATCH;

    if (!this.transport.write(p === size ? frame : frame.subarray(0, p))) return false;
    ring.shift(take);
    this.batchSeq = seq;
    this.sentBatches++;
    this.sentRecords += take;
    return true;
  }

  // Connection

  /** docs/WIRE.md: HELLO first, then every registration, before any batch. */
  private onConnect(): void {
    this.batchSeq = 0;
    this.pendingRegs = this.regFrames.slice();
    this.transport.write(
      helloFrame(this.service, this.instanceId, process.pid, ORIGIN_UNIX_NANOS),
    );
    this.pump();
  }

  private onDisconnect(): void {
    // Site and key ids are per connection, so everything is re-registered.
    this.pendingRegs = this.regFrames.slice();
  }

  private warned = false;
  private warnedDropping = false;

  /**
   * The SDK warns about exactly two things, each once: it cannot reach the
   * agent, and it is throwing records away. Both messages name the endpoint,
   * the count, and the knob that changes it.
   */
  private warnOnce(reason: string): void {
    if (this.warned) return;
    this.warned = true;
    this.say(
      `[logpress] agent unreachable at ${this.endpoint.label} (${reason}); ` +
        `buffering up to ${Math.round(this.ring.capBytes / 1024)} KiB, then dropping oldest. ` +
        `Start the agent, or point the SDK elsewhere with LOGPRESS_ENDPOINT=unix:/path.sock ` +
        `or init({ endpoint }). stats() reports the live connection state. ` +
        `This warning is printed once.`,
    );
  }

  private warnDropping(): void {
    if (this.warnedDropping) return;
    this.warnedDropping = true;
    const dropped = this.ring.droppedRecords;
    const where = this.transport.connected
      ? `the agent at ${this.endpoint.label} is connected but not draining fast enough`
      : `nothing is draining the buffer (${this.endpoint.label} is not connected)`;
    this.say(
      `[logpress] dropped ${dropped} log record${dropped === 1 ? "" : "s"}: ` +
        `the ${Math.round(this.ring.capBytes / 1024)} KiB buffer filled because ${where}. ` +
        `Raise maxBufferBytes, lower flushIntervalMs, or log less; ` +
        `stats().droppedRecords keeps the running count. This warning is printed once.`,
    );
  }

  private say(message: string): void {
    try {
      this.onWarn(message);
    } catch {
      /* a broken onWarn must not become the application's problem */
    }
  }

  // Public

  /** Best effort: writes what it can, waits briefly for the socket to drain. */
  async flush(): Promise<void> {
    if (this.closed) return;
    this.pump();
    await this.transport.drain(this.drainTimeoutMs);
  }

  /** Flush, then close the socket and stop all timers. Never throws. */
  async shutdown(): Promise<void> {
    if (this.closed) return;
    unregisterExitHooks(this);
    if (this.timer) {
      clearInterval(this.timer);
      this.timer = null;
    }
    try {
      this.transport.ref();
      this.pump();
      await this.transport.drain(this.drainTimeoutMs);
    } catch {
      /* best effort */
    }
    this.closed = true;
    this.transport.close();
    this.ring.clear();
  }

  /**
   * Raise or lower the threshold at run time. Existing loggers, children
   * included, read it on the next call: there is one number, not a copy per
   * logger, so turning debug on in a running process needs no re-plumbing.
   */
  setLevel(level: number | LevelName): void {
    this.minSeverity = resolveLevel(level, this.minSeverity);
  }

  stats(): Stats {
    return {
      service: this.service,
      instanceId: this.instanceId,
      endpoint: this.endpoint.label,
      connected: this.transport.connected,
      connects: this.transport.connects,
      connectAttempts: this.transport.connectAttempts,
      lastError: this.transport.lastError,
      sites: this.sites.size,
      keys: this.keys.size,
      bufferedRecords: this.ring.count,
      bufferedBytes: this.ring.usedBytes,
      bufferCapacityBytes: this.ring.capBytes,
      droppedRecords: this.ring.droppedRecords,
      oversizeRecords: this.ring.oversizeRecords,
      encodeErrors: this.encodeErrors,
      rejectedSites: this.rejectedSites,
      droppedAttrSets: this.droppedAttrSets,
      sentRecords: this.sentRecords,
      sentBatches: this.sentBatches,
      batchSeq: this.batchSeq,
      lastAckedBatchSeq: this.lastAckedBatchSeq,
      level: this.minSeverity,
      filteredRecords: this.filteredRecords,
      childLoggers: this.childLoggers,
    };
  }

  /** Used by the exit hooks: flush with the socket temporarily ref'd. */
  async exitFlush(): Promise<void> {
    if (this.closed) return;
    // An unref'd socket does not keep the loop alive, so a flush at exit would
    // never reach the kernel. Hold a reference for at most drainTimeoutMs.
    this.transport.ref();
    try {
      await this.flush();
    } finally {
      this.transport.unref();
    }
  }

  get hasBuffered(): boolean {
    return this.ring.count > 0 || this.pendingRegs.length > 0;
  }
}

/**
 * `instanceof Error` behind the cheapest guard, checked after `typeof` so a
 * plain object is never mistaken for one. Errors from another realm (a vm
 * context, a worker's structured clone) fail `instanceof` and fall through
 * to the ordinary `String()` encoding.
 */
function isError(v: unknown): v is Error {
  return typeof v === "object" && v !== null && v instanceof Error;
}

function clampInt(v: unknown, dflt: number, min: number, max: number): number {
  if (typeof v !== "number" || !Number.isFinite(v)) return dflt;
  const n = Math.floor(v);
  return n < min ? min : n > max ? max : n;
}

// Exit hooks

const liveClients = new Set<Client>();
let hooksInstalled = false;

function registerExitHooks(client: Client): void {
  liveClients.add(client);
  if (hooksInstalled) return;
  hooksInstalled = true;

  process.on("beforeExit", () => {
    for (const c of liveClients) {
      if (c.hasBuffered) void c.exitFlush();
    }
  });

  for (const sig of ["SIGINT", "SIGTERM"] as const) {
    const handler = (): void => {
      const others = process.listenerCount(sig) - 1;
      const done = Promise.allSettled([...liveClients].map((c) => c.exitFlush()));
      if (others > 0) return; // the host app handles the signal itself
      // Nobody else is listening, so flush briefly, then re-raise so the
      // exit code stays the usual 128+n.
      let settled = false;
      const finish = (): void => {
        if (settled) return;
        settled = true;
        clearTimeout(guard);
        process.removeListener(sig, handler);
        try {
          process.kill(process.pid, sig);
        } catch {
          process.exit(sig === "SIGINT" ? 130 : 143);
        }
      };
      const guard = setTimeout(finish, 200);
      void done.then(finish);
    };
    process.on(sig, handler);
  }
}

function unregisterExitHooks(client: Client): void {
  liveClients.delete(client);
}
