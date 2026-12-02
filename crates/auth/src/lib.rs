//! Credentials: a forwarding sender's secret, the proof it makes over a
//! receiver's one-time challenge, checking that proof, and the query API's
//! bearer token.
//!
//! A forwarder's declared identity is authenticated here, not merely
//! recorded, or anything reaching the ingest port could send blocks under
//! any name.
//!
//! # Why a challenge, and not a token
//!
//! There is no TLS on this connection, so a bearer token in the clear would
//! be replayable from one observed handshake. The secret never crosses the
//! wire instead: the receiver sends a one-time nonce, the sender returns
//! HMAC-SHA256 over it, and a recorded proof is worthless against the next
//! connection.
//!
//! Two limits, both inherited from SCRAM and recorded in `SECURITY.md`: a
//! relayed proof authenticates an impostor until the connection closes, and a
//! captured proof plus the receiver's stored hash recovers `client_key`,
//! which mints proofs forever. Encrypting the hop closes both; see
//! `docs/TOPOLOGY.md` § *Encrypting the hop*.
//!
//! Three frames, not two, because the sender speaks first: a credential in
//! its first frame could only be a static secret, with nothing yet to bind
//! it to.
//!
//! # Why the secret is stored hashed, and why that needs more than one hash
//!
//! Like the query token, the secret lives in a file instead of config, so it
//! cannot land in a commit or in `ps`. It is also stored as a hash, never in
//! the clear, because `meta.db` is what a backup copies; the secret exists in
//! the clear only once, when minted and printed.
//!
//! **HMAC verification needs the key.** If the stored value were the HMAC key
//! itself, a copied `meta.db` would authenticate as well as the secret does.
//! So the credential is split the way PostgreSQL's SCRAM-SHA-256 splits it:
//!
//! ```text
//!   secret       32 random bytes from the OS. Printed once. Never stored,
//!                never sent.
//!   client_key   SHA-256 over the secret. The sender derives it and keeps it.
//!   stored_key   SHA-256 over client_key. THIS is `forward_senders.secret_hash`.
//!
//!   sender:   proof = client_key XOR HMAC-SHA256(stored_key, nonce)
//!   receiver: client_key' = proof XOR HMAC-SHA256(stored_key, nonce)
//!             accept iff SHA-256(client_key') == stored_key
//! ```
//!
//! `stored_key` is enough to check a proof and not enough to make one, since
//! making one needs `client_key` and `stored_key` is a hash of it. A stolen
//! `meta.db` yields nothing that logs in, and neither does a recorded
//! handshake, since the nonce never repeats.
//!
//! No salt and no iteration count: the secret is 256 random bits from the OS,
//! so there is no dictionary to run and no work factor worth slowing down.
//!
//! # The query token is minted here and is not stored the same way
//!
//! The query token comes from the same generator but is written in plaintext
//! to the file the query API reads: it is a bearer token, so the file and
//! what the client presents are the same bytes, unlike the forwarding
//! secret's split verifier form.
//!
//! Minting it here guarantees two things a hand-typed token would not: 256
//! random bits, and a file created `0600` with `O_EXCL`, so it is never
//! world-readable by default and never silently overwrites a token still in
//! use. [`write_query_token`] is the only place either guarantee is made.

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

use anyhow::{bail, Context, Result};
use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};
use std::path::Path;

type HmacSha256 = Hmac<Sha256>;

/// Bytes of the shared secret: 256 bits, matching HMAC-SHA256's output width.
/// Longer buys nothing against it; shorter is the only part an attacker
/// could attack.
pub const SECRET_BYTES: usize = 32;

/// Bytes of the query API's bearer token, before hex: 256 bits.
///
/// Guessed at directly, not proved over a nonce, so width is its whole
/// defence; the throttle in front of the query API is the other half.
const QUERY_TOKEN_BYTES: usize = 32;

/// Bytes of the receiver's challenge: 256 bits, single-use.
///
/// A recorded proof is worthless because the nonce never repeats, not
/// because it is long.
pub const NONCE_BYTES: usize = 32;

