# 3. One place for every setting

**Status:** accepted
**Affects:** `logpress-config`

## Context

Settings were split three ways: clap flags, `std::env::var` calls scattered
through the modules, and constants written inline at the place they were used.

Two consequences.

There was no answer to "what is this agent actually running with". Answering it
meant reading every module that might call `env::var`, and there was no list of
which ones did.

Most of it could not be set at all. A constant inlined at its use site is not a
setting; it is a number somebody would have to recompile to change.

## Decision

One crate. Every setting is declared exactly once, defaulted where it is
declared, and reachable as `logpress_config::…`.

Precedence is decided in one place and applied in one order — flag, then
environment variable, then file, then default — by building the value in that
order and letting each layer overwrite the last.

## Consequences

**A malformed file is a hard error, and every section is
`deny_unknown_fields`.** Falling back to defaults because a key was misspelled
would reintroduce the problem this crate was built to remove: an agent running
on values nobody chose, with nothing saying so.

**Validation happens at startup, not at first use.** A bad value is reported
when the process starts rather than when the first block seals, because by then
the operator has gone.

**Some validation is machine-dependent**, which is unusual enough to state.
Several settings are a count multiplied by a per-unit cost, so their real value
is a question about the host. See
[ADR 0002](0002-free-space-is-a-diagnosis-not-a-gate.md).

**Everything that reads a setting depends on this crate**, so this crate may
depend on almost nothing: `logpress-codec` and `logpress-wire` only, both of
which are below it. Five items had to move in before that was true — a span-id
budget from `otlp`, a retention check from `store`, a `sender_id` rule from
`auth`, and a connection budget each from the ingest listener and the query
server.

## A naming consequence worth recording

Two of those five were both called `MAX_CONNECTIONS`: 1,024 for the ingest
listener, 819 for the query server. Different numbers, different servers, same
name — which was fine while they lived in different modules and is not fine in
one flat namespace.

They are `INGEST_MAX_CONNECTIONS` and `QUERY_MAX_CONNECTIONS`. The prefix is
not decoration; without it the config surface would offer one `MAX_CONNECTIONS`
and silently mean whichever was re-exported last.
