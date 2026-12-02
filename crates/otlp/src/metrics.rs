//! OTLP metrics, decoded into the codec's event model.
//!
//! One row per data point: the body is `"<name> <value>"` stored as a
//! template, `time_unix_nano` is the timestamp, `start_time_unix_nano` is
//! the `K_START` attribute, and the rest are attributes under
//! [`RESERVED_PREFIX`] followed by the point's own labels.
//!
//! Values are stored as text, which round-trips exactly (signed zero and
//! NaN payloads included) and keeps integral values on the delta-coded
//! path a floating-point column would miss. [`to_metrics_request`] is the
//! inverse of [`from_request`]; every field is kept except `schema_url`.

mod export;
mod json;
mod keys;
mod order;
mod point;
mod proto;
mod template;
mod text;

pub use export::{is_metric, name_and_value, to_metrics_request};
pub use json::decode_json;
pub use keys::{K_KIND, RESERVED_PREFIX};
pub use proto::{decode, from_request};
pub(super) use template::templated;

use keys::*;
use order::*;
use point::*;
use text::*;

use super::{
    arr, attr_from, decode_export, enum_of, fixed, get, hex_id, i64_of, json_attr,
    json_resource_blob, parse_json_body, resource_blob, scope_blob, str_of, u32_of, u64_of, Export,
    Group, Record, Templated, UNSET,
};
use anyhow::Result;
use logpress_codec::event::{AttrValue, Body, Event};
use logpress_codec::hash::fnv1a64;
use logpress_codec::mask::{MASK_MARKER, WILDCARD_TOKEN};
use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::common::v1::{any_value, AnyValue, KeyValue, KeyValueList};
use opentelemetry_proto::tonic::metrics::v1 as metrics_proto;
use opentelemetry_proto::tonic::resource::v1::Resource;
use prost::Message;
use serde_json::Value as J;
use std::collections::HashMap;

#[cfg(test)]
mod tests;
