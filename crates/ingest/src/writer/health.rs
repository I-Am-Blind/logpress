//! Whether the store is accepting writes, and saying so once per episode
//! rather than once per attempt.

use super::*;
use std::sync::atomic::Ordering;

/// Whether the store is refusing writes right now, shared between the writer
/// that knows and whatever reports it.
///
/// One `AtomicBool` behind an `Arc`, and it is a named type, not a bare
/// `Arc<AtomicBool>`, for the reason `logpress_util`'s module doc gives about
/// four copies of a four-line function: `set` and `stalled` say which
/// direction each call site is going, and a bool passed around unnamed is one
/// inverted `load` away from reporting a healthy store during an outage.
///
/// Created by [`Writer`], because the writer exists before the process knows
/// whether anything will report its health. A reader handed one that nothing
/// publishes into simply reads false forever, which is the right answer for
/// a `Writer`-less test.
#[derive(Clone, Debug, Default)]
pub struct StoreStall(Arc<std::sync::atomic::AtomicBool>);

impl StoreStall {
    pub fn new() -> StoreStall {
        StoreStall::default()
    }

    /// Publish the writer's current verdict. Called on the writer thread, on
    /// the same cadence as the group commit.
    ///
    /// `Relaxed` for the same reason every counter this crate exposes is: this
    /// orders nothing else and is read by a scraper on another thread whose
    /// notion of "now" is a whole scrape interval wide. A tick's staleness is
    /// invisible next to that.
    pub fn set(&self, stalled: bool) {
        self.0.store(stalled, Ordering::Relaxed);
    }

    /// Whether the store was refusing writes as of the writer's last tick.
    pub fn stalled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

impl Writer {
    /// Whether the store is refusing writes right now.
    ///
    /// Two conditions and not one, because they are reached by two routes. A
    /// block waiting in `pending` is a `write_block` that failed, which
    /// `seal_if_any` can hit from `apply_batch` without the tick ever seeing
    /// it; a non-zero stall is the tick's own view, which also covers a
    /// `wal.sync` that will not return. Either one means nothing accepted
    /// here can be made durable, which is the only question the callers of
    /// this ask.
    pub(super) fn store_is_stalled(&self) -> bool {
        self.pending.is_some() || self.stall.consecutive() > 0
    }

    /// Publish [`Writer::store_is_stalled`] where a reader on another thread
    /// can see it.
    ///
    /// Called after the outcome of a tick or an early commit has been folded
    /// into `stall`, and from both of those sites, not from inside `tick`.
    /// `tick` returns on the first `?`, and the first thing it does is
    /// `store_pending`, which is precisely what fails when the store is
    /// refusing, so a publish at the end of `tick` would be skipped by every
    /// tick that had something to report and would leave the gauge reading
    /// zero for the whole outage.
    pub(super) fn publish_stall(&self) {
        self.store_stall.set(self.store_is_stalled());
    }

