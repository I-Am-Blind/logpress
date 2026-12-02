#!/usr/bin/env python3
"""What a per-block n-gram filter for `--contains` would cost, and what it would rule out.

Every row of a store is read back with the binary and assigned to its block by
the `blocks` time ranges in the day files, as `bench/token-bloom` does. The
binary reads a copy of the store in the scratch directory, so nothing is
written beside the original.

For each block, over the bytes of its rendered lines (an n-gram never spans
two lines):

- the distinct byte pairs, checked against the block's stored
  `block_bigrams` map;
- the distinct trigrams and 4-grams, as written and after ASCII lowercasing;
- the distinct words, a word being a maximal run of `[A-Za-z0-9_]` and bytes
  of 0x80 and above;
- the same split by line: lines holding a run of at least `NOISY_RUN` bytes
  of `[A-Za-z0-9+/=_-]` (base64 and hex payloads) are noisy, all others quiet.
  Quiet lines give trigrams and 4-grams, noisy lines 5-grams.

Every filter design is sized from those counts. A needle can be ruled out of a
block only when at least one of its distinct n-grams is absent from the
block's set; `a` is how many are. A filter passes one absent n-gram with
probability `p`, which follows from its bits `m`, its keys `n` and its hash
count `k` as `(1 - exp(-k*n/m))**k`. All absent n-grams must pass for the block
to be kept, so a block is ruled out with probability `1 - p**a`, and the
figures are the sum of that over blocks: an expectation. A block that holds
the needle has `a = 0` under every design; the harness asserts that.

The split designs keep a block when its quiet-line filter passes every n-gram
of the needle, or its noisy-line filter passes every 5-gram of it. A line
holding the needle is quiet or noisy, so one of the two holds all of them, and
the block is kept.

Needles: absent ones (`zzqqxxabsent`, random lowercase words of 8 to 16
letters, and one-edit typos of the store's common words, kept only when no row
holds them), and per store a rare and a common needle. The byte-pair map's
verdict is read from each block's stored map. No needle holds eight hex digits
in a row, so the token filter of ADR 0012 tests none of them.

Read cost: one blob per block of each design's size is written to a SQLite
file in the scratch directory and every blob is selected, as the scan would.
The same is done for corpus30's stored token filters, and each design is
reported as a multiple of that.

    python3 bench/ngram-filter/measure.py --bin target/release/logpress \\
        --store corpus30=bench/data/corpus30-store \\
        --store spark16m=bench/data/spark-store \\
        --out bench/results/ngram-filter.json
"""

import argparse
import bisect
import calendar
import glob
import json
import math
import os
import random
import re
import shutil
import sqlite3
import statistics
import string
import subprocess
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
sys.path.insert(0, os.path.join(ROOT, "bench", "common"))
import hostinfo  # noqa: E402
import scratch  # noqa: E402
import stamp  # noqa: E402
import storecheck  # noqa: E402

ALL = "2000-01-01T00:00:00Z"
SEP = b"\x00"

#: A line holding a run this long of these bytes is noisy.
NOISY_RUN = 64
NOISY = re.compile(rb"[A-Za-z0-9+/=_-]{%d}" % NOISY_RUN)
WORD = re.compile(rb"[A-Za-z0-9_\x80-\xff]+")
HEX8 = re.compile(r"[0-9A-Fa-f]{8}")

#: Bits per key of a bloom filter at 1% false positives; it takes seven hashes.
BITS_1PCT = -math.log(0.01) / math.log(2) ** 2
#: Bits per key of a one-hash filter that passes an absent key with
#: probability 0.5 and 0.75: the noisy-line filters of the split design.
BITS_50PCT = 1 / math.log(2)
BITS_75PCT = 1 / math.log(4)

#: ADR 0012: selecting and testing corpus30's 44 stored token filters.
ADR_0012_MS = 1.7

ABSENT = "zzqqxxabsent"
RANDOM_WORDS = 20
TYPOS = 20
SEED = 20261022

