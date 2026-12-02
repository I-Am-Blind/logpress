# Releasing

Five things ship from this repository, and they are not interchangeable:
thirteen crates to crates.io, two packages to npm, a set of engine tarballs, the
desktop app's bundles, and a container image. A release is not done until the
ones you meant to move have all moved, and the ones you did not mean to move
have not.

Almost none of it is automatic, on purpose. A crates.io version and an npm
version are both **immutable the moment they land** — there is no undo, only a
yank, and a yank does not unpublish. A pipeline that pushes to either without a
human looking is a pipeline that can make a permanent mistake quickly.

## Owner actions before the first release

Only the owner can do these, and the steps further down depend on them.

- [ ] **Where the repository lives.** `origin` is `github.com/I-Am-Blind/logpress`, private; every manifest names `github.com/logpress/logpress`. Move the repository to a `logpress` organisation, or point the manifests at the personal repository.
- [ ] **The `logpress` GitHub organisation.** It exists. Confirm it is yours before any manifest, crate or image label names it.
- [ ] **When it goes public.** Until then the macOS job and every release build spend the account's Actions minutes; see *Where CI runs*.
- [ ] **Which crates go to crates.io.** All thirteen, or `logpress-codec` alone with the rest `publish = false`.
- [ ] **A crates.io account** and an API token for `cargo login`.
- [ ] **The `logpress` npm organisation.** The `@logpress` scope does not exist; both packages need it. Publish from an account with 2FA.
- [ ] **A container registry** and image name for `<REGISTRY>` in step 4, and a credential to push with.
- [ ] **An Apple Developer ID.** A paid Apple Developer Program membership, a Developer ID Application certificate and notarization credentials. Not taken: the macOS app ships unsigned and not notarized.
- [ ] **A Windows code-signing certificate.** Not taken, and not needed while there is no Windows build.
- [ ] **A key for the release assets.** cosign, minisign or GPG, and who holds it. Not taken: assets ship with `SHA256SUMS` only.
- [ ] **The first version number.** `0.1.0` is a placeholder.
- [ ] **The first tag**, on a commit CI has passed.

## What ships, and who presses the button

| | built by | published by |
|---|---|---|
| thirteen crates | `cargo package --workspace` in CI, as a check | you, `cargo publish --workspace` |
| `@logpress/node`, `@logpress/otel` | CI tests and packs both | you, `npm publish` |
| engine tarballs + `SHA256SUMS` | `.github/workflows/release.yml`, on a `v*` tag | the draft release |
| desktop app: `.dmg`, `.deb`, `.AppImage` | the same workflow, around the same engine binaries | the draft release |
| GitHub release | the same workflow — **draft**, never published | you |
| container image | built and smoke-tested in CI and at release; **never pushed** | you, by hand |
| signing and notarization | not done | — an owner action |

`workflow_dispatch` on the release workflow runs everything except the release
itself, so the whole pipeline can be rehearsed from a branch before a tag
exists. Do that first, the first time.

## Where CI runs

`ci.yml` runs on every push to `main`, on every pull request into it, on every
`v*` tag, and on demand.

- **Every job but `macos` runs on the project's own Linux VM**, an arm64 host
  carrying three self-hosted runners labelled `logpress-vm`, and costs no
  GitHub minutes. `corpus.yml`'s nightly round-trip runs there too. The header
  of `ci.yml` says what a job on that shared host may assume. While the VM is
  stopped, these jobs wait in the queue; GitHub fails a job that has waited
  24 hours for a self-hosted runner.
- **`macos` runs on GitHub's `macos-14`**, and macOS minutes bill at **10x** on
  a private repository: the job's own comment budgets under ten minutes for a
  cold run, which bills as up to a hundred. So it runs only when CI is started
  by hand and on a `v*` tag, never on a push or a pull request.
- **`release.yml` runs entirely on GitHub's hosted runners**: per release, four
  engine builds and four desktop builds, two of each on macOS at 10x. It needs
  x86_64 and macOS machines the VM is not, and the Linux binaries take their
  glibc floor from the `ubuntu-22.04` image they are built on.

On a public repository GitHub's standard runners cost nothing.

## Before the tag

Nothing below is checked by a machine unless it says so.

- **CI is green on the exact commit you are about to tag**, the `macos` job
  included. That job runs only when CI is started by hand, so start it on that
  commit from the Actions tab. The release workflow does not run the test
  suite — it builds, and asks each binary its version. Tagging a commit CI has
  not passed on ships whatever that commit does.
- **The version is bumped and consistent.** The `One version` job in
  `.github/workflows/ci.yml` asserts it across every file that carries it; see
  *Bumping the version* below for what to edit.
