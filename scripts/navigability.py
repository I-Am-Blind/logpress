#!/usr/bin/env python3
"""How hard is this codebase to find your way around?

A ratchet, not a gate: `--record` writes a baseline on a tree you're happy
with, and a later run fails if any measure got worse.

Counts, per file: top-level items (the one that matters: a file with many
has no one subject), file length (a proxy for the same thing), longest
function, and undocumented `pub` items. Test code is counted separately and
judged less harshly: a long test file is a list, and lists are fine.
"""

import argparse
import json
import os
import re
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))

# A function's body ends where the next top-level item begins; good enough
# to rank, not to parse.
ITEM = re.compile(r"^(pub(\([^)]*\))?\s+)?"
                  r"(async\s+)?(unsafe\s+)?(extern\s+\"[^\"]+\"\s+)?"
                  r"(fn|struct|enum|trait|impl|mod|const|static|type|macro_rules!)\b")
FN = re.compile(r"^\s*(pub(\([^)]*\))?\s+)?(async\s+)?(unsafe\s+)?"
                r"(extern\s+\"[^\"]+\"\s+)?fn\s+([A-Za-z_][A-Za-z0-9_]*)")
PUB_ITEM = re.compile(r"^\s*pub(\([^)]*\))?\s+(fn|struct|enum|trait|type|const)\s+")


# Every workspace crate, overridable so the same yardstick can measure
# another tree. Add a new crate here in the same commit that creates it, or
# its lines silently drop out of the measurement and look like an improvement.
DEFAULT_ROOTS = (
    "crates/codec/src",
    "crates/util/src",
    "crates/version/src",
    "crates/wire/src",
    "crates/config/src",
    "crates/otlp/src",
    "crates/store/src",
    "crates/auth/src",
    "crates/ingest/src",
    "crates/query/src",
    "crates/detect/src",
    "crates/receivers/src",
    "crates/agent/src",
)


def source_files(base_dir=ROOT, roots=DEFAULT_ROOTS):
    for base in roots:
        for dirpath, _dirs, names in os.walk(os.path.join(base_dir, base)):
            for n in sorted(names):
                if n.endswith(".rs"):
                    yield os.path.relpath(os.path.join(dirpath, n), base_dir)


MOD_DECL = re.compile(r"^\s*(pub(\([^)]*\))?\s+)?mod\s+([A-Za-z_][A-Za-z0-9_]*)\s*;")
PATH_ATTR = re.compile(r'^\s*#\[path\s*=\s*"([^"]+)"\]')


def declared_children(rel, base_dir=ROOT):
    """Every file `rel` pulls in with an out-of-line `mod`, and whether it is test-only.

    Yields `(child_rel, gated)`; `gated` is true when the declaration carries
    `#[cfg(test)]`. A `mod-rs` parent (`mod.rs`, `lib.rs`, `main.rs`) takes
    children from its own directory; any other file takes them from a
    directory named after itself. `#[path]` overrides both.
    """
    lines = open(os.path.join(base_dir, rel), errors="replace").read().split("\n")
    here = os.path.dirname(rel)
    stem = os.path.basename(rel)[:-3]
    own = here if stem in ("mod", "lib", "main") else os.path.join(here, stem)

    gated, explicit = False, None
    for line in lines:
        s = line.strip()
        if s.startswith("#[cfg(test)]"):
            gated = True
            continue
        m = PATH_ATTR.match(line)
        if m:
            explicit = m.group(1)
            continue
        m = MOD_DECL.match(line)
        if m:
            if explicit:
                cand = [os.path.normpath(os.path.join(here, explicit))]
            else:
                cand = [os.path.join(own, m.group(3) + ".rs"),
                        os.path.join(own, m.group(3), "mod.rs")]
            for c in cand:
                if os.path.exists(os.path.join(base_dir, c)):
                    yield c, gated
                    break
        if s and not s.startswith("#["):
            gated, explicit = False, None


def test_only_files(rels, base_dir=ROOT):
    """Files that are test code because something else declared them so.

    A file can hold no `#[cfg(test)]` of its own and still be test-only, if
    whatever imports it is gated. Transitive: a whole tree under one gated
    `mod tests;` counts, not just its direct children.
    """
    known = set(rels)
    edges, seeds = {}, set()
    for rel in rels:
        for child, gated in declared_children(rel, base_dir):
            if child not in known:
                continue
            edges.setdefault(rel, []).append(child)
            if gated:
                seeds.add(child)
    out, queue = set(), list(seeds)
    while queue:
        f = queue.pop()
        if f in out:
            continue
        out.add(f)
        queue += edges.get(f, [])
    return out


