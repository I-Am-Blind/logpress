//! `logpress diff`, `first-seen` and `facets`: three answers from the
//! per-block summaries, with no block decoded.
//!
//! Each of these has a cheap way to be wrong that still looks like an answer,
//! so each is checked against something that cannot take the shortcut:
//!
//! - `diff` is checked against a full scan's `--group-by template` over the
//!   same two windows. A burst of a hundred identical lines is stored as one
//!   live row and ninety-nine REPEAT bits, so a diff reading the block header's
//!   live-only counts would report 1 where the scan reports 100.
//! - `first-seen` is checked after the day file holding the answer has been
//!   deleted, which is what retention does to it.
//! - `facets` is checked against a full scan's `--group-by service`.
//!
//! The fixture is built by `logpress ingest-file`, which stamps records from a
//! fixed base a millisecond apart. That is what makes "the same two windows"
//! mean the same thing to both sides: a window can be written down to the
//! nanosecond and contain exactly one block.

mod common;

use serde_json::Value;
use std::path::{Path, PathBuf};

/// `logpress ingest-file`'s first synthetic timestamp, and the step between
/// records. Mirrored from `crates/ingest/src/mined.rs`, where they are constants
/// for the same reason: a corpus ingested twice has to land in the same place.
const BASE_NS: u64 = 1_700_000_000_000_000_000;
const STEP_NS: u64 = 1_000_000;

/// Records per block in the fixture, forced with `--max-events`.
const BLOCK: usize = 200;

/// The second `BASE_NS` falls in. Every fixture timestamp is inside it;
/// [`iso`] asserts that instead of assuming it.
const BASE_SECOND: &str = "2023-11-14T22:13:20";

/// A fixture timestamp as RFC 3339, to the nanosecond.
fn iso(ns: u64) -> String {
    assert!(
        (BASE_NS..BASE_NS + 1_000_000_000).contains(&ns),
        "the fixture has outgrown the second it was written to fit in"
    );
    format!("{BASE_SECOND}.{:09}Z", ns - BASE_NS)
}

/// The window covering block `n`, counting from one, and nothing else.
///
/// Records are a millisecond apart and blocks are `BLOCK` records, so a block's
/// first and last record are its `ts_min` and `ts_max`. A window at exactly
/// those two instants holds every row of that block and cannot reach the next
/// one, which is the only way a summary count and a scan count are comparable
/// at all.
fn block_window(n: usize) -> (String, String) {
    let first = (n - 1) * BLOCK + 1;
    (
        iso(BASE_NS + first as u64 * STEP_NS),
        iso(BASE_NS + (first + BLOCK - 1) as u64 * STEP_NS),
    )
}

/// Lines whose bodies are their own template, so Drain has something to mine.
fn heartbeats(from: usize, n: usize) -> Vec<String> {
    (from..from + n)
        .map(|i| format!("INFO  heartbeat ok for shard {i}"))
        .collect()
}

fn cache_misses(n: usize) -> Vec<String> {
    (0..n)
        .map(|i| format!("WARN  cache miss on key alpha-{i}"))
        .collect()
}

/// A burst: the same line, back to back. The codec stores each one after the
/// first as a REPEAT bit, which is the case this whole file exists to check.
fn burst(line: &str, n: usize) -> Vec<String> {
    std::iter::repeat_n(line.to_string(), n).collect()
}

const TIMEOUT: &str = "ERROR upstream timeout on connection 7";
const REPLICA_LAG: &str = "WARN  replica lag exceeded on node beta";
const CHECKSUM: &str = "ERROR checksum mismatch in segment 4";

