//! The detect command's own tests.

use super::*;
use crate::rules::subject_of;

/// The detectors count minutes without the store, so the two pieces of
/// arithmetic that turn a timestamp into a minute have to agree exactly. A
/// drift of one minute would put every finding in the wrong bucket.
#[test]
fn the_two_minute_clocks_agree() {
    for ts in [0u64, 59_999_999_999, 60_000_000_000, 1_700_000_123_456_789] {
        let minute = bucket_of(ts);
        assert_eq!(
            logpress_store::bucket_start(minute),
            u64::from(minute) * crate::rules::MINUTE_NANOS
        );
    }
}

/// One `detect` run asks a path counter and a minute counter about one
/// window, and they have to agree about where it ends.
///
/// They keep their counts at different grains (an hour against a minute),
/// and each answers in whole buckets of its own, which is fine. What
/// cannot differ is which bucket the last instant of the window belongs
/// to: `rollup_1m` counts the minute holding `until`, so the registry has
/// to count the bucket holding it too, even on a bucket boundary.
#[test]
fn both_counters_end_a_window_at_the_same_instant() {
    // On a bucket boundary: the case that tests the rule, and what a round
    // `--until` resolves to.
    let until = 12 * PATH_BUCKET_NANOS;

    // The minute counters, by the rule `Store::rollup_query` writes: the
    // last bucket asked for is the one holding `until`, so the window they
    // answer for runs to the end of that minute, at or after `until`.
    assert!(logpress_store::bucket_end(bucket_of(until)) >= until);

    // The path counters, by what they answer. Two requests on one path: one
    // an hour in, one stamped exactly `until`.
    let fp = Fingerprint(0xfeed_face_dead_beef);
    let mut reg = Registry::new(PATH_BUCKET_NANOS);
    reg.observe(ANY_ROUTE, fp, PATH_BUCKET_NANOS);
    reg.observe(ANY_ROUTE, fp, until);

    let seen = paths_seen(&reg, 0, until);
    assert_eq!(
        seen.busiest[0].2, 2,
        "a request stamped exactly `until` is inside the window every other \
             counter in the product would count it in"
    );
    assert_eq!(
        seen.first_seen_in_window, 1,
        "and the same edge decides which paths the window says are new"
    );

    // And the window still ends: both counters answer in whole buckets of
    // their own grain, so a window ending at `until` covers the whole
    // bucket that holds it. The honest upper-edge test is the bucket after
    // that, which neither counts.
    let mut later = Registry::new(PATH_BUCKET_NANOS);
    later.observe(ANY_ROUTE, fp, until + PATH_BUCKET_NANOS);
    assert_eq!(
        paths_seen(&later, 0, until).busiest[0].2,
        0,
        "a request a whole bucket past `until` is outside the window"
    );
}

#[test]
fn a_suppression_rule_round_trips_through_the_flag_a_person_types() {
    let rule = parse_rule("4:42fbb229c28a2459:30:known noisy: retries", 0).unwrap();
    assert_eq!(rule.service, 4);
    assert_eq!(rule.subject, subject_of("checkout"));
    assert_eq!(rule.reason, "known noisy: retries");
    assert_eq!(rule.expires_nanos, 30 * 24 * 3_600_000_000_000);
    assert!(parse_rule("4:notahexid:30:why", 0).is_err());
    assert!(parse_rule("4:30:why", 0).is_err());
}

