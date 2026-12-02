//! Finding the file, reading it, and saying what is wrong with it.
//!
//! Discovery is three candidates and no search: `--config <path>` if given,
//! else `./logpress.toml`, else `/etc/logpress/logpress.toml`, else the
//! built-in defaults. A missing file is fine; a malformed one is always an
//! error.
//!
//! Parsing runs twice over the same text when a profile is named: a profile
//! must be merged before serde fills the gaps, and an error must point into
//! the text the reader actually wrote.

use anyhow::{anyhow, bail, Context, Result};
use std::path::{Path, PathBuf};

use super::profiles::merge_tables;
use super::{profile_table, Config, SetByALayer};
use super::{LOCAL_CONFIG_FILE, SYSTEM_CONFIG_FILE};

/// Did the file write `section.key` at all, whatever it wrote there?
///
/// The question serde cannot answer afterwards, and the one
/// [`Config::use_collector_defaults`] turns on. A value equal to the default
/// counts: writing a setting down is the act this asks about, not the value it
/// was given.
fn has_key(t: &toml::Table, section: &str, key: &str) -> bool {
    t.get(section).and_then(|s| s.get(key)).is_some()
}

impl Config {
    /// Find and load a config file. Returns the config and the file it came
    /// from, or `None` when no file was found and the defaults are in use.
    ///
    /// A missing file is fine. A file that exists but does not parse, or parses
    /// into values that cannot work, is an error.
    pub fn discover(explicit: Option<&Path>) -> Result<(Config, Option<PathBuf>)> {
        if let Some(p) = explicit {
            if !p.is_file() {
                bail!("--config {} : no such file", p.display());
            }
            let p = absolute(p);
            return Ok((Config::from_file(&p)?, Some(p)));
        }
        for cand in [
            PathBuf::from(LOCAL_CONFIG_FILE),
            PathBuf::from(SYSTEM_CONFIG_FILE),
        ] {
            if cand.is_file() {
                // Absolute, since "logpress.toml" in an error message does
                // not say which one was picked up.
                let cand = absolute(&cand);
                let cfg = Config::from_file(&cand)?;
                return Ok((cfg, Some(cand)));
            }
        }
        Ok((Config::default(), None))
    }

    pub fn from_file(path: &Path) -> Result<Config> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading config file {}", path.display()))?;
        Config::parse(&text, Some(path))
    }

    /// Parse TOML text. `origin` only shapes the error message.
    pub fn parse(text: &str, origin: Option<&Path>) -> Result<Config> {
        let where_ = origin
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "<config>".to_string());
        // Merged before deserializing: after serde fills gaps with Default,
        // an explicit value equal to the default looks the same as absent.
        let user: toml::Table = toml::from_str(text).map_err(|e| parse_error(&where_, text, &e))?;
        let profile = user
            .get("profile")
            .and_then(|p| p.get("name"))
            .and_then(|n| n.as_str());

        // Read here, the last point where "the file said nothing" and "the
        // file said the default" are still different things. See [`SetByALayer`].
        let set = SetByALayer {
            socket: has_key(&user, "server", "socket"),
            data_dir: has_key(&user, "server", "data_dir"),
        };

        // No profile: deserialize the caller's own text, so a toml error's
        // span points into the file the user actually wrote.
        let Some(name) = profile else {
            let mut cfg: Config =
                toml::from_str(text).map_err(|e| parse_error(&where_, text, &e))?;
            cfg.set = set;
            cfg.validate()
                .map_err(|e| e.context(format!("invalid configuration in {where_}")))?;
            return Ok(cfg);
        };

        // One line, not a context chain, so "unknown profile" is not the
        // half the reader has to scroll for.
        let mut base = profile_table(name).map_err(|e| anyhow::anyhow!("{where_}: {e}"))?;
        merge_tables(&mut base, user);
        // Re-serialized and re-parsed, not deserialized from the Value, so a
        // type error still names the key (its span points into the merged text).
        let merged_text = toml::to_string(&base).unwrap_or_default();
        let mut cfg: Config =
            toml::from_str(&merged_text).map_err(|e| parse_error(&where_, &merged_text, &e))?;
        cfg.set = set;
        cfg.validate()
            .map_err(|e| e.context(format!("invalid configuration in {where_}")))?;
        Ok(cfg)
    }
}

