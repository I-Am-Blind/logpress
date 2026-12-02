//! `logpress query`: can what was stored be read back, exactly?
//!
//! Drives the shipped binary twice: once to ingest, once, in a fresh process,
//! to query. That proves a later process can read back what was stored, not
//! just that the codec round-trips in memory.

mod common;

use std::path::{Path, PathBuf};

/// Log lines with mixed severities and a substring with a known match count,
/// for the filters to select against.
fn write_sample_log(dir: &Path) -> (PathBuf, Vec<String>) {
    let path = dir.join("q.log");
    let mut lines = Vec::new();
    for i in 0..4000u32 {
        let sev = match i % 10 {
            0 => "ERROR",
            1 | 2 => "WARN",
            _ => "INFO",
        };
        lines.push(format!(
            "2023-11-14T22:13:{:02}.{:03}Z {sev} svc.worker [req-{:08x}] handled task {} in {}.{:03}ms",
            (i / 100) % 60,
            i % 1000,
            i / 4,
            i,
            i % 97,
            i % 1000
        ));
    }
    std::fs::write(&path, format!("{}\n", lines.join("\n"))).unwrap();
    (path, lines)
}

fn run(args: &[&str]) -> (String, String) {
    let out = common::logpress()
        .args(args)
        .output()
        .expect("running logpress");
    assert!(
        out.status.success(),
        "logpress {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    (
        String::from_utf8_lossy(&out.stdout).into(),
        String::from_utf8_lossy(&out.stderr).into(),
    )
}

fn bodies(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str::<serde_json::Value>(l).expect("json line"))
        // `--json` with an aggregate appends one `_summary` object after the
        // rows; skip it by key.
        .filter(|v| v.get("_summary").is_none())
        .map(|v| v["body"].as_str().expect("body is a string").to_string())
        .collect()
}

/// Read back by a process that did not write it: everything that went in
/// comes back out, in order, byte for byte.
#[test]
fn everything_stored_comes_back_identical() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let (log, want) = write_sample_log(dir.path());

    run(&[
        "--data",
        data.to_str().unwrap(),
        "ingest-file",
        log.to_str().unwrap(),
    ]);
    let (stdout, _) = run(&[
        "--data",
        data.to_str().unwrap(),
        "query",
        "--since",
        "2000-01-01T00:00:00Z",
        "--limit",
        "100000",
        "--json",
    ]);
    let got = bodies(&stdout);
    assert_eq!(got.len(), want.len(), "wrong number of events came back");
    assert_eq!(got, want, "a line did not survive the store");
}

#[test]
fn filters_select_and_the_limit_stops_early() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let (log, want) = write_sample_log(dir.path());
    run(&[
        "--data",
        data.to_str().unwrap(),
        "ingest-file",
        log.to_str().unwrap(),
    ]);

    let base = |extra: &[&str]| -> Vec<String> {
        let mut args = vec![
            "--data",
            data.to_str().unwrap(),
            "query",
            "--since",
            "2000-01-01T00:00:00Z",
            "--limit",
            "100000",
            "--json",
        ];
        args.extend_from_slice(extra);
        bodies(&run(&args).0)
    };

    // A substring selects exactly the lines that contain it.
    let needle = "handled task 137 ";
    let got = base(&["--contains", needle]);
    let expect: Vec<&String> = want.iter().filter(|l| l.contains(needle)).collect();
    assert!(!expect.is_empty(), "the test needle matches nothing");
    assert_eq!(
        got.len(),
        expect.len(),
        "--contains selected the wrong count"
    );
    assert!(got.iter().all(|l| l.contains(needle)));

    // The limit caps output and is not merely a truncation of a full scan:
    // --explain must show fewer events scanned than the corpus holds.
    let (stdout, stderr) = run(&[
        "--data",
        data.to_str().unwrap(),
        "query",
        "--since",
        "2000-01-01T00:00:00Z",
        "--limit",
        "10",
        "--json",
        "--explain",
    ]);
    assert_eq!(bodies(&stdout).len(), 10, "--limit did not cap the output");
    assert!(
        stderr.contains("10 matched"),
        "--explain did not report the match count: {stderr}"
    );

    // A service that was never ingested selects nothing.
    assert!(base(&["--service", "nonesuch"]).is_empty());
}

/// Blocks decode on several threads and are consumed in timestamp order, so
/// the ordering has to survive the concurrency; the block size is shrunk here
/// to force the multi-block path.
#[test]
fn many_blocks_decoded_in_parallel_stay_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let (log, want) = write_sample_log(dir.path());

    run(&[
        "--data",
        data.to_str().unwrap(),
        "ingest-file",
        log.to_str().unwrap(),
        "--max-events",
        "250",
    ]);
    let (stdout, stderr) = run(&[
        "--data",
        data.to_str().unwrap(),
        "query",
        "--since",
        "2000-01-01T00:00:00Z",
        "--limit",
        "100000",
        "--json",
        "--explain",
    ]);
    assert!(
        !stderr.contains("scanned 1 blocks"),
        "the test did not actually produce several blocks: {stderr}"
    );
    let got = bodies(&stdout);
    assert_eq!(got.len(), want.len());
    assert_eq!(
        got, want,
        "parallel decode changed the order or the content"
    );
}

/// A window that runs backwards is refused with a message, not answered as
/// an empty result.
#[test]
fn a_window_that_runs_backwards_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let (log, _) = write_sample_log(dir.path());
    run(&[
        "--data",
        data.to_str().unwrap(),
        "ingest-file",
        log.to_str().unwrap(),
    ]);

    let out = common::logpress()
        .arg("--data")
        .arg(&data)
        .args(["query", "--since", "2h", "--until", "3h"])
        .output()
        .expect("run query");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "a backwards window must fail, got: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        stderr.contains("--until is before --since"),
        "wrong message: {stderr}"
    );
}

/// Every spelling of one instant (`Z`, `+02:00`, `-08:00`, no offset at all)
/// must select the same rows: see `util::time::parse_rfc3339`.
///
/// `ingest-file` restamps records from a fixed base, so the window below is in
/// the store's synthetic time, not the times written in the file.
#[test]
fn a_window_with_a_zone_offset_names_the_same_instants_as_one_in_utc() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let (log, _) = write_sample_log(dir.path());
    run(&[
        "--data",
        data.to_str().unwrap(),
        "ingest-file",
        log.to_str().unwrap(),
    ]);

    let rows = |since: &str, until: &str| -> Vec<String> {
        bodies(
            &run(&[
                "--data",
                data.to_str().unwrap(),
                "query",
                "--since",
                since,
                "--until",
                until,
                "--limit",
                "100000",
                "--json",
            ])
            .0,
        )
    };

    let utc = rows("2023-11-14T22:13:21.000Z", "2023-11-14T22:13:22.000Z");
    assert!(
        !utc.is_empty(),
        "the fixture no longer covers the window this test is about"
    );

    // 00:13 two hours east and 14:13 eight hours west are both 22:13 UTC, and
    // so is a bare timestamp with no offset: see `util::time::parse_rfc3339`.
    for (since, until) in [
        (
            "2023-11-15T00:13:21.000+02:00",
            "2023-11-15T00:13:22.000+02:00",
        ),
        (
            "2023-11-15T00:13:21.000+0200",
            "2023-11-15T00:13:22.000+0200",
        ),
        (
            "2023-11-14T14:13:21.000-08:00",
            "2023-11-14T14:13:22.000-08:00",
        ),
        ("2023-11-14T22:13:21.000", "2023-11-14T22:13:22.000"),
    ] {
        assert_eq!(rows(since, until), utc, "{since} .. {until}");
    }

    // The offset has to be doing the work: read as UTC, these same digits
    // land two hours past the whole store.
    assert!(
        rows("2023-11-15T00:13:21.000Z", "2023-11-15T00:13:22.000Z").is_empty(),
        "a +02:00 window and the same digits read as UTC cannot both be right"
    );
}

/// A timestamp tail that is not a valid zone offset is refused, and the
/// refusal quotes what was typed.
#[test]
fn a_time_whose_zone_is_not_a_zone_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let (log, _) = write_sample_log(dir.path());
    run(&[
        "--data",
        data.to_str().unwrap(),
        "ingest-file",
        log.to_str().unwrap(),
    ]);

    for bad in [
        "2023-11-14T22:13:21+25:00",
        "2023-11-14T22:13:21+02:60",
        "2023-11-14T22:13:21+02",
        "2023-11-14T22:13:21Zulu",
        "2023-11-14T22:13:21.000 and then some",
    ] {
        let out = common::logpress()
            .arg("--data")
            .arg(&data)
            .args(["query", "--since", bad, "--json"])
            .output()
            .expect("run query");
        assert!(
            !out.status.success(),
            "{bad:?} must be refused, not answered with: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(bad),
            "the refusal must quote what was typed: {stderr}"
        );
    }
}

