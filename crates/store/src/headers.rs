//! Reading a block's header without reading the block.
//!
//! A header is a prefix of a payload, so answering "what does this block's
//! column directory say" needs the first few tens of kilobytes and nothing
//! else, and neither `SELECT payload` nor `SELECT substr(payload, 1, n)`
//! will do it; see [`Store::column_report`] for why. Getting the prefix
//! means going below the SQL layer, which is why this sits next to
//! [`super::blob`], not inside the scan path.

use super::blob::Blob;
use super::Store;
use anyhow::{Context, Result};
use logpress_codec::block::{decode_header, BlockHeader};
use rusqlite::{params, Connection};

/// One block's column directory, as [`Store::column_report`] reads it.
#[derive(Debug, Clone)]
pub struct BlockColumns {
    pub day: u32,
    pub id: i64,
    pub n_events: u64,
    /// The directory itself. `header_bytes` plus every `stored_len` is
    /// exactly `payload_bytes`, which `roundtrip.rs` pins, so an attribution
    /// built from this accounts for the whole block, not most of it.
    pub header_bytes: usize,
    pub payload_bytes: usize,
    pub columns: Vec<logpress_codec::block::ColumnStat>,
}

/// A store's block headers, read a prefix at a time.
///
/// A block's header is a *prefix* of its payload: magic, group
/// descriptors, then the column directory, and the compressed columns
/// after that, so reading it needs the first few tens of kilobytes and
/// nothing else. `SELECT payload` reads all of it, and
/// `SELECT substr(payload, 1, n)` does too; see [`Store::column_report`]
/// for why. SQLite's incremental blob I/O is the interface that does not,
/// and it needs no schema change to use.
///
/// The header's length is not stated anywhere ahead of the parse, so the
/// size of the first read is a guess. The guess is carried from block to
/// block: blocks in one store are configured alike and their directories
/// come out within a few percent of each other, so after the first block
/// every read is one round trip. A guess that falls short costs only the
/// bytes it missed, since a retry reads the *tail* it does not already
/// hold.
struct BlockHeaders {
    /// How much of the next block to read before trying to parse it: what the
    /// last header actually cost, plus slack, or [`BlockHeaders::FIRST_READ`]
    /// before any block has been read.
    hint: usize,
    /// Reused across blocks for its capacity; never for its contents, which
    /// are dropped at the top of every [`BlockHeaders::read`].
    buf: Vec<u8>,
}

impl Default for BlockHeaders {
    fn default() -> Self {
        BlockHeaders {
            hint: Self::FIRST_READ,
            buf: Vec::new(),
        }
    }
}

impl BlockHeaders {
    /// Where the first guess starts, before any block has said what a header
    /// costs here. Comfortably above a small store's directory, and cheap
    /// enough that overshooting it on a tiny block does not matter.
    const FIRST_READ: usize = 16 << 10;

    /// One block's header, and the full length of the payload it came from.
    fn read(&mut self, conn: &Connection, id: i64) -> Result<(BlockHeader, usize)> {
        match Blob::open(conn, id) {
            Some(blob) => self.parse_prefix(&blob),
            // `sqlite3_blob_open` refuses a row whose payload is not stored as
            // a BLOB. Nothing writes one, but a store is a file on someone's
            // disk: this fallback reads the whole payload instead of a
            // prefix, so it is slower than the common path but correct for
            // any row shape.
            None => Self::parse_whole(conn, id),
        }
    }

