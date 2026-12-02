//! Block round-trip tests.
//!
//! The contract under test is simple and absolute: whatever goes into a
//! `BlockBuilder` comes back out of `decode_block` identical. Everything the
//! codec does to earn its ratio (template mining, delta-of-delta timestamps,
//! typed columns, repeat elision, stack deduplication) is only legitimate if
//! this holds, so it is checked against hand-written edge cases, real Loghub
//! samples, and randomly generated events.

use logpress_codec::block::*;
use logpress_codec::column::{GlobalDict, GlobalSource, NoGlobal};
use logpress_codec::drain::Miner;
use logpress_codec::event::{AttrValue, Body, Event};
use logpress_codec::keys::KeyDict;
use proptest::prelude::*;
use std::collections::BTreeMap;

/// Push events through a block and assert they decode back identically.
/// Returns `(stored_bytes, raw_bytes)`.
fn roundtrip(events: &[Event], services: &[&str]) -> (usize, u64) {
    let mut miner = Miner::default();
    let mut keys = KeyDict::new();
    let mut b = BlockBuilder::new(BlockConfig::default());
    let dicts = ZDicts::default();
    let global = GlobalDict::default();

    for (i, s) in services.iter().enumerate() {
        let res = format!("resource-{i}").into_bytes();
        assert_eq!(b.intern_resource(&res, s), i as u32);
    }
    assert_eq!(b.intern_scope(b"scope"), 0);

    for e in events {
        b.push(e, &mut miner, &mut keys).expect("push");
    }
    let sealed = b.seal(&dicts, &global).expect("seal");
    assert_eq!(sealed.n_events, events.len() as u64);

    let stacks: BTreeMap<u64, String> = sealed.stacks.iter().cloned().collect();
    let decoded =
        decode_block(&sealed.payload, &miner, &stacks, &keys, &dicts, &global).expect("decode");

    assert_eq!(decoded.events.len(), events.len(), "event count changed");
    for (i, (got, want)) in decoded.events.iter().zip(events).enumerate() {
        assert_eq!(got, want, "event {i} did not round-trip");
    }
    (sealed.payload.len(), sealed.raw_bytes)
}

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

#[test]
fn single_event() {
    roundtrip(
        &[ev(
            1_700_000_000_000_000_000,
            9,
            "server started on port 8080",
        )],
        &["api"],
    );
}

#[test]
fn templated_stream_with_varying_variables() {
    let base = 1_700_000_000_000_000_000u64;
    let events: Vec<Event> = (0..500)
        .map(|i| {
            ev(
                base + i * 1_000_000,
                9,
                &format!(
                    "user u{i} logged in from 10.0.0.{} in {}ms",
                    i % 250,
                    i % 90
                ),
            )
        })
        .collect();
    let (stored, raw) = roundtrip(&events, &["api"]);
    assert!(
        stored * 4 < raw as usize,
        "templated stream barely compressed: {stored} vs {raw}"
    );
}

#[test]
fn identical_events_elide_to_repeats() {
    let base = 1_700_000_000_000_000_000u64;
    // Same body, same everything, regular cadence: the REPEAT + delta-of-delta
    // paths should make these nearly free.
    let events: Vec<Event> = (0..2000)
        .map(|i| ev(base + i * 1_000_000_000, 9, "GET /healthz 200"))
        .collect();
    let (stored, raw) = roundtrip(&events, &["api"]);
    assert!(
        stored * 100 < raw as usize,
        "health-check stream should be near-free: {stored} stored vs {raw} raw"
    );
}

#[test]
fn mixed_severities_beyond_the_severity_table() {
    let base = 1_700_000_000_000_000_000u64;
    // More than 7 distinct severities forces the escape path.
    let events: Vec<Event> = (0..40)
        .map(|i| {
            let mut e = ev(
                base + i * 1_000_000,
                (i % 21 + 1) as i32,
                &format!("event number {i} happened"),
            );
            e.severity_text = format!("SEV{}", i % 21);
            e
        })
        .collect();
    roundtrip(&events, &["api"]);
}

#[test]
fn attributes_regular_and_irregular() {
    let base = 1_700_000_000_000_000_000u64;
    let mut events = Vec::new();
    for i in 0..100u64 {
        let mut e = ev(base + i * 1_000_000, 9, "handled request for tenant alpha");
        e.attributes = vec![
            ("http.request.method".into(), AttrValue::Str("GET".into())),
            (
                "http.response.status_code".into(),
                AttrValue::Int(200 + (i % 3) as i64),
            ),
        ];
        // Every seventh event carries a different key set, exercising the
        // irregular bitstream and the exception stream.
        if i % 7 == 0 {
            e.attributes
                .push(("my.custom.flag".into(), AttrValue::Bool(i % 2 == 0)));
        }
        events.push(e);
    }
    roundtrip(&events, &["api"]);
}

#[test]
fn attribute_value_kinds_all_survive() {
    let base = 1_700_000_000_000_000_000u64;
    let mut e = ev(base, 9, "attribute kitchen sink event here");
    e.attributes = vec![
        ("a.str".into(), AttrValue::Str("x".into())),
        ("a.int".into(), AttrValue::Int(-9007199254740993)),
        ("a.double".into(), AttrValue::Double(-0.0)),
        ("a.bool".into(), AttrValue::Bool(false)),
        ("a.bytes".into(), AttrValue::Bytes(vec![0, 255, 128])),
        ("a.other".into(), AttrValue::Other(vec![10, 3, 1, 2, 3])),
    ];
    roundtrip(&[e], &["api"]);
}

#[test]
fn trace_and_span_ids_optional() {
    let base = 1_700_000_000_000_000_000u64;
    let events: Vec<Event> = (0..30u64)
        .map(|i| {
            let mut e = ev(base + i * 1_000, 9, "span linked log line here");
            if i % 2 == 0 {
                e.trace_id = Some([(i as u8); 16]);
            }
            if i % 3 == 0 {
                e.span_id = Some([(i as u8); 8]);
            }
            e
        })
        .collect();
    roundtrip(&events, &["api"]);
}

#[test]
fn stack_traces_dedupe_by_frames() {
    let base = 1_700_000_000_000_000_000u64;
    let frames = "\tat com.foo.Bar.baz(Bar.java:42)\n\tat com.foo.Qux.run(Qux.java:7)";
    let events: Vec<Event> = (0..200u64)
        .map(|i| {
            ev(
                base + i * 1_000_000,
                17,
                &format!("java.lang.IllegalStateException: request {i} failed\n{frames}"),
            )
        })
        .collect();
    let (stored, _) = roundtrip(&events, &["api"]);
    // 200 copies of the frame block would be ~13 KB on their own.
    assert!(
        stored < 4000,
        "repeated stacks were not deduplicated: {stored} bytes"
    );
}

#[test]
fn overflow_bodies_survive() {
    let base = 1_700_000_000_000_000_000u64;
    let events: Vec<Event> = (0..50u64)
        .map(|i| {
            // Single high-entropy token: no template can be mined from this.
            ev(
                base + i,
                9,
                &format!("{:x}{:x}{:x}", i * 7919, i * 104729, i * 1299709),
            )
        })
        .collect();
    roundtrip(&events, &["api"]);
}

#[test]
fn non_string_bodies_survive() {
    let base = 1_700_000_000_000_000_000u64;
    let events: Vec<Event> = (0..10u64)
        .map(|i| {
            let mut e = ev(base + i, 9, "");
            e.body = Body::Other(vec![i as u8, 0xff, 0x00, 0x7f]);
            e
        })
        .collect();
    roundtrip(&events, &["api"]);
}

#[test]
fn multiple_services_and_scopes() {
    let base = 1_700_000_000_000_000_000u64;
    let events: Vec<Event> = (0..60u64)
        .map(|i| {
            let mut e = ev(base + i * 1_000, 9, "cross service message emitted here");
            e.resource = (i % 3) as u32;
            e
        })
        .collect();
    roundtrip(&events, &["api", "worker", "cron"]);
}

