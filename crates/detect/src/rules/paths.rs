//! Path novelty: a request path the registry has not seen before.

use super::*;
use crate::findings::plural;

/// Sightings a path needs before its novelty is worth reporting.
///
/// Two: a path taken exactly once is a large share of the distinct paths
/// and almost none of the traffic, so waiting for the second sighting
/// removes much of the noise and almost none of the load.
pub(crate) const SIGHTINGS_BEFORE_REPORTING: u64 = 2;

/// One request, as the block scan rebuilt it.
#[derive(Debug)]
pub struct RequestPath {
    pub at_nanos: u64,
    pub trace: u64,
    pub service: u32,
    pub steps: Vec<Step>,
}

/// Report a path the second time it is taken, and never the first.
///
/// The first sighting of a path is the weakest signal in this whole module.
/// Waiting for the second sighting turns "something happened that has not
/// happened before" into "something started happening", which is the question
/// an operator actually has.
///
/// `watched_from` is when the registry started looking, so the sentence can say
/// how long there has been history to not see this path in.
pub fn path_findings(
    registry: &mut Registry,
    canon: Canon,
    requests: &[RequestPath],
    report_from: u64,
    watched_from: u64,
    names: &mut BTreeMap<u64, String>,
    out: &mut Vec<Finding>,
) {
    for r in requests {
        let fp = fingerprint::fingerprint(&r.steps, canon);
        // Route is the request path a web server would name; nothing here
        // records one, so every fingerprint sits on the same route.
        let stats = registry.observe(ANY_ROUTE, fp, r.at_nanos);
        if stats.lifetime_count != SIGHTINGS_BEFORE_REPORTING || r.at_nanos < report_from {
            continue;
        }
        // How long the path is says a lot about what it is: a three-step
        // path is a fast success, a forty-step one a retry storm.
        let steps = fingerprint::canonical(&r.steps, canon).len();
        names.insert(
            fp.0,
            format!(
                "a request path of {steps} step{} ({fp})",
                plural(steps as u64)
            ),
        );
        out.push(Finding {
            at_nanos: r.at_nanos,
            kind: Class::Paths.kind(),
            service: r.service,
            subject: fp.0,
            route: ANY_ROUTE,
            trace: Some(r.trace),
            evidence: Evidence::FirstSeen {
                history_nanos: stats.first_seen_nanos.saturating_sub(watched_from),
            },
        });
    }
}
