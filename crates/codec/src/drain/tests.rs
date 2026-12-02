//! The miner's own tests.

// `TemplateMatcher` must agree with `render(..).contains(..)` on every
// input. The critical case is a needle that straddles a join between
// literal text and a variable: missing it would make a query silently
// return fewer lines than the store holds.
proptest! {
    #[test]
    fn the_template_matcher_never_disagrees_with_render(
        lits in prop::collection::vec("[a-c ]{0,6}", 1..5),
        vals in prop::collection::vec("[a-c]{0,4}", 0..4),
        needle in "[a-c ]{0,5}",
    ) {
        let n = vals.len().min(lits.len().saturating_sub(1));
        let mut tmpl = String::new();
        for (i, l) in lits.iter().enumerate() {
            if i > 0 && i <= n {
                tmpl.push_str(MASK_MARKER);
            }
            tmpl.push_str(l);
        }
        let markers: Vec<&str> = vals[..n].iter().map(String::as_str).collect();
        let Ok(rendered) = render(&tmpl, [], markers.iter().copied()) else { return Ok(()) };
        let m = TemplateMatcher::new(&tmpl, &needle).unwrap();
        let got = m.matches([], markers.iter().copied()).expect("short needle");
        prop_assert_eq!(
            got,
            rendered.contains(needle.as_str()),
            "template {:?} values {:?} needle {:?} rendered {:?}",
            tmpl, markers, needle, rendered
        );
    }
}

#[test]
fn the_template_matcher_handles_the_boundary_cases() {
    let tmpl = format!(
        "user {m} logged in from {m} port {w}",
        m = MASK_MARKER,
        w = WILDCARD_TOKEN
    );
    // WILDCARD values come first in render's argument order, then markers.
    let rendered = render(&tmpl, ["8080"], ["4172", "10.0.0.9"]).unwrap();
    assert_eq!(rendered, "user 4172 logged in from 10.0.0.9 port 8080");
    // `matches` walks the single interleaved value sequence in render order.
    let (wilds, marks) = (["8080"], ["4172", "10.0.0.9"]);
    for needle in [
        // entirely inside the template's own text
        "logged in",
        "user ",
        // entirely inside a variable
        "4172",
        "10.0.0.9",
        "8080",
        // straddling a join
        "r 4172",
        "4172 log",
        "user 4172",
        "from 10.0.0.9 port",
        "9 port 8080",
        "port 8080",
        // the whole thing
        "user 4172 logged in from 10.0.0.9 port 8080",
        // absent, including near-misses
        "user 4173",
        "4172  log",
        "zzz",
        "port 8081",
        "  ",
    ] {
        let m = TemplateMatcher::new(&tmpl, needle).unwrap();
        assert_eq!(
            m.matches(wilds.iter().copied(), marks.iter().copied())
                .expect("short"),
            rendered.contains(needle),
            "disagreement on {needle:?} in {rendered:?}"
        );
    }
}
use proptest::prelude::*;

/// The join window is sliced by BYTE, so a multi-byte character sitting on
/// a boundary would panic a `str`-based implementation. An empty value is
/// the other edge: it contributes no bytes and must not reset the carry.
#[test]
fn the_template_matcher_handles_multibyte_and_empty_pieces() {
    let tmpl = format!("café {m} naïve {m}", m = MASK_MARKER);
    let markers = ["über", ""];
    let rendered = render(&tmpl, [], markers).unwrap();
    for needle in ["é ü", "caféü", "café über", "über naïve", "ï", "", "zzz"] {
        let m = TemplateMatcher::new(&tmpl, needle).unwrap();
        assert_eq!(
            m.matches([], markers.iter().copied())
                .expect("short needle"),
            rendered.contains(needle),
            "disagreement on {needle:?} in {rendered:?}"
        );
    }
}

use super::*;

