//! advise's own tests.

use super::cli::parse_size;
use super::*;

fn refs(v: &[String]) -> Vec<&str> {
    v.iter().map(|s| s.as_str()).collect()
}

/// A sealed block with several templated groups and an overflow group.
fn sample_block() -> SealedBlock {
    let mut mined = MinedIngest::new(
        BlockConfig::default(),
        DrainConfig::default(),
        logpress_ingest::PromoteConfig::default(),
        "corpus",
    )
    .expect("miner");
    for i in 0..200u32 {
        let lines = [
            format!(
                "2015-10-17 21:48:{:02},337 INFO worker {} started",
                i % 60,
                i
            ),
            format!(
                "2015-10-17 21:48:{:02},338 WARN queue depth {}",
                i % 60,
                i * 3
            ),
            format!(
                "2015-10-17 21:48:{:02},339 ERROR shard {} lost",
                i % 60,
                i % 7
            ),
            // Too short for Drain to template, so it lands in overflow.
            format!("{i}"),
        ];
        for line in lines {
            mined.push(line).expect("push");
        }
    }
    mined.seal().expect("seal")
}

/// `parse_groups` is a fourth copy of the codec's block preamble walk, kept
/// only because `BlockHeader` does not hand the group table back. This is what
/// stops the copy drifting silently: it must agree with the codec on a block
/// the codec wrote, and disagree the moment the counts do not.
#[test]
fn the_group_walk_is_checked_against_the_codec() {
    let sealed = sample_block();
    let groups = parse_groups(&sealed.payload).expect("a walk in step with the codec agrees");
    assert!(
        groups.iter().any(|g| g.gkind == GK_TEMPLATE),
        "sample block has no templated group to check"
    );
    assert!(
        groups.iter().any(|g| g.gkind == GK_OVERFLOW),
        "sample block has no overflow group to check"
    );

    // One row moved between two templated groups: the total is unchanged,
    // so only comparing sums would miss it.
    let mut moved = groups.clone();
    let t: Vec<usize> = moved
        .iter()
        .enumerate()
        .filter(|(_, g)| g.gkind == GK_TEMPLATE)
        .map(|(i, _)| i)
        .collect();
    assert!(t.len() >= 2, "need two templated groups");
    moved[t[0]].n_rows += 1;
    moved[t[1]].n_rows -= 1;
    assert!(agrees_with_header(&sealed.payload, &moved).is_err());

    // And a row that appears from nowhere in the overflow group.
    let mut grown = groups.clone();
    let o = grown
        .iter()
        .position(|g| g.gkind == GK_OVERFLOW)
        .expect("overflow group");
    grown[o].n_rows += 1;
    assert!(agrees_with_header(&sealed.payload, &grown).is_err());
}

#[test]
fn parse_size_accepts_suffixes() {
    assert_eq!(parse_size("1024").unwrap(), 1024);
    assert_eq!(parse_size("2k").unwrap(), 2048);
    assert_eq!(parse_size("1M").unwrap(), 1 << 20);
    assert_eq!(parse_size("3g").unwrap(), 3 << 30);
    assert!(parse_size("nope").is_err());
}

/// Every candidate the advisor costs must decode, through the codec's own
/// decoder, back to the exact column. Otherwise it is advice to lose data.
#[test]
fn every_candidate_round_trips_through_the_codec() {
    let cases: Vec<Vec<String>> = vec![
        vec!["a".into(), "a".into(), "a".into()],
        vec!["1".into(), "22".into(), "-3".into()],
        vec!["1.50".into(), "0.25".into(), "-3.00".into()],
        vec!["10.0.0.1".into(), "192.168.1.7".into()],
        vec!["25ms".into(), "7ms".into()],
        vec!["true".into(), "false".into(), "true".into()],
        vec![
            "550e8400-e29b-41d4-a716-446655440000".into(),
            "550e8400-e29b-41d4-a716-446655440001".into(),
        ],
        vec!["deadbeef".into(), "cafebabe".into()],
        (0..64).map(|i| format!("req-{:016x}", i / 8)).collect(),
        (0..40)
            .map(|i| format!("2023-11-14T22:13:{:02}.000Z", i % 60))
            .collect(),
        vec!["".into(), "x".into(), "".into()],
        vec![
            "caf\u{e9} A".into(),
            "caf\u{e9} B".into(),
            "\u{1f600}x".into(),
        ],
        (0..300)
            .map(|i| (1_700_000_000_000u64 + i).to_string())
            .collect(),
    ];
    let global = GlobalDict::default();
    for vals in &cases {
        let v = refs(vals);
        let cands = candidates(&v, &global, &EncodeOpts::default());
        assert!(!cands.is_empty(), "no candidates for {v:?}");
        for c in &cands {
            assert!(
                c.round_trips(&v, &global),
                "{} did not round-trip on {v:?}",
                c.name
            );
        }
    }
}

#[test]
fn candidates_cover_every_encoding_the_codec_can_pick() {
    let global = GlobalDict::default();
    let seen = |vals: &[String]| -> Vec<&'static str> {
        candidates(&refs(vals), &global, &EncodeOpts::default())
            .iter()
            .map(|c| c.name)
            .collect()
    };
    let all: Vec<Vec<String>> = vec![
        vec!["x".into(), "x".into()],
        vec!["1".into(), "2".into()],
        vec!["1.5".into(), "2.5".into()],
        vec!["10.0.0.1".into(), "10.0.0.2".into()],
        vec!["25ms".into(), "7ms".into()],
        vec!["true".into(), "false".into()],
        vec![
            "550e8400-e29b-41d4-a716-446655440000".into(),
            "550e8400-e29b-41d4-a716-446655440001".into(),
        ],
        vec!["dead".into(), "beef".into()],
        vec!["a".into(), "a".into(), "b".into()],
    ];
    let mut found: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for vals in &all {
        found.extend(seen(vals));
    }
    for want in [
        "const", "int", "int_for", "dec", "ipv4", "dur", "bool", "uuid", "hex", "rle", "front",
        "raw", "dict",
    ] {
        assert!(found.contains(want), "no candidate ever offered {want}");
    }

    // The global-dictionary variant only appears when there is something in
    // the global dictionary to reference.
    let mut g = GlobalDict::default();
    g.insert("shared-identifier-aaaa");
    let vals = vec!["shared-identifier-aaaa".to_string(), "other".to_string()];
    let names: Vec<&str> = candidates(&refs(&vals), &g, &EncodeOpts::default())
        .iter()
        .map(|c| c.name)
        .collect();
    assert!(
        names.contains(&"dict_global"),
        "global dictionary candidate missing: {names:?}"
    );
    assert!(
        candidates(&refs(&vals), &GlobalDict::default(), &EncodeOpts::default())
            .iter()
            .all(|c| c.name != "dict_global")
    );
}
