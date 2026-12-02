//! Fixtures the tests in this directory share.
//!
//! Building a store worth asserting about needs a miner, a key dictionary
//! and a block builder that agree with each other, plus a full-scan answer
//! to compare counters against. Those helpers are written once, here;
//! nothing here asserts anything.

use super::compact::BLOCK_TABLES;
use super::write::resource_group;
use super::*;
use logpress_codec::block::{SealedBlock, ZDicts};
use logpress_codec::drain::Miner;
use logpress_codec::keys::KeyDict;
use rusqlite::{params, Connection, OpenFlags};
use std::collections::BTreeMap;
use std::path::PathBuf;

pub(super) const DAY: u64 = 86_400 * 1_000_000_000;

/// A day file as it exists on disk: name and size are all retention looks
/// at, so the contents don't matter.
pub(super) fn fake_day(dir: &std::path::Path, stamp: u32, bytes: usize) {
    std::fs::write(dir.join(format!("logs-{stamp}.db")), vec![b'x'; bytes]).unwrap();
}

pub(super) fn present(dir: &std::path::Path) -> Vec<u32> {
    let mut v: Vec<u32> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| {
            let n = e.ok()?.file_name().to_string_lossy().to_string();
            n.strip_prefix("logs-")?.strip_suffix(".db")?.parse().ok()
        })
        .collect();
    v.sort_unstable();
    v
}

/// Warnings a call emitted, so a test can read what an operator would see.
pub(super) fn capture_warnings(f: impl FnOnce()) -> String {
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Sink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Sink {
        type Writer = Sink;
        fn make_writer(&'a self) -> Sink {
            self.clone()
        }
    }

    let sink = Sink::default();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_ansi(false)
        .with_writer(sink.clone())
        .finish();
    tracing::subscriber::with_default(subscriber, f);
    let written = sink.0.lock().unwrap().clone();
    String::from_utf8_lossy(&written).to_string()
}

/// A corpus with the shapes that make the metadata interesting: two
/// services on two hosts, bursts that collapse into REPEAT runs, bodies the
/// miner cannot template, and more than one day file.
///
/// Written through `BlockBuilder`, not the ingest path, so the test owns
/// exactly what goes in and counts it itself.
pub(super) fn write_corpus(store: &mut Store, days: u64, blocks_per_day: u64) -> u64 {
    use logpress_codec::block::{BlockBuilder, BlockConfig};
    use logpress_codec::column::GlobalDict;
    use logpress_codec::event::{Body, Event};

    let mut miner = Miner::default();
    let mut keys = KeyDict::new();
    let dicts = ZDicts::default();
    let global = GlobalDict::default();
    let base = 1_700_000_000_000_000_000u64;
    let mut written = 0u64;

    for day in 0..days {
        for blk in 0..blocks_per_day {
            let mut b = BlockBuilder::new(BlockConfig::default());
            b.intern_resource("service.name=api\u{1}host.name=node-a".as_bytes(), "api");
            b.intern_resource(
                "service.name=worker\u{1}host.name=node-b".as_bytes(),
                "worker",
            );
            b.intern_scope(b"scope");
            let mut ts = base + day * DAY + blk * 3_600_000_000_000;
            for i in 0..300u64 {
                ts += 1_000_000;
                let mut e = Event {
                    time_unix_nano: ts,
                    observed_time_unix_nano: ts,
                    severity_number: if i % 50 == 0 { 17 } else { 9 },
                    body: Body::Text(format!("served request {i} for tenant alpha")),
                    resource: (i % 2) as u32,
                    ..Default::default()
                };
                b.push(&e, &mut miner, &mut keys).unwrap();
                written += 1;
                if i % 40 == 0 {
                    for _ in 0..10 {
                        ts += 1;
                        e.time_unix_nano = ts;
                        e.observed_time_unix_nano = ts;
                        b.push(&e, &mut miner, &mut keys).unwrap();
                        written += 1;
                    }
                }
                if i % 37 == 0 {
                    ts += 1;
                    let opaque = Event {
                        time_unix_nano: ts,
                        observed_time_unix_nano: ts,
                        severity_number: 13,
                        body: Body::Other(vec![0x12, 0x02, b'h', b'i']),
                        ..Default::default()
                    };
                    b.push(&opaque, &mut miner, &mut keys).unwrap();
                    written += 1;
                }
            }
            let templates = miner.templates().to_vec();
            store.save_templates(&templates, 0).unwrap();
            let sealed = b.seal(&dicts, &global).unwrap();
            store.write_block(&sealed).unwrap();
        }
    }
    written
}

