//! What a runner leaves beside a job's workspace for the case that it is killed,
//! and what the next one does with it (card_16c81d80c763).
//!
//! A runner killed with `kill -9` stops nothing: the processes of its job go on,
//! and its container belongs to the Docker daemon. The next runner has to find
//! them, and to know that they are nobody's: another runner may be at work in the
//! same directory. Two locked files tell it. The system gives a lock back when
//! the last process that has the file open is gone.
//!
//! - **The mark** is open in the runner alone, so its lock is free once that
//!   runner is gone, whatever its job does. It holds the name of the container.
//! - **The file of the processes** is open in every process of the job, which is
//!   how they are found ([`rg_process::leftover`]) and shown to be gone.
//!
//! A job that is over takes both with it. One the runner was stopped in the
//! middle of leaves them, and the next runner finds nothing at work there.

use std::fs::{File, TryLockError};
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::executor::is_job_container_name;
use crate::workspace::{
    cleanup_root, job_files, job_mark_draft_path, job_mark_path, job_processes_path,
    marked_workspaces,
};

/// A job this runner is at work on.
pub(crate) struct JobMark {
    /// Its lock says that this runner lives.
    _runner: File,
    processes: Arc<File>,
}

impl JobMark {
    /// Mark the job in `workspace`, before anything of it runs. Nothing where
    /// that cannot be done, on a file system without locks for one: the job runs
    /// all the same, and what a killed runner leaves of it is not found.
    pub(crate) async fn begin(workspace: &Path, container: Option<&str>) -> Option<Self> {
        let (at, container) = (
            workspace.to_path_buf(),
            container.unwrap_or_default().to_string(),
        );
        let made = tokio::task::spawn_blocking(move || {
            Self::make(&at, &container).inspect_err(|_| remove_marks(&at))
        })
        .await
        .unwrap_or_else(|error| Err(io::Error::other(error)));
        match made {
            Ok(mark) => Some(mark),
            Err(error) => {
                tracing::warn!(
                    workspace = %workspace.display(),
                    %error,
                    "the job could not be marked as this runner's: if the runner is killed, the \
                     next one will not stop what the job left at work"
                );
                None
            }
        }
    }

    fn make(workspace: &Path, container: &str) -> io::Result<Self> {
        let processes = create_locked(&job_processes_path(workspace))?;
        // Under its own name the mark is locked and complete from the start, or a
        // runner that starts right now would take the job for abandoned.
        let draft = job_mark_draft_path(workspace);
        let mut runner = create_locked(&draft)?;
        runner.write_all(container.as_bytes())?;
        std::fs::rename(&draft, job_mark_path(workspace))?;
        Ok(Self {
            _runner: runner,
            processes: Arc::new(processes),
        })
    }

    /// The file every process of the job is to have open.
    pub(crate) fn processes(&self) -> Arc<File> {
        Arc::clone(&self.processes)
    }
}

fn create_locked(path: &Path) -> io::Result<File> {
    let file = File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(path)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(io::ErrorKind::WouldBlock.into()),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

/// Remove the workspace of a job that is over, and then its mark: a runner killed
/// in between leaves the rest to the next one.
pub(crate) async fn retire_job(job_id: i64, workspace: &Path, mark: Option<JobMark>) {
    let workspace = workspace.to_path_buf();
    let removed = tokio::task::spawn_blocking(move || {
        remove_workspace(&workspace);
        if let Some(mark) = mark {
            remove_marks(&workspace);
            drop(mark);
        }
    });
    if let Err(error) = removed.await {
        tracing::warn!(job_id, %error, "failed to remove what a job that is over left");
    }
}

/// The workspace of a job and the directories it had beside it.
fn remove_workspace(workspace: &Path) {
    remove(workspace);
    if let Err(error) = rg_process::job_directory::remove_beside(workspace) {
        tracing::warn!(
            path = %workspace.display(),
            %error,
            "failed to remove what a job had beside its workspace"
        );
    }
}

/// The mark goes last: while it is there, somebody comes back for the rest.
fn remove_marks(workspace: &Path) {
    for path in [
        job_mark_draft_path(workspace),
        job_processes_path(workspace),
        job_mark_path(workspace),
    ] {
        remove(&path);
    }
}

fn remove(path: &Path) {
    if let Err(error) = rg_process::job_directory::remove(path) {
        tracing::warn!(path = %path.display(), %error, "failed to remove what a job left");
    }
}

/// A job whose runner is gone.
struct AbandonedJob {
    /// The mark. Its lock keeps every other runner away meanwhile.
    _mark: File,
    workspace: PathBuf,
    container: Option<String>,
}

/// Stop what killed runners left at work and remove their files. `false` when
/// something may still be at work; its mark is left for another try.
pub(crate) async fn stop_abandoned_jobs() -> bool {
    let listed = tokio::task::spawn_blocking(|| abandoned_jobs(&cleanup_root()))
        .await
        .unwrap_or_else(|error| Err(io::Error::other(error)));
    let jobs = match listed {
        Ok(jobs) => jobs,
        Err(error) => {
            tracing::warn!(%error, "failed to look for the jobs of killed runners");
            return false;
        }
    };
    let mut stopped = true;
    for job in jobs {
        let workspace = job.workspace.display().to_string();
        match job.stop().await {
            Ok(()) => tracing::info!(%workspace, "stopped what a killed runner left of its job"),
            Err(error) => {
                stopped = false;
                tracing::warn!(
                    %workspace,
                    %error,
                    "what a killed runner left of its job may still be at work"
                );
            }
        }
    }
    stopped
}

/// The marked jobs no runner holds.
fn abandoned_jobs(temp_root: &Path) -> io::Result<Vec<AbandonedJob>> {
    let mut abandoned = Vec::new();
    for workspace in marked_workspaces(temp_root)? {
        let path = job_mark_path(&workspace);
        let mut mark = match File::options().read(true).write(true).open(&path) {
            Ok(mark) => mark,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "failed to open the mark of a job");
                continue;
            }
        };
        match mark.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => continue,
            Err(TryLockError::Error(error)) => {
                tracing::warn!(path = %path.display(), %error, "failed to lock the mark of a job");
                continue;
            }
        }
        // Whoever had the lock until now may have dealt with the job.
        if !path.exists() {
            continue;
        }
        let mut container = String::new();
        if let Err(error) = mark.read_to_string(&mut container) {
            tracing::warn!(path = %path.display(), %error, "failed to read the mark of a job");
            continue;
        }
        abandoned.push(AbandonedJob {
            _mark: mark,
            workspace,
            container: Some(container).filter(|name| is_job_container_name(name)),
        });
    }
    Ok(abandoned)
}

