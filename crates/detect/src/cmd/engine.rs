//! One run of `logpress detect`: the reads, the detectors, the report.

use super::*;

pub fn run(args: &Args, dir: &Path, cfg: &Config) -> Result<()> {
    let report = detect(args, dir, cfg)?;
    if args.bands {
        print_bands(&report, args.json)?;
    } else {
        print_report(&report, args.limit, args.json)?;
    }
    if args.explain {
        eprintln!("{}", explain(&report));
    }
    Ok(())
}

/// Run the detectors and reduce what they say.
pub(crate) fn detect(args: &Args, dir: &Path, cfg: &Config) -> Result<Report> {
    let started = Instant::now();
    if !(0.0..1.0).contains(&args.coverage) || args.coverage <= 0.0 {
        anyhow::bail!("--coverage is a share of minutes: it has to be above 0 and below 1");
    }
    let now = logpress_util::time::now_nanos();
    let w = logpress_util::time::window(&args.since, args.until.as_deref(), now, now)?;
    let (since, until) = (w.since, w.until);
    let history = logpress_util::time::parse_duration(&args.history)?;
    let trained_from = since.saturating_sub(history);

    let canon = match args.canon.as_str() {
        "sequence" => Canon::Sequence,
        "runs" => Canon::Runs,
        "cycles" => Canon::Cycles,
        "regions" => Canon::Regions,
        "set" => Canon::Set,
        other => anyhow::bail!("unknown --canon {other}"),
    };

    let mut classes = vec![Class::Failures, Class::Volume];
    if args.paths {
        classes.push(Class::Paths);
    }
    if args.metrics {
        classes.push(Class::Metrics);
    }
    if args.declared {
        classes.extend(Class::DECLARED);
    }

    let mut reads = Reads::default();
    let mut found: Vec<Finding> = Vec::new();
    let mut names: BTreeMap<u64, String> = BTreeMap::new();
    let mut base = Baseline::new(baseline::Options {
        coverage: args.coverage,
        warm_visits: args.warm_visits,
        ..Default::default()
    });

    // Read-only, so a process already using this store is never disturbed,
    // and a mistyped path never creates one.
    let store = Store::open_readonly(dir, &cfg.storage)?;
    reads.meta_db_opened += 1;

    let mut service_names = BTreeMap::new();
    counter_detectors(
        &store,
        args,
        trained_from,
        until,
        since,
        &mut base,
        &mut names,
        &mut service_names,
        &mut found,
        &mut reads,
    )?;

    let mut paths = None;
    let mut declared = None;
    if classes.iter().any(|c| c.reads_blocks()) {
        block_detectors(
            &store,
            &classes,
            canon,
            trained_from,
            until,
            since,
            &mut base,
            &mut names,
            &mut service_names,
            &mut paths,
            &mut declared,
            &mut found,
            &mut reads,
        )?;
    }

    let mut suppressions = match &args.suppressions {
        Some(p) => Suppressions::load(p).with_context(|| format!("reading {}", p.display()))?,
        None => Suppressions::new(),
    };
    if let Some(rule) = &args.suppress {
        let Some(path) = &args.suppressions else {
            anyhow::bail!("--suppress needs --suppressions to say which file to write to");
        };
        suppressions.add(parse_rule(rule, now)?);
        suppressions
            .save(path)
            .with_context(|| format!("writing {}", path.display()))?;
    }
    if !suppressions.is_empty() {
        // Dropped, not merely ignored, so a file that has been running for
        // a year does not grow forever.
        suppressions.drop_expired(now);
    }

    let changes = match &args.changes {
        Some(p) => read_changes(p).with_context(|| format!("reading {}", p.display()))?,
        None => Vec::new(),
    };

    let cfg_reduce = findings::Config {
        max_cards: args.limit,
        ..Default::default()
    };
    let reduced = findings::reduce(
        &cfg_reduce,
        findings::Inputs {
            findings: &found,
            changes: &changes,
            suppressions: &suppressions,
        },
    );

    let bands = if args.bands {
        band_rows(&base, until)
    } else {
        Vec::new()
    };

    Ok(Report {
        classes,
        window: (since, until),
        trained_from,
        reduced,
        reads,
        names,
        service_names,
        bands,
        paths,
        declared,
        settings: base.options(),
        suppressions: suppressions
            .rules()
            .iter()
            .map(|r| (r.service, r.subject, r.reason.clone()))
            .collect(),
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
    })
}
