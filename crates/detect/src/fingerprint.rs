//! Request path fingerprints: one number for the code path a request took.
//!
//! Hashes the sequence of mined template ids a request's log lines carry,
//! using the existing trace id for grouping. Two problems make a raw hash of
//! that sequence too narrow: loops repeat lines a variable number of times,
//! and concurrent work is logged in whatever order it finished in. [`Canon`]
//! is the ladder of fixes for both, and [`Registry`] is where paths are
//! counted rather than stored per request.
//!
//! # Loops
//!
//! Three retries and four retries are the same path taken a different
//! number of times, but the raw sequences differ, so the raw hashes differ.
//! [`Canon::Runs`] collapses a repeated adjacent token to one. [`Canon::Cycles`]
//! extends that to a repeated adjacent *block* of up to `MAX_CYCLE` tokens, so
//! a two-line loop body, one line entering an iteration and one leaving it,
//! collapses too: nothing in `A B A B A B` is adjacent to a copy of itself,
//! which run-length collapse cannot see.
//!
//! # Concurrency
//!
//! Work done at the same time arrives in whatever order it finished in. An
//! order-sensitive hash over a concurrent region invents paths that differ in
//! nothing: three replicas writing in parallel produce 3! orderings of one
//! path.
//!
//! **A concurrent region cannot be detected, and nothing here tries.** A log
//! line carries one timestamp, not an interval, and two lines from different
//! processes are stamped by two clocks that were never synchronised, so even
//! their order is not a fact.
//!
//! **Order is only observable within one emitter.** Two lines written by one
//! process are ordered by the code that wrote them; two lines written by
//! different processes are ordered by nothing but two unsynchronised clocks.
//! So [`Canon::Regions`] hashes each emitter's own lines in order and combines
//! the emitters as a multiset. The emitter identity itself is not in the
//! hash: how many emitters took part, and what each did, is.
//!
//! The emitter has to be an identity that recurs: a service and a host recur
//! across requests, where a thread, a goroutine or a task id does not and
//! would just add noise.
//!
//! # Storage
//!
//! [`Registry`] stores one row per *path*, never per request. A path first
//! seen on day one and taken a million times since is one lifetime row plus
//! one counter per time bucket it appeared in.

use logpress_codec::hash::fnv1a64;
use std::collections::HashMap;

/// Longest repeated block [`Canon::Cycles`] will collapse.
///
/// Four covers the loop bodies that occur: one line per iteration, an
/// enter/exit pair, and a three or four line body. Raising it costs a pass over
/// the sequence per extra length and collapses shapes that are no longer
/// obviously one loop.
pub(crate) const MAX_CYCLE: usize = 4;

/// One log line of a request, as the fingerprint sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Step {
    /// The mined template id, from ingest.
    pub template_id: u32,
    /// Who wrote the line: in this store the interned `(service, host)` pair.
    /// `0` where the line does not say, which puts every step in one region.
    pub emitter: u32,
}

impl Step {
    /// A step from an emitter that is not identified.
    pub fn new(template_id: u32) -> Self {
        Step {
            template_id,
            emitter: 0,
        }
    }

    /// A step and the emitter that wrote it.
    pub fn from(template_id: u32, emitter: u32) -> Self {
        Step {
            template_id,
            emitter,
        }
    }
}

/// How a sequence of steps becomes one number.
///
/// The variants are a ladder, each discarding more than the one above it.
/// Which rung is right is a property of the logs, not of the code, so all
/// of them are here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Canon {
    /// The raw template id sequence. Keeps every repetition and every
    /// interleaving, so a loop and a race each mint fresh paths. The baseline
    /// the others have to beat.
    Sequence,
    /// Adjacent repeats of one template collapsed to one.
    Runs,
    /// Adjacent repeats of a block of up to `MAX_CYCLE` templates collapsed
    /// to one copy.
    Cycles,
    /// [`Canon::Cycles`] within each emitter's own lines, combined across
    /// emitters as a multiset. The only rung that survives concurrency.
    Regions,
    /// The set of distinct templates, with order and multiplicity both gone.
    /// Not a path — it is the floor of the ladder, and it is here to show how
    /// much of the collapse is the canonicalisation doing its job and how much
    /// is there being no order information in the logs at all.
    Set,
}

