//! Tests `logpress advise` against its own measurements and against a real
//! ingest, driving the shipped binary instead of calling the module in
//! process.
//!
//! The load-bearing assertions:
//!
//!  * the recommended configuration is the smallest it measured, across both
//!    sweeps and the baseline;
//!  * the per-column "best" is the minimum of that column's measured
//!    candidates, and the claimed saving is the measured difference;
//!  * the bytes attributed to the shipped defaults match a real
//!    `ingest-file` run, so the advisor's in-memory ingest hasn't drifted
//!    from `ingest::ingest_file`.

mod common;

use serde_json::Value;
use std::path::{Path, PathBuf};

/// A deterministic log with the shapes the column selector has candidates for:
/// front-codable timestamps, a request id repeated across the lines one request
/// emits, IPv4s, hex ids, small ints, large clustered ints, decimals and
/// booleans. Kept to a few thousand lines so the whole suite stays in seconds.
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
    for i in 0..6000u32 {
        // Eight lines per request, so the request id genuinely has runs.
        let req = i / 8;
        let r = next();
        let sec = (i / 100) % 60;
        let ms = i % 1000;
        match i % 4 {
            0 => out.push_str(&format!(
                "2023-11-14T22:13:{sec:02}.{ms:03}Z INFO  nova.api [req-{:08x}-b381-4ae9-92d2-8b08e9f9f4c0] {}.{}.{}.{} \"GET /v2/servers/detail HTTP/1.1\" status: 200 len: {} time: 0.{:04}\n",
                req,
                10 + (r % 3),
                (r >> 8) % 255,
                (r >> 16) % 255,
                (r >> 24) % 255,
                1500 + (r % 900),
                r % 10000
            )),
            1 => out.push_str(&format!(
                "2023-11-14T22:13:{sec:02}.{ms:03}Z INFO  nova.compute [req-{:08x}-b381-4ae9-92d2-8b08e9f9f4c0] claim successful for instance {:032x} on node cn-{} using {} MB\n",
                req,
                (r as u128) * 0x9e37_79b9_7f4a_7c15,
                r % 24,
                512 + (r % 32) * 64
            )),
            2 => out.push_str(&format!(
                "2023-11-14T22:13:{sec:02}.{ms:03}Z WARN  nova.scheduler [req-{:08x}-b381-4ae9-92d2-8b08e9f9f4c0] retrying at ts {} attempt {} forced={}\n",
                req,
                1_700_000_000_000u64 + i as u64,
                r % 5,
                r % 2 == 0
            )),
            _ => out.push_str(&format!(
                "2023-11-14T22:13:{sec:02}.{ms:03}Z ERROR nova.volume [req-{:08x}-b381-4ae9-92d2-8b08e9f9f4c0] detach failed for volume {} after {}ms\n",
                req,
                (r >> 3) % 40,
                (r >> 5) % 900
            )),
        }
    }
    std::fs::write(&path, out).unwrap();
    path
}

fn advise(args: &[&str]) -> Value {
    let out = common::logpress()
        .arg("advise")
        .args(args)
        .arg("--json")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "advise {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "advise did not emit JSON ({e}): {}",
            String::from_utf8_lossy(&out.stdout)
        )
    })
}

fn u64_at(v: &Value, path: &str) -> u64 {
    let mut cur = v;
    for k in path.split('.') {
        cur = &cur[k];
    }
    cur.as_u64()
        .unwrap_or_else(|| panic!("{path} is not a u64: {cur}"))
}

/// Small, fast, and enough configurations to have something to choose between.
/// The advisor always adds the shipped defaults to whatever is asked for.
fn fast(log: &Path) -> Vec<&str> {
    vec![
        log.to_str().unwrap(),
        "--block-sizes",
        "2048,8192",
        "--zstd-levels",
        "3",
    ]
}

#[test]
fn runs_on_a_small_sample_and_measures_something() {
    let dir = tempfile::tempdir().unwrap();
    let log = write_sample_log(dir.path());
    let r = advise(&fast(&log));

    assert_eq!(u64_at(&r, "records"), 6000);
    assert!(
        u64_at(&r, "sample_bytes") > 500_000,
        "sample bytes: {}",
        r["sample_bytes"]
    );
    assert!(!r["sample_truncated"].as_bool().unwrap());
    assert!(u64_at(&r, "encoding.blocks_analysed") >= 1);
    assert!(
        u64_at(&r, "encoding.columns_analysed") >= 4,
        "expected several typed columns, got {}",
        r["encoding.columns_analysed"]
    );
    assert!(!r["encoding"]["kinds"].as_array().unwrap().is_empty());
    assert!(r["block_size_sweep"].as_array().unwrap().len() >= 3);
    assert!(!r["zstd_level_sweep"].as_array().unwrap().is_empty());
    assert!(u64_at(&r, "baseline.stored_bytes") > 0);

    // Every sweep row must be a real ingest of every record, not a partial one.
    for row in r["block_size_sweep"]
        .as_array()
        .unwrap()
        .iter()
        .chain(r["zstd_level_sweep"].as_array().unwrap())
    {
        assert_eq!(
            row["events"].as_u64().unwrap(),
            6000,
            "row did not ingest everything: {row}"
        );
        assert!(row["stored_bytes"].as_u64().unwrap() > 0);
        assert!(row["blocks"].as_u64().unwrap() >= 1);
    }
}

