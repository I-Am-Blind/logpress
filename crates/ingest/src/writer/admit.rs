//! Taking in a block another instance forwarded: admitting it, resealing it
//! against local id tables, and acknowledging what arrived.

use super::*;

/// Whose id space a decoded block's ids belong to.
///
/// An enum, not a trait, because there are exactly two cases and only we
/// will ever add a third: the compiler then forces every translation site to
/// handle both, which is the property that matters here.
pub(super) enum Repack<'a> {
    /// A block received from a forwarding peer. Its ids are scoped to that
    /// connection, and every event is re-attributed to the peer's origin.
    Peer {
        templates: &'a HashMap<u32, (String, i32, String)>,
        keys: &'a KeyDict,
        /// `\u{1}`-separated `key=value` resource blob describing the sender.
        origin: &'a str,
        service: &'a str,
    },
    /// A block read back out of our own store during compaction. Template and
    /// key ids are already ours; the block-local indices still are not.
    Local,
}

impl Repack<'_> {
    /// This store's id for an attribute key the source block named.
    fn local_key_id(&self, id: u32, keys: &mut KeyDict) -> u32 {
        match self {
            // Static semconv ids are positions in a table both ends compile in,
            // so they need no translation and must not be re-minted.
            Repack::Peer { keys: theirs, .. }
                if id >= logpress_codec::semconv::DYNAMIC_KEY_BASE =>
            {
                match theirs.name(id) {
                    Some(name) => keys.id(name),
                    // An id the peer never defined. Dropping the attribute would
                    // lose data silently; a synthetic name keeps the value and
                    // makes the gap visible in a query.
                    None => keys.id(&format!("logpress.unresolved_key.{id}")),
                }
            }
            _ => id,
        }
    }

    /// This store's id for a template the source block cited.
    fn local_template_id(&self, id: u32, miner: &mut Miner) -> Result<u32> {
        match self {
            Repack::Peer { templates, .. } => {
                let (svc, sev, text) = templates
                    .get(&id)
                    .ok_or_else(|| anyhow::anyhow!("block cites unsynced template {id}"))?;
                Ok(miner.intern_template(svc, *sev, text))
            }
            Repack::Local => Ok(id),
        }
    }
}

impl Writer {
    pub(super) fn admit_block(
        &mut self,
        id: u64,
        frame: logpress_wire::forward::BlockFrame,
    ) -> Result<()> {
        use logpress_wire::forward::RejectReason as R;
        let seq = frame.block_seq;

        // An integrity check the block format does not carry, and the cheapest
        // of the three, so it goes first.
        if logpress_codec::hash::fnv1a64(&frame.block_bytes) != frame.content_hash {
            self.reply(
                id,
                proto::T_BLOCK_REJECT,
                logpress_wire::forward::encode_block_reject(
                    seq,
                    R::ContentHashMismatch,
                    "hash mismatch",
                ),
            );
            return Ok(());
        }

        {
            let peer = self.peer_mut(id)?;
            if seq <= peer.resume_after {
                // Not a failure. At-least-once delivery means the sender may
                // legitimately resend what we already hold.
                self.reply(
                    id,
                    proto::T_BLOCK_REJECT,
                    logpress_wire::forward::encode_block_reject(
                        seq,
                        R::Duplicate,
                        "already accepted",
                    ),
                );
                return Ok(());
            }
            for (hash, text) in &frame.stacks {
                if !text.is_empty() {
                    peer.stacks.insert(*hash, text.clone());
                }
            }
        }

        match self.reseal_peer_block(id, &frame) {
            Ok(n) if n == frame.n_events => {
                // Staged, not sent. The events are in the builder and the WAL
                // but neither is fsynced yet, so acknowledging here would
                // promise durability a crash could take back, and the sender
                // would never offer the block again. `send_acks` releases it on
                // the next group commit.
                if let Some(peer) = self.conns.get_mut(&id).and_then(|c| c.peer.as_deref_mut()) {
                    peer.resume_after = seq;
                    peer.pending_ack = Some(seq);
                }
            }
            Ok(n) => {
                // The format carries no checksum or length trailer, so this
                // cross-check is one of very few integrity signals available.
                self.reply(
                    id,
                    proto::T_BLOCK_REJECT,
                    logpress_wire::forward::encode_block_reject(
                        seq,
                        R::SidecarMismatch,
                        &format!("declared {} events, decoded {n}", frame.n_events),
                    ),
                );
            }
            Err(e) => {
                tracing::warn!(
                    "connection {id} from {} block {seq} did not decode: {e:#}",
                    self.source_of(id)
                );
                self.reply(
                    id,
                    proto::T_BLOCK_REJECT,
                    logpress_wire::forward::encode_block_reject(seq, R::Malformed, &format!("{e}")),
                );
            }
        }
        Ok(())
    }

