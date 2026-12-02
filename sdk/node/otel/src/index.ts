/**
 * @logpress/otel: the logpress OpenTelemetry distro for Node.
 *
 * One install and one call: auto-instrumentation for HTTP, Express, Postgres,
 * Redis and the rest, traces and logs exported over OTLP, and every log line
 * carrying the trace id of the request that wrote it. Nothing is sampled away.
 *
 *     import { init } from "@logpress/otel";
 *     const { log } = init({ service: "checkout" });
 *     log.info("user {userId} paid {amountCents}", { userId, amountCents });
 *
 * The surface is `@logpress/node`'s: when the native SDK replaces what is
 * underneath, the import is the only line that changes.
 */
import { Client, type LogpressClient } from "./client.ts";
import type { LevelName } from "./levels.ts";
import type { InitOptions } from "./options.ts";

export type { InitOptions, ResolvedOptions } from "./options.ts";
export type { LogpressClient, Stats } from "./client.ts";
export type { Logger, LogFn } from "./logger.ts";
export type { Attrs, TemplateParams, TemplateArgs, LogArgs, WireValue } from "./template.ts";
export type { LevelName } from "./levels.ts";
export type { AnomalyClass } from "./reserved.ts";

/**
 * Starts the distro and returns the client.
 *
 * Never throws: a bad endpoint, an absent agent or a malformed option leaves
 * a working client that says what happened instead. Call it once, as early
 * in the process as possible: auto-instrumentation patches modules as they
 * are required, so anything imported before this runs is not instrumented.
 */
export function init(options: InitOptions): LogpressClient {
  const client = new Client(options);
  return {
    log: client.log,
    flush: () => client.flush(),
    shutdown: () => client.shutdown(),
    stats: () => client.stats(),
    setLevel: (level: number | LevelName) => client.setLevel(level),
  };
}

export { SEV_TRACE, SEV_DEBUG, SEV_INFO, SEV_WARN, SEV_ERROR, SEV_FATAL } from "./levels.ts";
export { DEFAULT_ENDPOINT } from "./options.ts";
export { VERSION, currentTraceId } from "./client.ts";
export {
  ANOMALY_CLASS,
  ANOMALY_HELD,
  ANOMALY_NAME,
  ANOMALY_VALUE,
  ORIGINAL_FORMAT,
} from "./reserved.ts";
export default { init };
