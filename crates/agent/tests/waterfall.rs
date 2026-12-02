//! `logpress waterfall`: rebuilds one request from the store.
//!
//! Drives the shipped binary: an agent ingests over OTLP and a separate
//! `waterfall` invocation reads it back, so the span index, parent index,
//! and span id a log line names all survive a round trip through a block.
//!
//! The protobuf is hand-written from the .proto field numbers, same as the
//! other OTLP tests: a second statement of the wire format, not a check
//! that prost agrees with itself.
//!
//! Three shapes:
//!
//! - a request across two services, with two operations running at once,
//!   where nesting by the clock would attach a grandchild to the wrong
//!   branch;
//! - a request that died: log lines with no span, which a span store has
//!   nothing to show for;
//! - a trace of nothing but log lines, every trace in a store that
//!   receives logs and no spans.

mod common;

use common::{logpress, wait_for_events, Agent};
use serde_json::Value;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

fn uvarint(mut v: u64) -> Vec<u8> {
    let mut o = Vec::new();
    while v >= 0x80 {
        o.push((v as u8) | 0x80);
        v >>= 7;
    }
    o.push(v as u8);
    o
}

fn tag(field: u32, wire: u32) -> Vec<u8> {
    uvarint(((field << 3) | wire) as u64)
}

/// A length-delimited field.
fn ld(field: u32, body: &[u8]) -> Vec<u8> {
    let mut o = tag(field, 2);
    o.extend_from_slice(&uvarint(body.len() as u64));
    o.extend_from_slice(body);
    o
}

fn fixed64(field: u32, v: u64) -> Vec<u8> {
    let mut o = tag(field, 1);
    o.extend_from_slice(&v.to_le_bytes());
    o
}

fn varint(field: u32, v: u64) -> Vec<u8> {
    let mut o = tag(field, 0);
    o.extend_from_slice(&uvarint(v));
    o
}

/// `AnyValue { string_value = 1 }`
fn any_str(s: &str) -> Vec<u8> {
    ld(1, s.as_bytes())
}

/// `KeyValue { key = 1, value = 2 }`
fn kv(k: &str, v: Vec<u8>) -> Vec<u8> {
    let mut o = ld(1, k.as_bytes());
    o.extend_from_slice(&ld(2, &v));
    o
}

/// `Span`: trace_id = 1, span_id = 2, parent_span_id = 4, name = 5,
/// start = 7 (fixed64), end = 8 (fixed64).
fn span(name: &str, id: u8, parent: Option<u8>, from_ms: u64, to_ms: u64) -> Vec<u8> {
    let mut o = ld(1, &trace_id());
    o.extend_from_slice(&ld(2, &span_id(id)));
    if let Some(p) = parent {
        o.extend_from_slice(&ld(4, &span_id(p)));
    }
    o.extend_from_slice(&ld(5, name.as_bytes()));
    o.extend_from_slice(&fixed64(7, T + from_ms * MS));
    o.extend_from_slice(&fixed64(8, T + to_ms * MS));
    o
}

/// `ScopeSpans`: scope = 1, spans = 2. `InstrumentationScope`: name = 1.
fn scope_spans(spans: &[Vec<u8>]) -> Vec<u8> {
    let mut o = ld(1, &ld(1, b"test"));
    for s in spans {
        o.extend_from_slice(&ld(2, s));
    }
    o
}

/// `ResourceSpans`: resource = 1, scope_spans = 2. `Resource`: attributes = 1.
fn resource_spans(service: &str, spans: &[Vec<u8>]) -> Vec<u8> {
    let mut o = ld(1, &ld(1, &kv("service.name", any_str(service))));
    o.extend_from_slice(&ld(2, &scope_spans(spans)));
    o
}