#[test]
fn the_time_window_bounds_the_answer() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let (log, want) = write_sample_log(dir.path());
    run(&[
        "--data",
        data.to_str().unwrap(),
        "ingest-file",
        log.to_str().unwrap(),
    ]);

    let all = bodies(
        &run(&[
            "--data",
            data.to_str().unwrap(),
            "query",
            "--since",
            "2000-01-01T00:00:00Z",
            "--limit",
            "100000",
            "--json",
        ])
        .0,
    );
    assert_eq!(all.len(), want.len());

    // A window entirely before the data holds nothing.
    let none = bodies(
        &run(&[
            "--data",
            data.to_str().unwrap(),
            "query",
            "--since",
            "2000-01-01T00:00:00Z",
            "--until",
            "2001-01-01T00:00:00Z",
            "--limit",
            "100000",
            "--json",
        ])
        .0,
    );
    assert!(
        none.is_empty(),
        "a window before the data returned {} events",
        none.len()
    );
}

/// An empty result must say what range the store does hold: "no rows
/// matched" and "wrong window" look identical otherwise.
///
/// `ingest-file` stamps records from a fixed base, which lands them outside
/// the default 24-hour window.
#[test]
fn an_empty_result_says_what_the_store_actually_holds() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let (log, _) = write_sample_log(dir.path());
    run(&[
        "--data",
        data.to_str().unwrap(),
        "ingest-file",
        log.to_str().unwrap(),
    ]);

    // A window that excludes everything.
    let (stdout, stderr) = run(&[
        "--data",
        data.to_str().unwrap(),
        "query",
        "--since",
        "2000-01-01T00:00:00Z",
        "--until",
        "2001-01-01T00:00:00Z",
        "--json",
    ]);
    assert!(bodies(&stdout).is_empty());
    assert!(
        stderr.contains("no events matched") && stderr.contains("2023"),
        "an empty result must name the range the store does hold: {stderr}"
    );
}

/// The predicate pushdown must never change an answer, only how fast it comes
/// back.
///
/// `LOGPRESS_QUERY_PUSHDOWN=0` disables it; the two runs must agree byte for
/// byte. The needles cover a match in template text only, in a variable only,
/// straddling the two, and absent.
#[test]
fn the_pushdown_never_changes_an_answer() {
    let tmp = tempfile::tempdir().unwrap();
    let (log, _lines) = write_sample_log(tmp.path());
    let data = tmp.path().join("store");
    let out = common::logpress()
        .arg("--data")
        .arg(&data)
        .arg("ingest-file")
        .arg(&log)
        // Several blocks, so the multi-block and REPEAT paths are exercised.
        .env("LOGPRESS_BLOCK_EVENTS", "250")
        .output()
        .expect("ingest");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let needles = [
        "handled task",   // template literal only
        "in 42.",         // straddles literal and variable
        "req-000003e8",   // inside a variable only
        "9.999ms",        // a value that may or may not exist
        "zzz-absent-zzz", // absent
        " ",              // degenerate: matches everything
    ];
    let severities = ["0", "13", "17"];

    for needle in needles {
        for sev in severities {
            let args = [
                "--since",
                "2000-01-01T00:00:00Z",
                "--contains",
                needle,
                "--min-severity",
                sev,
                "--limit",
                "100000",
                "--json",
            ];
            let with = common::logpress()
                .arg("--data")
                .arg(&data)
                .arg("query")
                .args(args)
                .output()
                .expect("query with pushdown");
            let without = common::logpress()
                .arg("--data")
                .arg(&data)
                .arg("query")
                .args(args)
                .env("LOGPRESS_QUERY_PUSHDOWN", "0")
                .output()
                .expect("query without pushdown");

            let a = String::from_utf8_lossy(&with.stdout);
            let b = String::from_utf8_lossy(&without.stdout);
            assert_eq!(
                a,
                b,
                "pushdown changed the answer for --contains {needle:?} --min-severity {sev}: \
                 {} lines with it, {} without",
                a.lines().count(),
                b.lines().count()
            );
        }
    }
}

/// `--order desc` must be the ascending answer reversed, exactly, not a
/// second query path with its own idea of what matches.
///
/// The cheap way to get that wrong is reversing the blocks but not the rows
/// inside each one, which returns the newest block read forwards: large
/// timestamps, just not the largest.
#[test]
fn newest_first_is_the_oldest_first_answer_reversed() {
    let tmp = tempfile::tempdir().unwrap();
    let (log, _lines) = write_sample_log(tmp.path());
    let data = tmp.path().join("store");
    let out = common::logpress()
        .arg("--data")
        .arg(&data)
        .arg("ingest-file")
        .arg(&log)
        // Many small blocks, so both the block order and the row order inside
        // them matter; with one block, reversing the blocks is a no-op.
        .env("LOGPRESS_BLOCK_EVENTS", "250")
        .output()
        .expect("ingest");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let q = |args: &[&str]| -> Vec<String> {
        let o = common::logpress()
            .arg("--data")
            .arg(&data)
            .arg("query")
            .arg("--since")
            .arg("2000-01-01T00:00:00Z")
            .args(args)
            .output()
            .expect("query");
        String::from_utf8_lossy(&o.stdout)
            .lines()
            .map(str::to_string)
            .collect()
    };

    // Whole store, both directions.
    let asc = q(&["--limit", "100000"]);
    let mut desc = q(&["--order", "desc", "--limit", "100000"]);
    assert_eq!(
        asc.len(),
        desc.len(),
        "the two orders returned different row counts"
    );
    desc.reverse();
    assert_eq!(
        asc, desc,
        "--order desc is not the ascending answer reversed"
    );

    // And the tail case, which is the reason the flag exists: the newest N
    // must be the last N of the ascending answer, reversed.
    for n in [1usize, 3, 20, 400] {
        let got = q(&["--order", "desc", "--limit", &n.to_string()]);
        let want: Vec<String> = asc.iter().rev().take(n).cloned().collect();
        assert_eq!(
            got, want,
            "--order desc --limit {n} did not return the newest {n}"
        );
    }

    // Filters must compose with it, not be ignored.
    let asc_err = q(&["--min-severity", "17", "--limit", "100000"]);
    let mut desc_err = q(&[
        "--order",
        "desc",
        "--min-severity",
        "17",
        "--limit",
        "100000",
    ]);
    desc_err.reverse();
    assert_eq!(
        asc_err, desc_err,
        "--order desc changed which rows a filter selected"
    );
    assert!(
        !asc_err.is_empty(),
        "the severity filter selected nothing; the test proves nothing"
    );
}

/// A histogram must count every matching row, not merely the ones it built,
/// checked against a full row scan for every filter and page size.
#[test]
fn a_histogram_counts_everything_it_matched_not_everything_it_built() {
    let tmp = tempfile::tempdir().unwrap();
    let (log, _lines) = write_sample_log(tmp.path());
    let data = tmp.path().join("store");
    let out = common::logpress()
        .arg("--data")
        .arg(&data)
        .arg("ingest-file")
        .arg(&log)
        // Several blocks, so the per-block materialisation cap is exercised --
        // it is per block, and a global page limit has to close over it.
        .env("LOGPRESS_BLOCK_EVENTS", "250")
        .output()
        .expect("ingest");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let q = |args: &[&str]| -> (Vec<String>, String) {
        let o = common::logpress()
            .arg("--data")
            .arg(&data)
            .arg("query")
            .arg("--since")
            .arg("2000-01-01T00:00:00Z")
            .args(args)
            .output()
            .expect("query");
        (
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .map(str::to_string)
                .collect(),
            String::from_utf8_lossy(&o.stderr).to_string(),
        )
    };
    let total_from = |err: &str| -> u64 {
        err.lines()
            .find(|l| l.contains("matched across"))
            .and_then(|l| l.split_whitespace().next())
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("no histogram total in:\n{err}"))
    };

    for filter in [
        vec![],
        vec!["--min-severity", "13"],
        vec!["--min-severity", "17"],
        vec!["--contains", "handled task"],
        vec!["--contains", "req-000003e8"],
        vec!["--contains", "zzz-absent-zzz"],
    ] {
        // Ground truth: every matching row, no histogram.
        let mut rows = filter.clone();
        rows.extend(["--limit", "1000000"]);
        let (got, _) = q(&rows);

        // The same filter, with a tiny page. The count must not shrink with it.
        for limit in ["1", "5", "100"] {
            let mut h = filter.clone();
            h.extend(["--histogram", "1s", "--limit", limit]);
            let (shown, err) = q(&h);
            if got.is_empty() {
                assert!(
                    !err.contains("matched across"),
                    "empty result drew a histogram"
                );
                continue;
            }
            assert_eq!(
                total_from(&err) as usize,
                got.len(),
                "filter {filter:?} with --limit {limit}: histogram counted {} of {} rows",
                total_from(&err),
                got.len()
            );
            assert!(
                shown.len() <= limit.parse::<usize>().unwrap(),
                "--limit {limit} printed {} rows",
                shown.len()
            );
            // And the page shown must be the same prefix a row query gives.
            assert_eq!(
                shown,
                got[..shown.len()],
                "the page differs from the row query"
            );
        }
    }
}

