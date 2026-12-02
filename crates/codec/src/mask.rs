//! Variable masking: the regex pre-pass that runs before Drain tokenisation.
//!
//! [`mask`] rewrites a log line into a *masked* string where every recognised
//! variable span has been replaced by the three-byte marker `<*>`, and returns
//! the raw text of each replaced span in order of appearance. Masking is
//! exactly reversible: [`unmask`] applied to the masked text and the same
//! variable list reproduces the input byte for byte. That property is what
//! makes the whole codec lossless, so it is property-tested.

use crate::error::{CodecError, Result};
use regex::Regex;
use std::sync::OnceLock;

/// Marker substituted for a masked variable span. Three bytes, no whitespace,
/// so it never changes the token count of the line it appears in.
pub const MASK_MARKER: &str = "<*>";
/// Marker Drain uses for a token it has generalised. Token-level only.
pub const WILDCARD_TOKEN: &str = "<#>";

/// Inferred kind of a masked span. Purely a hint: the column encoder decides
/// the on-disk representation by analysing the values themselves, so a wrong
/// guess costs ratio, never correctness.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum MaskType {
    /// A literal `<*>` or `<#>` that occurred in the input and had to be
    /// escaped so it could not be confused with a marker.
    Literal = 0,
    Timestamp = 1,
    Uuid = 2,
    Url = 3,
    Email = 4,
    Ipv6 = 5,
    Ipv4 = 6,
    Duration = 7,
    Hex = 8,
    Quoted = 9,
    Path = 10,
    Bool = 11,
    Number = 12,
    /// Produced by Drain, not by the masker: a token the parse tree generalised.
    Wildcard = 13,
}

impl MaskType {
    pub fn from_u8(v: u8) -> Result<Self> {
        use MaskType::*;
        Ok(match v {
            0 => Literal,
            1 => Timestamp,
            2 => Uuid,
            3 => Url,
            4 => Email,
            5 => Ipv6,
            6 => Ipv4,
            7 => Duration,
            8 => Hex,
            9 => Quoted,
            10 => Path,
            11 => Bool,
            12 => Number,
            13 => Wildcard,
            _ => {
                return Err(CodecError::BadTag {
                    what: "MaskType",
                    tag: v,
                })
            }
        })
    }

    pub fn name(self) -> &'static str {
        use MaskType::*;
        match self {
            Literal => "literal",
            Timestamp => "timestamp",
            Uuid => "uuid",
            Url => "url",
            Email => "email",
            Ipv6 => "ipv6",
            Ipv4 => "ipv4",
            Duration => "duration",
            Hex => "hex",
            Quoted => "quoted",
            Path => "path",
            Bool => "bool",
            Number => "number",
            Wildcard => "wildcard",
        }
    }
}

/// One masked span.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MaskVar {
    pub ty: MaskType,
    pub raw: String,
    /// Index of the token (in `masked.split(' ')`) that holds this marker.
    pub token: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Masked {
    pub text: String,
    pub vars: Vec<MaskVar>,
}

