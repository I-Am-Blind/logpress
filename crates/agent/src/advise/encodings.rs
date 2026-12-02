//! Every representation that could losslessly hold a column, and what
//! each of them would cost.

use super::*;

/// One encoding of a column, with everything it needs to stand on its own.
pub(super) struct Candidate {
    pub(super) name: &'static str,
    pub(super) tag: u8,
    /// The encoded column.
    pub(super) body: Vec<u8>,
    /// Dictionary entries this encoding alone would have to add, already
    /// encoded. Empty for every representation that stores its own strings.
    pub(super) dict_body: Vec<u8>,
    /// Global dictionary the `dict_body` was encoded against, if any.
    pub(super) against_global: bool,
}

impl Candidate {
    fn plain(name: &'static str, tag: u8, body: Vec<u8>) -> Self {
        Candidate {
            name,
            tag,
            body,
            dict_body: Vec::new(),
            against_global: false,
        }
    }

    /// Bytes this candidate costs at `level`, everything included.
    pub(super) fn cost(&self, level: i32) -> usize {
        zcost(&self.body, level)
            + if self.dict_body.is_empty() {
                0
            } else {
                zcost(&self.dict_body, level)
            }
    }

    /// Decode back through the codec's own decoder and check it is the same
    /// column. A candidate that does not round-trip is not an option, and
    /// costing it would be advice to corrupt data.
    pub(super) fn round_trips(&self, vals: &[&str], global: &GlobalDict) -> bool {
        let gstrs: Vec<&str> = if self.against_global {
            global.as_strs()
        } else {
            Vec::new()
        };
        let dict = match decode_dict(&self.dict_body, &gstrs) {
            Ok(d) => d,
            Err(_) if self.dict_body.is_empty() => Vec::new(),
            Err(_) => return false,
        };
        match decode_str_column(&self.body, vals.len(), &dict) {
            Ok(back) => back.len() == vals.len() && back.iter().zip(vals).all(|(a, b)| a == b),
            Err(_) => false,
        }
    }
}

/// What one column of bytes compresses to, following `block::compress_column`'s
/// rules: too small to bother, or no smaller compressed, means stored as is.
///
/// Trained zstd dictionaries are not modelled: they are off by default and the
/// advisor runs with none, so this is what the block would write.
pub(super) fn zcost(bytes: &[u8], level: i32) -> usize {
    if bytes.len() < 64 {
        return bytes.len();
    }
    match zstd::bulk::compress(bytes, level) {
        Ok(out) if out.len() < bytes.len() => out.len(),
        _ => bytes.len(),
    }
}

/// Frame-of-reference parameters for an integer column, whenever the range fits.
///
/// Unlike the codec's `choose_for`, this does not gate on uncompressed size
/// first: that gate is the proxy this tool exists to measure past.
pub(super) fn for_params(ns: &[i64]) -> Option<(i64, u32)> {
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
    Some((min, bits))
}

/// Every representation that could losslessly hold `vals`.
///
/// Wider than the codec's own shortlist: run-length is offered for any run,
/// not just past the codec's 2:1 gate, and frame-of-reference is offered
/// whenever the range fits. Both gates are uncompressed-size judgements this
/// tool measures past.
pub(super) fn candidates(vals: &[&str], global: &GlobalDict, opts: &EncodeOpts) -> Vec<Candidate> {
    let mut out: Vec<Candidate> = Vec::new();
    if vals.is_empty() {
        return out;
    }

    out.extend(scalar_candidates(vals));

    if let Some(c) = rle_candidate(vals, opts) {
        out.push(c);
    }

    // Front coding and raw go through the codec's own encoders, not a private
    // copy, so they stay true measurements if the codec's prefix rule changes.
    out.push(Candidate::plain("front", VT_FRONT, front_encode(vals)));
    out.push(Candidate::plain("raw", VT_RAW, raw_encode(vals)));

    out.extend(dict_candidates(vals, global, opts));

    out
}

