//! Dev helper: show what the miner does with a log file.
//! `cargo run -p logpress-codec --example inspect -- <file> [limit]`
use logpress_codec::drain::{Miner, Parsed};
use std::collections::BTreeMap;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let path = args.get(1).expect("usage: inspect <file> [limit]");
    let limit: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(20);
    let raw = std::fs::read_to_string(path).unwrap();
    let mut lines: Vec<&str> = raw.split('\n').collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    let mut m = Miner::default();
    let mut overflow: Vec<&str> = Vec::new();
    let mut per_template: BTreeMap<u32, usize> = BTreeMap::new();
    for l in &lines {
        match m.parse("ds", 9, l) {
            Parsed::Overflow => overflow.push(l),
            Parsed::Template { template_id, .. } => {
                *per_template.entry(template_id).or_default() += 1;
            }
        }
    }
    println!(
        "lines={} overflow={} clusters={}",
        lines.len(),
        overflow.len(),
        m.cluster_count()
    );
    println!("\n-- overflow sample --");
    for l in overflow.iter().take(limit) {
        println!("  {}", &l[..l.len().min(160)]);
    }
    println!("\n-- overflow templates (sinks) --");
    for t in m.templates() {
        if t.overflow && !t.superseded {
            println!("  {:?}", t.text);
        }
    }
}
