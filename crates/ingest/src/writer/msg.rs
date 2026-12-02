//! The writer's inbox: everything another task may ask the one thread that
//! owns the database to do, and what it hears back.

use super::*;

/// WAL record kind for an OTLP export body.
///
/// Must not collide with a `proto::T_*` frame-type constant: `Writer::recover`
/// dispatches on this byte with a silent `_ => {}`, so a collision would
/// replay an OTLP body as the wrong frame. 0x20 sits between the
/// client-to-agent frames (0x01..=0x10) and the agent-to-client ones (0x81..);
/// `wal_kind_does_not_collide_with_a_frame_type` holds it there.
pub const WAL_OTLP: u8 = 0x20;

/// What an OTLP export was worth, once it was durable.
///
/// Sent back only after `wal.sync()` returns, so the HTTP response can mean
/// "fsynced" instead of "queued".
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OtlpAck {
    pub accepted: u64,
    pub rejected: u64,
    /// Populated when records were refused, for OTLP's `partial_success`.
    pub error: Option<String>,
}

pub enum Msg {
    Connected {
        id: u64,
        /// Where the connection came from, for every refusal that names it.
        /// See [`logpress_wire::transport::Source`].
        source: logpress_wire::transport::Source,
        out: mpsc::UnboundedSender<Vec<u8>>,
    },
    // `permit` is the queue reservation this frame holds, carried instead of
    // released at send time so the budget reflects memory actually in use.
    Hello {
        id: u64,
        raw: Vec<u8>,
        hello: proto::Hello,
        permit: OwnedSemaphorePermit,
    },
    Template {
        id: u64,
        raw: Vec<u8>,
        reg: proto::TemplateReg,
        permit: OwnedSemaphorePermit,
    },
    Key {
        id: u64,
        raw: Vec<u8>,
        reg: proto::KeyReg,
        permit: OwnedSemaphorePermit,
    },
    /// A forwarder's answer to the nonce we sent it.
    ///
    /// No `raw`: a replayed connection has no peer and no nonce to answer,
    /// since replay re-applies already-admitted frames instead of
    /// re-deciding whether to accept them. See `Writer::recover`.
    Auth {
        id: u64,
        proof: Vec<u8>,
        permit: OwnedSemaphorePermit,
    },
    Batch {
        id: u64,
        raw: Vec<u8>,
        batch: LogBatch,
        permit: OwnedSemaphorePermit,
    },
    /// A sealed block from another instance, with the id tables it cites.
    Block {
        id: u64,
        raw: Vec<u8>,
        ftype: u8,
        permit: OwnedSemaphorePermit,
    },
    /// An OTLP export. `raw` is the request body for the write-ahead log;
    /// `export` is the decode, done on the receiving task so the writer
    /// thread never pays for a protobuf parse. Same split as `Msg::Batch`.
    ///
    /// `done` resolves after the next fsync, not on acceptance. See
    /// [`OtlpAck`].
    Otlp {
        raw: Vec<u8>,
        export: logpress_otlp::Export,
        done: oneshot::Sender<OtlpAck>,
        permit: OwnedSemaphorePermit,
    },
    Disconnected {
        id: u64,
    },
    /// Rebuild one already-forwarded block from the store, for the forwarder.
    ///
    /// The send queue drops the oldest block under byte pressure, leaving a
    /// gap in the resume mark; `forward_blocks` maps a sequence number back
    /// to its block, and this reads that map. Arrives on its own channel
    /// since the forwarder starts before the writer's main inbox exists.
    ///
    /// `None` in the reply means the sequence was compacted or expired; not
    /// an error, and must not stop the rest of a backfill.
    Backfill {
        seq: u64,
        reply: oneshot::Sender<Option<Box<logpress_wire::outbound::Outbound>>>,
    },
    Tick,
    Shutdown,
}

// Every payload here is somebody's log records; a derived `Debug` would
// print all of it. This prints which frame arrived on which connection.
impl std::fmt::Debug for Msg {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Msg::Connected { id, source, .. } => {
                write!(f, "Msg::Connected(conn {id} from {source})")
            }
            Msg::Hello { id, .. } => write!(f, "Msg::Hello(conn {id})"),
            Msg::Template { id, .. } => write!(f, "Msg::Template(conn {id})"),
            Msg::Key { id, .. } => write!(f, "Msg::Key(conn {id})"),
            Msg::Auth { id, .. } => write!(f, "Msg::Auth(conn {id})"),
            Msg::Batch { id, .. } => write!(f, "Msg::Batch(conn {id})"),
            Msg::Block { id, ftype, .. } => write!(f, "Msg::Block(conn {id}, frame {ftype})"),
            Msg::Otlp { export, .. } => write!(f, "Msg::Otlp({} groups)", export.groups.len()),
            Msg::Disconnected { id } => write!(f, "Msg::Disconnected(conn {id})"),
            Msg::Backfill { seq, .. } => write!(f, "Msg::Backfill(seq {seq})"),
            Msg::Tick => f.write_str("Msg::Tick"),
            Msg::Shutdown => f.write_str("Msg::Shutdown"),
        }
    }
}