    /// Decode a peer's block with *its* tables, then re-push into ours.
    ///
    /// Never with our own tables. A template, dictionary or attribute-key id
    /// from a peer names a different string here, and resolving it locally
    /// yields a plausible wrong answer, not an error, because every id
    /// stays in range and simply means something else.
    pub(super) fn reseal_peer_block(
        &mut self,
        id: u64,
        frame: &logpress_wire::forward::BlockFrame,
    ) -> Result<u64> {
        struct PeerTemplates(HashMap<u32, (String, i32, String)>);
        impl logpress_codec::block::TemplateSource for PeerTemplates {
            fn text(&self, id: u32) -> Option<&str> {
                self.0.get(&id).map(|(_, _, t)| t.as_str())
            }
        }

        let (templates, gdict, stacks, keys, forwarder_id) = {
            let peer = self.peer_mut(id)?;
            (
                peer.templates.clone(),
                peer.gdict.clone(),
                peer.stacks.clone(),
                peer.keys.clone(),
                peer.forwarder_id,
            )
        };

        let peer_keys = KeyDict::restore(
            keys.iter()
                .map(|(k, v)| (v.clone(), *k))
                .collect::<Vec<_>>(),
        );

        let decoded = logpress_codec::block::decode_block(
            &frame.block_bytes,
            &PeerTemplates(templates.clone()),
            &stacks,
            &peer_keys,
            &ZDicts::default(),
            &gdict,
        )?;

        // Origin goes in the resource table, not on every event: that is the
        // redundancy the resource table exists to remove. One entry per
        // forwarder, never shared between two.
        let service = frame
            .services
            .first()
            .cloned()
            .unwrap_or_else(|| "unknown".to_string());
        let mut origin = format!("service.name={service}");
        if !frame.origin_host.is_empty() {
            origin.push_str(&format!("\u{1}host.name={}", frame.origin_host));
        }
        origin.push_str(&format!(
            "\u{1}logpress.forwarder={}",
            format_hex(&forwarder_id)
        ));
        for (k, v) in &frame.origin_attrs {
            origin.push_str(&format!("\u{1}{k}={v}"));
        }

        self.repack(
            &decoded,
            Repack::Peer {
                templates: &templates,
                keys: &peer_keys,
                origin: &origin,
                service: &service,
            },
        )
    }

