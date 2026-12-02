//! The result cache: is a hit the same answer, and does it ever survive the
//! block it was an answer about?
//!
//! A cache that is fast and wrong is worse than no cache, so the gates
//! here, in order:
//!
//!   * a hit returns byte for byte what a cold run returns, over every shape;
//!   * a block that compaction replaced, or that retention deleted, cannot
//!     answer anything;
//!   * a window that has moved still hits, the property that makes the
//!     design worth having and not just correct;
//!   * the cache is bounded, is off when told to be, and is never confused
//!     with stored data.
//!
//! Every test drives the shipped binary in a fresh process, since a cache
//! on disk between two processes is what's being tested.

mod common;

use common::logpress;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Lines with enough variety that the shapes below select different rows.
fn sample(n: usize) -> Vec<String> {
    (0..n)
        .map(|i| {
            let sev = match i % 10 {
                0 => "ERROR",
                1 | 2 => "WARN",
                3 => "DEBUG",
                _ => "INFO",
            };
            format!(
                "2026-08-19 10:{:02}:{:02},000 {sev} [worker-{}] Handler: finished request {} \
                 for tenant {} in {}ms",
                i / 60 % 60,
                i % 60,
                i % 4,
                i,
                i % 7,
                i % 97
            )
        })
        .collect()
}

