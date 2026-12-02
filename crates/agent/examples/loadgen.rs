//! Load generator and SDK-path storage benchmark.
//!
//! Speaks `docs/WIRE.md` directly, so it measures what the agent absorbs,
//! isolated from Node SDK call overhead (measured separately in
//! `sdk/node/bench`).
//!
//! With `--emit-raw <path>` it also writes the line a traditional logger
//! would have produced for each event, so both stores receive the same
//! logical events: logpress as `(template, typed args)` because its SDK
//! preserves the structure, SigNoz as a rendered string because that is what
//! an OTel logging pipeline ships. Neither side is handed anything the
//! other's real deployment would not get.
//!
//! `cargo run --release -p logpress-agent --example loadgen -- \
//!    --socket /tmp/lp.sock --events 10000000 --emit-raw /tmp/raw.log`
//!
//! `--trace-attr <none|all|first>` is the master switch, default `none`.
//! `--trace-field` only moves the id from an attribute into the record's own
//! trace-id field; it does nothing unless `--trace-attr` is also set to
//! something other than `none`, and that combination is refused instead of
//! silently producing a stream with no trace ids and no warning.
//!
//! `--trace-coverage <0..1>` is the fraction of requests carrying an id at
//! all. Real fleets are instrumented in patches, and a line with no trace id
//! cannot be grouped with anything.
//!
//! `--error-rate <0..1>` is the fraction of requests, not lines, that contain
//! at least one ERROR line: a failure in a real service produces a burst of
//! correlated lines inside one request, not an error sprinkled evenly over
//! the stream. Needs `--correlated`, the mode where a request exists.
//!
//! `--drop-clean-traces` transmits only what a trace-keyed capture buffer
//! would commit: every line with no trace id, plus every line of a trace
//! that contains at least one error. Generation is untouched, so the
//! transmitted stream is exactly a subset of the same run without the flag,
//! letting a harness diff the two stores. This simulates the decision; it
//! does not implement a buffer.
//!
//! `--rate <events/sec>` paces generation and spaces record timestamps to
//! match, which is what makes `--drop-clean-traces` mean anything: the
//! survivors then arrive as slowly as they really would.

use std::io::{BufWriter, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

fn uvarint(o: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        o.push((v as u8) | 0x80);
        v >>= 7;
    }
    o.push(v as u8);
}
fn svarint(o: &mut Vec<u8>, v: i64) {
    uvarint(o, ((v << 1) ^ (v >> 63)) as u64);
}
fn wstr(o: &mut Vec<u8>, s: &str) {
    uvarint(o, s.len() as u64);
    o.extend_from_slice(s.as_bytes());
}
fn frame(t: u8, p: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(p.len() + 6);
    v.extend_from_slice(&((p.len() + 2) as u32).to_le_bytes());
    v.push(0);
    v.push(t);
    v.extend_from_slice(p);
    v
}

/// Call sites of a plausible service. The timestamp, level and service name
/// are not in these templates: with a real SDK they are record fields, not
/// part of the message the developer writes.
const TEMPLATES: &[(&str, &[&str])] = &[
    (
        "request {method} {path} completed with {status} in {ms}ms",
        &["method", "path", "status", "ms"],
    ),
    (
        "user {userId} logged in from {ip} session {session}",
        &["userId", "ip", "session"],
    ),
    (
        "order {orderId} created for customer {customerId} totalling {cents} cents",
        &["orderId", "customerId", "cents"],
    ),
    (
        "payment {paymentId} authorised via {provider} in {ms}ms",
        &["paymentId", "provider", "ms"],
    ),
    (
        "cache miss for {key}, fetched from primary in {ms}ms",
        &["key", "ms"],
    ),
    (
        "inventory reservation {reservationId} for sku {sku} quantity {n}",
        &["reservationId", "sku", "n"],
    ),
    ("health check ok", &[]),
    (
        "request {method} {path} failed with {status} after {ms}ms",
        &["method", "path", "status", "ms"],
    ),
    (
        "payment {paymentId} declined by {provider}: {reason}",
        &["paymentId", "provider", "reason"],
    ),
];

