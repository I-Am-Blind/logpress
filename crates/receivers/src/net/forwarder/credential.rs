//! The credential forwarding is done under.

use super::*;

/// The credential forwarding is done under.
///
/// Resolved once at startup, not per connection, so a missing or unreadable
/// secret file is a start-up failure and not a surprise on the first
/// reconnect at 3am. `Config::validate` has already refused an upstream with
/// no credential named, so the two `context` cases below are unreachable
/// from a configured path and exist so a future caller gets a sentence
/// instead of an unwrap.
pub struct Credential {
    pub sender_id: String,
    pub(super) secret: [u8; logpress_auth::SECRET_BYTES],
}

// The secret is not printed, for the reason `logpress_auth`'s own credential
// type gives: a `{:?}` that reached a log line would be the one copy of it
// the design promises does not exist. The `sender_id` is public by
// construction (it crosses the wire in the clear on every handshake), so it
// prints.
impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credential")
            .field("sender_id", &self.sender_id)
            .finish_non_exhaustive()
    }
}

impl Credential {
    /// Read `forward.sender_id` and `forward.secret_file`.
    pub fn load(cfg: &logpress_config::Forward) -> Result<Credential> {
        let sender_id = cfg
            .sender_id
            .clone()
            .context("forward.sender_id is not set")?;
        let path = cfg
            .secret_file
            .as_ref()
            .context("forward.secret_file is not set")?;
        Ok(Credential {
            sender_id,
            secret: logpress_auth::load_secret(path)?,
        })
    }
}
