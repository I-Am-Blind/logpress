//! The read path's own tests.

use super::counting_alloc::*;
use super::*;
use logpress_codec::block::MatchedRow;

/// A block of `rows` rows over seven templates, three resources, five
/// severities and sixty seconds, whatever `rows` is.
///
/// Every axis has fixed cardinality, so two sizes of the same block differ
/// only in row count, which is what makes the allocation counts below
/// comparable.
pub(super) fn synthetic_block(rows: usize, built: bool) -> DecodedBlock {
    let mut d = DecodedBlock {
        events: Vec::new(),
        origins: Vec::new(),
        resources: Vec::new(),
        scopes: Vec::new(),
        contexts: Vec::new(),
        matched_unmaterialised: Vec::new(),
        counted: Default::default(),
        times: Vec::new(),
        times_sorted: false,
    };
    for i in 0..rows {
        let time = (i % 60) as u64 * 1_000_000_000;
        let template = (i % 7) as u32;
        let resource = (i % 3) as u32;
        let severity = ((i % 5) * 4 + 1) as i32;
        if built {
            d.events.push(Event {
                time_unix_nano: time,
                observed_time_unix_nano: time,
                severity_number: severity,
                severity_text: String::new(),
                body: Body::Text(String::new()),
                attributes: Vec::new(),
                dropped_attributes_count: 0,
                flags: 0,
                trace_id: None,
                span_id: None,
                resource,
                scope: 0,
                context: None,
            });
            d.origins.push(BodyOrigin::Templated {
                template_id: template,
                vars: Vec::new(),
                stacked: false,
            });
        } else {
            d.matched_unmaterialised.push(MatchedRow {
                time_unix_nano: time,
                resource,
                template_id: Some(template),
                severity_number: severity,
            });
        }
    }
    d
}

/// Allocations made while aggregating one synthetic block.
pub(super) fn cost_of_aggregating(axis: GroupBy, built: bool, rows: usize) -> u64 {
    let block = synthetic_block(rows, built);
    let mut names = Interner::new();
    let res = BlockResources::resolve(
        &[
            b"service.name=api\x01host.name=node-a".to_vec(),
            b"service.name=api\x01host.name=node-b".to_vec(),
            b"service.name=worker".to_vec(),
        ],
        &mut names,
    );
    let opts = QueryOpts {
        group_by: Some(axis),
        // A histogram alongside, since the bucket vector is the other
        // thing that could grow per row.
        bucket_ns: Some(1_000_000_000),
        limit: 0,
        ..Default::default()
    };
    let scan = Scan {
        opts: &opts,
        since: 0,
        until: u64::MAX,
        service: None,
        host: None,
        counted: CountedRows::Described,
    };
    // Warms up first, so anything allocated once on the way in is already
    // paid for and only the row loop is being compared.
    let warm = aggregate_block(&block, &res, &scan).unwrap();
    assert_eq!(warm.matched, rows as u64, "the block did not count itself");

    let before = Counting::so_far();
    let p = aggregate_block(&block, &res, &scan).unwrap();
    let cost = Counting::so_far() - before;
    assert_eq!(p.matched, rows as u64);
    cost
}

/// A `String` per row as the map key would be an allocation per row. The
/// same block is aggregated at one size and at eight times it, with every
/// axis the same cardinality in both, so anything paid per row shows up as
/// a difference and nothing else can.
#[test]
pub(super) fn no_group_by_axis_allocates_per_row() {
    for axis in [
        GroupBy::Template,
        GroupBy::Service,
        GroupBy::Host,
        GroupBy::Severity,
    ] {
        // Both routes a counted row can arrive by: described by the decoder
        // because the page was already full, or built.
        for built in [false, true] {
            let small = cost_of_aggregating(axis, built, 1_000);
            let large = cost_of_aggregating(axis, built, 8_000);
            assert_eq!(
                small, large,
                "--group-by {axis:?} allocates per row (built={built}): \
                 1,000 rows cost {small} allocations, 8,000 cost {large}"
            );
        }
    }
}

