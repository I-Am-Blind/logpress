//! The handshake a forwarding sender completes before any block of its is
//! stored, and the frame plumbing around it.

use super::*;

impl Writer {
    /// Record a peer's identity, and answer a version-4 or later peer with what
    /// we can do.
    ///
    /// The reply is mandatory, even when refusing every mode: an older build
    /// ignores frame types it does not know, so without the capability frame
    /// a forwarder pointed at one would stream into silence with no error.
    ///
    /// # What this answers, and what it does not
    ///
    /// A forwarder-role peer gets the pre-auth form: no mode, a nonce, no
    /// resume mark. It has declared a `forwarder_id` but nothing has checked
    /// it is entitled to it, so no mark is computed. `Writer::on_auth` sends
    /// the second frame once the proof arrives.
    ///
    /// An SDK client, any version, forwarder bit clear: unchanged, gets
    /// `modes = 0`, no nonce, no mark.
    pub(super) fn on_hello(&mut self, id: u64, hello: proto::Hello) {
        // Existence check and the name a refusal below uses, in one lookup:
        // every `warn!` here is about a peer that reached the port.
        let Some(source) = self.conns.get(&id).map(|c| c.source.clone()) else {
            return;
        };
        let Some(caps) = hello.caps.clone() else {
            // Version 3: no capability tail, no SERVER_HELLO, nothing changes.
            self.establish_peer(id, hello, false);
            return;
        };
        let wants_to_forward = caps.roles & proto::ROLE_FORWARDER != 0;

        // Whatever else happens, the service name is recorded and stale peer
        // state cleared: a second HELLO restarts the handshake instead of
        // keeping what the first earned.
        self.establish_peer(id, hello.clone(), false);
        if let Some(c) = self.conns.get_mut(&id) {
            c.challenge = None;
        }

        if !wants_to_forward {
            self.send_server_hello(id, 0, None, None);
            return;
        }

        // Below version 5 a forwarder cannot prove anything, and accepting
        // one would make version 5 optional. Refused as a mode, not by
        // closing, so the peer can read the reason off the frame.
        if hello.version < proto::MIN_FORWARDER_VERSION {
            tracing::warn!(
                "connection {id} from {source} declares the forwarder role at protocol \
                 version {} but forwarding requires {} so that a sender can authenticate; \
                 refusing every mode",
                hello.version,
                proto::MIN_FORWARDER_VERSION
            );
            self.send_server_hello(id, 0, None, None);
            return;
        }
        let Some(sender_id) = caps.sender_id.filter(|s| logpress_config::is_sender_id(s)) else {
            tracing::warn!(
                "connection {id} from {source} declares the forwarder role with no usable \
                 sender_id; refusing every mode. `logpress auth add` mints one."
            );
            self.send_server_hello(id, 0, None, None);
            return;
        };
        let nonce = match logpress_auth::nonce() {
            Ok(n) => n,
            Err(e) => {
                tracing::error!(
                    "could not mint a challenge for connection {id} from {source}: {e:#}"
                );
                self.send_server_hello(id, 0, None, None);
                return;
            }
        };
        if let Some(c) = self.conns.get_mut(&id) {
            c.challenge = Some(Box::new(Challenge {
                sender_id,
                nonce,
                hello,
            }));
        }
        self.send_server_hello(id, 0, Some(nonce.to_vec()), None);
    }

    /// Check a forwarder's proof and, if it holds, open the connection for
    /// blocks.
    ///
    /// The second `SERVER_HELLO` is where a mode and a resume mark first
    /// appear. Nothing before this point could have produced either.
    pub(super) fn on_auth(&mut self, id: u64, proof: Vec<u8>) {
        // A connection already removed (dropped by `handle_peer_frame`, or
        // gone before this frame arrived) has no peer to name, so it returns
        // here instead of the missing-challenge warning below.
        let Some(source) = self.conns.get(&id).map(|c| c.source.clone()) else {
            return;
        };
        // Taken, not borrowed: one nonce answers one proof. A second attempt
        // finds nothing and is dropped, closing off a guessing loop.
        let Some(challenge) = self.conns.get_mut(&id).and_then(|c| c.challenge.take()) else {
            tracing::warn!(
                "connection {id} from {source} sent AUTH without an outstanding challenge, \
                 dropping"
            );
            self.conns.remove(&id);
            return;
        };

        let stored =
            match logpress_store::sender_secret_hash(self.store.dir(), &challenge.sender_id) {
                Ok(v) => v,
                Err(e) => {
                    tracing::error!(
                        "could not read the credential for {} on connection {id} from {source}: \
                     {e:#}",
                        challenge.sender_id
                    );
                    None
                }
            };
        // "No such credential", "revoked" and "wrong proof" are one answer
        // on the wire: telling them apart would hand an attacker an oracle.
        let ok = stored
            .as_deref()
            .is_some_and(|h| logpress_auth::verify(h, &challenge.nonce, &proof));
        if !ok {
            tracing::warn!(
                "connection {id} from {source} failed to authenticate as {} ({}); \
                 refusing every mode",
                challenge.sender_id,
                match stored.is_some() {
                    true => "the proof did not verify",
                    false => "no active credential by that name",
                }
            );
            self.send_server_hello(id, 0, None, None);
            self.conns.remove(&id);
            return;
        }

        let (modes, resume_after, _) = self.establish_peer(id, challenge.hello, true);
        tracing::info!(
            "connection {id} from {source} authenticated as {}, resuming after block \
             {resume_after}",
            challenge.sender_id
        );
        self.send_server_hello(id, modes, None, Some(resume_after));
    }

