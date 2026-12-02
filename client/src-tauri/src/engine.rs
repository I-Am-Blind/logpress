//! Finding the `logpress` engine and running it.
//!
//! The window never reads a store itself. It runs the engine binary with
//! `--json` and reads what it prints, so the client always answers exactly what
//! the command line would.
//!
//! The engine is the one beside the client's own executable, which is where a
//! bundled app keeps its sidecar (`bundle.externalBin` in `tauri.conf.json`)
//! and where `tauri dev` copies the binary staged by
//! `scripts/stage-engine.sh`. A development build also looks, in order, in
//! `LOGPRESS_BIN`, in `../../target/release` relative to the working directory,
//! and on `PATH`. A release build looks nowhere else.
//!
//! Every run gets the same settings, whatever folder the app was started from
//! and whatever its environment holds: `--config` names the client's own
//! settings file, no `LOGPRESS_*` variable of the app's environment reaches
//! the engine, and the result cache is off, so a query does not write its
//! answers into the store's `query-cache` folder.
//!
//! No run outlives the reason for it. A run carries a [`Ticket`] saying which
//! question it answers, and [`RUNS`] stops it when a newer question from the
//! same asker arrives, when it runs past [`TIME_LIMIT`], or when the window
//! closes.

use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{mpsc, Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::output;

/// The engine's file name on this platform.
pub fn engine_file_name() -> String {
    format!("logpress{}", std::env::consts::EXE_SUFFIX)
}

/// Every place the engine may be, in the order they are tried. Outside
/// `development`, that is only the folder holding the client's executable.
pub fn candidates(
    current_exe: Option<&Path>,
    env_bin: Option<OsString>,
    path_var: Option<OsString>,
    development: bool,
) -> Vec<PathBuf> {
    let name = engine_file_name();
    let mut out = Vec::new();
    if let Some(dir) = current_exe.and_then(Path::parent) {
        out.push(dir.join(&name));
    }
    if !development {
        return out;
    }
    if let Some(bin) = env_bin.filter(|b| !b.is_empty()) {
        out.push(PathBuf::from(bin));
    }
    out.push(Path::new("../../target/release").join(&name));
    if let Some(path) = path_var {
        out.extend(std::env::split_paths(&path).map(|dir| dir.join(&name)));
    }
    out
}

/// The first candidate that is a file.
pub fn locate(candidates: &[PathBuf], is_file: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    candidates.iter().find(|p| is_file(p)).cloned()
}

/// The sentence for an engine that is in none of the places tried.
pub fn missing(tried: &[PathBuf], development: bool) -> String {
    let beside = tried
        .first()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "beside this app".to_string());
    if development {
        format!(
            "The logpress engine was not found. It was looked for at {beside}, in \
             LOGPRESS_BIN, in ../../target/release and on PATH. Run \
             scripts/stage-engine.sh before tauri dev, or set LOGPRESS_BIN to the \
             engine's full path."
        )
    } else {
        format!(
            "The logpress engine is missing from this app. It belongs at {beside}. \
             Install logpress again to put it back."
        )
    }
}

/// The engine this process should run, or a sentence saying where it looked.
pub fn find() -> Result<PathBuf, String> {
    let development = cfg!(debug_assertions);
    let exe = std::env::current_exe().ok();
    let tried = if development {
        candidates(
            exe.as_deref(),
            std::env::var_os("LOGPRESS_BIN"),
            std::env::var_os("PATH"),
            true,
        )
    } else {
        candidates(exe.as_deref(), None, None, false)
    };
    locate(&tried, Path::is_file).ok_or_else(|| missing(&tried, development))
}

/// The settings file every run is given, or why there is none. Set once, when
/// the app starts.
static SETTINGS: OnceLock<Result<PathBuf, String>> = OnceLock::new();

/// The settings file's name inside the client's configuration folder.
pub const SETTINGS_FILE: &str = "logpress.toml";

/// What a new settings file holds: no setting, so every one has its default.
const NEW_SETTINGS: &str = "\
# Settings for the engine the logpress window runs, read on every run.
# The keys are those of logpress.toml, described in docs/CONFIGURATION.md.
# With no key set, every setting has its default.
";

