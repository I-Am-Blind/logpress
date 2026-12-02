//! What a request must satisfy before it is answered: the token,
//! the throttle, the size limits and the connection cap.

use super::*;

#[tokio::test]
async fn a_network_endpoint_with_no_credential_is_refused_by_name() {
    let f = fixture();
    let ep = transport::Endpoint::parse("tcp:127.0.0.1:0").expect("parse");
    let m = match Server::bind(&ep, f.dir.clone(), Config::default()).await {
        Ok(_) => panic!("a tcp endpoint with no credential must not bind"),
        Err(e) => format!("{e:#}"),
    };
    assert!(
        m.contains("query.auth_token_file"),
        "the error must name the key: {m}"
    );

    // The same endpoint binds once there is a token to check against.
    let (cfg, _keep) = config_with_token(TOKEN);
    let bound = Server::bind(&ep, f.dir.clone(), cfg)
        .await
        .expect("bind with a token");
    assert!(
        bound.describe().starts_with("tcp:127.0.0.1:"),
        "{}",
        bound.describe()
    );

    record(
        "auth_refusal",
        serde_json::json!({
            "endpoint": "tcp:127.0.0.1:0",
            "without_auth_token_file": { "bound": false, "error": m },
            "with_auth_token_file": { "bound": true, "listening_on": bound.describe() },
        }),
    );
}

#[tokio::test]
async fn a_local_endpoint_needs_no_credential() {
    let f = fixture();
    let ep = transport::Endpoint::Memory("query-api-unauthenticated-local".into());
    // Reached through the filesystem, which is itself the access control here.
    Server::bind(&ep, f.dir.clone(), Config::default())
        .await
        .expect("bind a local endpoint");
}

#[tokio::test]
async fn a_missing_wrong_or_truncated_token_is_401_and_reads_no_blocks() {
    let f = fixture();
    let (cfg, _keep) = config_with_token(TOKEN);
    let state = Arc::new(State::new(f.dir.clone(), cfg).expect("state"));

    let mut refused = Vec::new();
    for (case, header) in [
        ("missing", None),
        ("wrong", Some(String::from("Bearer not-the-token-at-all"))),
        // One byte short of the real token: the case a compare that exits at
        // the first difference would leak a byte at a time.
        (
            "truncated",
            Some(format!("Bearer {}", &TOKEN[..TOKEN.len() - 1])),
        ),
        ("one_byte_over", Some(format!("Bearer {TOKEN}x"))),
        ("empty", Some(String::from("Bearer "))),
        ("wrong_scheme", Some(format!("Basic {TOKEN}"))),
    ] {
        let auth = header
            .map(|h| format!("Authorization: {h}\r\n"))
            .unwrap_or_default();
        let req = format!(
            "GET /v1/query?since={ALL} HTTP/1.1\r\nHost: t\r\n{auth}Connection: close\r\n\r\n"
        );
        let (resp, stats) = roundtrip(state.clone(), &req).await;
        assert_eq!(resp.status, 401, "{case}: {}", resp.text());
        assert_eq!(resp.header("www-authenticate"), Some("Bearer"), "{case}");
        assert!(stats.is_empty(), "{case}: a refused request ran a scan");
        refused.push(serde_json::json!({ "case": case, "status": 401, "blocks_read": 0 }));
    }

    // And the right token, with the trailing newline the token file carried,
    // is accepted.
    let req = format!(
        "GET /v1/query?since={ALL}&limit=1 HTTP/1.1\r\nHost: t\r\n\
         Authorization: Bearer {TOKEN}\r\nConnection: close\r\n\r\n"
    );
    let (resp, stats) = roundtrip(state, &req).await;
    assert_eq!(resp.status, 200, "{}", resp.text());
    assert_eq!(resp.text().lines().count(), 1);
    assert_eq!(stats.len(), 1);

    record(
        "auth_rejection",
        serde_json::json!({
            "refused": refused,
            "accepted": { "case": "correct", "status": 200, "rows": 1 },
        }),
    );
}

#[test]
fn an_empty_token_file_is_refused_rather_than_admitting_everything() {
    let f = tempfile::NamedTempFile::new().expect("token file");
    let mut cfg = Config::default();
    cfg.query.auth_token_file = Some(f.path().to_path_buf());
    let e = load_token(&cfg).unwrap_err();
    assert!(format!("{e:#}").contains("empty"), "{e:#}");
}

// The compare itself is tested in `auth`. This only checks that this path uses it: wrong,
// truncated, one byte over and empty are all 401. Constant-timeness is not something a
// unit test can assert.