/// A store of `n` lines in blocks of `block_events`.
fn store(dir: &Path, n: usize, block_events: usize) -> PathBuf {
    let log = dir.join("sample.log");
    std::fs::write(&log, sample(n).join("\n") + "\n").expect("write the corpus");
    let out = logpress()
        .arg("--data")
        .arg(dir)
        .arg("ingest-file")
        .arg(&log)
        .env("LOGPRESS_BLOCK_EVENTS", block_events.to_string())
        .output()
        .expect("run ingest-file");
    assert!(
        out.status.success(),
        "ingest failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    dir.to_path_buf()
}

/// A config file that turns retention off, written into `dir`.
///
/// `ingest-file` stamps events from a fixed synthetic base so that ingesting
/// the same corpus twice produces the same bytes, which makes every such store
/// look older than the 30-day default the moment an agent opens it.
fn no_retention(dir: &Path) -> PathBuf {
    let path = dir.join("logpress.toml");
    std::fs::write(&path, "[retention]\nmax_age_days = 0\n").expect("write the config");
    path
}

/// What a query printed, and the counters it printed them with.
struct Answer {
    stdout: String,
    from_cache: u64,
    decoded: u64,
    /// Milliseconds spent loading the template table, and zero when it was
    /// never loaded. See `a_hit_does_not_read_the_id_tables`.
    templates_ms: f64,
    /// The same for the trained zstd dictionaries.
    zdicts_ms: f64,
}

fn ask(data: &Path, args: &[&str], cache: bool) -> Answer {
    let mut cmd = logpress();
    cmd.arg("--data")
        .arg(data)
        .arg("query")
        .arg("--since")
        .arg("2000-01-01T00:00:00Z")
        .args(args)
        .env("LOGPRESS_QUERY_STATS_JSON", "1");
    if !cache {
        cmd.env("LOGPRESS_QUERY_CACHE", "0");
    }
    let out = cmd.output().expect("run query");
    assert!(
        out.status.success(),
        "query {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    let line = stderr
        .lines()
        .find(|l| l.starts_with("QUERYSTATS "))
        .unwrap_or_else(|| panic!("no QUERYSTATS line in:\n{stderr}"));
    let st: serde_json::Value =
        serde_json::from_str(&line["QUERYSTATS ".len()..]).expect("QUERYSTATS is JSON");
    Answer {
        stdout: String::from_utf8_lossy(&out.stdout).to_string(),
        from_cache: st["blocks_from_cache"].as_u64().expect("blocks_from_cache"),
        decoded: st["blocks_decoded"].as_u64().expect("blocks_decoded"),
        templates_ms: st["templates_ms"].as_f64().expect("templates_ms"),
        zdicts_ms: st["zdicts_ms"].as_f64().expect("zdicts_ms"),
    }
}

/// The rendered answer with the work counters taken out.
///
/// `_summary` carries `elapsed_ms`, `blocks_decoded` and friends, which
/// describe how the answer was reached, not what it is, and are expected to
/// differ since a hit reads nothing. Everything else in it is the answer
/// and is compared.
fn answer_only(stdout: &str) -> String {
    stdout
        .split('\n')
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let mut v: serde_json::Value =
                serde_json::from_str(l).unwrap_or_else(|e| panic!("not a JSON line: {e}\n{l}"));
            if let Some(s) = v.get_mut("_summary").and_then(|s| s.as_object_mut()) {
                for k in [
                    "elapsed_ms",
                    "first_result_ms",
                    "scanned",
                    "blocks_decoded",
                    "blocks_from_cache",
                    "blocks_pruned",
                ] {
                    s.remove(k);
                }
            }
            v.to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Every shape worth caching, plus the ones this never caches, so a change
/// that starts caching one has to update this list too.
const SHAPES: &[&[&str]] = &[
    &["--limit", "50", "--json"],
    &["--order", "desc", "--limit", "50", "--json"],
    &["--contains", "tenant 3", "--limit", "50", "--json"],
    &[
        "--contains",
        "no-such-token-anywhere",
        "--limit",
        "50",
        "--json",
    ],
    &["--min-severity", "17", "--limit", "50", "--json"],
    &["--group-by", "severity", "--limit", "0", "--json"],
    &["--group-by", "template", "--limit", "10", "--json"],
    &["--group-by", "service", "--limit", "0", "--json"],
    &["--group-by", "host", "--limit", "0", "--json"],
    &[
        "--histogram",
        "1m",
        "--contains",
        "tenant 3",
        "--limit",
        "5",
        "--json",
    ],
    &["--histogram", "1h", "--limit", "20", "--json"],
];

/// Checked that it's really a hit, too, or the comparison proves nothing.
#[test]
fn a_hit_returns_exactly_what_a_cold_run_returns() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data = store(dir.path(), 3_000, 300);

    for shape in SHAPES {
        let cold = ask(&data, shape, false);
        // Fill, then ask again: the second ask is the one under test.
        let _ = ask(&data, shape, true);
        let warm = ask(&data, shape, true);
        // Either it hit the cache, or needed no block at all, which is a
        // stronger property: `--group-by severity` or `service` answers
        // from minute counters now, reading zero blocks, so there's nothing
        // for a cache to save.
        assert!(
            warm.from_cache > 0 || warm.decoded == 0,
            "{shape:?} neither hit the cache nor avoided the blocks entirely, \
             so the comparison proves nothing"
        );
        assert_eq!(
            answer_only(&warm.stdout),
            answer_only(&cold.stdout),
            "{shape:?} answered differently from the cache"
        );
    }
}

/// The tables a block can't be decoded without (templates, trained
/// dictionaries, the rest of `query::tables`) are loaded by the first block
/// that has to be decoded. A query the cache answers whole decodes none, so
/// it must load none of them.
///
/// Pinned here because the stdout wouldn't change if a later edit loaded
/// them again at the top of the query; only these two counters would move,
/// so this is the only place that regression would be caught.
#[test]
fn a_hit_does_not_read_the_id_tables() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data = store(dir.path(), 3_000, 300);
    let shape: &[&str] = &["--limit", "50", "--json"];

    let cold = ask(&data, shape, true);
    assert!(cold.decoded > 0, "the cold run decoded no block");
    assert!(
        cold.templates_ms > 0.0 && cold.zdicts_ms > 0.0,
        "the cold run read no id tables, so the comparison proves nothing:          templates {} ms, zstd dictionaries {} ms",
        cold.templates_ms,
        cold.zdicts_ms
    );

    let warm = ask(&data, shape, true);
    assert!(warm.from_cache > 0, "the second run never hit the cache");
    assert_eq!(warm.decoded, 0, "the second run still decoded a block");
    assert_eq!(
        (warm.templates_ms, warm.zdicts_ms),
        (0.0, 0.0),
        "a query answered entirely from the cache read the id tables anyway"
    );
}

/// The same, with the pushdown off. The two filter paths must not share
/// entries, and each must still agree with its own cold run.
#[test]
fn a_hit_matches_a_cold_run_with_the_pushdown_off_too() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data = store(dir.path(), 2_000, 250);
    let shape: &[&str] = &["--contains", "tenant 3", "--limit", "50", "--json"];

    let with = {
        let _ = ask(&data, shape, true);
        ask(&data, shape, true)
    };
    let without = {
        let mut cmd = logpress();
        cmd.arg("--data")
            .arg(&data)
            .arg("query")
            .arg("--since")
            .arg("2000-01-01T00:00:00Z")
            .args(shape)
            .env("LOGPRESS_QUERY_PUSHDOWN", "0")
            .env("LOGPRESS_QUERY_STATS_JSON", "1");
        let first = cmd.output().expect("run query");
        assert!(first.status.success());
        let second = cmd.output().expect("run query");
        String::from_utf8_lossy(&second.stdout).to_string()
    };
    assert!(with.from_cache > 0, "the pushdown-on run never hit");
    assert_eq!(
        answer_only(&without),
        answer_only(&with.stdout),
        "the two filter paths disagree once one of them is cached"
    );
}

