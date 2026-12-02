//! Attribute key ids.
//!
//! Keys are interned once per block group signature, not once per event, so
//! id width barely affects the ratio. What matters is that ids stay stable
//! across restarts, since a sealed block stores ids, not names: semantic
//! convention keys get theirs from the static build-time table, and anything
//! else is minted into a dictionary whose entries the caller must persist.

use crate::hash::FxHashMap;
use crate::semconv::{key_id, key_name, DYNAMIC_KEY_BASE};

#[derive(Debug, Default)]
pub struct KeyDict {
    dynamic: FxHashMap<Box<str>, u32>,
    names: Vec<Box<str>>,
    /// Keys minted since the last drain, for the caller to persist.
    pending: Vec<(String, u32)>,
}

impl KeyDict {
    pub fn new() -> Self {
        Self::default()
    }

    /// Rebuild from persisted `(name, id)` pairs. Ids must be >= [`DYNAMIC_KEY_BASE`].
    pub fn restore(pairs: impl IntoIterator<Item = (String, u32)>) -> Self {
        let mut d = KeyDict::default();
        let mut pairs: Vec<(String, u32)> = pairs.into_iter().collect();
        pairs.sort_by_key(|(_, id)| *id);
        for (name, id) in pairs {
            let idx = id.saturating_sub(DYNAMIC_KEY_BASE) as usize;
            if d.names.len() <= idx {
                d.names.resize(idx + 1, Box::from(""));
            }
            let boxed: Box<str> = Box::from(name.as_str());
            d.names[idx] = boxed.clone();
            d.dynamic.insert(boxed, id);
        }
        d
    }

    /// Id for `key`, minting a dynamic one if it is not a semconv key.
    pub fn id(&mut self, key: &str) -> u32 {
        if let Some(id) = key_id(key) {
            return id;
        }
        if let Some(&id) = self.dynamic.get(key) {
            return id;
        }
        let id = DYNAMIC_KEY_BASE + self.names.len() as u32;
        let boxed: Box<str> = Box::from(key);
        self.names.push(boxed.clone());
        self.dynamic.insert(boxed, id);
        self.pending.push((key.to_string(), id));
        id
    }

    pub fn name(&self, id: u32) -> Option<&str> {
        if id < DYNAMIC_KEY_BASE {
            return key_name(id);
        }
        self.names
            .get((id - DYNAMIC_KEY_BASE) as usize)
            .map(|s| s.as_ref())
    }

    /// Take the keys minted since the last call, for persistence.
    pub fn take_pending(&mut self) -> Vec<(String, u32)> {
        std::mem::take(&mut self.pending)
    }

    /// Every dynamic key, as `(id, name)`. Static semconv ids are excluded:
    /// they are positions in a table both ends compile in, so shipping them
    /// would be shipping a constant.
    pub fn dynamic(&self) -> impl Iterator<Item = (u32, &str)> {
        self.names
            .iter()
            .enumerate()
            .map(|(i, n)| (DYNAMIC_KEY_BASE + i as u32, n.as_ref()))
    }

    pub fn dynamic_len(&self) -> usize {
        self.names.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semconv_keys_use_the_static_table() {
        let mut d = KeyDict::new();
        let id = d.id("service.name");
        assert!(id < DYNAMIC_KEY_BASE);
        assert_eq!(d.name(id), Some("service.name"));
        assert_eq!(d.dynamic_len(), 0, "static key must not be minted");
        assert!(d.take_pending().is_empty());
    }

    #[test]
    fn unknown_keys_are_minted_once_and_reported() {
        let mut d = KeyDict::new();
        let a = d.id("my.custom");
        let b = d.id("my.custom");
        assert_eq!(a, b);
        assert!(a >= DYNAMIC_KEY_BASE);
        assert_eq!(d.name(a), Some("my.custom"));
        let pending = d.take_pending();
        assert_eq!(pending, vec![("my.custom".to_string(), a)]);
        assert!(d.take_pending().is_empty(), "pending must drain");
    }

    #[test]
    fn restore_preserves_ids() {
        let mut d = KeyDict::new();
        let a = d.id("alpha.one");
        let b = d.id("beta.two");
        let saved = vec![("alpha.one".into(), a), ("beta.two".into(), b)];

        let mut r = KeyDict::restore(saved);
        assert_eq!(r.name(a), Some("alpha.one"));
        assert_eq!(r.name(b), Some("beta.two"));
        assert_eq!(r.id("alpha.one"), a, "restored dict renumbered a key");
        assert_eq!(
            r.id("gamma.three"),
            b + 1,
            "next id must continue the sequence"
        );
    }
}
