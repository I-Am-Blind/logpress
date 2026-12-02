//! The read path: which blocks a query has to open, and which it can skip.
//!
//! Everything here is about not reading a payload. A payload is megabytes
//! and every piece of evidence that can rule it out is a few bytes, so the
//! scan is two passes over the index before it fetches anything, and each
//! predicate costs nothing when the query does not set it. The types a
//! caller fills in ([`BlockScan`]) and the tally of what each predicate
//! saved ([`Pruned`]) are here with it, because a prune nobody can measure
//! is a prune nobody can trust.

use super::{MetaIndex, Store};
use anyhow::Result;
use logpress_codec::bigram::BigramMap;
use logpress_codec::bloom::Bloom;
use logpress_codec::token::{NeedleTokens, TokenFilter};
use logpress_util::time::day_start_nanos;
use rusqlite::params;

/// One stored block, as the read path sees it.
///
/// Only what the scan actually reads. `ts_min`/`ts_max` are already applied
/// by the SQL predicate, and the two bloom filters are ~1 KiB and ~4 KiB of
/// BLOB each: selecting them on every query would allocate and drop ~5 KiB
/// per block for nothing, so [`Store::scan_blocks_for_trace`] reads the
/// trace-id filter only when there is a `--trace-id` to test against it.
#[derive(Debug)]
pub struct BlockRow {
    pub id: i64,
    /// The `YYYYMMDD` file this came out of. Carried because a block's stack
    /// frames are in that file and nowhere else, so a reader resolving them on
    /// demand has to know which one to ask.
    pub day: u32,
    pub payload: Vec<u8>,
}

/// Does a block's `services` column name this service?
///
/// The column is a comma-joined, sorted, deduplicated list written at
/// seal. This is a *block-level* test, coarser than
/// `logpress query --service`, which re-tests every row it builds: a block
/// is admitted whole, including the rows in it belonging to other
/// services. Both `query` and the summary commands prune with this, so
/// both see the same blocks; what they do with the rows inside differs,
/// and that difference is documented where it is applied, not here.
pub(crate) fn block_names_service(services: &str, want: &str) -> bool {
    services.split(',').any(|s| s == want)
}

/// One stored block as the index describes it, with no payload attached.
///
/// Everything pass one of a scan already reads plus the four numbers that
/// identify the block without opening it. Ids are `AUTOINCREMENT` and so
/// are never reused inside a day file, but a day file deleted by retention
/// and later written again starts at 1, so identity is the id *and* the
/// shape of the block it names. A reader that caches an answer per block
/// keys on exactly this.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockHead {
    pub id: i64,
    /// The `YYYYMMDD` file this row came out of.
    pub day: u32,
    pub ts_min: u64,
    pub ts_max: u64,
    pub n_events: u64,
    pub stored_bytes: u64,
}

impl BlockHead {
    /// Whether every row this block holds lies inside `[since, until]`.
    ///
    /// The question the result cache turns on. A block the window contains
    /// whole contributes the same rows and the same counts to every query that
    /// covers it, whatever its edges are, so its answer can be stored once and
    /// reused by a window that has since moved. A block the window cuts cannot:
    /// its answer depends on where the cut fell.
    pub fn inside(&self, since: u64, until: u64) -> bool {
        self.ts_min >= since && self.ts_max <= until
    }

    /// Whether any row this block holds can lie inside `[since, until]`.
    ///
    /// The twin of [`BlockHead::inside`], and the weaker of the two: a block
    /// the window merely touches still holds rows the window asked for. It is
    /// the same test `BLOCK_OVERLAPS` makes in SQL, for a caller that has
    /// already selected over a wider span and is placing each block into one
    /// window or the other.
    pub fn overlaps(&self, since: u64, until: u64) -> bool {
        self.ts_max >= since && self.ts_min <= until
    }
}