/// Sites a request walks when nothing goes wrong. The two ERROR sites sit
/// after these and are reached only through `--error-rate`, so a run without
/// that flag never reaches them and emits the happy-path stream alone.
const HAPPY_SITES: usize = 7;
const SITE_REQUEST_FAILED: usize = 7;
const SITE_PAYMENT_DECLINED: usize = 8;

const SERVICES: &[&str] = &["checkout-api", "payments", "inventory", "notifier"];
const LEVELS: &[(&str, u8)] = &[
    ("INFO", 9),
    ("INFO", 9),
    ("INFO", 9),
    ("WARN", 13),
    ("ERROR", 17),
];
const DECLINE_REASONS: &[&str] = &[
    "insufficient_funds",
    "card_expired",
    "do_not_honour",
    "gateway_timeout",
];

/// Severity per call site. In real code a statement's level is written into the
/// source, so it never varies for a given site.
const SITE_LEVEL: &[(&str, u8)] = &[
    ("INFO", 9),
    ("INFO", 9),
    ("INFO", 9),
    ("INFO", 9),
    ("DEBUG", 5),
    ("WARN", 13),
    ("INFO", 9),
    ("ERROR", 17),
    ("ERROR", 17),
];

/// The fixed sequence of call sites one request walks, the way a handler does.
const REQUEST_PATH: &[usize] = &[0, 1, 2, 3, 4, 5, 0, 6];
/// Where in that sequence a failing request logs its error. A request that dies
/// at the payment step never reaches the response step, so exactly one of these
/// applies to any one request.
const PAYMENT_STEP: usize = 3;
const RESPONSE_STEP: usize = 6;
/// Share of failing requests that fail at the payment step instead of the
/// response. Only the count of failing *requests* changes the volume a
/// trace-keyed buffer keeps, so this ratio is presentation, not a lever.
const FAIL_AT_PAYMENT_PER_MILLION: u64 = 300_000;

/// Avalanche a counter into something with no exploitable structure.
///
/// A plain `req * constant` is an arithmetic sequence with a constant
/// stride, so consecutive trace ids differ by a fixed amount and compress;
/// that would understate what a real "random" trace id costs.
fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = x;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// A deterministic per-request draw in [0, 1_000_000).
///
/// Salted per question so trace coverage and error rate are independent: moving
/// one axis of a sweep must not move the other, or the surface is not a surface.
fn draw(req: u64, salt: u64) -> u64 {
    splitmix64(req ^ salt) % 1_000_000
}

const SALT_TRACED: u64 = 0x7472_6163_6564_0001;
const SALT_ERRORED: u64 = 0x6572_726f_7200_0002;
const SALT_FAIL_STEP: u64 = 0x7374_6570_0000_0003;

fn per_million(fraction: f64) -> u64 {
    (fraction.clamp(0.0, 1.0) * 1_000_000.0).round() as u64
}

/// One trace id per request, shared by every line the request emits.
fn trace_id(req: u64, structured_ids: bool) -> u128 {
    if structured_ids {
        // An id we generate ourselves can be a counter, not 128 random bits:
        // same uniqueness in our namespace, and the dictionary that has to
        // store all of them shrinks.
        u128::from(req)
    } else {
        (u128::from(splitmix64(req)) << 64) | u128::from(splitmix64(req ^ 0xa5a5_a5a5))
    }
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

/// `YYYY-MM-DDTHH:MM:SS.mmmZ` without pulling in a date crate.
fn iso(ms: u64) -> String {
    let days = (ms / 86_400_000) as i64;
    let rem = ms % 86_400_000;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3_600_000,
        (rem / 60_000) % 60,
        (rem / 1000) % 60,
        rem % 1000
    )
}

fn wait_for_ack(sock: &mut UnixStream, want: u64) -> bool {
    sock.set_read_timeout(Some(Duration::from_secs(300))).ok();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let deadline = Instant::now() + Duration::from_secs(300);
    while Instant::now() < deadline {
        match sock.read(&mut chunk) {
            Ok(0) | Err(_) => return false,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
        let mut pos = 0;
        while buf.len() >= pos + 4 {
            let len = u32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap()) as usize;
            if buf.len() < pos + 4 + len {
                break;
            }
            if buf[pos + 5] == 0x81 {
                let seq = u64::from_le_bytes(buf[pos + 6..pos + 14].try_into().unwrap());
                if seq >= want {
                    return true;
                }
            }
            pos += 4 + len;
        }
        buf.drain(..pos);
    }
    false
}

