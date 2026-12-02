#!/usr/bin/env bash
# Start the pinned OpenObserve node. Hard-scoped to this project name and this
# directory's compose.yaml -- it cannot touch a container or volume it did not
# create, and there is no `prune` anywhere in this directory.
set -euo pipefail
cd "$(dirname "$0")"
[ -f .env ] || cp .env.example .env
mkdir -p data
docker compose -p logpress-openobserve --env-file .env up -d
echo -n "waiting for health"
for _ in $(seq 1 120); do
  if curl -sf "http://127.0.0.1:$(grep ^OO_HTTP_PORT .env | cut -d= -f2)/healthz" >/dev/null; then
    echo " ok"; exit 0
  fi
  echo -n "."; sleep 1
done
echo " timed out"; exit 1
