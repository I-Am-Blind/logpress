//! The writer's own tests.

/// The write-ahead log keys records on frame-type bytes and `recover`
/// dispatches on them, so an OTLP kind that collides with a frame type
/// would replay one as the other after a crash: decodes into something
/// plausible instead of failing loudly.
#[test]
fn wal_kind_does_not_collide_with_a_frame_type() {
    use logpress_wire::proto::*;
    for t in [
        T_HELLO,
        T_TEMPLATE_REG,
        T_KEY_REG,
        T_LOG_BATCH,
        T_PING,
        T_BLOCK,
        T_TEMPLATE_SYNC,
        T_KEY_SYNC,
        T_GDICT_SYNC,
        T_ACK,
        T_SERVER_HELLO,
        T_BLOCK_ACK,
        T_BLOCK_REJECT,
        T_PONG,
    ] {
        assert_ne!(
            super::WAL_OTLP,
            t,
            "WAL_OTLP collides with frame type {t:#04x}"
        );
    }
}

use super::*;

fn capture(toml: &str) -> Capture {
    Capture::from_config(&Config::parse(toml, None).unwrap())
}

#[test]
fn with_no_minimum_every_line_is_admitted() {
    let c = capture("");
    for sev in [0, 1, 5, 9, 13, 17, 21, 24, 99] {
        assert!(c.admits(sev), "severity {sev}");
    }
    assert!(!c.is_on());
}

#[test]
fn a_minimum_admits_its_own_band_and_everything_above() {
    let c = capture("[capture]\nmin_severity = \"warn\"\n");
    assert!(!c.admits(1) && !c.admits(5) && !c.admits(9) && !c.admits(12));
    assert!(c.admits(13) && c.admits(16) && c.admits(17) && c.admits(24));
}

/// The OTLP writer stores the same bytes however many threads analyse it.
///
/// The thread count is varied over one fixed export and the stored
/// payloads are compared byte for byte: the analysis is a pure function of
/// the body and push order is untouched, so the bytes must match.
#[test]
fn the_otlp_writer_stores_the_same_bytes_at_any_thread_count() {
    // Above mined.rs's PARALLEL_FLOOR, or every arm runs on one thread and
    // the test proves nothing. Mixed shapes so the miner has real work:
    // recurring templates, varying values, a stack trace, and a body no
    // template will ever fit.
    fn export() -> logpress_otlp::Export {
        let mut events = Vec::new();
        for i in 0..4_000u64 {
            let body = match i % 4 {
                0 => format!("handled task {i} in {}ms", i % 97),
                1 => format!("cache miss on shard {} for key k{i}", i % 13),
                2 => format!(
                    "java.lang.IllegalStateException: bad state {i}\n\tat a.b.C(C.java:{})",
                    i % 400
                ),
                _ => format!("{{\"op\":\"put\",\"n\":{i},\"ok\":true}}"),
            };
            let mut ev = Event {
                time_unix_nano: 1_700_000_000_000_000_000 + i * 1_000_000,
                observed_time_unix_nano: 1_700_000_000_000_000_000 + i * 1_000_000,
                severity_number: [9, 13, 17][(i % 3) as usize],
                body: Body::Text(body),
                ..Default::default()
            };
            ev.resource = logpress_otlp::UNSET;
            events.push(logpress_otlp::Record {
                event: ev,
                template: None,
            });
        }
        logpress_otlp::Export {
            groups: vec![logpress_otlp::Group {
                resource: b"service.name=checkout".to_vec(),
                service: "checkout".to_string(),
                scope: Vec::new(),
                events,
            }],
        }
    }

    // Every block payload in the store, in id order. The same bytes
    // digest.py hashes, read the same way.
    fn payloads(dir: &std::path::Path) -> Vec<Vec<u8>> {
        let mut days: Vec<_> = std::fs::read_dir(dir)
            .expect("read data dir")
            .filter_map(|e| {
                let p = e.ok()?.path();
                let n = p.file_name()?.to_string_lossy().into_owned();
                (n.starts_with("logs-") && n.ends_with(".db")).then_some(p)
            })
            .collect();
        days.sort();
        let mut out = Vec::new();
        for day in days {
            let c = rusqlite::Connection::open(&day).expect("open day file");
            let mut q = c
                .prepare("SELECT payload FROM blocks ORDER BY id")
                .expect("prepare");
            let rows = q
                .query_map([], |r| r.get::<_, Vec<u8>>(0))
                .expect("query")
                .collect::<std::result::Result<Vec<_>, _>>()
                .expect("rows");
            out.extend(rows);
        }
        out
    }

    let mut stored: Vec<(usize, Vec<Vec<u8>>)> = Vec::new();
    for threads in [1usize, 2, 8] {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = Config::default();
        cfg.ingest.threads = threads;
        let mut w = Writer::new(tmp.path(), &cfg).expect("writer");
        let (accepted, rejected) = w.apply_export(export());
        assert_eq!((accepted, rejected), (4_000, 0), "threads {threads}");
        w.seal_if_any().expect("seal");
        let p = payloads(tmp.path());
        assert!(!p.is_empty(), "threads {threads} sealed no block");
        stored.push((threads, p));
    }

    let (base_threads, base) = &stored[0];
    for (threads, got) in &stored[1..] {
        assert_eq!(
            got.len(),
            base.len(),
            "{threads} threads sealed {} blocks, {base_threads} sealed {}",
            got.len(),
            base.len()
        );
        for (i, (a, b)) in base.iter().zip(got).enumerate() {
            assert_eq!(
                a, b,
                "block {i} differs between {base_threads} and {threads} threads"
            );
        }
    }
}

