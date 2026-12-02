# @logpress/node

Deferred-formatting logging for the [logpress](../../) agent. TypeScript-first,
**zero runtime dependencies**, Node >= 22, CJS and ESM.

A log call does not build a string. It writes a call-site id plus raw typed
argument values into a preallocated buffer and returns; the template text is
sent to the agent once, on first use, and the message is rendered at query
time. That is what keeps the call at ~75 ns on the host application's thread,
and it is also what lets the agent store the template once instead of per line.

```ts
import { init } from "@logpress/node";

const { log, flush, shutdown, stats } = init({ service: "checkout" });

log.info("user {userId} paid {amountCents}", { userId, amountCents });
log.debug("cache {key} {hit}", { key, hit });
log.warn("retrying {attempt} of {max}", { attempt, max });
log.error("charge failed {code} {err}", { code, err });
```

Because the template is a literal and the values are separate, the placeholder
names are visible to the type checker:

```ts
log.info("user {userId} paid {amountCents}", { userId });
//                                           ~~~~~~~~~~
// Property 'amountCents' is missing in type '{ userId: number; }'
```

CommonJS works the same way:

```js
const { init } = require("@logpress/node");
```

## If you want traces too, start with the distro

This package is a logging client. It speaks a private protocol to an agent on
the same host, it has no dependencies, and it is as cheap per call as we know
how to make it. What it does not do is traces, and it does not instrument
anything for you.

[**`@logpress/otel`**](./otel/README.md) does. It is the OpenTelemetry distro:
one install, one call, and a service sends traces *and* logs to logpress with
auto-instrumentation on and the two already joined up.

```sh
npm install @logpress/otel
```

```ts
import { init } from "@logpress/otel";

const { log } = init({ service: "checkout" });

log.info("user {userId} paid {amountCents}", { userId, amountCents });
```

Every log line written while handling a request carries that request's trace id,
so `logpress query --trace-id ...` returns the spans and the log lines together.
Nothing is sampled away: the default trace sample rate is 1.0, because sampling
is how you pay less for storage and this is the backend where that is not the
trade you have to make.

**The API above is this package's API.** `init` returns the same client, `log`
has the same methods with the same types, and the same source compiles against
either — `otel/typecheck/parity.ts` compiles the two surfaces against each other
and `otel/test/api.test.mjs` compares them member by member, so they cannot
drift apart quietly. Choosing between them is an import line, not a rewrite:

- **`@logpress/otel`** if you want traces, auto-instrumentation, or the option of
  sending to a collector instead. It is the one to reach for first.
- **`@logpress/node`** if the agent is on the same host and you want the lowest
  possible cost per log call. Read on for what that is worth.

Neither is required. logpress ingests OTLP from any producer, with no SDK and no
application change.

## What it costs

`bench/call.mjs`, Apple M4 Pro, Node 22.22.2, 1M calls per scenario:

| scenario | mean | p50 | p99 | throughput |
|---|---|---|---|---|
| agent absent (buffer + drop oldest) | 67-78 ns | 42-84 ns | 84-250 ns | ~14 M calls/s |
| mock consumer draining a socket | 63-89 ns | 42-84 ns | 84-292 ns | ~15 M calls/s |
| child logger, two bound fields | 74-84 ns | 42-84 ns | 84-209 ns | ~13 M calls/s |
| the same two fields passed per call | 138-155 ns | 125-167 ns | 167-250 ns | ~7 M calls/s |
| a record below the level threshold | ~6 ns | — | — | ~160 M calls/s |

For reference on the same machine: `performance.now()` alone is ~26 ns (every
record needs a timestamp), building the equivalent template string eagerly is
~25 ns, and `JSON.stringify` of the same two fields is ~85 ns before any I/O
happens at all. Percentiles quantise to the platform's 41.7 ns clock tick and
are measured with a `process.hrtime.bigint()` pair around each call, so treat
the mean as the honest figure and the percentiles as an upper bound.