/// One canonicalised request path.
///
/// The hash is [`fnv1a64`], which is this store's stable hash: a fingerprint is
/// a registry key that outlives the process, so it may not move between builds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Fingerprint(pub u64);

impl std::fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:016x}", self.0)
    }
}

/// The fingerprint of one request.
pub fn fingerprint(steps: &[Step], canon: Canon) -> Fingerprint {
    let mut scratch = Vec::new();
    fingerprint_with(steps, canon, &mut scratch)
}

/// [`fingerprint`], reusing the caller's scratch buffer.
///
/// Worth handing back because this runs once per request: the buffer holds
/// the canonicalised token sequence between calls.
pub fn fingerprint_with(steps: &[Step], canon: Canon, scratch: &mut Vec<u32>) -> Fingerprint {
    if canon == Canon::Regions {
        return Fingerprint(regions_digest(steps, scratch));
    }
    scratch.clear();
    scratch.extend(steps.iter().map(|s| s.template_id));
    match canon {
        Canon::Sequence => {}
        Canon::Runs => collapse(scratch, 1),
        Canon::Cycles => collapse(scratch, MAX_CYCLE),
        Canon::Set => {
            scratch.sort_unstable();
            scratch.dedup();
        }
        Canon::Regions => unreachable!("handled above"),
    }
    Fingerprint(digest(scratch))
}

/// The canonical token sequence a fingerprint is taken over, for a caller
/// that wants to see the path instead of just naming it.
pub fn canonical(steps: &[Step], canon: Canon) -> Vec<u32> {
    let mut out = Vec::new();
    if canon == Canon::Regions {
        let mut region = Vec::new();
        for emitter in emitters(steps) {
            region.clear();
            region.extend(
                steps
                    .iter()
                    .filter(|s| s.emitter == emitter)
                    .map(|s| s.template_id),
            );
            collapse(&mut region, MAX_CYCLE);
            out.extend_from_slice(&region);
        }
        return out;
    }
    out.extend(steps.iter().map(|s| s.template_id));
    match canon {
        Canon::Sequence => {}
        Canon::Runs => collapse(&mut out, 1),
        Canon::Cycles => collapse(&mut out, MAX_CYCLE),
        Canon::Set => {
            out.sort_unstable();
            out.dedup();
        }
        Canon::Regions => unreachable!("handled above"),
    }
    out
}

/// Collapse adjacent repeats of any block up to `max_cycle` tokens long, in
/// place.
///
/// One left-to-right pass, trying the shortest period first: `A A A`
/// collapses as a run before it can be read as a two-token cycle, and
/// `A B A B` is not mistaken for two interleaved copies of `A` and `B`.
///
/// Safe in place because the write cursor never passes the read cursor: each
/// round copies at most `period` tokens and advances the read cursor by at
/// least that much.
///
/// The trap: consuming further copies of the block has to compare against
/// the copy just *written*, not the tokens behind the read cursor, since
/// those may already be partly overwritten. See
/// `tests::cycle_collapse_still_works_after_an_earlier_collapse_moved_the_cursor`.
fn collapse(buf: &mut Vec<u32>, max_cycle: usize) {
    let len = buf.len();
    let (mut read, mut write) = (0usize, 0usize);
    while read < len {
        let mut period = 1;
        while period <= max_cycle {
            if read + 2 * period <= len
                && buf[read..read + period] == buf[read + period..read + 2 * period]
            {
                break;
            }
            period += 1;
        }
        if period > max_cycle {
            buf[write] = buf[read];
            write += 1;
            read += 1;
            continue;
        }
        buf.copy_within(read..read + period, write);
        write += period;
        read += period;
        while read + period <= len && buf[write - period..write] == buf[read..read + period] {
            read += period;
        }
    }
    buf.truncate(write);
}

