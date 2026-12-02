//! The forwarding link: which block a sequence named, and what never got
//! there.
//!
//! A collector's copy of this store is built from sequences on a wire, and
//! this is the local half of that: the mapping that makes a dropped block
//! re-offerable, the counters that say what was lost anyway, and the sender
//! credentials the receiver authenticates. One file because they answer one
//! question between them: has anything this store holds failed to reach
//! upstream, and can it still be sent.

use super::Store;
use anyhow::Result;
use rusqlite::params;
use std::path::Path;

/// One row of `forward_senders`, as `logpress auth list` renders it.
#[derive(Debug, Clone)]
pub struct SenderRow {
    pub sender_id: String,
    pub label: String,
    pub created_at: i64,
    pub revoked_at: Option<i64>,
    pub last_seen: Option<i64>,
    pub tenant: Option<String>,
}

/// A stored block read back out, with everything a forward frame needs.
///
/// Not a [`SealedBlock`]: the blooms are not here, since
/// `net::forwarder::block_frame` omits both (a reseal receiver discards and
/// rebuilds them), and neither are the per-column statistics, which
/// describe a seal that already happened.
#[derive(Debug)]
pub struct StoredBlock {
    pub ts_min: u64,
    pub ts_max: u64,
    pub n_events: u64,
    pub raw_bytes: u64,
    pub services: Vec<String>,
    pub payload: Vec<u8>,
}

/// Blocks the forwarding path did not deliver on its first attempt, by reason.
///
/// Every one of these is a block the local store still holds and the
/// upstream copy does not. Counted separately from the ingest tally: this
/// is not an ingest event at all (nothing was refused and nothing was
/// dropped from this store), and the first two need a number a person can
/// look at, not only a `warn` line. See [`ForwardLoss`].
pub(crate) const FORWARD_DROPPED_BLOCKS: &str = "forward_dropped_blocks";
pub(crate) const FORWARD_OVERSIZE_BLOCKS: &str = "forward_oversize_blocks";
pub(crate) const FORWARD_UNRESOLVED_BLOCKS: &str = "forward_unresolved_blocks";
pub(crate) const FORWARD_BACKFILLED_BLOCKS: &str = "forward_backfilled_blocks";
pub(crate) const FORWARD_SUPERSEDED_BLOCKS: &str = "forward_superseded_blocks";

/// What forwarding has had to re-offer, and what it could not.
///
/// Cumulative and persistent, like [`crate::IngestCounters`], for the same
/// reason: the question these answer is "has this link ever lost
/// anything", which a figure that resets on restart cannot answer.
///
/// `dropped` and `oversize` are recoveries, not losses: the block is
/// re-offered from local storage on the next connection, and `backfilled`
/// counts the ones that were. `unresolved` is the only remaining loss, and
/// it is the number that matters: a sequence whose block the store can no
/// longer produce is a hole in the upstream copy. Nonzero means data this
/// store holds will never reach the collector.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ForwardLoss {
    /// Blocks evicted from the send queue when it went over its byte budget.
    pub dropped: u64,
    /// Blocks skipped because the framed block exceeded what the receiver said
    /// it would accept. A skip path with the same consequence as a drop.
    pub oversize: u64,
    /// Sequences the store could not rebuild: the block was compacted away or
    /// its day file expired. These are permanent holes, and naming them is the
    /// difference between a known one and a silent one.
    pub unresolved: u64,
    /// Blocks read back out of local storage and offered again.
    pub backfilled: u64,
    /// Blocks discarded from the send queue because the upstream's resume mark
    /// covered them.
    ///
    /// Not loss in normal operation: a session that ends with blocks
    /// written but unacknowledged puts them back on the queue, and if the
    /// receiver had in fact stored them, its mark says so on the next
    /// connection and they are correctly dropped. A steady trickle here is
    /// the protocol working.
    ///
    /// Counted because it is the only accounting of what a peer's word
    /// removes from this queue: the sender authenticates to the receiver,
    /// but the receiver proves nothing to the sender, so a number that
    /// jumps by the size of the whole queue is a receiver claiming
    /// durability it does not have.
    pub superseded: u64,
}

impl ForwardLoss {
    /// Whether anything here is worth printing.
    pub fn is_quiet(&self) -> bool {
        *self == ForwardLoss::default()
    }
}

impl Store {
    /// What forwarding has failed to deliver, as the last writer left it.
    pub fn load_forward_loss(&self) -> Result<ForwardLoss> {
        Ok(ForwardLoss {
            dropped: self.counter(FORWARD_DROPPED_BLOCKS)?,
            oversize: self.counter(FORWARD_OVERSIZE_BLOCKS)?,
            unresolved: self.counter(FORWARD_UNRESOLVED_BLOCKS)?,
            backfilled: self.counter(FORWARD_BACKFILLED_BLOCKS)?,
            superseded: self.counter(FORWARD_SUPERSEDED_BLOCKS)?,
        })
    }

