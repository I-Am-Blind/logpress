//! Reading what the host will actually give this process.
//!
//! [`physical_memory_bytes`] and [`free_disk_bytes`] return [`None`], not a
//! guess, when the platform will not say.
//!
//! `free_disk_bytes` is for diagnosing a failed write, not for refusing work
//! in advance. See ADR 0002:
//! [`docs/adr/0002-free-space-is-a-diagnosis-not-a-gate.md`][adr].
//!
//! [adr]: https://github.com/logpress/logpress/blob/main/docs/adr/0002-free-space-is-a-diagnosis-not-a-gate.md

/// The machine's physical memory in bytes, or `None` when it will not say.
///
/// This is physical memory, not what a cgroup or `ulimit -v` allows: a
/// container with a tighter limit still reads the host's full amount.
#[cfg(unix)]
pub fn physical_memory_bytes() -> Option<u64> {
    // SAFETY: `sysconf` reads a static system value and touches nothing this
    // process owns. It returns -1 with errno set for a name it does not know.
    let pages = unsafe { libc::sysconf(libc::_SC_PHYS_PAGES) };
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if pages <= 0 || page_size <= 0 {
        return None;
    }
    (pages as u64).checked_mul(page_size as u64)
}

#[cfg(not(unix))]
pub fn physical_memory_bytes() -> Option<u64> {
    None
}

/// Bytes an unprivileged process may still write to the filesystem holding
/// `path`, or `None` when it will not say.
///
/// Uses `f_bavail`, not `f_bfree`, to exclude the reserve most filesystems
/// keep for root. Returns `None` instead of zero on failure, since zero would
/// look like a genuinely full disk.
#[cfg(unix)]
pub fn free_disk_bytes(path: &std::path::Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: `c` is a NUL-terminated path this process owns for the length of
    // the call, and `buf` is a correctly sized, correctly aligned `statvfs`
    // that the call only writes into. `statvfs` reads filesystem metadata and
    // touches nothing else of ours.
    let stat = unsafe {
        let mut buf = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        if libc::statvfs(c.as_ptr(), buf.as_mut_ptr()) != 0 {
            return None;
        }
        buf.assume_init()
    };
    // `f_frsize` is the fragment size `f_bavail` counts in; `f_bsize` is the
    // I/O size and would overstate headroom where the two differ.
    let frsize = stat.f_frsize as u64;
    let avail = stat.f_bavail as u64;
    frsize.checked_mul(avail)
}

#[cfg(not(unix))]
pub fn free_disk_bytes(_path: &std::path::Path) -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn the_machine_reports_a_plausible_amount_of_memory() {
        let n = physical_memory_bytes().expect("no physical memory reported");
        // 64 MiB is below any machine that built this; 1 PiB is above any that will run it.
        assert!(n >= 64 << 20, "{n} bytes is not a machine");
        assert!(n <= 1 << 50, "{n} bytes is not a machine either");
    }

    #[cfg(unix)]
    #[test]
    fn the_filesystem_reports_headroom_that_is_not_a_guess() {
        let dir = tempfile::tempdir().expect("tempdir");
        let n = free_disk_bytes(dir.path()).expect("no free space reported");
        assert!(n > 0, "a filesystem this test just wrote to has no room");
        // Upper bound catches a wrong field in the frsize * bavail multiplication.
        assert!(n <= 1 << 60, "{n} bytes is not a filesystem");
    }

    #[cfg(unix)]
    #[test]
    fn a_path_that_does_not_exist_reports_nothing_rather_than_zero() {
        assert_eq!(
            free_disk_bytes(std::path::Path::new("/nonexistent-logpress-limits-test")),
            None
        );
    }
}
