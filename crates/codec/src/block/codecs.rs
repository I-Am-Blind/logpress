//! Encode/decode primitives, each pair kept adjacent.
//!
//! The reversible transforms a block payload is built from: delta-of-delta
//! timestamps, run-length trace and span id columns, length-prefixed blob
//! lists, tagged attribute values, and the zstd framing around every column.
//! `build.rs` calls the encoders, `decode.rs` calls the decoders, and keeping
//! each pair in one file means the half that would have to change along with
//! it is always on the next screen.
//!
//! [`ZDicts`] lives here too: only `compress_column` and `decompress_column`
//! touch it, so its selection table stays private to this file.
//!
//! String, dictionary and attribute *column* encodings live in `column.rs`
//! instead; anything that decides a block's shape, not a stream's packing,
//! belongs in `build.rs`.

use crate::bits::{BitReader, BitWriter};
use crate::error::{CodecError, Result};
use crate::varint::{write_bytes, write_uvarint, Reader};
use std::collections::BTreeMap;

use super::format::{CODEC_STORED, CODEC_ZSTD, CODEC_ZSTD_DICT};

/// Trained zstd dictionaries, keyed by id, with a per-role selection.
#[derive(Debug, Default, Clone)]
pub struct ZDicts {
    by_id: BTreeMap<u32, Vec<u8>>,
    /// Keyed by `(role, value type)`, not role alone. A variable column may hold
    /// varint dictionary references, bit-packed integers, front-coded strings or
    /// raw address bytes; one dictionary trained across that mixture is trained
    /// on four unrelated distributions and helps none of them.
    for_kind: BTreeMap<(u8, u8), u32>,
}

impl ZDicts {
    pub fn insert(&mut self, id: u32, data: Vec<u8>) {
        self.by_id.insert(id, data);
    }

    pub fn assign(&mut self, role: u8, vtype: u8, id: u32) {
        self.for_kind.insert((role, vtype), id);
    }

    pub fn get(&self, id: u32) -> Option<&[u8]> {
        self.by_id.get(&id).map(|v| v.as_slice())
    }

    fn for_kind(&self, role: u8, vtype: u8) -> Option<(u32, &[u8])> {
        let id = *self.for_kind.get(&(role, vtype))?;
        Some((id, self.by_id.get(&id)?.as_slice()))
    }

    pub fn is_empty(&self) -> bool {
        self.by_id.is_empty()
    }
}

/// Trace and span id columns.
///
/// Every event of one request carries the same trace id, and those events are
/// adjacent in arrival order, so the column is runs of identical values.
/// Encoding a run as its value plus a count costs far less than repeating the
/// value once per row.
///
/// Falls back to the flat form when there are no runs to exploit, so unrelated
/// ids never pay for the run headers.
pub(super) fn encode_id_column<const N: usize>(ids: &[[u8; N]]) -> Vec<u8> {
    let mut runs: Vec<(u64, &[u8; N])> = Vec::new();
    for id in ids {
        match runs.last_mut() {
            Some((n, prev)) if *prev == id => *n += 1,
            _ => runs.push((1, id)),
        }
    }
    if runs.len() * 2 > ids.len() {
        let mut out = Vec::with_capacity(1 + ids.len() * N);
        out.push(0u8); // flat
        for id in ids {
            out.extend_from_slice(id);
        }
        return out;
    }
    let mut out = Vec::with_capacity(1 + runs.len() * (N + 2));
    out.push(1u8); // run-length
    write_uvarint(&mut out, runs.len() as u64);
    for (n, _) in &runs {
        write_uvarint(&mut out, *n);
    }
    for (_, id) in &runs {
        out.extend_from_slice(*id);
    }
    out
}

pub(super) fn decode_id_column<const N: usize>(
    buf: &[u8],
    n_present: usize,
) -> Result<Vec<[u8; N]>> {
    let mut r = Reader::new(buf);
    let mut out = Vec::with_capacity(n_present.min(1 << 22));
    match r.u8()? {
        0 => {
            for _ in 0..n_present {
                out.push(r.array::<N>()?);
            }
        }
        1 => {
            let n_runs = r.usize_varint()?;
            if n_runs > n_present {
                return Err(CodecError::Corrupt(format!(
                    "{n_runs} id runs cannot describe {n_present} values"
                )));
            }
            let mut lens = Vec::with_capacity(n_runs);
            let mut total = 0usize;
            for _ in 0..n_runs {
                let l = r.usize_varint()?;
                total = total
                    .checked_add(l)
                    .ok_or_else(|| CodecError::Corrupt("id run lengths overflow".into()))?;
                lens.push(l);
            }
            if total != n_present {
                return Err(CodecError::Corrupt(format!(
                    "id run lengths sum to {total}, expected {n_present}"
                )));
            }
            for l in lens {
                let id: [u8; N] = r.array()?;
                for _ in 0..l {
                    out.push(id);
                }
            }
        }
        other => {
            return Err(CodecError::BadTag {
                what: "id column mode",
                tag: other,
            })
        }
    }
    Ok(out)
}