/// A body the decoder cannot test (a stacked body, or a non-string one) must
/// not be charted as a match it never verified.
///
/// Both kinds are decoded and kept instead of dropped, which makes them look
/// matched to an aggregate that never builds the row to re-test it. So the
/// chart total and the group total must equal what the same query's rows
/// return, whatever the needle.
#[test]
fn a_body_the_decoder_cannot_test_is_not_counted_as_a_match() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("store");
    let rows = mixed_body_store(&data);
    assert_eq!(rows, 1_000);

    let q = |args: &[&str]| -> (Vec<String>, serde_json::Value) {
        let (out, _) = run(&[
            &[
                "--data",
                data.to_str().unwrap(),
                "query",
                "--since",
                "2000-01-01T00:00:00Z",
                "--json",
            ],
            args,
        ]
        .concat());
        (bodies(&out), summary(&out))
    };

    // Absent, in a third of the rows, and in all of them. The middle case is
    // the one only stacked and opaque bodies answer.
    for (needle, want) in [
        ("zzz-absent-zzz", 0),
        ("OutOfMemoryError", 400),
        ("svc", 1_000),
    ] {
        let (got, _) = q(&["--contains", needle, "--limit", "100000"]);
        assert_eq!(
            got.len(),
            want,
            "--contains {needle:?} returned {} rows",
            got.len()
        );

        // A page far smaller than the answer, so most matching rows are ones
        // the decoder counted without building.
        for limit in ["1", "5", "100"] {
            let (_, s) = q(&["--contains", needle, "--histogram", "1s", "--limit", limit]);
            // Including `want == 0`: a query matching nothing still prints a
            // summary with the counts at zero, covered here through the
            // cache and every group-by axis below.
            let charted: u64 = s["histogram"]
                .as_array()
                .expect("a histogram")
                .iter()
                .map(|b| b["n"].as_u64().expect("a bucket count"))
                .sum();
            assert_eq!(
                charted, want as u64,
                "--contains {needle:?} --limit {limit}: charted {charted} of {want} rows"
            );
            assert_eq!(s["matched"].as_u64(), Some(want as u64));

            // Again, so the result cache answers it: it stores a rendered
            // total per block against the predicates that produced it, so a
            // wrong count would outlive the query that produced it.
            let (_, warm) = q(&["--contains", needle, "--histogram", "1s", "--limit", limit]);
            assert_eq!(warm["matched"], s["matched"], "the cached total differs");
            assert!(
                warm["blocks_from_cache"].as_u64().unwrap_or(0) > 0,
                "nothing was answered from the cache, so this proves nothing: {warm}"
            );

            for axis in ["template", "service", "host", "severity"] {
                let (_, s) = q(&["--contains", needle, "--group-by", axis, "--limit", limit]);
                let grouped: u64 = s["groups"]
                    .as_array()
                    .expect("groups")
                    .iter()
                    .map(|g| g["n"].as_u64().expect("a group count"))
                    .sum();
                assert_eq!(
                    grouped, want as u64,
                    "--contains {needle:?} --group-by {axis} --limit {limit}: \
                     grouped {grouped} of {want} rows"
                );
            }
        }
    }
}

/// A thousand rows over OTLP, a third holding `OutOfMemoryError` somewhere the
/// decoder cannot look.
///
/// Six shapes in rotation, then a run of a hundred identical stacked rows,
/// which the codec stores as one row and ninety-nine REPEATs. Over OTLP
/// because a non-string body cannot be written as a log line.
fn mixed_body_store(dir: &Path) -> u32 {
    // 2023-11-14T22:13:20Z, a whole second, so the rows spread over a known
    // number of one-second buckets.
    const BASE_NS: u64 = 1_699_999_999_000_000_000;
    let text = |s: String| serde_json::json!({"stringValue": s});
    let opaque = |k: &str, v: String| {
        serde_json::json!({"kvlistValue": {"values": [
            {"key": "svc", "value": {"stringValue": "orders"}},
            {"key": k, "value": {"stringValue": v}},
        ]}})
    };

    let mut records = Vec::new();
    let mut push = |i: u64, sev: i64, body: serde_json::Value| {
        let ts = (BASE_NS + i * 1_000_000).to_string();
        records.push(serde_json::json!({
            "timeUnixNano": ts,
            "observedTimeUnixNano": ts,
            "severityNumber": sev,
            "body": body,
        }));
    };
    for i in 0..900u64 {
        let sev = 9 + (i % 3) as i64 * 4;
        match i % 6 {
            0 | 1 => push(
                i,
                sev,
                text(format!("svc worker seven handled task {i} in {i} ms")),
            ),
            2 => push(
                i,
                sev,
                text(format!(
                    "svc task {i} failed\n\tat java.lang.OutOfMemoryError(Heap.java:{i})"
                )),
            ),
            3 => push(
                i,
                sev,
                text(format!(
                    "svc task {i} retried\n\tat java.lang.IllegalStateException(State.java:{i})"
                )),
            ),
            4 => push(
                i,
                sev,
                opaque("error", format!("OutOfMemoryError after {i}")),
            ),
            _ => push(i, sev, opaque("state", format!("retried after {i}"))),
        }
    }
    // One body and one severity throughout, so the codec stores this run as a
    // single row and ninety-nine REPEATs, none with a predecessor's verdict.
    for i in 900..1_000u64 {
        push(
            i,
            17,
            text("svc cache eviction stalled\n\tat java.lang.OutOfMemoryError(Heap.java:9)".into()),
        );
    }

    let export = serde_json::json!({"resourceLogs": [{
        "resource": {"attributes": [
            {"key": "service.name", "value": {"stringValue": "orders"}},
            {"key": "host.name", "value": {"stringValue": "web-01"}},
        ]},
        "scopeLogs": [{"scope": {"name": "app"}, "logRecords": records}],
    }]});

    let otlp = common::short_socket_path().with_extension("otlp");
    let _ = std::fs::remove_file(&otlp);
    let mut agent = common::Agent::start_with(dir, |c| {
        c.arg("--otlp-listen")
            .arg(format!("unix:{}", otlp.display()));
        // Four blocks, so the page cap is per block and the query has to close
        // over it.
        c.env("LOGPRESS_BLOCK_EVENTS", "250");
    });
    post_otlp(&otlp, &export.to_string());
    common::wait_for_events(
        dir,
        1_000,
        std::time::Duration::from_secs(30),
        "the mixed-body corpus",
    );
    agent.kill();
    let _ = std::fs::remove_file(&otlp);
    1_000
}

/// The `_summary` object `--json` appends after an aggregate's rows, or null
/// when the query found nothing to summarise.
fn summary(stdout: &str) -> serde_json::Value {
    stdout
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find_map(|v| v.get("_summary").cloned())
        .unwrap_or(serde_json::Value::Null)
}

/// Bucket boundaries must be the ones asked for, and every event must land in
/// exactly one bucket.
#[test]
fn histogram_buckets_partition_the_range() {
    let tmp = tempfile::tempdir().unwrap();
    let (log, _lines) = write_sample_log(tmp.path());
    let data = tmp.path().join("store");
    common::logpress()
        .arg("--data")
        .arg(&data)
        .arg("ingest-file")
        .arg(&log)
        .output()
        .expect("ingest");

    let run = |w: &str| -> (u64, usize) {
        let o = common::logpress()
            .arg("--data")
            .arg(&data)
            .arg("query")
            .arg("--since")
            .arg("2000-01-01T00:00:00Z")
            .arg("--histogram")
            .arg(w)
            .arg("--limit")
            .arg("1")
            .output()
            .expect("query");
        let err = String::from_utf8_lossy(&o.stderr).to_string();
        let total: u64 = err
            .lines()
            .find(|l| l.contains("matched across"))
            .and_then(|l| l.split_whitespace().next())
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("no total in:\n{err}"));
        // Bucket lines are the ones carrying a bar.
        let n = err
            .lines()
            .filter(|l| l.contains('\u{2588}') || l.contains('\u{258f}'))
            .count();
        (total, n)
    };

    // The same events, however they are bucketed.
    let (t_fine, n_fine) = run("1s");
    let (t_coarse, n_coarse) = run("1h");
    assert_eq!(t_fine, t_coarse, "bucket width changed the total");
    assert!(
        n_fine >= n_coarse,
        "finer buckets produced fewer of them: {n_fine} vs {n_coarse}"
    );
    assert!(n_coarse >= 1, "an hour-wide bucket produced none");
}

#[test]
fn a_bad_bucket_width_says_what_to_type() {
    let tmp = tempfile::tempdir().unwrap();
    let (log, _lines) = write_sample_log(tmp.path());
    let data = tmp.path().join("store");
    common::logpress()
        .arg("--data")
        .arg(&data)
        .arg("ingest-file")
        .arg(&log)
        .output()
        .expect("ingest");
    for bad in ["", "5", "0s", "banana", "1w"] {
        let o = common::logpress()
            .arg("--data")
            .arg(&data)
            .arg("query")
            .arg("--since")
            .arg("2000-01-01T00:00:00Z")
            .arg("--histogram")
            .arg(bad)
            .output()
            .expect("query");
        assert!(
            !o.status.success(),
            "{bad:?} was accepted as a bucket width"
        );
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(
            err.contains("30s") || err.contains("more than zero"),
            "unhelpful message for {bad:?}: {err}"
        );
    }
}

