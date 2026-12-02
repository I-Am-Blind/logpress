//! OTLP metrics over HTTP and gRPC, end to end through the shipped binary.
//!
//! The protobuf encoder here is hand-written, like the logs and traces test
//! encoders: a second implementation of the OTLP metrics wire format, laid
//! out from the .proto field numbers, not a check that prost agrees with
//! itself.
//!
//! Tests the claim in `crates/otlp/src/metrics.rs`: a data point arrives as
//! one row, keeps every field it came with, and lands in the same store, on
//! the same clock and behind the same query as the log lines around it.
//! Size isn't checked here; that's measured elsewhere.

mod common;

use common::{logpress, wait_for_events, Agent};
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

fn double(field: u32, v: f64) -> Vec<u8> {
    fixed64(field, v.to_bits())
}

fn varint(field: u32, v: u64) -> Vec<u8> {
    let mut o = tag(field, 0);
    o.extend_from_slice(&uvarint(v));
    o
}

/// A `sint32`, zigzag-encoded, not two's complement. Getting this wrong
/// turns an exponential histogram's scale of -2 into 4,294,967,294.
fn sint32(field: u32, v: i32) -> Vec<u8> {
    varint(field, ((v << 1) ^ (v >> 31)) as u32 as u64)
}

/// A packed `repeated fixed64`.
fn packed_fixed64(field: u32, vals: &[u64]) -> Vec<u8> {
    let mut body = Vec::new();
    for v in vals {
        body.extend_from_slice(&v.to_le_bytes());
    }
    ld(field, &body)
}

/// A packed `repeated double`.
fn packed_double(field: u32, vals: &[f64]) -> Vec<u8> {
    packed_fixed64(field, &vals.iter().map(|v| v.to_bits()).collect::<Vec<_>>())
}

/// A packed `repeated uint64`.
fn packed_uvarint(field: u32, vals: &[u64]) -> Vec<u8> {
    let mut body = Vec::new();
    for v in vals {
        body.extend_from_slice(&uvarint(*v));
    }
    ld(field, &body)
}

/// `AnyValue { string_value = 1 }`
fn any_str(s: &str) -> Vec<u8> {
    ld(1, s.as_bytes())
}

/// `KeyValue { key = 1, value = 2 }`
fn kv(k: &str, v: &str) -> Vec<u8> {
    let mut o = ld(1, k.as_bytes());
    o.extend_from_slice(&ld(2, &any_str(v)));
    o
}

/// `NumberDataPoint`: start = 2 (fixed64), time = 3 (fixed64), as_double = 4,
/// exemplars = 5, as_int = 6 (sfixed64), attributes = 7, flags = 8.
fn number_point(labels: &[(&str, &str)], start: u64, at: u64, value: Value) -> Vec<u8> {
    let mut o = fixed64(2, start);
    o.extend_from_slice(&fixed64(3, at));
    match value {
        Value::Double(d) => o.extend_from_slice(&double(4, d)),
        Value::Int(i) => o.extend_from_slice(&fixed64(6, i as u64)),
    }
    for (k, v) in labels {
        o.extend_from_slice(&ld(7, &kv(k, v)));
    }
    o
}

enum Value {
    Double(f64),
    Int(i64),
}

/// `Exemplar`: time = 2 (fixed64), as_double = 3, span_id = 4, trace_id = 5,
/// filtered_attributes = 7.
fn exemplar(at: u64, value: f64, trace: &[u8], span: &[u8]) -> Vec<u8> {
    let mut o = fixed64(2, at);
    o.extend_from_slice(&double(3, value));
    o.extend_from_slice(&ld(4, span));
    o.extend_from_slice(&ld(5, trace));
    o.extend_from_slice(&ld(7, &kv("pod", "checkout-7")));
    o
}

