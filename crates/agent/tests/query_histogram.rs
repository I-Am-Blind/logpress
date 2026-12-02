//! What a histogram counts, and how it counts it.
//!
//! Bucket counts come from a bit per stored row, which only agrees with a full
//! description of each row if a REPEAT lands in its own timestamp's bucket and
//! an out-of-order block still counts every row despite breaking the popcount
//! shortcut. The batches below are built to break exactly those two cases.
//!
//! The encoders here are hand-written, like `e2e.rs`'s own: a second
//! implementation of `docs/WIRE.md`, so it cannot agree with a bug the real
//! code shares with it.

mod common;

use common::{logpress, wait_for_ack, wait_for_events, Agent};
use std::io::Write;
use std::path::Path;
use std::process::Output;
use std::time::Duration;

const T_HELLO: u8 = 0x01;
const T_TEMPLATE_REG: u8 = 0x02;
const T_LOG_BATCH: u8 = 0x04;

/// 2023-11-14T22:13:20Z, on a whole second, so a one-second bucket boundary
/// falls exactly here and the expected counts below are arithmetic, not a
/// guess about rounding.
const BASE_NS: u64 = 1_700_000_000_000_000_000;

fn uvarint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn svarint(out: &mut Vec<u8>, v: i64) {
    uvarint(out, ((v << 1) ^ (v >> 63)) as u64);
}

fn wstr(out: &mut Vec<u8>, s: &str) {
    uvarint(out, s.len() as u64);
    out.extend_from_slice(s.as_bytes());
}

fn frame(ftype: u8, payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(payload.len() + 6);
    v.extend_from_slice(&((payload.len() + 2) as u32).to_le_bytes());
    v.push(0); // direction: to agent
    v.push(ftype);
    v.extend_from_slice(payload);
    v
}

fn hello(service: &str) -> Vec<u8> {
    let mut p = Vec::new();
    uvarint(&mut p, 3); // protocol version
    wstr(&mut p, service);
    wstr(&mut p, "inst-1");
    uvarint(&mut p, 4242);
    p.extend_from_slice(&BASE_NS.to_le_bytes());
    frame(T_HELLO, &p)
}

fn template_reg(site: u64, tmpl: &str, params: &[&str]) -> Vec<u8> {
    let mut p = Vec::new();
    uvarint(&mut p, site);
    wstr(&mut p, tmpl);
    uvarint(&mut p, params.len() as u64);
    for n in params {
        wstr(&mut p, n);
    }
    frame(T_TEMPLATE_REG, &p)
}

/// One batch against site 0, each record carrying one integer argument and a
/// severity.
///
/// Timestamps go in as absolute nanoseconds and come out as the signed deltas
/// the wire carries, so a `times` slice that goes backwards produces a block
/// that goes backwards; nothing between here and storage reorders them.
///
/// The severity is a closure, not a constant, so it is a parameter instead of
/// a second encoder: two hand-written encoders could disagree with each other
/// as well as with the code under test. Every caller but the window-split
/// corpus wants one severity and passes a closure that returns it.
fn log_batch(
    seq: u64,
    times: &[u64],
    arg: impl Fn(usize) -> i64,
    sev: impl Fn(usize) -> u8,
) -> Vec<u8> {
    let mut p = Vec::new();
    p.extend_from_slice(&seq.to_le_bytes());
    p.extend_from_slice(&times[0].to_le_bytes());
    uvarint(&mut p, times.len() as u64);
    let mut prev = times[0];
    for (i, t) in times.iter().enumerate() {
        svarint(&mut p, t.wrapping_sub(prev) as i64);
        prev = *t;
        p.push(sev(i));
        uvarint(&mut p, 0); // site 0
        p.push(0); // no trace or span id
        uvarint(&mut p, 1); // args
        p.push(1); // an integer
        svarint(&mut p, arg(i));
        uvarint(&mut p, 0); // attrs
    }
    frame(T_LOG_BATCH, &p)
}

/// Send one batch to a fresh agent and wait for it to reach the store.
fn ingest_over_the_wire(agent: &Agent, times: &[u64], arg: impl Fn(usize) -> i64) {
    ingest_over_the_wire_sev(agent, times, arg, |_| 9)
}

/// [`ingest_over_the_wire`], with a severity per row.
fn ingest_over_the_wire_sev(
    agent: &Agent,
    times: &[u64],
    arg: impl Fn(usize) -> i64,
    sev: impl Fn(usize) -> u8,
) {
    let mut sock = agent.connect();
    sock.write_all(&hello("checkout")).unwrap();
    sock.write_all(&template_reg(0, "handled task {n}", &["n"]))
        .unwrap();
    sock.write_all(&log_batch(1, times, arg, sev)).unwrap();
    sock.flush().unwrap();
    assert!(
        wait_for_ack(&mut sock, 1),
        "the agent never ACKed the batch"
    );
    wait_for_events(
        agent.dir(),
        times.len() as u64,
        Duration::from_secs(30),
        "the batch never reached storage",
    );
}

fn run(dir: &Path, args: &[&str]) -> Output {
    logpress()
        .arg("--data")
        .arg(dir)
        .arg("query")
        .arg("--json")
        .arg("--since")
        .arg("2000-01-01T00:00:00Z")
        .args(args)
        .env("LOGPRESS_QUERY_STATS_JSON", "1")
        .output()
        .expect("running logpress query")
}