#[test]
fn per_row_counters_survive_constant_and_varying() {
    let base = 1_700_000_000_000_000_000u64;

    // The shape a real block has: nothing dropped, no flags set, observed time
    // equal to the timestamp, one resource. Each of those streams is one value
    // repeated for every row, which the decoder recognises instead of reading
    // a varint a row.
    let constant: Vec<Event> = (0..300u64)
        .map(|i| ev(base + i * 1_000_000, 9, &format!("steady line {i}")))
        .collect();
    roundtrip(&constant, &["api"]);

    // The same streams when they vary. 128 is the first value a varint spends
    // two bytes on, so it is what a length check alone would get wrong, and
    // the observed time goes both before and after the timestamp.
    let varying: Vec<Event> = (0..300u64)
        .map(|i| {
            let mut e = ev(base + i * 1_000_000, 9, &format!("varying line {i}"));
            e.observed_time_unix_nano = match i % 4 {
                0 => e.time_unix_nano,
                1 => e.time_unix_nano + 128,
                2 => e.time_unix_nano - 128,
                _ => e.time_unix_nano + 1,
            };
            e.dropped_attributes_count = match i % 4 {
                0 => 0,
                1 => 128,
                2 => 1,
                _ => u32::MAX,
            };
            e.flags = if i % 5 == 0 { 128 } else { 0 };
            e.resource = (i % 3) as u32;
            e
        })
        .collect();
    roundtrip(&varying, &["api", "worker", "cron"]);
}

#[test]
fn irregular_timestamps_and_clock_skew() {
    // Backwards jumps, huge gaps, and duplicates all have to survive.
    let times = [
        1_700_000_000_000_000_000u64,
        1_700_000_000_000_000_000,
        1_700_000_000_000_000_001,
        1_699_999_999_000_000_000,
        1_800_000_000_000_000_000,
        0,
        u64::MAX / 2,
    ];
    let events: Vec<Event> = times
        .iter()
        .enumerate()
        .map(|(i, &t)| {
            let mut e = ev(t, 9, &format!("clock moved oddly step {i}"));
            e.observed_time_unix_nano = t.wrapping_add(12345);
            e
        })
        .collect();
    roundtrip(&events, &["api"]);
}

#[test]
fn awkward_bodies_survive() {
    let base = 1_700_000_000_000_000_000u64;
    let bodies = [
        "",
        " ",
        "   multiple   internal   spaces   here   ",
        "trailing space ",
        "tab\tseparated\tvalues here",
        "unicode: \u{1f600} \u{4f60}\u{597d} caf\u{e9}",
        "literal markers <*> and <#> in the body",
        "\n",
        "\nleading newline body",
        "quoted \"GET /a/b HTTP/1.1\" and 'single' mixed",
        "0.0.0.0 255.255.255.255 010.1.1.1",
        "007 leading zeros 1.50 -0.0 +5",
    ];
    let events: Vec<Event> = bodies
        .iter()
        .enumerate()
        .map(|(i, b)| ev(base + i as u64, 9, b))
        .collect();
    roundtrip(&events, &["api"]);
}

#[test]
fn loghub_samples_round_trip_and_compress() {
    for ds in ["Apache_2k", "HDFS_2k", "OpenSSH_2k", "Spark_2k"] {
        let path = format!("{}/tests/data/{ds}.log", env!("CARGO_MANIFEST_DIR"));
        let text = std::fs::read_to_string(&path).unwrap();
        let mut lines: Vec<&str> = text.split('\n').collect();
        if lines.last() == Some(&"") {
            lines.pop();
        }
        let base = 1_700_000_000_000_000_000u64;
        let events: Vec<Event> = lines
            .iter()
            .enumerate()
            .map(|(i, l)| ev(base + i as u64 * 1_000_000, 9, l))
            .collect();
        let (stored, _) = roundtrip(&events, &[ds]);
        let file_bytes = text.len();
        let ratio = file_bytes as f64 / stored as f64;
        println!("{ds}: {file_bytes} -> {stored} bytes ({ratio:.1}x)");
        assert!(ratio > 5.0, "{ds} only reached {ratio:.1}x");
    }
}

