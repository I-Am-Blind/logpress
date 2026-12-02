//! Comparing two windows template by template, and deciding which of
//! the differences is worth calling a change.

use super::*;

/// What to compare, and how strict to be about calling a change real.
#[derive(Debug, Clone)]
pub(super) struct DiffOpts<'a> {
    /// Window A, the baseline.
    pub(super) baseline: Window,
    /// Window B, the one being asked about.
    pub(super) current: Window,
    /// Only blocks carrying this service. Block-granular, unlike
    /// `logpress query --service`, which filters row by row: a block here is
    /// taken whole, rows of every other service in it included.
    pub(super) service: Option<&'a str>,
    /// False-discovery rate the Benjamini-Hochberg step controls.
    pub(super) alpha: f64,
    /// Templates with at most this many rows across both windows get the exact
    /// two-sided binomial test; above it the normal approximation is used.
    pub(super) exact_max: u64,
    /// Report every tested template, not only the ones that cleared the
    /// threshold.
    pub(super) all: bool,
    /// Rows to show per section.
    pub(super) limit: usize,
}

/// How a template's rate moved between the two windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Change {
    /// First seen anywhere in this store inside window B. The registry says so,
    /// not window A.
    New,
    /// In B, not in A, but the store had seen it before B began.
    Returned,
    /// In A, not in B.
    Gone,
    /// In both, at a different rate.
    Shifted,
    /// In both, at a rate the test cannot distinguish.
    Steady,
}

/// Which test produced a row's p-value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Method {
    /// Every term of the two-sided binomial, summed.
    Exact,
    /// Normal approximation with a continuity correction.
    Normal,
}

/// One template's change, with every number the verdict rests on.
#[derive(Debug, Clone, Serialize)]
pub(super) struct DiffRow {
    /// Every template id that renders to this text. Usually one; more when the
    /// miner has split a message shape into several templates, which is why
    /// they are counted together. Empty for the rows no template covers.
    pub(super) template_ids: Vec<u32>,
    pub(super) template: String,
    pub(super) change: Change,
    /// Rows in window A, and in window B.
    pub(super) a: u64,
    pub(super) b: u64,
    pub(super) rate_a: f64,
    pub(super) rate_b: f64,
    /// Rows in B beyond what A's rate predicts for B's span. Negative is a drop.
    pub(super) delta: f64,
    /// `rate_b / rate_a - 1`. `None` when A's rate is zero and the ratio is not
    /// a number.
    pub(super) relative: Option<f64>,
    /// The null hypothesis's share of the combined time that is window B, which
    /// is the binomial's success probability.
    pub(super) p_null: f64,
    pub(super) z: f64,
    pub(super) p_value: f64,
    pub(super) method: Method,
    pub(super) significant: bool,
    /// The earliest this message was seen anywhere in the store, from the
    /// registry -- over every id in `template_ids`. `None` for a template with
    /// no registry row, and for the untemplated rows, which are not a template.
    pub(super) first_seen: Option<String>,
    pub(super) first_seen_ns: Option<u64>,
}

