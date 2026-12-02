//! `logpress detect`, driven through the shipped binary.
//!
//! Like `e2e.rs` and `advise.rs` these run the real command instead of calling
//! the module in process, because the claim under test is the one a user gets:
//! run it on a store, believe what it prints.
//!
//! Four assertions carry the design:
//!
//!  * the two default detectors open no block payload and no day file, so a
//!    detector can be run on a schedule without paying for a scan;
//!  * a service that has done the same thing all week produces nothing;
//!  * every card shows the arithmetic it rests on: "normal for X is A plus or
//!    minus B, this is C";
//!  * a store too young to have an opinion about this hour of the week says so
//!    on every card it prints.
//!
//! The unit-level cases are inside `crates/detect/src/rules.rs` and run from
//! that crate's own tests.

mod common;

use common::{logpress, post_otlp_logs, short_socket_path, wait_for_events, Agent};
use std::path::{Path, PathBuf};
use std::time::Duration;

const MINUTE_NS: u64 = 60_000_000_000;
const INFO: i64 = 9;
const ERROR: i64 = 17;

/// The most recent whole minute, so nothing lands in a minute still in
/// progress and the arithmetic in the test matches the arithmetic in the store.
fn last_whole_minute() -> u64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("the clock is after 1970")
        .as_nanos() as u64;
    (now / MINUTE_NS) * MINUTE_NS
}

fn record(ts: u64, severity: i64, body: String) -> serde_json::Value {
    serde_json::json!({
        "timeUnixNano": ts.to_string(),
        "observedTimeUnixNano": ts.to_string(),
        "severityNumber": severity,
        "body": {"stringValue": body},
    })
}

fn traced(ts: u64, severity: i64, body: String, trace: &str) -> serde_json::Value {
    serde_json::json!({
        "timeUnixNano": ts.to_string(),
        "observedTimeUnixNano": ts.to_string(),
        "severityNumber": severity,
        "body": {"stringValue": body},
        "traceId": trace,
    })
}

fn resource_logs(service: &str, records: Vec<serde_json::Value>) -> serde_json::Value {
    serde_json::json!({
        "resource": {"attributes": [
            {"key": "service.name", "value": {"stringValue": service}}
        ]},
        "scopeLogs": [{"scope": {"name": "app"}, "logRecords": records}],
    })
}

/// Post one export per service in chunks the receiver will accept, then wait
/// for the whole lot to be stored and stop the agent so everything is sealed
/// and counted.
fn store_from(dir: &Path, groups: Vec<serde_json::Value>, total: u64) {
    let otlp = short_socket_path().with_extension("otlp");
    let _ = std::fs::remove_file(&otlp);
    let mut agent = Agent::start_with(dir, |c| {
        c.arg("--otlp-listen")
            .arg(format!("unix:{}", otlp.display()));
    });
    for group in groups {
        post_otlp_logs(
            &otlp,
            &serde_json::json!({"resourceLogs": [group]}).to_string(),
        );
    }
    wait_for_events(
        dir,
        total,
        Duration::from_secs(60),
        "the detect corpus never reached the store",
    );
    // SIGTERM, not SIGKILL: the command that follows reads a store no
    // process owns, which is the state an operator runs it in.
    agent.stop();
    let _ = std::fs::remove_file(&otlp);
}

/// Two days of minute traffic for two services.
///
/// `checkout` runs at four rows a minute and then takes a burst of four hundred
/// in the last whole minute, a third of it at ERROR. `payments` runs at four
/// rows a minute for the whole two days and never varies, which is the control:
/// a detector that reports anything about it is reporting noise.
fn two_services(dir: &Path) {
    const MINUTES: u64 = 2 * 24 * 60;
    const PER_MINUTE: u64 = 4;
    const BURST: u64 = 400;
    let last = last_whole_minute();
    let first = last - (MINUTES - 1) * MINUTE_NS;

    let mut groups = Vec::new();
    let mut total = 0u64;
    for service in ["checkout", "payments"] {
        // Chunked by day, so no single export is megabytes.
        for day in 0..2u64 {
            let mut rows = Vec::new();
            for m in 0..MINUTES / 2 {
                let minute = day * (MINUTES / 2) + m;
                let at = first + minute * MINUTE_NS;
                let bursting = service == "checkout" && at == last;
                let n = if bursting { BURST } else { PER_MINUTE };
                for i in 0..n {
                    let severity = if bursting && i % 3 == 0 { ERROR } else { INFO };
                    rows.push(record(
                        at + i * 1_000_000,
                        severity,
                        format!("{service} handled request {minute}/{i} in {} ms", i % 97),
                    ));
                }
            }
            total += rows.len() as u64;
            groups.push(resource_logs(service, rows));
        }
    }
    store_from(dir, groups, total);
}