fn refuse(msg: &str) -> ! {
    eprintln!("loadgen: {msg}");
    std::process::exit(2);
}

fn main() {
    let mut socket = "/tmp/logpress.sock".to_string();
    let mut total: usize = 1_000_000;
    let mut per_batch: usize = 2000;
    let mut emit_raw: Option<String> = None;
    // Realistic mode: severity fixed per call site, and a request emits a fixed
    // sequence of sites. Uniform-random choice, as the default does, destroys
    // correlations that every real service has, so it understates compression.
    let mut correlated = false;
    // Identifiers generated the way an SDK we own could generate them: a
    // monotonic per-process counter, not 128 random bits. Same uniqueness
    // within the process namespace, a fraction of the entropy.
    let mut structured_ids = false;
    // Skewed identifier access, which is what real traffic does: a small set of
    // orders and customers accounts for most requests.
    let mut zipf = false;
    // Extra low-entropy attributes per event, to measure the marginal cost of
    // logging more context.
    let mut extra_fields: usize = 0;
    // Attach a trace id to events, the way structured logging does. "all"
    // puts it on every line of a request; "first" puts it only on the
    // request's first line, modelling an SDK that declares request-scoped
    // invariants once and lets the rest inherit them.
    let mut trace_attr = "none".to_string();
    // Send the trace id in the record's own trace-id field.
    let mut trace_id_field = false;
    // Fraction of requests that carry a trace id at all.
    let mut trace_coverage = 1.0f64;
    // Fraction of requests containing at least one ERROR line.
    let mut error_rate = 0.0f64;
    // Transmit only what a trace-keyed capture buffer would commit.
    let mut drop_clean_traces = false;
    // Events per second of generation. 0 means as fast as the socket allows.
    let mut rate: u64 = 0;
    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--socket" => {
                socket = args[i + 1].clone();
                i += 2
            }
            "--events" => {
                total = args[i + 1].parse().unwrap();
                i += 2
            }
            "--batch" => {
                per_batch = args[i + 1].parse().unwrap();
                i += 2
            }
            "--emit-raw" => {
                emit_raw = Some(args[i + 1].clone());
                i += 2
            }
            "--correlated" => {
                correlated = true;
                i += 1
            }
            "--structured-ids" => {
                structured_ids = true;
                i += 1
            }
            "--zipf" => {
                zipf = true;
                i += 1
            }
            "--trace-attr" => {
                trace_attr = args[i + 1].clone();
                i += 2
            }
            "--trace-field" => {
                trace_id_field = true;
                i += 1
            }
            "--trace-coverage" => {
                trace_coverage = args[i + 1].parse().unwrap();
                i += 2
            }
            "--error-rate" => {
                error_rate = args[i + 1].parse().unwrap();
                i += 2
            }
            "--drop-clean-traces" => {
                drop_clean_traces = true;
                i += 1
            }
            "--rate" => {
                rate = args[i + 1].parse().unwrap();
                i += 2
            }
            "--extra-fields" => {
                extra_fields = args[i + 1].parse().unwrap();
                i += 2
            }
            other => panic!("unknown flag {other}"),
        }
    }

    if !matches!(trace_attr.as_str(), "none" | "all" | "first") {
        refuse("--trace-attr takes none, all or first");
    }
    if !(0.0..=1.0).contains(&trace_coverage) || !(0.0..=1.0).contains(&error_rate) {
        refuse("--trace-coverage and --error-rate are fractions between 0 and 1");
    }
    if trace_id_field && trace_attr == "none" {
        refuse(
            "--trace-field on its own emits no trace ids: it only chooses where the id goes, \
             and --trace-attr none means there is no id to place. Add --trace-attr all.",
        );
    }
    if trace_coverage < 1.0 && trace_attr == "none" {
        refuse("--trace-coverage varies how many lines carry an id; --trace-attr none sends none");
    }
    if error_rate > 0.0 && !correlated {
        refuse("--error-rate needs --correlated: errors cluster into requests, and a request only exists in that mode");
    }
    if drop_clean_traces && trace_attr == "none" {
        refuse("--drop-clean-traces keys on trace ids; --trace-attr none sends none");
    }

    let traced_per_million = per_million(trace_coverage);
    let errored_per_million = per_million(error_rate);
    // One tick of record time per generated event. With --rate the record clock
    // tracks the wall clock, so a stream thinned by --drop-clean-traces leaves
    // the gaps in its timestamps that the dropped lines really would.
    let tick_ns: u64 = match rate {
        0 => 1_000_000,
        events_per_sec => 1_000_000_000 / events_per_sec,
    };

    let mut raw_out = emit_raw.as_ref().map(|p| {
        BufWriter::with_capacity(1 << 22, std::fs::File::create(p).expect("create raw file"))
    });

    let mut sock = UnixStream::connect(&socket).expect("connect to agent");
    let mut hello = Vec::new();
    uvarint(&mut hello, 3);
    wstr(&mut hello, "bench");
    wstr(&mut hello, "inst-1");
    uvarint(&mut hello, std::process::id() as u64);
    hello.extend_from_slice(&1_700_000_000_000_000_000u64.to_le_bytes());
    sock.write_all(&frame(0x01, &hello)).unwrap();
    // Every site is registered whether or not this run reaches it. A site that
    // is never used is interned nowhere and costs the store nothing.
    for (i, (t, params)) in TEMPLATES.iter().enumerate() {
        let mut p = Vec::new();
        uvarint(&mut p, i as u64);
        wstr(&mut p, t);
        uvarint(&mut p, params.len() as u64);
        for n in *params {
            wstr(&mut p, n);
        }
        sock.write_all(&frame(0x02, &p)).unwrap();
    }

    const EXTRA_KEYS: &[&str] = &[
        "deployment.environment",
        "service.version",
        "host.name",
        "cloud.region",
        "k8s.namespace.name",
        "k8s.pod.name",
        "http.route",
        "client.address",
    ];
    if trace_attr != "none" {
        let mut p = Vec::new();
        uvarint(&mut p, 64);
        wstr(&mut p, "trace.id");
        sock.write_all(&frame(0x03, &p)).unwrap();
        let mut p = Vec::new();
        uvarint(&mut p, 65);
        wstr(&mut p, "scope.seq");
        sock.write_all(&frame(0x03, &p)).unwrap();
    }
    for (i, k) in EXTRA_KEYS.iter().enumerate().take(extra_fields) {
        let mut p = Vec::new();
        uvarint(&mut p, i as u64);
        wstr(&mut p, k);
        sock.write_all(&frame(0x03, &p)).unwrap();
    }
    // Low-cardinality values: this is the "log everything, chosen so it
    // compresses away" case, not random padding.
    const EXTRA_VALS: &[&str] = &[
        "production",
        "1.24.3",
        "ip-10-0-4-17",
        "us-east-1",
        "checkout",
        "checkout-7d9f8b-x2k4m",
        "/api/v1/orders",
        "10.0.4.17",
    ];

    let methods = ["GET", "POST", "PUT", "DELETE"];
    let paths = [
        "/api/v1/orders",
        "/api/v1/customers",
        "/api/v1/products",
        "/healthz",
    ];
    let providers = ["stripe", "adyen", "braintree"];
    let mut rng = Rng(0x2026_0818_5eed);
    let mut raw_bytes = 0u64;
    let start = Instant::now();
    let (mut sent, mut seq) = (0usize, 1u64);
    let first_ns: u64 = 1_700_000_000_000 * 1_000_000;

    let (mut transmitted, mut traced_events, mut error_events) = (0usize, 0usize, 0usize);
    let (mut requests, mut traced_requests, mut errored_requests) = (0u64, 0u64, 0u64);

    // A bounded working set, because real services touch the same orders and
    // customers repeatedly; drawing a fresh UUID per line models nothing.
    let ids: Vec<String> = if structured_ids {
        // What an SDK-generated id looks like: a counter, not entropy.
        (0..20_000u64).map(|i| format!("{i:016x}")).collect()
    } else {
        (0..20_000u64)
            .map(|i| {
                format!(
                    "{:08x}-{:04x}-4{:03x}-8{:03x}-{:012x}",
                    i * 2654435761,
                    i % 65536,
                    i % 4096,
                    i % 4096,
                    i * 1099511628211u64 % (1u64 << 48)
                )
            })
            .collect()
    };
    // Skewed access concentrates on the low indices, which is also where the
    // dictionary assigns its smallest reference ids.
    let pick = |r: u64, n: usize| -> usize {
        if zipf {
            let u = (r % 1_000_000) as f64 / 1_000_000.0;
            ((n as f64) * u * u * u) as usize % n
        } else {
            (r as usize) % n
        }
    };

    // One record at a time, so a record the buffer would have dropped can be
    // built and then not appended. Reused across the run, not allocated per
    // event.
    let mut rec: Vec<u8> = Vec::with_capacity(256);

    while sent < total {
        let n = per_batch.min(total - sent);
        let mut body = Vec::with_capacity(n * 64);
        let mut in_batch = 0usize;
        let (mut base_ns, mut prev_ns) = (0u64, 0u64);
        for k in 0..n {
            let index = sent + k;
            let ts_ns = first_ns + index as u64 * tick_ns;
            let ms = ts_ns / 1_000_000;
            let req = (index / REQUEST_PATH.len()) as u64;
            let step = index % REQUEST_PATH.len();
            let traced = trace_attr != "none" && draw(req, SALT_TRACED) < traced_per_million;
            let errored = draw(req, SALT_ERRORED) < errored_per_million;
            if step == 0 {
                requests += 1;
                traced_requests += u64::from(traced);
                errored_requests += u64::from(errored);
            }

            let r = rng.next();
            let (site, lvl, sev, service) = if correlated {
                let mut site = REQUEST_PATH[step];
                if errored {
                    // Exactly one ERROR line per failing request: the number
                    // of error lines inside a failure changes nothing a
                    // trace-keyed buffer decides (it commits the whole trace
                    // either way), so one is enough, and conservative for how
                    // much of the stream is ERROR-severity.
                    let at_payment = draw(req, SALT_FAIL_STEP) < FAIL_AT_PAYMENT_PER_MILLION;
                    if at_payment && step == PAYMENT_STEP {
                        site = SITE_PAYMENT_DECLINED;
                    } else if !at_payment && step == RESPONSE_STEP {
                        site = SITE_REQUEST_FAILED;
                    }
                }
                let (lvl, sev) = SITE_LEVEL[site];
                // A process belongs to one service for its lifetime.
                (site, lvl, sev, SERVICES[0])
            } else {
                let site = (r % HAPPY_SITES as u64) as usize;
                let (lvl, sev) = LEVELS[(r >> 40) as usize % LEVELS.len()];
                (
                    site,
                    lvl,
                    sev,
                    SERVICES[(r >> 44) as usize % SERVICES.len()],
                )
            };

            rec.clear();
            rec.push(sev);
            uvarint(&mut rec, site as u64);
            // Context reference: 0 for none, otherwise the declared id plus one.
            // Trace id as a first-class field: no attribute, no context frame.
            if trace_id_field && traced {
                rec.push(1);
                rec.extend_from_slice(&trace_id(req, structured_ids).to_be_bytes());
            } else {
                rec.push(0);
            }
            let params = TEMPLATES[site].1;
            uvarint(&mut rec, params.len() as u64);

            // Build the args once, use them for both the wire frame and the
            // rendered line, so the two sides cannot drift.
            let msg: String = match site {
                0 => {
                    let (m, path, st, d) = (
                        methods[(r >> 8) as usize % methods.len()],
                        paths[(r >> 16) as usize % paths.len()],
                        200 + (r % 3) * 100,
                        r % 900,
                    );
                    rec.push(4);
                    wstr(&mut rec, m);
                    rec.push(4);
                    wstr(&mut rec, path);
                    rec.push(1);
                    svarint(&mut rec, st as i64);
                    rec.push(1);
                    svarint(&mut rec, d as i64);
                    format!("request {m} {path} completed with {st} in {d}ms")
                }
                1 => {
                    let (u, ip, s) = (
                        r % 100_000,
                        format!(
                            "10.{}.{}.{}",
                            (r >> 8) % 256,
                            (r >> 16) % 256,
                            (r >> 24) % 256
                        ),
                        &ids[pick(r >> 12, ids.len())],
                    );
                    rec.push(1);
                    svarint(&mut rec, u as i64);
                    rec.push(4);
                    wstr(&mut rec, &ip);
                    rec.push(4);
                    wstr(&mut rec, s);
                    format!("user {u} logged in from {ip} session {s}")
                }
                2 => {
                    let (o, c, cents) = (
                        &ids[pick(r >> 4, ids.len())],
                        &ids[pick(r >> 20, ids.len())],
                        r % 400_000,
                    );
                    rec.push(4);
                    wstr(&mut rec, o);
                    rec.push(4);
                    wstr(&mut rec, c);
                    rec.push(1);
                    svarint(&mut rec, cents as i64);
                    format!("order {o} created for customer {c} totalling {cents} cents")
                }
                3 => {
                    let (pid, prov, d) = (
                        &ids[pick(r >> 6, ids.len())],
                        providers[(r >> 28) as usize % providers.len()],
                        r % 4000,
                    );
                    rec.push(4);
                    wstr(&mut rec, pid);
                    rec.push(4);
                    wstr(&mut rec, prov);
                    rec.push(1);
                    svarint(&mut rec, d as i64);
                    format!("payment {pid} authorised via {prov} in {d}ms")
                }
                4 => {
                    let (key, d) = (format!("order:{}", r % 50_000), r % 200);
                    rec.push(4);
                    wstr(&mut rec, &key);
                    rec.push(1);
                    svarint(&mut rec, d as i64);
                    format!("cache miss for {key}, fetched from primary in {d}ms")
                }
                5 => {
                    let (res, sku, q) = (
                        &ids[pick(r >> 10, ids.len())],
                        format!("SKU-{:06}", r % 99_999),
                        r % 200,
                    );
                    rec.push(4);
                    wstr(&mut rec, res);
                    rec.push(4);
                    wstr(&mut rec, &sku);
                    rec.push(1);
                    svarint(&mut rec, q as i64);
                    format!("inventory reservation {res} for sku {sku} quantity {q}")
                }
                6 => "health check ok".to_string(),
                SITE_REQUEST_FAILED => {
                    let (m, path, st, d) = (
                        methods[(r >> 8) as usize % methods.len()],
                        paths[(r >> 16) as usize % paths.len()],
                        500 + (r % 4),
                        r % 900,
                    );
                    rec.push(4);
                    wstr(&mut rec, m);
                    rec.push(4);
                    wstr(&mut rec, path);
                    rec.push(1);
                    svarint(&mut rec, st as i64);
                    rec.push(1);
                    svarint(&mut rec, d as i64);
                    format!("request {m} {path} failed with {st} after {d}ms")
                }
                _ => {
                    let (pid, prov, why) = (
                        &ids[pick(r >> 6, ids.len())],
                        providers[(r >> 28) as usize % providers.len()],
                        DECLINE_REASONS[(r >> 32) as usize % DECLINE_REASONS.len()],
                    );
                    rec.push(4);
                    wstr(&mut rec, pid);
                    rec.push(4);
                    wstr(&mut rec, prov);
                    rec.push(4);
                    wstr(&mut rec, why);
                    format!("payment {pid} declined by {prov}: {why}")
                }
            };
            // One trace id per request, shared by every line it emits.
            let want_trace = traced
                && match trace_attr.as_str() {
                    _ if trace_id_field => false,
                    "all" => true,
                    "first" => step == 0,
                    _ => false,
                };
            // In "first" mode every event must still say which request it
            // belongs to, or a reader can't attach the trace id to the other
            // seven lines. Charging for that reference keeps the comparison
            // against the other mechanisms fair.
            let need_scope_ref = trace_attr == "first" && traced;
            uvarint(
                &mut rec,
                extra_fields as u64 + u64::from(want_trace) + u64::from(need_scope_ref),
            );
            if need_scope_ref {
                uvarint(&mut rec, 65);
                rec.push(1);
                svarint(&mut rec, req as i64);
            }
            if want_trace {
                uvarint(&mut rec, 64);
                rec.push(4);
                wstr(&mut rec, &format!("{:032x}", trace_id(req, structured_ids)));
            }
            // Every line logically carries the trace id, whether or not it is
            // transmitted, so the raw side is the same for both modes.
            if traced {
                raw_bytes += 32 + "trace.id".len() as u64 + 2;
            }
            for j in 0..extra_fields {
                uvarint(&mut rec, j as u64);
                rec.push(4);
                wstr(&mut rec, EXTRA_VALS[j % EXTRA_VALS.len()]);
                raw_bytes += (EXTRA_KEYS[j % EXTRA_KEYS.len()].len()
                    + EXTRA_VALS[j % EXTRA_VALS.len()].len()
                    + 2) as u64;
            }

            // The line a conventional logger writes: timestamp, level and
            // service prefixed onto the message. Written for every generated
            // event, including the ones a buffer would drop, because the raw
            // side is what a traditional logger would have stored.
            let line = format!("{} {lvl}  {service} {msg}", iso(ms));
            raw_bytes += line.len() as u64 + 1;
            if let Some(w) = raw_out.as_mut() {
                writeln!(w, "{line}").unwrap();
            }

            traced_events += usize::from(traced);
            error_events += usize::from(sev >= 17);
            // The whole of the buffer's decision: a line with no trace id
            // cannot be grouped, so it is kept; a line whose trace contains an
            // error is kept with the rest of that trace; everything else goes.
            let transmit = !drop_clean_traces || !traced || errored;
            if transmit {
                if in_batch == 0 {
                    base_ns = ts_ns;
                    prev_ns = ts_ns;
                }
                svarint(&mut body, (ts_ns - prev_ns) as i64);
                prev_ns = ts_ns;
                body.extend_from_slice(&rec);
                in_batch += 1;
            }
        }
        if in_batch > 0 {
            let mut p = Vec::with_capacity(body.len() + 24);
            p.extend_from_slice(&seq.to_le_bytes());
            p.extend_from_slice(&base_ns.to_le_bytes());
            uvarint(&mut p, in_batch as u64);
            p.extend_from_slice(&body);
            sock.write_all(&frame(0x04, &p)).unwrap();
            seq += 1;
            transmitted += in_batch;
        }
        sent += n;
        if rate > 0 {
            let due = start + Duration::from_nanos(tick_ns * sent as u64);
            if let Some(wait) = due.checked_duration_since(Instant::now()) {
                std::thread::sleep(wait);
            }
        }
    }
    sock.flush().unwrap();
    if let Some(mut w) = raw_out {
        w.flush().unwrap();
    }
    let write_elapsed = start.elapsed();
    // Nothing was sent, so nothing will ever be acked; waiting would just burn
    // the 300s timeout.
    let acked = seq == 1 || wait_for_ack(&mut sock, seq - 1);
    let elapsed = start.elapsed();
    std::thread::sleep(Duration::from_millis(2000));
    drop(sock);

    println!("events        {sent} generated, {transmitted} transmitted");
    println!(
        "write time    {:.2}s (into the socket buffer only)",
        write_elapsed.as_secs_f64()
    );
    if acked {
        println!(
            "acked time    {:.2}s (fsynced and durable)",
            elapsed.as_secs_f64()
        );
        println!(
            "rate          {:.0} events/sec sustained",
            sent as f64 / elapsed.as_secs_f64()
        );
    } else {
        println!("acked time    NOT ACKED -- rate below is a floor");
        println!(
            "rate          >{:.0} events/sec",
            sent as f64 / elapsed.as_secs_f64()
        );
    }
    println!(
        "rendered raw  {raw_bytes} bytes ({:.1} bytes/event)",
        raw_bytes as f64 / sent as f64
    );
    println!(
        "LOADGEN {{\"generated\":{sent},\"transmitted\":{transmitted},\
         \"traced_events\":{traced_events},\"error_events\":{error_events},\
         \"requests\":{requests},\"traced_requests\":{traced_requests},\
         \"errored_requests\":{errored_requests},\"acked\":{acked},\
         \"elapsed_s\":{:.3},\"generate_rate\":{:.1},\"transmit_rate\":{:.1}}}",
        elapsed.as_secs_f64(),
        sent as f64 / write_elapsed.as_secs_f64(),
        transmitted as f64 / write_elapsed.as_secs_f64(),
    );
}
