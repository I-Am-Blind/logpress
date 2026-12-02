//! Per-block aggregation: what one block contributes to the answer, in the
//! shape the cache stores and merges.

use super::*;

/// What the per-block aggregation needs and what does not change between
/// blocks.
pub(super) struct Scan<'a> {
    pub(super) opts: &'a QueryOpts,
    pub(super) since: u64,
    pub(super) until: u64,
    /// The interned `--service`, or `None` when there is no service filter.
    pub(super) service: Option<u32>,
    /// The interned `--host`, or `None` when there is no host filter.
    pub(super) host: Option<u32>,
    /// How the decoder reported the rows it did not build.
    pub(super) counted: CountedRows,
}

impl Scan<'_> {
    /// Does the row naming resource `index` satisfy `--service` and `--host`?
    ///
    /// The same verdict [`BlockResources::matching`] pushes into the
    /// decoder, reached one row at a time instead of once per table entry.
    /// With pushdown on, a row that fails this was never built, and this
    /// only confirms it; with pushdown off, this is the filter.
    pub(super) fn keeps_resource(&self, res: &BlockResources, index: u32) -> bool {
        self.service.is_none_or(|want| res.service(index) == want)
            && self.host.is_none_or(|want| res.host(index) == want)
    }
}

/// How the decoder reported the rows it counted but did not build.
///
/// Derived from the filter the batch was decoded with, not worked out a
/// second time, so the two cannot disagree about which route
/// [`aggregate_block`] should read. Reading the wrong one would undercount
/// silently, by exactly the rows the decoder was asked not to build.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CountedRows {
    /// Every matching row was built, so the row loop sees all of them. What
    /// pushdown being off forces: a row counted without building carries no
    /// body, so nothing here could test it against `--contains`.
    None,
    /// A description per counted row, which `--group-by` and `--host` need.
    Described,
    /// A bit per counted row, and the block's timestamp column.
    Masked,
}

impl CountedRows {
    pub(super) fn of(filter: &RowFilter<'_>) -> Self {
        match (filter.materialise_limit, filter.row_details) {
            (None, _) => CountedRows::None,
            (Some(_), true) => CountedRows::Described,
            (Some(_), false) => CountedRows::Masked,
        }
    }
}

/// One block's contribution to a query's aggregates.
///
/// Every count here is added, so a block can be aggregated on the thread
/// that decoded it and folded together in any order, keeping grouping,
/// bucketing and the host filter off a single shared thread. The page is
/// the only ordered part, concatenated in block order.
pub(super) struct Partial {
    pub(super) buckets: Buckets,
    /// Match count per group key. Integers, never strings; see [`group_key`].
    pub(super) groups: FxHashMap<u64, u64>,
    /// The rows this block put on the page, at most `--limit` of them.
    pub(super) page: Vec<Row>,
    pub(super) matched: u64,
    pub(super) counted_unbuilt: u64,
    pub(super) pruned_resource: u64,
    pub(super) bucketed_by_popcount: u64,
    pub(super) bucketed_by_scan: u64,
    /// Nanoseconds spent aggregating, on the thread that decoded the block.
    /// Adds up across threads rather than elapsing, so the `filter_ms` it
    /// feeds can exceed the query's own wall time.
    pub(super) aggregate_ns: u64,
}

impl Partial {
    pub(super) fn new(bucket_ns: Option<u64>) -> Self {
        Partial {
            buckets: Buckets::new(bucket_ns.unwrap_or(0)),
            groups: FxHashMap::default(),
            page: Vec::new(),
            matched: 0,
            counted_unbuilt: 0,
            pruned_resource: 0,
            bucketed_by_popcount: 0,
            bucketed_by_scan: 0,
            aggregate_ns: 0,
        }
    }

    /// Folds `other` in. `room` is how many more rows the page may hold, the
    /// one field that is concatenated rather than added.
    pub(super) fn merge(&mut self, other: Partial, room: usize) -> Result<()> {
        self.buckets.merge(other.buckets)?;
        for (key, n) in other.groups {
            *self.groups.entry(key).or_insert(0) += n;
        }
        if self.page.len() < room {
            let left = room - self.page.len();
            self.page.extend(other.page.into_iter().take(left));
        }
        self.matched += other.matched;
        self.counted_unbuilt += other.counted_unbuilt;
        self.pruned_resource += other.pruned_resource;
        self.bucketed_by_popcount += other.bucketed_by_popcount;
        self.bucketed_by_scan += other.bucketed_by_scan;
        self.aggregate_ns += other.aggregate_ns;
        Ok(())
    }

