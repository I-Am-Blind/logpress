# 13. A per-block n-gram filter for `--contains`

**Status:** proposed, 2026-10-22. Not built. Needs the owner's decision: it adds
stored bytes.
**Affects:** `logpress-codec` (seal), `logpress-store` (day-file schema,
`reindex`), `logpress-query` (block pruning)

## Context

A `--contains` query decodes every block in its window unless something rules
the block out first. Two things can, both per block and stored in the day file:

- the byte-pair map (`block_bigrams`, 8 KiB a block): one bit for each ordered
  pair of bytes that occurs in a line of the block;
- the token filter (`block_tokens`, ADR 0012): a bloom filter of the block's
  UUIDs and hex runs, which tests only a needle that holds one.

`--contains` is a case-sensitive substring of the rendered body
(`docs/QUERY-API.md`).

On corpus30 (11,351,504 lines, 44 blocks of up to 262,144 rows) the absent
needle `zzqqxxabsent` has every byte pair present in every block and holds no
hex run, so every block is decoded: 4.3 s on the bench VM. A rare word takes
the same path. OpenObserve answers both from a full-text index in about 100 ms.

Payload dumps are the cause. 55,840 of corpus30's rows (0.49%) hold a run of
64 or more bytes of `[A-Za-z0-9+/=_-]`, 256 MB of its 1,184 MB of rendered
lines. Nearly all are the generator's `overlong` lines, 0.5% of rows by its
malformed mix: `payload dump follows: ` and 512 to 16,384 random base64
characters. Random base64 has 262,144 possible trigrams. A block holds a
median of 268,726 distinct trigrams; its other rows hold 12,305.

corpus30's lines are made from the fixed word lists of
`bench/corpus30/gen_corpus30.py`, so a needle that is rare there is a value,
not a word.

Spark (16,075,117 lines, 62 blocks) has no payload dumps; a block holds a
median of 4,657 distinct trigrams. 73,473 of its rows (0.46%) hold such a run
all the same: long file paths. There the byte-pair map rules out every
block for a random word, 49% of them for a typo of a common word, and every
block that does not hold `OutOfMemoryError` or `TaskSetManager`.

## Options

Each is a filter per block, filled at seal from the block's rendered lines,
stored in a day-file table of its own beside `block_bigrams`, and tested in the
scan's first pass, before the payload is read. An n-gram is n consecutive bytes
of one line.

- **A. Trigram bloom filter**, sized from the block's distinct trigrams at 1%
  false positives: 9.585 bits a trigram, seven hashes.
- **B. 4-gram bloom filter**, the same for 4-grams.
- **C. Trigram bitmap of fixed size**: 16, 32 or 64 KiB, with one or two bits
  set per trigram.
- **D. Word bloom filter** at 1%. A word is a maximal run of `[A-Za-z0-9_]` and
  bytes of 0x80 and above. A needle's word is usable only when the needle holds
  a non-word byte on both sides of it, because a word at the needle's edge may
  be part of a longer word in the line. A needle of one word has none, so D
  cannot rule out a one-word needle at all.
- **E. Split by line.** A line holding a run of 64 or more bytes of
  `[A-Za-z0-9+/=_-]` (a base64, base64url or hex payload) is noisy; every other
  line is quiet. Quiet lines fill a trigram bloom filter at 1%. Noisy lines
  fill a 5-gram filter with one hash, at 1.44 bits a 5-gram, so that an absent
  5-gram passes with probability 0.5, or at 0.72 bits (0.75). A block is ruled
  out only when both filters rule the needle out. **E4** is E at 0.5 with
  quiet 4-grams in place of trigrams.

A and B were also measured with both sides lowercased (ASCII only).

## Measurements

`bench/results/ngram-filter.json`, from `bench/ngram-filter/measure.py`. Every
row was read back with the binary and assigned to its block by time. The byte
pairs of the rows read back equal the stored byte-pair map in 44 of 44 and 62
of 62 blocks, so the counts are over the lines each block was sealed from.

A filter passes an absent n-gram with a probability `p` that follows from its
size, and a block is kept only if every absent n-gram of the needle passes. A
block is ruled out with probability 1 - p^a, where `a` is the number of the
needle's distinct n-grams absent from the block. The figures are that, summed
over the blocks that do not hold the needle, as a share of them, and averaged
over the needles of a column; they count the blocks the byte-pair map rules
out already. Every block that holds a needle has `a = 0` under every design,
which the harness asserts.

