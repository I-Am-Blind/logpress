//! What the codec chose against what was available, column by column.

use super::*;
use logpress_codec::block::ColumnStat;

/// Stored size below which zstd's frame overhead dominates the comparison,
/// independent of encoding. The miss rate is reported both above and below
/// this floor.
const COLUMN_SIZE_FLOOR: usize = 1024;

pub(super) fn count_zero_bits(bytes: &[u8], n_bits: usize) -> Result<usize> {
    let mut br = BitReader::new(bytes);
    let mut zeros = 0;
    for _ in 0..n_bits {
        if !br.get_bit()? {
            zeros += 1;
        }
    }
    Ok(zeros)
}

/// What one block's columns have to be read against.
///
/// Every field is needed before any column can be measured: a dict-encoded
/// column cannot be decoded without `sdict`, a per-live stream's row count is
/// `n_live` and not the block's event count, and a group's irregular rows are
/// excluded from its regular columns' row count.
struct BlockContext {
    groups: Vec<GroupInfo>,
    sdict: Vec<String>,
    n_live: usize,
    irregular: BTreeMap<u32, usize>,
}

/// Parse a sealed block's group table, then take a first pass over its
/// columns to recover the block dictionary, the live-row count, and how
/// many rows of each group carry an irregular attribute.
fn scan_block_context(sealed: &SealedBlock, global: &GlobalDict) -> Result<BlockContext> {
    let groups = parse_groups(&sealed.payload)?;
    let n_events = sealed.n_events as usize;

    // sdict decodes dict-encoded columns; n_live is the row count for
    // per-live streams.
    let mut sdict: Vec<String> = Vec::new();
    let mut n_live = n_events;
    let mut irregular: BTreeMap<u32, usize> = BTreeMap::new();
    for (stat, (_, bytes)) in sealed.columns.iter().zip(&sealed.uncompressed) {
        match stat.role {
            ROLE_DICT => sdict = decode_dict(bytes, &global.as_strs())?,
            ROLE_REPEAT => n_live = count_zero_bits(bytes, n_events)?,
            ROLE_ATTRIRREG => {
                let rows = groups
                    .get(stat.group as usize)
                    .map(|g| g.n_rows)
                    .unwrap_or(0);
                let zeros = count_zero_bits(bytes, rows)?;
                irregular.insert(stat.group, rows - zeros);
            }
            _ => {}
        }
    }

    Ok(BlockContext {
        groups,
        sdict,
        n_live,
        irregular,
    })
}

/// One analysed column.
#[derive(Debug, Clone, Serialize)]
pub(super) struct ColumnFinding {
    pub(super) role: String,
    pub(super) group: u32,
    pub(super) index: u32,
    pub(super) rows: usize,
    pub(super) chosen: String,
    pub(super) uncompressed_bytes: usize,
    /// What the block really wrote for this column.
    pub(super) stored_bytes: usize,
    /// The chosen encoding charged for its dictionary entries too.
    pub(super) chosen_selfcontained_bytes: usize,
    /// The cheapest encoding other than the one the selector chose. Excludes
    /// same-tag variants (`dict` vs `dict_global`, or a re-parameterised
    /// nested column): those differ only in dictionary scope, so counting one
    /// as a miss would misattribute the cause.
    pub(super) best: String,
    pub(super) best_bytes: usize,
    /// `stored_bytes - best_bytes` when positive: bytes a different encoding
    /// would have saved, under the accounting most favourable to the
    /// selector's choice.
    pub(super) saving_bytes: usize,
    /// Every candidate measured for this column. `best` is the minimum over
    /// the entries with `same_encoding: false`.
    pub(super) candidates: Vec<CandidateCost>,
}

/// One measured candidate for one column.
#[derive(Debug, Clone, Serialize)]
pub(super) struct CandidateCost {
    pub(super) encoding: String,
    /// zstd of the encoded column, plus zstd of any dictionary entries it alone
    /// would add.
    pub(super) bytes: usize,
    /// True when this is the encoding the selector picked.
    pub(super) same_encoding: bool,
}

