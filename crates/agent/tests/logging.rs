//! Tests `logging.format` through the shipped binary: stderr is one JSON
//! object per line when set, stdout is untouched, and the default stays
//! human-readable.
//!
//! Each test reads the `debug!` line `main` emits right after building the
//! subscriber. It needs no store, so these tests exercise only the formatter.

mod common;

use std::path::Path;
use std::process::Output;

/// Run in `cwd`, so a `logpress.toml` written there is discovered for real.
fn run_in(cwd: &Path, env: &[(&str, &str)], args: &[&str]) -> Output {
    let mut c = common::logpress();
    c.current_dir(cwd);
    c.args(args);
    for (k, v) in env {
        c.env(k, v);
    }
    c.output().expect("running logpress")
}

/// `profile` reads no store, so these tests need no data directory.
const CHEAP: [&str; 3] = ["--log-level", "debug", "profile"];

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// Parses each diagnostic line as JSON; panics with the offending line, not
/// just its index.
fn json_lines(text: &str) -> Vec<serde_json::Value> {
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            serde_json::from_str(l).unwrap_or_else(|e| {
                panic!("a diagnostic line is not JSON ({e}); the whole of stderr was:\n{text}")
            })
        })
        .collect()
}

#[test]
fn json_format_writes_one_parseable_object_per_line() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("logpress.toml"),
        "[logging]\nformat = \"json\"\n",
    )
    .unwrap();

    let out = run_in(tmp.path(), &[], &CHEAP);
    assert!(out.status.success(), "{}", stderr(&out));
    let lines = json_lines(&stderr(&out));
    assert!(
        !lines.is_empty(),
        "nothing was logged at debug, so this proves nothing"
    );

    // Checked key by key: the message text isn't the contract and will
    // change, the four keys are.
    let first = &lines[0];
    let ts = first["ts"].as_str().expect("ts is a string");
    assert!(
        ts.len() == 24 && ts.ends_with('Z') && ts.as_bytes()[4] == b'-',
        "ts must be the same RFC 3339 rendering a stored event gets: {ts:?}"
    );
    assert_eq!(
        first["level"], "DEBUG",
        "level must be tracing's own token, so one rule matches both formats"
    );
    assert!(
        first["target"]
            .as_str()
            .is_some_and(|t| t.starts_with("logpress")),
        "target must be the emitting module path: {first}"
    );
    assert!(
        first["msg"]
            .as_str()
            .is_some_and(|m| m.contains("configuration")),
        "the message belongs under msg, not inside the envelope: {first}"
    );
}

#[test]
fn the_default_is_still_the_human_readable_line() {
    let tmp = tempfile::tempdir().unwrap();
    let out = run_in(tmp.path(), &[], &CHEAP);
    assert!(out.status.success(), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(
        err.contains("configuration"),
        "the debug line is missing entirely, so this proves nothing:\n{err}"
    );
    assert!(
        !err.trim_start().starts_with('{'),
        "with no configuration the format must stay text:\n{err}"
    );
}

#[test]
fn the_flag_beats_the_environment_beats_the_file() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("logpress.toml"),
        "[logging]\nformat = \"text\"\n",
    )
    .unwrap();

    let out = run_in(tmp.path(), &[], &CHEAP);
    assert!(
        !stderr(&out).trim_start().starts_with('{'),
        "the file asked for text: {}",
        stderr(&out)
    );

    let out = run_in(tmp.path(), &[("LOGPRESS_LOG_FORMAT", "json")], &CHEAP);
    json_lines(&stderr(&out));

    let mut args = vec!["--log-format", "text"];
    args.extend_from_slice(&CHEAP);
    let out = run_in(tmp.path(), &[("LOGPRESS_LOG_FORMAT", "json")], &args);
    assert!(
        !stderr(&out).trim_start().starts_with('{'),
        "--log-format must outrank LOGPRESS_LOG_FORMAT: {}",
        stderr(&out)
    );
}

/// Checks both the CLI flag and the config file; the refusal message must
/// show the bad value and the accepted ones.
#[test]
fn an_unknown_format_is_refused_by_name() {
    let tmp = tempfile::tempdir().unwrap();

    let mut args = vec!["--log-format", "jsn"];
    args.extend_from_slice(&CHEAP);
    let out = run_in(tmp.path(), &[], &args);
    assert!(!out.status.success(), "a bad --log-format was accepted");
    let e = stderr(&out);
    assert!(
        e.contains("jsn") && e.contains("\"text\"") && e.contains("\"json\""),
        "the refusal must show what was given and what is accepted:\n{e}"
    );

    std::fs::write(
        tmp.path().join("logpress.toml"),
        "[logging]\nformat = \"pretty\"\n",
    )
    .unwrap();
    let out = run_in(tmp.path(), &[], &CHEAP);
    assert!(!out.status.success(), "a bad logging.format was accepted");
    let e = stderr(&out);
    assert!(
        e.contains("text") && e.contains("json"),
        "serde's refusal must list the variants:\n{e}"
    );
}

/// The format setting must only affect stderr; a JSON line on stdout would
/// break `query --json`.
#[test]
fn stdout_is_untouched_by_the_setting() {
    let tmp = tempfile::tempdir().unwrap();
    let text = run_in(tmp.path(), &[], &CHEAP);
    let json = run_in(
        tmp.path(),
        &[("LOGPRESS_LOG_FORMAT", "json")],
        &["--log-level", "debug", "profile"],
    );
    assert_eq!(
        String::from_utf8_lossy(&text.stdout),
        String::from_utf8_lossy(&json.stdout),
        "the log format changed what was written to stdout"
    );
}