/// A producer that leaves the severity at zero is not saying its lines do
/// not matter: reading an unset number as "below everything" would delete
/// such a service outright on a setting aimed at its debug lines.
#[test]
fn a_severity_outside_otlps_range_is_never_dropped() {
    let c = capture("[capture]\nmin_severity = \"fatal\"\n");
    for sev in [i32::MIN, -1, 0, 25, 99, i32::MAX] {
        assert!(c.admits(sev), "severity {sev} must be kept");
    }
}

/// The floor keeps the *first* line of a shape, so asking it a
/// hypothetical question would spend the sighting it exists to keep. With
/// it on, a frame can no longer be judged on severity alone.
#[test]
fn severity_is_final_only_without_the_floor() {
    assert!(!capture("").severity_is_final(), "nothing is being dropped");
    assert!(capture("[capture]\nmin_severity = \"warn\"\n").severity_is_final());
    assert!(
        !capture("[capture]\nmin_severity = \"warn\"\nkeep_new_templates = true\n")
            .severity_is_final()
    );
}

#[test]
fn the_floor_keeps_one_line_of_each_shape_and_no_more() {
    let mut c = capture("[capture]\nmin_severity = \"warn\"\nkeep_new_templates = true\n");
    let a = shape_key("svc", 9, "cache miss for <*>");
    let b = shape_key("svc", 9, "cache hit for <*>");
    assert!(c.keep_below(Some(a)), "first sighting of a shape is kept");
    assert!(!c.keep_below(Some(a)), "the second is not");
    assert!(c.keep_below(Some(b)), "a different shape is its own first");
    assert!(!c.keep_below(None), "no shape to name, nothing to rescue");
}

/// The same text at a different severity, or from a different service, is
/// a different template as far as the miner is concerned. The floor has to
/// agree, or it would keep one line for what the registry lists as several.
#[test]
fn a_shape_is_scoped_by_service_and_severity() {
    let text = "connection to <*> refused";
    assert_ne!(shape_key("a", 9, text), shape_key("b", 9, text));
    assert_ne!(shape_key("a", 9, text), shape_key("a", 5, text));
    assert_eq!(shape_key("a", 9, text), shape_key("a", 9, text));
}

/// A stack trace is stored as a mined header plus a separate frame block,
/// so the shape is the header's. Keying on the whole body would make every
/// distinct exception its own shape and the floor would keep all of them.
#[test]
fn a_stack_traces_shape_is_its_header_not_its_frames() {
    let one = "request 41 failed\n\tat a.rs:1\n\tat b.rs:2";
    let two = "request 77 failed\n\tat c.rs:9\n\tat d.rs:8";
    assert_eq!(
        mined_shape_key("svc", 9, one),
        mined_shape_key("svc", 9, two),
        "two traces of one message shape are one shape"
    );
}

