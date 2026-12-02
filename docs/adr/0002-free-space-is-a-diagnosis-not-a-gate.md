# 2. Free space is a diagnosis, not a gate

**Status:** accepted
**Affects:** `logpress_util::limits::free_disk_bytes`, `logpress-store`

## Context

Sealing a block writes to disk and the disk can be full. The obvious guard is
to check free space before the write and refuse early.

## Decision

`free_disk_bytes` is called only after a write has already failed, to make the
error message actionable. It is not called before a write.

## Why not a pre-check

**Not because it costs too much.** That was measured first. `statvfs` takes
595 ns on the reference machine. A seal happens once per `storage.block_events`
records or once per `storage.block_max_age_ms`, whichever comes first; at the
280,000 events/sec the agent ingests, that is 1.07 seals per second. A check
per seal would cost 0.6 microseconds of every second. `Store::still_ours`
already spends a `stat` on the same path.

**The objection is the threshold.** A pre-check must reserve some number of
bytes, and a sealed block is between roughly 1 MB and 30 MB depending entirely
on what is being logged and how well it compresses.

- A reserve large enough to be safe refuses seals on a disk that had room.
- A reserve small enough not to do that does not catch the case it was added
  for.

There is no value that is right for both. The check that is not a guess is the
write itself, and `Writer::store_pending` makes a failed write harmless — which
is what the pre-check was wanted for in the first place.

## What the number is good for

The sentence after the failure. SQLite reports "database or disk is full" and
the filesystem reports `ENOSPC`. Neither says how full, of what, or whether the
cause is the disk rather than a quota or a directory remounted read-only. Free
bytes measured against the data directory turns an error nobody can act on into
one somebody can.

## A related consequence: validation is machine-dependent

`physical_memory_bytes` exists for the same class of problem, and it makes
`Config::validate` depend on the host it runs on. That is unusual enough to
state.

Several configured numbers are a count multiplied by a per-unit cost, so their
real value is a question about the machine rather than about the format.
`storage.block_events` is the clearest: it is events per open block, each block
costs roughly 200 bytes per event while resident, and `block_events = 100000000`
was an accepted configuration that asked for 18.6 GB on the first seal.

No single limit is correct everywhere — 20 million is fine on a 256 GB server
and fatal on a 2 GB VM — so the check has to ask the host. The consequence is
that a config file valid on a developer's laptop can be refused on a smaller
production host. That is the check working: the setting really would have
failed there, and being refused at startup beats an OOM kill at the first seal.
