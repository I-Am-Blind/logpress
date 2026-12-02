//! The query cache's place in the data directory: the subdirectory it owns,
//! and how many bytes that subdirectory costs.
//!
//! Nothing here reads the cache's own contents. These are the two facts the
//! store needs: which directory retention deletes, and how many bytes it is
//! using when an operator asks.

use std::path::Path;

/// Subdirectory of the data directory the query cache owns entirely.
pub const QUERY_CACHE_DIR: &str = "query-cache";

/// Bytes the query cache occupies under `data_dir`, for `logpress stats`.
///
/// Reads the filesystem instead of the cache's own index, so the count
/// includes SQLite's pages and its write-ahead log.
pub fn query_cache_bytes(data_dir: &Path) -> u64 {
    let dir = data_dir.join(QUERY_CACHE_DIR);
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .filter_map(|e| e.ok())
        .filter_map(|e| e.metadata().ok())
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .sum()
}