    /// Say that the store refused a write, at a cadence that does not itself
    /// become the problem.
    ///
    /// The failure this exists for is a full disk, which fails every tick,
    /// ten times a second, for as long as it lasts. A line per failure would
    /// be 864,000 lines a day, every one saying what the first said, so only
    /// the 1st, 2nd, 4th ... 1,024th and every 1,024th after are logged (see
    /// [`logpress_util::stall`]).
    ///
    /// SQLite says "database or disk is full" and the filesystem says
    /// `ENOSPC`, but neither says how much room there is or whether the disk
    /// is even the cause: a quota, a read-only remount and a permissions
    /// change all look similar. The first line of an episode carries the
    /// free bytes and the directory they were measured against.
    ///
    /// These `tracing` calls pass fields, not one formatted sentence: with
    /// `logging.format = "json"`, `consecutive` and `stalled_secs` are
    /// top-level JSON numbers, so "page me when nothing has been stored for
    /// a minute" is a threshold rule, not a regular expression over prose.
    /// It is not a metric and not a probe; `docs/CONFIGURATION.md` says so
    /// under `[retention]` instead of letting the field imply a signal that
    /// is not there.
    pub(super) fn note_store_failure(&mut self, e: &anyhow::Error) {
        let Some(f) = self.stall.failed() else {
            return;
        };
        let refused = self.refused_records;
        if f.is_first() {
            let dir = self.store.dir().to_path_buf();
            let free = logpress_util::limits::free_disk_bytes(&dir);
            tracing::error!(
                consecutive = f.consecutive,
                free_bytes = free.unwrap_or(u64::MAX),
                data_dir = %dir.display(),
                "the store will not accept writes: {e:#}. {} free on {}. Records are being \
                 refused rather than buffered, nothing accepted since the last successful \
                 seal is queryable yet, and the write-ahead log is no longer being truncated. \
                 Free space in that directory, or lower retention.max_age_days.",
                match free {
                    Some(n) => logpress_util::fmt::byte_size(n),
                    None => "an unknown amount of space".to_string(),
                },
                dir.display(),
            );
            return;
        }
        tracing::error!(
            consecutive = f.consecutive,
            stalled_secs = f.elapsed.as_secs(),
            refused_records = refused,
            "the store has refused every write for {} ({} attempts) and has turned away {} \
             record(s): {e:#}",
            logpress_util::time::format_duration(f.elapsed.as_nanos() as u64),
            f.consecutive,
            refused,
        );
    }

    /// Say that it is working again. This is the line that closes the incident.
    pub(super) fn note_store_ok(&mut self) {
        let Some(r) = self.stall.recovered() else {
            return;
        };
        let refused = std::mem::take(&mut self.refused_records);
        tracing::info!(
            failures = r.failures,
            stalled_secs = r.elapsed.as_secs(),
            refused_records = refused,
            "the store is accepting writes again after {} and {} failed attempt(s); {} \
             record(s) were refused while it was not",
            logpress_util::time::format_duration(r.elapsed.as_nanos() as u64),
            r.failures,
            refused,
        );
    }

    /// Copy the writer's counters into the store, for `logpress stats` to read.
    ///
    /// On the tick, not per record, and only what moved: a SQLite write per
    /// dropped line would make a filtered stream cost more than an
    /// unfiltered one, backwards from what filtering is for. A write that
    /// fails leaves the counter unpublished and is retried on the next tick.
    pub(super) fn publish_counters(&mut self) {
        // Held lines that were thrown away are folded in here, not where
        // they were thrown away, because the hold has no way of knowing
        // whether it is replaying a log. `Writer::recover` empties the tally
        // instead of counting it.
        for (band, n) in self.capture.trace.take_discarded().iter().enumerate() {
            self.counters.capture_dropped[band] += n;
        }
        if self.dropped_records != self.dropped_published
            && self
                .store
                .set_counter("dropped_records", self.dropped_records)
                .is_ok()
        {
            self.dropped_published = self.dropped_records;
        }
        // The forwarding link's own losses. Three of the four are incremented
        // by the forwarder task on the runtime and read out of the shared
        // state here, because that task owns no store and `logpress stats`
        // reads counters out of one.
        if let Some(q) = &self.forward {
            use std::sync::atomic::Ordering;
            let st = q.state();
            let now = logpress_store::ForwardLoss {
                dropped: st.dropped.load(Ordering::Relaxed),
                oversize: st.oversize.load(Ordering::Relaxed),
                superseded: st.superseded.load(Ordering::Relaxed),
                backfilled: st.backfilled.load(Ordering::Relaxed),
                unresolved: self.forward_unresolved,
            };
            if let Err(e) = self
                .store
                .save_forward_loss(&mut self.forward_loss_published, &now)
            {
                tracing::debug!("could not publish the forwarding counters: {e:#}");
            }
        }
        self.capture.trace.counts.copy_into(&mut self.counters);
        let now = self.counters;
        if let Err(e) = self
            .store
            .save_ingest_counters(&mut self.counters_published, &now)
        {
            // Debug, not warn: this runs ten times a second, and the previous
            // tick has already said whatever there is to say.
            tracing::debug!("could not publish the ingest counters: {e:#}");
        }
    }
}
