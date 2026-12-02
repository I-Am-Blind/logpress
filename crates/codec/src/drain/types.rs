//! What a template, a cluster, a tree node and a parse outcome are.

use super::*;

/// An immutable, persisted template. `id` is dense and assigned in first-seen
/// order; it is never reused or renumbered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Template {
    pub id: u32,
    /// `"{service}\u{1}{severity}"`.
    pub scope: String,
    /// Template tokens joined by a single space. `<#>` marks a Drain wildcard,
    /// `<*>` a surviving mask marker.
    pub text: String,
    /// One entry per variable, in encoder column order: wildcards first, then
    /// surviving mask markers. Hints only: the column encoder re-derives the
    /// actual storage type from the values.
    pub var_types: Vec<MaskType>,
    /// A newer version of this template exists; do not reload into the tree.
    pub superseded: bool,
    /// This cluster is an overflow sink; it never labels an event.
    pub overflow: bool,
    /// Supplied by an SDK, not mined. Never reinstated into the parse tree on
    /// restore, so a mined line can't generalize and supersede a template an
    /// SDK still references by id.
    pub authored: bool,
}

impl Template {
    /// Split into `(service, severity)`.
    pub fn scope_parts(&self) -> (&str, i32) {
        match self.scope.split_once('\u{1}') {
            Some((s, sev)) => (s, sev.parse().unwrap_or(0)),
            None => (self.scope.as_str(), 0),
        }
    }

    /// Number of Drain wildcards, i.e. leading variable columns.
    ///
    /// Computed from the template's text by [`slot_counts`], the same count
    /// the block encoder and [`template_literals`] must agree on;
    /// `arity_is_fixed_per_template` checks it matches `var_types`.
    pub fn n_wildcards(&self) -> usize {
        slot_counts(&self.text).0
    }

    /// Number of surviving mask markers, i.e. trailing variable columns.
    pub fn n_markers(&self) -> usize {
        slot_counts(&self.text).1
    }
}

/// Identifies one cluster of lines the miner reads as the same message.
///
/// Lets a caller tell two lines of the same shape apart from two lines that
/// merely both went to overflow. That matters while a shape hasn't recurred
/// enough to have a template yet (`min_matches`): the caller can watch for it
/// earning one and revisit the row, as `BlockBuilder::push` does.
///
/// Valid only within one miner's live state: meaningless to another miner,
/// does not survive [`Miner::restore`], and must never be persisted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Shape(pub(super) u32);

/// Outcome of parsing one body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Parsed {
    Template {
        template_id: u32,
        /// Original (unmasked) text of each `<#>` token, in token order.
        wildcards: Vec<String>,
        /// Raw text of each surviving `<*>`, in appearance order.
        markers: Vec<MaskVar>,
    },
    /// Not template-shaped; belongs in the raw overflow channel.
    Overflow,
}

#[derive(Debug)]
pub(super) struct Cluster {
    pub(super) tokens: Vec<Box<str>>,
    /// `None` while the cluster is provisional, i.e. has matched fewer than
    /// `min_matches` lines and so has no template yet.
    pub(super) template_id: Option<u32>,
    pub(super) overflow: bool,
    pub(super) n_matches: u64,
    /// `(token index, type)` for every mask marker seen when the cluster was
    /// created. Token indices are stable because a leaf holds one token count.
    pub(super) mask_types: Vec<(u32, MaskType)>,
    /// The leaf holding this cluster, and its position in that leaf's lists.
    /// Fixed at creation: generalising a cluster rewrites its tokens but never
    /// moves it, so this is where its cached parameter count stays.
    pub(super) leaf: u32,
    pub(super) slot: u32,
}

#[derive(Debug, Default)]
pub(super) struct Node {
    pub(super) children: FxHashMap<Box<str>, u32>,
    pub(super) wildcard: Option<u32>,
    pub(super) clusters: Vec<u32>,
    /// `pars[i]` is the parameter count of `clusters[i]`, kept beside the ids
    /// instead of read from the cluster, so ruling a candidate out costs one
    /// sequential `u32` read, not a walk into [`Miner::clusters`].
    pub(super) pars: Vec<u32>,
    /// `bits[i]` is [`literal_bits`] of `clusters[i]`, kept beside `pars` for
    /// the same reason: ruling it out costs one `u64` and an `AND`, instead
    /// of a nine-token string walk.
    pub(super) bits: Vec<u64>,
}

impl Node {
    /// Attach a cluster to this leaf, and say where it landed.
    pub(super) fn attach(&mut self, cid: u32, pars: u32, bits: u64) -> u32 {
        let slot = self.clusters.len() as u32;
        self.clusters.push(cid);
        self.pars.push(pars);
        self.bits.push(bits);
        slot
    }
}
