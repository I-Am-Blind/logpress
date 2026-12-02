//! The `Store` handle itself, and the lock that makes it the only writer.
//!
//! Opening a data directory is two decisions: which connections a handle
//! holds, and whether this process may write at all. Two writers on one
//! directory corrupt the WAL and store every block twice, and nothing but
//! the lock below detects it, so the lock, the inode it was taken on, and
//! the check that it is still the same inode are kept together with the
//! struct that carries them.

use super::day_file::pragmas;
use super::schema::META_SCHEMA;
use anyhow::{Context, Result};
use logpress_config::Storage;
use rusqlite::{Connection, OpenFlags};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub struct Store {
    /// Held for as long as the store is open. Dropping it closes the file
    /// descriptor, which is what releases the lock.
    _lock: Option<std::fs::File>,
    /// The inode `lock` had when it was taken. A lock is held on a file, not
    /// on a path, so unlinking the file releases nothing and lets a second
    /// writer lock the replacement: see [`Store::still_ours`].
    lock_inode: Option<u64>,
    pub(super) dir: PathBuf,
    pub(super) meta: Connection,
    /// Currently open day file, keyed by its YYYYMMDD stamp.
    pub(super) day: Option<(u32, Connection)>,
    /// Storage settings, kept so every connection this store opens later,
    /// day files included, gets the same pragmas as `meta`.
    pub(super) cfg: Storage,
    /// Interned service and host ids, so a block naming the same service as the
    /// last one costs no SQL at all. Both tables are append-only, so a cached
    /// id can never go stale.
    pub(super) services: HashMap<String, i64>,
    pub(super) hosts: HashMap<String, i64>,
    /// True once [`Store::enforce_retention`] has run for this handle. Only
    /// that first pass can be looking at a directory this process did not
    /// fill, so only it warns about what it is about to delete.
    pub(super) retention_ran: bool,
}

/// Take an exclusive advisory lock on the data directory.
///
/// Two writers on one directory corrupt the WAL and race SQLite. `logpress run`
/// and `logpress collector` share a default data directory, so that is
/// reachable by accident.
///
/// Uses `flock` instead of a pid file: the kernel drops the lock whenever
/// the process dies, while a pid file needs staleness detection, which needs
/// racy, non-portable liveness checks. Advisory instead of mandatory is
/// fine, since the only thing that must respect it is us.
#[cfg(unix)]
fn lock_dir(dir: &Path) -> Result<std::fs::File> {
    use std::os::unix::io::AsRawFd;
    let path = dir.join("lock");
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    // SAFETY: `f` is an open file for the duration of the call.
    let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        let e = std::io::Error::last_os_error();
        if e.kind() == std::io::ErrorKind::WouldBlock {
            anyhow::bail!(
                "another logpress process is already writing to {} \
                 (two writers on one data directory corrupt it). \
                 Use a different --data directory, or stop the other process.",
                dir.display()
            );
        }
        return Err(anyhow::Error::new(e).context(format!("locking {}", path.display())));
    }
    Ok(f)
}

#[cfg(not(unix))]
fn lock_dir(_dir: &Path) -> Result<std::fs::File> {
    anyhow::bail!("logpress requires a unix platform")
}

/// The inode a file is on, or `None` where that cannot be read.
///
/// `None` means "cannot tell", never "changed": refusing to store a block
/// because a `stat` failed would turn a transient error into data loss.
#[cfg(unix)]
fn inode(m: &std::fs::Metadata) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    Some(m.ino())
}

#[cfg(not(unix))]
fn inode(_m: &std::fs::Metadata) -> Option<u64> {
    None
}

/// The metadata database's file name, inside the data directory.
///
/// Named once, here, instead of hardcoded wherever a caller needs to know
/// it. A file name other code has to know by heart is the schema leaking;
/// this constant is the small end of the same leak the summary accessors
/// close.
const META_DB: &str = "meta.db";

/// Open `meta.db` under `dir` read-only.
///
/// The writer thread owns the store; this is a second connection to the same
/// file, which SQLite in WAL mode is built for. Read-only so that a lookup can
/// never create the file, take a write lock, or run a schema.
pub(super) fn open_meta_readonly(dir: &Path) -> Result<Connection> {
    let path = dir.join(META_DB);
    Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("opening {} read-only", path.display()))
}

/// Whether `dir` holds a store at all.
///
/// A directory with no `meta.db` is simply one nothing has been written to
/// yet; some callers need to report that instead of treating it as an
/// error, so this returns a bool, not a `Result`.
pub fn is_data_dir(dir: &Path) -> bool {
    dir.join(META_DB).is_file()
}

