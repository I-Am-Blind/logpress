//! Offering sealed blocks to a collector, and rebuilding one it asks for
//! again.

use super::*;

impl Writer {
    /// This process's stable identity as a forwarder, minted on first use.
    ///
    /// Distinct from `Writer::receiver_id` only in role: the same value names
    /// this data directory whichever end of a link it is on.
    pub fn forwarder_id(&self) -> [u8; 16] {
        self.receiver_id
    }

    /// A handle on "is the store refusing writes", for something else to
    /// report.
    ///
    /// Taken off the writer, not passed into it, because the ordering
    /// runs the other way: the writer is built and moved onto its own thread
    /// before the process has a runtime to bind a health endpoint on, let
    /// alone a reader to hold the other end. Cloning the handle out before the
    /// thread starts is what lets one flag span the two.
    pub fn store_stall(&self) -> StoreStall {
        self.store_stall.clone()
    }

    /// Point this writer's sealed blocks at an upstream collector.
    ///
    /// Separate from the constructor because the forwarder is an async task and
    /// the writer is built before the runtime exists.
    ///
    /// Takes the backfill channel out of the queue and seeds the shared state.
    /// The sequence high-water mark has to be seeded *here*, before the first
    /// seal of this process: a session that opens against a receiver holding an
    /// older mark has to know how far the previous process's sequence ran, or
    /// the blocks between the two marks are outside every query it could make.
    pub fn attach_forwarder(&mut self, mut q: SendQueue) {
        use std::sync::atomic::Ordering;
        self.backfill = q.take_backfill();
        // Continued from the store, so the tally answers "has this link ever
        // lost anything," not "since the last restart".
        let held = self.store.load_forward_loss().unwrap_or_default();
        let st = q.state();
        st.high_seq.store(self.block_seq, Ordering::Relaxed);
        // `block_seq + 1` when nothing is recorded: the floor is "the next
        // block I seal", so a store with forwarded sequences and no mapping
        // rows reports one range instead of asking about every sequence in it.
        st.low_seq.store(
            self.store
                .lowest_forward_block()
                .unwrap_or_default()
                .unwrap_or(self.block_seq.saturating_add(1)),
            Ordering::Relaxed,
        );
        st.dropped.store(held.dropped, Ordering::Relaxed);
        st.oversize.store(held.oversize, Ordering::Relaxed);
        st.superseded.store(held.superseded, Ordering::Relaxed);
        st.backfilled.store(held.backfilled, Ordering::Relaxed);
        self.forward_unresolved = held.unresolved;
        self.forward_loss_published = held;
        self.forward = Some(q);
    }

