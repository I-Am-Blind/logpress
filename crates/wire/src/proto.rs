//! SDK wire protocol: framing and payload decoding.
//!
//! Normative definition is `docs/WIRE.md`. This is the receiving side; the
//! client encodes the same frames independently. Two rules shape everything
//! here:
//!
//! * A stream transport may split or coalesce frames arbitrarily, so decoding
//!   is incremental and must survive being fed one byte at a time.
//! * A malformed frame is a fault of one connection, never of the receiver,
//!   so every parse path returns an error instead of panicking or allocating
//!   on a length the peer chose.

use logpress_codec::event::AttrValue;
use logpress_codec::varint::Reader;
use std::fmt;

/// Highest protocol version this build speaks.
///
/// A receiver accepts 3 as well: version 3 is the SDK's protocol, and every
/// deployed client speaks it.
///
/// Version 5 authenticates the forwarding path with a version bump instead
/// of an optional field, because `docs/WIRE.md` lets a receiver ignore both
/// trailing bytes it does not recognise and a frame of an unknown type. A
/// credential appended to `HELLO`, or sent as a new frame, would be silently
/// dropped by a version-4 receiver, which would then go on accepting blocks
/// with nothing checked. Refusing `protocol_version` 5 outright is the only
/// mechanism that holds: the sender sees a hard failure before sending
/// anything, so the guarantee is the sender refusing, not the receiver
/// checking.
pub const PROTOCOL_VERSION: u64 = 5;

/// Lowest version a peer may declare.
const MIN_PROTOCOL_VERSION: u64 = 3;

/// Lowest version that may declare the forwarder role.
///
/// Below this a forwarder cannot authenticate: accepting an unauthenticated
/// version-4 forwarder would make version 5 optional, since declaring 4
/// skips the check. `docs/WIRE.md` already forbids the same trap for a
/// version-4 forwarder declaring 3.
pub const MIN_FORWARDER_VERSION: u64 = 5;
/// Refuse to buffer more than this for a single frame, whatever the peer claims.
pub const MAX_FRAME_LEN: usize = 16 * 1024 * 1024;

pub const T_HELLO: u8 = 0x01;
pub const T_TEMPLATE_REG: u8 = 0x02;
pub const T_KEY_REG: u8 = 0x03;
pub const T_LOG_BATCH: u8 = 0x04;
/// The sender's answer to the nonce in the pre-auth `SERVER_HELLO`.
pub const T_AUTH: u8 = 0x09;
pub const T_PING: u8 = 0x10;

pub const T_BLOCK: u8 = 0x05;
pub const T_TEMPLATE_SYNC: u8 = 0x06;
pub const T_KEY_SYNC: u8 = 0x07;
pub const T_GDICT_SYNC: u8 = 0x08;

pub const T_ACK: u8 = 0x81;
pub const T_SERVER_HELLO: u8 = 0x83;
pub const T_BLOCK_ACK: u8 = 0x84;
pub const T_BLOCK_REJECT: u8 = 0x85;
/// Spec surface: WIRE.md lists 0x90, so the constant exists even though this
/// build never emits one.
#[allow(dead_code)]
pub const T_PONG: u8 = 0x90;

/// Roles a peer declares in HELLO. A peer may be both.
///
/// Spec surface: WIRE.md fixes both bits, so `ROLE_SDK` is named here even
/// though only `ROLE_FORWARDER` is tested for.
#[allow(dead_code)]
const ROLE_SDK: u64 = 1 << 0;
pub const ROLE_FORWARDER: u64 = 1 << 1;

/// Receive modes for forwarded blocks.
pub const MODE_RESEAL: u64 = 1 << 0;
/// Spec surface: WIRE.md reserves bit1 for `remap`. Naming
/// it keeps the reserved bit from being handed to something else.
#[allow(dead_code)]
const MODE_REMAP: u64 = 1 << 1;

pub const DIR_TO_AGENT: u8 = 0;
pub const DIR_TO_CLIENT: u8 = 1;

#[derive(Debug)]
pub enum ProtoError {
    /// The peer declared a frame larger than we will ever buffer.
    FrameTooLarge(usize),
    UnsupportedVersion(u64),
    BadTag(u8),
    /// Payload ended early or held a value that cannot be represented.
    Malformed(String),
}

