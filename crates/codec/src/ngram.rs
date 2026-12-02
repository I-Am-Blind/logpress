//! Which n-grams a block's rendered lines contain, as one filter per block.
//!
//! An n-gram is n consecutive bytes of one line. A `--contains` needle is
//! ruled out of every block whose filter lacks an n-gram of the needle, from
//! the index row and before the payload is read. ADR 0013 defines the filter.
//!
//! [`NgramSet`] keeps no n-gram, so every filter it hands over is
//! [`NgramFilter::Incomplete`] and rules nothing out.

use crate::error::{CodecError, Result};

/// What [`NgramFilter::encode`] writes first.
const VERSION: u8 = 1;

/// The flags of [`NgramFilter::Incomplete`]. There is no body.
const FLAGS_INCOMPLETE: u8 = 0;

/// Bytes in a trigram, the shortest n-gram.
const TRIGRAM: usize = 3;

/// The n-grams of a `--contains` needle.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NeedleGrams {
    needle: Vec<u8>,
}

impl NeedleGrams {
    pub fn of(needle: &str) -> Self {
        NeedleGrams {
            needle: needle.as_bytes().to_vec(),
        }
    }

    /// Whether the needle is shorter than a trigram, and so has no n-gram to
    /// test a filter with.
    pub fn is_empty(&self) -> bool {
        self.needle.len() < TRIGRAM
    }
}

/// Where a block's lines are fed while it is being built, to make its
/// [`NgramFilter`].
#[derive(Debug, Clone, Default)]
pub struct NgramSet {}

impl NgramSet {
    /// An empty, complete set.
    pub fn new() -> Self {
        NgramSet {}
    }

    /// Start a line. The line ends when the returned value is dropped, so an
    /// n-gram never spans two lines.
    pub fn line(&mut self) -> NgramLine<'_> {
        NgramLine { set: self }
    }

    /// Feed a whole rendered line.
    pub fn add_line(&mut self, line: &str) {
        self.line().push(line);
    }

    /// Record that some line of this block cannot be fed, so the filter built
    /// from this set rules nothing out.
    pub fn mark_incomplete(&mut self) {}

    /// The filter for every line fed so far. Leaves the set empty and
    /// complete, ready for the next block.
    pub fn take_filter(&mut self) -> NgramFilter {
        NgramFilter::Incomplete
    }

    fn end_line(&mut self) {}
}

/// One rendered line, fed to an [`NgramSet`] in pieces.
#[derive(Debug)]
pub struct NgramLine<'a> {
    set: &'a mut NgramSet,
}

impl NgramLine<'_> {
    /// Add the next piece of the line. An empty piece changes nothing.
    pub fn push(&mut self, _piece: &str) {}
}

impl Drop for NgramLine<'_> {
    fn drop(&mut self) {
        self.set.end_line();
    }
}

/// A block's n-gram filter, as stored beside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NgramFilter {
    /// Some line of the block was never fed; rules nothing out.
    Incomplete,
}

impl NgramFilter {
    /// Can any line of this block contain a needle with these n-grams?
    ///
    /// `true` means "open the block" and is always safe.
    pub fn may_contain(&self, needle: &NeedleGrams) -> bool {
        if needle.is_empty() {
            return true;
        }
        match self {
            NgramFilter::Incomplete => true,
        }
    }

    /// `u8 version ++ u8 flags`. Flags `0x00` are
    /// [`NgramFilter::Incomplete`], which has no body.
    pub fn encode(&self) -> Vec<u8> {
        match self {
            NgramFilter::Incomplete => vec![VERSION, FLAGS_INCOMPLETE],
        }
    }

    /// Read back what [`NgramFilter::encode`] wrote. Anything else is an
    /// error, never a filter that might rule a block out.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        match bytes {
            [VERSION, FLAGS_INCOMPLETE] => Ok(NgramFilter::Incomplete),
            [VERSION, flags, body @ ..] => Err(CodecError::Corrupt(format!(
                "n-gram filter with flags {flags:#x} and a {}-byte body",
                body.len()
            ))),
            [] | [VERSION] => Err(CodecError::Corrupt(format!(
                "n-gram filter cut short at {} bytes",
                bytes.len()
            ))),
            [version, ..] => Err(CodecError::Corrupt(format!(
                "n-gram filter version {version}, this build writes {VERSION}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_filter_from_the_set_rules_nothing_out() {
        let mut set = NgramSet::new();
        set.add_line("GET /api/v1/orders 200");
        {
            let mut line = set.line();
            line.push("payload dump ");
            line.push("follows");
        }
        set.mark_incomplete();
        let filter = set.take_filter();
        for needle in ["orders", "zzqqxxabsent", "zz", ""] {
            assert!(filter.may_contain(&NeedleGrams::of(needle)), "{needle:?}");
        }
    }

    #[test]
    fn an_incomplete_filter_round_trips() {
        let bytes = NgramFilter::Incomplete.encode();
        assert_eq!(bytes, [1, 0]);
        assert_eq!(NgramFilter::decode(&bytes), Ok(NgramFilter::Incomplete));
    }

    #[test]
    fn decode_refuses_what_encode_does_not_write() {
        let refused: [&[u8]; 5] = [&[], &[1], &[2, 0], &[1, 1], &[1, 0, 0]];
        for bytes in refused {
            assert!(NgramFilter::decode(bytes).is_err(), "{bytes:?}");
        }
    }

    #[test]
    fn a_needle_under_three_bytes_has_no_ngram() {
        assert!(NeedleGrams::of("").is_empty());
        assert!(NeedleGrams::of("ab").is_empty());
        assert!(!NeedleGrams::of("abc").is_empty());
        assert!(!NeedleGrams::of("éa").is_empty());
    }
}