/// What a scan is looking for, so a block can be ruled out before its payload
/// is read.
///
/// Every field beyond the time range is optional and costs nothing when unset:
/// the trace-id filter is only selected when there is an id to test it against,
/// and severity is only consulted when the store's metadata index is current.
#[derive(Debug, Default, Clone, Copy)]
pub struct BlockScan<'a> {
    pub ts_min: u64,
    pub ts_max: u64,
    /// Only blocks whose trace-id filter admits this id.
    pub trace_id: Option<&'a [u8]>,
    /// Only blocks carrying this service.
    pub service: Option<&'a str>,
    /// Only blocks holding a row at this OTel severity number or above.
    pub min_severity: Option<i32>,
    /// Only blocks whose byte-pair map admits this `--contains` needle.
    ///
    /// Resolved by the caller, never from the environment here: the A/B switch
    /// that turns this off leaves the field `None`, which is the same shape
    /// `--trace-id` and `--min-severity` already have and keeps the decision
    /// out of the loop below.
    pub contains: Option<&'a str>,
    /// Only blocks whose token filter admits every UUID and hex id of this
    /// `--contains` needle. A needle with none of those prunes nothing here.
    ///
    /// Resolved by the caller, as [`BlockScan::contains`] is, so its A/B switch
    /// turns it off by leaving it `None`.
    pub tokens: Option<&'a str>,
    /// Only blocks whose n-gram filter admits this `--contains` needle.
    pub ngrams: Option<&'a str>,
    pub newest_first: bool,
}

/// Blocks a scan skipped, by the evidence that skipped it.
///
/// Split by cause because they are three different claims about a query, and a
/// single total cannot tell an operator which index is earning its keep.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Pruned {
    pub by_trace_bloom: u64,
    pub by_service: u64,
    pub by_severity: u64,
    /// Skipped because the block's byte-pair map cannot hold the `--contains`
    /// needle. Distinct from `blocks_pruned_contains`, which is the payload
    /// walk in `block_may_contain`: this one never reads the payload at all.
    pub by_bigram: u64,
    /// Skipped because the block's token filter lacks a UUID or hex id of the
    /// `--contains` needle. Tested after the byte-pair map, so a block both
    /// rule out is counted in `by_bigram`.
    pub by_token: u64,
    /// Skipped because the block's n-gram filter lacks an n-gram of the
    /// `--contains` needle.
    pub by_ngram: u64,
}

impl Store {
    /// Every block overlapping `[ts_min, ts_max]`, oldest first, skipping any
    /// the scan can rule out before its payload is read. Returns what was
    /// skipped, by the evidence that skipped it.
    ///
    /// The callback returns false to stop the scan, which is how a `limit`
    /// avoids reading blocks it will never show. Payloads are handed over
    /// one at a time, not collected, because a day of them does not fit in
    /// memory.
    ///
    /// Two passes: a payload is megabytes and everything a block can be
    /// ruled out on is a few bytes, so the first pass selects the evidence
    /// and the second fetches payloads only for what survives. Selecting
    /// both at once would read every payload off disk to then throw most
    /// of them away.
    ///
    /// Each predicate is consulted only when it is set, so a scan with none
    /// still reads one row and one payload per block.
    pub fn scan_blocks(
        &self,
        scan: &BlockScan<'_>,
        mut f: impl FnMut(BlockRow) -> Result<bool>,
    ) -> Result<Pruned> {
        self.scan_blocks_lazy(scan, |head, payload| {
            f(BlockRow {
                id: head.id,
                day: head.day,
                payload: payload()?,
            })
        })
    }