/// Round-trips a corpus too large to commit, for checking a codec change
/// against real data, not just 2,000-line samples. The committed samples are
/// short enough that a column rarely holds a long monotone run, exactly the
/// shape some encodings exist to serve.
///
///     LOGPRESS_ROUNDTRIP_FILE=bench/data/lh2_Spark/Spark/Spark_full.log \
///       cargo test -p logpress-codec --test roundtrip -- --ignored --nocapture
#[test]
#[ignore = "needs a corpus supplied through LOGPRESS_ROUNDTRIP_FILE"]
fn a_large_supplied_corpus_round_trips() {
    let Ok(path) = std::env::var("LOGPRESS_ROUNDTRIP_FILE") else {
        panic!("set LOGPRESS_ROUNDTRIP_FILE to a log file");
    };
    let limit: usize = std::env::var("LOGPRESS_ROUNDTRIP_LINES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(500_000);
    // Streamed, because these corpora run to gigabytes and the test wants a
    // prefix of one. The path is resolved against the caller's directory, but
    // a test runs in its crate's, so relative paths need care: prefer
    // absolute.
    use std::io::BufRead;
    let f = std::fs::File::open(&path)
        .unwrap_or_else(|e| panic!("cannot open {path}: {e} (cwd is the crate directory)"));
    let lines: Vec<String> = std::io::BufReader::new(f)
        .lines()
        .map_while(Result::ok)
        .filter(|l| !l.is_empty())
        .take(limit)
        .collect();
    let base = 1_700_000_000_000_000_000u64;
    let events: Vec<Event> = lines
        .iter()
        .enumerate()
        .map(|(i, l)| ev(base + i as u64 * 1_000_000, 9, l))
        .collect();
    let raw: usize = lines.iter().map(|l| l.len() + 1).sum();
    let (stored, _) = roundtrip(&events, &["corpus"]);
    println!(
        "{} lines of {path}: {raw} -> {stored} bytes ({:.2}x)",
        lines.len(),
        raw as f64 / stored as f64
    );
}

/// A sealed block reports the template ids and global-dictionary ids it cites.
///
/// Both are otherwise unrecoverable without re-parsing the payload: the
/// template ids live in the header's rank table and the dictionary references
/// are interleaved varints inside a compressed column with no manifest. Anything
/// shipping a block to another store needs them, because an id issued by one
/// dictionary means something else in another.
#[test]
fn a_sealed_block_names_the_ids_it_cites() {
    let mut miner = Miner::restore(Default::default(), Vec::new()).unwrap();
    let mut keys = KeyDict::default();
    let mut global = GlobalDict::default();

    // A long, repeated identifier is what the global dictionary is for.
    let shared = "5a2050e7-b381-4ae9-92d2-8b08e9f9f4c0";
    global.insert(shared);

    let mut b = BlockBuilder::new(BlockConfig::default());
    b.intern_resource(b"service.name=api", "api");
    b.intern_scope(b"scope");
    for i in 0..64u32 {
        let ev = ev(
            1_700_000_000_000_000_000 + i as u64 * 1_000_000,
            9,
            // Enough literal tokens to clear `min_stable_tokens`; below it a
            // cluster becomes an overflow sink and is not a template group.
            &format!("handled request {shared} for user in {i} ms on worker one"),
        );
        b.push(&ev, &mut miner, &mut keys).unwrap();
    }
    let sealed = b.seal(&ZDicts::default(), &global).unwrap();

    assert!(
        !sealed.template_ids.is_empty(),
        "a mined block cites at least one template"
    );
    for id in &sealed.template_ids {
        assert!(
            miner.text(*id).is_some(),
            "template id {id} must resolve in the miner"
        );
    }

    // Every reported reference must resolve, and the identifier that was
    // promoted must be among them, or the report is vacuously true.
    for id in &sealed.global_refs {
        assert!(
            GlobalSource::text(&global, *id).is_some(),
            "global id {id} must resolve"
        );
    }
    assert!(
        sealed
            .global_refs
            .iter()
            .any(|id| GlobalSource::text(&global, *id) == Some(shared)),
        "the promoted identifier should be cited: {:?}",
        sealed.global_refs
    );
}

/// The read-side counterpart, and the property a reader that loads side tables
/// on demand depends on: what `decode_refs` names is exactly what the block
/// needs. No entry it cites is missing, and no entry it does not cite is
/// required.
///
/// The second half is the one worth proving, not just asserting. A resolver
/// holding only the named entries decodes the block byte for byte; take any
/// one of them away and the decode must fail, which shows the list is not
/// merely a superset that happens to work.
#[test]
fn a_block_decodes_from_the_ids_decode_refs_names_and_fails_without_any_of_them() {
    let mut miner = Miner::restore(Default::default(), Vec::new()).unwrap();
    let mut keys = KeyDict::default();
    let mut global = GlobalDict::default();
    let shared = "5a2050e7-b381-4ae9-92d2-8b08e9f9f4c0";
    global.insert(shared);

    let mut b = BlockBuilder::new(BlockConfig::default());
    b.intern_resource(b"service.name=api", "api");
    b.intern_scope(b"scope");
    // Two frame blocks, so a resolver that fetched one and stopped is caught.
    let frames = [
        "\tat com.foo.Bar.baz(Bar.java:42)\n\tat com.foo.Qux.run(Qux.java:7)",
        "\tat com.foo.Other.run(Other.java:11)",
    ];
    for i in 0..64u32 {
        let body = format!(
            "handled request {shared} for user in {i} ms on worker one\n{}",
            frames[i as usize % frames.len()]
        );
        let ev = ev(1_700_000_000_000_000_000 + i as u64 * 1_000_000, 9, &body);
        b.push(&ev, &mut miner, &mut keys).unwrap();
    }
    let sealed = b.seal(&ZDicts::default(), &global).unwrap();

    let refs = decode_refs(&sealed.payload, &ZDicts::default()).expect("read the block's refs");
    assert_eq!(
        refs.stack_hashes.len(),
        frames.len(),
        "one hash per distinct frame block"
    );

    // Against the encoder's own report, which is arrived at from the other
    // side of the format entirely.
    let mut sealed_stacks: Vec<u64> = sealed.stacks.iter().map(|(h, _)| *h).collect();
    sealed_stacks.sort_unstable();
    let mut sealed_globals = sealed.global_refs.clone();
    sealed_globals.sort_unstable();
    sealed_globals.dedup();
    assert_eq!(refs.stack_hashes, sealed_stacks);
    assert_eq!(refs.global_ids, sealed_globals);
    assert!(
        !refs.global_ids.is_empty(),
        "the promoted identifier must be cited"
    );

    let sparse_stacks: BTreeMap<u64, String> = sealed.stacks.iter().cloned().collect();
    let sparse_global: BTreeMap<u32, String> = refs
        .global_ids
        .iter()
        .map(|id| (*id, GlobalSource::text(&global, *id).unwrap().to_string()))
        .collect();

    let whole = decode_block(
        &sealed.payload,
        &miner,
        &sparse_stacks,
        &keys,
        &ZDicts::default(),
        &global,
    )
    .expect("decode with the whole dictionary");
    let sparse = decode_block(
        &sealed.payload,
        &miner,
        &sparse_stacks,
        &keys,
        &ZDicts::default(),
        &sparse_global,
    )
    .expect("decode from only the cited entries");
    assert_eq!(
        sparse.events, whole.events,
        "a sparse resolver must decode identically"
    );

    for h in &refs.stack_hashes {
        let mut short = sparse_stacks.clone();
        short.remove(h);
        assert!(
            decode_block(
                &sealed.payload,
                &miner,
                &short,
                &keys,
                &ZDicts::default(),
                &global
            )
            .is_err(),
            "decoding without frame block {h} should have failed"
        );
    }
    for id in &refs.global_ids {
        let mut short = sparse_global.clone();
        short.remove(id);
        assert!(
            decode_block(
                &sealed.payload,
                &miner,
                &sparse_stacks,
                &keys,
                &ZDicts::default(),
                &short
            )
            .is_err(),
            "decoding without global entry {id} should have failed"
        );
    }
}

fn arb_attr_value() -> impl Strategy<Value = AttrValue> {
    prop_oneof![
        ".{0,20}".prop_map(AttrValue::Str),
        any::<i64>().prop_map(AttrValue::Int),
        any::<f64>()
            .prop_filter("NaN compares unequal", |f| !f.is_nan())
            .prop_map(AttrValue::Double),
        any::<bool>().prop_map(AttrValue::Bool),
        prop::collection::vec(any::<u8>(), 0..8).prop_map(AttrValue::Bytes),
        prop::collection::vec(any::<u8>(), 0..8).prop_map(AttrValue::Other),
    ]
}

fn arb_body() -> impl Strategy<Value = Body> {
    prop_oneof![
        // Template-shaped, so the miner actually has something to chew on.
        (0..1000u32, 0..255u32, 0..500u32).prop_map(|(a, b, c)| Body::Text(format!(
            "request {a} from 10.0.0.{b} completed in {c}ms"
        ))),
        // Arbitrary text, including anything the masker might trip on.
        ".{0,120}".prop_map(Body::Text),
        // Stack-shaped.
        (0..100u32).prop_map(|a| Body::Text(format!(
            "java.lang.Error: failure {a}\n\tat a.B.c(B.java:1)\n\tat d.E.f(E.java:2)"
        ))),
        prop::collection::vec(any::<u8>(), 0..16).prop_map(Body::Other),
    ]
}

fn arb_event() -> impl Strategy<Value = Event> {
    (
        0..u64::MAX / 4,
        any::<i64>(),
        1..25i32,
        "[A-Z]{0,6}",
        arb_body(),
        prop::collection::vec(("[a-z][a-z.]{0,12}", arb_attr_value()), 0..4),
        any::<u32>(),
        any::<Option<[u8; 16]>>(),
        any::<Option<[u8; 8]>>(),
        0..3u32,
    )
        .prop_map(
            |(ts, obs_delta, sev, sev_text, body, attrs, flags, trace, span, res)| Event {
                time_unix_nano: ts,
                observed_time_unix_nano: ts.wrapping_add(obs_delta as u64),
                severity_number: sev,
                severity_text: sev_text,
                body,
                attributes: attrs,
                dropped_attributes_count: flags % 7,
                flags,
                trace_id: trace,
                span_id: span,
                resource: res,
                scope: 0,
                context: None,
            },
        )
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 200, ..ProptestConfig::default() })]

    #[test]
    fn arbitrary_events_round_trip(events in prop::collection::vec(arb_event(), 1..40)) {
        roundtrip(&events, &["api", "worker", "cron"]);
    }

    /// The masker's inverse must hold for any input at all, since every
    /// template body reconstruction depends on it.
    #[test]
    fn mask_is_always_invertible(s in ".{0,200}") {
        let m = logpress_codec::mask::mask(&s);
        let raws: Vec<&str> = m.vars.iter().map(|v| v.raw.as_str()).collect();
        prop_assert_eq!(logpress_codec::mask::unmask(&m.text, raws).unwrap(), s);
    }
}

