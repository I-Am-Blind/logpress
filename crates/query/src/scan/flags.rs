//! The environment switches that turn parts of the read path off.
//!
//! They exist so a measurement can isolate one stage, not as configuration.

/// `LOGPRESS_QUERY_ORIGINS=1` builds each row's template variables anyway.
///
/// Resolved once and passed down as a `RowFilter` field rather than read
/// inside the codec's row loop, which would be an uncached `getenv` on a hot
/// path.
///
/// Changes no answer, only what is allocated, so it is not part of the
/// result cache key: entries must be shared across either setting.
pub(super) fn origins_forced() -> bool {
    std::env::var("LOGPRESS_QUERY_ORIGINS").as_deref() == Ok("1")
}

/// `LOGPRESS_QUERY_BIGRAM=0` stops a `--contains` needle being tested against
/// each block's byte-pair map, so every block goes back to the payload read
/// it would otherwise skip.
///
/// Resolved once and passed down as a `BlockScan` field.
///
/// Not folded into the result cache's key, unlike `LOGPRESS_QUERY_PUSHDOWN`:
/// pushdown changes what a decoded block answers, so a cached answer taken
/// under one setting is wrong under the other. This only changes whether an
/// empty-answer block gets read to find that out, the same relation
/// `--trace-id`'s bloom has to the cache.
pub(super) fn bigram_enabled() -> bool {
    std::env::var("LOGPRESS_QUERY_BIGRAM").as_deref() != Ok("0")
}

/// `LOGPRESS_QUERY_TOKENS=0` stops a `--contains` needle's UUIDs and hex ids
/// being tested against each block's token filter.
///
/// Same shape as `LOGPRESS_QUERY_BIGRAM`: resolved once, passed down as a
/// `BlockScan` field, and not part of the result cache's key.
pub(super) fn tokens_enabled() -> bool {
    std::env::var("LOGPRESS_QUERY_TOKENS").as_deref() != Ok("0")
}

/// `LOGPRESS_QUERY_PAGE_CAP=0` puts a paged row query back to building every
/// matching row in a block and showing `--limit` of them.
///
/// Resolved once in `row_filter` and carried down as
/// `RowFilter::materialise_limit`.
///
/// Not part of the result cache key: it changes what is built, never what
/// is answered, so a block's stored page is the same either way.
pub(super) fn page_cap_enabled() -> bool {
    std::env::var("LOGPRESS_QUERY_PAGE_CAP").as_deref() != Ok("0")
}

/// `LOGPRESS_QUERY_PROBE=1` asks whether a block can hold the needle before
/// decoding it.
///
/// Off by default: front-coded columns build each value from the one
/// before, so the probe has to render the column exactly as the decode
/// would, and it pays that cost on every block to save decoding on few.
pub(super) fn probe_enabled() -> bool {
    std::env::var("LOGPRESS_QUERY_PROBE").as_deref() == Ok("1")
}

/// `LOGPRESS_QUERY_ROLLUP=0` puts every histogram back on the block scan.
///
/// The escape hatch if the minute counters are ever suspected of
/// disagreeing with a scan, and the way to A/B both paths in one binary.
pub(super) fn rollups_enabled() -> bool {
    std::env::var("LOGPRESS_QUERY_ROLLUP").as_deref() != Ok("0")
}
