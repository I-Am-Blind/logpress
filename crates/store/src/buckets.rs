//! Minute buckets: the arithmetic every rollup counter is defined by.
//!
//! Separate from the counters themselves: pure arithmetic over `u64`
//! nanoseconds (no store, no SQLite, nothing to open), kept in one place
//! instead of derived separately at each call site. A window given to the
//! second is not a window a minute counter can answer, and the two ways
//! out of that fact are both here: widen the window and say by how much
//! ([`answered_window`]), or cut it and pay for its ends in rows
//! ([`split_window`]). Where the part a widening adds is known to hold no
//! row, the two meet: `split_window_folding` answers that end's minute whole.

/// Nanoseconds in one rollup bucket.
pub const BUCKET_NANOS: u64 = 60_000_000_000;

/// The minute bucket a timestamp falls in: whole minutes since the unix epoch.
///
/// Saturating, not truncating. `u32::MAX` minutes is the year 10136, so
/// nothing real reaches the clamp. An unbounded upper limit does, though,
/// and `as u32` on `u64::MAX / 60e9` would wrap to an arbitrary minute in
/// the year 6733 instead of to the end of time.
pub fn bucket_of(ts_nanos: u64) -> u32 {
    (ts_nanos / BUCKET_NANOS).min(u32::MAX as u64) as u32
}

/// The first nanosecond of a minute bucket.
pub fn bucket_start(bucket_min: u32) -> u64 {
    bucket_min as u64 * BUCKET_NANOS
}

/// The last nanosecond of a minute bucket.
///
/// The pair to [`bucket_start`]: the end of the closed range a counter
/// answers for. The minute a timestamp falls in is the minute that holds
/// it, so a window ending mid-minute is answered out to the end of that
/// minute. Saturating, because the last bucket [`bucket_of`] can name
/// begins inside the last minute a `u64` can express, and `start + 60e9`
/// does not fit.
pub fn bucket_end(bucket_min: u32) -> u64 {
    (bucket_min as u64)
        .saturating_mul(BUCKET_NANOS)
        .saturating_add(BUCKET_NANOS - 1)
}

/// The closed range of minute buckets a closed window `[since, until]` is
/// answered over.
///
/// Both ends floor, so both widen: the minute a timestamp falls in is the
/// minute that holds it, and a counter holds a whole minute or none of it.
/// Widening the upper edge is needed, since a range ending mid-minute
/// still needs that minute; widening the lower edge is the price paid for
/// it, since the same minute also holds the rows before `since`.
///
/// Kept here instead of left for each call site to derive, because it is
/// not arithmetic, it is a decision: the counters answer a question
/// adjacent to the one asked, and a caller that does not know by how much
/// cannot say so. [`answered_window`] is this range said in nanoseconds,
/// the form a caller reports.
pub(crate) fn answered_buckets(since_nanos: u64, until_nanos: u64) -> (u32, u32) {
    (bucket_of(since_nanos), bucket_of(until_nanos))
}

/// The nanosecond span the minute counters actually answer for, given a closed
/// window `[since, until]`.
///
/// Not always the window that was asked for; that is why this exists.
/// `--since 15m` resolves to `now - 900e9`, which is minute aligned only
/// by luck; the counters answer it over sixteen whole minutes, and the
/// extra rows at the front are rows stamped before `--since`. A count
/// widened this way and presented as the count for the window asked for
/// is a wrong number, not a rounded one, so every caller owes its own
/// caller this span whenever it differs from the one it was given.
///
/// This widens instead of refusing: an alert rule firing every fifteen
/// seconds cannot align its window to a minute, and a scan is the cost
/// `rollup_1m` exists to avoid.
pub fn answered_window(since_nanos: u64, until_nanos: u64) -> (u64, u64) {
    let (from, to) = answered_buckets(since_nanos, until_nanos);
    (bucket_start(from), bucket_end(to))
}

