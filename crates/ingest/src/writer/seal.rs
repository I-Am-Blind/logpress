//! Closing a block and handing it to the store.

use super::*;

/// Promote a string to the global dictionary once it appears in a second
/// block.
///
/// A value that only recurs within one block is already cheap there, so
/// only cross-block recurrence earns a global entry. Only long values are
/// considered; sightings are remembered by hash, so this costs a lookup,
/// not a copy.
pub fn promote_recurring_into(
    global: &mut GlobalDict,
    seen_prev_blocks: &mut FxHashSet<u64>,
    seen_this_block: &mut FxHashSet<u64>,
    vars: &[String],
    cfg: PromoteConfig,
) {
    for v in vars {
        if v.len() < cfg.min_len || global.get(v).is_some() {
            continue;
        }
        let h = logpress_codec::hash::fnv1a64(v.as_bytes());
        if seen_prev_blocks.contains(&h) {
            global.insert(v);
        } else if seen_this_block.len() < cfg.max_seen {
            seen_this_block.insert(h);
        }
    }
}

/// Fold this block's sightings into the earlier-blocks set. Called at seal.
///
/// Shares `cfg.max_seen` with `promote_recurring_into`, so both halves of a
/// sighting set are bounded by the same `PromoteConfig`.
pub fn roll_block_sightings(
    seen_prev_blocks: &mut FxHashSet<u64>,
    seen_this_block: &mut FxHashSet<u64>,
    cfg: PromoteConfig,
) {
    if seen_prev_blocks.len() < cfg.max_seen {
        seen_prev_blocks.extend(seen_this_block.iter().copied());
    }
    seen_this_block.clear();
}

impl Writer {
    pub(super) fn seal_if_any(&mut self) -> Result<()> {
        // Must come first: a block the store refused is older than the
        // builder's contents, and there's only one slot for a pending block.
        self.store_pending()?;
        if self.builder.is_empty() {
            return Ok(());
        }
        // The global dictionary must be on disk before a block references it.
        self.store
            .save_global_dict(self.global_dict.entries(), self.persisted_global)?;
        self.persisted_global = self.global_dict.len();

        let sealed = self.builder.seal(&self.dicts, &self.global_dict)?;
        self.blocks_sealed += 1;

        if let Ok(dir) = std::env::var("LOGPRESS_DUMP_COLUMNS") {
            // Dump uncompressed column bytes, grouped by role and value
            // type: role alone would mix varint, bit-packed and raw streams.
            for (role, bytes) in &sealed.uncompressed {
                let vtype = bytes.first().copied().unwrap_or(255);
                let sub = format!("{dir}/r{role}_v{vtype}");
                let _ = std::fs::create_dir_all(&sub);
                let n = self.blocks_sealed;
                let mut i = 0usize;
                let mut path = format!("{sub}/{n}_{i}.bin");
                while std::path::Path::new(&path).exists() {
                    i += 1;
                    path = format!("{sub}/{n}_{i}.bin");
                }
                let _ = std::fs::write(&path, bytes);
            }
        }

        if let Some(b) = &mut self.breakdown {
            for c in &sealed.columns {
                let key = if c.role == logpress_codec::block::ROLE_VAR
                    || c.role == logpress_codec::block::ROLE_ATTR
                {
                    format!(
                        "{}:{}",
                        logpress_codec::block::role_name(c.role),
                        logpress_codec::column::vtype_name(c.vtype)
                    )
                } else {
                    logpress_codec::block::role_name(c.role).to_string()
                };
                let e = b.entry(key).or_insert((0, 0));
                e.0 += c.raw_len as u64;
                e.1 += c.stored_len as u64;
            }
        }

        // Clear `res_cache`/`scope_idx` now, win or lose: left set, new
        // records could silently intern into the block that just left.
        roll_block_sightings(
            &mut self.seen_prev_blocks,
            &mut self.seen_this_block,
            self.promote,
        );
        self.res_cache.clear();
        self.scope_idx = None;
        self.block_started = Instant::now();

        if self.zdict_training {
            // Warned, not propagated: training counts once per sealed block,
            // and retrying this would double-count a block's columns.
            if let Err(e) = self.train_zdicts(&sealed) {
                tracing::warn!("could not train a zstd dictionary for this block: {e:#}");
            }
        }

        // Stashed before anything fallible: a `?` here would drop the
        // sealed block instead of keeping it in `pending` for a retry.
        self.pending = Some(sealed);
        self.store_pending()
    }

    /// Offer the sealed block to the store, keeping it if the store says no.
    ///
    /// Must be safe to run twice: a failure anywhere leaves the block in
    /// `pending`, and the next tick retries from the top. `write_block` is a
    /// transaction, so a block is either stored whole or not at all.
    pub(super) fn store_pending(&mut self) -> Result<()> {
        let Some(sealed) = self.pending.take() else {
            return Ok(());
        };
        match self.store_sealed(&sealed) {
            Ok(()) => Ok(()),
            Err(e) => {
                self.pending = Some(sealed);
                Err(e)
            }
        }
    }

    pub(super) fn store_sealed(
        &mut self,
        sealed: &logpress_codec::block::SealedBlock,
    ) -> Result<()> {
        self.persist_tables()?;
        // The block's own address in its day file. A sequence number has to
        // be mapped to it for a dropped block to be readable again.
        let block_id = self.store.write_block(sealed)?;
        // Durable locally before it is offered upstream: an upstream ack for
        // a block we then lose would leave no copy anywhere.
        self.offer_upstream(
            sealed,
            logpress_util::time::day_stamp(sealed.ts_min),
            block_id,
        )?;

        // Everything the WAL covered is now durable in the store, so it can
        // be reset; `on_seal` must take what the hold still needs first.
        self.capture.trace.on_seal();
        self.wal.reset()?;
        self.durable_pending = true;
        Ok(())
    }
}
