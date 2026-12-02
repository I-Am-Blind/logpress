#!/usr/bin/env python3
"""Renders figures embedded between `<!-- figure: name -->` markers in the docs
from `bench/results/*.json`, and checks two kinds of drift: the document no
longer matching its source (copy-drift), and the source being older than code
that could move it (source-drift, reported as unverified rather than wrong).

Needs no corpus, no store, no release binary and no build, so it can sit in
`make verify`.

    python3 scripts/figures.py            # check; exits non-zero on drift
    python3 scripts/figures.py --write    # regenerate the blocks in place
    python3 scripts/figures.py --measure  # re-run the harness behind stale figures
"""

import argparse
import json
import os
import re
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))

#: Opens a generated block; the name selects the renderer.
OPEN = re.compile(r"^<!--\s*figure:\s*([a-z0-9-]+)\s*(?:[^>]*?)-->\s*$")
CLOSE = re.compile(r"^<!--\s*/figure\s*-->\s*$")


def load(path):
    with open(os.path.join(ROOT, path)) as f:
        return json.load(f)


def commas(n):
    return f"{n:,}"


# Renderers. Each takes the loaded sources in the order the figure declares
# them and returns the block body, without markers or a trailing newline.


def storage_table(storage):
    """§1's five corpora, ordered by size so the table does not depend on the
    order the harness happened to run them in."""
    rows = sorted(storage["corpora"], key=lambda c: c["raw_bytes"])
    out = [
        "| corpus | raw | logpress | ratio | of which payload | gzip -6 | zstd -3 |",
        "|---|---:|---:|---:|---:|---:|---:|",
    ]
    for c in rows:
        out.append(
            f"| {c['corpus']} | {commas(c['raw_bytes'])} | {commas(c['stored_bytes'])} "
            f"| {c['ratio_vs_raw']:.2f}x | {commas(c['payload_bytes'])} "
            f"| {commas(c['gzip_6']['bytes'])} | {commas(c['zstd_3']['bytes'])} |"
        )
    raw = sum(c["raw_bytes"] for c in rows)
    stored = sum(c["stored_bytes"] for c in rows)
    out.append(
        f"| **total** | **{commas(raw)}** | **{commas(stored)}** "
        f"| **{raw / stored:.2f}x** | **{commas(sum(c['payload_bytes'] for c in rows))}** "
        f"| **{commas(sum(c['gzip_6']['bytes'] for c in rows))}** "
        f"| **{commas(sum(c['zstd_3']['bytes'] for c in rows))}** |"
    )
    return "\n".join(out)


def template_counts(storage):
    """What a forwarder would send if `TEMPLATE_SYNC` were sent once at connect.

    Both columns come from `meta.db` via `bench/ingest-parallel/digest.py`, so
    they are one measurement of one store.
    """
    rows = sorted(storage["corpora"], key=lambda c: c["templates"])
    out = [
        "| corpus | templates | template text, all of it |",
        "|---|---:|---:|",
    ]
    for c in rows:
        out.append(
            f"| {c['corpus']} | {commas(c['templates'])} "
            f"| {commas(c['template_text_bytes'])} B |"
        )
    return "\n".join(out)


def template_counts_corroborated(storage, oo_spark):
    """Checks, but does not render, that `openobserve-query-spark.json` counted
    the same templates independently; a silent divergence means one is wrong.
    """
    sizes = oo_spark["finding"]["template_text_sizes"]
    for c in storage["corpora"]:
        them = sizes.get(c["corpus"].lower())
        if them is None:
            raise SystemExit(
                f"template-counts: storage.json has {c['corpus']} and the "
                f"corroborating openobserve-query-spark.json does not"
            )
        for field, mine in (("templates", c["templates"]),
                            ("template_text_bytes", c["template_text_bytes"])):
            if them[field] != mine:
                raise SystemExit(
                    f"template-counts: two independent runs disagree on "
                    f"{c['corpus']} {field}: storage.json says {mine}, "
                    f"openobserve-query-spark.json says {them[field]}. One of them "
                    f"has gone stale. Re-run a harness; do not pick a side."
                )


