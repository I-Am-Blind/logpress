//! Which UUIDs and hex identifiers a block's rendered lines contain, as one
//! bloom filter per block.
//!
//! A `--contains` needle that holds an identifier is ruled out of every block
//! whose filter lacks that identifier, from the index row and before the
//! payload is read. ADR 0012 records why the filter covers these two shapes
//! and no others.
//!
//! # Tokens
//!
//! Lines and needles are lowercased (ASCII only) before anything is matched.
//!
//! * **UUID**: every 36-byte window of the form
//!   `[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}`, at every
//!   offset, with no word boundaries. Windows may overlap: the last eight hex
//!   digits of one can be the first group of the next, so a leftmost,
//!   non-overlapping scan would miss a UUID a needle starts with.
//! * **Hex run**: a maximal run of `[0-9a-f]` (both neighbours in the line are
//!   non-hex, or the line's edge) of at least [`MIN_RUN`] bytes that holds at
//!   least one digit and at least one letter, unless the run is exactly the
//!   first group (eight digits) or the last group (twelve) of a UUID window.
//!   A run of eight or more cannot fit in a four-digit group and cannot cross
//!   a `-`, so a run that meets a UUID window is either that group exactly or
//!   longer than it, and a longer one is a token.
//!
//! # Why it is sound
//!
//! A block is ruled out only by a needle token that every line holding the
//! needle also yields. [`NeedleTokens::of`] keeps exactly those:
//!
//! * Every UUID window in the needle is a UUID window in such a line, and the
//!   line inserts every window, so every needle UUID is usable.
//! * A hex run with a non-hex byte on both sides *inside the needle* is a
//!   maximal run of such a line too. It is inserted unless the line has a UUID
//!   whose first or last group it is, and the needle rules that out when the
//!   bytes it holds beside the run cannot continue into one. A run that
//!   touches the needle's start or end may continue in the line, so it is
//!   never used.
//!
//! `every_substring_of_every_line_is_admitted` is the proof by exhaustion.
//!
//! # Feeding a line in pieces
//!
//! Tokens are made of hex digits and `-` only, so a line falls into
//! *segments*: maximal runs of those bytes. Every token lies inside one
//! segment and is decided by that segment alone. [`TokenLine`] buffers a
//! segment that reaches the end of a piece and tokenizes it when a byte
//! outside the set, or the end of the line, closes it; a segment that lies
//! inside one piece is tokenized where it lies. So feeding a line's pieces in
//! render order yields the tokens the whole line does.

use crate::bloom::{Bloom, BloomKey};
use crate::error::{CodecError, Result};
use crate::hash::FxHashSet;
use recent::Recent;

mod recent;
mod scan;

/// Target false-positive rate of a block's filter.
pub const FILTER_FP: f64 = 0.01;

/// Ceiling on a block's filter, in bits: 4,194,304 bits is 512 KiB.
///
/// The rate above holds up to about 437,000 distinct tokens in one block, which
/// is more than one a row at the default block size. A block past that keeps
/// every token and admits more false positives. The floor is [`Bloom`]'s own,
/// 64 bits.
pub const FILTER_MAX_BITS: u32 = 4_194_304;

/// Shortest hex run that is a token.
pub const MIN_RUN: usize = 8;

/// Bytes in a UUID.
const UUID_LEN: usize = 36;

/// Offsets of the four dashes in a UUID.
const UUID_DASHES: [usize; 4] = [8, 13, 18, 23];

/// Digits in a UUID's first group.
const FIRST_GROUP: usize = UUID_DASHES[0];

/// Digits in a UUID's last group.
const LAST_GROUP: usize = UUID_LEN - UUID_DASHES[3] - 1;

// The scan finds tokens by their runs of `MIN_RUN` digits, so a UUID's first
// group must be such a run.
const _: () = assert!(MIN_RUN <= FIRST_GROUP);

/// What [`TokenFilter::encode`] writes first.
const VERSION: u8 = 1;

/// Set when every line the block renders to was fed to the filter.
const FLAG_COMPLETE: u8 = 1 << 0;