    /// Hand a freshly sealed block to the forwarder, if there is one.
    ///
    /// Never fails the seal: forwarding is best-effort by design, and the block
    /// is already durable here. The queue drops, not blocks, so a
    /// collector that is down cannot stall local ingest.
    pub(super) fn offer_upstream(
        &mut self,
        sealed: &logpress_codec::block::SealedBlock,
        day: u32,
        block_id: i64,
    ) -> Result<()> {
        let Some(q) = &self.forward else {
            return Ok(());
        };

        // A block whose columns cite a trained zstd dictionary cannot be
        // decoded without it, and the sync frames carry templates, keys and the
        // global dictionary but no dictionaries. Sending one anyway would have
        // it rejected as malformed and permanently dropped from the upstream
        // copy: silent, one-sided data loss. Refusing here keeps the local
        // copy authoritative and says why once.
        if !self.dicts.is_empty() {
            if !self.warned_zdict_forward {
                self.warned_zdict_forward = true;
                tracing::warn!(
                    "not forwarding: this store has trained zstd dictionaries and the \
                     protocol has no frame to carry them. Blocks stay local. Set \
                     experimental.train_zdicts = false and start a fresh data directory \
                     to forward."
                );
            }
            return Ok(());
        }

        self.block_seq += 1;
        let seq = self.block_seq;

        let by_id: HashMap<u32, &logpress_codec::drain::Template> =
            self.miner.templates().iter().map(|t| (t.id, t)).collect();
        let templates = sealed
            .template_ids
            .iter()
            .filter_map(|id| by_id.get(id))
            .map(|t| {
                let (service, severity) = split_scope(&t.scope);
                logpress_wire::forward::TemplateSyncEntry {
                    template_id: t.id,
                    service,
                    severity,
                    text: t.text.clone(),
                }
            })
            .collect();

        let entries = self.global_dict.entries();
        let gdict = sealed
            .global_refs
            .iter()
            .filter_map(|&id| {
                entries
                    .get(id as usize)
                    .map(|text| logpress_wire::forward::IdText {
                        id,
                        text: text.to_string(),
                    })
            })
            .collect();

        // Every dynamic key, not only those this block cites: the block
        // does not carry its key ids where the sealer can see them, and there
        // are tens of these, not thousands. The session dedup means each is
        // transmitted once per connection regardless.
        let keys = self
            .keys
            .dynamic()
            .map(|(id, text)| logpress_wire::forward::IdText {
                id,
                text: text.to_string(),
            })
            .collect();

        let payload = std::sync::Arc::new(sealed.payload.clone());
        q.send(logpress_wire::outbound::Outbound {
            block_seq: seq,
            frame: logpress_wire::outbound::block_frame(
                seq,
                sealed,
                payload,
                &self.origin_host,
                &[],
            ),
            templates,
            keys,
            gdict,
        });
        // After the send, never before. The forwarder treats "at or below the
        // high mark and not in the queue" as "dropped, go and re-read it", so
        // raising the mark first would have it read a block out of SQLite that
        // was already on its way through the channel.
        let st = q.state();
        st.high_seq.store(seq, std::sync::atomic::Ordering::Relaxed);
        st.low_seq
            .fetch_min(seq, std::sync::atomic::Ordering::Relaxed);
        // Which block this sequence named, beside the high-water mark that
        // says how far the counter has got. The mark alone can say "N blocks
        // sent" but nothing about which block a given sequence number was,
        // so a backfill request for one specific sequence needs this record
        // to have an answer.
        //
        // Best-effort in the same sense the send is. A row that fails to write
        // costs the ability to re-offer that one sequence, which is reported if
        // it is ever asked for; failing the seal over it would trade a
        // recoverable gap for a lost block.
        if let Err(e) = self
            .store
            .record_forward_block(seq, day, block_id, sealed.n_events)
        {
            tracing::warn!(
                "could not record which block sequence {seq} named: {e:#}. If it is dropped \
                 from the send queue it cannot be re-read, and will be reported as \
                 unresolved rather than silently skipped."
            );
        }
        self.store.meta_set("forward.block_seq", &seq.to_string())?;
        Ok(())
    }

    /// Answer one backfill request from the forwarder, if there is one waiting.
    ///
    /// Called once per pass through the writer loop, and the loop is woken at
    /// least ten times a second by the group-commit tick, so a backlog drains
    /// steadily without ever standing in front of live ingest. The forwarder
    /// asks for one block at a time and waits for the answer, so there is never
    /// more than one request here.
    pub(super) fn serve_backfill(&mut self) {
        let Some(rx) = self.backfill.as_mut() else {
            return;
        };
        let Ok(msg) = rx.try_recv() else {
            return;
        };
        if let Msg::Backfill { seq, reply } = msg {
            let out = self.rebuild_outbound(seq);
            let _ = reply.send(out);
        }
    }

    /// Rebuild the `Outbound` for a sequence this store has already forwarded.
    ///
    /// `None` means the sequence is gone for good, and every path to it is
    /// counted and named before returning: a sequence reported as
    /// unresolved is a known hole in the upstream copy, which an operator
    /// can act on, unlike the same sequence skipped in silence.
    ///
    /// Nothing is derived that is not already there. The three sync tables
    /// the block cites come off the payload itself: `decode_refs` walks
    /// only the dictionary columns for the global ids and `decode_header`
    /// reads the template ids out of the preamble, and the keys ship
    /// wholesale exactly as they do at seal.
    pub(super) fn rebuild_outbound(
        &mut self,
        seq: u64,
    ) -> Option<Box<logpress_wire::outbound::Outbound>> {
        match self.rebuild_outbound_inner(seq) {
            Ok(Some(o)) => Some(Box::new(o)),
            Ok(None) => None,
            Err(e) => {
                self.note_unresolved(format_args!(
                    "block sequence {seq} could not be rebuilt from local storage: {e:#}"
                ));
                None
            }
        }
    }

    /// Count one sequence that cannot be produced, and say so.
    ///
    /// Loud for the first few, then counted only. The counter is the number an
    /// operator acts on and it never stops moving; the log line is how they
    /// find out which sequences, and a store with no mapping rows for its
    /// history would otherwise emit one per block. The same trade
    /// `Writer::push_sdk_record` makes for refused records, for the same
    /// reason.
    pub(super) fn note_unresolved(&mut self, what: std::fmt::Arguments<'_>) {
        self.forward_unresolved += 1;
        const LOUD: u64 = 32;
        if self.forward_unresolved <= LOUD {
            tracing::warn!(
                "{what}. Those events will not reach the upstream copy. {} sequence(s) \
                 unresolved so far; `logpress stats` reports the total.",
                self.forward_unresolved
            );
            if self.forward_unresolved == LOUD {
                tracing::warn!(
                    "further unresolved sequences are counted, not logged at this level. \
                     Run at LOGPRESS_LOG=debug to see each one."
                );
            }
        } else {
            tracing::debug!("{what}");
        }
    }

