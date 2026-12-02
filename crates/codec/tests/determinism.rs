//! Ingest is byte-deterministic, and this file checks it.
//!
//! Every other test in this crate encodes and decodes inside one process, so
//! an encoder that handed out different but self-consistent template ids on
//! each run, or wrote its columns in a different order, would pass all of
//! them. These two tests fail for different reasons.
//!
//! [`the_same_records_encode_to_the_same_bytes`] compares four runs of the same
//! pipeline against each other and needs no fixture, so it keeps working while
//! the encoder is being changed. It catches state that survives between runs or
//! leaks between pipelines: a `static`, a hash order that reaches the output, a
//! result that depends on the order the work was scheduled in.
//!
//! [`the_committed_ids_and_layout_still_hold`] compares one run against text
//! committed to the repository. It catches what the first cannot: a change that
//! is perfectly repeatable on any schedule and still renumbers templates,
//! reorders columns, or moves a byte.
//!
//! The corpus is the four vendored Loghub samples concatenated in a fixed
//! order under one service name, so all four families share a single
//! `(service, severity)` scope in the miner: many clusters under one leaf and
//! a long tail of templates with equal counts, the case where a tie-break
//! decides the layout.

use logpress_codec::block::{
    decode_header, BlockBuilder, BlockConfig, SealedBlock, ZDicts, ROLE_OVERFLOW,
};
use logpress_codec::column::GlobalDict;
use logpress_codec::drain::Miner;
use logpress_codec::event::{Body, Event};
use logpress_codec::hash::fnv1a64;
use logpress_codec::keys::KeyDict;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const FIXTURE: &str = "tests/golden/ingest-ids.txt";

/// The vendored samples, in the order they are concatenated.
const DATASETS: [&str; 4] = ["Apache_2k", "HDFS_2k", "OpenSSH_2k", "Spark_2k"];

/// One service for all four families, so they contend for one Drain tree.
const SERVICE: &str = "loghub";

/// One severity, for the same reason: the miner scopes by `(service, severity)`.
const SEVERITY: i32 = 9;

/// Opaque scope submessage. The codec stores it and never parses one.
const SCOPE: &[u8] = b"logpress/determinism";

/// Events per block. 512 over 8,000 records is 16 blocks, which is enough for
/// the fixture to pin a layout that varies from block to block.
const MAX_EVENTS: usize = 512;

/// Epoch nanoseconds the corpus starts at, 2025-01-01T00:00:00Z, and the step
/// between records. Fixed instead of `SystemTime::now()`, so a run is
/// reproducible.
const T0: u64 = 1_735_689_600_000_000_000;
const TS_STEP: u64 = 1_000_000;

/// One encoder and every table it owns: a fresh `Miner`, `KeyDict`,
/// `BlockBuilder` and `GlobalDict`, sharing nothing with any other pipeline.
///
/// Records go in one at a time, not as a batch, so two of these can be
/// advanced in lockstep: that's what makes shared state visible.
struct Pipeline {
    miner: Miner,
    keys: KeyDict,
    builder: BlockBuilder,
    global: GlobalDict,
    dicts: ZDicts,
    resource: Vec<u8>,
    res: u32,
    scope: u32,
    ts: u64,
    sealed: Vec<SealedBlock>,
}

impl Pipeline {
    fn new() -> Self {
        let mut builder = BlockBuilder::new(BlockConfig {
            max_events: MAX_EVENTS,
            ..BlockConfig::default()
        });
        let resource = format!("service.name={SERVICE}").into_bytes();
        let res = builder.intern_resource(&resource, SERVICE);
        let scope = builder.intern_scope(SCOPE);
        Pipeline {
            miner: Miner::default(),
            keys: KeyDict::new(),
            builder,
            global: GlobalDict::default(),
            dicts: ZDicts::default(),
            resource,
            res,
            scope,
            ts: T0,
            sealed: Vec::new(),
        }
    }