/// A template whose `templates` row was lost is named, not blanked,
/// whichever route reads it.
///
/// The gap is built the way a real one arrives: `Miner::restore` fills a
/// hole in the id space with an inert placeholder that keeps indexing by
/// id valid. One route reads that placeholder; the other reads the same
/// missing row as no row at all.
///
/// Asserts the two labels are equal rather than each against a literal, so
/// the two routes cannot drift apart from each other.
#[test]
pub(super) fn a_lost_template_row_is_named_by_both_routes() {
    use logpress_codec::drain::{DrainConfig, Miner, Template};

    let present = Template {
        id: 3,
        scope: String::new(),
        text: "user <#> logged in".to_string(),
        var_types: Vec::new(),
        superseded: false,
        overflow: false,
        authored: false,
    };
    let miner = Miner::restore(DrainConfig::default(), vec![present]).expect("restore");

    // Id 1 is below the maximum, so `restore` filled it with a placeholder
    // and the miner answers `Some` with an empty text.
    let placeholder = miner.template(1).expect("restore fills a gap");
    assert_eq!(placeholder.text, "", "the gap is a placeholder, not a row");
    let from_miner = template_label(1, Some(placeholder.text.as_str()));
    // What the other route sees for the same id: no row at all.
    let from_table = template_label(1, None);
    assert_eq!(
        from_miner, from_table,
        "one lost template must not be two labels"
    );
    assert_eq!(from_miner, "template 1");

    // Two different lost templates must not share one map key, or their
    // counts would be added together as if they were the same template.
    assert_ne!(template_label(1, Some("")), template_label(2, Some("")));

    // A template that is really there is unaffected, and its markers are
    // still made readable.
    assert_eq!(
        template_label(3, miner.template(3).map(|t| t.text.as_str())),
        "user <#> logged in"
    );
}

/// A resource with no `host.name` is its own group, and `--host ''`
/// selects it: the id belongs to the empty string, the value the `hosts`
/// table stores for it, so there is a string that names it.
#[test]
pub(super) fn an_absent_attribute_is_its_own_id() {
    use logpress_codec::resource::{host_label, service_label, NO_HOST, UNKNOWN_SERVICE};

    let mut names = Interner::new();
    let node_a = names.intern("node-a");
    let res = BlockResources::resolve(
        &[
            b"service.name=api\x01host.name=node-a".to_vec(),
            b"service.name=api".to_vec(),
            b"host.name=node-a".to_vec(),
        ],
        &mut names,
    );
    assert_eq!(res.host(0), node_a);
    assert_ne!(res.host(1), node_a);
    assert_eq!(names.name(res.host(1)), "");
    assert_eq!(host_label(names.name(res.host(1))), NO_HOST);
    // An index the block's table does not hold reads as absent rather than
    // panicking or naming someone else's host.
    assert_eq!(host_label(names.name(res.host(99))), NO_HOST);
    // `--host ''` interns by the same path `--host node-a` does.
    assert_eq!(names.intern(""), res.host(1));
    // Same service on both of the first two, so they are one group.
    assert_eq!(res.service(0), res.service(1));
    // An absent service is `unknown`, the same name the block index gives
    // it, not a third spelling invented here.
    assert_eq!(names.name(res.service(2)), UNKNOWN_SERVICE);
    assert_eq!(service_label(names.name(res.service(2))), UNKNOWN_SERVICE);
    assert_eq!(names.intern(UNKNOWN_SERVICE), res.service(2));
    // A host literally called `(no host)` keeps its own id, so the label
    // can never be used to select the absent bucket.
    let literal = names.intern(NO_HOST);
    assert_ne!(literal, res.host(1));
}

/// Two severity numbers in one band are one group.
#[test]
pub(super) fn labels_that_collide_add_up_rather_than_replace() {
    let miner = Miner::restore(Default::default(), Vec::new()).unwrap();
    let names = Interner::new();
    let mut counts: FxHashMap<u64, u64> = FxHashMap::default();
    // 9 and 10 are both INFO; 17 is ERROR.
    counts.insert(9, 3);
    counts.insert(10, 4);
    counts.insert(17, 1);
    let labelled = label_groups(counts, GroupBy::Severity, Some(&miner), &names);
    assert_eq!(labelled.get("INFO"), Some(&7));
    assert_eq!(labelled.get("ERROR"), Some(&1));
    assert_eq!(labelled.len(), 2);
}

