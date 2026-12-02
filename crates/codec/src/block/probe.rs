//! Deciding whether a block can hold a needle, without decoding a row.
//!
//! `--contains` costs a full decode of every block because nothing tells the
//! scan which blocks are worth opening. This walk answers that question from
//! the payload's string columns alone: it decompresses them, tests the values
//! they hold, and never builds an `Event`, never touches the timestamp,
//! severity or resource streams, and never runs the row loop.
//!
//! # Why it cannot simply search the compressed bytes
//!
//! Most encodings do not store the text they render. A front-coded column
//! stores each value as a shared prefix length plus a tail, so `node-001`
//! followed by `node-002` is stored as `node-001` and `(7, "2")`: the bytes
//! `node-002` appear nowhere in the column. A UUID is sixteen raw bytes and
//! grows its dashes when rendered. An integer is a varint, not its digits.
//!
//! Searching the raw bytes would therefore miss values that really are
//! there, prune a block that really does hold a match, and report success.
//! Every branch below either tests the *rendered* form or answers "keep the
//! block".
//!
//! # The rule
//!
//! [`block_may_contain`] returns `true` when the block **must be opened**,
//! and that is the safe answer: a `true` costs a decode that finds nothing,
//! a wrong `false` loses rows silently. Every path that cannot decide
//! returns `true`.
//!
//! A rendered row is its template's literal text with values substituted,
//! so a needle can be in a literal, in a value, or spanning the join
//! between them. The third is why a value test alone is not enough: for
//! `cart <*> flushed by node-<*>.eu-west-<*>`, the needle `node-0` is in no
//! template and no value, and matches tens of thousands of rows.

use crate::column::{
    decode_dict, GlobalSource, VT_BOOL, VT_CONST, VT_DEC, VT_DICT, VT_DUR, VT_HEX, VT_INT,
    VT_INT_DELTA, VT_INT_FOR, VT_IPV4, VT_RAW, VT_UUID,
};
use crate::drain::{template_literals, MAX_CARRY};
use crate::error::Result;
use crate::varint::Reader;
use memchr::memmem;

use super::codecs::{decompress_column, ZDicts};
use super::decode::{read_preamble, StackSource, TemplateSource};
use super::format::{
    GK_OVERFLOW, ROLE_BODYOTHER, ROLE_DICT, ROLE_OVERFLOW, ROLE_STACKHASH, ROLE_VAR,
};

