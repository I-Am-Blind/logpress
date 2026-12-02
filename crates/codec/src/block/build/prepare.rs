//! The part of accepting a record that reads only the record.
//!
//! Nothing here touches builder state, so a caller can run it off the
//! ordered path.

use super::*;

/// What a record's own text yields, worked out before any builder state is.
///
/// Splitting a stack trace, hashing its frames and masking the header read
/// the record once and nothing else, so this work can run anywhere,
/// including on another thread.
#[derive(Debug)]
pub struct TextFacts {
    /// Length of the header. The header is always a prefix of the record; see
    /// [`split_stack`].
    pub(super) header_len: usize,
    /// Whether frames follow the header.
    pub(super) stacked: bool,
    /// Identity of the frame block, or 0 when there is none.
    pub(super) stack_hash: u64,
    pub(super) masked: Masked,
}

impl TextFacts {
    /// Analyse an event's body, or `None` where there is no text to analyse.
    ///
    /// Pure, and reads nothing but the body, so a caller can run it ahead of
    /// time or on another thread before pushing the event.
    pub fn of_body(body: &Body) -> Option<TextFacts> {
        match body {
            Body::Text(text) => Some(TextFacts::of(text)),
            Body::Other(_) => None,
        }
    }

    fn of(text: &str) -> TextFacts {
        let split = split_stack(text);
        TextFacts {
            header_len: split.header.len(),
            stacked: split.frames.is_some(),
            stack_hash: split.frames.map_or(0, frames_hash),
            masked: mask(split.header),
        }
    }
}

/// A record with the work its text alone decides already done.
///
/// [`Prepared::new`] is a pure function of its arguments: it reads no builder,
/// no miner, no clock. The caller chooses where that work happens;
/// [`BlockBuilder::push_prepared`] then does only what must happen in
/// arrival order.
#[derive(Debug)]
pub struct Prepared {
    pub(super) record: String,
    pub(super) severity: i32,
    pub(super) facts: TextFacts,
}

impl Prepared {
    /// Analyse a record. Pure.
    pub fn new(record: String, severity: i32) -> Prepared {
        let facts = TextFacts::of(&record);
        Prepared {
            record,
            severity,
            facts,
        }
    }

    /// The severity this record's text decided.
    ///
    /// Exposed so a caller filtering records does not have to run
    /// `severity_of` a second time over text this already read.
    pub fn severity(&self) -> i32 {
        self.severity
    }

    /// The record, unchanged.
    pub fn record(&self) -> &str {
        &self.record
    }
}
