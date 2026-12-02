//! Two runs of the same corpus must store the same rows.
//!
//! `crates/codec/tests/determinism.rs` pins the encoder; this pins the id
//! tables around it: the order ids are handed out in, and the block that
//! cites them. A template renumbered by the agent instead of the codec (a
//! per-process seed reaching the miner, a resource blob carrying the pid)
//! is invisible to a codec test, which never sees a second process.
//!
//! Compared table by table, not file by file: a store opened by the agent
//! mints a random `instance_id` into `meta.db`, and page-level SQLite state
//! (freelist, WAL frames, `sqlite_sequence`) is not a byte-for-byte contract
//! either way. What has to agree is the content, and this names which row
//! and which column moved.
//!
//! Two commands, since neither alone reaches everything: an `ingest-file`
//! run goes through `MinedIngest`, and zstd dictionary training lives on
//! `Writer`, so only an OTLP-driven agent run covers the id table the
//! second test is about.

mod common;

use rusqlite::types::Value;
use std::path::{Path, PathBuf};

/// Records the corpus holds. Ten blocks at `--max-events 500`.
const RECORDS: usize = 5_000;

const MAX_EVENTS: usize = 500;

const SERVICE: &str = "determinism";

/// Distinct request ids, each shared by five consecutive records.
///
/// Sixty-four ids over a thousand requests puts every one in several
/// blocks, which is what a global-dictionary entry needs: a string is
/// promoted only when seen again in a later block. Each id is twenty
/// characters, over the twelve-character floor in `[ingest] promote_min_len`.
const REQ_IDS: usize = 64;

fn req_id(n: usize) -> String {
    format!(
        "req-{:016x}",
        (n as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)
    )
}

/// A corpus shaped for what this test has to reach: indented continuation
/// lines so record folding runs, a run of byte-identical records so REPEAT
/// runs, and request ids that recur across blocks so the global dictionary
/// isn't empty when compared. Written here, not vendored, since
/// `bench/data/` is gitignored.
fn write_corpus(path: &Path) -> usize {
    let mut out = String::with_capacity(1 << 20);
    let mut rng: u64 = 0x243f_6a88_85a3_08d3;
    let mut next = move || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    for i in 0..RECORDS {
        let req = req_id((i / 5) % REQ_IDS);
        let r = next();
        let sec = (i / 100) % 60;
        let ms = i % 1000;
        let at = format!("2024-03-01T04:{:02}:{sec:02}.{ms:03}Z", (i / 6000) % 60);
        match i % 25 {
            // Five byte-identical records in a row. No timestamp and no
            // variable, so the second through fifth are one REPEAT bit each.
            20..=24 => out.push_str("2024-03-01T04:00:00.000Z INFO gateway heartbeat ok\n"),
            // A record that continues onto indented lines, so the folding in
            // `crates/ingest/src/mined.rs` has something to fold.
            7 => {
                out.push_str(&format!(
                    "{at} ERROR worker [{req}] task {} failed after {} attempts\n",
                    r % 4096,
                    r % 5
                ));
                out.push_str("\tat com.example.Worker.run(Worker.java:118)\n");
                out.push_str("\tat com.example.Pool$Task.call(Pool.java:64)\n");
                out.push_str("\tat java.base/java.lang.Thread.run(Thread.java:840)\n");
            }
            0..=2 => out.push_str(&format!(
                "{at} INFO gateway [{req}] GET /v1/orders/{} -> 200 in {}ms\n",
                r % 100_000,
                r % 900
            )),
            3..=4 => out.push_str(&format!(
                "{at} DEBUG cache [{req}] hit key=orders:{} size={} bytes\n",
                r % 100_000,
                512 + r % 4096
            )),
            _ => out.push_str(&format!(
                "{at} WARN scheduler [{req}] retry {} of {} for shard {}\n",
                r % 5,
                5,
                r % 32
            )),
        }
    }
    std::fs::write(path, &out).expect("write the corpus");
    out.lines().count()
}