    /// Re-push a decoded block's events into the local builder.
    ///
    /// Every id in a decoded block is scoped to the tables that encoded it:
    /// template ids, dynamic attribute-key ids, and the block-local resource,
    /// scope and context indices. Carrying any of them across unchanged
    /// attaches one event's data to another, and does it silently: the result
    /// decodes cleanly and is simply wrong. This is the only place that
    /// translation happens, so resealing a peer's block and compacting our own
    /// cannot come to disagree about it.
    pub(super) fn repack(
        &mut self,
        decoded: &logpress_codec::block::DecodedBlock,
        from: Repack<'_>,
    ) -> Result<u64> {
        // Resource and scope tables are per block, so their indices are
        // meaningless in the destination and every one must be re-interned.
        // Resolved once per table entry, not once per event.
        let (res_map, scope_map) = match &from {
            Repack::Peer {
                origin, service, ..
            } => {
                let r = self.builder.intern_resource(origin.as_bytes(), service);
                let sc = self.builder.intern_scope(b"logpress/forward");
                (
                    vec![r; decoded.resources.len().max(1)],
                    vec![sc; decoded.scopes.len().max(1)],
                )
            }
            Repack::Local => (
                decoded
                    .resources
                    .iter()
                    .map(|blob| {
                        let service = logpress_codec::resource::service(blob).to_string();
                        self.builder.intern_resource(blob, &service)
                    })
                    .collect(),
                decoded
                    .scopes
                    .iter()
                    .map(|blob| self.builder.intern_scope(blob))
                    .collect(),
            ),
        };

        // Context attributes are `(key id, value)` with the ids raw, unlike
        // event attributes which decode to names. A peer's dynamic ids mean
        // nothing here until they are re-minted.
        let ctx_map: Vec<u32> = decoded
            .contexts
            .iter()
            .map(|attrs| {
                let translated: Vec<_> = attrs
                    .iter()
                    .map(|(k, v)| (from.local_key_id(*k, &mut self.keys), v.clone()))
                    .collect();
                self.builder.intern_context(&translated)
            })
            .collect();

        let mut n = 0u64;
        for (ev, body) in decoded.events.iter().zip(&decoded.origins) {
            let mut ev = ev.clone();
            ev.resource = res_map.get(ev.resource as usize).copied().unwrap_or(0);
            ev.scope = scope_map.get(ev.scope as usize).copied().unwrap_or(0);
            ev.context = ev.context.and_then(|c| ctx_map.get(c as usize).copied());
            match body.repackable() {
                Some((tid, vars)) => {
                    let ours = from.local_template_id(tid, &mut self.miner)?;
                    // A decoded event carries the line it renders to, so this
                    // re-push charges exactly what the block was charged when
                    // it was first sealed: compaction never moves
                    // `blocks.raw_bytes` for events nothing has changed.
                    let n = ev.body.byte_len();
                    self.builder.push_templated(
                        &ev,
                        ours,
                        vars.to_vec(),
                        n,
                        &self.miner,
                        &mut self.keys,
                    )?;
                }
                // Overflow sinks, non-text bodies and stack-joined templates
                // have no template the fast path can carry.
                //
                // A block of our own is re-stored exactly as it was stored. It
                // has been through the miner once already, and a second pass
                // would count every line again: an overflow line is by
                // definition one whose cluster had not yet reached
                // `min_matches`, so replaying it is precisely what promotes it,
                // and a line folded into its cluster twice generalises that
                // cluster against itself.
                //
                // A peer's block is data this store has never seen, so it is
                // mined like any other arrival.
                None => match &from {
                    Repack::Local => self.builder.push_stored(&ev, body, &mut self.keys)?,
                    Repack::Peer { .. } => {
                        self.builder.push(&ev, &mut self.miner, &mut self.keys)?
                    }
                },
            }
            n += 1;
            // A peer's block is an arrival, and every arrival path (OTLP,
            // the SDK, `ingest-file` and this one) promotes here. Promotion
            // is the only thing that grows a store's `GlobalDict`; without
            // it a collector fed entirely by forwarding would hold no
            // global entries and store every recurring value inline in a
            // per-block dictionary instead of once, store-wide.
            //
            // `Repack::Local` is excluded, and the exclusion is load-bearing.
            // Compaction re-pushes events this store has already counted
            // once, into a builder swapped in over the live one, while
            // `seen_this_block` is not swapped, and seals it directly
            // instead of through `seal_if_any`, so `roll_block_sightings`
            // never runs for it. Promoting there would inject a merge's
            // sightings into the live block's set and promote on the
            // strength of a value seen once.
            if matches!(from, Repack::Peer { .. }) {
                promote_recurring_into(
                    &mut self.global_dict,
                    &mut self.seen_prev_blocks,
                    &mut self.seen_this_block,
                    self.builder.last_vars(),
                    self.promote,
                );
            }
            if self.builder.is_full() {
                self.seal_if_any()?;
            }
        }
        Ok(n)
    }

    /// Release every acknowledgement whose data is now durable.
    ///
    /// Called only after a successful `wal.sync()`, which is what makes an ACK
    /// a promise, not a hope. Both kinds go out here: an SDK client's
    /// batch sequence and a forwarding peer's block sequence.
    pub(super) fn send_acks(&mut self) {
        // Only ever reached after `wal.sync()` returned true or a seal put the
        // records in SQLite, so every waiter released here is genuinely
        // durable. A receiver whose client hung up sees a closed channel, which
        // is not an error: the data is stored either way.
        for (tx, ack) in self.otlp_waiters.drain(..) {
            let _ = tx.send(ack);
        }

        let mut confirmed: Vec<(u64, u64)> = Vec::new();
        for (id, c) in self.conns.iter_mut() {
            if c.high_seq > c.acked_seq {
                if let Some(out) = &c.out {
                    if out.send(proto::encode_ack(c.high_seq)).is_ok() {
                        c.acked_seq = c.high_seq;
                    }
                }
            }
            let Some(peer) = c.peer.as_deref_mut() else {
                continue;
            };
            let Some(seq) = peer.pending_ack.take() else {
                continue;
            };
            if let Some(out) = &c.out {
                let frame = proto::encode_frame(
                    proto::DIR_TO_CLIENT,
                    proto::T_BLOCK_ACK,
                    &logpress_wire::forward::encode_block_ack(seq),
                );
                if out.send(frame).is_ok() {
                    confirmed.push((*id, seq));
                } else {
                    // The connection is gone; leave the mark unpersisted so the
                    // sender offers the block again.
                    peer.pending_ack = Some(seq);
                }
            }
        }
        for (id, seq) in confirmed {
            self.advance_resume_point(id, seq);
        }
    }
}
