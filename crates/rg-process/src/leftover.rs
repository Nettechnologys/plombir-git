//! The processes of a job whose runner was killed.
//!
//! A runner killed outright kills nobody: the shell of its job goes on, and so
//! does whatever that shell started. They are no children of the next runner, so
//! it finds them by what the first one gave them. Each has the job's file open
//! ([`crate::with_file_held_by_children`]), and a process that closed what it
//! inherited still has the job's workspace for its `HOME`.
//!
//! Only Linux shows both. Elsewhere the lock on the file at least tells whether
//! anybody has it open. On Windows nobody does: the processes of a job are killed
//! with its runner.

use std::fs::{File, TryLockError};
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

/// How long processes that were sent `SIGKILL` get to be gone.
const KILL_GRACE: Duration = Duration::from_secs(10);
/// How long to look for whoever holds the lock without being seen.
const UNSEEN_GRACE: Duration = Duration::from_secs(1);
const CHECK_INTERVAL: Duration = Duration::from_millis(50);

/// Kill every process that has `file` open or `home` for its `HOME`, and make
/// sure that none is left. An error says why that cannot be shown.
///
/// `file` was locked by the runner that is gone, and its processes share that
/// lock. Its name must be one no other file has. This blocks.
pub fn stop_processes_of(file: &Path, home: &Path) -> Result<(), String> {
    let begun = Instant::now();
    loop {
        let found = platform::kill_processes_of(file, home)
            .map_err(|error| format!("the processes of this machine cannot be listed: {error}"))?;
        if found == 0 {
            match is_held(file) {
                Ok(false) => return Ok(()),
                Ok(true) if platform::SEES_PROCESSES => {}
                Ok(true) => return Err("a process it started is still at work".to_string()),
                Err(error) => return Err(format!("{} cannot be locked: {error}", file.display())),
            }
        }
        if found == 0 && begun.elapsed() >= UNSEEN_GRACE {
            return Err(
                "a process it started is still at work, and this runner cannot see which"
                    .to_string(),
            );
        }
        if begun.elapsed() >= KILL_GRACE {
            return Err(format!("{found} of the processes it started do not end"));
        }
        std::thread::sleep(CHECK_INTERVAL);
    }
}

/// Whether a process other than this one works in `directory`: is in it, has
/// something of it open, or has it for its `HOME`. This blocks.
///
/// For what a lock does not show: a daemon closes the files it was started with
/// and lets go of every lock on them. A process of another user says nothing,
/// and off Linux none does.
pub fn is_worked_in(directory: &Path) -> io::Result<bool> {
    // The kernel names what a process has open by the path without links.
    platform::has_process_in(&[directory, &directory.canonicalize()?])
}

/// Whether somebody has the lock on `file`.
fn is_held(file: &Path) -> io::Result<bool> {
    let opened = match File::open(file) {
        Ok(opened) => opened,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    match opened.try_lock() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use std::ffi::OsStr;
    use std::io;
    use std::os::unix::ffi::OsStrExt as _;
    use std::path::{Path, PathBuf};

    pub(super) const SEES_PROCESSES: bool = true;

    /// The processes of this machine but this one, each with its directory in
    /// `/proc`.
    fn others() -> io::Result<impl Iterator<Item = (libc::pid_t, PathBuf)>> {
        Ok(std::fs::read_dir("/proc")?.flatten().filter_map(|entry| {
            let pid = entry
                .file_name()
                .to_str()?
                .parse::<libc::pid_t>()
                .ok()
                .filter(|pid| *pid > 0 && u32::try_from(*pid) != Ok(std::process::id()))?;
            Some((pid, entry.path()))
        }))
    }

    /// Whether a process is in one of `directories`, however it shows.
    pub(super) fn has_process_in(directories: &[&Path]) -> io::Result<bool> {
        let inside = |path: &Path| directories.iter().any(|own| path.starts_with(own));
        Ok(others()?.any(|(_, process)| {
            std::fs::read_link(process.join("cwd")).is_ok_and(|path| inside(&path))
                || open_files(&process).any(|path| inside(&path))
                || environment(&process)
                    .split(|byte| *byte == 0)
                    .filter_map(|entry| entry.strip_prefix(b"HOME="))
                    .any(|home| inside(Path::new(OsStr::from_bytes(home))))
        }))
    }

    /// Send `SIGKILL` to the processes [`super::stop_processes_of`] is about, and
    /// say how many there were. One of them may be starting another meanwhile, so
    /// only an answer of none is final.
    pub(super) fn kill_processes_of(file: &Path, home: &Path) -> io::Result<usize> {
        let name = file
            .file_name()
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        let home = [b"HOME=", home.as_os_str().as_bytes()].concat();
        let mut found = 0;
        for (pid, process) in others()? {
            let has_file = open_files(&process).any(|path| path.file_name() == Some(name));
            if !has_file
                && !environment(&process)
                    .split(|byte| *byte == 0)
                    .any(|entry| entry == home)
            {
                continue;
            }
            found += 1;
            // SAFETY: `kill` takes no memory, and `pid` is positive, so it names
            // one process.
            if unsafe { libc::kill(pid, libc::SIGKILL) } == -1 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::ESRCH) {
                    tracing::warn!(pid, %error, "a process of a killed runner's job could not be killed");
                }
            }
        }
        Ok(found)
    }

    // A process that ended meanwhile, or is another user's, says nothing.

    fn open_files(process: &Path) -> impl Iterator<Item = PathBuf> {
        std::fs::read_dir(process.join("fd"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|descriptor| std::fs::read_link(descriptor.path()).ok())
    }

    /// The variables of a process, a zero byte after each.
    fn environment(process: &Path) -> Vec<u8> {
        std::fs::read(process.join("environ")).unwrap_or_default()
    }
}

