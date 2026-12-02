//! The shapes every signal shares: a decoded export, its groups, and one
//! record in one.

use super::*;

/// Sentinel for "the caller has not interned this yet".
///
/// Not zero: zero is a valid table index, so a forgotten assignment would
/// attach events to the block's first resource and decode perfectly.
/// `u32::MAX` is not a valid index and fails loudly instead.
pub const UNSET: u32 = u32::MAX;

/// Largest request body accepted, matching `proto::MAX_FRAME_LEN` so the two
/// ingest paths have the same ceiling.
pub const MAX_BODY: usize = 16 * 1024 * 1024;

/// One `ResourceLogs`/`ScopeLogs` pair and the records under it.
///
/// Grouped, not flattened: the grouping is the resource and scope
/// association; flattening would mean repeating both on every event or
/// trusting an index the caller has to maintain.
#[derive(Debug, Clone, PartialEq)]
pub struct Group {
    /// `\u{1}`-separated `key=value`, the encoding every other producer in
    /// this tree writes and queries read.
    ///
    /// `SPEC.md` §4.8 describes a `ROLE_RESTBL` blob as a verbatim OTLP
    /// `Resource` protobuf; this field does not match that encoding.
    pub resource: Vec<u8>,
    /// `service.name`, which the block's resource table carries separately.
    pub service: String,
    /// Scope, in the same `key=value` encoding under `otel.scope.*`.
    pub scope: Vec<u8>,
    /// Records with `resource` and `scope` at [`UNSET`].
    pub events: Vec<Record>,
}

/// One log record, plus the template it can be stored under if it had one.
#[derive(Debug, Clone, PartialEq)]
pub struct Record {
    pub event: Event,
    /// Present when the producer transmitted its own message template, so the
    /// body can take `push_templated` instead of being mined out of text.
    pub template: Option<Templated>,
}

impl Record {
    /// A record for an event this process built, not one received.
    ///
    /// Runs the same template detection the wire path runs, so
    /// [`to_logs_request`] is a fixed point: a record replayed from the
    /// write-ahead log through [`decode`] must come back identical.
    pub fn new(event: Event) -> Record {
        let template = detect_template(&event);
        Record { event, template }
    }
}

/// A producer-supplied template, already converted and already verified.
#[derive(Debug, Clone, PartialEq)]
pub struct Templated {
    /// Codec form: `{name}` placeholders replaced with the mask marker, which
    /// is what `Miner::intern_template` expects.
    pub codec_text: String,
    /// Argument values in template order.
    pub vars: Vec<String>,
    /// Length of the line this renders to, which is the body the block stores.
    ///
    /// Not the length of `Record::event`'s body: with `IncludeFormattedMessage`
    /// off the producer sends the *unrendered* template as the body, so the two
    /// differ by every argument. `push_templated` needs the one that will be
    /// stored, and this is it.
    pub body_bytes: usize,
}

/// The attribute OTel .NET and Microsoft.Extensions.Logging use to carry the
/// original message template. Matched exactly, braces included: it is a
/// literal key name, not a placeholder.
pub(super) const ORIGINAL_FORMAT: &str = "{OriginalFormat}";

/// A decoded export request.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Export {
    pub groups: Vec<Group>,
}

impl Export {
    pub fn records(&self) -> usize {
        self.groups.iter().map(|g| g.events.len()).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.groups.iter().all(|g| g.events.is_empty())
    }
}

/// The body ceiling, checked in one place for all three signals and both
/// wire formats.
///
/// Six copies of a limit are six chances for the number and the sentence
/// describing it to disagree, so it lives here once. Load-bearing, not
/// cosmetic: a body accepted here that a later build refuses comes back
/// after a crash as a warning and no records, since a logged body is
/// replayed back through [`decode`].
pub(super) fn guard_body_size(body: &[u8]) -> Result<()> {
    if body.len() > MAX_BODY {
        bail!(
            "body is {} bytes, over the {MAX_BODY}-byte limit",
            body.len()
        );
    }
    Ok(())
}

/// Decode one signal's protobuf export request.
///
/// The three signals' decoders differ only in a prost type, which names
/// both what to decode with and what the error says, so the type is the
/// parameter and the name is read back off it. A name passed alongside `T`
/// could be wrong without a compile error to catch it.
pub(super) fn decode_export<T: Message + Default>(body: &[u8]) -> Result<T> {
    guard_body_size(body)?;
    T::decode(body).map_err(|e| anyhow::anyhow!("not a valid {}: {e}", short_type_name::<T>()))
}

/// `T`'s name without its module path, which is what the error wants: the
/// `opentelemetry_proto::tonic::collector::...` in front of it is 50 characters
/// telling an operator nothing.
pub(super) fn short_type_name<T>() -> &'static str {
    let full = std::any::type_name::<T>();
    full.rsplit("::").next().unwrap_or(full)
}
