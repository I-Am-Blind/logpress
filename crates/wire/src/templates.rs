//! The SDK template format: rendering a record's line, and measuring it.
//!
//! A templated record carries `"user {id} paid {amt}"` and `["7", "3.50"]`
//! instead of a finished line. Three things must agree on what that line is:
//!
//! - [`render`]: the line the application wrote
//! - [`literal_bytes`]: its length, plus the argument lengths
//! - [`template_to_codec`]: the same template in the codec's grammar
//!
//! `escaped_braces_agree_with_the_protocol_grammar` is the test that holds
//! the three together; a silent disagreement here stops OTLP records being
//! templated at all, with nothing in the log to say why.
//!
//! The length is a body length, not a raw size: see
//! [`logpress_codec::event::Event::raw_byte_len_of_body`] for how an event's
//! raw bytes are charged.
use logpress_codec::event::AttrValue;
use logpress_codec::mask::{MASK_MARKER, WILDCARD_TOKEN};
use logpress_codec::template::{self, Segment};

/// Bytes of an SDK template that are not placeholders; adding the argument
/// lengths gives the length of the line the record logged.
///
/// The grammar is [`logpress_codec::template`], shared with the SDK: get it
/// wrong and the length drifts from what the line renders to. This is
/// `push_templated`'s `body_bytes`, one term of the compression ratio.
pub fn literal_bytes(t: &str) -> usize {
    template::segments(t)
        .map(|seg| match seg {
            Segment::Literal(text) | Segment::Unterminated(text) => text.len(),
            Segment::Placeholder(_) => 0,
        })
        .sum()
}

/// Substitute placeholders positionally, for the mining fallback.
///
/// A placeholder with no value left renders as nothing, not as itself: the
/// arity check upstream has already passed, so a short list means the
/// template was truncated in transit, and printing the raw `{name}` would
/// claim the application logged a brace it never wrote.
pub fn render(template: &str, vars: &[String]) -> String {
    let mut out = String::with_capacity(template.len() + 16);
    let mut v = 0usize;
    for seg in template::segments(template) {
        match seg {
            Segment::Literal(text) | Segment::Unterminated(text) => out.push_str(text),
            Segment::Placeholder(_) => {
                if let Some(val) = vars.get(v) {
                    out.push_str(val);
                }
                v += 1;
            }
        }
    }
    out
}

/// Canonical text for one argument: what the template would have rendered
/// there.
pub fn value_text(v: &AttrValue) -> String {
    match v {
        AttrValue::Str(s) => s.clone(),
        AttrValue::Int(i) => i.to_string(),
        AttrValue::Double(d) => d.to_string(),
        AttrValue::Bool(b) => b.to_string(),
        AttrValue::Bytes(b) | AttrValue::Other(b) => b.iter().map(|x| format!("{x:02x}")).collect(),
    }
}