/// A store of three blocks, arranged so every verdict a diff can reach has an
/// example in it.
///
/// Block 1 is history: it exists so that "absent from the baseline" and "never
/// seen before" are two different things. Block 2 is the baseline window, block
/// 3 the current one.
///
/// | template  | block 1 | block 2 (A) | block 3 (B) | verdict  |
/// |-----------|---------|-------------|-------------|----------|
/// | heartbeat |     170 |          80 |          80 | steady   |
/// | replica   |      30 |           0 |          10 | returned |
/// | cache     |       0 |         100 |           0 | gone     |
/// | timeout   |       0 |          20 |         100 | shifted  |
/// | checksum  |       0 |           0 |          10 | new      |
fn three_block_store() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().expect("temp dir");
    let data = tmp.path().join("data");
    let log = tmp.path().join("fixture.log");

    let mut lines: Vec<String> = Vec::new();
    lines.extend(heartbeats(0, 170));
    lines.extend(burst(REPLICA_LAG, 30));
    lines.extend(heartbeats(170, 80));
    lines.extend(cache_misses(100));
    lines.extend(burst(TIMEOUT, 20));
    lines.extend(heartbeats(250, 80));
    lines.extend(burst(TIMEOUT, 100));
    lines.extend(burst(REPLICA_LAG, 10));
    lines.extend(burst(CHECKSUM, 10));
    assert_eq!(lines.len(), 3 * BLOCK, "the fixture must fill whole blocks");
    std::fs::write(&log, format!("{}\n", lines.join("\n"))).expect("write the fixture");

    ingest(&data, &log, "checkout");
    (tmp, data)
}

fn ingest(data: &Path, log: &Path, service: &str) {
    ok(&[
        "--data",
        data.to_str().unwrap(),
        "ingest-file",
        log.to_str().unwrap(),
        "--service",
        service,
        "--max-events",
        &BLOCK.to_string(),
    ]);
}