/// Every aggregate must count the whole range, whatever the page size, checked
/// at every axis and every page size against a full row scan.
#[test]
fn every_group_by_axis_counts_the_whole_range() {
    let tmp = tempfile::tempdir().unwrap();
    let (log, _lines) = write_sample_log(tmp.path());
    let data = tmp.path().join("store");
    let out = common::logpress()
        .arg("--data")
        .arg(&data)
        .arg("ingest-file")
        .arg(&log)
        .env("LOGPRESS_BLOCK_EVENTS", "250")
        .output()
        .expect("ingest");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let q = |args: &[&str]| -> (usize, String) {
        let o = common::logpress()
            .arg("--data")
            .arg(&data)
            .arg("query")
            .arg("--since")
            .arg("2000-01-01T00:00:00Z")
            .args(args)
            .output()
            .expect("query");
        (
            String::from_utf8_lossy(&o.stdout).lines().count(),
            String::from_utf8_lossy(&o.stderr).to_string(),
        )
    };
    let total = |err: &str| -> usize {
        err.lines()
            .find(|l| l.contains("matched across"))
            .and_then(|l| l.split_whitespace().next())
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("no total in:\n{err}"))
    };

    for filter in [
        vec![],
        vec!["--min-severity", "17"],
        vec!["--contains", "handled task"],
    ] {
        let mut rows = filter.clone();
        rows.extend(["--limit", "1000000"]);
        let (want, _) = q(&rows);
        if want == 0 {
            continue;
        }
        for axis in ["template", "service", "host", "severity"] {
            for limit in ["0", "1", "7", "1000"] {
                let mut a = filter.clone();
                a.extend(["--group-by", axis, "--limit", limit]);
                let (shown, err) = q(&a);
                assert_eq!(
                    total(&err),
                    want,
                    "--group-by {axis} --limit {limit} with {filter:?}: counted {} of {want}",
                    total(&err)
                );
                assert!(
                    shown <= limit.parse().unwrap(),
                    "--limit {limit} printed {shown} rows"
                );
            }
        }
        // A histogram and a group-by together must still both be complete.
        let mut both = filter.clone();
        both.extend([
            "--group-by",
            "severity",
            "--histogram",
            "1s",
            "--limit",
            "3",
        ]);
        let (_, err) = q(&both);
        let totals: Vec<usize> = err
            .lines()
            .filter(|l| l.contains("matched across"))
            .filter_map(|l| l.split_whitespace().next()?.parse().ok())
            .collect();
        assert_eq!(
            totals.len(),
            2,
            "expected a histogram total and a group total:\n{err}"
        );
        assert!(
            totals.iter().all(|t| *t == want),
            "{totals:?} should all be {want}"
        );
    }
}

/// Events for one day, with that day's own stack trace on every third body.
///
/// Distinct frames per day: a reader that fetched frames from the wrong day
/// file would render the wrong trace, which identical frames would hide.
fn day_events(day: u32, n: u32) -> (String, Vec<String>) {
    // 2023-11-14T00:00:00Z. Each day is a day later, which is what puts its
    // events in their own day file.
    const BASE_NS: u64 = 1_699_920_000_000_000_000;
    const DAY_NS: u64 = 86_400_000_000_000;
    let mut records = Vec::new();
    let mut bodies = Vec::new();
    for i in 0..n {
        let ts = BASE_NS + day as u64 * DAY_NS + i as u64 * 1_000_000;
        let body = if i % 3 == 0 {
            format!(
                "request {i} failed on worker seven in region eu\n\
                 \tat com.day{day}.Handler.run(Handler.java:{i})\n\
                 \tat java.base/java.lang.Thread.run(Thread.java:840)"
            )
        } else {
            format!("worker seven handled task {i} for tenant {day} in {i} ms")
        };
        records.push(serde_json::json!({
            "timeUnixNano": ts.to_string(),
            "observedTimeUnixNano": ts.to_string(),
            "severityNumber": 9,
            "body": {"stringValue": body},
        }));
        bodies.push(body);
    }
    let export = serde_json::json!({"resourceLogs": [{
        "resource": {"attributes": [
            {"key": "service.name", "value": {"stringValue": "orders"}}
        ]},
        "scopeLogs": [{"scope": {"name": "app"}, "logRecords": records}],
    }]});
    (export.to_string(), bodies)
}

/// Post one OTLP/JSON export and wait for the response.
fn post_otlp(sock: &Path, body: &str) {
    use std::io::{Read, Write};
    let mut s = common::connect(sock);
    s.set_read_timeout(Some(std::time::Duration::from_secs(60)))
        .unwrap();
    let head = format!(
        "POST /v1/logs HTTP/1.1\r\nHost: t\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes()).unwrap();
    s.write_all(body.as_bytes()).unwrap();
    s.flush().unwrap();
    let mut reply = Vec::new();
    let mut byte = [0u8; 1];
    while !reply.ends_with(b"\r\n\r\n") {
        assert!(
            s.read(&mut byte).expect("read the response") > 0,
            "closed before a response"
        );
        reply.push(byte[0]);
    }
    let reply = String::from_utf8_lossy(&reply);
    assert!(
        reply.starts_with("HTTP/1.1 200"),
        "OTLP export was refused: {reply}"
    );
}

/// A store holding one day file per day, each with its own stack traces.
///
/// Over OTLP because it is the only ingest path that takes the event's own
/// timestamp; `ingest-file` synthesises timestamps from a fixed base, so
/// everything it writes lands in one day file.
fn multi_day_store(dir: &Path, days: u32, per_day: u32) -> Vec<String> {
    let otlp = common::short_socket_path().with_extension("otlp");
    let _ = std::fs::remove_file(&otlp);
    let mut agent = common::Agent::start_with(dir, |c| {
        c.arg("--otlp-listen")
            .arg(format!("unix:{}", otlp.display()));
        // One block per day, so each day's events reach that day's file and
        // are not carried into a block that started the day before.
        c.env("LOGPRESS_BLOCK_EVENTS", per_day.to_string());
    });
    let mut want = Vec::new();
    for day in 0..days {
        let (export, bodies) = day_events(day, per_day);
        post_otlp(&otlp, &export);
        want.extend(bodies);
    }
    common::wait_for_events(
        dir,
        (days * per_day) as u64,
        std::time::Duration::from_secs(30),
        "the multi-day corpus",
    );
    agent.kill();
    let _ = std::fs::remove_file(&otlp);
    want
}

fn day_files(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("logs-") && n.ends_with(".db"))
        })
        .collect();
    out.sort();
    out
}

/// Frames are stored in the day file of the block that cites them, so reading
/// them back is a per-day question; every body must come out whole, from
/// every day, in one query.
#[test]
fn stack_traces_come_back_whole_from_every_day_file() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("store");
    let want = multi_day_store(&data, 5, 40);
    assert_eq!(day_files(&data).len(), 5, "one file per day");

    let (out, _) = run(&[
        "--data",
        data.to_str().unwrap(),
        "query",
        "--since",
        "2000-01-01T00:00:00Z",
        "--limit",
        "10000",
        "--json",
    ]);
    let got = bodies(&out);
    assert_eq!(got, want, "what was ingested is not what came back");
    assert!(
        got.iter().any(|b| b.contains("at com.day4.Handler.run")),
        "the last day's own frames are missing"
    );
}

/// A `--limit 1` must never open a day file beyond the one it answers from.
///
/// Proven by making every day file after the first unreadable, not by timing
/// the read.
#[test]
fn a_limited_query_reads_only_the_day_it_answers_from() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("store");
    let want = multi_day_store(&data, 5, 40);

    for f in day_files(&data).iter().skip(1) {
        // The sidecars too: left behind, SQLite would recover the database
        // from them and the file would be readable after all.
        for suffix in ["-wal", "-shm"] {
            let _ = std::fs::remove_file(f.with_file_name(format!(
                "{}{suffix}",
                f.file_name().unwrap().to_string_lossy()
            )));
        }
        std::fs::write(f, b"this is not a database").unwrap();
    }

    let (out, _) = run(&[
        "--data",
        data.to_str().unwrap(),
        "query",
        "--since",
        "2000-01-01T00:00:00Z",
        "--limit",
        "1",
        "--json",
    ]);
    assert_eq!(
        bodies(&out),
        want[..1],
        "the first day should answer on its own"
    );
}