/// The floor is bounded: at the bound it stops rescuing, not growing. A
/// bounded loss of context is safer than unbounded memory on the one
/// thread the whole agent writes through.
#[test]
fn the_floor_stops_rescuing_rather_than_growing_without_bound() {
    let mut c = capture("[capture]\nmin_severity = \"warn\"\nkeep_new_templates = true\n");
    for i in 0..MAX_FLOOR_SHAPES {
        assert!(c.keep_below(Some(i as u64)), "shape {i} is new");
    }
    assert!(!c.keep_below(Some(u64::MAX)), "the cap holds");
    assert_eq!(c.seen_shapes.len(), MAX_FLOOR_SHAPES);
}

/// OTLP severity numbers, spelled the way the protocol does.
const DEBUG_SEVERITY: i32 = 5;
const INFO_SEVERITY: i32 = 9;

/// A held line, in the cheapest form that carries a severity.
fn quiet_line(severity: i32) -> HeldLine {
    HeldLine::Otlp {
        group: Arc::new(HeldGroup {
            resource: Vec::new(),
            service: String::new(),
            scope: Vec::new(),
        }),
        event: Box::new(Event {
            severity_number: severity,
            ..Default::default()
        }),
        template: None,
    }
}

fn trace(n: u8) -> [u8; 16] {
    [n; 16]
}

fn context(toml: &str) -> TraceContext {
    TraceContext::from_config(&Config::parse(toml, None).unwrap())
}

const ON: &str = "[capture]\nmin_severity = \"warn\"\ntrace_context = \"error\"\n";

/// Park one below-minimum line for a request and hand it back when the
/// request fails.
fn hold_one(ctx: &mut TraceContext, id: u8, severity: i32) {
    assert!(matches!(ctx.follow(&trace(id)), Follow::Hold));
    ctx.hold(trace(id), quiet_line(severity));
}

/// Off by default, and off means nothing is held and no severity triggers.
#[test]
fn with_no_trace_context_nothing_is_ever_held() {
    let mut c = capture("[capture]\nmin_severity = \"warn\"\n");
    assert!(!c.trace.is_on());
    for severity in [1, 9, 17, 21, 24, i32::MAX - 1] {
        assert!(!c.trace.is_failure(severity), "severity {severity}");
    }
    assert!(matches!(c.trace.follow(&trace(1)), Follow::Discard));
}

/// The lines held before a request failed come back in the order they
/// arrived, and the lines after it are stored as they arrive.
#[test]
fn a_failed_request_gets_back_what_it_was_holding_and_keeps_the_rest() {
    let mut ctx = context(ON);
    for _ in 0..3 {
        hold_one(&mut ctx, 1, INFO_SEVERITY);
    }
    hold_one(&mut ctx, 2, INFO_SEVERITY);

    let back = ctx.failed(trace(1), 0xabc);
    assert_eq!(back.len(), 3, "everything held for the request comes back");
    assert_eq!(ctx.held, 1, "the other request is still waiting");
    assert!(matches!(ctx.follow(&trace(1)), Follow::Store));
    assert!(matches!(ctx.follow(&trace(2)), Follow::Hold));
    assert_eq!(ctx.counts.requests, 1);
    assert_eq!(ctx.counts.lines, 4, "three put back and one stored since");
}

/// Failing twice is one request, not two, and spends one unit of budget.
#[test]
fn a_request_that_fails_twice_is_granted_once() {
    let mut ctx = context(ON);
    hold_one(&mut ctx, 1, INFO_SEVERITY);
    assert_eq!(ctx.failed(trace(1), 7).len(), 1);
    assert!(ctx.failed(trace(1), 7).is_empty());
    assert_eq!(ctx.counts.requests, 1);
    assert_eq!(ctx.granted.get(&7).copied(), Some(1));
}

/// The governor's bound, and the requirement that makes it worth having:
/// it is spent per error shape, so a storm of one error cannot take the
/// context away from an error nobody has seen before.
#[test]
fn the_governor_rations_per_error_shape_rather_than_in_total() {
    let mut ctx = context(&format!("{ON}trace_context_requests = 2\n"));
    let mut granted = 0;
    for id in 0..40u8 {
        hold_one(&mut ctx, id, INFO_SEVERITY);
        // Twenty requests failing with the same error, then twenty more.
        let shape = u64::from(id / 20);
        if !ctx.failed(trace(id), shape).is_empty() {
            granted += 1;
        }
    }
    assert_eq!(granted, 4, "two whole requests for each of the two shapes");
    assert_eq!(ctx.counts.requests, 4);
    assert_eq!(ctx.counts.governed, 36);
    // A shape nobody has seen before still gets its full allowance.
    hold_one(&mut ctx, 200, INFO_SEVERITY);
    assert_eq!(ctx.failed(trace(200), 999).len(), 1);
}

