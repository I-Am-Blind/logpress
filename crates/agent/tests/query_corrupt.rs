//! Tests `--skip-corrupt`. Without it, a query over a damaged block fails;
//! with it, the query answers around the damage and says so, on stderr and
//! in `--json` output. A healthy store answers identically either way.
//!
//! Damage is a flipped byte in a stored block's payload. Which of the three
//! places the scan notices it (header walk, `--contains` probe, decode) is
//! not asserted: that's a codec detail, not a test concern.

mod common;

use std::path::{Path, PathBuf};
use std::process::Output;

/// Enough lines to fill several small blocks, all with one day stamp so the
/// whole store is one day file.
fn write_log(dir: &Path) -> (PathBuf, usize) {
    const LINES: usize = 2_000;
    let path = dir.join("q.log");
    let mut lines = Vec::with_capacity(LINES);
    for i in 0..LINES {
        let sev = match i % 10 {
            0 => "ERROR",
            1 | 2 => "WARN",
            _ => "INFO",
        };
        lines.push(format!(
            "2023-11-14T22:13:{:02}.{:03}Z {sev} svc.worker [req-{:08x}] handled task {} in \
             {}ms",
            (i / 100) % 60,
            i % 1000,
            i / 4,
            i,
            i % 97,
        ));
    }
    std::fs::write(&path, format!("{}\n", lines.join("\n"))).unwrap();
    (path, LINES)
}

fn run_in(cwd: &Path, args: &[&str]) -> Output {
    let mut c = common::logpress();
    c.current_dir(cwd);
    c.args(args);
    c.output().expect("running logpress")
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// A store of `LINES` events cut into small blocks, in a directory whose
/// `logpress.toml` the queries below will pick up as well.
fn store(root: &Path) -> (PathBuf, usize) {
    let (log, lines) = write_log(root);
    // Small blocks, so there are several to lose one of. In the config file
    // so both ingest and query read the same store settings.
    std::fs::write(
        root.join("logpress.toml"),
        "[storage]\nblock_events = 200\n",
    )
    .unwrap();
    let data = root.join("data");
    let out = run_in(
        root,
        &[
            "--data",
            data.to_str().unwrap(),
            "ingest-file",
            log.to_str().unwrap(),
        ],
    );
    assert!(out.status.success(), "ingest failed: {}", stderr(&out));
    (data, lines)
}

fn day_file(data: &Path) -> PathBuf {
    let mut days: Vec<PathBuf> = std::fs::read_dir(data)
        .expect("read the data directory")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("logs-") && n.ends_with(".db"))
        })
        .collect();
    days.sort();
    assert_eq!(
        days.len(),
        1,
        "the fixture is meant to be one day: {days:?}"
    );
    days.pop().expect("one day file")
}

/// Flips a byte inside one stored block's payload. Returns which block it
/// was and how many events it held.
///
/// Picks a middle block, so the answer has data on both sides of the hole,
/// and a byte three-quarters through the payload, well inside the
/// compressed columns, not the checksummed trailer.
fn corrupt_a_middle_block(data: &Path) -> (i64, i64) {
    let conn = rusqlite::Connection::open(day_file(data)).expect("open the day file");
    let blocks: Vec<(i64, i64)> = conn
        .prepare("SELECT id, n_events FROM blocks ORDER BY id")
        .expect("prepare")
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .expect("query")
        .map(|r| r.expect("row"))
        .collect();
    assert!(
        blocks.len() >= 4,
        "the fixture needs several blocks to lose one of, got {}",
        blocks.len()
    );
    let (id, events) = blocks[blocks.len() / 2];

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
    (id, events)
}

/// Every row in the store, oldest first, with no filter.
fn query(cwd: &Path, data: &Path, extra: &[&str]) -> Output {
    let mut args = vec![
        "--data",
        data.to_str().unwrap(),
        "query",
        "--since",
        "2023-11-14T00:00:00Z",
        "--limit",
        "1000000",
    ];
    args.extend_from_slice(extra);
    run_in(cwd, &args)
}

#[test]
fn a_query_fails_on_a_corrupt_block_rather_than_answering_short() {
    let tmp = tempfile::tempdir().unwrap();
    let (data, _) = store(tmp.path());
    let (id, _) = corrupt_a_middle_block(&data);

    let out = query(tmp.path(), &data, &[]);
    assert!(
        !out.status.success(),
        "a query over a damaged block must fail; it printed:\n{}",
        stdout(&out)
    );
    let e = stderr(&out);
    assert!(
        e.contains(&format!("block {id}")),
        "the failure must name the block that caused it:\n{e}"
    );
}

/// Checks that the answer is missing exactly the damaged block's rows, and
/// that both stderr and the `--json` output say so.
#[test]
fn skip_corrupt_answers_around_the_damage_and_says_so_twice() {
    let tmp = tempfile::tempdir().unwrap();
    let (data, lines) = store(tmp.path());
    let (id, events) = corrupt_a_middle_block(&data);

    let out = query(tmp.path(), &data, &["--skip-corrupt"]);
    assert!(
        out.status.success(),
        "--skip-corrupt must answer: {}",
        stderr(&out)
    );

    // Exactly the damaged block's rows are gone, and nothing else; a skip
    // that took a neighbor with it would still look like it worked.
    let rows = stdout(&out).lines().filter(|l| !l.is_empty()).count();
    assert_eq!(
        rows,
        lines - events as usize,
        "the answer should be every row but the {events} in block {id}"
    );

    // Said in words, on stderr, whether or not anyone asked for statistics.
    let e = stderr(&out);
    assert!(
        e.contains("could not be read") && e.contains('1'),
        "the operator must be told the answer is short:\n{e}"
    );

    // And said in the data, for a consumer that never sees stderr.
    let out = query(tmp.path(), &data, &["--skip-corrupt", "--json"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let partial = stdout(&out)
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
}

/// A day file that isn't a database at all is still fatal: skipping past it
/// would be skipping past the whole store.
#[test]
fn skip_corrupt_is_not_permission_to_answer_anything() {
    let tmp = tempfile::tempdir().unwrap();
    let (data, _) = store(tmp.path());
    std::fs::write(day_file(&data), b"this is not a SQLite database at all\n").unwrap();

    let out = query(tmp.path(), &data, &["--skip-corrupt"]);
    assert!(
        !out.status.success(),
        "a broken day file must still fail, even with --skip-corrupt; it printed:\n{}",
        stdout(&out)
    );
}

#[test]
fn an_undamaged_store_answers_identically_either_way() {
    let tmp = tempfile::tempdir().unwrap();
    let (data, lines) = store(tmp.path());

    let plain = query(tmp.path(), &data, &["--json"]);
    let skipping = query(tmp.path(), &data, &["--json", "--skip-corrupt"]);
    assert!(plain.status.success() && skipping.status.success());
    assert_eq!(
        stdout(&plain).lines().count(),
        lines,
        "the fixture did not come back whole"
    );
    assert_eq!(
        stdout(&plain),
        stdout(&skipping),
        "--skip-corrupt changed the answer on a store with nothing wrong with it"
    );
    assert!(
        !stdout(&skipping).contains("_partial"),
        "a whole answer must carry no _partial line"
    );
}