/// Blocks are aggregated on whichever thread got them and folded in as
/// they come back, so a merge that depended on order would be a wrong
/// answer that changes from run to run.
#[test]
pub(super) fn partials_merge_the_same_however_they_are_ordered() {
    let make = |bucket: u64, key: u64, n: u64| {
        let mut p = Partial::new(Some(1_000_000_000));
        p.buckets.add(bucket, n).unwrap();
        p.groups.insert(key, n);
        p.matched = n;
        p
    };
    let seeds = [(10u64, 1u64, 5u64), (3, 1, 2), (10, 2, 7)];

    let fold = |order: [usize; 3]| -> (BTreeMap<u64, u64>, Vec<(u64, u64)>, u64) {
        let mut acc = Partial::new(Some(1_000_000_000));
        for i in order {
            let (b, k, n) = seeds[i];
            acc.merge(make(b, k, n), 0).unwrap();
        }
        let mut groups: Vec<(u64, u64)> = acc.groups.into_iter().collect();
        groups.sort_unstable();
        (acc.buckets.into_map(), groups, acc.matched)
    };

    let want = fold([0, 1, 2]);
    assert_eq!(
        want.0,
        BTreeMap::from([(3, 2), (10, 12)]),
        "buckets should add element-wise"
    );
    assert_eq!(want.1, vec![(1, 7), (2, 7)], "groups should add key-wise");
    assert_eq!(want.2, 14);
    for order in [[2, 1, 0], [1, 0, 2], [0, 2, 1]] {
        assert_eq!(fold(order), want, "merging in order {order:?} disagreed");
    }
}

/// Each block builds its own share on its own thread and cannot see the
/// others, so the room cap can only be applied here, when the shares are
/// merged.
#[test]
pub(super) fn the_page_keeps_the_first_rows_up_to_the_limit() {
    let row = |ns: u64| Row {
        time_unix_nano: ns,
        severity_number: 9,
        severity_text: String::new(),
        body: String::new(),
        trace_id: None,
        span_id: None,
        host: None,
    };
    let block_of = |times: &[u64]| {
        let mut p = Partial::new(None);
        p.page = times.iter().copied().map(row).collect();
        p
    };
    let mut acc = Partial::new(None);
    acc.merge(block_of(&[1, 2]), 3).unwrap();
    acc.merge(block_of(&[3, 4]), 3).unwrap();
    acc.merge(block_of(&[5, 6]), 3).unwrap();
    let times: Vec<u64> = acc.page.iter().map(|r| r.time_unix_nano).collect();
    assert_eq!(times, vec![1, 2, 3]);
}

#[test]
pub(super) fn a_trace_id_parses_in_the_forms_people_actually_paste() {
    let want = [
        0x5b, 0x8e, 0xff, 0xf7, 0x98, 0x03, 0x81, 0x03, 0xd2, 0x69, 0xb6, 0x33, 0x81, 0x3f, 0xc6,
        0x0c,
    ];
    assert_eq!(
        parse_trace_id("5b8efff798038103d269b633813fc60c").unwrap(),
        want
    );
    assert_eq!(
        parse_trace_id("5B8EFFF798038103D269B633813FC60C").unwrap(),
        want
    );
    // Out of a UUID-formatted trace view, or a W3C traceparent header,
    // which is where the id in someone's clipboard usually comes from.
    assert_eq!(
        parse_trace_id("5b8efff7-9803-8103-d269-b633813fc60c").unwrap(),
        want
    );
}

