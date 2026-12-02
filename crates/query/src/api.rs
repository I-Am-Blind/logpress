//! The query API: `logpress query --json`, over HTTP, with a credential.
//!
//! A server of its own, not a route on the ingest port (which commits to a
//! 200 meaning fsynced) or a frame on the SDK's wire protocol (fire-and-forget
//! batches plus a positional ack). Runs against `Store::open_readonly`, which
//! takes no writer lock, so it can run as a separate process against the
//! same directory.
//!
//! # Body
//!
//! Byte-identical to `logpress query --json`: rows via [`write_row`], the
//! trailing aggregate via [`write_summary`], only when one was asked for.
//! Sent as `Transfer-Encoding: chunked`, so the first row goes out before
//! the last one is found.
//!
//! # Cursor
//!
//! The one parameter the CLI has no flag for: `cursor` resumes a page.
//! Opt-in, so a query without one gets rows and nothing else, which NDJSON
//! readers are written against. See [`Position`](query::scan::Position) for
//! why it is a block and row ordinal, not a timestamp, and `fingerprint`
//! for what stops a client reusing one against a different query.
//!
//! # Non-query routes
//!
//! `/healthz`, `/readyz`, `/metrics`, all `GET`. `/healthz` is exempt from
//! the credential; see `exempt_from_credential`. None of the three say
//! anything about the ingest agent, a different process; see [`health`]
//! before wiring a probe to either.
//!
//! # Errors
//!
//! Before the first byte, an error is an HTTP status with a sentence. After
//! it, the status is already sent, so an error is a final
//! `{"_error": "..."}` line; a clean end of body with no `_error` means the
//! whole answer arrived.
//!
//! A gone cursor's block always lands on the first case: the scan writes
//! nothing while still looking for it. See `cursor_gone`.
//!
//! # Auth
//!
//! One bearer token from a file, compared in constant time; a wrong one is
//! throttled per address by [`throttle`]. No users, roles or tenants.
//! Binding a `tcp:` address without a token is refused.
//!
//! No TLS: run behind a reverse proxy that terminates it; see
//! `docs/TOPOLOGY.md`.
//!
//! # CORS
//!
//! Unreachable from a web page until `query.cors_allow_origin` names an
//! origin: a wildcard would let any page the operator visits read the
//! whole corpus through a reverse proxy that may already supply
//! `Authorization`. With one named, `OPTIONS` is answered above the auth
//! check and every response carries `Access-Control-Allow-Origin`; see
//! `State::preflight`.
//!
//! # Where code lives
//!
//! - `serve.rs`: the endpoint, the connection, and the loop over its requests
//! - `credential.rs`: who may ask, and with what
//! - `dispatch.rs`: which of them answers
//! - `request.rs`: the request as it arrived
//! - `parts.rs`: its fields, parsed once for both front ends
//! - `stream.rs`: the answer, written while it is still being found
//! - `render.rs`: a row, a bucket and a `_summary` line
//! - `cursor.rs`: resuming where a page stopped
//! - `status.rs`: `/healthz`, `/readyz`, `/metrics`

mod credential;
mod cursor;
mod dispatch;
mod parts;
mod render;
mod request;
mod serve;
mod status;
mod stream;

use credential::*;
use cursor::*;
use dispatch::*;
pub use parts::{FieldError, QueryParts, DEFAULT_LIMIT, DEFAULT_ORDER, DEFAULT_SINCE};
pub use render::{
    bucket_json, groups_ranked, has_summary, write_partial, write_row, write_summary,
};
use request::*;
pub use serve::Server;
use serve::*;
use status::*;
use stream::*;

use crate as query;
use crate::health;
use crate::throttle::{self, Reservation};
use anyhow::{Context, Result};
use logpress_config::Config;
use logpress_store::Store;
use logpress_util::time::format_time;
use logpress_wire::http1 as http;
use logpress_wire::transport;
use serde::Deserialize;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, Semaphore};

#[cfg(test)]
mod tests;
