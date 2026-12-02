//! The forwarding protocol: one logpress instance sending sealed blocks to
//! another.
//!
//! Separate from [`crate::proto`], the SDK's wire: they share only framing,
//! since an SDK sends events it just produced and a forwarder sends blocks it
//! already stored.
//!
//! Layouts are normative in `docs/WIRE.md` (version 5); where this file and
//! that document disagree, the document wins.
//!
//! A sealed block references templates, dictionary strings and attribute keys
//! by number, and those numbers are positions in tables owned by the store
//! that wrote it: read against another instance's tables they resolve to
//! different strings with no error, since every id stays in range. The sync
//! frames carry the meaning behind every id a block cites, so a receiver that
//! cannot resolve one must reject the block instead of falling back to its
//! own tables.

use crate::proto::{read_array, ProtoError, Result};
use logpress_codec::varint::{write_bytes, write_svarint, write_uvarint, Reader};

/// Sidecar presence bits on a `BLOCK` frame.
const SIDECAR_TEMPLATE_BLOOM: u8 = 1 << 0;
const SIDECAR_TRACEID_BLOOM: u8 = 1 << 1;

/// Why a receiver refused a block.
///
/// Split into permanent and transient: retrying a permanent rejection builds
/// a poison-message loop, since the block is refused identically forever and
/// every later block queues behind it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum RejectReason {
    Malformed = 0,
    UnsupportedBlockFormat = 1,
    TrainedDictionary = 2,
    TooLarge = 3,
    MissingTemplate = 4,
    MissingKey = 5,
    MissingDictEntry = 6,
    ContentHashMismatch = 7,
    SidecarMismatch = 8,
    Duplicate = 9,
    Busy = 10,
    OutOfSpace = 11,
}

impl RejectReason {
    pub fn from_u8(v: u8) -> Option<RejectReason> {
        use RejectReason::*;
        Some(match v {
            0 => Malformed,
            1 => UnsupportedBlockFormat,
            2 => TrainedDictionary,
            3 => TooLarge,
            4 => MissingTemplate,
            5 => MissingKey,
            6 => MissingDictEntry,
            7 => ContentHashMismatch,
            8 => SidecarMismatch,
            9 => Duplicate,
            10 => Busy,
            11 => OutOfSpace,
            _ => return None,
        })
    }

    /// Whether resending the same block could ever succeed.
    pub fn is_permanent(self) -> bool {
        !matches!(self, RejectReason::Busy | RejectReason::OutOfSpace)
    }

    /// A duplicate is permanent but not a failure: the receiver already has the
    /// block, so the sender treats it as an acknowledgement.
    pub fn is_failure(self) -> bool {
        self != RejectReason::Duplicate
    }

    pub fn as_str(self) -> &'static str {
        use RejectReason::*;
        match self {
            Malformed => "malformed",
            UnsupportedBlockFormat => "unsupported_block_format",
            TrainedDictionary => "trained_dictionary",
            TooLarge => "too_large",
            MissingTemplate => "missing_template",
            MissingKey => "missing_key",
            MissingDictEntry => "missing_dict_entry",
            ContentHashMismatch => "content_hash_mismatch",
            SidecarMismatch => "sidecar_mismatch",
            Duplicate => "duplicate",
            Busy => "busy",
            OutOfSpace => "out_of_space",
        }
    }
}

/// A block in flight, with everything a receiver needs to admit it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockFrame {
    pub block_seq: u64,
    pub n_events: u64,
    pub ts_min: u64,
    pub ts_max: u64,
    /// Advisory, for ratio reporting: a receiver recomputes it instead of
    /// trusting it.
    pub raw_bytes: u64,
    pub services: Vec<String>,
    /// Frame-hash to frame-text, for every stack the block references. Not
    /// optional: a block whose stack hash is unresolvable does not decode.
    pub stacks: Vec<(u64, String)>,
    pub template_bloom: Option<Vec<u8>>,
    pub traceid_bloom: Option<Vec<u8>>,
    pub origin_host: String,
    pub origin_attrs: Vec<(String, String)>,
    /// fnv1a64 over `block_bytes`. An integrity check the block format does not
    /// carry; explicitly not a security property.
    pub content_hash: u64,
    pub block_bytes: Vec<u8>,
}

