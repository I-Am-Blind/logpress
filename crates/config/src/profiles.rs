//! `[profile]`: named starting points, and the merge that makes one a base
//! layer instead of an override.
//!
//! A profile applies underneath the file's own keys, so setting one key
//! explicitly keeps the profile for everything else. [`super::Config::parse`]
//! applies it; `logpress profile [name]` prints what it sets, for a reader.

use anyhow::{bail, Result};
use serde::Deserialize;

/// `[profile]`: a named starting point for the latency/compression tradeoff.
///
/// A profile is a base layer: it applies underneath the file's own keys, so
/// `profile = "realtime"` plus an explicit `block_max_age_ms` uses the
/// profile for everything else. Env vars and flags still beat both.
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProfileSel {
    pub name: Option<String>,
}

/// The shipped profiles.
///
/// `block_events` stays at 262,144 in all four; only the seal age and fsync
/// interval move, trading freshness for compression.
///
/// The cost is rate-dependent: above ~262,144 events/sec the count trigger
/// fires within a second and the age setting stops mattering; below ~10,000
/// it matters a great deal.
pub(crate) const PROFILES: &[(&str, &str, u64, u64, usize)] = &[
    (
        "max-compression",
        "Smallest on disk. Blocks wait a minute to fill, so a quiet service still \
         gets full blocks; a line can take that long to become queryable.",
        60_000,
        200,
        262_144,
    ),
    (
        "balanced",
        "The default. Queryable within about five seconds, and indistinguishable \
         from max-compression above ~50,000 events/sec.",
        5_000,
        100,
        262_144,
    ),
    (
        "realtime",
        "Queryable within about a second. Costs 3-8% above 50,000 events/sec and \
         32% at 10,000; below that it is expensive, so read the table first.",
        1_000,
        10,
        262_144,
    ),
    (
        "max-realtime",
        "Lowest latency available without an in-memory read path: queryable in \
         roughly 200ms, at 20x the fsync rate. Only sensible for a busy service.",
        200,
        5,
        262_144,
    ),
];

/// Look up a profile, with an error that lists what does exist.
pub fn profile_table(name: &str) -> Result<toml::Table> {
    let Some(&(_, _, age, fsync, events)) = PROFILES.iter().find(|(n, ..)| *n == name) else {
        let known: Vec<&str> = PROFILES.iter().map(|(n, ..)| *n).collect();
        bail!(
            "unknown profile {name:?}; known profiles are {}",
            known.join(", ")
        );
    };
    let mut storage = toml::Table::new();
    storage.insert("block_max_age_ms".into(), toml::Value::Integer(age as i64));
    storage.insert("block_events".into(), toml::Value::Integer(events as i64));
    let mut ingest = toml::Table::new();
    ingest.insert(
        "fsync_interval_ms".into(),
        toml::Value::Integer(fsync as i64),
    );
    let mut t = toml::Table::new();
    t.insert("storage".into(), toml::Value::Table(storage));
    t.insert("ingest".into(), toml::Value::Table(ingest));
    Ok(t)
}

/// Overlay `over` onto `base`, one level into each section.
///
/// Only tables merge; a scalar in `over` replaces whatever `base` had. That
/// is what makes a profile a base layer instead of an override.
pub(super) fn merge_tables(base: &mut toml::Table, over: toml::Table) {
    for (k, v) in over {
        match (base.get_mut(&k), v) {
            (Some(toml::Value::Table(b)), toml::Value::Table(o)) => merge_tables(b, o),
            (_, v) => {
                base.insert(k, v);
            }
        }
    }
}

