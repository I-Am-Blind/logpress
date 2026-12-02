# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Nothing has been released yet: there are no tags, and the manifests carry
`0.1.0` as a pre-release placeholder. Everything below is unreleased work
reconstructed from the commit history.

Figures quoted here are the ones recorded in the commits and in
`bench/results/*.json`. Corpora are the Loghub-2.0 sets unless stated
otherwise; they are not vendored in this repository.

## [Unreleased]

### Added

- **The desktop app ships with every release.** `client/` is a Tauri window
  over the engine. Each release carries it for the four engine targets, as
  `logpress-desktop-<version>-<target>`: a `.dmg` for macOS on x86_64 and
  arm64, and a `.deb` and an `.AppImage` for Linux on x86_64 and aarch64. Every
  bundle holds the engine binary from the same release's tarball as its
  sidecar, and the release workflow refuses a bundle whose engine does not
  print that tarball's exact `--version`. The app carries the workspace
  version, and CI runs `make client-check` on every push and pull request. It
  is unsigned and, on macOS, not notarized: both need credentials the owner
  has not yet taken (`docs/RELEASING.md`, *The desktop app*). There is no
  Windows bundle, because the engine does not build for Windows.
- **`--contains` rules out blocks that lack a UUID or hex id in its needle**
  ([ADR 0012](docs/adr/0012-a-token-filter-for-contains.md)). At seal, every
  UUID and every run of 8 or more hex digits holding both a digit and a letter
  goes into a per-block Bloom filter at 1% false positives, stored in a new
  day-file table, `block_tokens`, beside `block_bigrams`. A query takes the
  same tokens from its needle, using only those every matching line is certain
  to hold, and skips any block whose filter lacks one; a needle with none falls
  back to the byte-pair map. Blocks are skipped, never rows, so every answer is
  unchanged. `--explain` counts the skipped blocks "by tokens" and the
  `QUERYSTATS` line as `blocks_pruned_token`; `LOGPRESS_QUERY_TOKENS=0` turns
  the filter off. As measured for the ADR (`bench/results/token-bloom.json`),
  on corpus30 (11,351,504 rows in 44 blocks) the filters take 4.2 MB against
  415.3 MB stored, 1.0%; a rare UUID held by one block rules out about 42.6 of
  the other 43; and reading and testing every filter costs 1.7 ms for 44 blocks
  and 14.1 ms for 330. **An existing store needs
  `logpress reindex`:** `META_INDEX_VERSION` goes from 2 to 3, and a store
  whose summaries predate it prunes on neither table until reindex fills them.
- **`crates/codec`: template mining.** A regex pre-pass masks variables to
  `<*>` markers and a fixed-depth Drain tree generalises tokens to `<#>`. Both
  markers are escaped when they occur literally, so unmasking is never
  ambiguous, and `render()` reconstructs every line byte for byte. Templates
  are immutable: generalising a literal position mints a new id and supersedes
  the old one, so blocks sealed earlier stay decodable.
- **`crates/codec`: columnar block encoder/decoder with cost-based column
  selection.** Timestamps as Gorilla delta-of-delta, 3-bit severity codes,
  frequency-ranked template ids, per-template variable columns, attribute
  signatures with an irregular-row side stream, and per-column zstd. Column
  representation is chosen by measured cost rather than by priority, and every
  typed encoding is gated on re-rendering the original text byte for byte.
- **Pre-templated ingest path.** `Miner::intern_template` registers
  SDK-authored template text without touching the parse tree, and
  `BlockBuilder::push_templated` skips the regex mask and tree walk entirely.
  Blocks built either way are structurally identical.
- **`docs/WIRE.md`**, the normative SDK ↔ agent protocol, so both sides can be
  built against one contract.
- **Documentation for a public release**: a root `README.md` whose every figure
  was measured here and is reproducible from `bench/`; `docs/ARCHITECTURE.md`
  for how the pieces fit and which invariants are load-bearing;
  `docs/BENCHMARKS.md` for re-deriving each number, and for stating which two
  cannot be re-derived from this repository; `docs/CONFIGURATION.md` for every
  setting and the measurement behind it. Plus `LICENSE`, `NOTICE` (Loghub
  fixtures are CC BY 4.0 and not ours), `CONTRIBUTING.md`, `SECURITY.md`,
  `CODE_OF_CONDUCT.md` and CI.
