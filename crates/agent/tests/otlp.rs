//! OTLP/HTTP ingest, end to end through the shipped binary.
//!
//! The protobuf encoder here is hand-written, like `e2e.rs`'s for
//! `docs/WIRE.md`: testing a decoder against the encoder it was generated
//! from proves only that prost agrees with itself. These bytes are laid out
//! from the .proto field numbers by hand, an independent statement of what
//! the Collector will send.
//!
//! Everything runs over a Unix socket, not TCP: `Endpoint::parse` takes
//! `unix:`, HTTP doesn't care what it's carried on, and a test suite that
//! picks port numbers eventually picks one that's taken.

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

/// `LogRecord`: time = 1 (fixed64), severity_number = 2, body = 5,
/// attributes = 6, observed_time = 11.
fn log_record(body: &str, ts: u64, sev: u64, attrs: Vec<Vec<u8>>) -> Vec<u8> {
    let mut o = fixed64(1, ts);
    o.extend_from_slice(&fixed64(11, ts));
    o.extend_from_slice(&varint(2, sev));
    o.extend_from_slice(&ld(5, &any_str(body)));
    for a in attrs {
        o.extend_from_slice(&ld(6, &a));
    }
    o
}

/// `ScopeLogs`: scope = 1, log_records = 2.
fn scope_logs(scope: &str, records: &[Vec<u8>]) -> Vec<u8> {
    let mut o = ld(1, &ld(1, scope.as_bytes()));
    for r in records {
        o.extend_from_slice(&ld(2, r));
    }
    o
}

/// `ResourceLogs`: resource = 1, scope_logs = 2.
/// `Resource`: attributes = 1.
fn resource_logs(attrs: &[(&str, &str)], scope: &str, records: &[Vec<u8>]) -> Vec<u8> {
    let mut res = Vec::new();
    for (k, v) in attrs {
        res.extend_from_slice(&ld(1, &kv(k, any_str(v))));
    }
    let mut o = ld(1, &res);
    o.extend_from_slice(&ld(2, &scope_logs(scope, records)));
    o
}

/// `ExportLogsServiceRequest`: resource_logs = 1.
fn export(rls: &[Vec<u8>]) -> Vec<u8> {
    let mut o = Vec::new();
    for r in rls {
        o.extend_from_slice(&ld(1, r));
    }
    o
}

const T: u64 = 1_700_000_000_000_000_000;

fn simple(service: &str, bodies: &[&str]) -> Vec<u8> {
    let recs: Vec<Vec<u8>> = bodies
        .iter()
        .enumerate()
        .map(|(i, b)| log_record(b, T + i as u64 * 1_000_000, 9, vec![]))
        .collect();
    export(&[resource_logs(
        &[("service.name", service)],
        "test.scope",
        &recs,
    )])
}

struct Response {
    status: u16,
    headers: String,
    body: Vec<u8>,
}

fn request(sock: &Path, head: &str, body: &[u8]) -> Response {
    let mut s = UnixStream::connect(sock).expect("connect to the OTLP socket");
    s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    send(&mut s, head, body);
    read_response(&mut s)
}

/// The request bytes, with `{len}` in the head filled in.
///
/// Separate from [`send`] because one test writes to a connection the agent is
/// expected to have already closed, where a write failing is the pass.
fn wire(head: &str, body: &[u8]) -> Vec<u8> {
    let mut req = head.replace("{len}", &body.len().to_string()).into_bytes();
    req.extend_from_slice(body);
    req
}

