//! Snapshot tests for the masker + Drain miner over vendored Loghub samples.
//!
//! Checks that every templated line reconstructs byte for byte, and keeps a
//! committed snapshot of the templates each dataset produces.
//!
//! Regenerate snapshots with `UPDATE_SNAPSHOTS=1 cargo test -p logpress-codec`.

use logpress_codec::drain::{render, Miner, Parsed};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const DATASETS: &[&str] = &["Apache_2k", "HDFS_2k", "OpenSSH_2k", "Spark_2k"];

fn data_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data")
}

fn snap_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/snapshots")
}

/// Split keeping every byte: `str::lines` would eat a trailing `\r` and break
/// the byte-exactness check on a CRLF file.
fn split_lines(raw: &str) -> Vec<&str> {
    let mut v: Vec<&str> = raw.split('\n').collect();
    if v.last() == Some(&"") {
        v.pop();
    }
    v
}

struct Report {
    lines: usize,
    templated: usize,
    overflow: usize,
    live_templates: usize,
    /// live template text -> events attributed to it
    by_text: BTreeMap<String, usize>,
}

fn run(dataset: &str) -> Report {
    let raw = std::fs::read_to_string(data_dir().join(format!("{dataset}.log")))
        .unwrap_or_else(|e| panic!("missing vendored dataset {dataset}: {e}"));
    let lines = split_lines(&raw);

    let mut miner = Miner::default();
    let mut counts: BTreeMap<u32, usize> = BTreeMap::new();
    let mut templated = 0usize;
    let mut overflow = 0usize;

    for line in &lines {
        match miner.parse(dataset, 9, line) {
            Parsed::Template {
                template_id,
                wildcards,
                markers,
            } => {
                templated += 1;
                *counts.entry(template_id).or_default() += 1;

                let t = miner.template(template_id).expect("template must exist");
                assert_eq!(
                    t.var_types.len(),
                    wildcards.len() + markers.len(),
                    "{dataset}: arity disagrees with var_types for {:?}",
                    t.text
                );
                let w: Vec<&str> = wildcards.iter().map(|s| s.as_str()).collect();
                let m: Vec<&str> = markers.iter().map(|v| v.raw.as_str()).collect();
                let back = render(&t.text, w, m)
                    .unwrap_or_else(|e| panic!("{dataset}: render failed on {line:?}: {e}"));
                assert_eq!(
                    back, *line,
                    "{dataset}: NOT BYTE-EXACT\n  template: {:?}",
                    t.text
                );
            }
            Parsed::Overflow => overflow += 1,
        }
    }

    let mut by_text = BTreeMap::new();
    let mut live = 0usize;
    for t in miner.templates() {
        if t.superseded || t.overflow || t.text.is_empty() {
            continue;
        }
        live += 1;
        let n = counts.get(&t.id).copied().unwrap_or(0);
        *by_text.entry(t.text.clone()).or_default() += n;
    }

    Report {
        lines: lines.len(),
        templated,
        overflow,
        live_templates: live,
        by_text,
    }
}

fn render_snapshot(dataset: &str, r: &Report) -> String {
    let mut s = String::new();
    s.push_str(&format!("dataset: {dataset}\n"));
    s.push_str(&format!("lines: {}\n", r.lines));
    s.push_str(&format!("templated: {}\n", r.templated));
    s.push_str(&format!("overflow: {}\n", r.overflow));
    s.push_str(&format!("live_templates: {}\n", r.live_templates));
    s.push_str("---\n");
    // Sorted by events descending, then text, so the diff is stable.
    let mut rows: Vec<(&String, &usize)> = r.by_text.iter().collect();
    rows.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
    for (text, n) in rows {
        s.push_str(&format!("{n:>6}  {text}\n"));
    }
    s
}

#[test]
fn loghub_snapshots() {
    let update = std::env::var("UPDATE_SNAPSHOTS").is_ok();
    let mut failures = Vec::new();

    for ds in DATASETS {
        let r = run(ds);
        // Sanity floor: if parsing collapses, templates stop compressing.
        assert!(
            r.live_templates * 20 < r.lines,
            "{ds}: {} templates for {} lines is not a useful parse",
            r.live_templates,
            r.lines
        );

        let actual = render_snapshot(ds, &r);
        let path = snap_dir().join(format!("{ds}.snap"));
        if update {
            std::fs::write(&path, &actual).unwrap();
            continue;
        }
        match std::fs::read_to_string(&path) {
            Ok(expected) if expected == actual => {}
            Ok(expected) => {
                let el: Vec<&str> = expected.lines().collect();
                let al: Vec<&str> = actual.lines().collect();
                let first = el
                    .iter()
                    .zip(&al)
                    .position(|(a, b)| a != b)
                    .unwrap_or(el.len().min(al.len()));
                failures.push(format!(
                    "{ds}: snapshot differs at line {first}\n  expected: {:?}\n  actual:   {:?}",
                    el.get(first),
                    al.get(first)
                ));
            }
            Err(_) => failures.push(format!("{ds}: no snapshot; run UPDATE_SNAPSHOTS=1")),
        }
    }

    assert!(
        failures.is_empty(),
        "{}\n\nRegenerate with UPDATE_SNAPSHOTS=1 cargo test -p logpress-codec",
        failures.join("\n")
    );
}
