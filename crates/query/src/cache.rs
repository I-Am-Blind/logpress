//! Per-block cache of query answers, kept on disk beside the blocks.
//!
//! A sealed block never changes, so the unit cached is one block's
//! contribution to one question, not a whole query's answer. The key is
//! built from the block's own header (see [`key`]), so a moving time window
//! still hits every block it shares with the last ask, and a stored answer
//! holds only the rendered result: no templates or dictionaries need
//! loading to serve a hit.
//!
//! Block ids are `AUTOINCREMENT` and never reused inside a live day file.
//! The one case where they are is a day file unlinked and later rewritten,
//! and [`logpress_store::Store::enforce_retention`] throws the cache away
//! when that happens.
//!
//! Lives at `<data>/query-cache/cache.db`, its own subdirectory so
//! [`logpress_store::Store::stats`] does not count it as stored data.

use anyhow::{Context, Result};
use logpress_codec::hash::fnv1a64;
use logpress_codec::varint::{write_bytes, write_uvarint, Reader};
use rusqlite::{params, Connection};
use std::path::Path;
use std::time::UNIX_EPOCH;

use super::scan::{GroupBy, QueryOpts, RenderedEvent};
use logpress_store::{BlockHead, QUERY_CACHE_DIR};

/// Bumped by hand whenever a stored entry's format changes.
///
/// Independent of the build identity in [`build_tag`]: that separates
/// binaries, this separates a format change from an accidental one.
const FORMAT: u8 = 1;

/// The longest key that will be stored.
///
/// A key carries the query's own filter text, which a caller can send
/// megabytes of. Refusing an oversized one keeps the index a lookup
/// structure, not a copy of the requests.
const MAX_KEY_BYTES: usize = 4096;

/// The largest single stored answer.
///
/// A block's page of a thousand long lines would evict many small, reusable
/// entries to store once. Aggregates for the same query stay small and are
/// always stored.
const MAX_ENTRY_BYTES: usize = 1 << 20;

/// A page longer than this is not cached at any size.
///
/// `--limit 100000` is an export, asked once. It would fill the cache with an
/// entry per block that nothing asks for twice.
const MAX_CACHEABLE_LIMIT: usize = 10_000;

/// How stale an entry's last-used stamp may get before a hit rewrites it.
///
/// LRU needs the stamp to move, but not on every hit; otherwise a query
/// that is entirely hits still opens a write transaction.
const TOUCH_AFTER_SECS: i64 = 60;

/// One row of a cached page, and the type a live scan builds too.
///
/// Owned: a cached row outlives the block it came from, which is dropped on
/// the thread that decoded it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub time_unix_nano: u64,
    pub severity_number: i32,
    pub severity_text: String,
    pub body: String,
    pub trace_id: Option<[u8; 16]>,
    pub span_id: Option<[u8; 8]>,
    pub host: Option<String>,
}

impl Row {
    pub fn rendered(&self) -> RenderedEvent<'_> {
        RenderedEvent {
            time_unix_nano: self.time_unix_nano,
            severity_number: self.severity_number,
            severity_text: &self.severity_text,
            body: std::borrow::Cow::Borrowed(&self.body),
            trace_id: self.trace_id,
            span_id: self.span_id,
            host: self.host.as_deref(),
        }
    }
}

/// What a group counted under, in a form that survives the query that built it.
///
/// Template ids and severity numbers are stored as-is: they mean the same
/// thing in every query. Service and host names are interned per query, so
/// the name is stored instead and interned again by whoever reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupKey {
    Id(u64),
    Name(String),
}

/// One block's whole contribution to one question.
///
/// Every field is either concatenated in block order (the page) or summed
/// (everything else), so a query's result can mix cached blocks with
/// freshly decoded ones.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Answer {
    /// This block's share of the page, at most `limit` rows, in the order the
    /// query asked for.
    pub rows: Vec<Row>,
    /// Counts per bucket, keyed by bucket number on the clock: bucket `k` of
    /// width `bucket_ns` starts at `k * bucket_ns`, whatever the query's
    /// `--since`.
    pub buckets: Vec<(u64, u64)>,
    pub groups: Vec<(GroupKey, u64)>,
    pub matched: u64,
    pub counted_unbuilt: u64,
    pub pruned_resource: u64,
    pub bucketed_by_popcount: u64,
    pub bucketed_by_scan: u64,
}

