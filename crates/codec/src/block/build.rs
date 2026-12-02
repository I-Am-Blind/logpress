//! The write path: buffering events, then sealing them into a block.
//!
//! [`BlockBuilder`] accumulates events in arrival order, interning shared
//! submessages (resources, scopes, contexts, stack frame blocks) so each is
//! stored once per block. [`BlockBuilder::seal`] transposes the buffer into
//! columns grouped by template, compresses each column, and emits a
//! [`SealedBlock`].
//!
//! Layout decisions (which streams exist, row and column order) live here.
//! The primitives that pack a stream into bytes live in `codecs.rs`.
//! [`BlockConfig`] lives here, not in `format.rs`, because it is policy: a
//! block written with a different `max_events` or `zstd_level` is still
//! valid.

mod builder;
mod compress;
mod config;
mod prepare;
mod push;
mod seal;
mod sealed;

pub use config::{BlockConfig, DEFAULT_BLOCK_EVENTS, DEFAULT_ZSTD_LEVEL};
pub use prepare::{Prepared, TextFacts};
pub use sealed::{BlockCounts, ColumnStat, ResourceRows, SealedBlock};

use crate::bigram::BigramMap;
use crate::bits::BitWriter;
use crate::bloom::Bloom;
use crate::column::{
    encode_attr_column, encode_int_column, encode_str_column, preintern_repeats, write_tagged_attr,
    DictBuilder, EncodeOpts, GlobalDict,
};
use crate::drain::{for_each_piece, Miner, Parsed, Shape};
use crate::error::{CodecError, Result};
use crate::event::{AttrValue, Body, Event};
use crate::hash::{fnv1a64, FxHashMap};
use crate::keys::KeyDict;
use crate::mask::{mask, Masked};
use crate::ngram::NgramFilter;
use crate::stack::{frames_hash, split_stack};
use crate::token::{TokenFilter, TokenSet};
use crate::varint::{write_bytes, write_svarint, write_uvarint};
use crate::{BLOCK_MAGIC, FORMAT_VERSION};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::block::codecs::{
    choose_obs_unit, choose_ts_unit, compress_column, encode_blobs, encode_dod, encode_id_column,
    ZDicts,
};
use crate::block::decode::BodyOrigin;
use crate::block::format::*;

#[derive(Debug, Default, Clone)]
struct Pending {
    ts: u64,
    obs: u64,
    repeat: bool,
    sev: i32,
    sev_text: String,
    kind: u8,
    tpl: u32,
    /// Drain wildcards followed by surviving mask markers.
    vars: Vec<String>,
    raw_body: String,
    other_body: Vec<u8>,
    stack_hash: u64,
    attr_keys: Vec<u32>,
    attr_vals: Vec<AttrValue>,
    ctx: Option<u32>,
    dropped: u32,
    flags: u32,
    trace: Option<[u8; 16]>,
    span: Option<[u8; 8]>,
    res: u32,
    scope: u32,
}

impl Pending {
    fn is_templated(&self) -> bool {
        self.kind == KIND_TEMPLATE || self.kind == KIND_STACK_TEMPLATE
    }
    fn is_overflow(&self) -> bool {
        self.kind == KIND_OVERFLOW || self.kind == KIND_STACK_OVERFLOW
    }
    fn is_stack(&self) -> bool {
        self.kind == KIND_STACK_TEMPLATE || self.kind == KIND_STACK_OVERFLOW
    }
}

/// The service a resource index names, or `""` where it names none.
fn service_of(res_services: &[String], res: u32) -> &str {
    res_services.get(res as usize).map_or("", String::as_str)
}