impl Store {
    pub fn open_with(dir: impl AsRef<Path>, cfg: &Storage) -> Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("creating data dir {}", dir.display()))?;
        let lock = lock_dir(&dir)?;
        let meta = Connection::open(dir.join(META_DB))?;
        meta.execute_batch(&pragmas(cfg))?;
        meta.execute_batch(META_SCHEMA)?;
        let mut st = Store {
            lock_inode: lock.metadata().ok().as_ref().and_then(inode),
            _lock: Some(lock),
            dir,
            meta,
            day: None,
            cfg: cfg.clone(),
            services: HashMap::new(),
            hosts: HashMap::new(),
            retention_ran: false,
        };
        st.stamp_versions()?;
        Ok(st)
    }

    /// Open an existing store without the ability to change it.
    ///
    /// `open_with` creates the directory and runs the schema, which is right
    /// for the writer and wrong for everything else: a query or a dashboard
    /// process would create `meta.db` where there was none, and take a write
    /// lock on a store a running agent owns. This opens `meta.db` read-only
    /// and runs no migration, so a reader cannot disturb a writer, and a
    /// typo in a path is an error, not a new empty store. The scan path
    /// opens day files read-only too.
    pub fn open_readonly(dir: impl AsRef<Path>, cfg: &Storage) -> Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        if !is_data_dir(&dir) {
            anyhow::bail!(
                "{} is not a logpress data directory (no meta.db)",
                dir.display()
            );
        }
        let meta = open_meta_readonly(&dir)?;
        // Pragmas that only affect this connection's own behaviour are still
        // worth applying; journal_mode is not settable on a read-only
        // connection and is not needed, since the writer set it.
        if let Some(n) = cfg.sqlite_cache_size {
            meta.pragma_update(None, "cache_size", n)?;
        }
        if let Some(n) = cfg.sqlite_mmap_size {
            meta.pragma_update(None, "mmap_size", n as i64)?;
        }
        // No lock: readers must coexist with the writer, and with each other.
        Ok(Store {
            _lock: None,
            lock_inode: None,
            dir,
            meta,
            day: None,
            cfg: cfg.clone(),
            services: HashMap::new(),
            hosts: HashMap::new(),
            retention_ran: false,
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Whether this process still owns the directory it locked.
    ///
    /// `flock` locks an open file, not a path. If the data directory is
    /// deleted while an agent is running (as every test harness here does
    /// before a load, with `rm -rf` or `shutil.rmtree`), the lock is still
    /// held, on a file nothing can reach any more. A second agent then
    /// creates and takes a new `lock`, and both processes write day files
    /// into the same directory. The surviving store holds each block twice:
    /// byte-identical, since the same input encodes the same way, and
    /// invisible, since the losing process's `meta.db` was unlinked with
    /// everything else, so no counter, registry or rollup in the surviving
    /// store ever saw the extra events.
    ///
    /// Costs one `stat` per sealed block, roughly once per hundred thousand
    /// events, and nothing per event.
    pub(super) fn still_ours(&self) -> Result<()> {
        let Some(had) = self.lock_inode else {
            return Ok(());
        };
        let now = std::fs::metadata(self.dir.join("lock"))
            .ok()
            .as_ref()
            .and_then(inode)
            .unwrap_or(had);
        if now != had {
            anyhow::bail!(
                "the lock on {} is not the one this process took, so the directory has been \
                 replaced underneath it and another agent may now own it. Refusing to write: \
                 two writers on one directory store every block twice.",
                self.dir.display()
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::*;
    use logpress_util::time::day_start_nanos;

    #[test]
    fn a_second_writer_on_one_directory_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let first = Store::open_with(d.path(), &Storage::default()).unwrap();
        let m = match Store::open_with(d.path(), &Storage::default()) {
            Ok(_) => panic!("a second writer must be refused"),
            Err(e) => format!("{e:#}"),
        };
        assert!(
            m.contains("already writing"),
            "error must say what is wrong: {m}"
        );
        assert!(
            m.contains(&d.path().display().to_string()),
            "and which directory: {m}"
        );
        // The lock is the open descriptor, so dropping the store frees it.
        drop(first);
        Store::open_with(d.path(), &Storage::default())
            .expect("the lock must be released when the first store is dropped");
    }

    #[test]
    fn readers_are_not_blocked_by_the_writer_lock() {
        let d = tempfile::tempdir().unwrap();
        let _w = Store::open_with(d.path(), &Storage::default()).unwrap();
        Store::open_readonly(d.path(), &Storage::default())
            .expect("a reader must coexist with the writer");
        Store::open_readonly(d.path(), &Storage::default()).expect("and with another reader");
    }

    #[test]
    fn a_store_whose_lock_was_replaced_refuses_to_write() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let written = write_corpus(&mut st, 1, 1);
        let day = st.day_stamps().unwrap()[0];
        let (sealed, _, _) = small_block_at(day_start_nanos(day) + 3_600_000_000_000);

        // `rm -rf` on a live data directory, which is what every harness here
        // does before a load.
        std::fs::remove_file(d.path().join("lock")).unwrap();
        let second = Store::open_with(d.path(), &Storage::default()).unwrap();
        assert!(
            second.lock_inode.is_some(),
            "the second agent must really have taken a lock of its own"
        );

        let e = st.write_block(&sealed).unwrap_err().to_string();
        assert!(e.contains("has been replaced"), "{e}");
        assert_eq!(
            st.stats().unwrap().events,
            written,
            "the block the first agent could not own must not be in the store"
        );
    }
}