- **`sdk/node/test/protocol-parity.test.mjs`**, which reads the protocol
  constants out of `crates/agent/src/net/proto.rs` and compares them against the
  SDK's. Parsing Rust source from a Node test is crude, and it is the only
  check that catches drift across the language boundary — there is no shared
  header.
- **`crates/agent`: the `logpress` binary — ingest, storage and query in one
  process.** Unix-socket listener with incremental framing that survives
  byte-at-a-time delivery, WAL with fsync group commit (ACK only after fsync
  returns), `meta.db` for templates and keys plus a `logs-YYYYMMDD.db` per day
  so retention is removing a file rather than a `DELETE` that frees nothing,
  and a single writer thread that owns the miner, key dictionary, block builder
  and SQLite so there are no locks on the ingest path.
- **Crash recovery and clean shutdown.** WAL replay wired into startup, with
  template registrations logged alongside batches, and SIGTERM handling so an
  ordinary restart does not drop the open block.
- **Global string dictionary** shared across blocks, stored as compressed
  chunks, with promotion gated on a sighting in a *different* block.
- **`VT_RLE`**, a run-length column candidate selected by the same cost-based
  mechanism as the other encodings.
- **Protocol v3: trace and span ids as first-class record fields.** Records
  carry an `id_flags` byte plus the ids themselves, and the trace/span columns
  run-length encode with a fallback to the flat form. On 10M events where each
  request shares one trace id across eight lines, the marginal cost of trace
  correlation falls from 8.37 to 1.22 bytes/event and ingest is 53% faster.
- **`logpress advise`**, which measures every candidate encoding by really
  compressing it and reports where the selector's choice was not the smallest.
- **`VT_INT_DELTA`**, successive differences as an integer candidate. Byte
  aligned and dictionary-free, so it cannot trigger the shared-dictionary
  cascade. Whole-corpus Spark: 38,690,816 → 24,629,248 bytes (−36.3%,
  42.11x → 66.16x). Across all five corpora, 5.8 GB of real logs:
  204,759,040 → 172,883,968 bytes (−15.6%, 28.35x → 33.57x).
- **`logpress query`** — the read path. Time window, substring, service and
  minimum-severity filters; scan counters under `--explain`; `--json` or a
  readable table. Day files are opened read-only so a query cannot disturb a
  running writer, and payloads are handed over one at a time rather than
  collected. Verified on 179,993 lines of Hadoop read back byte-for-byte
  identical by a second process.