/// Presence bits on a `SERVER_HELLO`.
///
/// A flags byte, not "these fields are always here": from version 5 the
/// frame is sent twice on one connection, and the two forms differ in what
/// they may contain. See [`ServerHello`].
const SH_NONCE: u8 = 1 << 0;
const SH_RESUME_AFTER: u8 = 1 << 1;
/// Reserved for a gap-aware acknowledgement; never set by this build.
///
/// `resume_after` is a single number and cannot describe a gap, so a block
/// dropped from the send queue is skipped forever unless a future receiver
/// can report which sequences are missing. Reserving this bit lets that
/// happen without a sixth protocol version, since this build already skips a
/// length-prefixed field behind it.
///
/// Bits 3 and up are reserved and MUST be zero.
const SH_ACK_RANGES: u8 = 1 << 2;

/// The receiver's capabilities, sent before it will accept any block.
///
/// From version 5 a forwarding connection sees this frame twice:
///
/// * pre-auth, in answer to `HELLO`: `modes = 0`, a `nonce`, and no
///   `resume_after`.
/// * post-auth, in answer to an `AUTH` that verified: the real `modes`, the
///   real `resume_after`, and no nonce.
///
/// `resume_after` is looked up from the forwarder's self-declared
/// `forwarder_id`, and the pre-auth frame is written before any credential is
/// checked; sending it there would leak how much a named data directory has
/// stored to anyone who can open a socket and guess an id. The field is
/// structurally absent in that form, closing the leak without relying on a
/// check a later change could drop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerHello {
    pub protocol_version: u64,
    pub block_format_version: u64,
    pub attr_table_version: u64,
    /// Accepted receive modes. Zero means none, and the sender must not send.
    pub modes: u64,
    pub max_block_frame_bytes: u64,
    pub max_inflight_blocks: u64,
    /// The challenge, present only in the pre-auth form.
    pub nonce: Option<Vec<u8>>,
    /// Highest `block_seq` durably accepted from this sender, or 0.
    ///
    /// `None` until the connection has authenticated.
    pub resume_after: Option<u64>,
    /// Reserved, set by the `SH_ACK_RANGES` bit. Never `Some` from this
    /// build; parsed only so a future receiver setting it does not shift the
    /// fields after it.
    pub ack_ranges: Option<Vec<u8>>,
    pub receiver_id: [u8; 16],
}

/// One template the sender's blocks cite, in the sender's numbering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateSyncEntry {
    pub template_id: u32,
    pub service: String,
    /// Part of the receiver's template scope, so two same-text templates logged
    /// at different severities do not collapse into one.
    pub severity: i32,
    pub text: String,
}

/// A dynamic attribute key or a global dictionary entry, in the sender's
/// numbering. Both are `(id, text)` and share an encoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdText {
    pub id: u32,
    pub text: String,
}

// ------------------------------------------------------------------ encoding

pub fn encode_block(b: &BlockFrame) -> Vec<u8> {
    let mut o = Vec::with_capacity(b.block_bytes.len() + 512);
    o.push(0); // frame_flags: no chunking in version 4
    o.extend_from_slice(&b.block_seq.to_le_bytes());

    let mut sidecar = 0u8;
    if b.template_bloom.is_some() {
        sidecar |= SIDECAR_TEMPLATE_BLOOM;
    }
    if b.traceid_bloom.is_some() {
        sidecar |= SIDECAR_TRACEID_BLOOM;
    }
    o.push(sidecar);

    write_uvarint(&mut o, b.n_events);
    o.extend_from_slice(&b.ts_min.to_le_bytes());
    o.extend_from_slice(&b.ts_max.to_le_bytes());
    o.extend_from_slice(&b.raw_bytes.to_le_bytes());

    write_uvarint(&mut o, b.services.len() as u64);
    for s in &b.services {
        write_bytes(&mut o, s.as_bytes());
    }

    write_uvarint(&mut o, b.stacks.len() as u64);
    for (hash, frames) in &b.stacks {
        o.extend_from_slice(&hash.to_le_bytes());
        write_bytes(&mut o, frames.as_bytes());
    }

    if let Some(bloom) = &b.template_bloom {
        write_bytes(&mut o, bloom);
    }
    if let Some(bloom) = &b.traceid_bloom {
        write_bytes(&mut o, bloom);
    }

    write_bytes(&mut o, b.origin_host.as_bytes());
    write_uvarint(&mut o, b.origin_attrs.len() as u64);
    for (k, v) in &b.origin_attrs {
        write_bytes(&mut o, k.as_bytes());
        write_bytes(&mut o, v.as_bytes());
    }

    o.extend_from_slice(&b.content_hash.to_le_bytes());
    // Length-prefixed, not "the rest of the frame": a later version can
    // append a field without a flag day.
    write_bytes(&mut o, &b.block_bytes);
    o
}

