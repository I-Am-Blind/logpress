//! Declared anomalies: what the application said about itself.

use super::*;

/// One declared-anomaly record, as the block scan read it off the attributes.
///
/// `docs/ANOMALY-ATTRIBUTES.md` is the contract and this is its read side. The
/// class, the name and the typed payload are attributes; the body is never
/// looked at, because the body is what a person reads and the attributes are
/// the data.
#[derive(Debug, Clone)]
pub struct Declared {
    pub at_nanos: u64,
    pub service: u32,
    /// The request this was declared inside, where there was one. A checkpoint
    /// with no trace id belongs to no request and can be sequenced against
    /// nothing, so it is counted and dropped.
    pub trace: Option<u64>,
    /// The declared name, which is what history is keyed on.
    pub name: String,
    pub what: DeclaredKind,
}

/// Which of the three declared classes a record carries.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DeclaredKind {
    /// A fact the code asserts about itself, and whether it held this time.
    /// Both outcomes arrive, which is what gives a violation a denominator.
    Invariant { held: bool },
    /// A named point on one request's path.
    Checkpoint,
    /// A number with no fixed threshold, to be compared against its own past.
    Baseline { value: f64 },
}

/// What one scan found declared, for the report's own summary.
#[derive(Debug, Default, Clone)]
pub struct DeclaredSeen {
    pub records: u64,
    /// Records under `logpress.anomaly.*` whose class this build does not know.
    pub unknown_class: u64,
    /// Declared records a block handed over that fall outside the scanned
    /// range. A block is pruned by its span, not row by row.
    pub outside_the_range: u64,
    /// Checkpoint records with no trace id, which belong to no request.
    pub checkpoints_with_no_trace: u64,
    pub invariants: usize,
    pub invariant_occurrences: u64,
    pub invariant_violations: u64,
    pub checkpoints: usize,
    pub checkpoint_requests: usize,
    pub requests_that_stopped_early: u64,
    pub baseline_series: usize,
    pub baseline_readings: u64,
}

/// One invariant's window, counted as the scan goes.
#[derive(Default, Debug)]
pub(super) struct Asserted {
    pub(super) occurrences: u64,
    pub(super) violations: u64,
    /// When it first did not hold, and the request it did not hold in. The
    /// card is dated from there so it names the start of the trouble, and the
    /// trace lets the incident join put it beside anything else that request
    /// produced.
    pub(super) first_violation: Option<(u64, Option<u64>)>,
}

/// One request's checkpoints, before they are put in order.
#[derive(Debug)]
pub(super) struct Reached {
    pub(super) service: u32,
    /// `(timestamp, interned checkpoint name)`, as the blocks gave them up.
    pub(super) steps: Vec<(u64, u32)>,
}

/// What is known about one checkpoint once every request has been read.
#[derive(Default)]
pub(super) struct Fork {
    /// Requests that reached this checkpoint.
    pub(super) peers: u64,
    /// How often each checkpoint followed this one directly. Which of them is
    /// the step a request should have gone on to.
    pub(super) next: BTreeMap<u32, u64>,
    /// Requests that reached this checkpoint and never reached [`Fork::next`]'s
    /// most travelled entry, filled in on the second pass.
    pub(super) missing: u64,
    /// The latest of those, for the card's time and its trace.
    pub(super) last: Option<(u64, u64)>,
}

/// The three declared detectors, accumulating over one block scan.
///
/// Grouped as the scan goes and finished at the end, for the same reason
/// the path detector is: a request's checkpoints can straddle a block
/// boundary, so no request is complete until the last block has been read.
///
/// Invariants are folded into counters on the way past, not kept: a store
/// can hold one record per invariant check per request, and a detector that
/// keeps them all uses memory in proportion to the traffic, where what a
/// violation rate needs is two numbers per name.
#[derive(Debug)]
pub struct DeclaredScan {
    /// The range the block scan covers, which is the window plus its training
    /// history. A block is pruned by its own time span, not row by row, so a
    /// block that overlaps the range hands over rows that fall outside it,
    /// and every one of them has to be dropped here.
    pub(super) scanned: (u64, u64),
    /// The narrower range being reported on.
    pub(super) window: (u64, u64),
    pub(super) invariants: BTreeMap<(u32, String), Asserted>,
    /// Checkpoint names interned to dense ids, so a request's sequence is the
    /// `Vec<u32>` [`fingerprint::canonical`] already knows how to collapse.
    pub(super) checkpoint_names: Vec<String>,
    pub(super) checkpoint_ids: BTreeMap<String, u32>,
    pub(super) requests: BTreeMap<u64, Reached>,
    pub(super) values: Vec<Reading>,
    pub(super) seen: DeclaredSeen,
}

