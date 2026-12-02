//! What a sealed block says it holds, against what it actually holds.
//!
//! The block header counts live rows (rows not elided into a REPEAT bit),
//! because that is the number the decoder sizes columns from. `SealedBlock`
//! carries a second, repeat-inclusive set of counts. A template whose rate
//! explodes in a consecutive burst collapses to a live count of one; that gap
//! is exactly what error storm rate detection exists to catch.
//!
//! Every test here fails if the counting silently uses the live rows. The
//! first test proves the gap is real, not theoretical, before the rest lean
//! on it.

use logpress_codec::block::*;
use logpress_codec::column::GlobalDict;
use logpress_codec::drain::{DrainConfig, Miner};
use logpress_codec::event::{AttrValue, Body, Event};
use logpress_codec::keys::KeyDict;
use proptest::prelude::*;
use std::collections::BTreeMap;

/// Nanoseconds in a minute bucket, so a test can say which bucket it means.
const MINUTE: u64 = 60_000_000_000;

fn ev(ts: u64, sev: i32, body: &str) -> Event {
    Event {
        time_unix_nano: ts,
        observed_time_unix_nano: ts,
        severity_number: sev,
        severity_text: "INFO".into(),
        body: Body::Text(body.into()),
        ..Default::default()
    }
}

/// Seal one block over `events`, with one resource per service named.
fn seal(events: &[Event], services: &[&str]) -> SealedBlock {
    seal_with(events, services, Miner::default())
}

/// The same, with a miner the caller configured. `min_matches` in particular
/// changes what counts as a template, so a test about that has to set it
/// instead of inheriting whatever the default happens to be.
fn seal_with(events: &[Event], services: &[&str], miner: Miner) -> SealedBlock {
    seal_keeping_tables(events, services, miner).0
}

/// The same again, handing back the tables the block was written against.
/// Checking a count against the rows it counted means decoding the block, and
/// the block does not decode without them.
fn seal_keeping_tables(
    events: &[Event],
    services: &[&str],
    miner: Miner,
) -> (SealedBlock, Miner, KeyDict) {
    let mut miner = miner;
    let mut keys = KeyDict::new();
    let mut b = BlockBuilder::new(BlockConfig::default());
    for (i, s) in services.iter().enumerate() {
        assert_eq!(
            b.intern_resource(format!("service.name={s}").as_bytes(), s),
            i as u32
        );
    }
    assert_eq!(b.intern_scope(b"scope"), 0);
    for e in events {
        b.push(e, &mut miner, &mut keys).expect("push");
    }
    let sealed = b
        .seal(&ZDicts::default(), &GlobalDict::default())
        .expect("seal");
    (sealed, miner, keys)
}

/// Minute buckets rebuilt from the block's rows, after decoding every one.
fn minutes_from_a_full_decode(
    sealed: &SealedBlock,
    miner: &Miner,
    keys: &KeyDict,
) -> Vec<((u32, u32, i32), u64)> {
    let stacks: BTreeMap<u64, String> = sealed.stacks.iter().cloned().collect();
    let decoded = decode_block(
        &sealed.payload,
        miner,
        &stacks,
        keys,
        &ZDicts::default(),
        &GlobalDict::default(),
    )
    .expect("decode");
    let mut buckets: BTreeMap<(u32, u32, i32), u64> = BTreeMap::new();
    for e in &decoded.events {
        let key = (
            (e.time_unix_nano / MINUTE) as u32,
            e.resource,
            e.severity_number,
        );
        *buckets.entry(key).or_default() += 1;
    }
    buckets.into_iter().collect()
}

/// Live rows the header attributes to templates: the count a burst collapses
/// in.
fn header_template_rows(sealed: &SealedBlock) -> u64 {
    let h = decode_header(&sealed.payload).expect("header");
    h.template_counts.iter().map(|(_, n)| *n as u64).sum()
}

