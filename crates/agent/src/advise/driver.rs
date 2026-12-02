//! One `advise` run: read the sample, sweep the parameters, decide
//! what to recommend.

use super::*;

const DEFAULT_BLOCK_SIZES: &[usize] = &[32_768, 65_536, 131_072, 262_144, 524_288];
const DEFAULT_ZSTD_LEVELS: &[i32] = &[3, 7, 12, 19];

pub(crate) fn run(args: &Args, cfg: &logpress_config::Config) -> Result<()> {
    let sample = read_sample(&args.file, args.sample_bytes)?;
    if sample.records.is_empty() {
        anyhow::bail!("{} yielded no records", args.file.display());
    }

    // "Defaults" means this agent's own configured settings, so the baseline
    // matches what the operator actually runs.
    let defaults = cfg.block_config();
    let drain = cfg.drain_config();
    let promote = logpress_ingest::PromoteConfig::from_config(cfg);
    // The shipped defaults are always swept, so the baseline is measured on the
    // same footing as everything it is compared against.
    let mut block_sizes: Vec<usize> = args
        .block_sizes
        .clone()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| DEFAULT_BLOCK_SIZES.to_vec());
    block_sizes.push(defaults.max_events);
    block_sizes.sort_unstable();
    block_sizes.dedup();
    let mut levels: Vec<i32> = args
        .zstd_levels
        .clone()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| DEFAULT_ZSTD_LEVELS.to_vec());
    levels.push(defaults.zstd_level);
    levels.sort_unstable();
    levels.dedup();

    // 1. Encoding analysis, at the shipped defaults. This run keeps a second
    // copy of every column, so its timing isn't included in the sweep numbers.
    let mut analysis = Analysis::default();
    let analyse_blocks = args.analyse_blocks;
    let level = defaults.zstd_level;
    let analysis_cfg = BlockConfig {
        keep_uncompressed: true,
        ..defaults
    };
    let analysis_opts = analysis_cfg.encode_opts();
    run_config(
        &sample,
        analysis_cfg,
        drain,
        promote,
        &args.service,
        |sealed, global| {
            if analysis.blocks_analysed < analyse_blocks {
                analysis.add_block(sealed, global, level, &analysis_opts)?;
            }
            Ok(())
        },
    )?;
    let encoding = analysis.finish(args.top);

    // 2. Block size sweep at the default level.
    let mut block_size_sweep = Vec::new();
    for &n in &block_sizes {
        block_size_sweep.push(run_config(
            &sample,
            BlockConfig {
                max_events: n,
                keep_uncompressed: false,
                ..defaults
            },
            drain,
            promote,
            &args.service,
            |_, _| Ok(()),
        )?);
    }
    let baseline = block_size_sweep
        .iter()
        .find(|m| m.max_events == defaults.max_events)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("the default block size was not swept"))?;
    let best_block = block_size_sweep
        .iter()
        .min_by_key(|m| m.stored_bytes)
        .map(|m| m.max_events)
        .unwrap_or(defaults.max_events);

    // 3. zstd level sweep at the best block size.
    let mut zstd_level_sweep = Vec::new();
    for &l in &levels {
        let existing = block_size_sweep
            .iter()
            .find(|m| m.max_events == best_block && m.zstd_level == l)
            .cloned();
        let m = match existing {
            Some(m) => m,
            None => run_config(
                &sample,
                // zstd_level also sets the comparison level
                // (BlockConfig::encode_opts), so each sweep step chooses and
                // stores at the same level.
                BlockConfig {
                    max_events: best_block,
                    zstd_level: l,
                    keep_uncompressed: false,
                    ..defaults
                },
                drain,
                promote,
                &args.service,
                |_, _| Ok(()),
            )?,
        };
        zstd_level_sweep.push(m);
    }

    // The recommendation is the smallest configuration measured, over
    // everything measured; the two-step walk above only steers the search.
    let best = block_size_sweep
        .iter()
        .chain(zstd_level_sweep.iter())
        .min_by_key(|m| (m.stored_bytes, m.seconds.to_bits()))
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("no configuration was measured"))?;

    let saving = baseline.stored_bytes as i64 - best.stored_bytes as i64;
    let recommendation = Recommendation {
        max_events: best.max_events,
        zstd_level: best.zstd_level,
        stored_bytes: best.stored_bytes,
        seconds: best.seconds,
        baseline_max_events: baseline.max_events,
        baseline_zstd_level: baseline.zstd_level,
        baseline_stored_bytes: baseline.stored_bytes,
        baseline_seconds: baseline.seconds,
        saving_bytes: saving,
        saving_pct: 100.0 * saving as f64 / baseline.stored_bytes.max(1) as f64,
        ingest_time_change_pct: 100.0 * (best.seconds - baseline.seconds)
            / baseline.seconds.max(1e-9),
        encoding_headroom_bytes: encoding.conservative_saving_bytes,
        encoding_headroom_pct_of_analysed: 100.0 * encoding.conservative_saving_bytes as f64
            / encoding.analysed_stored_bytes.max(1) as f64,
    };

    let report = Report {
        file: args.file.display().to_string(),
        file_bytes: sample.file_bytes,
        sample_bytes: sample.raw_bytes,
        sample_truncated: sample.truncated,
        records: sample.records.len() as u64,
        default_max_events: defaults.max_events,
        default_zstd_level: defaults.zstd_level,
        encoding,
        baseline,
        block_size_sweep,
        zstd_level_sweep,
        recommendation,
    };

    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_text(&report);
    }
    Ok(())
}
