//! Where a line's tokens are: which of its segments to tokenize, found eight
//! bytes at a time.
//!
//! Every token holds a run of [`MIN_RUN`] or more hex digits: a hex run is
//! one, and a UUID's first group is one or part of one. A segment holding no
//! such run yields nothing, so only the segments that hold one are tokenized,
//! each read where it lies in the line.
//!
//! The scan classifies a word of eight bytes at once. Each range test adds a
//! constant to every byte's low seven bits, which cannot carry into the next
//! byte, and reads the byte's high bit. A byte whose own high bit is set is
//! not ASCII and falls in no range.

use super::{in_segment, mixed, FIRST_GROUP, LAST_GROUP, MIN_RUN, UUID_DASHES, UUID_LEN};

/// Bytes in a word.
const WORD: usize = 8;

/// The high bit of every byte of a word.
const HIGH: u64 = 0x8080_8080_8080_8080;

/// The low seven bits of every byte of a word.
const LOW7: u64 = !HIGH;

// `next_run` finds a run from the digits that close one word and open the
// next, so a run must fit in two words without filling the first.
const _: () = assert!(MIN_RUN <= WORD);

/// `b` in every byte of a word.
const fn splat(b: u8) -> u64 {
    u64::from_ne_bytes([b; WORD])
}

/// The high bit of each byte of `w` that is a hex digit of either case.
#[inline]
fn hex_bytes(w: u64) -> u64 {
    let t = w & LOW7;
    let digit = (t + splat(0x80 - b'0')) & !(t + splat(0x7f - b'9'));
    let folded = t | splat(0x20);
    let letter = (folded + splat(0x80 - b'a')) & !(folded + splat(0x7f - b'f'));
    (digit | letter) & !w & HIGH
}

/// The high bit of each byte of `w` that is `-`.
#[inline]
fn dash_bytes(w: u64) -> u64 {
    // A byte of `x` is zero when neither its low seven bits, which carry into
    // the high bit when added to 0x7f, nor its high bit is set.
    let x = w ^ splat(b'-');
    !(((x & LOW7) + LOW7) | x) & HIGH
}

/// The eight bytes of `b` from `i` as a little-endian word, so byte `i` is
/// the lowest. Bytes past the end of `b` read as zero, which is neither a hex
/// digit nor a dash.
#[inline]
fn word_at(b: &[u8], i: usize) -> u64 {
    let rest = b.get(i..).unwrap_or_default();
    match rest.first_chunk::<WORD>() {
        Some(w) => u64::from_le_bytes(*w),
        None => {
            let mut w = [0; WORD];
            w[..rest.len()].copy_from_slice(rest);
            u64::from_le_bytes(w)
        }
    }
}

/// Where the leftmost maximal run of [`MIN_RUN`] or more hex digits in `b`
/// that starts at or after `from` starts.
///
/// `from` must be 0 or follow a byte that is not a hex digit. A run is found
/// in the word that holds its [`MIN_RUN`]th digit, from the digits that open
/// that word and those that close the word before it.
#[inline]
fn next_run(b: &[u8], from: usize) -> Option<usize> {
    // Hex digits that end just before `i`, none of them before `from`.
    let mut closing = 0;
    let mut i = from;
    while i < b.len() {
        let other = !hex_bytes(word_at(b, i)) & HIGH;
        let opening = (other.trailing_zeros() / 8) as usize;
        if closing + opening >= MIN_RUN {
            return Some(i - closing);
        }
        closing = (other.leading_zeros() / 8) as usize;
        i += WORD;
    }
    None
}

/// The first index at or after `i` whose byte cannot stand in a segment, or
/// `b.len()`.
#[inline]
fn segment_end(b: &[u8], mut i: usize) -> usize {
    while i < b.len() {
        let w = word_at(b, i);
        let other = !(hex_bytes(w) | dash_bytes(w)) & HIGH;
        if other != 0 {
            return b.len().min(i + (other.trailing_zeros() / 8) as usize);
        }
        i += WORD;
    }
    b.len()
}

/// Every segment of `bytes` that holds a run of [`MIN_RUN`] or more hex
/// digits, as it lies in `bytes`: every segment that can hold a token.
/// `bytes` is a whole line, or a stretch of one whose neighbouring bytes in
/// the line cannot stand in a segment.
pub(super) fn for_each_segment(bytes: &[u8], mut f: impl FnMut(&[u8])) {
    let mut from = 0;
    while let Some(run) = next_run(bytes, from) {
        let mut start = run;
        while start > 0 && in_segment(bytes[start - 1]) {
            start -= 1;
        }
        let end = segment_end(bytes, run + MIN_RUN);
        f(&bytes[start..end]);
        // `bytes[end]` closes the segment, so it is no hex digit.
        from = end + 1;
    }
}