/// Bytes of the proof an `AUTH` frame carries: one HMAC-SHA256 output, what
/// it is masked with.
pub const PROOF_BYTES: usize = 32;

/// A freshly minted credential. The secret is in the clear here and nowhere
/// else: the caller prints it once and drops it.
pub struct NewCredential {
    /// The name the sender presents: hex, `SENDER_ID_CHARS` wide.
    pub sender_id: String,
    /// The secret itself, for the operator to hand to the sender.
    pub secret: [u8; SECRET_BYTES],
    /// What the receiver stores in place of the secret.
    pub secret_hash: [u8; 32],
}

// `secret` is never printed: a value that reached a log line through `{:?}`
// would be a copy of it in the one place none is promised to exist.
impl std::fmt::Debug for NewCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NewCredential")
            .field("sender_id", &self.sender_id)
            .field("secret_hash", &self.secret_hash)
            .finish_non_exhaustive()
    }
}

/// Random bytes from the operating system.
///
/// Never derived from a clock or address: a predictable nonce lets an
/// attacker precompute a proof, and a predictable secret needs no attack at
/// all.
fn random_bytes<const N: usize>() -> Result<[u8; N]> {
    let mut out = [0u8; N];
    getrandom::fill(&mut out).context("reading randomness from the operating system")?;
    Ok(out)
}

/// A fresh challenge for one handshake.
pub fn nonce() -> Result<[u8; NONCE_BYTES]> {
    random_bytes()
}

/// Mint a bearer token for the query API.
///
/// Hex, like `sender_id`: it travels through HTTP headers, shells, YAML and
/// dashboards as text, and no hex character needs quoting, escaping or case
/// folding, so the token that arrives is the token that was minted.
pub fn mint_query_token() -> Result<String> {
    let raw: [u8; QUERY_TOKEN_BYTES] = random_bytes()?;
    Ok(logpress_util::fmt::format_hex(&raw))
}

/// Write a freshly minted query token to `path`, refusing to overwrite.
///
/// `create_new` maps to `O_EXCL` in the kernel, not an `exists()` check
/// followed by a write, closing the window where two concurrent writers both
/// see no file and one silently loses its token.
///
/// `0600` is set at creation, not `chmod` afterwards: a file world-readable
/// for the microsecond between the two was world-readable, and whatever read
/// it in that window won't announce itself. Unix-only, since the permission
/// bits are; other platforms get their own default.
pub fn write_query_token(path: &Path, token: &str) -> Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = match opts.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            bail!(
                "{} already exists, and this would have replaced the token it holds. \
                 Whatever is presenting that token would start being refused, and \
                 there is no copy of it here to put back. Remove the file yourself \
                 if that is what you meant, or name another path.",
                path.display()
            )
        }
        Err(e) => {
            return Err(e).with_context(|| format!("creating {}", path.display()));
        }
    };
    // A trailing newline: the reader trims it, and without one `cat` runs
    // the token into the next prompt.
    writeln!(f, "{token}").with_context(|| format!("writing {}", path.display()))?;
    f.sync_all()
        .with_context(|| format!("flushing {}", path.display()))?;
    Ok(())
}

/// Mint a credential. The secret is returned once and never stored in the clear.
pub fn mint() -> Result<NewCredential> {
    let raw: [u8; 12] = random_bytes()?;
    let sender_id =
        logpress_util::fmt::format_hex(&raw)[..logpress_config::SENDER_ID_CHARS].to_string();
    let secret: [u8; SECRET_BYTES] = random_bytes()?;
    Ok(NewCredential {
        secret_hash: hash_secret(&secret),
        sender_id,
        secret,
    })
}

/// Hash with a domain label in front of it.
///
/// Domain separation: the same bytes hashed for another purpose must not
/// collide with this, and a prefix cannot be added once stores exist.
fn tagged(domain: &[u8], bytes: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(domain);
    h.update(bytes);
    h.finalize().into()
}

/// What the sender derives from its secret and proves possession of.
///
/// Never stored by the receiver and never sent in the clear: it holds only
/// [`hash_secret`] of this, so a copied `meta.db` cannot authenticate.
fn client_key(secret: &[u8]) -> [u8; 32] {
    tagged(b"logpress/forward-client-key/v1", secret)
}