fn detect(dir: &Path, args: &[&str]) -> (String, String) {
    let out = logpress()
        .arg("--data")
        .arg(dir)
        .arg("detect")
        .args(args)
        .output()
        .expect("run detect");
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        out.status.success(),
        "detect {args:?} failed:\n{stderr}\n{stdout}"
    );
    (stdout, stderr)
}

fn cards(stdout: &str) -> Vec<serde_json::Value> {
    stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("card {l}: {e}")))
        .collect()
}

/// The gate the whole design rests on: the detectors that are meant to run on a
/// timer read `meta.db` and nothing else.
///
/// A detector that has to scan cannot be run every minute, so it is not a
/// detector, it is a report. Path novelty and resource drift are behind flags
/// because they cannot make this claim.
#[test]
fn the_detectors_that_run_on_a_timer_open_no_block_and_no_day_file() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("data");
    two_services(&dir);

    let (_, explain) = detect(&dir, &["--since", "30m", "--history", "3d", "--explain"]);
    assert!(
        explain.contains("opened 0 day file(s), read 0 block payload(s)"),
        "the default detectors read a block:\n{explain}"
    );
    assert!(
        explain.contains("decoded 0 event(s)"),
        "the default detectors decoded a row:\n{explain}"
    );
    // And it did read something, or the claim above is true of a command that
    // did no work.
    let rollup_rows: u64 = explain
        .split("read ")
        .nth(1)
        .and_then(|s| s.split(' ').next())
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    assert!(
        rollup_rows > 1_000,
        "only {rollup_rows} rollup rows:\n{explain}"
    );
}

/// The burst is found, the flat service is not, and the card says how it got
/// there.
#[test]
fn a_burst_is_found_with_its_arithmetic_and_a_flat_service_is_left_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("data");
    two_services(&dir);

    let (stdout, _) = detect(&dir, &["--since", "30m", "--history", "3d", "--json"]);
    let cards = cards(&stdout);
    assert!(!cards.is_empty(), "the burst was not found");

    let services: Vec<&str> = cards
        .iter()
        .flat_map(|c| c["services"].as_array().unwrap())
        .map(|s| s.as_str().unwrap())
        .collect();
    assert!(services.contains(&"checkout"), "{services:?}");
    assert!(
        !services.contains(&"payments"),
        "a service that never varied was reported: {services:?}"
    );

    // Every card shows its derivation. A score with no arithmetic under it is a
    // card nobody can disagree with, which is the failure mode this whole lane
    // exists to avoid.
    for card in &cards {
        let evidence = card["evidence"].as_str().unwrap();
        assert!(
            evidence.contains("normal for")
                && evidence.contains("plus or minus")
                && evidence.contains("this is"),
            "no arithmetic on the card: {evidence}"
        );
        let terms = card["score_terms"].as_array().unwrap();
        assert_eq!(terms.len(), 6, "every term of the score has to be printed");
        for term in terms {
            assert!(
                !term["why"].as_str().unwrap().is_empty(),
                "a term with no sentence: {term}"
            );
        }
    }

    // The burst was a third ERROR rows, so both signals should have fired: the
    // service's volume and the service's failures.
    let kinds: Vec<&str> = cards
        .iter()
        .flat_map(|c| {
            c["members"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| m["kind"].as_str().unwrap())
        })
        .collect();
    assert!(kinds.contains(&"rate-shift"), "{kinds:?}");
    assert!(kinds.contains(&"error-rate"), "{kinds:?}");
}

/// A store two days old has no opinion about Tuesday 14:00 in particular, and
/// has to say so.
///
/// A detector that is confidently wrong for its first two months is worse
/// than no detector.
#[test]
fn a_store_too_young_to_know_this_hour_of_the_week_says_so_on_every_card() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("data");
    two_services(&dir);

    let (stdout, _) = detect(&dir, &["--since", "30m", "--history", "3d", "--json"]);
    let cards = cards(&stdout);
    assert!(!cards.is_empty());
    for card in &cards {
        assert!(
            card["evidence"].as_str().unwrap().contains("provisional"),
            "a two-day-old store claimed a warm band: {}",
            card["evidence"]
        );
        let certainty = card["score_terms"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["term"] == "certainty")
            .expect("a certainty term");
        assert!(
            certainty["why"].as_str().unwrap().contains("not warm"),
            "{certainty}"
        );
    }

    // And the band view says the same thing from the other side: it names how
    // many visits the bucket has had, which is what warm-up is counted in.
    let (bands, _) = detect(&dir, &["--since", "30m", "--history", "3d", "--bands"]);
    assert!(bands.contains("checkout"), "{bands}");
    assert!(bands.contains("Provisional"), "{bands}");
    assert!(bands.contains("visit"), "{bands}");
}