impl fmt::Display for ProtoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProtoError::FrameTooLarge(n) => write!(f, "frame of {n} bytes exceeds the limit"),
            ProtoError::UnsupportedVersion(v) => write!(f, "unsupported protocol version {v}"),
            ProtoError::BadTag(t) => write!(f, "unknown value tag {t}"),
            ProtoError::Malformed(m) => write!(f, "malformed frame: {m}"),
        }
    }
}

impl std::error::Error for ProtoError {}

impl From<logpress_codec::CodecError> for ProtoError {
    fn from(e: logpress_codec::CodecError) -> Self {
        ProtoError::Malformed(e.to_string())
    }
}

pub type Result<T> = std::result::Result<T, ProtoError>;

/// Resolve a template id to its text.
///
/// Exists so a peer's table can be passed where the codec wants a
/// `TemplateSource` without this crate depending on the miner's shape.
// Implemented by a caller's own table type; nothing here takes it as a
// bound, so the compiler counts the trait itself as unused.
#[allow(dead_code)]
pub trait TemplateLookup {
    fn text(&self, id: u32) -> Option<&str>;
}

/// Incremental frame reassembler. Feed it whatever the socket gave you.
/// `Debug` reports how much is buffered, not what is in it: the buffer holds
/// up to `MAX_FRAME_LEN` of unvalidated peer input.
#[derive(Default)]
pub struct FrameDecoder {
    buf: Vec<u8>,
    /// Bytes at the front of `buf` already consumed, compacted lazily.
    start: usize,
}

/// `Debug` reports the payload's length, not its bytes, for the same reason
/// [`FrameDecoder`]'s does.
pub struct Frame {
    pub flags: u8,
    pub ftype: u8,
    pub payload: Vec<u8>,
}

impl std::fmt::Debug for FrameDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FrameDecoder")
            .field("buffered", &(self.buf.len() - self.start))
            .finish()
    }
}

impl std::fmt::Debug for Frame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Frame")
            .field("flags", &self.flags)
            .field("ftype", &self.ftype)
            .field("payload_len", &self.payload.len())
            .finish()
    }
}

impl FrameDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// Pop the next complete frame, if one has arrived.
    pub fn next_frame(&mut self) -> Result<Option<Frame>> {
        let avail = self.buf.len() - self.start;
        let Some(len_bytes) = self.buf[self.start..].first_chunk::<4>() else {
            return Ok(None);
        };
        let len = u32::from_le_bytes(*len_bytes) as usize;
        if len < 2 {
            return Err(ProtoError::Malformed(format!(
                "frame length {len} below header"
            )));
        }
        if len > MAX_FRAME_LEN {
            return Err(ProtoError::FrameTooLarge(len));
        }
        if avail < 4 + len {
            return Ok(None);
        }
        let base = self.start + 4;
        let flags = self.buf[base];
        let ftype = self.buf[base + 1];
        let payload = self.buf[base + 2..base + len].to_vec();
        self.start += 4 + len;

        // Compact once the consumed prefix is worth reclaiming, not on
        // every frame: a busy connection would otherwise memmove constantly.
        if self.start > 64 * 1024 {
            self.buf.drain(..self.start);
            self.start = 0;
        }
        Ok(Some(Frame {
            flags,
            ftype,
            payload,
        }))
    }
}

#[derive(Debug, Clone)]
pub struct Hello {
    pub version: u64,
    pub service: String,
    pub instance_id: String,
    pub pid: u64,
    pub start_unix_nanos: u64,
    /// Present only from version 4. A version-3 peer is treated as SDK-only.
    pub caps: Option<Capabilities>,
}

