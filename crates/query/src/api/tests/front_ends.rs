//! One parser, reached over HTTP and from the command line.

use super::*;

/// `logpress query <flags>` as far as the CLI parses it, handed to the constructor the
/// server hands its own request to.
///
/// Runs the binary's real [`QueryArgs`] instead of a copy of its defaults. The wrapper
/// exists because clap parses a command line, not a struct, but flattens the same
/// declaration `logpress query` is built from: a flag added there is a flag here.
pub(super) fn cli_parts(flags: &[&str]) -> QueryParts {
    #[derive(clap::Parser)]
    struct OneCommand {
        #[command(flatten)]
        query: crate::cmd::QueryArgs,
    }
    let mut argv = vec!["logpress"];
    argv.extend_from_slice(flags);
    <OneCommand as clap::Parser>::parse_from(argv).query.parts()
}

/// The same request, asked as flags and as parameters, must resolve to the same query.
///
/// Compares the built query instead of the answer: on this fixture, two differing
/// defaults could still produce the same bytes (a 24h window and a 48h one both return
/// nothing against data stamped in 2023), so comparing answers would miss the bug.
#[test]
fn the_cli_and_the_api_build_the_same_query_from_the_same_request() {
    // One clock for both sides. `since` is an age, so reading the real one
    // twice would put the two windows however far apart the test took.
    let now = 1_700_000_000_000_000_000;

    let cases: [(&str, &[&str], &str); 3] = [
        // Nothing given: every value in the result is a default, and this is
        // the case nothing else holds.
        ("nothing given", &[], ""),
        // Only the window, which is what a caller who says one thing says.
        ("only the window", &["--since", "2h"], "since=2h"),
        (
            "every parameter given",
            &[
                "--since",
                "2023-11-14T22:13:22Z",
                "--until",
                "2023-11-14T22:13:24Z",
                "--contains",
                "handled task 42 ",
                "--service",
                "checkout",
                "--host",
                "no-such-host",
                "--min-severity",
                "17",
                "--trace-id",
                "00000000000000000000000000000001",
                "--order",
                "desc",
                "--histogram",
                "5s",
                "--group-by",
                "template",
                "--limit",
                "7",
            ],
            "since=2023-11-14T22:13:22Z&until=2023-11-14T22:13:24Z\
             &contains=handled%20task%2042%20&service=checkout&host=no-such-host\
             &min_severity=17&trace_id=00000000000000000000000000000001&order=desc\
             &histogram=5s&group_by=template&limit=7",
        ),
    ];

    for (case, flags, qs) in cases {
        let from_cli = cli_parts(flags)
            .into_opts(now)
            .unwrap_or_else(|e| panic!("{case}: the CLI side: {e}"));
        let from_api = QueryRequest::from_query_string(qs)
            .unwrap_or_else(|e| panic!("{case}: the query string: {e}"))
            .to_opts(now)
            .unwrap_or_else(|e| panic!("{case}: the API side: {e}"));
        // Through `Debug` because `QueryOpts` is not `PartialEq`, and it is the better
        // comparison anyway: a field added later is compared the day it is added.
        assert_eq!(
            format!("{from_cli:?}"),
            format!("{from_api:?}"),
            "{case}: the CLI and the API built different queries"
        );
    }
}

/// A zone offset survives the query string and moves the window.
///
/// The offset must actually shift the window: discarding it would land every spelling on
/// the same UTC digits with a `200` and no sign anything was wrong. The `+` must also
/// reach the parser as a plus, not a decoded space, which is this file's own
/// percent-decoding choice.
///
/// The malformed case is tested here too, since an HTTP caller only sees the `400` body.
#[test]
fn a_zone_offset_in_a_query_string_moves_the_window() {
    let now = 1_700_000_000_000_000_000;
    let opts = |qs: &str| {
        format!(
            "{:?}",
            QueryRequest::from_query_string(qs)
                .unwrap_or_else(|e| panic!("{qs}: {e}"))
                .to_opts(now)
                .unwrap_or_else(|e| panic!("{qs}: {e}"))
        )
    };
    let utc = opts("since=2026-08-19T12:00:00Z&until=2026-08-19T13:00:00Z");
    assert_eq!(
        opts("since=2026-08-19T14:00:00+02:00&until=2026-08-19T15:00:00+02:00"),
        utc,
        "an offset east of UTC"
    );
    assert_eq!(
        opts("since=2026-08-19T04:00:00-08:00&until=2026-08-19T05:00:00-08:00"),
        utc,
        "an offset west of UTC"
    );
    assert_ne!(
        opts("since=2026-08-19T14:00:00Z&until=2026-08-19T15:00:00Z"),
        utc,
        "the same digits read as UTC are a different window, or the offset did nothing"
    );

    let e = QueryRequest::from_query_string("since=2026-08-19T12:00:00%2B25:00")
        .expect("the query string itself is well formed")
        .to_opts(now)
        .expect_err("a +25:00 zone must be refused rather than ignored");
    assert!(
        e.contains("since/until"),
        "the 400 must name the field: {e}"
    );
    assert!(e.contains("25:00"), "the 400 must name the problem: {e}");
}

