# Running the benchmarks

Setup, and the two things that will silently give you wrong numbers if you skip
them.

Every Python file under `bench/` is **stdlib only**. There is no
`requirements.txt` and there does not need to be one; Python 3.7 would run all
of it. What the harnesses actually depend on is *system packages* and a couple
of shell tools, and a missing one of those does not usually stop a run. It
changes the answer.

---

## Ubuntu / Debian

```sh
sudo apt install time netcat-openbsd perl zstd
```

That is the whole list for the pure-logpress harnesses. Take it seriously in
this order:

**`time`** — the one that matters most. Ubuntu and Debian do **not** ship
`/usr/bin/time`; the shell builtin `time` is a different program and cannot
report peak RSS. Without the package, `bench/common/hostinfo.py:time_wrapper()`
returns `None` and every `rss` field in every result file comes out `null`. No
error, no warning — just a memory benchmark with no memory in it.

While you are here, note the trap the package does not fix: GNU `time` wants
`-v` and prints `Maximum resident set size (kbytes)`; BSD wants `-l` and prints
`maximum resident set size` in **bytes**. A harness that hard-codes one flavour
gets `null` on the other, and a harness that parses one and believes the other
is wrong by a factor of 1024. Use `hostinfo.time_wrapper()` and
`hostinfo.peak_rss_bytes()`, which return bytes either way.

**`netcat-openbsd`** — the OTLP harnesses wait for the agent's port with
`nc -z 127.0.0.1 $PORT`. `netcat-traditional`, still the alternative on Debian,
has no `-z`, so the wait loop falls through immediately and the benchmark
measures a connection refused.

**`perl`** — only because about a dozen harnesses shell out to `shasum`, which
is a Perl script. `sha256sum` from coreutils is always present and is the right
long-term fix; until those call sites are migrated, `perl` is the fast one.
Getting this wrong is nastier than it sounds: `$(shasum -a 256 file)` with no
`shasum` yields an *empty string*, and the A/B guards that compare two digests
to prove a change was real will happily conclude that two empty strings match.

**`zstd`** — `bench/storage/measure.py` runs `gzip -6` and `zstd -3` over each
corpus for the comparison rows. `gzip` is everywhere; `zstd` is not. A missing
one is handled: the row is recorded as `null` rather than skipped.

Also useful, not required: `binutils` for `strip`, which
`bench/binary-size/measure.py` uses for the stripped size (recorded as `null`,
with the reason, when absent).

## The vendor and SDK harnesses

Two more, and only if you are running those directories:

```sh
# bench/otlp-node — drives logpress with the real OpenTelemetry JS SDK
sudo apt install nodejs npm     # or nvm; anything current is fine
(cd bench/otlp-node && npm install)

# bench/openobserve, bench/signoz-selfhost, bench/metrics-baseline,
# bench/otlp-collector, bench/metrics-corpus — all bring up compose stacks
sudo apt install docker.io docker-compose-plugin
sudo usermod -aG docker "$USER"   # then log out and back in
```

## macOS

`/usr/bin/time`, `nc` and `perl` all ship with the system. `brew install zstd`
if you want the storage comparison rows. Docker Desktop or colima for the
vendor stacks.

---

## Point scratch at a real disk

This is the second thing that gives you wrong numbers quietly.

On systemd >= 256, on Fedora, on Arch, and anywhere with `tmpfs /tmp` in
`/etc/fstab`, **`/tmp` is RAM**. A durability or on-disk-size benchmark run
there is measuring memory. It does not fail — it comes out *faster*, which
reads as a win.

By default the harnesses that have been fixed put their working directories
under `bench/out/scratch/`, inside the repo, on the same filesystem as the
corpora they read. That is usually what you want. Override it when the repo
lives somewhere unsuitable — a network mount, a small root volume, an
overlayfs in a container:

```sh
export LOGPRESS_BENCH_SCRATCH=/mnt/bench/logpress-scratch
```

`bench/common/scratch.py` looks up what filesystem that actually is and
**raises** on `tmpfs` or `ramfs`, whether the path came from the environment or
the default. It also records the filesystem type in every result file, so a
reader can tell what a number was measured on.

Check the whole setup before you trust a run:

```sh
scripts/bench-portability-check.sh --campaign-only   # the path being repaired
scripts/bench-portability-check.sh                   # everything
```

Both exit non-zero today. `--campaign-only` is the number the campaign drives
to zero and the one worth wiring into anything automated; the unscoped run is
the backlog.

It also runs `bench/common/scratch.py`'s selftest, which proves the mount-point
matching that the tmpfs guard depends on. Roughly 65 harnesses here have not
been through the Linux campaign yet; that script names every one and says which
hazard it carries, so nothing is broken-but-invisible.

## Corpora

`bench/data/` is gitignored and holds the Loghub-2.0 corpora
(`lh2_Spark`, `lh2_Thunderbird`, `lh2_HDFS`, `lh2_OpenStack`, `lh2_Hadoop`).
Harnesses skip a corpus that is not present and say so; they do not fail.

## Running one

Every harness is a `measure.py` taking `--out`, and every one of them needs a
release binary that it will **not** build for you:

```sh
cargo build --release
python3 bench/storage/measure.py     --out bench/out/storage.json
python3 bench/binary-size/measure.py --out bench/out/binary-size.json
```

Results land in `bench/out/` (gitignored). `bench/results/` holds the published
ones, and a file there that no script writes is a file nobody can reproduce —
which is why these two exist.

## Stamping a run, and what reads the stamp

Every harness should put `hostinfo.taken_on()` and `hostinfo.binary_stamp(...)`
in what it writes. Not bookkeeping:

```json
"date": "2026-08-31",
"binary": {"path": "…", "sha256": "…", "version": "logpress 0.1.0 (1b1e2565db5e …)"}
```

`scripts/figures.py` reads the commit out of that `version` string. When a
document quotes a result file, the check asks whether any commit touching the
code that figure depends on has landed since the run — and reports the figure
*unverified* when one has. That is the failure `bench/results/real-datasets.json`
had for twelve days and no citation could catch: the quote was faithful and the
file underneath it had gone stale.

Roughly fifteen harnesses here still write no date. They are not broken, and
`figures.py` falls back to the commit that added the file, which is an upper
bound on when the run happened; but the fallback is coarser than the truth and
the harness is the only thing that knows the truth. Adding the two calls is a
two-line change and there is no reason to leave it.
