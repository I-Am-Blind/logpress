#!/usr/bin/env python3
"""Build the three request-id ablations of Loghub-2.0 OpenStack.

Each variant rewrites only the `req-<uuid>` token, leaving every other byte
(including the other UUIDs on the line) untouched, to price that one column.

  const    every request id becomes one fixed UUID; the column collapses to
           VT_CONST, so the size delta against the original is the column's
           cost.
  trunc8   the id keeps its first 8 hex digits (32 bits of entropy).
  unique   every occurrence gets a fresh random UUID, so cardinality is one
           entry per row; real OpenStack ids repeat, so this is the
           maximal-cardinality case.

Usage:  python3 bench/random-id-cost/make_variants.py <outdir>
Then:   logpress advise <outdir>/<variant>.log --json --top 0 \
            --analyse-blocks 2 --block-sizes 262144 --zstd-levels 7
"""
import hashlib
import os
import random
import re
import sys

SRC = "bench/data/lh2_OpenStack/OpenStack/OpenStack_full.log"
# Anchored on the `req-` prefix so only the request id is touched; other
# UUIDs on the line are left alone.
PAT = re.compile(
    rb"req-([0-9a-f]{8})-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}"
)
CONST = b"req-00000000-0000-0000-0000-000000000000"
SEED = 20260823

# sha256 of each output; a re-run must reproduce these exactly.
EXPECTED = {
    "const": "7c8161f85c63deb58c2f73a21f862859adb45e20c5bfebef69535d75a90aa53a",
    "trunc8": "a3a447011ed9e09d8f831c8074b01a1ac2c46174dfaf0001819923db6c6fe596",
    "unique": "ac139d7aa6060fd5073802d14cd071030b7181416614a9f73eabe1c26778b42b",
}


def main(outdir):
    os.makedirs(outdir, exist_ok=True)
    rnd = random.Random(SEED)

    def fresh(_m):
        h = "%032x" % rnd.getrandbits(128)
        return ("req-%s-%s-%s-%s-%s"
                % (h[:8], h[8:12], h[12:16], h[16:20], h[20:])).encode()

    rules = {
        "const": lambda line: PAT.sub(CONST, line),
        "trunc8": lambda line: PAT.sub(lambda m: b"req-" + m.group(1), line),
    }
    # `unique` draws from the seeded RNG, so it must run in its own pass, in
    # line order, to stay reproducible.
    order = ["const", "trunc8", "unique"]

    for name in order:
        rule = rules.get(name)
        if name == "unique":
            rnd.seed(SEED)
            rule = lambda line: PAT.sub(fresh, line)  # noqa: E731
        path = os.path.join(outdir, name + ".log")
        digest = hashlib.sha256()
        with open(SRC, "rb") as f, open(path, "wb") as o:
            for line in f:
                out = rule(line)
                o.write(out)
                digest.update(out)
        got = digest.hexdigest()
        ok = "ok" if got == EXPECTED[name] else "MISMATCH, expected " + EXPECTED[name]
        print("%-7s %12d bytes  %s  %s" % (name, os.path.getsize(path), got, ok))


if __name__ == "__main__":
    main(sys.argv[1] if len(sys.argv) > 1 else "bench/data/random-id-cost")