/// Every derived row in a store, as sorted text, so two stores can be
/// compared for equality without caring how they were built.
pub(super) fn dump_metadata(dir: &std::path::Path) -> String {
    let meta = super::handle::open_meta_readonly(dir).unwrap();
    let mut out = String::new();
    for (table, sql) in [
        ("services", "SELECT id, name FROM services ORDER BY id"),
        ("hosts", "SELECT id, name FROM hosts ORDER BY id"),
        (
            "template_registry",
            "SELECT template_id, first_seen_ts, first_block_day, first_block_id,
                    last_seen_ts, lifetime_count FROM template_registry ORDER BY template_id",
        ),
        (
            "meta_index",
            "SELECT value FROM meta WHERE key = 'meta_index_version'",
        ),
    ] {
        out.push_str(&dump_rows(&meta, table, sql));
    }

    let mut stamps: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| {
            let n = e.ok()?.file_name().to_string_lossy().to_string();
            n.strip_prefix("logs-")?
                .strip_suffix(".db")
                .map(str::to_string)
        })
        .collect();
    stamps.sort();
    for stamp in stamps {
        let day = Connection::open_with_flags(
            dir.join(format!("logs-{stamp}.db")),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        for (table, sql) in [
            (
                "block_meta",
                "SELECT block_id, untemplated_rows, max_severity FROM block_meta
                 ORDER BY block_id",
            ),
            (
                // As hex: compares the map itself, not just its length,
                // since two different blocks can write same-size maps.
                "block_bigrams",
                "SELECT block_id, hex(map) FROM block_bigrams ORDER BY block_id",
            ),
            (
                "block_tokens",
                "SELECT block_id, hex(filter) FROM block_tokens ORDER BY block_id",
            ),
            (
                "block_severities",
                "SELECT block_id, severity, n FROM block_severities
                 ORDER BY block_id, severity",
            ),
            (
                "block_templates",
                "SELECT block_id, template_id, n FROM block_templates
                 ORDER BY block_id, template_id",
            ),
            (
                "block_resources",
                "SELECT block_id, service_id, host_id, n FROM block_resources
                 ORDER BY block_id, service_id, host_id",
            ),
        ] {
            out.push_str(&dump_rows(&day, &format!("{stamp}.{table}"), sql));
        }
    }
    out
}

pub(super) fn dump_rows(conn: &Connection, label: &str, sql: &str) -> String {
    let mut st = conn.prepare(sql).unwrap();
    let n = st.column_count();
    let mut rows = st.query([]).unwrap();
    let mut out = String::new();
    while let Some(r) = rows.next().unwrap() {
        let cells: Vec<String> = (0..n)
            .map(|i| match r.get_ref(i).unwrap() {
                rusqlite::types::ValueRef::Null => "NULL".to_string(),
                rusqlite::types::ValueRef::Integer(v) => v.to_string(),
                rusqlite::types::ValueRef::Text(v) => String::from_utf8_lossy(v).to_string(),
                other => format!("{other:?}"),
            })
            .collect();
        out.push_str(&format!("{label}|{}\n", cells.join("|")));
    }
    out
}

