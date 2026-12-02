# 12. A per-block token filter for `--contains`

**Status:** accepted, 2026-10-15. The owner left the choice to the measurements
below.
**Affects:** `logpress-codec` (seal), `logpress-store` (day-file schema,
`reindex`), `logpress-query` (block pruning)

## Context

A `--contains` query decodes every block in its window unless something rules
the block out first. Two things can:

- the byte-pair map (`block_bigrams`, 8 KiB a block), on by default;
- the column probe (`LOGPRESS_QUERY_PROBE=1`), off by default.

`bench/results/contains-probe.json`, `--contains X --limit 100` over the whole
store:

| store | needle | today | blocks ruled out | probe on | ruled out by probe |
|---|---|---:|---:|---:|---:|
| corpus30 | rare (1 row) | 940 ms | 0 of 44 | 1,468 ms | 34 of 44 |
| corpus30 | absent | 18 ms | 44 of 44 | 18 ms | — |
| corpus30 | common | 116 ms | 0 of 1 | 135 ms | 0 |
| spark16m | rare (4 rows) | 93 ms | 59 of 62 | 94 ms | 0 more |
| spark16m | absent | 6 ms | 62 of 62 | 7 ms | — |

So the slow case is a rare needle in service-style logs, where every block is
decoded to find one row. On Spark the byte-pair map already does the work. The
probe knows which corpus30 blocks to skip, but it costs 800–1,330 ms to find
out, because it decompresses every string column of every block.

The rare corpus30 needle is `/api/v1/shipments/426f2d31-7fb6-fbd9-4b0a-1fedccb65234`.
The masker splits it into the template literal `/api/v1/shipments/` and a UUID
value (`mask.rs`, `Path` containers are re-masked into typed leaves). That UUID
is stored in a typed column, not in the block or global dictionary.

## Options

**A. Map each dictionary id to the blocks that hold it.** Searching the template
literals and the global dictionary costs 0.04–0.21 ms. On Spark it would rule
out about 97% of blocks for `OutOfMemoryError`, but the byte-pair map already
rules out 95% there. On corpus30 it cannot help the rare needle: the part of the
needle that identifies the row is a UUID, and UUIDs are not dictionary entries.

**B. A bloom filter per block over whole value tokens.** At seal, every value
the masker extracts as a UUID, hex run, IPv4 address or integer is added to a
per-block bloom filter, stored in the day file beside `traceid_bloom`. A query
runs the same masker over its needle. If the needle contains one or more whole
tokens of those shapes, a block whose filter lacks any of them is ruled out. A
needle with no whole token falls back to the byte-pair map.

**C. Make the probe cheaper.** Its cost is decompressing and rendering string
columns. Any cheaper form still opens every block's payload.

## Measurement for B

`bench/results/token-bloom.json`, on `bench/data/corpus30-store` (11,351,504
rows, 44 blocks), at 1% false positives. Shapes are matched in order (UUIDs,
hex runs, IPv4, integers) and each match is removed before the next shape is
searched, so nothing is counted twice:

- UUIDs and hex runs only: **4.2 MB against 415.3 MB stored, 1.0%**, about
  95 KB a block.
- All four shapes: 8.5 MB, 2.0%.
- The rare needle's UUID is in **1 block of 44**; the filter rules out about
  42.6 of the other 43.

Reading and testing the filters, from a SQLite file in the page cache
(`SELECT` of every filter, then seven bit tests each): 1.7 ms for 44 filters of
358 KB, 14.1 ms for 330. Fetching only the tested bytes with one query per
probe is slower (10.8 ms and 81.6 ms), so filters are read whole.

## Decision

Build B for UUIDs and hex runs, at 1% false positives.

**No false negatives.** A block is ruled out only when a token taken from the
needle is certain to be in the filter of every block holding the needle. The
same tokenizer runs over rendered lines at seal and over the needle at query
time, and a needle token is used only when that certainty holds:

- **UUID**: `[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}`,
  matched without word boundaries, after lowercasing both sides. Two
  occurrences of this shape can overlap: the last eight digits of one can be
  the first group of the next. So the line side records the shape at every
  offset, not leftmost and non-overlapping, and a line holding the needle then
  yields the needle's UUID whatever surrounds it. A UUID anywhere in the needle
  is usable.
- **Hex run**: a maximal run of 8 or more hex digits holding at least one digit
  and one letter, except one that is exactly the first or last group of a
  UUID. Usable only when the needle has a non-hex character on both sides of
  it, because a run at the needle's edge may be part of a longer run in the
  line, and only when the needle's bytes beside it rule out its being such a
  group in the line.
- A needle with no usable token is pruned by the byte-pair map alone, as today.

**Where it is built.** At seal, in the walk over rendered lines that already
fills the byte-pair map, so no second pass over the block is added. Stored in a
new day-file table keyed by block id, beside `block_bigrams`, and gated on the
same `META_INDEX_VERSION`: a store whose summaries predate it refuses to prune
on it until `logpress reindex` has filled it. Block payloads are unchanged.

## Before merging

- Ingest cost, as a ratio against the base binary on Spark and corpus30.
- `--contains` on every shape the change touches, against the base binary.
- The no-false-negative rules, tested with needles at every edge case above.

## Consequences

Stored bytes grow by about 1% on identifier-heavy logs. A rare-identifier
search on corpus30 would decode about 1.4 blocks instead of 44. Option A stays
open: it is cheap and helps needles made of dictionary words, and it can share
the same pruning step.