/// What `meta.db` stores in place of the secret.
///
/// A plain SHA-256 of the client key, not a password hash: the module docs
/// cover why no salt or work factor belongs here.
fn hash_secret(secret: &[u8]) -> [u8; 32] {
    stored_key(&client_key(secret))
}

/// The stored form of a client key. Split out because verification has the
/// client key and needs to arrive at the same value.
fn stored_key(client_key: &[u8; 32]) -> [u8; 32] {
    tagged(b"logpress/forward-secret/v1", client_key)
}

/// What the receiver masks the client key with, and unmasks it with.
///
/// HMAC, not a plain hash: the nonce is attacker-visible, and HMAC's
/// security does not depend on which of its two inputs an attacker controls.
#[allow(
    clippy::expect_used,
    reason = "`new_from_slice` errors only for key lengths HMAC cannot take, and HMAC takes any"
)]
fn signature(stored_key: &[u8; 32], nonce: &[u8]) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(stored_key).expect("HMAC accepts any key length");
    mac.update(b"logpress/forward-auth/v1");
    mac.update(nonce);
    mac.finalize().into_bytes().into()
}

/// The proof a sender returns for a challenge.
///
/// The secret never appears in the output and cannot be recovered from it:
/// the client key is masked by a value that changes with every nonce.
pub fn prove(secret: &[u8], nonce: &[u8]) -> [u8; PROOF_BYTES] {
    let ck = client_key(secret);
    let sig = signature(&stored_key(&ck), nonce);
    let mut out = [0u8; PROOF_BYTES];
    for i in 0..PROOF_BYTES {
        out[i] = ck[i] ^ sig[i];
    }
    out
}

/// Whether a proof is one this stored hash would accept for this nonce.
///
/// Takes the *stored* hash, because that is all the receiver has: this
/// function can tell a right proof from a wrong one and still can't produce
/// one, so neither can anyone who steals the database it reads from.
///
/// Constant time in the comparison, so a wrong guess can't reveal how much of
/// it was right. The length check is not a leak: a proof's width is public
/// and fixed by the protocol.
pub fn verify(stored_hash: &[u8], nonce: &[u8], offered: &[u8]) -> bool {
    let Ok(stored): std::result::Result<[u8; 32], _> = stored_hash.try_into() else {
        return false;
    };
    if offered.len() != PROOF_BYTES {
        return false;
    }
    let sig = signature(&stored, nonce);
    let mut ck = [0u8; 32];
    for i in 0..PROOF_BYTES {
        ck[i] = offered[i] ^ sig[i];
    }
    constant_time_eq(&stored_key(&ck), &stored)
}

/// Equality that does not leak how far it got.
///
/// A byte-wise compare that stops at the first difference leaks one byte of
/// the guess per request, enough to recover a token. This accumulates every
/// difference instead, so timing depends on the length compared and never on
/// the secret, and a wrong-length guess times the same as a wrong-value one.
///
/// Total for every input, including empty slices, so its safety does not
/// depend on an invariant a caller upholds elsewhere.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff: u64 = (a.len() ^ b.len()) as u64;
    for (i, x) in a.iter().enumerate() {
        // `b` is never empty in practice, but the modulo keeps this total
        // instead of panicking, and an empty `b` still fails above on length.
        if b.is_empty() {
            return false;
        }
        diff |= (x ^ b[i % b.len()]) as u64;
    }
    diff == 0
}

/// Parse hex back to bytes, refusing anything that is not exactly hex.
pub fn unhex(s: &str) -> Result<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        bail!("expected an even number of hex characters, got {}", s.len());
    }
    (0..s.len())
        .step_by(2)
        .map(|i| {
            u8::from_str_radix(&s[i..i + 2], 16)
                .with_context(|| format!("{:?} is not hex", &s[i..i + 2]))
        })
        .collect()
}