#[cfg(not(target_os = "linux"))]
mod platform {
    use std::path::Path;

    pub(super) const SEES_PROCESSES: bool = false;

    pub(super) fn has_process_in(_directories: &[&Path]) -> std::io::Result<bool> {
        Ok(false)
    }

    pub(super) fn kill_processes_of(_file: &Path, _home: &Path) -> std::io::Result<usize> {
        Ok(0)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::process::{Child, Command};
    use std::sync::Arc;

    /// Killed at the latest when the test ends.
    struct Sleeper(Child);

    impl Drop for Sleeper {
        fn drop(&mut self) {
            drop(self.0.kill());
            drop(self.0.wait());
        }
    }

    impl Sleeper {
        fn start(home: &Path, held: Option<&Arc<File>>) -> Self {
            let mut command = Command::new("sleep");
            command.arg("60").env_clear().env("HOME", home);
            if let Some(path) = std::env::var_os("PATH") {
                command.env("PATH", path);
            }
            if let Some(file) = held {
                crate::platform::keep_open_in_child(&mut command, Arc::clone(file));
            }
            Self(command.spawn().unwrap())
        }

        fn runs(&mut self) -> bool {
            self.0.try_wait().unwrap().is_none()
        }
    }

    #[test]
    fn the_processes_of_one_job_are_killed_and_no_others() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("41-of-this-test.processes.lock");
        let home = directory.path().join("41");
        let elsewhere = directory.path().join("42");
        let file = Arc::new(File::create(&path).unwrap());
        file.try_lock().unwrap();

        let mut with_file = Sleeper::start(&elsewhere, Some(&file));
        let mut with_home = Sleeper::start(&home, None);
        let mut of_another_job = Sleeper::start(&elsewhere, None);
        drop(file);
        assert!(is_held(&path).unwrap());

        stop_processes_of(&path, &home).unwrap();

        assert!(!is_held(&path).unwrap());
        for of_the_job in [&mut with_file, &mut with_home] {
            of_the_job.0.wait().unwrap();
        }
        assert!(of_another_job.runs());
    }

    #[test]
    fn a_process_is_seen_in_the_directory_it_works_in() {
        let directory = tempfile::tempdir().unwrap();
        let own = directory.path().join("41");
        // Its name begins as the first one's does.
        let another = directory.path().join("412");
        std::fs::create_dir(&own).unwrap();
        std::fs::create_dir(&another).unwrap();
        let file = Arc::new(File::create(own.join("log")).unwrap());
        let of_another = Sleeper::start(&another, None);
        assert!(!is_worked_in(&own).unwrap());

        for held in [None, Some(&file)] {
            let home = if held.is_some() { &another } else { &own };
            let _at_work = Sleeper::start(home, held);
            assert!(is_worked_in(&own).unwrap(), "{held:?}");
        }
        assert!(!is_worked_in(&own).unwrap());
        drop(of_another);
        assert!(!is_worked_in(&another).unwrap());
    }
}
