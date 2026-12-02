//! The report as text.

use super::*;

pub(super) fn print_text(r: &Report) {
    println!("logpress advise  {}", r.file);
    println!(
        "sample           {} of {} file bytes{}, {} records",
        logpress_util::fmt::commas(r.sample_bytes),
        logpress_util::fmt::commas(r.file_bytes),
        if r.sample_truncated {
            " (truncated by --sample-bytes)"
        } else {
            ""
        },
        logpress_util::fmt::commas(r.records)
    );
    println!(
        "current defaults max_events={}  zstd_level={}",
        r.default_max_events, r.default_zstd_level
    );
    println!("all byte figures below are measured by really compressing, never estimated");

    print_encoding_section(&r.encoding, r.default_zstd_level);
    print_sweeps(&r.block_size_sweep, &r.zstd_level_sweep);
    print_recommendation_section(
        &r.recommendation,
        r.sample_truncated,
        r.sample_bytes,
        r.file_bytes,
    );
}

/// Print section 1, ENCODING: the per-role table, the fixed-format streams,
/// the selector's miss statistics, and the worst columns by saving.
fn print_encoding_section(e: &EncodingReport, default_zstd_level: i32) {
    println!(
        "\n1. ENCODING  ({} typed columns across {} block(s), every candidate really compressed at level {})",
        logpress_util::fmt::commas(e.columns_analysed as u64),
        e.blocks_analysed,
        default_zstd_level
    );
    println!(
        "\n{:<10} {:<9} {:>7} {:>13} {:>13} {:>13}  best alternative(s), cost vs the choice",
        "role", "chosen", "cols", "uncompressed", "stored", "self-contained"
    );
    for k in &e.kinds {
        let mut alts = String::new();
        for a in k.alternatives.iter().take(3) {
            let d = a.bytes as i64 - a.chosen_bytes_same_columns as i64;
            let pct = 100.0 * d as f64 / a.chosen_bytes_same_columns.max(1) as f64;
            alts.push_str(&format!(
                "{}({}/{}) {}{:.1}%  ",
                a.encoding,
                a.better_on,
                a.viable_columns,
                if d > 0 { "+" } else { "" },
                pct
            ));
        }
        println!(
            "{:<10} {:<9} {:>7} {:>13} {:>13} {:>13}  {}",
            k.role,
            k.chosen,
            logpress_util::fmt::commas(k.columns as u64),
            logpress_util::fmt::commas(k.uncompressed_bytes),
            logpress_util::fmt::commas(k.stored_bytes),
            logpress_util::fmt::commas(k.chosen_selfcontained_bytes),
            alts.trim_end()
        );
    }
    println!(
        "  alternative shown as name(better-on/viable) and its total cost over exactly those columns,"
    );
    println!(
        "  relative to the chosen encoding over the same columns. dict costs include the dictionary"
    );
    println!(
        "  entries the column alone would add, so dict is charged an upper bound; dict_global"
    );
    println!("  is the same encoding sourcing its entries from the database-wide dictionary.");

    if !e.fixed_roles.is_empty() {
        println!("\n   fixed-format streams (no encoding choice to second-guess):");
        println!(
            "   {:<24} {:>7} {:>13} {:>13}",
            "role", "cols", "uncompressed", "stored"
        );
        for f in &e.fixed_roles {
            println!(
                "   {:<24} {:>7} {:>13} {:>13}",
                f.role,
                logpress_util::fmt::commas(f.columns as u64),
                logpress_util::fmt::commas(f.uncompressed_bytes),
                logpress_util::fmt::commas(f.stored_bytes)
            );
        }
    }

    println!(
        "\n   selector was not the post-compression winner on {} of {} columns ({:.1}%)",
        logpress_util::fmt::commas(e.missed_columns_conservative as u64),
        logpress_util::fmt::commas(e.columns_analysed as u64),
        100.0 * e.missed_columns_conservative as f64 / e.columns_analysed.max(1) as f64
    );
    println!(
        "   worth {} bytes, {:.2}% of the {} stored bytes of analysed columns",
        logpress_util::fmt::commas(e.conservative_saving_bytes),
        100.0 * e.conservative_saving_bytes as f64 / e.analysed_stored_bytes.max(1) as f64,
        logpress_util::fmt::commas(e.analysed_stored_bytes)
    );
    println!(
        "   of the {} columns storing at least {} bytes, {} lost, worth {} bytes",
        logpress_util::fmt::commas(e.columns_above_floor as u64),
        e.column_size_floor,
        logpress_util::fmt::commas(e.missed_columns_conservative_above_floor as u64),
        logpress_util::fmt::commas(e.conservative_saving_bytes_above_floor)
    );
    println!(
        "   ({} columns also lose on the stricter self-contained basis, which charges the choice",
        logpress_util::fmt::commas(e.missed_columns as u64)
    );
    println!("    for its dictionary entries; the number above is the conservative one.)");

    let worst: Vec<&ColumnFinding> = e.columns.iter().filter(|c| c.saving_bytes > 0).collect();
    if !worst.is_empty() {
        println!("\n   worst columns:");
        println!(
            "   {:<9} {:>5} {:>5} {:>9} {:<9} {:>11} {:<9} {:>11} {:>10}",
            "role", "grp", "idx", "rows", "chose", "stored", "best other", "would be", "saving"
        );
        for c in worst {
            println!(
                "   {:<9} {:>5} {:>5} {:>9} {:<9} {:>11} {:<9} {:>11} {:>10}",
                c.role,
                c.group,
                c.index,
                logpress_util::fmt::commas(c.rows as u64),
                c.chosen,
                logpress_util::fmt::commas(c.stored_bytes as u64),
                c.best,
                logpress_util::fmt::commas(c.best_bytes as u64),
                logpress_util::fmt::commas(c.saving_bytes as u64)
            );
        }
    }
}

