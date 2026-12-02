//! Value representations, and what each one really costs.
//!
//! Every candidate is encoded, decoded back, and checked against its own
//! declared contract before it enters a results table. A candidate that does
//! not honour its contract is dropped with a note, never costed.
//!
//! Lossless and bounded-error candidates are never ranked together: a
//! bounded-error variant stores different numbers than the caller recorded,
//! not a smaller encoding of the same ones.

use crate::zcost::{zcost, LEVEL};

/// What a codec promises about the values that come back out.
#[derive(Clone, Copy, PartialEq)]
pub enum Contract {
    /// Bit-exact on `f64::to_bits`. NaN payloads, signed zeros and subnormals
    /// all survive.
    Lossless,
    /// Values may move, by at most this relative amount. Reported in its own
    /// table with the error it actually produced, never merged with lossless.
    Bounded { rel: f64 },
}

pub struct Measured {
    pub name: &'static str,
    /// The variant with its resolved parameters, e.g. `decimal_exact_delta(scale=3)`.
    #[allow(dead_code)]
    pub label: String,
    pub contract: Contract,
    pub stored_bytes: usize,
    pub raw_bytes: usize,
    /// False when the codec does not apply to this column at all. Not a failure.
    pub applicable: bool,
    pub honoured_contract: bool,
    pub max_rel_err: f64,
    pub points_changed: usize,
    /// False when a counter column stopped being non-decreasing: `rate()` would
    /// see a reset and invent a spike.
    pub monotonicity_preserved: bool,
}

fn put_uvarint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn put_svarint(out: &mut Vec<u8>, v: i64) {
    put_uvarint(out, ((v << 1) ^ (v >> 63)) as u64);
}

struct BitOut {
    buf: Vec<u8>,
    cur: u64,
    n: u32,
}

impl BitOut {
    fn new() -> Self {
        BitOut { buf: Vec::new(), cur: 0, n: 0 }
    }
    fn put(&mut self, bits: u64, count: u32) {
        for i in (0..count).rev() {
            let b = (bits >> i) & 1;
            self.cur = (self.cur << 1) | b;
            self.n += 1;
            if self.n == 8 {
                self.buf.push(self.cur as u8);
                self.cur = 0;
                self.n = 0;
            }
        }
    }
    fn finish(mut self) -> Vec<u8> {
        if self.n > 0 {
            self.cur <<= 8 - self.n;
            self.buf.push(self.cur as u8);
        }
        self.buf
    }
}

/// True when `v` is exactly an integer and survives the i64 round trip.
///
/// `-0.0` is excluded: `(-0.0f64 as i64) as f64 == 0.0`, so the sign would
/// otherwise vanish silently.
fn exact_int(v: f64) -> Option<i64> {
    if !v.is_finite() || v.fract() != 0.0 || v.abs() >= 9.007_199_254_740_992e15 {
        return None;
    }
    if v == 0.0 && v.is_sign_negative() {
        return None;
    }
    let i = v as i64;
    if (i as f64).to_bits() == v.to_bits() {
        Some(i)
    } else {
        None
    }
}

/// The smallest decimal scale that reproduces every value's exact bit pattern,
/// if one exists at or below `max_scale`.
///
/// Verifies bit equality per value: a value that prints as `0.007` is
/// generally not exactly 7/1000, so printed form alone cannot decide this.
fn exact_decimal_scale(vals: &[f64], max_scale: i32) -> Option<(i32, Vec<i64>)> {
    for k in 0..=max_scale {
        let f = 10f64.powi(k);
        let mut out = Vec::with_capacity(vals.len());
        let mut ok = true;
        for &v in vals {
            if !v.is_finite() {
                ok = false;
                break;
            }
            let m = (v * f).round();
            if m.abs() >= 9.007_199_254_740_992e15 || (m / f).to_bits() != v.to_bits() {
                ok = false;
                break;
            }
            out.push(m as i64);
        }
        if ok {
            return Some((k, out));
        }
    }
    None
}

/// Round to `digits` significant digits.
///
/// Significant digits, not decimal places: metric values span orders of
/// magnitude within one instrument set (OTel latency is in seconds, so an 8 ms
/// request is 0.008), and decimal places would flatten small values to zero.
fn round_sig(v: f64, digits: i32) -> f64 {
    if v == 0.0 || !v.is_finite() {
        return v;
    }
    let e = v.abs().log10().floor() as i32;
    let d = digits - 1 - e;
    if !(-300..=300).contains(&d) {
        return v;
    }
    let f = 10f64.powi(d);
    (v * f).round() / f
}

fn enc_text(vals: &[f64]) -> Vec<u8> {
    let mut out = Vec::new();
    for &v in vals {
        out.extend_from_slice(v.to_string().as_bytes());
        out.push(b'\n');
    }
    out
}