/// The boundary search is what every popcount bucket is measured between,
/// so an off-by-one moves counts silently from one bar to the next. Checked
/// against the obvious loop, over a slice with runs of equal values, every
/// starting point and every target in range.
#[test]
pub(super) fn galloping_to_a_boundary_agrees_with_walking_to_it() {
    let times = [10u64, 10, 10, 20, 30, 30, 40, 50, 50, 50, 60];
    for from in 0..=times.len() {
        for target in 0..=70 {
            let want = from + times[from.min(times.len())..].partition_point(|t| *t < target);
            assert_eq!(
                gallop(&times, from, target),
                want.min(times.len()),
                "from {from}, target {target}"
            );
        }
    }
    assert_eq!(gallop(&[], 0, 5), 0);
}

/// A block holding `times` in that stored order, with the rows `counted`
/// marks counted and none built.
fn timed_block(times: Vec<u64>, counted: Bitmask) -> DecodedBlock {
    DecodedBlock {
        events: Vec::new(),
        origins: Vec::new(),
        resources: Vec::new(),
        scopes: Vec::new(),
        contexts: Vec::new(),
        matched_unmaterialised: Vec::new(),
        times_sorted: times.windows(2).all(|w| w[0] <= w[1]),
        counted,
        times,
    }
}

/// The buckets the minute counters fill for `[since, until]`, built the
/// way `histogram_from_rollups` does: each whole minute the window holds
/// goes where its first nanosecond goes, with all its rows, and each row
/// of a partial minute goes where its own time goes.
fn counter_buckets(
    times: &[u64],
    counted: &Bitmask,
    since: u64,
    until: u64,
    width: u64,
) -> BTreeMap<u64, u64> {
    let split = logpress_store::split_window(since, until);
    let mut minutes: BTreeMap<u32, u64> = BTreeMap::new();
    let mut edge_rows: Vec<u64> = Vec::new();
    for t in counted.ones().map(|i| times[i]) {
        let minute = logpress_store::bucket_of(t);
        if split
            .interior
            .is_some_and(|(first, last)| first <= minute && minute <= last)
        {
            *minutes.entry(minute).or_insert(0) += 1;
        } else if split.edges().any(|(lo, hi)| lo <= t && t <= hi) {
            edge_rows.push(t);
        }
    }
    let mut buckets = Buckets::new(width);
    for (minute, n) in minutes {
        let at = logpress_store::bucket_start(minute);
        buckets.add(buckets.index_of(at), n).unwrap();
    }
    for t in edge_rows {
        buckets.add(buckets.index_of(t), 1).unwrap();
    }
    buckets.into_map()
}