/// Every scalar candidate for `vals` alone: const, int, int_delta, int_for,
/// decimal, uuid, ipv4, duration, bool, hex.
fn scalar_candidates(vals: &[&str]) -> Vec<Candidate> {
    let mut out: Vec<Candidate> = Vec::new();

    if vals.iter().all(|v| *v == vals[0]) {
        let mut b = vec![VT_CONST];
        write_bytes(&mut b, vals[0].as_bytes());
        out.push(Candidate::plain("const", VT_CONST, b));
    }

    out.extend(int_candidates(vals));

    // Decimals: one scale for the whole column, or the text is unreproducible.
    {
        let mut scale = 0u8;
        let mut ok = true;
        let mut ns = Vec::with_capacity(vals.len());
        for (i, v) in vals.iter().enumerate() {
            match canon_decimal(v) {
                Some((n, sc)) if i == 0 || scale == sc => {
                    scale = sc;
                    ns.push(n);
                }
                _ => {
                    ok = false;
                    break;
                }
            }
        }
        if ok {
            let mut b = vec![VT_DEC, scale];
            for n in ns {
                write_svarint(&mut b, n);
            }
            out.push(Candidate::plain("dec", VT_DEC, b));
        }
    }

    // UUIDs, one case for the whole column.
    {
        let mut upper = false;
        let mut ok = true;
        let mut bs = Vec::with_capacity(vals.len());
        for (i, v) in vals.iter().enumerate() {
            match canon_uuid(v) {
                Some((b, up)) if i == 0 || upper == up => {
                    upper = up;
                    bs.push(b);
                }
                _ => {
                    ok = false;
                    break;
                }
            }
        }
        if ok {
            let mut b = vec![VT_UUID, u8::from(upper)];
            for x in bs {
                b.extend_from_slice(&x);
            }
            out.push(Candidate::plain("uuid", VT_UUID, b));
        }
    }

    let ips: Option<Vec<[u8; 4]>> = vals.iter().map(|v| canon_ipv4(v)).collect();
    if let Some(bs) = ips {
        let mut b = vec![VT_IPV4];
        for x in bs {
            b.extend_from_slice(&x);
        }
        out.push(Candidate::plain("ipv4", VT_IPV4, b));
    }

    // Durations, one unit for the whole column.
    {
        let mut unit = "";
        let mut ok = true;
        let mut ns = Vec::with_capacity(vals.len());
        for (i, v) in vals.iter().enumerate() {
            match canon_duration(v) {
                Some((n, u)) if i == 0 || unit == u => {
                    unit = u;
                    ns.push(n);
                }
                _ => {
                    ok = false;
                    break;
                }
            }
        }
        if ok {
            let mut b = vec![VT_DUR];
            write_bytes(&mut b, unit.as_bytes());
            for n in ns {
                write_svarint(&mut b, n);
            }
            out.push(Candidate::plain("dur", VT_DUR, b));
        }
    }

    let bools: Option<Vec<bool>> = vals.iter().map(|v| canon_bool(v)).collect();
    if let Some(bs) = bools {
        let mut b = vec![VT_BOOL];
        let mut w = BitWriter::new();
        for x in bs {
            w.put_bit(x);
        }
        b.extend_from_slice(&w.finish());
        out.push(Candidate::plain("bool", VT_BOOL, b));
    }

    // Hex, one case for the whole column.
    {
        let mut upper = false;
        let mut ok = true;
        let mut bs: Vec<Vec<u8>> = Vec::with_capacity(vals.len());
        for (i, v) in vals.iter().enumerate() {
            match canon_hex(v) {
                Some((b, up)) if i == 0 || upper == up => {
                    upper = up;
                    bs.push(b);
                }
                _ => {
                    ok = false;
                    break;
                }
            }
        }
        if ok && !bs.is_empty() {
            let mut b = vec![VT_HEX, u8::from(upper)];
            let common = bs[0].len();
            let uniform = bs.iter().all(|x| x.len() == common);
            write_uvarint(&mut b, if uniform { common as u64 } else { 0 });
            for x in &bs {
                if !uniform {
                    write_uvarint(&mut b, x.len() as u64);
                }
                b.extend_from_slice(x);
            }
            out.push(Candidate::plain("hex", VT_HEX, b));
        }
    }

    out
}

