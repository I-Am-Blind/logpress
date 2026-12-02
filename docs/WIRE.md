# logpress SDK ↔ agent wire protocol

Version 5. This is the contract between `@logpress/node` and the `logpress` binary,
and — since version 4 — between one `logpress` instance and another. Two
independent implementations depend on it, so it is normative: anything ambiguous
here is a bug in this document.

Version 3 is the SDK's protocol and is still fully served. Version 4 introduced
forwarding; version 5 authenticates it, and a forwarder MUST declare 5 (§
*Authentication*). The SDK path is untouched by both.

> **This protocol is the optional fast path, not the way in.**
>
> The ordinary way to get logs into logpress is **OTLP/HTTP** —
> `server.otlp_listen`, `POST /v1/logs` — which needs no SDK and no application
> change. `bench/results/sdk-wire-value.json` is why: holding the storage engine
> constant and varying only the wire format, the SDK is worth **1.02x** on
> stored bytes across three real corpora, and **0.91x** on OpenStack, where it
> is *worse*. The compression is the columnar block format's, and it asks
> nothing of the application.
>
> What this protocol is still worth is **ingest CPU**, because it skips the
> regex mask and the Drain tree entirely. **The size of that gap is not stated
> here any more, and the pair of numbers this passage used to give — 1,095,843
> events/sec against 130,434 — must not be re-quoted as a ratio.** They were
> taken on different corpora on different days, and the mined half is from
> `bench/results/storage-5gb.json`, 2026-08-18, which predates both the word
> fingerprint and parallel `prepare`. Those two are measured at 1.54x on Spark
> and 4.66x on Thunderbird in
> [`ingest-parallel-prepare.json`](../bench/results/ingest-parallel-prepare.json)
> — which also declines to publish an absolute rate for them and says why. So
> the gap is real, it is smaller than 8.4x, and nothing in the tree currently
> measures both paths on one corpus on one day. Until something does, this is a
> reason to offer the protocol and not a number to put in a table.
>
> Everything above *Tiered forwarding (version 4)* describes that optional path.
> Everything from there down is forwarding between `logpress` instances, which
> is not optional and has no OTLP equivalent.

Design constraints that shaped it:

- **No round trips on the hot path.** The client assigns its own site ids and sends the
  template text once; it does not wait for the agent to reply before using the id. A
  first log call is as cheap as the millionth.
- **No string building at the call site.** A log record is a site id plus raw typed
  argument values. Formatting happens at query time. This is the whole point of the
  deferred-logging design and the thing the SDK overhead benchmark measures.
- **Bidirectional from day one.** The agent will later push config (statement bitsets)
  to connected SDKs. Nothing sends control frames yet, but the framing reserves the
  direction bit and the frame-type range, because retrofitting that later is rework.
- **One protocol for both hops.** Version 4 adds tiered forwarding: a local agent
  seals blocks and hands them to a central instance. That hop is the same framing,
  the same handshake and the same acknowledgement discipline as the SDK hop, and it
  does not care whether the receiver is the user's own box or a hosted service.
  Version 5 adds the credential exchange to the same handshake (§ *Authentication*)
  rather than forking the protocol for it.

## Terminology

Version 4 has two peer relationships, and they use the same words:

| Role | Frame direction bit | Plays the part of |
|---|---|---|
| **SDK client** | 0 (client→agent) | sends HELLO, registrations, `LOG_BATCH` |
| **forwarder** | 0 (client→agent) | a `logpress` instance that sends sealed blocks |
| **agent** | 1 (agent→client) | the local `logpress` serving SDK clients |
| **collector** | 1 (agent→client) | a `logpress` instance that receives blocks |

A forwarder is a *client* of its collector. "Receiver" means agent or collector,
whichever is on the listening end. The direction bit and the frame-type ranges are
assigned by *which end of the socket you are*, not by what kind of process you are.

These are roles, not builds. One binary plays all four: `logpress run` with
`forward.upstream` set is an agent to its SDK clients and a forwarder to its
collector, and `logpress collector` is the same server with different defaults.
Nothing in the protocol distinguishes a central instance from a local one — that
is what "one protocol for both hops" means in practice, and it is why a collector
could itself forward onward without a new frame. What distinguishes them is the
endpoint: a receiver refuses the SDK frames on a network one, so a collector
listening on `tcp:` serves forwarders only. See § *Authentication*.

## Transport

Unix domain socket, default path **`/tmp/logpress.sock`**, overridable with
`LOGPRESS_ENDPOINT` (`unix:/path/to.sock` or `tcp:host:port`). Named pipe on Windows.
One agent per host serves every process on it, so the path does not vary by service;
the service name arrives in HELLO instead. The grammar accepts `tcp:` on this hop
and a receiver refuses it: an SDK's frames are rejected on a network endpoint, so
`tcp:` here reaches only something that is not this agent.
Stream-oriented; frames may be split or coalesced arbitrarily by the transport, so both
sides must buffer until a full frame is available.

Both ends of both hops use the same endpoint grammar — `unix:` and `tcp:` in this
build, plus an in-process `memory:` that exists only so tests of the forwarding
path need no sockets or ports. A bare path means `unix:`. The listening side takes
it from `server.socket`, which is `--socket` on `logpress run` and `--listen` on
`logpress collector`; the sending side takes it from `forward.upstream`. A
`tcp:` endpoint must carry a port.

The forwarding hop is normally `tcp:`, because the collector is on another host. The
protocol does not depend on that: a forwarder MAY connect over a Unix socket, and it
MUST behave identically either way. The transport supplies no confidentiality,
integrity or authentication of its own; see § *Authentication*.

## Framing

```
u32  length      little-endian, byte count of everything after this field
u8   flags       bit0: direction (0 = client→agent, 1 = agent→client)
                 bits1-7: reserved, MUST be 0
u8   type        frame type
u8[] payload     length - 2 bytes
```

Minimum frame length is 2 (the flags and type bytes); maximum is 16 MiB. A declared
length outside that range is a protocol error and the receiver MUST close the
connection rather than allocate against a number the peer chose. The same applies to
any count inside a payload: bound it by the bytes actually remaining before reserving.

A frame of an unknown type MUST be ignored rather than treated as fatal, so the type
space can grow. A frame arriving with the wrong direction bit MUST be ignored.

> That ignore rule is load-bearing for the SDK and actively dangerous for
> forwarding. An agent built before version 4 accepts the connection, ignores every
> `BLOCK` frame (the fall-through arm of the frame dispatch in `serve_conn`), and
> acknowledges nothing — a forwarder pointed at it would lose every byte it sent
> and see no error. The handshake in § *SERVER_HELLO* exists solely to make that
> outcome impossible, and it is the reason a forwarder MUST NOT send a block
> before it has been told, in a frame, what the receiver can do. A forwarder in
> this build also abandons a connection that has not produced a `SERVER_HELLO`
> within `forward.handshake_timeout_ms` (default 10 s), because an old receiver
> answering nothing is indistinguishable from a slow one until a deadline says so.
>
> The same rule is why authentication needed a **protocol version** rather than a
> new frame type: a `0x09 AUTH` sent to a version-4 receiver is ignored exactly as
> a `BLOCK` is, and the receiver then accepts blocks having checked nothing. See §
> *Authentication*.

On Windows the transport is a named pipe at `\\.\pipe\logpress`.

### Frame types, client → agent

| type | name | since | meaning |
|------|------|-------|---------|
| 0x01 | HELLO | 1 | first frame on a connection |
| 0x02 | TEMPLATE_REG | 1 | declare a log call site |
| 0x03 | KEY_REG | 1 | declare an attribute key |
| 0x04 | LOG_BATCH | 1 | a batch of log records |
| 0x05 | BLOCK | 4 | one sealed block, forwarder → collector |
| 0x06 | TEMPLATE_SYNC | 4 | the forwarder's template text for ids its blocks cite |
| 0x07 | KEY_SYNC | 4 | the forwarder's dynamic attribute key names |
| 0x08 | GDICT_SYNC | 4 | the forwarder's global dictionary entries its blocks cite |
| 0x09 | AUTH | 5 | the forwarder's answer to the challenge in `SERVER_HELLO` |
| 0x10 | PING | 1 | keepalive |

### Frame types, agent → client

| type | name | since | meaning |
|------|------|-------|---------|
| 0x81 | ACK | 1 | batches durably fsynced |
| 0x82 | CONTROL | — | reserved for statement bitsets (not implemented) |
| 0x83 | SERVER_HELLO | 4 | the receiver's capabilities; reply to HELLO, and from version 5 also to AUTH |
| 0x84 | BLOCK_ACK | 4 | blocks durably accepted |
| 0x85 | BLOCK_REJECT | 4 | one block refused, with a reason |
| 0x90 | PONG | 1 | keepalive reply |

`0x81 ACK` is **not** reused for blocks. Its payload is a bare little-endian `u64`
that a version-3 client parses positionally, so widening it would break every
deployed SDK. Blocks get their own acknowledgement frame.

> **Not implemented in this tree: keepalives.** A receiver accepts `0x10 PING`
> and does nothing with it; `0x90 PONG` is a named constant that is never
> emitted. A peer must therefore not wait for one. This matters most where §
> *Flow control and backpressure* says a forwarder SHOULD ping an idle
> connection: it cannot yet distinguish a collector stalled inside a reseal from
> a collector that is merely idle.

## Primitive encodings

The integer encodings match the storage codec so the agent can re-encode without
conversion. The **value tags below do not** — they are this protocol's own numbering,
and deliberately differ from `AttrValue::tag()` in the codec. Follow the table here.

- `uvarint` — unsigned LEB128, at most 10 bytes.
- `svarint` — `uvarint(zigzag(v))`, `zigzag(v) = (v << 1) ^ (v >> 63)`.
- `str` — `uvarint` byte length, then UTF-8.
- `bytes` — `uvarint` byte length, then raw bytes.
- `[N]` — exactly N raw bytes, no prefix.

### Tagged value

Used for log arguments and attribute values.

| tag | type | payload |
|-----|------|---------|
| 0 | null | none |
| 1 | int | `svarint` |
| 2 | double | 8 bytes, IEEE-754 little-endian |
| 3 | bool | `u8`, 0 or 1 |
| 4 | string | `str` |
| 5 | bytes | `bytes` |

Strings are truncated to 256 bytes at a UTF-8 boundary by the SDK before encoding —
never splitting a code point, and never emitting a lone surrogate.

Truncation limits elsewhere, since they are not obvious: `service`, `instance_id`,
`param_names` and attribute key names are capped at 256 bytes; `template` text is
capped at 64 KiB. A client exceeding a cap truncates rather than erroring.