Absent needles, 41 per store: `zzqqxxabsent`, 20 random words of 8 to 16
lowercase letters, and 20 one-edit typos of the store's most common words
(`tennt`, `updatted`, `brodcast`, `MmoryStore`), kept only when no row holds
them. Read cost is per full-window query: one blob per block of each design's
size, selected from a SQLite file in the page cache, timed against corpus30's
stored token filters (4.2 MB) and scaled to the 1.7 ms ADR 0012 measured for
them. The machine was shared with other builds, so only the ratio is used.

corpus30, 415.3 MB stored:

| | bytes added | of stored | a block, median / max | absent needles | random words | typos | read |
|---|---:|---:|---:|---:|---:|---:|---:|
| byte-pair map alone | | | 8 KiB | 0% | 0% | 0% | |
| A | 14.2 MB | 3.41% | 322 / 322 KB | 0% | 0% | 0% | 5.5 ms |
| A, lowercased | 3.2 MB | 0.77% | 73 / 73 KB | 0% | 0% | 0% | 1.25 ms |
| B | 263.7 MB | 63.5% | 6.06 / 6.61 MB | 94.4% | 100% | 88.4% | 133 ms |
| B, lowercased | 97.9 MB | 23.6% | 2.24 / 2.29 MB | 3% | 4.9% | 1.1% | 46 ms |
| C, 16 KiB, k = 1 or 2 | 0.72 MB | 0.17% | 16 KiB | 0% | 0% | 0% | 0.3 ms |
| C, 32 KiB, k = 1 or 2 | 1.44 MB | 0.35% | 32 KiB | 0% | 0% | 0% | 0.6 ms |
| C, 64 KiB, k = 1 or 2 | 2.88 MB | 0.69% | 64 KiB | 0% | 0% | 0% | 1.1 ms |
| D | 23.6 MB | 5.68% | 543 / 564 KB | 0% | 0% | 0% | 9.9 ms |
| E, noisy at 0.5 | 46.5 MB | 11.2% | 1.07 / 1.19 MB | 88.5% | 98.1% | 78.5% | 21 ms |
| E, noisy at 0.75 | 23.6 MB | 5.68% | 542 / 602 KB | 70.8% | 85.1% | 55.5% | 9.7 ms |
| E4 | 52.8 MB | 12.7% | 1.21 / 1.33 MB | 93.2% | 98.1% | 88.1% | 25 ms |

Spark, 24.3 MB stored:

| | bytes added | of stored | a block, median / max | absent needles | random words | typos | read |
|---|---:|---:|---:|---:|---:|---:|---:|
| byte-pair map alone | | | 8 KiB | 75.2% | 100% | 49.1% | |
| A | 406 KB | 1.68% | 5.6 / 11.7 KB | 97.7% | 100% | 95.3% | 0.22 ms |
| A, lowercased | 390 KB | 1.61% | 5.4 / 11.1 KB | 97.7% | 100% | 95.3% | 0.21 ms |
| B | 2.19 MB | 9.02% | 33 / 52 KB | 99.99% | 100% | 99.98% | 0.85 ms |
| B, lowercased | 2.17 MB | 8.96% | 33 / 51 KB | 99.99% | 100% | 99.98% | 0.85 ms |
| C, 16 KiB, k = 1 / 2 | 1.02 MB | 4.19% | 16 KiB | 97.2 / 97.7% | 100% | 94.3 / 95.3% | 0.44 ms |
| C, 32 KiB, k = 1 / 2 | 2.03 MB | 8.38% | 32 KiB | 97.5 / 97.8% | 100% | 95.0 / 95.5% | 0.79 ms |
| C, 64 KiB, k = 1 / 2 | 4.06 MB | 16.8% | 64 KiB | 97.7 / 97.8% | 100% | 95.3 / 95.6% | 1.5 ms |
| D | 4.80 MB | 19.8% | 82 / 110 KB | 75.2% | 100% | 49.1% | 2.0 ms |
| E, noisy at 0.5 | 425 KB | 1.75% | 6.8 / 12.4 KB | 95.7% | 100% | 91.2% | 0.24 ms |
| E, noisy at 0.75 | 384 KB | 1.58% | 5.9 / 9.8 KB | 90.7% | 100% | 80.9% | 0.22 ms |
| E4 | 2.14 MB | 8.81% | 34 / 45 KB | 97.8% | 100% | 95.5% | 0.86 ms |

