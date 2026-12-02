//! Reading a string column back, in both shapes: one `String` per row, or
//! distinct values addressed by row.

use super::*;

/// Read a run-length table and check it describes exactly `n_rows` rows.
///
/// Shared by both decoders in this file. A run count above `n_rows`, or
/// lengths that don't sum to `n_rows`, are the two ways a corrupt column
/// could make a decoder allocate or index past what the data supports, so
/// both are checked before the lengths are returned.
///
/// The total is accumulated with `checked_add`: the lengths are
/// attacker-supplied varints, and a wrapped sum could pass the equality
/// check while describing something else entirely.
fn read_run_lengths(r: &mut Reader<'_>, n_rows: usize) -> Result<Vec<usize>> {
    let n_runs = r.usize_varint()?;
    if n_runs > n_rows {
        return Err(CodecError::Corrupt(format!(
            "{n_runs} runs cannot describe {n_rows} rows"
        )));
    }
    let mut lens = Vec::with_capacity(n_runs);
    let mut total = 0usize;
    for _ in 0..n_runs {
        let l = r.usize_varint()?;
        total = total
            .checked_add(l)
            .ok_or_else(|| CodecError::Corrupt("run lengths overflow".into()))?;
        lens.push(l);
    }
    if total != n_rows {
        return Err(CodecError::Corrupt(format!(
            "run lengths sum to {total}, expected {n_rows}"
        )));
    }
    Ok(lens)
}

fn for_each_value(
    buf: &[u8],
    n_rows: usize,
    dict: &[String],
    f: &mut dyn FnMut(&str),
) -> Result<()> {
    let mut r = Reader::new(buf);
    let tag = r.u8()?;
    match tag {
        VT_CONST => {
            let s = r.str()?;
            for _ in 0..n_rows {
                f(s);
            }
        }
        VT_DICT => {
            for _ in 0..n_rows {
                let id = r.usize_varint()?;
                let s = dict
                    .get(id)
                    .ok_or_else(|| CodecError::Corrupt(format!("dict id {id} out of range")))?;
                f(s);
            }
        }
        VT_RAW => {
            for _ in 0..n_rows {
                f(r.str()?);
            }
        }
        VT_INT => {
            for _ in 0..n_rows {
                f(&r.svarint()?.to_string());
            }
        }
        VT_DEC => {
            let scale = r.u8()?;
            // render_decimal computes 10^scale in a u64, which panics
            // above 19; a corrupt file can claim any scale, so reject it here.
            if scale > crate::value::MAX_DECIMAL_SCALE {
                return Err(CodecError::Corrupt(format!(
                    "decimal scale {scale} exceeds the maximum of {}",
                    crate::value::MAX_DECIMAL_SCALE
                )));
            }
            for _ in 0..n_rows {
                f(&render_decimal(r.svarint()?, scale));
            }
        }
        VT_UUID => {
            let upper = r.u8()? != 0;
            for _ in 0..n_rows {
                let b: [u8; 16] = r.array()?;
                f(&render_uuid(&b, upper));
            }
        }
        VT_IPV4 => {
            for _ in 0..n_rows {
                let b: [u8; 4] = r.array()?;
                f(&render_ipv4(&b));
            }
        }
        VT_DUR => {
            let unit = r.str()?.to_string();
            for _ in 0..n_rows {
                f(&render_duration(r.svarint()?, &unit));
            }
        }
        VT_BOOL => {
            let rest = r.take(r.remaining())?;
            let mut br = BitReader::new(rest);
            for _ in 0..n_rows {
                f(if br.get_bit()? { "true" } else { "false" });
            }
        }
        VT_INT_DELTA => {
            let mut prev = 0i64;
            for _ in 0..n_rows {
                prev = prev.wrapping_add(r.svarint()?);
                f(&prev.to_string());
            }
        }
        VT_INT_FOR => {
            let min = r.svarint()?;
            let bits = r.u8()? as u32;
            if bits > 64 {
                return Err(CodecError::Corrupt(format!(
                    "frame-of-reference width {bits}"
                )));
            }
            let rest = r.take(r.remaining())?;
            let mut br = BitReader::new(rest);
            for _ in 0..n_rows {
                let d = br.get_bits(bits)?;
                f(&(((min as i128) + (d as i128)) as i64).to_string());
            }
        }
        VT_RLE => {
            let lens = read_run_lengths(&mut r, n_rows)?;
            let rest = r.take(r.remaining())?;
            let run_vals = decode_str_column(rest, lens.len(), dict)?;
            for (l, v) in lens.into_iter().zip(run_vals) {
                for _ in 0..l {
                    f(&v);
                }
            }
        }
        VT_FRONT => {
            let mut prev = String::new();
            for _ in 0..n_rows {
                let shared = r.usize_varint()?;
                let tail = r.str()?;
                if shared > prev.len() || !prev.is_char_boundary(shared) {
                    return Err(CodecError::Corrupt(format!(
                        "front-coded prefix {shared} invalid for {} byte predecessor",
                        prev.len()
                    )));
                }
                let mut v = String::with_capacity(shared + tail.len());
                v.push_str(&prev[..shared]);
                v.push_str(tail);
                f(&v);
                prev = v;
            }
        }
        VT_HEX => {
            let upper = r.u8()? != 0;
            let common = r.usize_varint()?;
            for _ in 0..n_rows {
                let len = if common > 0 {
                    common
                } else {
                    r.usize_varint()?
                };
                f(&render_hex(r.take(len)?, upper));
            }
        }
        other => {
            return Err(CodecError::BadTag {
                what: "string column",
                tag: other,
            })
        }
    }
    Ok(())
}

