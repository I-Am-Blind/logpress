//! Every rule a value has to satisfy before the agent starts.
//!
//! Run at the end of every layer: the file, the environment and the command
//! line each call [`Config::validate`], so a bad value is a startup error,
//! never a surprise at the first block.
//!
//! Floors and cross-field checks: a bound of zero means a feature that is on
//! and can never fire, not an absence of a bound. The arithmetic half lives
//! next door in `ceilings.rs`, which this calls first.

use anyhow::{bail, Result};

use super::server::{is_sender_id, SENDER_ID_CHARS};
use super::Config;

/// Refuse a `query.cors_allow_origin` that cannot do what its author meant.
///
/// Checked at startup, not at request time: every failure here is otherwise
/// silent, since a browser that gets an origin it does not match blocks the
/// response on its own side and the agent's logs say nothing at all.
fn check_origin(origin: &str) -> Result<()> {
    // A CR or LF here would end the response header and start another;
    // worth one comparison even though a config file is not hostile input.
    if origin.is_empty() || origin.bytes().any(|b| b.is_ascii_control() || b == b' ') {
        bail!(
            "query.cors_allow_origin must be one origin like \"https://logs.example.com\", \
             or \"*\"; {origin:?} is empty or holds a space or a control character"
        );
    }
    if origin == "*" {
        return Ok(());
    }
    // A browser's `Origin` has no path, so a trailing slash matches nothing;
    // without this check the failure reads as "CORS does not work", not a typo.
    if !origin.contains("://") || origin.ends_with('/') {
        bail!(
            "query.cors_allow_origin is {origin:?}, which is not an origin a browser sends: \
             that is scheme://host with an optional :port and never a trailing slash, as in \
             \"https://logs.example.com\" or \"http://localhost:5173\""
        );
    }
    Ok(())
}

/// Refuse a rollup limit shorter than the raw one, naming both keys.
///
/// A rollup that expires before its raw data is worse than no rollup: a
/// query silently reads blocks the rollup was built to avoid, and the
/// counters meant to outlive the blocks go first. Caught at configuration
/// load, since by the time it shows up in a query the rows are already gone.
fn check_rollup_retention(rollup_max_age_days: u32, raw_max_age_days: u32) -> Result<()> {
    if rollup_max_age_days == 0 || raw_max_age_days == 0 {
        // Either limit unset means "keep forever" on that side, which cannot
        // put the rollup behind the raw.
        return Ok(());
    }
    if rollup_max_age_days < raw_max_age_days {
        anyhow::bail!(
            "retention.rollup_max_age_days is {rollup_max_age_days} but \
             retention.max_age_days is {raw_max_age_days}: the minute rollups would be \
             deleted while the blocks they summarise are still here, which is the opposite \
             of what they are for. Set retention.rollup_max_age_days to at least \
             {raw_max_age_days}, or to 0 to keep them forever."
        );
    }
    Ok(())
}

/// Refuse a `forward` section that cannot connect or cannot authenticate.
///
/// Checked as one group because every rule here reads only `forward.*`: an
/// endpoint that does not parse, a credential named without its pair, a
/// sender id in the wrong shape, or a timeout of zero.
fn check_forward(forward: &super::Forward) -> Result<()> {
    if let Some(ep) = &forward.upstream {
        logpress_wire::transport::Endpoint::parse(ep)
            .map_err(|e| anyhow::anyhow!("forward.upstream: {e}"))?;
    }
    if forward.max_inflight_blocks == 0 {
        bail!("forward.max_inflight_blocks must be at least 1");
    }
    // Refused at startup, not at connection time: an unauthenticated
    // forwarder is always turned away, so there is nothing to fall back to.
    if forward.upstream.is_some() {
        let missing: Vec<&str> = [
            ("forward.sender_id", forward.sender_id.is_none()),
            ("forward.secret_file", forward.secret_file.is_none()),
        ]
        .iter()
        .filter(|(_, m)| *m)
        .map(|(k, _)| *k)
        .collect();
        if !missing.is_empty() {
            let verb = if missing.len() == 1 { "is" } else { "are" };
            bail!(
                "forward.upstream is set but {} {verb} not. A collector authenticates \
                 every forwarder from protocol version 5 onward and refuses one that \
                 cannot prove who it is, so this agent would connect and be turned away. \
                 Run `logpress auth add --label \"<what this agent is>\"` on the \
                 collector and put both lines it prints here.",
                missing.join(" and ")
            );
        }
    }
    if let Some(id) = &forward.sender_id {
        if !is_sender_id(id) {
            bail!(
                "forward.sender_id {id:?} is not a sender id: `logpress auth add` mints \
                 {} lowercase hex characters",
                SENDER_ID_CHARS
            );
        }
    }
    if forward.handshake_timeout_ms == 0 {
        bail!("forward.handshake_timeout_ms must be at least 1");
    }
    Ok(())
}

