//! `[storage]`, `[compaction]` and `[retention]`: what a block looks like on
//! disk, and how long it stays there.
//!
//! Three separate sections, kept in one file because none can be tuned
//! without the other two: the compaction threshold is a fraction of
//! `storage.block_events`, and retention bounds what the first two write.
//!
//! Field order inside each struct is observable: `tests/config_example.rs`
//! reads a section's keys from serde's "expected one of" list, so fields are
//! not reordered for tidiness.

use anyhow::{bail, Result};
use serde::Deserialize;

/// `[storage]`: block shape, compression, and the SQLite durability knobs.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Storage {
    /// Events per block. Env: `LOGPRESS_BLOCK_EVENTS`.
    pub block_events: usize,
    /// zstd level every column is written at. Env: `LOGPRESS_ZSTD_LEVEL`.
    pub zstd_level: i32,
    /// Seal a partial block after this long, so a quiet service still becomes
    /// queryable. Env: `LOGPRESS_BLOCK_MAX_AGE_MS`.
    pub block_max_age_ms: u64,
    /// Global-dictionary entries per stored chunk. Safe to change: chunk
    /// boundaries are recorded per row, so old chunks stay readable.
    pub global_dict_chunk: usize,
    /// `PRAGMA synchronous` for every database this agent opens.
    pub sqlite_synchronous: Synchronous,
    /// `PRAGMA cache_size`. Positive is pages, negative is KiB, SQLite's own
    /// convention. Unset leaves SQLite's default in place.
    pub sqlite_cache_size: Option<i64>,
    /// `PRAGMA mmap_size`, in bytes. Unset leaves SQLite's default in place.
    pub sqlite_mmap_size: Option<u64>,
    /// Build the per-block filters that let `--contains` skip a block holding
    /// no line with the word searched for. Env: `LOGPRESS_CONTAINS_FILTER`.
    pub contains_filter: bool,
}

impl Default for Storage {
    fn default() -> Self {
        Storage {
            block_events: logpress_codec::block::DEFAULT_BLOCK_EVENTS,
            zstd_level: logpress_codec::block::DEFAULT_ZSTD_LEVEL,
            block_max_age_ms: 5_000,
            global_dict_chunk: 8192,
            sqlite_synchronous: Synchronous::Normal,
            sqlite_cache_size: None,
            sqlite_mmap_size: None,
            contains_filter: false,
        }
    }
}

/// `PRAGMA synchronous` levels, spelled as SQLite spells them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Synchronous {
    Off,
    Normal,
    Full,
    Extra,
}

impl<'de> Deserialize<'de> for Synchronous {
    /// Accepts the SQLite spellings in any case, and the numeric forms SQLite
    /// also accepts, because that is what someone copying a pragma out of the
    /// SQLite docs will write.
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Synchronous::parse(&s).map_err(serde::de::Error::custom)
    }
}

impl Synchronous {
    pub fn as_pragma(self) -> &'static str {
        match self {
            Synchronous::Off => "OFF",
            Synchronous::Normal => "NORMAL",
            Synchronous::Full => "FULL",
            Synchronous::Extra => "EXTRA",
        }
    }

    fn parse(s: &str) -> Result<Self> {
        Ok(match s.trim().to_ascii_lowercase().as_str() {
            "off" | "0" => Synchronous::Off,
            "normal" | "1" => Synchronous::Normal,
            "full" | "2" => Synchronous::Full,
            "extra" | "3" => Synchronous::Extra,
            other => bail!("expected one of off, normal, full, extra; got {other:?}"),
        })
    }
}

/// `[compaction]`: merging small blocks back into full ones.
///
/// A block sealed early by its age trigger pays a full block's fixed
/// overhead over fewer events; compaction recovers that later, off the
/// ingest path.
///
/// Unhurried by design: a bounded number of blocks per pass, on a timer, on
/// the writer thread.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Compaction {
    pub enabled: bool,
    /// Blocks below this many events are candidates. Defaults to an eighth of
    /// `storage.block_events`, resolved at startup when left unset, so lowering
    /// the block size does not silently make every block a candidate.
    pub min_block_events: Option<u64>,
    /// Candidates merged in one pass. A pass decodes all of them into memory at
    /// once, so this bounds the transient cost.
    pub max_blocks_per_pass: usize,
    pub check_interval_secs: u64,
}

impl Default for Compaction {
    fn default() -> Self {
        Compaction {
            // On by default: the cost is bounded and the alternative is that a
            // realtime profile quietly stores several times what it needs to.
            enabled: true,
            min_block_events: None,
            max_blocks_per_pass: 16,
            check_interval_secs: 300,
        }
    }
}

impl Compaction {
    /// The event count below which a block is a compaction candidate.
    ///
    /// An eighth of a full block by default. Anything larger and a merged block
    /// would immediately be a candidate itself, which is how a compactor ends
    /// up rewriting the same data forever.
    pub fn threshold(&self, block_events: usize) -> u64 {
        self.min_block_events
            .unwrap_or_else(|| (block_events as u64 / 8).max(1))
    }
}

/// `[retention]`: when old data is deleted.
///
/// Deletion is by whole day file: `rm`, not a `DELETE` that leaves the file
/// the same size. Both limits apply, whichever is reached first, oldest day
/// first; the day currently being written is never removed.
///
/// `meta.db` (templates, attribute keys, the global dictionary) is
/// append-only and not reclaimed by deleting days.
///
/// # Importing old data
///
/// Age comes from the event, not the file's creation time, so importing an
/// old archive can make the next retention pass delete most of it. Set
/// `max_age_days = 0` first if the data must outlive the limit.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Retention {
    /// Delete day files older than this many days. `0` disables the age limit.
    pub max_age_days: u32,
    /// Delete oldest day files while the data directory exceeds this many
    /// bytes. Unset means no size limit, so on a bounded volume this is the
    /// one to set.
    pub max_disk_bytes: Option<u64>,
    /// How often retention is evaluated. Cheap: it stats the day files.
    pub check_interval_secs: u64,
    /// Delete alert counters older than this many days. `0` keeps them
    /// forever.
    ///
    /// Longer than `max_age_days` by design: the counters summarize raw data
    /// and outlive it, stored in `meta.db` instead of a day file. A shorter
    /// value is refused at startup.
    pub rollup_max_age_days: u32,
}

impl Default for Retention {
    fn default() -> Self {
        // 30 days keeps an unattended store from growing without bound. The
        // size cap is opt-in, since a default byte limit would delete data
        // on a schedule nobody chose.
        Retention {
            max_age_days: 30,
            max_disk_bytes: None,
            check_interval_secs: 300,
            rollup_max_age_days: 365,
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::Config;

    #[test]
    fn bad_synchronous_value_is_rejected() {
        let e = Config::parse("[storage]\nsqlite_synchronous = \"sometimes\"\n", None)
            .unwrap_err()
            .to_string();
        assert!(e.contains("sqlite_synchronous"), "{e}");
    }
}