fn send(s: &mut UnixStream, head: &str, body: &[u8]) {
    s.write_all(&wire(head, body)).expect("write the request");
    s.flush().unwrap();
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

const PROTO_HEAD: &str = "POST /v1/logs HTTP/1.1\r\nHost: t\r\n\
                          Content-Type: application/x-protobuf\r\n\
                          Content-Length: {len}\r\n\r\n";

/// An agent with OTLP/HTTP on its own Unix socket.
///
/// `block_max_age_ms` is a parameter, not a constant: the crash test needs
/// records still in the write-ahead log when the agent dies, and a 200 ms
/// seal would already have put them in SQLite by a different route,
/// passing the test while testing nothing.
fn otlp_agent(dir: &Path, block_max_age_ms: &str) -> (Agent, PathBuf) {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    let otlp = PathBuf::from(format!(
        "/tmp/lp-otlp{}-{}.sock",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_file(&otlp);
    let spec = format!("unix:{}", otlp.display());
    let agent = Agent::start_with(dir, |c| {
        c.arg("--otlp-listen").arg(&spec);
        c.env("LOGPRESS_BLOCK_MAX_AGE_MS", block_max_age_ms);
    });
    // The agent's own probe covers the SDK socket; this one covers the OTLP
    // listener, which binds separately and could be the thing that failed.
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
fn records_arrive_and_render() {
    let tmp = tempfile::tempdir().unwrap();
    let (agent, sock) = otlp_agent(tmp.path(), "200");
    let r = request(
        &sock,
        PROTO_HEAD,
        &simple("checkout", &["user 42 logged in", "disk 91% full"]),
    );
    assert_eq!(r.status, 200, "{}", r.headers);
    assert!(
        r.body.is_empty(),
        "an export with nothing rejected must not carry partial_success; a \
         conformant exporter logs a warning when it is present"
    );

    wait_for_events(agent.dir(), 2, Duration::from_secs(20), "otlp records");
    let out = query(agent.dir(), &[]);
    assert!(out.contains("user 42 logged in"), "{out}");
    assert!(out.contains("disk 91% full"), "{out}");
}

/// The hazard `logpress_otlp::Group` exists for. One request, two services: getting this
/// wrong attaches one service's events to the other's resource and produces a
/// file that reads back without complaint.
#[test]
fn two_resources_in_one_request_do_not_cross_attribute() {
    let tmp = tempfile::tempdir().unwrap();
    let (agent, sock) = otlp_agent(tmp.path(), "200");
    let a = resource_logs(
        &[("service.name", "api"), ("host.name", "node-a")],
        "s",
        &[log_record("from api", T, 9, vec![])],
    );
    let b = resource_logs(
        &[("service.name", "worker"), ("host.name", "node-b")],
        "s",
        &[log_record("from worker", T + 1_000_000, 9, vec![])],
    );
    let r = request(&sock, PROTO_HEAD, &export(&[a, b]));
    assert_eq!(r.status, 200, "{}", r.headers);
    wait_for_events(
        agent.dir(),
        2,
        Duration::from_secs(20),
        "two-resource export",
    );

    let only_a = query(agent.dir(), &["--host", "node-a"]);
    assert!(only_a.contains("from api"), "{only_a}");
    assert!(
        !only_a.contains("from worker"),
        "worker's event was attributed to node-a:\n{only_a}"
    );

    let only_b = query(agent.dir(), &["--host", "node-b"]);
    assert!(only_b.contains("from worker"), "{only_b}");
    assert!(
        !only_b.contains("from api"),
        "api's event was attributed to node-b:\n{only_b}"
    );
}

/// The durability promise, tested the only way it can be: take the machine
/// away immediately after the 200 and see whether the records come back.
///
/// The block is set never to seal on age, so the records exist only in the
/// write-ahead log at the moment of the kill. Without `WAL_OTLP` and its
/// arm in `Writer::recover`, this fails silently: the agent restarts
/// happily with the data gone.
#[test]
fn a_200_survives_a_kill_because_it_meant_fsynced() {
    let tmp = tempfile::tempdir().unwrap();
    let bodies = ["order 7 placed", "order 8 placed", "order 9 placed"];
    {
        let (mut agent, sock) = otlp_agent(tmp.path(), "3600000");
        let r = request(&sock, PROTO_HEAD, &simple("shop", &bodies));
        assert_eq!(r.status, 200, "{}", r.headers);
        // Nothing sealed: the events are in the WAL and nowhere else.
        assert_eq!(
            stats(tmp.path())["blocks"].as_u64(),
            Some(0),
            "the block sealed, so this would pass without replaying anything"
        );
        agent.kill();
    }

    let (agent, _sock) = otlp_agent(tmp.path(), "200");
    wait_for_events(
        agent.dir(),
        3,
        Duration::from_secs(20),
        "replayed otlp records",
    );
    let out = query(agent.dir(), &[]);
    for b in bodies {
        assert!(out.contains(b), "{b:?} did not survive the crash:\n{out}");
    }
}

/// The same promise, for the body format the Node default exporter sends.
///
/// Arriving bytes go into the write-ahead log as they came, and
/// `Writer::recover` reads them back through `logpress_otlp::decode`,
/// which is protobuf. A JSON body replays correctly only because the
/// decoded events are logged, not the raw bytes.
#[test]
fn a_200_survives_a_kill_for_a_json_body_too() {
    let tmp = tempfile::tempdir().unwrap();
    let body = br#"{"resourceLogs":[{"resource":{"attributes":[
        {"key":"service.name","value":{"stringValue":"shop"}}]},
        "scopeLogs":[{"logRecords":[
          {"timeUnixNano":"1760000000000000000","severityNumber":9,
           "body":{"stringValue":"order 7 placed"},
           "traceId":"5b8efff798038103d269b633813fc60c",
           "spanId":"eee19b7ec3c1b174"},
          {"timeUnixNano":"1760000000000000001","severityNumber":9,
           "body":{"stringValue":"order 8 placed"},
           "traceId":"5b8efff798038103d269b633813fc60c",
           "spanId":"eee19b7ec3c1b174"}]}]}]}"#;
    {
        let (mut agent, sock) = otlp_agent(tmp.path(), "3600000");
        let head = "POST /v1/logs HTTP/1.1\r\nHost: t\r\n\
                    Content-Type: application/json\r\nContent-Length: {len}\r\n\r\n";
        let r = request(&sock, head, body);
        assert_eq!(r.status, 200, "{}", r.headers);
        assert_eq!(
            stats(tmp.path())["blocks"].as_u64(),
            Some(0),
            "the block sealed, so this would pass without replaying anything"
        );
        agent.kill();
    }

    let (agent, _sock) = otlp_agent(tmp.path(), "200");
    wait_for_events(
        agent.dir(),
        2,
        Duration::from_secs(20),
        "replayed otlp/json records",
    );
    let out = query(agent.dir(), &[]);
    for b in ["order 7 placed", "order 8 placed"] {
        assert!(out.contains(b), "{b:?} did not survive the crash:\n{out}");
    }
}

