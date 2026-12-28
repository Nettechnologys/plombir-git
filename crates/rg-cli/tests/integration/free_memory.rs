//! A running server gives the memory it is done with back to the system.

use std::process::Command;

use crate::running_server::RunningServer;

/// What it does is tested beside it. That a server does it at all shows in the
/// thread it does it on.
#[test]
fn a_server_runs_the_thread_that_gives_free_memory_back() {
    let dir = tempfile::tempdir().expect("an instance directory");
    let mut serve = Command::new(env!("CARGO_BIN_EXE_plombir-git"));
    serve
        .args(["serve", "--repo-root", "repos", "--host-key", "host_key"])
        .args(["--http-addr", "127.0.0.1:0", "--ssh-addr", "127.0.0.1:0"])
        .args(["--listen-address-file", "listening"])
        .args(["--db-url", "sqlite://plombir-git.db?mode=rwc"])
        .args([
            "--jwt-secret",
            "test-jwt-secret-long-enough-for-startup-validation",
            "--encryption-key",
            "test-at-rest-key-independent-from-the-jwt-secret",
        ])
        .current_dir(dir.path());
    let server = RunningServer::start(dir.path(), serve);
    let threads: Vec<String> = std::fs::read_dir(format!("/proc/{}/task", server.pid()))
        .expect("list the threads of the server")
        .filter_map(|thread| std::fs::read_to_string(thread.ok()?.path().join("comm")).ok())
        .collect();
    server.stop();
    assert!(
        threads.iter().any(|name| name.trim_end() == "free-memory"),
        "{threads:?}"
    );
}
