//! Checks that `logpress.toml.example` lists every setting the agent accepts,
//! and that the file itself is a valid config.
//!
//! Gets the accepted key list from the shipped binary, not from source:
//! `deny_unknown_fields` makes serde answer a bad key with the section's real
//! field list, so feeding one bad key per section returns the same list a
//! user's typo would hit.

mod common;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// The example file, at the repository root.
fn example_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("logpress.toml.example")
}

/// A key no section will ever have, whose rejection carries the field list.
const PROBE: &str = "zzz_not_a_real_key";

/// Ask the binary what a section accepts, by giving it something it does not.
///
/// Returns the names out of serde's "expected one of `a`, `b`" list. `section`
/// is `None` for the top level, where the answer is the set of section names.
fn accepted_keys(section: Option<&str>) -> BTreeSet<String> {
    let tmp = tempfile::tempdir().unwrap();
    let body = match section {
        Some(s) => format!("[{s}]\n{PROBE} = 0\n"),
        None => format!("{PROBE} = 0\n"),
    };
    std::fs::write(tmp.path().join("logpress.toml"), body).unwrap();

    // `stats` reads the config and stops on a bad one before opening a store,
    // so this costs nothing and leaves nothing behind.
    let out = common::logpress()
        .current_dir(tmp.path())
        .arg("stats")
        .output()
        .expect("running logpress");
    let e = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        !out.status.success(),
        "a key named {PROBE:?} was accepted, so this probe proves nothing"
    );

    // serde writes the list three ways depending on field count, so all three
    // have to be handled:
    //
    //   one field         expected `name`
    //   two fields        expected `level` or `format`
    //   three or more     expected one of `a`, `b`, `c`
    let list = e
        .split_once("expected ")
        .unwrap_or_else(|| {
            panic!(
                "the unknown-key error no longer carries the field list, so this \
                 test cannot see what a section accepts. It read:\n{e}"
            )
        })
        .1;
    let keys: BTreeSet<String> = list
        .lines()
        .next()
        .unwrap_or_default()
        .trim_start_matches("one of ")
        .replace(" or ", ",")
        .split(',')
        .filter_map(|t| {
            let t = t.trim().trim_matches('`');
            (!t.is_empty()).then(|| t.to_string())
        })
        .collect();
    assert!(
        !keys.is_empty(),
        "no field names came back for {section:?}:\n{e}"
    );
    keys
}

/// Every `section.key` the example file mentions, commented out or not.
///
/// Commented lines count: that's how the file shows an unset default. A line
/// only counts when it is nothing but `key = value`, so a key named in prose
/// isn't mistaken for being listed.
fn keys_in_example(text: &str) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let mut section: Option<String> = None;
    for line in text.lines() {
        let line = line.trim().trim_start_matches('#').trim();
        if let Some(name) = line
            .strip_prefix('[')
            .and_then(|l| l.strip_suffix(']'))
            .filter(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_lowercase() || c == '_'))
        {
            section = Some(name.to_string());
            continue;
        }
        let Some((key, _)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty()
            || !key
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        {
            continue;
        }
        if let Some(s) = &section {
            found.insert(format!("{s}.{key}"));
        }
    }
    found
}

/// A setting the code accepts but the file doesn't name is invisible to
/// anyone reading the file.
#[test]
fn the_example_lists_every_setting() {
    let path = example_path();
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("reading {}: {e}", path.display()));
    let listed = keys_in_example(&text);

    let mut code = BTreeSet::new();
    for section in accepted_keys(None) {
        for key in accepted_keys(Some(&section)) {
            code.insert(format!("{section}.{key}"));
        }
    }

    let missing: Vec<&String> = code.difference(&listed).collect();
    assert!(
        missing.is_empty(),
        "{} setting(s) the agent accepts are not in {}, so nobody can find them \
         — unknown keys are a hard error, and this file is the only place they \
         are written down:\n  {}\n\nAdd each one commented out at its built-in \
         default, with a line saying what it does.",
        missing.len(),
        path.display(),
        missing
            .iter()
            .map(|k| k.as_str())
            .collect::<Vec<_>>()
            .join("\n  ")
    );

    // The other direction: a key in the file the agent doesn't know fails at
    // startup for anyone who uncomments it.
    let unknown: Vec<&String> = listed.difference(&code).collect();
    assert!(
        unknown.is_empty(),
        "{} key(s) in {} are not settings the agent accepts, so uncommenting one \
         stops the agent:\n  {}",
        unknown.len(),
        path.display(),
        unknown
            .iter()
            .map(|k| k.as_str())
            .collect::<Vec<_>>()
            .join("\n  ")
    );
}

/// Everything left uncommented is meant to be the built-in default, so the
/// agent must accept the file as written.
#[test]
fn the_example_is_a_valid_config() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::copy(example_path(), tmp.path().join("logpress.toml")).unwrap();
    let out = common::logpress()
        .current_dir(tmp.path())
        .arg("stats")
        .output()
        .expect("running logpress");
    assert!(
        out.status.success(),
        "logpress.toml.example is not a config the agent will start on:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