/// Suppression is the operator's own escape hatch and it has to survive the
/// process that wrote it.
#[test]
fn a_suppressed_subject_stops_appearing_and_is_counted_instead() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("data");
    let rules: PathBuf = tmp.path().join("suppressions");
    two_services(&dir);

    let (stdout, _) = detect(&dir, &["--since", "30m", "--history", "3d", "--json"]);
    let first = cards(&stdout);
    let subject = first[0]["subject"].as_str().unwrap().to_string();

    let (_, _) = detect(
        &dir,
        &[
            "--since",
            "30m",
            "--history",
            "3d",
            "--suppressions",
            rules.to_str().unwrap(),
            "--suppress",
            &format!("*:{subject}:30:known noisy"),
        ],
    );
    assert!(rules.exists(), "the rule was not written");

    let (stdout, explain) = detect(
        &dir,
        &[
            "--since",
            "30m",
            "--history",
            "3d",
            "--suppressions",
            rules.to_str().unwrap(),
            "--json",
            "--explain",
        ],
    );
    let after = cards(&stdout);
    // The lead of every card, and every member of every card: a rule on one
    // subject has to hold wherever that subject turns up, not only where it
    // happened to be named first.
    for card in &after {
        assert_ne!(
            card["subject"],
            subject.as_str(),
            "a suppressed subject came back"
        );
        for member in card["members"].as_array().unwrap() {
            assert!(
                member["signal"] != first[0]["signal"],
                "a suppressed subject came back as a member of another card"
            );
        }
    }
    // Counted, not silently dropped, so suppression is visible.
    assert!(
        !explain.contains("0 suppressed,"),
        "suppression was silent:\n{explain}"
    );
    assert!(
        explain.contains("known noisy"),
        "the reason a rule was written is part of the explanation:\n{explain}"
    );
}

/// A path that happens once is not news; a path that starts happening is.
///
/// Reporting every first sighting makes a first-occurrence signal fire
/// constantly: most real paths are taken exactly once and never again.
#[test]
fn a_request_path_is_reported_once_it_recurs_and_never_on_its_first_sighting() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("data");
    let last = last_whole_minute();
    let first = last - 240 * MINUTE_NS;

    // Each line carries a number so the miner gives it a template of its own:
    // a path is a sequence of template ids, and two bodies the miner merges are
    // one step whatever they say.
    let accepted = |n: u64| format!("worker accepted job {n} from queue alpha");
    let wrote = |n: u64| format!("worker wrote result {n} to disk in {} ms", n % 31);
    let rolled = |n: u64| format!("worker rolled back transaction {n} and released 4 locks");
    let deadline = |n: u64| format!("worker gave up on job {n} after 30000 ms of deadline");

    let mut rows = Vec::new();
    // Four hours of requests down the ordinary path, one a minute right up to
    // the end, so nothing goes quiet and the only thing to report is a path.
    for i in 0..241u64 {
        let at = first + i * MINUTE_NS;
        let trace = format!("{:032x}", i + 1);
        rows.push(traced(at, INFO, accepted(i), &trace));
        rows.push(traced(at + 1_000_000, INFO, wrote(i), &trace));
    }
    // One request down a path nobody has taken, and never again.
    let once = format!("{:032x}", 900u64);
    rows.push(traced(last - 20 * MINUTE_NS, INFO, accepted(900), &once));
    rows.push(traced(
        last - 20 * MINUTE_NS + 1_000_000,
        INFO,
        rolled(900),
        &once,
    ));
    // And another path, taken twice, which is the one that should be reported.
    //
    // The second request's lines are written in reverse. A block keeps rows in
    // the order they arrived, OTLP permits them to arrive out of order, and a
    // path is a sequence: if the detector reads a trace's lines in storage
    // order instead of timestamp order, these two are different paths,
    // neither reaches a second sighting, and nothing is reported.
    for (n, offset, scrambled) in [(901u64, 10u64, false), (902, 5, true)] {
        let trace = format!("{n:032x}");
        let at = last - offset * MINUTE_NS;
        let mut lines = vec![
            traced(at, INFO, accepted(n), &trace),
            traced(at + 1_000_000, INFO, deadline(n), &trace),
            traced(at + 2_000_000, INFO, wrote(n), &trace),
        ];
        if scrambled {
            lines.reverse();
        }
        rows.extend(lines);
    }
    let total = rows.len() as u64;
    store_from(&dir, vec![resource_logs("worker", rows)], total);

    let (stdout, explain) = detect(
        &dir,
        &[
            "--since",
            "30m",
            "--history",
            "8h",
            "--paths",
            "--json",
            "--explain",
        ],
    );
    let cards = cards(&stdout);
    let novel: Vec<&serde_json::Value> = cards
        .iter()
        .filter(|c| {
            c["members"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["kind"] == "first-occurrence")
        })
        .collect();
    assert_eq!(
        novel.len(),
        1,
        "exactly the path that recurred should be reported, and the request whose \
         lines arrived out of order is the same path as the one whose did \
         not:\n{stdout}\n{explain}"
    );
    let card = novel[0];
    let member = card["members"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["kind"] == "first-occurrence")
        .unwrap();
    assert!(
        member["evidence"]
            .as_str()
            .unwrap()
            .contains("never seen before in"),
        "{member}"
    );
    assert!(
        member["signal"]
            .as_str()
            .unwrap()
            .contains("request path of"),
        "a fingerprint on its own is not something a person can act on: {member}"
    );
    // This one does read blocks, and says so.
    assert!(
        !explain.contains("read 0 block payload(s)"),
        "--paths cannot answer without decoding:\n{explain}"
    );
    assert!(explain.contains("distinct request path(s)"), "{explain}");
}

