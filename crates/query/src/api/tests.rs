//! Tests for the query API.
//!
//! Unit tests rather than a file under `tests/`: driving the server from here makes the
//! scan's own [`crate::QueryStats`] assertable, which the response body alone does not
//! show. Every request runs over `memory:`, so nothing binds a port or writes a socket
//! file.
//!
//! # Where code lives
//!
//! - `harness.rs` - the fixture, the transport, and the CLI these tests compare against
//! - `admission.rs` - the token, the throttle, the limits, the connection cap
//! - `cors.rs` - preflight and origin
//! - `damage.rs` - answering past a block that cannot be read
//! - `front_ends.rs` - the same query built from an HTTP request and from argv
//! - `health.rs` - liveness, readiness, metrics
//! - `identity.rs` - the two front ends, byte for byte
//! - `paging.rs` - the cursor, and resuming with it
//! - `refusals.rs` - what an unanswerable request is told
//! - `streaming.rs` - the first byte, a client hanging up, an error mid-stream
//! - `summary.rs` - the `_summary` object, and the measurements in it

mod admission;
mod cors;
mod damage;
mod front_ends;
mod harness;
mod health;
mod identity;
mod paging;
mod refusals;
mod streaming;
mod summary;

use harness::*;
use summary::*;

use super::*;
use logpress_ingest as ingest;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::OnceLock;
use std::time::Instant;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The token the auth tests use. Long enough that a truncation is a truncation.
const TOKEN: &str = "s3cret-token-for-the-tests";

/// Covers the whole fixture, whose timestamps are fixed by `ingest-file`.
const ALL: &str = "2023-11-14T00:00:00Z";
