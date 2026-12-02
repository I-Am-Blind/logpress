/**
 * What `init` accepts, and what it decides when you say nothing.
 *
 * By default: nothing is sampled away, nothing is filtered, logs carry the
 * trace they belong to, and the queue in front of the exporter is large
 * enough that a normal service never reaches it, and counts it when an
 * abnormal one does.
 *
 * Option names are `@logpress/node`'s wherever the concept is shared, so
 * moving between the two packages is an import change and nothing else.
 */
import type { Instrumentation } from "@opentelemetry/instrumentation";
import { resolveLevel, SEV_MIN, type LevelName } from "./levels.ts";
import type { Attrs } from "./template.ts";

/** Where the exporters post when nothing says otherwise. */
export const DEFAULT_ENDPOINT = "http://localhost:4318";

export interface InitOptions {
  /** Service name. Becomes the `service.name` resource attribute. */
  service: string;
  /**
   * OTLP/HTTP base URL, without the signal path: `http://host:port`. The
   * agent's own `tcp:host:port` spelling is accepted too, so whatever was
   * passed to `--otlp-listen` can be pasted in unchanged.
   *
   * Default: `LOGPRESS_ENDPOINT`, else `OTEL_EXPORTER_OTLP_ENDPOINT`, else
   * `http://localhost:4318`.
   */
  endpoint?: string;
  /** Stable for the process lifetime; defaults to a random UUID. */
  instanceId?: string;
  /**
   * Lowest severity that is recorded, as a name or an OTel severity number.
   * Default: `LOGPRESS_LEVEL`, else `trace` (everything).
   */
  level?: number | LevelName;
  /**
   * Fraction of traces to keep, 0 to 1. Default 1.0, meant to stay there:
   * this backend does not need sampling to afford storage.
   */
  tracesSampleRate?: number;
  /** Collect traces. Default true. */
  traces?: boolean;
  /** Collect logs. Default true. */
  logs?: boolean;
  /**
   * Node auto-instrumentation: HTTP, Express, Postgres, Redis, the popular
   * loggers, and the rest of `@opentelemetry/auto-instrumentations-node`.
   * Default true. Pass an array to choose your own, or `false` for none.
   */
  instrumentations?: boolean | Instrumentation[];
  /** Extra resource attributes, on every record and every span. */
  resourceAttributes?: Attrs;
  /** Extra HTTP headers on every OTLP request. */
  headers?: Record<string, string>;
  /** Timer flush interval. Default 200 ms. */
  flushIntervalMs?: number;
  /** Hard bound on queued records, per signal. Default 32,768. */
  maxBufferRecords?: number;
  /** Largest single export. Default 4,096. */
  maxBatchRecords?: number;
  /**
   * Exports in flight at once, per signal. Default 16.
   *
   * This decides how fast the queue drains, since an OTLP/HTTP response is
   * not sent until the agent has fsynced the batch. Too low, and a fast
   * burst can overrun the queue before an export completes.
   */
  maxConcurrentExports?: number;
  /** Milliseconds `flush()` and `shutdown()` wait for the queues to drain. */
  drainTimeoutMs?: number;
  /** Install beforeExit/SIGINT/SIGTERM best-effort flush hooks. Default true. */
  flushOnExit?: boolean;
  /** Where the SDK's diagnostic warnings go. Default console.warn. */
  onWarn?: (message: string) => void;
}

export interface ResolvedOptions {
  service: string;
  instanceId: string;
  endpoint: string;
  logsUrl: string;
  tracesUrl: string;
  headers: Record<string, string>;
  resourceAttributes: Attrs;
  level: number;
  tracesSampleRate: number;
  traces: boolean;
  logs: boolean;
  instrumentations: boolean | Instrumentation[];
  flushIntervalMs: number;
  maxBufferRecords: number;
  maxBatchRecords: number;
  maxConcurrentExports: number;
  drainTimeoutMs: number;
  flushOnExit: boolean;
  onWarn: (message: string) => void;
}