    /// [`Store::scan_blocks`], with the payload left unread until the caller
    /// asks for it.
    ///
    /// The same two passes, and the same order. What changes is who decides
    /// whether pass two runs: the callback is handed the index row first and a
    /// closure that fetches the megabytes behind it, so a caller that can
    /// answer from the index alone never pays for the payload. That is the
    /// whole mechanism behind the result cache: a cached block is identified
    /// from [`BlockHead`] and its payload is never read.
    pub fn scan_blocks_lazy(
        &self,
        scan: &BlockScan<'_>,
        mut f: impl FnMut(&BlockHead, &mut dyn FnMut() -> Result<Vec<u8>>) -> Result<bool>,
    ) -> Result<Pruned> {
        let window = super::window::SqlWindow::new(scan.ts_min, scan.ts_max);
        let (lo, hi) = (window.lo(), window.hi());
        let mut pruned = Pruned::default();

        // Both of these live in derived tables this store may not have. Pruning
        // on tables with holes in them would drop matching lines and still
        // report success, so an unindexed store simply does not get either
        // predicate. One `meta_index` read answers for both.
        let indexed = matches!(self.meta_index()?, MetaIndex::Current);
        let by_severity = scan.min_severity.filter(|_| indexed);
        let by_bigram = scan.contains.filter(|_| indexed);
        let by_token = usable_tokens(scan.tokens.filter(|_| indexed));

        // Newest-first orders on ts_max, which is the symmetric choice to
        // ts_min for oldest-first: the block most likely to hold the newest
        // event is the one whose newest event is newest.
        let (order, day_order): (&str, fn(&mut Vec<u32>)) = if scan.newest_first {
            ("ORDER BY ts_max DESC", |d| d.reverse())
        } else {
            ("ORDER BY ts_min", |_| {})
        };
        let mut stamps = self.day_stamps()?;
        day_order(&mut stamps);

        for stamp in stamps {
            let conn = self.open_day_readonly(stamp)?;

            // Pass one: the evidence only. The trace-id filter is a few KiB per
            // block, so it is selected only when there is an id to test it
            // against.
            let mut survivors: Vec<BlockHead> = Vec::new();
            {
                let mut cols = vec![
                    "id",
                    "services",
                    "ts_min",
                    "ts_max",
                    "n_events",
                    "stored_bytes",
                ];
                let bloom_col = scan.trace_id.map(|_| {
                    cols.push("traceid_bloom");
                    cols.len() - 1
                });
                let severity_col = by_severity.map(|_| {
                    cols.push("(SELECT max_severity FROM block_meta WHERE block_id = id)");
                    cols.len() - 1
                });
                // 8 KiB a block, so it is selected only when there is a needle
                // to test it against: the same rule `traceid_bloom` follows
                // one line up, and for the same reason. The token filter too.
                let bigram_col = by_bigram.map(|_| {
                    cols.push("(SELECT map FROM block_bigrams WHERE block_id = id)");
                    cols.len() - 1
                });
                let token_col = by_token.as_ref().map(|_| {
                    cols.push("(SELECT filter FROM block_tokens WHERE block_id = id)");
                    cols.len() - 1
                });
                let mut q = conn.prepare(&format!(
                    "SELECT {} FROM blocks WHERE {} {order}",
                    cols.join(", "),
                    super::window::BLOCK_OVERLAPS
                ))?;
                let mut rows = q.query(params![lo, hi])?;
                while let Some(r) = rows.next()? {
                    let services: String = r.get(1)?;
                    if let Some(want) = scan.service {
                        if !block_names_service(&services, want) {
                            pruned.by_service += 1;
                            continue;
                        }
                    }
                    if let (Some(min), Some(c)) = (by_severity, severity_col) {
                        // A block with no `block_meta` row in an indexed store
                        // should not exist; keeping it is the sound answer if
                        // one does, for the same reason a corrupt bloom keeps
                        // its block.
                        if r.get::<_, Option<i64>>(c)?
                            .is_some_and(|max| (max as i32) < min)
                        {
                            pruned.by_severity += 1;
                            continue;
                        }
                    }
                    if let (Some(needle), Some(c)) = (by_bigram, bigram_col) {
                        if !bigram_keeps(r.get(c)?, needle) {
                            pruned.by_bigram += 1;
                            continue;
                        }
                    }
                    if let (Some(needle), Some(c)) = (by_token.as_ref(), token_col) {
                        if !token_keeps(r.get(c)?, needle) {
                            pruned.by_token += 1;
                            continue;
                        }
                    }
                    if let (Some(want), Some(c)) = (scan.trace_id, bloom_col) {
                        let raw: Vec<u8> = r.get(c)?;
                        // A filter that will not decode is not evidence of
                        // absence. Keeping the block is the only sound answer:
                        // a bloom may never produce a false negative, and a
                        // corrupt one that silently pruned would drop log lines
                        // from a result that still reported success.
                        let keep = match Bloom::decode(&raw) {
                            Ok(b) => b.contains(want),
                            Err(_) => true,
                        };
                        if !keep {
                            pruned.by_trace_bloom += 1;
                            continue;
                        }
                    }
                    survivors.push(BlockHead {
                        id: r.get(0)?,
                        day: stamp,
                        ts_min: r.get::<_, i64>(2)? as u64,
                        ts_max: r.get::<_, i64>(3)? as u64,
                        n_events: r.get::<_, i64>(4)? as u64,
                        stored_bytes: r.get::<_, i64>(5)? as u64,
                    });
                }
            }

            // Pass two: payloads, and only for the survivors the callback asks
            // to read. `prepare_cached` because the statement is reused once
            // per surviving block and re-preparing it is the only cost a lazy
            // fetch would otherwise add.
            for head in survivors {
                let mut payload = || -> Result<Vec<u8>> {
                    let mut q = conn.prepare_cached("SELECT payload FROM blocks WHERE id = ?1")?;
                    Ok(q.query_row(params![head.id], |r| r.get(0))?)
                };
                if !f(&head, &mut payload)? {
                    return Ok(pruned);
                }
            }
        }
        Ok(pruned)
    }

