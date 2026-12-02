//! Transposing the buffer into columns and assembling the payload.
//!
//! The order of the `cols.push` calls *is* the column order a decoder sees.
//! It is three lists, run in this order: `push_event_columns` for the streams
//! with one entry per event, `push_live_columns` for the streams with one
//! entry per live event and the block's tables, and `push_group_columns` for
//! each group's columns, group by group. The dictionary goes in front of all
//! of them.

mod columns;

use super::compress::compress_columns;
use super::sealed::count_rows;
use super::*;
use columns::*;

/// Target false-positive rate for the trace-id bloom.
///
/// A trace lives in one block, so every other block the filter admits costs
/// a decode that returns nothing. What matters is the rate times the number
/// of blocks a lookup considers, which grows with the store. 1% costs 9.6
/// bits per distinct trace.
const TRACE_BLOOM_FP: f64 = 0.01;

/// Ceiling on the trace-id bloom, in bits.
///
/// The rate above only holds while the filter fits under this: 524,288 bits
/// (64 KiB) honours the target up to ~54,000 distinct traces per block.
///
/// Only paid by blocks that hold trace ids: [`Bloom::with_capacity_max`]
/// sizes to the population, so a block of mined text still encodes to 8
/// bytes.
const TRACE_BLOOM_MAX_BITS: u32 = 524_288;

/// One column as it is written: its role, its group, its index within the
/// group, and its bytes before compression.
type Column = (u8, u32, u32, Vec<u8>);

impl BlockBuilder {
    /// Transpose, compress and emit. The builder is left empty and reusable.
    ///
    /// The columns are pushed by three methods, called in the order their
    /// columns are written; see the module header. The dictionary every
    /// string column interned into is placed in front of them, then the header,
    /// the column directory and the payload are assembled and checksummed.
    pub fn seal(&mut self, dicts: &ZDicts, global: &GlobalDict) -> Result<SealedBlock> {
        if self.events.is_empty() {
            return Err(CodecError::Corrupt("seal of an empty block".into()));
        }
        let n = self.events.len();
        let live: Vec<usize> = (0..n).filter(|&i| !self.events[i].repeat).collect();
        // Resolved once for the block, not per column: reading selector knobs
        // from the environment inside `choose_candidate` would cost a `getenv` per column.
        let opts = self.cfg.encode_opts();

        let (rank_to_id, rank_of) = template_ranks(&self.events);
        let times = BlockTimes::of(&self.events);
        let (sev_table, sev_code) = severity_table(&self.events, &live);

        let mut dict = DictBuilder::default();
        // Cost block-wide repeats together before any column is encoded.
        preintern_repeats(
            self.events.iter().flat_map(|e| {
                e.vars
                    .iter()
                    .map(|v| v.as_str())
                    .chain(std::iter::once(e.raw_body.as_str()))
            }),
            &mut dict,
        );
        let mut cols: Vec<Column> = Vec::new();
        let obs_unit_exp = self.push_event_columns(&mut cols, &times, &opts);
        self.push_live_columns(&mut cols, &live, &sev_code, &rank_of, &mut dict, &opts);
        let group_desc = self.push_group_columns(&mut cols, &live, &rank_of, &mut dict, &opts)?;

        // The dictionary is populated by the columns above, so it is built last
        // but placed first: the decoder needs it before any dict-typed column.
        let (dict_bytes, global_refs) = dict.encode_reporting_refs(global, &opts);
        cols.insert(0, (ROLE_DICT, 0, 0, dict_bytes));

        let header = block_header(
            n,
            &times,
            obs_unit_exp,
            &sev_table,
            &rank_to_id,
            &group_desc,
        );

        // Compression runs first and assembly after, so compression can
        // spread across threads while the directory, payload and stats stay one ordered pass.
        let compressed = compress_columns(&cols, dicts, self.cfg.zstd_level, self.cfg.seal_threads);

        let Assembled {
            dir,
            payload,
            stats,
            uncompressed,
        } = write_directory(&cols, compressed, self.cfg.keep_uncompressed)?;

        let mut blob = header;
        blob.extend_from_slice(&dir);
        blob.extend_from_slice(&payload);
        // Covers everything before it, so a corrupted block is caught by the
        // block itself; structural checks alone miss a flipped bit inside a column.
        blob.extend_from_slice(&fnv1a64(&blob).to_le_bytes());
        let header_bytes = blob.len() - payload.len();

        let (tbloom, trbloom) = blooms(&self.events, &live, &rank_to_id);

        let mut services: Vec<String> = self.res_services.clone();
        services.sort();
        services.dedup();

        let (counts, minutes) = count_rows(&self.events, std::mem::take(&mut self.resources));

        let sealed = SealedBlock {
            payload: blob,
            n_events: n as u64,
            ts_min: times.min,
            ts_max: times.max,
            raw_bytes: self.raw_bytes,
            template_bloom: tbloom,
            traceid_bloom: trbloom,
            bigrams: std::mem::take(&mut self.bigrams),
            tokens: std::mem::take(&mut self.tokens).filter(),
            ngrams: None,
            services,
            stacks: std::mem::take(&mut self.stacks).into_iter().collect(),
            template_ids: rank_to_id,
            global_refs,
            counts,
            minutes,
            columns: stats,
            header_bytes,
            uncompressed,
        };

        self.reset();
        Ok(sealed)
    }