/// The SDK path: the caller already knows the template, so mining is skipped.
/// What comes back out must be indistinguishable from the mined path.
#[test]
fn pretemplated_events_render_correctly() {
    let mut miner = Miner::default();
    let mut keys = KeyDict::new();
    let mut b = BlockBuilder::new(BlockConfig::default());
    let dicts = ZDicts::default();
    let global = GlobalDict::default();
    b.intern_resource(b"res", "checkout");
    b.intern_scope(b"scope");

    // "user {userId} paid {amountCents}" in codec form.
    let tid = miner.intern_template("checkout", 9, "user <*> paid <*>");
    let base = 1_700_000_000_000_000_000u64;

    let mut expected = Vec::new();
    for i in 0..300u64 {
        let vars = vec![format!("u{i}"), format!("{}", i * 7)];
        expected.push(format!("user {} paid {}", vars[0], vars[1]));
        let ev = Event {
            time_unix_nano: base + i * 1_000_000,
            observed_time_unix_nano: base + i * 1_000_000,
            severity_number: 9,
            severity_text: "INFO".into(),
            body: Body::Text(String::new()),
            ..Default::default()
        };
        let line = expected.last().unwrap().len();
        b.push_templated(&ev, tid, vars, line, &miner, &mut keys)
            .unwrap();
    }

    let sealed = b.seal(&dicts, &global).unwrap();
    let stacks: BTreeMap<u64, String> = BTreeMap::new();
    let decoded = decode_block(&sealed.payload, &miner, &stacks, &keys, &dicts, &global).unwrap();

    assert_eq!(decoded.events.len(), expected.len());
    for (got, want) in decoded.events.iter().zip(&expected) {
        match &got.body {
            Body::Text(t) => assert_eq!(t, want, "rendered body mismatch"),
            other => panic!("expected text body, got {other:?}"),
        }
    }
    // The template is exact, so every event is one template plus two variables.
    assert!(
        sealed.payload.len() < 4000,
        "300 templated events should be tiny, got {} bytes",
        sealed.payload.len()
    );
}

#[test]
fn pretemplated_repeats_are_elided() {
    let mut miner = Miner::default();
    let mut keys = KeyDict::new();
    let mut b = BlockBuilder::new(BlockConfig::default());
    let dicts = ZDicts::default();
    let global = GlobalDict::default();
    b.intern_resource(b"res", "checkout");
    b.intern_scope(b"scope");

    let tid = miner.intern_template("checkout", 9, "health check <*>");
    let base = 1_700_000_000_000_000_000u64;
    for i in 0..2000u64 {
        let ev = Event {
            time_unix_nano: base + i * 1_000_000_000,
            observed_time_unix_nano: base + i * 1_000_000_000,
            severity_number: 9,
            severity_text: "INFO".into(),
            body: Body::Text(String::new()),
            ..Default::default()
        };
        b.push_templated(
            &ev,
            tid,
            vec!["ok".into()],
            "health check ok".len(),
            &miner,
            &mut keys,
        )
        .unwrap();
    }
    let sealed = b.seal(&dicts, &global).unwrap();
    let stacks: BTreeMap<u64, String> = BTreeMap::new();
    let decoded = decode_block(&sealed.payload, &miner, &stacks, &keys, &dicts, &global).unwrap();
    assert_eq!(decoded.events.len(), 2000);
    for e in &decoded.events {
        assert_eq!(e.body, Body::Text("health check ok".into()));
    }
    assert!(
        sealed.payload.len() < 600,
        "identical templated events must collapse, got {} bytes",
        sealed.payload.len()
    );
}

/// A template registered twice must keep its id, or SDK site maps would drift
/// across reconnects.
#[test]
fn interning_the_same_template_is_stable() {
    let mut m = Miner::default();
    let a = m.intern_template("svc", 9, "a <*> b");
    let b = m.intern_template("svc", 9, "a <*> b");
    let c = m.intern_template("svc", 17, "a <*> b");
    let d = m.intern_template("other", 9, "a <*> b");
    assert_eq!(a, b);
    assert_ne!(a, c, "severity is part of the scope");
    assert_ne!(a, d, "service is part of the scope");
    assert!(m.template(a).unwrap().authored);
    assert_eq!(m.template(a).unwrap().var_types.len(), 1);
}

/// A request's shared attributes stored once instead of on every line it emits.
#[test]
fn contexts_are_stored_once_and_round_trip() {
    let mut miner = Miner::default();
    let mut keys = KeyDict::new();
    let mut b = BlockBuilder::new(BlockConfig::default());
    let dicts = ZDicts::default();
    let global = GlobalDict::default();
    b.intern_resource(b"res", "checkout");
    b.intern_scope(b"scope");

    let tid = miner.intern_template("checkout", 9, "step <*> done");
    let trace_key = keys.id("trace.id");
    let base = 1_700_000_000_000_000_000u64;

    // 2000 requests, 8 log lines each, all sharing one trace id.
    let mut expect_ctx = Vec::new();
    for req in 0..2000u64 {
        let ctx = b.intern_context(&[(
            trace_key,
            AttrValue::Str(format!("{:032x}", req.wrapping_mul(0x9e37_79b9_7f4a_7c15))),
        )]);
        for line in 0..8u64 {
            let ts = base + (req * 8 + line) * 1_000_000;
            let ev = Event {
                time_unix_nano: ts,
                observed_time_unix_nano: ts,
                severity_number: 9,
                severity_text: String::new(),
                body: Body::Text(String::new()),
                context: Some(ctx),
                ..Default::default()
            };
            expect_ctx.push(Some(ctx));
            let vars = vec![line.to_string()];
            let n = line_bytes("step  done", &vars);
            b.push_templated(&ev, tid, vars, n, &miner, &mut keys)
                .unwrap();
        }
    }

    let sealed = b.seal(&dicts, &global).unwrap();
    let stacks: BTreeMap<u64, String> = sealed.stacks.iter().cloned().collect();
    let d = decode_block(&sealed.payload, &miner, &stacks, &keys, &dicts, &global).unwrap();

    assert_eq!(d.events.len(), 16_000);
    assert_eq!(
        d.contexts.len(),
        2000,
        "one context per request, not per line"
    );
    for (got, want) in d.events.iter().zip(&expect_ctx) {
        assert_eq!(&got.context, want);
    }
    // Every event resolves to the right trace id through its context.
    let e = &d.events[9];
    let ctx = &d.contexts[e.context.unwrap() as usize];
    assert_eq!(ctx[0].0, trace_key);
    assert_eq!(
        ctx[0].1,
        AttrValue::Str(format!("{:032x}", 1u64.wrapping_mul(0x9e37_79b9_7f4a_7c15)))
    );
}

/// Why the feature needs more than one template to show its benefit.
///
/// With a single template, arrival order and group order coincide, so the
/// repeated attribute column already run-length encodes and contexts win
/// nothing. Real services interleave templates: a request's lines land in
/// different groups, the runs disappear, and only an arrival-order context
/// column recovers them.
#[test]
fn contexts_beat_repeating_the_attribute() {
    fn build(shared_as_context: bool) -> usize {
        let mut miner = Miner::default();
        let mut keys = KeyDict::new();
        let mut b = BlockBuilder::new(BlockConfig::default());
        let dicts = ZDicts::default();
        let global = GlobalDict::default();
        b.intern_resource(b"res", "checkout");
        b.intern_scope(b"scope");
        // Several templates, interleaved, as a real handler would emit.
        let tids: Vec<u32> = (0..8)
            .map(|i| miner.intern_template("checkout", 9, &format!("step{i} <*> done")))
            .collect();
        let trace_key = keys.id("trace.id");
        let base = 1_700_000_000_000_000_000u64;

        for req in 0..2000u64 {
            let trace = format!("{:032x}", req.wrapping_mul(0x9e37_79b9_7f4a_7c15));
            let ctx = if shared_as_context {
                Some(b.intern_context(&[(trace_key, AttrValue::Str(trace.clone()))]))
            } else {
                None
            };
            for line in 0..8u64 {
                let ts = base + (req * 8 + line) * 1_000_000;
                let mut ev = Event {
                    time_unix_nano: ts,
                    observed_time_unix_nano: ts,
                    severity_number: 9,
                    severity_text: String::new(),
                    body: Body::Text(String::new()),
                    context: ctx,
                    ..Default::default()
                };
                if !shared_as_context {
                    ev.attributes = vec![("trace.id".to_string(), AttrValue::Str(trace.clone()))];
                }
                let vars = vec![line.to_string()];
                let n = line_bytes("stepN  done", &vars);
                b.push_templated(&ev, tids[line as usize], vars, n, &miner, &mut keys)
                    .unwrap();
            }
        }
        b.seal(&dicts, &global).unwrap().payload.len()
    }

    let repeated = build(false);
    let scoped = build(true);
    assert!(
        scoped * 2 < repeated,
        "context should be far cheaper than repeating: {scoped} vs {repeated}"
    );
}

