# Compression ideas not yet tried

Research notes, not a plan. Everything here was written against the codec at
`3d25bb2`, after reading `crates/codec/src/{column,block}.rs`, `docs/WIRE.md`,
`sdk/node/src/*` and every file in `bench/results/`.

Ideas are ranked by expected value. Each one states what it is, why it helps
*this* system, an estimated win with the reasoning behind it, implementation
difficulty, and what would make it fail. Because `bench/results/selector.json`
showed that a locally-optimal per-column decision can make the total worse
through the shared block dictionary, **every idea below also states whether it
touches that dictionary.** Ideas that do not touch it cannot cascade.

## How the numbers here were obtained

Two harnesses, both read-only:

* A scratch Rust binary linking `logpress-codec` as a path dependency, sealing
  real blocks with `keep_uncompressed: true` and re-pricing the resulting
  column bytes under alternative packings. Used for the layout experiments.
* A Python harness reading `examples/emit_rows` JSONL, regrouping variables into
  `(block, template, var_index)` columns exactly as `seal()` does, and pricing
  candidate encodings each followed by zstd-7. Used for the encoding
  experiments.

Corpora are the five Loghub-2.0 sets already in `bench/data`, at 262,144-event
blocks. Where a slice was used rather than the full corpus it is stated. Every
per-column composition figure was re-verified against the working tree after
`3d25bb2` (the commit that reprices the dictionary candidate); the layout and
encoding experiments were run before it, and the compositions they assume moved
by less than two points.

**Caveat that applies to every estimate below.** The Python harness selects the
columns whose every value is a canonical integer; the real selector may already
be choosing front coding or a dictionary for some of them. Cross-checking the
harness totals against the codec's own `var:int_for + var:int` bytes agrees
within 2% on Spark and 9% on Thunderbird but is 29% high on HDFS, so the HDFS
figure below is the least trustworthy of the three.

## How to read a figure here

Three kinds of number appear below and they used to be typeset identically,
which made an arithmetic projection look like a reading off a machine. They are
now distinguished, and nothing else in this document should be read as
measured:

* **Plain.** Measured, on the corpus and by the harness the surrounding text
  names. A percentage is post-zstd-7 unless it says otherwise.
* **Cited.** Measured elsewhere and recorded in `bench/results/`. The file is
  linked; the number in the file is the number, and this copy is the one that
  can rot.
* **Marked *est.*** Not measured. An extrapolation — usually a per-column
  result scaled by that column group's share of a corpus — or a judgement. An
  *est.* figure has never been run end to end, and the two places where one was
  later checked against a real build (idea 1's −14%, and idea 3, which
  reversed sign) are the reason the distinction is worth the ink.

## Where the bytes actually are

Per-column stored bytes as a share of the block payload, by `role:encoding`.
This is the map the rest of the document navigates, and it is the **one table
here that is not from the scratch harnesses** — it comes out of the shipped
binary, so run it rather than trusting this copy:

```bash
for c in Spark Thunderbird HDFS OpenStack Hadoop; do
  ./target/release/logpress --data /tmp/lp-$c \
      ingest-file bench/data/lh2_$c/$c/${c}_full.log
  ./target/release/logpress --data /tmp/lp-$c stats --columns --json
done   # read `by_role_vtype`; `pct_of_stored` is the share below
```

Re-run over all five full corpora on 2026-08-31: every figure below came back
identical, to the tenth of a percent. Shares of the *payload* are what this table
is, and the payload has not moved — unlike the ratios on the same corpora, which
have, for reasons that are not the encoder (`docs/BENCHMARKS.md` §0).

| corpus | biggest | 2nd | 3rd | 4th |
|---|---|---|---|---|
| OpenStack | `var:uuid` 55.9% @ **1.00x** | `var:front` 19.5% | `var:dec` 11.0% | `dict` 5.2% |
| Spark | `var:int_delta` 31.8% | `var:front` 21.4% | `var:rle` 16.3% | `var:dict` 9.8% |
| Thunderbird | `var:dict` 49.5% | `var:front` 14.8% | `var:int_delta` 10.9% | `var:rle` 8.6% |
| HDFS | `var:dict` 48.6% | `var:front` 18.9% | `dict` 11.7% | `var:int_delta` 7.8% |
| Hadoop | `var:front` 49.6% | `var:dict` 23.8% | `dict` 14.6% | `var:int_for` 5.9% @ 1.13x |

Every row is the **whole** corpus, not the slices the harness sections below
use. Two facts jump out.

1. **Idea 1 already happened, and this table is what it looks like from the
   other side.** `var:int_for` led Spark at 37.9% when this document was
   written; it is now 0.4%, and `var:int_delta` holds 31.8%. Across the five
   corpora `var:int_for` is down to 0.4-6.0%, at 1.07x on HDFS and 1.91x on
   Thunderbird. The rule that produced the idea survives its own success:
   frame-of-reference output is bit-packed, and bit-packed output is at entropy
   as far as zstd is concerned — HDFS's residual 6.0% still compresses at
   1.07x, which is why idea 1a exists.
2. **`var:uuid` is 55.9% of OpenStack and compresses at exactly 1.00x.** Sixteen
   bytes in, sixteen bytes out. Random identifiers are the one thing in a log
   that no compressor can touch. That is a hard floor for anyone ingesting
   someone else's UUIDs — and it is *not* a floor for us, because we mint ours.

---

# 1. Add delta-of-varints as an integer column candidate

> **BUILT AND MEASURED, 2026-08-19.** Shipped as `VT_INT_DELTA`, format version
> 4. Whole-corpus result across the five Loghub corpora: **-15.6%** of stored
> bytes, 28.35x to 33.57x, for +0.5% encode time. Per corpus: Spark -36.3%,
> Thunderbird -16.5%, HDFS -4.7%, Hadoop -0.4%, OpenStack -0.1%. The estimate
> below of "roughly -14%" was close. Note that the table in this section is
> **integer columns only** -- the -60.5% on Spark is that column group, not the
> corpus. Full numbers in `bench/results/int-delta.json`.
>
> Both ratios are the whole data directory on the day of that run, and the pair
> is kept as it was measured: the "after" side reads 33.33x on 2026-08-31
> (`bench/results/storage.json`) without a byte of the encoding having changed,
> for the reasons `docs/BENCHMARKS.md` §0 gives. The **-15.6%** is the claim
> here, and a before/after taken minutes apart with one method is the only form
> in which it means anything.