/// A corpus of nothing but text bodies, so its byte-pair maps are usable.
///
/// `write_corpus` mixes in `Body::Other` rows, which mark a block's map
/// incomplete and so are useless for testing what the map holds.
pub(super) fn write_text_corpus(store: &mut Store, blocks: u64) -> u64 {
    use logpress_codec::block::{BlockBuilder, BlockConfig};
    use logpress_codec::column::GlobalDict;
    use logpress_codec::event::{Body, Event};

    let mut miner = Miner::default();
    let mut keys = KeyDict::new();
    let base = 1_700_000_000_000_000_000u64;
    let mut written = 0u64;
    for blk in 0..blocks {
        let mut b = BlockBuilder::new(BlockConfig::default());
        b.intern_resource("service.name=api\u{1}host.name=node-a".as_bytes(), "api");
        b.intern_scope(b"scope");
        // A minute apart, not an hour: three hourly blocks from this base
        // would straddle midnight and land in two day files.
        let mut ts = base + blk * 60_000_000_000;
        for i in 0..300u64 {
            ts += 1_000_000;
            let e = Event {
                time_unix_nano: ts,
                observed_time_unix_nano: ts,
                severity_number: 9,
                body: Body::Text(format!(
                    "cart {i} flushed by node-{i:03}.eu-west-1 in {i}ms"
                )),
                ..Default::default()
            };
            b.push(&e, &mut miner, &mut keys).unwrap();
            written += 1;
        }
        let sealed = b.seal(&ZDicts::default(), &GlobalDict::default()).unwrap();
        store.save_templates(miner.templates(), 0).unwrap();
        store.write_block(&sealed).unwrap();
    }
    written
}

/// The UUID [`write_id_corpus`] gives row `row` of block `block`.
pub(super) fn corpus_uuid(block: u64, row: u64) -> String {
    format!("{block:08x}-7fb6-fbd9-4b0a-{row:012x}")
}

/// `blocks` mined blocks, a minute apart, of 300 rows each. Every row names a
/// UUID of its own, [`corpus_uuid`], and a hex request id; no two blocks share
/// either. Returns the rows written.
pub(super) fn write_id_corpus(store: &mut Store, blocks: u64) -> u64 {
    use logpress_codec::block::{BlockBuilder, BlockConfig};
    use logpress_codec::column::GlobalDict;
    use logpress_codec::event::{Body, Event};

    let mut miner = Miner::default();
    let mut keys = KeyDict::new();
    let base = 1_700_000_000_000_000_000u64;
    let mut written = 0u64;
    for blk in 0..blocks {
        let mut b = BlockBuilder::new(BlockConfig::default());
        b.intern_resource("service.name=api\u{1}host.name=node-a".as_bytes(), "api");
        b.intern_scope(b"scope");
        let mut ts = base + blk * 60_000_000_000;
        for i in 0..300u64 {
            ts += 1_000_000;
            let e = Event {
                time_unix_nano: ts,
                observed_time_unix_nano: ts,
                severity_number: 9,
                body: Body::Text(format!(
                    "GET /api/v1/shipments/{} 200 req=ab{blk:04x}{i:04x} in {i}ms",
                    corpus_uuid(blk, i)
                )),
                ..Default::default()
            };
            b.push(&e, &mut miner, &mut keys).unwrap();
            written += 1;
        }
        let sealed = b.seal(&ZDicts::default(), &GlobalDict::default()).unwrap();
        store.save_templates(miner.templates(), 0).unwrap();
        store.write_block(&sealed).unwrap();
    }
    written
}

/// Leaves the raw blocks and clears everything [`reindex`] rebuilds: the
/// version stamp, the template registry, the interned ids, and every
/// derived table in each day file.
pub(super) fn strip_metadata(st: &mut Store) {
    st.meta
        .execute_batch(
            "DELETE FROM meta WHERE key = 'meta_index_version';
             DELETE FROM template_registry;
             DELETE FROM services;
             DELETE FROM hosts;",
        )
        .unwrap();
    for stamp in st.day_stamps().unwrap() {
        let conn = st.day_conn_for_stamp(stamp).unwrap();
        for table in BLOCK_TABLES {
            conn.execute(&format!("DELETE FROM {table}"), []).unwrap();
        }
    }
    st.day = None;
    st.services.clear();
    st.hosts.clear();
}

