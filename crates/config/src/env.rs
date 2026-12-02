//! The `LOGPRESS_*` variables: the layer above the file.
//!
//! [`VARIABLES`] lists them in application order, each naming the setting it
//! overrides and how its value is read. Not every setting has one: a
//! variable exists when a config file cannot reach the situation, such as a
//! container or a one-run measurement.

use anyhow::{anyhow, bail, Context, Result};
use std::path::PathBuf;

use super::{Config, LogFormat, Severity};

impl Config {
    /// Overlay environment variables. Beats the file, loses to a flag.
    ///
    /// `get` is injected instead of reading the process environment
    /// directly: `std::env::set_var` is racy across threads, so tests supply
    /// a map. [`Config::apply_process_env`] is the real caller.
    ///
    /// Applies variables in the order `VARIABLES` lists them; the first one
    /// that cannot be read is the error.
    pub fn apply_env(&mut self, get: impl Fn(&str) -> Option<String>) -> Result<()> {
        for &(name, apply) in VARIABLES {
            if let Some(v) = get(name) {
                apply(self, name, v)?;
            }
        }
        self.validate()
            .context("invalid configuration from the environment")
    }
}

/// How one variable's value reaches the setting it overrides.
///
/// Called with the config, the variable's name and its value. The name is
/// what every error it returns starts with.
type Apply = fn(&mut Config, &str, String) -> Result<()>;

