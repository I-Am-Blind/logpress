//! What a request that cannot be answered is told, and what the
//! connection does next.

use super::*;

#[tokio::test]
async fn a_misspelling_is_named_rather_than_ignored() {
    let f = fixture();
    let state = state_for(&f.dir, |_| {});

    let cases: Vec<(&str, String, u16, &str)> = vec![
        ("unknown parameter", get("limt=5"), 400, "limt"),
        ("unparseable number", get("limit=lots"), 400, "limit"),
        ("bad order", get("order=sideways"), 400, "asc or desc"),
        ("bad histogram", get("histogram=soon"), 400, "histogram"),
        ("bad trace id", get("trace_id=nope"), 400, "trace_id"),
        // A window that cannot contain anything is a bad request, not an empty result: a
        // 200 with no rows would read as "nothing matched", not "the window runs backwards".
        (
            "reversed window",
            get("since=2h&until=3h"),
            400,
            "--until is before --since",
        ),
        ("repeated parameter", get("limit=1&limit=2"), 400, "twice"),
        (
            "unknown body field",
            post("/v1/query", r#"{"contian":"x"}"#),
            400,
            "contian",
        ),
        (
            "wrong media type",
            "POST /v1/query HTTP/1.1\r\nHost: t\r\nContent-Type: text/plain\r\n\
             Content-Length: 2\r\nConnection: close\r\n\r\n{}"
                .to_string(),
            415,
            "application/json",
        ),
        (
            "unknown route",
            "GET /v1/logs HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n".to_string(),
            404,
            "/v1/query",
        ),
        (
            "wrong method",
            "DELETE /v1/query HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n".to_string(),
            405,
            "GET or POST",
        ),
        (
            "query string on a post",
            post("/v1/query?since=1h", "{}"),
            400,
            "query string",
        ),
        (
            "aggregate is post only",
            "GET /v1/aggregate HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n".to_string(),
            405,
            "POST /v1/aggregate",
        ),
        // Every way a cursor can be wrong gets a sentence instead of a page. A cursor
        // quietly ignored or misread would return rows with an unmarked hole in them.
        (
            "cursor that is not one",
            get("cursor=nonsense"),
            400,
            "cursor",
        ),
        (
            "cursor from a later shape",
            get("cursor=v9:0000000000000000:20231114:1:0"),
            400,
            "v1",
        ),
        // A well-formed cursor whose fingerprint belongs to some other query: the mistake
        // a client reaches by paging a relative window, so the body says so.
        (
            "cursor from another query",
            get("cursor=v1:0000000000000000:20231114:1:0"),
            400,
            "a different query",
        ),
        (
            "cursor with a histogram",
            get("cursor=start&histogram=1s"),
            400,
            "histogram or group_by",
        ),
        (
            "cursor on the aggregate endpoint",
            post("/v1/aggregate", r#"{"cursor":"start","histogram":"1s"}"#),
            400,
            "nothing on it to page through",
        ),
    ];

    for (case, request, status, wanted) in cases {
        let (resp, stats) = roundtrip(state.clone(), &request).await;
        assert_eq!(resp.status, status, "{case}: {}", resp.text());
        assert!(
            resp.text().contains(wanted),
            "{case}: {} does not name {wanted}",
            resp.text()
        );
        assert!(stats.is_empty(), "{case}: a refused request must not scan");
    }
}

#[tokio::test]
async fn one_connection_can_carry_more_than_one_query() {
    let f = fixture();
    let state = state_for(&f.dir, |_| {});
    let (mut client, server) = pipe().await;
    let served = tokio::spawn(serve_conn(server, state, None));

    let mut buf = Vec::new();
    for limit in [3usize, 5] {
        let request =
            format!("GET /v1/query?since={ALL}&limit={limit} HTTP/1.1\r\nHost: t\r\n\r\n");
        client
            .write_all(request.as_bytes())
            .await
            .expect("send the request");
        let resp = read_response(&mut client, &mut buf).await;
        assert_eq!(resp.status, 200, "{}", resp.text());
        assert_eq!(resp.header("connection"), Some("keep-alive"));
        assert_eq!(resp.text().lines().count(), limit);
    }
    drop(client);
    let stats = served.await.expect("task").expect("serve_conn");
    assert_eq!(
        stats.len(),
        2,
        "both queries should have run on one connection"
    );
}