/// One sealed block of ten lines starting at `ts`.
///
/// The guard tests below care about which file a block lands in and which
/// rows go with it, not about what it holds, so this is the smallest thing
/// that is a real block.
pub(super) fn small_block_at(ts: u64) -> (SealedBlock, Miner, KeyDict) {
    use logpress_codec::block::{BlockBuilder, BlockConfig};
    use logpress_codec::column::GlobalDict;
    use logpress_codec::event::{Body, Event};

    let mut miner = Miner::default();
    let mut keys = KeyDict::new();
    let mut b = BlockBuilder::new(BlockConfig::default());
    b.intern_resource("service.name=api".as_bytes(), "api");
    for i in 0..10u64 {
        let at = ts + i * 1_000_000;
        b.push(
            &Event {
                time_unix_nano: at,
                observed_time_unix_nano: at,
                severity_number: 9,
                body: Body::Text(format!("served request {i}")),
                ..Default::default()
            },
            &mut miner,
            &mut keys,
        )
        .unwrap();
    }
    let sealed = b.seal(&ZDicts::default(), &GlobalDict::default()).unwrap();
    (sealed, miner, keys)
}

/// Store one block row a second time, exactly as it stands.
///
/// This is the shape a merge that inserts without deleting leaves on disk:
/// same time range, same event count, same bytes, a second id.
pub(super) fn store_a_second_copy_of(st: &mut Store, day: u32, id: i64) {
    let conn = st.day_conn_for_stamp(day).unwrap();
    conn.execute(
        "INSERT INTO blocks (ts_min, ts_max, services, template_bloom, traceid_bloom,
                             n_events, raw_bytes, stored_bytes, payload)
         SELECT ts_min, ts_max, services, template_bloom, traceid_bloom,
                n_events, raw_bytes, stored_bytes, payload
         FROM blocks WHERE id = ?1",
        params![id],
    )
    .unwrap();
}

/// Rows the registry claims across every template.
pub(super) fn registry_total(st: &Store) -> i64 {
    st.meta
        .query_row(
            "SELECT coalesce(sum(lifetime_count),0) FROM template_registry",
            [],
            |r| r.get(0),
        )
        .unwrap()
}

/// Rows the blocks themselves claim, which the registry must agree with for
/// as long as retention has not removed a day file.
pub(super) fn block_template_total(st: &Store) -> i64 {
    st.day_stamps()
        .unwrap()
        .into_iter()
        .map(|stamp| {
            st.open_day_readonly(stamp)
                .unwrap()
                .query_row("SELECT coalesce(sum(n),0) FROM block_templates", [], |r| {
                    r.get::<_, i64>(0)
                })
                .unwrap()
        })
        .sum()
}

pub(super) fn registry(st: &Store) -> Vec<(i64, i64, i64)> {
    let mut q = st
        .meta
        .prepare(
            "SELECT template_id, first_block_day, lifetime_count
             FROM template_registry ORDER BY template_id",
        )
        .unwrap();
    let rows = q
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap();
    rows.collect::<rusqlite::Result<Vec<_>>>().unwrap()
}

use logpress_codec::block::{decode_block, BlockBuilder, BlockConfig};
use logpress_codec::column::GlobalDict;
use logpress_codec::event::{Body, Event};

/// The three services, five severities and two templates the rollup tests
/// count.
pub(super) const ROLLUP_SERVICES: [&str; 3] = ["api", "worker", "cron"];
pub(super) const ROLLUP_SEVERITIES: [i32; 5] = [5, 9, 13, 17, 21];

/// The id tables a rollup test writes and reads its blocks against.
///
/// One set for the whole test: reading a block back against a different
/// miner than the one that mined it would test the fixture, not the store.
pub(super) struct Fixture {
    pub(super) miner: Miner,
    pub(super) keys: KeyDict,
    pub(super) dicts: ZDicts,
    pub(super) global: GlobalDict,
}

impl Fixture {
    pub(super) fn new() -> Self {
        Fixture {
            miner: Miner::default(),
            keys: KeyDict::new(),
            dicts: ZDicts::default(),
            global: GlobalDict::default(),
        }
    }

    pub(super) fn tables(&self) -> BlockTables<'_> {
        BlockTables {
            templates: &self.miner,
            keys: &self.keys,
            dicts: &self.dicts,
            global: &self.global,
        }
    }
}

