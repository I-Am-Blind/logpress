//! Day files: naming them, creating them, opening them, measuring them.
//!
//! Blocks are the bulk and they age out a whole file at a time, so a day
//! file has a lifecycle a table does not: it is built under a name no
//! reader looks at, linked into place in one step, opened read-only by
//! every query and read-write by exactly one writer, and finally unlinked
//! with its two SQLite sidecars. Each of those rules is silent when broken,
//! a reader meeting a half-built file, a delete stranding a `-wal`, so they
//! are written once, here, instead of at the places that need them.

use super::schema::DAY_SCHEMA;
use super::Store;
use anyhow::{Context, Result};
use logpress_config::Storage;
use rusqlite::{Connection, OpenFlags};
use std::path::{Path, PathBuf};

/// Returns every free page to the filesystem, outside any transaction.
///
/// `PRAGMA incremental_vacuum` frees one page per step, so it has to be
/// stepped to exhaustion instead of run as a single statement, which
/// reclaims one page and looks like it worked.
///
/// Best effort: failing to return disk is not a reason to fail a
/// compaction whose data is already committed.
pub(super) fn reclaim_free_pages(conn: &Connection) -> Result<()> {
    let mut stmt = conn.prepare("PRAGMA incremental_vacuum")?;
    let mut rows = stmt.query([])?;
    while rows.next()?.is_some() {}
    Ok(())
}

/// `PRAGMA` statements for the configured durability and memory settings.
///
/// The one place `synchronous`, `cache_size` and `mmap_size` are set, so
/// every connection this store opens is configured the same way and the
/// values stay reachable through [`Storage`] instead of fixed at compile
/// time. Emitted before the schema so the connection is already configured
/// while the tables are created.
pub(super) fn pragmas(cfg: &Storage) -> String {
    let mut s = format!(
        "PRAGMA synchronous={};\n",
        cfg.sqlite_synchronous.as_pragma()
    );
    if let Some(n) = cfg.sqlite_cache_size {
        s.push_str(&format!("PRAGMA cache_size={n};\n"));
    }
    if let Some(n) = cfg.sqlite_mmap_size {
        s.push_str(&format!("PRAGMA mmap_size={n};\n"));
    }
    s
}

/// A database path with one of SQLite's sidecar suffixes appended.
pub(super) fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

/// The day a file name belongs to, or `None` for a name that is not a day
/// file.
///
/// The inverse of [`Store::day_path`], and the one rule for recognising
/// one. `create_day_file` writes its staging file under a name this
/// refuses at both ends, so a half-built day file is never listed as one,
/// and that guarantee holds only because this is the one place the check
/// is made.
pub(super) fn day_stamp_of(name: &str) -> Option<u32> {
    name.strip_prefix("logs-")?
        .strip_suffix(".db")?
        .parse()
        .ok()
}

/// A SQLite database on disk is three files, and every place that moves,
/// deletes or measures one has to mean all three.
///
/// Named once because the cost of missing a suffix is silent in both
/// directions: [`Store::day_bytes`] would under-report a day file and let
/// `retention.max_disk_bytes` overshoot, and a delete that missed one would
/// strand exactly the bytes that limit exists to reclaim.
pub(super) const DB_SIDECARS: [&str; 3] = ["", "-wal", "-shm"];

/// Remove a database and its write-ahead log sidecars, ignoring any that are
/// not there.
pub(super) fn remove_db_files(path: &Path) -> Result<()> {
    for p in DB_SIDECARS.map(|s| with_suffix(path, s)) {
        match std::fs::remove_file(&p) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("removing {}", p.display())),
        }
    }
    Ok(())
}

/// Applies [`DAY_SCHEMA`] to a new file and closes it with everything the
/// schema wrote inside the file itself.
///
/// The sidecars are named after the staging path, so anything the
/// write-ahead log still held would stay behind under that name once the
/// file is linked to its real one. A truncating checkpoint folds the log
/// back into the file, and closing the last connection removes both
/// sidecars; the check afterwards exists because publishing half a schema
/// is the one failure this approach exists to prevent.
///
/// The only checkpoint this module performs: it runs before the file has
/// its real name, and no block exists yet. Blocks go into the day file's
/// own write-ahead log afterwards, and nothing folds those in, which is
/// what keeps a killed agent's events recoverable from the sidecar.
fn build_day_file(path: &Path, pragmas: &str) -> Result<()> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
    )
    .with_context(|| format!("creating {}", path.display()))?;
    conn.execute_batch(pragmas)?;
    conn.execute_batch(DAY_SCHEMA)?;
    conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
    conn.close().map_err(|(_, e)| e)?;

    let wal = with_suffix(path, "-wal");
    let unwritten = std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0);
    if unwritten > 0 {
        anyhow::bail!(
            "{} still holds {unwritten} byte(s) after a truncating checkpoint, so the day \
             file this builds would be missing part of its schema",
            wal.display()
        );
    }
    Ok(())
}

