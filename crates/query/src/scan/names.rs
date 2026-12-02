//! Resolving the ids in a block to the names a person reads.

use super::*;

/// Service and host names, given ids that mean the same thing in every block.
///
/// A block's resource table is block-local: index 0 names one service here
/// and a different one in the next block, so a key built from it cannot be
/// summed across blocks. Interning while each block's header is read, before
/// any block is decoded, turns the per-row work into an array lookup and
/// gives the merge keys it can add together.
///
/// Id 0 is the empty string, what the `hosts` table holds for a resource
/// with no `host.name`. Interning the stored value, not a label the query
/// invents, is what lets `--host ''` reach those rows, matching `summary
/// facets --host ''`.
///
/// Stays distinct from any label: a resource whose `host.name` is literally
/// `(no host)` interns as that text with its own id. The label is applied
/// once, at the end, by [`label_groups`].
pub(super) struct Interner {
    pub(super) ids: FxHashMap<Box<str>, u32>,
    pub(super) names: Vec<Box<str>>,
}

/// The id of an attribute a resource did not carry, which is the id of the
/// empty string.
pub(super) const ABSENT: u32 = 0;

impl Interner {
    pub(super) fn new() -> Self {
        let mut it = Interner {
            ids: FxHashMap::default(),
            names: Vec::new(),
        };
        // Seeded through `intern` so `intern("")` returns `ABSENT` instead
        // of minting a second id for the same string.
        let absent = it.intern("");
        debug_assert_eq!(absent, ABSENT);
        it
    }

    pub(super) fn intern(&mut self, name: &str) -> u32 {
        if let Some(&id) = self.ids.get(name) {
            return id;
        }
        let id = self.names.len() as u32;
        self.names.push(name.into());
        self.ids.insert(name.into(), id);
        id
    }

    /// The stored name, not the label. An id no block ever handed out reads as
    /// absent.
    pub(super) fn name(&self, id: u32) -> &str {
        self.names.get(id as usize).map_or("", |s| &**s)
    }
}

/// One block's resource table, resolved to ids the whole query shares.
pub(super) struct BlockResources {
    pub(super) services: Vec<u32>,
    pub(super) hosts: Vec<u32>,
}

impl BlockResources {
    pub(super) fn resolve(blobs: &[Vec<u8>], names: &mut Interner) -> Self {
        let mut out = BlockResources {
            services: Vec::with_capacity(blobs.len()),
            hosts: Vec::with_capacity(blobs.len()),
        };
        for blob in blobs {
            // Uses `logpress_codec::resource`'s named defaults, so an absent
            // service reads as `unknown` here exactly as in the block index,
            // `logpress rate` and `summary facets`.
            out.services
                .push(names.intern(logpress_codec::resource::service(blob)));
            out.hosts
                .push(names.intern(logpress_codec::resource::host(blob)));
        }
        out
    }

    pub(super) fn service(&self, index: u32) -> u32 {
        self.services.get(index as usize).copied().unwrap_or(ABSENT)
    }

    /// An index the block's table does not hold counts as an absent attribute.
    pub(super) fn host(&self, index: u32) -> u32 {
        self.hosts.get(index as usize).copied().unwrap_or(ABSENT)
    }

    /// The entries of this block's table that `--service` and `--host` keep,
    /// as the mask [`RowFilter::resources`] takes.
    ///
    /// The same verdict [`Scan::keeps_resource`] gives, one bit per entry
    /// instead of one comparison per row, reached before the block is
    /// decoded: a row another service or host wrote is then never built.
    pub(super) fn matching(&self, service: Option<u32>, host: Option<u32>) -> Bitmask {
        let mut mask = Bitmask::new(self.services.len());
        for i in 0..self.services.len() {
            let keep = service.is_none_or(|want| self.services[i] == want)
                && host.is_none_or(|want| self.hosts[i] == want);
            if keep {
                mask.set(i);
            }
        }
        mask
    }
}

/// The key a body with no mined template groups under. Above every template id,
/// which is a `u32`.
pub(super) const NOT_TEMPLATED: u64 = u64::MAX;

/// The integer a row groups under.
///
/// Every axis is already an integer by the time a row is counted: a
/// template is a global id, a severity is its OTel number, and a service or
/// host is the id [`Interner`] gave its name before the first block was
/// decoded. [`label_groups`] derives the label once per group at the end,
/// rather than once per row.
pub(super) fn group_key(
    axis: GroupBy,
    template_id: Option<u32>,
    severity: i32,
    resource: u32,
    res: &BlockResources,
) -> u64 {
    match axis {
        GroupBy::Template => template_id.map_or(NOT_TEMPLATED, u64::from),
        GroupBy::Service => u64::from(res.service(resource)),
        GroupBy::Host => u64::from(res.host(resource)),
        // Through `u32` so that two different negative severities stay two
        // different keys.
        GroupBy::Severity => u64::from(severity as u32),
    }
}

/// Turns the integer keys the scan counted into the labels a person reads.
///
/// Runs once per group at the end of a query rather than once per row,
/// since resolving a label is wasted work until a key's count is final.
/// Two keys can share a label, since every severity number in a band names
/// the same level, so counts are added rather than replaced.
pub(super) fn label_groups(
    counts: FxHashMap<u64, u64>,
    axis: GroupBy,
    miner: Option<&Miner>,
    names: &Interner,
) -> std::collections::HashMap<String, u64> {
    let mut out: std::collections::HashMap<String, u64> = Default::default();
    for (key, n) in counts {
        let label = match axis {
            GroupBy::Template if key == NOT_TEMPLATED => "(not templated)".to_string(),
            GroupBy::Template => {
                let id = key as u32;
                template_label(
                    id,
                    miner.and_then(|m| m.template(id)).map(|t| t.text.as_str()),
                )
            }
            // Labelled through the same functions `summary facets` uses, so
            // the two commands cannot name one bucket two ways.
            GroupBy::Service => {
                logpress_codec::resource::service_label(names.name(key as u32)).to_string()
            }
            GroupBy::Host => {
                logpress_codec::resource::host_label(names.name(key as u32)).to_string()
            }
            GroupBy::Severity => severity_name_for(key as u32 as i32).to_string(),
        };
        *out.entry(label).or_insert(0) += n;
    }
    out
}
