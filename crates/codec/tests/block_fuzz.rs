//! The block decoder against bytes nobody chose.
//!
//! Every other proptest in this crate feeds the decoder blocks the encoder
//! wrote. This one feeds it blocks an attacker wrote. `decode_block` runs on
//! bytes a forwarding peer sent, on a path that may be unauthenticated, and
//! on blocks read back off a disk that may have flipped a bit. So the contract
//! it has to keep is the weakest one there is:
//!
//! **Any byte sequence returns `Ok` or `Err`. It never panics, never aborts,
//! and never hangs.**
//!
//! # What a target can actually assert, on this machine
//!
//! "It did not die" is not an assertion here. On macOS
//! `Vec::with_capacity(1 << 40)` succeeds (the allocator hands back a virtual
//! reservation and the process carries on), so a target that decodes a
//! forged block and checks it came back alive passes with every bound in
//! `decode.rs` deleted.
//! `block_counts.rs::a_forged_length_in_the_preamble_cannot_reserve_the_world`
//! says the same in its own doc comment.
//!
//! So this file does not watch for a corpse. It watches the allocator.
//! [`largest_request`] reports the biggest single allocation *requested* while
//! the decoder ran, and every call is held to a [`ceiling`] derived from the
//! size of the block it was handed. That makes the property
//! platform-independent: it fires on the machine that grants the reservation
//! and on the Linux host with strict overcommit that would have died, and it
//! fires on the request, not the outcome, so nothing has to actually be
//! allocated for the test to see it.
//!
//! Two more properties come free. A panic inside a decode unwinds into
//! proptest, which reports it with the shrunk input that caused it. A hang is
//! bounded by nextest's `slow-timeout` (`.config/nextest.toml`).
//!
//! # Why the inputs are mutations of a real block
//!
//! Random bytes prove nothing: the first five are checked against `LPB1` and
//! the format version, so an unstructured generator spends its whole budget
//! failing `BadMagic`. Every case here starts from something the parser will
//! accept (a real sealed block, or a well-formed six-byte header followed by
//! arbitrary bytes) and mutates that.
//!
//! The trailer is the part that needs care. The `fnv1a64` trailer is
//! verified *before* the preamble is parsed, so a corrupted block
//! is refused before a single length is read: a target that corrupts and does
//! not re-stamp is testing `verify_trailer` and nothing else. Most cases here
//! re-stamp. A minority don't, because the trailer path must not panic
//! either.
//!
//! # The lengths it guards
//!
//! Each is a peer-supplied length, and each is bounded before anything is
//! sized from it:
//!
//! 1. `Column::raw_len` is the one length in the format that counts
//!    *uncompressed* bytes, so nothing derived from the bytes it was read from
//!    bounds it. `decompress_column` reserves from the bytes in hand and grows
//!    only when zstd has really filled them.
//! 2. `n_events` sizes vectors. Two of the sites are load-bearing and the rest
//!    are ordered behind them; `decode.rs` says which, beside the vectors it
//!    leaves unclamped.
//! 3. `GroupInfo::n_rows` sizes a vector that is then *scanned*, so its pages
//!    are touched, not merely reserved. The group table has to add up to the
//!    `n_live` the REPEAT bits were counted from.
//! 4. The context stream's run lengths are summed and compared before they
//!    expand, the way the crate's two other run tables do it.
//! 5. `g_irreg[gi][row]` is indexed at three sites, all within bounds.
//! 6. `untemplated_rows += g.n_rows` sums forged group counts in
//!    [`decode_header`], which decompresses nothing. The sum is folded with
//!    `checked_add` against `n_events` in `read_preamble`, one level above
//!    every reader of it.
//!
//! `GroupInfo::n_vars` is a varint reserved against in `GroupColumns::decode`,
//! and `block_may_contain` is a public entry point that reads `raw_len` and
//! takes its row count entirely on the block's word. It is in
//! [`Corpus::probe_every_entry_point`], and
//! [`a_probe_of_a_block_claiming_more_rows_than_it_holds_keeps_the_block`]
//! aims at it directly, because reaching it by search needs two forged counts
//! that agree with each other.
//!
//! `a_forged_length_in_the_preamble_is_bounded_before_it_is_allocated_against`
//! is the deterministic guard for the five preamble lengths, and
//! [`a_forged_row_count_is_bounded_before_it_is_allocated_against`] is its
//! sibling for the three counts that test leaves out.
//!
//! # Running it
//!
//! It runs in the normal suite at [`DEFAULT_CASES`] cases, and
//! `LOGPRESS_FUZZ_CASES` sets the count for a longer run:
//! `LOGPRESS_FUZZ_CASES=200000 cargo nextest run -p logpress-codec --test block_fuzz`.
//! See `docs/DEVELOPING.md`.

