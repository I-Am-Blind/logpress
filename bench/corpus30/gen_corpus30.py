#!/usr/bin/env python3
"""Generate a 30-day, multi-service log corpus that is deliberately ugly.

The defaults are skewed, not uniform, matching the shape production logs
actually have: one service dominates volume, template frequency is a power
law, instance ids turn over, some lines are malformed, errors arrive in
clusters. Every property is a flag, so it can be turned off and measured
rather than argued about.

The distributions are chosen from published descriptions of real corpora, not
fitted to one -- no month-scale public log corpus exists to fit to. Absolute
throughput and compression measured on this corpus are facts about this
generator; rankings and deltas are what is worth quoting.

TWO OUTPUT FORMATS
------------------
  text/YYYYMMDD.log         one record per line, for `logpress ingest-file`.
  otlp/YYYYMMDD.otlpstream  length-prefixed OTLP `ExportLogsServiceRequest`
                            messages, for the HTTP and gRPC receivers.

Both describe the same records but do NOT produce the same store: only the
OTLP path can produce a multi-day store, since `ingest-file` stamps its own
timestamps a millisecond apart from a fixed base. In text form the service,
instance and trace id are inside the line; in OTLP form they are resource
attributes and record fields. Neither carries record-level attributes.

REPEAT RUNS ARE LOAD-BEARING
-----------------------------
The block builder collapses a row that differs from its predecessor only in
timestamp into a REPEAT bit (`crates/codec/src/block/build.rs`). Error storms
here emit runs of identical lines so that path is exercised at all.
`--storm-repeat-fraction 0` turns the runs off while drawing exactly the same
random numbers in the same order, so an A/B on it isolates that one property.

REPRODUCIBILITY
----------------
Nothing here depends on the clock, host, process or output path. Given the
same arguments the bytes are identical: `manifest.json` records every
parameter and `SHA256SUMS` records every file. `build.sh` verifies this by
regenerating and comparing, rather than asserting it.
"""

import argparse
import hashlib
import json
import math
import os
import random
import struct
import sys
import time
from bisect import bisect_right
from itertools import islice

# ------------------------------------------------------------------ vocabulary

# More names than the default uses, so `--services` can be raised without the
# generator inventing names at runtime. Order is volume order: the first is the
# one that gets `--dominant-share`.
SERVICE_CATALOGUE = [
    "checkout-api", "payments", "inventory", "search", "notifier",
    "auth", "shipping", "recommendations", "pricing", "media-proxy",
    "admin-console", "cron-batch", "fraud-scoring", "loyalty", "tax-service",
]

NAMESPACES = ["storefront", "storefront", "storefront", "platform", "batch"]

# Template bodies are (form, component, action) triples, with enough product
# to give --templates 11800 distinct text. Component and action words are
# baked into the template; only the slots vary.
#
# No entry may contain TRACE, DEBUG, INFO, WARN, ERROR or FATAL as a word:
# mined.rs::severity_of scans the first 80 bytes of a text line for those and
# takes the first it finds, which could override the line's real level.
COMPONENTS = [
    "order", "payment", "reservation", "cart", "session", "webhook",
    "shipment", "invoice", "index segment", "cache entry", "connection",
    "consumer group", "partition", "snapshot", "token", "quote", "batch",
    "job", "message", "advisory lock", "refund", "coupon", "manifest",
    "upload", "thumbnail", "price list", "tax rule", "ledger entry",
]
ACTIONS = [
    "created", "updated", "authorised", "declined", "reserved", "released",
    "flushed", "expired", "retried", "queued", "dispatched", "acknowledged",
    "rejected", "committed", "rolled back", "reloaded", "evicted",
    "compacted", "rebalanced", "throttled", "deduplicated", "promoted",
    "quarantined", "settled", "reconciled", "archived",
]
REASONS = [
    "upstream timeout", "insufficient funds", "out of stock",
    "schema mismatch", "duplicate key", "rate limit reached",
    "connection reset by peer", "checksum mismatch", "lease lost",
    "quota exceeded", "malformed payload", "unreachable replica",
]

# `{c}` and `{a}` are the component and action words, fixed once per template.
# Everything in angle brackets is a slot whose value changes on every line.
FORMS = [
    "{c} <uuid> {a} in <ms>ms",
    "{c} <uuid> {a} for customer <uuid>",
    "{c} <uuid> {a} after <int> attempts, <ms>ms elapsed",
    "{a} {c} <uuid>: <reason>",
    "{c} <uuid> {a}, <int> of <int> items, <money> USD",
    "{c} <hex> {a} by <host> in <ms>ms",
    "{c} <uuid> {a}; next retry in <ms>ms",
    "{a} {c} for tenant <uuid> (<int> rows, <bytes> bytes)",
    "{c} <sku> {a}, quantity <int>, warehouse <int>",
    "{c} <uuid> {a} from <ip> with status <status>",
    "{a} {c} <uuid> on partition <int>, offset <int>",
    "{c} <uuid> {a} in <sec>s, <float> per second",
    "{a} {c} <path> (<bytes> bytes, <ms>ms)",
    "{c} <uuid> {a}: <reason> (attempt <int>)",
    "{c} <hex> {a} for order <uuid>, <money> USD",
    "{a} {c} <int>, lag <int> messages",
]

PATHS = [
    "/api/v1/orders", "/api/v1/orders/<uuid>", "/api/v1/customers/<uuid>",
    "/api/v1/products", "/api/v1/cart/<uuid>/items", "/api/v1/search",
    "/api/v1/payments/<uuid>/capture", "/api/v1/shipments/<uuid>",
    "/internal/healthz", "/internal/metrics",
]
STATUS = ([200] * 70 + [201] * 6 + [204] * 4 + [301, 304] * 3
          + [400, 401, 403, 404, 409, 422] * 2 + [429] + [500, 502, 503, 504])