## Frame payloads

### 0x01 HELLO

```
uvarint protocol_version   = 3, 4 or 5
str     service
str     instance_id        stable for the process lifetime
uvarint pid
u64     start_unix_nanos   little-endian
--- fields below present iff protocol_version >= 4 ---
uvarint roles              bit0: SDK client (sends LOG_BATCH)
                           bit1: forwarder (sends BLOCK)
                           bits2+: reserved, MUST be 0
--- fields below present iff roles bit1 is set ---
[16]    forwarder_id       stable identity of the sending instance
uvarint block_format_version   the codec FORMAT_VERSION this peer writes
uvarint attr_table_version     the semantic-convention table version it compiled
uvarint modes              bit0: reseal, bit1: remap (reserved, and not
                                 implemented — see § Receive modes)
                           bits2+: reserved, MUST be 0
--- field below present iff roles bit1 is set AND protocol_version >= 5 ---
str     sender_id          which credential this peer will prove; public
```

The receiver MUST reject a `protocol_version` it does not implement by closing the
connection. Site ids and key ids are scoped to one connection, so a reconnect
re-registers everything.

A receiver MUST ignore trailing bytes it does not recognise, so a version-6 peer's
extra fields degrade to "that signal is missing" rather than to a parse error. A
receiver MUST NOT treat the absence of the version-4 fields as an error when
`protocol_version` is 3.

> **That rule is why `sender_id` alone is not authentication.** A version-4
> receiver reads this frame, stops at `modes`, ignores the credential name and
> never learns it did — and then accepts blocks. The field is a *selector*, not a
> proof: it says which row of `forward_senders` the `AUTH` frame will be checked
> against. What makes the exchange safe is that a version-4 receiver refuses
> `protocol_version` 5 outright, so a version-5 forwarder never reaches it. See
> § *Authentication*.

`sender_id` is public and travels in the clear. It is 16 lowercase hex characters
as `logpress auth add` mints them; a receiver MUST treat anything else as no
`sender_id` at all rather than looking it up.

`forwarder_id` is 16 opaque bytes that identify the **data directory**, not the
process: it MUST survive a restart, because block sequence numbers are scoped to it
and a restarted forwarder that reintroduced itself as someone new would defeat the
receiver's duplicate suppression. A forwarder that has no persisted id MUST mint a
random one and persist it before sending its first block. The collector MUST NOT
treat a self-declared `forwarder_id` as an authenticated identity: version 5
authenticates which *credential* a connection holds and does not bind it to a
`forwarder_id` (§ *Authentication*).

`block_format_version` and `attr_table_version` are the two companion versions from
`SPEC.md` §1.3 and §1.4. They are declared here rather than discovered later because
both are silent-corruption hazards, not parse failures — see § *Version compatibility*.

### 0x83 SERVER_HELLO

```
uvarint protocol_version       the version the receiver will speak
uvarint block_format_version   the codec FORMAT_VERSION it reads
uvarint attr_table_version     the semantic-convention table version it compiled
uvarint modes                  accepted receive modes; 0 = none
uvarint max_block_frame_bytes  largest BLOCK frame it will accept
uvarint max_inflight_blocks    blocks it will accept unacknowledged, >= 1
u8      fields                 bit0: nonce present
                               bit1: resume_after present
                               bit2: ack_ranges present (RESERVED, see below)
                               bits3+: reserved, MUST be 0
bytes   nonce                  iff bit0; the challenge, length-prefixed
u64     resume_after           iff bit1; little-endian; highest block_seq durably
                               accepted from this forwarder_id, or 0 if none
bytes   ack_ranges             iff bit2; RESERVED, length-prefixed
[16]    receiver_id            stable identity of the receiving instance
```

**Two forms, and the difference is the point.** From version 5 a forwarding
connection sees this frame twice:

| | `modes` | `nonce` | `resume_after` |
|---|---|---|---|
| pre-auth, in answer to `HELLO` | 0 | present | **absent** |
| post-auth, in answer to a valid `AUTH` | negotiated | absent | present |

A receiver MUST NOT put `resume_after` in the pre-auth form. That field is looked up
from the `forwarder_id` the peer *declared*, and the pre-auth frame is written
before any credential has been checked — so including it would report how much a
named data directory has stored here to anyone who can open a socket and guess an
id. It is omitted structurally rather than zeroed: a sender can then tell "not
authenticated" from "authenticated, nothing stored yet", and no later change can
quietly reintroduce the leak by forgetting a check.

A sender MUST NOT send `BLOCK` on a connection whose `SERVER_HELLO` carried a mode
but no `resume_after`. A mode without a mark is not an authenticated session.

`ack_ranges` is **reserved and MUST NOT be set by a receiver in this version.** It
is here so that it can be set later without a sixth version: a version-5 sender
already knows to read the length prefix and skip it, so `receiver_id` does not move.
What it is for is the other half of making forwarding honest — `resume_after` is one
number and one number cannot describe a gap, so a receiver that wants to say "I am
missing 41 and 43, not everything above 40" has nowhere to say it. A parser
encountering bit 2 set MUST skip the field and continue; it MUST reject bits 3 and
up.

The receiver MUST send `SERVER_HELLO` as the first frame it writes on any connection
whose HELLO declared `protocol_version >= 4`, before it processes any other frame
from that peer. It MUST send it even when it is about to close the connection, so a
refusal is diagnosable rather than indistinguishable from a network fault. That
includes a version-4 peer that declared no forwarder role: the frame goes to every
version-4 connection, carrying `modes = 0`, and an SDK client simply ignores a frame
type it does not know.

A version-3 peer never sees this frame, because a version-3 receiver never sends it
and a version-3 client never asks for it. Nothing about the SDK path changes.

`modes` is the receiver's answer to the version comparison, not a static
advertisement. This build computes it as the peer's requested modes masked to what
it supports, but **only** if the peer's `block_format_version` and
`attr_table_version` both equal its own; on either mismatch it is 0 and the reason
is logged with both numbers side by side.

`max_block_frame_bytes` and `max_inflight_blocks` are fixed in this build —
`MAX_FRAME_LEN - 64` and 4 — rather than taken from configuration.

`resume_after` comes from the receiver because the receiver is the authority on what
it has made durable. It makes duplicate suppression and forwarder-side resume the
same mechanism: the forwarder starts from `resume_after + 1`, and the receiver
rejects anything at or below it. See § *Block identity and duplicate suppression*
for what this build actually reports.

`receiver_id` lets a forwarder notice it has been re-pointed at a different
collector. On a change, the forwarder MUST discard its notion of what has been
acknowledged and resume from the new peer's `resume_after`. A receiver's id is the
same 16 bytes it uses as its own `forwarder_id` when it forwards: the value names a
data directory, and which end of a link it is on does not change what it names.

> **Not implemented in this tree.** A forwarder reads `receiver_id` off the frame
> and does not compare it against anything. It cannot yet notice a re-point. The
> consequence is bounded by the fact that it also resumes from whatever
> `resume_after` the new peer reports, which is the correct behaviour on a
> re-point anyway — but nothing detects and reports the change.

### 0x09 AUTH

```
bytes   proof              length-prefixed; 32 bytes in version 5
```

Sent by a forwarder in answer to the `nonce` in a pre-auth `SERVER_HELLO`, and by
nothing else. A receiver MUST refuse a proof whose length is not the one this
version defines rather than comparing a truncated one.

The proof is length-prefixed rather than "the rest of the frame" so its width can
change, or a companion field be appended, without another version.

The construction is in § *Authentication*. What matters at the framing level is that
**a receiver MUST NOT act on an `AUTH` for which it has no outstanding nonce**, and
MUST consume the nonce whether the proof verifies or not: one challenge answers one
proof, or a single connection becomes a guessing loop.

### 0x02 TEMPLATE_REG

```
uvarint site_id            client-assigned, dense from 0, unique per connection
str     template           e.g. "user {userId} paid {amountCents}"
uvarint n_params
str[]   param_names        in placeholder order
```

MUST be sent before, or in the same write as, the first `LOG_BATCH` referencing that
site. Re-registering a `site_id` with different text is a protocol error.

### Placeholder grammar (normative)

Both sides MUST agree on this exactly. If they disagree about how many
placeholders a template has, `n_params` will not match the argument count and every
record from that site is dropped.

* `{name}` is a placeholder, closed by the first `}` after it. `name` MUST be non-empty
  and MUST NOT contain `{`, so `{a{b}` is malformed rather than nested.
* `{{` is a literal `{`. `}}` is a literal `}`. Neither is a placeholder.
* A `}` that is not part of `}}` is literal text, not an error.
* A `{` with no following `}` is malformed: it and the rest of the template are literal
  text, and it counts no placeholder.
* `n_params` counts placeholders only, after escape processing.

A sender MUST NOT emit a template that violates the rules above, and a receiver MUST
tokenise one that does exactly as stated rather than guessing, so that both sides still
count the same placeholders. What a receiver MUST NOT do is store a malformed template in
codec form: a template can also arrive malformed by being truncated at the `template`
length cap, and then the placeholders still visible are fewer than the arguments the
sender counted for it. The agent therefore falls back to rendering and mining the line, as
in the marker case below, and takes the arity from `n_params` rather than from its own
scan, which keeps those records instead of dropping them.

The agent additionally rejects a template whose *literal* text contains `<*>` or `<#>`,
since those are the storage codec's own markers and would make substitution on decode
ambiguous. Such a template is not an error: the agent falls back to rendering the line
and mining it like any external log, which costs ratio but not correctness.

### 0x03 KEY_REG

```
uvarint key_id             client-assigned, dense from 0, unique per connection
str     name
```

### 0x04 LOG_BATCH

```
u64     batch_seq          little-endian, monotonic per connection from 1
u64     base_unix_nanos    little-endian, timestamp of the first record
uvarint n_records
records:
  svarint ts_delta_nanos   from the previous record; the first is from base
  u8      severity         OTel severity number, 1-24
  uvarint site_id
  u8      id_flags         bit0: trace id follows, bit1: span id follows;
                           remaining bits reserved and MUST be zero
  [16]    trace_id         present iff bit0
  [8]     span_id          present iff bit1
  uvarint n_args           MUST equal the site's n_params
  value[] args             tagged values, in placeholder order
  uvarint n_attrs
  attrs:  uvarint key_id, tagged value
```

### Why trace and span ids are record fields, not attributes

They could have been ordinary attributes, and an earlier revision made them so.
That was measurably wrong, on both axes. Because the SDK owns these ids it can
put them in a fixed place, which means the store can give them their own
run-length encoded columns: every event of one request carries the same trace
id, and those events are adjacent, so the column is runs.

