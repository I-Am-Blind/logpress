//! The metrics PoC variant harness.
//!
//! Measures, on a real corpus, which value representation is smallest and
//! whether the quantisation result that won for logs transfers to metrics.
//!
//! Nothing here ships. It pays none of the write-ahead log, SQLite, block
//! header, column directory or bloom-filter overhead the real store pays, so
//! its numbers are an upper bound, not a prediction.
//!
//!     cargo run --release -- --corpus ../data/metrics-corpus-6h/canonical

mod corpus;
mod timestamps;
mod values;
mod zcost;

use corpus::{Corpus, Kind};
use std::collections::BTreeMap;
use values::{Contract, Measured};

#[derive(Default)]
struct Agg {
    label: String,
    stored: u64,
    raw: u64,
    columns: usize,
    columns_at_floor: usize,
    stored_at_floor: u64,
    inapplicable: usize,
    contract_failures: usize,
    monotonicity_failures: usize,
    max_rel_err: f64,
    points_changed: u64,
}

fn main() {
    let mut dir = String::new();
    let mut max_series = usize::MAX;
    // Points per sealed block, across all series. Zero means one block for
    // the whole corpus, the ceiling case that flatters this harness most.
    let mut block_points = 0usize;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--corpus" => dir = args.next().unwrap_or_default(),
            "--max-series" => max_series = args.next().and_then(|v| v.parse().ok()).unwrap_or(usize::MAX),
            "--block-points" => block_points = args.next().and_then(|v| v.parse().ok()).unwrap_or(0),
            other => {
                eprintln!("unknown argument {other}");
                std::process::exit(2);
            }
        }
    }
    if dir.is_empty() {
        eprintln!("usage: mvariants --corpus <dir> [--max-series N]");
        std::process::exit(2);
    }

    let c = Corpus::load(&dir).unwrap_or_else(|e| {
        eprintln!("cannot read corpus at {dir}: {e}");
        std::process::exit(1);
    });
    let groups = c.by_series();
    // Points of one series per block, given `block_points` spread across
    // every active series.
    let active = groups.iter().filter(|p| p.len() >= 2).count().max(1);
    let per_series_chunk = if block_points == 0 {
        usize::MAX
    } else {
        (block_points / active).max(1)
    };
    if block_points > 0 {
        println!(
            "block sizing        {block_points} points/block over {active} series \
             -> {per_series_chunk} points per series per block"
        );
    }

    let mut points = 0usize;
    let mut lossless: BTreeMap<&str, Agg> = BTreeMap::new();
    let mut bounded: BTreeMap<&str, Agg> = BTreeMap::new();
    let mut n_cols = 0usize;
    // Per column, the smallest variant that applies: what a real encoder
    // would store. Without this a codec covering fewer columns would read as
    // smaller for that reason alone.
    let mut selector_lossless = 0u64;
    let mut selector_bounded = 0u64;
    // Every variant costed over the same columns, so this compares encodings,
    // not coverage.
    let mut common_lossless: BTreeMap<&str, u64> = BTreeMap::new();
    let mut common_cols = 0usize;

    for (sid, pts) in groups.iter().enumerate().take(max_series) {
        // A single-point series has no successor to delta against. Skipped,
        // not silently included.
        if pts.len() < 2 {
            continue;
        }
        let vals: Vec<f64> = pts.iter().map(|p| p.value()).collect();
        let is_counter = c.series[sid].kind == Kind::Counter;
        points += vals.len();
        n_cols += 1;

        // Measured per block-sized chunk and summed: what the store would
        // actually write.
        let measured = if per_series_chunk >= vals.len() {
            values::measure_all(&vals, is_counter)
        } else {
            values::measure_chunked(&vals, is_counter, per_series_chunk)
        };

        let mut best_l = u64::MAX;
        let mut best_b = u64::MAX;
        let all_apply = measured
            .iter()
            .filter(|m| matches!(m.contract, Contract::Lossless))
            .all(|m| m.applicable);
        if all_apply {
            common_cols += 1;
        }
        for m in &measured {
            if !m.applicable || !m.honoured_contract {
                continue;
            }
            match m.contract {
                Contract::Lossless => {
                    best_l = best_l.min(m.stored_bytes as u64);
                    if all_apply {
                        *common_lossless.entry(m.name).or_default() += m.stored_bytes as u64;
                    }
                }
                Contract::Bounded { .. } => best_b = best_b.min(m.stored_bytes as u64),
            }
        }
        if best_l != u64::MAX {
            selector_lossless += best_l;
        }
        if best_b != u64::MAX {
            selector_bounded += best_b;
        }

        for m in measured {
            let table = match m.contract {
                Contract::Lossless => &mut lossless,
                Contract::Bounded { .. } => &mut bounded,
            };
            let e = table.entry(m.name).or_default();
            if e.label.is_empty() {
                e.label = m.name.to_string();
            }
            fold(e, &m);
        }
    }

    layout_report(&c, &groups, points, per_series_chunk);

    report(&dir, points, n_cols, &lossless, &bounded);
    println!("SELECTOR  (per column, the smallest variant that applies -- what an encoder would store)");
    println!(
        "  {:<26} {:>12} {:>10}",
        "lossless", selector_lossless,
        selector_lossless as f64 / points.max(1) as f64
    );
    println!(
        "  {:<26} {:>12} {:>10.4}",
        "incl. bounded", selector_bounded,
        selector_bounded as f64 / points.max(1) as f64
    );
    println!();
    println!("SAME-COLUMNS HEAD TO HEAD  ({common_cols} columns every lossless variant applies to)");
    let mut rows: Vec<(&&str, &u64)> = common_lossless.iter().collect();
    rows.sort_by_key(|(_, b)| **b);
    for (name, b) in rows {
        println!("  {:<26} {:>12}", name, b);
    }
}