/// The first nanosecond the rollup corpus covers: midnight UTC, so a bucket
/// index is a whole number of minutes into the day.
pub(super) const ROLLUP_BASE: u64 = 1_700_000_000_000_000_000 - (1_700_000_000_000_000_000 % DAY);

/// Fills `store` with `blocks` blocks spread over minutes, services and
/// severities.
///
/// Every block covers a different stretch of minutes and every minute holds
/// several services and severities, so a bucket is a real group, not a whole
/// block under another name. Includes consecutive repeats: a REPEAT row is
/// stored as one bit, exactly where a count taken from the block header
/// goes wrong.
///
/// Returns the rows written.
pub(super) fn rollup_corpus(
    store: &mut Store,
    fx: &mut Fixture,
    blocks: u64,
    per_block: u64,
) -> u64 {
    let mut written = 0u64;
    for blk in 0..blocks {
        let mut b = BlockBuilder::new(BlockConfig::default());
        for service in ROLLUP_SERVICES {
            b.intern_resource(
                format!("service.name={service}\u{1}host.name=node-{service}").as_bytes(),
                service,
            );
        }
        b.intern_scope(b"scope");
        for i in 0..per_block {
            // Twenty seconds apart, so a block of 300 rows covers 100
            // minutes and no bucket holds a whole service on its own.
            let ts = ROLLUP_BASE + (blk * per_block + i) * 20_000_000_000;
            let severity = ROLLUP_SEVERITIES[(i % ROLLUP_SEVERITIES.len() as u64) as usize];
            let mut e = Event {
                time_unix_nano: ts,
                observed_time_unix_nano: ts,
                severity_number: severity,
                body: Body::Text(format!("handled request {i} for tenant alpha")),
                resource: (i % ROLLUP_SERVICES.len() as u64) as u32,
                ..Default::default()
            };
            b.push(&e, &mut fx.miner, &mut fx.keys).unwrap();
            written += 1;
            if i % 17 == 0 {
                for r in 1..=6u64 {
                    e.time_unix_nano = ts + r;
                    e.observed_time_unix_nano = ts + r;
                    b.push(&e, &mut fx.miner, &mut fx.keys).unwrap();
                    written += 1;
                }
            }
            if i % 23 == 0 {
                let opaque = Event {
                    time_unix_nano: ts + 7,
                    observed_time_unix_nano: ts + 7,
                    severity_number: 13,
                    body: Body::Other(vec![0x12, 0x02, b'h', b'i']),
                    resource: (i % ROLLUP_SERVICES.len() as u64) as u32,
                    ..Default::default()
                };
                b.push(&opaque, &mut fx.miner, &mut fx.keys).unwrap();
                written += 1;
            }
        }
        let templates = fx.miner.templates().to_vec();
        store.save_templates(&templates, 0).unwrap();
        let sealed = b.seal(&fx.dicts, &fx.global).unwrap();
        store.write_block(&sealed).unwrap();
    }
    written
}

/// Counts a window by decoding every block and looking at every row.
///
/// The independent side of the equality gate: a full decode that builds
/// each event, where the rollup is written from a decode that builds none.
/// Shares nothing with it but the stored bytes.
pub(super) fn scan_count(
    store: &Store,
    fx: &Fixture,
    since: u64,
    until: u64,
    service: Option<&str>,
    min_severity: Option<i32>,
) -> u64 {
    let stacks = store.load_stacks().unwrap();
    let mut n = 0u64;
    let scan = BlockScan {
        ts_min: 0,
        ts_max: u64::MAX,
        ..Default::default()
    };
    store
        .scan_blocks(&scan, |row| {
            let block = decode_block(
                &row.payload,
                &fx.miner,
                &stacks,
                &fx.keys,
                &fx.dicts,
                &fx.global,
            )?;
            let services: Vec<String> = block
                .resources
                .iter()
                .map(|r| resource_group(r).0)
                .collect();
            for e in &block.events {
                if e.time_unix_nano < since || e.time_unix_nano > until {
                    continue;
                }
                if min_severity.is_some_and(|m| e.severity_number < m) {
                    continue;
                }
                if service.is_some_and(|s| {
                    services.get(e.resource as usize).map(String::as_str) != Some(s)
                }) {
                    continue;
                }
                n += 1;
            }
            Ok(true)
        })
        .unwrap();
    n
}

