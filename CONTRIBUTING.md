# Contributing to logpress

Thanks for taking the time. This file covers how to build the project, how to
run its tests, and — more importantly — the one convention that makes this
codebase what it is: **every claim about performance or storage is measured,
and results that came out badly are recorded rather than deleted.**

By participating you agree to abide by the [Code of Conduct](CODE_OF_CONDUCT.md).

---

## Prerequisites

| Tool | Version | Notes |
|---|---|---|
| Rust | stable | `rust-toolchain.toml` pins the channel and pulls in `clippy` + `rustfmt` |
| | MSRV 1.88 | declared as `rust-version` in the workspace `Cargo.toml`, and built by the `MSRV` job in CI |
| Node.js | >= 22 | the SDKs' tests pass `node --test` quoted globs, which Node 20 does not expand |
| Docker | optional | only for the SigNoz comparison stack under `bench/signoz-selfhost/` |

### `cargo` may not be on your PATH

rustup installs into `~/.cargo/bin`, and a fresh non-interactive shell (CI
steps, `sh -c`, some editors and hooks) does not always have it. If
`cargo: command not found` surprises you, this is why:

```sh
export PATH="$HOME/.cargo/bin:$PATH"
```

Every command below assumes that has been done. Any script you add to this
repo should either export it itself or invoke `cargo` by absolute path — do
not assume the caller's environment has it.

---

## Build

```sh
export PATH="$HOME/.cargo/bin:$PATH"

cargo build --workspace              # debug
cargo build --workspace --release    # what the benchmarks use
```

The workspace has thirteen crates, each built only on the ones listed above it:

- `crates/codec` — template mining, masking, and the columnar block codec.
- `crates/util` — formatting, clocks, host limits and thread fan-out.
- `crates/version` — the version string every surface reports: release,
  commit and build date.
- `crates/wire` — framing and payload codecs for the socket protocols, and the
  transport and HTTP/1.1 they run over.
- `crates/config` — the TOML configuration: every setting, its default and its
  rules.
- `crates/auth` — forwarding credentials and the query API's bearer token.
- `crates/otlp` — OpenTelemetry logs, spans and metrics to and from stored
  events.
- `crates/store` — `meta.db` plus one SQLite block file per day, and
  everything that reads or repairs them.
- `crates/ingest` — the write path: write-ahead log, group commit, sealed
  blocks.
- `crates/query` — the scan engine, the result cache and the HTTP query API.
- `crates/detect` — anomaly detection over a store.
- `crates/receivers` — the sockets: the SDK protocol, OTLP over HTTP and gRPC,
  and the forwarder.
- `crates/agent` — the `logpress` binary, which wires the others together.

`client/src-tauri` is the desktop app, in a Cargo workspace of its own; no
command above builds it, and `make client-check` does.

## Test

```sh
make test          # everything, through cargo-nextest
make test-codec    # codec only
make test-agent    # agent only, includes the e2e tests
make ci            # what CI's main job runs: format, clippy and the suite
```

Through `make`, not bare `cargo test`. Many agent tests start a real agent, and
`cargo test` runs a binary's tests as threads with nothing bounding how many
agents start at once; they then fail on their own timeouts rather than on the
code. nextest holds them to four at a time (`.config/nextest.toml`). `make test` needs `cargo install cargo-nextest
--locked`; `make ci` also needs ruff, shellcheck and sqlite3.

The agent's `tests/e2e.rs` builds and drives the real binary over a real Unix
socket with a hand-written client, so the wire contract is checked by two
independent implementations rather than one. It is slower than the unit tests
and it is the one worth keeping green.

### Round-trip against a large corpus

The committed fixtures are 2,000-line samples, which rarely contain the long
monotone runs that the integer encodings target. There is an ignored test that
takes a corpus path so you can check byte-exact round-trip on real data:

```sh
LOGPRESS_ROUNDTRIP_FILE=/path/to/Spark.log \
  cargo test -p logpress-codec --test roundtrip -- --ignored --nocapture
```

`LOGPRESS_ROUNDTRIP_LINES` caps how much of the file is read.

### Node SDK

```sh
cd sdk/node
npm ci
npm test            # runs `npm run build` first, then `node --test`
```

`npm test` builds both the CJS and ESM outputs before running, so a type error
fails the test run. There is also `npm run bench` for the call-path
microbenchmark.

---

## Code style

```sh
export PATH="$HOME/.cargo/bin:$PATH"

cargo fmt --all
cargo fmt --all -- --check                                   # what CI runs
cargo clippy --workspace --all-targets -- -D warnings
```

Formatting is pinned by `rustfmt.toml` at the repository root — `max_width =
100` and `edition = "2021"`, both stated rather than assumed. It is there
because without it the tree drifted: HEAD had been formatted under one
configuration and stable rustfmt reformatted 46 files nobody had touched, which
made "run `cargo fmt` on what you changed" impossible to follow. Leave the file
alone unless you are changing the house style deliberately; do not edit it to
accommodate a single patch.

