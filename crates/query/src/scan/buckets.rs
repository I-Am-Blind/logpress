//! Histogram bucketing: choosing a width, then filling it from a block.

use super::*;

/// The most buckets a histogram will hold before the width is the problem.
///
/// Stands between a mistyped `--histogram 1s` and an allocation the size of
/// the range; past this, the fix is a wider width, not more memory.
pub(super) const MAX_BUCKETS: u64 = 100_000;

/// Dense per-bucket counts for a time histogram.
///
/// Not sized from the query window: a far `--since` with a fine
/// `--histogram` and no `--until` implies an enormous bucket count even
/// when the store holds only an afternoon, and finding the store's real
/// span would mean opening every day file. The vector instead spans the
/// timestamps that actually arrive, growing at either end since `--order
/// desc` walks blocks backwards.
pub(super) struct Buckets {
    pub(super) width_ns: u64,
    /// The bucket number of `counts[0]`; see [`Buckets::index_of`].
    pub(super) first: u64,
    pub(super) counts: VecDeque<u64>,
}

impl Buckets {
    pub(super) fn new(width_ns: u64) -> Self {
        Buckets {
            // Zero width only happens when no histogram was asked for, and
            // nothing then calls `index_of`; clamped anyway to avoid a
            // divide-by-zero panic.
            width_ns: width_ns.max(1),
            first: 0,
            counts: VecDeque::new(),
        }
    }

    /// The bucket a timestamp falls in, numbered on the clock.
    ///
    /// Bucket `k` of width `w` is `[k * w, (k + 1) * w)` epoch nanoseconds,
    /// regardless of the query's window; `k * w` is its label. The window
    /// only clips: rows outside it are filtered out before reaching here, so
    /// the first and last buckets can be partial.
    ///
    /// One grid for every window lets a minute counter fall in exactly one
    /// bucket of any whole-minute width, and a block's cached buckets serve
    /// every window that contains the block.
    pub(super) fn index_of(&self, time_ns: u64) -> u64 {
        time_ns / self.width_ns
    }

    pub(super) fn add(&mut self, index: u64, n: u64) -> Result<()> {
        if self.counts.is_empty() {
            self.first = index;
            self.counts.push_back(0);
        }
        if index < self.first {
            let grow = self.first - index;
            self.check_span(self.counts.len() as u64 + grow)?;
            for _ in 0..grow {
                self.counts.push_front(0);
            }
            self.first = index;
        }
        let slot = index - self.first;
        if slot >= self.counts.len() as u64 {
            self.check_span(slot + 1)?;
            self.counts.resize(slot as usize + 1, 0);
        }
        self.counts[slot as usize] += n;
        Ok(())
    }

    /// Refuse a histogram too wide to hold, naming a width to try instead.
    ///
    /// Naming one matters: `--since 30d --histogram 1s` is 2.6 million
    /// buckets and reads like an ordinary request, so "too many buckets"
    /// alone leaves the operator guessing at what to try next.
    ///
    /// Both numbers in the message are floors: the scan stops at the
    /// ceiling and never learns how much range was left behind it, and
    /// finding out would mean the pass over every day file this query path
    /// exists to avoid.
    pub(super) fn check_span(&self, wanted: u64) -> Result<()> {
        if wanted > MAX_BUCKETS {
            anyhow::bail!(
                "a {} histogram over this range needs at least {wanted} buckets, and \
                 {MAX_BUCKETS} is the most one can hold. Try --histogram {} or wider, or \
                 narrow the range with --since and --until.",
                logpress_util::time::format_duration(self.width_ns),
                logpress_util::time::format_duration(wider_width(
                    self.width_ns.saturating_mul(wanted)
                )),
            );
        }
        Ok(())
    }

    /// Adds another set of counts into these, bucket by bucket.
    ///
    /// Both sides share a `--histogram` width, so a bucket index means the
    /// same thing in both. Empty buckets are skipped rather than added: a
    /// block covering one minute of a wide range would otherwise grow this
    /// vector to the whole range on the first merge.
    pub(super) fn merge(&mut self, other: Buckets) -> Result<()> {
        for (i, n) in other.counts.into_iter().enumerate() {
            if n > 0 {
                self.add(other.first + i as u64, n)?;
            }
        }
        Ok(())
    }

    /// The non-empty buckets, as index and count.
    ///
    /// What [`into_map`](Buckets::into_map) returns without consuming the
    /// buckets, so one block's counts can be stored and still merged.
    pub(super) fn nonzero(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        let first = self.first;
        self.counts
            .iter()
            .enumerate()
            .filter(|(_, n)| **n > 0)
            .map(move |(i, n)| (first + i as u64, *n))
    }