    /// The streams with one entry per event, repeats included: timestamps,
    /// the repeat flags, and observed time.
    ///
    /// Returns the exponent observed time is divided by, which the header
    /// carries.
    fn push_event_columns(
        &self,
        cols: &mut Vec<Column>,
        times: &BlockTimes,
        opts: &EncodeOpts,
    ) -> u8 {
        cols.push((ROLE_TS, 0, 0, encode_dod(&times.scaled)));
        cols.push((ROLE_REPEAT, 0, 0, repeat_flags(&self.events)));
        let (obs_unit_exp, obs) = observed_times(&self.events, opts);
        cols.push((ROLE_OBS, 0, 0, obs));
        obs_unit_exp
    }

    /// The streams with one entry per live event, then the block's resource
    /// and scope tables.
    ///
    /// A stream whose every entry would be absent (escaped severities, trace
    /// and span ids, overflow bodies, stack hashes, opaque bodies, contexts)
    /// is not written at all.
    fn push_live_columns(
        &self,
        cols: &mut Vec<Column>,
        live: &[usize],
        sev_code: &FxHashMap<i32, u8>,
        rank_of: &FxHashMap<u32, u32>,
        dict: &mut DictBuilder,
        opts: &EncodeOpts,
    ) {
        let events = &self.events;
        let (sev, sev_esc) = severity_codes(events, live, sev_code);
        cols.push((ROLE_SEV, 0, 0, sev));
        if !sev_esc.is_empty() {
            cols.push((ROLE_SEV_ESC, 0, 0, sev_esc));
        }
        cols.push((ROLE_KIND, 0, 0, kind_codes(events, live)));
        cols.push((ROLE_TPL, 0, 0, template_column(events, live, rank_of)));
        let texts: Vec<&str> = live.iter().map(|&i| events[i].sev_text.as_str()).collect();
        cols.push((ROLE_SEVTEXT, 0, 0, encode_str_column(&texts, dict, opts)));
        let [res, scope, dropped, flags] = record_fields(events, live);
        cols.push((ROLE_RES, 0, 0, res));
        cols.push((ROLE_SCOPE, 0, 0, scope));
        cols.push((ROLE_DROPPED, 0, 0, dropped));
        cols.push((ROLE_FLAGS, 0, 0, flags));
        let (presence, traces, spans) = trace_and_span_ids(events, live);
        cols.push((ROLE_IDPRES, 0, 0, presence));
        if !traces.is_empty() {
            cols.push((ROLE_TRACEID, 0, 0, encode_id_column(&traces)));
        }
        if !spans.is_empty() {
            cols.push((ROLE_SPANID, 0, 0, encode_id_column(&spans)));
        }
        let over: Vec<&str> = live
            .iter()
            .filter(|&&i| events[i].is_overflow())
            .map(|&i| events[i].raw_body.as_str())
            .collect();
        if !over.is_empty() {
            cols.push((ROLE_OVERFLOW, 0, 0, encode_str_column(&over, dict, opts)));
        }
        let hashes = stack_hashes(events, live);
        if !hashes.is_empty() {
            cols.push((ROLE_STACKHASH, 0, 0, hashes));
        }
        if let Some(bodies) = other_bodies(events, live) {
            cols.push((ROLE_BODYOTHER, 0, 0, bodies));
        }
        if let Some((refs, table)) = context_columns(events, live, &self.contexts) {
            cols.push((ROLE_CTX, 0, 0, refs));
            cols.push((ROLE_CTXTBL, 0, 0, table));
        }
        cols.push((ROLE_RESTBL, 0, 0, encode_blobs(&self.resources)));
        cols.push((ROLE_SCOPETBL, 0, 0, encode_blobs(&self.scopes)));
    }

