//! The golden block: version-5 bytes frozen on disk, read by today's reader.
//!
//! Every other test in this crate encodes and decodes with the same build, so
//! a format change that's internally consistent passes all of them while
//! still orphaning every block already written. This test reads bytes it did
//! not just produce: `tests/golden/block-v5.txt`, encoded once and committed.
//! If today's reader can't turn it back into the events [`golden_events`]
//! describes, the on-disk format has moved and stored data is unreadable.
//!
//! The fixture also carries the side tables a block cannot carry itself:
//! template text, dynamic attribute key ids and stack frame blocks (SPEC.md
//! §7). Freezing them here keeps this test about the block format only;
//! re-deriving them from today's miner would make a harmless tokenizer change
//! look like a format change.
//!
//! Regenerate only when orphaning every stored block is the intent, after
//! reading the fixture's own header:
//!
//! ```text
//! UPDATE_GOLDEN=1 cargo test -p logpress-codec --test golden_block
//! ```

use logpress_codec::block::{decode_block, BlockBuilder, BlockConfig, TemplateSource, ZDicts};
use logpress_codec::column::{GlobalDict, NoGlobal};
use logpress_codec::drain::Miner;
use logpress_codec::event::{AttrValue, Body, Event};
use logpress_codec::keys::KeyDict;
use logpress_codec::{BLOCK_MAGIC, FORMAT_VERSION};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const FIXTURE: &str = "tests/golden/block-v5.txt";

/// Epoch nanoseconds the fixture starts at, 2025-01-01T00:00:00Z. A fixed base
/// keeps the delta-of-delta timestamp stream identical every regeneration.
const T0: u64 = 1_735_689_600_000_000_000;

/// Resource submessages, with the service name templates are scoped by.
///
/// A resource is opaque bytes to the codec: it stores and returns them and
/// never parses one (SPEC.md §4.8), so short readable placeholders carry
/// exactly as much of the format as real OTLP protobuf would.
const RESOURCES: [(&[u8], &str); 2] = [
    (b"resource:checkout", "checkout"),
    (b"resource:billing", "billing"),
];

/// Instrumentation scope submessages, opaque for the same reason.
const SCOPES: [&[u8]; 2] = [b"scope:otel.sdk", b"scope:app.http"];

/// The trace every line of the fixture's one checkout request carries.
const TRACE_REQUEST: [u8; 16] = [
    0x4b, 0xf9, 0x2f, 0x35, 0x77, 0xb3, 0x4d, 0xa6, 0xa3, 0xce, 0x92, 0x9d, 0x0e, 0x0e, 0x47, 0x36,
];

/// A second trace, on the rows that fail.
const TRACE_FAILURE: [u8; 16] = [
    0x8c, 0x1a, 0x00, 0xff, 0x42, 0x42, 0x11, 0x9e, 0x00, 0x00, 0x7d, 0x03, 0xb1, 0xc0, 0xde, 0x01,
];

/// Contexts the block declares, in declaration order.
///
/// A context is a set of attributes shared by a group of events, stored once
/// and referenced per event (SPEC.md §4.10). Two of them, so the context
/// reference stream holds more than one run and the context table more than
/// one entry.
fn golden_contexts() -> Vec<Vec<(&'static str, AttrValue)>> {
    vec![
        vec![
            ("session.id", AttrValue::Str("s-8f21c4".into())),
            ("app.tenant", AttrValue::Str("acme".into())),
        ],
        vec![("app.tenant", AttrValue::Str("globex".into()))],
    ]
}