/// The budgets are spent per block, so the seal is what refreshes them.
#[test]
fn the_governors_budgets_refresh_when_the_block_seals() {
    let mut ctx = context(&format!("{ON}trace_context_requests = 1\n"));
    hold_one(&mut ctx, 1, INFO_SEVERITY);
    assert_eq!(ctx.failed(trace(1), 5).len(), 1);
    hold_one(&mut ctx, 2, INFO_SEVERITY);
    assert!(ctx.failed(trace(2), 5).is_empty(), "the shape is spent");
    ctx.on_seal();
    hold_one(&mut ctx, 3, INFO_SEVERITY);
    assert_eq!(
        ctx.failed(trace(3), 5).len(),
        1,
        "a new block, a new budget"
    );
}

/// Nothing may wait across a seal: the write-ahead log that carries a held
/// line is discarded there, so a line still undecided is decided now and
/// counted in the band it would have been counted in anyway.
#[test]
fn the_seal_empties_the_hold_and_counts_what_it_deleted() {
    let mut ctx = context(ON);
    hold_one(&mut ctx, 1, INFO_SEVERITY);
    hold_one(&mut ctx, 1, DEBUG_SEVERITY);
    hold_one(&mut ctx, 2, INFO_SEVERITY);
    ctx.on_seal();

    assert_eq!(ctx.held, 0);
    assert!(
        ctx.requests.is_empty(),
        "a waiting request holds nothing else"
    );
    assert!(
        ctx.order.is_empty(),
        "the eviction queue does not keep the dead"
    );
    let dropped = ctx.take_discarded();
    assert_eq!(
        dropped[logpress_config::severity_band(INFO_SEVERITY).unwrap()],
        2
    );
    assert_eq!(
        dropped[logpress_config::severity_band(DEBUG_SEVERITY).unwrap()],
        1
    );
    assert_eq!(
        ctx.take_discarded(),
        [0; logpress_config::SEVERITY_BANDS.len()]
    );
}

/// A request already granted context survives the seal: it is a verdict,
/// not a line, and nothing durable depends on remembering it.
#[test]
fn a_granted_request_keeps_its_verdict_across_a_seal() {
    let mut ctx = context(ON);
    hold_one(&mut ctx, 1, INFO_SEVERITY);
    assert_eq!(ctx.failed(trace(1), 3).len(), 1);
    ctx.on_seal();
    assert!(matches!(ctx.follow(&trace(1)), Follow::Store));
}

/// The hold is bounded: at the bound it evicts the longest-waiting
/// request instead of growing. Bounded memory on the one thread the
/// whole agent writes through is not negotiable.
#[test]
fn a_full_hold_evicts_the_oldest_request_rather_than_growing() {
    let mut ctx = context(&format!("{ON}trace_context_hold_lines = 4\n"));
    for id in 1..=4u8 {
        hold_one(&mut ctx, id, INFO_SEVERITY);
    }
    assert_eq!(ctx.held, 4);
    hold_one(&mut ctx, 5, INFO_SEVERITY);
    assert_eq!(ctx.held, 4, "the bound holds");
    assert!(
        ctx.failed(trace(1), 1).is_empty(),
        "the oldest request lost what it was holding"
    );
    assert_eq!(
        ctx.take_discarded()[logpress_config::severity_band(INFO_SEVERITY).unwrap()],
        1
    );
}

/// One trace id used for a whole session must not be able to take the hold
/// to itself, nor to go on storing everything it logs for ever.
#[test]
fn a_runaway_request_stops_being_followed() {
    let mut ctx = context(ON);
    for _ in 0..MAX_LINES_PER_REQUEST {
        hold_one(&mut ctx, 1, INFO_SEVERITY);
    }
    assert!(matches!(ctx.follow(&trace(1)), Follow::Discard));

    assert_eq!(ctx.failed(trace(1), 1).len(), MAX_LINES_PER_REQUEST);
    for _ in 0..MAX_LINES_PER_REQUEST {
        // Already spent by the lines that came back, so the very next line
        // closes the request.
        assert!(matches!(ctx.follow(&trace(1)), Follow::Discard));
    }
}