/// A counted row's bucket is `t / w`, whichever way a histogram is filled:
/// by searching sorted timestamps, by walking unsorted ones, or by the
/// minute counters, which answer only widths that are whole minutes.
///
/// Covers three consecutive bucket edges with a nanosecond either side, at
/// the bottom, middle and top of the `u64` range; windows starting and
/// ending on every row and a nanosecond beside it; and widths from a
/// second to `u64::MAX / 2`.
#[test]
pub(super) fn every_bucketer_puts_a_row_where_t_over_w_does() {
    const SECOND: u64 = 1_000_000_000;
    let widths = [
        SECOND,
        7 * SECOND,
        60 * SECOND,
        90 * SECOND,
        300 * SECOND,
        3_600 * SECOND,
        86_400 * SECOND,
        7 * 86_400 * SECOND,
        1 << 40,
        u64::MAX / 2 / BUCKET_NANOS * BUCKET_NANOS,
        u64::MAX / 2,
    ];
    let (mut checked, mut from_minutes) = (0u64, 0u64);
    for width in widths {
        let top = u64::MAX / width;
        for anchor in [0, top / 2, top.saturating_sub(2)] {
            let mut times: Vec<u64> = (anchor..=anchor.saturating_add(2))
                .filter_map(|k| k.checked_mul(width))
                .flat_map(|edge| [edge.checked_sub(1), Some(edge), edge.checked_add(1)])
                .flatten()
                .collect();
            times.sort_unstable();
            times.dedup();
            let n = times.len();
            // Every third row uncounted, as a row a filter rejected would be.
            let mut counted = Bitmask::new(n);
            let mut counted_backwards = Bitmask::new(n);
            for i in (0..n).filter(|i| i % 3 != 1) {
                counted.set(i);
                counted_backwards.set(n - 1 - i);
            }
            let forwards = timed_block(times.clone(), counted.clone());
            let backwards = timed_block(times.iter().rev().copied().collect(), counted_backwards);
            assert!(forwards.times_sorted && !backwards.times_sorted);

            let mut ends: Vec<u64> = times
                .iter()
                .flat_map(|&t| [t.saturating_sub(1), t, t.saturating_add(1)])
                .collect();
            ends.sort_unstable();
            ends.dedup();
            for &since in &ends {
                for &until in ends.iter().filter(|&&until| until >= since) {
                    let mut want: BTreeMap<u64, u64> = BTreeMap::new();
                    for t in counted.ones().map(|i| times[i]) {
                        if since <= t && t <= until {
                            *want.entry(t / width).or_insert(0) += 1;
                        }
                    }
                    let what = format!("width {width}, [{since}, {until}]");

                    let mut sorted = Buckets::new(width);
                    let total = bucket_sorted_block(&forwards, since, until, &mut sorted).unwrap();
                    assert_eq!(sorted.into_map(), want, "sorted, {what}");
                    assert_eq!(total, want.values().sum::<u64>(), "sorted, {what}");

                    let mut unsorted = Buckets::new(width);
                    let total =
                        bucket_unsorted_block(&backwards, since, until, &mut unsorted).unwrap();
                    assert_eq!(unsorted.into_map(), want, "unsorted, {what}");
                    assert_eq!(total, want.values().sum::<u64>(), "unsorted, {what}");

                    if width.is_multiple_of(BUCKET_NANOS) {
                        let counters = counter_buckets(&times, &counted, since, until, width);
                        assert_eq!(counters, want, "counters, {what}");
                        from_minutes += 1;
                    }
                    checked += 1;
                }
            }
        }
    }
    assert!(checked > 3_000, "{checked}");
    assert!(from_minutes > 1_000, "{from_minutes}");
}

#[test]
pub(super) fn buckets_grow_at_either_end_and_keep_only_the_full_ones() {
    let mut b = Buckets::new(1_000_000_000);
    // Out of order: `--order desc` reaches the newest bucket first and
    // then grows backwards toward the oldest.
    for (index, n) in [(10u64, 3u64), (7, 1), (12, 2), (10, 4)] {
        b.add(index, n).unwrap();
    }
    assert_eq!(
        b.into_map(),
        BTreeMap::from([(7, 1), (10, 7), (12, 2)]),
        "the empty buckets between them should not be reported"
    );
    assert!(Buckets::new(1_000_000_000).into_map().is_empty());
}

#[test]
pub(super) fn a_histogram_wider_than_the_ceiling_names_a_width_that_fits() {
    let mut b = Buckets::new(1_000_000_000);
    b.add(0, 1).unwrap();
    let e = b.add(MAX_BUCKETS + 500, 1).unwrap_err().to_string();
    assert!(e.contains("--histogram"), "no width to try in: {e}");

    // Whatever it offers has to be a width the flag accepts, and one that
    // fits the span it was offered for.
    for span_s in [MAX_BUCKETS + 1, 500_000, 90_000_000, 10_000_000_000] {
        let span = span_s * 1_000_000_000;
        let w = wider_width(span);
        assert!(
            span / w <= MAX_BUCKETS,
            "{w} still needs {} buckets",
            span / w
        );
        // The width must round-trip through `format_duration` and
        // `parse_duration`, since that is what `--histogram` itself does
        // with it.
        let w_text = logpress_util::time::format_duration(w);
        assert_eq!(logpress_util::time::parse_duration(&w_text).unwrap(), w);
    }
}

#[test]
pub(super) fn a_bad_trace_id_says_what_was_wrong() {
    for bad in [
        "",
        "abc",
        "5b8efff798038103d269b633813fc60",
        "zz8efff798038103d269b633813fc60c",
    ] {
        let e = parse_trace_id(bad).unwrap_err().to_string();
        assert!(e.contains("32 hex"), "unhelpful message for {bad:?}: {e}");
    }
}

