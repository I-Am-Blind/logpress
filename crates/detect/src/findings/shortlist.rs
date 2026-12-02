//! Candidate findings in, the short ranked list out: suppression,
//! deduplication, incident grouping, change stamping and ranking, in that
//! order.

use super::*;
use std::collections::{HashMap, HashSet};

/// Everything [`reduce`] reads.
#[derive(Debug)]
pub struct Inputs<'a> {
    pub findings: &'a [Finding],
    pub changes: &'a [Change],
    pub suppressions: &'a Suppressions,
}

/// Turn a pile of candidate findings into the short ranked list.
///
/// Pure: same inputs, same output, no clock read and no file touched. The
/// findings may arrive in any order; they are sorted here.
pub fn reduce(cfg: &Config, inputs: Inputs<'_>) -> Reduced {
    let mut out = Reduced::default();
    if inputs.findings.is_empty() {
        return out;
    }

    let mut kept: Vec<&Finding> = Vec::with_capacity(inputs.findings.len());
    for f in inputs.findings {
        if inputs.suppressions.covers(f.service, f.subject, f.at_nanos) {
            out.suppressed += 1;
        } else {
            kept.push(f);
        }
    }
    // Stable by time, then by the dedup key, so two findings on one nanosecond
    // land in the same order on every run.
    kept.sort_by_key(|f| (f.at_nanos, f.service, f.subject, f.kind));

    let members = deduplicate(cfg, &kept, &mut out.deduplicated);
    out.churn = churn_rates(&kept);
    let churn: HashMap<u32, f64> = out.churn.iter().copied().collect();

    let mut changes: Vec<&Change> = inputs.changes.iter().collect();
    changes.sort_by_key(|c| c.at_nanos);

    let mut cards: Vec<Card> = group(cfg, members)
        .into_iter()
        .map(|members| build_card(cfg, members, &changes, &churn))
        .collect();

    // Highest score first; ties broken by time and then by the lead member, so
    // the order is total and does not depend on how a hash map iterated.
    cards.sort_by(|a, b| {
        b.rank
            .score
            .total_cmp(&a.rank.score)
            .then(a.first_at_nanos.cmp(&b.first_at_nanos))
            .then(a.lead().service.cmp(&b.lead().service))
            .then(a.lead().subject.cmp(&b.lead().subject))
    });
    out.produced = cards.len();
    cards.truncate(cfg.max_cards);
    out.cards = cards;
    out
}