/// Bytes of the line a templated row renders to, which is `push_templated`'s
/// `body_bytes`.
///
/// The events below carry no body of their own, and that is not an oversight:
/// over the SDK's ingest socket there is no rendered message at all, the
/// template and its variables are the whole record, and these tests model
/// that path. The length is the template's literal text plus its variables,
/// exactly how a registered call site computes it.
fn line_bytes(literals: &str, vars: &[String]) -> usize {
    literals.len() + vars.iter().map(|v| v.len()).sum::<usize>()
}

fn templated_event(ts: u64) -> Event {
    Event {
        time_unix_nano: ts,
        observed_time_unix_nano: ts,
        severity_number: 9,
        severity_text: "INFO".into(),
        // The pre-templated path never looks at the body; the template and
        // its variables are the whole record.
        body: Body::Text(String::new()),
        ..Default::default()
    }
}

/// Decode must hand back the template id and variables the block stored, not
/// just the rendered line.
///
/// The consumer this exists for is compaction: decode stored blocks, push the
/// events into a bigger one. Without the origin it would have to re-run the
/// miner over the rendered text to split it again, paying for mining twice,
/// with a split that need not match the original, since an SDK-authored
/// template never enters the parse tree.
///
/// Every group kind is represented here, because "no template" has to be
/// expressible: overflow, stack overflow and non-text bodies have none.
#[test]
fn decoded_events_carry_the_template_and_vars_they_were_stored_with() {
    let mut miner = Miner::default();
    let mut keys = KeyDict::new();
    let mut b = BlockBuilder::new(BlockConfig::default());
    let dicts = ZDicts::default();
    let global = GlobalDict::default();
    b.intern_resource(b"res", "checkout");
    b.intern_scope(b"scope");

    let tid = miner.intern_template("checkout", 9, "user <*> paid <*> cents");
    let base = 1_700_000_000_000_000_000u64;
    let mut ts = base;
    let tick = |ts: &mut u64| {
        *ts += 1_000_000;
        *ts
    };

    // GK_TEMPLATE, authored: id and vars are exactly what the caller supplied.
    let mut want_templated: Vec<Vec<String>> = Vec::new();
    for i in 0..100u64 {
        let vars = vec![format!("u{i}"), format!("{}", i * 7)];
        let ev = templated_event(tick(&mut ts));
        let n = line_bytes("user  paid  cents", &vars);
        b.push_templated(&ev, tid, vars.clone(), n, &miner, &mut keys)
            .unwrap();
        want_templated.push(vars);
    }
    let n_templated = want_templated.len();

    // Three consecutive identical events: two of them elide to REPEAT, and a
    // repeat reconstructs its predecessor, so it must inherit its origin.
    let repeat_vars = vec!["repeat".to_string(), "1".to_string()];
    for _ in 0..3 {
        let ev = templated_event(tick(&mut ts));
        let n = line_bytes("user  paid  cents", &repeat_vars);
        b.push_templated(&ev, tid, repeat_vars.clone(), n, &miner, &mut keys)
            .unwrap();
    }
    let n_repeat = 3;

    // GK_OVERFLOW: fewer than `min_stable_tokens` stable tokens, so no
    // template can be mined and the raw line is stored instead.
    let n_over = 10usize;
    for i in 0..n_over {
        let mut ev = templated_event(tick(&mut ts));
        ev.body = Body::Text(format!("boom {i}"));
        b.push(&ev, &mut miner, &mut keys).unwrap();
    }

    // KIND_STACK_OVERFLOW: same, with a frame block appended.
    let n_stack_over = 10usize;
    for i in 0..n_stack_over {
        let mut ev = templated_event(tick(&mut ts));
        ev.body = Body::Text(format!("boom {i}\n\tat foo(bar.rs:1)"));
        b.push(&ev, &mut miner, &mut keys).unwrap();
    }

    // GK_OTHER: a non-string body has no text to template at all.
    let n_other = 10usize;
    for i in 0..n_other {
        let mut ev = templated_event(tick(&mut ts));
        ev.body = Body::Other(vec![i as u8, 0xff, 0x00]);
        b.push(&ev, &mut miner, &mut keys).unwrap();
    }

    // KIND_STACK_TEMPLATE: a mined header plus frames. It *has* a template,
    // but the template renders the header only.
    let n_stack_tpl = 10usize;
    for i in 0..n_stack_tpl {
        let mut ev = templated_event(tick(&mut ts));
        ev.body = Body::Text(format!(
            "request failed for user {i} in region eu\n\tat foo(bar.rs:1)"
        ));
        b.push(&ev, &mut miner, &mut keys).unwrap();
    }

    let sealed = b.seal(&dicts, &global).unwrap();
    let stacks: BTreeMap<u64, String> = sealed.stacks.iter().cloned().collect();
    let d = decode_block(&sealed.payload, &miner, &stacks, &keys, &dicts, &global).unwrap();

    let total = n_templated + n_repeat + n_over + n_stack_over + n_other + n_stack_tpl;
    assert_eq!(d.events.len(), total);
    assert_eq!(
        d.origins.len(),
        d.events.len(),
        "one origin per event, always"
    );

    // The authored events: byte-for-byte what went in.
    for (i, vars) in want_templated.iter().enumerate() {
        assert_eq!(
            d.origins[i],
            BodyOrigin::Templated {
                template_id: tid,
                vars: vars.clone(),
                stacked: false,
            },
            "event {i} lost the template it was stored with"
        );
        assert_eq!(d.origins[i].repackable(), Some((tid, vars.as_slice())));
    }

    // The repeats inherit, so a re-push re-derives the same elision.
    let repeats = d.origins.iter().enumerate().skip(n_templated);
    for (i, origin) in repeats.take(n_repeat) {
        assert_eq!(
            *origin,
            BodyOrigin::Templated {
                template_id: tid,
                vars: repeat_vars.clone(),
                stacked: false,
            },
            "repeat {i} did not inherit its predecessor's origin"
        );
    }

    // Overflow, stack overflow and other bodies: no template, and the type
    // says so instead of pretending to one.
    let untemplated_from = n_templated + n_repeat;
    let untemplated_to = untemplated_from + n_over + n_stack_over + n_other;
    let untemplated = d.origins[..untemplated_to].iter().enumerate();
    for (i, origin) in untemplated.skip(untemplated_from) {
        assert_eq!(
            *origin,
            BodyOrigin::Untemplated,
            "event {i} invented a template"
        );
        assert_eq!(origin.template(), None);
        assert_eq!(origin.repackable(), None);
    }

    // A stack template has an id and vars, but they render the header only:
    // `push_templated` takes no frames, so it is not a lossless re-pack.
    for i in untemplated_to..total {
        let (id, vars) = d.origins[i]
            .template()
            .expect("stack template has a template");
        assert!(!miner.template(id).unwrap().authored);
        assert_eq!(
            logpress_codec::drain::render(
                &miner.template(id).unwrap().text,
                vars[..miner.template(id).unwrap().n_wildcards()]
                    .iter()
                    .map(String::as_str),
                vars[miner.template(id).unwrap().n_wildcards()..]
                    .iter()
                    .map(String::as_str),
            )
            .unwrap(),
            match &d.events[i].body {
                Body::Text(t) => t.split('\n').next().unwrap().to_string(),
                other => panic!("expected text body, got {other:?}"),
            },
            "a stack template must render its header exactly"
        );
        assert_eq!(d.origins[i].repackable(), None, "frames would be dropped");
    }
}

