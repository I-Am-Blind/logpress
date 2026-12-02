//! `[logging]` and `[experimental]`: the agent's own diagnostics, and knobs
//! kept only so a measurement can be repeated.
//!
//! Field order inside each struct is observable: `tests/config_example.rs`
//! reads a section's keys from serde's "expected one of" list, so fields are
//! not reordered for tidiness.

use anyhow::{bail, Result};
use serde::Deserialize;

/// `[logging]`: the agent's own diagnostics, not the telemetry it stores.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Logging {
    /// A `tracing` env-filter directive: a bare level like `info`, or something
    /// targeted like `logpress_ingest=debug,warn`.
    /// Env: `LOGPRESS_LOG`.
    pub level: String,
    /// How each line is written. Env: `LOGPRESS_LOG_FORMAT`.
    pub format: LogFormat,
}

impl Default for Logging {
    fn default() -> Self {
        Logging {
            level: "info".into(),
            format: LogFormat::default(),
        }
    }
}

/// How a diagnostic line is written.
///
/// Backed by serde's enum deserialization, so an unknown value gets the same
/// "unknown variant" message an unknown key already does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    /// `tracing-subscriber`'s human-readable line. The default, so a person
    /// running this in a terminal reads prose.
    #[default]
    Text,
    /// One JSON object per line: `ts`, `level`, `target`, `msg`.
    ///
    /// Only `ts`, `level` and `target` are structured; everything inside
    /// `msg`, including numbers, stays plain text.
    Json,
}

impl LogFormat {
    /// Parse the value an environment variable or a flag supplied.
    ///
    /// Separate from `Deserialize`: these two arrive as plain strings outside
    /// serde, so they need their own error message. It names no key, since
    /// the two callers each use a different one.
    pub fn parse(s: &str) -> Result<Self> {
        match s.trim() {
            "text" => Ok(LogFormat::Text),
            "json" => Ok(LogFormat::Json),
            other => bail!("{other:?} is not a log format (the two are \"text\" and \"json\")"),
        }
    }
}

/// `[experimental]`: measured, kept, and off.
///
/// Every knob here is off by default; each is configurable so a measurement
/// can be reproduced or tried against a different corpus. See
/// `docs/CONFIGURATION.md` and [`logpress_codec::column::EncodeOpts`] for the
/// numbers.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Experimental {
    /// Compress candidate encodings before choosing, for columns at least this
    /// many bytes. Unset (the default) never does. Env: `LOGPRESS_MEASURE_ABOVE`.
    pub measure_above_bytes: Option<usize>,
    /// How many candidates to compress. Unset means all of them.
    /// Env: `LOGPRESS_MEASURE_TOP_K`.
    pub measure_top_k: Option<usize>,
    /// Charge the dictionary candidate for its new entries at compressed size.
    /// Env: `LOGPRESS_DICT_COMPRESSED_COST`.
    pub dict_cost_compressed: bool,
    /// Freeze block-dictionary membership after the pre-intern pass.
    /// Env: `LOGPRESS_FREEZE_DICT`.
    pub freeze_dict: bool,
    /// Collect column samples and train per-role zstd dictionaries.
    /// Env: `LOGPRESS_TRAIN_ZDICTS`.
    pub train_zdicts: bool,
}