- **`CHANGELOG.md` has a section for this version**, and `[Unreleased]` is empty
  or only holds what is genuinely not in it.
- **There is a git remote.** `origin` is
  `https://github.com/I-Am-Blind/logpress`. The manifests, the Dockerfile's
  `org.opencontainers.image.source` label and `deploy/logpress.service` name
  `https://github.com/logpress/logpress`. They have to name wherever the source
  is published before anything goes out: a crate's `repository` link is as
  permanent as its version.
- **The crate names are still free on crates.io**, and **the `@logpress` npm
  scope exists and you can publish into it.** Both packages set
  `publishConfig.access: public`; a scoped package with no scope owner fails at
  publish time, after the crates have already gone out.

## The desktop app

`client/` is a Tauri window over the engine. It ships with every release, as
bundles for the four engine targets:

| target | assets |
|---|---|
| `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu` | `logpress-desktop-<version>-<target>.deb` and `.AppImage` |
| `x86_64-apple-darwin`, `aarch64-apple-darwin` | `logpress-desktop-<version>-<target>.dmg` |

**How it is built.** The `desktop` job in `release.yml` runs after the engine
build for the same target. It downloads that target's engine tarball, and
`client/scripts/stage-engine.sh` copies the binary to
`client/src-tauri/binaries/logpress-<target triple>`, the sidecar that
`bundle.externalBin` names. Then `npm ci && npm run tauri build`, with
`--bundles` naming exactly the formats above. Before anything is uploaded, the
job runs the engine inside each bundle and requires its `--version` to match the
tarball's binary: the app carries the engine the tarball carries, not a second
build of it.

The same, by hand, for the machine you are on:

```bash
cargo build --release
client/scripts/stage-engine.sh target/release/logpress
cd client && npm ci && npm run tauri build
```

**The engine tarball does not contain the app.** A server install has no use for
a webview. The `The tarball ships no desktop client` step asserts it on the
built tarball.

**Each bundle carries the AGPL text**, for the reason the tarballs do: someone
who downloads an asset gets that file and nothing else. `bundle.resources` in
`client/src-tauri/tauri.conf.json` names the repository's `LICENSE`, `NOTICE`
and `LICENSING.md`, and Tauri copies them into the app's resource directory:
`/usr/lib/logpress/` in the `.deb` and the `.AppImage`, and
`logpress.app/Contents/Resources/` in the `.app` that the `.dmg` holds. The
`The bundles carry the licence` step in the `desktop` job asserts it on every
built bundle, opening the `.dmg` to read the `.app` inside it.

`bundle.licenseFile` is not set. Of the formats built here only the `.dmg`
reads it, and it turns the file into a licence agreement that macOS shows
before the image opens and that the user has to accept. AGPL section 9 says a
recipient does not have to accept the licence to receive or run the program.

**There is no Windows bundle.** The app is a window over the engine, and the
engine does not build for Windows (see *Supported platforms*), so there is no
sidecar to stage.

**Signing and notarization are owner actions, not yet taken.**

- **macOS** needs an Apple Developer ID: a paid Apple Developer Program
  membership, a Developer ID Application certificate, and notarization
  credentials. Tauri signs and notarizes inside `tauri build` when
  `APPLE_CERTIFICATE`, `APPLE_CERTIFICATE_PASSWORD`, `APPLE_SIGNING_IDENTITY`
  and the notarization credentials are in its environment; the `desktop` job
  would pass them from repository secrets. Until then Gatekeeper refuses the
  downloaded app, and a user has to allow it under System Settings, Privacy &
  Security, or clear its quarantine flag with `xattr -dr
  com.apple.quarantine`. The release notes say so.
- **Windows** needs a code-signing certificate. It matters only if a Windows
  build ever exists.
- **Linux** `.deb` and `.AppImage` files are not signed. `SHA256SUMS` covers
  them like every other asset.

**Its dependencies have a policy of their own.** `client/src-tauri` is its own
cargo workspace, so the root `deny.toml` never reaches it.
`client/src-tauri/deny.toml` is the app's policy, and the `deny` job in
`ci.yml` checks it after the engine's, on every push and pull request. It
follows the engine's policy and argues each difference where it is set: MPL-2.0
is allowed, for `cssparser`, `selectors` and their helpers and for
`option-ext`; and two advisories are accepted, `proc-macro-error` being
unmaintained and glib 0.18 being unsound in an iterator nothing in the app
calls.

**Its gate.** `make client-check` compiles `client/src-tauri` and runs the app's
JavaScript unit tests. The `Desktop app` job in `ci.yml` runs it on every push
and pull request.

