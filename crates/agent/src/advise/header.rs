//! Walking a sealed block's group header to learn each group's row
//! count.

use super::*;

#[derive(Debug, Clone)]
pub(super) struct GroupInfo {
    pub(super) gkind: u8,
    pub(super) n_rows: usize,
}

/// Groups declared in a sealed block's header, in the order the encoder wrote
/// them (which is the order group indices refer to).
///
/// Duplicates the codec's own walk because `decode_header` doesn't hand back
/// the group table: `BlockHeader` only gives `template_counts` by template id
/// and a single `untemplated_rows` total, not which group index each row
/// count belongs to.
///
/// Tracks every field `read_preamble` (`crates/codec/src/block/decode.rs`)
/// reads, in the same order. A walk that misses a field reads the wrong bytes
/// as a group table without failing; [`agrees_with_header`] guards against
/// that. Deleting this function requires the codec to hand back the group
/// table directly.
pub(super) fn parse_groups(payload: &[u8]) -> Result<Vec<GroupInfo>> {
    let mut r = Reader::new(payload);
    r.take(4)?; // magic
    r.u8()?; // version
    r.u8()?; // flags
    r.usize_varint()?; // n events
    r.u8()?; // ts unit exponent
    r.uvarint()?; // ts base
    r.uvarint()?; // ts base - ts min
    r.uvarint()?; // ts max - ts base
    r.u8()?; // observed-time unit exponent
    let n_sev = r.usize_varint()?;
    for _ in 0..n_sev {
        r.svarint()?;
    }
    let n_tpl = r.usize_varint()?;
    for _ in 0..n_tpl {
        r.uvarint()?;
    }
    let n_groups = r.usize_varint()?;
    let mut groups = Vec::with_capacity(n_groups);
    for _ in 0..n_groups {
        let gkind = r.u8()?;
        if gkind == GK_TEMPLATE {
            r.uvarint()?; // template rank
        }
        let n_rows = r.usize_varint()?;
        if gkind == GK_TEMPLATE {
            r.usize_varint()?; // variable arity
        }
        let n_sig = r.usize_varint()?;
        for _ in 0..n_sig {
            r.uvarint()?;
        }
        groups.push(GroupInfo { gkind, n_rows });
    }
    agrees_with_header(payload, &groups)?;
    Ok(groups)
}

/// Check [`parse_groups`] against the codec's own walk of the same bytes.
///
/// `decode_header` reaches the same row counts through `read_preamble` by a
/// different route: one `template_counts` entry per templated group, and
/// everything else summed into `untemplated_rows`. Group order isn't part of
/// the format, so templated counts are compared as a multiset.
///
/// Enough to catch the failure this function guards against: a walk that has
/// fallen out of step with `read_preamble` reads a group table out of the
/// middle of some other field, and its invented counts won't add up to the
/// header's.
pub(super) fn agrees_with_header(payload: &[u8], groups: &[GroupInfo]) -> Result<()> {
    let header = logpress_codec::block::decode_header(payload)
        .context("block header, for checking the advisor's own group-table walk")?;

    let mut walked: Vec<usize> = groups
        .iter()
        .filter(|g| g.gkind == GK_TEMPLATE)
        .map(|g| g.n_rows)
        .collect();
    let mut stated: Vec<usize> = header.template_counts.iter().map(|(_, n)| *n).collect();
    walked.sort_unstable();
    stated.sort_unstable();
    anyhow::ensure!(
        walked == stated,
        "advise's group-table walk has drifted from the codec's: it reads {} templated groups \
         holding {:?} rows, the block header states {} holding {:?}",
        walked.len(),
        walked,
        stated.len(),
        stated
    );

    let untemplated: usize = groups
        .iter()
        .filter(|g| g.gkind != GK_TEMPLATE)
        .map(|g| g.n_rows)
        .sum();
    anyhow::ensure!(
        untemplated == header.untemplated_rows,
        "advise's group-table walk has drifted from the codec's: it reads {untemplated} \
         untemplated rows, the block header states {}",
        header.untemplated_rows
    );
    Ok(())
}
