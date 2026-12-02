//! Canonical typed encodings for variable text.
//!
//! Every function here obeys one rule: **a value is only accepted for a typed
//! encoding when re-rendering it reproduces the original text byte for byte.**
//! `007` is not an integer, `1.50` is a decimal with scale 2 (not the float
//! 1.5), and a mixed-case UUID is just a string.
//!
//! That rule is what lets the column encoder be aggressive without risking
//! losslessness: a wrong guess costs ratio, never bytes. It also means none of
//! this needs floating point: decimals are parsed as scaled integers, so
//! there is no rounding to reason about.

/// Largest decimal scale accepted, keeping `scaled` inside `i64`.
pub const MAX_DECIMAL_SCALE: u8 = 9;

/// Duration suffixes recognised, longest first so `ms` beats `s`.
pub const DURATION_UNITS: &[&str] = &["ns", "\u{b5}s", "us", "ms", "s", "m", "h"];

/// True when `s` is the canonical decimal rendering of some `i64`.
#[inline]
fn is_canonical_int_text(s: &str) -> bool {
    let b = s.as_bytes();
    let (neg, d) = match b.first() {
        Some(b'-') => (true, &b[1..]),
        Some(_) => (false, b),
        None => return false,
    };
    if d.is_empty() || !d.iter().all(u8::is_ascii_digit) {
        return false;
    }
    // No leading zeros ("007"), and no negative zero ("-0").
    if d.len() > 1 && d[0] == b'0' {
        return false;
    }
    if neg && d == b"0" {
        return false;
    }
    true
}

/// `Some(v)` iff `v.to_string() == s`.
#[inline]
pub fn canon_int(s: &str) -> Option<i64> {
    if !is_canonical_int_text(s) {
        return None;
    }
    s.parse::<i64>().ok()
}

/// Parse a fixed-point decimal exactly, as `(scaled, scale)` where the value is
/// `scaled / 10^scale`. Requires a decimal point, rejects exponents, leading
/// zeros, a leading `+`, and negative zero.
pub fn canon_decimal(s: &str) -> Option<(i64, u8)> {
    let (neg, rest) = match s.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, s),
    };
    let (int_part, frac_part) = rest.split_once('.')?;
    if int_part.is_empty() || frac_part.is_empty() {
        return None;
    }
    if !int_part.bytes().all(|c| c.is_ascii_digit())
        || !frac_part.bytes().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    if int_part.len() > 1 && int_part.as_bytes()[0] == b'0' {
        return None;
    }
    let scale = frac_part.len();
    if scale > MAX_DECIMAL_SCALE as usize {
        return None;
    }
    let digits = format!("{int_part}{frac_part}");
    let mag: i64 = digits.parse().ok()?;
    // "-0.00" would render as "0.00": the sign cannot survive, so reject it.
    if neg && mag == 0 {
        return None;
    }
    let scaled = if neg { mag.checked_neg()? } else { mag };
    Some((scaled, scale as u8))
}

/// Inverse of [`canon_decimal`].
pub fn render_decimal(scaled: i64, scale: u8) -> String {
    if scale == 0 {
        return scaled.to_string();
    }
    let neg = scaled < 0;
    let mag = scaled.unsigned_abs();
    let div = 10u64.pow(scale as u32);
    let int = mag / div;
    let frac = mag % div;
    let sign = if neg { "-" } else { "" };
    format!("{sign}{int}.{frac:0width$}", width = scale as usize)
}