#[test]
fn gzip_bodies_are_accepted_because_the_collector_defaults_to_them() {
    use std::io::Write as _;
    let tmp = tempfile::tempdir().unwrap();
    let (agent, sock) = otlp_agent(tmp.path(), "200");
    let raw = simple("gz", &["compressed line"]);
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(&raw).unwrap();
    let body = enc.finish().unwrap();
    let head = "POST /v1/logs HTTP/1.1\r\nHost: t\r\n\
                Content-Type: application/x-protobuf\r\n\
                Content-Encoding: gzip\r\nContent-Length: {len}\r\n\r\n";
    let r = request(&sock, head, &body);
    assert_eq!(r.status, 200, "{}", r.headers);
    wait_for_events(agent.dir(), 1, Duration::from_secs(20), "gzip export");
    assert!(query(agent.dir(), &[]).contains("compressed line"));
}

#[test]
fn chunked_bodies_are_accepted_because_a_proxy_may_reframe_one() {
    let tmp = tempfile::tempdir().unwrap();
    let (agent, sock) = otlp_agent(tmp.path(), "200");
    let raw = simple("chunky", &["chunked line"]);
    // Split across two chunks, so this tests reassembly, not a single
    // chunk that happens to hold everything.
    let (a, b) = raw.split_at(raw.len() / 2);
    let mut body = Vec::new();
    for part in [a, b] {
        body.extend_from_slice(format!("{:x}\r\n", part.len()).as_bytes());
        body.extend_from_slice(part);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(b"0\r\n\r\n");
    let mut s = UnixStream::connect(&sock).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let head = "POST /v1/logs HTTP/1.1\r\nHost: t\r\n\
                Content-Type: application/x-protobuf\r\n\
                Transfer-Encoding: chunked\r\n\r\n";
    s.write_all(head.as_bytes()).unwrap();
    s.write_all(&body).unwrap();
    s.flush().unwrap();
    let r = read_response(&mut s);
    assert_eq!(r.status, 200, "{}", r.headers);
    wait_for_events(agent.dir(), 1, Duration::from_secs(20), "chunked export");
    assert!(query(agent.dir(), &[]).contains("chunked line"));
}

#[test]
fn keep_alive_serves_a_second_request_on_the_same_connection() {
    let tmp = tempfile::tempdir().unwrap();
    let (agent, sock) = otlp_agent(tmp.path(), "200");
    let mut s = UnixStream::connect(&sock).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    for body in [simple("ka", &["first"]), simple("ka", &["second"])] {
        send(&mut s, PROTO_HEAD, &body);
        let r = read_response(&mut s);
        assert_eq!(r.status, 200, "{}", r.headers);
        assert!(r.headers.contains("keep-alive"), "{}", r.headers);
    }
    wait_for_events(
        agent.dir(),
        2,
        Duration::from_secs(20),
        "keep-alive exports",
    );
    let out = query(agent.dir(), &[]);
    assert!(out.contains("first") && out.contains("second"), "{out}");
}

/// A body that can never parse must be non-retryable, or a conformant exporter
/// resends it until it gives up.
#[test]
fn a_malformed_body_is_a_400() {
    let tmp = tempfile::tempdir().unwrap();
    let (_agent, sock) = otlp_agent(tmp.path(), "200");
    let r = request(&sock, PROTO_HEAD, b"\xff\xff\xff\xffnot protobuf at all");
    assert_eq!(r.status, 400, "{}", r.headers);
}

#[test]
fn the_wrong_endpoint_says_which_one_is_right() {
    let tmp = tempfile::tempdir().unwrap();
    let (_agent, sock) = otlp_agent(tmp.path(), "200");

    // Needs an endpoint that genuinely doesn't exist.
    let head = "POST /v1/nope HTTP/1.1\r\nHost: t\r\n\
                Content-Type: application/x-protobuf\r\nContent-Length: {len}\r\n\r\n";
    let r = request(&sock, head, &simple("x", &["y"]));
    assert_eq!(r.status, 404);
    let msg = String::from_utf8_lossy(&r.body);
    assert!(
        msg.contains("/v1/logs"),
        "a bare 404 sends people to their network config: {msg}"
    );

    let head = "GET /v1/logs HTTP/1.1\r\nHost: t\r\nContent-Length: {len}\r\n\r\n";
    let r = request(&sock, head, b"");
    assert_eq!(r.status, 405, "{}", r.headers);
}

/// OTLP/JSON is not an edge case: `@opentelemetry/exporter-logs-otlp-http`,
/// the package every Node guide names, sends JSON by default; `-proto` is
/// the one you have to ask for.
///
/// The body is a byte-for-byte capture of what the real OTel JavaScript
/// SDK 0.221.0 emitted.
#[test]
fn the_real_otel_javascript_sdk_payload_is_ingested() {
    let tmp = tempfile::tempdir().unwrap();
    let (agent, sock) = otlp_agent(tmp.path(), "200");
    let body = include_bytes!("fixtures/otel-js-logs.json");
    let head = "POST /v1/logs HTTP/1.1\r\nHost: t\r\n\
                Content-Type: application/json\r\nContent-Length: {len}\r\n\r\n";
    let r = request(&sock, head, body);
    assert_eq!(r.status, 200, "{}", r.headers);
    assert!(
        r.headers.contains("application/json"),
        "a JSON request must get a JSON reply, or the exporter reads a success as a failure: {}",
        r.headers
    );
    assert_eq!(
        String::from_utf8_lossy(&r.body),
        "{}",
        "an empty partial_success is full success"
    );

    wait_for_events(agent.dir(), 1, Duration::from_secs(20), "otel-js json");
    let out = query(agent.dir(), &[]);
    assert!(out.contains("user 4172 logged in from 10.0.0.9"), "{out}");
    // The nanosecond timestamp arrived as a decimal STRING. If it had been read
    // as a u64 it would be zero, and the line would render at the epoch.
    assert!(
        out.contains("2026-08-"),
        "the string-encoded timestamp was lost:\n{out}"
    );
    // The resource survived, so --host works on a JSON producer too.
    assert!(query(agent.dir(), &["--host", "node-a"]).contains("user 4172"));
}

/// Chunked framing is not optional for Node: the JS exporter sends
/// `Transfer-Encoding: chunked` with no `Content-Length` at all.
#[test]
fn the_javascript_exporters_chunked_framing_is_handled() {
    let tmp = tempfile::tempdir().unwrap();
    let (agent, sock) = otlp_agent(tmp.path(), "200");
    let body = include_bytes!("fixtures/otel-js-logs.json");
    let mut framed = Vec::new();
    framed.extend_from_slice(format!("{:x}\r\n", body.len()).as_bytes());
    framed.extend_from_slice(body);
    framed.extend_from_slice(b"\r\n0\r\n\r\n");

    let mut s = UnixStream::connect(&sock).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    s.write_all(
        b"POST /v1/logs HTTP/1.1\r\nHost: t\r\nContent-Type: application/json\r\n\
          Transfer-Encoding: chunked\r\n\r\n",
    )
    .unwrap();
    s.write_all(&framed).unwrap();
    s.flush().unwrap();
    let r = read_response(&mut s);
    assert_eq!(r.status, 200, "{}", r.headers);
    wait_for_events(agent.dir(), 1, Duration::from_secs(20), "chunked json");
}

/// JSON and protobuf must land identically, or a fleet running both exporters
/// gets two of every resource and every template.
#[test]
fn json_and_protobuf_store_the_same_thing() {
    let mut outs = Vec::new();
    for (ct, body) in [
        (
            "application/json",
            include_bytes!("fixtures/otel-js-logs.json").to_vec(),
        ),
        ("application/x-protobuf", {
            // The same record, hand-encoded as protobuf.
            let rec = log_record(
                "user 4172 logged in from 10.0.0.9",
                1_787_167_759_005_000_000,
                9,
                vec![kv("http.route", any_str("/login"))],
            );
            export(&[resource_logs(
                &[("service.name", "checkout"), ("host.name", "node-a")],
                "my.app",
                &[rec],
            )])
        }),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let (agent, sock) = otlp_agent(tmp.path(), "200");
        let head = format!(
            "POST /v1/logs HTTP/1.1\r\nHost: t\r\nContent-Type: {ct}\r\nContent-Length: {{len}}\r\n\r\n"
        );
        let r = request(&sock, &head, &body);
        assert_eq!(r.status, 200, "{}", r.headers);
        wait_for_events(agent.dir(), 1, Duration::from_secs(20), ct);
        outs.push(query(agent.dir(), &[]));
    }
    assert_eq!(outs[0], outs[1], "JSON and protobuf rendered differently");
}

/// A JSON body that cannot parse is still non-retryable, and says which format
/// it was read as.
#[test]
fn malformed_json_is_a_400_that_names_the_format() {
    let tmp = tempfile::tempdir().unwrap();
    let (_agent, sock) = otlp_agent(tmp.path(), "200");
    let head = "POST /v1/logs HTTP/1.1\r\nHost: t\r\n\
                Content-Type: application/json\r\nContent-Length: {len}\r\n\r\n";
    let r = request(&sock, head, b"{not json at all");
    assert_eq!(r.status, 400, "{}", r.headers);
    assert!(String::from_utf8_lossy(&r.body).contains("OTLP/JSON"));
}

/// A refusal that fires before the body is read must close the connection.
///
/// `body_is_json` answers 415 without calling `read_body`, so whatever of
/// the body arrived alongside the head is still sitting in the receiver's
/// buffer. Keeping the connection alive would have the next `read_head`
/// scan those body bytes as a request head. The rule, here and in
/// `query::api`: close unless the body was drained.
#[test]
fn an_unsupported_content_type_closes_rather_than_leaving_its_body_to_be_reparsed() {
    let tmp = tempfile::tempdir().unwrap();
    let (agent, sock) = otlp_agent(tmp.path(), "200");

    let mut s = UnixStream::connect(&sock).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let head = "POST /v1/logs HTTP/1.1\r\nHost: t\r\n\
                Content-Type: text/plain\r\nContent-Length: {len}\r\n\r\n";
    // Real protobuf, so a misparse here is a misparse of bytes an exporter
    // would actually send, not a string chosen to break it.
    send(&mut s, head, &simple("ct", &["refused line"]));
    let r = read_response(&mut s);
    assert_eq!(r.status, 415, "{}", r.headers);
    assert!(
        r.headers.to_ascii_lowercase().contains("connection: close"),
        "the body was never read, so this connection cannot be reused: {}",
        r.headers
    );

    // A following request on the same connection; nothing may come back on
    // it. The write itself may fail, which just means the peer is already
    // gone, also a pass.
    let _ = s.write_all(&wire(PROTO_HEAD, &simple("ct", &["second line"])));
    let _ = s.flush();
    let mut rest = Vec::new();
    let _ = s.read_to_end(&mut rest);
    assert!(
        rest.is_empty(),
        "a request following the 415 was answered on a connection that had \
         already been refused: {}",
        String::from_utf8_lossy(&rest)
    );

    // And the exporter's own recovery (reconnect and resend) works, so the
    // refusal cost one round trip and nothing else.
    let r = request(&sock, PROTO_HEAD, &simple("ct", &["second line"]));
    assert_eq!(r.status, 200, "{}", r.headers);
    wait_for_events(agent.dir(), 1, Duration::from_secs(20), "after a 415");
    let out = query(agent.dir(), &[]);
    assert!(out.contains("second line"), "{out}");
    assert!(
        !out.contains("refused line"),
        "the refused body was ingested anyway:\n{out}"
    );
}

#[test]
fn an_unknown_content_encoding_is_refused_rather_than_parsed_as_protobuf() {
    let tmp = tempfile::tempdir().unwrap();
    let (_agent, sock) = otlp_agent(tmp.path(), "200");
    let head = "POST /v1/logs HTTP/1.1\r\nHost: t\r\n\
                Content-Type: application/x-protobuf\r\n\
                Content-Encoding: br\r\nContent-Length: {len}\r\n\r\n";
    let r = request(&sock, head, &simple("x", &["y"]));
    assert_eq!(r.status, 415, "{}", r.headers);
}

/// The Collector sends empty exports on an idle interval. They must be cheap
/// and must not park a responder waiting for an fsync that will never happen.
#[test]
fn an_empty_export_is_answered_immediately() {
    let tmp = tempfile::tempdir().unwrap();
    let (_agent, sock) = otlp_agent(tmp.path(), "3600000");
    let start = std::time::Instant::now();
    let r = request(&sock, PROTO_HEAD, &export(&[]));
    assert_eq!(r.status, 200, "{}", r.headers);
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "an empty export waited {:?}, so it was parked for an fsync that had nothing to sync",
        start.elapsed()
    );
}