/// Integer candidates for `vals` alone: varints, successive differences, and
/// frame-of-reference bit packing.
fn int_candidates(vals: &[&str]) -> Vec<Candidate> {
    let mut out: Vec<Candidate> = Vec::new();

    // Must mirror column.rs exactly: a selectable encoding missing here shows
    // up as a column whose chosen encoding isn't in its own candidate list.
    let ints: Option<Vec<i64>> = vals.iter().map(|v| canon_int(v)).collect();
    if let Some(ns) = ints {
        let mut b = vec![VT_INT];
        for n in &ns {
            write_svarint(&mut b, *n);
        }
        out.push(Candidate::plain("int", VT_INT, b));
        let mut b = vec![VT_INT_DELTA];
        let mut prev = 0i64;
        for n in &ns {
            write_svarint(&mut b, n.wrapping_sub(prev));
            prev = *n;
        }
        out.push(Candidate::plain("int_delta", VT_INT_DELTA, b));
        if let Some((min, bits)) = for_params(&ns) {
            let mut b = vec![VT_INT_FOR];
            write_svarint(&mut b, min);
            b.push(bits as u8);
            let mut w = BitWriter::new();
            for n in &ns {
                w.put_bits(((*n as i128) - (min as i128)) as u64, bits);
            }
            b.extend_from_slice(&w.finish());
            out.push(Candidate::plain("int_for", VT_INT_FOR, b));
        }
    }

    out
}

/// The run-length candidate for `vals`, or `None` when no value repeats.
fn rle_candidate(vals: &[&str], opts: &EncodeOpts) -> Option<Candidate> {
    // The run values go through the codec's own selector, as the codec nests
    // them.
    let mut runs: Vec<(usize, &str)> = Vec::new();
    for v in vals {
        match runs.last_mut() {
            Some((n, prev)) if prev == v => *n += 1,
            _ => runs.push((1, v)),
        }
    }
    if runs.len() < vals.len() {
        let mut b = vec![VT_RLE];
        write_uvarint(&mut b, runs.len() as u64);
        for (n, _) in &runs {
            write_uvarint(&mut b, *n as u64);
        }
        let run_vals: Vec<&str> = runs.iter().map(|(_, v)| *v).collect();
        let mut nested = DictBuilder::default();
        b.extend_from_slice(&encode_str_column(&run_vals, &mut nested, opts));
        let dict_body = if nested.is_empty() {
            Vec::new()
        } else {
            nested.encode(&GlobalDict::default(), opts)
        };
        Some(Candidate {
            name: "rle",
            tag: VT_RLE,
            body: b,
            dict_body,
            against_global: false,
        })
    } else {
        None
    }
}

/// Block-local dictionary candidates for `vals`: one against a dictionary
/// built from this column alone, and, when any value is already in
/// `global`, one referencing the global dictionary instead.
fn dict_candidates(vals: &[&str], global: &GlobalDict, opts: &EncodeOpts) -> Vec<Candidate> {
    let mut out: Vec<Candidate> = Vec::new();

    // Dictionary, block-local: references plus the entries themselves.
    let mut d = DictBuilder::default();
    let mut b = vec![VT_DICT];
    for v in vals {
        write_uvarint(&mut b, d.intern(v) as u64);
    }
    let dict_body = d.encode(&GlobalDict::default(), opts);
    out.push(Candidate {
        name: "dict",
        tag: VT_DICT,
        body: b,
        dict_body,
        against_global: false,
    });

    // Against the global dictionary: promoted entries cost a reference
    // instead of their text. Offered only when this column has entries there.
    if vals.iter().any(|v| global.get(v).is_some()) {
        let mut d = DictBuilder::default();
        let mut b = vec![VT_DICT];
        for v in vals {
            write_uvarint(&mut b, d.intern(v) as u64);
        }
        let dict_body = d.encode(global, opts);
        out.push(Candidate {
            name: "dict_global",
            tag: VT_DICT,
            body: b,
            dict_body,
            against_global: true,
        });
    }

    out
}