/// Read a sender's secret from the file `forward.secret_file` names.
///
/// A file, not a config key: `SECURITY.md` requires this for the same reason
/// as the query token, since a secret in `logpress.toml` lands in a commit
/// and one on a command line lands in `ps`. Whitespace is trimmed since the
/// value is typically pasted from a single line with a trailing newline.
pub fn load_secret(path: &Path) -> Result<[u8; SECRET_BYTES]> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading forward.secret_file {}", path.display()))?;
    let bytes = unhex(text.trim())
        .with_context(|| format!("forward.secret_file {} is not hex", path.display()))?;
    bytes.as_slice().try_into().map_err(|_| {
        anyhow::anyhow!(
            "forward.secret_file {} holds {} bytes; a logpress secret is {SECRET_BYTES}. \
             `logpress auth add` prints the whole line to put in it.",
            path.display(),
            bytes.len()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Random ids, not sequential, so knowing one says nothing about the next.
    #[test]
    fn minting_twice_gives_two_different_credentials() {
        let a = mint().expect("mint");
        let b = mint().expect("mint");
        assert_ne!(a.sender_id, b.sender_id);
        assert_ne!(a.secret, b.secret);
        assert_eq!(a.sender_id.len(), logpress_config::SENDER_ID_CHARS);
    }

    /// Guards the silent failure mode: a leaked `meta.db` must not be usable.
    #[test]
    fn the_stored_hash_is_not_the_secret() {
        let c = mint().expect("mint");
        assert_ne!(&c.secret_hash[..], &c.secret[..]);
        assert_eq!(c.secret_hash, hash_secret(&c.secret));
        assert_ne!(hash_secret(&c.secret), hash_secret(&[0u8; SECRET_BYTES]));
    }

    #[test]
    fn constant_time_eq_agrees_with_equality() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
        assert!(!constant_time_eq(b"", b"abc"));
        assert!(!constant_time_eq(b"abc", b""));
        assert!(constant_time_eq(b"", b""));
    }

    /// The property the whole three-frame shape exists for.
    #[test]
    fn a_proof_verifies_against_the_stored_hash_and_not_against_another_nonce() {
        let c = mint().expect("mint");
        let n1 = nonce().expect("nonce");
        let n2 = nonce().expect("nonce");
        assert!(verify(&c.secret_hash, &n1, &prove(&c.secret, &n1)));
        assert!(
            !verify(&c.secret_hash, &n2, &prove(&c.secret, &n1)),
            "a recorded proof must be worth nothing against the next connection"
        );
        let other = mint().expect("mint");
        assert!(
            !verify(&c.secret_hash, &n1, &prove(&other.secret, &n1)),
            "one sender's secret must not authorise another's credential"
        );
    }

    /// A copied `meta.db` holds enough to check a proof, not enough to make
    /// one. The wrong implementation (store the hash, use it as the HMAC key)
    /// passes every other test here and fails only this one.
    #[test]
    fn the_stored_hash_cannot_be_used_to_authenticate() {
        let c = mint().expect("mint");
        let n = nonce().expect("nonce");
        // Everything a thief who copied the table has: the id and the hash.
        // Both plausible forgeries from it are refused.
        assert!(!verify(&c.secret_hash, &n, &prove(&c.secret_hash, &n)));
        assert!(!verify(
            &c.secret_hash,
            &n,
            &signature_from(&c.secret_hash, &n)
        ));
    }

    /// What `prove` would return if the stored hash *were* the client key.
    fn signature_from(stored: &[u8; 32], nonce: &[u8]) -> [u8; 32] {
        signature(stored, nonce)
    }

    /// Refused outright, not compared against a truncated expectation.
    #[test]
    fn a_proof_of_the_wrong_width_is_refused() {
        let c = mint().expect("mint");
        let n = nonce().expect("nonce");
        let good = prove(&c.secret, &n);
        assert!(!verify(&c.secret_hash, &n, &good[..31]));
        assert!(!verify(
            &c.secret_hash,
            &n,
            &[good.as_slice(), &[0]].concat()
        ));
        assert!(!verify(&c.secret_hash, &n, &[]));
        // A stored hash of the wrong width, as a corrupt row would look.
        assert!(!verify(&c.secret_hash[..31], &n, &good));
    }

    #[test]
    fn a_nonce_does_not_repeat() {
        let a = nonce().expect("nonce");
        let b = nonce().expect("nonce");
        assert_ne!(a, b);
        assert_eq!(a.len(), NONCE_BYTES);
    }

    #[test]
    fn only_a_minted_shape_is_accepted_as_a_sender_id() {
        assert!(logpress_config::is_sender_id(
            &mint().expect("mint").sender_id
        ));
        assert!(!logpress_config::is_sender_id(""));
        assert!(!logpress_config::is_sender_id("0123456789abcde"));
        assert!(!logpress_config::is_sender_id("0123456789abcdef0"));
        assert!(!logpress_config::is_sender_id("0123456789ABCDEF"));
        assert!(!logpress_config::is_sender_id("0123456789abcdeg"));
    }

    #[test]
    fn a_secret_file_round_trips_through_hex_and_whitespace() {
        let c = mint().expect("mint");
        let f = tempfile::NamedTempFile::new().expect("temp file");
        std::fs::write(
            f.path(),
            format!("{}\n", logpress_util::fmt::format_hex(&c.secret)),
        )
        .unwrap();
        assert_eq!(load_secret(f.path()).expect("load"), c.secret);

        std::fs::write(f.path(), "not hex at all").unwrap();
        assert!(load_secret(f.path()).is_err());
        std::fs::write(f.path(), "00ff").unwrap();
        let e = load_secret(f.path()).expect_err("too short");
        assert!(
            format!("{e:#}").contains("2 bytes"),
            "the error must say what it found: {e:#}"
        );
    }

    #[test]
    fn a_minted_query_token_is_random_and_the_full_width() {
        let a = mint_query_token().expect("mint");
        let b = mint_query_token().expect("mint");
        assert_ne!(a, b);
        assert_eq!(a.len(), QUERY_TOKEN_BYTES * 2);
        assert!(
            a.bytes()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
            "a bearer token is compared as text and travels in a header, so it \
             must hold nothing a shell, YAML or a proxy would touch: {a}"
        );
    }

    /// Overwriting has no undo: whatever held the old token starts being
    /// refused, with no copy of it left to restore.
    #[test]
    fn minting_refuses_to_replace_a_token_that_is_already_there() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("query.token");

        let first = mint_query_token().expect("mint");
        write_query_token(&path, &first).expect("write the first token");

        let second = mint_query_token().expect("mint");
        let e = write_query_token(&path, &second).expect_err("the second must be refused");
        let m = format!("{e:#}");
        assert!(m.contains("already exists"), "{m}");
        assert!(m.contains(&path.display().to_string()), "{m}");

        // Untouched: `a_minted_token_is_accepted_and_a_wrong_one_is_not` checks
        // that the query API loads this file back as exactly this token.
        let on_disk = std::fs::read_to_string(&path).expect("read it back");
        assert_eq!(on_disk.trim(), first);
    }

    /// `0600` at creation: enforced in code, not left as an instruction an
    /// operator could skip.
    #[cfg(unix)]
    #[test]
    fn a_minted_token_file_is_readable_only_by_its_owner() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("query.token");
        write_query_token(&path, &mint_query_token().expect("mint")).expect("write");
        let mode = std::fs::metadata(&path).expect("stat").permissions().mode();
        assert_eq!(
            mode & 0o777,
            0o600,
            "a query token readable by anyone on the host is the whole corpus \
             readable by anyone on the host; got {:o}",
            mode & 0o777
        );
    }

    #[test]
    fn hex_is_two_lowercase_characters_a_byte() {
        assert_eq!(
            logpress_util::fmt::format_hex(&[0x00, 0x0f, 0xa5, 0xff]),
            "000fa5ff"
        );
        let c = mint().expect("mint");
        let s = logpress_util::fmt::format_hex(&c.secret);
        assert_eq!(s.len(), SECRET_BYTES * 2);
        assert!(
            s.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
            "a sender_id is compared as text, so the case must not vary"
        );
    }
}