Measured on 10,000,000 events where each request emits eight lines sharing one
trace id:

| carrying the trace id as | bytes/event | ingest |
|---|---|---|
| a per-event attribute | 19.884 | 706k/s |
| a separately declared shared context | 5.797 | 646k/s |
| **a record field** | **6.415** | **1,073k/s** |
| **a record field, id generated as a counter** | **4.352** | |

The floor, storing no trace id at all, is 4.325 bytes/event. So a random trace
id costs 2.090 bytes/event as a record field and 15.559 as an attribute, and an
id we generate ourselves as a counter costs 0.027 -- very nearly free. Only
traces the SDK roots are ours to choose, so budget against that fraction rather
than all of them.

The middle row was a `CONTEXT` frame that declared each request's shared
attributes once. It was removed: a record field is smaller *and* 66% faster,
because there is no per-request frame to send, hash and intern. Attributes that
are shared but not known to the SDK are a real case, but they are better served
by the store detecting the sharing than by the protocol carrying a declaration
for it.

Arguments are the template's placeholder values, positionally. Attributes are separate
structured key/values that are *not* part of the template — the client supplies them
explicitly rather than the agent inferring them, so the hot path never has to walk an
object to decide which fields are which.

### 0x81 ACK

```
u64 batch_seq              little-endian, highest sequence durably fsynced
```

Cumulative: an ACK for N acknowledges every batch up to N. The agent sends one after
each WAL group commit, so at most one per fsync interval rather than one per batch.

---

# Tiered forwarding (versions 4 and 5)

> Everything from here down is `logpress`-to-`logpress`, and unlike the SDK
> protocol above it has no OTLP equivalent: OTLP has no notion of a sealed,
> already-compressed block, so forwarding one as OTLP would mean decoding it
> back to records and re-compressing at the other end. This is the part of the
> protocol that carries its own weight regardless of what applications speak.

A local `logpress` compresses logs into sealed blocks exactly as it does today, and
forwards those blocks to a central `logpress`. The local instance keeps its own
storage; forwarding is a second consumer of the same sealed blocks, not a
replacement for storing them.

That property is what makes the whole design tractable: **the forwarder's own day
files are the forward queue.** There is no separate spool to size, corrupt or lose.
A block that has not been acknowledged is a block still sitting in
`logs-YYYYMMDD.db` where it would be anyway, and resuming after an outage should be
a range scan by block sequence rather than replay of a queue.

> **Not implemented in this tree, and it is the largest gap between this document
> and the code.** Nothing reads a block back out of local storage to send it. A
> sealed block is pushed into an in-memory queue once, at seal time
> (`Writer::offer_upstream`), and the `blocks` table carries no forwarding
> sequence number to read one back by — its only identity is the SQLite rowid.
>
> So the forwarding path is at-most-once, not at-least-once, and a block is
> silently absent from the collector in each of these cases: it was dropped as
> the oldest when the send queue exceeded `forward.max_queued_bytes`; it exceeded
> the receiver's `max_block_frame_bytes` and was skipped; it was permanently
> rejected; or it was in flight when the connection dropped. Cumulative
> acknowledgement then advances the receiver's mark past the gap, so nothing
> downstream notices. The events remain in the forwarder's own store throughout —
> what is lost is the copy, not the data.
>
> Everything below that depends on re-reading local storage — resume from
> `resume_after + 1`, re-sealing an oversized block, retrying a transient
> rejection — is specification, not description. It is written as the contract
> because the container change it needs (a `block_seq` column, or a table mapping
> sequence to rowid) is a small one and the protocol should not be redesigned
> around its absence.

## What is not self-contained, and what this protocol does about it

A sealed block is self-describing about its own layout but **not self-contained**
(`SPEC.md` §6). Five things it references live outside the payload, and a collector
that cannot resolve all five cannot decode it. Version 4 has exactly one answer per
row, and the completeness of this table is the design:

| Referenced by | Resolves to | How it travels |
|---|---|---|
| Template rank table → global template id | template text | `0x06 TEMPLATE_SYNC` |
| Attribute key id ≥ 65,536 | key name | `0x07 KEY_SYNC` |
| Attribute key id 1..=915 | key name | compiled semconv table; **versions must match**, § *Version compatibility* |
| Block dictionary global reference | string | `0x08 GDICT_SYNC` |
| `ROLE_STACKHASH` value | stack frame text | the `BLOCK` frame's stack section |
| Column directory `zdict_id` | trained zstd dictionary | **refused**, § *Trained dictionaries are refused* |

> `0x07 KEY_SYNC` and `0x08 GDICT_SYNC` are additions beyond the original brief,
> which named only `BLOCK` and `TEMPLATE_SYNC`. They are not optional.
> `decode_block` takes a `KeyDict` and a `GlobalSource` alongside the template
> source, and the reseal mode decodes with the *sender's* tables. Without them the
> collector would decode using its own, and both misses are silent: an unknown
> dynamic key id becomes the empty string (`keys.name(k).unwrap_or("")` where
> `decode_block` materialises attribute names), and a global dictionary id present
> in the collector's dictionary but meaning something else there resolves to a
> plausible wrong string. Shipping `TEMPLATE_SYNC` alone would have produced a
> forwarding path that silently rewrites attribute keys and string values.

## Receive modes

A collector accepts a block in one of two modes, advertised in `SERVER_HELLO`.

**`reseal` (bit0) is the default and the only mode version 4 requires.** The
collector decodes the block fully, using the forwarder's tables, and re-encodes the
resulting events into its own id space with its own `BlockBuilder`. No id is ever
rewritten in place; every id is *resolved to a string and re-interned*. There is no
representation the collector can get subtly wrong, because it never carries a
sender-assigned number into a stored block.

Reseal is also the mode that compresses **better** than the sender. A forwarder on
one host seals blocks out of one host's traffic; a collector merges many forwarders
into one 262,144-event block (`DEFAULT_BLOCK_EVENTS`) with one shared block
dictionary, one shared global dictionary, and templates it has already seen from
other hosts. More events per seal is the lever the format responds to most.

> `TODO(design):` the magnitude of that gain is unmeasured. `bench/results/`
> contains single-stream ingest only — `storage.json` runs one corpus through
> one agent — so nothing in the tree says what merging N hosts into one block is
> worth. It should be measured before it is quoted. The *direction* is not in doubt
> (the same lever is measured at −30.8% for 256k-event blocks over smaller ones,
> `docs/CONFIGURATION.md`); the number is.

The cost is CPU: reseal is a full decode plus a full encode. That is why `remap`
exists on paper.

> This used to read "the most expensive thing a collector does", and that half
> of the sentence is deleted rather than corrected. It was a comparison against
> the collector's other intake path with nothing behind it, and the first
> measurement of that comparison — `bench/results/forward.json` — came out
> the other way round. Do not re-quote its magnitude either: that file's own
> `status` field says it was taken before the forwarding handshake landed and is
> not comparable to a run taken after. What is left here is a description of
> what reseal *does*, which is all that was ever measured.

**`remap` (bit1) ships later, and this document specifies only what it would have to
do.** A collector MUST NOT advertise bit1 until it implements every item below.

## The dictionary problem

This is the reason `reseal` is the default, and it deserves to be stated exactly.

Template ids are recoverable. A block records the global template ids it uses in a
header manifest, `rank_to_id`, so the set is enumerable without decompressing
anything. Rewriting them is a header edit.

**Global dictionary ids are not.** `DictBuilder::encode` writes, for each
block-dictionary entry, either `0` meaning "the text is inline" or `global_id + 1`
meaning "look it up in the database-wide dictionary". Those varints are interleaved
with nothing to distinguish them, inside the compressed `ROLE_DICT` column body.
**There is no manifest.** To learn which global ids a block cites you must
decompress `ROLE_DICT` and walk it.

And getting it wrong is invisible. `decode_dict` resolves a reference through a
`GlobalSource`, and a source that does not hold the id refuses — but the hazard is
not a missing id, it is a *present* one. Resolve a foreign block against the
collector's own global dictionary, which is dense and populated, and a stale or
mistranslated id fails no bounds check: it yields a **different, entirely plausible
string**. Nothing downstream catches it. The block's integrity trailer
(`SPEC.md` §1.5) does not help — the block is intact, its ids simply mean
something else where they landed — and the canonical re-render rule that
protects typed columns does not apply either, because a dictionary entry is a
string that was already a string. A
one-off id skew would substitute one user's identifier for another's in stored
logs, permanently, with no error anywhere.

Reseal sidesteps this entirely by never translating an id. It resolves each
reference to text using the forwarder's dictionary — which the forwarder ships in
`0x08 GDICT_SYNC`, and which the collector passes to `decode_block` as *the only*
global source for that block — and hands the text to its own `DictBuilder`, which
assigns whatever id it likes. A block citing an id the sender did not sync is then
a decode error rather than a wrong string, which is the property that makes the
sparse subset safe to decode against.

Note the asymmetry that makes `GDICT_SYNC` cheap even though the format has no
manifest: **the forwarder does not need one.** It built the block. At seal time it
holds the `DictBuilder` entries and knows precisely which ones resolved against the
global dictionary, without decompressing anything — `SealedBlock::global_refs`
carries exactly that list out of `seal`. The manifest that is missing from the
format exists in the writer's memory at the only moment anyone needs it.

### What `remap` would have to do

Rewrite the ids in place, leaving the bulk of the columns untouched. Exhaustively:

1. **Header `rank_to_id`** — translate each global template id. Cheap; the manifest
   is right there and the header is uncompressed.
2. **`ROLE_DICT`** — decompress, walk the ref list, translate each non-zero ref
   through *forwarder id → string → collector id*. An entry the collector's global
   dictionary lacks must either be appended to it (safe: the global dictionary is
   append-only, `SPEC.md` §6.5) or demoted to inline — and demotion means re-encoding
   the trailing inline string column too. Then recompress, which changes `raw_len`
   and `stored_len` and so requires rewriting the column's directory entry.
3. **Dynamic attribute key ids (≥ `DYNAMIC_KEY_BASE`, which is 65,536)** — these
   appear in *three* places, not one: the
   group signature in the block header, the `ROLE_ATTREXC` column body, and the
   `ROLE_CTXTBL` context table. The header occurrence is a cheap edit; the other two
   are compressed columns that must be decompressed, rewritten and recompressed.
4. **Static attribute key ids (1..=915)** — no translation, *conditional* on the two
   peers' attribute-table versions matching. If they do not, `remap` is impossible,
   not merely expensive.
