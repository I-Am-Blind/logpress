//! What the writer remembers about one connected peer.

use super::*;

pub(super) struct Site {
    /// Template in codec form, or `None` when it could not be converted and
    /// records must fall back to rendering plus mining.
    pub(super) codec_text: Option<String>,
    pub(super) sdk_template: String,
    pub(super) n_params: usize,
    /// Bytes of literal text in the template, so the length of the line a
    /// record renders to is this plus its arguments. `push_templated` is told
    /// that length because it stores a body it is never given: over this socket
    /// there is no rendered message, and the template and its arguments are the
    /// whole record.
    pub(super) literal_len: usize,
    /// A call site can log at more than one severity, and severity is part of a
    /// template's scope, so ids are interned per severity on first use.
    pub(super) by_severity: HashMap<u8, u32>,
}

#[derive(Default)]
pub(super) struct Conn {
    /// Where this connection came from, carried so that a refusal names a
    /// thing an operator can act on, not a counter that means nothing
    /// outside this process and is reused after a restart.
    ///
    /// Not an `Option`: a connection rebuilt from the write-ahead log has no
    /// peer, and [`logpress_wire::transport::Source`] names that case itself so
    /// that no call site here has to.
    pub(super) source: logpress_wire::transport::Source,
    pub(super) service: String,
    pub(super) sites: HashMap<u32, Site>,
    pub(super) keys: HashMap<u32, String>,
    pub(super) out: Option<mpsc::UnboundedSender<Vec<u8>>>,
    pub(super) high_seq: u64,
    pub(super) acked_seq: u64,
    /// Set once a peer declares itself a forwarder and has proved it. Its
    /// id tables live here because they are scoped to the connection: the same
    /// number means something different on the next one, so they must not
    /// outlive it.
    ///
    /// This being `None` is what refuses a block: `Writer::peer_mut` errors,
    /// `handle_peer_frame` fails, and the connection is dropped. There is no
    /// second "is it authenticated" flag to forget to check.
    pub(super) peer: Option<Box<PeerTables>>,
    /// A challenge sent and not yet answered.
    ///
    /// Holds the HELLO as well as the nonce because the id tables cannot be
    /// built until the proof arrives, and by then the frame that described them
    /// is gone.
    pub(super) challenge: Option<Box<Challenge>>,
}

/// One outstanding nonce, and the introduction it was sent in answer to.
pub(super) struct Challenge {
    pub(super) sender_id: String,
    pub(super) nonce: [u8; logpress_auth::NONCE_BYTES],
    pub(super) hello: proto::Hello,
}

/// A forwarding peer's id tables, as received on this connection.
///
/// Every map is *their* numbering. Nothing here may be confused with ours: a
/// template id, dictionary id or attribute key id from a peer resolves against
/// these and nothing else, because the same number in our own tables names a
/// different string and would be accepted without complaint.
#[derive(Default)]
pub(super) struct PeerTables {
    pub(super) forwarder_id: [u8; 16],
    pub(super) templates: HashMap<u32, (String, i32, String)>,
    pub(super) keys: HashMap<u32, String>,
    pub(super) gdict: BTreeMap<u32, String>,
    /// Stack frames seen on this connection, so a later block may cite a hash
    /// without resending the text.
    pub(super) stacks: BTreeMap<u64, String>,
    /// Highest sequence durably accepted, for duplicate suppression.
    pub(super) resume_after: u64,
    /// A block sequence resealed and waiting for the fsync that makes its
    /// acknowledgement true. Released by [`Writer::send_acks`].
    pub(super) pending_ack: Option<u64>,
}

impl logpress_wire::proto::TemplateLookup for PeerTables {
    fn text(&self, id: u32) -> Option<&str> {
        self.templates.get(&id).map(|(_, _, t)| t.as_str())
    }
}
