//! Hashing.
//!
//! Two distinct jobs, kept separate:
//!   * [`fnv1a64`] is the *stable* hash. It reaches disk (bloom filters, stack
//!     hashes) so its definition is frozen in SPEC.md and must never change.
//!   * [`FxBuildHasher`] is the *fast* hash for in-memory maps only. It may
//!     change freely between releases.

use std::hash::{BuildHasherDefault, Hasher};

/// FNV-1a, 64-bit. Stable across versions; part of the wire format.
#[inline]
pub fn fnv1a64(data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h
}

/// Second independent hash for double-hashing in bloom filters. Stable.
#[inline]
pub fn fnv1a64_seeded(data: &[u8], seed: u64) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ seed;
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h
}

/// `(fnv1a64(data), fnv1a64_seeded(data, seed))` from one pass over `data`.
///
/// Each hash is a chain of multiplies, one a byte, each waiting on the last.
/// The two chains do not wait on each other, so a CPU runs them side by side.
#[inline]
pub fn fnv1a64_pair(data: &[u8], seed: u64) -> (u64, u64) {
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h2: u64 = 0xcbf2_9ce4_8422_2325 ^ seed;
    for &b in data {
        h1 = (h1 ^ b as u64).wrapping_mul(0x100_0000_01b3);
        h2 = (h2 ^ b as u64).wrapping_mul(0x100_0000_01b3);
    }
    (h1, h2)
}

const FX_SEED: u64 = 0x51_7c_c1_b7_27_22_0a_95;

/// rustc's FxHash. In-memory only.
#[derive(Debug, Default, Clone, Copy)]
pub struct FxHasher {
    hash: u64,
}

impl FxHasher {
    #[inline]
    fn add(&mut self, w: u64) {
        self.hash = (self.hash.rotate_left(5) ^ w).wrapping_mul(FX_SEED);
    }
}

impl Hasher for FxHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        // `as_chunks` hands back `&[u8; 8]` and the tail in one go, so no
        // fallible conversion is needed.
        let (chunks, rem) = bytes.as_chunks::<8>();
        for c in chunks {
            self.add(u64::from_le_bytes(*c));
        }
        if !rem.is_empty() {
            let mut buf = [0u8; 8];
            buf[..rem.len()].copy_from_slice(rem);
            self.add(u64::from_le_bytes(buf));
        }
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.add(i as u64);
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.add(i as u64);
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.add(i);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.add(i as u64);
    }

    #[inline]
    fn finish(&self) -> u64 {
        self.hash
    }
}

pub type FxBuildHasher = BuildHasherDefault<FxHasher>;
pub type FxHashMap<K, V> = std::collections::HashMap<K, V, FxBuildHasher>;
/// A set with the fast in-memory hasher, not SipHash.
pub type FxHashSet<K> = std::collections::HashSet<K, FxBuildHasher>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fnv_known_vectors() {
        // Canonical FNV-1a 64-bit test vectors.
        assert_eq!(fnv1a64(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a64(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a64(b"foobar"), 0x85944171f73967e8);
    }

    #[test]
    fn the_pair_is_the_two_hashes() {
        let seed = 0x9e37_79b9_7f4a_7c15;
        let mut data = Vec::new();
        for i in 0..300u32 {
            assert_eq!(
                fnv1a64_pair(&data, seed),
                (fnv1a64(&data), fnv1a64_seeded(&data, seed)),
                "{} bytes",
                data.len()
            );
            data.push((i.wrapping_mul(2_654_435_761) >> 24) as u8);
        }
    }

    #[test]
    fn fx_map_works() {
        let mut m: FxHashMap<String, u32> = FxHashMap::default();
        m.insert("x".into(), 1);
        assert_eq!(m.get("x"), Some(&1));
    }
}