use logpress_codec::block::*;
use logpress_codec::column::GlobalDict;
use logpress_codec::drain::Miner;
use logpress_codec::event::{AttrValue, Body, Event};
use logpress_codec::hash::fnv1a64;
use logpress_codec::keys::KeyDict;
use logpress_codec::varint::{write_uvarint, Reader};
use logpress_codec::{BLOCK_MAGIC, FORMAT_VERSION};
use proptest::prelude::*;
use proptest::test_runner::{Config, TestCaseError, TestRunner};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::BTreeMap;

thread_local! {
    /// Set only around a decode, so proptest's own allocations are not counted.
    static WATCHING: Cell<bool> = const { Cell::new(false) };
    /// Largest single allocation requested while `WATCHING` was set.
    static LARGEST: Cell<usize> = const { Cell::new(0) };
}

/// Records the size of every allocation request and forwards to the system
/// allocator.
///
/// Per thread and reset around each measurement, so it says what one decode
/// asked for, not what the process has done. `zstd` takes its working
/// buffers from libzstd's own `malloc` and is invisible here; the
/// decompression *output* buffer is a Rust `Vec` sized from the block's own
/// `raw_len`, and is not.
struct Watched;

/// Called from inside the allocator, so it must neither allocate nor panic.
/// `const`-initialised `Cell`s have no destructor, so `try_with` cannot fail
/// on a live thread and cannot allocate on first touch.
#[inline]
fn note(size: usize) {
    let _ = WATCHING.try_with(|w| {
        if w.get() {
            let _ = LARGEST.try_with(|l| l.set(l.get().max(size)));
        }
    });
}