/// The events the committed block was built from, in arrival order.
///
/// Chosen for coverage, not realism: a golden block that exercises three
/// column roles proves almost nothing. Each section below names what it puts
/// in the block. What it does not cover is listed on
/// [`golden_block_decodes_to_the_events_it_was_written_from`].
fn golden_events() -> Vec<Event> {
    let mut out = Vec::new();

    // Ten lines of one checkout request. One template with three variables of
    // different shapes, one context, one trace id shared by every line and a
    // span id per line, and a two-key attribute set that one row breaks, so
    // the irregular bitmap and the attribute exception stream both appear.
    for i in 0..10u64 {
        let status = if i == 8 { 503 } else { 200 };
        let mut e = text_event(
            10 + i * 3,
            9,
            "INFO",
            &format!(
                "handled GET /api/orders/{} with status {status} in {}ms",
                4100 + i,
                7 + i * 2
            ),
        );
        e.resource = 0;
        e.scope = 1;
        e.context = Some(0);
        e.trace_id = Some(TRACE_REQUEST);
        e.span_id = Some(span_id(i as u8));
        e.attributes = vec![
            ("http.request.method".into(), AttrValue::Str("GET".into())),
            (
                "http.response.status_code".into(),
                AttrValue::Int(status as i64),
            ),
        ];
        if i == 5 {
            e.attributes
                .push(("app.retry".into(), AttrValue::Bool(true)));
        }
        out.push(e);
    }

    // Five byte-identical probes in a row: the first is stored, the rest are
    // one REPEAT bit and a timestamp each. Their template has no variables at
    // all; it is earned by the repeats, not by a stored row.
    for i in 0..5u64 {
        let mut e = text_event(45 + i * 10, 9, "INFO", "health check probe succeeded");
        e.resource = 0;
        out.push(e);
    }

    // Six billing lines: a second resource, typed variables the column
    // selector can recognise, and the only rows carrying dropped-attribute
    // counts or record flags.
    for i in 0..6u64 {
        let mut e = text_event(
            100 + i * 7,
            13,
            "WARN",
            &format!(
                "sync from 10.0.0.{} for account {} took {}ms",
                20 + i,
                account_uuid(i),
                140 + i * 5
            ),
        );
        e.resource = 1;
        e.scope = 0;
        e.dropped_attributes_count = if i == 2 { 3 } else { 0 };
        e.flags = if i == 4 { 1 } else { 0 };
        out.push(e);
    }

    // Three failures whose bodies carry a stack trace. The frames are split
    // from the header, hashed and stored once in the side table; two rows
    // share a frame block and the third has its own. Between them these rows
    // cover the trace/span presence pairs the request lines above do not:
    // trace with no span, and span with no trace.
    for i in 0..3u64 {
        let frames = if i == 2 { QUEUE_FRAMES } else { CHARGE_FRAMES };
        let mut e = text_event(
            160 + i * 11,
            17,
            "ERROR",
            &format!("checkout failed for order {}\n{frames}", 4100 + i),
        );
        e.resource = 1;
        e.scope = 1;
        e.trace_id = if i == 1 { None } else { Some(TRACE_FAILURE) };
        e.span_id = if i == 0 {
            None
        } else {
            Some(span_id(0x40 + i as u8))
        };
        out.push(e);
    }

    // Two lines too short to be worth a template. They go to the raw overflow
    // channel and form a group of their own.
    for (i, body) in ["boom", "disk full"].into_iter().enumerate() {
        let mut e = text_event(200 + i as u64 * 4, 21, "FATAL", body);
        e.resource = 0;
        out.push(e);
    }

    // Two events whose body is not text at all, carried as the opaque bytes
    // the codec was handed. A third group kind.
    for i in 0..2u64 {
        let mut e = text_event(210 + i * 6, 5, "DEBUG", "");
        e.body = Body::Other(vec![0x12, 0x04, 0x08, i as u8, 0x10, 0x2a]);
        e.resource = 0;
        out.push(e);
    }

    // Three audit lines carrying one attribute of every value kind the model
    // has, so each tagged-value branch reaches disk, plus one key whose kind
    // changes from row to row and so cannot share a column type with itself.
    for i in 0..3u64 {
        let mut e = text_event(
            230 + i * 9,
            2,
            "TRACE",
            &format!("audit record written to shard {} for tenant acme", 3 + i),
        );
        e.resource = 0;
        e.scope = 1;
        e.attributes = vec![
            ("audit.actor".into(), AttrValue::Str("svc-checkout".into())),
            ("audit.revision".into(), AttrValue::Int(-4096 - i as i64)),
            ("audit.latency".into(), AttrValue::Double(0.125 * i as f64)),
            ("audit.replayed".into(), AttrValue::Bool(i == 1)),
            (
                "audit.digest".into(),
                AttrValue::Bytes(vec![0xde, 0xad, i as u8]),
            ),
            (
                "audit.raw".into(),
                AttrValue::Other(vec![0x0a, 0x03, 0x61, 0x2e, 0x62]),
            ),
            ("audit.detail".into(), mixed_detail(i)),
        ];
        out.push(e);
    }

    // Eight job summaries. Every value on the line is a different shape, and
    // the eight rows are what give the column selector enough to work with:
    // between them these columns reach the integer, decimal, UUID, hex,
    // boolean, constant and dictionary encodings that nothing above does.
    // Synthetic: a real line rarely carries all seven at once.
    for i in 0..8usize {
        let mut e = text_event(
            300 + i as u64 * 5,
            9,
            "INFO",
            &format!(
                "job {} on {} finished ok {} checksum {} cost {} budget 5s trace {}",
                JOB_OFFSETS[i],
                JOB_HOSTS[i % JOB_HOSTS.len()],
                i % 2 == 0,
                JOB_CHECKSUMS[i],
                JOB_COSTS[i],
                JOB_IDS[i],
            ),
        );
        e.resource = 1;
        e.scope = 0;
        out.push(e);
    }

    // Six queue lines under three severities. The miner scopes templates by
    // service and severity, so these are three templates of two rows each.
    // They also push the block past seven distinct severities, forcing
    // severity codes out of the three-bit stream and into the escape column,
    // and they are the only rows citing the second context.
    //
    // They arrive after the job lines above but are timestamped before them,
    // so the block is not in timestamp order. OTLP permits that, and it is
    // the only thing here that puts a negative delta in the timestamp stream.
    for (i, sev) in [1, 1, 10, 10, 18, 18].into_iter().enumerate() {
        let i = i as u64;
        let mut e = text_event(
            250 + i * 6,
            sev,
            "",
            &format!("queue depth {} for topic orders-{}", 12 + i, i % 2),
        );
        e.resource = 1;
        e.scope = 1;
        e.context = Some(1);
        out.push(e);
    }

    out
}