#: Rare and common needles, by store label. corpus30's lines are made from the
#: fixed word lists of bench/corpus30/gen_corpus30.py, so its rare needles are
#: values.
NEEDLES = {
    "corpus30": [
        ("rare", "SKU-012345", "a value token: an SKU"),
        ("rare", "19.90.216.45", "a value token: an IPv4 address in one row"),
        ("common", "/api/v1/search", "a request path"),
    ],
    "spark16m": [
        ("rare", "OutOfMemoryError", "an exception name"),
        ("common", "TaskSetManager", "a class name"),
    ],
}

#: (name, the set it is built over, how it is sized).
DESIGNS = [
    ("trigram_bloom_1pct", ("exact", 3), ("bloom", BITS_1PCT)),
    ("trigram_bloom_1pct_lowercased", ("lower", 3), ("bloom", BITS_1PCT)),
    ("fourgram_bloom_1pct", ("exact", 4), ("bloom", BITS_1PCT)),
    ("fourgram_bloom_1pct_lowercased", ("lower", 4), ("bloom", BITS_1PCT)),
    ("trigram_bitmap_16KiB_k1", ("exact", 3), ("bitmap", 16384, 1)),
    ("trigram_bitmap_16KiB_k2", ("exact", 3), ("bitmap", 16384, 2)),
    ("trigram_bitmap_32KiB_k1", ("exact", 3), ("bitmap", 32768, 1)),
    ("trigram_bitmap_32KiB_k2", ("exact", 3), ("bitmap", 32768, 2)),
    ("trigram_bitmap_64KiB_k1", ("exact", 3), ("bitmap", 65536, 1)),
    ("trigram_bitmap_64KiB_k2", ("exact", 3), ("bitmap", 65536, 2)),
    ("word_bloom_1pct", ("exact", "word"), ("bloom", BITS_1PCT)),
    ("split_quiet_trigram_bloom_1pct_noisy_5gram_bloom_50pct", ("split", 3),
     ("split", BITS_50PCT)),
    ("split_quiet_trigram_bloom_1pct_noisy_5gram_bloom_75pct", ("split", 3),
     ("split", BITS_75PCT)),
    ("split_quiet_fourgram_bloom_1pct_noisy_5gram_bloom_50pct", ("split", 4),
     ("split", BITS_50PCT)),
]
SETS = [("exact", 3), ("lower", 3), ("exact", 4), ("lower", 4), ("exact", "word"),
        ("quiet", 3), ("quiet", 4), ("noisy", 5)]


# The store.

def read_blocks(store):
    """Every block, oldest first, with the evidence the scan reads for it."""
    blocks = []
    for f in sorted(glob.glob(os.path.join(store, "logs-*.db"))):
        con = sqlite3.connect(f"file:{f}?immutable=1", uri=True)
        q = ("SELECT b.ts_min, b.ts_max, b.n_events, b.stored_bytes, b.id, "
             "(SELECT map FROM block_bigrams WHERE block_id = b.id), "
             "(SELECT length(filter) FROM block_tokens WHERE block_id = b.id) "
             "FROM blocks b")
        for r in con.execute(q):
            blocks.append({"ts_min": r[0], "ts_max": r[1], "events": r[2], "stored_bytes": r[3],
                           "day": os.path.basename(f), "id": r[4], "map": r[5],
                           "token_filter_bytes": r[6] or 0})
        con.close()
    blocks.sort(key=lambda b: b["ts_min"])
    for a, b in zip(blocks, blocks[1:]):
        if b["ts_min"] <= a["ts_max"]:
            sys.exit(f"blocks {a['day']}#{a['id']} and {b['day']}#{b['id']} overlap in "
                     "time, so rows cannot be assigned to blocks by time")
    return blocks


def copy_store(src, into):
    if os.path.exists(into):
        shutil.rmtree(into)
    os.makedirs(into)
    for name in sorted(os.listdir(src)):
        if name.endswith(("-shm", "-wal")) or name in ("lock", "query-cache"):
            continue
        path = os.path.join(src, name)
        if os.path.isfile(path):
            shutil.copy2(path, os.path.join(into, name))


