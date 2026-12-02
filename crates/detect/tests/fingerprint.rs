//! Request path fingerprints, compiled and exercised as a target of its own.
//!
//! The cases below are the ones that read as statements about real logs rather
//! than about the function, so they are stated where a reader looking for the
//! evidence will find them.

use logpress_detect::fingerprint::{canonical, fingerprint, Canon, Fingerprint, Registry, Step};

/// The three-replica write HDFS performs for every block, interleaved the
/// way its log lines really arrive.
///
/// The namenode allocates, then each datanode writes the same three lines
/// (receiving, responder terminating, received), and the namenode records
/// each replica as it lands. `schedule` names, in arrival order, which
/// datanode got to write next: the race being replayed. `replicas` is how
/// many took part.
fn hdfs_block_write(replicas: usize, schedule: &[usize]) -> Vec<Step> {
    const ALLOCATE: u32 = 1;
    const RECEIVING: u32 = 2;
    const RESPONDER: u32 = 3;
    const RECEIVED: u32 = 4;
    const STORED: u32 = 5;
    const NAMENODE: u32 = 100;

    let mut pending: Vec<Vec<u32>> = (0..replicas)
        .map(|_| vec![RECEIVED, RESPONDER, RECEIVING])
        .collect();
    let mut steps = vec![Step::from(ALLOCATE, NAMENODE)];
    for &node in schedule {
        let line = pending[node].pop().expect("schedule overruns the replica");
        steps.push(Step::from(line, 200 + node as u32));
        if line == RECEIVED {
            steps.push(Step::from(STORED, NAMENODE));
        }
    }
    assert!(
        pending.iter().all(|p| p.is_empty()),
        "schedule leaves a replica unfinished"
    );
    steps
}

#[test]
fn a_replicated_write_is_one_path_whichever_replica_won() {
    // Lock step (all three announce, then all three acknowledge) against
    // one replica running ahead while another lags. Both are ordinary
    // arrivals.
    let lockstep = hdfs_block_write(3, &[0, 1, 2, 0, 1, 2, 0, 1, 2]);
    let ragged = hdfs_block_write(3, &[0, 0, 1, 0, 2, 1, 2, 1, 2]);

    assert_ne!(
        fingerprint(&lockstep, Canon::Sequence),
        fingerprint(&ragged, Canon::Sequence),
        "the naive hash mints a path per finishing order, which is the bug"
    );
    assert_ne!(
        fingerprint(&lockstep, Canon::Cycles),
        fingerprint(&ragged, Canon::Cycles),
        "collapsing loops does not help either: nothing here is a loop"
    );
    assert_eq!(
        fingerprint(&lockstep, Canon::Regions),
        fingerprint(&ragged, Canon::Regions)
    );
}

/// A fan-out that happens to arrive in perfect lock step *looks* like a
/// loop, and the cycle rule collapses it. Worth knowing, not relying on:
/// it is right here by coincidence, and the case above (where the
/// replicas do not stay in step) is the one that decides whether
/// concurrency is handled. Only the region rule gets both.
#[test]
fn cycle_collapse_absorbs_a_fan_out_only_by_coincidence() {
    let lockstep = hdfs_block_write(3, &[0, 1, 2, 0, 1, 2, 0, 1, 2]);
    let one_at_a_time = hdfs_block_write(3, &[0, 0, 0, 1, 1, 1, 2, 2, 2]);
    assert_eq!(
        fingerprint(&lockstep, Canon::Cycles),
        fingerprint(&one_at_a_time, Canon::Cycles),
        "three replicas in step and three replicas in series both read as one loop"
    );
}

#[test]
fn losing_a_replica_is_a_different_path() {
    let three = hdfs_block_write(3, &[0, 1, 2, 0, 1, 2, 0, 1, 2]);
    let two = hdfs_block_write(2, &[0, 1, 0, 1, 0, 1]);
    assert_ne!(
        fingerprint(&three, Canon::Regions),
        fingerprint(&two, Canon::Regions),
        "a write that replicated twice is not the write that replicated three times"
    );
}

