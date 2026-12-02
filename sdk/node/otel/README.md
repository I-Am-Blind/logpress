# @logpress/otel

The OpenTelemetry distro for [logpress](../../../). One install, one function
call, and a Node service sends traces and logs to logpress with the two already
joined up.

```sh
npm install @logpress/otel
```

```ts
import { init } from "@logpress/otel";

const { log } = init({ service: "checkout" });

log.info("user {userId} paid {amountCents}", { userId, amountCents });
```

That is the whole setup. HTTP, Express, Postgres, Redis and the rest are
instrumented, spans are exported, and every log line written while handling a
request carries that request's trace id, so you can ask logpress for one trace
and get the spans and the log lines together.

On the other side, an agent that is listening:

```sh
logpress run --otlp-listen tcp:127.0.0.1:4318
```

Then:

```sh
logpress query --trace-id 0af7651916cd43dd8448eb211c80319c
```

## This is stock OpenTelemetry

Everything inside is the ordinary OpenTelemetry packages, unmodified: the
`NodeTracerProvider`, the `LoggerProvider`, the OTLP exporters, and
`@opentelemetry/auto-instrumentations-node`. What the record leaves the process
as is OTLP, so it goes through any collector and into any backend.

What this package supplies is the assembly, and the defaults.

## The defaults

| | |
|---|---|
| Trace sampling | **1.0.** Everything. |
| Log level | `trace`. Everything. |
| Log/trace correlation | On. |
| Auto-instrumentation | On. |
| Retention | Everything logpress is given, it keeps. |

The sampling rate is the one worth explaining, because every other tracing SDK
defaults to throwing traces away. They do it because storage is what you pay
for, and the sampler is where you turn the bill down. The reason to run logpress
is that this is not the trade you have to make, so the default here is to keep
everything — and the trace you needed is the one a sampler would have dropped.

You can turn it down (`tracesSampleRate: 0.1`). It is not what this package is
for.

## CommonJS, ESM, and one wrinkle

Auto-instrumentation works by patching modules as they are loaded, so it can
only patch what is loaded *after* `init` runs. In CommonJS that happens by
itself, as long as `init` is called before your `require` calls:

```js
const { init } = require("@logpress/otel");
const { log } = init({ service: "checkout" });

const express = require("express"); // instrumented
```

ESM `import` statements all run before any of your code does, so the same file
written with `import` would load Express too early. Node's own loader hooks fix
it — put `init` in its own file and preload it:

```sh
node --import ./telemetry.mjs ./server.mjs
```

Everything else — logging, correlation, the declared-anomaly helpers — works the
same either way. It is only the automatic instrumentation of third-party
libraries that needs this.

Call `init` once per process. Shutting a client down and starting another cannot
re-instrument modules that are already loaded.

## Writing a log line

A call takes the message template and the values separately:

```ts
log.info("user {userId} paid {amountCents}", { userId, amountCents });
```

They stay separate on the wire. The rendered message goes in the body, so any
collector shows a readable line, and the template travels beside it in the
standard `{OriginalFormat}` attribute with the values as named attributes. That
is what lets logpress store the template once and the values as typed columns
rather than storing a formatted string per line — in the test suite, 200,000
records register **one** template.

Because the template is a literal and the values are a separate object, the
compiler can check one against the other:

```ts
log.info("user {userId} paid {amountCents}", { userId });
//                                           ~~~~~~~~~~
// Property 'amountCents' is missing in type '{ userId: number; }'
```

`log.trace`, `log.debug`, `log.info`, `log.warn`, `log.error`, `log.fatal`, and
`log.at(severity, ...)` for an explicit OTel severity number.

### Attributes and child loggers

```ts
log.info(template, args?, attrs?)

const requestLog = log.child({ requestId, tenant });
requestLog.info("handled {path} in {ms}", { path, ms });
```

`args` supplies the placeholders; keys no placeholder names are ignored, so pass
extra context as `attrs`. When the template has no placeholders there is nothing
to read by name and `args` is taken as the attributes instead:
`log.info("started", { port })` records `port`.

`child()` fields are attributes on every record the child writes, converted once
at `child()` time. A per-call attribute of the same name wins.

### Errors

An `Error` anywhere in `args` or `attrs` is expanded into the OTel exception
attributes, as well as rendering where its placeholder sits:

```ts
log.error("charge failed {code} {err}", { code, err });
// message:              charge failed 402 TypeError: card declined
// exception.type:       "TypeError"
// exception.message:    "card declined"
// exception.stacktrace: the whole stack
// exception.cause:      present only when err.cause is
```

Only the first `Error` on a record is expanded, so two cannot double the
attribute set.

## Declared anomalies

Three calls that let the code say what mattered, instead of leaving a detector
to infer it from text:

```ts
log.expect_("balance.non_negative", balance >= 0, { balance });
log.checkpoint("cart.validated");
log.baseline("cart.items", cart.items.length);
```

- `expect_` is an invariant the code asserts about itself. **Both outcomes are
  recorded**, not only violations, because a violation count with no occurrence
  count is not a rate and cannot be compared with last week's. Holding is INFO;
  violating is ERROR.
- `checkpoint` is a named point on a request's path, so "how far did it get?"
  is a count rather than a reading exercise.
- `baseline` is a value with no fixed threshold, to be compared against its own
  history.

They emit ordinary OTLP log records with reserved attributes under
`logpress.anomaly.`, so any collector accepts them and any backend shows them.
The exact contract is [`docs/ANOMALY-ATTRIBUTES.md`](../../../docs/ANOMALY-ATTRIBUTES.md);
it is normative, and detection is built against it rather than against this
package.

## `init(options)`

