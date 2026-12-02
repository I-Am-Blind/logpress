//! Dev helper: encode a log file into blocks and report where the bytes went.
//! `cargo run --release -p logpress-codec --example analyze -- <file> [events_per_block]`
use logpress_codec::block::*;
use logpress_codec::drain::Miner;
use logpress_codec::event::{Body, Event};
use logpress_codec::keys::KeyDict;
use std::collections::BTreeMap;

/// Same severity extraction as bench/signoz/load.py.
fn severity(body: &str) -> (&'static str, i32) {
    let head = &body[..body.len().min(80)];
    for (name, num) in [
        ("TRACE", 1),
        ("DEBUG", 5),
        ("INFO", 9),
        ("WARN", 13),
        ("ERROR", 17),
        ("FATAL", 21),
    ] {
        if head.contains(name) {
            return (name, num);
        }
    }
    ("INFO", 9)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let path = args
        .get(1)
        .expect("usage: analyze <file> [events_per_block]");
    let per_block: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(65_536);

    let text = std::fs::read_to_string(path).unwrap();
    // Fold continuation lines into the record above, the way a collector's
    // multiline rule and bench/signoz/load.py do. Both sides must see
    // byte-identical records.
    let mut lines: Vec<String> = Vec::new();
    for raw in text.split('\n') {
        if lines.last().is_some() && (raw.starts_with(' ') || raw.starts_with('\t')) {
            let last = lines.last_mut().unwrap();
            last.push('\n');
            last.push_str(raw);
        } else {
            lines.push(raw.to_string());
        }
    }
    if lines.last().map(|s| s.is_empty()).unwrap_or(false) {
        lines.pop();
    }

    let mut miner = Miner::default();
    let mut keys = KeyDict::new();
    let dicts = ZDicts::default();
    let global = logpress_codec::column::GlobalDict::default();
    let cfg = BlockConfig {
        max_events: per_block,
        ..Default::default()
    };
    let mut b = BlockBuilder::new(cfg);
    b.intern_resource(b"res", "ds");
    b.intern_scope(b"scope");

    let mut by_role: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    let mut total_stored = 0usize;
    let mut header_total = 0usize;
    let mut stack_total = 0usize;
    let mut bloom_total = 0usize;
    let mut blocks = 0usize;
    let base = 1_700_000_000_000_000_000u64;

    let flush = |b: &mut BlockBuilder,
                 by_role: &mut BTreeMap<String, (usize, usize)>,
                 total: &mut usize,
                 header: &mut usize,
                 stack: &mut usize,
                 bloom: &mut usize,
                 blocks: &mut usize| {
        if b.is_empty() {
            return;
        }
        let s = b.seal(&dicts, &global).unwrap();
        for c in &s.columns {
            let key: String = if c.role == ROLE_VAR || c.role == ROLE_ATTR {
                format!(
                    "{}:{}",
                    role_name(c.role),
                    logpress_codec::column::vtype_name(c.vtype)
                )
            } else {
                role_name(c.role).to_string()
            };
            let e = by_role.entry(key).or_default();
            e.0 += c.raw_len;
            e.1 += c.stored_len;
        }
        *total += s.payload.len();
        *header += s.header_bytes;
        *stack += s.stacks.iter().map(|(_, f)| f.len() + 8).sum::<usize>();
        *bloom += s.template_bloom.encoded_len() + s.traceid_bloom.encoded_len();
        *blocks += 1;
    };

    for (i, l) in lines.iter().enumerate() {
        let e = Event {
            time_unix_nano: base + i as u64 * 1_000_000,
            observed_time_unix_nano: base + i as u64 * 1_000_000,
            severity_number: severity(l).1,
            severity_text: severity(l).0.into(),
            body: Body::Text(l.clone()),
            ..Default::default()
        };
        b.push(&e, &mut miner, &mut keys).unwrap();
        if b.is_full() {
            flush(
                &mut b,
                &mut by_role,
                &mut total_stored,
                &mut header_total,
                &mut stack_total,
                &mut bloom_total,
                &mut blocks,
            );
            b.intern_resource(b"res", "ds");
            b.intern_scope(b"scope");
        }
    }
    flush(
        &mut b,
        &mut by_role,
        &mut total_stored,
        &mut header_total,
        &mut stack_total,
        &mut bloom_total,
        &mut blocks,
    );

    let raw = text.len();
    let grand = total_stored + stack_total + bloom_total;
    println!(
        "file            {raw} bytes, {} lines, {blocks} block(s)",
        lines.len()
    );
    println!(
        "logpress        {grand} bytes  ({:.1}x)",
        raw as f64 / grand as f64
    );
    println!("  block payload {total_stored}");
    println!("  stack table   {stack_total}");
    println!("  blooms        {bloom_total}");
    println!("  (hdr+dir incl){header_total}");
    println!("templates       {}", miner.templates().len());
    println!();
    println!(
        "{:<12} {:>12} {:>12} {:>7} {:>7}",
        "role", "raw", "stored", "ratio", "% of"
    );
    let mut rows: Vec<_> = by_role.into_iter().collect();
    rows.sort_by_key(|(_, (_, st))| std::cmp::Reverse(*st));
    for (role, (r, st)) in rows {
        println!(
            "{role:<12} {r:>12} {st:>12} {:>6.1}x {:>6.1}%",
            r as f64 / st.max(1) as f64,
            100.0 * st as f64 / grand as f64
        );
    }
}
