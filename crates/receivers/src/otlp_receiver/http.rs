//! OTLP/HTTP receiver.
//!
//! A sibling of [`crate::net::listener`], not a modification to it:
//! `serve_conn` there is one protocol end to end with no sniffing and no
//! peek buffer, so HTTP gets its own accept loop over the same
//! [`logpress_wire::transport`] endpoint machinery, testable over `memory:`
//! with no port.
//!
//! HTTP/1.1 itself (reading a request head, the two body framings, gzip, and
//! writing a response) is [`logpress_wire::http1`]. What is here is the OTLP
//! half: routing, decoding, and the durability promise below.
//!
//! A 200 from this server means fsynced, not queued: the writer already
//! refuses to acknowledge a forwarded block before fsync, and an HTTP 200 is
//! the same promise made to a different client. The response is held until
//! the writer resolves the oneshot in `send_acks`, which runs only after
//! `wal.sync()` returned. That costs up to `ingest.fsync_interval_ms` (100
//! ms by default) of added latency, nothing to an OTel exporter that
//! batches on a multi-second schedule with a 10-second timeout.
//!
//! `/v1/logs`, `/v1/traces` and `/v1/metrics` differ in three places and
//! nowhere else: which decoder reads the body, what the write-ahead log is
//! handed, and which response message goes back. A span becomes an ordinary
//! event in [`logpress_otlp::spans`] and a metric data point becomes one in
//! [`logpress_otlp::metrics`], so from the queue budget onwards there is one
//! path.
//!
//! No authentication: an OTLP listener is TCP by definition, so this
//! inherits `SECURITY.md`'s "no authentication, trusted network" warning
//! and must not pretend otherwise.

use crate::otlp_receiver::admit::{self, IngestRefusal, Signal, DURABILITY_WAIT, QUEUE_WAIT};
use anyhow::Result;
use logpress_ingest::{Msg, OtlpAck};
use logpress_wire::http1::{self as http, Head, Refusal};
use logpress_wire::transport;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot, Semaphore};

#[derive(Debug)]
pub struct Server {
    inner: transport::Listener,
}

impl Server {
    pub async fn bind(ep: &transport::Endpoint) -> Result<Self> {
        Ok(Server {
            inner: transport::Listener::bind(ep).await?,
        })
    }

    pub fn describe(&self) -> String {
        self.inner.describe()
    }

    pub async fn serve(mut self, tx: mpsc::Sender<Msg>, budget: Arc<Semaphore>) -> Result<()> {
        loop {
            let stream = match self.inner.accept().await {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!("otlp accept failed: {e}");
                    continue;
                }
            };
            let tx = tx.clone();
            let budget = budget.clone();
            tokio::spawn(async move {
                if let Err(e) = serve_conn(stream, tx, budget).await {
                    tracing::debug!("otlp connection ended: {e}");
                }
            });
        }
    }
}

async fn serve_conn<S>(stream: S, tx: mpsc::Sender<Msg>, budget: Arc<Semaphore>) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (mut rd, mut wr) = tokio::io::split(Box::pin(stream));
    // Carries whatever of the next request arrived in the same read as the last
    // one's body. Without it, keep-alive drops pipelined requests on the floor.
    let mut buf: Vec<u8> = Vec::with_capacity(8 * 1024);

    loop {
        let head_len = match http::read_head(&mut rd, &mut buf).await? {
            Some(n) => n,
            None => return Ok(()), // clean close
        };
        let head = match http::parse_head(&buf[..head_len]) {
            Ok(h) => h,
            Err((code, msg)) => {
                http::respond_status(&mut wr, code, msg, false).await?;
                return Ok(());
            }
        };
        buf.drain(..head_len);

        let json = match body_is_json(&head) {
            Ok(v) => v,
            Err((code, msg)) => {
                // Refused before the body was read, so the connection cannot
                // be reused: the same rule the `read_body` arm below states,
                // and the one `logpress_query::api` keeps, close unless the
                // body was drained. Whatever of it arrived alongside the head
                // is still in `buf`, where the next `read_head` would scan it
                // as a request head and answer a confusing 400.
                //
                // Draining it instead would keep the connection alive, but is
                // the worse half of the trade: it reads up to
                // `logpress_otlp::MAX_BODY` on behalf of a request already
                // refused, and for the `head.reject` half of this refusal it
                // would have to decode a `Content-Encoding` just declared
                // unreadable. A drain that fails has to close anyway, so that
                // path exists either way.
                http::respond_status(&mut wr, code, msg, false).await?;
                return Ok(());
            }
        };

        let body = match http::read_body(&mut rd, &mut buf, &head, logpress_otlp::MAX_BODY).await {
            Ok(b) => b,
            Err((code, msg)) => {
                // The body was not read to its end, so the connection can no
                // longer be reused: whatever is left would be parsed as the
                // next request head.
                http::respond_status(&mut wr, code, msg, false).await?;
                return Ok(());
            }
        };

        handle_request(&mut wr, &head, json, body, &tx, &budget).await?;
        if !head.keep_alive {
            return Ok(());
        }
    }
}

