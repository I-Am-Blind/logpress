//! The terms both OTLP receivers admit an export on.
//!
//! [`super::http`] and [`super::grpc`] are two transports over one handshake:
//! take queue budget, hand the writer the batch, wait for the fsync that
//! makes the response true. The two waits and the sentences that handshake
//! can fail with are written out here once.
//!
//! Only the wording is shared; the status itself is not, because the two
//! receivers map the same refusal differently:
//!
//! * HTTP distinguishes a plain 503 from a 503 carrying `Retry-After`, and
//!   decides per refusal whether the connection survives it. gRPC has neither
//!   notion and answers `unavailable` throughout.
//! * The oversize refusal is a 413 on one transport and `resource_exhausted`
//!   on the other.
//! * Ingest's statuses differ from the read path's in `logpress_query::api`
//!   for the reason `super::http::handle_request` gives at the queue-full
//!   arm: an exporter told 503 still holds its batch and resending is the
//!   safe half of the failure, where a failed read has nothing to resend and
//!   gets a 500.

use std::time::Duration;

/// How long a request waits for queue space before being told to retry.
///
/// Awaiting the semaphore forever is the right backpressure for the SDK's own
/// protocol, where the socket buffer filling is the signal. Both OTLP
/// transports have a better one: an exporter that is told to retry backs off
/// and keeps its batch, where a request held past its own timeout is retried
/// anyway and the work of holding it is wasted.
pub const QUEUE_WAIT: Duration = Duration::from_secs(5);

/// How long a request waits for the fsync that makes its success response true.
///
/// Should be one `fsync_interval_ms`. Generous by three orders of magnitude
/// because exceeding it means the writer is wedged, and the right answer
/// then is a retryable status, not a connection held open forever.
pub const DURABILITY_WAIT: Duration = Duration::from_secs(30);

/// A reason an OTLP export was not accepted, and the words both receivers
/// refuse it in.
///
/// One value, not two string literals per reason: the exporter-facing
/// sentence is the part an operator greps for and correlates across the two
/// listeners, so the two transports saying it differently is the failure
/// mode worth designing out. What each transport does with the refusal
/// stays at the transport; see the module comment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IngestRefusal {
    /// The queue is closed or the writer is gone, so nothing further will be
    /// accepted on this process.
    ShuttingDown,
    /// [`QUEUE_WAIT`] elapsed with no budget free.
    QueueFull,
    /// The writer dropped the responder before the batch was durable, which
    /// happens only on shutdown.
    WriterStopped,
    /// [`DURABILITY_WAIT`] elapsed with no fsync.
    DurabilityTimeout,
    /// A logs body over [`logpress_otlp::MAX_BODY`] as it arrived.
    BodyOversized,
    /// A traces export whose converted events came to over [`logpress_otlp::MAX_BODY`].
    SpansOversized,
    /// A metrics export whose converted events came to over
    /// [`logpress_otlp::MAX_BODY`].
    DataPointsOversized,
}

/// The oversize sentences name the ceiling in words, because they are read by
/// whoever configured the exporter's batch size and "16 MiB" is what they can
/// act on. This is what keeps them true if the ceiling ever moves: the sentence
/// is a `&'static str` and cannot interpolate, so the compiler holds the two in
/// step instead.
const _: () = assert!(logpress_otlp::MAX_BODY == 16 * 1024 * 1024);

impl IngestRefusal {
    /// The sentence sent to the exporter, identical on both transports.
    pub fn message(self) -> &'static str {
        match self {
            IngestRefusal::ShuttingDown => "shutting down",
            IngestRefusal::QueueFull => "ingest queue is full",
            IngestRefusal::WriterStopped => "writer stopped before the batch was durable",
            IngestRefusal::DurabilityTimeout => "timed out waiting for the batch to become durable",
            IngestRefusal::BodyOversized => "this request is over 16 MiB",
            IngestRefusal::SpansOversized => {
                "the spans in this request became over 16 MiB of events"
            }
            IngestRefusal::DataPointsOversized => {
                "the data points in this request became over 16 MiB of events"
            }
        }
    }
}

/// Which OTLP signal an export carries.
///
/// Here, not in [`super::http`], because both receivers ask it questions,
/// [`replay_bytes`] among them.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Signal {
    Logs,
    Traces,
    Metrics,
}

impl Signal {
    /// The refusal an export of this signal is too large with. Three
    /// sentences because the exporter's operator has to know which
    /// conversion overflowed: a metrics batch is refused for the events its
    /// data points became, not for the bytes it sent.
    pub fn oversized(self) -> IngestRefusal {
        match self {
            Signal::Logs => IngestRefusal::BodyOversized,
            Signal::Traces => IngestRefusal::SpansOversized,
            Signal::Metrics => IngestRefusal::DataPointsOversized,
        }
    }
}

/// The bytes the write-ahead log will replay for this export, or the refusal
/// if they came to more than [`logpress_otlp::MAX_BODY`].
///
/// The log holds the converted events, not the request as it arrived, so a
/// replay after a crash reproduces the records the response promised were
/// durable instead of re-running the converter against whatever the code
/// does by then. Every transport and every signal owes that promise, so the
/// derivation is one function.
///
/// The ceiling applies to logs as much as the other two: `Writer::recover`
/// reads a logged body back through [`logpress_otlp::decode`], which
/// enforces the same limit, so a batch logged over it comes back after a
/// crash as a warning and no records. Checking the arriving body is not
/// enough, since [`logpress_otlp::to_logs_request`] gives every scope its
/// own copy of the resource, so a small request with one fat resource and
/// many scopes can re-encode to a far larger body than any receive limit
/// measured.
///
/// The refusal is returned, not a status: it is a 413 on one transport and
/// `resource_exhausted` on the other, by design.
pub fn replay_bytes(
    export: &logpress_otlp::Export,
    signal: Signal,
) -> Result<Vec<u8>, IngestRefusal> {
    use prost::Message;
    let raw = logpress_otlp::to_logs_request(export).encode_to_vec();
    match raw.len() > logpress_otlp::MAX_BODY {
        true => Err(signal.oversized()),
        false => Ok(raw),
    }
}
