//! Static table of OpenTelemetry semantic-convention attribute keys.
//!
//! Generated at build time from the vendored registry, so a key like
//! `http.request.method` costs one or two bytes instead of eighteen. An id is
//! `index + 1` into the sorted table; `0` means "not a semantic-convention
//! key" and sends the caller to the per-database dynamic dictionary.
//!
//! The id is a position in a table compiled into the binary, not a name:
//! adding, removing or reordering a key changes what every later id means,
//! and nothing catches that at read time. [`ATTR_TABLE_VERSION`] names this
//! build's id assignment so peers can compare and refuse; it is normative,
//! see SPEC.md §1.4.
//!
//! [`ATTR_TABLE_VERSION`] is derived from the sorted key list alone (`build.rs`),
//! so it changes exactly when some id's meaning changes. It is an identity,
//! not an ordinal: consumers compare it for equality only. [`SEMCONV_VERSION`]
//! separately names the vendored registry release.

include!(concat!(env!("OUT_DIR"), "/semconv_gen.rs"));

/// First id handed out by the dynamic dictionary. Chosen well above the static
/// table so the two id spaces never collide as the registry grows.
pub const DYNAMIC_KEY_BASE: u32 = 65_536;

/// Static id for `name`, or `None` if it is not a semantic-convention key.
#[inline]
pub fn key_id(name: &str) -> Option<u32> {
    SEMCONV_KEYS.binary_search(&name).ok().map(|i| i as u32 + 1)
}

/// Inverse of [`key_id`] for ids below [`DYNAMIC_KEY_BASE`].
#[inline]
pub fn key_name(id: u32) -> Option<&'static str> {
    if id == 0 {
        return None;
    }
    SEMCONV_KEYS.get(id as usize - 1).copied()
}

/// Recomputes [`ATTR_TABLE_VERSION`] from the compiled table.
///
/// The derivation SPEC.md §1.4 specifies: FNV-1a 64-bit over every key in
/// table order, each followed by one `\n`, folded to 32 bits with
/// `(h >> 32) ^ (h & 0xffff_ffff)`. `build.rs` computes the same value from
/// the YAML before the table exists; this recomputes it from the table
/// itself, and a test asserts the two agree. Prefer the constant; this
/// exists so the derivation stays a runnable check, not only a comment.
#[must_use]
pub fn compute_attr_table_version() -> u32 {
    let mut framed = Vec::with_capacity(SEMCONV_KEYS.iter().map(|k| k.len() + 1).sum());
    for k in SEMCONV_KEYS.iter() {
        framed.extend_from_slice(k.as_bytes());
        framed.push(b'\n');
    }
    let h = crate::hash::fnv1a64(&framed);
    ((h >> 32) ^ (h & 0xffff_ffff)) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Checked-in identity of the table this tree ships.
    ///
    /// Changing the registry changes `ATTR_TABLE_VERSION` and breaks this
    /// equality; fix it by updating this value and SPEC.md §1.4 and Appendix A
    /// to match the new table.
    ///
    /// A digest, not a golden list of first/last keys: a key inserted in the
    /// middle renumbers the tail without moving either end, so an endpoint
    /// check would miss it. `KEY_COUNT` and the endpoints are pinned too, so
    /// a failing test says what moved.
    const GOLDEN_ATTR_TABLE_VERSION: u32 = 0x6754_2cf0;
    const GOLDEN_KEY_COUNT: usize = 915;
    const GOLDEN_SEMCONV_VERSION: &str = "1.38.0";
    const GOLDEN_FIRST_KEY: &str = "actian.ingres";
    const GOLDEN_LAST_KEY: &str = "zos.sysplex.name";

    #[test]
    fn table_is_sorted_and_nonempty() {
        assert!(
            SEMCONV_KEYS.len() > 500,
            "table looks truncated: {}",
            SEMCONV_KEYS.len()
        );
        assert!(SEMCONV_KEYS.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn common_keys_resolve_and_round_trip() {
        for k in [
            "service.name",
            "http.request.method",
            "db.system",
            "host.name",
        ] {
            let id = key_id(k).unwrap_or_else(|| panic!("{k} missing from semconv table"));
            assert_eq!(key_name(id), Some(k));
            assert!(id < DYNAMIC_KEY_BASE);
        }
    }

    #[test]
    fn unknown_key_has_no_static_id() {
        assert_eq!(key_id("my.app.custom_field"), None);
        assert_eq!(key_name(0), None);
    }

    #[test]
    fn hot_keys_cost_at_most_two_bytes() {
        // 1-2 byte varints require ids below 16384.
        assert!(
            SEMCONV_KEYS.len() < 16_384,
            "table too large for 2-byte key ids"
        );
    }

    #[test]
    fn attr_table_version_matches_the_documented_derivation() {
        assert_eq!(
            compute_attr_table_version(),
            ATTR_TABLE_VERSION,
            "build.rs and semconv::compute_attr_table_version disagree; one of the two \
             copies of the derivation (build.rs, or this module) has drifted"
        );
    }

    #[test]
    fn attr_table_version_pins_the_id_assignment() {
        assert_eq!(
            SEMCONV_KEYS.len(),
            GOLDEN_KEY_COUNT,
            "the semconv key table changed size ({} -> {})",
            GOLDEN_KEY_COUNT,
            SEMCONV_KEYS.len()
        );
        assert_eq!(SEMCONV_KEYS[0], GOLDEN_FIRST_KEY, "id 1 changed meaning");
        assert_eq!(
            SEMCONV_KEYS[SEMCONV_KEYS.len() - 1],
            GOLDEN_LAST_KEY,
            "the last id changed meaning"
        );
        assert_eq!(
            ATTR_TABLE_VERSION, GOLDEN_ATTR_TABLE_VERSION,
            "the static attribute-key id assignment changed: {GOLDEN_ATTR_TABLE_VERSION:#010x} \
             -> {ATTR_TABLE_VERSION:#010x}. Every sealed block written by an older build now \
             disagrees with this one about what its static key ids mean. If that is intended: \
             set GOLDEN_ATTR_TABLE_VERSION to the new value and update SPEC.md 1.4 and \
             Appendix A. If it is not, revert semconv/attributes.yaml."
        );
        // Provenance is pinned separately: it can move on its own
        // (re-vendoring a release that touched no key), so it is not the
        // number peers compare.
        assert_eq!(SEMCONV_VERSION, GOLDEN_SEMCONV_VERSION);
    }
}