def nanos(t):
    secs = calendar.timegm(time.strptime(t[:19], "%Y-%m-%dT%H:%M:%S"))
    frac = t[20:].rstrip("Z")
    return secs * 10**9 + (int((frac + "000000000")[:9]) if frac else 0)


def read_back(binary, store, blocks, into):
    """Write each block's rendered lines to `block-NNN.bin`, separated by NUL."""
    os.makedirs(into, exist_ok=True)
    starts = [b["ts_min"] for b in blocks]
    rows = [0] * len(blocks)
    cur, fh, first = -1, None, True
    env = dict(os.environ, LOGPRESS_QUERY_CACHE="0")
    p = subprocess.Popen([binary, "query", "--data", store, "--since", ALL,
                          "--limit", "1000000000", "--json"],
                         stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, env=env)
    for line in p.stdout:
        if not line.strip():
            continue
        r = json.loads(line)
        if "_summary" in r:
            continue
        ns = nanos(r["time"])
        i = bisect.bisect_right(starts, ns) - 1
        if i < 0 or ns > blocks[i]["ts_max"]:
            sys.exit(f"row at {r['time']} falls in no block")
        if i != cur:
            if i < cur:
                sys.exit("rows came back out of block order")
            if fh:
                fh.close()
            fh = open(os.path.join(into, "block-%03d.bin" % i), "wb")
            cur, first = i, True
        body = r["body"].encode("utf-8")
        if SEP in body:
            sys.exit(f"a body holds a NUL byte, which this harness uses as the row separator: "
                     f"{r['time']}")
        if not first:
            fh.write(SEP)
        fh.write(body)
        first = False
        rows[i] += 1
    if fh:
        fh.close()
    if p.wait() != 0:
        sys.exit(f"{binary} query exited {p.returncode}")
    bad = [(i, rows[i], b["events"]) for i, b in enumerate(blocks) if rows[i] != b["events"]]
    if bad:
        sys.exit(f"rows read back do not match n_events for {len(bad)} blocks: {bad[:5]}")
    return sum(rows)


# N-grams.

def grams(text, n):
    """The distinct n-grams of NUL-separated lines, as tuples of byte values."""
    found = set(zip(*(text[i:] for i in range(n))))
    return {g for g in found if 0 not in g}


def needle_grams(b, n):
    return set(zip(*(b[i:] for i in range(n))))


def interior_words(b):
    """The needle's words with a non-word byte beside them on both sides, inside
    the needle. A word at the needle's edge may be part of a longer word in the
    line, so it is not usable."""
    return {m.group() for m in WORD.finditer(b) if m.start() > 0 and m.end() < len(b)}


def pair_map(pairs):
    bits = bytearray(8192)
    for a, b in pairs:
        i = (a << 8) | b
        bits[i >> 3] |= 0x80 >> (i & 7)
    return bytes(bits)


def map_rules_out(blob, b):
    """The stored byte-pair map's verdict, as `BigramMap::may_contain` gives it."""
    if not blob or len(blob) < 2 or blob[0] != 1 or not blob[1] & 1 or len(b) < 2:
        return False
    bits = blob[2:]
    return any(not bits[((x << 8) | y) >> 3] & (0x80 >> (((x << 8) | y) & 7))
               for x, y in zip(b, b[1:]))


# Needles.

def common_words(path, count):
    """The words of six or more letters held by the most quiet rows of a block."""
    with open(path, "rb") as f:
        lines = f.read().split(SEP)
    held = {}
    for ln in lines:
        if NOISY.search(ln):
            continue
        for w in set(re.findall(rb"[A-Za-z]{6,}", ln)):
            held[w] = held.get(w, 0) + 1
    ranked = sorted(held, key=lambda w: (-held[w], w))
    return [w.decode() for w in ranked[:count]]


