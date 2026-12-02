//! The dispatch loop, and what it reports as it goes.

use super::*;

impl Writer {
    /// Drain the channel until shutdown. Runs on its own thread.
    pub fn run(mut self, mut rx: mpsc::Receiver<Msg>) -> Result<()> {
        while let Some(msg) = rx.blocking_recv() {
            match msg {
                Msg::Connected { id, source, out } => {
                    self.conns.insert(
                        id,
                        Conn {
                            source,
                            out: Some(out),
                            ..Default::default()
                        },
                    );
                }
                Msg::Hello {
                    id,
                    raw,
                    hello,
                    permit: _p,
                } => {
                    let _ = self.wal.append(proto::T_HELLO, id, &raw);
                    self.on_hello(id, hello);
                }
                Msg::Auth {
                    id,
                    proof,
                    permit: _p,
                } => self.on_auth(id, proof),
                Msg::Template {
                    id,
                    raw,
                    reg,
                    permit: _p,
                } => {
                    let _ = self.wal.append(proto::T_TEMPLATE_REG, id, &raw);
                    self.register_template(id, reg);
                }
                Msg::Key {
                    id,
                    raw,
                    reg,
                    permit: _p,
                } => {
                    let _ = self.wal.append(proto::T_KEY_REG, id, &raw);
                    if let Some(c) = self.conns.get_mut(&id) {
                        c.keys.insert(reg.key_id, reg.name);
                    }
                }
                Msg::Batch {
                    id,
                    raw,
                    batch,
                    permit: _p,
                } => {
                    if let Err(e) = self.handle_batch(id, &raw, batch) {
                        let source = self.source_of(id);
                        tracing::warn!("batch from connection {id} from {source} failed: {e}");
                    }
                }
                Msg::Block {
                    id,
                    raw,
                    ftype,
                    permit: _p,
                } => {
                    // WAL first: an acknowledged-but-not-durable block is a
                    // lie a crash exposes.
                    let _ = self.wal.append(ftype, id, &raw);
                    if self.store_is_stalled() {
                        // Not touched, not even the `_SYNC` frames: a stalled
                        // store is not a peer whose id tables disagree with
                        // ours (the case the drop below handles), and the
                        // sender retries any block it has not been ACKed for.
                        //
                        // Not counted into `refused_records`: a block here
                        // was never decoded into records.
                    } else if let Err(e) = self.handle_peer_frame(id, ftype, &raw) {
                        // Dropped, not reported: the peer's id tables have
                        // stopped agreeing with ours, and anything admitted
                        // after this would decode cleanly into the wrong
                        // thing. Closing forces the sender to reconnect and
                        // redeclare.
                        let source = self.source_of(id);
                        tracing::warn!("dropping connection {id} from {source}: {e:#}");
                        self.conns.remove(&id);
                    }
                }
                Msg::Otlp {
                    raw,
                    export,
                    done,
                    permit: _p,
                } => {
                    self.handle_otlp(raw, export, done);
                }
                Msg::Disconnected { id } => {
                    self.conns.remove(&id);
                }
                Msg::Tick => {
                    match self.tick() {
                        Ok(()) => self.note_store_ok(),
                        Err(e) => self.note_store_failure(&e),
                    }
                    self.publish_stall();
                }
                Msg::Backfill { seq, reply } => {
                    // Unreachable in shipped wiring: these arrive on their own
                    // channel (`serve_backfill`). Handled anyway so a future
                    // caller that routes one here gets an answer, not a hang.
                    let out = self.rebuild_outbound(seq);
                    let _ = reply.send(out);
                }
                Msg::Shutdown => break,
            }

            // Before the group commit below: a backfill is a read, so it
            // costs nothing to commit, and answering it here bounds the
            // forwarder's wait by the tick, not by how busy ingest is.
            self.serve_backfill();

            // Adaptive group commit: once the queue is empty and someone is
            // waiting on durability, fsync now instead of at the next tick.
            // Otherwise a serial exporter's throughput caps at
            // `batch_size / fsync_interval`. Under load the channel stays
            // non-empty, so requests still coalesce into one fsync.
            if !self.otlp_waiters.is_empty() && rx.is_empty() {
                // Through the same tracker as the tick: this is the tick's
                // own `commit`, run early. Reporting it separately would
                // double every line of a stall.
                match self.commit() {
                    Ok(()) => self.note_store_ok(),
                    Err(e) => self.note_store_failure(&e),
                }
                self.publish_stall();
            }
        }
        // Reported, not propagated, so the two lines below still run: a `?`
        // here would skip the final `wal.sync` too, turning "not stored yet"
        // into "gone" on the one path where the WAL is the only copy left.
        if let Err(e) = self.seal_if_any() {
            tracing::error!(
                "the last block could not be stored on the way out: {e:#}. It is still in the \
                 write-ahead log and will be replayed at the next start."
            );
        }
        // Decides whatever is still waiting for a verdict: a seal usually
        // does this, but an empty block never seals, and `[capture]` must
        // never leave a line neither stored nor counted.
        self.capture.trace.on_seal();
        self.wal.sync()?;
        // Before the last acknowledgements, so a short run that never
        // reached a tick still leaves its counters behind for `logpress
        // stats`.
        self.publish_counters();
        // Anything still waiting became durable above, so it is answered,
        // not dropped: dropping would turn a stored batch into a 503 the
        // client retries, duplicating it.
        for (tx, ack) in self.otlp_waiters.drain(..) {
            let _ = tx.send(ack);
        }
        self.report_breakdown();
        self.report_capture();
        Ok(())
    }