Rare and common needles separate no design from another:

- corpus30, `SKU-012345` (7 rows in 6 blocks) and `19.90.216.45` (1 row): no
  design rules out any of the 38 and 43 blocks that do not hold them. Digits,
  dots and dashes make few distinct n-grams, and every block holds all of
  them. D has two usable words in the address, `90` and `216`, and every
  block holds both.
- corpus30, `/api/v1/search`: in all 44 blocks.
- Spark, `OutOfMemoryError` (4 rows in 3 blocks) and `TaskSetManager` (47,889
  rows in 19 blocks): the byte-pair map already rules out all 59 and all 43
  blocks that do not hold them.

What the tables show:

- **A and C rule out nothing on corpus30, at any size.** With no false
  positives at all they would still rule out none of the 44 blocks for any of
  the 41 absent needles: every trigram of each is in every block. On Spark A
  takes typos from 49% of blocks to 95% for 406 KB. C rules out about as much
  for 2.5 to 10 times the bytes: a block there holds 3,162 to 9,776 trigrams,
  and a sized filter gives each block the bits its own count needs.
- **B works on corpus30 at 63.5% of its stored bytes**: a block holds 5.1
  million distinct 4-grams. Lowercased it rules out 3%, because folding the
  letters leaves base64 38 symbols, and a block's 1.87 million lowercased
  4-grams are most of the 38^4 = 2.09 million there are.
- **D has a usable word only in `19.90.216.45` and `/api/v1/search`**, and
  every block holds those words. On Spark it adds nothing to the byte-pair map,
  for 19.8% of stored bytes.
- **E's cost is its noisy filter**: on corpus30 a block holds 5.85 million
  distinct 5-grams of noisy lines and 12,305 trigrams of quiet ones, and the
  noisy filters are 45.9 MB of E's 46.5. Random words are ruled out of 98.1% of
  blocks. A typo is kept wherever its trigrams all occur in quiet lines:
  `updatted` (`upd` `pda` `dat` `att` `tte` `ted`) is ruled out of no block.
  With quiet 4-grams (E4) every absent needle lacks a quiet 4-gram and a
  noisy 5-gram in every block, so only false positives keep a block: typos are
  ruled out of 88.1%, for 1.5 points more of corpus30's stored bytes and five
  times E's bytes on Spark. On Spark E rules out less than A because 60 of its
  62 blocks hold a noisy path line, and there a block is also kept whenever
  the noisy filter passes every 5-gram of the needle.
- **Lowercasing** changed no count on Spark and saved 4% of A's bytes. On
  corpus30 it shrinks A only by folding base64's letters, and it costs B 91
  points.

## Recommended decision

Build E: quiet lines into a trigram bloom filter at 1%, noisy lines into a
5-gram filter at 1.44 bits a 5-gram with one hash, over the bytes as written.

- It is the only design that rules out absent needles on corpus30 for less
  than a fifth of its stored bytes: 88.5% of blocks, against none today, for
  11.2%. B rules out 94.4% for 63.5%.
- Where payload lines are few it costs about what A costs. On Spark it adds
  1.75% and rules out 95.7% of blocks for an absent needle, against 75.2%
  today and 97.7% for A at 1.68%.
- Its cost follows the payload: the noisy filters are 45.9 MB of corpus30's
  46.5 MB and 83 KB of Spark's 425 KB. At 0.75 they are half that, 5.68% of
  corpus30 in all, and rule out 70.8% there. The bits a noisy 5-gram gets are
  the one setting left to choose.
- Over the bytes as written, because `--contains` is case-sensitive and no
  measured count favoured lowercasing.

**No false negatives.** A block is ruled out only when some n-gram of the
needle is certain to be absent from every line of the block:

- An n-gram is n bytes of the UTF-8 rendered line. N-grams are taken over
  bytes, not characters, so a needle's n-grams are n-grams of every line that
  holds it whatever its characters are, and one may hold part of a multi-byte
  character on either side.
