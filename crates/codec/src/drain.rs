//! Drain: online log parsing with a fixed-depth parse tree (He et al., ICWS
//! 2017), applied to the masked form of each line.
//!
//! Two invariants are load-bearing for losslessness: a template's wildcard and
//! mask-marker counts never change once assigned, which is what lets the
//! block encoder transpose variables into columns; and generalising a literal
//! to a wildcard allocates a new template id instead of mutating the old one,
//! so a block sealed earlier keeps decoding against the text it was written
//! with.

mod config;
mod helpers;
mod matcher;
mod miner;
mod render;
mod stats;
mod types;

pub use config::DrainConfig;
use helpers::*;
pub use matcher::{TemplateMatcher, MAX_CARRY};
pub use miner::Miner;
pub use render::{
    for_each_piece, for_each_piece_kind, render, slot_counts, template_literals, Piece,
};
use stats::*;
pub use stats::{phases_on, ScanStats};
pub(crate) use types::Shape;
use types::*;
pub use types::{Parsed, Template};

use crate::hash::FxHashMap;
use crate::mask::{mask, MaskType, MaskVar, Masked, MASK_MARKER, WILDCARD_TOKEN};
use crate::{CodecError, Result};
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(test)]
mod shape_tests;
#[cfg(test)]
mod tests;
