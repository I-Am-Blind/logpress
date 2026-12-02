//! Tests `--probe-listen` through the shipped binary: that it opens a port,
//! that health markers travel through a running agent's writer thread, and
//! that the counters a monitor would alert on move.
//!
//! Uses a Unix socket, not TCP, per the reasoning in `otlp.rs`:
//! `Endpoint::parse` takes `unix:`, and a test suite picking ports eventually
//! picks one already taken.

mod common;

use common::{short_socket_path, Agent};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

/// One request, as `(status, body)`.
fn get(socket: &Path, path: &str) -> (u16, String) {
    let mut s = UnixStream::connect(socket)
        .unwrap_or_else(|e| panic!("connecting to the probe on {}: {e}", socket.display()));
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let req = format!("GET {path} HTTP/1.1\r\nHost: probe\r\nConnection: close\r\n\r\n");
    s.write_all(req.as_bytes()).expect("write the request");
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).expect("read the response");
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text
        .split_once("\r\n\r\n")
        .unwrap_or_else(|| panic!("not a complete response: {text:?}"));
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or_else(|| panic!("no status in {head:?}"));
    (status, body.to_string())
}

/// The value of an unlabelled sample in an exposition body.
fn sample(body: &str, name: &str) -> f64 {
    for line in body.lines() {
        if let Some(rest) = line.strip_prefix(name) {
            if let Some(v) = rest.strip_prefix(' ') {
                return v.trim().parse().unwrap_or_else(|e| {
                    panic!("{name} is not a number: {line:?}: {e}");
                });
            }
        }
    }
    panic!("no {name} in:\n{body}");
}

#[test]
fn a_running_agent_answers_for_its_own_writer() {
    let probe = short_socket_path().with_extension("probe");
    let dir = tempfile::tempdir().expect("a temporary data directory");
    let agent = {
        let probe = probe.clone();
        Agent::start_with(dir.path(), move |cmd| {
            cmd.arg("--probe-listen")
                .arg(format!("unix:{}", probe.display()));
        })
    };

    // The probe listener binds after the ingest socket `Agent` already
    // waited on; give it a moment instead of racing it.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !probe.exists() {
        assert!(
            Instant::now() < deadline,
            "no probe socket at {} after 10s:\n{}",
            probe.display(),
            agent.stderr_so_far()
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    let (code, body) = get(&probe, "/healthz");
    assert_eq!((code, body.as_str()), (200, "alive"));
    let (code, body) = get(&probe, "/readyz");
    assert_eq!((code, body.as_str()), (200, "ready"));

    // `logpress_writer_progress_total` only rises when a marker completes a
    // round trip through the writer thread, so a non-zero value here means
    // this process's writer actually turned.
    let deadline = Instant::now() + Duration::from_secs(10);
    let body = loop {
        let (code, body) = get(&probe, "/metrics");
        assert_eq!(code, 200, "{body}");
        if sample(&body, "logpress_writer_progress_total") > 0.0 {
            break body;
        }
        assert!(
            Instant::now() < deadline,
            "the writer never completed a round trip:\n{body}\n{}",
            agent.stderr_so_far()
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(
        sample(&body, "logpress_writer_progress_age_seconds") < 5.0,
        "a turning writer reported a stale age:\n{body}"
    );
    // `statvfs` on the data directory, the one non-atomic number here. The
    // test machine has free space, so zero would mean the call is wrong, not
    // a full disk.
    assert!(
        sample(&body, "logpress_data_dir_free_bytes") > 0.0,
        "no free space reported for the data directory:\n{body}"
    );
    assert!(
        body.contains("logpress_build_info{version=\""),
        "no build version on the probe:\n{body}"
    );

    // Store figures belong to the query server's `/metrics`; serving them
    // here would put a store read on a surface that must answer even when
    // the store can't.
    assert!(
        !body.contains("logpress_store_events"),
        "the probe is reading the store:\n{body}"
    );

    let (code, body) = get(&probe, "/v1/query");
    assert_eq!(code, 404, "{body}");

    drop(agent);
    let _ = std::fs::remove_file(&probe);
}

/// Checked via the startup log, not by probing a path: an unprobed path
/// would look unbound whether or not the feature exists.
#[test]
fn nothing_is_bound_without_the_flag() {
    let dir = tempfile::tempdir().expect("a temporary data directory");
    let agent = Agent::start_with(dir.path(), |cmd| {
        cmd.env("LOGPRESS_LOG", "info");
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let log = agent.stderr_so_far();
        if log.contains("data dir ") {
            assert!(
                !log.contains("probe on "),
                "a probe listener was bound without --probe-listen:\n{log}"
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the agent never finished starting:\n{log}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(agent);
}
