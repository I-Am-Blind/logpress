//! OTLP traces, decoded into ordinary events.
//!
//! There is no span table. A span is one templated event: the span name as
//! the body, `start_time_unix_nano` as the timestamp, `end_time_unix_nano` as
//! `observed_time_unix_nano`. The enter/exit pair shown in a waterfall is a
//! view built at read time, not stored as two rows.
//!
//! An arriving span id is replaced by a dense per-trace counter; see
//! `Renumber`. `(trace id, index)` is the identity everything here keys on.
//! An exported span id is derived back from it by `synth_span_id`. The
//! arriving id is kept only under `ingest.span_ids_original`, or when a span
//! could not be numbered. A log line is numbered through the same table; see
//! [`number_log_lines`].
//!
//! The parent is stored as the parent's index, not read off enter/exit order.
//!
//! Events are grouped by trace, not sorted by time, so the trace id column
//! stays run-length encoded; see `in_push_order`.
//!
//! Fields the event model has no place for are attributes under the
//! `logpress.` prefix, which is reserved. A producer's own key under that
//! prefix is still stored, appended after the reserved ones.
//!
//! Every field of `Span`, `Span.Event`, `Span.Link` and `Status` is kept.
//! [`to_trace_request`] is the inverse of [`from_request`]. Span events and
//! links become their own point events beside their span. `schema_url` on
//! `ResourceSpans` and `ScopeSpans` is dropped.
//!
//! A span row stores its end time as `obs - ts`, a duration, not a second
//! absolute timestamp.

mod export;
mod json;
mod keys;
mod lines;
mod proto;
mod renumber;
mod rows;

pub use export::to_trace_request;
pub use json::decode_json;
pub use keys::{
    K_INDEX, K_KIND, K_LINK_OF, K_LINK_TRACE_ID, K_LOG_WITHIN, K_PARENT, K_SPAN_ID, K_STATUS,
    K_STATUS_MESSAGE, K_WITHIN, RESERVED_PREFIX,
};
pub use lines::number_log_lines;
pub use proto::{decode, from_request};
pub use renumber::{configure, Counters, Settings};

use keys::*;
use lines::*;
use proto::*;
use renumber::*;
use rows::*;

use super::{
    arr, attr_from, decode_export, enum_of, fixed, get, hex_id, json_attr, json_resource_blob,
    parse_json_body, resource_blob, scope_blob, str_of, u32_of, u64_of, Export, Group, Record,
    UNSET,
};
use anyhow::Result;
use logpress_codec::bloom::Bloom;
use logpress_codec::event::{AttrValue, Body, Event};
use logpress_codec::hash::fnv1a64;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::common::v1::KeyValue;
use opentelemetry_proto::tonic::resource::v1::Resource;
use opentelemetry_proto::tonic::trace::v1 as trace_proto;
use serde_json::Value as J;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

#[cfg(test)]
mod tests;
