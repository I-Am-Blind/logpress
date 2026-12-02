//! One decode of every per-event and per-live stream the row walk reads.

use super::*;

/// Every stored row's timestamp, in stored order and scaled to nanoseconds.
///
/// Also reports whether the block's timestamps never go backwards, which is
/// what lets a caller find a time range by search, not scan.
pub(super) fn read_times(
    cols: Columns<'_>,
    n: usize,
    ts_base: u64,
    unit_exp: u8,
) -> Result<(Vec<u64>, bool)> {
    // Per-event streams. Scaled in place, not into a second vector: both are
    // eight bytes a row, and a full block is 2 MiB of them on every decode thread at once.
    let (mut times, times_sorted) = decode_dod_sorted(cols.get(ROLE_TS, 0, 0), n, ts_base)?;
    let mul = 10u64.pow(unit_exp as u32);
    if mul != 1 {
        for t in times.iter_mut() {
            // Wrapping, same reason as `decode_header` and `scale_to_nanos`:
            // a corrupt delta-of-delta stream can walk a timestamp anywhere
            // in `u64`, and multiplying it back must give a wrong time, not abort.
            *t = t.wrapping_mul(mul);
        }
    }
    Ok((times, times_sorted))
}

/// The REPEAT bit of every stored row: set where the row reconstructs its
/// predecessor and stores nothing of its own but its timestamps.
pub(super) fn read_repeats(cols: Columns<'_>, n: usize) -> Result<Vec<bool>> {
    // Not clamped, by design: `n` is unbounded on the wire, but
    // `decode_dod_sorted` above already read and materialised `n - 1`
    // timestamps, so by the time this runs a block claiming 2^40 events has
    // either failed or really produced 2^40 of them. `events` and `origins`
    // further down are reserved after this vector is filled, so the same
    // argument covers them.
    //
    // An attacker-supplied event count must not size an allocation on its
    // own. Two `Vec::with_capacity(n_events)` sites are load-bearing: this
    // one inside `decode_dod_sorted`, and the one in `probe.rs`, since both
    // size directly from the block's declared count before anything else
    // bounds it. Other such sites downstream inherit that bound already;
    // clamping them again would look protective without adding safety.
    let mut repeats = Vec::with_capacity(n);
    {
        let mut br = BitReader::new(cols.get(ROLE_REPEAT, 0, 0));
        for _ in 0..n {
            repeats.push(br.get_bit()?);
        }
    }
    Ok(repeats)
}

/// Check the group table against the REPEAT stream the block really holds.
///
/// The invariant every reader below leans on: the group row counts sum to
/// exactly the live-event count, so no group's `n_rows` is believed past what
/// the block can hold.
pub(super) fn check_declared_rows(groups: &[GroupInfo], n_live: usize) -> Result<()> {
    // SPEC.md 4.3: the sum of `n_rows` over all groups MUST equal `n_live`.
    // `read_preamble` bounded that sum by `n_events`; here the exact figure
    // is known, so the encoder's invariant is checked exactly, not
    // approximated: this is a validity check, not a capacity clamp. Every
    // group's `n_rows` is trusted downstream of it: `vec![false; g.n_rows]`
    // per group, the `GroupColumns` row split, and five
    // `Vec::with_capacity(n_rows)` calls in `column.rs` reached through
    // `decode_str_column_packed` and `decode_attr_column`. The bitmap is the
    // one where a forged count is fatal, not just over-reserving, because
    // it's scanned: the pages are really touched.
    //
    // `n_live` is itself bounded by real bytes: it counts the REPEAT bits
    // the loop above actually read.
    let declared_rows = groups.iter().try_fold(0usize, |t, g| {
        t.checked_add(g.n_rows)
            .ok_or_else(|| CodecError::Corrupt("group row counts overflow".into()))
    })?;
    if declared_rows != n_live {
        return Err(CodecError::Corrupt(format!(
            "the group table accounts for {declared_rows} rows, the block holds {n_live} \
             live events"
        )));
    }
    Ok(())
}

