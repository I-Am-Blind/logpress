//! The frames this side writes and reads on the wire.

use super::*;

/// Whether a block made it onto the wire.
pub(super) enum Sent {
    Yes,
    /// Larger than the receiver said it would accept, once framed.
    TooLarge,
}

/// Ids already defined to the receiver on this connection.
#[derive(Default)]
pub(super) struct SentIds {
    pub(super) templates: std::collections::HashSet<u32>,
    pub(super) keys: std::collections::HashSet<u32>,
    pub(super) gdict: std::collections::HashSet<u32>,
}

pub(super) async fn write_item<W: AsyncWriteExt + Unpin>(
    wr: &mut W,
    item: &Outbound,
    sent: &mut SentIds,
    max_frame_bytes: u64,
) -> Result<Sent> {
    // Measured on the encoded frame, not on `block_bytes`. The frame also
    // carries the service list, stack text and origin attributes, so a block
    // just under the limit could still produce an over-length frame; the
    // receiver's decoder answers that by closing the connection, losing the
    // whole session instead of the one block.
    let block = forward::encode_block(&item.frame);
    if block.len() as u64 > max_frame_bytes {
        tracing::warn!(
            "block {} frames to {} bytes, above the upstream's {} limit; skipping it. \
             Lower storage.block_events if this recurs.",
            item.block_seq,
            block.len(),
            max_frame_bytes
        );
        return Ok(Sent::TooLarge);
    }

    // Syncs first: the receiver must be able to resolve every id the block
    // cites before it sees the block.
    let templates: Vec<_> = item
        .templates
        .iter()
        .filter(|t| sent.templates.insert(t.template_id))
        .cloned()
        .collect();
    if !templates.is_empty() {
        wr.write_all(&proto::encode_frame(
            proto::DIR_TO_AGENT,
            proto::T_TEMPLATE_SYNC,
            &forward::encode_template_sync(&templates),
        ))
        .await?;
    }
    let keys: Vec<_> = item
        .keys
        .iter()
        .filter(|e| sent.keys.insert(e.id))
        .cloned()
        .collect();
    if !keys.is_empty() {
        wr.write_all(&proto::encode_frame(
            proto::DIR_TO_AGENT,
            proto::T_KEY_SYNC,
            &forward::encode_id_text(&keys),
        ))
        .await?;
    }
    let gdict: Vec<_> = item
        .gdict
        .iter()
        .filter(|e| sent.gdict.insert(e.id))
        .cloned()
        .collect();
    if !gdict.is_empty() {
        wr.write_all(&proto::encode_frame(
            proto::DIR_TO_AGENT,
            proto::T_GDICT_SYNC,
            &forward::encode_id_text(&gdict),
        ))
        .await?;
    }
    wr.write_all(&proto::encode_frame(
        proto::DIR_TO_AGENT,
        proto::T_BLOCK,
        &block,
    ))
    .await?;
    Ok(Sent::Yes)
}

/// The three-frame exchange: `HELLO` is already on the wire, so this reads the
/// challenge, answers it, and reads the capability frame that follows.
///
/// Returns the post-authentication `SERVER_HELLO`. There is no path through
/// here that returns the pre-auth one, which keeps the caller from having to
/// know the difference.
pub(super) async fn handshake<R: AsyncReadExt + Unpin, W: AsyncWriteExt + Unpin>(
    rd: &mut R,
    wr: &mut W,
    dec: &mut FrameDecoder,
    buf: &mut [u8],
    credential: &Credential,
) -> Result<forward::ServerHello> {
    let challenge = read_server_hello(rd, dec, buf).await?;

    // Checked before anything else is believed. A version-4 receiver's
    // capability frame has a different layout, and enough of it lines up
    // that this end could read a usable mode out of one, then forward,
    // unauthenticated, to a build that was never going to check. The version
    // is the structural gate and it is checked structurally.
    if challenge.protocol_version < proto::MIN_FORWARDER_VERSION {
        anyhow::bail!(
            "upstream speaks protocol version {} and forwarding needs at least {}, \
             because below that a sender cannot prove who it is and the receiver \
             cannot ask. Upgrade the collector. No blocks were sent.",
            challenge.protocol_version,
            proto::MIN_FORWARDER_VERSION
        );
    }
    let Some(nonce) = &challenge.nonce else {
        // Reached when the receiver refused before challenging: an unknown
        // sender id, a role it will not serve, or a version mismatch. Its
        // `modes` is zero and the caller's diagnosis names both sides' numbers.
        if challenge.modes == 0 {
            return Ok(challenge);
        }
        anyhow::bail!(
            "upstream offered mode {} without a challenge, so nothing on this \
             connection was authenticated. No blocks were sent.",
            challenge.modes
        );
    };

    wr.write_all(&proto::encode_frame(
        proto::DIR_TO_AGENT,
        proto::T_AUTH,
        &proto::encode_auth(&logpress_auth::prove(&credential.secret, nonce)),
    ))
    .await?;

    read_server_hello(rd, dec, buf).await
}

pub(super) async fn read_server_hello<R: AsyncReadExt + Unpin>(
    rd: &mut R,
    dec: &mut FrameDecoder,
    buf: &mut [u8],
) -> Result<forward::ServerHello> {
    match read_frame(rd, dec, buf).await? {
        Some((proto::T_SERVER_HELLO, payload)) => {
            Ok(forward::parse_server_hello(&payload).context("parsing SERVER_HELLO")?)
        }
        Some((other, _)) => anyhow::bail!("expected SERVER_HELLO, got frame {other:#04x}"),
        // The likeliest cause by far is a receiver too old to know what a
        // forwarder is. Retrying at a lower version would land in the case
        // where blocks are accepted and silently discarded, so this is fatal
        // for the connection, not something to negotiate around.
        None => anyhow::bail!(
            "upstream closed without sending SERVER_HELLO — it is probably an older build \
             that does not support forwarding"
        ),
    }
}

/// Reads one frame, keeping the decoder and its partial-frame buffer across
/// calls. A decoder created per call would discard whatever was left over
/// from a frame that arrived split across two reads: this only shows up
/// under load or over a real network, and looks like a lost acknowledgement.
pub(super) async fn read_frame<R: AsyncReadExt + Unpin>(
    rd: &mut R,
    dec: &mut FrameDecoder,
    buf: &mut [u8],
) -> Result<Option<(u8, Vec<u8>)>> {
    loop {
        if let Some(f) = dec.next_frame().map_err(|e| anyhow::anyhow!("{e}"))? {
            // Wrong-direction frames are ignored, as the spec requires.
            if f.flags & 1 != proto::DIR_TO_CLIENT {
                continue;
            }
            return Ok(Some((f.ftype, f.payload)));
        }
        let n = rd.read(buf).await?;
        if n == 0 {
            return Ok(None);
        }
        dec.feed(&buf[..n]);
    }
}