## Supported platforms

**Unix only, and this is a design decision rather than a gap.**
`crates/store/src/handle.rs` refuses to start with `logpress requires a unix
platform`: the data directory is held with `flock(2)`, chosen over a pid file
because the kernel releases the lock when the process dies, so a crash leaves
nothing stale to reason about. The engine does not compile for Windows either:
`crates/wire/src/transport.rs` uses Unix sockets unconditionally. There is no
Windows build and there is not going to be one. The release workflow's notes
say so.

The release workflow builds four targets, each on its own native runner, and
the desktop app on the same four:

| target | runner | note |
|---|---|---|
| `x86_64-unknown-linux-gnu` | `ubuntu-22.04` | glibc 2.35 floor |
| `aarch64-unknown-linux-gnu` | `ubuntu-22.04-arm` | glibc 2.35 floor |
| `x86_64-apple-darwin` | `macos-15-intel` | the last Intel macOS image |
| `aarch64-apple-darwin` | `macos-14` | |

Native, not cross-compiled: `rusqlite` is `bundled`, the `zstd` crate compiles
libzstd and `tikv-jemallocator` compiles jemalloc, so this is not a pure-Rust
build and a cross toolchain is a much larger surface than four runners.

**The runner image sets the glibc floor.** A binary built on `ubuntu-22.04` runs
on glibc 2.35 and newer and on nothing older. If you move that label forward you
silently drop distributions; say which, in the release notes.

**Intel macOS has an end date.** GitHub stops offering x86_64 macOS runners when
it retires the macOS 15 image. After that, `x86_64-apple-darwin` needs a
self-hosted Intel Mac or a cross build from arm64.

There is no musl target. Adding one means making `rusqlite`'s bundled SQLite,
libzstd and jemalloc all build and behave against musl, and none of that has
been measured here.

**Only two of those four are tested, and only one of them on every pull
request.** `ci.yml` runs the suite on the project's arm64 Linux VM on every push
and pull request, and on `macos-14` when started by hand and on a release tag —
the arm64 Mac, because that is where development happens and where every number
in `docs/TOPOLOGY.md` comes from. `x86_64-unknown-linux-gnu` and
`x86_64-apple-darwin` are **compiled and never tested**: the release workflow
builds them and asks the binary its version, and that is the whole of it. That
is a deliberate cost decision: the two untested targets differ from the tested
ones only in instruction set, not in any conditional compilation (there is no
`cfg(target_os)` in `crates/`). If a release ever ships a bug that only one of
those two shows, that is the assumption that was wrong. The VM also runs a newer
Ubuntu than the `ubuntu-22.04` image the Linux binaries are built on, so the
suite exercises a newer glibc than the one those binaries are linked against.

## The order

Crates first, then npm, then the tag, then the image. Crates first because the
crates.io half is the only part with an ordering constraint inside it, so it is
the part most likely to need a second attempt.

### 1. The crates go to crates.io, in dependency order

`logpress-agent` is the crate that installs the `logpress` binary, and it
depends on the other twelve by version as well as by path. crates.io resolves
dependencies from the registry, so all thirteen go, each after the crates it
depends on:

```
logpress-codec     logpress-util      logpress-version   logpress-wire
logpress-config    logpress-auth      logpress-otlp      logpress-store
logpress-ingest    logpress-query     logpress-detect    logpress-receivers
logpress-agent
```

```bash
cargo publish --workspace --dry-run
cargo publish --workspace
```

`cargo publish --workspace` (Cargo 1.90 and newer; `rust-toolchain.toml` pins
stable) publishes them in that order and waits for the index to carry each
before publishing the ones that depend on it. **It is not atomic.** If it stops
partway, what went out stays out; publish the rest with `cargo publish -p
<crate> -p <crate> …`, naming only the crates crates.io does not have yet.

**Every crate ships the `LICENSE`.** Each crate directory holds a link to the
root `LICENSE`, and `cargo package` puts the file it names into the `.crate`.
AGPL section 4 requires giving recipients a copy of the licence, and a
crates.io user gets the tarball and nothing else. The `Publishable` job in CI
reads the publishable crates from the manifests and asserts the licence in every
built `.crate`.

The same job packages the whole workspace on every pull request, so a manifest
defect is found long before release day.

### 2. Two packages go to npm

```bash
cd sdk/node       && npm ci && npm test && npm publish
cd sdk/node/otel  && npm ci && npm test && npm publish
```

There is no ordering constraint between them: `@logpress/otel` does **not**
depend on `@logpress/node`, so either can go first. They are versioned in
lockstep with the engine anyway, so publish both or neither.