/// Set, with [`FLAG_COMPLETE`], when those lines hold no token at all. There is
/// no body.
const FLAG_EMPTY: u8 = 1 << 1;

#[inline]
fn is_hex(b: u8) -> bool {
    b.is_ascii_hexdigit()
}

#[inline]
fn in_segment(b: u8) -> bool {
    is_hex(b) || b == b'-'
}

/// Whether byte `b` may stand at offset `i` of a lowercased UUID.
#[inline]
fn fits_uuid(i: usize, b: u8) -> bool {
    if UUID_DASHES.contains(&i) {
        b == b'-'
    } else {
        b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
    }
}

/// Whether `s` starts with a UUID. `s` is lowercased.
#[inline]
fn uuid_at(s: &[u8]) -> bool {
    s.len() >= UUID_LEN
        && s[..UUID_LEN]
            .iter()
            .enumerate()
            .all(|(i, &b)| fits_uuid(i, b))
}

/// Whether a hex run holds both a digit and a letter.
#[inline]
fn mixed(run: &[u8]) -> bool {
    run.iter().any(u8::is_ascii_digit) && run.iter().any(u8::is_ascii_alphabetic)
}

/// Every token in a whole line, lowercased, in no particular order. A token
/// may be handed over more than once.
pub fn for_each_token(line: &str, mut f: impl FnMut(&[u8])) {
    let mut scratch = Vec::new();
    scan::for_each_segment(line.as_bytes(), |seg| {
        scan::lowered_segment_tokens(seg, &mut scratch, &mut f);
    });
}

/// The tokens of a `--contains` needle that every line holding the needle
/// also yields. See the module docs for the rules.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NeedleTokens {
    keys: Vec<BloomKey>,
}

impl NeedleTokens {
    /// Every UUID window of `needle`, and every hex run of it that a line
    /// holding `needle` is certain to yield as a token.
    pub fn of(needle: &str) -> Self {
        let n = needle.to_ascii_lowercase().into_bytes();
        let mut keys: Vec<BloomKey> = Vec::new();
        let mut add = |tok: &[u8]| {
            let k = BloomKey::of(tok);
            if !keys.contains(&k) {
                keys.push(k);
            }
        };
        if n.len() >= UUID_LEN {
            for i in 0..=n.len() - UUID_LEN {
                if uuid_at(&n[i..]) {
                    add(&n[i..i + UUID_LEN]);
                }
            }
        }
        let mut i = 0;
        while i < n.len() {
            if !is_hex(n[i]) {
                i += 1;
                continue;
            }
            let s = i;
            while i < n.len() && is_hex(n[i]) {
                i += 1;
            }
            let e = i;
            let run = &n[s..e];
            // A run touching either edge of the needle may be part of a longer
            // run in the line.
            let bounded = s > 0 && e < n.len();
            if bounded
                && run.len() >= MIN_RUN
                && mixed(run)
                && !may_start_uuid(&n[s..])
                && !may_end_uuid(&n[..e])
            {
                add(run);
            }
        }
        NeedleTokens { keys }
    }

    /// Whether the needle has no usable token, and so the filter cannot rule
    /// anything out with it.
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// Distinct usable tokens.
    pub fn len(&self) -> usize {
        self.keys.len()
    }
}

/// Whether a line holding `rest` could hold a UUID starting at `rest[0]`: the
/// bytes of `rest` that fall inside such a UUID all fit it. `rest` is
/// lowercased.
fn may_start_uuid(rest: &[u8]) -> bool {
    rest.iter()
        .take(UUID_LEN)
        .enumerate()
        .all(|(i, &b)| fits_uuid(i, b))
}

/// Whether a line holding `head` could hold a UUID ending at `head`'s end.
/// `head` is lowercased.
fn may_end_uuid(head: &[u8]) -> bool {
    let from = head.len().saturating_sub(UUID_LEN);
    let offset = UUID_LEN - (head.len() - from);
    head[from..]
        .iter()
        .enumerate()
        .all(|(i, &b)| fits_uuid(offset + i, b))
}