/// Grouping by template must produce the mined patterns, readably.
#[test]
fn grouping_by_template_shows_the_pattern_not_a_number() {
    let tmp = tempfile::tempdir().unwrap();
    let (log, _lines) = write_sample_log(tmp.path());
    let data = tmp.path().join("store");
    common::logpress()
        .arg("--data")
        .arg(&data)
        .arg("ingest-file")
        .arg(&log)
        .output()
        .expect("ingest");
    let o = common::logpress()
        .arg("--data")
        .arg(&data)
        .arg("query")
        .arg("--since")
        .arg("2000-01-01T00:00:00Z")
        .arg("--group-by")
        .arg("template")
        .arg("--limit")
        .arg("0")
        .output()
        .expect("query");
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(
        err.contains("handled task"),
        "the template text is missing:\n{err}"
    );
    // Mask markers must be readable. U+0001 renders as nothing, so an unclean
    // template prints as "user  logged in" and reads as a different pattern.
    assert!(
        !err.contains('\u{1}'),
        "raw mask markers leaked into the output:\n{err}"
    );
    assert!(
        err.contains("<*>") || err.contains("<#>"),
        "no wildcard shown:\n{err}"
    );
}

/// Lines in runs of five identical bodies, so most stored rows are REPEATs,
/// each reconstructed by cloning the row it repeats. The sample log above has
/// no repeats at all.
fn write_repeating_log(dir: &Path) -> PathBuf {
    let path = dir.join("repeats.log");
    let mut lines = Vec::new();
    for i in 0..2000u32 {
        let sev = match i % 10 {
            0 => "ERROR",
            1 | 2 => "WARN",
            _ => "INFO",
        };
        for _ in 0..5 {
            lines.push(format!(
                "{sev} svc.worker worker {} handled batch {}",
                i / 7,
                i % 13
            ));
        }
    }
    std::fs::write(&path, format!("{}\n", lines.join("\n"))).unwrap();
    path
}

/// Ingest `log` into a fresh store of small blocks and return the store path.
///
/// Small blocks: with one block there is nothing to fill a page across, and a
/// page filled from the wrong block is what these tests look for.
fn store_of(dir: &Path, log: &Path) -> PathBuf {
    let data = dir.join("store");
    let out = common::logpress()
        .arg("--data")
        .arg(&data)
        .arg("ingest-file")
        .arg(log)
        .env("LOGPRESS_BLOCK_EVENTS", "250")
        .output()
        .expect("ingest");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    data
}

/// The totals an aggregate reported: one line per `matched across`, in order.
fn totals(stderr: &str) -> Vec<u64> {
    stderr
        .lines()
        .filter(|l| l.contains("matched across"))
        .filter_map(|l| l.split_whitespace().next()?.parse().ok())
        .collect()
}

/// The same totals for a `--json` aggregate, read off `_summary`: what the
/// query matched, and the sum under each aggregate it reported. Empty means
/// the query printed no `_summary`, as a plain row query does.
///
/// [`totals`] cannot be used with `--json`: its bar charts are suppressed, and
/// the totals go to stdout inside `_summary` instead. A caller checking an
/// aggregate must assert it got the totals it expected, not only check their
/// values.
fn summary_totals(stdout: &str) -> Vec<(String, u64)> {
    let Some(summary) = stdout
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find_map(|v| v.get("_summary").cloned())
    else {
        return Vec::new();
    };
    let mut out = vec![(
        "matched".to_string(),
        summary["matched"].as_u64().expect("matched is a number"),
    )];
    for key in ["histogram", "groups"] {
        let entries = summary[key].as_array().expect("an array of counts");
        if !entries.is_empty() {
            out.push((
                key.to_string(),
                entries.iter().map(|e| e["n"].as_u64().unwrap_or(0)).sum(),
            ));
        }
    }
    out
}