/// Every variable [`Config::apply_env`] reads, in the order it applies them.
///
/// One row per environment variable, matched line for line against
/// `docs/CONFIGURATION.md`'s table, so an undocumented or unread variable is
/// noticed.
const VARIABLES: &[(&str, Apply)] = &[
    ("LOGPRESS_SOCKET", |c, _, v| {
        c.server.socket = PathBuf::from(v);
        c.set.socket = true;
        Ok(())
    }),
    ("LOGPRESS_DATA", |c, _, v| {
        c.server.data_dir = PathBuf::from(v);
        c.set.data_dir = true;
        Ok(())
    }),
    ("LOGPRESS_FSYNC_INTERVAL_MS", |c, name, v| {
        assign(&mut c.ingest.fsync_interval_ms, num(name, &v))
    }),
    ("LOGPRESS_OTLP_TEMPLATES", |c, name, v| {
        assign(&mut c.ingest.otlp_templates, flag(name, &v))
    }),
    ("LOGPRESS_SPAN_ID_TRACES", |c, name, v| {
        assign(&mut c.ingest.span_id_traces, num(name, &v))
    }),
    ("LOGPRESS_SPAN_ID_TTL_SECS", |c, name, v| {
        assign(&mut c.ingest.span_id_ttl_secs, num(name, &v))
    }),
    ("LOGPRESS_SPAN_IDS_ORIGINAL", |c, name, v| {
        assign(&mut c.ingest.span_ids_original, flag(name, &v))
    }),
    // Empty turns the filter off, like LOGPRESS_OTLP_LISTEN, so a container
    // can unset an inherited setting; here an inherited value can delete data.
    ("LOGPRESS_CAPTURE_MIN_SEVERITY", |c, name, v| {
        assign(&mut c.capture.min_severity, severity_or_off(name, &v))
    }),
    ("LOGPRESS_CAPTURE_KEEP_NEW_TEMPLATES", |c, name, v| {
        assign(&mut c.capture.keep_new_templates, flag(name, &v))
    }),
    // Empty turns it off too, for the same reason as the minimum above.
    ("LOGPRESS_CAPTURE_TRACE_CONTEXT", |c, name, v| {
        assign(&mut c.capture.trace_context, severity_or_off(name, &v))
    }),
    ("LOGPRESS_CAPTURE_TRACE_CONTEXT_REQUESTS", |c, name, v| {
        assign(&mut c.capture.trace_context_requests, num(name, &v))
    }),
    ("LOGPRESS_CAPTURE_TRACE_CONTEXT_HOLD_LINES", |c, name, v| {
        assign(&mut c.capture.trace_context_hold_lines, num(name, &v))
    }),
    ("LOGPRESS_OTLP_GRPC_LISTEN", |c, _, v| {
        c.server.otlp_grpc_listen = (!v.is_empty()).then_some(v);
        Ok(())
    }),
    // An empty value turns it off, so a container can unset an
    // inherited endpoint without a second config file.
    ("LOGPRESS_OTLP_LISTEN", |c, _, v| {
        c.server.otlp_listen = (!v.is_empty()).then_some(v);
        Ok(())
    }),
    ("LOGPRESS_PROBE_LISTEN", |c, _, v| {
        c.server.probe_listen = (!v.is_empty()).then_some(v);
        Ok(())
    }),
    ("LOGPRESS_BLOCK_EVENTS", |c, name, v| {
        assign(&mut c.storage.block_events, num(name, &v))
    }),
    ("LOGPRESS_ZSTD_LEVEL", |c, name, v| {
        assign(&mut c.storage.zstd_level, num(name, &v))
    }),
    ("LOGPRESS_BLOCK_MAX_AGE_MS", |c, name, v| {
        assign(&mut c.storage.block_max_age_ms, num(name, &v))
    }),
    ("LOGPRESS_CONTAINS_FILTER", |c, name, v| {
        assign(&mut c.storage.contains_filter, flag(name, &v))
    }),
    // 0 keeps data of any age: for a store whose events carry old
    // timestamps, reachable here since a container may have no config file.
    ("LOGPRESS_RETENTION_MAX_AGE_DAYS", |c, name, v| {
        assign(&mut c.retention.max_age_days, num(name, &v))
    }),
    ("LOGPRESS_COMPACTION_ENABLED", |c, name, v| {
        assign(&mut c.compaction.enabled, flag(name, &v))
    }),
    ("LOGPRESS_COMPACTION_CHECK_INTERVAL_SECS", |c, name, v| {
        assign(&mut c.compaction.check_interval_secs, num(name, &v))
    }),
    ("LOGPRESS_COMPACTION_MIN_BLOCK_EVENTS", |c, name, v| {
        assign(&mut c.compaction.min_block_events, num(name, &v).map(Some))
    }),
    ("LOGPRESS_COMPACTION_MAX_BLOCKS_PER_PASS", |c, name, v| {
        assign(&mut c.compaction.max_blocks_per_pass, num(name, &v))
    }),
    // An independent override, not ANDed with `query.result_cache`: this can
    // turn the cache on for one run even when the file has it off.
    ("LOGPRESS_QUERY_CACHE", |c, name, v| {
        assign(&mut c.query.result_cache, flag(name, &v))
    }),
    ("LOGPRESS_LOG", |c, _, v| {
        c.logging.level = v;
        Ok(())
    }),
    ("LOGPRESS_LOG_FORMAT", |c, name, v| {
        let format = LogFormat::parse(&v).map_err(|e| anyhow!("{name}: {e}"));
        assign(&mut c.logging.format, format)
    }),
    ("LOGPRESS_MEASURE_ABOVE", |c, name, v| {
        assign(
            &mut c.experimental.measure_above_bytes,
            num(name, &v).map(Some),
        )
    }),
    ("LOGPRESS_MEASURE_TOP_K", |c, name, v| {
        assign(&mut c.experimental.measure_top_k, num(name, &v).map(Some))
    }),
    ("LOGPRESS_DICT_COMPRESSED_COST", |c, name, v| {
        assign(&mut c.experimental.dict_cost_compressed, flag(name, &v))
    }),
    ("LOGPRESS_FREEZE_DICT", |c, name, v| {
        assign(&mut c.experimental.freeze_dict, flag(name, &v))
    }),
    ("LOGPRESS_TRAIN_ZDICTS", |c, name, v| {
        assign(&mut c.experimental.train_zdicts, flag(name, &v))
    }),
];

/// Put a value that was read into its setting, or leave the setting as it was
/// and return the error.
fn assign<T>(setting: &mut T, value: Result<T>) -> Result<()> {
    *setting = value?;
    Ok(())
}

// Unparseable is an error, not a silent fallback, so a typo like
// `LOGPRESS_ZSTD_LEVEL=maximum` cannot quietly become the default.
fn num<T: std::str::FromStr>(name: &str, raw: &str) -> Result<T>
where
    T::Err: std::fmt::Display,
{
    raw.trim()
        .parse()
        .map_err(|e| anyhow!("{name}={raw:?} is not a valid number: {e}"))
}

fn flag(name: &str, raw: &str) -> Result<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" | "" => Ok(false),
        other => bail!("{name}={other:?} is not a boolean (try 1 or 0)"),
    }
}