- **`logpress diff`, `logpress first-seen` and `logpress facets`** — three read
  shapes answered from the per-block summaries with no block decoded and no
  payload byte read. `diff` compares two time windows template by template and
  reports the absolute and relative change beside the test that produced the
  verdict: a two-sided conditional binomial, exact below `--exact-max` rows and
  normal above, with Benjamini-Hochberg controlling `--alpha` across every
  template tested. The threshold is printed, not buried. `first-seen` reads
  `template_registry`, which retention never prunes, so it still answers after
  the day file holding the first sighting is gone. `facets` lists the services
  in a window with their row counts, from `block_resources`. All three refuse a
  store whose summaries have holes rather than answering from them. Measured on
  the 30-day corpus (`bench/results/query-diff-firstseen-facets.json`): a diff
  over the whole store, 44 blocks and 6,504 templates, in 47 ms against 396 MiB
  of payload left unread; a 24-hour facet in 8 ms; `first-seen` in 0.2 ms with
  no day file opened at all. The counts equal a full scan's `--group-by
  template` exactly on a repeat-heavy corpus, which is the check that they are
  repeat-inclusive.
- **Parallel block decode.** Measured first: a substring query on 3M lines of
  Spark spent 1,608 ms in `decode_block` and 23 ms applying predicates, so
  decode was the target and the predicates were not. Blocks now decode on
  several threads and are consumed in timestamp order, with the first block
  decoded alone so `--limit 10` is not made slower.
  - `--contains`, 9 matches in 3M events: 1,637 ms → 511 ms (3.2x)
  - full scan, 3M events emitted: 2,165 ms → 1,009 ms (2.1x)
  - `--limit 10`: 178 ms → 191 ms, unchanged by design
- **`ingest-file --max-events`**, so a test can shrink a block and exercise the
  multi-block path in CI rather than only on a large corpus.
- **Large-corpus round-trip guard**, an ignored test driven by
  `LOGPRESS_ROUNDTRIP_FILE`. 500,000 lines of each of Spark, Thunderbird,
  HDFS, OpenStack and Hadoop round-trip to equal events.
- **`test/protocol-parity.test.mjs`** in the Node SDK, which reads the protocol
  constants out of `crates/agent/src/net/proto.rs` and compares them against the
  SDK's, so the two implementations cannot drift silently again.
- **Documentation**: a root `README.md` carrying only figures measured on this
  machine and reproducible from `bench/`, and `docs/ARCHITECTURE.md` describing
  how the codec, agent and SDK relate and which invariants are load-bearing.
- **Benchmark harnesses under `bench/`**: SigNoz's own `logs_v2` schema on real
  ClickHouse with a `check_schema.py` that re-parses the authoritative Go
  migration and fails on drift; a cost model validated on real production
  corpora; a correlated workload mode for the synthetic generator; and the
  pinned `signoz-selfhost` comparison stack.
- **`logpress waterfall --trace-id <id>`** — one request's shape, rebuilt from
  the events it left. Fetches every row carrying the trace id, puts the spans
  back into a tree from the parent number stored on each of them, computes the
  durations, and draws the log lines that request wrote in place beside them.
  The tree comes from the stored parent and never from the timestamps: two
  operations running at once overlap, so the smallest stored interval around a
  span is routinely a sibling of its real parent. Measured on a corpus with
  that shape, the stored parent places 390 of 390 spans where the request put
  them and interval nesting places 270 — a 30.8% error rate on code people
  write every day (`bench/results/waterfall.json`).

  The awkward cases are shown rather than smoothed over: a span whose parent is
  not in the trace is drawn as a root that says why, a span number claimed by
  two spans is reported instead of picked between, and a parent chain that
  loops is cut. A request that **died** — log lines and no span, because a span
  is exported only when it finishes — is drawn as an interval with an open end,
  which is the case a span table has nothing at all to show for: 30 of 30
  injected crashes found.

  **Two things in that paragraph have since been overtaken, and are corrected
  here rather than left to be read as current.** The inference used to need
  `ingest.span_ids_original`, because a log line named its span by the id its
  application minted while the span row carried the number that replaced it.
  The receiver now renumbers the log line at the same boundary, so both sides
  say the same thing and the default finds all 30 — in 71,083 block bytes
  against the flag's 505,975
  (`bench/results/log-span-ids.json`). And the lookup used to decode 3 of 44
  blocks in 102 ms; retuning the trace-id filter from a 5% to a 1% target took
  that to a median of 1 block and 82.2 ms
  (`bench/results/codec-bloom-minutes.json`).

- **`docs/TOPOLOGY.md`**, which says how to deploy this and why three of the
  four obvious shapes are wrong. The recommendation is one collector, and the
  reason is arithmetic: 30 days at 100,000 events a second is 1.8 TB at the
  measured 6.8 stored bytes an event and 9.8 TB at the ugliest corpus in the
  repository. What runs out first is ingest CPU, not disk — 244,443 events a
  second over OTLP and about a million over the SDK protocol. It also records
  the blocker for anything larger: the query API takes a bearer token and the
  forwarding path takes nothing, so scale-out is private-network-only.

- **`logpress rate`**, rate and error rate per service from the same minute
  counters, grouped by service instead of by minute. One statement over one
  index range, no block read, agreeing with a full scan service by service on a
  hundred random windows, and well under a millisecond at p99 for "every
  service, last hour" on a thirty-day store. Duration, the third thing a
  dashboard usually wants, is deliberately absent and
  `bench/red-rollups/README.md` says exactly what each of the three things
  blocking it would cost.
- **`logpress stats` reports what `capture.trace_context` put back**, in the
  table and in `--json`, beside the lines the filter deleted. The three counters
  were correct and persistent for a while before anything printed them, so
  reading them took `sqlite3` and knowing their names. The governed count is
  printed with what it means: turning requests down during an incident is the
  governor working, and doing it the rest of the time means
  `capture.trace_context_requests` is below the error rate.
- **`LICENSING.md`, and a licence file in every artefact that ships.** The
  project is AGPL-3.0-only, the two Node SDKs are Apache-2.0, and the Loghub
  test fixtures are CC BY 4.0 -- but until now that split lived only in prose in
  `NOTICE`, under a root `LICENSE` containing 661 lines of AGPL with nothing
  scoping it. `LICENSING.md` states it by path instead. Alongside it,
  `logpress-codec`, `logpress-agent`, `@logpress/node` and `@logpress/otel` each
  now carry the licence text that covers them: none of the four did, so a
  crates.io or npm consumer got a metadata field and no grant, which AGPL
  section 4 does not allow. Two CI steps in the `Publishable` job assert this on
  the built tarballs, because npm publishes a package with a missing or invalid
  `license` field with exit 0 and no warning, and an npm version is immutable
  once published. The desktop client under `client/` declares AGPL-3.0-only and
  had no `license` key at all; it is an application rather than a library, so
  the reason the SDKs are Apache does not reach it.
- **A way to ship any of this.** There was no release workflow, no artifact
  build, no checksums, no Dockerfile and no systemd unit, while
  `docs/CONFIGURATION.md` already referred to a systemd unit the repository did
  not provide. Now: `.github/workflows/release.yml` builds the `logpress`
  binary on four native runners — two Linux, two macOS, no Windows because
  `crates/agent/src/store/mod.rs` holds the data directory with `flock(2)` and
  refuses to start anywhere else — packs each with the AGPL text, emits
  `SHA256SUMS`, and opens a **draft** GitHub release. Nothing is published,
  pushed, signed or tagged by a machine. `docs/RELEASING.md` says what a human
  still has to check and lists every placeholder left behind.
- **A `Dockerfile` and `deploy/logpress.service`.** The Dockerfile is
  multi-stage and takes `SOURCE_DATE_EPOCH` as a build arg, because
  `crates/agent/build.rs` stamps `LP_BUILD_DATE` from it and falls back to
  *now* without it — an image built twice from one commit would otherwise hold
  two different binaries. Its config is baked at
  `/etc/logpress/logpress.toml`, the last slot in the discovery order, so an
  operator's own file replaces it rather than losing to it. The systemd unit
  raises `LimitNOFILE` for the multi-store hosts the tenancy work is heading
  towards, and documents the two things its hardening changes: `/tmp` is not
  writable, so the socket has to move to `/run/logpress/`, and the umask is the
  whole of the socket's access control.
- **The npm packaging gate caught up with the crates gate.** `npm pack` is now
  run in CI and asserted on: the tarball may contain only `dist/`,
  `README.md`, `package.json` and `LICENSE`, that `LICENSE` must be the Apache
  text, and every path `exports` names must be inside it. The `files` array was
  previously unverified — `sdk/node/test/package.test.mjs` checks the working
  tree's `dist/`, which is not what gets published. `LICENSING.md` rests its
  Apache claim on exactly this tarball contents, so it is now a check rather
  than a sentence.
- **`repository`, `homepage` and `bugs` on both npm packages**, which had none,
  so both npm pages linked nowhere. And a `One version` CI job asserting that
  the workspace version, the `logpress-codec` dependency version and both
  `package.json`/`package-lock.json` pairs carry one number — nothing kept them
  in step, and an SDK published against the wrong agent version cannot be
  taken back.

### Changed

- **Configuration moved into a `logpress.toml`.** Seven sections, discovered as
  `--config` → `./logpress.toml` → `/etc/logpress/logpress.toml` → defaults,
  with precedence flag > env > file > default. Environment variables outrank
  the file deliberately, so an existing unit file keeps winning over a config
  someone later drops beside the binary. Unknown keys are errors, not
  warnings. Two things this surfaced: `DrainConfig` existed but was unreachable
  because all four call sites passed `Default::default()`, so none of the five
  template-mining parameters could be changed by anyone; and the codec called
  `std::env::var` on every column encode, now an `EncodeOpts` threaded through
  `BlockConfig`. Verified behaviour-preserving — stored bytes byte-identical
  against a binary built from the previous commit.
- **Default block size 64k → 256k events**, which is 30.8% smaller and slightly
  faster because longer columns amortise the block dictionary and give zstd
  more context. zstd level 7 → 19 buys 6.2% for double the CPU and was not
  taken. Both are tunable from `logpress.toml` or the environment, so the claim
  stays reproducible.
- **The dictionary candidate is costed by its real compressed bytes** rather
  than an id-width estimate, and is interned only if it wins
  (OpenStack −1.1%, Hadoop −1.2%).
- **Trained zstd dictionaries are keyed by `(role, vtype)`** rather than by
  role alone, correcting an earlier finding that had been reached on flawed
  reasoning and a flawed test. They remain off by default.
- **`severity_text` is no longer stored.** The agent synthesised it from the
  severity number, so it was 5.5% of output that the SDK never sent.
- **Block format version 3 → 5** and **wire protocol version 2 → 4**. Format 4
  made a reader reject a tag it does not know rather than misparse it. Format 5
  carried five changes at once, because a bump orphans every store and a second
  one costs the same: the observed-time column picks its own encoding, the
  block states its own time range, the column directory records each column's
  value type, an `fnv1a64` trailer catches truncation, and the flags byte says
  whether that trailer is there. The wire protocol went to 3 for trace and span
  ids as record fields and to 4 for the forwarding frames; a receiver still
  accepts 3, so no deployed SDK is orphaned.
- **Repository restructured to the platform layout.** `bench/signoz` became
  `bench/signoz-baseline`; the twelve schema variants and the other experiments
  aimed at changing SigNoz itself moved to an archive branch; `prost` and
  `opentelemetry-proto` were dropped from the agent (no OTLP this phase).
  `docs/DEFERRED.md` records what was deferred and why.
- **The minute counters come from the seal, not from reading the block back.**
  `Store::write_block` used to decode every sealed block again and bucket its
  rows a second time; the codec now counts the minutes in the pass it already
  makes over those rows, so the write path reads no payload and takes no id
  tables. That corrects the attribution published with the counters: timed over
  every block of a thirty-day store the walk is 186 ns an event, 2.63% of what
  an event costs to ingest, and deleting it moved an A/B by −2.69% — about a
  third of the 6.82% the counters were first measured at, not the bulk of it
  (`bench/results/red-rollups.json`). The walk also proved the block could be
  read back. Restoring it for that alone costs 2.4% of an event's ingest, so it
  stays out; what runs on every seal instead is a check that the payload's
  directory parses and states the time range the block is indexed under, at 1.6
  ns an event. Whether the columns decode is still only found by
  `logpress verify` or `logpress reindex`, which both commands' help now says.

### Removed

- **The `CONTEXT` wire frame**, added and then removed the same day. It solved
  trace correlation at 5.797 bytes/event and 646k events/sec, worse on both
  axes than a first-class record field, because it sends, hashes and interns a
  frame per request. The codec's context columns stay, to be driven by
  detection rather than declaration.

### Fixed

- **A counted `--histogram` or `--group-by` counted rows retention had
  deleted, stamped outside the window asked for.** An edge minute is answered
  whole from its counter when the part of it outside the window provably holds
  no row, and the proof took an index with no block there, at or after
  `recomputable_from`, as enough. That bound assumed a deleted day file's
  blocks reach at most a day past their own day, and that a deletion always
  leaves a counter older than the oldest surviving day file. Neither holds: a
  device sending an old backlog with new lines puts rows days ahead into a
  block filed under the backlog's day, and raw and counter retention set to
  the same number of days expire every counter before midnight in the pass
  that deletes the day file, while a block that ran past midnight still has
  rows in the next minute's counter. Both were reproduced: a window from
  03:00:30 to 03:05:30 answered 1 where a scan answers 0, and one from
  00:00:40 to 00:10:30 answered 12 where a scan answers 10. Retention now
  writes `deleted_through` to `meta` before it removes a day file — the
  greatest `ts_max` among its blocks — and no part of a minute at or before
  it is proven empty. `raw_is_gone` also counts a window starting at or
  before it as reaching deleted rows, so a counted histogram whose whole
  minutes hold such a row goes to the scan instead; before, the first input
  disagreed with a scan there too. A store that lost a day file without that
  record, by hand or under an earlier build, proves no edge empty whenever it
  holds a trace of the loss — a counter or a template sighting older than its
  oldest day file — and is marked `deletions_unrecorded` when retention first
  writes the record. A rebuild and `logpress verify` take the record as their
  floor too, so a rebuild keeps the counter of a row whose block retention
  deleted.
- **Every aggregate over-counted a needle that only exists once the wildcards
  are deleted.** The template-literal shortcut answers a whole template without
  testing a row, so what it believes the literal text to be decides the count —
  and there were two implementations of that belief. `block/decode.rs` removed
  `<#>` tokens and joined the remainder with a single space, which fuses the
  text either side of a wildcard into a string no rendered row contains:
  `settled <#> <#> for tenant <*>` claimed a hit on `settled for tenant`.
  `TemplateMatcher::new` keeps the segments separate and gets it right, but the
  decode-side check runs first and short-circuits before the matcher is built.
  A row query survived it because `keep_built_row` tests the rendered body
  again; an aggregate never builds a row, so nothing corrected it. On the
  thirty-day corpus, against a ground truth of zero, `--limit 500` returned no
  rows while `--histogram`, `--group-by template` and `--group-by severity`
  each reported 118,598 — a chart drawn over events that do not exist, above a
  page correctly showing none. 868 of that corpus's templates carry an interior
  `<#>`. The second implementation is gone: the decode-side check now goes
  through the same `slot_counts` and `template_literals` the matcher uses,
  which also closes two smaller divergences — `<*>` survived the old join, and
  there was no empty-needle guard. The shortcut itself is unaffected, and a
  needle inside a real literal segment still answers every row of its template
  without building one.