/// Decode a block, push the events straight back in through `push_templated`,
/// and get the same block contents out again, with no miner involved on the
/// second pass.
#[test]
fn a_decoded_block_repacks_through_push_templated_losslessly() {
    let mut miner = Miner::default();
    let mut keys = KeyDict::new();
    let dicts = ZDicts::default();
    let global = GlobalDict::default();

    let tid = miner.intern_template("checkout", 9, "user <*> paid <*> cents");
    let base = 1_700_000_000_000_000_000u64;

    let mut first = BlockBuilder::new(BlockConfig::default());
    first.intern_resource(b"res", "checkout");
    first.intern_scope(b"scope");
    for i in 0..500u64 {
        // Every tenth event repeats its predecessor, so REPEAT is exercised on
        // both passes.
        let vars = vec![format!("u{}", i / 10 * 10), format!("{}", i / 10 * 70)];
        let ev = templated_event(base + i * 1_000_000);
        let n = line_bytes("user  paid  cents", &vars);
        first
            .push_templated(&ev, tid, vars, n, &miner, &mut keys)
            .unwrap();
    }
    let sealed = first.seal(&dicts, &global).unwrap();
    let stacks: BTreeMap<u64, String> = sealed.stacks.iter().cloned().collect();
    let a = decode_block(&sealed.payload, &miner, &stacks, &keys, &dicts, &global).unwrap();

    // Re-pack: no `Miner` is touched, and nothing is re-split.
    let mut second = BlockBuilder::new(BlockConfig::default());
    second.intern_resource(b"res", "checkout");
    second.intern_scope(b"scope");
    for (ev, origin) in a.events.iter().zip(&a.origins) {
        let (id, vars) = origin.repackable().expect("every event here is templated");
        second
            .push_templated(ev, id, vars.to_vec(), ev.body.byte_len(), &miner, &mut keys)
            .unwrap();
    }
    let resealed = second.seal(&dicts, &global).unwrap();
    let b = decode_block(&resealed.payload, &miner, &stacks, &keys, &dicts, &global).unwrap();

    assert_eq!(
        b.events, a.events,
        "re-packed events differ from the originals"
    );
    assert_eq!(
        b.origins, a.origins,
        "re-packed origins differ from the originals"
    );
    assert_eq!(
        resealed.payload.len(),
        sealed.payload.len(),
        "re-pack changed the encoding"
    );

    // And the alternative the origin exists to avoid: re-mining the rendered
    // line lands on a *different* template, because an authored one never
    // enters the parse tree and so can never be recovered by mining.
    let mut remined = BlockBuilder::new(BlockConfig::default());
    remined.intern_resource(b"res", "checkout");
    remined.intern_scope(b"scope");
    for ev in &a.events {
        remined.push(ev, &mut miner, &mut keys).unwrap();
    }
    let sealed3 = remined.seal(&dicts, &global).unwrap();
    let c = decode_block(&sealed3.payload, &miner, &stacks, &keys, &dicts, &global).unwrap();
    let (mined_id, _) = c.origins[0]
        .template()
        .expect("the rendered line does mine");
    assert_ne!(mined_id, tid, "re-mining is supposed to be the lossy path");
}

/// A receiving instance holds only the global dictionary entries the blocks it
/// was sent actually cite, at the sender's ids. Those ids are sparse, and the
/// id space runs to 2^20, so a dense vector is the wrong shape: decoding must
/// accept any resolver.
#[test]
fn a_block_decodes_against_a_sparse_global_dictionary() {
    let mut miner = Miner::default();
    let mut keys = KeyDict::new();
    let mut b = BlockBuilder::new(BlockConfig::default());
    let dicts = ZDicts::default();
    b.intern_resource(b"res", "checkout");
    b.intern_scope(b"scope");

    // The sender's dictionary. The entries this block cites sit far up the id
    // space; representing them densely would cost a 40,003-entry vector.
    let mut global = GlobalDict::default();
    for i in 0..40_000u32 {
        global.insert(&format!("entry-{i}-that-never-appears-in-any-body"));
    }
    let traces: Vec<String> = (0..3u64)
        .map(|i| format!("{:032x}", 0x1234_5678_9abc_def0u64 + i))
        .collect();
    let cited: Vec<u32> = traces.iter().map(|t| global.insert(t).unwrap()).collect();
    assert!(
        cited.iter().all(|&id| id >= 40_000),
        "ids must be sparse to prove anything"
    );

    let tid = miner.intern_template("checkout", 9, "request <*> served");
    let base = 1_700_000_000_000_000_000u64;
    for i in 0..600u64 {
        let trace = traces[(i % 3) as usize].clone();
        let ev = templated_event(base + i * 1_000_000);
        let vars = vec![trace];
        let n = line_bytes("request  served", &vars);
        b.push_templated(&ev, tid, vars, n, &miner, &mut keys)
            .unwrap();
    }
    let sealed = b.seal(&dicts, &global).unwrap();
    let stacks: BTreeMap<u64, String> = BTreeMap::new();

    let dense = decode_block(&sealed.payload, &miner, &stacks, &keys, &dicts, &global).unwrap();

    // Only the three entries the block cites, keyed by the sender's ids.
    let sparse: BTreeMap<u32, String> = cited
        .iter()
        .zip(&traces)
        .map(|(id, t)| (*id, t.clone()))
        .collect();
    let got = decode_block(&sealed.payload, &miner, &stacks, &keys, &dicts, &sparse).unwrap();
    assert_eq!(got.events, dense.events);
    assert_eq!(got.origins, dense.origins);

    // The sparseness is load-bearing: a source without those entries must
    // fail, not substitute something.
    let empty: BTreeMap<u32, String> = BTreeMap::new();
    assert!(
        decode_block(&sealed.payload, &miner, &stacks, &keys, &dicts, &empty).is_err(),
        "an unresolvable global reference must be an error, and this block has one"
    );
    assert!(decode_block(&sealed.payload, &miner, &stacks, &keys, &dicts, &NoGlobal).is_err());
}

/// The trace-id bloom must never produce a false negative.
///
/// This is the property the whole filter rests on: a caller uses it to skip
/// a block without reading it, so a false negative is not a slow query, it
/// is a query that silently returns fewer lines than the store holds and
/// reports success. That is exactly the failure mode this project intends
/// to be better than, so it is checked exhaustively, not trusted.
#[test]
fn the_trace_bloom_never_gives_a_false_negative() {
    let mut miner = Miner::default();
    let mut keys = KeyDict::new();
    let mut b = BlockBuilder::new(BlockConfig::default());
    b.intern_resource(b"resource-0", "svc");
    b.intern_scope(b"scope");

    // Enough distinct traces that a filter clamped to a small size would give
    // a full block a fraction of a bit per item.
    let mut ids = Vec::new();
    for i in 0..20_000u64 {
        let mut t = [0u8; 16];
        t[..8].copy_from_slice(&i.to_le_bytes());
        t[8..].copy_from_slice(&(i.wrapping_mul(0x9e37_79b9_7f4a_7c15)).to_le_bytes());
        ids.push(t);
        let mut e = ev(1_700_000_000_000_000_000 + i, 9, "request handled");
        e.trace_id = Some(t);
        b.push(&e, &mut miner, &mut keys).expect("push");
    }
    let sealed = b
        .seal(&ZDicts::default(), &GlobalDict::default())
        .expect("seal");

    for (i, t) in ids.iter().enumerate() {
        assert!(
            sealed.traceid_bloom.contains(t),
            "false negative at trace {i}: a block holding this id would be skipped"
        );
    }

    // And it must still be selective, or it is not an index. Absent ids are
    // drawn from a disjoint space so none of them can be genuinely present.
    let mut fp = 0;
    const PROBES: usize = 20_000;
    for i in 0..PROBES as u64 {
        let mut t = [0xffu8; 16];
        t[..8].copy_from_slice(&i.to_le_bytes());
        if sealed.traceid_bloom.contains(&t) {
            fp += 1;
        }
    }
    let rate = fp as f64 / PROBES as f64;
    assert!(
        rate < 0.10,
        "false-positive rate {:.1}% -- the filter is saturated and prunes nothing, \
         which is what a 32,768-bit ceiling used to do to a full block",
        rate * 100.0
    );
}

