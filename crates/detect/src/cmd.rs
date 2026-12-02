//! `logpress detect`: read the counters, run the detectors, print the list.
//!
//! The half of `logpress detect` that touches the store. `rules.rs` holds the
//! detectors themselves and is a pure function of its inputs, so the bench
//! harness can run it over a log file that was never ingested; everything that
//! opens a file, reads a clock or writes to a terminal is here.
//!
//! Two reads, costing very different things.
//!
//! * The default detectors ask `meta.db` for every service's per-minute
//!   counts over the whole history and never open a day file, so they are
//!   safe to run on a timer.
//! * `--paths`, `--metrics` and `--declared` decode every block in the range.
//!   A request's code path is the sequence of template ids one trace left
//!   behind, a metric's value is the text of a row's body, and a declared
//!   anomaly is a handful of reserved attributes on an ordinary log record.
//!   None of the three is summarised anywhere, so none can be answered
//!   without reading rows. One scan serves all three, keeping the marginal
//!   cost of the second and third flag close to nothing.
//!
//! # Where code lives
//!
//! - `cli.rs`: the subcommand's flags
//! - `engine.rs`: the run: read, detect, print
//! - `readings.rs`: what one run read, and the request paths it saw
//! - `counters.rs`: the detectors that only ask `meta.db`
//! - `blocks.rs`: the detectors that open block payloads
//! - `anomaly.rs`: the reserved attributes a declared anomaly is made of
//! - `changes.rs`: the deploys and config changes a card is stamped with
//! - `suppress.rs`: one `--suppress` rule, parsed
//! - `report.rs`: everything one run decided
//! - `printing.rs`: the report as a person reads it

mod anomaly;
mod blocks;
mod changes;
mod cli;
mod counters;
mod engine;
mod printing;
mod readings;
mod report;
mod suppress;

pub use cli::Args;
pub use engine::run;
pub use readings::{Paths, Reads};
pub use report::Report;

use anomaly::*;
use blocks::*;
use changes::*;
use counters::*;
use printing::*;
use readings::*;
use report::*;
use suppress::*;

use anyhow::{Context, Result};
use logpress_codec::block::{decode_block_filtered, decode_refs, RowFilter};
use logpress_codec::event::{AttrValue, Event};
use logpress_codec::hash::fnv1a64;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::baseline::{self, Baseline, Confidence, Level};
use crate::findings::{self, plural, Card, Finding, Suppressions, ANY_ROUTE, ANY_SERVICE};
use crate::fingerprint::{Canon, Fingerprint, Registry, Step};
use crate::rules::{
    densify, judge_forward, metric_detector, path_findings, Class, Declared, DeclaredKind,
    DeclaredScan, DeclaredSeen, Reading, RequestPath, Watched, PATH_BUCKET_NANOS,
};
use logpress_config::Config;
use logpress_query::tables::Tables;
use logpress_store::{bucket_of, SeriesQuery, Store};
use logpress_util::time::format_time;

#[cfg(test)]
mod tests;
