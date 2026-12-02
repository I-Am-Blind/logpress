//! One stored row as it is printed.

/// One matching event, borrowed from the decoded block.
#[derive(Debug)]
pub struct RenderedEvent<'a> {
    pub time_unix_nano: u64,
    pub severity_number: i32,
    pub severity_text: &'a str,
    /// Owned only when the body was not stored as text.
    ///
    /// `Body::Other` holds an opaque `AnyValue` (a map, array, or number),
    /// rendered through `render_opaque` so `--contains` can still match
    /// text from a body shape only OTLP ingest produces.
    pub body: std::borrow::Cow<'a, str>,
    /// First-class record fields; the scan pays nothing extra to hand them
    /// over.
    pub trace_id: Option<[u8; 16]>,
    pub span_id: Option<[u8; 8]>,
    /// `host.name` from the event's resource, present on anything a collector
    /// received from a forwarder and absent on locally ingested events.
    pub host: Option<&'a str>,
}

impl RenderedEvent<'_> {
    /// Severity name for the OTel number; the agent stores synthesised
    /// severity text as empty.
    pub fn severity_name(&self) -> &str {
        if !self.severity_text.is_empty() {
            return self.severity_text;
        }
        severity_name_for(self.severity_number)
    }
}

/// The name a severity number derives, with no stored text.
///
/// Lives in [`logpress_config`], so the mapping from a severity number to
/// its name has exactly one definition instead of one per crate that needs
/// it.
pub use logpress_config::severity_name_for;

/// A template's text, with the codec's mask markers made readable.
///
/// `\u{1}` renders as nothing, so "user <*> logged in" would print as
/// "user  logged in" and look like a different template from the one above
/// it.
pub(crate) fn clean_template(text: &str) -> String {
    text.replace(logpress_codec::mask::MASK_MARKER, "<*>")
}

/// The line a template id reads as, given its text if the store still holds
/// it.
///
/// Two routes read the same `templates` table and must agree on a label:
/// one through the restored `Miner`, one through a direct query. They
/// differ on a row that is gone: `Miner::restore` fills the gap with a
/// placeholder whose text is empty, so the miner answers `Some("")` where a
/// query finds no row at all. An empty label would collide with every other
/// empty label in `label_groups`' map and merge unrelated templates' counts.
///
/// An empty text is therefore treated as no text, and the group is named by
/// its id.
pub(crate) fn template_label(id: u32, text: Option<&str>) -> String {
    match text {
        Some(t) if !t.is_empty() => clean_template(t),
        // Naming the id keeps two lost templates as two labels instead of
        // one merged group under the empty string.
        _ => format!("template {id}"),
    }
}