/// `LogRecord`: time = 1 (fixed64), severity_number = 2, body = 5,
/// trace_id = 9, span_id = 10, observed_time = 11 (fixed64).
fn log_record(body: &str, at_ms: u64, span: Option<u8>) -> Vec<u8> {
    let at = T + at_ms * MS;
    let mut o = fixed64(1, at);
    o.extend_from_slice(&fixed64(11, at));
    o.extend_from_slice(&varint(2, 9));
    o.extend_from_slice(&ld(5, &any_str(body)));
    o.extend_from_slice(&ld(9, &trace_id()));
    if let Some(s) = span {
        o.extend_from_slice(&ld(10, &span_id(s)));
    }
    o
}

/// `ScopeLogs`: scope = 1, log_records = 2.
fn scope_logs(records: &[Vec<u8>]) -> Vec<u8> {
    let mut o = ld(1, &ld(1, b"test"));
    for r in records {
        o.extend_from_slice(&ld(2, r));
    }
    o
}

/// `ResourceLogs`: resource = 1, scope_logs = 2.
fn resource_logs(service: &str, records: &[Vec<u8>]) -> Vec<u8> {
    let mut o = ld(1, &ld(1, &kv("service.name", any_str(service))));
    o.extend_from_slice(&ld(2, &scope_logs(records)));
    o
}

/// `ExportTraceServiceRequest` and `ExportLogsServiceRequest` both number their
/// only field 1.
fn export(groups: &[Vec<u8>]) -> Vec<u8> {
    let mut o = Vec::new();
    for g in groups {
        o.extend_from_slice(&ld(1, g));
    }
    o
}

const T: u64 = 1_700_000_000_000_000_000;
const MS: u64 = 1_000_000;
const TRACE_HEX: &str = "9f2c40b1e7a34d8ab05c61d3f8e07a24";

fn trace_id() -> Vec<u8> {
    (0..16)
        .map(|i| u8::from_str_radix(&TRACE_HEX[i * 2..i * 2 + 2], 16).expect("hex"))
        .collect()
}

fn span_id(n: u8) -> Vec<u8> {
    vec![n, 0xd1, 0, 0, 0, 0, 0, n]
}

fn post(sock: &Path, path: &str, body: &[u8]) {
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: t\r\nContent-Type: application/x-protobuf\r\n\
         Content-Length: {}\r\n\r\n",
        body.len()
    );
    let mut s = UnixStream::connect(sock).expect("connect to the OTLP socket");
    s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let mut req = head.into_bytes();
    req.extend_from_slice(body);
    s.write_all(&req).expect("write the request");
    s.flush().unwrap();

    let mut buf = Vec::new();
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        let mut c = [0u8; 1024];
        let n = s.read(&mut c).expect("read the response");
        assert!(n > 0, "connection closed before a response");
        buf.extend_from_slice(&c[..n]);
    }
    let head = String::from_utf8_lossy(&buf);
    assert!(head.starts_with("HTTP/1.1 200"), "OTLP refused it: {head}");
}

