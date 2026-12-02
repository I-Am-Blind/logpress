# 10. Packed string columns, and a substring search that did not pay

**Status:** accepted, 2026-09-23
**Affects:** `logpress-codec`

## Context

Decoding a string column produces one value per row. The obvious shape is
`Vec<String>`, and it is what this started as.

## The decision

Values are decoded into one shared buffer with an end-offset table, not into a
`Vec<String>`.

A `Vec<String>` is a heap allocation per row per column, and it leaves the
values scattered across the heap for the predicate to chase pointers into.

## The measurement

Packing removed **3.7 M allocations** on the measured query and cut peak RSS
**24.6%, from 441 MB to 333 MB**.

It moved the decode phase not at all. That is the part worth recording: the
cost was never allocation, it is the work of rendering each value. Anyone
looking at this code for time rather than for memory should look at the
renderer.

## The negative result, which is the more useful half

`crates/codec/src/block/probe.rs` keeps one reused `memchr::memmem::Finder`
for the fixed needle, built above the walk. The claim it was written against
was that a reused `Finder` beats `str::contains` by **4.5x** on one large
packed buffer — 29.6 ms against 6.5 ms on 331 MB.

That does not reproduce in the walk. Two release binaries differing only in
whether the packed-buffer search goes through the finder or through
`str::contains`, `probe_ms` on `bench/data/q0-store`, minimum of five
interleaved runs:

```
  needle           str::contains   this finder
  ZZQXJ                   822 ms        815 ms
  zzzz-not-here           790 ms        794 ms
  qqqqqq                  889 ms        892 ms
  e250822d-1417           798 ms        795 ms
```

Noise, in both directions. The arithmetic is what makes it useful: if that one
search really is 4.5x faster and the total does not move, then searching the
packed buffer was never more than about 1% of the walk. The time goes to
rendering the column, and no substring algorithm touches that.

The whole of the measured win on that path — 1363 ms to 822 — came from
`contains_bytes` instead.

The `Finder` stays because it is built once per column and costs nothing to
keep, **not because it pays**. A microbenchmark showing it 4.5x faster in
isolation is not a reason to rewrite anything around it.