    fn push(&mut self, record: &str) {
        self.ts += TS_STEP;
        let ev = Event {
            time_unix_nano: self.ts,
            observed_time_unix_nano: self.ts,
            severity_number: SEVERITY,
            body: Body::Text(record.to_string()),
            resource: self.res,
            scope: self.scope,
            ..Default::default()
        };
        self.builder
            .push(&ev, &mut self.miner, &mut self.keys)
            .expect("push");
        if self.builder.is_full() {
            self.seal();
        }
    }

    /// Seal the open block and reopen. Sealing clears the block-local tables,
    /// so the resource and scope must be interned again before the next
    /// push.
    fn seal(&mut self) {
        let block = self.builder.seal(&self.dicts, &self.global).expect("seal");
        self.sealed.push(block);
        self.res = self.builder.intern_resource(&self.resource, SERVICE);
        self.scope = self.builder.intern_scope(SCOPE);
    }

    fn finish(mut self) -> Run {
        if !self.builder.is_empty() {
            self.seal();
        }
        Run {
            templates: self
                .miner
                .templates()
                .iter()
                .map(|t| {
                    let mut flags = String::new();
                    flags.push(if t.superseded { 's' } else { '-' });
                    flags.push(if t.overflow { 'o' } else { '-' });
                    flags.push(if t.authored { 'a' } else { '-' });
                    (t.id, flags, t.text.clone())
                })
                .collect(),
            keys: self
                .keys
                .dynamic()
                .map(|(id, name)| (id, name.to_string()))
                .collect(),
            blocks: self.sealed,
        }
    }
}

/// What one pass over the corpus produced.
struct Run {
    /// `(id, flags, text)` per template, in id order.
    templates: Vec<(u32, String, String)>,
    /// `(id, name)` per dynamic attribute key, in id order.
    keys: Vec<(u32, String)>,
    blocks: Vec<SealedBlock>,
}

/// Sealed payloads in order, from a pipeline that shares nothing.
fn encode(records: &[&str]) -> Vec<Vec<u8>> {
    run(records).blocks.into_iter().map(|b| b.payload).collect()
}

fn run(records: &[&str]) -> Run {
    let mut p = Pipeline::new();
    for r in records {
        p.push(r);
    }
    p.finish()
}

/// Two pipelines advanced one record at a time, alternating.
///
/// Both are fed the same records in the same order; only the interleaving
/// differs. Anything shared between them (a `static`, a process-wide cache,
/// a counter that outlives a `Miner`) reaches one output and not the other.
fn encode_interleaved(records: &[&str]) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
    let mut a = Pipeline::new();
    let mut b = Pipeline::new();
    for r in records {
        a.push(r);
        b.push(r);
    }
    let (a, b) = (a.finish(), b.finish());
    (
        a.blocks.into_iter().map(|x| x.payload).collect(),
        b.blocks.into_iter().map(|x| x.payload).collect(),
    )
}

fn data_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data")
}

fn fixture_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(FIXTURE)
}

/// Split keeping every byte: `str::lines` would eat a trailing `\r`. Two of
/// the four samples end without a newline, so the trailing empty field is
/// dropped, not assumed absent.
fn split_lines(raw: &str) -> Vec<String> {
    let mut v: Vec<&str> = raw.split('\n').collect();
    if v.last() == Some(&"") {
        v.pop();
    }
    v.into_iter().map(str::to_string).collect()
}

fn corpus() -> Vec<String> {
    let mut out = Vec::new();
    for ds in DATASETS {
        let path = data_dir().join(format!("{ds}.log"));
        let raw = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("missing vendored dataset {}: {e}", path.display()));
        out.extend(split_lines(&raw));
    }
    out
}