# A stack trace is one record made of several text lines: an indented line
# folds into the record above it, matching crates/ingest/src/mined.rs::Records.
# Frame sets are few and repeated, since real stacks repeat and the store
# dedups them.
EXCEPTIONS = [
    ("java.lang.IllegalStateException", "connection pool exhausted after <ms>ms"),
    ("java.net.SocketTimeoutException", "read timed out contacting upstream"),
    ("com.example.PaymentException", "gateway rejected token <hex>"),
    ("java.lang.NullPointerException",
     'Cannot invoke "com.example.Order.total()" because "order" is null'),
    ("java.util.concurrent.TimeoutException", "future did not complete in <ms>ms"),
]
FRAME_SETS = [
    ["\tat com.example.payments.GatewayClient.charge(GatewayClient.java:142)",
     "\tat com.example.payments.PaymentService.authorise(PaymentService.java:88)",
     "\tat com.example.api.CheckoutController.submit(CheckoutController.java:61)",
     "\tat java.base/java.lang.Thread.run(Thread.java:840)"],
    ["\tat com.example.inventory.ReservationStore.reserve(ReservationStore.java:203)",
     "\tat com.example.inventory.InventoryService.hold(InventoryService.java:57)",
     "\tat com.example.api.CartController.addItem(CartController.java:119)",
     "\tat java.base/java.lang.Thread.run(Thread.java:840)"],
    ["\tat com.example.db.ConnectionPool.acquire(ConnectionPool.java:311)",
     "\tat com.example.db.Repository.query(Repository.java:74)",
     "\tat com.example.orders.OrderRepository.findById(OrderRepository.java:29)",
     "\tat com.example.api.OrderController.get(OrderController.java:44)",
     "\tat java.base/java.lang.Thread.run(Thread.java:840)"],
]

# Fragments spliced in before the double-encode that makes a mojibake line.
# Without something non-ASCII, double-encoding ASCII is a no-op and the
# "wrong encoding" kind would quietly test nothing.
#
# "Ångström" is kept even though it's the awkward one: "Å" is C3 85, so
# double-encoding it yields "Ã" followed by U+0085 (NEL), which Python's
# str.splitlines() treats as a line break and Rust's \n split does not. A
# loader using splitlines() will miscount lines -- split on b"\n" instead.
NON_ASCII = ["café", "naïve", "Müller", "Ø-ring", "北京", "€1 200", "Ångström"]

# How the malformed share breaks down. Not four more flags: the shares matter
# far less than the fact that the lines are there, and four knobs for one
# property would be four things to get wrong. Copied into the manifest so a
# reader does not have to open this file to find them.
MALFORMED_MIX = [
    ("truncated", 0.40),   # a writer that died mid-line
    ("mojibake", 0.25),    # bytes decoded with the wrong charset, then re-encoded
    ("no_prefix", 0.25),   # output from something that is not a logger at all
    ("overlong", 0.10),    # a payload dumped into the log
]

B64 = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"
SEVERITY_NAME = {5: "DEBUG", 9: "INFO", 13: "WARN", 17: "ERROR", 21: "FATAL"}

# A template is a line of code, and a line of code logs at one level, so the
# severity is drawn once when the template is minted rather than per line.
TEMPLATE_SEVERITY = [(5, 0.06), (9, 0.66), (13, 0.16), (17, 0.11), (21, 0.01)]

SECOND = 1000
MINUTE = 60 * SECOND
DAY_MS = 24 * 60 * MINUTE
SCOPE_NAME = "logpress/corpus30"


# Hand-encoded from the OTLP field numbers, like bench/otlp-collector/send.py:
# needing the protobuf runtime installed to regenerate the corpus would be a
# worse reproducibility story than thirty lines of varint.

def uv(v):
    out = bytearray()
    while v >= 0x80:
        out.append((v & 0x7F) | 0x80)
        v >>= 7
    out.append(v)
    return bytes(out)


def tag(field, wire):
    return uv((field << 3) | wire)


def ld(field, payload):
    return tag(field, 2) + uv(len(payload)) + payload


def fx64(field, value):
    return tag(field, 1) + struct.pack("<Q", value)


def any_str(s):
    return ld(1, s.encode("utf-8"))


def key_value(k, v):
    return ld(1, k.encode("utf-8")) + ld(2, any_str(v))


def resource_logs(attrs, records):
    """The body of one `ResourceLogs` holding one `ScopeLogs`.

    Returned unwrapped: the caller adds the `ld(1, ...)` that makes it a
    member of the request's repeated field.

    A new one is emitted on every (service, instance) change, not once per
    service per request: grouping by service would reorder the store into
    service-major order, making that column trivially compressible.
    """
    res = b"".join(ld(1, key_value(k, v)) for k, v in attrs)
    scope = ld(1, ld(1, SCOPE_NAME.encode("utf-8")))
    return ld(1, res) + ld(2, scope + b"".join(records))


def log_record(ts_nanos, severity, body, trace_id, span_id):
    """One `LogRecord`.

    `observed_time_unix_nano` is absent: the receiver falls back to
    `time_unix_nano` when it is zero (`crates/otlp/src/lib.rs::event_from`).

    `severity_text` is absent too: the agent stores it only when it differs
    from the name the number derives, so sending "INFO" would be wire bytes
    for a field that gets dropped.
    """
    out = [fx64(1, ts_nanos), tag(2, 0) + uv(severity), ld(5, any_str(body))]
    if trace_id is not None:
        out.append(ld(9, trace_id))
        out.append(ld(10, span_id))
    return ld(2, b"".join(out))


# ----------------------------------------------------------------- small maths

def zipf_weights(n, exponent):
    w = [1.0 / ((i + 1) ** exponent) for i in range(n)]
    total = sum(w)
    return [x / total for x in w]


def cumulative(weights):
    out, running = [], 0.0
    for w in weights:
        running += w
        out.append(running)
    # Guard the last edge against floating-point drift, so a draw of 0.999...
    # can never fall past the end of the table.
    if out:
        out[-1] = 1.0
    return out


def pick(cum, u):
    return bisect_right(cum, u)


def days_from_civil(y, m, d):
    """Howard Hinnant's days-from-civil, mirroring `crates/store/src/lib.rs`.

    The same arithmetic on both sides means a day boundary here and a day file
    in the store are the same instant rather than nearly the same one.
    """
    y -= m <= 2
    era = (y if y >= 0 else y - 399) // 400
    yoe = y - era * 400
    doy = (153 * (m + (-3 if m > 2 else 9)) + 2) // 5 + d - 1
    doe = yoe * 365 + yoe // 4 - yoe // 100 + doy
    return era * 146097 + doe - 719468


