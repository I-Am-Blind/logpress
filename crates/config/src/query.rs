//! `[query]`: the read path, and the network API in front of it.
//!
//! Defaults here guard against a hostile caller as much as a slow machine:
//! the query API reads the whole stored corpus, so a network address, a
//! credential or a CORS origin is off until someone turns it on.
//!
//! Field order inside the struct is observable: `tests/config_example.rs`
//! reads a section's keys from serde's "expected one of" list, so fields are
//! not reordered for tidiness.

use serde::Deserialize;
use std::path::PathBuf;

use super::resolve_threads;

/// Largest query request body accepted. A query is a handful of short fields
/// and one that can be long, and 64 KiB of `contains` is already past useful.
pub const QUERY_MAX_BODY: usize = 64 * 1024;

/// Query connections held open at once, by default.
///
/// Derived, not chosen: 64 MiB divided by one connection's worst case,
/// [`logpress_wire::http1::MAX_HEAD`] plus [`QUERY_MAX_BODY`]. It moves if
/// either of those numbers changes.
///
/// Bounds connections the query server's admission semaphore cannot: that
/// semaphore counts only running queries, reached after a head is read and a
/// token checked, so a connection that sends nothing is invisible to it.
pub const QUERY_MAX_CONNECTIONS: usize =
    (64 << 20) / (logpress_wire::http1::MAX_HEAD + QUERY_MAX_BODY);

/// `[query]`: the read path, and the network API in front of it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Query {
    /// Threads used to decode blocks. 0 means one per available core, which is
    /// the default; decoding dominates a query and blocks are independent.
    pub threads: usize,
    /// Where the query API listens: `unix:/path.sock` or `tcp:host:port`.
    ///
    /// A Unix socket by default, matching ingest: filesystem permissions are
    /// the access control, and nothing is reachable off the host until someone
    /// asks for it. Binding a `tcp:` address requires `auth_token_file`; see
    /// [`Query::auth_token_file`].
    pub listen: String,
    /// File holding the bearer token the query API accepts.
    ///
    /// A file, not an inline token, so the credential stays out of a
    /// committed config file and out of what `ps` shows. Trimmed of
    /// surrounding whitespace, so `echo -n` and `echo` both work.
    ///
    /// Unset is allowed only for a local endpoint; binding a network address
    /// requires it.
    pub auth_token_file: Option<PathBuf>,
    /// Queries allowed to run at once. Further requests wait briefly and are
    /// then told to retry.
    ///
    /// A query saturates `threads` cores while it runs, so this multiplied by
    /// `threads` is how much of the machine the read path can take from the
    /// write path.
    pub max_concurrent: usize,
    /// Connections the query API holds open at once. Further ones get a
    /// `503` and are closed.
    ///
    /// Distinct from `max_concurrent`: that counts only running queries,
    /// reached after a request is read and its token checked. This also
    /// covers a connection that sends nothing at all.
    ///
    /// See [`QUERY_MAX_CONNECTIONS`] for the default's derivation.
    pub max_connections: usize,
    /// Refuse a query whose time range covers more blocks than this. `0`
    /// removes the bound.
    ///
    /// Needed by the network API, not the CLI: a huge `limit` costs no extra
    /// memory thanks to streaming, but still costs the whole scan, and here
    /// that is somebody else's CPU and disk.
    pub max_blocks_scanned: u64,
    /// Cache each sealed block's answer to a question, so asking it again
    /// reads no block. On by default. Env: `LOGPRESS_QUERY_CACHE`.
    ///
    /// The only `[query]` key with an environment variable: the escape hatch
    /// for a cold-against-warm measurement in one run with no config file.
    /// See [`Config::apply_env`](crate::Config::apply_env).
    ///
    /// Sealed blocks never change, so a cache hit is exactly the answer a
    /// rescan would give, not merely a fresh-enough one.
    pub result_cache: bool,
    /// Bytes the result cache may occupy under `<data_dir>/query-cache/`.
    ///
    /// Enforced by evicting the least-recently-used entries, not by refusing
    /// to store. `0` turns the cache off, same as `result_cache = false`.
    ///
    /// Separate from `retention.max_disk_bytes`, which bounds stored data;
    /// the two add up.
    pub result_cache_max_bytes: u64,
    /// The one web origin the query API answers, or `*` for any. Unset by
    /// default, which serves no CORS headers at all.
    ///
    /// Unset, not open: this endpoint returns every stored log line, and an
    /// open CORS origin behind a proxy that injects `Authorization` would let
    /// any site read the whole corpus from a logged-in browser.
    ///
    /// A single value, sent verbatim as `Access-Control-Allow-Origin`; a
    /// deployment serving multiple origins already needs a reverse proxy,
    /// which is where a list belongs.
    pub cors_allow_origin: Option<String>,
}