/// The key one block's answer to one question is stored under.
///
/// `window` is `Some` only for a block the query's range cuts through, so
/// its entry is not served to a query with a different edge. A block the
/// range contains whole gets no window in its key, so two such windows
/// share the entry.
///
/// Returns `None` for a question not worth storing an answer to.
pub fn key(
    opts: &QueryOpts,
    head: &BlockHead,
    window: Option<(u64, u64)>,
    pushdown: bool,
) -> Option<Vec<u8>> {
    if opts.limit > MAX_CACHEABLE_LIMIT {
        return None;
    }
    // A zero width names no grid at all, so there is nothing stable to key on.
    if opts.bucket_ns == Some(0) {
        return None;
    }

    let mut k = Vec::with_capacity(160);
    k.push(FORMAT);
    write_bytes(&mut k, build_tag().as_bytes());
    // The block id, plus enough of its header to notice one that means
    // something else now -- a store edited by hand, or assembled from two
    // others. Ids themselves are never reused inside a live day file.
    write_uvarint(&mut k, u64::from(head.day));
    write_uvarint(&mut k, head.id as u64);
    write_uvarint(&mut k, head.ts_min);
    write_uvarint(&mut k, head.ts_max);
    write_uvarint(&mut k, head.n_events);
    write_uvarint(&mut k, head.stored_bytes);
    // The window, for a block whose answer depends on it and for no other.
    match window {
        Some((since, until)) => {
            k.push(1);
            write_uvarint(&mut k, since);
            write_uvarint(&mut k, until);
        }
        None => k.push(0),
    }
    write_uvarint(&mut k, opts.limit as u64);
    k.push(u8::from(opts.newest_first));
    write_uvarint(&mut k, opts.bucket_ns.unwrap_or(0));
    k.push(match opts.group_by {
        None => 0,
        Some(GroupBy::Template) => 1,
        Some(GroupBy::Service) => 2,
        Some(GroupBy::Host) => 3,
        Some(GroupBy::Severity) => 4,
    });
    write_predicate(&mut k, opts.contains.as_deref());
    write_predicate(&mut k, opts.service.as_deref());
    write_predicate(&mut k, opts.host.as_deref());
    match opts.min_severity {
        Some(n) => {
            k.push(1);
            write_uvarint(&mut k, n as u32 as u64);
        }
        None => k.push(0),
    }
    match &opts.trace_id {
        Some(t) => {
            k.push(1);
            k.extend_from_slice(t);
        }
        None => k.push(0),
    }
    // `LOGPRESS_QUERY_PUSHDOWN=0` compares the two filter paths in one
    // binary; sharing entries between them would hide any disagreement.
    k.push(u8::from(pushdown));
    // `QueryOpts::skip_corrupt` is not in the key: a block that decodes gives
    // the same rows either way, and a block that does not decode writes no
    // entry at all (see the `Take` walk in `scan::run`).

    (k.len() <= MAX_KEY_BYTES).then_some(k)
}

/// One optional predicate string.
///
/// The presence byte is not redundant with the length: `--service ""` is a
/// filter that matches nothing, and no filter at all matches everything.
fn write_predicate(k: &mut Vec<u8>, v: Option<&str>) {
    match v {
        Some(s) => {
            k.push(1);
            write_bytes(k, s.as_bytes());
        }
        None => k.push(0),
    }
}

/// What identifies the build that computed an answer.
///
/// A cached answer is only valid for the code that produced it. The version
/// string carries the commit and whether the tree was dirty; the
/// executable's size and modification time tell apart two builds of the
/// same dirty tree, which is every build during development.
///
/// An executable that cannot be read yields a tag nothing else matches, so
/// the query misses the cache instead of getting a wrong answer.
fn build_tag() -> &'static str {
    use std::sync::OnceLock;
    static TAG: OnceLock<String> = OnceLock::new();
    TAG.get_or_init(|| {
        let exe = std::env::current_exe()
            .and_then(|p| std::fs::metadata(&p))
            .map(|m| {
                let t = m
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_nanos());
                format!("{}:{t}", m.len())
            })
            .unwrap_or_else(|_| format!("unreadable:{}", std::process::id()));
        format!("{} {exe}", logpress_version::VERSION)
    })
}

