//! The two tasks that own a socket.
//!
//! - [`listener`] accepts SDK connections and hands the records on them to the
//!   writer.
//! - [`forwarder`] is the other direction: sealed blocks going out to a
//!   collector.
//!
//! The formats they speak are not here. Framing, payload decoding, the
//! transport and HTTP/1.1 are `logpress-wire`, which knows nothing about
//! either of these tasks and is where a codec can be tested without one.
//!
//! Nothing is re-exported: [`listener::Listener`] wraps
//! `logpress_wire::transport::Listener` (same name, one inside the other),
//! so a glob would be ambiguous, and spelling out which of the two a caller
//! means is worth more than the saved keystrokes.

pub mod forwarder;
pub mod listener;