    /// Each group's columns, group by group: its variable columns when it is
    /// templated, then its attribute columns.
    ///
    /// Returns the group descriptor the header carries: how many groups there
    /// are and, for each, its kind, its template, its row count, its variable
    /// count and its attribute signature.
    fn push_group_columns(
        &self,
        cols: &mut Vec<Column>,
        live: &[usize],
        rank_of: &FxHashMap<u32, u32>,
        dict: &mut DictBuilder,
        opts: &EncodeOpts,
    ) -> Result<Vec<u8>> {
        let by_key = group_rows(&self.events, live, rank_of);
        let mut group_desc: Vec<u8> = Vec::new();
        write_uvarint(&mut group_desc, by_key.len() as u64);
        for (gi, (key, rows)) in by_key.iter().enumerate() {
            let gi = gi as u32;
            let templated = *key < u64::MAX - 1;
            let gkind = if templated {
                GK_TEMPLATE
            } else if *key == u64::MAX - 1 {
                GK_OVERFLOW
            } else {
                GK_OTHER
            };
            group_desc.push(gkind);
            if templated {
                write_uvarint(&mut group_desc, *key);
            }
            write_uvarint(&mut group_desc, rows.len() as u64);
            if templated {
                self.push_variable_columns(cols, &mut group_desc, gi, rows, dict, opts)?;
            }
            self.push_attribute_columns(cols, &mut group_desc, gi, rows, dict, opts);
        }
        Ok(group_desc)
    }

    /// A templated group's variable columns, one per wildcard.
    ///
    /// Fixed arity means every row agrees, and a row that does not is an
    /// error rather than a column of the wrong length.
    fn push_variable_columns(
        &self,
        cols: &mut Vec<Column>,
        group_desc: &mut Vec<u8>,
        gi: u32,
        rows: &[usize],
        dict: &mut DictBuilder,
        opts: &EncodeOpts,
    ) -> Result<()> {
        let n_vars = self.events[rows[0]].vars.len();
        write_uvarint(group_desc, n_vars as u64);
        for r in rows {
            if self.events[*r].vars.len() != n_vars {
                return Err(CodecError::Corrupt(format!(
                    "template {} has variable arity ({} vs {n_vars})",
                    self.events[*r].tpl,
                    self.events[*r].vars.len()
                )));
            }
        }
        let column = |v: usize| -> Vec<&str> {
            rows.iter()
                .map(|&r| self.events[r].vars[v].as_str())
                .collect()
        };
        for v in 0..n_vars {
            cols.push((
                ROLE_VAR,
                gi,
                v as u32,
                encode_str_column(&column(v), dict, opts),
            ));
        }
        Ok(())
    }