/// A closed window cut into the minutes a counter can answer exactly and the
/// partial minutes it cannot.
///
/// [`answered_window`] widens a window to whole minutes and tells the caller by
/// how much, because a counter holds a whole minute or none of it. This is the
/// other way out of the same fact: keep the window, and pay for its two ends in
/// rows. The interior is every minute lying *wholly* inside `[since, until]`,
/// so the counters answer it with no widening at all; `head` and `tail` are
/// exactly what is left over, and each is shorter than a minute.
///
/// The three parts are disjoint and their union is the window. Everything
/// downstream rests on that: an interior off by one minute against edges
/// off by the same minute counts those rows twice and returns a number
/// that looks entirely reasonable, so it is asserted directly, over
/// hand-checked cases, in `split_window_covers_the_window_exactly_once`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowSplit {
    /// The closed range of minute buckets lying wholly inside the window.
    /// `None` when no whole minute does: a window inside a single minute,
    /// or an empty one.
    pub interior: Option<(u32, u32)>,
    /// The part of the window before `interior`, as a closed nanosecond range.
    pub head: Option<(u64, u64)>,
    /// The part of the window after `interior`. Carries the *whole* window when
    /// `interior` is `None` and the window is not empty, so the two edges
    /// collapse into one range, instead of two overlapping ones.
    pub tail: Option<(u64, u64)>,
}

impl WindowSplit {
    /// The edges, as the nanosecond ranges a row scan is given. Zero, one or
    /// two of them, and never overlapping.
    pub fn edges(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        [self.head, self.tail].into_iter().flatten()
    }
}

/// Cut `[since, until]` into whole counted minutes and the partial minutes at
/// its ends.
///
/// `--since 15m` is never aligned to a minute: it resolves to `now -
/// 900e9`, landing wherever the clock happened to be, and an aligned
/// window is the only kind the counters can answer exactly. Refusing an
/// unaligned one would make the query shape an operator actually types the
/// one that scans every block in range.
///
/// It does not have to. Only the two ends of the window are in question, each
/// is at most a minute of data, and everything between them is minutes the
/// counters hold exactly. This is that cut, made once, in terms of the same
/// [`bucket_start`] and [`bucket_end`] the counters are defined by:
///
/// - `interior` is `[ceil_min(since), floor_min(until + 1))` said in buckets,
///   i.e. every bucket `b` with `bucket_start(b) >= since` and
///   `bucket_end(b) <= until`;
/// - `head` is `[since, bucket_start(first) - 1]`, empty when `since` is
///   already on a minute;
/// - `tail` is `[bucket_end(last) + 1, until]`, empty when `until` is already
///   a minute's last nanosecond.
///
/// A window with no whole minute in it produces one edge, not two: written
/// as head-and-tail it would be `[since, ...]` and `[..., until]` from the
/// same single minute, which overlap, and every row in the overlap would
/// be counted twice. `tail` carries the lot instead.
///
/// Arithmetic note: every multiplication below is guarded by `first <=
/// last`. `bucket_start` is not saturating, and cannot be (a saturating
/// start would silently name a different minute), so
/// `bucket_start(bucket_of(x) + 1)` can overflow for an `x` in the last
/// minute a `u64` can express. Under `first <= last` that call is provably
/// below `until`, so it cannot.
pub fn split_window(since_nanos: u64, until_nanos: u64) -> WindowSplit {
    let empty = WindowSplit {
        interior: None,
        head: None,
        tail: None,
    };
    if since_nanos > until_nanos {
        return empty;
    }
    // The first bucket that starts at or after `since`, and the last that ends
    // at or before `until`. Both are `bucket_of` corrected by one when the edge
    // it names is not the edge we need: `bucket_of` floors, which is right for
    // "which minute holds this" and wrong for "which minute does this window
    // wholly contain".
    let lo = bucket_of(since_nanos);
    let first = match bucket_start(lo) == since_nanos {
        true => lo,
        // Saturating: only reachable for a `since` in the last minute a `u64`
        // can name, where the increment cannot produce an interior anyway.
        false => lo.saturating_add(1),
    };
    let hi = bucket_of(until_nanos);
    let last = match bucket_end(hi) <= until_nanos {
        true => Some(hi),
        false => hi.checked_sub(1),
    };
    let Some(last) = last.filter(|last| first <= *last) else {
        return WindowSplit {
            tail: Some((since_nanos, until_nanos)),
            ..empty
        };
    };
    let (lo_ns, hi_ns) = (bucket_start(first), bucket_end(last));
    WindowSplit {
        interior: Some((first, last)),
        head: (since_nanos < lo_ns).then(|| (since_nanos, lo_ns - 1)),
        tail: (hi_ns < until_nanos).then(|| (hi_ns + 1, until_nanos)),
    }
}

