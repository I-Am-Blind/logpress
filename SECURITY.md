# Security Policy

## Reporting a vulnerability

**Please do not open a public GitHub issue for a security problem.**

Report it through GitHub's private vulnerability reporting:

> **<https://github.com/logpress/logpress/security/advisories/new>**

That opens a thread only the maintainers can see, and it is the one channel:
there is no security mailing list and no PGP key. A GitHub account is all it
needs. If the link does not open a form, private reporting has been turned off
by accident — open a public issue saying only that, with no details, and we
will turn it back on.

Please include:

- what you did and what happened,
- the commit or version you were running,
- a proof of concept if you have one, and
- your assessment of the impact.

You should get an acknowledgement within **5 business days**. We will tell you
what we think the severity is, and keep you updated while a fix is prepared. If
you would like credit in the release notes, say so and give us the name you
want used.

Please give us a reasonable window to ship a fix before disclosing publicly.
90 days is the default expectation; if the issue is already being exploited,
tell us and we will move faster.

## Supported versions

logpress is pre-1.0. There is no long-term support branch and no backporting: a
fix lands on `main` and ships in the next release.

| Version | Supported |
|---|---|
| The newest release on crates.io | Yes |
| `main` | Yes — fixes land here first |
| Any earlier release | No — upgrade to the newest |

Report against either supported version. Say which build you were running:
`logpress --version` prints the commit it was built from, and that is what tells
us whether the problem is already fixed.

## Scope: what logpress does and does not protect

This section is deliberately blunt, because the threat model is easy to get
wrong from the outside.

**Nothing logpress carries is encrypted in transit, and most of what it ingests
it ingests without authentication.** It is designed to run on a single trusted
host, next to the application whose logs it is collecting. It is not a
multi-tenant service and it is not hardened against a hostile local user.

Two paths are exceptions, and both authenticate rather than authorize — there is
still no user model and no per-tenant view:

- the **query API**, with a single bearer token, which refuses to bind a network
  address without one;
- **forwarding between instances**, with a per-sender credential and a nonce
  challenge, from protocol version 5. A collector refuses to bind a network
  ingest address until at least one credential exists, and refuses a forwarder
  that cannot prove which one it holds.

Specifically, as of today:

- **Ingest is a Unix domain socket** (default `/tmp/logpress.sock`, override
  with `--socket` / `LOGPRESS_SOCKET`). Any process on the host that can open
  that socket can write log records into the store, register templates, and
  consume agent resources. There is no credential, no handshake, and no
  per-client identity. Socket file permissions are whatever the process umask
  produces; the agent does not set them explicitly. If the host has untrusted
  local users, put the socket in a directory you control with restrictive
  permissions rather than in world-writable `/tmp`.
- **No network listener is opened by default.** With the default configuration
  the agent binds a Unix socket only, so it is not reachable off-box unless you
  deliberately proxy it.

  A TCP listener can be requested explicitly — `--socket tcp:host:port` — and it
  serves two kinds of peer with two different answers:

  - a **forwarder** (another logpress instance sending sealed blocks) must
    authenticate. The agent refuses to bind the address at all until at least
    one credential exists, because with none every forwarder would be turned
    away and the open port would say otherwise.
  - an **SDK client** is refused. `LOG_BATCH` and the two registration frames
    that precede it are rejected on a network endpoint and the connection is
    closed, because nothing in the SDK protocol can authenticate and an accepted
    write would have let any peer that reached the port store records under any
    service name it chose. The Unix socket keeps that path. Point an SDK at the
    agent on its own host and let that agent forward.

  The agent logs a warning at startup when it binds a TCP address other than
  loopback: nothing is encrypted in transit, whatever else it is. Do not expose
  it beyond a trusted network.

- **The agent's probe port is unauthenticated, and off by default.**
  `server.probe_listen = "tcp:127.0.0.1:9110"`, or `--probe-listen` /
  `LOGPRESS_PROBE_LISTEN`, serves `GET /healthz`, `/readyz` and `/metrics` for
  the ingest process itself; unset, nothing is bound. There is no credential on it and it does not inherit the
  query API's, which belongs to a different process. That is a decision rather
  than an omission — a liveness probe that can fail on a rotated token turns a
  credential rotation into a restart loop on a healthy agent, which is the same
  argument the query API's own `/healthz` exemption below is made on — but it
  means the port is a disclosure, so it is worth being exact about what it
  discloses:

  - the build version, the process's uptime, two counters describing whether
    the writer thread is answering, whether the store is currently refusing
    writes, and the free space on the filesystem holding `server.data_dir`;
  - **not** the store's figures. Nothing on this port reads `meta.db`, so it
    says nothing about how much a fleet logs, what it logs, or what `[capture]`
    deleted. Those are on the query API's `/metrics`, behind its token.

  Bind it to loopback or to the interface your supervisor is on, and put it
  behind the same reverse proxy as everything else if it has to leave the host.
  It takes no body, answers only `GET`, and reads four atomics and one
  `statvfs`, so a caller cannot ask it to do work — but it is still an open port
  and it warns at startup when the address is not loopback.

