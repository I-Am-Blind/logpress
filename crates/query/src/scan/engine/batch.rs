//! One batch of blocks: reading their headers, decoding them in parallel,
//! and folding them into the answer, counted for an aggregate and streamed
//! row by row for a plain row query.

use super::*;

impl<'a> Engine<'a> {
    /// Decode the batch and fold it into the answer.
    ///
    /// Returns false when the query is finished.
    pub(super) fn consume(&mut self) -> Result<bool> {
        if self.batch.is_empty() {
            return Ok(true);
        }
        let t0 = Instant::now();
        let Some(resources) = self.read_headers()? else {
            return Ok(true);
        };
        let filter = self.batch_filter();
        let scan = Scan {
            opts: self.opts,
            since: self.window.since,
            until: self.window.until,
            service: self.service,
            host: self.host,
            counted: CountedRows::of(&filter),
        };
        let resource_rows = self.resource_rows(&resources);
        let tables = loaded_tables(&mut self.tables, self.store, &mut self.st)?;
        let inputs = DecodeInputs {
            miner: &tables.miner,
            frames: tables.stacks.resolver(),
            keys: &tables.keys,
            dicts: &tables.dicts,
            strings: tables.global.resolver(),
            filter: &filter,
            resource_rows: &resource_rows,
            after: self.opts.after,
        };

        if self.aggregating {
            // The whole aggregate (predicates, host filter, bucketing,
            // grouping, and the block's share of the page) runs on the
            // thread that decoded the block, which is then dropped there.
            // What comes back is counts, which add up in any order.
            let parts = decode_batch(self.batch.as_slice(), &inputs, |i, d, dstats| {
                let t = Instant::now();
                let mut p = aggregate_block(&d, &resources[i], &scan)?;
                p.aggregate_ns = t.elapsed().as_nanos() as u64;
                Ok((p, dstats))
            });
            self.st.decode_ms += logpress_util::time::ms_since(t0);
            return self.merge_parts(parts);
        }

        // A plain row query wants every matching row, not a count, so it
        // streams: the blocks stay alive here and each `RenderedEvent`
        // borrows from the one it came from, instead of paying an
        // allocation per row the way the aggregate page does.
        let decoded = decode_batch(self.batch.as_slice(), &inputs, |_, d, dstats| {
            Ok((d, dstats))
        });
        self.st.decode_ms += logpress_util::time::ms_since(t0);
        self.stream_blocks(decoded, &resources, &scan)
    }

    /// Read the batch's headers, and drop every block that is not to be
    /// decoded.
    ///
    /// Returns the resource table of each block left, or `None` when no block
    /// is left.
    fn read_headers(&mut self) -> Result<Option<Vec<BlockResources>>> {
        let tables = loaded_tables(&mut self.tables, self.store, &mut self.st)?;
        let (take, resources) = walk_headers(
            tables,
            &self.batch,
            self.opts,
            &mut self.st,
            &mut self.names,
        )?;
        self.cache_pruned(&take);

        // Drop what the probe refused and what could not be read.
        // `resources` already holds only the survivors, so keeping the
        // three aligned by index lets the decode attach the right resource
        // mask to the right block.
        if take.iter().any(|t| *t != Take::Decode) {
            keep_decoded(&mut self.batch, &take);
            keep_decoded(&mut self.batch_keys, &take);
            if self.batch.is_empty() {
                return Ok(None);
            }
        }
        Ok(Some(resources))
    }

    /// Store an empty answer for each block the probe refused.
    ///
    /// A block the probe refused contributes a real, empty answer, which
    /// must reach the cache the same way a decode that found nothing
    /// would, or a warm run would re-probe every block the cold run
    /// already ruled out.
    ///
    /// A block that could not be read is the opposite case and stores
    /// nothing: an empty answer under its key would silently answer a
    /// later query that did not set `skip_corrupt`, and would outlive a
    /// repair of the block.
    fn cache_pruned(&mut self, take: &[Take]) {
        if let Some(c) = self.cache.as_mut() {
            let empty = crate::cache::Answer::default();
            for (k, take) in self.batch_keys.iter().zip(take.iter()) {
                if *take == Take::Pruned {
                    if let Some(k) = k {
                        self.st.blocks_cached += u64::from(c.put(k.clone(), &empty));
                    }
                }
            }
        }
    }