/// The gate for everything below: without a block where the header undercounts,
/// every other assertion here would pass on a build that counted live rows.
#[test]
fn a_burst_of_identical_lines_undercounts_in_the_header_and_not_in_the_counts() {
    let base = 1_700_000_000_000_000_000u64;
    let events: Vec<Event> = (0..10_000)
        .map(|i| ev(base + i * 1_000_000, 17, "disk quota exceeded"))
        .collect();
    let sealed = seal(&events, &["api"]);

    let live = header_template_rows(&sealed);
    let counted: u64 = sealed.counts.templates.iter().map(|(_, n)| n).sum();
    assert_eq!(
        live, 1,
        "ten thousand identical lines collapse to one live row"
    );
    assert_eq!(
        counted, 10_000,
        "and to ten thousand rows once repeats are attributed"
    );
    assert!(
        live < counted,
        "the header must undercount here, or this proves nothing"
    );
    assert_eq!(sealed.counts.rows(), sealed.n_events);
}

#[test]
fn every_row_is_accounted_for_exactly_once() {
    let base = 1_700_000_000_000_000_000u64;
    let mut events = Vec::new();
    for i in 0..3_000u64 {
        // Three shapes at once: a template, a burst of repeats of it, and a
        // body the miner cannot template.
        events.push(ev(
            base + i * 5_000_000,
            9,
            &format!("served request {i} in 12 ms"),
        ));
        for r in 0..4 {
            events.push(ev(
                base + i * 5_000_000 + r + 1,
                9,
                &format!("served request {i} in 12 ms"),
            ));
        }
        events.push(Event {
            body: Body::Other(vec![0x12, 0x03, b'a', b'b', b'c']),
            ..ev(base + i * 5_000_000 + 6, 13, "")
        });
    }
    let sealed = seal(&events, &["api"]);

    let templated: u64 = sealed.counts.templates.iter().map(|(_, n)| n).sum();
    assert_eq!(
        templated + sealed.counts.untemplated,
        sealed.n_events,
        "templated plus untemplated must be the block's event count, exactly"
    );
    assert_eq!(
        sealed.counts.severities.iter().map(|(_, n)| n).sum::<u64>(),
        sealed.n_events
    );
    assert_eq!(
        sealed.counts.resources.iter().map(|r| r.rows).sum::<u64>(),
        sealed.n_events
    );
    // At least the opaque bodies, one per iteration. Whether a *text* body is
    // templated is the miner's policy, not this file's business; what's
    // checked is that the rows add up either way.
    assert!(
        sealed.counts.untemplated >= 3_000,
        "one opaque body per iteration at least"
    );
}

/// A repeat carries its predecessor's severity by construction, so a burst of
/// errors must be counted as errors and not as one error.
#[test]
fn severity_counts_include_the_rows_repeats_stand_for() {
    let base = 1_700_000_000_000_000_000u64;
    let mut events = vec![ev(base, 9, "worker started")];
    for i in 0..500u64 {
        events.push(ev(base + 1_000 + i, 17, "connection refused by upstream"));
    }
    events.push(ev(base + 2_000_000, 9, "worker started"));
    let sealed = seal(&events, &["api"]);

    let counts: Vec<(i32, u64)> = sealed.counts.severities.clone();
    assert_eq!(counts, vec![(9, 2), (17, 500)]);
    assert_eq!(sealed.counts.max_severity(), 17);
}

/// Every event names resource 0 unless it says otherwise, so a block whose
/// events span two services must not attribute them all to the first.
#[test]
fn resource_rows_follow_the_resource_each_row_names() {
    let base = 1_700_000_000_000_000_000u64;
    let mut events = Vec::new();
    for i in 0..600u64 {
        let mut e = ev(base + i * 1_000_000, 9, &format!("handled job {i}"));
        e.resource = (i % 3) as u32;
        events.push(e);
    }
    let sealed = seal(&events, &["api", "worker", "cron"]);

    assert_eq!(sealed.counts.resources.len(), 3);
    for r in &sealed.counts.resources {
        assert_eq!(r.rows, 200);
    }
    assert_eq!(
        sealed.counts.resources[1].resource,
        b"service.name=worker".to_vec(),
        "resources stay in table order, so a caller can name them"
    );
}

