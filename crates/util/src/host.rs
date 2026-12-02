//! The name this machine reports for itself.

/// The host name the operating system reports: `None` when the call fails, and
/// when the name is empty or not UTF-8.
///
/// `gethostname(3)`, on Linux and macOS alike: the name `hostname(1)` prints.
#[cfg(unix)]
pub fn name() -> Option<String> {
    // 256 bytes holds any name with its terminating NUL: macOS caps a host
    // name at 255 bytes and Linux at 64.
    let mut buf = [0u8; 256];
    // SAFETY: `buf` is writable for `buf.len()` bytes, and `gethostname`
    // writes at most that many bytes into it and touches nothing else.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc != 0 {
        return None;
    }
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let name = std::str::from_utf8(&buf[..len]).ok()?;
    (!name.is_empty()).then(|| name.to_string())
}

#[cfg(not(unix))]
pub fn name() -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// On every unix, macOS included, where no file holds the name.
    #[cfg(unix)]
    #[test]
    fn a_unix_host_reports_a_name() {
        assert!(name().is_some(), "gethostname reported no name");
    }

    /// The kernel's own record of the name, which is what `gethostname` reads.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_name_is_the_one_the_kernel_holds() {
        let kernel = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap();
        assert_eq!(name().as_deref(), Some(kernel.trim_end()));
    }
}