#[tokio::test]
async fn the_aggregate_endpoint_returns_one_object_and_no_rows() {
    let f = fixture();
    // Cache off on both sides: this test is about the shape of the answer, not caching,
    // and the shared fixture makes "which side warmed it first" depend on the test runner.
    let state = state_for(&f.dir, |cfg| cfg.query.result_cache = false);
    // `--limit 0` is what "no rows" means to the CLI, so the two are still the
    // same bytes.
    let want = cli_json_cold(&["--since", ALL, "--histogram", "1s", "--limit", "0"]);
    let body = serde_json::json!({ "since": ALL, "histogram": "1s" }).to_string();
    let (resp, _) = roundtrip(state.clone(), &post("/v1/aggregate", &body)).await;

    assert_eq!(resp.status, 200, "{}", resp.text());
    let got = resp.text();
    assert_eq!(got.lines().count(), 1, "one object, no rows: {got}");
    assert!(got.contains("\"_summary\""), "{got}");
    assert!(got.contains("\"emitted\":0"), "{got}");
    assert_eq!(mask_timings(&got), mask_timings(&want));

    // Without an aggregate there is nothing for it to return, and saying so
    // beats returning an empty body that looks like "no data".
    let body = serde_json::json!({ "since": ALL }).to_string();
    let (resp, stats) = roundtrip(state, &post("/v1/aggregate", &body)).await;
    assert_eq!(resp.status, 400);
    assert!(
        resp.text().contains("histogram or group_by"),
        "{}",
        resp.text()
    );
    assert!(stats.is_empty(), "a refused request must not scan");
}

#[tokio::test]
async fn an_aggregate_that_counts_nothing_still_says_so() {
    let f = fixture();
    let state = state_for(&f.dir, |_| {});
    // Matches no row, so every count is zero and both arrays are empty, but the body still
    // must be the summary object: an empty body is what a row query returns on no match.
    let needle = "no row anywhere holds this";
    let body =
        serde_json::json!({ "since": ALL, "contains": needle, "histogram": "1s" }).to_string();
    let (resp, _) = roundtrip(state.clone(), &post("/v1/aggregate", &body)).await;

    assert_eq!(resp.status, 200, "{}", resp.text());
    let got = resp.text();
    assert_eq!(
        got.lines().count(),
        1,
        "one object and nothing else: {got:?}"
    );

    let v: serde_json::Value = serde_json::from_str(got.trim()).expect("the line must parse");
    let sm = &v["_summary"];
    assert_eq!(sm["matched"], 0, "{got}");
    assert_eq!(sm["emitted"], 0, "{got}");
    assert_eq!(sm["histogram"].as_array().map(Vec::len), Some(0), "{got}");
    assert_eq!(sm["groups"].as_array().map(Vec::len), Some(0), "{got}");
    // The width is echoed even with no buckets, so a renderer can label an
    // empty chart without re-parsing the request it just sent.
    assert_eq!(sm["bucket_ns"], 1_000_000_000u64, "{got}");

    // The other half: a plain row query that matches nothing still returns nothing. Adding
    // a summary here would break a reader expecting `--json` as one row per line.
    let body = serde_json::json!({ "since": ALL, "contains": needle }).to_string();
    let (resp, _) = roundtrip(state, &post("/v1/query", &body)).await;
    assert_eq!(resp.status, 200);
    assert_eq!(resp.text(), "", "a row query owes no summary");
    assert_eq!(cli_json(&["--since", ALL, "--contains", needle]), "");
}