/// The pre-templated path elides repeats of its own, and its counts must come
/// out the same as the mined path's for the same lines.
#[test]
fn the_pretemplated_path_counts_its_repeats_too() {
    let base = 1_700_000_000_000_000_000u64;
    let mut keys = KeyDict::new();
    let mut miner = Miner::default();
    let template = miner.intern_template("api", 9, "cache miss for key <*>");

    let mut b = BlockBuilder::new(BlockConfig::default());
    b.intern_resource(b"service.name=api", "api");
    b.intern_scope(b"scope");
    for i in 0..2_000u64 {
        let e = ev(base + i * 1_000, 9, "");
        b.push_templated(
            &e,
            template,
            vec!["session".into()],
            "cache miss for key session".len(),
            &miner,
            &mut keys,
        )
        .expect("push");
    }
    let sealed = b
        .seal(&ZDicts::default(), &GlobalDict::default())
        .expect("seal");

    assert_eq!(sealed.counts.templates, vec![(template, 2_000)]);
    assert_eq!(
        header_template_rows(&sealed),
        1,
        "all but the first row is a repeat"
    );
    assert_eq!(sealed.counts.rows(), sealed.n_events);
}

/// A shape has to recur before it earns a template, so lines that arrive
/// before it does are stored raw, then rewritten as templated rows once the
/// shape earns its template. Two shapes interleaved here, so the row being
/// rewritten is never the one directly above the row that earned the
/// template.
#[test]
fn a_row_stored_raw_before_its_shape_recurred_is_templated_once_it_does() {
    let base = 1_700_000_000_000_000_000u64;
    let mut events = Vec::new();
    for i in 0..4u64 {
        events.push(ev(base + i * 4, 9, &format!("cache miss for key alpha{i}")));
        events.push(ev(
            base + i * 4 + 1,
            9,
            &format!("queue depth is now {i} items"),
        ));
    }
    // This test is about recurrence before templating, so it sets
    // `min_matches` explicitly instead of relying on the default.
    let cfg = DrainConfig {
        min_matches: 2,
        ..DrainConfig::default()
    };
    let sealed = seal_with(&events, &["api"], Miner::new(cfg));

    assert_eq!(
        sealed.counts.untemplated, 0,
        "both shapes recur, so no row is left behind in the raw channel"
    );
    assert_eq!(
        sealed.counts.templates.len(),
        2,
        "two shapes, two templates: {:?}",
        sealed.counts.templates
    );
    for (_, n) in &sealed.counts.templates {
        assert_eq!(
            *n, 4,
            "every row of a shape counts, first sighting included"
        );
    }
    assert_eq!(sealed.counts.rows(), sealed.n_events);
}

/// The rule still has to bite, or the rescue above would just template
/// everything again. A shape that turns up once and never again is not a
/// template, and its line stays where `min_matches` puts it.
///
/// Pinned to `min_matches = 2` instead of the default, because this test is
/// about that setting, not about whatever the default happens to be.
#[test]
fn a_shape_that_never_recurs_stays_in_the_raw_channel() {
    let base = 1_700_000_000_000_000_000u64;
    let mut miner = Miner::new(DrainConfig {
        min_matches: 2,
        ..DrainConfig::default()
    });
    let mut keys = KeyDict::new();
    let mut b = BlockBuilder::new(BlockConfig::default());
    b.intern_resource(b"service.name=api", "api");
    b.intern_scope(b"scope");

    // One shape that recurs (as a REPEAT, so the sighting has to reach the
    // miner through the elision) and four that each happen once.
    let mut events = vec![
        ev(base, 9, "worker finished the nightly sweep cleanly"),
        ev(base + 1, 9, "worker finished the nightly sweep cleanly"),
    ];
    for (i, one_off) in [
        "operator cancelled the pending migration",
        "certificate rotation skipped this replica",
        "shard rebalance postponed until tomorrow",
        "index rebuild abandoned after signal",
    ]
    .iter()
    .enumerate()
    {
        events.push(ev(base + 2 + i as u64, 9, one_off));
    }
    for e in &events {
        b.push(e, &mut miner, &mut keys).expect("push");
    }
    let sealed = b
        .seal(&ZDicts::default(), &GlobalDict::default())
        .expect("seal");

    assert_eq!(
        sealed.counts.templates.iter().map(|(_, n)| n).sum::<u64>(),
        2,
        "only the shape that recurred is a template, and both its rows count"
    );
    assert_eq!(
        sealed.counts.untemplated, 4,
        "a shape seen once is not a template, and its line stays raw"
    );
    assert_eq!(sealed.counts.rows(), sealed.n_events);
}

