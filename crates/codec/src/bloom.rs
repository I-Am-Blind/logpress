//! Fixed-size bloom filters used to prune blocks at query time.
//!
//! Layout on disk (SPEC.md 6.2): `u8 k ++ uvarint m_bits ++ ceil(m_bits/8) bytes`.
//! Bit i of the body is `byte[i/8] >> (7 - i%8)`, the same order as [`crate::bits`].

use crate::error::{CodecError, Result};
use crate::hash::fnv1a64_pair;
use crate::varint::{write_uvarint, Reader};

/// The seed of an item's second hash.
const SEED: u64 = 0x9e37_79b9_7f4a_7c15;

/// The two hashes every probe of an item is derived from: `fnv1a64(item)`, and
/// `fnv1a64_seeded(item, 0x9e37_79b9_7f4a_7c15) | 1`. Probe `i` of `k` is bit
/// `(h1 + i * h2) mod m_bits`.
///
/// A value of its own so a caller can hash an item once and keep the result:
/// deduplicating on it counts distinct items without holding their bytes, and
/// one key tests any number of filters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BloomKey {
    h1: u64,
    h2: u64,
}

impl BloomKey {
    /// The key of `item`'s bytes.
    #[inline]
    pub fn of(item: &[u8]) -> Self {
        let (h1, h2) = fnv1a64_pair(item, SEED);
        BloomKey { h1, h2: h2 | 1 }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bloom {
    k: u8,
    m_bits: u32,
    bits: Vec<u8>,
}

impl Bloom {
    /// Size a filter for `n` expected items at roughly `fp` false-positive rate.
    /// Clamped to [64, 65536] bits so block headers stay small.
    pub fn with_capacity(n: usize, fp: f64) -> Self {
        Self::with_capacity_max(n, fp, 65_536)
    }

    /// As [`Bloom::with_capacity`] but with an explicit ceiling on the filter
    /// size. Blooms are stored uncompressed alongside each block, so an
    /// oversized filter eats directly into the compression ratio it exists to
    /// serve; callers pick a ceiling proportional to what pruning is worth.
    pub fn with_capacity_max(n: usize, fp: f64, max_bits: u32) -> Self {
        let n = n.max(1) as f64;
        let ln2 = std::f64::consts::LN_2;
        let m = (-(n * fp.ln()) / (ln2 * ln2)).ceil();
        let m_bits = (m as u64).clamp(64, max_bits.max(64) as u64) as u32;
        let k = ((m_bits as f64 / n) * ln2).round().clamp(1.0, 8.0) as u8;
        Bloom {
            k,
            m_bits,
            bits: vec![0; m_bits.div_ceil(8) as usize],
        }
    }

    /// Bytes this filter occupies once encoded.
    pub fn encoded_len(&self) -> usize {
        self.bits.len() + 1 + crate::varint::uvarint_len(self.m_bits as u64)
    }

    #[inline]
    fn probes(&self, key: BloomKey) -> impl Iterator<Item = u32> {
        let BloomKey { h1, h2 } = key;
        let m = self.m_bits as u64;
        (0..self.k as u64).map(move |i| (h1.wrapping_add(h2.wrapping_mul(i)) % m) as u32)
    }

    pub fn insert(&mut self, item: &[u8]) {
        self.insert_key(BloomKey::of(item));
    }

    pub fn contains(&self, item: &[u8]) -> bool {
        self.contains_key(BloomKey::of(item))
    }

    /// [`Bloom::insert`] for an item already hashed.
    pub fn insert_key(&mut self, key: BloomKey) {
        for p in self.probes(key) {
            self.bits[(p / 8) as usize] |= 0x80 >> (p % 8);
        }
    }

    /// [`Bloom::contains`] for an item already hashed.
    pub fn contains_key(&self, key: BloomKey) -> bool {
        self.probes(key)
            .all(|p| self.bits[(p / 8) as usize] & (0x80 >> (p % 8)) != 0)
    }

    pub fn insert_u32(&mut self, v: u32) {
        self.insert(&v.to_le_bytes());
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.bits.len() + 4);
        out.push(self.k);
        write_uvarint(&mut out, self.m_bits as u64);
        out.extend_from_slice(&self.bits);
        out
    }

    pub fn decode(buf: &[u8]) -> Result<Self> {
        let mut r = Reader::new(buf);
        let k = r.u8()?;
        let m_bits = r.uvarint()? as u32;
        if m_bits == 0 || k == 0 {
            return Err(CodecError::Corrupt("bloom with zero k or m".into()));
        }
        let bytes = r.take(m_bits.div_ceil(8) as usize)?.to_vec();
        Ok(Bloom {
            k,
            m_bits,
            bits: bytes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_false_negatives() {
        let mut b = Bloom::with_capacity(500, 0.01);
        for i in 0..500u32 {
            b.insert_u32(i * 7);
        }
        for i in 0..500u32 {
            assert!(b.contains(&(i * 7).to_le_bytes()), "false negative at {i}");
        }
    }

    #[test]
    fn false_positive_rate_is_sane() {
        let mut b = Bloom::with_capacity(1000, 0.01);
        for i in 0..1000u32 {
            b.insert_u32(i);
        }
        let fp = (10_000..60_000u32)
            .filter(|&i| b.contains(&i.to_le_bytes()))
            .count();
        assert!(fp < 2_500, "far too many false positives: {fp}/50000");
    }

    #[test]
    fn encode_decode_roundtrip() {
        let mut b = Bloom::with_capacity(64, 0.01);
        b.insert(b"hello");
        let enc = b.encode();
        let back = Bloom::decode(&enc).unwrap();
        assert_eq!(b, back);
        assert!(back.contains(b"hello"));
    }
}
