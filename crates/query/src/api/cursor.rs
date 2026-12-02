//! The pagination cursor: what it encodes, and what makes one refuse
//! to resume.

use super::*;

/// What `cursor` says to start a walk that has not started yet.
///
/// A magic value in the same parameter rather than a second `paginate`
/// flag, so a client's loop is one shape: send `cursor`, read rows, send
/// back what the last line gave you, stop when it gave none. The first
/// iteration is a special case only here, not in the client.
pub(super) const CURSOR_START: &str = "start";

/// The shape of a cursor token, and the first field of every one.
///
/// Transparent, not an opaque blob, so an operator reading a request log
/// or a support ticket can see a client stuck on a specific block of a
/// specific day file. Nothing in here is secret.
///
/// The shape changes through this prefix: a later `v2:` token then meets a
/// refusal naming the mismatch, rather than being decoded with a v2
/// field's meaning applied to a v1 token's bytes.
const CURSOR_VERSION: &str = "v1";

/// Whether this request is paging, and the fingerprint its cursors carry.
///
/// `on` is false for every query that did not ask: a plain row query
/// returns rows and nothing else, and a trailing `_cursor` line on every
/// full page would break every reader written against that promise.
#[derive(Clone, Copy)]
pub(super) struct Paging {
    pub(super) on: bool,
    pub(super) fingerprint: u64,
}

/// The 64 bits every cursor for this query carries and is checked against.
///
/// What makes a cursor safe to hand back: a [`query::scan::Position`]'s
/// ordinal counts the rows one block contributes to one query, so changing
/// any field that decides which rows a block contributes, or their order,
/// makes row 37 a different line. Every such field is in here.
///
/// `since` and `until` are included because `since=24h` resolves against
/// the clock, so each request sees a different window; a paging client
/// must pin absolute times anyway, and this turns forgetting into one 400
/// instead of a page with a seam in it.
///
/// `limit` is absent: it changes how many rows a page holds, not which
/// rows a block contributes, so a client may resize the page mid-walk.
///
/// FNV-1a over a length-prefixed encoding, so two different queries cannot
/// serialise to the same bytes. Sixty-four bits against an accident, not
/// an adversary: a forged cursor only names a block and row already
/// inside the corpus this credential reads whole.
pub(super) fn fingerprint(opts: &query::QueryOpts) -> u64 {
    use logpress_codec::varint::{write_bytes, write_uvarint};
    let mut b = Vec::with_capacity(96);
    b.extend_from_slice(CURSOR_VERSION.as_bytes());
    write_uvarint(&mut b, opts.since.unwrap_or(0));
    write_uvarint(&mut b, opts.until.unwrap_or(u64::MAX));
    for p in [&opts.contains, &opts.service, &opts.host] {
        match p {
            // The presence byte is not redundant with the length: `service=`
            // matches nothing, while no filter at all matches everything.
            Some(s) => {
                b.push(1);
                write_bytes(&mut b, s.as_bytes());
            }
            None => b.push(0),
        }
    }
    match opts.min_severity {
        Some(n) => {
            b.push(1);
            write_uvarint(&mut b, n as u32 as u64);
        }
        None => b.push(0),
    }
    match &opts.trace_id {
        Some(t) => {
            b.push(1);
            b.extend_from_slice(t);
        }
        None => b.push(0),
    }
    b.push(u8::from(opts.newest_first));
    // With pushdown off the decoder builds rows it would otherwise drop,
    // so every ordinal moves; `cache::key` carries this flag for the same
    // reason, so the two settings cannot share and hide a disagreement.
    b.push(u8::from(query::scan::pushdown_enabled()));
    logpress_codec::hash::fnv1a64(&b)
}

/// One cursor, in the form a client is handed one.
pub(super) fn cursor_text(fp: u64, at: query::scan::Position) -> String {
    format!(
        "{CURSOR_VERSION}:{fp:016x}:{}:{}:{}",
        at.day, at.block, at.ordinal
    )
}

/// Read a cursor a client sent back, and check it was minted for this query.
///
/// The `Err` is the 400 body, so it says what to do rather than what failed.
pub(super) fn parse_cursor(
    text: &str,
    fp: u64,
) -> std::result::Result<query::scan::Position, String> {
    let bad = |why: &str| -> String {
        format!(
            "cursor={text:?} {why}; a cursor is the value of the `_cursor` line \
             of an earlier page, or {CURSOR_START:?} for the first one"
        )
    };
    let parts: Vec<&str> = text.split(':').collect();
    let [version, stamp, day, block, ordinal] = parts[..] else {
        return Err(bad("is not a cursor this server issued"));
    };
    if version != CURSOR_VERSION {
        return Err(format!(
            "cursor={text:?} is a {version:?} cursor and this server issues \
             {CURSOR_VERSION:?}; ask again without a cursor to start a fresh walk"
        ));
    }
    let stamp = u64::from_str_radix(stamp, 16).map_err(|_| bad("is malformed"))?;
    if stamp != fp {
        // The one refusal worth a paragraph, because it is the one a client
        // reaches by making a reasonable mistake rather than a typo.
        return Err(format!(
            "cursor={text:?} was issued for a different query than this one. A \
             cursor is bound to the filters and the exact window it came from: \
             what it names is a row number inside one block *for that query*, and \
             it names a different line under any other. The usual cause is a \
             relative window -- since=24h resolves against the clock, so it is a \
             different window on every request, and the result set moves under \
             the pages. Send the same absolute since and until with every page. \
             Only limit may change."
        ));
    }
    let day = day.parse::<u32>().map_err(|_| bad("names no day"))?;
    let block = block.parse::<i64>().map_err(|_| bad("names no block"))?;
    let ordinal = ordinal.parse::<u64>().map_err(|_| bad("names no row"))?;
    Ok(query::scan::Position {
        day,
        block,
        ordinal,
    })
}

/// The trailing line that says where the next page starts.
///
/// Written only when the page came back full: a row query stops when its
/// page is full or the blocks run out, so fewer rows than `limit` means
/// the answer is finished and a cursor would send the client back for a
/// page guaranteed empty.
///
/// A line, not a header: the response head goes out with the first row,
/// before the last row is decided. Not a field on every row either: a
/// page that ended in `_error` is not one to resume past, since the error
/// may be a block that would not decode, and stepping over it is the
/// silent hole a cursor is supposed to make impossible. Ask for that page
/// again.
pub(super) fn write_cursor<W: std::io::Write>(
    w: &mut W,
    fp: u64,
    at: query::scan::Position,
) -> Result<()> {
    writeln!(w, r#"{{"_cursor":"{}"}}"#, cursor_text(fp, at))?;
    Ok(())
}

/// The body of the `410` a cursor gets when its block is no longer there.
///
/// A cursor names a block; retention unlinks day files and compaction
/// replaces blocks with merged ones under new ids, so a client that pages
/// slowly will meet this. Resuming from the start would repeat rows
/// already shown; resuming from nowhere would look like the end of the
/// data. This refusal is the only outcome that leaves a mark.
pub(super) fn cursor_gone(text: &str) -> String {
    format!(
        "cursor={text:?} names a block that is no longer in the store. Retention \
         deletes whole days and compaction replaces blocks with merged ones under \
         new ids, so a cursor does not outlive the data it points into. This is a \
         refusal rather than a page because resuming from anywhere else would skip \
         or repeat rows without saying so. Ask again without a cursor."
    )
}
