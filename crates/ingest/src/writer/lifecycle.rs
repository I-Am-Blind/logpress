//! Opening a writer, replaying the write-ahead log into it, and the two
//! points at which its work becomes durable.

use super::*;

impl Writer {
    pub fn new(dir: &std::path::Path, cfg: &Config) -> Result<Self> {
        let mut store = Store::open_with(dir, &cfg.storage)?;
        let templates = store.load_templates()?;
        // The one place the mined-ingest path builds its miner, from
        // `[mining]`.
        let miner = Miner::restore(cfg.drain_config(), templates)?;
        let keys = KeyDict::restore(store.load_keys()?);
        let persisted_templates = miner.templates().len();
        let global_entries = store.load_global_dict()?;
        let persisted_global = global_entries.len();
        let global_dict = GlobalDict::restore(global_entries);
        // Every trained dictionary must be loaded, or blocks that referenced one
        // become undecodable.
        let mut dicts = ZDicts::default();
        let mut next_zdict_id = 1u32;
        let mut trained_roles: std::collections::HashSet<(u8, u8)> =
            std::collections::HashSet::new();
        for (id, role, vtype, data) in store.load_zdicts()? {
            dicts.insert(id, data);
            dicts.assign(role, vtype, id);
            next_zdict_id = next_zdict_id.max(id + 1);
            trained_roles.insert((role, vtype));
        }
        // Before anything can seal or compact. A crash can leave a block
        // durable in its day file but not yet counted into the minute rollups,
        // and compaction replaces block ids, so an uncounted block that has
        // been merged away can no longer be found to count.
        store.rollup_catch_up(logpress_store::BlockTables {
            templates: &miner,
            keys: &keys,
            dicts: &dicts,
            global: &global_dict,
        })?;

        let receiver_id = stable_instance_id(&mut store)?;
        let store_block_seq = store
            .meta_get("forward.block_seq")?
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        // Replay before opening for append: whatever a previous process ACKed
        // but had not yet sealed is still only in the log.
        let replay = Wal::replay(dir)?;
        let wal = Wal::open(dir)?;
        let mut w = Writer {
            miner,
            keys,
            builder: BlockBuilder::new(BlockConfig {
                keep_uncompressed: cfg.experimental.train_zdicts
                    || std::env::var("LOGPRESS_DUMP_COLUMNS").is_ok(),
                ..cfg.block_config()
            }),
            store,
            wal,
            dicts,
            global_dict,
            persisted_global,
            seen_prev_blocks: FxHashSet::default(),
            seen_this_block: FxHashSet::default(),
            zsamples: HashMap::new(),
            zsample_bytes: HashMap::new(),
            ztrained: trained_roles,
            next_zdict_id,
            blocks_sealed: 0,
            conns: HashMap::new(),
            res_cache: HashMap::new(),
            scope_idx: None,
            persisted_templates,
            block_started: Instant::now(),
            retention: cfg.retention.clone(),
            rollup_retention: logpress_store::RollupRetention {
                max_age_days: cfg.retention.rollup_max_age_days,
            },
            compaction: cfg.compaction.clone(),
            // Unlike retention, this starts the clock now: a process that
            // restarts often would otherwise compact on every start, and a
            // freshly opened store has nothing worth compacting anyway.
            compaction_checked: Instant::now(),
            block_config: cfg.block_config(),
            block_events: cfg.storage.block_events,
            receiver_id,
            forward: None,
            backfill: None,
            forward_unresolved: 0,
            forward_loss_published: Default::default(),
            block_seq: store_block_seq,
            origin_host: hostname(),
            warned_dropped: false,
            otlp_templates: cfg.ingest.otlp_templates,
            ingest_threads: cfg.ingest.effective_threads(),
            otlp_waiters: Vec::new(),
            dropped_published: 0,
            warned_zdict_forward: false,
            capture: Capture::from_config(cfg),
            counters: Default::default(),
            counters_published: Default::default(),
            recovering: false,
            // Not `now`: a process that restarts frequently would otherwise
            // never reach its first check.
            retention_checked: Instant::now()
                .checked_sub(Duration::from_secs(cfg.retention.check_interval_secs))
                .unwrap_or_else(Instant::now),
            breakdown: std::env::var("LOGPRESS_BREAKDOWN")
                .map(|v| v == "1")
                .unwrap_or(false)
                .then(HashMap::new),
            max_block_age: cfg.block_max_age(),
            promote: PromoteConfig::from_config(cfg),
            zdict_training: cfg.experimental.train_zdicts,
            dropped_records: 0,
            durable_pending: false,
            pending: None,
            stall: logpress_util::stall::Stall::new(),
            refused_records: 0,
            store_stall: StoreStall::new(),
        };
        // After the writer exists, because a store that cannot answer is a
        // startup error and these are the numbers `logpress stats` reports.
        // Seeded, not started at zero: they describe the data
        // directory, not this process, and a restart that reset them to zero
        // would also overwrite the store's copy on the first tick.
        w.counters = w.store.load_ingest_counters()?;
        w.counters_published = w.counters;
        // The hold increments its three of those counters, so it starts from
        // where the store left them for the same reason: they describe the
        // data directory, not this process.
        w.capture.trace.counts = TraceCounts::of(&w.counters);
        if !replay.is_empty() {
            w.recovering = true;
            w.recover(replay);
            w.recovering = false;
        }
        Ok(w)
    }

