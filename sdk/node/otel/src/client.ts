/**
 * The distro itself: stock OpenTelemetry, assembled with logpress's defaults.
 *
 * Everything here is an ordinary OpenTelemetry object: the `LoggerProvider`,
 * the `NodeTracerProvider`, the OTLP exporters and the auto-instrumentations
 * are the ones every Node guide names, and a record leaving this process is
 * OTLP any collector accepts. The package supplies the assembly: a sampler
 * set to keep everything, one queue in front of each exporter that counts
 * what it drops, both providers registered globally so a log written
 * inside a request carries that request's trace id, and a single `init`
 * that puts them together in the right order.
 *
 * The public surface is `@logpress/node`'s. The native SDK that replaces
 * these internals must be able to do so without a user editing anything
 * but the import.
 */
import { context, diag, DiagConsoleLogger, DiagLogLevel, propagation, trace, type Context } from "@opentelemetry/api";
import { logs } from "@opentelemetry/api-logs";
import { getNodeAutoInstrumentations } from "@opentelemetry/auto-instrumentations-node";
import { registerInstrumentations } from "@opentelemetry/instrumentation";
import { defaultResource, resourceFromAttributes } from "@opentelemetry/resources";
import { LoggerProvider, type LogRecordProcessor, type SdkLogRecord } from "@opentelemetry/sdk-logs";
import {
  AlwaysOnSampler,
  ParentBasedSampler,
  TraceIdRatioBasedSampler,
  type ReadableSpan,
  type Sampler,
  type Span,
  type SpanProcessor,
} from "@opentelemetry/sdk-trace-base";
import { NodeTracerProvider } from "@opentelemetry/sdk-trace-node";
import { OTLPLogExporter } from "@opentelemetry/exporter-logs-otlp-proto";
import { OTLPTraceExporter } from "@opentelemetry/exporter-trace-otlp-proto";
import { TraceFlags } from "@opentelemetry/api";
import type { RequestOptions } from "node:http";
import { BoundedBatcher, type BatchCounters, type BatchOptions } from "./batch.ts";
import { LoggerCore, type Logger } from "./logger.ts";
import { resolveOptions, type InitOptions, type ResolvedOptions } from "./options.ts";
import { resolveLevel, type LevelName } from "./levels.ts";
import { toWire, type Attrs } from "./template.ts";

/** Kept in step with package.json by test/package.test.mjs. */
export const VERSION = "0.1.0";

export interface Stats {
  service: string;
  instanceId: string;
  endpoint: string;
  /** Whether the last export attempt succeeded. Nothing has been sent yet reads false. */
  connected: boolean;
  lastError: string | null;
  bufferedRecords: number;
  droppedRecords: number;
  sentRecords: number;
  sentBatches: number;
  exportFailures: number;
  bufferedSpans: number;
  droppedSpans: number;
  sentSpans: number;
  sentSpanBatches: number;
  spanExportFailures: number;
  /** Current severity threshold; records below it are counted, not sent. */
  level: number;
  /** Records discarded by the level threshold. */
  filteredRecords: number;
  /** Records lost to a bug in value conversion, not to the queue. */
  encodeErrors: number;
  /** Child loggers created with `log.child(...)`. */
  childLoggers: number;
  tracesSampleRate: number;
}

export interface LogpressClient {
  log: Logger;
  flush(): Promise<void>;
  shutdown(): Promise<void>;
  stats(): Stats;
  /** Change the severity threshold for every logger, including existing children. */
  setLevel(level: number | LevelName): void;
}

export class Client implements LogpressClient {
  readonly log: Logger;

  private readonly options: ResolvedOptions;
  private readonly core: LoggerCore;
  private readonly loggerProvider: LoggerProvider | null = null;
  private readonly tracerProvider: NodeTracerProvider | null = null;
  private readonly logBatcher: BoundedBatcher<SdkLogRecord> | null = null;
  private readonly spanBatcher: BoundedBatcher<ReadableSpan> | null = null;
  private readonly disposeInstrumentations: (() => void) | null = null;
  private readonly removeExitHooks: (() => void) | null = null;

  private lastError: string | null = null;
  private exportsSucceeded = 0;
  private exportsFailed = 0;
  private warnedDropping = false;
  private warnedUnreachable = false;
  private closed = false;