/// The parts of a window's two edge minutes that lie outside the window.
///
/// What [`answered_window`] adds to a closed window `[since, until]`, said as
/// the two ranges it adds:
///
/// - `before` is `[bucket_start(bucket_of(since)), since - 1]`, absent when
///   `since` is on a minute;
/// - `after` is `[until + 1, bucket_end(bucket_of(until))]`, absent when
///   `until` is a minute's last nanosecond.
///
/// Both are absent for an empty window. A counter holds the whole of its
/// minute, so the counter for an edge minute answers the window's part of that
/// minute exactly when the part named here holds no row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Widening {
    pub(crate) before: Option<(u64, u64)>,
    pub(crate) after: Option<(u64, u64)>,
}

/// The [`Widening`] of `[since, until]`.
///
/// Arithmetic note: `since - 1` is only taken when the minute `since` falls in
/// starts below it, so `since` is not zero; `until + 1` only when that minute
/// ends above `until`, so `until` is not `u64::MAX`.
pub(crate) fn widening(since_nanos: u64, until_nanos: u64) -> Widening {
    if since_nanos > until_nanos {
        return Widening {
            before: None,
            after: None,
        };
    }
    let (lo, hi) = answered_window(since_nanos, until_nanos);
    Widening {
        before: (lo < since_nanos).then(|| (lo, since_nanos - 1)),
        after: (until_nanos < hi).then(|| (until_nanos + 1, hi)),
    }
}

/// Which parts of a window's [`Widening`] are known to hold no row.
///
/// A part that is absent holds nothing, so it counts as empty here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmptyWidening {
    pub before: bool,
    pub after: bool,
}