/// Alternatives in preference order. Rust's regex uses leftmost-first
/// semantics, so an earlier alternative wins ties at the same start offset.
/// Every group here is capturing exactly once; inner groups must be `(?:...)`.
const PATTERNS: &[(MaskType, &str)] = &[
    // Escape literal markers so unmasking can never be ambiguous.
    (MaskType::Literal, r"<[*#]>"),
    (
        MaskType::Timestamp,
        concat!(
            r"\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:[.,]\d{1,9})?(?:Z|[+-]\d{2}:?\d{2})?",
            r"|\d{1,2}/[A-Za-z]{3}/\d{4}:\d{2}:\d{2}:\d{2}(?: [+-]\d{4})?",
            r"|[A-Z][a-z]{2} [A-Z][a-z]{2} [ \d]\d \d{2}:\d{2}:\d{2}(?:\.\d+)? \d{4}",
            r"|[A-Z][a-z]{2} [ \d]\d \d{2}:\d{2}:\d{2}",
            r"|\b\d{6} \d{6}\b",
            r"|\b\d{2}/\d{2}/\d{2} \d{2}:\d{2}:\d{2}",
            r"|\b\d{4}/\d{2}/\d{2}",
            r"|\d{4}-\d{2}-\d{2}",
            r"|\d{2}:\d{2}:\d{2}(?:[.,]\d{1,9})?",
        ),
    ),
    (
        MaskType::Uuid,
        r"[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}",
    ),
    // A hyphen-joined run of hex groups, short of a full UUID. It sits right
    // after the UUID pattern so a genuine UUID still wins the tie: left
    // unmasked, the number and hex patterns would nibble its ends into
    // template-literal fragments, minting a template per damaged identifier.
    // Three groups of two-plus hex chars keeps an ordinary hyphenated word
    // from matching by accident.
    (
        MaskType::Hex,
        r"\b[0-9a-fA-F]{2,}(?:-[0-9a-fA-F]{2,}){2,}\b",
    ),
    (MaskType::Url, r#"[a-zA-Z][a-zA-Z0-9+.\-]*://[^\s"']+"#),
    (
        MaskType::Email,
        r"[A-Za-z0-9._%+\-]+@[A-Za-z0-9.\-]+\.[A-Za-z]{2,}",
    ),
    (
        MaskType::Ipv6,
        r"(?:[0-9A-Fa-f]{1,4}:){3,7}(?:[0-9A-Fa-f]{1,4}|:)|::(?:[0-9A-Fa-f]{1,4}(?::[0-9A-Fa-f]{1,4})*)?",
    ),
    (MaskType::Ipv4, r"\b\d{1,3}\.\d{1,3}\.\d{1,3}\.\d{1,3}\b"),
    (
        MaskType::Duration,
        r"\b\d+(?:\.\d+)?(?:ns|µs|us|ms|s|m|h)\b",
    ),
    (MaskType::Hex, r"\b0[xX][0-9a-fA-F]+\b|\b[0-9a-fA-F]{8,}\b"),
    (MaskType::Quoted, "\"[^\"]*\"|'[^']*'"),
    (MaskType::Path, r"(?:/[A-Za-z0-9_.~%+@:\-]+)+/?"),
    (
        MaskType::Bool,
        r"\b(?:true|false|True|False|TRUE|FALSE|null|NULL|nil|None)\b",
    ),
    // Two alternatives. A sign can appear anywhere, but an unsigned run of
    // digits must start at a word boundary, so the "1" in "/api/v1/" or
    // "jk2_init()" stays part of the identifier instead of becoming a
    // variable; a leading "-" still binds (HDFS "blk_-1608...").
    // \B before the sign: it only counts where the preceding character is not
    // a word character. Without it, "req-5a2050e7-b381-..." matches "-5" one
    // character before the UUID starts, and leftmost-first hands the match to
    // the number, shredding the UUID into template literals and minting a new
    // template per request id.
    (MaskType::Number, r"\B[+\-]\d+(?:\.\d+)?(?:[eE][+\-]?\d+)?"),
    (MaskType::Number, r"\b\d+(?:\.\d+)?(?:[eE][+\-]?\d+)?"),
];

/// Span kinds that are *containers*: they wrap structure worth masking rather
/// than being a value in their own right. A quoted HTTP request line holds a
/// path and a UUID; a path holds a UUID; a URL holds both. Masking them whole
/// hides everything inside from the typed encoders, which is exactly where the
/// bytes are, so these are re-masked with [`inner`] and spliced in place.
fn is_container(ty: MaskType) -> bool {
    matches!(ty, MaskType::Quoted | MaskType::Path | MaskType::Url)
}

/// A container wider than this stays a single opaque variable. Splicing an
/// unbounded run of free text would let its token count drive Drain's tree,
/// which is what the overflow sink exists to prevent.
const MAX_CONTAINER_TOKENS: usize = 24;

#[allow(
    clippy::expect_used,
    reason = "every pattern is a compile-time constant that the tests compile"
)]
fn build(filter: fn(MaskType) -> bool) -> Regex {
    let body = PATTERNS
        .iter()
        .filter(|(t, _)| filter(*t))
        .map(|(_, p)| format!("({p})"))
        .collect::<Vec<_>>()
        .join("|");
    Regex::new(&body).expect("mask regex must compile")
}

fn combined() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| build(|_| true))
}

/// Leaf-only alternatives, used inside a container. Excluding the containers
/// themselves also makes the recursion terminate in one step.
fn inner() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| build(|t| !is_container(t)))
}

/// Types in the same order as the capture groups of the regex built by
/// `build(filter)`.
fn types_for(filter: fn(MaskType) -> bool) -> Vec<MaskType> {
    PATTERNS
        .iter()
        .map(|(t, _)| *t)
        .filter(|t| filter(*t))
        .collect()
}

fn outer_types() -> &'static [MaskType] {
    static T: OnceLock<Vec<MaskType>> = OnceLock::new();
    T.get_or_init(|| types_for(|_| true))
}

fn inner_types() -> &'static [MaskType] {
    static T: OnceLock<Vec<MaskType>> = OnceLock::new();
    T.get_or_init(|| types_for(|t| !is_container(t)))
}

#[inline]
fn count_spaces(s: &str) -> u32 {
    s.bytes().filter(|&b| b == b' ').count() as u32
}

