//! The `_summary` object every answer carries, and the two numbers in it that measure
//! time instead of results.

use super::*;

/// `logpress query`'s stdout and stderr, from the shipped binary.
pub(super) fn cli_out(extra: &[&str]) -> (String, String) {
    let out = cli(extra).output().expect("run logpress query");
    assert!(
        out.status.success(),
        "logpress query {extra:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    (
        String::from_utf8(out.stdout).expect("stdout is utf-8"),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// Whether stderr carries the always-on line, told apart from `--explain`'s
/// own output by the phrase only it uses.
pub(super) fn has_cost_line(stderr: &str) -> bool {
    stderr
        .lines()
        .any(|l| l.contains(" matched of ") && l.contains(" blocks decoded"))
}

/// Every query says what it cost. An opt-in counter is never there at the moment someone
/// wants it: wanting it is what makes someone turn `--explain` on, by which point the
/// query is already over.
///
/// On stderr, not in the answer: `docs/QUERY-API.md` promises a plain row query returns
/// rows and nothing else, which is what lets a client tell a zero-count aggregate from a
/// dropped one.
#[tokio::test]
async fn every_query_says_what_it_cost_without_being_asked() {
    // `cli` runs with `--json`, the strict case: the line must reach stderr while stdout
    // stays one row per line for whatever is parsing it.
    let (stdout, stderr) = cli_out(&["--since", ALL, "--limit", "3"]);
    assert!(
        has_cost_line(&stderr),
        "a query said nothing about what it cost:\n{stderr}"
    );
    assert_eq!(stdout.lines().count(), 3);
    assert!(
        !stdout.contains("_summary"),
        "the contract that a row query returns rows and nothing else broke:\n{stdout}"
    );

    // The one place it must not appear. `--explain` prints every number in it
    // and eleven lines more, and two summaries of one query is noise.
    let (_, stderr) = cli_out(&["--since", ALL, "--limit", "3", "--explain"]);
    assert!(
        stderr.contains("first result after"),
        "--explain stopped explaining:\n{stderr}"
    );
    assert!(
        !has_cost_line(&stderr),
        "--explain printed the summary twice:\n{stderr}"
    );

    record(
        "always_on_summary",
        serde_json::json!({
            "stream": "stderr",
            "opt_in_before": ["--explain", "LOGPRESS_QUERY_STATS_JSON"],
            "line": cli_out(&["--since", ALL, "--limit", "3"])
                .1
                .lines()
                .find(|l| l.contains(" matched of "))
                .unwrap_or_default(),
        }),
    );
}

/// The `_summary` object says what shape it is in, on both paths, first.
///
/// A schema version is what lets a client ask what shape it is holding: a
/// new field such as `blocks_from_cache` appearing, and a change to whether
/// the line is emitted at all, are both shape changes a fixed field list
/// cannot signal on its own.
#[tokio::test]
async fn the_summary_says_what_shape_it_is_in() {
    let f = fixture();
    // Cache off: the summary this asserts on carries `blocks_decoded` and
    // `blocks_from_cache`, which is exactly what a warm shared fixture moves.
    let state = state_for(&f.dir, |cfg| cfg.query.result_cache = false);
    let body = serde_json::json!({ "since": ALL, "histogram": "1s" }).to_string();
    let (resp, _) = roundtrip(state, &post("/v1/aggregate", &body)).await;
    assert_eq!(resp.status, 200, "{}", resp.text());
    let got = resp.text();

    let v: serde_json::Value = serde_json::from_str(got.trim()).expect("the line must parse");
    assert_eq!(
        v["_summary"]["v"],
        crate::api::render::SUMMARY_SCHEMA,
        "the summary must name its own shape: {got}"
    );
    // First, so a person reading one long line and a parser reading a stream
    // both meet the version before the fields it describes.
    assert!(
        got.starts_with(&format!(
            r#"{{"_summary":{{"v":{},"#,
            crate::api::render::SUMMARY_SCHEMA
        )),
        "the version is not the first field: {got}"
    );
    // The CLI prints the same bytes, since both call `write_summary`; a version emitted by
    // only one of them would say the two shapes are the same when the version is the only
    // thing telling them apart.
    // `--limit 0`, since `/v1/aggregate` sets that itself: without it the CLI's page of a
    // hundred would differ from this answer in `emitted`, a real difference and not a drift.
    let cli = cli_json(&["--since", ALL, "--histogram", "1s", "--limit", "0"]);
    let cli_summary = cli
        .lines()
        .find(|l| l.contains("\"_summary\""))
        .expect("the CLI prints a summary for an aggregate");
    assert_eq!(mask_timings(cli_summary), mask_timings(got.trim()));
}

/// The aggregate still marks itself in the answer, which is the signal that
/// keeping the always-on line out of the body protects.
#[tokio::test]
async fn the_summary_object_still_means_an_aggregate_was_asked_for() {
    let (rows_only, _) = cli_out(&["--since", ALL, "--limit", "3"]);
    assert!(!rows_only.contains("_summary"));

    let (aggregated, _) = cli_out(&["--since", ALL, "--limit", "3", "--group-by", "severity"]);
    assert_eq!(
        aggregated
            .lines()
            .filter(|l| l.contains("\"_summary\""))
            .count(),
        1,
        "an aggregate must still be marked by exactly one summary line:\n{aggregated}"
    );
}

/// Where measurement fragments are written, when they are wanted at all.
pub(super) const REPORT_DIR_VAR: &str = "LOGPRESS_QUERY_API_REPORT";

/// Record one measurement for later reporting.
///
/// An ordinary test run writes nothing. Setting the variable to a directory turns the
/// same assertions into the evidence behind the published numbers, instead of a second
/// harness that could drift away from them.
pub(super) fn record(name: &str, value: serde_json::Value) {
    let Some(dir) = std::env::var_os(REPORT_DIR_VAR) else {
        return;
    };
    let dir = PathBuf::from(dir);
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    if let Ok(text) = serde_json::to_vec_pretty(&value) {
        let _ = std::fs::write(dir.join(format!("{name}.json")), text);
    }
}

/// A severity a producer chose is text, and text can contain a quote.
///
/// `severity_name` returns the stored severity text verbatim, including a producer's own
/// spelling when OTLP ingest keeps it. That text must be JSON-escaped like `body` beside
/// it: interpolated raw, a stray quote or backslash would emit a line that is not JSON,
/// on the CLI too, since both call `write_row`.
#[test]
fn a_severity_a_producer_chose_still_leaves_the_line_parseable() {
    let nasty = "WEIRD\"\\\u{1}";
    let ev = crate::RenderedEvent {
        time_unix_nano: 0,
        severity_number: 9,
        severity_text: nasty,
        body: std::borrow::Cow::Borrowed("a body"),
        trace_id: None,
        span_id: None,
        host: None,
    };
    let mut out = Vec::new();
    super::write_row(&mut out, &ev).expect("write");
    let line = String::from_utf8(out).expect("utf8");

    let parsed: serde_json::Value =
        serde_json::from_str(line.trim_end()).unwrap_or_else(|e| panic!("not JSON: {e}: {line}"));
    assert_eq!(
        parsed["severity"], nasty,
        "the severity did not survive the round trip"
    );
}