- **A day file was visible before it had any tables in it.** `Store` created
  `logs-YYYYMMDD.db` and applied the schema afterwards, statement by statement,
  and `PRAGMA auto_vacuum=INCREMENTAL` writes page one — so between the file
  appearing and `CREATE TABLE blocks` committing the path held a valid SQLite
  database with nothing in it, and every reader opens day files read-only and
  selects from `blocks`. Eight readers watching the file being created were told
  a table was missing 810 to 981 times over 200 creations. An operator met it
  once a day, at the first block after midnight: `stats`, `query` and `facets`
  all failed, `facets` with `no such table: block_resources`. A day file is now
  built under a name no reader looks at and linked into place whole — linked
  rather than renamed, so a day file another writer created meanwhile keeps its
  blocks. Ingest is unchanged within the noise
  (`bench/results/day-file-atomicity.json`).
- **`--host`'s help text said locally ingested events never match.** They do:
  the filter compares `host.name` in the event's resource and never asks where
  the resource came from, so any exporter with a host detector matches.
  `docs/ARCHITECTURE.md` carried the same sentence.
- **`--since` and `--until` silently dropped the fraction of a second.**
  `format_ts` prints milliseconds and `parse_rfc3339` read only as far as the
  seconds, so a timestamp copied out of a result and pasted back into a filter
  moved the window with nothing to say it had. Up to nine digits are now read;
  anything finer than a nanosecond is dropped.