/// [`segment_tokens`] of a segment as it lies in its line, lowercased into
/// `scratch` first if it holds an uppercase digit.
pub(super) fn lowered_segment_tokens(seg: &[u8], scratch: &mut Vec<u8>, f: &mut impl FnMut(&[u8])) {
    // A fold has no early exit, so it is compiled to whole-vector tests.
    let upper = seg
        .iter()
        .fold(false, |upper, b| upper | b.is_ascii_uppercase());
    let seg = if upper {
        scratch.clear();
        scratch.extend(seg.iter().map(u8::to_ascii_lowercase));
        &scratch[..]
    } else {
        seg
    };
    if seg.len() <= SHORT {
        short_segment_tokens(seg, f);
    } else {
        segment_tokens(seg, f);
    }
}

/// Longest segment [`short_segment_tokens`] takes: one bit of a `u64` a byte.
const SHORT: usize = 64;

/// A UUID window's dashes, as bits of a mask whose bit 0 is the window's
/// first byte.
const UUID_DASH_BITS: u64 = {
    let mut bits = 0;
    let mut i = 0;
    while i < UUID_DASHES.len() {
        bits |= 1 << UUID_DASHES[i];
        i += 1;
    }
    bits
};

/// A UUID window's bytes, as bits of the same mask.
const UUID_WINDOW: u64 = (1 << UUID_LEN) - 1;

/// [`segment_tokens`] of a lowercased segment of at most [`SHORT`] bytes, read
/// from a mask of its dashes: its runs lie between set bits, and a window is
/// a UUID when its bits of the mask are exactly [`UUID_DASH_BITS`].
fn short_segment_tokens(seg: &[u8], f: &mut impl FnMut(&[u8])) {
    let dashes = seg
        .iter()
        .enumerate()
        .fold(0u64, |m, (i, &b)| m | (u64::from(b == b'-') << i));
    let is_uuid =
        |at: usize| at + UUID_LEN <= seg.len() && (dashes >> at) & UUID_WINDOW == UUID_DASH_BITS;
    let mut rest = dashes;
    let mut start = 0;
    loop {
        let end = match rest {
            0 => seg.len(),
            _ => rest.trailing_zeros() as usize,
        };
        let run = &seg[start..end];
        let opens_uuid = run.len() >= FIRST_GROUP && {
            let at = end - FIRST_GROUP;
            let found = is_uuid(at);
            if found {
                f(&seg[at..at + UUID_LEN]);
            }
            found
        };
        if run.len() >= MIN_RUN && mixed(run) {
            let is_uuid_group = (run.len() == FIRST_GROUP && opens_uuid)
                || (run.len() == LAST_GROUP && end >= UUID_LEN && is_uuid(end - UUID_LEN));
            if !is_uuid_group {
                f(run);
            }
        }
        if rest == 0 {
            return;
        }
        rest &= rest - 1;
        start = end + 1;
    }
}

/// Whether `s`, a lowercased segment or a suffix of one, starts with a UUID.
///
/// Every byte of a segment is a hex digit or a dash, so this is
/// [`super::uuid_at`] with only the dashes to check: one at each offset in
/// [`UUID_DASHES`] and none elsewhere in the window.
#[inline]
fn segment_uuid_at(s: &[u8]) -> bool {
    s.len() >= UUID_LEN
        && UUID_DASHES.iter().all(|&i| s[i] == b'-')
        && s[..UUID_LEN].iter().filter(|&&b| b == b'-').count() == UUID_DASHES.len()
}

