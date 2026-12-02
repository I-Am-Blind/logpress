//! Numbers, byte counts and hex, formatted for a person to read.

use std::fmt::Write;

/// A number with thousands separators: `11351504` becomes `11,351,504`.
pub fn commas(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// `3 blocks`, `1 block` -- the count with separators and the noun agreeing.
pub fn plural(n: usize, what: &str) -> String {
    format!(
        "{} {what}{}",
        commas(n as u64),
        if n == 1 { "" } else { "s" }
    )
}

/// Bytes as MiB, the unit every size in a report is quoted in.
pub fn as_mib(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

/// A byte count at the scale a person reads it at: `76.1 GiB`, `4.0 KiB`.
///
/// Keeps KiB precision at the low end instead of rounding small sizes to "0 MiB".
pub fn byte_size(n: u64) -> String {
    const KIB: f64 = 1024.0;
    let f = n as f64;
    match n {
        n if n >= 1 << 30 => format!("{:.1} GiB", f / (KIB * KIB * KIB)),
        n if n >= 1 << 20 => format!("{:.1} MiB", f / (KIB * KIB)),
        n if n >= 1 << 10 => format!("{:.1} KiB", f / KIB),
        n => format!("{n} bytes"),
    }
}

/// Lowercase hex, for anything a human reads.
///
/// The case matters: a hex id is compared as text, so encoding and decoding
/// must agree on it.
pub fn format_hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

/// The inverse of [`format_hex`] for a 16-byte identity, or `None` for
/// anything that is not one.
pub fn parse_hex16(s: &str) -> Option<[u8; 16]> {
    if s.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

/// Wrap on whitespace. Not worth a dependency.
pub fn textwrap(s: &str, width: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut line = String::new();
    for w in s.split_whitespace() {
        if !line.is_empty() && line.len() + 1 + w.len() > width {
            out.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(w);
    }
    if !line.is_empty() {
        out.push(line);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commas_group_from_the_right() {
        assert_eq!(commas(0), "0");
        assert_eq!(commas(999), "999");
        assert_eq!(commas(1_000), "1,000");
        assert_eq!(commas(11_351_504), "11,351,504");
        assert_eq!(commas(u64::MAX), "18,446,744,073,709,551,615");
    }

    #[test]
    fn plural_agrees_with_the_count() {
        assert_eq!(plural(0, "block"), "0 blocks");
        assert_eq!(plural(1, "block"), "1 block");
        assert_eq!(plural(2, "block"), "2 blocks");
        assert_eq!(plural(11_351_504, "row"), "11,351,504 rows");
    }

    #[test]
    fn hex_is_two_lowercase_characters_a_byte() {
        assert_eq!(format_hex(&[0x00, 0x0f, 0xa5, 0xff]), "000fa5ff");
        assert_eq!(format_hex(&[]), "");
    }

    #[test]
    fn parse_hex16_reads_back_exactly_what_format_hex_wrote() {
        let id = [
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
            0xee, 0xff,
        ];
        assert_eq!(parse_hex16(&format_hex(&id)), Some(id));
        assert_eq!(parse_hex16(""), None);
        assert_eq!(parse_hex16(&format_hex(&id)[..31]), None, "too short");
        assert_eq!(
            parse_hex16(&format!("{}0", format_hex(&id))),
            None,
            "too long"
        );
        assert_eq!(parse_hex16(&"g".repeat(32)), None, "not hex");
    }

    #[test]
    fn textwrap_breaks_between_words_and_never_inside_one() {
        assert_eq!(textwrap("", 10), Vec::<String>::new());
        assert_eq!(textwrap("one two three", 7), vec!["one two", "three"]);
        // A too-long word stays whole on its own line instead of being cut.
        assert_eq!(
            textwrap("a supercalifragilistic b", 5),
            vec!["a", "supercalifragilistic", "b"]
        );
    }

    #[test]
    fn mib_is_binary_not_decimal() {
        assert_eq!(as_mib(1024 * 1024), 1.0);
        assert_eq!(as_mib(0), 0.0);
    }

    #[test]
    fn bytes_keeps_its_precision_at_the_small_end() {
        assert_eq!(byte_size(0), "0 bytes");
        assert_eq!(byte_size(999), "999 bytes");
        assert_eq!(byte_size(4096), "4.0 KiB");
        assert_eq!(byte_size(1 << 20), "1.0 MiB");
        assert_eq!(byte_size(1 << 30), "1.0 GiB");
        assert_eq!(byte_size(81_750_294_528), "76.1 GiB");
    }
}
