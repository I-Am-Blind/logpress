#!/usr/bin/env bash
# Bring up the metrics corpus capture stack.
#
# Every docker command is scoped with `-p logpress-metrics-corpus` and this
# directory's compose.yaml, so it can only ever touch resources belonging to
# this project. It never stops, removes or prunes anything else.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")"

PROJECT=logpress-metrics-corpus

# Pinned versions and ports live in .env.example, which is tracked. Copy it to
# .env to override locally; that copy wins and is not committed. Passed
# explicitly because Compose only auto-loads `.env`.
ENV_FILE=.env.example
[[ -f .env ]] && ENV_FILE=.env

exec docker compose -p "$PROJECT" --env-file "$ENV_FILE" -f compose.yaml \
  up -d --wait --wait-timeout 300 "$@"
