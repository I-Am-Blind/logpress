//! When a repeated string earns a place in the database-wide dictionary.

use super::*;

/// When a long string earns a global-dictionary entry.
///
/// Resolved from `[ingest]` and carried alongside the sighting sets, because
/// both call sites of [`promote_recurring_into`] have to agree with each other
/// and with [`roll_block_sightings`]: the bound is on the same two sets.
#[derive(Clone, Copy, Debug)]
pub struct PromoteConfig {
    pub min_len: usize,
    pub max_seen: usize,
}

impl Default for PromoteConfig {
    fn default() -> Self {
        PromoteConfig {
            min_len: 12,
            max_seen: 4_000_000,
        }
    }
}

impl PromoteConfig {
    pub fn from_config(cfg: &Config) -> Self {
        PromoteConfig {
            min_len: cfg.ingest.promote_min_len,
            max_seen: cfg.ingest.promote_max_seen,
        }
    }
}
