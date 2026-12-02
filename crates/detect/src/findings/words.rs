//! Numbers as a person reads them.

use super::*;

/// A number as a person would write it: no decimal point when there is nothing
/// after it, one digit when there is.
pub(super) fn number(v: f64) -> String {
    if (v - v.round()).abs() < 0.05 {
        format!("{}", v.round() as i64)
    } else {
        format!("{v:.1}")
    }
}

/// The plural suffix for a count: `""` for one, `"s"` otherwise.
///
/// The caller writes the count itself, without thousands separators, the
/// way every count here is written. `logpress_util::fmt::plural` returns
/// the separated count and the noun together.
pub(crate) fn plural(n: u64) -> &'static str {
    if n == 1 {
        ""
    } else {
        "s"
    }
}

/// A duration in the largest unit that keeps it readable.
pub(super) fn duration_words(nanos: u64) -> String {
    let (n, unit) = if nanos >= DAY_NANOS {
        (nanos as f64 / DAY_NANOS as f64, "day")
    } else if nanos >= HOUR_NANOS {
        (nanos as f64 / HOUR_NANOS as f64, "hour")
    } else if nanos >= MINUTE_NANOS {
        (nanos as f64 / MINUTE_NANOS as f64, "minute")
    } else {
        (nanos as f64 / SECOND_NANOS as f64, "second")
    };
    let rounded = (n * 10.0).round() / 10.0;
    format!(
        "{} {}{}",
        number(rounded),
        unit,
        if (rounded - 1.0).abs() < f64::EPSILON {
            ""
        } else {
            "s"
        }
    )
}