/// The governor's table is bounded too, and past the bound a shape it has
/// not seen gets no context until the next block.
#[test]
fn the_governor_stops_tracking_shapes_rather_than_growing() {
    let mut ctx = context(ON);
    for shape in 0..MAX_GOVERNED_SHAPES as u64 {
        assert!(ctx.grant(shape), "shape {shape} is new");
    }
    assert!(!ctx.grant(u64::MAX), "the cap holds");
    assert_eq!(ctx.granted.len(), MAX_GOVERNED_SHAPES);
}

// `break_store_writes` and `heal_store_writes` live at file scope, not
// here, so a test in another crate can drive the same refusal instead of
// growing a second copy. Their reasoning is written up where defined.
use super::{break_store_writes, heal_store_writes, small_export};

/// How many blocks the store actually holds, read the way a query reads
/// them, not the way the writer counts them. `blocks_sealed` counts seals,
/// this counts storage, and the tests below turn on the two differing.
fn blocks_in_store(dir: &std::path::Path) -> usize {
    let mut n = 0;
    for e in std::fs::read_dir(dir).expect("read the data directory") {
        let p = e.expect("dir entry").path();
        let name = p.file_name().unwrap_or_default().to_string_lossy();
        if !(name.starts_with("logs-") && name.ends_with(".db")) {
            continue;
        }
        let c = rusqlite::Connection::open(&p).expect("open a day file");
        n += c
            .query_row("SELECT COUNT(*) FROM blocks", [], |r| r.get::<_, i64>(0))
            .expect("count blocks") as usize;
    }
    n
}

/// A failed `write_block` must not lose the block: `BlockBuilder::seal`
/// leaves the builder empty, so the sealed block's events live only in
/// `pending` until a retry succeeds. A restart would recover them from the
/// WAL, but a full disk is exactly the condition nobody restarts under.
///
/// Also holds the WAL's own promise: `Wal::reset` runs only after
/// `write_block` returns, so a block never retried leaves the log
/// untruncated on the disk that just refused it.
#[test]
fn a_block_the_store_refuses_is_kept_and_stored_when_it_can_be() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut w = Writer::new(tmp.path(), &Config::default()).expect("writer");
    // Through `handle_otlp`, not `apply_export`: only the arrival path
    // writes the log, and this test is half about that.
    let (tx, mut rx) = oneshot::channel();
    w.handle_otlp(vec![7u8; 4096], small_export(500), tx);
    assert!(rx.try_recv().is_err(), "not durable yet, so not answered");
    assert!(w.wal.pending_bytes() > 0, "the export reached the log");

    break_store_writes(tmp.path()).expect("break the store's writes");
    let e = w
        .seal_if_any()
        .expect_err("the store must refuse the block");
    assert!(
        format!("{e:#}").contains("lock"),
        "the refusal came from somewhere unexpected: {e:#}"
    );
    assert_eq!(blocks_in_store(tmp.path()), 0, "nothing can be stored yet");
    assert!(w.pending.is_some(), "the sealed block was dropped");
    assert!(w.builder.is_empty(), "the builder is empty after a seal");
    assert!(
        w.wal.pending_bytes() > 0,
        "the log was truncated for a block that was never stored"
    );
    assert!(w.store_is_stalled());

    // Retried on the tick even with an empty builder: a stalled agent
    // refuses ingest, so nothing new arrives to trigger a seal.
    assert!(w.tick().is_err(), "still refusing");
    assert_eq!(blocks_in_store(tmp.path()), 0);
    assert!(w.pending.is_some());

    heal_store_writes(tmp.path()).expect("heal the store's writes");
    w.tick().expect("the store takes the block once it can");
    assert_eq!(
        blocks_in_store(tmp.path()),
        1,
        "the block was never stored, so its 500 events are gone"
    );
    assert!(w.pending.is_none());
    assert_eq!(
        w.wal.pending_bytes(),
        0,
        "the log is truncated once the block really is stored"
    );
    assert!(!w.store_is_stalled());
}

