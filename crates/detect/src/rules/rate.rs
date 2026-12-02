//! The rate core: one signal's minutes walked in order against a baseline.

use super::*;

/// Walk one signal's minutes in order, judging each hour against a baseline
/// that holds nothing from that hour.
///
/// `minutes` must be dense and ascending: every minute from the signal's
/// first to its last, with a zero where nothing happened. The zeros are the
/// point: `rollup_1m` stores only minutes that had rows, and a baseline fed
/// only those learns that the service is never idle.
///
/// Findings are produced only for minutes at or after `report_from`.
/// Everything before it is training, which is what makes the answer a
/// prediction, not a description.
pub fn judge_forward(
    base: &mut Baseline,
    w: &Watched,
    minutes: &[(u32, u64)],
    report_from: u32,
    out: &mut Vec<Finding>,
) {
    let mut i = 0;
    while i < minutes.len() {
        let hour = minutes[i].0 / 60;
        let mut j = i;
        while j < minutes.len() && minutes[j].0 / 60 == hour {
            j += 1;
        }
        // Judge the whole hour first. Folding as it goes would let a
        // forty-minute incident train the band that is supposed to catch it.
        for &(minute, count) in &minutes[i..j] {
            if minute < report_from {
                continue;
            }
            if let Some(f) = judge_one(base, w, minute, count) {
                out.push(f);
            }
        }
        for &(minute, count) in &minutes[i..j] {
            base.observe(&w.name, minute, count);
        }
        i = j;
    }
}

/// One minute against the band, or `None` when it is normal or unknown.
pub(super) fn judge_one(base: &Baseline, w: &Watched, minute: u32, count: u64) -> Option<Finding> {
    let verdict = base.judge(&w.name, minute, count);
    let band = verdict.band?;
    // A baseline with no history produces no band, and with no band there
    // is nothing to be outside of: `Confidence::Unknown` says nothing
    // instead of guessing.
    if verdict.position? == Position::Inside {
        return None;
    }
    Some(Finding {
        at_nanos: minute as u64 * MINUTE_NANOS,
        kind: w.kind,
        service: w.service,
        subject: w.subject,
        route: ANY_ROUTE,
        trace: None,
        evidence: Evidence::Rate {
            observed: count as f64 * w.step,
            expected: band.typical * w.step,
            spread: band.deviation * w.step,
            per: w.per,
            when: verdict.bucket,
            provisional: verdict.confidence != Confidence::Established,
        },
    })
}

/// Fill in the minutes a sparse counter left out.
///
/// From the first minute the signal was seen to the last, inclusive. Not from
/// the start of the window: a service deployed on Thursday has no history for
/// Wednesday, and inventing zeros for it would teach the baseline that it used
/// to be idle.
pub fn densify(sparse: &BTreeMap<u32, u64>) -> Vec<(u32, u64)> {
    let (Some(&first), Some(&last)) = (sparse.keys().next(), sparse.keys().next_back()) else {
        return Vec::new();
    };
    (first..=last)
        .map(|m| (m, sparse.get(&m).copied().unwrap_or(0)))
        .collect()
}