/// Makes sure `dir` holds the settings file, creating an empty one when it is
/// missing, and returns its path. A file already there is kept as it is.
pub fn ensure_settings(dir: &Path) -> Result<PathBuf, String> {
    let file = dir.join(SETTINGS_FILE);
    if file.is_file() {
        return Ok(file);
    }
    std::fs::create_dir_all(dir)
        .and_then(|()| std::fs::write(&file, NEW_SETTINGS))
        .map_err(|e| {
            format!(
                "The engine's settings file could not be created at {}: {e}.",
                file.display()
            )
        })?;
    Ok(file)
}

/// Records the settings file every run uses, or why there is none. Only the
/// first call counts.
pub fn use_settings(file: Result<PathBuf, String>) {
    let _ = SETTINGS.set(file);
}

fn settings() -> Result<&'static Path, String> {
    match SETTINGS.get() {
        Some(Ok(file)) => Ok(file),
        Some(Err(why)) => Err(why.clone()),
        None => Err("The engine's settings file has not been set up.".to_string()),
    }
}

/// The engine set up the way every run of it is: `settings` passed with
/// `--config` when given, none of this process's `LOGPRESS_*` variables, the
/// result cache off, no input, and no console window on Windows.
pub fn command(bin: &Path, settings: Option<&Path>, args: &[String]) -> Command {
    let mut cmd = Command::new(bin);
    if let Some(file) = settings {
        let mut flag = OsString::from("--config=");
        flag.push(file);
        cmd.arg(flag);
    }
    cmd.args(args);
    for (key, _) in std::env::vars_os() {
        if is_engine_variable(&key) {
            cmd.env_remove(&key);
        }
    }
    cmd.env("LOGPRESS_QUERY_CACHE", "0");
    cmd.stdin(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW: a GUI app starting a console program would
        // otherwise flash a console window for every run.
        cmd.creation_flags(0x0800_0000);
    }
    cmd
}

fn is_engine_variable(key: &OsStr) -> bool {
    key.to_string_lossy().starts_with("LOGPRESS_")
}

/// How long one engine run may take before it is stopped.
pub const TIME_LIMIT: Duration = Duration::from_secs(120);

/// How long `--version` may take.
const VERSION_LIMIT: Duration = Duration::from_secs(10);

/// Which question a run answers. `owner` names who asked: a view, or the store
/// being opened. `seq` counts that owner's questions, so a run is superseded
/// by any later run or [`Runs::supersede`] from the same owner with a higher
/// `seq`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Ticket {
    pub owner: String,
    pub seq: u64,
}

/// Why a run was stopped before it finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// A newer question from the same owner arrived.
    Superseded,
    /// It ran past its time limit.
    TimedOut(Duration),
    /// The window closed or the app is quitting.
    Closing,
}

impl Stop {
    /// The sentence the window is given instead of an answer.
    pub fn sentence(self) -> String {
        match self {
            Stop::Superseded => {
                "A newer question replaced this one, so the engine was stopped.".to_string()
            }
            Stop::TimedOut(limit) => format!(
                "The engine took longer than {} and was stopped. Try a shorter \
                 time window or a narrower search.",
                duration_words(limit)
            ),
            Stop::Closing => "The window is closing, so the engine was stopped.".to_string(),
        }
    }
}

/// `2 minutes`, `90 seconds`, `1 minute`.
fn duration_words(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        60 => "1 minute".to_string(),
        s if s >= 120 && s % 60 == 0 => format!("{} minutes", s / 60),
        1 => "1 second".to_string(),
        s => format!("{s} seconds"),
    }
}

/// What a finished run wrote, and how it ended.
#[derive(Debug)]
pub struct Finished {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Why a run gave no answer.
#[derive(Debug)]
pub enum RunError {
    Stopped(Stop),
    /// The program could not be started or waited for.
    Io(std::io::Error),
}

/// Every engine run under way, so that any of them can be stopped.
pub struct Runs {
    state: Mutex<RunsState>,
}

struct RunsState {
    running: Vec<Arc<Running>>,
    /// The highest `seq` seen from each owner.
    newest: Vec<(String, u64)>,
    /// Set when the window closes: every run is stopped and none starts.
    closing: bool,
}

impl RunsState {
    fn newest(&self, owner: &str) -> Option<u64> {
        self.newest
            .iter()
            .find(|(o, _)| o == owner)
            .map(|&(_, seq)| seq)
    }

