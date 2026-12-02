# make check then make test is the loop that matters; make bench-build is
# the slow one, needed only for a published number.

# Resolved through a shell, not a bare `cargo`: exporting PATH here alone
# still leaves the recipe unable to find the binary. Falls back to rustup's path.
CARGO := $(shell command -v cargo 2>/dev/null || echo $(HOME)/.cargo/bin/cargo)
export PATH := $(HOME)/.cargo/bin:$(PATH)

.PHONY: gc target-gc help check test test-codec test-agent fmt fmt-check lint verify \
        build bench-build ab clean-corpora cleanup-check ci roundtrip-corpus client-check \
        figures figures-check bench-check bench-smoke coverage coverage-html py-lint complexity

help: ## Show this help
	@grep -hE '^[a-z-]+:.*?## ' $(MAKEFILE_LIST) | \
	  awk -F':.*?## ' '{printf "  \033[36m%-16s\033[0m %s\n", $$1, $$2}'

# Collects target/debug only over the size ceiling, never during a build; see scripts/target-gc.sh --report.
gc:
	@./scripts/target-gc.sh

check: gc ## Does it compile. Use this while editing.
	$(CARGO) check --workspace --all-targets

test: gc ## Full suite, parallel.
	$(CARGO) nextest run --workspace

test-codec: gc ## Codec tests only. Use while working inside crates/codec.
	$(CARGO) nextest run -p logpress-codec

test-agent: gc ## Agent tests only. Use while working inside crates/agent.
	$(CARGO) nextest run -p logpress-agent

# The same round-trip .github/workflows/corpus.yml runs nightly, reproducible
# here with one command; --release since the debug codec is far slower.
roundtrip-corpus: gc ## Round-trip a real Loghub corpus, downloading it if absent. DATASET=Hadoop.
	@f=$$(./scripts/fetch-corpus.sh $(or $(DATASET),Hadoop)) && \
	  LOGPRESS_ROUNDTRIP_FILE=$$f $(CARGO) test --release -p logpress-codec \
	    --test roundtrip -- --ignored --exact a_large_supplied_corpus_round_trips --nocapture

# Not part of verify or ci: client/src-tauri is its own workspace, so a
# webview never enters the engine's build. Stages an engine first if none is built.
client-check: ## Does the desktop client compile, and do its UI tests pass? Not in verify.
	@ls client/src-tauri/binaries/logpress-* >/dev/null 2>&1 || client/scripts/stage-engine.sh
	cd client/src-tauri && $(CARGO) check --locked
	node --test "client/test/*.test.js"

# Needs no corpus, store, release binary or build, so this belongs in verify.
figures: ## Regenerate the figures the documents are not allowed to type.
	@python3 scripts/figures.py --write

figures-check: ## Fail if a generated figure drifted, or its result file went stale.
	@python3 scripts/figures.py

# Needs no corpus, store or build, so it belongs beside figures-check, not the nightly.
bench-check: ## Fail if a result file is unstamped, or a harness is undeclared.
	@python3 scripts/bench-check.py

# Starts the release binary and runs every smoke harness end to end; minutes,
# not milliseconds, so it's the nightly's job, not verify's.
bench-smoke: ## Run every harness that has a smoke mode. Needs a release build.
	@python3 scripts/bench-check.py --smoke

# nextest, not bare cargo test, is load-bearing: cargo test runs a binary's
# tests as unbounded threads, so a dozen agents starting at once stalls the
# minute-counter rollup. Bounded by the `agents` test-group's max-threads = 4
# in .config/nextest.toml; coverage must inherit it too.

# One definition, two callers: `lint` and `ci` both run this line.
CLIPPY = $(CARGO) clippy --workspace --all-targets -- -D warnings

complexity: ## Functions clippy thinks are too long or too tangled.
	@# Touch sources first: clippy caches per crate, and skips the unchanged.
	@find crates -name '*.rs' -exec touch {} +
	@# Matches clippy's message text; `short` format never prints the lint name.
	@$(CARGO) clippy --workspace --all-targets --message-format=short -- \
	  -W clippy::too_many_lines -W clippy::cognitive_complexity 2>&1 \
	  | grep -E 'too many lines|cognitive complexity' | sort -u \
	  || echo "  none: every function is inside the thresholds in .clippy.toml"

coverage: ## Line coverage over production code. Needs cargo-llvm-cov.
	@command -v cargo-llvm-cov >/dev/null 2>&1 || { \
	  echo "cargo-llvm-cov is not installed."; \
	  echo "  rustup component add llvm-tools-preview"; \
	  echo "  cargo install cargo-llvm-cov --locked"; exit 1; }
	$(CARGO) llvm-cov nextest --workspace --summary-only \
	  --ignore-filename-regex '(tests?\.rs|/tests/)'

coverage-html: ## The same, as a browsable report in target/llvm-cov/html.
	$(CARGO) llvm-cov nextest --workspace --html \
	  --ignore-filename-regex '(tests?\.rs|/tests/)'

fmt: ## Format, to the style rustfmt.toml pins.
	$(CARGO) fmt --all

fmt-check: ## Fail if anything is unformatted.
	$(CARGO) fmt --all -- --check

# ruff and mypy if installed, a clear line if not: bench/ is stdlib-only, so
# neither is a hard dependency, but make ci must not say "All clear" over a
# warning a linter would have named.
PYLINT = sh -c 'if command -v ruff >/dev/null 2>&1; then ruff check bench scripts || exit 1; \
	  else echo "  ruff not installed, skipping (pip install ruff)"; fi; \
	  if command -v mypy >/dev/null 2>&1; then mypy || exit 1; \
	  else echo "  mypy not installed, skipping (pip install mypy)"; fi'

py-lint: ## ruff and mypy over bench/ and scripts/.
	@$(PYLINT)

lint: gc ## Clippy, warnings are errors.
	$(CLIPPY)

# figures-check and bench-check run first since together they take under a second.
verify: figures-check bench-check fmt-check lint test ## Everything CI checks. Run before you say you are done.

build: gc ## Optimised but quick to build. For trying things, not for timing them.
	$(CARGO) build --profile quick

bench-build: gc ## The real release binary. Only for numbers you will publish.
	$(CARGO) build --release

ab: ## Build base+changed release binaries for an A/B. BASE=<ref>, default HEAD.
	./scripts/ab-build.sh $(or $(BASE),HEAD)

target-gc: ## Report on target/ size; collect if over the ceiling.
	@./scripts/target-gc.sh --report

cleanup-check: ## List deferred work that is still outstanding.
	./scripts/cleanup-check.sh

# coverage is not here: it rebuilds with instrumentation and re-runs every
# test, minutes rather than seconds, and gates nothing on its own.
ci: ## What the pipeline runs.
	python3 scripts/figures.py
	python3 scripts/bench-check.py
	$(PYLINT)
	$(CARGO) fmt --all -- --check
	$(CLIPPY)
	$(CARGO) nextest run --workspace --profile ci
	./scripts/cleanup-check.sh
	@# A report, not a gate: splitting a file into `pub(super)` helpers counts
	@# as public here, so a gate would fail the work it exists to encourage.
	@python3 scripts/navigability.py || true
	@# Same shape: these are cycles Cargo cannot see yet, found only by
	@# moving code between modules.
	@python3 scripts/module-cycles.py || true