/// Convert an SDK template (`"user {userId} paid {amt}"`) into codec form
/// (`"user <*> paid <*>"`).
///
/// The grammar is [`logpress_codec::template`], shared with the SDK. `None`
/// means the template is not safe to store in that form; the caller falls
/// back to storing the rendered text, which is lossless but forgoes the
/// columnar path.
///
/// Returns `None` when:
/// * a literal segment already contains a codec marker, which would make
///   substitution on decode ambiguous
/// * a placeholder is unterminated, or its name is empty or contains a
///   brace: the template is malformed or truncated, so the SDK's declared
///   arity is trusted over what this scan sees
pub fn template_to_codec(sdk_template: &str) -> Option<(String, usize)> {
    let mut out = String::with_capacity(sdk_template.len());
    // Literal text only, collected separately: after substitution, an
    // inserted marker and a literal one look identical.
    let mut literal = String::with_capacity(sdk_template.len());
    let mut params = 0usize;

    for seg in template::segments(sdk_template) {
        match seg {
            Segment::Literal(text) => {
                out.push_str(text);
                literal.push_str(text);
            }
            Segment::Placeholder(name) => {
                if name.is_empty() || name.contains('{') {
                    return None;
                }
                out.push_str(MASK_MARKER);
                params += 1;
            }
            Segment::Unterminated(_) => return None,
        }
    }

    // A codec marker in the literal text would make substitution on decode
    // ambiguous; the caller must fall back to rendering and mining instead.
    if literal.contains(MASK_MARKER) || literal.contains(WILDCARD_TOKEN) {
        return None;
    }
    Some((out, params))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_bytes_excludes_placeholders() {
        assert_eq!(
            literal_bytes("user {userId} paid {amt}"),
            "user  paid ".len()
        );
        assert_eq!(literal_bytes("no params"), 9);
        assert_eq!(literal_bytes("{only}"), 0);
        assert_eq!(
            literal_bytes("{{esc}}"),
            5,
            "escaped braces are literal text"
        );
    }

    #[test]
    fn render_substitutes_positionally() {
        assert_eq!(
            render("user {userId} paid {amt}", &["u1".into(), "500".into()]),
            "user u1 paid 500"
        );
        assert_eq!(render("none", &[]), "none");
    }

    #[test]
    fn escaped_braces_agree_with_the_protocol_grammar() {
        // literal_bytes, render and template_to_codec must agree on what is a
        // placeholder, or the arity and body length drift apart.
        for (tmpl, vars, want) in [
            (
                "set {{a,b}} size {n}",
                vec!["3".to_string()],
                "set {a,b} size 3",
            ),
            ("{{}}", vec![], "{}"),
            ("plain {x}", vec!["v".to_string()], "plain v"),
        ] {
            let rendered = render(tmpl, &vars);
            assert_eq!(rendered, want);
            let params = template_to_codec(tmpl).map(|(_, n)| n).unwrap_or(0);
            assert_eq!(params, vars.len(), "param count disagrees for {tmpl:?}");
            let lit: usize = literal_bytes(tmpl);
            let arg_bytes: usize = vars.iter().map(|v| v.len()).sum();
            assert_eq!(
                lit + arg_bytes,
                rendered.len(),
                "body length disagrees for {tmpl:?}"
            );
        }
    }

    #[test]
    fn values_render_canonically() {
        assert_eq!(value_text(&AttrValue::Int(-5)), "-5");
        assert_eq!(value_text(&AttrValue::Bool(true)), "true");
        assert_eq!(value_text(&AttrValue::Str("x".into())), "x");
        assert_eq!(value_text(&AttrValue::Double(1.5)), "1.5");
        assert_eq!(value_text(&AttrValue::Bytes(vec![0xde, 0xad])), "dead");
    }

    /// Checks every value shape the SDK can send, not just strings: a
    /// mismatch here is otherwise silent, since `otlp` only takes the
    /// template path when its re-render matches the body byte for byte.
    ///
    /// This is a body length, not a raw size: see
    /// `raw_bytes_does_not_depend_on_which_push_an_event_came_through` in
    /// `crates/codec/tests/block_counts.rs` for the raw_bytes side.
    #[test]
    fn body_bytes_is_the_length_of_the_rendered_line() {
        let vals = [
            AttrValue::Str("hello".into()),
            AttrValue::Int(-5),
            AttrValue::Double(1.5),
            AttrValue::Bool(true),
            AttrValue::Bytes(vec![0xde, 0xad]),
        ];
        let tmpl = "a {p0} b {p1} c {p2} d {p3} e {p4}";
        let vars: Vec<String> = vals.iter().map(value_text).collect();
        let rendered = render(tmpl, &vars);
        let body = literal_bytes(tmpl) + vars.iter().map(|v| v.len()).sum::<usize>();
        assert_eq!(body, rendered.len(), "{rendered}");
    }
    #[test]
    fn template_conversion() {
        assert_eq!(
            template_to_codec("user {userId} paid {amountCents}"),
            Some(("user <*> paid <*>".to_string(), 2))
        );
        assert_eq!(
            template_to_codec("no params"),
            Some(("no params".to_string(), 0))
        );
        assert_eq!(
            template_to_codec("id={id}"),
            Some(("id=<*>".to_string(), 1))
        );
        // A literal marker would make decode ambiguous; the caller must fall back.
        assert_eq!(template_to_codec("literal <*> here {x}"), None);
        assert_eq!(template_to_codec("trailing <#>"), None);
    }

    #[test]
    fn doubled_braces_are_literal_not_placeholders() {
        // The SDK treats `{{`/`}}` as escaped braces, not parameters: counting
        // them would disagree with the SDK's arity and drop every record from
        // that site.
        assert_eq!(
            template_to_codec("json {{\"a\":1}} for {user}"),
            Some(("json {\"a\":1} for <*>".to_string(), 1))
        );
        assert_eq!(template_to_codec("{{}}"), Some(("{}".to_string(), 0)));
        assert_eq!(
            template_to_codec("set {{a,b}} size {n}"),
            Some(("set {a,b} size <*>".to_string(), 1))
        );
    }

    #[test]
    fn malformed_placeholders_are_rejected() {
        assert_eq!(template_to_codec("empty {} name"), None);
        assert_eq!(template_to_codec("nested {a{b}} here"), None);
        assert_eq!(template_to_codec("unclosed {a"), None);
        assert_eq!(template_to_codec("unclosed { a"), None);
        assert_eq!(template_to_codec("trailing brace a{"), None);
        // Rejection is per template, not per placeholder: one dangling brace
        // sends the whole site to the fallback path, since the SDK's counted
        // arguments may belong to placeholders that were truncated away.
        assert_eq!(template_to_codec("{x} and {y"), None);
    }

    #[test]
    fn well_formed_edge_cases_still_convert() {
        // Every case the shared tokeniser treats as text, not a placeholder.
        // The SDK also reads these as zero-parameter, so the codec path
        // stays open for them.
        assert_eq!(template_to_codec("a } b"), Some(("a } b".to_string(), 0)));
        assert_eq!(template_to_codec("{a}}"), Some(("<*>}".to_string(), 1)));
        assert_eq!(
            template_to_codec("{x} start"),
            Some(("<*> start".to_string(), 1))
        );
        assert_eq!(
            template_to_codec("end {x}"),
            Some(("end <*>".to_string(), 1))
        );
        // A name is not validated beyond what would break substitution, so a
        // space in it is legal on both sides.
        assert_eq!(template_to_codec("{a b}"), Some(("<*>".to_string(), 1)));
        assert_eq!(template_to_codec("{ b }"), Some(("<*>".to_string(), 1)));
    }
}
