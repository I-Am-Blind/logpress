//! Every report as a table or as JSON, and the number formatting
//! both go through.

use super::*;

pub(super) fn print_diff(r: &DiffReport, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(r)?);
        return Ok(());
    }
    println!("window B  {}", coverage_line(&r.current));
    println!("window A  {}", coverage_line(&r.baseline));
    if let Some(s) = &r.service {
        println!("service   {s} (every block carrying it, taken whole)");
    }
    if r.blocks_in_both > 0 {
        println!(
            "warning   {} block(s) overlap both windows and are counted in both. \
             The windows are not separated by a block boundary.",
            r.blocks_in_both
        );
    }
    let t = &r.test;
    println!("test      {}", t.name);
    println!(
        "          {} template(s) tested; {} at alpha {} calls a row real at p <= {:.3e}",
        logpress_util::fmt::commas(t.tests as u64),
        t.multiplicity,
        t.alpha,
        t.p_threshold,
    );
    println!(
        "          exact below {} rows across both windows, normal above (marked ~); \
         {} row(s) cleared",
        logpress_util::fmt::commas(t.exact_max),
        logpress_util::fmt::commas(t.significant as u64),
    );

    let sections = [
        ("new to this store", "new", &r.new),
        ("gone from window B", "gone", &r.gone),
        ("back after an absence", "returned", &r.returned),
        ("shifted", "shifted", &r.shifted),
        ("steady", "steady", &r.steady),
    ];
    // One unit for the whole report, chosen so the busiest template in it
    // reads as a number, not as 0.000. Rows per second is what the JSON
    // carries; a person reading a week-long window wants rows per hour.
    let busiest = sections
        .iter()
        .flat_map(|(_, _, rows)| rows.iter())
        .map(|row| row.rate_a.max(row.rate_b))
        .fold(0.0f64, f64::max);
    let (unit, per) = rate_unit(busiest);
    for (title, key, rows) in sections {
        if rows.is_empty() {
            continue;
        }
        let hidden = r.truncated.get(key).copied().unwrap_or(0);
        match hidden {
            0 => println!("\n{title} ({})", rows.len()),
            n => println!("\n{title} ({}, showing {})", rows.len() + n, rows.len()),
        }
        println!(
            "{:>10} {:>10} {:>12} {:>12} {:>12} {:>10} {:>7} {:>10}  template",
            "A rows",
            "B rows",
            format!("A {unit}"),
            format!("B {unit}"),
            "delta rows",
            "change",
            "z",
            "p"
        );
        for row in rows {
            println!(
                "{:>10} {:>10} {:>12.2} {:>12.2} {:>12} {:>10} {:>7.2} {:>10}  {}",
                logpress_util::fmt::commas(row.a),
                logpress_util::fmt::commas(row.b),
                row.rate_a * per,
                row.rate_b * per,
                signed(row.delta),
                percent(row.relative),
                row.z,
                p_value(row.p_value, row.method),
                trim(&row.template),
            );
        }
        if hidden > 0 {
            println!("{hidden:>10}  more, hidden by --limit");
        }
    }
    if r.new.is_empty() && r.gone.is_empty() && r.returned.is_empty() && r.shifted.is_empty() {
        println!("\nnothing cleared the threshold. Add --all to see every tested template.");
    }
    Ok(())
}

pub(super) fn print_first_seen(r: &FirstSeenReport, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(r)?);
        return Ok(());
    }
    if r.rows.is_empty() && r.without_registry.is_empty() {
        println!("no template matches {}", r.query);
        return Ok(());
    }
    println!(
        "{} matched {}",
        r.query,
        logpress_util::fmt::plural(r.matched, "template")
    );
    for row in &r.rows {
        println!();
        println!("  template {}  {}", row.template_id, trim(&row.template));
        println!(
            "  first seen  {}  in block {} of logs-{}.db{}",
            row.first_seen,
            row.first_block_id,
            row.first_block_day,
            if row.first_block_present {
                ""
            } else {
                " (deleted by retention; the registry outlives it)"
            }
        );
        println!("  last seen   {}", row.last_seen);
        println!(
            "  lifetime    {}",
            logpress_util::fmt::plural(row.lifetime_count as usize, "row")
        );
    }
    for id in &r.without_registry {
        println!("\n  template {id} has no registry row: no block has ever carried it");
    }
    if r.matched > r.rows.len() + r.without_registry.len() {
        println!(
            "\n{} more matched; raise --limit to see them",
            r.matched - r.rows.len() - r.without_registry.len()
        );
    }
    Ok(())
}