- **Forwarding between instances is authenticated.** `logpress auth add` mints a
  `sender_id` and a 256-bit secret on the receiving collector and prints both
  once. What the collector stores is neither the secret nor anything a proof can
  be made from — see `crates/auth/src/lib.rs` — so a copy of its `meta.db`
  does not, on its own, hand over working credentials.

  What that credential is and is not:

  - The secret **never crosses the wire**. The collector sends a one-time nonce
    and the sender answers with a proof over it, so a recording of one handshake
    is worthless against the next connection. This matters because there is no
    TLS: a bearer token in the clear would be owned forever by anyone watching.
  - It is read from a file (`forward.secret_file`), not from the config file or
    the command line, for the same reason the query token is. `chmod 600` it;
    the agent does not set its permissions.
  - The proof is compared in constant time.
  - A recorded proof and a copy of `meta.db` are worth more together than
    either is apart, and that is a property of the SCRAM shape rather than of
    this implementation. `stored_key` alone cannot make a proof; a recorded
    proof alone is bound to a nonce that will not repeat. But `stored_key`
    unmasks a recorded proof back into `client_key`, and `client_key` makes
    proofs for ever. One of those two halves is on the wire whenever the hop is
    not tunnelled, which is one more thing a tunnel is buying.
  - Many credentials may be active at once, so rotation needs no downtime, and
    `logpress auth revoke` refuses one from its next connection onward.
  - It authenticates **which credential a connection holds**, and nothing more.
    `forwarder_id`, `origin_host`, `origin_attrs` and `services` all remain
    claims the receiver records and does not check; `docs/WIRE.md` says so at
    each point. There is no tenancy.
  - **There is no TLS.** The proof is safe in the clear by construction; the
    log records in the blocks that follow it are not, and neither are the
    template, key and dictionary tables that travel ahead of each block on the
    same connection so the receiver can resolve its ids. A block on the wire is
    compressed, and compression is not encryption. Run the hop over a private
    network or a tunnel. That is the supported deployment, not a workaround:
    `docs/TOPOLOGY.md` § *Encrypting the hop* is the configuration for both
    ends, and `docs/DEFERRED.md` records why the answer is a tunnel rather than
    a TLS stack in this binary, and what would reopen that.
  - **Nothing authenticates the collector to the forwarder.** The sender checks
    the protocol version, that a challenge arrived, and that the capability
    frame carries a mode it can send and a resume point. It checks nothing
    about *who* answered. Anything that can occupy the collector's address
    issues its own nonce, accepts whatever proof comes back, and receives the
    blocks — with the tables needed to render them. It cannot turn that into a
    credential against the real collector, but the resume point it names is
    believed: every queued block at or below it is dropped, and the forwarder
    never re-reads blocks from local storage. So the records are read *and* the
    central copy is silently short, while every agent's own store is untouched.
    A tunnel closes this, because the peer is named by key. A TLS terminator in
    front of the collector does not — and cannot even carry the traffic, since
    the agent is not a TLS client and nothing on the agent host would open the
    session.
- **Query is a local CLI** reading the SQLite files under the data directory
  (default `./logpress-data`, override with `--data` / `LOGPRESS_DATA`).
  Access control is filesystem access control. There is no user model and no
  row-level filtering.