    /// [`Store::scan_blocks`] for the trace-id filter alone, reporting how many
    /// blocks it skipped.
    pub fn scan_blocks_for_trace(
        &self,
        ts_min: u64,
        ts_max: u64,
        trace_id: Option<&[u8]>,
        newest_first: bool,
        f: impl FnMut(BlockRow) -> Result<bool>,
    ) -> Result<u64> {
        let scan = BlockScan {
            ts_min,
            ts_max,
            trace_id,
            newest_first,
            ..Default::default()
        };
        Ok(self.scan_blocks(&scan, f)?.by_trace_bloom)
    }

    /// Blocks whose time range overlaps `[since, until]`, counted without
    /// reading one.
    ///
    /// `blocks_ts` indexes `(ts_min, ts_max)`, so this is answered from the
    /// index and never touches the megabytes of payload hanging off each row.
    /// It counts the same set [`Store::scan_blocks`] starts from, before the
    /// service filter and the trace-id bloom prune it further: an upper bound
    /// on what a scan will read, the safe direction for a caller deciding
    /// whether to refuse the query.
    pub fn count_blocks_in_range(&self, since: u64, until: u64) -> Result<u64> {
        Ok(self.count_blocks_in_ranges(&[(since, until)])?[0])
    }

    /// [`Store::count_blocks_in_range`] for several ranges at once, in one pass
    /// over the day files.
    ///
    /// One pass because the cost here is the day files and not the counting: a
    /// store holds one per day and the count itself is an index range scan
    /// touching a page or two. [`Store::counter_cut`] asks about as many as
    /// five ranges, and asking separately would open every day file five times.
    ///
    /// `open_day_bare`, for the reason
    /// [`Store::rollup_folded_every_block`] states at length: `open_day_readonly`
    /// applies the query path's pragmas (a cache size and an mmap window) to
    /// every connection it makes, and a guard that reads one integer out of
    /// an index needs neither.
    pub fn count_blocks_in_ranges(&self, ranges: &[(u64, u64)]) -> Result<Vec<u64>> {
        let mut totals = vec![0u64; ranges.len()];
        let Some(newest) = ranges.iter().map(|(_, until)| *until).max() else {
            return Ok(totals);
        };
        for stamp in self.day_stamps()? {
            // A block lives in the day file its FIRST event falls in, so every
            // block in this file has `ts_min` at or after the day begins. A day
            // beginning after the last nanosecond anyone asked about therefore
            // holds nothing that overlaps, and does not need opening. Only the
            // upper edge is provable this way: a block can carry events past
            // midnight, so an earlier day file can still reach into the range.
            if day_start_nanos(stamp) > newest {
                continue;
            }
            let conn = self.open_day_bare(stamp)?;
            let mut q = conn.prepare(&format!(
                "SELECT count(*) FROM blocks WHERE {}",
                super::window::BLOCK_OVERLAPS
            ))?;
            for (i, (since, until)) in ranges.iter().enumerate() {
                let w = super::window::SqlWindow::new(*since, *until);
                totals[i] += q.query_row(rusqlite::params_from_iter(w.params()), |r| {
                    r.get::<_, i64>(0)
                })? as u64;
            }
        }
        Ok(totals)
    }

    /// Oldest and newest event timestamps held, or `None` if the store is empty.
    ///
    /// Used to explain an empty result: "nothing in the last 24 hours" and
    /// "nothing at all" look identical otherwise, and the first is usually a
    /// mis-set window, not missing data.
    pub fn time_span(&self) -> Result<Option<(u64, u64)>> {
        let mut span: Option<(u64, u64)> = None;
        for stamp in self.day_stamps()? {
            let conn = self.open_day_readonly(stamp)?;
            let row: Option<(i64, i64)> = conn
                .query_row("SELECT min(ts_min), max(ts_max) FROM blocks", [], |r| {
                    Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, Option<i64>>(1)?))
                })
                .ok()
                .and_then(|(a, b)| Some((a?, b?)));
            if let Some((lo, hi)) = row {
                let (lo, hi) = (lo as u64, hi as u64);
                span = Some(match span {
                    Some((a, b)) => (a.min(lo), b.max(hi)),
                    None => (lo, hi),
                });
            }
        }
        Ok(span)
    }
}

