//! Collecting rows into a page, and what to do with one that cannot be
//! decoded.

use super::*;

/// What the header walk decided about one block of a batch.
///
/// Three states rather than a `bool`: the cache must tell apart a block the
/// probe ruled out, which has a real empty answer worth storing, from one
/// that could not be read, which has no answer at all.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Take {
    /// Decode it.
    Decode,
    /// The `--contains` probe ruled it out without decoding it.
    Pruned,
    /// Its own bytes could not be read, and [`QueryOpts::skip_corrupt`] said
    /// to carry on without it.
    Corrupt,
}

/// One block would not read: pass over it, or give up on the query.
///
/// The whole policy for [`QueryOpts::skip_corrupt`] in one place, reached
/// from three call sites: the header walk, the `--contains` probe, and the
/// decode itself.
///
/// `Err` passes through unchanged when skipping was not asked for, or when
/// the failure was not this block's own bytes (a day file that will not
/// open, a template table that will not load, a stack-frame fetch that
/// failed). A [`logpress_codec::CodecError`] in the chain is what tells the
/// two apart: nothing else raises one except reading a payload.
pub(super) fn skip_or_fail(
    st: &mut QueryStats,
    opts: &QueryOpts,
    row: &logpress_store::BlockRow,
    e: anyhow::Error,
) -> Result<()> {
    let block_bytes = e.chain().any(|c| c.is::<logpress_codec::CodecError>());
    if !opts.skip_corrupt || !block_bytes {
        return Err(e);
    }
    let what = format!("{e:#}");
    // Once per block, at `warn`: the answer's count says how many were
    // skipped, but only the log says which, which an operator repairing the
    // store needs.
    tracing::warn!(
        "block {} of day {} could not be read and was skipped: {what}. \
         The events it holds are missing from this answer, which asked to be \
         served past unreadable blocks. `logpress reindex` decodes every block \
         in the store and is how to find the rest of the damage.",
        row.id,
        row.day,
    );
    st.blocks_skipped_corrupt += 1;
    if st.first_corrupt.is_none() {
        st.first_corrupt = Some(what);
    }
    Ok(())
}

/// Takes a block back out of the decode counters.
///
/// `blocks_decoded` and `bytes_decoded` are added during the header walk,
/// before the payload reaches a thread, since that is where the probe's
/// verdict is known. A block that then failed to decode must be subtracted
/// back out, or `--explain` would report a decode that never happened.
pub(super) fn undo_decode(st: &mut QueryStats, row: &logpress_store::BlockRow) {
    st.blocks_decoded = st.blocks_decoded.saturating_sub(1);
    st.bytes_decoded = st.bytes_decoded.saturating_sub(row.payload.len() as u64);
}

/// `LOGPRESS_QUERY_PUSHDOWN=0` turns the predicate pushdown off.
///
/// The escape hatch if the filter is ever suspected of disagreeing with the
/// rendered body, and the way to A/B both paths in one binary.
///
/// A function rather than a `let` inside [`run`], because two other places
/// must agree with it: [`crate::cache::key`] takes it, so the two paths
/// cannot share a cache entry and hide a disagreement; and [`crate::api`]
/// folds it into a cursor's fingerprint, since with pushdown off every
/// [`Position::ordinal`] in a block moves.
pub fn pushdown_enabled() -> bool {
    std::env::var("LOGPRESS_QUERY_PUSHDOWN").as_deref() != Ok("0")
}

/// How a block's contribution joins the answer, whichever route it arrived by.
///
/// One value rather than six arguments repeated at two call sites, and one
/// place where the page is drained, so a cached block and a decoded one put
/// their rows on the wire the same way.
pub(super) struct Fold<'a> {
    pub(super) opts: &'a QueryOpts,
    pub(super) aggregating: bool,
    pub(super) page_only: bool,
    pub(super) started: Instant,
}

