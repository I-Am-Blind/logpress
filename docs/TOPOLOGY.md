# How to deploy this

Run one process. Add a second only when ingest CPU says you have to.

This page says why, and why the three other obvious shapes are worse — two of
them fatally, the third only early. Every number in it comes from a file in
[`../bench/results/`](../bench/results/), and every one was measured on one
machine — macOS on arm64, a laptop. Read them as the shape of the answer, not as
a capacity plan for your hardware.

## Start with the arithmetic

Thirty days of retention is the default (`retention.max_age_days`). Thirty days
is 2,592,000 seconds, so the disk a deployment needs is just the event rate
times that times the bytes an event costs.

The bytes an event costs is the part that varies, so here are two measured ends
of it rather than one number:

- **6.8 bytes** an event. 400,000 events in 2,713,327 stored bytes, on a
  generated service workload where every request carries a trace id
  ([`trace-capture.json`](../bench/results/trace-capture.json), the
  `trace_coverage: 1.0` row, unfiltered).
- **37.6 bytes** an event. 11,351,504 events in 427,083,495 stored bytes, on the
  thirty-day corpus ([`corpus30.json`](../bench/results/corpus30.json)). That
  corpus is built to be ugly: a third of its lines carry a stack trace, 5% are
  malformed, and it holds 1,470,084 distinct trace ids.

For scale, five real production corpora — 44,232,227 lines in 172,883,968 bytes
— come to 3.9 bytes a line
([`real-datasets.json`](../bench/results/real-datasets.json)). None of them
carry trace ids.

Sizes below are decimal: GB is 10⁹ bytes, TB is 10¹².

| deployment | services | events/sec | 30 days at 6.8 B | 30 days at 37.6 B |
|---|---:|---:|---:|---:|
| small startup | 20 | 2,000 | 35 GB | 195 GB |
| mid-size SaaS | 100 | 20,000 | 353 GB | 2.0 TB |
| large SaaS | 500 | 100,000 | 1.8 TB | 9.8 TB |
| enterprise | 2,000 | 500,000 | 8.8 TB | 49 TB |

Three of those four rows fit on one disk you can buy today, at either end of the
range. Only the last row at the ugly end needs an array.

**So disk is not what decides the shape.** The two things that do are ingest CPU
and how much one failure takes out.

## What runs out first

| path | events/sec | measured in |
|---|---:|---|
| plain text, `ingest-file` | 130,434 *(dated — see below)* | [`storage-5gb.json`](../bench/results/storage-5gb.json) |
| OTLP, stock OpenTelemetry Node SDK | 165,000–173,000 | [`otlp-node-sdk.json`](../bench/results/otlp-node-sdk.json) |
| OTLP, batch raised to 32,768 | 244,443 | [`otlp-durability-throughput.json`](../bench/results/otlp-durability-throughput.json) |
| the SDK wire protocol, to fsync | ~1,008,078 | [`storage-sdk-path.json`](../bench/results/storage-sdk-path.json) |

The `ingest-file` row is **dated and left in place deliberately.** Its source
file is a faithful record of its own run, and that run predates `9e865d7`, which
brought threading to the ingest path — measured since at 1.82 to 2.92 cores
against the 1.00 that reading was taken at. So the number is almost certainly low
and is not re-quotable as current. It stays because the table's purpose is the
*relative* cost of the four paths, which is unchanged, and deleting the slowest
row would flatter the comparison. Re-measure before quoting it on its own.

This is worth naming as a pattern, because it defeats the rule this repository
otherwise follows. "Cite the file, never copy the number" protects against
copy-drift — a figure that rots because someone transcribed it. It does nothing
about source-drift, where the citation stays honest and the *source* goes stale
underneath it. A checker that verifies the number matches the file passes this
row. Nothing catches it but a date.

An OTLP 200 means the batch is on disk, so the OTLP figure moves with the
exporter's batch size. At OpenTelemetry's own default batch of 512 it is 74,066
events a second. The 244,443 reading is what a large batch reaches.

Line that up against the table above. One process covers the first three rows on
any path — though the third, 100,000 events a second against an OTLP ceiling of
165,000, is 60% of capacity with no room for a burst, so that is where you would
start watching it. The 500,000 events/sec row is past what OTLP reached here and
inside what the native protocol reached. **That is the point where a second box
starts to be about arithmetic rather than taste**, and it is a long way past
where most deployments are.