fn ingest(corpus: &Path, data: &Path) {
    let out = common::logpress()
        .arg("--data")
        .arg(data)
        .arg("ingest-file")
        .arg(corpus)
        .arg("--service")
        .arg(SERVICE)
        .arg("--max-events")
        .arg(MAX_EVENTS.to_string())
        .output()
        .expect("run ingest-file");
    assert!(
        out.status.success(),
        "ingest-file failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn two_ingests_of_one_corpus_store_the_same_rows() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let corpus = tmp.path().join("corpus.log");
    let lines = write_corpus(&corpus);
    assert!(
        lines > RECORDS,
        "the corpus has {lines} lines for {RECORDS} records, so no line was ever folded"
    );

    let a = tmp.path().join("a");
    let b = tmp.path().join("b");
    ingest(&corpus, &a);
    ingest(&corpus, &b);

    let days = day_files(&a);
    assert_eq!(
        days,
        day_files(&b),
        "the two runs wrote different day files"
    );
    assert!(!days.is_empty(), "neither run wrote a day file");

    let mut events = 0u64;
    let mut blocks = 0usize;
    let mut repeats = 0u64;
    for day in &days {
        let (ra, rb) = (
            query(&a.join(day), BLOCKS_SQL),
            query(&b.join(day), BLOCKS_SQL),
        );
        compare(day, BLOCKS_COLUMNS, &ra, &rb);

        blocks += ra.len();
        for row in &ra {
            let Value::Blob(payload) = &row[8] else {
                panic!("{day}: a block payload is not a blob");
            };
            let h = logpress_codec::block::decode_header(payload).expect("stored block parses");
            let live: usize =
                h.template_counts.iter().map(|(_, n)| n).sum::<usize>() + h.untemplated_rows;
            repeats += (h.n_events - live) as u64;
            events += h.n_events as u64;
        }
    }

    let (ma, mb) = (a.join("meta.db"), b.join("meta.db"));
    let templates = query(&ma, TEMPLATES_SQL);
    compare(
        "templates",
        TEMPLATES_COLUMNS,
        &templates,
        &query(&mb, TEMPLATES_SQL),
    );
    compare(
        "attr_keys",
        ATTR_KEYS_COLUMNS,
        &query(&ma, ATTR_KEYS_SQL),
        &query(&mb, ATTR_KEYS_SQL),
    );
    let global = query(&ma, GLOBAL_DICT_SQL);
    compare(
        "global_dict",
        GLOBAL_DICT_COLUMNS,
        &global,
        &query(&mb, GLOBAL_DICT_SQL),
    );

    // What the comparison above is only worth running against.
    assert_eq!(
        events, RECORDS as u64,
        "the store holds {events} of {RECORDS} records"
    );
    assert!(blocks >= 2, "coverage: {blocks} block(s), want at least 2");
    assert!(repeats > 0, "coverage: no REPEAT row in any stored block");
    assert!(
        !templates.is_empty(),
        "coverage: the store minted no template"
    );
    assert!(
        !global.is_empty(),
        "coverage: the global dictionary is empty, so comparing it proves nothing"
    );
}

const BLOCKS_SQL: &str = "SELECT ts_min, ts_max, services, template_bloom, traceid_bloom, \
                          n_events, raw_bytes, stored_bytes, payload FROM blocks ORDER BY id";
const BLOCKS_COLUMNS: &[&str] = &[
    "ts_min",
    "ts_max",
    "services",
    "template_bloom",
    "traceid_bloom",
    "n_events",
    "raw_bytes",
    "stored_bytes",
    "payload",
];

const TEMPLATES_SQL: &str = "SELECT id, scope, text, var_types, superseded, overflow, authored, \
                             params FROM templates ORDER BY id";
const TEMPLATES_COLUMNS: &[&str] = &[
    "id",
    "scope",
    "text",
    "var_types",
    "superseded",
    "overflow",
    "authored",
    "params",
];

const ATTR_KEYS_SQL: &str = "SELECT id, name FROM attr_keys ORDER BY id";
const ATTR_KEYS_COLUMNS: &[&str] = &["id", "name"];

const GLOBAL_DICT_SQL: &str = "SELECT chunk, first_id, n, data FROM global_dict ORDER BY chunk";
const GLOBAL_DICT_COLUMNS: &[&str] = &["chunk", "first_id", "n", "data"];

/// Records in one OTLP export, and so in one sealed block:
/// `LOGPRESS_BLOCK_EVENTS` is set to exactly this, and the seal timer is
/// pushed far out of the way so that nothing else divides them.
const ZDICT_EVENTS_PER_BLOCK: usize = 3_000;

/// Exports posted, and so blocks sealed.
///
/// The first trains: every kind below clears both training floors inside
/// one block. The second cites the result: training runs at the end of a
/// seal, so the first block is compressed without the dictionaries, and
/// stopping there would agree on `zdicts` while never writing an id into a
/// payload.
const ZDICT_EXPORTS: usize = 2;

/// Distinct message shapes, and so template groups in each block.
const ZDICT_TEMPLATES: usize = 4;

/// Attribute keys carrying each value type.
///
/// Attributes are columnised per template group, so a block holds
/// `ZDICT_TEMPLATES * ZDICT_KEYS_PER_TYPE` columns of each type: twelve,
/// clearing the sample floor described on [`zdict_export`]. Body variables
/// are arranged three per type for the same reason.
const ZDICT_KEYS_PER_TYPE: usize = 3;

/// `LOGPRESS_ZDICT_TRAIN_AFTER`: sample bytes a kind must hold to be trained.
///
/// Set under the smallest kind's actual size in one block, so all six kinds
/// cross the floor in the same seal: ids are handed out within one call,
/// and a kind crossing alone can only be numbered one way.
const ZDICT_TRAIN_AFTER: usize = 32 << 10;

const ZDICT_SERVICE: &str = "zdict";

/// A fixed timestamp base, so the two runs post byte-identical exports.
///
/// Years older than the default retention window; safe only because
/// `common::Agent` turns retention off.
const ZDICT_BASE_NANOS: u64 = 1_699_920_000_000_000_000; // 2023-11-14T00:00:00Z

/// One OTLP/JSON export of the corpus that trains dictionaries.
///
/// Shaped against three floors in `Writer::train_zdicts`, each a way this
/// test could pass while proving nothing:
///
/// 1. A column under 4,096 bytes is never sampled, since a dictionary can't
///    pay for itself under that in `compress_column`. The thinnest column
///    here samples well over it.
/// 2. A kind (a `(role, value type)` pair) needs eight samples, and is
///    marked trained *before* that count is checked, so a kind that crosses
///    the byte threshold on seven samples is skipped silently and
///    permanently. Samples are columns, and attributes are columnised per
///    template group, so four message shapes times three keys puts twelve
///    columns of each value type in the first block.
/// 3. `common::Agent` sets `LOGPRESS_BLOCK_MAX_AGE_MS=200`; sealing that
///    often keeps every column under floor 1, so [`ingest_over_otlp`]
///    overrides it.
///
/// Six kinds at once, over two roles (`var`: hex and integers; `attr`:
/// strings, integers, doubles, bytes). The defect permutes the numbering
/// order, and two kinds permute only two ways, so a defective run would
/// pass half the time on luck alone; six permute 720 ways. Two roles,
/// not one, because the assertion orders by `(role, vtype)`, and a
/// numbering that only ever moved within a role would be weaker to pin.
fn zdict_export(block: usize, rng: &mut u64) -> String {
    let mut records = Vec::with_capacity(ZDICT_EVENTS_PER_BLOCK);
    for i in 0..ZDICT_EVENTS_PER_BLOCK {
        let n = block * ZDICT_EVENTS_PER_BLOCK + i;
        let r = xorshift(rng);
        let ts = (ZDICT_BASE_NANOS + n as u64 * 1_000_000).to_string();
        // Six variables every record shares: three mask to hex, three to
        // large integers, putting twelve `var` columns of each type in a
        // block.
        let tail = format!(
            "trace {:016x} span {:016x} parent {:016x} seq {} off {} len {}",
            r.wrapping_mul(2),
            r.wrapping_mul(3),
            r.wrapping_mul(4),
            r.wrapping_mul(8) % (1 << 62),
            r.wrapping_mul(9) % (1 << 62),
            r.wrapping_mul(10) % (1 << 62),
        );
        let body = match n % ZDICT_TEMPLATES {
            0 => format!(
                "gateway forwarded request {} to upstream in {} ms {tail}",
                r % 100_000,
                r % 900
            ),
            1 => format!(
                "cache lookup for key {} returned {} bytes {tail}",
                r % 100_000,
                512 + r % 4096
            ),
            2 => format!(
                "worker finished task {} after {} retries {tail}",
                r % 4096,
                r % 5
            ),
            _ => format!(
                "scheduler assigned shard {} to node {} {tail}",
                r % 32,
                r % 16
            ),
        };
        let mut attrs = Vec::with_capacity(4 * ZDICT_KEYS_PER_TYPE);
        for k in 0..ZDICT_KEYS_PER_TYPE as u64 {
            // High-entropy values: a column that compresses to nothing never
            // reaches the size floor.
            attrs.push(serde_json::json!({
                "key": format!("str{k}"),
                "value": {"stringValue":
                    format!("{:016x}-{:03x}", r.wrapping_mul(k + 1), (r >> k) % 4096)},
            }));
            attrs.push(serde_json::json!({
                "key": format!("int{k}"),
                "value": {"intValue":
                    (r.wrapping_mul(k + 7) % (1 << 62)).to_string()},
            }));
            attrs.push(serde_json::json!({
                "key": format!("f64{k}"),
                "value": {"doubleValue":
                    (r.wrapping_mul(k + 3) % (1 << 52)) as f64 / 7.0 + 0.123_456_789},
            }));
            let mut bytes = [0u8; 12];
            bytes[..8].copy_from_slice(&r.wrapping_mul(k + 11).to_le_bytes());
            bytes[8..].copy_from_slice(&((r >> 3) as u32).to_le_bytes());
            attrs.push(serde_json::json!({
                "key": format!("byt{k}"),
                "value": {"bytesValue": base64(&bytes)},
            }));
        }
        records.push(serde_json::json!({
            "timeUnixNano": ts,
            "observedTimeUnixNano": ts,
            "severityNumber": if i % 4 == 0 { 17 } else { 9 },
            "body": {"stringValue": body},
            "attributes": attrs,
        }));
    }
    serde_json::json!({"resourceLogs": [{
        "resource": {"attributes": [
            {"key": "service.name", "value": {"stringValue": ZDICT_SERVICE}}
        ]},
        "scopeLogs": [{"scope": {"name": "app"}, "logRecords": records}],
    }]})
    .to_string()
}

/// The same xorshift both tests use, as a function, not a closure, since
/// this corpus is generated one export at a time.
fn xorshift(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

/// Base64, because OTLP carries a bytes attribute as one and there is no
/// base64 crate in `dev-dependencies`. Whole three-byte groups only, which is
/// all this corpus produces, so there is no padding to get wrong.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    assert_eq!(bytes.len() % 3, 0, "this encoder does not pad");
    let mut out = String::with_capacity(bytes.len() / 3 * 4);
    for c in bytes.as_chunks::<3>().0 {
        let n = u32::from(c[0]) << 16 | u32::from(c[1]) << 8 | u32::from(c[2]);
        for shift in [18, 12, 6, 0] {
            out.push(ALPHABET[(n >> shift) as usize & 63] as char);
        }
    }
    out
}

/// Posts the corpus to an agent over OTLP and stops it, leaving the store
/// shut.
///
/// Uses the agent, not `ingest-file`: `ingest-file` goes through
/// `MinedIngest`, and `zdict_training` lives on `Writer`, so no
/// `ingest-file` test can reach this code.
fn ingest_over_otlp(dir: &Path) {
    let otlp = common::short_socket_path().with_extension("otlp");
    let _ = std::fs::remove_file(&otlp);
    let mut agent = common::Agent::start_with(dir, |c| {
        c.arg("--otlp-listen")
            .arg(format!("unix:{}", otlp.display()));
        // Experimental and off by default; this defect never reached a
        // default config.
        c.env("LOGPRESS_TRAIN_ZDICTS", "1");
        // Ten minutes: long enough that the seal timer never fires, so blocks
        // divide exactly on the export boundary. The harness default of 200ms
        // would seal several times per export and leave every column under the
        // 4,096-byte floor.
        c.env("LOGPRESS_BLOCK_MAX_AGE_MS", "600000");
        c.env("LOGPRESS_BLOCK_EVENTS", ZDICT_EVENTS_PER_BLOCK.to_string());
        c.env("LOGPRESS_ZDICT_TRAIN_AFTER", ZDICT_TRAIN_AFTER.to_string());
    });
    let mut rng: u64 = 0x243f_6a88_85a3_08d3;
    for block in 0..ZDICT_EXPORTS {
        common::post_otlp_logs(&otlp, &zdict_export(block, &mut rng));
    }
    // The largest budget the harness leaves room for, named instead of
    // hardcoded: 120s, exactly what nextest allows the whole test, so only
    // the harness could cut this wait short.
    common::wait_for_events(
        dir,
        (ZDICT_EXPORTS * ZDICT_EVENTS_PER_BLOCK) as u64,
        common::NO_PROGRESS_MAX,
        "the dictionary corpus never reached the store",
    );
    // SIGTERM, not SIGKILL. Shutdown seals the open block and closes the
    // store, so what this run trained is on disk and readable. A killed agent
    // would be compared for the blocks it happened to have finished.
    agent.stop();
    let _ = std::fs::remove_file(&otlp);
}

/// Trained dictionary ids the stored blocks cite, sorted and deduplicated.
///
/// Read out of the payloads, not the `zdicts` table: that's where the
/// numbering has consequences, since a block citing dictionary 2 for a
/// column is undecodable against a store that numbered that kind 3.
fn cited_zdicts(dir: &Path) -> Vec<u32> {
    let mut out = Vec::new();
    for day in day_files(dir) {
        for row in query(&dir.join(&day), BLOCKS_SQL) {
            let Value::Blob(payload) = &row[8] else {
                panic!("{day}: a block payload is not a blob");
            };
            let h = logpress_codec::block::decode_header(payload).expect("stored block parses");
            out.extend(h.needs_zdicts);
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

#[test]
fn two_agent_ingests_of_one_corpus_number_the_zstd_dictionaries_the_same() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let a = tmp.path().join("a");
    let b = tmp.path().join("b");
    for dir in [&a, &b] {
        std::fs::create_dir_all(dir).expect("create the data directory");
    }
    ingest_over_otlp(&a);
    ingest_over_otlp(&b);

    let (ma, mb) = (a.join("meta.db"), b.join("meta.db"));
    let zdicts = query(&ma, ZDICTS_SQL);
    // Before the comparison: it's only worth running against more than one
    // row. A single kind that crosses alone is numbered the same way by
    // every `HashMap` iteration order there is.
    assert!(
        zdicts.len() > 1,
        "coverage: this run trained {} zstd dictionary kind(s), and one kind \
         can only be numbered one way -- so nothing below can fail. Raise \
         ZDICT_EVENTS_PER_BLOCK or ZDICT_KEYS_PER_TYPE, or lower \
         ZDICT_TRAIN_AFTER, until at least two kinds cross in the same seal",
        zdicts.len()
    );
    // Ordered by (role, vtype) and comparing the id: ordering by id would
    // sort a permuted numbering back into agreement and report nothing.
    compare("zdicts", ZDICTS_COLUMNS, &zdicts, &query(&mb, ZDICTS_SQL));

    // And what the ids reached: a dictionary id is written per column into
    // the payload, so two runs that numbered kinds differently store
    // different bytes for the same events.
    let cited = cited_zdicts(&a);
    assert!(
        !cited.is_empty(),
        "coverage: no stored block cites a trained dictionary, so the ids \
         compared above never reached a payload"
    );
    assert_eq!(
        cited,
        cited_zdicts(&b),
        "the two runs' blocks cite different dictionary ids"
    );

    let days = day_files(&a);
    assert_eq!(
        days,
        day_files(&b),
        "the two runs wrote different day files"
    );
    assert!(!days.is_empty(), "neither run wrote a day file");
    for day in &days {
        compare(
            day,
            BLOCKS_COLUMNS,
            &query(&a.join(day), BLOCKS_SQL),
            &query(&b.join(day), BLOCKS_SQL),
        );
    }
}

const ZDICTS_SQL: &str = "SELECT role, vtype, id, data FROM zdicts ORDER BY role, vtype";
const ZDICTS_COLUMNS: &[&str] = &["role", "vtype", "id", "data"];

/// Day file names in both stores, sorted.
fn day_files(dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("list {}: {e}", dir.display()))
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("logs-") && n.ends_with(".db"))
        .collect();
    out.sort();
    out
}

/// Every row of a query, read-only and untyped.
fn query(db: &PathBuf, sql: &str) -> Vec<Vec<Value>> {
    let conn = rusqlite::Connection::open_with_flags(
        db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
    )
    .unwrap_or_else(|e| panic!("open {} read-only: {e}", db.display()));
    let mut st = conn
        .prepare(sql)
        .unwrap_or_else(|e| panic!("{}: {sql}: {e}", db.display()));
    let n = st.column_count();
    let rows = st
        .query_map([], |r| (0..n).map(|i| r.get::<_, Value>(i)).collect())
        .unwrap_or_else(|e| panic!("{}: {sql}: {e}", db.display()));
    rows.map(|r| r.expect("read row")).collect()
}

/// Compare two result sets and say precisely where they parted. A blob printed
/// whole says nothing, so a differing blob reports its first differing byte.
fn compare(what: &str, columns: &[&str], a: &[Vec<Value>], b: &[Vec<Value>]) {
    assert_eq!(
        a.len(),
        b.len(),
        "{what}: {} rows against {}",
        a.len(),
        b.len()
    );
    for (i, (ra, rb)) in a.iter().zip(b).enumerate() {
        for (c, (va, vb)) in ra.iter().zip(rb).enumerate() {
            if va == vb {
                continue;
            }
            panic!("{what}: row {i}, {}: {}", columns[c], difference(va, vb));
        }
    }
}

fn difference(a: &Value, b: &Value) -> String {
    match (a, b) {
        (Value::Blob(x), Value::Blob(y)) => match x.iter().zip(y).position(|(p, q)| p != q) {
            Some(at) => format!(
                "blobs differ at byte {at}: {:#04x} against {:#04x} (lengths {} and {})",
                x[at],
                y[at],
                x.len(),
                y.len()
            ),
            None => format!(
                "one blob is a prefix of the other (lengths {} and {})",
                x.len(),
                y.len()
            ),
        },
        _ => format!("{a:?} against {b:?}"),
    }
}
