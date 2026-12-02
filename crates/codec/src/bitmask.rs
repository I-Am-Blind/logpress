//! One bit per row, and counting the set ones over a range of rows.
//!
//! A query that only needs to know *how many* rows matched, and when, never
//! needs the rows themselves. Recording each verdict as a bit instead of a
//! struct per row keeps memory down, which matters once each decode thread
//! holds its own copy.
//!
//! Counting a run of rows that falls in one histogram bucket uses
//! `count_ones` over whole words instead of an add per row.

/// A fixed number of bits, addressed by row index.
///
/// Bit `i` is bit `i % 64` of word `i / 64`, least significant first, which is
/// the order [`Ones`] walks with `trailing_zeros`. Bits past `len` are never
/// set, so [`Bitmask::count`] can add up whole words without masking a tail.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Bitmask {
    words: Vec<u64>,
    len: usize,
}

impl Bitmask {
    /// A mask of `len` bits, all clear.
    pub fn new(len: usize) -> Self {
        Bitmask {
            words: vec![0; len.div_ceil(64)],
            len,
        }
    }

    /// A mask of `len` bits, all set.
    pub fn full(len: usize) -> Self {
        let mut words = vec![u64::MAX; len.div_ceil(64)];
        if let (Some(last), tail @ 1..) = (words.last_mut(), len % 64) {
            *last = u64::MAX >> (64 - tail);
        }
        Bitmask { words, len }
    }

    /// How many bits the mask holds, set or clear.
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Set bit `i`. Ignores an out-of-range index instead of panicking: a
    /// decoder that miscounted its rows should return the corruption it
    /// found, not abort the process reading the file.
    ///
    /// Tested against `len` and not against the word count, because the last
    /// word holds up to 63 bits the mask does not own and a stray one there
    /// would be counted by [`Bitmask::count`].
    #[inline]
    pub fn set(&mut self, i: usize) {
        if i < self.len {
            self.words[i / 64] |= 1u64 << (i % 64);
        }
    }

    #[inline]
    pub fn get(&self, i: usize) -> bool {
        self.words
            .get(i / 64)
            .is_some_and(|w| w >> (i % 64) & 1 == 1)
    }

    /// How many bits are set, over the whole mask.
    pub fn count(&self) -> u64 {
        self.words.iter().map(|w| u64::from(w.count_ones())).sum()
    }

    /// How many bits are set in `start..end`, whole words at a time.
    ///
    /// Both ends are clamped to the mask, so an out-of-range input is not an
    /// error.
    pub fn count_range(&self, start: usize, end: usize) -> u64 {
        let start = start.min(self.len);
        let end = end.min(self.len);
        if start >= end {
            return 0;
        }
        let (first, last) = (start / 64, (end - 1) / 64);
        // Bits at or above `start % 64`, and at or below `(end - 1) % 64`;
        // shifts stay under 64 since `start < end`.
        let head = u64::MAX << (start % 64);
        let tail = u64::MAX >> (63 - (end - 1) % 64);
        if first == last {
            return u64::from((self.words[first] & head & tail).count_ones());
        }
        let mut n = u64::from((self.words[first] & head).count_ones());
        for w in &self.words[first + 1..last] {
            n += u64::from(w.count_ones());
        }
        n + u64::from((self.words[last] & tail).count_ones())
    }

    /// The indices of the set bits, in order.
    pub fn ones(&self) -> Ones<'_> {
        Ones {
            words: &self.words,
            word: 0,
            rest: self.words.first().copied().unwrap_or(0),
        }
    }
}

/// The set bit indices of a [`Bitmask`], lowest first.
#[derive(Debug)]
pub struct Ones<'a> {
    words: &'a [u64],
    word: usize,
    /// The bits of `words[word]` not yet returned.
    rest: u64,
}

impl Iterator for Ones<'_> {
    type Item = usize;

    fn next(&mut self) -> Option<usize> {
        while self.rest == 0 {
            self.word += 1;
            self.rest = *self.words.get(self.word)?;
        }
        let bit = self.rest.trailing_zeros() as usize;
        self.rest &= self.rest - 1;
        Some(self.word * 64 + bit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bit_set_is_a_bit_read_back() {
        let mut m = Bitmask::new(200);
        for i in [0, 1, 63, 64, 65, 127, 128, 199] {
            m.set(i);
        }
        for i in 0..200 {
            assert_eq!(
                m.get(i),
                [0, 1, 63, 64, 65, 127, 128, 199].contains(&i),
                "bit {i}"
            );
        }
        assert_eq!(m.count(), 8);
    }

    #[test]
    fn a_bit_past_the_end_is_dropped_not_a_panic() {
        let mut m = Bitmask::new(10);
        m.set(10);
        m.set(1_000_000);
        assert_eq!(m.count(), 0);
        assert!(!m.get(10));
    }

    /// Range counting's edges are where a word-at-a-time count goes wrong.
    /// Checked against the obvious loop for every range of a mask whose bits
    /// straddle several word boundaries.
    #[test]
    fn counting_a_range_agrees_with_counting_it_one_bit_at_a_time() {
        let mut m = Bitmask::new(300);
        for i in 0..300 {
            if i % 3 == 0 || i % 7 == 1 {
                m.set(i);
            }
        }
        for start in 0..=300 {
            for end in start..=300 {
                let want = (start..end).filter(|i| m.get(*i)).count() as u64;
                assert_eq!(m.count_range(start, end), want, "range {start}..{end}");
            }
        }
    }

    #[test]
    fn an_inverted_or_oversized_range_counts_nothing_extra() {
        let mut m = Bitmask::new(100);
        for i in 0..100 {
            m.set(i);
        }
        assert_eq!(m.count_range(50, 20), 0);
        assert_eq!(m.count_range(0, 10_000), 100);
        assert_eq!(m.count_range(10_000, 20_000), 0);
    }

    #[test]
    fn ones_walks_every_set_bit_in_order() {
        let mut m = Bitmask::new(400);
        let want = [0usize, 5, 63, 64, 191, 192, 193, 399];
        for i in want {
            m.set(i);
        }
        assert_eq!(m.ones().collect::<Vec<_>>(), want);
        assert_eq!(Bitmask::new(0).ones().count(), 0);
        assert_eq!(Bitmask::new(500).ones().count(), 0);
    }

    #[test]
    fn full_is_every_bit_set_one_at_a_time() {
        for len in [0usize, 1, 63, 64, 65, 128, 262_143, 262_144] {
            let mut want = Bitmask::new(len);
            for i in 0..len {
                want.set(i);
            }
            assert_eq!(Bitmask::full(len), want, "len {len}");
        }
    }
}