/// One severity number per live row, from the block's severity table or, for
/// a code the table does not cover, from the escape stream beside it.
pub(super) fn read_severities(
    cols: Columns<'_>,
    n_live: usize,
    sev_table: &[i32],
) -> Result<Vec<i32>> {
    let mut sevs = Vec::with_capacity(n_live);
    {
        let mut br = BitReader::new(cols.get(ROLE_SEV, 0, 0));
        let mut esc = Reader::new(cols.get(ROLE_SEV_ESC, 0, 0));
        for _ in 0..n_live {
            // Valid codes are 0..=6, so 7 is unambiguously the escape: the
            // encoder truncates the table to SEV_TABLE_MAX entries.
            let c = br.get_bits(3)? as u8;
            if c == SEV_ESCAPE {
                sevs.push(esc.svarint()? as i32);
            } else {
                sevs.push(*sev_table.get(c as usize).ok_or_else(|| {
                    CodecError::Corrupt(format!("severity code {c} outside table"))
                })?);
            }
        }
    }
    Ok(sevs)
}

/// The stored body kind of every live row.
pub(super) fn read_kinds(cols: Columns<'_>, n_live: usize) -> Result<Vec<u8>> {
    let mut kinds = Vec::with_capacity(n_live);
    {
        let mut br = BitReader::new(cols.get(ROLE_KIND, 0, 0));
        for _ in 0..n_live {
            kinds.push(br.get_bits(3)? as u8);
        }
    }
    Ok(kinds)
}

/// The block-local template rank of every live row, `u32::MAX` where the row
/// has no template.
///
/// Kept parallel to `kinds`, not to the templated rows alone, so a row's
/// rank is one index away wherever the walk has reached.
pub(super) fn read_ranks(cols: Columns<'_>, kinds: &[u8]) -> Result<Vec<u32>> {
    let mut ranks = Vec::new();
    {
        let mut rr = Reader::new(cols.get(ROLE_TPL, 0, 0));
        for k in kinds {
            if *k == KIND_TEMPLATE || *k == KIND_STACK_TEMPLATE {
                ranks.push(rr.uvarint()? as u32);
            } else {
                ranks.push(u32::MAX);
            }
        }
    }
    Ok(ranks)
}

/// Every live row's trace id and span id, the two parallel to each other.
pub(super) type RowIds = (Vec<Option<[u8; 16]>>, Vec<Option<[u8; 8]>>);

/// Per group: the irregularity bitmap over its rows, and the
/// `(regular, irregular)` split the two attribute columns are sized from.
pub(super) type GroupIrregularity = (Vec<Vec<bool>>, Vec<(usize, usize)>);

/// The trace and span id of every live row, or two empty vectors when nothing
/// is going to ask for them.
///
/// Invariant: each vector is either `n_live` long or empty, so a reader takes
/// `None` from `get` instead of having to know which of the two happened.
pub(super) fn read_ids(cols: Columns<'_>, n_live: usize, want_ids: bool) -> Result<RowIds> {
    let mut traces: Vec<Option<[u8; 16]>> = Vec::new();
    let mut spans: Vec<Option<[u8; 8]>> = Vec::new();
    if want_ids {
        traces.reserve_exact(n_live);
        spans.reserve_exact(n_live);
        // Presence first, so the id columns know how many values they hold.
        let mut present = Vec::with_capacity(n_live);
        let mut br = BitReader::new(cols.get(ROLE_IDPRES, 0, 0));
        let (mut n_t, mut n_s) = (0usize, 0usize);
        for _ in 0..n_live {
            let has_t = br.get_bit()?;
            let has_s = br.get_bit()?;
            n_t += usize::from(has_t);
            n_s += usize::from(has_s);
            present.push((has_t, has_s));
        }
        let tvals: Vec<[u8; 16]> = if n_t > 0 {
            decode_id_column(cols.get(ROLE_TRACEID, 0, 0), n_t)?
        } else {
            Vec::new()
        };
        let svals: Vec<[u8; 8]> = if n_s > 0 {
            decode_id_column(cols.get(ROLE_SPANID, 0, 0), n_s)?
        } else {
            Vec::new()
        };
        let (mut ti, mut si) = (0usize, 0usize);
        for (has_t, has_s) in present {
            traces.push(if has_t {
                let v = *tvals
                    .get(ti)
                    .ok_or_else(|| CodecError::Corrupt("trace id stream exhausted".into()))?;
                ti += 1;
                Some(v)
            } else {
                None
            });
            spans.push(if has_s {
                let v = *svals
                    .get(si)
                    .ok_or_else(|| CodecError::Corrupt("span id stream exhausted".into()))?;
                si += 1;
                Some(v)
            } else {
                None
            });
        }
    }
    Ok((traces, spans))
}

