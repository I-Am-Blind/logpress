//! The deploys and config changes a card can be stamped with, read from a
//! file.

use super::*;

/// Read the deploys and config changes a card can be stamped with.
///
/// Tab-separated, one per line, because the thing on the other end of this is a
/// deployment pipeline writing a line at the end of a release and not a person.
pub(super) fn read_changes(path: &Path) -> Result<Vec<findings::Change>> {
    let text = std::fs::read_to_string(path)?;
    let mut out = Vec::new();
    for (n, line) in text.lines().enumerate() {
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        let mut f = line.split('\t');
        let (Some(at), Some(kind), Some(service), Some(label)) =
            (f.next(), f.next(), f.next(), f.next())
        else {
            anyhow::bail!("line {}: expected nanos, kind, service and label", n + 1);
        };
        out.push(findings::Change {
            at_nanos: at
                .parse()
                .with_context(|| format!("line {}: timestamp {at}", n + 1))?,
            kind: match kind {
                "deploy" => findings::ChangeKind::Deploy,
                "config" => findings::ChangeKind::Config,
                "scaling" => findings::ChangeKind::Scaling,
                "migration" => findings::ChangeKind::Migration,
                other => anyhow::bail!("line {}: unknown kind {other}", n + 1),
            },
            service: if service == "*" {
                ANY_SERVICE
            } else {
                service
                    .parse()
                    .with_context(|| format!("line {}: service id {service}", n + 1))?
            },
            label: label.to_string(),
        });
    }
    Ok(out)
}