/// A successful query's `_summary` object and its `QUERYSTATS` line, both
/// from one invocation: running it twice would let the two halves of an
/// assertion describe different things.
fn query(dir: &Path, args: &[&str]) -> (serde_json::Value, serde_json::Value) {
    let out = run(dir, args);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "logpress query {args:?} failed: {err}"
    );
    let summary = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find_map(|v| v.get("_summary").cloned())
        .unwrap_or_else(|| panic!("no _summary line for {args:?}"));
    let stats = err
        .lines()
        .find_map(|l| l.strip_prefix("QUERYSTATS "))
        .and_then(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .unwrap_or_else(|| panic!("no QUERYSTATS line for {args:?}:\n{err}"));
    (summary, stats)
}

fn n(v: &serde_json::Value, key: &str) -> u64 {
    v[key].as_u64().unwrap_or_else(|| panic!("no {key} in {v}"))
}

/// Six hundred records a tenth of a second apart, emitted in an order that
/// visits every slot exactly once and jumps backwards on the way.
///
/// The stride is coprime with the count, so the slots are a permutation: every
/// one-second bucket holds exactly ten rows however the records arrived, which
/// makes the expected answer arithmetic instead of a second implementation of
/// the thing under test.
const SLOTS: usize = 600;
const SLOT_NS: u64 = 100_000_000;
const STRIDE: usize = 37;

fn scrambled_times() -> Vec<u64> {
    (0..SLOTS)
        .map(|i| BASE_NS + ((i * STRIDE) % SLOTS) as u64 * SLOT_NS)
        .collect()
}

/// A block whose timestamps go backwards must still put every row, repeats
/// included, in the bucket its own timestamp names.
///
/// The popcount shortcut needs a contiguous run and cannot serve this, so the
/// fallback walks the mask. Rows arrive in runs of ten identical bodies, which
/// the codec stores as one row and nine REPEATs scattered across sixty
/// buckets.
#[test]
fn a_block_that_goes_backwards_still_buckets_every_row() {
    let agent = Agent::start();
    let times = scrambled_times();
    ingest_over_the_wire(&agent, &times, |i| (i / 10) as i64);

    let (summary, stats) = query(agent.dir(), &["--histogram", "1s", "--limit", "5"]);
    assert_eq!(n(&summary, "matched"), SLOTS as u64, "rows went missing");

    let hist = summary["histogram"].as_array().expect("a histogram");
    assert_eq!(hist.len(), 60, "wrong number of buckets: {hist:?}");
    for bucket in hist {
        assert_eq!(
            n(bucket, "n"),
            10,
            "bucket {} holds the wrong number of rows: {hist:?}",
            bucket["t"]
        );
    }

    assert!(
        n(&stats, "blocks_bucketed_by_scan") >= 1,
        "no block took the out-of-order path, so this test proved nothing: {stats}"
    );
    assert_eq!(
        n(&stats, "blocks_bucketed_by_popcount") + n(&stats, "blocks_bucketed_by_scan"),
        n(&stats, "blocks_decoded"),
        "a decoded block was bucketed by neither path, or by both: {stats}"
    );
}

/// `--host` must keep the per-row descriptions on: a bit does not say which
/// resource its row came from.
///
/// If a histogram with `--host` took the mask path it would count every row
/// in the block and the filter would silently stop applying.
#[test]
fn a_host_filter_still_applies_to_rows_a_histogram_only_counts() {
    let agent = Agent::start();
    let times = scrambled_times();
    ingest_over_the_wire(&agent, &times, |i| (i / 10) as i64);

    let out = run(
        agent.dir(),
        &[
            "--host",
            "no-such-host",
            "--histogram",
            "1s",
            "--limit",
            "5",
        ],
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "query failed: {err}");
    let stats: serde_json::Value = err
        .lines()
        .find_map(|l| l.strip_prefix("QUERYSTATS "))
        .and_then(|l| serde_json::from_str(l).ok())
        .unwrap_or_else(|| panic!("no QUERYSTATS line:\n{err}"));

    assert_eq!(
        n(&stats, "events_matched"),
        0,
        "a host nothing was sent from matched rows anyway: {stats}"
    );
    assert_eq!(
        n(&stats, "blocks_bucketed_by_popcount") + n(&stats, "blocks_bucketed_by_scan"),
        0,
        "the mask counted rows it cannot tell the host of: {stats}"
    );
}

/// A store whose timestamps only go forwards must take the popcount path for
/// effectively every block.
///
/// The fast path and the fallback return the same counts, so a change that
/// stopped the fast path running would leave every other test passing and
/// only the time would move.
#[test]
fn sorted_blocks_are_counted_by_popcount() {
    let tmp = tempfile::tempdir().unwrap();
    let log = tmp.path().join("monotonic.log");
    let mut text = String::new();
    for i in 0..4000u32 {
        text.push_str(&format!(
            "INFO svc.worker handled task {i} in {}ms\n",
            i % 97
        ));
    }
    std::fs::write(&log, text).unwrap();

    let data = tmp.path().join("store");
    let out = logpress()
        .arg("--data")
        .arg(&data)
        .arg("ingest-file")
        .arg(&log)
        // Small blocks, so the hit rate below is a ratio over many of them,
        // not a claim about one.
        .env("LOGPRESS_BLOCK_EVENTS", "250")
        .output()
        .expect("ingest");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let (summary, stats) = query(&data, &["--histogram", "1s", "--limit", "10"]);
    assert_eq!(n(&summary, "matched"), 4000, "rows went missing");

    let (fast, decoded) = (
        n(&stats, "blocks_bucketed_by_popcount"),
        n(&stats, "blocks_decoded"),
    );
    assert!(
        decoded >= 10,
        "only {decoded} blocks; the ratio means little"
    );
    assert!(
        fast as f64 / decoded as f64 >= 0.95,
        "only {fast} of {decoded} blocks were counted by popcount: {stats}"
    );
}