    /// The counts as the sparse map the renderers read, empty buckets dropped.
    ///
    /// Dropping them keeps a rendered histogram exactly what it was before the
    /// counts went dense: a bar per bucket that holds something.
    pub(super) fn into_map(self) -> BTreeMap<u64, u64> {
        let first = self.first;
        self.counts
            .into_iter()
            .enumerate()
            .filter(|(_, n)| *n > 0)
            .map(|(i, n)| (first + i as u64, n))
            .collect()
    }
}

/// The narrowest width `--histogram` accepts that fits `span_ns` into
/// [`MAX_BUCKETS`].
///
/// A ladder rather than arithmetic, because the answer is going to be retyped
/// by a person: `--histogram 5m` is a suggestion, `--histogram 287s` is a
/// puzzle.
pub(super) fn wider_width(span_ns: u64) -> u64 {
    const SECOND: u64 = 1_000_000_000;
    const LADDER: [u64; 15] = [
        SECOND,
        5 * SECOND,
        15 * SECOND,
        30 * SECOND,
        60 * SECOND,
        5 * 60 * SECOND,
        15 * 60 * SECOND,
        30 * 60 * SECOND,
        3_600 * SECOND,
        3 * 3_600 * SECOND,
        6 * 3_600 * SECOND,
        12 * 3_600 * SECOND,
        86_400 * SECOND,
        7 * 86_400 * SECOND,
        30 * 86_400 * SECOND,
    ];
    let needed = span_ns / MAX_BUCKETS + 1;
    LADDER
        .iter()
        .copied()
        .find(|w| *w >= needed)
        // Past a month, whole days rather than a unit the flag does not take.
        .unwrap_or_else(|| needed.div_ceil(86_400 * SECOND) * 86_400 * SECOND)
}

/// Bucket the counted rows of a block whose timestamps never go backwards.
///
/// Rows inside the time window are then one contiguous run, as is each
/// bucket's share of them, so the whole aggregate is a boundary search and
/// a popcount between boundaries: the time predicate ANDed with the match
/// mask analytically, with no bucket costing a pass over rows it lacks.
///
/// Empty buckets cost nothing either: each search lands on the next bucket
/// that has a row, so the loop turns once per bucket with a row, not once
/// per bucket in the range.
pub(super) fn bucket_sorted_block(
    d: &logpress_codec::block::DecodedBlock,
    since: u64,
    until: u64,
    buckets: &mut Buckets,
) -> Result<u64> {
    let times = &d.times;
    let lo = gallop(times, 0, since);
    let hi = match until.checked_add(1) {
        Some(after) => gallop(times, lo, after),
        None => times.len(),
    };
    let mut total = 0;
    let mut i = lo;
    while i < hi {
        let bucket = buckets.index_of(times[i]);
        // Where the next bucket starts, or the window's end if a u64 cannot
        // hold one. Either way it is above `times[i]`, so the loop advances.
        let j = match bucket
            .checked_add(1)
            .and_then(|b| b.checked_mul(buckets.width_ns))
        {
            Some(end) => gallop(times, i, end).min(hi),
            None => hi,
        };
        let n = d.counted.count_range(i, j);
        if n > 0 {
            buckets.add(bucket, n)?;
            total += n;
        }
        i = j;
    }
    Ok(total)
}

/// Bucket the counted rows of a block that arrived out of time order.
///
/// OTLP does not promise ordered batches and nothing here reorders them, so
/// a block can hold a timestamp older than the one before it. The window is
/// then not a range of rows, so every set bit is checked individually.
pub(super) fn bucket_unsorted_block(
    d: &logpress_codec::block::DecodedBlock,
    since: u64,
    until: u64,
    buckets: &mut Buckets,
) -> Result<u64> {
    let mut total = 0;
    for i in d.counted.ones() {
        let Some(&time) = d.times.get(i) else {
            continue;
        };
        if time < since || time > until {
            continue;
        }
        let bucket = buckets.index_of(time);
        buckets.add(bucket, 1)?;
        total += 1;
    }
    Ok(total)
}

/// The first index at or after `from` whose time is not below `target`, in a
/// slice sorted from `from` onwards.
///
/// Galloping rather than a binary search over the whole slice: consecutive
/// bucket boundaries are usually a few rows apart, so doubling out from where
/// the last one landed costs a handful of probes where a fresh binary search
/// costs log2(n) of them every time.
pub(super) fn gallop(times: &[u64], from: usize, target: u64) -> usize {
    if from >= times.len() {
        return times.len();
    }
    let mut lo = from;
    let mut step = 1;
    while lo + step < times.len() && times[lo + step] < target {
        lo += step;
        step *= 2;
    }
    // Everything below `lo` is below `target`, and `lo + step` is either past
    // the end or at or above it, so the answer is in this window.
    let hi = (lo + step).min(times.len());
    lo + times[lo..hi].partition_point(|t| *t < target)
}