/// Run the binary and require it to succeed, returning stdout.
fn ok(args: &[&str]) -> String {
    let out = common::logpress()
        .args(args)
        .output()
        .expect("running logpress");
    assert!(
        out.status.success(),
        "logpress {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Run the binary and require it to fail, returning stderr.
fn fails(args: &[&str]) -> String {
    let out = common::logpress()
        .args(args)
        .output()
        .expect("running logpress");
    assert!(
        !out.status.success(),
        "logpress {args:?} was expected to refuse but printed: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn json(args: &[&str]) -> Value {
    let out = ok(args);
    serde_json::from_str(&out).unwrap_or_else(|e| panic!("not JSON: {e}\n{out}"))
}

/// `logpress query --group-by <axis>` over one window, as a label-to-count map.
///
/// The full scan the summaries have to agree with. It decodes every block in
/// the window and counts every row it materialises, REPEAT rows included.
fn scan_groups(data: &Path, axis: &str, window: &(String, String)) -> Vec<(String, u64)> {
    let out = ok(&[
        "--data",
        data.to_str().unwrap(),
        "query",
        "--group-by",
        axis,
        "--since",
        &window.0,
        "--until",
        &window.1,
        "--limit",
        "1",
        "--json",
    ]);
    let summary = out
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find_map(|v| v.get("_summary").cloned())
        .unwrap_or_else(|| panic!("no _summary in a --group-by result:\n{out}"));
    let mut rows: Vec<(String, u64)> = summary["groups"]
        .as_array()
        .expect("groups is an array")
        .iter()
        .map(|g| {
            (
                g["key"].as_str().expect("a group key").to_string(),
                g["n"].as_u64().expect("a group count"),
            )
        })
        .collect();
    rows.sort();
    rows
}

/// Every template a diff reported, as a label-to-count map for one window.
fn diff_counts(report: &Value, window: &str) -> Vec<(String, u64)> {
    let mut rows: Vec<(String, u64)> = ["new", "returned", "gone", "shifted", "steady"]
        .iter()
        .flat_map(|section| report[section].as_array().cloned().unwrap_or_default())
        .filter_map(|row| {
            let n = row[window].as_u64().expect("a window count");
            (n > 0).then(|| (row["template"].as_str().unwrap().to_string(), n))
        })
        .collect();
    rows.sort();
    rows
}

/// The row for the template whose text contains `needle`, from any section.
fn row_for<'a>(report: &'a Value, needle: &str) -> &'a Value {
    ["new", "returned", "gone", "shifted", "steady"]
        .iter()
        .filter_map(|s| report[s].as_array())
        .flatten()
        .find(|row| row["template"].as_str().is_some_and(|t| t.contains(needle)))
        .unwrap_or_else(|| panic!("no diff row mentions {needle:?}: {report:#}"))
}

fn diff(data: &Path, extra: &[&str]) -> Value {
    let (a_since, a_until) = block_window(2);
    let (b_since, b_until) = block_window(3);
    let mut args = vec![
        "--data",
        data.to_str().unwrap(),
        "diff",
        "--since",
        &b_since,
        "--until",
        &b_until,
        "--baseline-since",
        &a_since,
        "--baseline-until",
        &a_until,
        "--json",
        "--limit",
        "1000",
    ];
    args.extend_from_slice(extra);
    json(&args)
}

/// A diff's counts are a full scan's counts, exactly, on a corpus where
/// most rows are REPEAT rows.
///
/// The two arrive by routes with nothing in common: the scan decodes both
/// blocks and counts the rows it builds, while the diff reads
/// `block_templates.n` and never opens a payload.
#[test]
fn a_diff_counts_exactly_what_a_full_scan_counts() {
    let (_tmp, data) = three_block_store();
    let report = diff(&data, &["--all"]);

    assert_eq!(
        diff_counts(&report, "a"),
        scan_groups(&data, "template", &block_window(2)),
        "the baseline window disagrees with a scan of it"
    );
    assert_eq!(
        diff_counts(&report, "b"),
        scan_groups(&data, "template", &block_window(3)),
        "the current window disagrees with a scan of it"
    );

    // Named explicitly: a hundred identical lines are one live row and
    // ninety-nine REPEAT bits, so a diff reading the header would say 1
    // here.
    let storm = row_for(&report, "upstream timeout");
    assert_eq!(storm["a"], 20, "{storm:#}");
    assert_eq!(storm["b"], 100, "{storm:#}");

    // And the whole window adds up, which it only can if the rows no template
    // covers are carried too.
    let rows: u64 = diff_counts(&report, "b").iter().map(|(_, n)| n).sum();
    assert_eq!(rows, BLOCK as u64, "window B is one whole block of rows");
}

/// Checked that it costs no payload bytes.
#[test]
fn a_diff_decodes_no_block_at_all() {
    let (_tmp, data) = three_block_store();
    let stats = diff(&data, &[])["stats"].clone();

    assert_eq!(stats["blocks_decoded"], 0, "{stats:#}");
    assert_eq!(stats["bytes_decoded"], 0, "{stats:#}");
    assert_eq!(stats["blocks_counted"], 2, "{stats:#}");
    assert!(
        stats["bytes_not_read"].as_u64().unwrap() > 0,
        "the blocks it did not read have to be worth not reading: {stats:#}"
    );
}

/// "New in B" is a claim about the store's whole history. A template absent
/// from the baseline but older than B is a different thing, and is reported as
/// one.
#[test]
fn new_in_b_means_new_to_the_store_not_merely_absent_from_the_baseline() {
    let (_tmp, data) = three_block_store();
    let report = diff(&data, &["--all"]);

    // Both are absent from window A and present in window B. Only one of them
    // is new; the registry is what tells them apart.
    let returned = row_for(&report, "replica lag");
    assert_eq!(returned["change"], "returned", "{returned:#}");
    assert_eq!(returned["a"], 0);
    let first_seen = returned["first_seen_ns"]
        .as_u64()
        .expect("a first sighting");
    assert!(
        first_seen < BASE_NS + (2 * BLOCK) as u64 * STEP_NS,
        "the store saw this before window B: {returned:#}"
    );

    let fresh = row_for(&report, "checksum mismatch");
    assert_eq!(fresh["change"], "new", "{fresh:#}");
    assert_eq!(fresh["a"], 0);

    assert_eq!(row_for(&report, "cache miss")["change"], "gone");
    assert_eq!(row_for(&report, "upstream timeout")["change"], "shifted");
    // Eighty rows in each window is not a change, and saying so is the answer.
    assert_eq!(row_for(&report, "heartbeat")["change"], "steady");
}

/// Every number the verdict rests on is in the report, and the threshold is
/// a flag, not a constant hidden in the code.
#[test]
fn the_diff_reports_its_test_and_every_parameter_of_it() {
    let (_tmp, data) = three_block_store();
    let report = diff(&data, &["--all"]);
    let test = &report["test"];

    assert!(
        test["name"].as_str().unwrap().contains("binomial"),
        "the test has to name itself: {test:#}"
    );
    assert_eq!(test["alpha"], 0.01);
    assert_eq!(test["multiplicity"], "benjamini-hochberg");
    assert!(test["tests"].as_u64().unwrap() >= 5, "{test:#}");
    assert!(test["p_threshold"].as_f64().unwrap() > 0.0, "{test:#}");
    assert!(test["exact_max"].as_u64().unwrap() > 0, "{test:#}");

    let storm = row_for(&report, "upstream timeout");
    for field in [
        "a",
        "b",
        "rate_a",
        "rate_b",
        "delta",
        "relative",
        "p_null",
        "z",
        "p_value",
        "method",
        "significant",
    ] {
        assert!(!storm[field].is_null(), "{field} is missing: {storm:#}");
    }
    assert_eq!(storm["significant"], true, "{storm:#}");
    // Both windows are one block of two hundred records a millisecond apart, so
    // the null puts half the rows in each.
    assert!(
        (storm["p_null"].as_f64().unwrap() - 0.5).abs() < 1e-6,
        "{storm:#}"
    );

    // The threshold moves with the flag: a stricter alpha calls fewer rows.
    let strict = diff(&data, &["--all", "--alpha", "0.0000001"]);
    assert!(
        strict["test"]["significant"].as_u64().unwrap() < test["significant"].as_u64().unwrap(),
        "a stricter alpha has to call fewer rows: {:#} against {:#}",
        strict["test"],
        test
    );
}

/// A window is a set of blocks, and a report that did not say so would be
/// quoting a rate over an interval it made up.
#[test]
fn a_diff_reports_the_span_it_actually_counted() {
    let (_tmp, data) = three_block_store();
    let report = diff(&data, &[]);

    for window in ["baseline", "current"] {
        let c = &report[window];
        assert_eq!(c["blocks"], 1, "{window}: {c:#}");
        assert_eq!(c["rows"], BLOCK, "{window}: {c:#}");
        let counted = c["counted"].as_object().expect("a counted span");
        assert!(
            counted["since_ns"].as_u64().unwrap() >= c["requested"]["since_ns"].as_u64().unwrap(),
            "{window}: the blocks counted must sit inside the window asked for: {c:#}"
        );
        assert!(
            counted["until_ns"].as_u64().unwrap() <= c["requested"]["until_ns"].as_u64().unwrap(),
            "{window}: {c:#}"
        );
    }
    assert_eq!(
        report["blocks_in_both"], 0,
        "these two windows are separated by a block boundary"
    );
}

#[test]
fn first_seen_answers_without_decoding_a_block() {
    let (_tmp, data) = three_block_store();
    let report = json(&[
        "--data",
        data.to_str().unwrap(),
        "first-seen",
        "upstream timeout",
        "--json",
    ]);

    assert_eq!(report["stats"]["blocks_decoded"], 0, "{report:#}");
    assert_eq!(report["stats"]["bytes_decoded"], 0, "{report:#}");
    assert_eq!(report["stats"]["day_files_opened"], 0, "{report:#}");

    let row = &report["rows"][0];
    assert!(
        row["template"]
            .as_str()
            .unwrap()
            .contains("upstream timeout"),
        "{row:#}"
    );
    assert_eq!(row["first_block_present"], true, "{row:#}");
    // The template first appears in block 2, so its first sighting is that
    // block's oldest row.
    assert_eq!(
        row["first_seen_ns"].as_u64().unwrap(),
        BASE_NS + (BLOCK as u64 + 1) * STEP_NS,
        "{row:#}"
    );
    // Repeats included: 20 rows in block 2 and 100 in block 3.
    assert_eq!(row["lifetime_count"], 120, "{row:#}");
}

/// A table retention does not prune.
///
/// Retention deletes a day file and its two SQLite sidecars, which is
/// exactly what happens here. Afterwards the blocks are gone, a query over
/// the window finds nothing, and `first-seen` still gives the same answer
/// it gave before.
#[test]
fn first_seen_outlives_the_day_file_it_points_at() {
    let (_tmp, data) = three_block_store();
    let before = json(&[
        "--data",
        data.to_str().unwrap(),
        "first-seen",
        "upstream timeout",
        "--json",
    ]);

    let mut deleted = 0;
    for entry in std::fs::read_dir(&data).expect("read the data directory") {
        let path = entry.expect("a directory entry").path();
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        if name.starts_with("logs-") {
            std::fs::remove_file(&path).expect("delete a day file");
            deleted += 1;
        }
    }
    assert!(deleted > 0, "the fixture had no day file to delete");

    // A scan of the window the answer names now finds nothing: no block, no
    // row, no group. The registry still names the template that was there.
    //
    // Asserted on the counts, not on an absent body: an aggregate matching
    // nothing still prints its summary with counts at zero, since an empty
    // body can't be told apart from a request that never ran.
    let (since, until) = block_window(2);
    let scanned = ok(&[
        "--data",
        data.to_str().unwrap(),
        "query",
        "--group-by",
        "template",
        "--since",
        &since,
        "--until",
        &until,
        "--limit",
        "1",
        "--json",
    ]);
    let sm: Value =
        serde_json::from_str(scanned.trim()).unwrap_or_else(|e| panic!("not JSON: {e}\n{scanned}"));
    let sm = &sm["_summary"];
    assert_eq!(
        scanned.lines().count(),
        1,
        "no rows, one summary: {scanned}"
    );
    assert_eq!(
        sm["blocks_decoded"], 0,
        "the blocks really are gone: {scanned}"
    );
    assert_eq!(sm["matched"], 0, "{scanned}");
    assert_eq!(sm["groups"].as_array().map(Vec::len), Some(0), "{scanned}");

    let after = json(&[
        "--data",
        data.to_str().unwrap(),
        "first-seen",
        "upstream timeout",
        "--json",
    ]);
    let (a, b) = (&before["rows"][0], &after["rows"][0]);
    for field in [
        "template_id",
        "first_seen_ns",
        "last_seen_ns",
        "lifetime_count",
    ] {
        assert_eq!(a[field], b[field], "{field} changed when the blocks went");
    }
    assert_eq!(
        b["first_block_present"], false,
        "the day file is gone and the report has to say so: {b:#}"
    );
}

#[test]
fn first_seen_needs_something_to_look_up() {
    let (_tmp, data) = three_block_store();
    let msg = fails(&["--data", data.to_str().unwrap(), "first-seen"]);
    assert!(msg.contains("--id"), "{msg}");
}

/// Two services, one store, so a facet has something to distinguish.
fn two_service_store() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().expect("temp dir");
    let data = tmp.path().join("data");

    let checkout = tmp.path().join("checkout.log");
    std::fs::write(&checkout, format!("{}\n", heartbeats(0, 200).join("\n"))).expect("write");
    ingest(&data, &checkout, "checkout");

    let payments = tmp.path().join("payments.log");
    let mut lines = cache_misses(100);
    lines.extend(burst(TIMEOUT, 100));
    std::fs::write(&payments, format!("{}\n", lines.join("\n"))).expect("write");
    ingest(&data, &payments, "payments");

    (tmp, data)
}