def readme_storage_table(storage):
    """The five corpora as the README shows them: each store against the raw
    file and against `gzip -6` and `zstd -3` of the same file."""
    rows = sorted(storage["corpora"], key=lambda c: c["raw_bytes"])
    out = [
        "| corpus | records | raw | logpress | ratio | vs gzip -6 | vs zstd -3 |",
        "|---|---:|---:|---:|---:|---:|---:|",
    ]

    def line(name, recs, raw, stored, gz, zs, bold=False):
        b = "**" if bold else ""
        return (f"| {b}{name}{b} | {b}{commas(recs)}{b} | {b}{commas(raw)}{b} "
                f"| {b}{commas(stored)}{b} | {b}{raw / stored:.2f}x{b} "
                f"| {b}{gz / stored:.2f}x{b} | {b}{zs / stored:.2f}x{b} |")

    for c in rows:
        out.append(line(c["corpus"], c["records"], c["raw_bytes"], c["stored_bytes"],
                        c["gzip_6"]["bytes"], c["zstd_3"]["bytes"]))
    out.append(line("total", sum(c["records"] for c in rows),
                    sum(c["raw_bytes"] for c in rows),
                    sum(c["stored_bytes"] for c in rows),
                    sum(c["gzip_6"]["bytes"] for c in rows),
                    sum(c["zstd_3"]["bytes"] for c in rows), bold=True))
    return "\n".join(out)


#: The block-size harness's query shapes, in table order; the needles for
#: each `--contains` row are in the results file.
BLOCK_SIZE_SHAPES = [
    ("newest_100", "`--order desc --limit 100`"),
    ("errors_100", "`--min-severity 17 --limit 100`"),
    ("histogram_1m", "`--histogram 1m`"),
    ("group_by_severity", "`--group-by severity`"),
    ("contains_common", "`--contains`, a common needle"),
    ("contains_rare", "`--contains`, a rare needle"),
    ("contains_rare_value", "`--contains`, a rare value with no UUID or hex run"),
    ("contains_absent", "`--contains`, a needle in no line"),
    ("contains_absent_pairs", "`--contains`, a needle in no line whose byte pairs all occur"),
]


def block_size_table(sweep):
    """One table per corpus: what each `storage.block_events` value stores and
    what each query shape costs on it. A query cell is the median elapsed time
    and the blocks the query decoded."""
    out = []
    for name, corpus in sweep["corpora"].items():
        sizes = sorted(corpus["sizes"], key=int, reverse=True)
        rows = [corpus["sizes"][s] for s in sizes]
        if out:
            out.append("")
        out.append(f"**{name}** (`{corpus['log']}`)")
        out.append("")
        out.append("| events per block | " + " | ".join(commas(int(s)) for s in sizes) + " |")
        out.append("|---|" + "---:|" * len(sizes))
        if all(r.get("blocks") is not None for r in rows):
            out.append("| blocks | " + " | ".join(commas(r["blocks"]) for r in rows) + " |")
        out.append("| stored bytes | " + " | ".join(commas(r["stored_bytes"]) for r in rows) + " |")
        out.append("| stored, against the first column | "
                   + " | ".join(f"{r['stored_bytes'] / rows[0]['stored_bytes']:.3f}x"
                                for r in rows) + " |")
        out.append("| `ingest-file`, one run | "
                   + " | ".join(f"{r['ingest_s']:.1f} s" for r in rows) + " |")
        for key, label in BLOCK_SIZE_SHAPES:
            if key not in rows[0]["queries"]:
                continue
            cells = []
            for r in rows:
                q = r["queries"][key]
                n = q["blocks_decoded"]
                cells.append(f"{q['elapsed_ms']:,.1f} ms ({n} block{'' if n == 1 else 's'})")
            out.append(f"| {label} | " + " | ".join(cells) + " |")
    return "\n".join(out)


#: `bench/query/measure.py`'s shapes, in the order the table shows them.
QUERY_SHAPES = [
    ("tail_newest", "the newest 20 lines"),
    ("trace_pivot", "every line of one trace"),
    ("narrow_window", "a ten-second window"),
    ("severity_only", "`--min-severity 17`"),
    ("substring_rare", "`--contains`, a rare needle"),
    ("substring_absent", "`--contains`, a needle in no line"),
    ("full_scan", "every line"),
]


def query_shapes_table(shapes_doc):
    """`bench/query/measure.py`'s shapes: median time to the first line and to
    the last, and how many blocks each decoded."""
    out = [
        "| shape | lines returned | blocks decoded | first line | last line |",
        "|---|---:|---:|---:|---:|",
    ]
    for key, label in QUERY_SHAPES:
        s = shapes_doc["shapes"].get(key) or {}
        if "elapsed_ms" not in s:
            continue
        first = s.get("first_result_ms")
        first = f"{first:,.1f} ms" if first is not None else "none"
        out.append(f"| {label} | {commas(int(s['events_matched']))} "
                   f"| {int(s['blocks_decoded'])} "
                   f"| {first} | {s['elapsed_ms']:,.1f} ms |")
    return "\n".join(out)


