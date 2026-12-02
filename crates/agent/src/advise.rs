//! Offline layout advisor: `logpress advise <logfile>`.
//!
//! The online encoder picks a column representation from candidates'
//! uncompressed size, a proxy for the real end-to-end cost. This command
//! ingests a sample, compresses every encoding that could represent each
//! column, and reports which one is actually smallest, then sweeps block size
//! and zstd level end to end. Every number reported is measured; the two that
//! are derived instead are labelled `estimated`.
//!
//! ## Dictionary encodings
//!
//! `VT_DICT` strings go into the block-shared dictionary (the `ROLE_DICT`
//! column), not the column that caused them, so a column's stored size
//! understates what dict-encoding it cost. Two bases are reported:
//!
//! * **self-contained**: `zstd(column) + zstd(the dictionary entries this
//!   column alone would add)`. An upper bound for dict, since a real block
//!   shares entries across columns.
//! * **as stored**: what the block actually wrote, which for a dict column
//!   excludes its dictionary entries.
//!
//! A column counts as a conservative miss only when a candidate beat the
//! chosen encoding on the as-stored basis.
//!
//! - `cli.rs`: the flags
//! - `sample.rs`: the input read and one ingest of it, measured
//! - `header.rs`: a block's group header, walked for row counts
//! - `encodings.rs`: what could hold a column and what each would cost
//! - `analysis.rs`: what was chosen against what was available
//! - `report.rs`: what a run decided
//! - `driver.rs`: the run itself
//! - `print.rs`: the report as text

mod analysis;
mod cli;
mod driver;
mod encodings;
mod header;
mod print;
mod report;
mod sample;

use analysis::*;
pub(crate) use cli::Args;
pub(crate) use driver::run;
use encodings::*;
use header::*;
use print::*;
use report::*;
use sample::*;

use anyhow::{Context, Result};
use logpress_codec::bits::{BitReader, BitWriter};
use logpress_codec::block::{
    role_name, BlockConfig, SealedBlock, ROLE_ATTR, ROLE_ATTRIRREG, ROLE_DICT, ROLE_OVERFLOW,
    ROLE_REPEAT, ROLE_SEVTEXT, ROLE_VAR,
};
use logpress_codec::column::{
    decode_dict, decode_str_column, encode_str_column, front_encode, raw_encode, vtype_name,
    DictBuilder, EncodeOpts, GlobalDict, VT_ATTR_STR, VT_BOOL, VT_CONST, VT_DEC, VT_DICT, VT_DUR,
    VT_FRONT, VT_HEX, VT_INT, VT_INT_DELTA, VT_INT_FOR, VT_IPV4, VT_RAW, VT_RLE, VT_UUID,
};
use logpress_codec::drain::DrainConfig;
use logpress_codec::value::{
    canon_bool, canon_decimal, canon_duration, canon_hex, canon_int, canon_ipv4, canon_uuid,
};
use logpress_codec::varint::{write_bytes, write_svarint, write_uvarint, Reader};
use logpress_ingest::mined::{MinedIngest, Pushed, Records};
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Instant;

/// Group kinds in the block header, mirrored from `block.rs` (private there)
/// to walk the header for each group's row count.
const GK_TEMPLATE: u8 = 0;
const GK_OVERFLOW: u8 = 1;

#[cfg(test)]
mod tests;