/// The window every block in the fixture falls inside, so a facet and a scan
/// are looking at the same rows.
fn whole_store() -> (String, String) {
    (iso(BASE_NS + STEP_NS), iso(BASE_NS + 999_000_000))
}

#[test]
fn facets_count_what_a_full_scan_counts_without_reading_a_payload() {
    let (_tmp, data) = two_service_store();
    let (since, until) = whole_store();
    let report = json(&[
        "--data",
        data.to_str().unwrap(),
        "facets",
        "--since",
        &since,
        "--until",
        &until,
        "--json",
    ]);

    assert_eq!(report["stats"]["blocks_decoded"], 0, "{report:#}");
    assert_eq!(report["stats"]["bytes_decoded"], 0, "{report:#}");

    let mut got: Vec<(String, u64)> = report["rows"]
        .as_array()
        .expect("rows")
        .iter()
        .map(|r| {
            (
                r["name"].as_str().unwrap().to_string(),
                r["rows"].as_u64().unwrap(),
            )
        })
        .collect();
    got.sort();
    assert_eq!(
        got,
        scan_groups(&data, "service", &(since, until)),
        "a facet disagrees with a scan of the same window"
    );
    assert_eq!(report["distinct"], 2, "{report:#}");
}

#[test]
fn a_facet_filter_selects_inside_a_block_not_only_between_them() {
    let (_tmp, data) = two_service_store();
    let (since, until) = whole_store();
    let facets = |extra: &[&str]| -> Value {
        let mut args = vec![
            "--data",
            data.to_str().unwrap(),
            "facets",
            "--since",
            &since,
            "--until",
            &until,
            "--json",
        ];
        args.extend_from_slice(extra);
        json(&args)
    };

    let one = facets(&["--service", "payments"]);
    assert_eq!(one["distinct"], 1, "{one:#}");
    assert_eq!(one["rows"][0]["name"], "payments", "{one:#}");
    assert_eq!(one["rows"][0]["rows"], 200, "{one:#}");

    // A name nothing was ever sent under is a filter nothing matches, not an
    // error and not everything.
    let none = facets(&["--service", "nowhere"]);
    assert_eq!(none["distinct"], 0, "{none:#}");

    // Ingested files carry no host, and an empty cell would read as a bug.
    let hosts = facets(&["--field", "host"]);
    assert_eq!(hosts["rows"][0]["name"], "(no host)", "{hosts:#}");
}