impl Default for DeclaredScan {
    fn default() -> Self {
        DeclaredScan {
            scanned: (0, u64::MAX),
            window: (0, u64::MAX),
            invariants: BTreeMap::new(),
            checkpoint_names: Vec::new(),
            checkpoint_ids: BTreeMap::new(),
            requests: BTreeMap::new(),
            values: Vec::new(),
            seen: DeclaredSeen::default(),
        }
    }
}

impl DeclaredScan {
    /// `scanned` is the range the blocks were read over and `window` the range
    /// being reported on. Both are needed and they are not the same: a band
    /// wants every reading in the training history, and a violation count
    /// wants only the window, because a rate over eight weeks of training is a
    /// rate nobody asked about.
    pub fn new(scanned: (u64, u64), window: (u64, u64)) -> Self {
        DeclaredScan {
            scanned,
            window,
            ..Default::default()
        }
    }

    /// Take one declared record.
    pub fn observe(&mut self, service_name: &str, d: Declared) {
        if d.at_nanos < self.scanned.0 || d.at_nanos > self.scanned.1 {
            self.seen.outside_the_range += 1;
            return;
        }
        self.seen.records += 1;
        let in_window = d.at_nanos >= self.window.0 && d.at_nanos <= self.window.1;
        match d.what {
            DeclaredKind::Baseline { value } => {
                // Service-prefixed because a baseline is keyed by signal name
                // alone, and two services declaring `cart.items` are two
                // signals whose values must not train one band.
                self.values.push(Reading {
                    at_nanos: d.at_nanos,
                    service: d.service,
                    series: format!("{service_name} {}", d.name),
                    value,
                });
            }
            DeclaredKind::Invariant { held } => {
                if !in_window {
                    return;
                }
                let a = self.invariants.entry((d.service, d.name)).or_default();
                a.occurrences += 1;
                if !held {
                    a.violations += 1;
                    if a.first_violation.is_none() {
                        a.first_violation = Some((d.at_nanos, d.trace));
                    }
                }
            }
            DeclaredKind::Checkpoint => {
                if !in_window {
                    return;
                }
                let Some(trace) = d.trace else {
                    self.seen.checkpoints_with_no_trace += 1;
                    return;
                };
                let id = match self.checkpoint_ids.get(&d.name) {
                    Some(id) => *id,
                    None => {
                        let id = self.checkpoint_names.len() as u32;
                        self.checkpoint_names.push(d.name.clone());
                        self.checkpoint_ids.insert(d.name, id);
                        id
                    }
                };
                self.requests
                    .entry(trace)
                    .or_insert_with(|| Reached {
                        service: d.service,
                        steps: Vec::new(),
                    })
                    .steps
                    .push((d.at_nanos, id));
            }
        }
    }

    /// A record under the reserved prefix whose class this build does not know.
    ///
    /// Counted, not ignored silently. The contract reserves
    /// `logpress.anomaly.` and requires a detector to skip what it does not
    /// recognise, so a class added later is not a breaking change, but a
    /// reader still wants to know a newer producer is writing something
    /// this build cannot read.
    pub fn skip_unknown_class(&mut self) {
        self.seen.records += 1;
        self.seen.unknown_class += 1;
    }

    pub fn records(&self) -> u64 {
        self.seen.records
    }

    /// Finish all three detectors and say what was there.
    pub fn findings(
        mut self,
        base: &mut Baseline,
        names: &mut BTreeMap<u64, String>,
        report_min: u32,
        out: &mut Vec<Finding>,
    ) -> DeclaredSeen {
        self.invariant_findings(names, out);
        self.checkpoint_findings(names, out);

        let series: BTreeSet<&str> = self.values.iter().map(|r| r.series.as_str()).collect();
        self.seen.baseline_series = series.len();
        self.seen.baseline_readings = self.values.len() as u64;
        value_detector(&self.values, Class::Baselines, base, names, report_min, out);
        self.seen
    }

    /// One finding per invariant that did not hold, carrying its denominator.
    ///
    /// A violation is the strongest evidence in this module and it is still not
    /// a page: a service can assert something that fails a thousand times a day
    /// and be working as designed. So the finding says how often the invariant
    /// was checked as well as how often it failed, and the ranker decides.
    fn invariant_findings(&mut self, names: &mut BTreeMap<u64, String>, out: &mut Vec<Finding>) {
        self.seen.invariants = self
            .invariants
            .keys()
            .map(|(_, name)| name.as_str())
            .collect::<BTreeSet<_>>()
            .len();
        for ((service, name), a) in &self.invariants {
            self.seen.invariant_occurrences += a.occurrences;
            self.seen.invariant_violations += a.violations;
            let Some((at_nanos, trace)) = a.first_violation else {
                continue;
            };
            let subject = subject_of(&format!("invariant {name}"));
            names.insert(subject, format!("the invariant {name}"));
            out.push(Finding {
                at_nanos,
                kind: Class::Invariants.kind(),
                service: *service,
                subject,
                route: ANY_ROUTE,
                trace,
                evidence: Evidence::Invariant {
                    name: name.clone(),
                    violations: a.violations,
                    occurrences: a.occurrences,
                },
            });
        }
    }