/// Serialise one block's answer.
///
/// Varints and length-prefixed bytes, like the block format; zstd on top
/// when that is smaller. A hash of the plain bytes rides in front, since
/// SQLite does not checksum its pages and a silently flipped bit must not
/// be served.
pub fn encode(a: &Answer) -> Vec<u8> {
    let mut p = Vec::with_capacity(1024);
    write_uvarint(&mut p, a.rows.len() as u64);
    for r in &a.rows {
        write_uvarint(&mut p, r.time_unix_nano);
        write_uvarint(&mut p, r.severity_number as u32 as u64);
        write_bytes(&mut p, r.severity_text.as_bytes());
        write_bytes(&mut p, r.body.as_bytes());
        let flags = u8::from(r.trace_id.is_some())
            | (u8::from(r.span_id.is_some()) << 1)
            | (u8::from(r.host.is_some()) << 2);
        p.push(flags);
        if let Some(t) = &r.trace_id {
            p.extend_from_slice(t);
        }
        if let Some(s) = &r.span_id {
            p.extend_from_slice(s);
        }
        if let Some(h) = &r.host {
            write_bytes(&mut p, h.as_bytes());
        }
    }
    write_uvarint(&mut p, a.buckets.len() as u64);
    for (idx, n) in &a.buckets {
        write_uvarint(&mut p, *idx);
        write_uvarint(&mut p, *n);
    }
    write_uvarint(&mut p, a.groups.len() as u64);
    for (k, n) in &a.groups {
        match k {
            GroupKey::Id(id) => {
                p.push(0);
                write_uvarint(&mut p, *id);
            }
            GroupKey::Name(name) => {
                p.push(1);
                write_bytes(&mut p, name.as_bytes());
            }
        }
        write_uvarint(&mut p, *n);
    }
    write_uvarint(&mut p, a.matched);
    write_uvarint(&mut p, a.counted_unbuilt);
    write_uvarint(&mut p, a.pruned_resource);
    write_uvarint(&mut p, a.bucketed_by_popcount);
    write_uvarint(&mut p, a.bucketed_by_scan);

    let mut out = Vec::with_capacity(p.len() / 2 + 16);
    out.extend_from_slice(&fnv1a64(&p).to_le_bytes());
    match zstd::bulk::compress(&p, 1) {
        Ok(z) if z.len() < p.len() => {
            out.push(1);
            out.extend_from_slice(&z);
        }
        _ => {
            out.push(0);
            out.extend_from_slice(&p);
        }
    }
    out
}

/// Read back what [`encode`] wrote, or fail.
///
/// Every failure here counts as a miss; the query still has a scan to fall
/// back on.
pub fn decode(raw: &[u8]) -> Result<Answer> {
    let Some((want, (&encoding, body))) = raw
        .split_first_chunk::<8>()
        .and_then(|(want, rest)| Some((want, rest.split_first()?)))
    else {
        anyhow::bail!("cache entry is {} bytes, too short to hold one", raw.len());
    };
    let want = u64::from_le_bytes(*want);
    let plain = match encoding {
        0 => body.to_vec(),
        1 => zstd::bulk::decompress(body, MAX_ENTRY_BYTES * 8)
            .context("decompressing a cache entry")?,
        other => anyhow::bail!("cache entry has encoding {other}, which this build cannot read"),
    };
    if fnv1a64(&plain) != want {
        anyhow::bail!("cache entry does not match its own hash");
    }

    let mut r = Reader::new(&plain);
    let mut a = Answer::default();
    let n = r.usize_varint()?;
    a.rows.reserve(n.min(MAX_CACHEABLE_LIMIT));
    for _ in 0..n {
        let time_unix_nano = r.uvarint()?;
        let severity_number = r.uvarint()? as u32 as i32;
        let severity_text = r.str()?.to_string();
        let body = r.str()?.to_string();
        let flags = r.u8()?;
        let trace_id = match flags & 1 != 0 {
            true => Some(<[u8; 16]>::try_from(r.take(16)?)?),
            false => None,
        };
        let span_id = match flags & 2 != 0 {
            true => Some(<[u8; 8]>::try_from(r.take(8)?)?),
            false => None,
        };
        let host = match flags & 4 != 0 {
            true => Some(r.str()?.to_string()),
            false => None,
        };
        a.rows.push(Row {
            time_unix_nano,
            severity_number,
            severity_text,
            body,
            trace_id,
            span_id,
            host,
        });
    }
    let n = r.usize_varint()?;
    for _ in 0..n {
        a.buckets.push((r.uvarint()?, r.uvarint()?));
    }
    let n = r.usize_varint()?;
    for _ in 0..n {
        let k = match r.u8()? {
            0 => GroupKey::Id(r.uvarint()?),
            1 => GroupKey::Name(r.str()?.to_string()),
            other => anyhow::bail!("cache entry has group key kind {other}"),
        };
        a.groups.push((k, r.uvarint()?));
    }
    a.matched = r.uvarint()?;
    a.counted_unbuilt = r.uvarint()?;
    a.pruned_resource = r.uvarint()?;
    a.bucketed_by_popcount = r.uvarint()?;
    a.bucketed_by_scan = r.uvarint()?;
    if !r.is_empty() {
        anyhow::bail!("cache entry has {} bytes left over", r.remaining());
    }
    Ok(a)
}

