# 6. The store owns its schema

**Status:** accepted, 2026-09-10
**Affects:** `logpress-store`, `logpress-query`, `logpress-detect`

## Context

The storage engine and the query engine were modules in one binary, so nothing
stopped a reader from writing SQL. Nine statements did. They opened a day file,
knew the name and shape of a table inside it, and aggregated it — `blocks`,
`block_templates`, `block_resources` and `forward_senders`, read from the
summary commands and from the detectors rather than from the store.

The cost of that is not tidiness. A schema with nine readers outside the
module that writes it cannot be changed by reading that module: a column
renamed there compiles everywhere and fails at run time, in whichever of the
nine happened to name it.

## The decision

Every SQL statement lives in `logpress-store`. A reader asks for a value, not
for a table.

The accessors that replaced the nine are `Store::day_summaries`, returning a
`DaySummaries` carrying `blocks`, `block_templates`, `untemplated_rows` and
`block_resources`, plus `active_senders` and `sender_secret_hash` in
`store/forward.rs` for the two credential lookups.

**No `rusqlite` type appears in a signature.** Not a `Connection`, not a
`Statement`, not a `Row`. That is the load-bearing half of the decision: an
accessor that handed back a `Statement` would have moved the SQL and kept the
coupling, because the caller would still be the one stepping it and still the
one that breaks when a column moves. It is also what lets the store change
*how* it answers — the statements are `prepare_cached` now, 20 sites across six
files — without any caller knowing.

`logpress-query` keeps exactly one `rusqlite` dependency of its own, for the
result cache, which is a database this crate creates beside the store and whose
schema it owns end to end. Its manifest says a new `rusqlite` call anywhere
else in that crate is a regression whatever else it does.

## The measurement

This is the only change in the whole refactor that made anything faster, and
the reason is not that SQL was moved. It is what `prepare_cached` did once the
statements were in one place. Interleaved against a binary built from
`6c514e9`, the commit before the refactor began:

| probe | before | after | ratio |
| --- | --- | --- | --- |
| `first-seen` | 0.287 ms | 0.151 ms | 0.525x |
| `facets` | 0.466 ms | 0.349 ms | 0.749x |
| `diff` | 1.977 ms | 1.745 ms | 0.883x |
| `query:INFO` | 25.603 ms | 26.184 ms | 1.023x |

`first-seen` is the largest because it was the worst: it prepared one statement
per candidate template and now prepares none — `prepare_cached` compiles each
once per connection and reuses it, and nothing reopens `meta.db` to re-apply
its pragmas. `query:INFO` is in the table for contrast. It is the row scan,
which this change does not touch, and it did not move.

## A paragraph this replaces

`store/mod.rs` carried a note that the day-stamp conversions had moved to
`logpress_util::time`, and why:

> They were never storage: `query::scan::format_time` needed the inverse and
> had to import this module to get it, and `query::summary` had reached the
> point of writing its own second copy of the day-start conversion under a
> shorter name.

That is history, and a crate's own docs are not where history goes — nor may
they name the two consumers, which this one did twice. It is recorded here
instead, because it is the same decision seen from the other side: a reader
that has to import the storage engine to print a timestamp is the same defect
as a reader that has to know a table's name to count its rows.
