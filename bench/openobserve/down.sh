#!/usr/bin/env bash
# Stop and remove this project's container and network. `-v` also deletes the
# bind-mounted data directory, which is what a fresh corpus run needs.
#
# The delete needs sudo on Linux and does not on macOS, and getting that wrong
# is expensive rather than annoying. OpenObserve's container runs as root
# (`User: "0"`), so on Linux every file under ./data is root-owned and a plain
# `rm -rf data` fails with EPERM. Docker Desktop on macOS maps ownership back to
# the host user, so the same line succeeds there. A silent failure here does not
# look like a failure: the next run starts on top of the previous run's data,
# loads the same corpus again, and reports roughly double the bytes with every
# row present exactly twice. That happened, on the five-corpus run, and is why
# this script now checks its own work and why measure.py asserts the store is
# empty before it loads anything.
set -euo pipefail
cd "$(dirname "$0")"
docker compose -p logpress-openobserve --env-file .env down --remove-orphans
if [ "${1:-}" = "-v" ]; then
  rm -rf data 2>/dev/null || sudo rm -rf data
  if [ -e data ]; then
    echo "FATAL: ./data still exists after rm; refusing to pretend it is gone" >&2
    exit 1
  fi
  echo "removed ./data"
fi