- **`--since` and `--until` silently dropped the zone offset**, which is the
  same failure three orders of magnitude larger. `parse_rfc3339` read nineteen
  bytes and then inspected the tail only for a decimal point, so `Z`, `+02:00`
  and `-08:00` were alike in not being a `.` and all three were thrown away:
  `--since 2026-08-19T14:00:00+02:00` was answered as `14:00:00Z`, two hours
  from the window that was asked for, and the symptom was an empty page that
  reads as "there were no logs then". Most tooling emits an offset — `date
  -Iseconds` does on any machine not set to UTC — so this was the ordinary
  paste. Every window in the product goes through this one function: `query`,
  `count`, `rate`, `detect`, `diff`, `waterfall` and `/v1/query`. Offsets are
  now applied (`Z`, `z`, `+HH:MM`, `-HH:MM`, and the `+HHMM` that `date +%z`
  emits), and a tail that is not one — `Zulu`, a bare `+02`, `+25:00`, a
  trailing sentence — is refused with a message naming it instead of accepted
  unread. **A time written with no offset is UTC**, now by decision and stated
  in `--help` and `docs/QUERY-API.md` rather than left as a property of the
  arithmetic: the store holds unix nanoseconds, every timestamp printed in an
  answer carries a `Z`, retention is a UTC day, and `2h` counts back on a clock
  with no zone — so a bare timestamp meaning local time would make one command
  name two windows on two machines and break a window pinned across pages twice
  a year.
