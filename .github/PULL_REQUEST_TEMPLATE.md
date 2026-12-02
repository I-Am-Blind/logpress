<!--
Keep it short. The commit message is where the detail belongs — this is the
summary a reviewer reads first.
-->

## What this changes

<!-- One paragraph. Why, not just what. -->

## Measurements

<!--
Required if this PR claims anything about speed or storage. State the corpus,
its size, and before/after bytes or timings. "Should be faster" is not a
result. See CONTRIBUTING.md#the-measurement-convention.

Write "n/a" if the change cannot affect either.
-->

## Anything measured that did not ship

<!--
Optional but valued. If you tried something that turned out worse, say so and
record the number rather than deleting it — bench/results/ is full of these
and they are the most useful thing in the repo.
-->

## Checklist

- [ ] `make ci` passes: format, clippy with warnings as errors, and the suite
- [ ] `make client-check` passes, if `client/` was touched
- [ ] Node SDK tests pass, if `sdk/node/` was touched (`cd sdk/node && npm ci && npm test`)
- [ ] `docs/WIRE.md` updated, if the wire protocol changed
- [ ] `FORMAT_VERSION` bumped, if the block format changed
- [ ] `CHANGELOG.md` updated under `[Unreleased]`

<!-- Reminder: `cargo` lives in ~/.cargo/bin and may not be on PATH in a fresh shell. -->