**What it is.** One more entry in the `Candidates` set in `column.rs`: store
`v[0]`, then `zigzag varint(v[i] - v[i-1])`. Not delta *of delta* (that is the
timestamp codec), not delta *then bit-packed* (that is the trap below) — delta
followed by the same byte-aligned varint stream the `VT_INT` path already uses.

**Why it helps here.** A large fraction of the integers a log actually contains
are counters read at successive moments by the same line of code: task ids,
TIDs, stage numbers, offsets, byte totals, epoch milliseconds, sequence
numbers. Because groups are template-scoped and rows keep arrival order inside
a group, such a column is *near-monotone within the column*. Frame-of-reference
subtracts a single global minimum and then spends `log2(max-min)` bits on every
row, which for a counter spanning a whole block is 15-20 bits of nearly pure
counting noise. Delta turns the same column into a run of one- and two-byte
varints that are byte-aligned, so zstd can then do its own work on top — which
it cannot do to a bit-packed stream that straddles byte boundaries.

**Estimated win.** Measured on the integer columns of four corpora, each
candidate compressed with zstd-7 as the pipeline does:

| | Spark | Thunderbird | HDFS | Hadoop |
|---|---|---|---|---|
| current (`varint` or `FOR`, whichever is smaller uncompressed) | 1,290,568 | 1,002,614 | 1,507,983 | 156,828 |
| plain `varint` always | +8.3% | −28.7% | −7.1% | −36.5% |
| plain `FOR` always | +9.0% | +0.2% | ±0.0% | ±0.0% |
| **delta + varint** | **−60.5%** | **−48.3%** | **−22.9%** | −25.5% |
| delta-of-delta + varint | −53.0% | −41.4% | −13.3% | −5.0% |
| **existing cost model, delta added to the candidate set** | **−60.7%** | **−53.1%** | **−29.5%** | −1.5% |
| oracle (compress every candidate, keep smallest) | −62.0% | −55.4% | −30.6% | −42.4% |

The row that matters is the second-to-last: on Spark, Thunderbird and HDFS,
**simply adding the candidate captures essentially the whole oracle gain under
the cost model that already ships**, because delta+varint is smaller
*uncompressed* than either existing integer candidate, so the current
smallest-uncompressed rule picks it unaided.

Translating by each corpus's integer-column share of stored bytes (Spark 50.9%,
Thunderbird 27.9%, HDFS 16.0%, Hadoop 6.6%, OpenStack 0.8%) gives, *est.*,
Spark −31%, Thunderbird −15%, HDFS −5%, OpenStack ≈0, Hadoop ≈0. Weighting
the five Loghub corpora by the stored bytes in
[`storage.json`](../bench/results/storage.json) gives roughly **−14% across the
corpus set**, almost all of it from Spark and Thunderbird. That citation named
`real-datasets.json` until 2026-08-31, whose five store sizes were low by up to
393,216 bytes; re-weighting on the corrected ones moves this projection by a
hundredth of a point, because a weighted mean cares about the *ratios* between
the weights and all five drifted in the same direction.

The same transform should be offered for `VT_DEC`, which today writes a plain
`svarint` per row with no frame-of-reference and no delta at all, and is 11.0%
of OpenStack and 7.5% of Spark.

**Difficulty.** Low. One encoder, one decoder arm, one tag, one `consider()`
call. No format-wide change; old blocks keep decoding.

**Dictionary interaction: none.** Integer candidates never call `dict.intern`,
so this decision has no side effect on any other column and cannot produce the
cascade `selector.json` documents.

**What would make it fail.**

* **Hadoop is the counter-example, and it is instructive.** There, delta+varint
  is *larger uncompressed* than frame-of-reference (633,039 vs 533,972 bytes),
  so the existing cost model rejects it — and the corpus only gains 1.5%, even
  though the candidate would have been 25.5% better after zstd. Hadoop's win
  comes from a different direction (plain varints beating FOR by 36.5%), which
  is the bias `selector.json` already found. So: adding the candidate is a
  large win on three corpora and a rounding error on a fourth. It is not
  uniform.
* **Grouping order is load-bearing.** Delta only pays because rows inside a
  template group are in arrival order. Anything that reorders rows within a
  group — sorting by a variable to help the dictionary, say — would destroy it,
  the same way adding `template_id` to ClickHouse's `ORDER BY` destroyed
  SigNoz's DoubleDelta timestamps. That one is now measured and checked in:
  [`signoz-sort-variants.json`](../bench/results/signoz-sort-variants.json).
  The `timestamp` column goes 2,426,161 → 9,677,141 bytes on the synthetic
  corpus (3.99x) and 7,349 → 301,031 bytes on Loghub Hadoop (40.96x), while the
  control that carries `template_id` as a column *without* sorting by it is
  byte-identical to stock. The sort key is the whole cost, and how much it
  costs depends on the corpus.
* **A workload whose integers are genuinely unordered gains nothing.** Status
  codes, quantities, ports and enumerated values are not counters. The
  synthetic generator's integers are drawn uniformly from fixed ranges, so this
  will measure as worthless on `loadgen.rs` and pay on real corpora — the same
  pattern `workload-correlation.json` warns about. **Validate on Loghub, not on
  the generator.**
* Delta needs `i128` intermediates or wrapping arithmetic; two `i64` values at
  opposite extremes overflow the difference. Cheap to get wrong, cheap to test.

## 1a. Do *not* add the bit-packed relatives

Measured on the same columns, so nobody has to run them again:

| candidate | Spark | Thunderbird | HDFS | Hadoop |
|---|---|---|---|---|
| chunked FOR, 128-value miniblocks | −38.4% | −25.4% | −6.1% | +23.0% |
| delta + chunked FOR (Parquet `DELTA_BINARY_PACKED`) | −44.0% | −43.9% | +3.9% | +41.5% |
| patched FOR (90th-percentile width + exceptions) | +6.0% | −2.4% | +0.2% | +0.5% |
| numeric dictionary | +75.3% | +30.5% | +11.1% | −31.7% |

Every one of these is *smaller uncompressed* than delta+varint and *larger
after zstd*. `deltaChunkFOR128` on Spark is 993,855 bytes uncompressed against
delta+varint's 1,367,543 — and 722,135 against 509,318 after zstd. If they were
added to a candidate set that still chooses by uncompressed size, they would
win the comparison and make the database bigger. Measured: choosing among all
of them by uncompressed size gives −52.8% on Spark where delta alone gives
−60.7%.

This is the same failure as trained dictionaries and the same failure as
over-chosen frame-of-reference, in a third costume: **any representation that
is compact because it is bit-packed is compact in a way zstd cannot build
on.** Worth writing down as a rule for the codec.

---