def ingest_table(ingest):
    """`ingest-file` on each corpus with the built-in defaults: every timed
    run, the cores it used and its peak RSS."""
    rows = sorted(ingest["corpora"], key=lambda c: c["raw_bytes"])
    out = [
        "| corpus | records | raw | wall, each run | records/s | MB/s | cores | peak RSS |",
        "|---|---:|---:|---:|---:|---:|---:|---:|",
    ]
    for c in rows:
        cfg = next(x for x in c["configs"] if x["config"] == "capture_off")
        runs = cfg["runs"]
        walls = " / ".join(f"{r['wall_seconds']:.1f} s" for r in runs)
        rates = [r["records_per_second_read"] for r in runs]
        mbs = [r["mb_per_second"] for r in runs]
        cores = [r["cores_used"] for r in runs]
        rss = max(r["peak_rss_bytes"] for r in runs)

        def span(lo, hi):
            return lo if lo == hi else f"{lo}–{hi}"
        out.append(
            f"| {c['corpus']} | {commas(runs[0]['records_read'])} | {commas(c['raw_bytes'])} "
            f"| {walls} | {span(commas(min(rates)), commas(max(rates)))} "
            f"| {span(f'{min(mbs):.1f}', f'{max(mbs):.1f}')} "
            f"| {span(f'{min(cores):.2f}', f'{max(cores):.2f}')} "
            f"| {rss / 2**20:,.0f} MiB |")
    return "\n".join(out)


def openobserve_storage_table(oo):
    """Both stores' bytes for each corpus, from one sitting on one machine."""
    out = [
        "| corpus | raw | OpenObserve | B/event | of which index | logpress | B/event | smaller |",
        "|---|---:|---:|---:|---:|---:|---:|---:|",
    ]
    for d in oo["datasets"]:
        idx = (d.get("openobserve_breakdown") or {}).get("inverted_index_bytes")
        out.append(
            f"| {d['name']} | {commas(d['raw_bytes'])} | {commas(d['openobserve_bytes'])} "
            f"| {d['openobserve_bytes_per_record']:.2f} "
            f"| {commas(idx) if idx is not None else 'n/a'} "
            f"| {commas(d['logpress_bytes'])} | {d['logpress_bytes_per_record']:.2f} "
            f"| {d['logpress_smaller_by']:.2f}x |")
    a = oo["aggregate"]
    idx = a.get("openobserve_inverted_index_bytes")
    out.append(
        f"| **total** | **{commas(a['raw_bytes'])}** | **{commas(a['openobserve_bytes'])}** "
        f"| **{a['openobserve_bytes_per_record']:.2f}** "
        f"| **{commas(idx) if idx is not None else 'n/a'}** "
        f"| **{commas(a['logpress_bytes'])}** | **{a['logpress_bytes_per_record']:.2f}** "
        f"| **{a['logpress_smaller_by']:.2f}x** |")
    return "\n".join(out)


def openobserve_query_table(q):
    """Median latency of each shape on both stores, both result caches off."""
    out = [
        "| shape | OpenObserve | logpress `query-server` | logpress CLI, a new process each time |",
        "|---|---:|---:|---:|",
    ]

    def ms(side):
        lat = (side or {}).get("latency")
        return f"{lat['median_ms']:,.1f} ms" if lat else "not asked"

    for name, row in q["shapes"].items():
        out.append(f"| `{name}` | {ms(row.get('openobserve'))} "
                   f"| {ms(row.get('logpress_server'))} | {ms(row.get('logpress_cli'))} |")
    return "\n".join(out)


# `sources`: the files a figure renders from, the only ones whose freshness
# is gated. `measures`: paths whose change could move the figure, kept
# narrow on purpose. `corroborate`: an optional second measurement, asserted
# but never rendered and never dated.