/// The frame-block hash of every live row that carries one.
pub(super) fn read_stack_hashes(cols: Columns<'_>, kinds: &[u8]) -> Result<Vec<u64>> {
    let mut stack_hashes = Vec::new();
    {
        let mut rr = Reader::new(cols.get(ROLE_STACKHASH, 0, 0));
        let n_stack = kinds
            .iter()
            .filter(|k| **k == KIND_STACK_TEMPLATE || **k == KIND_STACK_OVERFLOW)
            .count();
        for _ in 0..n_stack {
            stack_hashes.push(u64::from_le_bytes(rr.array()?));
        }
    }
    Ok(stack_hashes)
}

/// The opaque body bytes of every `KIND_OTHER` row.
pub(super) fn read_other_bodies(cols: Columns<'_>, kinds: &[u8]) -> Result<Vec<Vec<u8>>> {
    let mut others = Vec::new();
    {
        let mut rr = Reader::new(cols.get(ROLE_BODYOTHER, 0, 0));
        let n_other = kinds.iter().filter(|k| **k == KIND_OTHER).count();
        for _ in 0..n_other {
            others.push(rr.bytes()?.to_vec());
        }
    }
    Ok(others)
}

/// The block's context table: the attribute sets whole runs of events
/// share, instead of each carrying a copy.
pub(super) fn read_contexts(cols: Columns<'_>) -> Result<Vec<Vec<(u32, AttrValue)>>> {
    let ctx_table: Vec<Vec<(u32, AttrValue)>> = {
        let bytes = cols.get(ROLE_CTXTBL, 0, 0);
        if bytes.is_empty() {
            Vec::new()
        } else {
            let mut rr = Reader::new(bytes);
            let n = rr.usize_varint()?;
            // A constant cap isn't tight enough: a million contexts is 24
            // MiB of empty vectors, asked for by a block of a few
            // kilobytes. Every context costs at least a length varint and
            // every pair at least a key and a tag, so the derived ceiling
            // `reserve` uses in the preamble applies here unchanged.
            let mut out = reserve(n, rr.remaining());
            for _ in 0..n {
                let cnt = rr.usize_varint()?;
                let mut pairs = reserve(cnt, rr.remaining());
                for _ in 0..cnt {
                    let k = rr.uvarint()? as u32;
                    pairs.push((k, read_tagged_attr(&mut rr)?));
                }
                out.push(pairs);
            }
            out
        }
    };
    Ok(ctx_table)
}

/// Which context each live row belongs to, run-length decoded.
///
/// Invariant: the run lengths are summed and checked against `n_live` before
/// a single entry is expanded, so a forged length is refused, not walked.
pub(super) fn read_context_of(cols: Columns<'_>, n_live: usize) -> Result<Vec<Option<u32>>> {
    let mut ctx_of: Vec<Option<u32>> = Vec::with_capacity(n_live);
    {
        let bytes = cols.get(ROLE_CTX, 0, 0);
        if bytes.is_empty() {
            ctx_of.resize(n_live, None);
        } else {
            // Summed and checked before the expansion, not after: checking
            // `ctx_of.len()` only once every run is pushed would let a run
            // claiming 2^40 entries expand to completion first, turning a
            // handful of wire bytes into billions.
            //
            // Same idiom `decode_id_column` and `column.rs` use for their
            // own run tables: the encoder never emits an empty run, so more runs than events is corrupt on its face.
            let mut rr = Reader::new(bytes);
            let n_runs = rr.usize_varint()?;
            if n_runs > n_live {
                return Err(CodecError::Corrupt(format!(
                    "{n_runs} context runs cannot describe {n_live} events"
                )));
            }
            let mut lens = Vec::with_capacity(n_runs);
            let mut total = 0usize;
            for _ in 0..n_runs {
                let l = rr.usize_varint()?;
                total = total
                    .checked_add(l)
                    .ok_or_else(|| CodecError::Corrupt("context run lengths overflow".into()))?;
                lens.push(l);
            }
            if total != n_live {
                return Err(CodecError::Corrupt(format!(
                    "context runs cover {total} events, expected {n_live}"
                )));
            }
            let mut prev = 0i64;
            for l in lens {
                // Wrapping, not `+=`: an out-of-range context index must
                // come back as the "unknown context" the lookup already
                // refuses, not as an overflow panic.
                prev = prev.wrapping_add(rr.svarint()?);
                // `(prev - 1) as u32`, never `prev as u32 - 1`: the second
                // panics under `overflow-checks` when `prev` is exactly
                // 2^32, since the cast lands on zero and the subtraction
                // goes below it. Subtract one before narrowing, not after.
                let c = if prev <= 0 {
                    None
                } else {
                    Some((prev - 1) as u32)
                };
                for _ in 0..l {
                    ctx_of.push(c);
                }
            }
        }
    }
    Ok(ctx_of)
}

