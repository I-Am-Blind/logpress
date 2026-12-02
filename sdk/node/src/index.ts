/**
 * @logpress/node: deferred-formatting logger.
 *
 * A log call writes a call-site id and raw argument values into a buffer.
 * Formatting happens later, at query time. See docs/WIRE.md for the wire
 * protocol.
 *
 *     import { init } from "@logpress/node";
 *     const { log, flush, shutdown, stats } = init({ service: "checkout" });
 *     log.info("user {userId} paid {amountCents}", { userId, amountCents });
 */
import { Client, type InitOptions, type LevelName, type LogpressClient } from "./client.ts";

export type { InitOptions, LogpressClient, Logger, LogFn, Stats, LevelName } from "./client.ts";
export type { Attrs, TemplateParams, TemplateArgs, LogArgs } from "./template.ts";

/**
 * Create a client. Never throws and never blocks: if the agent is absent the
 * client buffers to its bound, warns once, and drops the oldest records.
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

export { SEV_TRACE, SEV_DEBUG, SEV_INFO, SEV_WARN, SEV_ERROR, SEV_FATAL } from "./wire.ts";
export { DEFAULT_SOCKET_PATH } from "./endpoint.ts";
export default { init };