/// A host-less row has one name across both commands, and a `--host` value
/// that reaches it.
///
/// The assertion compares the two commands' answers instead of pinning two
/// literals: the label is whatever they agree on, and the test fails if
/// they stop agreeing, not if someone renames the bucket. Most of a
/// file-ingested store has no `host.name` at all, so this bucket matters.
#[test]
fn a_host_less_row_is_one_name_in_both_commands_and_a_filter_reaches_it() {
    let (_tmp, data) = two_service_store();
    let (since, until) = whole_store();
    let facets = |extra: &[&str]| -> Value {
        let mut args = vec![
            "--data",
            data.to_str().unwrap(),
            "facets",
            "--since",
            &since,
            "--until",
            &until,
            "--json",
        ];
        args.extend_from_slice(extra);
        json(&args)
    };

    let grouped = scan_groups(&data, "host", &(since.clone(), until.clone()));
    assert_eq!(grouped.len(), 1, "the fixture has no hosts at all");
    let listed = facets(&["--field", "host"]);
    assert_eq!(
        listed["rows"][0]["name"].as_str().unwrap(),
        grouped[0].0,
        "`--group-by host` and `facets --field host` name one bucket two ways\n{listed:#}"
    );
    assert_eq!(listed["rows"][0]["rows"].as_u64().unwrap(), grouped[0].1);

    // And the rows are selectable. The empty string is what the `hosts`
    // table stores for them, the one value that means the same thing to
    // both commands: the label is not a filter, and must not become one.
    let filtered = scan_groups(&data, "host", &(since.clone(), until.clone()));
    let by_host = ok(&[
        "--data",
        data.to_str().unwrap(),
        "query",
        "--host",
        "",
        "--since",
        &since,
        "--until",
        &until,
        "--group-by",
        "host",
        "--limit",
        "1",
        "--json",
    ]);
    let counted: u64 = by_host
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find_map(|v| v.get("_summary").cloned())
        .expect("a --group-by summary")["groups"][0]["n"]
        .as_u64()
        .expect("a group count");
    assert_eq!(
        counted, filtered[0].1,
        "`--host ''` must return the rows the same store lists as {}",
        grouped[0].0
    );
    assert_eq!(facets(&["--field", "host", "--host", ""])["distinct"], 1);
}

