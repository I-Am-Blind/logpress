//! Attribute columns, and the tagged value pair a mixed one reads through.

use super::*;

/// One tagged attribute value, SPEC.md §5.5.
///
/// Lives here, not in `block/codecs.rs` with the other encode/decode pairs,
/// because [`read_tagged_attr`] reads `VT_ATTR_MIXED` values back through
/// this column encoding; keeping the pair together keeps both halves of the
/// wire format in one file.
pub(crate) fn write_tagged_attr(out: &mut Vec<u8>, v: &AttrValue) {
    out.push(v.tag());
    match v {
        AttrValue::Str(s) => write_bytes(out, s.as_bytes()),
        AttrValue::Int(i) => write_svarint(out, *i),
        AttrValue::Double(d) => out.extend_from_slice(&d.to_le_bytes()),
        AttrValue::Bool(b) => out.push(u8::from(*b)),
        AttrValue::Bytes(b) | AttrValue::Other(b) => write_bytes(out, b),
    }
}

pub fn read_tagged_attr(r: &mut Reader<'_>) -> Result<AttrValue> {
    let tag = r.u8()?;
    Ok(match tag {
        0 => AttrValue::Str(r.str()?.to_string()),
        1 => AttrValue::Int(r.svarint()?),
        2 => AttrValue::Double(f64::from_le_bytes(r.array()?)),
        3 => AttrValue::Bool(r.u8()? != 0),
        4 => AttrValue::Bytes(r.bytes()?.to_vec()),
        5 => AttrValue::Other(r.bytes()?.to_vec()),
        other => {
            return Err(CodecError::BadTag {
                what: "attribute value",
                tag: other,
            })
        }
    })
}

/// Encode a column of attribute values. A homogeneous column delegates to the
/// typed machinery; a mixed one falls back to per-value tags.
pub fn encode_attr_column(
    vals: &[&AttrValue],
    dict: &mut DictBuilder,
    opts: &EncodeOpts,
) -> Vec<u8> {
    let mut out = Vec::new();
    if vals.is_empty() {
        out.push(VT_ATTR_MIXED);
        return out;
    }
    let tag0 = vals[0].tag();
    if !vals.iter().all(|v| v.tag() == tag0) {
        out.push(VT_ATTR_MIXED);
        for v in vals {
            write_tagged_attr(&mut out, v);
        }
        return out;
    }
    match tag0 {
        0 => {
            let strs: Vec<&str> = vals
                .iter()
                .map(|v| match v {
                    AttrValue::Str(s) => s.as_str(),
                    _ => unreachable!("tag checked above"),
                })
                .collect();
            out.push(VT_ATTR_STR);
            out.extend_from_slice(&encode_str_column(&strs, dict, opts));
        }
        1 => {
            out.push(VT_ATTR_INT);
            for v in vals {
                if let AttrValue::Int(i) = v {
                    write_svarint(&mut out, *i);
                }
            }
        }
        2 => {
            out.push(VT_ATTR_DOUBLE);
            for v in vals {
                if let AttrValue::Double(d) = v {
                    out.extend_from_slice(&d.to_le_bytes());
                }
            }
        }
        3 => {
            out.push(VT_ATTR_BOOL);
            let mut w = BitWriter::new();
            for v in vals {
                if let AttrValue::Bool(b) = v {
                    w.put_bit(*b);
                }
            }
            out.extend_from_slice(&w.finish());
        }
        4 | 5 => {
            out.push(if tag0 == 4 {
                VT_ATTR_BYTES
            } else {
                VT_ATTR_OTHER
            });
            for v in vals {
                match v {
                    AttrValue::Bytes(b) | AttrValue::Other(b) => write_bytes(&mut out, b),
                    _ => unreachable!("tag checked above"),
                }
            }
        }
        _ => unreachable!("AttrValue::tag returns 0..=5"),
    }
    out
}

pub fn decode_attr_column(buf: &[u8], n_rows: usize, dict: &[String]) -> Result<Vec<AttrValue>> {
    let mut r = Reader::new(buf);
    let tag = r.u8()?;
    let mut out = Vec::with_capacity(n_rows);
    match tag {
        VT_ATTR_STR => {
            let rest = r.take(r.remaining())?;
            for s in decode_str_column(rest, n_rows, dict)? {
                out.push(AttrValue::Str(s));
            }
        }
        VT_ATTR_INT => {
            for _ in 0..n_rows {
                out.push(AttrValue::Int(r.svarint()?));
            }
        }
        VT_ATTR_DOUBLE => {
            for _ in 0..n_rows {
                out.push(AttrValue::Double(f64::from_le_bytes(r.array()?)));
            }
        }
        VT_ATTR_BOOL => {
            let rest = r.take(r.remaining())?;
            let mut br = BitReader::new(rest);
            for _ in 0..n_rows {
                out.push(AttrValue::Bool(br.get_bit()?));
            }
        }
        VT_ATTR_BYTES => {
            for _ in 0..n_rows {
                out.push(AttrValue::Bytes(r.bytes()?.to_vec()));
            }
        }
        VT_ATTR_OTHER => {
            for _ in 0..n_rows {
                out.push(AttrValue::Other(r.bytes()?.to_vec()));
            }
        }
        VT_ATTR_MIXED => {
            for _ in 0..n_rows {
                out.push(read_tagged_attr(&mut r)?);
            }
        }
        other => {
            return Err(CodecError::BadTag {
                what: "attribute column",
                tag: other,
            })
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attr_columns_round_trip() {
        let cases: Vec<Vec<AttrValue>> = vec![
            vec![AttrValue::Str("a".into()), AttrValue::Str("a".into())],
            vec![AttrValue::Int(1), AttrValue::Int(-2)],
            vec![AttrValue::Double(1.5), AttrValue::Double(f64::MIN)],
            vec![AttrValue::Bool(true), AttrValue::Bool(false)],
            vec![AttrValue::Bytes(vec![1, 2]), AttrValue::Bytes(vec![])],
            vec![AttrValue::Other(vec![9]), AttrValue::Other(vec![8])],
            vec![
                AttrValue::Int(1),
                AttrValue::Str("mixed".into()),
                AttrValue::Bool(true),
            ],
        ];
        for vals in cases {
            let refs: Vec<&AttrValue> = vals.iter().collect();
            let mut dict = DictBuilder::default();
            let enc = encode_attr_column(&refs, &mut dict, &EncodeOpts::default());
            let g = GlobalDict::default();
            let d = decode_dict(&dict.encode(&g, &EncodeOpts::default()), &NoGlobal).unwrap();
            let back = decode_attr_column(&enc, vals.len(), &d).unwrap();
            assert_eq!(back, vals);
        }
    }
}