/// Rows and errors per service in one window, by decoding every block.
///
/// The independent side of the RED gate, in the same shape as
/// [`scan_count`]: a full decode that builds each event, sharing nothing
/// with the rollup but the stored bytes.
pub(super) fn scan_red(
    store: &Store,
    fx: &Fixture,
    since: u64,
    until: u64,
    error_severity: i32,
) -> BTreeMap<String, (u64, u64)> {
    let stacks = store.load_stacks().unwrap();
    let mut out: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let scan = BlockScan {
        ts_min: 0,
        ts_max: u64::MAX,
        ..Default::default()
    };
    store
        .scan_blocks(&scan, |row| {
            let block = decode_block(
                &row.payload,
                &fx.miner,
                &stacks,
                &fx.keys,
                &fx.dicts,
                &fx.global,
            )?;
            let services: Vec<String> = block
                .resources
                .iter()
                .map(|r| resource_group(r).0)
                .collect();
            for e in &block.events {
                if e.time_unix_nano < since || e.time_unix_nano > until {
                    continue;
                }
                let Some(name) = services.get(e.resource as usize) else {
                    continue;
                };
                let counts = out.entry(name.clone()).or_default();
                counts.0 += 1;
                if e.severity_number >= error_severity {
                    counts.1 += 1;
                }
            }
            Ok(true)
        })
        .unwrap();
    out
}

/// Count many windows in one pass over the blocks.
///
/// The same claim as [`scan_count`] for a store big enough that decoding it
/// once per window is not affordable. Each window is asked for the whole of
/// every minute it touches, because that is the window a rollup answer
/// covers.
pub(super) fn scan_windows(
    store: &Store,
    fx: &Fixture,
    windows: &[(u64, u64, String, i32)],
) -> Vec<u64> {
    let stacks = store.load_stacks().unwrap();
    let mut totals = vec![0u64; windows.len()];
    let bounds: Vec<(u64, u64)> = windows
        .iter()
        .map(|(since, until, _, _)| answered_window(*since, *until))
        .collect();
    let scan = BlockScan {
        ts_min: 0,
        ts_max: u64::MAX,
        ..Default::default()
    };
    store
        .scan_blocks(&scan, |row| {
            let block = decode_block(
                &row.payload,
                &fx.miner,
                &stacks,
                &fx.keys,
                &fx.dicts,
                &fx.global,
            )?;
            let names: Vec<String> = block
                .resources
                .iter()
                .map(|r| resource_group(r).0)
                .collect();
            for e in &block.events {
                let name = names.get(e.resource as usize).map(String::as_str);
                for (i, ((lo, hi), (_, _, service, min_severity))) in
                    bounds.iter().zip(windows).enumerate()
                {
                    if e.time_unix_nano >= *lo
                        && e.time_unix_nano <= *hi
                        && e.severity_number >= *min_severity
                        && name == Some(service.as_str())
                    {
                        totals[i] += 1;
                    }
                }
            }
            Ok(true)
        })
        .unwrap();
    totals
}

/// Both rollup tables and the watermark, as sorted text, so two stores can
/// be compared byte for byte.
pub(super) fn dump_rollup(store: &Store) -> String {
    let mut out = String::new();
    out.push_str(&dump_rows(
        &store.meta,
        "rollup_1m",
        "SELECT bucket_min, service_id, severity, n FROM rollup_1m
         ORDER BY bucket_min, service_id, severity",
    ));
    out
}

/// A deterministic pseudo-random stream, so a failing case can be rerun.
pub(super) fn lcg(state: &mut u64) -> u64 {
    *state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    *state >> 11
}

