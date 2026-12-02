//! The tag byte at the head of every column, and what each one means.

use super::*;

// String column tags.
pub const VT_CONST: u8 = 0;
pub const VT_DICT: u8 = 1;
pub const VT_RAW: u8 = 2;
pub const VT_INT: u8 = 3;
pub const VT_DEC: u8 = 4;
pub const VT_UUID: u8 = 5;
pub const VT_IPV4: u8 = 6;
pub const VT_DUR: u8 = 7;
pub const VT_BOOL: u8 = 8;
/// Integers as frame-of-reference bit packing: one shared minimum plus a fixed
/// bit width. Beats varints whenever values are large but tightly clustered.
pub const VT_INT_FOR: u8 = 9;
pub const VT_HEX: u8 = 10;
/// Front coding: each value stores how many leading bytes it shares with its
/// predecessor, then only the divergent tail. Format-agnostic; shrinks any
/// column with a long common prefix, such as ISO timestamps.
pub const VT_FRONT: u8 = 11;
/// Run-length: a count per run plus the run's value, the run's value encoded
/// as a nested typed column. Aimed at columns that repeat one value for
/// stretches, such as a request-scope reference held across the lines one
/// request emits.
pub const VT_RLE: u8 = 12;
/// Successive differences, each a varint.
///
/// Byte-aligned, unlike frame-of-reference, so zstd can find structure in it.
/// Frame-of-reference compresses worse despite being smaller raw, which trips
/// up a selector that compares only uncompressed sizes.
pub const VT_INT_DELTA: u8 = 13;
// Attribute column tags.
pub const VT_ATTR_STR: u8 = 16;
pub const VT_ATTR_INT: u8 = 17;
pub const VT_ATTR_DOUBLE: u8 = 18;
pub const VT_ATTR_BOOL: u8 = 19;
pub const VT_ATTR_BYTES: u8 = 20;
pub const VT_ATTR_OTHER: u8 = 21;
pub const VT_ATTR_MIXED: u8 = 22;

/// Human-readable name for a value-type tag, for stats output.
pub fn vtype_name(t: u8) -> &'static str {
    match t {
        VT_CONST => "const",
        VT_DICT => "dict",
        VT_RAW => "raw",
        VT_INT => "int",
        VT_DEC => "dec",
        VT_UUID => "uuid",
        VT_IPV4 => "ipv4",
        VT_DUR => "dur",
        VT_BOOL => "bool",
        VT_INT_FOR => "int_for",
        VT_HEX => "hex",
        VT_FRONT => "front",
        VT_RLE => "rle",
        VT_INT_DELTA => "int_delta",
        VT_ATTR_STR => "attr_str",
        VT_ATTR_INT => "attr_int",
        VT_ATTR_DOUBLE => "attr_f64",
        VT_ATTR_BOOL => "attr_bool",
        VT_ATTR_BYTES => "attr_bytes",
        VT_ATTR_OTHER => "attr_other",
        VT_ATTR_MIXED => "attr_mixed",
        _ => "other",
    }
}

/// Whether a column of this role opens with a value-type tag, i.e. whether
/// [`vtype_name`] means anything for it.
///
/// [`ColumnStat::vtype`] is a column's first uncompressed byte. Only five
/// roles pick a representation and record it there:
///
/// | role | encoder |
/// |---|---|
/// | `obs` | [`encode_int_column`] |
/// | `sevtext`, `overflow`, `var` | [`encode_str_column`] |
/// | `attr` | [`encode_attr_column`] |
///
/// Every other role writes a bare stream (a bit vector, a run of varints, raw
/// little-endian ids, a `dod` timestamp block), so its first byte is data,
/// not a tag. Adding a role here means checking it against what
/// [`crate::block::BlockBuilder::seal`] actually writes as that first byte.
///
/// [`ColumnStat::vtype`]: crate::block::ColumnStat::vtype
pub fn role_is_typed(role: u8) -> bool {
    matches!(
        role,
        ROLE_OBS | ROLE_SEVTEXT | ROLE_OVERFLOW | ROLE_VAR | ROLE_ATTR
    )
}