/// A block's dictionary, packed once so a column can point into it.
///
/// `decode_dict` returns `Vec<String>`, one heap allocation per entry
/// scattered across the heap; a dictionary-backed column reading through
/// that chases a pointer per row during the predicate phase. Packing costs
/// one pass over the distinct values per block, not per column or row, and
/// is built once and lent to every column in the block.
#[derive(Debug, Default, Clone)]
pub struct PackedStrs {
    data: String,
    ends: Vec<u32>,
}

impl PackedStrs {
    pub fn new(values: &[String]) -> Self {
        let mut data = String::with_capacity(values.iter().map(String::len).sum());
        let mut ends = Vec::with_capacity(values.len());
        for v in values {
            data.push_str(v);
            ends.push(data.len() as u32);
        }
        PackedStrs { data, ends }
    }

    pub fn len(&self) -> usize {
        self.ends.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ends.is_empty()
    }

    pub fn get(&self, i: usize) -> Option<&str> {
        let end = *self.ends.get(i)? as usize;
        let start = match i {
            0 => 0,
            _ => self.ends[i - 1] as usize,
        };
        self.data.get(start..end)
    }

    pub fn iter(&self) -> impl Iterator<Item = &str> {
        (0..self.len()).filter_map(|i| self.get(i))
    }
}

/// How a row finds its value, when the two are not the same thing.
///
/// The encodings split in half. `VT_CONST`, `VT_DICT` and `VT_RLE` already
/// store distinct values and a way to address them, so the decoder keeps
/// that shape and never renders a row at all. Everything else (raw,
/// front-coded, hex, the integer families) is a walk whose output is only
/// available one row at a time, and those keep `Identity`.
#[derive(Debug, Default, Clone)]
enum RowMap {
    /// Row `i` is value `i`. What the walked encodings produce.
    #[default]
    Identity,
    /// Every row is value 0. `VT_CONST`.
    Const,
    /// Row `i` is value `map[i]`. `VT_DICT` ids, and `VT_RLE` runs expanded.
    Map(Vec<u32>),
}

/// A column's values, addressed by row, with each distinct value stored once.
///
/// Packing values into one shared buffer with an end-offset table, instead
/// of a `Vec<String>`, avoids a heap allocation per row and the scattered
/// layout that leaves the predicate chasing pointers across the heap. It
/// cuts peak RSS but not decode-phase time, since that cost is the work of
/// rendering, not allocation. See ADR 0010.
///
/// A dictionary column is ids into a block-shared dictionary already
/// rendered once for the whole block, so it borrows that dictionary and
/// stores only the ids. A constant column stores its one value once, an RLE
/// column stores one value per run, and only the walked encodings cost one
/// rendered value per row.
///
/// Random access by row is kept because the row loop needs it: rows arrive
/// in stored order across interleaved templates, and a group's rows are
/// addressed by their position within the group.
#[derive(Debug, Default, Clone)]
pub struct StrColumn<'a> {
    /// Distinct values this column owns, packed end to end. Empty when `dict`
    /// supplies them instead.
    data: String,
    /// End of each owned value in `data`. Value `v` is
    /// `data[ends[v - 1]..ends[v]]`, with value 0 starting at zero.
    ends: Vec<u32>,
    /// The block dictionary, when the column is dictionary-backed. Borrowed,
    /// never copied: copying it would defeat the packing this type does.
    dict: Option<&'a PackedStrs>,
    map: RowMap,
    /// Rows this column addresses. Distinct values it owns or borrows from
    /// `dict` can be fewer: many rows can share one value.
    rows: usize,
}