/// The backpressure the retry above relies on: with seals failing,
/// `storage.block_events` stops bounding anything, since nothing ever
/// empties the builder. Refused records stay at the sender, which already
/// tracks and reports its own drops, instead of vanishing into an
/// unbounded builder and WAL.
#[test]
fn records_are_refused_rather_than_buffered_while_the_store_will_not_write() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut w = Writer::new(tmp.path(), &Config::default()).expect("writer");
    w.apply_export(small_export(100));

    break_store_writes(tmp.path()).expect("break the store's writes");
    w.seal_if_any().expect_err("the store must refuse");
    let logged = w.wal.pending_bytes();

    let (tx, mut rx) = oneshot::channel();
    w.handle_otlp(vec![1, 2, 3], small_export(50), tx);
    let ack = rx.try_recv().expect("an exporter is answered at once");
    assert_eq!(ack.accepted, 0, "nothing can have been accepted");
    assert_eq!(ack.rejected, 50, "an exporter must be told to retry");
    assert!(ack.error.is_some(), "and told why");
    assert_eq!(w.refused_records, 50);
    assert_eq!(
        w.wal.pending_bytes(),
        logged,
        "a refused export must not be appended to a log that is already \
         past the size its own bound allows"
    );
    assert!(
        w.builder.is_empty(),
        "a refused export must not reach the open block"
    );

    // And the refusal lifts on its own. Nothing outside has to notice.
    heal_store_writes(tmp.path()).expect("heal the store's writes");
    w.tick().expect("recovered");
    let (tx, mut rx) = oneshot::channel();
    w.handle_otlp(vec![1, 2, 3], small_export(50), tx);
    assert!(
        rx.try_recv().is_err(),
        "an accepted export waits for the fsync that makes its 200 true"
    );
    assert_eq!(w.refused_records, 50, "no more were refused");
}

/// The escalation, at the level it actually matters: the tenth identical
/// failure must not cost a tenth identical line, and the recovery must
/// cost one. What's checked here is that the writer's two report paths
/// share one tracker, so a stall doesn't report twice and a recovery
/// resets it.
#[test]
fn a_repeating_store_failure_is_one_episode_and_it_ends() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut w = Writer::new(tmp.path(), &Config::default()).expect("writer");
    w.apply_export(small_export(100));

    break_store_writes(tmp.path()).expect("break the store's writes");
    let e = w.seal_if_any().expect_err("the store is refusing");
    w.note_store_failure(&e);
    for _ in 1..64 {
        let e = w.tick().expect_err("and still refusing");
        w.note_store_failure(&e);
    }
    assert_eq!(
        w.stall.consecutive(),
        64,
        "every attempt counts, whether or not it was reported"
    );

    heal_store_writes(tmp.path()).expect("heal the store's writes");
    w.tick().expect("recovered");
    w.note_store_ok();
    assert_eq!(w.stall.consecutive(), 0);
    assert_eq!(
        w.refused_records, 0,
        "the refused count belongs to the episode that just ended"
    );
    // A second episode reports from its first failure, not the first
    // episode's backed-off cadence. It needs a block to refuse: an empty
    // builder touches nothing the lock guards, so an agent with nothing to
    // store is not stalled just because it couldn't have stored anything.
    w.apply_export(small_export(100));
    break_store_writes(tmp.path()).expect("break the store's writes");
    assert!(
        w.commit().is_ok(),
        "a commit needs no block write and must not be counted as a stall"
    );
    let e = w.seal_if_any().expect_err("refusing again");
    w.note_store_failure(&e);
    assert_eq!(w.stall.consecutive(), 1);
    heal_store_writes(tmp.path()).expect("heal the store's writes");
}

/// The origin claim is the override when one is set, and otherwise the name
/// the operating system reports, on macOS as on Linux.
#[test]
fn the_origin_host_is_the_override_or_the_name_the_os_reports() {
    let os = logpress_util::host::name().expect("this host reports a name");
    match std::env::var("LOGPRESS_HOSTNAME") {
        Ok(set) if !set.is_empty() => assert_eq!(hostname(), set),
        _ => assert_eq!(hostname(), os),
    }
}