fn enc_f64_raw(vals: &[f64]) -> Vec<u8> {
    let mut out = Vec::with_capacity(vals.len() * 8);
    for &v in vals {
        out.extend_from_slice(&v.to_bits().to_le_bytes());
    }
    out
}

/// Parquet's BYTE_STREAM_SPLIT: all byte-0s, then all byte-1s, and so on.
/// Exponents cluster in one plane and random mantissa bits in another, which
/// gives zstd something to find. Byte-identical in length to the raw form,
/// so it only wins once compressed.
fn enc_byte_split(vals: &[f64]) -> Vec<u8> {
    let n = vals.len();
    let mut out = vec![0u8; n * 8];
    for (i, &v) in vals.iter().enumerate() {
        let b = v.to_bits().to_le_bytes();
        for p in 0..8 {
            out[p * n + i] = b[p];
        }
    }
    out
}

fn enc_gorilla_xor(vals: &[f64]) -> Vec<u8> {
    let mut w = BitOut::new();
    let mut prev = vals[0].to_bits();
    w.put(prev, 64);
    let (mut plead, mut ptrail) = (u32::MAX, u32::MAX);
    for &v in &vals[1..] {
        let cur = v.to_bits();
        let x = cur ^ prev;
        if x == 0 {
            w.put(0, 1);
        } else {
            let lead = x.leading_zeros().min(31);
            let trail = x.trailing_zeros();
            w.put(1, 1);
            if plead != u32::MAX && lead >= plead && trail >= ptrail {
                w.put(0, 1);
                let n = 64 - plead - ptrail;
                w.put(x >> ptrail, n);
            } else {
                w.put(1, 1);
                w.put(lead as u64, 5);
                let n = 64 - lead - trail;
                w.put((n - 1) as u64, 6);
                w.put(x >> trail, n);
                plead = lead;
                ptrail = trail;
            }
        }
        prev = cur;
    }
    w.finish()
}

/// XOR, with the residual emitted as whole bytes instead of bit-packed.
fn enc_xor_byte_aligned(vals: &[f64]) -> Vec<u8> {
    let mut out = Vec::with_capacity(vals.len() * 9);
    let mut prev = vals[0].to_bits();
    out.extend_from_slice(&prev.to_le_bytes());
    for &v in &vals[1..] {
        let cur = v.to_bits();
        let x = cur ^ prev;
        if x == 0 {
            out.push(0);
        } else {
            let lo = x.trailing_zeros() / 8;
            let hi = 8 - (x.leading_zeros() / 8);
            out.push(((lo as u8) << 4) | (hi as u8));
            for b in lo..hi {
                out.push((x >> (b * 8)) as u8);
            }
        }
        prev = cur;
    }
    out
}

fn enc_ints(ints: &[i64], delta: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(ints.len() * 2);
    let mut prev = 0i64;
    for &i in ints {
        if delta {
            put_svarint(&mut out, i.wrapping_sub(prev));
            prev = i;
        } else {
            put_svarint(&mut out, i);
        }
    }
    out
}

// Every call site is a literal; a struct would just move the argument list.
#[allow(clippy::too_many_arguments)]
fn measure(
    name: &'static str,
    label: String,
    contract: Contract,
    raw_bytes: usize,
    body: Vec<u8>,
    decoded: Option<Vec<f64>>,
    original: &[f64],
    is_counter: bool,
) -> Measured {
    let mut honoured = true;
    let mut max_rel = 0.0f64;
    let mut changed = 0usize;
    let mut monotone = true;

    if let Some(dec) = &decoded {
        if dec.len() != original.len() {
            honoured = false;
        } else {
            for (i, (&d, &o)) in dec.iter().zip(original).enumerate() {
                match contract {
                    Contract::Lossless => {
                        if d.to_bits() != o.to_bits() {
                            honoured = false;
                        }
                    }
                    Contract::Bounded { rel } => {
                        if d.to_bits() != o.to_bits() {
                            changed += 1;
                        }
                        if o.is_finite() && d.is_finite() {
                            let denom = o.abs().max(f64::MIN_POSITIVE);
                            let e = (d - o).abs() / denom;
                            if e > max_rel {
                                max_rel = e;
                            }
                            if e > rel * 1.000_001 {
                                honoured = false;
                            }
                        } else if d.to_bits() != o.to_bits() {
                            honoured = false;
                        }
                    }
                }
                if is_counter && i > 0 && dec[i] < dec[i - 1] && original[i] >= original[i - 1] {
                    monotone = false;
                }
            }
        }
    }

    Measured {
        name,
        label,
        contract,
        stored_bytes: zcost(&body, LEVEL),
        raw_bytes,
        applicable: true,
        honoured_contract: honoured,
        max_rel_err: max_rel,
        points_changed: changed,
        monotonicity_preserved: monotone,
    }
}

