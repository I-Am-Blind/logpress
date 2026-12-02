# The query API

`logpress query --json`, over HTTP.

The body of a successful response is byte-for-byte what the CLI prints on
stdout. That is the whole design: one parser has to work against a file, a pipe
and a socket, so anything that reads `logpress query --json > out.ndjson` reads
this too, unchanged.

It is a separate listener from OTLP ingest, and it can even be a separate
process: a query opens the store read-only and takes no writer lock, so a query
server and a running agent can share one data directory.

## Configuring it

Eight keys, all under `[query]`, all documented in `docs/CONFIGURATION.md`:

```toml
[query]
threads = 0                                # 0 means one per available core
listen = "unix:/tmp/logpress-query.sock"   # or tcp:host:port
auth_token_file = "/etc/logpress/query.token"
max_concurrent = 4
max_blocks_scanned = 4096
result_cache = true
result_cache_max_bytes = 268435456         # 256 MiB
cors_allow_origin = "https://logs.example.com"   # unset by default
```

Five of those configure the listener; `threads` is the read path's own lever,
and the other two are the result cache, which keeps each sealed block's answer
to a question so a dashboard re-asking it on a timer reads no block.

The default is a Unix socket with no credential, where filesystem permissions
are the access control. **Binding a `tcp:` address without `auth_token_file` is
refused at startup**, because a query returns every stored log line and an
unauthenticated port that does that is not something anyone should reach by
leaving a key out.

There is no TLS. Put the API behind a reverse proxy that terminates it. See
`SECURITY.md`.

## Authenticating

When `auth_token_file` is set, every request must carry the file's contents,
with surrounding whitespace trimmed:

```
Authorization: Bearer <token>
```

