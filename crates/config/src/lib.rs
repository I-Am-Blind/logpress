//! Every logpress setting: where it is declared, what it defaults to, and the
//! rules it must satisfy before the agent starts.
//!
//! # Precedence
//!
//! Strictly, highest first:
//!
//! 1. a command-line flag
//! 2. an environment variable
//! 3. a key in the TOML file
//! 4. the built-in default
//!
//! Environment variables sit above the file by design: a deployment that
//! sets `LOGPRESS_BLOCK_EVENTS` in a unit file keeps winning over a
//! `logpress.toml` that someone later drops next to the binary.
//!
//! The order is realised by building the config in that order and letting each
//! later layer overwrite the earlier one: [`Config::from_file`] (or the
//! defaults), then [`Config::apply_env`], then [`Config::apply_cli`].
//!
//! # Discovery
//!
//! `--config <path>` if given, and then the file must exist; else
//! `./logpress.toml`; else `/etc/logpress/logpress.toml`; else all defaults.
//!
//! A file that is present but malformed is always a hard error: running on
//! defaults because of a misspelled key is the failure this crate exists to
//! prevent, so every section uses `deny_unknown_fields`.
//!
//! # Where a setting lives
//!
//! One file per group of TOML sections, so a setting can be followed end to end
//! without reading three thousand lines. A key is declared and defaulted in
//! exactly one of these, beside the paragraph saying why the default is what it
//! is:
//!
//! | file | sections |
//! | --- | --- |
//! | `server.rs` | `[server]`, `[forward]` |
//! | `storage.rs` | `[storage]`, `[compaction]`, `[retention]` |
//! | `ingest.rs` | `[ingest]`, `[capture]`, `[mining]` |
//! | `query.rs` | `[query]` |
//! | `logging.rs` | `[logging]`, `[experimental]` |
//!
//! The rest is what happens to those values:
//!
//! - `load.rs`: which file is read, and errors that name the file and the key
//! - `env.rs`: the `LOGPRESS_*` overrides, one row each in a table
//! - `profiles.rs`: the shipped profiles and the merge that puts one
//!   underneath the file's own keys
//! - `validate.rs`: the rules a value must satisfy
//! - `ceilings.rs`: the upper bounds, arithmetic over measured per-unit
//!   costs instead of rules
//! - `severity.rs`: OTLP's severity scale, which `[capture]` spells two of
//!   its settings in and three other crates read
//!
//! [`Config`] itself stays here, with the two layers short enough to read
//! beside it ([`Config::apply_cli`] and [`Config::use_collector_defaults`]).
//!
//! Why configuration is one crate instead of settings kept where they are
//! used: [`docs/adr/0003-one-place-for-every-setting.md`][adr].
//!
//! [adr]: https://github.com/logpress/logpress/blob/main/docs/adr/0003-one-place-for-every-setting.md

// Denied for the library, allowed in tests where `assert!` expands to `panic!`.
#![cfg_attr(
    not(test),
    deny(
        clippy::panic,
        clippy::todo,
        clippy::unimplemented,
        clippy::dbg_macro,
        clippy::mem_forget,
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::too_many_lines,
        clippy::cognitive_complexity,
        unreachable_pub
    )
)]

mod ceilings;
mod env;
mod ingest;
mod load;
mod logging;
mod profiles;
mod query;
mod server;
mod severity;
mod storage;
mod validate;

pub use self::profiles::profile;

// The whole public surface, gathered in one statement so every path a
// caller writes (`config::Storage`, `config::severity_name_for`, ...)
// resolves from the crate root, while the definitions live in files beside
// this one.
//
// No `allow(unused_imports)` here: an unused name must come off the list,
// not have its warning silenced.
pub use self::{
    ceilings::{IDS_PER_TRACE_BUDGET, MAX_SEMAPHORE_PERMITS},
    ingest::{Capture, Ingest, Mining, INGEST_CONN_FIXED_BYTES, INGEST_MAX_CONNECTIONS},
    logging::{Experimental, LogFormat, Logging},
    profiles::{profile_table, ProfileSel},
    query::{Query, QUERY_MAX_BODY, QUERY_MAX_CONNECTIONS},
    server::{is_sender_id, Forward, Server, SENDER_ID_CHARS},
    severity::{severity_band, severity_band_start, severity_name_for, Severity, SEVERITY_BANDS},
    storage::{Compaction, Retention, Storage},
};