/// Best-effort absolute form of a path, for error messages only.
fn absolute(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

/// Turn a `toml` error into one that names the file and the offending key.
///
/// `toml`'s own message already carries the line and a snippet; what it does
/// not do is say which file, and for a type error it does not repeat the key.
/// Both are what an operator needs to fix it without guessing.
fn parse_error(where_: &str, text: &str, e: &toml::de::Error) -> anyhow::Error {
    match e.span().and_then(|s| key_at(text, s.start)) {
        Some(key) => anyhow!("{where_}: bad configuration key `{key}`\n\n{e}"),
        None => anyhow!("{where_}: not valid TOML\n\n{e}"),
    }
}

/// The key (or table header) on the line a byte offset falls in.
fn key_at(text: &str, off: usize) -> Option<String> {
    let off = off.min(text.len());
    let start = text[..off].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let end = text[start..]
        .find('\n')
        .map(|i| start + i)
        .unwrap_or(text.len());
    let line = text[start..end].trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    if line.starts_with('[') {
        return Some(line.trim_matches(['[', ']'].as_slice()).to_string());
    }
    let key = line
        .split('=')
        .next()?
        .trim()
        .trim_matches('"')
        .trim_matches('\'');
    (!key.is_empty()).then(|| key.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_partial_section_keeps_the_other_defaults() {
        let c = Config::parse("[storage]\nzstd_level = 12\n", None).unwrap();
        assert_eq!(c.storage.zstd_level, 12);
        assert_eq!(c.storage.block_events, 262_144);
        assert_eq!(c.mining.depth, 4);
    }

    #[test]
    fn unknown_key_is_rejected_and_named() {
        let e = Config::parse("[storage]\nzstd_levl = 3\n", Some(Path::new("/etc/x.toml")))
            .unwrap_err()
            .to_string();
        assert!(e.contains("/etc/x.toml"), "{e}");
        assert!(e.contains("zstd_levl"), "{e}");
        assert!(e.contains("unknown field"), "{e}");
    }

    #[test]
    fn unknown_section_is_rejected() {
        let e = Config::parse("[storag]\nzstd_level = 3\n", None)
            .unwrap_err()
            .to_string();
        assert!(e.contains("storag"), "{e}");
    }

    #[test]
    fn wrong_type_is_rejected_and_the_key_named() {
        let e = Config::parse(
            "[storage]\nblock_events = 1000\nzstd_level = \"seven\"\n",
            Some(Path::new("/etc/x.toml")),
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("/etc/x.toml"), "{e}");
        assert!(e.contains("zstd_level"), "{e}");
        assert!(e.contains("line 3"), "{e}");
    }

    #[test]
    fn syntactically_broken_toml_is_rejected() {
        let e = Config::parse("[storage\nzstd_level = 3\n", Some(Path::new("/etc/x.toml")))
            .unwrap_err()
            .to_string();
        assert!(e.contains("/etc/x.toml"), "{e}");
    }

    #[test]
    fn discovery_of_a_missing_explicit_file_is_an_error() {
        let e = Config::discover(Some(Path::new("/nonexistent/logpress.toml")))
            .unwrap_err()
            .to_string();
        assert!(e.contains("/nonexistent/logpress.toml"), "{e}");
    }

    #[test]
    fn key_at_finds_the_offending_line() {
        let t = "[storage]\nzstd_level = 3\n";
        assert_eq!(key_at(t, 0).as_deref(), Some("storage"));
        assert_eq!(key_at(t, 10).as_deref(), Some("zstd_level"));
    }
}