# 2. Structure the identifiers we mint (SDK)

> This is the idea most likely to be waved away on the strength of
> `levers.json`. Read the failure analysis before doing that: the earlier
> experiment measured something different from what is proposed here, and its
> baseline was not random.

**What it is.** The trace id and span id are generated by our SDK. Nothing
requires the 128 bits to be random; W3C `traceparent` requires 16 bytes that
are unique and not all-zero. Lay them out as
`[48-bit unix ms][16-bit per-process random salt][64-bit per-process counter]`
instead of 128 bits from a CSPRNG. Same width on the wire, same propagation
header, same uniqueness — and a column of them is a near-constant prefix plus a
counter.

**Why the earlier "structured ids are irrelevant" result does not settle this.**
The lesson in `levers.json` is right and worth keeping: *once a value is
dictionary-encoded, only its cardinality is priced, not its entropy.* But two
things are true about the run that produced it:

1. `loadgen.rs` defaults are `trace_id_field = false` and `trace_attr = "none"`.
   The `identifier_levers` rows therefore **stored no trace ids at all**.
   `--structured-ids` changed only the 20,000-entry `ids` pool used for
   `orderId`/`customerId`/`sessionId`, and those *are* dictionary-encoded, so
   4.44 → 4.39 B/event is exactly the correct answer for what was measured.
2. The generator's "random" identifier is
   `(req as u128).wrapping_mul(0x9e3779b97f4a7c15)`. `req` increments by one,
   so consecutive ids differ by a **constant**: it is a fixed-stride arithmetic
   sequence whose top bytes change only on carry. Measured, a column of them
   costs 1.175 B/event where a CSPRNG column costs 2.095. The shipped figure of
   1.22 B/event for the marginal cost of trace correlation is within 4% of the
   generator's pseudo-random ids and roughly 40% below what a real SDK's ids
   would cost.

The value being proposed for structuring is not dictionary-encoded. It lives in
`ROLE_TRACEID`/`ROLE_SPANID` as raw fixed-width bytes. There the price *is*
entropy, and the corpus proves it: **OpenStack's `var:uuid` column is 1,545,552
bytes in and 1,545,552 bytes out — ratio exactly 1.00x — and 55.4% of that
corpus.** Sixteen random bytes are sixteen bytes forever.

**Estimated win.** Measured under the shipped layout: first-class field,
run-length encoded, 262,144 events, 8 events per request, so the column holds
one id per request plus run lengths.

| trace id generation | column bytes | B/event | + byte-plane split |
|---|---|---|---|
| CSPRNG 128-bit (`crypto.randomUUID`, W3C default) | 524,307 | 2.000 | 2.000 |
| UUIDv7 shape, RFC 9562 (48-bit ms + 74 random bits) | 359,281 | 1.371 | **1.170** |
| `ms \| salt \| counter` | 37,417 | 0.143 | **0.009** |
| `ms \| salt \| counter`, 16 processes interleaved | 89,762 | 0.342 | 0.262 |
| `ms \| salt \| counter`, 256 processes interleaved | 124,051 | 0.473 | 0.349 |

The table is measured. Everything in this paragraph is not: against a
whole-system figure of roughly 4.3 B/event, moving from a real CSPRNG trace id
to a structured one is worth, *est.*, **1.5-1.9 B/event**, i.e. on the order of
a third of the database, and UUIDv7 alone — which requires no argument about
unguessability, since it is an IETF standard — is worth, *est.*, 0.6-0.8
B/event. Nothing here has been run end to end with trace ids populated.

**Span ids are the larger prize and are not yet paid for.** A span id is 8
bytes per *event*, with no run structure to collapse. A CSPRNG span id costs
**8.000 B/event**; `salt | counter` costs 0.351, or 0.009 with byte-plane
split. If per-event span ids are ever populated, random ones would, *est.*,
roughly triple the database on their own.

**Difficulty.** Low in the SDK (a counter and a salt instead of a CSPRNG call —
also measurably faster on the hot path). Zero in the codec, except for adding
byte-plane split as a candidate for fixed-width columns (idea 7).

**Dictionary interaction: none.** `ROLE_TRACEID` and `ROLE_SPANID` are raw
byte columns and never touch `DictBuilder`.

**What would make it fail.**

* **We do not mint most trace ids in a real deployment.** W3C context
  propagation means a service behind an ingress or a mesh *receives* its trace
  id in a `traceparent` header. Only root traces are ours, so the win scales
  with the fraction of traces the instrumented process originates. In a
  10-service call graph where the edge terminates TLS and starts the trace,
  that fraction is 10%, and the idea is worth a tenth of the table above. This
  is the single biggest threat to it and should be measured against a realistic
  service topology before anyone budgets the saving.
* **Predictability.** A counter in the low 64 bits makes another request's
  trace id guessable by anyone holding one. Trace ids do leak to users — they
  are printed on error pages as support references. The per-process random salt
  limits the leak to "ordering within one process", but if trace ids are ever
  treated as capabilities this is a security regression, not a compression win.
* **Interleaving erodes it.** One block merges many processes. At 256
  interleaved processes the win drops from −93% to −76% versus CSPRNG. Still
  large, but the number to quote is the interleaved one, not 0.143.
* **If the id ends up dictionary-encoded, structure buys nothing.** The
  original lesson still holds wherever it applies: an id that reaches storage
  as an attribute string is priced by cardinality. This idea is only about the
  raw fixed-width columns.
* Clock skew or a backwards NTP step breaks time-ordering within a process,
  which costs ratio but not correctness. A monotonic clock for the ms field
  avoids it.

---

# 3. Freeze block-dictionary membership before encoding any column

> **TESTED 2026-08-19, and the two halves of this idea are in the wrong order.**
> Freezing membership after the existing block-wide pre-intern pass -- the
> cheap form, which removes the cascade and nothing else -- is **net negative**:
> HDFS +39.0%, OpenStack +8.7%, Hadoop +7.6%, Spark -1.9%. Available behind
> `LOGPRESS_FREEZE_DICT=1`, off by default.
>
> The cascade is real but it is cheaper than the alternative. The advisor shows
> why on Hadoop: columns denied the dictionary do not degrade gracefully, they
> fall back to front coding (241 -> 322 columns, 428,814 -> 680,590 bytes) and
> frame-of-reference (94 -> 109 columns, 50,806 -> 132,514 bytes).
>
> The blocker is this section's *own second corollary*, not the freezing.
> `worth_interning` estimates the non-dictionary alternative at `len/2 - 3`,
> which is far too pessimistic, so the pre-intern pass rejects strings that
> individual columns still find much cheaper to reference than to encode
> inline. Membership has to be decided on each column's **actual** best
> non-dictionary cost -- which requires the per-column candidate scan to run
> before membership is chosen -- and only then is freezing safe. Until that
> exists, letting columns intern as they go beats every global filter tested.
> Numbers in `bench/results/frozen-dict-membership.json`.