    /// Records `ticket` as its owner's newest question, when it is, and stops
    /// every run that answers an older one.
    fn advance(&mut self, ticket: &Ticket) {
        match self.newest.iter_mut().find(|(o, _)| *o == ticket.owner) {
            Some((_, seq)) if *seq >= ticket.seq => return,
            Some((_, seq)) => *seq = ticket.seq,
            None => self.newest.push((ticket.owner.clone(), ticket.seq)),
        }
        for run in &self.running {
            if run
                .ticket
                .as_ref()
                .is_some_and(|t| t.owner == ticket.owner && t.seq < ticket.seq)
            {
                run.stop(Stop::Superseded);
            }
        }
    }
}

/// One child process and why it was stopped, if it was.
struct Running {
    ticket: Option<Ticket>,
    child: Mutex<Child>,
    stopped: Mutex<Option<Stop>>,
}

impl Running {
    /// Kills the process, recording the first reason given for it.
    fn stop(&self, why: Stop) {
        lock(&self.stopped).get_or_insert(why);
        let _ = lock(&self.child).kill();
    }

    fn stopped(&self) -> Option<Stop> {
        *lock(&self.stopped)
    }

    /// Waits for the process to exit, killing it if it is still running at
    /// `deadline`. The child is only ever locked briefly, so a [`Running::stop`]
    /// from another thread is never held up.
    fn wait(&self, deadline: Instant, limit: Duration) -> std::io::Result<ExitStatus> {
        let mut killed = false;
        loop {
            if let Some(status) = lock(&self.child).try_wait()? {
                return Ok(status);
            }
            if !killed && Instant::now() >= deadline {
                self.stop(Stop::TimedOut(limit));
                killed = true;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

/// A poisoned lock still holds a usable value here: every value these locks
/// guard is valid after any single write.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Runs {
    pub const fn new() -> Runs {
        Runs {
            state: Mutex::new(RunsState {
                running: Vec::new(),
                newest: Vec::new(),
                closing: false,
            }),
        }
    }

    /// Runs `cmd` and returns what it wrote, unless a newer question from the
    /// ticket's owner supersedes it, it runs past `limit`, or the window
    /// closes first. Its stdout and stderr are read whole as it runs.
    pub fn run(
        &self,
        mut cmd: Command,
        ticket: Option<&Ticket>,
        limit: Duration,
    ) -> Result<Finished, RunError> {
        {
            let state = lock(&self.state);
            if state.closing {
                return Err(RunError::Stopped(Stop::Closing));
            }
            if let Some(t) = ticket {
                if state.newest(&t.owner).is_some_and(|n| n > t.seq) {
                    return Err(RunError::Stopped(Stop::Superseded));
                }
            }
        }
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(RunError::Io)?;
        let started = Instant::now();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let run = Arc::new(Running {
            ticket: ticket.cloned(),
            child: Mutex::new(child),
            stopped: Mutex::new(None),
        });
        self.admit(&run);

        // Stdout closes when the process exits or is killed, so waiting for the
        // reader to finish is waiting for the process, with a time limit.
        let (done, finished) = mpsc::channel();
        let out = std::thread::spawn(move || {
            let bytes = read_all(stdout);
            let _ = done.send(());
            bytes
        });
        let err = std::thread::spawn(move || read_all(stderr));
        if let Err(mpsc::RecvTimeoutError::Timeout) = finished.recv_timeout(limit) {
            run.stop(Stop::TimedOut(limit));
        }
        let status = run.wait(started + limit, limit);
        self.release(&run);
        let stdout = out.join().unwrap_or_default();
        let stderr = err.join().unwrap_or_default();
        if let Some(why) = run.stopped() {
            return Err(RunError::Stopped(why));
        }
        Ok(Finished {
            status: status.map_err(RunError::Io)?,
            stdout,
            stderr,
        })
    }

    /// Supersedes every run from `ticket`'s owner with a lower `seq`, and
    /// refuses any that arrives later with one.
    pub fn supersede(&self, ticket: &Ticket) {
        lock(&self.state).advance(ticket);
    }

    /// Stops every run, and refuses every run from now on.
    pub fn stop_all(&self) {
        let mut state = lock(&self.state);
        state.closing = true;
        for run in &state.running {
            run.stop(Stop::Closing);
        }
    }

    fn admit(&self, run: &Arc<Running>) {
        let mut state = lock(&self.state);
        if state.closing {
            run.stop(Stop::Closing);
            return;
        }
        if let Some(t) = &run.ticket {
            if state.newest(&t.owner).is_some_and(|n| n > t.seq) {
                run.stop(Stop::Superseded);
                return;
            }
            state.advance(t);
        }
        state.running.push(Arc::clone(run));
    }

    fn release(&self, run: &Arc<Running>) {
        lock(&self.state).running.retain(|r| !Arc::ptr_eq(r, run));
    }

    #[cfg(test)]
    fn count(&self) -> usize {
        lock(&self.state).running.len()
    }
}

impl Default for Runs {
    fn default() -> Runs {
        Runs::new()
    }
}

fn read_all(pipe: Option<impl Read>) -> Vec<u8> {
    let mut bytes = Vec::new();
    if let Some(mut p) = pipe {
        let _ = p.read_to_end(&mut bytes);
    }
    bytes
}

/// The runs of this app.
pub static RUNS: Runs = Runs::new();

/// Runs the engine with `args` and returns what it printed on stdout, or the
/// sentence it printed on stderr when it failed.
pub fn run(args: &[String], ticket: Option<&Ticket>) -> Result<String, String> {
    let bin = find()?;
    let cmd = command(&bin, Some(settings()?), args);
    let out = RUNS
        .run(cmd, ticket, TIME_LIMIT)
        .map_err(|e| failure(&bin, e))?;
    if !out.status.success() {
        return Err(output::engine_error(
            &String::from_utf8_lossy(&out.stderr),
            out.status.code(),
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn failure(bin: &Path, e: RunError) -> String {
    match e {
        RunError::Stopped(why) => why.sentence(),
        RunError::Io(e) => format!("The engine at {} could not be run: {e}.", bin.display()),
    }
}

/// The engine's own `--version` line, and where it was found.
pub fn version() -> Result<(PathBuf, String), String> {
    let bin = find()?;
    let out = RUNS
        .run(
            command(&bin, None, &["--version".to_string()]),
            None,
            VERSION_LIMIT,
        )
        .map_err(|e| failure(&bin, e))?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let version = text.strip_prefix("logpress ").unwrap_or(&text).to_string();
    Ok((bin, version))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name() -> String {
        engine_file_name()
    }

    #[test]
    fn a_development_build_looks_beside_the_app_then_env_then_dev_build_then_path() {
        let path = std::env::join_paths(["/usr/local/bin", "/opt/bin"]).unwrap();
        let c = candidates(
            Some(Path::new(
                "/Applications/logpress.app/Contents/MacOS/logpress-client",
            )),
            Some(OsString::from("/custom/logpress")),
            Some(path),
            true,
        );
        assert_eq!(
            c,
            vec![
                PathBuf::from("/Applications/logpress.app/Contents/MacOS").join(name()),
                PathBuf::from("/custom/logpress"),
                Path::new("../../target/release").join(name()),
                PathBuf::from("/usr/local/bin").join(name()),
                PathBuf::from("/opt/bin").join(name()),
            ]
        );
    }

    #[test]
    fn a_release_build_looks_only_beside_the_app() {
        let path = std::env::join_paths(["/usr/local/bin"]).unwrap();
        let c = candidates(
            Some(Path::new("/app/MacOS/logpress-client")),
            Some(OsString::from("/custom/logpress")),
            Some(path),
            false,
        );
        assert_eq!(c, vec![PathBuf::from("/app/MacOS").join(name())]);
        assert!(candidates(None, None, None, false).is_empty());
    }

    #[test]
    fn a_missing_engine_says_where_it_belongs() {
        let c = vec![PathBuf::from("/app/MacOS/logpress")];
        let release = missing(&c, false);
        assert!(release.contains("missing from this app"), "{release}");
        assert!(release.contains("/app/MacOS/logpress"), "{release}");
        assert!(!release.contains("PATH"), "{release}");
        let dev = missing(&c, true);
        assert!(dev.contains("stage-engine.sh"), "{dev}");
        assert!(missing(&[], false).contains("beside this app"));
    }

    #[test]
    fn an_empty_env_value_is_not_a_candidate() {
        let c = candidates(None, Some(OsString::new()), None, true);
        assert_eq!(c, vec![Path::new("../../target/release").join(name())]);
    }

    #[test]
    fn the_first_existing_candidate_wins() {
        let c = vec![
            PathBuf::from("/a/logpress"),
            PathBuf::from("/b/logpress"),
            PathBuf::from("/c/logpress"),
        ];
        let found = locate(&c, |p| p.starts_with("/b") || p.starts_with("/c"));
        assert_eq!(found, Some(PathBuf::from("/b/logpress")));
        assert_eq!(locate(&c, |_| false), None);
    }

    #[test]
    fn the_sidecar_beside_the_app_shadows_everything_else() {
        let c = candidates(
            Some(Path::new("/app/MacOS/logpress-client")),
            Some(OsString::from("/env/logpress")),
            None,
            true,
        );
        assert_eq!(
            locate(&c, |_| true),
            Some(PathBuf::from("/app/MacOS").join(name()))
        );
    }

    #[test]
    fn every_run_names_the_settings_file_and_turns_the_cache_off() {
        // A name no other test reads, so setting it cannot race with them.
        std::env::set_var("LOGPRESS_CLIENT_TEST_STRAY", "1");
        let cmd = command(
            Path::new("/app/logpress"),
            Some(Path::new("/conf dir/logpress.toml")),
            &["--data=/s".to_string(), "stats".to_string()],
        );
        let args: Vec<&OsStr> = cmd.get_args().collect();
        assert_eq!(
            args,
            ["--config=/conf dir/logpress.toml", "--data=/s", "stats"]
        );
        let envs: Vec<(&OsStr, Option<&OsStr>)> = cmd.get_envs().collect();
        assert!(envs.contains(&(OsStr::new("LOGPRESS_QUERY_CACHE"), Some(OsStr::new("0")))));
        assert!(envs.contains(&(OsStr::new("LOGPRESS_CLIENT_TEST_STRAY"), None)));
        std::env::remove_var("LOGPRESS_CLIENT_TEST_STRAY");
    }

    #[test]
    fn the_settings_file_is_made_once_and_then_kept() {
        let dir =
            std::env::temp_dir().join(format!("logpress-client-{}-settings", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = ensure_settings(&dir.join("nested")).unwrap();
        assert_eq!(file, dir.join("nested").join(SETTINGS_FILE));
        let made = std::fs::read_to_string(&file).unwrap();
        assert!(made.lines().all(|l| l.starts_with('#')), "{made}");
        std::fs::write(&file, "[query]\nthreads = 2\n").unwrap();
        ensure_settings(&dir.join("nested")).unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "[query]\nthreads = 2\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// The run registry, with real processes: `sleep` stands in for a long query.
#[cfg(all(test, unix))]
mod run_tests {
    use super::*;
    use std::thread::{self, JoinHandle};

    /// Long enough that a run only ends this fast when it is stopped.
    const QUICK: Duration = Duration::from_secs(10);

    fn ticket(owner: &str, seq: u64) -> Ticket {
        Ticket {
            owner: owner.to_string(),
            seq,
        }
    }

    fn sleeper() -> Command {
        let mut c = Command::new("sleep");
        c.arg("60");
        c
    }

    /// Starts a sleeper on another thread; the handle gives its result and how
    /// long it took.
    fn sleep_in_background(
        runs: &Arc<Runs>,
        t: Option<Ticket>,
    ) -> JoinHandle<(Result<Finished, RunError>, Duration)> {
        let runs = Arc::clone(runs);
        thread::spawn(move || {
            let t0 = Instant::now();
            let r = runs.run(sleeper(), t.as_ref(), Duration::from_secs(120));
            (r, t0.elapsed())
        })
    }

    fn wait_for(runs: &Runs, n: usize) {
        let t0 = Instant::now();
        while runs.count() != n {
            assert!(
                t0.elapsed() < QUICK,
                "{} runs, waiting for {n}",
                runs.count()
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn stopped_quickly(h: JoinHandle<(Result<Finished, RunError>, Duration)>) -> Stop {
        let (r, took) = h.join().unwrap();
        assert!(took < QUICK, "took {took:?}");
        match r {
            Err(RunError::Stopped(why)) => why,
            other => panic!("expected a stopped run, got {other:?}"),
        }
    }

    #[test]
    fn a_run_answers_with_everything_it_wrote() {
        let runs = Runs::new();
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            "head -c 3000000 /dev/zero | tr '\\0' a; echo oops >&2; exit 3",
        ]);
        let done = runs.run(cmd, None, Duration::from_secs(60)).unwrap();
        assert_eq!(done.stdout.len(), 3_000_000);
        assert_eq!(done.stderr, b"oops\n");
        assert_eq!(done.status.code(), Some(3));
        assert_eq!(runs.count(), 0);
    }

    #[test]
    fn a_newer_question_stops_the_older_run() {
        let runs = Arc::new(Runs::new());
        let older = sleep_in_background(&runs, Some(ticket("logs", 1)));
        wait_for(&runs, 1);
        let newer = runs.run(Command::new("true"), Some(&ticket("logs", 2)), QUICK);
        assert!(newer.unwrap().status.success());
        assert_eq!(stopped_quickly(older), Stop::Superseded);
        assert_eq!(runs.count(), 0);
    }

    #[test]
    fn other_owners_and_the_same_question_run_on() {
        let runs = Arc::new(Runs::new());
        let rows = sleep_in_background(&runs, Some(ticket("logs", 7)));
        let counts = sleep_in_background(&runs, Some(ticket("logs", 7)));
        let shapes = sleep_in_background(&runs, Some(ticket("patterns", 3)));
        wait_for(&runs, 3);
        // Patterns asking again leaves both Logs runs alone.
        runs.supersede(&ticket("patterns", 4));
        assert_eq!(stopped_quickly(shapes), Stop::Superseded);
        wait_for(&runs, 2);
        // Logs asking again stops both runs of its older question.
        runs.supersede(&ticket("logs", 8));
        assert_eq!(stopped_quickly(rows), Stop::Superseded);
        assert_eq!(stopped_quickly(counts), Stop::Superseded);
    }

    #[test]
    fn a_question_already_replaced_never_starts() {
        let runs = Runs::new();
        runs.supersede(&ticket("trace", 5));
        let t0 = Instant::now();
        let r = runs.run(sleeper(), Some(&ticket("trace", 4)), QUICK);
        assert!(
            matches!(r, Err(RunError::Stopped(Stop::Superseded))),
            "{r:?}"
        );
        assert!(t0.elapsed() < Duration::from_secs(1));
        // The same seq is the same question, not an older one.
        let same = runs.run(Command::new("true"), Some(&ticket("trace", 5)), QUICK);
        assert!(same.is_ok());
    }

    #[test]
    fn a_run_past_its_limit_is_stopped_and_says_so() {
        let runs = Runs::new();
        let limit = Duration::from_millis(300);
        let t0 = Instant::now();
        let r = runs.run(sleeper(), None, limit);
        assert!(t0.elapsed() < QUICK);
        assert!(
            matches!(r, Err(RunError::Stopped(Stop::TimedOut(l))) if l == limit),
            "{r:?}"
        );
        assert_eq!(runs.count(), 0);
        assert_eq!(
            Stop::TimedOut(Duration::from_secs(120)).sentence(),
            "The engine took longer than 2 minutes and was stopped. Try a shorter time \
             window or a narrower search."
        );
        assert!(Stop::TimedOut(Duration::from_secs(90))
            .sentence()
            .contains("90 seconds"));
    }

    #[test]
    fn closing_stops_every_run_and_refuses_new_ones() {
        let runs = Arc::new(Runs::new());
        let a = sleep_in_background(&runs, Some(ticket("logs", 1)));
        let b = sleep_in_background(&runs, Some(ticket("overview", 1)));
        let c = sleep_in_background(&runs, None);
        wait_for(&runs, 3);
        runs.stop_all();
        for h in [a, b, c] {
            assert_eq!(stopped_quickly(h), Stop::Closing);
        }
        let later = runs.run(sleeper(), Some(&ticket("logs", 2)), QUICK);
        assert!(
            matches!(later, Err(RunError::Stopped(Stop::Closing))),
            "{later:?}"
        );
        assert_eq!(runs.count(), 0);
    }
}