/// Refuse a `capture` section whose floors and triggers cannot fire.
///
/// Checked as one group because every rule here reads only `capture.*`: the
/// new-template floor needs a severity filter under it, and trace context
/// needs one it sits at or above, with its own request and hold-line floors.
fn check_capture(capture: &super::Capture) -> Result<()> {
    if capture.keep_new_templates && capture.min_severity.is_none() {
        bail!(
            "capture.keep_new_templates is a floor under capture.min_severity, not a \
             filter of its own; with no minimum severity set nothing is being dropped \
             for it to hold back"
        );
    }
    if let Some(trigger) = capture.trace_context {
        match capture.min_severity {
            None => bail!(
                "capture.trace_context puts back lines capture.min_severity deleted; \
                 with no minimum severity set nothing is being deleted for it to put back"
            ),
            Some(min) if trigger < min => bail!(
                "capture.trace_context is {} and capture.min_severity is {}, so the \
                 lines that would trigger it are themselves deleted first and it could \
                 never fire; set it at or above the minimum",
                trigger.number(),
                min.number()
            ),
            Some(_) => {}
        }
        if capture.trace_context_requests == 0 {
            bail!(
                "capture.trace_context_requests must be at least 1; to keep no context \
                 at all, leave capture.trace_context unset"
            );
        }
        if capture.trace_context_hold_lines == 0 {
            bail!(
                "capture.trace_context_hold_lines must be at least 1; with nothing held \
                 there is no line left to put back by the time a request fails"
            );
        }
    }
    Ok(())
}

/// Refuse every scalar setting below its floor, from `ingest.max_connections`
/// through `query.cors_allow_origin`, in the fixed order the caller checks
/// them in.
fn check_scalar_floors(cfg: &Config) -> Result<()> {
    if cfg.ingest.max_connections == 0 {
        bail!(
            "ingest.max_connections must be at least 1, or the agent would accept a \
             connection and close it again forever"
        );
    }
    if cfg.query.max_connections == 0 {
        bail!(
            "query.max_connections must be at least 1, or every request would be \
             answered with the 503 that says the server is full"
        );
    }
    if cfg.ingest.span_id_traces == 0 {
        bail!(
            "ingest.span_id_traces must be at least 1; to keep the real span ids \
             instead of numbering them, set ingest.span_ids_original = true"
        );
    }
    if cfg.ingest.span_id_ttl_secs == 0 {
        bail!("ingest.span_id_ttl_secs must be at least 1");
    }
    if cfg.retention.check_interval_secs == 0 {
        bail!("retention.check_interval_secs must be at least 1");
    }
    if cfg.compaction.check_interval_secs == 0 {
        bail!("compaction.check_interval_secs must be at least 1");
    }
    if cfg.compaction.max_blocks_per_pass < 2 {
        bail!("compaction.max_blocks_per_pass must be at least 2; merging one block with nothing is not compaction");
    }
    if cfg.storage.block_events == 0 {
        bail!("storage.block_events must be at least 1");
    }
    if !(1..=22).contains(&cfg.storage.zstd_level) {
        bail!(
            "storage.zstd_level must be 1..=22, got {}",
            cfg.storage.zstd_level
        );
    }
    if cfg.storage.block_max_age_ms == 0 {
        bail!("storage.block_max_age_ms must be at least 1");
    }
    if cfg.storage.global_dict_chunk == 0 {
        bail!("storage.global_dict_chunk must be at least 1");
    }
    if cfg.ingest.fsync_interval_ms == 0 {
        bail!("ingest.fsync_interval_ms must be at least 1");
    }
    // Root + length layer + leaf: depth 3 is the smallest with a leaf at
    // all; below it, `token_layers` saturates and stops discriminating.
    if cfg.mining.depth < 3 {
        bail!(
            "mining.depth must be at least 3 (root + length layer + leaf), got {}",
            cfg.mining.depth
        );
    }
    if !(cfg.mining.sim_threshold > 0.0 && cfg.mining.sim_threshold <= 1.0) {
        bail!(
            "mining.sim_threshold must be in (0.0, 1.0], got {}",
            cfg.mining.sim_threshold
        );
    }
    if cfg.mining.max_children == 0 {
        bail!("mining.max_children must be at least 1");
    }
    if cfg.mining.max_tokens == 0 {
        bail!("mining.max_tokens must be at least 1");
    }
    if cfg.mining.min_matches == 0 {
        bail!("mining.min_matches must be at least 1 (1 templates every new shape)");
    }
    if cfg.experimental.measure_top_k == Some(0) {
        bail!("experimental.measure_top_k must be at least 1 when set");
    }
    logpress_wire::transport::Endpoint::parse(&cfg.query.listen)
        .map_err(|e| anyhow::anyhow!("query.listen: {e}"))?;
    if cfg.query.max_concurrent == 0 {
        bail!("query.max_concurrent must be at least 1, or no query could ever run");
    }
    if let Some(origin) = &cfg.query.cors_allow_origin {
        check_origin(origin)?;
    }
    Ok(())
}