**What it is.** `selector.json` already names this as the principled fix and
records it as not built. It is worth ranking high because it is the thing
standing between the codec and a measured selector, and because it is worth
3-6% on its own by that file's own numbers.

Concretely, replace the current "columns intern as they go, in encode order"
with a two-phase seal:

1. **Membership phase.** One pass over every value in the block builds
   `count(s)`, and — cheaply, from the same scan — each string's best
   *non-dictionary* cost, which is already computable per column. Choose the
   membership set `M` by fixed point: start with `M` = everything that passes a
   generous filter, derive `id_width = uvarint_len(|M|)`, decide per column
   whether the dictionary beats its best non-dictionary candidate at that
   width, drop from `M` anything no chosen column references, recompute
   `id_width`, repeat. It converges in two or three rounds because `id_width`
   only takes a handful of values.
2. **Encode phase.** `M` is frozen. Every column is encoded against a
   dictionary that no longer changes underneath it.

**Why it helps here.** Today the dictionary is a shared mutable resource and
the encode order is the tie-breaker: the first column to choose it interns
strings that later columns then see as free, and they cascade into references
even when front coding was serving them better. That is precisely the effect
`selector.json` measured on OpenStack — paths and timestamps losing their front
coding — and it is why real per-column measurement made the total *worse* while
being locally optimal everywhere. Freezing membership removes the coupling, so
the ordering artefact disappears.

**The corollary is the actual prize.** With `M` frozen, the dictionary
candidate is side-effect free, and *every* candidate becomes independent.
Measured selection — `LOGPRESS_MEASURE_ABOVE`, already implemented — then does
what it was expected to do the first time. `selector.json` puts the upside on
columns above 1 KiB at 0.41% (OpenStack), 3.18% (Hadoop) and 6.36% (HDFS). That
is the money this idea unlocks; the reordering fix itself is the enabler.

A second corollary: `worth_interning` currently estimates the inline
alternative as `len/2 - 3`, "what the typed encoders achieve on the identifiers
this matters for". A global pass knows the *actual* best non-dictionary cost of
each column, so the estimate can be replaced by the number.

**Estimated win.** *est.* 3-6% on Hadoop and HDFS, *est.* ~0.4% on OpenStack,
via the measured selector it unblocks. Plus whatever removing the order artefact
is worth by itself, which is unmeasured and could be either sign on a given
corpus. Read those beside the banner above: the cheap form of this idea was
built and came out **net negative** on three corpora of five, so this is the one
place in the document where an *est.* figure has already been contradicted by a
real build.

**Difficulty.** Medium-high. It is a restructuring of `seal()`, it costs one
extra full pass over the block's values plus a `HashMap<&str, (u32, usize)>`
sized to the block's distinct strings, and it changes the semantics of
`DictBuilder` (no longer append-on-demand). It does not change the block
format: the encoded dictionary and the reference streams are unchanged.

**Dictionary interaction: this idea *is* the dictionary interaction.** Note in
particular that the global, database-wide dictionary must participate in the
membership decision — a string already in `GlobalDict` is nearly free to
reference, so it should be in `M` unconditionally.

**What would make it fail.**

* The fixed point may not converge on adversarial data. Cap the iterations and
  keep the best set seen; the cost of stopping early is a slightly wrong
  `id_width`, not incorrectness.
* Memory. A block is 262,144 events; a map over distinct strings with counts is
  fine, but holding *per-column best-non-dict cost* for every column of a
  Thunderbird-shaped block (5,128 columns) needs care.
* The measured selector it unblocks still costs compression CPU. If it is
  applied to every column, seal time roughly triples on the largest columns.
  Applying it only above the 1 KiB threshold `selector.json` recommends keeps
  it to a few dozen columns per block.
* It is still possible that the honest answer stays data-dependent, as that
  file concludes. Freezing membership removes one confound; it does not
  guarantee a single global setting is right for both OpenStack and Hadoop.

---

# 4. Pack the tail of small columns into shared zstd frames

**What it is.** Every column is its own `zstd::bulk::compress` call today, and
columns under 64 bytes are stored raw. A corpus with many templates has
thousands of columns per block, most of them small, each paying a zstd frame
header and — much worse — starting from an empty match history when the column
next to it is nearly identical. Concatenate the small ones into one frame per
block and record each column's offset in the directory.

**Why it helps here.** Column count is a function of template count, and it is
enormous at the top of the range: Thunderbird's 11,800 templates produce
**328,172 columns across 64 blocks**, i.e. about 5,128 per block. Their
individual contents are highly repetitive across columns — the same handful of
hostnames, the same severity strings, the same short numeric runs — and
per-column framing throws that redundancy away.

**Estimated win.** Measured by re-compressing the real column bytes:

| corpus | pack < 1 KiB | pack < 4 KiB | pack < 16 KiB | all columns, one frame |
|---|---|---|---|---|
| Thunderbird | −8.66% | −11.21% | **−13.84%** | −23.0% |
| Hadoop | −3.72% | −5.53% | **−12.56%** | −14.7% |
| Spark | −1.35% | −2.71% | −5.36% | −17.4% |
| OpenStack | −0.60% | −1.25% | −3.06% | −3.2% |
| HDFS | −0.05% | −0.14% | −0.52% | −6.7% |

(percentages of total block payload). The `< 16 KiB` column is the honest
target: it captures most of the win while keeping every large column
individually addressable.

Separately, the block header and column directory are stored **uncompressed**
today. That is 0.08% of payload on HDFS and 4.76% on Thunderbird — `stats
--columns --json` reports it as `header_bytes` over `payload_bytes` — and
zstd-ing it would save, *est.*, 0.02% and **3.20%** respectively. Same
underlying cause — many templates — and it is a five-line change.

**Difficulty.** Medium. The directory grows a "pack id + offset" per packed
column, `decompress_column` gains a path that decompresses a pack once and
slices it, and the reader needs a small per-block pack cache. The format
version bumps.

**Dictionary interaction: none.** This is purely a framing change downstream of
encoding; which representation each column chose is unaffected.

**What would make it fail.**

* **It is worth almost nothing on the workload the SDK produces.** Seven call
  sites means tens of columns per block, all large. This is an idea for
  ingesting other people's logs, where template counts run to five figures. If
  the SDK path is the product and the mined path is the compatibility story,
  this is a compatibility-story optimisation.
