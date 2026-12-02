# Working on logpress

Use `make`. It exists so everyone runs the same commands and nobody pays a cost
they did not need to.

    make check         does it compile               ~8s
    make test          the whole suite               ~4s to run, ~7s after an edit
    make verify        format, lint and test         run before saying you are done
    make ci            what CI's main job runs       the gate
    make build         optimised, quick to build     for trying things
    make bench-build   the real release binary       ~40s, only for published numbers
    make client-check  the desktop app               compiles it and runs its tests

`make help` lists everything.

## Where it runs

Builds, tests and benchmarks for this project run on a Linux VM, not on a
laptop. Edit wherever you like; compile, test and measure there. CI runs there
too: every job in `.github/workflows/ci.yml` but the macOS one runs on that
VM's self-hosted runners, so a benchmark on it shares the machine with
whatever CI is running.

`make ci` is the gate. The machine that runs it needs `cargo-nextest`, `ruff`,
`shellcheck` and `sqlite3` besides the Rust toolchain:

    cargo install cargo-nextest --locked
    sudo apt-get install shellcheck sqlite3
    pipx install ruff

## The rules that keep it fast

**Use `make check` while editing.** You do not need a binary to know the code
compiles.

**Use `make test-codec` or `make test-agent` while working inside one crate.**
The full suite relinks every test binary; a crate-scoped run does not.

**Do not run `make bench-build` in a loop.** The release profile uses one
codegen unit and thin LTO, which is right for what ships and costs about 40
seconds every time. `make build` produces an optimised binary in a fraction of
that. The only thing release is for is a number you are going to publish —
the two are optimised differently, so their timings are not comparable and a
figure from one must never be quoted against the other.

**Do not regenerate the corpora.** `bench/data/` already holds them, including
`corpus30` at 4.6 GB which takes about four minutes to rebuild. Run
`ls bench/data/` before building anything.

## The desktop app

`client/` is a Tauri app with its own Cargo workspace in `client/src-tauri`, so
no engine command builds it and `make check` never compiles a webview.
`make client-check` compiles it and runs its JavaScript unit tests. On Linux
that needs the webview's development headers:

    sudo apt-get install libwebkit2gtk-4.1-dev libappindicator3-dev librsvg2-dev

The app runs the engine as a sidecar, a copy of the `logpress` binary inside the
bundle. To run or bundle it against the engine in this checkout:

    cargo build --release
    client/scripts/stage-engine.sh target/release/logpress
    cd client && npm ci && npm run tauri dev      # a window, rebuilt on edit
    cd client && npm ci && npm run tauri build    # the bundles a release ships

Stage again after every engine build: the sidecar is a copy, not a link.
`docs/RELEASING.md`, *The desktop app*, is how a release builds it.

## Fuzzing the block decoder

`crates/codec/tests/block_fuzz.rs` throws mutated blocks at every public entry
point of the decoder and asserts the only contract that holds for bytes an
attacker wrote: **`Ok` or `Err`, never a panic, an abort or a hang.**

It is a proptest rather than `cargo-fuzz` because `cargo-fuzz` needs nightly
and the MSRV job builds on the 1.88 floor. Structure-aware generation matters
more here than raw throughput: random bytes fail the `LPB1` magic in the first
four bytes and prove nothing, so every case starts from a block the encoder
really wrote — and re-stamps the `fnv1a64` trailer after mutating, because the
trailer is verified before the preamble is parsed and would otherwise refuse
the block before a single length is read.

The part that makes it able to fail at all is that it watches the **allocator**
rather than watching for a crash. On macOS `Vec::with_capacity(1 << 40)`
succeeds — the allocator grants a virtual reservation and the process carries
on — so "we survived the decode" is not an assertion there. The target
measures the largest single allocation each call *requests* and holds it to a
ceiling derived from the size of the block, which fails identically on macOS
and on a Linux host with strict overcommit that would actually have died.