pub(super) fn print_facets(r: &FacetReport, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(r)?);
        return Ok(());
    }
    println!("window    {}", coverage_line(&r.coverage));
    if let Some(s) = &r.service {
        println!("service   {s}");
    }
    if let Some(h) = &r.host {
        println!("host      {h}");
    }
    println!(
        "{} distinct {}(s)\n",
        logpress_util::fmt::commas(r.distinct as u64),
        r.field
    );
    for row in &r.rows {
        println!(
            "{:>14} {:>7.2}%  {}",
            logpress_util::fmt::commas(row.rows),
            row.share * 100.0,
            row.name
        );
    }
    if r.truncated > 0 {
        println!(
            "\n{} more not shown; raise --limit to see them",
            r.truncated
        );
    }
    Ok(())
}

/// The `--explain` line the three commands share.
pub(super) fn explain(stats: &MetaStats) {
    eprintln!(
        "read {} block summaries from {} day file(s) in {:.1} ms; \
         {} blocks decoded, {} payload bytes read, {:.1} MiB of payload left unread",
        logpress_util::fmt::commas(stats.blocks_counted),
        logpress_util::fmt::commas(stats.day_files_opened),
        stats.elapsed_ms,
        stats.blocks_decoded,
        stats.bytes_decoded,
        logpress_util::fmt::as_mib(stats.bytes_not_read),
    );
}

pub(super) fn coverage_line(c: &Coverage) -> String {
    let counted = match &c.counted {
        Some(w) => format!("{} .. {}", w.since, w.until),
        None => "no blocks in range".to_string(),
    };
    format!(
        "asked {} .. {}\n          counted {}  ({}, {} rows, {:.1} MiB unread)",
        c.requested.since,
        c.requested.until,
        counted,
        logpress_util::fmt::plural(c.blocks as usize, "block"),
        logpress_util::fmt::commas(c.rows),
        logpress_util::fmt::as_mib(c.stored_bytes),
    )
}

pub(super) fn p_value(p: f64, method: Method) -> String {
    let shown = if p == 0.0 {
        "<1e-300".to_string()
    } else {
        format!("{p:.1e}")
    };
    format!("{shown}{}", if method == Method::Exact { "" } else { "~" })
}

/// A readable unit for a rate, and what to multiply rows per second by to get
/// it. The busiest row in the report decides, so the column is never a
/// column of zeroes.
pub(super) fn rate_unit(busiest_per_second: f64) -> (&'static str, f64) {
    if busiest_per_second >= 1.0 {
        ("rows/s", 1.0)
    } else if busiest_per_second * 60.0 >= 1.0 {
        ("rows/min", 60.0)
    } else if busiest_per_second * 3600.0 >= 1.0 {
        ("rows/h", 3600.0)
    } else {
        ("rows/day", 86_400.0)
    }
}

pub(super) fn percent(v: Option<f64>) -> String {
    match v {
        Some(v) => format!("{:+.1}%", v * 100.0),
        None => "new".to_string(),
    }
}

pub(super) fn signed(v: f64) -> String {
    format!("{v:+.0}")
}

pub(super) fn trim(s: &str) -> String {
    s.chars().take(88).collect()
}

/// Rounded so a report is readable and diffable. Enough digits that no number
/// this file prints loses a distinction it was making.
pub(super) fn round3(v: f64) -> f64 {
    (v * 1e3).round() / 1e3
}

pub(super) fn round6(v: f64) -> f64 {
    (v * 1e6).round() / 1e6
}

/// Rounded to six significant digits.
///
/// Not six decimal places: a rate of one row an hour is 0.00027 rows a second,
/// which six decimal places would show as 0.000 and the report would print a
/// column of zeroes. Significant digits keep a small rate small instead of
/// rounding it to nothing.
pub(super) fn sig6(v: f64) -> f64 {
    if v == 0.0 || !v.is_finite() {
        return v;
    }
    let factor = 10f64.powf(5.0 - v.abs().log10().floor());
    (v * factor).round() / factor
}