#[test]
fn the_same_records_encode_to_the_same_bytes() {
    let owned = corpus();
    let records: Vec<&str> = owned.iter().map(String::as_str).collect();

    let first = encode(&records);
    assert!(
        first.len() >= 3,
        "the corpus produced {} blocks; one block cannot show a per-block difference",
        first.len()
    );

    compare("serial, twice", &first, &encode(&records));

    let (a, b) = encode_interleaved(&records);
    compare("interleaved, pipeline A", &first, &a);
    compare("interleaved, pipeline B", &first, &b);

    let moved = owned.clone();
    let threaded = std::thread::spawn(move || {
        let records: Vec<&str> = moved.iter().map(String::as_str).collect();
        encode(&records)
    })
    .join()
    .expect("the encoding thread panicked");
    compare("spawned thread", &first, &threaded);
}

/// Compare two runs and say precisely where they parted.
///
/// `assert_eq!` over 50 KB of compressed bytes prints two walls of numbers and
/// tells the reader nothing, so this reports the run, the block, the first
/// differing offset, the two bytes there and both block lengths.
fn compare(run: &str, want: &[Vec<u8>], got: &[Vec<u8>]) {
    assert_eq!(
        want.len(),
        got.len(),
        "{run}: {} blocks against {}",
        want.len(),
        got.len()
    );
    for (i, (a, b)) in want.iter().zip(got).enumerate() {
        if a == b {
            continue;
        }
        match a.iter().zip(b.iter()).position(|(x, y)| x != y) {
            Some(at) => panic!(
                "{run}: block {i} differs at byte {at}: {:#04x} against {:#04x} \
                 (block lengths {} and {})",
                a[at],
                b[at],
                a.len(),
                b.len()
            ),
            None => panic!(
                "{run}: block {i} is a prefix of the other (block lengths {} and {})",
                a.len(),
                b.len()
            ),
        }
    }
}

#[test]
fn the_committed_ids_and_layout_still_hold() {
    let owned = corpus();
    let records: Vec<&str> = owned.iter().map(String::as_str).collect();
    let r = run(&records);

    assert_coverage(&r);

    let fresh = render_sections(&r);
    if update_requested() {
        write_fixture(&merge(&read_fixture().unwrap_or_default(), &fresh));
    }
    let committed = read_fixture().unwrap_or_else(|| {
        panic!(
            "no determinism fixture at {}\n\n{}",
            fixture_path().display(),
            REGENERATE
        )
    });

    let (want, got) = (render(&committed), render(&fresh));
    if want == got {
        return;
    }
    let wl: Vec<&str> = want.lines().collect();
    let gl: Vec<&str> = got.lines().collect();
    let at = wl
        .iter()
        .zip(&gl)
        .position(|(a, b)| a != b)
        .unwrap_or(wl.len().min(gl.len()));
    panic!(
        "the committed ingest identities have moved, at fixture line {at}\n  \
         committed: {:?}\n  this run:  {:?}\n\n{}",
        wl.get(at),
        gl.get(at),
        REGENERATE,
    );
}

/// What the fixture is only worth committing if the corpus actually
/// produces.
///
/// Asserted, not assumed: a corpus with no ties makes the tie-break bite
/// nothing, and a corpus with one block makes the layout section a single
/// line.
fn assert_coverage(r: &Run) {
    assert!(
        r.blocks.len() >= 3,
        "coverage: {} blocks, want at least 3",
        r.blocks.len()
    );
    assert!(
        r.templates.len() >= 20,
        "coverage: {} templates, want at least 20",
        r.templates.len()
    );

    let mut repeats = 0u64;
    let mut overflow_columns = 0usize;
    let mut tied_blocks = 0usize;
    for b in &r.blocks {
        let h = decode_header(&b.payload).expect("the block we just sealed must parse");
        // Live rows are what the groups hold; `n_events` counts every row. The
        // difference is what REPEAT elided.
        let live: usize =
            h.template_counts.iter().map(|(_, n)| n).sum::<usize>() + h.untemplated_rows;
        repeats += (h.n_events - live) as u64;
        overflow_columns += b.columns.iter().filter(|c| c.role == ROLE_OVERFLOW).count();

        // Two templates with equal row counts in one block: without that tie,
        // the id tie-break in `BlockBuilder::seal` decides nothing. Counted on
        // live rows, the ranking frequency the block actually uses.
        let mut seen: BTreeMap<usize, usize> = BTreeMap::new();
        for (_, n) in &h.template_counts {
            *seen.entry(*n).or_default() += 1;
        }
        if seen.values().any(|&k| k > 1) {
            tied_blocks += 1;
        }
    }
    assert!(repeats > 0, "coverage: no REPEAT row in any block");
    assert!(
        overflow_columns > 0,
        "coverage: no overflow row in any block"
    );
    assert!(
        tied_blocks > 0,
        "coverage: no block ranks two templates with equal counts, so the id \
         tie-break decides nothing"
    );
}