use anyhow::{anyhow, Context, Result};
use logpress_codec::block::BlockConfig;
use logpress_codec::column::EncodeOpts;
use logpress_codec::drain::DrainConfig;
use serde::Deserialize;
use std::path::PathBuf;
use std::time::Duration;

/// Default socket. One agent per host serves every process on it.
pub const DEFAULT_SOCKET: &str = "/tmp/logpress.sock";
/// Default data directory, relative to the working directory.
pub const DEFAULT_DATA_DIR: &str = "./logpress-data";

/// The collector's own defaults, distinct from the agent's by design.
///
/// A collector and an agent on one host is the ordinary development setup.
/// Shared defaults would make the second to start fail on the directory
/// lock, a clear error nobody should have to hit.
const DEFAULT_COLLECTOR_SOCKET: &str = "/tmp/logpress-collector.sock";
const DEFAULT_COLLECTOR_DATA_DIR: &str = "./logpress-collector-data";
/// Looked for in the working directory when `--config` is not given.
pub const LOCAL_CONFIG_FILE: &str = "logpress.toml";
/// Looked for when neither `--config` nor a local file is present.
pub const SYSTEM_CONFIG_FILE: &str = "/etc/logpress/logpress.toml";

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub profile: ProfileSel,
    pub server: Server,
    pub retention: Retention,
    pub compaction: Compaction,
    pub forward: Forward,
    pub storage: Storage,
    pub ingest: Ingest,
    pub capture: Capture,
    pub mining: Mining,
    pub query: Query,
    pub logging: Logging,
    pub experimental: Experimental,
    /// Which settings a layer actually set. Not a section; see [`SetByALayer`].
    #[serde(skip)]
    set: SetByALayer,
}

/// Which settings some layer set, as opposed to leaving at the built-in
/// default.
///
/// For ordinary precedence (file, then environment, then flag) the last
/// write wins and nobody needs to remember who wrote it.
/// [`Config::use_collector_defaults`] is the exception: a different set of
/// defaults must leave alone anything a layer chose, which serde alone
/// cannot tell apart from an unwritten value equal to the default.
///
/// Two fields, not thirty: only the two settings `use_collector_defaults`
/// touches. Not a general provenance record.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct SetByALayer {
    socket: bool,
    data_dir: bool,
}

/// What a `threads` setting of 0 means, for the two sections that have one.
///
/// Two methods over one shared body, instead of one method on a shared
/// trait: `ingest.threads` and `query.threads` are separate settings that
/// may one day want different rules. The fallback of 4, for a machine that
/// will not say how many cores it has, is written once so the two cannot
/// disagree by accident.
fn resolve_threads(configured: usize) -> usize {
    if configured > 0 {
        return configured;
    }
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
}

/// Command-line values, each `None` when the flag was not given.
///
/// clap resolves a flag over its `env` fallback itself, so a `Some` here may
/// have come from either; both outrank the file, which is all this layer
/// needs to know.
#[derive(Debug, Clone, Default)]
pub struct CliOverrides {
    pub data_dir: Option<PathBuf>,
    pub socket: Option<PathBuf>,
    pub otlp_listen: Option<String>,
    pub otlp_grpc_listen: Option<String>,
    pub probe_listen: Option<String>,
    pub log_level: Option<String>,
    pub log_format: Option<String>,
    pub ingest_threads: Option<usize>,
}

impl Config {
    pub fn apply_process_env(&mut self) -> Result<()> {
        self.apply_env(|k| std::env::var(k).ok())
    }

    /// Swap in the collector's defaults, for values no layer has set.
    ///
    /// Only untouched values move: anything the file, the environment or a flag
    /// set is left exactly as it was, so this cannot override an explicit
    /// choice. Call before [`Config::apply_cli`] so a flag still wins.
    ///
    /// Asks which settings a layer actually set, instead of comparing against
    /// the agent's defaults: an operator who writes
    /// `data_dir = "./logpress-data"` explicitly has made a choice that a
    /// value comparison cannot hear, and comparing by value would silently
    /// move the collector to `./logpress-collector-data`.
    pub fn use_collector_defaults(&mut self) {
        if !self.set.socket {
            self.server.socket = PathBuf::from(DEFAULT_COLLECTOR_SOCKET);
        }
        if !self.set.data_dir {
            self.server.data_dir = PathBuf::from(DEFAULT_COLLECTOR_DATA_DIR);
        }
    }