    /// This block's contribution, in the form the result cache stores.
    ///
    /// Only group keys change. A template id and a severity number are
    /// global, so they keep their integer; a service or host id is whatever
    /// [`Interner`] handed out this time, so it becomes a name. Buckets are
    /// stored as they are, since a bucket's number is the same in every
    /// query of its width; see [`Buckets::index_of`].
    pub(super) fn to_answer(&self, axis: Option<GroupBy>, names: &Interner) -> Answer {
        Answer {
            rows: self.page.clone(),
            buckets: self.buckets.nonzero().collect(),
            groups: self
                .groups
                .iter()
                .map(|(k, n)| (cache_group_key(axis, *k, names), *n))
                .collect(),
            matched: self.matched,
            counted_unbuilt: self.counted_unbuilt,
            pruned_resource: self.pruned_resource,
            bucketed_by_popcount: self.bucketed_by_popcount,
            bucketed_by_scan: self.bucketed_by_scan,
        }
    }

    /// The inverse of [`Partial::to_answer`], so a cached block merges exactly
    /// as a decoded one does.
    pub(super) fn from_answer(
        a: Answer,
        bucket_ns: Option<u64>,
        names: &mut Interner,
    ) -> Result<Partial> {
        let mut p = Partial::new(bucket_ns);
        for (idx, n) in a.buckets {
            p.buckets.add(idx, n)?;
        }
        for (k, n) in a.groups {
            let key = match k {
                GroupKey::Id(v) => v,
                GroupKey::Name(name) => u64::from(names.intern(&name)),
            };
            *p.groups.entry(key).or_insert(0) += n;
        }
        p.page = a.rows;
        p.matched = a.matched;
        p.counted_unbuilt = a.counted_unbuilt;
        p.pruned_resource = a.pruned_resource;
        p.bucketed_by_popcount = a.bucketed_by_popcount;
        p.bucketed_by_scan = a.bucketed_by_scan;
        Ok(p)
    }
}

/// A group key in the form the cache can store it in.
///
/// A template id and a severity number mean the same thing in every query,
/// so they are stored as they are. A service or host key is an id
/// [`Interner`] minted for this query alone and would name something
/// different in the next, so it is stored as the name and interned again by
/// whoever reads it.
pub(super) fn cache_group_key(axis: Option<GroupBy>, key: u64, names: &Interner) -> GroupKey {
    match axis {
        Some(GroupBy::Service) | Some(GroupBy::Host) => {
            GroupKey::Name(names.name(key as u32).to_string())
        }
        _ => GroupKey::Id(key),
    }
}