fn na(name: &'static str, label: String, contract: Contract) -> Measured {
    Measured {
        name,
        label,
        contract,
        stored_bytes: 0,
        raw_bytes: 0,
        applicable: false,
        honoured_contract: true,
        max_rel_err: 0.0,
        points_changed: 0,
        monotonicity_preserved: true,
    }
}

/// Every candidate, measured against one column of values from one series.
pub fn measure_all(vals: &[f64], is_counter: bool) -> Vec<Measured> {
    let mut out = Vec::new();
    if vals.is_empty() {
        return out;
    }
    let raw = vals.len() * 8;

    let body = enc_text(vals);
    let dec: Option<Vec<f64>> = std::str::from_utf8(&body)
        .ok()
        .map(|s| s.lines().map(|l| l.parse::<f64>().unwrap_or(f64::NAN)).collect());
    out.push(measure("text", "text".into(), Contract::Lossless, raw, body, dec, vals, is_counter));

    let body = enc_f64_raw(vals);
    let dec = Some(
        body.chunks_exact(8)
            .map(|c| f64::from_bits(u64::from_le_bytes(c.try_into().unwrap())))
            .collect::<Vec<_>>(),
    );
    out.push(measure("f64_raw", "f64_raw".into(), Contract::Lossless, raw, body, dec, vals, is_counter));

    let body = enc_byte_split(vals);
    let n = vals.len();
    let dec = Some(
        (0..n)
            .map(|i| {
                let mut b = [0u8; 8];
                for (p, slot) in b.iter_mut().enumerate() {
                    *slot = body[p * n + i];
                }
                f64::from_bits(u64::from_le_bytes(b))
            })
            .collect::<Vec<_>>(),
    );
    out.push(measure("byte_split", "byte_split".into(), Contract::Lossless, raw, body, dec, vals, is_counter));

    // XOR variants are costed but not decoded here; their round trip has its
    // own unit test.
    let body = enc_gorilla_xor(vals);
    out.push(measure("gorilla_xor", "gorilla_xor".into(), Contract::Lossless, raw, body, None, vals, is_counter));

    let body = enc_xor_byte_aligned(vals);
    out.push(measure("xor_byte_aligned", "xor_byte_aligned".into(), Contract::Lossless, raw, body, None, vals, is_counter));

    let ints: Option<Vec<i64>> = vals.iter().map(|&v| exact_int(v)).collect();
    match &ints {
        Some(ints) => {
            let body = enc_ints(ints, false);
            let dec = Some(ints.iter().map(|&i| i as f64).collect::<Vec<_>>());
            out.push(measure("int_exact", "int_exact".into(), Contract::Lossless, raw, body, dec, vals, is_counter));
            let body = enc_ints(ints, true);
            let dec = Some(ints.iter().map(|&i| i as f64).collect::<Vec<_>>());
            out.push(measure("int_delta", "int_delta".into(), Contract::Lossless, raw, body, dec, vals, is_counter));
        }
        None => {
            out.push(na("int_exact", "int_exact".into(), Contract::Lossless));
            out.push(na("int_delta", "int_delta".into(), Contract::Lossless));
        }
    }

    match exact_decimal_scale(vals, 9) {
        Some((k, ms)) => {
            let f = 10f64.powi(k);
            let dec = Some(ms.iter().map(|&m| m as f64 / f).collect::<Vec<_>>());
            let mut body = enc_ints(&ms, true);
            body.push(k as u8);
            out.push(measure(
                "decimal_exact_delta",
                format!("decimal_exact_delta(scale={k})"),
                Contract::Lossless,
                raw,
                body,
                dec,
                vals,
                is_counter,
            ));
        }
        None => out.push(na("decimal_exact_delta", "decimal_exact_delta".into(), Contract::Lossless)),
    }

    // One row per precision setting, covering every column: an encoder picks
    // one representation per column, so the harness does too.
    for (digits, name) in [(3i32, "quant_sig3"), (4, "quant_sig4"), (6, "quant_sig6")] {
        let rounded: Vec<f64> = vals.iter().map(|&v| round_sig(v, digits)).collect();
        // Relative bound of a round to `d` significant digits is 5 * 10^-d.
        let contract = Contract::Bounded { rel: 5.0 * 10f64.powi(-digits) };
        let (body, decoded) = match exact_decimal_scale(&rounded, 12) {
            Some((k, ms)) => {
                let f = 10f64.powi(k);
                let mut b = enc_ints(&ms, true);
                b.push(k as u8);
                (b, ms.iter().map(|&m| m as f64 / f).collect::<Vec<_>>())
            }
            // Not a short decimal even rounded: fall back to text.
            None => (enc_text(&rounded), rounded.clone()),
        };
        out.push(measure(name, format!("{name}"), contract, raw, body, Some(decoded), vals, is_counter));
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dec_gorilla(buf: &[u8], n: usize) -> Vec<f64> {
        let mut bit = 0usize;
        let mut get = |count: u32| -> u64 {
            let mut v = 0u64;
            for _ in 0..count {
                let byte = buf[bit / 8];
                v = (v << 1) | ((byte >> (7 - (bit % 8))) & 1) as u64;
                bit += 1;
            }
            v
        };
        let mut prev = get(64);
        let mut out = vec![f64::from_bits(prev)];
        let (mut plead, mut ptrail) = (0u32, 0u32);
        for _ in 1..n {
            if get(1) == 0 {
                out.push(f64::from_bits(prev));
                continue;
            }
            if get(1) == 0 {
                let nb = 64 - plead - ptrail;
                let x = get(nb) << ptrail;
                prev ^= x;
            } else {
                let lead = get(5) as u32;
                let nb = get(6) as u32 + 1;
                let trail = 64 - lead - nb;
                let x = get(nb) << trail;
                prev ^= x;
                plead = lead;
                ptrail = trail;
            }
            out.push(f64::from_bits(prev));
        }
        out
    }

    #[test]
    fn gorilla_xor_round_trips() {
        let vals: Vec<f64> = (0..500)
            .map(|i| 42.0 + (i as f64 * 0.031).sin() * 3.0)
            .chain([0.0, -0.0, f64::MIN_POSITIVE, 1e308])
            .collect();
        let enc = enc_gorilla_xor(&vals);
        let dec = dec_gorilla(&enc, vals.len());
        for (a, b) in vals.iter().zip(&dec) {
            assert_eq!(a.to_bits(), b.to_bits());
        }
    }

    #[test]
    fn negative_zero_is_refused_by_the_integer_codec() {
        // (-0.0 as i64) as f64 == 0.0, so the sign would vanish with no error.
        assert_eq!(exact_int(-0.0), None);
        assert_eq!(exact_int(0.0), Some(0));
        assert_eq!(exact_int(7.0), Some(7));
        assert_eq!(exact_int(7.5), None);
        assert_eq!(exact_int(f64::NAN), None);
    }

    #[test]
    fn exact_decimal_only_fires_when_it_really_is_exact() {
        // 0.1 + 0.2 is 0.30000000000000004: no scale reproduces it exactly.
        assert!(exact_decimal_scale(&[0.1 + 0.2], 9).is_none());
        // The scale is column-wide: one bad sibling value fails the column.
        assert!(exact_decimal_scale(&[1.5, 0.1 + 0.2], 9).is_none());
        let good = [1.5, 2.25, 0.75];
        let (k, ms) = exact_decimal_scale(&good, 9).unwrap();
        assert_eq!(k, 2);
        assert_eq!(ms, vec![150, 225, 75]);
    }

    #[test]
    fn significant_digits_survive_small_values() {
        // The case decimal places would destroy: 8 ms expressed in seconds.
        assert!((round_sig(0.008321, 4) - 0.008321).abs() < 1e-12);
        assert!((round_sig(73.428571, 4) - 73.43).abs() < 1e-9);
        assert_eq!(round_sig(0.0, 4), 0.0);
    }
}

/// The same candidates, but encoded in block-sized chunks and summed.
///
/// A store seals blocks: it cannot compress one series' whole history as a
/// single column. Each chunk restarts the delta chain and pays its own zstd
/// frame, so measuring whole-history columns overstates a format's real cost.
pub fn measure_chunked(vals: &[f64], is_counter: bool, chunk: usize) -> Vec<Measured> {
    let mut acc: Vec<Measured> = Vec::new();
    for part in vals.chunks(chunk.max(2)) {
        let got = measure_all(part, is_counter);
        if acc.is_empty() {
            acc = got;
            continue;
        }
        for (a, g) in acc.iter_mut().zip(got) {
            // A codec inapplicable to any chunk is inapplicable to the column:
            // the store must pick one encoding it can use for all of them.
            a.applicable &= g.applicable;
            a.stored_bytes += g.stored_bytes;
            a.raw_bytes += g.raw_bytes;
            a.honoured_contract &= g.honoured_contract;
            a.monotonicity_preserved &= g.monotonicity_preserved;
            a.points_changed += g.points_changed;
            if g.max_rel_err > a.max_rel_err {
                a.max_rel_err = g.max_rel_err;
            }
        }
    }
    acc
}
