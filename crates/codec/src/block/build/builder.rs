//! Constructing a builder, asking what it holds, and interning the
//! submessages events share.

use super::*;

impl BlockBuilder {
    pub fn new(cfg: BlockConfig) -> Self {
        BlockBuilder {
            cfg,
            events: Vec::new(),
            resources: Vec::new(),
            res_services: Vec::new(),
            res_index: FxHashMap::default(),
            scopes: Vec::new(),
            scope_index: FxHashMap::default(),
            stacks: BTreeMap::new(),
            contexts: Vec::new(),
            context_index: FxHashMap::default(),
            raw_bytes: 0,
            prev: None,
            prev_tpl: None,
            awaiting: FxHashMap::default(),
            last_shape: None,
            bigrams: BigramMap::new(),
            tokens: TokenSet::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.events.len()
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    pub fn is_full(&self) -> bool {
        self.events.len() >= self.cfg.max_events
    }

    /// What the events pushed so far would cost unpacked, defined by
    /// [`Event::raw_byte_len`] and summed by every push alike.
    ///
    /// This is the numerator of the compression ratio, so it must not depend
    /// on which push an event came through: mined, pre-templated, or
    /// re-pushed from a decoded block by a compaction.
    pub fn raw_bytes(&self) -> u64 {
        self.raw_bytes
    }

    /// Variables of the most recently pushed event.
    ///
    /// Exposed so a caller on the mined path can see which strings a body
    /// yielded, to decide what deserves a global dictionary entry, without
    /// re-running the miner.
    pub fn last_vars(&self) -> &[String] {
        match self.events.last() {
            Some(p) => &p.vars,
            None => &[],
        }
    }

    /// Intern a `Resource` submessage, returning its block-local index.
    pub fn intern_resource(&mut self, bytes: &[u8], service: &str) -> u32 {
        let h = fnv1a64(bytes);
        if let Some(&i) = self.res_index.get(&h) {
            if self.resources[i as usize] == bytes {
                return i;
            }
        }
        let i = self.resources.len() as u32;
        self.resources.push(bytes.to_vec());
        self.res_services.push(service.to_string());
        self.res_index.insert(h, i);
        i
    }

    /// Intern a context: attributes shared by a group of events, stored once
    /// for the whole block and referenced by index.
    pub fn intern_context(&mut self, attrs: &[(u32, AttrValue)]) -> u32 {
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        for (k, v) in attrs {
            h ^= u64::from(*k);
            h = h.wrapping_mul(0x100_0000_01b3);
            let mut buf = Vec::new();
            write_tagged_attr(&mut buf, v);
            h ^= fnv1a64(&buf);
            h = h.wrapping_mul(0x100_0000_01b3);
        }
        if let Some(&i) = self.context_index.get(&h) {
            if self.contexts[i as usize] == attrs {
                return i;
            }
        }
        let i = self.contexts.len() as u32;
        self.contexts.push(attrs.to_vec());
        self.context_index.insert(h, i);
        i
    }

    /// Intern an `InstrumentationScope` submessage.
    pub fn intern_scope(&mut self, bytes: &[u8]) -> u32 {
        let h = fnv1a64(bytes);
        if let Some(&i) = self.scope_index.get(&h) {
            if self.scopes[i as usize] == bytes {
                return i;
            }
        }
        let i = self.scopes.len() as u32;
        self.scopes.push(bytes.to_vec());
        self.scope_index.insert(h, i);
        i
    }
}
