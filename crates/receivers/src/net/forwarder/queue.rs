//! The bounded send queue: both of its ends, its byte budget, and what it
//! has thrown away.

use super::*;

/// Add to the send queue, dropping oldest when it is full.
///
/// Bounded in bytes, not blocks, since block size is configurable and a
/// count would bound the wrong thing. Full means drop the oldest: the
/// newest block is the one most likely still to matter, and the dropped
/// one is still in local storage.
///
/// Applied on every path that enqueues, including a connected-but-stalled
/// upstream, or the queue would grow without limit while connected, the one
/// case the bound exists for.
///
/// No backpressure: the queue drops by contract (stated in this module's
/// header, in [`SendQueue::send`] and in `Writer::offer_upstream`), so a
/// collector that is down cannot stall local ingest. A drop is recoverable
/// and recorded: the block is read back out of the store before anything
/// above it goes out, and the counter says how often that has been needed.
///
/// The queue is popped from the front, so the block dropped here is always
/// the lowest unsent sequence: the send loop needs only a low-water mark to
/// find it again, and a hole is always refilled before its successors go
/// out. The receiver's mark is cumulative, so that ordering is what stops it
/// moving past a gap.
pub(super) fn enqueue(
    pending: &mut VecDeque<Outbound>,
    queued_bytes: &mut usize,
    item: Outbound,
    max: usize,
    state: &ForwardState,
) {
    *queued_bytes += item.weight();
    pending.push_back(item);
    // Named as a range, not one line per block: going over budget usually
    // sheds several at once, and a warning per block turns the one event an
    // operator needs to see into a wall.
    let mut range: Option<(u64, u64)> = None;
    let mut n = 0u64;
    while *queued_bytes > max {
        match pending.pop_front() {
            Some(dropped) => {
                *queued_bytes = queued_bytes.saturating_sub(dropped.weight());
                let r = range.get_or_insert((dropped.block_seq, dropped.block_seq));
                r.0 = r.0.min(dropped.block_seq);
                r.1 = r.1.max(dropped.block_seq);
                n += 1;
            }
            None => break,
        }
    }
    if let Some((first, last)) = range {
        let total = state.dropped.fetch_add(n, Ordering::Relaxed) + n;
        tracing::warn!(
            "forward queue full, dropped {n} block(s), sequences {first}..={last} — they \
             stay in local storage and are re-read from it on the next opportunity. \
             {total} block(s) dropped so far; `logpress stats` reports that and whether \
             any could not be re-read."
        );
    }
}