/// A retry loop around a call: the same two lines, some number of times. The
/// number of attempts is not the path, and every rung below `Cycles` says it is.
#[test]
fn a_retry_loop_is_one_path_however_many_attempts_it_took() {
    fn attempt(n: usize) -> Vec<Step> {
        let mut steps = vec![Step::new(10)];
        for _ in 0..n {
            steps.push(Step::new(11));
            steps.push(Step::new(12));
        }
        steps.push(Step::new(13));
        steps
    }

    assert_ne!(
        fingerprint(&attempt(1), Canon::Runs),
        fingerprint(&attempt(6), Canon::Runs)
    );
    assert_eq!(
        fingerprint(&attempt(1), Canon::Cycles),
        fingerprint(&attempt(6), Canon::Cycles)
    );
    assert_eq!(canonical(&attempt(6), Canon::Cycles), vec![10, 11, 12, 13]);
}

/// The one case the canonicalisation must not collapse: a request that took a
/// genuinely different branch. Everything above is about *not* minting paths;
/// this is about still having one when it matters.
#[test]
fn an_error_branch_keeps_its_own_fingerprint() {
    let ok = vec![Step::new(10), Step::new(11), Step::new(12)];
    let failed = vec![Step::new(10), Step::new(11), Step::new(99)];
    for canon in [
        Canon::Sequence,
        Canon::Runs,
        Canon::Cycles,
        Canon::Regions,
        Canon::Set,
    ] {
        assert_ne!(
            fingerprint(&ok, canon),
            fingerprint(&failed, canon),
            "{canon:?} lost the error branch"
        );
    }
}

/// One added logging statement makes every path through the function it
/// sits in new at once. Nothing in the fingerprint can prevent that: what
/// the registry has to support is seeing it for what it is, not existence
/// alone.
#[test]
fn one_added_log_line_renames_every_path_that_runs_through_it() {
    let before: Vec<Vec<Step>> = (0..8)
        .map(|branch| vec![Step::new(10), Step::new(11), Step::new(20 + branch)])
        .collect();
    let after: Vec<Vec<Step>> = (0..8)
        .map(|branch| {
            vec![
                Step::new(10),
                Step::new(11),
                Step::new(500),
                Step::new(20 + branch),
            ]
        })
        .collect();

    let mut reg = Registry::new(60_000_000_000);
    let deploy = 1_000 * 60_000_000_000;
    for (day, paths) in [(0, &before), (1, &before), (2, &after)] {
        for steps in paths {
            reg.observe(
                1,
                fingerprint(steps, Canon::Cycles),
                deploy + day * 86_400_000_000_000,
            );
        }
    }

    let new_today = reg.first_seen_between(deploy + 2 * 86_400_000_000_000, u64::MAX);
    assert_eq!(
        new_today.len(),
        8,
        "every path through the changed function is new"
    );
    assert_eq!(
        reg.path_rows(),
        16,
        "and the old ones are still there, stopped"
    );
}

#[test]
fn the_registry_answers_first_occurrence_without_a_block() {
    let hour = 3_600_000_000_000u64;
    let mut reg = Registry::new(hour);
    let hot = fingerprint(&[Step::new(1), Step::new(2)], Canon::Cycles);
    let rare = fingerprint(&[Step::new(1), Step::new(9)], Canon::Cycles);

    for h in 0..720 {
        for _ in 0..100 {
            reg.observe(1, hot, h * hour);
        }
    }
    reg.observe(1, rare, 700 * hour);

    assert_eq!(reg.first_seen(1, hot), Some(0));
    assert_eq!(reg.first_seen(1, rare), Some(700 * hour));
    assert_eq!(reg.stats(1, hot).unwrap().lifetime_count, 72_000);
    assert_eq!(
        reg.path_rows(),
        2,
        "72,001 requests, two rows: no fingerprint is stored per request"
    );
    assert_eq!(reg.count_in(1, hot, 10 * hour, 12 * hour), 200);
}

#[test]
fn a_fingerprint_prints_as_sixteen_hex_digits() {
    assert_eq!(Fingerprint(0x1234).to_string(), "0000000000001234");
}
