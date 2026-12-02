//! OTLP/gRPC receiver.
//!
//! The third stock exporter, `@opentelemetry/exporter-logs-otlp-grpc`, and
//! the OTel Collector's own default receiver protocol, which makes it the
//! one an existing pipeline is most likely to already be configured for. The
//! payload is byte-identical to the HTTP path's, so everything below the
//! transport is shared: the same [`logpress_otlp`] decode, the same
//! [`logpress_ingest::Msg::Otlp`], the same durability handshake.
//!
//! It costs binary size, because it brings in the HTTP/2 stack; being
//! unreachable from a pipeline that already exists costs more.
//!
//! `TraceService` and `MetricsService` are served alongside `LogsService` on
//! the same endpoint, because a span ([`logpress_otlp::spans`]) and a metric
//! data point ([`logpress_otlp::metrics`]) both become ordinary events, so
//! everything past the decode is the one path all three signals already
//! take.

use crate::otlp_receiver::admit::{self, IngestRefusal, Signal, DURABILITY_WAIT, QUEUE_WAIT};
use anyhow::Result;
use logpress_ingest::{Msg, OtlpAck};
use logpress_wire::transport;
use opentelemetry_proto::tonic::collector::logs::v1::logs_service_server::{
    LogsService, LogsServiceServer,
};
use opentelemetry_proto::tonic::collector::logs::v1::{
    ExportLogsPartialSuccess, ExportLogsServiceRequest, ExportLogsServiceResponse,
};
use opentelemetry_proto::tonic::collector::metrics::v1::metrics_service_server::{
    MetricsService, MetricsServiceServer,
};
use opentelemetry_proto::tonic::collector::metrics::v1::{
    ExportMetricsPartialSuccess, ExportMetricsServiceRequest, ExportMetricsServiceResponse,
};
use opentelemetry_proto::tonic::collector::trace::v1::trace_service_server::{
    TraceService, TraceServiceServer,
};
use opentelemetry_proto::tonic::collector::trace::v1::{
    ExportTracePartialSuccess, ExportTraceServiceRequest, ExportTraceServiceResponse,
};
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot, Semaphore};
use tonic::{Request, Response, Status};

/// gRPC's retryable status, carrying the wording `super::admit` holds for
/// both receivers. The status is chosen here, not there, because the HTTP
/// path makes a different choice (a plain 503, a 503 with `Retry-After`, and
/// whether the connection survives) for these same refusals.
fn unavailable(refusal: IngestRefusal) -> Status {
    Status::unavailable(refusal.message())
}

#[derive(Clone, Debug)]
pub struct Service {
    tx: mpsc::Sender<Msg>,
    budget: Arc<Semaphore>,
}

impl Service {
    /// Queue an export and wait for the fsync that makes the response true.
    ///
    /// `raw` is what the write-ahead log replays, which is not always what
    /// arrived: see the callers.
    async fn admit(
        &self,
        raw: Vec<u8>,
        export: logpress_otlp::Export,
    ) -> std::result::Result<OtlpAck, Status> {
        let weight = crate::net::listener::frame_weight(raw.len());
        let permit =
            match tokio::time::timeout(QUEUE_WAIT, self.budget.clone().acquire_many_owned(weight))
                .await
            {
                Ok(Ok(p)) => p,
                Ok(Err(_)) => return Err(unavailable(IngestRefusal::ShuttingDown)),
                // `unavailable` is the retryable status in gRPC, which is what the
                // exporter needs to hear so it keeps its batch and backs off.
                Err(_) => return Err(unavailable(IngestRefusal::QueueFull)),
            };

        let (done, wait) = oneshot::channel();
        if self
            .tx
            .send(Msg::Otlp {
                raw,
                export,
                done,
                permit,
            })
            .await
            .is_err()
        {
            return Err(unavailable(IngestRefusal::ShuttingDown));
        }

        match tokio::time::timeout(DURABILITY_WAIT, wait).await {
            Ok(Ok(ack)) => Ok(ack),
            Ok(Err(_)) => Err(unavailable(IngestRefusal::WriterStopped)),
            Err(_) => Err(unavailable(IngestRefusal::DurabilityTimeout)),
        }
    }
}