/// The fixture's four sections, each holding whole lines.
#[derive(Default)]
struct Sections {
    templates: String,
    keys: String,
    layout: String,
    blocks: String,
}

const SECTION_NAMES: [&str; 4] = ["templates", "keys", "layout", "blocks"];

impl Sections {
    fn get(&self, name: &str) -> &str {
        match name {
            "templates" => &self.templates,
            "keys" => &self.keys,
            "layout" => &self.layout,
            "blocks" => &self.blocks,
            other => panic!("unknown section [{other}] in the determinism fixture"),
        }
    }

    fn get_mut(&mut self, name: &str) -> &mut String {
        match name {
            "templates" => &mut self.templates,
            "keys" => &mut self.keys,
            "layout" => &mut self.layout,
            "blocks" => &mut self.blocks,
            other => panic!("unknown section [{other}] in the determinism fixture"),
        }
    }
}

fn render_sections(r: &Run) -> Sections {
    let mut s = Sections::default();

    for (id, flags, text) in &r.templates {
        let text = escape(text);
        if text.is_empty() {
            s.templates.push_str(&format!("{id} {flags}\n"));
        } else {
            s.templates.push_str(&format!("{id} {flags} {text}\n"));
        }
    }
    for (id, name) in &r.keys {
        s.keys.push_str(&format!("{id} {name}\n"));
    }
    for (i, b) in r.blocks.iter().enumerate() {
        // Hash over the ordered `(role, group, index)` triples: the column
        // order itself. Reordering columns leaves the block exactly as long,
        // so a size comparison can't see it; this can.
        let mut shape = Vec::with_capacity(b.columns.len() * 9);
        for c in &b.columns {
            shape.push(c.role);
            shape.extend_from_slice(&c.group.to_le_bytes());
            shape.extend_from_slice(&c.index.to_le_bytes());
        }
        s.layout.push_str(&format!(
            "{i} events={} cols={} shape={:016x}\n",
            b.n_events,
            b.columns.len(),
            fnv1a64(&shape)
        ));
        s.blocks.push_str(&format!(
            "{i} bytes={} fnv1a64={:016x}\n",
            b.payload.len(),
            fnv1a64(&b.payload)
        ));
    }
    s
}

fn render(s: &Sections) -> String {
    let mut out = String::from(PREAMBLE);
    for name in SECTION_NAMES {
        out.push_str(&format!("\n[{name}]\n"));
        out.push_str(s.get(name));
    }
    out
}

/// The committed fixture, or `None` when it has never been written.
fn read_fixture() -> Option<Sections> {
    let raw = std::fs::read_to_string(fixture_path()).ok()?;
    let mut s = Sections::default();
    let mut section: Option<&str> = None;
    for line in raw.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            assert!(
                SECTION_NAMES.contains(&name),
                "unknown section [{name}] in the determinism fixture"
            );
            section = Some(name);
            continue;
        }
        let Some(name) = section else {
            panic!("line outside any section in the determinism fixture: {line:?}");
        };
        let body = s.get_mut(name);
        body.push_str(line);
        body.push('\n');
    }
    Some(s)
}