/// Every token in one segment: a maximal run of lowercased hex digits and
/// dashes, bounded in its line by other bytes or by the line's edges.
///
/// The segment's dash-free stretches are its line's maximal hex runs. A UUID
/// window's first group is the last eight digits of a run that a dash ends,
/// so each run of eight or more is tested for a window at that one offset.
fn segment_tokens(seg: &[u8], f: &mut impl FnMut(&[u8])) {
    if seg.len() < MIN_RUN {
        return;
    }
    let mut start = 0;
    for run in seg.split(|&b| b == b'-') {
        let end = start + run.len();
        let opens_uuid = run.len() >= FIRST_GROUP && {
            let at = end - FIRST_GROUP;
            let found = segment_uuid_at(&seg[at..]);
            if found {
                f(&seg[at..at + UUID_LEN]);
            }
            found
        };
        if run.len() >= MIN_RUN && mixed(run) {
            let is_uuid_group = (run.len() == FIRST_GROUP && opens_uuid)
                || (run.len() == LAST_GROUP
                    && end >= UUID_LEN
                    && segment_uuid_at(&seg[end - UUID_LEN..]));
            if !is_uuid_group {
                f(run);
            }
        }
        start = end + 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::token::is_hex;

    /// Every byte value, in every position of a word, is classified as the
    /// byte-at-a-time tests classify it.
    #[test]
    fn word_classes_match_the_byte_tests() {
        for b in 0..=u8::MAX {
            for pos in 0..WORD {
                for fill in [0u8, b'0', b'-', b'f', b'G', 0xff] {
                    let mut bytes = [fill; WORD];
                    bytes[pos] = b;
                    let w = u64::from_le_bytes(bytes);
                    let (hex, dash) = (hex_bytes(w), dash_bytes(w));
                    for (i, &c) in bytes.iter().enumerate() {
                        let bit = 0x80u64 << (8 * i);
                        assert_eq!(hex & bit != 0, is_hex(c), "hex {c:#04x} at {i}");
                        assert_eq!(dash & bit != 0, c == b'-', "dash {c:#04x} at {i}");
                    }
                }
            }
        }
    }

    /// The start of the leftmost maximal run of `MIN_RUN` hex digits at or
    /// after `from`, one byte at a time.
    fn next_run_bytewise(b: &[u8], from: usize) -> Option<usize> {
        let mut start = from;
        for (i, &c) in b.iter().enumerate().skip(from) {
            if !is_hex(c) {
                start = i + 1;
            } else if i + 1 - start >= MIN_RUN {
                return Some(start);
            }
        }
        None
    }

    /// Runs of every length at every offset from a word boundary, including
    /// ones the end of the input cuts short.
    #[test]
    fn a_run_is_found_wherever_it_lies() {
        for len in 0..40 {
            for at in 0..20 {
                for lead in [b' ', b'-', b'g', 0xc3] {
                    let mut b = vec![lead; at];
                    b.extend((0..len).map(|i| b"0a9F"[i % 4]));
                    for tail in [&b""[..], b" ", b"-x", b"zzzzzzzzzzzz"] {
                        let mut line = b.clone();
                        line.extend_from_slice(tail);
                        for from in 0..=at.min(line.len()) {
                            if from > 0 && is_hex(line[from - 1]) {
                                continue;
                            }
                            assert_eq!(
                                next_run(&line, from),
                                next_run_bytewise(&line, from),
                                "{line:?} from {from}"
                            );
                        }
                    }
                }
            }
        }
    }

    /// Segments of every length up to [`SHORT`], dense with dashes, runs of
    /// every length and UUID windows, overlapping ones included.
    #[test]
    fn a_short_segment_yields_what_any_segment_does() {
        let mut state = 0x243f_6a88_85a3_08d3u64;
        let mut next = move |n: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % n as u64) as usize
        };
        let uuid = b"0123abcd-0123-abcd-0123-0123456789ab";
        let mut checked = 0;
        while checked < 200_000 {
            let mut seg = Vec::new();
            while seg.len() < SHORT {
                match next(6) {
                    0 => seg.push(b'-'),
                    1 => seg.extend_from_slice(&uuid[next(uuid.len())..]),
                    2 => seg.extend_from_slice(&uuid[..next(uuid.len() + 1)]),
                    _ => seg.extend((0..1 + next(14)).map(|_| b"0123456789abcdef"[next(16)])),
                }
            }
            for len in [next(SHORT + 1), SHORT] {
                let seg = &seg[..len];
                let (mut short, mut any) = (Vec::new(), Vec::new());
                short_segment_tokens(seg, &mut |t| short.push(t.to_vec()));
                segment_tokens(seg, &mut |t| any.push(t.to_vec()));
                assert_eq!(short, any, "{:?}", String::from_utf8_lossy(seg));
                checked += 1;
            }
        }
    }

    #[test]
    fn a_segment_ends_at_the_first_byte_outside_it() {
        let line = b"0123456789abcdef-0123-ABCDEF0123 x";
        for i in 0..=line.len() {
            let want = (i..line.len())
                .find(|&j| !in_segment(line[j]))
                .unwrap_or(line.len());
            assert_eq!(segment_end(line, i), want, "from {i}");
        }
        assert_eq!(segment_end(b"0123456789", 3), 10);
    }
}