impl Fold<'_> {
    /// Folds one block's cached answer in, and emits whatever of the page it
    /// completes.
    ///
    /// `head` is the block the answer belongs to, letting a cached row carry
    /// a [`Position`] the next page can resume from: a stored answer is one
    /// block's rows in the order it contributes them, so the index into it
    /// is the ordinal, the same number the decode path counts.
    ///
    /// Returns false when the query is finished.
    pub(super) fn take(
        &self,
        answer: Answer,
        head: &logpress_store::BlockHead,
        st: &mut QueryStats,
        names: &mut Interner,
        agg: &mut Partial,
        emit: &mut dyn FnMut(&RenderedEvent, Option<Position>) -> Result<bool>,
    ) -> Result<bool> {
        if self.aggregating {
            let room = self.opts.limit.saturating_sub(st.events_emitted as usize);
            let p = Partial::from_answer(answer, self.opts.bucket_ns, names)?;
            agg.merge(p, room)?;
            return self.drain_page(st, agg, emit);
        }
        // Rows the cursor's own page already returned, when the cursor
        // points into this block. Must agree with the decode path's count
        // of row 37, or switching routes at a block boundary would lose or
        // repeat rows.
        let resumed = self
            .opts
            .after
            .filter(|c| c.day == head.day && c.block == head.id)
            .map_or(0, |c| c.ordinal + 1);
        // A plain row query streams: the same loop the decode path runs,
        // with decoding taken out since the rows are already rendered.
        for (ordinal, row) in answer.rows.into_iter().enumerate() {
            if (ordinal as u64) < resumed {
                continue;
            }
            if st.events_emitted >= self.opts.limit as u64 {
                return Ok(false);
            }
            let at = Position {
                day: head.day,
                block: head.id,
                ordinal: ordinal as u64,
            };
            st.events_matched += 1;
            if st.first_result_ms.is_none() {
                st.first_result_ms = Some(logpress_util::time::ms_since(self.started));
            }
            st.events_emitted += 1;
            if !emit(&row.rendered(), Some(at))? {
                return Ok(false);
            }
        }
        // Without this, a page filled exactly by this block would make the
        // scan read on to the next block only to find nothing left to add.
        Ok(st.events_emitted < self.opts.limit as u64)
    }

    /// Prints and drops the rows an aggregate has accumulated for the page.
    ///
    /// Printed and dropped rather than kept until the query ends: nothing
    /// reads the page twice, and holding every row of a `--histogram
    /// --limit 1000000` would be a needless copy of the answer in memory.
    ///
    /// An aggregate ignores `emit` asking to stop, since counting the whole
    /// range is the goal, unless the counters already hold every count, in
    /// which case this page is all the scan owes.
    ///
    /// No [`Position`] on these rows: this page was merged from every block
    /// that contributed to it, so there is no single block to resume from.
    /// [`run`] refuses a cursor and an aggregate together for this reason.
    pub(super) fn drain_page(
        &self,
        st: &mut QueryStats,
        agg: &mut Partial,
        emit: &mut dyn FnMut(&RenderedEvent, Option<Position>) -> Result<bool>,
    ) -> Result<bool> {
        for row in agg.page.drain(..) {
            if st.first_result_ms.is_none() {
                st.first_result_ms = Some(logpress_util::time::ms_since(self.started));
            }
            st.events_emitted += 1;
            emit(&row.rendered(), None)?;
        }
        Ok(!self.page_only || st.events_emitted < self.opts.limit as u64)
    }
}

/// A histogram answered from the minute counters, and the rows behind it.
pub(super) struct RolledUp {
    pub(super) buckets: BTreeMap<u64, u64>,
    pub(super) total: u64,
    /// Blocks the edge walk decoded to answer the window's partial minutes.
    /// Zero when no edge minute was left to read: both edges fall on a
    /// minute, or the counters answer an edge minute whole.
    pub(super) edge_blocks: u64,
}