/// One attribute key whose value kind changes from row to row.
fn mixed_detail(i: u64) -> AttrValue {
    match i {
        0 => AttrValue::Str("cold start".into()),
        1 => AttrValue::Int(7),
        _ => AttrValue::Bool(false),
    }
}

/// Offsets from two partitions, one near zero and one deep into a long-lived
/// topic. The span between them is far too wide to bit-pack, while successive
/// rows are one apart: the shape that makes successive differences the
/// smallest way to store the column.
const JOB_OFFSETS: [u64; 8] = [
    17,
    18,
    19,
    20,
    900_000_000_001,
    900_000_000_002,
    900_000_000_003,
    900_000_000_004,
];

/// Three hosts over eight rows, never twice in a row: too repetitive to store
/// inline, too interleaved to run-length encode.
const JOB_HOSTS: [&str; 3] = [
    "cache-node-alpha.internal",
    "cache-node-beta.internal",
    "cache-node-gamma.internal",
];

/// Job ids sharing no leading byte. With a common prefix front coding wins and
/// the UUID encoding is never reached.
const JOB_IDS: [&str; 8] = [
    "0f8b4a1c-2d3e-4f50-8a91-b2c3d4e5f601",
    "1c7d2e90-3b4a-4d61-9e02-c3d4e5f60712",
    "2a6e3f81-4c5b-4e72-af13-d4e5f6071823",
    "3b5f4072-5d6c-4f83-b024-e5f607182934",
    "4c604163-6e7d-4094-8135-f60718293a45",
    "5d715254-7f8e-41a5-9246-071829304b56",
    "6e826345-809f-42b6-a357-1829304b5c67",
    "7f937436-91a0-43c7-b468-29304b5c6d78",
];

/// Lowercase hex of uniform length, which halves to raw bytes exactly.
const JOB_CHECKSUMS: [&str; 8] = [
    "9f2b7c14a05e3d8611c4f7092ba63e51",
    "3d81c05fae274b6390d2183c7f4a5e60",
    "c47e1902bd583a6f712c9d04e8b35f71",
    "58a3d61ef092c74b8301ae52d9f6b482",
    "e10f7b249c635ad8f4021b73586ce9a3",
    "72c58e13d0a469bf25738c04e1fa6b95",
    "0b4d926af7315ce8419d02b6738fa5c4",
    "a6e0398d24bf17c5093e5a71c82df4b6",
];

/// One decimal scale across the column: a column that mixed "3.1" and "3.10"
/// could not reproduce both from a single scale byte and would fall back to
/// text.
const JOB_COSTS: [&str; 8] = [
    "1.25", "1.62", "1.99", "2.36", "2.73", "3.10", "3.47", "3.84",
];

const CHARGE_FRAMES: &str =
    "  at billing.charge(charge.go:88)\n  at billing.run(run.go:12)\n  at main.main(main.go:31)";

const QUEUE_FRAMES: &str = "  at queue.drain(queue.go:204)\n  at main.main(main.go:31)";