/// A severity, or `None` for an empty value.
fn severity_or_off(name: &str, v: &str) -> Result<Option<Severity>> {
    match v.trim() {
        "" => Ok(None),
        raw => Severity::parse(raw)
            .map(Some)
            .map_err(|e| anyhow!("{name}={v:?}: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::time::Duration;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k: &str| m.get(k).cloned()
    }

    /// Env beats a profile exactly as it beats an explicit key.
    #[test]
    fn the_environment_beats_a_profile() {
        let mut c = Config::parse("[profile]\nname = \"realtime\"\n", None).unwrap();
        c.apply_env(env(&[("LOGPRESS_BLOCK_MAX_AGE_MS", "7777")]))
            .unwrap();
        assert_eq!(c.storage.block_max_age_ms, 7777);
    }

    #[test]
    fn env_beats_the_file() {
        let mut c =
            Config::parse("[storage]\nzstd_level = 3\nblock_events = 1024\n", None).unwrap();
        c.apply_env(env(&[("LOGPRESS_ZSTD_LEVEL", "12")])).unwrap();
        assert_eq!(c.storage.zstd_level, 12, "env must win over the file");
        assert_eq!(
            c.storage.block_events, 1024,
            "an unset env var must not clobber the file"
        );
    }

    #[test]
    fn the_environment_moves_the_contains_filter_both_ways() {
        let mut c = Config::default();
        c.apply_env(env(&[("LOGPRESS_CONTAINS_FILTER", "1")]))
            .unwrap();
        assert!(c.storage.contains_filter);

        let mut c = Config::parse("[storage]\ncontains_filter = true\n", None).unwrap();
        c.apply_env(env(&[("LOGPRESS_CONTAINS_FILTER", "0")]))
            .unwrap();
        assert!(!c.storage.contains_filter);
    }

    #[test]
    fn file_beats_the_default() {
        let mut c = Config::parse("[storage]\nzstd_level = 3\n", None).unwrap();
        c.apply_env(env(&[])).unwrap();
        assert_eq!(c.storage.zstd_level, 3);
    }

    /// Applied as an override, not ANDed with `query.result_cache`: turning
    /// the cache on for one run over a file that has it off has to work too.
    #[test]
    fn the_environment_moves_the_result_cache_both_ways() {
        let mut c = Config::parse("[query]\nresult_cache = false\n", None).unwrap();
        assert!(!c.query.result_cache, "the file's answer");
        c.apply_env(env(&[("LOGPRESS_QUERY_CACHE", "1")])).unwrap();
        assert!(c.query.result_cache, "env must win over the file");

        let mut c = Config::default();
        assert!(c.query.result_cache, "the default's answer");
        c.apply_env(env(&[("LOGPRESS_QUERY_CACHE", "0")])).unwrap();
        assert!(!c.query.result_cache, "and the other way");

        // Unparseable is an error here too, not silently treated as
        // "anything but 0 means on".
        let e = Config::default()
            .apply_env(env(&[("LOGPRESS_QUERY_CACHE", "maybe")]))
            .unwrap_err()
            .to_string();
        assert!(e.contains("LOGPRESS_QUERY_CACHE"), "{e}");
    }

    /// Retention is reachable from the environment, and 0 means keep
    /// forever: the value a fixed-timestamp corpus needs to not be deleted
    /// on the first pass.
    #[test]
    fn retention_max_age_days_comes_from_the_environment() {
        let mut c = Config::default();
        assert_eq!(c.retention.max_age_days, 30, "the default this overrides");
        c.apply_env(env(&[("LOGPRESS_RETENTION_MAX_AGE_DAYS", "0")]))
            .unwrap();
        assert_eq!(c.retention.max_age_days, 0);

        let mut c = Config::default();
        c.apply_env(env(&[("LOGPRESS_RETENTION_MAX_AGE_DAYS", "7")]))
            .unwrap();
        assert_eq!(c.retention.max_age_days, 7);

        // `rollup_max_age_days` (365) must not end up behind this; `validate`
        // runs inside `apply_env`, so an inverting value is refused here, not later.
        let mut c = Config::default();
        assert!(c
            .apply_env(env(&[("LOGPRESS_RETENTION_MAX_AGE_DAYS", "400")]))
            .is_err());
    }

    /// Every legacy environment variable name applies, and outranks the file.
    #[test]
    fn all_legacy_env_vars_still_apply() {
        let mut c = Config::default();
        c.apply_env(env(&[
            ("LOGPRESS_SOCKET", "/tmp/other.sock"),
            ("LOGPRESS_DATA", "/tmp/other-data"),
            ("LOGPRESS_BLOCK_EVENTS", "4096"),
            ("LOGPRESS_ZSTD_LEVEL", "19"),
            ("LOGPRESS_BLOCK_MAX_AGE_MS", "200"),
            ("LOGPRESS_LOG", "warn"),
            ("LOGPRESS_MEASURE_ABOVE", "65536"),
            ("LOGPRESS_MEASURE_TOP_K", "3"),
            ("LOGPRESS_DICT_COMPRESSED_COST", "1"),
            ("LOGPRESS_FREEZE_DICT", "1"),
            ("LOGPRESS_TRAIN_ZDICTS", "1"),
        ]))
        .unwrap();
        assert_eq!(c.server.socket, PathBuf::from("/tmp/other.sock"));
        assert_eq!(c.server.data_dir, PathBuf::from("/tmp/other-data"));
        assert_eq!(c.storage.block_events, 4096);
        assert_eq!(c.storage.zstd_level, 19);
        assert_eq!(c.block_max_age(), Duration::from_millis(200));
        assert_eq!(c.logging.level, "warn");
        assert_eq!(c.experimental.measure_above_bytes, Some(65536));
        assert_eq!(c.experimental.measure_top_k, Some(3));
        assert!(c.experimental.dict_cost_compressed);
        assert!(c.experimental.freeze_dict);
        assert!(c.experimental.train_zdicts);
    }

    #[test]
    fn unparseable_env_var_is_an_error_not_a_silent_default() {
        let mut c = Config::default();
        let e = c
            .apply_env(env(&[("LOGPRESS_ZSTD_LEVEL", "maximum")]))
            .unwrap_err()
            .to_string();
        assert!(e.contains("LOGPRESS_ZSTD_LEVEL"), "{e}");

        let mut c = Config::default();
        let e = c
            .apply_env(env(&[("LOGPRESS_FREEZE_DICT", "maybe")]))
            .unwrap_err()
            .to_string();
        assert!(e.contains("LOGPRESS_FREEZE_DICT"), "{e}");

        // And a value the environment can express but the agent cannot run with
        // is caught by the same validation the file goes through.
        let mut c = Config::default();
        let e = format!(
            "{:#}",
            c.apply_env(env(&[("LOGPRESS_ZSTD_LEVEL", "99")]))
                .unwrap_err()
        );
        assert!(e.contains("storage.zstd_level"), "{e}");
    }

    #[test]
    fn the_environment_can_set_and_unset_trace_context() {
        let mut c = Config::parse("[capture]\nmin_severity = \"warn\"\n", None).unwrap();
        c.apply_env(env(&[
            ("LOGPRESS_CAPTURE_TRACE_CONTEXT", "fatal"),
            ("LOGPRESS_CAPTURE_TRACE_CONTEXT_REQUESTS", "3"),
            ("LOGPRESS_CAPTURE_TRACE_CONTEXT_HOLD_LINES", "128"),
        ]))
        .unwrap();
        assert_eq!(c.capture.trace_context.unwrap().number(), 21);
        assert_eq!(c.capture.trace_context_requests, 3);
        assert_eq!(c.capture.trace_context_hold_lines, 128);

        c.apply_env(env(&[("LOGPRESS_CAPTURE_TRACE_CONTEXT", "")]))
            .unwrap();
        assert!(c.capture.trace_context.is_none());
    }

    #[test]
    fn the_environment_can_set_and_unset_the_filter() {
        let mut c = Config::parse("[capture]\nmin_severity = \"info\"\n", None).unwrap();
        c.apply_env(env(&[("LOGPRESS_CAPTURE_MIN_SEVERITY", "error")]))
            .unwrap();
        assert_eq!(c.capture.min_severity.unwrap().number(), 17);

        // Empty turns it off, so a container can drop an inherited filter;
        // it matters more here since an inherited value can delete data.
        c.apply_env(env(&[("LOGPRESS_CAPTURE_MIN_SEVERITY", "")]))
            .unwrap();
        assert!(c.capture.min_severity.is_none());
    }

    #[test]
    fn an_unparseable_capture_variable_is_an_error_not_a_silent_default() {
        let mut c = Config::default();
        let e = format!(
            "{:#}",
            c.apply_env(env(&[("LOGPRESS_CAPTURE_MIN_SEVERITY", "loud")]))
                .unwrap_err()
        );
        assert!(e.contains("LOGPRESS_CAPTURE_MIN_SEVERITY"), "{e}");
        assert!(
            c.capture.min_severity.is_none(),
            "a rejected value must not be half-applied"
        );
    }
}