    /// Overlay the command line. Beats everything.
    pub fn apply_cli(&mut self, o: &CliOverrides) -> Result<()> {
        if let Some(v) = &o.data_dir {
            self.server.data_dir = v.clone();
        }
        if let Some(v) = &o.otlp_listen {
            self.server.otlp_listen = (!v.is_empty()).then(|| v.clone());
        }
        if let Some(v) = &o.otlp_grpc_listen {
            self.server.otlp_grpc_listen = (!v.is_empty()).then(|| v.clone());
        }
        if let Some(v) = &o.probe_listen {
            self.server.probe_listen = (!v.is_empty()).then(|| v.clone());
        }
        if let Some(v) = &o.socket {
            self.server.socket = v.clone();
        }
        if let Some(v) = &o.log_level {
            self.logging.level = v.clone();
        }
        if let Some(v) = &o.log_format {
            self.logging.format = LogFormat::parse(v).map_err(|e| anyhow!("--log-format: {e}"))?;
        }
        if let Some(v) = o.ingest_threads {
            self.ingest.threads = v;
        }
        self.validate()
            .context("invalid configuration from the command line")
    }

    /// The miner's tuning, as the codec wants it.
    pub fn drain_config(&self) -> DrainConfig {
        DrainConfig {
            depth: self.mining.depth,
            sim_threshold: self.mining.sim_threshold,
            max_children: self.mining.max_children,
            min_stable_tokens: self.mining.min_stable_tokens,
            max_tokens: self.mining.max_tokens,
            min_matches: self.mining.min_matches,
        }
    }

    /// The block builder's tuning, as the codec wants it.
    ///
    /// The codec never sees this type: it is the agent that knows about TOML
    /// and environment variables, and `BlockConfig`/`EncodeOpts` are plain data
    /// the codec owns.
    pub fn block_config(&self) -> BlockConfig {
        BlockConfig {
            max_events: self.storage.block_events,
            zstd_level: self.storage.zstd_level,
            keep_uncompressed: false,
            seal_threads: self.ingest.effective_threads(),
            encode: self.encode_opts(),
            ngram_filter: self.storage.contains_filter,
            ip_tokens: self.storage.contains_filter,
        }
    }

    pub fn encode_opts(&self) -> EncodeOpts {
        EncodeOpts {
            measure_above_bytes: self.experimental.measure_above_bytes.unwrap_or(usize::MAX),
            measure_top_k: self.experimental.measure_top_k.unwrap_or(usize::MAX),
            dict_cost_compressed: self.experimental.dict_cost_compressed,
            freeze_dict: self.experimental.freeze_dict,
            // Overwritten by `BlockConfig::encode_opts` from the block's own
            // level; set here so options used without a block still measure right.
            measure_level: self.storage.zstd_level,
        }
    }

    pub fn block_max_age(&self) -> Duration {
        Duration::from_millis(self.storage.block_max_age_ms)
    }

    pub fn fsync_interval(&self) -> Duration {
        Duration::from_millis(self.ingest.fsync_interval_ms)
    }
}

