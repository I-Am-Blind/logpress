//! Pins the two numbers behind the compression ratio `docs/BENCHMARKS.md`
//! publishes: the ingested file's bytes (`ingest-file`'s output) over the
//! data directory's bytes (`stats`'s `db_bytes`).
//!
//! Neither number is obvious from the code that produces it: `ingest-file`
//! counts records instead of calling `stat`, and `stats` reads a directory
//! instead of summing the sizes it reports elsewhere.

mod common;

use serde_json::Value;
use std::path::{Path, PathBuf};

/// A log with a mix of record shapes and an exactly known size on disk.
fn write_sample_log(dir: &Path) -> PathBuf {
    let path = dir.join("sample.log");
    let mut out = String::with_capacity(1 << 18);
    for i in 0..2000u32 {
        let sec = (i / 40) % 60;
        match i % 3 {
            0 => out.push_str(&format!(
                "2023-11-14T22:13:{sec:02}.{:03}Z INFO  api served /v2/items in {} ms\n",
                i % 1000,
                3 + i % 97
            )),
            1 => out.push_str(&format!(
                "2023-11-14T22:13:{sec:02}.{:03}Z WARN  worker retrying job {} attempt {}\n",
                i % 1000,
                i,
                i % 4
            )),
            // A continuation line folds two lines into one record, so
            // `raw_bytes` must count both terminators.
            _ => out.push_str(&format!(
                "2023-11-14T22:13:{sec:02}.{:03}Z ERROR volume detach failed for {}\n\
                 \tat org.example.Volume.detach(Volume.java:{})\n",
                i % 1000,
                i % 40,
                100 + i % 900
            )),
        }
    }
    std::fs::write(&path, out).unwrap();
    path
}

/// The bytes `ingest-file` reports, out of the line it prints.
fn printed_raw_bytes(stdout: &str) -> u64 {
    stdout
        .split(" raw bytes)")
        .next()
        .and_then(|h| h.rsplit('(').next())
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("could not read raw bytes out of {stdout:?}"))
}

fn ingest(data: &Path, log: &Path) -> String {
    let out = common::logpress()
        .arg("--data")
        .arg(data)
        .arg("ingest-file")
        .arg(log)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "ingest-file failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stats_json(data: &Path) -> Value {
    let out = common::logpress()
        .arg("--data")
        .arg(data)
        .arg("stats")
        .arg("--json")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stats failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

/// `ingest-file` builds this count from `record.len() + 1` per record, not
/// from `stat`, so the two agreeing is a property of how continuation lines
/// fold, not a given.
#[test]
fn ingest_file_reports_the_bytes_the_file_holds() {
    let dir = tempfile::tempdir().unwrap();
    let log = write_sample_log(dir.path());
    let data = dir.path().join("data");

    let printed = printed_raw_bytes(&ingest(&data, &log));
    let on_disk = std::fs::metadata(&log).unwrap().len();
    assert_eq!(
        printed, on_disk,
        "ingest-file reported {printed} raw bytes for a {on_disk}-byte file; \
         the published ratio divides this number"
    );
}

/// Not fixed: the reader would need to report bytes consumed instead of
/// records their own length, for one byte in 1.6 GB.
#[test]
fn a_file_with_no_final_newline_is_over_counted_by_exactly_one() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("no-newline.log");
    std::fs::write(
        &log,
        "2023-11-14T22:13:01.000Z INFO one line, no terminator",
    )
    .unwrap();
    let data = dir.path().join("data");

    let printed = printed_raw_bytes(&ingest(&data, &log));
    let on_disk = std::fs::metadata(&log).unwrap().len();
    assert_eq!(printed, on_disk + 1);
}

/// Every regular file at the top of the data directory, summed.
fn walk_bytes(data: &Path) -> u64 {
    std::fs::read_dir(data)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter_map(|e| e.metadata().ok())
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .sum()
}

/// Includes the `-wal` and `-shm` SQLite files beside each database, and the
/// lock, not just the `.db` files.
#[test]
fn stats_on_disk_is_every_file_in_the_data_directory() {
    let dir = tempfile::tempdir().unwrap();
    let log = write_sample_log(dir.path());
    let data = dir.path().join("data");
    ingest(&data, &log);

    // Read once first: the first read creates a `-shm` per database, so the
    // byte count only settles from the second read on.
    stats_json(&data);
    let walked = walk_bytes(&data);
    let reported = stats_json(&data)["db_bytes"].as_u64().unwrap();
    assert_eq!(
        reported, walked,
        "`on disk` is the denominator of the published compression ratio and \
         must stay equal to what a directory walk sums"
    );

    // Confirms the -shm files are actually present in the walk, not just
    // assumed.
    let shm = std::fs::read_dir(&data)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with("-shm"))
        .count();
    assert!(
        shm > 0,
        "expected SQLite -shm files to be part of `on disk`"
    );
}

/// A `-shm` is SQLite's WAL index: created on the first connection, 32 KiB
/// per database, and not removed when a read-only connection closes.
#[test]
fn the_first_read_of_a_store_grows_it_and_later_ones_do_not() {
    let dir = tempfile::tempdir().unwrap();
    let log = write_sample_log(dir.path());
    let data = dir.path().join("data");
    ingest(&data, &log);

    let cold = walk_bytes(&data);
    stats_json(&data);
    let warm = walk_bytes(&data);
    stats_json(&data);
    let settled = walk_bytes(&data);

    assert!(
        warm > cold,
        "expected the first read to leave SQLite scratch behind: {cold} -> {warm}"
    );
    assert_eq!(warm, settled, "a second read should add nothing");
}