/// The emitters that wrote this request's lines, in first-appearance order.
///
/// A linear scan, not a set: a request has a handful of emitters, and the
/// order must be the order they appeared in, not whatever order a hash map
/// held them in. The order does not reach the hash, since [`regions_digest`]
/// sorts the per-region digests, but it keeps [`canonical`] readable and
/// reproducible.
fn emitters(steps: &[Step]) -> Vec<u32> {
    let mut out: Vec<u32> = Vec::new();
    for s in steps {
        if !out.contains(&s.emitter) {
            out.push(s.emitter);
        }
    }
    out
}

fn regions_digest(steps: &[Step], scratch: &mut Vec<u32>) -> u64 {
    let mut digests: Vec<u64> = emitters(steps)
        .into_iter()
        .map(|emitter| {
            scratch.clear();
            scratch.extend(
                steps
                    .iter()
                    .filter(|s| s.emitter == emitter)
                    .map(|s| s.template_id),
            );
            collapse(scratch, MAX_CYCLE);
            digest(scratch)
        })
        .collect();
    // Sorted, not xored or summed: xor cancels two identical regions to
    // zero, and summing loses the boundary between regions.
    digests.sort_unstable();
    let mut bytes = Vec::with_capacity(digests.len() * 8);
    for d in digests {
        bytes.extend_from_slice(&d.to_le_bytes());
    }
    fnv1a64(&bytes)
}

fn digest(tokens: &[u32]) -> u64 {
    let mut bytes = Vec::with_capacity(tokens.len() * 4);
    for t in tokens {
        bytes.extend_from_slice(&t.to_le_bytes());
    }
    fnv1a64(&bytes)
}

/// What a path has done, over its whole life.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PathStats {
    /// Timestamp of the first request ever seen on this path.
    pub first_seen_nanos: u64,
    /// Timestamp of the most recent one.
    pub last_seen_nanos: u64,
    /// Requests on this path since it was first seen.
    pub lifetime_count: u64,
}

/// Counts per `(route, fingerprint, time bucket)`, and a lifetime row per
/// `(route, fingerprint)`.
///
/// No fingerprint is stored per request, for the same reason there is no
/// per-minute counter per template: the per-request form is a row per
/// event, and the aggregate is the point. A path taken a million times is
/// one lifetime row and one counter per bucket it appeared in.
///
/// The lifetime rows are bounded by the number of distinct paths; the
/// bucketed counts are bounded by distinct paths times buckets, which is the
/// part that can run away.
#[derive(Debug)]
pub struct Registry {
    bucket_nanos: u64,
    paths: HashMap<(u32, Fingerprint), PathStats>,
    buckets: HashMap<(u32, Fingerprint, u32), u64>,
}

impl Registry {
    /// A registry bucketing counts at `bucket_nanos`.
    pub fn new(bucket_nanos: u64) -> Self {
        assert!(bucket_nanos > 0, "bucket size must be positive");
        Registry {
            bucket_nanos,
            paths: HashMap::new(),
            buckets: HashMap::new(),
        }
    }

    /// Record one request. Returns the path's stats *including* this request,
    /// so a caller can act on `lifetime_count == 1` without a second lookup.
    pub fn observe(&mut self, route: u32, fp: Fingerprint, ts_nanos: u64) -> PathStats {
        let bucket = (ts_nanos / self.bucket_nanos) as u32;
        *self.buckets.entry((route, fp, bucket)).or_insert(0) += 1;
        let stats = self.paths.entry((route, fp)).or_insert(PathStats {
            first_seen_nanos: ts_nanos,
            last_seen_nanos: ts_nanos,
            lifetime_count: 0,
        });
        stats.first_seen_nanos = stats.first_seen_nanos.min(ts_nanos);
        stats.last_seen_nanos = stats.last_seen_nanos.max(ts_nanos);
        stats.lifetime_count += 1;
        *stats
    }