- N-grams never span two lines, and they do span the joins between a
  template's literals and its values. The templated path feeds a line in
  pieces without rendering it; the walk carries the last n - 1 bytes seen
  across pieces, as the byte-pair map carries one, so an empty piece or a
  value shorter than n - 1 bytes needs no special case.
- Every line of the block is fed. A block holding a line that cannot be
  rendered gets an incomplete filter, which rules nothing out, as the byte-pair
  map and the token filter already do.
- `--contains` is case-sensitive. Lowercasing ASCII letters on both sides would
  be sound, because it maps each byte on its own: if the needle's bytes occur
  in the line, the lowercased needle's bytes occur in the lowercased line.
  Unicode lowercasing is not: `str::to_lowercase` maps `Σ` to `ς` at the end of
  a word and to `σ` elsewhere, so the needle `ΑΣ` becomes `ας` while the line
  `ΑΣΒ` becomes `ασβ`, which does not hold it.
- A needle shorter than n bytes has no n-gram and is not tested.
- A bloom filter has no false negatives: an n-gram it reports absent was never
  inserted.

And for the split:

- A line's class depends on that line alone and is decided when the line
  ends: noisy when it holds a run of 64 or more bytes of `[A-Za-z0-9+/=_-]`.
  Every n-gram of a noisy line goes to the noisy filter, the text around its
  payload included, and every n-gram of a quiet line to the quiet filter. The
  templated path carries the length of the open run across pieces, as it
  carries the last bytes.
- A line that holds the needle is quiet or noisy, so the quiet filter holds
  every trigram of the needle or the noisy filter holds every 5-gram of it. A
  block is ruled out only when the quiet filter lacks one of the needle's
  trigrams and the noisy filter lacks one of its 5-grams.
- A block with no noisy line has no noisy filter and is decided by the quiet
  filter alone. A needle shorter than 5 bytes is never ruled out of a block
  that has a noisy line.

**Where it is built.** At seal, in the walk over rendered lines that fills the
byte-pair map and the token set, so no second pass over the block is added. A
line's n-grams are held until the line ends and its class is known. Stored in
a new day-file table keyed by block id, beside `block_bigrams` and
`block_tokens`, rebuilt by `reindex`, and gated on `META_INDEX_VERSION`: a
store whose summaries predate it refuses to prune on it until `logpress
reindex` has filled it. Compaction seals the blocks it writes, so they get the
filter the same way. Block payloads are unchanged.

## Before merging

- Ingest cost, as a ratio against the base binary on Spark and corpus30. The
  walk hashes one n-gram per byte of every line, where the byte-pair map sets
  one bit per byte; sizing a filter from its distinct count needs the set of
  distinct n-grams at seal, as the token filter's `TokenSet` keeps, and on
  corpus30 that set holds 5.85 million noisy 5-grams a block.
- `--contains` against the base binary on every shape the change touches,
  with the same rows returned.
- The no-false-negative rules, tested by exhaustion as
  `every_substring_of_every_line_is_admitted` tests the token filter: every
  substring of lines fed whole and in pieces, with empty values, values
  shorter than n - 1 bytes, multi-byte characters at a join, and runs of 63
  and 64 payload bytes split across pieces.

## Consequences

- Stored bytes grow by 11.2% on corpus30 and 1.75% on Spark.
- An absent needle decodes about 5 of corpus30's 44 blocks instead of 44, and
  about 3 of Spark's 62 instead of 15. At the 4.3 s that 44 blocks cost, that
  is about 0.5 s on corpus30, not OpenObserve's 100 ms.
- A rare value, such as `19.90.216.45` or `SKU-012345`, is ruled out of no
  block: digits, dots and dashes make few n-grams, and every corpus30 block
  holds them all. Values are the token filter's shapes; it covers UUIDs and
  hex runs, and ADR 0012 measured IPv4 addresses and integers at a further
  1.0% of corpus30's stored bytes without building them.
- A typo made of trigrams that occur in quiet lines, such as `updatted`, is
  not ruled out. E4 rules such a typo out of most blocks, for 12.7% on
  corpus30 and 8.81% on Spark.
- A needle shorter than 5 bytes is never ruled out of a block with a noisy
  line, which on corpus30 is every block.
- The filters of a full-window query take about 21 ms to read on corpus30,
  12.5 times its token filters, and 0.24 ms on Spark.
