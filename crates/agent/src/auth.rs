//! `logpress auth`: minting, listing and revoking forwarding credentials, and
//! writing the query API's bearer token to its file.
//!
//! What a credential is, what the receiver stores, and how a proof is made and
//! checked are `logpress_auth`. This module is the command around them: it
//! opens the store, writes the token file, and prints what the operator has to
//! copy.

use crate::AuthCmd;
use anyhow::{bail, Result};
use logpress_auth::{mint, mint_query_token, write_query_token};
use logpress_config::Config;
use logpress_store as store;

/// `logpress auth`.
///
/// Opens the store read-write for `add` and `revoke` because both mutate,
/// and read-only for `list` so it can run against a store a live agent owns.
/// `token` opens nothing: the query API's credential lives in a file, not in
/// `meta.db`, so minting one must work before any store exists, which is
/// when an operator is setting the agent up.
pub(crate) fn run(dir: &std::path::Path, cfg: &Config, what: AuthCmd) -> Result<()> {
    match what {
        AuthCmd::Token { file } => {
            let path = match file.or_else(|| cfg.query.auth_token_file.clone()) {
                Some(p) => p,
                None => bail!(
                    "no path to write the token to. Either set query.auth_token_file in \
                     logpress.toml and run this again, or name the file here: \
                     `logpress auth token /etc/logpress/query.token`."
                ),
            };
            let token = mint_query_token()?;
            write_query_token(&path, &token)?;
            // Printed as well as written: the operator needs it client-side.
            // Unlike `add`'s secret, this one is stored (the server compares
            // against it), so it isn't claimed to be unrecoverable.
            println!("token  {token}");
            println!();
            println!("Written to {} with mode 0600.", path.display());
            println!();
            if cfg.query.auth_token_file.as_deref() != Some(path.as_path()) {
                println!("Point the query API at it:");
                println!();
                println!("    # in its logpress.toml");
                println!("    [query]");
                println!("    auth_token_file = \"{}\"", path.display());
                println!();
            }
            println!("Clients send it as a header:");
            println!();
            println!("    curl -H \"Authorization: Bearer {token}\" \\");
            println!("         'http://127.0.0.1:8443/v1/query?since=1h'");
            println!();
            println!("The server reads this file at startup, so restart it after changing.");
            println!("Anyone who can read the file holds the whole corpus; there are no");
            println!("roles and no per-tenant view. See SECURITY.md.");
            Ok(())
        }
        AuthCmd::Add { label } => {
            let c = mint()?;
            let mut store = store::Store::open_with(dir, &cfg.storage)?;
            store.add_sender(&c.sender_id, &c.secret_hash, &label)?;
            // Printed once, here, and nowhere else: the store holds only a
            // SHA-256 of it, and no command can print it again.
            println!("sender_id  {}", c.sender_id);
            println!("secret     {}", logpress_util::fmt::format_hex(&c.secret));
            println!();
            println!("Give both to the sending agent:");
            println!();
            println!("    # in its logpress.toml");
            println!("    [forward]");
            println!("    upstream    = \"tcp:this-collector:4317\"");
            println!("    sender_id   = \"{}\"", c.sender_id);
            println!("    secret_file = \"/etc/logpress/forward.secret\"");
            println!();
            println!("    # and the secret line above, on its own, in that file:");
            println!(
                "    umask 077 && echo {} > /etc/logpress/forward.secret",
                logpress_util::fmt::format_hex(&c.secret)
            );
            println!();
            println!("The secret is not stored here and cannot be shown again.");
            println!("Lose it and revoke this credential, then add another.");
            Ok(())
        }
        AuthCmd::List { json } => {
            let store = store::Store::open_readonly(dir, &cfg.storage)?;
            let rows = store.senders()?;
            if json {
                let out: Vec<String> = rows
                    .iter()
                    .map(|r| {
                        format!(
                            r#"{{"sender_id":{},"label":{},"created_at":{},"revoked_at":{},"last_seen":{},"tenant":{}}}"#,
                            serde_json::to_string(&r.sender_id).unwrap_or_default(),
                            serde_json::to_string(&r.label).unwrap_or_default(),
                            r.created_at,
                            r.revoked_at.map(|v| v.to_string()).unwrap_or_else(|| "null".into()),
                            r.last_seen.map(|v| v.to_string()).unwrap_or_else(|| "null".into()),
                            serde_json::to_string(&r.tenant).unwrap_or_else(|_| "null".into()),
                        )
                    })
                    .collect();
                println!("[{}]", out.join(","));
                return Ok(());
            }
            if rows.is_empty() {
                println!("no senders registered");
                println!();
                println!("A network ingest endpoint refuses to bind until at least one exists.");
                println!("A forwarder that has none is refused before it sends a block.");
                println!(
                    "Add one with: logpress auth add --data {} --label \"<what it is for>\"",
                    dir.display()
                );
                return Ok(());
            }
            // No LAST SEEN column: `forward_senders.last_seen` is never
            // written, so it would always read "never". `--json` still
            // reports `"last_seen": null` to keep the output shape stable
            // for scripts.
            println!("{:<18} {:<10} LABEL", "SENDER ID", "STATE");
            for r in &rows {
                let state = if r.revoked_at.is_some() {
                    "revoked"
                } else {
                    "active"
                };
                println!("{:<18} {:<10} {}", r.sender_id, state, r.label);
            }
            Ok(())
        }
        AuthCmd::Revoke { sender_id } => {
            let mut store = store::Store::open_with(dir, &cfg.storage)?;
            match store.revoke_sender(&sender_id)? {
                true => {
                    println!("revoked {sender_id}");
                    println!("It is refused from its next connection onward; one already open is unaffected.");
                    Ok(())
                }
                // Not an error: revoking twice should be safe to run from a
                // script, and "no such active credential" is the state asked for.
                false => {
                    println!("no active credential {sender_id}");
                    Ok(())
                }
            }
        }
    }
}