* Reading one packed column now costs decompressing its whole pack. Packs are
  bounded by construction (all members under the threshold), so the bound is a
  few hundred KiB, but a point query that touches one small column in each of
  many blocks pays it repeatedly.
* Chunking policy matters and is easy to get wrong: pack members should be
  ordered so similar columns are adjacent (same role, then same vtype), or the
  shared history is diluted. The measured numbers above concatenate in column
  order, so a similarity-ordered pack should do slightly better, not worse.
* An alternative that keeps per-column addressing is `ZSTD_refPrefix`: compress
  each column with the previous one as a prefix. That preserves independent
  framing at the cost of a sequential decode dependency within the pack. Not
  measured.

---

# 5. Declare a unit and a precision per parameter (SDK)

**What it is.** `TEMPLATE_REG` already carries `param_names` because the
developer wrote them. Extend it with an optional per-parameter descriptor:
declared type, unit, and **significant decimal places**. The agent then stores
a `{durationMs}` at the declared precision instead of at whatever
`f64::to_string()` produced.

**Why it helps here.** `value_to_text` renders a `Double` with
`d.to_string()`, which is Rust's shortest-round-trip form: `0.1 + 0.2` becomes
`"0.30000000000000004"`. `canon_decimal` then rejects anything with an exponent
or a scale above 9, so those land in the generic string path at full width. The
mantissa of a computed float is essentially random, and no representation
saves you from it — only discarding the digits nobody reads does.

Measured on 262,144 log-normal durations, each candidate followed by zstd-7:

| representation | bytes |
|---|---|
| as text, current path (front / dict / raw) | 1,708,675 |
| as 8 raw IEEE-754 bytes | 1,976,923 |
| 8 bytes, byte-plane split | 1,788,973 |
| Gorilla XOR | 2,078,885 |
| **rounded to 3 dp, as text** | **392,370** |
| rounded to 3 dp, as a scaled integer | 401,267 |

Every clever *representation* is worse than the text we already store. Rounding
is **−77%**. Precision is the lever; encoding is not. The SDK is the only place
in the system that knows a duration in milliseconds does not need seventeen
significant digits, because it is the only place that sees the developer's own
name for the value.

**Difficulty.** Low-medium. A backward-compatible field in `TEMPLATE_REG`
(the protocol is already versioned), a column in `templates`, and a rounding
step in `value_to_text`. The declared precision must be persisted with the
template so a decode is honest about what it is returning.

**Dictionary interaction: indirect but real.** Rounding collapses distinct
values, which *raises* the chance that a float column becomes a dictionary
column and therefore interns strings other columns then see as free. Under the
current encode-order-dependent dictionary this can cascade; under idea 3 it
cannot. Worth measuring after idea 3, not before.

**What would make it fail.**

* **It is lossy, and a logging system that quietly changes the numbers you
  logged is a bug, not a feature.** This has to be opt-in per parameter, and
  the stored template has to say what was done, or debugging a floating-point
  problem with these logs becomes impossible.
* Inferring precision from the parameter *name* (`durationMs` → 3 dp) is a
  heuristic and will be wrong: `{priceUsd}`, `{ratio}`, `{errorBudgetRemaining}`
  all want different answers, and `{userIdBytes}` wants none of it.
* **The share of the workload it addresses is unknown and may be small.**
  `var:dec` is 11.0% of OpenStack and 7.5% of Spark, but those are decimals in
  mined text; in SDK traffic, integers dominate and doubles are occasional.
  Worth a quick census of real argument types before building anything.

---

# 6. Remember, per call site, which encoding actually won (SDK-enabled)

**What it is.** After sealing a block, the agent knows which representation won
for every `(template_id, param_index)`. Persist that. On the next block, use it
to order the candidate list and to shortlist which two or three candidates get
really compressed.

**Why it helps here.** This is not a compression idea; it is what makes the
measured selector of idea 3 affordable. Compressing every candidate triples
seal-time zstd work. Compressing the two the previous block chose, plus one
challenger, costs about 20% more than today. And the prior is unusually strong
in this system because a call site is a line of source code: the argument
distribution at `payments.ts:184` does not change between blocks the way an
arbitrary column's might.

**Why it is SDK-enabled.** The prior is only meaningful if the identity is
stable. An authored template keeps its id for the life of the database. A mined
template does not: OpenStack went from 5,345 templates to 88 on a single regex
fix (`real-datasets.json`; it reads 74 today, for later reasons that have nothing
to do with that fix, which is why the pair is quoted as it was measured rather
than half-updated), and every per-template statistic gathered before
that fix would have been attached to identities that no longer existed. Owning
the SDK is what makes "remember what worked for this call site" a sound
statement rather than a fragile one.

**Estimated win.** Zero bytes directly. It converts idea 3's *est.* 3-6% from
"costs 3x seal CPU" to, *est.*, "costs ~1.2x seal CPU", which is the difference
between shipping it and leaving it behind an env var. Neither CPU figure has
been run; both are counts of how many candidates get compressed.

**Difficulty.** Low. A table keyed by `(template_id, param_index)` in
`meta.db`, written at seal, read at the next seal.

**Dictionary interaction: none directly** — but note that the remembered choice
for a column that chose `dict` is only reproducible if membership is decided the
same way, which is another reason it should follow idea 3 rather than precede
it.

**What would make it fail.** A workload whose argument distribution genuinely
shifts (a deploy changes what a call site logs, traffic moves between tenants)
makes the prior stale; the challenger slot is what stops that becoming
permanent. And a cold start has no prior at all, so the first block after a
restart pays full price — irrelevant at 262,144 events per block.

---

# 7. Preserve the wire's type into the column — for the reasons that survive measurement

**What it is.** The SDK sends a tagged value (`int`, `double`, `bool`,
`string`, `bytes`, `null`). `ingest.rs` renders all of it to `String` via
`value_to_text`, and `column.rs` then re-derives the type by running seven
canonicalisers over the text. Keep the declared type instead, with an Arrow- or
Parquet-style validity bitmap for nulls (`TAG_NULL` currently becomes
`AttrValue::Str("")`, which is indistinguishable from a genuine empty string).

**The honest measurement first, because it is not what I expected.** Typed
integer encoding versus the text path, 262,144 rows each:

| column shape | typed | as text | text is |
|---|---|---|---|
| response size, log-normal | 568,947 | 767,478 | +35% worse |
| 64-bit random id | 2,064,392 | 2,511,711 | +22% worse |
| epoch millis with ±1s jitter | 687,422 | 595,790 | **13% better** |
| monotone byte counter | 1,300,399 | 1,131,106 | **13% better** |