/// Whether the body is OTLP/JSON, or the refusal that says this receiver cannot
/// read the request at all.
///
/// The unusable `Content-Encoding` [`http::parse_head`] already found is
/// returned from here too, so every header a request can be refused on is
/// answered in one place, before the body is touched.
fn body_is_json(head: &Head) -> std::result::Result<bool, Refusal> {
    if let Some(refusal) = head.reject {
        return Err(refusal);
    }
    match head.content_type.as_str() {
        // No Content-Type at all is protobuf, which is OTLP's default.
        "application/x-protobuf" | "application/protobuf" | "" => Ok(false),
        "application/json" => Ok(true),
        _ => Err((415, "expected application/x-protobuf")),
    }
}

async fn handle_request<W>(
    wr: &mut W,
    head: &Head,
    json: bool,
    body: Vec<u8>,
    tx: &mpsc::Sender<Msg>,
    budget: &Arc<Semaphore>,
) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    let signal = match head.path.as_str() {
        "/v1/logs" => Signal::Logs,
        "/v1/traces" => Signal::Traces,
        "/v1/metrics" => Signal::Metrics,
        _ => {
            let msg = "no such endpoint; POST to /v1/logs, /v1/traces or /v1/metrics";
            return http::respond_status(wr, 404, msg, head.keep_alive).await;
        }
    };
    if head.method != "POST" {
        return http::respond_status(wr, 405, "POST only", head.keep_alive).await;
    }

    let (export, raw) = match decode_body(signal, json, body) {
        Ok(v) => v,
        Err((code, msg)) => return http::respond_status(wr, code, msg, head.keep_alive).await,
    };

    let weight = crate::net::listener::frame_weight(raw.len());
    let permit =
        match tokio::time::timeout(QUEUE_WAIT, budget.clone().acquire_many_owned(weight)).await {
            Ok(Ok(p)) => p,
            Ok(Err(_)) => {
                let msg = IngestRefusal::ShuttingDown.message();
                return http::respond_status(wr, 503, msg, false).await;
            }
            Err(_) => {
                // Retryable, and the exporter still holds the batch. This is the
                // status the SDK's own protocol has no way to express, and
                // the reason ingest answers 503 where `logpress_query::api` answers 500.
                let msg = IngestRefusal::QueueFull.message();
                return http::respond_retry(wr, 503, msg, head.keep_alive).await;
            }
        };

    let (done, wait) = oneshot::channel();
    if tx
        .send(Msg::Otlp {
            raw,
            export,
            done,
            permit,
        })
        .await
        .is_err()
    {
        let msg = IngestRefusal::ShuttingDown.message();
        return http::respond_status(wr, 503, msg, false).await;
    }

    match tokio::time::timeout(DURABILITY_WAIT, wait).await {
        Ok(Ok(ack)) => respond_ok(wr, &ack, head.keep_alive, json, signal).await,
        // The writer dropped the responder, which happens only on shutdown.
        // Retryable, because the records may or may not have been stored and
        // the exporter resending is the safe half of that.
        Ok(Err(_)) => {
            let msg = IngestRefusal::WriterStopped.message();
            http::respond_retry(wr, 503, msg, false).await
        }
        Err(_) => {
            let msg = IngestRefusal::DurabilityTimeout.message();
            http::respond_retry(wr, 503, msg, false).await
        }
    }
}

/// Decode a request body, and produce the bytes the write-ahead log replays.
///
/// Those bytes are always the decoded events, re-encoded as a logs export,
/// whatever arrived: the decomposition happens here, once, so a replay
/// after a crash reproduces the events the 200 promised instead of
/// re-running the converter and getting whatever the build doing the
/// recovery thinks a span, a data point or a span number is now.
///
/// Logs are not special-cased into storing the raw body, even though for
/// logs the arriving bytes already are the events. A raw body would break
/// replay outright: `Writer::recover` reads the payload back through
/// `logpress_otlp::decode`, which is protobuf, so a JSON body would answer
/// 200 and then never come back. And it would number a log line's span
/// twice, the second time against a table the crash had emptied.
///
/// A 400, not a 5xx, on a body that will not parse: the OTLP spec makes
/// that non-retryable, and a retryable status would have the exporter
/// resend a body that can never parse until it gives up.
fn decode_body(
    signal: Signal,
    json: bool,
    body: Vec<u8>,
) -> std::result::Result<(logpress_otlp::Export, Vec<u8>), (u16, &'static str)> {
    // OTLP/JSON is not an edge case: `@opentelemetry/exporter-logs-otlp-http`
    // (the package every Node guide names) sends JSON, and `-proto` is the
    // one you have to know to ask for. Refusing it would refuse the most
    // common Node deployment there is.
    let decoded = match (signal, json) {
        (Signal::Logs, false) => logpress_otlp::decode(&body),
        (Signal::Logs, true) => logpress_otlp::decode_json(&body),
        (Signal::Traces, false) => logpress_otlp::spans::decode(&body),
        (Signal::Traces, true) => logpress_otlp::spans::decode_json(&body),
        (Signal::Metrics, false) => logpress_otlp::metrics::decode(&body),
        (Signal::Metrics, true) => logpress_otlp::metrics::decode_json(&body),
    };
    let mut export = match decoded {
        Ok(e) => e,
        Err(e) => {
            tracing::debug!("rejected an OTLP body: {e:#}");
            return Err((400, bad_body(signal, json)));
        }
    };

    // A log line names its span with the eight bytes its application
    // minted, and the span it names is stored under a number. Numbering the
    // line here, not in the decoder, keeps the decoder a decoder: the
    // decoder's job is what the wire said, and this is what the store will
    // hold.
    if signal == Signal::Logs {
        logpress_otlp::spans::number_log_lines(&mut export);
    }
    // Refused, not logged unreplayably: `admit::replay_bytes` carries the
    // reason, and the 413 that dresses it stays here because gRPC answers
    // the same refusal with `resource_exhausted`.
    let raw = admit::replay_bytes(&export, signal).map_err(|r| (413, r.message()))?;
    Ok((export, raw))
}