Only `service` is required. `init` never throws — a bad endpoint, an absent
agent or a malformed option leaves a working client that says what it did.

| option | default | meaning |
|---|---|---|
| `service` | required | Becomes the `service.name` resource attribute. |
| `endpoint` | `LOGPRESS_ENDPOINT`, else `OTEL_EXPORTER_OTLP_ENDPOINT`, else `http://localhost:4318` | OTLP/HTTP base URL, no signal path. The agent's own `tcp:host:port` spelling is accepted, so whatever you passed to `--otlp-listen` pastes in. |
| `instanceId` | random UUID | Becomes `service.instance.id`. |
| `level` | `LOGPRESS_LEVEL`, else `trace` | Lowest severity recorded. A name or a severity number. |
| `tracesSampleRate` | `1.0` | Fraction of traces kept. |
| `traces` / `logs` | `true` | Collect each signal. |
| `instrumentations` | `true` | Auto-instrumentation. Pass an array to choose your own, `false` for none. |
| `resourceAttributes` | `{}` | Extra attributes on every record and span. |
| `headers` | `{}` | Extra HTTP headers on every OTLP request. |
| `flushIntervalMs` | 200 | Timer flush. |
| `maxBufferRecords` | 32,768 | Hard bound on queued records, per signal. |
| `maxBatchRecords` | 4,096 | Largest single export. |
| `maxConcurrentExports` | 16 | Exports in flight, per signal. |
| `drainTimeoutMs` | 5,000 | How long `flush()` and `shutdown()` wait. |
| `flushOnExit` | `true` | Best-effort flush on `beforeExit`, `SIGINT`, `SIGTERM`. |
| `onWarn` | `console.warn` | Where the diagnostic warnings go. |

Returns `{ log, flush, shutdown, stats, setLevel }`. Destructuring is safe — the
methods are bound.

## Nothing is dropped quietly

OpenTelemetry JS ships batch processors that discard records when their queue is
full and say nothing about it. That is not a hypothetical: a benchmark in this
repository once reported a compression ratio computed over 18,432 of 200,000
records, the other 181,568 having disappeared inside the Node process while
logpress's own drop counter correctly read zero. They never reached it.

So the queue in front of each exporter is this package's own:

- bounded by record count, not unbounded;
- when it is full the **oldest** record is dropped, never the newest, because
  the newest is the one describing whatever is going wrong right now;
- every drop is counted in `stats().droppedRecords` and the first one warns;
- export failures are counted and named separately, so a queue draining into a
  wall looks different from one that is keeping up.

`stats()` reports `connected`, `lastError`, `bufferedRecords`,
`droppedRecords`, `sentRecords`, `sentBatches`, `exportFailures`, the same five
for spans, plus `level`, `filteredRecords`, `encodeErrors` and `childLoggers`.
Start there when records are missing: `droppedRecords` is the queue,
`filteredRecords` is the level threshold, `exportFailures` is the network, and
`connected` is whether the last export was accepted.

There are two warnings and each is printed once, ever: the queue is dropping,
and the endpoint cannot be reached. Both name the option that changes the
outcome. Nothing else is ever printed.

### The one thing a bounded queue cannot do

Exporting needs a turn of the event loop. A loop that emits a large burst
without ever yielding — a bulk import, a migration script — outruns any queue,
because nothing can drain while it runs. That is a fact about Node rather than
about this package, and the counter is how you find out instead of discovering
it later as missing data.

A service that emits while serving requests never comes near it. A bulk producer
that does can read the gauge and wait:

```ts
if (client.stats().bufferedRecords > 16_000) await client.flush();
```

For scale: emitting 200,000 records at roughly 600,000 a second, the suite
asserts 200,000 sent and exactly 200,000 stored, none dropped. At
`maxConcurrentExports: 8` the same burst lost 3,684 — counted and warned, but
lost — which is why the default is 16. Every OTLP response waits on the agent's
fsync, so the number of exports in flight is what decides how fast the queue
drains.

## Which package

- **`@logpress/otel`** — you want traces, or you want auto-instrumentation, or
  you want to send to a collector as well. This one.
- **[`@logpress/node`](../README.md)** — you want the lowest possible cost per
  log call and the agent is on the same host. It has no dependencies, defers all
  formatting to query time, and costs about 75 ns a call over a unix socket.

The public API is the same on purpose: `init(...)` returns the same client, and
`log` has the same methods with the same types. Moving between them is an import
change. `typecheck/parity.ts` compiles the two surfaces against each other and
`test/api.test.mjs` compares them member by member at run time, so they cannot
drift apart quietly.

Neither is a prerequisite for the other, and neither is required at all: logpress
ingests OTLP from any producer.

## Development

```sh
npm install
npm run build     # dist/esm (ESM + types) and dist/cjs (CommonJS)
npm test          # builds, then node --test
```

The suite decodes what it is sent. `testkit/otlp-collector.mjs` is an
independent OTLP reader — its own protobuf parser, importing none of the
OpenTelemetry packages — so a change in how they serialise shows up as a failing
decode rather than as a test that agrees with itself.

`test/agent-integration.test.mjs` and `test/getting-started.test.cjs` drive the
real Rust binary and skip themselves when it has not been built.
`test/getting-started.test.cjs` is the README's first claim as a test: one
install, one call, an ordinary HTTP handler, and then the trace and its log
lines read back out of the store.

## Licence

Apache-2.0, and deliberately not the AGPL the engine carries. This package is a
library you link into your own application, so its licence must not put your
application's licence in question. It talks to the agent over a Unix socket and
links nothing from the engine.

The full text is in [`LICENSE`](LICENSE) beside this file; the whole repository's
layout is in [`LICENSING.md`](https://github.com/logpress/logpress/blob/main/LICENSING.md).