/// Parse a line and reconstruct it; assert the round trip is byte-exact.
fn check(miner: &mut Miner, svc: &str, sev: i32, line: &str) -> Parsed {
    let p = miner.parse(svc, sev, line);
    if let Parsed::Template {
        template_id,
        wildcards,
        markers,
    } = &p
    {
        let t = miner.template(*template_id).unwrap();
        assert_eq!(
            t.n_wildcards(),
            wildcards.len(),
            "wildcard arity mismatch for {:?} on {line:?}",
            t.text
        );
        assert_eq!(
            t.n_markers(),
            markers.len(),
            "marker arity mismatch for {:?} on {line:?}",
            t.text
        );
        assert_eq!(t.var_types.len(), wildcards.len() + markers.len());
        let w: Vec<&str> = wildcards.iter().map(|s| s.as_str()).collect();
        let m: Vec<&str> = markers.iter().map(|v| v.raw.as_str()).collect();
        assert_eq!(render(&t.text, w, m).unwrap(), line, "render mismatch");
    }
    p
}

/// Feed `line` until one more sighting would earn it a template.
///
/// `min_matches` means a shape has to recur before it is a template, so a
/// test about what the miner does *next* would otherwise be a test about
/// `min_matches`. The lines this costs are fixture, not subject.
fn warm(miner: &mut Miner, svc: &str, sev: i32, line: &str) {
    for _ in 1..miner.config().min_matches {
        miner.parse(svc, sev, line);
    }
}

#[test]
fn identical_lines_share_a_template() {
    let mut m = Miner::default();
    warm(&mut m, "api", 9, "user alice logged in from 10.0.0.1");
    let a = check(&mut m, "api", 9, "user alice logged in from 10.0.0.1");
    let b = check(&mut m, "api", 9, "user alice logged in from 10.0.0.2");
    match (a, b) {
        (Parsed::Template { template_id: x, .. }, Parsed::Template { template_id: y, .. }) => {
            assert_eq!(x, y, "masked IP should not split the cluster")
        }
        other => panic!("expected templates, got {other:?}"),
    }
    assert_eq!(m.cluster_count(), 1);
}

#[test]
fn differing_literal_generalises_and_supersedes() {
    let mut m = Miner::default();
    warm(
        &mut m,
        "api",
        9,
        "connection to primary database established",
    );
    let first = check(
        &mut m,
        "api",
        9,
        "connection to primary database established",
    );
    let Parsed::Template {
        template_id: id1, ..
    } = first
    else {
        panic!()
    };
    let second = check(
        &mut m,
        "api",
        9,
        "connection to replica database established",
    );
    let Parsed::Template {
        template_id: id2, ..
    } = second
    else {
        panic!()
    };

    assert_ne!(id1, id2, "generalising must mint a new immutable template");
    assert!(m.template(id1).unwrap().superseded);
    assert!(!m.template(id2).unwrap().superseded);
    assert_eq!(
        m.template(id2).unwrap().text,
        "connection to <#> database established"
    );
    assert_eq!(m.cluster_count(), 1, "still one cluster");
}

#[test]
fn arity_is_fixed_per_template() {
    let mut m = Miner::default();
    for line in [
        "req id=1 took 5ms status ok",
        "req id=2 took 7ms status ok",
        "req id=3 took 9ms status fail",
    ] {
        check(&mut m, "api", 9, line);
    }
    // Every surviving template must agree with its own text about arity;
    // `check` asserts that on each parse.
    for t in m.templates() {
        assert_eq!(
            t.var_types.len(),
            t.n_wildcards() + t.n_markers(),
            "{:?}",
            t.text
        );
    }
}

#[test]
fn scopes_are_isolated() {
    let mut m = Miner::default();
    for (svc, sev) in [("api", 9), ("worker", 9), ("api", 17)] {
        warm(&mut m, svc, sev, "cache miss for key alpha beta");
    }
    let Parsed::Template { template_id: a, .. } =
        check(&mut m, "api", 9, "cache miss for key alpha beta")
    else {
        panic!()
    };
    let Parsed::Template { template_id: b, .. } =
        check(&mut m, "worker", 9, "cache miss for key alpha beta")
    else {
        panic!()
    };
    let Parsed::Template { template_id: c, .. } =
        check(&mut m, "api", 17, "cache miss for key alpha beta")
    else {
        panic!()
    };
    assert_ne!(a, b, "different service must not share a template");
    assert_ne!(a, c, "different severity must not share a template");
}

