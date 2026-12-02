//! Compaction: many small blocks in, one full block out, same events.
//!
//! A merge that drops an event or re-renders a line against the wrong
//! template is the real risk; a no-op merge already shows up in the stats.
//! Every assertion here checks content first, bytes second.

mod common;

use common::{logpress, Agent};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Distinct lines, in a shape the miner will template.
fn sample(n: usize) -> Vec<String> {
    (0..n)
        .map(|i| {
            format!(
                "2026-08-19 10:{:02}:{:02},000 INFO [worker-{}] Handler: finished request {} in {}ms",
                i / 60 % 60,
                i % 60,
                i % 4,
                i,
                i % 97
            )
        })
        .collect()
}

/// A config file that turns retention off, written into `dir`.
///
/// `ingest-file` stamps events from a fixed synthetic base (2023-11-14), so
/// every such store looks older than the 30-day default the moment an agent
/// opens it, and would get expired before compaction ever saw it.
fn no_retention(dir: &Path) -> std::path::PathBuf {
    let path = dir.join("logpress.toml");
    std::fs::write(&path, "[retention]\nmax_age_days = 0\n").unwrap();
    path
}

fn query_bodies(dir: &Path) -> Vec<String> {
    let out = logpress()
        .arg("--data")
        .arg(dir)
        .arg("query")
        .arg("--since")
        .arg("2000-01-01T00:00:00Z")
        .arg("--limit")
        .arg("1000000")
        .arg("--json")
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
        .map(|l| {
            let v: serde_json::Value = serde_json::from_str(l).expect("valid JSON");
            v["body"].as_str().expect("a string body").to_string()
        })
        .collect()
}

/// Ingest with a tiny block size so the store fills with small blocks, then run
/// compaction and check nothing changed but the byte count.
#[test]
fn compaction_preserves_every_event_and_stores_fewer_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("sample.log");
    let lines = sample(2000);
    std::fs::write(&log, lines.join("\n") + "\n").unwrap();

    // 100 events per block over 2,000 lines is 20 blocks, each paying a full
    // block's fixed overhead.
    let out = logpress()
        .arg("--data")
        .arg(dir.path())
        .arg("ingest-file")
        .arg(&log)
        .env("LOGPRESS_BLOCK_EVENTS", "100")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "ingest failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let before = common::stats(dir.path());
    assert_eq!(
        before["blocks"].as_u64().unwrap(),
        20,
        "expected 20 small blocks"
    );
    let bodies_before = query_bodies(dir.path());
    assert_eq!(bodies_before.len(), 2000);

    // A block size 20x larger makes every existing block a candidate, and a
    // one-second interval means the first tick compacts.
    let cfg = no_retention(dir.path());
    let mut agent = common::Agent::start_with(dir.path(), |cmd| {
        cmd.arg("--config")
            .arg(&cfg)
            .env("LOGPRESS_BLOCK_EVENTS", "2000")
            .env("LOGPRESS_COMPACTION_CHECK_INTERVAL_SECS", "1")
            .env("LOGPRESS_COMPACTION_MAX_BLOCKS_PER_PASS", "32");
    });

    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let mut after = before.clone();
    while std::time::Instant::now() < deadline {
        after = common::stats(dir.path());
        if after["blocks"].as_u64().unwrap() < 20 {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    agent.kill();

    let blocks_after = after["blocks"].as_u64().unwrap();
    assert!(
        blocks_after < 20,
        "compaction never ran: still {blocks_after} blocks"
    );

    // Content first: same events, same order, byte for byte.
    let bodies_after = query_bodies(dir.path());
    assert_eq!(
        bodies_after.len(),
        2000,
        "compaction changed the event count"
    );
    assert_eq!(
        bodies_after, bodies_before,
        "compaction changed at least one line"
    );

    // Then the actual savings: stored bytes.
    let (b, a) = (
        before["stored_bytes"].as_u64().unwrap(),
        after["stored_bytes"].as_u64().unwrap(),
    );
    assert!(a < b, "compaction did not reduce stored bytes: {b} -> {a}");
    eprintln!("compaction: 20 blocks {b} bytes -> {blocks_after} blocks {a} bytes");
}

#[test]
fn compaction_can_be_turned_off() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("sample.log");
    std::fs::write(&log, sample(600).join("\n") + "\n").unwrap();

    let out = logpress()
        .arg("--data")
        .arg(dir.path())
        .arg("ingest-file")
        .arg(&log)
        .env("LOGPRESS_BLOCK_EVENTS", "100")
        .output()
        .unwrap();
    assert!(out.status.success());
    let before = common::stats(dir.path())["blocks"].as_u64().unwrap();
    assert_eq!(before, 6);

    let cfg = no_retention(dir.path());
    let mut agent = common::Agent::start_with(dir.path(), |cmd| {
        cmd.arg("--config")
            .arg(&cfg)
            .env("LOGPRESS_BLOCK_EVENTS", "2000")
            .env("LOGPRESS_COMPACTION_ENABLED", "false")
            .env("LOGPRESS_COMPACTION_CHECK_INTERVAL_SECS", "1");
    });
    std::thread::sleep(Duration::from_secs(3));
    agent.kill();

    assert_eq!(
        common::stats(dir.path())["blocks"].as_u64().unwrap(),
        before,
        "compaction ran despite being disabled"
    );
}