/// Default query socket, distinct from the ingest socket so the two can be
/// given different filesystem permissions.
pub(crate) const DEFAULT_QUERY_SOCKET: &str = "/tmp/logpress-query.sock";

impl Default for Query {
    fn default() -> Self {
        Query {
            threads: 0,
            listen: DEFAULT_QUERY_SOCKET.to_string(),
            auth_token_file: None,
            max_concurrent: 4,
            max_connections: QUERY_MAX_CONNECTIONS,
            // ~1B events at the default `storage.block_events`: a ceiling
            // against a hostile request, not a typical query's budget.
            max_blocks_scanned: 4_096,
            result_cache: true,
            // 256 MiB: small next to a store's data, large next to what it
            // caches (rendered pages and counts, not whole blocks).
            result_cache_max_bytes: 256 << 20,
            // No CORS headers at all. See the field.
            cors_allow_origin: None,
        }
    }
}

impl Query {
    /// Threads to actually spawn for a scan, resolving 0 to the machine's
    /// parallelism.
    pub fn effective_threads(&self) -> usize {
        resolve_threads(self.threads)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Config;

    #[test]
    fn the_query_api_defaults_to_a_local_socket_with_no_credential() {
        let q = Query::default();
        assert_eq!(q.listen, DEFAULT_QUERY_SOCKET);
        assert!(!logpress_wire::transport::Endpoint::parse(&q.listen)
            .unwrap()
            .is_network());
        assert!(q.auth_token_file.is_none());
        // Returns every stored log line, so an open CORS origin is a
        // decision someone makes, not a default.
        assert!(q.cors_allow_origin.is_none());
    }

    #[test]
    fn the_query_api_keys_are_read_from_the_file() {
        let c = Config::parse(
            r#"
            [query]
            listen = "tcp:0.0.0.0:9797"
            auth_token_file = "/etc/logpress/query.token"
            max_concurrent = 2
            max_blocks_scanned = 128
            "#,
            None,
        )
        .unwrap();
        assert_eq!(c.query.listen, "tcp:0.0.0.0:9797");
        assert_eq!(
            c.query.auth_token_file,
            Some(PathBuf::from("/etc/logpress/query.token"))
        );
        assert_eq!(c.query.max_concurrent, 2);
        assert_eq!(c.query.max_blocks_scanned, 128);
    }

    #[test]
    fn a_misspelled_query_key_is_refused() {
        let e = Config::parse("[query]\nmax_concurent = 2\n", None)
            .unwrap_err()
            .to_string();
        assert!(e.contains("max_concurent"), "{e}");
    }

    /// The default is a division of two figures stated elsewhere, so it has to
    /// stay equal to that division and not to the number it happens to be.
    #[test]
    fn the_query_connection_cap_is_a_division_and_not_a_number() {
        const BUDGET: usize = 64 << 20;
        let per_conn = logpress_wire::http1::MAX_HEAD + QUERY_MAX_BODY;
        assert!(
            QUERY_MAX_CONNECTIONS * per_conn <= BUDGET,
            "the cap admits more buffer than the budget allows"
        );
        assert!(
            (QUERY_MAX_CONNECTIONS + 1) * per_conn > BUDGET,
            "the cap is not the most that fits, so it was rounded rather than divided"
        );
        // Pinned, so moving MAX_HEAD or QUERY_MAX_BODY moves this too instead
        // of silently changing how many callers the server holds.
        assert_eq!(QUERY_MAX_CONNECTIONS, 819);
        assert_eq!(
            Config::default().query.max_connections,
            QUERY_MAX_CONNECTIONS
        );
    }
}
