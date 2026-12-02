#!/bin/sh
# Copies a logpress engine binary to the place Tauri bundles it from:
#
#   client/src-tauri/binaries/logpress-<rust target triple>[.exe]
#
# `bundle.externalBin` in tauri.conf.json names that file, so `tauri build`
# ships the engine inside the app, and `tauri dev` copies it beside the dev
# executable, where the client looks first.
#
# Usage:
#   client/scripts/stage-engine.sh                      # target/release/logpress, host triple
#   client/scripts/stage-engine.sh <path-to-logpress>   # a given binary, host triple
#   client/scripts/stage-engine.sh <path-to-logpress> <target-triple>
#
# It prints the staged path. It never builds the engine.
set -eu

here=$(cd "$(dirname "$0")" && pwd)
client=$(dirname "$here")
repo=$(dirname "$client")

triple=${2:-}
if [ -z "$triple" ]; then
  if ! command -v rustc >/dev/null 2>&1; then
    echo "stage-engine: rustc is not on PATH, so the host target triple is unknown; pass it as the second argument" >&2
    exit 2
  fi
  triple=$(rustc -vV | sed -n 's/^host: //p')
fi
if [ -z "$triple" ]; then
  echo "stage-engine: could not read the host target triple from rustc -vV" >&2
  exit 2
fi

suffix=
case "$triple" in
  *windows*) suffix=.exe ;;
esac

src=${1:-$repo/target/release/logpress}
if [ ! -f "$src" ] && [ -f "$src$suffix" ]; then
  src=$src$suffix
fi
if [ ! -f "$src" ]; then
  echo "stage-engine: no engine at $src" >&2
  echo "stage-engine: build it with 'cargo build --release' at the repository root, or pass the path of one" >&2
  exit 1
fi

dest_dir=$client/src-tauri/binaries
dest=$dest_dir/logpress-$triple$suffix
mkdir -p "$dest_dir"
cp "$src" "$dest"
chmod 755 "$dest"
echo "$dest"