pub fn encode_server_hello(h: &ServerHello) -> Vec<u8> {
    let mut o = Vec::with_capacity(96);
    write_uvarint(&mut o, h.protocol_version);
    write_uvarint(&mut o, h.block_format_version);
    write_uvarint(&mut o, h.attr_table_version);
    write_uvarint(&mut o, h.modes);
    write_uvarint(&mut o, h.max_block_frame_bytes);
    write_uvarint(&mut o, h.max_inflight_blocks);

    let mut fields = 0u8;
    if h.nonce.is_some() {
        fields |= SH_NONCE;
    }
    if h.resume_after.is_some() {
        fields |= SH_RESUME_AFTER;
    }
    if h.ack_ranges.is_some() {
        fields |= SH_ACK_RANGES;
    }
    o.push(fields);
    if let Some(n) = &h.nonce {
        write_bytes(&mut o, n);
    }
    if let Some(v) = h.resume_after {
        o.extend_from_slice(&v.to_le_bytes());
    }
    if let Some(a) = &h.ack_ranges {
        write_bytes(&mut o, a);
    }
    // Last, after the optional fields, so that adding one never moves it.
    o.extend_from_slice(&h.receiver_id);
    o
}

pub fn encode_template_sync(entries: &[TemplateSyncEntry]) -> Vec<u8> {
    let mut o = Vec::with_capacity(entries.len() * 64);
    write_uvarint(&mut o, entries.len() as u64);
    for e in entries {
        write_uvarint(&mut o, e.template_id as u64);
        write_bytes(&mut o, e.service.as_bytes());
        write_svarint(&mut o, e.severity as i64);
        write_bytes(&mut o, e.text.as_bytes());
    }
    o
}

pub fn encode_id_text(entries: &[IdText]) -> Vec<u8> {
    let mut o = Vec::with_capacity(entries.len() * 32);
    write_uvarint(&mut o, entries.len() as u64);
    for e in entries {
        write_uvarint(&mut o, e.id as u64);
        write_bytes(&mut o, e.text.as_bytes());
    }
    o
}

pub fn encode_block_ack(block_seq: u64) -> Vec<u8> {
    block_seq.to_le_bytes().to_vec()
}

pub fn encode_block_reject(block_seq: u64, reason: RejectReason, detail: &str) -> Vec<u8> {
    let mut o = Vec::with_capacity(detail.len() + 16);
    o.extend_from_slice(&block_seq.to_le_bytes());
    o.push(reason as u8);
    write_bytes(&mut o, detail.as_bytes());
    o
}

// ------------------------------------------------------------------ decoding

fn u64_le(r: &mut Reader<'_>) -> Result<u64> {
    Ok(u64::from_le_bytes(read_array(r)?))
}

/// Read a count, refusing anything larger than the bytes that remain could
/// possibly describe. A peer-chosen count must never size an allocation.
fn bounded_count(r: &mut Reader<'_>, min_bytes_each: usize, what: &str) -> Result<usize> {
    let n = r.usize_varint()?;
    let ceiling = r.remaining() / min_bytes_each.max(1) + 1;
    if n > ceiling {
        return Err(ProtoError::Malformed(format!(
            "{what} count {n} exceeds what {} remaining bytes can hold",
            r.remaining()
        )));
    }
    Ok(n)
}