#[test]
fn mis_decoded_lines_go_to_overflow() {
    let mut m = Miner::default();
    // The shape, learned from clean lines.
    warm(
        &mut m,
        "api",
        9,
        "reservation created on host alpha in 12ms",
    );
    for host in ["alpha", "bravo"] {
        assert!(matches!(
            m.parse(
                "api",
                9,
                &format!("reservation created on host {host} in 12ms")
            ),
            Parsed::Template { .. }
        ));
    }
    let before = m.templates().len();

    // The same line after a round trip through the wrong charset. All three
    // signals, one line each: a C1 control, the replacement character, and
    // the pair that "e-acute" becomes when its two bytes are read as
    // Latin-1 and written back out.
    for damaged in [
        "reservati\u{92}on created on host alpha in 12ms",
        "reservation created on host alpha in 12ms\u{fffd}",
        "reservation cr\u{c3}\u{a9}ated on host alpha in 12ms",
    ] {
        assert_eq!(
            m.parse("api", 9, damaged),
            Parsed::Overflow,
            "{damaged:?} decoded badly and is not a template"
        );
    }
    assert_eq!(
        m.templates().len(),
        before,
        "damaged lines must mint nothing"
    );

    // Text that is merely not English is not damaged.
    for line in [
        "\u{7528}\u{6237} logged in from 10.0.0.1",
        "caf\u{e9} order placed for 3 items",
    ] {
        warm(&mut m, "api", 9, line);
        assert!(
            matches!(m.parse("api", 9, line), Parsed::Template { .. }),
            "{line:?} is sound UTF-8 and must still mine"
        );
    }
}

#[test]
fn a_shape_can_be_made_to_earn_its_template() {
    let cfg = DrainConfig {
        min_matches: 3,
        ..Default::default()
    };
    let mut m = Miner::new(cfg);
    let line = "reservation created on host alpha in 12ms";
    assert_eq!(m.parse("api", 9, line), Parsed::Overflow, "first sighting");
    assert_eq!(m.parse("api", 9, line), Parsed::Overflow, "second sighting");
    assert!(
        matches!(m.parse("api", 9, line), Parsed::Template { .. }),
        "third earns it"
    );
    assert_eq!(
        m.templates().len(),
        1,
        "and only one template, on promotion"
    );
    assert_eq!(m.cluster_count(), 1, "the cluster existed all along");

    // Generalising before promotion is free: the shapes the cluster passed
    // through were never anything an event could cite.
    let mut m = Miner::new(cfg);
    for host in ["alpha", "bravo", "charlie", "delta"] {
        m.parse(
            "api",
            9,
            &format!("reservation created on host {host} in 12ms"),
        );
    }
    assert_eq!(
        m.templates().len(),
        1,
        "no superseded versions from the provisional phase"
    );
    assert_eq!(
        m.template(0).unwrap().text,
        "reservation created on host <#> in <*>"
    );
}

#[test]
fn short_and_unstable_lines_overflow() {
    let mut m = Miner::default();
    assert_eq!(m.parse("api", 9, "boom"), Parsed::Overflow);
    assert_eq!(m.parse("api", 9, "a b"), Parsed::Overflow);
    // Three all-variable tokens: masked to markers, so no stable content.
    assert_eq!(m.parse("api", 9, "1 2 3"), Parsed::Overflow);
}

#[test]
fn poisoned_cluster_becomes_a_sink() {
    let mut m = Miner::default();
    // Same leaf (token count and token[0] fixed) and similar enough to
    // merge, but generalising drops stable content below the threshold.
    warm(&mut m, "api", 9, "worker alpha bravo");
    assert!(matches!(
        m.parse("api", 9, "worker alpha bravo"),
        Parsed::Template { .. }
    ));
    assert_eq!(
        m.parse("api", 9, "worker alpha charlie"),
        Parsed::Overflow,
        "template with only 2 stable tokens must sink"
    );
    // It keeps absorbing instead of spawning fresh clusters.
    for tail in ["delta", "echo", "foxtrot", "golf"] {
        assert_eq!(
            m.parse("api", 9, &format!("worker alpha {tail}")),
            Parsed::Overflow
        );
    }
    assert_eq!(m.cluster_count(), 1, "sink must absorb, not fan out");
    let live: Vec<_> = m.templates().iter().filter(|t| !t.superseded).collect();
    assert_eq!(live.len(), 1);
    assert!(
        live[0].overflow,
        "surviving template must be flagged overflow"
    );
}