#[test]
fn recommendation_is_the_smallest_configuration_it_measured() {
    let dir = tempfile::tempdir().unwrap();
    let log = write_sample_log(dir.path());
    let r = advise(&fast(&log));

    let mut measured: Vec<(u64, u64, i64)> = Vec::new();
    for row in r["block_size_sweep"]
        .as_array()
        .unwrap()
        .iter()
        .chain(r["zstd_level_sweep"].as_array().unwrap())
        .chain(std::iter::once(&r["baseline"]))
    {
        measured.push((
            row["stored_bytes"].as_u64().unwrap(),
            row["max_events"].as_u64().unwrap(),
            row["zstd_level"].as_i64().unwrap(),
        ));
    }
    let smallest = measured.iter().map(|m| m.0).min().unwrap();
    let rec = &r["recommendation"];
    assert_eq!(
        rec["stored_bytes"].as_u64().unwrap(),
        smallest,
        "recommended {} bytes but measured a smaller {smallest}; all measurements: {measured:?}",
        rec["stored_bytes"]
    );
    // And the recommended pair must be one it really ran, not an interpolation.
    let pair = (
        rec["max_events"].as_u64().unwrap(),
        rec["zstd_level"].as_i64().unwrap(),
    );
    assert!(
        measured
            .iter()
            .any(|m| (m.1, m.2) == pair && m.0 == smallest),
        "recommended {pair:?} is not among the measured configurations {measured:?}"
    );

    // The claimed saving is arithmetic on two measurements, not a guess.
    let base = rec["baseline_stored_bytes"].as_u64().unwrap();
    assert_eq!(
        rec["saving_bytes"].as_i64().unwrap(),
        base as i64 - smallest as i64
    );
    assert!(
        rec["saving_bytes"].as_i64().unwrap() >= 0,
        "the defaults are always in the sweep"
    );
}

/// The JSON carries every candidate's measured cost, so this is checkable,
/// not just taken on the tool's own word.
#[test]
fn per_column_best_is_the_minimum_of_what_it_measured() {
    let dir = tempfile::tempdir().unwrap();
    let log = write_sample_log(dir.path());
    let mut a = fast(&log);
    a.extend(["--top", "0"]); // every analysed column, not just the worst
    let r = advise(&a);

    let cols = r["encoding"]["columns"].as_array().unwrap();
    assert!(!cols.is_empty(), "no columns analysed");
    for c in cols {
        let cands = c["candidates"].as_array().unwrap();
        assert!(
            cands.len() >= 2,
            "a column with nothing to compare against: {c}"
        );

        // "best" is the smallest candidate that is not the chosen encoding.
        let smallest_other = cands
            .iter()
            .filter(|k| !k["same_encoding"].as_bool().unwrap())
            .map(|k| k["bytes"].as_u64().unwrap())
            .min()
            .unwrap();
        let best = c["best_bytes"].as_u64().unwrap();
        assert_eq!(
            best, smallest_other,
            "reported best is not the smallest measured: {c}"
        );
        assert!(
            cands
                .iter()
                .any(|k| k["encoding"] == c["best"] && k["bytes"].as_u64().unwrap() == best),
            "the named best encoding is not one it measured: {c}"
        );
        // And it must genuinely be a different encoding from the one chosen.
        assert!(
            cands
                .iter()
                .any(|k| k["encoding"] == c["best"] && !k["same_encoding"].as_bool().unwrap()),
            "best is the encoding already chosen, which is not an alternative: {c}"
        );

        // The chosen encoding is measured too, on the self-contained basis.
        let chosen_self = c["chosen_selfcontained_bytes"].as_u64().unwrap();
        let same: Vec<u64> = cands
            .iter()
            .filter(|k| k["same_encoding"].as_bool().unwrap())
            .map(|k| k["bytes"].as_u64().unwrap())
            .collect();
        assert!(
            !same.is_empty(),
            "the chosen encoding was not itself measured: {c}"
        );
        assert_eq!(chosen_self, *same.iter().min().unwrap());

        // The claimed saving is the measured difference, on the basis most
        // favourable to the selector.
        assert_eq!(
            c["saving_bytes"].as_u64().unwrap(),
            c["stored_bytes"].as_u64().unwrap().saturating_sub(best),
            "saving is not the measured difference for {c}"
        );
        assert!(c["rows"].as_u64().unwrap() > 0);
    }

    // The findings are sorted worst-first, which is what `--top` slices.
    let savings: Vec<u64> = cols
        .iter()
        .map(|c| c["saving_bytes"].as_u64().unwrap())
        .collect();
    assert!(
        savings.windows(2).all(|w| w[0] >= w[1]),
        "columns are not sorted by saving"
    );

    // A kind's per-alternative totals are over the columns where that
    // alternative was viable, so they can never claim more columns than exist.
    for k in r["encoding"]["kinds"].as_array().unwrap() {
        let cols_in_kind = k["columns"].as_u64().unwrap();
        assert!(cols_in_kind > 0);
        assert!(k["missed_columns_conservative"].as_u64().unwrap() <= cols_in_kind);
        assert!(k["missed_columns"].as_u64().unwrap() <= cols_in_kind);
        for a in k["alternatives"].as_array().unwrap() {
            assert!(
                a["viable_columns"].as_u64().unwrap() <= cols_in_kind,
                "{a} in {k}"
            );
            assert!(a["better_on"].as_u64().unwrap() <= a["viable_columns"].as_u64().unwrap());
        }
    }
}