/// Can any rendered row of this block contain `needle`?
///
/// `true` means "open it" and is always safe. `false` is a promise that no row
/// in the block contains the needle, and is only returned when every literal,
/// every value and every frame block has been accounted for.
///
/// Reads only the string-bearing columns; every other column is stepped over
/// by its `stored_len` without being decompressed, exactly as
/// [`super::decode_refs`] does.
pub fn block_may_contain<T, S>(
    buf: &[u8],
    needle: &str,
    templates: &T,
    stacks: &S,
    dicts: &ZDicts,
    global: &dyn GlobalSource,
) -> Result<bool>
where
    T: TemplateSource + ?Sized,
    S: StackSource + ?Sized,
{
    // The empty needle is in every row, and a needle past the carry window is
    // one `TemplateMatcher` declines to judge, so the scan must see the block
    // either way.
    if needle.is_empty() || needle.len() > MAX_CARRY {
        return Ok(true);
    }

    // One searcher for the fixed needle, built above the walk and reused by
    // every whole-body search in it. Nothing else in this file may build
    // one: the searcher has a setup cost, and the walk asks the same
    // question of thousands of columns.
    //
    // Built once per block because this is the codec's entry point and the
    // caller hands it a `&str`, so a block is as far up as the signature
    // reaches. See ADR 0010.
    //
    // Not used for the per-value walk in `Seams::hit`: on ~100-byte values
    // the per-call overhead is the whole cost.
    let finder = memmem::Finder::new(needle);

    let mut r = Reader::new(buf);
    let p = read_preamble(&mut r)?;
    if p.n_events > renderable_rows(buf.len()) {
        return Ok(true);
    }

    // The literals first: they're already in memory, one hit ends the walk
    // before a column is decompressed, and what they don't answer outright they narrow; see [`Seams`].
    let mut seams = Seams::default();
    for id in &p.rank_to_id {
        let Some(text) = templates.text(*id) else {
            // A template this block cites and the caller cannot resolve. The
            // decode would fail on it; deciding it here would be guessing.
            return Ok(true);
        };
        let lits = template_literals(text)?;
        if lits.iter().any(|l| l.contains(needle)) {
            return Ok(true);
        }
        if seams.learn_template(&lits, needle) {
            return Ok(true);
        }
    }

    // One dictionary per block, shared by every `VT_DICT` column in it, so
    // testing it once covers all of them.
    let mut dict: Vec<String> = Vec::new();
    let mut hashes: Vec<u64> = Vec::new();
    let mut pending: Vec<(usize, Vec<u8>)> = Vec::new();

    for c in &p.columns {
        let data = r.take(c.stored_len)?;
        let wanted = matches!(
            c.role,
            ROLE_DICT | ROLE_VAR | ROLE_OVERFLOW | ROLE_BODYOTHER | ROLE_STACKHASH
        );
        if !wanted {
            continue;
        }
        let bytes = decompress_column(data, c.role, c.codec, c.zid, c.raw_len, dicts)?;
        match c.role {
            ROLE_DICT => dict = decode_dict(&bytes, global)?,
            ROLE_STACKHASH => {
                let (chunks, _) = bytes.as_chunks::<8>();
                hashes.extend(chunks.iter().map(|h| u64::from_le_bytes(*h)));
            }
            // A body the caller renders itself: length-prefixed opaque
            // bytes, written verbatim, so a byte search is exact here.
            // `ROLE_OVERFLOW` is NOT this: it goes through
            // `encode_str_column` like any variable, so it can be
            // dictionary- or front-coded, and a byte search would miss values; it takes the typed path below.
            ROLE_BODYOTHER => {
                if finder.find(&bytes).is_some() {
                    return Ok(true);
                }
            }
            // Held until the dictionary is known: a `VT_DICT` column is ids
            // into it, and the directory doesn't promise which column came
            // first. The row count is the group's, not the column's byte
            // length: a variable-length encoding has no relation between the two.
            _ => {
                // `ROLE_VAR` is addressed by group; `ROLE_OVERFLOW` is one
                // column for the whole overflow group, so its rows are that
                // group's. Falling back to the block's event count is the
                // conservative direction: too many rows renders values that do
                // not exist and can only produce a false `true`.
                let rows = match c.role {
                    ROLE_OVERFLOW => p
                        .groups
                        .iter()
                        .find(|g| g.gkind == GK_OVERFLOW)
                        .map(|g| g.n_rows)
                        .unwrap_or(p.n_events),
                    _ => p
                        .groups
                        .get(c.group as usize)
                        .map(|g| g.n_rows)
                        .unwrap_or(p.n_events),
                };
                pending.push((rows, bytes));
            }
        }
    }

    // Packed once for the whole scan, not per column, for the same reason
    // the decode path packs it: the last-resort arm renders values, and a run table can be dictionary-coded.
    let packed = crate::column::PackedStrs::new(&dict);
    if dict.iter().any(|v| seams.hit(v, needle)) {
        return Ok(true);
    }
    for (rows, bytes) in &pending {
        if column_may_contain(bytes, *rows, &dict, &packed, needle, &finder, &seams)? {
            return Ok(true);
        }
    }

    // Frame blocks live in a side table, not in the payload. Every block in a
    // corpus with stack traces carries some, so answering "cannot tell" here
    // would keep every block and the whole walk would be worth nothing.
    hashes.sort_unstable();
    hashes.dedup();
    for h in hashes {
        match stacks.frames(h) {
            Some(f) => {
                if f.contains(needle) {
                    return Ok(true);
                }
            }
            // A frame block the caller cannot resolve; the decode would fail.
            None => return Ok(true),
        }
    }

    Ok(false)
}

