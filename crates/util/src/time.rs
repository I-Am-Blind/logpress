//! Clock readings, time and duration parsing, and civil-date conversion.
//!
//! [`window`] resolves a requested since/until pair into a [`Window`] and
//! errors on an inverted one instead of returning an empty result.

use anyhow::{Context, Result};
use std::time::Instant;

/// One reading of the wall clock, in nanoseconds since the epoch.
///
/// Take it once per command and pass it down, so `--since` and `--until` are
/// measured against the same instant.
pub fn now_nanos() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

/// The same reading in whole seconds, signed.
///
/// A clock before the epoch reads 0, matching [`now_nanos`].
pub fn now_unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Milliseconds since `t`, the unit every timing in a report carries.
pub fn ms_since(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

/// A resolved window, in epoch nanoseconds. `since <= until`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    pub since: u64,
    pub until: u64,
}

/// Resolve `--since` and `--until` against one reading of the clock.
///
/// `until_default` varies by caller: an unbounded row query defaults to
/// `u64::MAX` so future-stamped events still show, while a count defaults to
/// `now` so the number is checkable.
///
/// # Errors
/// Fails if `until` is before `since`, instead of silently returning an empty
/// window.
pub fn window(since: &str, until: Option<&str>, until_default: u64, now: u64) -> Result<Window> {
    let w = Window {
        since: parse_time(since, now)?,
        until: match until {
            Some(u) => parse_time(u, now)?,
            None => until_default,
        },
    };
    if w.until < w.since {
        anyhow::bail!("--until is before --since");
    }
    Ok(w)
}

/// Parse a bucket width: `30s`, `5m`, `1h`, `1d`.
///
/// Uses its own parsing instead of [`parse_time`]: there, the same suffixes
/// read as an age before now, and sharing the parser would let `--histogram
/// 1h` resolve as a timestamp.
pub fn parse_duration(s: &str) -> Result<u64> {
    let t = s.trim();
    let (num, mult) = match t.chars().last() {
        Some('s') => (&t[..t.len() - 1], 1_000_000_000u64),
        Some('m') => (&t[..t.len() - 1], 60 * 1_000_000_000),
        Some('h') => (&t[..t.len() - 1], 3_600 * 1_000_000_000),
        Some('d') => (&t[..t.len() - 1], 86_400 * 1_000_000_000),
        _ => anyhow::bail!("a bucket width needs a unit: try 30s, 5m, 1h or 1d (got {t:?})"),
    };
    let n: u64 = num
        .parse()
        .map_err(|_| anyhow::anyhow!("cannot read {t:?} as a bucket width; try 30s, 5m, 1h, 1d"))?;
    if n == 0 {
        anyhow::bail!("a bucket width must be more than zero");
    }
    n.checked_mul(mult)
        .ok_or_else(|| anyhow::anyhow!("bucket width {t:?} is too large"))
}

/// A bucket width in the form `--histogram` accepts.
///
/// The inverse of [`parse_duration`]; kept beside it since the two must stay
/// in sync.
pub fn format_duration(ns: u64) -> String {
    let s = ns / 1_000_000_000;
    match s {
        0 => format!("{ns}ns"),
        s if s % 86_400 == 0 => format!("{}d", s / 86_400),
        s if s % 3_600 == 0 => format!("{}h", s / 3_600),
        s if s % 60 == 0 => format!("{}m", s / 60),
        s => format!("{s}s"),
    }
}

/// Parse `--since`/`--until`: either a relative age like `15m`, `2h`, `7d`, or
/// an absolute RFC 3339 date. Relative is what an operator types.
pub fn parse_time(s: &str, now_nanos: u64) -> Result<u64> {
    let t = s.trim();
    if let Some(num) = t.strip_suffix(|c| matches!(c, 's' | 'm' | 'h' | 'd')) {
        if let Ok(v) = num.parse::<u64>() {
            let mult = match t.chars().last() {
                Some('s') => 1_000_000_000u64,
                Some('m') => 60 * 1_000_000_000,
                Some('h') => 3600 * 1_000_000_000,
                _ => 86_400 * 1_000_000_000,
            };
            return Ok(now_nanos.saturating_sub(v * mult));
        }
    }
    parse_rfc3339(t).with_context(|| {
        format!(
            "cannot read {t:?} as a time; try 15m, 2h, 7d, 2026-08-19T12:00:00Z, \
             or 2026-08-19T14:00:00+02:00"
        )
    })
}