#[tonic::async_trait]
impl LogsService for Service {
    async fn export(
        &self,
        request: Request<ExportLogsServiceRequest>,
    ) -> std::result::Result<Response<ExportLogsServiceResponse>, Status> {
        let mut export = logpress_otlp::from_request(request.into_inner());
        logpress_otlp::spans::number_log_lines(&mut export);

        if export.is_empty() {
            return Ok(Response::new(ExportLogsServiceResponse {
                partial_success: None,
            }));
        }

        // The numbered records, not the arriving ones: a replay has to
        // reproduce the rows this response promised were durable, not
        // re-derive them. That is also what makes an OTLP/JSON body
        // replayable, which the arriving bytes would not be.
        // `admit::replay_bytes` carries the rest, including why the ceiling
        // applies to logs as well.
        let raw = admit::replay_bytes(&export, Signal::Logs)
            .map_err(|r| Status::resource_exhausted(r.message()))?;

        let ack = self.admit(raw, export).await?;
        Ok(Response::new(ExportLogsServiceResponse {
            // Absent means everything was accepted; sending zeros would have a
            // conformant exporter warn on every success.
            partial_success: (ack.rejected > 0).then(|| ExportLogsPartialSuccess {
                rejected_log_records: ack.rejected as i64,
                error_message: ack.error.unwrap_or_default(),
            }),
        }))
    }
}

#[tonic::async_trait]
impl TraceService for Service {
    async fn export(
        &self,
        request: Request<ExportTraceServiceRequest>,
    ) -> std::result::Result<Response<ExportTraceServiceResponse>, Status> {
        let export = logpress_otlp::spans::from_request(request.into_inner());

        if export.is_empty() {
            return Ok(Response::new(ExportTraceServiceResponse {
                partial_success: None,
            }));
        }

        let raw = admit::replay_bytes(&export, Signal::Traces)
            .map_err(|r| Status::resource_exhausted(r.message()))?;

        let ack = self.admit(raw, export).await?;
        Ok(Response::new(ExportTraceServiceResponse {
            // Counts events, and a span is two of them, so this is an upper
            // bound on the spans lost, not a count of them.
            partial_success: (ack.rejected > 0).then(|| ExportTracePartialSuccess {
                rejected_spans: ack.rejected as i64,
                error_message: ack.error.unwrap_or_default(),
            }),
        }))
    }
}

#[tonic::async_trait]
impl MetricsService for Service {
    async fn export(
        &self,
        request: Request<ExportMetricsServiceRequest>,
    ) -> std::result::Result<Response<ExportMetricsServiceResponse>, Status> {
        let export = logpress_otlp::metrics::from_request(request.into_inner());

        if export.is_empty() {
            return Ok(Response::new(ExportMetricsServiceResponse {
                partial_success: None,
            }));
        }

        let raw = admit::replay_bytes(&export, Signal::Metrics)
            .map_err(|r| Status::resource_exhausted(r.message()))?;

        let ack = self.admit(raw, export).await?;
        Ok(Response::new(ExportMetricsServiceResponse {
            // A data point is exactly one row, so this is a count, not the
            // upper bound the traces arm has to report.
            partial_success: (ack.rejected > 0).then(|| ExportMetricsPartialSuccess {
                rejected_data_points: ack.rejected as i64,
                error_message: ack.error.unwrap_or_default(),
            }),
        }))
    }
}

/// [`transport::Stream`] with the one trait tonic asks for.
///
/// A newtype, not an impl on `Stream` itself, so `transport.rs` stays free
/// of tonic and keeps working when the gRPC path is not built.
struct GrpcStream(transport::Stream);

impl tonic::transport::server::Connected for GrpcStream {
    type ConnectInfo = ();
    // logpress has no authentication and `SECURITY.md` says every declared
    // identity is a claim, so there is nothing here a caller could trust and
    // nothing worth carrying.
    fn connect_info(&self) -> Self::ConnectInfo {}
}

impl tokio::io::AsyncRead for GrpcStream {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl tokio::io::AsyncWrite for GrpcStream {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.0).poll_write(cx, buf)
    }
    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.0).poll_flush(cx)
    }
    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

/// Serve OTLP/gRPC until the process ends.
///
/// Driven from [`logpress_wire::transport`]'s listener, not tonic's own
/// address binding, so `unix:` and `memory:` endpoints work here exactly as
/// they do for every other listener in the tree, which is what lets the
/// tests run this without picking a port.
pub async fn serve(
    ep: transport::Endpoint,
    tx: mpsc::Sender<Msg>,
    budget: Arc<Semaphore>,
) -> Result<()> {
    let mut listener = transport::Listener::bind(&ep).await?;
    let (conn_tx, conn_rx) = mpsc::channel::<std::io::Result<GrpcStream>>(16);
    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok(s) => {
                    if conn_tx.send(Ok(GrpcStream(s))).await.is_err() {
                        return;
                    }
                }
                Err(e) => tracing::warn!("otlp/grpc accept failed: {e}"),
            }
        }
    });

    let incoming = tokio_stream::wrappers::ReceiverStream::new(conn_rx);
    let service = Service { tx, budget };
    tonic::transport::Server::builder()
        .add_service(LogsServiceServer::new(service.clone()))
        .add_service(TraceServiceServer::new(service.clone()))
        .add_service(MetricsServiceServer::new(service))
        .serve_with_incoming(incoming)
        .await?;
    Ok(())
}
