//! Tests `logpress.toml`: that a setting reaches the thing it names, and
//! that flag > environment > file > default holds.
//!
//! Drives the shipped binary instead of calling `config` in process, since
//! these settings are only observable by watching the agent behave
//! differently.

mod common;

use std::path::{Path, PathBuf};
use std::process::Output;

/// Runs the binary in `cwd`, so `./logpress.toml` discovery is exercised for
/// real.
///
/// `common::logpress` drops every inherited `LOGPRESS_*` variable; an
/// inherited setting would silently outrank the file under test.
fn run_in(cwd: &Path, env: &[(&str, &str)], args: &[&str]) -> Output {
    let mut c = common::logpress();
    c.current_dir(cwd);
    c.args(args);
    for (k, v) in env {
        c.env(k, v);
    }
    c.output().expect("running logpress")
}

fn ok(out: &Output) -> String {
    assert!(
        out.status.success(),
        "command failed: {}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// A sample with nothing the masker will replace, and no timestamp: a
/// timestamped line scores above `sim_threshold`'s default even against
/// itself, so it can never show what the setting does.
fn write_wordy_log(dir: &Path, lines: usize) -> PathBuf {
    const REPLICAS: [&str; 6] = ["alpha", "beta", "gamma", "delta", "epsilon", "zeta"];
    let path = dir.join("wordy.log");
    let mut s = String::with_capacity(lines * 60);
    for i in 0..lines {
        s.push_str(&format!(
            "replica {} finished the nightly sweep cleanly\n",
            REPLICAS[i % REPLICAS.len()]
        ));
    }
    std::fs::write(&path, s).unwrap();
    path
}

/// A log whose lines all mine into a handful of templates, long enough to
/// fill several small blocks.
fn write_log(dir: &Path, lines: usize) -> PathBuf {
    let path = dir.join("in.log");
    let mut s = String::with_capacity(lines * 90);
    for i in 0..lines {
        s.push_str(&format!(
            "2023-11-14T22:13:{:02}.{:03}Z INFO svc.worker handled request {} for tenant {} in {}ms\n",
            (i / 100) % 60,
            i % 1000,
            i,
            i % 7,
            i % 53
        ));
    }
    std::fs::write(&path, s).unwrap();
    path
}

fn write_config(dir: &Path, body: &str) -> PathBuf {
    let path = dir.join("logpress.toml");
    std::fs::write(&path, body).unwrap();
    path
}

/// `logpress stats --json` on a fresh directory, as a probe for which data dir
/// the agent resolved: opening the store creates it.
fn stats_blocks(dir: &Path, cwd: &Path, env: &[(&str, &str)], args: &[&str]) -> u64 {
    let mut a: Vec<&str> = vec!["stats", "--json"];
    a.extend_from_slice(args);
    let out = ok(&run_in(cwd, env, &a));
    let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    let _ = dir;
    v["blocks"].as_u64().unwrap()
}

/// `server.data_dir` is observable from outside without ingesting anything:
/// whichever directory wins is the one that gets created.
#[test]
fn flag_beats_env_beats_file_beats_default() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    write_config(
        root,
        &format!("[server]\ndata_dir = {:?}\n", root.join("from-file")),
    );

    // 4. built-in default, with no file in sight.
    let bare = tempfile::tempdir().unwrap();
    if !Path::new("/etc/logpress/logpress.toml").exists() {
        let out = ok(&run_in(bare.path(), &[], &["stats"]));
        assert!(
            out.contains("logpress-data"),
            "with no config anywhere the built-in ./logpress-data must be used, got: {out}"
        );
    }

    // 3. the file beats the default.
    let out = ok(&run_in(root, &[], &["stats"]));
    assert!(
        out.contains("from-file"),
        "logpress.toml was not discovered in the cwd: {out}"
    );
    assert!(
        !out.contains("logpress-data"),
        "the default was used despite a config file: {out}"
    );

    // 2. the environment beats the file.
    let env_dir = root.join("from-env");
    let out = ok(&run_in(
        root,
        &[("LOGPRESS_DATA", env_dir.to_str().unwrap())],
        &["stats"],
    ));
    assert!(
        out.contains("from-env"),
        "LOGPRESS_DATA must outrank the config file: {out}"
    );

    // 1. the flag beats the environment.
    let flag_dir = root.join("from-flag");
    let out = ok(&run_in(
        root,
        &[("LOGPRESS_DATA", env_dir.to_str().unwrap())],
        &["--data", flag_dir.to_str().unwrap(), "stats"],
    ));
    assert!(
        out.contains("from-flag"),
        "--data must outrank LOGPRESS_DATA: {out}"
    );
}

/// `storage.block_events` has no flag, and its effect only shows in what got
/// written: it decides how many blocks a fixed record count is cut into.
#[test]
fn env_beats_file_for_a_storage_knob() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let log = write_log(root, 2000);
    let log = log.to_str().unwrap();

    // From the file: 500 events per block over 2,000 records is four blocks.
    write_config(root, "[storage]\nblock_events = 500\n");
    let d1 = root.join("d1");
    ok(&run_in(
        root,
        &[],
        &["--data", d1.to_str().unwrap(), "ingest-file", log],
    ));
    assert_eq!(
        stats_blocks(&d1, root, &[], &["--data", d1.to_str().unwrap()]),
        4,
        "storage.block_events from the file did not reach the block builder"
    );

    // From the environment, with the same file still present: two blocks.
    let d2 = root.join("d2");
    ok(&run_in(
        root,
        &[("LOGPRESS_BLOCK_EVENTS", "1000")],
        &["--data", d2.to_str().unwrap(), "ingest-file", log],
    ));
    assert_eq!(
        stats_blocks(&d2, root, &[], &["--data", d2.to_str().unwrap()]),
        2,
        "LOGPRESS_BLOCK_EVENTS must outrank storage.block_events"
    );
}