Memory is not a constraint at any of these rates: 6.6 MB of footprint at 100
events/sec and 66 MB at 50,000
([`memory.json`](../bench/results/memory.json)). What the agent holds is the
block it is filling, and `storage.block_events` is a hard bound on it.

## The four shapes

### 1. One collector — the recommendation

Services send OTLP to one `logpress collector`. It writes one store. You query
that store.

Nothing needs to be true for this to work except that one machine can keep up,
and the table above says it can up to somewhere around a quarter of a million
events a second over OTLP.

**Say the cost out loud: one process is one failure domain.** While it is down,
whatever is sent to it is on the floor. Two things soften that and neither
removes it. If your services send through an OpenTelemetry Collector, its own
queue holds a window. If your hosts run agents with `forward.upstream`, each one
keeps its own full copy locally and it is the *central* copy that has the gap —
though forwarding is shipping and not replication, so nothing re-offers a block
that was already dropped. Blast radius, not disk, is the honest reason to split
later.

Grafana Loki offers the same progression — a single binary first, then a split
into read and write paths, then microservices — and its documentation points
small and medium deployments at the single binary. We do not know what fraction
of Loki users ever leave that mode, and neither does anything in this repository,
so that is offered as prior art and not as evidence.

### 2. A sidecar next to every pod — this cannot work

Three reasons, and the second is the one that ends the argument.

**Its store dies when the pod does.** The default retention is 30 days. A pod
that lives for hours cannot hold 30 days of anything. You would need to ship
every sidecar's data somewhere before it goes, which means you have a collector
anyway — and then the sidecar is a relay, which is shape 3.

**A trace crosses services, so no sidecar ever sees a whole one.** This is not a
tuning problem. It is what a trace is. `logpress waterfall` rebuilds one request
from its spans and its log lines, and `capture.trace_context` puts back the lines
of a request that failed — both of them need every span of that trace in one
store, and a sidecar has one service's share of it. Trace capture ships today, so
this is a cost you would pay now and not later.

**Finding a trace turns into a broadcast.** You cannot know in advance which pods
touched a given trace, so you have to ask all of them. Compare what one process
does today: each block carries a small filter over the trace ids in it, and a
lookup reads the filters and fetches only the blocks that survive. On the
thirty-day corpus that is a median of one block decoded out of 44, 9.2 MiB
decompressed, 82.2 ms
([`codec-bloom-minutes.json`](../bench/results/codec-bloom-minutes.json)). The
other 43 blocks are never read. A broadcast reads everything, everywhere, every
time.

One argument against sidecars that does **not** hold, recorded so nobody makes
it: that many small streams compress worse than one large one. They do —
10,000-event blocks store 31.5% more than 262,144-event ones — but compaction
takes essentially all of it back, to +0.2%
([`compaction.json`](../bench/results/compaction.json)). Memory is not an
objection either, at 6.6 MB an agent. The three reasons above are the reasons.

### 3. An agent on every machine, holding the data — half right

One agent per node, and you query the nodes. This fixes the lifetime problem: a
machine outlives a pod, so 30 days of retention is at least possible.

It fixes neither of the other two. A node still sees only the spans of the
services that happen to run on it, so it never holds a whole trace. And you
still cannot know which nodes a trace touched, so finding one is still a
broadcast — now to hundreds of machines instead of thousands of pods.

As a **relay** it is right, and it is what this project already does. Set
`forward.upstream` and the agent keeps everything locally *and* offers each
sealed block to a central collector. The local copy exists so that a collector
that is down, slow or refusing cannot lose data or stall ingest. It is a buffer,
not the thing you query. [`ARCHITECTURE.md`](ARCHITECTURE.md) has the invariants
that hop rests on, including the one that matters most: every id in a block
belongs to the store that minted it, so a collector re-interns all of them rather
than reading a foreign block against its own tables.

### 4. Several collectors from day one — premature

Not wrong the way the other two are. Just early.

You take on the routing problem, a credential per sender, the transport problem
below, and N separate stores to query, in order to solve a disk problem the first
table says you do not have. There is no cross-store query: `logpress query` reads one data
directory, and every instance answers only for what it holds. N shards means N
answers to combine yourself.

Do it when ingest demands it. Not before.

## When you do have to shard

The hard part of sharding a trace store is making sure every span of one trace
lands on the same shard. That primitive already exists and is not ours: the
OpenTelemetry Collector's `loadbalancing` exporter, with `routing_key: traceID`.

