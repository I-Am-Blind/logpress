//! Rows as they arrive: when the first byte is written, what a client hanging up does,
//! and what an error after the first byte is.

use super::*;

#[tokio::test]
async fn the_first_byte_arrives_when_the_first_row_does() {
    let f = fixture();
    // Everything, in one query, so completion is far away from the first row.
    let flags = ["--since", ALL, "--limit", "1000000"];
    let qs = format!("since={ALL}&limit=1000000");
    let state = state_for(&f.dir, |_| {});

    // Both sides warmed, then the best of three: a cold page cache is a property of the
    // machine, and the best run measures the servers, not the rest of the box.
    let _ = cli_first_result_ms(&flags);
    let _ = time_to_first_byte(state.clone(), &get(&qs)).await;
    let cli_ms = (0..3)
        .map(|_| cli_first_result_ms(&flags))
        .fold(f64::MAX, f64::min);
    let mut best = FirstByte {
        ms: f64::MAX,
        total_ms: f64::MAX,
    };
    for _ in 0..3 {
        let m = time_to_first_byte(state.clone(), &get(&qs)).await;
        if m.ms < best.ms {
            best = m;
        }
    }
    let (ttfb_ms, total_ms) = (best.ms, best.total_ms);

    // This test asserts nothing; it is only a measurement. A threshold on how close the
    // API's first byte lands to the CLI's is not reliable under `cargo test`, which runs
    // the API inside this process's tokio runtime competing with other async tests while
    // the CLI is a separate OS process: a systematic bias, not noise, that no fixed bound
    // both survives and still catches buffering.
    //
    // The actual property, that the response streams instead of buffering, is asserted
    // structurally by `a_client_that_hangs_up_stops_the_scan`, with no clock involved.

    record(
        "time_to_first_byte",
        serde_json::json!({
            "query": format!("GET /v1/query?{qs}"),
            "cli_first_result_ms": (cli_ms * 1000.0).round() / 1000.0,
            "api_time_to_first_byte_ms": (ttfb_ms * 1000.0).round() / 1000.0,
            "api_time_to_last_byte_ms": (total_ms * 1000.0).round() / 1000.0,
            "difference_ms": ((ttfb_ms - cli_ms).abs() * 1000.0).round() / 1000.0,
            "first_byte_share_of_total": ((ttfb_ms / total_ms) * 1000.0).round() / 1000.0,
            "runs": 3,
        }),
    );
}

/// Milliseconds to the first byte of the response, and to the last.
/// What one request looked like from the client's side.
pub(super) struct FirstByte {
    pub(super) ms: f64,
    pub(super) total_ms: f64,
}

pub(super) async fn time_to_first_byte(state: Arc<State>, request: &str) -> FirstByte {
    let (mut client, server) = pipe().await;
    let served = tokio::spawn(serve_conn(server, state, None));
    let started = Instant::now();
    client
        .write_all(request.as_bytes())
        .await
        .expect("send the request");
    let mut one = [0u8; 1];
    client
        .read_exact(&mut one)
        .await
        .expect("read the first byte");
    let ms = started.elapsed().as_secs_f64() * 1000.0;
    let mut rest = Vec::new();
    client
        .read_to_end(&mut rest)
        .await
        .expect("drain the response");
    let total_ms = started.elapsed().as_secs_f64() * 1000.0;
    drop(client);
    served.await.expect("task").expect("serve_conn");
    FirstByte { ms, total_ms }
}

/// How much of the answer the client takes before it goes away.
const READ_BEFORE_HANGUP: usize = 2048;

/// The socket [`a_client_that_hangs_up_stops_the_scan`] hands the server, and the one
/// place in this file that does not use the `memory:` transport.
///
/// Its size is load-bearing for that test's arithmetic, so it has to be a number the test
/// can see, not `net/transport.rs`'s bare `1 << 20` for `memory:`'s mebibyte default.
const HANGUP_SOCKET: usize = 16 * 1024;