/// Count, bucket and group one block, and take its share of the page.
///
/// Runs on the thread that decoded the block. Rows reach it by two routes,
/// and each row is on exactly one: the decoder built the block's share of
/// the page and described or masked the rest. Missing either route
/// produces a plausible but wrong total, which is what
/// `every_group_by_axis_counts_the_whole_range` checks against a full scan.
///
/// The counted route holds only rows the decoder decided matched. A row it
/// could not judge against `--contains` is built instead, however small
/// the page, and only counts if [`keep_built_row`] says it matched. That
/// is the cheapest way to get those rows right: a corpus with no stacked
/// or opaque bodies has none of them, and pays nothing.
pub(super) fn aggregate_block(
    d: &DecodedBlock,
    res: &BlockResources,
    scan: &Scan<'_>,
) -> Result<Partial> {
    let mut p = Partial::new(scan.opts.bucket_ns);

    match scan.counted {
        // Nothing was left unbuilt, so the row loop below sees every row and
        // there is no second route to read.
        CountedRows::None => {}
        CountedRows::Described => {
            // Rows the decoder counted but did not build. They already
            // passed the resource filters pushed into the decoder, so only
            // time is left to decide; the resource is re-tested anyway as
            // a cheap integer compare that keeps the two from drifting.
            for m in &d.matched_unmaterialised {
                if m.time_unix_nano < scan.since || m.time_unix_nano > scan.until {
                    continue;
                }
                if !scan.keeps_resource(res, m.resource) {
                    continue;
                }
                p.matched += 1;
                p.counted_unbuilt += 1;
                if scan.opts.bucket_ns.is_some() {
                    let bucket = p.buckets.index_of(m.time_unix_nano);
                    p.buckets.add(bucket, 1)?;
                }
                if let Some(axis) = scan.opts.group_by {
                    let key = group_key(axis, m.template_id, m.severity_number, m.resource, res);
                    *p.groups.entry(key).or_insert(0) += 1;
                }
            }
        }
        CountedRows::Masked => {
            // Without descriptions the only aggregate running is the
            // histogram, since `--group-by` and `--host` are what turn
            // descriptions on; so the counted rows are a bitmask plus the
            // timestamp column.
            let n = if d.times_sorted {
                p.bucketed_by_popcount = 1;
                bucket_sorted_block(d, scan.since, scan.until, &mut p.buckets)?
            } else {
                p.bucketed_by_scan = 1;
                bucket_unsorted_block(d, scan.since, scan.until, &mut p.buckets)?
            };
            p.matched += n;
            p.counted_unbuilt += n;
        }
    }

    // Events within a block are in arrival order, so newest-first is that
    // order reversed; the blocks themselves already arrive in order.
    let ordered: Box<dyn Iterator<Item = (usize, &Event)>> = if scan.opts.newest_first {
        Box::new(d.events.iter().enumerate().rev())
    } else {
        Box::new(d.events.iter().enumerate())
    };
    for (idx, ev) in ordered {
        let Some(body) = keep_built_row(ev, scan) else {
            continue;
        };
        if !scan.keeps_resource(res, ev.resource) {
            p.pruned_resource += 1;
            continue;
        }
        p.matched += 1;
        if scan.opts.bucket_ns.is_some() {
            let bucket = p.buckets.index_of(ev.time_unix_nano);
            p.buckets.add(bucket, 1)?;
        }
        if let Some(axis) = scan.opts.group_by {
            // The template id is not on the `Event` (the body is already
            // rendered text), but `origins` runs parallel to `events` and
            // carries it.
            let template = match d.origins.get(idx) {
                Some(BodyOrigin::Templated { template_id, .. }) => Some(*template_id),
                _ => None,
            };
            let key = group_key(axis, template, ev.severity_number, ev.resource, res);
            *p.groups.entry(key).or_insert(0) += 1;
        }
        if p.page.len() < scan.opts.limit {
            p.page.push(Row {
                time_unix_nano: ev.time_unix_nano,
                severity_number: ev.severity_number,
                severity_text: ev.severity_text.clone(),
                body: body.into_owned(),
                trace_id: ev.trace_id,
                span_id: ev.span_id,
                host: d
                    .resources
                    .get(ev.resource as usize)
                    .and_then(|r| logpress_codec::resource::attr(r, "host.name"))
                    .map(str::to_string),
            });
        }
    }
    Ok(p)
}

/// The predicates the decoder left to the query layer, tested on a built row.
///
/// Severity, trace id and `--contains` are applied by the decoder and not
/// re-tested for their own sake. They are checked here only for the rows
/// the pushdown cannot judge, stacked bodies and `Body::Other`, which the
/// decoder builds and leaves undecided for exactly this reason.
///
/// Returns the rendered body, needed both to test `--contains` and by the
/// caller afterwards. Rendered before the test rather than after, so a
/// substring query can match a structured body's contents; the protobuf
/// parse an opaque body needs is paid only when there is one.
pub(super) fn keep_built_row<'a>(
    ev: &'a Event,
    scan: &Scan<'_>,
) -> Option<std::borrow::Cow<'a, str>> {
    if ev.time_unix_nano < scan.since || ev.time_unix_nano > scan.until {
        return None;
    }
    if let Some(min) = scan.opts.min_severity {
        if ev.severity_number < min {
            return None;
        }
    }
    if let Some(want) = &scan.opts.trace_id {
        if ev.trace_id.as_ref() != Some(want) {
            return None;
        }
    }
    let body: std::borrow::Cow<str> = match &ev.body {
        Body::Text(s) => std::borrow::Cow::Borrowed(s.as_str()),
        Body::Other(bytes) => std::borrow::Cow::Owned(logpress_otlp::render_opaque(bytes)),
    };
    if let Some(needle) = &scan.opts.contains {
        if !body.contains(needle.as_str()) {
            return None;
        }
    }
    Some(body)
}