unsafe impl GlobalAlloc for Watched {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note(layout.size());
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        note(layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        note(new_size);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: Watched = Watched;

/// Run `f`, and say what the largest single allocation requested during it was.
fn largest_request<T>(f: impl FnOnce() -> T) -> (T, usize) {
    LARGEST.with(|l| l.set(0));
    WATCHING.with(|w| w.set(true));
    let out = f();
    WATCHING.with(|w| w.set(false));
    (out, LARGEST.with(|l| l.get()))
}

/// The largest single allocation a decode of `len` bytes may ask for.
///
/// A count read out of a block is a claim about how many elements follow it,
/// and every element costs at least one byte on the wire, so a count that
/// matches reality is bounded by the block, and anything sized from one is
/// bounded too. What is not bounded by the block is its decompressed form,
/// which is what the slope is for.
///
/// The slope is **not** above the compression ratios zstd reaches on one
/// column. It holds because the slope is per byte of the *whole block*, and a
/// ratio is per byte of *one column*: a column that compresses thousands of
/// times over is a few stored bytes inside a much larger block. What has to
/// fit is the largest single column, and that sits under the flat term on its
/// own, whatever size of block it came in.
///
/// Deliberately loose. This is not a budget for how much memory a decode
/// should use; it is the line between "sized from the data" and "sized from a
/// number the data stated", and the two are six orders of magnitude apart.
/// `an_honest_block_decodes_far_inside_the_ceiling` measures the headroom and
/// fails if it ever gets thin.
fn ceiling(len: usize) -> usize {
    (8 << 20) + len.saturating_mul(4096)
}

/// Run `f` and fail the case if it asked the allocator for more, in one go,
/// than a block of this size could actually need.
///
/// The result is dropped, not inspected: `Ok` and `Err` are both correct
/// answers to a mangled block, and which one comes back is not this file's
/// business.
fn bounded<T>(what: &str, buf: &[u8], f: impl FnOnce() -> T) -> Result<(), TestCaseError> {
    let (out, largest) = largest_request(f);
    drop(out);
    let ceiling = ceiling(buf.len());
    if largest > ceiling {
        return Err(TestCaseError::fail(format!(
            "{what} asked for a single allocation of {largest} bytes from a {} byte \
             block (ceiling {ceiling}): a length inside the block was believed \
             rather than bounded",
            buf.len()
        )));
    }
    Ok(())
}

/// A real sealed block, and the side tables it does not decode without.
struct Corpus {
    payload: Vec<u8>,
    miner: Miner,
    stacks: BTreeMap<u64, String>,
    keys: KeyDict,
}

fn ev(ts: u64, sev: i32, body: &str) -> Event {
    Event {
        time_unix_nano: ts,
        observed_time_unix_nano: ts + 1_000,
        severity_number: sev,
        severity_text: "INFO".into(),
        body: Body::Text(body.into()),
        ..Default::default()
    }
}

impl Corpus {
    /// One block holding as many of the format's shapes as fit, so that a
    /// mutation lands on a column that exists.
    ///
    /// A role that is not in the block is a role no mutation can reach:
    /// templated and untemplated bodies, repeats, stacked bodies, opaque
    /// bodies, regular and irregular attributes, contexts, trace and span ids,
    /// three resources, and enough distinct severities to push the three-bit
    /// severity stream into its escape column.
    fn build() -> Corpus {
        let base = 1_700_000_000_000_000_000u64;
        let mut miner = Miner::default();
        let mut keys = KeyDict::new();
        let mut b = BlockBuilder::new(BlockConfig::default());
        for (i, s) in ["api", "worker", "cron"].iter().enumerate() {
            assert_eq!(
                b.intern_resource(format!("service.name={s}").as_bytes(), s),
                i as u32
            );
        }
        b.intern_scope(b"scope");
        let ctx = b.intern_context(&[
            (1, AttrValue::Str("checkout".into())),
            (2, AttrValue::Int(7)),
        ]);

        let mut t = base;
        for i in 0..120u64 {
            t += 1_000_000;

            // A shape that templates, with a variable in it.
            let mut e = ev(t, 9, &format!("served request {i} in {} ms", i % 40));
            e.resource = (i % 3) as u32;
            e.attributes = vec![
                ("http.response.status_code".into(), AttrValue::Int(200)),
                (
                    "http.route".into(),
                    AttrValue::Str(format!("/v{}/x", i % 4)),
                ),
            ];
            e.trace_id = Some([(i % 251) as u8; 16]);
            e.span_id = Some([(i % 241) as u8; 8]);
            e.context = Some(ctx);
            e.flags = 1;
            b.push(&e, &mut miner, &mut keys).expect("push");

            // The same line again, which is stored as a REPEAT bit and reads
            // back through a different stream.
            let mut rep = e.clone();
            rep.time_unix_nano = t + 1;
            rep.observed_time_unix_nano = t + 2;
            b.push(&rep, &mut miner, &mut keys).expect("push");

            if i % 5 == 0 {
                // A stacked body: the header goes through Drain, the frames
                // into the side table under a hash the block stores.
                let mut s = ev(
                    t + 3,
                    17,
                    "java.lang.IllegalStateException: pool closed\n\
                     \tat com.acme.Pool.borrow(Pool.java:88)\n\
                     \tat com.acme.Api.handle(Api.java:12)",
                );
                s.severity_text = "ERROR".into();
                s.dropped_attributes_count = 2;
                b.push(&s, &mut miner, &mut keys).expect("push");
            }
            if i % 7 == 0 {
                // Opaque bytes the miner cannot template, carrying an
                // attribute only some rows have, which makes the group's
                // attribute set irregular.
                let mut o = ev(t + 4, 13, "");
                o.body = Body::Other(vec![0x12, 0x03, b'a', b'b', (i % 251) as u8]);
                o.attributes = vec![("db.statement".into(), AttrValue::Bytes(vec![9, 9, 9]))];
                b.push(&o, &mut miner, &mut keys).expect("push");
            }
            if i % 11 == 0 {
                // Severity codes past the three-bit table, so the escape
                // column exists.
                let mut x = ev(t + 5, (i % 24) as i32 + 1, &format!("one-off {i} alpha"));
                x.severity_text = format!("SEV{}", i % 24);
                b.push(&x, &mut miner, &mut keys).expect("push");
            }
        }

        let sealed = b
            .seal(&ZDicts::default(), &GlobalDict::default())
            .expect("seal");
        Corpus {
            payload: sealed.payload,
            stacks: sealed.stacks.iter().cloned().collect(),
            miner,
            keys,
        }
    }

    /// Every public entry point that parses a block.
    ///
    /// The first four answer a question about a block without decoding its
    /// rows, which is the path a query planner takes over every candidate
    /// block before anything decides one is worth decoding; the last two read
    /// the payload.
    ///
    /// `block_may_contain` is here because it decompresses columns: it is
    /// the third reader of `raw_len`, alongside `decode_refs` and the decode
    /// itself. It is also the one entry point that takes a row count entirely
    /// on the block's word and never counts a stream that would check it.
    fn probe_every_entry_point(&self, buf: &[u8]) -> Result<(), TestCaseError> {
        bounded("verify_block", buf, || verify_block(buf))?;
        bounded("decode_header", buf, || decode_header(buf))?;
        bounded("decode_refs", buf, || decode_refs(buf, &ZDicts::default()))?;
        bounded("block_may_contain", buf, || {
            block_may_contain(
                buf,
                "request",
                &self.miner,
                &self.stacks,
                &ZDicts::default(),
                &GlobalDict::default(),
            )
        })?;
        bounded("decode_block", buf, || {
            decode_block(
                buf,
                &self.miner,
                &self.stacks,
                &self.keys,
                &ZDicts::default(),
                &GlobalDict::default(),
            )
        })?;
        bounded("decode_block_filtered", buf, || {
            decode_block_filtered(
                buf,
                &self.miner,
                &self.stacks,
                &self.keys,
                &ZDicts::default(),
                &GlobalDict::default(),
                &RowFilter {
                    contains: Some("request"),
                    min_severity: Some(9),
                    materialise_limit: Some(8),
                    ..RowFilter::default()
                },
            )
        })?;
        Ok(())
    }
}

/// What a case starts from before it is mutated.
#[derive(Debug, Clone)]
enum Seed {
    /// The real sealed block.
    Real,
    /// Magic, version, and a flags byte of zero, which says "no integrity
    /// trailer", so there is no checksum to satisfy and the bytes walk
    /// straight into the preamble parser. The cheapest way to reach the
    /// lengths, and the shape a hostile peer would send.
    Untrailered(Vec<u8>),
}

/// One edit applied to the seed.
#[derive(Debug, Clone)]
enum Edit {
    /// Overwrite a byte.
    Poke(prop::sample::Index, u8),
    /// Overwrite with a large but valid varint.
    ///
    /// Nine `0xFF` bytes and a terminator is not a large varint: `uvarint`
    /// refuses a tenth byte above 1 at shift 63, so that pattern fails with
    /// `BadVarint` before any length is produced and the case tests nothing.
    /// The encoder's own `write_uvarint` is used so this cannot get it wrong,
    /// and `nine_ff_bytes_are_not_a_large_varint` pins the trap.
    Forge(prop::sample::Index, u64),
    /// Cut the block short, mid-column or mid-varint.
    Truncate(prop::sample::Index),
    /// Insert bytes, shifting everything after them.
    Splice(prop::sample::Index, Vec<u8>),
}

#[derive(Debug, Clone)]
struct Plan {
    seed: Seed,
    edits: Vec<Edit>,
    /// Re-stamp the `fnv1a64` trailer after editing.
    ///
    /// Without it the trailer refuses the block before the preamble is parsed
    /// and the case reaches nothing. Mostly true, but not always: the trailer
    /// path must not panic either.
    restamp: bool,
}

/// Values worth forging, weighted towards the ones that ask for a terabyte.
fn forged_value() -> impl Strategy<Value = u64> {
    prop_oneof![
        6 => Just(1u64 << 40),
        3 => Just(1u64 << 32),
        2 => Just(u32::MAX as u64),
        2 => Just(u64::MAX),
        2 => Just(u64::MAX >> 1),
        1 => Just(1u64 << 20),
        1 => Just(0),
        3 => any::<u64>(),
    ]
}

fn edit() -> impl Strategy<Value = Edit> {
    prop_oneof![
        4 => (any::<prop::sample::Index>(), any::<u8>()).prop_map(|(i, b)| Edit::Poke(i, b)),
        4 => (any::<prop::sample::Index>(), forged_value()).prop_map(|(i, v)| Edit::Forge(i, v)),
        1 => any::<prop::sample::Index>().prop_map(Edit::Truncate),
        1 => (
                any::<prop::sample::Index>(),
                prop::collection::vec(any::<u8>(), 0..24),
             ).prop_map(|(i, b)| Edit::Splice(i, b)),
    ]
}

fn plan() -> impl Strategy<Value = Plan> {
    let seed = prop_oneof![
        3 => Just(Seed::Real),
        1 => prop::collection::vec(any::<u8>(), 0..256).prop_map(Seed::Untrailered),
    ];
    (
        seed,
        prop::collection::vec(edit(), 1..6),
        prop::bool::weighted(0.8),
    )
        .prop_map(|(seed, edits, restamp)| Plan {
            seed,
            edits,
            restamp,
        })
}

/// Eight bytes of `fnv1a64`, little-endian, over everything before them.
const TRAILER: usize = 8;

fn apply(plan: &Plan, corpus: &Corpus) -> Vec<u8> {
    let mut buf = match &plan.seed {
        Seed::Real => corpus.payload.clone(),
        Seed::Untrailered(tail) => {
            let mut b = Vec::with_capacity(6 + tail.len());
            b.extend_from_slice(&BLOCK_MAGIC);
            b.push(FORMAT_VERSION);
            b.push(0);
            b.extend_from_slice(tail);
            b
        }
    };
    for e in &plan.edits {
        if buf.is_empty() {
            break;
        }
        match e {
            Edit::Poke(at, byte) => {
                let at = at.index(buf.len());
                buf[at] = *byte;
            }
            Edit::Forge(at, value) => {
                let mut v = Vec::new();
                write_uvarint(&mut v, *value);
                let at = at.index(buf.len());
                let end = (at + v.len()).min(buf.len());
                buf[at..end].copy_from_slice(&v[..end - at]);
            }
            Edit::Truncate(at) => {
                let keep = at.index(buf.len());
                buf.truncate(keep);
            }
            Edit::Splice(at, bytes) => {
                let at = at.index(buf.len());
                buf.splice(at..at, bytes.iter().copied());
            }
        }
    }
    // Only meaningful where the flags byte still claims a trailer, which is
    // the real block and any mutation that left the bit alone. Harmless
    // otherwise: it overwrites eight bytes of a block that is arbitrary
    // already.
    if plan.restamp && buf.len() > TRAILER {
        let split = buf.len() - TRAILER;
        let stamp = fnv1a64(&buf[..split]).to_le_bytes();
        buf[split..].copy_from_slice(&stamp);
    }
    buf
}

/// Cases per run, sized for `make verify`; the module doc and
/// `docs/DEVELOPING.md` say how to run it long.
const DEFAULT_CASES: u32 = 2_000;

fn cases() -> u32 {
    match std::env::var("LOGPRESS_FUZZ_CASES") {
        Ok(v) => v
            .parse()
            .unwrap_or_else(|_| panic!("LOGPRESS_FUZZ_CASES is not a number: {v:?}")),
        Err(_) => DEFAULT_CASES,
    }
}

/// The target itself.
#[test]
fn a_mangled_block_returns_and_never_believes_a_length() {
    let corpus = Corpus::build();

    // The fixture has to be worth mutating. A block with two columns and no
    // repeats would pass this file without reaching most of the decoder, and
    // it would go on passing as the corpus quietly rotted.
    let header = decode_header(&corpus.payload).expect("the corpus block must decode");
    assert!(
        header.columns.len() > 20,
        "only {} columns: the corpus stopped covering the format",
        header.columns.len()
    );
    assert!(header.n_events > 200, "only {} rows", header.n_events);

    let mut runner = TestRunner::new(Config {
        cases: cases(),
        source_file: Some(file!()),
        ..Config::default()
    });
    let result = runner.run(&plan(), |plan| {
        let buf = apply(&plan, &corpus);
        corpus.probe_every_entry_point(&buf)
    });
    if let Err(e) = result {
        panic!("{e}");
    }
}

/// The five preamble lengths, aimed at directly.
///
/// The fuzz target above searches for these too, but a search is not certain
/// to forge each of the five in any one run, so this is what guards them on
/// every run, deterministically instead of by search.
///
/// `block_counts.rs::a_forged_length_in_the_preamble_cannot_reserve_the_world`
/// is the sibling of this test: on macOS the forged reservation is granted
/// and the process lives, so it can only assert that decode returns. Here the
/// allocator is watched, so this asserts the bound itself, end to end,
/// through the public API and on a block the encoder really wrote.
///
/// Each of the five is forged in place, one at a time, at the offset a walk
/// of the preamble puts it at, not by a byte sweep: a sweep can't say which
/// field it hit, and it would also land on `n_events`, a group's `n_rows` and
/// its `n_vars`, which are bounded three different ways and would fail this
/// test for the wrong reason.
///
/// [`a_forged_row_count_is_bounded_before_it_is_allocated_against`] is where
/// those three are, with the differences written down.
#[test]
fn a_forged_length_in_the_preamble_is_bounded_before_it_is_allocated_against() {
    let corpus = Corpus::build();
    let fields: Vec<_> = locate_the_preamble_counts(&corpus.payload)
        .into_iter()
        .filter(|(name, _, _)| THE_FIVE.contains(name))
        .collect();
    assert_eq!(
        fields.len(),
        5,
        "the preamble walk found {} of the five lengths, so the layout has \
         moved and this test is aimed at the wrong bytes",
        fields.len()
    );
    assert!(
        decode_header(&corpus.payload).is_ok(),
        "the unforged block must decode, or every assertion below is vacuous"
    );

    // 2^40 elements: far past anything a real block holds, and well inside
    // what `uvarint` accepts, which is the half that matters. Six bytes.
    const FORGED: u64 = 1 << 40;

    for (name, at, len) in fields {
        let mut encoded = Vec::new();
        write_uvarint(&mut encoded, FORGED);
        let mut buf = corpus.payload.clone();
        buf.splice(at..at + len, encoded.iter().copied());
        let split = buf.len() - TRAILER;
        let stamp = fnv1a64(&buf[..split]).to_le_bytes();
        buf[split..].copy_from_slice(&stamp);

        // Both entry points that stop at the preamble, because both build the
        // preamble's vectors and either could regress on its own.
        let (out, largest) = largest_request(|| decode_header(&buf));
        forged_length_was_bounded("decode_header", name, out.is_err(), largest, buf.len());
        let (out, largest) = largest_request(|| verify_block(&buf));
        forged_length_was_bounded("verify_block", name, out.is_err(), largest, buf.len());
    }
}

/// The three counts the preamble-length test leaves out, aimed at the same way.
///
/// `n_events`, a group's `n_rows`, and its `n_vars` (a varint reserved
/// against in `GroupColumns::decode`) are all bounded, and this is the
/// deterministic guard that keeps them so. They are not bounded the same way:
///
/// * A group's `n_rows` is a validity check. The sum of them is what the
///   block itself says it holds, so a forged one is refused outright, by
///   `read_preamble` against `n_events`, and again by `decode_block_filtered`
///   against the `n_live` it counted off the REPEAT bits.
/// * A group's `n_vars` is a validity check too, against the size of the
///   column directory: every variable a group declares is a column, and every
///   column has a directory entry.
/// * `n_events` is a capacity bound and nothing more. A block claiming 2^40
///   events is not corrupt on its face: the count is not checkable against
///   anything in the preamble, and a real block genuinely can hold several
///   events per stored byte, so `decode_header` still answers, and answers
///   `2^40`. What must not happen is an allocation of that size; the decode
///   that goes on to read the rows is where the claim actually fails.
#[test]
fn a_forged_row_count_is_bounded_before_it_is_allocated_against() {
    let corpus = Corpus::build();
    let counts = locate_the_preamble_counts(&corpus.payload);
    for name in ["events", "group rows", "group vars"] {
        let (_, at, len) = *counts
            .iter()
            .find(|(n, _, _)| *n == name)
            .unwrap_or_else(|| panic!("the preamble walk did not find {name}"));
        let mut encoded = Vec::new();
        write_uvarint(&mut encoded, 1 << 40);
        let mut buf = corpus.payload.clone();
        buf.splice(at..at + len, encoded.iter().copied());
        let split = buf.len() - TRAILER;
        let stamp = fnv1a64(&buf[..split]).to_le_bytes();
        buf[split..].copy_from_slice(&stamp);

        for (what, out, largest) in [
            {
                let (out, largest) = largest_request(|| decode_header(&buf));
                ("decode_header", out.is_err(), largest)
            },
            {
                let (out, largest) = largest_request(|| {
                    decode_block(
                        &buf,
                        &corpus.miner,
                        &corpus.stacks,
                        &corpus.keys,
                        &ZDicts::default(),
                        &GlobalDict::default(),
                    )
                });
                ("decode_block", out.is_err(), largest)
            },
        ] {
            assert!(
                largest <= ceiling(buf.len()),
                "{what} on a block claiming 2^40 {name} asked for a single \
                 allocation of {largest} bytes from {} bytes of block",
                buf.len()
            );
            // A forged group count is refused everywhere; a forged event
            // count is only refused where the rows are actually read.
            if name != "events" || what == "decode_block" {
                assert!(
                    out,
                    "{what} accepted a block claiming 2^40 {name}, so the forge \
                     landed somewhere harmless and this proves nothing"
                );
            }
        }
    }
}

/// The two assertions every one of the five forged lengths has to satisfy, so
/// the loop in
/// [`a_forged_length_in_the_preamble_is_bounded_before_it_is_allocated_against`]
/// reads as the two sentences it is making.
fn forged_length_was_bounded(what: &str, name: &str, refused: bool, largest: usize, len: usize) {
    assert!(
        refused,
        "{what} accepted a block claiming 2^40 {name}, so the forge landed \
         somewhere harmless and this proves nothing"
    );
    // A count of 2^40 that is believed asks the allocator for at least 2^40
    // bytes. One bounded by what is left to read it from cannot ask for more
    // than the block.
    assert!(
        largest <= ceiling(len),
        "{what} on a block claiming 2^40 {name} asked for a single allocation \
         of {largest} bytes from {len} bytes of block: the length was believed \
         rather than bounded"
    );
}

/// The five preamble lengths, which is what
/// [`a_forged_length_in_the_preamble_is_bounded_before_it_is_allocated_against`]
/// is aimed at. The walk below records three more; see
/// [`a_forged_row_count_is_bounded_before_it_is_allocated_against`].
const THE_FIVE: [&str; 5] = [
    "severities",
    "templates",
    "groups",
    "attribute signature",
    "columns",
];

/// Walk a sealed block's preamble and say where each of its counts sits,
/// as `(name, offset, encoded length)`.
///
/// A second implementation of a layout `read_preamble` already knows, which is
/// a cost worth naming: the two can drift. What stops that mattering is that
/// drift makes the caller fail, not pass: a walk that loses its place forges
/// into the wrong bytes, the block still parses, and the `out.is_err()`
/// assertion catches it. The alternative is exporting the offsets from the
/// decoder, which would put test scaffolding in the wire format's own module.
fn locate_the_preamble_counts(buf: &[u8]) -> Vec<(&'static str, usize, usize)> {
    /// `GK_TEMPLATE`, which is `pub(super)` and so not nameable here. A group
    /// of this kind carries a rank and a variable count the others do not.
    const GK_TEMPLATE: u8 = 0;

    // Every read below is of a block the encoder just wrote, so a failure here
    // is a walk that has lost its place, not a malformed block.
    let mut r = Reader::new(buf);
    let mut out = Vec::new();

    /// Read a count, remembering where it was and how long its varint is.
    macro_rules! count {
        ($name:literal) => {{
            let at = r.pos();
            let n = r.usize_varint().expect(concat!("preamble walk: ", $name));
            out.push(($name, at, r.pos() - at));
            n
        }};
    }

    // Magic, version, flags, n_events, the timestamp unit, the block's own
    // time range, and the observed-time unit.
    r.take(4).expect(concat!("preamble walk: ", "magic"));
    r.u8().expect(concat!("preamble walk: ", "version"));
    r.u8().expect(concat!("preamble walk: ", "flags"));
    count!("events");
    r.u8().expect(concat!("preamble walk: ", "ts unit"));
    r.uvarint().expect("preamble walk: ts base");
    r.uvarint().expect("preamble walk: ts min");
    r.uvarint().expect("preamble walk: ts max");
    r.u8().expect(concat!("preamble walk: ", "obs unit"));

    let n_sev = count!("severities");
    for _ in 0..n_sev {
        r.svarint().expect(concat!("preamble walk: ", "severity"));
    }
    let n_tpl = count!("templates");
    for _ in 0..n_tpl {
        r.uvarint()
            .expect(concat!("preamble walk: ", "template rank"));
    }
    let n_groups = count!("groups");
    // The signature, row and variable counts are all per group, so only the
    // first group's is recorded for each. Forging a later one means walking
    // past groups whose own counts have not been checked yet, and the first is
    // as good a witness as any.
    let mut sig_recorded = false;
    let mut rows_recorded = false;
    let mut vars_recorded = false;
    for _ in 0..n_groups {
        let gkind = r.u8().expect(concat!("preamble walk: ", "group kind"));
        if gkind == GK_TEMPLATE {
            r.uvarint().expect(concat!("preamble walk: ", "group rank"));
        }
        if rows_recorded {
            r.usize_varint()
                .expect(concat!("preamble walk: ", "group rows"));
        } else {
            rows_recorded = true;
            count!("group rows");
        }
        if gkind == GK_TEMPLATE {
            if vars_recorded {
                r.usize_varint()
                    .expect(concat!("preamble walk: ", "group vars"));
            } else {
                vars_recorded = true;
                count!("group vars");
            }
        }
        let n_sig = if sig_recorded {
            r.usize_varint()
                .expect(concat!("preamble walk: ", "group signature"))
        } else {
            sig_recorded = true;
            count!("attribute signature")
        };
        for _ in 0..n_sig {
            r.uvarint()
                .expect(concat!("preamble walk: ", "signature key"));
        }
    }
    count!("columns");
    out
}

/// The instrument, tested. If this cannot see an over-reservation then
/// everything above passes for no reason, which is worse than not having it.
#[test]
fn the_allocation_watch_sees_the_request_whatever_the_outcome() {
    // macOS grants 2^40 bytes and Linux's default overcommit refuses them.
    // The watch records the request either way, on the request itself, not
    // the outcome. Asked for fallibly, so a refusal comes back as an `Err`
    // instead of aborting the process.
    let mut v = Vec::<u8>::new();
    let (_granted, largest) = largest_request(|| v.try_reserve_exact(1 << 40));
    assert!(
        largest >= 1 << 40,
        "a 2^40 byte reservation was measured as {largest}"
    );
    drop(v);

    // And it stays quiet when nothing large is asked for, or every test here
    // would fail on every real block.
    let (v, largest) = largest_request(|| vec![0u8; 128]);
    assert!(
        largest < 8192,
        "a 128 byte vector was measured as {largest}"
    );
    drop(v);

    // Nothing outside the window is counted.
    let mut outside = Vec::<u8>::new();
    let _granted = outside.try_reserve_exact(1 << 30);
    let ((), largest) = largest_request(|| ());
    assert_eq!(largest, 0);
    drop(outside);
}

/// A trap: nine `0xFF` bytes and a terminator is **not** a large varint.
///
/// `uvarint` refuses a tenth byte above 1 at shift 63, so that pattern fails
/// with `BadVarint` before any length is produced, and a target built on it
/// never reaches the code it is aiming at. A valid large varint is at most
/// nine continuation bytes, which is what `write_uvarint` emits.
#[test]
fn nine_ff_bytes_are_not_a_large_varint() {
    let mut bad = vec![0xFFu8; 9];
    bad.push(0x7F);
    assert!(
        Reader::new(&bad).uvarint().is_err(),
        "nine 0xFF bytes and a terminator parsed as a varint, so the trap is \
         gone and this test no longer says anything"
    );

    // What is forged instead, which has to read back exactly.
    for v in [1u64 << 40, 1 << 32, u64::MAX, u64::MAX >> 1, 0] {
        let mut good = Vec::new();
        write_uvarint(&mut good, v);
        assert!(good.len() <= 10);
        assert_eq!(
            Reader::new(&good).uvarint(),
            Ok(v),
            "the forged varint for {v} does not read back"
        );
    }
}

/// A block the encoder really wrote decodes far inside the ceiling.
///
/// Without this the ceiling could drift down until it fired on real blocks, or
/// up until it fired on nothing, and everything above would go on passing
/// either way. It prints the measured headroom, so a change that eats it shows
/// up in the log before it shows up as a failure.
#[test]
fn an_honest_block_decodes_far_inside_the_ceiling() {
    let corpus = Corpus::build();
    let buf = &corpus.payload;
    let (out, largest) = largest_request(|| {
        decode_block(
            buf,
            &corpus.miner,
            &corpus.stacks,
            &corpus.keys,
            &ZDicts::default(),
            &GlobalDict::default(),
        )
    });
    let decoded = out.expect("the corpus block must decode");
    assert!(decoded.events.len() > 200);
    let ceiling = ceiling(buf.len());
    println!(
        "{} byte block, {} rows: largest single allocation {largest}, ceiling \
         {ceiling} ({}x headroom)",
        buf.len(),
        decoded.events.len(),
        ceiling / largest.max(1),
    );
    assert!(
        largest * 8 < ceiling,
        "an honest decode asked for {largest} against a ceiling of {ceiling}: \
         the ceiling has no headroom left and this file is about to start \
         failing on real blocks"
    );
}

/// The probe keeps a block whose row count it cannot justify, and reserves
/// nothing from it.
///
/// [`block_may_contain`] is the one entry point that takes a row count purely
/// on the block's word: it never reads the REPEAT bits or the kind stream, so
/// it has nothing to check `n_events` against, and it hands that number to
/// `decode_str_column_packed`, which reserves a slot per row and renders a
/// value into each. Without the guard, a forged block that fits in a network
/// packet asks for terabytes, on the walk a `--contains` scan runs over every
/// candidate block in the store.
///
/// It takes two forges that agree with each other: that's needed here as
/// well as in the search, because `read_preamble` refuses a group table that
/// sums past `n_events`, so a forged group row count needs a forged
/// `n_events` beside it. A block with exactly one group is the smallest
/// shape where the two can be made to agree.
///
/// The needle is digits because the shape tests in `column_may_contain` are
/// load-bearing here: a needle of letters is refused by the integer column
/// without a row ever being rendered, and the case tests nothing.
#[test]
fn a_probe_of_a_block_claiming_more_rows_than_it_holds_keeps_the_block() {
    let base = 1_700_000_000_000_000_000u64;
    let mut miner = Miner::default();
    let mut keys = KeyDict::new();
    let mut b = BlockBuilder::new(BlockConfig::default());
    b.intern_resource(b"service.name=api", "api");
    b.intern_scope(b"scope");
    for i in 0..200u64 {
        let e = ev(
            base + i * 1_000_000,
            9,
            &format!("served request {i} alpha"),
        );
        b.push(&e, &mut miner, &mut keys).expect("push");
    }
    let sealed = b
        .seal(&ZDicts::default(), &GlobalDict::default())
        .expect("seal");
    let stacks: BTreeMap<u64, String> = sealed.stacks.iter().cloned().collect();

    let counts = locate_the_preamble_counts(&sealed.payload);
    let mut fields: Vec<_> = counts
        .iter()
        .filter(|(n, _, _)| *n == "events" || *n == "group rows")
        .copied()
        .collect();
    assert_eq!(
        fields.len(),
        2,
        "the preamble walk found {} of the two row counts",
        fields.len()
    );
    // Largest offset first, so rewriting one does not move the other.
    fields.sort_by_key(|(_, at, _)| std::cmp::Reverse(*at));
    let mut buf = sealed.payload.clone();
    for (_, at, len) in fields {
        let mut encoded = Vec::new();
        write_uvarint(&mut encoded, 1 << 40);
        buf.splice(at..at + len, encoded.iter().copied());
    }
    let split = buf.len() - TRAILER;
    let stamp = fnv1a64(&buf[..split]).to_le_bytes();
    buf[split..].copy_from_slice(&stamp);

    let (out, largest) = largest_request(|| {
        block_may_contain(
            &buf,
            "97531",
            &miner,
            &stacks,
            &ZDicts::default(),
            &GlobalDict::default(),
        )
    });
    assert!(
        largest <= ceiling(buf.len()),
        "block_may_contain on a block claiming 2^40 rows asked for a single \
         allocation of {largest} bytes from {} bytes of block",
        buf.len()
    );
    assert_eq!(
        out,
        Ok(true),
        "a block whose row count cannot be justified must be kept, not ruled out"
    );
}
