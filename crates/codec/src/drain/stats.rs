//! What a leaf scan cost, counted in comparisons, not time, so the
//! number does not depend on the machine.

use super::*;

/// What the leaf scan has cost since the miner was built.
///
/// A leaf is searched once per line that reaches one, and that search is the
/// miner's hot loop. These counts say how much of it the pruning skipped, in a
/// figure that does not move when the machine does: `offered` is what a scan
/// with no early exit would have compared, `compared` is what this one did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScanStats {
    /// Lines that reached a leaf.
    pub scans: u64,
    /// Candidates those leaves held.
    pub offered: u64,
    /// Candidates the scan reached before it stopped.
    pub visited: u64,
    /// Candidates the scan compared tokens for.
    pub compared: u64,
    /// Candidates the word fingerprint ruled out, which would otherwise have
    /// cost a string walk each.
    pub fingerprinted: u64,
    /// Token positions those comparisons actually looked at.
    ///
    /// Lower than `compared` times the template length would suggest, since
    /// `matched_tokens` stops comparing a candidate's tokens as soon as it
    /// cannot reach the threshold.
    pub tokens_compared: u64,
    /// Nanoseconds inside `Miner::mine_masked`, or 0 when the timer is off.
    ///
    /// Gated by `LOGPRESS_INGEST_PHASES=1`: two `Instant::now()` calls per
    /// scan are not free on a path that runs hundreds of thousands of times
    /// a second. See [`phases_on`].
    pub mine_ns: u64,
}

/// [`ScanStats`] as the miner accumulates it.
///
/// Atomic so a `Miner` can be shared across threads; `Relaxed` because
/// nothing reads these to make a decision. Added up once per scan instead of
/// once per candidate, to keep the hot loop free of them.
#[derive(Debug, Default)]
pub(super) struct ScanCounters {
    pub(super) scans: AtomicU64,
    pub(super) offered: AtomicU64,
    pub(super) visited: AtomicU64,
    pub(super) compared: AtomicU64,
    pub(super) fingerprinted: AtomicU64,
    pub(super) tokens_compared: AtomicU64,
    pub(super) mine_ns: AtomicU64,
}

impl ScanCounters {
    pub(super) fn record(
        &self,
        offered: u64,
        visited: u64,
        compared: u64,
        finger: u64,
        tokens: u64,
    ) {
        self.scans.fetch_add(1, Ordering::Relaxed);
        self.offered.fetch_add(offered, Ordering::Relaxed);
        self.visited.fetch_add(visited, Ordering::Relaxed);
        self.compared.fetch_add(compared, Ordering::Relaxed);
        self.fingerprinted.fetch_add(finger, Ordering::Relaxed);
        self.tokens_compared.fetch_add(tokens, Ordering::Relaxed);
    }

    pub(super) fn snapshot(&self) -> ScanStats {
        ScanStats {
            scans: self.scans.load(Ordering::Relaxed),
            offered: self.offered.load(Ordering::Relaxed),
            visited: self.visited.load(Ordering::Relaxed),
            compared: self.compared.load(Ordering::Relaxed),
            fingerprinted: self.fingerprinted.load(Ordering::Relaxed),
            tokens_compared: self.tokens_compared.load(Ordering::Relaxed),
            mine_ns: self.mine_ns.load(Ordering::Relaxed),
        }
    }
}

/// Whether `LOGPRESS_INGEST_PHASES=1` asked for wall-clock phase timing.
///
/// Read once and cached, since a `getenv` per call would cost more than the
/// timing it gates. Opt-in, since the timer itself costs enough to skew what
/// it measures.
pub fn phases_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("LOGPRESS_INGEST_PHASES").as_deref() == Ok("1"))
}
