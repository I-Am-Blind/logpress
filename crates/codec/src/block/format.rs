//! On-disk constants: every byte value that appears inside a block.
//!
//! Column roles, body kinds, group kinds, column codec tags and the severity
//! table limits. These are normative: SPEC.md quotes them, so a value may be
//! added but never reassigned. This file depends on nothing else in the
//! crate; a diff here is a wire-format change.

pub const ROLE_DICT: u8 = 1;
pub const ROLE_TS: u8 = 2;
pub const ROLE_REPEAT: u8 = 3;
pub const ROLE_KIND: u8 = 4;
pub const ROLE_TPL: u8 = 5;
pub const ROLE_OBS: u8 = 6;
pub const ROLE_SEV: u8 = 7;
pub const ROLE_SEV_ESC: u8 = 8;
pub const ROLE_SEVTEXT: u8 = 9;
pub const ROLE_RES: u8 = 10;
pub const ROLE_SCOPE: u8 = 11;
pub const ROLE_RESTBL: u8 = 12;
pub const ROLE_SCOPETBL: u8 = 13;
pub const ROLE_IDPRES: u8 = 14;
pub const ROLE_TRACEID: u8 = 15;
pub const ROLE_SPANID: u8 = 16;
pub const ROLE_DROPPED: u8 = 17;
pub const ROLE_FLAGS: u8 = 18;
pub const ROLE_OVERFLOW: u8 = 19;
pub const ROLE_STACKHASH: u8 = 20;
pub const ROLE_BODYOTHER: u8 = 21;
/// Per live event: which context it belongs to, run-length encoded because a
/// request's several log lines all reference the same one.
pub const ROLE_CTX: u8 = 22;
/// The block's table of contexts, each a list of shared attributes.
pub const ROLE_CTXTBL: u8 = 23;
pub const ROLE_VAR: u8 = 32;
pub const ROLE_ATTR: u8 = 33;
pub const ROLE_ATTRIRREG: u8 = 34;
pub const ROLE_ATTREXC: u8 = 35;

// --------------------------------------------------------------- header flags

/// Header flag bit 0: the block ends with the eight-byte integrity trailer.
///
/// A flag bit is only ever usable in a version bump, because a reader of an
/// older version cannot be taught to look at it after the fact.
pub const FLAG_TRAILER: u8 = 0x01;

/// Flag bits with no meaning. A writer MUST leave them zero and a reader
/// rejects a block that sets one, so a later version can give one an answer
/// rather than inherit a byte that may hold anything.
pub(super) const FLAG_RESERVED: u8 = !FLAG_TRAILER;

/// Bytes of integrity trailer: `fnv1a64` of everything before it, little-endian.
pub(super) const TRAILER_BYTES: usize = 8;

// ---------------------------------------------------------------- body kinds

pub const KIND_TEMPLATE: u8 = 0;
pub const KIND_OVERFLOW: u8 = 1;
pub const KIND_STACK_TEMPLATE: u8 = 2;
pub const KIND_STACK_OVERFLOW: u8 = 3;
pub const KIND_OTHER: u8 = 4;

pub(super) const GK_TEMPLATE: u8 = 0;
pub(super) const GK_OVERFLOW: u8 = 1;
pub(super) const GK_OTHER: u8 = 2;

pub(super) const CODEC_STORED: u8 = 0;
pub(super) const CODEC_ZSTD: u8 = 1;
pub(super) const CODEC_ZSTD_DICT: u8 = 2;

/// Maximum severity codes that fit the 3-bit severity stream before escaping.
pub(super) const SEV_TABLE_MAX: usize = 7;
pub(super) const SEV_ESCAPE: u8 = 7;

/// Human-readable name for a column role, for stats output.
pub fn role_name(role: u8) -> &'static str {
    match role {
        ROLE_DICT => "dict",
        ROLE_TS => "ts",
        ROLE_REPEAT => "repeat",
        ROLE_KIND => "kind",
        ROLE_TPL => "tpl",
        ROLE_OBS => "obs",
        ROLE_SEV => "sev",
        ROLE_SEV_ESC => "sev_esc",
        ROLE_SEVTEXT => "sevtext",
        ROLE_RES => "res",
        ROLE_SCOPE => "scope",
        ROLE_RESTBL => "restbl",
        ROLE_SCOPETBL => "scopetbl",
        ROLE_IDPRES => "idpres",
        ROLE_TRACEID => "traceid",
        ROLE_SPANID => "spanid",
        ROLE_DROPPED => "dropped",
        ROLE_FLAGS => "flags",
        ROLE_OVERFLOW => "overflow",
        ROLE_STACKHASH => "stackhash",
        ROLE_BODYOTHER => "bodyother",
        ROLE_CTX => "ctx",
        ROLE_CTXTBL => "ctxtbl",
        ROLE_VAR => "var",
        ROLE_ATTR => "attr",
        ROLE_ATTRIRREG => "attrirreg",
        ROLE_ATTREXC => "attrexc",
        _ => "unknown",
    }
}