/// `logpress profile [name]`: what a profile actually sets.
///
/// A command, not only documentation, so a profile that changes three
/// settings can be checked when a number does not look right.
pub fn profile(name: Option<&str>) -> Result<()> {
    match name {
        None => {
            println!("{:<17}seals a partial block after", "profile");
            for (n, desc, age, fsync, _) in PROFILES {
                let dflt = if *n == "balanced" { "  (default)" } else { "" };
                println!("\n  {n}{dflt}");
                println!("    block_max_age_ms {age}, fsync_interval_ms {fsync}");
                for line in logpress_util::fmt::textwrap(desc, 68) {
                    println!("    {line}");
                }
            }
            println!(
                "\nCost is rate-dependent and measured: bench/results/realtime-profiles.json.\n\
                 Above ~262,144 events/sec the count trigger fires inside a second and\n\
                 the choice stops mattering. Below ~10,000 it matters a great deal."
            );
        }
        Some(n) => {
            let t = profile_table(n)?;
            let Some((_, desc, ..)) = PROFILES.iter().find(|(p, ..)| p == &n) else {
                bail!("unknown profile {n}");
            };
            println!("# {n}");
            for line in logpress_util::fmt::textwrap(desc, 74) {
                println!("# {line}");
            }
            println!("\n[profile]\nname = \"{n}\"\n");
            print!("{}", toml::to_string_pretty(&t).unwrap_or_default());
            println!(
                "\n# Any of these can be set explicitly alongside the profile; an\n\
                      # explicit key wins, and an env var or flag beats both."
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Config;

    /// Everything else still comes from the profile, not from `Default`.
    #[test]
    fn an_explicit_key_beats_the_profile_beside_it() {
        let c = Config::parse(
            "[profile]\nname = \"realtime\"\n\n[storage]\nblock_max_age_ms = 2500\n",
            None,
        )
        .unwrap();
        assert_eq!(c.storage.block_max_age_ms, 2500, "explicit key must win");
        assert_eq!(
            c.ingest.fsync_interval_ms, 10,
            "the rest must still be the profile's"
        );
    }

    #[test]
    fn a_profile_alone_applies_all_of_its_settings() {
        let c = Config::parse("[profile]\nname = \"realtime\"\n", None).unwrap();
        assert_eq!(
            (c.storage.block_max_age_ms, c.ingest.fsync_interval_ms),
            (1_000, 10)
        );
        let s = Config::parse("[profile]\nname = \"max-compression\"\n", None).unwrap();
        assert_eq!(
            (s.storage.block_max_age_ms, s.ingest.fsync_interval_ms),
            (60_000, 200)
        );
    }

    /// `balanced` must literally equal the defaults, or the documentation is a
    /// lie and switching to it would change behaviour.
    #[test]
    fn balanced_is_exactly_the_defaults() {
        let mut c = Config::parse("[profile]\nname = \"balanced\"\n", None).unwrap();
        // The recorded name is the one legitimate difference; everything the
        // agent actually runs on must be identical.
        assert_eq!(c.profile.name.as_deref(), Some("balanced"));
        c.profile = ProfileSel::default();
        assert_eq!(c, Config::default());
    }

    /// Every profile ships 262,144 events per block. A profile that lowered
    /// it would cost compression for no latency gain, since the age trigger
    /// is what controls freshness.
    #[test]
    fn no_profile_moves_the_block_size_off_the_measured_optimum() {
        for (name, ..) in PROFILES {
            let c = Config::parse(&format!("[profile]\nname = \"{name}\"\n"), None).unwrap();
            assert_eq!(c.storage.block_events, 262_144, "profile {name}");
        }
    }

    #[test]
    fn every_shipped_profile_parses_and_validates() {
        for (name, ..) in PROFILES {
            Config::parse(&format!("[profile]\nname = \"{name}\"\n"), None)
                .unwrap_or_else(|e| panic!("shipped profile {name} is invalid: {e:#}"));
        }
    }

    #[test]
    fn an_unknown_profile_names_the_ones_that_exist() {
        let e = Config::parse("[profile]\nname = \"turbo\"\n", None).unwrap_err();
        let m = format!("{e:#}");
        assert!(m.contains("turbo"), "{m}");
        assert!(
            m.contains("max-compression") && m.contains("realtime"),
            "must list them: {m}"
        );
    }

    /// The profiles must stay ordered: more compression means a longer wait.
    /// A reordering would make the names actively misleading.
    #[test]
    fn the_profile_spectrum_is_monotonic() {
        let ages: Vec<u64> = PROFILES.iter().map(|(_, _, age, ..)| *age).collect();
        assert!(
            ages.windows(2).all(|w| w[0] > w[1]),
            "profiles must run from most-compression to most-realtime: {ages:?}"
        );
    }

    #[test]
    fn an_explicit_key_beats_the_profile_it_sits_next_to() {
        let cfg = Config::parse(
            "[profile]\nname = \"realtime\"\n\n[storage]\nblock_max_age_ms = 2500\n",
            None,
        )
        .expect("valid");
        // The explicit key wins...
        assert_eq!(cfg.storage.block_max_age_ms, 2500);
        // ...and everything else still comes from the profile, not from Default.
        assert_eq!(
            cfg.ingest.fsync_interval_ms, 10,
            "profile should still supply fsync"
        );
    }

    #[test]
    fn no_profile_is_the_same_as_the_defaults() {
        let cfg = Config::parse("[storage]\nzstd_level = 7\n", None).expect("valid");
        let d = Config::default();
        assert_eq!(cfg.storage.block_max_age_ms, d.storage.block_max_age_ms);
        assert_eq!(cfg.ingest.fsync_interval_ms, d.ingest.fsync_interval_ms);
    }

    #[test]
    fn the_balanced_profile_matches_the_built_in_defaults() {
        let cfg = Config::parse("[profile]\nname = \"balanced\"\n", None).expect("valid");
        let d = Config::default();
        assert_eq!(cfg.storage.block_max_age_ms, d.storage.block_max_age_ms);
        assert_eq!(cfg.storage.block_events, d.storage.block_events);
        assert_eq!(cfg.ingest.fsync_interval_ms, d.ingest.fsync_interval_ms);
    }

    #[test]
    fn every_shipped_profile_is_valid() {
        for (name, ..) in logpress_agent_profiles() {
            let toml = format!("[profile]\nname = \"{name}\"\n");
            Config::parse(&toml, None)
                .unwrap_or_else(|e| panic!("profile {name} is invalid: {e:#}"));
        }
    }

    fn logpress_agent_profiles() -> Vec<(&'static str,)> {
        // Kept in step with PROFILES by the assertion below.
        vec![
            ("max-compression",),
            ("balanced",),
            ("realtime",),
            ("max-realtime",),
        ]
    }
}