#[test]
fn a_change_file_reads_as_a_pipeline_would_write_it() {
    let dir = std::env::temp_dir().join(format!("lp-detect-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("changes.tsv");
    std::fs::write(
        &path,
        "# written by the release job\n\
             1700000000000000000\tdeploy\t4\tv2.14\n\
             \n\
             1700000600000000000\tconfig\t*\tfeature flag checkout.v2\n",
    )
    .unwrap();
    let changes = read_changes(&path).unwrap();
    assert_eq!(changes.len(), 2);
    assert_eq!(changes[0].label, "v2.14");
    assert_eq!(changes[0].service, 4);
    assert_eq!(changes[1].service, ANY_SERVICE);
    assert_eq!(changes[1].kind, findings::ChangeKind::Config);
    std::fs::remove_dir_all(&dir).ok();
}

fn text(key: &str, value: &str) -> (String, AttrValue) {
    (key.to_string(), AttrValue::Str(value.to_string()))
}

/// One row as a declaring application would write it: the rendered body a
/// person reads, the template beside it, and the reserved attributes that
/// are the data.
fn declared_row(body: &str, attrs: Vec<(String, AttrValue)>) -> Event {
    Event {
        time_unix_nano: 1_700_000_000_000_000_000,
        severity_number: 9,
        body: logpress_codec::event::Body::Text(body.to_string()),
        attributes: attrs,
        ..Default::default()
    }
}

fn read(ev: &Event) -> Reserved {
    declared_record(ev, &[], 4)
}

#[test]
fn the_three_declared_classes_are_read_off_the_attributes() {
    let held = declared_row(
        "invariant balance.non_negative held",
        vec![
            text("{OriginalFormat}", "invariant {logpress.anomaly.name} held"),
            text(ANOMALY_CLASS, "invariant"),
            text(ANOMALY_NAME, "balance.non_negative"),
            (ANOMALY_HELD.to_string(), AttrValue::Bool(true)),
        ],
    );
    let Reserved::Declared(d) = read(&held) else {
        panic!("an invariant");
    };
    assert_eq!(d.name, "balance.non_negative");
    assert_eq!(d.what, DeclaredKind::Invariant { held: true });
    assert_eq!(d.service, 4);

    let mark = declared_row(
        "checkpoint cart.validated",
        vec![
            text(ANOMALY_CLASS, "checkpoint"),
            text(ANOMALY_NAME, "cart.validated"),
        ],
    );
    let Reserved::Declared(d) = read(&mark) else {
        panic!("a checkpoint");
    };
    assert_eq!(d.what, DeclaredKind::Checkpoint);

    // An int stays an int and a double stays a double: both are read from
    // the column, not from the sentence they were rendered into.
    for (body, value, want) in [
        ("baseline cart.items 7", AttrValue::Int(7), 7.0),
        (
            "baseline checkout.seconds 1.25",
            AttrValue::Double(1.25),
            1.25,
        ),
    ] {
        let row = declared_row(
            body,
            vec![
                text(ANOMALY_CLASS, "baseline"),
                text(ANOMALY_NAME, "cart.items"),
                (ANOMALY_VALUE.to_string(), value),
            ],
        );
        let Reserved::Declared(d) = read(&row) else {
            panic!("a baseline");
        };
        assert_eq!(d.what, DeclaredKind::Baseline { value: want });
    }
}

/// A detector reads the column and never parses the body: a row whose
/// body disagrees with its attributes is read from the attributes, since
/// the body is rendered for a person and the attributes are what the
/// producer meant.
#[test]
fn the_body_is_never_read_even_when_it_says_something_else() {
    let row = declared_row(
        "baseline cart.items 99999",
        vec![
            text(ANOMALY_CLASS, "baseline"),
            text(ANOMALY_NAME, "cart.items"),
            (ANOMALY_VALUE.to_string(), AttrValue::Int(7)),
        ],
    );
    let Reserved::Declared(d) = read(&row) else {
        panic!("a baseline");
    };
    assert_eq!(d.what, DeclaredKind::Baseline { value: 7.0 });

    // And a body that reads exactly like a declared record, with no
    // reserved attribute on it, is an ordinary log line.
    let imposter = declared_row("invariant balance.non_negative violated", Vec::new());
    assert!(matches!(read(&imposter), Reserved::None));
}

/// The prefix is reserved so that a class added later is not a breaking
/// change. A record this build cannot read is skipped and counted, never
/// guessed at.
#[test]
fn a_class_or_a_payload_this_build_does_not_know_is_skipped_and_counted() {
    let future = declared_row(
        "budget cart.spend 4",
        vec![
            text(ANOMALY_CLASS, "budget"),
            text(ANOMALY_NAME, "cart.spend"),
        ],
    );
    assert!(matches!(read(&future), Reserved::Unknown));

    // An invariant whose `held` is a string, not a bool, which the
    // contract forbids. Reading it as truthy would invent a denominator.
    let wrong = declared_row(
        "invariant balance.non_negative held",
        vec![
            text(ANOMALY_CLASS, "invariant"),
            text(ANOMALY_NAME, "balance.non_negative"),
            text(ANOMALY_HELD, "true"),
        ],
    );
    assert!(matches!(read(&wrong), Reserved::Unknown));

    let unnamed = declared_row(
        "checkpoint",
        vec![text(ANOMALY_CLASS, "checkpoint"), text(ANOMALY_NAME, "")],
    );
    assert!(matches!(read(&unnamed), Reserved::Unknown));
}

/// A request's common fields are stored once in a context and referenced,
/// with interned ids for keys instead of names. A detector that only
/// looks at an event's own attributes misses every declared record a
/// forwarded store holds.
#[test]
fn a_declared_record_is_found_when_its_attributes_live_in_a_shared_context() {
    use logpress_codec::block::{decode_block, BlockBuilder, BlockConfig, ZDicts};
    use logpress_codec::column::GlobalDict;
    use logpress_codec::drain::Miner;
    use logpress_codec::keys::KeyDict;

    let mut miner = Miner::default();
    let mut keys = KeyDict::new();
    let mut builder = BlockBuilder::new(BlockConfig::default());
    builder.intern_resource(b"service.name=checkout", "checkout");
    builder.intern_scope(b"scope");
    let context = builder.intern_context(&[
        (
            keys.id(ANOMALY_CLASS),
            AttrValue::Str("checkpoint".to_string()),
        ),
        (
            keys.id(ANOMALY_NAME),
            AttrValue::Str("cart.validated".to_string()),
        ),
    ]);
    let ev = Event {
        time_unix_nano: 1_700_000_000_000_000_000,
        severity_number: 9,
        body: logpress_codec::event::Body::Text("checkpoint cart.validated".to_string()),
        trace_id: Some([7u8; 16]),
        context: Some(context),
        ..Default::default()
    };
    builder.push(&ev, &mut miner, &mut keys).unwrap();
    let sealed = builder
        .seal(&ZDicts::default(), &GlobalDict::default())
        .unwrap();
    let stacks: BTreeMap<u64, String> = sealed.stacks.iter().cloned().collect();
    let block = decode_block(
        &sealed.payload,
        &miner,
        &stacks,
        &keys,
        &ZDicts::default(),
        &GlobalDict::default(),
    )
    .unwrap();

    let stored = &block.events[0];
    assert!(
        stored.attributes.is_empty(),
        "the point of the fixture is that the row carries none of its own"
    );
    assert!(matches!(declared_record(stored, &[], 4), Reserved::None));

    // Resolved the way the scan resolves it: through the key table.
    let shared: Vec<(&str, &AttrValue)> = block.contexts[stored.context.unwrap() as usize]
        .iter()
        .filter_map(|(id, v)| keys.name(*id).map(|name| (name, v)))
        .collect();
    let Reserved::Declared(d) = declared_record(stored, &shared, 4) else {
        panic!("the context's attributes were not read");
    };
    assert_eq!(d.name, "cart.validated");
    assert_eq!(d.what, DeclaredKind::Checkpoint);
    assert_eq!(
        d.trace,
        Some(u64::from_be_bytes([7u8; 8])),
        "the same eight bytes the path detector keys a trace on"
    );
}

/// A context is what a group of rows have in common, and a row is entitled
/// to say otherwise.
#[test]
fn a_rows_own_attribute_wins_over_the_one_its_context_shares() {
    let row = declared_row(
        "checkpoint cart.charged",
        vec![text(ANOMALY_NAME, "cart.charged")],
    );
    let class = AttrValue::Str("checkpoint".to_string());
    let name = AttrValue::Str("cart.validated".to_string());
    let shared = vec![(ANOMALY_CLASS, &class), (ANOMALY_NAME, &name)];
    let Reserved::Declared(d) = declared_record(&row, &shared, 4) else {
        panic!("a checkpoint");
    };
    assert_eq!(d.name, "cart.charged");
}