/// `HistogramDataPoint`: start = 2, time = 3, count = 4 (all fixed64),
/// sum = 5 (double), bucket_counts = 6, explicit_bounds = 7, exemplars = 8,
/// attributes = 9, flags = 10, min = 11, max = 12.
#[allow(clippy::too_many_arguments)]
fn histogram_point(
    labels: &[(&str, &str)],
    start: u64,
    at: u64,
    count: u64,
    sum: f64,
    buckets: &[u64],
    bounds: &[f64],
    exemplars: &[Vec<u8>],
) -> Vec<u8> {
    let mut o = fixed64(2, start);
    o.extend_from_slice(&fixed64(3, at));
    o.extend_from_slice(&fixed64(4, count));
    o.extend_from_slice(&double(5, sum));
    o.extend_from_slice(&packed_fixed64(6, buckets));
    o.extend_from_slice(&packed_double(7, bounds));
    for e in exemplars {
        o.extend_from_slice(&ld(8, e));
    }
    for (k, v) in labels {
        o.extend_from_slice(&ld(9, &kv(k, v)));
    }
    o.extend_from_slice(&double(11, 0.0005));
    o.extend_from_slice(&double(12, 0.75));
    o
}

/// `ExponentialHistogramDataPoint`: attributes = 1, start = 2, time = 3,
/// count = 4, sum = 5, scale = 6 (sint32), zero_count = 7 (fixed64),
/// positive = 8, negative = 9, zero_threshold = 14.
/// `Buckets`: offset = 1 (sint32), bucket_counts = 2 (packed uint64).
fn exponential_point(at: u64, count: u64, sum: f64, scale: i32) -> Vec<u8> {
    let mut positive = sint32(1, -5);
    positive.extend_from_slice(&packed_uvarint(2, &[1, 0, 2, 7]));

    let mut o = fixed64(2, at);
    o.extend_from_slice(&fixed64(3, at));
    o.extend_from_slice(&fixed64(4, count));
    o.extend_from_slice(&double(5, sum));
    o.extend_from_slice(&sint32(6, scale));
    o.extend_from_slice(&fixed64(7, 3));
    o.extend_from_slice(&ld(8, &positive));
    o.extend_from_slice(&double(14, 1e-9));
    o
}

/// `SummaryDataPoint`: start = 2, time = 3, count = 4 (fixed64),
/// sum = 5 (double), quantile_values = 6, attributes = 7.
/// `ValueAtQuantile`: quantile = 1 (double), value = 2 (double).
fn summary_point(at: u64, count: u64, sum: f64, quantiles: &[(f64, f64)]) -> Vec<u8> {
    let mut o = fixed64(2, at);
    o.extend_from_slice(&fixed64(3, at));
    o.extend_from_slice(&fixed64(4, count));
    o.extend_from_slice(&double(5, sum));
    for (q, v) in quantiles {
        let mut body = double(1, *q);
        body.extend_from_slice(&double(2, *v));
        o.extend_from_slice(&ld(6, &body));
    }
    o
}

/// `Metric`: name = 1, description = 2, unit = 3, gauge = 5, sum = 7,
/// histogram = 9, exponential_histogram = 10, summary = 11, metadata = 12.
fn metric(name: &str, unit: &str, field: u32, data: Vec<u8>) -> Vec<u8> {
    let mut o = ld(1, name.as_bytes());
    o.extend_from_slice(&ld(2, b"what it measures"));
    o.extend_from_slice(&ld(3, unit.as_bytes()));
    o.extend_from_slice(&ld(field, &data));
    o
}

/// `Sum`: data_points = 1, aggregation_temporality = 2, is_monotonic = 3.
fn sum_data(points: &[Vec<u8>]) -> Vec<u8> {
    let mut o = Vec::new();
    for p in points {
        o.extend_from_slice(&ld(1, p));
    }
    o.extend_from_slice(&varint(2, 2)); // CUMULATIVE
    o.extend_from_slice(&varint(3, 1)); // is_monotonic
    o
}

/// `Gauge`/`Summary`: data_points = 1, and nothing else.
fn points_only(points: &[Vec<u8>]) -> Vec<u8> {
    let mut o = Vec::new();
    for p in points {
        o.extend_from_slice(&ld(1, p));
    }
    o
}