5. **`template_bloom`** — rebuilt over the collector's global template ids, because
   the filter holds global ids and not block-local ranks (`SPEC.md` §6.2).
6. **`zdict_id`** — must already be zero everywhere; see below.

So `remap` touches the header, the column directory, and three columns, and leaves
everything else — which is most of the block's bytes — alone. That is a real saving
in collector CPU and it is worth building. It is not worth building *first*, because
every one of steps 2 and 3 is a silent-corruption site and step 1 is the only one
with a manifest to check against.

### A dictionary manifest as a future format addition

The obvious fix is a new column role, `ROLE_GLOBALREF`, holding the distinct global
dictionary ids a block cites, as sorted `uvarint`s.

What it would buy: a receiver could decide *translatability* without decompressing
`ROLE_DICT` — reject the block up front if the collector cannot resolve every id, and
size the translation table before starting. What it would **not** buy: it does not
remove step 2 above. `ROLE_DICT` still has to be rewritten and recompressed, because
the ids live in its body. The manifest makes the admission check cheap, not the work.

What it would cost:

* One `uvarint` per distinct global reference per block, compressed with everything
  else. `TODO(design):` unmeasured. Nothing in `crates/codec/` or `bench/` records
  how many distinct global ids a typical block cites. The bound is the block
  dictionary's size, and promotion into the global dictionary requires a sighting in
  two different blocks (`seen_prev_blocks` / `seen_this_block` in
  `promote_recurring_into`), so the cited set is a subset of a subset — but a
  subset of an unrecorded number. Measure before adding.
* A `FORMAT_VERSION` bump, which is not optional: `docs/ARCHITECTURE.md` lists the
  `ROLE_*` values as on-disk contract, and `SPEC.md` §1.3 gives blocks no forward or
  backward compatibility, so a version-4 reader must refuse a version-5 block rather
  than misparse it. That means every existing block stays version 4 and the collector
  carries two readers, or the data is rewritten.

Given that it does not remove the expensive step, this is worth doing only as part of
building `remap`, not before.

## Trained dictionaries are refused

A block MUST NOT be forwarded if any column directory entry names a trained zstd
dictionary — that is, `codec == CODEC_ZSTD_DICT` with a non-zero `zdict_id`. Note
this is a **per-column** property found in the directory, not a block-level field;
a receiver that wants to check must scan every directory entry.

* A forwarder MUST check before sending and MUST NOT send such a block.
* A collector MUST scan the directory and MUST reject such a block with
  `BLOCK_REJECT` reason `2` (`trained_dictionary`).

Syncing the dictionary instead was considered and rejected. It would mean shipping
the dictionary bytes, mapping the forwarder's `zdicts.id` space into the collector's,
and keeping both alive for the life of every block that cites them — real complexity
for a feature that is off by default (`experimental.train_zdicts = false`) and
measured as a **loss**: −0.8% end to end, 445,350 bytes of dictionaries saving about
87,000 bytes of column data (`docs/CONFIGURATION.md`, `train_zdicts`). Refusing is
the correct amount of effort to spend on a feature nobody should turn on.

> **Not implemented in this tree: neither scan.** The forwarder sends whatever it
> sealed, and the collector does not read the column directory before decoding.
> The outcome is still a refusal rather than corruption, because a collector
> decodes a peer's block against an empty `ZDicts` and a column naming a
> dictionary it does not hold fails with "missing zstd dictionary" — but it is
> reported as `BLOCK_REJECT` reason `0` (`malformed`), which names the symptom
> rather than the cause, and the forwarder has already paid to send the block.
> Turning on `experimental.train_zdicts` on a forwarder therefore breaks
> forwarding for every block that ends up with a trained column, quietly and from
> the far end. It is off by default and measured as a loss, so nobody should; the
> two scans are what would make that a configuration error instead of a runtime
> one.

## Version compatibility

Three version numbers must agree before a block can cross the wire, and only one of
them fails loudly on its own.

| Number | Declared in | On mismatch |
|---|---|---|
| `protocol_version` | HELLO | connection closed — already loud |
| `block_format_version` | HELLO / SERVER_HELLO | block undecodable — fails, but only structurally |
| `attr_table_version` | HELLO / SERVER_HELLO | **silent**: wrong attribute key names |

The third is the dangerous one and it is the same failure class as the dictionary
problem. Static attribute key ids `1..=915` are positions in a table compiled into
the binary from `crates/codec/semconv/attributes.yaml`, and adding, removing or
reordering a key renumbers every id after it — the module doc on
`logpress_codec::semconv` says so, and `ATTR_TABLE_VERSION` is derived from the
sorted key list precisely so that it moves when, and only when, some id changes
meaning. Two instances built against different semconv releases would resolve the
same id to different key names, with no bounds error and no structural failure —
`http.request.method` becomes `http.response.status_code` and nothing complains.
So:

* A forwarder MUST declare `attr_table_version` in HELLO.
* A collector MUST refuse `reseal` and `remap` (advertise `modes = 0`) when its own
  attribute-table version differs from the forwarder's.
* Likewise for `block_format_version`: `SPEC.md` §1.3 states there is no
  compatibility in either direction, so unequal versions mean no mode is available.

Refusing the *modes* rather than the *connection* is deliberate: the peer stays
connected and can report exactly which number disagreed.

### What a version-3 peer does

A receiver accepts the closed range `MIN_PROTOCOL_VERSION..=PROTOCOL_VERSION`,
which is 3..=5 in this build, and refuses anything outside it with
`UnsupportedVersion`.

| Sender | Receiver | Outcome |
|---|---|---|
| v5 forwarder | v4 receiver | Version 5 is outside its range, so it returns `UnsupportedVersion`; its listener logs and closes. The forwarder sees EOF with no `SERVER_HELLO`. **Loud, and nothing was sent.** This row is what makes authentication non-optional — see § *Authentication*. |
| v3 SDK client | v5 receiver | Accepted. A receiver MUST accept `protocol_version` 3 and treat a version-3 peer as SDK-only: no capability tail is read and no `SERVER_HELLO` is sent. |
| v5 forwarder declaring version 4 | v5 receiver | `SERVER_HELLO` with `modes = 0` and no challenge. Forbidden and refused: a forwarder MUST declare 5, because below it there is no credential exchange and accepting one would make the credential optional. |
| v4 forwarder declaring version 3 | v3 receiver | Accepted, then every `BLOCK` frame ignored, forever, with no ACK. This is the silent-loss case. It is forbidden: a forwarder MUST declare version 5, and a receiver MUST reject `BLOCK` from any connection that declared below 4. |
| v5 forwarder | v5 receiver, no common mode | `SERVER_HELLO` with `modes = 0`. Diagnosable. |
| v5 forwarder, wrong or unknown credential | v5 receiver | Pre-auth `SERVER_HELLO`, then a second one with `modes = 0` and no resume mark. Diagnosable, and identical for every kind of credential failure. |

The second row is why `parse_hello` accepts a *range* rather than one version.
Note that the range check is also precisely what removes the first row's loudness
in future versions — which is why `SERVER_HELLO` exists rather than relying on the
version check alone. The guarantee has to be structural: *no capability frame, no
blocks*, regardless of how any future version handles its version comparison.

A forwarder that sees the connection close before `SERVER_HELLO`, or that waits
`forward.handshake_timeout_ms` without finishing the whole three-frame exchange,
MUST treat it as a permanent configuration error: report it once, do not retry at a
lower version, and do not send blocks. Retrying downward would land in the
silent-loss row. Both paths are covered by
`crates/agent/tests/forward.rs::a_receiver_that_never_answers_the_handshake_fails_loudly`,
which asserts on the fake receiver's side that no `BLOCK` — and no `AUTH` — was ever
sent.

> **Where this build differs on the last row.** The receiver does not close after
> a `modes = 0` `SERVER_HELLO` — it leaves the connection open, which is what lets
> a version-4 SDK client (`roles` without bit1) share the code path and keep
> logging. The *forwarder* is what treats no usable mode as fatal: it abandons the
> connection with a message naming both peers' block-format and attribute-table
> versions, then reconnects on the usual backoff. The observable outcome is the
> same — no blocks are sent and the mismatch is reported — but a receiver
> implementation must not wait for the peer to hang up on it.
>
> **A receiver in this build also does not reject `BLOCK` by declared version.** A
> `BLOCK` on a connection that never negotiated a mode is refused because there is
> no per-connection peer state to admit it against, and that refusal is a logged
> warning with no `BLOCK_REJECT` in reply. A version-3 connection therefore cannot
> smuggle a block in, but a sender learns nothing from the silence.

## 0x05 BLOCK

```
u8      frame_flags        bit0: more chunks follow — MUST be 0 in version 4
                           bits1-7: reserved, MUST be 0
u64     block_seq          little-endian, monotonic per forwarder_id from 1
u8      sidecar_flags      bit0: template_bloom present
                           bit1: traceid_bloom present
                           bits2-7: reserved, MUST be 0
uvarint n_events
u64     ts_min             little-endian, unscaled nanoseconds
u64     ts_max             little-endian, unscaled nanoseconds
u64     raw_bytes          little-endian, advisory
uvarint n_services
str[]   services           sorted and deduplicated, as sealed
uvarint n_stacks
stacks:
  u64   frames_hash        little-endian, fnv1a64 of the frame text
  str   frames             MAY be empty; see below
bytes   template_bloom     present iff sidecar_flags bit0; SPEC.md §6.2 encoding
bytes   traceid_bloom      present iff sidecar_flags bit1; SPEC.md §6.2 encoding
str     origin_host        host name of the originating machine; MAY be empty
uvarint n_origin_attrs
origin_attrs:
  str   key
  str   value
u64     content_hash       little-endian, fnv1a64 of block_bytes
bytes   block_bytes        the sealed block payload, SPEC.md §4
```

`block_bytes` is length-prefixed rather than "the rest of the frame" so that a
version-5 field can be appended after it without a flag day.

### Which sidecar fields are required, and why any are

In `reseal` the collector recomputes `n_events`, `ts_min`, `ts_max`, `services` and
both blooms from the decoded events, so most of this sidecar is, strictly,
redundant. It is sent anyway, and each field earns its place differently:

* **`n_events`, `ts_min`, `ts_max`** — cross-checks. A collector MUST reject the
  block if the decode yields a different event count, or a timestamp outside
  `[ts_min, ts_max]`. Since block format version 5 the block states its own
  `n_events` and time range in its header (`SPEC.md` §4.2), readable without a
  decode, so a collector MAY compare the sidecar against the block itself and
  reject a sender whose claim does not match what it sent. They
  are also decisions a collector wants to make *before* paying for a decode: a
  catch-up flood after a long outage may contain blocks entirely older than the
  collector's retention window, and those should be dropped without decoding.

  > **Partly implemented.** `Writer::admit_block` compares the declared
  > `n_events` against what the repack produced and rejects a mismatch with
  > `sidecar_mismatch`. The timestamp bounds are carried, stored and never
  > checked, and no block is dropped on age before decoding. So the event-count
  > signal is live and the timestamp one is not.
* **`services`** — a pruning hint, and the hook auth will need to check that a
  forwarder is sending services it is entitled to send. Sent as an array of `str`
  rather than the comma-joined form the container uses, because that form does not
  escape commas and a service name containing one is unrepresentable in it
  (`SPEC.md` §7.3). The collector joins for storage; the wire keeps the structure.
* **`raw_bytes`** — advisory, ratio reporting only, exactly as in the container. A
  `reseal` collector MUST recompute it from the decoded events rather than trusting
  it, matching `SPEC.md` §7.3's rule that a reader MUST NOT derive anything from it.
* **The blooms** — optional, hence the flags. `reseal` throws them away and rebuilds;
  `remap` needs `template_bloom` because it holds global template ids that must be
  translated, and reuses `traceid_bloom` verbatim because trace ids are not remapped.
  A forwarder MUST include both when the negotiated mode is `remap`, and SHOULD omit
  both when it is `reseal`. The writer caps them at 8,192 and 524,288 bits, i.e. 1 KiB
  and 64 KiB (`Bloom::with_capacity_max`), and a full block on the thirty-day corpus
  produced about 39 KiB of trace-id filter — 0.42% of the block it describes
  (`bench/results/codec-bloom-minutes.json`). So omitting them under `reseal` is about
  not shipping data the receiver will discard, not about bandwidth. This build omits
  both unconditionally, `remap` being unimplemented.
* **The stack section** — **mandatory**, and the one part of the sidecar that is not
  redundant. `decode_block` fails outright when a `ROLE_STACKHASH` value is not in
  the side table; the block is simply not decodable without it. A forwarder MUST
  include every hash the block references.
  Splitting stacks into their own sync frame was considered and rejected: it would
  create an ordering dependency with no upside, since the block is useless until they
  arrive anyway.
  * A forwarder MAY send an empty `frames` for a hash it has already sent with
    non-empty text **on this connection**. A collector MUST then resolve it from what
    it received earlier on the same connection, and MUST reject the block if it
    cannot. `TODO(design):` whether this is worth the per-connection state is
    unmeasured — nothing in `crates/codec/src/stack.rs` or `bench/` records how much
    stack-frame text repeats across blocks. The rule is written as a MAY so an
    implementation can start by always sending the text, which is what this build
    does. The receiving half of the rule *is* implemented: a collector accumulates
    every non-empty `(hash, frames)` pair for the life of the connection and
    decodes against the accumulated set, so a forwarder that starts eliding text
    needs no change on the far end.
* **`content_hash`** — fnv1a64 over `block_bytes`, already available in the codec
  as `hash::fnv1a64`. A collector MUST verify it before decoding and MUST reject on
  mismatch. Block format version 5 gives the block its own trailer over the same
  bytes (`SPEC.md` §4.12), so for a version-5 block this now largely duplicates a
  check the decoder makes anyway; it stays because the frame must be checkable
  without reference to what version the payload declares. This is explicitly **not**
  a security property: fnv1a64 is not collision-resistant, and a peer able to forge
  blocks is a problem authentication solves, not a hash.

### How the originating agent's identity travels

This is the question a re-seal forces. After `reseal` the block belongs to the
collector: it was decoded to events and re-encoded with the collector's ids, its
blooms, its dictionary. Anything that was only in the *frame* is gone. The events
must still be attributable to the host that produced them, and two hosts running the
same service — the normal case, and the reason host identity is needed at all — must
stay distinguishable inside one collector block.

The decision: **identity travels in the frame and lands in the block's resource
table.**

* The frame carries `forwarder_id` (from HELLO, per connection), `origin_host`, and
  an open `origin_attrs` list for anything else the deployment wants (`k8s.pod.name`,
  `cloud.region`, and so on).
* A collector MUST make these recoverable from the re-sealed events. The reference
  way is to fold them into the `Resource` it interns for those events
  (`BlockBuilder::intern_resource`), leaving `service.name` as the forwarder sealed it
  and adding the origin fields alongside.
* A collector MUST NOT intern one resource entry for events from two different
  `forwarder_id`s.

Why the resource table and not the alternatives:

* **Not a per-event attribute.** It would be identical on every event of the block,
  so it is exactly the redundancy the resource table exists to remove — and the
  same argument that removed the `CONTEXT` frame above applies.
* **Not the frame alone.** The frame does not survive the re-seal. `services` in the
  sidecar is a pruning hint that never reaches an event; identity has to reach the
  events.
* **The resource table costs one `uvarint` index per live event**, which every event
  already pays (`ROLE_RES`), and one interned blob per block. Attribution is
  therefore approximately free, which is the whole reason it can be mandatory.

This build implements the landing but not the encoding. `Writer::reseal_peer_block`
builds the resource blob as `U+0001`-separated `key=value` pairs:

```
service.name=<first service in the frame> ⟨0x01⟩ host.name=<origin_host>
  ⟨0x01⟩ logpress.forwarder=<forwarder_id, 32 hex chars> ⟨0x01⟩ ⟨each origin_attr⟩
```

`host.name` is omitted when `origin_host` is empty; `logpress.forwarder` never is,
which is what satisfies the "MUST NOT intern one entry for two forwarders" rule
even when two hosts claim the same name. `query::resource_attr` reads the same
encoding back out, and that is what `logpress query --host` matches on. The filter
is per event, not per block, because a collector's blocks mix origins by design.

> **Settled.** This was a `TODO(design)` noting that `SPEC.md` §4.8 claimed
> `ROLE_RESTBL` blobs were verbatim OTLP `Resource` protobuf while every writer
> in the tree emitted the separated-pairs form above. The spec was wrong and has
> been corrected: §4.8 now specifies this encoding, and the OTLP receiver
> flattens `Resource.attributes` into it rather than storing protobuf, because
> storing protobuf would be conformant and would break `logpress query --host`.
> The remaining cost — array and kvlist resource attributes are rendered to text
> and not exactly recoverable — is recorded in `docs/DEFERRED.md`.

A collector MUST NOT treat `forwarder_id`, `origin_host` or `origin_attrs` as
authenticated. They are claims by the sender. When authentication exists, the
authenticated identity overrides the declared one for anything that matters, and
the declared fields remain useful only as labels.

## 0x06 TEMPLATE_SYNC

```
uvarint n_templates
templates:
  uvarint template_id      the forwarder's global template id
  str     service          scope component, SPEC.md §7.2
  svarint severity         OTel severity number the template was interned at
  str     text             template text in codec form, SPEC.md §6.1
```

**Cadence: incremental, per connection, ahead of first use.** A `TEMPLATE_SYNC`
carrying a given id MUST be sent before, or in the same write as, the first `BLOCK`
whose `rank_to_id` manifest cites it. That is deliberately the same rule
`TEMPLATE_REG` already follows for site ids, and for the same reason.

Not per block: a block referencing 400 templates would re-send tens of kilobytes of
text the peer already has, on every block, forever. At a low forwarding rate that is
the dominant cost of the link.

Not once at connect either, for two reasons. The forwarder mines new templates
continuously, so "all of them" is not a fixed set. And "all of them" can be large.
Across the five Loghub-2.0 corpora, with the right-hand column being what a sync
at connect would actually put on the wire — the template text itself, before the
id, service and severity wrapped around each entry:

<!-- figure: template-counts -->
| corpus | templates | template text, all of it |
|---|---:|---:|
| HDFS | 65 | 7,506 B |
| OpenStack | 74 | 10,605 B |
| Hadoop | 275 | 39,194 B |
| Spark | 416 | 39,349 B |
| Thunderbird | 11,800 | 910,507 B |
<!-- /figure -->

Four of them fit in a packet or two and Thunderbird is most of a megabyte.
Sending only what the queued blocks actually reference keeps even the
Thunderbird case proportional to what is being forwarded.

**That table is generated, and this paragraph is why.** Until 2026-08-31 the text
above read 88 / 91 / 382 / 491 / 18,754, quoted out of
`bench/results/real-datasets.json` — accurately, with the file named, for twelve
days, while every one of the five was wrong by 16% to 37%. Nothing a reader or a
checker could do would have caught it, because the copy was faithful and the
source was what had gone stale. So the counts now come out of
[`storage.json`](../bench/results/storage.json) through `scripts/figures.py`,
which also cross-checks them against
[`openobserve-query-spark.json`](../bench/results/openobserve-query-spark.json) —
a run on another machine on another day that counted the same templates for an
unrelated reason — and fails if the two disagree.

Lazy sync is only possible because template ids are the **one** id space with a
manifest in the block header (`rank_to_id`, surfaced out of `seal` as
`SealedBlock::template_ids`). The forwarder can enumerate exactly what a block
needs without re-parsing the payload. Neither of the other two id spaces has that,
which is why they are handled differently.

Normative:

* Ids are the **forwarder's**. They mean nothing to the collector except as the left
  side of a mapping. The collector interns the text into its own space
  (`Miner::intern_template(service, severity, text)`) and gets its own id back.
* The mapping is **scoped to the connection**, like site ids and key ids. On
  reconnect the forwarder MUST re-send every id the blocks it is about to send
  reference. A forwarder tracks what it has already sent per connection and sends
  each id exactly once on it.
* Re-sending an id already sent on this connection with different `text`, `service`
  or `severity` is a protocol error and the collector MUST close the connection.
* A `TEMPLATE_SYNC` MUST be split across frames when the array would exceed the frame
  cap. Splitting is free: the frames are independent.

> **Two departures in this build, both on the last two rules.** The redefinition
> check compares `text` only, so an id re-sent with the same text under a
> different `service` or `severity` is accepted and silently overwrites the
> earlier mapping. And the violation is handled by logging a warning and dropping
> the frame rather than by closing the connection, which leaves the peer believing
> a mapping the collector does not hold. Splitting is not implemented either: all
> of a block's new entries go in one frame, so a forwarder with enough new
> templates in one block to exceed 16 MiB of sync text would have the connection
> closed by the receiver's frame decoder. The corpus with the most templates in
> the table above is Thunderbird, and syncing *every* one of its templates at
> once is 910,507 bytes of text — a seventeenth of the cap, for a whole corpus,
> where the rule only ever sends one block's worth. So the case is remote — but
> it is unhandled rather than bounded.