- **The query API authenticates too, with a different credential.** It is off
  the network by default: `[query] listen` is a Unix socket, where filesystem
  permissions are the access control, exactly as for ingest. Pointing it at a
  `tcp:` address requires `[query] auth_token_file`, and the agent **refuses to
  start** without it rather than serving the whole stored corpus to anything
  that can reach the port.

  What that token is and is not:

  - It is one shared read token. There are no users, no roles and no tenants —
    `docs/DEFERRED.md` binds those out — so anyone holding it can read
    everything in the store.
  - It is read from a file, not from the config file or the command line, so it
    does not land in a committed `logpress.toml` and does not appear in `ps`.
  - **`logpress auth token` mints it**, from the same OS randomness as a
    forwarding credential: 256 bits, written mode `0600`, and refused rather
    than overwritten if the file already exists. A token the operator wrote by
    hand still works, so the strength of a token in the field is the operator's
    to choose — the command exists so that choosing well is the easy path
    rather than an instruction in a document.
  - Unlike a forwarding credential, **the token is stored in the clear**, and it
    has to be. This is a bearer scheme: the string a client sends is the same
    bytes the server compares against, so there is no verifier to keep instead.
    The file *is* the credential, and anyone who can read it holds the whole
    corpus. `chmod 600` anything you wrote yourself; the mint command creates
    the file that way.
  - It is compared in constant time, so a wrong guess reveals nothing about how
    much of it was right.
  - **A wrong guess is not free.** Failed attempts are counted against the peer
    address, and past three the next attempt from that address waits on a delay
    that doubles to a cap of eight seconds; one success clears the address. A
    delay and never a lockout, so nobody can lock an operator out of their own
    logs from — or through — their address, which behind the reverse proxy this
    API is documented to run behind would be every client at once. A `unix:`
    endpoint is not throttled, on the same reasoning that lets it carry no token
    at all. `docs/QUERY-API.md` has the schedule.
  - **`GET /healthz` is exempt from the token**, and it is the only route that
    is. Its body is a fixed string and its handler touches no file, so it
    discloses nothing the TCP handshake did not; the alternative was a
    Kubernetes liveness probe carrying the token as a literal value in a pod
    spec, which is the one place this whole design says a credential must not
    go, and a liveness probe that can fail on a credential turns a rotated token
    into a restart loop on a healthy process. `/readyz` names a data directory
    and `/metrics` reports the corpus's figures, so both keep the token.
  - **There is no TLS.** The token crosses the wire in a header, so on anything
    but a loopback or a private link, put the query API behind a reverse proxy
    that terminates TLS. That is the supported deployment, not a workaround,
    and unlike the forwarding hop it needs nothing on the client side: the
    client is an ordinary HTTP client and already speaks TLS.
    `docs/TOPOLOGY.md` § *Encrypting the hop* has the nginx configuration.
  - **The refusal above keys on the listen address, not on what is in front of
    it.** A `unix:` listener with no `auth_token_file` is accepted, because
    filesystem permissions are the access control — and a reverse proxy on a
    public port in front of that socket serves the whole corpus to anything
    that reaches the proxy. Nothing in the agent can see that it is there. Set
    the token whenever something other than a local process can reach the API.

  A query is bounded in two ways so that reaching the port is not the same as
  owning the machine: `[query] max_concurrent` caps how many run at once, and
  `[query] max_blocks_scanned` refuses a query whose time range covers more
  blocks than that. Neither is a substitute for keeping the port off the
  internet, and neither bounds a caller that never gets past the credential —
  `[query] max_connections` and the throttle above are what do.
- **Data at rest is not encrypted.** Blocks are compressed, which is not
  encryption. Anything your application logs — tokens, PII, request bodies —
  is recoverable byte-for-byte from the store, by design: the codec's core
  guarantee is exact reconstruction of the original text. Redact at the call
  site; the agent will not do it for you.
- **Template text is derived from log content.** Mined templates and dictionary
  entries are stored in `meta.db` and can contain fragments of logged data.

Given that, the following are **in scope** for a security report:

- memory-safety bugs, panics, or unbounded allocation reachable from the wire
  protocol or from a malformed/corrupt block on disk (a peer-supplied length
  that is not bounded before it is allocated against, for example),
- a decode path that can be made to read or emit data from another block,
  another day file, or outside the data directory,
- path traversal or symlink attacks via the data directory or socket path,
- a crash or hang that a single malformed frame can inflict on the whole agent
  rather than only on its own connection,
- data loss or silent corruption of ACKed data,
- accidental disclosure of secrets by the tooling itself (a benchmark script
  logging credentials, for instance).

The following are **out of scope**, because they are the documented design:

- "any local process can write logs" — yes; the socket is the trust boundary,
- "the store contains the secrets my app logged" — yes; redact before logging,
- "the query API has one shared token and no user accounts" — yes; one read
  token is the whole model, and RBAC is bound out in `docs/DEFERRED.md`,
- "the query token is stored in the clear in the file the server reads" — yes;
  it is a bearer token, so the file and the credential are the same bytes and
  there is no verifier form to keep instead. `chmod 600` is the control, and
  `logpress auth token` creates the file that way,
- "`GET /healthz` answers without the token" — yes; a fixed string from a
  handler that reads nothing, exempted deliberately so a liveness probe does not
  need a credential in a manifest. `/readyz` and `/metrics` are not exempt,
- "the agent's `--probe-listen` port has no credential at all" — yes; it is off
  unless you ask for it, it discloses the version, the uptime, whether the
  writer is answering and the free space on one directory, and it reads nothing
  out of the store. The scope note above says what to do with it,
- "an authenticated forwarder can still declare any `origin_host` it likes" —
  yes; the credential names the connection, not the data in it, and
  `docs/WIRE.md` § *Authentication* says which identities remain claims,
- "forwarded blocks cross the network unencrypted" — yes; there is no TLS on any
  logpress path, and the hop belongs on a private network or in a tunnel.
  `docs/TOPOLOGY.md` § *Encrypting the hop* is the configuration and
  `docs/DEFERRED.md` is the decision,
- "a machine in the middle can pose as the collector and take the fleet's
  blocks" — yes, on a hop that is not tunnelled; the forwarder proves who it is
  and checks nothing about who answered, which is the same sentence as the one
  above and the reason the answer is a tunnel and not a terminator,
- "the query token is sent in a header in the clear" — yes; terminate TLS at
  a reverse proxy in front of it,
- denial of service by a local process that could equally fill the disk or
  exhaust CPU by other means,
- findings against the benchmark harness under `bench/signoz-selfhost/`, which
  brings up third-party containers bound to loopback for measurement only and
  is not part of the shipped product.

If any of that changes — a new network listener, a second credential, a
per-user view — this document changes with it, in the same pull request.
