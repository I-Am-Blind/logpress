//! The version string every logpress surface reports.
//!
//! One `&'static str` built at compile time from the release, the commit, the
//! working tree's cleanliness and the date. `build.rs` supplies the last three
//! and falls all three back to `unknown` outside a checkout.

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

/// The version string this build reports: release, commit, dirty flag, and date.
///
/// `build.rs` supplies the commit, dirty flag and date, each falling back to
/// `unknown` outside a checkout. The release is this crate's own `version`,
/// shared by every crate in the workspace and checked against the release tag
/// in `.github/workflows/ci.yml`.
pub const VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " (",
    env!("LP_GIT_SHA"),
    env!("LP_GIT_DIRTY"),
    " ",
    env!("LP_BUILD_DATE"),
    ")"
);