pub(super) fn encode_blobs(items: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    write_uvarint(&mut out, items.len() as u64);
    for i in items {
        write_bytes(&mut out, i);
    }
    out
}

pub(super) fn decode_blobs(buf: &[u8]) -> Result<Vec<Vec<u8>>> {
    let mut r = Reader::new(buf);
    let n = r.usize_varint()?;
    let mut out = Vec::with_capacity(n.min(1 << 16));
    for _ in 0..n {
        out.push(r.bytes()?.to_vec());
    }
    Ok(out)
}

pub(super) fn compress_column(
    bytes: &[u8],
    role: u8,
    dicts: &ZDicts,
    level: i32,
) -> Result<(u8, u32, Vec<u8>)> {
    if bytes.len() < 64 {
        return Ok((CODEC_STORED, 0, bytes.to_vec()));
    }
    // A dictionary costs framing bytes that can exceed its savings on tiny
    // per-event streams, so it's only tried once there's enough output to pay for itself.
    let vtype = bytes.first().copied().unwrap_or(u8::MAX);
    if bytes.len() >= 4096 {
        if let Some((id, d)) = dicts.for_kind(role, vtype) {
            let mut c = zstd::bulk::Compressor::with_dictionary(level, d)
                .map_err(|e| CodecError::Zstd(e.to_string()))?;
            let out = c
                .compress(bytes)
                .map_err(|e| CodecError::Zstd(e.to_string()))?;
            // Only keep it if it actually beat plain zstd on this column.
            let plain =
                zstd::bulk::compress(bytes, level).map_err(|e| CodecError::Zstd(e.to_string()))?;
            if out.len() < plain.len() {
                return Ok((CODEC_ZSTD_DICT, id, out));
            }
            if plain.len() < bytes.len() {
                return Ok((CODEC_ZSTD, 0, plain));
            }
            return Ok((CODEC_STORED, 0, bytes.to_vec()));
        }
    }
    let out = zstd::bulk::compress(bytes, level).map_err(|e| CodecError::Zstd(e.to_string()))?;
    if out.len() < bytes.len() {
        Ok((CODEC_ZSTD, 0, out))
    } else {
        Ok((CODEC_STORED, 0, bytes.to_vec()))
    }
}

/// The buffer a column decode may reserve before zstd has produced a byte.
///
/// `raw_len` is peer-supplied and uncompressed, so it can't be bounded by the
/// `reserve(n, r.remaining())` rule in `decode.rs`: a column can legitimately
/// expand past its stored bytes by thousands of times, and zstd's own format
/// maximum is 32,768x. A fixed multiple large enough to be safe would also be
/// large enough to authorise tens of gigabytes; a fixed constant fails too,
/// since `block_events` is a user setting and a cap sized to the default
/// becomes a data-loss bug for whoever raises it.
///
/// So `raw_len` itself is never reserved from. The reservation is a floor
/// (covering small columns that expand hardest) plus a multiple of the bytes
/// actually in hand; [`decompress_bounded`] grows past it only once zstd has
/// really filled it.
///
/// On honest columns this reservation already covers `raw_len`, so the fast
/// path is a single `Vec::with_capacity(raw_len)` and the growth path below
/// is never reached.
fn first_buffer(stored: usize) -> usize {
    (1 << 20).max(stored.saturating_mul(32))
}

