//! The wide half of a seal: compressing already-decided column bytes on
//! N threads.
//!
//! By the time a column arrives here it is bytes. Nothing here decides how
//! a stream is packed.

use super::*;

/// What one column compresses to: the codec tag, the id of the zstd dictionary
/// it was compressed against, and the bytes the payload will carry.
type Compressed = (u8, u32, Vec<u8>);

/// Compress every column of a block, on `threads` threads.
///
/// Safe to run wide: by the time a column reaches here, encoding selection
/// (which mutates the shared dictionary and must run sequentially) is done,
/// and [`compress_column`] is a pure function of the bytes, role, dictionaries
/// and level.
///
/// Results are placed by column index, not completion order, so the payload
/// is byte-identical at any thread count. No error short-circuits: every
/// column is compressed, so the error returned is always the first by index.
///
/// Columns are claimed one at a time from a shared cursor, not split into
/// fixed chunks up front, because column sizes vary by orders of magnitude
/// and a static split could hand one thread all the large ones.
pub(super) fn compress_columns(
    cols: &[(u8, u32, u32, Vec<u8>)],
    dicts: &ZDicts,
    level: i32,
    threads: usize,
) -> Vec<Result<Compressed>> {
    let one = |i: usize| compress_column(&cols[i].3, cols[i].0, dicts, level);
    let threads = threads.min(cols.len());
    if threads <= 1 {
        return (0..cols.len()).map(one).collect();
    }

    let cursor = AtomicUsize::new(0);
    let claimed = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                let (one, cursor) = (&one, &cursor);
                scope.spawn(move || {
                    let mut mine = Vec::new();
                    loop {
                        let i = cursor.fetch_add(1, Ordering::Relaxed);
                        if i >= cols.len() {
                            return mine;
                        }
                        mine.push((i, one(i)));
                    }
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap_or_else(|p| std::panic::resume_unwind(p)))
            .collect::<Vec<_>>()
    });

    let mut out: Vec<(usize, Result<Compressed>)> = claimed.into_iter().flatten().collect();
    out.sort_unstable_by_key(|&(i, _)| i);
    out.into_iter().map(|(_, r)| r).collect()
}
