//! Anomaly detection: what changed, whether it is real, and whether to say so.
//!
//! Five modules, split by what each one is allowed to know. Nothing here is
//! re-exported: a caller names the submodule it means, because
//! `detect::rules` and `detect::findings` answer different questions and
//! flattening them would hide which one an import came from.
//!
//! - [`baseline`]: what a signal normally does. Produces one sentence
//!   (*normal for Tuesday 14:00 is 12 a minute, usually 2 to 40, and right now
//!   it is 510*) and never judges it.
//! - [`rules`]: the detectors. Turns counters into findings and records what
//!   the arithmetic was. A pure function of its inputs, so the bench harness
//!   can run it over a log file that was never ingested.
//! - [`findings`]: noise control. Decides which candidates are worth showing
//!   and in what order.
//! - [`fingerprint`]: one number for the code path a request took, hashed
//!   over the template ids the request left behind.
//! - [`cmd`]: `logpress detect`. The half that touches the store: opens
//!   files, reads the clock, writes output.
//!
//! See `docs/adr/0005-detect-sits-above-query.md` for why this crate sits
//! here.

#![cfg_attr(
    not(test),
    deny(
        clippy::panic,
        clippy::todo,
        clippy::unimplemented,
        clippy::dbg_macro,
        clippy::mem_forget,
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::too_many_lines,
        clippy::cognitive_complexity,
        unreachable_pub
    )
)]

pub mod baseline;
pub mod cmd;
pub mod findings;
pub mod fingerprint;
pub mod rules;
