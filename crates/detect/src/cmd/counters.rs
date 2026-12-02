//! The two detectors that read `meta.db` and never open a day file.

use super::*;

/// The two detectors that read `meta.db` and never open a day file.
///
/// One statement over `rollup_1m` gives every service's rows and failures for
/// every minute of the history. Both signals come out of the same rows, so
/// watching failures as well as volume costs one extra column and no extra
/// scan.
#[allow(clippy::too_many_arguments)]
pub(super) fn counter_detectors(
    store: &Store,
    args: &Args,
    trained_from: u64,
    until: u64,
    report_from: u64,
    base: &mut Baseline,
    names: &mut BTreeMap<u64, String>,
    service_names: &mut BTreeMap<u32, String>,
    out: &mut Vec<Finding>,
    reads: &mut Reads,
) -> Result<()> {
    let rows = store.rollup_series(&SeriesQuery {
        since_nanos: trained_from,
        until_nanos: until,
        error_severity: args.error_severity,
    })?;
    reads.rollup_rows_read += rows.len() as u64;

    let mut volume: BTreeMap<String, BTreeMap<u32, u64>> = BTreeMap::new();
    let mut failures: BTreeMap<String, BTreeMap<u32, u64>> = BTreeMap::new();
    for r in rows {
        *volume
            .entry(r.service.clone())
            .or_default()
            .entry(r.bucket_min)
            .or_insert(0) += r.rows;
        // Every minute the service had rows in is a minute its error counter
        // has a reading for, zero included. Without the zeros a service that
        // fails once a week learns that it always fails.
        *failures
            .entry(r.service)
            .or_default()
            .entry(r.bucket_min)
            .or_insert(0) += r.errors;
    }

    let report_min = bucket_of(report_from);
    for (service, minutes) in &volume {
        let Some(id) = store.service_id(service)? else {
            continue;
        };
        let id = id as u32;
        service_names.insert(id, service.clone());

        let dense = densify(minutes);
        let w = Watched::counts(service.clone(), id, Class::Volume, "rows a minute");
        names.insert(w.subject, format!("{service}, rows a minute"));
        judge_forward(base, &w, &dense, report_min, out);

        if let Some(errors) = failures.get(service) {
            let dense = densify(errors);
            let w = Watched::counts(
                format!("{service} failures"),
                id,
                Class::Failures,
                "failures a minute",
            );
            names.insert(w.subject, format!("{service}, failures a minute"));
            judge_forward(base, &w, &dense, report_min, out);
        }
    }
    Ok(())
}