    /// Say what `[capture]` deleted, once, on the way out.
    ///
    /// Silent deletion is the failure mode to avoid: `logpress stats` only
    /// reports it if someone thinks to run it.
    pub(super) fn report_capture(&self) {
        let trace = self.capture.trace.counts;
        if trace.requests > 0 || trace.governed > 0 {
            tracing::info!(
                "capture.trace_context put {} line(s) back for {} failed request(s); the \
                 governor turned down {} more. Cumulative for this data directory.",
                trace.lines,
                trace.requests,
                trace.governed
            );
        }
        let total = self.counters.capture_dropped_total();
        if total == 0 {
            return;
        }
        let bands: Vec<String> = logpress_config::SEVERITY_BANDS
            .iter()
            .enumerate()
            .filter(|(i, _)| self.counters.capture_dropped[*i] > 0)
            .map(|(i, name)| format!("{name} {}", self.counters.capture_dropped[i]))
            .collect();
        tracing::info!(
            "capture.min_severity dropped {total} line(s) at ingest: {}. The count is \
             cumulative for this data directory; `logpress stats` reports the same numbers.",
            bands.join(", ")
        );
    }

    /// Print where the stored bytes went, most expensive first.
    pub(super) fn report_breakdown(&self) {
        let Some(b) = &self.breakdown else { return };
        let total: u64 = b.values().map(|(_, s)| *s).sum();
        if total == 0 {
            return;
        }
        let mut rows: Vec<(&String, &(u64, u64))> = b.iter().collect();
        rows.sort_by_key(|(_, (_, s))| std::cmp::Reverse(*s));
        eprintln!(
            "\n{:<22} {:>14} {:>14} {:>8} {:>7}",
            "role", "raw", "stored", "ratio", "% of"
        );
        for (k, (raw, stored)) in rows {
            eprintln!(
                "{k:<22} {raw:>14} {stored:>14} {:>7.1}x {:>6.1}%",
                *raw as f64 / (*stored).max(1) as f64,
                100.0 * *stored as f64 / total as f64
            );
        }
        eprintln!("{:<22} {:>14} {:>14}", "TOTAL", "", total);
    }
}
