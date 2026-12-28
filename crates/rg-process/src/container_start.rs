//! How a runner starts a container: it creates it, has it written down, and only
//! then starts it.
//!
//! A container belongs to the Docker daemon. It outlives the server that started
//! it, and the next server has to stop it before the job runs again and before
//! its workspace is deleted. `docker run` leaves no moment to prepare for that:
//! until it answers nobody knows the container's ID, and a client that outlived
//! its server could still start one after the next server had looked and found
//! none. In two steps there is such a moment:
//!
//! 1. `docker create` makes the container and prints its ID. A container that was
//!    not started runs nothing and touches no file. One that a killed runner left
//!    like that is only litter, and [`crate::ci_services::sweep_orphans`] removes
//!    it by its label in its own time.
//! 2. The [`StartJournal`] of the work, when it has one, makes the ID durable. If
//!    it cannot, the container is not started.
//! 3. `docker start` starts that ID and no other. Its client holds the lock of
//!    the work ([`crate::work_lock`]), so whoever gets the lock next knows that no
//!    start is under way, and the record names every container that ever ran.
//!
//! The job's variables are read by `docker create`; the client that starts the
//! container has none of them.

use std::ffi::OsStr;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

/// Where a runner writes down the containers it starts.
pub trait StartJournal: Send + Sync {
    /// Record that the container with the ID `container` is about to start. When
    /// this returns `Ok`, the record outlives this process; on an error, which
    /// says why, the container does not start.
    fn about_to_start<'a>(
        &'a self,
        container: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>>;
}

tokio::task_local! {
    static JOURNAL: Arc<dyn StartJournal>;
}

/// Do `work`; every container it starts is written down in `journal` before.
pub async fn with_start_journal<F: Future>(journal: Arc<dyn StartJournal>, work: F) -> F::Output {
    JOURNAL.scope(journal, work).await
}

/// Why a container is not running: the exit code and the log to fail the job
/// with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotStarted {
    pub exit_code: i32,
    pub log: String,
}

impl std::fmt::Display for NotStarted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.log)
    }
}

impl std::error::Error for NotStarted {}

/// A container that exists, is written down, and does not run yet.
pub(crate) struct Created {
    pub(crate) id: String,
    /// What `docker create` had to say beside the ID, for the head of the log.
    pub(crate) notices: String,
}

/// Run `create`, a `docker create`, and write down what it made.
pub(crate) async fn create(
    program: &OsStr,
    create: &mut tokio::process::Command,
) -> Result<Created, NotStarted> {
    let output = finished("create", create).await?;
    let id = output
        .stdout
        .bytes()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .map(|text| text.trim().to_string())
        .filter(|id| is_container_id(id))
        .ok_or_else(|| NotStarted {
            exit_code: -1,
            log: format!(
                "docker create did not answer with the ID of a container, so nothing was \
                 started:\n{}",
                output.docker_log()
            ),
        })?;
    if let Ok(journal) = JOURNAL.try_with(Arc::clone) {
        if let Err(why) = journal.about_to_start(&id).await {
            let mut remove = crate::ci_services::REMOVE_CONTAINERS.to_vec();
            remove.push(&id);
            if let Err(error) = crate::ci_services::run_docker(program, &remove).await {
                tracing::warn!(container = id, %error, "a container that was not started could not be removed");
            }
            return Err(NotStarted {
                exit_code: -1,
                log: format!("The container was not started: {why}"),
            });
        }
    }
    let notices = output
        .stderr
        .bytes()
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default();
    Ok(Created { id, notices })
}

/// Start the container `id` and leave it running.
pub(crate) async fn start(program: &OsStr, id: &str) -> Result<(), NotStarted> {
    finished("start", &mut start_command(program, &[id]))
        .await
        .map(drop)
}

/// A client that starts the container `id`, prints what it prints and exits as
/// it does.
///
/// It holds the lock for as long as the container runs: there is no telling
/// from outside when it has started it.
pub(crate) fn attached(program: &OsStr, id: &str) -> tokio::process::Command {
    start_command(program, &["--attach", id])
}