impl Config {
    /// Everything that must hold before the agent starts, checked in one
    /// place so a bad value is reported at startup, not at the first block.
    pub fn validate(&self) -> Result<()> {
        self.check_ceilings()?;
        check_rollup_retention(
            self.retention.rollup_max_age_days,
            self.retention.max_age_days,
        )?;
        check_forward(&self.forward)?;
        // Must admit one maximum-size frame, or a large frame waits forever for
        // permits that can never all be free at once.
        if self.ingest.max_queued_bytes < logpress_wire::proto::MAX_FRAME_LEN {
            bail!(
                "ingest.max_queued_bytes must be at least {} so a single largest frame fits",
                logpress_wire::proto::MAX_FRAME_LEN
            );
        }
        check_capture(&self.capture)?;
        check_scalar_floors(self)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn out_of_range_values_are_rejected() {
        for (text, needle) in [
            ("[mining]\ndepth = 2\n", "mining.depth"),
            ("[mining]\nsim_threshold = 0.0\n", "mining.sim_threshold"),
            ("[mining]\nsim_threshold = 1.5\n", "mining.sim_threshold"),
            ("[mining]\nmax_children = 0\n", "mining.max_children"),
            ("[storage]\nzstd_level = 0\n", "storage.zstd_level"),
            ("[storage]\nzstd_level = 23\n", "storage.zstd_level"),
            ("[storage]\nblock_events = 0\n", "storage.block_events"),
            (
                "[ingest]\nfsync_interval_ms = 0\n",
                "ingest.fsync_interval_ms",
            ),
            (
                "[experimental]\nmeasure_top_k = 0\n",
                "experimental.measure_top_k",
            ),
        ] {
            let e = format!("{:#}", Config::parse(text, None).unwrap_err());
            assert!(e.contains(needle), "{text} -> {e}");
        }
    }

    #[test]
    fn a_cors_origin_a_browser_would_never_match_is_refused_at_startup() {
        for good in ["*", "https://logs.example.com", "http://localhost:5173"] {
            let toml = format!("[query]\ncors_allow_origin = {good:?}\n");
            let c = Config::parse(&toml, None).unwrap_or_else(|e| panic!("{good}: {e}"));
            assert_eq!(c.query.cors_allow_origin.as_deref(), Some(good));
        }
        // Each of these is silent in production: the browser blocks the
        // response on its own side and the agent never learns why.
        for (case, bad) in [
            ("trailing slash", "https://logs.example.com/"),
            ("a bare host", "logs.example.com"),
            ("a path", "logs.example.com/app"),
            ("empty", ""),
            ("two of them", "https://a.example.com https://b.example.com"),
            ("a header split", "https://a.example.com\r\nX-Bad: 1"),
        ] {
            let toml = format!("[query]\ncors_allow_origin = {bad:?}\n");
            let e = match Config::parse(&toml, None) {
                Ok(_) => panic!("{case}: {bad:?} was accepted"),
                Err(e) => format!("{e:#}"),
            };
            assert!(e.contains("query.cors_allow_origin"), "{case}: {e}");
        }
    }

    #[test]
    fn a_query_listen_that_is_not_an_endpoint_is_a_startup_error() {
        let e = format!(
            "{:#}",
            Config::parse("[query]\nlisten = \"https://example.com\"\n", None).unwrap_err()
        );
        assert!(e.contains("query.listen"), "{e}");
    }

    /// The floor holds lines back from a filter. With no filter there is
    /// nothing to hold back, so this is likely a config that expected it to
    /// be the filter itself.
    #[test]
    fn the_new_template_floor_needs_a_filter_to_be_a_floor_under() {
        let e = format!(
            "{:#}",
            Config::parse("[capture]\nkeep_new_templates = true\n", None).unwrap_err()
        );
        assert!(e.contains("keep_new_templates"), "{e}");
        assert!(e.contains("min_severity"), "{e}");

        Config::parse(
            "[capture]\nmin_severity = \"warn\"\nkeep_new_templates = true\n",
            None,
        )
        .expect("a floor under a filter is the supported combination");
    }

    /// Trace context puts back lines the minimum severity deleted. With no
    /// minimum nothing is deleted, and a trigger below the minimum would be
    /// deleted before it could fire; both are startup errors, not settings
    /// that quietly do nothing.
    #[test]
    fn trace_context_needs_a_filter_it_can_reach_over() {
        let e = format!(
            "{:#}",
            Config::parse("[capture]\ntrace_context = \"error\"\n", None).unwrap_err()
        );
        assert!(e.contains("trace_context"), "{e}");
        assert!(e.contains("min_severity"), "{e}");

        let e = format!(
            "{:#}",
            Config::parse(
                "[capture]\nmin_severity = \"error\"\ntrace_context = \"warn\"\n",
                None
            )
            .unwrap_err()
        );
        assert!(e.contains("never fire"), "{e}");

        let c = Config::parse(
            "[capture]\nmin_severity = \"warn\"\ntrace_context = \"error\"\n",
            None,
        )
        .expect("a trigger at or above the minimum is the supported combination");
        assert_eq!(c.capture.trace_context.unwrap().number(), 17);
        assert_eq!(c.capture.trace_context_requests, 64);
        assert_eq!(c.capture.trace_context_hold_lines, 65_536);
    }

    /// A bound of zero is a feature that is on and can never do anything,
    /// not an absent bound. Caught at startup, not at the first incident.
    #[test]
    fn a_zero_bound_on_trace_context_is_an_error() {
        for (key, needle) in [
            ("trace_context_requests = 0", "trace_context_requests"),
            ("trace_context_hold_lines = 0", "trace_context_hold_lines"),
        ] {
            let toml =
                format!("[capture]\nmin_severity = \"warn\"\ntrace_context = \"error\"\n{key}\n");
            let e = format!("{:#}", Config::parse(&toml, None).unwrap_err());
            assert!(e.contains(needle), "{key}: {e}");
        }
    }

    /// A forwarder missing its credential is told which keys, in a sentence
    /// that agrees with how many there are.
    #[test]
    fn a_forwarder_missing_its_credential_is_told_which_keys() {
        let upstream = "[forward]\nupstream = \"tcp:127.0.0.1:4317\"\n";
        let both = format!("{:#}", Config::parse(upstream, None).unwrap_err());
        assert!(
            both.contains("forward.sender_id and forward.secret_file are not."),
            "{both}"
        );

        let with_id = format!("{upstream}sender_id = \"4f2a9c01d7b3e850\"\n");
        let one = format!("{:#}", Config::parse(&with_id, None).unwrap_err());
        assert!(one.contains("but forward.secret_file is not."), "{one}");
    }

    /// A rollup limit shorter than the raw one is refused at load, with both
    /// keys named.
    #[test]
    fn a_rollup_limit_shorter_than_the_raw_limit_is_refused() {
        let err = check_rollup_retention(7, 30).unwrap_err().to_string();
        assert!(
            err.contains("retention.rollup_max_age_days") && err.contains("retention.max_age_days"),
            "the message has to name both keys: {err}"
        );
        assert!(err.contains('7') && err.contains("30"), "{err}");

        check_rollup_retention(30, 30).expect("equal is allowed");
        check_rollup_retention(365, 30).expect("longer is the point");
        check_rollup_retention(0, 30).expect("keeping the rollup forever is allowed");
        check_rollup_retention(7, 0).expect("keeping the raw forever is not the rollup's problem");
    }
}
