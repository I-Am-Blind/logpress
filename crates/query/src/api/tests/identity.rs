//! Twelve query shapes, asked of both front ends and compared byte
//! for byte.

use super::*;

/// Each shape as the CLI takes it and as the API takes it. The two must answer
/// with the same bytes.
pub(super) fn shapes() -> Vec<(&'static str, Vec<String>, String)> {
    let s = |name, flags: &[&str], qs: &str| {
        (
            name,
            flags.iter().map(|f| f.to_string()).collect::<Vec<_>>(),
            qs.to_string(),
        )
    };
    vec![
        s("everything", &["--since", ALL], &format!("since={ALL}")),
        s(
            "contains",
            &["--since", ALL, "--contains", "handled task 42 "],
            &format!("since={ALL}&contains=handled%20task%2042%20"),
        ),
        s(
            "min_severity",
            &["--since", ALL, "--min-severity", "17"],
            &format!("since={ALL}&min_severity=17"),
        ),
        s(
            "service",
            &["--since", ALL, "--service", "checkout", "--limit", "40"],
            &format!("since={ALL}&service=checkout&limit=40"),
        ),
        s(
            "limit",
            &["--since", ALL, "--limit", "7"],
            &format!("since={ALL}&limit=7"),
        ),
        s(
            "newest_first",
            &["--since", ALL, "--order", "desc", "--limit", "25"],
            &format!("since={ALL}&order=desc&limit=25"),
        ),
        s(
            "window",
            &[
                "--since",
                "2023-11-14T22:13:22Z",
                "--until",
                "2023-11-14T22:13:24Z",
            ],
            "since=2023-11-14T22:13:22Z&until=2023-11-14T22:13:24Z",
        ),
        s(
            "host_matches_nothing",
            &["--since", ALL, "--host", "no-such-host"],
            &format!("since={ALL}&host=no-such-host"),
        ),
        s(
            "trace_id_matches_nothing",
            &[
                "--since",
                ALL,
                "--trace-id",
                "00000000000000000000000000000001",
            ],
            &format!("since={ALL}&trace_id=00000000000000000000000000000001"),
        ),
        s(
            "histogram",
            &["--since", ALL, "--histogram", "1s", "--limit", "5"],
            &format!("since={ALL}&histogram=1s&limit=5"),
        ),
        s(
            "group_by_severity",
            &["--since", ALL, "--group-by", "severity", "--limit", "5"],
            &format!("since={ALL}&group_by=severity&limit=5"),
        ),
        s(
            "contains_histogram_and_templates",
            &[
                "--since",
                ALL,
                "--contains",
                "in 7.",
                "--histogram",
                "5s",
                "--group-by",
                "template",
                "--limit",
                "3",
            ],
            &format!("since={ALL}&contains=in%207.&histogram=5s&group_by=template&limit=3"),
        ),
        // An aggregate over a needle in no row: both halves come back empty, same as a
        // plain row query with no rows. Checks the two stay distinguishable on both paths.
        s(
            "aggregate_matches_nothing",
            &[
                "--since",
                ALL,
                "--contains",
                "no row anywhere holds this",
                "--histogram",
                "1s",
                "--group-by",
                "severity",
            ],
            &format!(
                "since={ALL}&contains=no%20row%20anywhere%20holds%20this&histogram=1s&group_by=severity"
            ),
        ),
    ]
}

#[tokio::test]
async fn twelve_query_shapes_answer_exactly_as_the_cli_does() {
    let f = fixture();
    let state = state_for(&f.dir, |_| {});
    let mut report = Vec::new();

    for (name, flags, qs) in shapes() {
        let flags: Vec<&str> = flags.iter().map(String::as_str).collect();
        let want = cli_json(&flags);
        let (resp, stats) = roundtrip(state.clone(), &get(&qs)).await;

        assert_eq!(resp.status, 200, "{name}: {}", resp.text());
        assert_eq!(
            resp.header("content-type"),
            Some("application/x-ndjson"),
            "{name}"
        );
        assert_eq!(resp.header("transfer-encoding"), Some("chunked"), "{name}");
        assert_eq!(
            resp.header("content-length"),
            None,
            "{name}: a length would end streaming"
        );

        let got = resp.text();
        assert_eq!(
            mask_timings(&got),
            mask_timings(&want),
            "{name}: the API body is not what the CLI printed"
        );
        let summary = want.lines().filter(|l| l.contains("\"_summary\"")).count();
        report.push(serde_json::json!({
            "shape": name,
            "cli": format!("logpress query --json {}", flags.join(" ")),
            "api": format!("GET /v1/query?{qs}"),
            "bytes": want.len(),
            "rows": want.lines().count() - summary,
            "summary_line": summary == 1,
            "identical": true,
            "blocks_decoded": stats.first().map(|s| s.blocks_decoded).unwrap_or(0),
        }));
    }
    assert_eq!(report.len(), 13, "the gate is thirteen shapes");
    record("byte_identity", serde_json::json!({ "shapes": report }));
}

#[tokio::test]
async fn a_post_body_carries_what_a_query_string_should_not() {
    let f = fixture();
    let state = state_for(&f.dir, |_| {});
    // A substring with a plus, a space and a bracket in it: legal in a body,
    // and three separate escaping questions in a URL.
    let needle = "[req-00000064] handled task 401 in 13.";
    let want = cli_json(&["--since", ALL, "--contains", needle]);
    let body = serde_json::json!({ "since": ALL, "contains": needle }).to_string();
    let (resp, _) = roundtrip(state, &post("/v1/query", &body)).await;
    assert_eq!(resp.status, 200, "{}", resp.text());
    assert_eq!(mask_timings(&resp.text()), mask_timings(&want));
    assert!(!want.is_empty(), "the needle should have matched something");
}

#[tokio::test]
async fn an_empty_post_body_means_the_same_as_no_flags_at_all() {
    let f = fixture();
    let state = state_for(&f.dir, |_| {});
    // The CLI defaults to --since 24h, and `ingest-file` timestamps are fixed
    // in 2023, so both sides must return nothing at all.
    let want = cli_json(&[]);
    let (resp, _) = roundtrip(state, &post("/v1/query", "")).await;
    assert_eq!(resp.status, 200, "{}", resp.text());
    assert_eq!(resp.text(), want);
    assert_eq!(want, "", "the default window should hold no fixture data");
}