/// Attributes are what usually stops a line repeating, so a stream that
/// varies only in an attribute must produce no repeats at all, and the two
/// counts must then agree.
#[test]
fn a_block_with_no_repeats_counts_the_same_as_its_header() {
    let base = 1_700_000_000_000_000_000u64;
    let events: Vec<Event> = (0..500u64)
        .map(|i| {
            let mut e = ev(
                base + i * 1_000_000,
                9,
                "handled inbound request and finished cleanly",
            );
            e.attributes = vec![("http.response.status_code".into(), AttrValue::Int(i as i64))];
            e
        })
        .collect();
    let sealed = seal(&events, &["api"]);

    assert_eq!(header_template_rows(&sealed), 500);
    assert_eq!(
        sealed.counts.templates.iter().map(|(_, n)| n).sum::<u64>(),
        500
    );
}

/// The minute buckets have to agree with the rows they claim to count, and
/// the only way to know what those rows hold is to decode them. Three
/// resources, two severities and bursts of byte-identical lines, so a bucket
/// that took its timestamp or its identity from the wrong row is wrong here,
/// not merely unproven.
#[test]
fn minute_buckets_agree_with_a_full_decode() {
    let base = 1_700_000_000_000_000_000u64;
    let mut events = Vec::new();
    for i in 0..600u64 {
        // Ten seconds apart, so the block spans a hundred minutes.
        let mut e = ev(
            base + i * 10_000_000_000,
            if i % 7 == 0 { 17 } else { 9 },
            &format!("handled job {i} in 12 ms"),
        );
        e.resource = (i % 3) as u32;
        events.push(e);
        if i % 40 != 0 {
            continue;
        }
        // And a burst of identical lines every so often, which the block
        // stores as repeats. Two seconds apart over forty seconds, so the
        // burst crosses into the next minute.
        for r in 1..=20u64 {
            let mut rep = ev(
                base + i * 10_000_000_000 + r * 2_000_000_000,
                17,
                "disk quota exceeded",
            );
            rep.resource = (i % 3) as u32;
            events.push(rep);
        }
    }
    let (sealed, miner, keys) =
        seal_keeping_tables(&events, &["api", "worker", "cron"], Miner::default());

    assert_eq!(
        sealed.minutes,
        minutes_from_a_full_decode(&sealed, &miner, &keys),
        "the buckets sealed with the block disagree with the block's own rows"
    );
    assert_eq!(
        sealed.minutes.iter().map(|(_, n)| n).sum::<u64>(),
        sealed.n_events,
        "every row belongs to exactly one minute bucket"
    );
    assert!(
        sealed.minutes.len() > 100,
        "only {} buckets: the fixture stopped spanning minutes",
        sealed.minutes.len()
    );
    let mut ascending = sealed.minutes.clone();
    ascending.sort_unstable();
    assert_eq!(
        sealed.minutes, ascending,
        "buckets must arrive in key order"
    );
}