/// The test, named, with every parameter it used.
#[derive(Debug, Clone, Serialize)]
pub(super) struct TestReport {
    pub(super) name: String,
    /// Templates tested. This is the number the multiplicity correction
    /// divides the budget across.
    pub(super) tests: usize,
    pub(super) alpha: f64,
    pub(super) multiplicity: String,
    /// The p-value a row has to be at or below, after the correction. Zero when
    /// nothing cleared it.
    pub(super) p_threshold: f64,
    pub(super) exact_max: u64,
    pub(super) significant: usize,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct DiffReport {
    pub(super) baseline: Coverage,
    pub(super) current: Coverage,
    /// Blocks both windows selected, and therefore counted twice. Anything but
    /// zero means the windows are not separated by a block boundary.
    pub(super) blocks_in_both: u64,
    pub(super) service: Option<String>,
    pub(super) test: TestReport,
    pub(super) new: Vec<DiffRow>,
    pub(super) returned: Vec<DiffRow>,
    pub(super) gone: Vec<DiffRow>,
    pub(super) shifted: Vec<DiffRow>,
    /// In both windows, at a rate the test cannot tell apart. Empty unless
    /// `--all` asked for it.
    pub(super) steady: Vec<DiffRow>,
    /// Rows each section left out because of `--limit`.
    pub(super) truncated: BTreeMap<String, usize>,
    pub(super) stats: MetaStats,
}

/// Both windows' counts from one walk of the day files.
///
/// Both at once, not one window at a time: opening a day file costs more
/// than reading its summary rows, so a second pass would double the fixed
/// cost, and a block in both windows could not be noticed at all.
pub(super) struct TwoWindows {
    pub(super) baseline: WindowAcc,
    pub(super) current: WindowAcc,
    pub(super) blocks_in_both: u64,
    pub(super) stats: MetaStats,
}

/// The rows a diff prints, by verdict.
#[derive(Default)]
pub(super) struct Sections {
    pub(super) new: Vec<DiffRow>,
    pub(super) returned: Vec<DiffRow>,
    pub(super) gone: Vec<DiffRow>,
    pub(super) shifted: Vec<DiffRow>,
    pub(super) steady: Vec<DiffRow>,
    pub(super) truncated: BTreeMap<String, usize>,
}

impl Sections {
    /// Split rows by verdict, biggest mover first, at most `limit` of each.
    fn split(mut rows: Vec<DiffRow>, limit: usize) -> Sections {
        // Biggest mover first, because the question is always "what changed
        // most". The p-value only says the change is real, not that it matters.
        rows.sort_by(|x, y| {
            y.delta
                .abs()
                .total_cmp(&x.delta.abs())
                .then(x.p_value.total_cmp(&y.p_value))
                .then(x.template.cmp(&y.template))
        });
        let mut by_change: BTreeMap<Change, Vec<DiffRow>> = BTreeMap::new();
        for row in rows {
            by_change.entry(row.change).or_default().push(row);
        }
        let mut out = Sections::default();
        let mut take = |change: Change, name: &str| -> Vec<DiffRow> {
            let mut rows = by_change.remove(&change).unwrap_or_default();
            if rows.len() > limit {
                out.truncated.insert(name.to_string(), rows.len() - limit);
                rows.truncate(limit);
            }
            rows
        };
        let (new, returned) = (take(Change::New, "new"), take(Change::Returned, "returned"));
        let (gone, shifted) = (take(Change::Gone, "gone"), take(Change::Shifted, "shifted"));
        let steady = take(Change::Steady, "steady");
        Sections {
            new,
            returned,
            gone,
            shifted,
            steady,
            ..out
        }
    }
}

/// Decide which rows moved, and by how much of the budget.
///
/// Returns the p-value a row had to be at or below to be called, which is what
/// a report has to print for the verdicts above it to mean anything.
pub(super) fn settle_verdicts(rows: &mut [DiffRow], alpha: f64) -> f64 {
    let threshold = bh_threshold(rows.iter().map(|r| r.p_value), alpha);
    for row in rows.iter_mut() {
        row.significant = row.p_value <= threshold;
        // "Shifted" is a claim the test has to back. A template in both windows
        // whose p-value did not clear moved by an amount this data cannot
        // separate from chance, and saying so is the answer.
        if row.change == Change::Shifted && !row.significant {
            row.change = Change::Steady;
        }
    }
    threshold
}

impl Summaries {
    /// Compare two windows, template by template.
    pub(super) fn diff(&self, opts: &DiffOpts<'_>) -> Result<DiffReport> {
        let started = Instant::now();
        let counted = self.count_two_windows(opts)?;
        let baseline = counted.baseline.coverage(opts.baseline);
        let current = counted.current.coverage(opts.current);
        let (seconds_a, seconds_b) = (baseline.seconds(), current.seconds());

        let shapes: BTreeSet<Shape> = counted
            .baseline
            .counts
            .keys()
            .chain(counted.current.counts.keys())
            .copied()
            .collect();
        let first_seen = self.first_seen_of(&shapes)?;
        let mut rows: Vec<DiffRow> = Vec::new();
        for (template, group) in self.group_by_text(&shapes, &first_seen)? {
            let (a, b) = group.counts(&counted.baseline.counts, &counted.current.counts);
            let test = rate_test(a, b, seconds_a, seconds_b, opts.exact_max);
            rows.push(DiffRow {
                template_ids: group.ids,
                template,
                change: classify(a, b, group.first_seen, opts.current.since),
                a,
                b,
                rate_a: sig6(rate(a, seconds_a)),
                rate_b: sig6(rate(b, seconds_b)),
                delta: sig6(b as f64 - a as f64 * ratio(seconds_b, seconds_a)),
                relative: relative_change(a, seconds_a, b, seconds_b),
                p_null: test.p_null,
                z: round3(test.z),
                p_value: test.p_value,
                method: test.method,
                significant: false,
                first_seen: group.first_seen.map(format_time),
                first_seen_ns: group.first_seen,
            });
        }

        let tests = rows.len();
        let threshold = settle_verdicts(&mut rows, opts.alpha);
        let significant = rows.iter().filter(|r| r.significant).count();
        if !opts.all {
            rows.retain(|r| r.significant);
        }
        let sections = Sections::split(rows, opts.limit);

        let mut stats = counted.stats;
        stats.elapsed_ms = round3(logpress_util::time::ms_since(started));
        Ok(DiffReport {
            baseline,
            current,
            blocks_in_both: counted.blocks_in_both,
            service: opts.service.map(str::to_string),
            test: TestReport {
                name: "two-sided conditional binomial (two-sample Poisson rate)".to_string(),
                tests,
                alpha: opts.alpha,
                multiplicity: "benjamini-hochberg".to_string(),
                p_threshold: threshold,
                exact_max: opts.exact_max,
                significant,
            },
            new: sections.new,
            returned: sections.returned,
            gone: sections.gone,
            shifted: sections.shifted,
            steady: sections.steady,
            truncated: sections.truncated,
            stats,
        })
    }

