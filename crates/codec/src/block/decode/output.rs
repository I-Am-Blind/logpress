//! What a decode hands back, and what it cost.

use super::*;

/// How a decoded event's body was stored, so it can be re-stored without
/// being mined again.
///
/// [`decode_block`] renders a templated body back to text. Without carrying
/// the origin, re-storing decoded events (compaction, repacking small blocks
/// into large ones) would mean re-running the miner over the rendered line
/// to split it again: paying for mining twice, and risking a different
/// split than the first time, since an SDK-authored template never enters
/// the parse tree ([`Miner::intern_template`]) and re-mining it yields a
/// different id and boundaries.
///
/// Carrying the origin makes the re-pack exact: hand
/// [`BlockBuilder::push_templated`] the id and vars that came out here and the
/// new block stores what the old one stored.
///
/// This is decode output, not encode input, which is why it lives beside
/// [`DecodedBlock::events`], not on [`Event`]: `Event` is what a caller
/// hands to [`BlockBuilder::push`], and a decode-only field has no meaning
/// there: every construction site would have to invent a value, and
/// [`Event::same_except_time`] would have to decide whether to compare it.
///
/// [`BlockBuilder::push`]: crate::block::BlockBuilder::push
/// [`BlockBuilder::push_templated`]: crate::block::BlockBuilder::push_templated
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum BodyOrigin {
    /// No template: an overflow line (`KIND_OVERFLOW`), a stack overflow
    /// (`KIND_STACK_OVERFLOW`), or a non-text body (`KIND_OTHER`), i.e. the
    /// `GK_OVERFLOW` and `GK_OTHER` groups. The body is all there is, so
    /// re-storing means going back through [`BlockBuilder::push`].
    ///
    /// [`BlockBuilder::push`]: crate::block::BlockBuilder::push
    #[default]
    Untemplated,
    /// A `GK_TEMPLATE` group row: the body was rendered from global template
    /// `template_id` and these variable values.
    Templated {
        /// Global template id: the value the rank table resolves to, not the
        /// block-local rank.
        template_id: u32,
        /// Drain wildcards first, then surviving mask markers: exactly the
        /// order [`render`] consumes them and [`BlockBuilder::push_templated`]
        /// expects them.
        ///
        /// [`BlockBuilder::push_templated`]: crate::block::BlockBuilder::push_templated
        vars: Vec<String>,
        /// The stored body also carried a frame block (`KIND_STACK_TEMPLATE`).
        /// `template_id` and `vars` reproduce the *header* only (the frames
        /// were appended from the stack side table), and `push_templated`
        /// has no stack input, so a re-pack through it would drop them. Use
        /// [`BodyOrigin::repackable`], not this field directly.
        stacked: bool,
    },
}

impl BodyOrigin {
    /// The template this body was rendered from, if any. For a stacked body
    /// this covers the header only.
    pub fn template(&self) -> Option<(u32, &[String])> {
        match self {
            BodyOrigin::Templated {
                template_id, vars, ..
            } => Some((*template_id, vars)),
            BodyOrigin::Untemplated => None,
        }
    }

    /// `(template_id, vars)` when handing them to
    /// [`BlockBuilder::push_templated`] reproduces this event's body exactly,
    /// i.e. templated and not stack-joined. `None` means the caller must go
    /// through [`BlockBuilder::push`] and let the miner see the body.
    ///
    /// [`BlockBuilder::push`]: crate::block::BlockBuilder::push
    /// [`BlockBuilder::push_templated`]: crate::block::BlockBuilder::push_templated
    pub fn repackable(&self) -> Option<(u32, &[String])> {
        match self {
            BodyOrigin::Templated {
                template_id,
                vars,
                stacked: false,
            } => Some((*template_id, vars)),
            _ => None,
        }
    }
}