/// The most rows this walk will render a column at before it gives up and
/// keeps the block.
///
/// Every other reader of a column gets its row count from a stream it has
/// counted: `decode_block_filtered` takes `n_live` from the REPEAT bits it
/// really read and refuses a group table that doesn't add up to it. This
/// walk reads none of those streams, since not reading them is why it's
/// cheap, so the row count it hands `decode_str_column_packed` is the
/// block's own word for it, and a forged one is a `Vec::with_capacity` of
/// that many slots and a rendered value per slot. `n_events` is the one
/// count in the format that can't be bounded by the bytes it was read from,
/// so there's nothing here to check it against.
///
/// It doesn't have to be checked, because this file already has an answer
/// for a question it can't decide: keep the block. That costs a decode
/// which finds nothing, and the decode is the reader that *can* count the
/// rows, so the forgery is reported there, not believed here.
///
/// The slope, 64 events per stored byte, sits well above the density of any
/// real block. The floor covers a small block written with a large
/// `block_events` setting, which, since that setting is bounded nowhere,
/// is exactly the case a constant on its own would get wrong.
fn renderable_rows(block_len: usize) -> usize {
    (1 << 16).max(block_len.saturating_mul(64))
}

/// What a match spanning a template seam would need from a value.
///
/// A rendered row is `literal, value, literal, value, ...`, so a needle can
/// land wholly inside one piece or across the boundary between two. The
/// second case is why testing literals and values separately is unsound:
/// for `cart <*> flushed by node-<*>`, the needle `node-0` is in no literal
/// and no value, and matches tens of thousands of rows.
///
/// Keeping a block whenever a literal ends with *any* prefix of the needle
/// would be sound and useless: at one character that is any literal ending
/// with the needle's first letter, which on English log text is almost all
/// of them, so it would keep almost every block for almost every needle.
///
/// A seam has two sides, and both have to hold. `node-0` splits as
/// `node-` + `0`: a literal really does end with `node-`, **and** a value
/// really does start with `0`. For `e250822d-...` a literal ends with `e`,
/// but no value starts with `250822d-...`, so there is no seam and the block
/// goes. This type carries the second halves so the value pass can check them.
#[derive(Default)]
pub(super) struct Seams<'a> {
    /// A value starting with one of these finishes a match that began in a
    /// literal.
    starts: Vec<&'a str>,
    /// A value ending with one of these finishes a match that ends in a
    /// literal.
    ends: Vec<&'a str>,
}

impl<'a> Seams<'a> {
    /// No seam was learned, so a value can only match by holding the needle
    /// outright, which a search of the packed buffer already answers.
    pub(super) fn is_empty(&self) -> bool {
        self.starts.is_empty() && self.ends.is_empty()
    }

    /// Learn every seam one template declares, and say whether the question is
    /// already settled for it.
    ///
    /// Takes the whole segment list, not one literal at a time, because
    /// **position decides what an empty segment means**, and getting that
    /// wrong is a lost row, not a slow query.
    ///
    /// [`crate::drain::template_literals`] returns one segment more than the
    /// template has values: `lits[i]` is the fixed text before value `i`,
    /// and `lits[n]` the text after the last one. An empty segment at
    /// either end only says the template begins or ends with a value, which
    /// most templates do. An **interior** empty segment means something
    /// else: two values *abut* with no text between them. `mask` writes
    /// those whenever two captures touch: `key="abc"12` masks to
    /// `key=<*><*>`.
    ///
    /// A needle can then span the join between two values, in neither value
    /// and in no literal: `key="abc"12 done` holds `c"1`, a suffix of one
    /// value and a prefix of the next. [`Seams`] only learns from literals,
    /// so it has nothing to record for a join with no literal in it, and
    /// the only sound answer is to keep the template. That's the same
    /// answer [`Seams::learn`] already gives for a literal lying strictly
    /// inside the needle, which is what an empty interior segment is: it
    /// needs a needle of at least two bytes for there to be an interior
    /// position at all, and a one-byte needle can't span a join anyway.
    pub(super) fn learn_template(&mut self, lits: &[String], needle: &'a str) -> bool {
        for (i, lit) in lits.iter().enumerate() {
            if lit.is_empty() {
                if needle.len() > 1 && i > 0 && i + 1 < lits.len() {
                    return true;
                }
                continue;
            }
            if self.learn(lit, needle) {
                return true;
            }
        }
        false
    }