impl<'a> StrColumn<'a> {
    pub fn len(&self) -> usize {
        self.rows
    }

    pub fn is_empty(&self) -> bool {
        self.rows == 0
    }

    pub fn get(&self, i: usize) -> Option<&str> {
        if i >= self.rows {
            return None;
        }
        let v = match &self.map {
            RowMap::Identity => i,
            RowMap::Const => 0,
            RowMap::Map(m) => *m.get(i)? as usize,
        };
        match self.dict {
            Some(d) => d.get(v),
            None => {
                let end = *self.ends.get(v)? as usize;
                let start = match v {
                    0 => 0,
                    _ => self.ends[v - 1] as usize,
                };
                self.data.get(start..end)
            }
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = &str> {
        (0..self.rows).filter_map(|i| self.get(i))
    }

    /// Every value this column owns, packed end to end with no separator.
    ///
    /// For a substring question over the whole column, this replaces a walk:
    /// a needle inside any owned value is inside this buffer, though a hit
    /// that spans two adjacent values is a false positive. That trade only
    /// suits a caller allowed to over-approximate, such as a block probe,
    /// where keeping a block costs a decode and never loses a row.
    ///
    /// Not for anything that needs to know which value matched, or that
    /// treats a value boundary as meaningful. Use [`Self::distinct_owned`]
    /// for those, and pay the walk.
    pub fn packed_str(&self) -> &str {
        &self.data
    }

    /// The distinct values this column stores itself, once each.
    ///
    /// A dictionary-backed column stores none of its own: it holds ids, and
    /// the strings live in the [`PackedStrs`] it was decoded against.
    /// Everything else owns what it yields: one value a row for the walked
    /// encodings, one a run for `VT_RLE`, one for `VT_CONST`.
    ///
    /// A caller asking "does any row contain X?" only gets a full answer
    /// from this if it also tests the dictionary separately, once per
    /// block, not once per column: walking the whole dictionary here would
    /// pay for every entry regardless of how few ids this column holds.
    pub fn distinct_owned(&self) -> impl Iterator<Item = &str> {
        (0..self.ends.len()).filter_map(|v| {
            let end = *self.ends.get(v)? as usize;
            let start = match v {
                0 => 0,
                _ => self.ends[v - 1] as usize,
            };
            self.data.get(start..end)
        })
    }
}

/// Decode a string column, keeping each distinct value stored once where the
/// encoding already does. See [`StrColumn`].
///
/// `dict` and `packed` are the same dictionary in two shapes: `packed` is
/// what a `VT_DICT` column points into, and `dict` is what `for_each_value`
/// takes for the walked encodings, none of which actually read it. The
/// parameter stays in the signature anyway, so a future encoding that does
/// read it fails to compile instead of silently returning the wrong answer.
pub fn decode_str_column_packed<'a>(
    buf: &[u8],
    n_rows: usize,
    dict: &[String],
    packed: &'a PackedStrs,
) -> Result<StrColumn<'a>> {
    // An empty column is not an error: an absent column reads as no bytes,
    // and `column()` returns an empty slice for one that was never written.
    if buf.is_empty() {
        return Ok(StrColumn {
            rows: n_rows,
            ..Default::default()
        });
    }
    match buf[0] {
        // One value, however many rows. Read it once.
        VT_CONST => {
            let mut r = Reader::new(buf);
            r.u8()?;
            let s = r.str()?;
            Ok(StrColumn {
                data: s.to_string(),
                ends: vec![s.len() as u32],
                dict: None,
                map: RowMap::Const,
                rows: n_rows,
            })
        }
        // Ids into a dictionary the block already rendered. Borrow the
        // dictionary instead of copying text out per row, and validate ids
        // here instead of at `get`, so a corrupt block errors at decode and
        // `get` stays branch-light.
        VT_DICT => {
            let mut r = Reader::new(buf);
            r.u8()?;
            let mut map = Vec::with_capacity(n_rows);
            for _ in 0..n_rows {
                let id = r.usize_varint()?;
                if id >= packed.len() {
                    return Err(CodecError::Corrupt(format!("dict id {id} out of range")));
                }
                map.push(id as u32);
            }
            Ok(StrColumn {
                data: String::new(),
                ends: Vec::new(),
                dict: Some(packed),
                map: RowMap::Map(map),
                rows: n_rows,
            })
        }
        // One value per run: the run values are themselves a string column,
        // decoded through this same function, so a dictionary-backed run
        // table keeps borrowing instead of copying. The map is expanded to
        // one entry a row instead of a binary search per access: a u32
        // write a row beats a log-time lookup on every access.
        VT_RLE => {
            let mut r = Reader::new(buf);
            r.u8()?;
            let lens = read_run_lengths(&mut r, n_rows)?;
            let rest = r.take(r.remaining())?;
            let runs = decode_str_column_packed(rest, lens.len(), dict, packed)?;
            let mut map = Vec::with_capacity(n_rows);
            for (run, l) in lens.into_iter().enumerate() {
                // Resolve to the run table's own value index, whatever its
                // map, so this column can reuse its storage unchanged.
                let v = match &runs.map {
                    RowMap::Identity => run as u32,
                    RowMap::Const => 0,
                    RowMap::Map(m) => m[run],
                };
                map.extend(std::iter::repeat_n(v, l));
            }
            Ok(StrColumn {
                data: runs.data,
                ends: runs.ends,
                dict: runs.dict,
                map: RowMap::Map(map),
                rows: n_rows,
            })
        }
        // Raw, front-coded, hex, and the integer families are walks: row
        // i's value is only available after rendering rows 0..i, so nothing
        // is shared and every row renders exactly once.
        _ => {
            // Rendered text is at least the encoded bytes, usually several
            // times that; pre-size to avoid reallocating the whole buffer
            // at every doubling.
            let mut data = String::with_capacity(buf.len() * 4);
            let mut ends = Vec::with_capacity(n_rows);
            for_each_value(buf, n_rows, dict, &mut |v| {
                data.push_str(v);
                ends.push(data.len() as u32);
            })?;
            Ok(StrColumn {
                data,
                ends,
                dict: None,
                map: RowMap::Identity,
                rows: n_rows,
            })
        }
    }
}

