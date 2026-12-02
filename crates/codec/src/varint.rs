//! LEB128 unsigned varints, zigzag signed mapping, and a checked byte reader.
//!
//! Wire rules (normative, see SPEC.md 3.1):
//!   * `uvarint` is unsigned LEB128, little-endian groups of 7 bits, high bit = continuation.
//!   * At most 10 bytes; the 10th byte must not set any bit above bit 0.
//!   * `svarint` is `uvarint(zigzag(v))` where `zigzag(v) = (v << 1) ^ (v >> 63)`.

use crate::error::{CodecError, Result};

#[inline]
pub fn zigzag_encode(v: i64) -> u64 {
    ((v << 1) ^ (v >> 63)) as u64
}

#[inline]
pub fn zigzag_decode(v: u64) -> i64 {
    ((v >> 1) as i64) ^ -((v & 1) as i64)
}

/// Number of bytes `write_uvarint` will emit for `v`.
#[inline]
pub fn uvarint_len(v: u64) -> usize {
    match v {
        0..=0x7f => 1,
        0x80..=0x3fff => 2,
        0x4000..=0x1f_ffff => 3,
        0x20_0000..=0xfff_ffff => 4,
        0x1000_0000..=0x7_ffff_ffff => 5,
        0x8_0000_0000..=0x3ff_ffff_ffff => 6,
        0x400_0000_0000..=0x1_ffff_ffff_ffff => 7,
        0x2_0000_0000_0000..=0xff_ffff_ffff_ffff => 8,
        0x100_0000_0000_0000..=0x7fff_ffff_ffff_ffff => 9,
        _ => 10,
    }
}

#[inline]
pub fn write_uvarint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

#[inline]
pub fn write_svarint(out: &mut Vec<u8>, v: i64) {
    write_uvarint(out, zigzag_encode(v));
}

/// Length-prefixed byte string: `uvarint(len) ++ bytes`.
#[inline]
pub fn write_bytes(out: &mut Vec<u8>, b: &[u8]) {
    write_uvarint(out, b.len() as u64);
    out.extend_from_slice(b);
}

/// A cursor over a byte slice that returns `CodecError` instead of panicking.
#[derive(Debug, Clone)]
pub struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    #[inline]
    pub fn new(buf: &'a [u8]) -> Self {
        Reader { buf, pos: 0 }
    }

    #[inline]
    pub fn pos(&self) -> usize {
        self.pos
    }

    #[inline]
    pub fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.pos >= self.buf.len()
    }

    #[inline]
    pub fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.remaining() < n {
            return Err(CodecError::Eof {
                need: n,
                have: self.remaining(),
            });
        }
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }

    /// The next `N` bytes as an array.
    #[inline]
    pub fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        let rest = self.buf.get(self.pos..).unwrap_or_default();
        let Some(a) = rest.first_chunk::<N>() else {
            return Err(CodecError::Eof {
                need: N,
                have: rest.len(),
            });
        };
        self.pos += N;
        Ok(*a)
    }

    #[inline]
    pub fn u8(&mut self) -> Result<u8> {
        if self.pos >= self.buf.len() {
            return Err(CodecError::Eof { need: 1, have: 0 });
        }
        let b = self.buf[self.pos];
        self.pos += 1;
        Ok(b)
    }

    pub fn uvarint(&mut self) -> Result<u64> {
        let mut out: u64 = 0;
        let mut shift = 0u32;
        loop {
            let b = self.u8()?;
            if shift == 63 {
                if b > 1 {
                    return Err(CodecError::BadVarint);
                }
                out |= (b as u64) << 63;
                return Ok(out);
            }
            out |= ((b & 0x7f) as u64) << shift;
            if b & 0x80 == 0 {
                return Ok(out);
            }
            shift += 7;
            if shift > 63 {
                return Err(CodecError::BadVarint);
            }
        }
    }

    #[inline]
    pub fn svarint(&mut self) -> Result<i64> {
        Ok(zigzag_decode(self.uvarint()?))
    }

    #[inline]
    pub fn usize_varint(&mut self) -> Result<usize> {
        let v = self.uvarint()?;
        usize::try_from(v).map_err(|_| CodecError::Corrupt(format!("length {v} exceeds usize")))
    }

    pub fn bytes(&mut self) -> Result<&'a [u8]> {
        let n = self.usize_varint()?;
        self.take(n)
    }

    pub fn str(&mut self) -> Result<&'a str> {
        let b = self.bytes()?;
        std::str::from_utf8(b).map_err(|_| CodecError::Utf8)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uvarint_roundtrip_and_length() {
        let cases = [
            0u64,
            1,
            127,
            128,
            300,
            16383,
            16384,
            u32::MAX as u64,
            u64::MAX / 2,
            u64::MAX,
        ];
        for &v in &cases {
            let mut buf = Vec::new();
            write_uvarint(&mut buf, v);
            assert_eq!(buf.len(), uvarint_len(v), "len mismatch for {v}");
            let mut r = Reader::new(&buf);
            assert_eq!(r.uvarint().unwrap(), v);
            assert!(r.is_empty());
        }
    }

    #[test]
    fn zigzag_roundtrip() {
        for v in [0i64, -1, 1, -2, 2, i64::MIN, i64::MAX, -1234567] {
            assert_eq!(zigzag_decode(zigzag_encode(v)), v);
        }
    }

    #[test]
    fn truncated_varint_is_error() {
        let mut r = Reader::new(&[0x80]);
        assert!(r.uvarint().is_err());
    }

    #[test]
    fn overlong_varint_is_error() {
        let buf = [0x80u8; 11];
        let mut r = Reader::new(&buf);
        assert_eq!(r.uvarint(), Err(CodecError::BadVarint));
    }
}
