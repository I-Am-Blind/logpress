//! Dev helper: price the observed-time column.
//!
//! `ROLE_OBS` holds `observed_time - time` for every row, the largest column
//! in a trace store. Prints what each representation costs on a real column,
//! sizing each the way `compress_column` would: zstd at the shipped level, or
//! plain bytes when compression doesn't help. Output is JSON.
//!
//! `cargo run --release -p logpress-codec --example obs_column -- <durations.txt> [rows_per_block]`

use logpress_codec::bits::BitWriter;
use logpress_codec::block::DEFAULT_ZSTD_LEVEL;
use logpress_codec::column::{encode_str_column_no_dict, vtype_name, EncodeOpts};
use logpress_codec::hash::FxHashMap;
use logpress_codec::varint::{uvarint_len, write_svarint, write_uvarint, zigzag_encode};

/// What a block stores for a column body, following `compress_column`.
fn stored(body: &[u8]) -> usize {
    if body.len() < 64 {
        return body.len();
    }
    let z = zstd::bulk::compress(body, DEFAULT_ZSTD_LEVEL).unwrap();
    z.len().min(body.len())
}

/// A bare signed-varint vector: no tag byte, and no choice of representation.
fn shipped(vals: &[i64]) -> Vec<u8> {
    let mut out = Vec::new();
    for v in vals {
        write_svarint(&mut out, *v);
    }
    out
}

fn tagged_varint(vals: &[i64]) -> Vec<u8> {
    let mut out = vec![3]; // VT_INT
    for v in vals {
        write_svarint(&mut out, *v);
    }
    out
}

/// Minimum plus a fixed bit width, sized the way `choose_for` sizes it.
/// `None` when packing isn't smaller than plain varints; that's when the
/// encoder stops offering it.
fn frame_of_reference(vals: &[i64]) -> Option<Vec<u8>> {
    let varint_size: usize = vals.iter().map(|v| uvarint_len(zigzag_encode(*v))).sum();
    let min = *vals.iter().min()?;
    let range = (*vals.iter().max()? as i128) - (min as i128);
    let bits = if range == 0 {
        0
    } else {
        128 - (range as u128).leading_zeros()
    };
    let packed = uvarint_len(zigzag_encode(min)) + 1 + (vals.len() * bits as usize).div_ceil(8);
    if packed >= varint_size {
        return None;
    }
    let mut out = vec![9]; // VT_INT_FOR
    write_svarint(&mut out, min);
    out.push(bits as u8);
    let mut w = BitWriter::new();
    for v in vals {
        w.put_bits(((*v as i128) - (min as i128)) as u64, bits);
    }
    out.extend_from_slice(&w.finish());
    Some(out)
}

fn successive_differences(vals: &[i64]) -> Vec<u8> {
    let mut out = vec![13]; // VT_INT_DELTA
    let mut prev = 0i64;
    for v in vals {
        write_svarint(&mut out, v.wrapping_sub(prev));
        prev = *v;
    }
    out
}

/// A count per run plus the run's values. Offered only when the runs are at
/// most half the rows, the bar `encode_str_column_inner` sets.
fn run_length(vals: &[i64]) -> Option<Vec<u8>> {
    let mut runs: Vec<(u64, i64)> = Vec::new();
    for v in vals {
        match runs.last_mut() {
            Some((n, prev)) if prev == v => *n += 1,
            _ => runs.push((1, *v)),
        }
    }
    if runs.len() * 2 > vals.len() {
        return None;
    }
    let mut out = vec![12]; // VT_RLE
    write_uvarint(&mut out, runs.len() as u64);
    for (n, _) in &runs {
        write_uvarint(&mut out, *n);
    }
    let run_vals: Vec<i64> = runs.iter().map(|(_, v)| *v).collect();
    out.extend_from_slice(&tagged_varint(&run_vals));
    Some(out)
}

/// One id per row, into a table of the distinct values. Ids and table are
/// two separate columns on disk, so they're compressed separately here too;
/// the pair's total is the encoding's cost.
fn dictionary(vals: &[i64]) -> (usize, usize) {
    let mut ids: FxHashMap<i64, u32> = FxHashMap::default();
    let mut entries: Vec<i64> = Vec::new();
    let mut out = vec![1]; // VT_DICT
    for v in vals {
        let id = match ids.get(v) {
            Some(id) => *id,
            None => {
                let id = entries.len() as u32;
                ids.insert(*v, id);
                entries.push(*v);
                id
            }
        };
        write_uvarint(&mut out, id as u64);
    }
    let table = shipped(&entries);
    (out.len() + table.len(), stored(&out) + stored(&table))
}

/// Not part of the format: residuals as fixed-width big-endian bytes,
/// transposed so each value's high byte sits next to the next value's high
/// byte. Measures how much of the column is irreducible noise.
fn byte_planes(vals: &[i64]) -> Vec<u8> {
    let min = *vals.iter().min().unwrap();
    let range = (*vals.iter().max().unwrap() as i128) - (min as i128);
    let bits = (128 - (range as u128).leading_zeros()) as usize;
    let width = bits.div_ceil(8).max(1);
    let mut out = Vec::new();
    write_svarint(&mut out, min);
    out.push(width as u8);
    let residuals: Vec<[u8; 16]> = vals
        .iter()
        .map(|v| (((*v as i128) - (min as i128)) as u128).to_be_bytes())
        .collect();
    for plane in (16 - width)..16 {
        out.extend(residuals.iter().map(|r| r[plane]));
    }
    out
}

