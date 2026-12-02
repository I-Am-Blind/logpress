#!/usr/bin/env bash
# Proves a refactor changed nothing that matters: behaviour (make ci), stored
# bytes (block and trace digests), and query speed (bench/common/probes.py,
# against a tolerance, since a machine is not a constant).
#
#     scripts/refactor-guard.sh --record     # write the baseline, on a clean tree
#     scripts/refactor-guard.sh              # compare against it
#     scripts/refactor-guard.sh --probes-only [--record]   # the same, without make ci
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
BASE="bench/out/refactor-baseline.json"
STORE="bench/data/spark3m-store"
TRACES="bench/data/guard-traces/store"
TEXT="bench/data/guard-traces/corpus/text/20260701.log"
SCRATCH="bench/out/scratch/guard-store"
TRACE_SCRATCH="bench/out/scratch/guard-traces"
INGEST_SCRATCH="bench/out/scratch/guard-ingest"
TOLERANCE="${GUARD_TOLERANCE:-1.20}"

# Shared with bench/refactor-cost/measure.py, so a probe added to one isn't
# missed by the other.
PROBES="bench/common/probes.py"
[ -f "$PROBES" ] || { echo "no $PROBES"; exit 1; }

BIN=target/release/logpress
[ -x "$BIN" ] || { echo "no $BIN. cargo build --release first."; exit 1; }
[ -d "$STORE" ] || { echo "no $STORE. See docs/BENCHMARKS.md section 4."; exit 1; }
if [ ! -d "$TRACES" ] || [ ! -f "$TEXT" ]; then
  echo "no $TRACES or no $TEXT. python3 bench/refactor-cost/fixture.py builds both."
  exit 1
fi

mode="compare"
ci=1
for arg in "$@"; do
  case "$arg" in
    --record) mode="record" ;;
    --probes-only) ci=0 ;;
    *) echo "usage: $0 [--record] [--probes-only]"; exit 2 ;;
  esac
done

# Hashes every block's id, length and payload, in id order, so a baseline is
# never compared against a rebuilt or replaced fixture without noticing.
payloads() {
  for day in "$1"/logs-*.db; do
    sqlite3 "file:$day?mode=ro&immutable=1" \
      "SELECT id, length(payload), hex(payload) FROM blocks ORDER BY id;"
  done
}

sha() {
  shasum -a 256 | cut -d' ' -f1
}

# Runs every probe against the scratch copies; probes.py owns warmup and medians.
measure() {
  python3 "$PROBES" --binary "$BIN" --store "$SCRATCH" --traces "$TRACE_SCRATCH" \
    --text "$TEXT" --scratch "$INGEST_SCRATCH"
}

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