    /// Re-apply everything a previous process logged but did not seal.
    ///
    /// Registrations are replayed too, so site ids resolve exactly as they did
    /// before the restart. Replay is best-effort per record: a torn or
    /// unresolvable entry is counted and skipped, not aborting startup,
    /// because refusing to start would turn a partial loss into a total one.
    pub(super) fn recover(&mut self, records: Vec<WalRecord>) {
        let mut applied = 0u64;
        // What trace context had done before the crash, which the store
        // already holds. Replaying puts the same lines back for the same
        // requests, and counting that again would double every one of these
        // numbers on a restart.
        let trace_counts = self.capture.trace.counts;
        for rec in records {
            let id = rec.conn_id;
            match rec.kind {
                proto::T_HELLO => {
                    if let Ok(h) = proto::parse_hello(&rec.payload) {
                        self.conns.entry(id).or_default();
                        // Establishes the forwarder's id tables without
                        // answering: there is nothing on the other end to
                        // answer, and a replayed block needs those tables.
                        //
                        // `true` because this log holds only what a previous
                        // process already accepted: a block reached it having
                        // passed the handshake, and re-deciding that now
                        // against a nonce nobody can answer would drop
                        // acknowledged data.
                        self.establish_peer(id, h, true);
                    }
                }
                proto::T_TEMPLATE_REG => {
                    if let Ok(r) = proto::parse_template_reg(&rec.payload) {
                        self.conns.entry(id).or_default();
                        self.register_template(id, r);
                    }
                }
                proto::T_KEY_REG => {
                    if let Ok(r) = proto::parse_key_reg(&rec.payload) {
                        self.conns
                            .entry(id)
                            .or_default()
                            .keys
                            .insert(r.key_id, r.name);
                    }
                }
                proto::T_LOG_BATCH => {
                    if let Ok(b) = proto::parse_log_batch(&rec.payload) {
                        let n = b.records.len() as u64;
                        // Do not re-append to the WAL during replay.
                        if self.apply_batch(id, b).is_ok() {
                            applied += n;
                        }
                    }
                }
                // Blocks a forwarder sent and we acknowledged, plus the sync
                // frames they cite. Without this arm a collector that crashes
                // between acknowledging a block and sealing it loses that block
                // from both copies: the sender's resume mark has moved past it,
                // so it is never offered again.
                proto::T_BLOCK
                | proto::T_TEMPLATE_SYNC
                | proto::T_KEY_SYNC
                | proto::T_GDICT_SYNC => {
                    let n = if rec.kind == proto::T_BLOCK {
                        logpress_wire::forward::parse_block(&rec.payload)
                            .map(|b| b.n_events)
                            .unwrap_or(0)
                    } else {
                        0
                    };
                    match self.handle_peer_frame(id, rec.kind, &rec.payload) {
                        Ok(()) => applied += n,
                        Err(e) => tracing::warn!("could not replay a forwarded frame: {e:#}"),
                    }
                }
                // Without this arm a crash between an OTLP request and the
                // next seal loses every record in it, silently: the response
                // said "durable" and the WAL entry is then skipped by the
                // catch-all below.
                WAL_OTLP => match logpress_otlp::decode(&rec.payload) {
                    Ok(export) => {
                        let (ok, _) = self.apply_export(export);
                        applied += ok;
                    }
                    Err(e) => tracing::warn!("could not replay an OTLP body: {e:#}"),
                },
                _ => {}
            }
        }
        // Replayed lines are stored again but must not be counted again, for
        // the reason `Writer::recovering` exists. Trace context keeps its own
        // tallies, outside that flag, so they are put back here instead.
        self.capture.trace.take_discarded();
        self.capture.trace.counts = trace_counts;
        if applied > 0 {
            tracing::info!("recovered {applied} records from the write-ahead log");
        }
        // The recovered connections are gone; only their state matters.
        for c in self.conns.values_mut() {
            c.out = None;
        }
    }

    /// One fsync, then everything it made true.
    ///
    /// A seal also makes data durable, by a different route, and it clears the
    /// write-ahead log, so acknowledging only on a non-empty fsync would drop
    /// every acknowledgement for a tick that sealed. `durable_pending` carries
    /// them.
    pub(super) fn commit(&mut self) -> Result<()> {
        if self.wal.sync()? {
            self.durable_pending = true;
        }
        if self.durable_pending {
            self.send_acks();
            self.durable_pending = false;
        }
        Ok(())
    }

    pub(super) fn tick(&mut self) -> Result<()> {
        // The retry, and it is unconditional because the condition below is
        // not the right one for it. A block the store refused is offered
        // again on every tick whether or not anything new has accumulated,
        // and a process whose store is refusing blocks is very likely one
        // that has stopped accepting records, so an empty builder is the
        // normal state for a stall, not an unusual one. Gating the retry
        // behind `!self.builder.is_empty()` would mean the block only ever
        // got a second chance if ingest happened to still be flowing.
        self.store_pending()?;
        if !self.builder.is_empty() && self.block_started.elapsed() >= self.max_block_age {
            self.seal_if_any()?;
        }
        self.commit()?;
        self.publish_counters();
        self.maybe_expire();
        self.maybe_compact();
        Ok(())
    }
}
