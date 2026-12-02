//! Numbers and lists of numbers as the text a column holds, and back.

use super::*;

/// Beyond this many characters, the plain decimal form of an `f64` is
/// replaced by its exponent form, which round-trips identically.
///
/// Rust prints `1e300` as 301 digits and `5e-324` as 324; `{:e}` is exact,
/// short, and parses back to the same bits.
pub(super) const PLAIN_DECIMAL_MAX: usize = 24;

/// The row's number, as the text that becomes the template's variable.
pub(super) fn number_text(n: &Num) -> String {
    match n {
        Num::Int(i) => i.to_string(),
        Num::Count(c) => c.to_string(),
        Num::Double(d) => double_text(*d),
    }
}

/// An `f64` as text that parses back to the same 64 bits.
///
/// * A NaN with a payload keeps it: `f64::to_string` prints every NaN as
///   `NaN`, which would lose a Prometheus staleness marker's payload.
/// * A plain decimal longer than [`PLAIN_DECIMAL_MAX`] becomes its exponent
///   form.
///
/// Carries no mark of being floating point; that is `K_DOUBLE`'s job.
pub(super) fn double_text(d: f64) -> String {
    if d.is_nan() {
        let bits = d.to_bits();
        return if bits == f64::NAN.to_bits() {
            "NaN".to_string()
        } else {
            format!("NaN:{bits:016x}")
        };
    }
    if d.is_infinite() {
        return if d > 0.0 { "inf".into() } else { "-inf".into() };
    }
    let s = d.to_string();
    if s.len() > PLAIN_DECIMAL_MAX {
        return format!("{d:e}");
    }
    s
}

/// The inverse of `double_text`.
///
/// Never tries an integer parse first: `"-0"` is a valid `i64` and a valid
/// `f64`, and only the second keeps the sign.
pub(super) fn parse_double(text: &str) -> f64 {
    if let Some(hex) = text.strip_prefix("NaN:") {
        if let Ok(bits) = u64::from_str_radix(hex, 16) {
            return f64::from_bits(bits);
        }
    }
    text.parse::<f64>().unwrap_or(f64::NAN)
}

pub(super) fn join_doubles(vals: &[f64]) -> String {
    vals.iter()
        .map(|v| double_text(*v))
        .collect::<Vec<_>>()
        .join(",")
}

pub(super) fn join_u64(vals: &[u64]) -> String {
    vals.iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

pub(super) fn split_doubles(text: &str) -> Vec<f64> {
    if text.is_empty() {
        return Vec::new();
    }
    text.split(',').map(parse_double).collect()
}

pub(super) fn split_u64(text: &str) -> Vec<u64> {
    if text.is_empty() {
        return Vec::new();
    }
    text.split(',')
        .map(|v| v.parse::<u64>().unwrap_or(0))
        .collect()
}

pub(super) fn buckets_text(offset: i32, counts: &[u64]) -> String {
    format!("{offset}:{}", join_u64(counts))
}

pub(super) fn parse_buckets(
    text: &str,
) -> metrics_proto::exponential_histogram_data_point::Buckets {
    let (off, counts) = text.split_once(':').unwrap_or((text, ""));
    metrics_proto::exponential_histogram_data_point::Buckets {
        offset: off.parse().unwrap_or(0),
        bucket_counts: split_u64(counts),
    }
}

pub(super) fn quantiles_text(qs: &[(f64, f64)]) -> String {
    qs.iter()
        .map(|(q, v)| format!("{}={}", double_text(*q), double_text(*v)))
        .collect::<Vec<_>>()
        .join(",")
}

pub(super) fn parse_quantiles(
    text: &str,
) -> Vec<metrics_proto::summary_data_point::ValueAtQuantile> {
    if text.is_empty() {
        return Vec::new();
    }
    text.split(',')
        .filter_map(|part| {
            let (q, v) = part.split_once('=')?;
            Some(metrics_proto::summary_data_point::ValueAtQuantile {
                quantile: parse_double(q),
                value: parse_double(v),
            })
        })
        .collect()
}

pub(super) fn kvlist(values: Vec<KeyValue>) -> AttrValue {
    AttrValue::Other(
        AnyValue {
            value: Some(any_value::Value::KvlistValue(KeyValueList { values })),
        }
        .encode_to_vec(),
    )
}

/// Exemplars, each length-prefixed so the list survives in one opaque field.
///
/// The same framing `encode_blobs` uses in the codec, written out here because
/// there is no OTLP message whose only field is a repeated `Exemplar` and
/// inventing one would put a second definition of the wire format in the tree.
pub(super) fn pack_exemplars(exemplars: &[metrics_proto::Exemplar]) -> Vec<u8> {
    let mut out = Vec::new();
    for e in exemplars {
        let body = e.encode_to_vec();
        let mut n = body.len() as u64;
        while n >= 0x80 {
            out.push((n as u8) | 0x80);
            n >>= 7;
        }
        out.push(n as u8);
        out.extend_from_slice(&body);
    }
    out
}

pub(super) fn unpack_exemplars(bytes: &[u8]) -> Vec<metrics_proto::Exemplar> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        let mut len = 0u64;
        let mut shift = 0u32;
        loop {
            let Some(&b) = bytes.get(i) else { return out };
            i += 1;
            len |= u64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                break;
            }
            shift += 7;
            if shift > 63 {
                return out;
            }
        }
        let end = i.saturating_add(len as usize);
        let Some(body) = bytes.get(i..end) else {
            return out;
        };
        i = end;
        match metrics_proto::Exemplar::decode(body) {
            Ok(e) => out.push(e),
            // A corrupt store reads back the exemplars it can, not none of
            // them, and never stops the process.
            Err(_) => return out,
        }
    }
    out
}
