#!/usr/bin/env bash
# Finds patterns that make a bench/ harness lie silently on Linux (hard-coded
# /tmp, BSD-only RSS parsing, shasum, ps -M, awk interval braces, typed
# machine info). Exits non-zero while any offender remains.
#
#   scripts/bench-portability-check.sh                  everything
#   scripts/bench-portability-check.sh --campaign-only  just the path being fixed
#
# Expected to FAIL today outside --campaign-only.
set -uo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

# Two ways to excuse a hit: this table (path:hazard, or path:* for all) for a
# file that is correct by construction, and the inline marker "portability-ok"
# for a one-off. A repaired harness gets its entry removed, not added here.
ALLOW=(
  "scripts/bench-portability-check.sh:*"
  #   ^ this file names every pattern it hunts for, so it matches all of them.
  "bench/common/scratch.py:tmpfs"
  #   ^ the module that refuses tmpfs; its docstring and test fixture spell /tmp out.
  "bench/common/hostinfo.py:rss"
  #   ^ the module that tells BSD and GNU /usr/bin/time apart; it must contain
  #     the BSD wording to do so.
)

MARKER="portability-ok"

# The chain that must run end to end on Linux before a number is re-taken.
# Add a directory here as the campaign adopts it.
CAMPAIGN_PATHS=(bench/common bench/storage bench/binary-size bench/ingest-parallel scripts)
ALL_PATHS=(bench scripts)

SCOPE="everything under bench/ and scripts/"
PATHS=("${ALL_PATHS[@]}")
case "${1:-}" in
  --campaign-only)
    SCOPE="the campaign path (${CAMPAIGN_PATHS[*]})"
    PATHS=("${CAMPAIGN_PATHS[@]}")
    ;;
  ""|--all) ;;
  -h|--help)
    # Prints the header comment above, so help text and script can't drift apart.
    sed -n '2,$ { /^#/!q; s/^#[[:space:]]\{0,1\}//; p; }' "$0"
    exit 0
    ;;
  *)
    echo "unknown argument: $1   (try --campaign-only, --all, --help)" >&2
    exit 2
    ;;
esac

# An adopted path that doesn't exist yet must not widen the scan to the whole
# tree, and must not make grep fail either.
EXISTING=()
for p in "${PATHS[@]}"; do [ -e "$p" ] && EXISTING+=("$p"); done
if [ "${#EXISTING[@]}" -eq 0 ]; then
  echo "none of the scoped paths exist: ${PATHS[*]}" >&2
  exit 2
fi

# Generated and vendored trees are not ours to fix and would drown the signal.
SKIP=(--exclude-dir=__pycache__ --exclude-dir=node_modules --exclude-dir=target
      --exclude-dir=data --exclude-dir=out --exclude-dir=.git)
# Harness sources only; prose mentioning /tmp is not a benchmark that runs there.
ONLY=(--include='*.py' --include='*.sh' --include='*.js')

TOTAL_SITES=0
TOTAL_FILES=0
HAZARDS_HIT=0
SUMMARY=""
NEED_BLANK=0

allowed() { # allowed <file> <hazard>
  local entry
  for entry in "${ALLOW[@]}"; do
    [ "${entry%%:*}" = "$1" ] || continue
    [ "${entry##*:}" = "*" ] && return 0
    [ "${entry##*:}" = "$2" ] && return 0
  done
  return 1
}

report() { # report <hazard-id> <headline> <why>   -- reads file:line:text on stdin
  local id="$1" headline="$2" why="$3"
  local kept="" sites=0 files=0 last=""
  local line file text
  while IFS= read -r line; do
    [ -z "$line" ] && continue
    file="${line%%:*}"
    allowed "$file" "$id" && continue
    case "$line" in *"$MARKER"*) continue ;; esac

    # Skip whole-line comments: a repaired harness often keeps one explaining
    # the old bug, and flagging that would force an exemption marker on every fix.
    text="${line#*:}"; text="${text#*:}"
    text="${text#"${text%%[![:space:]]*}"}"
    case "$text" in '#'*|'//'*) continue ;; esac

    kept="$kept$line"$'\n'
    sites=$((sites + 1))
    [ "$file" != "$last" ] && { files=$((files + 1)); last="$file"; }
  done

  if [ "$sites" -eq 0 ]; then
    printf '  %-12s clean\n' "$id"
    SUMMARY="$SUMMARY$(printf '  %-12s %s' "$id" "clean")"$'\n'
    NEED_BLANK=1
    return
  fi
  NEED_BLANK=0

  local s="sites" fl="files"
  [ "$sites" -eq 1 ] && s="site"
  [ "$files" -eq 1 ] && fl="file"
  HAZARDS_HIT=$((HAZARDS_HIT + 1))
  TOTAL_SITES=$((TOTAL_SITES + sites))
  TOTAL_FILES=$((TOTAL_FILES + files))
  printf '  %-12s %d %s in %d %s -- %s\n' "$id" "$sites" "$s" "$files" "$fl" "$headline"
  printf '               %s\n' "$why"
  # file:line, then the offending text with leading whitespace trimmed.
  printf '%s' "$kept" | while IFS= read -r line; do
    printf '      %s\n' "$(printf '%s' "$line" | sed 's/^\([^:]*:[0-9]*\):[[:space:]]*/\1  /' | cut -c1-160)"
  done
  echo
  SUMMARY="$SUMMARY$(printf '  %-12s %d %s in %d %s' "$id" "$sites" "$s" "$files" "$fl")"$'\n'
}

