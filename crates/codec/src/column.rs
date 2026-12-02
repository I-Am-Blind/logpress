//! Typed columns.
//!
//! A column is a run of same-role values from one block. The encoder builds
//! every representation whose values survive the canonical round-trip check in
//! [`crate::value`]: typed forms, a run-length form, a block-shared string
//! dictionary, and raw bytes. It ranks them and keeps the cheapest.
//!
//! Every candidate is built and ranked, never short-circuited, because the
//! decision has to be made on *compressed* size, and that is not knowable
//! until the candidates all exist. Raw is the baseline every other candidate
//! is beaten against, not a last resort.
//!
//! Row counts are never stored in a column: the block header already knows how
//! many rows a group has, and duplicating it would just be another thing that
//! can disagree.
//!
//! # Where code lives
//!
//! - `tags.rs`: the tag byte at the head of a column, and what it means
//! - `opts.rs`: the selector knobs and why each defaults off
//! - `global.rs`: the database-wide dictionary and the `GlobalSource` trait
//! - `dict.rs`: the per-block dictionary
//! - `encode.rs`: the write path for integer and string columns
//! - `decode_int.rs`, `decode_str.rs`: reading them back
//! - `attr.rs`: attribute columns
//!
//! The submodules are private and everything public is re-exported here, so
//! `logpress_codec::column::X` stays the one path callers use and moving an
//! item between files is never a breaking change.

mod attr;
mod decode_int;
mod decode_str;
mod dict;
mod encode;
mod global;
mod opts;
mod tags;

pub use attr::{decode_attr_column, encode_attr_column, read_tagged_attr};
pub use decode_int::{decode_int_column, RowColumn};
pub use decode_str::{decode_str_column, decode_str_column_packed, PackedStrs, StrColumn};
pub use dict::{decode_dict, preintern_repeats, DictBuilder};
pub use encode::{
    encode_int_column, encode_str_column, encode_str_column_no_dict, front_encode, raw_encode,
};
pub use global::{GlobalDict, GlobalSource, NoGlobal};
pub use opts::EncodeOpts;
// Glob import: adding a value type is then one edit instead of two.
pub use tags::*;
// Separate because it is `pub(crate)`, and a `pub use` cannot carry it.
pub(crate) use attr::write_tagged_attr;

use crate::bits::{BitReader, BitWriter};
use crate::block::{ROLE_ATTR, ROLE_OBS, ROLE_OVERFLOW, ROLE_SEVTEXT, ROLE_VAR};
use crate::error::{CodecError, Result};
use crate::event::AttrValue;
use crate::hash::FxHashMap;
use crate::value::*;
use crate::varint::{
    uvarint_len, write_bytes, write_svarint, write_uvarint, zigzag_encode, Reader,
};
use std::collections::{BTreeMap, HashSet};
