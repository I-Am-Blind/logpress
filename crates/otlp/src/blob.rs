//! The resource and scope blobs: what one holds, and how it is read back.

use super::*;

/// Split a `key=value` blob back into the attributes [`resource_blob`] made it
/// from. Splitting at the first `=` because that is where the key ends.
pub(super) fn blob_attributes(blob: &[u8]) -> Vec<KeyValue> {
    let text = String::from_utf8_lossy(blob);
    if text.is_empty() {
        return Vec::new();
    }
    text.split('\u{1}')
        .filter_map(|part| {
            let (k, v) = part.split_once('=')?;
            Some(KeyValue {
                key: k.to_string(),
                value: Some(AnyValue {
                    value: Some(any_value::Value::StringValue(v.to_string())),
                }),
                ..Default::default()
            })
        })
        .collect()
}

/// The inverse of [`scope_blob`]. An empty blob is no scope, not an unnamed one.
pub(super) fn blob_scope(blob: &[u8]) -> Option<InstrumentationScope> {
    if blob.is_empty() {
        return None;
    }
    let mut scope = InstrumentationScope::default();
    for kv in blob_attributes(blob) {
        let v = render_value(kv.value.as_ref());
        match kv.key.as_str() {
            "otel.scope.name" => scope.name = v,
            "otel.scope.version" => scope.version = v,
            _ => {}
        }
    }
    Some(scope)
}

/// Flatten `Resource.attributes` into the tree's `key=value` blob.
///
/// `service.name` leads, then the rest sorted, so the same resource always
/// produces the same bytes. That matters more than it looks: `intern_resource`
/// dedups on the blob's hash, and a producer that reorders its attributes
/// between requests would otherwise mint a new table entry each time.
pub(super) fn resource_blob(attrs: &[KeyValue]) -> (Vec<u8>, String) {
    let mut service = String::new();
    let mut rest: Vec<(String, String)> = Vec::with_capacity(attrs.len());
    for kv in attrs {
        let v = render_value(kv.value.as_ref());
        if kv.key == "service.name" {
            service = v;
        } else {
            rest.push((kv.key.clone(), v));
        }
    }
    blob_of(service, rest)
}

/// The blob itself, once the attributes have been read off whichever wire
/// they came in on.
///
/// Both transports reach here by design: [`intern_resource`] dedups on this
/// blob's hash, so if ordering, the lead key, escaping, or the
/// absent-service default differed between the two, one resource arriving
/// over protobuf and over JSON would intern as two rows, silently splitting
/// one service in two.
pub(super) fn blob_of(mut service: String, mut rest: Vec<(String, String)>) -> (Vec<u8>, String) {
    // Not a default anyone should read as real: a producer that omits
    // `service.name` is grouped under one shared bucket, not merged into another's.
    if service.is_empty() {
        service = logpress_codec::resource::UNKNOWN_SERVICE.to_string();
    }
    // Escaped once; the same string goes into the blob and is returned. Both
    // copies must spell a service the same way, since downstream code
    // compares one against the blob and the other against a stored column.
    //
    // Also half the miner's scope key (`"{service}\u{1}{severity}"`), joined
    // with the very character being escaped.
    let service = escape(&service);
    rest.sort();
    let mut out = format!("service.name={service}");
    for (k, v) in rest {
        out.push('\u{1}');
        out.push_str(&escape(&k));
        out.push('=');
        out.push_str(&escape(&v));
    }
    (out.into_bytes(), service)
}

pub(super) fn scope_blob(scope: Option<(&str, &str)>) -> Vec<u8> {
    match scope {
        None => Vec::new(),
        Some((name, "")) => format!("otel.scope.name={}", escape(name)).into_bytes(),
        Some((name, version)) => format!(
            "otel.scope.name={}\u{1}otel.scope.version={}",
            escape(name),
            escape(version)
        )
        .into_bytes(),
    }
}

/// `\u{1}` is the blob's own separator, so a value containing one would
/// split into a bogus extra attribute when read back. Replaced, not
/// escaped: nothing unescapes on read, and blobs already in a store are
/// unescaped. U+0001 in a resource attribute is not a thing any real
/// producer emits.
pub fn escape(s: &str) -> String {
    if s.contains('\u{1}') {
        s.replace('\u{1}', " ")
    } else {
        s.to_string()
    }
}