/// A gauge that climbs is drift; a gauge that sits still is not.
///
/// This is the one class whose numbers have to be read back out of a row's
/// body, because a metric value is stored as text and no counter holds it. The
/// detector is the same one the row counters use, with the metric's own value
/// substituted for the count.
#[test]
fn a_gauge_that_climbs_is_reported_and_one_that_sits_still_is_not() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("data");
    let last = last_whole_minute();
    let first = last - 600 * MINUTE_NS;

    let mut rows = Vec::new();
    for m in 0..600u64 {
        let at = first + m * MINUTE_NS;
        // Ten hours flat at half a gigabyte, then the last five minutes at four
        // times that. Written the way `logpress_otlp::metrics` writes a data point: the
        // body is the name and the number, and the kind is an attribute.
        let used = if m >= 595 {
            2_147_483_648u64
        } else {
            536_870_912 + (m % 7) * 1024
        };
        rows.push(metric_row(at, "jvm.memory.used", used));
        rows.push(metric_row(at + 1_000, "jvm.threads.live", 40 + (m % 3)));
    }
    let total = rows.len() as u64;
    store_from(&dir, vec![resource_logs("checkout", rows)], total);

    let (stdout, explain) = detect(
        &dir,
        &[
            "--since",
            "10m",
            "--history",
            "12h",
            "--metrics",
            "--json",
            "--explain",
        ],
    );
    let cards = cards(&stdout);
    let signals: Vec<&str> = cards
        .iter()
        .flat_map(|c| c["members"].as_array().unwrap())
        .filter(|m| m["kind"] == "resource-drift")
        .map(|m| m["signal"].as_str().unwrap())
        .collect();
    assert!(
        signals.iter().any(|s| s.contains("jvm.memory.used")),
        "the gauge that quadrupled was not reported:\n{stdout}\n{explain}"
    );
    assert!(
        !signals.iter().any(|s| s.contains("jvm.threads.live")),
        "a gauge that barely moved was reported: {signals:?}"
    );

    // The sentence has to be in the series' own units, not in whatever integer
    // the baseline binned it as.
    let drift = cards
        .iter()
        .flat_map(|c| c["members"].as_array().unwrap())
        .find(|m| m["signal"].as_str().unwrap().contains("jvm.memory.used"))
        .unwrap();
    // Reported in the series' own units, not in whatever integer the baseline
    // binned it as. The step keeps three significant figures, so the number is
    // 2.147e9 and not 2,147,483,648 exactly.
    let evidence = drift["evidence"].as_str().unwrap();
    assert!(evidence.contains("2147"), "{evidence}");
    assert!(
        evidence.contains("53") && !evidence.contains("this is 4"),
        "the band has to be in the same units as the reading: {evidence}"
    );
    assert!(explain.contains("metric point(s)"), "{explain}");
}