`severity` is carried because the collector's template scope is
`service ++ U+0001 ++ severity` (`scope_key`). Omitting it would collapse two
same-text templates logged at different severities into one on the collector. That
is a fidelity loss, not a correctness one — severity is stored per event in its own
column regardless — but it costs one or two bytes to avoid, once per template.

`var_types` is deliberately **not** carried. `SPEC.md` §7.2 states they are hints
only and that the column encoder re-derives the actual storage type from the values,
and `intern_template` recomputes them from the template text. Sending them would be
a second source of truth for something already derivable.

> `TODO(design):` mined template text has no length cap. The SDK caps authored
> `template` at 64 KiB, but nothing in `crates/codec/src/drain.rs` bounds a template
> mined from an arbitrarily long log line, so a single `TEMPLATE_SYNC` entry is
> unbounded in principle. In practice a template is shorter than the line it came
> from and the frame cap catches the pathological case, but the cap belongs in the
> miner rather than being discovered here.

### Why the collector should not re-mine

A `reseal` collector SHOULD push the decoded events through `BlockBuilder::push_templated`
with the template id it interned, not through the mining path. Re-mining the
re-rendered body would cost the Drain tree's work a second time, and — worse — could
generalise the line into a *different* template than the one the SDK authored, since
mining generalises and authored templates deliberately never enter the tree. The
forwarder already knows the exact template; making the collector guess it again is
both slower and less accurate.

`Writer::repack` follows this, with one deliberate exception: an event whose body
has no template to carry — an overflow sink, a stack-joined body, a non-text body —
goes back through `BlockBuilder::push` and the miner, because that is where it came
from and there is nothing else to give it. `BodyOrigin::repackable` is what draws
the line, and it draws it conservatively: it declines any body whose reconstruction
through `push_templated` would not be byte-identical.

## 0x07 KEY_SYNC

```
uvarint n_keys
keys:
  uvarint key_id           the forwarder's dynamic id, MUST be >= 65536
  str     name
```

Only dynamic keys travel. Ids `1..=915` are positions in the compiled semantic
convention table and are resolved locally by both peers — which is exactly why
`attr_table_version` must match before any block is accepted (§ *Version
compatibility*). Id `0` is reserved and MUST NOT appear.

Same cadence and same rules as `TEMPLATE_SYNC`: incremental, ahead of the first block
that cites the id, scoped to the connection, redefinition is a protocol error. A
collector MUST reject a `key_id` below `DYNAMIC_KEY_BASE`, which is 65,536.

Unlike templates, dynamic key ids have no manifest in the block header: they appear
in the group signature, in `ROLE_ATTREXC` and in `ROLE_CTXTBL`. The forwarder
therefore MUST send every dynamic key id its block could cite. In practice that is
its whole dynamic key table, which is small — it is the set of attribute keys the
deployment uses that OpenTelemetry has not standardised — and that is exactly what
this build sends, deduplicated per connection so each id crosses the wire once.

An id a block cites that was never synced is the one place a collector does **not**
refuse the block: `Repack::local_key_id` mints a local key named
`logpress.unresolved_key.<id>` and keeps the value. Dropping the attribute would
lose data silently; a synthetic name keeps it and makes the gap visible in a query.
That is a deliberate departure from the "reject rather than guess" rule elsewhere,
and it is safe only because the *value* is carried in the block while only the
*name* is missing — the opposite of the dictionary case, where the id is all there
is.

## 0x08 GDICT_SYNC

```
uvarint n_entries
entries:
  uvarint global_id        the forwarder's global dictionary id
  str     text
```

The entries the forwarder's block dictionary resolved against the global dictionary.
The forwarder emits these from the `DictBuilder` it sealed with, so it never has to
decompress `ROLE_DICT` to find them.

Same cadence and rules as `TEMPLATE_SYNC`. A forwarder MUST send every entry a block
cites before, or in the same write as, that block. Ids are the forwarder's and are
meaningful only within the connection; a collector MUST NOT persist them or confuse
them with its own.

A collector MUST reject a block that cites a global id it was not sent, rather than
falling back to its own dictionary. Falling back is the silent-corruption path.

That rule is implemented, and by construction rather than by a check: the collector
passes the synced subset — and nothing else — as the block's global source, so an
unsynced id has nowhere to resolve and `decode_dict` returns a corruption error.
The rejection reaches the forwarder as reason `0` (`malformed`) rather than `6`
(`missing_dict_entry`); the outcome is right and the reason code is imprecise.

> *Resolved since this section was first written.* `decode_block` used to require
> a **dense** `GlobalDict`, where id is the position, which a synced subset is not.
> It now takes `global: &dyn GlobalSource`, a one-method resolver with impls for
> the dense forms (`GlobalDict`, `Vec<String>`, `Vec<&str>`), the sparse ones
> (`BTreeMap<u32, String>`, `FxHashMap<u32, String>`), and `NoGlobal` for a block
> expected to cite nothing. So no padded million-entry vector is needed, and the
> trait's contract states the load-bearing half: a resolver that does not hold an
> id returns `None`, and a decoder MUST treat that as corrupt input rather than
> substituting anything.
> `crates/codec/tests/roundtrip.rs::a_block_decodes_against_a_sparse_global_dictionary`
> is the test.

## The 16 MiB frame cap

**Decision: a negotiated cap on forwarded block size. No chunking.** `frame_flags`
bit0 is defined as "more chunks follow" and reserved, so chunking can be added later
without a new frame type, but it MUST be 0 in version 4.

The arithmetic: `MAX_FRAME_LEN` is 16 MiB, a default block is 262,144 events at
roughly 5.4 stored bytes per event, about 1.4 MB. That is better than ten times
headroom.

Chunking would buy that headroom back at a real price: reassembly state on the
receiver keyed by an in-flight block id, a timeout for partial blocks, a memory bound
on them, and a new failure mode where chunk 3 of 5 arrives after a reconnect. All of
that to carry an object that is by policy 1.4 MB.

The better lever is that **the forwarder controls block size**. `storage.block_events`
is its own setting. A block too large for a frame is a misconfiguration, not a fact
of nature, and the fix is to seal smaller blocks — which is free, because it is a
builder parameter rather than a wire change. So:

* `SERVER_HELLO` advertises `max_block_frame_bytes`. It MUST be at most
  `MAX_FRAME_LEN` minus the frame header, and the collector chooses it knowing its
  own buffer budget.
* A forwarder MUST NOT send a `BLOCK` frame exceeding it. It MUST reduce
  `storage.block_events` for the forwarded stream rather than split a frame.
* A block already sealed and too large — read back from local storage during
  catch-up, sealed under an older setting — MUST be either decoded and re-sealed
  locally into smaller blocks, or dropped with a counter and one warning. It MUST NOT
  be truncated.
* A collector receiving an oversized frame MUST reject it with `BLOCK_REJECT` reason
  `3` (`too_large`) rather than closing the connection, so the forwarder learns the
  block was the problem and not the link.

> **How this build actually behaves, on all four points.** A collector advertises
> `MAX_FRAME_LEN - 64`, a fixed value rather than a configured one. A forwarder
> compares the advertised limit against `block_bytes` alone, not the whole encoded
> frame, so a block just under the limit whose sidecar carries substantial stack
> text can still produce a frame the receiver refuses — the 64-byte margin is not
> enough to cover the sidecar. An oversized block is dropped with a warning naming
> the block and pointing at `storage.block_events`; it is neither re-sealed
> smaller nor counted. And the reject path does not exist on the receiving end: an
> over-length frame is caught by the frame decoder before any dispatch, which logs
> and **closes the connection**, so the forwarder sees a link failure rather than
> `too_large` and reconnects into the same wall.

The genuinely uncontrolled case is one event with an enormous attribute value. That
limit already exists upstream: such a record could not have arrived in a `LOG_BATCH`
frame either. Forwarding does not introduce it.

The stack section is the sidecar component most able to surprise, since it carries
full stack trace text. Deduplication by hash is what keeps it small, and it is
counted against `max_block_frame_bytes` like everything else, so the "seal smaller"
rule covers it.

## Acknowledgement

**Forwarding is at-least-once**, matching the SDK hop, which is what the WAL exists
to make true. Duplicates are therefore possible and the collector MUST suppress
them.

> **This build is at-most-once, not at-least-once**, for the reason given at the
> top of § *Tiered forwarding*: nothing re-reads a block out of local storage, so
> a block that is not acknowledged is not resent. Duplicate suppression is still
> implemented and still necessary — a collector must not double-store what a
> future forwarder resends, and the collector half of the contract is the half
> that is cheap to get right first.

### 0x84 BLOCK_ACK

```
u64 block_seq              little-endian, highest contiguous seq durably accepted
```

Cumulative, like `ACK`: a `BLOCK_ACK` for N acknowledges every block up to N.
Cumulative acknowledgement requires in-order acceptance, so a forwarder MUST send
blocks in ascending `block_seq` on a connection.

**What "durably accepted" means, and when.** The collector MUST write the accepted
`BLOCK` frame to its own WAL and fsync before acknowledging. It MUST NOT acknowledge
on "merged into the open block": the open block holds up to 262,144 events and is not
durable until it seals, so acknowledging there would be a lie that a crash exposes.
It also MUST NOT wait for the seal, which can be seconds to minutes away at low
volume and would stall the forwarder behind its in-flight window.

The WAL is already frame-shaped and kind-tagged (`Wal::append(kind, conn_id,
payload)`), and the existing group-commit tick already fsyncs and acknowledges on
`ingest.fsync_interval_ms` (default 100 ms). A forwarded block is one more record
kind in that log, so block acknowledgement inherits the batch acknowledgement's
latency and its correctness argument rather than inventing a second durability path.

This has a consequence worth stating: `TEMPLATE_SYNC`, `KEY_SYNC` and `GDICT_SYNC`
MUST be WAL-logged too. A replayed `BLOCK` record references template, key and
dictionary ids that mean nothing without the syncs that declared them — precisely the
reason registrations are already logged alongside batches (see the `Wal::append` doc
comment).