  constructor(options: InitOptions) {
    const resolved = resolveOptions(options);
    this.options = resolved;

    // OpenTelemetry's own diagnostics are off unless asked for: they are
    // verbose and about the SDK, not the application. This package reports
    // an unreachable endpoint and a dropping queue through `onWarn` instead.
    if (process.env["OTEL_LOG_LEVEL"] !== undefined) {
      diag.setLogger(new DiagConsoleLogger(), DiagLogLevel.WARN);
    }

    const resource = defaultResource().merge(
      resourceFromAttributes({
        "service.name": resolved.service,
        "service.instance.id": resolved.instanceId,
        "telemetry.distro.name": "@logpress/otel",
        "telemetry.distro.version": VERSION,
        ...resourceAttributes(resolved.resourceAttributes),
      }),
    );

    const batching: BatchOptions = {
      maxBufferRecords: resolved.maxBufferRecords,
      maxBatchRecords: resolved.maxBatchRecords,
      flushIntervalMs: resolved.flushIntervalMs,
      maxConcurrentExports: resolved.maxConcurrentExports,
      drainTimeoutMs: resolved.drainTimeoutMs,
    };

    if (resolved.traces) {
      this.spanBatcher = new BoundedBatcher<ReadableSpan>(
        new OTLPTraceExporter({
          url: resolved.tracesUrl,
          headers: resolved.headers,
          concurrencyLimit: resolved.maxConcurrentExports * 4,
        }),
        batching,
        () => this.noteDrop("spans"),
        (error) => this.noteExportError(error),
        () => this.noteExportSuccess(),
      );
      this.tracerProvider = new NodeTracerProvider({
        resource,
        sampler: samplerFor(resolved.tracesSampleRate),
        spanProcessors: [new BatchingSpanProcessor(this.spanBatcher)],
      });
      this.tracerProvider.register();
    }

    if (resolved.logs) {
      this.logBatcher = new BoundedBatcher<SdkLogRecord>(
        new OTLPLogExporter({
          url: resolved.logsUrl,
          headers: resolved.headers,
          concurrencyLimit: resolved.maxConcurrentExports * 4,
        }),
        batching,
        () => this.noteDrop("records"),
        (error) => this.noteExportError(error),
        () => this.noteExportSuccess(),
      );
      this.loggerProvider = new LoggerProvider({
        resource,
        processors: [new BatchingLogRecordProcessor(this.logBatcher)],
      });
      // Registered globally so the pino, winston and bunyan instrumentations
      // bridge the application's existing log calls into the same pipeline.
      logs.setGlobalLoggerProvider(this.loggerProvider);
    }

    if (resolved.instrumentations !== false) {
      this.disposeInstrumentations = registerInstrumentations({
        instrumentations:
          resolved.instrumentations === true
            ? getNodeAutoInstrumentations({
                "@opentelemetry/instrumentation-http": {
                  ignoreOutgoingRequestHook: exportsToOwnEndpoint(resolved.endpoint),
                },
              })
            : resolved.instrumentations,
      });
    }

    const otel = (this.loggerProvider ?? logs.getLoggerProvider()).getLogger("@logpress/otel", VERSION);
    this.core = new LoggerCore(otel, resolved.level);
    this.log = this.core.log;

    this.removeExitHooks = resolved.flushOnExit ? installExitHooks(() => this.flush()) : null;
  }

  async flush(): Promise<void> {
    await Promise.all([this.logBatcher?.flush(), this.spanBatcher?.flush()]);
  }

  async shutdown(): Promise<void> {
    if (this.closed) return;
    this.closed = true;
    this.removeExitHooks?.();
    this.disposeInstrumentations?.();
    // The batchers own the exporters, so shutting them down closes everything
    // underneath. The providers are told afterwards so that a record emitted
    // during shutdown still has somewhere to go.
    await Promise.all([this.logBatcher?.shutdown(), this.spanBatcher?.shutdown()]);
    await this.loggerProvider?.shutdown().catch(() => {
      /* never throw out of shutdown */
    });
    await this.tracerProvider?.shutdown().catch(() => {
      /* never throw out of shutdown */
    });
    // The OpenTelemetry API keeps one global provider per signal and refuses
    // to replace a registered one, so this only unregisters what this
    // client itself registered.
    if (this.loggerProvider !== null) logs.disable();
    if (this.tracerProvider !== null) {
      trace.disable();
      context.disable();
      propagation.disable();
    }
  }

  stats(): Stats {
    const records: BatchCounters = this.logBatcher?.counters ?? EMPTY_COUNTERS;
    const spans: BatchCounters = this.spanBatcher?.counters ?? EMPTY_COUNTERS;
    return {
      service: this.options.service,
      instanceId: this.options.instanceId,
      endpoint: this.options.endpoint,
      connected: this.exportsSucceeded > 0 && this.exportsFailed === 0,
      lastError: this.lastError,
      bufferedRecords: records.buffered,
      droppedRecords: records.dropped,
      sentRecords: records.sent,
      sentBatches: records.batches,
      exportFailures: records.exportFailures,
      bufferedSpans: spans.buffered,
      droppedSpans: spans.dropped,
      sentSpans: spans.sent,
      sentSpanBatches: spans.batches,
      spanExportFailures: spans.exportFailures,
      level: this.core.minSeverity,
      filteredRecords: this.core.filteredRecords,
      encodeErrors: this.core.encodeErrors,
      childLoggers: this.core.childLoggers,
      tracesSampleRate: this.options.tracesSampleRate,
    };
  }

  setLevel(level: number | LevelName): void {
    this.core.minSeverity = resolveLevel(level, this.core.minSeverity);
  }

  /**
   * Each of the two things that can go wrong says so once, then stops. The
   * running counts stay in `stats()`.
   */
  private noteDrop(what: string): void {
    if (this.warnedDropping) return;
    this.warnedDropping = true;
    this.say(
      `[logpress] the export queue for ${what} is full and the oldest are being dropped. ` +
        `Raise maxBufferRecords (currently ${this.options.maxBufferRecords}) or export somewhere faster ` +
        `than ${this.options.endpoint}. The running count is stats().dropped${what === "spans" ? "Spans" : "Records"}.`,
    );
  }

