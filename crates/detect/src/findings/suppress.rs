//! The rules a person marked known-noisy, and the file they survive a
//! restart in.

use super::*;
use std::io::{BufRead, BufWriter, Write};
use std::path::Path;

/// One thing a person has marked known-noisy.
#[derive(Clone, Debug, PartialEq)]
pub struct Rule {
    /// The service to silence, or [`ANY_SERVICE`] for all of them.
    pub service: u32,
    /// The subject to silence, or [`ANY_SUBJECT`] for every subject in that
    /// service.
    pub subject: u64,
    /// Why, in the person's own words. Required: a rule with no reason is one
    /// nobody can ever safely remove.
    pub reason: String,
    pub created_nanos: u64,
    /// When it stops applying, or 0 for never.
    pub expires_nanos: u64,
}

/// Everything a person has marked known-noisy, and the file it survives in.
///
/// Rules are matched linearly. That is the right shape for the size this gets
/// to: a rule is written by a human, so there are tens of them, not millions,
/// and a linear scan over tens of `(u32, u64)` pairs costs less than the hash.
#[derive(Clone, Debug, Default)]
pub struct Suppressions {
    pub(super) rules: Vec<Rule>,
}

/// First line of a suppression file. Present so a future format change is a
/// readable error rather than a silently mis-parsed rule.
const SUPPRESSIONS_HEADER: &str = "logpress-suppressions 1";

impl Suppressions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add(&mut self, rule: Rule) {
        self.rules.push(rule);
    }

    pub fn rules(&self) -> &[Rule] {
        &self.rules
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// Whether a rule silences this finding at this moment.
    pub fn covers(&self, service: u32, subject: u64, now_nanos: u64) -> bool {
        self.rules.iter().any(|r| {
            (r.service == ANY_SERVICE || r.service == service)
                && (r.subject == ANY_SUBJECT || r.subject == subject)
                && (r.expires_nanos == 0 || r.expires_nanos > now_nanos)
        })
    }

    /// Forget every rule that has expired, so the file does not grow forever.
    pub fn drop_expired(&mut self, now_nanos: u64) {
        self.rules
            .retain(|r| r.expires_nanos == 0 || r.expires_nanos > now_nanos);
    }

    /// Read a file written by [`Suppressions::save`]. A missing file is an
    /// empty set, not an error: nothing has been suppressed yet.
    pub fn load(path: &Path) -> std::io::Result<Self> {
        let file = match std::fs::File::open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::new()),
            Err(e) => return Err(e),
        };
        let mut lines = std::io::BufReader::new(file).lines();
        match lines.next().transpose()? {
            Some(h) if h == SUPPRESSIONS_HEADER => {}
            Some(h) => return Err(bad_data(format!("not a suppression file: {h:?}"))),
            None => return Ok(Self::new()),
        }
        let mut out = Self::new();
        for (n, line) in lines.enumerate() {
            let line = line?;
            if line.is_empty() {
                continue;
            }
            out.rules.push(
                parse_rule(&line)
                    .ok_or_else(|| bad_data(format!("suppression line {} is malformed", n + 2)))?,
            );
        }
        Ok(out)
    }

    /// Write the rules where a restart will find them.
    ///
    /// Written to a temporary file in the same directory and renamed over
    /// the target, so a crash halfway through leaves the previous rules
    /// intact, not half of the new ones. Suppression a crash can lose is
    /// suppression a person cannot rely on.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let tmp = path.with_extension("tmp");
        if let Some(dir) = path.parent() {
            if !dir.as_os_str().is_empty() {
                std::fs::create_dir_all(dir)?;
            }
        }
        {
            let mut w = BufWriter::new(std::fs::File::create(&tmp)?);
            writeln!(w, "{SUPPRESSIONS_HEADER}")?;
            for r in &self.rules {
                writeln!(
                    w,
                    "{}\t{}\t{}\t{}\t{}",
                    r.service,
                    r.subject,
                    r.created_nanos,
                    r.expires_nanos,
                    // The reason is the last field so it may hold tabs, but a
                    // newline would end the record, so it becomes a space.
                    r.reason.replace(['\n', '\r'], " ")
                )?;
            }
            w.flush()?;
            w.into_inner()?.sync_all()?;
        }
        std::fs::rename(&tmp, path)
    }
}

pub(super) fn parse_rule(line: &str) -> Option<Rule> {
    let mut f = line.splitn(5, '\t');
    Some(Rule {
        service: f.next()?.parse().ok()?,
        subject: f.next()?.parse().ok()?,
        created_nanos: f.next()?.parse().ok()?,
        expires_nanos: f.next()?.parse().ok()?,
        reason: f.next()?.to_string(),
    })
}

pub(super) fn bad_data(msg: String) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, msg)
}