`npm test` runs `npm run build` first, so `dist/` is rebuilt from the working
tree before anything is packed. That matters: `dist/` is gitignored and
untracked, so it is whatever your last build left there — and `files` ships
exactly that, with no check that it came from the source beside it. Running the
build immediately before publishing is the only thing that ties them together.

**Do a `--dry-run` first, and read the file list:**

```bash
npm publish --dry-run
```

The tarball must contain **only** `dist/`, `README.md`, `package.json` and
`LICENSE`. That is not a tidiness preference — `LICENSING.md` rests its
Apache-2.0 claim on it. `sdk/node/test/protocol-parity.test.mjs` reads
`crates/wire/src/proto.rs`, which is AGPL, and the argument that this does
not contaminate the Apache package is that the test never ships. The
`What npm pack actually produces` step in the `node` and `distro` CI jobs
asserts this on the real `npm pack` tarball on every run, and it is the check
that keeps the licence argument true.

Three things npm will not warn you about, all of which publish with exit 0 and
no output: a missing `license` field, an invalid SPDX id, and a `files` array
that omits something `exports` names. CI covers all three. Nothing covers you
publishing from a dirty tree, so do not.

**Both packages are public and scoped.** `publishConfig.access: public` is set;
without it npm defaults a scoped package to restricted and the first publish is
private to the scope.

### 3. Tag, and let the workflow build

```bash
git tag -a v0.1.0 -m "logpress 0.1.0"
git push origin v0.1.0
```

The tag must be `v` plus exactly the workspace version. The `Tag and versions
agree` job checks that before anything is built, because a tag naming a version
the manifests do not carry would otherwise produce artifacts that are built,
named and attached before anyone noticed.

The workflow then opens a **draft** release holding four engine tarballs, six
desktop bundles and a `SHA256SUMS` over all of them. Read it. Edit the notes.
Publish it yourself.

Each tarball carries the binary, `LICENSE`, `NOTICE`, `LICENSING.md`,
`README.md` and `logpress.toml.example`; the Linux ones also carry
`deploy/logpress.service`. The AGPL text travels with the binary because
section 4 requires it and someone downloading an asset gets the tarball and
nothing else — the same argument the `Publishable` job makes about `.crate`
files. CI asserts it on the built tarball.

**The assets are not signed.** `SHA256SUMS` proves a download matches what the
workflow built; it does not prove who built it. Signing — cosign, minisign or a
GPG detached signature — is a decision about key custody that is the owner's to
make, and half-doing it is worse than not doing it.

### 4. The container image, by hand

```bash
SOURCE_DATE_EPOCH=$(git log -1 --format=%ct) \
  docker build --build-arg SOURCE_DATE_EPOCH -t <REGISTRY>/logpress:0.1.0 .
docker push <REGISTRY>/logpress:0.1.0
```

`<REGISTRY>` is a placeholder. No registry and no image name is decided anywhere
in this repository, and neither the CI job nor the release workflow has a
credential for one — both build the image and stop.

**`SOURCE_DATE_EPOCH` is not decoration.** `crates/version/build.rs` stamps
`LP_BUILD_DATE` from it and falls back to *now* when it is unset, so an image
built twice from one commit without it holds two different binaries and the
repository's reproducible-build property is gone. Pass it. BuildKit also treats
it as a built-in build arg for the image's own timestamp; extending that to the
layer contents needs `--output type=image,rewrite-timestamp=true`, which the
Dockerfile cannot do for you.

Two things about the image worth knowing before someone files a bug:

- **`logpress --version` reports the commit as `unknown`.** `.dockerignore`
  excludes `.git`, so `build.rs` takes the same documented fallback a crates.io
  tarball takes. That keeps the build context small and the cache valid across
  commits; the image tag is the provenance instead.
- **The image is built on the MSRV floor** (`ARG RUST_VERSION` in the
  `Dockerfile`: the `1.88` from `Cargo.toml`, pinned to `1.88.0`). That is the
  toolchain already inside `rust:1.88.0-bookworm`, so nothing is downloaded at
  build time, and it is the toolchain the `msrv` CI job exercises. Building the
  shipped image on a newer stable is a deliberate edit.

### 5. Say the things people get wrong

These belong in every set of release notes.

**The binary is not named after the crate.** `cargo install logpress-agent`
installs an executable called **`logpress`**. The crate name and the command
name are different because `[[bin]] name` in `crates/agent/Cargo.toml` says so.
It is the first thing that confuses someone who has just installed it.

**Unix only**, for the reason in *Supported platforms* above.

**The desktop app is unsigned**, and on macOS not notarized, for the reason in
*The desktop app* above.

## Deploying it: what ships alongside