/// OTLP attributes reach the store, and a well-known one costs nothing.
///
/// `attr_keys` counts dynamic keys only: `semconv::key_id` resolves
/// OpenTelemetry semantic-convention names to positions in a table both
/// ends compile in, so `http.route` is stored as a number that was never
/// shipped. The two `app.*` keys have no such table entry and are minted.
/// Asserting exactly two checks both things at once: nothing was dropped,
/// and the semconv path is actually taken.
#[test]
fn attributes_survive_and_semconv_keys_cost_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let (agent, sock) = otlp_agent(tmp.path(), "200");
    let rec = log_record(
        "request done",
        T,
        9,
        vec![
            kv("http.route", any_str("/checkout")),
            kv("app.tenant", any_str("acme")),
            // `AnyValue.int_value` is field 3, a plain varint, not zigzag.
            kv("app.attempt", varint(3, 2)),
        ],
    );
    let r = request(
        &sock,
        PROTO_HEAD,
        &export(&[resource_logs(&[("service.name", "api")], "s", &[rec])]),
    );
    assert_eq!(r.status, 200, "{}", r.headers);
    wait_for_events(agent.dir(), 1, Duration::from_secs(20), "attributed record");
    assert_eq!(
        stats(agent.dir())["attr_keys"].as_u64().unwrap_or(0),
        2,
        "expected the two app.* keys to be minted and http.route to resolve statically"
    );
}

