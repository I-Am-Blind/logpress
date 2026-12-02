//! The bearer token: which requests are exempt from it, how it is
//! compared, and where it is read from.

use super::*;

/// The one route the bearer token does not cover: `GET /healthz`.
///
/// Discloses nothing: the body is the fixed string [`health::LIVE_BODY`],
/// the handler touches no file and takes no lock, and a 401 here would
/// itself disclose that the service authenticates requests.
///
/// A credential would also make the probe less reliable: Kubernetes can
/// only carry a probe header as a literal value in the pod spec, so a
/// gated probe means the query token in a manifest, and a liveness probe
/// that can fail on a credential turns a rotated token into a restart
/// loop on a process answering queries fine.
///
/// `/readyz` and `/metrics` stay behind the token, since unlike this
/// route they do disclose (`server.data_dir`, log volume).
///
/// Must stay the same shape as the `("GET", "/healthz")` arm of
/// [`handle_request`], which is where the route is actually served.
pub(super) fn exempt_from_credential(head: &http::Head) -> bool {
    head.method == "GET" && head.path == "/healthz"
}

/// Whether the request carries the configured token.
///
/// With no token configured there is nothing to check, which [`Server::bind`]
/// only permits for a local endpoint where filesystem permissions are the
/// access control, the same posture as the ingest socket.
pub(super) fn authorised(head: &http::Head, state: &State) -> bool {
    let Some(expected) = &state.token else {
        return true;
    };
    let Some(raw) = head.authorization.as_deref() else {
        return false;
    };
    const SCHEME: &str = "Bearer";
    // The scheme name is case-insensitive; the token is not.
    let Some(named) = raw.get(..SCHEME.len()) else {
        return false;
    };
    if !named.eq_ignore_ascii_case(SCHEME) {
        return false;
    }
    logpress_auth::constant_time_eq(raw[SCHEME.len()..].trim_start().as_bytes(), expected)
}

/// Read `query.auth_token_file`, if one was named.
///
/// Whitespace around the token is trimmed, so a file written with `echo` works
/// as well as one written with `echo -n`.
pub(super) fn load_token(cfg: &Config) -> Result<Option<Vec<u8>>> {
    let Some(path) = &cfg.query.auth_token_file else {
        return Ok(None);
    };
    let raw = std::fs::read(path)
        .with_context(|| format!("reading query.auth_token_file {}", path.display()))?;
    let token = raw.trim_ascii();
    if token.is_empty() {
        anyhow::bail!(
            "query.auth_token_file {} is empty, and an empty token would admit every request",
            path.display()
        );
    }
    Ok(Some(token.to_vec()))
}
