#!/usr/bin/env python3
"""Which of `crates/agent/src`'s modules depend on each other, and where.

Reports strongly connected components among its modules, since nothing but
convention enforces layering there yet. A report, not a gate: run with
`--record` to write a baseline, then compare against it. The number that
matters is how many components have more than one module, and it should
only ever fall.

An edge is `crate::<module>` anywhere in a file owned by another module, or
`super::<module>` where `super` means the crate root: a module's own root
file, or a file directly under `src/`. A path inside a comment is reported
separately, not counted as an edge; so is a `#[cfg(test)]` edge. Which files
are test-only comes from `navigability.py`'s `test_only_files`.
"""

import argparse
import collections
import json
import os
import re
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from navigability import test_only_files  # noqa: E402
SRC = os.path.join("crates", "agent", "src")

CRATE_REF = re.compile(r"\bcrate::([a-z_][a-z_0-9]*)")
SUPER_REF = re.compile(r"\bsuper::([a-z_][a-z_0-9]*)")
BASELINE = os.path.join(ROOT, "bench", "out", "module-cycles.json")


def modules(base_dir):
    """The agent's top-level modules, as `main.rs` declares them."""
    out = set()
    for name in os.listdir(os.path.join(base_dir, SRC)):
        path = os.path.join(base_dir, SRC, name)
        if os.path.isdir(path):
            out.add(name)
        elif name.endswith(".rs") and name != "main.rs":
            out.add(name[:-3])
    return out


def test_lines(lines):
    """Which lines sit inside a `#[cfg(test)]` block, by brace depth."""
    marked = [False] * len(lines)
    i = 0
    while i < len(lines):
        if lines[i].strip().startswith("#[cfg(test)]"):
            depth, started, j = 0, False, i
            while j < len(lines):
                marked[j] = True
                depth += lines[j].count("{") - lines[j].count("}")
                if lines[j].count("{"):
                    started = True
                if started and depth <= 0:
                    break
                j += 1
            i = j + 1
            continue
        i += 1
    return marked


def in_comment(line, at):
    """Is the match at column `at` inside a `//` comment on this line?"""
    before = line[:at]
    return "//" in before or line.lstrip().startswith("*")


def edges(base_dir):
    """`{(from, to): [(file, line, kind), ...]}` over the whole module tree.

    `kind` is "production", "test" or "comment"; only the first two are edges.
    """
    mods = modules(base_dir)
    found = collections.defaultdict(list)
    walked = []
    for dirpath, _dirs, names in os.walk(os.path.join(base_dir, SRC)):
        for name in sorted(names):
            if name.endswith(".rs"):
                walked.append(os.path.relpath(os.path.join(dirpath, name), base_dir))
    gated = test_only_files(walked, base_dir)
    for dirpath, _dirs, names in os.walk(os.path.join(base_dir, SRC)):
        for name in sorted(names):
            if not name.endswith(".rs"):
                continue
            path = os.path.join(dirpath, name)
            rel = os.path.relpath(path, base_dir)
            after = os.path.relpath(path, os.path.join(base_dir, SRC))
            head = after.split(os.sep)[0]
            owner = head[:-3] if head.endswith(".rs") else head
            if owner == "main":
                continue
            # `super` is the crate root only in a module's own root file, and in
            # any file that sits directly under `src/`.
            root_file = os.sep not in after or after.endswith(os.sep + "mod.rs")
            lines = open(path, errors="replace").read().split("\n")
            in_test = test_lines(lines)
            if rel in gated:
                in_test = [True] * len(lines)
            for n, line in enumerate(lines):
                pats = [CRATE_REF] + ([SUPER_REF] if root_file else [])
                for pat in pats:
                    for m in pat.finditer(line):
                        target = m.group(1)
                        if target not in mods or target == owner:
                            continue
                        if in_comment(line, m.start()):
                            kind = "comment"
                        elif in_test[n]:
                            kind = "test"
                        else:
                            kind = "production"
                        found[(owner, target)].append((rel, n + 1, kind))
    return found


def code_only(found):
    """The same map with comment-only references dropped, and empty edges gone."""
    out = {}
    for key, sites in found.items():
        kept = [s for s in sites if s[2] != "comment"]
        if kept:
            out[key] = kept
    return out


