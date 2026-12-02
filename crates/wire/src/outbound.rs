//! One block on its way out: what has to travel with it, and the frame built
//! from a sealed block.
//!
//! Above [`crate::forward`], which is the encoding, and below anything that
//! decides when to send: this is the value a sender holds between "a block was
//! sealed" and "the frame went on the wire".

use crate::forward;
use logpress_codec::block::SealedBlock;
use std::sync::Arc;

/// A block handed to the forwarder, with the sync entries it depends on.
///
/// They travel together because the receiver cannot admit the block without
/// them, and splitting them would create an ordering dependency with nothing to
/// gain: the block is useless until they arrive.
///
/// `Debug` because `missing_debug_implementations` is a workspace warning and
/// this type is public in a library. All three of its wire types derive it.
#[derive(Debug)]
pub struct Outbound {
    pub block_seq: u64,
    pub frame: forward::BlockFrame,
    pub templates: Vec<forward::TemplateSyncEntry>,
    pub keys: Vec<forward::IdText>,
    pub gdict: Vec<forward::IdText>,
}

impl Outbound {
    /// Bytes this will occupy while queued, for the queue bound.
    ///
    /// Sync entries are counted because on a corpus with many templates they
    /// are not a rounding error, and a bound that ignores them is not a bound.
    pub fn weight(&self) -> usize {
        let text = |n: usize| n * 8;
        self.frame.block_bytes.len()
            + 4096
            + text(self.templates.len())
            + self
                .templates
                .iter()
                .map(|t| t.text.len() + t.service.len())
                .sum::<usize>()
            + text(self.keys.len())
            + self.keys.iter().map(|k| k.text.len()).sum::<usize>()
            + text(self.gdict.len())
            + self.gdict.iter().map(|g| g.text.len()).sum::<usize>()
    }
}

/// Build the frame for a sealed block.
///
/// `origin_host` and `origin_attrs` are claims by the sender: a receiver may
/// record them but must not treat them as authenticated.
pub fn block_frame(
    block_seq: u64,
    sealed: &SealedBlock,
    payload: Arc<Vec<u8>>,
    origin_host: &str,
    origin_attrs: &[(String, String)],
) -> forward::BlockFrame {
    forward::BlockFrame {
        block_seq,
        n_events: sealed.n_events,
        ts_min: sealed.ts_min,
        ts_max: sealed.ts_max,
        raw_bytes: sealed.raw_bytes,
        services: sealed.services.clone(),
        stacks: sealed.stacks.clone(),
        // Omitted: a reseal receiver discards and rebuilds these, and remap
        // is not implemented. Sending them would waste bandwidth on data the
        // peer throws away.
        template_bloom: None,
        traceid_bloom: None,
        origin_host: origin_host.to_string(),
        origin_attrs: origin_attrs.to_vec(),
        content_hash: logpress_codec::hash::fnv1a64(&payload),
        block_bytes: payload.as_ref().clone(),
    }
}