/// A repeat carries its own timestamp and its predecessor's identity. A burst
/// that runs over a minute boundary therefore has to land in both minutes,
/// under the severity and resource of the line it repeats, not under the
/// zeroes a repeat row stores.
#[test]
fn a_burst_lands_in_every_minute_it_spans() {
    let base = 1_700_000_010_000_000_000u64;
    assert_eq!(
        base % MINUTE,
        30_000_000_000,
        "the burst has to start mid-minute or it spans only one"
    );
    let first = (base / MINUTE) as u32;

    // One line to repeat against, then a minute of it a second apart.
    let mut events = vec![ev(base - 1_000_000_000, 9, "worker started")];
    for i in 0..60u64 {
        let mut e = ev(
            base + i * 1_000_000_000,
            17,
            "connection refused by upstream",
        );
        e.resource = 1;
        events.push(e);
    }
    let (sealed, miner, keys) = seal_keeping_tables(&events, &["api", "worker"], Miner::default());

    assert_eq!(
        sealed.minutes,
        vec![
            ((first, 0, 9), 1),
            ((first, 1, 17), 30),
            ((first + 1, 1, 17), 30),
        ]
    );
    assert_eq!(
        header_template_rows(&sealed),
        1,
        "the whole burst must collapse to one live row, or this proves nothing"
    );
    assert_eq!(
        sealed.minutes,
        minutes_from_a_full_decode(&sealed, &miner, &keys)
    );
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 64, ..ProptestConfig::default() })]

    /// The same check over arbitrary rows. The fixtures above pick the shapes
    /// most likely to be got wrong; this one picks shapes nobody chose, out of
    /// a small enough alphabet that consecutive lines collide often and the
    /// block is full of repeats.
    #[test]
    fn minute_buckets_agree_with_a_full_decode_for_arbitrary_rows(
        rows in prop::collection::vec(
            (0..900u64, 0..2u32, prop::sample::select(vec![9i32, 17]), 0..3usize),
            1..80,
        )
    ) {
        let base = 1_700_000_000_000_000_000u64;
        let bodies = ["disk quota exceeded", "cache miss for key alpha", "served request"];
        let events: Vec<Event> = rows
            .iter()
            .map(|&(second, resource, sev, body)| {
                let mut e = ev(base + second * 1_000_000_000, sev, bodies[body]);
                e.resource = resource;
                e
            })
            .collect();
        let (sealed, miner, keys) =
            seal_keeping_tables(&events, &["api", "worker"], Miner::default());

        prop_assert_eq!(
            &sealed.minutes,
            &minutes_from_a_full_decode(&sealed, &miner, &keys)
        );
        prop_assert_eq!(
            sealed.minutes.iter().map(|(_, n)| n).sum::<u64>(),
            sealed.n_events
        );
    }
}

/// A length in the preamble cannot ask for an allocation the block cannot hold.
///
/// `read_preamble` reads five counts (severities, templates, groups, the
/// attribute signature, columns) out of the payload and reserves for each
/// before reading a single element. A length claiming 2^40 must not ask for a
/// terabyte; `SECURITY.md` names this class as in scope.
///
/// Two things have to be right for this to test anything. First, the forged
/// length must be a valid varint: nine `0xFF` bytes and a terminator is not,
/// since `uvarint` refuses a tenth byte above 1 at shift 63, so the read
/// fails with `BadVarint` before any count is produced and the test passes
/// against an unbounded reader. Second, the trailer must be re-stamped after
/// corrupting: the checksum is verified before the preamble is parsed, so a
/// block corrupted and left alone is refused before it reaches an
/// allocation, which would also make this pass while proving nothing.
///
/// Asserts the weakest meaningful thing: decode returns, either way. An
/// unbounded reserve doesn't fail a test, it aborts the process, so the
/// process surviving every offset is the result.
#[test]
fn a_forged_length_in_the_preamble_cannot_reserve_the_world() {
    let events: Vec<Event> = (0..64)
        .map(|i| {
            ev(
                1_700_000_000_000_000_000 + i * 1_000_000,
                9,
                &format!("req {i} done"),
            )
        })
        .collect();
    let (sealed, miner, keys) = seal_keeping_tables(&events, &["api"], Miner::default());
    let stacks: BTreeMap<u64, String> = sealed.stacks.iter().cloned().collect();

    // Eight bytes of fnv1a64, little-endian, over everything before them.
    const TRAILER: usize = 8;
    let body_len = sealed.payload.len() - TRAILER;

    // 2^40 elements: far past anything a real block holds, and well inside what
    // `uvarint` accepts, which is the part that matters.
    let mut huge = Vec::new();
    let mut v: u64 = 1 << 40;
    while v >= 0x80 {
        huge.push((v as u8 & 0x7f) | 0x80);
        v >>= 7;
    }
    huge.push(v as u8);

    let mut swept = 0;
    for at in 6..(body_len - huge.len()).min(96) {
        let mut buf = sealed.payload.clone();
        buf[at..at + huge.len()].copy_from_slice(&huge);
        let stamp = logpress_codec::hash::fnv1a64(&buf[..body_len]).to_le_bytes();
        buf[body_len..].copy_from_slice(&stamp);

        // Ok or Err are both fine. Aborting is not, and is what this catches.
        let _ = decode_block(
            &buf,
            &miner,
            &stacks,
            &keys,
            &ZDicts::default(),
            &GlobalDict::default(),
        );
        swept += 1;
    }
    assert!(
        swept > 40,
        "swept too few offsets to mean anything: {swept}"
    );
}