/// A token minted by `logpress auth token` is one this server accepts.
///
/// The minting and the comparison live in different modules (`auth` and here); this test
/// runs one against the other, catching a shape mismatch (a stray newline, hex case, file
/// encoding) that unit tests on either side alone would miss.
#[tokio::test]
async fn a_minted_token_is_accepted_and_a_wrong_one_is_not() {
    let f = fixture();
    let minted = logpress_auth::mint_query_token().expect("mint");
    // Written by the command's own writer, not this module's, so the whole chain (mint,
    // write, load_token, compare) is the shipped one.
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("query.token");
    logpress_auth::write_query_token(&path, &minted).expect("write the minted token");
    let mut cfg = Config::default();
    cfg.query.auth_token_file = Some(path);
    let state = Arc::new(State::new(f.dir.clone(), cfg).expect("state"));

    let req = |token: &str| {
        format!(
            "GET /v1/query?since={ALL}&limit=1 HTTP/1.1\r\nHost: t\r\n\
             Authorization: Bearer {token}\r\nConnection: close\r\n\r\n"
        )
    };
    let (ok, stats) = roundtrip(state.clone(), &req(&minted)).await;
    assert_eq!(ok.status, 200, "{}", ok.text());
    assert_eq!(stats.len(), 1);

    // A second mint is a different token, and the first server refuses it: the property
    // that makes minting worth doing at all.
    let other = logpress_auth::mint_query_token().expect("mint");
    assert_ne!(other, minted);
    let (no, stats) = roundtrip(state, &req(&other)).await;
    assert_eq!(no.status, 401, "{}", no.text());
    assert!(stats.is_empty());
}

/// The address a failure is counted against is the peer's, without its port.
///
/// Binds a real listener and accepts a real connection instead of constructing the string
/// `throttle::key_for` expects, so a change in how `transport::Source` renders fails here
/// instead of silently giving every connection its own counter.
#[tokio::test]
async fn a_network_source_keys_on_the_address_without_the_port() {
    let ep = transport::Endpoint::parse("tcp:127.0.0.1:0").expect("parse");
    let mut listener = transport::Listener::bind(&ep).await.expect("bind");
    let bound = listener.describe();
    let dialled = transport::Endpoint::parse(&bound).expect("parse the bound address");
    let _client = transport::connect(&dialled).await.expect("connect");
    let server = listener.accept().await.expect("accept");

    assert_eq!(
        throttle::key_for(server.source()).as_deref(),
        Some("127.0.0.1"),
        "the source rendered as {}",
        server.source()
    );

    // A local connection is not counted at all: filesystem permissions are the access
    // control there, and every peer on one socket would otherwise share one counter.
    let (_c, local) = pipe().await;
    assert_eq!(throttle::key_for(local.source()), None);
}

/// Guessing is not free.
///
/// Timed with a lower bound only: an upper bound would fail on a loaded machine for a
/// reason that has nothing to do with the code. The reset is asserted on the counter
/// itself, not a second timing, since "fast" is not a thing a test can prove.
#[tokio::test]
async fn repeated_failures_from_one_address_are_slowed_and_a_success_clears_them() {
    let f = fixture();
    let (cfg, _keep) = config_with_token(TOKEN);
    let state = Arc::new(State::new(f.dir.clone(), cfg).expect("state"));
    let who = "198.51.100.7";

    let wrong = format!(
        "GET /v1/query?since={ALL} HTTP/1.1\r\nHost: t\r\n\
         Authorization: Bearer definitely-not-the-token\r\nConnection: close\r\n\r\n"
    );

    // The free attempts, then the first that is not free. Five requests, of
    // which only the last waits.
    let mut waited = Duration::ZERO;
    for i in 1..=5 {
        let began = Instant::now();
        let (resp, stats) = roundtrip_from(state.clone(), &wrong, Some(who)).await;
        waited = began.elapsed();
        assert_eq!(resp.status, 401, "attempt {i}: {}", resp.text());
        assert!(stats.is_empty(), "attempt {i} ran a scan");
    }
    assert!(
        waited >= Duration::from_millis(200),
        "the fifth wrong token from one address was answered in {waited:?}, \
         which is not a throttle"
    );

    // Another address has its own counter and is untouched by any of it.
    assert!(matches!(
        state.throttle.reserve("203.0.113.9"),
        Reservation::Now
    ));
    // And this one is now carrying a penalty.
    assert!(matches!(
        state.throttle.reserve(who),
        Reservation::After(_) | Reservation::TooMany
    ));

    // One success clears it instead of decrementing it: an attacker cannot reach this
    // branch without the token, and once they can the counter is the least of it.
    let right = format!(
        "GET /v1/query?since={ALL}&limit=1 HTTP/1.1\r\nHost: t\r\n\
         Authorization: Bearer {TOKEN}\r\nConnection: close\r\n\r\n"
    );
    let (resp, stats) = roundtrip_from(state.clone(), &right, Some(who)).await;
    assert_eq!(resp.status, 200, "{}", resp.text());
    assert_eq!(stats.len(), 1);
    assert!(
        matches!(state.throttle.reserve(who), Reservation::Now),
        "a success must clear the address, not pause it"
    );

    record(
        "auth_throttle",
        serde_json::json!({
            "address": who,
            "free_attempts": 3,
            "fifth_attempt_ms": waited.as_millis(),
            "cleared_by_success": true,
        }),
    );
}