#[test]
fn explicit_config_outranks_the_local_file() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    write_config(
        root,
        &format!("[server]\ndata_dir = {:?}\n", root.join("local")),
    );
    let other = root.join("other.toml");
    std::fs::write(
        &other,
        format!("[server]\ndata_dir = {:?}\n", root.join("explicit")),
    )
    .unwrap();

    let out = ok(&run_in(
        root,
        &[],
        &["--config", other.to_str().unwrap(), "stats"],
    ));
    assert!(out.contains("explicit"), "--config was not honoured: {out}");
    assert!(
        !out.contains("local"),
        "./logpress.toml was used despite --config: {out}"
    );
}

#[test]
fn a_missing_explicit_config_is_an_error() {
    let tmp = tempfile::tempdir().unwrap();
    let out = run_in(
        tmp.path(),
        &[],
        &["--config", "/nope/logpress.toml", "stats"],
    );
    assert!(
        !out.status.success(),
        "a --config path that does not exist must not be ignored"
    );
    assert!(
        stderr(&out).contains("/nope/logpress.toml"),
        "{}",
        stderr(&out)
    );
}

/// Must stop the agent and say which file and which key.
#[test]
fn an_unknown_key_is_rejected_by_name() {
    let tmp = tempfile::tempdir().unwrap();
    let path = write_config(
        tmp.path(),
        "[storage]\nblock_events = 1000\nzstd_levl = 3\n",
    );
    let out = run_in(tmp.path(), &[], &["stats"]);
    assert!(
        !out.status.success(),
        "an unknown key must be fatal, not silently ignored"
    );
    let e = stderr(&out);
    assert!(
        e.contains(path.to_str().unwrap()),
        "the file was not named:\n{e}"
    );
    assert!(e.contains("zstd_levl"), "the bad key was not named:\n{e}");
}

