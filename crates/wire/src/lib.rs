//! The formats logpress speaks over a socket, and the socket itself.
//!
//! - [`transport`]: listen on and connect to a Unix socket, a TCP port or an
//!   in-memory pipe, behind one `Endpoint`, `Stream` and `Listener`
//! - [`proto`]: the SDK protocol, framing and payload decoding
//! - [`forward`]: the fleet protocol, one instance sending sealed blocks to
//!   another
//! - [`outbound`]: a block on its way out, and the frame built from a sealed
//!   one
//! - [`templates`]: the SDK template format, rendering a record's line
//! - [`http1`]: HTTP/1.1, reduced to what is needed to serve a request
//!
//! Everything is generic over `AsyncRead + AsyncWrite`, so a codec can be
//! tested over a duplex pipe without opening a port.
//!
//! [`proto`] and [`forward`] are separate protocols that share only their
//! framing. `docs/WIRE.md` is the normative definition of [`proto`]; this crate
//! is the implementation, and where the two disagree the document is right.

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

pub mod forward;
pub mod http1;
pub mod outbound;
pub mod proto;
pub mod templates;
pub mod transport;