fn fold(e: &mut Agg, m: &Measured) {
    if !m.applicable {
        e.inapplicable += 1;
        return;
    }
    e.columns += 1;
    e.stored += m.stored_bytes as u64;
    e.raw += m.raw_bytes as u64;
    if m.raw_bytes >= zcost::COLUMN_SIZE_FLOOR {
        e.columns_at_floor += 1;
        e.stored_at_floor += m.stored_bytes as u64;
    }
    if !m.honoured_contract {
        e.contract_failures += 1;
    }
    if !m.monotonicity_preserved {
        e.monotonicity_failures += 1;
    }
    if m.max_rel_err > e.max_rel_err {
        e.max_rel_err = m.max_rel_err;
    }
    e.points_changed += m.points_changed as u64;
}

fn report(
    dir: &str,
    points: usize,
    n_cols: usize,
    lossless: &BTreeMap<&str, Agg>,
    bounded: &BTreeMap<&str, Agg>,
) {
    println!("corpus            {dir}");
    println!("series measured   {n_cols}");
    println!("points            {points}");
    println!("zstd level        {}", zcost::LEVEL);
    println!();

    let show = |title: &str, t: &BTreeMap<&str, Agg>, bounded: bool| {
        println!("{title}");
        println!(
            "  {:<26} {:>12} {:>10} {:>12} {:>8}{}",
            "variant", "bytes", "B/point", "cols>=1KiB", "n/a",
            if bounded { "  max_rel_err  mono" } else { "  contract" }
        );
        let mut rows: Vec<(&&str, &Agg)> = t.iter().collect();
        rows.sort_by_key(|(_, a)| a.stored);
        for (name, a) in rows {
            if a.columns == 0 {
                println!("  {:<26} {:>12}", name, "not applicable to any series");
                continue;
            }
            let bpp = a.stored as f64 / (points.max(1)) as f64;
            let tail = if bounded {
                format!(
                    "  {:>11.2e}  {}",
                    a.max_rel_err,
                    if a.monotonicity_failures == 0 { "ok" } else { "BROKEN" }
                )
            } else {
                format!(
                    "  {}",
                    if a.contract_failures == 0 { "ok" } else { "VIOLATED" }
                )
            };
            println!(
                "  {:<26} {:>12} {:>10.4} {:>12} {:>8}{}",
                name, a.stored, bpp, a.stored_at_floor, a.inapplicable, tail
            );
        }
        println!();
    };

    show("LOSSLESS  (bit-exact on f64::to_bits)", lossless, false);
    show(
        "BOUNDED ERROR  (NOT comparable to the table above -- a decision to store\n\
         different numbers than were recorded, not a smaller encoding of the same ones)",
        bounded,
        true,
    );

    if let Some(best) = lossless
        .iter()
        .filter(|(_, a)| a.columns > 0 && a.contract_failures == 0)
        .min_by_key(|(_, a)| a.stored)
    {
        println!(
            "best lossless: {} at {:.4} B/point",
            best.0,
            best.1.stored as f64 / points.max(1) as f64
        );
    }
}