pub(super) fn decompress_column(
    data: &[u8],
    role: u8,
    codec: u8,
    zid: u32,
    raw_len: usize,
    dicts: &ZDicts,
) -> Result<Vec<u8>> {
    let bytes = match codec {
        CODEC_STORED => data.to_vec(),
        CODEC_ZSTD => decompress_bounded(data, &[], raw_len)?,
        CODEC_ZSTD_DICT => {
            let d = dicts
                .get(zid)
                .ok_or_else(|| CodecError::Corrupt(format!("missing zstd dictionary {zid}")))?;
            decompress_bounded(data, d, raw_len)?
        }
        other => {
            return Err(CodecError::BadTag {
                what: "column codec",
                tag: other,
            })
        }
    };
    // SPEC.md 4.4: a column's decompressed length MUST equal `raw_len`
    // exactly. Checked once here so it covers every call site, including the
    // two query-planner walks that read a column without reading a row.
    if bytes.len() != raw_len {
        return Err(CodecError::Corrupt(format!(
            "column role {role} decompressed to {} bytes, the directory states {raw_len}",
            bytes.len()
        )));
    }
    Ok(bytes)
}

/// One zstd frame, into a buffer sized from bytes in hand, not from claims.
///
/// The first attempt reserves `min(raw_len, first_buffer(data.len()))`, which
/// on every honest column equals `raw_len`: the same allocation and the same
/// single call into libzstd that `zstd::bulk::decompress` would make. Only
/// when the column claims more than the bytes in hand could justify does the
/// claim go unbelieved; then the buffer grows by doubling, each doubling
/// paid for by output zstd has already produced.
///
/// Growth is a streaming decode, not a larger `bulk` retry, because
/// `decompress_to_buffer` can't say whether it failed for lack of room or
/// because the frame is corrupt. Retrying a corrupt frame at doubled capacity
/// would grow the allocation with no evidence it's justified.
fn decompress_bounded(data: &[u8], dict: &[u8], raw_len: usize) -> Result<Vec<u8>> {
    let cap = raw_len.min(first_buffer(data.len()));
    let mut dec = zstd::bulk::Decompressor::with_dictionary(dict)
        .map_err(|e| CodecError::Zstd(e.to_string()))?;
    let mut out = Vec::with_capacity(cap);
    match dec.decompress_to_buffer(data, &mut out) {
        Ok(_) => Ok(out),
        // zstd reports "too small" and "corrupt" as the same opaque error.
        // Retry the slow way only when the buffer really was smaller than the column claims.
        Err(_) if cap < raw_len => decompress_growing(data, dict, cap, raw_len),
        Err(e) => Err(CodecError::Zstd(e.to_string())),
    }
}

/// Decompress by streaming, doubling the buffer only once zstd has filled it.
///
/// Never entered on honest columns, so its cost isn't on any real path. A
/// forged `raw_len` can't turn into a real allocation: every byte of buffer
/// past the first is justified by a byte zstd actually produced.
///
/// Stops one byte past `raw_len`, not at it, so a column that decompresses to
/// *more* than it declared is caught by the length check in
/// [`decompress_column`] instead of silently truncated to a plausible size.
fn decompress_growing(data: &[u8], dict: &[u8], first: usize, raw_len: usize) -> Result<Vec<u8>> {
    use std::io::Read;
    let limit = raw_len.saturating_add(1);
    let mut dec = zstd::stream::read::Decoder::with_dictionary(data, dict)
        .map_err(|e| CodecError::Zstd(e.to_string()))?;
    let mut out = vec![0u8; first.clamp(1, limit)];
    let mut len = 0usize;
    loop {
        if len == out.len() {
            if out.len() >= limit {
                break;
            }
            let grown = out.len().saturating_mul(2).min(limit);
            out.resize(grown, 0);
        }
        let n = dec
            .read(&mut out[len..])
            .map_err(|e| CodecError::Zstd(e.to_string()))?;
        if n == 0 {
            break;
        }
        len += n;
    }
    out.truncate(len);
    Ok(out)
}

/// The ladder both unit exponents are chosen from: the largest of 9, 6 and 3
/// whose power of ten divides everything, else 0.
///
/// One function because SPEC.md §4.6 states the rule once, for both
/// `choose_ts_unit` and the observed-time exponent: keeping the ladder and
/// its try-order in one place stops the two from drifting apart.
fn choose_unit(divides: impl Fn(u64) -> bool) -> u8 {
    for e in [9u8, 6, 3] {
        if divides(10u64.pow(e as u32)) {
            return e;
        }
    }
    0
}

/// Largest power of ten that divides every timestamp, capped at seconds.
pub(crate) fn choose_ts_unit(ts: &[u64]) -> u8 {
    choose_unit(|d| ts.iter().all(|t| t % d == 0))
}

