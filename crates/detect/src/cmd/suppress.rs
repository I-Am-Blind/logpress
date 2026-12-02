//! One `--suppress` rule, parsed from the text a person typed.

use super::*;

/// Parse `service:subject:days:reason` into a suppression rule.
pub(super) fn parse_rule(spec: &str, now_nanos: u64) -> Result<findings::Rule> {
    let mut parts = spec.splitn(4, ':');
    let (Some(service), Some(subject), Some(days), Some(reason)) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        anyhow::bail!(
            "--suppress takes service:subject:days:reason, e.g. '4:a1b2c3:30:known noisy'"
        );
    };
    let service: u32 = if service == "*" {
        ANY_SERVICE
    } else {
        service
            .parse()
            .with_context(|| format!("service id {service}"))?
    };
    let subject = u64::from_str_radix(subject, 16)
        .with_context(|| format!("subject {subject} is not the hex id a card prints"))?;
    let days: u64 = days.parse().with_context(|| format!("days {days}"))?;
    Ok(findings::Rule {
        service,
        subject,
        reason: reason.to_string(),
        created_nanos: now_nanos,
        expires_nanos: now_nanos + days * 24 * 3_600_000_000_000,
    })
}
