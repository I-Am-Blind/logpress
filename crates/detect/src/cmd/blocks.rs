//! The five detectors that have to open block payloads, and the one scan
//! that serves all of them.

use super::*;

/// The five detectors that have to open block payloads.
///
/// One scan serves all of them: a request path is the template ids one trace
/// left behind, a metric reading is the number in a row's body, a declared
/// anomaly is a handful of reserved attributes, and every one of those comes
/// out of the same decoded rows. Running them separately would decode every
/// block five times.
#[allow(clippy::too_many_arguments)]
pub(super) fn block_detectors(
    store: &Store,
    classes: &[Class],
    canon: Canon,
    trained_from: u64,
    until: u64,
    report_from: u64,
    base: &mut Baseline,
    names: &mut BTreeMap<u64, String>,
    service_names: &mut BTreeMap<u32, String>,
    paths: &mut Option<Paths>,
    declared: &mut Option<DeclaredSeen>,
    out: &mut Vec<Finding>,
    reads: &mut Reads,
) -> Result<()> {
    // Loaded by the first block the scan below hands over, not here: see
    // [`Tables`]. A range with no block (an empty store, or one whose data
    // falls outside the window and its training history) then reads none
    // of them.
    let mut tables: Option<Tables> = None;

    let want_paths = classes.contains(&Class::Paths);
    let want_metrics = classes.contains(&Class::Metrics);
    let want_declared = classes.iter().any(|c| c.is_declared());
    let mut scan_declared = DeclaredScan::new((trained_from, until), (report_from, until));

    // Grouped by trace as the scan goes, then finished at the end. A trace can
    // straddle a block boundary, so a request is not complete until the last
    // block that could hold one of its lines has been read.
    let mut traces: BTreeMap<u64, Trace> = BTreeMap::new();
    let mut readings: Vec<Reading> = Vec::new();
    // One SQL lookup per distinct service name, not one per block.
    let mut service_ids: BTreeMap<String, u32> = BTreeMap::new();

    let scan = logpress_store::BlockScan {
        ts_min: trained_from,
        ts_max: until,
        ..Default::default()
    };
    let mut days: std::collections::BTreeSet<u32> = std::collections::BTreeSet::new();
    store.scan_blocks(&scan, |row| {
        scan_block_row(
            &mut tables,
            &mut days,
            reads,
            &mut service_ids,
            service_names,
            &mut scan_declared,
            &mut traces,
            &mut readings,
            &row,
            store,
            want_paths,
            want_metrics,
            want_declared,
            trained_from,
            until,
        )
    })?;
    reads.day_files_opened += days.len() as u32;

    if want_paths {
        finish_paths(
            traces,
            canon,
            report_from,
            trained_from,
            until,
            names,
            out,
            reads,
            paths,
        );
    }

    if want_metrics {
        reads.metric_points_seen += readings.len() as u64;
        metric_detector(&readings, base, names, bucket_of(report_from), out);
    }

    if want_declared {
        reads.declared_records_seen += scan_declared.records();
        declared.replace(scan_declared.findings(base, names, bucket_of(report_from), out));
    }
    Ok(())
}

