# 8. jemalloc, and the decay settings that are the actual reason

**Status:** accepted, 2026-09-23
**Affects:** `logpress-agent`

## Context

A logpress agent is usually a sidecar: the process sharing a memory limit with
the application it is there to observe. What a container limit and an OOM
killer see is resident memory, and the system allocator frees pages without
returning them, so what they see is the high-water mark of a burst rather than
what the agent is using.

## The measurement

Measured on the ingest path, same workload, same build except the allocator:

| allocator | peak RSS | throughput |
| --- | --- | --- |
| system | 510.7 MiB | 591,513 events/sec |
| jemalloc, untuned | 673 MiB | — |
| jemalloc, `dirty_decay_ms:0 muzzy_decay_ms:0` | 145.6 MiB | 583,657 events/sec |

Real memory in use throughout was about 130 MiB.

Three things follow, and the middle one is the reason this ADR exists:

1. Tuned jemalloc is 3.5x less resident memory for a 1.3% throughput
   difference, which is inside run-to-run noise.
2. **Untuned jemalloc is worse than the system allocator.** The decay settings
   do the work, not the allocator. Swapping the allocator in without them makes
   the number this was adopted for worse by a third.
3. The binary grows 359,776 bytes.

`mimalloc` was evaluated first and rejected: it made peak memory worse.

## Decision

`tikv-jemallocator` as the global allocator on unix, with
`dirty_decay_ms:0,muzzy_decay_ms:0` in `_rjem_malloc_conf`.

Deliberately **without** `unprefixed_malloc_on_supported_platforms`. That
feature unprefixes jemalloc's symbols on Linux and not on macOS, so the
configuration symbol would need a different name per platform. Staying prefixed
everywhere means `_rjem_malloc_conf` is correct on every target, at the cost of
C-library allocations — SQLite and zstd — keeping the system allocator. That is
the configuration the numbers above were taken in.

## What this does not cover

Test builds. `crates/query/src/scan/counting_alloc.rs` puts a counting
allocator in front of the same jemalloc there, so "grouping allocates nothing
per row" is a number from the allocator rather than a reading of the code. Two
`#[global_allocator]`s in one crate do not compile, which is the only reason
the agent's `cfg` mentions tests at all.