/// Which sections this invocation was asked to regenerate.
///
/// Three separate variables, not one: `UPDATE_DETERMINISM_BLOCKS` accepts
/// routine byte changes, while `UPDATE_DETERMINISM_IDS` accepts a template
/// renumbering that invalidates every stored id. One switch would let
/// accepting the first silently accept the second.
fn updates() -> [bool; 3] {
    [
        std::env::var_os("UPDATE_DETERMINISM_IDS").is_some(),
        std::env::var_os("UPDATE_DETERMINISM_LAYOUT").is_some(),
        std::env::var_os("UPDATE_DETERMINISM_BLOCKS").is_some(),
    ]
}

fn update_requested() -> bool {
    updates().iter().any(|&x| x)
}

/// The committed fixture with only the requested sections replaced.
fn merge(committed: &Sections, fresh: &Sections) -> Sections {
    let [ids, layout, blocks] = updates();
    let pick = |take: bool, new: &str, old: &str| if take { new } else { old }.to_string();
    Sections {
        templates: pick(ids, &fresh.templates, &committed.templates),
        keys: pick(ids, &fresh.keys, &committed.keys),
        layout: pick(layout, &fresh.layout, &committed.layout),
        blocks: pick(blocks, &fresh.blocks, &committed.blocks),
    }
}

fn write_fixture(s: &Sections) {
    // Rename instead of truncate-and-write: tests run in parallel, and a
    // reader must see one whole fixture or the other, never half of each.
    // The temp name carries both the process id and the thread id, so two
    // threads in one process don't share (and race on) one temp file.
    let path = fixture_path();
    let tmp = path.with_extension(format!(
        "tmp{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir_all(path.parent().expect("fixture has a directory")).expect("mkdir");
    std::fs::write(&tmp, render(s)).expect("write fixture");
    std::fs::rename(&tmp, &path).expect("install fixture");
}

const REGENERATE: &str = "\
Each section is accepted on its own, and the variable names say what you are \
accepting:
  UPDATE_DETERMINISM_IDS=1     the template and attribute key id assignment
  UPDATE_DETERMINISM_LAYOUT=1  the columns each block holds, and their order
  UPDATE_DETERMINISM_BLOCKS=1  the block bytes
run as, for example:
  UPDATE_DETERMINISM_IDS=1 cargo test -p logpress-codec --test determinism";

const PREAMBLE: &str = "\
# What ingesting the four vendored Loghub samples produces. Do not edit by hand.
#
# `crates/codec/tests/determinism.rs` re-ingests the same corpus and compares
# this file against what it gets. Ingest is supposed to be byte-deterministic:
# same corpus, same build, same bytes. `docs/BENCHMARKS.md` says so and every
# figure under `bench/results/` depends on it, because a measurement taken
# twice is only a measurement if both runs encoded the same way.
#
# Three sections regenerate independently, and the variable names are the
# point. Accepting new block bytes because a column got smaller is routine.
# Accepting a new template id assignment is not: nothing on disk becomes
# unreadable, but every stored id a comparison rests on has quietly moved, and
# a single switch would let the routine acceptance carry the other one through
# unread.
#
#   UPDATE_DETERMINISM_IDS=1     [templates] and [keys]
#   UPDATE_DETERMINISM_LAYOUT=1  [layout]
#   UPDATE_DETERMINISM_BLOCKS=1  [blocks]
#
# [templates]  id, flags (superseded/overflow/authored), template text.
# [keys]       dynamic attribute key ids. Empty for this corpus: a line of
#              mined text carries no attributes, so a key appearing here at all
#              is a change in what the ingest path attaches.
# [layout]     per block: rows, columns, and a hash over the ordered
#              (role, group, index) triples. Reordering columns leaves a block
#              exactly as long, so only this section can see it.
# [blocks]     per block: payload length and its fnv1a64.
#
# Regenerate deliberately, e.g.
#   UPDATE_DETERMINISM_IDS=1 cargo test -p logpress-codec --test determinism
";

/// Template text holds newlines and tabs; the fixture is one record per line.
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
