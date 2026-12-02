#!/usr/bin/env python3
"""The one way a harness writes a result file, and the stamps it may not omit.

Named `stamp` rather than `result` to avoid shadowing `bench/forward/result.py`
for anything that puts `bench/common` on `sys.path`.

`write()` refuses to write a document it cannot date and cannot attribute to a
build; there is no flag to skip it. Pass the binary that was measured and both
stamps are computed automatically:

    import stamp
    stamp.write(a.out, doc, binary=a.binary)

`date` and `taken_on` name the same field in different harnesses;
`scripts/figures.py` reads `date`, so `write()` normalises to that name and
keeps `taken_on` alongside it when the caller used that name.
"""

import json
import os
import sys

_HERE = os.path.dirname(os.path.abspath(__file__))
if _HERE not in sys.path:
    sys.path.insert(0, _HERE)

import hostinfo  # noqa: E402


class Unstamped(SystemExit):
    """Raised instead of writing a file nobody will be able to date.

    A `SystemExit`, not a plain exception, so a harness `main()` prints the
    message and stops rather than unwinding a traceback.
    """


def stamp(doc, binary=None):
    """Fill in `date` and `binary` on a result document, and return it.

    Mutates and returns the same dict. `binary` is the path to the executable
    actually measured -- a harness that copies the binary into its scratch
    directory passes that copy, since the copy is what ran and gets hashed. A
    document that already carries a stamp keeps it.
    """
    if not doc.get("date"):
        # taken_on is the other spelling in this tree; promote it rather
        # than writing a second date beside it.
        doc["date"] = doc.get("taken_on") or hostinfo.taken_on()
    existing = doc.get("binary")
    if not (isinstance(existing, dict) and existing.get("version")) and binary is not None:
        doc["binary"] = hostinfo.binary_stamp(binary)
    return doc


def missing(doc):
    """Which stamps a document lacks, as a list of complaints. Empty is good.

    Split out from `write()` so `scripts/bench-check.py` checks the same way
    the writer does.
    """
    bad = []
    if not doc.get("date") and not doc.get("taken_on"):
        bad.append(
            "no `date`. A result file that cannot say when it was taken cannot "
            "be told from one that is still true; `hostinfo.taken_on()` is the "
            "format scripts/figures.py parses."
        )
    b = doc.get("binary")
    if not isinstance(b, dict):
        bad.append(
            "no `binary` block. `hostinfo.binary_stamp(path)` builds it: the "
            "path, the sha256, and the version string, which carries the "
            "commit that scripts/figures.py ranges `git log` from."
            + (f" This file has a bare string instead: {b!r}." if b else "")
        )
    elif not b.get("version"):
        bad.append(
            "a `binary` block with no `version`. The version string is the "
            "load-bearing half -- the sha256 says two runs used the same build, "
            "the version says WHICH build, and only the second can be compared "
            "against the commits that landed after it."
        )
    return bad


def write(path, doc, binary=None, indent=1):
    """Write a result document, or refuse and say what is missing.

    Refuses before the file is opened, so a truncated result file is never
    left behind by a validation failure.
    """
    stamp(doc, binary)
    bad = missing(doc)
    if bad:
        raise Unstamped(
            f"refusing to write {path}: it would be a measurement nobody can "
            f"date or attribute.\n"
            + "\n".join(f"  - {b}" for b in bad)
            + "\n\nPass the binary that was measured -- "
            "`stamp.write(path, doc, binary=<path>)` -- and both are computed "
            "for you. 82 of the 86 files already in bench/results/ were written "
            "without them and none of them can be re-dated now; that is the "
            "cost this is refusing to add to."
        )
    d = os.path.dirname(path)
    if d:
        os.makedirs(d, exist_ok=True)
    with open(path, "w") as f:
        json.dump(doc, f, indent=indent)
        f.write("\n")
    return path