    /// When this path was first taken, or `None` if it never has been.
    ///
    /// Reads one hash map entry: no block is opened, no column is decoded,
    /// and the answer survives even after the day file the first request
    /// lived in is gone under retention.
    ///
    /// Only `tests/fingerprint.rs` and `examples/path-fingerprints.rs` call
    /// this directly; `logpress detect` gets the same answer from
    /// [`Registry::observe`].
    #[allow(dead_code)]
    pub fn first_seen(&self, route: u32, fp: Fingerprint) -> Option<u64> {
        self.paths.get(&(route, fp)).map(|s| s.first_seen_nanos)
    }

    /// Everything known about a path.
    pub fn stats(&self, route: u32, fp: Fingerprint) -> Option<PathStats> {
        self.paths.get(&(route, fp)).copied()
    }

    /// Paths first taken within `[from, to)`, newest first.
    ///
    /// Half-open on the upper edge, like [`Registry::count_in`] and unlike
    /// `rollup_1m`; see there for what a caller holding a closed `until` owes
    /// this.
    ///
    /// "New path" is not an alert on its own: a single added logging
    /// statement makes every path through its function new at once, so
    /// existence is a poor signal and rate is the one to build on. This is
    /// the query that lets a rate rule say which new paths are also busy.
    pub fn first_seen_between(&self, from: u64, to: u64) -> Vec<(u32, Fingerprint, PathStats)> {
        let mut out: Vec<(u32, Fingerprint, PathStats)> = self
            .paths
            .iter()
            .filter(|(_, s)| s.first_seen_nanos >= from && s.first_seen_nanos < to)
            .map(|(&(route, fp), &s)| (route, fp, s))
            .collect();
        out.sort_by(|a, b| {
            b.2.first_seen_nanos
                .cmp(&a.2.first_seen_nanos)
                .then(a.0.cmp(&b.0))
                .then(a.1.cmp(&b.1))
        });
        out
    }

    /// Requests on this path in `[from, to)`, from the bucket counters.
    ///
    /// Whole buckets only: a window that cuts a bucket in half counts the
    /// whole bucket, so the grain has to divide the windows the rules ask
    /// for.
    ///
    /// **The upper edge is half-open, where `rollup_1m`'s is closed.** A
    /// caller holding a closed `until` must pass `until + 1` here;
    /// `detect::cmd`'s `paths_seen` is the one place that does it.
    pub fn count_in(&self, route: u32, fp: Fingerprint, from: u64, to: u64) -> u64 {
        let first = from / self.bucket_nanos;
        let last = to.saturating_sub(1) / self.bucket_nanos;
        (first..=last)
            .filter_map(|b| self.buckets.get(&(route, fp, b as u32)))
            .sum()
    }

    /// The busiest paths on a route, most-taken first.
    pub fn top(&self, route: u32, n: usize) -> Vec<(Fingerprint, PathStats)> {
        let mut out: Vec<(Fingerprint, PathStats)> = self
            .paths
            .iter()
            .filter(|(&(r, _), _)| r == route)
            .map(|(&(_, fp), &s)| (fp, s))
            .collect();
        out.sort_by(|a, b| {
            b.1.lifetime_count
                .cmp(&a.1.lifetime_count)
                .then(a.0.cmp(&b.0))
        });
        out.truncate(n);
        out
    }

    /// Distinct `(route, fingerprint)` pairs: the lifetime row count.
    pub fn path_rows(&self) -> usize {
        self.paths.len()
    }

    /// Distinct `(route, fingerprint, bucket)` triples: the counter row count.
    pub fn bucket_rows(&self) -> usize {
        self.buckets.len()
    }

