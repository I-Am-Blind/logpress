//! The per-block string dictionary: interning values, encoding it against
//! the database-wide one, and reading it back.

use super::*;

/// Block-shared string dictionary. Ids are assigned in first-seen order, so a
/// column can be encoded in one pass without a second ranking phase.
#[derive(Debug, Default)]
pub struct DictBuilder {
    map: FxHashMap<Box<str>, u32>,
    entries: Vec<Box<str>>,
}

impl DictBuilder {
    pub fn intern(&mut self, s: &str) -> u32 {
        if let Some(&id) = self.map.get(s) {
            return id;
        }
        let id = self.entries.len() as u32;
        let boxed: Box<str> = Box::from(s);
        self.entries.push(boxed.clone());
        self.map.insert(boxed, id);
        id
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// True if `s` is already stored, i.e. a reference to it is free.
    pub fn contains(&self, s: &str) -> bool {
        self.map.contains_key(s)
    }

    /// Existing id for `s`, without interning it.
    pub fn get_id(&self, s: &str) -> Option<u32> {
        self.map.get(s).copied()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The dictionary body is itself a typed column, so a dictionary full of
    /// trace ids is stored hex-decoded instead of as plain ASCII text. It
    /// can't reference itself, so it's encoded against a throwaway
    /// dictionary asserted to stay empty.
    ///
    /// An entry already in the global dictionary is stored as a reference
    /// instead of inline: the string then lives in one place for the life
    /// of the database.
    pub fn encode(&self, global: &GlobalDict, opts: &EncodeOpts) -> Vec<u8> {
        self.encode_reporting_refs(global, opts).0
    }

    /// Encode, and report which global-dictionary ids the result cites.
    ///
    /// The ids are otherwise unrecoverable without decompressing the column
    /// and walking it: they're interleaved varints with no manifest. A
    /// caller shipping this block elsewhere needs them, since an id means
    /// nothing outside the dictionary that issued it.
    pub fn encode_reporting_refs(
        &self,
        global: &GlobalDict,
        opts: &EncodeOpts,
    ) -> (Vec<u8>, Vec<u32>) {
        let mut out = Vec::new();
        write_uvarint(&mut out, self.entries.len() as u64);
        let mut inline: Vec<&str> = Vec::new();
        let mut refs = Vec::new();
        for e in &self.entries {
            match global.get(e) {
                // 0 means "inline"; a global id is stored biased by one.
                Some(id) => {
                    write_uvarint(&mut out, id as u64 + 1);
                    refs.push(id);
                }
                None => {
                    write_uvarint(&mut out, 0);
                    inline.push(e.as_ref());
                }
            }
        }
        out.extend_from_slice(&encode_str_column_no_dict(&inline, opts));
        (out, refs)
    }

    /// True when interning `s` and referencing it `count` times beats
    /// storing it inline that many times. `inline` estimates half the text
    /// length, matching what the typed encoders achieve on hex and UUID
    /// identifiers.
    fn worth_interning(s: &str, count: u32) -> bool {
        const REF_BYTES: usize = 3;
        if s.len() < 8 || count < 2 {
            return false;
        }
        let entry = 1 + uvarint_len(s.len() as u64) + s.len();
        let inline = (s.len() / 2).saturating_sub(REF_BYTES);
        entry < count as usize * inline
    }
}

/// Decode the block string dictionary, resolving global references through
/// `global` (SPEC.md §6.4). Any [`GlobalSource`] will do: `&GlobalDict` for a store
/// reading its own blocks, a `&BTreeMap<u32, String>` for a reader holding only
/// the sparse subset a sender shipped.
pub fn decode_dict(buf: &[u8], global: &dyn GlobalSource) -> Result<Vec<String>> {
    let mut r = Reader::new(buf);
    let n = r.usize_varint()?;
    let mut refs = Vec::with_capacity(n.min(1 << 20));
    let mut n_inline = 0usize;
    for _ in 0..n {
        let v = r.usize_varint()?;
        if v == 0 {
            n_inline += 1;
        }
        refs.push(v);
    }
    let body = r.take(r.remaining())?;
    let inline = decode_str_column(body, n_inline, &[])?;
    let mut out = Vec::with_capacity(n);
    let mut next_inline = 0usize;
    for v in refs {
        if v == 0 {
            out.push(
                inline
                    .get(next_inline)
                    .ok_or_else(|| CodecError::Corrupt("inline dict entry missing".into()))?
                    .clone(),
            );
            next_inline += 1;
        } else {
            // Narrowed, not cast: truncating an id past `u32::MAX` would
            // silently resolve to some other entry's text.
            let id = u32::try_from(v - 1).map_err(|_| {
                CodecError::Corrupt(format!("global dict id {} out of range", v - 1))
            })?;
            out.push(
                global
                    .text(id)
                    .ok_or_else(|| CodecError::Corrupt(format!("global dict id {id} not present")))?
                    .to_string(),
            );
        }
    }
    Ok(out)
}

/// Pre-intern values that recur across the whole block.
///
/// Columns are grouped by template, so a trace id shared by a request's access
/// line and its app lines lands in several different columns and each one
/// would pay for its own dictionary entry. Costing them together first lets
/// every column reference the one copy.
pub fn preintern_repeats<'a, I: Iterator<Item = &'a str>>(values: I, dict: &mut DictBuilder) {
    let mut freq: FxHashMap<&str, u32> = FxHashMap::default();
    for v in values {
        *freq.entry(v).or_default() += 1;
    }
    // Sorted so the dictionary is deterministic regardless of hash order.
    let mut worth: Vec<&str> = freq
        .iter()
        .filter(|(v, c)| DictBuilder::worth_interning(v, **c))
        .map(|(v, _)| *v)
        .collect();
    worth.sort_unstable();
    for v in worth {
        dict.intern(v);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn global_dictionary_entries_are_stored_by_reference() {
        // The same identifiers appearing in many blocks should be written once
        // globally and referenced thereafter.
        let ids: Vec<String> = (0..500)
            .map(|i| format!("550e8400-e29b-41d4-a716-{i:012}"))
            .collect();
        let mut global = GlobalDict::default();
        for i in &ids {
            global.insert(i);
        }

        let mut dict = DictBuilder::default();
        for i in &ids {
            dict.intern(i);
        }
        let with_global = dict.encode(&global, &EncodeOpts::default());
        let without_global = dict.encode(&GlobalDict::default(), &EncodeOpts::default());
        // References still cost bytes, so the saving is the removed string
        // text, not the reference stream itself.
        assert!(
            with_global.len() * 2 < without_global.len(),
            "referencing the global dictionary should be materially smaller: {} vs {}",
            with_global.len(),
            without_global.len()
        );

        // Must decode back to the same strings.
        let gstrs = global.as_strs();
        let back = decode_dict(&with_global, &gstrs).unwrap();
        assert_eq!(back, ids);
    }

    #[test]
    fn global_dictionary_mixes_referenced_and_inline_entries() {
        let mut global = GlobalDict::default();
        global.insert("shared-identifier-aaaa");
        global.insert("shared-identifier-bbbb");

        let mut dict = DictBuilder::default();
        dict.intern("shared-identifier-aaaa");
        dict.intern("only-in-this-block");
        dict.intern("shared-identifier-bbbb");
        let enc = dict.encode(&global, &EncodeOpts::default());
        let gstrs = global.as_strs();
        assert_eq!(
            decode_dict(&enc, &gstrs).unwrap(),
            vec![
                "shared-identifier-aaaa",
                "only-in-this-block",
                "shared-identifier-bbbb"
            ]
        );
    }

    /// `GlobalDict::restore` is positional, so a reader holding only a
    /// subset of someone else's dictionary can't use it directly: ids
    /// {5, 900, 40000} would need a 40,001-entry vector in a 2^20 id space.
    /// Every [`GlobalSource`] impl must resolve them the same way.
    #[test]
    fn a_sparse_source_resolves_the_same_entries_as_the_dense_one() {
        let mut global = GlobalDict::default();
        for i in 0..1000u32 {
            global.insert(&format!("filler-{i}"));
        }
        let a = global.insert("shared-identifier-aaaa").unwrap();
        let b = global.insert("shared-identifier-bbbb").unwrap();
        assert_eq!((a, b), (1000, 1001));

        let mut dict = DictBuilder::default();
        dict.intern("shared-identifier-aaaa");
        dict.intern("only-in-this-block");
        dict.intern("shared-identifier-bbbb");
        let enc = dict.encode(&global, &EncodeOpts::default());
        let want = vec![
            "shared-identifier-aaaa",
            "only-in-this-block",
            "shared-identifier-bbbb",
        ];

        // Dense: the owner, and the borrowed view of it.
        assert_eq!(decode_dict(&enc, &global).unwrap(), want);
        assert_eq!(decode_dict(&enc, &global.as_strs()).unwrap(), want);
        // Sparse: only the two entries the block actually cites.
        let sparse: BTreeMap<u32, String> = [
            (a, "shared-identifier-aaaa".to_string()),
            (b, "shared-identifier-bbbb".to_string()),
        ]
        .into_iter()
        .collect();
        assert_eq!(decode_dict(&enc, &sparse).unwrap(), want);
        let sparse_fx: FxHashMap<u32, String> =
            sparse.iter().map(|(k, v)| (*k, v.clone())).collect();
        assert_eq!(decode_dict(&enc, &sparse_fx).unwrap(), want);

        // A source that cannot resolve a reference must fail, not guess.
        assert!(decode_dict(&enc, &NoGlobal).is_err());
        let missing_one: BTreeMap<u32, String> = [(a, "shared-identifier-aaaa".to_string())]
            .into_iter()
            .collect();
        assert!(decode_dict(&enc, &missing_one).is_err());
    }

    /// A reference beyond `u32` must be rejected: truncating it into range
    /// would silently resolve to some other entry's text instead of
    /// failing.
    #[test]
    fn an_out_of_range_global_reference_is_an_error() {
        let mut buf = Vec::new();
        write_uvarint(&mut buf, 1); // one entry
        write_uvarint(&mut buf, (u32::MAX as u64) + 2); // global id u32::MAX + 1
        buf.extend_from_slice(&encode_str_column_no_dict(&[], &EncodeOpts::default()));
        let g = GlobalDict::default();
        assert!(decode_dict(&buf, &g).is_err());
    }
}