/// An event with everything the fixture does not vary already set.
///
/// The observed time runs a quarter of a millisecond behind the record time,
/// so the observed-time stream holds a real delta, not a column of zeroes.
fn text_event(offset_ms: u64, severity: i32, severity_text: &str, body: &str) -> Event {
    let ts = T0 + offset_ms * 1_000_000;
    Event {
        time_unix_nano: ts,
        observed_time_unix_nano: ts + 250_000,
        severity_number: severity,
        severity_text: severity_text.into(),
        body: Body::Text(body.into()),
        ..Default::default()
    }
}

fn span_id(n: u8) -> [u8; 8] {
    [0x9a, 0x2c, 0x00, 0x71, 0xe4, 0x00, 0x00, n]
}

fn account_uuid(i: u64) -> String {
    format!("3f2504e0-4f89-11d3-9a0c-0305e82c{:04x}", 0x3a00 + i)
}

/// The committed artefact: a block, and the side tables it needs to be read.
struct Golden {
    /// The version and magic the fixture states in plain text, kept beside the
    /// bytes so a version move is one readable line of a diff.
    declared_version: u8,
    declared_magic: String,
    declared_events: usize,
    block: Vec<u8>,
    /// Global template id to template text, for the ids this block cites.
    templates: BTreeMap<u32, String>,
    /// Dynamic attribute keys, as the store would persist them. Semantic
    /// convention keys are absent: they are positions in a table both ends
    /// compile in (SPEC.md §7.4).
    keys: Vec<(String, u32)>,
    /// Stack frame blocks by hash, as the store's side table holds them.
    stacks: BTreeMap<u64, String>,
}

/// The fixture's template table, standing in for the store's `templates` rows.
struct FixtureTemplates(BTreeMap<u32, String>);

impl TemplateSource for FixtureTemplates {
    fn text(&self, id: u32) -> Option<&str> {
        self.0.get(&id).map(String::as_str)
    }
}

fn fixture_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(FIXTURE)
}

/// Seal the documented input into a block, with the side tables it needs.
fn encode_golden() -> Golden {
    let mut miner = Miner::default();
    let mut keys = KeyDict::new();
    let mut builder = BlockBuilder::new(BlockConfig::default());

    for (bytes, service) in RESOURCES {
        builder.intern_resource(bytes, service);
    }
    for bytes in SCOPES {
        builder.intern_scope(bytes);
    }
    for (i, ctx) in golden_contexts().iter().enumerate() {
        let attrs: Vec<(u32, AttrValue)> =
            ctx.iter().map(|(k, v)| (keys.id(k), v.clone())).collect();
        assert_eq!(builder.intern_context(&attrs), i as u32);
    }

    for e in &golden_events() {
        builder.push(e, &mut miner, &mut keys).expect("push");
    }
    let sealed = builder
        .seal(&ZDicts::default(), &GlobalDict::default())
        .expect("seal");
    assert!(
        sealed.global_refs.is_empty(),
        "the fixture must be readable without a database-wide dictionary"
    );

    Golden {
        declared_version: sealed.payload[BLOCK_MAGIC.len()],
        declared_magic: String::from_utf8(sealed.payload[..BLOCK_MAGIC.len()].to_vec())
            .expect("magic is ASCII"),
        declared_events: sealed.n_events as usize,
        templates: sealed
            .template_ids
            .iter()
            .map(|&id| {
                let text = miner.template(id).expect("cited template").text.clone();
                (id, text)
            })
            .collect(),
        keys: keys.dynamic().map(|(id, n)| (n.to_string(), id)).collect(),
        stacks: sealed.stacks.iter().cloned().collect(),
        block: sealed.payload,
    }
}

/// Read the committed fixture, regenerating it first when `UPDATE_GOLDEN` is
/// set in the environment.
fn load_fixture() -> Golden {
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        write_fixture(&encode_golden());
    }
    let raw = std::fs::read_to_string(fixture_path())
        .unwrap_or_else(|e| panic!("no golden fixture at {}: {e}", FIXTURE));
    parse_fixture(&raw)
}

const PREAMBLE: &str = "\
# A logpress block, written once and frozen. Do not edit by hand.
#
# This is the only place in the repository where block bytes outlive the build
# that produced them. `crates/codec/tests/golden_block.rs` decodes these bytes
# and asserts the events come back exactly, which is the one check that can
# tell a harmless refactor from a format change that orphans every store on
# disk. Every other test encodes and decodes with the same build and cannot.
#
# Regenerating this file makes a failing golden test pass and silently accepts
# whatever the format has become. That is the right thing to do only when
# every block already written is meant to become unreadable. It is not a way
# to fix a red test.
#
# The side tables below are what a store keeps beside its blocks (SPEC.md §7):
# a block cites template ids, attribute key ids and stack hashes, and cannot
# resolve any of them on its own.
#
# Regenerate with:
#   UPDATE_GOLDEN=1 cargo test -p logpress-codec --test golden_block
#
";