def typo(rnd, w):
    i = rnd.randrange(1, len(w) - 1)
    kind = rnd.choice(("swap", "drop", "double", "replace"))
    if kind == "swap":
        return w[:i] + w[i + 1] + w[i] + w[i + 2:]
    if kind == "drop":
        return w[:i] + w[i + 1:]
    if kind == "double":
        return w[:i] + w[i] + w[i:]
    letters = [c for c in string.ascii_lowercase if c != w[i].lower()]
    return w[:i] + rnd.choice(letters) + w[i + 1:]


def build_needles(label, first_block):
    """Every needle has fewer than eight hex digits in a row, so the token
    filter of ADR 0012, which needs a UUID or a hex run of eight, tests none."""
    rnd = random.Random(SEED)
    out = [("absent", ABSENT, "the needle the byte-pair map cannot rule out on corpus30")]
    while len(out) <= RANDOM_WORDS:
        n = rnd.randint(8, 16)
        w = "".join(rnd.choice(string.ascii_lowercase) for _ in range(n))
        if not HEX8.search(w):
            out.append(("absent", w, "random letters"))
    words = common_words(first_block, 2 * TYPOS)
    for w in words:
        t = typo(rnd, w)
        if t != w and t not in words and not HEX8.search(t):
            out.append(("typo", t, f"one edit from {w!r}"))
    for n in NEEDLES.get(label, []):
        if HEX8.search(n[1]):
            sys.exit(f"{n[1]!r} holds a hex run the token filter would test")
        out.append(n)
    return out


class Needle:
    def __init__(self, cls, text, why):
        self.cls, self.text, self.why = cls, text, why
        self.b = text.encode("utf-8")
        low = self.b.lower()
        self.grams = {
            ("exact", 3): needle_grams(self.b, 3), ("lower", 3): needle_grams(low, 3),
            ("exact", 4): needle_grams(self.b, 4), ("lower", 4): needle_grams(low, 4),
            ("exact", "word"): interior_words(self.b),
            ("quiet", 3): needle_grams(self.b, 3), ("quiet", 4): needle_grams(self.b, 4),
            ("noisy", 5): needle_grams(self.b, 5),
        }
        self.absent = {k: [] for k in SETS}
        self.holding = []
        self.map_out = []


# Analysis.

def analyse(path, needles):
    """Distinct counts for one block, and each needle's absent n-grams in it."""
    with open(path, "rb") as f:
        data = f.read()
    lines = data.split(SEP)
    quiet, noisy = [], []
    for ln in lines:
        (noisy if NOISY.search(ln) else quiet).append(ln)
    counts = {"bytes": len(data) - len(lines) + 1,
              "noisy_rows": len(noisy), "noisy_bytes": sum(map(len, noisy))}
    for nd in needles:
        nd.holding.append(sum(1 for ln in lines if nd.b in ln) if nd.b in data else 0)

    pairs = grams(data, 2)
    counts["pairs"] = len(pairs)

    def take(key, found):
        counts["%s_%s" % key] = len(found)
        for nd in needles:
            nd.absent[key].append(sum(1 for g in nd.grams[key] if g not in found))

    lower = data.lower()
    for key, text in ((("exact", 3), data), (("lower", 3), lower),
                      (("exact", 4), data), (("lower", 4), lower)):
        take(key, grams(text, key[1]))
    take(("exact", "word"), set(WORD.findall(data)))
    quiet = SEP.join(quiet)
    take(("quiet", 3), grams(quiet, 3))
    take(("quiet", 4), grams(quiet, 4))
    take(("noisy", 5), grams(SEP.join(noisy), 5) if noisy else set())
    return counts, pairs