/// Replace every recognised variable span in `input` with [`MASK_MARKER`].
pub fn mask(input: &str) -> Masked {
    mask_with(input, combined(), outer_types(), true)
}

fn mask_with(input: &str, re: &Regex, types: &[MaskType], recurse: bool) -> Masked {
    let mut text = String::with_capacity(input.len());
    let mut vars = Vec::new();
    let mut last = 0usize;
    // Number of ' ' bytes already written to `text`, i.e. the index of the
    // token currently being appended to.
    let mut token: u32 = 0;

    for caps in re.captures_iter(input) {
        let mut ty = MaskType::Number;
        let mut span = None;
        for i in 1..=types.len() {
            if let Some(m) = caps.get(i) {
                ty = types[i - 1];
                span = Some(m);
                break;
            }
        }
        let Some(m) = span else { continue };
        let lit = &input[last..m.start()];
        token += count_spaces(lit);
        text.push_str(lit);
        last = m.end();

        let raw = m.as_str();
        if recurse && is_container(ty) && raw.split(' ').count() <= MAX_CONTAINER_TOKENS {
            let sub = mask_with(raw, inner(), inner_types(), false);
            if !sub.vars.is_empty() {
                // Splice: the container's literal text becomes template
                // content and its inner values become typed variables. Token
                // indices shift by the spaces already written, keeping the
                // overall token count unchanged.
                for v in sub.vars {
                    vars.push(MaskVar {
                        ty: v.ty,
                        raw: v.raw,
                        token: token + v.token,
                    });
                }
                token += count_spaces(&sub.text);
                text.push_str(&sub.text);
                continue;
            }
        }
        text.push_str(MASK_MARKER);
        vars.push(MaskVar {
            ty,
            raw: raw.to_string(),
            token,
        });
    }
    text.push_str(&input[last..]);
    Masked { text, vars }
}

/// Inverse of [`mask`]. Substitutes `vars` into the `<*>` markers of `text`.
pub fn unmask<'a, I>(text: &str, vars: I) -> Result<String>
where
    I: IntoIterator<Item = &'a str>,
{
    let mut it = vars.into_iter();
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(idx) = rest.find(MASK_MARKER) {
        out.push_str(&rest[..idx]);
        let v = it
            .next()
            .ok_or_else(|| CodecError::Corrupt("too few variables for template".into()))?;
        out.push_str(v);
        rest = &rest[idx + MASK_MARKER.len()..];
    }
    out.push_str(rest);
    if it.next().is_some() {
        return Err(CodecError::Corrupt(
            "too many variables for template".into(),
        ));
    }
    Ok(out)
}

