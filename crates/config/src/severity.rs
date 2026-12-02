//! OTLP's severity scale: the one table, and the type a setting spells one
//! in.
//!
//! Not specific to configuration: this is the crate's shared answer to "what
//! is severity 13 called", in the module every other one already depends on.

use anyhow::{bail, Result};
use serde::Deserialize;

// OTLP's severity scale, in one table, for the whole binary: a
// number-to-name mapping, a number-to-band mapping, and a name-to-number
// mapping, all derived from the same six bands. One copy only, so they
// cannot silently drift apart.
//
// Lives here because this is the crate other modules sit on top of, and it
// imports none of them.
//
// Not in `logpress_codec`: its severity table is a per-block dictionary of
// opaque codes in a three-bit stream, a compression device that never
// interprets a number. A display convention is not wire format.

/// The six OTLP severity bands, ascending, spelled the one way this binary
/// spells them.
///
/// Order is load-bearing: it is scanned for a level word in a log line's
/// prefix (first match wins), and it indexes counters by position.
pub const SEVERITY_BANDS: [&str; 6] = ["TRACE", "DEBUG", "INFO", "WARN", "ERROR", "FATAL"];

/// Numbers per band. OTLP defines 1..=24 as six bands of four, so `WARN` is
/// 13..=16 and `WARN2` (14) is a threshold inside the band that drops plain
/// `WARN` while keeping the rest of it.
const SEVERITY_BAND_WIDTH: i32 = 4;

/// The highest number OTLP's severity scale defines. `0` is "unspecified",
/// which is not a level, and anything above this is not one either.
const SEVERITY_MAX: i32 = SEVERITY_BANDS.len() as i32 * SEVERITY_BAND_WIDTH;

/// The lowest OTLP number in a band, which is what a bare level name means.
pub fn severity_band_start(band: usize) -> i32 {
    band as i32 * SEVERITY_BAND_WIDTH + 1
}

/// The band an OTLP severity number falls in, or `None` for a number OTLP does
/// not define.
///
/// `None` is not a band `[capture]` can drop into: a severity nobody set is
/// not evidence a line is unimportant.
pub fn severity_band(n: i32) -> Option<usize> {
    (1..=SEVERITY_MAX)
        .contains(&n)
        .then(|| ((n - 1) / SEVERITY_BAND_WIDTH) as usize)
}

/// The name a severity number derives, with no stored text.
///
/// The one function for this: anything that needs the same name for the
/// same number calls it instead of keeping a second copy of the table.
pub fn severity_name_for(n: i32) -> &'static str {
    severity_band(n).map_or("UNSET", |b| SEVERITY_BANDS[b])
}

/// The level names as an operator writes them, for the messages that list
/// them. Derived, so a message cannot be left behind by an edit to the table.
fn severity_level_names() -> String {
    SEVERITY_BANDS.join(", ").to_ascii_lowercase()
}

/// An OTLP severity, written as a level name or as the number itself.
///
/// `"warn"`, `"WARN"` and `13` are the same setting. The numeric form is
/// OTLP's own 1..=24 scale, which is how a threshold lands between two bands:
/// `14` is `WARN2`, and drops `WARN` while keeping the rest of the band.
///
/// Both spellings are accepted because both turn up. A level name is what
/// someone writes from memory; a number is what someone copies out of an OTLP
/// payload they are looking at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Severity(i32);

impl Severity {
    /// The OTLP severity number, which is what the ingest path compares.
    pub fn number(self) -> i32 {
        self.0
    }

    /// Parse a level name or an OTLP severity number.
    pub(super) fn parse(s: &str) -> Result<Self> {
        let t = s.trim();
        if let Ok(n) = t.parse::<i64>() {
            return Severity::from_number(n);
        }
        // `warning` is an alias for `warn`, not a seventh table entry, since
        // the table is also what severities print as.
        let name = if t.eq_ignore_ascii_case("warning") {
            "warn"
        } else {
            t
        };
        match SEVERITY_BANDS
            .iter()
            .position(|b| b.eq_ignore_ascii_case(name))
        {
            Some(band) => Ok(Severity(severity_band_start(band))),
            None => bail!(
                "expected a level name ({}) or an OTLP severity number 1..={SEVERITY_MAX}; \
                 got {t:?}",
                severity_level_names()
            ),
        }
    }

    fn from_number(n: i64) -> Result<Self> {
        if !(1..=i64::from(SEVERITY_MAX)).contains(&n) {
            bail!("severity {n} is outside OTLP's 1..={SEVERITY_MAX}");
        }
        Ok(Severity(n as i32))
    }
}