And the "null cliff" I went looking for is not a cliff: injecting 1, 10 or
1,000 nulls into a log-normal integer column moved it from 247,049 bytes to
241,084 / 241,094 / 241,554 — the string path was consistently *smaller*.
Decimal text of small integers is exactly the kind of byte-aligned redundancy
zstd is built for.

**So the case for typing is not a byte count.** It is:

* **CPU.** Seven canonicalisers over every value of every column, on the ingest
  path, to recover information the SDK already had and threw away.
* **Stability.** A declared type means the column's representation does not
  flip between blocks because one row happened to be null, which is what makes
  idea 6's prior worth having.
* **Correctness at the edges.** A null and an empty string are currently the
  same value. A JS integer above 2^53 arrives as a string. A double that
  `to_string()`s into exponent form is silently outside `canon_decimal`.

**Estimated win.** Bytes: roughly zero, possibly slightly negative, and it
would be dishonest to claim otherwise. Ingest CPU: worth measuring, plausibly
several percent of the encode path. Its real value is as a prerequisite for
ideas 5 and 6.

**Difficulty.** Medium. Column tags exist for attributes (`VT_ATTR_*`) but the
variable path is string-only end to end, and the validity bitmap is a new
per-column stream.

**Dictionary interaction: reduces it.** A typed integer column never interns,
where today an integer column with one stray null becomes a string column that
might.

**What would make it fail.** It is a large change to the variable path for a
benefit that is mostly not measured in bytes. If ingest CPU is not currently a
constraint, this is refactoring with a compression story attached, and it
should be honest about that.

---

# 8. Recency-code the dictionary reference streams

**What it is.** A dictionary-encoded column stores `uvarint(id)` per row, where
the id is an index into the block dictionary. Replace it with the value's
*recency rank* — move-to-front, or a bounded most-recently-used list with an
escape to the raw id. A value seen a moment ago costs one byte; a value not
seen costs its id plus an escape.

**Why it helps here.** `var:dict` is 48.6% of HDFS, 49.5% of Thunderbird and
23.8% of Hadoop, and it compresses at only 1.4-2.7x, because the reference
stream is a permutation of ids drawn from a large space. The values are not
uniformly distributed in *time*, though: a block id in HDFS is written, then
replicated, then closed, all within a short window. Recency captures temporal
locality that the id itself has thrown away — the ids are assigned in sorted
order by `preintern_repeats`, which is deterministic but destroys exactly this
structure.

**Estimated win.** Measured on Hadoop, restricted to the columns the selector
would genuinely dictionary-encode (columns where run-length already wins were
excluded, so the gain is not double-counted with `VT_RLE`):

| | bytes |
|---|---|
| current (`uvarint(id)`, lexicographic ids) | 44,867 |
| bounded 256-entry MRU with escape | 38,869 (−13.4%) |
| full move-to-front | 35,294 (**−21.3%**) |

A cruder pass over HDFS's reference streams, without the run-length exclusion,
gave −23.7%. Taking Hadoop's −20% against its 23.8% `var:dict` share is,
*est.*, **−5% of that corpus**; HDFS's share is twice as large, so the ceiling
there is higher but the measurement is weaker.

**Difficulty.** Medium. Encoding needs an order-statistics structure to find
and move a rank in `O(log D)`; a naive list is `O(n·D)` and unusable at
D ≈ 50,000. The bounded-MRU variant is `O(1)` amortised with a hash map and
captures about two-thirds of the win, which is probably the right first cut.

**Dictionary interaction: significant, and this idea must not ship before idea
3.** Making the dictionary candidate cheaper makes it win more columns, which
under today's encode-order-dependent membership means it interns more strings,
which makes it win still more columns — the exact cascade `selector.json`
measured. With membership frozen the effect is bounded and measurable.

**What would make it fail.**

* If the rank stream is then bit-packed to "save" the high bits, it will lose
  after zstd, like every other bit-packed representation in this document.
  Keep it byte-aligned varints.
* It defeats random access within a column: rank `i` cannot be resolved without
  replaying ranks `0..i`. The codec already decodes whole columns, so this
  costs nothing today, but it forecloses a future per-row seek.
* Columns whose values recur *consecutively* are already served by `VT_RLE`,
  and columns whose values are near-unique gain nothing because every reference
  is an escape. The win lives in the middle band — values that repeat a handful
  of times, near each other — which is exactly HDFS block ids and not much else
  in the SDK workload.

---

# 9. Byte-plane split as a candidate for fixed-width columns

**What it is.** For a column of fixed-width values (`VT_UUID` 16 bytes,
`ROLE_TRACEID` 16, `ROLE_SPANID` 8, `VT_IPV4` 4, `VT_ATTR_DOUBLE` 8), transpose
so that all first bytes are contiguous, then all second bytes, and so on. This
is Parquet's `BYTE_STREAM_SPLIT`.

**Why it helps here.** Fixed-width columns interleave bytes of wildly different
entropy. In a UUIDv7 the first six bytes are a millisecond timestamp that barely
changes and the last nine are random; interleaved, zstd sees a uniform mush and
compresses nothing, but split into planes the timestamp planes become long runs.
It is the natural partner to idea 2: it is what turns "structured trace id" from
a 4x win into a 20x one.

**Estimated win.** Measured:

| column | plain | byte-split |
|---|---|---|
| UUIDv4 (random) | 16.00 B/row | 16.00 B/row (no change) |
| UUIDv7 (48-bit ms + 74 random bits) | 11.01 B/row | **9.36 B/row (−15%)** |
| `ms \| salt \| counter` trace id | 0.143 B/event | **0.009 B/event** |
| CSPRNG span id | 8.000 B/event | 8.000 B/event (no change) |

It never makes random data worse and never makes it better; it pays exactly in
proportion to how structured the identifier is. On today's OpenStack-style
random UUIDs it is worth nothing.

**Difficulty.** Low. One tag, one transpose, one inverse.

**Dictionary interaction: none.**

**What would make it fail.** The important implementation note: **the split
form is byte-for-byte the same size as the unsplit form before compression, so
the current smallest-uncompressed cost model can never choose it.** It has to
be decided by actually compressing both. That is safe to do here precisely
because neither candidate touches the dictionary — which is the general rule
this document keeps arriving at: *measure among the side-effect-free
candidates, estimate only where a side effect exists.*

---

# 10. Age-tiered recompression, and what cross-block redundancy is actually worth