/// An absolute RFC 3339 time, in epoch nanoseconds.
///
/// A timestamp with no zone offset is read as UTC, matching everything else
/// in this module. `Z`, `+HH:MM` and `-HH:MM` all shift the instant, so a
/// malformed offset is an error instead of being read as UTC.
fn parse_rfc3339(s: &str) -> Result<u64> {
    let bytes = s.as_bytes();
    if bytes.len() < 19 {
        anyhow::bail!("too short");
    }
    // Digit check catches a signed prefix (`parse::<i64>` allows one) that
    // would cast to a huge u32 in `days_from_civil` and overflow. Separators
    // are not checked.
    let num = |a: usize, b: usize, lo: i64, hi: i64, what: &str| -> Result<i64> {
        let field = &bytes[a..b];
        if !field.iter().all(u8::is_ascii_digit) {
            anyhow::bail!("{what} is not a number");
        }
        let v = std::str::from_utf8(field)?.parse::<i64>()?;
        if v < lo || v > hi {
            anyhow::bail!("{what} is {v}, which is outside {lo}-{hi}");
        }
        Ok(v)
    };
    let y = num(0, 4, 0, 9999, "the year")?;
    let mo = num(5, 7, 1, 12, "the month")?;
    let d = num(8, 10, 1, 31, "the day")?;
    let h = num(11, 13, 0, 23, "the hour")?;
    let mi = num(14, 16, 0, 59, "the minute")?;
    // 60 for a leap second: unix time has none, so it lands on the next minute.
    let sec = num(17, 19, 0, 60, "the second")?;
    if d > days_in_month(y, mo) {
        anyhow::bail!("{y:04}-{mo:02} has no day {d}");
    }
    // Tail is read in order: the fraction first, then the zone, which must be
    // all that remains.
    let (nanos, fraction_len) = fraction_nanos(&bytes[19..])?;
    let east_of_utc = zone_offset_secs(&bytes[19 + fraction_len..])?;
    let days = days_from_civil(y, mo as u32, d as u32);
    let secs = days * 86_400 + h * 3600 + mi * 60 + sec - east_of_utc;
    if secs < 0 {
        anyhow::bail!("before the epoch");
    }
    Ok(secs as u64 * 1_000_000_000 + nanos)
}

/// The last day the month `(y, m)` has, Gregorian, the calendar
/// [`days_from_civil`] counts in.
///
/// Used to refuse a day past the end of its month instead of rolling it into
/// the next one, e.g. treating February 31 as March 3.
///
/// `m` is assumed already bounded to 1-12.
fn days_in_month(y: i64, m: i64) -> i64 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if y % 4 == 0 && (y % 100 != 0 || y % 400 == 0) => 29,
        _ => 28,
    }
}

/// The fractional second after the seconds field, in nanoseconds, and how many
/// bytes of the tail it occupied.
///
/// Digits past the ninth are dropped; nanoseconds is the finest this holds.
/// The byte length is returned too, since the zone offset starts right after.
fn fraction_nanos(rest: &[u8]) -> Result<(u64, usize)> {
    if rest.first() != Some(&b'.') {
        return Ok((0, 0));
    }
    let digits: Vec<u8> = rest[1..]
        .iter()
        .copied()
        .take_while(u8::is_ascii_digit)
        .collect();
    if digits.is_empty() {
        anyhow::bail!("a decimal point with no digits after it");
    }
    let nanos = (0..9).fold(0u64, |acc, i| {
        acc * 10 + digits.get(i).map_or(0, |b| u64::from(b - b'0'))
    });
    Ok((nanos, 1 + digits.len()))
}

/// What is left of a timestamp after its fractional second: the zone offset,
/// in seconds east of UTC.
///
/// Rejects anything that is not a valid offset, trailing characters included,
/// instead of ignoring an unreadable tail. Accepts `[+-]HHMM` as well as
/// `[+-]HH:MM`, since `date +%z` emits the colonless form. Hour and minute
/// bounds (00-23, 00-59) are RFC 3339's own. An empty tail means UTC.
fn zone_offset_secs(rest: &[u8]) -> Result<i64> {
    let two = |a: u8, b: u8| -> Result<i64> {
        if !a.is_ascii_digit() || !b.is_ascii_digit() {
            anyhow::bail!("a zone offset is two digits of hour and two of minute: +HH:MM");
        }
        Ok(i64::from(a - b'0') * 10 + i64::from(b - b'0'))
    };
    let (sign, hhmm) = match rest {
        [] | [b'Z' | b'z'] => return Ok(0),
        [b'+', hhmm @ ..] => (1, hhmm),
        [b'-', hhmm @ ..] => (-1, hhmm),
        _ => anyhow::bail!(
            "a time ends in Z, +HH:MM or -HH:MM -- or in nothing at all, which means UTC"
        ),
    };
    let (h, m) = match hhmm {
        [h1, h2, b':', m1, m2] | [h1, h2, m1, m2] => (two(*h1, *h2)?, two(*m1, *m2)?),
        _ => anyhow::bail!("a zone offset is two digits of hour and two of minute: +HH:MM"),
    };
    if h > 23 || m > 59 {
        anyhow::bail!("{h:02}:{m:02} is not a zone offset: hours are 00-23 and minutes 00-59");
    }
    Ok(sign * (h * 3600 + m * 60))
}