Anything else is `401` with a `WWW-Authenticate: Bearer` header, and nothing is
read from the store. One route is exempt — `GET /healthz`, and only that method
on that path; see [Health, readiness and metrics](#health-readiness-and-metrics)
for why.

### Minting the token

```
$ logpress auth token /etc/logpress/query.token
token  4f0d…

Written to /etc/logpress/query.token with mode 0600.
```

256 bits from the operating system, hex so that nothing between here and the
header can quote, wrap or case-fold it. With no path given it writes to
`query.auth_token_file`, and with neither it says so rather than guessing.

**It refuses to overwrite.** If the file is already there the command fails and
changes nothing, because replacing a token silently starts refusing whatever was
presenting the old one and there is no copy here to put back. Remove the file
yourself if that is what you meant.

Unlike `logpress auth add`, the token **is** stored — in the file the server
reads, because this is a bearer scheme and the string a client sends is the
same bytes the server compares against. So the file is the credential: `0600` at
creation, and anyone who can read it holds the whole corpus.

The server reads it once, at startup. Restart it after changing the file.

Nothing forces you to use this command; a token you wrote yourself still works.
What it buys is that the token's strength stops being whatever you thought of
at the time, which is the thing the throttle below can only partly cover for.

### Guessing at it is not free

A wrong or missing token is counted against the peer's address — the address
alone, without the port, since every attempt arrives on a new connection.

| consecutive failures from one address | the next attempt waits |
|---|---|
| 1–3 | nothing |
| 4 | 250 ms |
| 5, 6, 7, 8 | 500 ms, 1 s, 2 s, 4 s |
| 9 and beyond | 8 s |

Three free, so a typo, a stale token in a script and one probe all cost nothing.
After that it doubles to a cap of eight seconds, which is the interval one
address is then limited to. **A single success clears the address completely**,
so an operator who fumbles a paste and then gets it right pays nothing beyond
the one wait.

It is a delay and never a lockout, deliberately. A rule that refused an address
for good after N failures would let anything that can send packets through your
address lock you out of your own logs — and behind the reverse proxy this API is
documented to run behind, *every* client shares one address.

The wait happens **before** the token is compared, not after it fails, which is
the only ordering that limits a guess rate: a penalty applied afterwards is one
every parallel guess has already escaped. The cost of that ordering is that a
client holding the *right* token from a penalised address waits too — bounded by
the same eight seconds, and ended for good by that client's first success.

An address whose queue is already more than one full penalty deep gets `429`
with `Retry-After: 8` immediately rather than being parked, so a flood costs the
sender a refusal per packet instead of costing the server a connection slot.

Every refusal is one `warn` line naming the address and the running count, which
is what makes a fumbled paste distinguishable from a campaign. The 429s are
`debug`, because a line per packet of a flood is a second denial of service
pointed at the disk.

**Only network peers are counted.** A `unix:` endpoint is not throttled, for the
same reason it is allowed to carry no token at all: filesystem permissions are
the access control there, and every Unix peer would otherwise share one counter
— so one hostile local process could delay every legitimate local client, which
is a denial of service bought for no security.

## From a browser

A page cannot reach this API until `query.cors_allow_origin` names the origin it
is served from:

```toml
[query]
cors_allow_origin = "https://logs.example.com"   # or "*" for any origin
```

**Unset is the default and sends no CORS headers at all.** That is a decision.
A query returns every stored log line, the supported deployment puts a reverse
proxy in front — one that may be adding the `Authorization` header itself — and
under a wildcard origin in that deployment any page the operator visits can read
the whole corpus out of their browser. Something that large should not arrive
because a key was left out.

One origin, not a list. The value is sent back verbatim, so nothing has to read
the request's `Origin`, decide whether it matches, and get `Vary` right. A
deployment serving two origins already has the reverse proxy the TLS story
requires, and that is where the second one belongs.

With an origin set:

* `OPTIONS` on any path is a `200` carrying `Access-Control-Allow-Origin`,
  `Access-Control-Allow-Methods: GET, POST, OPTIONS`,
  `Access-Control-Allow-Headers: Authorization, Content-Type`,
  `Access-Control-Max-Age: 600` and `Allow: GET, POST, OPTIONS`.
* Every other response — the streamed rows, and every `4xx` and `5xx` — carries
  `Access-Control-Allow-Origin` as well. A browser will not let a page read a
  cross-origin response that lacks it, not even to see the status, and these
  error bodies are sentences naming what was wrong.

**The preflight is answered before the credential is checked**, and that is the
only ordering that works: a preflight by definition carries no `Authorization`
header — it exists to ask whether one may be sent — so behind the check it is a
`401`, and a browser reports that as a failed preflight and never sends the real
request. It is also safe there for the same reason the credential check sits
where it does, above the body read: a preflight has no body, so answering one
reads nothing. An unauthenticated caller still cannot make the agent read a body
or a block.

With no origin set, `OPTIONS` is still answered — a `200` with `Allow` and a
body naming the key — so a failed preflight in a devtools network pane says what
to do about it. Without the CORS headers the browser refuses, which is the
point.

`curl` and the SDK send no `Origin` and are unaffected either way.

## Asking a question

Three endpoints. The parameter names are the flags of `logpress query`, so
anything you know from the CLI transfers.

### `GET /v1/query?…`

```
GET /v1/query?since=2h&contains=timeout&min_severity=17&limit=50
```

| parameter | means | default |
|---|---|---|
| `since` | lower bound: `15m`, `2h`, `7d`, or an RFC 3339 time (see [Times](#times)) | `24h` |
| `until` | upper bound, same forms | now |
| `contains` | case-sensitive substring of the rendered body | — |
| `service` | only events whose resource carries this `service.name` | — |
| `host` | only events whose resource claims this `host.name` | — |
| `min_severity` | OTel severity number: 9 INFO, 13 WARN, 17 ERROR | — |
| `trace_id` | 32 hex characters; dashes ignored | — |
| `order` | `asc` or `desc` | `asc` |
| `histogram` | bucket width: `30s`, `1m`, `5m`, `1h`, `1d` (see [Histogram buckets](#histogram-buckets)) | — |
| `group_by` | `template`, `service`, `host` or `severity` | — |
| `limit` | stop after this many rows | `100` |
| `skip_corrupt` | answer around a block that cannot be read | `0` |
| `cursor` | page: `start`, or the `_cursor` of an earlier page | — |

An empty value means "not given", so a UI that sends every filter on every
request can leave the unused ones blank.

`cursor` is the one parameter with no CLI flag, and it could not have one: a
cursor is the state of a conversation, and `logpress query` has no conversation
— it is one command that prints one answer, and a shell redirect is how you get
all of it. See [Paging](#paging).

The query string is percent-decoded and **`+` is a literal plus, not a space**.
Write a space as `%20`. Substrings of log lines contain plus signs, and turning
one into a space would quietly return the wrong lines — and it is also what
lets `since=2026-08-19T14:00:00+02:00` mean what it says.

An unknown parameter is a `400` that names it. So is a repeated one.

### Times

`since` and `until` take either a relative age — `15m`, `2h`, `7d`, counted back
from the moment the request is answered — or an absolute RFC 3339 time.

**An absolute time with no zone offset is UTC.** That is a decision and not an
accident of the parser: the store holds unix nanoseconds, every timestamp in
every answer is printed in UTC with a `Z`, retention is a UTC day, and `2h` is
counted on a clock with no zone at all. If a bare time meant the caller's local
one, the same request would name two different windows from two machines, a
`since` copied out of a result row would move by the reader's offset, and a
window pinned across pages would stop being pinned twice a year. So write `Z`,
or write nothing, and get the same window either way.

**A zone offset is honoured.** `Z`, `z`, `+HH:MM` and `-HH:MM` all work, as does
the `+HHMM` that `date +%z` emits. These four name the same instant:

```
since=2026-08-19T12:00:00Z
since=2026-08-19T12:00:00
since=2026-08-19T14:00:00+02:00
since=2026-08-19T04:00:00-08:00
```

A fractional second may sit in front of the offset, to the nanosecond:
`2026-08-19T14:00:00.123456789+02:00`. Anything finer is dropped.

**Anything else is a `400`.** A tail that is not a zone offset — `Zulu`, a bare
`+02`, an hour past 23 — is refused rather than ignored, and the message names
the problem. This is not fussiness for its own sake: until it was fixed, an
offset was read and thrown away, so `since=2026-08-19T14:00:00+02:00` was
answered as though it said `14:00:00Z` and the caller got two hours of the wrong
data, or an empty page that reads as "there were no logs then".

### Histogram buckets

Buckets sit on the clock. A bucket of width `w` covers
`[floor(t / w) * w, floor(t / w) * w + w)` in UTC epoch time, whatever `since`
is, and its `t` is that aligned start: `histogram=5m` buckets at `:00`, `:05`,
`:10` and so on, and two windows that overlap put a row in the same bucket. A
width that does not divide an hour or a day, such as `7m`, still starts every
bucket on a multiple of `w` counted from the epoch.

**The first and last buckets can be partial.** They are clipped to
`[since, until]`, so with `since=09:13:20` and `histogram=1m` the first bucket
is labelled `09:13:00` and counts only the rows from `09:13:20` on.

### `POST /v1/query`

The same query as a JSON object, for a `contains` too long or too awkward for a
URL:

```
POST /v1/query
Content-Type: application/json

{"since": "2h", "contains": "connection reset by peer", "limit": 50}
```

Same field names, same defaults. `min_severity` and `limit` are numbers,
`skip_corrupt` is a boolean, everything else is a string. An unknown field is a
`400` that names it. An empty body means the same as no parameters at all.

### `POST /v1/aggregate`

One object and no rows: the counts for a histogram, a group-by, or both. It
takes the same body as `POST /v1/query` and must include `histogram`,
`group_by`, or both, otherwise it is a `400`.

It is a separate path rather than a flag so that it can carry its own cost
bound, and later its own scope.

## Reading the answer

`Content-Type: application/x-ndjson`, `Transfer-Encoding: chunked`. One JSON
object per line, written as the scan finds them — there is no `Content-Length`,
because computing one would mean holding every row until the last was found.

A row:

```json
{"time":"2026-08-19T09:14:02.317Z","severity":"ERROR","severity_number":17,"body":"upstream timed out","trace_id":"5b8efff798038103d269b633813fc60c"}
```

`trace_id`, `span_id` and `host` are present only when the event has them.

If — and only if — you asked for a histogram or a group-by, one last line
carries the counts:

```json
{"_summary":{"v":1,"matched":1694,"emitted":5,"scanned":24000,"blocks_decoded":48,"blocks_from_cache":0,"blocks_pruned":0,"elapsed_ms":41.2,"first_result_ms":3.1,"bucket_ns":1000000000,"histogram":[{"t":"2026-08-19T09:14:00.000Z","n":37}],"groups":[{"key":"ERROR","n":1694}]}}
```

A reader that only wants rows skips it on the `_summary` key. This is exactly
the CLI's rule, not a variation on it.

### `skip_corrupt`, and the `_partial` line

A block whose stored bytes do not decode fails every query whose range touches
it. That is the default and it is deliberate: **a query that silently skips
data is worse than one that fails**, because a short answer and a whole one
look identical to whoever reads them, and the reader draws the same conclusion
from both.

`skip_corrupt=1` says you would rather have the rest. The scan then passes over
each block it cannot read, and the answer carries one extra line saying so:

```json
{"_partial":{"blocks_skipped":1,"reason":"decoding block 412: corrupt block: block checksum is 0x…, the trailer states 0x…"}}
```

Written before `_summary`, because it says the counts in it are short. The
`reason` names the first block only; the agent logs every one of them at
`warn`, and `logpress reindex` decodes the whole store, which is how to find
the rest of the damage.

Three rules worth relying on:

* **A whole answer carries no `_partial`.** The presence of the line is the
  signal, exactly as the presence of `_summary` is; a healthy store answers byte
  for byte what it answered before this parameter existed, with or without it.
* **`_partial` is not reachable without asking for it.** A client that never
  sends `skip_corrupt` will never see the line, so nothing that parses this API
  today has to change.
* **It is permission to lose one block, not permission to answer with whatever
  is readable.** It applies to a block's own bytes and to nothing else: a day
  file that will not open, a template table that will not load, a store that is
  not there are all still errors, because none of them is one block.

`_cursor` still appears on a partial page and it is still safe to follow. The
hole has been declared, and the rows either side of it are in block order like
any others — unlike a page that ended in `_error`, where the failure may be the
block that would not decode and stepping over it would be an undeclared hole.

The count can under-report on one shape of query. A `--contains` needle is
tested against a block's string columns before the block is decoded, and that
test does not verify the block's checksum — so a block damaged outside those
columns can be ruled out as "cannot contain the needle" and never reach the
decode that would have noticed. It is counted as pruned rather than as skipped.
Verifying every probed block would mean reading every byte of it, which is the
cost the probe exists to avoid.

### `v`: what shape the summary is in

`v` is the first field and it names the object's shape. It exists because two
of the other fields changed under clients with nothing said: `blocks_from_cache`
appeared on 2026-08-23, and three and a half hours later the rule for whether
the line is emitted at all changed. A client had no way to ask what it was
holding.

| `v` | the shape |
|---|---|
| *absent* | every release before this field, up to and including the one that added CORS |
| `1` | `matched`, `emitted`, `scanned`, `blocks_decoded`, `blocks_from_cache`, `blocks_pruned`, `elapsed_ms`, `first_result_ms`, `bucket_ns`, `histogram`, `groups` |

**It is bumped on any change to the object, a new field included.** That is
stricter than the usual rule, and it is the strict one because the change that
prompted this was an addition. So **test `v >= N`** for the field you want, and
read a `v` higher than you know about as "this may carry more than I expect",
not as an error.

`v` says nothing about whether the line appears. That is a separate signal and
the paragraphs below are what it means; a version number inside the object is
not a reason to start emitting the object unasked.

This stays conditional on purpose. Making the line unconditional was considered
as a way to hand every caller the counters unasked, and it would cost more than
it gives — see the paragraph below on what the line's presence means, and every
NDJSON reader already written. `logpress query` prints a one-line cost summary
on **stderr** for every query instead, where nothing has a contract; over HTTP,
ask for a histogram or a `group_by` and the counters come with the answer.

**An aggregate that matched nothing still gets its line**, with the counts at
zero and `histogram` and `groups` empty. It used to get an empty body, which is
byte for byte what a row query returns when nothing matched, so a caller could
not tell a real zero from a request whose aggregate had been dropped — and a
real zero is what an alert rule gets on every quiet tick. A plain row query
still returns rows and nothing else, so the presence of the line is what marks
an aggregate.

**`matched`, `histogram` and `groups` are the answer. Everything else in there
describes the work**, and is expected to differ between two runs of the same
query — `elapsed_ms` always has, and `blocks_decoded` and `blocks_from_cache`
now do too, because a repeated query is served from the result cache and reads
no block. See [`CONFIGURATION.md`](CONFIGURATION.md#the-result-cache): a hit is
provably the same answer as a rescan, because a sealed block never changes and
the block is part of the key. So a client may diff the answer between two calls
and must not diff the counters.

## Paging

Send `cursor=start` with the first page, then send back the value of the
`_cursor` line each answer ends with. When an answer has no `_cursor` line, you
have the whole result.

```
GET /v1/query?since=2026-08-19T00:00:00Z&until=2026-08-20T00:00:00Z&limit=500&cursor=start
  → 500 rows
  → {"_cursor":"v1:9f3a2b1c4d5e6f70:20260819:412:37"}

GET /v1/query?since=…&until=…&limit=500&cursor=v1:9f3a2b1c4d5e6f70:20260819:412:37
  → 500 rows
  → {"_cursor":"v1:9f3a2b1c4d5e6f70:20260819:418:112"}

…until an answer ends without one.
```

**Pin the window.** Send the same absolute `since` and `until` with every page.
`since=24h` resolves against the clock, so it is a different window on every
request — your result set would be moving underneath you between pages, and the
cursor would be resuming at an offset into an answer that is no longer the one
it came from. A cursor is bound to the query it was issued for and a mismatch
is a `400` that says this.

**It is opt-in, and that is on purpose.** Without `cursor` the answer is rows
and nothing else, exactly as it always was. A `_cursor` line arriving unasked
would break every reader written against that promise.

**A cursor is not a timestamp**, and could not be. Rows come back in block
order and then in arrival order inside a block, and blocks overlap in time: a
collector reseals many forwarders' events, so two blocks can both hold
`09:14:02`. "Everything after 09:14:02.317" would skip or repeat the overlap. So
a cursor names the day file, the block in it, and which row of that block's
contribution you last saw — which is what `v1:<check>:<day>:<block>:<row>` is.
The check value binds it to the filters and the window; the rest is readable on
purpose, so an operator looking at a request log can see where a client is
stuck. Do not construct one: send back what you were given.

**What you may change between pages:** `limit`. That is all. It decides how
many rows a page holds and not which rows a block contributes, so it is not
part of what the cursor is bound to.

### When the cursor's block is gone

```
410 Gone

cursor="v1:…:20260819:412:37" names a block that is no longer in the store.
Retention deletes whole days and compaction replaces blocks with merged ones
under new ids, so a cursor does not outlive the data it points into. …
```

This is ordinary rather than exotic — anything with a human in it pages slowly
enough to meet it — and it is a refusal rather than a page because every other
answer is a lie. Resuming from the start of the range repeats rows the client
has already shown; resuming from nowhere returns an empty page it reads as the
end of the data. Neither leaves a mark. Ask again without a cursor.

### Not with a histogram or a group-by

`cursor` together with `histogram` or `group_by` is a `400`, and so is `cursor`
on `POST /v1/aggregate`. An aggregate counts the whole range and shows a sample
of it: those rows are merged out of every block that contributed one and capped
by what was left of the page, so there is no "the row after that one" for a
second request to find.

A UI that wants both asks once with the aggregate to draw its chart, and pages
with the same filters and no aggregate after that. The counts do not move as it
pages, so there is nothing to re-fetch.

### What it costs

A page skips the blocks it has already shown on their index rows alone —
`scan_blocks_lazy` leaves each payload behind a closure nobody has to call — and
serves the blocks after the resume point from the result cache like any other
query. The one block a cursor points *into* is the exception: a stored answer
holds at most `limit` rows, so a block with more than a page's worth in it has
only its first page stored and cannot serve a resume. That block is decoded.

So: **one block decode per page**, and none at all when the cursor sits on a
block whose whole contribution is shorter than the page — which at a modest
ingest rate is most of them, since `storage.block_max_age_ms` seals on time as
well as on `storage.block_events`. A larger `limit` amortises the one decode
over more rows.

## When something goes wrong

Say this out loud, because a client that gets it wrong reads a truncated answer
as a complete one:

* **Before the first byte**, an error is an HTTP status with a sentence:
  `400` for a request that cannot be understood, `401` for a credential, `410`
  for a cursor whose block is gone, `422` for a query that is refused as too
  expensive, `503` for a server that is busy or stopping, `500` for anything
  else.
* **After the first byte**, the status has already been sent, so an error is a
  final line:

  ```json
  {"_error":"decoding block 412: ..."}
  ```

So: rows, no `_error`, and a body that ends cleanly means you have the whole
answer. Anything else does not.

A page that ended in `_error` carries no `_cursor`, and there is nothing to
resume past: the error may be the block that would not decode, and stepping
over it is the silent hole the cursor exists to prevent. Ask for that page
again — or, if the block really is unreadable and you want the rest of the
range anyway, ask with
[`skip_corrupt=1`](#skip_corrupt-and-the-_partial-line), which turns the hole
from a silent one into a declared one.

## What bounds a query

`max_concurrent` queries run at once. A request that arrives with every slot
taken waits, and after five seconds gets a `503` with `Retry-After: 1`.

`max_blocks_scanned` refuses a query whose time range covers more blocks than
that, with a `422` naming the key and its value:

```
this query covers 9142 blocks and query.max_blocks_scanned is 4096;
narrow the range with since and until, or raise query.max_blocks_scanned
```

The count comes from the block index and reads no block payloads, so the
refusal costs nothing.

Hanging up is a valid way to cancel. The scan stops within one block of the
socket closing, so a client that has seen enough should just close the
connection.

## Health, readiness and metrics

Three `GET` routes that are not queries, so a supervisor, a load balancer and a
scraper can each get their answer without a shell on the box. Two of them are
behind the bearer token and one is not; see
[the credential](#the-credential-applies-to-two-of-the-three) below.

| route | 200 means | body |
|---|---|---|
| `/healthz` | this process is running | `alive` |
| `/readyz` | a query sent here now would be answered | `ready` |
| `/metrics` | the store was read | Prometheus text, `version=0.0.4` |

**Read this before you wire a probe to one.** These live on the query API, and
the query API is not part of `logpress run` — `logpress query-server` is its own
process, deliberately, because a query takes no writer lock. So `/healthz` here
is the liveness of the query server and **not of the ingest agent**. Nothing on
this port can tell you the writer thread is still turning; a probe here reads
green over an agent that has stored nothing for a day. The agent has its own
port for that question and it is
[below](#the-agents-own-probe-is-a-different-port).

What survives the process boundary is the numbers. The writer publishes its
counters into `meta.db` every `ingest.fsync_interval_ms`, and `/metrics` reads
them back out through the same `Store::stats` that `logpress stats` prints — so
a scrape of the query server does report the agent's ingest counters, on the
store's own freshness, from either process.

`/healthz` touches no file and takes no lock. That is the point: a liveness
probe that read the store would turn a full disk into a kill and a restart
loop, which is worse than the outage it was watching for. `/readyz` is where a
dependency belongs, and the one it checks is the one every query begins with —
opening the data directory read-only. It answers `503` with `Retry-After: 5`
and a sentence naming the directory, which covers a `server.data_dir` pointing
at the wrong place, permissions the service account does not have, and a
`meta.db` SQLite will not open. A directory with no store in it yet is **not**
ready, on purpose: every query against it would fail.

### The agent's own probe is a different port

`logpress run` serves the same three route names, for its own process, when it
is given `--probe-listen` (or `LOGPRESS_PROBE_LISTEN`):

```
logpress run --probe-listen tcp:127.0.0.1:9110
```

Off unless you ask for it, the same as `--otlp-listen`: an agent that opened a
port it did not open before is a collision an upgrade finds on somebody's host,
and this is the one port that would take down the agent it was added to watch.
There is no `[server]` key for it yet — see `crates/agent/src/main.rs` at the
`Cmd::Run` arm.

| route | 200 means | 503 means |
|---|---|---|
| `/healthz` | the writer thread answered within 30s | it has not; restart this process |
| `/readyz` | the writer is under 5s behind its queue | it is further behind; stop sending records here |
| `/metrics` | — | — |

**What it actually observes.** Not that the HTTP server is up — a probe that
reports healthy because its own listener is alive converts an outage into a
silent one. A background task puts an empty OTLP export through the writer's own
queue once a second and waits for the answer. Every record this agent stores
arrives through that one channel, so a completed round trip means the writer has
drained everything queued ahead of the marker; there is no state in which that
is green and records are not moving. The time it takes is the writer's queue
latency and is reported as well, so the signal degrades before it fails.

The marker touches no file. `Writer::handle_otlp` answers an empty export
before the write-ahead log and before the store, which is what makes this probe
survive the condition it most needs to report: a full disk breaks every channel
that goes through `meta.db`, and this one does not go through it.

**Liveness and readiness are answering different questions**, and the split is
the same one this page makes for the query server. `/healthz` fails only after
30 seconds without an answer, because a wedged writer thread is what a restart
fixes. A **full disk is not** — the writer keeps turning and `write_block`
fails fast — so a full disk leaves `/healthz` green on purpose, and shows up as
`logpress_data_dir_free_bytes` falling and, if you are shipping the agent's own
logs, the `stalled_secs` field on its `error` lines. `/readyz` fails at 5
seconds, which is when an OTLP exporter would start being told to retry anyway.

**The series.** All of them are this process's own memory except the last,
which is a `statvfs`. The store's figures are deliberately not repeated here:
they come out of `meta.db`, and putting a store read on this port would break
it under exactly the conditions it exists to report.

| metric | type | |
|---|---|---|
| `logpress_writer_progress_total` | counter | round trips completed. **A flat rate is the alert**, whatever else is green |
| `logpress_writer_progress_age_seconds` | gauge | since the writer last answered |
| `logpress_writer_roundtrip_seconds` | gauge | the writer's queue latency |
| `logpress_agent_uptime_seconds` | gauge | |
| `logpress_data_dir_free_bytes` | gauge | absent, not zero, if `statvfs` fails |
| `logpress_build_info{version="…"}` | gauge | always `1` |

**No credential.** There is none in `logpress run` to inherit — the token on
this page is the query server's — so bind the probe to loopback or to the
interface your supervisor is on. `SECURITY.md` has the paragraph.

Scrape both ports if you run both processes. They answer about different things
and neither substitutes for the other.

### The credential applies to two of the three

`/readyz` and `/metrics` are behind the same bearer token as `/v1/query`, so a
readiness probe carries a header:

```yaml
readinessProbe:
  httpGet:
    path: /readyz
    port: 8443
    httpHeaders:
      - name: Authorization
        value: Bearer <token>
```

**`GET /healthz` is not**, and that is the one exemption in this server. Three
reasons, and the third is the one that decided it:

* **It discloses nothing.** The body is the fixed string `alive` and the handler
  touches no file and takes no lock, so a 200 says only that a process is
  listening and its runtime is still turning — which anyone who completed the
  TCP handshake to ask already knew. The `401` it used to answer with was itself
  a sentence naming `Authorization: Bearer`, so the service was already
  identifying itself to an unauthenticated caller. There was no fact behind this
  route being kept.
* **The workaround was worse than the hole.** Kubernetes carries a probe header
  as a literal `value:` in the pod spec — `httpHeaders` has no `valueFrom` — so
  the documented way to probe this was to write the query token into a manifest.
  That is the one place this project's own posture says a credential must not go:
  `auth_token_file` exists so the token is not in a config file people commit.
* **A liveness probe must not be able to fail on a credential.** A rotated,
  unreadable or mistyped token would have turned a process that was answering
  queries perfectly well into a kill and a restart loop. That is the same
  argument `/healthz` already makes for not reading the store — a liveness probe
  that can fail for a reason a restart does not fix is worse than the outage it
  was watching for — carried one step further out.

So:

```yaml
livenessProbe:
  httpGet:
    path: /healthz
    port: 8443
```

`/readyz` keeps the credential because a readiness probe failing on a bad
credential is the *correct* response: it takes an instance whose token is wrong
out of a load balancer rather than restarting it. `/metrics` keeps it because it
reports how much a fleet logs and how much of it `[capture]` deleted.

The exemption is one method on one path. `POST /healthz` meets the credential
like anything else, and an unauthenticated probe never reaches the credential so
it never builds a failure count against the node running it. A probe that does
carry the header is still answered normally, so nothing already deployed breaks.

On a `unix:` endpoint there is no token to carry, and filesystem permissions are
the access control as usual.

### What a scrape costs

`Store::stats` opens a read-only connection per day file and aggregates that
day's `blocks` table, so a thirty-day store is thirty file opens. A rendered
body is therefore reused for `storage.block_max_age_ms` — the interval on which
a quiet store's figures can change at all, since nothing enters `blocks` until a
block seals. Scrape as often as you like; the store is read at most that often.
A busy store seals faster and its figures are then up to one window behind,
which is not a distinction that survives a `rate()` over a minute.

### The series

`logpress_build_info{version="…"}` is `1`, and `logpress_store_present` is `0`
for a data directory nothing has been ingested into yet — a value rather than an
absent series, because "nothing has arrived" is exactly the condition worth an
alert on a collector.

Everything the store holds is a **gauge**: `logpress_store_blocks`, `_events`,
`_raw_bytes`, `_block_bytes`, `_db_bytes`, `_cache_bytes`, `_day_files`,
`_templates`, `_attr_keys`, `_global_dict_entries`. Not counters, because
retention deletes whole day files and every one of these goes down; a scraper
told they were counters would read each deletion as a reset and invent the whole
store's worth of traffic again.

The rest are counters: `logpress_dropped_records_total`,
`logpress_capture_dropped_lines_total{severity=…}` over the six bands,
`logpress_ingested_lines_total{traced="true"|"false"}`,
`logpress_trace_context_lines_total`, `_requests_total`, `_governed_total`, and
`logpress_forward_blocks_total{outcome=…}` over `dropped`, `oversize`,
`unresolved`, `backfilled` and `superseded`.

The traced/untraced pair is one family with a label rather than two metrics
because it exists to be divided — trace coverage is
`traced / sum without(traced)` and not a join.
