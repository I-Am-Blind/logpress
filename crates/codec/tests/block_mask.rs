//! The bit per row the decoder hands back for the rows it counted but did not
//! build, against the descriptions of the same rows.
//!
//! A time histogram needs to know how many rows matched and when, not what they
//! said, so the decoder reports the counted rows twice: as
//! `matched_unmaterialised`, one twenty-four byte description each, and as
//! `counted`, one bit each. The second is what an aggregate should read (32
//! KiB for a full block against 6 MiB), and it is only safe to read if the
//! two describe exactly the same rows.
//!
//! That is the whole hazard of this shape. A mask that is off by one row
//! produces a total that looks entirely plausible and is wrong, which is the
//! failure `a_histogram_counts_everything_it_matched_not_everything_it_built`
//! was written for. So every test here compares the mask against the list, and
//! both against a decode that built every row.
//!
//! A row can also be in neither. A `contains` cannot be tested against a body
//! the block does not hold whole (a stacked body's frames are in the side
//! table, a `Body::Other` is bytes only the caller can render), and a row the
//! filter could not judge is built for the caller instead of counted here. The
//! tests at the end of the file are that third case. Such a row gets no mask
//! bit, because a bit there is a row charted without matching.

use logpress_codec::bitmask::Bitmask;
use logpress_codec::block::*;
use logpress_codec::column::GlobalDict;
use logpress_codec::drain::Miner;
use logpress_codec::event::{Body, Event};
use logpress_codec::keys::KeyDict;

const BASE: u64 = 1_700_000_000_000_000_000;

fn ev(ts: u64, sev: i32, body: &str) -> Event {
    Event {
        time_unix_nano: ts,
        observed_time_unix_nano: ts,
        severity_number: sev,
        body: Body::Text(body.into()),
        ..Default::default()
    }
}

fn seal(events: &[Event]) -> (SealedBlock, Miner, KeyDict) {
    let mut miner = Miner::default();
    let mut keys = KeyDict::new();
    let mut b = BlockBuilder::new(BlockConfig::default());
    assert_eq!(b.intern_resource(b"service.name=api", "api"), 0);
    assert_eq!(b.intern_scope(b"scope"), 0);
    for e in events {
        b.push(e, &mut miner, &mut keys).expect("push");
    }
    let sealed = b
        .seal(&ZDicts::default(), &GlobalDict::default())
        .expect("seal");
    (sealed, miner, keys)
}

fn decode_measured(
    sealed: &SealedBlock,
    miner: &Miner,
    keys: &KeyDict,
    filter: &RowFilter,
) -> (DecodedBlock, DecodeStats) {
    // The block's own frames, so a stacked body renders as the whole thing it
    // was stored as, not as a header alone.
    let stacks: std::collections::BTreeMap<u64, String> = sealed.stacks.iter().cloned().collect();
    decode_block_filtered(
        &sealed.payload,
        miner,
        &stacks,
        keys,
        &ZDicts::default(),
        &GlobalDict::default(),
        filter,
    )
    .expect("decode")
}

fn decode(sealed: &SealedBlock, miner: &Miner, keys: &KeyDict, filter: &RowFilter) -> DecodedBlock {
    decode_measured(sealed, miner, keys, filter).0
}

/// A filter that counts everything past `limit` and describes what it counted.
fn counting(limit: usize, details: bool) -> RowFilter<'static> {
    RowFilter {
        materialise_limit: Some(limit),
        row_details: details,
        ..Default::default()
    }
}

/// The same, but the page comes from the end of the block: what `--order desc`
/// asks for.
fn from_the_end(limit: usize, details: bool) -> RowFilter<'static> {
    RowFilter {
        materialise_last: true,
        ..counting(limit, details)
    }
}