/// Asking for more buckets than anyone can read must name a width to try.
///
/// The range is usually implied, not typed: `--since 30d --histogram 1s`
/// reads like an ordinary request and is 2.6 million buckets. The suggestion
/// is then run, not merely matched against the message, so a number the tool
/// itself would refuse is worse than no number at all.
///
/// Two events here, so the scan sees the whole range before giving up and the
/// suggested width is the exact one.
#[test]
fn too_many_buckets_names_a_width_that_fits() {
    let agent = Agent::start();
    // Two events, two days apart: 172,801 one-second buckets between them.
    let times = [BASE_NS, BASE_NS + 2 * 86_400 * 1_000_000_000];
    ingest_over_the_wire(&agent, &times, |i| i as i64);

    let out = run(agent.dir(), &["--histogram", "1s", "--limit", "10"]);
    assert!(
        !out.status.success(),
        "a 172,801-bucket histogram was accepted"
    );
    let err = String::from_utf8_lossy(&out.stderr);
    let width = err
        .split("--histogram ")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .map(|w| w.trim_end_matches(',').to_string())
        .unwrap_or_else(|| panic!("no width suggested in: {err}"));

    let (summary, _) = query(agent.dir(), &["--histogram", &width, "--limit", "10"]);
    assert_eq!(
        n(&summary, "matched"),
        2,
        "the suggested width lost an event"
    );
}

/// The same query, with and without the minute counters answering it.
///
/// `_summary` carries the answer and `QUERYSTATS` carries which path produced
/// it, so both are read out of each run: an answer that agrees is worth nothing
/// if neither run took the path under test.
fn both_paths(dir: &Path, args: &[&str]) -> ((serde_json::Value, bool), (serde_json::Value, bool)) {
    let once = |rollups: bool| -> (serde_json::Value, bool) {
        let mut cmd = logpress();
        cmd.arg("--data")
            .arg(dir)
            .arg("query")
            .arg("--json")
            .arg("--explain")
            .args(args)
            .env("LOGPRESS_QUERY_STATS_JSON", "1");
        if !rollups {
            cmd.env("LOGPRESS_QUERY_ROLLUP", "0");
        }
        let out = cmd.output().expect("running logpress query");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "logpress query {args:?} failed: {err}"
        );
        let stats: serde_json::Value = err
            .lines()
            .find_map(|l| l.strip_prefix("QUERYSTATS "))
            .and_then(|l| serde_json::from_str(l).ok())
            .unwrap_or_else(|| panic!("no QUERYSTATS line for {args:?}:\n{err}"));
        let mut answer = serde_json::Map::new();
        // Absent when nothing was counted: `--json` on a query with no
        // aggregate, or one that matched nothing, stays one row per line.
        // Both paths must agree about that too, so it is compared, not
        // demanded.
        let summary = String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find_map(|v| v.get("_summary").cloned())
            .unwrap_or(serde_json::Value::Null);
        // What the query answered, and nothing about what it cost. Times and
        // block counts are meant to differ; the numbers are not.
        for key in ["matched", "bucket_ns", "histogram", "groups"] {
            answer.insert(key.to_string(), summary[key].clone());
        }
        answer.insert("rows".into(), rows(&out.stdout).into());
        answer.insert("blocks_decoded".into(), stats["blocks_decoded"].clone());
        // A path fact, not an answer, like `blocks_decoded` beside it: ignored
        // by `same_answer` so a test can still assert on it separately.
        answer.insert(
            "groups_from_counters".into(),
            stats["groups_from_counters"].clone(),
        );
        (
            serde_json::Value::Object(answer),
            stats["histogram_from_counters"]
                .as_bool()
                .expect("histogram_from_counters is a bool"),
        )
    };
    (once(false), once(true))
}

/// The rendered rows of a `--json` answer, `_summary` left out.
fn rows(stdout: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(stdout)
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| v.get("_summary").is_none())
        .map(|v| v.to_string())
        .collect()
}

/// Compare two answers, ignoring what each cost.
fn same_answer(a: &serde_json::Value, b: &serde_json::Value) -> bool {
    ["matched", "bucket_ns", "histogram", "groups", "rows"]
        .iter()
        .all(|k| a[k] == b[k])
}

/// Rows spread unevenly over ten minutes, so a per-minute answer is ten
/// different numbers and a wrong one cannot pass by coincidence.
///
/// Each minute's rows are a tenth of a second apart, at most seventy of them,
/// so a minute's worth spans seven seconds and cannot spill into the next
/// calendar minute: the expected counts are arithmetic, not a second
/// implementation of bucketing.
fn ten_minutes() -> Vec<u64> {
    let mut times = Vec::new();
    for minute in 0..10u64 {
        for i in 0..(minute + 1) * 7 {
            times.push(BASE_NS + minute * 60_000_000_000 + i * 100_000_000);
        }
    }
    times
}

/// The rows of [`ten_minutes`] in seven equal blocks, counters caught up.
///
/// Several blocks, not one: a page is filled from the first block, so how
/// many blocks a query reads is the whole difference between counting the
/// range and fetching the page.
///
/// Equal blocks matter too: 385 rows divide by 55 exactly, so every block,
/// including the newest that `--order desc` reaches first, holds more rows
/// than any page these tests ask for.
fn small_blocked_store(times: &[u64]) -> (tempfile::TempDir, Agent) {
    assert_eq!(times.len(), 385, "the block size below divides this corpus");
    let tmp = tempfile::tempdir().unwrap();
    let agent = Agent::start_with(tmp.path(), |cmd| {
        cmd.env("LOGPRESS_BLOCK_EVENTS", "55");
    });
    ingest_over_the_wire(&agent, times, |i| i as i64);
    wait_for_counters(agent.dir(), times.len() as u64);
    (tmp, agent)
}

