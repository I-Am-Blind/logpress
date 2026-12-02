#!/bin/sh
# Points each cargo target directory named on the command line at a cache
# under /mnt/ci-target, keyed by runner, job and path, so a run builds only
# what changed since this runner last ran this job. Falls back to building
# in the checkout if /mnt/ci-target is not writable.
#
#     scripts/ci-target.sh target client/src-tauri/target
set -eu

ROOT=/mnt/ci-target
CAP_MB=30000

for t in "$@"; do
  if [ -d "$t" ] && [ ! -L "$t" ]; then
    echo "::warning::$t is a directory already; it is built in the checkout"
    continue
  fi
  dir="$ROOT/$RUNNER_NAME/$GITHUB_JOB/$(printf '%s' "$t" | tr / _)"
  if ! mkdir -p "$dir" 2>/dev/null; then
    echo "::warning::$ROOT is not writable; $t is built in the checkout"
    continue
  fi
  # Old dependency versions stay in the cache until something removes them.
  if [ "$(du -sm "$dir" | cut -f1)" -gt "$CAP_MB" ]; then
    echo "$dir is over $CAP_MB MB; emptying it"
    rm -rf "$dir"
    mkdir -p "$dir"
  fi
  ln -sfn "$dir" "$t"
  echo "$t -> $dir"
done