/// Give the finished file its real name, without replacing one already there.
///
/// `rename` would overwrite a day file another writer had created in the
/// meantime, and every block in it. `hard_link` refuses instead, and refusing
/// is right: the file already there is the one blocks have been written to,
/// while this one is empty.
fn link_into_place(staging: &Path, path: &Path) -> Result<()> {
    match std::fs::hard_link(staging, path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => {
            Err(e).with_context(|| format!("naming {} as {}", staging.display(), path.display()))
        }
    }
}

impl Store {
    /// The read-write connection to one day file, opening and caching it.
    ///
    /// Exactly one is held open at a time: the writer works on today's file and
    /// compaction may briefly borrow an older one, and neither wants a file
    /// descriptor per day retained for the process's life.
    pub(super) fn day_conn_for_stamp(&mut self, stamp: u32) -> Result<&Connection> {
        let needs_open = !matches!(&self.day, Some((d, _)) if *d == stamp);
        if needs_open {
            let path = self.day_path(stamp);
            if !path.exists() {
                self.create_day_file(stamp)?;
            }
            // No `CREATE`: create_day_file is the only thing allowed to
            // bring a day file into existence; this refuses instead of
            // quietly making an empty one.
            let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_WRITE)
                .with_context(|| format!("opening {}", path.display()))?;
            conn.execute_batch(&pragmas(&self.cfg))?;
            // A file written before a table existed still needs it. Every
            // statement is `IF NOT EXISTS`, so on a file this build created
            // there is nothing left to do.
            conn.execute_batch(DAY_SCHEMA)?;
            self.day = Some((stamp, conn));
        }
        self.day
            .as_ref()
            .map(|(_, conn)| conn)
            .context("no day file open")
    }

    /// Builds a day file under a name no reader looks at, then gives it its
    /// real name in one step.
    ///
    /// Applying the schema to `logs-YYYYMMDD.db` in place would leave a
    /// window every reader could fall into: `PRAGMA auto_vacuum` writes
    /// page one, so from that moment until `CREATE TABLE blocks` commits,
    /// the path would hold a valid SQLite database with no tables, and
    /// every reader opens day files read-only and selects from `blocks`.
    ///
    /// Wrapping the schema in a transaction would not close the window,
    /// since `PRAGMA journal_mode=WAL` cannot run inside one.
    fn create_day_file(&self, stamp: u32) -> Result<()> {
        // Nothing that lists day files can mistake this for one: `day_stamp_of`
        // is the single rule they all ask, and it wants `logs-` at the front
        // and `.db` at the end, which this has at neither end.
        let staging = self.dir.join(format!("new-logs-{stamp}.db.tmp"));
        remove_db_files(&staging)?;
        let placed = build_day_file(&staging, &pragmas(&self.cfg))
            .and_then(|()| link_into_place(&staging, &self.day_path(stamp)));
        remove_db_files(&staging)?;
        placed
    }

    /// Day-file stamps present in the data directory, oldest first.
    pub fn day_stamps(&self) -> Result<Vec<u32>> {
        let mut out = Vec::new();
        for e in std::fs::read_dir(&self.dir)
            .with_context(|| format!("listing {}", self.dir.display()))?
        {
            if let Some(stamp) = day_stamp_of(&e?.file_name().to_string_lossy()) {
                out.push(stamp);
            }
        }
        out.sort_unstable();
        Ok(out)
    }

    /// Where a day file lives, whether or not it is there.
    pub(super) fn day_path(&self, stamp: u32) -> PathBuf {
        self.dir.join(format!("logs-{stamp}.db"))
    }

    /// A day file opened read-only with no pragmas, for a caller that wants
    /// one number out of an index, not a scan.
    ///
    /// See [`Store::rollup_folded_every_block`]: the pragmas
    /// [`Store::open_day_readonly`] applies are for the query path, and paying
    /// them once per day file to read one integer would make a
    /// counter-answered query slower than the counters.
    pub(super) fn open_day_bare(&self, stamp: u32) -> Result<Connection> {
        let path = self.day_path(stamp);
        Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("opening {} read-only", path.display()))
    }

    /// A day file opened read-only, for a query that cannot disturb the
    /// writer's connection or create a file that does not exist.
    pub(super) fn open_day_readonly(&self, stamp: u32) -> Result<Connection> {
        let path = self.day_path(stamp);
        let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("opening {} read-only", path.display()))?;
        // A read-only connection has its own cache and its own mmap window, so
        // the query path only benefits from those settings if they are applied
        // here too.
        conn.execute_batch(&pragmas(&self.cfg))?;
        Ok(conn)
    }

    /// Bytes in the data directory, including `meta.db`.
    pub fn dir_bytes(&self) -> Result<u64> {
        let mut n = 0u64;
        for e in std::fs::read_dir(&self.dir)? {
            if let Ok(md) = e?.metadata() {
                if md.is_file() {
                    n += md.len();
                }
            }
        }
        Ok(n)
    }

    pub(super) fn day_bytes(&self, stamp: u32) -> u64 {
        let path = self.day_path(stamp);
        DB_SIDECARS
            .iter()
            .filter_map(|sfx| std::fs::metadata(with_suffix(&path, sfx)).ok())
            .map(|m| m.len())
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::*;
    use logpress_config::Storage;
    use logpress_util::time::day_stamp;

    /// Open a day file the way every reader does: read-only, then select from
    /// `blocks`.
    fn read_blocks(dir: &std::path::Path, stamp: u32) -> std::result::Result<i64, String> {
        let path = dir.join(format!("logs-{stamp}.db"));
        let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|e| e.to_string())?;
        conn.query_row("SELECT count(*) FROM blocks", [], |r| r.get::<_, i64>(0))
            .map_err(|e| e.to_string())
    }

    /// The concurrency test below catches this window as it happens; this
    /// pins the same property without a race, by making the schema
    /// impossible to apply at the real path. A directory where SQLite wants
    /// its `-shm` file is a fault it cannot work around, so creation fails
    /// either way, but what differs is what it leaves behind.
    #[test]
    fn a_day_file_that_exists_has_its_tables() {
        const STAMP: u32 = 20_200_101;
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        std::fs::create_dir(d.path().join(format!("logs-{STAMP}.db-shm"))).unwrap();

        let err = st.day_conn_for_stamp(STAMP).unwrap_err();
        assert!(
            !d.path().join(format!("logs-{STAMP}.db")).exists()
                || read_blocks(d.path(), STAMP).is_ok(),
            "creating the day file failed with {err:#}, and left one a reader cannot use: {:?}",
            read_blocks(d.path(), STAMP)
        );
    }

    /// Eight readers hammering the exact file the writer is creating, over and
    /// over, must never be told a table is missing.
    #[test]
    fn concurrent_readers_never_find_a_day_file_without_its_tables() {
        use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
        use std::sync::Arc;

        const FIRST: u32 = 20_200_101;
        const DAYS: u32 = 200;
        const READERS: usize = 8;

        let d = tempfile::tempdir().unwrap();
        let dir = d.path().to_path_buf();
        let target = Arc::new(AtomicU32::new(FIRST));
        let done = Arc::new(AtomicBool::new(false));
        let half_built = Arc::new(AtomicUsize::new(0));

        let readers: Vec<_> = (0..READERS)
            .map(|_| {
                let (dir, target, done, half_built) = (
                    dir.clone(),
                    target.clone(),
                    done.clone(),
                    half_built.clone(),
                );
                std::thread::spawn(move || {
                    while !done.load(Ordering::Relaxed) {
                        let stamp = target.load(Ordering::Relaxed);
                        if let Err(e) = read_blocks(&dir, stamp) {
                            if e.contains("no such table") {
                                half_built.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                })
            })
            .collect();

        let mut st = Store::open_with(&dir, &Storage::default()).unwrap();
        for stamp in FIRST..FIRST + DAYS {
            target.store(stamp, Ordering::Relaxed);
            st.day_conn_for_stamp(stamp).unwrap();
        }
        done.store(true, Ordering::Relaxed);
        for r in readers {
            r.join().unwrap();
        }

        assert_eq!(
            half_built.load(Ordering::Relaxed),
            0,
            "a reader was told a table was missing while a day file was being created"
        );
    }

    #[test]
    fn day_stamps_are_utc_calendar_dates() {
        // 2023-11-14T22:13:20Z
        assert_eq!(day_stamp(1_700_000_000_000_000_000), 20_231_114);
        // epoch
        assert_eq!(day_stamp(0), 19_700_101);
        // leap day
        assert_eq!(day_stamp(1_709_164_800_000_000_000), 20_240_229);
    }

    #[test]
    fn blocks_land_in_per_day_files() {
        use logpress_codec::block::{BlockBuilder, BlockConfig, ZDicts};
        use logpress_codec::drain::Miner;
        use logpress_codec::event::{Body, Event};
        use logpress_codec::keys::KeyDict;

        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open_with(dir.path(), &Storage::default()).unwrap();
        let mut miner = Miner::default();
        let mut keys = KeyDict::new();
        let dicts = ZDicts::default();
        let global = logpress_codec::column::GlobalDict::default();

        // Two events a day apart must produce two files.
        for day in 0..2u64 {
            let mut b = BlockBuilder::new(BlockConfig::default());
            b.intern_resource(b"r", "svc");
            b.intern_scope(b"s");
            let ts = 1_700_000_000_000_000_000 + day * 86_400_000_000_000;
            let ev = Event {
                time_unix_nano: ts,
                observed_time_unix_nano: ts,
                severity_number: 9,
                severity_text: "INFO".into(),
                body: Body::Text("service started on port 8080".into()),
                ..Default::default()
            };
            b.push(&ev, &mut miner, &mut keys).unwrap();
            let sealed = b.seal(&dicts, &global).unwrap();
            store.write_block(&sealed).unwrap();
        }

        let s = store.stats().unwrap();
        assert_eq!(s.day_files, 2, "one file per calendar day");
        assert_eq!(s.blocks, 2);
        assert_eq!(s.events, 2);
        assert!(s.db_bytes > 0);
        assert!(dir.path().join("logs-20231114.db").exists());
        assert!(dir.path().join("logs-20231115.db").exists());
    }

    /// What creating a day file costs, staged versus applied in place.
    ///
    /// In place is four statements, reproduced here exactly, so both sides
    /// are timed by one binary on one machine, and the difference is the
    /// approach, not the build.
    ///
    /// ```text
    /// cargo test --release -p logpress-agent --bin logpress -- --ignored \
    ///     --nocapture what_creating_a_day_file_costs
    /// ```
    #[test]
    #[ignore = "a measurement, not a gate"]
    fn what_creating_a_day_file_costs() {
        const PER_ROUND: u32 = 100;
        const ROUNDS: u32 = 5;

        /// The four statements that create a day file without staging.
        fn in_place(dir: &std::path::Path, stamp: u32, cfg: &Storage) {
            let path = dir.join(format!("logs-{stamp}.db"));
            let conn = Connection::open_with_flags(
                &path,
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
            )
            .unwrap();
            conn.execute_batch(&pragmas(cfg)).unwrap();
            conn.execute_batch(DAY_SCHEMA).unwrap();
        }

        let cfg = Storage::default();
        let mut in_place_us: Vec<f64> = Vec::new();
        let mut staged_us: Vec<f64> = Vec::new();
        let mut stamp = 10_000_000u32;
        for _ in 0..ROUNDS {
            let d = tempfile::tempdir().unwrap();
            let mut st = Store::open_with(d.path(), &cfg).unwrap();

            let t0 = std::time::Instant::now();
            for _ in 0..PER_ROUND {
                in_place(d.path(), stamp, &cfg);
                stamp += 1;
            }
            in_place_us.push(t0.elapsed().as_secs_f64() * 1e6 / PER_ROUND as f64);

            let t1 = std::time::Instant::now();
            for _ in 0..PER_ROUND {
                st.day_conn_for_stamp(stamp).unwrap();
                stamp += 1;
            }
            staged_us.push(t1.elapsed().as_secs_f64() * 1e6 / PER_ROUND as f64);
        }
        in_place_us.sort_by(f64::total_cmp);
        staged_us.sort_by(f64::total_cmp);

        println!(
            "DAY_FILE_CREATION {{\"in_place_us\":{{\"best\":{:.0},\"worst\":{:.0}}},\
             \"staged_us\":{{\"best\":{:.0},\"worst\":{:.0}}},\
             \"creations_per_round\":{PER_ROUND},\"rounds\":{ROUNDS}}}",
            in_place_us[0],
            in_place_us[in_place_us.len() - 1],
            staged_us[0],
            staged_us[staged_us.len() - 1],
        );
    }
}
