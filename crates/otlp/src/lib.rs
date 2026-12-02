//! OpenTelemetry logs, spans and metrics, decoded into the codec's event model.
//!
//! - [`decode`] reads a request body; [`from_request`] takes one already
//!   decoded. [`to_logs_request`] is the inverse.
//! - [`spans`] and [`metrics`] do the same for `/v1/traces` and `/v1/metrics`,
//!   and produce the same [`Export`], so there is one storage path and not
//!   three.
//!
//! No sockets and no I/O: a request arrives as bytes and leaves as events.
//!
//! # Two mistakes that decode cleanly and are still wrong
//!
//! **Resource and scope are block-local indices.** `BlockBuilder::intern_*`
//! returns a position in this block's table, cleared on seal. An OTLP
//! request carries many resources (`ResourceLogs` repeats), so [`Group`]
//! leaves `Event::resource` and `Event::scope` at [`UNSET`]; the caller
//! fills them in per group and re-interns after any seal. A zero default
//! would point silently at whichever resource came first.
//!
//! **A template must be declared, never inferred.** The fast path is taken
//! only when the producer sent an `{OriginalFormat}` attribute; guessing
//! from a body that merely contains `{...}` corrupts logs that then decode
//! without complaint. See the ADR below.
//!
//! # Severity text
//!
//! Stored only when it is not what the severity number would have derived
//! through [`logpress_config::severity_name_for`]. That saves the bytes in the
//! common case and stays lossless for the rest.
//!
//! # Metrics
//!
//! [`metrics`] stores a point in more bytes than a time-series database
//! would; the reason to store one here anyway is that the metric and the
//! log line explaining it end up in the same file, on the same clock,
//! behind one query.
//!
//! A metric row's template is derived from the row, not sent with it, which
//! gives `detect_template` two arms. See `metrics::templated`.
//!
//! Why logpress accepts OTLP at all instead of requiring its own SDK, and
//! what that measured: [`docs/adr/0004-accept-otlp-rather-than-require-an-sdk.md`][adr].
//!
//! [adr]: https://github.com/logpress/logpress/blob/main/docs/adr/0004-accept-otlp-rather-than-require-an-sdk.md
//!
//! # Where code lives
//!
//! - `model.rs`: the shapes every signal shares
//! - `blob.rs`: the resource and scope blobs, written and read back
//! - `proto.rs`: an OTLP/protobuf logs request, read into records
//! - `json.rs`: the same request in OTLP/JSON form
//! - `export.rs`: records back into an OTLP logs request
//! - `render.rs`: a stored opaque value as the text a person reads
//!
//! `metrics` and `spans` are laid out the same way, one directory down.

// Denied for the library, allowed in tests where `assert!` expands to `panic!`.
#![cfg_attr(
    not(test),
    deny(
        clippy::panic,
        clippy::todo,
        clippy::unimplemented,
        clippy::dbg_macro,
        clippy::mem_forget,
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::too_many_lines,
        clippy::cognitive_complexity,
        unreachable_pub
    )
)]

mod blob;
mod export;
mod json;
pub mod metrics;
mod model;
mod proto;
mod render;
pub mod spans;

pub use blob::escape;
pub use export::to_logs_request;
pub use json::decode_json;
pub use model::{Export, Group, Record, Templated, MAX_BODY, UNSET};
pub use proto::{decode, from_request};
pub use render::render_opaque;

use blob::*;
use export::*;
use json::*;
use model::*;
use proto::*;
use render::*;

use anyhow::{bail, Result};
use logpress_codec::event::{AttrValue, Body, Event};
use logpress_codec::template;
use logpress_wire::templates::{self, literal_bytes, render};
use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::common::v1::{any_value, AnyValue, InstrumentationScope, KeyValue};
use opentelemetry_proto::tonic::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
use opentelemetry_proto::tonic::resource::v1::Resource;
use prost::Message;

#[cfg(test)]
mod tests;