#[test]
fn an_unknown_section_is_rejected_by_name() {
    let tmp = tempfile::tempdir().unwrap();
    write_config(tmp.path(), "[storeage]\nblock_events = 1000\n");
    let out = run_in(tmp.path(), &[], &["stats"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("storeage"), "{}", stderr(&out));
}

#[test]
fn a_malformed_file_names_the_file_and_the_line() {
    let tmp = tempfile::tempdir().unwrap();
    let path = write_config(tmp.path(), "[storage]\nzstd_level = \"seven\"\n");
    let out = run_in(tmp.path(), &[], &["stats"]);
    assert!(!out.status.success());
    let e = stderr(&out);
    assert!(
        e.contains(path.to_str().unwrap()),
        "the file was not named:\n{e}"
    );
    assert!(e.contains("zstd_level"), "the bad key was not named:\n{e}");
    assert!(e.contains("line 2"), "the line was not given:\n{e}");
}

#[test]
fn broken_toml_syntax_is_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    let path = write_config(tmp.path(), "[storage\nzstd_level = 3\n");
    let out = run_in(tmp.path(), &[], &["stats"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains(path.to_str().unwrap()),
        "{}",
        stderr(&out)
    );
}

#[test]
fn an_out_of_range_value_is_rejected_before_anything_runs() {
    let tmp = tempfile::tempdir().unwrap();
    write_config(tmp.path(), "[mining]\ndepth = 2\n");
    let out = run_in(tmp.path(), &[], &["stats"]);
    assert!(!out.status.success(), "mining.depth below 3 must not start");
    assert!(stderr(&out).contains("mining.depth"), "{}", stderr(&out));
    assert!(
        !tmp.path().join("logpress-data").exists(),
        "the store was opened before the config was validated"
    );
}

#[test]
fn a_mining_setting_reaches_the_miner() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let log = write_log(root, 600);
    let log = log.to_str().unwrap();

    let templates_of = |out: &str| -> u64 {
        out.lines()
            .find(|l| l.starts_with("templates "))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("no template count in:\n{out}"))
    };

    // Baseline: the shipped tuning mines these lines into templates.
    let d0 = root.join("d0");
    let base = templates_of(&ok(&run_in(
        root,
        &[],
        &["--data", d0.to_str().unwrap(), "ingest-file", log],
    )));
    assert!(
        base > 0,
        "the sample should mine into at least one template"
    );

    // A line shorter than `min_stable_tokens` never enters the tree, so
    // setting it above every line's token count must leave nothing mined.
    write_config(root, "[mining]\nmin_stable_tokens = 999\n");
    let d1 = root.join("d1");
    let none = templates_of(&ok(&run_in(
        root,
        &[],
        &["--data", d1.to_str().unwrap(), "ingest-file", log],
    )));
    assert_eq!(none, 0, "mining.min_stable_tokens did not reach the miner");

    // A tighter similarity threshold splits clusters the default merges.
    // Uses the wordy sample, since a timestamped line can't show it.
    let wordy = write_wordy_log(root, 600);
    let wordy = wordy.to_str().unwrap();
    let dw = root.join("dw");
    let wordy_base = templates_of(&ok(&run_in(
        root,
        &[],
        &["--data", dw.to_str().unwrap(), "ingest-file", wordy],
    )));
    write_config(root, "[mining]\nsim_threshold = 0.85\n");
    let d2 = root.join("d2");
    let split = templates_of(&ok(&run_in(
        root,
        &[],
        &["--data", d2.to_str().unwrap(), "ingest-file", wordy],
    )));
    assert!(
        split > wordy_base,
        "mining.sim_threshold did not reach the miner: \
         {split} templates at 0.85 vs {wordy_base} at the default"
    );
}

/// Above 1, a message shape that never recurs is never a template. A file of
/// lines that share nothing is the sharpest case.
#[test]
fn min_matches_decides_whether_a_one_off_line_is_a_template() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let log = root.join("unique.log");
    let word = |n: usize| -> String {
        let b = b"abcdefghijklmnopqrstuvwxyz";
        (0..3)
            .map(|k| b[(n / 26usize.pow(k)) % 26] as char)
            .collect()
    };
    let mut s = String::new();
    for i in 0..200usize {
        // Five varying tokens out of seven, so no two lines are similar enough
        // to join one cluster, and no digits, so the masker leaves them alone.
        s.push_str("2023-11-14T22:13:00.000Z INFO");
        for k in 0..5 {
            s.push(' ');
            s.push_str(&word(i * 5 + k));
        }
        s.push('\n');
    }
    std::fs::write(&log, s).unwrap();
    let log = log.to_str().unwrap();

    let templates_of = |out: &str| -> u64 {
        out.lines()
            .find(|l| l.starts_with("templates "))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("no template count in:\n{out}"))
    };

    write_config(root, "[mining]\nmin_matches = 1\n");
    let d1 = root.join("d1");
    let every = templates_of(&ok(&run_in(
        root,
        &[],
        &["--data", d1.to_str().unwrap(), "ingest-file", log],
    )));
    assert!(
        every > 100,
        "at min_matches 1 each one-off line is its own template, got {every}"
    );

    write_config(root, "[mining]\nmin_matches = 2\n");
    let d2 = root.join("d2");
    let recurring = templates_of(&ok(&run_in(
        root,
        &[],
        &["--data", d2.to_str().unwrap(), "ingest-file", log],
    )));
    assert!(
        recurring * 4 < every,
        "min_matches did not reach the miner: {recurring} templates at 2 against {every} at 1"
    );
}

/// A block written with a non-default level must be readable by a query
/// process that knows nothing about it.
#[test]
fn a_non_default_zstd_level_still_round_trips() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let log = write_log(root, 400);
    write_config(root, "[storage]\nzstd_level = 19\nblock_events = 100\n");
    let data = root.join("data");
    let data = data.to_str().unwrap();

    ok(&run_in(
        root,
        &[],
        &["--data", data, "ingest-file", log.to_str().unwrap()],
    ));
    // Read back in a fresh process from a directory with no config, to
    // prove the level is chosen by the writer, not fixed by the format.
    let elsewhere = tempfile::tempdir().unwrap();
    let out = ok(&run_in(
        elsewhere.path(),
        &[],
        &[
            "--data",
            data,
            "query",
            "--since",
            "2000-01-01T00:00:00Z",
            "--limit",
            "1000000",
        ],
    ));
    assert_eq!(out.lines().count(), 400, "not every record came back");
}