/// The distinct tokens of every line pushed so far, while a block is being
/// built.
#[derive(Debug, Clone)]
pub struct TokenSet {
    keys: FxHashSet<BloomKey>,
    /// Segments whose tokens are in `keys`, recently tokenized.
    recent: Recent,
    /// The open segment of the line being fed: the bytes since the last one
    /// that cannot stand in a segment, as given.
    seg: Vec<u8>,
    /// Where a segment holding an uppercase digit is lowercased.
    scratch: Vec<u8>,
    /// Whether every line of the block was fed. See
    /// [`TokenSet::mark_incomplete`].
    complete: bool,
}

impl Default for TokenSet {
    fn default() -> Self {
        TokenSet {
            keys: FxHashSet::default(),
            recent: Recent::new(),
            seg: Vec::new(),
            scratch: Vec::new(),
            complete: true,
        }
    }
}

impl TokenSet {
    /// An empty, complete set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Start a line. The line's last segment is tokenized when the returned
    /// value is dropped, so a token never spans two lines.
    pub fn line(&mut self) -> TokenLine<'_> {
        TokenLine { set: self }
    }

    /// Feed a whole rendered line.
    pub fn add_line(&mut self, text: &str) {
        self.add_region(text.as_bytes());
    }

    /// Tokenize every segment of `bytes`: a whole line, or a stretch of one
    /// whose neighbouring bytes in the line cannot stand in a segment.
    fn add_region(&mut self, bytes: &[u8]) {
        scan::for_each_segment(bytes, |seg| self.add_segment(seg));
    }

    /// Add the tokens of one whole segment, as it lies in its line, unless
    /// [`Recent`] shows they are in already.
    fn add_segment(&mut self, seg: &[u8]) {
        if self.recent.check_and_hold(seg) {
            return;
        }
        let keys = &mut self.keys;
        scan::lowered_segment_tokens(seg, &mut self.scratch, &mut |tok| {
            keys.insert(BloomKey::of(tok));
        });
    }

    /// Record that some line of this block cannot be fed, so the filter built
    /// from this set rules nothing out. One-way, as
    /// [`crate::bigram::BigramMap::mark_incomplete`] is.
    pub fn mark_incomplete(&mut self) {
        self.complete = false;
    }

    /// Whether every line of the block was fed.
    pub fn is_complete(&self) -> bool {
        self.complete
    }

    /// Distinct tokens seen so far.
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    /// Whether no line fed so far holds a token.
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// The filter for every line fed so far, sized to the distinct tokens at
    /// [`FILTER_FP`] under [`FILTER_MAX_BITS`].
    pub fn filter(&self) -> TokenFilter {
        if !self.complete {
            return TokenFilter::Incomplete;
        }
        if self.keys.is_empty() {
            return TokenFilter::Empty;
        }
        let mut bloom = Bloom::with_capacity_max(self.keys.len(), FILTER_FP, FILTER_MAX_BITS);
        for k in &self.keys {
            bloom.insert_key(*k);
        }
        TokenFilter::Bloom(bloom)
    }

    /// Tokenize the open segment and empty it.
    fn close_segment(&mut self) {
        let seg = std::mem::take(&mut self.seg);
        self.add_segment(&seg);
        self.seg = seg;
        self.seg.clear();
    }
}

/// One rendered line, fed to a [`TokenSet`] in pieces.
#[derive(Debug)]
pub struct TokenLine<'a> {
    set: &'a mut TokenSet,
}

impl TokenLine<'_> {
    /// Add the next piece of the line. An empty piece changes nothing.
    ///
    /// The piece's bytes up to its first that cannot stand in a segment extend
    /// the open segment, which that byte closes; its bytes after its last such
    /// byte open the next. Every segment between those two bytes lies inside
    /// the piece and is read where it lies.
    pub fn push(&mut self, piece: &str) {
        let b = piece.as_bytes();
        let set = &mut *self.set;
        let Some(first) = b.iter().position(|&c| !in_segment(c)) else {
            set.seg.extend_from_slice(b);
            return;
        };
        let last = b.iter().rposition(|&c| !in_segment(c)).unwrap_or(first);
        if set.seg.is_empty() {
            // Nothing is open, so the line before this piece ends in a byte
            // that bounds a segment, or the line starts here.
            set.add_region(&b[..last]);
        } else {
            set.seg.extend_from_slice(&b[..first]);
            set.close_segment();
            if let Some(inner) = b.get(first + 1..last) {
                set.add_region(inner);
            }
        }
        set.seg.extend_from_slice(&b[last + 1..]);
    }
}