/// Decode a string column, one `String` a row.
///
/// Kept for callers that need owned values: the attribute columns, and the
/// RLE run table. The hot path is [`decode_str_column_packed`].
pub fn decode_str_column(buf: &[u8], n_rows: usize, dict: &[String]) -> Result<Vec<String>> {
    let mut out = Vec::with_capacity(n_rows);
    for_each_value(buf, n_rows, dict, &mut |v| out.push(v.to_string()))?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_corrupt_decimal_scale_is_an_error_not_a_panic() {
        // render_decimal computes 10^scale in a u64; unchecked, a corrupt
        // block would abort the process instead of returning an error.
        for scale in [10u8, 20, 200, 255] {
            let mut body = vec![VT_DEC, scale];
            write_svarint(&mut body, 12345);
            let dict = decode_dict(
                &DictBuilder::default().encode(&GlobalDict::default(), &EncodeOpts::default()),
                &NoGlobal,
            )
            .unwrap();
            assert!(
                decode_str_column(&body, 1, &dict).is_err(),
                "scale {scale} must be rejected, not rendered"
            );
        }
    }

    #[test]
    fn malformed_run_lengths_error_not_panic() {
        // Lengths that do not sum to the row count must be rejected.
        let mut bad = vec![VT_RLE];
        write_uvarint(&mut bad, 1);
        write_uvarint(&mut bad, 99);
        bad.push(VT_CONST);
        write_bytes(&mut bad, b"x");
        assert!(decode_str_column(&bad, 4, &[]).is_err());
    }

    #[test]
    fn bad_tag_is_an_error_not_a_panic() {
        assert!(decode_str_column(&[99, 0, 0], 1, &[]).is_err());
        assert!(decode_attr_column(&[99, 0, 0], 1, &[]).is_err());
        assert!(decode_str_column(&[], 1, &[]).is_err());
    }

    #[test]
    fn truncated_column_is_an_error_not_a_panic() {
        let mut dict = DictBuilder::default();
        let enc = encode_str_column(&["1", "2", "3"], &mut dict, &EncodeOpts::default());
        assert!(decode_str_column(&enc, 99, &[]).is_err());
    }
}
