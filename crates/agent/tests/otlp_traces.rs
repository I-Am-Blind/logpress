//! OTLP traces over HTTP and gRPC, end to end through the shipped binary.
//!
//! The protobuf encoder here is hand-written, like `otlp.rs`'s: a second,
//! independent implementation of the OTLP trace wire format, laid out from
//! the .proto field numbers, not a check that prost agrees with itself.
//!
//! The tests are about a span arriving as one ordinary event and staying
//! queryable as one: same `--trace-id` pivot, same template mining, same
//! write-ahead log.

mod common;

use common::{logpress, stats, wait_for_events, Agent};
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

fn fixed32(field: u32, v: u32) -> Vec<u8> {
    let mut o = tag(field, 5);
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

/// `Status { message = 2, code = 3 }`
fn status(message: &str, code: u64) -> Vec<u8> {
    let mut o = ld(2, message.as_bytes());
    o.extend_from_slice(&varint(3, code));
    o
}

/// `Span.Event { time_unix_nano = 1 (fixed64), name = 2, attributes = 3 }`
fn span_event(name: &str, ts: u64, attrs: &[Vec<u8>]) -> Vec<u8> {
    let mut o = fixed64(1, ts);
    o.extend_from_slice(&ld(2, name.as_bytes()));
    for a in attrs {
        o.extend_from_slice(&ld(3, a));
    }
    o
}

/// `Span.Link { trace_id = 1, span_id = 2, trace_state = 3, attributes = 4,
/// dropped = 5, flags = 6 (fixed32) }`
fn span_link(trace: &[u8], span: &[u8]) -> Vec<u8> {
    let mut o = ld(1, trace);
    o.extend_from_slice(&ld(2, span));
    o
}

/// The fields of one span, as the .proto numbers them.
#[derive(Default)]
struct Span {
    trace: Vec<u8>,
    id: Vec<u8>,
    parent: Vec<u8>,
    trace_state: String,
    name: String,
    kind: u64,
    start: u64,
    end: u64,
    attrs: Vec<Vec<u8>>,
    events: Vec<Vec<u8>>,
    links: Vec<Vec<u8>>,
    status: Option<Vec<u8>>,
    flags: u32,
}

/// `Span`: trace_id = 1, span_id = 2, trace_state = 3, parent_span_id = 4,
/// name = 5, kind = 6, start = 7 (fixed64), end = 8 (fixed64),
/// attributes = 9, events = 11, links = 13, status = 15, flags = 16 (fixed32).
fn span(s: &Span) -> Vec<u8> {
    let mut o = ld(1, &s.trace);
    o.extend_from_slice(&ld(2, &s.id));
    if !s.trace_state.is_empty() {
        o.extend_from_slice(&ld(3, s.trace_state.as_bytes()));
    }
    if !s.parent.is_empty() {
        o.extend_from_slice(&ld(4, &s.parent));
    }
    o.extend_from_slice(&ld(5, s.name.as_bytes()));
    if s.kind != 0 {
        o.extend_from_slice(&varint(6, s.kind));
    }
    o.extend_from_slice(&fixed64(7, s.start));
    o.extend_from_slice(&fixed64(8, s.end));
    for a in &s.attrs {
        o.extend_from_slice(&ld(9, a));
    }
    for e in &s.events {
        o.extend_from_slice(&ld(11, e));
    }
    for l in &s.links {
        o.extend_from_slice(&ld(13, l));
    }
    if let Some(st) = &s.status {
        o.extend_from_slice(&ld(15, st));
    }
    if s.flags != 0 {
        o.extend_from_slice(&fixed32(16, s.flags));
    }
    o
}

/// `ScopeSpans`: scope = 1, spans = 2. `InstrumentationScope`: name = 1.
fn scope_spans(scope: &str, spans: &[Vec<u8>]) -> Vec<u8> {
    let mut o = ld(1, &ld(1, scope.as_bytes()));
    for s in spans {
        o.extend_from_slice(&ld(2, s));
    }
    o
}

/// `ResourceSpans`: resource = 1, scope_spans = 2. `Resource`: attributes = 1.
fn resource_spans(attrs: &[(&str, &str)], scope: &str, spans: &[Vec<u8>]) -> Vec<u8> {
    let mut res = Vec::new();
    for (k, v) in attrs {
        res.extend_from_slice(&ld(1, &kv(k, any_str(v))));
    }
    let mut o = ld(1, &res);
    o.extend_from_slice(&ld(2, &scope_spans(scope, spans)));
    o
}

/// `ExportTraceServiceRequest`: resource_spans = 1.
fn export(rss: &[Vec<u8>]) -> Vec<u8> {
    let mut o = Vec::new();
    for r in rss {
        o.extend_from_slice(&ld(1, r));
    }
    o
}

const T: u64 = 1_700_000_000_000_000_000;
const MS: u64 = 1_000_000;
const TRACE_HEX: &str = "5b8efff798038103d269b633813fc60c";

fn trace_id() -> Vec<u8> {
    (0..16)
        .map(|i| u8::from_str_radix(&TRACE_HEX[i * 2..i * 2 + 2], 16).unwrap())
        .collect()
}

fn span_id(n: u8) -> Vec<u8> {
    vec![n, 0, 0, 0, 0, 0, 0, n]
}

fn simple(name: &str, id: u8, parent: Option<u8>, start: u64, end: u64) -> Vec<u8> {
    span(&Span {
        trace: trace_id(),
        id: span_id(id),
        parent: parent.map(span_id).unwrap_or_default(),
        name: name.into(),
        start,
        end,
        ..Default::default()
    })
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

const PROTO_HEAD: &str = "POST /v1/traces HTTP/1.1\r\nHost: t\r\n\
                          Content-Type: application/x-protobuf\r\n\
                          Content-Length: {len}\r\n\r\n";

const JSON_HEAD: &str = "POST /v1/traces HTTP/1.1\r\nHost: t\r\n\
                         Content-Type: application/json\r\n\
                         Content-Length: {len}\r\n\r\n";

fn otlp_agent(dir: &Path, block_max_age_ms: &str) -> (Agent, PathBuf) {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    let otlp = PathBuf::from(format!(
        "/tmp/lp-trace{}-{}.sock",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_file(&otlp);
    let spec = format!("unix:{}", otlp.display());
    let agent = Agent::start_with(dir, |c| {
        c.arg("--otlp-listen").arg(&spec);
        c.env("LOGPRESS_BLOCK_MAX_AGE_MS", block_max_age_ms);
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

#[test]
fn a_span_arrives_as_one_row() {
    let tmp = tempfile::tempdir().unwrap();
    let (agent, sock) = otlp_agent(tmp.path(), "200");
    let body = export(&[resource_spans(
        &[("service.name", "checkout")],
        "tracer",
        &[simple("charge card", 1, None, T, T + 5 * MS)],
    )]);
    let r = request(&sock, PROTO_HEAD, &body);
    assert_eq!(r.status, 200, "{}", r.headers);
    assert!(
        r.body.is_empty(),
        "nothing was rejected, so partial_success must be absent -- a conformant \
         exporter warns when it is present"
    );

    let s = wait_for_events(agent.dir(), 1, Duration::from_secs(20), "one span, one row");
    assert_eq!(s["events"].as_u64(), Some(1), "a span is one row, not two");
    assert!(query(agent.dir(), &[]).contains("charge card"));
}

/// The pivot the store is built around, asked of a span. Both ends of it carry
/// the trace id in the record field, so the same bloom filter and the same flag
/// that find a log line find a span.
#[test]
fn the_trace_id_pivot_finds_a_whole_trace() {
    let tmp = tempfile::tempdir().unwrap();
    let (agent, sock) = otlp_agent(tmp.path(), "200");
    let body = export(&[resource_spans(
        &[("service.name", "api")],
        "tracer",
        &[
            simple("root", 1, None, T, T + 40 * MS),
            simple("a", 2, Some(1), T + MS, T + 30 * MS),
            simple("b", 3, Some(1), T + 2 * MS, T + 35 * MS),
        ],
    )]);
    assert_eq!(request(&sock, PROTO_HEAD, &body).status, 200);
    let s = wait_for_events(
        agent.dir(),
        3,
        Duration::from_secs(20),
        "three spans, three rows",
    );
    assert_eq!(s["events"].as_u64(), Some(3));

    let out = query(agent.dir(), &["--trace-id", TRACE_HEX]);
    for want in ["root", "a", "b"] {
        assert!(
            out.contains(want),
            "{want:?} missing from the trace pivot:\n{out}"
        );
    }
    // A trace id nothing carries returns nothing, which is what makes the
    // assertion above mean something.
    let other = query(
        agent.dir(),
        &["--trace-id", "00000000000000000000000000000099"],
    );
    assert!(!other.contains("root"), "{other}");
}

/// A span name is a body like any other, so the miner masks and templates
/// it: eight different order ids collapse instead of minting eight
/// templates.
///
/// Drain refuses to template a line under `mining.min_stable_tokens` tokens
/// (three by default), so a short span name like `checkout` lands in the
/// overflow sink and is stored as text, exactly like a short log line.
#[test]
fn span_names_are_mined_as_templates_like_any_other_body() {
    let tmp = tempfile::tempdir().unwrap();
    let (agent, sock) = otlp_agent(tmp.path(), "200");
    let spans: Vec<Vec<u8>> = (0..8u8)
        .map(|i| {
            let at = T + u64::from(i) * MS;
            simple(
                &format!("POST /orders/{} for customer", 4700 + u32::from(i)),
                i + 1,
                None,
                at,
                at + MS,
            )
        })
        .collect();
    let body = export(&[resource_spans(&[("service.name", "api")], "tracer", &spans)]);
    assert_eq!(request(&sock, PROTO_HEAD, &body).status, 200);
    wait_for_events(agent.dir(), 8, Duration::from_secs(20), "eight spans");

    let out = query(
        agent.dir(),
        &["--group-by", "template", "--json", "--limit", "0"],
    );
    let summary: serde_json::Value = out
        .lines()
        .find(|l| l.contains("_summary"))
        .map(|l| serde_json::from_str(l).expect("summary is json"))
        .unwrap_or_else(|| panic!("no summary line in:\n{out}"));
    let groups = summary["_summary"]["groups"].as_array().expect("groups");
    let keys: Vec<&str> = groups.iter().filter_map(|g| g["key"].as_str()).collect();
    let count = |k: &str| -> u64 {
        groups
            .iter()
            .filter(|g| g["key"].as_str() == Some(k))
            .filter_map(|g| g["n"].as_u64())
            .sum()
    };

    let mined: Vec<&&str> = keys.iter().filter(|k| **k != "(not templated)").collect();
    assert_eq!(
        mined.len(),
        1,
        "eight order ids must not mint eight templates: {keys:?}"
    );
    assert!(
        mined[0].starts_with("POST /orders/") && mined[0].ends_with("for customer"),
        "the order id must be masked out, not part of the template: {keys:?}"
    );
    // `mining.min_matches` is 2, so a shape must recur before it earns a
    // template; the first line is stored raw, everything after is
    // templated.
    assert!(count("(not templated)") <= 1, "{keys:?}");
    assert!(count(mined[0]) >= 7, "{keys:?}");

    // And the bodies still render in full.
    let rendered = query(agent.dir(), &["--trace-id", TRACE_HEX]);
    assert!(
        rendered.contains("POST /orders/4700 for customer"),
        "{rendered}"
    );
    assert!(
        rendered.contains("POST /orders/4707 for customer"),
        "{rendered}"
    );
}

/// Span events and span links are point events beside the span they belong to,
/// not fields folded into it. Some receivers drop span events on ingest; this
/// is the test that would fail if this one did.
#[test]
fn span_events_and_links_are_stored_and_queryable() {
    let tmp = tempfile::tempdir().unwrap();
    let (agent, sock) = otlp_agent(tmp.path(), "200");
    let s = span(&Span {
        trace: trace_id(),
        id: span_id(1),
        name: "upload".into(),
        kind: 3,
        start: T,
        end: T + 10 * MS,
        attrs: vec![kv("http.route", any_str("/upload"))],
        events: vec![span_event(
            "exception",
            T + 4 * MS,
            &[kv("exception.type", any_str("IOError"))],
        )],
        links: vec![span_link(&trace_id(), &span_id(9))],
        status: Some(status("disk full", 2)),
        trace_state: "vendor=abc".into(),
        flags: 1,
        ..Default::default()
    });
    let body = export(&[resource_spans(&[("service.name", "files")], "tracer", &[s])]);
    assert_eq!(request(&sock, PROTO_HEAD, &body).status, 200);
    wait_for_events(
        agent.dir(),
        3,
        Duration::from_secs(20),
        "the span, its link, its event",
    );

    let out = query(agent.dir(), &["--trace-id", TRACE_HEX]);
    for want in ["upload", "upload:link", "exception"] {
        assert!(out.contains(want), "{want:?} missing:\n{out}");
    }
    // The span took the status, so a failed span answers --min-severity.
    let errors = query(agent.dir(), &["--min-severity", "17"]);
    assert!(
        errors.contains("upload"),
        "a failed span must be findable by severity:\n{errors}"
    );
    assert!(!errors.contains("exception"), "{errors}");
}

/// A trace message adds a rule the logs one doesn't have: `kind` and
/// `status.code` are enums, which proto3's JSON mapping lets a producer
/// write as names (as the OTel JavaScript SDK's HTTP exporter does).
#[test]
fn a_json_trace_export_is_ingested_including_enums_written_as_names() {
    let tmp = tempfile::tempdir().unwrap();
    let (agent, sock) = otlp_agent(tmp.path(), "200");
    let body = br#"{"resourceSpans":[{"resource":{"attributes":[
        {"key":"service.name","value":{"stringValue":"web"}}]},
        "scopeSpans":[{"scope":{"name":"tracer"},"spans":[
          {"traceId":"5b8efff798038103d269b633813fc60c","spanId":"0100000000000001",
           "name":"render page","kind":"SPAN_KIND_SERVER",
           "startTimeUnixNano":"1700000000000000000",
           "endTimeUnixNano":"1700000000012000000",
           "status":{"code":"STATUS_CODE_ERROR","message":"template missing"}}]}]}]}"#;
    let r = request(&sock, JSON_HEAD, body);
    assert_eq!(r.status, 200, "{}", r.headers);
    assert_eq!(
        r.body, b"{}",
        "an exporter that sent JSON parses the reply as JSON, so it must be JSON"
    );

    wait_for_events(agent.dir(), 1, Duration::from_secs(20), "json span");
    let out = query(agent.dir(), &["--trace-id", TRACE_HEX]);
    assert!(out.contains("render page"), "{out}");
    assert!(query(agent.dir(), &["--min-severity", "17"]).contains("render page"));
}

/// A trace export is converted to events before it is logged, so this
/// proves the conversion survives a replay. Without it, the failure is
/// silent: the agent restarts happily with the spans gone.
#[test]
fn a_200_survives_a_kill_because_it_meant_fsynced() {
    let tmp = tempfile::tempdir().unwrap();
    let body = export(&[resource_spans(
        &[("service.name", "shop")],
        "tracer",
        &[
            simple("place order", 1, None, T, T + 9 * MS),
            simple("charge card", 2, Some(1), T + MS, T + 4 * MS),
        ],
    )]);
    {
        let (mut agent, sock) = otlp_agent(tmp.path(), "3600000");
        assert_eq!(request(&sock, PROTO_HEAD, &body).status, 200);
        assert_eq!(
            stats(tmp.path())["blocks"].as_u64(),
            Some(0),
            "the block sealed, so this would pass without replaying anything"
        );
        agent.kill();
    }

    let (agent, _sock) = otlp_agent(tmp.path(), "200");
    wait_for_events(agent.dir(), 2, Duration::from_secs(20), "replayed spans");
    let out = query(agent.dir(), &["--trace-id", TRACE_HEX]);
    for want in ["place order", "charge card"] {
        assert!(
            out.contains(want),
            "{want:?} did not survive the crash:\n{out}"
        );
    }
}

#[test]
fn a_malformed_trace_body_is_a_400() {
    let tmp = tempfile::tempdir().unwrap();
    let (_agent, sock) = otlp_agent(tmp.path(), "200");
    let r = request(&sock, PROTO_HEAD, b"\xff\xff\xff\xffnot protobuf at all");
    assert_eq!(r.status, 400, "{}", r.headers);
    let msg = String::from_utf8_lossy(&r.body);
    assert!(
        msg.contains("ExportTraceServiceRequest"),
        "the error must name the message: {msg}"
    );
}

/// A port nothing else holds right now. Bound and released, not guessed,
/// for the reason `otlp/grpc.rs` gives.
fn free_port() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind an ephemeral port");
    l.local_addr().expect("local addr").port()
}

/// The Collector's default receiver protocol carries traces too, so
/// `TraceService` is registered on the same endpoint as `LogsService`.
#[tokio::test(flavor = "multi_thread")]
async fn spans_arrive_over_grpc_as_well() {
    use opentelemetry_proto::tonic::collector::trace::v1::trace_service_client::TraceServiceClient;
    use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
    use opentelemetry_proto::tonic::common::v1::{any_value, AnyValue, KeyValue};
    use opentelemetry_proto::tonic::resource::v1::Resource;
    use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, ScopeSpans, Span as ProtoSpan};

    let tmp = tempfile::tempdir().unwrap();
    let port = free_port();
    let agent = Agent::start_with(tmp.path(), |c| {
        c.arg("--otlp-grpc-listen")
            .arg(format!("tcp:127.0.0.1:{port}"));
        c.env("LOGPRESS_BLOCK_MAX_AGE_MS", "200");
    });

    let mut client = {
        let mut client = None;
        for i in 0..200 {
            match TraceServiceClient::connect(format!("http://127.0.0.1:{port}")).await {
                Ok(c) => {
                    client = Some(c);
                    break;
                }
                Err(e) if i == 199 => panic!("gRPC never accepted: {e}"),
                Err(_) => tokio::time::sleep(Duration::from_millis(25)).await,
            }
        }
        client.expect("a gRPC client")
    };

    let req = ExportTraceServiceRequest {
        resource_spans: vec![ResourceSpans {
            resource: Some(Resource {
                attributes: vec![KeyValue {
                    key: "service.name".into(),
                    value: Some(AnyValue {
                        value: Some(any_value::Value::StringValue("grpc-api".into())),
                    }),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            scope_spans: vec![ScopeSpans {
                spans: vec![ProtoSpan {
                    trace_id: trace_id(),
                    span_id: span_id(1),
                    name: "grpc span".into(),
                    start_time_unix_nano: T,
                    end_time_unix_nano: T + 3 * MS,
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }],
    };
    let resp = client.export(req).await.expect("export must succeed");
    assert!(
        resp.into_inner().partial_success.is_none(),
        "nothing was rejected, so partial_success must be absent"
    );

    wait_for_events(agent.dir(), 1, Duration::from_secs(20), "grpc span");
    assert!(query(agent.dir(), &["--trace-id", TRACE_HEX]).contains("grpc span"));
}