fn start_command(program: &OsStr, args: &[&str]) -> tokio::process::Command {
    let mut command = crate::docker_job::client(program);
    command
        .env_clear()
        .envs(crate::job_environment::docker_run_environment())
        .arg("start")
        .args(args);
    if let Some(file) = crate::work_lock::current_file() {
        crate::platform::keep_open_in_child(command.as_std_mut(), file);
    }
    command
}

/// Run `docker <step>` to its end; an error unless it succeeded.
async fn finished(
    step: &str,
    command: &mut tokio::process::Command,
) -> Result<crate::CappedJobOutput, NotStarted> {
    let output = crate::output_ci_job_in_process_tree(command)
        .await
        .map_err(|error| NotStarted {
            exit_code: -1,
            log: format!(
                "Failed to run docker {step}: {}",
                crate::spawn_error::describe(&error, command.as_std())
            ),
        })?;
    if output.status.success() {
        return Ok(output);
    }
    let exit_code = output.status.code().unwrap_or(-1);
    Err(NotStarted {
        exit_code,
        log: format!(
            "docker {step} exited with code {exit_code}\n{}",
            output.docker_log()
        ),
    })
}

/// The 64 hexadecimal digits `docker create` prints.
fn is_container_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    const ID: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    /// A `docker` that lists its calls and answers `create` with `answer`.
    fn docker(state: &std::path::Path, answer: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let program = state.join("docker");
        std::fs::write(
            &program,
            format!(
                "#!/bin/sh\nstate=$(dirname \"$0\")\necho \"$*\" >> \"$state/calls\"\n\
                 [ \"$1\" = create ] && echo '{answer}'\nexit 0\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        program
    }

    /// Writes into the list of calls, or refuses to.
    struct Journal {
        calls: std::path::PathBuf,
        refuses: bool,
    }

    impl StartJournal for Journal {
        fn about_to_start<'a>(
            &'a self,
            container: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
            Box::pin(async move {
                if self.refuses {
                    return Err("the disk is full".to_string());
                }
                let mut calls = std::fs::read_to_string(&self.calls).unwrap();
                calls.push_str(&format!("written {container}\n"));
                std::fs::write(&self.calls, calls).map_err(|error| error.to_string())
            })
        }
    }

    async fn create_and_start(program: &OsStr) -> Result<(), NotStarted> {
        let mut command = crate::docker_job::client(program);
        command.args(["create", "image"]);
        let created = create(program, &mut command).await?;
        start(program, &created.id).await
    }

    #[tokio::test]
    async fn a_container_is_written_down_between_its_creation_and_its_start() {
        let state = tempfile::tempdir().unwrap();
        let program = docker(state.path(), ID);
        let calls = state.path().join("calls");
        for refuses in [false, true] {
            drop(std::fs::remove_file(&calls));
            let journal = Journal {
                calls: calls.clone(),
                refuses,
            };
            let started =
                with_start_journal(Arc::new(journal), create_and_start(program.as_os_str())).await;
            let seen = std::fs::read_to_string(&calls).unwrap();
            if refuses {
                let refused = started.unwrap_err();
                assert!(refused.log.contains("the disk is full"), "{refused}");
                assert_eq!(seen, format!("create image\nrm -f -v {ID}\n"));
            } else {
                started.unwrap();
                assert_eq!(seen, format!("create image\nwritten {ID}\nstart {ID}\n"));
            }
        }
    }

    #[tokio::test]
    async fn an_answer_that_is_no_id_starts_nothing() {
        let state = tempfile::tempdir().unwrap();
        let program = docker(state.path(), "job-1");
        let refused = create_and_start(program.as_os_str()).await.unwrap_err();
        assert!(refused.log.contains("job-1"), "{refused}");
        let calls = std::fs::read_to_string(state.path().join("calls")).unwrap();
        assert_eq!(calls, "create image\n");
    }
}
