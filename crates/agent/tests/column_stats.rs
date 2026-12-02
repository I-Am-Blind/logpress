//! Tests `logpress stats --columns`: that its cross-tabulation accounts for
//! every column and every stored byte, and that no column is attributed to
//! an encoding it did not choose.
//!
//! The JSON shape is a contract: `by_role`, `by_vtype`, `columns`, and
//! `unaccounted_bytes` are read by an external storage-measurement harness.

mod common;

use serde_json::Value;
use std::path::{Path, PathBuf};

/// A log with enough shape to exercise several encodings: run-structured
/// request ids, addresses, durations, sizes and free text.
fn write_sample_log(dir: &Path) -> PathBuf {
    let path = dir.join("sample.log");
    let mut out = String::with_capacity(1 << 20);
    let mut rng: u64 = 0x243f_6a88_85a3_08d3;
    let mut next = move || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    for i in 0..8000u32 {
        let req = i / 8;
        let r = next();
        let sec = (i / 100) % 60;
        match i % 3 {
            0 => out.push_str(&format!(
                "2026-08-14T22:13:{sec:02}.{:03}Z INFO api [req-{req:08x}] {}.{}.{}.{} \
                 \"GET /v2/items/detail HTTP/1.1\" status: 200 len: {} time: 0.{:04}\n",
                i % 1000,
                10 + (r % 3),
                (r >> 8) % 255,
                (r >> 16) % 255,
                (r >> 24) % 255,
                1500 + (r % 900),
                r % 10000
            )),
            1 => out.push_str(&format!(
                "2026-08-14T22:13:{sec:02}.{:03}Z WARN worker [req-{req:08x}] claim for \
                 instance {:032x} on node cn-{} took {} ms\n",
                i % 1000,
                (r as u128).wrapping_mul(0x9e37_79b9_7f4a_7c15),
                r % 40,
                r % 5000
            )),
            _ => out.push_str(&format!(
                "2026-08-14T22:13:{sec:02}.{:03}Z ERROR store [req-{req:08x}] flush of \
                 {} bytes failed after {}s: disk {} is full\n",
                i % 1000,
                r % 1_000_000,
                r % 30,
                r % 8
            )),
        }
    }
    std::fs::write(&path, out).expect("write the sample log");
    path
}

/// A store with that log in it, and both renderings of its column report.
fn a_store_and_its_report() -> (tempfile::TempDir, Value, String) {
    let dir = tempfile::tempdir().expect("tempdir");
    let log = write_sample_log(dir.path());
    let data = dir.path().join("data");

    let ingest = common::logpress()
        .arg("--data")
        .arg(&data)
        .arg("ingest-file")
        .arg(&log)
        .output()
        .expect("run ingest-file");
    assert!(
        ingest.status.success(),
        "{}",
        String::from_utf8_lossy(&ingest.stderr)
    );

    let columns = |json: bool| {
        let mut c = common::logpress();
        c.arg("--data").arg(&data).arg("stats").arg("--columns");
        if json {
            c.arg("--json");
        }
        let out = c.output().expect("run stats --columns");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).expect("stats output is utf-8")
    };
    let json: Value = serde_json::from_str(&columns(true)).expect("stats --json is json");
    (dir, json, columns(false))
}

fn u(v: &Value, key: &str) -> u64 {
    v[key]
        .as_u64()
        .unwrap_or_else(|| panic!("{key} is missing or not a number in {v}"))
}

fn rows<'a>(v: &'a Value, key: &str) -> &'a Vec<Value> {
    v[key]
        .as_array()
        .unwrap_or_else(|| panic!("{key} is missing or not an array"))
}

fn total(v: &Value, key: &str, field: &str) -> u64 {
    rows(v, key).iter().map(|r| u(r, field)).sum()
}