    /// Write one `SERVER_HELLO`.
    ///
    /// One place, so that the invariant is visible in a single signature: a
    /// resume mark is passed in only where the caller has verified a
    /// credential, and there is no default for it to fall back to.
    pub(super) fn send_server_hello(
        &self,
        id: u64,
        modes: u64,
        nonce: Option<Vec<u8>>,
        resume_after: Option<u64>,
    ) {
        let reply = logpress_wire::forward::ServerHello {
            protocol_version: proto::PROTOCOL_VERSION,
            block_format_version: logpress_codec::FORMAT_VERSION as u64,
            attr_table_version: logpress_codec::semconv::ATTR_TABLE_VERSION as u64,
            modes,
            max_block_frame_bytes: proto::MAX_FRAME_LEN as u64 - 64,
            max_inflight_blocks: 4,
            nonce,
            resume_after,
            // Reserved for partial ack ranges; this build never fills it.
            ack_ranges: None,
            receiver_id: self.receiver_id,
        };
        self.reply(
            id,
            proto::T_SERVER_HELLO,
            logpress_wire::forward::encode_server_hello(&reply),
        );
    }

    /// Set up a connection's identity and, for an authenticated forwarder,
    /// its id tables.
    ///
    /// Separate from the reply because WAL replay needs the tables without
    /// the frame: the peer that sent them is long gone. Returns
    /// `(modes, resume_after, whether the peer declared capabilities)`.
    ///
    /// `authenticated` is passed in, not looked up, so granting a
    /// forwarder its id tables always states why. Exactly two callers pass
    /// `true`:
    ///
    /// * [`Writer::on_auth`], having verified a proof against the stored hash;
    /// * [`Writer::recover`], replaying the WAL, which holds only frames
    ///   already admitted: there is no `AUTH` record to replay and nothing
    ///   on the connection to challenge.
    pub(super) fn establish_peer(
        &mut self,
        id: u64,
        hello: proto::Hello,
        authenticated: bool,
    ) -> (u64, u64, bool) {
        if !self.conns.contains_key(&id) {
            return (0, 0, false);
        }
        let caps = hello.caps;
        let mut modes = 0;
        if let Some(caps) = &caps {
            if authenticated && caps.roles & proto::ROLE_FORWARDER != 0 {
                let ours_fmt = logpress_codec::FORMAT_VERSION as u64;
                let ours_attr = logpress_codec::semconv::ATTR_TABLE_VERSION as u64;
                // Both are silent-corruption hazards, not parse failures, so
                // a mismatch refuses the mode instead of risking the data.
                if caps.block_format_version == ours_fmt && caps.attr_table_version == ours_attr {
                    modes = caps.modes & proto::MODE_RESEAL;
                } else {
                    tracing::warn!(
                        "refusing blocks from connection {id} from {}: it writes block format \
                         {} and attribute table {:#010x}, we have {ours_fmt} and \
                         {ours_attr:#010x}",
                        self.source_of(id),
                        caps.block_format_version,
                        caps.attr_table_version
                    );
                }
            }
        }

        // Resolved before the connection is borrowed mutably, because it reads
        // the store.
        let peer = (modes != 0).then(|| {
            let mut peer = Box::new(PeerTables::default());
            if let Some(fid) = caps.as_ref().and_then(|c| c.forwarder_id) {
                peer.forwarder_id = fid;
                peer.resume_after = self.resume_point(&fid);
            }
            peer
        });
        let resume_after = peer.as_ref().map(|p| p.resume_after).unwrap_or(0);

        if let Some(c) = self.conns.get_mut(&id) {
            c.service = hello.service;
            c.peer = peer;
        }
        (modes, resume_after, caps.is_some())
    }

