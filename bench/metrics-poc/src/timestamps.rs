//! What a timestamp costs, and how much of that the layout decides.
//!
//! In time-major order, every series scraped in one pass shares a single
//! timestamp, so N series cost one timestamp. In series-major order each
//! series carries its own stream, so the same instant is recorded N times, but
//! consecutive points of one series are adjacent, the only arrangement where
//! delta-of-delta can hit its one-bit case.
//!
//! `encode_dod` and `choose_ts_unit` are imported through the codec's
//! `internals` feature, not reimplemented.

use crate::zcost::{zcost, LEVEL};
use logpress_codec::block::{choose_ts_unit, encode_dod};

pub struct TsResult {
    pub name: &'static str,
    pub stored_bytes: usize,
    /// Points the stream covers.
    #[allow(dead_code)]
    pub points: usize,
    /// Implicit variants only: points not on the grid, carried as exceptions.
    pub off_grid: usize,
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

fn abs_u64(ts: &[u64]) -> Vec<u8> {
    let mut o = Vec::with_capacity(ts.len() * 8);
    for &t in ts {
        o.extend_from_slice(&t.to_le_bytes());
    }
    o
}

fn delta_varint(ts: &[u64]) -> Vec<u8> {
    let mut o = Vec::with_capacity(ts.len() * 2);
    let mut prev = 0i64;
    for &t in ts {
        put_svarint(&mut o, t as i64 - prev);
        prev = t as i64;
    }
    o
}

/// The real block timestamp codec, at the scale the real block would pick.
fn dod(ts: &[u64]) -> Vec<u8> {
    if ts.is_empty() {
        return Vec::new();
    }
    let unit = choose_ts_unit(ts);
    let div = 10u64.pow(unit as u32);
    let scaled: Vec<u64> = ts.iter().map(|&t| t / div).collect();
    encode_dod(&scaled)
}

/// Timestamps implied by a start and a step: the points carry nothing.
///
/// Anything not on the grid is carried as an `(index, delta)` exception, so the
/// encoding stays lossless. The exception rate is reported, not assumed away.
fn implicit(ts: &[u64]) -> (Vec<u8>, usize) {
    if ts.len() < 2 {
        return (Vec::new(), 0);
    }
    // Median gap: survives a few missed scrapes that would drag a mean.
    let mut gaps: Vec<i64> = ts.windows(2).map(|w| w[1] as i64 - w[0] as i64).collect();
    gaps.sort_unstable();
    let step = gaps[gaps.len() / 2].max(1);

    let mut o = Vec::new();
    o.extend_from_slice(&ts[0].to_le_bytes());
    put_uvarint(&mut o, step as u64);
    let mut exceptions = Vec::new();
    for (i, &t) in ts.iter().enumerate() {
        let want = ts[0] as i64 + step * i as i64;
        let d = t as i64 - want;
        if d != 0 {
            exceptions.push((i, d));
        }
    }
    put_uvarint(&mut o, exceptions.len() as u64);
    let mut prev_i = 0usize;
    for (i, d) in &exceptions {
        put_uvarint(&mut o, (i - prev_i) as u64);
        put_svarint(&mut o, *d);
        prev_i = *i;
    }
    (o, exceptions.len())
}

fn measure(name: &'static str, body: Vec<u8>, points: usize, off_grid: usize) -> TsResult {
    TsResult { name, stored_bytes: zcost(&body, LEVEL), points, off_grid }
}

/// All timestamp variants over one stream of timestamps.
pub fn measure_stream(ts_ms: &[i64]) -> Vec<TsResult> {
    // Nanoseconds, because that is what the block stores and what
    // `choose_ts_unit` is calibrated against.
    let ts: Vec<u64> = ts_ms.iter().map(|&t| (t as u64) * 1_000_000).collect();
    let n = ts.len();
    let (imp, off) = implicit(&ts);
    vec![
        measure("abs_u64", abs_u64(&ts), n, 0),
        measure("delta_varint", delta_varint(&ts), n, 0),
        measure("dod", dod(&ts), n, 0),
        measure("implicit", imp, n, off),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn implicit_is_free_on_a_clean_grid_and_honest_off_it() {
        let clean: Vec<u64> = (0..1000).map(|i| 1_700_000_000_000_000_000 + i * 15_000_000_000).collect();
        let (body, off) = implicit(&clean);
        assert_eq!(off, 0, "a perfect grid must produce no exceptions");
        assert!(body.len() < 32, "and must cost a header, not a stream: {}", body.len());

        // One late scrape is one exception, not a collapse.
        let mut jittery = clean.clone();
        jittery[500] += 40_000_000;
        let (_, off) = implicit(&jittery);
        assert_eq!(off, 1);
    }

    #[test]
    fn dod_uses_the_real_codec_and_shrinks_a_regular_stream() {
        let ts: Vec<u64> = (0..1000).map(|i| 1_700_000_000_000_000_000 + i * 15_000_000_000).collect();
        let d = dod(&ts);
        // 1000 timestamps of a fixed cadence: the second difference is zero, so
        // this is the one-bit case for all but the first two.
        assert!(d.len() < 200, "regular cadence should be near-free, got {}", d.len());
    }
}