/// Timestamps and the identity column, under both layouts.
///
/// Measured together because the layout decides both, in opposite directions:
///   * time-major shares one timestamp per scrape, but needs a series-id
///     column, one entry per point.
///   * series-major repeats the timestamp per series, but gets identity free
///     from the segment header, one entry per series.
fn layout_report(c: &Corpus, groups: &[Vec<corpus::Point>], points: usize, chunk: usize) {
    let mut sm_ts: BTreeMap<&str, u64> = BTreeMap::new();
    let mut sm_off = 0usize;
    for pts in groups.iter().filter(|p| p.len() >= 2) {
        let ts: Vec<i64> = pts.iter().map(|p| p.t_ms).collect();
        for r in timestamps::measure_stream(&ts) {
            *sm_ts.entry(r.name).or_default() += r.stored_bytes as u64;
            sm_off += r.off_grid;
        }
    }

    // One timestamp per distinct scrape instant: what time-major stores.
    let mut instants: Vec<i64> = c.points.iter().map(|p| p.t_ms).collect();
    instants.sort_unstable();
    instants.dedup();
    let tm_ts: BTreeMap<&str, u64> = timestamps::measure_stream(&instants)
        .into_iter()
        .map(|r| (r.name, r.stored_bytes as u64))
        .collect();

    // Identity: time-major pays one varint series id per point, delta-coded
    // in arrival order the way a real encoder would.
    let mut sid_col = Vec::with_capacity(c.points.len() * 2);
    let mut prev = 0i64;
    for p in &c.points {
        let d = p.sid as i64 - prev;
        let z = ((d << 1) ^ (d >> 63)) as u64;
        let mut v = z;
        while v >= 0x80 {
            sid_col.push((v as u8) | 0x80);
            v >>= 7;
        }
        sid_col.push(v as u8);
        prev = p.sid as i64;
    }
    let tm_identity = zcost::zcost(&sid_col, zcost::LEVEL) as u64;
    // Series-major: a segment header per series, rank plus point count.
    let n_series = groups.iter().filter(|p| p.len() >= 2).count();
    let sm_identity = (n_series * 6) as u64;

    println!("LAYOUT  (timestamps + identity, the two things layout decides)");
    println!("  {} distinct scrape instants over {} points, {} series",
             instants.len(), points, n_series);
    println!("  {:<20} {:>14} {:>14}", "ts codec", "series-major", "time-major");
    for name in ["abs_u64", "delta_varint", "dod", "implicit"] {
        let a = sm_ts.get(name).copied().unwrap_or(0) + sm_identity;
        let b = tm_ts.get(name).copied().unwrap_or(0) + tm_identity;
        println!("  {:<20} {:>14} {:>14}", name, a, b);
    }
    println!("  {:<20} {:>14} {:>14}", "  of which identity", sm_identity, tm_identity);
    println!("  implicit off-grid points, series-major: {sm_off}");
    println!();

    // Series-major can delta a value against the previous reading of the same
    // counter. Time-major cannot: the previous value in arrival order belongs
    // to a different series, so a delta against it is noise.
    let mut sm_values = 0u64;
    for pts in groups.iter().filter(|p| p.len() >= 2) {
        let vals: Vec<f64> = pts.iter().map(|p| p.value()).collect();
        let is_counter = false; // monotonicity is not part of a size comparison
        let m = if chunk >= vals.len() {
            values::measure_all(&vals, is_counter)
        } else {
            values::measure_chunked(&vals, is_counter, chunk)
        };
        let best = m
            .into_iter()
            .filter(|m| matches!(m.contract, Contract::Lossless) && m.applicable && m.honoured_contract)
            .map(|m| m.stored_bytes as u64)
            .min()
            .unwrap_or(0);
        sm_values += best;
    }
    // Time-major sees the whole arrival stream, chunked into blocks the same way.
    let arrival: Vec<f64> = c.points.iter().map(|p| p.value()).collect();
    let tm_measured = if chunk == usize::MAX {
        values::measure_all(&arrival, false)
    } else {
        // A time-major block holds `block_points` consecutive arrivals.
        values::measure_chunked(&arrival, false, chunk.saturating_mul(groups.len()).max(2))
    };
    let tm_values = tm_measured
        .into_iter()
        .filter(|m| matches!(m.contract, Contract::Lossless) && m.applicable && m.honoured_contract)
        .map(|m| m.stored_bytes as u64)
        .min()
        .unwrap_or(0);

    let sm_best_ts = ["dod", "implicit"]
        .iter()
        .filter_map(|n| sm_ts.get(n).copied())
        .min()
        .unwrap_or(0);
    let tm_best_ts = ["dod", "implicit"]
        .iter()
        .filter_map(|n| tm_ts.get(n).copied())
        .min()
        .unwrap_or(0);

    let sm_total = sm_values + sm_best_ts + sm_identity;
    let tm_total = tm_values + tm_best_ts + tm_identity;
    let per = |x: u64| x as f64 / points.max(1) as f64;

    println!("WHOLE BLOCK  (values + best timestamps + identity)");
    println!("  {:<20} {:>14} {:>14}", "", "series-major", "time-major");
    println!("  {:<20} {:>14} {:>14}", "values", sm_values, tm_values);
    println!("  {:<20} {:>14} {:>14}", "timestamps", sm_best_ts, tm_best_ts);
    println!("  {:<20} {:>14} {:>14}", "identity", sm_identity, tm_identity);
    println!("  {:<20} {:>14} {:>14}", "TOTAL", sm_total, tm_total);
    println!("  {:<20} {:>14.4} {:>14.4}", "B/point", per(sm_total), per(tm_total));
    let (w, r) = if sm_total < tm_total {
        ("series-major", tm_total as f64 / sm_total.max(1) as f64)
    } else {
        ("time-major", sm_total as f64 / tm_total.max(1) as f64)
    };
    println!("  {w} wins by {r:.2}x");
    println!();
}