/// The same rule for the observed-time column, whose values are signed
/// differences, not absolute times.
///
/// Gets its own exponent instead of sharing the timestamp's, because a store
/// can have whole-millisecond durations under a nanosecond clock, or the
/// reverse.
///
/// Rust's `%` truncates toward zero, so a negative delta divides exactly when
/// its magnitude does, which is what lets one ladder serve both.
pub(super) fn choose_obs_unit(deltas: &[i64]) -> u8 {
    choose_unit(|d| deltas.iter().all(|v| v % (d as i64) == 0))
}

/// Gorilla-style delta-of-delta. A zero delta-of-delta costs one bit, which is
/// what makes a steady health-check stream nearly free.
pub(crate) fn encode_dod(scaled: &[u64]) -> Vec<u8> {
    let mut w = BitWriter::new();
    let mut prev = scaled[0] as i64;
    let mut prev_delta: i64 = 0;
    for &t in &scaled[1..] {
        let t = t as i64;
        let delta = t.wrapping_sub(prev);
        let dod = delta.wrapping_sub(prev_delta);
        if dod == 0 {
            w.put_bit(false);
        } else if (-64..=63).contains(&dod) {
            w.put_bits(0b10, 2);
            w.put_signed(dod, 7);
        } else if (-256..=255).contains(&dod) {
            w.put_bits(0b110, 3);
            w.put_signed(dod, 9);
        } else if (-2048..=2047).contains(&dod) {
            w.put_bits(0b1110, 4);
            w.put_signed(dod, 12);
        } else if (i32::MIN as i64..=i32::MAX as i64).contains(&dod) {
            w.put_bits(0b11110, 5);
            w.put_signed(dod, 32);
        } else {
            w.put_bits(0b11111, 5);
            w.put_signed(dod, 64);
        }
        prev = t;
        prev_delta = delta;
    }
    w.finish()
}

/// Timestamps only. Kept for the offline measurement harnesses, which is why
/// it carries the same gate as its re-export; the read path asks
/// [`decode_dod_sorted`] instead, because it wants the second answer too.
#[cfg(feature = "internals")]
pub fn decode_dod(buf: &[u8], n: usize, base: u64) -> Result<Vec<u64>> {
    decode_dod_sorted(buf, n, base).map(|(out, _)| out)
}

/// [`decode_dod`], also saying whether the stream only ever went forwards.
///
/// Checked here instead of afterwards: the loop already holds the delta, so
/// it's one comparison per row against a second pass over the whole column.
/// A reader that knows its timestamps are sorted can find a time range by
/// search and count rows a word at a time; one that doesn't has to look at
/// every row.
///
/// Asked per block, not assumed: OTLP batches need not arrive in time order
/// and nothing reorders them, so a block really can hold a timestamp older
/// than the one before it.
pub(crate) fn decode_dod_sorted(buf: &[u8], n: usize, base: u64) -> Result<(Vec<u64>, bool)> {
    // `n` (`n_events`) can't be bounded by remaining bytes: a block can hold
    // more events than bytes. This column bounds it instead: every row past
    // the first costs at least one bit, so `buf.len()` bytes can't describe
    // more than `8 * buf.len() + 1` rows, and the loop below already rejects
    // a claim that exceeds it. `repeats`, `events` and `origins` are reserved
    // after this call returns, once `n` timestamps are real, so this is the
    // only allocation that needs the clamp.
    let cap = n.min(buf.len().saturating_mul(8).saturating_add(1));
    let mut out = Vec::with_capacity(cap);
    out.push(base);
    if n <= 1 {
        return Ok((out, true));
    }
    let mut sorted = true;
    let mut r = BitReader::new(buf);
    let mut prev = base as i64;
    let mut prev_delta: i64 = 0;
    for _ in 1..n {
        let dod = if !r.get_bit()? {
            0
        } else if !r.get_bit()? {
            r.get_signed(7)?
        } else if !r.get_bit()? {
            r.get_signed(9)?
        } else if !r.get_bit()? {
            r.get_signed(12)?
        } else if !r.get_bit()? {
            r.get_signed(32)?
        } else {
            r.get_signed(64)?
        };
        let delta = prev_delta.wrapping_add(dod);
        let t = prev.wrapping_add(delta);
        sorted &= delta >= 0;
        out.push(t as u64);
        prev = t;
        prev_delta = delta;
    }
    Ok((out, sorted))
}