/**
 * Read the options, fill in the defaults, and never throw. A malformed value
 * is clamped or replaced, because a telemetry client that refuses to start is
 * worse than one that starts with a default and says so.
 */
export function resolveOptions(options: InitOptions): ResolvedOptions {
  const onWarn = typeof options?.onWarn === "function" ? options.onWarn : (m: string) => console.warn(m);
  const service =
    typeof options?.service === "string" && options.service.length > 0 ? options.service : "unknown";
  const endpoint = resolveEndpoint(options?.endpoint, onWarn);
  const maxBufferRecords = clampInt(options?.maxBufferRecords, 32_768, 64, 8_000_000);

  return {
    service,
    instanceId: typeof options?.instanceId === "string" ? options.instanceId : randomId(),
    endpoint,
    logsUrl: `${endpoint}/v1/logs`,
    tracesUrl: `${endpoint}/v1/traces`,
    headers: { ...(options?.headers ?? {}) },
    resourceAttributes: { ...(options?.resourceAttributes ?? {}) },
    level: resolveLevel(options?.level, resolveLevel(process.env["LOGPRESS_LEVEL"], SEV_MIN)),
    tracesSampleRate: clampRate(options?.tracesSampleRate),
    traces: options?.traces !== false,
    logs: options?.logs !== false,
    instrumentations: options?.instrumentations ?? true,
    flushIntervalMs: clampInt(options?.flushIntervalMs, 200, 1, 3_600_000),
    maxBufferRecords,
    maxBatchRecords: clampInt(options?.maxBatchRecords, 4_096, 1, maxBufferRecords),
    maxConcurrentExports: clampInt(options?.maxConcurrentExports, 16, 1, 128),
    drainTimeoutMs: clampInt(options?.drainTimeoutMs, 5_000, 0, 120_000),
    flushOnExit: options?.flushOnExit !== false,
    onWarn,
  };
}

/**
 * Option > `LOGPRESS_ENDPOINT` > `OTEL_EXPORTER_OTLP_ENDPOINT` > default.
 *
 * `LOGPRESS_ENDPOINT` wins over the OpenTelemetry variable: someone adding
 * logpress to a service that already exports elsewhere sets ours to
 * redirect it, and the older variable quietly winning would look like the
 * option did nothing.
 */
function resolveEndpoint(override: string | undefined, onWarn: (message: string) => void): string {
  const candidates = [override, process.env["LOGPRESS_ENDPOINT"], process.env["OTEL_EXPORTER_OTLP_ENDPOINT"]];
  for (const raw of candidates) {
    if (raw == null || raw === "") continue;
    const parsed = parseEndpoint(raw);
    if (parsed !== null) return parsed;
    onWarn(
      `[logpress] cannot export over "${raw}": OTLP needs an http(s) address, ` +
        `so ${DEFAULT_ENDPOINT} is being used instead. Set endpoint or LOGPRESS_ENDPOINT ` +
        `to something like http://127.0.0.1:4318.`,
    );
    break;
  }
  return DEFAULT_ENDPOINT;
}

/**
 * `http://host:port`, or the agent's `tcp:host:port` spelling for the same
 * thing. A `unix:` socket is the native SDK's transport and has no OTLP/HTTP
 * equivalent, so it returns null and the caller warns.
 */
function parseEndpoint(raw: string): string | null {
  const trimmed = raw.trim().replace(/\/+$/, "");
  if (/^https?:\/\//i.test(trimmed)) return trimmed;
  const tcp = /^tcp:(.+):(\d+)$/i.exec(trimmed);
  if (tcp !== null) return `http://${tcp[1]}:${tcp[2]}`;
  return null;
}

function clampRate(v: unknown): number {
  if (typeof v !== "number" || !Number.isFinite(v)) return 1;
  return v < 0 ? 0 : v > 1 ? 1 : v;
}

function clampInt(v: unknown, dflt: number, min: number, max: number): number {
  if (typeof v !== "number" || !Number.isFinite(v)) return dflt;
  const n = Math.floor(v);
  return n < min ? min : n > max ? max : n;
}

function randomId(): string {
  return globalThis.crypto.randomUUID();
}
