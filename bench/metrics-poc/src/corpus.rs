//! Reading the canonical corpus.
//!
//! JSON Lines in scrape arrival order, produced by
//! `bench/metrics-corpus/build_corpus.py`. Arrival order must stay preserved:
//! grouping by series here would decide the series-major vs. time-major
//! question in the reader instead of in the measurement.
//!
//! Values are read from the `b` field, the IEEE-754 bit pattern, never from the
//! decimal `v` field: two different f64 values can print identically, so a
//! losslessness claim checked against printed forms could pass a lossy codec.

use std::collections::HashMap;
use std::io::{BufRead, BufReader};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Counter,
    Gauge,
}

/// Fields beyond `kind` are read by the label harness, which lands next.
#[allow(dead_code)]
pub struct Series {
    pub sid: u32,
    pub name: String,
    pub target: String,
    pub kind: Kind,
    pub labels: Vec<(String, String)>,
}

/// One point, exactly as it arrived.
#[derive(Clone, Copy)]
pub struct Point {
    pub sid: u32,
    /// Read by the timestamp harness, which lands next.
    #[allow(dead_code)]
    pub t_ms: i64,
    pub bits: u64,
}

impl Point {
    pub fn value(&self) -> f64 {
        f64::from_bits(self.bits)
    }
}

pub struct Corpus {
    pub series: Vec<Series>,
    /// Arrival order. Not sorted, not grouped.
    pub points: Vec<Point>,
}

impl Corpus {
    pub fn load(dir: &str) -> std::io::Result<Corpus> {
        let series = load_series(&format!("{dir}/series.jsonl"))?;
        let points = load_points(&format!("{dir}/corpus.jsonl"))?;
        Ok(Corpus { series, points })
    }

    /// Points grouped by series, each group in arrival (hence time) order.
    ///
    /// A view for the codecs that need consecutive points of one series:
    /// delta, delta-of-delta, XOR.
    pub fn by_series(&self) -> Vec<Vec<Point>> {
        let mut out: Vec<Vec<Point>> = vec![Vec::new(); self.series.len()];
        for p in &self.points {
            out[p.sid as usize].push(*p);
        }
        out
    }
}

fn field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    // Not a JSON parser: the four fields wanted are flat scalars, and the
    // input shape is fixed to build_corpus.py's output.
    let pat = format!("\"{key}\":");
    let i = line.find(&pat)? + pat.len();
    let rest = &line[i..];
    let rest = rest.strip_prefix('"').unwrap_or(rest);
    let end = rest.find(['"', ',', '}']).unwrap_or(rest.len());
    Some(&rest[..end])
}

fn load_points(path: &str) -> std::io::Result<Vec<Point>> {
    let f = BufReader::with_capacity(1 << 20, std::fs::File::open(path)?);
    let mut out = Vec::new();
    for line in f.lines() {
        let line = line?;
        if line.is_empty() {
            continue;
        }
        let (Some(sid), Some(t), Some(b)) =
            (field(&line, "sid"), field(&line, "t"), field(&line, "b"))
        else {
            continue;
        };
        let bits = u64::from_str_radix(b.trim_start_matches("0x"), 16).unwrap_or(0);
        out.push(Point {
            sid: sid.parse().unwrap_or(0),
            t_ms: t.parse().unwrap_or(0),
            bits,
        });
    }
    Ok(out)
}

fn load_series(path: &str) -> std::io::Result<Vec<Series>> {
    let f = BufReader::with_capacity(1 << 20, std::fs::File::open(path)?);
    let mut by_sid: HashMap<u32, Series> = HashMap::new();
    let mut max_sid = 0u32;
    for line in f.lines() {
        let line = line?;
        if line.is_empty() {
            continue;
        }
        let sid: u32 = field(&line, "sid").and_then(|s| s.parse().ok()).unwrap_or(0);
        let kind = match field(&line, "k") {
            Some("c") => Kind::Counter,
            _ => Kind::Gauge,
        };
        max_sid = max_sid.max(sid);
        by_sid.insert(
            sid,
            Series {
                sid,
                name: field(&line, "name").unwrap_or("").to_string(),
                target: field(&line, "target").unwrap_or("").to_string(),
                kind,
                labels: parse_labels(&line),
            },
        );
    }
    let mut out = Vec::with_capacity(max_sid as usize + 1);
    for sid in 0..=max_sid {
        out.push(by_sid.remove(&sid).unwrap_or(Series {
            sid,
            name: String::new(),
            target: String::new(),
            kind: Kind::Gauge,
            labels: Vec::new(),
        }));
    }
    Ok(out)
}

fn parse_labels(line: &str) -> Vec<(String, String)> {
    let Some(i) = line.find("\"labels\":{") else {
        return Vec::new();
    };
    let rest = &line[i + "\"labels\":{".len()..];
    let Some(end) = rest.find('}') else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for pair in rest[..end].split("\",\"") {
        let pair = pair.trim_matches('"');
        if let Some((k, v)) = pair.split_once("\":\"") {
            out.push((k.trim_matches('"').to_string(), v.trim_matches('"').to_string()));
        }
    }
    out
}
