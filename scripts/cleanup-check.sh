#!/usr/bin/env bash
# Checks every item deferred from the parallel build against the condition
# that proves it done. Exits non-zero while anything is outstanding.
set -uo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
export PATH="$HOME/.cargo/bin:$PATH"

fail=0

# Every path this file names must exist, or a check against a moved file
# reports on grep's error instead of the condition.
missing=0
for p in $(grep -oE '(crates|docs|scripts|\.github)/[A-Za-z0-9_./-]+' "$0" | sort -u); do
  [ -e "$p" ] || { printf '  STALE PATH   %s\n' "$p"; missing=1; }
done
[ "$missing" -eq 0 ] || { echo; echo "Fix the paths above: these checks are not checking anything."; exit 1; }

check() { # check <description> <command...>  -- exit 0 means STILL OUTSTANDING
  local what="$1"; shift
  if "$@" >/dev/null 2>&1; then
    printf '  outstanding  %s\n' "$what"; fail=1
  else
    printf '  done         %s\n' "$what"
  fi
}
absent()  { ! grep -rqF "$1" "${@:2}"; }
present() {   grep -rqF "$1" "${@:2}"; }

echo "Wiring"
check "query/cmd.rs binds the query server"   absent "query::api::Server::bind" crates/query/src/cmd.rs
check "main.rs exposes reindex"               absent "reindex" crates/agent/src/main.rs
# `present`, not `absent`: the marker still being there is what's outstanding.
check "capture counters are read by something"  present "TEMPORARY. Written by the capture work" crates/store/src/
check "http1.rs dead_code allow removed"           grep -qF '#![allow(dead_code)]' crates/wire/src/http1.rs
check "query/api.rs dead_code allow removed" grep -qF '#![allow(dead_code)]' crates/query/src/api.rs
check "query/cmd.rs exposes the rollup query" absent "rollup_query" crates/query/src/cmd.rs
check "config refuses a short rollup limit"   absent "rollup_max_age_days" crates/config/src/
check "rollup dead_code allows removed"       present "TEMPORARY. The rollup query surface" crates/store/src/
check "stats reports the trace-context counters" absent "trace_context_lines" crates/store/src/

echo "Duplication folded back"
check "otlp/http.rs uses the shared http1 module" absent "logpress_wire::http1::" crates/receivers/src/otlp_receiver/http.rs
check "block counting lives in store.rs"      present "fn count_candidate_blocks" crates/query/src/api.rs
check "one JSON row writer, not two"          absent "query::api::write_row" crates/query/src/cmd.rs
# query/api.rs's own compare is weaker: it divides by expected.len() and is
# total only because load_token refuses an empty file.
check "one constant-time compare, not two"    present "fn constant_time_eq" crates/query/src/api.rs

echo "Formatting and lint"
fmt=$(cargo fmt --all -- --check 2>/dev/null | grep -c '^Diff in')
cly=$(cargo clippy --workspace --all-targets 2>&1 | grep -c '^warning:')
printf '  rustfmt diffs: %s (must be 0)\n' "$fmt"
printf '  clippy warnings: %s (must be 0)\n' "$cly"
[ "$fmt" -eq 0 ] || fail=1
[ "$cly" -eq 0 ] || fail=1

# Asks whether a lint failure can pass CI: a single continue-on-error
# anywhere in the file would let it, since make ci is one step.
echo "CI honesty"
check "CI cannot pass a lint failure"         present "continue-on-error" .github/workflows/ci.yml

echo "Docs"
check "ARCHITECTURE.md lists the distro"      absent "sdk/node/otel" docs/ARCHITECTURE.md

echo
if [ "$fail" -eq 0 ]; then echo "All clear."; else echo "Items outstanding."; fi
exit "$fail"
