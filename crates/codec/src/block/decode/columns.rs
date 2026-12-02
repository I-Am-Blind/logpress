//! The decompressed column store, the projection-guarded accessor, and the
//! varint row primitives every stream reader is built on.

use super::*;

/// The byte every row of a single-byte varint stream holds, if there is one.
///
/// `count` one-byte varints of one value are `count` copies of a byte below
/// 0x80, so this is a length check and a byte comparison the compiler
/// vectorises. Anything else (a value needing two bytes, a single differing
/// row, a stream longer than one byte a row) fails it and is decoded the
/// long way, giving exactly the answer the decode loop would have.
pub(super) fn constant_varint_byte(bytes: &[u8], count: usize) -> Option<u8> {
    let &first = bytes.first()?;
    (bytes.len() == count && first < 0x80 && bytes.iter().all(|b| *b == first)).then_some(first)
}

/// `count` unsigned varints, one per row.
pub(super) fn read_uvarint_rows(bytes: &[u8], count: usize) -> Result<RowColumn<u64>> {
    if let Some(b) = constant_varint_byte(bytes, count) {
        return Ok(RowColumn::Const(b as u64));
    }
    let mut r = Reader::new(bytes);
    let mut v = Vec::with_capacity(count);
    for _ in 0..count {
        v.push(r.uvarint()?);
    }
    Ok(RowColumn::PerRow(v))
}

/// Multiply the observed-time column back into nanoseconds from the unit it
/// was stored in (§4.6).
///
/// Wrapping, because a corrupt exponent must give a wrong answer, not abort
/// the process. A well-formed column can't overflow: the encoder only
/// divides by a power of ten that divides every value exactly.
pub(super) fn scale_to_nanos(col: RowColumn<i64>, unit_exp: u8) -> RowColumn<i64> {
    let mul = 10i64.pow(unit_exp as u32);
    if mul == 1 {
        return col;
    }
    match col {
        RowColumn::Const(v) => RowColumn::Const(v.wrapping_mul(mul)),
        RowColumn::PerRow(mut v) => {
            for d in v.iter_mut() {
                *d = d.wrapping_mul(mul);
            }
            RowColumn::PerRow(v)
        }
    }
}

/// The decompressed columns of one block, and what a walk may read of them.
///
/// One accessor, not a closure per phase, so the projection's assertion sits
/// on a single path instead of at every call site that reads a column.
#[derive(Clone, Copy)]
pub(super) struct Columns<'a> {
    pub(super) raw: &'a HashMap<(u8, u32, u32), Vec<u8>>,
    pub(super) projection: Projection,
}

impl<'a> Columns<'a> {
    /// The bytes of one column, or an empty slice where the block has none.
    ///
    /// Invariant: the walk asking declared this role in its projection. An
    /// absent column and a skipped one both read as empty, so the assertion
    /// below is the only thing that can tell them apart.
    #[inline]
    pub(super) fn get(&self, role: u8, g: u32, i: u32) -> &'a [u8] {
        // An absent column is legitimately empty (a block with no overflow
        // bodies writes no overflow column), so the map alone can't tell
        // "absent" from "skipped": that's what the projection check is for.
        // Reading outside the declared projection is a bug that would
        // otherwise decode as an empty column and a wrong answer instead of
        // failing; the test suite runs in debug, so it fails there.
        debug_assert!(
            self.projection.holds(role),
            "role {role} was skipped by the projection and then read: the \
             projection is wrong, and in release this would silently decode as \
             an empty column"
        );
        self.raw
            .get(&(role, g, i))
            .map(|v| v.as_slice())
            .unwrap_or_default()
    }
}

/// Decompress every column the projection keeps, stepping over the rest.
///
/// Invariant: `r` advances by `stored_len` for every column in the directory,
/// kept or skipped, so it still lands on the byte after the last one.
pub(super) fn decompress_columns(
    r: &mut Reader,
    columns: &[Column],
    projection: Projection,
    dicts: &ZDicts,
    stats: &mut DecodeStats,
) -> Result<HashMap<(u8, u32, u32), Vec<u8>>> {
    let mut raw: HashMap<(u8, u32, u32), Vec<u8>> = HashMap::new();
    let t_decompress = std::time::Instant::now();
    for c in columns {
        // Taken either way: `stored_len` is how the reader finds the next
        // column, so a skipped one is stepped over, not left unread. Same walk `decode_refs` does.
        let data = r.take(c.stored_len)?;
        if !projection.holds(c.role) {
            stats.columns_skipped += 1;
            stats.bytes_skipped += c.stored_len as u64;
            continue;
        }
        // `bytes.len() == c.raw_len` is checked inside `decompress_column`,
        // so every reader of a column gets it, not just this one.
        let bytes = decompress_column(data, c.role, c.codec, c.zid, c.raw_len, dicts)?;
        stats.compressed_bytes += c.stored_len as u64;
        stats.uncompressed_bytes += c.raw_len as u64;
        raw.insert((c.role, c.group, c.index), bytes);
    }
    stats.decompress_ns = t_decompress.elapsed().as_nanos() as u64;
    Ok(raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::varint::write_uvarint;

    /// The decode with no constant-stream shortcut: one varint at a time,
    /// whatever the bytes hold. Every case below is checked against this, so
    /// the fast path can only ever agree with it.
    fn the_long_way<T>(
        bytes: &[u8],
        count: usize,
        mut one: impl FnMut(&mut Reader) -> Result<T>,
    ) -> Result<Vec<T>> {
        let mut r = Reader::new(bytes);
        (0..count).map(|_| one(&mut r)).collect()
    }

    fn check_uvarints(values: &[u64]) {
        let mut bytes = Vec::new();
        for &v in values {
            write_uvarint(&mut bytes, v);
        }
        let want = the_long_way(&bytes, values.len(), |r| r.uvarint()).expect("long way");
        assert_eq!(want, values, "the reference loop itself is wrong");
        let got = read_uvarint_rows(&bytes, values.len()).expect("read");
        for (row, w) in want.iter().enumerate() {
            assert_eq!(got.at(row), *w, "row {row} of {values:?}");
        }
    }

    #[test]
    fn constant_and_varying_unsigned_rows_agree_with_the_decode_loop() {
        check_uvarints(&[]);
        check_uvarints(&[0; 64]);
        check_uvarints(&[7; 64]);
        check_uvarints(&[0x7f; 8]);
        // 0x80 is the first value a varint spends two bytes on, so a constant
        // stream of it is twice the row count and must not be mistaken for one byte a row.
        check_uvarints(&[0x80; 8]);
        check_uvarints(&[0, 0x80, 0, 0x80]);
        check_uvarints(&[0, 0, 1, 0]);
        check_uvarints(&[u64::MAX; 4]);
    }

    #[test]
    fn no_rows_reads_nothing() {
        assert!(matches!(read_uvarint_rows(&[], 0), Ok(RowColumn::PerRow(v)) if v.is_empty()));
        // Trailing bytes past the last row are ignored.
        assert!(
            matches!(read_uvarint_rows(&[0, 0, 0], 0), Ok(RowColumn::PerRow(v)) if v.is_empty())
        );
    }

    #[test]
    fn a_truncated_stream_is_still_an_error() {
        // All bytes equal and as long as the row count, but 0x80 continues
        // into a byte that is not there.
        assert!(read_uvarint_rows(&[0x80, 0x80], 2).is_err());
        assert!(read_uvarint_rows(&[], 1).is_err());
    }
}