fn write_fixture(g: &Golden) {
    let mut s = String::from(PREAMBLE);
    s.push_str(&format!("version {}\n", g.declared_version));
    s.push_str(&format!("magic {}\n", g.declared_magic));
    s.push_str(&format!("events {}\n", g.declared_events));
    s.push_str(&format!("payload_bytes {}\n", g.block.len()));

    s.push_str("\n[templates]\n");
    for (id, text) in &g.templates {
        s.push_str(&format!("{id} {}\n", escape(text)));
    }
    s.push_str("\n[keys]\n");
    for (name, id) in &g.keys {
        s.push_str(&format!("{id} {name}\n"));
    }
    s.push_str("\n[stacks]\n");
    for (hash, frames) in &g.stacks {
        s.push_str(&format!("{hash:016x} {}\n", escape(frames)));
    }
    s.push_str("\n[block]\n");
    for line in g.block.chunks(32) {
        let hex: Vec<String> = line.iter().map(|b| format!("{b:02x}")).collect();
        s.push_str(&hex.join(" "));
        s.push('\n');
    }

    // Rename instead of truncate-and-write: tests run in parallel, and a
    // reader must see one whole fixture or the other, never half of each.
    // Both tests can regenerate, so the temp name carries both the process id
    // and the thread id, keeping two threads from racing on one temp file.
    let path = fixture_path();
    let tmp = path.with_extension(format!(
        "tmp{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir_all(path.parent().expect("fixture has a directory")).expect("mkdir");
    std::fs::write(&tmp, &s).expect("write fixture");
    std::fs::rename(&tmp, &path).expect("install fixture");
}

fn parse_fixture(raw: &str) -> Golden {
    let mut header: BTreeMap<&str, &str> = BTreeMap::new();
    let mut templates = BTreeMap::new();
    let mut keys = Vec::new();
    let mut stacks = BTreeMap::new();
    let mut block = Vec::new();
    let mut section = "";

    for line in raw.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            section = name;
            continue;
        }
        let (first, rest) = line.split_once(' ').unwrap_or((line, ""));
        match section {
            "" => {
                header.insert(first, rest);
            }
            "templates" => {
                templates.insert(parse_u32(first), unescape(rest));
            }
            "keys" => {
                keys.push((rest.to_string(), parse_u32(first)));
            }
            "stacks" => {
                let hash = u64::from_str_radix(first, 16).expect("stack hash is hex");
                stacks.insert(hash, unescape(rest));
            }
            "block" => {
                for byte in line.split(' ') {
                    block.push(u8::from_str_radix(byte, 16).expect("block byte is hex"));
                }
            }
            other => panic!("unknown section [{other}] in the golden fixture"),
        }
    }

    let declared_bytes: usize = header
        .get("payload_bytes")
        .expect("fixture states payload_bytes")
        .parse()
        .expect("payload_bytes is a number");
    assert_eq!(
        block.len(),
        declared_bytes,
        "the fixture states {declared_bytes} payload bytes and holds {}; it has been edited by \
         hand or truncated",
        block.len()
    );

    Golden {
        declared_version: parse_u32(header.get("version").expect("fixture states a version")) as u8,
        declared_magic: header
            .get("magic")
            .expect("fixture states a magic")
            .to_string(),
        declared_events: header
            .get("events")
            .expect("fixture states an event count")
            .parse()
            .expect("events is a number"),
        block,
        templates,
        keys,
        stacks,
    }
}

fn parse_u32(s: &str) -> u32 {
    s.parse()
        .unwrap_or_else(|_| panic!("expected a number, got {s:?}"))
}

/// Template text and stack frames hold newlines and tabs; the fixture is one
/// record per line.
fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ => out.push(c),
        }
    }
    out
}

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some('\\') => out.push('\\'),
            other => panic!("bad escape {other:?} in the golden fixture"),
        }
    }
    out
}

