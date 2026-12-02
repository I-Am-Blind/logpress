//! `[server]` and `[forward]`: the addresses this agent answers on, and the
//! one it talks to.
//!
//! Almost everything here is off by default: an unused listener is a port an
//! upgrade discovers later, and an unauthenticated forwarding hop is a
//! connection a collector turns away.
//!
//! Field order inside each struct is observable: `tests/config_example.rs`
//! reads a section's keys from serde's "expected one of" list, so fields are
//! not reordered for tidiness.

use serde::Deserialize;
use std::path::PathBuf;

use super::{DEFAULT_DATA_DIR, DEFAULT_SOCKET};

/// `[server]`: where the agent listens and where it keeps its data.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Server {
    /// Unix socket the agent accepts connections on. Env: `LOGPRESS_SOCKET`.
    pub socket: PathBuf,
    /// Directory holding `meta.db` and the per-day block files.
    /// Env: `LOGPRESS_DATA`.
    pub data_dir: PathBuf,
    /// Endpoint for OTLP/HTTP log ingest, or `None` to not listen at all.
    /// Env: `LOGPRESS_OTLP_LISTEN`.
    ///
    /// Off by default: it is an unauthenticated network listener.
    /// `tcp:0.0.0.0:4318` is the OTLP default port; `Endpoint::parse` also
    /// accepts `unix:` and `memory:`.
    pub otlp_listen: Option<String>,
    /// Endpoint for OTLP/**gRPC** log ingest, or `None` to not listen.
    /// Env: `LOGPRESS_OTLP_GRPC_LISTEN`.
    ///
    /// `tcp:0.0.0.0:4317` is the OTLP default port. Separate from
    /// `otlp_listen` because gRPC is HTTP/2 and the other HTTP/1.1, and the
    /// OTLP convention is already two ports.
    pub otlp_grpc_listen: Option<String>,
    /// Endpoint serving `/healthz`, `/readyz` and `/metrics` for *this* agent,
    /// or `None` to not listen. Env: `LOGPRESS_PROBE_LISTEN`.
    ///
    /// `tcp:127.0.0.1:9110` is the shape it wants: loopback or a supervisor's
    /// own network, not the address an exporter fleet points at.
    ///
    /// Off by default, like the two endpoints above. Must be settable from
    /// the config file and not only a flag or environment variable, since
    /// some deployments pass only `--config`.
    pub probe_listen: Option<String>,
}

impl Default for Server {
    fn default() -> Self {
        Server {
            socket: PathBuf::from(DEFAULT_SOCKET),
            data_dir: PathBuf::from(DEFAULT_DATA_DIR),
            otlp_listen: None,
            otlp_grpc_listen: None,
            probe_listen: None,
        }
    }
}

/// Characters in a `sender_id`. Public, travels in `HELLO`, and identifies
/// which secret to check; it proves nothing by itself.
///
/// Not called a key id: that name already means attribute key id elsewhere
/// in the wire protocol.
pub const SENDER_ID_CHARS: usize = 16;

/// Whether a peer-supplied string could be a `sender_id` at all.
///
/// Not injection defense (queries are parameterized); this bounds what an
/// unauthenticated peer can make this process store and print.
pub fn is_sender_id(s: &str) -> bool {
    s.len() == SENDER_ID_CHARS
        && s.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// `[forward]`: send sealed blocks to another logpress instance.
///
/// Off unless `upstream` is set. The send queue is bounded and drops the
/// oldest block instead of blocking local ingest; nothing is lost, since the
/// block stays in the local store and the receiver reports how far it got.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Forward {
    /// `tcp:host:port` or `unix:/path`. Unset disables forwarding entirely.
    pub upstream: Option<String>,
    /// Which credential this agent forwards under, from `logpress auth add`
    /// on the receiving collector.
    ///
    /// Public: it travels in `HELLO` in the clear and names which secret the
    /// receiver checks the proof against. It proves nothing by itself, so it
    /// may live in a config file where a secret may not.
    pub sender_id: Option<String>,
    /// File holding the 64 hex characters `logpress auth add` printed.
    ///
    /// A file, not an inline value: a secret in `logpress.toml` lands in a
    /// commit, and one on a command line lands in `ps`. `chmod 600` it; the
    /// agent does not set its permissions.
    pub secret_file: Option<PathBuf>,
    /// Blocks sent but not yet acknowledged. The receiver advertises its own
    /// limit and the smaller of the two applies.
    pub max_inflight_blocks: usize,
    /// Bytes of sealed blocks queued for sending before the oldest are dropped.
    pub max_queued_bytes: usize,
    pub reconnect_initial_ms: u64,
    pub reconnect_max_ms: u64,
    /// How long to wait for the upstream's capability frame before giving up
    /// on the connection.
    ///
    /// Guards against a receiver too old to answer at all: without a
    /// deadline the forwarder would wait forever. Generous enough that a
    /// slow link is not mistaken for an old build.
    pub handshake_timeout_ms: u64,
}

impl Default for Forward {
    fn default() -> Self {
        Forward {
            upstream: None,
            sender_id: None,
            secret_file: None,
            // ~5.6 MB and up to a million events in flight: a round trip's
            // worth, without unbounded buildup from a stalled receiver.
            max_inflight_blocks: 4,
            max_queued_bytes: 64 << 20,
            reconnect_initial_ms: 100,
            reconnect_max_ms: 30_000,
            handshake_timeout_ms: 10_000,
        }
    }
}