pub fn parse_block(payload: &[u8]) -> Result<BlockFrame> {
    let mut r = Reader::new(payload);

    let frame_flags = r.u8()?;
    if frame_flags != 0 {
        return Err(ProtoError::Malformed(format!(
            "reserved frame flag bits set: {frame_flags:#04x}"
        )));
    }
    let block_seq = u64_le(&mut r)?;
    let sidecar = r.u8()?;
    if sidecar & !(SIDECAR_TEMPLATE_BLOOM | SIDECAR_TRACEID_BLOOM) != 0 {
        return Err(ProtoError::Malformed(format!(
            "reserved sidecar flag bits set: {sidecar:#04x}"
        )));
    }

    let n_events = r.uvarint()?;
    let ts_min = u64_le(&mut r)?;
    let ts_max = u64_le(&mut r)?;
    let raw_bytes = u64_le(&mut r)?;

    let n_services = bounded_count(&mut r, 1, "services")?;
    let mut services = Vec::with_capacity(n_services);
    for _ in 0..n_services {
        services.push(r.str()?.to_string());
    }

    let n_stacks = bounded_count(&mut r, 9, "stacks")?;
    let mut stacks = Vec::with_capacity(n_stacks);
    for _ in 0..n_stacks {
        let hash = u64_le(&mut r)?;
        stacks.push((hash, r.str()?.to_string()));
    }

    let template_bloom = (sidecar & SIDECAR_TEMPLATE_BLOOM != 0)
        .then(|| r.bytes().map(<[u8]>::to_vec))
        .transpose()?;
    let traceid_bloom = (sidecar & SIDECAR_TRACEID_BLOOM != 0)
        .then(|| r.bytes().map(<[u8]>::to_vec))
        .transpose()?;

    let origin_host = r.str()?.to_string();
    let n_attrs = bounded_count(&mut r, 2, "origin attributes")?;
    let mut origin_attrs = Vec::with_capacity(n_attrs);
    for _ in 0..n_attrs {
        let k = r.str()?.to_string();
        origin_attrs.push((k, r.str()?.to_string()));
    }

    let content_hash = u64_le(&mut r)?;
    let block_bytes = r.bytes()?.to_vec();

    Ok(BlockFrame {
        block_seq,
        n_events,
        ts_min,
        ts_max,
        raw_bytes,
        services,
        stacks,
        template_bloom,
        traceid_bloom,
        origin_host,
        origin_attrs,
        content_hash,
        block_bytes,
    })
}

pub fn parse_server_hello(payload: &[u8]) -> Result<ServerHello> {
    let mut r = Reader::new(payload);
    let protocol_version = r.uvarint()?;
    let block_format_version = r.uvarint()?;
    let attr_table_version = r.uvarint()?;
    let modes = r.uvarint()?;
    let max_block_frame_bytes = r.uvarint()?;
    let max_inflight_blocks = r.uvarint()?;

    let fields = r.u8()?;
    if fields & !(SH_NONCE | SH_RESUME_AFTER | SH_ACK_RANGES) != 0 {
        return Err(ProtoError::Malformed(format!(
            "reserved SERVER_HELLO field bits set: {fields:#04x}"
        )));
    }
    let nonce = (fields & SH_NONCE != 0)
        .then(|| r.bytes().map(<[u8]>::to_vec))
        .transpose()?;
    let resume_after = (fields & SH_RESUME_AFTER != 0)
        .then(|| u64_le(&mut r))
        .transpose()?;
    let ack_ranges = (fields & SH_ACK_RANGES != 0)
        .then(|| r.bytes().map(<[u8]>::to_vec))
        .transpose()?;
    Ok(ServerHello {
        protocol_version,
        block_format_version,
        attr_table_version,
        modes,
        max_block_frame_bytes,
        max_inflight_blocks,
        nonce,
        resume_after,
        ack_ranges,
        receiver_id: read_array(&mut r)?,
    })
}

pub fn parse_template_sync(payload: &[u8]) -> Result<Vec<TemplateSyncEntry>> {
    let mut r = Reader::new(payload);
    let n = bounded_count(&mut r, 4, "templates")?;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let template_id = u32::try_from(r.uvarint()?)
            .map_err(|_| ProtoError::Malformed("template id out of range".into()))?;
        let service = r.str()?.to_string();
        let severity = i32::try_from(r.svarint()?)
            .map_err(|_| ProtoError::Malformed("severity out of range".into()))?;
        out.push(TemplateSyncEntry {
            template_id,
            service,
            severity,
            text: r.str()?.to_string(),
        });
    }
    Ok(out)
}

pub fn parse_id_text(payload: &[u8]) -> Result<Vec<IdText>> {
    let mut r = Reader::new(payload);
    let n = bounded_count(&mut r, 2, "entries")?;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let id = u32::try_from(r.uvarint()?)
            .map_err(|_| ProtoError::Malformed("id out of range".into()))?;
        out.push(IdText {
            id,
            text: r.str()?.to_string(),
        });
    }
    Ok(out)
}

pub fn parse_block_ack(payload: &[u8]) -> Result<u64> {
    u64_le(&mut Reader::new(payload))
}