/// Aggregate for one `(role, chosen encoding)` group of columns.
#[derive(Debug, Clone, Serialize)]
pub(super) struct KindReport {
    pub(super) role: String,
    pub(super) chosen: String,
    pub(super) columns: usize,
    pub(super) rows: u64,
    pub(super) uncompressed_bytes: u64,
    pub(super) stored_bytes: u64,
    pub(super) chosen_selfcontained_bytes: u64,
    /// Columns where some candidate beat the choice on the self-contained basis.
    pub(super) missed_columns: usize,
    /// Columns where some candidate beat the choice even charging the choice
    /// nothing for its dictionary entries. A strict lower bound.
    pub(super) missed_columns_conservative: usize,
    pub(super) conservative_saving_bytes: u64,
    pub(super) alternatives: Vec<AltReport>,
}

/// What one alternative encoding would have cost, over the columns of a kind
/// where that encoding was viable.
#[derive(Debug, Clone, Serialize)]
pub(super) struct AltReport {
    pub(super) encoding: String,
    /// Columns of this kind the encoding could represent.
    pub(super) viable_columns: usize,
    /// Of those, how many it was strictly smaller on.
    pub(super) better_on: usize,
    /// Its total cost over those columns.
    pub(super) bytes: u64,
    /// The chosen encoding's self-contained cost over those columns.
    pub(super) chosen_bytes_same_columns: u64,
}

/// Roles whose columns are fixed-format streams, not typed columns: there is no
/// selector decision to second-guess, only bytes to attribute.
#[derive(Debug, Clone, Serialize)]
pub(super) struct FixedRoleReport {
    pub(super) role: String,
    pub(super) columns: usize,
    pub(super) uncompressed_bytes: u64,
    pub(super) stored_bytes: u64,
}

#[derive(Default)]
pub(super) struct Analysis {
    pub(super) kinds: BTreeMap<(u8, String), KindAcc>,
    pub(super) fixed: BTreeMap<u8, FixedRoleReport>,
    pub(super) findings: Vec<ColumnFinding>,
    pub(super) blocks_analysed: usize,
    pub(super) columns_analysed: usize,
    pub(super) columns_above_floor: usize,
    pub(super) missed_above_floor: usize,
    pub(super) saving_above_floor: u64,
}

#[derive(Default)]
pub(super) struct KindAcc {
    pub(super) columns: usize,
    pub(super) rows: u64,
    pub(super) uncompressed_bytes: u64,
    pub(super) stored_bytes: u64,
    pub(super) chosen_selfcontained_bytes: u64,
    pub(super) missed_columns: usize,
    pub(super) missed_columns_conservative: usize,
    pub(super) conservative_saving_bytes: u64,
    pub(super) alts: BTreeMap<&'static str, AltAcc>,
}

#[derive(Default)]
pub(super) struct AltAcc {
    pub(super) viable_columns: usize,
    pub(super) better_on: usize,
    pub(super) bytes: u64,
    pub(super) chosen_bytes_same_columns: u64,
}

impl Analysis {
    /// Measure every typed column of one sealed block.
    pub(super) fn add_block(
        &mut self,
        sealed: &SealedBlock,
        global: &GlobalDict,
        level: i32,
        opts: &EncodeOpts,
    ) -> Result<()> {
        if sealed.uncompressed.len() != sealed.columns.len() {
            anyhow::bail!("block sealed without keep_uncompressed; nothing to analyse");
        }
        let ctx = scan_block_context(sealed, global)?;

        for (stat, (_, bytes)) in sealed.columns.iter().zip(&sealed.uncompressed) {
            self.add_column(
                stat,
                bytes,
                &ctx.groups,
                ctx.n_live,
                &ctx.irregular,
                &ctx.sdict,
                global,
                level,
                opts,
            );
        }
        self.blocks_analysed += 1;
        Ok(())
    }