`deploy/logpress.service` is the systemd unit for `logpress run`. Two things in
it will bite an operator who does not read it:

- It runs under `ProtectSystem=strict`, so **`/tmp` is not writable** and the
  built-in default socket path of `/tmp/logpress.sock` cannot be created. The
  config file has to set `socket = "unix:/run/logpress/agent.sock"`, and every
  SDK client then needs `LOGPRESS_ENDPOINT=unix:/run/logpress/agent.sock`.
- `UMask=0007` makes the listening socket group-writable, so the accounts your
  services run as have to be in the `logpress` group. The agent does not chmod
  its socket, so the umask is the whole of the access control.

It also sets `LimitNOFILE=65536`. systemd's soft `RLIMIT_NOFILE` is 1024, and an
open WAL database holds roughly 3 file descriptors, which caps a multi-store
host at about 341 stores. The unit raises the limit so that a fleet's unit files
never need editing for it.

The unit passes `--config /etc/logpress/logpress.toml` and that path **must
exist**: a `--config` naming a missing file is an error rather than a fallback,
which is the point of passing it. Without the flag the same file is third in the
discovery order and a missing one would start the agent on built-in defaults
silently.

## Bumping the version

`version` lives once, in `[workspace.package]` at the repository root. These
places move with it, and the `One version` job in CI fails if they do not:

| where | what |
|---|---|
| `Cargo.toml`, `[workspace.dependencies]` | the `version` on every `logpress-*` entry — what a published crate depends on |
| `sdk/node/package.json` | |
| `sdk/node/package-lock.json` | two fields; `npm version <v>` moves both |
| `sdk/node/otel/package.json` | |
| `sdk/node/otel/package-lock.json` | two fields |
| `client/src-tauri/Cargo.toml` | the desktop app; its own workspace, so it cannot inherit the version |
| `client/package.json` | |
| `client/package-lock.json` | two fields |

```bash
# root Cargo.toml: edit [workspace.package] version and every logpress-* version
# client/src-tauri/Cargo.toml: edit [package] version
(cd sdk/node && npm version 0.1.1 --no-git-tag-version)
(cd sdk/node/otel && npm version 0.1.1 --no-git-tag-version)
(cd client && npm version 0.1.1 --no-git-tag-version)
cargo check --workspace                  # rewrites Cargo.lock
(cd client/src-tauri && cargo check)     # rewrites the app's own Cargo.lock
```

Neither `cargo check` may take `--locked`: both lockfiles record the version
being changed, and `--locked` refuses to rewrite them.

**The npm packages and the desktop app are versioned in lockstep with the
engine.** That is a policy, not a fact of the world: they ship together, and an
`@logpress/node@0.2.0` talking to a `logpress 0.1.0` agent — both published,
neither retractable — is the failure it prevents. If the SDKs are ever meant to
version independently, delete the `One version` job deliberately and say here
what replaces it.

## The minimum Rust version

`rust-version` in the root `Cargo.toml` is the floor, and the `MSRV` job in CI
reads that line and builds with exactly it. `rust-toolchain.toml` pins `stable`
for everything else — development, CI's other jobs and the release builds — so
the floor is what the code must still build on, not what it is built with.
Raising the floor is a one-line change; nothing else needs editing — except the
`Dockerfile`, which pins `ARG RUST_VERSION` to that same number and will not
follow it automatically.

It is a measured number, not a sum of what the dependencies declare — several
of them (`rusqlite`, `libsqlite3-sys`, `tikv-jemallocator`, `httparse`) declare
nothing at all. If you raise it, say in the commit message what would not build
on the old one.

## Placeholders in the release machinery

No value below can be derived from this repository. Each is a real decision
someone has to make.

| where | placeholder | what it should be |
|---|---|---|
| every `Cargo.toml`, `Dockerfile`, `deploy/logpress.service` | `https://github.com/logpress/logpress` | wherever the source is published |
| this file, step 4 | `<REGISTRY>` | the container registry, and the image name under it |
| `.github/workflows/release.yml` | runner labels `ubuntu-22.04`, `ubuntu-22.04-arm`, `macos-15-intel`, `macos-14` | whatever GitHub still offers; a retired label fails the job loudly |
| `Dockerfile` | `ARG RUST_VERSION=1.88.0` | the toolchain you want the image built on |
| `Dockerfile` | uid/gid `10001` | any stable system uid; nothing derives from it |
| `deploy/logpress.service` | `/usr/local/bin/logpress` | wherever your packaging installs the binary |
| `deploy/logpress.service` | `LimitNOFILE=65536` | headroom, not a measurement |
| everywhere | version `0.1.0` | the first real version number |
