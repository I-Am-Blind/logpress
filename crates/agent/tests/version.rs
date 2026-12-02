//! Checks the `--version` output format.
//!
//! `build.rs` stamps the commit, whether the tree was clean, and the build
//! date. Outside a checkout (the crates.io tarball case) all of it reads
//! `unknown`.

mod common;

use common::logpress;

#[test]
fn version_names_the_commit_it_was_built_from() {
    let out = logpress().arg("--version").output().expect("run --version");
    assert!(
        out.status.success(),
        "--version failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let line = String::from_utf8_lossy(&out.stdout).trim().to_string();

    let want = format!("logpress {} (", env!("CARGO_PKG_VERSION"));
    let stamp = line
        .strip_prefix(&want)
        .and_then(|r| r.strip_suffix(')'))
        .unwrap_or_else(|| panic!("--version printed {line:?}, which does not start {want:?}"));

    let (build, date) = stamp
        .split_once(' ')
        .unwrap_or_else(|| panic!("no build date in {line:?}"));
    let sha = build.strip_suffix("-dirty").unwrap_or(build);

    assert!(
        is_date(date),
        "{date:?} is not a YYYY-MM-DD build date, in {line:?}"
    );

    let Some(head) = head() else {
        assert_eq!(
            sha, "unknown",
            "built outside a checkout, so the commit must read `unknown`: {line:?}"
        );
        return;
    };
    assert!(
        sha.len() == 12
            && sha
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_uppercase()),
        "{sha:?} is not a short commit hash, in {line:?}"
    );
    assert!(
        head.starts_with(sha),
        "--version says the build came from {sha}, but HEAD is {head}"
    );
}

fn is_date(s: &str) -> bool {
    let mut parts = s.split('-');
    let ok = |p: Option<&str>, n: usize| {
        p.is_some_and(|p| p.len() == n && p.chars().all(|c| c.is_ascii_digit()))
    };
    ok(parts.next(), 4) && ok(parts.next(), 2) && ok(parts.next(), 2) && parts.next().is_none()
}

/// The commit this test's own source sits on, or `None` outside a checkout.
fn head() -> Option<String> {
    let out = std::process::Command::new("git")
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}