    /// Measure every viable encoding for one typed column against what the
    /// codec chose, and fold the result into this kind's and this column's
    /// accumulators. A column of an untyped or undecodable role is counted
    /// into `self.fixed` instead of measured.
    #[allow(clippy::too_many_arguments)]
    fn add_column(
        &mut self,
        stat: &ColumnStat,
        bytes: &[u8],
        groups: &[GroupInfo],
        n_live: usize,
        irregular: &BTreeMap<u32, usize>,
        sdict: &[String],
        global: &GlobalDict,
        level: i32,
        opts: &EncodeOpts,
    ) {
        // Which rows this column holds, and where its typed payload starts.
        let (rows, offset) = match stat.role {
            ROLE_VAR => (
                groups
                    .get(stat.group as usize)
                    .map(|g| g.n_rows)
                    .unwrap_or(0),
                0,
            ),
            ROLE_SEVTEXT => (n_live, 0),
            ROLE_OVERFLOW => (
                groups
                    .iter()
                    .find(|g| g.gkind == GK_OVERFLOW)
                    .map(|g| g.n_rows)
                    .unwrap_or(0),
                0,
            ),
            // Strip the attr column's one-byte tag before costing; stored_len
            // still counts it, overcharging the chosen encoding by at most
            // one byte, never enough to hide a miss.
            ROLE_ATTR if stat.vtype == VT_ATTR_STR => {
                let rows = groups
                    .get(stat.group as usize)
                    .map(|g| g.n_rows)
                    .unwrap_or(0);
                (rows - irregular.get(&stat.group).copied().unwrap_or(0), 1)
            }
            _ => {
                let e = self
                    .fixed
                    .entry(stat.role)
                    .or_insert_with(|| FixedRoleReport {
                        role: role_name(stat.role).to_string(),
                        columns: 0,
                        uncompressed_bytes: 0,
                        stored_bytes: 0,
                    });
                e.columns += 1;
                e.uncompressed_bytes += stat.raw_len as u64;
                e.stored_bytes += stat.stored_len as u64;
                return;
            }
        };
        if rows == 0 || bytes.len() <= offset {
            return;
        }
        let body = &bytes[offset..];
        let vals = match decode_str_column(body, rows, sdict) {
            Ok(v) => v,
            // A column the advisor cannot read is a column it must not
            // advise on. Count its bytes and move on instead of guessing.
            Err(_) => {
                let e = self
                    .fixed
                    .entry(stat.role)
                    .or_insert_with(|| FixedRoleReport {
                        role: format!("{} (undecodable)", role_name(stat.role)),
                        columns: 0,
                        uncompressed_bytes: 0,
                        stored_bytes: 0,
                    });
                e.columns += 1;
                e.uncompressed_bytes += stat.raw_len as u64;
                e.stored_bytes += stat.stored_len as u64;
                return;
            }
        };
        let refs: Vec<&str> = vals.iter().map(|s| s.as_str()).collect();
        let chosen_tag = body.first().copied().unwrap_or(u8::MAX);

        let cands = candidates(&refs, global, opts);
        let mut costs: Vec<(&'static str, u8, usize)> = Vec::with_capacity(cands.len());
        for c in &cands {
            if !c.round_trips(&refs, global) {
                continue;
            }
            costs.push((c.name, c.tag, c.cost(level)));
        }
        if costs.is_empty() {
            return;
        }

        // Charge the chosen encoding on the same self-contained basis as every
        // alternative; dict_global is a variant of dict, so take the cheaper
        // of the two.
        let chosen_self = costs
            .iter()
            .filter(|(_, tag, _)| *tag == chosen_tag)
            .map(|(_, _, c)| *c)
            .min()
            .unwrap_or(stat.stored_len);
        // Same-tag variants (e.g. dict_global vs dict) are excluded here;
        // those surface in the per-kind alternatives below instead. Skip
        // columns with no other viable candidate.
        let Some((best_name, _, best_cost)) = costs
            .iter()
            .copied()
            .filter(|(_, tag, _)| *tag != chosen_tag)
            .min_by_key(|(name, _, c)| (*c, *name))
        else {
            return;
        };

        let key = (stat.role, vtype_name(chosen_tag).to_string());
        let acc = self.kinds.entry(key).or_default();
        acc.columns += 1;
        acc.rows += rows as u64;
        acc.uncompressed_bytes += stat.raw_len as u64;
        acc.stored_bytes += stat.stored_len as u64;
        acc.chosen_selfcontained_bytes += chosen_self as u64;
        if best_cost < chosen_self {
            acc.missed_columns += 1;
        }
        // Conservative: beat the choice even when the choice pays nothing
        // for the dictionary entries it pushed into the shared column.
        if best_cost < stat.stored_len {
            acc.missed_columns_conservative += 1;
            acc.conservative_saving_bytes += (stat.stored_len - best_cost) as u64;
            if stat.stored_len >= COLUMN_SIZE_FLOOR {
                self.missed_above_floor += 1;
                self.saving_above_floor += (stat.stored_len - best_cost) as u64;
            }
        }
        if stat.stored_len >= COLUMN_SIZE_FLOOR {
            self.columns_above_floor += 1;
        }
        for (name, tag, cost) in &costs {
            if *tag == chosen_tag && *name == vtype_name(chosen_tag) {
                continue;
            }
            let a = acc.alts.entry(name).or_default();
            a.viable_columns += 1;
            a.bytes += *cost as u64;
            a.chosen_bytes_same_columns += chosen_self as u64;
            if *cost < chosen_self {
                a.better_on += 1;
            }
        }

        self.columns_analysed += 1;
        self.findings.push(ColumnFinding {
            role: role_name(stat.role).to_string(),
            group: stat.group,
            index: stat.index,
            rows,
            chosen: vtype_name(chosen_tag).to_string(),
            uncompressed_bytes: stat.raw_len,
            stored_bytes: stat.stored_len,
            chosen_selfcontained_bytes: chosen_self,
            best: best_name.to_string(),
            best_bytes: best_cost,
            saving_bytes: stat.stored_len.saturating_sub(best_cost),
            candidates: costs
                .iter()
                .map(|(name, tag, c)| CandidateCost {
                    encoding: (*name).to_string(),
                    bytes: *c,
                    same_encoding: *tag == chosen_tag,
                })
                .collect(),
        });
    }

    pub(super) fn finish(self, top: usize) -> EncodingReport {
        let mut kinds: Vec<KindReport> = self
            .kinds
            .into_iter()
            .map(|((role, chosen), acc)| {
                let mut alternatives: Vec<AltReport> = acc
                    .alts
                    .into_iter()
                    .map(|(name, a)| AltReport {
                        encoding: name.to_string(),
                        viable_columns: a.viable_columns,
                        better_on: a.better_on,
                        bytes: a.bytes,
                        chosen_bytes_same_columns: a.chosen_bytes_same_columns,
                    })
                    .collect();
                alternatives.sort_by_key(|a| a.bytes as i64 - a.chosen_bytes_same_columns as i64);
                KindReport {
                    role: role_name(role).to_string(),
                    chosen,
                    columns: acc.columns,
                    rows: acc.rows,
                    uncompressed_bytes: acc.uncompressed_bytes,
                    stored_bytes: acc.stored_bytes,
                    chosen_selfcontained_bytes: acc.chosen_selfcontained_bytes,
                    missed_columns: acc.missed_columns,
                    missed_columns_conservative: acc.missed_columns_conservative,
                    conservative_saving_bytes: acc.conservative_saving_bytes,
                    alternatives,
                }
            })
            .collect();
        kinds.sort_by_key(|k| std::cmp::Reverse(k.stored_bytes));

        let mut findings = self.findings;
        findings.sort_by_key(|f| std::cmp::Reverse(f.saving_bytes));
        if top > 0 {
            findings.truncate(top);
        }

        let mut fixed: Vec<FixedRoleReport> = self.fixed.into_values().collect();
        fixed.sort_by_key(|f| std::cmp::Reverse(f.stored_bytes));

        EncodingReport {
            blocks_analysed: self.blocks_analysed,
            columns_analysed: self.columns_analysed,
            column_size_floor: COLUMN_SIZE_FLOOR,
            columns_above_floor: self.columns_above_floor,
            missed_columns_conservative_above_floor: self.missed_above_floor,
            conservative_saving_bytes_above_floor: self.saving_above_floor,
            missed_columns: kinds.iter().map(|k| k.missed_columns).sum(),
            missed_columns_conservative: kinds.iter().map(|k| k.missed_columns_conservative).sum(),
            conservative_saving_bytes: kinds.iter().map(|k| k.conservative_saving_bytes).sum(),
            analysed_stored_bytes: kinds.iter().map(|k| k.stored_bytes).sum(),
            kinds,
            fixed_roles: fixed,
            columns: findings,
        }
    }
}