    /// The row filter this batch is decoded with.
    fn batch_filter(&self) -> RowFilter<'a> {
        // Rebuilt per batch, not once for the query, since the page size it
        // carries is what is left of the page: newest-first fills that from
        // the first blocks read, so the rest of the scan needs only counts,
        // a cap of zero and one walk per block instead of two.
        let room = self
            .opts
            .limit
            .saturating_sub(self.st.events_emitted as usize);
        // A block whose answer will be stored builds its whole page, not
        // what is left of the query's: the entry must answer a later query
        // that starts with an empty page.
        //
        // Only when something in this batch is actually to be stored,
        // since a `--limit` above what the cache keeps would otherwise
        // build rows for an entry nobody writes.
        let storing = self.batch_keys.iter().any(|k| k.is_some());
        let cap = match storing {
            true => self.opts.limit,
            false => room,
        };
        row_filter(self.opts, self.pushdown, self.aggregating, cap, self.window)
    }

    /// Which of each block's resources `--service` and `--host` keep, in
    /// that block's own index space.
    ///
    /// The resource table, not the row, carries the name, and it is
    /// already resolved before a decode thread starts, so the decoder is
    /// handed the answer rather than the question.
    ///
    /// One mask for both, since a row is kept only when its resource
    /// satisfies both and `RowFilter` takes one mask; two masks would
    /// recompute the same intersection inside the decoder, once per row.
    ///
    /// Empty when neither filter is set, and when pushdown is off: that
    /// path builds every row and judges it here instead.
    fn resource_rows(&self, resources: &[BlockResources]) -> Vec<Bitmask> {
        match self.pushdown && (self.service.is_some() || self.host.is_some()) {
            true => resources
                .iter()
                .map(|r| r.matching(self.service, self.host))
                .collect(),
            false => Vec::new(),
        }
    }

    /// What block `i` of the batch decoded to, with what decoding it cost
    /// added to the stats.
    ///
    /// `None` for a block that would not decode, once [`skip_or_fail`] has
    /// passed over it. Its key in `batch_keys` is only taken after this
    /// returns `Some`, so a block that failed here leaves its entry
    /// unwritten.
    fn decoded<T>(&mut self, i: usize, result: Result<(T, DecodeStats)>) -> Result<Option<T>> {
        let (value, dstats) = match result {
            Ok(v) => v,
            Err(e) => {
                undo_decode(&mut self.st, &self.batch[i]);
                skip_or_fail(&mut self.st, self.opts, &self.batch[i], e)?;
                return Ok(None);
            }
        };
        self.st.decode.add(&dstats);
        // Counted from the block, not the rows that survived: reporting
        // only survivors would make `--explain` claim a selective query
        // read almost nothing.
        self.st.events_scanned += dstats.events;
        Ok(Some(value))
    }

    /// Merge an aggregate's blocks into the answer, and emit whatever of the
    /// page they complete.
    ///
    /// Returns false when the query is finished.
    fn merge_parts(&mut self, parts: Vec<Result<(Partial, DecodeStats)>>) -> Result<bool> {
        let t1 = Instant::now();
        for (i, part) in parts.into_iter().enumerate() {
            let Some(p) = self.decoded(i, part)? else {
                continue;
            };
            // Stored before it is merged, since merging consumes it, and
            // from the very value the merge is about to use, so there is no
            // second computation for the two to disagree over.
            if let (Some(c), Some(k)) = (self.cache.as_mut(), self.batch_keys[i].take()) {
                let a = p.to_answer(self.opts.group_by, &self.names);
                self.st.blocks_cached += u64::from(c.put(k, &a));
            }
            // What the page may still hold: the only place the global page
            // size is known, since a block cannot see what others
            // contributed.
            let room = self
                .opts
                .limit
                .saturating_sub(self.st.events_emitted as usize);
            self.agg.merge(p, room)?;
        }
        self.st.merge_ms += logpress_util::time::ms_since(t1);

        self.batch.clear();
        self.batch_keys.clear();
        self.fold.drain_page(&mut self.st, &mut self.agg, self.emit)
    }

    /// Hand a plain row query's blocks to `emit`, in batch order.
    ///
    /// Returns false when the query is finished.
    fn stream_blocks(
        &mut self,
        decoded: Vec<Result<(DecodedBlock, DecodeStats)>>,
        resources: &[BlockResources],
        scan: &Scan<'_>,
    ) -> Result<bool> {
        let t1 = Instant::now();
        let mut more = true;
        for (i, block) in decoded.into_iter().enumerate() {
            let Some(d) = self.decoded(i, block)? else {
                continue;
            };
            if !self.stream_block(i, &d, &resources[i], scan)? {
                more = false;
                break;
            }
        }
        self.st.filter_ms += logpress_util::time::ms_since(t1);
        self.batch.clear();
        self.batch_keys.clear();
        Ok(more)
    }

    /// Hand block `i`'s matching rows to `emit`, and store its page when that
    /// page is the whole of what the block holds for this query.
    ///
    /// Returns false when the query is finished: the page is full, or the
    /// consumer has gone.
    fn stream_block(
        &mut self,
        i: usize,
        d: &DecodedBlock,
        res: &BlockResources,
        scan: &Scan<'_>,
    ) -> Result<bool> {
        let opts = self.opts;
        let (day, block) = (self.batch[i].day, self.batch[i].id);

        // Resolved once per block rather than per row: the resource table
        // has a handful of entries and a row only names an index into it.
        let hosts: Vec<Option<&str>> = d
            .resources
            .iter()
            .map(|r| logpress_codec::resource::attr(r, "host.name"))
            .collect();

        // This block's own page, kept only when there is somewhere to keep
        // it. Capped at `--limit`, not what is left of the query's page;
        // see `batch_filter`.
        let mut page: Option<Vec<Row>> = self.batch_keys[i].as_ref().map(|_| Vec::new());
        // Whether the query has all the rows it asked for. The scan is over
        // at that point, except that this block's own entry may still be a
        // row short of being worth storing.
        let mut done = false;
        let mut hung_up = false;

        // How many of this block's rows the previous page already
        // returned, matched on the block's own identity rather than its
        // place in the batch so a change in batching cannot attach it to
        // the wrong block. `(day, id)` is unique; ids mean nothing outside
        // their day file.
        let resumed = resumed_rows(opts.after, day, block);
        // Which of this block's rows this query gets, counted from zero.
        // Counted whether or not a row is shown, since that is what a
        // cursor into this block will mean next time.
        let mut ordinal: u64 = 0;

        // Events within a block are in arrival order, so newest-first is
        // that order reversed; the blocks themselves already arrive in
        // order.
        let ordered: Box<dyn Iterator<Item = &Event>> = if opts.newest_first {
            Box::new(d.events.iter().rev())
        } else {
            Box::new(d.events.iter())
        };
        for ev in ordered {
            let Some(body) = keep_built_row(ev, scan) else {
                continue;
            };
            if !scan.keeps_resource(res, ev.resource) {
                self.st.events_pruned_resource += 1;
                continue;
            }
            let at = Position {
                day,
                block,
                ordinal,
            };
            ordinal += 1;
            let host = hosts.get(ev.resource as usize).copied().flatten();
            // Before the resume check: what is stored under this block's
            // key must be the whole answer, including rows the cursor
            // already showed, or a later query with no cursor would get a
            // page missing its own first rows. `page` is `None` on the
            // block a cursor resumed into, so that block pays nothing here,
            // but the ordering rule still holds if it ever does store one.
            if let Some(p) = page.as_mut() {
                if p.len() < opts.limit {
                    p.push(page_row(ev, &body, host));
                }
            }
            // Rows the previous page already returned. Skipped after
            // storing and before counting, so they reach neither the wire
            // nor `events_matched`: counting them again would make the two
            // pages sum to more than the answer.
            if at.ordinal < resumed {
                continue;
            }
            // A row query ends the moment its page is full, and must not
            // count a row it stopped before showing: `--explain` reporting
            // one more match than it printed would read as a truncation bug.
            if done || self.st.events_emitted >= opts.limit as u64 {
                done = true;
                // Keeps walking only while this block's own entry is short
                // of a full page; a truncated entry is not stored at all,
                // and finishing it costs at most the rows up to `--limit`.
                match page.as_ref() {
                    Some(p) if p.len() < opts.limit => continue,
                    _ => break,
                }
            }
            self.st.events_matched += 1;
            if self.st.first_result_ms.is_none() {
                self.st.first_result_ms = Some(logpress_util::time::ms_since(self.started));
            }
            let r = RenderedEvent {
                time_unix_nano: ev.time_unix_nano,
                severity_number: ev.severity_number,
                severity_text: &ev.severity_text,
                body,
                trace_id: ev.trace_id,
                span_id: ev.span_id,
                host,
            };
            self.st.events_emitted += 1;
            if !(self.emit)(&r, Some(at))? {
                // The consumer has gone. Nothing more is owed it, and a
                // page cut short here is not worth storing.
                hung_up = true;
                break;
            }
        }
        // The page can fill on a block's very last row, leaving no next row
        // to notice it on: the materialise cap simply does not build that
        // row, so the same question is asked again here. Without this a
        // `--limit 1` answered by its first block would walk on to the
        // next one; `a_limited_query_reads_only_the_day_it_answers_from`
        // checks this by making every later day file unreadable.
        done = done || (opts.limit > 0 && self.st.events_emitted >= opts.limit as u64);
        // A page is stored only when it is the whole of what this block
        // would give a query that asked with room for all of it: either
        // `--limit` rows, or every row the block holds.
        if !hung_up {
            if let (Some(c), Some(k), Some(p)) =
                (self.cache.as_mut(), self.batch_keys[i].take(), page)
            {
                let a = Answer {
                    matched: p.len() as u64,
                    rows: p,
                    ..Default::default()
                };
                self.st.blocks_cached += u64::from(c.put(k, &a));
            }
        }
        Ok(!(done || hung_up))
    }
}