> **Not implemented in this tree, and this one is a durability gap rather than a
> missing feature.** Half the mechanism is there and half is not:
>
> * The `BLOCK`, `TEMPLATE_SYNC`, `KEY_SYNC` and `GDICT_SYNC` frames *are*
>   appended to the WAL, ahead of being applied, exactly as specified.
> * `Wal::append` does not fsync — `Wal::sync` does, on the group-commit tick.
>   `BLOCK_ACK` is sent from `Writer::admit_block` as soon as the block has been
>   repacked into the open block, which is *before* that tick. So the
>   acknowledgement precedes durability by up to `ingest.fsync_interval_ms`.
> * WAL replay (`Writer::recover`) handles `HELLO`, `TEMPLATE_REG`, `KEY_REG` and
>   `LOG_BATCH` and ignores every other record kind, so the forwarding records it
>   writes are never replayed. A collector that crashes between accepting a block
>   and sealing loses that block's events despite having acknowledged them.
>
> Both halves are needed for the specified behaviour: acknowledging after the tick
> rather than inside `admit_block`, and a replay arm that re-applies the sync
> frames and the block. Until then a `BLOCK_ACK` means "accepted into the open
> block", which is precisely the meaning this section forbids.

### 0x85 BLOCK_REJECT

```
u64     block_seq          little-endian, the block being refused
u8      reason
str     detail             human-readable, MAY be empty
```

| reason | name | permanent? |
|---|---|---|
| 0 | `malformed` | yes |
| 1 | `unsupported_block_format` | yes |
| 2 | `trained_dictionary` | yes |
| 3 | `too_large` | yes |
| 4 | `missing_template` | yes |
| 5 | `missing_key` | yes |
| 6 | `missing_dict_entry` | yes |
| 7 | `content_hash_mismatch` | yes |
| 8 | `sidecar_mismatch` | yes |
| 9 | `duplicate` | yes — already accepted, not an error |
| 10 | `busy` | no |
| 11 | `out_of_space` | no |

Rejection is per block and therefore not cumulative, which is why it is a separate
frame from `BLOCK_ACK` rather than a status byte on it.

**A forwarder MUST NOT retry a permanent rejection.** Resending a block that will be
refused identically forever is the classic poison-message loop: it blocks every
later block behind it and turns one bad block into total data loss. The forwarder
MUST count it, advance past it, and emit one warning per reason code per connection.
It MAY retry a transient rejection after a backoff.

`duplicate` is listed as permanent but is not a failure: it means the collector
already has the block. The forwarder treats it as an acknowledgement and moves on.

The permanent/transient split is what the forwarder acts on, and it is the reason
this is an enum with a documented classification rather than a free-form status.
`RejectReason::is_permanent` and `is_failure` carry the two axes — retryable, and
whether it counts as a loss — and
`crates/wire/src/forward.rs::only_busy_and_out_of_space_may_be_retried` pins the
table above against them.

**Which of these a collector in this build actually emits: four.**
`content_hash_mismatch`, `duplicate`, `sidecar_mismatch` (on an event-count
disagreement), and `malformed` for everything else, including the three cases that
have their own codes — an unsynced template, an unsynced dictionary entry, and a
column naming a trained zstd dictionary. A forwarder must therefore not read
anything into the *absence* of a specific code, and a receiver implementation should
narrow these before anyone builds alerting on the reason byte.

### Failure and resume

If the connection drops before a `BLOCK_ACK`, nothing is lost, because the block is
still in the forwarder's own day file. On reconnect the forwarder reads
`resume_after` from `SERVER_HELLO` and resends from `resume_after + 1`. The blocks it
re-sends are read back out of local storage, not held in memory.

> **Not implemented in this tree.** `resume_after` is honoured in the one direction
> that requires no storage read: on reconnect the forwarder *discards* anything
> still queued at or below the mark, and skips anything it has already sent on this
> connection. Nothing is read back, so a block that was in flight when the
> connection dropped is not resent. See the note at the top of § *Tiered
> forwarding*.

### Block identity and duplicate suppression

At-least-once requires the collector to recognise a block it has already taken. The
container gives it nothing to work with: the `blocks` table's only identity is an
`INTEGER PRIMARY KEY AUTOINCREMENT` rowid assigned by `Store::write_block`, and the
block format itself carries no id — its version-5 trailer detects damage, it does
not name a block. So identity is defined here:

```
block identity = (forwarder_id, block_seq)
```

`block_seq` is a `u64`, monotonic from 1 per `forwarder_id`, never reused, and
persisted by the forwarder alongside the block so it survives a restart.

Not a content hash. A content hash cannot order anything, so it gives the forwarder
no resume point; two distinct blocks can legitimately be byte-identical; and
fnv1a64 is not collision-resistant, so once a hosted collector accepts blocks from
untrusted forwarders a forgeable identity becomes a way to make another tenant's
block disappear as a "duplicate". `content_hash` stays in the frame for corruption
detection, which is a different job.

Normative:

* A collector MUST reject with `duplicate` any `block_seq` at or below the highest it
  has durably accepted for that `forwarder_id`.
* A collector SHOULD persist that high-water mark so suppression survives its own
  restart, and MUST report it as `resume_after` in `SERVER_HELLO`.
* A collector that does not persist it MUST report `resume_after = 0` and accept the
  resulting duplicates, which is correct but wasteful.

**Where this build stands on all three.** The first is implemented: a block at or
below the connection's mark is refused with `duplicate`, and the forwarder treats
that as an acknowledgement rather than a loss.

The second is not, and it is a loose end rather than a decision. `meta.db`'s
`meta(key, value)` table *is* in use now — `instance_id` holds this store's own
16-byte identity, and `forward.block_seq` persists the forwarder's sequence
counter, which is what stops a restart reusing a number the receiver has already
accepted under a different meaning. But the receiving side's mark is only read, at
`resume.<forwarder_id hex>` in `Writer::resume_point`, and nothing ever writes it.
So `resume_after` is per connection and in memory: it starts at 0 for every peer
after a collector restart. This build persists it: `Writer::advance_resume_point`
writes `resume.<forwarder_id>` into `meta.db` once the acknowledgement it
represents has been released, which is to say once the data is durable. Writing it
any earlier would suppress a block the collector had not actually stored.
`SPEC.md` §7.6 lists that key and the others `meta` now carries.

## Flow control and backpressure

A receiver's inbound queue is bounded **in bytes**, by `ingest.max_queued_bytes`
(64 MiB by default). Every frame reserves permits proportional to its own size
before being handed to the writer, and holds them until it has actually been
applied; a connection whose frame cannot be admitted stops reading. That is the
whole backpressure mechanism: the reader stops, the socket buffer fills, and the
pressure reaches the sender, where an SDK's ring buffer drops oldest by design.
`BLOCK` frames go through the same budget as `LOG_BATCH` frames and are subject to
the same rule.

> An earlier revision of this section described that queue as
> `mpsc::channel(ingest.max_queued_batches)`, default 512. That key no longer
> exists. The count-based bound was replaced precisely because of the arithmetic
> in point 1 below, and a slot count of 4,096 now survives only as a secondary
> guard against an unbounded number of *tiny* frames, which the byte budget alone
> would permit.

The forwarding path MUST behave differently in three ways.

**1. The bound must be in bytes, not messages.** A 512-message queue was sized for
`LOG_BATCH`, roughly 2,000 records. Five hundred and twelve `BLOCK` messages at 1.4 MB
each is over 700 MB of resident memory, and a pathological block is ten times that.
A count-based bound is not a bound when message sizes differ by two orders of
magnitude. The forwarding path MUST use its own queue, bounded by bytes, sized in
blocks. That is `forward.max_queued_bytes`, and its estimate counts each queued
block's sync entries as well as its payload, because on a corpus with many
templates those are not a rounding error.

**2. Dropping is wrong here — on the receiving side.** For `LOG_BATCH`, dropping
under pressure is correct: the data exists nowhere else and the alternative is
blocking the host application. For `BLOCK`, the data is already durable in the
forwarder's day file and the forwarder can retry. Dropping throws away recoverable
data to save a queue slot. A collector MUST NOT drop a block to relieve pressure; it
stops reading the socket instead, and lets the forwarder wait. That is what this
build does — a `BLOCK` frame waits on the same byte budget as everything else.

The *sender's* queue is the opposite, deliberately: it drops its oldest entry
rather than block. It has to, because back-pressuring the sender would back-pressure
the writer thread and therefore local ingest, which point 4 below forbids outright.
Mechanically the hand-off from writer to forwarder is an unbounded channel that
never blocks, and `forward.max_queued_bytes` is enforced inside the forwarder task
against its own pending deque. Dropping is only defensible there because the block
remains in local storage — which is why the missing "read it back" path turns a
defensible choice into real loss of the upstream copy.

**3. An explicit credit window, not just TCP.** `SERVER_HELLO` advertises
`max_inflight_blocks`, and a forwarder MUST NOT have more than that many blocks sent
but unacknowledged. TCP backpressure alone is not enough: the kernel's socket buffer
is not sized in blocks, so "stop reading" bounds bytes in flight only by accident,
and a collector that stops reading with an unknown number of blocks already in flight
cannot bound its own recovery. A small window — 2 to 4 is a reasonable default, which
is 2.8 to 5.6 MB and up to a million events in flight — makes the bound explicit and
symmetric, and is what makes "stop reading the socket" safe rather than a way to
deadlock.

This is implemented on both ends: the effective window is
`min(forward.max_inflight_blocks, SERVER_HELLO.max_inflight_blocks)`, with a floor
of 1 so an advertised 0 cannot deadlock the sender. A collector in this build
advertises a fixed 4 rather than a configured value.

Two further requirements:

* **4.** Forwarding MUST NOT stall the forwarder's local ingest. The local store is
  the source of truth; the forwarding reader is a separate task, and a collector
  that is down or slow MUST have no effect on the SDK clients connected to the
  forwarder. `crates/agent/tests/forward.rs::an_unreachable_collector_does_not_stall_ingest`
  is the test.
* The per-connection outbound channel is still unbounded (the `out` sender each
  connection is given in `serve_conn`). That is acceptable for acknowledgement
  traffic, which is tens of bytes per fsync interval, and this document does not
  change it — but a future control frame that carries bulk data would have to
  revisit it.

A forwarder SHOULD send `PING` on an idle connection and require `PONG`, because a
collector stalled inside a reseal is indistinguishable at the socket level from a
collector that is merely idle. Neither frame is implemented (§ *Frame types*), so
this build cannot yet tell those two apart.

## Authentication

**Forwarding is authenticated from version 5. The SDK path is not, and this section
does not describe it** — an SDK client on a Unix socket is a local process and the
socket is the trust boundary, exactly as `SECURITY.md` says.

### The exchange

```
  forwarder                                   collector
     HELLO (v5, roles bit1, sender_id) ----->
           <----- SERVER_HELLO   modes = 0, nonce, NO resume_after
     AUTH  proof ------------------------->
           <----- SERVER_HELLO   modes = reseal, resume_after
     BLOCK ------------------------------->
```