**What it is.** Blocks are written once and read rarely, and the read rate
falls off a cliff with age. A background job that re-seals day files older than
N days at a higher level, with a larger window, trades cold-query latency for
storage.

**Estimated win, and the honest ceiling.** Two components:

* zstd 7 → 19 is measured at −6.2% for roughly 2x compression CPU
  (`storage-sdk-path.json`). Paid once, offline, on data nobody is querying,
  that trade is obviously worth taking.
* **Cross-block prefix chaining**, which is the idea trained dictionaries were
  reaching for. Compress each column using the *previous block's version of the
  same column* as a zstd prefix. There is no dictionary to store — the prefix is
  data the database already holds — so it has none of the "the dictionary costs
  more than it saves" failure that killed `compression-improvements.json`'s
  experiment. I measured it against the real column bytes:

| corpus | per-column zstd-7 | with previous block as prefix | columns improved |
|---|---|---|---|
| HDFS | 43,984,358 | 42,686,637 (**−2.95%**) | 294 of 3,080 |
| Thunderbird | 17,129,588 | 16,955,629 (−1.02%) | 1,246 of 112,056 |
| Spark | 1,780,445 | 1,765,398 (−0.85%) | 72 of 2,037 |

  The denominators are the **harness slices**, not the corpora: 112,056 columns
  is the 4.35M-line Thunderbird slice, against 328,172 for the whole corpus. Do
  not read them beside the table at the top of this document.

  So: real, always positive, and small. −1% to −3% in exchange for a decode
  dependency between blocks is a bad trade on the hot path and a defensible one
  on a cold tier where you are already re-reading the predecessor.

**Difficulty.** Medium. A re-seal job, a chain-length bound, and a rule that
chains never cross a day file — otherwise retention deleting
`logs-20260818.db` makes the next day's first block undecodable.

**Dictionary interaction: none for prefixing.** A re-seal that also re-runs
selection *would* re-enter all of idea 3's territory, so a cold-tier re-seal
should either keep the existing encodings and only change the compressor, or
wait for frozen membership.

**What would make it fail.** Retention semantics, as above. Restore complexity:
a chain of eight blocks means eight decompressions to read the last one. And
the −6.2% from level 19 is measured on the SDK workload; on corpora whose
biggest columns are already at entropy (`var:uuid` at 1.00x, `var:int_for` at
1.0-1.2x) a higher level has nothing to work with, so expect less.

---

# 11. FSST for the dictionary body and the raw string columns

**What it is.** FSST — Boncz, Neumann and Leis, *"FSST: Fast Random Access
String Compression"*, PVLDB 13(12), 2020 — builds a table of up to 255 symbols
of 1-8 bytes from a sample of the column and replaces each string with symbol
codes. Reported 2-3x on short-string columns, and it composes with block
compression rather than competing with it.

**Why it is worth naming here specifically.** It is the thing people reach for
after trained zstd dictionaries fail, and it fails differently. The symbol
table is **at most about 2 KiB** and is stored with the block it describes.
`compression-improvements.json` killed trained dictionaries because seven of
them occupied 445,350 bytes to save 87,000 — the storage cost of the model
dominated. An FSST table is two orders of magnitude smaller than that, so the
same arithmetic does not apply.

The candidate targets are `dict` (the block dictionary body: 19.2% of HDFS,
14.2% of Hadoop, 5.2% of OpenStack) and `var:raw`.

**Estimated win: unknown, and possibly zero.** I did not measure it and would
not quote a number. The reason for scepticism is specific: the published
comparisons are against uncompressed or LZ4'd strings, whereas our dictionary
body is *already* front-coded and *then* zstd-7'd, reaching 2.3-4.7x. FSST and
zstd exploit overlapping redundancy, and there is no reason to assume the
product of the two ratios. The honest expectation is "somewhere between nothing
and 20% of the `dict` role", i.e. between 0% and 4% of HDFS.

**The stronger reason to want it is not compression.** FSST gives *random
access to an individual string without decompressing anything else*. The block
dictionary is currently an all-or-nothing zstd frame, so resolving one
reference costs decompressing the whole dictionary. If point queries on large
blocks ever matter, that is the fix, and the compression is a side effect.

**Difficulty.** Medium-high — it is a real algorithm, not a transform, and the
reference implementation is C++.

**Dictionary interaction: it changes the price of dictionary membership**, so,
like idea 8, it belongs after idea 3.

---

# Adjacent fields: what is worth stealing and what is already here

**Columnar formats.** Parquet's `BYTE_STREAM_SPLIT` is idea 9.
`DELTA_BINARY_PACKED` is measured in 1a and loses after zstd — Parquet uses it
because Parquet pages are often *not* block-compressed, which is exactly the
condition under which bit packing pays. Parquet's column-chunk / page grouping
and ORC's stream layout within a stripe are idea 4; ORC's practice of ordering
streams so similar ones are adjacent is the refinement noted there. Arrow's
validity bitmaps are idea 7. Nothing else in those formats looks like a win we
do not already have: dictionary encoding with an automatic fallback, per-chunk
statistics and bloom filters are all present.

**Time-series stores.** Gorilla's delta-of-delta (Pelosi et al., VLDB 2015) is
already the timestamp codec, and `levers.json` confirms it survives template
grouping because `TS` stays a per-event stream. Gorilla's *XOR* stage is
measured above at 2,078,885 bytes against 1,708,675 for the text we already
store: it is a codec for a slowly varying gauge sampled at a fixed interval, and
a log argument is not that. Simple-8b (Anh & Moffat, 2010) is another
bit-packing family and should be expected to lose for the same reason as the
rest. The one genuinely transferable practice is **InfluxDB's TSM encoder
selection — try each encoder, keep the smallest output** — which is idea 3's
measured selector. It is worth noticing *why* it works there and bit us here:
every TSM encoder is a pure function of its column, and none of them mutate a
resource shared with the next column.

**CLP** (Rodrigues et al., OSDI 2021). The parts logpress already has: the
logtype/variable split, per-variable columns, and a two-level global/local
variable dictionary. The parts it does not: (a) CLP's encoded float
representation, which packs a decimal's digits, sign and decimal-point position
into one 64-bit value that round-trips exactly — a cheaper answer than idea 5
for the subset of floats that are short decimals, and lossless, so worth
considering as a `VT_DEC` variant; (b) searching the encoded form directly, so a
wildcard query never decompresses a block it will not match — a query-side idea
that would pair with idea 11; (c) CLP-S's schema tree for semi-structured
records, which is a different shape of problem from ours.