/// The same logical records, ingested with and without the producer's
/// `{OriginalFormat}`, must render byte for byte the same.
///
/// One side takes `push_templated` with the producer's own template; the
/// other masks the body and mines it through the Drain tree. A diff here
/// is a corrupted log, not a slow one.
#[test]
fn the_template_fast_path_renders_identically_to_the_mined_path() {
    let bodies: Vec<String> = (0..40)
        .map(|i| format!("User {i} logged in from 10.0.0.{} after {i}ms", i % 7))
        .collect();

    // --- mined: body only, no template attribute
    let mined_dir = tempfile::tempdir().unwrap();
    {
        let (agent, sock) = otlp_agent(mined_dir.path(), "200");
        let recs: Vec<Vec<u8>> = bodies
            .iter()
            .enumerate()
            .map(|(i, b)| log_record(b, T + i as u64 * 1_000_000, 9, vec![]))
            .collect();
        let r = request(
            &sock,
            PROTO_HEAD,
            &export(&[resource_logs(&[("service.name", "app")], "s", &recs)]),
        );
        assert_eq!(r.status, 200, "{}", r.headers);
        wait_for_events(
            agent.dir(),
            bodies.len() as u64,
            Duration::from_secs(20),
            "mined",
        );
    }

    // --- templated: the same rendered bodies, plus the template and arguments
    let fast_dir = tempfile::tempdir().unwrap();
    {
        let (agent, sock) = otlp_agent(fast_dir.path(), "200");
        let recs: Vec<Vec<u8>> = bodies
            .iter()
            .enumerate()
            .map(|(i, b)| {
                log_record(
                    b,
                    T + i as u64 * 1_000_000,
                    9,
                    vec![
                        kv("UserId", any_str(&i.to_string())),
                        kv("Ip", any_str(&format!("10.0.0.{}", i % 7))),
                        kv("Ms", any_str(&i.to_string())),
                        kv(
                            "{OriginalFormat}",
                            any_str("User {UserId} logged in from {Ip} after {Ms}ms"),
                        ),
                    ],
                )
            })
            .collect();
        let r = request(
            &sock,
            PROTO_HEAD,
            &export(&[resource_logs(&[("service.name", "app")], "s", &recs)]),
        );
        assert_eq!(r.status, 200, "{}", r.headers);
        wait_for_events(
            agent.dir(),
            bodies.len() as u64,
            Duration::from_secs(20),
            "templated",
        );
    }

    let mined = query(mined_dir.path(), &[]);
    let fast = query(fast_dir.path(), &[]);
    assert_eq!(
        mined, fast,
        "the fast path and the mined path disagree about what was logged"
    );
    for b in &bodies {
        assert!(fast.contains(b.as_str()), "{b:?} missing from:\n{fast}");
    }

    // The producer's template is one template; the miner's guess need not
    // be.
    let fast_templates = stats(fast_dir.path())["templates"].as_u64().unwrap();
    let mined_templates = stats(mined_dir.path())["templates"].as_u64().unwrap();
    assert_eq!(fast_templates, 1, "the producer sent exactly one template");
    assert!(
        mined_templates >= fast_templates,
        "mined {mined_templates}, fast {fast_templates} -- the fast path should never \
         need more templates than mining the same lines"
    );
    eprintln!("templates: fast path {fast_templates}, mined {mined_templates}");
}