    /// A group's attribute columns.
    ///
    /// The group's signature is the key list most of its rows carry. A row
    /// with exactly that list stores its values in one column per key; any
    /// other row is marked irregular and stored whole, keys and values, in an
    /// exception column.
    fn push_attribute_columns(
        &self,
        cols: &mut Vec<Column>,
        group_desc: &mut Vec<u8>,
        gi: u32,
        rows: &[usize],
        dict: &mut DictBuilder,
        opts: &EncodeOpts,
    ) {
        let sig = attribute_signature(&self.events, rows);
        write_uvarint(group_desc, sig.len() as u64);
        for k in &sig {
            write_uvarint(group_desc, *k as u64);
        }

        let regular: Vec<usize> = rows
            .iter()
            .copied()
            .filter(|&r| self.events[r].attr_keys == sig)
            .collect();
        let irregular: Vec<usize> = rows
            .iter()
            .copied()
            .filter(|&r| self.events[r].attr_keys != sig)
            .collect();

        if !irregular.is_empty() {
            let mut w = BitWriter::new();
            for &r in rows {
                w.put_bit(self.events[r].attr_keys != sig);
            }
            cols.push((ROLE_ATTRIRREG, gi, 0, w.finish()));
            let mut exc = Vec::new();
            for &r in &irregular {
                let e = &self.events[r];
                write_uvarint(&mut exc, e.attr_keys.len() as u64);
                for (k, v) in e.attr_keys.iter().zip(&e.attr_vals) {
                    write_uvarint(&mut exc, *k as u64);
                    write_tagged_attr(&mut exc, v);
                }
            }
            cols.push((ROLE_ATTREXC, gi, 0, exc));
        }
        for (j, _) in sig.iter().enumerate() {
            let vals: Vec<&AttrValue> = regular
                .iter()
                .map(|&r| &self.events[r].attr_vals[j])
                .collect();
            cols.push((
                ROLE_ATTR,
                gi,
                j as u32,
                encode_attr_column(&vals, dict, opts),
            ));
        }
    }

    /// Leave the builder empty and reusable, which is half of `seal`'s
    /// contract. Every field that accumulates across a block is cleared here,
    /// and a field added to the builder without a line here is a value that
    /// leaks from one block into the next.
    fn reset(&mut self) {
        self.events.clear();
        self.resources.clear();
        self.res_services.clear();
        self.res_index.clear();
        self.scopes.clear();
        self.scope_index.clear();
        self.contexts.clear();
        self.context_index.clear();
        self.raw_bytes = 0;
        self.prev = None;
        self.prev_tpl = None;
        self.awaiting.clear();
        self.last_shape = None;
    }
}

/// Templates in this block, most frequent first, and the rank of each.
///
/// Rank 0 is the hottest template, so it costs one byte in the TPL stream.
/// Ties break on the id, so two equally frequent templates rank the same way
/// on every machine: the ordering is written into the block and a decoder
/// reads it back by position.
fn template_ranks(events: &[Pending]) -> (Vec<u32>, FxHashMap<u32, u32>) {
    let mut freq: FxHashMap<u32, u64> = FxHashMap::default();
    for e in events {
        // `!e.repeat` matters: a REPEAT row defaults to `kind: KIND_TEMPLATE,
        // tpl: 0`, so without it every repeat would wrongly credit template 0's rank.
        if e.is_templated() && !e.repeat {
            *freq.entry(e.tpl).or_default() += 1;
        }
    }
    let mut ranked: Vec<(u32, u64)> = freq.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let rank_to_id: Vec<u32> = ranked.iter().map(|(id, _)| *id).collect();
    let rank_of: FxHashMap<u32, u32> = rank_to_id
        .iter()
        .enumerate()
        .map(|(i, id)| (*id, i as u32))
        .collect();
    (rank_to_id, rank_of)
}