FIGURES = {
    "storage-table": {
        "doc": "docs/BENCHMARKS.md",
        "render": storage_table,
        "sources": ["bench/results/storage.json"],
        # --measure runs this; ten minutes over 5.8 GB of corpora, so it's opt-in.
        "remeasure": ["python3", "bench/storage/measure.py",
                      "--out", "bench/results/storage.json"],
        # Bytes on disk come from codec, store and ingest; query and network can't move them.
        "measures": [
            "crates/codec/src",
            "crates/store/src",
            "crates/ingest/src",
        ],
    },
    "template-counts": {
        "doc": "docs/WIRE.md",
        "render": template_counts,
        "sources": ["bench/results/storage.json"],
        # The same harness writes the same file; both figures come out of it.
        "remeasure": ["python3", "bench/storage/measure.py",
                      "--out", "bench/results/storage.json"],
        "corroborate": (
            template_counts_corroborated,
            ["bench/results/openobserve-query-spark.json"],
        ),
        # A template count moves only with the masker and the miner.
        "measures": [
            "crates/codec/src/mask.rs",
            "crates/codec/src/drain.rs",
            "crates/codec/src/template.rs",
        ],
    },
    "readme-storage-table": {
        "doc": "README.md",
        "render": readme_storage_table,
        "sources": ["bench/results/storage.json"],
        "remeasure": ["python3", "bench/storage/measure.py",
                      "--out", "bench/results/storage.json"],
        # The same quantities as `storage-table`, so the same paths.
        "measures": [
            "crates/codec/src",
            "crates/store/src",
            "crates/ingest/src",
        ],
    },
    "ingest-table": {
        "doc": "docs/BENCHMARKS.md",
        "render": ingest_table,
        "sources": ["bench/results/ingest.json"],
        "remeasure": ["python3", "bench/ingest/measure.py",
                      "--out", "bench/results/ingest.json"],
        # `ingest-file` reads, mines, encodes and seals, and writes the store.
        "measures": [
            "crates/codec/src",
            "crates/store/src",
            "crates/ingest/src",
        ],
    },
    "block-size-table": {
        "doc": "docs/BENCHMARKS.md",
        "render": block_size_table,
        "sources": ["bench/results/block-size.json"],
        # codec, store and ingest write each store; query reads it.
        "measures": [
            "crates/codec/src",
            "crates/store/src",
            "crates/ingest/src",
            "crates/query/src",
        ],
    },
    "openobserve-storage-table": {
        "doc": "docs/BENCHMARKS.md",
        "render": openobserve_storage_table,
        "sources": ["bench/results/openobserve-real-corpus.json"],
        # Only the logpress column can move with this tree; OpenObserve's is
        # pinned by image digest.
        "measures": [
            "crates/codec/src",
            "crates/store/src",
            "crates/ingest/src",
        ],
    },
    "openobserve-query-table": {
        "doc": "docs/BENCHMARKS.md",
        "render": openobserve_query_table,
        "sources": ["bench/results/openobserve-query.json"],
        # Only the logpress columns can move with this tree.
        "measures": [
            "crates/codec/src",
            "crates/store/src",
            "crates/query/src",
        ],
    },
    "query-shapes-table": {
        "doc": "docs/BENCHMARKS.md",
        "render": query_shapes_table,
        "sources": ["bench/results/query-shapes.json"],
        "remeasure": ["python3", "bench/query/measure.py",
                      "--out", "bench/results/query-shapes.json"],
        "measures": [
            "crates/codec/src",
            "crates/store/src",
            "crates/ingest/src",
            "crates/query/src",
        ],
    },
}


def git(*args):
    return subprocess.run(
        ["git", "-C", ROOT, *args], capture_output=True, text=True, check=True
    ).stdout.strip()


COMMIT_IN_VERSION = re.compile(r"\(([0-9a-f]{7,40})\s")


def taken_at(source, doc):
    """When a result file was measured, from most to least exact: the commit in
    its `binary.version` stamp, its own `date` field, or the commit that added
    it (an upper bound, since a measurement can't postdate its own commit).

    Returns `(commit, how)`, or `(None, None)` if nothing dates it yet.
    """
    version = (doc.get("binary") or {}).get("version") or ""
    m = COMMIT_IN_VERSION.search(version)
    if m:
        commit = m.group(1)
        try:
            git("cat-file", "-e", commit + "^{commit}")
            return commit, f"was measured with build {commit}"
        except subprocess.CalledProcessError:
            print(
                f"  note   {source} names build {commit}, which is not in this "
                f"tree; falling back to its date",
                file=sys.stderr,
            )
    return None, None


def added_at(source):
    """The commit that first put a file in the tree, newest first if it has been
    added more than once."""
    out = git("log", "--diff-filter=A", "--format=%h", "--", source)
    return out.splitlines()[0] if out else None


