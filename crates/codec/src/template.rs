//! The `{placeholder}` grammar SDK templates are written in.
//!
//! An SDK never formats a log line: it registers the template once and sends
//! the argument values per record, so both sides must agree byte for byte on
//! which `{...}` is a placeholder. The count fixes arity (a record whose
//! argument count disagrees with its template is rejected), and the
//! positions fix where values land when the line is rendered back. Getting
//! either wrong is silent: the line still parses, it just says something the
//! application never logged.
//!
//! This scan and the SDK's own `parseTemplate` (in `sdk/node/src/frames.ts`)
//! are two independent implementations of one grammar, pinned together by a
//! parity test (`sdk/node/test/protocol-parity.test.mjs`) that replays this
//! module's own test vectors through the SDK.
//!
//! The grammar is `format!`'s, minus everything else:
//!
//! * `{name}` is a placeholder, `name` being whatever sits between the braces.
//!   The first `}` closes it, so `{a{b}` is a placeholder named `a{b`.
//! * `{{` and `}}` are escaped braces and start nothing.
//! * A `}` on its own is ordinary text, not an error.
//! * A `{` with no `}` after it is unterminated: the rest of the template is
//!   text, reported separately since callers differ on what to do with it.
//!   See [`Segment::Unterminated`].
//!
//! Names are reported raw, unlike the SDK's trimmed argument keys: nothing
//! here reads a name except to judge whether the template is well formed
//! enough to store in codec form.

/// One piece of a template, in source order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Segment<'a> {
    /// Text that renders verbatim. An escape yields the single brace it stands
    /// for, so concatenating every literal of a template with no placeholders
    /// reproduces exactly what the application meant to write.
    Literal(&'a str),
    /// A `{name}` placeholder. Empty and brace-containing names are still
    /// reported, since the SDK counts an argument for them and silently
    /// skipping them would shift every later value by one.
    Placeholder(&'a str),
    /// The dangling `{` and everything after it.
    ///
    /// Renders as ordinary text, matching where the SDK's scanner stops and
    /// counts no argument. Gets its own variant because a template can only
    /// arrive in this shape if it was malformed at the call site or
    /// truncated in transit: the SDK caps a template at `MAX_TEMPLATE_BYTES`
    /// and cuts on a UTF-8 boundary, not a placeholder boundary. A truncated
    /// template then has fewer placeholders than the SDK's declared argument
    /// count, so it must not be stored in codec form; the declared arity
    /// wins instead, or every record from that site would be dropped.
    Unterminated(&'a str),
}

/// Iterator over the [`Segment`]s of a template. See [`segments`].
#[derive(Clone, Debug)]
pub struct Segments<'a> {
    rest: &'a str,
}

/// Split a template into literal and placeholder segments.
///
/// Never fails and never allocates: every segment borrows from `template`,
/// and an ill-formed template is described instead of rejected, so each
/// caller applies its own policy to the same parse.
pub fn segments(template: &str) -> Segments<'_> {
    Segments { rest: template }
}

impl<'a> Iterator for Segments<'a> {
    type Item = Segment<'a>;