/// Only rows at ERROR or above, which a page from either end has to respect.
fn severe(filter: RowFilter<'_>) -> RowFilter<'_> {
    RowFilter {
        min_severity: Some(17),
        ..filter
    }
}

/// Every timestamp the block holds, in stored order, taken the expensive way:
/// decoded with no filter, so every row is built.
fn every_timestamp(sealed: &SealedBlock, miner: &Miner, keys: &KeyDict) -> Vec<u64> {
    let d = decode(sealed, miner, keys, &RowFilter::default());
    d.events.iter().map(|e| e.time_unix_nano).collect()
}

/// The mask and the descriptions have to agree, and between them they have to
/// account for the whole block. Checked at several page sizes, because the
/// boundary between built and counted is where a row goes missing.
#[test]
fn the_mask_marks_exactly_the_rows_the_descriptions_do() {
    let events: Vec<Event> = (0..500)
        .map(|i| {
            let sev = if i % 10 == 0 { 17 } else { 9 };
            ev(BASE + i * 1_000_000, sev, &format!("task {i} done"))
        })
        .collect();
    let (sealed, miner, keys) = seal(&events);
    let all = every_timestamp(&sealed, &miner, &keys);

    for limit in [0usize, 1, 7, 250, 500, 1000] {
        let d = decode(&sealed, &miner, &keys, &counting(limit, true));

        let by_mask: Vec<u64> = d.counted.ones().map(|i| d.times[i]).collect();
        let by_list: Vec<u64> = d
            .matched_unmaterialised
            .iter()
            .map(|m| m.time_unix_nano)
            .collect();
        assert_eq!(
            by_mask, by_list,
            "limit {limit}: the mask and the list disagree"
        );

        let mut seen: Vec<u64> = d.events.iter().map(|e| e.time_unix_nano).collect();
        seen.extend(&by_mask);
        seen.sort_unstable();
        assert_eq!(
            seen, all,
            "limit {limit}: built plus counted is not the whole block"
        );
    }
}

/// Turning the descriptions off must change what is said about the counted
/// rows and not which rows they are. An aggregate that only buckets by time
/// reads the mask, and it has to be the same mask either way.
#[test]
fn dropping_the_descriptions_leaves_the_mask_alone() {
    let events: Vec<Event> = (0..400)
        .map(|i| {
            ev(
                BASE + i * 1_000_000,
                9,
                &format!("handled {} in {}ms", i, i % 13),
            )
        })
        .collect();
    let (sealed, miner, keys) = seal(&events);

    for limit in [0usize, 3, 399] {
        let with = decode(&sealed, &miner, &keys, &counting(limit, true));
        let without = decode(&sealed, &miner, &keys, &counting(limit, false));
        assert_eq!(
            with.counted, without.counted,
            "limit {limit}: the mask changed"
        );
        assert!(
            without.matched_unmaterialised.is_empty(),
            "descriptions were built anyway"
        );
        assert_eq!(with.times, without.times);
    }
}

/// A REPEAT row carries its own timestamp, so it needs its own bit.
///
/// This is why the mask is indexed by stored row and not by live row: five
/// thousand identical lines are one live row and five thousand stored ones, and
/// a mask over live rows would count the burst once.
#[test]
fn a_burst_of_repeats_gets_one_bit_each() {
    let events: Vec<Event> = (0..5_000)
        .map(|i| ev(BASE + i * 1_000_000, 17, "disk quota exceeded"))
        .collect();
    let (sealed, miner, keys) = seal(&events);

    let d = decode(&sealed, &miner, &keys, &counting(0, false));
    assert_eq!(d.counted.len(), 5_000, "the mask is one bit per stored row");
    assert_eq!(
        d.counted.count(),
        5_000,
        "a repeated row is still a matching row"
    );
    assert_eq!(d.times.len(), 5_000);
}

/// Rows the filter rejected must have no bit, and neither must their repeats:
/// a repeat inherits its predecessor's verdict.
#[test]
fn a_rejected_row_and_its_repeats_are_not_counted() {
    let mut events = Vec::new();
    for i in 0..100u64 {
        // Runs of three identical lines, so most rows are stored as repeats.
        let sev = if i % 2 == 0 { 17 } else { 9 };
        for _ in 0..3 {
            events.push(ev(
                BASE + events.len() as u64 * 1_000_000,
                sev,
                "quota exceeded",
            ));
        }
    }
    let (sealed, miner, keys) = seal(&events);

    let filter = RowFilter {
        min_severity: Some(17),
        ..counting(0, true)
    };
    let d = decode(&sealed, &miner, &keys, &filter);
    assert_eq!(
        d.counted.count(),
        150,
        "half the runs match, and every row of them"
    );
    assert_eq!(d.matched_unmaterialised.len(), 150);
    for m in &d.matched_unmaterialised {
        assert_eq!(m.severity_number, 17, "a row below the floor was counted");
    }
}

/// The timestamps come back with the block, and they are the ones the built
/// rows carry. The decoder builds them for every block either way, so a caller
/// reading them should never have to keep a copy of its own.
#[test]
fn the_timestamps_come_back_and_match_the_built_rows() {
    let events: Vec<Event> = (0..300)
        .map(|i| ev(BASE + i * 7_000_000, 9, &format!("step {i}")))
        .collect();
    let (sealed, miner, keys) = seal(&events);

    let d = decode(&sealed, &miner, &keys, &RowFilter::default());
    let built: Vec<u64> = d.events.iter().map(|e| e.time_unix_nano).collect();
    assert_eq!(d.times, built);
    assert!(d.times_sorted, "these went in in order");
}

/// Out-of-order arrival is permitted (OTLP batches need not be monotonic),
/// and a block holding it has to say so, or a reader that assumes sorted
/// timestamps will count the wrong rows.
#[test]
fn a_block_that_went_backwards_says_so() {
    let mut events: Vec<Event> = (0..200)
        .map(|i| ev(BASE + i * 1_000_000, 9, &format!("step {i}")))
        .collect();
    events.swap(40, 160);
    let (sealed, miner, keys) = seal(&events);

    let d = decode(&sealed, &miner, &keys, &RowFilter::default());
    assert!(
        !d.times_sorted,
        "a swapped pair of timestamps went unnoticed"
    );
    // Whatever order they are in, they are the ones that went in.
    let built: Vec<u64> = d.events.iter().map(|e| e.time_unix_nano).collect();
    assert_eq!(d.times, built);
}

/// A page taken from the end of the block is the *last* rows that passed.
///
/// `--order desc` shows the newest rows, and inside a block those are the last
/// ones. A cap that always kept the first rows would give a descending query
/// the oldest rows of the newest block (large timestamps, just not the
/// largest), which is exactly the kind of wrong answer that reads as right.
///
/// Checked at every page size against the whole block, so the boundary between
/// built and counted is exercised from both ends.
#[test]
fn a_page_from_the_end_holds_the_last_rows_that_passed() {
    let events: Vec<Event> = (0..500)
        .map(|i| {
            let sev = if i % 10 == 0 { 17 } else { 9 };
            ev(BASE + i * 1_000_000, sev, &format!("task {i} done"))
        })
        .collect();
    let (sealed, miner, keys) = seal(&events);
    let all = every_timestamp(&sealed, &miner, &keys);

    for limit in [1usize, 7, 250, 500, 1000] {
        let d = decode(&sealed, &miner, &keys, &from_the_end(limit, true));

        let built: Vec<u64> = d.events.iter().map(|e| e.time_unix_nano).collect();
        let want: Vec<u64> = all[all.len().saturating_sub(limit)..].to_vec();
        assert_eq!(built, want, "limit {limit}: the wrong end of the block");

        let by_mask: Vec<u64> = d.counted.ones().map(|i| d.times[i]).collect();
        let by_list: Vec<u64> = d
            .matched_unmaterialised
            .iter()
            .map(|m| m.time_unix_nano)
            .collect();
        assert_eq!(
            by_mask, by_list,
            "limit {limit}: the mask and the list disagree"
        );

        let mut seen = built;
        seen.extend(&by_mask);
        seen.sort_unstable();
        assert_eq!(
            seen, all,
            "limit {limit}: built plus counted is not the whole block"
        );
    }
}

/// A page from the end can start on a REPEAT, whose body lives in a row the
/// page does not show.
///
/// This is the case the whole two-walk shape exists for. Runs of identical
/// lines are stored as one row and a string of REPEATs, so the last few rows of
/// a block are usually repeats, and a repeat is reconstructed by cloning the
/// row it repeats, which a page starting mid-run has not built. The decoder
/// builds that row as an anchor and drops it, so the page is the rows asked for
/// and nothing else.
#[test]
fn a_page_starting_on_a_repeat_still_has_a_body() {
    // Runs of seven, so every page size below one hundred starts mid-run.
    let events: Vec<Event> = (0..700)
        .map(|i| {
            ev(
                BASE + i * 1_000_000,
                9,
                &format!("worker {} took a task", i / 7),
            )
        })
        .collect();
    let (sealed, miner, keys) = seal(&events);
    let full = decode(&sealed, &miner, &keys, &RowFilter::default());
    let bodies: Vec<String> = full
        .events
        .iter()
        .map(|e| match &e.body {
            Body::Text(s) => s.clone(),
            other => panic!("unexpected body {other:?}"),
        })
        .collect();

    for limit in [1usize, 3, 6, 7, 8, 50, 699, 700] {
        let d = decode(&sealed, &miner, &keys, &from_the_end(limit, false));
        assert_eq!(d.events.len(), limit.min(700), "limit {limit}: wrong page");

        let got: Vec<String> = d
            .events
            .iter()
            .map(|e| match &e.body {
                Body::Text(s) => s.clone(),
                other => panic!("unexpected body {other:?}"),
            })
            .collect();
        assert_eq!(
            got,
            bodies[bodies.len() - limit.min(700)..],
            "limit {limit}: a repeated body did not survive the anchor"
        );

        let times: Vec<u64> = d.events.iter().map(|e| e.time_unix_nano).collect();
        assert_eq!(
            times,
            full.events[full.events.len() - limit.min(700)..]
                .iter()
                .map(|e| e.time_unix_nano)
                .collect::<Vec<_>>(),
            "limit {limit}: the page carries the wrong timestamps"
        );

        // The anchor is built and not shown, so it must still be counted.
        assert_eq!(
            d.counted.count() + d.events.len() as u64,
            700,
            "limit {limit}: a row was neither shown nor counted"
        );
    }
}

/// Which end the page comes from must not change what the block counted.
///
/// The counts are the answer a histogram gives; the page is a handful of rows
/// beside it. If taking the page from the other end moved a count, `--order
/// desc` would quietly report a different total than `--order asc` over the
/// same range.
#[test]
fn the_end_the_page_comes_from_does_not_change_the_count() {
    let mut events = Vec::new();
    for i in 0..120u64 {
        // Runs of five, and half of them below the severity floor, so repeats
        // are both counted and rejected.
        let sev = if i % 2 == 0 { 17 } else { 9 };
        for _ in 0..5 {
            events.push(ev(
                BASE + events.len() as u64 * 1_000_000,
                sev,
                "quota exceeded",
            ));
        }
    }
    let (sealed, miner, keys) = seal(&events);

    for limit in [0usize, 1, 4, 5, 6, 299, 300, 301, 600] {
        for details in [false, true] {
            let head = decode(&sealed, &miner, &keys, &severe(counting(limit, details)));
            let tail = decode(
                &sealed,
                &miner,
                &keys,
                &severe(from_the_end(limit, details)),
            );
            assert_eq!(
                head.counted.count() + head.events.len() as u64,
                tail.counted.count() + tail.events.len() as u64,
                "limit {limit}, details {details}: the two ends matched different rows"
            );
            assert_eq!(
                tail.counted.count() + tail.events.len() as u64,
                300,
                "limit {limit}, details {details}: half the runs match, and every row of them"
            );
            for m in &tail.matched_unmaterialised {
                assert_eq!(m.severity_number, 17, "a row below the floor was counted");
            }
            for e in &tail.events {
                assert_eq!(e.severity_number, 17, "a row below the floor was built");
            }
        }
    }
}

/// The same filter, told which rows the caller is going to keep.
fn within(filter: RowFilter<'_>, since: u64, until: u64) -> RowFilter<'_> {
    RowFilter {
        window: Some(TimeWindow { since, until }),
        ..filter
    }
}

/// Every row a full decode returns, as `(timestamp, body)` in stored order.
fn every_row(sealed: &SealedBlock, miner: &Miner, keys: &KeyDict) -> Vec<(u64, String)> {
    rows_of(&decode(sealed, miner, keys, &RowFilter::default()))
}

/// The rows a decode built, in the same shape, so a page can be compared with
/// the block it came out of.
fn rows_of(d: &DecodedBlock) -> Vec<(u64, String)> {
    d.events
        .iter()
        .map(|e| {
            let body = match &e.body {
                Body::Text(s) => s.clone(),
                other => panic!("unexpected body {other:?}"),
            };
            (e.time_unix_nano, body)
        })
        .collect()
}

/// What a caller counting this block would arrive at: every matching row the
/// window holds, whether the decoder built it or only counted it.
fn matched_in(d: &DecodedBlock, since: u64, until: u64) -> usize {
    let held = |t: u64| (since..=until).contains(&t);
    let built = d.events.iter().filter(|e| held(e.time_unix_nano)).count();
    built + d.counted.ones().filter(|i| held(d.times[*i])).count()
}

/// A time window that lands inside the block must fill the page from inside it.
///
/// The cap picks which matching rows are worth building. Picked by content
/// alone, they would be the block's first `limit` matching rows, every one of
/// them outside the window, and the caller would drop all of them afterwards:
/// the count right and the page empty.
#[test]
fn a_window_inside_the_block_fills_the_page_from_inside_it() {
    let events: Vec<Event> = (0..500)
        .map(|i| ev(BASE + i * 1_000_000, 9, &format!("task {i} done")))
        .collect();
    let (sealed, miner, keys) = seal(&events);
    let all = every_row(&sealed, &miner, &keys);

    // Rows 200 to 299, so the window cuts the block at both ends and the page
    // can be wrong by starting too early or by running on too long.
    let (since, until) = (BASE + 200_000_000, BASE + 299_000_000);
    let inside: Vec<(u64, String)> = all
        .iter()
        .filter(|(t, _)| (since..=until).contains(t))
        .cloned()
        .collect();
    assert_eq!(
        inside.len(),
        100,
        "the window has to cut the block for this to test anything"
    );

    for limit in [1usize, 5, 99, 100, 101, 500] {
        for from_end in [false, true] {
            let base = if from_end {
                from_the_end(limit, true)
            } else {
                counting(limit, true)
            };
            let d = decode(&sealed, &miner, &keys, &within(base, since, until));
            let want = if from_end {
                &inside[inside.len().saturating_sub(limit)..]
            } else {
                &inside[..limit.min(inside.len())]
            };
            assert_eq!(
                rows_of(&d),
                want,
                "limit {limit}, from the end {from_end}: the page is not inside the window"
            );
            assert_eq!(
                d.counted.count() as usize + d.events.len(),
                500,
                "limit {limit}, from the end {from_end}: a row was neither shown nor counted"
            );
            assert_eq!(
                matched_in(&d, since, until),
                inside.len(),
                "limit {limit}, from the end {from_end}: the window moved the count"
            );
        }
    }
}

/// A window can start in the middle of a run of REPEATs, whose body lives in a
/// row the window does not hold.
///
/// This is the case the whole shape turns on. A repeat is stored as its
/// predecessor plus a timestamp and is rebuilt by cloning it, so a page that
/// starts mid-run has nothing to clone from, and a window is free to start
/// mid-run, because a repeat's own timestamp is the only thing about it that
/// differs. The decoder builds the head of the run as an anchor and drops it.
#[test]
fn a_window_starting_mid_run_still_has_a_body() {
    // Runs of seven, and a window from row 101 to row 402: both ends land three
    // rows into a run.
    let events: Vec<Event> = (0..700)
        .map(|i| {
            ev(
                BASE + i * 1_000_000,
                9,
                &format!("worker {} took a task", i / 7),
            )
        })
        .collect();
    let (sealed, miner, keys) = seal(&events);
    let all = every_row(&sealed, &miner, &keys);

    let (since, until) = (BASE + 101_000_000, BASE + 402_000_000);
    let inside: Vec<(u64, String)> = all
        .iter()
        .filter(|(t, _)| (since..=until).contains(t))
        .cloned()
        .collect();
    assert_eq!(inside.len(), 302);

    for limit in [1usize, 3, 6, 7, 8, 50, 301, 302, 303, 700] {
        for from_end in [false, true] {
            let base = if from_end {
                from_the_end(limit, false)
            } else {
                counting(limit, false)
            };
            let d = decode(&sealed, &miner, &keys, &within(base, since, until));
            let want = if from_end {
                &inside[inside.len().saturating_sub(limit)..]
            } else {
                &inside[..limit.min(inside.len())]
            };
            assert_eq!(
                rows_of(&d),
                want,
                "limit {limit}, from the end {from_end}: a repeated body did not survive the anchor"
            );
            assert_eq!(
                d.counted.count() as usize + d.events.len(),
                700,
                "limit {limit}, from the end {from_end}: the anchor was shown or lost"
            );
            assert_eq!(
                matched_in(&d, since, until),
                inside.len(),
                "limit {limit}, from the end {from_end}: the window moved the count"
            );
        }
    }
}

/// A window the block sits entirely inside must cost nothing and change
/// nothing.
///
/// Almost every query carries a `--since`, and almost none of them cut a block.
/// The decoder drops a window that holds every row it has, so those queries
/// take the single walk an unwindowed query takes. Pinned here by comparing
/// against the same decode with no window at all.
#[test]
fn a_window_around_the_whole_block_changes_nothing() {
    let events: Vec<Event> = (0..400)
        .map(|i| {
            let sev = if i % 10 == 0 { 17 } else { 9 };
            ev(BASE + i * 1_000_000, sev, &format!("step {} ran", i / 4))
        })
        .collect();
    let (sealed, miner, keys) = seal(&events);
    let all = every_timestamp(&sealed, &miner, &keys);
    let (first, last) = (all[0], all[all.len() - 1]);

    for limit in [0usize, 1, 7, 300, 400] {
        for from_end in [false, true] {
            let base = if from_end {
                from_the_end(limit, true)
            } else {
                counting(limit, true)
            };
            let plain = decode(&sealed, &miner, &keys, &severe(base));
            for (name, since, until) in [
                ("unbounded", 0, u64::MAX),
                ("exactly the block", first, last),
            ] {
                let held = decode(&sealed, &miner, &keys, &within(severe(base), since, until));
                assert_eq!(
                    rows_of(&held),
                    rows_of(&plain),
                    "{name}, limit {limit}, from the end {from_end}: the page moved"
                );
                assert_eq!(
                    held.counted, plain.counted,
                    "{name}, limit {limit}, from the end {from_end}: the mask moved"
                );
                assert_eq!(
                    held.matched_unmaterialised, plain.matched_unmaterialised,
                    "{name}, limit {limit}, from the end {from_end}: the descriptions moved"
                );
            }
        }
    }
}

/// A block that arrived out of order has its in-window rows scattered through
/// it, and the head of a run can sit outside a window its repeats are inside.
///
/// OTLP does not promise ordered batches, so "the rows before the window" is
/// not a prefix and one anchor per block is not enough. Here every run's head
/// is a year in the future and its repeats are not, so every run the page
/// touches needs an anchor of its own. A body cloned from the wrong run is
/// exactly the failure this is looking for, so each run says something
/// different.
#[test]
fn a_backwards_block_with_a_window_still_pages_from_inside_it() {
    let mut events = Vec::new();
    for run in 0..50u64 {
        for row in 0..4u64 {
            // The head of the run is dated a year on; the three repeats are
            // where the run really belongs.
            let t = if row == 0 {
                BASE + 31_536_000_000_000_000 + run * 1_000_000
            } else {
                BASE + run * 10_000_000 + row * 1_000_000
            };
            events.push(ev(t, 9, &format!("worker {run} busy")));
        }
    }
    let (sealed, miner, keys) = seal(&events);
    let all = every_row(&sealed, &miner, &keys);
    assert!(
        !decode(&sealed, &miner, &keys, &RowFilter::default()).times_sorted,
        "this block is supposed to go backwards"
    );

    // Every repeat, and no run head.
    let (since, until) = (BASE, BASE + 1_000_000_000);
    let inside: Vec<(u64, String)> = all
        .iter()
        .filter(|(t, _)| (since..=until).contains(t))
        .cloned()
        .collect();
    assert_eq!(inside.len(), 150);

    for limit in [1usize, 2, 5, 149, 150, 151] {
        for from_end in [false, true] {
            let base = if from_end {
                from_the_end(limit, false)
            } else {
                counting(limit, false)
            };
            let d = decode(&sealed, &miner, &keys, &within(base, since, until));
            let want = if from_end {
                &inside[inside.len().saturating_sub(limit)..]
            } else {
                &inside[..limit.min(inside.len())]
            };
            assert_eq!(
                rows_of(&d),
                want,
                "limit {limit}, from the end {from_end}: a run was cloned from the wrong head"
            );
            assert_eq!(
                d.counted.count() as usize + d.events.len(),
                200,
                "limit {limit}, from the end {from_end}: an anchor was shown or lost"
            );
            assert_eq!(
                matched_in(&d, since, until),
                inside.len(),
                "limit {limit}, from the end {from_end}: the window moved the count"
            );
        }
    }
}

/// A counted REPEAT is described by the row it repeats, whichever list that
/// row went into.
///
/// The built rows are not always a prefix of the block: a page taken from its
/// end, or chosen from inside a window, interleaves built rows with counted
/// ones. So "the last row described" is not "the row before this one", and
/// reading a repeat's identity off the last description would put it in
/// another run's template group, or, when nothing has been described yet, in
/// no group at all, which `--group-by template` reports as "(not templated)".
///
/// A cap of zero describes every matching row and builds none, so it is the
/// reference: every other page must describe those same rows, minus the ones
/// it built.
#[test]
fn a_counted_repeat_is_described_by_the_row_it_repeats() {
    // Runs of four. Each run says one of three different things, so a
    // description taken from the wrong row names the wrong template, and the
    // severity moves with it.
    let events: Vec<Event> = (0..400)
        .map(|i| {
            let run = i / 4;
            let (sev, body) = match run % 3 {
                0 => (17, "disk quota exceeded"),
                1 => (13, "connection reset by peer"),
                _ => (9, "worker finished the batch it was given"),
            };
            ev(BASE + i * 1_000_000, sev, body)
        })
        .collect();
    let (sealed, miner, keys) = seal(&events);

    let reference = decode(&sealed, &miner, &keys, &counting(0, true)).matched_unmaterialised;
    assert_eq!(reference.len(), 400, "a cap of zero describes every row");
    assert!(
        reference.iter().all(|m| m.template_id.is_some()),
        "every row here is templated, so the reference itself is wrong"
    );

    let windows = [
        (0, u64::MAX),
        // Rows 101 to 302, both ends three rows into a run.
        (BASE + 101_000_000, BASE + 302_000_000),
    ];
    for (since, until) in windows {
        for limit in [1usize, 2, 3, 4, 5, 7, 200, 400] {
            for from_end in [false, true] {
                let base = if from_end {
                    from_the_end(limit, true)
                } else {
                    counting(limit, true)
                };
                let d = decode(&sealed, &miner, &keys, &within(base, since, until));
                let built: Vec<u64> = d.events.iter().map(|e| e.time_unix_nano).collect();
                let want: Vec<MatchedRow> = reference
                    .iter()
                    .filter(|m| !built.contains(&m.time_unix_nano))
                    .copied()
                    .collect();
                assert_eq!(
                    d.matched_unmaterialised, want,
                    "window {since}, limit {limit}, from the end {from_end}: \
                     a counted row was described by another run"
                );
            }
        }
    }
}

/// One event, on the resource at index `res` of the block's table.
fn ev_on(res: u32, ts: u64, sev: i32, body: &str) -> Event {
    Event {
        resource: res,
        ..ev(ts, sev, body)
    }
}

/// Seal a block whose rows name several hosts, so a resource set has something
/// to reject. Entry `i` of the block's resource table is `hosts[i]`.
fn seal_hosts(events: &[Event], hosts: &[&str]) -> (SealedBlock, Miner, KeyDict) {
    let mut miner = Miner::default();
    let mut keys = KeyDict::new();
    let mut b = BlockBuilder::new(BlockConfig::default());
    for (i, host) in hosts.iter().enumerate() {
        let blob = format!("service.name=api\x01host.name={host}");
        assert_eq!(b.intern_resource(blob.as_bytes(), "api"), i as u32);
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

/// The same filter, told which of the block's resources the caller keeps.
fn on_resources<'a>(filter: RowFilter<'a>, kept: &'a Bitmask) -> RowFilter<'a> {
    RowFilter {
        resources: Some(kept),
        ..filter
    }
}

/// A mask over a resource table of `n` entries, holding the ones listed.
fn resource_set(n: usize, kept: &[u32]) -> Bitmask {
    let mut mask = Bitmask::new(n);
    for i in kept {
        mask.set(*i as usize);
    }
    mask
}

/// A resource set decides what matched, so a row on another host is neither
/// built nor counted, and the page is filled from the rows that are left.
///
/// This is why the filter has to run before the page is chosen, not after:
/// applied after the decoder has chosen which rows to build, `--host` would
/// prune a page of rows another host wrote to nothing and never refill it:
/// three hosts grouped inside one block would return an empty page for rows
/// the same query counted.
#[test]
fn a_resource_set_pages_from_the_rows_it_holds() {
    // Grouped: every row of one host, then the next. It is the shape a
    // collector's reseal produces, and the one that empties the page.
    let events: Vec<Event> = (0..300u64)
        .map(|i| {
            ev_on(
                (i / 100) as u32,
                BASE + i * 1_000_000,
                9,
                &format!("task {i}"),
            )
        })
        .collect();
    let (sealed, miner, keys) = seal_hosts(&events, &["web-01", "web-02", "web-03"]);
    let all = every_row(&sealed, &miner, &keys);

    for host in 0..3u32 {
        let kept = resource_set(3, &[host]);
        let mine: Vec<(u64, String)> = all[host as usize * 100..(host as usize + 1) * 100].to_vec();
        for limit in [1usize, 5, 99, 100, 101, 300] {
            for from_end in [false, true] {
                let base = if from_end {
                    from_the_end(limit, true)
                } else {
                    counting(limit, true)
                };
                let d = decode(&sealed, &miner, &keys, &on_resources(base, &kept));
                let want = if from_end {
                    &mine[mine.len().saturating_sub(limit)..]
                } else {
                    &mine[..limit.min(mine.len())]
                };
                assert_eq!(
                    rows_of(&d),
                    want,
                    "host {host}, limit {limit}, from the end {from_end}: \
                     the page is not this host's rows"
                );
                assert_eq!(
                    d.counted.count() as usize + d.events.len(),
                    mine.len(),
                    "host {host}, limit {limit}, from the end {from_end}: \
                     another host's row was counted, or one of this host's was lost"
                );
                assert!(
                    d.matched_unmaterialised.iter().all(|m| m.resource == host),
                    "host {host}, limit {limit}, from the end {from_end}: \
                     another host's row was described"
                );
            }
        }
    }
}

/// A REPEAT names the resource of the row it repeats, which is what lets the
/// resource be judged here at all.
///
/// [`Event::same_except_time`] compares the resource, so the builder cannot
/// start a run across a change of host: a row on another host is a fresh
/// description however identical its body. That is the premise the whole
/// pushdown rests on, and it is pinned here with bodies that are byte for byte
/// the same on every host: if a run could span two hosts, this block would be
/// one run and the filter would keep all of it.
#[test]
fn a_repeat_names_the_resource_of_the_row_it_repeats() {
    // Runs of five, hosts round-robin between runs: interleaved, not
    // grouped, which is the shape that shortens a page instead of emptying it.
    let mut events = Vec::new();
    for run in 0..30u64 {
        for row in 0..5u64 {
            events.push(ev_on(
                (run % 3) as u32,
                BASE + (run * 5 + row) * 1_000_000,
                9,
                "worker handled the batch it was given",
            ));
        }
    }
    let (sealed, miner, keys) = seal_hosts(&events, &["web-01", "web-02", "web-03"]);
    let all = every_row(&sealed, &miner, &keys);
    assert_eq!(
        decode(&sealed, &miner, &keys, &counting(0, true))
            .matched_unmaterialised
            .iter()
            .filter(|m| m.resource == 0)
            .count(),
        50,
        "a run is supposed to stop at a change of host"
    );

    for host in 0..3u32 {
        let kept = resource_set(3, &[host]);
        let mine: Vec<(u64, String)> = all
            .iter()
            .enumerate()
            .filter(|(i, _)| (i / 5) % 3 == host as usize)
            .map(|(_, r)| r.clone())
            .collect();
        assert_eq!(mine.len(), 50);
        for limit in [1usize, 2, 3, 7, 49, 50, 51] {
            for from_end in [false, true] {
                let base = if from_end {
                    from_the_end(limit, true)
                } else {
                    counting(limit, true)
                };
                let d = decode(&sealed, &miner, &keys, &on_resources(base, &kept));
                let want = if from_end {
                    &mine[mine.len() - limit.min(mine.len())..]
                } else {
                    &mine[..limit.min(mine.len())]
                };
                assert_eq!(
                    rows_of(&d),
                    want,
                    "host {host}, limit {limit}, from the end {from_end}: \
                     a repeat was kept for the host it does not belong to, \
                     or a page row was cloned from another host's body"
                );
                assert_eq!(
                    d.counted.count() as usize + d.events.len(),
                    mine.len(),
                    "host {host}, limit {limit}, from the end {from_end}: \
                     the rows of one host do not add up"
                );
            }
        }
    }
}

/// A window and a resource set choose the page together, because `--host`
/// arrives with a `--since` on every query the CLI sends.
#[test]
fn a_window_and_a_resource_set_choose_the_page_together() {
    let events: Vec<Event> = (0..300u64)
        .map(|i| {
            ev_on(
                (i % 3) as u32,
                BASE + i * 1_000_000,
                9,
                &format!("task {i}"),
            )
        })
        .collect();
    let (sealed, miner, keys) = seal_hosts(&events, &["web-01", "web-02", "web-03"]);
    let all = every_row(&sealed, &miner, &keys);

    // Rows 100 to 199, so neither end of the window is a block edge and each
    // host has a third of the rows inside it.
    let (since, until) = (BASE + 100_000_000, BASE + 199_000_000);
    for host in 0..3u32 {
        let kept = resource_set(3, &[host]);
        let mine: Vec<(u64, String)> = all
            .iter()
            .enumerate()
            .filter(|(i, (t, _))| i % 3 == host as usize && (since..=until).contains(t))
            .map(|(_, r)| r.clone())
            .collect();
        assert_eq!(mine.len(), [33, 34, 33][host as usize]);
        for limit in [1usize, 5, 33, 34, 40] {
            for from_end in [false, true] {
                let base = if from_end {
                    from_the_end(limit, true)
                } else {
                    counting(limit, true)
                };
                let filter = on_resources(within(base, since, until), &kept);
                let d = decode(&sealed, &miner, &keys, &filter);
                let want = if from_end {
                    &mine[mine.len() - limit.min(mine.len())..]
                } else {
                    &mine[..limit.min(mine.len())]
                };
                assert_eq!(
                    rows_of(&d),
                    want,
                    "host {host}, limit {limit}, from the end {from_end}: \
                     the page is not inside both the window and the host"
                );
                // The window still decides nothing about what matched, so this
                // host's rows outside it are counted like any other match.
                assert_eq!(
                    d.counted.count() as usize + d.events.len(),
                    100,
                    "host {host}, limit {limit}, from the end {from_end}: \
                     the window changed what matched"
                );
            }
        }
    }
}

/// A resource set that holds every resource the block names changes nothing.
///
/// The fast path rests on this: a store one agent wrote names one host in
/// every block, so `--host` there must cost the row loop nothing at all. The
/// page, the mask and the descriptions have to be identical to the same decode
/// with no set given.
#[test]
fn a_resource_set_around_every_resource_changes_nothing() {
    let events: Vec<Event> = (0..300u64)
        .map(|i| {
            ev_on(
                (i / 100) as u32,
                BASE + i * 1_000_000,
                9,
                &format!("task {i}"),
            )
        })
        .collect();
    let (sealed, miner, keys) = seal_hosts(&events, &["web-01", "web-02", "web-03"]);
    let everything = resource_set(3, &[0, 1, 2]);

    for limit in [0usize, 1, 5, 300, 400] {
        for from_end in [false, true] {
            let base = if from_end {
                from_the_end(limit, true)
            } else {
                counting(limit, true)
            };
            let plain = decode(&sealed, &miner, &keys, &base);
            let held = decode(&sealed, &miner, &keys, &on_resources(base, &everything));
            assert_eq!(
                rows_of(&held),
                rows_of(&plain),
                "limit {limit}, from the end {from_end}: the page moved"
            );
            assert_eq!(
                held.counted, plain.counted,
                "limit {limit}, from the end {from_end}: the mask moved"
            );
            assert_eq!(
                held.matched_unmaterialised, plain.matched_unmaterialised,
                "limit {limit}, from the end {from_end}: the descriptions moved"
            );
        }
    }
}

/// A resource set holding nothing this block names matches nothing, and says
/// so instead of falling back to matching everything.
#[test]
fn a_resource_set_that_holds_nothing_matches_nothing() {
    let events: Vec<Event> = (0..60u64)
        .map(|i| {
            ev_on(
                (i / 20) as u32,
                BASE + i * 1_000_000,
                9,
                &format!("task {i}"),
            )
        })
        .collect();
    let (sealed, miner, keys) = seal_hosts(&events, &["web-01", "web-02", "web-03"]);

    // Three entries and a mask that is longer than the table: the extra bits
    // name resources the block does not have, and must not resurrect one.
    let nobody = resource_set(8, &[3, 4, 7]);
    for limit in [0usize, 1, 60] {
        let d = decode(
            &sealed,
            &miner,
            &keys,
            &on_resources(counting(limit, true), &nobody),
        );
        assert!(d.events.is_empty(), "limit {limit}: a row was built");
        assert_eq!(d.counted.count(), 0, "limit {limit}: a row was counted");
        assert!(
            d.matched_unmaterialised.is_empty(),
            "limit {limit}: a row was described"
        );
    }
}

/// A filter that counts everything and builds nothing, looking for `needle`.
///
/// The shape a plain `--histogram --contains` decodes with: no page, no
/// descriptions, and the whole answer in the mask.
fn looking_for(needle: &str) -> RowFilter<'_> {
    RowFilter {
        contains: Some(needle),
        ..counting(0, false)
    }
}

/// The needle, which is in none of the bodies below and in one frame block.
const NEEDLE: &str = "OutOfMemoryError";

/// Forty rows the filter can test and forty it cannot, in one block.
///
/// A templated body is in the block whole, so the filter reads its verdict
/// straight off the columns. A stacked body is a header here and frames in the
/// side table, and a `Body::Other` is bytes only the caller knows how to
/// render; neither can be tested here at all. The needle is in the frames,
/// so the two kinds also differ in their answer, not just in who reaches it.
fn mixed_bodies() -> Vec<Event> {
    let mut events = Vec::new();
    for i in 0..40u64 {
        events.push(ev(BASE + i * 1_000_000, 9, &format!("task {i} done")));
    }
    for i in 0..20u64 {
        events.push(ev(
            BASE + (40 + i) * 1_000_000,
            17,
            &format!("task {i} failed\n\tat java.lang.{NEEDLE}(Heap.java:1)"),
        ));
    }
    for i in 0..20u64 {
        let mut e = ev(BASE + (60 + i) * 1_000_000, 13, "");
        e.body = Body::Other(vec![0x12, 0x03, b'a', b'b', i as u8]);
        events.push(e);
    }
    events
}

/// How many of the built rows carry each kind of body the filter cannot test.
fn unjudged_kinds(d: &DecodedBlock) -> (usize, usize) {
    let stacked = d
        .events
        .iter()
        .filter(|e| matches!(&e.body, Body::Text(t) if t.contains('\n')))
        .count();
    let opaque = d
        .events
        .iter()
        .filter(|e| matches!(e.body, Body::Other(_)))
        .count();
    (stacked, opaque)
}

/// A row the filter cannot test must be built, never counted.
///
/// This is the whole hazard. The counted mask is the only thing a histogram
/// adds up (it never builds a row and so never looks at one), so a row put
/// in that mask without being tested is a row charted without matching. Forty of
/// the eighty rows here cannot be tested by the decoder, and a lenient filter
/// charts all forty.
#[test]
fn a_row_the_filter_cannot_test_is_built_rather_than_counted() {
    let (sealed, miner, keys) = seal(&mixed_bodies());
    let (d, stats) = decode_measured(&sealed, &miner, &keys, &looking_for(NEEDLE));

    assert_eq!(
        d.counted.count(),
        0,
        "the forty testable rows do not hold the needle, so nothing is a proven match"
    );
    assert_eq!(stats.rows_unjudged, 40, "twenty stacked and twenty opaque");
    assert_eq!(
        d.events.len(),
        40,
        "every row without a verdict is built, cap of zero or not"
    );
    assert_eq!(
        unjudged_kinds(&d),
        (20, 20),
        "and they are those forty rows"
    );
    // Building them is what proves it: the answer is in the body, and here
    // the stacked rows really do match and the opaque ones really do not.
    let holds: usize = d
        .events
        .iter()
        .filter(|e| matches!(&e.body, Body::Text(t) if t.contains(NEEDLE)))
        .count();
    assert_eq!(holds, 20, "the frames the needle is in came back");
}

/// A needle in nothing at all must chart nothing at all.
#[test]
fn a_needle_that_matches_nothing_counts_nothing() {
    let (sealed, miner, keys) = seal(&mixed_bodies());
    let (d, stats) = decode_measured(&sealed, &miner, &keys, &looking_for("zzz-absent-zzz"));

    assert_eq!(d.counted.count(), 0, "nothing holds this needle");
    assert_eq!(stats.rows_unjudged, 40);
    assert!(
        !d.events
            .iter()
            .any(|e| matches!(&e.body, Body::Text(t) if t.contains("zzz-absent-zzz"))),
        "a built row holds a needle the corpus does not"
    );
}

/// A needle that only exists once the wildcards are deleted matches nothing.
///
/// The template-literal shortcut answers a whole template without testing a
/// row, so what it believes the literal text to be decides the count. Removing
/// the `<#>` tokens and joining the remainder with a single space fuses the
/// text either side of a wildcard into a string no rendered row contains:
/// `settled <#> <#> for tenant <#>` would claim a hit on `settled for tenant`.
///
/// A row query would survive that because `keep_built_row` tests the rendered
/// body again. An aggregate never builds a row, so it would chart every row of
/// the template.
///
/// The positive control is the other half: a needle inside a real literal
/// segment must still answer the whole template without a row being built,
/// because that shortcut is most of what makes a common needle fast.
#[test]
fn a_needle_fused_across_a_wildcard_matches_nothing() {
    let events: Vec<Event> = (0..200)
        .map(|i| {
            ev(
                BASE + i * 1_000_000,
                9,
                &format!("settled a{i} b{i} for tenant t{i}"),
            )
        })
        .collect();
    let (sealed, miner, keys) = seal(&events);

    // The test only means something if Drain actually produced an interior
    // wildcard: without one there is nothing to fuse across.
    let text = &miner
        .templates()
        .iter()
        .find(|t| !t.overflow && t.text.contains("settled"))
        .expect("a template for these bodies")
        .text;
    let head = text.split(' ').next().expect("a first token");
    assert_eq!(head, "settled", "unexpected template shape: {text:?}");
    assert!(
        text.split(' ').skip(1).any(|t| t == "<#>"),
        "no interior wildcard to fuse across: {text:?}"
    );

    // What deleting the wildcards and joining with a space would produce.
    let fused: String = text
        .split(' ')
        .filter(|t| *t != "<#>")
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        !events
            .iter()
            .any(|e| matches!(&e.body, Body::Text(t) if t.contains(&fused))),
        "the corpus really holds {fused:?}, so this proves nothing"
    );

    let (d, _) = decode_measured(&sealed, &miner, &keys, &looking_for(&fused));
    assert_eq!(
        d.counted.count(),
        0,
        "charted {} rows for {fused:?}, which no row contains",
        d.counted.count()
    );

    // The control: a needle inside one literal segment still answers every
    // row of the template without building one.
    let (d, stats) = decode_measured(&sealed, &miner, &keys, &looking_for("for tenant"));
    assert_eq!(
        d.counted.count(),
        200,
        "the literal shortcut stopped firing"
    );
    assert_eq!(stats.rows_unjudged, 0);
    assert!(d.events.is_empty(), "a row was built for a literal hit");
}

/// A block of testable bodies must leave nothing for the caller to judge.
///
/// The cost side. Building a row the decoder could not judge is worth paying
/// for where such rows exist, and a corpus without them (most of them,
/// Loghub Spark included) must not pay a row of it.
#[test]
fn a_block_of_testable_bodies_leaves_nothing_unjudged() {
    let events: Vec<Event> = (0..500)
        .map(|i| ev(BASE + i * 1_000_000, 9, &format!("task {i} done")))
        .collect();
    let (sealed, miner, keys) = seal(&events);

    for needle in ["task", "done", "zzz-absent-zzz"] {
        let (d, stats) = decode_measured(&sealed, &miner, &keys, &looking_for(needle));
        assert_eq!(stats.rows_unjudged, 0, "needle {needle:?}");
        assert!(d.events.is_empty(), "needle {needle:?}: a row was built");
    }
}

/// A run of REPEATs of an unjudged row is unjudged too, every row of it.
///
/// A REPEAT is its predecessor with another timestamp, so it inherits the
/// predecessor's verdict, and where there is no verdict there is nothing to
/// inherit. Counting the repeats of a row the decoder declined to judge is the
/// same bug at ten times the size, because a run is where the block puts its
/// repetition.
#[test]
fn the_repeats_of_an_unjudged_row_are_unjudged_too() {
    let mut events = vec![ev(BASE, 9, "worker started")];
    for i in 0..300u64 {
        events.push(ev(
            BASE + 1_000 + i,
            17,
            "heap exhausted\n\tat java.lang.OutOfMemoryError(Heap.java:1)",
        ));
    }
    let (sealed, miner, keys) = seal(&events);
    let (d, stats) = decode_measured(&sealed, &miner, &keys, &looking_for(NEEDLE));

    assert_eq!(stats.rows_unjudged, 300, "the run, repeats included");
    assert_eq!(d.counted.count(), 0, "and not one of them counted");
    assert_eq!(d.events.len(), 300, "every one of them built");
    assert!(
        d.events
            .iter()
            .all(|e| matches!(&e.body, Body::Text(t) if t.contains(NEEDLE))),
        "a repeat came back without the body it repeats"
    );
}

/// A page taken from the end judges the block twice, and must reach the same
/// place both times.
///
/// `--order desc` cannot know which rows are last until every row is judged,
/// so the decoder walks the block twice: once judging and building nothing,
/// once building the page it chose. A row with no verdict belongs to neither
/// walk's plan (it is built by the second walk whatever the page is), and
/// the first walk must not count it on the way past.
#[test]
fn a_page_from_the_end_still_builds_the_rows_it_could_not_judge() {
    let (sealed, miner, keys) = seal(&mixed_bodies());
    let filter = RowFilter {
        contains: Some("task"),
        ..from_the_end(5, false)
    };
    let (d, stats) = decode_measured(&sealed, &miner, &keys, &filter);

    assert_eq!(stats.rows_unjudged, 40);
    assert_eq!(
        d.counted.count(),
        35,
        "forty testable rows hold the needle, five of them are the page"
    );
    assert_eq!(
        d.events.len(),
        45,
        "the page, plus every row the filter could not judge"
    );
    assert_eq!(unjudged_kinds(&d), (20, 20));
    for i in d.counted.ones() {
        assert!(
            d.times[i] < BASE + 40 * 1_000_000,
            "row {i} was counted without being judged"
        );
    }
}

/// A page from the start fills with judged matches, however many unjudged rows
/// come before them.
///
/// An unjudged row is built whatever the cap says, and the caller may reject
/// it. So it cannot take a place on the page: a block that spent its cap on
/// unjudged rows would hand back fewer matches than it holds, and the caller
/// would fill the page from a later block, skipping these rows.
#[test]
fn a_page_from_the_start_is_not_spent_on_rows_it_could_not_judge() {
    let mut events = Vec::new();
    for i in 0..20u64 {
        events.push(ev(
            BASE + i * 1_000_000,
            17,
            &format!("worker {i} stopped\n\tat java.lang.{NEEDLE}(Heap.java:1)"),
        ));
    }
    for i in 0..40u64 {
        events.push(ev(
            BASE + (20 + i) * 1_000_000,
            9,
            &format!("task {i} done"),
        ));
    }
    let (sealed, miner, keys) = seal(&events);
    let filter = RowFilter {
        contains: Some("task"),
        ..counting(5, false)
    };
    let (d, stats) = decode_measured(&sealed, &miner, &keys, &filter);

    assert_eq!(stats.rows_unjudged, 20);
    assert_eq!(unjudged_kinds(&d), (20, 0), "every unjudged row is built");
    let page = d
        .events
        .iter()
        .filter(|e| matches!(&e.body, Body::Text(t) if !t.contains('\n')))
        .count();
    assert_eq!(page, 5, "the page holds five judged matches");
    assert_eq!(
        d.counted.count(),
        35,
        "forty judged matches, five of them on the page"
    );
}

/// Whether the probe would open this block, and what a real decode finds in it.
fn probe_and_scan(
    sealed: &SealedBlock,
    miner: &Miner,
    keys: &KeyDict,
    needle: &str,
) -> (bool, u64) {
    let stacks: std::collections::BTreeMap<u64, String> = sealed.stacks.iter().cloned().collect();
    let may = block_may_contain(
        &sealed.payload,
        needle,
        miner,
        &stacks,
        &ZDicts::default(),
        &GlobalDict::default(),
    )
    .expect("probe");

    // What the block really holds, rendered. Everything built, nothing counted,
    // so this is the ground truth the probe has to be consistent with.
    let d = decode(sealed, miner, keys, &RowFilter::default());
    let hits = d
        .events
        .iter()
        .filter(|e| match &e.body {
            Body::Text(t) => t.contains(needle),
            _ => false,
        })
        .count() as u64;
    (may, hits)
}

/// A block the probe refuses must hold nothing, for every shape of needle.
///
/// This is the whole safety property. The probe exists to skip blocks without
/// opening them, and the failure it must not have is skipping one that holds a
/// match: that returns fewer rows than the store contains and reports success,
/// which is the defect this project is least willing to ship.
///
/// `true` is always allowed: it costs a decode that finds nothing. Only
/// `false` is a promise, so only `false` is asserted against.
///
/// The needle classes are the ones that break different halves of the design:
/// text that lives only in a template's literal; text that lives only in a
/// value; text that spans the join between the two and is in neither, which is
/// what makes a value-only test unsound; text in a stack trace, whose frames
/// are not in the block at all; and text that is simply absent, which is the
/// case the probe exists to answer cheaply.
#[test]
fn a_block_the_probe_refuses_holds_nothing() {
    let corpora: [(&str, Vec<Event>); 4] = [
        ("mixed bodies", mixed_bodies()),
        (
            // Front coding and long shared prefixes: the encodings whose
            // stored bytes are not the text they render.
            "front-coded hosts",
            (0..400)
                .map(|i| {
                    ev(
                        BASE + i * 1_000_000,
                        9,
                        &format!("cart {i} flushed by node-{i:03}.eu-west-1.internal in {i}ms"),
                    )
                })
                .collect(),
        ),
        (
            // High-entropy values, one per row: no dictionary to share.
            "unique ids",
            (0..300)
                .map(|i| {
                    ev(
                        BASE + i * 1_000_000,
                        9,
                        &format!("declined token for tenant {i:08x}-4b1d-{i:04x}", i = i),
                    )
                })
                .collect(),
        ),
        (
            // Two captures that touch, which `mask` writes as `key=<*><*>`
            // with an empty segment between them. There is no literal at that
            // join for a seam to be learned from, so a needle spanning it is
            // in no literal and in neither value, and the probe must still
            // open the block for it.
            "abutting values",
            abutting_values(),
        ),
    ];

    let needles = [
        ("literal only", "flushed by"),
        ("literal only, other corpus", "declined token"),
        ("value only", "node-042"),
        ("value only, id", "0000002a-4b1d"),
        ("straddling the join", "node-0"),
        ("straddling, other side", "1.internal in"),
        ("in a stack frame", "OutOfMemoryError"),
        ("absent", "zzz-no-such-token-zzz"),
        ("absent, id-shaped", "ffffffff-dead-beef"),
        ("one character", "-"),
        ("spanning two values with no literal between", ABUT_NEEDLE),
    ];

    for (corpus, events) in &corpora {
        let (sealed, miner, keys) = seal(events);
        for (class, needle) in needles {
            let (may, hits) = probe_and_scan(&sealed, &miner, &keys, needle);
            assert!(
                may || hits == 0,
                "{corpus}: the probe refused {needle:?} ({class}) and the block holds \
                 {hits} row(s) that contain it"
            );
        }
    }
}

/// The probe has to refuse something, or it is a very expensive `true`.
///
/// Separate from the safety property: that one can be satisfied by
/// returning `true` always, so it cannot notice a probe that has stopped
/// working. This one fails if the pruning goes away.
#[test]
fn the_probe_refuses_a_needle_the_block_cannot_hold() {
    let events: Vec<Event> = (0..400)
        .map(|i| ev(BASE + i * 1_000_000, 9, &format!("task {i} done")))
        .collect();
    let (sealed, miner, keys) = seal(&events);

    for needle in ["zzz-absent-zzz", "OutOfMemoryError", "node-042"] {
        let (may, hits) = probe_and_scan(&sealed, &miner, &keys, needle);
        assert_eq!(hits, 0, "the corpus was supposed not to hold {needle:?}");
        assert!(
            !may,
            "the probe would open this block for {needle:?} anyway"
        );
    }

    // ...and still opens it for what is there, by literal and by value.
    for needle in ["task", "done", "task 42"] {
        let (may, _) = probe_and_scan(&sealed, &miner, &keys, needle);
        assert!(may, "the probe would skip a block holding {needle:?}");
    }
}

/// Bodies whose masked form puts two captures side by side.
///
/// `key="ab"7` masks to `key=<*><*>`: a `Quoted` capture immediately followed
/// by a `Number`, with no text between them. `template_literals` renders that
/// as an empty segment in the *middle* of the list: a different thing from
/// the empty segments at either end that a template beginning or ending with
/// a value has, and the probe has to tell the two apart.
fn abutting_values() -> Vec<Event> {
    (0..300)
        .map(|i| {
            ev(
                BASE + i * 1_000_000,
                9,
                &format!("request key=\"ab\"{i} done for tenant t{i}"),
            )
        })
        .collect()
}

/// A needle spanning that join: the `b"` ends the quoted value and the `7`
/// begins the number after it. In no literal, and in neither value.
const ABUT_NEEDLE: &str = "b\"7";

/// A needle spanning two abutting values must keep the block.
///
/// The safety property above allows `true` everywhere, so it cannot fail on a
/// block whose rows happen to be stored raw. This one pins the case down: the
/// rows are templated, the template really does have an interior empty
/// segment, rows really do hold the needle, and the probe really does keep the
/// block for it.
///
/// The failure it pins: a `Seams::learn` that declines every empty literal
/// learns nothing from the join between two values, `Seams::hit` falls back to
/// `value.contains`, and the block is refused while holding matching rows.
#[test]
fn a_needle_spanning_two_abutting_values_keeps_the_block() {
    let events = abutting_values();
    let (sealed, miner, keys) = seal(&events);

    // The precondition, asserted, not assumed: if Drain stops producing
    // this shape the test must say so instead of passing on nothing.
    let text = &miner
        .templates()
        .iter()
        .find(|t| !t.overflow && !t.superseded && t.text.contains("request"))
        .expect("a template for these bodies")
        .text;
    let lits = logpress_codec::drain::template_literals(text).expect("segments");
    assert!(
        lits.len() > 2 && lits[1..lits.len() - 1].iter().any(|l| l.is_empty()),
        "no interior empty segment to span: {text:?} -> {lits:?}"
    );

    let (may, hits) = probe_and_scan(&sealed, &miner, &keys, ABUT_NEEDLE);
    assert!(
        hits > 0,
        "the corpus was supposed to hold {ABUT_NEEDLE:?}, so this proves nothing"
    );
    assert!(
        may,
        "the probe refused a block holding {hits} row(s) that contain {ABUT_NEEDLE:?}"
    );
}

/// A needle past the carry window is one the row filter itself declines to
/// judge, so the probe must not answer for it either.
#[test]
fn a_needle_too_long_to_judge_keeps_the_block() {
    let events: Vec<Event> = (0..10)
        .map(|i| ev(BASE + i * 1_000_000, 9, &format!("task {i} done")))
        .collect();
    let (sealed, miner, keys) = seal(&events);
    let long = "z".repeat(300);
    let (may, hits) = probe_and_scan(&sealed, &miner, &keys, &long);
    assert_eq!(hits, 0);
    assert!(may, "a needle longer than MAX_CARRY must keep the block");
}

/// A needle can straddle two values with no literal between them.
///
/// `mask` writes an empty literal wherever two captures abut, so
/// `key="v3"32 done` mines as `key=<*><*> done` and `template_literals` yields
/// `["key=", "", " done"]`. That empty segment is a seam like any other (a
/// match can begin in the first value and finish in the second), but it has
/// no literal to carry, so `Seams` cannot express it and the template has to
/// be kept.
///
/// Deciding it instead would reject every row of the template unbuilt, so
/// `keep_built_row` would never get to correct it: the query would return
/// nothing and chart nothing while a full scan returns the row. That failure
/// is silent, so this compares the pushdown against a full decode instead of
/// against an expected number.
#[test]
fn a_needle_straddling_two_abutting_values_survives_the_pushdown() {
    // Forty, and this exact shape: the miner sends a rarer or more variable
    // body to the overflow column instead, where there is no template and so
    // nothing for the probe to get wrong.
    let events: Vec<Event> = (0..40u64)
        .map(|i| ev(BASE + i * 1_000_000, 9, &format!("task \"v{i}\"{i}2 done")))
        .collect();
    let (sealed, miner, keys) = seal(&events);

    // `"v3"` ends with a quote and `32` begins with a three, so this spans the
    // seam and appears in neither value alone.
    let needle = "\"3";

    // Ground truth: build every row and look at the rendered body.
    let all = decode(&sealed, &miner, &keys, &RowFilter::default());
    let truth = all
        .events
        .iter()
        .filter(|e| match &e.body {
            Body::Text(t) => t.contains(needle),
            _ => false,
        })
        .count() as u64;
    assert!(
        truth > 0,
        "the corpus must really hold the needle, or this test proves nothing"
    );

    let d = decode(&sealed, &miner, &keys, &looking_for(needle));
    assert_eq!(
        d.counted.count(),
        truth,
        "the pushdown lost a row the full scan found: a needle spanning two \
         abutting values"
    );
}

/// A walk that builds no row must not fail on a column it never reads.
///
/// `Projection` drops `ROLE_DICT` for a walk with `materialise_limit: Some(0)`,
/// so `sdict` is empty. `ROLE_SEVTEXT` and `ROLE_OVERFLOW` are decoded against
/// that dictionary, and severity text is exactly the shape `encode_str_column`
/// writes as `VT_DICT`: hundreds of rows over a handful of distinct values.
/// Reading either column against the empty dictionary would fail the whole
/// query or produce empty bodies without saying anything.
///
/// The corpora in this repository do not hold that shape, so this test
/// builds a corpus that does.
#[test]
fn a_projected_walk_does_not_read_the_dictionary_it_was_denied() {
    // Four distinct severity texts over 400 rows: a dictionary column by any
    // encoder that has the option, and the case the guard exists for.
    let names = ["INFORMATION", "WARNING", "SEVERE", "FINEST"];
    let events: Vec<Event> = (0..400u64)
        .map(|i| {
            let mut e = ev(BASE + i * 1_000_000, 9, &format!("task {i} done"));
            e.severity_text = names[(i % 4) as usize].to_string();
            e
        })
        .collect();
    let (sealed, miner, keys) = seal(&events);

    // The projected walk: counts every row, builds none.
    let counted = decode(&sealed, &miner, &keys, &counting(0, false));
    assert_eq!(
        counted.counted.count(),
        400,
        "a walk that builds nothing still has to count everything"
    );

    // And the unprojected walk agrees about the answer and can still read the
    // column, which is what proves the guard skipped it instead of breaking it.
    let built = decode(&sealed, &miner, &keys, &RowFilter::default());
    assert_eq!(built.events.len(), 400);
    assert!(
        built
            .events
            .iter()
            .all(|e| names.contains(&e.severity_text.as_str())),
        "the severity text is still there for a walk that builds rows"
    );
}

use logpress_codec::bigram::BigramMap;
use logpress_codec::drain::render;
use proptest::prelude::*;

/// A sealed corpus with the two things the safety property compares: the map
/// the seal produced, and every line the block really renders to.
///
/// Sealed once and shared, because a `proptest` body runs hundreds of times and
/// re-sealing four blocks per generated needle is the difference between a test
/// that runs in the suite and one nobody waits for. The ground truth is the
/// rendered lines, not a fresh decode per needle, for the same reason; they
/// come *from* a full decode, so it is the same truth.
struct Corpus {
    name: &'static str,
    map: BigramMap,
    lines: Vec<String>,
    /// Whether any row is a body only the caller can render. Such a block is
    /// marked incomplete at seal and never prunes, so the property holds
    /// vacuously for it; recorded so the reporting test below can say which
    /// corpora actually exercised anything.
    opaque: bool,
}

fn corpora() -> &'static Vec<Corpus> {
    static CORPORA: std::sync::OnceLock<Vec<Corpus>> = std::sync::OnceLock::new();
    CORPORA.get_or_init(|| {
        // The same four corpora `a_block_the_probe_refuses_holds_nothing` uses,
        // so the two block-level filters are held to one standard: mixed bodies
        // including stack traces and opaque bytes, front-coded hosts, unique
        // high-entropy ids, and two captures that abut with no literal between.
        let sets: [(&'static str, Vec<Event>); 4] = [
            ("mixed bodies", mixed_bodies()),
            (
                "front-coded hosts",
                (0..400)
                    .map(|i| {
                        ev(
                            BASE + i * 1_000_000,
                            9,
                            &format!("cart {i} flushed by node-{i:03}.eu-west-1.internal in {i}ms"),
                        )
                    })
                    .collect(),
            ),
            (
                "unique ids",
                (0..300)
                    .map(|i| {
                        ev(
                            BASE + i * 1_000_000,
                            9,
                            &format!("declined token for tenant {i:08x}-4b1d-{i:04x}", i = i),
                        )
                    })
                    .collect(),
            ),
            ("abutting values", abutting_values()),
        ];
        sets.into_iter()
            .map(|(name, events)| {
                let opaque = events.iter().any(|e| matches!(e.body, Body::Other(_)));
                let (sealed, miner, keys) = seal(&events);
                let d = decode(&sealed, &miner, &keys, &RowFilter::default());
                let lines = d
                    .events
                    .iter()
                    .filter_map(|e| match &e.body {
                        Body::Text(t) => Some(t.clone()),
                        Body::Other(_) => None,
                    })
                    .collect();
                Corpus {
                    name,
                    map: sealed.bigrams,
                    lines,
                    opaque,
                }
            })
            .collect()
    })
}

/// Needles worth generating.
///
/// A uniformly random string is absent from every corpus, so a property built
/// only on those would pass against a map that pruned everything. Most of the
/// weight is therefore on strings drawn from the alphabet the corpora are
/// written in: those are the needles that are *nearly* present, which is where
/// a wrong join rule loses a row. The multi-byte character is there because the
/// map is over bytes and `str::contains` is too, so a needle whose first byte
/// is a UTF-8 continuation must still be handled and not panicked on.
fn needles() -> impl Strategy<Value = String> {
    const ALPHABET: &[char] = &[
        'a', 'b', 'c', 'd', 'e', 'f', 'i', 'k', 'l', 'n', 'o', 'r', 's', 't', 'u', 'z', 'A', 'O',
        'Z', '0', '1', '2', '4', '9', '-', '.', ' ', '=', '"', ':', '\n', '\t', 'é',
    ];
    prop_oneof![
        8 => proptest::collection::vec(prop::sample::select(ALPHABET), 1..14)
            .prop_map(|v| v.into_iter().collect::<String>()),
        1 => "[ -~]{1,14}".prop_map(|s| s),
    ]
}

proptest! {
    /// **The gate.** If the map says a block cannot hold a needle, a full scan
    /// of that block finds zero rows containing it.
    ///
    /// A `true` is always allowed: it costs a decode that finds nothing. Only
    /// `false` is a promise, so only `false` is asserted against: exactly the
    /// asymmetry `a_block_the_probe_refuses_holds_nothing` is built on. The
    /// failure this exists to catch is the other one: a block skipped without
    /// being opened that really did hold matching rows, which returns short
    /// results and reports success.
    #[test]
    fn a_block_the_map_refuses_holds_nothing(needle in needles()) {
        for c in corpora() {
            if c.map.may_contain(&needle) {
                continue;
            }
            let hit = c.lines.iter().find(|l| l.contains(needle.as_str()));
            prop_assert!(
                hit.is_none(),
                "{}: the map refused {needle:?} and the block holds {:?}",
                c.name,
                hit
            );
        }
    }
}

/// The corpora have to include blocks whose maps can prune, or the safety
/// property above is satisfied by four blocks that never say `false`.
///
/// The vacuity guard for `a_block_the_map_refuses_holds_nothing`, and the one
/// place `Corpus::opaque` is read: it asserts that the only corpus whose map is
/// switched off is the one carrying bodies the codec cannot render.
#[test]
fn the_corpora_include_maps_that_can_actually_prune() {
    let usable: Vec<&str> = corpora()
        .iter()
        .filter(|c| !c.opaque)
        .map(|c| c.name)
        .collect();
    assert!(
        usable.len() >= 3,
        "only {usable:?} of the corpora can prune anything"
    );
    for c in corpora() {
        assert_eq!(
            c.map.is_complete(),
            !c.opaque,
            "{}: completeness should follow exactly from whether a body needs \
             the caller to render it",
            c.name
        );
        if !c.opaque {
            assert!(
                !c.map.may_contain("zzzz-no-such-token-zzzz"),
                "{}: a usable map that refuses nothing is not doing its job",
                c.name
            );
        }
    }
}

/// The map has to refuse something, or it is 8 KiB of `true`.
///
/// Separate from the safety property for the reason
/// `the_probe_refuses_a_needle_the_block_cannot_hold` is separate from its
/// own: safety alone is satisfied by never pruning, so it cannot notice the
/// feature quietly ceasing to work.
#[test]
fn the_map_refuses_a_needle_the_block_cannot_hold() {
    let events: Vec<Event> = (0..400)
        .map(|i| ev(BASE + i * 1_000_000, 9, &format!("task {i} done")))
        .collect();
    let (sealed, _, _) = seal(&events);
    let map = &sealed.bigrams;

    assert!(
        map.is_complete(),
        "a block of plain text bodies is renderable"
    );
    for needle in ["zzzz-not-here", "qqqqqq", "ZZQXJ", "OutOfMemoryError"] {
        assert!(
            !map.may_contain(needle),
            "the map would open the block for {needle:?}"
        );
    }
    for needle in ["task", "done", "task 42", "k 1"] {
        assert!(
            map.may_contain(needle),
            "the map would skip a block holding {needle:?}"
        );
    }
}

/// A body only the caller can render turns pruning off for the whole block.
///
/// The map is fed the bytes of a text body; an opaque one is a protobuf the
/// codec cannot turn into the string a query searches. Guessing would prune
/// blocks that hold matches, so the seal records that it could not see
/// everything and the map answers `true` to everything after that.
#[test]
fn a_block_with_an_opaque_body_never_prunes() {
    let (sealed, _, _) = seal(&mixed_bodies());
    assert!(!sealed.bigrams.is_complete());
    assert!(sealed.bigrams.may_contain("zzzz-definitely-not-here"));
}

/// The templated push must map a line exactly as the mined push maps it.
///
/// This is the one place the two differ in what they are given: the mined path
/// has the rendered line, and the templated path has the template's fixed text
/// and the values separately, and never renders. Feeding the pieces has to set
/// the same bits as feeding the line. The cases that break a naive "one pair
/// per join" rule are the ones covered here: an empty value, which renders
/// two literals against each other, and a value at the very end of the line,
/// which has a join on one side only.
#[test]
fn a_templated_push_maps_the_same_line_a_mined_push_does() {
    let mut miner = Miner::default();
    let mut keys = KeyDict::new();
    let text = "user <*> paid <*> cents to <*>";
    let tid = miner.intern_template("checkout", 9, text);

    let mut mined = BlockBuilder::new(BlockConfig::default());
    mined.intern_resource(b"service.name=checkout", "checkout");
    mined.intern_scope(b"scope");
    let mut templated = BlockBuilder::new(BlockConfig::default());
    templated.intern_resource(b"service.name=checkout", "checkout");
    templated.intern_scope(b"scope");

    let mut mined_miner = Miner::default();
    for i in 0..200u64 {
        let vars = match i % 4 {
            // The case a join count loses: the value is empty, so the two
            // literals around it end up adjacent and the pair between them is
            // in no piece at all.
            0 => vec![String::new(), format!("{i}"), format!("acct-{i:03}")],
            1 => vec![format!("u{i}"), String::new(), format!("acct-{i:03}")],
            // A value at the end of the line, with a join on one side only.
            2 => vec![format!("u{i}"), format!("{i}"), String::new()],
            _ => vec![format!("u{i}"), format!("{i}"), format!("acct-{i:03}")],
        };
        // Split exactly as the builder does: an authored template's
        // placeholders survive as mask markers, so `n_wildcards` is zero here
        // and every value is a marker. It is the same split `note_templated`
        // has to get right.
        let t = miner.template(tid).expect("interned");
        let n_wild = t.n_wildcards();
        let line = render(
            &t.text,
            vars[..n_wild].iter().map(String::as_str),
            vars[n_wild..].iter().map(String::as_str),
        )
        .expect("render");

        let e = ev(BASE + i * 1_000_000, 9, &line);
        mined
            .push(&e, &mut mined_miner, &mut keys)
            .expect("mined push");
        templated
            .push_templated(&e, tid, vars, line.len(), &miner, &mut keys)
            .expect("templated push");
    }

    let a = mined
        .seal(&ZDicts::default(), &GlobalDict::default())
        .expect("seal");
    let b = templated
        .seal(&ZDicts::default(), &GlobalDict::default())
        .expect("seal");
    assert!(a.bigrams.is_complete() && b.bigrams.is_complete());
    assert_eq!(
        a.bigrams, b.bigrams,
        "the templated path mapped a different set of byte pairs than the line it renders to"
    );
}

use logpress_codec::token::{NeedleTokens, TokenFilter};

/// The templated push must collect a line's tokens exactly as the mined push
/// does, including a UUID cut across two values and a literal, a value that is
/// empty, and a hex run at the very end of the line.
#[test]
fn a_templated_push_tokens_the_same_line_a_mined_push_does() {
    let mut miner = Miner::default();
    let mut keys = KeyDict::new();
    let text = "trace <*>-<*> by <*>";
    let tid = miner.intern_template("checkout", 9, text);

    let mut mined = BlockBuilder::new(BlockConfig::default());
    mined.intern_resource(b"service.name=checkout", "checkout");
    mined.intern_scope(b"scope");
    let mut templated = BlockBuilder::new(BlockConfig::default());
    templated.intern_resource(b"service.name=checkout", "checkout");
    templated.intern_scope(b"scope");

    let mut mined_miner = Miner::default();
    for i in 0..200u64 {
        let vars = match i % 3 {
            0 => vec![
                format!("{i:08x}"),
                "E29B-41d4-a716-446655440000".to_string(),
                format!("w{i:07x}ab9"),
            ],
            1 => vec![String::new(), format!("{i:08x}"), format!("{i:08x}ff")],
            _ => vec![format!("ab{i:06}"), String::new(), String::new()],
        };
        let t = miner.template(tid).expect("interned");
        let n_wild = t.n_wildcards();
        let line = render(
            &t.text,
            vars[..n_wild].iter().map(String::as_str),
            vars[n_wild..].iter().map(String::as_str),
        )
        .expect("render");

        let e = ev(BASE + i * 1_000_000, 9, &line);
        mined
            .push(&e, &mut mined_miner, &mut keys)
            .expect("mined push");
        templated
            .push_templated(&e, tid, vars, line.len(), &miner, &mut keys)
            .expect("templated push");
    }

    let a = mined
        .seal(&ZDicts::default(), &GlobalDict::default())
        .expect("seal");
    let b = templated
        .seal(&ZDicts::default(), &GlobalDict::default())
        .expect("seal");
    assert!(matches!(a.tokens, TokenFilter::Bloom(_)));
    assert_eq!(
        a.tokens, b.tokens,
        "the templated path collected different tokens than the line it renders to"
    );
    let held = NeedleTokens::of("trace 00000003-e29b-41d4-a716-446655440000 by");
    assert!(!held.is_empty());
    assert!(b.tokens.may_contain(&held));
    let absent = NeedleTokens::of("trace 99999999-e29b-41d4-a716-446655440000 by");
    assert!(!b.tokens.may_contain(&absent));
}

/// A body only the caller can render leaves the token filter unusable.
#[test]
fn a_block_with_an_opaque_body_has_no_token_filter() {
    let (sealed, _, _) = seal(&mixed_bodies());
    assert_eq!(sealed.tokens, TokenFilter::Incomplete);
}

/// A walk that counts every row reads the timestamps and the REPEAT bits and
/// no other row stream, so it is held to the walk that reads them all: the same
/// rows counted, the same timestamps, and the same answer on whether they are
/// in order. Forty blocks, each with bursts of repeats, opaque and stacked
/// bodies, two services, and rows that go back in time.
#[test]
fn a_walk_that_only_counts_agrees_with_one_that_reads_every_row() {
    let mut seed = 0x5851_f42d_4c95_7f2d_u64;
    let mut next = move |n: u64| {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (seed >> 11) % n
    };
    let (mut repeated, mut backwards, mut opaque, mut stacked) = (0, 0, 0, 0);
    for block in 0..40u64 {
        let mut events: Vec<Event> = Vec::new();
        let mut ts = BASE + block * 3_600_000_000_000;
        let rows = 1 + next(500) as usize;
        while events.len() < rows {
            ts += next(5_000_000);
            let at = match next(8) {
                0 => ts - next(40_000_000),
                _ => ts,
            };
            let sev = [5, 9, 13, 17, 21][next(5) as usize];
            let mut e = match next(6) {
                0 => {
                    opaque += 1;
                    let mut e = ev(at, sev, "");
                    e.body = Body::Other(vec![0x12, 0x03, b'a', b'b', next(256) as u8]);
                    e
                }
                1 => {
                    stacked += 1;
                    let body = format!(
                        "task {} failed\n\tat java.lang.Thread.run(Thread.java:{})",
                        next(20),
                        next(900)
                    );
                    ev(at, sev, &body)
                }
                _ => {
                    let body = format!("served request {} in {}ms", next(30), next(7));
                    ev(at, sev, &body)
                }
            };
            e.resource = next(2) as u32;
            events.push(e.clone());
            // A burst of the same line, stored as REPEAT rows.
            let burst = match next(6) {
                0 => 1 + next(40),
                _ => 0,
            };
            for _ in 0..burst {
                ts += 1 + next(1_000);
                e.time_unix_nano = ts;
                e.observed_time_unix_nano = ts;
                events.push(e.clone());
                repeated += 1;
            }
        }
        if events
            .windows(2)
            .any(|w| w[1].time_unix_nano < w[0].time_unix_nano)
        {
            backwards += 1;
        }

        let mut miner = Miner::default();
        let mut keys = KeyDict::new();
        let mut b = BlockBuilder::new(BlockConfig::default());
        assert_eq!(b.intern_resource(b"service.name=api", "api"), 0);
        assert_eq!(b.intern_resource(b"service.name=worker", "worker"), 1);
        assert_eq!(b.intern_scope(b"scope"), 0);
        for e in &events {
            b.push(e, &mut miner, &mut keys).expect("push");
        }
        let sealed = b
            .seal(&ZDicts::default(), &GlobalDict::default())
            .expect("seal");

        let only = decode(&sealed, &miner, &keys, &counting(0, false));
        let pushed: Vec<u64> = events.iter().map(|e| e.time_unix_nano).collect();
        assert_eq!(only.counted.count(), events.len() as u64, "block {block}");
        assert_eq!(only.times, pushed, "block {block}");
        let both = resource_set(2, &[0, 1]);
        for (what, filter) in [
            ("describing every row", counting(0, true)),
            (
                "keeping every resource",
                on_resources(counting(0, false), &both),
            ),
        ] {
            let walked = decode(&sealed, &miner, &keys, &filter);
            assert_eq!(only.counted, walked.counted, "block {block}, {what}");
            assert_eq!(only.times, walked.times, "block {block}, {what}");
            assert_eq!(
                only.times_sorted, walked.times_sorted,
                "block {block}, {what}"
            );
        }
    }
    // Each shape has to have been there for the agreement to cover it.
    assert!(
        repeated > 1_000 && opaque > 200 && stacked > 200,
        "{repeated} repeats, {opaque} opaque, {stacked} stacked"
    );
    assert!(backwards > 20, "{backwards} blocks went back in time");
}
