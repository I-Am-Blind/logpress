//! Stamp this crate's `VERSION` with the commit it was built from.
//!
//! `CARGO_PKG_VERSION` is the same for every build of every commit, so this
//! adds what tells two builds apart: the commit, a dirty flag, and the date.
//!
//! Every value falls back to `unknown` outside a checkout, such as a
//! crates.io tarball, instead of failing the build.

use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=SOURCE_DATE_EPOCH");

    let (sha, dirty) = match repo_root() {
        Some(root) => {
            watch_head(&root);
            let sha = git(&root, &["rev-parse", "--short=12", "HEAD"]);
            // Any `--porcelain` output means the tree was dirty, but only as of
            // this build: an edit made after won't show until the next commit.
            let dirty = match git(&root, &["status", "--porcelain", "--untracked-files=no"]) {
                Some(s) if !s.is_empty() => "-dirty",
                _ => "",
            };
            (sha, dirty)
        }
        None => (None, ""),
    };

    // `LP_`, not `LOGPRESS_`: that prefix is runtime config, and these vars
    // leak into every test process through `rustc-env`.
    println!(
        "cargo:rustc-env=LP_GIT_SHA={}",
        sha.as_deref().unwrap_or("unknown")
    );
    println!("cargo:rustc-env=LP_GIT_DIRTY={dirty}");
    println!("cargo:rustc-env=LP_BUILD_DATE={}", build_date());
}

/// The checkout this crate sits in, or `None` outside one.
///
/// Walks up exactly two levels instead of letting git discover the root,
/// because that would also find a repo from inside `target/package/...`.
fn repo_root() -> Option<PathBuf> {
    let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR")?);
    let root = manifest.parent()?.parent()?.to_path_buf();
    root.join(".git").exists().then_some(root)
}

/// Rebuild when HEAD moves: a checkout moves the file, a commit moves the ref
/// it names.
fn watch_head(root: &Path) {
    let Some((git_dir, common)) = git_dirs(root) else {
        return;
    };
    let head = git_dir.join("HEAD");
    watch(&head);
    if let Some(r) = std::fs::read_to_string(&head)
        .ok()
        .and_then(|h| h.strip_prefix("ref:").map(|r| r.trim().to_string()))
    {
        // A worktree keeps some refs locally and shares the rest; watching both
        // is free since `watch` skips a path that isn't there.
        watch(&git_dir.join(&r));
        watch(&common.join(&r));
    }
    watch(&common.join("packed-refs"));
}

/// This checkout's own git directory, and the one holding the refs it shares.
/// The same directory outside a worktree.
///
/// In a worktree `.git` is a file, not a directory, so it must be resolved
/// before `HEAD` is joined onto it, or the build script silently stops
/// rerunning and a binary keeps reporting a stale commit.
fn git_dirs(root: &Path) -> Option<(PathBuf, PathBuf)> {
    let dot = root.join(".git");
    if dot.is_dir() {
        return Some((dot.clone(), dot));
    }
    let text = std::fs::read_to_string(&dot).ok()?;
    let git_dir = resolve(root, text.strip_prefix("gitdir:")?);
    // `commondir` is written by `git worktree add` and names the main
    // checkout's `.git`, relative to this worktree's own git directory.
    let common = match std::fs::read_to_string(git_dir.join("commondir")) {
        Ok(c) => resolve(&git_dir, &c),
        Err(_) => git_dir.clone(),
    };
    Some((git_dir, common))
}

/// A path git wrote for us, which may be absolute or relative to `base`.
fn resolve(base: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw.trim());
    match p.is_absolute() {
        true => p.to_path_buf(),
        false => base.join(p),
    }
}

/// Watch a path only when it is there. A path that is not tells cargo to rerun
/// this script on every build, which is a rebuild of the whole crate.
fn watch(path: &Path) {
    if path.exists() {
        println!("cargo:rerun-if-changed={}", path.display());
    }
}

fn git(root: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The build date as `YYYY-MM-DD`, honouring `SOURCE_DATE_EPOCH`.
fn build_date() -> String {
    let secs = std::env::var("SOURCE_DATE_EPOCH")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0)
        });
    // Howard Hinnant's civil_from_days, so a date needs no dependency.
    let z = (secs / 86_400) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}
