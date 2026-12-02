//! Tests `common::stats`, which nearly every file in `tests/` uses to read
//! what the store holds.
//!
//! A day file is created by opening `logs-YYYYMMDD.db` and only then
//! applying its schema, so for a moment it is a valid SQLite database with
//! no `blocks` table. A reader hitting that window sees `Error: no such
//! table: blocks`, not a broken store. These tests pin that: a store still
//! being created is waited out, and a genuinely broken one is still
//! reported.

mod common;

use common::{logpress, stats, stats_within, Agent};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A running agent holding `n` stored events, ingested over OTLP.
///
/// Stamped a minute into the past, so the store can't gain events after the
/// count is taken.
fn agent_holding(dir: &Path, n: usize) -> Agent {
    let otlp = common::short_socket_path().with_extension("otlp");
    let _ = std::fs::remove_file(&otlp);
    let agent = Agent::start_with(dir, |c| {
        c.arg("--otlp-listen")
            .arg(format!("unix:{}", otlp.display()));
    });
    let base = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("the clock is after 1970")
        .as_nanos() as u64
        - 60_000_000_000;
    let records: Vec<serde_json::Value> = (0..n)
        .map(|i| {
            let ts = (base + i as u64 * 1_000_000).to_string();
            serde_json::json!({
                "timeUnixNano": ts,
                "observedTimeUnixNano": ts,
                "severityNumber": 9,
                "body": {"stringValue": format!("worker handled task {i} in {} ms", i % 97)},
            })
        })
        .collect();
    let export = serde_json::json!({"resourceLogs": [{
        "resource": {"attributes": [
            {"key": "service.name", "value": {"stringValue": "checkout"}}
        ]},
        "scopeLogs": [{"scope": {"name": "app"}, "logRecords": records}],
    }]});
    common::post_otlp_logs(&otlp, &export.to_string());
    common::wait_for_events(
        dir,
        n as u64,
        Duration::from_secs(30),
        "the harness corpus never reached the store",
    );
    let _ = std::fs::remove_file(&otlp);
    agent
}

/// The one day file in a data directory.
fn day_file(dir: &Path) -> PathBuf {
    let mut days: Vec<PathBuf> = std::fs::read_dir(dir)
        .expect("list the data directory")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("logs-") && n.ends_with(".db"))
        })
        .collect();
    days.sort();
    assert_eq!(days.len(), 1, "expected exactly one day file, got {days:?}");
    days.remove(0)
}

/// A store written by a process that has already exited cleanly.
fn ingested_store(dir: &Path, lines: usize) -> PathBuf {
    let log = dir.join("harness.log");
    let text: String = (0..lines)
        .map(|i| format!("INFO svc.worker handled task {i} in {} ms\n", i % 97))
        .collect();
    std::fs::write(&log, text).expect("write the sample log");
    let data = dir.join("data");
    let out = logpress()
        .arg("--data")
        .arg(&data)
        .arg("ingest-file")
        .arg(&log)
        .output()
        .expect("ingest the sample log");
    assert!(
        out.status.success(),
        "ingest failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    data
}

/// A day file in the state the writer leaves it in between creating it and
/// creating its tables: the pragmas are set, the schema is not there yet.
fn half_created_day_file(data: &Path) -> PathBuf {
    // A stamp no ingest in this tree produces, so it can only be this file.
    let path = data.join("logs-29991231.db");
    let conn = rusqlite::Connection::open(&path).expect("create the day file");
    conn.execute_batch("PRAGMA auto_vacuum=INCREMENTAL;\nPRAGMA journal_mode=WAL;\n")
        .expect("set the pragmas a day file is created with");
    path
}

fn panic_message(err: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = err.downcast_ref::<String>() {
        return s.clone();
    }
    if let Some(s) = err.downcast_ref::<&str>() {
        return (*s).to_string();
    }
    "a panic carrying no message".to_string()
}

/// SQLite recovers a write-ahead log when the database is next opened, even
/// read-only, so a killed agent's uncheckpointed writes are still readable.
///
/// The second half is the control: move the write-ahead file aside and the
/// events disappear with it, confirming they were only ever there.
#[test]
fn a_killed_agents_write_ahead_file_is_still_read() {
    const EVENTS: usize = 400;
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let mut agent = agent_holding(&data, EVENTS);
    agent.kill();

    let day = day_file(&data);
    let wal = day.with_extension("db-wal");
    let shm = day.with_extension("db-shm");

    assert_eq!(
        stats(&data)["events"].as_u64().unwrap(),
        EVENTS as u64,
        "a killed agent's stored events were not readable"
    );

    std::fs::rename(&wal, data.join("stashed-wal")).expect("move the write-ahead file aside");
    std::fs::rename(&shm, data.join("stashed-shm")).expect("move the shared-memory file aside");
    assert_eq!(
        stats_within(&data, Duration::from_millis(200))["events"]
            .as_u64()
            .unwrap(),
        0,
        "the events survived losing the write-ahead file, so the first half of \
         this test was not reading one"
    );
}

/// The failing read is real: the file opens but has no `blocks` table yet,
/// and is healthy a moment later.
#[test]
fn a_day_file_that_is_still_being_created_is_waited_out() {
    const LINES: usize = 500;
    let dir = tempfile::tempdir().unwrap();
    let data = ingested_store(dir.path(), LINES);
    let half = half_created_day_file(&data);

    // What the writer does next, a little later than a reader can look.
    let finish = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(250));
        let conn = rusqlite::Connection::open(&half).expect("reopen the day file");
        conn.execute_batch(
            "CREATE TABLE blocks(
                 id           INTEGER PRIMARY KEY AUTOINCREMENT,
                 n_events     INTEGER NOT NULL,
                 raw_bytes    INTEGER NOT NULL,
                 stored_bytes INTEGER NOT NULL
             );",
        )
        .expect("create the table the writer creates first");
    });

    assert_eq!(
        stats(&data)["events"].as_u64().unwrap(),
        LINES as u64,
        "the harness did not wait out a day file that was still being created"
    );
    finish.join().expect("the writer thread");
}