/// Where the time inside [`decode_block_measured`] went.
///
/// The three phases map onto different costs: `decompress` is paid per
/// column and is what selective decode would reduce; `columns` is the
/// per-row varint and dictionary work; `materialise` is building the
/// `Vec<Event>`, where the template substitution and the per-attribute
/// `String` allocations live.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DecodeStats {
    pub decompress_ns: u64,
    pub columns_ns: u64,
    pub materialise_ns: u64,
    /// Time turning a template group's variable columns into values.
    ///
    /// Kept out of `predicate_ns`, where it's easy to miss: `columns_ns`
    /// above ends before the row loop begins and covers only the per-event
    /// streams, so without this the `ROLE_VAR` columns (the bulk of a block)
    /// would count as time testing rows, not time building the strings to
    /// test. One `String` per row per column is where the allocator shows up.
    pub vars_ns: u64,
    /// Time evaluating a [`RowFilter`] against rows, separate from building the
    /// ones that survive.
    ///
    /// Kept apart from `materialise_ns`: if `t_materialise` started before
    /// the row loop while the predicate ran inside it, a query that matches
    /// nothing would report a costly "materialise" phase that built zero
    /// rows, evidence for the wrong cause.
    pub predicate_ns: u64,
    /// Columns the projection stepped over without decompressing, and what
    /// they would have cost.
    ///
    /// Reported, not inferred: "this query read 9 MB instead of 401" is the
    /// whole claim, and an operator should be able to see it, not take it on
    /// faith. A shape that skips nothing prints zero, which is also the
    /// answer for every row query and isn't a fault.
    pub columns_skipped: u32,
    pub bytes_skipped: u64,
    /// Bytes read from the payload for columns, before decompression.
    pub compressed_bytes: u64,
    /// Bytes those columns became.
    pub uncompressed_bytes: u64,
    pub columns: u32,
    /// Rows the block holds.
    pub events: u64,
    /// Rows actually built into an `Event`. Below `events` when a
    /// [`RowFilter`] rejected some, and the gap between the two is the work
    /// the pushdown avoided.
    pub rows_materialised: u64,
    /// Rows the pushdown could not reach a verdict on, and built for the
    /// caller to judge; see [`RowFilter::contains`].
    ///
    /// Part of `rows_materialised`, not separate from it: these are rows
    /// this decode paid to build. Reported on its own because it's the only
    /// work an aggregate does that a cheaper decoder wouldn't, so a corpus
    /// where it's zero costs nothing extra here, a fact about the corpus,
    /// not the query.
    pub rows_unjudged: u64,
}

impl DecodeStats {
    pub fn add(&mut self, o: &DecodeStats) {
        self.decompress_ns += o.decompress_ns;
        self.columns_ns += o.columns_ns;
        self.materialise_ns += o.materialise_ns;
        self.vars_ns += o.vars_ns;
        self.predicate_ns += o.predicate_ns;
        self.columns_skipped += o.columns_skipped;
        self.bytes_skipped += o.bytes_skipped;
        self.compressed_bytes += o.compressed_bytes;
        self.uncompressed_bytes += o.uncompressed_bytes;
        self.columns += o.columns;
        self.events += o.events;
        self.rows_materialised += o.rows_materialised;
        self.rows_unjudged += o.rows_unjudged;
    }
}

#[derive(Debug)]
pub struct DecodedBlock {
    pub events: Vec<Event>,
    /// Parallel to `events`, one entry per event: where each body came from,
    /// for a consumer that wants to re-store it. A REPEAT inherits the origin
    /// of the event it repeats, because it reconstructs that event exactly.
    pub origins: Vec<BodyOrigin>,
    pub resources: Vec<Vec<u8>>,
    pub scopes: Vec<Vec<u8>>,
    /// Attributes shared by groups of events. An event's full attribute set
    /// is its context's attributes followed by its own; the codec returns
    /// them separately, instead of materialising the join for every event.
    pub contexts: Vec<Vec<(u32, AttrValue)>>,
    /// Rows that passed the filter but were not built, because
    /// [`RowFilter::materialise_limit`] was reached.
    ///
    /// Empty unless a limit was set *and* [`RowFilter::row_details`] was on. A
    /// caller counting or grouping must consume both this and `events`, or it
    /// will silently undercount by exactly the rows it asked not to be built.
    pub matched_unmaterialised: Vec<MatchedRow>,
    /// The same rows as `matched_unmaterialised`, one bit per stored row.
    ///
    /// Always produced when a [`RowFilter::materialise_limit`] was set: the
    /// cheap way to count them, a bit against twenty-four bytes.
    ///
    /// Indexed by *stored* row, so it lines up with `times` and the block's
    /// REPEAT stream, not by live row. That's forced, not chosen: a REPEAT
    /// carries its own timestamp, so a mask over live rows only would drop
    /// every repeated row from the count.
    ///
    /// Holds only rows the filter *decided* matched. A row it couldn't judge
    /// is in `events` instead, for the caller to judge; see
    /// [`RowFilter::contains`].
    pub counted: Bitmask,
    /// Every stored row's timestamp, in stored order, epoch nanoseconds.
    ///
    /// The decoder builds these for every block whether or not it builds the
    /// rows, so handing them over costs nothing and saves the caller from
    /// keeping a timestamp per matching row of its own.
    pub times: Vec<u64>,
    /// True when `times` never goes backwards.
    ///
    /// A caller bucketing by time can then find a range of rows by search and
    /// count them a word at a time. False means the block arrived out of order,
    /// which OTLP permits, and every counted row has to be looked at.
    pub times_sorted: bool,
}

/// What an aggregate needs to know about a row it is not going to read.
///
/// Twenty bytes against roughly a hundred and fifty for an `Event`, carrying
/// the four things an aggregate typically groups or buckets by: when it
/// happened, which resource it came from, which template it matched, and
/// how severe it was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MatchedRow {
    pub time_unix_nano: u64,
    /// Index into [`DecodedBlock::resources`].
    pub resource: u32,
    /// Global template id, or `None` for a body that was not templated.
    pub template_id: Option<u32>,
    pub severity_number: i32,
}