/// A `--contains` UUID or hex id that one block holds is answered from
/// that block alone: every other block is ruled out by its token filter
/// before its payload is read.
#[test]
pub(super) fn a_needle_uuid_is_answered_from_the_one_block_holding_it() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path().join("data");
    let cfg = Config::default();
    let uuid = |i: u32| format!("{i:08x}-7fb6-fbd9-4b0a-1fedccb65234");
    let lines: Vec<String> = (0..6_000u32)
        .map(|i| {
            format!(
                "shipment /api/v1/shipments/{} picked by req={:08x}ab in {}ms",
                uuid(i),
                i * 7,
                i % 97
            )
        })
        .collect();
    let log = tmp.path().join("shipments.log");
    std::fs::write(&log, format!("{}\n", lines.join("\n"))).expect("write the log");
    logpress_ingest::ingest_file(&dir, &log, "shipments", Some(500), &cfg).expect("ingest");
    let blocks = Store::open_readonly(&dir, &cfg.storage)
        .expect("open")
        .stats()
        .expect("stats")
        .blocks;
    assert!(blocks >= 10, "the test needs many blocks, got {blocks}");

    for (needle, present) in [
        (format!("/shipments/{}", uuid(2_345)), true),
        (format!("{} picked", uuid(4_321)), true),
        (format!("req={:08x}ab in", 1_234 * 7), true),
        (format!("/shipments/{}", uuid(9_999)), false),
    ] {
        let opts = QueryOpts {
            contains: Some(needle.clone()),
            limit: 100,
            ..Default::default()
        };
        let mut bodies: Vec<String> = Vec::new();
        let st = run(&dir, &cfg, &opts, |e, _| {
            bodies.push(e.body.to_string());
            Ok(true)
        })
        .expect("query");
        let want: Vec<String> = lines
            .iter()
            .filter(|l| l.contains(&needle))
            .cloned()
            .collect();
        assert_eq!(want.len(), usize::from(present), "{needle:?}");
        assert_eq!(bodies, want, "{needle:?}");
        assert_eq!(
            st.blocks_pruned_bigram + st.blocks_pruned_token,
            blocks - st.blocks_total,
            "{needle:?}"
        );
        // The block holding the needle, and at most one false positive: the
        // filter admits 1% of absent tokens.
        assert!(
            st.blocks_total <= 1 + u64::from(present),
            "{needle:?} read {} blocks",
            st.blocks_total
        );
        assert!(st.blocks_pruned_token >= blocks - 3, "{needle:?}");
    }
}

/// A store of ninety seconds of rows, one a millisecond from 22:13:20.001 to
/// 22:14:50.000, in six blocks of fifteen seconds: it begins and ends
/// mid-minute, so a window can put an edge minute's outside part on rows or
/// on nothing.
fn ninety_seconds_of_rows(tmp: &tempfile::TempDir) -> (std::path::PathBuf, Config) {
    let dir = tmp.path().join("data");
    let mut cfg = Config::default();
    // Never served from the cache, so the block counts below reflect the
    // path, not the cache's history.
    cfg.query.result_cache = false;
    let lines: Vec<String> = (0..90_000u32)
        .map(|i| {
            let level = ["INFO", "WARN", "INFO", "ERROR", "INFO"][(i % 5) as usize];
            format!("{level} request {i} handled in {}ms", i % 97)
        })
        .collect();
    let log = tmp.path().join("shop.log");
    std::fs::write(&log, format!("{}\n", lines.join("\n"))).expect("write the log");
    logpress_ingest::ingest_file(&dir, &log, "shop", Some(15_000), &cfg).expect("ingest");
    (dir, cfg)
}