pub fn parse_block_reject(payload: &[u8]) -> Result<(u64, RejectReason, String)> {
    let mut r = Reader::new(payload);
    let seq = u64_le(&mut r)?;
    let raw = r.u8()?;
    let reason = RejectReason::from_u8(raw)
        .ok_or_else(|| ProtoError::Malformed(format!("unknown reject reason {raw}")))?;
    Ok((seq, reason, r.str()?.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_block() -> BlockFrame {
        BlockFrame {
            block_seq: 7,
            n_events: 1234,
            ts_min: 1_700_000_000_000_000_000,
            ts_max: 1_700_000_009_000_000_000,
            raw_bytes: 999,
            services: vec!["checkout".into(), "api".into()],
            stacks: vec![(0xdead_beef, "at foo\nat bar".into())],
            template_bloom: Some(vec![1, 2, 3]),
            traceid_bloom: None,
            origin_host: "web-01".into(),
            origin_attrs: vec![("k8s.pod.name".into(), "web-01-abc".into())],
            content_hash: 0x0123_4567_89ab_cdef,
            block_bytes: vec![9u8; 64],
        }
    }

    #[test]
    fn a_block_frame_round_trips() {
        let b = sample_block();
        assert_eq!(parse_block(&encode_block(&b)).unwrap(), b);
    }

    /// Reading them in the wrong order would silently mis-assign one bloom's
    /// bytes to the other.
    #[test]
    fn each_bloom_is_independently_optional() {
        for (t, i) in [
            (None, None),
            (Some(vec![1]), None),
            (None, Some(vec![2])),
            (Some(vec![1]), Some(vec![2])),
        ] {
            let b = BlockFrame {
                template_bloom: t,
                traceid_bloom: i,
                ..sample_block()
            };
            assert_eq!(parse_block(&encode_block(&b)).unwrap(), b);
        }
    }

    #[test]
    fn reserved_flag_bits_are_refused() {
        let mut bytes = encode_block(&sample_block());
        bytes[0] = 0x01; // frame_flags: chunking, not defined in version 4
        assert!(parse_block(&bytes).is_err());

        let mut bytes = encode_block(&sample_block());
        bytes[9] = 0xfc; // sidecar_flags reserved bits
        assert!(parse_block(&bytes).is_err());
    }

    /// A peer-chosen count must never size an allocation, or a malformed
    /// frame becomes an out-of-memory kill.
    #[test]
    fn a_count_larger_than_the_payload_is_refused_not_allocated() {
        let mut bytes = encode_block(&sample_block());
        // n_services sits after frame_flags, block_seq, sidecar, n_events,
        // ts_min, ts_max, raw_bytes.
        let at = 1 + 8 + 1 + 2 + 8 + 8 + 8;
        bytes[at] = 0x7f;
        assert!(
            parse_block(&bytes).is_err(),
            "an implausible count must be refused"
        );
    }

    #[test]
    fn a_truncated_frame_errors_rather_than_panicking() {
        let full = encode_block(&sample_block());
        for cut in 0..full.len() {
            let _ = parse_block(&full[..cut]);
        }
    }

    fn post_auth_hello() -> ServerHello {
        ServerHello {
            protocol_version: 5,
            block_format_version: 4,
            attr_table_version: 0x6754_2cf0,
            modes: crate::proto::MODE_RESEAL,
            max_block_frame_bytes: 16 << 20,
            max_inflight_blocks: 4,
            nonce: None,
            resume_after: Some(41),
            ack_ranges: None,
            receiver_id: [7u8; 16],
        }
    }

    #[test]
    fn server_hello_round_trips_in_both_forms() {
        assert_eq!(
            parse_server_hello(&encode_server_hello(&post_auth_hello())).unwrap(),
            post_auth_hello()
        );
        let pre = ServerHello {
            modes: 0,
            nonce: Some(vec![9u8; 32]),
            resume_after: None,
            ..post_auth_hello()
        };
        assert_eq!(parse_server_hello(&encode_server_hello(&pre)).unwrap(), pre);
    }

    /// The pre-auth frame must not carry the resume mark at all: not zero,
    /// absent. Zero is a value a sender could act on; absence cannot be
    /// misread.
    ///
    /// Asserted on the bytes as well as the struct, since the struct could
    /// keep the field while the encoder quietly started writing a default.
    #[test]
    fn the_pre_auth_server_hello_has_no_resume_after_field() {
        let pre = ServerHello {
            modes: 0,
            nonce: Some(vec![9u8; 32]),
            resume_after: None,
            ..post_auth_hello()
        };
        let with_mark = ServerHello {
            resume_after: Some(0),
            ..pre.clone()
        };
        assert_eq!(
            encode_server_hello(&with_mark).len(),
            encode_server_hello(&pre).len() + 8,
            "the mark is eight bytes, and the pre-auth frame must not spend them"
        );
        assert_eq!(
            parse_server_hello(&encode_server_hello(&pre))
                .unwrap()
                .resume_after,
            None
        );
    }

    /// The reserved `ack_ranges` slot: this build never sets the bit, but
    /// must skip the field correctly when a later receiver does, or
    /// `receiver_id` lands on the wrong bytes and the field costs a sixth
    /// protocol version instead of reusing the reserved one.
    #[test]
    fn a_reserved_ack_ranges_field_is_skipped_not_misread() {
        let h = ServerHello {
            ack_ranges: Some(vec![1, 2, 3, 4, 5]),
            ..post_auth_hello()
        };
        let got = parse_server_hello(&encode_server_hello(&h)).unwrap();
        assert_eq!(got, h);
        assert_eq!(got.receiver_id, [7u8; 16]);
        assert_eq!(got.resume_after, Some(41));
    }

    #[test]
    fn reserved_server_hello_field_bits_are_refused() {
        let mut bytes = encode_server_hello(&post_auth_hello());
        // The flags byte sits after six varints, all one byte wide here except
        // the ones this test does not depend on. Find it by rebuilding a frame
        // with no optional fields and taking the length difference.
        let bare = encode_server_hello(&ServerHello {
            resume_after: None,
            ..post_auth_hello()
        });
        let at = bare.len() - 16 - 1;
        assert_eq!(bytes[at], SH_RESUME_AFTER, "found the flags byte");
        bytes[at] = 0x80;
        assert!(parse_server_hello(&bytes).is_err());
    }

    #[test]
    fn sync_frames_round_trip() {
        let t = vec![TemplateSyncEntry {
            template_id: 7,
            service: "api".into(),
            severity: 9,
            text: "user <#> paid <#>".into(),
        }];
        assert_eq!(parse_template_sync(&encode_template_sync(&t)).unwrap(), t);

        let k = vec![IdText {
            id: 65_536,
            text: "custom.key".into(),
        }];
        assert_eq!(parse_id_text(&encode_id_text(&k)).unwrap(), k);
    }

    #[test]
    fn a_negative_severity_survives() {
        let t = vec![TemplateSyncEntry {
            template_id: 1,
            service: "s".into(),
            severity: -5,
            text: "x".into(),
        }];
        assert_eq!(
            parse_template_sync(&encode_template_sync(&t)).unwrap()[0].severity,
            -5
        );
    }

    #[test]
    fn block_ack_and_reject_round_trip() {
        assert_eq!(parse_block_ack(&encode_block_ack(99)).unwrap(), 99);
        let (seq, reason, detail) =
            parse_block_reject(&encode_block_reject(3, RejectReason::TooLarge, "18 MiB")).unwrap();
        assert_eq!(
            (seq, reason, detail.as_str()),
            (3, RejectReason::TooLarge, "18 MiB")
        );
    }

    #[test]
    fn an_unknown_reject_reason_is_an_error() {
        let mut bytes = encode_block_reject(1, RejectReason::Busy, "");
        bytes[8] = 200;
        assert!(parse_block_reject(&bytes).is_err());
    }

    /// Retrying a permanent rejection is a poison-message loop: the block fails
    /// identically forever and every later block queues behind it.
    #[test]
    fn only_busy_and_out_of_space_may_be_retried() {
        for r in (0u8..=11).filter_map(RejectReason::from_u8) {
            let retryable = matches!(r, RejectReason::Busy | RejectReason::OutOfSpace);
            assert_eq!(!r.is_permanent(), retryable, "{}", r.as_str());
        }
    }

    /// A duplicate is permanent but means the receiver already has the block,
    /// so it advances the sender instead of counting as a loss.
    #[test]
    fn a_duplicate_is_permanent_but_not_a_failure() {
        assert!(RejectReason::Duplicate.is_permanent());
        assert!(!RejectReason::Duplicate.is_failure());
        assert!(RejectReason::Malformed.is_failure());
    }
}