    /// Learn what `literal` would need from a value, and say whether the
    /// question is already settled.
    ///
    /// Returns `true` when the literal lies wholly inside the needle. Then the
    /// match spans *two* seams with a whole piece between them, which needs a
    /// value on each side and is rare enough not to be worth the bookkeeping:
    /// keep the block and let the scan decide.
    ///
    /// Call [`Seams::learn_template`], not this: an empty literal is
    /// declined here because this signature can't tell the empty segment at
    /// the end of `<#> done` (which means nothing) from the one in the
    /// middle of `key=<*><*>` (which means two values abut and the template
    /// must be kept). Only the segment's position separates them, and only
    /// the caller with the whole list has it.
    pub(super) fn learn(&mut self, literal: &str, needle: &'a str) -> bool {
        if literal.is_empty() {
            return false;
        }
        // Only a literal lying *strictly inside* the needle settles it: the
        // match would then need a value before it and a value after it, two
        // seams at once. A literal that's merely a prefix or suffix of the
        // needle is the ordinary one-seam case, and the loop below records what it needs.
        if needle
            .match_indices(literal)
            .any(|(i, _)| i > 0 && i + literal.len() < needle.len())
        {
            return true;
        }
        let max = literal.len().min(needle.len() - 1);
        for k in 1..=max {
            // `literal` ends the match's first half, a value must start the
            // second.
            if needle.is_char_boundary(k) && literal.ends_with(&needle[..k]) {
                // Deduplicated on the way in: this is a cost concern, not
                // tidiness. Every entry pushed is one of the needle's own
                // substrings, so the distinct set is at most `needle.len()
                // - 1`, but pushes are one per literal and a block can cite
                // over ten thousand templates. `hit` tests every value in
                // every column against the whole list, so a duplicate
                // costs one test per value in the block; a linear scan this short is cheaper than a set.
                if !self.starts.contains(&&needle[k..]) {
                    self.starts.push(&needle[k..]);
                }
            }
            // ...and the mirror: a value ends the first half, `literal`
            // starts the second.
            let cut = needle.len() - k;
            if needle.is_char_boundary(cut)
                && literal.starts_with(&needle[cut..])
                && !self.ends.contains(&&needle[..cut])
            {
                self.ends.push(&needle[..cut]);
            }
        }
        false
    }

    /// Does this value contain the needle, or take part in a seam?
    ///
    /// "Take part in", not "complete": a needle can cross more than one
    /// seam. `handled task 137 ` spans the literal `...handled task `, the
    /// value `137`, and the beginning of the next literal ` in `. The value
    /// neither contains the needle nor starts with the whole remainder
    /// (`137` is not `137 `), so a rule that demanded completion here would
    /// rule the template out and drop a row that matches.
    ///
    /// So a value also takes part when it is a *prefix* of what the seam
    /// still needs, meaning the match runs off its end into the literal
    /// beyond. That over-approximates (a value can look like a continuation
    /// without the next literal agreeing), but over-approximating keeps
    /// blocks and templates, which costs a test and never a row.
    pub(super) fn hit(&self, value: &str, needle: &str) -> bool {
        // An empty value supplies no character of the needle, so it can
        // neither hold it nor complete a seam. Without this it does both:
        // `b.starts_with("")` and `a.ends_with("")` are true of every
        // string, so a single empty entry in the block dictionary would
        // answer "may contain" for every needle that formed any seam at
        // all, and log corpora almost always have one.
        //
        // Without this guard, a needle that matches nothing still probes
        // and then decodes every block: the prune isn't weakened, it's switched off entirely by one empty string.
        if value.is_empty() {
            return false;
        }
        value.contains(needle)
            || self
                .starts
                .iter()
                .any(|b| value.starts_with(b) || b.starts_with(value))
            || self
                .ends
                .iter()
                .any(|a| value.ends_with(a) || a.ends_with(value))
    }

