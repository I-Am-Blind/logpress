//! When a template was first and last seen, read from
//! `template_registry`, which retention never prunes.

use super::*;

/// Which template to look up.
#[derive(Debug, Clone)]
pub(super) struct FirstSeenOpts<'a> {
    /// Exactly this template id.
    pub(super) id: Option<u32>,
    /// Any template whose text contains this, with `<*>` standing for a
    /// masked value as `--group-by template` prints it.
    pub(super) contains: Option<&'a str>,
    pub(super) limit: usize,
}

/// One template's whole life, from the table retention does not prune.
#[derive(Debug, Clone, Serialize)]
pub(super) struct FirstSeenRow {
    pub(super) template_id: u32,
    pub(super) template: String,
    pub(super) first_seen: String,
    pub(super) first_seen_ns: u64,
    pub(super) first_block_day: u32,
    pub(super) first_block_id: i64,
    /// Whether the day file holding that first block is still on disk.
    /// False once retention has deleted it; the answer above stays exact,
    /// since that is what the registry is for.
    pub(super) first_block_present: bool,
    pub(super) last_seen: String,
    pub(super) last_seen_ns: u64,
    /// Rows this template has ever covered, repeats included, across every
    /// block ever written, including ones retention has since deleted.
    pub(super) lifetime_count: u64,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct FirstSeenReport {
    /// What was asked for, echoed so a result set can be read on its own.
    pub(super) query: String,
    /// Templates whose text matched, before `--limit`.
    pub(super) matched: usize,
    pub(super) rows: Vec<FirstSeenRow>,
    /// Templates that matched the text but have no registry row. Only possible
    /// for a template no block ever carried.
    pub(super) without_registry: Vec<u32>,
    pub(super) stats: MetaStats,
}

impl Summaries {
    /// When a template first appeared, with no block read at all.
    pub(super) fn first_seen(&self, opts: &FirstSeenOpts<'_>) -> Result<FirstSeenReport> {
        let started = Instant::now();
        let mut stats = MetaStats::default();
        let present: BTreeSet<u32> = self.days.iter().copied().collect();

        // By id, one primary-key lookup. By text, every template: the stored
        // text carries the codec's mask marker and has to be rendered before it
        // can be matched against what a person typed, which SQL cannot do.
        let stored: Vec<(u32, String)> = match opts.id {
            Some(id) => self
                .store
                .template_text(id)?
                .map(|text| (id, text))
                .into_iter()
                .collect(),
            None => self.store.template_texts()?,
        };
        let mut candidates: Vec<(u32, String)> = Vec::new();
        for (id, stored_text) in stored {
            let text = clean_template(&stored_text);
            if opts.contains.is_none_or(|needle| text.contains(needle)) {
                candidates.push((id, text));
            }
        }

        let matched = candidates.len();
        let mut out = Vec::new();
        let mut without_registry = Vec::new();
        for (id, template) in candidates.into_iter().take(opts.limit) {
            match self.store.template_registry(id)? {
                Some(row) => {
                    let (first_seen_ns, day, block, last_seen_ns, lifetime_count) = (
                        row.first_seen_ns,
                        row.first_block_day,
                        row.first_block_id,
                        row.last_seen_ns,
                        row.lifetime_count,
                    );
                    out.push(FirstSeenRow {
                        template_id: id,
                        template,
                        first_seen: format_time(first_seen_ns),
                        first_seen_ns,
                        first_block_day: day,
                        first_block_id: block,
                        first_block_present: present.contains(&day),
                        last_seen: format_time(last_seen_ns),
                        last_seen_ns,
                        lifetime_count,
                    })
                }
                None => without_registry.push(id),
            }
        }

        stats.elapsed_ms = round3(logpress_util::time::ms_since(started));
        Ok(FirstSeenReport {
            query: match (opts.id, opts.contains) {
                (Some(id), _) => format!("template id {id}"),
                (None, Some(needle)) => format!("templates containing {needle:?}"),
                (None, None) => "every template".to_string(),
            },
            matched,
            rows: out,
            without_registry,
            stats,
        })
    }
}