- **The Node SDK could not talk to the agent at all.** It sent
  `PROTOCOL_VERSION 1`; the agent has required 3 since trace ids became record
  fields and rejects any other version outright, so every connection was
  refused at the handshake. Past that the record layouts had diverged too — the
  agent reads an `id_flags` byte between `site_id` and `n_args`, and the SDK
  never wrote one. Nothing caught it because the two implementations only meet
  in the Node tests, and the built `dist/` carried the stale constant as well.
- **The agent closed the connection on an unknown frame type**, where
  `docs/WIRE.md` requires an unknown frame to be ignored so the type space can
  grow. A newer SDK sending a frame the agent did not recognise would have lost
  every *log* on that connection, not just the unfamiliar frame, and it would
  have looked like a network fault rather than version skew.
- **The signed-number mask pattern was shredding hyphen-prefixed UUIDs.**
  OpenStack logs carry `req-5a2050e7-…` on every line; the signed alternative
  matched `-5` one character before the UUID and leftmost-first handed it the
  match, so the fragments landed in the template literal and every distinct
  request id minted its own template. Requiring `\B` before the sign fixes it:
  OpenStack went from 5,345 templates and 9.99x (worse than plain zstd) to 88
  templates and 21.15x.
- **ACKs were swallowed whenever a tick also sealed a block.** `seal_if_any()`
  resets the WAL, clearing the dirty flag, so the fsync in the same tick
  reported nothing flushed and `send_acks()` never ran. Data was durable
  throughout, but a client waiting on an ACK waited forever.
