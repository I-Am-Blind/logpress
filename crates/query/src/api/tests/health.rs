//! Liveness, readiness and the metrics scrape.

use super::*;

/// A `GET` for `path` with no credential on it.
pub(super) fn probe(path: &str) -> String {
    format!("GET {path} HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
}

/// Liveness must not depend on the store, or a bad disk becomes a restart
/// loop. Asserted against a directory that holds no store at all: if
/// `/healthz` ever grows a read, this is the test that fails.
#[tokio::test]
async fn healthz_answers_without_a_store_to_read() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let state = state_for(tmp.path(), |_| {});
    let (resp, stats) = roundtrip(state, &probe("/healthz")).await;
    assert_eq!(resp.status, 200, "{}", resp.text());
    assert_eq!(resp.text(), "alive");
    assert!(stats.is_empty(), "a probe must not run a scan");
}

/// Readiness is the opposite: it exists precisely to fail where a query would.
#[tokio::test]
async fn readyz_is_200_on_a_store_and_503_on_a_directory_that_is_not_one() {
    let f = fixture();
    let (resp, _) = roundtrip(state_for(&f.dir, |_| {}), &probe("/readyz")).await;
    assert_eq!(resp.status, 200, "{}", resp.text());
    assert_eq!(resp.text(), "ready");

    let tmp = tempfile::tempdir().expect("tempdir");
    let (resp, _) = roundtrip(state_for(tmp.path(), |_| {}), &probe("/readyz")).await;
    assert_eq!(resp.status, 503, "{}", resp.text());
    // The commonest cause is a data_dir pointing at the wrong place, so the
    // body has to say which directory was looked in.
    let body = resp.text();
    assert!(
        body.contains(&tmp.path().display().to_string()),
        "the 503 must name the directory: {body}"
    );
    assert_eq!(
        resp.header("retry-after"),
        Some("5"),
        "a probe should be told to come back"
    );
}

/// The numbers a scrape reports must be the numbers the store holds: this endpoint's whole
/// claim is `logpress stats` without a shell on the box.
#[tokio::test]
async fn metrics_reports_the_same_figures_store_stats_does() {
    let f = fixture();
    let state = state_for(&f.dir, |_| {});
    let (resp, stats) = roundtrip(state, &probe("/metrics")).await;
    assert_eq!(resp.status, 200, "{}", resp.text());
    assert_eq!(
        resp.header("content-type"),
        Some("text/plain; version=0.0.4; charset=utf-8"),
        "a scraper checks the exposition version"
    );
    assert!(stats.is_empty(), "a scrape must not run a scan");

    let want = logpress_store::Store::open_readonly(&f.dir, &Config::default().storage)
        .expect("open the fixture")
        .stats()
        .expect("stats");
    let body = resp.text();
    for (name, value) in [
        ("logpress_store_present", 1),
        ("logpress_store_blocks", want.blocks),
        ("logpress_store_events", want.events),
        ("logpress_store_block_bytes", want.stored_bytes),
        ("logpress_store_templates", want.templates),
        ("logpress_store_day_files", want.day_files),
    ] {
        let line = format!("{name} {value}");
        assert!(body.contains(&line), "no {line:?} in:\n{body}");
    }
    assert!(
        body.contains("logpress_build_info{version=\""),
        "a scrape must identify the binary: {body}"
    );

    record(
        "metrics_scrape",
        serde_json::json!({
            "bytes": body.len(),
            "families": body.lines().filter(|l| l.starts_with("# TYPE ")).count(),
            "samples": body.lines().filter(|l| !l.starts_with('#')).count(),
            "blocks": want.blocks,
            "events": want.events,
        }),
    );
}

/// A store never written to is a state a collector really sits in: the scrape must show a
/// target that is up with a zero, not a failure.
#[tokio::test]
async fn metrics_on_a_directory_with_no_store_is_a_scrape_and_not_an_error() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (resp, _) = roundtrip(state_for(tmp.path(), |_| {}), &probe("/metrics")).await;
    assert_eq!(resp.status, 200, "{}", resp.text());
    assert!(
        resp.text().contains("logpress_store_present 0"),
        "{}",
        resp.text()
    );
}

// Which of the three operational routes the credential covers is tested in admission.rs,
// as `only_the_liveness_probe_is_reachable_without_the_token`, beside the credential.

/// A probe reuses its connection, so a 200 from one must leave the next request readable.
/// The wrong method on one of them must be a 405 naming the right one, not a 404.
#[tokio::test]
async fn a_probe_keeps_its_connection_and_a_wrong_method_says_so() {
    let f = fixture();
    let state = state_for(&f.dir, |_| {});
    let (mut client, server) = pipe().await;
    let served = tokio::spawn(serve_conn(server, state, None));
    client
        .write_all(
            b"GET /healthz HTTP/1.1\r\nHost: t\r\n\r\n\
              POST /metrics HTTP/1.1\r\nHost: t\r\nContent-Length: 0\r\n\r\n\
              GET /nope HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n",
        )
        .await
        .expect("send three requests");
    let mut buf = Vec::new();
    let first = read_response(&mut client, &mut buf).await;
    assert_eq!(first.status, 200, "{}", first.text());
    let second = read_response(&mut client, &mut buf).await;
    assert_eq!(second.status, 405, "{}", second.text());
    assert!(
        second.text().contains("GET /metrics"),
        "the 405 must name the method that works: {}",
        second.text()
    );
    let third = read_response(&mut client, &mut buf).await;
    assert_eq!(third.status, 404, "{}", third.text());
    assert!(
        third.text().contains("/healthz") && third.text().contains("/metrics"),
        "the endpoint list must mention the new routes: {}",
        third.text()
    );
    drop(client);
    served.await.expect("task").expect("serve_conn");
}
