//! A writer that stops must take the process down with it.
//!
//! Without this, the accept loop keeps running after the writer thread dies:
//! ports stay open and every arriving record is dropped, with nothing outside
//! the process able to tell it apart from a healthy agent.
//!
//! `LOGPRESS_WRITER_FAULT_MS` triggers that failure on demand for the test
//! below.

mod common;

use common::{connect, logpress, short_socket_path};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

/// How long the agent serves before its writer reports a failure. Long enough
/// that the probe below is connecting to a live agent even on a loaded machine.
const FAULT_AFTER: Duration = Duration::from_millis(2000);

/// How long the process then gets to exit.
const EXIT_BUDGET: Duration = Duration::from_secs(15);

#[test]
fn a_dead_writer_takes_the_process_down() {
    let dir = tempfile::tempdir().expect("a temporary data directory");
    let socket = short_socket_path();
    let stderr_path = socket.with_extension("stderr");
    let log = std::fs::File::create(&stderr_path).expect("create the stderr log");

    let mut child = logpress()
        .arg("--data")
        .arg(dir.path())
        .arg("run")
        .arg("--socket")
        .arg(&socket)
        .env(
            "LOGPRESS_WRITER_FAULT_MS",
            FAULT_AFTER.as_millis().to_string(),
        )
        .env("LOGPRESS_LOG", "warn")
        .stderr(std::process::Stdio::from(log))
        .spawn()
        .expect("spawn logpress");

    // Connect first, so a later failure means the agent went down, not that
    // it never came up.
    drop(connect(&socket));

    let deadline = Instant::now() + EXIT_BUDGET;
    let status = loop {
        match child.try_wait().expect("wait on the agent") {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                let stderr = std::fs::read_to_string(&stderr_path).unwrap_or_default();
                let _ = std::fs::remove_file(&socket);
                let _ = std::fs::remove_file(&stderr_path);
                panic!(
                    "the agent was still running {EXIT_BUDGET:?} after its writer stopped. \
                     It is listening on {} and storing nothing.\n{stderr}",
                    socket.display()
                );
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    };

    let stderr = std::fs::read_to_string(&stderr_path).unwrap_or_default();
    let _ = std::fs::remove_file(&stderr_path);

    assert!(
        !status.success(),
        "the agent exited zero after its writer stopped, so a supervisor reads \
         total data loss as a clean stop: {status}\n{stderr}"
    );
    assert!(
        UnixStream::connect(&socket).is_err(),
        "{} still accepts connections after the agent exited",
        socket.display()
    );
    let _ = std::fs::remove_file(&socket);
}