/// Rows whose body was never templated, across every day file.
pub(super) fn untemplated_total(st: &Store) -> i64 {
    st.day_stamps()
        .unwrap()
        .iter()
        .map(|stamp| {
            let conn = st.open_day_readonly(*stamp).unwrap();
            conn.query_row(
                "SELECT coalesce(sum(untemplated_rows), 0) FROM block_meta",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
        })
        .sum()
}

/// Re-seals every block of `day` into one, the way `Writer::merge_blocks`
/// does, and hands back the merge with the ids it replaces.
///
/// Shared by tests that need the same merge, so building it by hand twice
/// can't drift into testing two different merges.
pub(super) fn merge_of_every_block(
    st: &mut Store,
    fx: &mut Fixture,
    day: u32,
) -> (SealedBlock, Vec<i64>) {
    let (ids, rows): (Vec<i64>, u64) = {
        let conn = st.open_day_readonly(day).unwrap();
        let ids: Vec<i64> = conn
            .prepare("SELECT id FROM blocks ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let rows: i64 = conn
            .query_row("SELECT coalesce(sum(n_events), 0) FROM blocks", [], |r| {
                r.get(0)
            })
            .unwrap();
        (ids, rows as u64)
    };
    let stacks = st.load_stacks().unwrap();
    let mut merged = BlockBuilder::new(BlockConfig {
        max_events: rows as usize + 1,
        ..Default::default()
    });
    for id in &ids {
        let payload: Vec<u8> = {
            let conn = st.open_day_readonly(day).unwrap();
            conn.query_row(
                "SELECT payload FROM blocks WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .unwrap()
        };
        let decoded = decode_block(
            &payload, &fx.miner, &stacks, &fx.keys, &fx.dicts, &fx.global,
        )
        .unwrap();
        for (e, service) in decoded.events.iter().zip(
            decoded
                .events
                .iter()
                .map(|e| resource_group(&decoded.resources[e.resource as usize]).0),
        ) {
            let mut e = e.clone();
            e.resource =
                merged.intern_resource(&decoded.resources[e.resource as usize].clone(), &service);
            merged.push(&e, &mut fx.miner, &mut fx.keys).unwrap();
        }
    }
    let sealed = merged.seal(&fx.dicts, &fx.global).unwrap();
    assert_eq!(
        sealed.n_events, rows,
        "a merge must not change the row count"
    );
    (sealed, ids)
}

/// Rows and errors per service for many windows, in one pass over the
/// blocks.
///
/// The same claim as [`scan_red`] for a store big enough that decoding it
/// once per window is not affordable.
pub(super) fn scan_red_windows(
    store: &Store,
    fx: &Fixture,
    windows: &[(u64, u64, i32)],
) -> Vec<BTreeMap<String, (u64, u64)>> {
    let stacks = store.load_stacks().unwrap();
    let mut out = vec![BTreeMap::<String, (u64, u64)>::new(); windows.len()];
    // Each window is asked for the whole of every minute it touches,
    // because that is the window a rollup answer covers.
    let bounds: Vec<(u64, u64)> = windows
        .iter()
        .map(|(since, until, _)| answered_window(*since, *until))
        .collect();
    let scan = BlockScan {
        ts_min: 0,
        ts_max: u64::MAX,
        ..Default::default()
    };
    store
        .scan_blocks(&scan, |row| {
            let block = decode_block(
                &row.payload,
                &fx.miner,
                &stacks,
                &fx.keys,
                &fx.dicts,
                &fx.global,
            )?;
            let names: Vec<String> = block
                .resources
                .iter()
                .map(|r| resource_group(r).0)
                .collect();
            for e in &block.events {
                let Some(name) = names.get(e.resource as usize) else {
                    continue;
                };
                for (i, ((lo, hi), (_, _, error_severity))) in
                    bounds.iter().zip(windows).enumerate()
                {
                    if e.time_unix_nano < *lo || e.time_unix_nano > *hi {
                        continue;
                    }
                    let counts = out[i].entry(name.clone()).or_default();
                    counts.0 += 1;
                    if e.severity_number >= *error_severity {
                        counts.1 += 1;
                    }
                }
            }
            Ok(true)
        })
        .unwrap();
    out
}

/// The data directory a rollup gate is measured on.
pub(super) fn supplied_rollup_store() -> Option<PathBuf> {
    std::env::var_os("LOGPRESS_ROLLUP_STORE").map(PathBuf::from)
}