    /// One finding per checkpoint some requests reached and others stopped at.
    ///
    /// A request's checkpoints are the records sharing its trace id in
    /// timestamp order, and a request that stopped early is one missing a
    /// checkpoint its peers have. Read literally that needs a rule for who
    /// counts as a peer, and every rule that names a share ("most requests
    /// reach this") is a threshold somebody has to defend.
    ///
    /// This needs no threshold: split the requests that reached a
    /// checkpoint into those that declared something afterwards and those
    /// that did not. Where both sets are non-empty the requests are their
    /// own control, the same checkpoint and the same code, and some went
    /// on. The missing checkpoint is the one the peers went on to most
    /// often, and the denominator is a count of requests, not an estimate.
    fn checkpoint_findings(&mut self, names: &mut BTreeMap<u64, String>, out: &mut Vec<Finding>) {
        self.seen.checkpoints = self.checkpoint_names.len();
        self.seen.checkpoint_requests = self.requests.len();

        // Each request reduced to what both passes need: which checkpoints it
        // reached, when it ended and which request it was.
        let mut reached: Vec<(u32, u64, u64, BTreeSet<u32>)> =
            Vec::with_capacity(self.requests.len());
        let mut forks: BTreeMap<(u32, u32), Fork> = BTreeMap::new();
        for (trace, r) in &mut self.requests {
            // In timestamp order, not storage order: stable, so two
            // checkpoints on one nanosecond keep the only order they have.
            r.steps.sort_by_key(|(at, _)| *at);
            // Adjacent repeats collapsed: a checkpoint inside a retry loop is
            // one point on the path however many times it fires. Order only
            // decides what a request should go on to; reaching one is a
            // question about the set, which looping can't change.
            let steps: Vec<Step> = r.steps.iter().map(|(_, id)| Step::new(*id)).collect();
            let path = fingerprint::canonical(&steps, Canon::Runs);
            if path.is_empty() {
                continue;
            }
            for pair in path.windows(2) {
                *forks
                    .entry((r.service, pair[0]))
                    .or_default()
                    .next
                    .entry(pair[1])
                    .or_insert(0) += 1;
            }
            let seen: BTreeSet<u32> = path.iter().copied().collect();
            for id in &seen {
                forks.entry((r.service, *id)).or_default().peers += 1;
            }
            let ended = r.steps.last().map(|(at, _)| *at).unwrap_or(0);
            reached.push((r.service, ended, *trace, seen));
        }

        // The step each checkpoint is normally followed by. Ties break to
        // the lowest id (first-seen order), so one scan reports the same
        // checkpoint every run.
        let expected: BTreeMap<(u32, u32), u32> = forks
            .iter()
            .filter_map(|(key, f)| {
                let (&next, _) = f
                    .next
                    .iter()
                    .max_by_key(|(id, taken)| (**taken, std::cmp::Reverse(**id)))?;
                Some((*key, next))
            })
            .collect();

        // Who is missing what: a request that reached a checkpoint and
        // never reached the step its peers went on to is the contract's
        // request that stopped early, whatever else it did.
        for (service, ended, trace, seen) in &reached {
            for at in seen {
                let Some(next) = expected.get(&(*service, *at)) else {
                    continue;
                };
                if seen.contains(next) {
                    continue;
                }
                let f = forks.entry((*service, *at)).or_default();
                f.missing += 1;
                if f.last.is_none_or(|(prev, _)| *ended >= prev) {
                    f.last = Some((*ended, *trace));
                }
            }
        }

        for ((service, at), f) in &forks {
            if f.missing == 0 || f.missing == f.peers {
                continue;
            }
            let Some(next) = expected.get(&(*service, *at)) else {
                continue;
            };
            let after = self.checkpoint_names[*at as usize].clone();
            let never = self.checkpoint_names[*next as usize].clone();
            let subject = subject_of(&format!("checkpoint {never}"));
            names.insert(subject, format!("the checkpoint {never}"));
            let (at_nanos, trace) = f.last.unwrap_or((0, 0));
            self.seen.requests_that_stopped_early += f.missing;
            out.push(Finding {
                at_nanos,
                kind: Class::Checkpoints.kind(),
                service: *service,
                subject,
                route: ANY_ROUTE,
                trace: Some(trace),
                evidence: Evidence::Missing {
                    checkpoint: never,
                    after,
                    peers: f.peers,
                    missing: f.missing,
                },
            });
        }
    }
}
