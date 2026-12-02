//! Answering from a store holding a block that cannot be read.

use super::*;

/// A store with exactly one unreadable block, built for these tests alone.
///
/// Not the shared fixture: a corrupt block in it would turn every CLI comparison in this
/// crate into a test of this feature.
///
/// Returns the directory, the damaged block's id, and how many events it held, so an
/// assertion can target that block instead of just counting fewer rows.
pub(super) fn damaged_store() -> (tempfile::TempDir, PathBuf, i64, i64) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path().join("data");
    let log = tmp.path().join("damaged.log");
    std::fs::write(&log, sample_log("payments")).expect("write the sample log");
    ingest::ingest_file(&dir, &log, "payments", Some(500), &Config::default()).expect("ingest");

    let day = std::fs::read_dir(&dir)
        .expect("read the data directory")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("logs-") && n.ends_with(".db"))
        })
        .expect("one day file");
    let conn = rusqlite::Connection::open(&day).expect("open the day file");
    let blocks: Vec<(i64, i64)> = conn
        .prepare("SELECT id, n_events FROM blocks ORDER BY id")
        .expect("prepare")
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .expect("query")
        .map(|r| r.expect("row"))
        .collect();
    assert!(
        blocks.len() >= 4,
        "need several blocks, got {}",
        blocks.len()
    );
    let (id, events) = blocks[blocks.len() / 2];
    // One byte, well inside the compressed columns. A block carries a checksum
    // in its trailer, so a single changed byte is caught wherever it lands.
    let mut payload: Vec<u8> = conn
        .query_row("SELECT payload FROM blocks WHERE id = ?1", [id], |r| {
            r.get(0)
        })
        .expect("read the payload");
    let at = payload.len() * 3 / 4;
    payload[at] ^= 0xff;
    conn.execute(
        "UPDATE blocks SET payload = ?1 WHERE id = ?2",
        rusqlite::params![payload, id],
    )
    .expect("write the damaged payload back");
    drop(conn);
    (tmp, dir, id, events)
}

/// Rows from earlier blocks already went out, so the refusal has to be said in the
/// stream. See `docs/QUERY-API.md` for the `_error` case.
#[tokio::test]
async fn a_damaged_block_ends_the_stream_in_an_error() {
    let (_tmp, dir, id, _) = damaged_store();
    let state = state_for(&dir, |_| {});
    let (resp, _) = roundtrip(state, &get(&format!("since={ALL}&limit=1000000"))).await;

    // The head went out with the first row, so the failure cannot be a status.
    assert_eq!(resp.status, 200);
    let body = resp.text();
    let last = body.lines().last().expect("a body");
    assert!(
        last.contains("_error") && last.contains(&format!("block {id}")),
        "the answer must end by saying it is not the whole answer:\n{last}"
    );
}

#[tokio::test]
async fn skip_corrupt_answers_and_marks_the_answer_partial() {
    let (_tmp, dir, id, events) = damaged_store();
    let state = state_for(&dir, |_| {});
    let (resp, stats) = roundtrip(
        state,
        &get(&format!("since={ALL}&limit=1000000&skip_corrupt=1")),
    )
    .await;
    assert_eq!(resp.status, 200, "{}", resp.text());
    let body = resp.text();
    assert!(
        !body.contains("_error"),
        "the answer was asked to survive this:\n{body}"
    );

    let partial: serde_json::Value = body
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find_map(|v| v.get("_partial").cloned())
        .expect("a partial answer must carry a _partial line");
    assert_eq!(partial["blocks_skipped"], 1);
    assert!(
        partial["reason"]
            .as_str()
            .is_some_and(|r| r.contains(&format!("block {id}"))),
        "the reason must name the block: {partial}"
    );

    // The scan's own account of it agrees with the line, and the rows really
    // are the block's rows and nobody else's.
    let st = stats.first().expect("one query ran");
    assert_eq!(st.blocks_skipped_corrupt, 1);
    let rows = body.lines().filter(|l| !l.contains("_partial")).count();
    assert_eq!(rows as u64 + events as u64, 12_000);
}

#[tokio::test]
async fn a_whole_answer_carries_no_partial_line() {
    let f = fixture();
    let state = state_for(&f.dir, |_| {});
    let (resp, _) = roundtrip(state, &get(&format!("since={ALL}&limit=20&skip_corrupt=1"))).await;
    assert_eq!(resp.status, 200, "{}", resp.text());
    assert!(
        !resp.text().contains("_partial"),
        "an undamaged store must answer exactly as it always did:\n{}",
        resp.text()
    );
}

/// Read as `false` instead of refused, this would look like a server that ignored the
/// request and failed on the first bad block anyway.
#[tokio::test]
async fn a_skip_corrupt_that_is_not_a_boolean_is_refused() {
    let f = fixture();
    let state = state_for(&f.dir, |_| {});
    let (resp, _) = roundtrip(state, &get(&format!("since={ALL}&skip_corrupt=maybe"))).await;
    assert_eq!(resp.status, 400, "{}", resp.text());
    assert!(
        resp.text().contains("skip_corrupt") && resp.text().contains("maybe"),
        "the refusal must name the parameter and the value: {}",
        resp.text()
    );
}