- **Templates were persisted after the block that references them**, so a crash
  in between left an undecodable block. Templates and keys now commit first.
- **Placeholder grammar disagreed between the SDK and the agent.** The SDK
  treats `{{` and `}}` as escaped braces; the agent counted them as
  placeholders, so any template containing them mismatched on `n_params` and
  had every record dropped.
- **SIGTERM was unhandled**, so every ordinary restart silently dropped the
  open block — 33,920 of 2,000,000 events lost before the fix, all 2,000,000
  after it.
- **The WAL was written but never replayed**, so data already ACKed as durable
  could vanish on a crash.
- **The global dictionary was stored as one `TEXT` row per entry**, 41.7 MB for
  31.8 MB of strings; moving a string out of a zstd-compressed block dictionary
  into uncompressed SQLite rows is a net loss. Now stored as compressed chunks:
  `meta.db` 41.7 MB → 1.79 MB.
- **Global dictionary promotion fired on the second sighting anywhere in the
  stream**, filling all 1,048,576 slots with ISO timestamps that recur only
  because milliseconds collide inside one block.
- **An unbounded query upper bound of `u64::MAX` cast to `-1`** in SQLite's
  signed integers, so the range predicate matched no block at all and the first
  query returned nothing on a store that clearly had data. Both bounds are now
  clamped to `i64::MAX`.