/// A reading after `--until` is not reported, even though its block is read.
///
/// Blocks are pruned by the span they cover, not row by row, so a block that
/// overlaps the window hands over rows outside it. Nothing dropped them, so a
/// spike after the requested end could be reported as a finding dated after the
/// end the caller asked for. The declared scan already refused those; this is
/// the same refusal on the metrics path.
#[test]
fn a_gauge_that_spikes_after_the_window_is_not_reported() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("data");
    let last = last_whole_minute();
    let first = last - 600 * MINUTE_NS;

    // Flat for ten hours, then four times higher for the last five minutes.
    // One block covers the lot, so the spike arrives whatever the window says.
    let mut rows = Vec::new();
    for m in 0..600u64 {
        let at = first + m * MINUTE_NS;
        let used = if m >= 595 {
            2_147_483_648u64
        } else {
            536_870_912 + (m % 7) * 1024
        };
        rows.push(metric_row(at, "jvm.memory.used", used));
    }
    let total = rows.len() as u64;
    store_from(&dir, vec![resource_logs("checkout", rows)], total);

    // The window ends ten minutes ago. The spike is in the last five.
    let (stdout, explain) = detect(
        &dir,
        &[
            "--since",
            "60m",
            "--until",
            "10m",
            "--history",
            "12h",
            "--metrics",
            "--json",
            "--explain",
        ],
    );
    let found = cards(&stdout);
    let reported: Vec<&str> = found
        .iter()
        .flat_map(|c| c["members"].as_array().unwrap())
        .filter(|m| m["kind"] == "resource-drift")
        .map(|m| m["signal"].as_str().unwrap())
        .collect();
    assert!(
        reported.is_empty(),
        "a reading after --until was reported: {reported:?}\n{stdout}\n{explain}"
    );
}

/// A metric data point, in the OTLP shape `logpress_otlp::metrics` turns into a row.
fn metric_row(ts: u64, name: &str, value: u64) -> serde_json::Value {
    serde_json::json!({
        "timeUnixNano": ts.to_string(),
        "observedTimeUnixNano": ts.to_string(),
        "severityNumber": INFO,
        "body": {"stringValue": format!("{name} {value}")},
        "attributes": [
            {"key": "logpress.metric.kind", "value": {"intValue": "1"}}
        ],
    })
}

/// Four services, each steady for three hours and then bursting in the last
/// whole minute. Nothing joins them into one incident: a card groups on a
/// shared service, route or trace, and these share none of the three.
fn four_bursting_services(dir: &Path) {
    const MINUTES: u64 = 3 * 60;
    let last = last_whole_minute();
    let first = last - (MINUTES - 1) * MINUTE_NS;
    let mut groups = Vec::new();
    let mut total = 0u64;
    for service in ["alpha", "beta", "gamma", "delta"] {
        let mut rows = Vec::new();
        for m in 0..MINUTES {
            let at = first + m * MINUTE_NS;
            let n = if at == last { 200 } else { 4 };
            for i in 0..n {
                rows.push(record(
                    at + i * 1_000_000,
                    INFO,
                    format!("{service} handled request {m}/{i} in {} ms", i % 97),
                ));
            }
        }
        total += rows.len() as u64;
        groups.push(resource_logs(service, rows));
    }
    store_from(dir, groups, total);
}

/// The list is short whatever the pile is. A list longer than a screen is a
/// pager again, which is the thing this lane exists not to be.
#[test]
fn the_list_is_capped_and_a_shorter_cap_is_obeyed() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("data");
    four_bursting_services(&dir);

    let (all, _) = detect(&dir, &["--since", "10m", "--history", "6h", "--json"]);
    assert!(
        cards(&all).len() >= 4,
        "the fixture has to produce more cards than the cap, got {}",
        cards(&all).len()
    );

    let (capped, _) = detect(
        &dir,
        &[
            "--since",
            "10m",
            "--history",
            "6h",
            "--limit",
            "2",
            "--json",
        ],
    );
    assert_eq!(cards(&capped).len(), 2, "--limit 2 printed something else");

    // The cards that survive the cap are the best ones, not the first two the
    // reducer happened to build.
    let best: Vec<f64> = cards(&all)
        .iter()
        .take(2)
        .map(|c| c["score"].as_f64().unwrap())
        .collect();
    let kept: Vec<f64> = cards(&capped)
        .iter()
        .map(|c| c["score"].as_f64().unwrap())
        .collect();
    assert_eq!(best, kept);

    // And the human form says how much was cut, so the cap is visible rather
    // than a silent truncation.
    let (text, _) = detect(&dir, &["--since", "10m", "--history", "6h", "--limit", "2"]);
    assert!(text.starts_with("2 cards from "), "{text}");
}