/// [`split_window`], with each edge minute whose part outside the window is
/// known to hold no row answered whole.
///
/// A part of the [`Widening`] that holds no row adds nothing to any count
/// taken over it. The window grown over that part is therefore the same
/// question, and grown that way its end lies on a minute: this is the
/// split of the grown window. The edge minute joins the interior, where
/// its counter answers it, instead of staying an edge whose rows have to
/// be read. An end whose part is not known to be empty stays where it was
/// asked for.
///
/// The cut is no wider than the window in any way that can change an
/// answer: the only nanoseconds it adds are ones `empty` says hold no row.
/// Whoever sets `empty` carries that proof; see `Store::counter_cut`.
pub(crate) fn split_window_folding(
    since_nanos: u64,
    until_nanos: u64,
    empty: EmptyWidening,
) -> WindowSplit {
    if since_nanos > until_nanos {
        return split_window(since_nanos, until_nanos);
    }
    let (lo, hi) = answered_window(since_nanos, until_nanos);
    split_window(
        if empty.before { lo } else { since_nanos },
        if empty.after { hi } else { until_nanos },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One minute, in the units everything below is written in.
    const MIN: u64 = BUCKET_NANOS;

    /// Every case the split has to get right, checked by hand.
    ///
    /// The failure this guards against does not look like a failure. An
    /// interior a minute too wide with edges that stop where they always did
    /// counts one minute of rows twice, and returns a total that is larger
    /// than the truth by an amount nobody has any reason to question. The
    /// cases are enumerated with their answers written out, instead of
    /// derived: a second implementation of `ceil` and `floor` here would
    /// agree with the first one's bugs.
    #[test]
    fn split_window_covers_the_window_exactly_once() {
        // (since, until, interior, head, tail)
        type Case = (
            u64,
            u64,
            Option<(u32, u32)>,
            Option<(u64, u64)>,
            Option<(u64, u64)>,
        );
        let cases: Vec<(&str, Case)> = vec![
            (
                "both edges on a minute -- today's fast path, and it must not move",
                (10 * MIN, 13 * MIN - 1, Some((10, 12)), None, None),
            ),
            (
                "starts mid-minute, ends on one",
                (
                    10 * MIN + 40 * 1_000_000_000,
                    13 * MIN - 1,
                    Some((11, 12)),
                    Some((10 * MIN + 40 * 1_000_000_000, 11 * MIN - 1)),
                    None,
                ),
            ),
            (
                "starts on a minute, ends mid-minute",
                (
                    10 * MIN,
                    12 * MIN + 30 * 1_000_000_000,
                    Some((10, 11)),
                    None,
                    Some((12 * MIN, 12 * MIN + 30 * 1_000_000_000)),
                ),
            ),
            (
                "both edges mid-minute -- the `--since 15m` shape",
                (
                    10 * MIN + 40 * 1_000_000_000,
                    12 * MIN + 30 * 1_000_000_000,
                    Some((11, 11)),
                    Some((10 * MIN + 40 * 1_000_000_000, 11 * MIN - 1)),
                    Some((12 * MIN, 12 * MIN + 30 * 1_000_000_000)),
                ),
            ),
            (
                "exactly two whole minutes",
                (10 * MIN, 12 * MIN - 1, Some((10, 11)), None, None),
            ),
            (
                // No whole minute fits, so there is one edge and not two: the
                // head and the tail would be halves of the same minute and
                // would overlap.
                "wholly inside one minute",
                (
                    10 * MIN + 10,
                    10 * MIN + 20,
                    None,
                    None,
                    Some((10 * MIN + 10, 10 * MIN + 20)),
                ),
            ),
            (
                "one nanosecond wide",
                (
                    10 * MIN + 7,
                    10 * MIN + 7,
                    None,
                    None,
                    Some((10 * MIN + 7, 10 * MIN + 7)),
                ),
            ),
            (
                // A minute short of containing a whole one: it starts one
                // nanosecond after minute 10 begins and ends one before minute
                // 11 does.
                "a minute wide but on no minute",
                (
                    10 * MIN + 1,
                    11 * MIN,
                    None,
                    None,
                    Some((10 * MIN + 1, 11 * MIN)),
                ),
            ),
            (
                "the whole of minute zero",
                (0, MIN - 1, Some((0, 0)), None, None),
            ),
            (
                // `until` inside the first minute there is: the correction that
                // finds the last whole minute has to stop at zero, not wrap.
                "ends inside minute zero",
                (0, 30, None, None, Some((0, 30))),
            ),
            (
                "an unbounded upper edge",
                (
                    10 * MIN,
                    u64::MAX,
                    Some((10, bucket_of(u64::MAX))),
                    None,
                    None,
                ),
            ),
            (
                "an empty window",
                (10 * MIN, 10 * MIN - 1, None, None, None),
            ),
        ];

        for (what, (since, until, interior, head, tail)) in cases {
            let got = split_window(since, until);
            assert_eq!(
                got,
                WindowSplit {
                    interior,
                    head,
                    tail
                },
                "{what}: split of [{since}, {until}]"
            );
            // And the three parts really are the window, once. Stated as its
            // own claim because the table above is what a reader checks and
            // this is what the callers depend on.
            let mut spans: Vec<(u64, u64)> = got.edges().collect();
            if let Some((from, to)) = got.interior {
                spans.push((bucket_start(from), bucket_end(to)));
            }
            spans.sort_unstable();
            if since > until {
                assert!(
                    spans.is_empty(),
                    "{what}: an empty window covered something"
                );
                continue;
            }
            assert_eq!(
                spans[0].0, since,
                "{what}: the cover does not start at since"
            );
            assert_eq!(
                spans[spans.len() - 1].1,
                until,
                "{what}: the cover does not end at until"
            );
            for pair in spans.windows(2) {
                assert_eq!(
                    pair[0].1.wrapping_add(1),
                    pair[1].0,
                    "{what}: {:?} and {:?} leave a gap or overlap",
                    pair[0],
                    pair[1]
                );
            }
        }
    }

    /// A minute in the interior is a minute a counter answers without widening.
    ///
    /// The property the whole split rests on, said in terms of the function
    /// that decides what a counter covers: every bucket the split calls
    /// interior is one [`answered_window`] would return unchanged.
    #[test]
    fn every_interior_minute_lies_wholly_inside_the_window() {
        for since in [0u64, 1, 59, MIN, MIN + 1, 7 * MIN + 33, 90 * MIN - 1] {
            for width in [1u64, 59, MIN - 1, MIN, MIN + 1, 3 * MIN, 3 * MIN + 17] {
                let until = since + width;
                let split = split_window(since, until);
                let Some((from, to)) = split.interior else {
                    continue;
                };
                let (lo, hi) = answered_window(bucket_start(from), bucket_end(to));
                assert_eq!(
                    (lo, hi),
                    (bucket_start(from), bucket_end(to)),
                    "[{since}, {until}]: the counters would widen the interior"
                );
                assert!(
                    lo >= since && hi <= until,
                    "[{since}, {until}]: interior [{lo}, {hi}] leaves the window"
                );
            }
        }
    }

    /// One second, for writing the cases below.
    const SEC: u64 = 1_000_000_000;

    /// The widening is exactly what the answered window adds: the two parts and
    /// the window between them are the answered window, once, with no gap.
    #[test]
    fn the_widening_is_what_the_answered_window_adds() {
        // (what, since, until, before, after)
        type Case = (
            &'static str,
            u64,
            u64,
            Option<(u64, u64)>,
            Option<(u64, u64)>,
        );
        let cases: [Case; 7] = [
            (
                "both ends mid-minute",
                10 * MIN + 40 * SEC,
                12 * MIN + 30 * SEC,
                Some((10 * MIN, 10 * MIN + 40 * SEC - 1)),
                Some((12 * MIN + 30 * SEC + 1, 13 * MIN - 1)),
            ),
            ("both ends on a minute", 10 * MIN, 13 * MIN - 1, None, None),
            (
                // The edge a block ending at `since - 1` would touch, and one
                // starting at `since` would not.
                "since one nanosecond past a minute",
                10 * MIN + 1,
                13 * MIN - 1,
                Some((10 * MIN, 10 * MIN)),
                None,
            ),
            (
                "until one nanosecond short of a minute's end",
                10 * MIN,
                13 * MIN - 2,
                None,
                Some((13 * MIN - 1, 13 * MIN - 1)),
            ),
            (
                "wholly inside one minute",
                10 * MIN + 10,
                10 * MIN + 20,
                Some((10 * MIN, 10 * MIN + 9)),
                Some((10 * MIN + 21, 11 * MIN - 1)),
            ),
            (
                // The last minute a u64 can name ends at u64::MAX, so an
                // unbounded window has nothing after it to widen over.
                "an unbounded upper edge",
                10 * MIN,
                u64::MAX,
                None,
                None,
            ),
            ("an empty window", 10 * MIN + 5, 10 * MIN + 4, None, None),
        ];
        for (what, since, until, before, after) in cases {
            let w = widening(since, until);
            assert_eq!((w.before, w.after), (before, after), "{what}");
            if since > until {
                continue;
            }
            let (lo, hi) = answered_window(since, until);
            let mut spans: Vec<(u64, u64)> = [w.before, Some((since, until)), w.after]
                .into_iter()
                .flatten()
                .collect();
            spans.sort_unstable();
            assert_eq!(
                spans[0].0, lo,
                "{what}: the parts do not start where it does"
            );
            assert_eq!(
                spans[spans.len() - 1].1,
                hi,
                "{what}: the parts do not end where it does"
            );
            for pair in spans.windows(2) {
                assert_eq!(
                    pair[0].1 + 1,
                    pair[1].0,
                    "{what}: {pair:?} leave a gap or overlap"
                );
            }
        }
    }

    /// Every way the two ends can fold, checked by hand.
    ///
    /// The cases a fold changes the shape of the split in are the ones worth
    /// writing out: a window inside one minute gains an interior only when
    /// both of its parts are empty, and two partial minutes with one empty
    /// part become one whole minute and one edge.
    #[test]
    fn folding_answers_an_edge_minute_whole_only_where_its_part_is_empty() {
        let since = 10 * MIN + 40 * SEC;
        let until = 12 * MIN + 30 * SEC;
        let empty = |before, after| EmptyWidening { before, after };
        // (what, since, until, empty, interior, head, tail)
        type Case = (
            &'static str,
            u64,
            u64,
            EmptyWidening,
            Option<(u32, u32)>,
            Option<(u64, u64)>,
            Option<(u64, u64)>,
        );
        let cases: Vec<Case> = vec![
            (
                "nothing known: the plain split",
                since,
                until,
                empty(false, false),
                Some((11, 11)),
                Some((since, 11 * MIN - 1)),
                Some((12 * MIN, until)),
            ),
            (
                "both parts empty: no edge left",
                since,
                until,
                empty(true, true),
                Some((10, 12)),
                None,
                None,
            ),
            (
                "only the part before since is empty",
                since,
                until,
                empty(true, false),
                Some((10, 11)),
                None,
                Some((12 * MIN, until)),
            ),
            (
                "only the part after until is empty",
                since,
                until,
                empty(false, true),
                Some((11, 12)),
                Some((since, 11 * MIN - 1)),
                None,
            ),
            (
                "inside one minute, both parts empty: the minute is the answer",
                10 * MIN + 10 * SEC,
                10 * MIN + 20 * SEC,
                empty(true, true),
                Some((10, 10)),
                None,
                None,
            ),
            (
                // Grown at one end only, the window still holds no whole
                // minute, so it stays one edge: the grown one.
                "inside one minute, one part empty",
                10 * MIN + 10 * SEC,
                10 * MIN + 20 * SEC,
                empty(true, false),
                None,
                None,
                Some((10 * MIN, 10 * MIN + 20 * SEC)),
            ),
            (
                "two partial minutes, the first one's part empty",
                10 * MIN + 40 * SEC,
                11 * MIN + 30 * SEC,
                empty(true, false),
                Some((10, 10)),
                None,
                Some((11 * MIN, 11 * MIN + 30 * SEC)),
            ),
            (
                "two partial minutes, the second one's part empty",
                10 * MIN + 40 * SEC,
                11 * MIN + 30 * SEC,
                empty(false, true),
                Some((11, 11)),
                Some((10 * MIN + 40 * SEC, 11 * MIN - 1)),
                None,
            ),
            (
                // Nothing to widen over, so nothing to fold, whatever is said.
                "both ends on a minute",
                10 * MIN,
                13 * MIN - 1,
                empty(true, true),
                Some((10, 12)),
                None,
                None,
            ),
            (
                "an empty window stays empty",
                10 * MIN + 5,
                10 * MIN + 4,
                empty(true, true),
                None,
                None,
                None,
            ),
        ];
        for (what, since, until, empty, interior, head, tail) in cases {
            let got = split_window_folding(since, until, empty);
            assert_eq!(
                got,
                WindowSplit {
                    interior,
                    head,
                    tail
                },
                "{what}"
            );
            if since > until {
                continue;
            }
            // What the cut covers beyond the window is only ever a part the
            // caller said is empty. That is the claim the fold rests on.
            let w = widening(since, until);
            let mut spans: Vec<(u64, u64)> = got.edges().collect();
            if let Some((from, to)) = got.interior {
                spans.push((bucket_start(from), bucket_end(to)));
            }
            spans.sort_unstable();
            let (lo, hi) = (spans[0].0, spans[spans.len() - 1].1);
            let allowed_lo = match (empty.before, w.before) {
                (true, Some((part_lo, _))) => part_lo,
                _ => since,
            };
            let allowed_hi = match (empty.after, w.after) {
                (true, Some((_, part_hi))) => part_hi,
                _ => until,
            };
            assert_eq!(
                (lo, hi),
                (allowed_lo, allowed_hi),
                "{what}: the cut covers [{lo}, {hi}]"
            );
            for pair in spans.windows(2) {
                assert_eq!(
                    pair[0].1 + 1,
                    pair[1].0,
                    "{what}: {pair:?} leave a gap or overlap"
                );
            }
        }
    }
}
