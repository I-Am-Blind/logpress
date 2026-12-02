//! The sockets logpress accepts telemetry on, and the one it sends blocks out of.
//!
//! - [`net`]: the SDK's own protocol, a listener for the connections that
//!   carry it, and a forwarder for sealed blocks going upstream.
//! - [`otlp_receiver`]: OpenTelemetry, over HTTP and over gRPC, and the
//!   terms both accept a request on.
//!
//! Neither the formats nor the decoding are here. Framing, payload codecs, the
//! transport and HTTP/1.1 are `logpress-wire`; turning an OTLP request into
//! stored events is `logpress-otlp`. Both know nothing about a socket, which is
//! what lets a codec be tested without one.
//!
//! The direction inside is one way: `otlp_receiver` charges a request against
//! the same queue budget the listener does, and nothing under `net` names
//! `otlp_receiver`.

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

pub mod net;
pub mod otlp_receiver;
