//! General-purpose helpers: formatting, clocks, host limits, thread fan-out.
//!
//! - [`fmt`]: format numbers, byte counts and hex for display
//! - [`host`]: read the machine's host name from the OS
//! - [`limits`]: read physical memory and free disk space from the OS
//! - [`parallel`]: run a closure on N threads, results in input order
//! - [`stall`]: count a repeating failure so it is reported once, not each time
//! - [`time`]: read the clock, parse times and durations, convert civil dates
//!
//! What may be added here:
//! [`docs/adr/0001-a-utility-crate-and-what-may-live-in-it.md`][adr].
//!
//! [adr]: https://github.com/logpress/logpress/blob/main/docs/adr/0001-a-utility-crate-and-what-may-live-in-it.md

// Denied for the library, allowed in tests where `assert!` expands to `panic!`.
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

pub mod fmt;
pub mod host;
pub mod limits;
pub mod parallel;
pub mod stall;
pub mod time;