/// The contract: bytes frozen today, read by today's reader, giving back
/// exactly the events they were written from.
///
/// Covers every column role and group kind the format defines, all fourteen
/// string and all seven attribute column encodings, nine templates across
/// two services and nine severities, repeat elision, an overflow group, a
/// non-text body group, split stack traces, all four trace/span presence
/// combinations, out-of-order rows, two contexts, two resources, two scopes,
/// and an irregular attribute row.
///
/// Does not cover the trained-dictionary column codec (SPEC.md §7.5) or
/// database-wide dictionary references (§6.5), nor anything that only shows
/// up at a row count too large to read in a diff. This fixture is a floor,
/// not a ceiling.
#[test]
fn golden_block_decodes_to_the_events_it_was_written_from() {
    let g = load_fixture();
    let want = golden_events();

    let templates = FixtureTemplates(g.templates);
    let keys = KeyDict::restore(g.keys);
    let decoded = decode_block(
        &g.block,
        &templates,
        &g.stacks,
        &keys,
        &ZDicts::default(),
        &NoGlobal,
    )
    .unwrap_or_else(|e| {
        panic!(
            "today's reader cannot decode the committed version-{} block: {e}\n\
             \n\
             Every block in every store on disk was written by this encoder. If this build \
             cannot read the one committed here, it cannot read those either. Find the format \
             change and either revert it or bump FORMAT_VERSION and give stored blocks a \
             migration; regenerating {FIXTURE} only hides it.",
            g.declared_version
        )
    });

    assert_eq!(
        decoded.events.len(),
        g.declared_events,
        "the fixture holds {} events and decoded to {}",
        g.declared_events,
        decoded.events.len()
    );
    assert_eq!(
        decoded.events.len(),
        want.len(),
        "the committed block and golden_events have drifted apart: regenerate the fixture if \
         the input was meant to change"
    );

    for (i, (got, want)) in decoded.events.iter().zip(&want).enumerate() {
        assert_eq!(
            got, want,
            "event {i} came back changed from the committed block: stored data no longer \
             decodes to what was stored"
        );
    }

    let resources: Vec<Vec<u8>> = RESOURCES.iter().map(|(b, _)| b.to_vec()).collect();
    assert_eq!(decoded.resources, resources, "resource table changed");
    let scopes: Vec<Vec<u8>> = SCOPES.iter().map(|b| b.to_vec()).collect();
    assert_eq!(decoded.scopes, scopes, "scope table changed");

    let named: Vec<Vec<(&str, AttrValue)>> = decoded
        .contexts
        .iter()
        .map(|ctx| {
            ctx.iter()
                .map(|(id, v)| (keys.name(*id).expect("context key resolves"), v.clone()))
                .collect()
        })
        .collect();
    assert_eq!(named, golden_contexts(), "context table changed");

    assert!(
        !decoded.times_sorted,
        "the fixture holds rows that arrive out of timestamp order on purpose; a block that \
         reports itself sorted is no longer covering the negative-delta path"
    );
}

/// The tripwire. It fails the moment the format version or the magic moves,
/// and says what that means before anyone reaches for the regenerate flag.
#[test]
fn golden_block_pins_the_magic_and_the_format_version() {
    let g = load_fixture();

    assert_eq!(
        &g.block[..BLOCK_MAGIC.len()],
        &BLOCK_MAGIC,
        "the committed block does not start with {:?}. The magic has never moved across a \
         format revision, so this is either a corrupted fixture or a change no reader of any \
         existing store expects.",
        std::str::from_utf8(&BLOCK_MAGIC).expect("magic is ASCII")
    );
    assert_eq!(
        g.declared_magic.as_bytes(),
        &BLOCK_MAGIC,
        "the fixture's header and its bytes disagree about the magic"
    );

    let stored = g.block[BLOCK_MAGIC.len()];
    assert_eq!(
        stored, g.declared_version,
        "the fixture's header says version {} and its bytes say {stored}",
        g.declared_version
    );
    assert_eq!(
        stored, FORMAT_VERSION,
        "\n\
         The committed golden block is format version {stored}. This build writes and reads \
         version {FORMAT_VERSION}.\n\
         \n\
         Every block already stored on disk is version {stored} as well, and this build can no \
         longer read any of them: the block payload has no forward or backward compatibility \
         (SPEC.md §1.3).\n\
         \n\
         Regenerating {FIXTURE} makes this test pass and changes nothing about that. Do it only \
         if orphaning every existing store is the intent, and only together with a migration, \
         a SPEC.md version-history row, and a note in the version history on FORMAT_VERSION in \
         crates/codec/src/lib.rs. Otherwise the version byte moved by accident: put it back."
    );
}