/// One OTLP/JSON export of `bodies`, a millisecond apart from `base_ns`.
///
/// JSON, not protobuf: this file is about compaction, not the wire format,
/// and a second protobuf encoder here would be a second copy to keep in
/// step with `otlp.rs`'s.
fn otlp_json(service: &str, bodies: &[String], base_ns: u64) -> Vec<u8> {
    let records: Vec<serde_json::Value> = bodies
        .iter()
        .enumerate()
        .map(|(i, b)| {
            let ts = (base_ns + i as u64 * 1_000_000).to_string();
            serde_json::json!({
                "timeUnixNano": ts,
                "observedTimeUnixNano": ts,
                "severityNumber": 9,
                "body": {"stringValue": b},
            })
        })
        .collect();
    serde_json::to_vec(&serde_json::json!({
        "resourceLogs": [{
            "resource": {"attributes": [
                {"key": "service.name", "value": {"stringValue": service}}
            ]},
            "scopeLogs": [{"scope": {"name": "t"}, "logRecords": records}],
        }]
    }))
    .unwrap()
}

/// POST one export and insist on the 200 that means it is durable.
fn post_logs(sock: &Path, body: &[u8]) {
    use std::io::{Read, Write};
    let mut s = std::os::unix::net::UnixStream::connect(sock).expect("connect to the OTLP socket");
    s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let head = format!(
        "POST /v1/logs HTTP/1.1\r\nHost: t\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes()).unwrap();
    s.write_all(body).unwrap();
    s.flush().unwrap();
    let mut buf = [0u8; 1024];
    let n = s.read(&mut buf).unwrap();
    let head = String::from_utf8_lossy(&buf[..n]).to_string();
    assert!(head.starts_with("HTTP/1.1 200"), "export refused: {head}");
}

/// An agent with an OTLP listener, and the socket to post to.
fn otlp_agent(dir: &Path, customise: impl FnOnce(&mut std::process::Command)) -> (Agent, PathBuf) {
    let sock = common::short_socket_path();
    let _ = std::fs::remove_file(&sock);
    let spec = format!("unix:{}", sock.display());
    let agent = common::Agent::start_with(dir, |cmd| {
        cmd.arg("--otlp-listen").arg(&spec);
        customise(cmd);
    });
    for i in 0..400 {
        if std::os::unix::net::UnixStream::connect(&sock).is_ok() {
            return (agent, sock);
        }
        assert!(
            i < 399,
            "OTLP socket never accepted:\n{}",
            agent.stderr_so_far()
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    unreachable!()
}

/// Compaction running while records keep arriving, the only way it runs in
/// production: a merge landing between two seals of the live block risks
/// both the merged block and the blocks it replaced ending up stored.
///
/// Driven by the agent's own log, not by sleeping.
#[test]
fn compaction_while_ingest_continues_stores_every_event_once() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = no_retention(dir.path());
    let (mut agent, sock) = otlp_agent(dir.path(), |cmd| {
        cmd.arg("--config")
            .arg(&cfg)
            // Small blocks sealed on age, all merge candidates: the realtime
            // profile's shape, reached in a second.
            .env("LOGPRESS_BLOCK_EVENTS", "2000")
            .env("LOGPRESS_BLOCK_MAX_AGE_MS", "100")
            .env("LOGPRESS_COMPACTION_MIN_BLOCK_EVENTS", "1000")
            .env("LOGPRESS_COMPACTION_CHECK_INTERVAL_SECS", "1")
            .env("LOGPRESS_LOG", "info");
    });

    // Days apart, so the writer moves from one day file to the next while
    // compaction works on the ones behind it.
    const DAY: u64 = 86_400_000_000_000;
    let base = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64
        - 20 * DAY;

    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    let mut posted = 0u64;
    let mut round = 0u64;
    // Keep posting until compaction has run twice; the first merge changes
    // the block ids the second works from.
    while agent.stderr_so_far().matches("compaction merged").count() < 2 {
        assert!(
            std::time::Instant::now() < deadline,
            "compaction never ran while ingest continued:\n{}",
            agent.stderr_so_far()
        );
        let bodies: Vec<String> = (0..100)
            .map(|i| {
                format!(
                    "handler finished request {} in {}ms",
                    round * 100 + i,
                    i % 97
                )
            })
            .collect();
        post_logs(
            &sock,
            &otlp_json("checkout", &bodies, base + round * (DAY / 50)),
        );
        posted += bodies.len() as u64;
        round += 1;
        std::thread::sleep(Duration::from_millis(40));
    }
    // SIGTERM, not kill: the shutdown path seals the open block, so
    // "what was posted" and "what is stored" are comparable.
    agent.stop();
    let _ = std::fs::remove_file(&sock);

    let after = common::stats(dir.path());
    assert_eq!(
        after["events"].as_u64().unwrap(),
        posted,
        "the store holds {} events for the {posted} that were posted, in {} blocks",
        after["events"],
        after["blocks"]
    );
}

/// A merge re-stores data this store already stored, so it must mint
/// nothing. A raw line is one whose cluster hadn't yet reached
/// `mining.min_matches`; replaying it through the miner during a merge is
/// exactly the second sighting that promotes it.
///
/// Posts instead of using `ingest-file`, because the merge has to happen in
/// the process that did the ingest: a provisional cluster lives only in
/// memory, so a fresh agent opening someone else's store starts every count
/// at zero and the bug can't reproduce across a restart.
#[test]
fn a_merge_mints_no_template_and_no_key() {
    /// A line in a shape nothing else shares. Spelled without digits so the
    /// mask cannot collapse two of them onto one shape.
    fn one_off(i: usize) -> String {
        let c = |n: usize| (b'a' + (n % 26) as u8) as char;
        let tag = format!("{}{}{}", c(i / 676), c(i / 26), c(i));
        (0..3 + i % 7)
            .map(|w| format!("{tag}{}", c(w)))
            .collect::<Vec<_>>()
            .join(" ")
    }

    let dir = tempfile::tempdir().unwrap();
    let cfg = no_retention(dir.path());
    let (mut agent, sock) = otlp_agent(dir.path(), |cmd| {
        cmd.arg("--config")
            .arg(&cfg)
            .env("LOGPRESS_BLOCK_EVENTS", "20000")
            .env("LOGPRESS_BLOCK_MAX_AGE_MS", "60")
            .env("LOGPRESS_COMPACTION_MIN_BLOCK_EVENTS", "1000")
            .env("LOGPRESS_COMPACTION_MAX_BLOCKS_PER_PASS", "32")
            // Longer than the posting below takes: the counts must be read
            // between the last seal and the first merge.
            .env("LOGPRESS_COMPACTION_CHECK_INTERVAL_SECS", "6")
            .env("LOGPRESS_LOG", "info");
    });

    // One day, so every block is a candidate in the same file, and one round
    // per block so the store fills with blocks small enough to merge.
    let base = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64
        - 86_400_000_000_000;
    const ROUNDS: u64 = 20;
    const PER_ROUND: u64 = 100;
    for round in 0..ROUNDS {
        let bodies: Vec<String> = (0..PER_ROUND)
            .map(|i| {
                let n = round * PER_ROUND + i;
                match n % 2 {
                    0 => format!("handler finished request {n} in {}ms", n % 97),
                    _ => one_off(n as usize),
                }
            })
            .collect();
        post_logs(
            &sock,
            &otlp_json("checkout", &bodies, base + round * 200_000_000),
        );
        std::thread::sleep(Duration::from_millis(80));
    }
    let posted = ROUNDS * PER_ROUND;

    let before = common::wait_for_events(
        dir.path(),
        posted,
        Duration::from_secs(30),
        "the posted events never all sealed",
    );
    // Vacuity guards: a small registry proves the one-off lines are stored
    // raw, and merging needs at least two blocks.
    assert!(
        before["templates"].as_u64().unwrap() < 50,
        "the one-off lines were templated, so nothing reaches the path: {}",
        before["templates"]
    );
    assert!(
        before["blocks"].as_u64().unwrap() >= 2,
        "nothing to merge: {} block(s)",
        before["blocks"]
    );

    let merges_before = agent.stderr_so_far().matches("compaction merged").count();
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while agent.stderr_so_far().matches("compaction merged").count() == merges_before {
        assert!(
            std::time::Instant::now() < deadline,
            "compaction never ran after ingest stopped:\n{}",
            agent.stderr_so_far()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    let after = common::stats(dir.path());
    agent.stop();
    let _ = std::fs::remove_file(&sock);

    assert_eq!(
        after["events"], before["events"],
        "the merge changed the event count"
    );
    assert_eq!(
        after["templates"], before["templates"],
        "the merge minted templates: {} -> {}",
        before["templates"], after["templates"]
    );
    assert_eq!(
        after["attr_keys"], before["attr_keys"],
        "the merge minted attribute keys: {} -> {}",
        before["attr_keys"], after["attr_keys"]
    );
}