    fn parse_prefix(&mut self, blob: &Blob<'_>) -> Result<(BlockHeader, usize)> {
        let total = blob.len();
        self.buf.clear();
        let mut want = self.hint.max(1).min(total);
        loop {
            if self.buf.len() < want {
                let from = self.buf.len();
                self.buf.resize(want, 0);
                blob.read_at(&mut self.buf[from..], from)?;
            }
            match decode_header(&self.buf) {
                Ok(h) => {
                    // Slack, so a directory that grows a little between blocks
                    // does not cost a second round trip every time.
                    self.hint = h.header_bytes + h.header_bytes / 8 + 1024;
                    return Ok((h, total));
                }
                // Grown on *any* error, not just end-of-input, so that whatever
                // this returns is exactly what decoding the whole payload would
                // have returned. A block that is genuinely corrupt therefore
                // costs a full read and reports the same failure a full read
                // reports.
                Err(_) if want < total => want = want.saturating_mul(2).min(total),
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn parse_whole(conn: &Connection, id: i64) -> Result<(BlockHeader, usize)> {
        let payload: Vec<u8> = conn.query_row(
            "SELECT payload FROM blocks WHERE id = ?1",
            params![id],
            |r| r.get(0),
        )?;
        Ok((decode_header(&payload)?, payload.len()))
    }
}

impl Store {
    /// Every block's column directory, in day then id order.
    ///
    /// Reads each block's header and nothing else: the directory records what
    /// encoding each column chose, and `ColumnStat` attributes bytes to a
    /// representation.
    ///
    /// Also doubles as a diff tool: two stores built from the same input
    /// should have identical directories, and where they do not, this says
    /// which column moved.
    ///
    /// # Why this does not `SELECT payload`
    ///
    /// `SELECT payload` is `O(total stored bytes)` for an answer that is
    /// `O(directory bytes)`: the directory is a small fraction of the
    /// payload, so this reads far less than the whole block. Warm, that
    /// difference is a memcpy and invisible; cold, it is a disk read
    /// per block instead of none.
    ///
    /// `SELECT substr(payload, 1, n)` reads the whole blob too. SQLite
    /// special-cases `length()` and `typeof()` so they read the record
    /// header alone, but `substr()` is an ordinary function: it receives the
    /// value, so `OP_Column` materialises the whole blob, overflow chain and
    /// all, and only then throws away all but the prefix.
    ///
    /// So the prefix has to come from below the SQL layer, which is what
    /// `BlockHeaders` does with incremental blob I/O. That needs no new
    /// column and therefore no migration: see `DAY_SCHEMA`, where
    /// `CREATE TABLE IF NOT EXISTS` is a no-op against a day file that already
    /// has a `blocks` table, so a column added there would exist only in day
    /// files created afterwards.
    pub fn column_report(&self) -> Result<Vec<BlockColumns>> {
        let mut out = Vec::new();
        // Outside the day loop, so the read-size guess is made once for the
        // whole command, not once per file: every day file in a store was
        // written by the same configuration, so the second day already
        // knows what the first one's directories cost.
        let mut headers = BlockHeaders::default();
        for day in self.day_stamps()? {
            let conn = self.open_day_readonly(day)?;
            // Drained before any blob is opened: the ids are two integers each
            // and a day file holds few blocks, so this costs nothing and keeps
            // the statement's cursor and the blob handles from overlapping.
            let ids: Vec<(i64, u64)> = conn
                .prepare("SELECT id, n_events FROM blocks ORDER BY id")?
                .query_map([], |r| Ok((r.get(0)?, r.get::<_, i64>(1)? as u64)))?
                .collect::<rusqlite::Result<_>>()?;
            for (id, n_events) in ids {
                let (h, payload_bytes) = headers.read(&conn, id).with_context(|| {
                    format!("reading the column directory of logs-{day}.db block {id}")
                })?;
                out.push(BlockColumns {
                    day,
                    id,
                    n_events,
                    header_bytes: h.header_bytes,
                    payload_bytes,
                    columns: h.columns,
                });
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::*;
    use crate::*;
    use logpress_codec::block::{BlockBuilder, BlockConfig};
    use logpress_codec::event::{Body, Event};
    use logpress_config::Storage;

    /// The column attribution accounts for every stored byte, not most of them.
    ///
    /// `logpress stats --columns` exists to say where a store's bytes went, and
    /// a breakdown that quietly loses some of them would be worse than none:
    /// it would look authoritative and be wrong by an unknown amount. The
    /// directory plus every column's `stored_len` must equal the payload, less
    /// only the fixed-size integrity trailer each block carries.
    #[test]
    fn the_column_report_accounts_for_every_stored_byte() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let mut fx = Fixture::new();
        rollup_corpus(&mut st, &mut fx, 2, 300);

        let report = st.column_report().expect("column report");
        assert!(
            !report.is_empty(),
            "the fixture sealed no block to report on"
        );
        let mut trailer = None;
        for b in &report {
            assert!(!b.columns.is_empty(), "block {} reported no columns", b.id);
            let accounted: usize =
                b.header_bytes + b.columns.iter().map(|c| c.stored_len).sum::<usize>();
            let residual = b.payload_bytes as i64 - accounted as i64;
            assert!(
                residual >= 0,
                "block {} attributes {accounted} bytes of a {} byte payload",
                b.id,
                b.payload_bytes
            );
            // Whatever the residual is it must be the same on every block: a
            // fixed trailer is a fixed trailer, and one that varied would mean
            // this is losing bytes somewhere, not skipping a known constant.
            match trailer {
                None => trailer = Some(residual),
                Some(t) => assert_eq!(
                    residual, t,
                    "block {} leaves {residual} bytes unattributed, another leaves {t}",
                    b.id
                ),
            }
        }
        assert!(
            trailer.unwrap() < 64,
            "an unattributed {} bytes a block is too much to be a trailer",
            trailer.unwrap()
        );
    }

    /// A header read as a prefix is the header read whole.
    ///
    /// `column_report` reads the first few tens of kilobytes of `payload`
    /// and parses the directory out of that, instead of the full payload.
    /// The thing worth pinning is that it is the *same answer*, so this
    /// compares it against parsing the directory out of the full payload,
    /// block by block and column by column.
    ///
    /// And then again from every starting guess from one byte upwards. The
    /// first read is a guess and a guess that falls short is repaired by
    /// reading the tail, which is the part that can get an offset wrong: at a
    /// hint of one byte the loop grows fifteen times before a header fits, and
    /// every one of those growths has to land on the same directory.
    #[test]
    fn a_header_read_as_a_prefix_is_the_header_read_whole() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let mut fx = Fixture::new();
        rollup_corpus(&mut st, &mut fx, 3, 300);

        let report = st.column_report().expect("column report");
        assert!(
            !report.is_empty(),
            "the fixture sealed no block to report on"
        );
        let mut checked = 0;
        for day in st.day_stamps().unwrap() {
            let conn = st.open_day_readonly(day).unwrap();
            let ids: Vec<i64> = conn
                .prepare("SELECT id FROM blocks ORDER BY id")
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            for id in ids {
                let (whole, payload_bytes) = BlockHeaders::parse_whole(&conn, id).unwrap();
                let reported = report
                    .iter()
                    .find(|b| b.day == day && b.id == id)
                    .expect("a stored block is missing from the report");
                assert_eq!(reported.payload_bytes, payload_bytes);
                assert_eq!(reported.header_bytes, whole.header_bytes);
                assert_eq!(reported.columns, whole.columns);
                assert!(
                    whole.header_bytes < payload_bytes,
                    "a header that is the whole payload would make this test vacuous"
                );

                for hint in [0usize, 1, 2, 7, 63, 4096, BlockHeaders::FIRST_READ, 1 << 20] {
                    let mut reader = BlockHeaders {
                        hint,
                        buf: Vec::new(),
                    };
                    let (h, total) = reader.read(&conn, id).unwrap();
                    assert_eq!(total, payload_bytes, "hint {hint}");
                    assert_eq!(h.header_bytes, whole.header_bytes, "hint {hint}");
                    assert_eq!(h.columns, whole.columns, "hint {hint}");
                    assert_eq!(h.template_counts, whole.template_counts, "hint {hint}");
                    assert_eq!(h.n_events, whole.n_events, "hint {hint}");
                    assert_eq!(h.ts_min, whole.ts_min, "hint {hint}");
                    assert_eq!(h.ts_max, whole.ts_max, "hint {hint}");
                }
                checked += 1;
            }
        }
        assert_eq!(checked, report.len(), "not every block was compared");
    }

    /// The read is bounded by the directory, not by the store.
    ///
    /// Every read stops within a small multiple of the header it was after,
    /// however large the payload behind it is.
    #[test]
    fn the_header_read_is_bounded_by_the_directory() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let mut fx = Fixture::new();
        // Not `rollup_corpus`: one sentence repeated four thousand times
        // compresses to a payload smaller than its own directory, which is
        // the one shape where reading the whole thing costs nothing. A real
        // store has payloads that dwarf their directories, so this gives
        // every row an identifier no compressor can do anything with.
        let mut seed = 0x5eed_1234_u64;
        for blk in 0..3u64 {
            let mut b = BlockBuilder::new(BlockConfig::default());
            b.intern_resource(b"service.name=noise\x01host.name=node-1", "noise");
            b.intern_scope(b"scope");
            for i in 0..8_000u64 {
                let ts = ROLLUP_BASE + (blk * 8_000 + i) * 20_000_000;
                b.push(
                    &Event {
                        time_unix_nano: ts,
                        observed_time_unix_nano: ts,
                        severity_number: 9,
                        body: Body::Text(format!(
                            "request {:016x} finished in {} ms",
                            lcg(&mut seed),
                            lcg(&mut seed) % 1000
                        )),
                        ..Default::default()
                    },
                    &mut fx.miner,
                    &mut fx.keys,
                )
                .unwrap();
            }
            let templates = fx.miner.templates().to_vec();
            st.save_templates(&templates, 0).unwrap();
            let sealed = b.seal(&fx.dicts, &fx.global).unwrap();
            st.write_block(&sealed).unwrap();
        }

        let mut reader = BlockHeaders::default();
        let (mut read, mut payload) = (0usize, 0usize);
        for day in st.day_stamps().unwrap() {
            let conn = st.open_day_readonly(day).unwrap();
            let ids: Vec<i64> = conn
                .prepare("SELECT id FROM blocks ORDER BY id")
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            for id in ids {
                let (h, total) = reader.read(&conn, id).unwrap();
                // The buffer holds exactly what was read for this block: it is
                // emptied per block and resized to each attempt.
                assert!(
                    reader.buf.len() >= h.header_bytes && reader.buf.len() <= total,
                    "block {id} read {} bytes for a {} byte header out of {total}",
                    reader.buf.len(),
                    h.header_bytes
                );
                assert!(
                    reader.buf.len() <= BlockHeaders::FIRST_READ.max(2 * h.header_bytes),
                    "block {id} read {} bytes for a {} byte header",
                    reader.buf.len(),
                    h.header_bytes
                );
                read += reader.buf.len();
                payload += total;
            }
        }
        // The fixture's blocks are far bigger than their directories, so a read
        // that came anywhere near the payload would mean the prefix is not
        // being used at all.
        assert!(
            read * 4 < payload,
            "read {read} bytes of {payload} bytes of payload"
        );
    }
}