/// `--top` bounds the per-column list in both outputs; the aggregates it is
/// drawn from stay over every column.
#[test]
fn top_bounds_the_column_list_but_not_the_aggregates() {
    let dir = tempfile::tempdir().unwrap();
    let log = write_sample_log(dir.path());

    let mut a = fast(&log);
    a.extend(["--top", "0"]);
    let all = advise(&a);
    let mut b = fast(&log);
    b.extend(["--top", "3"]);
    let few = advise(&b);

    let n_all = all["encoding"]["columns"].as_array().unwrap().len();
    let n_few = few["encoding"]["columns"].as_array().unwrap().len();
    assert!(n_all > 3, "not enough columns to test the cap: {n_all}");
    assert_eq!(n_few, 3);
    assert_eq!(
        u64_at(&all, "encoding.columns_analysed"),
        u64_at(&few, "encoding.columns_analysed"),
        "--top must not change how many columns were analysed"
    );
    assert_eq!(
        u64_at(&all, "encoding.conservative_saving_bytes"),
        u64_at(&few, "encoding.conservative_saving_bytes")
    );
    assert_eq!(n_all, u64_at(&all, "encoding.columns_analysed") as usize);
}

/// The advisor measures with its own in-memory copy of the file-ingest
/// path; if that copy drifts from `ingest::ingest_file`, every byte it
/// reports is about a pipeline that doesn't exist.
#[test]
fn baseline_bytes_match_a_real_ingest_file_run() {
    let dir = tempfile::tempdir().unwrap();
    let log = write_sample_log(dir.path());
    let data = dir.path().join("data");

    let ingest = common::logpress()
        .arg("--data")
        .arg(&data)
        .arg("ingest-file")
        .arg(&log)
        .output()
        .unwrap();
    assert!(
        ingest.status.success(),
        "{}",
        String::from_utf8_lossy(&ingest.stderr)
    );

    let stats = common::logpress()
        .arg("--data")
        .arg(&data)
        .arg("stats")
        .arg("--json")
        .output()
        .unwrap();
    assert!(stats.status.success());
    let s: Value = serde_json::from_slice(&stats.stdout).unwrap();

    let r = advise(&[
        log.to_str().unwrap(),
        "--block-sizes",
        "262144",
        "--zstd-levels",
        "7",
    ]);
    assert_eq!(
        u64_at(&r, "baseline.stored_bytes"),
        s["stored_bytes"].as_u64().unwrap(),
        "the advisor's in-memory ingest has drifted from ingest_file"
    );
    assert_eq!(u64_at(&r, "baseline.events"), s["events"].as_u64().unwrap());
    assert_eq!(u64_at(&r, "baseline.blocks"), s["blocks"].as_u64().unwrap());

    // And the raw side: `ingest-file` prints the text bytes it consumed, the
    // denominator of every ratio advise reports. `stats` reports a
    // different, larger figure (raw estimate plus a 24-byte envelope per
    // event), so it's not comparable here.
    let printed = String::from_utf8_lossy(&ingest.stdout);
    let raw: u64 = printed
        .split(" raw bytes)")
        .next()
        .and_then(|h| h.rsplit('(').next())
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("could not read raw bytes out of {printed:?}"));
    assert_eq!(u64_at(&r, "sample_bytes"), raw);
}

