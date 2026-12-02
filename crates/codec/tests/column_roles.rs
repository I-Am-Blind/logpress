//! Which columns a value type may be read off, and what happens when it is
//! read off the rest.
//!
//! `ColumnStat::vtype` is a column's first uncompressed byte. Five roles put a
//! representation tag there; the other twenty-one write a bare stream and put
//! data there instead. Only the role tells the two cases apart:
//! [`role_is_typed`], and through it [`ColumnStat::encoding`].
//!
//! A test is needed because the failure is silent: `vtype_name` has a total
//! match with an `other` arm, so a wrong vtype byte gets a plausible but
//! wrong name instead of an error. The block sealed here contains both
//! halves: an untyped column whose first byte is not a value type, and one
//! whose first byte happens to be one.

use logpress_codec::block::*;
use logpress_codec::column::{role_is_typed, vtype_name, GlobalDict};
use logpress_codec::drain::Miner;
use logpress_codec::event::{AttrValue, Body, Event};
use logpress_codec::keys::KeyDict;
use std::collections::BTreeSet;

/// Every role the encoder can emit from one block, or close to it: templated
/// and overflow bodies, an opaque body, a stack trace, trace and span ids,
/// attributes of several types with an irregular row among them, an
/// escaping severity, and a repeat.
fn a_block_of_everything() -> SealedBlock {
    let mut miner = Miner::default();
    let mut keys = KeyDict::new();
    let mut b = BlockBuilder::new(BlockConfig::default());
    b.intern_resource(b"service.name=checkout\x01host.name=node-1", "checkout");
    b.intern_scope(b"scope");

    let base = 1_780_000_000_000_000_000u64;
    for i in 0..600u64 {
        let ts = base + i * 1_000_000_000;
        let mut e = Event {
            time_unix_nano: ts,
            // Observed a little after the event, so the `obs` column has
            // something to encode instead of a run of zeroes.
            observed_time_unix_nano: ts + (i % 37) * 1_000,
            // 4 isn't in the severity table below, so it escapes and the
            // escape column exists.
            severity_number: if i % 101 == 0 { 4 } else { 9 + (i % 5) as i32 },
            severity_text: "INFO".into(),
            body: Body::Text(format!(
                "handled request {} for user {} in {} ms from 10.0.0.{}",
                i,
                format_args!("{:08x}", i.wrapping_mul(2_654_435_761)),
                i % 250,
                i % 251
            )),
            trace_id: Some([(i % 251) as u8; 16]),
            span_id: Some([(i % 253) as u8; 8]),
            attributes: vec![
                (
                    "http.route".into(),
                    AttrValue::Str(format!("/v1/item/{}", i % 13)),
                ),
                (
                    "http.status_code".into(),
                    AttrValue::Int(200 + (i % 5) as i64),
                ),
                ("retry".into(), AttrValue::Bool(i % 3 == 0)),
            ],
            ..Default::default()
        };
        // A minority of rows carry a fourth attribute, making them irregular
        // against the group signature and producing `attrirreg`.
        if i % 29 == 0 {
            e.attributes.push((
                "debug.note".into(),
                AttrValue::Bytes(vec![0xde, 0xad, (i % 251) as u8]),
            ));
        }
        b.push(&e, &mut miner, &mut keys).expect("push");
        // A consecutive duplicate, so the repeat bitmap has a bit set.
        if i % 41 == 0 {
            let mut r = e.clone();
            r.time_unix_nano = ts + 1;
            r.observed_time_unix_nano = ts + 1;
            b.push(&r, &mut miner, &mut keys).expect("push repeat");
        }
        // A body that will not template, and one that is not text at all.
        if i % 7 == 0 {
            let mut o = e.clone();
            o.time_unix_nano = ts + 2;
            o.observed_time_unix_nano = ts + 2;
            o.body = Body::Text(format!(
                "{:x}{:x}{:x}",
                i * 7919,
                i * 104_729,
                i * 15_485_863
            ));
            b.push(&o, &mut miner, &mut keys).expect("push overflow");
        }
        if i % 53 == 0 {
            let mut o = e.clone();
            o.time_unix_nano = ts + 3;
            o.observed_time_unix_nano = ts + 3;
            o.body = Body::Other(vec![0x12, 0x02, b'h', b'i']);
            b.push(&o, &mut miner, &mut keys).expect("push opaque");
        }
        if i % 59 == 0 {
            let mut s = e.clone();
            s.time_unix_nano = ts + 4;
            s.observed_time_unix_nano = ts + 4;
            s.body = Body::Text(format!(
                "boom in worker {i}\n\tat one(One.java:{i})\n\tat two(Two.java:{i})"
            ));
            b.push(&s, &mut miner, &mut keys).expect("push stack");
        }
    }
    b.seal(&ZDicts::default(), &GlobalDict::default())
        .expect("seal")
}

/// A role wrongly marked typed shows up here only probabilistically: its
/// first byte must land outside 0..=13 and 16..=22 to be caught.
#[test]
fn every_typed_column_carries_a_value_type_the_codec_defines() {
    let sealed = a_block_of_everything();
    let mut typed = BTreeSet::new();
    for c in &sealed.columns {
        if !role_is_typed(c.role) {
            continue;
        }
        typed.insert(c.role);
        assert_ne!(
            vtype_name(c.vtype),
            "other",
            "{} column (group {}, index {}) claims to be typed and opens with {}",
            role_name(c.role),
            c.group,
            c.index,
            c.vtype
        );
        assert_eq!(c.encoding(), Some(vtype_name(c.vtype)));
    }
    // The fixture is only evidence if it actually produced typed columns of
    // more than one role.
    assert!(
        typed.len() >= 3,
        "the fixture produced typed columns for only {typed:?}"
    );
}

/// Covers the adversarial case: an untyped column whose first byte happens to
/// land in the value-type range, so `vtype_name` would confidently (and
/// wrongly) name it.
#[test]
fn an_untyped_columns_first_byte_is_never_named_an_encoding() {
    let sealed = a_block_of_everything();
    let mut untyped = BTreeSet::new();
    let mut plausible_looking = Vec::new();
    for c in &sealed.columns {
        if role_is_typed(c.role) {
            continue;
        }
        untyped.insert(c.role);
        assert_eq!(
            c.encoding(),
            None,
            "{} column opens with {} and was named {}",
            role_name(c.role),
            c.vtype,
            vtype_name(c.vtype)
        );
        if vtype_name(c.vtype) != "other" {
            plausible_looking.push((role_name(c.role), vtype_name(c.vtype)));
        }
    }
    assert!(
        untyped.len() >= 10,
        "the fixture produced untyped columns for only {untyped:?}"
    );
    assert!(
        !plausible_looking.is_empty(),
        "no untyped column opened with a byte that vtype_name would have named, \
         so this block cannot show the failure that mattered"
    );
}

/// Pins the list so adding a role to it is a decision, not a silent default:
/// a new role in `format.rs` defaults to untyped.
#[test]
fn the_typed_roles_are_the_five_that_go_through_an_encoder() {
    let typed: Vec<u8> = (0..=u8::MAX).filter(|r| role_is_typed(*r)).collect();
    assert_eq!(
        typed,
        vec![ROLE_OBS, ROLE_SEVTEXT, ROLE_OVERFLOW, ROLE_VAR, ROLE_ATTR]
    );
    for r in &typed {
        assert_ne!(role_name(*r), "?", "role {r} is typed and has no name");
    }
}