/// A store the rollup does not cover cannot be detected on. A zero from a
/// range with no counters reads exactly like a quiet hour.
#[test]
fn a_store_with_no_counters_is_refused_rather_than_answered() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("data");
    two_services(&dir);
    // The state a store written before the rollup existed is in.
    let meta = rusqlite::Connection::open(dir.join("meta.db")).unwrap();
    meta.execute("DELETE FROM meta WHERE key = 'rollup_version'", [])
        .unwrap();
    drop(meta);

    let out = logpress()
        .arg("--data")
        .arg(&dir)
        .arg("detect")
        .output()
        .expect("run detect");
    assert!(!out.status.success(), "an uncounted store answered anyway");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("no complete minute rollup"), "{err}");
    assert!(
        err.contains("reindex"),
        "the message has to say the fix: {err}"
    );
}

/// One OTLP attribute.
fn attr(key: &str, value: serde_json::Value) -> serde_json::Value {
    serde_json::json!({"key": key, "value": value})
}

fn string(v: &str) -> serde_json::Value {
    serde_json::json!({"stringValue": v})
}

/// A declared-anomaly record exactly as `@logpress/otel` writes it: the
/// rendered body a person reads, the message template beside it in
/// `{OriginalFormat}`, the template's arguments as named attributes, and the
/// reserved keys `docs/ANOMALY-ATTRIBUTES.md` defines.
///
/// Written out instead of described: the contract is normative for both ends,
/// and the detector is built against the document, not the SDK.
fn declared(
    ts: u64,
    severity: i64,
    body: &str,
    template: &str,
    trace: Option<&str>,
    mut attrs: Vec<serde_json::Value>,
) -> serde_json::Value {
    attrs.push(attr("{OriginalFormat}", string(template)));
    let mut record = serde_json::json!({
        "timeUnixNano": ts.to_string(),
        "observedTimeUnixNano": ts.to_string(),
        "severityNumber": severity,
        "body": {"stringValue": body},
        "attributes": attrs,
    });
    if let Some(trace) = trace {
        record["traceId"] = serde_json::Value::String(trace.to_string());
    }
    record
}

fn invariant_row(ts: u64, name: &str, held: bool) -> serde_json::Value {
    let word = if held { "held" } else { "violated" };
    declared(
        ts,
        if held { INFO } else { ERROR },
        &format!("invariant {name} {word}"),
        &format!("invariant {{logpress.anomaly.name}} {word}"),
        None,
        vec![
            attr("logpress.anomaly.name", string(name)),
            attr("logpress.anomaly.class", string("invariant")),
            attr(
                "logpress.anomaly.held",
                serde_json::json!({"boolValue": held}),
            ),
        ],
    )
}

fn checkpoint_row(ts: u64, name: &str, trace: &str) -> serde_json::Value {
    declared(
        ts,
        INFO,
        &format!("checkpoint {name}"),
        "checkpoint {logpress.anomaly.name}",
        Some(trace),
        vec![
            attr("logpress.anomaly.name", string(name)),
            attr("logpress.anomaly.class", string("checkpoint")),
        ],
    )
}

fn baseline_row(
    ts: u64,
    name: &str,
    value: serde_json::Value,
    rendered: &str,
) -> serde_json::Value {
    declared(
        ts,
        INFO,
        &format!("baseline {name} {rendered}"),
        "baseline {logpress.anomaly.name} {logpress.anomaly.value}",
        None,
        vec![
            attr("logpress.anomaly.name", string(name)),
            attr("logpress.anomaly.value", value),
            attr("logpress.anomaly.class", string("baseline")),
        ],
    )
}