/// The disk-backed store of answers, bounded by size and evicted
/// least-recently-used.
///
/// Reads happen as the scan walks blocks; every write is deferred to one
/// transaction at the end of the query, so a query that is entirely hits
/// usually writes nothing at all.
pub struct Cache {
    conn: Connection,
    max_bytes: u64,
    now: i64,
    /// Keys read this query whose last-used stamp is old enough to rewrite.
    touched: Vec<Vec<u8>>,
    /// Answers computed this query, already encoded.
    pending: Vec<(Vec<u8>, Vec<u8>)>,
}

// `pending` holds encoded answers (the rows a query matched) and `touched`
// the keys they are filed under. A derived `Debug` would print query
// results into the log, so this prints only counts.
impl std::fmt::Debug for Cache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cache")
            .field("max_bytes", &self.max_bytes)
            .field("touched", &self.touched.len())
            .field("pending", &self.pending.len())
            .finish_non_exhaustive()
    }
}

impl Cache {
    /// Open, or create, the cache under `data_dir`.
    ///
    /// Returns `None` whenever it cannot be had: a read-only data directory,
    /// a database another version wrote, a full disk. Logged at debug; the
    /// query still answers, just cold.
    pub fn open(data_dir: &Path, max_bytes: u64) -> Option<Cache> {
        if max_bytes == 0 {
            return None;
        }
        match Cache::try_open(data_dir, max_bytes) {
            Ok(c) => Some(c),
            Err(e) => {
                tracing::debug!("query result cache unavailable: {e:#}");
                None
            }
        }
    }

    fn try_open(data_dir: &Path, max_bytes: u64) -> Result<Cache> {
        // Never create the data directory itself: a mistyped `--data` must
        // not leave one behind.
        if !data_dir.is_dir() {
            anyhow::bail!("{} is not a directory", data_dir.display());
        }
        let dir = data_dir.join(QUERY_CACHE_DIR);
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let path = dir.join("cache.db");
        let conn =
            Connection::open(&path).with_context(|| format!("opening {}", path.display()))?;
        conn.execute_batch(
            // `synchronous = NORMAL` under WAL: a crash can lose the last
            // few entries (a recomputation) but not tear the database.
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA busy_timeout = 2000;
             CREATE TABLE IF NOT EXISTS entries(
                 key   BLOB PRIMARY KEY,
                 value BLOB NOT NULL,
                 bytes INTEGER NOT NULL,
                 used  INTEGER NOT NULL
             ) WITHOUT ROWID;
             CREATE INDEX IF NOT EXISTS entries_used ON entries(used);
             CREATE TABLE IF NOT EXISTS total(
                 one   INTEGER PRIMARY KEY CHECK(one = 1),
                 bytes INTEGER NOT NULL
             );",
        )
        .context("preparing the query result cache")?;
        Ok(Cache {
            conn,
            max_bytes,
            now: logpress_util::time::now_unix_secs(),
            touched: Vec::new(),
            pending: Vec::new(),
        })
    }

