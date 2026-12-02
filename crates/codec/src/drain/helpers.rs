//! The predicates and bit tricks the miner's decisions are made of.

use super::*;

/// True for text that looks mis-decoded (mojibake), without guessing a language.
///
/// Three signals: `U+FFFD` (a decoder already gave up); a C1 control
/// (`U+0080`-`U+009F`), which appears when UTF-8 bytes get read back as
/// Latin-1; and a Latin-1-read UTF-8 lead/continuation pair
/// (`U+00C2`-`U+00F4` followed by `U+00A0`-`U+00BF`), the general shape of
/// that same mistake.
///
/// Can false-positive on legitimate text, such as an accented Latin letter
/// next to Latin-1 punctuation. That only sends one line to raw overflow
/// instead of the template miner, so nothing is lost or stops being
/// searchable. Text above `U+00FF` (Chinese, Cyrillic, emoji) never triggers
/// it.
///
/// Checks `is_ascii` first, since that covers nearly every line.
pub(super) fn mis_decoded(text: &str) -> bool {
    if text.is_ascii() {
        return false;
    }
    let mut prev = '\0';
    for c in text.chars() {
        if c == '\u{fffd}' || ('\u{80}'..='\u{9f}').contains(&c) {
            return true;
        }
        if ('\u{c2}'..='\u{f4}').contains(&prev) && ('\u{a0}'..='\u{bf}').contains(&c) {
            return true;
        }
        prev = c;
    }
    false
}

/// Scope key: service and severity joined by `\u{1}`, which cannot appear in
/// a service name.
pub(super) fn scope_key(service: &str, severity: i32) -> String {
    format!("{service}\u{1}{severity}")
}

/// Key a token descends by. Tokens still holding a mask marker are variable by
/// construction and all share the wildcard child.
#[inline]
pub(super) fn descend_key(tok: &str) -> &str {
    if tok.contains(MASK_MARKER) {
        WILDCARD_TOKEN
    } else {
        tok
    }
}

/// Tokens carrying literal content, i.e. everything that is neither a Drain
/// wildcard, nor empty, nor a bare mask marker.
pub(super) fn stable_tokens(toks: &[Box<str>]) -> usize {
    toks.iter()
        .filter(|t| {
            let t = t.as_ref();
            t != WILDCARD_TOKEN && !t.is_empty() && t != MASK_MARKER
        })
        .count()
}

/// The one bit a token claims in a [`Node::bits`] fingerprint.
///
/// `fnv1a64` because the hash must be frozen: the fingerprint decides which
/// candidates a scan skips, so a different hash would mine different
/// templates on every machine or release.
#[inline]
pub(super) fn token_bit(t: &str) -> u64 {
    1u64 << (crate::hash::fnv1a64(t.as_bytes()) % 64)
}

/// Which bits a cluster's *literal* tokens claim.
///
/// Variable positions are excluded because they match nothing: `matched_tokens`
/// counts only positions where a literal equals the line's token there, so a
/// wildcard can never contribute and its bit would only weaken the filter.
pub(super) fn literal_bits(toks: &[Box<str>]) -> u64 {
    toks.iter()
        .filter(|t| !is_variable_token(t))
        .fold(0, |acc, t| acc | token_bit(t))
}

/// Which bits a line's tokens claim. Every token, since any of them could be
/// the one a template's literal has to equal.
pub(super) fn line_bits(tokens: &[&str]) -> u64 {
    tokens.iter().fold(0, |acc, t| acc | token_bit(t))
}

/// True for a token that carries no literal content: a Drain wildcard, or a
/// token that is nothing but a mask marker.
#[inline]
pub(super) fn is_variable_token(t: &str) -> bool {
    t == WILDCARD_TOKEN || t == MASK_MARKER
}

/// Positions carrying no literal content: the paper's `numOfPar`, used as the
/// tie break between clusters of equal similarity.
///
/// Computed once per cluster, when its tokens are set, and cached in the leaf
/// instead of recomputed per line.
pub(super) fn par_count(toks: &[Box<str>]) -> usize {
    toks.iter().filter(|t| is_variable_token(t)).count()
}

/// The numerator of the paper's `simSeq`: how many positions match exactly.
/// Returns `None` once the answer is certain to fall short of `needed`.
///
/// Parameter positions count toward the fixed denominator but never as a
/// match: two variable positions lining up says nothing about whether two
/// lines share a template, and counting them would merge unrelated ones.
///
/// `seen` counts only the positions actually examined, since the walk can
/// exit early.
pub(super) fn matched_tokens(
    template: &[Box<str>],
    tokens: &[&str],
    needed: usize,
    seen: &mut u64,
) -> Option<usize> {
    debug_assert_eq!(template.len(), tokens.len());
    // Every position that does not match is one the candidate cannot afford.
    // Spending the last of them settles the comparison, whatever follows it.
    let mut budget = tokens.len().checked_sub(needed)?;
    let mut matched = 0usize;
    for (t, k) in template.iter().zip(tokens) {
        *seen += 1;
        if !is_variable_token(t) && t.as_ref() == *k {
            matched += 1;
            continue;
        }
        if budget == 0 {
            return None;
        }
        budget -= 1;
    }
    Some(matched)
}