/// Per group: which of its rows carry their own attribute set, and the
/// regular/irregular split the two attribute columns are sized from.
pub(super) fn read_group_irregularity(
    cols: Columns<'_>,
    groups: &[GroupInfo],
) -> Result<GroupIrregularity> {
    // Which rows of each group carry their own attribute set, instead of
    // the group's. Read for every group up front, since every row advances
    // one of the two attribute cursors whether or not it's built.
    let mut g_irreg: Vec<Vec<bool>> = Vec::with_capacity(groups.len());
    let mut g_split: Vec<(usize, usize)> = Vec::with_capacity(groups.len());
    for (gi, g) in groups.iter().enumerate() {
        // Bounded by the `declared_rows == n_live` check above: the group
        // counts sum to a figure the REPEAT bits were really counted from,
        // so this is at most one byte per live event. It's then *scanned*,
        // so an unbounded forged count would be an OOM kill, not a
        // reservation the allocator could quietly grant.
        let mut irreg = vec![false; g.n_rows];
        let bytes = cols.get(ROLE_ATTRIRREG, gi as u32, 0);
        if !bytes.is_empty() {
            let mut br = BitReader::new(bytes);
            for slot in irreg.iter_mut() {
                *slot = br.get_bit()?;
            }
        }
        let n_irregular = irreg.iter().filter(|b| **b).count();
        g_split.push((g.n_rows - n_irregular, n_irregular));
        g_irreg.push(irreg);
    }
    Ok((g_irreg, g_split))
}

/// The block's string dictionary, or an empty one where nothing will index it.
pub(super) fn read_dictionary(cols: Columns<'_>, global: &dyn GlobalSource) -> Result<Vec<String>> {
    // Conditional: the dictionary is a large share of stored bytes, and a
    // walk that renders no string never looks at it. An empty dictionary is
    // correct there, not just cheap: nothing indexes into it, and if
    // anything did, the projection's own assertion would have fired first.
    let sdict = match cols.projection.holds(ROLE_DICT) {
        true => decode_dict(cols.get(ROLE_DICT, 0, 0), global)?,
        false => Vec::new(),
    };
    Ok(sdict)
}

/// Every per-event and per-live stream of one block, decoded once.
///
/// One struct, not twenty locals, because the row walk reads all of them
/// and changes none: once [`Streams::read`] returns, what the block says is
/// fixed and only the walk's own state moves.
pub(super) struct Streams {
    /// Per stored row, REPEATs included.
    pub(super) times: Vec<u64>,
    pub(super) times_sorted: bool,
    pub(super) repeats: Vec<bool>,
    pub(super) obs_delta: RowColumn<i64>,
    /// Per live row: every stored row that is not a REPEAT. Each of these is
    /// `n_live` long, or empty where nothing was going to read it.
    pub(super) sevs: Vec<i32>,
    pub(super) kinds: Vec<u8>,
    pub(super) sev_texts: Vec<String>,
    pub(super) ranks: Vec<u32>,
    pub(super) res_idx: RowColumn<u64>,
    pub(super) scope_idx: RowColumn<u64>,
    pub(super) dropped: RowColumn<u64>,
    pub(super) logflags: RowColumn<u64>,
    pub(super) traces: Vec<Option<[u8; 16]>>,
    pub(super) spans: Vec<Option<[u8; 8]>>,
    /// Bodies stored whole, not as a template and its values, indexed by
    /// the overflow cursor, not by row.
    pub(super) overflow: Vec<String>,
    pub(super) stack_hashes: Vec<u64>,
    pub(super) others: Vec<Vec<u8>>,
    /// Side tables, handed on to [`DecodedBlock`] untouched.
    pub(super) ctx_table: Vec<Vec<(u32, AttrValue)>>,
    pub(super) ctx_of: Vec<Option<u32>>,
    pub(super) resources: Vec<Vec<u8>>,
    pub(super) scopes: Vec<Vec<u8>>,
}

