//! The thresholds the tree is built with, and what each one trades.

/// Tuning knobs, and the values SPEC.md records. The tree parameters are the
/// paper's; `min_matches` is the one that is not.
#[derive(Clone, Copy, Debug)]
pub struct DrainConfig {
    /// Total tree depth including root and leaf. Must be >= 3.
    pub depth: usize,
    /// Minimum similarity for a line to join an existing cluster.
    pub sim_threshold: f64,
    /// Maximum distinct children per internal node before new tokens are
    /// funnelled into that node's wildcard child.
    pub max_children: usize,
    /// A template with fewer stable tokens than this is not a template at all;
    /// its cluster becomes an overflow sink.
    pub min_stable_tokens: usize,
    /// Lines with more tokens than this skip the tree entirely.
    pub max_tokens: usize,
    /// How many lines a cluster must match before it becomes a template.
    ///
    /// The paper uses 1: the first line of a new shape is already a
    /// template. This defaults to 2, since a cluster that has matched only
    /// once has not shown its shape recurs.
    ///
    /// A line seen before its cluster earns a template is stored to the raw
    /// overflow channel, then rewritten as templated once the template
    /// exists. See `Miner::parse_again` and `BlockBuilder::push`.
    pub min_matches: u64,
}

impl Default for DrainConfig {
    fn default() -> Self {
        DrainConfig {
            depth: 4,
            sim_threshold: 0.5,
            max_children: 100,
            min_stable_tokens: 3,
            max_tokens: 512,
            min_matches: 2,
        }
    }
}

impl DrainConfig {
    /// Number of token-keyed layers between the length layer and the leaf.
    pub(super) fn token_layers(&self) -> usize {
        self.depth.saturating_sub(3)
    }
}
