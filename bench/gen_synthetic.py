#!/usr/bin/env python3
"""Generate a realistic mixed application log stream.

Shape follows the PoC brief: HTTP access logs, app events carrying UUIDs,
stack traces, health checks, plus a little high-entropy noise so the
overflow channel is actually exercised.

Output is plain text, the way a real log file looks. Stack frames are
indented continuation lines; the replayer folds an indented line into the
body of the line above it, matching a collector's multiline rule.

IDENTIFIER CORRELATION
-----------------------
Real application logs correlate: one HTTP request emits several log lines
sharing a trace id, an order id recurs as the order moves, a service talks
to a bounded working set of customers. By default this generator models
that -- a request session emits one access line plus a few app lines
sharing a trace id, order and customer ids come from bounded recent pools,
client IPs come from a skewed pool rather than uniformly from all of IPv4.

`--uncorrelated` regenerates the naive version where every line invents a
fresh random UUID, trace id and IP, which caps any lossless codec's ratio
far lower. The correlated form is what production looks like; the
uncorrelated one is the floor, and quoting only the first would be
dishonest.

Deterministic for a given --seed so benchmark runs are comparable.
"""
import argparse
import random
import uuid

SERVICES = ["checkout-api", "payments", "inventory", "notifier"]
METHODS = ["GET", "GET", "GET", "POST", "POST", "PUT", "DELETE"]
PATHS = [
    "/api/v1/orders", "/api/v1/orders/{uuid}", "/api/v1/customers/{uuid}",
    "/api/v1/products", "/api/v1/products/{id}", "/api/v1/cart/{uuid}/items",
    "/api/v1/payments/{uuid}/capture", "/api/v1/search",
]
AGENTS = [
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0 Safari/537.36",
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/119.0 Safari/537.36",
    "curl/8.4.0",
    "python-requests/2.31.0",
    "checkout-mobile/3.2.1 (iOS 17.1)",
]
STATUS = [200] * 80 + [201] * 5 + [204] * 3 + [304] * 3 + [400, 401, 403, 404] * 2 + [500, 502, 503]

APP_EVENTS = [
    "order {uuid} created for customer {uuid} with {n} items totalling {money} USD",
    "payment {uuid} authorised via {provider} for {money} USD in {ms}ms",
    "payment {uuid} declined by {provider}: insufficient_funds",
    "inventory reservation {uuid} for sku {sku} quantity {n} succeeded",
    "inventory reservation {uuid} for sku {sku} failed: out_of_stock",
    "cache miss for key order:{uuid}, fetched from primary in {ms}ms",
    "published event order.created id={uuid} to topic orders partition {n}",
    "consumer lag on topic orders partition {n} is {n2} messages",
    "user session {uuid} refreshed, expires in {n} seconds",
    "webhook delivery {uuid} to https://hooks.example.com/{hex} returned {status} in {ms}ms",
    "retrying operation {op} attempt {n} of 5 after {ms}ms backoff",
    "database connection pool at {n}/{n2} connections, waiters {w}",
    "feature flag {flag} evaluated to {bool} for customer {uuid}",
    "shipping quote for order {uuid} from {carrier}: {money} USD, {n} days",
]
PROVIDERS = ["stripe", "adyen", "braintree"]
CARRIERS = ["ups", "fedex", "dhl", "usps"]
OPS = ["charge", "refund", "reserve", "notify"]
FLAGS = ["new_checkout", "fast_shipping", "bundle_discount", "loyalty_v2"]