/// Decode one block and fold its rows into every accumulator a scan may
/// need: the service id/name tables, in-flight per-trace step sequences,
/// metric readings, and the declared-anomaly scan. Returns `Ok(true)` to
/// keep `Store::scan_blocks` going. Which accumulators a row actually
/// reaches is gated by `want_paths`, `want_metrics` and `want_declared`.
#[allow(clippy::too_many_arguments)]
fn scan_block_row<'a>(
    tables: &mut Option<Tables<'a>>,
    days: &mut std::collections::BTreeSet<u32>,
    reads: &mut Reads,
    service_ids: &mut BTreeMap<String, u32>,
    service_names: &mut BTreeMap<u32, String>,
    scan_declared: &mut DeclaredScan,
    traces: &mut BTreeMap<u64, Trace>,
    readings: &mut Vec<Reading>,
    row: &logpress_store::BlockRow,
    store: &'a Store,
    want_paths: bool,
    want_metrics: bool,
    want_declared: bool,
    trained_from: u64,
    until: u64,
) -> Result<bool> {
    days.insert(row.day);
    reads.block_payloads_read += 1;
    reads.block_bytes_read += row.payload.len() as u64;
    let tables = if let Some(loaded) = tables.as_mut() {
        loaded
    } else {
        // What loading them cost is dropped: `Reads` counts what was read,
        // not how long it took, and a detect run is dominated by the
        // decode below, not by this.
        let (loaded, _ms) = Tables::load(store)?;
        tables.insert(loaded)
    };
    let refs = decode_refs(&row.payload, &tables.dicts)
        .with_context(|| format!("reading block {} header", row.id))?;
    tables.stacks.fetch(row.day, &refs.stack_hashes)?;
    tables.global.fetch(&refs.global_ids)?;
    let (block, _) = decode_block_filtered(
        &row.payload,
        &tables.miner,
        tables.stacks.resolver(),
        &tables.keys,
        &tables.dicts,
        tables.global.resolver(),
        &RowFilter::default(),
    )
    .with_context(|| format!("decoding block {}", row.id))?;
    reads.events_decoded += block.events.len() as u64;

    // A block's resource table is local to it, so a row's identity has to
    // resolve into something that means the same thing in the next block.
    // The service becomes the id `meta.db` interned; the emitter becomes a
    // hash of the whole resource blob, since `Canon::Regions` only needs
    // to tell two writers apart, never to name one.
    let mut services: Vec<(u32, String)> = Vec::with_capacity(block.resources.len());
    let mut emitters: Vec<u32> = Vec::with_capacity(block.resources.len());
    for r in &block.resources {
        let name = logpress_codec::resource::service(r);
        let id = match service_ids.get(name) {
            Some(id) => *id,
            None => {
                let id = store.service_id(name)?.unwrap_or(0) as u32;
                service_ids.insert(name.to_string(), id);
                service_names.insert(id, name.to_string());
                id
            }
        };
        services.push((id, name.to_string()));
        emitters.push(fnv1a64(r) as u32);
    }

    // A context is the attributes a group of rows share, stored once and
    // referenced by index, with interned ids for keys instead of names
    // (unlike an event's own attributes, which decode to names). Resolved
    // once per context per block, not once per row.
    let contexts: Vec<Vec<(&str, &AttrValue)>> = if want_declared {
        block
            .contexts
            .iter()
            .map(|c| {
                c.iter()
                    .filter_map(|(id, v)| tables.keys.name(*id).map(|name| (name, v)))
                    .collect()
            })
            .collect()
    } else {
        Vec::new()
    };

    for (i, ev) in block.events.iter().enumerate() {
        let service = services
            .get(ev.resource as usize)
            .map(|(s, _)| *s)
            .unwrap_or(0);
        if want_declared {
            let shared = ev
                .context
                .and_then(|c| contexts.get(c as usize))
                .map(|v| v.as_slice())
                .unwrap_or(&[]);
            match declared_record(ev, shared, service) {
                Reserved::None => {}
                Reserved::Unknown => scan_declared.skip_unknown_class(),
                Reserved::Declared(d) => {
                    let name = services
                        .get(ev.resource as usize)
                        .map(|(_, n)| n.as_str())
                        .unwrap_or("unknown");
                    scan_declared.observe(name, d);
                }
            }
        }
        if want_metrics && logpress_otlp::metrics::is_metric(ev) {
            // A block is pruned by the span it covers, not row by row, so
            // it can hand over rows outside the scan. The declared scan
            // drops those; without the same check here, a reading after
            // `--until` could be reported as a finding outside the window.
            if ev.time_unix_nano < trained_from || ev.time_unix_nano > until {
                reads.metric_points_outside_the_range += 1;
                continue;
            }
            if let Some((series, value)) = logpress_otlp::metrics::name_and_value(ev) {
                readings.push(Reading {
                    at_nanos: ev.time_unix_nano,
                    service,
                    series: format!(
                        "{} {series}",
                        services
                            .get(ev.resource as usize)
                            .map(|(_, n)| n.as_str())
                            .unwrap_or("unknown")
                    ),
                    value,
                });
            }
            continue;
        }
        if !want_paths {
            continue;
        }
        let Some(trace) = ev.trace_id else {
            continue;
        };
        // A path is a sequence of mined templates. A row the miner never
        // gave one to (an overflow sink, or a non-text body) has no stable
        // identity to put in the sequence, so it is skipped and counted:
        // `Reads::untemplated_rows_skipped` tells "this store has no
        // paths" apart from "this store's lines do not template".
        let Some(template) = template_of(&block, i) else {
            reads.untemplated_rows_skipped += 1;
            continue;
        };
        // Bytes 8..16 of the trace id, big-endian.
        let key = u128::from_be_bytes(trace) as u64;
        // A row whose resource index is not in its own block's table has
        // no emitter, so every one of its steps falls into region zero and
        // `Canon::Regions` degrades to `Canon::Cycles` instead of to
        // nonsense.
        let step = match emitters.get(ev.resource as usize) {
            Some(emitter) => Step::from(template, *emitter),
            None => Step::new(template),
        };
        let path = traces.entry(key).or_insert_with(|| Trace {
            service,
            steps: Vec::new(),
        });
        path.steps.push((ev.time_unix_nano, step));
    }
    Ok(true)
}

