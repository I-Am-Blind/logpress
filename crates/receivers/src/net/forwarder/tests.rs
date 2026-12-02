//! The forwarder's own tests.

use super::*;

#[test]
fn a_permanent_rejection_is_not_retried_but_a_transient_one_is() {
    // The distinction the forwarder acts on. Retrying a permanent refusal
    // is a poison-message loop: identical failure forever, every later
    // block stuck behind it.
    use logpress_wire::forward::RejectReason;
    assert!(RejectReason::Malformed.is_permanent());
    assert!(RejectReason::Duplicate.is_permanent());
    assert!(!RejectReason::Busy.is_permanent());
    assert!(!RejectReason::OutOfSpace.is_permanent());
}

#[test]
fn queue_weight_counts_the_payload() {
    let o = Outbound {
        block_seq: 1,
        frame: forward::BlockFrame {
            block_seq: 1,
            n_events: 0,
            ts_min: 0,
            ts_max: 0,
            raw_bytes: 0,
            services: vec![],
            stacks: vec![],
            template_bloom: None,
            traceid_bloom: None,
            origin_host: String::new(),
            origin_attrs: vec![],
            content_hash: 0,
            block_bytes: vec![0u8; 1_000_000],
        },
        templates: vec![],
        keys: vec![],
        gdict: vec![],
    };
    assert!(
        o.weight() >= 1_000_000,
        "the block payload must dominate the estimate"
    );
}