/// Only exact lowercase `true`/`false`; anything else is a string.
#[inline]
pub fn canon_bool(s: &str) -> Option<bool> {
    match s {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

/// `Some((bytes, uppercase))` for a hyphenated UUID of uniform case.
pub fn canon_uuid(s: &str) -> Option<([u8; 16], bool)> {
    let b = s.as_bytes();
    if b.len() != 36 {
        return None;
    }
    for (i, &c) in b.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if c != b'-' {
                return None;
            }
        } else if !c.is_ascii_hexdigit() {
            return None;
        }
    }
    let letters: Vec<u8> = b
        .iter()
        .copied()
        .filter(|c| c.is_ascii_alphabetic())
        .collect();
    let upper = letters.iter().all(u8::is_ascii_uppercase);
    let lower = letters.iter().all(u8::is_ascii_lowercase);
    // Mixed case cannot be reproduced from a single flag.
    if !upper && !lower {
        return None;
    }
    let mut out = [0u8; 16];
    let mut n = 0;
    let mut hi: Option<u8> = None;
    for (i, &c) in b.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            continue;
        }
        let v = (c as char).to_digit(16)? as u8;
        match hi {
            None => hi = Some(v),
            Some(h) => {
                out[n] = (h << 4) | v;
                n += 1;
                hi = None;
            }
        }
    }
    // `letters.is_empty()` means an all-digit UUID; call it lowercase so the
    // flag is deterministic.
    Some((out, upper && !letters.is_empty()))
}

/// Inverse of [`canon_uuid`].
pub fn render_uuid(b: &[u8; 16], upper: bool) -> String {
    let mut s = String::with_capacity(36);
    for (i, byte) in b.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            s.push('-');
        }
        if upper {
            s.push_str(&format!("{byte:02X}"));
        } else {
            s.push_str(&format!("{byte:02x}"));
        }
    }
    s
}

/// Dotted-quad IPv4 with canonical octets (no leading zeros).
pub fn canon_ipv4(s: &str) -> Option<[u8; 4]> {
    let mut out = [0u8; 4];
    let mut n = 0;
    for part in s.split('.') {
        if n == 4 || !is_canonical_int_text(part) || part.starts_with('-') {
            return None;
        }
        out[n] = part.parse::<u8>().ok()?;
        n += 1;
    }
    if n != 4 {
        return None;
    }
    Some(out)
}

/// Inverse of [`canon_ipv4`].
pub fn render_ipv4(b: &[u8; 4]) -> String {
    format!("{}.{}.{}.{}", b[0], b[1], b[2], b[3])
}

/// Split a duration literal into its canonical integer magnitude and unit.
pub fn canon_duration(s: &str) -> Option<(i64, &'static str)> {
    for unit in DURATION_UNITS {
        if let Some(num) = s.strip_suffix(unit) {
            // "5s" splits, but "5ms" must not be read as "5m" + "s"; the
            // longest-first ordering of DURATION_UNITS guarantees that.
            if let Some(v) = canon_int(num) {
                return Some((v, unit));
            }
            return None;
        }
    }
    None
}

/// Inverse of [`canon_duration`].
pub fn render_duration(v: i64, unit: &str) -> String {
    format!("{v}{unit}")
}

/// Even-length, uniform-case hex text as its raw bytes. Halves trace ids,
/// request ids, and checksums, which are pure entropy as text but exactly
/// half as many bytes decoded.
pub fn canon_hex(s: &str) -> Option<(Vec<u8>, bool)> {
    let b = s.as_bytes();
    if b.len() < 2 || !b.len().is_multiple_of(2) || !b.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    let letters: Vec<u8> = b.iter().copied().filter(u8::is_ascii_alphabetic).collect();
    let upper = letters.iter().all(u8::is_ascii_uppercase);
    let lower = letters.iter().all(u8::is_ascii_lowercase);
    if !upper && !lower {
        return None;
    }
    let mut out = Vec::with_capacity(b.len() / 2);
    for ch in b.chunks(2) {
        let hi = (ch[0] as char).to_digit(16)? as u8;
        let lo = (ch[1] as char).to_digit(16)? as u8;
        out.push((hi << 4) | lo);
    }
    Some((out, upper && !letters.is_empty()))
}