**Zstandard internals.** `ZSTD_refPrefix` is idea 10. Long-distance matching
with a window spanning a whole packed region is the thing that would make idea
4's "all columns in one frame" number (−17% to −23%) reachable rather than
theoretical. There is nothing to gain from hand-rolling an entropy coder over
the reference streams — zstd's FSE stage already does that, and it is why the
bit-packed candidates lose: they perform the entropy step badly and then hide
the redundancy from the stage that would have done it well.

**Succinct structures.** FSST is idea 11. A wavelet tree or FM-index over the
block dictionary would allow substring search without decompressing it; a LOUDS
or XBW trie would allow prefix search. Both are query-side wins with a
compression side effect, and both are large builds.

**Learned compression.** LeCo (Liu et al., SIGMOD 2024) fits a piecewise-linear
model per segment and stores residuals. Delta encoding is the degenerate
first-order case of exactly this, and it already captures −48% to −61% (idea 1);
the incremental gain from a real slope estimate is small, and LeCo stores its
residuals bit-packed, which this document has now measured losing to zstd four
separate ways. Low expected value here.

# Cross-event, cross-block and cross-column redundancy

* **Cross-block** is idea 10, measured at −1% to −3%.
* **Cross-column within a template group** is real and unexploited: `method`,
  `path` and `status` in one template are strongly dependent, and each is
  compressed in its own zstd frame with no knowledge of the others. Idea 4's
  packing captures some of this incidentally for small columns; ordering pack
  members by role and then vtype should capture more. A conditional encoding
  (column B's dictionary chosen per value of column A) is the textbook answer
  and is almost certainly not worth the complexity at these column sizes.
* **Cross-event** is largely already taken: `REPEAT`, `VT_RLE`, contexts, and
  the template rank table. The obvious remaining generalisation — elide an event
  identical to the previous event *from the same call site* rather than the
  immediately preceding one — measures at close to nothing (see below).

---

# Measured and rejected, so nobody spends a day on them

Everything in this section was run against real corpora during this review.

1. **Frequency-ranked dictionary ids.** Listed as a promising untested
   optimisation in `workload-correlation.json`. Ranking by frequency shrinks the
   reference streams (HDFS 1,185,613 → 1,129,469) but inflates the dictionary
   body, which loses its front coding (359,625 → 388,025). Net on HDFS: −1.8%.
   Net on Hadoop: **+21%** — clearly worse. Not worth doing.
2. **Delta-coding the dictionary reference stream.** Neutral to negative under
   the ids the codec actually assigns: HDFS 1,185,613 → 1,203,216, Hadoop
   26,687 → 26,026. (An earlier version of this experiment showed −33%, but only
   because it simulated *dense per-column first-seen ids* rather than the shared
   lexicographically-ordered block dictionary. Worth recording as a trap: any
   reference-stream experiment must model `preintern_repeats`' sort, or it
   measures a codec that does not exist.)
3. **First-occurrence-order dictionary ids** (to give delta and recency coding
   temporal locality). Total cost, body plus references: HDFS 1,545,238 →
   1,617,037, Hadoop 59,502 → 81,935. The body loses more to lost front coding
   than the references gain. Idea 8 gets the locality win without touching id
   assignment, which is why it is framed that way.
4. **Sorting the dictionary body before front-coding it.** Already effectively
   done: `preintern_repeats` sorts the pre-interned set before interning it.
5. **Per-call-site repeat elision.** Fraction of events identical to their
   immediate predecessor versus identical to the previous event from the same
   template: Spark 3.60% → 5.01%, Hadoop 0.07% → 0.20%, HDFS 0.06% → 0.06%,
   Thunderbird 7.80% → 7.80%. Not worth a stream.
6. **Gorilla XOR, patched FOR, chunked FOR, delta-chunked FOR, numeric
   dictionaries.** Tables in ideas 1a and 5.
7. **Reordering rows within a template group** (for example sorting by a
   variable so the dictionary or front coding does better). Do not: it would
   destroy idea 1's delta encoding, and it is the same mistake as adding
   `template_id` to ClickHouse's `ORDER BY`, which made SigNoz's timestamp
   columns 4x larger on the synthetic corpus and 41x larger on Loghub Hadoop
   ([`signoz-sort-variants.json`](../bench/results/signoz-sort-variants.json);
   2,426,161 → 9,677,141 and 7,349 → 301,031 bytes).

---

# If only three things get built

Two of the original three have since been run, so this list is kept with what
happened to them rather than rewritten to look prescient.

1. ~~**Idea 1** — delta as an integer candidate.~~ **BUILT**, 2026-08-19, as
   `VT_INT_DELTA`. The *est.* −14% came out at −15.57% across the Loghub set
   ([`int-delta.json`](../bench/results/int-delta.json)), and the composition
   table at the top of this document is now what that looks like from the other
   side.
2. ~~**Idea 3** — freeze dictionary membership.~~ **TESTED and net negative**
   in its cheap form; see the banner on that section. It is still the blocker in
   front of the measured selector, but the order of its two halves was wrong and
   the *est.* 3-6% does not survive as written.
3. **Idea 2** — structured trace and span ids in the SDK, with idea 9 alongside
   it. Cheap to build, large in the columns it touches, and the only idea here
   that a system ingesting other people's UUIDs cannot copy. Budget it against
   the fraction of traces the SDK actually originates, not against 100%. This is
   the one of the three still unbuilt, and every figure under it is *est.*

# Reproducing the measurements

**The composition table at the top is the exception and needs no harness at
all** — `logpress stats --columns --json` prints `by_role_vtype`, spelled the
way this document spells it, and the command is beside the table. Prefer running
it to reading the copy here.

The rest of the harnesses live outside the repo (they were scratch). Rebuilding
them needs:

* A binary linking `logpress-codec` as a path dependency, sealing blocks with
  `BlockConfig { keep_uncompressed: true, .. }` and re-pricing
  `SealedBlock::uncompressed` under alternative packings. That is how ideas 4,
  9 and 10 were measured; `SealedBlock::header_bytes` gives the header/directory
  figure.
* `cargo run --release -p logpress-codec --example emit_rows -- <log> rows.jsonl
  tpl.jsonl <service>`, then regrouping `vars` into
  `(block_index, template_id, var_index)` columns and pricing candidates with
  zstd-7. That is how ideas 1, 5 and 8 were measured. The block index must be
  `record_number / 262144` and the order within a column must be arrival order,
  or the delta results will not reproduce.

Every percentage in this document is post-zstd-7, because pre-compression size
has now mispredicted the outcome in four separate experiments.