/// A block with no trace ids must not pay for the filter.
///
/// The filter is sized to its population, which is what makes a 32 KiB ceiling
/// affordable: a corpus of mined text carries no trace ids at all, and every
/// block of it would otherwise buy an index of nothing.
#[test]
fn a_block_without_traces_pays_almost_nothing_for_the_bloom() {
    let mut miner = Miner::default();
    let mut keys = KeyDict::new();
    let mut b = BlockBuilder::new(BlockConfig::default());
    b.intern_resource(b"resource-0", "svc");
    b.intern_scope(b"scope");
    for i in 0..10_000u64 {
        b.push(
            &ev(1_700_000_000_000_000_000 + i, 9, "no trace here"),
            &mut miner,
            &mut keys,
        )
        .expect("push");
    }
    let sealed = b
        .seal(&ZDicts::default(), &GlobalDict::default())
        .expect("seal");
    let n = sealed.traceid_bloom.encode().len();
    assert!(n <= 32, "an empty trace bloom cost {n} bytes");
}

/// The block header must agree with a full decode, exactly.
///
/// It is read without decompressing anything, so it is only useful if it is
/// trustworthy: a per-template count that is merely close would make a
/// dashboard quietly wrong in a way nobody would catch. These are the block's
/// own counts, written at seal time, so "exact" is the correct bar.
#[test]
fn the_block_header_agrees_with_a_full_decode() {
    use logpress_codec::block::decode_header;
    use std::collections::HashMap;

    let mut miner = Miner::default();
    let mut keys = KeyDict::new();
    let mut b = BlockBuilder::new(BlockConfig::default());
    b.intern_resource(b"resource-0", "svc");
    b.intern_scope(b"scope");

    // A mix: several templates at different frequencies, a few severities, and
    // some rows carrying trace ids.
    let shapes = [
        "user %d logged in from 10.0.0.%d",
        "disk %d%% full on volume %d",
        "request %d completed in %dms",
    ];
    let mut expected_sev: Vec<i32> = Vec::new();
    for i in 0..900u64 {
        let sev = [9, 13, 17][(i % 3) as usize];
        if !expected_sev.contains(&sev) {
            expected_sev.push(sev);
        }
        let body = shapes[(i % shapes.len() as u64) as usize]
            .replace("%d%%", &format!("{}%", i % 100))
            .replacen("%d", &i.to_string(), 1)
            .replacen("%d", &(i % 250).to_string(), 1);
        let mut e = ev(1_700_000_000_000_000_000 + i * 1_000_000, sev, &body);
        e.severity_text = String::new();
        if i % 4 == 0 {
            let mut t = [0u8; 16];
            t[..8].copy_from_slice(&i.to_le_bytes());
            e.trace_id = Some(t);
        }
        b.push(&e, &mut miner, &mut keys).expect("push");
    }
    let sealed = b
        .seal(&ZDicts::default(), &GlobalDict::default())
        .expect("seal");

    let h = decode_header(&sealed.payload).expect("header must parse");
    let stacks: BTreeMap<u64, String> = BTreeMap::new();
    let full = decode_block(
        &sealed.payload,
        &miner,
        &stacks,
        &keys,
        &ZDicts::default(),
        &GlobalDict::default(),
    )
    .expect("full decode");

    assert_eq!(h.n_events, full.events.len(), "event count disagrees");
    assert_eq!(
        h.ts_base, full.events[0].time_unix_nano,
        "ts_base is not the first timestamp"
    );
    assert!(
        h.has_trace_ids,
        "trace ids were stored but the header says none"
    );

    let mut want_sev: Vec<i32> = full.events.iter().map(|e| e.severity_number).collect();
    want_sev.sort_unstable();
    want_sev.dedup();
    let mut got_sev = h.severities.clone();
    got_sev.sort_unstable();
    assert!(
        h.severity_table_is_complete,
        "the severity table escaped on only three severities"
    );
    assert_eq!(got_sev, want_sev, "severity table disagrees");

    // The counts are the load-bearing claim.
    let mut want: HashMap<u32, usize> = HashMap::new();
    for o in &full.origins {
        if let logpress_codec::block::BodyOrigin::Templated { template_id, .. } = o {
            *want.entry(*template_id).or_insert(0) += 1;
        }
    }
    let got: HashMap<u32, usize> = h.template_counts.iter().copied().collect();
    assert_eq!(got, want, "per-template counts disagree with a full decode");
    assert_eq!(
        h.template_counts.iter().map(|(_, n)| n).sum::<usize>() + h.untemplated_rows,
        full.events.len(),
        "the header's rows do not sum to the block's rows"
    );

    // And the property that makes it cheap: the header is sized by the
    // block's structure (templates, groups, columns), not by its row count.
    // Ten times the rows must not mean ten times the header, or reading it
    // separately buys nothing at the scale it is meant for.
    //
    // Asserting a fraction of the payload instead would be wrong here: on a
    // 900-event block the payload is tiny and the header looks enormous. It is
    // the growth rate that matters.
    let mut miner2 = Miner::default();
    let mut keys2 = KeyDict::new();
    let mut big = BlockBuilder::new(BlockConfig::default());
    big.intern_resource(b"resource-0", "svc");
    big.intern_scope(b"scope");
    for i in 0..9_000u64 {
        let sev = [9, 13, 17][(i % 3) as usize];
        let body = shapes[(i % shapes.len() as u64) as usize]
            .replace("%d%%", &format!("{}%", i % 100))
            .replacen("%d", &i.to_string(), 1)
            .replacen("%d", &(i % 250).to_string(), 1);
        let mut e = ev(1_700_000_000_000_000_000 + i * 1_000_000, sev, &body);
        e.severity_text = String::new();
        big.push(&e, &mut miner2, &mut keys2).expect("push");
    }
    let big = big
        .seal(&ZDicts::default(), &GlobalDict::default())
        .expect("seal");
    let hb = decode_header(&big.payload).expect("header").header_bytes;
    assert!(
        hb < h.header_bytes * 2,
        "10x the rows grew the header from {} to {} bytes -- it should be sized by \
         structure, not by row count",
        h.header_bytes,
        hb
    );
}

/// Seal `events` into one block and hand back the block and the miner that
/// knows its templates, for tests that read a block's own bytes instead of
/// the events they decode to.
fn seal_one(events: &[Event]) -> (SealedBlock, Miner, KeyDict) {
    let mut miner = Miner::default();
    let mut keys = KeyDict::new();
    let mut b = BlockBuilder::new(BlockConfig::default());
    b.intern_resource(b"resource-0", "svc");
    b.intern_scope(b"scope");
    for e in events {
        b.push(e, &mut miner, &mut keys).expect("push");
    }
    let sealed = b
        .seal(&ZDicts::default(), &GlobalDict::default())
        .expect("seal");
    (sealed, miner, keys)
}

/// A block states its own time range, so a block separated from the database
/// row that also records it still answers for itself.
#[test]
fn the_header_carries_the_blocks_own_time_range() {
    let base = 1_700_000_000_000_000_000u64;
    // Out of time order, and the first row is neither the oldest nor the
    // newest: a range read off the base alone would be wrong.
    let offsets = [500u64, 12, 900, 3, 44, 501];
    let events: Vec<Event> = offsets
        .iter()
        .map(|&o| ev(base + o * 1_000_000, 9, &format!("row at {o}")))
        .collect();
    let (sealed, ..) = seal_one(&events);

    let h = decode_header(&sealed.payload).expect("header");
    let want_min = base + 3 * 1_000_000;
    let want_max = base + 900 * 1_000_000;
    assert_eq!(h.ts_min, want_min, "header disagrees about the oldest row");
    assert_eq!(h.ts_max, want_max, "header disagrees about the newest row");
    assert_eq!(
        (h.ts_min, h.ts_max),
        (sealed.ts_min, sealed.ts_max),
        "the header and the sealed block disagree about the same range"
    );
    assert_ne!(
        h.ts_base, h.ts_min,
        "this block was chosen so the first row is not the oldest; if they are \
         equal the test no longer covers what it was written for"
    );

    // A one-row block has all three the same, and the two distances are zero.
    let (one, ..) = seal_one(&events[..1]);
    let h = decode_header(&one.payload).expect("header");
    assert_eq!(
        (h.ts_min, h.ts_base, h.ts_max),
        (h.ts_base, h.ts_base, h.ts_base)
    );
}

