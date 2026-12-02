#!/usr/bin/env bash
# Bring up the metrics storage baseline stack.
#
# Every docker command here is scoped with `-p logpress-metrics-baseline` and this
# directory's compose.yaml, so it can only ever create or touch resources that
# belong to this project. It never stops, removes or prunes anything else.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")"

PROJECT=logpress-metrics-baseline

# Pinned versions and host ports live in .env.example, which is tracked. Copy
# it to .env to override anything locally; that copy wins when it exists and
# is not committed. Passed explicitly because Compose only auto-loads `.env`.
ENV_FILE=.env.example
[[ -f .env ]] && ENV_FILE=.env

exec docker compose -p "$PROJECT" --env-file "$ENV_FILE" -f compose.yaml \
  up -d --wait --wait-timeout 600 "$@"