/// An agent that accepts OTLP over a unix socket. `keep_ids` turns on
/// `ingest.span_ids_original`, so a log line's own span id survives rather
/// than being replaced by the store's internal number.
fn otlp_agent(dir: &Path, keep_ids: bool) -> (Agent, PathBuf) {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    let otlp = PathBuf::from(format!(
        "/tmp/lp-wf{}-{}.sock",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_file(&otlp);
    let spec = format!("unix:{}", otlp.display());
    let agent = Agent::start_with(dir, |c| {
        c.arg("--otlp-listen").arg(&spec);
        c.env("LOGPRESS_BLOCK_MAX_AGE_MS", "200");
        if keep_ids {
            c.env("LOGPRESS_SPAN_IDS_ORIGINAL", "1");
        }
    });
    for i in 0..200 {
        if UnixStream::connect(&otlp).is_ok() {
            return (agent, otlp);
        }
        assert!(
            i < 199,
            "OTLP socket never accepted:\n{}",
            agent.stderr_so_far()
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    unreachable!()
}

fn waterfall(dir: &Path, extra: &[&str]) -> String {
    let out = logpress()
        .arg("--data")
        .arg(dir)
        .arg("waterfall")
        .arg("--trace-id")
        .arg(TRACE_HEX)
        .arg("--since")
        .arg("4000d")
        .args(extra)
        .output()
        .expect("run waterfall");
    assert!(
        out.status.success(),
        "waterfall failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).to_string()
}

fn report(dir: &Path) -> Value {
    let text = waterfall(dir, &["--json"]);
    serde_json::from_str(&text)
        .unwrap_or_else(|e| panic!("waterfall --json was not JSON: {e}\n{text}"))
}

/// The child of `node` with this name, or a failure naming what was there.
fn child<'a>(node: &'a Value, name: &str) -> &'a Value {
    let kids = node["children"].as_array().expect("children");
    kids.iter().find(|c| c["name"] == name).unwrap_or_else(|| {
        let there: Vec<&str> = kids.iter().filter_map(|c| c["name"].as_str()).collect();
        panic!(
            "no child {name:?} of {:?}; there are {there:?}",
            node["name"]
        )
    })
}

fn ms(node: &Value, field: &str) -> u64 {
    node[field]
        .as_u64()
        .unwrap_or_else(|| panic!("{field} is not a number: {node}"))
        / MS
}

/// `reserve stock` and `charge card` run at once, and `insert row` belongs
/// to `reserve stock`; by the clock alone it would land under `charge
/// card`, the smallest interval containing it. This fails if the tree is
/// ever rebuilt from timestamps instead of the sent parent links.
#[test]
fn a_request_across_two_services_comes_back_as_the_tree_it_was_sent_as() {
    let tmp = tempfile::tempdir().unwrap();
    let (agent, sock) = otlp_agent(tmp.path(), true);

    post(
        &sock,
        "/v1/traces",
        &export(&[
            resource_spans("gateway", &[span("GET /checkout", 1, None, 0, 100)]),
            resource_spans(
                "orders-api",
                &[
                    span("POST /orders", 2, Some(1), 10, 90),
                    span("reserve stock", 3, Some(2), 20, 85),
                    span("charge card", 4, Some(2), 25, 60),
                    span("insert row", 5, Some(3), 30, 40),
                ],
            ),
        ]),
    );
    post(
        &sock,
        "/v1/logs",
        &export(&[resource_logs(
            "orders-api",
            &[
                log_record("reserving 3 units", 31, Some(5)),
                log_record("stock reserved", 38, Some(5)),
            ],
        )]),
    );
    wait_for_events(
        tmp.path(),
        7,
        Duration::from_secs(30),
        "spans and lines land",
    );
    drop(agent);

    let r = report(tmp.path());
    assert_eq!(r["counts"]["spans"], 5);
    assert_eq!(r["counts"]["log_lines"], 2);
    assert_eq!(r["counts"]["services"], 2);
    assert_eq!(
        r["counts"]["depth"], 4,
        "four spans deep across the two services"
    );

    let roots = r["roots"].as_array().expect("roots");
    assert_eq!(roots.len(), 1, "one root: {roots:?}");
    let gateway = &roots[0];
    assert_eq!(gateway["name"], "GET /checkout");
    assert_eq!(gateway["service"], "gateway");
    assert_eq!(ms(gateway, "duration_ns"), 100);

    let orders = child(gateway, "POST /orders");
    assert_eq!(orders["service"], "orders-api");
    assert_eq!(ms(orders, "offset_ns"), 10);
    assert_eq!(ms(orders, "duration_ns"), 80);

    let reserve = child(orders, "reserve stock");
    let charge = child(orders, "charge card");
    assert_eq!(ms(reserve, "duration_ns"), 65);
    assert_eq!(ms(charge, "duration_ns"), 35);

    // `charge card` is the innermost stored interval around `insert row`;
    // `insert row` is not its child.
    assert!(
        charge["children"].as_array().expect("children").is_empty(),
        "the span the clock points at picked up a child: {charge}"
    );
    let insert = child(reserve, "insert row");
    assert_eq!(ms(insert, "duration_ns"), 10);

    // The lines the request wrote, under the span that wrote them.
    let lines = insert["lines"].as_array().expect("lines");
    assert_eq!(lines.len(), 2, "{insert}");
    assert_eq!(lines[0]["body"], "reserving 3 units");
    assert_eq!(lines[1]["body"], "stock reserved");
    assert_eq!(r["findings"]["lines_attached_to_a_span"], 2);
    assert_eq!(r["findings"]["lines_not_attached"], 0);

    // Two services share one numbering; no number is claimed twice.
    assert!(
        r["findings"]["index_collisions"]
            .as_array()
            .expect("collisions")
            .is_empty(),
        "{}",
        r["findings"]
    );
    let space = r["findings"]["index_space"]
        .as_array()
        .expect("index space");
    assert_eq!(space.len(), 2);
    let used: Vec<(u64, u64)> = space
        .iter()
        .map(|s| {
            (
                s["lowest_index"].as_u64().expect("lowest"),
                s["highest_index"].as_u64().expect("highest"),
            )
        })
        .collect();
    let (a, b) = (used[0], used[1]);
    assert!(a.1 < b.0 || b.1 < a.0, "the two ranges overlap: {used:?}");

    // The scan reports what it cost, and the bloom is why it is small.
    assert!(r["scan"]["blocks_decoded"].as_u64().expect("blocks") >= 1);
    assert!(
        r["scan"]["blocks_with_a_row"]
            .as_u64()
            .expect("blocks with a row")
            >= 1
    );
    assert!(r["scan"]["rows_matched"].as_u64().expect("rows") >= 7);
}

/// A span is exported only when it finishes, so a request that dies
/// mid-span leaves no span for a span store to show. The log lines name the
/// span they were written inside, which is enough to draw it as an interval
/// that never closed.
#[test]
fn a_request_that_died_keeps_the_span_a_span_store_would_lose() {
    let tmp = tempfile::tempdir().unwrap();
    let (agent, sock) = otlp_agent(tmp.path(), true);

    post(
        &sock,
        "/v1/traces",
        &export(&[resource_spans(
            "gateway",
            &[span("GET /checkout", 1, None, 0, 100)],
        )]),
    );
    post(
        &sock,
        "/v1/logs",
        &export(&[
            resource_logs("gateway", &[log_record("routing to orders", 2, Some(1))]),
            resource_logs(
                "orders-api",
                &[
                    log_record("charging card", 20, Some(7)),
                    log_record("connection reset by peer", 55, Some(7)),
                ],
            ),
        ]),
    );
    wait_for_events(
        tmp.path(),
        4,
        Duration::from_secs(30),
        "the dead request lands",
    );
    drop(agent);

    let r = report(tmp.path());
    let unfinished = r["findings"]["unfinished"].as_array().expect("unfinished");
    assert_eq!(unfinished.len(), 1, "{}", r["findings"]);
    assert_eq!(unfinished[0]["lines"], 2);
    // Every span here carries the id it arrived with, so nothing else could
    // be the span these lines came from.
    assert_eq!(r["findings"]["spans_with_no_stored_id"], 0);
    assert_eq!(r["findings"]["unfinished_proved"], 1);

    let roots = r["roots"].as_array().expect("roots");
    let died = roots
        .iter()
        .find(|n| n["kind"] == "unfinished")
        .unwrap_or_else(|| panic!("the span that never finished is missing: {roots:?}"));
    assert!(died["end_unix_nano"].is_null(), "nothing recorded an end");
    assert!(died["duration_ns"].is_null());
    let lines = died["lines"].as_array().expect("lines");
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[1]["body"], "connection reset by peer");

    // And the span that did finish still has its own line under it.
    let gateway = roots
        .iter()
        .find(|n| n["name"] == "GET /checkout")
        .expect("the root span");
    assert_eq!(gateway["lines"].as_array().expect("lines").len(), 1);

    let text = waterfall(tmp.path(), &[]);
    assert!(text.contains("unfinished"), "{text}");
    assert!(text.contains("connection reset by peer"), "{text}");
}

/// Every trace in a store that receives logs and no spans looks like this,
/// so it must draw a timeline instead of erroring. Runs with the default (no
/// original span ids kept).
#[test]
fn a_trace_of_only_log_lines_still_draws_a_timeline() {
    let tmp = tempfile::tempdir().unwrap();
    let (agent, sock) = otlp_agent(tmp.path(), false);

    post(
        &sock,
        "/v1/logs",
        &export(&[resource_logs(
            "checkout-web",
            &[
                log_record("POST /checkout", 0, Some(1)),
                log_record("cart has 3 items", 4, Some(1)),
                log_record("checkout finished", 9, None),
            ],
        )]),
    );
    wait_for_events(tmp.path(), 3, Duration::from_secs(30), "the lines land");
    drop(agent);

    let r = report(tmp.path());
    assert_eq!(r["counts"]["spans"], 0);
    assert_eq!(r["counts"]["log_lines"], 3);
    assert_eq!(r["window"]["duration_ns"], 9 * MS);
    assert_eq!(r["loose_lines"].as_array().expect("loose").len(), 1);

    let text = waterfall(tmp.path(), &[]);
    for body in ["POST /checkout", "cart has 3 items", "checkout finished"] {
        assert!(text.contains(body), "{body} is missing from\n{text}");
    }
}

/// The bloom rules every block out, so nothing is decoded, and nothing
/// decoded needs the templates or the trained zstd dictionaries. A lookup
/// that reads no block should read none of them.
///
/// Asserted on `scan.id_tables_read`, not `startup_ms`, since on a
/// store this small a timing couldn't tell the two cases apart.
#[test]
fn a_trace_the_bloom_rules_out_reads_none_of_the_id_tables() {
    let tmp = tempfile::tempdir().unwrap();
    let (agent, sock) = otlp_agent(tmp.path(), true);
    post(
        &sock,
        "/v1/traces",
        &export(&[resource_spans(
            "gateway",
            &[span("GET /checkout", 1, None, 0, 100)],
        )]),
    );
    wait_for_events(tmp.path(), 1, Duration::from_secs(30), "the span lands");
    drop(agent);

    // A trace id never held, over a window that does hold the one block
    // there is: the bloom rules the block out, not the time range.
    let out = logpress()
        .arg("--data")
        .arg(tmp.path())
        .arg("waterfall")
        .arg("--trace-id")
        .arg("00000000000000000000000000000001")
        .arg("--since")
        .arg("4000d")
        .arg("--json")
        .output()
        .expect("run waterfall");
    assert!(
        out.status.success(),
        "waterfall failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let r: Value = serde_json::from_str(&text)
        .unwrap_or_else(|e| panic!("waterfall --json was not JSON: {e}\n{text}"));
    assert_eq!(r["counts"]["rows"], 0, "{text}");
    assert_eq!(r["scan"]["blocks_decoded"], 0, "{text}");
    assert!(
        r["scan"]["blocks_pruned_bloom"].as_u64().unwrap_or(0) > 0,
        "no block was ruled out by the bloom, so this proves nothing: {text}"
    );
    assert_eq!(
        r["scan"]["id_tables_read"], false,
        "a lookup that decoded no block loaded the id tables anyway: {text}"
    );
}

#[test]
fn a_trace_that_is_not_here_says_so() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let (agent, sock) = otlp_agent(&data, false);
    post(
        &sock,
        "/v1/logs",
        &export(&[resource_logs(
            "checkout-web",
            &[log_record("something else entirely", 0, None)],
        )]),
    );
    wait_for_events(&data, 1, Duration::from_secs(30), "the line lands");
    drop(agent);

    let out = logpress()
        .arg("--data")
        .arg(&data)
        .arg("waterfall")
        .arg("--trace-id")
        .arg("00000000000000000000000000000001")
        .arg("--since")
        .arg("4000d")
        .output()
        .expect("run waterfall");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("nothing stored under this trace id"),
        "{stdout}"
    );
}
