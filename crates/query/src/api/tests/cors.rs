//! Preflight, and the origin headers every answer carries.

use super::*;

/// The origin the CORS tests configure. A real one, because the value is sent
/// verbatim and `config/validate.rs` refuses anything a browser would not send.
const ORIGIN: &str = "https://logs.example.com";

/// A preflight: what a browser sends before a request carrying a bearer token,
/// and by definition without one.
pub(super) fn preflight(path: &str) -> String {
    format!(
        "OPTIONS {path} HTTP/1.1\r\nHost: t\r\nOrigin: {ORIGIN}\r\n\
         Access-Control-Request-Method: GET\r\n\
         Access-Control-Request-Headers: authorization\r\n\
         Connection: close\r\n\r\n"
    )
}

/// A preflight carries no credential; meeting the credential check would get it a 401 and
/// a closed connection, so the browser would never send the real request.
///
/// Answered above the auth check for the same reason the check sits above the body read:
/// a preflight has no body either.
#[tokio::test]
async fn a_preflight_is_answered_above_the_credential_it_cannot_carry() {
    let f = fixture();
    let (mut cfg, _keep) = config_with_token(TOKEN);
    cfg.query.cors_allow_origin = Some(ORIGIN.into());
    let state = Arc::new(State::new(f.dir.clone(), cfg).expect("state"));

    let (resp, stats) = roundtrip(state.clone(), &preflight("/v1/query")).await;
    assert_eq!(
        resp.status,
        200,
        "a preflight must succeed: {}",
        resp.text()
    );
    assert_eq!(resp.header("access-control-allow-origin"), Some(ORIGIN));
    assert_eq!(
        resp.header("access-control-allow-methods"),
        Some("GET, POST, OPTIONS")
    );
    // Without `Authorization` named here the browser refuses to send the token
    // it just preflighted for, which is the same failure one layer down.
    assert!(
        resp.header("access-control-allow-headers")
            .unwrap_or_default()
            .to_ascii_lowercase()
            .contains("authorization"),
        "the preflight must allow the header it exists for: {:?}",
        resp.header("access-control-allow-headers")
    );
    assert!(resp.header("access-control-max-age").is_some());
    // The preflight's other requirement: `OPTIONS` must answer with the
    // route's `Allow` header, not a 405 that omits it.
    assert_eq!(resp.header("allow"), Some("GET, POST, OPTIONS"));
    assert!(
        stats.is_empty(),
        "a preflight must not read a block, credential or no credential"
    );

    // The request the preflight was asking about still needs the token and still carries
    // the origin: a browser drops a response that does not, however well the preflight went.
    let req = format!(
        "GET /v1/query?since={ALL}&limit=1 HTTP/1.1\r\nHost: t\r\nOrigin: {ORIGIN}\r\n\
         Authorization: Bearer {TOKEN}\r\nConnection: close\r\n\r\n"
    );
    let (resp, stats) = roundtrip(state, &req).await;
    assert_eq!(resp.status, 200, "{}", resp.text());
    assert_eq!(resp.header("transfer-encoding"), Some("chunked"));
    assert_eq!(resp.header("access-control-allow-origin"), Some(ORIGIN));
    assert_eq!(resp.text().lines().count(), 1);
    assert_eq!(stats.len(), 1);

    record(
        "cors_preflight",
        serde_json::json!({
            "request": "OPTIONS /v1/query with an Origin and no Authorization",
            "was": { "status": 401, "reason": "the credential check saw it first" },
            "now": { "status": 200, "allow_origin": ORIGIN, "blocks_read": 0 },
        }),
    );
}

