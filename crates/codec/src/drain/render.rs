//! A stored template and its variables, back into the line they came
//! from.

use super::*;

/// Rebuild the original line from a template and its variables.
///
/// Non-wildcard tokens are unmasked with `markers` (consumed left to right);
/// wildcard tokens are replaced by `wildcards` verbatim and are *not* rescanned
/// for markers, so a log line containing a literal `<*>` survives the trip.
pub fn render<'a, W, M>(template_text: &str, wildcards: W, markers: M) -> Result<String>
where
    W: IntoIterator<Item = &'a str>,
    M: IntoIterator<Item = &'a str>,
{
    let mut out = String::with_capacity(template_text.len() * 2);
    for_each_piece(template_text, wildcards, markers, |p| out.push_str(p))?;
    Ok(out)
}

/// One piece of a rendered line: fixed template text, or a substituted value.
///
/// The literal/value distinction lets a caller hoist the literal half out of
/// a per-row loop, since the literals are the same for every row of a
/// template.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Piece<'a> {
    Literal(&'a str),
    Value(&'a str),
}

impl<'a> Piece<'a> {
    pub fn text(&self) -> &'a str {
        match self {
            Piece::Literal(s) | Piece::Value(s) => s,
        }
    }
}

/// The literal segments of a template, in order.
///
/// `segments[i]` is the fixed text before value `i`; `segments[n_values]` is the
/// text after the last one. Computed once per template and reused for every row
/// of it.
pub fn template_literals(template_text: &str) -> Result<Vec<String>> {
    // `repeat("")` can't silently pad past arity: the walk still rejects
    // leftover values, erroring with "too many wildcard values" instead.
    let (n_wild, n_mark) = slot_counts(template_text);
    let mut segs = Vec::new();
    let mut cur = String::new();
    for_each_piece_kind(
        template_text,
        std::iter::repeat_n("", n_wild),
        std::iter::repeat_n("", n_mark),
        |p| match p {
            Piece::Literal(t) => cur.push_str(t),
            Piece::Value(_) => segs.push(std::mem::take(&mut cur)),
        },
    )?;
    segs.push(cur);
    Ok(segs)
}

/// How many wildcard and mask slots a template declares.
pub fn slot_counts(template_text: &str) -> (usize, usize) {
    let mut wild = 0;
    let mut mark = 0;
    for tok in template_text.split(' ') {
        if tok == WILDCARD_TOKEN {
            wild += 1;
        } else {
            mark += tok.matches(MASK_MARKER).count();
        }
    }
    (wild, mark)
}

/// Hand every piece [`render`] would concatenate to `f`, in order.
///
/// Exists so a substring test can run against a rendered body without
/// building it. [`render`] and [`TemplateMatcher`] both read pieces from
/// here, so the test and the rendered string can never drift apart and start
/// dropping lines that do match.
pub fn for_each_piece<'a, W, M, F>(
    template_text: &str,
    wildcards: W,
    markers: M,
    mut f: F,
) -> Result<()>
where
    W: IntoIterator<Item = &'a str>,
    M: IntoIterator<Item = &'a str>,
    F: FnMut(&str),
{
    for_each_piece_kind(template_text, wildcards, markers, |p| f(p.text()))
}

/// [`for_each_piece`], telling the caller which pieces are fixed text.
pub fn for_each_piece_kind<'a, W, M, F>(
    template_text: &str,
    wildcards: W,
    markers: M,
    mut f: F,
) -> Result<()>
where
    W: IntoIterator<Item = &'a str>,
    M: IntoIterator<Item = &'a str>,
    F: FnMut(Piece<'_>),
{
    let mut w = wildcards.into_iter();
    let mut mk = markers.into_iter();
    for (i, tok) in template_text.split(' ').enumerate() {
        if i > 0 {
            f(Piece::Literal(" "));
        }
        if tok == WILDCARD_TOKEN {
            let v = w
                .next()
                .ok_or_else(|| CodecError::Corrupt("too few wildcard values".into()))?;
            f(Piece::Value(v));
        } else {
            let mut rest = tok;
            while let Some(idx) = rest.find(MASK_MARKER) {
                f(Piece::Literal(&rest[..idx]));
                let v = mk
                    .next()
                    .ok_or_else(|| CodecError::Corrupt("too few marker values".into()))?;
                f(Piece::Value(v));
                rest = &rest[idx + MASK_MARKER.len()..];
            }
            f(Piece::Literal(rest));
        }
    }
    if w.next().is_some() {
        return Err(CodecError::Corrupt("too many wildcard values".into()));
    }
    if mk.next().is_some() {
        return Err(CodecError::Corrupt("too many marker values".into()));
    }
    Ok(())
}