/// A flood is refused instead of parked on a connection.
///
/// Driven to a deep queue through the throttle directly, since reaching one over the wire
/// would mean serving out real delays already covered by `Throttle::reserve`'s own tests.
/// What this adds is the wire answer: the status and a `Retry-After` a client can honour.
#[tokio::test]
async fn an_address_already_a_full_penalty_deep_is_refused_without_waiting() {
    let f = fixture();
    let (cfg, _keep) = config_with_token(TOKEN);
    let state = Arc::new(State::new(f.dir.clone(), cfg).expect("state"));
    let who = "198.51.100.23";

    // Past the doubling and onto the cap, then one reservation to put the
    // queue a further penalty out, which is what a concurrent flood does.
    for _ in 0..12 {
        state.throttle.failed(who);
    }
    assert!(matches!(state.throttle.reserve(who), Reservation::After(_)));

    // Even the right token: the queue is what is full, not the credential.
    let right = format!(
        "GET /v1/query?since={ALL}&limit=1 HTTP/1.1\r\nHost: t\r\n\
         Authorization: Bearer {TOKEN}\r\nConnection: close\r\n\r\n"
    );
    let began = Instant::now();
    let (resp, stats) = roundtrip_from(state, &right, Some(who)).await;
    assert_eq!(resp.status, 429, "{}", resp.text());
    assert_eq!(resp.header("retry-after"), Some(throttle::RETRY_AFTER));
    assert!(stats.is_empty());
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "a refusal must be immediate, not a wait dressed as one"
    );
}