#[derive(Debug)]
pub struct BlockBuilder {
    cfg: BlockConfig,
    events: Vec<Pending>,
    resources: Vec<Vec<u8>>,
    res_services: Vec<String>,
    res_index: FxHashMap<u64, u32>,
    scopes: Vec<Vec<u8>>,
    scope_index: FxHashMap<u64, u32>,
    stacks: BTreeMap<u64, String>,
    /// Contexts declared in this block, and an index for deduplicating them.
    contexts: Vec<Vec<(u32, AttrValue)>>,
    context_index: FxHashMap<u64, u32>,
    raw_bytes: u64,
    prev: Option<Event>,
    /// Template id and variables of the previous event on the pre-templated
    /// path, so REPEAT works there too. `None` after a mined push, so mixing
    /// the two paths can never match against a stale key.
    prev_tpl: Option<(u32, Vec<String>)>,
    /// Rows stored raw only because their shape had not recurred often enough
    /// to have a template yet, indexed by the shape they are waiting on. See
    /// [`BlockBuilder::earn_templates`].
    awaiting: FxHashMap<Shape, Vec<usize>>,
    /// The shape the newest non-repeat row is waiting on, while it is still
    /// waiting. See [`BlockBuilder::count_repeat`].
    last_shape: Option<Shape>,
    /// Byte pairs of every line pushed so far. Accumulated here because only
    /// the push paths have the rendered line (or, on the templated path,
    /// the pieces it is made of).
    bigrams: BigramMap,
    /// Distinct UUIDs and hex runs of every line pushed so far, accumulated
    /// beside `bigrams` and for the same reason.
    tokens: TokenSet,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::decode_block;

    /// `measure_level` tracks `zstd_level`, so compression candidates are
    /// always scored at the level the block is actually written at.
    #[test]
    fn the_measurement_level_follows_the_block_level() {
        for level in [1, 3, 7, 12, 19, 22] {
            let cfg = BlockConfig {
                zstd_level: level,
                ..Default::default()
            };
            assert_eq!(cfg.encode_opts().measure_level, level);
        }
        // And it wins over anything a caller left in `encode`.
        let cfg = BlockConfig {
            zstd_level: 19,
            encode: EncodeOpts {
                measure_level: 1,
                ..EncodeOpts::default()
            },
            ..Default::default()
        };
        assert_eq!(cfg.encode_opts().measure_level, 19);
        assert_eq!(BlockConfig::default().encode, EncodeOpts::default());
    }

    fn text_event(ts: u64, body: &str) -> Event {
        Event {
            time_unix_nano: ts,
            observed_time_unix_nano: ts,
            severity_number: 9,
            body: Body::Text(body.to_string()),
            attributes: vec![("worker".to_string(), AttrValue::Str("w1".into()))],
            ..Default::default()
        }
    }

    /// One block's worth of every body kind: a shape that earns a template, a
    /// one-off that does not, a stack trace, a non-text body, and a line too
    /// short to reach the tree.
    fn mixed_events(base: u64) -> Vec<Event> {
        let mut evs = Vec::new();
        for i in 0..20u64 {
            evs.push(text_event(
                base + i * 1_000_000,
                &format!("Handler finished request {i} in {} ms", i % 7),
            ));
        }
        evs.push(text_event(
            base + 100_000_000,
            "quiesce barrier withdrew unattended shard replica",
        ));
        for i in 0..4u64 {
            evs.push(text_event(
                base + (200 + i) * 1_000_000,
                &format!("boom cannot open shard {i}\n\tat store.rs:31\n\tat main.rs:7"),
            ));
        }
        let mut other = text_event(base + 300_000_000, "");
        other.body = Body::Other(vec![0xde, 0xad, 0xbe, 0xef]);
        evs.push(other);
        evs.push(text_event(base + 400_000_000, "tiny"));
        evs
    }

    /// Several templates, each with several variables and a few hundred rows,
    /// so a seal produces enough columns and bytes to exercise real
    /// compression and worker scheduling.
    fn wide_events(base: u64) -> Vec<Event> {
        (0..2_000u64)
            .map(|i| {
                let body = match i % 6 {
                    0 => format!("stage moved partition {i} to node-{}", i % 37),
                    1 => format!("compaction {i} merged {} segments in {} ms", i % 13, i % 97),
                    2 => format!("client {i} disconnected after {} s", i % 59),
                    3 => format!(
                        "checkpoint {i} flushed {} pages, {} dirty, {} bytes",
                        i % 7,
                        i % 11,
                        i * 13
                    ),
                    4 => format!(
                        "lease {i} renewed by node-{} for {} s until {}",
                        i % 5,
                        i % 31,
                        i * 3
                    ),
                    _ => format!(
                        "index {i} rebuilt: {} keys, {} bytes, {} ms, {} merges",
                        i % 3,
                        i * 7,
                        i % 23,
                        i % 4
                    ),
                };
                text_event(base + i * 1_000_000, &body)
            })
            .collect()
    }