/// The tables, loaded by the first block that has to be decoded.
fn loaded_tables<'t, 'a>(
    tables: &'t mut Option<Tables<'a>>,
    store: &'a Store,
    st: &mut QueryStats,
) -> Result<&'t mut Tables<'a>> {
    match tables {
        Some(loaded) => Ok(loaded),
        None => {
            let (loaded, ms) = Tables::load(store)?;
            st.charge_tables(ms);
            Ok(tables.insert(loaded))
        }
    }
}

/// Read each batched block's header, fetch what it cites, and decide
/// whether it is decoded.
///
/// Headers are a few small columns of each payload, read before the rest,
/// so the fetches ask for exactly what these blocks need and every
/// resource id is resolved before a thread starts.
///
/// Returns one [`Take`] per block, and the resolved resource table of every
/// block that is to be decoded.
fn walk_headers(
    tables: &mut Tables<'_>,
    batch: &[logpress_store::BlockRow],
    opts: &QueryOpts,
    st: &mut QueryStats,
    names: &mut Interner,
) -> Result<(Vec<Take>, Vec<BlockResources>)> {
    let mut resources: Vec<BlockResources> = Vec::with_capacity(batch.len());
    let mut take: Vec<Take> = Vec::with_capacity(batch.len());
    for row in batch {
        // The first of three places a damaged block stops the scan, and
        // usually the one it reaches first: `decode_refs` parses the
        // preamble, so a flipped byte in a column length is found here,
        // before anything is decompressed.
        let refs = match decode_refs(&row.payload, &tables.dicts)
            .with_context(|| format!("reading block {} header", row.id))
        {
            Ok(refs) => refs,
            Err(e) => {
                skip_or_fail(st, opts, row, e)?;
                take.push(Take::Corrupt);
                continue;
            }
        };
        let t = Instant::now();
        tables.stacks.fetch(row.day, &refs.stack_hashes)?;
        st.stacks_ms += logpress_util::time::ms_since(t);
        let t = Instant::now();
        tables.global.fetch(&refs.global_ids)?;
        st.gdict_ms += logpress_util::time::ms_since(t);
        // Probed here, not where the walk first meets the block, because
        // everything it needs (the frames and global dictionary entries
        // this block cites) has just been fetched; probing earlier would
        // mean reading the refs a second time.
        let t = Instant::now();
        let probed = match opts.contains.as_deref().filter(|_| probe_enabled()) {
            Some(needle) => logpress_codec::block::block_may_contain(
                &row.payload,
                needle,
                &tables.miner,
                tables.stacks.resolver(),
                &tables.dicts,
                tables.global.resolver(),
            )
            .with_context(|| format!("probing block {}", row.id)),
            None => Ok(true),
        };
        st.probe_ms += logpress_util::time::ms_since(t);
        let wanted = match probed {
            Ok(w) => w,
            Err(e) => {
                skip_or_fail(st, opts, row, e)?;
                take.push(Take::Corrupt);
                continue;
            }
        };
        if wanted {
            take.push(Take::Decode);
            st.blocks_decoded += 1;
            st.bytes_decoded += row.payload.len() as u64;
            resources.push(BlockResources::resolve(&refs.resources, names));
        } else {
            take.push(Take::Pruned);
            st.blocks_pruned_contains += 1;
        }
    }
    Ok((take, resources))
}

/// Keep the entries whose block is to be decoded. `take` is parallel to
/// `items`.
fn keep_decoded<T>(items: &mut Vec<T>, take: &[Take]) {
    let mut i = 0;
    items.retain(|_| {
        let k = take[i] == Take::Decode;
        i += 1;
        k
    });
}

/// A row as a block's stored page holds it, which owns what it shows.
fn page_row(ev: &Event, body: &str, host: Option<&str>) -> Row {
    Row {
        time_unix_nano: ev.time_unix_nano,
        severity_number: ev.severity_number,
        severity_text: ev.severity_text.clone(),
        body: body.to_string(),
        trace_id: ev.trace_id,
        span_id: ev.span_id,
        host: host.map(str::to_string),
    }
}
