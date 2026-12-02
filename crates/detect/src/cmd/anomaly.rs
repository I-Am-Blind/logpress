//! What one row carries under the reserved `logpress.anomaly.` prefix.

use super::*;

/// What one row carries under the reserved `logpress.anomaly.` prefix.
pub(super) enum Reserved {
    /// Nothing. An ordinary log line, which is almost every row.
    None,
    /// A declared record whose class this build does not know.
    Unknown,
    Declared(Declared),
}

/// Read the declared anomaly off one row's attributes, if it has one.
///
/// `docs/ANOMALY-ATTRIBUTES.md` is normative and this follows it exactly:
/// the class, the name and the typed payload are attributes, and the body
/// is not read at all. A record whose payload is the wrong type, or whose
/// class is one this build does not know, is skipped, not guessed at: the
/// contract reserves the prefix so a class added later is not a breaking
/// change.
///
/// Attributes are looked for in two places: an event carries its own, and
/// it may also point at a context holding the fields a whole request
/// shares. The event's own win, since a context is what a group of rows
/// have in common, and a row is entitled to say otherwise.
pub(super) fn declared_record(ev: &Event, shared: &[(&str, &AttrValue)], service: u32) -> Reserved {
    let attr = |key: &str| -> Option<&AttrValue> {
        ev.attributes
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v)
            .or_else(|| shared.iter().find(|(k, _)| *k == key).map(|(_, v)| *v))
    };
    let Some(AttrValue::Str(class)) = attr(ANOMALY_CLASS) else {
        return Reserved::None;
    };
    let Some(AttrValue::Str(name)) = attr(ANOMALY_NAME) else {
        return Reserved::Unknown;
    };
    if name.is_empty() {
        return Reserved::Unknown;
    }
    let what = match class.as_str() {
        "invariant" => match attr(ANOMALY_HELD) {
            Some(AttrValue::Bool(held)) => DeclaredKind::Invariant { held: *held },
            _ => return Reserved::Unknown,
        },
        "checkpoint" => DeclaredKind::Checkpoint,
        "baseline" => match attr(ANOMALY_VALUE) {
            Some(AttrValue::Int(v)) => DeclaredKind::Baseline { value: *v as f64 },
            Some(AttrValue::Double(v)) => DeclaredKind::Baseline { value: *v },
            _ => return Reserved::Unknown,
        },
        _ => return Reserved::Unknown,
    };
    Reserved::Declared(Declared {
        at_nanos: ev.time_unix_nano,
        service,
        // The same eight bytes the path detector keys a trace on, so a
        // checkpoint finding and a path finding about one request join:
        // bytes 8..16, the id's low 64 bits read big-endian.
        trace: ev.trace_id.map(|t| u128::from_be_bytes(t) as u64),
        name: name.clone(),
        what,
    })
}

/// The reserved attribute keys, verbatim from `docs/ANOMALY-ATTRIBUTES.md`.
///
/// Spelled here, not imported from an SDK: the contract is normative for
/// both ends, and neither is built against the other.
pub(super) const ANOMALY_CLASS: &str = "logpress.anomaly.class";
pub(super) const ANOMALY_NAME: &str = "logpress.anomaly.name";
pub(super) const ANOMALY_HELD: &str = "logpress.anomaly.held";
pub(super) const ANOMALY_VALUE: &str = "logpress.anomaly.value";