def measure_file(rel, base_dir=ROOT, all_test=False):
    lines = open(os.path.join(base_dir, rel), errors="replace").read().split("\n")
    if all_test:
        return {
            "lines": len(lines),
            "production_lines": 0,
            "items": 0,
            "longest_function": 0,
            "longest_function_name": None,
            "functions_over_150": 0,
            "undocumented_pub": 0,
        }

    # Tracked by brace depth, not the first marker: a file can hold several
    # #[cfg(test)] blocks, and stopping at the first would call every later
    # line test code too.
    is_test = [False] * len(lines)
    i = 0
    while i < len(lines):
        if lines[i].strip().startswith("#[cfg(test)]"):
            depth, started = 0, False
            j = i
            while j < len(lines):
                is_test[j] = True
                depth += lines[j].count("{") - lines[j].count("}")
                if lines[j].count("{"):
                    started = True
                if started and depth <= 0:
                    break
                j += 1
            i = j + 1
            continue
        i += 1
    prod_lines = [n for n, t in enumerate(is_test) if not t]

    # A function's length is production lines inside it, not the line-number
    # span, which would overcount across any test block it straddles.
    prod_rank = {n: r for r, n in enumerate(prod_lines)}

    functions, items, undocumented = [], 0, []
    open_fn = None
    for i in prod_lines:
        line = lines[i]
        stripped = line.lstrip()
        indent = len(line) - len(stripped)
        if indent <= 4 and ITEM.match(stripped):
            items += 1
            if open_fn:
                functions.append((open_fn[0], prod_rank[i] - prod_rank[open_fn[1]]))
                open_fn = None
            m = FN.match(line)
            if m:
                open_fn = (m.group(6), i)
        if PUB_ITEM.match(line):
            prev = lines[i - 1].strip() if i else ""
            j = i - 1
            while j >= 0 and lines[j].strip().startswith("#["):
                j -= 1
            prev = lines[j].strip() if j >= 0 else ""
            if not prev.startswith("///"):
                undocumented.append(i + 1)
    if open_fn:
        functions.append((open_fn[0], len(prod_lines) - prod_rank[open_fn[1]]))

    return {
        "lines": len(lines),
        "production_lines": len(prod_lines),
        "items": items,
        "longest_function": max((n for _, n in functions), default=0),
        "longest_function_name": max(functions, key=lambda f: f[1])[0] if functions else None,
        "functions_over_150": sum(1 for _, n in functions if n > 150),
        "undocumented_pub": len(undocumented),
    }


def survey(base_dir=ROOT, roots=DEFAULT_ROOTS):
    rels = list(source_files(base_dir, roots))
    gated = test_only_files(rels, base_dir)
    files = {rel: measure_file(rel, base_dir, rel in gated) for rel in rels}
    return {
        "files": files,
        "totals": {
            "files": len(files),
            "production_lines": sum(f["production_lines"] for f in files.values()),
            "files_over_1500": sum(1 for f in files.values() if f["production_lines"] > 1500),
            "files_over_800": sum(1 for f in files.values() if f["production_lines"] > 800),
            "functions_over_150": sum(f["functions_over_150"] for f in files.values()),
            "longest_file": max(f["production_lines"] for f in files.values()),
            "most_items_in_a_file": max(f["items"] for f in files.values()),
            "longest_function": max(f["longest_function"] for f in files.values()),
            "undocumented_pub": sum(f["undocumented_pub"] for f in files.values()),
        },
    }


# Lower is better for all of these. most_items_in_a_file leads because it
# tracks whether a file has one subject, which is what navigability turns on.
RATCHET = ["most_items_in_a_file", "files_over_1500", "files_over_800",
           "functions_over_150", "longest_file", "longest_function",
           "undocumented_pub"]

BASELINE = os.path.join(ROOT, "bench", "out", "navigability.json")


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--record", action="store_true",
                    help="write the baseline instead of comparing against it")
    ap.add_argument("--top", type=int, default=10, help="how many worst files to list")
    ap.add_argument("--dir", default=ROOT,
                    help="measure another checkout instead of this one")
    ap.add_argument("--roots", default="",
                    help="comma-separated subdirectories to walk under --dir")
    a = ap.parse_args()

    roots = tuple(x for x in a.roots.split(",") if x) or DEFAULT_ROOTS
    now = survey(a.dir, roots)
    if a.dir != ROOT and a.record:
        ap.error("--record writes this project's baseline; it makes no sense "
                 "with --dir")
    t = now["totals"]

    worst = sorted(now["files"].items(), key=lambda kv: -kv[1]["production_lines"])
    print(f"{t['files']} source files, {t['production_lines']:,} production lines\n")
    print(f"{'production':>10} {'items':>6} {'longest fn':>11}  file")
    print("-" * 78)
    for rel, f in worst[:a.top]:
        flag = "  <-- over 1500" if f["production_lines"] > 1500 else ""
        print(f"{f['production_lines']:>10} {f['items']:>6} {f['longest_function']:>11}  "
              f"{rel.replace('crates/', '')}{flag}")

    print(f"\nfiles over 1,500 production lines : {t['files_over_1500']}")
    print(f"files over   800 production lines : {t['files_over_800']}")
    print(f"functions over 150 lines          : {t['functions_over_150']}")
    print(f"longest file / function           : {t['longest_file']:,} / {t['longest_function']:,}")
    print(f"most top-level items in one file  : {t['most_items_in_a_file']}")
    print(f"undocumented pub items            : {t['undocumented_pub']}")

    if a.record:
        os.makedirs(os.path.dirname(BASELINE), exist_ok=True)
        json.dump(now, open(BASELINE, "w"), indent=2)
        print(f"\nrecorded -> {os.path.relpath(BASELINE, ROOT)}")
        return 0

    if not os.path.exists(BASELINE):
        print(f"\nNo baseline at {os.path.relpath(BASELINE, ROOT)}. Run --record first.")
        return 0

    was = json.load(open(BASELINE))["totals"]
    print()
    worse = []
    for k in RATCHET:
        d = t[k] - was[k]
        arrow = "same" if d == 0 else (f"{d:+,} WORSE" if d > 0 else f"{d:+,} better")
        print(f"  {k:26} {was[k]:>8,} -> {t[k]:>8,}   {arrow}")
        if d > 0:
            worse.append(f"{k} went from {was[k]:,} to {t[k]:,}")
    if worse:
        print("\n  The tree got harder to navigate:")
        for w in worse:
            print(f"    - {w}")
        print("\n  This is a ratchet. If the change is deliberate, re-record it "
              "and say why in\n  the commit message.")
        return 1
    print("\n  No measure got worse.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
