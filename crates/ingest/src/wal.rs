//! Write-ahead log.
//!
//! Blocks buffer `storage.block_events` events before they seal, so without a
//! WAL a crash would lose everything since the last seal. Batches are appended
//! here first and the client is only ACKed once `fsync` has returned, which is
//! what makes the at-least-once claim real rather than aspirational.
//!
//! The log is truncated whenever a block is sealed and stored, so it stays
//! roughly one block's worth of bytes instead of growing without bound.

use anyhow::{Context, Result};
use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;

const MAGIC: [u8; 4] = *b"LPW1";

/// One replayed frame: what it was, which connection sent it, and its payload.
#[derive(Debug, Clone, PartialEq)]
pub struct WalRecord {
    pub kind: u8,
    pub conn_id: u64,
    pub payload: Vec<u8>,
}

#[derive(Debug)]
pub struct Wal {
    file: File,
    pending_bytes: u64,
    dirty: bool,
}

impl Wal {
    pub fn open(dir: impl AsRef<Path>) -> Result<Self> {
        let path = dir.as_ref().join("wal.log");
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("opening {}", path.display()))?;
        if file.metadata()?.len() == 0 {
            file.write_all(&MAGIC)?;
            file.sync_all()?;
        }
        Ok(Wal {
            file,
            pending_bytes: 0,
            dirty: false,
        })
    }

    /// Append one frame. Not durable until [`Wal::sync`].
    ///
    /// Registrations are logged as well as batches: a replayed batch references
    /// site ids that only mean something alongside the TEMPLATE_REG that
    /// declared them, so logging batches alone would replay into nothing.
    pub fn append(&mut self, kind: u8, conn_id: u64, payload: &[u8]) -> Result<()> {
        let len = (payload.len() + 9) as u32;
        self.file.write_all(&len.to_le_bytes())?;
        self.file.write_all(&[kind])?;
        self.file.write_all(&conn_id.to_le_bytes())?;
        self.file.write_all(payload)?;
        self.pending_bytes += 4 + len as u64;
        self.dirty = true;
        Ok(())
    }

    /// fsync. Returns true if anything was actually flushed, so the caller can
    /// skip sending ACKs on an idle tick.
    pub fn sync(&mut self) -> Result<bool> {
        if !self.dirty {
            return Ok(false);
        }
        self.file.flush()?;
        self.file.sync_data()?;
        self.dirty = false;
        Ok(true)
    }

    /// Discard the log; everything in it is now in a sealed block.
    pub fn reset(&mut self) -> Result<()> {
        self.file.set_len(0)?;
        self.file.seek(SeekFrom::Start(0))?;
        self.file.write_all(&MAGIC)?;
        self.file.sync_data()?;
        self.pending_bytes = 0;
        self.dirty = false;
        Ok(())
    }

    /// Bytes appended since the last [`Wal::reset`]. Only the tests read this:
    /// it is how `reset_discards` checks that reset clears the in-memory
    /// counter as well as the file.
    #[cfg(test)]
    pub fn pending_bytes(&self) -> u64 {
        self.pending_bytes
    }

    /// Read back everything a previous process appended.
    ///
    /// A torn tail is expected after a crash, so a short or truncated record
    /// ends replay quietly instead of failing: the records before it are still
    /// good, and refusing to start because the last write was interrupted would
    /// be the wrong trade.
    pub fn replay(dir: impl AsRef<Path>) -> Result<Vec<WalRecord>> {
        let path = dir.as_ref().join("wal.log");
        if !path.exists() {
            return Ok(Vec::new());
        }
        let mut r = BufReader::new(File::open(&path)?);
        let mut magic = [0u8; 4];
        if r.read_exact(&mut magic).is_err() || magic != MAGIC {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        loop {
            let mut lenb = [0u8; 4];
            if r.read_exact(&mut lenb).is_err() {
                break;
            }
            let len = u32::from_le_bytes(lenb) as usize;
            if len > logpress_wire::proto::MAX_FRAME_LEN {
                break;
            }
            if len < 9 {
                break;
            }
            let mut buf = vec![0u8; len];
            if r.read_exact(&mut buf).is_err() {
                break;
            }
            let Some(conn_id) = buf[1..].first_chunk::<8>() else {
                break;
            };
            let conn_id = u64::from_le_bytes(*conn_id);
            out.push(WalRecord {
                kind: buf[0],
                conn_id,
                payload: buf[9..].to_vec(),
            });
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_sync_replay() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut w = Wal::open(dir.path()).unwrap();
            w.append(4, 1, b"one").unwrap();
            w.append(2, 7, b"two").unwrap();
            assert!(w.sync().unwrap());
            assert!(!w.sync().unwrap(), "second sync with no writes is a no-op");
        }
        let back = Wal::replay(dir.path()).unwrap();
        assert_eq!(back.len(), 2);
        assert_eq!(
            back[0],
            WalRecord {
                kind: 4,
                conn_id: 1,
                payload: b"one".to_vec()
            }
        );
        assert_eq!(
            back[1],
            WalRecord {
                kind: 2,
                conn_id: 7,
                payload: b"two".to_vec()
            }
        );
    }

    #[test]
    fn reset_discards() {
        let dir = tempfile::tempdir().unwrap();
        let mut w = Wal::open(dir.path()).unwrap();
        w.append(4, 1, b"gone").unwrap();
        w.sync().unwrap();
        w.reset().unwrap();
        assert_eq!(w.pending_bytes(), 0);
        assert!(Wal::replay(dir.path()).unwrap().is_empty());
    }

    #[test]
    fn torn_tail_keeps_earlier_records() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut w = Wal::open(dir.path()).unwrap();
            w.append(4, 1, b"good").unwrap();
            w.sync().unwrap();
        }
        // Simulate a crash mid-write: a length header with no body behind it.
        let mut f = OpenOptions::new()
            .append(true)
            .open(dir.path().join("wal.log"))
            .unwrap();
        f.write_all(&999u32.to_le_bytes()).unwrap();
        f.write_all(b"xx").unwrap();
        f.sync_all().unwrap();

        let back = Wal::replay(dir.path()).unwrap();
        assert_eq!(back.len(), 1, "torn tail must not discard good records");
        assert_eq!(back[0].payload, b"good".to_vec());
    }

    #[test]
    fn missing_wal_replays_empty() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Wal::replay(dir.path()).unwrap().is_empty());
    }
}