/// Checked, not assumed: with `ingest.otlp_templates` off, the same
/// templated payload must render exactly as it does with the fast path on.
/// Otherwise turning the setting off to work around a bad producer would
/// corrupt the logs it was meant to rescue.
#[test]
fn turning_the_fast_path_off_changes_nothing_a_reader_sees() {
    let recs: Vec<Vec<u8>> = (0..25)
        .map(|i| {
            log_record(
                &format!("User {i} logged in from 10.0.0.{}", i % 5),
                T + i as u64 * 1_000_000,
                9,
                vec![
                    kv("UserId", any_str(&i.to_string())),
                    kv("Ip", any_str(&format!("10.0.0.{}", i % 5))),
                    kv(
                        "{OriginalFormat}",
                        any_str("User {UserId} logged in from {Ip}"),
                    ),
                ],
            )
        })
        .collect();
    let payload = export(&[resource_logs(&[("service.name", "app")], "s", &recs)]);

    let mut out = Vec::new();
    let mut ratios = Vec::new();
    for enabled in ["1", "0"] {
        let tmp = tempfile::tempdir().unwrap();
        {
            let otlp = PathBuf::from(format!(
                "/tmp/lp-otlpk{}-{enabled}.sock",
                std::process::id()
            ));
            let _ = std::fs::remove_file(&otlp);
            let spec = format!("unix:{}", otlp.display());
            let agent = Agent::start_with(tmp.path(), |c| {
                c.arg("--otlp-listen").arg(&spec);
                c.env("LOGPRESS_BLOCK_MAX_AGE_MS", "200");
                c.env("LOGPRESS_OTLP_TEMPLATES", enabled);
            });
            for i in 0..200 {
                if UnixStream::connect(&otlp).is_ok() {
                    break;
                }
                assert!(
                    i < 199,
                    "OTLP socket never accepted:\n{}",
                    agent.stderr_so_far()
                );
                std::thread::sleep(Duration::from_millis(25));
            }
            let r = request(&otlp, PROTO_HEAD, &payload);
            assert_eq!(r.status, 200, "{}", r.headers);
            wait_for_events(agent.dir(), 25, Duration::from_secs(20), "knob");
        }
        out.push(query(tmp.path(), &[]));
        ratios.push(stats(tmp.path())["raw_bytes"].clone());
    }
    assert_eq!(out[0], out[1], "the fast path changed what a reader sees");
    // Nor what a reader is told it cost: the setting picks a storage route
    // for byte-identical input, so a ratio that moves with it is reporting
    // the route, not the data.
    assert_eq!(
        ratios[0], ratios[1],
        "turning the fast path off moved the reported raw bytes"
    );
    assert!(
        out[0].contains("User 7 logged in from 10.0.0.2"),
        "{}",
        out[0]
    );
}