    /// Write back only the forward counters that moved. See
    /// [`Store::save_ingest_counters`], which this mirrors exactly.
    pub fn save_forward_loss(
        &mut self,
        published: &mut ForwardLoss,
        now: &ForwardLoss,
    ) -> Result<()> {
        self.publish_counter(FORWARD_DROPPED_BLOCKS, now.dropped, &mut published.dropped)?;
        self.publish_counter(
            FORWARD_OVERSIZE_BLOCKS,
            now.oversize,
            &mut published.oversize,
        )?;
        self.publish_counter(
            FORWARD_UNRESOLVED_BLOCKS,
            now.unresolved,
            &mut published.unresolved,
        )?;
        self.publish_counter(
            FORWARD_BACKFILLED_BLOCKS,
            now.backfilled,
            &mut published.backfilled,
        )?;
        self.publish_counter(
            FORWARD_SUPERSEDED_BLOCKS,
            now.superseded,
            &mut published.superseded,
        )?;
        Ok(())
    }

    /// Record which stored block a forwarded sequence named.
    ///
    /// Written beside the `forward.block_seq` high-water mark, in
    /// `Writer::offer_upstream`, and it is the whole of what makes a dropped
    /// block recoverable: the mark alone says how far the counter has got and
    /// nothing about what any of its values meant.
    pub fn record_forward_block(
        &mut self,
        seq: u64,
        day: u32,
        block_id: i64,
        n_events: u64,
    ) -> Result<()> {
        self.meta.execute(
            "INSERT INTO forward_blocks(seq, day, block_id, n_events) VALUES (?1,?2,?3,?4)
             ON CONFLICT(seq) DO UPDATE SET day = excluded.day,
                                            block_id = excluded.block_id,
                                            n_events = excluded.n_events",
            params![seq as i64, day as i64, block_id, n_events as i64],
        )?;
        Ok(())
    }