Four things to know before relying on it, all from the exporter's own README:

- Its stability is **beta for traces and logs**, alpha for metrics.
- `traceID` is supported for both spans and logs, which is exactly the guarantee
  a trace store needs.
- **It is not the default for logs.** The default routing key for logs is
  `service`, so `traceID` has to be set explicitly. Left at the default, a
  trace's spans and its log lines can land on different shards.
- Log records with no trace id are spread across backends at random. That is
  harmless — a line with no trace has no trace to be reunited with — but it does
  mean a query scoped to one service still has to ask every shard.

## What authenticates between agents, and what still does not

**Scale-out is still private-network-only, but no longer because nobody is
checked.**

The query API takes a single bearer token from `query.auth_token_file` and
refuses to bind a TCP address without one, because a query returns every stored
line.

The forwarding path now authenticates too, from protocol version 5. Every
forwarder holds a credential minted by the collector with `logpress auth add`,
and proves it against a one-time challenge before the collector will accept a
block or even tell it how much it has stored. A collector refuses to bind a
network ingest address until at least one credential exists. Rotation is adding a
second credential and revoking the first; there is no downtime and no shared
secret across the fleet.

A collector's TCP port also **refuses an SDK record write outright**. The
forwarding credential never covered `LOG_BATCH`, and until it was refused,
anything that could reach the port could store records under any service name and
host it chose. The Unix socket keeps that path, because a Unix socket is the
trusted-host assumption it rests on; a network endpoint is not. An SDK on another
machine writes to its own host's agent and that agent forwards, which is the
topology this page has always described.

Three things that has **not** fixed, and they are what keeps this on a private
network:

- **There is no TLS anywhere.** The proof is safe in the clear by construction —
  it is a nonce response, not a token — but the log records in the blocks after
  it are not. Tunnel the hop; [*Encrypting the hop*](#encrypting-the-hop) below
  is the configuration for both ends.
- **Nothing authenticates the collector to the agent.** The forwarder proves
  who *it* is and checks nothing about who answered, so anything occupying the
  collector's address can issue its own challenge, accept whatever proof comes
  back, and receive the fleet's blocks. Same section; it is the difference
  between a tunnel and a proxy.
- **The identity in the data is still a claim.** The credential names the
  connection, not the block. `origin_host`, `origin_attrs`, `services` and
  `forwarder_id` are all values the sender chose, and `forwarder.rs` says so
  where the frame is built: a receiver may record them and must not treat them
  as authenticated.

So: put the collectors and the agents on a link only they can reach, and put the
query API behind a proxy that terminates TLS. That is the supported deployment
rather than a workaround, and the next section is the recipe for it — real
configuration for both ends rather than the instruction on its own.
[`../SECURITY.md`](../SECURITY.md) is the full position, and
[`WIRE.md`](WIRE.md) § *Authentication* is the normative exchange.

## Encrypting the hop

The agent terminates no TLS of its own and the supported answer is a tunnel.
This section is the recipe: configuration for both ends, what each option buys,
and what it does not.

Read it as a deferral rather than a refusal. `docs/DEFERRED.md` holds the
decision and the one piece of evidence against it, which is that OpenObserve
shipped an in-process TLS listener after its users objected to being made to run
a proxy for it.

### The two links are not alike

**The forwarding hop's client is the logpress agent, and it speaks no TLS.** So
a terminator placed in front of the collector has nothing on the other end to
talk to. Whatever sits in front of the collector, something on the *agent* host
has to originate TLS — a second proxy, or a TLS stack in the agent itself. That
asymmetry is the whole of why the recommendation here is a tunnel and not the
reverse proxy the query API gets.

**The query API's client is an ordinary HTTP client** — `curl`, a dashboard, a
browser — which already speaks TLS. A terminator in front of it is the plain
shape, needs nothing on the client side, and supplies the rate limiting, the
access logging and the second credential the API deliberately does not have.
[`QUERY-API.md`](QUERY-API.md) is its reference; the nginx block is at the end
of this section.

### What each option buys, and what it does not

Three facts, each checked against the code rather than assumed.

**The credential is already safe in the clear, and TLS was never what protected
it.** `crates/auth/src/lib.rs` splits the credential the way PostgreSQL's
SCRAM-SHA-256 does: the collector sends a one-time nonce, the sender returns
`client_key XOR HMAC-SHA256(stored_key, nonce)`, and the secret itself never
crosses the wire. A recorded handshake replays nothing, because the nonce does
not repeat. Confidentiality of the *records* is the whole of what encryption
would add here.

**The records do not have that property, by design.** A block on the wire is
zstd-compressed, and compression is not encryption. Worse for an eavesdropper's
purposes, `forwarder.rs::write_item` sends `TEMPLATE_SYNC`, `KEY_SYNC` and
`GDICT_SYNC` ahead of each block on the same connection, because the receiver
cannot resolve the block's ids without them — so the connection carries both the
block and the tables needed to read it. Everything an application logged comes
back byte-for-byte, which is the same guarantee that makes the codec worth
having.

**Nothing authenticates the collector to the agent.** Trace the sender's checks
in `forwarder.rs`: it requires `protocol_version >= 5`, requires that a nonce
arrived, sends its proof, then requires that the second `SERVER_HELLO` carries a
mode it can send and a resume point. Not one of those says anything about *who*
answered. A machine that can occupy the collector's address issues its own
nonce, accepts whatever proof comes back without checking it, answers with
`modes = reseal` and a resume point, and receives the fleet's blocks.

Two consequences, and the second is the one people miss:

- it reads the records, and the tables to render them; and
- the resume point it names is believed. `pending.retain(|o| o.block_seq >
  resume_after)` drops every queued block at or below it, and the forwarder
  never re-reads blocks from local storage. So an impostor answering with a high
  mark makes the fleet discard its send queue.

The events stay in each agent's own store and stay queryable there. What goes is
the *central* copy, silently, which is precisely the best-effort property
[`CONFIGURATION.md`](CONFIGURATION.md#what-best-effort-means-precisely) already
spells out.

It does not hand over a reusable credential: a proof is bound to the nonce
issued for it, so a captured one replays against nothing. Two sharper edges are
worth naming anyway, because both are closed by the same tunnel. A *relaying*
impostor can pass the real collector's nonce through and the agent's answer
back, and be the agent for as long as it holds that connection open. And
`stored_key` — what a collector keeps in `meta.db` — unmasks a captured proof
back into `client_key`, which makes proofs for ever, so a recorded handshake and
a leaked `meta.db` are worth more together than either is apart.

| | private address only | tunnel | terminator at the collector only |
|---|---|---|---|
| records confidential on the wire | no | yes | **no — the agent cannot open the connection at all** |
| collector authenticated to the agent | no | yes, by key | no |
| credential safe | yes, already | yes | yes |
| certificates to rotate | none | none | two, plus a CA |

The third column is not a weaker option. It is a non-working one, unless a
proxy on the agent host originates TLS as well — which is the nginx pair below,
and is strictly more moving parts than the tunnel.

### WireGuard, both ends

The recommendation. Keys do not expire, both ends are machines you run, and the
peer is named by public key — which is the server authentication the protocol
does not have.

Generate a keypair on every host:

```bash
umask 077
wg genkey | tee /etc/wireguard/private.key | wg pubkey > /etc/wireguard/public.key
```

On the collector, `/etc/wireguard/wg0.conf` — one `[Peer]` per agent:

```ini
[Interface]
Address    = 10.99.0.1/24
ListenPort = 51820
PrivateKey = <collector private key>

[Peer]
# web-01
PublicKey  = <web-01 public key>
AllowedIPs = 10.99.0.11/32

[Peer]
# web-02
PublicKey  = <web-02 public key>
AllowedIPs = 10.99.0.12/32
```

On `web-01`, `/etc/wireguard/wg0.conf`:

```ini
[Interface]
Address    = 10.99.0.11/32
PrivateKey = <web-01 private key>

[Peer]
PublicKey           = <collector public key>
Endpoint            = collector.example.net:51820
AllowedIPs          = 10.99.0.1/32
PersistentKeepalive = 25
```

```bash
systemctl enable --now wg-quick@wg0
wg show wg0          # "latest handshake" is the thing to look at
```

Three things in there are doing real work:

- **`AllowedIPs` on the agent's `[Peer]` is the server authentication.** It is
  cryptokey routing: traffic to `10.99.0.1` is encrypted to that public key and
  to nothing else, and a packet arriving under any other key is dropped. An
  impostor that does not hold the collector's private key never completes the
  handshake, so the forwarder's TCP connect fails instead of succeeding against
  the wrong machine. That is the hole in the previous section, closed.
- **Only the collector needs a reachable address and an open UDP port.** Agents
  dial out, which is why this works from behind NAT and why there is no inbound
  rule to write on every application host.
- **`PersistentKeepalive` is not optional here.** The forwarder sends nothing
  between sealed blocks. `T_PING` exists in the frame table and the collector
  treats it as a keepalive, but nothing in this build ever sends one, so a quiet
  host emits no bytes at all and a NAT mapping expires under it.

Then the collector's `logpress.toml`:

```toml
[server]
socket   = "tcp:10.99.0.1:4317"       # the tunnel address, not 0.0.0.0
data_dir = "/var/lib/logpress-collector"
```

and `web-01`'s:

```toml
[forward]
upstream    = "tcp:10.99.0.1:4317"
sender_id   = "4f2a9c01d7b3e850"              # public; from `logpress auth add`
secret_file = "/etc/logpress/forward.secret"  # chmod 600
```

**Bind the tunnel address, not `0.0.0.0`.** On `0.0.0.0` the port also exists on
every other interface the host has, and the tunnel has bought nothing on those.
The startup warning fires either way — `Endpoint::is_off_machine` is true of
every `tcp:` endpoint but loopback, and the agent does not try to reason about
which addresses are private — so the warning is not the check. The bind address
is.

**The tunnel does not replace the credential and does not want to.** The tunnel
says which *machine*; `logpress auth add` says which *sender*, which is what
survives a host being rebuilt and what `logpress auth revoke` acts on. Run both.
`logpress collector` still refuses to bind a `tcp:` address until at least one
credential exists.

The query API can ride the same tunnel instead of a proxy, and then the token
crosses the tunnel rather than the internet:

```toml
[query]
listen          = "tcp:10.99.0.1:9000"
auth_token_file = "/etc/logpress/query.token"
```

Startup still refuses a `tcp:` listen without the token file. The tunnel does not
change that and should not: it bounds who can reach the port, not who may read
the corpus.

**How it fails, and how to tell which failure it is.** No `latest handshake` in
`wg show` means UDP 51820 is not getting through, and nothing above the tunnel
will work. With the tunnel down the forwarder logs `cannot forward to
tcp:10.99.0.1:4317` once per connection — not once per attempt — and retries
with backoff up to `forward.reconnect_max_ms`. That is a different message from
`forward.handshake_timeout_ms` firing, which means it *did* reach something and
that something is not a protocol-version-5 collector.

### nginx, and the catch that decides its shape

**The forwarding protocol is not HTTP, so `proxy_pass` in an `http {}` block
cannot carry it.** `crates/wire/src/proto.rs` frames every message as a
4-byte little-endian length, one flags byte, one type byte, then the payload.
There is no request line and no header block, and after the hello the one
connection carries frames in both directions independently — blocks going out,
acknowledgements coming back — for as long as it lives. It needs the `stream`
module, which proxies TCP and does not look inside.

**And the agent is not a TLS client**, so an `ssl` listener in front of the
collector has nothing to talk to. The nginx recipe is therefore a *pair*: an
originator on every agent host and a terminator at the collector.

On each application host — nginx is the TLS client the agent is not:

```nginx
# /etc/nginx/nginx.conf, at top level: a sibling of `http {}`, not inside it.
stream {
    server {
        listen 127.0.0.1:4317;

        proxy_pass collector.example.net:4317;

        proxy_ssl                     on;
        proxy_ssl_verify              on;    # default is off
        proxy_ssl_trusted_certificate /etc/nginx/tls/ca.crt;
        proxy_ssl_server_name         on;    # default is off; no SNI without it
        proxy_ssl_name                collector.example.net;
        proxy_ssl_protocols           TLSv1.3;

        proxy_timeout 1h;
    }
}
```

```toml
[forward]
upstream = "tcp:127.0.0.1:4317"       # the local nginx, not the collector
```

At the collector:

```nginx
stream {
    server {
        listen 4317 ssl;

        ssl_certificate     /etc/nginx/tls/collector.crt;
        ssl_certificate_key /etc/nginx/tls/collector.key;
        ssl_protocols       TLSv1.3;

        proxy_pass    127.0.0.1:4318;
        proxy_timeout 1h;
    }
}
```

```toml
[server]
socket = "tcp:127.0.0.1:4318"         # reachable only from nginx
```

Four things to know before running it:

- **`proxy_ssl_verify` is `off` by default, and left there this recipe
  authenticates nothing.** It encrypts to whoever answers, which is the
  machine-in-the-middle case with a certificate in it. `proxy_ssl_verify on`
  plus `proxy_ssl_trusted_certificate` are the two lines that make the pair
  equivalent to the tunnel's `AllowedIPs`. `proxy_ssl_server_name on` is what
  sends SNI, without which a collector sharing an address with other TLS
  services is answered for by whichever certificate that address defaults to.
- **`proxy_timeout` is an inactivity timeout and defaults to 10 minutes.** A
  forwarder with nothing to send sends nothing, so a quiet host's connection is
  cut on that timer. Nothing is lost — the forwarder reconnects with backoff and
  resumes from the receiver's mark — but the log fills with reconnects, so set
  it long.
- **The collector now sees nginx's address as the peer, not the agent's**, and
  that is the address its refusals will name. Every security-relevant line the
  collector logs — a failed proof, a forwarder with no usable `sender_id`, an
  SDK write refused on a network endpoint — carries the source it came from, and
  behind this recipe every one of them is the terminator's address. An operator
  watching a burst of refusals cannot tell which agent host is misconfigured, and
  blocking the address in the log blocks the whole fleet. `stream` has
  `proxy_protocol` for the real address; nothing here reads it yet, and the
  tunnel does not have this problem because each peer keeps its own address on
  it.
- **There is a certificate on the expiry treadmill and a CA bundle on every
  agent host.** Public certificates are capped at 200 days today and 47 from
  March 2029 (CA/Browser Forum ballot SC-081v3), so this is recurring work that
  the tunnel does not have. It is why the tunnel is first.

### The query API, which proxies normally

HTTP/1.1, so this is an ordinary `http {}` block. Leave the API on a Unix socket
and let nginx be the only thing that can reach it, which is stronger than
binding `tcp:127.0.0.1`:

```toml
[query]
listen          = "unix:/run/logpress/query.sock"
auth_token_file = "/etc/logpress/query.token"
```

```nginx
http {
    upstream logpress_query {
        server unix:/run/logpress/query.sock;
    }

    server {
        listen              443 ssl;
        server_name         logs.example.com;
        ssl_certificate     /etc/nginx/tls/logs.crt;
        ssl_certificate_key /etc/nginx/tls/logs.key;
        ssl_protocols       TLSv1.2 TLSv1.3;

        location /v1/ {
            proxy_pass         http://logpress_query;
            proxy_http_version 1.1;

            # The answer is streamed: a row is written as soon as it is found,
            # and the response is chunked because a Content-Length would mean
            # holding the first row until the last was known. Buffering here
            # throws away the only latency number this API is shaped around.
            proxy_buffering off;

            # A wide scan outlives the 60s default.
            proxy_read_timeout 300s;
        }
    }
}
```

**Set `auth_token_file` even though a `unix:` listener does not require it.**
The startup refusal keys on the listen address, not on what is in front of it,
so an unauthenticated socket behind a proxy on a public port is an open corpus
and nothing in the agent can see that it is one.

If nginx supplies the credential itself instead —

```nginx
proxy_set_header Authorization "Bearer <token>";
```

— then nginx's own access control *is* the credential, and
`query.cors_allow_origin` must name one origin rather than `*`: under a wildcard,
any page an operator visits reads the whole corpus out of their logged-in
browser. That deployment is exactly the one the key was written against, and
[`CONFIGURATION.md`](CONFIGURATION.md#the-query-api) has the reasoning.

**The OTLP listeners are a third case, and neither authenticates anything.**
`server.otlp_listen` is HTTP/1.1 and proxies like the block above;
`server.otlp_grpc_listen` is HTTP/2 and needs `grpc_pass` with `http2` on the
listener. Since there is no credential on either, the proxy or the tunnel is the
entire access control, not a layer over one.

## What to re-check as the store grows

The per-block trace-id filter is sized for a 1% false-positive rate, and 1% was
chosen against a 44-block store. The waste a filter causes is the rate times the
number of blocks a lookup considers, so it grows with the store while the rate
stays put. A store four or five times larger wants a lower target. The measured
curve and the crossover are in
[`ARCHITECTURE.md`](ARCHITECTURE.md#how-the-trace-filter-scales-with-the-store).

There is no setting for it. It is a constant in `crates/codec/src/block/build.rs`
and changing it means a rebuild, which is worth knowing before a deployment grows
into needing one.
