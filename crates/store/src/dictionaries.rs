//! The id tables in `meta.db`: templates, attribute keys, the global string
//! dictionary and the trained zstd dictionaries.
//!
//! A block names all four by id and holds none of them, so each MUST be
//! written before the block that cites it: there is no atomic transaction
//! across two SQLite databases, and the other order leaves a block pointing
//! at an id that does not exist. Retention never touches any of them either:
//! day files age out, `meta.db` only grows.

use super::Store;
use anyhow::{Context, Result};
use logpress_codec::drain::Template;
use logpress_codec::hash::FxHashMap;
use logpress_codec::mask::MaskType;
use rusqlite::params;

/// One trained zstd dictionary row: `(id, role, vtype, data)`.
pub(crate) type ZDictRow = (u32, u8, u8, Vec<u8>);

impl Store {
    /// Templates, in id order, so the miner can be restored without renumbering.
    pub fn load_templates(&self) -> Result<Vec<Template>> {
        let mut st = self.meta.prepare(
            "SELECT id, scope, text, var_types, superseded, overflow, authored
             FROM templates ORDER BY id",
        )?;
        let rows = st.query_map([], |r| {
            let raw: Vec<u8> = r.get(3)?;
            Ok(Template {
                id: r.get::<_, i64>(0)? as u32,
                scope: r.get(1)?,
                text: r.get(2)?,
                var_types: raw
                    .iter()
                    .map(|b| MaskType::from_u8(*b).unwrap_or(MaskType::Number))
                    .collect(),
                superseded: r.get::<_, i64>(4)? != 0,
                overflow: r.get::<_, i64>(5)? != 0,
                authored: r.get::<_, i64>(6)? != 0,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    /// Persist templates from `first_new` onward. Templates are immutable once
    /// written, except `superseded`, which is refreshed for the whole range.
    pub fn save_templates(&mut self, templates: &[Template], first_new: usize) -> Result<()> {
        let tx = self.meta.unchecked_transaction()?;
        {
            let mut ins = tx.prepare(
                "INSERT OR REPLACE INTO templates
                 (id, scope, text, var_types, superseded, overflow, authored)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?;
            for t in templates.iter().skip(first_new) {
                let vt: Vec<u8> = t.var_types.iter().map(|v| *v as u8).collect();
                ins.execute(params![
                    t.id as i64,
                    t.scope,
                    t.text,
                    vt,
                    t.superseded as i64,
                    t.overflow as i64,
                    t.authored as i64
                ])?;
            }
            let mut upd = tx.prepare("UPDATE templates SET superseded=?2 WHERE id=?1")?;
            for t in templates.iter().take(first_new) {
                if t.superseded {
                    upd.execute(params![t.id as i64, 1i64])?;
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Entries per stored chunk. Changing this is safe: chunk boundaries are
    /// recorded per row, so old chunks stay readable.
    fn global_chunk(&self) -> usize {
        self.cfg.global_dict_chunk
    }

    /// Global dictionary entries in id order. Order defines the ids.
    pub fn load_global_dict(&self) -> Result<Vec<String>> {
        let mut st = self
            .meta
            .prepare("SELECT n, data FROM global_dict ORDER BY chunk")?;
        let rows = st.query_map([], |r| {
            Ok((r.get::<_, i64>(0)? as usize, r.get::<_, Vec<u8>>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (n, comp) = row?;
            out.extend(decode_global_chunk(n, &comp)?);
        }
        Ok(out)
    }

    /// Where each stored chunk of the global dictionary starts and how many
    /// entries it holds, ascending by first id.
    ///
    /// Does not select `data`: SQLite keeps a large blob on overflow pages
    /// and reads them only for a column actually touched, so this walks the
    /// chunk table without decompressing anything.
    fn global_dict_index(&self) -> Result<Vec<GlobalChunk>> {
        let mut st = self
            .meta
            .prepare("SELECT chunk, first_id, n FROM global_dict ORDER BY first_id")?;
        let rows = st.query_map([], |r| {
            Ok(GlobalChunk {
                chunk: r.get(0)?,
                first_id: r.get::<_, i64>(1)? as u32,
                n: r.get::<_, i64>(2)? as u32,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    /// One chunk's entries, paired with the ids they carry.
    fn load_global_chunk(&self, c: &GlobalChunk) -> Result<Vec<(u32, String)>> {
        let (n, comp): (usize, Vec<u8>) = self.meta.query_row(
            "SELECT n, data FROM global_dict WHERE chunk = ?1",
            params![c.chunk],
            |r| Ok((r.get::<_, i64>(0)? as usize, r.get(1)?)),
        )?;
        Ok(decode_global_chunk(n, &comp)?
            .into_iter()
            .enumerate()
            .map(|(i, s)| (c.first_id + i as u32, s))
            .collect())
    }

    /// Persist global entries from `first_new` onward, as compressed chunks.
    ///
    /// MUST be called before writing any block that references them, for the
    /// same reason as templates: a block naming an id that is not on disk is an
    /// undecodable block. The trailing partial chunk is rewritten each time,
    /// so the write is idempotent per chunk, not append-only.
    pub fn save_global_dict(&mut self, entries: &[Box<str>], first_new: usize) -> Result<()> {
        if entries.len() <= first_new {
            return Ok(());
        }
        let tx = self.meta.unchecked_transaction()?;
        {
            let mut ins = tx.prepare(
                "INSERT OR REPLACE INTO global_dict(chunk, first_id, n, data)
                 VALUES (?1, ?2, ?3, ?4)",
            )?;
            let chunk = self.global_chunk();
            let first_chunk = first_new / chunk;
            let n_chunks = entries.len().div_ceil(chunk);
            for c in first_chunk..n_chunks {
                let lo = c * chunk;
                let hi = ((c + 1) * chunk).min(entries.len());
                let mut buf = Vec::with_capacity((hi - lo) * 40);
                logpress_codec::varint::write_uvarint(&mut buf, (hi - lo) as u64);
                for e in &entries[lo..hi] {
                    logpress_codec::varint::write_bytes(&mut buf, e.as_bytes());
                }
                let comp = zstd::bulk::compress(&buf, 7)?;
                ins.execute(params![c as i64, lo as i64, (hi - lo) as i64, comp])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Trained zstd dictionaries, oldest id first.
    pub fn load_zdicts(&self) -> Result<Vec<ZDictRow>> {
        let mut st = self
            .meta
            .prepare("SELECT id, role, vtype, data FROM zdicts ORDER BY id")?;
        let rows = st.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)? as u32,
                r.get::<_, i64>(1)? as u8,
                r.get::<_, i64>(2)? as u8,
                r.get::<_, Vec<u8>>(3)?,
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    pub fn save_zdict(&mut self, id: u32, role: u8, vtype: u8, data: &[u8]) -> Result<()> {
        self.meta.execute(
            "INSERT OR REPLACE INTO zdicts(id, role, vtype, data) VALUES (?1, ?2, ?3, ?4)",
            params![id as i64, role as i64, vtype as i64, data],
        )?;
        Ok(())
    }

    pub fn load_keys(&self) -> Result<Vec<(String, u32)>> {
        let mut st = self.meta.prepare("SELECT name, id FROM attr_keys")?;
        let rows = st.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u32))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    pub fn save_keys(&mut self, keys: &[(String, u32)]) -> Result<()> {
        let tx = self.meta.unchecked_transaction()?;
        {
            let mut ins =
                tx.prepare("INSERT OR IGNORE INTO attr_keys(id, name) VALUES (?1, ?2)")?;
            for (name, id) in keys {
                ins.execute(params![*id as i64, name])?;
            }
        }
        tx.commit()?;
        Ok(())
    }
}
/// One stored chunk of the global dictionary, without its bytes.
#[derive(Debug)]
struct GlobalChunk {
    chunk: i64,
    first_id: u32,
    n: u32,
}

impl GlobalChunk {
    fn holds(&self, id: u32) -> bool {
        id >= self.first_id && id - self.first_id < self.n
    }
}

/// The entries of one stored chunk, in id order.
fn decode_global_chunk(n: usize, comp: &[u8]) -> Result<Vec<String>> {
    let raw = zstd::bulk::decompress(comp, 64 << 20)
        .with_context(|| "decompressing a global dictionary chunk")?;
    let mut r = logpress_codec::varint::Reader::new(&raw);
    let declared = r.usize_varint()?;
    if declared != n {
        anyhow::bail!("global dict chunk claims {n} entries but holds {declared}");
    }
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        out.push(r.str()?.to_string());
    }
    Ok(out)
}

/// Global dictionary entries, decompressed a chunk at a time as blocks cite
/// them.
///
/// [`Store::load_global_dict`] decompresses every chunk and materialises
/// every entry; retention never prunes the dictionary, so that cost only
/// rises while the agent runs, and a query reading one block pays it in full.
///
/// A block names the ids it needs in its own dictionary column, and each
/// chunk records the id range it covers, so a query can decompress only the
/// chunks it is about to read.
#[derive(Debug)]
pub struct GlobalStrings<'a> {
    store: &'a Store,
    chunks: Vec<GlobalChunk>,
    entries: FxHashMap<u32, String>,
}

impl<'a> GlobalStrings<'a> {
    /// Read the chunk index. No entry is decompressed here.
    pub fn new(store: &'a Store) -> Result<Self> {
        Ok(GlobalStrings {
            chunks: store.global_dict_index()?,
            store,
            entries: FxHashMap::default(),
        })
    }

    /// Decompress whichever chunks hold an id in `ids` that is not held yet.
    pub fn fetch(&mut self, ids: &[u32]) -> Result<()> {
        for id in ids {
            if self.entries.contains_key(id) {
                continue;
            }
            // Linear, because there are few chunks -- one per
            // `storage.global_dict_chunk` entries -- and this only runs for an
            // id no loaded chunk already answered.
            let Some(c) = self.chunks.iter().find(|c| c.holds(*id)) else {
                continue;
            };
            self.entries.extend(self.store.load_global_chunk(c)?);
        }
        Ok(())
    }

    /// Everything fetched so far, as the decoder's global resolver.
    pub fn resolver(&self) -> &FxHashMap<u32, String> {
        &self.entries
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::*;
    use logpress_config::Storage;

    #[test]
    fn templates_and_keys_survive_a_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let templates = vec![
            Template {
                id: 0,
                scope: "svc\u{1}9".into(),
                text: "a <*> b".into(),
                var_types: vec![MaskType::Number],
                superseded: false,
                overflow: false,
                authored: true,
            },
            Template {
                id: 1,
                scope: "svc\u{1}9".into(),
                text: "c <*>".into(),
                var_types: vec![MaskType::Uuid],
                superseded: true,
                overflow: false,
                authored: false,
            },
        ];
        {
            let mut s = Store::open_with(dir.path(), &Storage::default()).unwrap();
            s.save_templates(&templates, 0).unwrap();
            s.save_keys(&[("my.key".to_string(), 65_536)]).unwrap();
        }
        let s = Store::open_with(dir.path(), &Storage::default()).unwrap();
        let back = s.load_templates().unwrap();
        assert_eq!(back, templates, "templates must round-trip exactly");
        assert_eq!(s.load_keys().unwrap(), vec![("my.key".to_string(), 65_536)]);
    }
}
