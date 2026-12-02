#!/usr/bin/env python3
"""The two mechanical proofs a file split has to pass.

    verify_split.py <original-blob> <new-file>...

`original-blob` is the file as it was before the split, e.g. from
`git show HEAD:path/to/file.rs > /tmp/before.rs`, so the comparison is
against what is committed.

Checks three things and exits non-zero on any difference, printing what
differed rather than just that something did:

  1. Every comment line survives, compared as a multiset (a line appearing
     twice before must appear twice after).
  2. No `pub` name disappears; the entry file re-exports each at its old
     path. `pub(...)` forms count: `pub(super) fn x` still resolves.
  3. The `#[test]` and `#[ignore]` counts, tracked separately, are unchanged.
"""

import collections
import re
import sys

COMMENT = re.compile(r"^\s*(//|/\*|\*)")
# `pub`, `pub(crate)`, `pub(super)` and `pub(in path)` all declare a name.
PUB_ITEM = re.compile(
    r"^\s*pub(\([^)]*\))?\s+"
    r"(?:async\s+|unsafe\s+|const\s+|extern\s+\"[^\"]*\"\s+)*"
    r"(fn|struct|enum|trait|type|const|static|mod|use)\s+([A-Za-z_][A-Za-z0-9_]*)"
)


def read(path):
    with open(path, encoding="utf-8") as fh:
        return fh.read().split("\n")


def comments(lines):
    return collections.Counter(ln.strip() for ln in lines if COMMENT.match(ln))


def pub_names(lines):
    return collections.Counter(m.group(3) for ln in lines if (m := PUB_ITEM.match(ln)))


def attr_count(lines, name):
    # `#[ignore]` and `#[ignore = "..."]` both count; match the name and then
    # either a closing bracket or a space, not the whole attribute.
    return sum(
        1
        for ln in lines
        if (s := ln.strip()).startswith("#[" + name)
        and s[len(name) + 2 : len(name) + 3] in ("]", " ")
    )


def main(argv):
    if len(argv) < 3:
        sys.exit(__doc__)
    before = read(argv[1])
    after = []
    for path in argv[2:]:
        after += read(path)

    failed = False

    lost = comments(before) - comments(after)
    if lost:
        failed = True
        total = sum(lost.values())
        print(f"FAIL  {total} comment line(s) did not survive the split:")
        for line, n in list(lost.most_common())[:20]:
            print(f"        x{n}  {line[:100]}")
        if len(lost) > 20:
            print(f"        ... and {len(lost) - 20} more distinct lines")
    else:
        print(f"ok    all {sum(comments(before).values())} comment lines present")

    gone = pub_names(before) - pub_names(after)
    if gone:
        failed = True
        print(f"FAIL  {len(gone)} pub name(s) lost: {', '.join(sorted(gone))}")
    else:
        print(f"ok    all {len(pub_names(before))} pub names still declared")

    for attr in ("test", "ignore"):
        b, a = attr_count(before, attr), attr_count(after, attr)
        if b != a:
            failed = True
            print(f"FAIL  #[{attr}] count changed: {b} -> {a}")
        else:
            print(f"ok    #[{attr}] count unchanged at {b}")

    b_lines, a_lines = len(before), len(after)
    print(f"      {b_lines} lines in, {a_lines} lines out across {len(argv) - 2} files")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