/// Severity codes, most frequent first, and the code for each.
///
/// Same shape as [`template_ranks`] but not shared with it: this one covers
/// live rows only, and truncates at `SEV_TABLE_MAX` since a severity outside
/// the table is escaped instead of coded.
fn severity_table(events: &[Pending], live: &[usize]) -> (Vec<i32>, FxHashMap<i32, u8>) {
    let mut sev_freq: FxHashMap<i32, u64> = FxHashMap::default();
    for &i in live {
        *sev_freq.entry(events[i].sev).or_default() += 1;
    }
    let mut sv: Vec<(i32, u64)> = sev_freq.into_iter().collect();
    sv.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    sv.truncate(SEV_TABLE_MAX);
    let sev_table: Vec<i32> = sv.iter().map(|(s, _)| *s).collect();
    let sev_code: FxHashMap<i32, u8> = sev_table
        .iter()
        .enumerate()
        .map(|(i, s)| (*s, i as u8))
        .collect();
    (sev_table, sev_code)
}

/// The block's timestamps, divided by the unit `choose_ts_unit` picks for
/// them.
struct BlockTimes {
    /// Every event's timestamp, divided.
    scaled: Vec<u64>,
    /// The power of ten they are divided by.
    unit_exp: u8,
    /// The first event's divided timestamp. The header carries it, and the
    /// block's range as distances from it.
    base: u64,
    min_scaled: u64,
    max_scaled: u64,
    /// The earliest and the latest timestamp, undivided.
    min: u64,
    max: u64,
}

impl BlockTimes {
    fn of(events: &[Pending]) -> Self {
        let ts: Vec<u64> = events.iter().map(|e| e.ts).collect();
        let unit_exp = choose_ts_unit(&ts);
        let div = 10u64.pow(unit_exp as u32);
        let scaled: Vec<u64> = ts.iter().map(|t| t / div).collect();
        let base = scaled[0];
        let (min_scaled, max_scaled) = scaled
            .iter()
            .fold((base, base), |(lo, hi), &t| (lo.min(t), hi.max(t)));
        BlockTimes {
            min: min_scaled * div,
            max: max_scaled * div,
            scaled,
            unit_exp,
            base,
            min_scaled,
            max_scaled,
        }
    }
}

/// The live rows by the group they are stored in: a templated row under its
/// template's rank, every overflow row under `u64::MAX - 1`, and every other
/// row under `u64::MAX`. Groups are written in key order.
fn group_rows(
    events: &[Pending],
    live: &[usize],
    rank_of: &FxHashMap<u32, u32>,
) -> BTreeMap<u64, Vec<usize>> {
    let mut by_key: BTreeMap<u64, Vec<usize>> = BTreeMap::new();
    for &i in live {
        let e = &events[i];
        let key = if e.is_templated() {
            rank_of[&e.tpl] as u64
        } else if e.is_overflow() {
            u64::MAX - 1
        } else {
            u64::MAX
        };
        by_key.entry(key).or_default().push(i);
    }
    by_key
}

/// The most common attribute key list among `rows`. A tie goes to the list
/// that sorts first, so the choice does not depend on the order the counts
/// are visited in.
fn attribute_signature(events: &[Pending], rows: &[usize]) -> Vec<u32> {
    let mut sig_freq: HashMap<&[u32], usize> = HashMap::new();
    for &r in rows {
        *sig_freq.entry(events[r].attr_keys.as_slice()).or_default() += 1;
    }
    sig_freq
        .into_iter()
        .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(a.0)))
        .map(|(k, _)| k.to_vec())
        .unwrap_or_default()
}

