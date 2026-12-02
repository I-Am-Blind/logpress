//! The template a metric row is stored under.

use super::*;

/// The template a metric row is stored under: the metric name, with the
/// value as its one variable.
///
/// Derived from the stored row instead of carried alongside it, so the
/// write-ahead log replay and the live path always agree without spending
/// bytes to say so.
///
/// Splits on the last space, not the first: the value never contains a
/// space and a metric name might.
pub(crate) fn templated(ev: &Event, body: &str) -> Option<Templated> {
    if !ev.attributes.iter().any(|(k, _)| k == K_KIND) {
        return None;
    }
    let (name, value) = body.rsplit_once(' ')?;
    if name.is_empty() || value.is_empty() {
        return None;
    }
    // The same rule `logpress_wire::templates::template_to_codec` applies: a marker in the literal
    // text would make substitution on decode ambiguous.
    if name.contains(MASK_MARKER) || name.contains(WILDCARD_TOKEN) {
        return None;
    }
    Some(Templated {
        codec_text: format!("{name} {MASK_MARKER}"),
        vars: vec![value.to_string()],
        // `body` is `"<name> <value>"` and the template renders back to exactly
        // that, so the stored line is the body this row arrived with.
        body_bytes: body.len(),
    })
}