/// Wait until the minute counters have caught up with the blocks.
///
/// A block is durable in its day file one transaction before its count reaches
/// `meta.db`, so a store can hold every event and still be a moment short of
/// counting them.
fn wait_for_counters(dir: &Path, want: u64) {
    // Fails when the count stops moving, not when a fixed clock runs out, so
    // a slow machine gets as much room as there is. A genuine defect still
    // fails, at the count it stopped at. The budgets come from `common`,
    // sized against the harness's own kill time.
    const STALL: Duration = common::NO_PROGRESS_MAX;
    let ceiling = common::waiting_since() + common::WAIT_CEILING;
    let mut best = 0u64;
    let mut moved = std::time::Instant::now();
    loop {
        let out = logpress()
            .arg("--data")
            .arg(dir)
            .args(["count", "--since", "2000-01-01T00:00:00Z", "--json"])
            .output()
            .expect("logpress count");
        let text = String::from_utf8_lossy(&out.stdout);
        let total = serde_json::from_str::<serde_json::Value>(text.trim())
            .ok()
            .and_then(|v| v["total"].as_u64())
            .unwrap_or(0);
        if total >= want {
            return;
        }
        if total > best {
            best = total;
            moved = std::time::Instant::now();
        }
        assert!(
            moved.elapsed() < STALL,
            "the minute counters stalled at {best} of {want} for {:?}: {text}",
            STALL
        );
        assert!(
            std::time::Instant::now() < ceiling,
            "the minute counters reached only {best} of {want} before this test's {:?} \
             of waiting ran out: {text}",
            common::WAIT_CEILING
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A histogram a minute wide or wider must come out of the minute counters,
/// read no block, and give the answer the scan gives.
///
/// Both halves are asserted: the numbers, because a fast wrong answer is worse
/// than a slow right one, and the path, because the numbers can be right
/// while the counters go unread.
#[test]
fn a_wide_histogram_comes_from_the_counters_and_reads_no_block() {
    let times = ten_minutes();
    let (_tmp, agent) = small_blocked_store(&times);

    for width in ["1m", "5m", "1h"] {
        let args = [
            "--since",
            "2000-01-01T00:00:00Z",
            "--histogram",
            width,
            "--limit",
            "0",
        ];
        let ((scanned, scan_used), (counted, counters_used)) = both_paths(agent.dir(), &args);
        assert!(
            same_answer(&scanned, &counted),
            "--histogram {width} disagrees with the scan\n  scan:     {scanned}\n  counters: {counted}"
        );
        assert!(
            !scan_used,
            "LOGPRESS_QUERY_ROLLUP=0 still read the counters, so nothing was compared"
        );
        assert!(
            counters_used,
            "--histogram {width} still counted rows in blocks: {counted}"
        );
        assert_eq!(
            counted["blocks_decoded"].as_u64(),
            Some(0),
            "--histogram {width} opened a block it did not need: {counted}"
        );
        assert!(
            scanned["blocks_decoded"].as_u64().unwrap_or(0) > 0,
            "the scan read no block either, so the comparison proves nothing"
        );
    }

    // Ten minutes, seven more rows in each than the one before.
    let ((_, _), (counted, _)) = both_paths(
        agent.dir(),
        &[
            "--since",
            "2000-01-01T00:00:00Z",
            "--histogram",
            "1m",
            "--limit",
            "0",
        ],
    );
    let hist = counted["histogram"].as_array().expect("a histogram");
    assert_eq!(hist.len(), 10, "wrong number of minutes: {hist:?}");
    for (minute, bucket) in hist.iter().enumerate() {
        assert_eq!(
            bucket["n"].as_u64(),
            Some((minute as u64 + 1) * 7),
            "minute {minute} holds the wrong number of rows: {hist:?}"
        );
    }
}

/// Every shape the counters must not answer, and the answer they must not
/// change by refusing.
///
/// The counters hold rows per calendar minute, per service, per severity. A
/// bucket narrower than a minute, or one that does not start on a minute, cuts
/// a counted minute in half; a predicate no counter carries cannot be applied
/// to one at all. `--service` here is a separate case: a counter is filtered
/// by the service that wrote the row, while `--service` on a query keeps every
/// row of every block that carries the service, a larger set on a collector's
/// mixed blocks.
#[test]
fn the_counters_are_not_used_where_they_would_not_agree() {
    let times = ten_minutes();
    let (_tmp, agent) = small_blocked_store(&times);

    // A minute past the start of the corpus, which itself starts twenty
    // seconds into a minute, so this is neither a minute boundary nor the
    // corpus's own start.
    let mid_minute = "2023-11-14T22:14:30Z";
    let cases: [(&str, Vec<&str>); 7] = [
        ("narrower than a minute", vec!["--histogram", "30s"]),
        ("not whole minutes", vec!["--histogram", "90s"]),
        (
            "a window starting mid-minute",
            vec!["--histogram", "1m", "--since", mid_minute],
        ),
        (
            "a substring predicate",
            vec!["--histogram", "1m", "--contains", "task 3"],
        ),
        (
            "a host predicate",
            vec!["--histogram", "1m", "--host", "no-such-host"],
        ),
        (
            "a service predicate",
            vec!["--histogram", "1m", "--service", "checkout"],
        ),
        (
            "a group-by alongside",
            vec!["--histogram", "1m", "--group-by", "severity"],
        ),
    ];

    for (what, extra) in cases {
        let mut args = vec!["--limit", "0"];
        args.extend(extra);
        if !args.contains(&"--since") {
            args.extend(["--since", "2000-01-01T00:00:00Z"]);
        }
        let ((scanned, _), (counted, counters_used)) = both_paths(agent.dir(), &args);
        assert_eq!(
            counters_used,
            what == "a window starting mid-minute",
            "the counters answered {what} wrongly: {args:?}"
        );
        assert!(
            same_answer(&scanned, &counted),
            "{what} changed the answer: {args:?}\n  scan:     {scanned}\n  counters: {counted}"
        );
    }
}

/// A counted histogram still shows the page the same query shows without one.
///
/// The counters answer how many rows there were; they cannot show a row, so
/// the scan still runs for the page and only the page, which `--limit` stops
/// after a block or two.
#[test]
fn the_page_beside_a_counted_histogram_is_the_page_without_one() {
    let times = ten_minutes();
    let (_tmp, agent) = small_blocked_store(&times);

    for order in [vec![], vec!["--order", "desc"]] {
        let mut plain = vec!["--since", "2000-01-01T00:00:00Z", "--limit", "9"];
        plain.extend(order.iter().copied());
        let (_, (without, _)) = both_paths(agent.dir(), &plain);

        let mut with_chart = plain.clone();
        with_chart.extend(["--histogram", "1m"]);
        let ((scanned, _), (counted, counters_used)) = both_paths(agent.dir(), &with_chart);

        assert!(counters_used, "the counters did not answer {with_chart:?}");
        assert_eq!(
            counted["rows"], without["rows"],
            "{order:?}: the page beside the chart is not the page without it"
        );
        assert_eq!(
            scanned["rows"], counted["rows"],
            "{order:?}: the two histogram paths showed different rows"
        );
        assert_eq!(
            counted["rows"].as_array().map(Vec::len),
            Some(9),
            "{order:?}: the page came back short"
        );
        // And the scan stopped at the page: without that, the counters would
        // save the counting but still pay for the whole read.
        let (read, whole) = (
            counted["blocks_decoded"].as_u64().unwrap(),
            scanned["blocks_decoded"].as_u64().unwrap(),
        );
        assert!(
            whole > read,
            "{order:?}: the page cost {read} of {whole} blocks, so nothing was saved"
        );
    }
}

/// A `--group-by` the counters can answer comes from them, reads no block, and
/// agrees with the scan exactly.
///
/// `rollup_1m` is keyed `(bucket_min, service_id, severity)`, so only severity
/// and service come from it; template and host are not keys of that table and
/// must still scan, asserted here too since a routing bug that answered
/// `--group-by host` from a severity counter would be silent and catastrophic.
#[test]
fn a_group_by_the_counters_hold_comes_from_them_and_reads_no_block() {
    let times = ten_minutes();
    let (_tmp, agent) = small_blocked_store(&times);

    for axis in ["severity", "service"] {
        let args = [
            "--since",
            "2000-01-01T00:00:00Z",
            "--group-by",
            axis,
            "--limit",
            "0",
        ];
        let ((scanned, _), (counted, _)) = both_paths(agent.dir(), &args);
        assert!(
            same_answer(&scanned, &counted),
            "--group-by {axis} disagrees with the scan\n  scan:     {scanned}\n  counters: {counted}"
        );
        assert_eq!(
            scanned["groups_from_counters"].as_bool(),
            Some(false),
            "LOGPRESS_QUERY_ROLLUP=0 still read the counters, so nothing was compared"
        );
        assert_eq!(
            counted["groups_from_counters"].as_bool(),
            Some(true),
            "--group-by {axis} still counted rows in blocks: {counted}"
        );
        assert_eq!(
            counted["blocks_decoded"].as_u64(),
            Some(0),
            "--group-by {axis} opened a block it did not need: {counted}"
        );
        assert!(
            scanned["blocks_decoded"].as_u64().unwrap_or(0) > 0,
            "the scan read no block either, so the comparison proves nothing"
        );
    }
}

/// The two axes the counters cannot hold still scan, and say so.
///
/// `rollup_1m` has no template and no host dimension. `block_templates` and
/// `block_resources` do, at block granularity, a coarser trade and a separate
/// decision, so the routing must decline these instead of reaching for the
/// nearest counter.
#[test]
fn a_group_by_the_counters_do_not_hold_still_scans() {
    let times = ten_minutes();
    let (_tmp, agent) = small_blocked_store(&times);

    for axis in ["template", "host"] {
        let args = [
            "--since",
            "2000-01-01T00:00:00Z",
            "--group-by",
            axis,
            "--limit",
            "0",
        ];
        let ((scanned, _), (counted, _)) = both_paths(agent.dir(), &args);
        assert!(
            same_answer(&scanned, &counted),
            "--group-by {axis} answered differently with the counters enabled"
        );
        assert_eq!(
            counted["groups_from_counters"].as_bool(),
            Some(false),
            "--group-by {axis} was answered from counters that do not hold it"
        );
        // No assertion on `blocks_decoded` here: `both_paths` runs the same
        // query twice, so the second run may be served from the result cache
        // and read nothing, which would look like the routing this test
        // exists to catch. The flag is the fact; the block count is
        // confounded.
    }
}

/// A hundred minutes with ten rows in each, every row inside one second of its
/// own minute, built so a window edge can cut a minute in half.
///
/// Ten rows a minute and a hundred rows a block, so a block is exactly ten
/// minutes and a minute never straddles one: an edge minute is always one
/// block.
///
/// Five severities in rotation, so a partial minute is not a scaled-down whole
/// one: a split that counted the wrong rows at an edge would still return a
/// plausible number.
fn hundred_minutes() -> Vec<u64> {
    let mut times = Vec::new();
    for minute in 0..100u64 {
        for i in 0..10u64 {
            times.push(BASE_NS + minute * 60_000_000_000 + i * 100_000_000);
        }
    }
    times
}

/// The OTel severity number of row `i` of [`hundred_minutes`].
fn split_severity(i: usize) -> u8 {
    [5u8, 9, 13, 17, 21][i % 5]
}

/// [`hundred_minutes`] in ten blocks of ten minutes each, counters caught up.
///
/// Two services, so the edge walk has to carry `--service` too: with one
/// service, an edge walk that ignored it would return the same numbers as one
/// that applied it. The service a row carries is the one its connection said
/// hello with, so the first five hundred rows (minutes zero to forty-nine,
/// five whole blocks) arrive as `checkout` and the rest as `payments`, split
/// down the middle, not interleaved, so the block boundaries stay where they
/// are needed.
fn minute_aligned_blocks() -> (tempfile::TempDir, Agent) {
    let times = hundred_minutes();
    let tmp = tempfile::tempdir().unwrap();
    let agent = Agent::start_with(tmp.path(), |cmd| {
        cmd.env("LOGPRESS_BLOCK_EVENTS", "100");
    });
    let half = times.len() / 2;
    ingest_as(&agent, "checkout", &times[..half], 0);
    ingest_as(&agent, "payments", &times[half..], half);
    wait_for_counters(agent.dir(), times.len() as u64);
    (tmp, agent)
}

/// One batch on its own connection, under `service`, waited into storage.
///
/// Waited, not merely acknowledged: an ACK means durable, not sealed, so a
/// second batch on top of an unsealed first one would share its block and
/// move the ten-minute boundaries. Five hundred rows is five whole blocks, so
/// waiting for them leaves nothing open.
///
/// `first` is each row's index in the whole corpus, so the severity rotation
/// belongs to the corpus, not to each batch; otherwise a row misattributed
/// across the seam would still land on the right severity.
fn ingest_as(agent: &Agent, service: &str, times: &[u64], first: usize) {
    let mut sock = agent.connect();
    sock.write_all(&hello(service)).unwrap();
    sock.write_all(&template_reg(0, "handled task {n}", &["n"]))
        .unwrap();
    sock.write_all(&log_batch(
        1,
        times,
        |i| (first + i) as i64,
        |i| split_severity(first + i),
    ))
    .unwrap();
    sock.flush().unwrap();
    assert!(
        wait_for_ack(&mut sock, 1),
        "the agent never ACKed the {service} batch"
    );
    wait_for_events(
        agent.dir(),
        (first + times.len()) as u64,
        Duration::from_secs(30),
        "the batch never reached storage",
    );
}

/// `nanos` into minute `minute` of [`hundred_minutes`], as `--since` takes it.
///
/// Nine fractional digits always, so a window can close on a minute's last
/// nanosecond: the difference between `59.999` and `59.999999999` is the
/// difference between a window with an edge and one without.
fn at(minute: u64, nanos: u64) -> String {
    // BASE_NS is 2023-11-14T22:13:20Z, so minute zero of the corpus is 22:13
    // and minute ninety-nine is 23:52, the same UTC day throughout: no date
    // arithmetic needed.
    let total = 22 * 60 + 13 + minute;
    let (h, mi) = (total / 60, total % 60);
    let (s, ns) = (nanos / 1_000_000_000, nanos % 1_000_000_000);
    format!("2023-11-14T{h:02}:{mi:02}:{s:02}.{ns:09}Z")
}

/// The rows of [`hundred_minutes`] start twenty seconds into their minute.
const ROWS_START: u64 = 20_000_000_000;

/// The last nanosecond of a minute.
const MINUTE_END: u64 = 60_000_000_000 - 1;

/// A window whose edges are not on minutes is answered from the counters and
/// two partial minutes, and returns exactly what the full scan returns.
///
/// Both halves are asserted: the numbers, because a fast wrong answer is worse
/// than a slow right one, and the path, because the numbers can be right
/// while the counters go unread.
///
/// The window starts halfway through minute five's rows and ends halfway
/// through minute ninety-four's, so both edges cut a minute instead of
/// merely missing one: five of ten rows at each end, with a severity mix that
/// is not the minute's own.
///
/// Both edges land exactly on a row, `--since` on the first one it keeps and
/// `--until` on the last, so a bound tested with `>` or `<` where it should be
/// `>=` or `<=` loses one row out of eight hundred and ninety.
#[test]
fn an_unaligned_window_comes_from_the_counters_and_two_edge_minutes() {
    let (_tmp, agent) = minute_aligned_blocks();
    let since = at(5, ROWS_START + 500_000_000);
    let until = at(94, ROWS_START + 400_000_000);

    for axis in ["severity", "service"] {
        let args = [
            "--since",
            &since,
            "--until",
            &until,
            "--group-by",
            axis,
            "--limit",
            "0",
        ];
        let ((scanned, _), (counted, _)) = both_paths(agent.dir(), &args);
        assert!(
            same_answer(&scanned, &counted),
            "--group-by {axis} on an unaligned window disagrees with the scan\
             \n  scan:     {scanned}\n  counters: {counted}"
        );
        assert_eq!(
            counted["groups_from_counters"].as_bool(),
            Some(true),
            "--group-by {axis} still counted every row in every block: {counted}"
        );
        // Ten blocks in the window and one minute at each end, so the split
        // reads two, asserted as a number and not as "fewer": a routing
        // change that decoded an edge twice would read three and still be
        // "fewer".
        assert_eq!(
            counted["blocks_decoded"].as_u64(),
            Some(2),
            "--group-by {axis} read something other than the two edge blocks: {counted}"
        );
        assert_eq!(
            scanned["blocks_decoded"].as_u64(),
            Some(10),
            "the scan did not read the whole window, so the comparison proves nothing"
        );
    }

    // 890 rows: five at the front edge, five at the back, and eighty-eight
    // whole minutes of ten between them, written out because two paths that
    // are wrong together would still agree with each other.
    let ((scanned, _), _) = both_paths(
        agent.dir(),
        &[
            "--since",
            &since,
            "--until",
            &until,
            "--group-by",
            "severity",
            "--limit",
            "0",
        ],
    );
    assert_eq!(
        scanned["matched"].as_u64(),
        Some(5 + 88 * 10 + 5),
        "the window itself is not the one this test means to ask about"
    );
}

/// A page beside a counted answer on an unaligned window is still the page.
///
/// When the counters answer, `page_only` stops the scan as soon as the page is
/// full, while the edge minutes are counted by a walk of their own before that
/// scan starts, so stopping early cannot lose them. Get that wrong and the
/// total is short by whatever the edges held, a small enough fraction on a
/// wide window to look like nothing at all.
#[test]
fn a_page_does_not_cost_the_edges_their_rows() {
    let (_tmp, agent) = minute_aligned_blocks();
    let since = at(5, ROWS_START + 500_000_000);
    let until = at(94, ROWS_START + 400_000_000);

    for order in [vec![], vec!["--order", "desc"]] {
        let mut args = vec![
            "--since",
            &since,
            "--until",
            &until,
            "--group-by",
            "severity",
            "--limit",
            "9",
        ];
        args.extend(order.iter().copied());
        let ((scanned, _), (counted, _)) = both_paths(agent.dir(), &args);
        assert!(
            same_answer(&scanned, &counted),
            "{order:?}: the page changed what was counted\
             \n  scan:     {scanned}\n  counters: {counted}"
        );
        assert_eq!(
            counted["groups_from_counters"].as_bool(),
            Some(true),
            "{order:?}: the counters did not answer a page query: {counted}"
        );
        assert_eq!(
            counted["rows"].as_array().map(Vec::len),
            Some(9),
            "{order:?}: the page came back short"
        );
    }
}

/// Windows chosen to break the boundary arithmetic, each answered exactly.
///
/// The split has three parts, and an off-by-one in any of them counts a
/// minute twice or not at all: a total that still looks entirely plausible.
/// These are the cases where the parts collapse into each other: no whole
/// minute at all, one nanosecond, and a span two minutes long without
/// containing two whole ones.
///
/// Only the answer is asserted here, not the path: whether a window this
/// narrow is worth splitting is `split_beats_the_scan`'s decision, made on
/// block counts that this test is not about.
#[test]
fn pathological_windows_answer_exactly_what_the_scan_answers() {
    let (_tmp, agent) = minute_aligned_blocks();
    let cases: [(&str, String, String, u64); 6] = [
        (
            "wholly inside one minute",
            at(50, ROWS_START + 200_000_000),
            at(50, ROWS_START + 650_000_000),
            5,
        ),
        (
            "one nanosecond wide, on a row",
            at(50, ROWS_START + 300_000_000),
            at(50, ROWS_START + 300_000_000),
            1,
        ),
        (
            "one nanosecond wide, between rows",
            at(50, ROWS_START + 350_000_000),
            at(50, ROWS_START + 350_000_000),
            0,
        ),
        (
            // Two minutes of span with one whole minute inside it: the head and
            // the tail are halves of two different minutes.
            "mid-minute to mid-minute across two boundaries",
            at(30, ROWS_START + 500_000_000),
            at(32, ROWS_START + 450_000_000),
            5 + 10 + 5,
        ),
        (
            // Today's fast path, and it has to stay identical.
            "exactly two whole minutes",
            at(30, 0),
            at(31, MINUTE_END),
            20,
        ),
        (
            "starts on a minute and ends mid-one",
            at(30, 0),
            at(32, ROWS_START + 450_000_000),
            10 + 10 + 5,
        ),
    ];

    for (what, since, until, want) in cases {
        for axis in ["severity", "service"] {
            let args = [
                "--since",
                &since,
                "--until",
                &until,
                "--group-by",
                axis,
                "--limit",
                "0",
            ];
            let ((scanned, _), (counted, _)) = both_paths(agent.dir(), &args);
            assert!(
                same_answer(&scanned, &counted),
                "{what}, --group-by {axis}: the two paths disagree\
                 \n  scan:     {scanned}\n  counters: {counted}"
            );
            assert_eq!(
                scanned["matched"].as_u64(),
                Some(want),
                "{what}: the window is not the one this case means to ask about"
            );
        }
    }
}

/// A histogram whose window ends mid-minute comes from the counters; one
/// whose window *starts* mid-minute still cannot, and that is not the same
/// refusal.
///
/// The split does less for the histogram than for the group-by, because the
/// buckets are the problem, not the window. A bucket begins at
/// `since + k * width`, so a `since` off a minute puts every bucket boundary
/// off a minute, and an interior minute the counters hold whole falls across
/// two buckets instead. No cut of the window's edges repairs that: `--histogram
/// 1m --since 15m` still scans, because it is fifteen buckets, none of them a
/// minute.
///
/// What the split does lift is the other edge: a window starting on a minute
/// and ending inside one has an interior of whole minutes and one partial
/// minute of rows at the end.
#[test]
fn a_histogram_gains_the_far_edge_and_not_the_near_one() {
    let (_tmp, agent) = minute_aligned_blocks();
    let unaligned_end = at(94, ROWS_START + 400_000_000);
    let unaligned_start = at(5, ROWS_START + 500_000_000);

    for width in ["1m", "5m"] {
        let args = [
            "--since",
            &at(0, 0),
            "--until",
            &unaligned_end,
            "--histogram",
            width,
            "--limit",
            "0",
        ];
        let ((scanned, scan_used), (counted, counters_used)) = both_paths(agent.dir(), &args);
        assert!(
            same_answer(&scanned, &counted),
            "--histogram {width} to a mid-minute end disagrees with the scan\
             \n  scan:     {scanned}\n  counters: {counted}"
        );
        assert!(
            !scan_used,
            "LOGPRESS_QUERY_ROLLUP=0 still read the counters"
        );
        assert!(
            counters_used,
            "--histogram {width} to a mid-minute end still counted rows in blocks: {counted}"
        );
        assert_eq!(
            counted["blocks_decoded"].as_u64(),
            Some(1),
            "--histogram {width} read more than the one edge minute: {counted}"
        );
    }

    // And the near edge, which stays on the scan. The answer must not move.
    let args = [
        "--since",
        &unaligned_start,
        "--until",
        &unaligned_end,
        "--histogram",
        "1m",
        "--limit",
        "0",
    ];
    let ((scanned, _), (counted, counters_used)) = both_paths(agent.dir(), &args);
    assert!(
        counters_used,
        "a histogram on the clock with a mid-minute since still counted rows in blocks: \
         {counted}"
    );
    assert!(
        same_answer(&scanned, &counted),
        "refusing changed the answer\n  scan:     {scanned}\n  counters: {counted}"
    );
}

/// A window already on minute boundaries still reads no block at all.
///
/// A window with edges has edges to read; a window without them must take the
/// same path regardless: no edge walk, no block opened, and the same numbers.
#[test]
fn an_aligned_window_still_opens_no_block() {
    let (_tmp, agent) = minute_aligned_blocks();
    let since = at(10, 0);
    let until = at(89, MINUTE_END);

    for extra in [
        vec!["--group-by", "severity"],
        vec!["--group-by", "service"],
        vec!["--histogram", "1m"],
        vec!["--histogram", "5m"],
    ] {
        let mut args = vec!["--since", &since, "--until", &until, "--limit", "0"];
        args.extend(extra.iter().copied());
        let ((scanned, _), (counted, _)) = both_paths(agent.dir(), &args);
        assert!(
            same_answer(&scanned, &counted),
            "{extra:?} on an aligned window disagrees with the scan\
             \n  scan:     {scanned}\n  counters: {counted}"
        );
        assert_eq!(
            counted["blocks_decoded"].as_u64(),
            Some(0),
            "{extra:?} opened a block on a window with no edges: {counted}"
        );
        assert_eq!(
            scanned["matched"].as_u64(),
            Some(800),
            "{extra:?}: the window is not the eighty whole minutes it should be"
        );
    }
}

/// The predicates the counters carry are carried by the edge walk too.
///
/// `--service` and `--min-severity` apply to the interior by SQL over
/// `rollup_1m` and to the two partial minutes by a walk over rows: two
/// different pieces of code applying what has to be one rule. Getting it
/// wrong at the edges alone moves the total by less than a minute's worth, a
/// number nobody would question on a ninety-minute window.
///
/// The corpus is built for this: the front edge is a `checkout` minute and
/// the back edge a `payments` one, so `--service` has a different verdict at
/// each end, and severities rotate within every minute so a partial minute is
/// not a scaled-down whole one.
#[test]
fn the_edges_apply_the_predicates_the_counters_apply() {
    let (_tmp, agent) = minute_aligned_blocks();
    let since = at(5, ROWS_START + 500_000_000);
    let until = at(94, ROWS_START + 400_000_000);

    let cases: [(&str, Vec<&str>, u64); 5] = [
        // Minutes 6-49 whole, plus five rows of minute 5. The back edge is
        // `payments` and contributes nothing.
        (
            "--service on the front edge",
            vec!["--service", "checkout"],
            5 + 44 * 10,
        ),
        // Minutes 50-93 whole, plus five rows of minute 94.
        (
            "--service on the back edge",
            vec!["--service", "payments"],
            44 * 10 + 5,
        ),
        ("--service naming nobody", vec!["--service", "nobody"], 0),
        // One severity in five, and the two edges hold five rows each, so one
        // of those five rows is at each end.
        (
            "--min-severity above every edge row",
            vec!["--min-severity", "21"],
            1 + 88 * 2 + 1,
        ),
        (
            "--min-severity below every row",
            vec!["--min-severity", "5"],
            5 + 88 * 10 + 5,
        ),
    ];

    for (what, extra, want) in cases {
        let mut args = vec![
            "--since",
            &since,
            "--until",
            &until,
            "--group-by",
            "severity",
            "--limit",
            "0",
        ];
        args.extend(extra.iter().copied());
        let ((scanned, _), (counted, _)) = both_paths(agent.dir(), &args);
        assert!(
            same_answer(&scanned, &counted),
            "{what}: the two paths disagree\n  scan:     {scanned}\n  counters: {counted}"
        );
        assert_eq!(
            scanned["matched"].as_u64(),
            Some(want),
            "{what}: the window is not the one this case means to ask about"
        );
    }
}