impl AbandonedJob {
    async fn stop(self) -> Result<(), String> {
        // The processes first: one of them may be a Docker client that is about
        // to start the container.
        let workspace = self.workspace.clone();
        tokio::task::spawn_blocking(move || {
            rg_process::leftover::stop_processes_of(&job_processes_path(&workspace), &workspace)
        })
        .await
        .map_err(|error| error.to_string())??;
        if let Some(container) = &self.container {
            rg_process::ci_services::remove_everything_of(
                std::ffi::OsStr::new("docker"),
                std::slice::from_ref(container),
                &[],
            )
            .await
            .map_err(|error| format!("its container {container} cannot be stopped: {error}"))?;
        }
        tokio::task::spawn_blocking(move || {
            remove_workspace(&self.workspace);
            for file in job_files(&self.workspace) {
                remove(&file);
            }
            remove_marks(&self.workspace);
            drop(self);
        })
        .await
        .map_err(|error| error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::job_workspace_path_in;

    #[tokio::test]
    async fn a_marked_job_is_abandoned_once_its_runner_is_gone() {
        let root = tempfile::tempdir().unwrap();
        assert!(abandoned_jobs(root.path()).unwrap().is_empty());
        let workspace = job_workspace_path_in(root.path(), 41);
        std::fs::create_dir_all(&workspace).unwrap();
        let name = crate::executor::job_container_name(41);

        let mark = JobMark::begin(&workspace, Some(&name)).await.unwrap();
        assert!(abandoned_jobs(root.path()).unwrap().is_empty());

        // As when the runner is killed, with a process of the job still alive.
        let processes = mark.processes();
        drop(mark);
        let abandoned = abandoned_jobs(root.path()).unwrap();
        assert_eq!(abandoned.len(), 1);
        assert_eq!(abandoned[0].workspace, workspace);
        assert_eq!(abandoned[0].container.as_ref(), Some(&name));
        // Another runner that starts now leaves it to the first.
        assert!(abandoned_jobs(root.path()).unwrap().is_empty());
        drop((abandoned, processes));

        for beside in ["steps", "unpacked"] {
            std::fs::create_dir_all(workspace.with_extension(beside).join("temp")).unwrap();
        }
        let job = abandoned_jobs(root.path()).unwrap().remove(0);
        let without_container = AbandonedJob {
            container: None,
            ..job
        };
        without_container.stop().await.unwrap();
        let left = std::fs::read_dir(workspace.parent().unwrap()).unwrap();
        assert_eq!(left.count(), 0);
    }

    #[tokio::test]
    async fn a_job_that_is_over_leaves_nothing() {
        let root = tempfile::tempdir().unwrap();
        let workspace = job_workspace_path_in(root.path(), 41);
        std::fs::create_dir_all(&workspace).unwrap();
        let mark = JobMark::begin(&workspace, None).await;
        assert!(mark.is_some());
        retire_job(41, &workspace, mark).await;
        let left = std::fs::read_dir(workspace.parent().unwrap()).unwrap();
        assert_eq!(left.count(), 0);
    }

    /// The name goes into a filter of `docker ps`, which is a pattern.
    #[test]
    fn a_mark_names_only_a_container_of_a_runner() {
        assert!(is_job_container_name(&crate::executor::job_container_name(
            7
        )));
        for other in [
            "",
            "plombir-git-runner-job-",
            "postgres",
            "plombir-git-runner-job-.*",
        ] {
            assert!(!is_job_container_name(other), "{other:?}");
        }
    }
}