echo "Linux portability check -- scope: $SCOPE"
echo

# Each hazard feeds `report` through process substitution, never a pipe: a
# pipe would run `report` in a subshell and TOTAL_SITES would stay zero.

# 1. tmpfs. The one that flatters rather than fails.
report tmpfs \
  'hard-coded /tmp instead of bench/common/scratch.py' \
  'on systemd >= 256, Fedora, Arch and any fstab with tmpfs /tmp, /tmp is RAM. A durability or on-disk-size number taken there is a memory benchmark, and it COMES OUT FASTER, so it reads as a win rather than a bug.' \
  < <(grep -rnE '(^|[^A-Za-z0-9_./-])/tmp/' "${ONLY[@]}" "${SKIP[@]}" "${EXISTING[@]}" 2>/dev/null)

# 2. BSD /usr/bin/time. Case-sensitive match on lowercase "maximum" finds the
#    BSD-only parsers; GNU prints "Maximum resident set size (kbytes)".
report rss \
  'BSD /usr/bin/time -l, or the BSD peak-RSS wording' \
  'GNU time wants -v and prints "Maximum resident set size (kbytes)" -- capital M, and in KILOBYTES where BSD gives BYTES. The BSD regex does not error on Linux, it just never matches, so every rss field comes out null. Use hostinfo.time_wrapper() and hostinfo.peak_rss_bytes().' \
  < <(grep -rnE '/usr/bin/time.*-l|maximum resident set size' "${ONLY[@]}" "${SKIP[@]}" "${EXISTING[@]}" 2>/dev/null)

# 3. shasum is perl. sha256sum is coreutils.
report shasum \
  'shasum(1), which is a perl script' \
  'a minimal Debian/Ubuntu image has coreutils (sha256sum) but not necessarily perl. "shasum: command not found" inside a $(...) yields an EMPTY digest, and an A/B guard comparing two empty strings concludes the two binaries are identical.' \
  < <(grep -rnw 'shasum' "${ONLY[@]}" "${SKIP[@]}" "${EXISTING[@]}" 2>/dev/null)

# 4. ps -M means two unrelated things.
report ps-M \
  'ps -M' \
  'on macOS -M lists a process thread. In procps-ng -M is "display security context" (SELinux). Same flag, no error, different output -- a thread count becomes a column of "-".' \
  < <(grep -rnE 'ps +-[A-Za-z]*M' "${ONLY[@]}" "${SKIP[@]}" "${EXISTING[@]}" 2>/dev/null)

# 5. ERE interval braces inside an awk program.
report awk-braces \
  'ERE interval braces like {26} in an awk program' \
  'Ubuntu default awk is mawk, which does not implement intervals. The pattern simply never matches and the sum prints 0 -- a real number replaced by a zero, with no diagnostic anywhere.' \
  < <(grep -rn 'awk' "${ONLY[@]}" "${SKIP[@]}" "${EXISTING[@]}" 2>/dev/null |
      grep -E '\{[0-9]+(,[0-9]*)?\}')

# 6. A hand-rolled machine block, detected by the result-file key rather than
#    the call that builds it: there are several of those and only one key.
report hostinfo \
  'a hand-rolled machine block instead of bench/common/hostinfo.py' \
  'these strings are typed, not measured -- several say "darwin 25.5.0, arm64" as a literal. On a Linux run they stay exactly as wrong as they were, and none carries arch and core count beside the number, which is what a two-architecture campaign cannot do without.' \
  < <(grep -rlE '"(machine|hardware)":' "${ONLY[@]}" "${SKIP[@]}" "${EXISTING[@]}" 2>/dev/null |
      sort | while IFS= read -r f; do
        # Importing hostinfo is the fix, so a file that does is not an offender.
        grep -q 'hostinfo' "$f" && continue
        grep -nE '"(machine|hardware)":' "$f" | sed "s|^|$f:|"
      done)

# The tmpfs guard's mount-point matching can't be exercised on macOS (no
# /proc/mounts), so scratch.selftest() runs it against a fixture instead.
[ "$NEED_BLANK" -eq 1 ] && echo
echo "bench/common/scratch.py selftest"
if scratch_out="$(python3 bench/common/scratch.py 2>&1)"; then
  printf '%s\n' "$scratch_out" | sed 's/^/  /'
  selftest_fail=0
else
  printf '%s\n' "$scratch_out" | sed 's/^/  /'
  echo "  SELFTEST FAILED -- the tmpfs guard cannot be trusted"
  selftest_fail=1
fi
echo

echo "Summary -- $SCOPE"
printf '%s' "$SUMMARY"
if [ "$TOTAL_SITES" -eq 0 ] && [ "$selftest_fail" -eq 0 ]; then
  echo
  echo "PORTABLE: 0 sites, 6 hazards clean, scratch selftest passes."
  exit 0
fi
echo
echo "NOT PORTABLE: $TOTAL_SITES sites in $TOTAL_FILES files across $HAZARDS_HIT of 6 hazards."
echo "Every one of these fails silently on Linux -- wrong numbers, not error messages."
exit 1