/// What a version-4 peer declares it can do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capabilities {
    pub roles: u64,
    /// Identifies the sender's *data directory*, not its process: block
    /// sequence numbers are scoped to it, so a restarted forwarder that
    /// introduced itself as someone new would defeat duplicate suppression.
    ///
    /// A claim, not an identity. `sender_id` below is the identity, and only
    /// after `AUTH`.
    pub forwarder_id: Option<[u8; 16]>,
    pub block_format_version: u64,
    pub attr_table_version: u64,
    pub modes: u64,
    /// Which credential the sender intends to prove, from version 5.
    ///
    /// Public by design and proves nothing on its own: it selects the row in
    /// `forward_senders` whose stored hash the `AUTH` frame is checked
    /// against. Not `key_id`: that name already means attribute key id
    /// throughout `docs/WIRE.md` and `crates/codec/src/keys.rs`.
    pub sender_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct TemplateReg {
    pub site_id: u32,
    pub template: String,
    pub param_names: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct KeyReg {
    pub key_id: u32,
    pub name: String,
}

#[derive(Debug, Clone)]
pub struct Record {
    pub ts_unix_nanos: u64,
    pub severity: u8,
    pub site_id: u32,
    pub args: Vec<AttrValue>,
    pub attrs: Vec<(u32, AttrValue)>,
    /// Trace and span ids as first-class record fields, not attributes: a
    /// fixed place removes any question of where they sit in an attribute
    /// list, and lets storage give them their own run-length encoded columns.
    pub trace_id: Option<[u8; 16]>,
    pub span_id: Option<[u8; 8]>,
}

#[derive(Debug, Clone)]
pub struct LogBatch {
    pub batch_seq: u64,
    pub records: Vec<Record>,
}

/// Read exactly `N` bytes into an array.
pub(crate) fn read_array<const N: usize>(r: &mut Reader<'_>) -> Result<[u8; N]> {
    r.take(N)?
        .try_into()
        .map_err(|_| ProtoError::Malformed(format!("expected {N} bytes")))
}

fn read_u64(r: &mut Reader<'_>) -> Result<u64> {
    Ok(u64::from_le_bytes(read_array(r)?))
}

/// Tagged value, per WIRE.md. Decodes straight into the codec's attribute
/// type, so callers never convert between two representations.
fn read_value(r: &mut Reader<'_>) -> Result<AttrValue> {
    let tag = r.u8()?;
    Ok(match tag {
        0 => AttrValue::Str(String::new()),
        1 => AttrValue::Int(r.svarint()?),
        2 => AttrValue::Double(f64::from_le_bytes(read_array(r)?)),
        3 => AttrValue::Bool(r.u8()? != 0),
        4 => AttrValue::Str(r.str()?.to_string()),
        5 => AttrValue::Bytes(r.bytes()?.to_vec()),
        other => return Err(ProtoError::BadTag(other)),
    })
}

/// Parse HELLO, accepting both protocol versions.
///
/// The version-4 tail is read only when the peer declares 4, and trailing
/// bytes beyond what this build understands are ignored so a future peer
/// degrades to "that capability is missing" instead of a parse error.
pub fn parse_hello(payload: &[u8]) -> Result<Hello> {
    let mut r = Reader::new(payload);
    let version = r.uvarint()?;
    if !(MIN_PROTOCOL_VERSION..=PROTOCOL_VERSION).contains(&version) {
        return Err(ProtoError::UnsupportedVersion(version));
    }
    let service = r.str()?.to_string();
    let instance_id = r.str()?.to_string();
    let pid = r.uvarint()?;
    let start_unix_nanos = read_u64(&mut r)?;

    let caps = if version >= 4 {
        let roles = r.uvarint()?;
        let forwarder_id = if roles & ROLE_FORWARDER != 0 {
            Some(read_array(&mut r)?)
        } else {
            None
        };
        let (block_format_version, attr_table_version, modes) = if forwarder_id.is_some() {
            (r.uvarint()?, r.uvarint()?, r.uvarint()?)
        } else {
            (0, 0, 0)
        };
        // Version 5 appends the credential name to the forwarder tail, and
        // only there: an SDK client has no credential and sends no tail to
        // append to. An empty string reads as absent, not as a sender whose
        // id happens to be "", which nothing can ever mint.
        let sender_id = if version >= MIN_FORWARDER_VERSION && forwarder_id.is_some() {
            Some(r.str()?.to_string()).filter(|s| !s.is_empty())
        } else {
            None
        };
        Some(Capabilities {
            roles,
            forwarder_id,
            block_format_version,
            attr_table_version,
            modes,
            sender_id,
        })
    } else {
        None
    };

    Ok(Hello {
        version,
        service,
        instance_id,
        pid,
        start_unix_nanos,
        caps,
    })
}

pub fn parse_template_reg(payload: &[u8]) -> Result<TemplateReg> {
    let mut r = Reader::new(payload);
    let site_id = r.uvarint()? as u32;
    let template = r.str()?.to_string();
    let n = r.usize_varint()?;
    // Bound the count by what is actually left, so a bogus length cannot make
    // us reserve gigabytes before failing.
    if n > r.remaining() {
        return Err(ProtoError::Malformed(format!(
            "{n} params exceed remaining bytes"
        )));
    }
    let mut param_names = Vec::with_capacity(n);
    for _ in 0..n {
        param_names.push(r.str()?.to_string());
    }
    Ok(TemplateReg {
        site_id,
        template,
        param_names,
    })
}

pub fn parse_key_reg(payload: &[u8]) -> Result<KeyReg> {
    let mut r = Reader::new(payload);
    Ok(KeyReg {
        key_id: r.uvarint()? as u32,
        name: r.str()?.to_string(),
    })
}

pub fn parse_log_batch(payload: &[u8]) -> Result<LogBatch> {
    let mut r = Reader::new(payload);
    let batch_seq = read_u64(&mut r)?;
    let base = read_u64(&mut r)?;
    let n = r.usize_varint()?;
    if n > r.remaining() {
        return Err(ProtoError::Malformed(format!(
            "{n} records exceed remaining bytes"
        )));
    }
    let mut records = Vec::with_capacity(n);
    let mut ts = base;
    for _ in 0..n {
        let delta = r.svarint()?;
        ts = ts.wrapping_add(delta as u64);
        let severity = r.u8()?;
        let site_id = r.uvarint()? as u32;
        // bit0: trace id follows, bit1: span id follows.
        let id_flags = r.u8()?;
        if id_flags & 0xfc != 0 {
            return Err(ProtoError::Malformed(format!(
                "reserved id flag bits set: {id_flags:#04x}"
            )));
        }
        let trace_id = if id_flags & 1 != 0 {
            Some(read_array(&mut r)?)
        } else {
            None
        };
        let span_id = if id_flags & 2 != 0 {
            Some(read_array(&mut r)?)
        } else {
            None
        };

        let n_args = r.usize_varint()?;
        if n_args > r.remaining() {
            return Err(ProtoError::Malformed(
                "arg count exceeds remaining bytes".into(),
            ));
        }
        let mut args = Vec::with_capacity(n_args);
        for _ in 0..n_args {
            args.push(read_value(&mut r)?);
        }

        let n_attrs = r.usize_varint()?;
        if n_attrs > r.remaining() {
            return Err(ProtoError::Malformed(
                "attr count exceeds remaining bytes".into(),
            ));
        }
        let mut attrs = Vec::with_capacity(n_attrs);
        for _ in 0..n_attrs {
            let k = r.uvarint()? as u32;
            attrs.push((k, read_value(&mut r)?));
        }
        records.push(Record {
            ts_unix_nanos: ts,
            severity,
            site_id,
            args,
            attrs,
            trace_id,
            span_id,
        });
    }
    Ok(LogBatch { batch_seq, records })
}

/// Build a frame. `dir` is [`DIR_TO_AGENT`] or [`DIR_TO_CLIENT`].
///
/// A forwarder is a client of the instance it sends to, so the direction cannot
/// be baked in: the same process encodes in both directions depending on which
/// end of a connection it is.
pub fn encode_frame(dir: u8, ftype: u8, payload: &[u8]) -> Vec<u8> {
    let len = (payload.len() + 2) as u32;
    let mut out = Vec::with_capacity(payload.len() + 6);
    out.extend_from_slice(&len.to_le_bytes());
    out.push(dir);
    out.push(ftype);
    out.extend_from_slice(payload);
    out
}

/// Build a HELLO payload. Used by a forwarder, which is a client of whatever it
/// sends to.
#[allow(
    clippy::expect_used,
    reason = "every caller that sets version 4 or above also sets `caps`"
)]
pub fn encode_hello(h: &Hello) -> Vec<u8> {
    use logpress_codec::varint::{write_bytes, write_uvarint};
    let mut o = Vec::with_capacity(96);
    write_uvarint(&mut o, h.version);
    write_bytes(&mut o, h.service.as_bytes());
    write_bytes(&mut o, h.instance_id.as_bytes());
    write_uvarint(&mut o, h.pid);
    o.extend_from_slice(&h.start_unix_nanos.to_le_bytes());
    if h.version >= 4 {
        let c = h
            .caps
            .as_ref()
            .expect("a version-4 HELLO must declare capabilities");
        write_uvarint(&mut o, c.roles);
        if let Some(id) = &c.forwarder_id {
            o.extend_from_slice(id);
            write_uvarint(&mut o, c.block_format_version);
            write_uvarint(&mut o, c.attr_table_version);
            write_uvarint(&mut o, c.modes);
            if h.version >= MIN_FORWARDER_VERSION {
                write_bytes(&mut o, c.sender_id.as_deref().unwrap_or("").as_bytes());
            }
        }
    }
    o
}