/// `2023-11-14T22:13:00Z` plus `minute`, `second` and `ms`, as epoch
/// nanoseconds.
fn at_2213(minute: u64, second: u64, ms: u64) -> u64 {
    // 22:13:20 is 1_700_000_000 seconds after the epoch.
    1_700_000_000_000_000_000 - 20_000_000_000
        + minute * 60_000_000_000
        + second * 1_000_000_000
        + ms * 1_000_000
}

/// The counters answer `--group-by` and `--histogram` exactly as a full
/// scan does.
///
/// The scan-only reference is forced without touching the environment: a
/// group-by combined with a histogram is refused by both counter paths, as
/// is a histogram combined with a group-by on templates.
#[test]
pub(super) fn an_edge_minute_with_nothing_beside_the_window_reads_no_block() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (dir, cfg) = ninety_seconds_of_rows(&tmp);
    let run_opts = |opts: &QueryOpts| run(&dir, &cfg, opts, |_, _| Ok(true)).expect("query");

    // (what, since, until, blocks the counted group-by reads, or `None` where
    // the counters decline the window)
    let windows: [(&str, u64, u64, Option<u64>); 5] = [
        (
            "both edge minutes empty beside the window",
            at_2213(0, 20, 0),
            at_2213(1, 55, 0),
            Some(0),
        ),
        (
            "the store's first and last rows exactly",
            at_2213(0, 20, 1),
            at_2213(1, 50, 0),
            Some(0),
        ),
        (
            // Rows before since in its minute: that minute is walked, and only
            // the one block holding 22:13:52 onwards is read for it.
            "rows beside the window before since",
            at_2213(0, 52, 0),
            at_2213(1, 55, 0),
            Some(1),
        ),
        (
            "rows beside the window after until",
            at_2213(0, 20, 0),
            at_2213(1, 10, 0),
            Some(2),
        ),
        (
            // One millisecond inside each end: both edge minutes have a row
            // beside the window, and walking them costs more than a scan.
            "a row a millisecond beside each end",
            at_2213(0, 20, 2),
            at_2213(1, 49, 999),
            None,
        ),
    ];
    for (what, since, until, reads) in windows {
        for axis in [GroupBy::Severity, GroupBy::Service] {
            let counted = run_opts(&QueryOpts {
                since: Some(since),
                until: Some(until),
                group_by: Some(axis),
                limit: 0,
                ..Default::default()
            });
            let scanned = run_opts(&QueryOpts {
                since: Some(since),
                until: Some(until),
                group_by: Some(axis),
                bucket_ns: Some(1_000_000_000),
                limit: 0,
                ..Default::default()
            });
            assert!(
                !scanned.groups_from_counters,
                "{what}: the reference used the counters"
            );
            assert_eq!(counted.groups, scanned.groups, "{what}, {axis:?}");
            assert_eq!(
                counted.events_matched, scanned.events_matched,
                "{what}, {axis:?}"
            );
            assert_eq!(
                counted.groups_from_counters,
                reads.is_some(),
                "{what}, {axis:?}: decoded {}",
                counted.blocks_decoded
            );
            if let Some(n) = reads {
                assert_eq!(counted.blocks_decoded, n, "{what}, {axis:?}");
            }
        }
    }
    // Every row once, in the window that holds them all.
    let all = run_opts(&QueryOpts {
        since: Some(at_2213(0, 20, 0)),
        until: Some(at_2213(1, 55, 0)),
        group_by: Some(GroupBy::Service),
        limit: 0,
        ..Default::default()
    });
    assert_eq!(all.events_matched, 90_000);

    // A histogram from a minute's start: the far edge minute is answered whole
    // when nothing lies after `until` in it, and walked when something does.
    let minute = 60_000_000_000;
    for (what, until, reads) in [
        ("nothing after until", at_2213(1, 55, 0), 0u64),
        ("rows after until", at_2213(1, 10, 0), 2),
    ] {
        let since = at_2213(0, 0, 0);
        let counted = run_opts(&QueryOpts {
            since: Some(since),
            until: Some(until),
            bucket_ns: Some(minute),
            limit: 0,
            ..Default::default()
        });
        let scanned = run_opts(&QueryOpts {
            since: Some(since),
            until: Some(until),
            bucket_ns: Some(minute),
            group_by: Some(GroupBy::Template),
            limit: 0,
            ..Default::default()
        });
        assert!(counted.histogram_from_counters, "{what}");
        assert!(
            !scanned.histogram_from_counters,
            "{what}: the reference used the counters"
        );
        assert_eq!(counted.buckets, scanned.buckets, "{what}");
        assert_eq!(counted.events_matched, scanned.events_matched, "{what}");
        assert_eq!(counted.blocks_decoded, reads, "{what}");
    }
}