    /// Every string a value would have to hold some part of. The shape tests
    /// rule a column out only if *none* of these could occur in it.
    fn targets<'b>(&'b self, needle: &'b str) -> impl Iterator<Item = &'b str> {
        std::iter::once(needle)
            .chain(self.starts.iter().copied())
            .chain(self.ends.iter().copied())
    }
}

/// Could any value this column renders contain `needle`?
///
/// The tag is read from the body, not from the directory's `vtype`, which
/// is documented as descriptive: a wrong directory entry must not be able
/// to change how a column is read.
///
/// `finder` is `needle` again, prepared once by [`block_may_contain`] for
/// the searches over whole column bodies. Both are passed because the two
/// aren't interchangeable: the shape tests below ask about the needle's
/// *characters*, which a searcher can't answer.
fn column_may_contain(
    bytes: &[u8],
    n_rows: usize,
    dict: &[String],
    packed: &crate::column::PackedStrs,
    needle: &str,
    finder: &memmem::Finder<'_>,
    seams: &Seams<'_>,
) -> Result<bool> {
    let Some(&tag) = bytes.first() else {
        return Ok(false);
    };
    // A column can be ruled out only if none of the strings a value might
    // have to hold could occur in it at all. The seam halves count: a
    // needle full of letters can still have a digits-only tail a number column could start with.
    let fits = |ok: fn(char) -> bool| seams.targets(needle).any(|t| t.chars().all(ok));
    match tag {
        // Every value is a dictionary entry, and the dictionary was tested
        // whole (seams included) before this ran.
        VT_DICT => Ok(false),
        // The bytes are the text. A hit spanning two adjacent values is a
        // false positive, which costs a decode and never loses a row. Seam
        // halves are prefixes and suffixes of values, so a plain byte search
        // covers them too.
        VT_CONST | VT_RAW => Ok(finder.find(bytes).is_some()
            || seams
                .targets(needle)
                .any(|t| t != needle && contains_bytes(bytes, t))),
        VT_INT | VT_INT_DELTA | VT_INT_FOR if !fits(digit_or_sign) => Ok(false),
        VT_DEC | VT_DUR if !fits(|c| digit_or_sign(c) || c == '.') => Ok(false),
        VT_IPV4 if !fits(|c| c.is_ascii_digit() || c == '.') => Ok(false),
        VT_UUID if !fits(|c| c.is_ascii_hexdigit() || c == '-') => Ok(false),
        VT_HEX if !fits(|c| c.is_ascii_hexdigit()) => Ok(false),
        VT_BOOL => Ok(seams
            .targets(needle)
            .any(|t| "true".contains(t) || "false".contains(t))),
        // Rendering is the only sound answer left. It allocates, so it's
        // last, after every cheap test above.
        //
        // The walk is over the column's distinct values, not its rows,
        // because the question is "does any value take part in a match",
        // and a value repeated across a thousand rows answers it the same
        // way each time. `StrColumn`'s distinct-value shape exists for this
        // call; no other caller reaches for it.
        //
        // `distinct_owned` leaves out values a column takes from the block
        // dictionary, sound for the same reason the `VT_DICT` arm above
        // returns `false` outright: the dictionary was tested whole, seams
        // included, before any column was looked at. That matters for
        // `VT_RLE`, whose run table can itself be dictionary-coded: such a
        // column owns no values at all and is decided without a test.
        _ => {
            let col = crate::column::decode_str_column_packed(bytes, n_rows, dict, packed)?;
            // One search over the packed buffer, not one per value.
            // `StrColumn` stores a column's owned values end to end in a
            // single allocation, so one search answers the whole column. A
            // needle inside any value is inside the buffer; a hit spanning
            // two adjacent values is a false positive, which costs a decode
            // and never loses a row. Uses the `finder` prepared once per
            // block in `block_may_contain`.
            //
            // Searching the bytes, not the `str`, is not a widening: the
            // needle is a `&str`, so every match it finds begins and ends
            // on a UTF-8 boundary of the buffer, giving the same answer
            // `str::contains` would.
            if finder.find(col.packed_str().as_bytes()).is_some() {
                return Ok(true);
            }
            // The seam halves have to be tested against value *boundaries*
            // ("starts with", "ends with"), so they can't come from a
            // buffer that's thrown the boundaries away. Only a needle that
            // formed a seam pays for this walk; one that formed none is decided by the single search above.
            if seams.is_empty() {
                return Ok(false);
            }
            let any = col.distinct_owned().any(|v| seams.hit(v, needle));
            Ok(any)
        }
    }
}