/// A store whose summaries have holes must not answer from them.
///
/// The failure this guards against is specific: these tables answer "no rows"
/// for a block that has none, which is indistinguishable from "no matching
/// rows". A diff over an unindexed store would report every template as gone.
#[test]
fn a_stale_summary_index_is_refused_by_all_three() {
    let (_tmp, data) = three_block_store();
    let (b_since, b_until) = block_window(3);
    let (since, until) = whole_store();

    let conn = rusqlite::Connection::open(data.join("meta.db")).expect("open meta.db");
    conn.execute("DELETE FROM meta WHERE key = 'meta_index_version'", [])
        .expect("clear the version stamp");
    drop(conn);

    let commands: [Vec<&str>; 3] = [
        vec!["diff", "--since", &b_since, "--until", &b_until],
        vec!["first-seen", "upstream timeout"],
        vec!["facets", "--since", &since, "--until", &until],
    ];
    for command in &commands {
        let mut args = vec!["--data", data.to_str().unwrap()];
        args.extend(command.iter().copied());
        let msg = fails(&args);
        assert!(
            msg.contains("reindex"),
            "{command:?} refused without naming the repair: {msg}"
        );
    }

    // And a rebuild puts all three back.
    ok(&["--data", data.to_str().unwrap(), "reindex"]);
    for command in &commands {
        let mut args = vec!["--data", data.to_str().unwrap()];
        args.extend(command.iter().copied());
        ok(&args);
    }
}