/// Build an `AUTH` payload: the sender's answer to the receiver's nonce.
///
/// Length-prefixed, not "the rest of the frame", so the proof can change
/// width, or gain a companion field, without another version.
pub fn encode_auth(proof: &[u8]) -> Vec<u8> {
    let mut o = Vec::with_capacity(proof.len() + 2);
    logpress_codec::varint::write_bytes(&mut o, proof);
    o
}

/// Read an `AUTH` payload.
///
/// The caller bounds the length, not this function: what the frame carries
/// is opaque bytes, and what a valid proof looks like belongs with whatever
/// checks it, not with this crate.
pub fn parse_auth(payload: &[u8]) -> Result<Vec<u8>> {
    Ok(Reader::new(payload).bytes()?.to_vec())
}

pub fn encode_ack(batch_seq: u64) -> Vec<u8> {
    encode_frame(DIR_TO_CLIENT, T_ACK, &batch_seq.to_le_bytes())
}

#[cfg(test)]
mod hello_tests {
    use super::*;

    /// Whether a `Hello` declares the forwarder role. Kept here, not on
    /// `Hello`, since these tests are its only caller.
    fn is_forwarder(h: &Hello) -> bool {
        h.caps
            .as_ref()
            .is_some_and(|c| c.roles & ROLE_FORWARDER != 0)
    }