fn bad_body(signal: Signal, json: bool) -> &'static str {
    match (signal, json) {
        (Signal::Logs, false) => "body is not a valid ExportLogsServiceRequest",
        (Signal::Logs, true) => "body is not a valid OTLP/JSON ExportLogsServiceRequest",
        (Signal::Traces, false) => "body is not a valid ExportTraceServiceRequest",
        (Signal::Traces, true) => "body is not a valid OTLP/JSON ExportTraceServiceRequest",
        (Signal::Metrics, false) => "body is not a valid ExportMetricsServiceRequest",
        (Signal::Metrics, true) => "body is not a valid OTLP/JSON ExportMetricsServiceRequest",
    }
}

/// The success response, in the shape the signal and the media type ask for.
///
/// `ack.rejected` counts events, and on the traces path a span's events and
/// its links are separate rows, so `rejected_spans` is an upper bound, not a
/// count. OTLP has no way to say that half a span was stored, and halving
/// the number would report less loss than actually occurred. A metric data
/// point is exactly one row, so `rejected_data_points` is exact.
async fn respond_ok<W>(
    wr: &mut W,
    ack: &OtlpAck,
    keep_alive: bool,
    json: bool,
    signal: Signal,
) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    use opentelemetry_proto::tonic::collector::logs::v1::{
        ExportLogsPartialSuccess, ExportLogsServiceResponse,
    };
    use opentelemetry_proto::tonic::collector::metrics::v1::{
        ExportMetricsPartialSuccess, ExportMetricsServiceResponse,
    };
    use opentelemetry_proto::tonic::collector::trace::v1::{
        ExportTracePartialSuccess, ExportTraceServiceResponse,
    };
    use prost::Message;

    // An absent `partial_success` is the spec's "everything was accepted".
    // Populating it with zeros would have a conformant exporter log a warning
    // on every successful export.
    let rejected =
        (ack.rejected > 0).then(|| (ack.rejected as i64, ack.error.clone().unwrap_or_default()));

    // The response's media type must match the request's: an exporter that sent
    // JSON parses the reply as JSON, and handing it protobuf makes a successful
    // export look like a broken one.
    let (ct, body) = if json {
        let field = match signal {
            Signal::Logs => "rejectedLogRecords",
            Signal::Traces => "rejectedSpans",
            Signal::Metrics => "rejectedDataPoints",
        };
        let s = match &rejected {
            None => String::from("{}"),
            Some((n, message)) => format!(
                "{{\"partialSuccess\":{{\"{field}\":\"{n}\",\"errorMessage\":{}}}}}",
                serde_json::to_string(message).unwrap_or_else(|_| "\"\"".into())
            ),
        };
        ("application/json", s.into_bytes())
    } else {
        let bytes = match signal {
            Signal::Logs => ExportLogsServiceResponse {
                partial_success: rejected
                    .as_ref()
                    .map(|(n, message)| ExportLogsPartialSuccess {
                        rejected_log_records: *n,
                        error_message: message.clone(),
                    }),
            }
            .encode_to_vec(),
            Signal::Traces => ExportTraceServiceResponse {
                partial_success: rejected
                    .as_ref()
                    .map(|(n, message)| ExportTracePartialSuccess {
                        rejected_spans: *n,
                        error_message: message.clone(),
                    }),
            }
            .encode_to_vec(),
            Signal::Metrics => ExportMetricsServiceResponse {
                partial_success: rejected.as_ref().map(|(n, message)| {
                    ExportMetricsPartialSuccess {
                        rejected_data_points: *n,
                        error_message: message.clone(),
                    }
                }),
            }
            .encode_to_vec(),
        };
        ("application/x-protobuf", bytes)
    };
    http::write_response(wr, 200, ct, &body, keep_alive, &[]).await
}