/// The directory records what each column chose, so the storage
/// composition of a block already written is a plaintext walk.
#[test]
fn the_directory_reports_the_value_type_every_column_chose() {
    let base = 1_700_000_000_000_000_000u64;
    let events: Vec<Event> = (0..600u64)
        .map(|i| {
            let mut e = ev(
                base + i * 1_000_000,
                9,
                &format!("job {i} on host-{} took {}ms", i % 7, 40 + i % 13),
            );
            e.attributes = vec![
                ("http.request.method".into(), AttrValue::Str("GET".into())),
                ("http.response.status_code".into(), AttrValue::Int(200)),
            ];
            e
        })
        .collect();
    let (sealed, ..) = seal_one(&events);

    let h = decode_header(&sealed.payload).expect("header");
    assert_eq!(
        h.columns, sealed.columns,
        "the directory and the seal disagree about what the block holds"
    );
    assert!(
        h.columns.iter().any(|c| c.role == ROLE_VAR),
        "the block was built to have typed variable columns to report"
    );
    assert_eq!(
        h.columns.iter().map(|c| c.stored_len).sum::<usize>() + sealed.header_bytes,
        sealed.payload.len(),
        "the directory does not account for the whole block"
    );
}

/// The block format carries a checksum, and a block that has changed since it
/// was written must say so instead of decoding to something plausible.
#[test]
fn the_integrity_trailer_catches_damage() {
    let base = 1_700_000_000_000_000_000u64;
    let events: Vec<Event> = (0..400u64)
        .map(|i| ev(base + i * 1_000_000, 9, &format!("checkout {i} succeeded")))
        .collect();
    let (sealed, miner, keys) = seal_one(&events);
    let stacks: BTreeMap<u64, String> = BTreeMap::new();
    let decode = |bytes: &[u8]| {
        decode_block(
            bytes,
            &miner,
            &stacks,
            &keys,
            &ZDicts::default(),
            &GlobalDict::default(),
        )
    };

    verify_block(&sealed.payload).expect("a block this build just wrote is intact");
    assert!(
        decode(&sealed.payload).is_ok(),
        "the undamaged block decodes"
    );

    // One bit, deep inside a compressed column, where no structural check
    // looks. Flipping the low bit keeps every length in the directory intact.
    let mut flipped = sealed.payload.clone();
    let deep = flipped.len() - 64;
    flipped[deep] ^= 1;
    assert!(
        verify_block(&flipped).is_err(),
        "a changed byte passed the trailer"
    );
    assert!(decode(&flipped).is_err(), "a changed byte still decoded");

    // Truncation, which the container is supposed to prevent and might not.
    let short = &sealed.payload[..sealed.payload.len() - 1];
    assert!(verify_block(short).is_err(), "a truncated block passed");
    assert!(decode(short).is_err(), "a truncated block still decoded");

    // The trailer itself is covered: rewriting it to match nothing must fail.
    let mut relabelled = sealed.payload.clone();
    let tail = relabelled.len() - 8;
    relabelled[tail] ^= 0xff;
    assert!(
        verify_block(&relabelled).is_err(),
        "a rewritten trailer passed"
    );
}

/// The flags byte has one defined bit; the rest are refused, not ignored, so
/// a later version can give them an answer.
#[test]
fn an_undefined_flag_bit_is_refused() {
    let base = 1_700_000_000_000_000_000u64;
    let events: Vec<Event> = (0..8u64)
        .map(|i| ev(base + i * 1_000_000, 9, &format!("line {i}")))
        .collect();
    let (sealed, ..) = seal_one(&events);

    // Flags sit immediately after the four magic bytes and the version byte.
    const FLAGS_AT: usize = 5;
    assert_eq!(
        sealed.payload[FLAGS_AT] & FLAG_TRAILER,
        FLAG_TRAILER,
        "this build writes the trailer, so it must say so"
    );
    let mut tampered = sealed.payload.clone();
    tampered[FLAGS_AT] |= 0x02;
    assert!(
        decode_header(&tampered).is_err(),
        "a flag bit with no meaning was ignored instead of refused"
    );
}

/// The observed-time column holds a duration on a trace store, and durations
/// have to come back exactly whatever clock produced them.
#[test]
fn observed_times_survive_every_clock() {
    let base = 1_700_000_000_000_000_000u64;
    // Whole milliseconds, whole microseconds, and a nanosecond clock that
    // divides by nothing: each picks a different unit exponent, and the third
    // is the one where dividing buys nothing and must not cost anything.
    for step in [1_000_000i64, 1_000, 1] {
        let events: Vec<Event> = (0..500u64)
            .map(|i| {
                let mut e = ev(base + i * 1_000_000, 9, &format!("span {i} finished"));
                e.observed_time_unix_nano =
                    e.time_unix_nano + ((1 + (i * 7919) % 90) as i64 * step) as u64;
                e
            })
            .collect();
        roundtrip(&events, &["api"]);
    }

    // A producer that leaves the observed time unset, so the difference is a
    // huge wrapped number, next to rows that are ordinary.
    let events: Vec<Event> = (0..64u64)
        .map(|i| {
            let mut e = ev(base + i * 1_000_000, 9, &format!("line {i}"));
            e.observed_time_unix_nano = if i % 8 == 0 {
                0
            } else {
                e.time_unix_nano + 250_000
            };
            e
        })
        .collect();
    roundtrip(&events, &["api"]);
}

/// The common case, and the one this column's encoding has to keep cheap:
/// a log store observes every record at the moment it is created, so the whole
/// column is zero.
#[test]
fn a_block_with_no_observed_times_stores_three_bytes_for_them() {
    let base = 1_700_000_000_000_000_000u64;
    let events: Vec<Event> = (0..5_000u64)
        .map(|i| ev(base + i * 1_000_000, 9, &format!("steady line {i}")))
        .collect();
    assert!(
        events
            .iter()
            .all(|e| e.observed_time_unix_nano == e.time_unix_nano),
        "the point of this block is that nothing was observed late"
    );
    roundtrip(&events, &["api"]);

    let (sealed, ..) = seal_one(&events);
    let obs = sealed
        .columns
        .iter()
        .find(|c| c.role == ROLE_OBS)
        .expect("every block carries an observed-time column");
    assert_eq!(
        obs.raw_len, 3,
        "an all-equal column is a tag, a minimum and a bit width of zero"
    );
    assert_eq!(
        obs.stored_len, 3,
        "three bytes are below the compression floor"
    );
}

#[test]
fn the_header_reports_absent_columns_as_absent() {
    let mut miner = Miner::default();
    let mut keys = KeyDict::new();
    let mut b = BlockBuilder::new(BlockConfig::default());
    b.intern_resource(b"resource-0", "svc");
    b.intern_scope(b"scope");
    for i in 0..200u64 {
        b.push(
            &ev(1_700_000_000_000_000_000 + i, 9, "no trace on this one"),
            &mut miner,
            &mut keys,
        )
        .expect("push");
    }
    let sealed = b
        .seal(&ZDicts::default(), &GlobalDict::default())
        .expect("seal");
    let h = logpress_codec::block::decode_header(&sealed.payload).unwrap();
    assert!(
        !h.has_trace_ids,
        "claimed trace ids in a block that has none"
    );
    assert!(
        h.needs_zdicts.is_empty(),
        "claimed a trained dictionary it does not use"
    );
    assert_eq!(h.severities, vec![9]);
}