/// Turn the per-trace step sequences gathered by a scan into finished
/// request paths, run path detection over them, and store the result.
#[allow(clippy::too_many_arguments)]
fn finish_paths(
    traces: BTreeMap<u64, Trace>,
    canon: Canon,
    report_from: u64,
    trained_from: u64,
    until: u64,
    names: &mut BTreeMap<u64, String>,
    out: &mut Vec<Finding>,
    reads: &mut Reads,
    paths: &mut Option<Paths>,
) {
    let mut requests: Vec<RequestPath> = traces
        .into_iter()
        .map(|(trace, mut t)| {
            // In timestamp order, not storage order: a block keeps rows in
            // arrival order, OTLP permits that to be out of order, and a
            // trace can span several blocks. A path is a *sequence*, so
            // getting this wrong mints a different fingerprint for the
            // same code path. Stable, so two lines on one nanosecond keep
            // the only order they have.
            t.steps.sort_by_key(|(at, _)| *at);
            RequestPath {
                at_nanos: t.steps.first().map(|(at, _)| *at).unwrap_or(0),
                trace,
                service: t.service,
                steps: t.steps.into_iter().map(|(_, step)| step).collect(),
            }
        })
        .collect();
    requests.sort_by_key(|r| (r.at_nanos, r.trace));
    reads.requests_seen += requests.len() as u64;
    let mut registry = Registry::new(PATH_BUCKET_NANOS);
    path_findings(
        &mut registry,
        canon,
        &requests,
        report_from,
        trained_from,
        names,
        out,
    );
    // The name is written when the path fires, at which point it has been
    // taken exactly twice. What a reader wants is what it did by the end of
    // the window, so the counts are filled in once the scan is over.
    for f in out.iter().filter(|f| f.kind == Class::Paths.kind()) {
        let Some(st) = registry.stats(ANY_ROUTE, Fingerprint(f.subject)) else {
            continue;
        };
        if let Some(name) = names.get_mut(&f.subject) {
            name.push_str(&format!(
                ", taken {} time{} since",
                st.lifetime_count,
                plural(st.lifetime_count)
            ));
        }
    }
    paths.replace(paths_seen(&registry, report_from, until));
}

/// The global template id of one built row, or `None` when the body was not
/// templated.
pub(super) fn template_of(block: &logpress_codec::block::DecodedBlock, i: usize) -> Option<u32> {
    match block.origins.get(i)? {
        logpress_codec::block::BodyOrigin::Templated { template_id, .. } => Some(*template_id),
        logpress_codec::block::BodyOrigin::Untemplated => None,
    }
}