fn digit_or_sign(c: char) -> bool {
    c.is_ascii_digit() || c == '-'
}

/// A substring search over bytes that may not be valid UTF-8 anywhere but
/// at the match. A `VT_CONST` or `VT_RAW` body holds values written
/// verbatim with nothing between them, so this can't go through `str`.
///
/// What remains for it after [`block_may_contain`] built a `Finder`: the
/// *seam halves*. Those are prefixes and suffixes of the needle, not the
/// needle itself, a different string per call, so there's nothing to
/// amortise a prepared searcher over; `memmem::find` is the right entry
/// point, building the searcher, searching once and dropping it.
///
/// This search is O(haystack), where a window-by-window compare with no
/// skip table is O(haystack * needle). It runs over whole `VT_CONST` and
/// `VT_RAW` column bodies and every `ROLE_BODYOTHER` body in the block,
/// which is where the probe's search time is spent.
///
/// The probe can still be a net loss, and is off by default: a needle that
/// prunes every block a query touches can still leave the query slower for
/// having asked, since the probe runs on the calling thread while the
/// decode it replaces runs across many. That's structural, not something a
/// faster search fixes here.
fn contains_bytes(haystack: &[u8], needle: &str) -> bool {
    memmem::find(haystack, needle.as_bytes()).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::column::PackedStrs;

    /// Every haystack shape the two searches have to agree on. Shared by the
    /// two tests below so neither can be widened without the other seeing it.
    ///
    /// Chosen for the ways a skip table or a SIMD prefilter can go wrong,
    /// not for coverage of the log format: a match at offset zero and at
    /// the last possible offset, a needle one byte longer than the
    /// haystack, false starts that share the needle's first byte, a needle
    /// whose bytes repeat so the shift isn't the needle's length, and a
    /// match sitting between two bytes that aren't valid UTF-8 (the case
    /// `contains_bytes` exists for, and the one a `str` search can't be asked at all).
    const HAYSTACKS: &[&[u8]] = &[
        b"",
        b"a",
        b"node-001node-002",
        b"nnnnnnnnnnnnnnnx",
        b"xnnnnnnnnnnnnnnn",
        b"aaaaaaaaaaaaaaaa",
        b"cart 9 flushed by node-0",
        b"\xff\xfenode-0\xff\x00\xfe",
        b"\x00\x00\x00\x00\x00\x00",
    ];

    const NEEDLES: &[&str] = &[
        "a",
        "n",
        "x",
        "nx",
        "nn",
        "nnn",
        "node-0",
        "node-002",
        "cart",
        "\u{0}",
        "zzzz",
        "node-0000000000000000000",
    ];

    /// `contains_bytes` answers exactly what a naive window-by-window scan does.
    ///
    /// `haystack.windows(n.len()).any(|w| w == n)` and `memmem::find` are
    /// two implementations of one rule, and two implementations of one rule
    /// can drift apart. A search that skips too far is a missed value, a
    /// missed value is a pruned block, and a pruned block is rows that
    /// silently don't come back: the exact failure the module docs above
    /// say this file exists to avoid.
    ///
    /// The empty needle is excluded, not asserted: the asymmetry is real,
    /// `windows(0)` panics where `memmem::find` returns `Some(0)`. Both are
    /// unreachable, since `block_may_contain` returns `true` for an empty
    /// needle before anything is decompressed, and every seam half is at
    /// least one byte by construction. Left out here so this test can't be
    /// read as a promise that the two agree there, because they don't.
    #[test]
    fn the_byte_search_is_the_naive_scan_it_replaced() {
        fn naive(haystack: &[u8], needle: &str) -> bool {
            let n = needle.as_bytes();
            haystack.windows(n.len()).any(|w| w == n)
        }
        for &h in HAYSTACKS {
            for &n in NEEDLES {
                assert!(!n.is_empty(), "the empty needle is excluded, see above");
                assert_eq!(
                    contains_bytes(h, n),
                    naive(h, n),
                    "haystack {h:?}, needle {n:?}"
                );
            }
        }
    }

    /// ...and searching a packed buffer's bytes answers what `str::contains`
    /// does.
    ///
    /// The last-resort arm hands the finder `col.packed_str().as_bytes()`,
    /// asking a byte question, not a `str` one. That's sound because the
    /// needle is a `&str`, so every match it can find begins and ends on a
    /// UTF-8 boundary, but "sound because of an argument" is worth one
    /// assertion, and multi-byte characters are where such an argument goes
    /// wrong. Only the valid-UTF-8 haystacks above can be asked this, which
    /// is why the two tests share a list instead of each carrying their own.
    #[test]
    fn the_packed_search_is_the_str_search_it_replaced() {
        let utf8: Vec<&str> = HAYSTACKS
            .iter()
            .filter_map(|h| std::str::from_utf8(h).ok())
            .chain(["café au lait", "日本語 node-0 テスト", "e250822d-1417"])
            .collect();
        assert!(utf8.len() > 6, "the shared list must still hold text");
        for h in utf8 {
            for &n in NEEDLES.iter().chain(["é", "本語", "café"].iter()) {
                assert_eq!(
                    memmem::Finder::new(n).find(h.as_bytes()).is_some(),
                    h.contains(n),
                    "haystack {h:?}, needle {n:?}"
                );
            }
        }
    }

    /// A seam has two sides, and the guard must learn both of them.
    ///
    /// Keeping a block on the first side alone would, on English log text,
    /// keep it for any literal ending with the needle's first letter: so
    /// everything, for every needle.
    #[test]
    fn a_seam_records_what_a_value_would_have_to_supply() {
        // `node-0` really can span `...node-` and a value starting `0`.
        let mut s = Seams::default();
        assert!(!s.learn("node-", "node-0"));
        assert!(s.starts.contains(&"0"), "{:?}", s.starts);
        assert!(s.hit("043", "node-0"), "a value starting 0 completes it");
        assert!(!s.hit("777", "node-0"), "a value starting 7 does not");

        // A literal ending with the needle's first letter, but no value
        // that continues it: this must not, by itself, be reason enough to
        // keep the block.
        let mut s = Seams::default();
        assert!(!s.learn("the queue", "e250822d-1417"));
        assert!(!s.hit("api", "e250822d-1417"));
        assert!(!s.hit("0ca2", "e250822d-1417"));
        // ...and a value that really does continue it still hits.
        assert!(s.hit("250822d-1417", "e250822d-1417"));
    }

    /// The mirror: the match starts in a value and finishes in a literal.
    #[test]
    fn a_seam_is_learned_from_either_side() {
        let mut s = Seams::default();
        assert!(!s.learn(" flushed", "043 flush"));
        assert!(s.hit("043", "043 flush"), "a value ending 043 completes it");
        assert!(!s.hit("999", "043 flush"));
    }

    /// Two values that abut have no literal between them for a seam to be
    /// learned from, so the template has to be kept whole.
    ///
    /// `mask` writes an empty segment wherever two captures touch, and the
    /// needle can then be a suffix of one value plus a prefix of the next,
    /// in no literal and in neither value. Declining the empty segment as
    /// an ordinary empty literal would leave `hit` with only
    /// `value.contains` and rule out every row of the template unbuilt.
    #[test]
    fn two_values_that_abut_keep_the_template() {
        // `key="abc"12 done` masks to `key=<*><*> done`, whose segments are
        // ["key=", "", " done"] -- and the rendered row holds `c"1`.
        let lits = template_literals("key=<*><*> done").expect("segments");
        assert_eq!(lits, vec!["key=", "", " done"], "the shape under test");
        let mut s = Seams::default();
        assert!(
            s.learn_template(&lits, "c\"1"),
            "a needle spanning two abutting values must keep the template"
        );
    }

    /// ...and the empty segments every other template has must not.
    ///
    /// A template that begins or ends with a value has an empty segment too,
    /// and it means nothing. Keeping on those would keep almost every
    /// template for almost every needle, and the seam guard would be worth
    /// nothing.
    #[test]
    fn an_empty_segment_at_either_end_settles_nothing() {
        for text in ["<#> done", "task <#>", "<#>", "<#> a <#>"] {
            let lits = template_literals(text).expect("segments");
            let mut s = Seams::default();
            assert!(
                !s.learn_template(&lits, "zqx"),
                "{text:?} has no abutting values, segments {lits:?}"
            );
        }
        // A one-byte needle lies wholly inside one piece, so it cannot span a
        // join even where there is one.
        let lits = template_literals("key=<*><*> done").expect("segments");
        let mut s = Seams::default();
        assert!(!s.learn_template(&lits, "c"));
    }

    /// A literal swallowed by the needle needs a value on each side, which is
    /// rare enough to answer by keeping the block.
    #[test]
    fn a_literal_inside_the_needle_settles_it() {
        let mut s = Seams::default();
        assert!(s.learn(" in ", "043 in 12"));
    }

    /// A needle that shares no character set with a column cannot be in it,
    /// and that has to be decided without rendering a single row.
    #[test]
    fn a_needle_of_the_wrong_shape_rules_a_column_out() {
        let dict: Vec<String> = Vec::new();
        // A varint column of integers cannot render a letter.
        let ints = [VT_INT, 0x02, 0x04];
        assert!(!column_may_contain(
            &ints,
            2,
            &dict,
            &PackedStrs::new(&dict),
            "cart",
            &memmem::Finder::new("cart"),
            &Seams::default()
        )
        .unwrap());
        // ...but a digit run could be in one, so it must be rendered.
        assert!(column_may_contain(
            &ints,
            2,
            &dict,
            &PackedStrs::new(&dict),
            "1",
            &memmem::Finder::new("1"),
            &Seams::default()
        )
        .unwrap());
        // A hex column cannot render 'z'.
        let hex = [VT_HEX, 0x00, 0x00];
        assert!(!column_may_contain(
            &hex,
            0,
            &dict,
            &PackedStrs::new(&dict),
            "zz",
            &memmem::Finder::new("zz"),
            &Seams::default()
        )
        .unwrap());
    }

    /// A dictionary column adds nothing: the dictionary is tested whole, once
    /// per block, before any column is looked at.
    #[test]
    fn a_dict_column_defers_to_the_dictionary() {
        let dict = vec!["api".to_string()];
        let col = [VT_DICT, 0x00];
        assert!(!column_may_contain(
            &col,
            1,
            &dict,
            &PackedStrs::new(&dict),
            "api",
            &memmem::Finder::new("api"),
            &Seams::default()
        )
        .unwrap());
    }
}