impl Drop for TokenLine<'_> {
    fn drop(&mut self) {
        self.set.close_segment();
    }
}

/// A block's token filter, as stored beside it.
#[derive(Clone, PartialEq, Eq)]
pub enum TokenFilter {
    /// Some line of the block was never fed; rules nothing out.
    Incomplete,
    /// Every line was fed and none holds a token.
    Empty,
    /// Every line was fed; holds each distinct token.
    Bloom(Bloom),
}

/// Prints the kind and size, never the bits: this type sits inside
/// `SealedBlock`, which is debug-printed whole.
impl std::fmt::Debug for TokenFilter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TokenFilter::Incomplete => f.write_str("TokenFilter::Incomplete"),
            TokenFilter::Empty => f.write_str("TokenFilter::Empty"),
            TokenFilter::Bloom(b) => f
                .debug_struct("TokenFilter::Bloom")
                .field("bytes", &b.encoded_len())
                .finish(),
        }
    }
}

impl TokenFilter {
    /// Can any line of this block contain a needle with these tokens?
    ///
    /// `true` means "open the block" and is always safe. `false` means some
    /// token of the needle is absent from every line of the block.
    pub fn may_contain(&self, needle: &NeedleTokens) -> bool {
        if needle.is_empty() {
            return true;
        }
        match self {
            TokenFilter::Incomplete => true,
            TokenFilter::Empty => false,
            TokenFilter::Bloom(b) => needle.keys.iter().all(|k| b.contains_key(*k)),
        }
    }

    /// `u8 version ++ u8 flags ++ body`. Flags `0x01` carry an encoded
    /// [`Bloom`] as the body; `0x03` ([`TokenFilter::Empty`]) and `0x00`
    /// ([`TokenFilter::Incomplete`]) carry none.
    pub fn encode(&self) -> Vec<u8> {
        match self {
            TokenFilter::Incomplete => vec![VERSION, 0],
            TokenFilter::Empty => vec![VERSION, FLAG_COMPLETE | FLAG_EMPTY],
            TokenFilter::Bloom(b) => {
                let mut out = Vec::with_capacity(2 + b.encoded_len());
                out.push(VERSION);
                out.push(FLAG_COMPLETE);
                out.extend_from_slice(&b.encode());
                out
            }
        }
    }

    /// Read back what [`TokenFilter::encode`] wrote. Anything else is an error,
    /// never a filter that might rule a block out.
    pub fn decode(buf: &[u8]) -> Result<Self> {
        let (&version, rest) = buf
            .split_first()
            .ok_or_else(|| CodecError::Corrupt("empty token filter".into()))?;
        if version != VERSION {
            return Err(CodecError::Corrupt(format!(
                "token filter version {version}, this build writes {VERSION}"
            )));
        }
        let (&flags, body) = rest
            .split_first()
            .ok_or_else(|| CodecError::Corrupt("token filter with no flags".into()))?;
        let whole = |f: TokenFilter| {
            if body.is_empty() {
                Ok(f)
            } else {
                Err(CodecError::Corrupt(format!(
                    "token filter with flags {flags:#x} and a {}-byte body",
                    body.len()
                )))
            }
        };
        match flags {
            0 => whole(TokenFilter::Incomplete),
            f if f == FLAG_COMPLETE | FLAG_EMPTY => whole(TokenFilter::Empty),
            FLAG_COMPLETE => {
                let bloom = Bloom::decode(body)?;
                if bloom.encoded_len() != body.len() {
                    return Err(CodecError::Corrupt(format!(
                        "token filter body of {} bytes holds a {}-byte bloom",
                        body.len(),
                        bloom.encoded_len()
                    )));
                }
                Ok(TokenFilter::Bloom(bloom))
            }
            other => Err(CodecError::Corrupt(format!(
                "token filter flags {other:#x}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests;