Three frames, not two, and the third is not ceremony. **The sender speaks first**,
so a credential carried in `HELLO` could only ever be a static secret — there would
be nothing yet to bind it to. There is no TLS under this connection, so a static
secret in the clear is owned forever by anyone who watches one handshake and
replayed at leisure. Fluentd, NATS, Kafka, PostgreSQL and MongoDB all arrive at a
nonce challenge for the same reason.

### Why this needed a version bump

This is the load-bearing part, and it is a consequence of two rules stated earlier
in this document rather than of anything about cryptography:

* § *Framing*: **a frame of an unknown type MUST be ignored.**
* § *0x01 HELLO*: **a receiver MUST ignore trailing bytes it does not recognise.**

So a credential appended to `HELLO` is silently dropped by a version-4 receiver, and
a brand-new credential frame is silently dropped by a version-4 receiver, and in
both cases it then accepts blocks having checked nothing — with neither end able to
tell. Both obvious extension points are traps, and they are traps *because* of rules
this protocol needs for other reasons and is not going to give up.

The only mechanism that holds is the one § *Version compatibility* already names for
forwarding itself: **no capability frame, no blocks**. A version-4 receiver refuses
`protocol_version` 5 by closing the connection, which is loud, happens before
anything is sent, and cannot be misread. The sender refusing is the guarantee; the
receiver checking is not.

It follows that:

* A forwarder MUST declare `protocol_version` 5 or higher. Declaring 4 to reach an
  older receiver is forbidden for the same reason declaring 3 was: it lands in the
  silent-loss row.
* A receiver MUST refuse every mode to a connection that declares the forwarder role
  below version 5. Accepting one would make the credential optional — declare 4 and
  the check is gone.
* A forwarder MUST check the `protocol_version` in `SERVER_HELLO` before believing
  anything else in it. Enough of the version-4 layout lines up with the version-5
  one that a careless sender could read a usable mode out of an old receiver's
  frame.

### The credential

`logpress auth add` mints a `sender_id` and a 256-bit `secret` on the **receiving**
instance, prints both once, and stores neither in the clear. Many credentials may be
active at once, which is what makes rotation need no downtime: add, move senders,
revoke.

The secret never crosses the wire. What the receiver stores is not the secret and
also not the HMAC key, and the difference is the whole reason there are two hashes:

```
  client_key  = SHA-256("logpress/forward-client-key/v1" || secret)
  stored_key  = SHA-256("logpress/forward-secret/v1"     || client_key)

  proof       = client_key XOR HMAC-SHA256(stored_key,
                                "logpress/forward-auth/v1" || nonce)
```

`forward_senders.secret_hash` holds `stored_key`. A receiver verifies by recovering
`client_key' = proof XOR HMAC-SHA256(stored_key, ...)` and accepting only if
`SHA-256("logpress/forward-secret/v1" || client_key')` equals `stored_key`, compared
in constant time.

That is PostgreSQL's SCRAM-SHA-256 shape, minus the salt and iteration count, which
buy nothing against a secret that is 256 random bits from the OS rather than
something a person chose. It gives two properties a single hash cannot give both of:

* a recorded handshake is worthless against the next connection, because the nonce
  never repeats;
* a **copied `meta.db` is worthless too**, because checking a proof needs
  `stored_key` and making one needs `client_key`, and `stored_key` is a hash of it.

A receiver MUST NOT distinguish, on the wire, between "no such sender", "revoked"
and "wrong proof". All three are `modes = 0` and no resume mark. Telling them apart
would hand an attacker an oracle for which credentials exist.

### What is still a claim

Every other identity a forwarder declares — `forwarder_id`, `origin_host`,
`origin_attrs`, `services` — remains a claim, and this document says so at each
point. Version 5 authenticates *which credential* a connection holds. It does not
bind that credential to a `forwarder_id`, and nothing in the block acceptance path
may be built to trust a declared value. `forward_senders.tenant` is reserved for the
binding that would change this and is unused.

There is still **no TLS**. The proof is safe in the clear by construction; the log
records in the blocks that follow it are not. On anything but a private link, run
the hop over a tunnel.

### What this does not cover

* The SDK path. A `LOG_BATCH` on a Unix socket is unauthenticated by design.
  Nothing in this document's client-to-agent frames can prove where a record came
  from, and the trusted host is what stands in for that proof.
* Authorization. There is one credential class and no tenancy.

A receiver on a network endpoint MUST refuse `TEMPLATE_REG`, `KEY_REG` and
`LOG_BATCH` and close the connection. Those three frames are the SDK and only the
SDK — a forwarder sends `HELLO`, `AUTH`, the three `_SYNC` frames and `BLOCK`, and
never one of these — and there is nothing on a network endpoint for the trusted
host to mean. There is no refusal frame to send: `BLOCK_REJECT` is a block's, and
the close is the whole answer. A sender that needs to cross a machine boundary
writes to an agent on its own host and forwards from there.

## Client behaviour

- Bounded in-memory buffer. On overflow, **drop oldest** and increment a counter;
  never block the host application and never throw into it.
- If the agent is absent or the socket closes, buffer up to the bound, emit **one**
  warning, and keep dropping silently after that. Reconnect with backoff, and on
  reconnect re-send HELLO and all registrations before any batch.
- Flush on a timer (default 100 ms), on buffer pressure, and on process exit.

## Agent behaviour

- Append accepted batches to the WAL, group-commit with a 100 ms fsync interval, and
  ACK only after fsync returns.
- Decode records into `logpress_codec::event::Event`, feed the existing `BlockBuilder`,
  and seal into per-day SQLite files.
- A malformed frame closes that connection only; other connections are unaffected.

## Forwarder behaviour

- Store locally first. A block is forwarded only after it has been sealed and written
  to the local day file; the local store is the queue and the source of truth.
- Connect, send HELLO with `protocol_version = 5`, `roles` bit1 and its `sender_id`,
  and **wait for `SERVER_HELLO`**. Send no `BLOCK` before the *post-authentication*
  one arrives. A close, or a silence longer than the handshake timeout, is a
  permanent configuration error: warn once, do not retry at a lower version.
- Answer the challenge with `AUTH` before anything else. Refuse the connection if the
  receiver's `protocol_version` is below 5, if it offered a mode without a challenge,
  or if it offered a mode without a `resume_after`.
- The whole three-frame exchange fits inside one `forward.handshake_timeout_ms`. The
  added round trip is per *connection*, not per block.
- Resume from `resume_after + 1`, in ascending `block_seq`, at most
  `max_inflight_blocks` unacknowledged.
- Before each block, send whatever `TEMPLATE_SYNC`, `KEY_SYNC` and `GDICT_SYNC`
  entries it cites and that have not been sent on this connection.
- Never forward a block with a trained zstd dictionary, and never forward one larger
  than `max_block_frame_bytes`.
- On a permanent `BLOCK_REJECT`, count it, warn once per reason code, and advance.
  Never retry it.
- A collector that is down or slow MUST have no effect on local ingest.

## Collector behaviour

- Send `SERVER_HELLO` first, always, including when refusing.
- Challenge every connection that declares the forwarder role, and admit no `BLOCK`
  from one that has not answered. Refuse every mode to a forwarder below version 5,
  to one with no usable `sender_id`, and to one whose proof does not verify.
- Never report `resume_after` before the proof verifies.
- Reject `BLOCK` from any connection that declared `protocol_version` below 4.
- Verify `content_hash`, then the column directory for trained dictionaries, then
  duplicate suppression, then decode. Cross-check `n_events` and the timestamp bounds
  against the decode and reject on mismatch.
- Decode with the **forwarder's** template, key and global-dictionary tables, as
  received on this connection — never with its own.
- Re-encode via `push_templated` into its own `BlockBuilder`, folding the origin
  fields into the interned resource so attribution survives the re-seal.
- WAL the accepted frame and the syncs it depended on, fsync, then `BLOCK_ACK`.
- Bound the forwarding queue in bytes, and stop reading the socket rather than
  dropping a block.

## What this build implements

The two lists above are the contract. This one is the state of
`crates/agent/` against it, so a reader can tell a specification from a
description without reading the code. Each row links to the section that explains
it.

| Requirement | State |
|---|---|
| Frames, payload layouts, and the three handshake frames | **as specified** |
| Authenticated forwarding: challenge, proof, refusal | **as specified** — § *Authentication*, and the load-bearing tests are `an_unauthenticated_forwarder_gets_no_block_in` and `the_pre_auth_capability_frame_carries_no_resume_point` |
| `ack_ranges` in `SERVER_HELLO` | **reserved, never sent** — the slot exists so a gap-aware mark needs no version 6 |
| Reseal: decode with the sender's tables, re-intern every id | **as specified** — § *Receive modes*, and the load-bearing test is `colliding_ids_from_two_forwarders_do_not_merge` |
| `GDICT_SYNC` resolved as a sparse subset, unsynced id refused | **as specified** — § *0x08 GDICT_SYNC* |
| Origin identity reaching the re-sealed events | **as specified**, in an ad-hoc blob encoding — § *How the originating agent's identity travels* |
| `content_hash` verified before decode; `n_events` cross-checked | **as specified** |
| Credit window, byte-bounded queues, no effect on local ingest | **as specified** — § *Flow control and backpressure* |
| Handshake refusal is loud, and no block precedes `SERVER_HELLO` | **as specified**, plus a timeout this document did not require |
| Timestamp bounds cross-checked | **not implemented** — § *Which sidecar fields are required* |
| Trained-dictionary scan, either side | **not implemented**; refused as `malformed` instead — § *Trained dictionaries are refused* |
| `too_large` reject; oversized block re-sealed smaller | **not implemented**; the connection closes and the block is dropped — § *The 16 MiB frame cap* |
| Specific reject reasons beyond four | **not implemented** — § *0x85 BLOCK_REJECT* |
| fsync before `BLOCK_ACK`; replay of forwarding WAL records | **not implemented** — § *0x84 BLOCK_ACK* |
| Persisted duplicate-suppression high-water mark | **not implemented** — § *Block identity and duplicate suppression* |
| Resume by re-reading local storage; at-least-once delivery | **not implemented**, and the largest gap — § *Tiered forwarding* |
| `TEMPLATE_SYNC` split across frames; redefinition closes the connection | **not implemented** — § *0x06 TEMPLATE_SYNC* |
| `PING`/`PONG` keepalives | **not implemented** — § *Frame types* |
| `remap` receive mode | **not implemented**, and specified only on paper — § *Receive modes* |
