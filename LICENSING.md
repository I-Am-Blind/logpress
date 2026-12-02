# Licensing

This repository is not under a single licence. The engine is copyleft, the
client libraries you link into your own code are permissive, and a handful of
test fixtures belong to someone else. This file says which is which, by path,
so nothing has to be inferred from prose.

`LICENSE` at the root is the project's default licence and covers everything
not listed under an exception below.

## By path

| Path | Licence | Why |
|---|---|---|
| everything not listed below | **AGPL-3.0-only** | the project default |
| `crates/codec/` | **AGPL-3.0-only** | engine; ships [`crates/codec/LICENSE`](crates/codec/LICENSE) |
| `crates/agent/` | **AGPL-3.0-only** | engine; ships [`crates/agent/LICENSE`](crates/agent/LICENSE) |
| `client/` | **AGPL-3.0-only** | an end-user application, not a library |
| `bench/`, `docs/`, `scripts/` | **AGPL-3.0-only** | project default |
| `sdk/node/` | **Apache-2.0** | client library; ships [`sdk/node/LICENSE`](sdk/node/LICENSE) |
| `sdk/node/otel/` | **Apache-2.0** | client library; ships [`sdk/node/otel/LICENSE`](sdk/node/otel/LICENSE) |
| `crates/codec/tests/data/*.log` | **CC BY 4.0** | third party; see [`NOTICE`](NOTICE) |

Published artefacts carry their own copy of the text that covers them: the
`logpress-codec` and `logpress-agent` crates each ship the AGPL, and the
`@logpress/node` and `@logpress/otel` npm packages each ship Apache-2.0.

## Why the split

The engine is AGPL because that is the point: self-host and modify it freely,
but offer a modified version to others over a network and the modified source
has to be published too.

The client libraries are Apache-2.0 because **a library you link into your own
application must not put your application's licence in question.** That is the
whole reason for the carve-out, and it is why the boundary falls where it does
rather than anywhere else. Every comparable project draws it the same way --
MongoDB, Elastic, ClickHouse, Redis, Grafana, MinIO, Neo4j and Sentry all ship
permissive client SDKs against a copyleft or source-available server, and there
is no counterexample.

The split is clean for a specific, checkable reason rather than by assertion:
**`sdk/node` talks to the agent over a Unix socket and links nothing.** It has
zero runtime dependencies and reimplements the wire protocol independently. The
FSF's own boundary test is that "pipes, sockets and command-line arguments are
communication mechanisms normally used between two separate programs", and this
is that. Nothing in the SDK is a derivative work of the engine.

Two consequences worth stating plainly, because both are load-bearing:

- **If an SDK ever links `logpress-codec` directly, the Apache claim over the
  linking code fails.** `client/README.md` floats exactly this idea -- linking
  the codec and reading blocks over HTTP range requests. That would move the
  boundary from a socket to a link, and this file would have to change with it.
- **`client/` is AGPL even though it also talks over a socket.** The Apache
  carve-out is not "anything that uses a socket"; it is "a library whose licence
  would otherwise reach into your application". The desktop client is an
  application in its own right. Nobody links it, so nobody needs the exemption.

One thing that looks like a problem and is not: `sdk/node/test/protocol-parity.test.mjs`
reads `crates/wire/src/proto.rs` at test time, so an Apache-licensed test file
reads AGPL source. It never ships -- the published tarball contains only
`dist/`, `README.md`, `package.json` and `LICENSE`.

## Contributing

Inbound licensing is not settled yet and `CONTRIBUTING.md` does not currently
state it. Until it does, treat a contribution as arriving under the licence of
the path it touches, per the table above.