    /// Count both windows in one pass over the day files.
    fn count_two_windows(&self, opts: &DiffOpts<'_>) -> Result<TwoWindows> {
        let mut out = TwoWindows {
            baseline: WindowAcc::default(),
            current: WindowAcc::default(),
            blocks_in_both: 0,
            stats: MetaStats::default(),
        };
        // One SQL predicate covering both windows, so a block is selected once
        // and then placed.
        let span = Window {
            since: opts.baseline.since.min(opts.current.since),
            until: opts.baseline.until.max(opts.current.until),
        };
        for stamp in self.days_up_to(span.until) {
            let day = self.store.day_summaries(stamp)?;
            out.stats.day_files_opened += 1;
            for head in day.blocks(span.since, span.until, opts.service)? {
                let in_baseline = head.overlaps(opts.baseline.since, opts.baseline.until);
                let in_current = head.overlaps(opts.current.since, opts.current.until);
                if !in_baseline && !in_current {
                    continue;
                }
                if in_baseline && in_current {
                    out.blocks_in_both += 1;
                }
                out.stats.blocks_counted += 1;
                out.stats.bytes_not_read += head.stored_bytes;
                if in_baseline {
                    out.baseline.add_block(&head);
                }
                if in_current {
                    out.current.add_block(&head);
                }
                for (shape, n) in shapes(&day, head.id)? {
                    if in_baseline {
                        out.baseline.add(shape, n);
                    }
                    if in_current {
                        out.current.add(shape, n);
                    }
                }
            }
        }
        Ok(out)
    }

    /// The line a shape renders to, with the codec's mask markers made
    /// readable -- exactly what `--group-by template` labels a group with,
    /// so the two can be compared.
    ///
    /// Calls [`crate::scan::template_label`] instead of restating its three
    /// branches: two copies of that logic could disagree on a lost
    /// `templates` row. Only the lookup stays split, since `summary` loads
    /// no miner and reads the table it already has open.
    fn label(&self, shape: Shape) -> Result<String> {
        let id = match shape {
            Shape::Untemplated => return Ok("(not templated)".to_string()),
            Shape::Template(id) => id,
        };
        let text = self.store.template_text(id)?;
        Ok(crate::scan::template_label(id, text.as_deref()))
    }