/// Whether a block's byte-pair map, `raw` as selected from the index, leaves
/// it in a scan for `needle`.
///
/// A map that is absent or will not decode is not evidence of absence, exactly
/// as a corrupt bloom is not: both keep the block. A block written before the
/// table existed has no row there, and `meta_index` is supposed to have ruled
/// that out already; keeping it is the sound answer if one slips through.
fn bigram_keeps(raw: Option<Vec<u8>>, needle: &str) -> bool {
    raw.is_none_or(|raw| {
        BigramMap::decode(&raw)
            .map(|m| m.may_contain(needle))
            .unwrap_or(true)
    })
}

/// [`bigram_keeps`] for the token filter, and for the same reasons.
fn token_keeps(raw: Option<Vec<u8>>, needle: &NeedleTokens) -> bool {
    raw.is_none_or(|raw| {
        TokenFilter::decode(&raw)
            .map(|f| f.may_contain(needle))
            .unwrap_or(true)
    })
}

/// The tokens of a `--contains` needle the token filter can prune with, or
/// `None` when it has none.
fn usable_tokens(needle: Option<&str>) -> Option<NeedleTokens> {
    needle.map(NeedleTokens::of).filter(|t| !t.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::*;
    use crate::*;
    use logpress_codec::block::ZDicts;
    use logpress_codec::drain::Miner;
    use logpress_codec::keys::KeyDict;
    use logpress_config::Storage;

    /// A needle no block can hold costs no payload read.
    #[test]
    fn a_needle_no_block_holds_is_pruned_from_the_index() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        write_text_corpus(&mut st, 3);

        let look = |needle: &str| {
            let scan = BlockScan {
                ts_min: 0,
                ts_max: u64::MAX,
                contains: Some(needle),
                ..Default::default()
            };
            let mut seen = 0;
            let pruned = st
                .scan_blocks(&scan, |_| {
                    seen += 1;
                    Ok(true)
                })
                .unwrap();
            (pruned.by_bigram, seen)
        };

        for needle in ["zzzz-not-here", "qqqqqq", "ZZQXJ"] {
            assert_eq!(
                look(needle),
                (3, 0),
                "{needle:?} should have opened nothing"
            );
        }
        // ...and a needle that is there opens every block, including one that
        // exists only across the join between a literal and a value.
        for needle in ["flushed by", "node-042", "node-0", "1 in 4"] {
            assert_eq!(look(needle), (0, 3), "{needle:?} is in every block");
        }
    }

    /// Runs a scan, returning what it pruned and the ids it handed over.
    fn ids_scanned(st: &Store, scan: &BlockScan<'_>) -> (Pruned, Vec<i64>) {
        let mut ids = Vec::new();
        let pruned = st
            .scan_blocks(scan, |row| {
                ids.push(row.id);
                Ok(true)
            })
            .unwrap();
        (pruned, ids)
    }

    /// A UUID or hex id one block holds rules every other block out from the
    /// index, and the block left is the one the corpus wrote it into.
    #[test]
    fn a_needle_uuid_rules_out_every_block_without_it() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        write_id_corpus(&mut st, 4);
        let (_, all) = ids_scanned(
            &st,
            &BlockScan {
                ts_min: 0,
                ts_max: u64::MAX,
                ..Default::default()
            },
        );
        assert_eq!(all.len(), 4);

        // Row 17 of the third block written: 0x11 is 17.
        let uuid = corpus_uuid(2, 17);
        for needle in [
            uuid.clone(),
            format!("/shipments/{uuid} 200"),
            uuid.to_ascii_uppercase(),
            " req=ab00020011 ".to_string(),
        ] {
            let (pruned, ids) = ids_scanned(
                &st,
                &BlockScan {
                    ts_min: 0,
                    ts_max: u64::MAX,
                    tokens: Some(&needle),
                    ..Default::default()
                },
            );
            assert_eq!(pruned.by_token, 3, "{needle:?}");
            assert_eq!(ids, vec![all[2]], "{needle:?}");
        }

        // A needle with no usable token, and one whose hex run touches its
        // edge, prune nothing.
        for needle in ["/shipments/", "req=ab00020011"] {
            let (pruned, ids) = ids_scanned(
                &st,
                &BlockScan {
                    ts_min: 0,
                    ts_max: u64::MAX,
                    tokens: Some(needle),
                    ..Default::default()
                },
            );
            assert_eq!((pruned.by_token, ids.len()), (0, 4), "{needle:?}");
        }
    }

    /// The token filter is held to the same gate as the byte-pair map.
    #[test]
    fn an_unindexed_store_does_not_prune_on_the_token_filter() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        write_id_corpus(&mut st, 2);
        strip_metadata(&mut st);
        let needle = corpus_uuid(9, 9);
        let (pruned, ids) = ids_scanned(
            &st,
            &BlockScan {
                ts_min: 0,
                ts_max: u64::MAX,
                tokens: Some(&needle),
                ..Default::default()
            },
        );
        assert_eq!((pruned.by_token, ids.len()), (0, 2));
    }

    /// A store whose derived tables have holes must not prune on them, exactly
    /// as it must not prune on severity. A missing map is not evidence.
    #[test]
    fn an_unindexed_store_does_not_prune_on_the_byte_pair_map() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        write_text_corpus(&mut st, 2);
        strip_metadata(&mut st);

        let scan = BlockScan {
            ts_min: 0,
            ts_max: u64::MAX,
            contains: Some("zzzz-not-here"),
            ..Default::default()
        };
        let mut seen = 0;
        let pruned = st
            .scan_blocks(&scan, |_| {
                seen += 1;
                Ok(true)
            })
            .unwrap();
        assert_eq!(
            pruned.by_bigram, 0,
            "an unindexed store must not prune on the map"
        );
        assert_eq!(seen, 2, "and must hand over every block");
    }

    /// The saving the two-pass scan exists for: a block ruled out by service
    /// must never have had its payload read.
    #[test]
    fn a_service_filtered_block_is_skipped_before_its_payload_is_read() {
        use logpress_codec::block::{BlockBuilder, BlockConfig};
        use logpress_codec::column::GlobalDict;
        use logpress_codec::event::{Body, Event};

        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let mut miner = Miner::default();
        let mut keys = KeyDict::new();
        let base = 1_700_000_000_000_000_000u64;
        let mut written: Vec<Vec<u8>> = Vec::new();
        for (i, service) in ["api", "worker", "cron"].iter().enumerate() {
            let mut b = BlockBuilder::new(BlockConfig::default());
            b.intern_resource(format!("service.name={service}").as_bytes(), service);
            b.intern_scope(b"scope");
            for j in 0..50u64 {
                let ts = base + (i as u64) * 60_000_000_000 + j * 1_000_000;
                b.push(
                    &Event {
                        time_unix_nano: ts,
                        observed_time_unix_nano: ts,
                        severity_number: 9,
                        body: Body::Text(format!("{service} handled job {j} without incident")),
                        ..Default::default()
                    },
                    &mut miner,
                    &mut keys,
                )
                .unwrap();
            }
            let dicts = ZDicts::default();
            let global = GlobalDict::default();
            let sealed = b.seal(&dicts, &global).unwrap();
            st.write_block(&sealed).unwrap();
            written.push(sealed.payload);
        }

        let scan = BlockScan {
            ts_min: 0,
            ts_max: u64::MAX,
            service: Some("worker"),
            ..Default::default()
        };
        let mut handed = Vec::new();
        let pruned = st
            .scan_blocks(&scan, |row| {
                handed.push(row.payload);
                Ok(true)
            })
            .unwrap();
        assert_eq!(
            pruned.by_service, 2,
            "two of three blocks are another service's"
        );
        // The payload itself, not just the block's service list: this is the
        // byte-for-byte claim that the one block read is the one block
        // wanted.
        assert_eq!(
            handed,
            vec![written[1].clone()],
            "only the matching payload is read"
        );
    }

    /// Severity is the predicate the metadata unlocks: ruling a block out
    /// without decompressing a byte of it.
    #[test]
    fn a_block_with_nothing_severe_enough_is_skipped_on_its_metadata() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        write_corpus(&mut st, 1, 2);

        let scan = BlockScan {
            ts_min: 0,
            ts_max: u64::MAX,
            min_severity: Some(21), // FATAL; the corpus has nothing above ERROR
            ..Default::default()
        };
        let mut seen = 0;
        let pruned = st
            .scan_blocks(&scan, |_| {
                seen += 1;
                Ok(true)
            })
            .unwrap();
        assert_eq!(seen, 0, "no block holds a FATAL, so none should be read");
        assert_eq!(pruned.by_severity, 2);

        // And the predicate must not rule out a block that does qualify.
        let scan = BlockScan {
            min_severity: Some(17),
            ..scan
        };
        let mut seen = 0;
        st.scan_blocks(&scan, |_| {
            seen += 1;
            Ok(true)
        })
        .unwrap();
        assert_eq!(seen, 2, "both blocks hold an ERROR");
    }
}