    fn forwarder_hello() -> Hello {
        Hello {
            version: 5,
            service: "agent".into(),
            instance_id: "i-1".into(),
            pid: 42,
            start_unix_nanos: 1_700_000_000_000_000_000,
            caps: Some(Capabilities {
                roles: ROLE_SDK | ROLE_FORWARDER,
                forwarder_id: Some([3u8; 16]),
                block_format_version: 4,
                attr_table_version: 0x6754_2cf0,
                modes: MODE_RESEAL,
                sender_id: Some("0123456789abcdef".into()),
            }),
        }
    }

    #[test]
    fn a_version_5_hello_round_trips() {
        let h = forwarder_hello();
        let got = parse_hello(&encode_hello(&h)).unwrap();
        assert_eq!(got.version, 5);
        assert_eq!(got.caps, h.caps);
        assert!(is_forwarder(&got));
    }

    /// A version-4 forwarder is still parsed: it is refused later, by the
    /// receiver, with a `SERVER_HELLO` that says why. Parsing it as an error
    /// here would close the connection instead, the one outcome
    /// `docs/WIRE.md` calls undiagnosable.
    #[test]
    fn a_version_4_hello_still_round_trips_and_carries_no_sender_id() {
        let h = Hello {
            version: 4,
            caps: Some(Capabilities {
                sender_id: None,
                ..forwarder_hello().caps.unwrap()
            }),
            ..forwarder_hello()
        };
        let got = parse_hello(&encode_hello(&h)).unwrap();
        assert_eq!(got.version, 4);
        assert_eq!(got.caps, h.caps);
        assert!(is_forwarder(&got));
    }