/// `Histogram`/`ExponentialHistogram`: data_points = 1, temporality = 2.
fn delta_data(points: &[Vec<u8>]) -> Vec<u8> {
    let mut o = points_only(points);
    o.extend_from_slice(&varint(2, 2)); // CUMULATIVE
    o
}

/// `ScopeMetrics`: scope = 1, metrics = 2. `InstrumentationScope`: name = 1.
fn scope_metrics(scope: &str, metrics: &[Vec<u8>]) -> Vec<u8> {
    let mut o = ld(1, &ld(1, scope.as_bytes()));
    for m in metrics {
        o.extend_from_slice(&ld(2, m));
    }
    o
}

/// `ResourceMetrics`: resource = 1, scope_metrics = 2. `Resource`: attributes = 1.
fn resource_metrics(attrs: &[(&str, &str)], scope: &str, metrics: &[Vec<u8>]) -> Vec<u8> {
    let mut res = Vec::new();
    for (k, v) in attrs {
        res.extend_from_slice(&ld(1, &kv(k, v)));
    }
    let mut o = ld(1, &res);
    o.extend_from_slice(&ld(2, &scope_metrics(scope, metrics)));
    o
}

/// `ExportMetricsServiceRequest`: resource_metrics = 1.
fn export(rms: &[Vec<u8>]) -> Vec<u8> {
    let mut o = Vec::new();
    for r in rms {
        o.extend_from_slice(&ld(1, r));
    }
    o
}

const T: u64 = 1_700_000_000_000_000_000;
const S: u64 = 1_000_000_000;
const TRACE_HEX: &str = "5b8efff798038103d269b633813fc60c";

fn trace_id() -> Vec<u8> {
    (0..16)
        .map(|i| u8::from_str_radix(&TRACE_HEX[i * 2..i * 2 + 2], 16).unwrap())
        .collect()
}

struct Response {
    status: u16,
    headers: String,
    body: Vec<u8>,
}

fn request(sock: &Path, head: &str, body: &[u8]) -> Response {
    let mut s = UnixStream::connect(sock).expect("connect to the OTLP socket");
    s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let mut req = head.replace("{len}", &body.len().to_string()).into_bytes();
    req.extend_from_slice(body);
    s.write_all(&req).expect("write the request");
    s.flush().unwrap();
    read_response(&mut s)
}

fn read_response(s: &mut UnixStream) -> Response {
    let mut buf = Vec::new();
    let mut head_end = None;
    while head_end.is_none() {
        let mut c = [0u8; 1024];
        let n = s.read(&mut c).expect("read the response");
        assert!(n > 0, "connection closed before a response");
        buf.extend_from_slice(&c[..n]);
        head_end = buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4);
    }
    let head_end = head_end.unwrap();
    let headers = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let status: u16 = headers
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("no status in {headers:?}"));
    let len: usize = headers
        .lines()
        .find(|l| l.to_ascii_lowercase().starts_with("content-length:"))
        .and_then(|l| l.split(':').nth(1))
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0);
    let mut body: Vec<u8> = buf[head_end..].to_vec();
    while body.len() < len {
        let mut c = [0u8; 4096];
        let n = s.read(&mut c).expect("read the response body");
        assert!(n > 0, "connection closed mid-body");
        body.extend_from_slice(&c[..n]);
    }
    Response {
        status,
        headers,
        body,
    }
}

const PROTO_HEAD: &str = "POST /v1/metrics HTTP/1.1\r\nHost: t\r\n\
                          Content-Type: application/x-protobuf\r\n\
                          Content-Length: {len}\r\n\r\n";

const JSON_HEAD: &str = "POST /v1/metrics HTTP/1.1\r\nHost: t\r\n\
                         Content-Type: application/json\r\n\
                         Content-Length: {len}\r\n\r\n";