/// Largest power of ten that divides every value, capped at seconds. Same
/// rule `choose_ts_unit` uses for timestamps, applied to a signed delta.
fn unit_exponent(vals: &[i64]) -> u32 {
    for e in [9u32, 6, 3] {
        let d = 10i64.pow(e);
        if vals.iter().all(|v| v % d == 0) {
            return e;
        }
    }
    0
}

/// What the shipped column selector picks when the same values reach it the way
/// every other value column does: as text it canonicalises back to integers.
fn shipped_selector(vals: &[i64]) -> (&'static str, usize) {
    let texts: Vec<String> = vals.iter().map(|v| v.to_string()).collect();
    let refs: Vec<&str> = texts.iter().map(|s| s.as_str()).collect();
    let body = encode_str_column_no_dict(&refs, &EncodeOpts::default());
    (vtype_name(body[0]), stored(&body))
}

/// An encoding's name and, when the encoder would offer it at all, its raw and
/// stored size.
type Priced = (String, Option<(usize, usize)>);

/// One row per encoding, in the order a reader should meet them. A candidate
/// the encoder would refuse to offer is reported as "not offered" instead of
/// omitted, so the table shows its absence explicitly.
fn price(vals: &[i64], exp: u32) -> Vec<Priced> {
    let sized =
        |name: &str, body: Option<Vec<u8>>| (name.to_string(), body.map(|b| (b.len(), stored(&b))));
    let scaled: Vec<i64> = vals.iter().map(|v| v / 10i64.pow(exp)).collect();

    let mut rows = vec![
        sized("shipped: bare svarint", Some(shipped(vals))),
        sized("VT_INT", Some(tagged_varint(vals))),
        sized("VT_INT_FOR", frame_of_reference(vals)),
        sized("VT_INT_DELTA", Some(successive_differences(vals))),
        sized("VT_RLE", run_length(vals)),
    ];
    rows.push(("VT_DICT".to_string(), Some(dictionary(vals))));
    rows.push(sized("byte planes", Some(byte_planes(vals))));
    if exp > 0 {
        rows.push(sized(
            &format!("1e{exp} divisor, then VT_INT"),
            Some(tagged_varint(&scaled)),
        ));
        rows.push(sized(
            &format!("1e{exp} divisor, then VT_INT_FOR"),
            frame_of_reference(&scaled),
        ));
        rows.push(sized(
            &format!("1e{exp} divisor, then VT_INT_DELTA"),
            Some(successive_differences(&scaled)),
        ));
    }
    rows
}

fn json_string(s: &str) -> String {
    format!("{:?}", s)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let path = args
        .get(1)
        .expect("usage: obs_column <durations.txt> [rows_per_block]");
    let per_block: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(65_536);

    let text = std::fs::read_to_string(path).unwrap();
    let vals: Vec<i64> = text
        .split_ascii_whitespace()
        .map(|s| s.parse().expect("one integer per line"))
        .collect();
    assert!(!vals.is_empty(), "no values in {path}");

    let blocks: Vec<&[i64]> = vals.chunks(per_block).collect();
    // One divisor for the whole column, not one per block: a block can only
    // ever divide by more, so this is the conservative reading of what a
    // divisor is worth.
    let exp = unit_exponent(&vals);
    let priced: Vec<Vec<Priced>> = blocks.iter().map(|b| price(b, exp)).collect();
    // Summed over blocks: a column is priced per block, and a store pays the
    // sum. A candidate not offered on one block isn't offered at all.
    let totals: Vec<Priced> = priced[0]
        .iter()
        .enumerate()
        .map(|(i, (name, _))| {
            let cost = priced.iter().try_fold((0usize, 0usize), |acc, rows| {
                rows[i].1.map(|(raw, st)| (acc.0 + raw, acc.1 + st))
            });
            (name.clone(), cost)
        })
        .collect();
    let distinct: std::collections::HashSet<i64> = vals.iter().copied().collect();
    let (pick, pick_bytes) = shipped_selector(blocks[0]);

    println!("{{");
    println!("  \"rows\": {},", vals.len());
    println!("  \"blocks\": {},", blocks.len());
    println!("  \"rows_per_block\": {per_block},");
    println!("  \"distinct_values\": {},", distinct.len());
    println!("  \"unit_exponent\": {exp},");
    println!("  \"selector_pick_on_block_0\": {},", json_string(pick));
    println!("  \"selector_bytes_on_block_0\": {pick_bytes},");
    println!("  \"candidates\": {{");
    for (i, (name, cost)) in totals.iter().enumerate() {
        let comma = if i + 1 == totals.len() { "" } else { "," };
        let body = match cost {
            Some((raw, st)) => format!(
                "{{\"raw\": {raw}, \"stored\": {st}, \"bytes_per_row\": {:.4}}}",
                *st as f64 / vals.len() as f64
            ),
            None => "\"not offered\"".to_string(),
        };
        println!("    {}: {body}{comma}", json_string(name));
    }
    println!("  }}");
    println!("}}");
}