/// Print sections 2 and 3, the block-size and zstd-level sweep tables, each
/// row a real ingest and the smallest of the rows marked.
fn print_sweeps(block_size_sweep: &[RunMeasurement], zstd_level_sweep: &[RunMeasurement]) {
    let sweep = |title: &str, rows: &[RunMeasurement]| {
        println!("\n{title}");
        println!(
            "{:>12} {:>6} {:>8} {:>14} {:>10} {:>9} {:>8}",
            "max_events", "level", "blocks", "stored bytes", "vs best", "ratio", "seconds"
        );
        let min = rows.iter().map(|m| m.stored_bytes).min().unwrap_or(0);
        for m in rows {
            println!(
                "{:>12} {:>6} {:>8} {:>14} {:>9.2}% {:>8.2}x {:>8.2}{}",
                logpress_util::fmt::commas(m.max_events as u64),
                m.zstd_level,
                m.blocks,
                logpress_util::fmt::commas(m.stored_bytes),
                100.0 * (m.stored_bytes as f64 - min as f64) / min.max(1) as f64,
                m.ratio_vs_raw,
                m.seconds,
                if m.stored_bytes == min { " <-" } else { "" }
            );
        }
    };
    sweep(
        "2. BLOCK SIZE SWEEP  (real ingests, total stored block bytes, at the default level)",
        block_size_sweep,
    );
    sweep(
        "3. ZSTD LEVEL SWEEP  (real ingests, at the block size chosen above)",
        zstd_level_sweep,
    );
}

/// Print section 4, RECOMMENDATION: the settings, what they would store and
/// cost to ingest, and the headroom a config change cannot recover.
fn print_recommendation_section(
    rec: &Recommendation,
    sample_truncated: bool,
    sample_bytes: u64,
    file_bytes: u64,
) {
    println!("\n4. RECOMMENDATION");
    println!(
        "   max_events   {}   (default {})",
        rec.max_events, rec.baseline_max_events
    );
    println!(
        "   zstd_level   {}   (default {})",
        rec.zstd_level, rec.baseline_zstd_level
    );
    println!(
        "   stored       {} bytes vs {} at the defaults",
        logpress_util::fmt::commas(rec.stored_bytes),
        logpress_util::fmt::commas(rec.baseline_stored_bytes)
    );
    if rec.saving_bytes > 0 {
        println!(
            "   saving       {} bytes, {:.2}%   (measured on this sample)",
            logpress_util::fmt::commas(rec.saving_bytes as u64),
            rec.saving_pct
        );
    } else {
        println!(
            "   saving       none: the shipped defaults are already the smallest measured here"
        );
    }
    println!(
        "   ingest time  {:.2}s vs {:.2}s at the defaults ({:+.1}%)",
        rec.seconds, rec.baseline_seconds, rec.ingest_time_change_pct
    );
    println!("   logpress.toml:");
    println!("     [storage]");
    println!("     block_events = {}", rec.max_events);
    println!("     zstd_level = {}", rec.zstd_level);
    println!(
        "   env:         LOGPRESS_BLOCK_EVENTS={} LOGPRESS_ZSTD_LEVEL={}",
        rec.max_events, rec.zstd_level
    );
    println!(
        "\n   a further {} bytes ({:.2}% of analysed column bytes) needs a codec change, not a config",
        logpress_util::fmt::commas(rec.encoding_headroom_bytes),
        rec.encoding_headroom_pct_of_analysed
    );
    println!("   change: it is what the per-column selector left on the table above.");
    if sample_truncated {
        println!(
            "\n   note: read {} of {} file bytes, so these are the sample's numbers; applying them",
            logpress_util::fmt::commas(sample_bytes),
            logpress_util::fmt::commas(file_bytes)
        );
        println!("   to the whole file is an ESTIMATE this tool does not make for you.");
    }
}