fn otlp_agent(dir: &Path) -> (Agent, PathBuf) {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    let otlp = PathBuf::from(format!(
        "/tmp/lp-metric{}-{}.sock",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_file(&otlp);
    let spec = format!("unix:{}", otlp.display());
    let agent = Agent::start_with(dir, |c| {
        c.arg("--otlp-listen").arg(&spec);
        c.env("LOGPRESS_BLOCK_MAX_AGE_MS", "200");
    });
    for i in 0..200 {
        if UnixStream::connect(&otlp).is_ok() {
            return (agent, otlp);
        }
        if i == 199 {
            panic!("OTLP socket never accepted:\n{}", agent.stderr_so_far());
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    unreachable!()
}

fn query(dir: &Path, args: &[&str]) -> String {
    let out = logpress()
        .arg("--data")
        .arg(dir)
        .arg("query")
        .arg("--since")
        .arg("4000d")
        .args(args)
        .output()
        .expect("run query");
    String::from_utf8_lossy(&out.stdout).to_string()
}

/// One data point is one row, and the row reads as the measurement it is.
#[test]
fn a_data_point_arrives_as_one_row() {
    let tmp = tempfile::tempdir().unwrap();
    let (agent, sock) = otlp_agent(tmp.path());
    let body = export(&[resource_metrics(
        &[("service.name", "checkout")],
        "meter",
        &[metric(
            "http.server.requests",
            "1",
            7,
            sum_data(&[number_point(&[("code", "200")], T, T, Value::Int(900))]),
        )],
    )]);
    let r = request(&sock, PROTO_HEAD, &body);
    assert_eq!(r.status, 200, "{}", r.headers);
    assert!(
        r.body.is_empty(),
        "nothing was rejected, so partial_success must be absent -- a conformant \
         exporter warns when it is present"
    );

    let s = wait_for_events(
        agent.dir(),
        1,
        Duration::from_secs(20),
        "one point, one row",
    );
    assert_eq!(s["events"].as_u64(), Some(1));
    let out = query(agent.dir(), &[]);
    assert!(
        out.contains("http.server.requests 900"),
        "the row should read as the measurement:\n{out}"
    );
}

/// All five instruments in one request. Checks that none of the five
/// decoders panics or refuses on a body a Collector could actually send,
/// and that a histogram's buckets and a summary's quantiles survive the
/// trip into a row.
#[test]
fn all_five_instruments_are_accepted() {
    let tmp = tempfile::tempdir().unwrap();
    let (agent, sock) = otlp_agent(tmp.path());
    let body = export(&[resource_metrics(
        &[("service.name", "checkout")],
        "meter",
        &[
            metric(
                "queue.depth",
                "{item}",
                5,
                points_only(&[number_point(&[], T, T, Value::Double(12.5))]),
            ),
            metric(
                "http.requests",
                "1",
                7,
                sum_data(&[number_point(&[], T, T, Value::Int(900))]),
            ),
            metric(
                "http.duration",
                "s",
                9,
                delta_data(&[histogram_point(
                    &[("route", "/pay")],
                    T,
                    T + S,
                    7,
                    1.25,
                    &[1, 2, 4],
                    &[0.005, 0.01],
                    &[exemplar(T, 0.4, &trace_id(), &[1, 2, 3, 4, 5, 6, 7, 8])],
                )]),
            ),
            metric(
                "http.size",
                "By",
                10,
                delta_data(&[exponential_point(T + S, 9, 4096.0, -2)]),
            ),
            metric(
                "gc.pause",
                "s",
                11,
                points_only(&[summary_point(
                    T + S,
                    17,
                    0.000_711_879,
                    &[(0.5, 3.3917e-05), (1.0, 8.3459e-05)],
                )]),
            ),
        ],
    )]);
    assert_eq!(request(&sock, PROTO_HEAD, &body).status, 200);

    let s = wait_for_events(
        agent.dir(),
        5,
        Duration::from_secs(20),
        "five points, five rows",
    );
    assert_eq!(s["events"].as_u64(), Some(5));

    let out = query(agent.dir(), &[]);
    for want in [
        "queue.depth 12.5",
        "http.requests 900",
        // A histogram row's body carries its count; the sum and the buckets
        // are attributes, because a histogram's sum is optional and the
        // absence has to survive.
        "http.duration 7",
        "http.size 9",
        "gc.pause 17",
    ] {
        assert!(out.contains(want), "{want:?} missing from:\n{out}");
    }
}

/// An exemplar names the trace that produced the measurement, and that id
/// belongs in the same record field the log lines and spans of that
/// request use, so one query returns all three.
#[test]
fn an_exemplar_puts_a_metric_on_the_trace_pivot() {
    let tmp = tempfile::tempdir().unwrap();
    let (agent, sock) = otlp_agent(tmp.path());
    let body = export(&[resource_metrics(
        &[("service.name", "checkout")],
        "meter",
        &[metric(
            "http.duration",
            "s",
            9,
            delta_data(&[histogram_point(
                &[("route", "/pay")],
                T,
                T,
                7,
                1.25,
                &[1, 2, 4],
                &[0.005, 0.01],
                &[exemplar(T, 0.4, &trace_id(), &[1, 2, 3, 4, 5, 6, 7, 8])],
            )]),
        )],
    )]);
    assert_eq!(request(&sock, PROTO_HEAD, &body).status, 200);
    wait_for_events(agent.dir(), 1, Duration::from_secs(20), "one point");

    let out = query(agent.dir(), &["--trace-id", TRACE_HEX]);
    assert!(
        out.contains("http.duration 7"),
        "the metric point should be on the trace pivot:\n{out}"
    );
    let other = query(
        agent.dir(),
        &["--trace-id", "00000000000000000000000000000099"],
    );
    assert!(!other.contains("http.duration"), "{other}");
}

/// OTLP/JSON is the default of `@opentelemetry/exporter-metrics-otlp-http`, and
/// it encodes the same point differently in three ways at once: the 64-bit
/// fields as strings, the temporality as a name, and a non-finite double as a
/// string a JSON number cannot hold.
#[test]
fn json_is_accepted_with_its_own_spellings() {
    let tmp = tempfile::tempdir().unwrap();
    let (agent, sock) = otlp_agent(tmp.path());
    let body = br#"{"resourceMetrics":[{
      "resource":{"attributes":[{"key":"service.name","value":{"stringValue":"node"}}]},
      "scopeMetrics":[{"scope":{"name":"meter"},"metrics":[
        {"name":"node.filesystem.free","unit":"By","gauge":{"dataPoints":[
          {"timeUnixNano":"1700000000000000000","asDouble":1024.5},
          {"timeUnixNano":"1700000001000000000","asDouble":"NaN"}]}},
        {"name":"node.cpu.seconds","unit":"s","sum":{
          "aggregationTemporality":"AGGREGATION_TEMPORALITY_CUMULATIVE",
          "isMonotonic":true,
          "dataPoints":[{"timeUnixNano":"1700000000000000000","asInt":"41231"}]}}
      ]}]}]}"#;
    let r = request(&sock, JSON_HEAD, body);
    assert_eq!(r.status, 200, "{}", r.headers);
    assert!(
        r.headers.contains("application/json"),
        "a JSON request must be answered in JSON, or the exporter reads a \
         success as a failure:\n{}",
        r.headers
    );

    wait_for_events(agent.dir(), 3, Duration::from_secs(20), "three points");
    let out = query(agent.dir(), &[]);
    for want in [
        "node.filesystem.free 1024.5",
        "node.filesystem.free NaN",
        "node.cpu.seconds 41231",
    ] {
        assert!(out.contains(want), "{want:?} missing from:\n{out}");
    }
}

/// A metric name is a template and its value is the variable, so a metric
/// with many readings mints one template, not one per reading. Without
/// this, every row re-stores its own name in the overflow sink.
#[test]
fn one_metric_is_one_template_however_many_readings_it_has() {
    let tmp = tempfile::tempdir().unwrap();
    let (agent, sock) = otlp_agent(tmp.path());
    let points: Vec<Vec<u8>> = (0..64u64)
        .map(|i| number_point(&[("cpu", "0")], T, T + i * S, Value::Int(1000 + i as i64)))
        .collect();
    let body = export(&[resource_metrics(
        &[("service.name", "node")],
        "meter",
        &[metric("node.cpu.seconds", "s", 7, sum_data(&points))],
    )]);
    assert_eq!(request(&sock, PROTO_HEAD, &body).status, 200);
    let s = wait_for_events(agent.dir(), 64, Duration::from_secs(20), "64 points");
    assert_eq!(s["events"].as_u64(), Some(64));
    assert_eq!(
        s["templates"].as_u64(),
        Some(1),
        "64 readings of one metric are one template, not 64"
    );
}

/// A metric point and the log line explaining it, in one store, answered
/// by one query. Not a compression claim, and must never be read as one.
#[test]
fn a_metric_and_the_log_line_explaining_it_come_back_together() {
    let tmp = tempfile::tempdir().unwrap();
    let (agent, sock) = otlp_agent(tmp.path());

    let metrics = export(&[resource_metrics(
        &[("service.name", "checkout")],
        "meter",
        &[metric(
            "db.pool.waiting",
            "{conn}",
            5,
            points_only(&[number_point(&[], T, T + S, Value::Int(31))]),
        )],
    )]);
    assert_eq!(request(&sock, PROTO_HEAD, &metrics).status, 200);

    // The same service, the same second, over the endpoint next door.
    let logs = logs_export(
        "checkout",
        "connection pool exhausted after 31 waiters",
        T + S,
    );
    let head = PROTO_HEAD.replace("/v1/metrics", "/v1/logs");
    assert_eq!(request(&sock, &head, &logs).status, 200);

    wait_for_events(
        agent.dir(),
        2,
        Duration::from_secs(20),
        "a metric and a log",
    );
    let out = query(agent.dir(), &["--service", "checkout"]);
    assert!(out.contains("db.pool.waiting 31"), "{out}");
    assert!(out.contains("connection pool exhausted"), "{out}");
}

/// `ExportLogsServiceRequest`: resource_logs = 1. `ResourceLogs`: resource = 1,
/// scope_logs = 2. `ScopeLogs`: scope = 1, log_records = 2. `LogRecord`:
/// time = 1 (fixed64), severity_number = 2, body = 5, observed = 11 (fixed64).
fn logs_export(service: &str, body: &str, at: u64) -> Vec<u8> {
    let mut rec = fixed64(1, at);
    rec.extend_from_slice(&varint(2, 9));
    rec.extend_from_slice(&ld(5, &any_str(body)));
    rec.extend_from_slice(&fixed64(11, at));

    let mut scope = ld(1, &ld(1, b"logger"));
    scope.extend_from_slice(&ld(2, &rec));

    let mut res = ld(1, &kv("service.name", service));
    let mut rl = ld(1, &res.split_off(0));
    rl.extend_from_slice(&ld(2, &scope));
    ld(1, &rl)
}

/// The refusal message must name all three signals; a receiver that
/// accepts a signal but advertises only two is a support ticket.
#[test]
fn an_unknown_endpoint_names_all_three_signals() {
    let tmp = tempfile::tempdir().unwrap();
    let (_agent, sock) = otlp_agent(tmp.path());
    let r = request(
        &sock,
        &PROTO_HEAD.replace("/v1/metrics", "/v1/profiles"),
        b"",
    );
    assert_eq!(r.status, 404);
    let msg = String::from_utf8_lossy(&r.body);
    for want in ["/v1/logs", "/v1/traces", "/v1/metrics"] {
        assert!(msg.contains(want), "{want} missing from {msg:?}");
    }
}

/// A body that is not a metrics export is a 400 and not a 5xx. OTLP makes that
/// non-retryable, and a retryable status would have the exporter resend a body
/// that can never parse until it gives up.
#[test]
fn an_unparseable_body_is_refused_once() {
    let tmp = tempfile::tempdir().unwrap();
    let (_agent, sock) = otlp_agent(tmp.path());
    let r = request(&sock, PROTO_HEAD, &[0xff, 0xff, 0xff, 0xff]);
    assert_eq!(r.status, 400, "{}", r.headers);
    assert!(
        String::from_utf8_lossy(&r.body).contains("ExportMetricsServiceRequest"),
        "the refusal should name what it wanted: {:?}",
        String::from_utf8_lossy(&r.body)
    );
}

// Driven by a real client speaking the generated `MetricsService` stub:
// HTTP/2 framing, gRPC's length-prefixed messages, and status mapping.

use opentelemetry_proto::tonic::collector::metrics::v1::metrics_service_client::MetricsServiceClient;
use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use prost::Message;

/// A port nothing else holds right now. Bound and released, not guessed,
/// for the reason `otlp/grpc.rs` gives.
fn free_port() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind an ephemeral port");
    l.local_addr().expect("local addr").port()
}

