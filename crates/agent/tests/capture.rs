//! `[capture]`: what a severity filter removes, and everything it must not.
//!
//! The interesting claims are all negative: nothing is dropped unless it was
//! asked for, nothing above the minimum changes, nothing is deleted without
//! being counted. So the tests compare two stores built from the same bytes
//! instead of inspecting one.
//!
//! Everything goes in over OTLP, the only ingest path that carries a
//! severity number and a trace id from the producer, which is what the
//! filter reads and the coverage counter counts. `ingest-file` derives
//! both and stamps its own timestamps, so a filtered file ingest couldn't
//! be compared line for line with an unfiltered one.
//!
//! The protobuf here is written out by hand from the field numbers, like
//! `tests/otlp.rs` does: encoding with the same library the receiver
//! decodes with proves only that the library agrees with itself.

mod common;

use common::{counter, counters, logpress, Agent};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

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

/// `KeyValue { key = 1, value = 2 }` with a string value.
fn kv(k: &str, v: &str) -> Vec<u8> {
    let mut o = ld(1, k.as_bytes());
    o.extend_from_slice(&ld(2, &ld(1, v.as_bytes())));
    o
}

/// `LogRecord`: time = 1, severity_number = 2, body = 5, trace_id = 9,
/// span_id = 10, observed_time = 11.
fn log_record(line: &Line, i: usize) -> Vec<u8> {
    let ts = T + i as u64 * 1_000_000;
    let mut o = fixed64(1, ts);
    o.extend_from_slice(&fixed64(11, ts));
    o.extend_from_slice(&varint(2, line.severity as u64));
    o.extend_from_slice(&ld(5, &ld(1, line.body.as_bytes())));
    if let Some(trace) = line.trace {
        o.extend_from_slice(&ld(9, &trace));
        o.extend_from_slice(&ld(10, &trace[..8]));
    }
    o
}

/// `ExportLogsServiceRequest { resource_logs = 1 }` over one
/// `ResourceLogs { resource = 1, scope_logs = 2 }` and one
/// `ScopeLogs { scope = 1, log_records = 2 }`.
fn export(service: &str, lines: &[Line], first: usize) -> Vec<u8> {
    let mut scope_logs = ld(1, &ld(1, b"capture.test"));
    for (n, line) in lines.iter().enumerate() {
        scope_logs.extend_from_slice(&ld(2, &log_record(line, first + n)));
    }
    // `Resource { attributes = 1 }`, then `ResourceLogs { resource = 1 }`.
    let resource = ld(1, &kv("service.name", service));
    let mut resource_logs = ld(1, &resource);
    resource_logs.extend_from_slice(&ld(2, &scope_logs));
    ld(1, &resource_logs)
}

const T: u64 = 1_700_000_000_000_000_000;

/// One line of the fixture: what it says, how severe it is, and whether it
/// arrived correlated to a trace.
#[derive(Clone)]
struct Line {
    body: String,
    severity: i32,
    trace: Option<[u8; 16]>,
}

/// Severity numbers, spelled the way OTLP does.
const DEBUG: i32 = 5;
const INFO: i32 = 9;
const WARN: i32 = 13;
const ERROR: i32 = 17;
const FATAL: i32 = 21;
/// What a producer that never fills the field in sends.
const UNSPECIFIED: i32 = 0;

/// The fixture: a severity mix and a trace-id fraction that are both known
/// exactly, so every count in these tests can be asserted, not
/// approximated.
///
/// Shaped like the workload the filter is for: mostly INFO, a little WARN,
/// a few errors, and including lines a producer sent with no severity at
/// all, since those are the ones a filter must not delete.
fn fixture() -> Vec<Line> {
    let mut out = Vec::new();
    let mut n = 0u64;
    let mut push = |severity: i32, shape: &str, traced: bool, out: &mut Vec<Line>| {
        n += 1;
        out.push(Line {
            body: format!("{shape} number {n} finished in {}ms", n % 97),
            severity,
            // Distinct per line and not sequential, so nothing about the trace
            // column's encoding depends on the fixture being tidy.
            trace: traced.then(|| {
                let mut id = [0u8; 16];
                for (i, b) in id.iter_mut().enumerate() {
                    *b = (n.wrapping_mul(0x9e37_79b9).wrapping_add(i as u64) % 251) as u8 + 1;
                }
                id
            }),
        });
    };
    for i in 0..300 {
        push(DEBUG, "cache lookup", i % 2 == 0, &mut out);
    }
    for i in 0..600 {
        push(INFO, "handled request", i % 4 != 3, &mut out);
    }
    for i in 0..80 {
        push(WARN, "retrying upstream call", i % 5 == 0, &mut out);
    }
    for i in 0..16 {
        push(ERROR, "upstream call failed", i % 2 == 0, &mut out);
    }
    for _ in 0..4 {
        push(
            FATAL,
            "shutting down after repeated failures",
            true,
            &mut out,
        );
    }
    for i in 0..12 {
        push(UNSPECIFIED, "audit entry recorded", i % 3 == 0, &mut out);
    }
    out
}

