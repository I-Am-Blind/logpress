//! The writer's outbox: the queue the forwarder drains, and the counters both
//! ends of it share.
//!
//! Here, not beside the forwarder, because the writer is the end that
//! outlives a connection. It holds the queue from the moment the process
//! starts, seeds these counters out of the store and publishes them back into
//! it on every tick, and goes on doing all three when no forwarder is
//! configured at all.

use super::Msg;
use logpress_wire::outbound::Outbound;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use tokio::sync::mpsc;

/// What the forwarder has thrown away, and how far the writer has got.
///
/// Shared, not reported by the forwarder itself, because the forwarder owns
/// no store and `logpress stats` reads counters out of one. The writer
/// holds the other end through [`SendQueue`] and publishes these on its
/// tick, exactly as it publishes the ingest counters.
///
/// Loaded from the store when the writer attaches, so the tally is
/// cumulative across restarts: the question these answer, "has this link
/// ever lost anything," cannot be answered by a figure that resets.
#[derive(Debug, Default)]
pub struct ForwardState {
    /// Blocks evicted from the send queue because it was over its byte budget.
    pub dropped: AtomicU64,
    /// Blocks skipped because the framed block was larger than the receiver
    /// said it would accept. A silent skip path with the same consequence as a
    /// drop.
    pub oversize: AtomicU64,
    /// Blocks read back out of local storage and offered again.
    pub backfilled: AtomicU64,
    /// Blocks discarded from the queue because the upstream's resume mark
    /// covered them. See `store::ForwardLoss::superseded`.
    pub superseded: AtomicU64,
    /// The highest sequence the writer has minted, so a session can tell how
    /// far its own store's sequence runs without asking over a channel.
    ///
    /// Seeded from the persisted `forward.block_seq` when the writer attaches,
    /// so a session that opens before the first seal of this process still
    /// knows what the previous one got to.
    pub high_seq: AtomicU64,
    /// The lowest sequence `forward_blocks` can still answer for.
    ///
    /// The floor on what is worth asking about.
    ///
    /// The mapping table's oldest row need not reach back to the first block
    /// ever forwarded: retention can prune old rows, and a fresh table starts
    /// empty while `block_seq` already reads in the millions. Without a floor,
    /// a receiver resuming from zero would make this end ask about every
    /// sequence with no row, one channel round trip each, and warn about every
    /// one.
    ///
    /// Seeded to `high_seq + 1` when the table is empty, meaning "nothing below
    /// the next block I seal", and lowered to the table's own minimum when it
    /// is not.
    pub low_seq: AtomicU64,
}

/// Bounded queue between the writer thread and the forwarder task.
///
/// Bounded in bytes, not blocks, because block size is configurable and a
/// count would bound the wrong thing. Full means drop the oldest: the newest
/// block is the one most likely still to matter, and the dropped one is
/// recoverable from local storage.
///
/// Carries the reverse channel as well. The forwarder task is constructed
/// before the writer's own inbox exists (whoever spawns it does so before
/// the writer seals its first block), so the backfill sender cannot be
/// handed in at spawn time. It is created here instead, and the receiver
/// travels to the writer inside this value, the one thing that already
/// makes that trip.
#[derive(Debug)]
pub struct SendQueue {
    tx: mpsc::UnboundedSender<Outbound>,
    state: Arc<ForwardState>,
    backfill: Option<mpsc::UnboundedReceiver<Msg>>,
}

impl SendQueue {
    /// Build one. Called once, by whoever spawns the forwarder.
    ///
    /// A constructor, not public fields, because `backfill` is `Some`
    /// exactly once: the receiver leaves through [`SendQueue::take_backfill`]
    /// and there is no second one to put back.
    pub fn new(
        tx: mpsc::UnboundedSender<Outbound>,
        state: Arc<ForwardState>,
        backfill: mpsc::UnboundedReceiver<Msg>,
    ) -> SendQueue {
        SendQueue {
            tx,
            state,
            backfill: Some(backfill),
        }
    }

    pub fn send(&self, item: Outbound) {
        // An error means the forwarder task has gone. Ingest continues either
        // way; that is the whole contract.
        let _ = self.tx.send(item);
    }

    pub fn state(&self) -> &Arc<ForwardState> {
        &self.state
    }

    /// The writer's end of the backfill channel, once.
    pub fn take_backfill(&mut self) -> Option<mpsc::UnboundedReceiver<Msg>> {
        self.backfill.take()
    }
}