/// `GET /healthz` is the one route the credential does not cover.
///
/// See `exempt_from_credential` for the reasoning. Checks the exemption is exactly one
/// method on one path, the other two operational routes did not come with it, and an
/// unauthenticated probe builds no penalty (it would, if the exemption sat below the
/// throttle instead of above it).
#[tokio::test]
async fn only_the_liveness_probe_is_reachable_without_the_token() {
    let f = fixture();
    let (cfg, _keep) = config_with_token(TOKEN);
    let state = Arc::new(State::new(f.dir.clone(), cfg).expect("state"));
    let who = "198.51.100.44";

    let bare = |method: &str, path: &str| {
        format!("{method} {path} HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
    };

    let mut outcome = Vec::new();
    for _ in 0..6 {
        let (resp, _) = roundtrip_from(state.clone(), &bare("GET", "/healthz"), Some(who)).await;
        assert_eq!(resp.status, 200, "{}", resp.text());
        assert_eq!(resp.text(), crate::health::LIVE_BODY);
    }
    outcome.push(serde_json::json!({ "route": "GET /healthz", "status": 200 }));

    // Six unauthenticated probes and the address is still clean, because the
    // probe never reached the credential to fail it.
    assert!(
        matches!(state.throttle.reserve(who), Reservation::Now),
        "a liveness probe must not build a penalty against the node running it"
    );

    // The two that do disclose something keep the credential, and still answer
    // normally to a probe that carries one.
    for path in ["/readyz", "/metrics"] {
        let (resp, _) = roundtrip_from(state.clone(), &bare("GET", path), Some(who)).await;
        assert_eq!(resp.status, 401, "GET {path}: {}", resp.text());
        outcome.push(serde_json::json!({ "route": format!("GET {path}"), "status": 401 }));

        let with_token = format!(
            "GET {path} HTTP/1.1\r\nHost: t\r\nAuthorization: Bearer {TOKEN}\r\n\
             Connection: close\r\n\r\n"
        );
        let (resp, _) = roundtrip(state.clone(), &with_token).await;
        assert_eq!(resp.status, 200, "GET {path}: {}", resp.text());
    }

    // The exemption is a method and a path, not just a path. Anything else calling
    // itself `/healthz` meets the credential like everything else.
    let (resp, _) = roundtrip_from(state.clone(), &bare("POST", "/healthz"), Some(who)).await;
    assert_eq!(resp.status, 401, "{}", resp.text());
    outcome.push(serde_json::json!({ "route": "POST /healthz", "status": 401 }));

    // And the token still works on it, so a probe that carries one is not
    // suddenly wrong.
    let with_token = format!(
        "GET /healthz HTTP/1.1\r\nHost: t\r\n\
         Authorization: Bearer {TOKEN}\r\nConnection: close\r\n\r\n"
    );
    let (resp, _) = roundtrip_from(state, &with_token, Some(who)).await;
    assert_eq!(resp.status, 200, "{}", resp.text());

    record("healthz_exemption", serde_json::json!(outcome));
}

#[tokio::test]
async fn a_query_over_the_block_bound_is_refused_and_names_it() {
    let f = fixture();
    let state = state_for(&f.dir, |c| c.query.max_blocks_scanned = 4);
    let (resp, stats) = roundtrip(state.clone(), &get(&format!("since={ALL}"))).await;

    assert_eq!(resp.status, 422, "{}", resp.text());
    let msg = resp.text();
    assert!(msg.contains("query.max_blocks_scanned is 4"), "{msg}");
    assert!(msg.contains(&format!("{} blocks", f.blocks)), "{msg}");
    assert!(
        stats.is_empty(),
        "a refused query must not scan a single block"
    );

    // A narrow enough window is still served, so the bound is on the query and
    // not on the store.
    let qs = "since=2023-11-14T22:13:21Z&until=2023-11-14T22:13:21.100Z&limit=3";
    let (resp, stats) = roundtrip(state, &get(qs)).await;
    assert_eq!(resp.status, 200, "{}", resp.text());
    assert_eq!(stats.len(), 1);

    record(
        "block_bound",
        serde_json::json!({
            "max_blocks_scanned": 4,
            "blocks_in_store": f.blocks,
            "wide_query": { "status": 422, "message": msg, "blocks_read": 0 },
            "narrow_query": { "status": 200, "blocks_decoded": stats[0].blocks_decoded },
        }),
    );
}

#[tokio::test]
async fn queries_past_max_concurrent_wait_rather_than_pile_up() {
    let f = fixture();
    let state = state_for(&f.dir, |c| c.query.max_concurrent = 1);
    let held = state.admission.acquire().await.expect("hold the only slot");

    let (mut client, server) = pipe().await;
    let served = tokio::spawn(serve_conn(server, state.clone(), None));
    client
        .write_all(get(&format!("since={ALL}&limit=1")).as_bytes())
        .await
        .expect("send");

    // Nothing comes back while the slot is taken: it is queued, not refused. The real
    // refusal only arrives after ADMISSION_WAIT, which this test does not wait for.
    let mut c = [0u8; 1];
    let early = tokio::time::timeout(Duration::from_millis(250), client.read(&mut c)).await;
    assert!(early.is_err(), "the query ran while the only slot was held");

    drop(held);
    let mut buf = Vec::new();
    let resp = read_response(&mut client, &mut buf).await;
    assert_eq!(resp.status, 200, "{}", resp.text());
    drop(client);
    let stats = served.await.expect("task").expect("serve_conn");
    assert_eq!(stats.len(), 1);
}

/// A connection past `query.max_connections` gets an answer instead of a reset, before it
/// has sent a single byte: the caller this bound exists for is one that never sends one.
#[tokio::test]
async fn a_connection_past_the_cap_is_told_so_before_it_has_said_anything() {
    let f = fixture();
    let ep = transport::Endpoint::Memory(format!("query-api-cap-{}", std::process::id()));
    let mut cfg = Config::default();
    cfg.query.max_connections = 1;
    let server = Server::bind(&ep, f.dir.clone(), cfg)
        .await
        .expect("bind memory:");
    tokio::spawn(server.serve());

    // A keep-alive request, so the first connection is still holding its slot
    // when the second arrives. Reading its answer is what makes that certain.
    let mut first = transport::connect(&ep).await.expect("connect");
    first
        .write_all(b"GET /healthz HTTP/1.1\r\nHost: t\r\n\r\n")
        .await
        .expect("send");
    let mut buf = Vec::new();
    assert_eq!(read_response(&mut first, &mut buf).await.status, 200);

    let mut second = transport::connect(&ep).await.expect("connect again");
    let mut buf2 = Vec::new();
    let refused = read_response(&mut second, &mut buf2).await;
    assert_eq!(refused.status, 503, "{}", refused.text());
    assert_eq!(
        refused.header("retry-after"),
        Some("1"),
        "a refusal a client can back off from"
    );
    assert!(
        refused.text().contains("query.max_connections"),
        "the refusal must name the setting: {}",
        refused.text()
    );

    // The slot must come back, or the cap is a lockout, not a bound.
    drop(first);
    drop(second);
    let mut admitted = false;
    for _ in 0..200 {
        let mut again = transport::connect(&ep).await.expect("connect a third time");
        again
            .write_all(b"GET /healthz HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .await
            .expect("send");
        let mut b = Vec::new();
        if read_response(&mut again, &mut b).await.status == 200 {
            admitted = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        admitted,
        "the slot never came back after a connection closed"
    );
}