#[test]
fn variable_positions_do_not_prove_similarity() {
    // Real HDFS pair: same token count, same leaf, and agreeing only on
    // masked positions plus "INFO"/"blk_<*>". They are different events and
    // must not merge into a sink.
    let mut m = Miner::default();
    for line in [
            "081109 205931 13 INFO dfs.DataBlockScanner: Verification succeeded for blk_-4980916519894289629",
            "081109 212245 27 INFO dfs.FSNamesystem: BLOCK* NameSystem.allocateBlock: /user/root/rand/part-01648. blk_251394082",
        ] {
            warm(&mut m, "hdfs", 9, line);
        }
    let a = m.parse(
            "hdfs",
            9,
            "081109 205931 13 INFO dfs.DataBlockScanner: Verification succeeded for blk_-4980916519894289629",
        );
    let b = m.parse(
            "hdfs",
            9,
            "081109 212245 27 INFO dfs.FSNamesystem: BLOCK* NameSystem.allocateBlock: /user/root/rand/part-01648. blk_251394082",
        );
    assert!(
        matches!(a, Parsed::Template { .. }),
        "first line should template"
    );
    assert!(
        matches!(b, Parsed::Template { .. }),
        "second line must not be sunk"
    );
    match (a, b) {
        (Parsed::Template { template_id: x, .. }, Parsed::Template { template_id: y, .. }) => {
            assert_ne!(x, y, "unrelated HDFS events merged")
        }
        _ => unreachable!(),
    }
    assert_eq!(m.cluster_count(), 2);
}

#[test]
fn distinct_leading_tokens_do_not_merge() {
    // Faithful Drain: the token layer keys on token[0], so lines differing
    // there land in separate leaves regardless of similarity.
    let mut m = Miner::default();
    m.parse("api", 9, "alpha bravo charlie delta");
    m.parse("api", 9, "echo bravo charlie delta");
    assert_eq!(m.cluster_count(), 2);
}

#[test]
fn restore_keeps_marker_hints() {
    let mut m = Miner::default();
    warm(&mut m, "api", 9, "request took 25ms for user 7");
    m.parse("api", 9, "request took 25ms for user 7");
    let saved: Vec<Template> = m.templates().to_vec();
    let before: Vec<Vec<MaskType>> = saved.iter().map(|t| t.var_types.clone()).collect();
    let restored = Miner::restore(DrainConfig::default(), saved).unwrap();
    let after: Vec<Vec<MaskType>> = restored
        .templates()
        .iter()
        .map(|t| t.var_types.clone())
        .collect();
    assert_eq!(before, after);
    assert!(
        before.iter().any(|v| !v.is_empty()),
        "test needs a template with vars"
    );
}

#[test]
fn max_children_funnels_into_wildcard_child() {
    let cfg = DrainConfig {
        max_children: 4,
        ..Default::default()
    };
    let mut m = Miner::new(cfg);
    for i in 0..40 {
        // First token varies freely; it is the tree's only keyed layer.
        m.parse("api", 9, &format!("verb{i} constant tail here"));
    }
    // Without the cap this would be 40 nodes deep in fan-out; with it the
    // extras share one wildcard child and collapse into few clusters.
    assert!(
        m.cluster_count() <= 6,
        "fan-out not capped: {}",
        m.cluster_count()
    );
}

#[test]
fn render_survives_literal_markers() {
    let mut m = Miner::default();
    check(&mut m, "api", 9, "template literal <*> in body here");
    check(&mut m, "api", 9, "template literal <#> in body here");
}