impl<'de> Deserialize<'de> for Severity {
    /// Accepts a TOML string or a TOML integer, since the section documents
    /// both; `deny_unknown_fields` turns the wrong form into a type error
    /// instead of a silently ignored value.
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct Visitor;
        impl serde::de::Visitor<'_> for Visitor {
            type Value = Severity;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                write!(
                    f,
                    "a level name ({}) or an OTLP severity number 1..={SEVERITY_MAX}",
                    severity_level_names()
                )
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> std::result::Result<Severity, E> {
                Severity::parse(v).map_err(E::custom)
            }

            fn visit_i64<E: serde::de::Error>(self, v: i64) -> std::result::Result<Severity, E> {
                Severity::from_number(v).map_err(E::custom)
            }

            fn visit_u64<E: serde::de::Error>(self, v: u64) -> std::result::Result<Severity, E> {
                Severity::from_number(v as i64).map_err(E::custom)
            }
        }
        d.deserialize_any(Visitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Config;

    /// The one table, against OTLP's own numbers written out.
    ///
    /// These numbers come from the specification, so reordering
    /// [`SEVERITY_BANDS`] or changing the band width fails here instead of
    /// silently renaming every level elsewhere.
    #[test]
    fn the_six_bands_carry_otlps_own_numbers() {
        for (n, name) in [
            (0, "UNSET"),
            (1, "TRACE"),
            (4, "TRACE"),
            (5, "DEBUG"),
            (8, "DEBUG"),
            (9, "INFO"),
            (12, "INFO"),
            (13, "WARN"),
            (16, "WARN"),
            (17, "ERROR"),
            (20, "ERROR"),
            (21, "FATAL"),
            (24, "FATAL"),
            (25, "UNSET"),
            (-3, "UNSET"),
            (i32::MIN, "UNSET"),
            (i32::MAX, "UNSET"),
        ] {
            assert_eq!(severity_name_for(n), name, "severity {n}");
        }
        // A number OTLP does not define has no band, and so no counter to be
        // dropped into. Every number that has one is named by it.
        for n in -5..=40 {
            match severity_band(n) {
                Some(b) => assert_eq!(SEVERITY_BANDS[b], severity_name_for(n), "severity {n}"),
                None => assert!(!(1..=24).contains(&n), "severity {n} lost its band"),
            }
        }
        // A bare level name is the bottom of its band, which is what makes
        // `min_severity = "warn"` keep the whole of WARN.
        for (band, want) in [1, 5, 9, 13, 17, 21].into_iter().enumerate() {
            assert_eq!(severity_band_start(band), want);
            assert_eq!(severity_band(want), Some(band));
        }
    }

    #[test]
    fn a_minimum_severity_is_a_level_name_or_a_number() {
        let by_name = |s: &str| {
            Config::parse(&format!("[capture]\nmin_severity = \"{s}\"\n"), None)
                .unwrap()
                .capture
                .min_severity
                .unwrap()
                .number()
        };
        assert_eq!(by_name("trace"), 1);
        assert_eq!(by_name("debug"), 5);
        assert_eq!(by_name("info"), 9);
        assert_eq!(by_name("warn"), 13);
        assert_eq!(by_name("WARN"), 13, "level names are matched in any case");
        assert_eq!(by_name("warning"), 13);
        assert_eq!(by_name("error"), 17);
        assert_eq!(by_name("fatal"), 21);

        // The numeric form is OTLP's own scale, which is how a threshold lands
        // between two bands: 14 is WARN2, so plain WARN falls below it.
        let c = Config::parse("[capture]\nmin_severity = 14\n", None).unwrap();
        assert_eq!(c.capture.min_severity.unwrap().number(), 14);
    }

    #[test]
    fn a_severity_that_is_not_one_names_what_is() {
        let e = format!(
            "{:#}",
            Config::parse("[capture]\nmin_severity = \"loud\"\n", None).unwrap_err()
        );
        assert!(e.contains("loud"), "{e}");
        assert!(
            e.contains("warn") && e.contains("fatal"),
            "must list them: {e}"
        );

        // OTLP defines 1..=24 and nothing else. 0 is "unspecified", which is
        // not a threshold, and a filter set to it would mean nothing.
        for bad in ["0", "25", "-3"] {
            let e = format!(
                "{:#}",
                Config::parse(&format!("[capture]\nmin_severity = {bad}\n"), None).unwrap_err()
            );
            assert!(e.contains("1..=24"), "{bad}: {e}");
        }
    }
}