/// Fold repeats of one `(kind, service, subject)` inside the dedup window.
///
/// A finding further from the last one than the window starts a new member,
/// so a subject that misbehaves every morning is one member per morning,
/// not one member forever.
pub(super) fn deduplicate(cfg: &Config, findings: &[&Finding], folded: &mut usize) -> Vec<Member> {
    let mut open: HashMap<(&'static str, u32, u64), usize> = HashMap::new();
    let mut members: Vec<Member> = Vec::new();
    for f in findings {
        let key = (f.kind, f.service, f.subject);
        if let Some(&i) = open.get(&key) {
            if f.at_nanos - members[i].last_at_nanos <= cfg.dedup_window_nanos {
                let m = &mut members[i];
                m.occurrences += 1;
                m.last_at_nanos = f.at_nanos;
                if f.evidence.strength() > m.evidence.strength() {
                    m.evidence = f.evidence.clone();
                }
                if let Some(t) = f.trace {
                    if m.traces.len() < MAX_TRACES_TRACKED && !m.traces.contains(&t) {
                        m.traces.push(t);
                    }
                }
                *folded += 1;
                continue;
            }
        }
        open.insert(key, members.len());
        members.push(Member {
            kind: f.kind,
            service: f.service,
            subject: f.subject,
            route: f.route,
            occurrences: 1,
            first_at_nanos: f.at_nanos,
            last_at_nanos: f.at_nanos,
            evidence: f.evidence.clone(),
            traces: f.trace.into_iter().collect(),
        });
    }
    members
}

/// Distinct subjects an hour, per service.
///
/// The churn signal, measured from the pile itself, not taken on trust: a
/// service that keeps producing findings about subjects it has never
/// produced findings about before is a service whose novelty tells nobody
/// anything.
pub(super) fn churn_rates(findings: &[&Finding]) -> Vec<(u32, f64)> {
    let mut spans: HashMap<u32, (u64, u64, HashSet<u64>)> = HashMap::new();
    for f in findings {
        let e = spans
            .entry(f.service)
            .or_insert((f.at_nanos, f.at_nanos, HashSet::new()));
        e.0 = e.0.min(f.at_nanos);
        e.1 = e.1.max(f.at_nanos);
        e.2.insert(f.subject);
    }
    let mut out: Vec<(u32, f64)> = spans
        .into_iter()
        .map(|(service, (from, to, subjects))| {
            // A pile shorter than an hour is still charged a full hour: two
            // subjects in one minute is not 120 an hour, and extrapolating
            // would let a short pile silence a service.
            let hours = ((to - from) as f64 / HOUR_NANOS as f64).max(1.0);
            (service, subjects.len() as f64 / hours)
        })
        .collect();
    out.sort_by_key(|&(service, _)| service);
    out
}

/// Join members into incidents.
///
/// Two members join when they are close in time and share a trace, a
/// service or a route. Closeness is measured against the incident's last
/// member, not its first, so a rolling outage stays one incident; a gap
/// longer than the window ends it, or one busy service would become one
/// card that never closes.
///
/// A scan over the incidents still open, quadratic in the worst case: every
/// member in its own service, all inside one window.
pub(super) fn group(cfg: &Config, members: Vec<Member>) -> Vec<Vec<Member>> {
    let mut done: Vec<Vec<Member>> = Vec::new();
    let mut open: Vec<Vec<Member>> = Vec::new();
    let mut last_at: Vec<u64> = Vec::new();

    let mut by_time = members;
    by_time.sort_by_key(|m| (m.first_at_nanos, m.service, m.subject));

    for m in by_time {
        let mut i = 0;
        while i < open.len() {
            if last_at[i] + cfg.incident_window_nanos < m.first_at_nanos {
                done.push(open.swap_remove(i));
                last_at.swap_remove(i);
            } else {
                i += 1;
            }
        }
        let joins: Vec<usize> = (0..open.len())
            .filter(|&i| open[i].iter().any(|o| shares(o, &m)))
            .collect();
        match joins.split_first() {
            None => {
                last_at.push(m.last_at_nanos);
                open.push(vec![m]);
            }
            Some((&first, rest)) => {
                // A member can link two incidents that had nothing in common
                // until it arrived, so they become one.
                for &other in rest.iter().rev() {
                    let merged = open.swap_remove(other);
                    let at = last_at.swap_remove(other);
                    open[first].extend(merged);
                    last_at[first] = last_at[first].max(at);
                }
                last_at[first] = last_at[first].max(m.last_at_nanos);
                open[first].push(m);
            }
        }
    }
    done.extend(open);
    done
}

pub(super) fn shares(a: &Member, b: &Member) -> bool {
    a.service == b.service
        || (a.route != ANY_ROUTE && a.route == b.route)
        || a.traces.iter().any(|t| b.traces.contains(t))
}

pub(super) fn build_card(
    cfg: &Config,
    mut members: Vec<Member>,
    changes: &[&Change],
    churn: &HashMap<u32, f64>,
) -> Card {
    members.sort_by(|a, b| {
        b.evidence
            .strength()
            .total_cmp(&a.evidence.strength())
            .then(b.occurrences.cmp(&a.occurrences))
            .then(a.service.cmp(&b.service))
            .then(a.subject.cmp(&b.subject))
    });

    let first_at_nanos = members.iter().map(|m| m.first_at_nanos).min().unwrap_or(0);
    let last_at_nanos = members.iter().map(|m| m.last_at_nanos).max().unwrap_or(0);
    let occurrences = members.iter().map(|m| m.occurrences).sum();
    let mut services: Vec<u32> = members.iter().map(|m| m.service).collect();
    services.sort_unstable();
    services.dedup();

    let after = nearest_change(cfg, changes, first_at_nanos, &services);
    let rank = score(cfg, &members, &services, occurrences, after.as_ref(), churn);

    Card {
        first_at_nanos,
        last_at_nanos,
        services,
        members,
        occurrences,
        after,
        rank,
    }
}

/// The last change before the card that could have caused it.
///
/// "Could have" is doing real work: a change scoped to another service is
/// not an explanation, and a change from last week is not one either. Where
/// nothing qualifies, the card says nothing instead of reaching further
/// back.
pub(super) fn nearest_change(
    cfg: &Config,
    changes: &[&Change],
    at_nanos: u64,
    services: &[u32],
) -> Option<AfterChange> {
    let floor = at_nanos.saturating_sub(cfg.change_lookback_nanos);
    changes
        .iter()
        .rev()
        .filter(|c| c.at_nanos <= at_nanos && c.at_nanos >= floor)
        .find(|c| c.service == ANY_SERVICE || services.contains(&c.service))
        .map(|c| AfterChange {
            label: c.label.clone(),
            kind: c.kind,
            delay_nanos: at_nanos - c.at_nanos,
        })
}

pub(super) fn score(
    cfg: &Config,
    members: &[Member],
    services: &[u32],
    occurrences: u64,
    after: Option<&AfterChange>,
    churn: &HashMap<u32, f64>,
) -> Rank {
    let w = &cfg.weights;
    let lead = &members[0];
    let mut terms = Vec::with_capacity(6);

    terms.push(RankTerm {
        name: "certainty",
        value: w.certainty * lead.evidence.certainty(),
        why: lead.evidence.certainty_words().to_string(),
    });
    terms.push(RankTerm {
        name: "deviation",
        value: w.deviation * lead.evidence.strength(),
        why: lead.evidence.sentence(),
    });

    let breadth = (members.len() as f64).ln() + (services.len() as f64).ln();
    terms.push(RankTerm {
        name: "breadth",
        value: w.breadth * breadth,
        why: format!(
            "{} finding{} across {} service{}",
            members.len(),
            plural(members.len() as u64),
            services.len(),
            plural(services.len() as u64)
        ),
    });

    terms.push(RankTerm {
        name: "volume",
        value: w.volume * (1.0 + occurrences as f64).ln(),
        why: format!("{occurrences} occurrence{}", plural(occurrences)),
    });

    let (change_value, change_why) = match after {
        Some(a) => {
            // Linear decay over the lookback: right behind the change is worth
            // the full term, an hour behind it is worth nothing.
            let closeness = 1.0 - a.delay_nanos as f64 / cfg.change_lookback_nanos.max(1) as f64;
            (w.change * closeness.clamp(0.0, 1.0), a.sentence())
        }
        None => (0.0, "no change close enough to explain it".to_string()),
    };
    terms.push(RankTerm {
        name: "change",
        value: change_value,
        why: change_why,
    });

    // The worst churn among the services on the card, not the average: a card
    // is only as trustworthy as its noisiest contributor.
    let rate = services
        .iter()
        .filter_map(|s| churn.get(s))
        .copied()
        .fold(0.0f64, f64::max);
    let over = (rate / cfg.churn_free_per_hour.max(f64::MIN_POSITIVE)).max(1.0);
    terms.push(RankTerm {
        name: "churn",
        value: w.churn * over.ln(),
        why: format!(
            "the busiest service here produced {} new subject{} an hour",
            number(rate),
            plural(rate.round() as u64)
        ),
    });

    Rank {
        score: terms.iter().map(|t| t.value).sum(),
        terms,
    }
}