    /// The answer stored under `key`, if there is one.
    pub fn get(&mut self, key: &[u8]) -> Option<Answer> {
        let row: Option<(Vec<u8>, i64)> = self
            .conn
            .query_row(
                "SELECT value, used FROM entries WHERE key = ?1",
                params![key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok();
        let (value, used) = row?;
        match decode(&value) {
            Ok(a) => {
                if self.now - used > TOUCH_AFTER_SECS {
                    self.touched.push(key.to_vec());
                }
                Some(a)
            }
            Err(e) => {
                // Unreadable is a miss, and the entry is dropped so the next
                // query does not pay for it again.
                tracing::debug!("discarding a cache entry: {e:#}");
                let _ = self
                    .conn
                    .execute("DELETE FROM entries WHERE key = ?1", params![key]);
                None
            }
        }
    }

    /// Offer an answer for storage, and say whether it was taken.
    ///
    /// Written by [`Cache::flush`], not here. Refused when the entry exceeds
    /// `MAX_ENTRY_BYTES`, so one oversized page cannot evict many small,
    /// reusable entries.
    pub fn put(&mut self, key: Vec<u8>, answer: &Answer) -> bool {
        let value = encode(answer);
        if key.len() + value.len() > MAX_ENTRY_BYTES {
            return false;
        }
        self.pending.push((key, value));
        true
    }

    /// Write everything this query learned, and evict down to the limit.
    ///
    /// Best effort: a write failure is only logged, since the answer has
    /// already been given.
    pub fn flush(&mut self) {
        if self.pending.is_empty() && self.touched.is_empty() {
            return;
        }
        if let Err(e) = self.write() {
            tracing::debug!("could not update the query result cache: {e:#}");
        }
        self.pending.clear();
        self.touched.clear();
    }

    fn write(&mut self) -> Result<()> {
        let tx = self.conn.transaction()?;
        let mut added = 0i64;
        {
            let mut ins = tx.prepare(
                "INSERT OR IGNORE INTO entries(key, value, bytes, used) VALUES (?1,?2,?3,?4)",
            )?;
            for (k, v) in &self.pending {
                let bytes = (k.len() + v.len()) as i64;
                if ins.execute(params![k, v, bytes, self.now])? == 1 {
                    added += bytes;
                }
            }
            let mut touch = tx.prepare("UPDATE entries SET used = ?2 WHERE key = ?1")?;
            for k in &self.touched {
                touch.execute(params![k, self.now])?;
            }
        }
        let mut total: i64 = tx
            .query_row("SELECT bytes FROM total WHERE one = 1", [], |r| r.get(0))
            .unwrap_or(0)
            + added;
        if total as u64 > self.max_bytes {
            // The running total can drift; recompute the exact sum here,
            // since an index scan is about to happen anyway.
            total = tx.query_row("SELECT coalesce(sum(bytes), 0) FROM entries", [], |r| {
                r.get(0)
            })?;
            total -= evict(&tx, total, self.max_bytes)?;
        }
        tx.execute(
            "INSERT INTO total(one, bytes) VALUES (1, ?1)
             ON CONFLICT(one) DO UPDATE SET bytes = excluded.bytes",
            params![total.max(0)],
        )?;
        tx.commit()?;
        Ok(())
    }
}

/// Delete least-recently-used entries until the total is comfortably under
/// the limit. Returns how many bytes went.
///
/// Stops at nine tenths of the limit, so a cache sitting on its bound does
/// not evict on every query.
fn evict(tx: &rusqlite::Transaction<'_>, total: i64, max_bytes: u64) -> Result<i64> {
    let target = (max_bytes / 10 * 9) as i64;
    let mut freed = 0i64;
    let mut doomed: Vec<Vec<u8>> = Vec::new();
    {
        let mut q = tx.prepare("SELECT key, bytes FROM entries ORDER BY used ASC, key ASC")?;
        let mut rows = q.query([])?;
        while total - freed > target {
            let Some(r) = rows.next()? else { break };
            let key: Vec<u8> = r.get(0)?;
            freed += r.get::<_, i64>(1)?;
            doomed.push(key);
        }
    }
    let mut del = tx.prepare("DELETE FROM entries WHERE key = ?1")?;
    for k in &doomed {
        del.execute(params![k])?;
    }
    Ok(freed)
}

#[cfg(test)]
mod tests;