  private noteExportError(error: Error): void {
    this.exportsFailed++;
    this.lastError = error.message;
    if (this.warnedUnreachable) return;
    this.warnedUnreachable = true;
    this.say(
      `[logpress] cannot export to ${this.options.endpoint}: ${error.message}. ` +
        `Telemetry is being discarded. Check that the agent is running with ` +
        `--otlp-listen, or set endpoint / LOGPRESS_ENDPOINT to where it is.`,
    );
  }

  private noteExportSuccess(): void {
    this.exportsSucceeded++;
    this.exportsFailed = 0;
  }

  private say(message: string): void {
    try {
      this.options.onWarn(message);
    } catch {
      /* a broken onWarn must not become the application's problem */
    }
  }
}

const EMPTY_COUNTERS: BatchCounters = {
  buffered: 0,
  dropped: 0,
  sent: 0,
  batches: 0,
  exportFailures: 0,
};

/**
 * 1.0 gets `AlwaysOnSampler`, not a ratio sampler set to one: the same
 * decision with none of the arithmetic, and the type says what the
 * default means.
 */
function samplerFor(rate: number): Sampler {
  if (rate >= 1) return new AlwaysOnSampler();
  return new ParentBasedSampler({ root: new TraceIdRatioBasedSampler(rate) });
}

/**
 * Do not trace the exporter's own requests.
 *
 * Posting a span produces an HTTP client span, which is posted, which
 * produces another, recursively. `suppressTracing` around the export is
 * not enough on its own: `@opentelemetry/instrumentation-http` does not
 * consult it for outgoing requests, only its ignore hook.
 *
 * The whole endpoint is excluded, not just the OTLP paths: it is the
 * telemetry backend, and traffic to it is not the application's work.
 */
function exportsToOwnEndpoint(endpoint: string): (options: RequestOptions) => boolean {
  const target = new URL(endpoint);
  const targetPort = target.port !== "" ? target.port : target.protocol === "https:" ? "443" : "80";
  return (options: RequestOptions): boolean => {
    const raw = options.hostname ?? options.host ?? "";
    // `host` may carry the port; `hostname` never does. IPv6 arrives bracketed.
    const host = raw.replace(/:\d+$/, "").replace(/^\[|\]$/g, "");
    const port =
      options.port != null && String(options.port) !== ""
        ? String(options.port)
        : options.protocol === "https:"
          ? "443"
          : "80";
    return host === target.hostname.replace(/^\[|\]$/g, "") && port === targetPort;
  };
}

function resourceAttributes(attrs: Attrs): Record<string, string | number | boolean> {
  const out: Record<string, string | number | boolean> = {};
  for (const key of Object.keys(attrs)) {
    const value = toWire(attrs[key]);
    out[key] = value instanceof Uint8Array ? Buffer.from(value).toString("hex") : value;
  }
  return out;
}

class BatchingLogRecordProcessor implements LogRecordProcessor {
  constructor(private readonly batcher: BoundedBatcher<SdkLogRecord>) {}

  onEmit(logRecord: SdkLogRecord, _context?: Context): void {
    this.batcher.add(logRecord);
  }

  async forceFlush(): Promise<void> {
    await this.batcher.flush();
  }

  async shutdown(): Promise<void> {
    await this.batcher.shutdown();
  }
}

class BatchingSpanProcessor implements SpanProcessor {
  constructor(private readonly batcher: BoundedBatcher<ReadableSpan>) {}

  onStart(_span: Span, _parentContext: Context): void {}

  onEnd(span: ReadableSpan): void {
    // An unsampled span is still ended; exporting it would send a span the
    // sampling decision said not to keep.
    if ((span.spanContext().traceFlags & TraceFlags.SAMPLED) === 0) return;
    this.batcher.add(span);
  }

  async forceFlush(): Promise<void> {
    await this.batcher.flush();
  }

  async shutdown(): Promise<void> {
    await this.batcher.shutdown();
  }
}

/**
 * Best effort, and bounded. `beforeExit` gets an await; the signals do not,
 * because a handler that delays SIGTERM is a worse problem than a lost batch.
 */
function installExitHooks(flush: () => Promise<void>): () => void {
  let done = false;
  const onBeforeExit = (): void => {
    if (done) return;
    done = true;
    void flush();
  };
  const onSignal = (): void => {
    void flush();
  };
  process.on("beforeExit", onBeforeExit);
  process.on("SIGINT", onSignal);
  process.on("SIGTERM", onSignal);
  return () => {
    process.off("beforeExit", onBeforeExit);
    process.off("SIGINT", onSignal);
    process.off("SIGTERM", onSignal);
  };
}

/** Re-exported so a caller can read the trace a record will be correlated with. */
export function currentTraceId(): string | null {
  const span = trace.getSpanContext(context.active());
  return span === undefined ? null : span.traceId;
}