#[test]
fn restore_preserves_ids_and_matching() {
    let mut m = Miner::default();
    for line in [
        "user alice logged in from 10.0.0.1",
        "user bob logged in from 10.0.0.2",
        "disk usage at 91 percent on node three",
    ] {
        m.parse("api", 9, line);
    }
    let saved: Vec<Template> = m.templates().to_vec();
    let next_id = saved.len() as u32;

    let mut restored = Miner::restore(DrainConfig::default(), saved).unwrap();
    let p = restored.parse("api", 9, "user carol logged in from 10.0.0.9");
    let Parsed::Template { template_id, .. } = p else {
        panic!("restored miner failed to match a known template");
    };
    assert!(
        template_id < next_id,
        "restored parse minted a new id ({template_id})"
    );
}

#[test]
fn render_arity_errors_are_reported() {
    assert!(render("a <#> b", Vec::<&str>::new(), Vec::<&str>::new()).is_err());
    assert!(render("a b", vec!["x"], Vec::<&str>::new()).is_err());
}

/// `simSeq` without the leaf scan's pruning: a float
/// similarity and a parameter count, computed for every candidate.
fn reference_similarity(template: &[Box<str>], tokens: &[&str]) -> (f64, usize) {
    let mut sim = 0usize;
    let mut pars = 0usize;
    for (t, k) in template.iter().zip(tokens) {
        if is_variable_token(t) {
            pars += 1;
            continue;
        }
        if t.as_ref() == *k {
            sim += 1;
        }
    }
    if tokens.is_empty() {
        return (1.0, pars);
    }
    (sim as f64 / tokens.len() as f64, pars)
}

/// The leaf scan without pruning: every candidate scored,
/// no early exit, the winner chosen by comparing doubles.
fn reference_fast_match(m: &Miner, leaf: &Node, tokens: &[&str]) -> Option<u32> {
    let mut best: Option<(f64, usize, u32)> = None;
    for &cid in &leaf.clusters {
        let c = &m.clusters[cid as usize];
        if c.tokens.len() != tokens.len() {
            continue;
        }
        let (sim, pars) = reference_similarity(&c.tokens, tokens);
        if sim < m.cfg.sim_threshold {
            continue;
        }
        let better = match best {
            None => true,
            Some((bs, bp, _)) => sim > bs || (sim == bs && pars > bp),
        };
        if better {
            best = Some((sim, pars, cid));
        }
    }
    best.map(|(_, _, cid)| cid)
}

proptest! {
    /// The pruned scan picks the cluster the unpruned scan picked. Every
    /// leaf the miner holds, every line of the right length.
    ///
    /// A scan that is merely usually right would still pass every
    /// round-trip test, so this checks it against the unpruned scan directly.
    #[test]
    fn pruning_the_leaf_scan_never_moves_the_winner(
        corpus in prop::collection::vec(
            prop::collection::vec("[a-c1-2]{1,2}", 3..7), 1..25),
        probes in prop::collection::vec(
            prop::collection::vec("[a-c1-2]{1,2}", 3..7), 1..12),
        sim_threshold in prop::sample::select(vec![0.2f64, 0.5, 0.7, 1.0]),
    ) {
        let mut m = Miner::new(DrainConfig { sim_threshold, ..Default::default() });
        for line in &corpus {
            m.parse("api", 9, &line.join(" "));
        }
        for probe in &probes {
            let text = mask(&probe.join(" ")).text;
            let tokens: Vec<&str> = text.split(' ').collect();
            for leaf in &m.nodes {
                // A leaf is reached through the length layer, so the scan
                // is only ever asked about candidates of the line's length.
                let usable = !leaf.clusters.is_empty()
                    && leaf.clusters.iter().all(|&cid| {
                        m.clusters[cid as usize].tokens.len() == tokens.len()
                    });
                if !usable {
                    continue;
                }
                prop_assert_eq!(
                    m.fast_match(leaf, &tokens),
                    reference_fast_match(&m, leaf, &tokens),
                    "leaf {:?} probe {:?}", leaf.clusters, text
                );
            }
        }
    }
}