    pub(super) fn rebuild_outbound_inner(
        &mut self,
        seq: u64,
    ) -> Result<Option<logpress_wire::outbound::Outbound>> {
        let Some((day, block_id, n_events)) = self.store.forward_block(seq)? else {
            // No mapping row at all: compaction merged the block away, and
            // `Store::forget_forward_blocks` dropped the row so the merged
            // block can never be re-offered under an old sequence.
            self.note_unresolved(format_args!(
                "block sequence {seq} has no mapping row — the block it named was compacted \
                 into another, so it cannot be re-offered under that sequence"
            ));
            return Ok(None);
        };
        let Some(stored) = self.store.stored_block(day, block_id)? else {
            // The mapping survived and the block did not: retention deleted the
            // day file. Worth the row it costs: this is the one case where the
            // hole can be named with what it held.
            self.note_unresolved(format_args!(
                "block sequence {seq} named block {block_id} in logs-{day}.db, which is no \
                 longer there — its day file expired, taking {n_events} event(s) with it"
            ));
            return Ok(None);
        };

        // Off the payload, not out of a side table: the ids a block cites are
        // in the block, and this is the same walk the query path makes.
        let refs = logpress_codec::block::decode_refs(&stored.payload, &self.dicts)
            .map_err(|e| anyhow::anyhow!("reading the block's references: {e}"))?;
        let header = logpress_codec::block::decode_header(&stored.payload)
            .map_err(|e| anyhow::anyhow!("reading the block's header: {e}"))?;

        let by_id: HashMap<u32, &logpress_codec::drain::Template> =
            self.miner.templates().iter().map(|t| (t.id, t)).collect();
        // Deduplicated: two groups differing only in their attribute signature
        // share a template rank, so the same id can appear twice here where
        // `SealedBlock::template_ids` (what the seal-time path sends) holds
        // it once.
        let mut cited: Vec<u32> = header.template_counts.iter().map(|(id, _)| *id).collect();
        cited.sort_unstable();
        cited.dedup();
        let templates = cited
            .iter()
            .filter_map(|id| by_id.get(id))
            .map(|t| {
                let (service, severity) = split_scope(&t.scope);
                logpress_wire::forward::TemplateSyncEntry {
                    template_id: t.id,
                    service,
                    severity,
                    text: t.text.clone(),
                }
            })
            .collect();

        let entries = self.global_dict.entries();
        let gdict = refs
            .global_ids
            .iter()
            .filter_map(|&id| {
                entries
                    .get(id as usize)
                    .map(|text| logpress_wire::forward::IdText {
                        id,
                        text: text.to_string(),
                    })
            })
            .collect();

        let keys = self
            .keys
            .dynamic()
            .map(|(id, text)| logpress_wire::forward::IdText {
                id,
                text: text.to_string(),
            })
            .collect();

        // From the same day file as the block, because that is where
        // `insert_stacks` put them. Not optional: a block whose stack hash the
        // receiver cannot resolve does not decode.
        let stacks = self.store.stacks_for(day, &refs.stack_hashes)?;
        if stacks.len() != refs.stack_hashes.len() {
            anyhow::bail!(
                "the block cites {} stack hash(es) and logs-{day}.db holds {} of them",
                refs.stack_hashes.len(),
                stacks.len()
            );
        }

        let payload = std::sync::Arc::new(stored.payload);
        Ok(Some(logpress_wire::outbound::Outbound {
            block_seq: seq,
            frame: logpress_wire::forward::BlockFrame {
                block_seq: seq,
                n_events: stored.n_events,
                ts_min: stored.ts_min,
                ts_max: stored.ts_max,
                raw_bytes: stored.raw_bytes,
                services: stored.services,
                stacks,
                // Omitted for the same reason `block_frame` omits them: a
                // reseal receiver discards and rebuilds both.
                template_bloom: None,
                traceid_bloom: None,
                origin_host: self.origin_host.clone(),
                origin_attrs: Vec::new(),
                content_hash: logpress_codec::hash::fnv1a64(&payload),
                block_bytes: payload.as_ref().clone(),
            },
            templates,
            keys,
            gdict,
        }))
    }
}
