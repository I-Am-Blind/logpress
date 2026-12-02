/**
 * The logging surface: `@logpress/node`'s surface.
 *
 * A call takes a template and the values separately, exactly as the native
 * SDK does, for the same two reasons: the type checker can read the
 * placeholder names out of the literal and require the argument object to
 * supply them, and the template can travel alongside the values as
 * `{OriginalFormat}`, so logpress stores one template plus typed columns
 * instead of a formatted string per line.
 *
 * The difference from the native SDK is where the formatting happens:
 * there it is deferred to query time; OTLP has no deferred form, so the
 * message is rendered here. The shape of the call, and everything
 * downstream of it, stays the same, so swapping in the native SDK later
 * is not a breaking change.
 */
import type { Attributes } from "@opentelemetry/api";
import type { Logger as OtelLogger } from "@opentelemetry/api-logs";
import { SEV_DEBUG, SEV_ERROR, SEV_FATAL, SEV_INFO, SEV_MAX, SEV_MIN, SEV_TRACE, SEV_WARN, resolveLevel, severityText, type LevelName } from "./levels.ts";
import {
  ANOMALY_CLASS,
  ANOMALY_HELD,
  ANOMALY_NAME,
  ANOMALY_VALUE,
  BASELINE,
  CHECKPOINT,
  INVARIANT_HELD,
  INVARIANT_VIOLATED,
  ORIGINAL_FORMAT,
} from "./reserved.ts";
import { compileTemplate, renderTemplate, toWire, type Attrs, type LogArgs, type WireValue } from "./template.ts";

const EXC_TYPE = "exception.type";
const EXC_MESSAGE = "exception.message";
const EXC_STACKTRACE = "exception.stacktrace";
const EXC_CAUSE = "exception.cause";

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
   * Mutating the object afterwards changes nothing: the fields are converted
   * here, once, not on every record.
   */
  child(fields: Attrs): Logger;
  /**
   * Whether a record at this severity would be kept. Useful only to guard
   * argument construction that is itself expensive; the log call is not.
   */
  isEnabled(severity: number | LevelName): boolean;
  /** The current severity threshold. */
  readonly level: number;
  /**
   * An invariant the code asserts about itself.
   *
   * Both outcomes are recorded, not just the violation, because a violation
   * count without an occurrence count is not a rate and cannot be compared with
   * yesterday's. A record that holds is INFO; one that does not is ERROR.
   *
   *     log.expect_("balance.non_negative", balance >= 0, { balance });
   */
  expect_(name: string, held: boolean, attrs?: Attrs | null): void;
  /**
   * A named point on a request's path, so that "how far did it get?" is a
   * query, not a reading exercise.
   *
   *     log.checkpoint("cart.validated");
   */
  checkpoint(name: string, attrs?: Attrs | null): void;
  /**
   * A value tracked against its own history, not a fixed threshold: the
   * number nobody knows the right limit for.
   *
   *     log.baseline("cart.items", cart.items.length);
   */
  baseline(name: string, value: number, attrs?: Attrs | null): void;
}

/**
 * State every logger in the process shares: the OTel logger records go to, the
 * one severity threshold, and the counters `stats()` reports.
 */
export class LoggerCore {
  minSeverity: number;
  filteredRecords = 0;
  childLoggers = 0;
  encodeErrors = 0;
  readonly log: Logger;

  constructor(
    private readonly otel: OtelLogger,
    minSeverity: number,
  ) {
    this.minSeverity = minSeverity;
    this.log = this.makeLogger(null);
  }