/// Histogram buckets sit on the clock whatever `since` is: each is
/// labelled by its aligned start, the first and last clipped to the
/// window, and the counters answer every whole-minute width on that grid
/// exactly as a scan does. A width under a minute is the scan's own, on
/// the same grid.
#[test]
pub(super) fn a_histogram_is_bucketed_on_the_clock_whatever_since_is() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (dir, cfg) = ninety_seconds_of_rows(&tmp);
    let run_opts = |opts: &QueryOpts| run(&dir, &cfg, opts, |_, _| Ok(true)).expect("query");
    let second = 1_000_000_000u64;
    let minute = 60 * second;
    // 22:13 is epoch minute 28,333,333, which is a multiple of seven: a 7m
    // bucket starts there, and a 5m one three minutes earlier.
    let at_2210 = at_2213(0, 0, 0) - 3 * minute;

    // (since, until, blocks the counted path reads, [(width, counted, the
    // buckets as (start, rows))])
    type Widths = Vec<(u64, bool, Vec<(u64, u64)>)>;
    let windows: [(u64, u64, u64, Widths); 2] = [
        (
            // From 22:13:52, which a row before it shares a minute with, to
            // past the last row: the first minute is walked, the last is whole.
            at_2213(0, 52, 0),
            at_2213(1, 55, 0),
            1,
            vec![
                (
                    30 * second,
                    false,
                    vec![
                        (at_2213(0, 30, 0), 8_000),
                        (at_2213(1, 0, 0), 30_000),
                        (at_2213(1, 30, 0), 20_001),
                    ],
                ),
                (
                    minute,
                    true,
                    vec![(at_2213(0, 0, 0), 8_000), (at_2213(1, 0, 0), 50_001)],
                ),
                (5 * minute, true, vec![(at_2210, 58_001)]),
                (7 * minute, true, vec![(at_2213(0, 0, 0), 58_001)]),
            ],
        ),
        (
            // From before the first row, mid-minute, to 22:14:10: the first
            // minute is whole, the last is walked.
            at_2213(0, 20, 0),
            at_2213(1, 10, 0),
            2,
            vec![
                (
                    minute,
                    true,
                    vec![(at_2213(0, 0, 0), 39_999), (at_2213(1, 0, 0), 10_001)],
                ),
                (5 * minute, true, vec![(at_2210, 50_000)]),
            ],
        ),
    ];
    for (since, until, reads, widths) in windows {
        for (width, from_counters, want) in widths {
            let what = format!("[{since}, {until}] at {width} ns");
            let counted = run_opts(&QueryOpts {
                since: Some(since),
                until: Some(until),
                bucket_ns: Some(width),
                limit: 0,
                ..Default::default()
            });
            let scanned = run_opts(&QueryOpts {
                since: Some(since),
                until: Some(until),
                bucket_ns: Some(width),
                group_by: Some(GroupBy::Template),
                limit: 0,
                ..Default::default()
            });
            assert!(
                !scanned.histogram_from_counters,
                "{what}: the reference used the counters"
            );
            assert_eq!(counted.histogram_from_counters, from_counters, "{what}");
            assert_eq!(counted.buckets, scanned.buckets, "{what}");
            let got: Vec<(u64, u64)> = counted
                .buckets
                .iter()
                .map(|(k, n)| (k * counted.bucket_ns, *n))
                .collect();
            assert_eq!(got, want, "{what}");
            if from_counters {
                assert_eq!(counted.blocks_decoded, reads, "{what}");
            }
        }
    }
}