/// Turning the pushdown off must change what a query costs, never what it
/// counts.
///
/// [`the_pushdown_never_changes_an_answer`] proves that for printed rows. An
/// aggregate counts rows it never builds, and an unbuilt row has no body or
/// severity of its own to filter by, so a histogram with the pushdown off
/// must still agree.
///
/// Both corpora: the row counted without being built is usually a REPEAT, and
/// the sample log has none.
#[test]
fn an_aggregate_counts_the_same_with_the_pushdown_off() {
    let tmp = tempfile::tempdir().unwrap();
    let (sample, _) = write_sample_log(tmp.path());
    let varied = store_of(&tmp.path().join("varied"), &sample);
    std::fs::create_dir_all(tmp.path().join("repeating")).unwrap();
    let repeating = store_of(
        &tmp.path().join("repeating"),
        &write_repeating_log(tmp.path()),
    );

    let q = |data: &Path, args: &[&str], pushdown: bool| -> (Vec<u64>, String) {
        let mut cmd = common::logpress();
        cmd.arg("--data")
            .arg(data)
            .arg("query")
            .arg("--since")
            .arg("2000-01-01T00:00:00Z")
            .args(args);
        if !pushdown {
            cmd.env("LOGPRESS_QUERY_PUSHDOWN", "0");
        }
        let o = cmd.output().expect("query");
        assert!(
            o.status.success(),
            "query {args:?} failed: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        let err = String::from_utf8_lossy(&o.stderr).to_string();
        (totals(&err), String::from_utf8_lossy(&o.stdout).to_string())
    };

    for data in [&varied, &repeating] {
        for filter in [
            vec![],
            vec!["--min-severity", "13"],
            vec!["--min-severity", "17"],
            vec!["--contains", "handled"],
            vec!["--contains", "batch 3"],
            vec!["--contains", "zzz-absent-zzz"],
        ] {
            for aggregate in [
                vec!["--histogram", "1s"],
                vec!["--group-by", "severity"],
                vec!["--group-by", "template"],
                vec!["--group-by", "severity", "--histogram", "1s"],
            ] {
                for order in [vec![], vec!["--order", "desc"]] {
                    let mut args = filter.clone();
                    args.extend(aggregate.iter().copied());
                    args.extend(order.iter().copied());
                    args.extend(["--limit", "5"]);
                    let (with, rows_with) = q(data, &args, true);
                    let (without, rows_without) = q(data, &args, false);
                    assert_eq!(
                        with,
                        without,
                        "the pushdown changed the counts for {args:?} on {}",
                        data.display()
                    );
                    assert_eq!(
                        rows_with,
                        rows_without,
                        "the pushdown changed the page for {args:?} on {}",
                        data.display()
                    );
                }
            }
        }
    }
}

/// `--order desc` with an aggregate must show the newest rows, not the oldest
/// rows of the newest block.
///
/// The row query's page is ground truth: [`newest_first_is_the_oldest_first_
/// answer_reversed`] already pins it against the ascending answer, so an
/// aggregate that agrees with it is right for the same reason.
///
/// On the repeating corpus, because the last rows of a block are usually
/// REPEATs, whose body lives in a predecessor the page may not include.
#[test]
fn a_descending_aggregate_shows_the_newest_rows() {
    let tmp = tempfile::tempdir().unwrap();
    let data = store_of(tmp.path(), &write_repeating_log(tmp.path()));

    let q = |args: &[&str]| -> (Vec<String>, Vec<u64>) {
        let o = common::logpress()
            .arg("--data")
            .arg(&data)
            .arg("query")
            .arg("--since")
            .arg("2000-01-01T00:00:00Z")
            .args(args)
            .output()
            .expect("query");
        assert!(
            o.status.success(),
            "query {args:?} failed: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        (
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .map(str::to_string)
                .collect(),
            totals(&String::from_utf8_lossy(&o.stderr)),
        )
    };

    for filter in [
        vec![],
        vec!["--min-severity", "17"],
        vec!["--contains", "batch 3"],
    ] {
        // What the range holds, counted once, so the aggregates below are
        // checked against a number and not against each other.
        let mut all = filter.clone();
        all.extend(["--limit", "1000000"]);
        let (every_row, _) = q(&all);
        assert!(!every_row.is_empty(), "filter {filter:?} selected nothing");

        for limit in ["1", "3", "20", "400"] {
            let mut rows = filter.clone();
            rows.extend(["--order", "desc", "--limit", limit]);
            let (want, _) = q(&rows);

            for aggregate in [
                vec!["--histogram", "1s"],
                vec!["--group-by", "template"],
                vec!["--group-by", "severity", "--histogram", "1s"],
            ] {
                let mut args = rows.clone();
                args.extend(aggregate.iter().copied());
                let (got, counts) = q(&args);
                assert_eq!(
                    got, want,
                    "{aggregate:?} --order desc --limit {limit} with {filter:?} \
                     did not return the newest rows"
                );
                assert!(
                    counts.iter().all(|c| *c as usize == every_row.len()),
                    "{aggregate:?} --order desc --limit {limit} with {filter:?} \
                     counted {counts:?} of {}",
                    every_row.len()
                );
            }
        }
    }
}

/// The `time` field of a `--json` row, as the string `--since` takes back.
fn time_of(line: &str) -> String {
    serde_json::from_str::<serde_json::Value>(line).expect("json line")["time"]
        .as_str()
        .expect("a row carries a time")
        .to_string()
}

/// A `--since`/`--until` window that lands inside a block must show the rows
/// it counted.
///
/// Time is not a predicate the decoder can push into a row: a REPEAT inherits
/// its predecessor's content verdict but not a time verdict, so the page cap
/// may pick matching rows outside the window and leave none inside it. A plain
/// row query, which builds every row and caps nothing, is the answer an
/// aggregate has to match.
///
/// Both corpora: on the repeating one a window can start mid-run of REPEATs
/// whose body lives in a row the page never shows.
#[test]
fn a_window_inside_a_block_returns_the_rows_it_counted() {
    let tmp = tempfile::tempdir().unwrap();
    let (sample, _) = write_sample_log(tmp.path());
    let varied = store_of(&tmp.path().join("varied"), &sample);
    std::fs::create_dir_all(tmp.path().join("repeating")).unwrap();
    let repeating = store_of(
        &tmp.path().join("repeating"),
        &write_repeating_log(tmp.path()),
    );

    let q = |data: &Path, args: &[&str]| -> (Vec<String>, Vec<(String, u64)>) {
        let o = common::logpress()
            .arg("--data")
            .arg(data)
            .arg("query")
            .args(args)
            .arg("--json")
            .output()
            .expect("query");
        assert!(
            o.status.success(),
            "query {args:?} failed: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        let stdout = String::from_utf8_lossy(&o.stdout).into_owned();
        (bodies(&stdout), summary_totals(&stdout))
    };

    for data in [&varied, &repeating] {
        // Rows 300 to 400 of a store whose blocks hold 250, so both ends of the
        // window are inside one block and neither sits on a block edge.
        let o = common::logpress()
            .arg("--data")
            .arg(data)
            .arg("query")
            .args(["--since", "2000-01-01T00:00:00Z", "--limit", "100000"])
            .arg("--json")
            .output()
            .expect("query");
        let every: Vec<String> = String::from_utf8_lossy(&o.stdout)
            .lines()
            .map(str::to_string)
            .collect();
        let since = time_of(&every[300]);
        let until = time_of(&every[400]);

        for order in [vec![], vec!["--order", "desc"]] {
            for limit in ["1", "5", "100", "101", "102"] {
                let mut window = vec!["--since", &since, "--until", &until];
                window.extend(order.iter().copied());
                window.extend(["--limit", limit]);

                // What the range really holds, from the path that caps nothing.
                let (want, _) = q(data, &window);
                assert_eq!(
                    want.len(),
                    limit.parse::<usize>().unwrap().min(101),
                    "the window is supposed to hold 101 rows on {}",
                    data.display()
                );

                for aggregate in [
                    vec!["--histogram", "1s"],
                    vec!["--group-by", "template"],
                    vec!["--group-by", "severity", "--histogram", "1s"],
                ] {
                    let mut args = window.clone();
                    args.extend(aggregate.iter().copied());
                    let (got, counts) = q(data, &args);
                    assert_eq!(
                        got,
                        want,
                        "{aggregate:?} {order:?} --limit {limit} over a window inside a block \
                         did not return the rows it counted, on {}",
                        data.display()
                    );
                    // At least two: what the query matched, and the total
                    // under the aggregate itself.
                    assert!(
                        counts.len() >= 2 && counts.iter().all(|(_, n)| *n == 101),
                        "{aggregate:?} {order:?} --limit {limit} counted {counts:?} of 101, on {}",
                        data.display()
                    );
                }
            }
        }
    }
}

/// `--host` must show the rows it counted, the same shape as
/// [`a_window_inside_a_block_returns_the_rows_it_counted`] but on the resource
/// axis: a row's host lives in the block's resource table, not on the row
/// itself, so a page cap that picks rows by content alone can drop every row
/// a host filter would keep.
///
/// A plain row query is the answer: what it returns for the same host, order
/// and page size is what an aggregate has to return.
///
/// Three hosts, so one of them is neither the first nor the last rows of a
/// block and is pruned whichever end the page is taken from.
#[test]
fn a_host_filter_returns_the_rows_it_counted() {
    const PER_HOST: usize = 40;
    // `multi_host_store` writes two blocks, each holding every host once.
    const ROWS_PER_HOST: u64 = 2 * PER_HOST as u64;

    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let hosts = ["web-01", "web-02", "web-03"];
    common::multi_host_store(&data, &hosts, PER_HOST);

    // The rows, and what the aggregate says it matched. `None` for a plain row
    // query, which prints no summary.
    let q = |args: &[&str]| -> (Vec<String>, Option<u64>) {
        let o = common::logpress()
            .arg("--data")
            .arg(&data)
            .arg("query")
            .args(args)
            .arg("--json")
            .output()
            .expect("query");
        assert!(
            o.status.success(),
            "query {args:?} failed: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        let stdout = String::from_utf8_lossy(&o.stdout).into_owned();
        let matched = stdout
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find_map(|v| v.get("_summary")?.get("matched")?.as_u64());
        (bodies(&stdout), matched)
    };

    for host in hosts {
        for order in [vec![], vec!["--order", "desc"]] {
            for limit in ["1", "5", "40"] {
                // Every event is stamped a minute ago, so this window holds the
                // whole store however long the test takes to get here.
                let mut selection = vec!["--since", "10m", "--host", host];
                selection.extend(order.iter().copied());
                selection.extend(["--limit", limit]);

                let (want, _) = q(&selection);
                assert_eq!(
                    want.len(),
                    limit.parse::<usize>().unwrap().min(ROWS_PER_HOST as usize),
                    "{host} is supposed to have written {ROWS_PER_HOST} rows"
                );

                for aggregate in [
                    vec!["--histogram", "10s"],
                    vec!["--group-by", "host"],
                    vec!["--group-by", "severity", "--histogram", "10s"],
                ] {
                    let mut args = selection.clone();
                    args.extend(aggregate.iter().copied());
                    let (got, matched) = q(&args);
                    assert_eq!(
                        got, want,
                        "{aggregate:?} {order:?} --limit {limit} --host {host} did not return \
                         the rows it counted"
                    );
                    assert_eq!(
                        matched,
                        Some(ROWS_PER_HOST),
                        "{aggregate:?} {order:?} --limit {limit} --host {host} counted the \
                         wrong number of rows"
                    );
                }
            }
        }
    }
}

/// A block's resource table is block-local: `--host` must read each block's
/// own table, not reuse one from the block decoded before it.
///
/// [`multi_host_store`] gives every block the same host order, so index 0
/// always names the same host; here every other block lists the hosts in
/// reverse, which catches a mask built for one block and reused on the next.
///
/// Four blocks and three decode threads, so a batch of blocks with different
/// tables is actually decoded together.
#[test]
fn a_host_filter_reads_each_blocks_own_resource_table() {
    const PER_HOST: usize = 20;
    const BLOCKS: usize = 4;
    const ROWS_PER_HOST: u64 = (BLOCKS * PER_HOST) as u64;
    let hosts = ["web-01", "web-02"];

    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let config = dir.path().join("logpress.toml");
    std::fs::write(&config, "[query]\nthreads = 3\n").unwrap();
    let otlp = common::short_socket_path().with_extension("otlp");
    let _ = std::fs::remove_file(&otlp);
    let mut agent = common::Agent::start_with(&data, |c| {
        c.arg("--otlp-listen")
            .arg(format!("unix:{}", otlp.display()));
        // One export, one block, so which block a host lands in is not left to
        // the seal timer.
        c.env(
            "LOGPRESS_BLOCK_EVENTS",
            (hosts.len() * PER_HOST).to_string(),
        );
    });

    let base = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("the clock is after 1970")
        .as_nanos() as u64
        - 60_000_000_000;
    let mut n = 0u64;
    for block in 0..BLOCKS {
        // Every other block lists the hosts the other way round, which is what
        // puts a different host at index 0 of its table.
        let order: Vec<usize> = if block % 2 == 0 {
            (0..hosts.len()).collect()
        } else {
            (0..hosts.len()).rev().collect()
        };
        let entries: Vec<serde_json::Value> = order
            .iter()
            .map(|&h| {
                let host = hosts[h];
                let records: Vec<serde_json::Value> = (0..PER_HOST)
                    .map(|i| {
                        let ts = (base + n * 1_000_000).to_string();
                        let body = format!("{host} handled request {n} cleanly");
                        n += 1;
                        serde_json::json!({
                            "timeUnixNano": ts,
                            "observedTimeUnixNano": ts,
                            "severityNumber": if i % 4 == 0 { 17 } else { 9 },
                            "body": {"stringValue": body},
                        })
                    })
                    .collect();
                serde_json::json!({
                    "resource": {"attributes": [
                        {"key": "service.name", "value": {"stringValue": "checkout"}},
                        {"key": "host.name", "value": {"stringValue": host}}
                    ]},
                    "scopeLogs": [{"scope": {"name": "app"}, "logRecords": records}],
                })
            })
            .collect();
        post_otlp(
            &otlp,
            &serde_json::json!({"resourceLogs": entries}).to_string(),
        );
    }
    common::wait_for_events(
        &data,
        (BLOCKS * hosts.len() * PER_HOST) as u64,
        std::time::Duration::from_secs(30),
        "the two-order corpus never reached the store",
    );
    agent.stop();
    let _ = std::fs::remove_file(&otlp);

    let q = |args: &[&str]| -> (Vec<String>, Option<u64>) {
        let o = common::logpress()
            .arg("--config")
            .arg(&config)
            .arg("--data")
            .arg(&data)
            .arg("query")
            .args(args)
            .arg("--json")
            .output()
            .expect("query");
        assert!(
            o.status.success(),
            "query {args:?} failed: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        let stdout = String::from_utf8_lossy(&o.stdout).into_owned();
        let matched = summary_totals(&stdout)
            .into_iter()
            .find(|(k, _)| k == "matched")
            .map(|(_, n)| n);
        (bodies(&stdout), matched)
    };

    for host in hosts {
        for order in [vec![], vec!["--order", "desc"]] {
            // A page of 70 cannot be filled before the last block, so every
            // block's own table is read for every one of these.
            for limit in ["1", "70"] {
                let mut selection = vec!["--since", "10m", "--host", host];
                selection.extend(order.iter().copied());
                selection.extend(["--limit", limit]);

                let (want, _) = q(&selection);
                assert_eq!(want.len(), limit.parse::<usize>().unwrap());
                assert!(
                    want.iter().all(|b| b.starts_with(host)),
                    "the row query itself returned another host's rows: {want:?}"
                );

                for aggregate in [vec!["--histogram", "10s"], vec!["--group-by", "host"]] {
                    let mut args = selection.clone();
                    args.extend(aggregate.iter().copied());
                    let (got, matched) = q(&args);
                    assert_eq!(
                        got, want,
                        "{aggregate:?} {order:?} --limit {limit} --host {host} read the \
                         wrong block's resource table"
                    );
                    assert_eq!(matched, Some(ROWS_PER_HOST));
                }
            }
        }
    }
}

/// A block holding nothing severe enough must be skipped without being read.
///
/// `Store::scan_blocks` prunes on `block_meta.max_severity`, so the count
/// alone is not proof the prune ran: both the right rows and a nonzero prune
/// count are asserted.
///
/// Every ERROR sits in the last few blocks, so most blocks hold only INFO and
/// have something to prune; an ERROR sprinkled through every block could not
/// be pruned at all.
#[test]
fn a_block_with_nothing_severe_enough_is_never_read() {
    let tmp = tempfile::tempdir().unwrap();
    let log = tmp.path().join("quiet-then-loud.log");
    let mut lines = Vec::new();
    for i in 0..4000u32 {
        let sev = if i >= 3500 && i % 3 == 0 {
            "ERROR"
        } else {
            "INFO"
        };
        lines.push(format!("{sev} svc.worker handled task {i} in {}ms", i % 97));
    }
    std::fs::write(&log, format!("{}\n", lines.join("\n"))).unwrap();
    let want: Vec<&String> = lines.iter().filter(|l| l.starts_with("ERROR")).collect();

    let data = tmp.path().join("store");
    let out = common::logpress()
        .arg("--data")
        .arg(&data)
        .arg("ingest-file")
        .arg(&log)
        // Sixteen blocks of 250, so fourteen of them hold nothing but INFO and
        // the prune has something to skip.
        .env("LOGPRESS_BLOCK_EVENTS", "250")
        .output()
        .expect("ingest");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let out = common::logpress()
        .arg("--data")
        .arg(&data)
        .arg("query")
        .args([
            "--since",
            "2000-01-01T00:00:00Z",
            "--min-severity",
            "17",
            "--limit",
            "100000",
            "--json",
        ])
        .env("LOGPRESS_QUERY_STATS_JSON", "1")
        .output()
        .expect("query");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "query failed: {stderr}");

    let got = bodies(&String::from_utf8_lossy(&out.stdout));
    assert_eq!(
        got,
        want.iter().map(|l| l.to_string()).collect::<Vec<_>>(),
        "--min-severity 17 did not return exactly the ERROR lines"
    );

    let stats: serde_json::Value = stderr
        .lines()
        .find_map(|l| l.strip_prefix("QUERYSTATS "))
        .and_then(|l| serde_json::from_str(l).ok())
        .unwrap_or_else(|| panic!("no QUERYSTATS line:\n{stderr}"));
    let pruned = stats["blocks_pruned_severity"]
        .as_u64()
        .expect("blocks_pruned_severity is a number");
    assert!(
        pruned > 0,
        "the right answer was reached by decoding every block: {stats}"
    );
    assert_eq!(
        stats["blocks_decoded"].as_u64().unwrap() + pruned,
        16,
        "a block was neither pruned nor decoded, or was both: {stats}"
    );
}

/// `query --service X` and `count --service X` must return the same number:
/// `count` filters rows by the service that wrote them, and `--service` on
/// `query` must filter rows the same way, not just keep whole blocks that
/// mention the service.
///
/// Checked on a store where the services are interleaved inside every block,
/// so a block that genuinely never saw the service is still pruned without
/// being read.
#[test]
fn a_service_filter_returns_the_rows_count_counts() {
    const PER_RESOURCE: usize = 10;
    const PER_BLOCK: usize = 60;
    let hosts = ["web-01", "web-02"];

    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let otlp = common::short_socket_path().with_extension("otlp");
    let _ = std::fs::remove_file(&otlp);
    let mut agent = common::Agent::start_with(&data, |c| {
        c.arg("--otlp-listen")
            .arg(format!("unix:{}", otlp.display()));
        // One export, one block, so which services a block holds is decided
        // here, not by the seal timer.
        c.env("LOGPRESS_BLOCK_EVENTS", PER_BLOCK.to_string());
    });

    let base = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("the clock is after 1970")
        .as_nanos() as u64
        - 60_000_000_000;
    let mut n = 0u64;
    let mut export = |services: &[&str], per_resource: usize| {
        let mut entries = Vec::new();
        for service in services {
            for host in hosts {
                let records: Vec<serde_json::Value> = (0..per_resource)
                    .map(|i| {
                        let ts = (base + n * 1_000_000).to_string();
                        let body = format!("{service} on {host} handled request {n} cleanly");
                        n += 1;
                        serde_json::json!({
                            "timeUnixNano": ts,
                            "observedTimeUnixNano": ts,
                            "severityNumber": if i % 4 == 0 { 17 } else { 9 },
                            "body": {"stringValue": body},
                        })
                    })
                    .collect();
                entries.push(serde_json::json!({
                    "resource": {"attributes": [
                        {"key": "service.name", "value": {"stringValue": service}},
                        {"key": "host.name", "value": {"stringValue": host}}
                    ]},
                    "scopeLogs": [{"scope": {"name": "app"}, "logRecords": records}],
                }));
            }
        }
        post_otlp(
            &otlp,
            &serde_json::json!({"resourceLogs": entries}).to_string(),
        );
    };

    // Two blocks holding all three services, and one that never saw payments.
    // Every block is the same size, so each export is exactly one block.
    export(&["payments", "search", "billing"], PER_RESOURCE);
    export(&["payments", "search", "billing"], PER_RESOURCE);
    export(&["search", "billing"], PER_RESOURCE + PER_RESOURCE / 2);

    const TOTAL: u64 = 3 * PER_BLOCK as u64;
    const PAYMENTS: u64 = 2 * 2 * PER_RESOURCE as u64;
    const PAYMENTS_ON_ONE_HOST: u64 = PAYMENTS / 2;

    common::wait_for_events(
        &data,
        TOTAL,
        std::time::Duration::from_secs(30),
        "the interleaved corpus never reached the store",
    );
    agent.stop();
    let _ = std::fs::remove_file(&otlp);

    // The counters trail the blocks by one transaction, and `count` reads
    // only the counters, so the comparison has to wait for them.
    let counted = |args: &[&str]| -> u64 {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let o = common::logpress()
                .arg("--data")
                .arg(&data)
                .arg("count")
                .args(["--since", "10m", "--json"])
                .args(args)
                .output()
                .expect("count");
            let text = String::from_utf8_lossy(&o.stdout);
            let v: serde_json::Value = serde_json::from_str(text.trim()).expect("count json");
            if v["counters_cover_the_whole_range"] == serde_json::json!(true) {
                return v["total"].as_u64().expect("total is a number");
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the minute counters never covered the window: {text}"
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    };

    let queried = |args: &[&str]| -> (Vec<String>, serde_json::Value) {
        let o = common::logpress()
            .arg("--data")
            .arg(&data)
            .arg("query")
            .args(["--since", "10m", "--json"])
            .args(args)
            .env("LOGPRESS_QUERY_STATS_JSON", "1")
            .output()
            .expect("query");
        let stderr = String::from_utf8_lossy(&o.stderr);
        assert!(o.status.success(), "query {args:?} failed: {stderr}");
        let stats = stderr
            .lines()
            .find_map(|l| l.strip_prefix("QUERYSTATS "))
            .and_then(|l| serde_json::from_str(l).ok())
            .unwrap_or_else(|| panic!("no QUERYSTATS line:\n{stderr}"));
        (bodies(&String::from_utf8_lossy(&o.stdout)), stats)
    };

    // The corpus is what it claims to be: without a filter every row comes
    // back, so a filter that returned this many would be returning everything.
    let (all, _) = queried(&["--limit", "100000"]);
    assert_eq!(
        all.len() as u64,
        TOTAL,
        "the corpus is not the size it says"
    );

    // The gate. Two commands, one flag, one number.
    let (rows, stats) = queried(&["--limit", "100000", "--service", "payments"]);
    assert_eq!(
        rows.len() as u64,
        counted(&["--service", "payments"]),
        "query --service and count --service disagree: {stats}"
    );
    assert_eq!(rows.len() as u64, PAYMENTS, "and both are wrong: {stats}");
    assert!(
        rows.iter().all(|b| b.starts_with("payments ")),
        "another service's rows came back under --service payments"
    );

    // The block that never saw payments is skipped on its recorded service
    // list and its payload is never fetched. `blocks_total` counts only the
    // blocks the scan reached, so the pruned block is outside it.
    assert_eq!(
        stats["blocks_pruned_service"].as_u64().unwrap(),
        1,
        "the block-level prune stopped happening: {stats}"
    );
    assert_eq!(
        stats["blocks_total"].as_u64().unwrap(),
        2,
        "a pruned block was still reached: {stats}"
    );

    // Two resource predicates AND. One mask carries both, so a bug that let
    // either win alone would show up as the other's total.
    let (both, stats) = queried(&[
        "--limit",
        "100000",
        "--service",
        "payments",
        "--host",
        "web-01",
    ]);
    assert_eq!(
        both.len() as u64,
        PAYMENTS_ON_ONE_HOST,
        "--service and --host did not intersect: {stats}"
    );
    assert!(
        both.iter().all(|b| b.starts_with("payments on web-01 ")),
        "--service with --host returned rows matching only one of them"
    );

    // A histogram counts rows it never builds, from a bitmask instead of the
    // rows themselves; the filter has to reach that path too.
    let (_, stats) = queried(&["--service", "payments", "--histogram", "1m", "--limit", "0"]);
    assert_eq!(
        stats["events_matched"].as_u64().unwrap(),
        PAYMENTS,
        "a histogram counted rows --service excludes: {stats}"
    );

    // The reference path, with the pushdown off, builds every row and filters
    // here instead. It has to reach the same number, or one of the two is
    // wrong and only the fast one is ever run.
    let o = common::logpress()
        .arg("--data")
        .arg(&data)
        .arg("query")
        .args([
            "--since",
            "10m",
            "--limit",
            "100000",
            "--json",
            "--service",
            "payments",
        ])
        .env("LOGPRESS_QUERY_PUSHDOWN", "0")
        .output()
        .expect("query");
    assert!(
        o.status.success(),
        "query with the pushdown off failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert_eq!(
        bodies(&String::from_utf8_lossy(&o.stdout)),
        rows,
        "the pushdown and the reference path disagree about --service"
    );
}

/// `count` and `rate` must say which window they actually answered, widened
/// to whole minutes.
///
/// A ragged edge is answered over the minutes that contain it, which can pull
/// in rows stamped before `--since`; `store::answered_window` decides that
/// span.
///
/// Asserted on the span, not on a total, since the span is a pure function of
/// the flags: a test that also had to land rows in the right minute would be
/// testing `ingest-file`'s stamping too.
#[test]
fn count_and_rate_say_which_minutes_they_answered() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let (log, _) = write_sample_log(dir.path());
    run(&[
        "--data",
        data.to_str().unwrap(),
        "ingest-file",
        log.to_str().unwrap(),
    ]);

    // Ragged at both ends: 20 s into one minute, 35 s into another.
    const RAGGED: [&str; 4] = [
        "--since",
        "2023-11-14T22:13:20Z",
        "--until",
        "2023-11-14T22:14:35Z",
    ];
    // The whole minutes that contain them, which is what a counter can answer.
    const FROM: &str = "2023-11-14T22:13:00.000Z";
    const TO: &str = "2023-11-14T22:14:59.999Z";

    for cmd in ["count", "rate"] {
        let mut args = vec!["--data", data.to_str().unwrap(), cmd];
        args.extend_from_slice(&RAGGED);
        args.push("--json");
        let (stdout, _) = run(&args);
        let v: serde_json::Value =
            serde_json::from_str(stdout.trim()).unwrap_or_else(|e| panic!("{cmd} --json: {e}"));
        assert_eq!(
            v["since"], FROM,
            "{cmd} --json does not say where it started"
        );
        assert_eq!(v["until"], TO, "{cmd} --json does not say where it stopped");

        // And the same two timestamps in the human form, so an operator reading
        // the terminal is told what a program reading the JSON is told.
        let (text, _) = run(&args[..args.len() - 1]);
        assert!(
            text.contains(&format!("window         {FROM} to {TO}")),
            "{cmd} does not name the window it answered:\n{text}"
        );
        assert!(
            text.contains("Rows stamped before --since"),
            "{cmd} widened the front edge without saying so:\n{text}"
        );
    }

    // A `--since` already on a minute widens nothing at the front, so the note
    // stays quiet; it fires only on the runs it is actually warning about.
    for cmd in ["count", "rate"] {
        let (text, _) = run(&[
            "--data",
            data.to_str().unwrap(),
            cmd,
            "--since",
            "2023-11-14T22:13:00Z",
            "--until",
            "2023-11-14T22:14:35Z",
        ]);
        assert!(
            text.contains("window         2023-11-14T22:13:00.000Z to 2023-11-14T22:14:59.999Z"),
            "{cmd} does not name the window it answered:\n{text}"
        );
        assert!(
            !text.contains("Rows stamped before --since"),
            "{cmd} claims it widened a front edge that was already on a minute:\n{text}"
        );
    }
}

/// A paged row query must build its page, not every row the block matches:
/// `RowFilter::materialise_limit` caps it, as it already does for an
/// aggregate.
///
/// Asserted as an invariant, not a constant: every line matches the needle,
/// so a block holds `PER_BLOCK` matches and no page below that may build them
/// all.
#[test]
fn a_page_builds_its_own_size_and_not_the_block() {
    const PER_BLOCK: usize = 500;
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let (log, want) = write_sample_log(dir.path());

    let out = common::logpress()
        .args([
            "--data",
            data.to_str().unwrap(),
            "ingest-file",
            log.to_str().unwrap(),
        ])
        .env("LOGPRESS_BLOCK_EVENTS", PER_BLOCK.to_string())
        .output()
        .expect("ingesting");
    assert!(out.status.success(), "ingest failed");

    // Every sample line carries this, so matches are never the constraint.
    const NEEDLE: &str = "handled task";
    assert!(
        want.iter().all(|l| l.contains(NEEDLE)),
        "the needle must be on every line for the count below to mean anything"
    );

    let built = |limit: usize, cap: &str| -> (u64, u64) {
        let out = common::logpress()
            .args([
                "--data",
                data.to_str().unwrap(),
                "query",
                "--since",
                "2000-01-01T00:00:00Z",
                "--contains",
                NEEDLE,
                "--limit",
                &limit.to_string(),
                "--json",
            ])
            .env("LOGPRESS_QUERY_STATS_JSON", "1")
            .env("LOGPRESS_QUERY_CACHE", "0")
            .env("LOGPRESS_QUERY_PAGE_CAP", cap)
            .output()
            .expect("running query");
        assert!(
            out.status.success(),
            "query failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        let line = stderr
            .lines()
            .find(|l| l.starts_with("QUERYSTATS "))
            .unwrap_or_else(|| panic!("no QUERYSTATS in:\n{stderr}"));
        let st: serde_json::Value =
            serde_json::from_str(&line["QUERYSTATS ".len()..]).expect("QUERYSTATS is JSON");
        let rows = String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| !l.trim().is_empty())
            .count() as u64;
        (
            st["rows_materialised"].as_u64().expect("rows_materialised"),
            rows,
        )
    };

    for limit in [1usize, 10, 100] {
        let (capped, shown) = built(limit, "1");
        assert_eq!(shown, limit as u64, "a --limit {limit} showed {shown} rows");
        assert!(
            capped < PER_BLOCK as u64,
            "--limit {limit} built {capped} rows from a block of {PER_BLOCK} matches; \
             the page cap did not bind"
        );
        // The switch is an A/B of one binary, so it has to restore the old
        // behaviour exactly -- and the old behaviour is the whole block.
        let (uncapped, shown_off) = built(limit, "0");
        assert_eq!(shown_off, limit as u64, "the switch changed the answer");
        assert_eq!(
            uncapped, PER_BLOCK as u64,
            "with the cap off a --limit {limit} should still build the whole block"
        );
        assert!(
            capped < uncapped,
            "--limit {limit}: {capped} built with the cap, {uncapped} without"
        );
    }
}
