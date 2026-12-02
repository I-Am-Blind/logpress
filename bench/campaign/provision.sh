#!/usr/bin/env bash
# Set up one benchmark host, identically, on either architecture.
#
# Setting up each host by hand risks two machines differing in ways no result
# file records, and a campaign whose two halves aren't comparable is worth
# less than one half measured properly.
#
# Idempotent: safe to re-run. Ubuntu 24.04, aarch64 or x86_64.
#
#   ./provision.sh --commit <sha> [--disk /dev/sdc] [--repo <url>]
set -euo pipefail

COMMIT=""
DISK=""
REPO="${REPO:-}"
BENCH=/bench            # where the measured Premium SSD P20 gets mounted
# The floor rustup installs before the repo exists; it does not decide what
# builds the binary. rust-toolchain.toml pins channel = "stable", so the
# build step below prints the toolchain that actually did the work.
MSRV=1.88

while [ $# -gt 0 ]; do
  case "$1" in
    --commit) COMMIT="$2"; shift 2 ;;
    --disk)   DISK="$2";   shift 2 ;;
    --repo)   REPO="$2";   shift 2 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done

say()  { printf '\n\033[1m== %s\033[0m\n' "$*"; }
die()  { printf '\n\033[31m%s\033[0m\n' "$*" >&2; exit 1; }

ARCH="$(uname -m)"
say "provisioning $(hostname) — $ARCH"

# time is listed first: without it, hostinfo.time_wrapper() returns None and
# every peak-RSS field goes silently null.
say "system packages"
export DEBIAN_FRONTEND=noninteractive
sudo apt-get update -qq
sudo apt-get install -y -qq \
  time \
  netcat-openbsd \
  perl \
  zstd \
  gzip \
  build-essential \
  pkg-config \
  git \
  curl \
  python3 \
  jq
command -v /usr/bin/time >/dev/null || die "/usr/bin/time is still missing after install"
echo "  /usr/bin/time        $(/usr/bin/time --version 2>&1 | head -1)"
echo "  python3              $(python3 --version)"

say "rust toolchain"
if ! command -v rustc >/dev/null 2>&1; then
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
    | sh -s -- -y --default-toolchain "$MSRV" --profile minimal
fi
# shellcheck disable=SC1091
[ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"
command -v rustc >/dev/null || die "rustc is not on PATH after rustup"
echo "  rustc                $(rustc --version)"
echo "  cargo                $(cargo --version)"

# cargo-nextest: make verify uses it. Pinned, since unpinned resolves to a
# version needing a newer rustc than this script just installed.
command -v cargo-nextest >/dev/null 2>&1 || \
  cargo install cargo-nextest --locked --version 0.9.114 -q
echo "  nextest              $(cargo nextest --version 2>&1 | head -1)"

# Only the OpenObserve head-to-head needs it; installed anyway so the host
# is complete.
say "docker"
if ! command -v docker >/dev/null 2>&1; then
  sudo apt-get install -y -qq docker.io
  sudo usermod -aG docker "$USER" || true
  echo "  installed — log out and back in for the group to take effect"
else
  echo "  $(docker --version)"
fi

# Every measurement lands on a Premium SSD v1 P20, on both hosts -- not the
# OS disk, and not NVMe, since no available x86 size has one. v2 was tried:
# it creates regionally but cannot attach to a regional VM, and Azure only
# says so at attach time.
say "measured filesystem"
if [ -n "$DISK" ]; then
  # sudo blkid -p, not bare blkid: unprivileged, blkid falls back to the udev
  # cache and exits 0 on a cache miss, reading a blank disk as "formatted".
  # -p forces a real probe.
  if ! sudo blkid -p "$DISK" >/dev/null 2>&1; then
    echo "  formatting $DISK as ext4"
    # -O fast_commit must be set at mkfs time; there is no tune2fs for it
    # afterwards. The agent fsyncs the ingest WAL before ACKing a batch, so
    # fsync latency sits on the acknowledged write path of every benchmark
    # this host runs -- reformat rather than leave an older disk without it.
    sudo mkfs.ext4 -q -F -O fast_commit "$DISK"
  fi
  sudo mkdir -p "$BENCH"
  mountpoint -q "$BENCH" || sudo mount "$DISK" "$BENCH"
  UUID="$(sudo blkid -s UUID -o value "$DISK")"
  grep -q "$UUID" /etc/fstab || \
    echo "UUID=$UUID $BENCH ext4 defaults,nofail 0 2" | sudo tee -a /etc/fstab >/dev/null
  sudo chown -R "$USER:$USER" "$BENCH"
fi
mountpoint -q "$BENCH" || die "$BENCH is not a mount point; pass --disk"
FS="$(findmnt -no FSTYPE "$BENCH")"
case "$FS" in
  tmpfs|ramfs) die "$BENCH is $FS, which is memory. Every durability number would be wrong, and wrong in the flattering direction." ;;
esac
echo "  $BENCH               $FS on $(findmnt -no SOURCE "$BENCH"), $(df -h --output=size "$BENCH" | tail -1 | tr -d ' ') "

say "repository"
[ -n "$COMMIT" ] || die "--commit is required; a benchmark of an unnamed tree is a benchmark of nothing"
SRC="$BENCH/logpress"
if [ ! -d "$SRC/.git" ]; then
  [ -n "$REPO" ] || die "no checkout at $SRC and no --repo given"
  git clone -q "$REPO" "$SRC"
fi
cd "$SRC"
# --force: a stale local change on the host would make it measure a fork.
git fetch -q --all
git checkout -q --force "$COMMIT"
git clean -qfd
echo "  commit               $(git rev-parse --short HEAD)  $(git log -1 --format=%s | cut -c1-56)"
git diff --quiet && git diff --cached --quiet || die "the tree is dirty after a forced checkout"

say "build"
cargo build --release -q
BIN="$SRC/target/release/logpress"
[ -x "$BIN" ] || die "$BIN was not produced"
echo "  binary               $(stat -c%s "$BIN") bytes"
echo "  sha256               $(sha256sum "$BIN" | cut -c1-16)"
# From inside the checkout, so rust-toolchain.toml has had its say.
echo "  built by             $(rustc --version)"

say "host"
python3 - "$SRC" <<'PYEOF'
import importlib.util, json, sys, os
spec = importlib.util.spec_from_file_location(
    "h", os.path.join(sys.argv[1], "bench", "common", "hostinfo.py"))
h = importlib.util.module_from_spec(spec); spec.loader.exec_module(h)
print(json.dumps(h.host(), indent=1))
PYEOF

say "next"
echo "  corpora into $SRC/bench/data/, then:"
echo "    make verify          # LOGPRESS_BENCH_SCRATCH must NOT be set: the"
echo "                         # suite refuses to run with a LOGPRESS_* variable"
echo "                         # in the environment, on purpose"
echo "    export LOGPRESS_BENCH_SCRATCH=$BENCH/scratch"
echo "    ./scripts/bench-portability-check.sh --campaign-only"
echo "    ./bench/campaign/run.sh --dry-run"
