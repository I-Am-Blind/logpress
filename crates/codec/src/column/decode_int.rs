//! Reading an integer column back, and the constant-column shape it comes
//! back as.

use super::*;

/// One value per row, kept as a single value when every row holds the same
/// one.
///
/// The observed-time delta, resource, scope, dropped-attribute count and log
/// flags are typically constant across a block: nothing dropped, no flags
/// set, one resource, one scope. Recognizing that shape avoids decoding and
/// materializing a quarter of a million copies of a value that never
/// changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowColumn<T> {
    Const(T),
    PerRow(Vec<T>),
}

impl<T: Copy> RowColumn<T> {
    /// The value at `row`. Panics past the end, as indexing a vector does.
    #[inline]
    pub fn at(&self, row: usize) -> T {
        match self {
            RowColumn::Const(v) => *v,
            RowColumn::PerRow(v) => v[row],
        }
    }
}

/// Decode a column written by [`encode_int_column`].
///
/// A bit width of zero means every value was equal, and comes back as
/// [`RowColumn::Const`] without reading anything: the common case, since
/// most blocks have every row of the observed-time column at zero.
pub fn decode_int_column(buf: &[u8], n_rows: usize) -> Result<RowColumn<i64>> {
    // Capped so a corrupt row count can't force an over-large allocation:
    // each row costs at least a bit (FOR) or a byte (plain/delta), 8 rows
    // per byte max.
    let cap = n_rows.min(buf.len().saturating_mul(8).saturating_add(1));
    let mut r = Reader::new(buf);
    let tag = r.u8()?;
    match tag {
        VT_INT => {
            let mut out = Vec::with_capacity(cap);
            for _ in 0..n_rows {
                out.push(r.svarint()?);
            }
            Ok(RowColumn::PerRow(out))
        }
        VT_INT_DELTA => {
            let mut out = Vec::with_capacity(cap);
            let mut prev = 0i64;
            for _ in 0..n_rows {
                prev = prev.wrapping_add(r.svarint()?);
                out.push(prev);
            }
            Ok(RowColumn::PerRow(out))
        }
        VT_INT_FOR => {
            let min = r.svarint()?;
            let bits = r.u8()? as u32;
            if bits > 64 {
                return Err(CodecError::Corrupt(format!(
                    "frame-of-reference width {bits}"
                )));
            }
            if bits == 0 {
                return Ok(RowColumn::Const(min));
            }
            let rest = r.take(r.remaining())?;
            let mut br = BitReader::new(rest);
            let mut out = Vec::with_capacity(cap);
            for _ in 0..n_rows {
                let d = br.get_bits(bits)?;
                out.push(((min as i128) + (d as i128)) as i64);
            }
            Ok(RowColumn::PerRow(out))
        }
        other => Err(CodecError::BadTag {
            what: "integer column",
            tag: other,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Encode, decode, and insist on the same values back.
    fn round_ints(vals: &[i64]) -> (u8, RowColumn<i64>) {
        let enc = encode_int_column(vals, &EncodeOpts::default());
        let back = decode_int_column(&enc, vals.len()).expect("decode");
        for (row, want) in vals.iter().enumerate() {
            assert_eq!(back.at(row), *want, "row {row} of {vals:?}");
        }
        (enc[0], back)
    }

    #[test]
    fn integer_columns_round_trip_every_shape() {
        round_ints(&[]);
        round_ints(&[0]);
        round_ints(&[0; 64]);
        round_ints(&[-1; 64]);
        // Zigzag sends -64 to 127 and 64 to 128, so these straddle the same
        // one-byte boundary from either side.
        round_ints(&[-64; 8]);
        round_ints(&[64; 8]);
        round_ints(&[0, 0, -3, 0]);
        round_ints(&[i64::MIN, i64::MAX, 0, -1]);
        round_ints(&[i64::MIN, i64::MIN, i64::MAX, i64::MAX]);
        // A duration column: large and tightly clustered, the shape the
        // observed-time column holds on a span store.
        let durations: Vec<i64> = (0..512).map(|i| 1_200_059 + (i * 7919) % 91_000).collect();
        round_ints(&durations);
    }

    /// The shape every log block has: nothing observed late, so the whole
    /// column is zero. It must cost three bytes and materialise nothing.
    #[test]
    fn an_all_equal_integer_column_is_constant_and_three_bytes() {
        let (tag, back) = round_ints(&[0; 262_144]);
        assert_eq!(tag, VT_INT_FOR, "an equal column is frame of reference");
        assert!(
            matches!(back, RowColumn::Const(0)),
            "a bit width of zero must come back as one value, not a quarter of a million"
        );
        assert_eq!(
            encode_int_column(&[0; 262_144], &EncodeOpts::default()).len(),
            3,
            "tag, minimum and bit width, and nothing else"
        );
        // Any repeated value takes this shape, not just zero.
        let (_, back) = round_ints(&[500_000; 4096]);
        assert!(matches!(back, RowColumn::Const(500_000)));
    }

    /// Tightly clustered values pick frame of reference; a widely spread
    /// monotone run picks delta.
    #[test]
    fn the_integer_selector_picks_by_shape() {
        let clustered: Vec<i64> = (0..256).map(|i| 90_000_000 + (i * 7919) % 200).collect();
        assert_eq!(round_ints(&clustered).0, VT_INT_FOR);
        let monotone: Vec<i64> = (0..256).map(|i| 900_000_000_000 + i * 3).collect();
        assert_eq!(round_ints(&monotone).0, VT_INT_DELTA);
    }

    #[test]
    fn a_corrupt_integer_column_is_an_error_not_a_panic() {
        assert!(decode_int_column(&[], 4).is_err(), "no tag at all");
        assert!(
            decode_int_column(&[VT_RAW], 4).is_err(),
            "not an integer tag"
        );
        // A frame-of-reference width past 64 bits, and a body too short for
        // the rows the header claims.
        assert!(decode_int_column(&[VT_INT_FOR, 0, 65], 4).is_err());
        assert!(decode_int_column(&[VT_INT_FOR, 0, 8, 0], 4).is_err());
        assert!(decode_int_column(&[VT_INT, 1, 2], 4).is_err());
        assert!(decode_int_column(&[VT_INT_DELTA, 1, 2], 4).is_err());
    }
}