def components(found):
    """Strongly connected components with more than one module, largest first."""
    graph = collections.defaultdict(set)
    for a, b in found:
        graph[a].add(b)
    index, stack, on_stack, order, low, out = {}, [], set(), {}, {}, []
    counter = [0]

    def strong(v):
        # Iterative Tarjan, so a bigger tree can't overflow it.
        work = [(v, iter(sorted(graph[v])))]
        index[v] = low[v] = counter[0]
        counter[0] += 1
        stack.append(v)
        on_stack.add(v)
        while work:
            node, it = work[-1]
            advanced = False
            for nxt in it:
                if nxt not in index:
                    index[nxt] = low[nxt] = counter[0]
                    counter[0] += 1
                    stack.append(nxt)
                    on_stack.add(nxt)
                    work.append((nxt, iter(sorted(graph[nxt]))))
                    advanced = True
                    break
                if nxt in on_stack:
                    low[node] = min(low[node], index[nxt])
            if advanced:
                continue
            work.pop()
            if work:
                low[work[-1][0]] = min(low[work[-1][0]], low[node])
            if low[node] == index[node]:
                group = []
                while True:
                    w = stack.pop()
                    on_stack.discard(w)
                    group.append(w)
                    if w == node:
                        break
                if len(group) > 1:
                    out.append(sorted(group))

    for v in sorted(graph):
        if v not in index:
            strong(v)
    order.clear()
    low.clear()
    return sorted(out, key=lambda g: (-len(g), g))


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--record", action="store_true",
                    help="write the baseline instead of comparing against it")
    ap.add_argument("--dir", default=ROOT, help="measure another checkout")
    ap.add_argument("--sites", action="store_true",
                    help="print every reference behind each edge in a cycle")
    a = ap.parse_args()

    every = edges(a.dir)
    found = code_only(every)
    groups = components(found)
    in_cycle = {m for g in groups for m in g}
    mutual = sorted({tuple(sorted((x, y))) for (x, y) in found if (y, x) in found})
    prose = sum(1 for sites in every.values() for s in sites if s[2] == "comment")

    print(f"{len(modules(a.dir))} top-level modules, {len(found)} edges between them")
    print(f"{prose} more references are prose in a comment and are not edges\n")

    # Pairs first: a component of eight isn't something anyone can fix in one commit.
    print(f"{len(mutual)} pairs that import each other:")
    for x, y in mutual:
        a_sites, b_sites = found[(x, y)], found[(y, x)]
        print(f"    {x} <-> {y}    {len(a_sites)} and {len(b_sites)}")
        if a.sites:
            for who, sites in ((f"{x} -> {y}", a_sites), (f"{y} -> {x}", b_sites)):
                for rel, line, kind in sites:
                    print(f"        {who:24} {rel}:{line}  ({kind})")
    print()

    if not groups:
        print("No module depends on one that depends on it.")
    for g in groups:
        pairs = [(x, y) for (x, y) in found if x in g and y in g]
        print(f"cycle over {len(g)}: {' <-> '.join(g)}")
        for x, y in sorted(pairs):
            sites = found[(x, y)]
            prod = [s for s in sites if s[2] == "production"]
            note = f"{len(prod)} production"
            if len(sites) > len(prod):
                note += f", {len(sites) - len(prod)} test"
            print(f"    {x} -> {y}    {note}")
            if a.sites:
                for rel, line, kind in sites:
                    print(f"        {rel}:{line}  ({kind})")
        print()

    now = {
        "cycles": len(groups),
        "mutual_pairs": len(mutual),
        "modules_in_a_cycle": len(in_cycle),
        "edges_inside_cycles": sum(
            1 for (x, y) in found if any(x in g and y in g for g in groups)
        ),
    }
    for k, v in now.items():
        print(f"{k:24} {v}")

    if a.record:
        with open(BASELINE, "w") as fh:
            json.dump(now, fh, indent=2, sort_keys=True)
            fh.write("\n")
        print(f"\nrecorded -> {BASELINE}")
        return 0
    if not os.path.exists(BASELINE):
        print(f"\nNo baseline at {BASELINE}. Run --record to write one.")
        return 0
    with open(BASELINE) as fh:
        was = json.load(fh)
    print()
    worse = False
    for k in now:
        before, after = was.get(k), now[k]
        if before is None:
            continue
        word = "same" if before == after else ("better" if after < before else "WORSE")
        if word == "WORSE":
            worse = True
        print(f"  {k:24} {before:>4} -> {after:>4}   {word}")
    return 1 if worse else 0


if __name__ == "__main__":
    sys.exit(main())
