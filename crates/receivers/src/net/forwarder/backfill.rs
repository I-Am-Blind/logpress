//! Asking the writer to rebuild one block from the store.

use super::*;

/// Ask the writer to rebuild one block from the store.
///
/// One block per request: this is answered on the writer thread, the
/// ingest bottleneck, so a backfill must be something ingest can be made
/// to do a little of, not a batch it has to finish.
///
/// `None` means the sequence is gone for good: no mapping row, or a mapping
/// row whose block has been compacted away or expired. The writer counts
/// and names it, since it is the end that knows which of those it was and
/// how many events went with it. Nothing is retried here: a sequence the
/// store cannot produce now will not produce it later.
pub(super) async fn request_block(
    writer: &mpsc::UnboundedSender<Msg>,
    seq: u64,
    state: &ForwardState,
) -> Option<Outbound> {
    let (reply, answer) = oneshot::channel();
    if writer.send(Msg::Backfill { seq, reply }).is_err() {
        // The writer thread has stopped, which is the end of the process. Not
        // a hole: nothing more will be forwarded either way.
        return None;
    }
    // Bounded, because waiting here is not free: the queue is not drained
    // while this is outstanding. The writer answers on its next pass
    // through the loop, at least ten times a second on a live one.
    match tokio::time::timeout(BACKFILL_TIMEOUT, answer).await {
        Ok(Ok(Some(item))) => {
            state.backfilled.fetch_add(1, Ordering::Relaxed);
            Some(*item)
        }
        Ok(Ok(None)) => None,
        Ok(Err(_)) => None,
        Err(_) => {
            tracing::warn!(
                "the writer did not answer a backfill request for block {seq} within {:?}; \
                 it will be asked for again on the next connection",
                BACKFILL_TIMEOUT
            );
            None
        }
    }
}

/// How long a backfill request may hold the send loop.
///
/// Generous: the writer answers between messages, and a writer busy enough to
/// take seconds is one whose blocks are more urgent than this repair.
const BACKFILL_TIMEOUT: Duration = Duration::from_secs(30);
