//! One connection: the handshake, then blocks until it ends.

use super::*;

/// One connection, from handshake until it fails.
#[allow(clippy::too_many_arguments)]
pub(super) async fn session(
    upstream: &Endpoint,
    cfg: &logpress_config::Forward,
    credential: &Credential,
    forwarder_id: [u8; 16],
    service: &str,
    pending: &mut VecDeque<Outbound>,
    queued_bytes: &mut usize,
    rx: &mut mpsc::UnboundedReceiver<Outbound>,
    state: &ForwardState,
    writer: &mpsc::UnboundedSender<Msg>,
) -> Result<Ended> {
    let stream = transport::connect(upstream).await?;
    let (mut rd, mut wr) = tokio::io::split(Box::pin(stream));

    let (mut dec, mut rbuf, server, resume_after) =
        negotiate(&mut rd, &mut wr, cfg, credential, forwarder_id, service).await?;

    let mut owed = reconcile_resume_point(resume_after, pending, queued_bytes, state)?;

    let (mut sent, mut unacked, window, mut sent_seq) = init_send_state(cfg, &server, resume_after);

    let outcome = async {
        loop {
            while unacked.len() < window {
                // Before deciding, so "the queue does not have it" is a fact,
                // not a race with the writer. `offer_upstream` sends the
                // block and only then raises the high mark, so a sequence at
                // or below the mark is already in this channel.
                while let Ok(o) = rx.try_recv() {
                    enqueue(pending, queued_bytes, o, cfg.max_queued_bytes, state);
                }
                // Strictly in sequence, from whichever source has it. Order
                // is load-bearing twice over: `sent_seq` only moves forward
                // and this end skips anything at or below it, and the
                // receiver's mark is cumulative, so a block sent after a
                // higher one is refused by both ends. Sending `owed` before
                // anything above it is what stops the mark moving past a gap.
                let queued_owed = if pending.front().map(|o| o.block_seq) == Some(owed) {
                    pending.pop_front()
                } else {
                    None
                };
                let item = if let Some(item) = queued_owed {
                    *queued_bytes = queued_bytes.saturating_sub(item.weight());
                    owed += 1;
                    item
                } else if owed <= state.high_seq.load(Ordering::Relaxed) {
                    // Sealed here, not in the queue: dropped under byte
                    // pressure, or lost with a session that failed mid-write.
                    let seq = owed;
                    owed += 1;
                    let Some(item) = request_block(writer, seq, state).await else {
                        // Reported and counted by the writer, the end that
                        // knows whether it was compacted or expired and how
                        // many events went with it. A sequence it cannot
                        // produce is a permanent hole; stepping over it keeps
                        // one from stalling the link.
                        continue;
                    };
                    item
                } else {
                    // Nothing owed that this store has sealed. Anything else
                    // arrives on the queue.
                    break;
                };
                if item.block_seq <= sent_seq {
                    continue;
                }
                match write_item(&mut wr, &item, &mut sent, server.max_block_frame_bytes).await? {
                    Sent::Yes => {
                        sent_seq = item.block_seq;
                        unacked.push_back(item);
                    }
                    // Dropped and not put back: it would be refused
                    // identically forever and block every later block behind
                    // it. Counted, because it is silent loss on the upstream
                    // copy in the same way a queue drop is, except not
                    // recoverable, since a re-read produces the same
                    // over-length frame.
                    Sent::TooLarge => {
                        state.oversize.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }

            tokio::select! {
                frame = read_frame(&mut rd, &mut dec, &mut rbuf) => match frame? {
                    Some((ftype, payload)) => match ftype {
                        proto::T_BLOCK_ACK => {
                            let acked = forward::parse_block_ack(&payload)
                                .context("parsing BLOCK_ACK")?;
                            // Cumulative: everything at or below the mark is
                            // durable there, whether or not we saw its own ack.
                            while unacked.front().is_some_and(|o| o.block_seq <= acked) {
                                unacked.pop_front();
                            }
                        }
                        proto::T_BLOCK_REJECT => {
                            let (seq, reason, detail) = forward::parse_block_reject(&payload)
                                .context("parsing BLOCK_REJECT")?;
                            if reason.is_permanent() {
                                unacked.retain(|o| o.block_seq != seq);
                                if reason.is_failure() {
                                    tracing::warn!(
                                        "upstream permanently refused block {seq}: {} {detail}",
                                        reason.as_str()
                                    );
                                }
                            } else {
                                // Ending the session requeues everything still
                                // unacknowledged, this block included.
                                tracing::info!(
                                    "upstream is {} for block {seq}; will retry",
                                    reason.as_str()
                                );
                                return Ok(Ended::Connection);
                            }
                        }
                        _ => {}
                    },
                    None => anyhow::bail!("upstream closed the connection"),
                },
                item = rx.recv() => match item {
                    Some(item) => {
                        enqueue(pending, queued_bytes, item, cfg.max_queued_bytes, state)
                    }
                    None => return Ok(Ended::WriterGone),
                },
            }
        }
    }
    .await;

    // Whatever ended the session, unacknowledged work goes back on the queue
    // in order. Rust has no `finally`, so this must sit on every exit path:
    // the loop above is an inner block, not the function body, so it can.
    while let Some(item) = unacked.pop_back() {
        *queued_bytes += item.weight();
        pending.push_front(item);
    }
    outcome
}

/// Sends `HELLO`, then waits out the receiver's three-frame handshake inside
/// one `handshake_timeout_ms` budget and checks that it landed on a mode this
/// build can send and named a resume point. Returns the frame decoder and its
/// partial-frame buffer so the caller can keep reading with them, plus the
/// post-authentication `SERVER_HELLO` and the resume point it carried.
async fn negotiate<R: AsyncReadExt + Unpin, W: AsyncWriteExt + Unpin>(
    rd: &mut R,
    wr: &mut W,
    cfg: &logpress_config::Forward,
    credential: &Credential,
    forwarder_id: [u8; 16],
    service: &str,
) -> Result<(FrameDecoder, Vec<u8>, forward::ServerHello, u64)> {
    let hello = Hello {
        version: proto::PROTOCOL_VERSION,
        service: service.to_string(),
        instance_id: format_hex(&forwarder_id),
        pid: std::process::id() as u64,
        start_unix_nanos: 0,
        caps: Some(Capabilities {
            roles: proto::ROLE_FORWARDER,
            forwarder_id: Some(forwarder_id),
            block_format_version: logpress_codec::FORMAT_VERSION as u64,
            attr_table_version: logpress_codec::semconv::ATTR_TABLE_VERSION as u64,
            modes: proto::MODE_RESEAL,
            // Public, and it proves nothing: it names which secret the receiver
            // should check the proof against.
            sender_id: Some(credential.sender_id.clone()),
        }),
    };
    wr.write_all(&proto::encode_frame(
        proto::DIR_TO_AGENT,
        proto::T_HELLO,
        &proto::encode_hello(&hello),
    ))
    .await?;

    // No blocks before the receiver has said what it can do. An older
    // receiver ignores unknown frame types, so without this the sender
    // would stream blocks into something that silently discards every one.
    //
    // The whole three-frame exchange sits inside one `handshake_timeout_ms`,
    // not one budget per frame. That setting's own documentation describes
    // the failure a second round trip could reintroduce (a receiver that
    // answers nothing while this end waits and its queue drops the oldest
    // block), so the added round trip is spent from the same budget instead
    // of doubling it.
    let mut dec = FrameDecoder::new();
    let mut rbuf = vec![0u8; 16 * 1024];
    let server = tokio::time::timeout(
        Duration::from_millis(cfg.handshake_timeout_ms),
        handshake(rd, wr, &mut dec, &mut rbuf, credential),
    )
    .await
    .map_err(|_| {
        anyhow::anyhow!(
            "upstream accepted the connection but did not finish the handshake within {}ms \
             — no SERVER_HELLO, or no answer to the credential we offered. \
             An older receiver ignores frame types it does not know, so it looks exactly \
             like this — check that the upstream is running a build with `logpress collector`. \
             No blocks were sent.",
            cfg.handshake_timeout_ms
        )
    })??;
    if server.modes & proto::MODE_RESEAL == 0 {
        anyhow::bail!(
            "upstream accepts no mode this build can send (its modes={}, \
             block format {} vs ours {}, attribute table {:#010x} vs ours {:#010x}). \
             A version mismatch on either is refused rather than risked.",
            server.modes,
            server.block_format_version,
            logpress_codec::FORMAT_VERSION,
            server.attr_table_version,
            logpress_codec::semconv::ATTR_TABLE_VERSION
        );
    }
    // A mode without a resume mark is not an authenticated session, whatever
    // else the frame said. Refusing here, instead of defaulting to zero,
    // keeps a receiver that answered the pre-auth form and then advertised a
    // mode from getting blocks it never authenticated to receive.
    let Some(resume_after) = server.resume_after else {
        anyhow::bail!(
            "upstream advertised mode {} without a resume point, which only the \
             post-authentication capability frame carries. No blocks were sent.",
            server.modes
        );
    };
    Ok((dec, rbuf, server, resume_after))
}

/// Refuses a resume mark this store could not have produced, trims anything
/// the receiver already holds durably out of the pending queue, and returns
/// the lowest block sequence still owed to it.
fn reconcile_resume_point(
    resume_after: u64,
    pending: &mut VecDeque<Outbound>,
    queued_bytes: &mut usize,
    state: &ForwardState,
) -> Result<u64> {
    // A mark above anything this store has sealed is not a mark: the
    // receiver is claiming durability for blocks that do not exist here.
    //
    // Refused, not believed, and refused before the queue is trimmed
    // against it, since that trim is unconditional and destructive: a
    // receiver answering `u64::MAX` would empty the send queue and, since
    // this is also the backfill's lower bound, suppress every re-read of
    // the same blocks, which would then sit on local disk forever unread.
    // The forward handshake proves the sender to the receiver; nothing
    // proves the receiver to the sender, so this end bounds what it acts on
    // itself, with no protocol change and no round trip.
    //
    // The one way a well-behaved receiver produces it is a sender restored
    // from a backup older than what the receiver has already accepted,
    // since `forward.block_seq` is restored with `meta.db` and the
    // receiver's mark is not. Continuing from that state loses new data
    // silently, since every block sealed from now on reuses a sequence the
    // receiver already believes it has and suppresses as a duplicate.
    // Refusing names both numbers, and the operator's fix is to reset one
    // side.
    //
    // The other way is a race with `Writer::attach_forwarder`, which seeds
    // `high_seq` from the persisted mark while this task is already running.
    // That one heals itself: the connection is refused, the backoff runs, and
    // the seeding has long since happened by the next attempt.
    let high = state.high_seq.load(Ordering::Relaxed);
    if resume_after > high {
        anyhow::bail!(
            "upstream says it has durably accepted up to block {resume_after} and this \
             store has only sealed {high}. Refusing the connection rather than acting on \
             it: the resume mark discards the send queue, so believing this one would \
             drop every queued block and suppress every re-read of it. Either the \
             upstream is not the one this data directory was forwarding to, or this data \
             directory was restored from a backup older than what the upstream holds — in \
             which case every block sealed from here on reuses a sequence the upstream \
             will refuse as a duplicate. Reset one side before forwarding again. \
             No blocks were sent."
        );
    }

    // Anything at or below the receiver's mark is already durable there.
    //
    // Counted, because this is the only place a peer's word removes data
    // from this queue. Ordinary and expected (a session that ended with
    // blocks written but unacknowledged puts them back, and the next mark
    // says the receiver had them after all), but a number that moves in
    // bulk is a receiver claiming more than it holds, and without a
    // counter that looks exactly like a quiet link.
    let mut superseded = 0u64;
    pending.retain(|o| {
        let keep = o.block_seq > resume_after;
        if !keep {
            *queued_bytes = queued_bytes.saturating_sub(o.weight());
            superseded += 1;
        }
        keep
    });
    if superseded > 0 {
        let total = state.superseded.fetch_add(superseded, Ordering::Relaxed) + superseded;
        tracing::debug!(
            "upstream resumes after block {resume_after}, so {superseded} queued block(s) \
             are already durable there and were dropped from the queue ({total} so far)"
        );
    }

    // The lowest sequence the receiver is still owed.
    //
    // `resume_after` is already exactly the right backfill query: both ends
    // reject anything at or below it, so what is still owed is everything
    // above it. Holding the mark back at a gap instead would stop
    // forwarding permanently, since the sender cannot fill a gap it is
    // held at.
    //
    // A mark, not a set of missing sequences: `block_seq` is dense, the
    // queue holds a contiguous ascending run, and `enqueue` evicts from the
    // front, so what is missing is always "everything from here up that the
    // queue does not have," which one integer says exactly. A set would
    // need one entry per dropped block, largest exactly when an upstream is
    // down for a long time.
    //
    // It advances by one per block whatever happens to that block (sent,
    // refused as too large, or unresolvable), so a block that cannot be
    // produced is reported and stepped over instead of stalling the link.
    let mut owed = resume_after.saturating_add(1);
    // Nothing below the first mapping row can be produced, so asking about
    // it costs a round trip and a warning each and answers nothing. Reported
    // once, as a range, to say plainly "these are gone".
    let low = state.low_seq.load(Ordering::Relaxed);
    if owed < low {
        let n = low - owed;
        let last = low - 1;
        tracing::warn!(
            "upstream resumes after block {resume_after}, but this store's oldest \
             re-readable sequence is {low}: {n} sequence(s), {owed}..={last}, cannot be \
             offered again. They were forwarded before this store recorded which block \
             each sequence named, or their blocks have since been compacted away. If the \
             upstream never received them its copy is missing those events."
        );
        owed = low;
    }
    if owed <= high {
        tracing::info!(
            "upstream resumes after block {resume_after} and this store has sealed up to \
             {high}; anything in between that the queue no longer holds will be re-read \
             from local storage"
        );
    }
    Ok(owed)
}

/// Starting state for one connection's send loop: empty per-connection id
/// tables, an empty unacknowledged queue, the in-flight window both ends
/// agreed to, and the sequence to treat as already sent.
fn init_send_state(
    cfg: &logpress_config::Forward,
    server: &forward::ServerHello,
    resume_after: u64,
) -> (SentIds, VecDeque<Outbound>, usize, u64) {
    // The receiver's id tables are scoped to the connection, so what it already
    // knows is exactly what this session has sent. A reconnect starts empty and
    // every cited id travels again.
    let sent = SentIds::default();

    // Written to the socket but not yet acknowledged, oldest first.
    //
    // Held, not forgotten. A block handed to the kernel is not a block the
    // receiver has stored: if the connection fails now, every one of these
    // must be offered again. Dropped at send time, they would be lost from
    // the upstream copy on a mid-flight disconnect, and a later block's
    // acknowledgement would advance the resume mark past the gap, so the
    // next session would not resend them either.
    let unacked: VecDeque<Outbound> = VecDeque::new();

    let window = cfg
        .max_inflight_blocks
        .min(server.max_inflight_blocks.max(1) as usize);
    let sent_seq = resume_after;
    (sent, unacked, window, sent_seq)
}

/// Why a session stopped.
pub(super) enum Ended {
    /// This connection is finished; reconnect and carry on.
    Connection,
    /// The writer has shut down, so there will never be another block.
    WriterGone,
}