/// Count of `<*>` markers in `text`.
pub fn marker_count(text: &str) -> usize {
    text.match_indices(MASK_MARKER).count()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(s: &str) {
        let m = mask(s);
        let raws: Vec<&str> = m.vars.iter().map(|v| v.raw.as_str()).collect();
        assert_eq!(
            unmask(&m.text, raws).unwrap(),
            s,
            "roundtrip failed for {s:?}"
        );
    }

    #[test]
    fn masks_common_shapes() {
        let m = mask("2023-04-01T12:00:00Z user 550e8400-e29b-41d4-a716-446655440000 from 10.0.0.7 took 25ms");
        assert_eq!(m.text, "<*> user <*> from <*> took <*>");
        let types: Vec<MaskType> = m.vars.iter().map(|v| v.ty).collect();
        assert_eq!(
            types,
            vec![
                MaskType::Timestamp,
                MaskType::Uuid,
                MaskType::Ipv4,
                MaskType::Duration
            ]
        );
    }

    #[test]
    fn token_indices_are_right() {
        let m = mask("a 1 b 2");
        assert_eq!(m.text, "a <*> b <*>");
        assert_eq!(m.vars[0].token, 1);
        assert_eq!(m.vars[1].token, 3);
    }

    #[test]
    fn container_spans_are_masked_from_the_inside() {
        // The quoted request line keeps its literal structure so the path and
        // the version become template content, and only the values are vars.
        let line = r#"127.0.0.1 - - "GET /api/v1/customers/4187e74a-e747-8414-48c1-5b6b2ff58a13 HTTP/1.1" 200 2326"#;
        let m = mask(line);
        assert!(
            m.text.contains("/api/v1/customers/"),
            "path prefix should survive as template content, got {:?}",
            m.text
        );
        assert!(
            m.text.contains("\"GET "),
            "method should be template content, got {:?}",
            m.text
        );
        let types: Vec<MaskType> = m.vars.iter().map(|v| v.ty).collect();
        assert!(
            types.contains(&MaskType::Uuid),
            "UUID inside the quoted span must be typed"
        );
        roundtrip(line);
    }

    #[test]
    fn oversized_container_stays_opaque() {
        // Free text in quotes must not let its token count drive the tree.
        let long: String = (0..40).map(|i| format!("word{i} ")).collect();
        let line = format!("msg \"{}\" end", long.trim());
        let m = mask(&line);
        assert!(m.vars.iter().any(|v| v.ty == MaskType::Quoted));
        roundtrip(&line);
    }

    #[test]
    fn container_recursion_preserves_token_indices() {
        let line = r#"a "GET /x/1 HTTP/1.1" b"#;
        let m = mask(line);
        let toks: Vec<&str> = m.text.split(' ').collect();
        for v in &m.vars {
            assert!(
                (v.token as usize) < toks.len(),
                "token index {} out of range for {:?}",
                v.token,
                toks
            );
            assert!(
                toks[v.token as usize].contains(MASK_MARKER),
                "var {:?} points at token {:?} which holds no marker",
                v.raw,
                toks[v.token as usize]
            );
        }
        roundtrip(line);
    }

    #[test]
    fn literal_markers_are_escaped() {
        let m = mask("value is <*> and <#>");
        assert_eq!(m.vars.len(), 2);
        assert_eq!(m.vars[0].ty, MaskType::Literal);
        roundtrip("value is <*> and <#>");
    }

    #[test]
    fn hyphen_prefixed_uuids_are_not_shredded() {
        // The OpenStack shape: an identifier prefixed by a hyphenated word.
        let m = mask("[req-5a2050e7-b381-4ae9-92d2-8b08e9f9f4c0 abc]");
        assert_eq!(
            m.text, "[req-<*> abc]",
            "the UUID must be one variable, not number fragments"
        );
        assert_eq!(m.vars.len(), 1);
        assert_eq!(m.vars[0].ty, MaskType::Uuid);
        roundtrip("[req-5a2050e7-b381-4ae9-92d2-8b08e9f9f4c0 abc]");
    }

    #[test]
    fn a_damaged_identifier_stays_one_variable() {
        // A UUID a dead writer cut short: without the hex-run pattern
        // its ends get nibbled into template-literal fragments like "a9ca".
        let m = mask("manifest d5c66d81-3488-a9ca-3191-a2190f973e");
        assert_eq!(m.text, "manifest <*>", "the cut id must be one variable");
        assert_eq!(m.vars.len(), 1);
        roundtrip("manifest d5c66d81-3488-a9ca-3191-a2190f973e");

        // Three groups is the floor, so an ordinary hyphenated pair is untouched.
        assert_eq!(mask("cache ab-cd hit").text, "cache ab-cd hit");
        // And a word that is not hex does not join a run.
        assert_eq!(
            mask("mode read-only-fast set").text,
            "mode read-only-fast set"
        );
        roundtrip("mode read-only-fast set");
    }

    #[test]
    fn a_real_uuid_still_wins_the_tie() {
        // Both patterns match at the same offset; the UUID is listed first, and
        // leftmost-first is what keeps its type hint.
        let m = mask("user 550e8400-e29b-41d4-a716-446655440000 in");
        assert_eq!(m.vars.len(), 1);
        assert_eq!(m.vars[0].ty, MaskType::Uuid);
    }

    #[test]
    fn signs_still_bind_where_they_should() {
        // A genuine negative number after a separator keeps its sign.
        assert_eq!(mask("delta -42 here").vars[0].raw, "-42");
        assert_eq!(mask("-42 leading").vars[0].raw, "-42");
        assert_eq!(mask("(-42)").vars[0].raw, "-42");
        // But a hyphen inside an identifier does not become a sign.
        let m = mask("host-7 restarted now");
        assert_eq!(m.vars[0].raw, "7", "hyphen belongs to the identifier");
    }

    #[test]
    fn roundtrips_many_shapes() {
        for s in [
            "",
            "no variables here at all",
            "   leading and trailing   ",
            "GET https://example.com/x?y=1 200",
            "mail to a.b+c@example.co.uk please",
            "addr fe80::1ff:fe23:4567:890a port 8080",
            "path /var/log/app/service.log rotated",
            "flag=true retries=3 ratio=0.75 exp=1e10",
            "hex 0xDEADBEEF and deadbeefcafe1234",
            "081109 203615 148 INFO dfs.DataNode$PacketResponder: PacketResponder 1 for block blk_38865049064139660 terminating",
            "[Sun Dec 04 04:47:44 2005] [notice] workerEnv.init() ok",
            "<*><*> weird",
            "tabs\tand\nnewlines 5",
        ] {
            roundtrip(s);
        }
    }

    #[test]
    fn unmask_arity_mismatch_errors() {
        assert!(unmask("a <*> b", Vec::<&str>::new()).is_err());
        assert!(unmask("a b", vec!["x"]).is_err());
    }
}
