//! Emit a complete SigNoz-shaped row per log record as JSONEachRow, including
//! template_id and extracted variables, so every ClickHouse schema variant
//! can be populated from one staging table.
//!
//! `cargo run --release -p logpress-codec --example emit_rows -- <log> <out.jsonl> <templates.jsonl> <service>`
use logpress_codec::drain::{Miner, Parsed};
use std::io::{BufRead, BufWriter, Write};

const CROCKFORD: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// Deterministic PRNG so runs are reproducible.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

fn ulid(rng: &mut Rng, ms: u64) -> (String, [u8; 16]) {
    let mut s = Vec::with_capacity(26);
    let mut v = ms;
    let mut head = [0u8; 10];
    for i in (0..10).rev() {
        head[i] = CROCKFORD[(v % 32) as usize];
        v /= 32;
    }
    s.extend_from_slice(&head);
    let mut raw = [0u8; 16];
    raw[..6].copy_from_slice(&ms.to_be_bytes()[2..]);
    for (i, slot) in raw.iter_mut().enumerate() {
        let r = rng.next();
        if i >= 6 {
            *slot = (r & 0xff) as u8;
        }
        s.push(CROCKFORD[(r % 32) as usize]);
    }
    s.truncate(26);
    (String::from_utf8(s).unwrap(), raw)
}

fn esc(s: &str, o: &mut String) {
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
}

fn severity(body: &str) -> (&'static str, i32) {
    let head = &body[..body.len().min(80)];
    for (n, v) in [
        ("TRACE", 1),
        ("DEBUG", 5),
        ("INFO", 9),
        ("WARN", 13),
        ("ERROR", 17),
        ("FATAL", 21),
    ] {
        if head.contains(n) {
            return (n, v);
        }
    }
    ("INFO", 9)
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let service = a.get(4).cloned().unwrap_or_else(|| "synthetic".into());

    let mut miner = Miner::default();
    let mut rng = Rng(0x2026_0818_dead_beef);
    // "-" means stdout, so a multi-gigabyte corpus can be piped straight into
    // clickhouse-client without ever materialising the JSONL on disk.
    let sink: Box<dyn Write> = if a[2] == "-" {
        Box::new(std::io::stdout())
    } else {
        Box::new(std::fs::File::create(&a[2]).unwrap())
    };
    let mut out = BufWriter::with_capacity(1 << 22, sink);
    let fingerprint = format!("service.name={service};hash:184467440737");
    let mut ms: u64 = 1_700_000_000_000;
    let mut line = String::with_capacity(4096);
    let mut n_records = 0u64;

    let f = std::fs::File::open(&a[1]).unwrap();
    let mut rdr = std::io::BufReader::with_capacity(1 << 22, f);
    let mut pending: Option<String> = None;
    let mut buf = String::new();
    loop {
        buf.clear();
        let n = rdr.read_line(&mut buf).unwrap();
        let eof = n == 0;
        let trimmed = buf.strip_suffix('\n').unwrap_or(&buf);
        if let Some(p) = pending.as_mut() {
            if !eof && (trimmed.starts_with(' ') || trimmed.starts_with('\t')) {
                p.push('\n');
                p.push_str(trimmed);
                continue;
            }
        }
        let Some(r) = pending.take() else {
            if eof {
                break;
            }
            pending = Some(trimmed.to_string());
            continue;
        };
        let r = &r;
        n_records += 1;
        ms += 1;
        let ns = ms * 1_000_000;
        let (sev_text, sev_num) = severity(r);
        let (id_str, id_raw) = ulid(&mut rng, ms);

        let (head, frames) = match r.split_once('\n') {
            Some((h, f)) => (h, Some(f)),
            None => (r.as_str(), None),
        };
        let (tid, vars) = match miner.parse(&service, sev_num, head) {
            Parsed::Template {
                template_id,
                wildcards,
                markers,
            } => {
                let mut v: Vec<String> = wildcards;
                v.extend(markers.into_iter().map(|m| m.raw));
                if let Some(f) = frames {
                    v.push(f.to_string());
                }
                (template_id + 1, v)
            }
            Parsed::Overflow => (0, vec![r.clone()]),
        };

        line.clear();
        line.push_str("{\"ts_bucket_start\":");
        line.push_str(&((ns / 1_000_000_000) / 1800 * 1800).to_string());
        line.push_str(",\"resource_fingerprint\":\"");
        line.push_str(&fingerprint);
        line.push_str("\",\"timestamp\":");
        line.push_str(&ns.to_string());
        line.push_str(",\"observed_timestamp\":");
        line.push_str(&ns.to_string());
        line.push_str(",\"id\":\"");
        line.push_str(&id_str);
        // Hex, so ClickHouse can unhex() it into a true FixedString(16).
        // JSON \u escapes would re-encode bytes >= 0x80 as multi-byte UTF-8
        // and silently change the length.
        line.push_str("\",\"id_hex\":\"");
        for b in id_raw {
            line.push_str(&format!("{b:02x}"));
        }
        line.push_str("\",\"severity_text\":\"");
        line.push_str(sev_text);
        line.push_str("\",\"severity_number\":");
        line.push_str(&sev_num.to_string());
        line.push_str(",\"template_id\":");
        line.push_str(&tid.to_string());
        line.push_str(",\"body\":\"");
        esc(r, &mut line);
        line.push_str("\",\"vars\":[");
        for (i, v) in vars.iter().enumerate() {
            if i > 0 {
                line.push(',');
            }
            line.push('"');
            esc(v, &mut line);
            line.push('"');
        }
        line.push_str("]}");
        writeln!(out, "{line}").unwrap();

        if eof {
            break;
        }
        pending = Some(trimmed.to_string());
    }
    out.flush().unwrap();

    let mut tf = BufWriter::new(std::fs::File::create(&a[3]).unwrap());
    for t in miner.templates() {
        let mut e = String::new();
        esc(&t.text, &mut e);
        writeln!(
            tf,
            "{{\"template_id\":{},\"template_text\":\"{}\"}}",
            t.id + 1,
            e
        )
        .unwrap();
    }
    tf.flush().unwrap();
    eprintln!(
        "records={} templates={}",
        n_records,
        miner.templates().len()
    );
}