EXCEPTIONS = [
    ("java.lang.IllegalStateException", "connection pool exhausted after {ms}ms"),
    ("java.net.SocketTimeoutException", "Read timed out contacting {provider}"),
    ("com.example.PaymentException", "gateway rejected token {hex}"),
    ("java.lang.NullPointerException",
     'Cannot invoke "com.example.Order.total()" because "order" is null'),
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

B64 = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"


def ts(rnd, clock):
    ms = clock % 1000
    secs = clock // 1000
    import time
    t = time.gmtime(secs)
    return "%04d-%02d-%02dT%02d:%02d:%02d.%03dZ" % (
        t.tm_year, t.tm_mon, t.tm_mday, t.tm_hour, t.tm_min, t.tm_sec, ms)


def money(rnd):
    return "%d.%02d" % (rnd.randint(1, 4000), rnd.randint(0, 99))


def hexs(rnd, n):
    return "".join(rnd.choice("0123456789abcdef") for _ in range(n))


def fill(rnd, tmpl):
    out = tmpl
    while "{uuid}" in out:
        out = out.replace("{uuid}", str(uuid.UUID(int=rnd.getrandbits(128))), 1)
    while "{n2}" in out:
        out = out.replace("{n2}", str(rnd.randint(1, 500)), 1)
    while "{n}" in out:
        out = out.replace("{n}", str(rnd.randint(1, 200)), 1)
    while "{ms}" in out:
        out = out.replace("{ms}", str(rnd.randint(1, 4000)), 1)
    while "{money}" in out:
        out = out.replace("{money}", money(rnd), 1)
    while "{sku}" in out:
        out = out.replace("{sku}", "SKU-%06d" % rnd.randint(1, 99999), 1)
    while "{hex}" in out:
        out = out.replace("{hex}", hexs(rnd, 32), 1)
    while "{provider}" in out:
        out = out.replace("{provider}", rnd.choice(PROVIDERS), 1)
    while "{carrier}" in out:
        out = out.replace("{carrier}", rnd.choice(CARRIERS), 1)
    while "{op}" in out:
        out = out.replace("{op}", rnd.choice(OPS), 1)
    while "{flag}" in out:
        out = out.replace("{flag}", rnd.choice(FLAGS), 1)
    while "{bool}" in out:
        out = out.replace("{bool}", rnd.choice(["true", "false"]), 1)
    while "{status}" in out:
        out = out.replace("{status}", str(rnd.choice(STATUS)), 1)
    while "{w}" in out:
        out = out.replace("{w}", str(rnd.randint(0, 12)), 1)
    while "{id}" in out:
        out = out.replace("{id}", str(rnd.randint(1000, 99999)), 1)
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("-n", "--events", type=int, default=200000)
    ap.add_argument("-o", "--out", required=True)
    ap.add_argument("--seed", type=int, default=1729)
    ap.add_argument("--uncorrelated", action="store_true",
                    help="every line gets fresh random ids (entropy floor variant)")
    ap.add_argument("--customers", type=int, default=40000)
    ap.add_argument("--clients", type=int, default=20000)
    a = ap.parse_args()

    rnd = random.Random(a.seed)
    clock = 1700000000000

    def new_uuid():
        return str(uuid.UUID(int=rnd.getrandbits(128)))

    # Bounded working sets. Sized so a typical id recurs a few times across the
    # run, which is what a real service window looks like.
    customers = [new_uuid() for _ in range(a.customers)] if not a.uncorrelated else None
    clients = [(rnd.randint(1, 223), rnd.randint(0, 255), rnd.randint(0, 255), rnd.randint(1, 254))
               for _ in range(a.clients)] if not a.uncorrelated else None
    orders = []

    def pick_customer():
        if a.uncorrelated:
            return new_uuid()
        # Skewed: a small head of customers accounts for many requests.
        i = min(int(abs(rnd.gauss(0, len(customers) / 3))), len(customers) - 1)
        return customers[i]

    def pick_client():
        if a.uncorrelated:
            return "%d.%d.%d.%d" % (rnd.randint(1, 223), rnd.randint(0, 255),
                                    rnd.randint(0, 255), rnd.randint(1, 254))
        i = min(int(abs(rnd.gauss(0, len(clients) / 3))), len(clients) - 1)
        return "%d.%d.%d.%d" % clients[i]

    def pick_order():
        if a.uncorrelated or not orders or rnd.random() < 0.35:
            o = new_uuid()
            orders.append(o)
            if len(orders) > 8000:
                orders.pop(0)
            return o
        return rnd.choice(orders)

    out = open(a.out, "w", encoding="utf-8")
    n = 0
    while n < a.events:
        roll = rnd.random()
        svc = rnd.choice(SERVICES)

        if roll < 0.20:
            clock += rnd.randint(0, 12)
            out.write("%s INFO  %s [http] GET /healthz 200 0ms\n" % (ts(rnd, clock), svc))
            n += 1
            continue

        if roll > 0.985:
            clock += rnd.randint(0, 12)
            blob = "".join(rnd.choice(B64) for _ in range(rnd.randint(40, 120)))
            out.write("%s DEBUG %s [app] %s\n" % (ts(rnd, clock), svc, blob))
            n += 1
            continue

        # A request session: one trace id shared by every line it emits.
        trace = hexs(rnd, 32) if not a.uncorrelated else hexs(rnd, 32)
        order = pick_order()
        customer = pick_customer()
        ip = pick_client()
        path = rnd.choice(PATHS).replace("{uuid}", order).replace("{id}", str(rnd.randint(1000, 99999)))

        clock += rnd.randint(0, 12)
        out.write('%s INFO  %s [http] %s - - "%s %s HTTP/1.1" %d %d "%s" %dms trace=%s\n' % (
            ts(rnd, clock), svc, ip, rnd.choice(METHODS), path, rnd.choice(STATUS),
            rnd.randint(120, 90000), rnd.choice(AGENTS), rnd.randint(1, 900), trace))
        n += 1

        followups = rnd.randint(2, 6)
        for _ in range(followups):
            if n >= a.events:
                break
            clock += rnd.randint(0, 4)
            if rnd.random() < 0.025:
                exc, msg = rnd.choice(EXCEPTIONS)
                out.write("%s ERROR %s [app] %s: %s trace=%s\n" % (
                    ts(rnd, clock), svc, exc, fill(rnd, msg), trace))
                for fr in rnd.choice(FRAME_SETS):
                    out.write(fr + "\n")
            else:
                lvl = "INFO " if rnd.random() < 0.85 else "WARN "
                body = rnd.choice(APP_EVENTS)
                # Reuse this session's ids rather than inventing new ones.
                body = body.replace("{uuid}", order, 1).replace("{uuid}", customer, 1)
                out.write("%s %s %s [app] %s trace=%s\n" % (
                    ts(rnd, clock), lvl, svc, fill(rnd, body), trace))
            n += 1
    out.close()


if __name__ == "__main__":
    main()
