#!/usr/bin/env bash
# Tear down the SigNoz self-host comparison stack.
#
# Scoped to `-p logpress-signoz` + this directory's compose.yaml: it removes
# only the containers, network and (with --volumes) the volumes this project
# created. It is never a `docker system prune`.
#
#   ./down.sh              containers + network, data volumes kept
#   ./down.sh --volumes    also delete this project's four data volumes
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")"

PROJECT=logpress-signoz

# See up.sh: .env.example is the tracked default, a local .env overrides it.
ENV_FILE=.env.example
[[ -f .env ]] && ENV_FILE=.env

VOLUMES=()
for arg in "$@"; do
  case "$arg" in
    --volumes|-v) VOLUMES=(--volumes) ;;
    *) echo "unknown argument: $arg" >&2; exit 2 ;;
  esac
done

docker compose -p "$PROJECT" --env-file "$ENV_FILE" -f compose.yaml \
  down --remove-orphans "${VOLUMES[@]+"${VOLUMES[@]}"}"

echo "removed project $PROJECT; nothing outside it was touched"
