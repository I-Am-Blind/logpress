//! Testing a substring against a template without rendering it first.

use super::*;

/// One piece of a template's compiled shape.
///
/// `Literal` stores a byte range into the template's own text instead of an
/// owned copy; the shape never outlives the template.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Step {
    Literal(u32, u32),
    Wildcard,
    Marker,
}

/// The same interleaving [`for_each_piece_kind`] produces, computed once per
/// template instead of once per row.
///
/// `the_compiled_shape_is_the_walk_it_replaces` checks the two agree piece for
/// piece.
pub(super) fn compile_shape(template_text: &str) -> Vec<Step> {
    let mut steps = Vec::new();
    let lit = |a: usize, b: usize| Step::Literal(a as u32, b as u32);
    let base = template_text.as_ptr() as usize;
    for (i, tok) in template_text.split(' ').enumerate() {
        if i > 0 {
            // The separator `for_each_piece_kind` yields as its own literal.
            // Any single space in the template will do; the first token's end
            // is one, and on an empty template there is no `i > 0` to reach.
            let at = tok.as_ptr() as usize - base;
            steps.push(lit(at.saturating_sub(1), at));
        }
        if tok == WILDCARD_TOKEN {
            steps.push(Step::Wildcard);
        } else {
            let mut rest = tok;
            while let Some(idx) = rest.find(MASK_MARKER) {
                let at = rest.as_ptr() as usize - base;
                steps.push(lit(at, at + idx));
                steps.push(Step::Marker);
                rest = &rest[idx + MASK_MARKER.len()..];
            }
            let at = rest.as_ptr() as usize - base;
            steps.push(lit(at, at + rest.len()));
        }
    }
    steps
}

/// Precompiled match test for one template against one `--contains` needle.
#[derive(Debug, Clone)]
pub struct TemplateMatcher {
    /// The needle appears in the template's own text, so every row matches and
    /// no per-row work is needed at all.
    pub(super) literal_hit: bool,
    pub(super) needle: String,
    pub(super) template: String,
    /// The template's shape, compiled once. See [`compile_shape`].
    pub(super) shape: Vec<Step>,
}

impl TemplateMatcher {
    pub fn new(template_text: &str, needle: &str) -> Result<Self> {
        let literals = template_literals(template_text)?;
        let literal_hit = !needle.is_empty() && literals.iter().any(|l| l.contains(needle));
        Ok(TemplateMatcher {
            literal_hit,
            needle: needle.to_string(),
            template: template_text.to_string(),
            shape: compile_shape(template_text),
        })
    }

    /// Every row of this template matches, whatever its values are.
    pub fn always_matches(&self) -> bool {
        self.literal_hit || self.needle.is_empty()
    }

    /// Would the rendered line for these values contain the needle?
    ///
    /// Returns `None` when the needle is too long to test in stack space; the
    /// caller must render the row and test that instead. `wildcards` and
    /// `markers` are the same two streams [`render`] takes, in the same
    /// roles: interleaved by the template, not concatenated, so flattening
    /// them into one sequence would test the wrong string.
    pub fn matches<'a, W, M>(&self, wildcards: W, markers: M) -> Option<bool>
    where
        W: IntoIterator<Item = &'a str>,
        M: IntoIterator<Item = &'a str>,
    {
        if self.always_matches() {
            return Some(true);
        }
        let nb = self.needle.as_bytes();
        let carry = nb.len() - 1;
        if carry > MAX_CARRY {
            return None;
        }
        let mut win = [0u8; MAX_CARRY];
        let mut win_len = 0usize;
        let mut probe = [0u8; MAX_CARRY * 2];
        let mut found = false;

        // `literal_hit` already proved no literal contains the needle, so
        // literals below only feed carry context and skip the `contains` check.
        let mut w = wildcards.into_iter();
        let mut mk = markers.into_iter();
        let mut arity_ok = true;
        let mut step = |piece: &str, is_value: bool| -> bool {
            if piece.is_empty() {
                return false;
            }
            let pb = piece.as_bytes();

            // A match straddling the join must start in the carried context;
            // skip the join check unless the needle's first byte is in it.
            if win_len > 0 && win[..win_len].contains(&nb[0]) {
                let take = carry.min(pb.len());
                probe[..win_len].copy_from_slice(&win[..win_len]);
                probe[win_len..win_len + take].copy_from_slice(&pb[..take]);
                let pr = &probe[..win_len + take];
                if pr.len() >= nb.len() {
                    for i in 0..=(pr.len() - nb.len()) {
                        if pr[i] == nb[0] && &pr[i..i + nb.len()] == nb {
                            return true;
                        }
                    }
                }
            }
            if is_value && piece.contains(self.needle.as_str()) {
                return true;
            }
            if carry > 0 {
                if pb.len() >= carry {
                    win[..carry].copy_from_slice(&pb[pb.len() - carry..]);
                    win_len = carry;
                } else {
                    let keep = (win_len + pb.len()).min(carry) - pb.len();
                    win.copy_within(win_len - keep..win_len, 0);
                    win[keep..keep + pb.len()].copy_from_slice(pb);
                    win_len = keep + pb.len();
                }
            }
            false
        };

        for st in &self.shape {
            if found {
                break;
            }
            match *st {
                Step::Literal(a, b) => found = step(&self.template[a as usize..b as usize], false),
                Step::Wildcard => match w.next() {
                    Some(v) => found = step(v, true),
                    None => {
                        arity_ok = false;
                        break;
                    }
                },
                Step::Marker => match mk.next() {
                    Some(v) => found = step(v, true),
                    None => {
                        arity_ok = false;
                        break;
                    }
                },
            }
        }
        // On any arity mismatch, decline instead of guessing: a value left
        // over is as wrong as one missing, and only checking after the loop
        // catches both.
        if !arity_ok || (!found && (w.next().is_some() || mk.next().is_some())) {
            return None;
        }
        Some(found)
    }
}

/// Longest needle [`TemplateMatcher::matches`] will carry across a join in
/// stack space. Beyond this it declines and the caller renders. 256 bytes is
/// far past any substring a person types into a log search.
pub const MAX_CARRY: usize = 256;