    /// The version-5 tail sits after the version-4 one, so a version-4
    /// receiver reading a version-5 HELLO stops before the credential and
    /// sees exactly a version-4 peer: the same trailing-bytes rule that lets
    /// this work also means that receiver never learns it skipped anything.
    #[test]
    fn the_version_5_tail_is_appended_after_the_version_4_one() {
        let v5 = encode_hello(&forwarder_hello());
        let v4 = encode_hello(&Hello {
            version: 4,
            caps: Some(Capabilities {
                sender_id: None,
                ..forwarder_hello().caps.unwrap()
            }),
            ..forwarder_hello()
        });
        // Byte 0 is the version varint and differs; everything after it is the
        // version-4 encoding with the credential appended.
        assert_eq!(v5[1..v4.len()], v4[1..], "the shared prefix must not move");
        assert!(v5.len() > v4.len(), "the credential must be a suffix");
    }

    /// Every deployed SDK speaks version 3 and sends no capability tail, and
    /// none of them may be orphaned.
    #[test]
    fn a_version_3_hello_is_still_accepted() {
        let h = Hello {
            version: 3,
            service: "checkout".into(),
            instance_id: "i-9".into(),
            pid: 7,
            start_unix_nanos: 123,
            caps: None,
        };
        let got = parse_hello(&encode_hello(&h)).unwrap();
        assert_eq!(got.version, 3);
        assert!(
            got.caps.is_none(),
            "a version-3 peer declares no capabilities"
        );
        assert!(
            !is_forwarder(&got),
            "and must never be treated as a forwarder"
        );
    }

    /// A version-4 peer that is only an SDK sends `roles` and stops; reading a
    /// forwarder_id that is not there would consume the next frame's bytes.
    #[test]
    fn a_version_4_sdk_client_sends_no_forwarder_tail() {
        let h = Hello {
            version: 4,
            caps: Some(Capabilities {
                roles: ROLE_SDK,
                forwarder_id: None,
                block_format_version: 0,
                attr_table_version: 0,
                modes: 0,
                sender_id: None,
            }),
            ..forwarder_hello()
        };
        let got = parse_hello(&encode_hello(&h)).unwrap();
        assert!(!is_forwarder(&got));
        assert_eq!(got.caps.unwrap().forwarder_id, None);
    }

    #[test]
    fn versions_outside_the_supported_range_are_refused() {
        for v in [0u64, 1, 2, 6, 99] {
            let mut p = Vec::new();
            logpress_codec::varint::write_uvarint(&mut p, v);
            assert!(
                matches!(parse_hello(&p), Err(ProtoError::UnsupportedVersion(_))),
                "version {v} must be refused"
            );
        }
    }

