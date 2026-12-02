# 1. A utility crate, and the rule for what may live in it

**Status:** accepted, 2026-09-02
**Affects:** `logpress-util`

## Context

Small helpers were being rewritten rather than reused. Importing one costs a
line and knowing where it lives; writing a fresh one costs about four lines.

Counts before the helpers were gathered into one module:

| helper | copies | difference between copies |
| --- | --- | --- |
| `now_nanos` | 8 | two treated a pre-1970 clock as an error, the rest as zero |
| `plural` | 4 | two incompatible signatures |
| `commas` | 3 | none, byte-identical |
| `ms_since` | 3 | none, byte-identical |
| window parsing | 9 | four omitted the check that `--until` is after `--since` |

The identical copies were harmless. The others were defects on one code path
only, and each copy was correct when read on its own.

## Decision

One crate, `logpress-util`, for helpers that do not depend on any other
logpress crate.

The dependency rule is enforced by Cargo: adding a logpress crate to
`crates/util/Cargo.toml` is a visible change to that file.

## The rule for what may be added

A helper belongs here if it would still be correct and still be useful in a
program unrelated to logs.

Passes: formatting a number with thousands separators; reading the host's page
count; converting epoch nanoseconds to RFC 3339.

## The test that does not work

"It imports nothing" is not the test.

`resource.rs` lived in `util` with no `crate::` imports. It held two pieces of
domain knowledge: that a resource is stored as `key=value` pairs joined by
`\u{1}`, and that a missing `service.name` reads as `"unknown"` while a missing
`host.name` reads as the empty string. Changing either changes what stored data
means.

Depending on nothing is not the same as knowing nothing. It moved to
`logpress-codec`, which holds the other format and semantic-convention tables.

## Consequences

A helper that two callers need slightly differently takes a parameter rather
than being duplicated. `time::window` is the example: its `until_default`
argument exists because two commands disagree about what an absent `--until`
means.

A helper that turns out to be domain logic has to move out again, as
`resource.rs` did. The file moved unchanged and the compiler located all
fifteen callers.

## A constraint this removes

`detect/{baseline,rules,findings,fingerprint}.rs` are `#[path]`-included into
five examples and three integration tests, so they compile under eight crate
roots. `crate::util` does not exist in seven of them, which is why three of
those files carry their own `plural`.

A named crate resolves by the same path from every root. Once the agent depends
on `logpress-util`, `logpress_util::fmt::plural` works everywhere and the three
copies can be deleted. Not part of this change.
