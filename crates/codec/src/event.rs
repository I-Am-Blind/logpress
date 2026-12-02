//! The event model the codec compresses.
//!
//! A little lower-level than OTLP: anything not modeled structurally
//! (array/kvlist attribute values, non-string bodies, the `Resource` and
//! `InstrumentationScope` submessages) is carried as the original protobuf
//! bytes. Lossless by construction, compresses well because it repeats, and
//! keeps OTLP's shape out of the codec.

/// A log record attribute value.
#[derive(Clone, Debug, PartialEq)]
pub enum AttrValue {
    Str(String),
    Int(i64),
    Double(f64),
    Bool(bool),
    Bytes(Vec<u8>),
    /// Opaque prost-encoded `AnyValue` for kinds not modeled here.
    Other(Vec<u8>),
}

impl AttrValue {
    pub fn tag(&self) -> u8 {
        match self {
            AttrValue::Str(_) => 0,
            AttrValue::Int(_) => 1,
            AttrValue::Double(_) => 2,
            AttrValue::Bool(_) => 3,
            AttrValue::Bytes(_) => 4,
            AttrValue::Other(_) => 5,
        }
    }

    /// Approximate uncompressed size, for raw-byte accounting.
    pub fn byte_len(&self) -> usize {
        match self {
            AttrValue::Str(s) => s.len(),
            AttrValue::Int(_) => 8,
            AttrValue::Double(_) => 8,
            AttrValue::Bool(_) => 1,
            AttrValue::Bytes(b) | AttrValue::Other(b) => b.len(),
        }
    }
}

/// A log body.
#[derive(Clone, Debug, PartialEq)]
pub enum Body {
    Text(String),
    /// Opaque prost-encoded `AnyValue` for non-string bodies.
    Other(Vec<u8>),
}

impl Body {
    pub fn byte_len(&self) -> usize {
        match self {
            Body::Text(s) => s.len(),
            Body::Other(b) => b.len(),
        }
    }
}

/// One log record, as handed to the block builder.
#[derive(Clone, Debug, PartialEq)]
pub struct Event {
    pub time_unix_nano: u64,
    pub observed_time_unix_nano: u64,
    pub severity_number: i32,
    pub severity_text: String,
    pub body: Body,
    pub attributes: Vec<(String, AttrValue)>,
    pub dropped_attributes_count: u32,
    pub flags: u32,
    pub trace_id: Option<[u8; 16]>,
    pub span_id: Option<[u8; 8]>,
    /// Index into the block's resource table.
    pub resource: u32,
    /// Index into the block's scope table.
    pub scope: u32,
    /// Index into the block's *context* table, when this event belongs to one.
    ///
    /// A context holds attributes shared by a group of events, such as the
    /// trace id and request-invariant fields of one request, stored once
    /// instead of repeated on every line the request emits.
    pub context: Option<u32>,
}

impl Event {
    /// The one definition of an event's raw size. Every raw-byte figure
    /// elsewhere in the project sums this over events; nothing else computes
    /// it.
    ///
    /// Prices the whole event as it would sit unpacked: the body, the
    /// severity text, every attribute key and value, plus a flat 24 bytes
    /// for the two timestamps and the severity number. Excludes the
    /// newline, so it is not a log file's size.
    ///
    /// Counts the whole event, not just the rendered line, because the
    /// compression ratio divides this by the bytes the block spent on all of
    /// it; counting only the body would divide a part by the whole.
    pub fn raw_byte_len(&self) -> usize {
        self.raw_byte_len_of_body(self.body.byte_len())
    }

    /// [`Event::raw_byte_len`] for an event whose body is stored somewhere
    /// other than [`Event::body`]; `body_bytes` stands in for it, and every
    /// other term is the same.
    ///
    /// For a caller that knows how long its rendered line is without
    /// building that line as a `String`: the same definition, just over a
    /// body supplied by length instead of by value.
    pub fn raw_byte_len_of_body(&self, body_bytes: usize) -> usize {
        let attrs: usize = self
            .attributes
            .iter()
            .map(|(k, v)| k.len() + v.byte_len())
            .sum();
        body_bytes + self.severity_text.len() + attrs + 24
    }

    /// True when only the timestamps differ, which is what REPEAT elides.
    pub fn same_except_time(&self, other: &Event) -> bool {
        self.severity_number == other.severity_number
            && self.severity_text == other.severity_text
            && self.body == other.body
            && self.attributes == other.attributes
            && self.dropped_attributes_count == other.dropped_attributes_count
            && self.flags == other.flags
            && self.trace_id == other.trace_id
            && self.span_id == other.span_id
            && self.resource == other.resource
            && self.scope == other.scope
            && self.context == other.context
    }
}

impl Default for Event {
    fn default() -> Self {
        Event {
            time_unix_nano: 0,
            observed_time_unix_nano: 0,
            severity_number: 0,
            severity_text: String::new(),
            body: Body::Text(String::new()),
            attributes: Vec::new(),
            dropped_attributes_count: 0,
            flags: 0,
            trace_id: None,
            span_id: None,
            resource: 0,
            scope: 0,
            context: None,
        }
    }
}
