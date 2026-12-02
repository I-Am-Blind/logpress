# 5. `detect` sits above `query`, and a library target retires the `#[path]` apparatus

**Status:** accepted, 2026-09-10
**Affects:** `logpress-detect`, `logpress-query`

## Context

Anomaly detection reads a store. So does the query engine. The question was
whether `detect` is a peer of `query` or sits on top of it, and the answer
decides which crate owns the tables a stored block cannot be decoded without.

Three readers open a store read-only and decode blocks out of it: the row scan,
the trace lookup, and the block detectors. All three need the same five things
— the miner's templates, the attribute keys, the trained dictionaries, the
stack frames and the global strings — and each once built them with the same
eight lines.

## The decision

`detect` depends on `query`, and `Tables` stays in `query`.

The rejected alternative was moving `Tables` down into `logpress-store`, which
would have made `detect` and `query` siblings. `crates/query/src/tables.rs`
refuses it in its own header, and the refusal is about what the two types are:

> these are the tables a *reader* loads for itself. `BlockTables` is the
> borrowed view the writer hands to a walk over blocks it already holds the
> live copies of, which is the opposite situation and shares no code with this.

A store hands out what it already has open. A reader arrives with nothing and
has to fetch. Putting both in one crate under one name would join two
situations that share no code, and would put a reader's loading policy — *load
from the first block that has to be decoded, and not before* — inside the
thing being read.

The cost of the decision is visible: `Tables`, its five fields, `Tables::load`
and the `LoadMs` it returns were `pub(crate)` and are `pub`, because the second
reader is another crate now. That is the honest price of one copy instead of
three, and it is enforced rather than asserted — a sixth table added to
`Tables` reaches every reader by construction.

## What a library target retired

`crates/agent` had no `[lib]` target, only `[[bin]]`. Nothing in `tests/` or
`examples/` could reach a module inside it, so four detect files were
`#[path]`-included as root-level modules by three integration tests and four
examples. Everything below existed because of that, and all of it is gone:

| | before | after |
| --- | --- | --- |
| `#[path]` attributes in the tree | 23 | 0 |
| `#[allow(dead_code)]` on an included module | 8 | 0 |
| unit tests compiled twice | 69 | 0 |

The 23 split 11 and 12. The eleven in `tests/` and `examples/` were the
inclusion itself. The twelve inside `rules.rs` and `findings.rs` were a
consequence of it: a `#[path]`-loaded file is treated as a mod-rs file, so a
bare `mod card;` in `findings.rs` resolved to `detect/card.rs` under an example
and `detect/findings/card.rs` in the binary, and no one spelling satisfied
both. That also capped the split one level deep — a child loaded that way could
not have children of its own.

Two further consequences went with them. `rules.rs` imported its siblings with
`use super::baseline` rather than `crate::baseline`, because `crate::` is
absolute to whichever crate is being compiled and the two roots were not the
same shape; seven such imports are `crate::` now. And `rules/tests.rs` reached
`super::super::baseline::DEFAULT_WARM_VISITS`, two levels up, which is
`crate::baseline::` today.

The 69 is the measured part. `#[path]`-including a file compiles its
`#[cfg(test)] mod tests` too, so 18 tests in `baseline.rs`, 26 in `findings.rs`
and 25 in `fingerprint.rs` ran in the binary's test target and again in each
integration target. The workspace count went 1,148 to 1,079 and nothing stopped
being tested: `cargo test -p logpress-detect` runs all 96 unit tests in the
crate, plus the 7, 16 and 8 cases the three test files contribute over and
above the copy each was carrying.

## What this does not do

ADR 0001 predicted that a named crate would let three copies of `plural` be
deleted, because `crate::util` did not resolve under seven of the eight roots
those files compiled under. The constraint is gone. The deletion is not
automatic: two copies remain, in `findings/words.rs` and `rules/paths.rs`, and
`logpress_util::fmt::plural` has a different signature — it returns a formatted
`String`, and these return the suffix alone. Folding them is a change to two
call sites and a name, not a consequence of this one.
