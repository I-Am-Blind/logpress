#!/usr/bin/env bash
# Tear down the metrics corpus capture stack, and nothing else.
#
# Scoped to the project name. It is never a `docker system prune`.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")"

PROJECT=logpress-metrics-corpus
ENV_FILE=.env.example
[[ -f .env ]] && ENV_FILE=.env

ARGS=(down --remove-orphans)
[[ "${1:-}" == "--volumes" || "${1:-}" == "-v" ]] && ARGS+=(--volumes)

docker compose -p "$PROJECT" --env-file "$ENV_FILE" -f compose.yaml "${ARGS[@]}"
echo "removed project $PROJECT; nothing outside it was touched"
