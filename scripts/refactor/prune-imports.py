"""Remove exactly the imports rustc names as unused, by rewriting the `use`
statement instead of cutting its bytes out.

Span surgery does not work here: dropping three names from
`use crate::x::{A, B, C};` leaves `use crate::x::{, , };`. Instead this parses
the brace group, drops the named items, and re-emits it, or deletes the
statement if nothing is left. Every removal comes from a compiler message.

Two statements it will not touch, and says so instead of guessing:

  * one whose brace group holds another brace group, like a re-export list:
    splitting `{buckets::{a, b}, compact::C}` on commas would cut the inner
    group in half.
  * one it cannot find the start of, searching upward for any visibility and
    stopping at line 1.
"""
import collections
import json
import re
import subprocess
import sys

CRATE = sys.argv[1] if len(sys.argv) > 1 else "logpress-agent"

# `use`, `pub use`, `pub(crate) use`, `pub(in path) use`.
USE_START = re.compile(r"^\s*(pub(\([^)]*\))?\s+)?use\s")

for round_no in range(1, 12):
    out = subprocess.run(
        ["cargo", "check", "-p", CRATE, "--all-targets",
         "--message-format=json"], capture_output=True, text=True, check=False).stdout
    # file -> line -> {names rustc called unused there}
    dead: dict[str, dict[int, set[str]]] = collections.defaultdict(
        lambda: collections.defaultdict(set))
    for line in out.split("\n"):
        if not line.startswith("{"):
            continue
        m = json.loads(line).get("message") or {}
        if (m.get("code") or {}).get("code") != "unused_imports":
            continue
        for span in m.get("spans", []):
            if span.get("is_primary") and span.get("text"):
                name = span["text"][0]["text"][
                    span["column_start"] - 1 : span["column_end"] - 1]
                dead[span["file_name"]][span["line_start"]].add(name.strip())
    if not dead:
        print(f"round {round_no}: nothing unused left")
        break
    n = 0
    for path, by_line in dead.items():
        lines = open(path).read().split("\n")
        # bottom-up: deleting a statement shifts every line number below it
        for lineno, names in sorted(by_line.items(), reverse=True):
            stmt_start = lineno - 1
            while stmt_start >= 0 and not USE_START.match(lines[stmt_start]):
                stmt_start -= 1
            if stmt_start < 0:
                print(f"  skipped {path}:{lineno}: no `use` above it "
                      f"({', '.join(sorted(names))})")
                continue
            stmt_end = stmt_start
            while stmt_end < len(lines) and ";" not in lines[stmt_end]:
                stmt_end += 1
            if stmt_end == len(lines):
                print(f"  skipped {path}:{lineno}: `use` never ends")
                continue
            stmt = " ".join(l.strip() for l in lines[stmt_start : stmt_end + 1])
            g = re.match(r"((?:pub(?:\([^)]*\))?\s+)?use\s+.*?)\{(.*)\};$", stmt)
            if g and "{" in g.group(2):
                # A nested group. Commas inside it are not item separators, so
                # splitting on them would cut `buckets::{a, b}` in half.
                print(f"  skipped {path}:{lineno}: nested brace group "
                      f"({', '.join(sorted(names))})")
                continue
            if g:
                kept = [x.strip() for x in g.group(2).split(",")
                        if x.strip() and x.strip() not in names]
                new = (f"{g.group(1)}{{{', '.join(kept)}}};" if kept else None)
            else:
                new = None                      # single-name `use`, drop it whole
            lines[stmt_start : stmt_end + 1] = [new] if new else []
            n += len(names)
        open(path, "w").write("\n".join(lines))
    print(f"round {round_no}: dropped {n} unused name(s) across {len(dead)} file(s)")
    if n == 0:
        # Everything rustc still names was skipped above, so the next round
        # would find the same set; stop now instead of recompiling for no effect.
        print("  nothing left that this can rewrite; the rest is for a person")
        break