- **A bind/listen race in the e2e harness** that failed about one run in three.
  The harness waited for the socket *file*, but `bind(2)` creates the entry and
  connections are refused until `listen(2)` runs. It now polls by connecting.
- **The load generator measured how fast the kernel accepts bytes, not how fast
  the agent ingests**, reporting 12.3M events/sec where the real sustained rate
  to durable ACK was 1.3M. It now stops the clock on the ACK for the final
  batch.
- **The benchmark generator's "random" trace id was not random.** It was
  `req * 0x9e3779b97f4a7c15`, an arithmetic sequence with a fixed stride, which
  compresses; it now goes through splitmix64. The published marginal cost of a
  random trace id was understated by 71% (1.22 → 2.090 bytes/event), while the
  record-field win was larger than published, 87% rather than 85%. The
  `identifier_levers` runs had also stored no trace ids at all, so the
  conclusion that identifier entropy does not matter was true only for
  dictionary-encoded values and had been over-generalised.

### Measured and not shipped

Kept here rather than deleted, per the convention in
[CONTRIBUTING.md](CONTRIBUTING.md#the-measurement-convention). Each is behind
an off-by-default environment flag so the number stays reproducible.

- **Freezing block-dictionary membership** (`LOGPRESS_FREEZE_DICT`) is net
  negative: 172,883,968 → 212,021,248 bytes in aggregate, +22.6%. Four of five
  corpora regress; only Spark improves, by 1.9%. Columns denied the dictionary
  do not degrade gracefully, because `worth_interning` estimates the
  non-dictionary alternative far too pessimistically. Membership has to be
  decided on each column's actual best non-dictionary cost, which needs the
  per-column candidate scan to run first.
- **Compressing the finalists before choosing** ought to be strictly better —
  it replaces a proxy with a measurement — and is worse, by 3.7% on OpenStack.
  The block dictionary is a shared resource: a column that chooses it interns
  strings that later columns then see as free and cascade into. Every decision
  is locally optimal and the total is worse. No threshold fixes it, and
  Hadoop's response is not monotonic in the threshold, which is the signature
  of the interaction rather than of a tunable optimum.
- **Trained zstd dictionaries** (`LOGPRESS_TRAIN_ZDICTS`) are worth +0.41%
  overall on held-out data, and end to end the database gets 0.8% *bigger*:
  seven dictionaries occupy 445,350 bytes to save about 87,000 bytes of column
  data. The typed encoders have already removed what a dictionary would
  exploit. On small per-event streams a dictionary is 14-17% worse, because its
  framing exceeds anything it can save.

### Notes on the numbers

- **Ratios are only meaningful with the raw side held constant.** Replacing
  128-bit random ids with a per-process counter *stores less* while the ratio
  *drops* from 26.22x to 23.15x, because shorter identifiers shrink the
  denominator. Prefer bytes/event.
- **Adding low-cardinality attributes to every event is close to free** —
  fields 3 through 8 added zero bytes across 10,000,000 events, because a
  column of one repeated value encodes as `VT_CONST`. The resulting 76x is the
  arithmetic consequence of adding constant data to the numerator and must not
  be quoted as a compression ratio. A high-cardinality field such as a
  per-event client address is not free and never will be.
- **The SigNoz comparison is against the stock configuration.** On Loghub-2.0
  Spark, 16,075,117 lines, same bytes to both stores: SigNoz `logs_v2` on
  ClickHouse 25.5.6 stored 337,156,693 bytes (4.83x vs raw) and logpress
  24,629,248 (66.16x), i.e. 13.7x less. A self-tuned SigNoz — dropping the
  per-row ULID at 25.3% of its storage, raising ZSTD — closes a large part of
  any such gap. The claim is against the default configuration people actually
  run, not against the best one they could build.

[Unreleased]: https://github.com/logpress/logpress/commits/main