**Both are clean and both are hard gates.** `cargo fmt --all -- --check`
reports zero diffs and `cargo clippy --workspace --all-targets -- -D warnings`
reports zero warnings, and CI runs the pair as one step — there is no
`continue-on-error` anywhere in `.github/workflows/ci.yml`, so a formatting diff
or a single new warning fails the job. `scripts/cleanup-check.sh`, which CI also
runs, prints both counts and asserts they are `0`; it additionally fails if
`continue-on-error` ever appears in the workflow, so the gate cannot be quietly
removed either.

That means a red lint is your change, not the tree's. Run both before you push,
and do not leave a warning for someone else — there is no backlog to hide in.

Do not `#[allow(...)]` a lint to silence it unless you can say in a comment why
the lint is wrong here.

---

## The measurement convention

This is the part that is unusual, and it is not optional.

### 1. If you claim a number, you measured it

No performance or storage claim goes into a commit message, a doc, or a code
comment unless a run produced it. "Should be faster", "roughly 2x", and
"obviously smaller" are not results. State the corpus, the size, and the
before/after bytes or timings:

> Whole-corpus, Loghub-2.0 Spark, measured twice by independent runs that
> agreed byte for byte: 38,690,816 -> 24,629,248 bytes, -36.3%, 42.11x -> 66.16x.

Prefer bytes and bytes/event to ratios. A ratio moves when the *raw* side
changes, which makes it easy to report an improvement that is really a shrunk
denominator — `bench/results/levers.json` records exactly that trap, where
storage fell while the ratio dropped from 26.22x to 23.15x.

### 2. Negative results get recorded, not deleted

A measured idea that did not work is a result. It stays.

Look at `bench/results/` for the house style: `selector.json` has a
`what_did_not_ship_and_why` key, `frozen-dict-membership.json` has a `verdict`
of net-negative and a `mechanism` explaining *why* the idea loses. Both
describe work that was built and then not enabled. Neither was thrown away,
because the next person to have the same good idea deserves the measurement
rather than a repeat of the experiment.

Concretely, when an experiment fails:

- Add a JSON file (or a section in an existing one) under `bench/results/`
  with a `note` saying what was measured, when, and on which corpora; a `why`
  saying what the idea was; and the numbers.
- If the code is worth keeping, keep it behind an off-by-default environment
  flag — `LOGPRESS_FREEZE_DICT`, `LOGPRESS_TRAIN_ZDICTS` and
  `LOGPRESS_DICT_COMPRESSED_COST` all exist for this reason — so the number
  stays reproducible instead of becoming folklore.
- If a document predicted a win that did not materialise, correct the document.
  `docs/COMPRESSION-IDEAS.md` carries its own measured-and-rejected section and
  its estimates are annotated when reality disagreed.

### 3. Say what is still slow

When you optimise something, record what you did *not* fix and why, rather than
leaving the next reader to rediscover it. The parallel-decode work is the
model here: it shipped a 3.2x substring query and named, in the same commit,
the two things that are still slow and the reason each is hard.

### 4. Correctness is not tradeable for bytes

Every typed encoding in the codec is gated on re-rendering the original text
byte for byte. A change that makes blocks smaller but cannot reproduce the
input exactly is a bug, not an optimisation. If a test disagrees with your
change, work out whether the test is modelling the pipeline correctly before
you change the test — several commits in this history changed a test and said
so explicitly, and several others found a real bug that way.

---

## Benchmarks

`bench/` holds the harnesses and `bench/results/*.json` the recorded outcomes.
`bench/gen_synthetic.py` generates the synthetic workload; the real corpora are
Loghub-2.0 sets that are **not** vendored here (see `NOTICE`) and must be
downloaded separately.

`bench/signoz-selfhost/` brings up a pinned SigNoz stack under Docker for the
comparison numbers. Pinned versions and host ports live in `.env.example`;
copy it to `.env` if you want to override anything locally (the scripts prefer
`.env` when it exists). Everything is bound to loopback and scoped to the
`logpress-signoz` compose project.

---

## Pull requests

- Branch off `main`; keep one logical change per PR.
- Commit messages in this repo explain *why* and carry the measurement. Match
  that. The subject line is a lowercase `area: what changed` — `codec:`,
  `agent:`, `bench:`, `test:`, `docs:`.
- Run `make ci`, `make client-check` if you touched `client/`, and the Node
  SDK tests if you touched `sdk/node/`, before opening the PR.
- If you changed the wire protocol, update `docs/WIRE.md` in the same PR — it
  is the normative contract between the SDK and the agent, and a block format
  change also needs its `FORMAT_VERSION` bumped so an older reader rejects the
  block rather than misparsing it.

## Releasing

Publishing order, the version bump and the MSRV floor are in
[docs/RELEASING.md](docs/RELEASING.md).

## Reporting security issues

Do not open a public issue. See [SECURITY.md](SECURITY.md).