/// The panic this test triggers is printed by the test run; that's the
/// message under test, not a failure.
#[test]
fn a_day_file_that_never_gains_its_tables_is_named() {
    let dir = tempfile::tempdir().unwrap();
    let data = ingested_store(dir.path(), 100);
    half_created_day_file(&data);

    let broken = data.clone();
    let err = std::panic::catch_unwind(|| stats_within(&broken, Duration::from_millis(200)))
        .expect_err("a day file that never gains its tables must fail the test that reads it");
    let msg = panic_message(&err);
    assert!(
        msg.contains("no such table"),
        "the message does not quote what the store said: {msg}"
    );
    assert!(
        msg.contains("logs-29991231.db"),
        "the message does not name the file that could not be read: {msg}"
    );
}

/// Checks `NO_PROGRESS_MAX < WAIT_CEILING < HARNESS_KILL`, where
/// `HARNESS_KILL` must match what `.config/nextest.toml` actually says.
///
/// Reads the config instead of restating it, so the failure is "these two
/// numbers disagree," not a second copy to keep up to date.
#[test]
fn the_wait_budgets_are_sized_under_what_the_harness_allows() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.config/nextest.toml");
    let text =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    let cfg: toml::Value = toml::from_str(&text).expect("nextest.toml is not valid TOML");

    let slow = &cfg["profile"]["default"]["slow-timeout"];
    let period = slow["period"].as_str().expect("slow-timeout.period");
    let periods = slow["terminate-after"]
        .as_integer()
        .expect("slow-timeout.terminate-after");
    let secs: u64 = period
        .strip_suffix('s')
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("slow-timeout.period is {period:?}, which is not N seconds"));
    let kill = Duration::from_secs(secs * periods as u64);

    assert_eq!(
        kill,
        common::HARNESS_KILL,
        "nextest terminates a test after {period} x {periods} = {kill:?}, but \
         common::HARNESS_KILL says {:?}",
        common::HARNESS_KILL
    );

    // `profile.ci` inherits from `profile.default`; an override here would
    // give CI a different kill time than local runs.
    assert!(
        cfg["profile"]["ci"].get("slow-timeout").is_none(),
        "profile.ci overrides slow-timeout, so the budgets are sized against \
         the wrong number in the profile that runs unattended"
    );

    assert!(
        common::NO_PROGRESS_MAX < common::WAIT_CEILING,
        "a no-progress budget of {:?} is not under the {:?} ceiling, so a wait \
         that never moves would fail with the ceiling's message instead of the \
         stall's",
        common::NO_PROGRESS_MAX,
        common::WAIT_CEILING
    );
    assert!(
        common::WAIT_CEILING < kill,
        "a {:?} ceiling is not under the harness's {kill:?}, so it can never fire",
        common::WAIT_CEILING
    );
}
