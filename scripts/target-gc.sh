#!/usr/bin/env bash
# Removes target/debug wholesale once it passes a size ceiling: cargo never
# garbage-collects incremental output, and past a few GB it spends longer
# sifting stale state than compiling.
#
#     scripts/target-gc.sh            # clean if over the threshold
#     scripts/target-gc.sh --report   # say what it would do, change nothing
#     LOGPRESS_TARGET_MAX_GB=20 ...   # a different ceiling
#     LOGPRESS_TARGET_GC=0 ...        # off
set -euo pipefail

cd "$(dirname "$0")/.."

max_gb="${LOGPRESS_TARGET_MAX_GB:-10}"
report_only=0
[ "${1:-}" = "--report" ] && report_only=1

if [ "${LOGPRESS_TARGET_GC:-1}" = "0" ]; then
  exit 0
fi

# An agent or a benchmark building into its own directory is not ours to clean,
# and its size says nothing about this one.
if [ -n "${CARGO_TARGET_DIR:-}" ]; then
  exit 0
fi

# client/src-tauri declares its own [workspace], so cargo clean at the root
# never touches its target dir either.
roots="target client/src-tauri/target"

# Cargo's lock doesn't protect against this script, and several agents often
# compile at once; a skipped collection costs nothing since the next build checks again.
building=0
if pgrep -x cargo >/dev/null 2>&1 || pgrep -x rustc >/dev/null 2>&1; then
  building=1
fi

collected=0
for root in $roots; do
  [ -d "$root/debug" ] || continue

  # du measures actual size rather than a proxy like entry count.
  kb=$(du -sk "$root/debug" 2>/dev/null | awk '{print $1}')
  gb=$(awk -v k="$kb" 'BEGIN { printf "%.1f", k / 1048576 }')
  over=$(awk -v k="$kb" -v m="$max_gb" 'BEGIN { print (k / 1048576 > m) ? 1 : 0 }')

  if [ "$over" = "0" ]; then
    [ "$report_only" = "1" ] && echo "$root/debug is ${gb} GB, under the ${max_gb} GB ceiling"
    continue
  fi

  if [ "$report_only" = "1" ]; then
    echo "$root/debug is ${gb} GB, over the ${max_gb} GB ceiling — would remove it"
    echo "  incremental dirs: $(ls "$root/debug/incremental" 2>/dev/null | wc -l | tr -d ' ')"
    echo "  deps entries:     $(ls "$root/debug/deps" 2>/dev/null | wc -l | tr -d ' ')"
    continue
  fi

  if [ "$building" = "1" ]; then
    echo "$root/debug is ${gb} GB, but a build is running — leaving it alone"
    continue
  fi

  # Re-checked here: the du above can take long enough for a build to start in between.
  if pgrep -x cargo >/dev/null 2>&1 || pgrep -x rustc >/dev/null 2>&1; then
    echo "$root/debug is ${gb} GB, but a build started while this was measuring \
-- leaving it alone"
    continue
  fi

  echo "$root/debug is ${gb} GB, over the ${max_gb} GB ceiling."
  echo "Removing it: cargo does not collect its own incremental output, and past"
  echo "a few GB the stale state costs more than it saves. One rebuild, ~1 minute."
  # Best effort, never fatal: this is the first step of make verify, and a
  # cache that can't be tidied shouldn't block the tests.
  rm -rf "$root/debug" 2>/dev/null || {
    echo "could not remove $root/debug -- something is writing to it. Skipping."
    continue
  }
  collected=1
done

if [ "$collected" = "1" ]; then
  echo "Set LOGPRESS_TARGET_MAX_GB to change the ceiling, or"
  echo "LOGPRESS_TARGET_GC=0 to turn this off."
fi