/// Inverse of [`canon_hex`].
pub fn render_hex(b: &[u8], upper: bool) -> String {
    let mut s = String::with_capacity(b.len() * 2);
    for byte in b {
        if upper {
            s.push_str(&format!("{byte:02X}"));
        } else {
            s.push_str(&format!("{byte:02x}"));
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn int_rejects_non_canonical() {
        assert_eq!(canon_int("0"), Some(0));
        assert_eq!(canon_int("-42"), Some(-42));
        assert_eq!(canon_int("9223372036854775807"), Some(i64::MAX));
        for s in [
            "007", "+7", "-0", "1_000", "", "-", "1.0", " 7", "7 ", "0x10",
        ] {
            assert_eq!(canon_int(s), None, "{s:?} must not be canonical");
        }
    }

    #[test]
    fn int_round_trips_exactly() {
        for s in ["0", "1", "-1", "1000", "-9223372036854775808"] {
            let v = canon_int(s).unwrap();
            assert_eq!(v.to_string(), s);
        }
    }

    #[test]
    fn decimal_preserves_trailing_zeros() {
        let (v, sc) = canon_decimal("1.50").unwrap();
        assert_eq!((v, sc), (150, 2));
        assert_eq!(render_decimal(v, sc), "1.50", "trailing zero must survive");
        for s in ["0.75", "-0.5", "3.14159", "10.001", "-12.30"] {
            let (v, sc) = canon_decimal(s).unwrap();
            assert_eq!(render_decimal(v, sc), s);
        }
    }

    #[test]
    fn decimal_rejects_unrepresentable() {
        for s in [
            "1",
            "1.",
            ".5",
            "01.5",
            "+1.5",
            "1e10",
            "1.2.3",
            "-0.0",
            "1.0000000000",
        ] {
            assert_eq!(canon_decimal(s), None, "{s:?} must not be canonical");
        }
    }

    #[test]
    fn uuid_round_trips_both_cases() {
        let lower = "550e8400-e29b-41d4-a716-446655440000";
        let (b, up) = canon_uuid(lower).unwrap();
        assert!(!up);
        assert_eq!(render_uuid(&b, up), lower);

        let upper = "550E8400-E29B-41D4-A716-446655440000";
        let (b, up) = canon_uuid(upper).unwrap();
        assert!(up);
        assert_eq!(render_uuid(&b, up), upper);
    }

    #[test]
    fn uuid_rejects_mixed_case_and_malformed() {
        assert_eq!(canon_uuid("550E8400-e29b-41d4-a716-446655440000"), None);
        assert_eq!(canon_uuid("550e8400e29b41d4a716446655440000"), None);
        assert_eq!(canon_uuid("550e8400-e29b-41d4-a716-44665544000"), None);
    }

    #[test]
    fn ipv4_rejects_leading_zeros() {
        assert_eq!(canon_ipv4("10.0.0.1"), Some([10, 0, 0, 1]));
        assert_eq!(render_ipv4(&[255, 255, 255, 0]), "255.255.255.0");
        for s in [
            "010.0.0.1",
            "10.0.0",
            "10.0.0.256",
            "10.0.0.1.2",
            "10.0.0.-1",
        ] {
            assert_eq!(canon_ipv4(s), None, "{s:?} must not be canonical");
        }
    }

    #[test]
    fn hex_halves_and_round_trips() {
        let t = "c9f1a5d133b4751f21f8c334952c42b8";
        let (b, up) = canon_hex(t).unwrap();
        assert_eq!(b.len(), 16, "32 hex chars must become 16 bytes");
        assert!(!up);
        assert_eq!(render_hex(&b, up), t);

        let u = "DEADBEEF";
        let (b, up) = canon_hex(u).unwrap();
        assert!(up);
        assert_eq!(render_hex(&b, up), u);
    }

    #[test]
    fn hex_rejects_unrepresentable() {
        for s in ["abc", "DeadBeef", "0xdeadbeef", "zz", "", "12345"] {
            assert_eq!(canon_hex(s), None, "{s:?} must not be canonical hex");
        }
    }

    #[test]
    fn duration_units_are_longest_first() {
        assert_eq!(canon_duration("25ms"), Some((25, "ms")));
        assert_eq!(canon_duration("5s"), Some((5, "s")));
        assert_eq!(canon_duration("100ns"), Some((100, "ns")));
        assert_eq!(canon_duration("7\u{b5}s"), Some((7, "\u{b5}s")));
        for (v, u) in [(25, "ms"), (5, "s"), (100, "ns")] {
            assert_eq!(canon_duration(&render_duration(v, u)), Some((v, u)));
        }
        assert_eq!(canon_duration("1.5s"), None, "non-integer magnitude");
        assert_eq!(canon_duration("abc"), None);
    }
}