/// A browser cannot read the body of a cross-origin response that has no
/// `Access-Control-Allow-Origin`, not even to show the status. Every response here is a
/// sentence naming what was wrong, so each one needs the header or its diagnostic is lost.
#[tokio::test]
async fn every_answer_carries_the_origin_including_the_refusals() {
    let f = fixture();
    let (mut cfg, _keep) = config_with_token(TOKEN);
    cfg.query.cors_allow_origin = Some(ORIGIN.into());
    let state = Arc::new(State::new(f.dir.clone(), cfg.clone()).expect("state"));
    // Its own state, because a bound low enough to refuse the whole fixture
    // would refuse the streamed rows above it too.
    cfg.query.max_blocks_scanned = 4;
    let bounded = Arc::new(State::new(f.dir.clone(), cfg).expect("state"));

    let authed = |line: &str| {
        format!(
            "{line} HTTP/1.1\r\nHost: t\r\nOrigin: {ORIGIN}\r\n\
             Authorization: Bearer {TOKEN}\r\nConnection: close\r\n\r\n"
        )
    };
    let cases: Vec<(&str, Arc<State>, String, u16)> = vec![
        (
            "streamed rows",
            state.clone(),
            authed(&format!("GET /v1/query?since={ALL}&limit=1")),
            200,
        ),
        (
            "unknown parameter",
            state.clone(),
            authed("GET /v1/query?limt=5"),
            400,
        ),
        ("unknown route", state.clone(), authed("GET /v1/logs"), 404),
        (
            "wrong method",
            state.clone(),
            authed("DELETE /v1/query"),
            405,
        ),
        (
            "over the block bound",
            bounded,
            authed(&format!("GET /v1/query?since={ALL}")),
            422,
        ),
        // The 401 too: a UI whose token has gone stale learns that from this
        // response or not at all.
        (
            "no credential",
            state.clone(),
            format!("GET /v1/query?since={ALL} HTTP/1.1\r\nHost: t\r\nOrigin: {ORIGIN}\r\n\r\n"),
            401,
        ),
    ];
    for (case, state, request, status) in cases {
        let (resp, _) = roundtrip(state, &request).await;
        assert_eq!(resp.status, status, "{case}: {}", resp.text());
        assert_eq!(
            resp.header("access-control-allow-origin"),
            Some(ORIGIN),
            "{case}: a browser cannot read this response at all"
        );
    }
}

/// The default: this endpoint returns every stored log line, so a browser reaching it
/// must be a decision someone makes, not one they get by leaving a key out.
#[tokio::test]
async fn no_configured_origin_means_no_cors_headers_at_all() {
    let f = fixture();
    let state = state_for(&f.dir, |_| {});
    assert!(
        Config::default().query.cors_allow_origin.is_none(),
        "the default must stay closed"
    );

    // `OPTIONS` is still answered, not 401'd or 405'd without an `Allow`, and the body
    // names the key: a failed preflight in a devtools network pane would otherwise dead-end.
    let (resp, stats) = roundtrip(state.clone(), &preflight("/v1/query")).await;
    assert_eq!(resp.status, 200, "{}", resp.text());
    assert_eq!(resp.header("allow"), Some("GET, POST, OPTIONS"));
    assert_eq!(resp.header("access-control-allow-origin"), None);
    assert_eq!(resp.header("access-control-allow-methods"), None);
    assert!(
        resp.text().contains("query.cors_allow_origin"),
        "the refusal must name the key: {}",
        resp.text()
    );
    assert!(stats.is_empty());

    // An ordinary answer is unaffected: no header, and the rows unchanged.
    let (resp, stats) = roundtrip(state, &get(&format!("since={ALL}&limit=2"))).await;
    assert_eq!(resp.status, 200, "{}", resp.text());
    assert_eq!(resp.header("access-control-allow-origin"), None);
    assert_eq!(resp.text().lines().count(), 2);
    assert_eq!(stats.len(), 1);
}

/// A preflight leaves the connection usable, which is what lets the browser
/// send the request it was asking about down the same one.
#[tokio::test]
async fn a_preflight_does_not_end_the_connection() {
    let f = fixture();
    let state = state_for(&f.dir, |c| c.query.cors_allow_origin = Some(ORIGIN.into()));
    let (mut client, server) = pipe().await;
    let served = tokio::spawn(serve_conn(server, state, None));

    let mut buf = Vec::new();
    let keep_alive = format!(
        "OPTIONS /v1/query HTTP/1.1\r\nHost: t\r\nOrigin: {ORIGIN}\r\n\
         Access-Control-Request-Method: GET\r\n\r\n"
    );
    client
        .write_all(keep_alive.as_bytes())
        .await
        .expect("send the preflight");
    let resp = read_response(&mut client, &mut buf).await;
    assert_eq!(resp.status, 200, "{}", resp.text());
    assert_eq!(resp.header("connection"), Some("keep-alive"));

    let req = format!("GET /v1/query?since={ALL}&limit=4 HTTP/1.1\r\nHost: t\r\n\r\n");
    client.write_all(req.as_bytes()).await.expect("send it");
    let resp = read_response(&mut client, &mut buf).await;
    assert_eq!(resp.status, 200, "{}", resp.text());
    assert_eq!(resp.text().lines().count(), 4);

    drop(client);
    let stats = served.await.expect("task").expect("serve_conn");
    assert_eq!(stats.len(), 1, "only the real request should have scanned");
}