def freshness_failures(name, fig, docs):
    """Commits that landed after each of a figure's sources was measured."""
    problems = []
    for source in fig["sources"]:
        doc = docs[source]
        date = doc.get("date")
        commit, how = taken_at(source, doc)
        if commit is None and date:
            since = git("log", "-1", "--format=%cs", "--", *fig["measures"])
            if since and since > date:
                problems.append(
                    f"{name}: {source} was measured {date} and "
                    f"{', '.join(fig['measures'])} was last touched {since}. "
                    f"Re-run the harness. (Compared by date, to the day, because "
                    f"this file records no build; a same-day change is missed.)"
                )
            continue
        if commit is None:
            commit = added_at(source)
            if commit is None:
                problems.append(
                    f"{name}: {source} has no build stamp, no `date`, and is not "
                    f"committed, so nothing can say how old it is."
                )
                continue
            how = (
                f"carries no stamp, so the commit that added it ({commit}) is the "
                f"latest it can have been measured"
            )
        landed = git(
            "log", f"{commit}..HEAD", "--format=%h %s", "--", *fig["measures"]
        )
        if landed:
            listed = "\n".join(f"      {line}" for line in landed.splitlines())
            problems.append(
                f"{name}: {source} {how}, and these commits have touched "
                f"{', '.join(fig['measures'])} since:\n{listed}\n"
                f"    The figure is not necessarily wrong. It is unverified, which is "
                f"what this check can honestly say. Re-run the harness that writes "
                f"{source}."
            )
    return problems


def blocks(text, path):
    """Every generated block in a document, as (name, start, end) line indices
    where `start` is the line after the opening marker and `end` the line of the
    closing one."""
    lines = text.splitlines()
    found, open_at, open_name = [], None, None
    for i, line in enumerate(lines):
        m = OPEN.match(line)
        if m:
            if open_at is not None:
                raise SystemExit(f"{path}:{i + 1}: a figure block opened inside another")
            open_at, open_name = i + 1, m.group(1)
        elif CLOSE.match(line):
            if open_at is None:
                raise SystemExit(f"{path}:{i + 1}: closing marker with nothing open")
            found.append((open_name, open_at, i))
            open_at = None
    if open_at is not None:
        raise SystemExit(f"{path}: figure `{open_name}` is never closed")
    return lines, found


def stale_names():
    """Figures whose source was measured before code that could move it.

    Factored out so `--measure` can't compute a different set than the check reports.
    """
    sources = {}
    for fig in FIGURES.values():
        for s in fig["sources"]:
            sources.setdefault(s, load(s))
    out = set()
    for name, fig in FIGURES.items():
        if freshness_failures(name, fig, sources):
            out.add(name)
    return out


def remeasure(only=None):
    """Re-runs the harness behind each stale figure, then rewrites the prose.

    Not part of `make ci`: it needs a release binary and 5.8 GB of corpora.
    """
    import subprocess

    binary = os.path.join(ROOT, "target", "release", "logpress")
    if not os.path.isfile(binary):
        print("No release binary at target/release/logpress.")
        print("`cargo build --release` first: no harness in this tree builds one.")
        return 1

    stale = stale_names() if only is None else {only}
    if only and only not in FIGURES:
        print(f"No figure named {only!r}. Known: {', '.join(sorted(FIGURES))}")
        return 1
    if not stale:
        print("Nothing is stale. Every tracked figure was measured by a build "
              "no later than the code that can move it.")
        return 0

    # One harness can write the source for several figures, so run each command once.
    todo = {}
    for name in sorted(stale):
        cmd = FIGURES[name].get("remeasure")
        if not cmd:
            print(f"  {name}: stale, and no `remeasure` command is registered "
                  f"for it. Add one, or delete the figure: a figure that cannot "
                  f"be regenerated is a literal with a marker around it.")
            continue
        todo.setdefault(tuple(cmd), []).append(name)

    if not todo:
        return 1

    failed = 0
    for cmd, names in todo.items():
        print(f"  re-measuring {', '.join(names)}")
        print(f"    $ {' '.join(cmd)}")
        r = subprocess.run(list(cmd), cwd=ROOT, check=False)
        if r.returncode != 0:
            print(f"    FAILED (exit {r.returncode}). The figure keeps the "
                  f"number it had; a half-written source would be worse.")
            failed += 1
    if failed:
        return 1

    print("  rewriting the blocks from the new sources")
    return run_check(write=True)


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--write", action="store_true",
                    help="regenerate the blocks in place instead of checking them")
    ap.add_argument("--measure", action="store_true",
                    help="re-run the harness behind every stale figure, then "
                         "rewrite the blocks from what it produced. Minutes and "
                         "a release binary, not milliseconds -- never in `make ci`.")
    ap.add_argument("--only", default="",
                    help="with --measure, re-run only this figure's harness")
    a = ap.parse_args()

    if a.measure:
        return remeasure(only=a.only or None)

    return run_check(write=a.write)


