//! The bytes of each stream a block holds, worked out from the buffered
//! events: one function per stream.
//!
//! Which streams a block holds, and the order they are written in, is the
//! parent module's. Nothing here decides either.

use super::*;

/// One bit per event: whether it repeats the event before it.
pub(super) fn repeat_flags(events: &[Pending]) -> Vec<u8> {
    let mut w = BitWriter::new();
    for e in events {
        w.put_bit(e.repeat);
    }
    w.finish()
}

/// Observed time, as a signed difference per event (repeats included,
/// since a repeat carries its own timestamps), and the exponent of the unit
/// it is divided by.
///
/// Divided by its own unit before the representations are compared, since
/// the comparison ranks on uncompressed size, which favours bit packing.
pub(super) fn observed_times(events: &[Pending], opts: &EncodeOpts) -> (u8, Vec<u8>) {
    let mut deltas: Vec<i64> = events
        .iter()
        .map(|e| e.obs.wrapping_sub(e.ts) as i64)
        .collect();
    let exp = choose_obs_unit(&deltas);
    if exp > 0 {
        let d = 10i64.pow(exp as u32);
        for v in deltas.iter_mut() {
            *v /= d;
        }
    }
    (exp, encode_int_column(&deltas, opts))
}

/// Each live event's severity as three bits: its code in the block's table,
/// or the escape code when the table does not hold it. Returns the codes and
/// the escaped severities, in order.
pub(super) fn severity_codes(
    events: &[Pending],
    live: &[usize],
    sev_code: &FxHashMap<i32, u8>,
) -> (Vec<u8>, Vec<u8>) {
    let mut w = BitWriter::new();
    let mut esc = Vec::new();
    for &i in live {
        let s = events[i].sev;
        match sev_code.get(&s) {
            Some(&c) => w.put_bits(c as u64, 3),
            None => {
                w.put_bits(SEV_ESCAPE as u64, 3);
                write_svarint(&mut esc, s as i64);
            }
        }
    }
    (w.finish(), esc)
}

/// Each live event's kind, in three bits.
pub(super) fn kind_codes(events: &[Pending], live: &[usize]) -> Vec<u8> {
    let mut w = BitWriter::new();
    for &i in live {
        w.put_bits(events[i].kind as u64, 3);
    }
    w.finish()
}

/// Each templated live event's template, as its rank in this block.
pub(super) fn template_column(
    events: &[Pending],
    live: &[usize],
    rank_of: &FxHashMap<u32, u32>,
) -> Vec<u8> {
    let mut b = Vec::new();
    for &i in live {
        let e = &events[i];
        if e.is_templated() {
            write_uvarint(&mut b, rank_of[&e.tpl] as u64);
        }
    }
    b
}

/// Each live event's resource, scope, dropped-attribute count and flags: one
/// column each, in that order.
pub(super) fn record_fields(events: &[Pending], live: &[usize]) -> [Vec<u8>; 4] {
    let mut r = Vec::new();
    let mut s = Vec::new();
    let mut d = Vec::new();
    let mut f = Vec::new();
    for &i in live {
        let e = &events[i];
        write_uvarint(&mut r, e.res as u64);
        write_uvarint(&mut s, e.scope as u64);
        write_uvarint(&mut d, e.dropped as u64);
        write_uvarint(&mut f, e.flags as u64);
    }
    [r, s, d, f]
}

/// Two bits per live event, saying whether it carries a trace id and a span
/// id, and the ids it carries, in order.
pub(super) fn trace_and_span_ids(
    events: &[Pending],
    live: &[usize],
) -> (Vec<u8>, Vec<[u8; 16]>, Vec<[u8; 8]>) {
    let mut w = BitWriter::new();
    let mut traces: Vec<[u8; 16]> = Vec::new();
    let mut spans: Vec<[u8; 8]> = Vec::new();
    for &i in live {
        let e = &events[i];
        w.put_bit(e.trace.is_some());
        w.put_bit(e.span.is_some());
        if let Some(t) = &e.trace {
            traces.push(*t);
        }
        if let Some(s) = &e.span {
            spans.push(*s);
        }
    }
    (w.finish(), traces, spans)
}

/// The stack hash of each live event whose body is a stack, eight bytes each.
pub(super) fn stack_hashes(events: &[Pending], live: &[usize]) -> Vec<u8> {
    let mut sh = Vec::new();
    for &i in live {
        if events[i].is_stack() {
            sh.extend_from_slice(&events[i].stack_hash.to_le_bytes());
        }
    }
    sh
}

/// The opaque body of each live event of kind `KIND_OTHER`, or `None` when
/// there is no such event.
pub(super) fn other_bodies(events: &[Pending], live: &[usize]) -> Option<Vec<u8>> {
    let mut bo = Vec::new();
    let mut any = false;
    for &i in live {
        if events[i].kind == KIND_OTHER {
            write_bytes(&mut bo, &events[i].other_body);
            any = true;
        }
    }
    any.then_some(bo)
}

/// The context each live event refers to, run-length encoded, and the table
/// of the block's contexts, or `None` when no live event refers to one.
///
/// A request's several lines all point at the same context, so the run
/// lengths and the context deltas are both near-constant and compress away.
pub(super) fn context_columns(
    events: &[Pending],
    live: &[usize],
    contexts: &[Vec<(u32, AttrValue)>],
) -> Option<(Vec<u8>, Vec<u8>)> {
    let mut runs: Vec<(u64, u32)> = Vec::new();
    for &i in live {
        let c = events[i].ctx.map(|c| c + 1).unwrap_or(0);
        match runs.last_mut() {
            Some((n, prev)) if *prev == c => *n += 1,
            _ => runs.push((1, c)),
        }
    }
    if runs.len() == 1 && runs[0].1 == 0 {
        return None;
    }
    let mut b = Vec::new();
    write_uvarint(&mut b, runs.len() as u64);
    for (n, _) in &runs {
        write_uvarint(&mut b, *n);
    }
    // Contexts are declared in order, so the deltas are mostly one.
    let mut prev = 0i64;
    for (_, c) in &runs {
        write_svarint(&mut b, *c as i64 - prev);
        prev = *c as i64;
    }

    let mut t = Vec::new();
    write_uvarint(&mut t, contexts.len() as u64);
    for ctx in contexts {
        write_uvarint(&mut t, ctx.len() as u64);
        for (k, v) in ctx {
            write_uvarint(&mut t, *k as u64);
            write_tagged_attr(&mut t, v);
        }
    }
    Some((b, t))
}
