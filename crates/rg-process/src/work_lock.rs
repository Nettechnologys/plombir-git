//! The lock of what a piece of work changes, for the parts of the work that
//! outlive the future that asked for them.
//!
//! The embedded runner executes a pipeline under a file lock, and whoever has
//! the lock may delete the pipeline's workspace. Dropping the runner's future
//! gives the lock back, and killing the server does too, but neither stops
//! everything that works in that workspace:
//!
//! - **A blocking step** goes on, on its thread, after the task that waits for
//!   it is gone. [`run_blocking`] takes the lock along, so it is free only when
//!   the step is done.
//! - **A process a blocking step started** (`git worktree add`) goes on after the
//!   server is killed. It has the locked file open, and the system keeps the
//!   lock until the last such process is gone.
//! - **A Docker client that starts a container** would start it after the next
//!   server has found none. It has the file open too, see
//!   [`crate::container_start`].
//!
//! The processes of a job on the host are the caller's to decide about:
//! [`crate::with_file_held_by_children`].

use std::any::Any;
use std::fs::File;
use std::future::Future;
use std::sync::Arc;

tokio::task_local! {
    static CURRENT: WorkLock;
}

/// A lock that is held for as long as a clone of this is.
#[derive(Clone)]
pub struct WorkLock {
    file: Option<Arc<File>>,
    _held: Arc<dyn Any + Send + Sync>,
    work: Arc<tokio::sync::RwLock<()>>,
}

impl WorkLock {
    /// `held` gives the lock back when it is dropped; `file` is the locked file,
    /// where there is one.
    pub fn new(file: Option<Arc<File>>, held: impl Any + Send + Sync) -> Self {
        Self {
            file,
            _held: Arc::new(held),
            work: Default::default(),
        }
    }

    /// Do `work` under this lock.
    /// Join blocking work left behind when a timeout dropped its async caller.
    pub async fn drain(&self) {
        drop(self.work.write().await);
    }
    pub async fn drain_current() {
        if let Ok(lock) = CURRENT.try_with(Clone::clone) {
            lock.drain().await;
        }
    }

    pub async fn scope<F: Future>(self, work: F) -> F::Output {
        CURRENT.scope(self, work).await
    }

    /// [`Self::scope`], and every process that `work` starts by itself, not only
    /// in a blocking step, has the locked file open too.
    pub async fn scope_with_processes<F: Future>(self, work: F) -> F::Output {
        let file = self.file.clone();
        self.scope(crate::with_file_held_by_children(file, work))
            .await
    }
}

/// The locked file of the work that is being done now.
pub fn current_file() -> Option<Arc<File>> {
    CURRENT.try_with(|lock| lock.file.clone()).ok().flatten()
}

/// Do `step` on a thread that may block. The lock of the current work is held
/// until the step is done, whatever becomes of the caller, and by the processes
/// the step starts through this crate, along with every other file the caller's
/// would have open.
pub async fn run_blocking<T, F>(step: F) -> Result<T, tokio::task::JoinError>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let lock = CURRENT.try_with(Clone::clone).ok();
    let running = match &lock {
        Some(lock) => Some(lock.work.clone().read_owned().await),
        None => None,
    };
    let mut files = crate::files_held_by_children();
    files.extend(lock.as_ref().and_then(|lock| lock.file.clone()));
    tokio::task::spawn_blocking(move || {
        let done = crate::with_file_held_by_children_of(files, step);
        drop(lock);
        drop(running);
        done
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Says when it is dropped.
    struct Held(std::sync::mpsc::Sender<()>);

    impl Drop for Held {
        fn drop(&mut self) {
            self.0.send(()).ok();
        }
    }

    #[tokio::test]
    async fn a_step_keeps_the_lock_after_its_caller_is_gone() {
        let (begun_tx, begun) = std::sync::mpsc::channel();
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let (given_back_tx, given_back) = std::sync::mpsc::channel();
        let lock = WorkLock::new(None, Held(given_back_tx));
        let caller = tokio::spawn(lock.scope(run_blocking(move || {
            begun_tx.send(()).unwrap();
            wait.recv().ok();
        })));
        while begun.try_recv().is_err() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        assert!(
            given_back.try_recv().is_err(),
            "the lock was given back while the step was still at work"
        );
        go.send(()).unwrap();
        given_back
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the step is done, and its lock is not given back");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_process_of_a_blocking_step_has_the_locked_file_open() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("work.lock");
        let file = Arc::new(File::create(&path).unwrap());
        let list = || {
            let mut command = std::process::Command::new("sh");
            command.args(["-c", "ls -l /proc/$$/fd"]);
            let listed = crate::output_in_process_tree_with_timeout_and_limit(
                &mut command,
                std::time::Duration::from_secs(10),
                64 * 1024,
                64 * 1024,
            )
            .unwrap();
            match listed {
                crate::TimedOutput::Completed(output) => {
                    String::from_utf8_lossy(&output.stdout).into_owned()
                }
                _ => panic!("the listing did not complete"),
            }
        };
        let inside = WorkLock::new(Some(file), ())
            .scope(run_blocking(list))
            .await
            .unwrap();
        assert!(inside.contains("work.lock"), "{inside}");
        let outside = run_blocking(list).await.unwrap();
        assert!(!outside.contains("work.lock"), "{outside}");
    }
}
