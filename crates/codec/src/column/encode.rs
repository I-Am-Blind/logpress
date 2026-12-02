//! The write path: scanning a column for typed candidates, building every
//! representation that survives, and picking one.
//!
//! Candidates are collected instead of reduced as the scan goes: the
//! decision is made on compressed size, which is not knowable until they
//! all exist.

use super::*;

/// Candidate representations still viable while scanning a column.
#[derive(Default)]
struct Candidates {
    ints: Option<Vec<i64>>,
    dec: Option<(u8, Vec<i64>)>,
    uuid: Option<(bool, Vec<[u8; 16]>)>,
    ipv4: Option<Vec<[u8; 4]>>,
    dur: Option<(&'static str, Vec<i64>)>,
    bools: Option<Vec<bool>>,
    hex: Option<(bool, Vec<Vec<u8>>)>,
}

/// Pick between varint and frame-of-reference for an integer column.
/// Returns `Some((min, bits))` when packing is smaller.
fn choose_for(ns: &[i64]) -> Option<(i64, u32)> {
    let varint_size: usize = ns.iter().map(|n| uvarint_len(zigzag_encode(*n))).sum();
    let min = *ns.iter().min()?;
    let max = *ns.iter().max()?;
    let range = (max as i128) - (min as i128);
    if !(0..(1i128 << 64)).contains(&range) {
        return None;
    }
    let bits = if range == 0 {
        0
    } else {
        128 - (range as u128).leading_zeros()
    };
    let for_size = uvarint_len(zigzag_encode(min)) + 1 + (ns.len() * bits as usize).div_ceil(8);
    if for_size < varint_size {
        Some((min, bits))
    } else {
        None
    }
}

/// The integer representations, built from one set of values.
///
/// Shared by two callers so a column of numbers is encoded the same way
/// whichever door it came in by: the string selector reaches them when a
/// column's text canonicalises to integers, and [`encode_int_column`] is
/// handed integers directly.
fn int_candidates(ns: &[i64]) -> Vec<Vec<u8>> {
    let mut out = Vec::with_capacity(3);
    if let Some((min, bits)) = choose_for(ns) {
        let mut packed = vec![VT_INT_FOR];
        write_svarint(&mut packed, min);
        packed.push(bits as u8);
        let mut w = BitWriter::new();
        for n in ns {
            w.put_bits(((*n as i128) - (min as i128)) as u64, bits);
        }
        packed.extend_from_slice(&w.finish());
        out.push(packed);
    }
    let mut plain = vec![VT_INT];
    for n in ns {
        write_svarint(&mut plain, *n);
    }
    out.push(plain);
    // Successive differences: counters, offsets and epoch millis are
    // near-monotone within a column, leaving small varints zstd can still
    // compress.
    let mut delta = vec![VT_INT_DELTA];
    let mut prev = 0i64;
    for n in ns {
        // Wrapping, so the inverse is exact for every i64 pair.
        write_svarint(&mut delta, n.wrapping_sub(prev));
        prev = *n;
    }
    out.push(delta);
    out
}

/// Encode a column that is already integers, choosing among the integer
/// representations the way a text column chooses among all of them.
///
/// The observed-time column is the one value column that arrives as numbers
/// instead of text.
///
/// Callers scale the values first where a common divisor exists. That order
/// matters: `choose_candidate` ranks on uncompressed size by default, which
/// favours bit packing, and on a millisecond clock, choosing before dividing
/// picks a packing worse than bare varints.
pub fn encode_int_column(vals: &[i64], opts: &EncodeOpts) -> Vec<u8> {
    let cands = int_candidates(vals).into_iter().map(|b| (b, 0)).collect();
    choose_candidate(cands, opts)
}

/// Encode a column of raw variable text.
///
/// The dictionary is only touched when the dictionary representation actually
/// wins, so a high-cardinality column (request ids, UUIDs) does not bloat the
/// block dictionary with values nothing else references.
pub fn encode_str_column(vals: &[&str], dict: &mut DictBuilder, opts: &EncodeOpts) -> Vec<u8> {
    encode_str_column_inner(vals, dict, true, true, opts)
}

/// Encode without offering the dictionary encoding.
///
/// The block dictionary's own body is a column, and it obviously cannot be
/// stored as references into itself.
pub fn encode_str_column_no_dict(vals: &[&str], opts: &EncodeOpts) -> Vec<u8> {
    let mut unused = DictBuilder::default();
    let out = encode_str_column_inner(vals, &mut unused, true, false, opts);
    debug_assert!(
        unused.is_empty(),
        "dictionary body must not intern anything"
    );
    out
}

/// Which typed shapes every value in the column could be, in one pass.
///
/// A field is `Some` while every value so far has parsed as that shape and
/// `None` for good once one has not, so the cost of a column that is plainly
/// text is seven cheap parses on its first value and nothing afterwards.
///
/// The `i == 0 || ...` guards are not redundant with the accumulator: a
/// column has to share one scale, one hex case and one duration unit, because
/// each is stored as a single byte in the header and a mixed column could not
/// be reproduced from it.
fn detect_shapes(vals: &[&str]) -> Candidates {
    let mut c = Candidates {
        ints: Some(Vec::with_capacity(vals.len())),
        dec: Some((0, Vec::with_capacity(vals.len()))),
        uuid: Some((false, Vec::with_capacity(vals.len()))),
        ipv4: Some(Vec::with_capacity(vals.len())),
        dur: Some(("", Vec::with_capacity(vals.len()))),
        bools: Some(Vec::with_capacity(vals.len())),
        hex: Some((false, Vec::with_capacity(vals.len()))),
    };
    for (i, v) in vals.iter().enumerate() {
        if let Some(acc) = &mut c.bools {
            match canon_bool(v) {
                Some(b) => acc.push(b),
                None => c.bools = None,
            }
        }
        if let Some(acc) = &mut c.ints {
            match canon_int(v) {
                Some(n) => acc.push(n),
                None => c.ints = None,
            }
        }
        if let Some((scale, acc)) = &mut c.dec {
            match canon_decimal(v) {
                // A column must share one scale, or "1.5" and "1.50" could not
                // both be reproduced from a single scale byte.
                Some((n, sc)) if i == 0 || *scale == sc => {
                    *scale = sc;
                    acc.push(n);
                }
                _ => c.dec = None,
            }
        }
        if let Some((upper, acc)) = &mut c.uuid {
            match canon_uuid(v) {
                Some((b, up)) if i == 0 || *upper == up => {
                    *upper = up;
                    acc.push(b);
                }
                _ => c.uuid = None,
            }
        }
        if let Some(acc) = &mut c.ipv4 {
            match canon_ipv4(v) {
                Some(b) => acc.push(b),
                None => c.ipv4 = None,
            }
        }
        if let Some((unit, acc)) = &mut c.dur {
            match canon_duration(v) {
                Some((n, u)) if i == 0 || *unit == u => {
                    *unit = u;
                    acc.push(n);
                }
                _ => c.dur = None,
            }
        }
        if let Some((upper, acc)) = &mut c.hex {
            match canon_hex(v) {
                Some((b, up)) if i == 0 || *upper == up => {
                    *upper = up;
                    acc.push(b);
                }
                _ => c.hex = None,
            }
        }
    }
    c
}

fn encode_str_column_inner(
    vals: &[&str],
    dict: &mut DictBuilder,
    allow_rle: bool,
    allow_dict: bool,
    opts: &EncodeOpts,
) -> Vec<u8> {
    let mut out = Vec::new();
    if vals.is_empty() {
        out.push(VT_CONST);
        write_bytes(&mut out, b"");
        return out;
    }

    // All-identical is by far the most common case for attribute columns.
    if vals.iter().all(|v| *v == vals[0]) {
        out.push(VT_CONST);
        write_bytes(&mut out, vals[0].as_bytes());
        return out;
    }

    let c = detect_shapes(vals);

    // Each candidate carries any extra cost it imposes on the block, so
    // nothing ambient needs threading through the recursive RLE call below.
    let mut cands: Vec<(Vec<u8>, usize)> = Vec::new();

    if let Some(bs) = c.bools {
        let mut out = vec![VT_BOOL];
        let mut w = BitWriter::new();
        for b in bs {
            w.put_bit(b);
        }
        out.extend_from_slice(&w.finish());
        cands.push((out, 0));
    }
    if let Some(ns) = c.ints {
        cands.extend(int_candidates(&ns).into_iter().map(|b| (b, 0)));
    }
    if let Some((scale, ns)) = c.dec {
        let mut out = vec![VT_DEC, scale];
        for n in ns {
            write_svarint(&mut out, n);
        }
        cands.push((out, 0));
    }
    if let Some((upper, bs)) = c.uuid {
        let mut out = vec![VT_UUID, u8::from(upper)];
        for b in bs {
            out.extend_from_slice(&b);
        }
        cands.push((out, 0));
    }
    if let Some(bs) = c.ipv4 {
        let mut out = vec![VT_IPV4];
        for b in bs {
            out.extend_from_slice(&b);
        }
        cands.push((out, 0));
    }
    if let Some((unit, ns)) = c.dur {
        let mut out = vec![VT_DUR];
        write_bytes(&mut out, unit.as_bytes());
        for n in ns {
            write_svarint(&mut out, n);
        }
        cands.push((out, 0));
    }
    if let Some((upper, bs)) = c.hex {
        let mut out = vec![VT_HEX, u8::from(upper)];
        let common = bs[0].len();
        let uniform = bs.iter().all(|b| b.len() == common);
        write_uvarint(&mut out, if uniform { common as u64 } else { 0 });
        for b in &bs {
            if !uniform {
                write_uvarint(&mut out, b.len() as u64);
            }
            out.extend_from_slice(b);
        }
        cands.push((out, 0));
    }

    if allow_rle {
        let mut runs: Vec<(usize, &str)> = Vec::new();
        for v in vals {
            match runs.last_mut() {
                Some((n, prev)) if prev == v => *n += 1,
                _ => runs.push((1, v)),
            }
        }
        if runs.len() * 2 <= vals.len() {
            let mut rle = vec![VT_RLE];
            write_uvarint(&mut rle, runs.len() as u64);
            for (n, _) in &runs {
                write_uvarint(&mut rle, *n as u64);
            }
            let run_vals: Vec<&str> = runs.iter().map(|(_, v)| *v).collect();
            rle.extend_from_slice(&encode_str_column_inner(
                &run_vals, dict, false, allow_dict, opts,
            ));
            cands.push((rle, 0));
        }
    }

    cands.push((front_encode(vals), 0));
    cands.push((raw_encode(vals), 0));

    // Priced with the ids interning would assign (first-seen order), so it can
    // be compared like the others and only actually interned if it wins.
    let distinct: HashSet<&&str> = vals.iter().collect();
    // Frozen: a column may use entries the block-wide pre-intern pass already
    // chose, but may not add its own, so dictionary contents don't depend on
    // encoding order.
    let would_add = opts.freeze_dict && distinct.iter().any(|v| !dict.contains(v));
    if allow_dict && !would_add {
        let id_width = uvarint_len((dict.len() + distinct.len()) as u64);
        let new_entry_bytes: usize = distinct
            .iter()
            .filter(|v| !dict.contains(v))
            .map(|v| uvarint_len(v.len() as u64) + v.len())
            .sum();
        let entry_cost = if opts.dict_cost_compressed {
            let mut blob = Vec::with_capacity(new_entry_bytes);
            for v in distinct.iter().filter(|v| !dict.contains(v)) {
                write_bytes(&mut blob, v.as_bytes());
            }
            zstd::bulk::compress(&blob, opts.measure_level)
                .map(|z| z.len())
                .unwrap_or(new_entry_bytes)
        } else {
            new_entry_bytes
        };
        let mut out = Vec::with_capacity(1 + vals.len() * id_width + entry_cost);
        out.push(VT_DICT);
        let mut provisional: FxHashMap<&str, u32> = FxHashMap::default();
        let mut next = dict.len() as u32;
        for v in vals {
            let id = match dict.get_id(v) {
                Some(id) => id,
                None => *provisional.entry(v).or_insert_with(|| {
                    let id = next;
                    next += 1;
                    id
                }),
            };
            write_uvarint(&mut out, id as u64);
        }
        // The candidate carries what its new entries will cost the block, so
        // the comparison against inline encodings is like for like.
        cands.push((out, entry_cost));
    }

    let winner = choose_candidate(cands, opts);
    if winner.first() == Some(&VT_DICT) {
        for v in vals {
            dict.intern(v);
        }
    }
    winner
}

/// Pick the smallest candidate, measuring compressed size for columns where it
/// matters.
///
/// Comparing candidates by uncompressed size is a proxy, and a biased one:
/// bit-packed encodings straddle byte boundaries and destroy the redundancy
/// zstd feeds on, so they can win the uncompressed comparison and lose the
/// real one.
///
/// Whether that measurement is worth making is [`EncodeOpts::measure_above_bytes`],
/// which is off by default; see the table there for why.
fn choose_candidate(mut cands: Vec<(Vec<u8>, usize)>, opts: &EncodeOpts) -> Vec<u8> {
    cands.sort_by_key(|(bytes, extra)| bytes.len() + extra);
    let smallest = cands.first().map(|(b, e)| b.len() + e).unwrap_or(0);
    if smallest < opts.measure_above_bytes || cands.len() < 2 {
        return cands
            .into_iter()
            .next()
            .map(|(b, _)| b)
            .unwrap_or_else(|| vec![VT_RAW]);
    }
    let mut best_idx = 0usize;
    let mut best_cost = usize::MAX;
    for (i, (bytes, extra)) in cands.iter().take(opts.measure_top_k).enumerate() {
        let compressed = zstd::bulk::compress(bytes, opts.measure_level)
            .map(|z| z.len())
            .unwrap_or(bytes.len());
        let total = compressed + extra;
        if total < best_cost {
            best_cost = total;
            best_idx = i;
        }
    }
    cands.swap_remove(best_idx).0
}

/// The front-coded body of a string column: each value as a shared-prefix
/// length and the suffix that follows it.
///
/// Public because it is the only front coder: callers that measure a front
/// candidate by compressing this output rely on it being the same bytes
/// `encode_str_column_inner` actually writes. A private second copy of this
/// loop would let the two drift.
pub fn front_encode(vals: &[&str]) -> Vec<u8> {
    let mut out = vec![VT_FRONT];
    let mut prev: &str = "";
    for v in vals {
        let shared = common_prefix(prev.as_bytes(), v.as_bytes());
        write_uvarint(&mut out, shared as u64);
        write_bytes(&mut out, &v.as_bytes()[shared..]);
        prev = v;
    }
    out
}

/// The raw body of a string column: each value length-prefixed, nothing shared.
///
/// Public for the same reason as [`front_encode`]. It is also the baseline
/// every other candidate is compared against, so a divergence here would
/// shift the whole comparison, not just one candidate.
pub fn raw_encode(vals: &[&str]) -> Vec<u8> {
    let mut out = vec![VT_RAW];
    for v in vals {
        write_bytes(&mut out, v.as_bytes());
    }
    out
}

/// Length of the shared prefix, truncated to a UTF-8 boundary so every stored
/// suffix stays valid UTF-8 on its own.
fn common_prefix(a: &[u8], b: &[u8]) -> usize {
    let max = a.len().min(b.len());
    let mut n = 0;
    while n < max && a[n] == b[n] {
        n += 1;
    }
    // Back off while position n splits a multi-byte sequence. n == b.len() is
    // already a boundary, and indexing there would be out of bounds.
    while n > 0 && n < b.len() && (b[n] & 0xC0) == 0x80 {
        n -= 1;
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round(vals: &[&str]) -> (u8, Vec<String>) {
        let mut dict = DictBuilder::default();
        let enc = encode_str_column(vals, &mut dict, &EncodeOpts::default());
        let g = GlobalDict::default();
        let d = decode_dict(&dict.encode(&g, &EncodeOpts::default()), &NoGlobal).unwrap();
        let back = decode_str_column(&enc, vals.len(), &d).unwrap();
        assert_eq!(back, vals, "column did not round-trip");
        (enc[0], back)
    }

    #[test]
    fn picks_const_for_uniform_column() {
        let (tag, _) = round(&["INFO", "INFO", "INFO"]);
        assert_eq!(tag, VT_CONST);
    }

    #[test]
    fn picks_int_and_survives_non_canonical() {
        assert_eq!(round(&["1", "22", "-3"]).0, VT_INT);
        // A leading zero cannot be reproduced by an integer encoding.
        let (tag, _) = round(&["007", "1", "22"]);
        assert_ne!(tag, VT_INT);
    }

    #[test]
    fn picks_decimal_only_with_uniform_scale() {
        assert_eq!(round(&["1.50", "0.25", "-3.00"]).0, VT_DEC);
        let (tag, _) = round(&["1.5", "0.25"]);
        assert_ne!(tag, VT_DEC, "mixed scale must not use a single scale byte");
    }

    #[test]
    fn picks_uuid_ipv4_duration_bool() {
        assert_eq!(
            round(&[
                "550e8400-e29b-41d4-a716-446655440000",
                "550e8400-e29b-41d4-a716-446655440001",
            ])
            .0,
            VT_UUID
        );
        assert_eq!(round(&["10.0.0.1", "192.168.1.7"]).0, VT_IPV4);
        assert_eq!(round(&["25ms", "7ms"]).0, VT_DUR);
        assert_eq!(round(&["true", "false", "true"]).0, VT_BOOL);
    }

    #[test]
    fn hex_column_halves_trace_ids() {
        // Unpredictable ids, not `i * constant`: that would have compressible
        // leading zeros and let the dictionary beat hex unfairly.
        let mut x: u64 = 0x243f_6a88_85a3_08d3;
        let vals: Vec<String> = (0..64u32)
            .map(|_| {
                let mut out = String::with_capacity(32);
                for _ in 0..2 {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    out.push_str(&format!("{x:016x}"));
                }
                out
            })
            .collect();
        let refs: Vec<&str> = vals.iter().map(|s| s.as_str()).collect();
        let (tag, _) = round(&refs);
        assert_eq!(tag, VT_HEX);
        let mut dict = DictBuilder::default();
        let enc = encode_str_column(&refs, &mut dict, &EncodeOpts::default());
        // 64 values x 32 chars = 2048 text bytes; halved plus a small header.
        assert!(
            enc.len() < 1100,
            "hex column not halved: {} bytes",
            enc.len()
        );
    }

    #[test]
    fn large_clustered_ints_use_frame_of_reference() {
        // Clustered but unordered: 41-bit values, ~8 bits of spread, arriving
        // in no particular order. Successive differences are as wide as the
        // band, so delta buys nothing and bit-packing against a base does.
        let vals: Vec<String> = (0..200u64)
            .map(|i| (1_700_000_000_000u64 + (i * 61 % 256)).to_string())
            .collect();
        let refs: Vec<&str> = vals.iter().map(|s| s.as_str()).collect();
        let (tag, _) = round(&refs);
        assert_eq!(tag, VT_INT_FOR);
        let mut dict = DictBuilder::default();
        let enc = encode_str_column(&refs, &mut dict, &EncodeOpts::default());
        assert!(
            enc.len() < 250,
            "frame-of-reference did not pay off: {} bytes",
            enc.len()
        );
    }

    #[test]
    fn monotone_ints_use_delta() {
        // Timestamps, counters, sequence numbers: successive differences are
        // tiny even though the values are large.
        let vals: Vec<String> = (0..500u64)
            .map(|i| (1_700_000_000_000u64 + i * 37).to_string())
            .collect();
        let refs: Vec<&str> = vals.iter().map(|s| s.as_str()).collect();
        let (tag, _) = round(&refs);
        assert_eq!(tag, VT_INT_DELTA);
    }

    #[test]
    fn delta_round_trips_across_the_i64_range() {
        // Wrapping arithmetic must be exactly reversible at the extremes.
        for vals in [
            vec![i64::MIN.to_string(), i64::MAX.to_string(), "0".to_string()],
            vec!["0".to_string(), i64::MIN.to_string()],
            vec![
                i64::MAX.to_string(),
                i64::MIN.to_string(),
                i64::MAX.to_string(),
            ],
        ] {
            let refs: Vec<&str> = vals.iter().map(|s| s.as_str()).collect();
            round(&refs);
        }
    }

    #[test]
    fn scattered_ints_stay_varint() {
        // Full-range random-ish values: packing would cost 8 bytes each.
        let vals: Vec<String> = [1i64, -5, 900, -70000, 3]
            .iter()
            .map(|v| v.to_string())
            .collect();
        let refs: Vec<&str> = vals.iter().map(|s| s.as_str()).collect();
        assert_eq!(round(&refs).0, VT_INT);
    }

    #[test]
    fn front_coding_collapses_sequential_timestamps() {
        let vals: Vec<String> = (0..500u32)
            .map(|i| format!("2023-11-14T22:13:{:02}.{:03}Z", i / 1000 % 60, i % 1000))
            .collect();
        let refs: Vec<&str> = vals.iter().map(|s| s.as_str()).collect();
        let (tag, _) = round(&refs);
        assert_eq!(tag, VT_FRONT);
        let mut dict = DictBuilder::default();
        let enc = encode_str_column(&refs, &mut dict, &EncodeOpts::default());
        // 500 x 24 chars is 12000 bytes raw; sharing ~18 leading bytes should
        // land nearer 4000 before zstd even sees it.
        assert!(
            enc.len() < 5000,
            "front coding did not pay off: {} bytes",
            enc.len()
        );
    }

    #[test]
    fn front_coding_handles_multibyte_boundaries() {
        // A shared prefix must never split a UTF-8 sequence.
        let vals = [
            "caf\u{e9} A",
            "caf\u{e9} B",
            "caf\u{e8} C",
            "\u{1f600}x",
            "\u{1f600}y",
        ];
        round(&vals);
    }

    /// Gate on the one front coder: when front coding wins, `front_encode`'s
    /// output must be byte for byte what `encode_str_column_inner` actually
    /// writes. Sharing the loop and `common_prefix` makes that true by
    /// construction; this test catches a divergence sharing alone cannot,
    /// such as a length cap added to one side only.
    ///
    /// The corpus uses multi-byte characters because the UTF-8 back-off is
    /// the subtlest rule in the coder, and a prefix that split a sequence
    /// would store an invalid suffix.
    #[test]
    fn front_encode_is_the_encoding_the_column_writes() {
        let vals: Vec<String> = (0..300u32)
            .map(|i| {
                format!(
                    "caf\u{e9}-2023-11-14T22:13:{:02}.{:03}Z",
                    i / 60 % 60,
                    i % 1000
                )
            })
            .collect();
        let refs: Vec<&str> = vals.iter().map(|s| s.as_str()).collect();

        let written = encode_str_column_no_dict(&refs, &EncodeOpts::default());
        assert_eq!(
            written.first(),
            Some(&VT_FRONT),
            "front has to win here or this test proves nothing"
        );
        assert_eq!(
            written,
            front_encode(&refs),
            "the encoder no longer writes what `front_encode` says it writes, so \
             `logpress advise` is now sizing an encoding that is never stored"
        );
        assert_eq!(
            decode_str_column(&written, refs.len(), &[]).unwrap(),
            refs,
            "front-coded bytes must decode back through the codec"
        );
    }

    #[test]
    fn run_length_wins_on_repeated_stretches() {
        // A request-scope reference: the same value across the lines one
        // request emits, then the next request's value.
        let vals: Vec<String> = (0..2000).map(|i| format!("req-{:016x}", i / 8)).collect();
        let refs: Vec<&str> = vals.iter().map(|s| s.as_str()).collect();
        let (tag, _) = round(&refs);
        assert_eq!(tag, VT_RLE);
        let mut dict = DictBuilder::default();
        let enc = encode_str_column(&refs, &mut dict, &EncodeOpts::default());
        // 250 runs of 8, versus 2000 values however else they were stored.
        assert!(
            enc.len() < 3000,
            "run-length did not pay off: {} bytes",
            enc.len()
        );
    }

    #[test]
    fn run_length_is_not_chosen_without_runs() {
        let vals: Vec<String> = (0..500).map(|i| format!("v{i}")).collect();
        let refs: Vec<&str> = vals.iter().map(|s| s.as_str()).collect();
        assert_ne!(round(&refs).0, VT_RLE);
    }

    #[test]
    fn run_length_round_trips_edge_shapes() {
        round(&["a"; 1000]); // one run
        round(&["a", "b", "a", "b"]); // alternating: must not pick RLE
        round(&["a", "a", "b", "b", "b", "c"]); // uneven runs
        round(&["", "", "x", "x"]); // empty strings
    }

    #[test]
    fn unrelated_strings_stay_raw() {
        let vals = ["zqx1", "8fk2", "mmv3", "pbt4"];
        assert_eq!(round(&vals).0, VT_RAW);
    }

    #[test]
    fn mixed_units_fall_back() {
        let (tag, _) = round(&["25ms", "7s"]);
        assert_ne!(tag, VT_DUR);
    }

    #[test]
    fn dictionary_only_when_values_repeat() {
        let repeating: Vec<&str> = ["a", "b", "a", "b", "a", "b"].to_vec();
        assert_eq!(round(&repeating).0, VT_DICT);
        let unique = ["q1x", "q2y", "q3z", "q4w"];
        assert_eq!(round(&unique).0, VT_RAW);
    }

    #[test]
    fn high_cardinality_column_does_not_touch_the_dictionary() {
        let mut dict = DictBuilder::default();
        let vals = ["aa1", "bb2", "cc3", "dd4"];
        encode_str_column(&vals, &mut dict, &EncodeOpts::default());
        assert!(
            dict.is_empty(),
            "raw column must not pollute the block dictionary"
        );
    }

    #[test]
    fn empty_and_edge_strings_round_trip() {
        round(&["", "x", ""]);
        round(&["", ""]);
        round(&["with space", "tab\there", "nl\nthere"]);
        let mut dict = DictBuilder::default();
        let enc = encode_str_column(&[], &mut dict, &EncodeOpts::default());
        assert!(decode_str_column(&enc, 0, &[]).unwrap().is_empty());
    }

    /// The selector knobs arrive as data (`EncodeOpts` fields), not
    /// environment reads inside `choose_candidate`. This test pins that they
    /// still change the decision.
    #[test]
    fn measurement_options_reach_the_selector() {
        // Two candidates: the first is smaller uncompressed but does not
        // compress; the second is larger uncompressed but compresses to
        // almost nothing. Comparing raw size picks the first; measuring picks
        // the second, which is the bias `measure_above_bytes` exists to
        // correct.
        let mut rng: u64 = 0x243f_6a88_85a3_08d3;
        let mut noisy = vec![VT_RAW];
        for _ in 0..2000 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            noisy.push(rng as u8);
        }
        let mut smooth = vec![VT_FRONT];
        smooth.extend(std::iter::repeat_n(b'a', 3000));
        let cands = || vec![(noisy.clone(), 0usize), (smooth.clone(), 0usize)];

        let off = EncodeOpts::default();
        assert_eq!(
            choose_candidate(cands(), &off)[0],
            VT_RAW,
            "off, the smallest uncompressed candidate must win"
        );

        let measured = EncodeOpts {
            measure_above_bytes: 1,
            ..EncodeOpts::default()
        };
        assert_eq!(
            choose_candidate(cands(), &measured)[0],
            VT_FRONT,
            "measure_above_bytes did not reach the selector"
        );

        // Measuring only the first finalist cannot see the winner, which is the
        // documented reason `measure_top_k` defaults to all of them.
        let capped = EncodeOpts {
            measure_above_bytes: 1,
            measure_top_k: 1,
            ..EncodeOpts::default()
        };
        assert_eq!(
            choose_candidate(cands(), &capped)[0],
            VT_RAW,
            "measure_top_k did not reach the selector"
        );

        // And the threshold is a threshold: below it nothing is measured.
        let high = EncodeOpts {
            measure_above_bytes: 1 << 20,
            ..EncodeOpts::default()
        };
        assert_eq!(choose_candidate(cands(), &high)[0], VT_RAW);
    }

    #[test]
    fn freezing_membership_denies_a_column_the_dictionary() {
        // Values too irregular for front-coding, too interleaved for
        // run-length, but repeated often enough that the dictionary wins
        // outright.
        let mut rng: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = move || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        let pool: Vec<String> = (0..20)
            .map(|_| {
                (0..40)
                    .map(|_| (b'a' + (next() % 26) as u8) as char)
                    .collect()
            })
            .collect();
        let owned: Vec<String> = (0..200)
            .map(|_| pool[next() as usize % 20].clone())
            .collect();
        let vals: Vec<&str> = owned.iter().map(|s| s.as_str()).collect();

        let mut dict = DictBuilder::default();
        let open = encode_str_column(&vals, &mut dict, &EncodeOpts::default());
        assert_eq!(open[0], VT_DICT, "this column should choose the dictionary");
        assert!(!dict.is_empty(), "and should have interned its values");

        // With membership frozen and nothing pre-interned, the dictionary
        // candidate is not offered at all.
        let mut frozen_dict = DictBuilder::default();
        let frozen = encode_str_column(
            &vals,
            &mut frozen_dict,
            &EncodeOpts {
                freeze_dict: true,
                ..EncodeOpts::default()
            },
        );
        assert_ne!(frozen[0], VT_DICT, "freeze_dict did not reach the encoder");
        assert!(
            frozen_dict.is_empty(),
            "a frozen column must not add entries"
        );

        // Both still decode to the same column: this is an encoder policy, not
        // a format change.
        let g = GlobalDict::default();
        let d = decode_dict(&dict.encode(&g, &EncodeOpts::default()), &NoGlobal).unwrap();
        assert_eq!(decode_str_column(&open, vals.len(), &d).unwrap(), vals);
        assert_eq!(decode_str_column(&frozen, vals.len(), &[]).unwrap(), vals);
    }

    #[test]
    fn compressed_dictionary_pricing_reaches_the_encoder() {
        // A column of long, highly compressible distinct values: pricing its
        // dictionary entries at compressed size makes the dictionary candidate
        // cheaper, so the two settings must not produce the same bytes.
        let owned: Vec<String> = (0..40)
            .map(|i| format!("{}-{i:04}", "z".repeat(60)))
            .collect();
        let vals: Vec<&str> = owned.iter().map(|s| s.as_str()).collect();
        let mut a = DictBuilder::default();
        let raw_cost = encode_str_column(&vals, &mut a, &EncodeOpts::default());
        let mut b = DictBuilder::default();
        let zst_cost = encode_str_column(
            &vals,
            &mut b,
            &EncodeOpts {
                dict_cost_compressed: true,
                ..EncodeOpts::default()
            },
        );
        assert_ne!(
            raw_cost[0], zst_cost[0],
            "dict_cost_compressed did not change what the selector could afford"
        );
    }
}