fn count_at_or_above(lines: &[Line], min: i32) -> usize {
    lines
        .iter()
        .filter(|l| l.severity >= min || !(1..=24).contains(&l.severity))
        .count()
}

/// Lines the filter would drop, by band name.
fn dropped_by_band(lines: &[Line], min: i32) -> HashMap<&'static str, u64> {
    let mut m = HashMap::new();
    for l in lines {
        let band = match l.severity {
            1..=4 => "TRACE",
            5..=8 => "DEBUG",
            9..=12 => "INFO",
            13..=16 => "WARN",
            17..=20 => "ERROR",
            21..=24 => "FATAL",
            // No band, so never dropped. See `Capture::admits`.
            _ => continue,
        };
        if l.severity < min {
            *m.entry(band).or_default() += 1;
        }
    }
    m
}

/// Ingest the fixture into a fresh store, with `capture` written into a
/// config file, and return the data directory.
///
/// The agent is stopped with SIGTERM, not killed, so the open block is
/// sealed and the ingest counters are written out before anything is read.
fn ingest(root: &Path, name: &str, capture: &str, lines: &[Line]) -> PathBuf {
    ingest_with(root, name, BLOCK_PER_TEST, capture, lines)
}

/// The `[storage]` body [`ingest`] uses: a block seals on age, quickly, so a
/// test does not wait for one.
const BLOCK_PER_TEST: &str = "block_events = 262144\nblock_max_age_ms = 200\n";

/// One block for the whole run, so nothing seals until the agent stops.
///
/// The block is the unit `capture.trace_context` decides in (the hold
/// empties at every seal), so a test of it has to say where the block
/// boundaries fall, or it's testing the timer.
const ONE_BLOCK: &str = "block_events = 262144\nblock_max_age_ms = 600000\n";

/// As [`ingest`], with the `[storage]` body spelled out.
fn ingest_with(root: &Path, name: &str, storage: &str, capture: &str, lines: &[Line]) -> PathBuf {
    let data = root.join(name);
    let config = root.join(format!("{name}.toml"));
    std::fs::write(
        &config,
        format!("[storage]\n{storage}[retention]\nmax_age_days = 0\n{capture}"),
    )
    .expect("write the config");

    let otlp = otlp_socket();
    let spec = format!("unix:{}", otlp.display());
    let mut agent = Agent::start_with(&data, |c| {
        c.arg("--config").arg(&config);
        c.arg("--otlp-listen").arg(&spec);
        // The config file carries the settings; the harness default would
        // otherwise outrank it and make the file untested.
        c.env_remove("LOGPRESS_BLOCK_MAX_AGE_MS");
    });
    wait_for_socket(&otlp, &agent);

    // One request per fifty lines, so both the whole-frame path and the
    // record-by-record path are exercised: a frame of nothing but DEBUG is
    // dropped without ever being logged, and a mixed one is not.
    let mut first = 0;
    for chunk in lines.chunks(50) {
        let body = export("checkout", chunk, first);
        let r = post(&otlp, &body);
        assert_eq!(r.0, 200, "the receiver returned {}: {}", r.0, r.1);
        first += chunk.len();
    }
    agent.stop();
    data
}

