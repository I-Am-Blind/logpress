//! The agent's own diagnostics as JSON, one object per line, for alerting.
//!
//! `tracing` calls in this tree mostly pass one formatted message and no
//! fields, so JSON makes the envelope (`ts`, `level`, `target`) alertable,
//! while the numbers stay inside the message text. A call site that does
//! pass a field gets it at the top level instead.
//!
//! Hand-written instead of `tracing-subscriber`'s `json` feature: that pulls
//! `tracing-serde` into an AGPL binary `deny.toml` governs, and nests every
//! field under `fields` (`fields.dropped` instead of `dropped`), which an
//! alert rule should not have to spell.

use std::fmt;
use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields};
use tracing_subscriber::registry::LookupSpan;

/// The three keys the envelope writes itself, plus the one the message takes.
///
/// A field whose name collides with one of these is carried as `field.<name>`
/// instead of overwriting it, so a call site can't silently restate the time
/// or severity of its own line.
const RESERVED: [&str; 4] = ["ts", "level", "target", "msg"];

/// One JSON object per line, for [`logpress_config::LogFormat::Json`].
pub(crate) struct Json;

impl<S, N> FormatEvent<S, N> for Json
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        _ctx: &FmtContext<'_, S, N>,
        mut w: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        let meta = event.metadata();
        let mut fields = Fields::default();
        event.record(&mut fields);
        // Written in a fixed order, not assembled into a map (which would
        // sort keys and bury `ts` at the end): this is as often a terminal
        // line as a parser's input, and `ts` belongs at the left margin.
        //
        // `ts` matches the format a stored event is rendered in, for
        // correlating this process's own lines with the ones it's
        // complaining about. `level` keeps tracing's own spelling (not
        // lowercased) so a rule matches both formats. `target` is the module
        // path, enabling per-subsystem alert rules.
        write!(
            w,
            r#"{{"ts":{},"level":"{}","target":{}"#,
            enc(&logpress_util::time::format_time(
                logpress_util::time::now_nanos()
            )),
            meta.level().as_str(),
            enc(meta.target()),
        )?;
        for (name, value) in &fields.0 {
            write!(w, ",{}:{}", enc(name), value)?;
        }
        writeln!(w, "}}")
    }
}

/// One string as a JSON string literal, quotes and escaping included.
///
/// Uses `serde_json` instead of a hand-rolled escape: a diagnostic carries a
/// peer's hostname, a file path, a mined template, whatever was in the
/// message, none of it text this process controls.
fn enc(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

/// An event's fields, in the order they were recorded, each value already a
/// JSON fragment.
///
/// A `Vec`, not a map, so the order survives: `tracing` records the message
/// first, so `msg` lands right after the envelope and before anything a call
/// site added.
#[derive(Default)]
struct Fields(Vec<(String, String)>);

impl Fields {
    fn put(&mut self, field: &Field, value: String) {
        // `tracing` calls the formatted body of `warn!("...")` a field named
        // `message`. It is the one field every line in this tree has, so it
        // gets the short name and the reserved slot.
        let name = match field.name() {
            "message" => "msg".to_string(),
            other if RESERVED.contains(&other) => format!("field.{other}"),
            other => other.to_string(),
        };
        match self.0.iter_mut().find(|(n, _)| *n == name) {
            Some(slot) => slot.1 = value,
            None => self.0.push((name, value)),
        }
    }
}

impl Visit for Fields {
    /// The fallback: a `warn!("...")` body arrives as `fmt::Arguments`, whose
    /// `Debug` is the formatted text with no quoting of its own.
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.put(field, enc(&format!("{value:?}")));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.put(field, enc(value));
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.put(field, value.to_string());
    }

    // The numeric arms are why converting a call site is worth doing:
    // `dropped = 512` becomes the JSON number 512 and not the string "512", so
    // a threshold rule can compare it.
    fn record_i64(&mut self, field: &Field, value: i64) {
        self.put(field, value.to_string());
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.put(field, value.to_string());
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        // `null` for infinity or NaN: JSON has no spelling for either, and
        // the bare Rust token would produce a line that fails to parse.
        match value.is_finite() {
            true => self.put(field, value.to_string()),
            false => self.put(field, "null".into()),
        }
    }

    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        self.put(field, enc(&value.to_string()));
    }
}