def run_check(write=False):
    """Do the documents agree with the result files, and has code moved under them?

    Split out of `main` so `--measure` can rewrite blocks without re-parsing args.
    """

    # A `measures` path that no longer exists would make `git log` return
    # nothing, so the freshness half would pass forever.
    for name, fig in FIGURES.items():
        for p in fig["measures"]:
            if not os.path.exists(os.path.join(ROOT, p)):
                raise SystemExit(
                    f"{name} measures `{p}`, which does not exist. A `git log` over "
                    f"a path that is gone can never fire; move the entry, do not "
                    f"leave it."
                )

    sources = {}
    for fig in FIGURES.values():
        for s in fig["sources"]:
            sources.setdefault(s, load(s))

    rendered = {}
    for name, fig in FIGURES.items():
        body = fig["render"](*[sources[s] for s in fig["sources"]])
        rendered[name] = body.rstrip("\n")
        check, others = fig.get("corroborate", (None, []))
        if check:
            check(*[sources[s] for s in fig["sources"]], *[load(o) for o in others])

    stale, drifted, written = [], [], []
    for path in sorted({f["doc"] for f in FIGURES.values()}):
        full = os.path.join(ROOT, path)
        with open(full) as f:
            text = f.read()
        lines, found = blocks(text, path)
        seen = set()
        for name, _start, _end in found:
            if name not in FIGURES:
                raise SystemExit(f"{path}: no renderer named `{name}`")
            if FIGURES[name]["doc"] != path:
                raise SystemExit(
                    f"{path}: figure `{name}` is registered against "
                    f"{FIGURES[name]['doc']}"
                )
            seen.add(name)
        missing = {n for n, f in FIGURES.items() if f["doc"] == path} - seen
        if missing:
            raise SystemExit(
                f"{path}: registered figure(s) {', '.join(sorted(missing))} have no "
                f"markers in the document. A renderer nothing renders is worse than "
                f"no renderer: it looks like a guarantee."
            )
        # Replace back to front so the earlier line indices stay valid.
        out = list(lines)
        for name, start, end in sorted(found, key=lambda b: -b[1]):
            have = "\n".join(out[start:end])
            want = rendered[name]
            if have == want:
                continue
            if write:
                out[start:end] = want.splitlines()
                written.append(f"{path}: {name}")
            else:
                drifted.append(
                    f"{name} in {path} is not what {', '.join(FIGURES[name]['sources'])} "
                    f"says. Run `make figures`.\n"
                    + "\n".join(f"      - {ln}" for ln in have.splitlines())
                    + "\n"
                    + "\n".join(f"      + {ln}" for ln in want.splitlines())
                )
        if write and out != lines:
            with open(full, "w") as f:
                f.write("\n".join(out) + ("\n" if text.endswith("\n") else ""))

    for name, fig in FIGURES.items():
        stale += freshness_failures(name, fig, sources)

    if write:
        for w in written:
            print(f"  rewrote  {w}")
        if not written:
            print("  no change")
    else:
        for d in drifted:
            print(f"  DRIFT    {d}")
    for s in stale:
        print(f"  STALE    {s}")

    # Drift fails everywhere: --write fixes it in no time. Staleness only
    # fails under LOGPRESS_FIGURES_STRICT=1 (set by the nightly), since its
    # only fix is a ten-minute harness run over 5.8 GB of corpora.
    strict = os.environ.get("LOGPRESS_FIGURES_STRICT") == "1"
    if drifted or stale:
        print()
        if drifted:
            print("A document disagrees with the file it is generated from.")
            print("Run `make figures` to regenerate it.")
        if stale:
            print("A result file is older than code that can move it.")
            print("It is unverified, not known wrong. Re-run its harness when")
            print("you can; the nightly figures job fails on this.")
        if drifted or strict:
            return 1
        return 0
    if not write:
        n = len(FIGURES)
        print(f"  {n} generated figure{'s' if n != 1 else ''}, all current.")
    return 0



if __name__ == "__main__":
    sys.exit(main())
