//! Which adjacent byte pairs a block's rendered lines contain, as one bit each.
//!
//! The 65,536 possible byte pairs fit in an 8 KiB bitmap. A query needle can
//! be ruled out of a block with one lookup per byte pair and no string work:
//! if a line contains the needle, every adjacent pair of the needle is a pair
//! of that line, so a clear bit proves no line matches. A set bit proves
//! nothing, so false positives are fine and false negatives are not; an
//! incomplete map (see `BigramMap::complete`) never rules anything out.
//!
//! [`Line`] feeds a line in pieces without rendering it. It carries the last
//! byte seen, so pieces fed in order set the same bits the whole line would,
//! including the pair that spans a join between pieces.

use crate::error::{CodecError, Result};

/// Bytes of bitmap: one bit per ordered pair of bytes.
pub const MAP_BYTES: usize = 65_536 / 8;

/// Written first by [`BigramMap::encode`], so a reader with an unknown
/// version can reject the map instead of guessing its layout.
const VERSION: u8 = 1;

/// Set when every line the block renders was fed to the map, so the map may
/// be used to prune. See [`BigramMap`].
const FLAG_COMPLETE: u8 = 1 << 0;

/// The byte pairs of every line a block renders to, built at seal and stored
/// beside the block.
///
/// Checked in the scan's first pass, against the index row, before the
/// payload is fetched. [`crate::block::block_may_contain`] also rules out
/// blocks, but only after decoding one.
#[derive(Clone, PartialEq, Eq)]
pub struct BigramMap {
    bits: Box<[u8; MAP_BYTES]>,
    /// Whether the map saw every rendered line. If false,
    /// [`BigramMap::may_contain`] always returns `true`.
    complete: bool,
}

impl Default for BigramMap {
    fn default() -> Self {
        BigramMap {
            bits: Box::new([0; MAP_BYTES]),
            complete: true,
        }
    }
}

/// Prints a summary, not the 8 KiB of bits: this type ends up inside
/// `SealedBlock`, which tests and examples debug-print whole.
impl std::fmt::Debug for BigramMap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BigramMap")
            .field("pairs", &self.len())
            .field("complete", &self.complete)
            .finish()
    }
}

impl BigramMap {
    pub fn new() -> Self {
        Self::default()
    }

    /// Start a new line. Pairs never cross a line boundary: the byte that
    /// ends one line and the byte that starts the next are not adjacent in
    /// anything a query searches.
    pub fn line(&mut self) -> Line<'_> {
        Line {
            map: self,
            last: None,
        }
    }

    /// Feed a whole rendered line, for a caller that has one.
    pub fn add_line(&mut self, text: &str) {
        self.line().push(text);
    }

    /// Marks the map as unable to prune: at least one line in this block
    /// could not be fed to it.
    ///
    /// One-way: a block is only as complete as its least complete row, and a
    /// later renderable row must not undo this.
    pub fn mark_incomplete(&mut self) {
        self.complete = false;
    }

    pub fn is_complete(&self) -> bool {
        self.complete
    }

    /// How many distinct byte pairs the block wrote.
    pub fn len(&self) -> u32 {
        self.bits.iter().map(|b| b.count_ones()).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    fn set(&mut self, a: u8, b: u8) {
        let i = ((a as usize) << 8) | b as usize;
        self.bits[i >> 3] |= 0x80 >> (i & 7);
    }

    #[inline]
    fn has(&self, a: u8, b: u8) -> bool {
        let i = ((a as usize) << 8) | b as usize;
        self.bits[i >> 3] & (0x80 >> (i & 7)) != 0
    }

    /// Could any line this block renders to contain `needle`?
    ///
    /// `true` means "open the block"; `false` promises no row matches. A
    /// needle under two bytes has no pair to test, so it is never ruled out.
    pub fn may_contain(&self, needle: &str) -> bool {
        if !self.complete {
            return true;
        }
        let b = needle.as_bytes();
        if b.len() < 2 {
            return true;
        }
        b.windows(2).all(|w| self.has(w[0], w[1]))
    }

    /// `u8 version ++ u8 flags ++ body`; body is the raw bitmap, present only
    /// when the map is complete. An incomplete map is never read, so its
    /// 8 KiB is not stored.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(if self.complete { MAP_BYTES + 2 } else { 2 });
        out.push(VERSION);
        out.push(if self.complete { FLAG_COMPLETE } else { 0 });
        if self.complete {
            out.extend_from_slice(self.bits.as_slice());
        }
        out
    }

    pub fn decode(buf: &[u8]) -> Result<Self> {
        let (&version, rest) = buf
            .split_first()
            .ok_or_else(|| CodecError::Corrupt("empty bigram map".into()))?;
        if version != VERSION {
            return Err(CodecError::Corrupt(format!(
                "bigram map version {version}, this build writes {VERSION}"
            )));
        }
        let (&flags, body) = rest
            .split_first()
            .ok_or_else(|| CodecError::Corrupt("bigram map with no flags".into()))?;
        let complete = flags & FLAG_COMPLETE != 0;
        if !complete {
            return Ok(BigramMap {
                bits: Box::new([0; MAP_BYTES]),
                complete: false,
            });
        }
        let bits: Box<[u8; MAP_BYTES]> = body
            .try_into()
            .map(Box::new)
            .map_err(|_| CodecError::Corrupt(format!("bigram map of {} bytes", body.len())))?;
        Ok(BigramMap {
            bits,
            complete: true,
        })
    }
}

