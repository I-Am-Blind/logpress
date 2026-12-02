//! Training the zstd dictionaries, and interning the submessages events
//! share.

use super::*;

impl Writer {
    /// Collect column samples and train a per-role zstd dictionary once there is
    /// enough material, then use it for every block sealed afterwards.
    ///
    /// Dictionaries help zstd most when each input is too small to build its
    /// own context. Whether that is true here is an empirical question at
    /// this block size, so this is measured, not assumed.
    pub(super) fn train_zdicts(
        &mut self,
        sealed: &logpress_codec::block::SealedBlock,
    ) -> Result<()> {
        // Train once a role has this much sample material. Tunable so a
        // benchmark can sweep it.
        let train_after: usize = std::env::var("LOGPRESS_ZDICT_TRAIN_AFTER")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(8 << 20);
        /// Cap on a single sample, so one huge column cannot dominate.
        const MAX_SAMPLE: usize = 128 << 10;
        /// Resulting dictionary size.
        const DICT_SIZE: usize = 112 << 10;

        for (role, bytes) in &sealed.uncompressed {
            let kind = (*role, bytes.first().copied().unwrap_or(u8::MAX));
            // Below the size floor in compress_column a dictionary cannot pay.
            if self.ztrained.contains(&kind) || bytes.len() < 4096 {
                continue;
            }
            let take = bytes.len().min(MAX_SAMPLE);
            self.zsamples
                .entry(kind)
                .or_default()
                .push(bytes[..take].to_vec());
            *self.zsample_bytes.entry(kind).or_default() += take;
        }

        let mut ready: Vec<(u8, u8)> = self
            .zsample_bytes
            .iter()
            .filter(|(k, n)| **n >= train_after && !self.ztrained.contains(k))
            .map(|(k, _)| *k)
            .collect();
        // Sorted, because the loop below hands out `next_zdict_id` in this
        // order and that id reaches the bytes: it is written per column as
        // `zid` and into the `zdicts` table, so two runs over the same input
        // that trained the same kinds would disagree about which dictionary is
        // which. `zsample_bytes` is a `HashMap`, and Rust randomises its
        // iteration per process, so without this the ids permute whenever two
        // kinds cross the threshold in the same call.
        //
        // The contents are not at risk: `SealedBlock::uncompressed` is a
        // `Vec`, so sample order within a kind is already fixed. Only the
        // numbering would move, which is enough to break byte-reproducibility
        // while leaving every decode correct.
        ready.sort_unstable();

        for kind in ready {
            let (role, vtype) = kind;
            let samples = self.zsamples.remove(&kind).unwrap_or_default();
            self.zsample_bytes.remove(&kind);
            self.ztrained.insert(kind);
            if samples.len() < 8 {
                continue;
            }
            match zstd::dict::from_samples(&samples, DICT_SIZE) {
                Ok(dict) => {
                    let id = self.next_zdict_id;
                    self.next_zdict_id += 1;
                    // On disk before any block references it.
                    self.store.save_zdict(id, role, vtype, &dict)?;
                    self.dicts.insert(id, dict);
                    self.dicts.assign(role, vtype, id);
                    tracing::info!(
                        "trained zstd dictionary {id} for {}:{} from {} samples",
                        logpress_codec::block::role_name(role),
                        logpress_codec::column::vtype_name(vtype),
                        samples.len()
                    );
                }
                Err(e) => tracing::warn!("zstd dictionary training failed for role {role}: {e}"),
            }
        }
        Ok(())
    }

    /// This block's index for the SDK scope, interning it again if the last
    /// seal cleared it.
    pub(super) fn scope_index(&mut self) -> u32 {
        match self.scope_idx {
            Some(s) => s,
            None => {
                let s = self.builder.intern_scope(b"logpress/node");
                self.scope_idx = Some(s);
                s
            }
        }
    }

    pub(super) fn resource_for(&mut self, service: &str) -> u32 {
        if let Some(&i) = self.res_cache.get(service) {
            return i;
        }
        // Escaped with the same function the OTLP doors use. The blob is what
        // `intern_resource` dedups on and the name beside it becomes
        // `blocks.services`, so the two have to be escaped together or one
        // service is spelled two ways; `blob_of`'s own comment describes the
        // defect. An unescaped service name holding `\u{1}` would write the
        // blob's separator into the blob, and it is also half the miner's scope
        // key.
        //
        // `escape` and not `blob_of`: that function also substitutes `unknown`
        // for an empty service, which is right for OTLP (where `service.name`
        // is required and its absence is a producer bug) and would change what
        // an SDK client with no service name is called. `escape` is the
        // identity for a name without that character, so nothing an ordinary
        // producer sends changes shape.
        let name = logpress_otlp::escape(service);
        let blob = format!("service.name={name}");
        let i = self.builder.intern_resource(blob.as_bytes(), &name);
        self.res_cache.insert(service.to_string(), i);
        i
    }
}