    /// Group the shapes a pair of windows holds by the text they render to.
    ///
    /// The miner splits one message shape into several templates when its slot
    /// values differ in token count, so two ids can print the same line.
    /// `--group-by template` adds their counts together and so does this, for
    /// two reasons: a diff has to be comparable with a scan, and a split that
    /// happened between the two windows would otherwise read as one template
    /// gone and another arrived when nothing changed at all.
    fn group_by_text(
        &self,
        shapes: &BTreeSet<Shape>,
        first_seen: &BTreeMap<Shape, u64>,
    ) -> Result<BTreeMap<String, Group>> {
        let mut out: BTreeMap<String, Group> = BTreeMap::new();
        for shape in shapes {
            let group = out.entry(self.label(*shape)?).or_default();
            if let Shape::Template(id) = shape {
                group.ids.push(*id);
            }
            group.shapes.push(*shape);
            if let Some(ts) = first_seen.get(shape) {
                group.first_seen = Some(group.first_seen.map_or(*ts, |seen| seen.min(*ts)));
            }
        }
        Ok(out)
    }

    /// When each shape was first seen anywhere in this store.
    fn first_seen_of(&self, shapes: &BTreeSet<Shape>) -> Result<BTreeMap<Shape, u64>> {
        let mut out = BTreeMap::new();
        for shape in shapes {
            let Shape::Template(id) = shape else { continue };
            if let Some(row) = self.store.template_registry(*id)? {
                out.insert(*shape, row.first_seen_ns);
            }
        }
        Ok(out)
    }
}

/// The templates that render to one line of text.
#[derive(Default)]
pub(super) struct Group {
    pub(super) ids: Vec<u32>,
    pub(super) shapes: Vec<Shape>,
    /// The earliest sighting of any of them.
    pub(super) first_seen: Option<u64>,
}

impl Group {
    /// This group's rows in each window.
    fn counts(&self, a: &BTreeMap<Shape, u64>, b: &BTreeMap<Shape, u64>) -> (u64, u64) {
        let sum = |counts: &BTreeMap<Shape, u64>| -> u64 {
            self.shapes.iter().filter_map(|s| counts.get(s)).sum()
        };
        (sum(a), sum(b))
    }
}

/// Rows per shape in one block, repeats included.
///
/// Two plain calls, not a struct: `day.block_templates` and
/// `day.untemplated_rows` are methods on `logpress_store::DaySummaries`,
/// which owns its connection through `prepare_cached` instead of a
/// borrowed `rusqlite::Statement`. Nothing here needs a connection of its
/// own.
fn shapes(day: &DaySummaries, block_id: i64) -> Result<Vec<(Shape, u64)>> {
    let mut out = Vec::new();
    for (template_id, n) in day.block_templates(block_id)? {
        out.push((Shape::Template(template_id), n));
    }
    let untemplated = day.untemplated_rows(block_id)?;
    if untemplated > 0 {
        out.push((Shape::Untemplated, untemplated));
    }
    Ok(out)
}

/// Which of the five things happened to a template.
///
/// "New" is a claim about the store's whole history, which is what the registry
/// is for. A template absent from window A but older than window B is a
/// different thing and is reported as one: it came back.
pub(super) fn classify(a: u64, b: u64, first_seen: Option<u64>, current_since: u64) -> Change {
    if b == 0 {
        return Change::Gone;
    }
    // `first_seen` is the earliest event in the earliest block that carried the
    // template, so it is at or before the template's real first appearance.
    // A template is only called new when even that lower bound falls inside B.
    if first_seen.is_some_and(|ts| ts >= current_since) {
        return Change::New;
    }
    if a == 0 {
        Change::Returned
    } else {
        Change::Shifted
    }
}