/// Everything before the column directory: magic, version and flags, the
/// event count, the time unit, base and range, the observed-time unit, the
/// severity table, the template ids by rank, and the group descriptor.
fn block_header(
    n: usize,
    times: &BlockTimes,
    obs_unit_exp: u8,
    sev_table: &[i32],
    rank_to_id: &[u32],
    group_desc: &[u8],
) -> Vec<u8> {
    let mut header = Vec::new();
    header.extend_from_slice(&BLOCK_MAGIC);
    header.push(FORMAT_VERSION);
    header.push(FLAG_TRAILER);
    write_uvarint(&mut header, n as u64);
    header.push(times.unit_exp);
    write_uvarint(&mut header, times.base);
    // Stored as distances from the base, so both are small. Without them, a
    // block moved away from its database row loses its own bounds.
    write_uvarint(&mut header, times.base - times.min_scaled);
    write_uvarint(&mut header, times.max_scaled - times.base);
    header.push(obs_unit_exp);
    write_uvarint(&mut header, sev_table.len() as u64);
    for s in sev_table {
        write_svarint(&mut header, *s as i64);
    }
    write_uvarint(&mut header, rank_to_id.len() as u64);
    for id in rank_to_id {
        write_uvarint(&mut header, *id as u64);
    }
    header.extend_from_slice(group_desc);
    header
}

/// The two filters a block carries, each sized to what it actually holds.
///
/// A block with no trace ids pays two bytes, not a fixed 8 KiB tax on the
/// ratio. The trace filter is sized on distinct trace ids, not on events
/// carrying one: at five lines a request, counting events would over-count
/// the population five-fold and buy a filter five times too large.
fn blooms(events: &[Pending], live: &[usize], rank_to_id: &[u32]) -> (Bloom, Bloom) {
    let mut tbloom = Bloom::with_capacity_max(rank_to_id.len().max(1), 0.01, 8_192);
    for id in rank_to_id {
        tbloom.insert_u32(*id);
    }
    let mut distinct: HashSet<[u8; 16], crate::hash::FxBuildHasher> = HashSet::default();
    for &i in live {
        if let Some(t) = &events[i].trace {
            distinct.insert(*t);
        }
    }
    let mut trbloom =
        Bloom::with_capacity_max(distinct.len().max(1), TRACE_BLOOM_FP, TRACE_BLOOM_MAX_BITS);
    for t in &distinct {
        trbloom.insert(t);
    }
    (tbloom, trbloom)
}

/// The directory, the payload and the per-column stats, in one ordered pass.
struct Assembled {
    dir: Vec<u8>,
    payload: Vec<u8>,
    stats: Vec<ColumnStat>,
    uncompressed: Vec<(u8, Vec<u8>)>,
}

/// Write the column directory and concatenate the compressed payload.
///
/// One pass, because the directory entry and the payload bytes for a column
/// have to stay in step: a decoder reads the directory in order and takes each
/// column's bytes from the running offset. Splitting this into two loops is
/// how those two orders drift apart.
///
/// `keep_uncompressed` is off in every shipped build; it exists so a diagnostic
/// can show what a column looked like before zstd saw it.
fn write_directory(
    cols: &[(u8, u32, u32, Vec<u8>)],
    compressed: Vec<Result<(u8, u32, Vec<u8>)>>,
    keep_uncompressed: bool,
) -> Result<Assembled> {
    let mut dir = Vec::new();
    let mut payload = Vec::new();
    let mut stats = Vec::with_capacity(cols.len());
    let mut uncompressed = Vec::new();
    write_uvarint(&mut dir, cols.len() as u64);
    for ((role, group, index, bytes), compressed) in cols.iter().zip(compressed) {
        let (codec, zid, out) = compressed?;
        let vtype = bytes.first().copied().unwrap_or(u8::MAX);
        stats.push(ColumnStat {
            role: *role,
            group: *group,
            index: *index,
            vtype,
            raw_len: bytes.len(),
            stored_len: out.len(),
        });
        if keep_uncompressed {
            uncompressed.push((*role, bytes.clone()));
        }
        dir.push(*role);
        write_uvarint(&mut dir, *group as u64);
        write_uvarint(&mut dir, *index as u64);
        dir.push(vtype);
        dir.push(codec);
        write_uvarint(&mut dir, zid as u64);
        write_uvarint(&mut dir, bytes.len() as u64);
        write_uvarint(&mut dir, out.len() as u64);
        payload.extend_from_slice(&out);
    }
    Ok(Assembled {
        dir,
        payload,
        stats,
        uncompressed,
    })
}