    /// `(day, block_id, n_events)` for a forwarded sequence, or `None` when the
    /// mapping is gone.
    pub fn forward_block(&self, seq: u64) -> Result<Option<(u32, i64, u64)>> {
        let mut q = self
            .meta
            .prepare("SELECT day, block_id, n_events FROM forward_blocks WHERE seq = ?1")?;
        let mut rows = q.query(params![seq as i64])?;
        Ok(match rows.next()? {
            Some(r) => Some((
                r.get::<_, i64>(0)? as u32,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)? as u64,
            )),
            None => None,
        })
    }

    /// The oldest sequence `forward_blocks` can still answer for, or `None`
    /// when it holds nothing.
    ///
    /// The floor on what a backfill is worth asking about. See
    /// `net::forwarder::ForwardState::low_seq`.
    pub fn lowest_forward_block(&self) -> Result<Option<u64>> {
        let mut q = self.meta.prepare("SELECT min(seq) FROM forward_blocks")?;
        let mut rows = q.query([])?;
        Ok(match rows.next()? {
            Some(r) => r.get::<_, Option<i64>>(0)?.map(|v| v as u64),
            None => None,
        })
    }

    /// Forget the sequences that named blocks now merged away.
    ///
    /// One sequence is one block on the wire. A merged block holds the events
    /// of several, so re-offering it under any one of their sequences would
    /// send the others' events a second time, under a sequence the receiver
    /// may already have acknowledged: exactly the duplicate its resume mark
    /// exists to suppress. Dropping the mapping turns that into a reported
    /// hole, which is recoverable, instead of silent duplication, which is
    /// not.
    pub fn forget_forward_blocks(&mut self, day: u32, blocks: &[i64]) -> Result<usize> {
        let mut del = self
            .meta
            .prepare("DELETE FROM forward_blocks WHERE day = ?1 AND block_id = ?2")?;
        let mut removed = 0;
        for id in blocks {
            removed += del.execute(params![day as i64, id])?;
        }
        Ok(removed)
    }

    /// Read one stored block back, with everything a forward frame needs.
    ///
    /// `None` when the block is no longer there: retention deleted its day
    /// file, or it was merged away by a pass that did not get as far as
    /// removing the mapping row.
    pub fn stored_block(&self, day: u32, block_id: i64) -> Result<Option<StoredBlock>> {
        if !self.day_path(day).is_file() {
            return Ok(None);
        }
        let conn = self.open_day_readonly(day)?;
        let mut q = conn.prepare(
            "SELECT ts_min, ts_max, n_events, raw_bytes, services, payload
             FROM blocks WHERE id = ?1",
        )?;
        let mut rows = q.query(params![block_id])?;
        let Some(r) = rows.next()? else {
            return Ok(None);
        };
        let services: String = r.get(4)?;
        Ok(Some(StoredBlock {
            ts_min: r.get::<_, i64>(0)? as u64,
            ts_max: r.get::<_, i64>(1)? as u64,
            n_events: r.get::<_, i64>(2)? as u64,
            raw_bytes: r.get::<_, i64>(3)? as u64,
            // Written as `services.join(",")`, so an empty column means no
            // services, not one service with an empty name.
            services: match services.is_empty() {
                true => Vec::new(),
                false => services.split(',').map(str::to_string).collect(),
            },
            payload: r.get(5)?,
        }))
    }

    /// Register a sender that may forward blocks into this store.
    ///
    /// Takes the *hash*, never the secret: the caller mints the credential,
    /// prints the secret once, and drops it. Nothing here has ever seen it.
    pub fn add_sender(&mut self, sender_id: &str, secret_hash: &[u8], label: &str) -> Result<()> {
        self.meta.execute(
            "INSERT INTO forward_senders(sender_id, secret_hash, label, created_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                sender_id,
                secret_hash,
                label,
                logpress_util::time::now_unix_secs()
            ],
        )?;
        Ok(())
    }

    /// Every registered sender, revoked ones included, newest first.
    pub fn senders(&self) -> Result<Vec<SenderRow>> {
        let mut q = self.meta.prepare(
            "SELECT sender_id, label, created_at, revoked_at, last_seen, tenant
             FROM forward_senders ORDER BY created_at DESC",
        )?;
        let rows = q
            .query_map([], |r| {
                Ok(SenderRow {
                    sender_id: r.get(0)?,
                    label: r.get(1)?,
                    created_at: r.get(2)?,
                    revoked_at: r.get(3)?,
                    last_seen: r.get(4)?,
                    tenant: r.get(5)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Revoke a sender. Returns false if there was no such sender.
    ///
    /// An UPDATE, not a DELETE: a refused connection should be able to say
    /// the credential was revoked, not that it never existed, and an
    /// operator should be able to see that it once did.
    pub fn revoke_sender(&mut self, sender_id: &str) -> Result<bool> {
        let n = self.meta.execute(
            "UPDATE forward_senders SET revoked_at = ?2
             WHERE sender_id = ?1 AND revoked_at IS NULL",
            params![sender_id, logpress_util::time::now_unix_secs()],
        )?;
        Ok(n > 0)
    }
}

// The two `forward_senders` lookups a handshake makes are free functions
// taking `&Path`, not `Store` methods. The doc below says the table is
// opened per handshake, not cached; going through `Store::open_readonly`
// would add its `is_file` check and its "not a logpress data directory"
// message to a security path that wants neither, and would invite a caller
// to keep the `Store` around, which is the one thing that sentence rules
// out.

/// The stored hash for an active credential, or `None`.
///
/// Opened per handshake, not cached. `logpress auth revoke` prints "It is
/// refused from its next connection onward", and a cached table would make
/// that sentence false until a restart. A handshake happens once per
/// connection, not once per block, so what it costs is a SQLite open on a
/// path that already runs a TCP accept.
///
/// A revoked credential reads as absent. The distinction is not reported
/// to the peer: "wrong credential" and "revoked credential" are the same
/// answer on the wire, and the difference belongs in the receiver's log.
pub fn sender_secret_hash(dir: &Path, sender_id: &str) -> Result<Option<Vec<u8>>> {
    if !logpress_config::is_sender_id(sender_id) {
        return Ok(None);
    }
    let conn = super::handle::open_meta_readonly(dir)?;
    let mut q = conn.prepare(
        "SELECT secret_hash FROM forward_senders WHERE sender_id = ?1 AND revoked_at IS NULL",
    )?;
    let mut rows = q.query([sender_id])?;
    match rows.next()? {
        Some(r) => Ok(Some(r.get(0)?)),
        None => Ok(None),
    }
}

/// How many credentials could authenticate right now.
///
/// The number a network ingest endpoint refuses to bind on when it is zero:
/// every forwarder would be refused, so binding would advertise a port that
/// cannot accept anything while looking exactly like one that can.
pub fn active_senders(dir: &Path) -> Result<usize> {
    let conn = super::handle::open_meta_readonly(dir)?;
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM forward_senders WHERE revoked_at IS NULL",
        [],
        |r| r.get(0),
    )?;
    Ok(n.max(0) as usize)
}
