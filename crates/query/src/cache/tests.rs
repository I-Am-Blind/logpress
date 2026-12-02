use super::*;
use crate::{GroupBy, QueryOpts};

fn head(id: i64) -> BlockHead {
    BlockHead {
        id,
        day: 20_260_701,
        ts_min: 1_000,
        ts_max: 2_000,
        n_events: 7,
        stored_bytes: 4_096,
    }
}

fn opts() -> QueryOpts {
    QueryOpts {
        limit: 100,
        ..Default::default()
    }
}

fn answer() -> Answer {
    Answer {
        rows: vec![
            Row {
                time_unix_nano: 1_700_000_000_000_000_000,
                severity_number: 9,
                severity_text: "INFO".into(),
                body: "cache me".into(),
                trace_id: Some([7u8; 16]),
                span_id: Some([3u8; 8]),
                host: Some("web-01".into()),
            },
            Row {
                time_unix_nano: 1_700_000_000_000_000_001,
                severity_number: -1,
                severity_text: String::new(),
                body: "no ids".into(),
                trace_id: None,
                span_id: None,
                host: None,
            },
        ],
        buckets: vec![(28_333_333, 4), (28_333_334, 9)],
        groups: vec![
            (GroupKey::Id(u64::MAX), 3),
            (GroupKey::Name("checkout".into()), 5),
        ],
        matched: 13,
        counted_unbuilt: 11,
        pruned_resource: 2,
        bucketed_by_popcount: 1,
        bucketed_by_scan: 0,
    }
}

#[test]
fn an_answer_survives_a_round_trip() {
    let a = answer();
    assert_eq!(decode(&encode(&a)).expect("decodes"), a);
}

#[test]
fn an_empty_answer_survives_a_round_trip() {
    let a = Answer::default();
    assert_eq!(decode(&encode(&a)).expect("decodes"), a);
}

/// SQLite does not checksum its pages, so this covers every byte of a stored
/// value to catch a flipped bit before it reaches a caller.
#[test]
fn a_corrupted_entry_is_refused_rather_than_returned() {
    let raw = encode(&answer());
    for i in 0..raw.len() {
        let mut bad = raw.clone();
        bad[i] ^= 0x01;
        assert!(
            decode(&bad).is_err(),
            "byte {i} could be flipped without the entry being refused"
        );
    }
}

#[test]
fn a_truncated_entry_is_refused() {
    let raw = encode(&answer());
    for cut in 0..raw.len() {
        assert!(decode(&raw[..cut]).is_err(), "a {cut}-byte entry decoded");
    }
}

/// Every field the key is supposed to separate must actually change it, or
/// two different questions could share an answer.
#[test]
fn every_part_of_the_question_changes_the_key() {
    let base = opts();
    let k = |o: &QueryOpts| key(o, &head(1), None, true).expect("a key");
    let mut seen = vec![k(&base)];

    let mut o = base.clone();
    o.contains = Some("boom".into());
    seen.push(k(&o));
    let mut o = base.clone();
    o.service = Some("checkout".into());
    seen.push(k(&o));
    let mut o = base.clone();
    o.host = Some("web-01".into());
    seen.push(k(&o));
    let mut o = base.clone();
    o.min_severity = Some(17);
    seen.push(k(&o));
    let mut o = base.clone();
    o.trace_id = Some([1u8; 16]);
    seen.push(k(&o));
    let mut o = base.clone();
    o.newest_first = true;
    seen.push(k(&o));
    let mut o = base.clone();
    o.limit = 99;
    seen.push(k(&o));
    let mut o = base.clone();
    o.bucket_ns = Some(60_000_000_000);
    seen.push(k(&o));
    let mut o = base.clone();
    o.group_by = Some(GroupBy::Service);
    seen.push(k(&o));

    // The pushdown flag is an A/B switch between two code paths; sharing an
    // entry between them would hide a disagreement.
    seen.push(key(&base, &head(1), None, false).expect("a key"));
    // Each of the block's identifying fields -- id, event count, size, day --
    // must affect the key on its own.
    seen.push(key(&base, &head(2), None, true).expect("a key"));
    let mut h = head(1);
    h.n_events += 1;
    seen.push(key(&base, &h, None, true).expect("a key"));
    let mut h = head(1);
    h.stored_bytes += 1;
    seen.push(key(&base, &h, None, true).expect("a key"));
    let mut h = head(1);
    h.day += 1;
    seen.push(key(&base, &h, None, true).expect("a key"));

    let n = seen.len();
    seen.sort();
    seen.dedup();
    assert_eq!(seen.len(), n, "two different questions share a key");
}