// Howard Hinnant's civil calendar algorithms: no date crate, for four
// functions of integer arithmetic.

/// Nanoseconds in a UTC day.
///
/// Exact: unix time has no leap seconds, so every day is this many
/// nanoseconds wide.
pub const NANOS_PER_DAY: u64 = 86_400 * 1_000_000_000;

/// Inverse of [`civil_from_days`], Howard Hinnant's algorithm.
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = ((m + 9) % 12) as i64;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Howard Hinnant's civil-from-days: days since the epoch to `(y, m, d)` UTC.
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (y + i64::from(m <= 2), m as u32, d as u32)
}

/// Format epoch nanoseconds as RFC 3339 UTC, to the millisecond.
pub fn format_time(ns: u64) -> String {
    let secs = (ns / 1_000_000_000) as i64;
    let ms = (ns % 1_000_000_000) / 1_000_000;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, mo, d) = civil_from_days(days);
    let (h, mi, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{ms:03}Z")
}

/// `YYYYMMDD` in UTC for a unix-nanosecond timestamp.
pub fn day_stamp(ts_nanos: u64) -> u32 {
    let (y, m, d) = civil_from_days((ts_nanos / NANOS_PER_DAY) as i64);
    (y as u32) * 10_000 + m * 100 + d
}

/// The first nanosecond of the UTC day a `YYYYMMDD` stamp names.
///
/// The inverse of [`day_stamp`]. A stamp naming a day before the epoch clamps
/// to the epoch instead of overflowing on a hand-typed or corrupted value.
pub fn day_start_nanos(stamp: u32) -> u64 {
    let (y, m, d) = ((stamp / 10_000) as i64, stamp / 100 % 100, stamp % 100);
    days_from_civil(y, m, d).max(0) as u64 * NANOS_PER_DAY
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_700_000_000_000_000_000;

    #[test]
    fn a_relative_age_counts_back_from_now() {
        assert_eq!(parse_time("15m", NOW).unwrap(), NOW - 900_000_000_000);
        assert_eq!(parse_time("2h", NOW).unwrap(), NOW - 7_200_000_000_000);
        assert_eq!(parse_time("7d", NOW).unwrap(), NOW - 604_800_000_000_000);
        // Saturating, so an age longer than the epoch is the epoch and not a
        // wrapped enormous timestamp.
        assert_eq!(parse_time("99999d", 0).unwrap(), 0);
    }

    #[test]
    fn an_absolute_time_keeps_its_fraction() {
        let whole = parse_time("2026-08-19T12:00:00Z", NOW).unwrap();
        let milli = parse_time("2026-08-19T12:00:00.123Z", NOW).unwrap();
        assert_eq!(milli - whole, 123_000_000);
    }

    /// The assertion after the loop is the one that matters: it proves the
    /// offset moves the instant instead of being silently ignored.
    #[test]
    fn a_zone_offset_moves_the_instant_it_is_written_on() {
        let utc = parse_time("2026-08-19T12:00:00Z", NOW).unwrap();
        for s in [
            "2026-08-19T12:00:00z",
            "2026-08-19T12:00:00",       // bare: UTC
            "2026-08-19T14:00:00+02:00", // east of UTC, so earlier in UTC
            "2026-08-19T14:00:00+0200",  // the form `date +%z` emits
            "2026-08-19T04:00:00-08:00", // west, so later
            "2026-08-19T04:00:00-0800",
            "2026-08-20T01:30:00+13:30", // past midnight, and a half-hour zone
        ] {
            assert_eq!(parse_time(s, NOW).unwrap(), utc, "{s:?}");
        }
        assert_eq!(
            parse_time("2026-08-19T14:00:00Z", NOW).unwrap() - utc,
            7_200_000_000_000,
            "the same digits read as UTC must not be the same instant"
        );
    }

    /// A fraction and an offset are both in the tail, and reading one must not
    /// cost the other: a fraction parse that stops at the sign loses the zone.
    #[test]
    fn a_fraction_and_an_offset_survive_each_other() {
        let utc = parse_time("2026-08-19T12:00:00.123456789Z", NOW).unwrap();
        for s in [
            "2026-08-19T14:00:00.123456789+02:00",
            "2026-08-19T04:00:00.123456789-08:00",
            "2026-08-19T14:00:00.123456789+0200",
        ] {
            assert_eq!(parse_time(s, NOW).unwrap(), utc, "{s:?}");
        }
        // Still to the nanosecond, and still dropping what is finer.
        assert_eq!(utc % 1_000_000_000, 123_456_789);
        assert_eq!(
            parse_time("2026-08-19T14:00:00.1234567891+02:00", NOW).unwrap(),
            utc
        );
    }

    /// Each of these must fail instead of silently resolving as a different
    /// window.
    #[test]
    fn a_tail_that_is_not_a_zone_offset_is_refused() {
        for s in [
            "2026-08-19T12:00:00+25:00",    // no such hour
            "2026-08-19T12:00:00-25:00",    // nor westward
            "2026-08-19T12:00:00+02:60",    // no such minute
            "2026-08-19T12:00:00+2:00",     // one digit of hour
            "2026-08-19T12:00:00+02",       // an hour with no minute
            "2026-08-19T12:00:00+02:00:00", // seconds in an offset
            "2026-08-19T12:00:00Zulu",
            "2026-08-19T12:00:00 UTC",
            "2026-08-19T12:00:00 utter nonsense",
            "2026-08-19T12:00:00.123 utter nonsense",
            "2026-08-19T12:00:00.+02:00", // a point with no digits
        ] {
            assert!(parse_time(s, NOW).is_err(), "{s:?} must not parse");
        }
    }

    /// The first two would panic if the six numbers were parsed with
    /// `parse::<i64>` alone: a sign makes `2026--8-19` read as month -8,
    /// which casts to a huge u32 and overflows in `days_from_civil`.
    #[test]
    fn a_date_that_is_not_a_date_is_refused() {
        for s in [
            "2026--8-19T12:00:00Z", // panicked: month read as -8
            "2026-08--9T12:00:00Z", // panicked: day read as -9
            "2026-13-01T12:00:00Z",
            "2026-00-01T12:00:00Z",
            "2026-02-31T12:00:00Z", // silently became the 3rd of March
            "2026-02-29T12:00:00Z", // 2026 is not a leap year
            "2026-08-19T24:00:00Z",
            "2026-08-19T12:60:00Z",
            "2026-08-19T12:00:61Z",
            "2026-0x-19T12:00:00Z",
        ] {
            assert!(parse_time(s, NOW).is_err(), "{s:?} must not parse");
        }
        // Still valid: a leap day, a leap second, and a space instead of `T`.
        for s in [
            "2024-02-29T12:00:00Z",
            "2026-12-31T23:59:60Z",
            "2026-08-19 12:00:00Z",
        ] {
            assert!(parse_time(s, NOW).is_ok(), "{s:?} must still parse");
        }
    }

    /// `format_time` always renders UTC with an explicit `Z`, so any instant
    /// on a millisecond boundary round-trips exactly.
    #[test]
    fn a_printed_timestamp_reads_back_as_the_instant_it_printed() {
        for ns in [
            0u64,
            1_000_000,
            NOW,
            1_700_000_000_123_000_000,
            2_500_000_000_999_000_000,
        ] {
            let printed = format_time(ns);
            assert_eq!(parse_time(&printed, NOW).unwrap(), ns, "{printed}");
        }
    }

    #[test]
    fn an_inverted_window_is_refused_rather_than_returning_nothing() {
        let e = window("2026-08-19T12:00:00Z", Some("2026-08-19T11:00:00Z"), 0, NOW)
            .expect_err("an inverted window must not resolve");
        assert!(format!("{e:#}").contains("before"), "{e:#}");
    }

    #[test]
    fn an_absent_until_takes_the_default_it_was_given() {
        let w = window("1h", None, u64::MAX, NOW).unwrap();
        assert_eq!(w.until, u64::MAX);
        let w = window("1h", None, NOW, NOW).unwrap();
        assert_eq!(w.until, NOW);
    }

    /// Whatever width is picked, printing it and reading it back gives the
    /// same number.
    #[test]
    fn a_width_survives_being_printed_and_read_back() {
        for ns in [
            1_000_000_000u64,
            30_000_000_000,
            3_600_000_000_000,
            86_400_000_000_000,
        ] {
            assert_eq!(parse_duration(&format_duration(ns)).unwrap(), ns);
        }
    }

    #[test]
    fn a_bucket_width_needs_a_unit_and_must_be_positive() {
        assert_eq!(parse_duration("30s").unwrap(), 30_000_000_000);
        assert_eq!(parse_duration("1h").unwrap(), 3_600_000_000_000);
        assert!(parse_duration("30").is_err(), "no unit");
        assert!(parse_duration("0s").is_err(), "zero width");
        assert!(parse_duration("99999999999999d").is_err(), "overflow");
    }
}