/// One rendered line, fed in pieces. Borrows the map for its lifetime, so
/// the carry byte is dropped with the line and pairs can never cross a line
/// boundary.
#[derive(Debug)]
pub struct Line<'a> {
    map: &'a mut BigramMap,
    /// The last byte fed so far, or `None` before the first non-empty piece.
    last: Option<u8>,
}

impl Line<'_> {
    /// Add the next piece of the line. An empty piece is a no-op: it
    /// contributes no byte, so it doesn't break the join across it either.
    pub fn push(&mut self, piece: &str) {
        let b = piece.as_bytes();
        let Some((&first, _)) = b.split_first() else {
            return;
        };
        if let Some(prev) = self.last {
            self.map.set(prev, first);
        }
        for w in b.windows(2) {
            self.map.set(w[0], w[1]);
        }
        self.last = b.last().copied();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every split of a line should set the same bits as the whole line fed
    /// at once.
    #[test]
    fn pieces_set_the_same_bits_as_the_whole_line() {
        let cases: &[&[&str]] = &[
            &["node-", "042", " started"],
            &["a", "", "b"],
            &["", "", ""],
            &["", "abc"],
            &["abc", ""],
            &["a", "b", "c", "d"],
            &["key=\"abc\"", "", "12", " done"],
            &["\u{1f600}", "x"],
        ];
        for pieces in cases {
            let mut split = BigramMap::new();
            {
                let mut line = split.line();
                for p in *pieces {
                    line.push(p);
                }
            }

            let mut whole = BigramMap::new();
            whole.add_line(&pieces.concat());

            assert_eq!(
                split, whole,
                "pieces {pieces:?} disagree with the whole line"
            );
        }
    }

    #[test]
    fn a_pair_does_not_cross_a_line_boundary() {
        let mut m = BigramMap::new();
        m.add_line("ab");
        m.add_line("cd");
        assert!(m.may_contain("ab"));
        assert!(m.may_contain("cd"));
        // `bc` would only exist if the two lines were run together.
        assert!(!m.may_contain("bc"));
    }

    #[test]
    fn every_needle_present_in_a_line_is_kept() {
        let line = "2024-01-02 WARN cart 9f3 flushed by node-042.eu-west-1";
        let mut m = BigramMap::new();
        m.add_line(line);
        for i in 0..line.len() {
            for j in i + 1..=line.len() {
                if line.is_char_boundary(i) && line.is_char_boundary(j) {
                    assert!(m.may_contain(&line[i..j]), "lost {:?}", &line[i..j]);
                }
            }
        }
    }

    #[test]
    fn an_incomplete_map_prunes_nothing() {
        let mut m = BigramMap::new();
        m.add_line("hello");
        m.mark_incomplete();
        assert!(m.may_contain("zzzz-not-here"));
        // Stays incomplete: a later renderable row does not undo this.
        m.add_line("world");
        assert!(m.may_contain("zzzz-not-here"));
    }

    #[test]
    fn a_short_needle_is_never_ruled_out() {
        let mut m = BigramMap::new();
        m.add_line("hello");
        assert!(m.may_contain(""));
        assert!(m.may_contain("z"));
    }

    #[test]
    fn encode_decode_roundtrip() {
        let mut m = BigramMap::new();
        m.add_line("cart flushed by node-042");
        let back = BigramMap::decode(&m.encode()).unwrap();
        assert_eq!(m, back);
        assert!(back.may_contain("node-0"));
        assert!(!back.may_contain("qqqqqq"));

        let mut inc = BigramMap::new();
        inc.add_line("cart");
        inc.mark_incomplete();
        let enc = inc.encode();
        assert_eq!(enc.len(), 2, "an incomplete map should not store its bits");
        assert!(BigramMap::decode(&enc).unwrap().may_contain("qqqqqq"));
    }

    #[test]
    fn a_map_that_will_not_decode_is_an_error_not_a_guess() {
        assert!(BigramMap::decode(&[]).is_err());
        assert!(BigramMap::decode(&[VERSION]).is_err());
        assert!(BigramMap::decode(&[VERSION + 1, FLAG_COMPLETE]).is_err());
        assert!(BigramMap::decode(&[VERSION, FLAG_COMPLETE, 0, 0]).is_err());
    }
}
