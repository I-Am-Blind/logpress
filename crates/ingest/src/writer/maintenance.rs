//! The periodic work: expiring day files, persisting the id tables, and
//! merging blocks that are too small to stay separate.

use super::*;

impl Writer {
    /// Apply retention, at most once per `check_interval_secs`.
    ///
    /// Failures are logged and swallowed: a full disk or permission problem
    /// must not stop ingest just to tidy up old data.
    pub(super) fn maybe_expire(&mut self) {
        let every = Duration::from_secs(self.retention.check_interval_secs.max(1));
        if self.retention_checked.elapsed() < every {
            return;
        }
        self.retention_checked = Instant::now();
        if self.retention.max_age_days == 0
            && self.retention.max_disk_bytes.is_none()
            && self.rollup_retention.max_age_days == 0
        {
            return;
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        if let Err(e) = self.store.expire_rollup(&self.rollup_retention, now) {
            tracing::warn!("expiring the minute rollups failed, will retry: {e:#}");
        }
        match self.store.enforce_retention(&self.retention, now) {
            Ok(days) if !days.is_empty() => {
                tracing::info!("retention removed {} day file(s): {days:?}", days.len());
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("retention failed, will retry: {e:#}"),
        }
    }

    /// Persist templates and attribute keys, before any block cites them.
    ///
    /// A block names templates by id. If the process died between writing
    /// the block and persisting templates, the block would cite ids missing
    /// from `meta.db`. Done in this order, the worst case is a harmless
    /// template row nothing references yet.
    pub(super) fn persist_tables(&mut self) -> Result<()> {
        let templates = self.miner.templates().to_vec();
        if templates.len() > self.persisted_templates {
            self.store
                .save_templates(&templates, self.persisted_templates)?;
            self.persisted_templates = templates.len();
        }
        let pending = self.keys.take_pending();
        if !pending.is_empty() {
            self.store.save_keys(&pending)?;
        }
        Ok(())
    }

    /// Merge small blocks back into full ones, at most once per
    /// `check_interval_secs`.
    ///
    /// Failures are swallowed, same as retention: this is housekeeping over
    /// data already stored safely, and the merge is atomic per pass, so a
    /// failure leaves the original blocks untouched.
    pub(super) fn maybe_compact(&mut self) {
        if !self.compaction.enabled {
            return;
        }
        let every = Duration::from_secs(self.compaction.check_interval_secs.max(1));
        if self.compaction_checked.elapsed() < every {
            return;
        }
        self.compaction_checked = Instant::now();
        match self.compact_once() {
            Ok(0) => {}
            Ok(n) => tracing::info!("compaction merged {n} block(s)"),
            Err(e) => tracing::warn!("compaction failed, will retry: {e:#}"),
        }
    }

    /// One compaction pass: at most one day file, at most one merge.
    ///
    /// Returns how many blocks were replaced. Bounded tightly because the
    /// pass runs on the writer thread, so its cost is ingest latency; more
    /// work belongs in the next timer tick, not a longer loop now.
    pub(super) fn compact_once(&mut self) -> Result<usize> {
        let threshold = self.compaction.threshold(self.block_events);
        let limit = self.compaction.max_blocks_per_pass;

        for stamp in self.store.day_stamps()? {
            let mut candidates = self.store.small_blocks(stamp, threshold, limit)?;
            // Truncated to one block's worth: a block is the unit a query
            // decodes, so oversizing it costs more than the storage it saves.
            let mut running = 0u64;
            let keep = candidates
                .iter()
                .take_while(|c| {
                    running += c.n_events;
                    running <= self.block_events as u64
                })
                .count()
                .max(2);
            candidates.truncate(keep);
            if candidates.len() < 2 {
                continue;
            }
            return self.merge_blocks(stamp, candidates);
        }
        Ok(0)
    }

    /// Decode a set of blocks from one day file and re-seal them as one.
    ///
    /// `day` is threaded through to [`logpress_store::Store::replace_blocks`]
    /// so the block that lands and the blocks that go are from the same file.
    ///
    /// Built in its own builder, not the live one: mixing compacted events
    /// into the block being filled would delay a seal and put old events
    /// into a block meant to hold recent ones.
    pub(super) fn merge_blocks(
        &mut self,
        day: u32,
        candidates: Vec<logpress_store::SmallBlock>,
    ) -> Result<usize> {
        let stacks = self.store.load_stacks()?;
        let ids: Vec<i64> = candidates.iter().map(|c| c.id).collect();
        let before: u64 = candidates.iter().map(|c| c.stored_bytes).sum();
        let events_in: u64 = candidates.iter().map(|c| c.n_events).sum();

        // Swapped in so `seal_if_any` and `push` keep working unchanged, then
        // swapped back, instead of duplicating their code path.
        let target = (events_in as usize).max(1);
        // One past the merge size: sized exactly, the builder would seal
        // itself through the live path on the final event, duplicating data.
        let mut merged = BlockBuilder::new(BlockConfig {
            max_events: target + 1,
            ..self.block_config
        });
        std::mem::swap(&mut self.builder, &mut merged);
        let outcome = (|| -> Result<()> {
            for c in &candidates {
                let decoded = logpress_codec::block::decode_block(
                    &c.payload,
                    &self.miner,
                    &stacks,
                    &self.keys,
                    &self.dicts,
                    &self.global_dict,
                )?;
                self.repack(&decoded, Repack::Local)?;
            }
            Ok(())
        })();
        std::mem::swap(&mut self.builder, &mut merged);
        outcome?;

        if merged.is_empty() {
            return Ok(0);
        }
        let sealed = merged.seal(&self.dicts, &self.global_dict)?;
        if sealed.n_events != events_in {
            anyhow::bail!(
                "compaction would have changed the event count, {events_in} in and {} out; \
                 refusing to replace the originals",
                sealed.n_events
            );
        }
        // Before the block that cites them lands, per `persist_tables`.
        // Defensive here: `repack` only cites ids already persisted.
        self.persist_tables()?;
        self.store.replace_blocks(day, &sealed, &ids)?;
        tracing::debug!(
            "compacted {} blocks, {events_in} events, {before} -> {} bytes",
            ids.len(),
            sealed.payload.len()
        );
        Ok(ids.len())
    }
}
