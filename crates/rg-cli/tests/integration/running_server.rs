//! A `plombir-git serve` process that is up, and does not outlive its test.

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub(crate) struct RunningServer(Child);

impl RunningServer {
    /// Run `command`, a `serve` told to write `<directory>/listening` with
    /// `--listen-address-file`, and wait until it has.
    pub(crate) fn start(directory: &Path, mut command: Command) -> Self {
        let addresses = directory.join("listening");
        let log_path = directory.join("server.log");
        let log = std::fs::File::create(&log_path).expect("create the log");
        let mut server = Self(
            command
                .stdout(log.try_clone().expect("a second handle of the log"))
                .stderr(log)
                .stdin(Stdio::null())
                .spawn()
                .expect("start the server"),
        );
        let deadline = Instant::now() + Duration::from_secs(60);
        while !addresses.exists() {
            let ended = server.0.try_wait().expect("ask for the server's status");
            assert!(
                ended.is_none() && Instant::now() < deadline,
                "the server did not start ({ended:?}):\n{}",
                std::fs::read_to_string(&log_path).unwrap_or_default()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        server
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    pub(crate) fn pid(&self) -> u32 {
        self.0.id()
    }

    /// Stop it the way a supervisor does.
    pub(crate) fn stop(mut self) {
        let pid = libc::pid_t::try_from(self.0.id()).expect("a process id");
        // SAFETY: a signal to the child this value owns and has not reaped.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
        assert!(self.0.wait().expect("wait for the server").success());
    }
}

/// `SIGKILL`, if it still runs: no handler and no clean-up.
impl Drop for RunningServer {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            self.0.kill().expect("kill the server");
            self.0.wait().expect("reap the server");
        }
    }
}