/// The cached parameter count is the one thing this file stores twice,
/// and generalising a cluster is what moves it.
#[test]
fn a_leafs_cached_parameter_counts_follow_its_clusters() {
    let mut m = Miner::default();
    for i in 0..200 {
        m.parse(
            "api",
            9,
            &format!("job {} step {} of twelve done", i % 7, i % 5),
        );
        m.parse(
            "api",
            9,
            &format!("job {} step {} of twelve failed", i % 3, i % 11),
        );
        m.parse("api", 9, &format!("worker {} idle for {}s", i % 4, i % 9));
        m.parse("api", 9, &format!("cache miss on shard {}", i % 6));
    }
    assert!(m.cluster_count() > 1, "test needs clusters to compare");
    for (n, node) in m.nodes.iter().enumerate() {
        assert_eq!(node.clusters.len(), node.pars.len());
        for (slot, &cid) in node.clusters.iter().enumerate() {
            let c = &m.clusters[cid as usize];
            assert_eq!(
                node.pars[slot] as usize,
                par_count(&c.tokens),
                "node {n} slot {slot} holds a stale parameter count"
            );
            assert_eq!((c.leaf as usize, c.slot as usize), (n, slot));
        }
    }
}

/// The word fingerprint is allowed to be pessimistic, never wrong: the
/// ceiling `literals - popcount(cluster & !line)` must never fall below
/// what `matched_tokens` can actually return, or the scan would skip a
/// candidate that should have won.
///
/// Checked against the real function, not a restatement of the bound, over
/// lines built to stress it: literals present but in the wrong position,
/// repeated tokens, wildcards, and bare mask markers.
#[test]
fn the_word_fingerprint_never_rules_out_a_candidate_that_would_have_matched() {
    let w = WILDCARD_TOKEN;
    let mk = MASK_MARKER;
    let clusters: Vec<Vec<&str>> = vec![
        vec!["job", "started", "on", "host"],
        vec!["job", w, "on", "host"],
        vec!["host", "on", "started", "job"], // the same words, reordered
        vec!["job", "job", "job", "job"],     // repeats claim one bit
        vec![mk, "started", w, "host"],
        vec!["cache", "miss", "on", "shard"],
    ];
    let lines: Vec<Vec<&str>> = vec![
        vec!["job", "started", "on", "host"],
        vec!["job", "finished", "on", "host"],
        vec!["host", "on", "started", "job"],
        vec!["job", "job", "job", "job"],
        vec!["cache", "miss", "on", "shard"],
        vec!["totally", "unrelated", "words", "here"],
        vec!["job", "started", "on", "shard"],
    ];

    let mut ruled_out = 0;
    for c in &clusters {
        let toks: Vec<Box<str>> = c.iter().map(|t| Box::from(*t)).collect();
        let bits = literal_bits(&toks);
        let literals = toks.len() - par_count(&toks);
        for line in &lines {
            let want = line_bits(line);
            let ceiling = literals - (bits & !want).count_ones() as usize;
            // What the string walk really finds, with the budget wide open
            // so it counts instead of bailing.
            let mut seen = 0u64;
            let actual = matched_tokens(&toks, line, 0, &mut seen).unwrap_or(0);
            assert!(
                ceiling >= actual,
                "fingerprint ceiling {ceiling} is below the real {actual} \
                     for cluster {c:?} against line {line:?}"
            );
            if ceiling < literals {
                ruled_out += 1;
            }
        }
    }
    assert!(
        ruled_out > 0,
        "no pair exercised the filter, so this proved nothing"
    );
}

/// The cached cut admits exactly the match counts the float test admits.
/// Not approximately: one token either way moves a cluster boundary.
#[test]
fn the_cached_threshold_admits_what_the_float_test_admitted() {
    for sim_threshold in [0.1f64, 0.3, 1.0 / 3.0, 0.5, 0.7, 0.95, 1.0] {
        let m = Miner::new(DrainConfig {
            sim_threshold,
            ..Default::default()
        });
        for n in 0..=64usize {
            let cut = m.min_matched(n);
            for matched in 0..=n {
                assert_eq!(
                    !m.below_threshold(matched, n),
                    cut.is_some_and(|c| matched >= c),
                    "threshold {sim_threshold} n {n} matched {matched}"
                );
            }
        }
    }
}
