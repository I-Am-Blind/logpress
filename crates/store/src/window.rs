//! A time window as SQLite sees it, and the predicate that selects blocks in
//! it.
//!
//! A window is `u64` nanoseconds elsewhere in this codebase; SQLite's
//! integers are signed, so an unclamped `u64::MAX` casts to `-1` and silently
//! matches no blocks instead of every block. The clamp and the overlap
//! `WHERE` clause both live here, once, so neither can drift out of sync.

use rusqlite::types::Value;

/// The `WHERE` clause selecting blocks whose stored time range overlaps a
/// window, with `?1` and `?2` bound from [`SqlWindow::params`].
///
/// Overlap, not containment: a block is kept when any part of it falls in the
/// window, since a block straddling either edge still holds rows the query
/// asked for. `blocks_ts` indexes `(ts_min, ts_max)`, so the index alone
/// answers this, without reading rows.
pub(crate) const BLOCK_OVERLAPS: &str = "ts_max >= ?1 AND ts_min <= ?2";

/// A `[since, until]` window narrowed to what SQLite can actually hold.
///
/// Construct it once beside the query and pass [`params`](Self::params) to the
/// statement. The type exists so the clamp cannot be forgotten: there is no way
/// to get an `i64` pair out of a `u64` window here without going through it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SqlWindow {
    lo: i64,
    hi: i64,
}

impl SqlWindow {
    /// Clamp a nanosecond window to the signed range SQLite stores.
    ///
    /// `u64::MAX`, which means "no upper bound" elsewhere in this codebase,
    /// becomes `i64::MAX`, not `-1`. Nothing real reaches the clamp:
    /// `i64::MAX` nanoseconds is the year 2262.
    pub(crate) fn new(since: u64, until: u64) -> Self {
        Self {
            lo: since.min(i64::MAX as u64) as i64,
            hi: until.min(i64::MAX as u64) as i64,
        }
    }

    /// The two bound parameters, in the order [`BLOCK_OVERLAPS`] expects.
    pub(crate) fn params(&self) -> [Value; 2] {
        [Value::Integer(self.lo), Value::Integer(self.hi)]
    }

    /// The lower bound, for a statement that binds it somewhere other than `?1`.
    pub(crate) fn lo(&self) -> i64 {
        self.lo
    }

    /// The upper bound, for a statement that binds it somewhere other than `?2`.
    pub(crate) fn hi(&self) -> i64 {
        self.hi
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unbounded_upper_limit_does_not_become_negative_one() {
        assert_eq!(u64::MAX as i64, -1, "the hazard this guards against");
        let w = SqlWindow::new(0, u64::MAX);
        assert_eq!(w.hi(), i64::MAX);
        assert!(w.hi() > 0, "an unbounded window must not select nothing");
    }

    #[test]
    fn an_ordinary_window_passes_through_unchanged() {
        let w = SqlWindow::new(1_700_000_000_000_000_000, 1_700_000_050_000_000_000);
        assert_eq!(w.lo(), 1_700_000_000_000_000_000);
        assert_eq!(w.hi(), 1_700_000_050_000_000_000);
    }

    #[test]
    fn params_are_in_the_order_the_predicate_binds_them() {
        let w = SqlWindow::new(7, 9);
        assert_eq!(w.params(), [Value::Integer(7), Value::Integer(9)]);
        assert!(BLOCK_OVERLAPS.contains("?1"));
        assert!(BLOCK_OVERLAPS.contains("?2"));
    }
}
