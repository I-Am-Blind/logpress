# logpress client

A desktop window over a logpress store. It has four views:

- **Logs**: search, a time window, a severity threshold, service, host and
  trace id; a volume chart stacked by severity, with drag to zoom; the newest
  matching lines in a virtual list; one line in full, with copy actions.
- **Patterns**: the shapes the store's lines are printed from, with counts,
  share and change against the window before. Choosing one narrows Logs to it.
- **Overview**: what the store holds, lines and errors per service, and
  findings worth attention.
- **Trace**: one trace id as a waterfall of spans and the lines they wrote.

Keys: `/` searches, `j` and `k` move, `Enter` opens, `Esc` clears or closes.

`DESIGN.md` defines how it looks, and `ui/css/tokens.css` implements it.

## How it reads a store

The window never reads a store itself. Each view asks the Rust side
(`src-tauri/src/main.rs`) for an answer; it builds a `logpress` command line
(`args.rs`), runs the engine with `--json`, and parses what it printed
(`output.rs`). So the client answers exactly what the command line would.

The engine is the one beside the client's executable: the bundled sidecar
(`engine.rs`). When it is missing, a release build says so and looks nowhere
else. A development build then tries, in order:

1. the path in `LOGPRESS_BIN`;
2. `../../target/release/logpress`, relative to the working directory;
3. every directory on `PATH`.

Every run of the engine gets the same settings, wherever the app was started
from:

- `--config` names the client's own settings file, `logpress.toml` in the
  app's configuration folder (on macOS, `~/Library/Application
  Support/dev.logpress.client`). The app creates it empty, so every setting
  has its default. Neither a `logpress.toml` in the folder the app was started
  from nor `/etc/logpress/logpress.toml` is read.
- No `LOGPRESS_*` variable of the app's environment reaches the engine.
- The result cache is off (`LOGPRESS_QUERY_CACHE=0`), so viewing a store does
  not write answers into its `query-cache` folder.

No run outlives the reason for it. Each call names who asked and which of
their questions it answers, and a run is stopped when that asker asks again,
when a view that is not showing gives up its answers because the filters
changed, when it has run for two minutes, or when the window closes. A run
stopped for taking too long says so in the view that asked.

## The bundled engine

`tauri.conf.json` names the engine as a sidecar, `bundle.externalBin:
["binaries/logpress"]`, so `tauri build` ships it inside the app. Tauri
expects it at `src-tauri/binaries/logpress-<target triple>`, which
`scripts/stage-engine.sh` puts there:

```bash
cargo build --release                                 # at the repository root
client/scripts/stage-engine.sh                        # target/release/logpress, host triple
client/scripts/stage-engine.sh path/to/logpress x86_64-apple-darwin
```

The staged file is gitignored. `tauri-build` copies it beside the executable
on every build, so stage one before the first build; that copy is what
`tauri dev` runs.

## The licence files

`bundle.resources` in `tauri.conf.json` copies the repository's `LICENSE`,
`NOTICE` and `LICENSING.md` into every bundle, so someone who has only the app
also has the AGPL text. They sit in the app's resource directory:
`/usr/lib/logpress/` from the `.deb` and the AppImage, `Contents/Resources/` in
the `.app`. The release workflow asserts it on each built bundle, and
`docs/RELEASING.md` says why `bundle.licenseFile` is not set.

## Running it

```bash
cd client
npm install
npm run tauri dev       # after staging the engine
npm run tauri build     # an installable bundle with the engine inside
```

## The browser preview

```bash
cd client && npm run preview      # http://127.0.0.1:4173/
```

With no Tauri in the page, `ui/js/mock.js` answers every call from the
fixtures in `ui/fixtures`. Each fixture store is one real window of a bench
store, captured from the engine by `scripts/capture-fixtures.mjs` with the
result cache off. The preview cannot filter by service or host, because the
engine's rows do not carry them.

URL parameters set a state, for screenshots: `store` (a fixture store),
`theme` (`light` or `dark`), `q`, `sev`, `range`, `from` and `to`, `select`
(open row N), `trace`, `utc=1`, `rows` (repeat the lines up to N) and `limit`.
The view is the fragment: `#logs`, `#patterns`, `#overview`, `#trace`.

## Checks

```bash
make client-check       # Rust compiles, then the UI's unit tests
cd client && npm test   # the UI's unit tests alone: node --test, no dependencies
cd client/src-tauri && cargo test && cargo clippy -- -D warnings
```

The UI tests cover the pure modules in `ui/js/lib`: time windows, query
building, formatting, virtual-list arithmetic, chart scales, shapes, how a
shape's count changed, the waterfall layout and what an error sentence means.

`src-tauri/deny.toml` is the app's dependency policy: the licences, advisories
and sources its tree may carry, each argued in the file. The `deny` job in CI
checks it on every push and pull request; by hand, from the repository root:

```bash
cargo deny --manifest-path client/src-tauri/Cargo.toml --all-features \
  --config client/src-tauri/deny.toml check
```

## Layout

```
DESIGN.md              the design system
scripts/               stage-engine.sh, capture-fixtures.mjs
src-tauri/src/         main.rs (commands), args.rs, output.rs, engine.rs, store.rs
src-tauri/deny.toml    the dependency policy cargo-deny checks
test/                  node --test files for ui/js/lib
ui/index.html          the page skeleton
ui/css/                tokens, base, shell, components, views
ui/fonts/              Schibsted Grotesk and Monaspace Xenon, with their licences
ui/js/lib/             pure modules: no page, no engine
ui/js/components/      the virtual list, the chart, shapes and state panels
ui/js/views/           welcome, logs, patterns, overview, trace
ui/js/main.js          routing, stores, keyboard, theme
ui/fixtures/           the browser preview's answers
```