    /// A later version may append fields this build does not know. Ignoring
    /// them degrades to "that capability is missing" instead of a parse error.
    #[test]
    fn trailing_bytes_from_a_future_peer_are_ignored() {
        let mut bytes = encode_hello(&forwarder_hello());
        bytes.extend_from_slice(&[0xff; 8]);
        assert!(parse_hello(&bytes).is_ok());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(ftype: u8, payload: &[u8]) -> Vec<u8> {
        let len = (payload.len() + 2) as u32;
        let mut v = Vec::new();
        v.extend_from_slice(&len.to_le_bytes());
        v.push(DIR_TO_AGENT);
        v.push(ftype);
        v.extend_from_slice(payload);
        v
    }

    #[test]
    fn decoder_survives_byte_at_a_time() {
        let bytes = frame(T_PING, b"hello");
        let mut d = FrameDecoder::new();
        for (i, b) in bytes.iter().enumerate() {
            d.feed(&[*b]);
            let got = d.next_frame().unwrap();
            if i + 1 < bytes.len() {
                assert!(got.is_none(), "frame emitted early at byte {i}");
            } else {
                let f = got.expect("frame at final byte");
                assert_eq!(f.ftype, T_PING);
                assert_eq!(f.payload, b"hello");
            }
        }
    }

    #[test]
    fn decoder_handles_coalesced_frames() {
        let mut bytes = frame(T_PING, b"a");
        bytes.extend(frame(T_PING, b"bb"));
        bytes.extend(frame(T_PING, b"ccc"));
        let mut d = FrameDecoder::new();
        d.feed(&bytes);
        let mut seen = Vec::new();
        while let Some(f) = d.next_frame().unwrap() {
            seen.push(f.payload);
        }
        assert_eq!(seen, vec![b"a".to_vec(), b"bb".to_vec(), b"ccc".to_vec()]);
    }

    #[test]
    fn oversized_frame_is_rejected_without_allocating() {
        let mut d = FrameDecoder::new();
        d.feed(&(u32::MAX).to_le_bytes());
        d.feed(&[0, 0]);
        assert!(matches!(d.next_frame(), Err(ProtoError::FrameTooLarge(_))));
    }

    #[test]
    fn undersized_frame_is_rejected() {
        let mut d = FrameDecoder::new();
        d.feed(&1u32.to_le_bytes());
        d.feed(&[0]);
        assert!(matches!(d.next_frame(), Err(ProtoError::Malformed(_))));
    }

    #[test]
    fn lying_counts_do_not_allocate() {
        // A huge declared param count with no bytes behind it must fail fast.
        let mut p = Vec::new();
        logpress_codec::varint::write_uvarint(&mut p, 0);
        logpress_codec::varint::write_bytes(&mut p, b"t");
        logpress_codec::varint::write_uvarint(&mut p, u32::MAX as u64);
        assert!(matches!(
            parse_template_reg(&p),
            Err(ProtoError::Malformed(_))
        ));
    }

    #[test]
    fn version_mismatch_is_rejected() {
        let mut p = Vec::new();
        logpress_codec::varint::write_uvarint(&mut p, 99);
        assert!(matches!(
            parse_hello(&p),
            Err(ProtoError::UnsupportedVersion(99))
        ));
    }

    #[test]
    fn log_batch_round_trip() {
        let mut p = Vec::new();
        p.extend_from_slice(&7u64.to_le_bytes());
        p.extend_from_slice(&1_700_000_000_000_000_000u64.to_le_bytes());
        logpress_codec::varint::write_uvarint(&mut p, 2);
        for i in 0..2u64 {
            logpress_codec::varint::write_svarint(&mut p, (i * 1000) as i64);
            p.push(9);
            logpress_codec::varint::write_uvarint(&mut p, 3);
            p.push(0); // no trace or span id
            logpress_codec::varint::write_uvarint(&mut p, 2);
            p.push(1);
            logpress_codec::varint::write_svarint(&mut p, 42);
            p.push(4);
            logpress_codec::varint::write_bytes(&mut p, b"hi");
            logpress_codec::varint::write_uvarint(&mut p, 1);
            logpress_codec::varint::write_uvarint(&mut p, 5);
            p.push(3);
            p.push(1);
        }
        let b = parse_log_batch(&p).unwrap();
        assert_eq!(b.batch_seq, 7);
        assert_eq!(b.records.len(), 2);
        assert_eq!(b.records[0].ts_unix_nanos, 1_700_000_000_000_000_000);
        assert_eq!(b.records[1].ts_unix_nanos, 1_700_000_000_000_001_000);
        assert_eq!(
            b.records[0].args,
            vec![AttrValue::Int(42), AttrValue::Str("hi".into())]
        );
        assert_eq!(b.records[0].attrs, vec![(5, AttrValue::Bool(true))]);
    }

    #[test]
    fn an_auth_frame_round_trips_and_a_truncated_one_errors() {
        let proof = [7u8; 32];
        assert_eq!(parse_auth(&encode_auth(&proof)).unwrap(), proof.to_vec());
        // A length prefix with nothing behind it must not hand back a short
        // proof that a comparison might then accept.
        let full = encode_auth(&proof);
        for cut in 1..full.len() {
            assert!(parse_auth(&full[..cut]).is_err(), "cut at {cut}");
        }
    }

    #[test]
    fn truncated_batch_errors_not_panics() {
        let mut p = Vec::new();
        p.extend_from_slice(&1u64.to_le_bytes());
        p.extend_from_slice(&1u64.to_le_bytes());
        logpress_codec::varint::write_uvarint(&mut p, 1);
        // record header then nothing
        assert!(parse_log_batch(&p).is_err());
    }
}