/// Typed columns, fixed-format streams, and the header must sum to exactly
/// the block; a mismatch means columns are being skipped or double-counted.
#[test]
fn analysed_and_fixed_columns_account_for_the_whole_block() {
    let dir = tempfile::tempdir().unwrap();
    let log = write_sample_log(dir.path());
    // One block, fully analysed, so the accounting is over the same bytes the
    // baseline measurement covers.
    let r = advise(&[
        log.to_str().unwrap(),
        "--block-sizes",
        "262144",
        "--zstd-levels",
        "7",
    ]);
    assert_eq!(u64_at(&r, "baseline.blocks"), 1);
    assert_eq!(u64_at(&r, "encoding.blocks_analysed"), 1);

    let typed: u64 = r["encoding"]["kinds"]
        .as_array()
        .unwrap()
        .iter()
        .map(|k| k["stored_bytes"].as_u64().unwrap())
        .sum();
    let fixed: u64 = r["encoding"]["fixed_roles"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["stored_bytes"].as_u64().unwrap())
        .sum();
    let header = u64_at(&r, "baseline.header_bytes");
    assert_eq!(
        typed + fixed + header,
        u64_at(&r, "baseline.stored_bytes"),
        "columns ({typed}) + fixed streams ({fixed}) + header ({header}) is not the block"
    );
    // The base the encoding percentages are quoted against is the typed half.
    assert_eq!(u64_at(&r, "encoding.analysed_stored_bytes"), typed);
    assert!(typed > 0 && fixed > 0);
}

#[test]
fn sample_bytes_caps_a_large_file() {
    let dir = tempfile::tempdir().unwrap();
    let log = write_sample_log(dir.path());
    let full = std::fs::metadata(&log).unwrap().len();

    let r = advise(&[
        log.to_str().unwrap(),
        "--sample-bytes",
        "64k",
        "--block-sizes",
        "8192",
        "--zstd-levels",
        "3",
    ]);
    assert!(
        r["sample_truncated"].as_bool().unwrap(),
        "64 KiB of a {full} byte file is a truncation"
    );
    assert!(u64_at(&r, "sample_bytes") < full);
    // A record boundary is respected, so the cap is approached, not undershot.
    assert!(
        u64_at(&r, "sample_bytes") >= 64 * 1024,
        "stopped short of the cap"
    );
    assert!(
        u64_at(&r, "sample_bytes") < 70 * 1024,
        "read well past the cap"
    );
    assert_eq!(u64_at(&r, "file_bytes"), full);
}

#[test]
fn text_output_names_every_section() {
    let dir = tempfile::tempdir().unwrap();
    let log = write_sample_log(dir.path());
    let out = common::logpress()
        .arg("advise")
        .arg(&log)
        .args(["--block-sizes", "8192", "--zstd-levels", "3"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout);
    for want in [
        "1. ENCODING",
        "2. BLOCK SIZE SWEEP",
        "3. ZSTD LEVEL SWEEP",
        "4. RECOMMENDATION",
    ] {
        assert!(
            text.contains(want),
            "text output is missing {want}:\n{text}"
        );
    }
    assert!(
        text.contains("LOGPRESS_BLOCK_EVENTS="),
        "no actionable setting printed:\n{text}"
    );
}

/// Real production logs, when present. Capped so this stays a test, not a
/// benchmark.
#[test]
fn runs_on_a_real_corpus_when_one_is_available() {
    let candidates = [
        "../../bench/data/lh2_Hadoop/Hadoop/Hadoop_full.log",
        "../../bench/data/lh2_OpenStack/OpenStack/OpenStack_full.log",
    ];
    let Some(path) = candidates.iter().map(Path::new).find(|p| p.exists()) else {
        eprintln!("no loghub corpus present; skipping");
        return;
    };
    let r = advise(&[
        path.to_str().unwrap(),
        "--sample-bytes",
        "2m",
        "--block-sizes",
        "16384",
        "--zstd-levels",
        "3",
        "--analyse-blocks",
        "1",
    ]);
    assert!(u64_at(&r, "records") > 1000);
    assert!(
        u64_at(&r, "encoding.columns_analysed") > 10,
        "real logs should yield many columns"
    );
    assert!(u64_at(&r, "recommendation.stored_bytes") > 0);
    // Real logs compress; if this ever fails the advisor is measuring nothing.
    assert!(
        u64_at(&r, "baseline.stored_bytes") < u64_at(&r, "sample_bytes") / 4,
        "baseline {} vs sample {}",
        r["baseline"]["stored_bytes"],
        r["sample_bytes"]
    );
}
