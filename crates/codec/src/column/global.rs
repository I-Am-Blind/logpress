//! The database-wide string dictionary, and the trait a decoder resolves
//! its ids through.
//!
//! Six sources implement that trait because a reader may hold the entries
//! densely by position or sparsely by id, and the two cannot share a
//! representation.

use super::*;

/// Append-only dictionary shared by every block in a database.
///
/// A per-block dictionary re-stores the same identifier in every block that
/// mentions it. Entries here are written once and referenced by id from any
/// block.
///
/// Two properties are load-bearing:
///
/// * **Append-only.** An id, once handed out, is never reused or evicted, or
///   blocks already written would decode to the wrong string. When the cap is
///   reached, new strings simply stay block-local instead of displacing
///   anything.
/// * **Stored outside the day files.** Retention deletes a whole day file, so a
///   dictionary living in one would take entries that surviving blocks still
///   reference with it.
#[derive(Debug)]
pub struct GlobalDict {
    entries: Vec<Box<str>>,
    index: FxHashMap<Box<str>, u32>,
    bytes: usize,
    cap_entries: usize,
    cap_bytes: usize,
}

impl Default for GlobalDict {
    fn default() -> Self {
        // Bounded so an unbounded id space cannot grow the dictionary forever.
        Self::new(1 << 20, 64 << 20)
    }
}

impl GlobalDict {
    pub fn new(cap_entries: usize, cap_bytes: usize) -> Self {
        GlobalDict {
            entries: Vec::new(),
            index: FxHashMap::default(),
            bytes: 0,
            cap_entries,
            cap_bytes,
        }
    }

    /// Rebuild from persisted entries. Order defines the ids, so it must match
    /// the order they were assigned.
    pub fn restore(entries: Vec<String>) -> Self {
        let mut d = Self::default();
        for e in entries {
            let boxed: Box<str> = Box::from(e.as_str());
            d.bytes += boxed.len();
            d.index.insert(boxed.clone(), d.entries.len() as u32);
            d.entries.push(boxed);
        }
        d
    }

    pub fn get(&self, s: &str) -> Option<u32> {
        self.index.get(s).copied()
    }

    /// Add `s`, or return its existing id. `None` once the cap is reached.
    pub fn insert(&mut self, s: &str) -> Option<u32> {
        if let Some(&id) = self.index.get(s) {
            return Some(id);
        }
        if self.entries.len() >= self.cap_entries || self.bytes + s.len() > self.cap_bytes {
            return None;
        }
        let id = self.entries.len() as u32;
        let boxed: Box<str> = Box::from(s);
        self.bytes += boxed.len();
        self.index.insert(boxed.clone(), id);
        self.entries.push(boxed);
        Some(id)
    }

    pub fn entries(&self) -> &[Box<str>] {
        &self.entries
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn byte_len(&self) -> usize {
        self.bytes
    }

    /// Borrowed view for the decoder.
    pub fn as_strs(&self) -> Vec<&str> {
        self.entries.iter().map(|e| e.as_ref()).collect()
    }
}

/// Resolves global dictionary ids to their text, for the decoder.
///
/// A block dictionary entry names a global entry by id (SPEC.md §6.4), so a
/// decode needs a way to turn that id back into a string. A store that owns
/// the dictionary resolves positionally, the id is the index, which is what
/// [`GlobalDict`] does: its impl is one bounds-checked vector index.
///
/// A reader resolving a *sparse subset* of someone else's dictionary cannot.
/// When a sender ships only the entries a block actually cites, the receiver
/// holds ids like `{5, 900, 40000}`; representing those densely costs a
/// 40,001-entry vector, and the id space runs to `2^20`. Such a reader supplies
/// a map instead.
///
/// This is the same shape as [`crate::block::TemplateSource`] and
/// [`crate::block::StackSource`]: one lookup method, an impl for the dense
/// owner, impls for the sparse maps.
///
/// Decode-side only. The encoder still takes `&GlobalDict` concretely
/// ([`DictBuilder::encode`]) because it needs the reverse lookup, string to
/// id, on the ingest hot path.
pub trait GlobalSource {
    /// Text for global dictionary id `id`, or `None` when this source does not
    /// hold it. A decoder MUST treat `None` as corrupt input, never substitute
    /// anything.
    fn text(&self, id: u32) -> Option<&str>;
}

impl GlobalSource for GlobalDict {
    #[inline]
    fn text(&self, id: u32) -> Option<&str> {
        self.entries.get(id as usize).map(|e| e.as_ref())
    }
}

/// The dense borrowed view, i.e. [`GlobalDict::as_strs`]: position is the id.
impl GlobalSource for Vec<&str> {
    #[inline]
    fn text(&self, id: u32) -> Option<&str> {
        self.get(id as usize).copied()
    }
}

/// The dense owned view, i.e. the rows a store loaded in id order.
impl GlobalSource for Vec<String> {
    #[inline]
    fn text(&self, id: u32) -> Option<&str> {
        self.get(id as usize).map(|s| s.as_str())
    }
}

/// The sparse case: only the ids a block cites, at whatever ids they carry.
impl GlobalSource for FxHashMap<u32, String> {
    fn text(&self, id: u32) -> Option<&str> {
        self.get(&id).map(|s| s.as_str())
    }
}

impl GlobalSource for BTreeMap<u32, String> {
    fn text(&self, id: u32) -> Option<&str> {
        self.get(&id).map(|s| s.as_str())
    }
}

/// A source holding nothing, for a block expected to cite no global entries.
/// A reference in such a block is then an error, not a wrong string.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoGlobal;

impl GlobalSource for NoGlobal {
    #[inline]
    fn text(&self, _id: u32) -> Option<&str> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn global_dictionary_respects_its_cap() {
        let mut g = GlobalDict::new(2, 1 << 20);
        assert_eq!(g.insert("aaaa"), Some(0));
        assert_eq!(g.insert("bbbb"), Some(1));
        assert_eq!(g.insert("cccc"), None, "must refuse rather than evict");
        // An id already handed out keeps working.
        assert_eq!(g.get("aaaa"), Some(0));
        assert_eq!(g.len(), 2);

        let mut g = GlobalDict::new(100, 8);
        assert_eq!(g.insert("aaaa"), Some(0));
        assert_eq!(g.insert("bbbb"), Some(1));
        assert_eq!(g.insert("cccc"), None, "byte cap must bind too");
    }

    #[test]
    fn global_dictionary_survives_restore() {
        let mut g = GlobalDict::default();
        g.insert("first-entry-here");
        g.insert("second-entry-here");
        let saved: Vec<String> = g.entries().iter().map(|e| e.to_string()).collect();
        let r = GlobalDict::restore(saved);
        assert_eq!(r.get("first-entry-here"), Some(0), "ids must not renumber");
        assert_eq!(r.get("second-entry-here"), Some(1));
    }
}
