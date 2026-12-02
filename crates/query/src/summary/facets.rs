//! Distinct services or hosts in a window with their counts, read from
//! the per-block resource summaries, not by scanning.

use super::*;

/// Which axis to break a window down by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Facet {
    Service,
    Host,
}

impl Facet {
    pub(super) fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "service" => Facet::Service,
            "host" => Facet::Host,
            other => anyhow::bail!("cannot facet by {other:?}; try service or host"),
        })
    }

    fn label(self) -> &'static str {
        match self {
            Facet::Service => "service",
            Facet::Host => "host",
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct FacetOpts<'a> {
    pub(super) window: Window,
    pub(super) field: Facet,
    /// Only rows whose resource names this service.
    pub(super) service: Option<&'a str>,
    /// Only rows whose resource names this host.
    pub(super) host: Option<&'a str>,
    pub(super) limit: usize,
}

/// One facet value's running total.
#[derive(Default)]
pub(super) struct FacetAcc {
    pub(super) rows: u64,
    pub(super) blocks: u64,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct FacetRow {
    pub(super) name: String,
    pub(super) rows: u64,
    /// Blocks holding at least one of those rows.
    pub(super) blocks: u64,
    pub(super) share: f64,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct FacetReport {
    pub(super) field: String,
    pub(super) coverage: Coverage,
    pub(super) service: Option<String>,
    pub(super) host: Option<String>,
    pub(super) distinct: usize,
    pub(super) rows: Vec<FacetRow>,
    /// Values `--limit` left out.
    pub(super) truncated: usize,
    pub(super) stats: MetaStats,
}

impl Summaries {
    /// Distinct services (or hosts) in a window, with their row counts.
    ///
    /// Every count comes from `block_resources`, which records rows per
    /// `(service, host)` for each block. Both filters are exact within a block,
    /// because the pair is the key; only the window edges are block-granular.
    pub(super) fn facets(&self, opts: &FacetOpts<'_>) -> Result<FacetReport> {
        let started = Instant::now();
        let mut stats = MetaStats::default();
        // Only the tables this facet needs. A store can hold far more hosts than
        // services, and a facet over services should not pay to read them.
        let services = if opts.field == Facet::Service || opts.service.is_some() {
            self.store.service_names()?
        } else {
            BTreeMap::new()
        };
        let hosts = if opts.field == Facet::Host || opts.host.is_some() {
            self.store.host_names()?
        } else {
            BTreeMap::new()
        };
        let want_service = opts.service.map(|s| id_of(&services, s));
        let want_host = opts.host.map(|h| id_of(&hosts, h));

        let mut acc = WindowAcc::default();
        let mut totals: BTreeMap<i64, FacetAcc> = BTreeMap::new();
        for stamp in self.days_up_to(opts.window.until) {
            let day = self.store.day_summaries(stamp)?;
            stats.day_files_opened += 1;
            for head in day.blocks(opts.window.since, opts.window.until, None)? {
                stats.blocks_counted += 1;
                stats.bytes_not_read += head.stored_bytes;
                acc.add_block(&head);
                // A block has one row per (service, host) pair, so the same
                // service can appear several times in it and must still count
                // as one block.
                let mut counted_here: BTreeSet<i64> = BTreeSet::new();
                for res in day.block_resources(head.id)? {
                    let (service, host, n) = (res.service_id, res.host_id, res.rows);
                    if want_service.is_some_and(|w| w != Some(service)) {
                        continue;
                    }
                    if want_host.is_some_and(|w| w != Some(host)) {
                        continue;
                    }
                    let key = match opts.field {
                        Facet::Service => service,
                        Facet::Host => host,
                    };
                    let total = totals.entry(key).or_default();
                    total.rows += n;
                    if counted_here.insert(key) {
                        total.blocks += 1;
                    }
                    acc.add_rows(n);
                }
            }
        }

        let total = acc.rows as f64;
        let names = match opts.field {
            Facet::Service => &services,
            Facet::Host => &hosts,
        };
        let mut out: Vec<FacetRow> = totals
            .into_iter()
            .map(|(id, counts)| FacetRow {
                name: name_of(names, id, opts.field),
                rows: counts.rows,
                blocks: counts.blocks,
                share: if total > 0.0 {
                    round6(counts.rows as f64 / total)
                } else {
                    0.0
                },
            })
            .collect();
        // Biggest first: an autocomplete shows the values that matter before
        // the ones nobody will scroll to.
        out.sort_by(|a, b| b.rows.cmp(&a.rows).then(a.name.cmp(&b.name)));
        let distinct = out.len();
        let truncated = distinct.saturating_sub(opts.limit);
        out.truncate(opts.limit);

        stats.elapsed_ms = round3(logpress_util::time::ms_since(started));
        Ok(FacetReport {
            field: opts.field.label().to_string(),
            coverage: acc.coverage(opts.window),
            service: opts.service.map(str::to_string),
            host: opts.host.map(str::to_string),
            distinct,
            rows: out,
            truncated,
            stats,
        })
    }
}

/// The id a name has, or `None` when the store has never seen it. `None` is a
/// filter nothing matches, which is the right answer for a name nothing sent.
pub(super) fn id_of(names: &BTreeMap<i64, String>, want: &str) -> Option<i64> {
    names.iter().find(|(_, n)| *n == want).map(|(id, _)| *id)
}

/// The label an interned id reads as, by the field it was interned for.
///
/// The field matters: both tables can hold the empty string and it does not
/// mean the same thing in each -- an absent host is a machine that was never
/// named, an empty `service.name` is a producer that failed to identify
/// itself. `logpress_codec::resource` owns that decision for every command that prints
/// one of these buckets, so `--group-by host` and this cannot drift.
pub(super) fn name_of(names: &BTreeMap<i64, String>, id: i64, field: Facet) -> String {
    match names.get(&id) {
        Some(n) => match field {
            Facet::Service => logpress_codec::resource::service_label(n).to_string(),
            Facet::Host => logpress_codec::resource::host_label(n).to_string(),
        },
        None => format!("id {id}"),
    }
}