fn otlp_socket() -> PathBuf {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    let p = PathBuf::from(format!(
        "/tmp/lp-cap{}-{}.sock",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_file(&p);
    p
}

fn wait_for_socket(otlp: &Path, agent: &Agent) {
    for i in 0..400 {
        if UnixStream::connect(otlp).is_ok() {
            return;
        }
        assert!(
            i < 399,
            "the OTLP socket never accepted:\n{}",
            agent.stderr_so_far()
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// POST one export and return `(status, body)`.
fn post(sock: &Path, body: &[u8]) -> (u16, String) {
    let mut s = UnixStream::connect(sock).expect("connect to the OTLP socket");
    s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let head = format!(
        "POST /v1/logs HTTP/1.1\r\nHost: t\r\nContent-Type: application/x-protobuf\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes()).unwrap();
    s.write_all(body).unwrap();
    s.flush().unwrap();
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).expect("read the response");
    let text = String::from_utf8_lossy(&buf).to_string();
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("no status in {text:?}"));
    (status, text)
}

/// Every stored row, as `logpress query --json` prints it.
fn rows(data: &Path) -> Vec<serde_json::Value> {
    let out = logpress()
        .arg("--data")
        .arg(data)
        .args([
            "query",
            "--since",
            "2000-01-01T00:00:00Z",
            "--limit",
            "1000000",
            "--json",
        ])
        .output()
        .expect("run query");
    assert!(
        out.status.success(),
        "query failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("a JSON row"))
        .filter(|v: &serde_json::Value| v.get("_summary").is_none())
        .collect()
}

fn severity_of(row: &serde_json::Value) -> i64 {
    row["severity_number"].as_i64().expect("severity_number")
}

/// With no `[capture]` section, nothing is dropped and nothing is counted
/// as dropped.
#[test]
fn nothing_is_dropped_unless_a_minimum_is_set() {
    let tmp = tempfile::tempdir().unwrap();
    let lines = fixture();
    let data = ingest(tmp.path(), "unfiltered", "", &lines);

    assert_eq!(rows(&data).len(), lines.len(), "every line must be stored");
    let c = counters(&data);
    for (name, value) in &c {
        assert!(
            !name.starts_with("capture_dropped") || *value == 0,
            "{name} is {value} with no filter configured"
        );
    }
}

/// A filtered ingest and an unfiltered one must agree, line for line and
/// field for field, about everything at or above the minimum.
///
/// Compared by diffing what comes back out, not by trusting the drop
/// counters: a counter would still look right even if the filter had
/// corrupted the lines it kept.
#[test]
fn every_line_at_or_above_the_minimum_survives_byte_for_byte() {
    let tmp = tempfile::tempdir().unwrap();
    let lines = fixture();
    let all = ingest(tmp.path(), "all", "", &lines);
    let kept = ingest(
        tmp.path(),
        "kept",
        "[capture]\nmin_severity = \"warn\"\n",
        &lines,
    );

    let want: Vec<serde_json::Value> = rows(&all)
        .into_iter()
        .filter(|r| severity_of(r) >= WARN as i64 || !(1..=24).contains(&severity_of(r)))
        .collect();
    let got = rows(&kept);
    assert_eq!(
        want.len(),
        count_at_or_above(&lines, WARN),
        "the fixture and the unfiltered store disagree"
    );
    assert_eq!(got.len(), want.len(), "a surviving line went missing");
    for (a, b) in want.iter().zip(&got) {
        assert_eq!(a, b, "a surviving line came back different");
    }
}

/// Exactly what was dropped, per band. A feature that deletes data has to be
/// able to say how much, or there is no way to tell a working filter from a
/// broken one.
#[test]
fn the_dropped_counts_are_exactly_the_lines_that_were_dropped() {
    let tmp = tempfile::tempdir().unwrap();
    let lines = fixture();
    let data = ingest(
        tmp.path(),
        "counted",
        "[capture]\nmin_severity = \"warn\"\n",
        &lines,
    );

    let want = dropped_by_band(&lines, WARN);
    for band in ["TRACE", "DEBUG", "INFO", "WARN", "ERROR", "FATAL"] {
        let name = format!("capture_dropped_{}", band.to_ascii_lowercase());
        assert_eq!(
            counter(&data, &name),
            want.get(band).copied().unwrap_or(0),
            "{name}"
        );
    }
    let dropped: u64 = want.values().sum();
    assert_eq!(
        dropped + rows(&data).len() as u64,
        lines.len() as u64,
        "every line was either stored or counted as dropped"
    );
}

/// A line that will be deleted must not be written and fsynced first.
///
/// The write-ahead log is the observable form of that: an export with nothing
/// at or above the minimum has nothing to make durable, so the log must still
/// be empty afterwards. It holds a four-byte magic and nothing else until
/// something is appended.
#[test]
fn a_frame_with_nothing_to_keep_is_never_written_to_the_log() {
    let tmp = tempfile::tempdir().unwrap();
    let quiet: Vec<Line> = fixture()
        .into_iter()
        .filter(|l| l.severity == DEBUG || l.severity == INFO)
        .collect();
    assert!(!quiet.is_empty());
    let data = ingest(
        tmp.path(),
        "quiet",
        "[capture]\nmin_severity = \"error\"\n",
        &quiet,
    );

    let wal = std::fs::metadata(data.join("wal.log")).expect("the log is created at startup");
    assert_eq!(
        wal.len(),
        4,
        "the log holds its magic and nothing else, so nothing dropped was ever written to it"
    );
    assert!(rows(&data).is_empty(), "nothing should have been stored");
    assert_eq!(
        counter(&data, "capture_dropped_info") + counter(&data, "capture_dropped_debug"),
        quiet.len() as u64,
        "the lines are gone and every one of them is counted"
    );
}

/// How many arriving lines carry a trace id: the number the trace-keyed
/// idea depends on.
///
/// Counted before the filter, not after, so the answer describes the
/// fleet, not the subset a filter happened to keep. An operator reads it
/// to decide whether to turn a trace feature on at all.
#[test]
fn the_trace_coverage_counter_matches_what_arrived() {
    let tmp = tempfile::tempdir().unwrap();
    let lines = fixture();
    let traced = lines.iter().filter(|l| l.trace.is_some()).count() as u64;
    let untraced = lines.len() as u64 - traced;

    for (name, capture) in [
        ("coverage-open", ""),
        ("coverage-filtered", "[capture]\nmin_severity = \"warn\"\n"),
    ] {
        let data = ingest(tmp.path(), name, capture, &lines);
        assert_eq!(counter(&data, "traced_lines"), traced, "{name}");
        assert_eq!(counter(&data, "untraced_lines"), untraced, "{name}");
    }
}

/// A producer that leaves the severity number at zero is not saying its lines
/// do not matter. Deleting a service's whole output because of an unset field
/// is not a trade anyone would choose, so the filter never makes it.
#[test]
fn a_line_with_no_severity_survives_any_minimum() {
    let tmp = tempfile::tempdir().unwrap();
    let lines = fixture();
    let data = ingest(
        tmp.path(),
        "unspecified",
        "[capture]\nmin_severity = \"fatal\"\n",
        &lines,
    );
    let unset = rows(&data)
        .into_iter()
        .filter(|r| severity_of(r) == UNSPECIFIED as i64)
        .count();
    assert_eq!(
        unset,
        lines.iter().filter(|l| l.severity == UNSPECIFIED).count(),
        "an unset severity must be kept, not read as below everything"
    );
}

/// The floor keeps the template registry complete: a shape that only ever logs
/// below the minimum still gets one line stored, so it is still a template
/// somebody can find.
#[test]
fn the_new_template_floor_keeps_one_line_of_each_quiet_shape() {
    let tmp = tempfile::tempdir().unwrap();
    let lines = fixture();
    let bare = ingest(
        tmp.path(),
        "no-floor",
        "[capture]\nmin_severity = \"warn\"\n",
        &lines,
    );
    let floored = ingest(
        tmp.path(),
        "floor",
        "[capture]\nmin_severity = \"warn\"\nkeep_new_templates = true\n",
        &lines,
    );

    let quiet = |data: &Path| {
        rows(data)
            .into_iter()
            .filter(|r| (1..WARN as i64).contains(&severity_of(r)))
            .count()
    };
    assert_eq!(quiet(&bare), 0, "without the floor nothing quiet is kept");
    let rescued = quiet(&floored);
    assert!(rescued > 0, "the floor must keep something");
    // The fixture has two quiet shapes, "cache lookup" at DEBUG and
    // "handled request" at INFO. The miner splits a shape when its slot
    // values differ in token count, so this is a floor on what is kept,
    // not an exact count: a handful, not the 900 lines they came from.
    assert!(
        (2..50).contains(&rescued),
        "the floor keeps one line per shape, not the whole stream: {rescued}"
    );
}

/// The distinct error messages the storm fixture rotates through.
///
/// Different shapes, not different numbers: the miner masks a number out,
/// so `failed after 3 tries` and `failed after 9 tries` are one template
/// and one budget. These are three.
const ERROR_SHAPES: [&str; 3] = [
    "upstream call failed",
    "payment declined by the issuer",
    "database connection lost while writing",
];

/// A request's trace id. Distinct per request and not sequential.
fn request_trace(i: usize) -> [u8; 16] {
    let mut id = [0u8; 16];
    for (k, b) in id.iter_mut().enumerate() {
        *b = ((i as u64).wrapping_mul(0x9e37_79b9).wrapping_add(k as u64) % 251) as u8 + 1;
    }
    id
}

/// One request: `quiet` lines below the minimum, then either an error or a
/// finishing line, all under the same trace id.
fn one_request(i: usize, quiet: usize, fails_with: Option<usize>) -> Vec<Line> {
    let trace = Some(request_trace(i));
    let mut lines: Vec<Line> = (0..quiet)
        .map(|k| Line {
            body: format!("request {i} step {k} took {}ms", (i + k) % 97),
            severity: INFO,
            trace,
        })
        .collect();
    lines.push(match fails_with {
        Some(shape) => Line {
            body: format!("{} handling request {i}", ERROR_SHAPES[shape]),
            severity: ERROR,
            trace,
        },
        None => Line {
            body: format!("request {i} finished in {}ms", i % 97),
            severity: INFO,
            trace,
        },
    });
    lines
}

/// Traffic from a service with two requests in flight at a time.
///
/// Interleaved: a hold keyed on arrival order instead of the trace id
/// would put one request's lines back for the other, and a fixture where
/// each request runs to completion alone couldn't tell.
fn requests(count: usize, quiet: usize, fails_with: impl Fn(usize) -> Option<usize>) -> Vec<Line> {
    let all: Vec<Vec<Line>> = (0..count)
        .map(|i| one_request(i, quiet, fails_with(i)))
        .collect();
    let mut out = Vec::new();
    for pair in all.chunks(2) {
        let longest = pair.iter().map(|r| r.len()).max().unwrap_or(0);
        for k in 0..longest {
            for request in pair {
                if let Some(line) = request.get(k) {
                    out.push(line.clone());
                }
            }
        }
    }
    out
}

/// The hex trace ids of the requests that failed.
fn failed_traces(count: usize, fails_with: impl Fn(usize) -> Option<usize>) -> Vec<String> {
    (0..count)
        .filter(|i| fails_with(*i).is_some())
        .map(|i| {
            request_trace(i)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        })
        .collect()
}

/// Rows in one deterministic order, whatever order they were stored in.
///
/// A rescued line is stored at the moment its request failed, not the
/// moment it arrived, so its position inside the block moves. Its
/// timestamp doesn't, and that's what a reader sees.
fn by_time(mut rows: Vec<serde_json::Value>) -> Vec<serde_json::Value> {
    rows.sort_by(|a, b| {
        let key = |v: &serde_json::Value| {
            (
                v["time"].as_str().unwrap_or_default().to_string(),
                v["body"].as_str().unwrap_or_default().to_string(),
            )
        };
        key(a).cmp(&key(b))
    });
    rows
}

fn trace_of(row: &serde_json::Value) -> Option<&str> {
    row.get("trace_id").and_then(|t| t.as_str())
}

/// With trace context on, a request that failed comes back whole, and
/// identical to what an unfiltered store holds.
///
/// Diffed row by row out of the query, not read off the counters: a
/// counter would still look right if the lines came back mangled, or
/// belonging to the wrong request. The comparison runs both directions, so
/// it also holds that nothing extra was kept: a request that succeeded
/// leaves nothing behind, and neither does an untraced line.
#[test]
fn every_line_of_a_failed_request_comes_back_whole() {
    let tmp = tempfile::tempdir().unwrap();
    let fails = |i: usize| i.is_multiple_of(3).then(|| (i / 3) % ERROR_SHAPES.len());
    let mut lines = requests(24, 4, fails);
    // Untraced traffic in the same stream. It has no request to be put back
    // with, so the minimum severity deletes it and trace context must not
    // change that.
    for k in 0..20 {
        lines.push(Line {
            body: format!("background sweep {k} removed {} rows", k * 7),
            severity: INFO,
            trace: None,
        });
    }

    let all = ingest_with(tmp.path(), "ctx-all", ONE_BLOCK, "", &lines);
    let kept = ingest_with(
        tmp.path(),
        "ctx-kept",
        ONE_BLOCK,
        "[capture]\nmin_severity = \"warn\"\ntrace_context = \"error\"\n",
        &lines,
    );

    let failed = failed_traces(24, fails);
    let want = by_time(
        rows(&all)
            .into_iter()
            .filter(|r| {
                let severity = severity_of(r);
                severity >= WARN as i64
                    || !(1..=24).contains(&severity)
                    || trace_of(r).is_some_and(|t| failed.iter().any(|f| f == t))
            })
            .collect(),
    );
    let got = by_time(rows(&kept));

    assert_eq!(
        want.len(),
        // Eight failing requests of five lines each.
        8 * 5,
        "the fixture and the unfiltered store disagree"
    );
    assert_eq!(got.len(), want.len(), "a line went missing or was invented");
    for (a, b) in want.iter().zip(&got) {
        assert_eq!(a, b, "a line came back different");
    }
    assert_eq!(
        counter(&kept, "trace_context_requests"),
        8,
        "one grant per failed request"
    );
    assert_eq!(
        counter(&kept, "trace_context_lines"),
        8 * 4,
        "four quiet lines put back for each"
    );
    assert_eq!(counter(&kept, "trace_context_governed"), 0);
}

/// Every line is either stored or counted as deleted, exactly once. A line
/// that waited in the hold and was then let go must not be counted twice, and
/// one that waited and was stored must not be counted at all.
#[test]
fn a_held_line_is_counted_once_whichever_way_it_goes() {
    let tmp = tempfile::tempdir().unwrap();
    let fails = |i: usize| i.is_multiple_of(4).then_some(0usize);
    let lines = requests(20, 4, fails);
    let data = ingest_with(
        tmp.path(),
        "ctx-counted",
        ONE_BLOCK,
        "[capture]\nmin_severity = \"warn\"\ntrace_context = \"error\"\n",
        &lines,
    );

    let dropped: u64 = ["trace", "debug", "info", "warn", "error", "fatal"]
        .iter()
        .map(|b| counter(&data, &format!("capture_dropped_{b}")))
        .sum();
    assert_eq!(
        dropped + rows(&data).len() as u64,
        lines.len() as u64,
        "every line was either stored or counted as deleted, exactly once"
    );
}

/// When every request is failing, putting every request's context back
/// would put back everything the filter removed, exactly when the machine
/// can least afford it.
///
/// The bound is per error shape, not global: a governor that rationed
/// uniformly would leave every request a few lines short and none of them
/// readable. Each of the three errors keeps its full allowance of whole
/// requests whatever the other two are doing.
#[test]
fn a_storm_is_bounded_and_still_leaves_a_whole_request_of_each_error() {
    let tmp = tempfile::tempdir().unwrap();
    let quiet = 4;
    let count = 120;
    let fails = |i: usize| Some(i % ERROR_SHAPES.len());
    let lines = requests(count, quiet, fails);
    let data = ingest_with(
        tmp.path(),
        "storm",
        ONE_BLOCK,
        "[capture]\nmin_severity = \"warn\"\ntrace_context = \"error\"\n\
         trace_context_requests = 2\n",
        &lines,
    );

    let stored = rows(&data);
    // The governor rations context. It never rations errors: every failure is
    // still in the store, which is what makes the rationing safe.
    let errors: Vec<&serde_json::Value> = stored
        .iter()
        .filter(|r| severity_of(r) == ERROR as i64)
        .collect();
    assert_eq!(errors.len(), count, "every error line is stored");

    // A request is complete when all of its lines came back.
    let mut lines_per_trace: HashMap<&str, usize> = HashMap::new();
    for row in &stored {
        if let Some(t) = trace_of(row) {
            *lines_per_trace.entry(t).or_default() += 1;
        }
    }
    let complete: Vec<&str> = lines_per_trace
        .iter()
        .filter(|(_, n)| **n == quiet + 1)
        .map(|(t, _)| *t)
        .collect();
    assert_eq!(
        complete.len(),
        2 * ERROR_SHAPES.len(),
        "the governor's bound is two whole requests per error shape per block"
    );

    // And the requirement the bound exists to protect: whatever else the storm
    // is doing, each distinct error has a whole request to read.
    for (shape, message) in ERROR_SHAPES.iter().enumerate() {
        let survived = complete.iter().any(|trace| {
            stored.iter().any(|row| {
                trace_of(row) == Some(*trace)
                    && row["body"].as_str().is_some_and(|b| b.starts_with(message))
            })
        });
        assert!(survived, "no whole request survived for {message:?}");
        let _ = shape;
    }

    assert_eq!(counter(&data, "trace_context_requests"), 6);
    assert_eq!(counter(&data, "trace_context_governed"), (count - 6) as u64);
    assert_eq!(counter(&data, "trace_context_lines"), (6 * quiet) as u64);
}

/// A governed request has to be readable, not just counted: it means a
/// failure lost the context it would have been given, and the count on
/// its own doesn't say that.
#[test]
fn stats_reports_what_trace_context_put_back() {
    let tmp = tempfile::tempdir().unwrap();
    let quiet = 4;
    let count = 40;
    let fails = |i: usize| Some(i % ERROR_SHAPES.len());
    let data = ingest_with(
        tmp.path(),
        "reported",
        ONE_BLOCK,
        "[capture]\nmin_severity = \"warn\"\ntrace_context = \"error\"\n\
         trace_context_requests = 2\n",
        &requests(count, quiet, fails),
    );

    let json = common::stats(&data);
    for name in [
        "trace_context_lines",
        "trace_context_requests",
        "trace_context_governed",
    ] {
        assert_eq!(
            json[name].as_u64(),
            Some(counter(&data, name)),
            "stats --json must report {name} as the store holds it"
        );
    }
    assert!(counter(&data, "trace_context_governed") > 0, "the fixture");

    let out = logpress()
        .arg("--data")
        .arg(&data)
        .arg("stats")
        .output()
        .expect("run stats");
    let text = String::from_utf8(out.stdout).unwrap();
    let governed = counter(&data, "trace_context_governed");
    assert!(
        text.contains(&format!("{governed} failed request(s) turned down")),
        "the governed count is missing from the human output:\n{text}"
    );
    assert!(
        text.contains("trace_context_requests is below your error rate"),
        "a governed count has to say what it means:\n{text}"
    );
}

/// A line held for a request that has not failed yet is still undecided, so the
/// frame carrying it has to be durable before the receiver says it is. A
/// `SIGKILL` after the verdict but before the seal must give every line back.
#[test]
fn a_kill_before_the_seal_gives_back_every_line_it_acknowledged() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("crash");
    let config = tmp.path().join("crash.toml");
    std::fs::write(
        &config,
        format!(
            "[storage]\n{ONE_BLOCK}[retention]\nmax_age_days = 0\n\
             [capture]\nmin_severity = \"warn\"\ntrace_context = \"error\"\n"
        ),
    )
    .expect("write the config");

    let lines = requests(4, 4, |i| i.is_multiple_of(2).then_some(0usize));
    let otlp = otlp_socket();
    let spec = format!("unix:{}", otlp.display());
    let mut agent = Agent::start_with(&data, |c| {
        c.arg("--config").arg(&config);
        c.arg("--otlp-listen").arg(&spec);
        c.env_remove("LOGPRESS_BLOCK_MAX_AGE_MS");
    });
    wait_for_socket(&otlp, &agent);
    for (n, line) in lines.iter().enumerate() {
        // One line per request, so the kill lands after the verdicts and long
        // before anything seals. A 200 here means fsynced.
        let r = post(&otlp, &export("checkout", std::slice::from_ref(line), n));
        assert_eq!(r.0, 200, "the receiver returned {}: {}", r.0, r.1);
    }

    // Wait for the writer to publish the counters before killing it:
    // counters move to the store on the 100 ms tick, not per record, so a
    // kill inside the first interval would leave them at zero, with
    // nothing for the assertion below to be a double of.
    let published = Instant::now();
    while counter(&data, "trace_context_requests") == 0 {
        assert!(
            published.elapsed() < Duration::from_secs(10),
            "the writer never published its capture counters, so there is \
             nothing for the replay to be counted on top of"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let before_kill = counter(&data, "trace_context_requests");
    agent.kill();

    let failed = failed_traces(4, |i| i.is_multiple_of(2).then_some(0usize));
    let want = lines
        .iter()
        .filter(|l| {
            l.severity >= WARN
                || l.trace.is_some_and(|t| {
                    let hex: String = t.iter().map(|b| format!("{b:02x}")).collect();
                    failed.contains(&hex)
                })
        })
        .count();

    // A second agent over the same directory replays the log. Its block age
    // is left at the harness default, not the config's, so the replayed
    // block seals on the timer and the test can wait for it instead of
    // racing the shutdown.
    let mut restarted = Agent::start_with(&data, |c| {
        c.arg("--config").arg(&config);
    });
    let log = restarted.stderr_so_far();
    restarted.stop();

    let back = by_time(rows(&data));
    assert_eq!(
        back.len(),
        want,
        "a line the receiver called durable did not survive the kill.\n         the restarted agent said:\n{log}\nit stored:\n{back:#?}"
    );
    // The replay puts the same lines back for the same requests, and the
    // counters already hold what the last tick before the kill published. A
    // number above the requests that actually failed means the replay was
    // counted on top of them.
    let after_replay = counter(&data, "trace_context_requests");
    assert!(
        (before_kill..=2).contains(&after_replay),
        "the replay was counted on top of what the last tick before the kill \
         had already published: {before_kill} before, {after_replay} after"
    );
}

/// Context reaches back to the start of the open block and no further.
///
/// A held line is durable only through the write-ahead log, and the log is
/// discarded when the block it covers is sealed, so a line still waiting
/// at that point is decided there, and the minimum severity said to
/// delete it.
///
/// `block_events = 1` puts the seal exactly where the test needs it,
/// instead of on a timer: the `WARN` line stores, fills the block and
/// seals it, while the two quiet lines before it are still waiting.
#[test]
fn a_request_that_straddles_a_seal_keeps_only_what_came_after_it() {
    let tmp = tempfile::tempdir().unwrap();
    let trace = Some(request_trace(1));
    let lines = vec![
        Line {
            body: "request 1 step 0 took 4ms".into(),
            severity: INFO,
            trace,
        },
        Line {
            body: "request 1 step 1 took 9ms".into(),
            severity: INFO,
            trace,
        },
        // Above the minimum, so it is stored, and it fills the block, which
        // is what empties the hold.
        Line {
            body: "warming up the connection pool".into(),
            severity: WARN,
            trace: None,
        },
        Line {
            body: "upstream call failed handling request 1".into(),
            severity: ERROR,
            trace,
        },
    ];
    let data = ingest_with(
        tmp.path(),
        "straddle",
        "block_events = 1\nblock_max_age_ms = 600000\n",
        "[capture]\nmin_severity = \"warn\"\ntrace_context = \"error\"\n",
        &lines,
    );

    let bodies: Vec<String> = rows(&data)
        .iter()
        .map(|r| r["body"].as_str().unwrap_or_default().to_string())
        .collect();
    assert!(
        bodies.iter().any(|b| b.starts_with("upstream call failed")),
        "the error is stored: {bodies:?}"
    );
    assert!(
        !bodies.iter().any(|b| b.starts_with("request 1 step")),
        "a line the seal decided cannot come back: {bodies:?}"
    );
    assert_eq!(
        counter(&data, "capture_dropped_info"),
        2,
        "and it is counted as deleted, in the band it belonged to"
    );
    assert_eq!(
        counter(&data, "trace_context_requests"),
        1,
        "the request still failed; there was simply nothing left to put back"
    );
    assert_eq!(counter(&data, "trace_context_lines"), 0);
}

/// Trace context does not cost an untraced service the shortcut that keeps a
/// deleted line out of the write-ahead log entirely.
///
/// A line with no trace id has no request to be put back with, so a frame of
/// nothing but untraced quiet lines is still settled by severity alone and is
/// never written. A frame whose quiet lines carry trace ids is not: any of them
/// may be stored once its request fails, so it has to be durable first.
#[test]
fn only_a_frame_that_could_still_be_kept_reaches_the_log() {
    let tmp = tempfile::tempdir().unwrap();
    let quiet = |traced: bool| -> Vec<Line> {
        (0..30)
            .map(|k| Line {
                body: format!("cache lookup {k} hit"),
                severity: INFO,
                trace: traced.then(|| request_trace(k)),
            })
            .collect()
    };
    let context = "[capture]\nmin_severity = \"warn\"\ntrace_context = \"error\"\n";
    let wal_of = |data: &Path| {
        std::fs::metadata(data.join("wal.log"))
            .expect("the log is created at startup")
            .len()
    };

    // Nothing is stored in any of the three, so no block seals and no log is
    // reset: what is left in the file is what was written to it.
    let untraced = ingest_with(
        tmp.path(),
        "wal-untraced",
        ONE_BLOCK,
        context,
        &quiet(false),
    );
    assert_eq!(
        wal_of(&untraced),
        4,
        "an untraced quiet frame is still never written"
    );

    let off = ingest_with(
        tmp.path(),
        "wal-off",
        ONE_BLOCK,
        "[capture]\nmin_severity = \"warn\"\n",
        &quiet(true),
    );
    assert_eq!(
        wal_of(&off),
        4,
        "with the feature off, neither is a traced one"
    );

    let traced = ingest_with(tmp.path(), "wal-traced", ONE_BLOCK, context, &quiet(true));
    assert!(
        wal_of(&traced) > 4,
        "a quiet frame that could still be kept has to be durable first"
    );
    assert_eq!(
        counter(&traced, "capture_dropped_info"),
        30,
        "and it is still deleted, once the block that could have kept it seals"
    );
}
