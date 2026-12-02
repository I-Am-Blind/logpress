# Splitting a god file

Four scripts and one rule: **nothing is retyped.** A split is a move, and a move
that retypes is how a comment loses a number. Everything below slices exact
ranges out of the file as it was committed.

The reference is commit `9692273`, which turned a 9,878-line `store/mod.rs` into
22 files, and `aac8f6b`, `4f07829`, `036f8fb`, `a0872ac`, `76c40e0`, which used
these scripts.

## The recipe

```sh
# 0. the original, from the index — not a copy that may already be touched
git show HEAD:crates/agent/src/thing.rs > /tmp/thing_before.rs

# 1. see what is in it. Items, not line ranges: an item's range ends at the last
#    line of its body and the next item's doc comment begins immediately after,
#    so a range boundary cuts a doc off the item below it.
python3 scripts/refactor/items.py crates/agent/src/thing.rs

# 2. write a split script that slices those item ranges into new files.
#    Children get `use super::*;` and NO import block: a glob picks up an
#    ancestor's private `use` bindings, so imports stay in the parent, written
#    once. Copying them into every child and pruning back is a trap — the first
#    attempt at that mangled `use crate::x::{A, B, C};` into `use crate::x::{,,};`.

# 3. give every item back the visibility it had
python3 scripts/refactor/preserve-visibility.py 'crates/agent/src/thing/*.rs'

# 4. compile, then remove only the imports rustc names
python3 scripts/refactor/prune-imports.py logpress-agent

# 5. prove it
python3 scripts/refactor/verify-split.py /tmp/thing_before.rs \
        crates/agent/src/thing.rs crates/agent/src/thing/*.rs

# 6. the usual gate
cargo fmt --all && cargo clippy --workspace --all-targets -- -D warnings
cargo doc --workspace --no-deps          # boundaries break intra-doc links
cargo build --release && ./scripts/refactor-guard.sh
```

## What each script is for

| script | what it does |
| --- | --- |
| `items.py` | Lists top-level items with their doc comments, and methods inside one `impl`. No brace counting — braces in strings and doc comments corrupt it, which is how a first draft reported one item spanning 3,400 lines. In rustfmt'd code an item runs until the next one starts at column zero. |
| `preserve-visibility.py` | Marks column-0 `fn`/`struct`/`enum`/`trait`/`type`/`union` items and the fields of column-0 structs `pub(super)`. This **preserves** visibility rather than widening it: everything was private to one module, meaning reachable anywhere inside it, and `pub(super)` in a child means that same set. It enters no `impl` and matches no plain `const` — see the trap below. |
| `prune-imports.py` | Removes exactly the imports rustc calls unused, by rewriting the `use` statement. Bottom-up, because deleting one shifts every line below it. Skips a nested brace group and says which: `store/mod.rs`'s re-export list has commas inside inner groups, and splitting on them would cut one in half. |
| `verify-split.py` | The two proofs: every comment line survives, and no `pub` name is lost. Plus `#[test]` and `#[ignore]` counts. Reproduces `9692273`'s own figures — 2,448 comments, 131 names, 78 tests, 6 ignores — which is how it was checked. |

## Traps this has already hit

- **`pub(super)` means something different one level down.** In `block/decode.rs`
  it meant "visible in `block`", and `probe.rs` is decode's *sibling*. The same
  words in `block/decode/preamble.rs` mean "visible in `decode`", which is less,
  and probe stops compiling. Take the list of what was `pub(super)` from the
  original file, and give those `pub(in crate::block)`.
- **`super::` too.** In `query/scan.rs`, `super::cache` meant `query::cache`. In
  `query/scan/engine.rs` it means `scan::cache`, which does not exist. Repoint to
  `crate::query::cache`, in doc links as well as in code.
- **A module named after its own main function** makes every `[`run`]` link
  ambiguous. rustdoc says so. `scan/run.rs` holding `pub fn run` became
  `scan/engine.rs`.
- **Items filed in the wrong region.** `split_scope`, `hostname` and
  `stable_instance_id` sat at the end of `writer.rs` among the file-ingest code
  but were used by the writer; `Repack` was the reverse. The compiler finds
  these, but only after the slice — expect to move two or three per file.
- **`preserve-visibility.py` leaves two kinds of item behind, and the compiler
  finds both.** It never enters an `impl`, so an inherent method a sibling now
  calls stays private; and its pattern matches `const fn` but not a plain
  `const NAME:`, so a constant a sibling now reads is invisible. In
  `query/api/tests.rs` that was 123 of 124 errors, and in `query/api.rs` all 27.
  This is the tool being conservative rather than broken: marking every method
  and constant would widen the ones that did not need it. Expect to hand-mark a
  handful, and take the list from `cargo check`, not from reading.

- **`cargo fix` is not safe here.** It strips imports the test target needs.
  Regenerate from the committed original instead of patching forward.
- **A section divider whose section became a file** is the one comment worth
  deleting. `verify-split.py` will refuse it; delete it deliberately and say so
  in the commit message rather than teaching yourself to ignore the tool.