/// Every member of every card, flattened, so a test can ask what was said
/// without caring how the reducer grouped it.
fn members(cards: &[serde_json::Value]) -> Vec<(String, String, String)> {
    cards
        .iter()
        .flat_map(|c| c["members"].as_array().unwrap())
        .map(|m| {
            (
                m["kind"].as_str().unwrap().to_string(),
                m["signal"].as_str().unwrap().to_string(),
                m["evidence"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

/// Four hours of a service that checks two invariants once a minute. One of
/// them fails five times inside the reported window; the other never fails,
/// and a detector that reports it is reporting that the application asserts
/// things.
fn a_service_that_asserts(dir: &Path) {
    const MINUTES: u64 = 4 * 60;
    let last = last_whole_minute();
    let first = last - (MINUTES - 1) * MINUTE_NS;
    let mut rows = Vec::new();
    for m in 0..MINUTES {
        let at = first + m * MINUTE_NS;
        // Ordinary traffic, so the store looks like a store and the counter
        // detectors have something to be quiet about.
        rows.push(record(
            at,
            INFO,
            format!("checkout handled request {m} in {} ms", m % 97),
        ));
        rows.push(invariant_row(at + 1_000, "cart.total_matches_lines", true));
        let held = !(MINUTES - 15..MINUTES - 10).contains(&m);
        rows.push(invariant_row(at + 2_000, "balance.non_negative", held));
    }
    let total = rows.len() as u64;
    store_from(dir, vec![resource_logs("checkout", rows)], total);
}

/// A violation is the strongest evidence this command can produce, and it is
/// still reported as a rate: the contract records both outcomes, so the count
/// has a denominator and can be compared with last week's.
#[test]
fn a_violated_invariant_becomes_a_card_that_shows_its_denominator() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("data");
    a_service_that_asserts(&dir);

    let (stdout, explain) = detect(
        &dir,
        &[
            "--since",
            "30m",
            "--history",
            "6h",
            "--declared",
            "--json",
            "--explain",
        ],
    );
    let cards = cards(&stdout);
    let declared: Vec<(String, String, String)> = members(&cards)
        .into_iter()
        .filter(|(kind, _, _)| kind == "invariant")
        .collect();
    assert_eq!(
        declared.len(),
        1,
        "the invariant that failed, and only that one:\n{stdout}\n{explain}"
    );
    let (_, signal, evidence) = &declared[0];
    assert_eq!(signal, "the invariant balance.non_negative");
    assert!(
        evidence.contains("did not hold 5"),
        "the violation count is wrong: {evidence}"
    );
    // A violation count with no denominator is not a rate and cannot be
    // compared with anything.
    let occurrences: u64 = evidence
        .split("was checked ")
        .nth(1)
        .and_then(|s| s.split(' ').next())
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    assert!(
        (25..=35).contains(&occurrences),
        "thirty minutes of once-a-minute checks, got {occurrences}: {evidence}"
    );

    // A violation is the top of the certainty ladder and the card has to say
    // why, in the same six terms every other card carries.
    let card = cards
        .iter()
        .find(|c| {
            c["members"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["kind"] == "invariant")
        })
        .unwrap();
    let terms = card["score_terms"].as_array().unwrap();
    assert_eq!(terms.len(), 6);

    assert!(
        explain.contains("2 invariant(s) checked"),
        "both invariants are counted, not only the one that failed:\n{explain}"
    );
}

/// Thirty-six requests reach every checkpoint and four stop after the second.
/// The four are the finding, and the thirty-six are the denominator.
#[test]
fn a_request_that_stopped_early_is_found_by_the_checkpoint_its_peers_reached() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("data");
    let last = last_whole_minute();
    let first = last - 25 * MINUTE_NS;

    let mut rows = Vec::new();
    for i in 0..40u64 {
        let at = first + (i % 25) * MINUTE_NS + i * 1_000_000;
        let trace = format!("{:032x}", i + 1);
        rows.push(checkpoint_row(at, "job.accepted", &trace));
        rows.push(checkpoint_row(at + 1_000, "job.processed", &trace));
        if i % 10 != 3 {
            rows.push(checkpoint_row(at + 2_000, "job.acked", &trace));
        }
    }
    let total = rows.len() as u64;
    store_from(&dir, vec![resource_logs("worker", rows)], total);

    let (stdout, explain) = detect(
        &dir,
        &[
            "--since",
            "40m",
            "--history",
            "2h",
            "--declared",
            "--json",
            "--explain",
        ],
    );
    let cards = cards(&stdout);
    let stopped: Vec<(String, String, String)> = members(&cards)
        .into_iter()
        .filter(|(kind, _, _)| kind == "stopped-early")
        .collect();
    assert_eq!(stopped.len(), 1, "one fork, one card:\n{stdout}\n{explain}");
    let (_, signal, evidence) = &stopped[0];
    assert_eq!(signal, "the checkpoint job.acked");
    assert_eq!(
        evidence,
        "4 of the 40 requests that reached job.processed never reached job.acked"
    );
    assert!(
        explain.contains("3 checkpoint(s) over 40 request(s), 4 of which stopped early"),
        "{explain}"
    );
}

/// A declared value has no fixed threshold, so it is judged against its own
/// history. A store too young to have an opinion about this hour of the week
/// has to say so, exactly as it does for a row counter.
#[test]
fn a_declared_baseline_gets_a_band_and_says_how_warm_it_is() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("data");
    const MINUTES: u64 = 10 * 60;
    let last = last_whole_minute();
    let first = last - (MINUTES - 1) * MINUTE_NS;

    let mut rows = Vec::new();
    for m in 0..MINUTES {
        let at = first + m * MINUTE_NS;
        // Ten hours of a queue holding about seven items, then five minutes of
        // four hundred.
        let items = if m >= MINUTES - 5 { 400 } else { 7 + (m % 3) };
        rows.push(baseline_row(
            at,
            "cart.items",
            serde_json::json!({"intValue": items.to_string()}),
            &items.to_string(),
        ));
        // And a double that never moves, which is the control.
        rows.push(baseline_row(
            at + 1_000,
            "checkout.seconds",
            serde_json::json!({"doubleValue": 0.25}),
            "0.25",
        ));
    }
    let total = rows.len() as u64;
    store_from(&dir, vec![resource_logs("checkout", rows)], total);

    let (stdout, explain) = detect(
        &dir,
        &[
            "--since",
            "10m",
            "--history",
            "12h",
            "--declared",
            "--json",
            "--explain",
        ],
    );
    let cards = cards(&stdout);
    let drifted: Vec<(String, String, String)> = members(&cards)
        .into_iter()
        .filter(|(kind, _, _)| kind == "declared-baseline")
        .collect();
    assert!(
        drifted.iter().any(|(_, s, _)| s == "checkout cart.items"),
        "the value that jumped was not reported:\n{stdout}\n{explain}"
    );
    assert!(
        !drifted
            .iter()
            .any(|(_, s, _)| s == "checkout checkout.seconds"),
        "a value that never moved was reported: {drifted:?}"
    );
    let (_, _, evidence) = drifted
        .iter()
        .find(|(_, s, _)| s == "checkout cart.items")
        .unwrap();
    assert!(
        evidence.contains("normal for")
            && evidence.contains("plus or minus")
            && evidence.contains("this is"),
        "no arithmetic on the card: {evidence}"
    );
    assert!(
        evidence.contains("provisional"),
        "a ten-hour-old store claimed a warm band: {evidence}"
    );
    assert!(
        explain.contains("2 baseline series over 1200 reading(s)"),
        "{explain}"
    );

    // And the band view says it from the other side: a declared value is a
    // signal like any other, with a level, a confidence and a visit count.
    let (bands, _) = detect(
        &dir,
        &[
            "--since",
            "10m",
            "--history",
            "12h",
            "--declared",
            "--bands",
        ],
    );
    assert!(bands.contains("checkout cart.items"), "{bands}");
    assert!(bands.contains("checkout checkout.seconds"), "{bands}");
    assert!(bands.contains("Provisional"), "{bands}");
    assert!(bands.contains("visit"), "{bands}");
}

/// Declared anomalies are behind a flag because nothing indexes
/// `logpress.anomaly.*`, so reading it means decoding rows. The same reason
/// puts `--paths` and `--metrics` behind flags, and the same scan serves all
/// three, so asking for a second one costs no second read.
#[test]
fn declared_anomalies_decode_blocks_and_share_the_scan_with_the_other_two() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("data");
    a_service_that_asserts(&dir);

    /// The number the counter line reports just before `unit`.
    fn counted(explain: &str, unit: &str) -> u64 {
        explain
            .split_once(unit)
            .and_then(|(before, _)| before.rsplit(' ').nth(1))
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("no {unit} in:\n{explain}"))
    }
    let payloads = |explain: &str| counted(explain, "block payload(s)");
    let records = |explain: &str| counted(explain, "declared record(s)\n");
    let window = ["--since", "30m", "--history", "6h", "--explain"];

    let (_, off) = detect(&dir, &window);
    assert_eq!(
        payloads(&off),
        0,
        "the default detectors read a block:\n{off}"
    );
    assert_eq!(
        records(&off),
        0,
        "declared anomalies ran without being asked for:\n{off}"
    );

    let (_, on) = detect(&dir, &[window.as_slice(), &["--declared"]].concat());
    assert!(
        payloads(&on) > 0,
        "--declared cannot answer without decoding:\n{on}"
    );
    assert_eq!(
        records(&on),
        480,
        "the store's declared records were not all read:\n{on}"
    );

    // The claim the flag rests on: a second detector on the same scan is
    // free of reads.
    let (_, metrics) = detect(&dir, &[window.as_slice(), &["--metrics"]].concat());
    let (_, both) = detect(
        &dir,
        &[window.as_slice(), &["--metrics", "--declared"]].concat(),
    );
    assert_eq!(
        payloads(&metrics),
        payloads(&both),
        "asking for both read more blocks than asking for one:\n{metrics}\n{both}"
    );
}