    /// How many threads sealed a block cannot change one byte of it: encodings
    /// are chosen before sealing starts, so threads only place already-decided
    /// bytes, each at a fixed column index.
    #[test]
    fn the_thread_count_cannot_move_a_byte() {
        let dicts = ZDicts::default();
        let global = GlobalDict::default();
        let sealed_on = |threads: usize| {
            let mut miner = Miner::default();
            let mut keys = KeyDict::new();
            let mut b = BlockBuilder::new(BlockConfig {
                seal_threads: threads,
                ..Default::default()
            });
            b.intern_resource(b"service.name=checkout", "checkout");
            b.intern_scope(b"scope");
            for ev in wide_events(1_700_000_000_000_000_000) {
                b.push(&ev, &mut miner, &mut keys).unwrap();
            }
            b.seal(&dicts, &global).unwrap()
        };

        let one = sealed_on(1);
        // Or the identity below would be a statement about four columns.
        assert!(
            one.columns.len() > 16,
            "only {} columns, too few to schedule",
            one.columns.len()
        );
        for threads in [2, 4, 8, 64] {
            assert_eq!(
                one.payload,
                sealed_on(threads).payload,
                "sealing on {threads} threads changed the block"
            );
        }
    }

    /// Re-storing a block this builder sealed must leave the miner unchanged:
    /// a line that didn't earn a template still doesn't, and a line with a
    /// template isn't folded into its cluster again.
    #[test]
    fn re_storing_a_block_leaves_the_miner_untouched() {
        let mut miner = Miner::default();
        let mut keys = KeyDict::new();
        let dicts = ZDicts::default();
        let global = GlobalDict::default();

        let mut first = BlockBuilder::new(BlockConfig::default());
        first.intern_resource(b"service.name=checkout", "checkout");
        first.intern_scope(b"scope");
        for ev in mixed_events(1_700_000_000_000_000_000) {
            first.push(&ev, &mut miner, &mut keys).unwrap();
        }
        let sealed = first.seal(&dicts, &global).unwrap();
        let stacks: BTreeMap<u64, String> = sealed.stacks.iter().cloned().collect();
        let a = decode_block(&sealed.payload, &miner, &stacks, &keys, &dicts, &global).unwrap();

        // The arm under test has to be reached, or the assertions below hold
        // for the wrong reason.
        assert!(
            a.origins.iter().any(|o| o.repackable().is_none()),
            "no body took the re-store path"
        );

        let templates_before: Vec<(u32, String)> = miner
            .templates()
            .iter()
            .map(|t| (t.id, t.text.clone()))
            .collect();
        let sightings_before = miner.sightings();
        let clusters_before = miner.cluster_count();

        let mut second = BlockBuilder::new(BlockConfig::default());
        second.intern_resource(b"service.name=checkout", "checkout");
        second.intern_scope(b"scope");
        for (ev, origin) in a.events.iter().zip(&a.origins) {
            match origin.repackable() {
                Some((id, vars)) => second
                    .push_templated(ev, id, vars.to_vec(), ev.body.byte_len(), &miner, &mut keys)
                    .unwrap(),
                None => second.push_stored(ev, origin, &mut keys).unwrap(),
            }
        }

        let templates_after: Vec<(u32, String)> = miner
            .templates()
            .iter()
            .map(|t| (t.id, t.text.clone()))
            .collect();
        assert_eq!(
            templates_after, templates_before,
            "re-storing a block minted or rewrote a template"
        );
        assert_eq!(
            miner.sightings(),
            sightings_before,
            "re-storing a block counted its lines a second time"
        );
        assert_eq!(
            miner.cluster_count(),
            clusters_before,
            "re-storing a block created a cluster"
        );

        let resealed = second.seal(&dicts, &global).unwrap();
        let restacks: BTreeMap<u64, String> = resealed.stacks.iter().cloned().collect();
        let b = decode_block(&resealed.payload, &miner, &restacks, &keys, &dicts, &global).unwrap();
        assert_eq!(b.events, a.events, "re-stored events differ");
        assert_eq!(b.origins, a.origins, "re-stored bodies changed kind");
    }
}
