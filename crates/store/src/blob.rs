//! The one direct call into `sqlite3`, and the only `unsafe` in this
//! directory.
//!
//! Its own file so "where is the unsafe code" has a one-word answer. Nothing
//! here knows what a block is: it opens one `blocks.payload` cell, reads its
//! length, fills a slice from an offset, and closes. [`super::headers`] is
//! the only caller.

use anyhow::Result;
use rusqlite::Connection;

/// A read-only handle on one `blocks.payload` cell, closed on drop.
///
/// Calls `sqlite3` directly instead of going through `rusqlite`'s blob
/// wrapper, which sits behind a Cargo feature for four functions. The handle
/// is opened once, never cloned, borrows the connection for its lifetime, and
/// is closed exactly once.
pub(super) struct Blob<'a> {
    handle: *mut rusqlite::ffi::sqlite3_blob,
    conn: std::marker::PhantomData<&'a Connection>,
}

impl<'a> Blob<'a> {
    pub(super) fn open(conn: &'a Connection, rowid: i64) -> Option<Self> {
        let mut handle = std::ptr::null_mut();
        // SAFETY: `conn` is open for the whole of `'a`, the three names are
        // static nul-terminated literals, and `handle` is only read when
        // sqlite reports success -- on failure sqlite sets it to null itself.
        let rc = unsafe {
            rusqlite::ffi::sqlite3_blob_open(
                conn.handle(),
                c"main".as_ptr(),
                c"blocks".as_ptr(),
                c"payload".as_ptr(),
                rowid,
                0, // read-only
                &mut handle,
            )
        };
        match rc == rusqlite::ffi::SQLITE_OK && !handle.is_null() {
            true => Some(Blob {
                handle,
                conn: std::marker::PhantomData,
            }),
            false => None,
        }
    }

    pub(super) fn len(&self) -> usize {
        // SAFETY: `self.handle` is open until `Drop` runs.
        unsafe { rusqlite::ffi::sqlite3_blob_bytes(self.handle) }.max(0) as usize
    }

    /// Fill `out` from `offset`, reading only the pages that hold it.
    pub(super) fn read_at(&self, out: &mut [u8], offset: usize) -> Result<()> {
        if out.is_empty() {
            return Ok(());
        }
        let (n, at) = match (i32::try_from(out.len()), i32::try_from(offset)) {
            (Ok(n), Ok(at)) => (n, at),
            // sqlite's own blob API is 32-bit and its length limit is well
            // under 2 GiB, so this branch is unreachable in practice.
            _ => anyhow::bail!("block payload offset {offset} is beyond what sqlite can address"),
        };
        // SAFETY: `out` is valid for `n` writable bytes, and sqlite writes
        // exactly `n` of them or none at all and returns an error code.
        let rc = unsafe {
            rusqlite::ffi::sqlite3_blob_read(self.handle, out.as_mut_ptr().cast(), n, at)
        };
        match rc == rusqlite::ffi::SQLITE_OK {
            true => Ok(()),
            false => Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rc),
                Some(format!("reading {n} bytes of a block payload at {at}")),
            )
            .into()),
        }
    }
}

impl Drop for Blob<'_> {
    fn drop(&mut self) {
        // SAFETY: opened once and closed once; the handle is not used after.
        unsafe { rusqlite::ffi::sqlite3_blob_close(self.handle) };
    }
}