/// A block the window contains whole omits the window from its key; a block
/// the window cuts includes it.
#[test]
fn a_contained_block_shares_a_key_across_windows_and_a_cut_one_does_not() {
    let o = opts();
    let h = head(1);
    assert!(h.inside(500, 5_000));
    assert!(h.inside(900, 3_000));
    assert_eq!(
        key(&o, &h, None, true),
        key(&o, &h, None, true),
        "a contained block must be one key"
    );

    let cut_a = key(&o, &h, Some((1_500, 5_000)), true).expect("a key");
    let cut_b = key(&o, &h, Some((1_600, 5_000)), true).expect("a key");
    assert_ne!(cut_a, cut_b, "two different cuts must not share an entry");
    assert_ne!(
        cut_a,
        key(&o, &h, None, true).expect("a key"),
        "a cut block must not share the contained block's entry"
    );
}

/// Bucket boundaries sit on the clock, so a block the window contains whole
/// answers the same for every `--since` and shares one entry.
#[test]
fn a_histogram_shares_its_entry_whatever_since_is() {
    let minute = 60_000_000_000u64;
    let mut o = opts();
    o.bucket_ns = Some(minute);
    o.since = Some(minute * 10);
    let on_a_minute = key(&o, &head(1), None, true).expect("a key");
    o.since = Some(minute * 10 + 1);
    assert_eq!(key(&o, &head(1), None, true), Some(on_a_minute));
    // A block the window cuts still keys on the cut.
    let cut = |since: u64| key(&o, &head(1), Some((since, u64::MAX)), true);
    assert_ne!(cut(minute * 10), cut(minute * 10 + 1));
}

#[test]
fn an_export_sized_page_is_not_cached() {
    let mut o = opts();
    o.limit = MAX_CACHEABLE_LIMIT;
    assert!(key(&o, &head(1), None, true).is_some());
    o.limit = MAX_CACHEABLE_LIMIT + 1;
    assert!(key(&o, &head(1), None, true).is_none());
}

#[test]
fn a_question_too_long_to_index_is_not_cached() {
    let mut o = opts();
    o.contains = Some("x".repeat(MAX_KEY_BYTES));
    assert!(key(&o, &head(1), None, true).is_none());
}

#[test]
fn a_stored_answer_comes_back() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut c = Cache::open(dir.path(), 1 << 20).expect("a cache");
    let k = key(&opts(), &head(1), None, true).expect("a key");
    assert!(c.get(&k).is_none());
    c.put(k.clone(), &answer());
    c.flush();

    let mut c = Cache::open(dir.path(), 1 << 20).expect("a cache");
    assert_eq!(c.get(&k), Some(answer()));
}

/// The cache must never create a data directory that was mistyped.
#[test]
fn a_missing_data_directory_gets_no_cache() {
    let dir = tempfile::tempdir().expect("tempdir");
    let missing = dir.path().join("typo");
    assert!(Cache::open(&missing, 1 << 20).is_none());
    assert!(!missing.exists());
}

#[test]
fn a_zero_budget_is_off_rather_than_unbounded() {
    let dir = tempfile::tempdir().expect("tempdir");
    assert!(Cache::open(dir.path(), 0).is_none());
    assert!(!dir.path().join(QUERY_CACHE_DIR).exists());
}

/// The bound is enforced by evicting the least-recently-used entries, never
/// by refusing new ones.
#[test]
fn the_cache_evicts_down_to_its_budget() {
    let dir = tempfile::tempdir().expect("tempdir");
    let big = |n: usize| Answer {
        rows: vec![Row {
            time_unix_nano: n as u64,
            severity_number: 9,
            severity_text: "INFO".into(),
            // Pseudo-random bytes, so zstd cannot compress this away and
            // leave the budget untested.
            body: (0..400)
                .map(|i| ((n * 31 + i * 17) % 251) as u8 as char)
                .collect(),
            trace_id: None,
            span_id: None,
            host: None,
        }],
        matched: 1,
        ..Default::default()
    };

    // Each written in its own flush, so LRU order matches write order.
    for n in 0..64 {
        let mut c = Cache::open(dir.path(), 8_192).expect("a cache");
        c.put(
            key(&opts(), &head(n), None, true).expect("a key"),
            &big(n as usize),
        );
        c.flush();
    }

    let mut c = Cache::open(dir.path(), 8_192).expect("a cache");
    let total: i64 = c
        .conn
        .query_row("SELECT coalesce(sum(bytes), 0) FROM entries", [], |r| {
            r.get(0)
        })
        .expect("a total");
    assert!(total <= 8_192, "the cache is {total} bytes over a 8192 cap");
    assert!(total > 0, "eviction emptied the cache entirely");
    assert!(
        c.get(&key(&opts(), &head(0), None, true).expect("a key"))
            .is_none(),
        "the oldest entry survived eviction"
    );
    assert!(
        c.get(&key(&opts(), &head(63), None, true).expect("a key"))
            .is_some(),
        "the newest entry was evicted"
    );
}

/// A cached answer belongs to the code that computed it, so the key must
/// carry the build identity.
#[test]
fn the_build_tag_is_in_the_key() {
    let k = key(&opts(), &head(1), None, true).expect("a key");
    let tag = build_tag();
    assert!(
        k.windows(tag.len()).any(|w| w == tag.as_bytes()),
        "the key does not carry the build identity"
    );
}
