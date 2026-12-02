# syntax=docker/dockerfile:1
#
# The logpress agent as a container image. Two stages: the builder carries
# the Rust toolchain and a C compiler (rusqlite, zstd and jemalloc all
# compile native code); the runtime carries neither.
#
# Needs BuildKit, for the cache mounts below.
#
#   SOURCE_DATE_EPOCH=$(git log -1 --format=%ct) \
#     docker build --build-arg SOURCE_DATE_EPOCH -t logpress:dev .
#
# crates/version/build.rs stamps LP_BUILD_DATE from SOURCE_DATE_EPOCH and
# falls back to *now* without it, so pass it to keep two builds of one
# commit reproducible.

# The same floor the `msrv` CI job builds with, pinned to the exact patch
# already inside rust:1.88.0-bookworm so nothing downloads at build time.
ARG RUST_VERSION=1.88.0
# One Debian release for both stages, so build-time and runtime glibc match.
ARG DEBIAN_RELEASE=bookworm

FROM rust:${RUST_VERSION}-${DEBIAN_RELEASE} AS builder

# RUSTUP_TOOLCHAIN outranks rust-toolchain.toml's stable pin, the same trick as the msrv job in ci.yml.
ARG RUST_VERSION
ENV RUSTUP_TOOLCHAIN=${RUST_VERSION}

WORKDIR /src
COPY . .

# Declared here since BuildKit knowing the value doesn't mean build.rs sees it.
ARG SOURCE_DATE_EPOCH
ENV SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH}

# --locked builds from Cargo.lock, not whatever resolves today; the binary is
# copied out in this RUN since target/ is a cache mount and won't survive
# the layer otherwise. Not stripped, matching the release tarballs: a stack
# trace is worth more than the megabyte. sharing=locked, not the default
# shared, so two concurrent builds queue instead of racing one target dir.
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/src/target,sharing=locked \
    cargo build --release --locked -p logpress-agent --bin logpress \
    && install -D -m 0755 target/release/logpress /out/logpress

FROM debian:${DEBIAN_RELEASE}-slim AS runtime

# AGPL section 13: a modified logpress run as a network service must point users at the unmodified source. See LICENSING.md.
LABEL org.opencontainers.image.title="logpress" \
      org.opencontainers.image.description="Single-binary telemetry backend: ingest, storage and query" \
      org.opencontainers.image.source="https://github.com/logpress/logpress" \
      org.opencontainers.image.licenses="AGPL-3.0-only"

# A fixed, stable uid, so a data volume written by one build stays readable by the next and by a host bind-mount.
RUN groupadd --system --gid 10001 logpress \
 && useradd --system --uid 10001 --gid logpress \
      --home-dir /var/lib/logpress --shell /usr/sbin/nologin logpress \
 && mkdir -p /var/lib/logpress /etc/logpress \
 && chown logpress:logpress /var/lib/logpress

COPY --from=builder /out/logpress /usr/local/bin/logpress

# LICENSE is the AGPL the agent is under; NOTICE covers the CC-BY test corpora; LICENSING.md is the map.
COPY LICENSE NOTICE LICENSING.md /usr/share/doc/logpress/

# Baked into /etc/logpress/logpress.toml, the bottom of the discovery order
# (docs/CONFIGURATION.md): a mounted file, a LOGPRESS_* variable or a flag
# all override it.
COPY deploy/docker/logpress.toml /etc/logpress/logpress.toml

# The template, so `docker run --entrypoint cat logpress ...` can hand an
# operator every key at its default without a checkout.
COPY logpress.toml.example /usr/share/doc/logpress/

USER logpress
WORKDIR /var/lib/logpress

# meta.db, the per-day block files and the WAL. Mount over it: an anonymous
# volume dies with the container, and default retention is thirty days.
VOLUME ["/var/lib/logpress"]

# Documentation only. 4318 is OTLP/HTTP and 4317 is OTLP/gRPC, both off in
# the baked config and unauthenticated (SECURITY.md). 9110 is the probe
# (/healthz, /readyz, /metrics), on by default here since there's no host
# inside a container to collide with; also unauthenticated, so publish it
# only where your own monitoring can reach.
EXPOSE 4317 4318 9110

# No HEALTHCHECK: debian:bookworm-slim carries no HTTP client (not curl,
# wget, busybox or netcat), and logpress has no subcommand that speaks to
# its own probe, so there is nothing to point a CMD at without adding one.
# Kubernetes needs nothing in the image:
#
#   readinessProbe: { httpGet: { path: /readyz, port: 9110 } }
#   livenessProbe:  { httpGet: { path: /healthz, port: 9110 } }
#
# For a Docker or Compose healthcheck, install a client in a derived image
# and point it at http://localhost:9110/readyz.

# Split so `docker run <image> stats` or `query --since 1h` work without
# repeating the binary path, and read the same /etc/logpress/logpress.toml
# as the agent. `logpress query-server` works the same way as a separate
# process sharing the volume:
#
#   docker run --volumes-from <agent> <image> query-server
#
# Give it a tcp: query.listen and a query.auth_token_file to answer off the
# host; it refuses to bind a network address without one. docs/QUERY-API.md.
ENTRYPOINT ["/usr/local/bin/logpress"]
CMD ["run"]