It runs in the normal suite at 2,000 cases. Run it long before changing the
decoder:

    LOGPRESS_FUZZ_CASES=200000 cargo nextest run -p logpress-codec --test block_fuzz

Beside it, deterministic tests aim the same allocator watch at the preamble's
lengths and row counts, each forged in place one at a time, plus a test of the
watch itself. Removing one of those bounds, or one call site's use of them,
fails the suite in a tenth of a second.

## Measuring a change

`make ab BASE=<ref>` builds a base and a changed release binary sharing one
build directory, so dependencies compile once.

Then run the two binaries **four to a block, base new new base**, and take the
mean of each side's two loads inside a block. Alternating is not enough on its
own. A machine's own speed wanders by several percent over minutes — other work
arriving, clocks dropping under sustained load — so the second load of a pair
carries whatever happened during the first, and running base first every round
hands all of it to new. On two binaries differing only in three help strings
that alone read +0.36%, and −0.63% with the order reversed.
`bench/corpus30/measure.py` has the schedule as `ab_blocks`;
[`ab-harness-bias.json`](../bench/results/ab-harness-bias.json) has the
measurement.

**Say what the run could have resolved**, and take it from the run rather than
from memory — the harness prints it as `resolution_pct`. It is not a constant.
On a quiet machine three pairs have settled a 7% effect to ±0.22%; on a busy
one, four pairs could not settle 3%. A three-block run of `corpus30`, twelve
loads and eighteen minutes, has resolved ±2.9%. Quote the figure beside the
gate: a change smaller than it has not been measured. The right instrument for
a small one is a timer inside the process — the day-file work is 0.05% of
ingest and no A/B of this shape will ever see it.

**Run a measurement with nothing else on the machine.** A build or a test run
sharing the cores is load the harness cannot tell from the change.

**Shasum the two binaries before trusting a result.** If your change was real
they must differ. A shared build directory can hand you the same binary twice.

## Why it is this fast

**Test binaries run alongside each other.** The suite spends most of its time
waiting on sockets, process starts and durability ticks rather than computing,
and `cargo test` runs test binaries one after another. `make test` runs them
through `cargo nextest`, which runs them in parallel: 46 seconds of running
becomes 4.

**Dependencies build optimised once.** `[profile.dev.package."*"]` builds them
at opt-level 2 and `[profile.dev]` builds the workspace at 1. Tests compress,
mine templates and push data through the real binary, so an unoptimised build
is slow to run rather than slow to compile; at opt-level 0 a timing-sensitive
test also fails.

**Development does not pay for release settings.** `make build` uses the
`quick` profile: optimised, but with sixteen codegen units, no LTO and
incremental builds.

**`target/debug` is collected before it grows past 10 GB.** Cargo never removes
its own incremental output, so `target/` grows without bound, and a large pile
makes builds slower, not faster:

| `target/debug` | incremental `make check` |
|---|---|
| 0.4 GB, just collected | 0.7 s |
| 10 GB | 6.3 s |
| 49 GB | 39 s |

So `make check`, `test`, `lint`, `build` and `bench-build` first run
`scripts/target-gc.sh`, which removes `target/debug` when it passes 10 GB. The
check is a `du`, 0.08 s, so it is free to run every time; the collection costs
one rebuild of about a minute and pays that back in roughly a dozen builds.
It never fires while a `cargo` or `rustc` process is running, and it leaves a
`CARGO_TARGET_DIR` alone. `make target-gc` reports without touching anything;
`LOGPRESS_TARGET_MAX_GB` moves the ceiling and `LOGPRESS_TARGET_GC=0` turns it
off.

It removes the whole of `target/debug` rather than just the session
directories, because the object files **are** the incremental output and they
live in `deps/`.

**nextest's thread count stays at its default, one per core.** At 16 threads a
test that spawns real agents flakes, and fail-fast turns one flake into an
aborted run; tests that start an agent are held to four at a time by the
`agents` test group in `.config/nextest.toml`. A suite that is fast and
occasionally lies is worse than one that is a second slower.