    /// Record how far we have durably accepted from a forwarder.
    ///
    /// Counterpart to [`Writer::resume_point`]: without this the mark resets
    /// to zero on every restart, and a reconnecting forwarder resends
    /// everything, which we would accept again.
    pub(super) fn advance_resume_point(&mut self, id: u64, seq: u64) {
        let Some(fid) = self
            .conns
            .get(&id)
            .and_then(|c| c.peer.as_ref())
            .map(|p| p.forwarder_id)
        else {
            return;
        };
        // Anonymous forwarders get no persisted mark: the key would be shared
        // by every one of them and would suppress the wrong blocks.
        if fid == [0u8; 16] {
            return;
        }
        if let Err(e) = self
            .store
            .meta_set(&format!("resume.{}", format_hex(&fid)), &seq.to_string())
        {
            tracing::warn!(
                "could not persist the resume mark for {}: {e:#}",
                format_hex(&fid)
            );
        }
    }

    /// Highest block sequence durably accepted from a forwarder.
    ///
    /// Persisted, so suppression survives a restart: otherwise a forwarder
    /// would resend everything, and we would accept it all again.
    pub(super) fn resume_point(&self, forwarder_id: &[u8; 16]) -> u64 {
        self.store
            .meta_get(&format!("resume.{}", format_hex(forwarder_id)))
            .ok()
            .flatten()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    }

    /// Apply a frame from a forwarding peer.
    ///
    /// Admission order is fixed, cheapest step first: verify the content
    /// hash, suppress duplicates, then decode. A catch-up flood after an
    /// outage can hold blocks outside our retention, which should cost a
    /// comparison, not a decode.
    pub(super) fn handle_peer_frame(&mut self, id: u64, ftype: u8, payload: &[u8]) -> Result<()> {
        match ftype {
            proto::T_TEMPLATE_SYNC => {
                let entries = logpress_wire::forward::parse_template_sync(payload)
                    .map_err(|e| anyhow::anyhow!("bad TEMPLATE_SYNC: {e}"))?;
                let peer = self.peer_mut(id)?;
                for e in entries {
                    // Redefining an id on one connection is a protocol error:
                    // blocks already admitted cite the old meaning.
                    //
                    // The whole scope is compared, not just the text: service
                    // and severity are part of a template's identity, so
                    // comparing text alone would let a redefinition through
                    // as a repeat.
                    if let Some(prev) = peer.templates.get(&e.template_id) {
                        if *prev != (e.service.clone(), e.severity, e.text.clone()) {
                            anyhow::bail!(
                                "peer redefined template {} on the same connection: had \
                                 {:?} at severity {}, now {:?} at severity {}",
                                e.template_id,
                                prev.2,
                                prev.1,
                                e.text,
                                e.severity
                            );
                        }
                    }
                    peer.templates
                        .insert(e.template_id, (e.service, e.severity, e.text));
                }
            }
            proto::T_KEY_SYNC => {
                let entries = logpress_wire::forward::parse_id_text(payload)
                    .map_err(|e| anyhow::anyhow!("bad KEY_SYNC: {e}"))?;
                let peer = self.peer_mut(id)?;
                for e in entries {
                    if e.id < logpress_codec::semconv::DYNAMIC_KEY_BASE {
                        anyhow::bail!(
                            "peer sent key id {} below the dynamic base; static ids are \
                             positions in a compiled table and are resolved locally",
                            e.id
                        );
                    }
                    peer.keys.insert(e.id, e.text);
                }
            }
            proto::T_GDICT_SYNC => {
                let entries = logpress_wire::forward::parse_id_text(payload)
                    .map_err(|e| anyhow::anyhow!("bad GDICT_SYNC: {e}"))?;
                let peer = self.peer_mut(id)?;
                for e in entries {
                    peer.gdict.insert(e.id, e.text);
                }
            }
            proto::T_BLOCK => {
                let frame = logpress_wire::forward::parse_block(payload)
                    .map_err(|e| anyhow::anyhow!("bad BLOCK: {e}"))?;
                self.admit_block(id, frame)?;
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn peer_mut(&mut self, id: u64) -> Result<&mut PeerTables> {
        self.conns
            .get_mut(&id)
            .and_then(|c| c.peer.as_deref_mut())
            .ok_or_else(|| anyhow::anyhow!("peer frame on a connection that is not a forwarder"))
    }

    /// Where a connection came from, for a line that has to name it.
    ///
    /// A connection number alone is not actionable: it means nothing outside
    /// this process, is reused after a restart, and can't be correlated with
    /// anything in an operator's infrastructure.
    ///
    /// The fallback is not a lie: every caller either holds a live
    /// connection, or is `recover` replaying the WAL, where there is no
    /// peer and `Source::default()` says so honestly.
    pub(super) fn source_of(&self, id: u64) -> logpress_wire::transport::Source {
        self.conns
            .get(&id)
            .map(|c| c.source.clone())
            .unwrap_or_default()
    }

    pub(super) fn reply(&self, id: u64, ftype: u8, payload: Vec<u8>) {
        if let Some(out) = self.conns.get(&id).and_then(|c| c.out.as_ref()) {
            let _ = out.send(proto::encode_frame(proto::DIR_TO_CLIENT, ftype, &payload));
        }
    }
}