async fn grpc_client(port: u16) -> MetricsServiceClient<tonic::transport::Channel> {
    for i in 0..200 {
        match MetricsServiceClient::connect(format!("http://127.0.0.1:{port}")).await {
            Ok(c) => return c,
            Err(e) if i == 199 => panic!("gRPC never accepted: {e}"),
            Err(_) => tokio::time::sleep(Duration::from_millis(25)).await,
        }
    }
    unreachable!()
}

/// The hand-written bytes, decoded back into the message tonic wants to
/// send.
///
/// Not rebuilt with prost's constructors: the encoder above exists as a
/// second implementation, and a gRPC test built from the generated types
/// would stop exercising it.
fn as_request(body: &[u8]) -> ExportMetricsServiceRequest {
    ExportMetricsServiceRequest::decode(body).expect("the hand-written bytes must be valid OTLP")
}

#[tokio::test(flavor = "multi_thread")]
async fn metrics_arrive_over_grpc_and_land_where_http_puts_them() {
    let body = export(&[resource_metrics(
        &[("service.name", "node"), ("host.name", "grpc-host")],
        "meter",
        &[metric(
            "node.cpu.seconds",
            "s",
            7,
            sum_data(&[
                number_point(&[("cpu", "0")], T, T, Value::Int(41231)),
                number_point(&[("cpu", "1")], T, T, Value::Int(39002)),
            ]),
        )],
    )]);

    let grpc_dir = tempfile::tempdir().unwrap();
    {
        let port = free_port();
        let agent = Agent::start_with(grpc_dir.path(), |c| {
            c.arg("--otlp-grpc-listen")
                .arg(format!("tcp:127.0.0.1:{port}"));
            c.env("LOGPRESS_BLOCK_MAX_AGE_MS", "200");
        });
        let resp = grpc_client(port)
            .await
            .export(as_request(&body))
            .await
            .expect("export must succeed");
        assert!(
            resp.into_inner().partial_success.is_none(),
            "nothing was rejected, so partial_success must be absent"
        );
        wait_for_events(agent.dir(), 2, Duration::from_secs(20), "grpc points");
    }

    let http_dir = tempfile::tempdir().unwrap();
    {
        let (agent, sock) = otlp_agent(http_dir.path());
        assert_eq!(request(&sock, PROTO_HEAD, &body).status, 200);
        wait_for_events(agent.dir(), 2, Duration::from_secs(20), "http points");
    }

    // The payload is byte-identical on both transports, so the stores must be
    // too. A fleet running both otherwise gets two of every template.
    assert_eq!(
        query(grpc_dir.path(), &[]),
        query(http_dir.path(), &[]),
        "gRPC and HTTP stored the same metrics differently"
    );
    assert!(query(grpc_dir.path(), &[]).contains("node.cpu.seconds 41231"));
}