The last three rows are the argument for `child()`: bound fields are encoded
once, at `child()` time, so carrying them costs a `memcpy` per record rather
than a re-encode — about **1.8x cheaper** than passing the same two fields on
every call. And because nothing is formatted, a level threshold saves only the
encode, not a format pass; see [Levels](#levels-and-guards) for when that is
worth reaching for.

These are microbenchmarks on a machine that has other work on it, so treat the
range as the answer and any single number as an artefact.

Heap growth over the measured loops is ~0 bytes/call: after the first use of a
call site nothing on the log path allocates, child loggers included.

Run it yourself:

```sh
npm run bench          # builds first
node bench/call.mjs 5000000
```

## API

### `init(options): LogpressClient`

Never throws and never blocks, even with no agent running.

| option | default | meaning |
|---|---|---|
| `service` | required | Service name; travels in HELLO. |
| `endpoint` | `LOGPRESS_ENDPOINT`, else `unix:/tmp/logpress.sock` | `unix:/path/to.sock` or `tcp:host:port`. |
| `instanceId` | random UUID | Stable for the process lifetime. |
| `maxBufferBytes` | 8 MiB | Hard bound on buffered records. |
| `maxBufferRecords` | `maxBufferBytes / 48` | Second bound, on record count. |
| `flushIntervalMs` | 100 | Timer flush. |
| `flushHighWaterBytes` | `maxBufferBytes / 4` | Buffer-pressure flush. |
| `maxBatchBytes` | 1 MiB | Largest LOG_BATCH frame (protocol max is 16 MiB). |
| `flushOnExit` | `true` | Best-effort flush on `beforeExit`, `SIGINT`, `SIGTERM`. |
| `autoConnect` | `true` | Connect during `init`. |
| `reconnectInitialMs` / `reconnectMaxMs` | 100 / 30000 | Capped exponential backoff, jittered. |
| `connectTimeoutMs` | 5000 | Abandon a hanging connect. |
| `maxPendingBytes` | 4 MiB | Stop writing when Node has this much queued on the socket. |
| `drainTimeoutMs` | 250 | How long `flush()` and `shutdown()` wait for the socket. |
| `level` | `LOGPRESS_LEVEL`, else `trace` | Lowest severity recorded. A name or a severity number. |
| `onWarn` | `console.warn` | Where the SDK's two diagnostic warnings go. |

Returns `{ log, flush, shutdown, stats, setLevel }`. Destructuring is safe — the
methods are bound.

### `log`

`log.trace`, `log.debug`, `log.info`, `log.warn`, `log.error`, `log.fatal`, and
`log.at(severity, ...)` for an explicit OTel severity number (1-24, anything
else becomes INFO).

```ts
log.info(template, args?, attrs?)
```

- `template` — the message with `{name}` placeholders. Identity of this string
  is the call site: use a literal, not a string built per call. `{{` and `}}`
  are literal braces.
- `args` — an object read by placeholder name, in placeholder order. Keys that
  no placeholder names are ignored; pass those as `attrs`. When the template
  has *no* placeholders there is nothing to read by name, so `args` is taken as
  the attributes instead — `log.info("started", { port })` records `port`.
- `attrs` — optional attributes. Each key is registered once (KEY_REG) and sent
  as a key id plus a tagged value.

### Child loggers

```ts
const log = root.child({ requestId, tenant });
log.info("handled {path} in {ms}", { path, ms });
// -> attributes: requestId, tenant, and nothing repeated at the call site
```

Bound fields are **attributes, not template parameters**. They do not change
`n_args`, they live in the same dense key space as any other attribute, and
they are encoded once — at `child()` time, not per record. Mutating the object
you passed afterwards changes nothing.

Call sites are shared with the parent, which is the part that matters at scale:
ten thousand request-scoped children logging the same line still register one
template and consume one of the 65,536 call-site ids. A child is a few hundred
bytes and a `memcpy` per record.

- `child()` merges over the parent, deepest wins: `a.child({x: 1}).child({x: 2})`
  binds `x = 2`, and `a` is untouched.
- A per-call attribute of the same name overrides the bound one, and is written
  once, not twice.
- Bindings survive a reconnect; their keys are re-registered with everything
  else.

### Errors

An `Error` anywhere in `args` or `attrs` is expanded into OTel exception
attributes, in addition to being rendered where its placeholder sits:

```ts
log.error("charge failed {code} {err}", { code, err });
// message:            charge failed 402 TypeError: card declined
// exception.type:     "TypeError"
// exception.message:  "card declined"
// exception.stacktrace: "TypeError: card declined\n    at charge (...)"
// exception.cause:    present only when `err.cause` is
```

There is no magic key name and no "must be the first argument" rule — the SDK
sees the values before anything is formatted, so it can just look. Only the
first `Error` on a record is expanded, so two of them cannot double the
attribute set.

One honest limitation: `exception.stacktrace` is a wire value like any other,
so it is truncated to **256 bytes** at a UTF-8 boundary — the top few frames,
not the whole trace. Raising that needs a protocol change, not an SDK change.

### Levels and guards

```ts
init({ service: "checkout", level: "info" });   // or LOGPRESS_LEVEL=info
setLevel("debug");                              // at run time, children included
if (log.isEnabled("debug")) log.debug("state {snapshot}", { snapshot: expensive() });
```

Levels are `trace` `debug` `info` `warn` `error` `fatal` `off`, or a severity
number. The default is `trace`: everything is recorded, because a record costs
less than most of the branches you would use to avoid one.

The threshold is the first branch in a log call, before any encoding, so a
filtered record costs ~6 ns instead of ~70. That is worth saying plainly: it is
*not* the usual reason to reach for a guard. In a formatting logger the level
check often happens after the format chain has already run, so `isEnabled`
saves real work; here it saves an encode. **`isEnabled` is worth using only
when constructing the arguments is itself expensive** — a serialisation, a
query, a stack walk. For ordinary values, just log.

### `flush()`, `shutdown()`, `stats()`, `setLevel()`

`flush()` writes what it can and waits briefly for the socket to drain.
`shutdown()` flushes, stops the timers, and closes the socket; it is idempotent
and silences later log calls. `setLevel(level)` moves the threshold for every
logger, children included — there is one number, not a copy per logger.
`stats()` returns a snapshot: connection state, `sites`, `keys`,
`bufferedRecords`, `bufferedBytes`, `droppedRecords`, `sentRecords`,
`sentBatches`, `lastAckedBatchSeq`, `encodeErrors`, `level`, `filteredRecords`,
`childLoggers` and more.

## When it is not working

A telemetry client that fails silently is worse than one that fails loudly, so
the SDK has exactly two things it can tell you and it tells you each once, on
`onWarn`:

- **The agent is unreachable.** Named endpoint, the reason, how much it will
  buffer before dropping, and how to point somewhere else.
- **It is dropping records.** How many, whether the agent is connected (a
  connected-but-slow agent is a different problem from an absent one), which
  option to raise, and where the running count lives.

Both are printed once, ever. Everything else is in `stats()` — start there when
records are missing: `connected` tells you about the socket, `droppedRecords`
about the buffer, `filteredRecords` about the level threshold, and
`sentRecords` versus `lastAckedBatchSeq` about the agent.

## TypeScript

The template is a literal and the values are a separate object, so the compiler
can check one against the other. `log.info("user {userId}", …)` requires a
`userId` key; a typo, a missing key, or a forgotten argument object is a
compile error. Extra keys are still allowed, `{{` is understood as a literal
brace, and values are `unknown` — anything encodes.

A template that is not a literal (built at run time, or typed as `string`)
degrades to unchecked rather than to an error, which is also the case where
call-site identity is not stable and you should not be doing it anyway.

The one thing this rejects that the runtime would accept: an argument object
whose type has no literal keys, such as a `Record<string, unknown>` built
elsewhere. The compiler cannot prove `userId` is in it. Widen with a cast if
you really mean it.

The checking types are exported (`TemplateParams`, `TemplateArgs`, `LogArgs`,
`Attrs`) for wrappers that need to forward a template. `typecheck/fixture.ts`
is the test: every line in it either must compile or is marked
`@ts-expect-error`, so an over-strict change fails the suite as loudly as an
under-strict one.

## How arguments are typed

Per `docs/WIRE.md`:

| JS value | wire tag |
|---|---|
| safe integer | int (`svarint`) |
| any other number | double (8 bytes LE) |
| boolean | bool |
| string | string, truncated to 256 bytes at a UTF-8 boundary |
| `null` / `undefined` / missing key | null |
| `bigint` within ±2^53 | int, otherwise its decimal text |
| `Uint8Array` / `Buffer` | bytes, first 256 |
| `Error` | `String(v)`, plus [exception attributes](#errors) on the record |
| anything else | `String(v)` — a cheap fallback, never `JSON.stringify` |

Truncation never splits a code point: a 4-byte emoji straddling byte 256 is
dropped whole, and lone surrogates become U+FFFD, so the agent always receives
valid UTF-8.

## Behaviour you can rely on

- **The host application comes first.** A log call never throws, never blocks
  and never does I/O. Writes happen on the flush timer, on buffer pressure, and
  at exit.
- **Bounded memory.** The buffer is preallocated and capped by bytes and by
  record count. On overflow the oldest records are dropped and
  `stats().droppedRecords` counts them.
- **One warning per problem, once.** An unreachable agent and a dropping buffer
  each produce a single `console.warn`, then silence, while the SDK reconnects
  with capped exponential backoff. Nothing else is ever printed.
- **No round trip on first use.** A new call site is assigned the next dense
  site id and used immediately; its TEMPLATE_REG is always written before the
  batch that references it.
- **Reconnects re-register.** Site and key ids are scoped to a connection, so a
  reconnect re-sends HELLO and every registration before any batch, and
  `batch_seq` restarts at 1.
- **The SDK never holds the process open.** Its timers and socket are unref'd;
  they are ref'd only for the bounded flush at exit.
- **At-most-once delivery.** Records handed to a socket that then dies are not
  retransmitted. The buffer protects the host application, not the data.

Limits worth knowing: 128 placeholders per call site, 128 attributes per
record, 256 bytes per string, 64 KiB per template, 65,536 call sites and 8,192
attribute keys per process. Everything past those is truncated or counted
(`rejectedSites`, `droppedAttrSets`) rather than raising. The site cap exists
because call sites are keyed by template identity: build the template string
per call and you would otherwise grow that map forever.

A child logger's bound fields count against the 128 attributes per record, and
are capped at 124 so that an exception can always be recorded alongside them.
Over the cap, the caller's own attributes give way first: the exception and the
request context are the parts you cannot reconstruct afterwards.

## Transport

Unix domain socket (named pipe on Windows), default `/tmp/logpress.sock` — one
agent per host serves every process, and the service name travels in HELLO.
Override with `LOGPRESS_ENDPOINT=unix:/run/logpress.sock`, or with the `endpoint`
option, which wins over the environment. A malformed endpoint falls back to the
default instead of throwing.

`tcp:host:port` parses and connects, but an agent refuses an SDK's frames on a
network endpoint and closes the connection: nothing this client sends can prove
where it came from, and the trusted host is what stands in for that proof. Run an
agent on the machine your process is on and let it forward. The `tcp:` form is
kept because the endpoint grammar is the agent's own and a test double may listen
on one.

## Development

```sh
npm install
npm run build     # dist/esm (ESM + .d.ts) and dist/cjs (CommonJS)
npm test          # builds, then node --test
node --test       # if dist/ is already built
npm run bench
```

The suite runs against a mock agent in `testkit/mock-agent.mjs`: an independent
implementation of `docs/WIRE.md` that decodes frames and asserts on the exact
bytes, plus protocol invariants (HELLO first, dense ids, registration before
use, `n_args === n_params`). `test/agent-integration.test.mjs` additionally
drives the real Rust binary when `target/debug/logpress` has been built, and
skips itself when it has not.

`test/types.test.mjs` compiles `typecheck/fixture.ts` with `tsc --noEmit`. The
fixture lives outside `test/` because `node --test` would otherwise try to run
it. It is the meeting point of the two implementations of the template grammar:
`parseTemplate` in `src/frames.ts` reads placeholders at run time,
`TemplateParams<S>` in `src/template.ts` reads them at compile time, and the
same table of cases is asserted against both.

`@logpress/node/internal` exports the encoder, ring buffer and frame decoder for
those tests. It is not covered by semver; do not import it from application code.

## Licence

Apache-2.0, and deliberately not the AGPL the engine carries. This package is a
library you link into your own application, so its licence must not put your
application's licence in question. It talks to the agent over a Unix socket and
links nothing from the engine.

The full text is in [`LICENSE`](LICENSE) beside this file; the whole repository's
layout is in [`LICENSING.md`](https://github.com/logpress/logpress/blob/main/LICENSING.md).