scratch_copy() {
  rm -rf "$2"
  mkdir -p "$(dirname "$2")"
  cp -R "$1" "$2"
  rm -rf "$2/query-cache" "$2"/*-shm "$2"/*-wal "$2/lock"
}
scratch_copy "$STORE" "$SCRATCH"
scratch_copy "$TRACES" "$TRACE_SCRATCH"

echo "== behaviour"
if [ "$ci" = 0 ]; then
  echo "  make ci                skipped (--probes-only)"
elif make ci >"$TMP/ci.log" 2>&1; then
  echo "  make ci                clean"
else
  echo "  make ci                FAILED"
  tail -25 "$TMP/ci.log"
  exit 1
fi

echo "== fixtures"
digest="$(payloads "$STORE" | sha)"
trace_digest="$({ payloads "$TRACES"; sha < "$TEXT"; } | sha)"
echo "  block payload digest   ${digest:0:16}...  $STORE"
echo "  trace fixture digest   ${trace_digest:0:16}...  $TRACES and its text day"

echo "== speed"
speed="$(measure)"
python3 -c "
import json,sys
for k, v in json.loads(sys.argv[1]).items():
    answer = f\"answer {v['answer_sha256'][:16]}...\" if 'answer_sha256' in v else ''
    if 'median_ms' in v:
        work = ' '.join(f'{n}={x}' for n, x in v['work'].items())
        print(f\"  {k:19} {v['median_ms']:8.2f} ms  {work}\")
        if answer:
            print(f\"  {'':19} {'':>8}     {answer}\")
    else:
        print(f\"  {k:19} {'answer':>8}      {v['answer_sha256'][:16]}...\")
" "$speed"

if [ "$mode" = "record" ]; then
  mkdir -p "$(dirname "$BASE")"
  python3 - "$BASE" "$digest" "$trace_digest" "$speed" <<'PY'
import json, subprocess, sys, time
out, digest, trace_digest = sys.argv[1], sys.argv[2], sys.argv[3]
speed = json.loads(sys.argv[4])
commit = subprocess.run(["git", "rev-parse", "--short", "HEAD"],
                        capture_output=True, text=True).stdout.strip()
json.dump({
    "what": "The state a refactor must not change. Written by "
            "scripts/refactor-guard.sh --record on a clean tree.",
    "commit": commit,
    "recorded": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
    "block_payload_digest": digest,
    "trace_fixture_digest": trace_digest,
    "digest_note": "sha256 over every block's id, length and payload in id "
                   "order, day file by day file: block_payload_digest over "
                   "bench/data/spark3m-store, trace_fixture_digest over "
                   "bench/data/guard-traces/store followed by the sha256 of its "
                   "text day. They pin the fixtures the probes ran over. What "
                   "the binary under test stores is the ingest probe's answer.",
    "speed": speed,
    "speed_note": "One entry per probe. A timed probe has median_ms (median of "
                  "8, warm, result cache off, compared with a tolerance because "
                  "a machine is not a constant) and work counters that must "
                  "match exactly. An answer probe reports no time of its own, "
                  "so its whole --json output is hashed instead. waterfall, "
                  "advise and ingest have both: a median and work counters, "
                  "and answer_sha256 over their answer with every timing taken "
                  "out.",
}, open(out, "w"), indent=2)
print(f"\nrecorded -> {out} at {commit}")
PY
  exit 0
fi

[ -f "$BASE" ] || { echo; echo "No baseline at $BASE. Run --record on a clean tree first."; exit 1; }

echo
echo "== against the baseline"
python3 - "$BASE" "$digest" "$trace_digest" "$speed" "$TOLERANCE" "$ci" <<'PY'
import json, sys
base = json.load(open(sys.argv[1]))
digest, trace_digest = sys.argv[2], sys.argv[3]
speed, tol, ci = json.loads(sys.argv[4]), float(sys.argv[5]), sys.argv[6] == "1"
bad = []

# A digest that moved means the fixture was rebuilt or replaced, and every
# comparison below would be between two stores, not two binaries.
for key, what, now in (
        ("block_payload_digest", "bench/data/spark3m-store", digest),
        ("trace_fixture_digest", "bench/data/guard-traces", trace_digest)):
    if key not in base:
        bad.append(f"{what} has no digest in the baseline, so nothing says the "
                   f"probes that read it ran over the bytes it was recorded "
                   f"on. Re-record on a clean tree.")
    elif now != base[key]:
        bad.append(f"FIXTURE MOVED. {what} hashes differently than at "
                   f"{base['commit']}: it was rebuilt or replaced, and the "
                   f"baseline describes other bytes. Re-record on a clean tree.")
    else:
        print(f"  {what:34} identical")

for name, want in base["speed"].items():
    got = speed.get(name)
    if not got:
        bad.append(f"{name} was measured at {base['commit']} and is missing now")
        continue

    # The answer either moved or it didn't; ingest's answer is what it stored,
    # so that moving is the on-disk format moving.
    if "answer_sha256" in want:
        ok = got.get("answer_sha256") == want["answer_sha256"]
        print(f"  {name:19} {'answer':>8}      "
              f"{'identical' if ok else 'MOVED'}")
        hashes = (f"{want['answer_sha256'][:16]}... at {base['commit']} and "
                  f"{str(got.get('answer_sha256'))[:16]}... now")
        if not ok and want.get("kind") == "ingest":
            bad.append(
                f"STORED BYTES MOVED. What `ingest-file` stores hashes {hashes}.\n"
                "    The on-disk format is a contract; a refactor must not touch it. If "
                "this was\n    intended it is not a refactor, and it needs a "
                "FORMAT_VERSION bump and SPEC.md.")
        elif not ok:
            bad.append(f"{name}: the ANSWER changed. It hashes {hashes}.")

    # An answer probe reports no time of its own, so there is nothing more to compare.
    if "median_ms" not in want:
        continue

    # Work counters are exact, and checked first since a moved counter explains a moved time.
    for counter, w in want["work"].items():
        g = got["work"].get(counter)
        if g != w:
            bad.append(f"{name}: {counter} {w} -> {g}. The command is doing a "
                       f"different amount of work, which is a behaviour change "
                       f"wearing a performance costume.")

    # Below 5 ms a query's time is dominated by setup, not its own work, so a
    # ratio there reports noise as a regression; check work shape instead.
    # The --json probes stay under the floor and are timed anyway: they are
    # within tolerance regardless, and excluding them would leave the summary
    # path unchecked for speed.
    if want["kind"] == "querystats" and want["median_ms"] < 5:
        moved = [c for c, w in want["work"].items() if got["work"].get(c) != w]
        print(f"  {name:19} {got['median_ms']:8.2f} ms  (too fast to time; work "
              f"{'MOVED' if moved else 'matches'})")
        continue

    ratio = got["median_ms"] / want["median_ms"]
    flag = "" if ratio <= tol else "  SLOWER"
    print(f"  {name:19} {got['median_ms']:8.2f} ms vs {want['median_ms']:8.2f} "
          f"  {ratio:.2f}x{flag}")
    if ratio > tol:
        bad.append(f"{name} is {ratio:.2f}x slower than {base['commit']} "
                   f"({want['median_ms']:.2f} -> {got['median_ms']:.2f} ms), "
                   f"outside the {tol:.2f}x tolerance")

# A probe measured now but missing from the baseline would otherwise be
# silently unchecked.
for name in sorted(set(speed) - set(base["speed"])):
    bad.append(f"{name} is measured now and is not in the baseline, so nothing "
               f"is comparing it. Re-record on a clean tree.")

print()
if bad:
    for b in bad:
        print(f"  REGRESSION  {b}")
    raise SystemExit(1)
if ci:
    print("  No regression. Behaviour, stored bytes and speed all match "
          f"{base['commit']}.")
else:
    print(f"  No regression in stored bytes or speed against {base['commit']}. "
          "Behaviour was not checked: --probes-only skipped make ci.")
PY