    /// Every lifetime row, for a caller writing them out.
    pub fn iter_paths(&self) -> impl Iterator<Item = (u32, Fingerprint, PathStats)> + '_ {
        self.paths.iter().map(|(&(r, fp), &s)| (r, fp, s))
    }

    /// Every bucket counter, for a caller writing them out.
    ///
    /// Only `examples/path-fingerprints.rs` calls this, to measure the
    /// registry's storage cost; nothing in the binary persists a registry
    /// yet.
    #[allow(dead_code)]
    pub fn iter_buckets(&self) -> impl Iterator<Item = (u32, Fingerprint, u32, u64)> + '_ {
        self.buckets.iter().map(|(&(r, fp, b), &n)| (r, fp, b, n))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seq(ids: &[u32]) -> Vec<Step> {
        ids.iter().map(|&id| Step::new(id)).collect()
    }

    fn with_emitters(pairs: &[(u32, u32)]) -> Vec<Step> {
        pairs.iter().map(|&(t, e)| Step::from(t, e)).collect()
    }

    #[test]
    fn the_same_sequence_is_the_same_fingerprint() {
        let a = fingerprint(&seq(&[1, 2, 3]), Canon::Sequence);
        let b = fingerprint(&seq(&[1, 2, 3]), Canon::Sequence);
        assert_eq!(a, b);
    }

    #[test]
    fn a_different_sequence_is_a_different_fingerprint() {
        let a = fingerprint(&seq(&[1, 2, 3]), Canon::Sequence);
        let b = fingerprint(&seq(&[1, 3, 2]), Canon::Sequence);
        assert_ne!(a, b);
    }

    /// The naive hash gets this wrong: a loop that ran three times and one that
    /// ran four are one path, and `Sequence` calls them two.
    #[test]
    fn a_loop_is_one_path_however_many_times_it_ran() {
        let three = seq(&[1, 2, 2, 2, 3]);
        let four = seq(&[1, 2, 2, 2, 2, 3]);

        assert_ne!(
            fingerprint(&three, Canon::Sequence),
            fingerprint(&four, Canon::Sequence),
            "the naive hash is supposed to get this wrong"
        );
        assert_eq!(
            fingerprint(&three, Canon::Runs),
            fingerprint(&four, Canon::Runs)
        );
        assert_eq!(canonical(&three, Canon::Runs), vec![1, 2, 3]);
    }

    /// A loop whose body is two lines. Run-length collapse does nothing at all
    /// here, because no token is adjacent to a copy of itself.
    #[test]
    fn a_two_line_loop_body_needs_cycle_collapse() {
        let two = seq(&[9, 1, 2, 1, 2, 8]);
        let five = seq(&[9, 1, 2, 1, 2, 1, 2, 1, 2, 1, 2, 8]);

        assert_ne!(
            fingerprint(&two, Canon::Runs),
            fingerprint(&five, Canon::Runs),
            "run-length collapse is supposed to get this wrong"
        );
        assert_eq!(
            fingerprint(&two, Canon::Cycles),
            fingerprint(&five, Canon::Cycles)
        );
        assert_eq!(canonical(&five, Canon::Cycles), vec![9, 1, 2, 8]);
    }

    #[test]
    fn cycle_collapse_keeps_a_block_that_does_not_repeat() {
        assert_eq!(
            canonical(&seq(&[1, 2, 3, 1, 2, 4]), Canon::Cycles),
            vec![1, 2, 3, 1, 2, 4]
        );
    }

    #[test]
    fn cycle_collapse_takes_the_shortest_period_first() {
        // `A A A A` is one repeated token, not two copies of `A A`; the
        // shortest-period rule stops `A A A` from leaving a stray copy behind.
        assert_eq!(canonical(&seq(&[7, 7, 7]), Canon::Cycles), vec![7]);
        assert_eq!(canonical(&seq(&[7, 7, 7, 7]), Canon::Cycles), vec![7]);
    }

    /// A run collapse early in the sequence moves the write cursor behind
    /// the read cursor; every cycle after it still has to work.
    #[test]
    fn cycle_collapse_still_works_after_an_earlier_collapse_moved_the_cursor() {
        assert_eq!(
            canonical(&seq(&[1, 1, 2, 3, 2, 3]), Canon::Cycles),
            vec![1, 2, 3]
        );
        assert_eq!(
            canonical(&seq(&[1, 1, 1, 2, 3, 2, 3, 2, 3, 4]), Canon::Cycles),
            vec![1, 2, 3, 4]
        );
        assert_eq!(
            canonical(
                &seq(&[5, 6, 5, 6, 7, 7, 7, 8, 9, 8, 9, 8, 9]),
                Canon::Cycles
            ),
            vec![5, 6, 7, 8, 9]
        );
    }

    /// Checks the in-place collapse against a slow, obviously correct one
    /// that allocates, over ten thousand random sequences, not just the
    /// cases someone thought of.
    #[test]
    fn the_in_place_collapse_agrees_with_a_reference_that_does_not() {
        fn reference(src: &[u32], max_cycle: usize) -> Vec<u32> {
            let mut out = Vec::new();
            let mut i = 0;
            while i < src.len() {
                let mut period = 1;
                while period <= max_cycle {
                    if i + 2 * period <= src.len()
                        && src[i..i + period] == src[i + period..i + 2 * period]
                    {
                        break;
                    }
                    period += 1;
                }
                if period > max_cycle {
                    out.push(src[i]);
                    i += 1;
                    continue;
                }
                let block = src[i..i + period].to_vec();
                out.extend_from_slice(&block);
                i += period;
                while i + period <= src.len() && src[i..i + period] == block[..] {
                    i += period;
                }
            }
            out
        }

        let mut state: u64 = 0x2545_f491_4f6c_dd1d;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _ in 0..10_000 {
            let len = (next() % 24) as usize;
            let alphabet = 2 + (next() % 4) as u32;
            let src: Vec<u32> = (0..len)
                .map(|_| (next() % alphabet as u64) as u32)
                .collect();
            for max_cycle in [1, 2, MAX_CYCLE] {
                let mut buf = src.clone();
                collapse(&mut buf, max_cycle);
                assert_eq!(
                    buf,
                    reference(&src, max_cycle),
                    "src {src:?}, max_cycle {max_cycle}"
                );
            }
        }
    }

    #[test]
    fn a_loop_longer_than_max_cycle_is_left_alone() {
        let body: Vec<u32> = (0..MAX_CYCLE as u32 + 1).collect();
        let twice: Vec<u32> = body.iter().chain(body.iter()).copied().collect();
        assert_eq!(canonical(&seq(&twice), Canon::Cycles), twice);
    }

    /// Three replicas writing in parallel: which one finishes first is a
    /// race, so the six orderings are one path, though the order-sensitive
    /// hash makes them six.
    #[test]
    fn parallel_work_is_one_path_whatever_order_it_finished_in() {
        let a = with_emitters(&[(1, 10), (1, 20), (1, 30), (2, 10), (2, 20), (2, 30)]);
        let b = with_emitters(&[(1, 30), (1, 10), (2, 30), (1, 20), (2, 20), (2, 10)]);

        assert_ne!(
            fingerprint(&a, Canon::Cycles),
            fingerprint(&b, Canon::Cycles),
            "the order-sensitive hash is supposed to get this wrong"
        );
        assert_eq!(
            fingerprint(&a, Canon::Regions),
            fingerprint(&b, Canon::Regions)
        );
    }

    /// The emitters themselves are not the path. The same work on a different
    /// set of hosts is the same path; a store that folded the host in would
    /// mint a fresh path on every deploy that moved a pod.
    #[test]
    fn which_emitters_did_the_work_is_not_part_of_the_path() {
        let here = with_emitters(&[(1, 10), (2, 10), (1, 20), (2, 20)]);
        let there = with_emitters(&[(1, 77), (2, 77), (1, 88), (2, 88)]);
        assert_eq!(
            fingerprint(&here, Canon::Regions),
            fingerprint(&there, Canon::Regions)
        );
    }

    /// Two emitters doing one thing each is not the same as one emitter doing
    /// both, and the combine must not lose that.
    #[test]
    fn how_many_emitters_took_part_is_part_of_the_path() {
        let split = with_emitters(&[(1, 10), (2, 20)]);
        let together = with_emitters(&[(1, 10), (2, 10)]);
        assert_ne!(
            fingerprint(&split, Canon::Regions),
            fingerprint(&together, Canon::Regions)
        );
    }

    /// Two emitters doing identical work must not cancel each other out, which
    /// is what an xor combine does and why this one sorts.
    #[test]
    fn identical_parallel_regions_do_not_cancel() {
        let one = with_emitters(&[(1, 10), (2, 10)]);
        let two = with_emitters(&[(1, 10), (2, 10), (1, 20), (2, 20)]);
        let three = with_emitters(&[(1, 10), (2, 10), (1, 20), (2, 20), (1, 30), (2, 30)]);
        assert_ne!(
            fingerprint(&one, Canon::Regions),
            fingerprint(&two, Canon::Regions)
        );
        assert_ne!(
            fingerprint(&two, Canon::Regions),
            fingerprint(&three, Canon::Regions)
        );
    }

    #[test]
    fn with_no_emitter_regions_is_exactly_cycles() {
        let steps = seq(&[1, 2, 2, 3, 1, 2, 1, 2]);
        assert_eq!(
            fingerprint(&steps, Canon::Regions),
            Fingerprint(regions_digest(&steps, &mut Vec::new()))
        );
        // One region, so the region digest is the cycle digest of the whole
        // sequence, wrapped in the multiset combine of a single element.
        let inner = fingerprint(&steps, Canon::Cycles);
        assert_eq!(
            fingerprint(&steps, Canon::Regions),
            Fingerprint(fnv1a64(&inner.0.to_le_bytes()))
        );
    }

    #[test]
    fn the_set_variant_discards_order_and_multiplicity() {
        assert_eq!(
            fingerprint(&seq(&[1, 2, 3]), Canon::Set),
            fingerprint(&seq(&[3, 2, 1, 1, 2]), Canon::Set)
        );
    }

    #[test]
    fn an_empty_request_has_a_fingerprint() {
        // A trace with no lines is not an error, and every variant must agree
        // on it rather than panicking or dividing by a length.
        for canon in [
            Canon::Sequence,
            Canon::Runs,
            Canon::Cycles,
            Canon::Regions,
            Canon::Set,
        ] {
            let _ = fingerprint(&[], canon);
        }
        assert_eq!(fingerprint(&[], Canon::Sequence), Fingerprint(fnv1a64(&[])));
    }

    #[test]
    fn the_hash_is_frozen() {
        // A fingerprint is a stored registry key, so these values may not move.
        // If this test fails, every registry on disk has been orphaned.
        assert_eq!(
            fingerprint(&seq(&[1, 2, 3]), Canon::Sequence),
            Fingerprint(0xfd1f_0f43_81eb_0395)
        );
        assert_eq!(
            fingerprint(&with_emitters(&[(1, 5), (2, 6)]), Canon::Regions),
            Fingerprint(0x0454_5160_8ee1_1fb1)
        );
    }

    #[test]
    fn the_scratch_buffer_does_not_change_the_answer() {
        let mut scratch = Vec::new();
        let a = fingerprint_with(&seq(&[1, 2, 2, 3]), Canon::Cycles, &mut scratch);
        let b = fingerprint_with(&seq(&[9, 9, 9, 9, 9, 9, 9]), Canon::Cycles, &mut scratch);
        let c = fingerprint_with(&seq(&[1, 2, 2, 3]), Canon::Cycles, &mut scratch);
        assert_eq!(a, c);
        assert_ne!(a, b);
    }

    const MINUTE: u64 = 60_000_000_000;

    #[test]
    fn the_registry_counts_a_path_rather_than_storing_a_request() {
        let mut reg = Registry::new(MINUTE);
        let fp = fingerprint(&seq(&[1, 2, 3]), Canon::Cycles);
        for i in 0..1000 {
            reg.observe(7, fp, i * MINUTE / 10);
        }
        assert_eq!(reg.path_rows(), 1);
        assert_eq!(reg.stats(7, fp).unwrap().lifetime_count, 1000);
        // 1000 requests, ten to a minute, so a hundred buckets and not a
        // thousand rows.
        assert_eq!(reg.bucket_rows(), 100);
    }

    #[test]
    fn first_occurrence_comes_from_the_registry() {
        let mut reg = Registry::new(MINUTE);
        let a = Fingerprint(0xaa);
        let b = Fingerprint(0xbb);
        reg.observe(1, a, 100 * MINUTE);
        reg.observe(1, a, 300 * MINUTE);
        reg.observe(1, b, 200 * MINUTE);

        assert_eq!(reg.first_seen(1, a), Some(100 * MINUTE));
        assert_eq!(reg.first_seen(1, b), Some(200 * MINUTE));
        assert_eq!(reg.first_seen(1, Fingerprint(0xcc)), None);
        assert_eq!(reg.first_seen(2, a), None, "a route it never ran on");

        let new = reg.first_seen_between(150 * MINUTE, 400 * MINUTE);
        assert_eq!(new.len(), 1);
        assert_eq!(new[0].1, b);
    }

    #[test]
    fn out_of_order_arrival_does_not_move_the_first_sighting() {
        let mut reg = Registry::new(MINUTE);
        let fp = Fingerprint(0xaa);
        reg.observe(1, fp, 500 * MINUTE);
        reg.observe(1, fp, 100 * MINUTE);
        let s = reg.stats(1, fp).unwrap();
        assert_eq!(s.first_seen_nanos, 100 * MINUTE);
        assert_eq!(s.last_seen_nanos, 500 * MINUTE);
    }

    #[test]
    fn a_window_count_sums_the_buckets_it_covers() {
        let mut reg = Registry::new(MINUTE);
        let fp = Fingerprint(0xaa);
        for minute in 0..10 {
            for _ in 0..=minute {
                reg.observe(1, fp, minute * MINUTE + 1);
            }
        }
        assert_eq!(reg.count_in(1, fp, 0, 10 * MINUTE), 55);
        assert_eq!(reg.count_in(1, fp, 3 * MINUTE, 5 * MINUTE), 4 + 5);
        assert_eq!(reg.count_in(1, fp, 100 * MINUTE, 200 * MINUTE), 0);
    }

    #[test]
    fn the_busiest_paths_come_out_first() {
        let mut reg = Registry::new(MINUTE);
        for (fp, n) in [(0xaau64, 5), (0xbb, 50), (0xcc, 1)] {
            for _ in 0..n {
                reg.observe(1, Fingerprint(fp), MINUTE);
            }
        }
        reg.observe(2, Fingerprint(0xdd), MINUTE);
        let top = reg.top(1, 2);
        assert_eq!(top.len(), 2, "the other route's path is not on this route");
        assert_eq!(top[0].0, Fingerprint(0xbb));
        assert_eq!(top[1].0, Fingerprint(0xaa));
    }

    #[test]
    fn the_rows_that_come_out_are_the_rows_that_went_in() {
        let mut reg = Registry::new(MINUTE);
        reg.observe(1, Fingerprint(0xaa), MINUTE);
        reg.observe(1, Fingerprint(0xaa), MINUTE + 1);
        reg.observe(1, Fingerprint(0xaa), 5 * MINUTE);
        reg.observe(2, Fingerprint(0xbb), MINUTE);

        let mut paths: Vec<_> = reg
            .iter_paths()
            .map(|(r, fp, s)| (r, fp, s.lifetime_count))
            .collect();
        paths.sort();
        assert_eq!(
            paths,
            vec![(1, Fingerprint(0xaa), 3), (2, Fingerprint(0xbb), 1)]
        );

        let mut buckets: Vec<_> = reg.iter_buckets().collect();
        buckets.sort();
        assert_eq!(
            buckets,
            vec![
                (1, Fingerprint(0xaa), 1, 2),
                (1, Fingerprint(0xaa), 5, 1),
                (2, Fingerprint(0xbb), 1, 1),
            ]
        );
        assert_eq!(
            buckets.iter().map(|b| b.3).sum::<u64>(),
            paths.iter().map(|p| p.2).sum::<u64>(),
            "the two halves of the registry have to agree on how many requests there were"
        );
    }

    #[test]
    fn observe_reports_the_first_sighting_as_it_happens() {
        let mut reg = Registry::new(MINUTE);
        let fp = Fingerprint(0xaa);
        assert_eq!(reg.observe(1, fp, MINUTE).lifetime_count, 1);
        assert_eq!(reg.observe(1, fp, MINUTE).lifetime_count, 2);
    }
}