/// Compaction rewrites blocks under new ids. The answers stored against the
/// old ones must become unreachable, not merely stale, and the query must
/// still be right.
#[test]
fn a_compacted_block_cannot_answer_from_the_cache() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data = store(dir.path(), 2_000, 100);
    // Every row, and under the cap above which a page is an export, not a
    // cache entry.
    let shape: &[&str] = &["--limit", "5000", "--json"];

    let before = ask(&data, shape, true);
    let warm = ask(&data, shape, true);
    assert!(warm.from_cache > 0, "the cache never filled");
    assert_eq!(common::stats(&data)["blocks"].as_u64().expect("blocks"), 20);

    // A block size 20x larger makes every existing block a candidate, and a
    // one-second interval means the first tick compacts.
    let cfg = no_retention(&data);
    let mut agent = common::Agent::start_with(&data, |cmd| {
        cmd.arg("--config")
            .arg(&cfg)
            .env("LOGPRESS_BLOCK_EVENTS", "2000")
            .env("LOGPRESS_COMPACTION_CHECK_INTERVAL_SECS", "1")
            .env("LOGPRESS_COMPACTION_MAX_BLOCKS_PER_PASS", "32");
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let mut blocks = 20;
    while std::time::Instant::now() < deadline {
        blocks = common::stats(&data)["blocks"].as_u64().expect("blocks");
        if blocks < 20 {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    agent.kill();
    assert!(blocks < 20, "compaction never ran: still {blocks} blocks");

    let after = ask(&data, shape, true);
    assert_eq!(
        after.from_cache, 0,
        "a block compaction replaced still answered from the cache"
    );
    assert!(after.decoded > 0, "nothing was read after compaction");
    assert_eq!(
        answer_only(&after.stdout),
        answer_only(&before.stdout),
        "compaction plus the cache changed the answer"
    );
}

/// Retention unlinks a whole day file, and a day that comes back starts its
/// block ids at 1 again: fill the cache, expire the day, write that same
/// day again with different lines, and require the answer to be the new
/// lines and nothing else.
///
/// Everything a cache key could be built from is the same between the two
/// stores: day stamp, block ids, synthetic timestamps, row counts. Only the
/// text differs, so a cache that survived the unlink would answer with
/// lines no longer in the store.
#[test]
fn a_day_that_was_expired_and_written_again_answers_with_the_new_lines() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data = store(dir.path(), 1_000, 200);
    let shape: &[&str] = &["--limit", "5000", "--json"];

    let warm = {
        let _ = ask(&data, shape, true);
        ask(&data, shape, true)
    };
    assert!(warm.from_cache > 0, "the cache never filled");

    // Every event carries the fixed synthetic ingest base, so the default
    // 30-day retention takes the whole store on the agent's first pass.
    // Retention on, explicitly: the harness turns it off by default, but
    // this test wants the real limit to do its work, so it asks for it
    // instead of inheriting the default.
    let mut agent = common::Agent::start_with(&data, |cmd| {
        cmd.env("LOGPRESS_RETENTION_MAX_AGE_DAYS", "30");
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while std::time::Instant::now() < deadline {
        if common::stats(&data)["blocks"].as_u64() == Some(0) {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    agent.kill();
    assert_eq!(
        common::stats(&data)["blocks"].as_u64(),
        Some(0),
        "retention never took the day file"
    );
    // Unlinking a day file is the one event that can make a block id mean
    // something else later, so retention throws the answers away with it.
    assert!(
        !data.join("query-cache").exists(),
        "retention deleted a day file and left its answers behind"
    );

    let empty = ask(&data, shape, true);
    assert_eq!(
        empty.from_cache, 0,
        "an expired block answered from the cache"
    );
    assert_eq!(
        answer_only(&empty.stdout).trim(),
        "",
        "an expired store returned rows"
    );

    // The same day, written again, with lines nothing has ever seen.
    let log = dir.path().join("second.log");
    let lines: Vec<String> = (0..1_000)
        .map(|i| {
            format!(
                "2026-08-19 10:{:02}:{:02},000 INFO [worker-{}] Reaper: reclaimed lease {} \
                 for tenant {} after {}s",
                i / 60 % 60,
                i % 60,
                i % 4,
                i,
                i % 7,
                i % 97
            )
        })
        .collect();
    std::fs::write(&log, lines.join("\n") + "\n").expect("write the second corpus");
    let out = logpress()
        .arg("--data")
        .arg(&data)
        .arg("ingest-file")
        .arg(&log)
        .env("LOGPRESS_BLOCK_EVENTS", "200")
        .output()
        .expect("run ingest-file");
    assert!(out.status.success());

    let again = ask(&data, shape, true);
    let cold = ask(&data, shape, false);
    assert_eq!(
        answer_only(&again.stdout),
        answer_only(&cold.stdout),
        "the rewritten day answered with something a cold run does not"
    );
    assert!(
        again.stdout.contains("reclaimed lease"),
        "the rewritten day's own lines are missing"
    );
    assert!(
        !again.stdout.contains("finished request"),
        "a line from the expired day came back out of the cache"
    );
}

/// A window that has moved covers mostly the same sealed blocks, so it's
/// mostly a hit; an exact-match cache would miss every time.
#[test]
fn a_window_that_moves_still_hits() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data = store(dir.path(), 6_000, 200); // 30 blocks

    // The store's own span, so the steps below are in range.
    let span = ask(&data, &["--limit", "1", "--json"], false);
    let first: serde_json::Value =
        serde_json::from_str(span.stdout.lines().next().expect("a row")).expect("json");
    let base = first["time"].as_str().expect("a time").to_string();
    // Events are stamped one millisecond apart from a fixed base, so the
    // store spans six seconds and a block is 200 ms. A step of 350 ms
    // doesn't land on a block boundary, so a cache that only hit there
    // would be measuring the test.
    let start_ms = base[20..23].parse::<u64>().expect("milliseconds");
    let mut served = 0u64;
    let mut read = 0u64;
    for step in 0..8u64 {
        let lo = format!("{}{:03}Z", &base[..20], (start_ms + step * 350) % 1000);
        let mut cmd = logpress();
        let out = cmd
            .arg("--data")
            .arg(&data)
            .arg("query")
            .arg("--since")
            .arg(if step == 0 { base.clone() } else { lo })
            .arg("--group-by")
            .arg("severity")
            .arg("--limit")
            .arg("0")
            .arg("--json")
            .env("LOGPRESS_QUERY_STATS_JSON", "1")
            .output()
            .expect("run query");
        assert!(out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        let line = stderr
            .lines()
            .find(|l| l.starts_with("QUERYSTATS "))
            .expect("QUERYSTATS");
        let st: serde_json::Value =
            serde_json::from_str(&line["QUERYSTATS ".len()..]).expect("json");
        if step > 0 {
            served += st["blocks_from_cache"].as_u64().expect("from_cache");
            read += st["blocks_decoded"].as_u64().expect("decoded");
        }
    }
    let rate = served as f64 / (served + read) as f64;
    assert!(
        rate > 0.8,
        "a moving window hit only {served} of {} blocks ({rate:.0}%); \
         keying on block ids is supposed to make this nearly all hits",
        served + read
    );
}

/// Off means off: nothing read, nothing written, no directory created.
#[test]
fn the_cache_can_be_turned_off_and_leaves_nothing_behind() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data = store(dir.path(), 600, 200);
    let cfg = dir.path().join("off.toml");
    std::fs::write(&cfg, "[query]\nresult_cache = false\n").expect("write the config");

    for _ in 0..2 {
        let out = logpress()
            .arg("--config")
            .arg(&cfg)
            .arg("--data")
            .arg(&data)
            .arg("query")
            .arg("--since")
            .arg("2000-01-01T00:00:00Z")
            .arg("--limit")
            .arg("10")
            .output()
            .expect("run query");
        assert!(out.status.success());
    }
    assert!(
        !data.join("query-cache").exists(),
        "the cache was written despite result_cache = false"
    );
}

/// The bound is enforced by eviction, not by refusing to store.
///
/// Measured as growth, not as an absolute: SQLite's own pages and
/// write-ahead log sit on top of the entries, so a file a few times the
/// limit is expected. What must not happen is the file growing with the
/// number of questions ever asked, which is what a cache that never evicts
/// does.
#[test]
fn the_cache_is_bounded_and_is_not_counted_as_stored_data() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data = store(dir.path(), 4_000, 100); // 40 blocks
    let cap = 32_768u64;
    let cfg = dir.path().join("small.toml");
    std::fs::write(
        &cfg,
        format!("[query]\nresult_cache = true\nresult_cache_max_bytes = {cap}\n"),
    )
    .expect("write the config");

    // An aggregate over the whole store, so every question stores an entry
    // per block, not the two a page stops at.
    let ask_one = |needle: String| {
        let out = logpress()
            .arg("--config")
            .arg(&cfg)
            .arg("--data")
            .arg(&data)
            .arg("query")
            .arg("--since")
            .arg("2000-01-01T00:00:00Z")
            .arg("--contains")
            .arg(needle)
            .arg("--group-by")
            .arg("severity")
            .arg("--limit")
            .arg("0")
            .output()
            .expect("run query");
        assert!(out.status.success());
    };
    let size = || -> u64 {
        std::fs::read_dir(data.join("query-cache"))
            .expect("the cache directory")
            .filter_map(|e| e.ok())
            .filter_map(|e| e.metadata().ok())
            .filter(|m| m.is_file())
            .map(|m| m.len())
            .sum()
    };

    for t in 0..7 {
        ask_one(format!("tenant {t}"));
    }
    let after_seven = size();
    assert!(after_seven > 0, "nothing was cached at all");
    for t in 7..61 {
        ask_one(format!("request {t} "));
    }
    let after_sixty = size();
    assert!(
        after_sixty < after_seven * 2,
        "a {cap}-byte cache grew from {after_seven} to {after_sixty} bytes over \
         eight times as many questions; it is not evicting"
    );
    assert!(
        after_sixty < 8 * cap,
        "a {cap}-byte cache is holding {after_sixty} bytes"
    );

    let stats = common::stats(&data);
    let db = stats["db_bytes"].as_u64().expect("db_bytes");
    let cache = stats["cache_bytes"].as_u64().expect("cache_bytes");
    assert!(cache > 0, "stats does not report the cache it is holding");
    // `db_bytes` walks the data directory a file at a time, and the cache is a
    // subdirectory. A store must not look larger for having answered a
    // question.
    let day_files: u64 = std::fs::read_dir(&data)
        .expect("the data directory")
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_file())
        .filter_map(|e| e.metadata().ok())
        .map(|m| m.len())
        .sum();
    assert_eq!(
        db, day_files,
        "db_bytes counted something that is not a file"
    );
}
