//! The outbound side: sending sealed blocks to another logpress instance.
//!
//! Runs as one task, independent of ingest, so a collector that is slow,
//! unreachable or refusing has no effect on the SDK clients connected here.
//!
//! Nothing is lost by dropping a block from the send queue: the block is
//! already in the local store, and dropping one costs a re-read, not the
//! data, since the queue is only a cache of blocks that are already durable.
//!
//! That re-read is not optional. The receiver's resume mark is cumulative:
//! it names the highest sequence durably accepted, and the sender resumes
//! from there. If a dropped block is never read back and re-offered, the
//! mark still advances past it on the next acknowledgement, and the
//! receiver ends up believing it holds a complete sequence while block N is
//! silently missing: a wrong answer, not an error. See `session`'s backfill.
//!
//! Where code lives:
//!
//! - `queue.rs`: the byte budget the send queue is held to
//! - `credential.rs`: the credential forwarding is done under
//! - `task.rs`: the task, started once and reconnecting
//! - `connection.rs`: one connection, from handshake until it fails
//! - `backfill.rs`: asking the writer to rebuild one block
//! - `frames.rs`: what this side writes and reads on the wire

mod backfill;
mod connection;
mod credential;
mod frames;
mod queue;
mod task;

pub use credential::Credential;
pub use task::spawn;

use backfill::*;
use connection::*;
use frames::*;
use queue::*;

use anyhow::{Context, Result};
use logpress_ingest::{ForwardState, Msg, SendQueue};
use logpress_util::fmt::format_hex;
use logpress_wire::forward;
use logpress_wire::outbound::Outbound;
use logpress_wire::proto::{self, Capabilities, FrameDecoder, Hello};
use logpress_wire::transport::{self, Endpoint};
use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};

#[cfg(test)]
mod tests;