/// `--trace-id` skips blocks via their bloom filter. What matters isn't
/// speed; it's that no line is ever missed.
///
/// A bloom may return a false positive, costing a wasted block decode. It
/// may never return a false negative: that would skip a block without
/// reading it, returning fewer lines than the store holds while reporting
/// success.
#[test]
fn every_line_of_every_trace_comes_back() {
    const TRACES: usize = 60;
    const LINES_PER_TRACE: usize = 5;

    let tmp = tempfile::tempdir().unwrap();
    // Small blocks, so the store holds many of them and the bloom actually has
    // something to skip. With one block there is nothing to get wrong.
    let otlp = PathBuf::from(format!("/tmp/lp-otlptr{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&otlp);
    let spec = format!("unix:{}", otlp.display());
    let agent = Agent::start_with(tmp.path(), |c| {
        c.arg("--otlp-listen").arg(&spec);
        c.env("LOGPRESS_BLOCK_MAX_AGE_MS", "200");
        c.env("LOGPRESS_BLOCK_EVENTS", "64");
    });
    for i in 0..200 {
        if UnixStream::connect(&otlp).is_ok() {
            break;
        }
        assert!(
            i < 199,
            "OTLP socket never accepted:\n{}",
            agent.stderr_so_far()
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    let mut recs = Vec::new();
    for t in 0..TRACES {
        // Distinct and not sequential, so neighboring traces don't land in
        // the same bloom bucket by construction.
        let tid: Vec<u8> = (0..16u8)
            .map(|b| b.wrapping_mul(31).wrapping_add((t as u8).wrapping_mul(7)))
            .collect();
        for l in 0..LINES_PER_TRACE {
            let mut r = log_record(
                &format!("trace {t} line {l}"),
                T + (t * LINES_PER_TRACE + l) as u64 * 1_000_000,
                9,
                vec![],
            );
            // trace_id is field 9 on LogRecord, length-delimited.
            r.extend_from_slice(&ld(9, &tid));
            recs.push(ld(2, &r));
        }
    }
    let scope = ld(1, &ld(1, b"t"));
    let mut res = Vec::new();
    res.extend_from_slice(&ld(1, &kv("service.name", any_str("tr"))));
    let rl = {
        let mut o = ld(1, &res);
        o.extend_from_slice(&ld(2, &[scope, recs.concat()].concat()));
        o
    };
    let r = request(&otlp, PROTO_HEAD, &export(&[rl]));
    assert_eq!(r.status, 200, "{}", r.headers);

    let total = (TRACES * LINES_PER_TRACE) as u64;
    wait_for_events(agent.dir(), total, Duration::from_secs(30), "trace corpus");
    let blocks = stats(agent.dir())["blocks"].as_u64().unwrap();
    assert!(
        blocks > 4,
        "only {blocks} blocks; the bloom has nothing to skip"
    );

    // Every trace, asked for by id. Every one must return all of its lines.
    for t in 0..TRACES {
        let tid: Vec<u8> = (0..16u8)
            .map(|b| b.wrapping_mul(31).wrapping_add((t as u8).wrapping_mul(7)))
            .collect();
        let hex: String = tid.iter().map(|b| format!("{b:02x}")).collect();
        let out = query(agent.dir(), &["--trace-id", &hex, "--limit", "1000"]);
        let got = out.lines().filter(|l| !l.trim().is_empty()).count();
        assert_eq!(
            got, LINES_PER_TRACE,
            "trace {t} ({hex}) returned {got} of {LINES_PER_TRACE} lines -- a block \
             holding it was skipped by the bloom, which is a false negative:\n{out}"
        );
        for l in 0..LINES_PER_TRACE {
            assert!(out.contains(&format!("trace {t} line {l}")), "{out}");
        }
    }
}

/// And a trace that is not there must be answered without decoding everything.
#[test]
fn an_absent_trace_is_answered_by_the_filter() {
    let tmp = tempfile::tempdir().unwrap();
    let (agent, sock) = otlp_agent(tmp.path(), "200");
    let mut recs = Vec::new();
    for i in 0..50u64 {
        let tid: Vec<u8> = (0..16u8).map(|b| b.wrapping_add(i as u8)).collect();
        let mut r = log_record(&format!("line {i}"), T + i * 1_000_000, 9, vec![]);
        r.extend_from_slice(&ld(9, &tid));
        recs.push(ld(2, &r));
    }
    let scope = ld(1, &ld(1, b"t"));
    let mut rl = ld(1, &ld(1, &kv("service.name", any_str("tr"))));
    rl.extend_from_slice(&ld(2, &[scope, recs.concat()].concat()));
    assert_eq!(request(&sock, PROTO_HEAD, &export(&[rl])).status, 200);
    wait_for_events(
        agent.dir(),
        50,
        Duration::from_secs(20),
        "absent-trace corpus",
    );

    let out = query(
        agent.dir(),
        &[
            "--trace-id",
            "ffffffffffffffffffffffffffffffff",
            "--limit",
            "10",
        ],
    );
    assert!(
        out.trim().is_empty(),
        "an absent trace returned lines:\n{out}"
    );
}

#[test]
fn the_otlp_listener_is_off_unless_asked_for() {
    // The default build listens for the SDK protocol and nothing else, because
    // an OTLP endpoint is a network listener and logpress has no
    // authentication. Starting a plain agent must not open one.
    let tmp = tempfile::tempdir().unwrap();
    let agent = Agent::start_in(tmp.path());
    let err = agent.stderr_so_far();
    assert!(
        !err.contains("OTLP/HTTP on"),
        "an unasked-for OTLP listener was opened:\n{err}"
    );
}