#[cfg(test)]
mod tests {
    use super::storage::Synchronous;
    use super::*;
    use std::collections::HashMap;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k: &str| m.get(k).cloned()
    }

    #[test]
    fn empty_config_is_all_defaults() {
        assert_eq!(Config::parse("", None).unwrap(), Config::default());
        let c = Config::default();
        assert_eq!(c.storage.block_events, 262_144);
        assert_eq!(c.storage.zstd_level, 7);
        assert_eq!(c.storage.block_max_age_ms, 5_000);
        assert_eq!(c.storage.global_dict_chunk, 8192);
        assert_eq!(c.storage.sqlite_synchronous, Synchronous::Normal);
        assert!(!c.storage.contains_filter);
        assert_eq!(c.ingest.fsync_interval_ms, 100);
        assert_eq!(c.ingest.promote_min_len, 12);
        assert_eq!(c.ingest.promote_max_seen, 4_000_000);
        assert_eq!(c.mining.depth, 4);
        assert_eq!(c.logging.level, "info");
        assert_eq!(c.server.socket, PathBuf::from(DEFAULT_SOCKET));
        // Everything experimental is off, and that is the contract.
        assert_eq!(c.experimental, Experimental::default());
        assert_eq!(c.encode_opts().measure_above_bytes, usize::MAX);
        assert!(!c.encode_opts().freeze_dict);
    }

    /// The defaults here and the codec's own defaults are two copies of the
    /// same numbers; this is what stops them drifting.
    #[test]
    fn defaults_match_the_codec() {
        let c = Config::default();
        assert_eq!(c.drain_config().depth, DrainConfig::default().depth);
        assert_eq!(
            c.drain_config().sim_threshold,
            DrainConfig::default().sim_threshold
        );
        assert_eq!(
            c.drain_config().max_children,
            DrainConfig::default().max_children
        );
        assert_eq!(
            c.drain_config().min_stable_tokens,
            DrainConfig::default().min_stable_tokens
        );
        assert_eq!(
            c.drain_config().max_tokens,
            DrainConfig::default().max_tokens
        );
        assert_eq!(
            c.block_config().max_events,
            BlockConfig::default().max_events
        );
        assert_eq!(
            c.block_config().zstd_level,
            BlockConfig::default().zstd_level
        );
        assert_eq!(c.block_config().encode, EncodeOpts::default());
        assert_eq!(
            c.block_config().ngram_filter,
            BlockConfig::default().ngram_filter
        );
        assert_eq!(c.block_config().ip_tokens, BlockConfig::default().ip_tokens);
    }

    #[test]
    fn every_section_parses() {
        let c = Config::parse(
            r#"
            [server]
            socket = "/run/logpress.sock"
            data_dir = "/var/lib/logpress"
            [storage]
            block_events = 65536
            zstd_level = 3
            block_max_age_ms = 250
            global_dict_chunk = 4096
            sqlite_synchronous = "full"
            sqlite_cache_size = -65536
            sqlite_mmap_size = 268435456
            contains_filter = true
            [ingest]
            threads = 2
            fsync_interval_ms = 20
            promote_min_len = 16
            promote_max_seen = 1000
            [mining]
            depth = 5
            sim_threshold = 0.7
            max_children = 50
            min_stable_tokens = 4
            max_tokens = 256
            [query]
            threads = 3
            [logging]
            level = "debug"
            [experimental]
            measure_above_bytes = 65536
            measure_top_k = 4
            dict_cost_compressed = true
            freeze_dict = true
            train_zdicts = true
            "#,
            None,
        )
        .unwrap();
        assert_eq!(c.server.socket, PathBuf::from("/run/logpress.sock"));
        assert_eq!(c.storage.sqlite_synchronous, Synchronous::Full);
        assert_eq!(c.storage.sqlite_cache_size, Some(-65536));
        assert_eq!(c.ingest.fsync_interval_ms, 20);
        assert_eq!(c.drain_config().depth, 5);
        assert_eq!(c.query.effective_threads(), 3);
        assert_eq!(c.ingest.effective_threads(), 2);
        assert_eq!(c.block_config().seal_threads, 2);
        assert!(c.block_config().ngram_filter);
        assert!(c.block_config().ip_tokens);
        assert_eq!(c.encode_opts().measure_above_bytes, 65536);
        assert_eq!(c.encode_opts().measure_top_k, 4);
        assert!(c.experimental.train_zdicts);
        // The measurement level follows the configured block level, so it
        // is not a constant.
        assert_eq!(c.block_config().encode_opts().measure_level, 3);
    }

    #[test]
    fn flag_beats_env_beats_file_beats_default() {
        // data_dir is set at all four levels at once; only the flag may survive.
        let mut c = Config::parse("[server]\ndata_dir = \"/from-file\"\n", None).unwrap();
        assert_eq!(c.server.data_dir, PathBuf::from("/from-file"));
        c.apply_env(env(&[("LOGPRESS_DATA", "/from-env")])).unwrap();
        assert_eq!(c.server.data_dir, PathBuf::from("/from-env"));
        c.apply_cli(&CliOverrides {
            data_dir: Some(PathBuf::from("/from-flag")),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(c.server.data_dir, PathBuf::from("/from-flag"));

        // And with each layer removed in turn, the next one down takes over.
        let mut c = Config::parse("[server]\ndata_dir = \"/from-file\"\n", None).unwrap();
        c.apply_env(env(&[("LOGPRESS_DATA", "/from-env")])).unwrap();
        c.apply_cli(&CliOverrides::default()).unwrap();
        assert_eq!(c.server.data_dir, PathBuf::from("/from-env"));

        let mut c = Config::parse("[server]\ndata_dir = \"/from-file\"\n", None).unwrap();
        c.apply_env(env(&[])).unwrap();
        c.apply_cli(&CliOverrides::default()).unwrap();
        assert_eq!(c.server.data_dir, PathBuf::from("/from-file"));

        let mut c = Config::default();
        c.apply_env(env(&[])).unwrap();
        c.apply_cli(&CliOverrides::default()).unwrap();
        assert_eq!(c.server.data_dir, PathBuf::from(DEFAULT_DATA_DIR));
    }

    /// The collector substitutes its defaults where nothing was said.
    ///
    /// Kept beside the test below, so that a change to either half of the
    /// property cannot quietly delete the other.
    #[test]
    fn the_collector_substitutes_for_what_no_layer_set() {
        let mut c = Config::default();
        c.apply_env(env(&[])).unwrap();
        c.use_collector_defaults();
        assert_eq!(c.server.socket, PathBuf::from(DEFAULT_COLLECTOR_SOCKET));
        assert_eq!(c.server.data_dir, PathBuf::from(DEFAULT_COLLECTOR_DATA_DIR));

        // A file that names something else is left alone.
        let mut c = Config::parse("[server]\ndata_dir = \"/var/lib/x\"\n", None).unwrap();
        c.use_collector_defaults();
        assert_eq!(c.server.data_dir, PathBuf::from("/var/lib/x"));
    }

    /// Writing the agent's default down is still a choice, and the
    /// collector has to treat it as one.
    ///
    /// `use_collector_defaults` asks whether anyone chose the value, not
    /// whether it equals the agent's default. Judging by equality would
    /// move the collector to `./logpress-collector-data` while a value
    /// explicitly written stayed put.
    #[test]
    fn the_collector_keeps_a_file_value_that_equals_the_agents_default() {
        let toml =
            format!("[server]\nsocket = \"{DEFAULT_SOCKET}\"\ndata_dir = \"{DEFAULT_DATA_DIR}\"\n");
        let mut c = Config::parse(&toml, None).unwrap();
        c.use_collector_defaults();
        assert_eq!(
            c.server.data_dir,
            PathBuf::from(DEFAULT_DATA_DIR),
            "the file said this directory and the collector took another"
        );
        assert_eq!(c.server.socket, PathBuf::from(DEFAULT_SOCKET));
    }

    /// Same question one layer up: the environment says it, and it equals
    /// the default.
    ///
    /// Its own test, not another assertion above: the file's answer comes
    /// from the TOML table before serde runs, the environment's from
    /// `apply_env`, and a fix to one does not fix the other.
    #[test]
    fn the_collector_keeps_an_env_value_that_equals_the_agents_default() {
        let mut c = Config::default();
        c.apply_env(env(&[
            ("LOGPRESS_SOCKET", DEFAULT_SOCKET),
            ("LOGPRESS_DATA", DEFAULT_DATA_DIR),
        ]))
        .unwrap();
        c.use_collector_defaults();
        assert_eq!(c.server.socket, PathBuf::from(DEFAULT_SOCKET));
        assert_eq!(c.server.data_dir, PathBuf::from(DEFAULT_DATA_DIR));
    }

    /// A profile is a layer of defaults, so it does not count as having said
    /// anything about the two settings the collector substitutes.
    ///
    /// No shipped profile touches `[server]`, so this pins the reading of
    /// the user's table, not the merged one, against a profile that one day
    /// might.
    #[test]
    fn a_profile_does_not_stop_the_collector_substituting() {
        let mut c = Config::parse("[profile]\nname = \"realtime\"\n", None).unwrap();
        c.use_collector_defaults();
        assert_eq!(c.server.data_dir, PathBuf::from(DEFAULT_COLLECTOR_DATA_DIR));
    }

    #[test]
    fn zero_threads_means_one_per_core() {
        assert!(Query::default().effective_threads() >= 1);
        assert_eq!(
            Query {
                threads: 2,
                ..Default::default()
            }
            .effective_threads(),
            2
        );
        // The write path resolves its own number the same way; the two are
        // separate settings by design.
        assert!(Ingest::default().effective_threads() >= 1);
        assert_eq!(
            Ingest {
                threads: 2,
                ..Default::default()
            }
            .effective_threads(),
            2
        );
    }
}