  // Bound once so `const { log } = init(...)` and `log.info` both work.
  private makeLogger(bound: Attributes | null): Logger {
    const self = this;
    const at = (severity: number, template: string, args?: Attrs | null, attrs?: Attrs | null): void => {
      self.emit(bound, severity, template, args, attrs);
    };
    return {
      trace: (t, a?, x?) => at(SEV_TRACE, t, a, x),
      debug: (t, a?, x?) => at(SEV_DEBUG, t, a, x),
      info: (t, a?, x?) => at(SEV_INFO, t, a, x),
      warn: (t, a?, x?) => at(SEV_WARN, t, a, x),
      error: (t, a?, x?) => at(SEV_ERROR, t, a, x),
      fatal: (t, a?, x?) => at(SEV_FATAL, t, a, x),
      at: (severity, t, a?, x?) => at(normaliseSeverity(severity), t, a, x),
      child: (fields) => {
        self.childLoggers++;
        const merged: Attributes = bound === null ? {} : { ...bound };
        assign(merged, fields);
        return self.makeLogger(merged);
      },
      isEnabled: (severity) => resolveLevel(severity, SEV_INFO) >= self.minSeverity,
      get level(): number {
        return self.minSeverity;
      },
      expect_: (name, held, attrs?) =>
        at(held ? SEV_INFO : SEV_ERROR, held ? INVARIANT_HELD : INVARIANT_VIOLATED, { [ANOMALY_NAME]: name }, {
          ...(attrs ?? {}),
          [ANOMALY_CLASS]: "invariant",
          [ANOMALY_HELD]: held,
        }),
      checkpoint: (name, attrs?) =>
        at(SEV_INFO, CHECKPOINT, { [ANOMALY_NAME]: name }, { ...(attrs ?? {}), [ANOMALY_CLASS]: "checkpoint" }),
      baseline: (name, value, attrs?) =>
        at(SEV_INFO, BASELINE, { [ANOMALY_NAME]: name, [ANOMALY_VALUE]: value }, {
          ...(attrs ?? {}),
          [ANOMALY_CLASS]: "baseline",
        }),
    };
  }

  /**
   * The whole hot path. It never throws into the caller: a logging call that
   * takes the application down with it is worse than a missing line, so a
   * failure here is counted in `stats().encodeErrors` and nothing else.
   */
  private emit(
    bound: Attributes | null,
    severity: number,
    template: string,
    args?: Attrs | null,
    attrs?: Attrs | null,
  ): void {
    if (severity < this.minSeverity) {
      this.filteredRecords++;
      return;
    }
    try {
      const compiled = compileTemplate(template);
      const out: Attributes = bound === null ? {} : { ...bound };
      let body: string;

      if (compiled.names.length === 0) {
        // No placeholders, so there is nothing to read by name and `args` is an
        // attribute bag instead: `log.info("started", { port })` records `port`.
        body = renderTemplate(compiled, []);
        assign(out, args);
        assign(out, attrs);
      } else {
        // Attributes are applied before the template arguments: the body is
        // already rendered from them, so overwriting one would corrupt the
        // `{OriginalFormat}` re-render.
        assign(out, attrs);
        const values = new Array<WireValue>(compiled.names.length);
        for (let i = 0; i < compiled.names.length; i++) {
          const name = compiled.names[i]!;
          const value = toWire(args == null ? undefined : args[name]);
          values[i] = value;
          out[name] = attributeOf(value);
        }
        body = renderTemplate(compiled, values);
        out[ORIGINAL_FORMAT] = template;
      }

      const failure = firstError(args, attrs);
      if (failure !== null) {
        out[EXC_TYPE] = failure.name;
        out[EXC_MESSAGE] = failure.message;
        if (failure.stack !== undefined) out[EXC_STACKTRACE] = failure.stack;
        if (failure.cause !== undefined && failure.cause !== null) {
          out[EXC_CAUSE] = attributeOf(toWire(failure.cause));
        }
      }

      this.otel.emit({
        severityNumber: severity,
        severityText: severityText(severity),
        body,
        attributes: out,
      });
    } catch {
      this.encodeErrors++;
    }
  }
}

/** Copy a bag of arbitrary values in as OTLP-shaped attributes. */
function assign(target: Attributes, source?: Attrs | null): void {
  if (source == null) return;
  for (const key of Object.keys(source)) target[key] = attributeOf(toWire(source[key]));
}

/**
 * `AttributeValue` in `@opentelemetry/api` predates OTLP's `bytesValue` and
 * does not admit a `Uint8Array`, but the exporter encodes one correctly and the
 * agent stores it as bytes. The cast is the type catching up with the wire.
 */
function attributeOf(value: WireValue): Attributes[string] {
  return value as Attributes[string];
}

/** The first `Error` on the record, which is the one whose context is expanded. */
function firstError(args?: Attrs | null, attrs?: Attrs | null): Error | null {
  for (const bag of [args, attrs]) {
    if (bag == null) continue;
    for (const key of Object.keys(bag)) {
      const v = bag[key];
      if (typeof v === "object" && v !== null && v instanceof Error) return v;
    }
  }
  return null;
}

function normaliseSeverity(severity: number): number {
  if (typeof severity !== "number" || !Number.isFinite(severity)) return SEV_INFO;
  const n = Math.floor(severity);
  return n < SEV_MIN || n > SEV_MAX ? SEV_INFO : n;
}