    fn next(&mut self) -> Option<Segment<'a>> {
        let t = self.rest;
        let b = t.as_bytes();
        match *b.first()? {
            b'{' if b.get(1) == Some(&b'{') => {
                self.rest = &t[2..];
                Some(Segment::Literal(&t[..1]))
            }
            b'}' if b.get(1) == Some(&b'}') => {
                self.rest = &t[2..];
                Some(Segment::Literal(&t[..1]))
            }
            b'{' => match t.find('}') {
                Some(close) => {
                    self.rest = &t[close + 1..];
                    Some(Segment::Placeholder(&t[1..close]))
                }
                None => {
                    self.rest = "";
                    Some(Segment::Unterminated(t))
                }
            },
            _ => {
                // Skips the first character, or a lone `}` would end this
                // literal in place and loop forever on an empty segment.
                let first = t.chars().next()?.len_utf8();
                let end = t[first..].find(['{', '}']).map_or(t.len(), |i| first + i);
                self.rest = &t[end..];
                Some(Segment::Literal(&t[..end]))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Templates the SDK and this scanner must tokenise identically, paired
    /// with the placeholder names this module yields for them.
    ///
    /// `sdk/node/test/protocol-parity.test.mjs` parses this table out of the
    /// source and replays it through the SDK's own scanner: there is no
    /// shared fixture format across the language boundary, and these are
    /// exactly the inputs two implementations can disagree about. Keep the
    /// literals free of escapes: the reader on the other side is simple and
    /// fails loudly instead of guessing.
    const PARITY_VECTORS: &[(&str, &[&str])] = &[
        ("a {b", &[]),
        ("a { b", &[]),
        ("a{", &[]),
        ("{x} and {y", &["x"]),
        ("empty {} name", &[""]),
        ("{}", &[""]),
        ("set {{a,b}} size {n}", &["n"]),
        ("{{", &[]),
        ("}}", &[]),
        ("a } b", &[]),
        ("nested {a{b}} here", &["a{b"]),
        ("{x} start", &["x"]),
        ("end {x}", &["x"]),
        ("{a b}", &["a b"]),
        ("{ b }", &[" b "]),
        ("{a}}", &["a"]),
        ("literal <*> here {x}", &["x"]),
    ];

    fn names(t: &str) -> Vec<&str> {
        segments(t)
            .filter_map(|s| match s {
                Segment::Placeholder(n) => Some(n),
                _ => None,
            })
            .collect()
    }

    /// Literal text as rendered, escapes resolved and placeholders removed.
    fn literals(t: &str) -> String {
        segments(t)
            .filter_map(|s| match s {
                Segment::Literal(text) | Segment::Unterminated(text) => Some(text),
                Segment::Placeholder(_) => None,
            })
            .collect()
    }

    #[test]
    fn plain_text_is_one_segment() {
        assert_eq!(
            segments("no params").collect::<Vec<_>>(),
            vec![Segment::Literal("no params")]
        );
        assert_eq!(segments("").next(), None);
    }

    #[test]
    fn placeholders_split_the_literal_text() {
        assert_eq!(
            segments("user {userId} paid {amt}").collect::<Vec<_>>(),
            vec![
                Segment::Literal("user "),
                Segment::Placeholder("userId"),
                Segment::Literal(" paid "),
                Segment::Placeholder("amt"),
            ]
        );
    }

    #[test]
    fn placeholders_at_both_ends_emit_no_empty_literals() {
        assert_eq!(
            segments("{a} mid {b}").collect::<Vec<_>>(),
            vec![
                Segment::Placeholder("a"),
                Segment::Literal(" mid "),
                Segment::Placeholder("b"),
            ]
        );
    }

    #[test]
    fn doubled_braces_are_escapes_not_placeholders() {
        assert_eq!(literals("set {{a,b}} size {n}"), "set {a,b} size ");
        assert_eq!(names("set {{a,b}} size {n}"), vec!["n"]);
        assert_eq!(literals("{{}}"), "{}");
        assert!(names("{{}}").is_empty());
        // A `{{` that ends the template is still an escape, not a dangling `{`.
        assert_eq!(
            segments("{{").collect::<Vec<_>>(),
            vec![Segment::Literal("{")]
        );
    }

    #[test]
    fn a_lone_closing_brace_is_text() {
        assert_eq!(literals("a } b"), "a } b");
        assert!(names("a } b").is_empty());
        assert_eq!(literals("{a}}"), "}");
        assert_eq!(names("{a}}"), vec!["a"]);
    }

    #[test]
    fn the_first_closing_brace_wins() {
        // `{a{b}` is one placeholder whose name contains a brace; the
        // trailing `}` is text, same as the SDK's own reading.
        assert_eq!(names("nested {a{b}} here"), vec!["a{b"]);
        assert_eq!(literals("nested {a{b}} here"), "nested } here");
    }

    #[test]
    fn empty_and_padded_names_are_reported_raw() {
        assert_eq!(names("empty {} name"), vec![""]);
        assert_eq!(names("{ b }"), vec![" b "]);
        assert_eq!(names("{a b}"), vec!["a b"]);
    }

    #[test]
    fn an_unterminated_brace_swallows_the_rest() {
        assert_eq!(
            segments("a {b").collect::<Vec<_>>(),
            vec![Segment::Literal("a "), Segment::Unterminated("{b")]
        );
        assert_eq!(
            segments("a { b").collect::<Vec<_>>(),
            vec![Segment::Literal("a "), Segment::Unterminated("{ b")]
        );
        assert_eq!(
            segments("a{").collect::<Vec<_>>(),
            vec![Segment::Literal("a"), Segment::Unterminated("{")]
        );
        // A well-formed placeholder before the dangling brace still counts, or
        // the values the SDK already sent for it would render in the wrong slot.
        assert_eq!(names("{x} and {y"), vec!["x"]);
        assert_eq!(literals("{x} and {y"), " and {y");
    }

    #[test]
    fn multibyte_text_is_never_split_mid_character() {
        assert_eq!(names("\u{7528}\u{6237} {id} \u{5b8c}\u{6210}"), vec!["id"]);
        assert_eq!(
            literals("\u{7528}\u{6237} {id} \u{5b8c}\u{6210}"),
            "\u{7528}\u{6237}  \u{5b8c}\u{6210}"
        );
        assert_eq!(literals("\u{1f600}{x}\u{1f600}"), "\u{1f600}\u{1f600}");
    }

    /// The property every caller depends on: literal bytes plus argument bytes
    /// are the bytes the rendered line occupies. Reporting compression ratios
    /// against a raw size computed any other way would overstate them.
    #[test]
    fn literals_and_placeholders_partition_the_template() {
        for (t, want) in PARITY_VECTORS {
            assert_eq!(&names(t)[..], *want, "names disagree for {t:?}");
            let rendered: String = segments(t)
                .map(|s| match s {
                    Segment::Literal(text) | Segment::Unterminated(text) => text.to_string(),
                    Segment::Placeholder(_) => "V".to_string(),
                })
                .collect();
            assert_eq!(
                literals(t).len() + want.len(),
                rendered.len(),
                "byte accounting disagrees for {t:?}"
            );
        }
    }

    #[test]
    fn parity_vectors_stay_readable_from_the_sdk() {
        // The reader in protocol-parity.test.mjs handles no string escapes.
        for (t, names) in PARITY_VECTORS {
            assert!(
                !t.contains(['"', '\\']),
                "vector {t:?} needs escaping the SDK reader cannot parse"
            );
            for n in *names {
                assert!(!n.contains(['"', '\\']), "vector name {n:?} needs escaping");
            }
        }
    }
}