def uvarint_len(v):
    return max(1, (v.bit_length() + 6) // 7)


def bloom(n_keys, bits_per_key):
    """(bytes, pass probability of one absent key) for a bloom sized to its keys.
    Two bytes of version and flags, a byte of k and a varint of m precede the
    bits, as `TokenFilter::encode` lays them out."""
    if n_keys == 0:
        return 2, 0.0
    m = max(64, math.ceil(n_keys * bits_per_key))
    k = max(1, round(m / n_keys * math.log(2)))
    return 3 + uvarint_len(m) + (m + 7) // 8, (1 - math.exp(-k * n_keys / m)) ** k


def bitmap(n_keys, nbytes, k):
    m = nbytes * 8
    return 3 + uvarint_len(m) + nbytes, (1 - math.exp(-k * n_keys / m)) ** k


def kept(p, a):
    """Chance a block is kept when `a` absent n-grams must each pass with `p`."""
    return 1.0 if a == 0 else p ** a


def evaluate(design, per_block, needles, blocks, exact=False):
    """Each block's filter size, and the chance each needle keeps each block.
    `exact` gives every filter no false positives: the most its n-grams allow."""
    name, key, sizing = design
    sizes, keep = [], [[0.0] * len(blocks) for _ in needles]
    for i, c in enumerate(per_block):
        if sizing[0] == "split":
            qn = key[1]
            qb, qp = bloom(c["quiet_%d" % qn], BITS_1PCT)
            nb, np_ = bloom(c["noisy_5"], sizing[1]) if c["noisy_rows"] else (0, 0.0)
            sizes.append(qb + nb)
            if exact:
                qp = np_ = 0.0
        elif sizing[0] == "bloom":
            size, p = bloom(c["%s_%s" % key], sizing[1])
            sizes.append(size)
        else:
            size, p = bitmap(c["%s_%s" % key], sizing[1], sizing[2])
            sizes.append(size)
        if exact:
            p = 0.0
        for j, nd in enumerate(needles):
            if sizing[0] == "split":
                q = 1.0 if len(nd.b) < qn else kept(qp, nd.absent[("quiet", qn)][i])
                if not c["noisy_rows"]:
                    z = 0.0
                elif len(nd.b) < 5:
                    z = 1.0
                else:
                    z = kept(np_, nd.absent[("noisy", 5)][i])
                k = 1 - (1 - q) * (1 - z)
            elif not nd.grams[key]:
                k = 1.0
            else:
                k = kept(p, nd.absent[key][i])
            if nd.holding[i] and k < 1.0:
                sys.exit(f"{name} would rule out block {i}, which holds {nd.text!r}")
            keep[j][i] = k
    return sizes, keep


# Read cost.

def blob_read_ms(path, rounds):
    """The fastest of `rounds` passes that select every blob of the table."""
    con = sqlite3.connect(f"file:{path}?mode=ro", uri=True)
    best = math.inf
    for _ in range(rounds):
        t0 = time.perf_counter()
        n = 0
        for (blob,) in con.execute("SELECT filter FROM f ORDER BY block_id"):
            n += blob[len(blob) // 2]
        best = min(best, time.perf_counter() - t0)
    con.close()
    return best * 1000


def read_cost(sets, workdir, rounds):
    """Milliseconds to select one filter per block, for each named list of sizes."""
    rnd = random.Random(SEED)
    out = {}
    for name, sizes in sets.items():
        path = os.path.join(workdir, f"readcost-{name}.db")
        if os.path.exists(path):
            os.remove(path)
        con = sqlite3.connect(path)
        con.execute("CREATE TABLE f(block_id INTEGER PRIMARY KEY, filter BLOB NOT NULL)")
        con.executemany("INSERT INTO f VALUES (?, ?)",
                        [(i, rnd.randbytes(s)) for i, s in enumerate(sizes)])
        con.commit()
        con.close()
        blob_read_ms(path, 2)
        out[name] = {"blocks": len(sizes), "bytes": sum(sizes), "path": path}
    # Interleaved so a burst of load on the machine lands on every design alike.
    for _ in range(3):
        for v in out.values():
            v["ms"] = min(v.get("ms", math.inf), blob_read_ms(v["path"], rounds))
    for v in out.values():
        os.remove(v.pop("path"))
        v["ms"] = round(v["ms"], 3)
    return out


# Main.

def summarise_needle(nd, keep, blocks):
    holding = sum(1 for h in nd.holding if h)
    return {"alone": round(sum(1 - k for k in keep), 1),
            "with_byte_pair_map": round(sum(0 if m else 1 - k
                                            for k, m in zip(keep, nd.map_out)) +
                                        sum(nd.map_out), 1),
            "of": len(blocks) - holding}


def measure_store(label, store, binary, workdir, reuse, keep_files):
    health = storecheck.health(store)
    fatal = [d["defect"] for d in health["defects"]
             if "writing" in d["defect"] or "does not exist" in d["defect"]
             or "no day files" in d["defect"]]
    if fatal:
        sys.exit(f"{store}: " + "; ".join(fatal))
    blocks = read_blocks(store)
    sha = hostinfo.binary_stamp(binary)["sha256"]
    files = os.path.join(workdir, "blocks")
    manifest = {"store": store, "binary_sha256": sha,
                "blocks": [[b["day"], b["id"], b["events"]] for b in blocks]}
    mpath = os.path.join(files, "manifest.json")
    have = None
    if reuse and os.path.exists(mpath):
        with open(mpath) as f:
            have = json.load(f)
    if have == manifest:
        rows = sum(b["events"] for b in blocks)
        print(f"{label}: reusing {files}", file=sys.stderr)
    else:
        copy = os.path.join(workdir, "store")
        print(f"{label}: copying {store}", file=sys.stderr)
        copy_store(store, copy)
        shutil.rmtree(files, ignore_errors=True)
        print(f"{label}: reading every row back", file=sys.stderr)
        rows = read_back(binary, copy, blocks, files)
        shutil.rmtree(copy)
        with open(mpath, "w") as f:
            json.dump(manifest, f)
    paths = [os.path.join(files, "block-%03d.bin" % i) for i in range(len(blocks))]

    needles = [Needle(*n) for n in build_needles(label, paths[0])]
    per_block, reproduced = [], 0
    for i, (b, path) in enumerate(zip(blocks, paths)):
        t0 = time.time()
        counts, pairs = analyse(path, needles)
        if b["map"] and b["map"][1] & 1 and pair_map(pairs) == bytes(b["map"][2:]):
            reproduced += 1
        for nd in needles:
            nd.map_out.append(map_rules_out(b["map"], nd.b))
        counts.update({"events": b["events"], "stored_bytes": b["stored_bytes"],
                       "token_filter_bytes": b["token_filter_bytes"]})
        per_block.append(counts)
        print(f"{label}: block {i + 1}/{len(blocks)} {time.time() - t0:.1f}s "
              f"trigrams={counts['exact_3']} quiet={counts['quiet_3']} "
              f"noisy_rows={counts['noisy_rows']}", file=sys.stderr)
    if reproduced != len(blocks):
        sys.exit(f"{label}: the byte pairs of the rows read back match the stored map in "
                 f"{reproduced} of {len(blocks)} blocks")
    if not keep_files:
        shutil.rmtree(files)

    # Typos and random words count as absent only when no row holds them.
    found_typos = [nd.text for nd in needles if nd.cls == "typo" and any(nd.holding)]
    typos = [nd for nd in needles if nd.cls == "typo" and not any(nd.holding)][:TYPOS]
    for nd in typos:
        nd.cls = "absent"
    needles = [nd for nd in needles if nd.cls != "typo"]
    if any(any(nd.holding) for nd in needles if nd.cls == "absent"):
        sys.exit(f"{label}: an absent needle is held by some row")

    stored = sum(b["stored_bytes"] for b in blocks)
    named = [nd for nd in needles if nd.why not in ("random letters",)
             and not nd.why.startswith("one edit")]

    groups = {
        "absent": lambda nd: nd.cls == "absent",
        "absent_random_words": lambda nd: nd.why == "random letters",
        "absent_typos": lambda nd: nd.why.startswith("one edit"),
        "rare": lambda nd: nd.cls == "rare",
        "common": lambda nd: nd.cls == "common",
    }

    def by_class(shares_of):
        out = {}
        for cls, member in groups.items():
            got = [(s, nd.text) for nd, s in shares_of if member(nd) and s is not None]
            if got:
                low = min(got)
                out[cls] = {"needles": len(got),
                            "mean_share_ruled_out": round(statistics.mean(s for s, _ in got), 4),
                            "min_share_ruled_out": round(low[0], 4),
                            "least_ruled_out": low[1]}
        return out

    def share(r):
        return r["with_byte_pair_map"] / r["of"] if r["of"] else None

    designs = {}
    for design in DESIGNS:
        sizes, keep = evaluate(design, per_block, needles, blocks)
        _, ceiling = evaluate(design, per_block, needles, blocks, exact=True)
        rows_out = [summarise_needle(nd, k, blocks) for nd, k in zip(needles, keep)]
        rows_max = [summarise_needle(nd, k, blocks) for nd, k in zip(needles, ceiling)]
        total = sum(sizes)
        designs[design[0]] = {
            "over": "%s %s" % design[1], "sizing": list(design[2]),
            "bytes_total": total, "share_of_stored": round(total / stored, 5),
            "bytes_per_block_median": int(statistics.median(sizes)),
            "bytes_per_block_max": max(sizes),
            "by_class_with_byte_pair_map": by_class(
                [(nd, share(r)) for nd, r in zip(needles, rows_out)]),
            "by_class_without_false_positives": by_class(
                [(nd, share(r)) for nd, r in zip(needles, rows_max)]),
            "ruled_out": {nd.text: r for nd, r in zip(needles, rows_out) if nd in named},
            "sizes": sizes,
        }

    pair_map_today = []
    for nd in needles:
        free = len(blocks) - sum(1 for h in nd.holding if h)
        pair_map_today.append((nd, sum(nd.map_out) / free if free else None))

    def spread(key):
        v = sorted(c[key] for c in per_block)
        return {"median": int(statistics.median(v)), "max": v[-1], "min": v[0]}

    return {
        "store": store,
        "store_health": {"healthy": health["healthy"],
                         "defects": [d["defect"] for d in health["defects"]],
                         "note": "the trace filter does not enter --contains pruning"},
        "blocks": len(blocks),
        "rows": rows,
        "stored_bytes_total": stored,
        "rendered_bytes_total": sum(c["bytes"] for c in per_block),
        "byte_pair_maps_reproduced": f"{reproduced} of {len(blocks)}",
        "noisy_rows": sum(c["noisy_rows"] for c in per_block),
        "noisy_bytes": sum(c["noisy_bytes"] for c in per_block),
        "distinct_per_block": {k: spread(k) for k in
                               ("pairs", "exact_3", "lower_3", "exact_4", "lower_4",
                                "exact_word", "quiet_3", "quiet_4", "noisy_5")},
        "byte_pair_map_today": by_class(pair_map_today),
        "needles": [{
            "needle": nd.text, "class": nd.cls, "why": nd.why,
            "rows": sum(nd.holding), "blocks_holding": sum(1 for h in nd.holding if h),
            "byte_pair_map_rules_out": sum(nd.map_out),
            "usable_words": sorted(w.decode("utf-8", "replace")
                                   for w in nd.grams[("exact", "word")]),
        } for nd in named],
        "random_words": [nd.text for nd in needles if nd.why == "random letters"],
        "typos": {nd.text: nd.why[len("one edit from "):].strip("'")
                  for nd in needles if nd.why.startswith("one edit")},
        "typos_held_by_some_row": found_typos,
        "designs": designs,
        "per_block": per_block,
    }


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin", required=True)
    ap.add_argument("--store", action="append", default=[],
                    help="LABEL=PATH; the label picks the rare and common needles")
    ap.add_argument("--scratch", default="",
                    help="where the store copies and per-block files go; "
                         "defaults to bench/out/scratch/ngram-filter")
    ap.add_argument("--reuse", action="store_true",
                    help="reuse per-block files a run with --keep left, when the "
                         "store and binary are the same")
    ap.add_argument("--keep", action="store_true", help="keep the per-block files")
    ap.add_argument("--rounds", type=int, default=7,
                    help="passes per design in each of three interleaved read-cost rounds")
    ap.add_argument("--out", default="")
    a = ap.parse_args()
    binary = os.path.abspath(a.bin)
    stores = a.store or [f"corpus30={ROOT}/bench/data/corpus30-store",
                         f"spark16m={ROOT}/bench/data/spark-store"]
    base = os.path.abspath(a.scratch) if a.scratch else scratch.scratch("ngram-filter", clean=False)
    scratch.check(base)

    results = {}
    for spec in stores:
        label, _, path = spec.partition("=")
        workdir = os.path.join(base, label)
        os.makedirs(workdir, exist_ok=True)
        results[label] = measure_store(label, os.path.abspath(path), binary, workdir,
                                       a.reuse, a.keep)

    # ADR 0012 timed corpus30's 44 token filters; without that store there is
    # nothing to scale by, and only the milliseconds measured here are given.
    ref_store = results.get("corpus30")
    sets = {}
    if ref_store:
        sets["stored_token_filters"] = [c["token_filter_bytes"] for c in ref_store["per_block"]]
    for label, r in results.items():
        for name, d in r["designs"].items():
            sets[f"{label}:{name}"] = d["sizes"]
    cost = read_cost(sets, base, a.rounds)
    ref = cost.pop("stored_token_filters", None)
    for label, r in results.items():
        for name, d in r["designs"].items():
            c = cost[f"{label}:{name}"]
            d["read_cost"] = {"ms_here": c["ms"]}
            if ref:
                d["read_cost"]["times_token_filter_read"] = round(c["ms"] / ref["ms"], 2)
                d["read_cost"]["estimate_ms"] = round(c["ms"] / ref["ms"] * ADR_0012_MS, 2)
            del d["sizes"]

    doc = {
        "question": "What would a per-block n-gram filter for --contains cost in bytes, and "
                    "how many blocks would it rule out for absent, rare and common needles?",
        "harness": "bench/ngram-filter/measure.py",
        "contains_semantics": "case-sensitive substring of the rendered body "
                              "(docs/QUERY-API.md)",
        "method": "Rows read back with the binary from a copy of each store, assigned to "
                  "blocks by time. Per block, the distinct byte n-grams of its lines; a "
                  "filter's size follows from its key count, and a block is ruled out "
                  "with probability 1 - p**a, where a is the number of the needle's "
                  "distinct n-grams absent from the block and p the chance one absent "
                  "n-gram passes. Figures are expectations summed over blocks. "
                  "'with_byte_pair_map' counts a block the stored byte-pair map rules out "
                  "as ruled out.",
        "noisy_line": f"a line holding a run of {NOISY_RUN} or more bytes of "
                      "[A-Za-z0-9+/=_-]",
        "word": "a maximal run of [A-Za-z0-9_] and bytes 0x80-0xff; a needle's word is "
                "usable only with a non-word byte on both sides inside the needle",
        "bloom_1pct": {"bits_per_key": round(BITS_1PCT, 3), "k": 7},
        "noisy_bloom_50pct": {"bits_per_key": round(BITS_50PCT, 3), "k": 1},
        "noisy_bloom_75pct": {"bits_per_key": round(BITS_75PCT, 3), "k": 1},
        "seed": SEED,
        "read_cost": {
            "method": "one blob per block of each design's size in a SQLite file in the page "
                      "cache, every blob selected; the fastest of "
                      f"{3 * a.rounds} passes. The same for corpus30's stored token "
                      f"filters, which ADR 0012 timed at {ADR_0012_MS} ms; estimate_ms "
                      "scales by that.",
            "note": "taken on a machine shared with other builds; use the ratio, not ms_here",
            "token_filter_reference": ref,
        },
        "stores": results,
    }
    if a.out:
        stamp.write(a.out, doc, binary)
    else:
        print(json.dumps(doc, indent=1))


if __name__ == "__main__":
    main()