impl Streams {
    /// Decode every stream a row walk will read.
    ///
    /// Invariant: each per-live stream is `n_live` long, or empty where the
    /// projection or `filter` said nobody would look; both `RowColumn` and the
    /// accessor below answer an empty stream without indexing into it.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn read(
        cols: Columns<'_>,
        n: usize,
        ts_base: u64,
        unit_exp: u8,
        obs_unit_exp: u8,
        sev_table: &[i32],
        groups: &[GroupInfo],
        sdict: &[String],
        filter: &RowFilter<'_>,
    ) -> Result<Streams> {
        let (times, times_sorted) = read_times(cols, n, ts_base, unit_exp)?;
        let repeats = read_repeats(cols, n)?;
        let n_live = repeats.iter().filter(|r| !**r).count();
        check_declared_rows(groups, n_live)?;

        let obs_delta = scale_to_nanos(
            decode_int_column(cols.get(ROLE_OBS, 0, 0), n)?,
            obs_unit_exp,
        );

        // Per-live streams.
        let sevs = read_severities(cols, n_live, sev_table)?;
        let kinds = read_kinds(cols, n_live)?;
        // Guarded for correctness, not just savings: the projection drops
        // `ROLE_DICT`, so `sdict` is empty, and this call passes `&sdict`
        // and uses `?`. A severity-text column `encode_str_column` happened
        // to write as `VT_DICT` would return "dict id out of range" and
        // fail the whole query.
        //
        // Nothing a projected walk reads this anyway: severity *text* is a
        // field of a built `Event`, and the projection only fires when no
        // row is built.
        let sev_texts = match cols.projection.holds(ROLE_SEVTEXT) {
            true => decode_str_column(cols.get(ROLE_SEVTEXT, 0, 0), n_live, sdict)?,
            false => Vec::new(),
        };
        let ranks = read_ranks(cols, &kinds)?;

        let res_idx = read_uvarint_rows(cols.get(ROLE_RES, 0, 0), n_live)?;
        let scope_idx = read_uvarint_rows(cols.get(ROLE_SCOPE, 0, 0), n_live)?;
        let dropped = read_uvarint_rows(cols.get(ROLE_DROPPED, 0, 0), n_live)?;
        let logflags = read_uvarint_rows(cols.get(ROLE_FLAGS, 0, 0), n_live)?;

        // Skipped outright for a walk that builds no row and asks about no trace.
        //
        // These two are the largest per-row allocation here (one
        // `Option<[u8; 16]>` and one `Option<[u8; 8]>` per live row), and
        // they have exactly two readers: `keep_meta`, only when
        // `filter.trace_id` is set, and the `Event` fields, only for a row
        // that's built. Neither happens here, so the streams stay empty and
        // the readers take `None` from an empty vector instead of indexing.
        //
        // The bit stream is read either way when they're wanted, since the
        // id columns can't be sized without it.
        let want_ids = filter.materialise_limit != Some(0) || filter.trace_id.is_some();
        let (traces, spans) = read_ids(cols, n_live, want_ids)?;

        let n_over = kinds
            .iter()
            .filter(|k| **k == KIND_OVERFLOW || **k == KIND_STACK_OVERFLOW)
            .count();
        // Same guard, one difference worth naming: this one swallows the
        // error instead of reporting it, so a dictionary-coded overflow
        // column under an empty `sdict` would silently produce empty
        // bodies, not fail. Safe because an overflow body is only ever read
        // to build a row or test a `contains`, and the projection returns
        // everything for either.
        let overflow = match cols.projection.holds(ROLE_OVERFLOW) {
            true => {
                decode_str_column(cols.get(ROLE_OVERFLOW, 0, 0), n_over, sdict).unwrap_or_default()
            }
            false => Vec::new(),
        };
        let stack_hashes = read_stack_hashes(cols, &kinds)?;
        let others = read_other_bodies(cols, &kinds)?;

        // Contexts, and which one each live event belongs to.
        let ctx_table = read_contexts(cols)?;
        let ctx_of = read_context_of(cols, n_live)?;

        let resources = decode_blobs(cols.get(ROLE_RESTBL, 0, 0))?;
        let scopes = decode_blobs(cols.get(ROLE_SCOPETBL, 0, 0))?;

        Ok(Streams {
            times,
            times_sorted,
            repeats,
            obs_delta,
            sevs,
            kinds,
            sev_texts,
            ranks,
            res_idx,
            scope_idx,
            dropped,
            logflags,
            traces,
            spans,
            overflow,
            stack_hashes,
            others,
            ctx_table,
            ctx_of,
            resources,
            scopes,
        })
    }

    // `None` from an empty vector, not a panic from an index, so the two
    // readers don't need to know whether the streams were decoded. Sound
    // because `keep_meta` only consults the trace when `--trace-id` was asked for.
    /// The trace id of live row `i`, or `None` where the stream was skipped.
    #[inline]
    pub(super) fn trace_at(&self, i: usize) -> Option<[u8; 16]> {
        self.traces.get(i).copied().flatten()
    }
}