def civil_from_days(z):
    z += 719468
    era = (z if z >= 0 else z - 146096) // 146097
    doe = z - era * 146097
    yoe = (doe - doe // 1460 + doe // 36524 - doe // 146096) // 365
    y = yoe + era * 400
    doy = doe - (365 * yoe + yoe // 4 - yoe // 100)
    mp = (5 * doy + 2) // 153
    d = doy - (153 * mp + 2) // 5 + 1
    m = mp + (3 if mp < 10 else -9)
    return y + (m <= 2), m, d


def weekday(days):
    """0 is Monday. 1970-01-01 was a Thursday, hence the offset."""
    return (days + 3) % 7


def iso_date(days):
    return "%04d-%02d-%02d" % civil_from_days(days)


def day_stamp(days):
    return "%04d%02d%02d" % civil_from_days(days)


def clock(ms_of_day):
    ms = ms_of_day % 1000
    s = ms_of_day // 1000
    return "%02d:%02d:%02d.%03d" % (s // 3600, (s // 60) % 60, s % 60, ms)


def minute_quotas(day_records, amplitude, peak_hour):
    """Split a day's records across its 1,440 minutes on a diurnal curve.

    Cumulative rounding rather than per-minute rounding, so the parts add up to
    the whole exactly instead of drifting by a few hundred lines a day.
    """
    w = [1.0 + amplitude * math.cos(2 * math.pi * (m / 1440.0 - peak_hour / 24.0))
         for m in range(1440)]
    total = sum(w)
    quotas, run, prev = [], 0.0, 0
    for x in w:
        run += x
        at = int(round(day_records * run / total))
        quotas.append(at - prev)
        prev = at
    return quotas


# -------------------------------------------------------------------- templates

class Template:
    """A compiled message shape: the literal parts, and the slots between."""

    __slots__ = ("parts", "slots", "severity", "text")

    def __init__(self, text, severity):
        self.severity = severity
        self.text = text
        parts, slots, rest = [], [], text
        while True:
            lo = rest.find("<")
            if lo < 0:
                parts.append(rest)
                break
            hi = rest.index(">", lo)
            parts.append(rest[:lo])
            slots.append(rest[lo + 1:hi])
            rest = rest[hi + 1:]
        self.parts, self.slots = parts, slots


def build_templates(rnd, shares, count, min_error_templates=3):
    """Mint `count` distinct templates and give each service a private slice.

    Services do not share templates, because services do not share code.
    Slice sizes follow the volume shares, which is what makes the global
    template distribution a power law with a long tail rather than a cliff
    at the end of one service's list.
    """
    combos = [(f, c, a) for f in range(len(FORMS))
              for c in range(len(COMPONENTS)) for a in range(len(ACTIONS))]
    if count > len(combos):
        sys.exit(f"--templates {count} exceeds the {len(combos)} distinct shapes this "
                 f"grammar can make; widen FORMS, COMPONENTS or ACTIONS first")
    rnd.shuffle(combos)
    combos = combos[:count]

    # Proportional, then hand the rounding remainder round-robin. The floor
    # keeps a half-a-percent service from owning one template and emitting the
    # same line for thirty days.
    floor = min_error_templates * 3
    quota = [max(floor, int(count * s)) for s in shares]
    while sum(quota) > count:
        quota[quota.index(max(quota))] -= 1
    for i in range(count - sum(quota)):
        quota[i % len(quota)] += 1

    sev_cum = cumulative([p for _, p in TEMPLATE_SEVERITY])
    per_service, at = [], 0
    for n in quota:
        group = []
        for form, comp, action in combos[at:at + n]:
            text = FORMS[form].format(c=COMPONENTS[comp], a=ACTIONS[action])
            group.append(Template(text, TEMPLATE_SEVERITY[pick(sev_cum, rnd.random())][0]))
        at += n
        # A service with no error template could have neither an error session
        # nor a storm, which would drop it out of two of the properties this
        # corpus exists to carry.
        short = min_error_templates - sum(1 for t in group if t.severity >= 17)
        for i in range(max(0, short)):
            group[-(i + 1)].severity = 17
        per_service.append(group)
    return per_service


# ------------------------------------------------------------------------ fleet

class Fleet:
    """Kubernetes-style instance identity, including the churn.

    Pods expire on a spread schedule, and a redeploy renames all of a
    service's pods at once and bumps `service.version` -- a fixed instance
    set would not exercise dictionary growth from churn.

    Its clock is milliseconds since the first day of the corpus, not into
    the current day: a per-day clock would put every pod's expiry
    permanently in the future after day one, and the churn would stop.
    """

    def __init__(self, rnd, services, per_service, lifetime_ms, redeploy_ms):
        self.rnd = rnd
        self.lifetime_ms = lifetime_ms
        self.redeploy_ms = redeploy_ms
        self.minted = 0
        self.redeploys = 0
        self.state = {}
        for svc in services:
            rs = self._hash()
            self.state[svc] = {
                "rs": rs,
                "version": 1,
                "namespace": NAMESPACES[len(self.state) % len(NAMESPACES)],
                "next_redeploy": redeploy_ms,
                "pods": [self._pod(svc, rs, 0) for _ in range(per_service)],
            }

    def _hash(self):
        return "".join(self.rnd.choice("0123456789abcdef") for _ in range(9))

    def _pod(self, svc, rs, now_ms):
        self.minted += 1
        suffix = "".join(self.rnd.choice("bcdfghjklmnpqrstvwxz2456789") for _ in range(5))
        # Lifetimes are spread rather than fixed, or every pod in a service
        # would turn over on the same millisecond forever.
        life = int(self.lifetime_ms * (0.4 + 1.2 * self.rnd.random()))
        return [f"{svc}-{rs}-{suffix}", now_ms + life]

    def instance(self, svc, now_ms):
        st = self.state[svc]
        if now_ms >= st["next_redeploy"]:
            st["rs"] = self._hash()
            st["version"] += 1
            st["next_redeploy"] = now_ms + self.redeploy_ms
            st["pods"] = [self._pod(svc, st["rs"], now_ms) for _ in st["pods"]]
            self.redeploys += 1
        pods = st["pods"]
        i = self.rnd.randrange(len(pods))
        if now_ms >= pods[i][1]:
            pods[i] = self._pod(svc, st["rs"], now_ms)
        return pods[i][0], st["version"], st["namespace"]


# ------------------------------------------------------------------ slot values

class Values:
    """Slot values, drawn from bounded pools wherever a real system would reuse.

    A generator that invents a fresh UUID on every line carries irreducible
    entropy that caps any lossless codec's ratio. Real ids recur -- an order
    id appears again as the order moves -- so pools here are bounded and
    draws are skewed towards the recently minted end.
    """

    def __init__(self, rnd, pool_size):
        self.rnd = rnd
        self.size = pool_size
        self.ids = [self._uuid() for _ in range(pool_size)]
        self.hexes = [self._hex(16) for _ in range(max(1, pool_size // 4))]
        self.hosts = [f"node-{i:03d}.eu-west-1.internal" for i in range(64)]
        self.at = 0

    def _uuid(self):
        h = "%032x" % self.rnd.getrandbits(128)
        return f"{h[:8]}-{h[8:12]}-{h[12:16]}-{h[16:20]}-{h[20:]}"

    def _hex(self, n):
        return "%0*x" % (n, self.rnd.getrandbits(n * 4))

    def uuid(self):
        # A third of the draws mint a new id and retire an old one; the rest
        # reuse, biased towards the recent end of the pool.
        if self.rnd.random() < 0.33:
            self.ids[self.at % self.size] = self._uuid()
            self.at += 1
        return self.ids[int(abs(self.rnd.gauss(0, self.size / 3.0))) % self.size]

    def slot(self, kind):
        r = self.rnd
        if kind == "uuid":
            return self.uuid()
        if kind == "hex":
            return self.hexes[r.randrange(len(self.hexes))]
        if kind == "int":
            return str(r.randint(1, 9999))
        if kind == "ms":
            return str(r.randint(1, 8000))
        if kind == "sec":
            return str(r.randint(1, 900))
        if kind == "bytes":
            return str(r.randint(120, 9_000_000))
        if kind == "money":
            return "%d.%02d" % (r.randint(1, 4000), r.randint(0, 99))
        if kind == "float":
            return "%.3f" % (r.random() * 1000)
        if kind == "sku":
            return "SKU-%06d" % r.randint(1, 99999)
        if kind == "ip":
            return "%d.%d.%d.%d" % (r.randint(1, 223), r.randint(0, 255),
                                    r.randint(0, 255), r.randint(1, 254))
        if kind == "status":
            return str(r.choice(STATUS))
        if kind == "host":
            return self.hosts[r.randrange(len(self.hosts))]
        if kind == "reason":
            return r.choice(REASONS)
        if kind == "path":
            p = r.choice(PATHS)
            return p.replace("<uuid>", self.uuid()) if "<uuid>" in p else p
        raise AssertionError(f"unknown slot kind {kind!r}")

    def render(self, tmpl):
        parts, out = tmpl.parts, [tmpl.parts[0]]
        for i, kind in enumerate(tmpl.slots):
            out.append(self.slot(kind))
            out.append(parts[i + 1])
        return "".join(out)


# -------------------------------------------------------------------- malformed

def pick_malformed(rnd):
    u, run = rnd.random(), 0.0
    for kind, share in MALFORMED_MIX:
        run += share
        if u < run:
            return kind
    return MALFORMED_MIX[-1][0]


def malform(rnd, body, kind, overlong_max):
    """Break a line the way production breaks lines.

    "Wrong encoding" is mojibake, not invalid bytes: invalid UTF-8 cannot be
    represented in either output format, so both would refuse the corpus
    outright. Mojibake is also what a real pipeline produces -- bytes
    decoded with the wrong charset and re-encoded, not raw garbage.
    """
    if kind == "truncated":
        return body[:max(1, int(len(body) * (0.25 + 0.6 * rnd.random())))]
    if kind == "mojibake":
        at = rnd.randrange(1, max(2, len(body)))
        spliced = body[:at] + rnd.choice(NON_ASCII) + body[at:]
        return spliced.encode("utf-8").decode("latin-1") + rnd.choice(["", "�"])
    if kind == "no_prefix":
        # Shaped like the output of something that is not a logger: no
        # timestamp, no level, no service. The leading character is forced
        # non-whitespace so the record framing still sees a new record.
        return ">>> " + body
    if kind == "overlong":
        n = int(math.exp(rnd.uniform(math.log(512), math.log(overlong_max))))
        return "payload dump follows: " + "".join(rnd.choice(B64) for _ in range(n))
    raise AssertionError(f"unknown malformed kind {kind!r}")


def frame_safe(body):
    """Make a mangled body obey the record framing rules.

    Two rules from `crates/ingest/src/mined.rs::Records`: a record's first
    line must not start with whitespace, and every later line must, since an
    unindented line starts a new record. Truncating a stack trace can leave
    a line that breaks this and silently splits one record into two.
    """
    if "\n" not in body:
        return body.lstrip(" \t") or "?"
    lines = body.split("\n")
    head = lines[0].lstrip(" \t") or "?"
    out = [head]
    for line in lines[1:]:
        if not line.strip():
            continue
        out.append(line if line[0] in " \t" else "\t" + line)
    return "\n".join(out)


# A unit is the smallest thing that must stay contiguous in the output: one
# request's lines, or one run of identical storm lines. Scheduling at unit
# granularity keeps a trace's lines adjacent and a repeat run unsplit.
#
# A record is a tuple, not an object, since there are millions of them:
#   (severity, body, trace_id, span_id, malformed_kind, template_text)

REC_SEV, REC_BODY, REC_TRACE, REC_SPAN, REC_KIND, REC_TEMPLATE = range(6)


class Storm:
    """One template firing far above its baseline, from one pod, for a while.

    The rate is `--storm-multiplier` times the template's own baseline,
    floored at `--storm-rate-floor-per-min`: a rare error template's baseline
    can be well under a line a minute, where even a large multiplier still
    isn't a storm without the floor.
    """

    __slots__ = ("service_index", "template", "instance", "version", "namespace",
                 "start_minute", "minutes", "per_minute")

    def __init__(self, service_index, template, instance, version, namespace,
                 start_minute, minutes, per_minute):
        self.service_index = service_index
        self.template = template
        self.instance = instance
        self.version = version
        self.namespace = namespace
        self.start_minute = start_minute
        self.minutes = minutes
        self.per_minute = per_minute


class Corpus:
    def __init__(self, args):
        self.a = args
        self.rnd = random.Random(args.seed)
        # A separate stream for the repeat coin, so `--storm-repeat-fraction 0`
        # changes whether a storm line repeats and changes nothing else. Every
        # other draw stays on the same sequence, which is what makes the two
        # corpora a controlled pair rather than two different corpora.
        self.repeat_rnd = random.Random(args.seed ^ 0x5EA1)

        if args.services > len(SERVICE_CATALOGUE):
            sys.exit(f"--services {args.services} exceeds the "
                     f"{len(SERVICE_CATALOGUE)} names in SERVICE_CATALOGUE")
        self.services = SERVICE_CATALOGUE[:args.services]
        tail = zipf_weights(args.services - 1, args.service_zipf) if args.services > 1 else []
        self.shares = [args.dominant_share] + [w * (1.0 - args.dominant_share) for w in tail]
        self.service_cum = cumulative(self.shares)

        groups = build_templates(self.rnd, self.shares, args.templates)
        self.normal, self.errors, self.error_zipf = [], [], []
        for group in groups:
            normal = [t for t in group if t.severity < 17]
            errors = [t for t in group if t.severity >= 17]
            self.normal.append((normal, cumulative(zipf_weights(len(normal), args.template_zipf))))
            weights = zipf_weights(len(errors), args.template_zipf)
            self.errors.append((errors, cumulative(weights)))
            self.error_zipf.append(weights)

        self.fleet = Fleet(self.rnd, self.services, args.instances_per_service,
                           int(args.instance_lifetime_hours * 3600 * SECOND),
                           int(24 * 3600 * SECOND / args.redeploys_per_day))
        self.values = Values(self.rnd, args.id_pool)

        # A line carries a trace id when it belongs to a traced request. If a
        # traced request emits L lines and an untraced one emits a single line,
        # the fraction of lines carrying an id is p*L / (p*L + (1-p)); this is
        # that, solved for p, so `--trace-fraction` means what it says.
        mean_len = (args.trace_lines_min + args.trace_lines_max) / 2.0
        f = args.trace_fraction
        self.p_traced = f / (mean_len * (1.0 - f) + f) if f > 0 else 0.0
        self.mean_records = self.p_traced * mean_len + (1 - self.p_traced)
        # An error session carries one to three error lines, so the session
        # probability is the requested per-line rate scaled by lines per
        # session over errors per error session.
        self.errors_per_error_session = 1.5
        self.p_error = min(1.0, args.error_rate * self.mean_records
                           / self.errors_per_error_session)

        self.stats = fresh_stats(self.services)
        self.template_counts = {}

    # -- draws ------------------------------------------------------------

    def trace_id(self):
        return self.rnd.getrandbits(128).to_bytes(16, "big")

    def span_id(self):
        return self.rnd.getrandbits(64).to_bytes(8, "big")

    def template(self, svc_i, want_error):
        group, cum = (self.errors if want_error else self.normal)[svc_i]
        return group[pick(cum, self.rnd.random())]

    def stack_trace(self, header):
        exc, msg = self.rnd.choice(EXCEPTIONS)
        while "<ms>" in msg:
            msg = msg.replace("<ms>", str(self.rnd.randint(1, 8000)), 1)
        while "<hex>" in msg:
            msg = msg.replace("<hex>", "%032x" % self.rnd.getrandbits(128), 1)
        frames = self.rnd.choice(FRAME_SETS)
        return f"{header}: {exc}: {msg}\n" + "\n".join(frames)

    # -- one request ------------------------------------------------------

    def session(self):
        a = self.a
        svc_i = pick(self.service_cum, self.rnd.random())
        traced = self.rnd.random() < self.p_traced
        n = self.rnd.randint(a.trace_lines_min, a.trace_lines_max) if traced else 1
        n_errors = min(n, self.rnd.choice([1, 1, 1, 2, 2, 3])) \
            if self.rnd.random() < self.p_error else 0

        trace = self.trace_id() if traced else None
        spans = [self.span_id() for _ in range(self.rnd.randint(1, 3))] if traced else []
        records = []
        for i in range(n):
            err = i >= n - n_errors
            tmpl = self.template(svc_i, err)
            body = self.values.render(tmpl)
            if err and self.rnd.random() < a.stack_fraction:
                body = self.stack_trace(body)
                self.stats["stack_records"] += 1
            kind = None
            if self.rnd.random() < a.malformed_rate:
                kind = pick_malformed(self.rnd)
                body = frame_safe(malform(self.rnd, body, kind, a.overlong_max_bytes))
            span = spans[self.rnd.randrange(len(spans))] if spans else None
            records.append((tmpl.severity, body, trace, span, kind, tmpl.text))
        return svc_i, records

    # -- storms -----------------------------------------------------------

    def plan_storms(self, day_records, day_index, day_ordinal):
        """Which storms happen today, and how big each one is.

        Each one is recorded in the manifest, because the storms are where the
        byte-identical runs live and a verifier that has to go looking for them
        is a verifier that will settle for a sample of the whole corpus.
        """
        a = self.a
        n = int(a.storms_per_day) + (1 if self.rnd.random() < a.storms_per_day % 1 else 0)
        out = []
        for _ in range(n):
            svc_i = pick(self.service_cum, self.rnd.random())
            errors, cum = self.errors[svc_i]
            rank = pick(cum, self.rnd.random())
            baseline_per_min = (day_records * self.shares[svc_i] * a.error_rate
                                * self.error_zipf[svc_i][rank] / 1440.0)
            per_minute = int(round(max(a.storm_multiplier * baseline_per_min,
                                       a.storm_rate_floor_per_min)))
            start = self.rnd.randrange(0, max(1, 1440 - a.storm_minutes))
            # One pod, for the whole storm: a storm is one instance going
            # wrong, and it is also what makes the run of lines identical -- a
            # different pod would be a different resource and no repeat.
            pod, version, ns = self.fleet.instance(
                self.services[svc_i], day_ordinal * DAY_MS + start * MINUTE)
            out.append(Storm(svc_i, errors[rank], pod, version, ns, start,
                             a.storm_minutes, per_minute))
            self.stats["storm_windows"].append({
                "day": iso_date(day_index),
                "service": self.services[svc_i],
                "start_minute": start,
                "minutes": a.storm_minutes,
                "records_per_minute": per_minute,
                "instance": pod,
                "template": errors[rank].text,
            })
        self.stats["storms"] += len(out)
        return out

    def storm_units(self, storm, minute):
        """The runs one storm emits in one minute, each with its own offset.

        One offset is drawn per record and all but the first of a run are
        discarded, so the number of draws does not depend on how many runs
        there are. That is what keeps `--storm-repeat-fraction 0` on the same
        random sequence as the default.
        """
        n = storm.per_minute
        offsets = sorted(self.rnd.randrange(MINUTE) for _ in range(n))
        tmpl = storm.template
        units, current, previous = [], None, None
        for i in range(n):
            body = self.values.render(tmpl)
            trace, span = self.trace_id(), self.span_id()
            if previous is not None and self.repeat_rnd.random() < self.a.storm_repeat_fraction:
                current[1].append(previous)
            else:
                previous = (tmpl.severity, body, trace, span, None, tmpl.text)
                current = (minute * MINUTE + offsets[i], [previous])
                units.append(current)

        stats = self.stats
        for _, records in units:
            if len(records) > 1:
                stats["repeat_runs"] += 1
                stats["repeat_rows"] += len(records) - 1
                stats["longest_repeat_run"] = max(stats["longest_repeat_run"], len(records))
        stats["storm_records"] += n
        return [(storm.service_index, off, recs, storm) for off, recs in units]


def fresh_stats(services):
    return {
        "records": 0,
        "text_lines": 0,
        "records_per_service": dict.fromkeys(services, 0),
        "records_per_severity": {},
        "records_per_day": [],
        "records_with_trace_id": 0,
        "distinct_trace_ids": 0,
        "mean_records_per_trace": 0.0,
        "error_records": 0,
        "malformed_records": 0,
        "malformed_by_kind": {k: 0 for k, _ in MALFORMED_MIX},
        "stack_records": 0,
        "storms": 0,
        "storm_windows": [],
        "storm_records": 0,
        "repeat_runs": 0,
        "repeat_rows": 0,
        "longest_repeat_run": 0,
        "otlp_requests": 0,
    }


class DayWriter:
    """Writes one day in both formats, keeping the two in step.

    The OTLP side batches into requests of at most `--batch-bytes`. A batch is
    never cut inside a unit, so a trace's lines and a repeat run always land in
    one request and therefore in one push to the writer thread.
    """

    def __init__(self, corpus, text_path, otlp_path):
        self.c = corpus
        self.text = open(text_path, "w", encoding="utf-8", newline="\n") if text_path else None
        self.otlp = open(otlp_path, "wb") if otlp_path else None
        self.lines = []
        self.groups = []
        self.batch_bytes = 0
        self.group_key = None
        self.group_attrs = None
        self.group_records = []
        self.group_bytes = 0

    # -- text -------------------------------------------------------------

    def emit_text(self, date, ms, severity, service, instance, rec):
        if self.text is None:
            return
        if rec[REC_KIND] == "no_prefix":
            # No timestamp, no level, no service: the point of the kind is a
            # line nothing can attribute. The text form loses information the
            # OTLP form keeps, which is what happens in production when an
            # application writes to stdout without a logger.
            line = rec[REC_BODY]
        else:
            line = (f"{date}T{clock(ms)}Z {SEVERITY_NAME[severity]:<5} "
                    f"{service} [{instance}] {rec[REC_BODY]}")
            if rec[REC_TRACE] is not None:
                line += f" trace={rec[REC_TRACE].hex()} span={rec[REC_SPAN].hex()}"
        self.lines.append(line)
        self.lines.append("\n")
        if len(self.lines) > 200_000:
            self.flush_text()

    def flush_text(self):
        if self.lines and self.text is not None:
            self.text.write("".join(self.lines))
        self.lines.clear()

    # -- otlp -------------------------------------------------------------

    def start_group(self, key, attrs):
        if key != self.group_key:
            self.close_group()
            self.group_key, self.group_attrs = key, attrs

    def close_group(self):
        if self.group_records:
            blob = resource_logs(self.group_attrs, self.group_records)
            self.groups.append(blob)
            self.batch_bytes += len(blob)
            self.group_records, self.group_bytes = [], 0
        self.group_key, self.group_attrs = None, None

    def emit_otlp(self, ts_nanos, severity, rec):
        if self.otlp is None:
            return
        blob = log_record(ts_nanos, severity, rec[REC_BODY], rec[REC_TRACE], rec[REC_SPAN])
        self.group_records.append(blob)
        self.group_bytes += len(blob)

    def maybe_flush_batch(self):
        if self.batch_bytes + self.group_bytes >= self.c.a.batch_bytes:
            self.flush_batch()

    def flush_batch(self):
        self.close_group()
        if not self.groups or self.otlp is None:
            self.groups, self.batch_bytes = [], 0
            return
        body = b"".join(ld(1, g) for g in self.groups)
        self.otlp.write(struct.pack(">I", len(body)))
        self.otlp.write(body)
        self.c.stats["otlp_requests"] += 1
        self.groups, self.batch_bytes = [], 0

    def close(self):
        self.flush_text()
        self.flush_batch()
        if self.text is not None:
            self.text.close()
        if self.otlp is not None:
            self.otlp.close()


def generate_day(c, day_index, day_ordinal, writer, traces):
    """One wall-clock day, minute by minute, both formats at once."""
    a = c.a
    date = iso_date(day_index)
    day_base_nanos = day_index * 86_400 * 1_000_000_000
    fleet_base_ms = day_ordinal * DAY_MS
    baseline = int(round(a.events_per_day * (a.weekend_factor if weekday(day_index) >= 5 else 1.0)))
    quotas = minute_quotas(baseline, a.diurnal_amplitude, a.peak_hour)

    by_minute = {}
    for s in c.plan_storms(baseline, day_index, day_ordinal):
        for m in range(s.start_minute, s.start_minute + s.minutes):
            by_minute.setdefault(m, []).append(s)

    stats = c.stats
    per_service = stats["records_per_service"]
    per_severity = stats["records_per_severity"]
    seen = c.template_counts
    day_records = 0

    for minute in range(1440):
        # Baseline traffic. Sessions are built first because their count is
        # only known once their lengths are, and the arrival offsets are then
        # drawn and sorted so the minute reads in time order.
        wanted, filled, sessions = quotas[minute], 0, []
        while filled < wanted:
            svc_i, records = c.session()
            sessions.append((svc_i, records))
            filled += len(records)
        offsets = sorted(c.rnd.randrange(MINUTE) for _ in sessions)
        units = [(svc_i, minute * MINUTE + off, records, None)
                 for off, (svc_i, records) in zip(offsets, sessions)]

        for storm in by_minute.get(minute, ()):
            units.extend(c.storm_units(storm, minute))
        units.sort(key=lambda u: u[1])

        for svc_i, base_ms, records, storm in units:
            service = c.services[svc_i]
            if storm is not None:
                instance, version, namespace = storm.instance, storm.version, storm.namespace
            else:
                instance, version, namespace = c.fleet.instance(service, fleet_base_ms + base_ms)
            writer.start_group(
                (service, instance),
                (("service.name", service),
                 ("service.version", f"1.{version}.0"),
                 ("k8s.namespace.name", namespace),
                 ("k8s.pod.name", instance)))

            # Every line of a repeat run shares one millisecond, so the text
            # lines are byte-identical too. A baseline session steps forward a
            # millisecond a line, the way a real request does.
            step = 0 if storm is not None else 1
            for i, rec in enumerate(records):
                ms = base_ms + i * step
                if ms >= DAY_MS:
                    ms = DAY_MS - 1
                writer.emit_text(date, ms, rec[REC_SEV], service, instance, rec)
                writer.emit_otlp(day_base_nanos + ms * 1_000_000, rec[REC_SEV], rec)

                body = rec[REC_BODY]
                stats["records"] += 1
                stats["text_lines"] += 1 + body.count("\n")
                per_service[service] += 1
                name = SEVERITY_NAME[rec[REC_SEV]]
                per_severity[name] = per_severity.get(name, 0) + 1
                seen[rec[REC_TEMPLATE]] = seen.get(rec[REC_TEMPLATE], 0) + 1
                if rec[REC_SEV] >= 17:
                    stats["error_records"] += 1
                if rec[REC_KIND] is not None:
                    stats["malformed_records"] += 1
                    stats["malformed_by_kind"][rec[REC_KIND]] += 1
                if rec[REC_TRACE] is not None:
                    stats["records_with_trace_id"] += 1
                    traces[rec[REC_TRACE]] = traces.get(rec[REC_TRACE], 0) + 1
                day_records += 1
            writer.maybe_flush_batch()

    stats["records_per_day"].append({"date": iso_date(day_index), "records": day_records})
    return day_records


def summarise(c, traces):
    stats = c.stats
    total = max(1, stats["records"])
    stats["distinct_trace_ids"] = len(traces)
    if traces:
        stats["mean_records_per_trace"] = round(
            stats["records_with_trace_id"] / len(traces), 3)
        # A handful of real ids, so the trace-lookup measurement can ask for
        # something that is actually in the store rather than measuring the
        # miss path. Taken by insertion order, which is arrival order, so the
        # sample is the same on every run.
        stats["sample_trace_ids"] = [
            {"trace_id": tid.hex(), "records": n}
            for tid, n in islice(traces.items(), 0, 40_000, 8_000)
        ]

    counts = sorted(c.template_counts.values(), reverse=True)
    stats["distinct_templates_used"] = len(counts)
    stats["template_shares"] = {
        "top_1": round(counts[0] / total, 5) if counts else 0.0,
        "top_10": round(sum(counts[:10]) / total, 5),
        "top_100": round(sum(counts[:100]) / total, 5),
        "quietest_half_of_inventory": round(sum(counts[len(counts) // 2:]) / total, 5),
    }
    stats["top_templates"] = [
        {"template": t, "records": n}
        for t, n in sorted(c.template_counts.items(), key=lambda kv: (-kv[1], kv[0]))[:15]
    ]
    stats["distinct_instance_ids"] = c.fleet.minted
    stats["redeploys"] = c.fleet.redeploys
    stats["service_shares"] = {
        svc: round(n / total, 5) for svc, n in stats["records_per_service"].items()}
    stats["achieved"] = {
        "trace_id_fraction": round(stats["records_with_trace_id"] / total, 5),
        "error_fraction": round(stats["error_records"] / total, 5),
        "malformed_fraction": round(stats["malformed_records"] / total, 5),
        "dominant_service_share": round(max(stats["records_per_service"].values()) / total, 5),
        "repeat_row_fraction": round(stats["repeat_rows"] / total, 5),
        "mean_repeat_run_length": round(
            (stats["repeat_rows"] + stats["repeat_runs"]) / stats["repeat_runs"], 3)
        if stats["repeat_runs"] else 0.0,
    }
    return stats


def sha256_file(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def write_checksums(out_dir, rel_paths):
    """`sha256sum`-format digests of every generated file, sorted by path.

    `manifest.json` is not in here, because a file cannot contain its own hash.
    The reproducibility check compares SHA256SUMS and manifest.json byte for
    byte, which covers both.
    """
    rows = []
    for rel in sorted(rel_paths):
        path = os.path.join(out_dir, rel)
        rows.append({"path": rel, "sha256": sha256_file(path),
                     "bytes": os.path.getsize(path)})
    with open(os.path.join(out_dir, "SHA256SUMS"), "w") as f:
        f.writelines(f"{r['sha256']}  {r['path']}\n" for r in rows)
    return rows


def parse_args(argv=None):
    p = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--out", required=True, help="output directory")
    p.add_argument("--seed", type=int, default=1729,
                   help="every random draw comes from here; same seed, same bytes")

    span = p.add_argument_group("span and volume")
    span.add_argument("--days", type=int, default=30)
    span.add_argument("--start", default="2026-07-01",
                      help="UTC date of the first day. Fixed rather than 'today', "
                           "because 'today' would make the corpus a different corpus "
                           "tomorrow")
    span.add_argument("--events-per-day", type=int, default=400_000,
                      help="baseline records per weekday, before storms. Must stay above "
                           "--block-events, or a day can pass without a block starting "
                           "inside it and the store ends up with fewer day files than days")
    span.add_argument("--weekend-factor", type=float, default=0.72)
    span.add_argument("--diurnal-amplitude", type=float, default=0.6,
                      help="0 is flat; 0.6 makes the peak minute 4x the quietest one")
    span.add_argument("--peak-hour", type=float, default=15.0, help="UTC hour of peak volume")
    span.add_argument("--block-events", type=int, default=262_144,
                      help="storage.block_events of the store this corpus is for. Used only "
                           "to check the day-file arithmetic, never to generate")

    shape = p.add_argument_group("the ugly distribution")
    shape.add_argument("--services", type=int, default=10)
    shape.add_argument("--dominant-share", type=float, default=0.40,
                       help="share of all records from the single busiest service")
    shape.add_argument("--service-zipf", type=float, default=1.1,
                       help="power law over the remaining services")
    shape.add_argument("--templates", type=int, default=1200,
                       help="template inventory. Real corpora run 65 to 11,800")
    shape.add_argument("--template-zipf", type=float, default=1.1)
    shape.add_argument("--malformed-rate", type=float, default=0.05)
    shape.add_argument("--overlong-max-bytes", type=int, default=16384)
    shape.add_argument("--id-pool", type=int, default=40_000,
                       help="bounded working set of ids a service reuses")

    traces = p.add_argument_group("traces and errors")
    traces.add_argument("--trace-fraction", type=float, default=0.65,
                        help="share of records carrying a trace id")
    traces.add_argument("--trace-lines-min", type=int, default=2)
    traces.add_argument("--trace-lines-max", type=int, default=8)
    traces.add_argument("--error-rate", type=float, default=0.02,
                        help="share of records at ERROR or above, before storms")
    traces.add_argument("--stack-fraction", type=float, default=0.35,
                        help="share of error records carrying a stack trace")

    churn = p.add_argument_group("kubernetes churn")
    churn.add_argument("--instances-per-service", type=int, default=12)
    churn.add_argument("--instance-lifetime-hours", type=float, default=6.0)
    churn.add_argument("--redeploys-per-day", type=float, default=1.5)

    storm = p.add_argument_group("error storms")
    storm.add_argument("--storms-per-day", type=float, default=3.0)
    storm.add_argument("--storm-minutes", type=int, default=5)
    storm.add_argument("--storm-multiplier", type=float, default=100.0)
    storm.add_argument("--storm-rate-floor-per-min", type=int, default=400)
    storm.add_argument("--storm-repeat-fraction", type=float, default=0.9,
                       help="share of storm lines byte-identical to the line above. Mean "
                            "run length is 1/(1-f), so 0.9 means runs of ten")

    fmt = p.add_argument_group("output")
    fmt.add_argument("--format", choices=["text", "otlp", "both"], default="both")
    fmt.add_argument("--batch-bytes", type=int, default=4 << 20,
                     help="target size of one OTLP request. The receiver's limit is 16 MiB")
    return p.parse_args(argv)


def main():
    a = parse_args()
    started = time.time()

    y, m, d = (int(x) for x in a.start.split("-"))
    first_day = days_from_civil(y, m, d)

    quietest = int(round(a.events_per_day * min(1.0, a.weekend_factor)))
    if quietest < a.block_events:
        sys.exit(
            f"the quietest day would hold {quietest:,} records and a block holds "
            f"{a.block_events:,}. A block can then span a whole day without starting "
            f"inside it, and the store ends up with fewer than {a.days} day files.\n"
            f"Raise --events-per-day to at least "
            f"{int(math.ceil(a.block_events / min(1.0, a.weekend_factor))):,}, or lower "
            f"storage.block_events for the store this corpus is loaded into.")

    text_dir, otlp_dir = os.path.join(a.out, "text"), os.path.join(a.out, "otlp")
    want_text, want_otlp = a.format in ("text", "both"), a.format in ("otlp", "both")
    if want_text:
        os.makedirs(text_dir, exist_ok=True)
    if want_otlp:
        os.makedirs(otlp_dir, exist_ok=True)

    c = Corpus(a)
    traces, written = {}, []
    for i in range(a.days):
        day_index = first_day + i
        stamp = day_stamp(day_index)
        text_path = os.path.join(text_dir, f"{stamp}.log") if want_text else None
        otlp_path = os.path.join(otlp_dir, f"{stamp}.otlpstream") if want_otlp else None
        w = DayWriter(c, text_path, otlp_path)
        n = generate_day(c, day_index, i, w, traces)
        w.close()
        if want_text:
            written.append(f"text/{stamp}.log")
        if want_otlp:
            written.append(f"otlp/{stamp}.otlpstream")
        print(f"  {iso_date(day_index)}  {n:>9,} records", file=sys.stderr)

    stats = summarise(c, traces)
    files = write_checksums(a.out, written)
    stats["text_bytes"] = sum(f["bytes"] for f in files if f["path"].startswith("text/"))
    stats["otlp_bytes"] = sum(f["bytes"] for f in files if f["path"].startswith("otlp/"))

    thin = [row for row in stats["records_per_day"] if row["records"] < a.block_events]
    params = {k: v for k, v in vars(a).items() if k != "out"}
    manifest = {
        "corpus": "corpus30",
        "synthetic": True,
        "generator": "bench/corpus30/gen_corpus30.py",
        "generator_sha256": sha256_file(os.path.abspath(__file__)),
        # The output directory is where you put the corpus, not a property
        # of it, so it's absent from the parameters: that's what lets two
        # runs into two directories compare byte for byte.
        "command": ("python3 bench/corpus30/gen_corpus30.py --out <dir>"
                    + "".join(f" --{k.replace('_', '-')} {v}" for k, v in sorted(params.items()))),
        "parameters": params,
        "malformed_mix": dict(MALFORMED_MIX),
        "derived": {
            "session_traced_probability": round(c.p_traced, 6),
            "session_error_probability": round(c.p_error, 6),
            "mean_records_per_session": round(c.mean_records, 4),
            "first_day": iso_date(first_day),
            "last_day": iso_date(first_day + a.days - 1),
        },
        "measured": stats,
        "otlp_stream_format": (
            "one 4-byte big-endian length, then that many bytes of an OTLP "
            "ExportLogsServiceRequest, repeated to the end of the file"),
        "files": files,
        "warnings": [
            f"{len(thin)} day(s) hold fewer records than one block ({a.block_events:,}); "
            f"the store may end up with fewer day files than days"
        ] if thin else [],
    }
    with open(os.path.join(a.out, "manifest.json"), "w") as f:
        json.dump(manifest, f, indent=2, sort_keys=True)
        f.write("\n")

    elapsed = time.time() - started
    print(f"\n{stats['records']:,} records, {stats['text_lines']:,} text lines, "
          f"{len(files)} files in {elapsed:.1f}s", file=sys.stderr)
    print(f"wrote {os.path.join(a.out, 'manifest.json')}", file=sys.stderr)
    for w in manifest["warnings"]:
        print(f"WARNING: {w}", file=sys.stderr)


if __name__ == "__main__":
    main()
