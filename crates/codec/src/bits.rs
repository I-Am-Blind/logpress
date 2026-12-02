//! MSB-first bit streams.
//!
//! Bit 0 of a stream is the most significant bit of byte 0 (SPEC.md 3.2). The
//! final byte is zero-padded; the number of valid bits is always known from
//! context (an event count), never from the byte length.

use crate::error::{CodecError, Result};

#[derive(Debug, Default, Clone)]
pub struct BitWriter {
    buf: Vec<u8>,
    /// Number of bits already used in the last byte of `buf` (0..8).
    used: u8,
}

impl BitWriter {
    pub fn new() -> Self {
        BitWriter {
            buf: Vec::new(),
            used: 0,
        }
    }

    pub fn bit_len(&self) -> usize {
        if self.buf.is_empty() {
            0
        } else {
            (self.buf.len() - 1) * 8 + self.used as usize
        }
    }

    #[inline]
    pub fn put_bit(&mut self, b: bool) {
        if self.used == 0 {
            self.buf.push(0);
            self.used = 0;
        }
        let last = self.buf.len() - 1;
        if b {
            self.buf[last] |= 0x80 >> self.used;
        }
        self.used += 1;
        if self.used == 8 {
            self.used = 0;
        }
    }

    /// Write the low `n` bits of `v`, most significant of those first. `n <= 64`.
    #[inline]
    pub fn put_bits(&mut self, v: u64, n: u32) {
        debug_assert!(n <= 64);
        for i in (0..n).rev() {
            self.put_bit((v >> i) & 1 == 1);
        }
    }

    /// Write a signed value in two's complement using exactly `n` bits.
    #[inline]
    pub fn put_signed(&mut self, v: i64, n: u32) {
        let mask = if n == 64 { u64::MAX } else { (1u64 << n) - 1 };
        self.put_bits((v as u64) & mask, n);
    }

    pub fn finish(self) -> Vec<u8> {
        self.buf
    }
}

#[derive(Debug, Clone)]
pub struct BitReader<'a> {
    buf: &'a [u8],
    /// Absolute bit position.
    pos: usize,
}

impl<'a> BitReader<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        BitReader { buf, pos: 0 }
    }

    #[inline]
    pub fn get_bit(&mut self) -> Result<bool> {
        let byte = self.pos >> 3;
        if byte >= self.buf.len() {
            return Err(CodecError::Eof { need: 1, have: 0 });
        }
        let b = (self.buf[byte] >> (7 - (self.pos & 7))) & 1;
        self.pos += 1;
        Ok(b == 1)
    }

    #[inline]
    pub fn get_bits(&mut self, n: u32) -> Result<u64> {
        debug_assert!(n <= 64);
        let mut out = 0u64;
        for _ in 0..n {
            out = (out << 1) | u64::from(self.get_bit()?);
        }
        Ok(out)
    }

    /// Read `n` bits as a two's complement signed value.
    #[inline]
    pub fn get_signed(&mut self, n: u32) -> Result<i64> {
        let raw = self.get_bits(n)?;
        if n == 0 {
            return Ok(0);
        }
        if n == 64 {
            return Ok(raw as i64);
        }
        let sign = 1u64 << (n - 1);
        Ok(if raw & sign != 0 {
            (raw | !((1u64 << n) - 1)) as i64
        } else {
            raw as i64
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bit_roundtrip() {
        let mut w = BitWriter::new();
        let pattern = [true, false, true, true, false, false, false, true, true];
        for &b in &pattern {
            w.put_bit(b);
        }
        w.put_bits(0b1011, 4);
        w.put_signed(-3, 7);
        assert_eq!(w.bit_len(), 9 + 4 + 7);
        let buf = w.finish();
        let mut r = BitReader::new(&buf);
        for &b in &pattern {
            assert_eq!(r.get_bit().unwrap(), b);
        }
        assert_eq!(r.get_bits(4).unwrap(), 0b1011);
        assert_eq!(r.get_signed(7).unwrap(), -3);
    }

    #[test]
    fn signed_extremes() {
        for &(v, n) in &[
            (-64i64, 7u32),
            (63, 7),
            (-256, 9),
            (255, 9),
            (i64::MIN, 64),
            (i64::MAX, 64),
        ] {
            let mut w = BitWriter::new();
            w.put_signed(v, n);
            let buf = w.finish();
            assert_eq!(BitReader::new(&buf).get_signed(n).unwrap(), v);
        }
    }

    #[test]
    fn reading_past_end_errors() {
        let buf = [0xffu8];
        let mut r = BitReader::new(&buf);
        for _ in 0..8 {
            r.get_bit().unwrap();
        }
        assert!(r.get_bit().is_err());
    }
}