/// The compression ratio's numerator must not depend on which door an event
/// came in through. Same records, three routes, one figure.
///
/// `push`, `push_analysed` and `push_stored` all charge `Event::raw_byte_len`:
/// the line plus the severity text, the attributes, and 24 bytes of envelope.
/// `push_templated` has to charge the same, or a record with two attributes
/// and an `INFO` severity would be worth 60-odd bytes less through the
/// templated door than through the mined one, moving the reported ratio for
/// byte-identical input depending only on which path produced it.
///
/// The third route is why this test seals a block twice. A compaction decodes
/// a block and pushes the rows back in, so the same events cross the
/// templated door a second time; a repack charging by another formula would
/// grow `blocks.raw_bytes` every time a templated block was merged, with no
/// event having changed.
///
/// The attributes and the severity text below are not decoration: they are
/// the entire difference between the two formulas, so a version of this test
/// whose events carried neither could not tell them apart.
#[test]
fn raw_bytes_does_not_depend_on_which_push_an_event_came_through() {
    let base = 1_700_000_000_000_000_000u64;
    let attrs = vec![
        ("http.route".to_string(), AttrValue::Str("/checkout".into())),
        ("retry".to_string(), AttrValue::Int(3)),
    ];
    // The same 300 records said two ways: as the finished lines an external log
    // ships, and as the (template, arguments) an SDK ships instead of one.
    let lines: Vec<String> = (0..300u64)
        .map(|i| format!("user u{i} paid {} cents", i * 7))
        .collect();
    let vars: Vec<Vec<String>> = (0..300u64)
        .map(|i| vec![format!("u{i}"), format!("{}", i * 7)])
        .collect();

    // --- mined: the whole line arrives as the body.
    let mined_events: Vec<Event> = lines
        .iter()
        .enumerate()
        .map(|(i, line)| {
            let mut e = ev(base + i as u64 * 1_000_000, 9, line);
            e.attributes = attrs.clone();
            e
        })
        .collect();
    let mined = seal(&mined_events, &["checkout"]);

    // --- pre-templated: no body at all, which is what the SDK's ingest socket
    // really sends. The line exists only as the template and its arguments, so
    // the builder is told how long it is.
    let mut miner = Miner::default();
    let tid = miner.intern_template("checkout", 9, "user <*> paid <*> cents");
    let mut keys = KeyDict::new();
    let mut b = BlockBuilder::new(BlockConfig::default());
    b.intern_resource(b"service.name=checkout", "checkout");
    b.intern_scope(b"scope");
    for (i, v) in vars.iter().enumerate() {
        let mut e = ev(base + i as u64 * 1_000_000, 9, "");
        e.attributes = attrs.clone();
        b.push_templated(&e, tid, v.clone(), lines[i].len(), &miner, &mut keys)
            .expect("push");
    }
    let templated = b
        .seal(&ZDicts::default(), &GlobalDict::default())
        .expect("seal");

    assert_eq!(
        mined.raw_bytes, templated.raw_bytes,
        "the same records are worth different raw bytes mined and pre-templated"
    );

    // --- and again through a compaction, which decodes a block and pushes the
    // rows back in. Merging must not change what the store says it holds.
    let stacks: BTreeMap<u64, String> = templated.stacks.iter().cloned().collect();
    let decoded = decode_block(
        &templated.payload,
        &miner,
        &stacks,
        &keys,
        &ZDicts::default(),
        &GlobalDict::default(),
    )
    .expect("decode");
    let mut re = BlockBuilder::new(BlockConfig::default());
    re.intern_resource(b"service.name=checkout", "checkout");
    re.intern_scope(b"scope");
    for (e, origin) in decoded.events.iter().zip(&decoded.origins) {
        match origin.repackable() {
            Some((id, v)) => re
                .push_templated(e, id, v.to_vec(), e.body.byte_len(), &miner, &mut keys)
                .expect("repack"),
            None => re.push_stored(e, origin, &mut keys).expect("repack"),
        }
    }
    let repacked = re
        .seal(&ZDicts::default(), &GlobalDict::default())
        .expect("seal");

    assert_eq!(
        templated.raw_bytes, repacked.raw_bytes,
        "a compaction changed what the same events are worth"
    );
}