/// `role x encoding` is the full cross-tabulation; `by_role` and `by_vtype`
/// are projections of it and must sum to the same totals.
#[test]
fn role_by_encoding_accounts_for_every_column_and_every_byte() {
    let (_dir, j, _) = a_store_and_its_report();
    let stored = u(&j, "stored_bytes");
    let columns = u(&j, "columns");
    assert!(columns > 0, "the fixture stored no columns");

    assert_eq!(total(&j, "by_role_vtype", "stored_bytes"), stored);
    assert_eq!(total(&j, "by_role_vtype", "columns"), columns);
    assert_eq!(total(&j, "by_role", "stored_bytes"), stored);
    assert_eq!(total(&j, "by_role", "columns"), columns);

    // The encoding table is the one projection that doesn't cover
    // everything, so it has to say by how much.
    assert_eq!(
        total(&j, "by_vtype", "stored_bytes") + u(&j, "untyped_stored_bytes"),
        stored
    );
    assert_eq!(
        total(&j, "by_vtype", "columns") + u(&j, "untyped_columns"),
        columns
    );
    assert!(
        u(&j, "untyped_columns") > 0,
        "a store with no untyped columns cannot show that they are excluded"
    );
}

/// Checks both halves of the same mistake: nothing named `other`, and every
/// named row belongs to a role that picks an encoding.
#[test]
fn only_the_roles_that_choose_an_encoding_appear_under_one() {
    let (_dir, j, text) = a_store_and_its_report();

    for r in rows(&j, "by_vtype") {
        assert_ne!(
            r["name"].as_str(),
            Some("other"),
            "an unnamed value type reached the encoding table: {r}"
        );
    }
    for r in rows(&j, "by_role_vtype") {
        let name = r["name"].as_str().expect("every row is named");
        match r["vtype"].is_null() {
            // An untyped role's name is bare, e.g. `dict`, not `dict:const`.
            true => assert!(
                !name.contains(':'),
                "{name} is untyped and is spelled like a pair"
            ),
            false => {
                assert!(name.contains(':'), "{name} is typed and has no encoding");
                assert!(!name.ends_with(":other"), "{name} names no known encoding");
            }
        }
    }

    // And the same in the rendering a person reads.
    let encoding = text
        .split("\nby encoding")
        .nth(1)
        .expect("the text output has an encoding table")
        .split("\nby role x encoding")
        .next()
        .expect("the encoding table is followed by the cross-tabulation");
    assert!(
        !encoding.split_whitespace().any(|w| w == "other"),
        "the encoding table still has an `other` row:\n{encoding}"
    );
    assert!(
        text.contains("\nby role x encoding\n"),
        "the cross-tabulation is missing from the text output:\n{text}"
    );
}

/// Checks the keys an external harness reads are still present and still
/// mean what it assumes: tables are sorted biggest first.
#[test]
fn the_json_the_storage_harness_reads_is_unchanged() {
    let (_dir, j, _) = a_store_and_its_report();
    for key in [
        "data_dir",
        "blocks",
        "events",
        "columns",
        "payload_bytes",
        "header_bytes",
        "stored_bytes",
        "unaccounted_bytes",
        "by_role",
        "by_vtype",
    ] {
        assert!(!j[key].is_null(), "{key} is missing from stats --columns");
    }
    for key in ["by_role", "by_vtype", "by_role_vtype"] {
        let sizes: Vec<u64> = rows(&j, key).iter().map(|r| u(r, "stored_bytes")).collect();
        assert!(
            sizes.windows(2).all(|w| w[0] >= w[1]),
            "{key} is not sorted biggest first: {sizes:?}"
        );
        for r in rows(&j, key) {
            for field in [
                "name",
                "columns",
                "stored_bytes",
                "raw_bytes",
                "pct_of_stored",
            ] {
                assert!(!r[field].is_null(), "{key} row is missing {field}: {r}");
            }
        }
    }
    // `code` is on the two one-dimensional tables; the cross-tabulation
    // carries the `role`/`vtype` pair instead.
    for key in ["by_role", "by_vtype"] {
        assert!(!rows(&j, key)[0]["code"].is_null());
    }
    assert!(!rows(&j, "by_role_vtype")[0]["role"].is_null());
}