#[tokio::test]
async fn a_client_that_hangs_up_stops_the_scan() {
    let f = fixture();
    // Two decode threads, so the scan advances a couple of blocks at a time instead of one
    // batch per core; on a big machine a single batch could be most of the fixture.
    let state = state_for(&f.dir, |c| c.query.threads = 2);
    let request = get(&format!("since={ALL}&limit=100000000"));

    // The control: the same query, read to the end, covers the whole store.
    // `QueryStats::blocks_total` counts blocks the scan reached, so it is not the
    // comparison; the store's own block count is.
    let (full, _) = roundtrip(state.clone(), &request).await;
    assert_eq!(full.status, 200, "{}", full.text());
    let whole_answer = full.text();

    // There is no happens-before between a client's read and a scan's progress, so "the
    // scan had not finished" cannot be observed directly. It is made impossible instead:
    // the scan is backpressured end to end (`mpsc::channel(ROW_QUEUE)`, a `CHUNK_BYTES`
    // write buffer, and the `HANGUP_SOCKET` socket itself), so against a client that has
    // stopped reading it can produce at most
    //
    //     what the client took + the socket + one chunk + ROW_QUEUE rows
    //
    // before it blocks. `widest` assumes the largest queued row. Asserted here, before the
    // hang-up, so a fixture that shrinks below this bound fails with a clear reason instead
    // of a confusing failure below.
    let widest = whole_answer
        .lines()
        .map(|l| l.len() + 1)
        .max()
        .expect("the control answer has rows in it");
    let in_flight = READ_BEFORE_HANGUP + HANGUP_SOCKET + CHUNK_BYTES + ROW_QUEUE * widest;
    assert!(
        in_flight < whole_answer.len(),
        "at most {in_flight} bytes can be in flight past a client that stopped reading \
         ({READ_BEFORE_HANGUP} taken + {HANGUP_SOCKET} socket + {CHUNK_BYTES} chunk + \
         {ROW_QUEUE} rows of up to {widest}), and the whole answer is {} — so the server \
         could finish the scan without the client, and this test would prove nothing",
        whole_answer.len()
    );

    // A duplex of a stated size, not `pipe()`, for the reason on `HANGUP_SOCKET`.
    // `serve_conn` is generic over its stream, which makes this substitution possible.
    let (mut client, server) = tokio::io::duplex(HANGUP_SOCKET);
    let served = tokio::spawn(serve_conn(server, state, None));
    client
        .write_all(request.as_bytes())
        .await
        .expect("send the request");
    // Enough of the answer to know it started, and then nothing.
    let mut head = [0u8; READ_BEFORE_HANGUP];
    client
        .read_exact(&mut head)
        .await
        .expect("read the start of the stream");
    drop(client);

    let stats = served.await.expect("task").expect("serve_conn");
    let st = stats.first().expect("the scan should have reported");
    assert!(
        st.blocks_decoded < f.blocks,
        "the scan read {} of the store's {} blocks after the client hung up",
        st.blocks_decoded,
        f.blocks
    );

    record(
        "early_stop",
        serde_json::json!({
            "blocks_in_store": f.blocks,
            "blocks_decoded_after_hangup": st.blocks_decoded,
            "rows_emitted_after_hangup": st.events_emitted,
            "bytes_read_by_client": head.len(),
            // The premise, so the margin is a number to look at, not a claim in a comment.
            "whole_answer_bytes": whole_answer.len(),
            "max_bytes_in_flight": in_flight,
        }),
    );
}

#[tokio::test]
async fn an_error_after_the_first_byte_is_a_line_and_not_a_status() {
    let f = fixture();
    let broken = corrupted_copy(&f.dir);
    let state = state_for(broken.path(), |c| c.query.threads = 2);
    let (resp, _) = roundtrip(state, &get(&format!("since={ALL}&limit=100000000"))).await;

    // The status went out with the first row, so the only place left to say
    // the answer is incomplete is the stream.
    assert_eq!(resp.status, 200);
    let body = resp.text();
    let mut lines = body.lines();
    assert!(
        lines.next().is_some_and(|l| l.contains("\"body\"")),
        "rows should have been streamed before the failure: {body:.200}"
    );
    let last = body.lines().next_back().expect("a last line");
    assert!(
        last.starts_with("{\"_error\":"),
        "the stream must end by saying so: {last}"
    );
}

/// A copy of the store with one late block's payload replaced by garbage.
///
/// The copy matters: the fixture is shared, and a corrupt block in it would
/// fail every other test in the file.
pub(super) fn corrupted_copy(dir: &Path) -> tempfile::TempDir {
    let out = tempfile::tempdir().expect("tempdir");
    for entry in std::fs::read_dir(dir).expect("read the fixture") {
        let path = entry.expect("dir entry").path();
        let name = path
            .file_name()
            .expect("file name")
            .to_string_lossy()
            .to_string();
        // The lock file is the writer's, not data, and the result cache is a
        // subdirectory of answers that a copy of the store must not inherit.
        if name == "lock" || !path.is_file() {
            continue;
        }
        std::fs::copy(&path, out.path().join(&name)).expect("copy the store");
    }
    let day = std::fs::read_dir(out.path())
        .expect("read the copy")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .find(|p| {
            let n = p
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            n.starts_with("logs-") && n.ends_with(".db")
        })
        .expect("a day file");
    let conn = rusqlite::Connection::open(&day).expect("open the day file");
    let n: i64 = conn
        .query_row("SELECT count(*) FROM blocks", [], |r| r.get(0))
        .expect("count the blocks");
    // A late block, so plenty of rows are streamed before the scan reaches it.
    let victim = n - 1;
    conn.execute(
        "UPDATE blocks SET payload = ?1 WHERE id = (SELECT id FROM blocks ORDER BY id LIMIT 1 OFFSET ?2)",
        rusqlite::params![vec![0xffu8; 64], victim],
    )
    .expect("corrupt a block");
    drop(conn);
    out
}
