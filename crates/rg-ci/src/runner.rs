//! Pipeline runner — executes CI jobs sequentially by stage.
//!
//! Supports two execution modes:
//! - **Local**: `sh -c` (default, when no `image` is specified)
//! - **Docker**: `sh -c` in a container of `<image>` (when `image` field is set)
//!
//! Security measures:
//! - All job executions are bounded by a configurable timeout (default 1 hour).
//! - When Docker is requested but unavailable, the job **fails** instead of
//!   silently falling back to local execution (prevents privilege escalation).
//! - Local execution sanitizes the environment to avoid leaking sensitive vars.
//! - On timeout the child process is killed (not just abandoned).

use anyhow::{Context, Result};
use sea_orm::DatabaseConnection;

use rg_core::ci::workspaces;
use rg_core::platform::held_directory::HeldDirectory;
use rg_db::ops::{
    pipeline_concurrency_ops,
    pipeline_ops::{self, HandBack},
};
use rg_process::archive_limit::{self, Limited};
use rg_process::job_environment::valid_environment_name;
use rg_process::packing::{Deadline, OutOfTime, Stop, StopOnDrop};
use rg_process::work_lock::{current_file as pipeline_lock_file, run_blocking};
use rg_process::workspace_archive::CacheNotice;

/// A healthy embedded job must report liveness well inside the HTTP watchdog's
/// ten-minute stale window. External runners do the same through their 30s
/// runner heartbeat.
const JOB_HEARTBEAT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// How often a pipeline that waits for its concurrency group asks whether its
/// turn has come.
const CONCURRENCY_GROUP_POLL: std::time::Duration = std::time::Duration::from_secs(1);

/// The longest pause between two attempts to stop what a finished pipeline of
/// the group left at work. Each of them asks the Docker daemon.
const LEFTOVER_RETRY: std::time::Duration = std::time::Duration::from_secs(8);

/// Poll an execution future and a scoped heartbeat loop together. The loop is
/// canceled as soon as execution completes, so no detached task can keep a
/// settled job alive. The callback seam keeps the timing contract directly
/// testable without a real 30-second wait.
///
/// The heartbeat is also how a cancellation reaches the work. It answers
/// whether the job is still this runner's to run; the first `false` drops the
/// execution future — which kills a local job's whole process tree — and comes
/// back as `None`. Before, the answer was only logged: a canceled deploy kept
/// running to its timeout, up to a day, and a `cancel-in-progress` group had
/// two of them going at once (card_a0377b61860e).
async fn with_job_heartbeat<T, Execution, Heartbeat, HeartbeatFuture>(
    execution: Execution,
    interval: std::time::Duration,
    mut heartbeat: Heartbeat,
) -> Option<T>
where
    Execution: std::future::Future<Output = T>,
    Heartbeat: FnMut() -> HeartbeatFuture,
    HeartbeatFuture: std::future::Future<Output = bool>,
{
    let heartbeat_loop = async move {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // `interval` ticks immediately once; the start transition already
        // stamped liveness, so the first refresh belongs one full period later.
        ticker.tick().await;
        loop {
            ticker.tick().await;
            if !heartbeat().await {
                return;
            }
        }
    };

    tokio::pin!(execution);
    tokio::pin!(heartbeat_loop);
    tokio::select! {
        // A job that finished in the same instant its cancellation was noticed
        // keeps its output; whether that output may still be published is
        // asked again by the caller.
        biased;
        output = &mut execution => Some(output),
        () = &mut heartbeat_loop => None,
    }
}

/// The scopes a job's `CI_JOB_TOKEN` is minted with when its context names
/// none: a native job, or one translated before `permissions:` was read. An
/// Actions job carries its own ([`rg_process::ci_steps::JobContext::token_scopes`]).
const DEFAULT_CI_TOKEN_SCOPES: &str = rg_core::ci::NATIVE_JOB_TOKEN_SCOPES;

/// The archives of JavaScript actions' files, read from this server's store.
pub(crate) struct ServerActionArchives {
    pub(crate) root: std::path::PathBuf,
}

impl rg_process::ci_steps::ActionArchives for ServerActionArchives {
    fn fetch<'a>(
        &'a self,
        key: &'a str,
        into: &'a std::path::Path,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            if key.len() != 64 || !key.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(format!("`{key}` is not the key of an action's files"));
            }
            let archive = self.root.join(format!("{key}.tar"));
            let into = into.to_path_buf();
            run_blocking(move || std::fs::copy(archive, into))
                .await
                .unwrap_or_else(|error| Err(std::io::Error::other(error)))
                .map(|_| ())
                .map_err(|error| format!("the archive of the action's files: {error}"))
        })
    }
}

/// The caches of a job's own actions, read from and saved to this server's store.
struct ServerCaches<'a> {
    notice: &'a CacheNotice,
    attempt: i64,
    runner: &'a PipelineRunner,
    job_id: i64,
}

impl rg_process::ci_steps::BuiltInCaches for ServerCaches<'_> {
    fn restore<'a>(
        &'a self,
        key: &'a str,
        paths: &'a [String],
    ) -> rg_process::ci_steps::CacheAnswer<'a, bool> {
        Box::pin(async move {
            let (key, _) =
                cache_of(key, paths.to_vec(), &[]).map_err(|error| format!("{error:#}"))?;
            self.runner
                .restore_versioned_cache(&key, &[], paths, false, self.notice)
                .await
                .map(|hit| hit.is_some())
                .map_err(|error| format!("{error:#}"))
        })
    }

    fn restore_versioned<'a>(
        &'a self,
        key: &'a str,
        restore_keys: &'a [String],
        paths: &'a [String],
        lookup_only: bool,
    ) -> rg_process::ci_steps::CacheAnswer<'a, Option<rg_process::ci_steps::CacheRestoreOutcome>>
    {
        Box::pin(async move {
            self.runner
                .restore_versioned_cache(key, restore_keys, paths, lookup_only, self.notice)
                .await
                .map_err(|error| format!("{error:#}"))
        })
    }

    fn save_versioned<'a>(
        &'a self,
        key: &'a str,
        paths: &'a [String],
    ) -> rg_process::ci_steps::CacheAnswer<'a, bool> {
        Box::pin(async move {
            self.runner
                .save_versioned_cache_in_step(self.job_id, self.attempt, key, paths, self.notice)
                .await
                .map_err(|error| format!("{error:#}"))
        })
    }
}

/// The artifacts of a job's own `actions/upload-artifact` and
/// `actions/download-artifact` steps, backed directly by this server's DB and
/// blob storage.
struct ServerArtifacts<'a> {
    runner: &'a PipelineRunner,
    job_id: i64,
    attempt: i64,
}

impl rg_process::ci_steps::BuiltInArtifacts for ServerArtifacts<'_> {
    fn publish<'a>(
        &'a self,
        request: rg_process::ci_steps::UploadRequest<'a>,
    ) -> rg_process::ci_steps::ArtifactAnswer<'a, rg_process::ci_steps::Uploaded> {
        Box::pin(async move {
            self.runner
                .publish_step_artifact(self.job_id, self.attempt, request)
                .await
                .map_err(|error| format!("{error:#}"))
        })
    }

    fn download<'a>(
        &'a self,
        wanted: &'a rg_process::artifact_files::Wanted,
    ) -> rg_process::ci_steps::ArtifactAnswer<'a, Vec<String>> {
        Box::pin(async move {
            self.runner
                .download_step_artifacts(wanted)
                .await
                .map_err(|error| format!("{error:#}"))
        })
    }
}

/// Outcome of running one pipeline stage.
enum StageOutcome {
    /// The stage finished, and this is what it came to.
    Completed(Outcome),
    /// Everything of the stage ran but a `manual` job or a job awaiting
    /// environment approval, so no further stages should run.
    Paused,
    /// The pipeline settled behind this runner's back — a cancellation landed
    /// while the stage was executing. Nothing more may be written for it: the
    /// server has already answered `canceled` to whoever asked.
    Settled,
    /// The process is stopping. The job this runner was holding has been handed
    /// back to `pending`, and nothing about the stage or the pipeline is
    /// rewritten: they are unfinished, not failed, and saying `failed` here
    /// would blame a restart on the code being built (card_34368880dc20).
    Interrupted,
}

/// What going through the jobs of a stage once came to.
enum Walk {
    /// This runner is to do no more of the stage.
    Stopped(StageOutcome),
    /// Every job has been looked at. `gate` is what the stage still waits for.
    Through {
        outcome: Outcome,
        gate: Option<&'static str>,
    },
}

/// What a stage or the pipeline comes to, the worse the greater
/// ([`pipeline_ops::outcome_of_stage`]).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Outcome {
    Success,
    /// Something of it was canceled alone, by its concurrency group.
    Canceled,
    /// A job failed that was not allowed to.
    Failed,
}

impl Outcome {
    fn status(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Canceled => "canceled",
            Self::Failed => "failed",
        }
    }
}

/// How the wait for a pipeline's turn in its `concurrency.group` ended.
enum Turn {
    /// The pipeline may begin.
    Come,
    /// It is not this runner's to begin: it has finished, or waits for a person.
    Over,
    /// The server is stopping. The next one picks the pipeline up as any other
    /// unfinished one.
    Stopping,
}

/// Whether a job may start, as far as the concurrency group it joined says.
enum JobTurn {
    Come,
    NotYet,
    /// The server is stopping. The job keeps its place.
    Stopping,
}

/// What the walk of a stage knows of the turns of its jobs.
#[derive(Default)]
struct TurnsOfJobs {
    /// [`PipelineRunner::what_is_ahead`]'s, for all of them.
    stopped: std::collections::BTreeSet<i64>,
    /// What the log of each says it waits for.
    said: std::collections::HashMap<i64, String>,
}

/// What stands between a pipeline and its turn.
enum Ahead {
    /// Nothing, or it does not matter any more.
    Nothing(Turn),
    /// This earlier pipeline of the group is active.
    Active(i64),
    /// This earlier pipeline has finished, and what it started may not have.
    Unstopped(i64, String),
}

/// Longest this runner waits on `docker rm`.
///
/// The stop path is on a stopwatch — the process has been told to go and will be
/// `SIGKILL`ed if it dawdles — so an unreachable Docker daemon must cost a
/// bounded pause, not the whole remaining grace window. Same number and same
/// reasoning as the external runner's (card_3027b2187d42).
const CONTAINER_REMOVAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// Longest a job of steps waits to end until its container is gone, when Docker did not
/// remove it. The external runner waits as long.
const CONTAINER_STOP_PATIENCE: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// The container name a job runs under.
///
/// One function rather than a `format!` at each site: the stop path removes the
/// container by name, so a name that drifts from the one `docker create --name`
/// was given leaves a live container behind with nothing pointing at it.
fn job_container_name(job_id: i64, runner_id: uuid::Uuid) -> String {
    format!("plombir-git-job-{job_id}-{}", runner_id.simple())
}

/// How often a runner asks again for a pipeline somebody else is executing.
const PIPELINE_LOCK_RETRY: std::time::Duration = std::time::Duration::from_millis(500);

/// How long a pipeline waits for its repository while that is being renamed, which can
/// take any time: the files of its packages move along. After that it has failed.
const RENAME_PATIENCE: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// How often it asks. Each time waits a little by itself, but not for every reason.
const REPOSITORY_RETRY: std::time::Duration = std::time::Duration::from_secs(1);

/// How often in a row it asks a database again that did not answer. After that the
/// pipeline is left to the recovery, which comes for it in ten minutes.
const DATABASE_RETRIES: u32 = 3;

/// The containers started for a pipeline's jobs, for the runner that finds the
/// pipeline unfinished.
#[derive(serde::Serialize, serde::Deserialize)]
struct ContainersRecord {
    /// The runner that started them.
    runner: String,
    /// The daemon they run under.
    daemon: rg_process::ci_services::DaemonIdentity,
    /// The names of the jobs' containers; a job's services are named after it.
    jobs: Vec<String>,
    /// The ID of every container that was started, or was about to be.
    containers: Vec<String>,
}

fn read_containers_record(path: &std::path::Path) -> Result<Option<ContainersRecord>> {
    match std::fs::read(path) {
        Ok(text) => serde_json::from_slice(&text)
            .map(Some)
            .with_context(|| format!("{} cannot be read as a record", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("failed to read {}", path.display())),
    }
}

/// Write `record` to `path` so that it is there after a power cut, whole.
fn write_containers_record(path: &std::path::Path, record: &ContainersRecord) -> Result<()> {
    use std::io::Write as _;

    let text = serde_json::to_vec(record).context("serialize the containers record")?;
    let unfinished = path.with_extension("containers.new");
    let write = || -> std::io::Result<()> {
        let mut file = std::fs::File::create(&unfinished)?;
        file.write_all(&text)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&unfinished, path)?;
        // The new name is part of the directory. Not every file system can make
        // one durable, and there the rename is all there is.
        #[cfg(unix)]
        if let Some(directory) = path.parent() {
            use std::io::ErrorKind::{InvalidInput, Unsupported};
            match std::fs::File::open(directory)?.sync_all() {
                Err(error) if !matches!(error.kind(), InvalidInput | Unsupported) => {
                    return Err(error)
                }
                _ => {}
            }
        }
        Ok(())
    };
    write().with_context(|| format!("failed to write {}", path.display()))
}

/// Writes the containers of one job into the pipeline's [`ContainersRecord`].
struct JobContainersJournal {
    docker_program: std::path::PathBuf,
    record: std::path::PathBuf,
    runner: String,
    /// The name of the job's container.
    job: String,
}

impl rg_process::container_start::StartJournal for JobContainersJournal {
    fn about_to_start<'a>(
        &'a self,
        container: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            self.write_down(container)
                .await
                .map_err(|error| format!("{error:#}"))
        })
    }
}

impl JobContainersJournal {
    /// Add `container` to the record. The daemon is asked after it has made the
    /// container: were it another one by then, it would not know the ID that is
    /// about to be started.
    async fn write_down(&self, container: &str) -> Result<()> {
        let daemon = rg_process::ci_services::identify_daemon(self.docker_program.as_os_str())
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "it cannot be told which Docker daemon has it, so after a crash nobody could \
                     stop it: {error}"
                )
            })?;
        let path = self.record.clone();
        let (runner, job, container) =
            (self.runner.clone(), self.job.clone(), container.to_string());
        run_blocking(move || -> Result<()> {
            let mut record = read_containers_record(&path)?.unwrap_or_else(|| ContainersRecord {
                runner,
                daemon: daemon.clone(),
                jobs: Vec::new(),
                containers: Vec::new(),
            });
            if record.daemon != daemon {
                anyhow::bail!(
                    "the pipeline's containers are with {}, and this one is with {daemon}",
                    record.daemon
                );
            }
            if !record.jobs.contains(&job) {
                record.jobs.push(job);
            }
            record.containers.push(container);
            write_containers_record(&path, &record)
        })
        .await?
    }
}

/// Pipeline runner that executes stages/jobs sequentially.
pub struct PipelineRunner {
    db: DatabaseConnection,
    /// Distinguishes this embedded runner from other instances sharing Docker.
    runner_id: uuid::Uuid,
    /// Where the runner's own writes go — the job heartbeat, `running`, the
    /// result and the graph roll-up it makes due. A runner with a job in hand
    /// writes steadily, and on the shared pool every one of those writes waits
    /// in SQLite's busy handler on a connection a reader needs; on the write
    /// pool it waits in the pool's queue (card_a84b25c9efbe). Every write
    /// moved here is one statement, or a transaction whose body only ever
    /// sees its own `tx`, so nothing holds this pool while asking it for a
    /// second connection. `db` itself until [`Self::set_write_pool`].
    db_write: DatabaseConnection,
    /// The directory every repository on this instance lives under — the same
    /// root the HTTP process hands to `LocalBlobStorage`, so an artifact this
    /// runner publishes is found under the key the download route resolves.
    /// Handed in by whoever triggered the pipeline, never inferred from the
    /// path of the repository: a namespace layout with another depth would have put
    /// workspaces, caches and artifacts somewhere the HTTP side never looks
    /// (card_a3fbb5635ad1).
    storage_root: std::path::PathBuf,
    /// See [`Self::directory`]. Whatever may go on after this runner is dropped takes a
    /// part of it along.
    directory: tokio::sync::OnceCell<std::sync::Arc<HeldDirectory>>,
    /// How long this runner waits for a repository that is being renamed.
    rename_patience: std::time::Duration,
    /// How often it asks for it meanwhile.
    repository_retry: std::time::Duration,
    #[cfg(test)]
    repo_path: std::path::PathBuf,
    pipeline_id: i64,
    repo_id: i64,
    /// Signs `CI_JOB_TOKEN`. Not the key the repository's CI secrets are
    /// encrypted with — see [`PipelineRunner::set_encryption_key`].
    jwt_secret: Option<String>,
    /// Opens `ci_secrets.encrypted_value`. Split from `jwt_secret` by
    /// card_d740512de0a8: they were one value, so rotating the token-signing
    /// secret made every stored CI secret undecryptable and each job failed on
    /// its own with "failed to decrypt CI secret".
    encryption_key: Option<String>,
    docker_enabled: bool,
    /// Whether a job without an `image:` may execute as a shell directly on the
    /// host. Defaults to `false` (secure): imageless jobs are refused so that
    /// pushed CI config cannot run arbitrary code on the server. Enabled only on
    /// trusted single-tenant instances via `ci.allow_host_runner = true`.
    allow_host_runner: bool,
    oidc_token_url: Option<String>,
    /// Per-job timeout in seconds (0 = no timeout).
    pub(crate) job_timeout_secs: u64,
    /// Hub and SMTP wiring for the post-push hooks a successful pipeline
    /// spawns. Default (both `None`) keeps every storage-side effect and drops
    /// only the real-time events and the mail — see [`crate::CiNotifications`].
    notifications: crate::CiNotifications,
    /// Labels this runner answers to, for the `tags:` / `runs-on:` a job
    /// declares. Defaults to [`rg_core::ci::default_runner_labels`]; the
    /// operator replaces the list with `ci.runner_labels`.
    ///
    /// Before it existed the in-process runner carried no labels and never
    /// asked: `find_pending_job_matching_labels` is the external scheduler's
    /// question, reachable only from the poll route, so a job that asked to run
    /// somewhere else ran here (card_4f7703a8b575).
    runner_labels: Vec<String>,
    /// The process-wide graceful-shutdown signal, when the embedder has one.
    ///
    /// `None` for a test or a one-off `rg-cli` command: the pipeline then runs
    /// to its end, exactly as before. See [`PipelineRunner::set_shutdown`].
    shutdown: Option<tokio::sync::watch::Receiver<bool>>,

    /// Until when a stopping server waits for Docker: [`Self::stop_deadline`].
    stop_until: std::sync::OnceLock<tokio::time::Instant>,
    /// [`Self::stop_what_the_last_job_left`].
    may_have_left_a_container: std::sync::atomic::AtomicBool,
    /// [`Self::note_the_end`].
    ended_here: std::sync::atomic::AtomicBool,
    /// Executable used for Docker CLI calls.
    ///
    /// Production always uses `docker`; keeping the program on the runner lets
    /// timeout tests use an isolated daemon/client fixture without mutating the
    /// process-wide `PATH` seen by the rest of the test binary.
    docker_program: std::path::PathBuf,
    /// How often a running job refreshes its liveness — and, with the same
    /// read, learns whether it was canceled. [`JOB_HEARTBEAT_INTERVAL`] in
    /// production; a test shortens it rather than waiting half a minute.
    job_heartbeat_interval: std::time::Duration,
    /// `[limits]` — what the caches and artifacts this runner publishes are
    /// held to. See [`PipelineRunner::set_storage_limits`].
    storage_limits: rg_core::storage_quota::StorageLimits,
    /// `[ci]` job container ceiling. See [`PipelineRunner::set_job_limits`].
    job_limits: rg_process::docker_job::JobLimits,
    /// `[ci.label_images]`. See [`PipelineRunner::set_label_images`].
    label_images: rg_process::label_images::LabelImages,
    /// `[ci] actions_*`: nothing this runner does itself asks for it, but the
    /// pipeline of a merge it unblocks is read under it.
    actions_policy: crate::actions::ActionsPolicy,
    /// See [`PipelineRunner::set_agents_enabled`].
    pub(crate) agents_enabled: bool,
}

/// What a job runs with: its variables, the values its log masks, the
/// variables it set and does not get, and — for an agent run's job — whom it
/// may reach (ADR-0001 D8).
type JobEnvironment = (
    Vec<(String, String)>,
    Vec<String>,
    Vec<String>,
    Option<rg_process::egress::EgressPolicy>,
);

impl PipelineRunner {
    /// A runner of `pipeline_id`. Without Docker it has only the host for the jobs, and
    /// that is off as well until [`Self::set_allow_host_runner`].
    pub(crate) fn with_job_timeout(
        db: DatabaseConnection,
        storage_root: &std::path::Path,
        pipeline_id: i64,
        docker_enabled: bool,
        job_timeout_secs: u64,
    ) -> Self {
        Self {
            db_write: db.clone(),
            db,
            runner_id: uuid::Uuid::new_v4(),
            storage_root: storage_root.to_path_buf(),
            directory: Default::default(),
            rename_patience: RENAME_PATIENCE,
            repository_retry: REPOSITORY_RETRY,
            #[cfg(test)]
            repo_path: Default::default(),
            pipeline_id,
            repo_id: 0,
            jwt_secret: None,
            encryption_key: None,
            docker_enabled,
            allow_host_runner: false,
            oidc_token_url: None,
            job_timeout_secs,
            notifications: crate::CiNotifications::default(),
            runner_labels: rg_core::ci::default_runner_labels(),
            shutdown: None,
            stop_until: Default::default(),
            may_have_left_a_container: Default::default(),
            ended_here: Default::default(),
            docker_program: "docker".into(),
            job_heartbeat_interval: JOB_HEARTBEAT_INTERVAL,
            storage_limits: rg_core::storage_quota::StorageLimits::default(),
            job_limits: rg_process::docker_job::JobLimits::default(),
            label_images: Default::default(),
            actions_policy: crate::actions::ActionsPolicy::default(),
            agents_enabled: false,
        }
    }

    /// A runner whose repository is at `repo_path`, wherever its row says it is.
    #[cfg(test)]
    pub(crate) fn new(
        db: DatabaseConnection,
        storage_root: &std::path::Path,
        repo_path: &std::path::Path,
        pipeline_id: i64,
    ) -> Self {
        let timeout = rg_core::ci::DEFAULT_JOB_TIMEOUT_SECS;
        let mut runner = Self::with_job_timeout(db, storage_root, pipeline_id, true, timeout);
        runner.repo_path = repo_path.to_path_buf();
        let held = HeldDirectory::open(repo_path).ok();
        runner.directory = tokio::sync::OnceCell::new_with(held.map(std::sync::Arc::new));
        runner
    }

    /// [`Self::new`] without Docker.
    #[cfg(test)]
    pub(crate) fn new_local_only(
        db: DatabaseConnection,
        storage_root: &std::path::Path,
        repo_path: &std::path::Path,
        pipeline_id: i64,
    ) -> Self {
        let mut runner = Self::new(db, storage_root, repo_path, pipeline_id);
        runner.docker_enabled = false;
        runner
    }

    /// Hold the caches and artifacts this runner publishes to the instance's
    /// `[limits]`.
    ///
    /// The external runners' routes check the repository budget before they
    /// store anything; this runner publishes through the same core functions
    /// without a route in front of it, so the limits have to be handed to it
    /// or a job here stores what a job on an external runner could not.
    pub fn set_storage_limits(&mut self, limits: rg_core::storage_quota::StorageLimits) {
        self.storage_limits = limits;
    }

    /// `[ci]` `job_memory` / `job_cpus` / `job_pids`: the ceiling every job
    /// container this runner starts runs under. The operator's setting; the
    /// pipeline it runs has no say (see [`rg_process::docker_job::JobLimits`]).
    pub fn set_job_limits(&mut self, limits: rg_process::docker_job::JobLimits) {
        self.job_limits = limits;
    }

    /// `[ci] actions_*`, for the pipelines of the merges this runner unblocks.
    pub fn set_actions_policy(&mut self, policy: crate::actions::ActionsPolicy) {
        self.actions_policy = policy;
    }

    /// `[agents] enabled`: whether an agent run's job may be prepared here at
    /// all. Off unless said otherwise, as the setting is: such a job is
    /// refused without its model key or a token.
    pub fn set_agents_enabled(&mut self, enabled: bool) {
        self.agents_enabled = enabled;
    }

    /// The git directory of the repository, open from the first time somebody asks. It is
    /// found by the id of the repository, and nothing here reads or writes another one:
    /// the address the pipeline was triggered at can be another repository's by now.
    async fn directory(&self) -> Result<std::sync::Arc<HeldDirectory>> {
        let found = self.directory.get_or_try_init(|| async {
            let (db, root) = (&self.db, self.storage_root());
            let held =
                rg_core::repo::reading::look_for_directory_of(db, root, self.repo_id).await?;
            anyhow::Ok(std::sync::Arc::new(held))
        });
        found.await.cloned()
    }

    /// Open [`Self::directory`], once a rename under way is over. Not for a pipeline that
    /// ends meanwhile.
    async fn wait_for_the_repository(&self) -> Result<Turn> {
        let patient = tokio::time::Instant::now() + self.rename_patience;
        let mut unanswered = 0;
        let mut said = String::new();
        loop {
            let found = tokio::select! {
                found = self.look_for_the_repository() => found,
                () = self.shutdown_requested() => return Ok(Turn::Stopping),
            };
            let error = match found {
                Ok(turn) => return Ok(turn),
                Err(error) => error,
            };
            let reason = format!("{error:#}");
            let pipeline_id = self.pipeline_id;
            if rg_db::is_database_error(&error) {
                if unanswered == DATABASE_RETRIES {
                    return Err(error);
                }
                unanswered += 1;
            } else if !error.is::<rg_core::error::TryAgain>() {
                return Err(error);
            } else if tokio::time::Instant::now() >= patient {
                tracing::warn!(pipeline_id, "the pipeline waits no longer: {reason}");
                return Err(rg_core::repo::reading::is_moving());
            } else {
                unanswered = 0;
            }
            if said != reason {
                tracing::warn!(
                    pipeline_id,
                    "the pipeline waits for its repository: {reason}"
                );
                said = reason;
            }
            tokio::select! {
                () = tokio::time::sleep(self.repository_retry) => {}
                () = self.shutdown_requested() => return Ok(Turn::Stopping),
            }
        }
    }

    async fn look_for_the_repository(&self) -> Result<Turn> {
        if !self.is_still_to_run().await? {
            return Ok(Turn::Over);
        }
        self.directory().await?;
        Ok(Turn::Come)
    }

    /// Set the repository ID (for CI_JOB_TOKEN generation).
    pub fn set_repo_id(&mut self, repo_id: i64) {
        self.repo_id = repo_id;
    }

    /// Allow (or forbid) executing imageless jobs as a shell on the host.
    ///
    /// Off by default. Turn on only for trusted, single-tenant deployments via
    /// `ci.allow_host_runner = true`; on shared/public instances leaving it off
    /// forces every job into a Docker sandbox or an external runner.
    pub fn set_allow_host_runner(&mut self, allow: bool) {
        self.allow_host_runner = allow;
    }

    /// Replace the labels this runner answers to.
    ///
    /// An empty list is the honest description of a runner that answers to
    /// nothing, and it is a legitimate setting: it refuses every job that
    /// declares a label, which is what an operator who wants all routed work to
    /// wait for a real runner asks for.
    pub fn set_runner_labels(&mut self, labels: Vec<String>) {
        self.runner_labels = labels;
    }

    /// The images of `[ci.label_images]`: a job that names none and asks for one of
    /// these labels runs in the image of that label.
    pub fn set_label_images(&mut self, images: rg_process::label_images::LabelImages) {
        self.label_images = images;
    }

    /// Set the JWT secret (for CI_JOB_TOKEN generation).
    /// If not set, CI_JOB_TOKEN will not be provided.
    pub fn set_jwt_secret(&mut self, secret: String) {
        self.jwt_secret = Some(secret);
    }

    /// Set the at-rest encryption key (for decrypting the repository's CI
    /// secrets). If not set, no repository secrets are injected into jobs.
    pub fn set_encryption_key(&mut self, secret: String) {
        self.encryption_key = Some(secret);
    }

    pub fn set_oidc_token_url(&mut self, url: String) {
        self.oidc_token_url = Some(url);
    }

    /// Wire this runner's post-success hooks to the process's notification hub
    /// and SMTP configuration, so a merge this pipeline unblocks is as visible
    /// as the same merge made over REST (card_85b8d59246b5).
    pub fn set_notifications(&mut self, notifications: crate::CiNotifications) {
        self.notifications = notifications;
    }

    /// Send the runner's own writes through `db_write` — see the field.
    pub fn set_write_pool(&mut self, db_write: DatabaseConnection) {
        self.db_write = db_write;
    }

    /// Tell this runner about the process's graceful-shutdown signal.
    ///
    /// `plombir-git serve` fans one `watch` channel out to the HTTP server, the
    /// SSH transport and every background worker. The embedded pipeline runner
    /// was the consumer it never reached: a `SIGTERM` severed the pipeline
    /// wherever it stood and left its `pipeline_jobs` row `running` until the
    /// stuck-job sweep reclaimed it ten minutes later. Worse than the same
    /// event on an external runner, because this executor is the *same process*
    /// that is at that moment draining HTTP, the log queue and the delivery
    /// tracker — and on an instance with no external runner it is the only
    /// executor there is (card_34368880dc20).
    ///
    /// With the signal wired, the interrupted job's container is removed and
    /// its row goes straight back to `pending`; the drain that makes the write
    /// land is `rg_core::task_tracker::ci_tracker()`.
    pub fn set_shutdown(&mut self, shutdown: Option<tokio::sync::watch::Receiver<bool>>) {
        self.shutdown = shutdown;
    }

    /// Point this runner at an isolated Docker CLI fixture.
    #[cfg(test)]
    fn set_docker_program(&mut self, program: impl Into<std::path::PathBuf>) {
        self.docker_program = program.into();
    }

    /// Shorten the liveness period so a test can watch a cancellation land.
    #[cfg(test)]
    pub(crate) fn set_job_heartbeat_interval(&mut self, interval: std::time::Duration) {
        self.job_heartbeat_interval = interval;
    }

    /// Build every Docker client with the same drop contract.
    ///
    /// The timeout boundary owns the returned future, not the child handle. If
    /// it expires, dropping `output()` must kill the Docker CLI; otherwise a
    /// wedged client survives even after the job has been recorded as failed.
    fn docker_command(&self) -> tokio::process::Command {
        rg_process::docker_job::client(&self.docker_program)
    }

    fn job_container_name(&self, job_id: i64) -> String {
        job_container_name(job_id, self.runner_id)
    }

    /// Force-remove the container a job ran in, and its services first: they are
    /// named after it, and their network cannot go while it is still on it —
    /// `remove_services_of` disconnects it before removing the network.
    async fn remove_job_container(&self, job_id: i64) {
        self.may_have_left_a_container
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.remove_job_services(job_id).await;
        self.remove_only_job_container(job_id).await;
    }

    async fn remove_job_services(&self, job_id: i64) {
        rg_process::ci_services::remove_services_of(
            self.docker_program.as_os_str(),
            &self.job_container_name(job_id),
        )
        .await;
    }

    /// The Docker client is attached to the container, but the container is still
    /// not this process's child: dropping the Docker *client* leaves daemon-owned
    /// work running, so it has to be removed by name. Never fails the caller —
    /// there is nothing left to abort — but the failure is named, because what it
    /// leaves behind holds CPU, memory and the job's workspace mount.
    async fn remove_only_job_container(&self, job_id: i64) {
        let container_name = self.job_container_name(job_id);
        let mut command = self.docker_command();
        command
            .args(rg_process::ci_services::REMOVE_CONTAINERS)
            .arg(&container_name);
        let removal = command.output();
        match tokio::time::timeout(CONTAINER_REMOVAL_TIMEOUT, removal).await {
            Ok(Ok(output)) if output.status.success() => {}
            Ok(Ok(output)) => tracing::warn!(
                job_id,
                status = ?output.status.code(),
                stderr = %String::from_utf8_lossy(&output.stderr).trim(),
                "failed to remove the job's docker container"
            ),
            Ok(Err(error)) => {
                tracing::warn!(job_id, %error, "failed to remove the job's docker container")
            }
            Err(_) => tracing::warn!(
                job_id,
                "`docker rm` did not answer within {CONTAINER_REMOVAL_TIMEOUT:?}; the job's \
                 container may still be running"
            ),
        }
    }

    /// Remove everything named after the job's container, its services included.
    /// Whether all of it is shown to be gone before [`Self::stop_deadline`].
    async fn containers_are_gone(&self, job_id: i64) -> bool {
        let removal = self.remove_containers_until_gone(job_id);
        tokio::time::timeout_at(self.stop_deadline(), removal)
            .await
            .is_ok()
    }

    async fn remove_containers_until_gone(&self, job_id: i64) {
        let owner = [self.job_container_name(job_id)];
        while let Err(error) = rg_process::ci_services::remove_everything_of(
            self.docker_program.as_os_str(),
            &owner,
            &[],
        )
        .await
        {
            tracing::debug!(job_id, %error, "the job's containers are still there");
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
    }

    /// Wait until the container of a job of steps is gone that Docker did not remove when
    /// they ended. The job has not ended beside it: the next one works in the same
    /// workspace, and another pipeline may wait for its concurrency group.
    ///
    /// No longer than [`CONTAINER_STOP_PATIENCE`], or than the job may take. What is left
    /// then is up to [`Self::stop_what_the_last_job_left`].
    async fn wait_for_the_container_of_steps(&self, job_id: i64) {
        self.may_have_left_a_container
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let removal = self.remove_containers_until_gone(job_id);
        match tokio::time::timeout(CONTAINER_STOP_PATIENCE, removal).await {
            Ok(()) => self
                .may_have_left_a_container
                .store(false, std::sync::atomic::Ordering::Relaxed),
            Err(_) => tracing::warn!(
                job_id,
                "the job's container was not shown to be gone within \
                 {CONTAINER_STOP_PATIENCE:?}; it may still be running"
            ),
        }
    }

    /// Before another job starts in the workspace: stop the container of the last one, if
    /// it may still be at work. An error leaves the pipeline as it is, to be continued
    /// once the container is gone.
    async fn stop_what_the_last_job_left(&self) -> Result<()> {
        use std::sync::atomic::Ordering;

        if self.may_have_left_a_container.load(Ordering::Relaxed) {
            self.stop_recorded_containers().await.context(
                "the pipeline was not continued: a container of its last job may still be \
                 working in its workspace",
            )?;
            self.may_have_left_a_container
                .store(false, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Until when this runner waits for Docker once the server is stopping:
    /// [`CONTAINER_REMOVAL_TIMEOUT`] from the first time it is asked, for all it
    /// asks of Docker together. The process has been told to go, and has other
    /// things to end.
    fn stop_deadline(&self) -> tokio::time::Instant {
        *self
            .stop_until
            .get_or_init(|| tokio::time::Instant::now() + CONTAINER_REMOVAL_TIMEOUT)
    }

    /// What `asked` of Docker comes to; `None` when the server is stopping and it
    /// did not end before [`Self::stop_deadline`].
    async fn unless_stopping<T>(&self, asked: impl std::future::Future<Output = T>) -> Option<T> {
        let stopping = async {
            self.shutdown_requested().await;
            tokio::time::sleep_until(self.stop_deadline()).await;
        };
        tokio::select! {
            biased;
            answer = asked => Some(answer),
            () = stopping => None,
        }
    }

    /// Whether this runner was given a shutdown signal to observe at all.
    ///
    /// Not the same question as [`Self::shutting_down`], and the distinction is
    /// the point: a runner with no signal never stops early, which is right for
    /// a test or a one-off command and wrong for the server. Exposed so the
    /// engine's wiring can be asserted where it is made.
    #[cfg(test)]
    pub(crate) fn hears_shutdown(&self) -> bool {
        self.shutdown.is_some()
    }

    /// Whether the process has already been told to stop.
    ///
    /// Read between two jobs, so a stop that lands while one is finishing does
    /// not get one more started on top of it.
    fn shutting_down(&self) -> bool {
        self.shutdown
            .as_ref()
            .is_some_and(|shutdown| *shutdown.borrow())
    }

    /// Resolve when the process is asked to stop; never, when there is no
    /// signal to listen to.
    ///
    /// The `borrow()` first is not redundant with [`Self::shutting_down`].
    /// A `watch` clone counts the value it was born with as already seen, so a
    /// signal that lands between the caller's check and this clone would leave
    /// `changed()` waiting for a second one that never comes — the job would
    /// run on through the very shutdown it is supposed to notice. That is why
    /// this is spelled out here rather than delegated to
    /// `task_tracker::wait_optional_shutdown`, whose callers all clone their
    /// receiver once at startup, before any signal exists.
    async fn shutdown_requested(&self) {
        match self.shutdown.clone() {
            Some(mut shutdown) => {
                if *shutdown.borrow() {
                    return;
                }
                if shutdown.changed().await.is_err() {
                    // Sender dropped: treat it the same as an explicit stop.
                }
            }
            None => std::future::pending::<()>().await,
        }
    }

    /// Whether anything of `job` runs in a container.
    fn works_in_containers(&self, job: &rg_db::entities::pipeline_job::Model) -> bool {
        job.image.is_some()
            || pipeline_ops::decode_job_tags(job.tags.as_deref())
                .is_ok_and(|tags| self.label_images.of(&tags).is_some())
            || job.job_context.as_deref().is_some_and(|context| {
                serde_json::from_str::<rg_process::ci_steps::JobContext>(context)
                    .is_ok_and(|context| !context.services.is_empty())
            })
    }

    /// Give one interrupted job back to the pool.
    ///
    /// Order matters the same way it does on the external runner
    /// (card_3027b2187d42): the containers go first, while this process still
    /// knows the job id, and the row goes back only once they are shown to be
    /// gone — the moment it reads `pending`, any external runner may claim it, and
    /// the job must not run beside what is left of it.
    ///
    /// Neither half is allowed to fail the stop path. A job whose containers may
    /// still be there stays `running`, like that of a server that was killed: the
    /// next one takes it back, and removes its containers before it runs it.
    async fn hand_job_back(&self, job: &rg_db::entities::pipeline_job::Model) {
        if self.works_in_containers(job) && !self.containers_are_gone(job.id).await {
            tracing::warn!(
                job_id = job.id,
                pipeline_id = self.pipeline_id,
                "the containers of an interrupted CI job were not shown to be gone within \
                 {CONTAINER_REMOVAL_TIMEOUT:?}; the job is not handed back until they are"
            );
            return;
        }
        match pipeline_ops::hand_back_active_job(&self.db_write, job.id).await {
            Ok(HandBack::Queued) => {
                self.purge_expired_artifacts(job.id).await;
                tracing::info!(
                    job_id = job.id,
                    pipeline_id = self.pipeline_id,
                    "server is stopping — interrupted CI job handed back as pending"
                );
            }
            Ok(HandBack::Ended(ended)) => {
                tracing::info!(
                    job_id = job.id,
                    pipeline_id = self.pipeline_id,
                    "server is stopping — the interrupted agent run ended with it"
                );
                self.announce_ended_job(&ended).await;
            }
            Ok(HandBack::Left) => tracing::info!(
                job_id = job.id,
                pipeline_id = self.pipeline_id,
                "interrupted CI job had already settled — leaving its recorded status"
            ),
            Err(error) => tracing::error!(
                job_id = job.id,
                pipeline_id = self.pipeline_id,
                error = %format!("{error:#}"),
                "failed to hand an interrupted CI job back; the next runner of the pipeline takes it back"
            ),
        }
    }

    /// Run the pipeline: iterate stages in order, run jobs in each stage.
    ///
    /// If a non-allowed job in a stage fails, the jobs of the stages after it are
    /// skipped, except those that are asked first how the jobs they depend on
    /// ended ([`pipeline_ops::RUNS_AFTER_FAILURE_WHEN`]).
    ///
    /// All of it happens under the pipeline's lock, from before the workspace is
    /// touched until it is gone. The lock is an OS file lock, so it answers for
    /// every server on this storage, and for a job that outlived its server: the
    /// job's processes have the lock's file open. While anybody has it, this
    /// waits, and then goes on from what the database says.
    ///
    /// The wait for the pipeline's `concurrency.group` is under the lock as well,
    /// or another server would take the pipeline for abandoned. Nobody waits in
    /// a circle: a pipeline waits for earlier ones only, and asks for their locks
    /// without waiting.
    ///
    /// Of a pipeline that has finished, this only removes what is left.
    pub async fn run(&self) -> Result<()> {
        let lock = match self.wait_for_the_pipeline().await {
            Ok(Some(lock)) => lock,
            Ok(None) => return Ok(()),
            Err(error) => {
                // Not started by anybody yet: the reason belongs on its page.
                // One that has been running is somebody's, for all this error
                // says, and is left for the recovery to ask about again.
                let pending = pipeline_ops::get_pipeline(&self.db, self.pipeline_id)
                    .await?
                    .is_some_and(|pipeline| pipeline.status == "pending");
                if pending {
                    let log = format!("runner could not lock the pipeline: {error:#}");
                    self.fail_before_the_first_job(&log).await;
                }
                return Err(error);
            }
        };
        // Everything that works on the pipeline and can outlive this future
        // takes the lock along (`rg_process::work_lock`).
        // On the heap: the whole run is one future, and worker stacks are small.
        rg_process::work_lock::WorkLock::new(lock.file(), lock)
            .scope(Box::pin(self.run_under_the_lock()))
            .await
    }

    /// Put the jobs an embedded runner of this pipeline was on when it ended
    /// without a word back in the queue, for the external runners that go on
    /// with it: as [`Self::run`] does before it runs them itself, under the
    /// pipeline's lock and once their containers are gone.
    pub async fn take_back(&self) -> Result<()> {
        let Some(lock) = self.wait_for_the_pipeline().await? else {
            return Ok(());
        };
        rg_process::work_lock::WorkLock::new(lock.file(), lock)
            .scope(Box::pin(async {
                if self.take_back_interrupted_jobs().await? {
                    self.remove_workspace().await;
                }
                Ok(())
            }))
            .await
    }

    /// The pipeline's lock, or nothing when there is no more for this runner to
    /// do: whoever had it finished the pipeline or left it to a person, or the
    /// server is stopping.
    async fn wait_for_the_pipeline(
        &self,
    ) -> Result<Option<rg_core::operation_lock::OperationLock>> {
        let mut waiting = false;
        loop {
            let taken = rg_core::ci::embedded_runners::take_to_execute(
                self.storage_root(),
                self.pipeline_id,
            )
            .await?;
            if taken.is_some() {
                return Ok(taken);
            }
            if !waiting {
                waiting = true;
                tracing::info!(
                    pipeline_id = self.pipeline_id,
                    "the pipeline is still being executed by another server, or by a job that \
                     outlived one; waiting for that to end"
                );
            }
            tokio::select! {
                () = self.shutdown_requested() => return Ok(None),
                () = tokio::time::sleep(PIPELINE_LOCK_RETRY) => {}
            }
            if !self.is_still_to_run().await? {
                return Ok(None);
            }
        }
    }

    async fn is_still_to_run(&self) -> Result<bool> {
        let pipeline = pipeline_ops::get_pipeline(&self.db, self.pipeline_id).await?;
        Ok(pipeline.is_some_and(|pipeline| pipeline_ops::is_runnable_pipeline(&pipeline.status)))
    }

    async fn run_under_the_lock(&self) -> Result<()> {
        if !self.take_back_interrupted_jobs().await? {
            return Ok(());
        }
        match self.wait_for_concurrency_group().await {
            Turn::Come => {}
            Turn::Over => {
                self.remove_workspace().await;
                return Ok(());
            }
            Turn::Stopping => return Ok(()),
        }
        match self.wait_for_the_repository().await {
            Ok(Turn::Come) => {}
            Ok(Turn::Over) => {
                // To remove one, the repository is looked for once more.
                if self.workspace_path().exists() {
                    self.remove_workspace().await;
                }
                return Ok(());
            }
            Ok(Turn::Stopping) => return Ok(()),
            // This says nothing of the repository. The pipeline stays as it is, for the
            // recovery to start a runner again.
            Err(error) if rg_db::is_database_error(&error) => {
                return Err(error.context("could not ask where the repository is"));
            }
            Err(error) => {
                let log = format!("runner could not open the repository: {error:#}");
                self.fail_before_the_first_job(&log).await;
                return Err(error);
            }
        }
        if let Err(error) = self.prepare_workspace().await {
            // The whole graph, not just its root. Nothing below will run — the
            // workspace this pipeline needed does not exist — so a `failed`
            // pipeline over `pending` stages and jobs would advertise work that
            // no scheduler will ever pick up and no reader can find a reason
            // for. One transaction, because three writes in a row can stop
            // between two of them (card_944be22fcd3c).
            let log = format!("runner could not prepare the workspace: {error:#}");
            self.fail_before_the_first_job(&log).await;
            return Err(error);
        }
        // On the heap, and so is every layer under it down to the job: a future holds
        // those it awaits, and the thread that polls it has a frame for each of them.
        let result = Box::pin(self.run_pipeline()).await;
        let left = match self.unless_stopping(self.stop_recorded_containers()).await {
            Some(Ok(_)) => None,
            Some(Err(error)) => Some(format!("{error:#}")),
            None => Some("the server is stopping, and Docker does not answer".to_string()),
        };
        if let Some(error) = left {
            tracing::warn!(
                pipeline_id = self.pipeline_id,
                workspace = %self.workspace_path().display(),
                error,
                "a job container could not be shown to be gone; its workspace was left in place"
            );
            return result;
        }
        self.remove_workspace().await;
        result
    }

    /// Wait for this pipeline's turn in its `concurrency.group`: until no earlier
    /// pipeline of the group is active, and nothing one of them started is at
    /// work.
    async fn wait_for_concurrency_group(&self) -> Turn {
        let mut stopped = std::collections::BTreeSet::new();
        let mut said = String::new();
        let mut pause = CONCURRENCY_GROUP_POLL;
        loop {
            let ahead = tokio::select! {
                ahead = self.what_is_ahead(&mut stopped) => ahead,
                () = self.shutdown_requested() => return Turn::Stopping,
            };
            let reason = match &ahead {
                Ok(Ahead::Nothing(_)) => String::new(),
                Ok(Ahead::Active(id)) => {
                    format!("pipeline #{id} of its concurrency group is not over")
                }
                Ok(Ahead::Unstopped(id, left)) => {
                    format!("pipeline #{id} of its concurrency group has finished, but {left}")
                }
                // Not known is not free: ask again.
                Err(error) => {
                    format!("it cannot be told whether its concurrency group is free: {error:#}")
                }
            };
            let news = said != reason;
            let unstopped = matches!(ahead, Ok(Ahead::Unstopped(..)));
            match ahead {
                Ok(Ahead::Nothing(turn)) => return turn,
                Ok(Ahead::Active(_)) => {
                    pause = CONCURRENCY_GROUP_POLL;
                    if news {
                        tracing::info!(
                            pipeline_id = self.pipeline_id,
                            "the pipeline waits: {reason}"
                        );
                    }
                }
                Ok(Ahead::Unstopped(..)) | Err(_) => {
                    pause = if news {
                        CONCURRENCY_GROUP_POLL
                    } else {
                        (pause * 2).min(LEFTOVER_RETRY)
                    };
                    if news {
                        tracing::warn!(
                            pipeline_id = self.pipeline_id,
                            "the pipeline waits: {reason}"
                        );
                    }
                    // The page of the pipeline names an active one it waits for.
                    // This it would not explain.
                    if news && unstopped {
                        self.say_what_the_pipeline_waits_for(&reason).await;
                    }
                }
            }
            said = reason;
            tokio::select! {
                () = tokio::time::sleep(pause) => {}
                () = self.shutdown_requested() => return Turn::Stopping,
            }
        }
    }

    /// What stands between this pipeline and its turn. `stopped` are the
    /// finished pipelines of the group that are known to have nothing at work: a
    /// finished pipeline starts nothing more, so they are not asked about again.
    async fn what_is_ahead(&self, stopped: &mut std::collections::BTreeSet<i64>) -> Result<Ahead> {
        let Some(pipeline) = pipeline_ops::get_pipeline(&self.db, self.pipeline_id).await? else {
            return Ok(Ahead::Nothing(Turn::Over));
        };
        if !pipeline_ops::is_runnable_pipeline(&pipeline.status) {
            return Ok(Ahead::Nothing(Turn::Over));
        }
        let Some(key) = pipeline.concurrency_key.as_deref() else {
            return Ok(Ahead::Nothing(Turn::Come));
        };
        let ahead = pipeline_concurrency_ops::waits_for(&self.db, std::slice::from_ref(&pipeline))
            .await?
            .remove(&pipeline.id);
        if let Some(ahead) = ahead {
            return Ok(Ahead::Active(ahead));
        }
        self.what_finished_ahead(key, pipeline.id - 1, stopped)
            .await
    }

    /// Whether a pipeline of a concurrency group up to `last` that has finished left
    /// anything at work: [`Ahead::Unstopped`], or [`Turn::Come`].
    async fn what_finished_ahead(
        &self,
        key: &str,
        last: i64,
        stopped: &mut std::collections::BTreeSet<i64>,
    ) -> Result<Ahead> {
        // A job works in the pipeline's workspace, so whoever has none, and no
        // container written down, has nothing at work.
        let (root, repo_id) = (self.storage_root.clone(), self.repo_id);
        let mut at_work = run_blocking(move || workspaces::pipelines_at_work(&root, repo_id))
            .await?
            .context("failed to list the CI workspaces of the repository")?;
        at_work.retain(|id| !stopped.contains(id));
        let finished =
            pipeline_concurrency_ops::finished_ahead_of(&self.db, self.repo_id, key, last, at_work)
                .await?;
        for earlier in finished {
            if let Err(left) = self.stop_leftovers_of(earlier).await {
                return Ok(Ahead::Unstopped(earlier, left));
            }
            stopped.insert(earlier);
        }
        Ok(Ahead::Nothing(Turn::Come))
    }

    /// Stop what `earlier`, a finished pipeline of this repository, left at
    /// work. An error says what may still be at work.
    async fn stop_leftovers_of(&self, earlier: i64) -> Result<(), String> {
        let lock = rg_core::ci::embedded_runners::take_to_execute(self.storage_root(), earlier)
            .await
            .map_err(|error| format!("it cannot be told whether its jobs have ended: {error:#}"))?
            .ok_or_else(|| {
                "it is still being stopped, or a process of its job outlived the server that \
                 started it"
                    .to_string()
            })?;
        let mut runner = PipelineRunner::with_job_timeout(
            self.db.clone(),
            &self.storage_root,
            earlier,
            self.docker_enabled,
            self.job_timeout_secs,
        );
        runner.directory.clone_from(&self.directory);
        runner.repo_id = self.repo_id;
        runner.docker_program.clone_from(&self.docker_program);
        rg_process::work_lock::WorkLock::new(lock.file(), lock)
            .scope(Box::pin(async {
                let interrupted = runner
                    .stop_recorded_containers()
                    .await
                    .map_err(|error| format!("{error:#}"))?;
                // A workspace alone may be one that could not be removed when the
                // pipeline ended, and there can be many of those.
                if interrupted {
                    runner.remove_workspace().await;
                }
                Ok::<(), String>(())
            }))
            .await
    }

    /// Remove the workspace of this pipeline, in which nothing works any more. A
    /// failure costs disk space and nothing else.
    async fn remove_workspace(&self) {
        if let Err(error) = self.cleanup_workspace().await {
            tracing::warn!(
                pipeline_id = self.pipeline_id,
                error = %format!("{error:#}"),
                "failed to clean CI workspace"
            );
        }
    }

    /// Fail the whole graph with `log` in every job of it, and tell who has to
    /// hear about it.
    async fn fail_before_the_first_job(&self, log: &str) {
        match pipeline_ops::fail_pipeline_chain(&self.db_write, self.pipeline_id, log).await {
            Ok(true) => self.announce_failed_pipeline().await,
            Ok(false) => {}
            Err(update_error) => {
                tracing::error!(pipeline_id = self.pipeline_id, %update_error, "failed to mark pipeline failed after it could not be started");
            }
        }
    }

    /// Tell who has to hear that the pipeline has failed. For whoever failed it,
    /// so that it is said once.
    async fn announce_failed_pipeline(&self) {
        rg_core::metrics_hook::record_ci_pipeline_finished("failed");
        self.settle_agent_run().await;
        if let Err(hook_error) = rg_core::webhook::service::trigger_ci_status(
            &rg_core::db::Db::new(self.db.clone(), self.db_write.clone()),
            self.repo_id,
            self.pipeline_id,
            "failed",
        )
        .await
        {
            tracing::warn!(pipeline_id = self.pipeline_id, error = %hook_error, "failed to trigger CI webhook");
        }
        rg_core::notification::thread::notify_ci_failed(
            &self.notification_pools(),
            self.pipeline_id,
        );
        if let Err(error) = Box::pin(self.evaluate_waiting_merges()).await {
            tracing::warn!(pipeline_id = self.pipeline_id, error = %format!("{error:#}"), "the merge queue was not told of a failed pipeline");
        }
    }

    /// What follows the end of an agent run's job that was not started over: the
    /// job is counted, and its pipeline is announced if it is this that ended it.
    async fn announce_ended_job(&self, ended: &pipeline_ops::EndedJob) {
        if ended.transition.job_completed_now {
            rg_core::metrics_hook::record_ci_job_finished("failed", None);
        }
        if ended.transition.pipeline_completed_now {
            self.announce_failed_pipeline().await;
        }
    }

    /// Hand back the jobs an earlier embedded runner of this pipeline was on
    /// when it ended without a word. This one holds the lock that runner had, so
    /// no process of theirs is left.
    ///
    /// A container is no process of anybody's here and holds no lock. Until the
    /// ones of that runner are known to be gone, their workspace stays, and a job
    /// in the queue could be taken by a registered runner beside them: this is an
    /// error, the jobs stay as they are, and the log of one says why. `false` when
    /// the server is stopping before that is known: the next one asks again.
    async fn take_back_interrupted_jobs(&self) -> Result<bool> {
        let Some(gone) = self.unless_stopping(self.stop_recorded_containers()).await else {
            return Ok(false);
        };
        if let Err(error) = gone {
            self.say_what_the_pipeline_waits_for(&format!("{error:#}"))
                .await;
            return Err(error.context(
                "the pipeline was not continued: a container of an earlier run may still be \
                 working in its workspace",
            ));
        }
        for job in
            pipeline_ops::list_jobs_by_pipeline_without_logs(&self.db_write, self.pipeline_id)
                .await?
        {
            if pipeline_ops::is_of_the_embedded_runner(&job) {
                let handed_back = pipeline_ops::hand_back_active_job(&self.db_write, job.id)
                    .await
                    .with_context(|| format!("hand back interrupted CI job {}", job.id))?;
                match handed_back {
                    // How this attempt ended. The job is to have another one.
                    HandBack::Queued => {
                        self.purge_expired_artifacts(job.id).await;
                        rg_core::metrics_hook::record_ci_job_finished("timeout", None);
                    }
                    HandBack::Ended(ended) => self.announce_ended_job(&ended).await,
                    HandBack::Left => {}
                }
            }
        }
        Ok(true)
    }

    /// Put `reason` into the log of the job that waits for it: the one that was
    /// interrupted, after what it had printed, or the first one in the queue.
    /// Said again on every try, it is there once.
    async fn say_what_the_pipeline_waits_for(&self, reason: &str) {
        let said = async {
            let jobs =
                pipeline_ops::list_jobs_by_pipeline_without_logs(&self.db_write, self.pipeline_id)
                    .await?;
            let notice = format!("{JOB_NOTICE_PREFIX}This job is waiting: {reason}\n");
            if let Some(job) = jobs
                .iter()
                .find(|job| pipeline_ops::is_of_the_embedded_runner(job))
            {
                let end = pipeline_ops::get_job_log_slice(&self.db_write, job.id, 0, 0)
                    .await?
                    .and_then(|log| log.total_length)
                    .unwrap_or(0);
                let from = (end - NOTICE_SEARCH_CHARS).max(job.log_kept);
                let said_before = pipeline_ops::get_job_log_slice(
                    &self.db_write,
                    job.id,
                    from,
                    NOTICE_SEARCH_CHARS,
                )
                .await?
                .and_then(|log| log.content)
                .is_some_and(|log| log.contains(&notice));
                if said_before {
                    return Ok(());
                }
                return pipeline_ops::append_job_log(&self.db_write, job.id, &notice).await;
            }
            let Some(job) = jobs.iter().find(|job| job.status == "pending") else {
                return Ok(());
            };
            pipeline_ops::update_job_log(&self.db_write, job.id, &notice).await
        }
        .await;
        if let Err(error) = said {
            tracing::warn!(
                pipeline_id = self.pipeline_id,
                error = %format!("{error:#}"),
                "could not write into the job's log what it is waiting for"
            );
        }
    }

    /// Where the containers of this pipeline's jobs are written down, beside its
    /// workspace: like the workspace, for whoever executes the pipeline next.
    fn containers_record_path(&self) -> std::path::PathBuf {
        workspaces::containers_record(self.storage_root(), self.repo_id, self.pipeline_id)
    }

    /// What writes down the containers of `job_id` before they start.
    fn containers_journal(&self, job_id: i64) -> JobContainersJournal {
        JobContainersJournal {
            docker_program: self.docker_program.clone(),
            record: self.containers_record_path(),
            runner: self.runner_id.to_string(),
            job: self.job_container_name(job_id),
        }
    }

    /// Make sure no container of this pipeline's jobs is running, and forget
    /// them. An error when that cannot be shown; otherwise whether there were any.
    ///
    /// Without a record none was started: the record comes first, and whoever
    /// has the pipeline's lock knows that no start is under way.
    async fn stop_recorded_containers(&self) -> Result<bool> {
        let path = self.containers_record_path();
        let read = path.clone();
        let Some(record) = run_blocking(move || read_containers_record(&read)).await?? else {
            return Ok(false);
        };
        let program = self.docker_program.as_os_str();
        // A daemon that does not know a container says the same as one that has
        // removed it, so it has to be the daemon that ran it. This very runner
        // knows that of its own containers, whatever the daemon tells.
        let ours = rg_process::ci_services::identify_daemon(program).await;
        let same = ours.as_ref().is_ok_and(|ours| {
            record.daemon.is_shown_to_be(ours)
                || (record.runner == self.runner_id.to_string() && record.daemon == *ours)
        });
        if !same {
            anyhow::bail!(
                "its containers ({}) were started by {}, and this server {}. Start a server that \
                 talks to that daemon, or, if they are gone for good, delete {}",
                record.jobs.join(", "),
                record.daemon,
                match ours {
                    Ok(ours) => format!("talks to {ours}, which is not shown to be the same one"),
                    // The client says much about itself ahead of the reason.
                    Err(error) => format!(
                        "gets no answer from Docker ({})",
                        error.trim().lines().last().unwrap_or_default()
                    ),
                },
                path.display()
            );
        }
        rg_process::ci_services::remove_everything_of(program, &record.jobs, &record.containers)
            .await
            .map_err(|error| anyhow::anyhow!("its containers cannot be stopped: {error}"))?;
        let shown = path.display().to_string();
        run_blocking(move || std::fs::remove_file(path))
            .await?
            .with_context(|| format!("failed to delete {shown}"))?;
        Ok(true)
    }

    async fn run_pipeline(&self) -> Result<()> {
        let now = chrono::Utc::now().naive_utc();

        // Mark pipeline as running
        let pipeline_started_at = pipeline_ops::get_pipeline(&self.db, self.pipeline_id)
            .await?
            .filter(|pipeline| pipeline.started_at.is_none())
            .map(|_| now);
        if !pipeline_ops::settle_pipeline_if_active(
            &self.db_write,
            self.pipeline_id,
            "running",
            pipeline_started_at,
            None,
        )
        .await?
        {
            tracing::info!(
                pipeline_id = self.pipeline_id,
                "pipeline already settled before the runner started it — not running"
            );
            return Ok(());
        }

        // Get stages in order
        let stages = pipeline_ops::list_stages_by_pipeline(&self.db, self.pipeline_id).await?;

        let mut outcome = Outcome::Success;

        for stage in &stages {
            if matches!(stage.status.as_str(), "success" | "skipped") {
                continue;
            }
            if stage.status == "canceled" {
                outcome = outcome.max(Outcome::Canceled);
                continue;
            }
            if matches!(stage.status.as_str(), "failed" | "failure" | "error") {
                outcome = Outcome::Failed;
                continue;
            }
            // After a failure only a job of a workflow that waits for others is
            // still to be decided; a stage that holds none is skipped whole.
            if outcome != Outcome::Success
                && !pipeline_ops::stage_runs_after_failure(&self.db_write, stage.id).await?
            {
                self.skip_stage(stage).await?;
                continue;
            }

            // A stop that lands between two stages must not start the next
            // one: the pipeline is unfinished either way, and one more stage
            // is one more container to interrupt.
            if self.shutting_down() {
                tracing::info!(
                    pipeline_id = self.pipeline_id,
                    stage_id = stage.id,
                    "server is stopping — not starting the next CI stage"
                );
                return Ok(());
            }

            match Box::pin(self.run_stage(stage, outcome != Outcome::Success)).await? {
                StageOutcome::Paused => return Box::pin(self.evaluate_waiting_merges()).await,
                StageOutcome::Settled | StageOutcome::Interrupted => return Ok(()),
                StageOutcome::Completed(of_stage) => outcome = outcome.max(of_stage),
            }
        }

        // A pipeline canceled as a whole reads like one whose job was canceled
        // alone, and whoever canceled it has answered for it.
        if outcome == Outcome::Canceled
            && !self.ended_here.load(std::sync::atomic::Ordering::Relaxed)
            && !pipeline_ops::pipeline_is_active(&self.db_write, self.pipeline_id).await?
        {
            tracing::info!(
                pipeline_id = self.pipeline_id,
                "pipeline canceled while the runner was executing"
            );
            return Ok(());
        }

        // Mark pipeline as completed. Conditional: a cancellation that landed
        // while the last stage ran already answered `canceled`, and rewriting
        // it here would both contradict that answer and release the success
        // followups below.
        let pipeline_end = chrono::Utc::now().naive_utc();
        let pipeline_status =
            pipeline_ops::pipeline_outcome(&self.db_write, self.pipeline_id, outcome.status())
                .await?;
        if !pipeline_ops::settle_pipeline_if_active(
            &self.db_write,
            self.pipeline_id,
            pipeline_status,
            None,
            Some(pipeline_end),
        )
        .await?
        {
            tracing::info!(
                pipeline_id = self.pipeline_id,
                would_be = pipeline_status,
                "pipeline settled while the runner was executing — keeping the recorded status"
            );
            return Ok(());
        }
        // Counted only on the write that actually landed: a pipeline someone
        // else settled (a cancel that raced the last stage) is their outcome,
        // not a second one.
        rg_core::metrics_hook::record_ci_pipeline_finished(pipeline_status);
        self.settle_agent_run().await;
        if let Err(hook_error) = rg_core::webhook::service::trigger_ci_status(
            &rg_core::db::Db::new(self.db.clone(), self.db_write.clone()),
            self.repo_id,
            self.pipeline_id,
            pipeline_status,
        )
        .await
        {
            tracing::warn!(pipeline_id = self.pipeline_id, error = %hook_error, "failed to trigger CI webhook");
        }
        if outcome == Outcome::Failed {
            rg_core::notification::thread::notify_ci_failed(
                &self.notification_pools(),
                self.pipeline_id,
            );
        }

        Box::pin(self.evaluate_waiting_merges()).await?;

        tracing::info!(
            pipeline_id = self.pipeline_id,
            status = pipeline_status,
            "Pipeline completed"
        );

        Ok(())
    }

    /// `ended`: what this runner has just written was the end of its pipeline. It
    /// is announced once the walk is over.
    fn note_the_end(&self, ended: bool) {
        self.ended_here
            .fetch_or(ended, std::sync::atomic::Ordering::Relaxed);
    }

    /// Mark a stage and all of its jobs as `skipped`. Used once an earlier
    /// stage has already failed the pipeline.
    ///
    /// One transition, not `1 + jobs` of them: the stage used to be published
    /// terminal before the jobs underneath it were told, so a fault in the
    /// middle left a `skipped` stage owning `pending` jobs that no pass of this
    /// runner walks again.
    async fn skip_stage(&self, stage: &rg_db::entities::pipeline_stage::Model) -> Result<()> {
        let skipped =
            pipeline_ops::skip_embedded_stage(&self.db_write, self.pipeline_id, stage.id).await?;
        self.note_the_end(skipped.pipeline_status.is_some());
        Ok(())
    }

    /// Run every runnable job in one stage in order, updating stage/job status.
    ///
    /// Returns [`StageOutcome::Paused`] when a `manual` job or a job awaiting
    /// environment approval is all that is left of the stage (the pipeline
    /// stops there), [`StageOutcome::Settled`] when the pipeline was canceled mid-stage,
    /// otherwise [`StageOutcome::Completed`] carrying what the stage came to.
    ///
    /// A job that waits for its turn in a concurrency group of its own is put off:
    /// the others of the stage run first, and then this waits.
    ///
    /// `after_failure`: an earlier stage failed, and only a job that runs
    /// after a failure ([`pipeline_ops::RUNS_AFTER_FAILURE_WHEN`]) may run
    /// here. The failure skipped every other one already; one found pending
    /// anyway is skipped rather than run past it.
    async fn run_stage(
        &self,
        stage: &rg_db::entities::pipeline_stage::Model,
        after_failure: bool,
    ) -> Result<StageOutcome> {
        // Mark stage as running
        let stage_start = chrono::Utc::now().naive_utc();
        if !pipeline_ops::settle_stage_if_active(
            &self.db_write,
            stage.id,
            "running",
            stage.started_at.is_none().then_some(stage_start),
            None,
        )
        .await?
        {
            return Ok(StageOutcome::Settled);
        }

        // A matrix that reads what an earlier stage's jobs left becomes its
        // variants now, before the stage's jobs are read.
        let matrices =
            rg_db::ops::pipeline_matrix_ops::deferred_jobs_in_stage(&self.db_write, stage.id)
                .await?;
        for placeholder in &matrices {
            // A matrix that cannot be expanded fails its placeholder, one with
            // nothing to run is skipped, and either rolls the stage up; the walk
            // below sees that like any finished job, and the pipeline's own
            // completion is this runner's to announce.
            let ended = crate::expand_deferred_matrix(&self.db_write, placeholder).await?;
            self.note_the_end(ended.is_some());
        }
        // A job that needs others is decided now that they have finished —
        // including a variant the expansion above just wrote. A skipped one
        // is walked past below like any finished job.
        let held = rg_db::ops::pipeline_condition_ops::deferred_conditions_in_stage(
            &self.db_write,
            stage.id,
        )
        .await?;
        for job in &held {
            let directory = self.directory().await?;
            let ended =
                crate::decide_deferred_condition(&self.db_write, directory.path(), job, false)
                    .await?;
            let (own, others): (Vec<_>, Vec<_>) = ended
                .into_iter()
                .partition(|ended| ended.pipeline.id == self.pipeline_id);
            self.note_the_end(!own.is_empty());
            crate::follow_the_ended(self.post_push_context(&self.storage_root), &self.db, others);
        }

        let mut turns = TurnsOfJobs::default();
        let outcome = loop {
            let (outcome, gate) =
                match Box::pin(self.walk_stage(stage, after_failure, &mut turns)).await? {
                    Walk::Stopped(stopped) => return Ok(stopped),
                    Walk::Through { outcome, gate } => (outcome, gate),
                };
            let Some(gate) = gate else {
                break outcome;
            };
            // The last job to finish may have parked the stage at its gate already,
            // and somebody may have opened that since. Whoever opens one of a stage
            // that is not parked leaves the job to this runner.
            if pipeline_ops::pause_embedded_stage_at_gate(
                &self.db_write,
                self.pipeline_id,
                stage.id,
                gate,
            )
            .await?
            {
                tracing::info!(
                    pipeline_id = self.pipeline_id,
                    stage_id = stage.id,
                    gate,
                    "Pipeline paused at a gate"
                );
                return Ok(StageOutcome::Paused);
            }
            let goes_on = pipeline_ops::settle_stage_if_active(
                &self.db_write,
                stage.id,
                "running",
                None,
                None,
            )
            .await?
                && pipeline_ops::settle_pipeline_if_active(
                    &self.db_write,
                    self.pipeline_id,
                    "running",
                    None,
                    None,
                )
                .await?;
            if !goes_on {
                return Ok(StageOutcome::Settled);
            }
        };

        // The confirming write. On a stage that ran at least one job the last
        // completion already rolled this stage — and, when it was the last
        // stage, the pipeline — up inside that job's transaction, so this
        // rewrites the status it already carries. It is still the only write
        // for a stage whose jobs were all terminal in the snapshot (and for an
        // empty one), which is why it carries the pipeline roll-up too rather
        // than leaving a terminal stage under a running pipeline.
        let stage_end = chrono::Utc::now().naive_utc();
        let settled = pipeline_ops::settle_embedded_stage(
            &self.db_write,
            self.pipeline_id,
            stage.id,
            outcome.status(),
            Some(stage_end),
        )
        .await?;
        self.note_the_end(settled.pipeline_status.is_some());
        if !settled.stage_settled {
            return Ok(StageOutcome::Settled);
        }

        Ok(StageOutcome::Completed(outcome))
    }

    /// Go through the jobs of a stage once, for [`Self::run_stage`], and run those
    /// that may run. While one waits for its turn in its concurrency group, a job
    /// that somebody lets go meanwhile is run too.
    async fn walk_stage(
        &self,
        stage: &rg_db::entities::pipeline_stage::Model,
        after_failure: bool,
        turns: &mut TurnsOfJobs,
    ) -> Result<Walk> {
        let mut outcome = Outcome::Success;
        let mut gate = None;
        let mut at_gate = Vec::new();
        let jobs = pipeline_ops::list_jobs_by_stage_without_logs(&self.db_write, stage.id).await?;
        let mut jobs = std::collections::VecDeque::from_iter(jobs.iter().map(|job| job.id));
        // How many of the last ones in a row had to wait for their turn.
        let mut put_off = 0;
        let mut told_the_queue = false;

        while let Some(id) = jobs.pop_front() {
            // Re-read: a variant that failed under `strategy.fail-fast` has
            // canceled the siblings after it since the list was taken.
            let Some(job) = pipeline_ops::get_job_without_log(&self.db_write, id).await? else {
                continue;
            };
            let job = &job;
            // A finished job is walked past before the pipeline's liveness is
            // asked: when fail-fast canceled the rest of a stage, the failing
            // variant's own transaction already rolled the stage and pipeline
            // up, and stopping here as "settled" would leave the pipeline's
            // end unannounced — no webhook, no failure notice.
            if job.status == "canceled" {
                outcome = outcome.max(Outcome::Canceled);
                continue;
            }
            if matches!(job.status.as_str(), "success" | "skipped") {
                continue;
            }
            if matches!(job.status.as_str(), "failed" | "failure" | "error") {
                if !job.allow_failure {
                    outcome = Outcome::Failed;
                }
                continue;
            }
            // `jobs` is a snapshot taken before the first job ran. A
            // cancellation that lands mid-stage is invisible in it, so the
            // liveness of the pipeline is re-read per job rather than assumed
            // for the whole loop.
            if !pipeline_ops::pipeline_is_active(&self.db, self.pipeline_id).await? {
                tracing::info!(
                    pipeline_id = self.pipeline_id,
                    stage_id = stage.id,
                    "pipeline settled mid-stage — stopping before the next job"
                );
                return Ok(Walk::Stopped(StageOutcome::Settled));
            }
            // A gate holds the stages after this one, not the jobs beside it.
            if matches!(job.status.as_str(), "manual" | "waiting_approval") {
                if gate != Some("waiting_approval") {
                    gate = Some(if job.status == "manual" {
                        "manual"
                    } else {
                        "waiting_approval"
                    });
                }
                at_gate.push(id);
                continue;
            }
            if job.status != "pending" {
                anyhow::bail!(
                    "job {} cannot be resumed from unexpected status '{}'",
                    job.id,
                    job.status
                );
            }
            if after_failure && job.when_condition != pipeline_ops::RUNS_AFTER_FAILURE_WHEN {
                let skipped = pipeline_ops::finish_embedded_job(
                    &self.db_write,
                    self.pipeline_id,
                    stage.id,
                    job.id,
                    "skipped",
                    None,
                    None,
                    Some(chrono::Utc::now().naive_utc()),
                )
                .await?;
                self.note_the_end(skipped.pipeline_status.is_some());
                continue;
            }
            match self.turn_of(job, turns).await {
                JobTurn::Come => put_off = 0,
                JobTurn::Stopping => return Ok(Walk::Stopped(StageOutcome::Interrupted)),
                JobTurn::NotYet => {
                    jobs.push_back(id);
                    put_off += 1;
                    if put_off >= jobs.len() {
                        put_off = 0;
                        // What is left may stand behind a job that nobody approves any
                        // more. The merge queue then cancels the pipeline.
                        let failed = after_failure || outcome == Outcome::Failed;
                        if failed && gate == Some("waiting_approval") && !told_the_queue {
                            told_the_queue = Box::pin(self.give_up_a_lost_group()).await?;
                        }
                        tokio::select! {
                            () = tokio::time::sleep(CONCURRENCY_GROUP_POLL) => {}
                            () = self.shutdown_requested() => {
                                return Ok(Walk::Stopped(StageOutcome::Interrupted));
                            }
                        }
                        jobs.extend(at_gate.drain(..));
                        gate = None;
                    }
                    continue;
                }
            }
            // Two checks, not one. This is the cheap one: a stop already in
            // effect stops the loop before the next job is even started.
            if self.shutting_down() {
                tracing::info!(
                    pipeline_id = self.pipeline_id,
                    job_id = job.id,
                    "server is stopping — not starting the next CI job"
                );
                return Ok(Walk::Stopped(StageOutcome::Interrupted));
            }
            let Some(stopped) = self
                .unless_stopping(self.stop_what_the_last_job_left())
                .await
            else {
                return Ok(Walk::Stopped(StageOutcome::Interrupted));
            };
            stopped?;

            // And this is the one that matters: the signal is honoured *inside*
            // a running job, not only between two of them. A ten-minute build
            // would otherwise outlive the container's grace period and be
            // `SIGKILL`ed — the very outcome this path exists to avoid. Biased,
            // so a stop arriving together with a finished job is not passed
            // over in favour of recording it and starting another.
            //
            // Dropping the job future cancels it: `run_job_local` kills its
            // shell on drop, and the docker branch is removed by name in
            // `hand_job_back` below.
            let of_job = tokio::select! {
                biased;
                () = self.shutdown_requested() => {
                    self.hand_job_back(job).await;
                    return Ok(Walk::Stopped(StageOutcome::Interrupted));
                }
                of_job = Box::pin(self.run_and_record_job(job)) => match of_job? {
                    Some(of_job) => of_job,
                    // Canceled alone, or with the pipeline: the job is looked at
                    // again, and then the pipeline.
                    None => {
                        self.say_it_has_stopped(job).await;
                        if !pipeline_ops::pipeline_is_active(&self.db, self.pipeline_id).await? {
                            return Ok(Walk::Stopped(StageOutcome::Settled));
                        }
                        Outcome::Canceled
                    }
                },
            };
            outcome = outcome.max(of_job);
        }
        Ok(Walk::Through { outcome, gate })
    }

    /// Whether `job` may start now.
    async fn turn_of(
        &self,
        job: &rg_db::entities::pipeline_job::Model,
        turns: &mut TurnsOfJobs,
    ) -> JobTurn {
        let TurnsOfJobs { stopped, said } = turns;
        let ahead = tokio::select! {
            ahead = self.what_is_ahead_of_job(job.id, stopped) => ahead,
            () = self.shutdown_requested() => return JobTurn::Stopping,
        };
        let reason = match ahead {
            Ok(Ahead::Nothing(_)) => return JobTurn::Come,
            // The page of the job names an active one it waits for.
            Ok(Ahead::Active(_)) => return JobTurn::NotYet,
            Ok(Ahead::Unstopped(id, left)) => {
                format!("pipeline #{id} of its concurrency group has finished, but {left}")
            }
            // Not known is not free: ask again.
            Err(error) => {
                format!("it cannot be told whether its concurrency group is free: {error:#}")
            }
        };
        if said.get(&job.id) != Some(&reason) {
            tracing::warn!(job_id = job.id, "the job waits: {reason}");
            let notice = format!("{JOB_NOTICE_PREFIX}This job is waiting: {reason}\n");
            if let Err(error) = pipeline_ops::update_job_log(&self.db_write, job.id, &notice).await
            {
                tracing::warn!(
                    job_id = job.id,
                    error = %format!("{error:#}"),
                    "could not write into the job's log what it is waiting for"
                );
            }
            said.insert(job.id, reason);
        }
        JobTurn::NotYet
    }

    /// [`Self::what_is_ahead`] of a job in the group it joined itself.
    async fn what_is_ahead_of_job(
        &self,
        job_id: i64,
        stopped: &mut std::collections::BTreeSet<i64>,
    ) -> Result<Ahead> {
        let Some(turn) = pipeline_concurrency_ops::turn_of_job(&self.db_write, job_id).await?
        else {
            return Ok(Ahead::Nothing(Turn::Come));
        };
        let ahead = pipeline_concurrency_ops::jobs_wait_for(&self.db_write, [job_id]).await?;
        if let Some(ahead) = ahead.get(&job_id) {
            return Ok(Ahead::Active(*ahead));
        }
        self.what_finished_ahead(&turn.concurrency_key, turn.after_pipeline, stopped)
            .await
    }

    /// Say that nothing of a canceled job works any more, to those that wait for its
    /// concurrency group. When that cannot be shown, they wait as long as they do
    /// for a runner that never answers.
    async fn say_it_has_stopped(&self, job: &rg_db::entities::pipeline_job::Model) {
        if self.works_in_containers(job) {
            let owner = [self.job_container_name(job.id)];
            let program = self.docker_program.as_os_str();
            let gone = rg_process::ci_services::remove_everything_of(program, &owner, &[]);
            let gone = tokio::time::timeout(CONTAINER_REMOVAL_TIMEOUT, gone).await;
            if !matches!(gone, Ok(Ok(()))) {
                tracing::warn!(
                    job_id = job.id,
                    "the containers of a canceled CI job were not shown to be gone"
                );
                return;
            }
        }
        if let Err(error) = pipeline_concurrency_ops::has_stopped(&self.db_write, job.id).await {
            tracing::warn!(
                job_id = job.id,
                error = %format!("{error:#}"),
                "its concurrency group was not told that a canceled CI job has stopped"
            );
        }
    }

    /// Execute a single pending job and persist its result. Returns what the job
    /// makes of the stage: a failure for a non-zero exit or an execution error of a
    /// job that is not `allow_failure`.
    ///
    /// The write is conditional. `job` is a snapshot taken before execution
    /// started, so a cancellation that landed during the run is not visible in
    /// it; [`pipeline_ops::settle_job_if_active`] refuses to move a row that
    /// already settled as something else, and the refusal is logged rather
    /// than silently dropped.
    ///
    /// The write is also not best-effort any more. A logged database error used
    /// to leave the job as the runner found it while the caller went on to
    /// settle the stage from an accumulator that counted the run — publishing a
    /// terminal stage over a job still calling itself `running`. The result now
    /// travels with the roll-up it makes due, in one transaction
    /// ([`pipeline_ops::finish_embedded_job`]), and a failure aborts the
    /// pipeline pass instead: the graph is left exactly as the transaction
    /// found it, which is the state the next pass can resume from.
    ///
    /// `None` when the job stopped being this runner's before it finished (see
    /// [`Self::run_job`]): nothing is written, and what is left of the graph is for
    /// the caller to ask about.
    async fn run_and_record_job(
        &self,
        job: &rg_db::entities::pipeline_job::Model,
    ) -> Result<Option<Outcome>> {
        // Whatever the job ends with replaces what is not closed by then.
        pipeline_ops::keep_log_of_a_lost_attempt(&self.db_write, job.id)
            .await
            .with_context(|| format!("failed to keep the earlier log of CI job {}", job.id))?;
        let execution_started = std::time::Instant::now();
        let job_result = Box::pin(self.run_job(
            job.id,
            job.environment_id,
            &job.script,
            job.image.as_deref(),
            job.variables.as_deref(),
            job.cache_key.as_deref(),
            job.cache_paths.as_deref(),
            job.artifacts.as_deref(),
            job.timeout_seconds,
            job.tags.as_deref(),
            job.steps.as_deref(),
            job.job_context.as_deref(),
        ))
        .await;

        let (status, exit_code, log) = match job_result {
            Ok(None) => {
                tracing::info!(
                    job_id = job.id,
                    pipeline_id = self.pipeline_id,
                    "job was settled behind the runner's back — execution stopped, nothing recorded"
                );
                return Ok(None);
            }
            Ok(Some((exit_code, log))) => (
                if exit_code == 0 { "success" } else { "failed" },
                exit_code,
                log,
            ),
            Err(e) => {
                tracing::error!(job_id = job.id, "Job execution error: {:#}", e);
                ("failed", -1, format!("Runner error: {}", e))
            }
        };
        let of_job = if status == "failed" && !job.allow_failure {
            Outcome::Failed
        } else {
            Outcome::Success
        };

        let transition = pipeline_ops::finish_embedded_job(
            &self.db_write,
            self.pipeline_id,
            job.stage_id,
            job.id,
            status,
            Some(exit_code),
            Some(&log),
            // The external runner's `finish` reports its own end time; the
            // embedded runner is its own reporter and must stamp one too, or
            // the job keeps `finished_at = NULL` and every view that measures
            // it counts up from `started_at` to now, forever.
            Some(chrono::Utc::now().naive_utc()),
        )
        .await
        .with_context(|| format!("failed to record the result of CI job {}", job.id))?;

        if !transition.job_settled {
            tracing::info!(
                job_id = job.id,
                would_be = status,
                "job settled while the runner was executing it — result discarded"
            );
            return Ok(None);
        }
        self.note_the_end(transition.pipeline_status.is_some());
        // The settled log replaced what was streamed live; a subscriber reads
        // it from the start.
        if let Some(notifier) = &self.notifications.notifier {
            notifier.job_log(job.id, &log, true);
        }

        // Post-commit, and only post-commit. The embedded runner is the only
        // executor on a default instance, and it settles its own jobs down here
        // rather than through the runner API — so without this hook nothing
        // produced `ci_jobs_total` or `ci_job_duration_seconds` at all
        // (card_e309fbb5a3fd). Counted only on the write that landed, for the
        // same reason the pipeline outcome is.
        rg_core::metrics_hook::record_ci_job_finished(status, Some(execution_started.elapsed()));
        Ok(Some(of_job))
    }

    /// Evaluate auto-merges and the merge queue for the commit of a pipeline that
    /// has come to an end, or to a person, when that
    /// [concerns them](rg_core::ci::moves_waiting_merges). These are best-effort
    /// side effects: failures are logged, never propagated back to the pipeline
    /// result.
    async fn evaluate_waiting_merges(&self) -> Result<()> {
        let Some(pipeline) = pipeline_ops::get_pipeline(&self.db, self.pipeline_id).await? else {
            return Ok(());
        };
        if !rg_core::ci::moves_waiting_merges(&pipeline) {
            return Ok(());
        }

        self.post_push_context(&self.storage_root)
            .evaluate_merges_and_spawn_hooks(&self.db, pipeline.repo_id, &pipeline.commit_sha, None)
            .await;

        Ok(())
    }

    /// Let the merge queue look at the pipeline if it is of a
    /// [lost group](pipeline_concurrency_ops::is_a_lost_group). Whether it is.
    async fn give_up_a_lost_group(&self) -> Result<bool> {
        let Some(pipeline) = pipeline_ops::get_pipeline(&self.db, self.pipeline_id).await? else {
            return Ok(false);
        };
        if !pipeline_concurrency_ops::is_a_lost_group(&self.db, &pipeline).await? {
            return Ok(false);
        }
        self.post_push_context(&self.storage_root)
            .evaluate_merges_and_spawn_hooks(&self.db, pipeline.repo_id, &pipeline.commit_sha, None)
            .await;
        Ok(true)
    }

    /// The engine the merge commit's pipeline runs through.
    ///
    /// Every field of the engine this runner was spawned from, not just the ones
    /// a merge happens to read: that pipeline's embedded runner is the one that
    /// has to answer to `ci.runner_labels` and hear SIGTERM, and a field left out
    /// here fades on the second link of the cascade instead of at the process
    /// boundary (card_e644d3d3e8df).
    fn engine_one_hop_down(&self) -> crate::CiEngine {
        let engine = crate::CiEngine::with_notifications_and_job_timeout(
            self.notifications.clone(),
            self.job_timeout_secs,
        )
        .with_runner_labels(self.runner_labels.clone())
        .with_write_pool(self.db_write.clone())
        .with_storage_limits(self.storage_limits)
        .with_job_limits(self.job_limits.clone())
        .with_label_images(self.label_images.clone())
        .with_actions_policy(self.actions_policy.clone())
        .with_agents_enabled(self.agents_enabled);
        match &self.shutdown {
            Some(shutdown) => engine.with_shutdown(shutdown.clone()),
            None => engine,
        }
    }

    /// The pools a failed pipeline's `ci_failed` notification is written
    /// through, announced on the hub handed over in
    /// [`set_notifications`](Self::set_notifications) — without it the PR
    /// author's open tab never heard that CI failed (card_6abf2e3c4287).
    fn notification_pools(&self) -> rg_core::db::Db {
        rg_core::db::Db::new(self.db.clone(), self.db_write.clone())
            .with_notifier(self.notifications.notifier.clone())
    }

    /// This runner's post-push wiring, for the base-branch moves the merges it
    /// unblocks make.
    ///
    /// The merges move a base branch, and that move owes the post-push hooks — a
    /// pipeline on the merge commit, the `push` webhook, the watch fan-out
    /// (card_73a1ec5b32f3) — plus the real-time events and the mail the process
    /// handed over in [`set_notifications`](Self::set_notifications)
    /// (card_85b8d59246b5).
    fn post_push_context(
        &self,
        repo_root: &std::path::Path,
    ) -> rg_core::push_hooks::PostPushContext {
        let engine = self.engine_one_hop_down();
        crate::post_push_context(
            repo_root,
            self.docker_enabled,
            false,
            self.allow_host_runner,
            self.jwt_secret.as_deref(),
            self.encryption_key.as_deref(),
            self.oidc_token_url
                .as_deref()
                .and_then(|url| url.strip_suffix("/api/v1/ci/oidc/token")),
            &engine,
        )
    }

    /// Run a single job.
    ///
    /// - If `image` is provided and Docker is available: `sh -c <script>` in a container of it.
    /// - If `image` is provided but Docker is NOT available: **fail** (no silent fallback).
    /// - Otherwise: `sh -c <script>` (with timeout).
    ///
    /// Returns (exit_code, stdout+stderr output), or `None` when the job stopped
    /// being this runner's to run — settled before it started, or canceled (or
    /// reclaimed) while it ran. Nothing was published for it then, and nothing
    /// may be recorded: the server has already answered for that job.
    #[allow(clippy::too_many_arguments)]
    async fn run_job(
        &self,
        job_id: i64,
        environment_id: Option<i64>,
        script: &str,
        image: Option<&str>,
        variables: Option<&str>,
        cache_key: Option<&str>,
        cache_paths: Option<&str>,
        artifacts: Option<&str>,
        timeout_seconds: Option<i64>,
        tags: Option<&str>,
        steps: Option<&str>,
        job_context: Option<&str>,
    ) -> Result<Option<(i32, String)>> {
        // Asked before the row is marked running, and before a token or a cache
        // is spent on it: a job whose labels this runner does not carry is not
        // a job this runner may run at all.
        //
        // The rule is `pipeline_ops::uncovered_job_tags` — the same one the
        // external scheduler routes by — rather than a second copy written
        // here, because two copies of a routing rule is how the declaration
        // stopped being honoured on this side in the first place.
        //
        // Reaching it does not require the trigger-time gate to have failed:
        // a pipeline created while `ci.external_runners` was on carries its
        // tags in the rows, and a retry after the flag came off hands those
        // rows straight to this runner with the trigger long behind them.
        let declared_tags = pipeline_ops::decode_job_tags(tags).map_err(|error| {
            anyhow::anyhow!(
                "This job declares runner tags this server cannot read ({error}), so there is no \
                 way to tell whether it was meant to run here. Fix the tags: / runs-on: value on \
                 the job."
            )
        })?;
        let uncovered = pipeline_ops::uncovered_job_tags(&declared_tags, &self.runner_labels);
        if !uncovered.is_empty() {
            let msg = format!(
                "This job asks for a runner labelled [{}], and CI on this instance runs in-process \
                 on a runner labelled [{}] — it cannot honour [{}]. Change the job's tags: / \
                 runs-on: to a label this instance carries, add the label to ci.runner_labels if \
                 this server really is that machine, or turn on ci.external_runners and register a \
                 runner that carries it.",
                declared_tags.join(", "),
                self.runner_labels.join(", "),
                uncovered.join(", "),
            );
            tracing::warn!(job_id, "{}", msg);
            return Err(anyhow::anyhow!("{}", msg));
        }

        // A job without an image gets the one of its label, and from here on it is a
        // job in a container like any other: it does not run on this host, whatever
        // `ci.allow_host_runner` says.
        let of_label = match image {
            Some(_) => None,
            None => self.label_images.of(&declared_tags),
        };
        let image = image.or(of_label.map(|found| found.image.as_str()));
        let of_label = of_label.map(|found| found.said("ci.label_images"));

        let job_start = chrono::Utc::now().naive_utc();

        // Mark job as running. Both other answers used to be passed over: a
        // job canceled between the stage snapshot and this line ran anyway, and
        // a start that never landed left the row `pending` under a job that was
        // executing — which the liveness check below now reads, correctly, as
        // "not this runner's to run".
        if !pipeline_ops::start_job_if_active(&self.db_write, job_id, Some(job_start))
            .await
            .with_context(|| format!("failed to mark CI job {job_id} running"))?
        {
            tracing::info!(
                job_id,
                "job settled before the runner started it — not running it"
            );
            return Ok(None);
        }

        tracing::info!(job_id, "Running job");

        // Resolved once, so the token this job carries and the wall-clock it is
        // actually given come from the same number. They used to be derived
        // separately from the same column and could disagree.
        let timeout_secs =
            rg_core::ci::resolve_job_timeout_secs(job_id, timeout_seconds, self.job_timeout_secs);

        // A job of steps runs them one by one; a native job runs its script.
        // The steps are decoded before anything starts, so a row this server
        // cannot read fails the job instead of running half of it.
        let steps = steps
            .map(|json| {
                serde_json::from_str::<Vec<rg_process::ci_steps::StepSpec>>(json)
                    .context("the job's stored steps cannot be read")
            })
            .transpose()?;
        let job_context = job_context
            .map(|json| {
                serde_json::from_str::<rg_process::ci_steps::JobContext>(json)
                    .context("the job's stored context cannot be read")
            })
            .transpose()?
            .unwrap_or_default();
        // What `permissions:` left the token, or the native token.
        let token_scopes = job_context
            .token_scopes
            .as_deref()
            .unwrap_or(DEFAULT_CI_TOKEN_SCOPES);
        // Generate CI_JOB_TOKEN if we have the secret and repo_id
        let ci_job_token = if let Some(ref secret) = self.jwt_secret {
            if self.repo_id > 0 {
                rg_core::auth::ci_token::generate_ci_job_token_with_ttl(
                    self.repo_id,
                    self.pipeline_id,
                    job_id,
                    token_scopes,
                    secret,
                    rg_core::ci::ci_job_token_ttl_secs(timeout_secs),
                )
                .ok()
            } else {
                None
            }
        } else {
            None
        };
        let (job_environment, secret_values, ignored_variables, egress) = self
            .job_environment_with_event(
                Some(job_id),
                ci_job_token.as_deref(),
                variables,
                environment_id,
                job_context.secrets.as_ref(),
                token_scopes,
                job_context.event.as_ref(),
            )
            .await?;
        // The row says what a runner takes that decides no action itself.
        let settled = job_context.settled_actions.clone().map(|settled| {
            let (key, paths) = settled.cache.unzip();
            (
                key,
                paths.map(|paths| serde_json::json!(paths).to_string()),
                settled.artifact.map(|(name, paths)| {
                    serde_json::json!({ "name": name, "paths": paths }).to_string()
                }),
            )
        });
        let (cache_key, cache_paths, artifacts) = match &settled {
            Some((key, paths, artifact)) => (key.as_deref(), paths.as_deref(), artifact.as_deref()),
            None => (cache_key, cache_paths, artifacts),
        };
        let actions_cache = steps.is_some();
        let cache = if job_context.actions.iter().any(|a| {
            matches!(
                a.does,
                rg_process::ci_steps::BuiltIn::CacheRestore { .. }
                    | rg_process::ci_steps::BuiltIn::CacheSave { .. }
            )
        }) {
            None
        } else {
            cache_spec(cache_key, cache_paths, &job_environment)?
        };
        // A cache failure never fails the job, so the server log is the only
        // place it would otherwise appear — and the person who has to act on it
        // is reading the job log, not the server's. Collected here and appended
        // to the job output below.
        let mut cache_notices: Vec<String> = Vec::new();
        let notice = CacheNotice::default();
        // The same goes for a variable the job set and does not get. Refusing
        // the pipeline over `env: CI: true` or `LANG` would break files that are
        // common in the wild (card_a79579f79c29), so the variable is dropped and
        // the author is told by name.
        if !ignored_variables.is_empty() {
            cache_notices.push(format!(
                "WARNING: CI variables ignored: {}. The runner sets these names itself, or they \
                 are not valid variable names.",
                ignored_variables.join(", ")
            ));
        }
        if image.is_some() {
            cache_notices.extend(rg_process::docker_job::left_out_variables_notice(
                &job_environment,
            ));
        }
        let mut cache_was_there = false;
        if let Some((key, paths)) = &cache {
            let restored = if actions_cache {
                self.restore_versioned_cache(key, &[], paths, false, &notice)
                    .await
                    .map(|hit| hit.is_some())
            } else {
                self.restore_cache(key, &notice).await
            };
            match restored {
                Ok(found) => cache_was_there = found,
                Err(error) => {
                    tracing::warn!(
                        job_id,
                        error = %format!("{error:#}"),
                        "CI cache restore failed; continuing without cache"
                    );
                    cache_notices.push(format!(
                        "CI cache restore failed; continuing without cache: {error:#}"
                    ));
                }
            }
        }

        // When an image is requested but Docker is disabled, fail immediately.
        // Silent fallback to local execution is a security risk: CI scripts
        // written for a sandboxed container would run with the server's full
        // permissions.
        if let Some(img) = image {
            if !self.docker_enabled {
                let msg = format!(
                    "Job requires Docker image '{}' but Docker is disabled on this runner. \
                     Refusing to fall back to local execution for security reasons.{}",
                    img,
                    of_label.map_or_else(String::new, |said| format!(" {said}"))
                );
                tracing::warn!(job_id, "{}", msg);
                return Err(anyhow::anyhow!("{}", msg));
            }
        }

        // A job without an `image:` would run as a shell directly on the host.
        // On shared/public instances this is disabled by default (CWE-250/CWE-269):
        // anyone able to push CI config could otherwise execute arbitrary code with
        // the server's privileges. Require a Docker sandbox or a dedicated runner.
        if image.is_none() && !self.allow_host_runner {
            let msg = "This job has no `image:` and would run directly on the host, but \
                       host-shell CI execution is disabled (ci.allow_host_runner = false). \
                       Add an `image:` to run in a sandboxed Docker container, dispatch the job \
                       to a dedicated runner with `tags:` (which needs ci.external_runners on), \
                       have the operator name an image for a label of the job (ci.label_images), \
                       or enable ci.allow_host_runner on a trusted single-tenant instance.";
            tracing::warn!(job_id, "{}", msg);
            return Err(anyhow::anyhow!("{}", msg));
        }

        // A service is a container. Without Docker there is nothing to start it
        // in, and running the steps anyway would hand them a `postgres:5432`
        // that answers nothing — so the job is refused, naming what it asked
        // for, the way an `image:` is.
        if !job_context.services.is_empty() && !self.docker_enabled {
            let keys: Vec<&str> = job_context
                .services
                .iter()
                .map(|service| service.key.as_str())
                .collect();
            let msg = format!(
                "This job declares services: ({}), which run as Docker containers, but Docker is \
                 disabled on this runner (ci.docker_enabled = false). Enable Docker, or run the \
                 job on an external runner that has it.",
                keys.join(", ")
            );
            tracing::warn!(job_id, "{}", msg);
            return Err(anyhow::anyhow!("{}", msg));
        }
        let has_services = !job_context.services.is_empty();
        // An agent run's job runs only where its network can be held to the
        // allowlist: a script in a container (ADR-0001 D8). There is no other
        // shape of it, and any other would run with an open network.
        if egress.is_some() && (steps.is_some() || image.is_none() || has_services) {
            let msg = "This agent run job is not a script in a container, so its network could \
                       not be held to the run's allowlist; it was not started.";
            tracing::warn!(job_id, "{}", msg);
            return Err(anyhow::anyhow!("{}", msg));
        }
        let kept = artifact_spec(artifacts).ok().flatten();
        let kept = cache.iter().chain(&kept).flat_map(|(_, paths)| paths);
        let home = rg_process::docker_job::ContainerHome::of_a_job_that_keeps(kept);
        // What the job's own actions took between its steps.
        let taken = std::sync::Mutex::new(rg_process::ci_steps::TakenActions::default());
        // The live view of what the job prints (card_e925c7cedd46): masked with
        // the job's secrets before it reaches the database, and announced to the
        // job's WebSocket subscribers. It is a preview: the log the job settles
        // with replaces it, and the last of it is written before that.
        let (live, receiver) = rg_process::live_log::LiveOutput::channel();
        let printed = live.printed();
        let live_mask = rg_core::auth::log_mask::LogMask::new(&secret_values);
        let job_attempt = pipeline_ops::attempt_of_job(&self.db_write, job_id).await?;
        let mut live_log = EmbeddedLiveLog {
            db: &self.db_write,
            job_id,
            attempt: job_attempt,
            next: 0,
            notifier: self.notifications.notifier.as_deref(),
        };
        // Round 3 M4: retire any expired artifacts from an earlier interrupted
        // attempt of this job immediately so `[limits].repo_quota_mb` is freed
        // before steps start; failures only warn and never block startup.
        self.purge_expired_artifacts(job_id).await;
        // Each of them on the heap: they are large, and the futures around them
        // would each hold one on the stack of the thread that polls them.
        let run = async {
            if let Some(steps) = &steps {
                Box::pin(self.run_job_steps(
                    job_id,
                    job_attempt,
                    steps,
                    &job_context,
                    image,
                    &job_environment,
                    &secret_values,
                    cache_was_there,
                    &notice,
                    &taken,
                    live,
                    home,
                ))
                .await
            } else if let Some(img) = image {
                Box::pin(self.run_job_docker(
                    job_id,
                    script,
                    img,
                    &job_environment,
                    &secret_values,
                    live,
                    egress.as_ref(),
                    home,
                ))
                .await
            } else {
                Box::pin(self.run_job_local(script, &job_environment, &secret_values, live)).await
            }
        };
        let exec_future = async {
            let (ran, ()) = tokio::join!(
                run,
                rg_process::live_log::forward(receiver, &live_mask, &mut live_log),
            );
            ran
        };
        let exec_future = rg_process::container_start::with_start_journal(
            std::sync::Arc::new(self.containers_journal(job_id)),
            exec_future,
        );

        // What the job keeps is packed in the same time.
        let deadline = Deadline::of_a_job(timeout_secs);
        // Apply the execution timeout while independently refreshing the
        // watchdog liveness timestamp. The heartbeat future is scoped to this
        // await and disappears before the job is settled below.
        let execution = async {
            if timeout_secs > 0 {
                match tokio::time::timeout(
                    std::time::Duration::from_secs(timeout_secs),
                    exec_future,
                )
                .await
                {
                    Ok(result) => result,
                    Err(_elapsed) => {
                        if image.is_some() || has_services {
                            self.remove_job_container(job_id).await;
                        }
                        let msg = rg_process::job_timed_out_message(timeout_secs);
                        tracing::warn!(job_id, "{}", msg);
                        if let Some(step) = printed.open_step() {
                            self.record_stopped_step(job_id, &step, &secret_values)
                                .await;
                        }
                        Ok((-1, printed.log_of_stopped(&msg)))
                    }
                }
            } else {
                exec_future.await
            }
        };
        let result = self.while_job_runs(job_id, Box::pin(execution)).await;
        let Some(result) = result else {
            // Dropping the execution killed a local job's process tree; a
            // container is daemon-owned and has to be removed by name.
            if image.is_some() || has_services {
                self.remove_job_container(job_id).await;
            }
            return Ok(None);
        };
        // A cancellation that landed after the last heartbeat is still a
        // cancellation: a canceled run must not save the cache the next run
        // restores, nor publish an artifact under the name a real run uses.
        // Asked only where it matters — before a success publishes anything.
        let mut publish = matches!(result, Ok((0, _)));
        let taken = std::mem::take(&mut *taken.lock().unwrap_or_else(|held| held.into_inner()));
        let cache = match taken.cache {
            Some((key, paths)) => match cache_of(&key, paths, &[]) {
                Ok(cache) => Some(cache),
                Err(error) => {
                    cache_notices.push(format!("CI cache was not saved: {error:#}"));
                    None
                }
            },
            None => cache,
        };
        if publish
            && (cache.is_some()
                || !taken.caches.is_empty()
                || artifacts.is_some()
                || taken.artifact.is_some())
        {
            match pipeline_ops::touch_running_job(&self.db_write, job_id).await {
                Ok(true) => {}
                Ok(false) => {
                    tracing::info!(
                        job_id,
                        "job settled while it ran — its cache and artifacts are not published"
                    );
                    return Ok(None);
                }
                // Publication cannot be taken back, so an unanswered question
                // is a no: the job keeps its result, it just ships nothing.
                Err(error) => {
                    tracing::warn!(
                        job_id,
                        error = %format!("{error:#}"),
                        "could not confirm the job is still running; its cache and artifacts are \
                         not published"
                    );
                    cache_notices.push(format!(
                        "CI cache and artifacts were not published: the server could not confirm \
                         this job was still running: {error:#}"
                    ));
                    publish = false;
                }
            }
        }
        // Artifacts are published only for a job that succeeded: a failed run's
        // output is a partial build, and publishing it under the same name a
        // green run uses would hand whoever downloads it a broken artifact with
        // nothing in the metadata saying so.
        let artifact = match (publish, taken.artifact) {
            (false, _) => None,
            (true, Some((name, paths))) => {
                let declared = crate::config::ArtifactsConfig {
                    name: Some(name),
                    paths,
                };
                let spec = crate::actions_artifact_spec("", &declared);
                Some(spec.map_err(|error| anyhow::anyhow!(error)))
            }
            (true, None) => artifact_spec(artifacts).transpose(),
        };
        // The artifact goes first: one past the operator's limit or the
        // repository's quota fails the job, as `actions/upload-artifact` does,
        // and a failed job saves no cache.
        // A publish failure of any other kind does not fail it — the script
        // already ran and its exit code is the answer — but unlike the cache, an
        // artifact nobody can find is the *point* of the job, so the notice has
        // to reach the person reading the log rather than only the server's.
        let mut refused = false;
        let is_actions_job = steps.is_some();
        match artifact {
            Some(Ok((name, paths))) => {
                let packing =
                    deadline.within(self.pack_artifact(job_id, &name, &paths, !is_actions_job));
                let Some(packed) = self.while_job_runs(job_id, Box::pin(packing)).await else {
                    return Ok(None);
                };
                let published = match packed {
                    Ok(Ok(packed)) => {
                        self.store_artifact(job_id, Some(job_attempt), &name, &packed.0)
                            .await
                    }
                    Ok(Err(error)) => Err(error),
                    Err(late) => Err(late.into()),
                };
                match published {
                    Ok(Some(warning)) => {
                        cache_notices.push(format!("warning: {warning}"));
                    }
                    Ok(None) => {}
                    Err(error) => {
                        let fails_the_job = if error
                            .chain()
                            .any(|cause| cause.is::<NoArtifactFiles>())
                        {
                            None
                        } else {
                            match archive_limit::refusal(&error) {
                                Some(refusal) => {
                                    Some(format!("the archive of its artifact '{name}' {refusal}"))
                                }
                                // What a route would answer an external runner with 413.
                                None if error.is::<rg_core::error::PayloadTooLarge>() => Some(
                                    format!("its artifact '{name}' was not published: {error:#}"),
                                ),
                                None if error.is::<OutOfTime>() => {
                                    Some(format!("its artifact '{name}' {error}"))
                                }
                                // M6: for Actions jobs, archive write/storage errors fail
                                // the job consistently regardless of upload count. Native
                                // `.plombir-git-ci.yml` keeps its non-fatal warning policy.
                                None if is_actions_job => Some(format!(
                                    "its artifact '{name}' was not published: {error:#}"
                                )),
                                None => None,
                            }
                        };
                        if let Some(why) = fails_the_job {
                            tracing::info!(
                                job_id,
                                artifact = %name,
                                error = %format!("{error:#}"),
                                "the CI artifact was given up; the job failed"
                            );
                            cache_notices.push(format!("The job failed: {why}"));
                            refused = true;
                        } else {
                            tracing::warn!(
                                job_id,
                                artifact = %name,
                                error = %format!("{error:#}"),
                                "CI artifact publication failed; job remains successful"
                            );
                            cache_notices.push(format!(
                                "CI artifact '{name}' was not published; job remains \
                                 successful: {error:#}"
                            ));
                        }
                    }
                }
            }
            Some(Err(error)) => {
                tracing::error!(
                    job_id,
                    error = %format!("{error:#}"),
                    "stored CI artifact declaration is unreadable; nothing was published"
                );
                cache_notices.push(format!(
                    "CI artifact declaration could not be read; nothing was \
                     published: {error:#}"
                ));
            }
            None => {}
        }
        // A cache is an optimisation: one that is not saved, too large or for
        // any other reason, is a line in the log.
        if let Some((key, paths)) = cache.filter(|_| publish && !refused) {
            let packing = deadline.within(self.pack_cache(&paths, &notice));
            let Some(packed) = self.while_job_runs(job_id, Box::pin(packing)).await else {
                return Ok(None);
            };
            let saved = match packed {
                Ok(Ok(packed)) => {
                    if actions_cache {
                        let version = rg_process::kept_files::cache_paths_version(&paths);
                        self.publish_versioned_cache(&key, &version, packed, (job_id, job_attempt))
                            .await
                            .map(|saved| {
                                if !saved {
                                    cache_notices.push(format!(
                                        "CI cache '{key}' already present; kept the first archive"
                                    ));
                                }
                            })
                    } else {
                        self.publish_cache(&key, packed, Some((job_id, job_attempt)))
                            .await
                    }
                }
                Ok(Err(error)) => Err(error),
                Err(late) => Err(late.into()),
            };
            if let Err(error) = saved {
                tracing::warn!(job_id, error = %format!("{error:#}"), "CI cache save failed; job remains successful");
                let why = match archive_limit::refusal(&error) {
                    Some(refusal) => format!("its archive {refusal}"),
                    None if error.is::<OutOfTime>() => format!("its archive {error}"),
                    None => format!("{error:#}"),
                };
                cache_notices.push(format!(
                    "CI cache '{key}' was not saved; job remains successful: {why}"
                ));
            }
        }
        // Protocol-12 multi-cache post-job saves (in reverse declaration order,
        // matching GitHub post-steps, deduplicating `(key, version_hash)`).
        if publish && !refused && !taken.caches.is_empty() {
            let mut seen_saves = std::collections::HashSet::new();
            for (key, paths) in taken.caches.into_iter().rev() {
                let version = rg_process::kept_files::cache_paths_version(&paths);
                if !seen_saves.insert((key.clone(), version.clone())) {
                    continue;
                }
                let packing = deadline.within(self.pack_cache(&paths, &notice));
                let Some(packed) = self.while_job_runs(job_id, Box::pin(packing)).await else {
                    return Ok(None);
                };
                let saved = match packed {
                    Ok(Ok(packed)) => {
                        match pipeline_ops::touch_running_job(&self.db_write, job_id).await {
                            Ok(true) => self.publish_versioned_cache(&key,&version,packed,(job_id,job_attempt)).await.map(|saved|if !saved {cache_notices.push(format!("CI cache '{key}' already present; kept the first archive"));}),
                            Ok(false) => return Ok(None),
                            Err(error) => Err(error),
                        }
                    }
                    Ok(Err(error)) => Err(error),
                    Err(late) => Err(late.into()),
                };
                if let Err(error) = saved {
                    tracing::warn!(
                        job_id,
                        cache_key = %key,
                        error = %format!("{error:#}"),
                        "versioned CI cache save failed; job remains successful"
                    );
                    let why = match archive_limit::refusal(&error) {
                        Some(refusal) => format!("its archive {refusal}"),
                        None if error.is::<OutOfTime>() => format!("its archive {error}"),
                        None => format!("{error:#}"),
                    };
                    cache_notices.push(format!(
                        "CI cache '{key}' was not saved; job remains successful: {why}"
                    ));
                }
            }
        }
        // Whatever became of the container, the image is not one the job names.
        let result = result.map_err(|error| match &of_label {
            Some(said) => anyhow::anyhow!("{error:#} {said}"),
            None => error,
        });
        result.map(|(code, log)| {
            let code = if refused { 1 } else { code };
            if let Some(warning) = notice.warning() {
                cache_notices.push(warning.to_owned());
            }
            let log = append_job_notices(log, &cache_notices);
            let log = match &of_label {
                Some(said) => format!("{JOB_NOTICE_PREFIX}{said}\n{log}"),
                None => log,
            };
            Some((
                code,
                rg_core::auth::encryption::mask_values(&log, &secret_values),
            ))
        })
    }

    /// What `work` answers, with the heartbeat of the job beside it; `None` once the
    /// job is not running any more on the server, and the work is dropped then.
    async fn while_job_runs<T>(
        &self,
        job_id: i64,
        work: std::pin::Pin<Box<impl std::future::Future<Output = T>>>,
    ) -> Option<T> {
        with_job_heartbeat(work, self.job_heartbeat_interval, || async {
            match pipeline_ops::touch_running_job(&self.db_write, job_id).await {
                Ok(true) => true,
                Ok(false) => {
                    tracing::info!(
                        job_id,
                        "job is no longer running on the server (canceled or reclaimed) — \
                         stopping its execution"
                    );
                    false
                }
                // Unknown is not "canceled": a database hiccup must not kill a
                // healthy build. The next tick asks again.
                Err(error) => {
                    tracing::warn!(
                        job_id,
                        error = %format!("{error:#}"),
                        "failed to refresh embedded job heartbeat"
                    );
                    true
                }
            }
        })
        .await
    }

    /// Run a job of steps, each in its own process, and record each step on
    /// its row as it starts and ends.
    ///
    /// The rows are put back to `pending` first: a job that was handed back
    /// or retried runs its steps again, and what the previous run reported is
    /// not this run's.
    #[allow(clippy::too_many_arguments)]
    async fn run_job_steps(
        &self,
        job_id: i64,
        attempt: i64,
        steps: &[rg_process::ci_steps::StepSpec],
        job_context: &rg_process::ci_steps::JobContext,
        image: Option<&str>,
        job_environment: &[(String, String)],
        secret_values: &[String],
        cache_was_there: bool,
        notice: &CacheNotice,
        taken: &std::sync::Mutex<rg_process::ci_steps::TakenActions>,
        live: rg_process::live_log::LiveOutput,
        home: rg_process::docker_job::ContainerHome,
    ) -> Result<(i32, String)> {
        // What the jobs it needs left — they ran in earlier stages, so their
        // rows are settled by now.
        let needs = rg_core::ci::needed_jobs(
            &self.db,
            self.pipeline_id,
            &job_context.needs,
            &job_context.needed_calls,
        )
        .await?
        .map_err(anyhow::Error::msg)?;
        if let Err(error) =
            rg_db::ops::pipeline_step_ops::reset_job_steps(&self.db_write, job_id).await
        {
            tracing::warn!(
                job_id,
                error = %format!("{error:#}"),
                "failed to reset the job's steps; the job page may show the previous run's"
            );
        }
        self.purge_expired_artifacts(job_id).await;
        let container_name = self.job_container_name(job_id);
        let image = image.map(|image| rg_process::ci_steps::StepsImage {
            program: self.docker_program.as_os_str(),
            name: &container_name,
            image,
            limits: &self.job_limits,
        });
        let services = rg_process::ci_services::ServicesRun {
            program: self.docker_program.as_os_str(),
            owner: &container_name,
            specs: &job_context.services,
            limits: &self.job_limits,
            health_timeout: rg_process::ci_services::HEALTH_TIMEOUT,
        };
        let mask = rg_core::auth::log_mask::LogMask::new(secret_values);
        // This runner knows every secret of the job.
        let uncut = rg_process::log_cut::Uncut::of_secrets(secret_values);
        let mut reporter = DbStepReporter {
            db: &self.db_write,
            job_id,
        };
        // JavaScript actions' files come from the archives this server made
        // when it read the workflow; the tool cache is the ref's own.
        let archives = ServerActionArchives {
            root: self
                .storage_root()
                .join(crate::actions::ACTION_ARCHIVES_DIR),
        };
        let caches = ServerCaches {
            notice,
            attempt,
            runner: self,
            job_id,
        };
        let artifacts = ServerArtifacts {
            runner: self,
            job_id,
            attempt,
        };
        let tool_cache = rg_core::ci::tool_caches::of_pipeline(
            &self.db,
            self.storage_root(),
            self.pipeline_id,
            self.storage_limits.ci_tool_caches_max_bytes,
        )
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(
                job_id,
                error = %format!("{error:#}"),
                "the job runs with a tool cache of its own: that of its ref could not be opened"
            );
            None
        });
        // Steps on the host outlive a killed server. A container is stopped by
        // the next one (`stop_recorded_containers`): only the client that starts
        // it holds the lock, the ones that run the steps in it may go.
        let held = image.is_none().then(pipeline_lock_file).flatten();
        let workspace = self.workspace_path();
        let outputs = job_context.outputs_with_env();
        let run = rg_process::ci_steps::run_job_steps(
            steps,
            job_environment,
            &workspace,
            image,
            Some(services),
            &mask,
            &needs,
            &outputs,
            job_context.secrets.as_ref(),
            rg_process::ci_steps::JobSupport {
                actions: Some(&archives),
                built_in: &job_context.actions,
                caches: Some(&caches),
                artifacts: Some(&artifacts),
                cache_was_there,
                tool_cache: tool_cache.as_ref().map(|cache| cache.path()),
                live: Some(&live),
                uncut: Some(&uncut),
                home,
                event: job_context.event.as_ref(),
            },
            &mut reporter,
        );
        let run = rg_process::with_file_held_by_children(held, Box::pin(run)).await;
        if !run.container_is_gone {
            self.wait_for_the_container_of_steps(job_id).await;
        }
        *taken.lock().unwrap_or_else(|held| held.into_inner()) = run.taken;
        // A job's outputs are what the jobs after it read, however it ended: one
        // that runs after a failure may ask what the failed job had found out.
        let (mut exit_code, mut log) = (run.exit_code, run.log);
        let mut left = run.outputs;
        let deployed_to = rg_core::ci::environment_url::take(&mut left);
        if let Some(url) = &deployed_to.address {
            rg_db::ops::pipeline_step_ops::record_job_environment_url(&self.db_write, job_id, url)
                .await?;
        }
        if let Some(notice) = deployed_to.notice {
            log.push_str(&format!("\n{notice}\n"));
        }
        if !left.is_empty() {
            let outputs = serde_json::to_string(&left).context("serialize the job's outputs")?;
            let job = rg_db::ops::pipeline_ops::get_job_without_log(&self.db_write, job_id)
                .await?
                .with_context(|| format!("job {job_id} is gone"))?;
            let left = outputs.len();
            match rg_db::ops::pipeline_step_ops::run_outputs_refusal(&self.db_write, &job, left)
                .await?
            {
                None => {
                    rg_db::ops::pipeline_step_ops::record_job_outputs(
                        &self.db_write,
                        job_id,
                        &outputs,
                    )
                    .await?;
                }
                Some(reason) => {
                    log.push_str(&format!("\n{reason}\n"));
                    if exit_code == 0 {
                        exit_code = -1;
                    }
                }
            }
        }
        Ok((exit_code, log))
    }

    /// Record the step a job's time ran out in, with what it had printed.
    async fn record_stopped_step(
        &self,
        job_id: i64,
        step: &rg_process::printed::OpenStep,
        secret_values: &[String],
    ) {
        let log = rg_core::auth::encryption::mask_values(&step.log, secret_values);
        DbStepReporter {
            db: &self.db_write,
            job_id,
        }
        .write(&rg_db::ops::pipeline_step_ops::StepReport {
            number: i32::try_from(step.number).unwrap_or(i32::MAX),
            status: "cancelled",
            conclusion: Some("cancelled"),
            exit_code: None,
            log: Some(&log),
        })
        .await;
    }

    /// Execute script locally via platform-appropriate shell.
    ///
    /// The process runs with a sanitized environment (standard CI vars + PATH/LANG)
    /// plus CI_JOB_TOKEN for authenticated API access.
    async fn run_job_local(
        &self,
        script: &str,
        job_environment: &[(String, String)],
        secret_values: &[String],
        live: rg_process::live_log::LiveOutput,
    ) -> Result<(i32, String)> {
        #[cfg(unix)]
        let mut cmd = {
            let mut c = tokio::process::Command::new("sh");
            c.arg("-c")
                .arg(script)
                .current_dir(self.workspace_path())
                .env_clear()
                .envs(
                    job_environment
                        .iter()
                        .map(|(k, v)| (k.as_str(), v.as_str())),
                );
            c
        };

        #[cfg(windows)]
        let mut cmd = {
            let mut c = tokio::process::Command::new("powershell.exe");
            c.args(&["-NoProfile", "-NonInteractive", "-Command", script])
                .current_dir(self.workspace_path())
                .env_clear()
                .envs(
                    job_environment
                        .iter()
                        .map(|(k, v)| (k.as_str(), v.as_str())),
                );
            c
        };

        // This runner knows every secret of the job.
        let uncut = rg_process::log_cut::Uncut::of_secrets(secret_values);
        let output = rg_process::with_file_held_by_children(
            pipeline_lock_file(),
            rg_process::output_ci_job_in_process_tree_live(&mut cmd, live, uncut),
        )
        .await
        .map_err(|error| {
            let why = rg_process::spawn_error::describe(&error, cmd.as_std());
            anyhow::Error::new(error).context(format!("failed to spawn job process: {why}"))
        })?;

        Ok((output.status.code().unwrap_or(-1), output.log()))
    }

    /// Execute script inside a Docker container.
    ///
    /// Uses a container of the specified image that is removed when it ends.
    /// The repo working directory is mounted as a volume.
    /// If Docker is unavailable, the job **fails** — no silent fallback to local.
    #[allow(clippy::too_many_arguments)]
    async fn run_job_docker(
        &self,
        job_id: i64,
        script: &str,
        image: &str,
        job_environment: &[(String, String)],
        secret_values: &[String],
        live: rg_process::live_log::LiveOutput,
        egress: Option<&rg_process::egress::EgressPolicy>,
        home: rg_process::docker_job::ContainerHome,
    ) -> Result<(i32, String)> {
        let workspace_path = self.workspace_path();

        // Check if Docker is available
        let mut docker_check_command = self.docker_command();
        let docker_check = docker_check_command
            .arg("info")
            .output()
            .await
            .context("Docker not found — is docker installed and running?")?;

        if !docker_check.status.success() {
            // SECURITY: Do NOT fall back to local execution.
            // The CI script was written expecting a sandboxed container;
            // running it locally with server permissions is a privilege escalation.
            return Err(anyhow::anyhow!(
                "Docker daemon not available. Job requires image '{}' but cannot run in container. \
                 Refusing to fall back to local execution.",
                image
            ));
        }

        // What a killed server on this machine left behind goes first.
        rg_process::ci_services::sweep_orphans(self.docker_program.as_os_str()).await;

        // Generate a unique container name
        let container_name = self.job_container_name(job_id);
        // Who the job runs as depends on the daemon: on a rootless one this
        // process's uid is not the workspace's owner inside the container.
        let (user, user_notice) =
            rg_process::docker_job::job_user(self.docker_program.as_os_str()).await;

        // An agent run's job sits alone on an internal network with its egress
        // proxy, which connects only to the run's allowlist (ADR-0001 D8). The
        // proxy not starting fails the job; it never runs on an open network.
        let egress = match egress {
            Some(policy) => {
                match rg_process::egress::start(
                    self.docker_program.as_os_str(),
                    &container_name,
                    policy,
                )
                .await
                {
                    Ok(started) => Some(started),
                    Err(failed) => return Ok((1, failed.log)),
                }
            }
            None => None,
        };
        let network = egress
            .as_ref()
            .map(rg_process::egress::StartedEgress::network);
        let proxy = egress.as_ref().map(|_| rg_process::egress::proxy_url());

        // The image is found or pulled with the operator's credentials, then
        // the container is created from its ID with the job's variables. The hardening,
        // the mount and the environment rules are shared with the external
        // runner, see `rg_process::docker_job`.
        let prepared = match rg_process::docker_job::prepare(
            &self.docker_program,
            &rg_process::docker_job::JobContainer {
                name: &container_name,
                image,
                script,
                workspace: &workspace_path,
                user,
                variables: job_environment,
                limits: &self.job_limits,
                temp: None,
                actions: None,
                network: network.as_deref(),
                tool_cache: None,
                proxy: proxy.as_deref(),
                home,
            },
        )
        .await
        {
            Ok(prepared) => prepared,
            Err(rg_process::docker_job::PrepareFailed::Refused(refused)) => {
                if let Some(started) = egress {
                    started.stop().await;
                }
                return Err(refused.into());
            }
            Err(rg_process::docker_job::PrepareFailed::ImageUnavailable(unavailable)) => {
                if let Some(started) = egress {
                    started.stop().await;
                }
                return Ok((unavailable.exit_code, unavailable.log));
            }
            Err(rg_process::docker_job::PrepareFailed::NotStarted(not_started)) => {
                if let Some(started) = egress {
                    started.stop().await;
                }
                return Ok((not_started.exit_code, not_started.log));
            }
        };
        let mut command = prepared.command;
        let uncut = rg_process::log_cut::Uncut::of_secrets(secret_values);
        let output =
            rg_process::output_ci_job_in_process_tree_live(&mut command, live, uncut).await;
        let proxy_stopped = match &egress {
            Some(started) => started.stopped().await,
            None => None,
        };
        if let Some(started) = egress {
            started.stop().await;
        }
        let output = output.context("failed to spawn docker start")?;

        let exit_code = output.status.code().unwrap_or(-1);
        let mut log = output.log();

        // A container that ended without a word still gets a line in the log.
        if exit_code != 0 && log.is_empty() {
            log = format!(
                "Docker container exited with code {} (no output)",
                exit_code
            );
        }
        if let Some(notice) = rg_process::docker_job::missing_shell_notice(exit_code, &log) {
            log = format!("{}\n[plombir-git-runner] {notice}\n", log.trim_end());
        }
        if !prepared.pull_log.is_empty() {
            log = format!("{}\n{log}", prepared.pull_log.trim_end());
        }
        if let Some(notice) = user_notice {
            log = format!("[plombir-git-runner] {notice}\n{log}");
        }
        if let Some(stopped) = proxy_stopped {
            log = format!("{log}\n{stopped}");
            return Ok((if exit_code == 0 { 1 } else { exit_code }, log));
        }

        Ok((exit_code, log))
    }

    #[cfg_attr(not(test), allow(dead_code))]
    async fn job_environment(
        &self,
        ci_job_token: Option<&str>,
        variables: Option<&str>,
        environment_id: Option<i64>,
        secret_scope: Option<&std::collections::BTreeSet<String>>,
        token_scopes: &str,
    ) -> Result<JobEnvironment> {
        self.job_environment_with_event(
            None,
            ci_job_token,
            variables,
            environment_id,
            secret_scope,
            token_scopes,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn job_environment_with_event(
        &self,
        job_id: Option<i64>,
        ci_job_token: Option<&str>,
        variables: Option<&str>,
        environment_id: Option<i64>,
        secret_scope: Option<&std::collections::BTreeSet<String>>,
        token_scopes: &str,
        event: Option<&serde_json::Value>,
    ) -> Result<JobEnvironment> {
        let pipeline = pipeline_ops::get_pipeline(&self.db, self.pipeline_id)
            .await?
            .context("pipeline not found while preparing job environment")?;
        let agent_credentials = self.agent_run_credentials(&pipeline, job_id).await?;
        let ci_credentials = rg_core::ci::receives_ci_secrets(&pipeline.trigger_type);
        let mut env = std::collections::BTreeMap::new();
        let mut secret_values = Vec::new();
        let mut ignored = std::collections::BTreeSet::new();
        if let Some(json) = variables {
            let configured: std::collections::HashMap<String, String> =
                serde_json::from_str(json).context("invalid stored CI job variables")?;
            for (key, value) in configured {
                if valid_environment_name(&key) && !is_reserved_ci_variable(&key) {
                    env.insert(key, value);
                } else {
                    ignored.insert(key);
                }
            }
        }
        if self.repo_id > 0 && ci_credentials {
            if let Some(encryption_key) = &self.encryption_key {
                let key = rg_core::auth::encryption::derive_key(encryption_key);
                // The repository-wide scope, plus this job's environment's
                // own when it declares one: a job without `environment:` never
                // reads an environment secret, whatever branch it runs from.
                for secret in
                    rg_db::ops::ci_secret_ops::list_for_job(&self.db, self.repo_id, environment_id)
                        .await?
                {
                    if !valid_environment_name(&secret.name)
                        || is_reserved_ci_variable(&secret.name)
                    {
                        ignored.insert(secret.name);
                        continue;
                    }
                    let value = rg_core::auth::encryption::decrypt(&secret.encrypted_value, &key)
                        .with_context(|| {
                        format!("failed to decrypt CI secret '{}'", secret.name)
                    })?;
                    secret_values.push(value.clone());
                    // Masked whether or not the job gets it; an Actions job
                    // gets only the secrets it names (card_e42a6d0af271).
                    if secret_scope.is_none_or(|scope| scope.contains(&secret.name)) {
                        env.insert(secret.name, value);
                    }
                }
            }
        }
        env.insert("CI".into(), "true".into());
        env.insert("PLOMBIR_GIT".into(), "true".into());
        env.insert("CI_PIPELINE_ID".into(), self.pipeline_id.to_string());
        env.insert("CI_COMMIT_SHA".into(), pipeline.commit_sha.clone());
        env.insert("CI_SHA".into(), pipeline.commit_sha);
        env.insert(
            "CI_REF_NAME".into(),
            rg_core::ci::ref_name_short(&pipeline.ref_name).to_string(),
        );
        env.insert("CI_REF".into(), pipeline.ref_name);
        env.insert("CI_EVENT".into(), pipeline.trigger_type.clone());
        if let Some(cron) = pipeline.schedule_cron {
            env.insert("CI_EVENT_SCHEDULE".into(), cron);
        }
        // Set for every run, `''` outside a pull request, so a step reading
        // `${CI_HEAD_REF}` never finds it unset.
        let (head_ref, base_ref) = rg_core::ci::pull_request_refs(
            &pipeline.trigger_type,
            pipeline.head_branch.as_deref(),
            pipeline.base_branch.as_deref(),
        );
        env.insert("CI_HEAD_REF".into(), head_ref.to_string());
        env.insert("CI_BASE_REF".into(), base_ref.to_string());
        for (name, value) in rg_process::event_context::env_vars_from_event(event) {
            env.insert(name.to_string(), value);
        }
        let (repository_owner, repository_name) =
            rg_core::repo::service::repository_identity(&self.db, pipeline.repo_id).await?;
        env.insert(
            "CI_REPOSITORY".into(),
            format!("{repository_owner}/{repository_name}"),
        );
        env.insert("CI_REPOSITORY_OWNER".into(), repository_owner);
        // An agent run's job holds its attempt's token and no job token: one
        // would speak for the pipeline's ref (`receives_ci_secrets`).
        if let Some(token) = ci_job_token.filter(|_| ci_credentials) {
            secret_values.push(token.to_string());
            env.insert("CI_JOB_TOKEN".into(), token.to_string());
        }
        // Only a token that may be exchanged there is told where: a job whose
        // `permissions:` withheld `id-token: write` has nothing to ask it.
        if let Some(url) = self.oidc_token_url.as_ref().filter(|_| ci_credentials) {
            if token_scopes
                .split_whitespace()
                .any(|scope| scope == rg_core::ci::ID_TOKEN_SCOPE)
            {
                env.insert("CI_OIDC_TOKEN_URL".into(), url.clone());
            }
        }
        // An agent run's model key and its attempt's token (ADR-0001 D5): in
        // the environment and the mask, nowhere else.
        let mut egress = None;
        if let Some(credentials) = agent_credentials {
            for (name, value) in credentials.variables {
                env.insert(name, value);
            }
            secret_values.extend(credentials.masked);
            egress = Some(credentials.egress);
        }
        // After everything a repository can store, so a service and a step
        // rebuild the same text from what was sealed.
        env.insert(rg_core::ci::DOLLAR_PLACEHOLDER.into(), "$".into());
        if let Ok(path) = std::env::var("PATH") {
            env.insert("PATH".into(), path);
        }
        if let Ok(lang) = std::env::var("LANG") {
            env.insert("LANG".into(), lang);
        }
        env.insert(
            "HOME".into(),
            self.workspace_path().to_string_lossy().into_owned(),
        );
        Ok((
            env.into_iter().collect(),
            secret_values,
            ignored.into_iter().collect(),
            egress,
        ))
    }

    /// Hand an agent run the result of the pipeline that carried it
    /// (`rg_core::agent::run::pipeline_settled`). Logged, never fatal: the
    /// recovery loop reads the same outcome later.
    async fn settle_agent_run(&self) {
        if let Err(error) = rg_core::agent::run::pipeline_settled(
            &rg_core::db::Db::new(self.db.clone(), self.db_write.clone()),
            &self.storage_root,
            self.pipeline_id,
        )
        .await
        {
            tracing::error!(
                pipeline_id = self.pipeline_id,
                error = %format!("{error:#}"),
                "an agent run's outcome could not be recorded; recovery will retry"
            );
        }
    }

    /// The model key and attempt token an agent run's job is handed, with
    /// the token stored — `None` for any other pipeline (ADR-0001 D2, D5;
    /// card_47195d097b79). An agent job is refused here, with the reason, when
    /// this runner has no Docker (the command would run on this host) or when
    /// its attempt is not the run's current one.
    async fn agent_run_credentials(
        &self,
        pipeline: &rg_db::entities::pipeline::Model,
        job_id: Option<i64>,
    ) -> Result<Option<rg_core::agent::job::JobCredentials>> {
        if pipeline.trigger_type != rg_core::ci::AGENT_RUN_EVENT {
            return Ok(None);
        }
        if !self.docker_enabled {
            anyhow::bail!(
                "an agent run runs only in a Docker container, and Docker is disabled on this \
                 runner (ci.docker = false); it is never run on the host"
            );
        }
        let encryption_key = self
            .encryption_key
            .as_deref()
            .context("an agent run needs the server's encryption key to unseal its model key")?;
        let server_url = self
            .oidc_token_url
            .as_deref()
            .and_then(|url| url.strip_suffix("/api/v1/ci/oidc/token"));
        match rg_core::agent::job::job_credentials(
            &self.db,
            self.agents_enabled,
            encryption_key,
            server_url,
            pipeline,
        )
        .await?
        {
            None => Ok(None),
            Some(Err(rg_core::agent::job::NotHandedOut(why))) => {
                anyhow::bail!("this agent run job was not started: {why}")
            }
            Some(Ok(credentials)) => {
                if let Some(job_id) = job_id {
                    let sealed_mask = rg_core::agent::job::seal_mask_snapshot(
                        &credentials.masked,
                        encryption_key,
                    )?;
                    rg_core::agent::job::store_token_with_mask(
                        &self.db_write,
                        job_id,
                        &sealed_mask,
                        &credentials.token,
                    )
                    .await?;
                } else {
                    rg_core::agent::job::store_token(&self.db_write, &credentials.token).await?;
                }
                Ok(Some(credentials))
            }
        }
    }

    fn workspace_path(&self) -> std::path::PathBuf {
        workspaces::workspace(self.storage_root(), self.repo_id, self.pipeline_id)
    }

    async fn prepare_workspace(&self) -> Result<()> {
        rg_process::work_lock::WorkLock::drain_current().await;
        let pipeline = pipeline_ops::get_pipeline(&self.db, self.pipeline_id)
            .await?
            .context("pipeline not found while preparing workspace")?;
        let directory = self.directory().await?;
        let workspace = self.workspace_path();
        let limits = self.storage_limits;
        run_blocking(move || -> Result<()> {
            rg_process::job_directory::remove(&workspace).with_context(|| {
                format!(
                    "failed to remove stale CI workspace `{}`",
                    workspace.display()
                )
            })?;
            workspaces::refuse_too_large(directory.path(), &pipeline.commit_sha, &limits)?;
            if let Some(parent) = workspace.parent() {
                std::fs::create_dir_all(parent).map_err(|error| {
                    anyhow::anyhow!(
                        "{}",
                        rg_core::platform::fs::describe_path_error(
                            "CI workspace parent directory",
                            parent,
                            &error,
                            WORKSPACE_DIR_HINT,
                        )
                    )
                })?;
            }
            let gateway = rg_git::cli_gateway::global_gateway()
                .as_ref()
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            let workspace_text = workspace.to_string_lossy().into_owned();
            // A process killed with the workspace in place left it registered:
            // git refuses to add a registered path again unless told `--force`,
            // and twice when the kill landed inside `worktree add` itself,
            // which holds its registration locked until the checkout is done.
            let output = gateway.run(
                &[
                    "worktree",
                    "add",
                    "--force",
                    "--force",
                    "--detach",
                    &workspace_text,
                    &pipeline.commit_sha,
                ],
                Some(directory.path()),
            )?;
            if !output.success() {
                anyhow::bail!(
                    "failed to create CI worktree: {}",
                    output.stderr_str().trim()
                );
            }
            Ok(())
        })
        .await?
    }

    async fn cleanup_workspace(&self) -> Result<()> {
        rg_process::work_lock::WorkLock::drain_current().await;
        // The repository may be gone, and its pipelines leave a workspace all the same.
        let directory = self.directory().await.ok();
        let workspace = self.workspace_path();
        run_blocking(move || workspaces::remove(directory.as_deref(), &workspace)).await?
    }

    /// Where this repository's cache archives live.
    fn cache_archive_dir(&self) -> std::path::PathBuf {
        rg_core::ci_cache::archive_dir(self.storage_root(), self.repo_id)
    }

    /// See the field: the root every repository lives under.
    fn storage_root(&self) -> &std::path::Path {
        &self.storage_root
    }

    async fn purge_expired_artifacts(&self, job_id: i64) {
        let storage = rg_core::blob_storage::LocalBlobStorage::new(self.storage_root());
        rg_core::artifact::purge_expired_job_artifacts(
            &self.db_write,
            &storage,
            self.storage_root(),
            job_id,
        )
        .await;
    }

    /// Restore `key` from this pipeline's ref, or else from the default
    /// branch — never from another branch (card_b7a25458b98b). Whether either
    /// had one.
    async fn restore_cache(&self, key: &str, notice: &CacheNotice) -> Result<bool> {
        let scope = rg_core::ci_cache::scope_of_pipeline(&self.db, self.pipeline_id).await?;
        for key_hash in scope.restore_hashes(key) {
            if self.restore_cache_entry(&key_hash, notice).await? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Restore the entry stored under `key_hash`; `false` when there is none
    /// to restore.
    async fn restore_cache_entry(&self, key_hash: &str, notice: &CacheNotice) -> Result<bool> {
        let policy = rg_db::ops::ci_retention_ops::get_policy(&self.db, self.repo_id).await?;
        let existing =
            rg_db::ops::ci_retention_ops::find_cache_entry(&self.db, self.repo_id, key_hash)
                .await?;
        // Publications are named per-save, so the row is the only handle on the
        // archive: no row means no cache to restore, whatever is lying in the
        // directory.
        let Some(entry) = existing else {
            return Ok(false);
        };
        let Some(archive) = rg_core::ci_cache::recorded_archive(
            self.storage_root(),
            self.repo_id,
            &entry.file_path,
        ) else {
            anyhow::bail!("CI cache entry {} names no archive file", entry.id);
        };
        if entry.expires_at <= chrono::Utc::now() {
            if rg_db::ops::ci_retention_ops::delete_cache_entry_if_expired(&self.db, &entry).await?
            {
                remove_cache_archive(&archive, "the cache entry expired");
            }
            return Ok(false);
        }
        if rg_core::ci_cache::holds_nothing(&entry) {
            return Ok(false);
        }
        let workspace = self.workspace_path();
        let expected = entry.sha256.clone();
        let stopping = StopOnDrop::default();
        let stop = stopping.stop();
        let mut budget = rg_process::artifact_files::UnpackBudget::for_step(
            self.storage_limits.ci_archive_max_bytes,
        );
        let notice = notice.clone();
        let restored = run_blocking_archive_work("restoring CI cache archive", move || {
            if !archive.exists() {
                return Ok(false);
            }
            // Integrity: verify the on-disk archive against the digest recorded when
            // it was saved before unpacking it into the workspace — a poisoned or
            // corrupted cache must never inject files into the build. Legacy entries
            // carry no digest and are restored without this guard.
            let digest = hash_archive(&archive, &stop)
                .map_err(|error| cache_path_error("CI cache archive", &archive, &error))?;
            if let Some(expected) = expected.as_deref() {
                if digest != expected {
                    anyhow::bail!(
                        "CI cache integrity check failed: expected sha256 {expected}, got {digest}"
                    );
                }
            }
            let file = std::fs::File::open(&archive)
                .map_err(|error| cache_path_error("CI cache archive", &archive, &error))?;
            rg_process::workspace_archive::unpack_cache(
                &notice,
                file,
                &workspace,
                &mut budget,
                &stop,
            )
            .with_context(|| {
                format!(
                    "failed to unpack CI cache archive `{}` into workspace `{}`",
                    archive.display(),
                    workspace.display()
                )
            })?;
            Ok(true)
        })
        .await?;
        if !restored {
            return Ok(false);
        }
        rg_db::ops::ci_retention_ops::refresh_cache_entry(
            &self.db,
            &entry,
            policy.cache_retention_days,
        )
        .await?;
        Ok(true)
    }

    /// Pack `paths` from the workspace into the archive of a cache.
    async fn pack_cache(&self, paths: &[String], notice: &CacheNotice) -> Result<PackedCache> {
        let directory = self.cache_archive_dir();
        let workspace = self.workspace_path();
        let paths = paths.to_vec();
        let most = self.storage_limits.ci_archive_max_bytes;
        let packing = StopOnDrop::default();
        let stop = packing.stop();
        let notice = notice.clone();
        run_blocking_archive_work("packing CI cache archive", move || {
            std::fs::create_dir_all(&directory)
                .map_err(|error| cache_path_error("CI cache directory", &directory, &error))?;
            let spool = rg_core::ci_cache::spool_in(&directory)
                .map_err(|error| cache_path_error("CI cache staging file", &directory, &error))?;
            Self::pack_cache_archive(&workspace, &paths, spool.path(), most, &stop, &notice)?;
            let size = spool
                .as_file()
                .metadata()
                .map_err(|error| cache_path_error("CI cache staging file", spool.path(), &error))?
                .len() as i64;
            let digest = hash_archive(spool.path(), &stop)
                .map_err(|error| cache_path_error("CI cache staging file", spool.path(), &error))?;
            Ok(PackedCache {
                spool: spool.into_temp_path(),
                size,
                digest,
            })
        })
        .await
    }

    /// Restore `key` (exact) or the first matching prefix in `restore_keys` for
    /// `paths`'s version hash, searching `[own, default_branch]`.
    async fn restore_versioned_cache(
        &self,
        key: &str,
        restore_keys: &[String],
        paths: &[String],
        lookup_only: bool,
        notice: &CacheNotice,
    ) -> Result<Option<rg_process::ci_steps::CacheRestoreOutcome>> {
        let version = rg_process::kept_files::cache_paths_version(paths);
        let scope = rg_core::ci_cache::scope_of_pipeline(&self.db, self.pipeline_id).await?;
        let Some(found) = rg_core::ci_cache::find_versioned_cache_entry(
            self.storage_root(),
            &self.db,
            self.repo_id,
            &scope,
            &version,
            key,
            restore_keys,
        )
        .await?
        else {
            return Ok(None);
        };
        let entry = found.entry;
        let Some(archive) = rg_core::ci_cache::recorded_archive(
            self.storage_root(),
            self.repo_id,
            &entry.file_path,
        ) else {
            anyhow::bail!("CI cache entry {} names no archive file", entry.id);
        };
        let policy = rg_db::ops::ci_retention_ops::get_policy(&self.db, self.repo_id).await?;
        if !lookup_only {
            let workspace = self.workspace_path();
            let expected = entry.sha256.clone();
            let stopping = StopOnDrop::default();
            let stop = stopping.stop();
            let mut budget = rg_process::artifact_files::UnpackBudget::for_step(
                self.storage_limits.ci_archive_max_bytes,
            );
            let notice = notice.clone();
            let restored = run_blocking_archive_work("restoring CI cache archive", move || {
                if !archive.exists() {
                    return Ok(false);
                }
                let digest = hash_archive(&archive, &stop)
                    .map_err(|error| cache_path_error("CI cache archive", &archive, &error))?;
                if let Some(expected) = expected.as_deref() {
                    if digest != expected {
                        anyhow::bail!(
                            "CI cache integrity check failed: expected sha256 {expected}, got \
                             {digest}"
                        );
                    }
                }
                let file = std::fs::File::open(&archive)
                    .map_err(|error| cache_path_error("CI cache archive", &archive, &error))?;
                rg_process::workspace_archive::unpack_cache(
                    &notice,
                    file,
                    &workspace,
                    &mut budget,
                    &stop,
                )
                .with_context(|| {
                    format!(
                        "failed to unpack CI cache archive `{}` into workspace `{}`",
                        archive.display(),
                        workspace.display()
                    )
                })?;
                Ok(true)
            })
            .await?;
            if !restored {
                return Ok(None);
            }
        }
        rg_db::ops::ci_retention_ops::refresh_cache_entry(
            &self.db,
            &entry,
            policy.cache_retention_days,
        )
        .await?;
        Ok(Some(rg_process::ci_steps::CacheRestoreOutcome {
            exact: found.exact,
            matched_key: found.matched_key,
        }))
    }

    /// Save a versioned cache immediately between steps (`actions/cache/save`).
    async fn save_versioned_cache_in_step(
        &self,
        job_id: i64,
        attempt: i64,
        key: &str,
        paths: &[String],
        notice: &CacheNotice,
    ) -> Result<bool> {
        if !pipeline_ops::touch_running_job(&self.db_write, job_id).await? {
            anyhow::bail!("job is no longer active");
        }
        let packed = match self.pack_cache(paths, notice).await {
            Ok(packed) => packed,
            Err(error) if format!("{error:#}").contains("there is nothing at its paths:") => {
                return Ok(false);
            }
            Err(error) => return Err(error),
        };
        if !pipeline_ops::touch_running_job(&self.db_write, job_id).await? {
            anyhow::bail!("job is no longer active");
        }
        let version = rg_process::kept_files::cache_paths_version(paths);
        self.publish_versioned_cache(key, &version, packed, (job_id, attempt))
            .await
    }

    /// Save `key` under this pipeline's ref and `version_hash`.
    async fn publish_versioned_cache(
        &self,
        key: &str,
        version_hash: &str,
        packed: PackedCache,
        job: (i64, i64),
    ) -> Result<bool> {
        let scope = rg_core::ci_cache::scope_of_pipeline(&self.db, self.pipeline_id).await?;
        let key_hash = scope.save_versioned_hash(version_hash, key);
        let scope_hash = scope.own_scope_hash();
        let (_, saved) = rg_core::ci_cache::publish_cache_for_job(
            &self.db,
            self.storage_root(),
            self.repo_id,
            &key_hash,
            packed.spool,
            packed.size,
            &packed.digest,
            &self.storage_limits,
            Some(rg_db::ops::ci_retention_ops::CacheKeyMeta {
                scope_hash: &scope_hash,
                version_hash,
                cache_key: key,
            }),
            Some(job),
        )
        .await?;
        Ok(saved)
    }

    /// Save `key` under this pipeline's ref only (card_b7a25458b98b).
    async fn publish_cache(
        &self,
        key: &str,
        packed: PackedCache,
        job: Option<(i64, i64)>,
    ) -> Result<()> {
        let key_hash = rg_core::ci_cache::scope_of_pipeline(&self.db, self.pipeline_id)
            .await?
            .save_hash(key);
        rg_core::ci_cache::publish_cache_for_job(
            &self.db,
            self.storage_root(),
            self.repo_id,
            &key_hash,
            packed.spool,
            packed.size,
            &packed.digest,
            &self.storage_limits,
            None,
            job,
        )
        .await?;
        Ok(())
    }

    /// Pack `paths` from the workspace into this save's archive.
    fn pack_cache_archive(
        workspace: &std::path::Path,
        paths: &[String],
        temporary: &std::path::Path,
        most: Option<u64>,
        stop: &Stop,
        notice: &CacheNotice,
    ) -> Result<()> {
        if let Some(parent) = temporary.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| cache_path_error("CI cache directory", parent, &error))?;
        }
        let file = std::fs::File::create(temporary)
            .map_err(|error| cache_path_error("CI cache archive", temporary, &error))?;
        let file = Limited::new(file, most);
        let mut builder = rg_process::workspace_archive::WorkspaceArchive::new(workspace, file)?
            .for_cache(notice)
            .stopped_by(stop);
        let kept = builder.append_declared(paths).with_context(|| {
            format!(
                "failed to add to CI cache archive `{}`",
                temporary.display()
            )
        })?;
        if let Some(why) = kept.is_no_cache(paths) {
            anyhow::bail!(why);
        }
        builder.finish().with_context(|| {
            format!(
                "failed to finalize CI cache archive `{}`",
                temporary.display()
            )
        })?;
        Ok(())
    }

    /// Pack this job's declared paths, to be published as a downloadable CI
    /// artifact by [`Self::store_artifact`].
    ///
    /// The archive is written next to the repositories, under the same
    /// `_artifacts/jobs/<job>/` staging directory the runner-facing HTTP route
    /// uses, and then handed to blob storage under the key the download route
    /// resolves.
    async fn pack_artifact(
        &self,
        job_id: i64,
        _name: &str,
        paths: &[String],
        include_hidden: bool,
    ) -> Result<PackedArtifact> {
        let staging = rg_core::artifact::staging_directory(self.storage_root(), job_id);
        let packed = PackedArtifact(staging.join(rg_core::staging::artifact_archive_spool_name(
            uuid::Uuid::new_v4(),
            None,
        )));
        let workspace = self.workspace_path();
        let pack_paths = paths.to_vec();
        let most = self.storage_limits.ci_archive_max_bytes;
        // Packing walks the workspace and can take long; keep it off the async
        // worker the way the cache save does.
        let packing = StopOnDrop::default();
        let stop = packing.stop();
        run_blocking_archive_work("packing CI artifact archive", move || {
            pack_archive_from(
                &workspace,
                &pack_paths,
                &packed.0,
                most,
                &stop,
                include_hidden,
            )?;
            Ok(packed)
        })
        .await
    }

    /// Publish one in-step `actions/upload-artifact` directly into blob storage
    /// and the `artifacts` table.
    async fn publish_step_artifact(
        &self,
        job_id: i64,
        attempt: i64,
        request: rg_process::ci_steps::UploadRequest<'_>,
    ) -> Result<rg_process::ci_steps::Uploaded> {
        match pipeline_ops::touch_running_job(&self.db_write, job_id).await? {
            true => {}
            false => anyhow::bail!("job is no longer running (canceled or settled)"),
        }

        let staging = rg_core::artifact::staging_directory(self.storage_root(), job_id);
        let packed = PackedArtifact(staging.join(rg_core::staging::artifact_archive_spool_name(
            uuid::Uuid::new_v4(),
            None,
        )));
        let workspace = self.workspace_path();
        let pack_paths = request.paths.to_vec();
        let most = self.storage_limits.ci_archive_max_bytes;
        let include_hidden = request.include_hidden_files;
        let packing = StopOnDrop::default();
        let stop = packing.stop();
        let outcome = run_blocking_archive_work("packing CI artifact archive", move || {
            let outcome = pack_archive_with_options(
                &workspace,
                &pack_paths,
                &packed.0,
                most,
                &stop,
                include_hidden,
            )?;
            Ok((packed, outcome))
        })
        .await?;
        let (packed, outcome) = outcome;
        if let PackOutcome::NoFiles(why) = outcome {
            return Ok(rg_process::ci_steps::Uploaded::NoFiles(why));
        }

        // M7: enforce per-job artifact cap only when something is actually
        // being published, matching the external runner.
        let existing_count = rg_db::ops::artifact_ops::count_by_job(&self.db, job_id).await?;
        if existing_count >= rg_process::artifact_files::MAX_ARTIFACTS_PER_JOB as u64 {
            return Err(rg_core::artifact::TooManyArtifacts.into());
        }

        let archive_for_hash = packed.0.clone();
        let hashing = StopOnDrop::default();
        let hash_stop = hashing.stop();
        let (size, sha256) = run_blocking_archive_work("hashing CI artifact archive", move || {
            let size = std::fs::metadata(&archive_for_hash)
                .map_err(|error| {
                    artifact_path_error("CI artifact archive", &archive_for_hash, &error)
                })?
                .len() as i64;
            let sha256 = hash_archive(&archive_for_hash, &hash_stop).map_err(|error| {
                artifact_path_error("CI artifact archive", &archive_for_hash, &error)
            })?;
            Ok((size, sha256))
        })
        .await?;

        match pipeline_ops::touch_running_job(&self.db_write, job_id).await? {
            true => {}
            false => anyhow::bail!("job is no longer running (canceled or settled)"),
        }

        let policy = rg_db::ops::ci_retention_ops::get_policy(&self.db, self.repo_id).await?;
        let effective_days = match request.retention_days {
            Some(0) | None => policy.artifact_retention_days,
            Some(days) => policy.artifact_retention_days.min(days as i32),
        };
        let expires_at = Some(rg_db::ops::ci_retention_ops::expires_after(effective_days));

        let storage = rg_core::blob_storage::LocalBlobStorage::new(self.storage_root());
        let created = rg_core::artifact::publish_from_file_for_running_job(
            &self.db,
            &storage,
            self.repo_id,
            job_id,
            attempt,
            request.name,
            &packed.0,
            size,
            Some(sha256),
            expires_at,
            &self.storage_limits,
        )
        .await?;
        // M5 & Round 2 6a: check after commit so concurrent uploads from two
        // jobs or two steps in the same job both warn when overwrite is false.
        let warning = if request.overwrite {
            None
        } else {
            rg_db::ops::artifact_ops::existing_job_with_artifact_name(
                &self.db,
                self.pipeline_id,
                created.id,
                request.name,
            )
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(
                    job_id,
                    pipeline_id = self.pipeline_id,
                    artifact = request.name,
                    error = %format!("{error:#}"),
                    "failed to check duplicate artifact names after publish"
                );
                None
            })
            .map(|other_job| {
                format!(
                    "artifact '{}' was already uploaded by job '{}'; downloads will use the \
                     latest upload",
                    request.name, other_job
                )
            })
        };
        Ok(rg_process::ci_steps::Uploaded::Published {
            id: created.id,
            warning,
        })
    }

    /// Download and unpack artifacts from the current pipeline into this job's
    /// workspace.
    async fn download_step_artifacts(
        &self,
        wanted: &rg_process::artifact_files::Wanted,
    ) -> Result<Vec<String>> {
        use rg_core::blob_storage::BlobStorage as _;
        use sea_orm::EntityTrait as _;

        let repo_live = rg_db::entities::repository::Entity::find_by_id(self.repo_id)
            .one(&self.db)
            .await?
            .is_some_and(|repo| repo.deleted_at.is_none());
        if !repo_live {
            anyhow::bail!("repository is no longer available");
        }
        let rows = rg_db::ops::artifact_ops::list_by_pipeline(&self.db, self.pipeline_id).await?;
        let listed: Vec<rg_process::artifact_files::ListedArtifact> = rows
            .into_iter()
            .map(|row| rg_process::artifact_files::ListedArtifact {
                id: row.id,
                name: row.name,
                size: row.size,
                sha256: row.sha256,
            })
            .collect();
        let selected = wanted.select(&listed).map_err(anyhow::Error::msg)?;
        let mut budget = rg_process::artifact_files::UnpackBudget::for_step(
            self.storage_limits.ci_archive_max_bytes,
        );
        let max_archive = self
            .storage_limits
            .ci_archive_max_bytes
            .unwrap_or(rg_process::artifact_files::DEFAULT_MAX_UNPACKED_BYTES);
        let storage = rg_core::blob_storage::LocalBlobStorage::new(self.storage_root());
        let workspace = self.workspace_path();
        let mut downloaded_names = Vec::with_capacity(selected.len());

        for (artifact, into) in selected {
            let row =
                rg_db::ops::artifact_ops::get_in_pipeline(&self.db, self.pipeline_id, artifact.id)
                    .await?
                    .ok_or_else(|| {
                        anyhow::anyhow!("artifact '{}' is no longer available", artifact.name)
                    })?;
            let archive_path = match rg_core::blob_storage::BlobKey::new(&row.file_path) {
                Ok(key) => storage
                    .local_path(&key)
                    .ok_or_else(|| anyhow::anyhow!("artifact blob path unavailable"))?,
                Err(_) => {
                    let legacy = std::path::PathBuf::from(&row.file_path);
                    let root = self.storage_root().join("_artifacts");
                    let canonical = legacy.canonicalize().with_context(|| {
                        format!("artifact '{}' file could not be resolved", artifact.name)
                    })?;
                    let canonical_root = root.canonicalize().with_context(|| {
                        format!("artifact storage root `{}` unavailable", root.display())
                    })?;
                    if !canonical.starts_with(&canonical_root) {
                        anyhow::bail!("artifact '{}' path is outside storage root", artifact.name);
                    }
                    canonical
                }
            };
            let expected_sha = row.sha256.clone();
            let ws = workspace.clone();
            let packing = StopOnDrop::default();
            let stop = packing.stop();
            let artifact_name = artifact.name.clone();
            budget = run_blocking_archive_work("unpacking CI artifact archive", move || {
                let len = std::fs::metadata(&archive_path)
                    .map_err(|error| artifact_path_error("CI artifact", &archive_path, &error))?
                    .len();
                if len > max_archive {
                    anyhow::bail!(
                        "artifact '{artifact_name}' archive ({len} bytes) exceeds the \
                         {max_archive}-byte limit"
                    );
                }
                if let Some(expected) = expected_sha {
                    let actual = hash_archive(&archive_path, &stop).map_err(|error| {
                        artifact_path_error("CI artifact", &archive_path, &error)
                    })?;
                    if actual != expected {
                        anyhow::bail!(
                            "artifact '{artifact_name}' digest mismatch (expected {expected}, \
                             got {actual})"
                        );
                    }
                }
                rg_process::artifact_files::lay_within(
                    &archive_path,
                    &ws,
                    &into,
                    &mut budget,
                    &stop,
                )
                .with_context(|| format!("failed to unpack artifact '{artifact_name}'"))?;
                Ok(budget)
            })
            .await?;
            downloaded_names.push(artifact.name);
        }
        Ok(downloaded_names)
    }

    /// Copy a packed archive into blob storage and record the row that names
    /// it. On any failure after the bytes land, the blob is removed again: the
    /// row is the only handle on it, so a blob with no row is unreachable
    /// storage that no retention sweep walks.
    async fn store_artifact(
        &self,
        job_id: i64,
        attempt: Option<i64>,
        name: &str,
        archive: &std::path::Path,
    ) -> Result<Option<String>> {
        let archive_for_hash = archive.to_path_buf();
        let hashing = StopOnDrop::default();
        let hash_stop = hashing.stop();
        let (size, sha256) = run_blocking_archive_work("hashing CI artifact archive", move || {
            let size = std::fs::metadata(&archive_for_hash)
                .map_err(|error| {
                    artifact_path_error("CI artifact archive", &archive_for_hash, &error)
                })?
                .len() as i64;
            let sha256 = hash_archive(&archive_for_hash, &hash_stop).map_err(|error| {
                artifact_path_error("CI artifact archive", &archive_for_hash, &error)
            })?;
            Ok((size, sha256))
        })
        .await?;
        let policy = rg_db::ops::ci_retention_ops::get_policy(&self.db, self.repo_id).await;
        let expires_at = Some(rg_db::ops::ci_retention_ops::expires_after(
            policy?.artifact_retention_days,
        ));
        let storage = rg_core::blob_storage::LocalBlobStorage::new(self.storage_root());
        let created = match attempt {
            Some(attempt) => {
                rg_core::artifact::publish_from_file_for_running_job(
                    &self.db,
                    &storage,
                    self.repo_id,
                    job_id,
                    attempt,
                    name,
                    archive,
                    size,
                    Some(sha256),
                    expires_at,
                    &self.storage_limits,
                )
                .await?
            }
            None => {
                rg_core::artifact::publish_from_file(
                    &self.db,
                    &storage,
                    self.repo_id,
                    job_id,
                    name,
                    archive,
                    size,
                    Some(sha256),
                    expires_at,
                    &self.storage_limits,
                )
                .await?
            }
        };
        // M5 & Round 2 6a: warn on legacy end-of-job uploads too when an
        // artifact with the same name was already published in this pipeline.
        let warning = rg_db::ops::artifact_ops::existing_job_with_artifact_name(
            &self.db,
            self.pipeline_id,
            created.id,
            name,
        )
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(
                job_id,
                pipeline_id = self.pipeline_id,
                artifact = name,
                error = %format!("{error:#}"),
                "failed to check duplicate artifact names after publish"
            );
            None
        })
        .map(|other_job| {
            format!(
                "artifact '{name}' was already uploaded by job '{other_job}'; downloads will use \
                 the latest upload"
            )
        });
        Ok(warning)
    }
}

/// Run one complete synchronous archive phase without occupying a Tokio worker.
///
/// The operation owns every path and temporary-file handle it needs. Returning
/// its `Result` after the blocking task joins preserves the original IO errors,
/// while the outer context makes a panic or cancelled blocking task actionable.
async fn run_blocking_archive_work<T, F>(what: &'static str, operation: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T> + Send + 'static,
{
    run_blocking(operation)
        .await
        .with_context(|| format!("{what} blocking task failed"))?
}

/// Where a CI workspace lives, for the same reason as
/// [`rg_core::platform::fs::CI_CACHE_DIR_HINT`].
const WORKSPACE_DIR_HINT: &str =
    "CI workspaces live in `_ci_workspaces/<repo_id>/` next to the repository storage root; \
     that directory must be writable by the user running plombir-git";

/// One actionable line for a filesystem failure on a CI cache path.
///
/// The path is computed internally — the archive is named after a SHA-256 of
/// the cache key — so a bare `io::Error` reaching the job log names neither the
/// file that failed nor the directory an operator would have to fix. The remedy
/// is shared with the server half of the same directory (`rg-http`'s cache
/// endpoints), so one bind-mount never yields two different stories.
fn cache_path_error(what: &str, path: &std::path::Path, error: &std::io::Error) -> anyhow::Error {
    anyhow::anyhow!(
        "{}",
        rg_core::platform::fs::describe_path_error(
            what,
            path,
            error,
            rg_core::platform::fs::CI_CACHE_DIR_HINT
        )
    )
}

/// Best-effort removal of a cache archive we no longer want on disk.
///
/// The caller is already on an error path, so a failure here must not replace
/// the original error — but swallowing it silently is how an orphaned archive
/// keeps occupying the cache quota with nothing in the log to explain it.
fn remove_cache_archive(archive: &std::path::Path, why: &str) {
    if let Err(error) = std::fs::remove_file(archive) {
        if error.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(
                path = %archive.display(),
                %error,
                "failed to remove CI cache archive after {why}; the orphaned file stays on disk \
                 until cache retention reclaims it"
            );
        }
    }
}

/// Prefix used for runner-generated lines so they are distinguishable from the
/// job script's own output.
const JOB_NOTICE_PREFIX: &str = "[plombir-git] ";

/// How much of the end of an interrupted job's log is read for a notice that was
/// written there before.
const NOTICE_SEARCH_CHARS: i64 = 16 * 1024;

/// The embedded runner's live log: straight into the job's log, as streamed
/// pieces, and on to the hub.
struct EmbeddedLiveLog<'a> {
    db: &'a sea_orm::DatabaseConnection,
    job_id: i64,
    attempt: i64,
    /// The number of the piece it goes on with.
    next: i64,
    notifier: Option<&'a dyn rg_core::push_hooks::PushNotifier>,
}

impl rg_process::live_log::LiveSink for EmbeddedLiveLog<'_> {
    async fn send(&mut self, text: String) -> bool {
        let written =
            pipeline_ops::stream_job_log(self.db, self.job_id, self.attempt, self.next, &text)
                .await;
        match written {
            Ok(pipeline_ops::LiveLogPiece::Refused) => return false,
            Ok(_) => self.next += 1,
            Err(error) => {
                tracing::warn!(
                    job_id = self.job_id,
                    error = %format!("{error:#}"),
                    "a live log piece could not be written; the job's log shows when it ends"
                );
                return false;
            }
        }
        if let Some(notifier) = self.notifier {
            notifier.job_log(self.job_id, &text, false);
        }
        true
    }

    async fn end(&mut self, why: String) {
        // All the text that comes here is masked, so nothing is held.
        self.send(why).await;
    }
}

/// Append runner diagnostics to a job's captured output.
///
/// Notices are multi-line (an actionable path error carries a `hint:` line), so
/// every line is prefixed individually — a diagnostic that blends into script
/// output is one nobody reads.
/// Records each step of an embedded job on its row as it starts and ends.
///
/// A row that cannot be written costs the job page its progress, never the
/// job: the step has run either way, and the job's log carries it.
struct DbStepReporter<'a> {
    db: &'a DatabaseConnection,
    job_id: i64,
}

impl rg_process::ci_steps::StepReporter for DbStepReporter<'_> {
    async fn started(&mut self, number: usize) {
        self.write(&rg_db::ops::pipeline_step_ops::StepReport {
            number: i32::try_from(number).unwrap_or(i32::MAX),
            status: "running",
            conclusion: None,
            exit_code: None,
            log: None,
        })
        .await;
    }

    async fn finished(&mut self, result: &rg_process::ci_steps::StepResult) {
        self.write(&rg_db::ops::pipeline_step_ops::StepReport {
            number: i32::try_from(result.number).unwrap_or(i32::MAX),
            status: result.outcome.as_str(),
            conclusion: Some(result.conclusion.as_str()),
            exit_code: result.exit_code,
            log: Some(&result.log),
        })
        .await;
    }

    /// The embedded runner settles the job itself, once it has its result.
    fn job_ended(
        &mut self,
        _exit_code: i32,
        _outputs: &std::collections::BTreeMap<String, String>,
    ) {
    }
}

impl DbStepReporter<'_> {
    async fn write(&self, report: &rg_db::ops::pipeline_step_ops::StepReport<'_>) {
        match rg_db::ops::pipeline_step_ops::report_job_step(self.db, self.job_id, report).await {
            Ok(_) => {}
            Err(error) => tracing::warn!(
                job_id = self.job_id,
                step = report.number,
                error = %format!("{error:#}"),
                "failed to record a job step"
            ),
        }
    }
}

fn append_job_notices(mut log: String, notices: &[String]) -> String {
    if notices.is_empty() {
        return log;
    }
    if !log.is_empty() && !log.ends_with('\n') {
        log.push('\n');
    }
    for notice in notices {
        for line in notice.lines() {
            log.push_str(JOB_NOTICE_PREFIX);
            log.push_str(line);
            log.push('\n');
        }
    }
    log
}

/// Hex-encoded SHA-256 of a file's *contents*, streamed in bounded chunks so a
/// large cache archive is never buffered in memory just to be hashed.
/// The artifact declaration stored on the job row, as the publish path needs
/// it.
///
/// `None` means the job declared no artifact. An unreadable value is an error
/// rather than a `None`: the two used to be the same answer on the cache path,
/// and a job whose caching had silently turned itself off went green saying
/// nothing (see `poll_job`'s decode of the same columns).
fn artifact_spec(stored: Option<&str>) -> Result<Option<(String, Vec<String>)>> {
    let Some(stored) = stored else {
        return Ok(None);
    };
    #[derive(serde::Deserialize)]
    struct StoredArtifacts {
        name: String,
        paths: Vec<String>,
    }
    let spec: StoredArtifacts =
        serde_json::from_str(stored).context("invalid stored CI artifact declaration")?;
    if spec.paths.is_empty() {
        anyhow::bail!("stored CI artifact declaration names no paths");
    }
    Ok(Some((spec.name, spec.paths)))
}

enum PackOutcome {
    Packed,
    NoFiles(String),
}

/// Pack `paths`, resolved inside `workspace`, into a `tar` at `archive`,
/// writing the common-directory PAX header first.
fn pack_archive_with_options(
    workspace: &std::path::Path,
    paths: &[String],
    archive: &std::path::Path,
    most: Option<u64>,
    stop: &Stop,
    include_hidden_files: bool,
) -> Result<PackOutcome> {
    if let Some(parent) = archive.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| artifact_path_error("CI artifact directory", parent, &error))?;
    }
    let file = std::fs::File::create(archive)
        .map_err(|error| artifact_path_error("CI artifact archive", archive, &error))?;
    let file = Limited::new(file, most);
    let mut builder = rg_process::workspace_archive::WorkspaceArchive::new(workspace, file)?
        .stopped_by(stop)
        .include_hidden_files(include_hidden_files)
        .of_an_artifact(paths)?;
    let kept = builder
        .append_declared(paths)
        .context("failed to add to the CI artifact archive")?;
    builder
        .finish()
        .context("failed to finalize CI artifact archive")?;
    if let Some(why) = kept.is_no_artifact(paths) {
        return Ok(PackOutcome::NoFiles(why));
    }
    Ok(PackOutcome::Packed)
}

/// Typed empty-match outcome so callers can separate "no files matched"
/// (default `if-no-files-found: warn`) from real I/O or storage errors (M6).
#[derive(Debug)]
struct NoArtifactFiles(String);

impl std::fmt::Display for NoArtifactFiles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NoArtifactFiles {}

/// Pack `paths`, resolved inside `workspace`, into a `tar` at `archive`.
fn pack_archive_from(
    workspace: &std::path::Path,
    paths: &[String],
    archive: &std::path::Path,
    most: Option<u64>,
    stop: &Stop,
    include_hidden_files: bool,
) -> Result<()> {
    match pack_archive_with_options(workspace, paths, archive, most, stop, include_hidden_files)? {
        PackOutcome::Packed => Ok(()),
        PackOutcome::NoFiles(why) => Err(NoArtifactFiles(why).into()),
    }
}

/// The archive of a cache that is not saved yet; it goes with this value.
struct PackedCache {
    spool: tempfile::TempPath,
    size: i64,
    digest: String,
}

/// The staged archive of an artifact. Whether it was published or not, the
/// staging copy goes with this value: it is a second full copy of the artifact
/// that no row and no retention sweep would ever come back for.
struct PackedArtifact(std::path::PathBuf);

impl Drop for PackedArtifact {
    fn drop(&mut self) {
        remove_artifact_staging(&self.0);
    }
}

/// Drop a staging archive, reporting a failure rather than leaving an
/// artifact-sized file behind without a word.
fn remove_artifact_staging(archive: &std::path::Path) {
    match std::fs::remove_file(archive) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => tracing::warn!(
            archive = %archive.display(),
            error = %error,
            "failed to remove the staged CI artifact archive; it stays on disk with nothing pointing at it"
        ),
    }
}

/// One actionable line for a filesystem failure while publishing an artifact.
fn artifact_path_error(
    what: &str,
    path: &std::path::Path,
    error: &std::io::Error,
) -> anyhow::Error {
    anyhow::anyhow!(rg_core::platform::fs::describe_path_error(
        what,
        path,
        error,
        rg_core::platform::fs::BLOB_STORAGE_HINT,
    ))
}

fn hash_archive(path: &std::path::Path, stop: &Stop) -> std::io::Result<String> {
    use sha2::Digest;
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = sha2::Sha256::new();
    let mut buf = vec![0u8; 128 * 1024];
    loop {
        stop.check()?;
        let read = file.read(&mut buf)?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn cache_spec(
    key: Option<&str>,
    paths: Option<&str>,
    environment: &[(String, String)],
) -> Result<Option<(String, Vec<String>)>> {
    let (Some(key), Some(paths)) = (key, paths) else {
        return Ok(None);
    };
    let paths = serde_json::from_str(paths).context("invalid stored CI cache paths")?;
    cache_of(key, paths, environment).map(Some)
}

/// The cache `key` names in `environment`, with the paths kept under it.
fn cache_of(
    key: &str,
    paths: Vec<String>,
    environment: &[(String, String)],
) -> Result<(String, Vec<String>)> {
    let key = rg_process::cache_key::fill_cache_key(key, environment);
    rg_process::kept_files::check_cache(&key, &paths)
        .map_err(|error| anyhow::anyhow!("CI {error}"))?;
    Ok((key, paths))
}

fn is_reserved_ci_variable(name: &str) -> bool {
    rg_core::ci::is_builtin_ci_variable(name) || matches!(name, "HOME" | "PATH")
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{ConnectionTrait, NotSet, Set};

    #[allow(dead_code)]
    mod rust_source {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/support/rust_source.rs"
        ));
    }

    /// Saturating every runtime worker with archive work must not delay a
    /// cheap async task. Calling `operation` directly instead of through
    /// `spawn_blocking` makes the elapsed-time tooth fail after the release
    /// thread wakes both deliberately blocked operations.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cache_archive_work_does_not_occupy_async_workers() {
        use std::sync::{Arc, Barrier};
        use std::time::{Duration, Instant};

        const PARALLEL_ARCHIVES: usize = 2;
        let release = Arc::new(Barrier::new(PARALLEL_ARCHIVES + 1));
        let release_thread = {
            let release = Arc::clone(&release);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(250));
                release.wait();
            })
        };

        let started_at = Instant::now();
        let (operations, entered): (Vec<_>, Vec<_>) = (0..PARALLEL_ARCHIVES)
            .map(|marker| {
                let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
                let release = Arc::clone(&release);
                let operation = tokio::spawn(async move {
                    run_blocking_archive_work("testing CI cache archive", move || {
                        entered_tx
                            .send(())
                            .expect("test still awaits the archive start signal");
                        release.wait();
                        Ok(marker)
                    })
                    .await
                });
                (operation, entered_rx)
            })
            .unzip();

        for entered in entered {
            entered.await.expect("archive operation starts");
        }
        let cheap_task = tokio::spawn(async { tokio::task::yield_now().await });
        tokio::time::timeout(Duration::from_millis(100), cheap_task)
            .await
            .expect("a cheap async task was delayed by CI cache archive work")
            .expect("cheap async task joins");
        assert!(
            started_at.elapsed() < Duration::from_millis(200),
            "CI cache archive work occupied every async worker"
        );

        for (expected, operation) in operations.into_iter().enumerate() {
            assert_eq!(
                operation
                    .await
                    .expect("archive operation task joins")
                    .expect("archive operation succeeds"),
                expected
            );
        }
        release_thread.join().expect("release thread joins");
    }

    /// W5B-RR2: a blocking step that works on the pipeline takes its lock along.
    /// One handed to the runtime directly would go on without it, so there is
    /// none in this file.
    #[test]
    fn no_blocking_step_leaves_the_pipelines_lock_behind() {
        let source = include_str!("runner.rs");
        for function in ["prepare_workspace", "cleanup_workspace"] {
            let steps =
                rust_source::production_function_call_sites(source, function, &["run_blocking"]);
            assert_eq!(steps.len(), 1, "{function}: {steps:?}");
        }
        let production = rust_source::production_rust_code_only(source);
        for direct in ["spawn_blocking", "tokio::fs::"] {
            assert!(
                !production.contains(direct),
                "`{direct}` in the runner does not hold the pipeline's lock"
            );
        }
    }

    /// A green helper test is not enough: every production archive phase must
    /// actually put its synchronous traversal inside that helper's closure.
    #[test]
    fn embedded_runner_archive_phases_use_the_blocking_boundary() {
        let source = include_str!("runner.rs");

        for (function, blocking_calls) in [
            (
                "restore_cache_entry",
                &["hash_archive", "workspace_archive::unpack_cache"] as &[&str],
            ),
            ("pack_cache", &["pack_cache_archive", "hash_archive"]),
            ("pack_artifact", &["pack_archive_from"]),
            ("store_artifact", &["std::fs::metadata", "hash_archive"]),
        ] {
            let boundary = rust_source::production_function_call_sites(
                source,
                function,
                &["run_blocking_archive_work"],
            );
            assert_eq!(
                boundary.len(),
                1,
                "{function} must have one blocking archive boundary, found {boundary:?}"
            );

            for blocking_call in blocking_calls {
                let calls = rust_source::production_function_call_sites(
                    source,
                    function,
                    &[*blocking_call],
                );
                assert_eq!(
                    calls.len(),
                    1,
                    "{function} must make one `{blocking_call}` call, found {calls:?}"
                );
                assert!(
                    rust_source::call_site_contains(source, boundary[0], calls[0]),
                    "{function}'s `{blocking_call}` call is outside its blocking boundary"
                );
            }
        }
    }

    /// A job writes its workspace; this process packs it, and this process can
    /// read the whole instance. Symlinks pointing out of the workspace — a
    /// relative one as committed in a repository, an absolute one as a
    /// container creates at run time — must never reach either archive as the
    /// bytes they point at (card_79b1c2a906ec).
    #[cfg(unix)]
    #[test]
    fn embedded_packers_never_pack_what_a_symlink_points_at() {
        use std::os::unix::fs::symlink;
        const SECRET: &[u8] = b"embedded-runner-server-secret";

        let root = tempfile::tempdir().unwrap();
        // Archives land outside the tree under test: one written inside a
        // directory a followed link walks would grow by reading itself.
        let output = tempfile::tempdir().unwrap();
        let workspace = root.path().join("_ci_workspaces/1/1");
        let victim = root.path().join("victim.git");
        std::fs::create_dir_all(workspace.join("dist")).unwrap();
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::write(victim.join("config"), SECRET).unwrap();
        std::fs::write(workspace.join("dist/app.bin"), b"built").unwrap();
        symlink(
            "../../../../victim.git/config",
            workspace.join("dist/relative"),
        )
        .unwrap();
        symlink(victim.join("config"), workspace.join("dist/absolute")).unwrap();
        symlink("../../../victim.git", workspace.join("leak-relative")).unwrap();
        symlink(&victim, workspace.join("leak-absolute")).unwrap();

        let carries_secret = |archive: &std::path::Path| {
            let bytes = std::fs::read(archive).unwrap();
            bytes.windows(SECRET.len()).any(|window| window == SECRET)
        };
        type Packer =
            fn(&std::path::Path, &[String], &std::path::Path, Option<u64>, &Stop) -> Result<()>;
        let pack_artifact_default: Packer = |ws, paths, archive, most, stop| {
            pack_archive_from(ws, paths, archive, most, stop, true)
        };
        let packers: [(&str, Packer); 2] = [
            ("artifact", pack_artifact_default),
            ("cache", |ws, paths, archive, most, stop| {
                PipelineRunner::pack_cache_archive(
                    ws,
                    paths,
                    archive,
                    most,
                    stop,
                    &Default::default(),
                )
            }),
        ];
        for (what, pack) in packers {
            let archive = output.path().join(format!("{what}.tar"));
            pack(
                &workspace,
                &["dist".to_string()],
                &archive,
                None,
                &Stop::default(),
            )
            .unwrap_or_else(|error| panic!("{what}: dist must pack: {error:#}"));
            assert!(
                !carries_secret(&archive),
                "the {what} archive carries a file a symlink inside `dist` points at"
            );

            for (index, declared) in [
                "leak-relative",
                "leak-absolute",
                "leak-relative/config",
                "leak-absolute/config",
            ]
            .into_iter()
            .enumerate()
            {
                let archive = output.path().join(format!("{what}-{index}.tar"));
                let error = pack(
                    &workspace,
                    &[declared.to_string()],
                    &archive,
                    None,
                    &Stop::default(),
                )
                .expect_err("a declared path that resolves outside must be refused");
                assert!(
                    format!("{error:#}").contains("leaves the CI workspace"),
                    "{what} {declared}: {error:#}"
                );
                assert!(
                    !archive.exists() || !carries_secret(&archive),
                    "the {what} archive for `{declared}` carries the target's bytes"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_panicked_archive_task_keeps_its_operation_context() {
        let error = run_blocking_archive_work("hashing CI artifact archive", || -> Result<()> {
            panic!("injected archive panic")
        })
        .await
        .expect_err("a panicked blocking task must fail the caller");

        assert!(
            error
                .to_string()
                .contains("hashing CI artifact archive blocking task failed"),
            "JoinError lost the archive operation context: {error:#}"
        );
    }

    /// The runner is the second of the two CI-completion paths, and it built the
    /// same stripped context: a pipeline finishing under the embedded runner
    /// auto-merged a PR whose merge commit nobody was told about
    /// (card_85b8d59246b5).
    #[tokio::test]
    async fn a_wired_runner_hands_its_post_success_hooks_the_hub_and_smtp() {
        let (recorder, notifications) = crate::test_notifier::wiring();
        let db = rg_db::connect_with_pool(
            "sqlite::memory:",
            rg_db::TEST_CONNECT_TIMEOUT_SECS,
            rg_db::DEFAULT_IDLE_TIMEOUT_SECS,
            rg_db::DEFAULT_MAX_CONNECTIONS,
        )
        .await
        .unwrap();
        let mut runner =
            PipelineRunner::with_job_timeout(db, std::path::Path::new("/srv/repos"), 1, false, 731);
        assert_eq!(runner.job_timeout_secs, 731);
        runner.set_notifications(notifications);

        let context = runner.post_push_context(std::path::Path::new("/srv/repos"));

        let notifier = context
            .notifier
            .expect("a merge the embedded runner unblocks owes the same events as a REST merge");
        notifier.notify(9, "push", serde_json::json!({}));
        assert_eq!(recorder.events(), vec![(9, "push".to_string())]);
        assert!(context.smtp_config.is_some());
    }

    /// A pipeline that fails under the embedded runner tells the PR author
    /// through pools that carry the same hub (card_6abf2e3c4287).
    #[tokio::test]
    async fn a_wired_runner_announces_ci_failures_on_the_hub() {
        use rg_core::db::DbPools as _;

        let (recorder, notifications) = crate::test_notifier::wiring();
        let db = rg_db::connect_with_pool(
            "sqlite::memory:",
            rg_db::TEST_CONNECT_TIMEOUT_SECS,
            rg_db::DEFAULT_IDLE_TIMEOUT_SECS,
            rg_db::DEFAULT_MAX_CONNECTIONS,
        )
        .await
        .unwrap();
        let mut runner = PipelineRunner::new_local_only(
            db,
            std::path::Path::new("/srv/repos"),
            std::path::Path::new("/srv/repos/o/r.git"),
            1,
        );
        assert!(runner.notification_pools().notifier().is_none());
        runner.set_notifications(notifications);

        let pools = runner.notification_pools();
        let notifier = pools
            .notifier()
            .expect("a failed pipeline owes its author a live event");
        notifier.notify(4, "ci_failed", serde_json::json!({}));
        assert_eq!(recorder.events(), vec![(4, "ci_failed".to_string())]);
    }

    /// A merge the embedded runner unblocks — auto-merge, the merge queue —
    /// adopts a fork's LFS objects into the base repository, so the hooks it
    /// hands off must carry the same budget the runner was given, one hop
    /// down and in the CI wiring the merges read it from.
    #[tokio::test]
    async fn the_post_success_hooks_carry_the_runner_budget() {
        let db = rg_db::connect_with_pool(
            "sqlite::memory:",
            rg_db::TEST_CONNECT_TIMEOUT_SECS,
            rg_db::DEFAULT_IDLE_TIMEOUT_SECS,
            rg_db::DEFAULT_MAX_CONNECTIONS,
        )
        .await
        .unwrap();
        let mut runner = PipelineRunner::new_local_only(
            db,
            std::path::Path::new("/srv/repos"),
            std::path::Path::new("/srv/repos/o/r.git"),
            1,
        );
        let limits = rg_core::storage_quota::StorageLimits {
            repo_quota_bytes: Some(4096),
            ..Default::default()
        };
        runner.set_storage_limits(limits);

        let context = runner.post_push_context(std::path::Path::new("/srv/repos"));
        assert_eq!(context.storage_limits, limits);
        assert_eq!(context.pipeline_ci().storage_limits, limits);
    }

    /// The merge commit's pipeline runs through the engine the hooks carry, so
    /// its embedded runner must answer to the same `ci.runner_labels` and hear
    /// the same SIGTERM as the runner whose success triggered the merge.
    #[tokio::test]
    async fn the_post_success_hooks_carry_the_runner_labels_and_shutdown() {
        let db = rg_db::connect_with_pool(
            "sqlite::memory:",
            rg_db::TEST_CONNECT_TIMEOUT_SECS,
            rg_db::DEFAULT_IDLE_TIMEOUT_SECS,
            rg_db::DEFAULT_MAX_CONNECTIONS,
        )
        .await
        .unwrap();
        let mut runner = PipelineRunner::new_local_only(
            db,
            std::path::Path::new("/srv/repos"),
            std::path::Path::new("/srv/repos/o/r.git"),
            1,
        );
        runner.set_runner_labels(vec!["MY-GPU-BOX".into()]);
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        runner.set_shutdown(Some(shutdown_rx));
        let limits = rg_core::storage_quota::StorageLimits {
            repo_quota_bytes: Some(4096),
            ..Default::default()
        };
        runner.set_storage_limits(limits);
        let job_limits = rg_process::docker_job::JobLimits::default()
            .with_memory("ci.job_memory", "12g")
            .unwrap();
        runner.set_job_limits(job_limits.clone());
        let images = label_images(&[("my-gpu-box", "cuda:12")]);
        runner.set_label_images(images.clone());

        let engine = runner.engine_one_hop_down();
        let nested = crate::build_internal_runner(
            runner.db.clone(),
            std::path::Path::new("/srv/repos"),
            1,
            2,
            false,
            false,
            None,
            None,
            None,
            &engine,
        );
        assert_eq!(nested.runner_labels, vec!["MY-GPU-BOX".to_string()]);
        assert!(
            nested.hears_shutdown(),
            "the merge commit's runner must observe the process shutdown"
        );
        shutdown_tx.send(true).unwrap();
        assert!(nested.shutting_down());
        assert_eq!(nested.storage_limits, limits);
        assert_eq!(nested.label_images, images);
        assert_eq!(
            nested.job_limits, job_limits,
            "the merge commit's jobs must start under the operator's job limits, not the defaults"
        );
    }

    /// So must it read the workflows of the merge commit under the operator's
    /// `[ci] actions_*`, and start an agent run's job where `[agents]` allows it.
    #[tokio::test]
    async fn the_post_success_hooks_carry_the_actions_policy_and_the_agents_switch() {
        let db = rg_db::connect_with_pool(
            "sqlite::memory:",
            rg_db::TEST_CONNECT_TIMEOUT_SECS,
            rg_db::DEFAULT_IDLE_TIMEOUT_SECS,
            rg_db::DEFAULT_MAX_CONNECTIONS,
        )
        .await
        .unwrap();
        let policy = crate::actions::ActionsPolicy::default()
            .with_sources("ci.actions_sources", &["upstream".into()])
            .unwrap();
        let runner = crate::build_internal_runner(
            db,
            std::path::Path::new("/srv/repos"),
            1,
            1,
            false,
            false,
            None,
            None,
            None,
            &crate::CiEngine::new()
                .with_actions_policy(policy.clone())
                .with_agents_enabled(true),
        );
        let nested = runner.engine_one_hop_down();
        assert_eq!(nested.actions_policy(), &policy);
        assert!(nested.agents_enabled);
    }

    #[tokio::test]
    async fn execution_waits_for_and_drives_its_scoped_heartbeat() {
        let (heartbeat_sent, heartbeat_received) = tokio::sync::oneshot::channel();
        let mut heartbeat_sent = Some(heartbeat_sent);
        let execution = async {
            heartbeat_received
                .await
                .expect("the heartbeat loop must stay live with the execution");
            42
        };

        let output =
            with_job_heartbeat(execution, std::time::Duration::from_millis(1), move || {
                let heartbeat_sent = heartbeat_sent.take();
                async move {
                    if let Some(heartbeat_sent) = heartbeat_sent {
                        heartbeat_sent
                            .send(())
                            .expect("execution must still be waiting for heartbeat");
                    }
                    true
                }
            })
            .await;

        assert_eq!(output, Some(42));
    }

    /// The first heartbeat that says "not ours any more" ends the execution —
    /// dropped, not awaited — and the caller is told so.
    #[tokio::test]
    async fn a_heartbeat_that_disowns_the_job_drops_its_execution() {
        struct DropFlag(std::sync::Arc<std::sync::atomic::AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = DropFlag(dropped.clone());
        let execution = async move {
            let _flag = flag;
            std::future::pending::<()>().await;
        };
        let mut beats = 0;

        let output = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            with_job_heartbeat(execution, std::time::Duration::from_millis(1), || {
                beats += 1;
                let still_ours = beats < 3;
                async move { still_ours }
            }),
        )
        .await
        .expect("a disowned job must not keep its execution waiting");

        assert_eq!(output, None);
        assert_eq!(
            beats, 3,
            "the loop must stop at the first `false`, not before"
        );
        assert!(
            dropped.load(std::sync::atomic::Ordering::SeqCst),
            "the execution future outlived the disowning heartbeat"
        );
    }

    #[test]
    fn validates_environment_names_and_protects_runner_variables() {
        assert!(valid_environment_name("DEPLOY_TARGET_2"));
        assert!(!valid_environment_name("2TARGET"));
        assert!(!valid_environment_name("BAD-NAME"));
        assert!(is_reserved_ci_variable("CI_JOB_TOKEN"));
        assert!(is_reserved_ci_variable("CI_REPOSITORY"));
        assert!(is_reserved_ci_variable("CI_REPOSITORY_OWNER"));
        assert!(!is_reserved_ci_variable("PROJECT_MODE"));
    }

    #[test]
    fn masks_longest_secret_values_first() {
        assert_eq!(
            rg_core::auth::encryption::mask_values(
                "token=abcdef and abcd",
                &["abcd".into(), "abcdef".into()]
            ),
            "token=*** and ***"
        );
    }

    #[test]
    fn cache_config_resolves_variables_and_rejects_workspace_escape() {
        let env = vec![("CI_SHA".into(), "abc123".into())];
        let cache = cache_spec(Some("build-${CI_SHA}"), Some(r#"["target"]"#), &env)
            .unwrap()
            .unwrap();
        assert_eq!(cache.0, "build-abc123");
        assert!(cache_spec(Some("bad"), Some(r#"["../outside"]"#), &env).is_err());
    }

    /// card_787f94d4f679: `$NAME` and `${NAME}` give one key. `$CI` used to be
    /// filled into the start of `$CI_COMMIT_SHA`, so every commit shared the
    /// cache `true_COMMIT_SHA`. The external runner's half is
    /// `rg_runner::executor`, `a_cache_key_names_whole_variables`.
    #[test]
    fn a_cache_key_names_whole_variables() {
        let env = [
            ("CI", "true"),
            ("CI_COMMIT_SHA", "abc123"),
            ("DEPS", "of-$CI-${CI}"),
        ]
        .map(|(name, value)| (name.to_owned(), value.to_owned()));
        for (template, expected) in [
            ("deps-$CI_COMMIT_SHA", "deps-abc123"),
            ("deps-${CI_COMMIT_SHA}", "deps-abc123"),
            ("$CI/$CI_COMMIT_SHA-$CI", "true/abc123-true"),
            // What a variable holds is text, not a template.
            ("$DEPS", "of-$CI-${CI}"),
            ("${DEPS}", "of-$CI-${CI}"),
            // No such variable, or no name at all: the text as written.
            ("$CI_COMMIT/${CI_COMMIT}", "$CI_COMMIT/${CI_COMMIT}"),
            ("5$ $$ ${CI", "5$ $$ ${CI"),
        ] {
            let (key, _) = cache_spec(Some(template), Some(r#"["target"]"#), &env)
                .unwrap()
                .unwrap();
            assert_eq!(key, expected, "{template}");
        }
    }

    /// card_787f94d4f679: a server killed with `kill -9` never took its worktree
    /// back, so git still has it registered when the next process runs the job
    /// again. `git worktree add` refused that path, and the recovered pipeline
    /// failed before its first job. Killed inside `git worktree add` itself, the
    /// registration is locked as well.
    #[tokio::test]
    async fn a_job_runs_again_after_the_server_was_killed_with_its_workspace_in_place() {
        for (slug, during_the_checkout) in [("killed-job", false), ("killed-checkout", true)] {
            let temp = tempfile::tempdir().unwrap();
            let (runner, db, job) =
                runner_with_one_job(temp.path(), slug, "cat README.md", None, 60).await;

            // The first process: its workspace is in place, its job runs, and
            // nothing after that happens.
            runner.prepare_workspace().await.unwrap();
            assert!(
                rg_db::ops::pipeline_ops::start_job_if_active(&db, job.id, None)
                    .await
                    .unwrap()
            );
            if during_the_checkout {
                let registered = std::fs::read_dir(runner.repo_path.join(".git/worktrees"))
                    .unwrap()
                    .map(|entry| entry.unwrap().path())
                    .collect::<Vec<_>>();
                assert_eq!(registered.len(), 1, "{registered:?}");
                std::fs::write(registered[0].join("locked"), "initializing").unwrap();
            }

            // The next process.
            runner
                .run()
                .await
                .unwrap_or_else(|error| panic!("{slug}: {error:#}"));

            let finished = rg_db::ops::pipeline_ops::get_job(&db, job.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(finished.status, "success", "{slug}: {:?}", finished.log);
            assert!(
                finished
                    .log
                    .as_deref()
                    .unwrap_or_default()
                    .contains("workspace"),
                "{slug}: {:?}",
                finished.log
            );
            let left = rg_git::cli_gateway::global_gateway()
                .as_ref()
                .unwrap()
                .run(
                    &["worktree", "list", "--porcelain"],
                    Some(&runner.repo_path),
                )
                .unwrap()
                .stdout_str()
                .matches("worktree ")
                .count();
            assert_eq!(left, 1, "{slug}: a workspace outlived its run");
        }
    }

    /// A `PipelineRunner` wired to a migrated throwaway database and a repo
    /// path under `root`, so cache tests only spell out what they exercise.
    async fn cache_runner(root: &std::path::Path) -> PipelineRunner {
        let db = rg_db::connect_with_pool(
            &format!("sqlite://{}?mode=rwc", root.join("cache.db").display()),
            rg_db::TEST_CONNECT_TIMEOUT_SECS,
            rg_db::DEFAULT_IDLE_TIMEOUT_SECS,
            rg_db::DEFAULT_MAX_CONNECTIONS,
        )
        .await
        .unwrap();
        rg_db::run_migrations(&db).await.unwrap();
        let user = rg_db::ops::user_ops::create_user(
            &db,
            "cache-owner",
            "cache-owner@example.com",
            "unused",
            "Cache Owner",
        )
        .await
        .unwrap();
        let now = chrono::Utc::now();
        let repository = rg_db::ops::repo_ops::create(
            &db,
            rg_db::entities::repository::ActiveModel {
                id: NotSet,
                owner_id: Set(user.id),
                name: Set("repo".into()),
                description: Set(None),
                is_private: Set(true),
                default_branch: Set("main".into()),
                fork_id: Set(None),
                stars_count: Set(0),
                forks_count: Set(0),
                org_id: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
                deleted_at: Set(None),
                origin_repo_id: Set(None),
            },
        )
        .await
        .unwrap();
        cache_runner_on(db, root, repository.id, "refs/heads/main").await
    }

    /// The embedded runner's half of ADR-0001 D8 on a live daemon: an agent
    /// run's job reaches the one host its allowlist names through the proxy,
    /// nothing directly, and the proxy and its network go with the job. The
    /// external runner's own test (`rg-runner/tests/agent_egress_live.rs`)
    /// covers the rest of the bypasses on the same mechanism.
    ///
    /// The proxy image is built from a `plombir-git-runner` binary of this
    /// tree: `PLOMBIR_GIT_RUNNER_BIN`, or `target/debug/plombir-git-runner`
    /// once `cargo build -p rg-runner` (or that crate's tests) built it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "needs a Docker daemon, the alpine:3 and ubuntu:24.04 images and a plombir-git-runner build"]
    async fn the_embedded_runner_holds_an_agent_job_to_its_allowlist() {
        fn docker(args: &[&str]) -> String {
            let output = std::process::Command::new("docker")
                .args(args)
                .output()
                .expect("docker runs");
            assert!(
                output.status.success(),
                "docker {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        }
        let binary = std::env::var_os("PLOMBIR_GIT_RUNNER_BIN")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../target/debug/plombir-git-runner")
            });
        assert!(
            binary.is_file(),
            "no runner binary at {}: run `cargo build -p rg-runner` first or set \
             PLOMBIR_GIT_RUNNER_BIN",
            binary.display()
        );
        let context = tempfile::tempdir().unwrap();
        std::fs::copy(&binary, context.path().join("plombir-git-runner")).unwrap();
        std::fs::write(
            context.path().join("Dockerfile"),
            "FROM ubuntu:24.04\nCOPY plombir-git-runner /usr/local/bin/plombir-git-runner\n",
        )
        .unwrap();
        let image = format!("plombir-egress-embedded-test:{}", std::process::id());
        docker(&[
            "build",
            "-q",
            "-t",
            &image,
            context.path().to_str().unwrap(),
        ]);

        let target = format!("plombir-egress-embedded-target-{}", std::process::id());
        docker(&[
            "run",
            "-d",
            "--name",
            &target,
            "alpine:3",
            "sh",
            "-c",
            "while true; do printf 'HTTP/1.1 200 OK\\r\\nContent-Length: 7\\r\\n\
             Connection: close\\r\\n\\r\\nreached' | nc -l -p 8080 >/dev/null; done",
        ]);
        let mut ip = String::new();
        for _ in 0..100 {
            ip = docker(&[
                "inspect",
                "--format",
                "{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}",
                &target,
            ]);
            if ip.parse::<std::net::IpAddr>().is_ok() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }

        let temp = tempfile::tempdir().unwrap();
        let mut runner = cache_runner(temp.path()).await;
        runner.docker_enabled = true;
        let policy = rg_process::egress::EgressPolicy {
            allow: vec![format!("{ip}:8080")],
            proxy_image: image.clone(),
        };
        let script = format!(
            "set +e\n\
             echo \"proxied: $(wget -q -T 10 -O- http://{ip}:8080/ 2>&1)\"\n\
             echo \"direct: $(wget -q -T 5 -Y off -O- http://{ip}:8080/ 2>&1)\"\n\
             echo \"refused: $(wget -q -T 10 -O- http://example.com/ 2>&1)\"\n"
        );
        let job_id = 9_000_001;
        let outcome = runner
            .run_job_docker(
                job_id,
                &script,
                "alpine:3",
                &[],
                &[],
                rg_process::live_log::LiveOutput::channel().0,
                Some(&policy),
                Default::default(),
            )
            .await;
        let _removed = std::process::Command::new("docker")
            .args(["rm", "-f", &target])
            .output();
        let _untagged = std::process::Command::new("docker")
            .args(["rmi", &image])
            .output();
        let (code, log) = outcome.unwrap();
        eprintln!("job exited {code}:\n{log}");
        assert_eq!(code, 0, "{log}");
        let line = |key: &str| {
            log.lines()
                .find(|line| line.starts_with(&format!("{key}:")))
                .unwrap_or_else(|| panic!("no {key} line: {log}"))
                .to_string()
        };
        assert!(line("proxied").contains("reached"), "{log}");
        assert!(!line("direct").contains("reached"), "{log}");
        assert!(line("refused").contains("403"), "{log}");
        let owner = runner.job_container_name(job_id);
        assert_eq!(
            docker(&[
                "network",
                "ls",
                "-q",
                "--filter",
                &format!("name={owner}-net")
            ]),
            "",
            "the job's network outlived it"
        );
    }

    /// card_600f3ff95612, the embedded runner's half on a live daemon: the script runs in
    /// an image with an `ENTRYPOINT` of its own, and one without a shell is named as such.
    /// `rg-runner/tests/image_entrypoint_live.rs` is the external runner's.
    #[tokio::test]
    #[ignore = "needs a Docker daemon that builds images and the alpine:3.20 image"]
    async fn the_embedded_runner_runs_the_script_and_not_the_entrypoint_of_the_image() {
        let temp = tempfile::tempdir().unwrap();
        let mut runner = cache_runner(temp.path()).await;
        runner.docker_enabled = true;
        let cases = [
            (
                "own",
                "FROM alpine:3.20\nENTRYPOINT [\"/bin/echo\", \"the entrypoint\"]\n",
                (0, "ran\n"),
            ),
            (
                "bare",
                "FROM scratch\nCOPY Dockerfile /file\n",
                (
                    127,
                    "[plombir-git-runner] The job did not start: its image has no `sh`",
                ),
            ),
        ];
        for (number, (name, dockerfile, (code, said))) in cases.into_iter().enumerate() {
            let context = tempfile::tempdir().unwrap();
            std::fs::write(context.path().join("Dockerfile"), dockerfile).unwrap();
            let image = format!("plombir-entrypoint-embedded:{name}-{}", std::process::id());
            let built = std::process::Command::new("docker")
                .args(["build", "-q", "-t", &image])
                .arg(context.path())
                .output()
                .unwrap();
            let error = String::from_utf8_lossy(&built.stderr);
            assert!(built.status.success(), "{error}");
            let outcome = runner
                .run_job_docker(
                    9_100_000 + number as i64,
                    "echo ran",
                    &image,
                    &[],
                    &[],
                    rg_process::live_log::LiveOutput::channel().0,
                    None,
                    Default::default(),
                )
                .await;
            let _removed = std::process::Command::new("docker")
                .args(["rmi", &image])
                .output();
            let (exit_code, log) = outcome.unwrap();
            assert_eq!(exit_code, code, "{name}: {log}");
            assert!(log.contains(said), "{name}: {log}");
            assert!(!log.contains("the entrypoint"), "{name}: {log}");
        }
    }

    /// Turn the pipeline `runner` carries into an agent run's: a bot of the
    /// repository's owner with a model key, its run and the first attempt.
    async fn carry_an_agent_run(
        runner: &PipelineRunner,
        encryption_key: &str,
    ) -> (
        rg_db::entities::agent_run::Model,
        rg_db::entities::agent_run_attempt::Model,
    ) {
        use sea_orm::{ActiveModelTrait as _, EntityTrait as _};

        let owner = rg_db::ops::repo_ops::find_by_id(&runner.db, runner.repo_id)
            .await
            .unwrap()
            .unwrap()
            .owner_id;
        let bot = rg_core::user::bots::create_bot(
            &runner.db,
            rg_core::user::service::LdapDirectories {
                encryption_key: "test-encryption-key",
                transport_policy: &Default::default(),
            },
            owner,
            "carried-agent",
            None,
        )
        .await
        .unwrap();
        rg_core::agent::profile::save(
            &runner.db,
            &rg_core::auth::encryption::derive_key(encryption_key),
            &bot,
            rg_core::agent::profile::ProfileUpdate {
                enabled: true,
                preset: "claude_code".into(),
                image: Some("ghcr.io/acme/agent:1".into()),
                command: None,
                runner_tags: None,
                model_key: rg_core::agent::profile::ModelKey::Set("sk-model-0123456789".into()),
                timeout_secs: Some(600),
                max_runs_per_day: None,
                max_iterations: None,
                can_create_issues: false,
                max_issues_per_run: None,
                egress_allow: Vec::new(),
                repository_ids: vec![runner.repo_id],
            },
        )
        .await
        .unwrap();
        let mut pipeline: rg_db::entities::pipeline::ActiveModel =
            rg_db::entities::pipeline::Entity::find_by_id(runner.pipeline_id)
                .one(&runner.db)
                .await
                .unwrap()
                .unwrap()
                .into();
        pipeline.trigger_type = Set(rg_core::ci::AGENT_RUN_EVENT.to_string());
        pipeline.update(&runner.db).await.unwrap();
        let run = rg_db::entities::agent_run::ActiveModel {
            bot_id: Set(bot.id),
            repository_id: Set(runner.repo_id),
            iteration: Set(1),
            triggered_by: Set(owner),
            trigger_key: Set("test:carried-agent".into()),
            status: Set("queued".into()),
            active: Set(Some(true)),
            write_ref_prefix: Set(Some("refs/heads/agent/carried-agent/".into())),
            commit_sha: Set(Some("0".repeat(40))),
            created_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(&runner.db)
        .await
        .unwrap();
        let attempt = rg_db::entities::agent_run_attempt::ActiveModel {
            run_id: Set(run.id),
            attempt: Set(1),
            pipeline_id: Set(Some(runner.pipeline_id)),
            created_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(&runner.db)
        .await
        .unwrap();
        (run, attempt)
    }

    /// card_002f31f9cd1d: a pipeline of an agent run that was queued before
    /// the administrator switched agents off, and is resumed after the restart,
    /// is handed no key and no token. A runner nobody told that agents are on
    /// is one where they are off; an ordinary job it prepares as ever.
    #[tokio::test]
    async fn an_agent_run_job_is_handed_nothing_where_agents_are_switched_off() {
        use sea_orm::EntityTrait as _;

        let temp = tempfile::tempdir().unwrap();
        let mut runner = cache_runner(temp.path()).await;
        let encryption_key = "runner-at-rest-encryption-key";
        runner.set_encryption_key(encryption_key.into());
        runner.set_oidc_token_url("https://forge.example/api/v1/ci/oidc/token".into());
        runner.docker_enabled = true;
        let read = || runner.job_environment(None, None, None, None, DEFAULT_CI_TOKEN_SCOPES);
        read().await.expect("an ordinary job is prepared");

        let (run, _) = carry_an_agent_run(&runner, encryption_key).await;
        let refused = read()
            .await
            .expect_err("an agent job was prepared where agents are switched off");
        assert!(
            format!("{refused:#}").contains("switched off on this server"),
            "{refused:#}"
        );
        assert!(
            rg_db::entities::access_token::Entity::find()
                .all(&runner.db)
                .await
                .unwrap()
                .is_empty(),
            "a token was stored for a job that was not started"
        );
        let run = rg_db::entities::agent_run::Entity::find_by_id(run.id)
            .one(&runner.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(run.status, "queued");
    }

    /// ADR-0001 D2, D5 (card_47195d097b79): a job of an agent run's pipeline
    /// is handed none of the repository's secrets — not even masked into its
    /// log list, since it never reads them — and exactly the bot's model key
    /// and a token minted for its attempt, both masked. The same job under
    /// `push` gets the secret, so the difference is the event's doing.
    #[tokio::test]
    async fn an_agent_run_job_is_handed_its_key_and_token_and_no_secret() {
        use sea_orm::{
            ActiveModelTrait as _, ColumnTrait as _, EntityTrait as _, QueryFilter as _,
        };

        let temp = tempfile::tempdir().unwrap();
        let mut runner = cache_runner(temp.path()).await;
        let encryption_key = "runner-at-rest-encryption-key";
        runner.set_encryption_key(encryption_key.into());
        runner.set_oidc_token_url("https://forge.example/api/v1/ci/oidc/token".into());
        runner.docker_enabled = true;
        runner.set_agents_enabled(true);
        let key = rg_core::auth::encryption::derive_key(encryption_key);
        let owner = rg_db::ops::repo_ops::find_by_id(&runner.db, runner.repo_id)
            .await
            .unwrap()
            .unwrap()
            .owner_id;
        let encrypted = rg_core::auth::encryption::encrypt("repo-value", &key).unwrap();
        rg_db::ops::ci_secret_ops::upsert(
            &runner.db,
            runner.repo_id,
            None,
            "REPO_KEY",
            &encrypted,
            owner,
        )
        .await
        .unwrap();

        let read = || async {
            runner
                .job_environment(
                    Some("minted-ci-job-token"),
                    None,
                    None,
                    None,
                    DEFAULT_CI_TOKEN_SCOPES,
                )
                .await
        };
        let (variables, masked, _, _) = read().await.unwrap();
        assert!(variables
            .iter()
            .any(|(name, value)| name == "REPO_KEY" && value == "repo-value"));
        assert!(masked.contains(&"repo-value".to_string()));
        // Any other pipeline's job holds a job token and where to exchange it.
        for name in ["CI_JOB_TOKEN", "CI_OIDC_TOKEN_URL"] {
            assert!(variables.iter().any(|(key, _)| key == name), "{name}");
        }

        // Turn the pipeline into an agent run's: a bot with a key, its run and
        // the attempt this pipeline carries.
        let bot = rg_core::user::bots::create_bot(
            &runner.db,
            rg_core::user::service::LdapDirectories {
                encryption_key: "test-encryption-key",
                transport_policy: &Default::default(),
            },
            owner,
            "cache-agent",
            None,
        )
        .await
        .unwrap();
        rg_db::ops::repo_collaborator_ops::create(
            &runner.db,
            rg_db::entities::repo_collaborator::ActiveModel {
                repo_id: Set(runner.repo_id),
                user_id: Set(bot.id),
                permission: Set("write".to_string()),
                created_at: Set(chrono::Utc::now()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        rg_core::agent::profile::save(
            &runner.db,
            &key,
            &bot,
            rg_core::agent::profile::ProfileUpdate {
                enabled: true,
                preset: "claude_code".into(),
                image: Some("ghcr.io/acme/agent:1".into()),
                command: None,
                runner_tags: None,
                model_key: rg_core::agent::profile::ModelKey::Set("sk-model-0123456789".into()),
                timeout_secs: Some(600),
                max_runs_per_day: None,
                max_iterations: None,
                can_create_issues: false,
                max_issues_per_run: None,
                egress_allow: Vec::new(),
                repository_ids: vec![runner.repo_id],
            },
        )
        .await
        .unwrap();
        let pipeline = rg_db::entities::pipeline::Entity::find_by_id(runner.pipeline_id)
            .one(&runner.db)
            .await
            .unwrap()
            .unwrap();
        let mut agent_run: rg_db::entities::pipeline::ActiveModel = pipeline.into();
        agent_run.trigger_type = Set(rg_core::ci::AGENT_RUN_EVENT.to_string());
        agent_run.update(&runner.db).await.unwrap();
        let run = rg_db::entities::agent_run::ActiveModel {
            bot_id: Set(bot.id),
            repository_id: Set(runner.repo_id),
            iteration: Set(1),
            triggered_by: Set(owner),
            trigger_key: Set("test:cache-agent".into()),
            status: Set("queued".into()),
            active: Set(Some(true)),
            write_ref_prefix: Set(Some("refs/heads/agent/cache-agent/".into())),
            commit_sha: Set(Some("0".repeat(40))),
            task: Set(Some("# Task".into())),
            created_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(&runner.db)
        .await
        .unwrap();
        let attempt = rg_db::entities::agent_run_attempt::ActiveModel {
            run_id: Set(run.id),
            attempt: Set(1),
            pipeline_id: Set(Some(runner.pipeline_id)),
            created_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(&runner.db)
        .await
        .unwrap();

        let (variables, masked, _, egress) = read().await.unwrap();
        // The job's network is the run's allowlist (ADR-0001 D8), and the
        // proxy is the instance's own image.
        let egress = egress.expect("an agent run's job carries its network policy");
        let allow = rg_process::egress::AllowList::parse(&egress.allow).unwrap();
        assert!(
            allow.admits("registry.npmjs.org", 443),
            "{:?}",
            egress.allow
        );
        assert!(!allow.admits("example.com", 443), "{:?}", egress.allow);
        assert_eq!(
            egress.proxy_image,
            rg_core::agent::egress::default_proxy_image()
        );
        let env: std::collections::BTreeMap<_, _> = variables.into_iter().collect();
        assert_eq!(
            env.get("REPO_KEY"),
            None,
            "an agent run's job was handed a CI secret"
        );
        assert!(
            !masked.contains(&"repo-value".to_string()),
            "it read the secret to mask it"
        );
        // Its attempt's token is its only credential: a job token would speak
        // for the pipeline's ref (`rg_core::ci::receives_ci_secrets`).
        for name in ["CI_JOB_TOKEN", "CI_OIDC_TOKEN_URL"] {
            assert_eq!(env.get(name), None, "an agent run's job was handed {name}");
        }
        assert_eq!(
            env.get("PLOMBIR_MODEL_KEY").map(String::as_str),
            Some("sk-model-0123456789")
        );
        assert_eq!(
            env.get("ANTHROPIC_API_KEY").map(String::as_str),
            Some("sk-model-0123456789"),
            "the preset's CLI reads the key by its own name"
        );
        let token = env
            .get("PLOMBIR_AGENT_TOKEN")
            .expect("the run token")
            .clone();
        assert!(masked.contains(&token) && masked.contains(&"sk-model-0123456789".to_string()));
        assert_eq!(
            env.get("PLOMBIR_REPO_URL").map(String::as_str),
            Some("https://forge.example/cache-owner/repo.git")
        );
        assert_eq!(
            env.get("PLOMBIR_MCP_URL").map(String::as_str),
            Some("https://forge.example/api/v1/mcp")
        );
        assert_eq!(env.get("PLOMBIR_TASK").map(String::as_str), Some("# Task"));
        let stored = rg_db::entities::access_token::Entity::find()
            .filter(rg_db::entities::access_token::Column::AgentRunAttemptId.eq(attempt.id))
            .all(&runner.db)
            .await
            .unwrap();
        assert_eq!(stored.len(), 1, "the attempt's token is stored once");
        assert_eq!(stored[0].token_hash, rg_db::token_digest(&token));
        let running = rg_db::entities::agent_run::Entity::find_by_id(run.id)
            .one(&runner.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(running.status, "running");

        // Handed out again: the earlier token is gone, the new one stands.
        let (again, _, _, _) = read().await.unwrap();
        let second = again
            .into_iter()
            .find(|(name, _)| name == "PLOMBIR_AGENT_TOKEN")
            .unwrap()
            .1;
        assert_ne!(second, token);
        let stored = rg_db::entities::access_token::Entity::find()
            .filter(rg_db::entities::access_token::Column::AgentRunAttemptId.eq(attempt.id))
            .all(&runner.db)
            .await
            .unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].token_hash, rg_db::token_digest(&second));

        // A finished attempt gets nothing, with the reason.
        let mut finished: rg_db::entities::agent_run_attempt::ActiveModel = attempt.into();
        finished.finished_at = Set(Some(chrono::Utc::now()));
        finished.update(&runner.db).await.unwrap();
        let refused = read().await.expect_err("a finished attempt was handed out");
        assert!(format!("{refused:#}").contains("has ended"), "{refused:#}");

        // And never without Docker: the command would run on this host. Back
        // on a fresh attempt, so Docker is the only thing it lacks.
        let fresh = rg_db::entities::agent_run_attempt::ActiveModel {
            run_id: Set(run.id),
            attempt: Set(2),
            pipeline_id: Set(Some(runner.pipeline_id)),
            created_at: Set(chrono::Utc::now()),
            ..Default::default()
        };
        rg_db::entities::agent_run_attempt::Entity::update_many()
            .col_expr(
                rg_db::entities::agent_run_attempt::Column::PipelineId,
                sea_orm::sea_query::Expr::value(Option::<i64>::None),
            )
            .exec(&runner.db)
            .await
            .unwrap();
        fresh.insert(&runner.db).await.unwrap();
        assert!(read().await.is_ok(), "the fresh attempt is not handed out");
        let mut runner = runner;
        runner.docker_enabled = false;
        let refused = runner
            .job_environment(None, None, None, None, DEFAULT_CI_TOKEN_SCOPES)
            .await
            .expect_err("an agent job was prepared for the host");
        assert!(format!("{refused:#}").contains("Docker"), "{refused:#}");
    }

    /// PR #16: the embedded runner hands a job the repository-wide secrets,
    /// plus its own environment's when it declares one, and the environment's
    /// value of a name both scopes set.
    #[tokio::test]
    async fn a_job_reads_only_its_own_environment_scope() {
        use sea_orm::ActiveModelTrait as _;

        let temp = tempfile::tempdir().unwrap();
        let mut runner = cache_runner(temp.path()).await;
        let encryption_key = "runner-at-rest-encryption-key";
        runner.set_encryption_key(encryption_key.into());
        let key = rg_core::auth::encryption::derive_key(encryption_key);
        let now = chrono::Utc::now();
        let mut environments = Vec::new();
        for name in ["staging", "production"] {
            let environment = rg_db::entities::ci_environment::ActiveModel {
                repo_id: Set(runner.repo_id),
                name: Set(name.into()),
                protected: Set(false),
                required_approvals: Set(0),
                allowed_approver_ids: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            }
            .insert(&runner.db)
            .await
            .unwrap();
            environments.push(environment.id);
        }
        let (staging, production) = (environments[0], environments[1]);
        let owner = rg_db::ops::repo_ops::find_by_id(&runner.db, runner.repo_id)
            .await
            .unwrap()
            .unwrap()
            .owner_id;
        for (environment, name, value) in [
            (None, "DEPLOY_TOKEN", "repository-deploy"),
            (None, "REPO_KEY", "repo-value"),
            (Some(staging), "STAGING_KEY", "staging-value"),
            (Some(production), "DEPLOY_TOKEN", "production-deploy"),
        ] {
            let encrypted = rg_core::auth::encryption::encrypt(value, &key).unwrap();
            rg_db::ops::ci_secret_ops::upsert(
                &runner.db,
                runner.repo_id,
                environment,
                name,
                &encrypted,
                owner,
            )
            .await
            .unwrap();
        }

        let read = |environment: Option<i64>| {
            let runner = &runner;
            async move {
                let (variables, _, _, _) = runner
                    .job_environment(None, None, environment, None, DEFAULT_CI_TOKEN_SCOPES)
                    .await
                    .unwrap();
                variables
                    .into_iter()
                    .filter(|(name, _)| name.ends_with("_KEY") || name == "DEPLOY_TOKEN")
                    .collect::<std::collections::BTreeMap<_, _>>()
            }
        };
        let pairs = |items: &[(&str, &str)]| {
            items
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect::<std::collections::BTreeMap<_, _>>()
        };
        assert_eq!(
            read(None).await,
            pairs(&[
                ("DEPLOY_TOKEN", "repository-deploy"),
                ("REPO_KEY", "repo-value")
            ])
        );
        assert_eq!(
            read(Some(staging)).await,
            pairs(&[
                ("DEPLOY_TOKEN", "repository-deploy"),
                ("REPO_KEY", "repo-value"),
                ("STAGING_KEY", "staging-value"),
            ])
        );
        assert_eq!(
            read(Some(production)).await,
            pairs(&[
                ("DEPLOY_TOKEN", "production-deploy"),
                ("REPO_KEY", "repo-value")
            ])
        );

        // card_e42a6d0af271: an Actions job that names one secret gets that
        // one, and every value is still masked.
        let scope = std::collections::BTreeSet::from(["REPO_KEY".to_string()]);
        let (variables, masked, _, _) = runner
            .job_environment(
                None,
                None,
                Some(staging),
                Some(&scope),
                DEFAULT_CI_TOKEN_SCOPES,
            )
            .await
            .unwrap();
        let secrets: std::collections::BTreeMap<_, _> = variables
            .into_iter()
            .filter(|(name, _)| name.ends_with("_KEY") || name == "DEPLOY_TOKEN")
            .collect();
        assert_eq!(secrets, pairs(&[("REPO_KEY", "repo-value")]));
        for value in ["repository-deploy", "repo-value", "staging-value"] {
            assert!(
                masked.iter().any(|masked| masked == value),
                "{value} unmasked"
            );
        }
    }

    /// card_a6f59b3d45f5: only a token that may be exchanged for a workload
    /// identity is told where — an Actions job whose `permissions:` did not
    /// ask for `id-token: write` is not.
    #[tokio::test]
    async fn the_oidc_address_reaches_only_a_job_whose_token_may_use_it() {
        let temp = tempfile::tempdir().unwrap();
        let mut runner = cache_runner(temp.path()).await;
        runner.set_oidc_token_url("https://forge.example/api/v1/ci/oidc/token".into());
        for (scopes, expected) in [
            (rg_core::ci::NATIVE_JOB_TOKEN_SCOPES, true),
            (rg_core::ci::DEFAULT_ACTIONS_JOB_TOKEN_SCOPES, false),
            ("repo:read id-token:write", true),
        ] {
            let (environment, _, _, _) = runner
                .job_environment(None, None, None, None, scopes)
                .await
                .unwrap();
            assert_eq!(
                environment
                    .iter()
                    .any(|(name, _)| name == "CI_OIDC_TOKEN_URL"),
                expected,
                "{scopes}"
            );
        }
    }

    /// card_a79579f79c29: a name the runner keeps for itself is dropped and
    /// named, never a reason to fail the job, and the runner's own value wins.
    #[tokio::test]
    async fn reserved_and_invalid_job_variables_are_ignored_by_name() {
        let temp = tempfile::tempdir().unwrap();
        let runner = cache_runner(temp.path()).await;
        let (environment, _, ignored, _) = runner
            .job_environment(
                None,
                Some(r#"{"CI":"false","CI_JOB_TOKEN":"forged","BAD-NAME":"x","DEPLOY":"prod"}"#),
                None,
                None,
                DEFAULT_CI_TOKEN_SCOPES,
            )
            .await
            .unwrap();
        assert_eq!(ignored, ["BAD-NAME", "CI", "CI_JOB_TOKEN"]);
        let value = |name: &str| {
            environment
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
        };
        assert_eq!(value("CI"), Some("true"));
        assert_eq!(value("DEPLOY"), Some("prod"));
        assert_eq!(value("CI_JOB_TOKEN"), None);
        assert_eq!(value("BAD-NAME"), None);
    }

    /// card_372a240bf59d: a scheduled run hands its job the entry that fired
    /// as `CI_EVENT_SCHEDULE` — what `${{ github.event.schedule }}` becomes —
    /// and a run under any other event has no such variable.
    #[tokio::test]
    async fn a_scheduled_job_reads_the_entry_that_fired() {
        let temp = tempfile::tempdir().unwrap();
        let pushed = cache_runner(temp.path()).await;
        let scheduled = pipeline_ops::create_pipeline_row(
            &pushed.db,
            pipeline_ops::NewPipeline {
                repo_id: pushed.repo_id,
                commit_sha: &"0".repeat(40),
                ref_name: "refs/heads/main",
                trigger_type: rg_core::ci::SCHEDULE_EVENT,
                triggered_by: None,
                concurrency_group: None,
                dispatch_inputs: None,
                base_branch: None,
                head_branch: None,
                previous_sha: None,
                schedule: Some(("nightly.yml", "0 3 * * *")),
                run_name: None,
            },
        )
        .await
        .unwrap();
        let mut runner = PipelineRunner::new_local_only(
            pushed.db.clone(),
            &temp.path().join("repos"),
            &temp.path().join("repos/owner/repo.git"),
            scheduled.id,
        );
        runner.set_repo_id(pushed.repo_id);

        let variable = |environment: &[(String, String)]| {
            environment
                .iter()
                .find(|(name, _)| name == "CI_EVENT_SCHEDULE")
                .map(|(_, value)| value.clone())
        };
        let (environment, _, _, _) = runner
            .job_environment(None, None, None, None, DEFAULT_CI_TOKEN_SCOPES)
            .await
            .unwrap();
        assert_eq!(variable(&environment).as_deref(), Some("0 3 * * *"));
        assert_eq!(
            environment
                .iter()
                .find(|(name, _)| name == "CI_EVENT")
                .map(|(_, value)| value.as_str()),
            Some("schedule")
        );
        let (environment, _, _, _) = pushed
            .job_environment(None, None, None, None, DEFAULT_CI_TOKEN_SCOPES)
            .await
            .unwrap();
        assert_eq!(variable(&environment), None);
    }

    /// A runner for a pipeline on `ref_name` of `repo_id`, in `db`.
    async fn cache_runner_on(
        db: DatabaseConnection,
        root: &std::path::Path,
        repo_id: i64,
        ref_name: &str,
    ) -> PipelineRunner {
        let pipeline =
            pipeline_ops::create_pipeline(&db, repo_id, &"0".repeat(40), ref_name, "push", None)
                .await
                .unwrap();
        let repo_path = root.join("repos/owner/repo.git");
        std::fs::create_dir_all(&repo_path).unwrap();
        let mut runner =
            PipelineRunner::new_local_only(db, &root.join("repos"), &repo_path, pipeline.id);
        runner.set_repo_id(repo_id);
        runner
    }

    /// Run a job of steps, each a script, for `ref_name` on this machine: its exit
    /// code and its log.
    #[cfg(unix)]
    async fn run_scripts(
        runner: &PipelineRunner,
        ref_name: &str,
        scripts: &[String],
    ) -> (i32, String) {
        let limits = runner.storage_limits;
        let mut runner = cache_runner_on(
            runner.db.clone(),
            runner.storage_root().parent().unwrap(),
            runner.repo_id,
            ref_name,
        )
        .await;
        runner.set_storage_limits(limits);
        let workspace = runner.workspace_path();
        std::fs::create_dir_all(&workspace).unwrap();
        let steps: Vec<rg_process::ci_steps::StepSpec> = scripts
            .iter()
            .map(|run| {
                serde_json::from_value(serde_json::json!({
                    "name": "step",
                    "run": run,
                    "shell": "sh"
                }))
                .unwrap()
            })
            .collect();
        let result = runner
            .run_job_steps(
                runner.pipeline_id,
                1,
                &steps,
                &rg_process::ci_steps::JobContext::default(),
                None,
                &[
                    ("PATH".to_string(), std::env::var("PATH").unwrap()),
                    ("CI_REF".to_string(), ref_name.to_string()),
                ],
                &[],
                false,
                &Default::default(),
                &std::sync::Mutex::default(),
                rg_process::live_log::LiveOutput::channel().0,
                Default::default(),
            )
            .await
            .unwrap();
        std::fs::remove_dir_all(&workspace).unwrap();
        result
    }

    /// card_3a7d43b5e90f: what a job leaves in the directory of its steps does
    /// not take this runner to a file outside it, read or written.
    #[cfg(unix)]
    #[tokio::test]
    async fn what_a_step_leaves_is_not_followed_out_of_its_directory() {
        let temp = tempfile::tempdir().unwrap();
        let runner = cache_runner(temp.path()).await;
        let marker = temp.path().join("marker");
        std::fs::write(&marker, "of-the-machine\n").unwrap();
        let shown = marker.display();
        for leave in [
            format!("rm \"$GITHUB_STEP_SUMMARY\"; ln -s '{shown}' \"$GITHUB_STEP_SUMMARY\""),
            format!("ln -s '{shown}' \"$RUNNER_TEMP/step-2.sh\""),
            format!("ln -s '{shown}' \"$RUNNER_TEMP/env-2\""),
        ] {
            let scripts = [leave.clone(), "true".to_string()];
            let (code, log) = run_scripts(&runner, "refs/heads/main", &scripts).await;
            assert_ne!(code, 0, "{leave}: {log}");
            assert!(!log.contains("of-the-machine"), "{leave}: {log}");
            assert_eq!(
                std::fs::read_to_string(&marker).unwrap(),
                "of-the-machine\n",
                "{leave}"
            );
        }
    }

    /// card_0774a48d009e: what a job leaves in the tool cache is there for the
    /// next one of its ref and for no other; a pull request whose head is not of
    /// this repository leaves nothing even to itself.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_ref_has_a_tool_cache_of_its_own() {
        use sea_orm::ActiveModelTrait as _;

        let temp = tempfile::tempdir().unwrap();
        let runner = cache_runner(temp.path()).await;
        let owner = rg_db::ops::repo_ops::find_by_id(&runner.db, runner.repo_id)
            .await
            .unwrap()
            .unwrap()
            .owner_id;
        let now = chrono::Utc::now();
        for (number, head_repo_id, head_is_external) in [
            (3, None, false),
            (4, Some(runner.repo_id), false),
            (5, None, true),
        ] {
            rg_db::entities::pull_request::ActiveModel {
                repo_id: Set(runner.repo_id),
                number: Set(number),
                title: Set("change".into()),
                state: Set("open".into()),
                is_draft: Set(false),
                auto_merge_enabled: Set(false),
                author_id: Set(owner),
                head_branch: Set("change".into()),
                base_branch: Set("main".into()),
                head_repo_id: Set(head_repo_id),
                head_is_external: Set(head_is_external),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            }
            .insert(&runner.db)
            .await
            .unwrap();
        }
        let (main, feature) = ("refs/heads/main", "refs/heads/feature");
        for (number, (ref_name, expected)) in [
            (feature, ""),
            (main, ""),
            (feature, "0"),
            ("refs/pull/3/head", ""),
            ("refs/pull/3/head", "3"),
            ("refs/pull/4/head", ""),
            ("refs/pull/4/head", ""),
            ("refs/pull/5/head", ""),
            ("refs/pull/5/head", ""),
            ("refs/tags/v1", ""),
            ("refs/tags/v1", ""),
            (main, "1"),
        ]
        .into_iter()
        .enumerate()
        {
            let look = format!(
                "cd \"$RUNNER_TOOL_CACHE\"; echo \"found=[$(echo *)]\" | sed 's/\\*//'; \
                 touch {number}"
            );
            let (code, log) = run_scripts(&runner, ref_name, &[look]).await;
            assert_eq!(code, 0, "{ref_name}: {log}");
            assert!(
                log.contains(&format!("found=[{expected}]")),
                "job {number} of {ref_name}: {log}"
            );
        }
    }

    /// card_5e618eeab68f: what the tool caches take together has a limit, and the
    /// default branch, unused for longest, is not the one that pays for it.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_tool_caches_together_take_no_more_than_the_operator_allows() {
        let temp = tempfile::tempdir().unwrap();
        let mut runner = cache_runner(temp.path()).await;
        runner.set_storage_limits(rg_core::storage_quota::StorageLimits {
            ci_tool_caches_max_bytes: Some(5_632 * 1024),
            ..Default::default()
        });
        // A tool of one MiB. Each branch begins with a copy of that of `main`.
        let install = |tool: &str| {
            format!(
                "cd \"$RUNNER_TOOL_CACHE\"; mkdir -p {tool}/1/x64; \
                 head -c 1048576 /dev/urandom > {tool}/1/x64/tool; touch {tool}/1/x64.complete"
            )
        };
        let look = || "echo \"found=[$(ls \"$RUNNER_TOOL_CACHE\" | xargs)]\"".to_string();
        for (ref_name, script, found) in [
            ("refs/heads/main", install("main"), ""),
            ("refs/heads/first", install("first"), ""),
            ("refs/heads/second", install("second"), ""),
            // Six MiB with the copy this one begins with.
            ("refs/heads/third", look(), "found=[main]"),
            ("refs/heads/first", look(), "found=[main]"),
            ("refs/heads/second", look(), "found=[main second]"),
            ("refs/heads/main", look(), "found=[main]"),
        ] {
            let (code, log) = run_scripts(&runner, ref_name, &[script]).await;
            assert_eq!(code, 0, "{ref_name}: {log}");
            assert!(log.contains(found), "{ref_name}, {found}: {log}");
        }
    }

    /// card_19199d89beca: the first job of a branch finds the tools the default
    /// branch has, and what it does to them stays with the branch.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_new_branch_begins_with_the_tools_of_the_default_one() {
        let temp = tempfile::tempdir().unwrap();
        let runner = cache_runner(temp.path()).await;
        let install = |version: &str| {
            format!(
                "cd \"$RUNNER_TOOL_CACHE\"; mkdir -p node/{version}/x64; \
                 echo \"$PWD/node/{version}\" > node/{version}/x64/home; \
                 touch node/{version}/x64.complete"
            )
        };
        let look = "cd \"$RUNNER_TOOL_CACHE\"; echo \"found=[$(ls node | xargs)]\"; \
                    [ \"$(cat node/20/x64/home)\" = \"$PWD/node/20\" ] && echo at-home";
        for (ref_name, script, found) in [
            ("refs/heads/main", install("20"), ""),
            (
                "refs/heads/feature",
                look.to_string(),
                "found=[20]\nat-home",
            ),
            (
                "refs/heads/feature",
                format!("{}; echo spoilt > node/20/x64/home", install("22")),
                "",
            ),
            ("refs/heads/main", look.to_string(), "found=[20]\nat-home"),
            (
                "refs/tags/v1",
                "ls \"$RUNNER_TOOL_CACHE\" | wc -l".into(),
                "0",
            ),
        ] {
            let (code, log) = run_scripts(&runner, ref_name, &[script]).await;
            assert_eq!(code, 0, "{ref_name}: {log}");
            assert!(log.contains(found), "{ref_name}, {found}: {log}");
        }
    }

    /// The jobs of an earlier version wrote to all of `_ci_tool_cache/<id>`. What
    /// they left there is nothing the runner goes by.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_tool_cache_is_not_where_an_earlier_version_had_one() {
        let temp = tempfile::tempdir().unwrap();
        let runner = cache_runner(temp.path()).await;
        let outside = tempfile::tempdir().unwrap();
        let marker = outside.path().join("marker");
        std::fs::write(&marker, "of the machine").unwrap();
        // The name of the entry of `refs/heads/main`.
        let entry = runner
            .storage_root()
            .join("_ci_tool_cache")
            .join(runner.repo_id.to_string())
            .join("4a746197d7cc76b81910006837b0e4dd38bcbb4d30a7b3d14446290af0d99ea9");
        std::fs::create_dir_all(&entry).unwrap();
        std::os::unix::fs::symlink(&marker, entry.join("ref")).unwrap();
        std::os::unix::fs::symlink(outside.path(), entry.join("tools")).unwrap();

        let put = "touch \"$RUNNER_TOOL_CACHE/tool\"".to_string();
        let (code, log) = run_scripts(&runner, "refs/heads/main", &[put]).await;
        assert_eq!(code, 0, "{log}");
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "of the machine");
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 1);
    }

    /// card_201c1acaec2e: `PLOMBIR_GIT_DOLLAR` is how a `$` of somebody's text
    /// reaches a service and a step, so it is the runner's own whatever the
    /// repository holds under that name. A secret and a job variable stored
    /// before the name was reserved neither replace it nor stop the job.
    #[tokio::test]
    async fn nothing_a_repository_stores_replaces_the_runners_dollar() {
        let temp = tempfile::tempdir().unwrap();
        let mut runner = cache_runner(temp.path()).await;
        let encryption_key = "runner-at-rest-encryption-key";
        runner.set_encryption_key(encryption_key.into());
        let owner = rg_db::ops::repo_ops::find_by_id(&runner.db, runner.repo_id)
            .await
            .unwrap()
            .unwrap()
            .owner_id;
        let encrypted = rg_core::auth::encryption::encrypt(
            "stored-before",
            &rg_core::auth::encryption::derive_key(encryption_key),
        )
        .unwrap();
        rg_db::ops::ci_secret_ops::upsert(
            &runner.db,
            runner.repo_id,
            None,
            "PLOMBIR_GIT_DOLLAR",
            &encrypted,
            owner,
        )
        .await
        .unwrap();
        let named = std::collections::BTreeSet::from(["PLOMBIR_GIT_DOLLAR".to_string()]);
        for (variables, scope) in [
            (None, None),
            (Some(r#"{"PLOMBIR_GIT_DOLLAR":"mine"}"#), Some(&named)),
        ] {
            let (env, _, _, _) = runner
                .job_environment(None, variables, None, scope, DEFAULT_CI_TOKEN_SCOPES)
                .await
                .unwrap();
            let dollars: Vec<&str> = env
                .iter()
                .filter(|(name, _)| name == "PLOMBIR_GIT_DOLLAR")
                .map(|(_, value)| value.as_str())
                .collect();
            assert_eq!(dollars, ["$"], "{variables:?}");
        }
    }

    /// card_b7a25458b98b: a branch cannot poison the cache the default
    /// branch restores. A job on `feature` saving `build-main` writes only
    /// `feature`'s entry; `main` restoring the same key finds nothing of it.
    /// The other way round is the intended fallback: `feature` starts from
    /// `main`'s entry until it saves its own.
    #[tokio::test]
    async fn a_branch_cache_never_reaches_the_default_branch() {
        let temp = tempfile::tempdir().unwrap();
        let main = cache_runner(temp.path()).await;
        let feature = cache_runner_on(
            main.db.clone(),
            temp.path(),
            main.repo_id,
            "refs/heads/feature",
        )
        .await;

        save_workspace_cache(&feature, "build-main", "poisoned by feature")
            .await
            .unwrap();
        assert_eq!(
            restored_cache_content(&main, "build-main").await,
            None,
            "main restored a cache a feature branch saved"
        );

        save_workspace_cache(&main, "build-main", "built on main")
            .await
            .unwrap();
        assert_eq!(
            restored_cache_content(&main, "build-main").await.as_deref(),
            Some("built on main")
        );
        // `feature` reads its own entry first, `main`'s only without one.
        assert_eq!(
            restored_cache_content(&feature, "build-main")
                .await
                .as_deref(),
            Some("poisoned by feature")
        );
        let other = cache_runner_on(
            main.db.clone(),
            temp.path(),
            main.repo_id,
            "refs/heads/other",
        )
        .await;
        assert_eq!(
            restored_cache_content(&other, "build-main")
                .await
                .as_deref(),
            Some("built on main")
        );
    }

    /// card_b9abee3bf0a9: an earlier version stored an archive of paths that were not
    /// there, and the next job was told that its cache was.
    #[tokio::test]
    async fn an_archive_with_nothing_in_it_is_no_cache() {
        let temp = tempfile::tempdir().unwrap();
        let main = cache_runner(temp.path()).await;
        let on = |ref_name| cache_runner_on(main.db.clone(), temp.path(), main.repo_id, ref_name);
        let feature = on("refs/heads/feature").await;
        save_workspace_cache(&main, "deps", "built on main")
            .await
            .unwrap();
        save_workspace_cache(&feature, "deps", "built on it")
            .await
            .unwrap();
        assert!(feature
            .restore_cache("deps", &Default::default())
            .await
            .unwrap());

        let empty = tar::Builder::new(Vec::new()).into_inner().unwrap();
        for (runner, name) in [(&feature, "feature"), (&main, "main")] {
            let ref_name = format!("refs/heads/{name}");
            let hash = rg_core::ci_cache::CacheScope::for_pipeline(&ref_name, "main");
            let hash = hash.save_hash("deps");
            let find = rg_db::ops::ci_retention_ops::find_cache_entry;
            let stored = find(&main.db, main.repo_id, &hash).await.unwrap().unwrap();
            std::fs::write(&stored.file_path, &empty).unwrap();
            let mut stored = sea_orm::IntoActiveModel::into_active_model(stored);
            stored.size = Set(empty.len() as i64);
            stored.sha256 = Set(None);
            sea_orm::ActiveModelTrait::update(stored, &main.db)
                .await
                .unwrap();
            // The branch falls back to the entry of the default one, and that has
            // nothing to fall back to.
            let there = restored_cache_content(runner, "deps").await;
            let expected = (name == "feature").then_some("built on main");
            assert_eq!(there.as_deref(), expected, "{name}");
            assert_eq!(
                runner
                    .restore_cache("deps", &Default::default())
                    .await
                    .unwrap(),
                expected.is_some()
            );
        }
    }

    /// The lock a pipeline is worked on under, taken as another server that
    /// shares this storage takes it.
    fn worked_on_elsewhere(runner: &PipelineRunner) -> std::fs::File {
        let directory = runner.storage_root.join(".locks");
        std::fs::create_dir_all(&directory).unwrap();
        let file =
            std::fs::File::create(directory.join(format!("pipeline-{}.lock", runner.pipeline_id)))
                .unwrap();
        file.try_lock().expect("nobody else works on it");
        file
    }

    /// W5B-R3: the workspace belongs to whoever is executing the pipeline.
    /// A second runner used to delete it and start the job beside the first.
    #[tokio::test]
    async fn a_pipeline_worked_on_elsewhere_keeps_its_workspace_and_waits() {
        let temp = tempfile::tempdir().unwrap();
        let (runner, db, job) =
            runner_with_one_job(temp.path(), "shared-storage", "cat README.md", None, 60).await;
        runner.prepare_workspace().await.unwrap();
        let unpublished = runner.workspace_path().join("built-so-far");
        std::fs::write(&unpublished, "by the other server").unwrap();

        let held = worked_on_elsewhere(&runner);
        let mut second = tokio::spawn(async move { runner.run().await });
        match tokio::time::timeout(std::time::Duration::from_secs(1), &mut second).await {
            Err(_still_waiting) => {}
            Ok(Ok(ended)) => {
                panic!("the runner went on beside the one that holds the pipeline: {ended:?}")
            }
            Ok(Err(died)) => panic!("the runner task died instead of waiting: {died}"),
        }
        assert!(unpublished.exists(), "the live workspace was deleted");
        let waiting = rg_db::ops::pipeline_ops::get_job(&db, job.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(waiting.status, "pending");

        drop(held);
        tokio::time::timeout(std::time::Duration::from_secs(30), second)
            .await
            .expect("the pipeline is free, and nobody took it")
            .unwrap()
            .unwrap();
        let finished = rg_db::ops::pipeline_ops::get_job(&db, job.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(finished.status, "success", "{:?}", finished.log);
    }

    /// W5B-R3 with a real `kill -9`: the server is a process of its own, and
    /// the shell it started for the job is not killed with it. The next server
    /// neither deletes that shell's workspace nor runs the job beside it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_job_that_outlived_its_killed_server_is_not_run_beside_itself() {
        const SERVER: &str = "PLOMBIR_CI_KILLED_SERVER";
        const SLUG: &str = "outlived";

        if let Some(root) = std::env::var_os(SERVER) {
            // The server that is about to be killed.
            let root = std::path::PathBuf::from(root);
            let script = format!(
                "echo start >> '{0}/journal'\n\
                 : > unpublished\n\
                 echo $$ > '{0}/job.pid.new' && mv '{0}/job.pid.new' '{0}/job.pid'\n\
                 while [ -d '{0}' ] && [ ! -e '{0}/go' ]; do sleep 0.05; done\n\
                 [ -e unpublished ] && echo kept >> '{0}/journal'\n\
                 echo end >> '{0}/journal'",
                root.display()
            );
            let (runner, _db, _job) = runner_with_one_job(&root, SLUG, &script, None, 300).await;
            runner.run().await.unwrap();
            return;
        }

        let temp = tempfile::tempdir().unwrap();
        let journal = || std::fs::read_to_string(temp.path().join("journal")).unwrap_or_default();
        let pid_file = temp.path().join("job.pid");
        let _cleanup = RecordedPidCleanup(vec![pid_file.clone()]);
        let mut server = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "runner::tests::a_job_that_outlived_its_killed_server_is_not_run_beside_itself",
            ])
            .env(SERVER, temp.path())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !pid_file.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "the job never started: {:?}",
                server.try_wait()
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        server.kill().unwrap();
        server.wait().unwrap();
        assert!(
            process_is_alive(recorded_pid(&pid_file)),
            "the job died with its server, so there is nothing to test"
        );

        // The next server, as `recover_one_pipeline` resumes the pipeline.
        let db = rg_db::connect_with_pool(
            &format!("sqlite://{}?mode=rwc", temp.path().join("ci.db").display()),
            rg_db::TEST_CONNECT_TIMEOUT_SECS,
            rg_db::DEFAULT_IDLE_TIMEOUT_SECS,
            rg_db::DEFAULT_MAX_CONNECTIONS,
        )
        .await
        .unwrap();
        let pipeline = rg_db::ops::pipeline_ops::find_interrupted_pipelines(
            &db,
            chrono::Utc::now().naive_utc(),
        )
        .await
        .unwrap()
        .remove(0);
        let job = rg_db::ops::pipeline_ops::list_jobs_by_pipeline(&db, pipeline.id)
            .await
            .unwrap()
            .remove(0);
        assert_eq!(job.status, "running");
        let mut runner = PipelineRunner::new_local_only(
            db.clone(),
            &temp.path().join("repos"),
            &temp.path().join(format!("repos/{SLUG}/{SLUG}.git")),
            pipeline.id,
        );
        runner.set_repo_id(pipeline.repo_id);
        runner.set_allow_host_runner(true);
        let mut next = tokio::spawn(async move { runner.run().await });
        match tokio::time::timeout(std::time::Duration::from_secs(1), &mut next).await {
            Err(_still_waiting) => {}
            Ok(Ok(ended)) => {
                panic!("the next server did not wait for the job that is still running: {ended:?}")
            }
            Ok(Err(died)) => panic!("the runner task died instead of waiting: {died}"),
        }
        assert_eq!(journal(), "start\n", "the job was run beside itself");

        std::fs::write(temp.path().join("go"), "").unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(60), next)
            .await
            .expect("the job that outlived its server is gone")
            .unwrap()
            .unwrap();
        assert_eq!(journal(), "start\nkept\nend\n".repeat(2));
        let finished = rg_db::ops::pipeline_ops::get_job(&db, job.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(finished.status, "success", "{:?}", finished.log);
    }

    /// Make `git worktree add` in `repository`, one with a work tree of its own,
    /// last until `<root>/go` exists. The hook runs inside it, and says that it
    /// does in `<root>/checkout.pid`.
    #[cfg(unix)]
    fn slow_checkout(root: &std::path::Path, repository: &std::path::Path) {
        use std::os::unix::fs::PermissionsExt;

        let hooks = repository.join(".git/hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let hook = hooks.join("post-checkout");
        std::fs::write(
            &hook,
            format!(
                "#!/bin/sh\n\
                 echo $$ > '{0}/checkout.pid.new' && mv '{0}/checkout.pid.new' '{0}/checkout.pid'\n\
                 while [ -d '{0}' ] && [ ! -e '{0}/go' ]; do sleep 0.05; done\n",
                root.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Whether another server could take the pipeline that is executed under
    /// the lock at `path`.
    #[cfg(unix)]
    fn pipeline_is_free(path: &std::path::Path) -> bool {
        match std::fs::File::open(path).unwrap().try_lock() {
            Ok(()) => true,
            Err(std::fs::TryLockError::WouldBlock) => false,
            Err(std::fs::TryLockError::Error(error)) => panic!("{}: {error}", path.display()),
        }
    }

    #[cfg(unix)]
    async fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !done() {
            assert!(std::time::Instant::now() < deadline, "{what}");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    /// W5B-RR2: aborting the runner does not stop the thread that is making the
    /// workspace, nor the git it started. The lock was given back at once, and
    /// the next runner deleted the directory git was still writing.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_checkout_that_outlived_its_runner_keeps_the_pipeline() {
        let temp = tempfile::tempdir().unwrap();
        let (runner, _db, _job) =
            runner_with_one_job(temp.path(), "aborted-checkout", "true", None, 60).await;
        slow_checkout(temp.path(), &runner.repo_path);
        let lock = runner
            .storage_root
            .join(format!(".locks/pipeline-{}.lock", runner.pipeline_id));
        let checkout = temp.path().join("checkout.pid");
        let _cleanup = RecordedPidCleanup(vec![checkout.clone()]);

        let server = tokio::spawn(async move { runner.run().await });
        wait_until("the checkout never began", || checkout.exists()).await;
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());

        assert!(process_is_alive(recorded_pid(&checkout)));
        assert!(
            !pipeline_is_free(&lock),
            "the pipeline was given away while its workspace was being made"
        );
        std::fs::write(temp.path().join("go"), "").unwrap();
        wait_until("the checkout is over, and its lock is not", || {
            pipeline_is_free(&lock)
        })
        .await;
    }

    /// W5B-RR2 with a real `kill -9`: the git that makes the workspace is not
    /// killed with its server, and it held no lock.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_checkout_that_outlived_its_killed_server_keeps_the_pipeline() {
        const SERVER: &str = "PLOMBIR_CI_KILLED_CHECKOUT";

        if let Some(root) = std::env::var_os(SERVER) {
            // The server that is about to be killed.
            let root = std::path::PathBuf::from(root);
            let (runner, _db, _job) =
                runner_with_one_job(&root, "killed-checkout", "true", None, 300).await;
            slow_checkout(&root, &runner.repo_path);
            runner.run().await.unwrap();
            return;
        }

        let temp = tempfile::tempdir().unwrap();
        let checkout = temp.path().join("checkout.pid");
        let _cleanup = RecordedPidCleanup(vec![checkout.clone()]);
        let mut server = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "runner::tests::a_checkout_that_outlived_its_killed_server_keeps_the_pipeline",
            ])
            .env(SERVER, temp.path())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        wait_until("the checkout never began", || checkout.exists()).await;
        server.kill().unwrap();
        server.wait().unwrap();

        assert!(
            process_is_alive(recorded_pid(&checkout)),
            "the checkout died with its server, so there is nothing to test"
        );
        let locks = std::fs::read_dir(temp.path().join("repos/.locks")).unwrap();
        let lock = locks
            .map(|entry| entry.unwrap().path())
            .find(|path| path.to_string_lossy().contains("pipeline-"))
            .expect("the pipeline was executed without a lock");
        assert!(
            !pipeline_is_free(&lock),
            "the pipeline was given away while its workspace was being made"
        );
        std::fs::write(temp.path().join("go"), "").unwrap();
        wait_until("the checkout is over, and its lock is not", || {
            pipeline_is_free(&lock)
        })
        .await;
    }

    /// A Docker daemon whose containers outlive the client that started them:
    /// the first one runs until it is removed, every later one ends at once.
    /// `calls` lists the names of what started and what was removed, in order.
    ///
    /// The daemon says it is whatever `daemon` holds, and that it is reached at
    /// what `address` holds. With `silent` there it does not tell who it is, and
    /// says nothing at all when it is asked once more. With `hangs` there it answers
    /// nothing. With `stays` every later container runs until it is removed too, and with
    /// `refuses` none is removed: `refusals` has a line for each time.
    ///
    /// When the first container starts, `record` gets what the runner has written down and
    /// `descriptors` the files the client has open.
    #[cfg(unix)]
    fn daemon_that_keeps_containers(root: &std::path::Path) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;

        std::fs::create_dir_all(root.join("containers")).unwrap();
        std::fs::write(root.join("daemon"), "first-host").unwrap();
        let program = root.join("docker-fixture");
        std::fs::write(
            &program,
            r#"#!/bin/sh
state=$(dirname "$0")
[ -e "$state/hangs" ] && exec sleep 300
create() {
  while [ "$1" != --name ]; do shift; done
  echo created >> "$state/created"
  id=$(printf '%064d' "$(wc -l < "$state/created")")
  echo "$2" > "$state/containers/$id"
}
start() {
  if [ ! -e "$state/record" ]; then
    cat "$state"/../repos/_ci_workspaces/*/*.containers > "$state/record"
    ls -l "/proc/$$/fd" > "$state/descriptors"
  fi
  echo "start $(cat "$state/containers/$1")" >> "$state/calls"
  if [ ! -e "$state/again" ]; then
    : > "$state/again"
    exec sleep 300
  fi
  [ -e "$state/stays" ] && return
  rm -f "$state/containers/$1"
  echo built
}
# Whether the container $1 is what the option $2 of `ps` or `rm` means.
meant() {
  name=$(cat "$state/containers/$1")
  case "$2" in
    name=^*) case "$name" in "${2#name=^}"*) return 0 ;; esac ;;
    id=*) [ "${2#id=}" = "$1" ] && return 0 ;;
    *) [ "$2" = "$1" ] || [ "$2" = "$name" ] && return 0 ;;
  esac
  return 1
}
case "$1" in
  info)
    case "$*" in
      *ID*)
        if [ -e "$state/silent" ]; then
          : > "$state/asked"
          exit 1
        fi
        cat "$state/daemon"
        ;;
      info)
        [ -e "$state/asked" ] && rm "$state/asked" && exit 1
        ;;
    esac
    exit 0
    ;;
  context)
    cat "$state/address"
    ;;
  image)
    echo sha256:5555555555555555555555555555555555555555555555555555555555555555
    ;;
  exec)
    case "$*" in *'printf %s "$PATH"') printf /bin ;; esac
    ;;
  ps | rm)
    command=$1
    if [ "$command" = rm ] && [ -e "$state/refuses" ]; then
      echo "$*" >> "$state/refusals"
      echo "removal of container is already in progress" >&2
      exit 1
    fi
    for file in "$state"/containers/*; do
      [ -e "$file" ] || continue
      id=$(basename "$file")
      for option in "$@"; do
        [ -e "$file" ] && meant "$id" "$option" || continue
        if [ "$command" = ps ]; then
          echo "$id"
        else
          echo "rm $(cat "$file")" >> "$state/calls"
          rm "$file"
        fi
      done
    done
    exit 0
    ;;
  create)
    create "$@"
    echo "$id"
    ;;
  start)
    for id in "$@"; do :; done
    start "$id"
    ;;
esac
"#,
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        program
    }

    /// A job in a container, whose server is gone without a word while the
    /// daemon goes on with the container; and the runner of the next server.
    #[cfg(unix)]
    async fn container_that_outlived_its_server(
        temp: &std::path::Path,
        slug: &str,
        daemon: &str,
    ) -> (
        PipelineRunner,
        rg_db::DatabaseConnection,
        rg_db::entities::pipeline_job::Model,
        std::path::PathBuf,
    ) {
        let docker = temp.join("fake-docker");
        let program = daemon_that_keeps_containers(&docker);
        std::fs::write(docker.join("daemon"), daemon).unwrap();
        std::fs::write(docker.join("address"), "unix:///run/first.sock").unwrap();
        let (mut first, db, job) =
            runner_with_one_job(temp, slug, "make", Some("fixture:success"), 300).await;
        first.set_docker_program(&program);
        let mut next = PipelineRunner::new(
            db.clone(),
            &first.storage_root,
            &first.repo_path,
            first.pipeline_id,
        );
        next.set_repo_id(first.repo_id);
        next.set_docker_program(&program);

        let started = docker.join("again");
        let server = tokio::spawn(async move { first.run().await });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !started.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "the container never started"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
        let left = pipeline_ops::get_job(&db, job.id).await.unwrap().unwrap();
        assert_eq!(left.status, "running");
        (next, db, job, docker)
    }

    #[cfg(unix)]
    async fn whole_log(db: &rg_db::DatabaseConnection, job_id: i64) -> String {
        pipeline_ops::get_job_log_slice(db, job_id, 0, 100_000)
            .await
            .unwrap()
            .unwrap()
            .content
            .unwrap_or_default()
    }

    /// card_82a14157d5d7: a server of v0.4.6 put an interrupted job back in the
    /// queue and left its log as it was, and the end of the next attempt took the
    /// place of it. So did a refusal to run the job at all.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_log_of_an_attempt_an_older_server_lost_stays() {
        use rg_db::sea_orm::ConnectionTrait as _;

        for refused in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let script = "echo second attempt";
            let (mut runner, db, job) =
                runner_with_one_job(temp.path(), "lost-attempt", script, None, 60).await;
            runner.set_allow_host_runner(!refused);
            let now = chrono::Utc::now().naive_utc();
            assert!(pipeline_ops::start_job_if_active(&db, job.id, Some(now))
                .await
                .unwrap());
            pipeline_ops::append_job_log(&db, job.id, "first attempt\n")
                .await
                .unwrap();
            db.execute_unprepared(&format!(
                "UPDATE pipeline_jobs SET status = 'pending' WHERE id = {}",
                job.id
            ))
            .await
            .unwrap();

            runner.run().await.unwrap();

            let log = whole_log(&db, job.id).await;
            let end = log
                .strip_prefix("first attempt\n\n[plombir-git] Attempt 1 was interrupted")
                .unwrap_or_else(|| panic!("refused {refused}: {log:?}"));
            assert_eq!(end.contains("second attempt"), !refused, "{log:?}");
            assert_eq!(log.matches("was interrupted").count(), 1, "{log:?}");
        }
    }

    /// card_1ef6c4e9e8cf: a pipeline that is taken up again has jobs that ended, each
    /// with a log of megabytes. A log that cannot be read as text shows it was left alone.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_logs_of_the_jobs_that_ended_are_not_read_to_run_the_rest() {
        let temp = tempfile::tempdir().unwrap();
        let (runner, db, job) =
            runner_with_one_job(temp.path(), "logs-left", "echo done", None, 60).await;
        end_a_job_beside(&db, &job).await;

        runner.run().await.unwrap();

        let ran = pipeline_ops::get_job(&db, job.id).await.unwrap().unwrap();
        assert_eq!(ran.status, "success");
        let pipeline = pipeline_ops::get_pipeline(&db, runner.pipeline_id).await;
        assert_eq!(pipeline.unwrap().unwrap().status, "success");
    }

    /// A job in the stage of `job` that has ended, with a log that cannot be read as text.
    #[cfg(unix)]
    async fn end_a_job_beside(
        db: &rg_db::DatabaseConnection,
        job: &rg_db::entities::pipeline_job::Model,
    ) {
        use rg_db::sea_orm::ConnectionTrait as _;

        let ended = pipeline_ops::create_job(
            db,
            job.stage_id,
            "ended",
            "true",
            None,
            None,
            None,
            None,
            None,
            None,
            false,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        pipeline_ops::update_job_result(db, ended.id, "success", Some(0), None, None, None)
            .await
            .unwrap();
        db.execute_unprepared(&format!(
            "UPDATE pipeline_jobs SET log = X'FF' WHERE id = {}",
            ended.id
        ))
        .await
        .unwrap();
    }

    /// card_c81ec7f0461d: a job was put back in the queue before its containers
    /// were known to be gone, and a registered runner could take it beside them.
    /// It stays where it is, below what it had printed its log says once what it
    /// waits for, and it is put back when Docker answers: to run here, or for the
    /// external runners.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_interrupted_job_is_put_back_once_its_containers_are_gone() {
        for here in [true, false] {
            let temp = tempfile::tempdir().unwrap();
            let (next, db, job, docker) =
                container_that_outlived_its_server(temp.path(), "put-back", "first-host").await;
            end_a_job_beside(&db, &job).await;
            pipeline_ops::append_job_log(&db, job.id, "said before\n")
                .await
                .unwrap();
            let go_on = async || match here {
                true => next.run().await,
                false => next.take_back().await,
            };
            let calls = || std::fs::read_to_string(docker.join("calls")).unwrap();
            let read = async || pipeline_ops::get_job(&db, job.id).await.unwrap().unwrap();

            let begun = read().await.attempt;
            for (daemon, reasons) in [("second-host", 1), ("second-host", 1), ("third-host", 2)] {
                std::fs::write(docker.join("daemon"), daemon).unwrap();
                go_on().await.expect_err("nothing shows that it is gone");
                let left = read().await;
                assert_eq!((left.status.as_str(), left.attempt), ("running", begun));
                let log = whole_log(&db, job.id).await;
                assert!(log.starts_with("said before\n"), "{log}");
                let said = log.matches("[plombir-git] This job is waiting: ").count();
                assert_eq!(said, reasons, "{log}");
                assert!(log.contains(daemon), "{log}");
            }
            assert_eq!(calls().lines().count(), 1, "{}", calls());

            std::fs::write(docker.join("daemon"), "first-host").unwrap();
            go_on().await.unwrap();
            let kinds = calls();
            let kinds: Vec<_> = kinds
                .lines()
                .filter_map(|call| call.split(' ').next())
                .collect();
            assert!(!next.containers_record_path().exists());
            assert!(!next.workspace_path().exists());
            let status = read().await.status;
            if here {
                assert_eq!(
                    (kinds, status.as_str()),
                    (vec!["start", "rm", "start"], "success")
                );
            } else {
                assert_eq!((kinds, status.as_str()), (vec!["start", "rm"], "pending"));
            }
            let log = whole_log(&db, job.id).await;
            assert!(log.starts_with("said before\n"), "{log}");
        }
    }

    /// A job of steps in a container that Docker does not remove, a job after it on the
    /// same runner, and the directory of that Docker.
    #[cfg(unix)]
    async fn steps_in_a_container_that_stays(
        temp: &std::path::Path,
        slug: &str,
        timeout_seconds: i64,
    ) -> (
        PipelineRunner,
        rg_db::DatabaseConnection,
        [i64; 2],
        std::path::PathBuf,
    ) {
        let docker = temp.join("fake-docker");
        let program = daemon_that_keeps_containers(&docker);
        std::fs::write(docker.join("address"), "unix:///run/first.sock").unwrap();
        for state in ["again", "stays", "refuses"] {
            std::fs::write(docker.join(state), "").unwrap();
        }
        let image = Some("fixture:success");
        let (mut runner, db, job) =
            runner_with_one_job(temp, slug, "true", image, timeout_seconds).await;
        runner.set_docker_program(&program);
        runner.set_allow_host_runner(true);
        let names = ["Only".to_string()];
        let steps = serde_json::json!([{"name": names[0], "run": "true", "shell": "sh"}]);
        rg_db::ops::pipeline_step_ops::create_job_steps(&db, job.id, &steps.to_string(), &names)
            .await
            .unwrap();
        let next = pipeline_ops::create_job(
            &db,
            job.stage_id,
            "next",
            "true",
            None,
            None,
            None,
            None,
            None,
            None,
            false,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        (runner, db, [job.id, next.id], docker)
    }

    /// The next job works in the same workspace, and whoever waits for the concurrency
    /// group of this one takes its end for the end of its work.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_job_of_steps_does_not_end_beside_its_container() {
        let temp = tempfile::tempdir().unwrap();
        let (runner, db, jobs, docker) =
            steps_in_a_container_that_stays(temp.path(), "refused-removal", 300).await;
        let status = async || {
            let mut status = Vec::new();
            for job in jobs {
                let job = pipeline_ops::get_job(&db, job).await.unwrap().unwrap();
                status.push(job.status);
            }
            status
        };
        let refusals = || {
            let refused = std::fs::read_to_string(docker.join("refusals"));
            refused.unwrap_or_default().lines().count()
        };
        let running = tokio::spawn(async move { runner.run().await });
        // The steps are over once Docker is asked, and they give up after 21 times.
        wait_until("the runner goes on asking", || refusals() > 25).await;
        assert_eq!(status().await, ["running", "pending"]);

        std::fs::remove_file(docker.join("refuses")).unwrap();
        running.await.unwrap().unwrap();
        assert_eq!(status().await, ["success", "success"]);
        let left = std::fs::read_dir(docker.join("containers")).unwrap();
        assert_eq!(left.count(), 0);
    }

    /// The time of the job is up while its container is still there. That ends the job,
    /// and no other one starts in its workspace.
    #[cfg(unix)]
    #[tokio::test]
    async fn no_job_starts_beside_the_container_of_the_last_one() {
        let temp = tempfile::tempdir().unwrap();
        let (runner, db, [job, next], docker) =
            steps_in_a_container_that_stays(temp.path(), "left-beside", 2).await;
        let refused = runner.run().await.unwrap_err();
        let refused = format!("{refused:#}");
        assert!(refused.contains("was not continued"), "{refused}");
        let read = async |id| pipeline_ops::get_job(&db, id).await.unwrap().unwrap();
        assert_eq!(read(job).await.status, "failed");
        assert_eq!(read(next).await.status, "pending");
        assert!(runner.workspace_path().exists());

        std::fs::remove_file(docker.join("refuses")).unwrap();
        runner.run().await.unwrap();
        assert_eq!(read(next).await.status, "success");
        assert!(!runner.workspace_path().exists());
    }

    /// W18L-N5: a server that stops waits for a Docker that does not answer once,
    /// and only so long: whether a job of it runs, or one is to be taken back. The
    /// job is left to the next server, and its log is not told of the stop.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_server_that_stops_does_not_wait_for_docker_twice() {
        for runs in [true, false] {
            let temp = tempfile::tempdir().unwrap();
            let (stop, stopping) = tokio::sync::watch::channel(false);
            let (mut runner, db, job, docker) = if runs {
                let docker = temp.path().join("fake-docker");
                let program = daemon_that_keeps_containers(&docker);
                let (mut runner, db, job) =
                    runner_with_one_job(temp.path(), "hung", "make", Some("fixture:success"), 300)
                        .await;
                runner.set_docker_program(&program);
                (runner, db, job, docker)
            } else {
                container_that_outlived_its_server(temp.path(), "hung", "first-host").await
            };
            runner.set_shutdown(Some(stopping));
            let hangs = docker.join("hangs");
            if !runs {
                std::fs::write(&hangs, "").unwrap();
            }
            let record = runner.containers_record_path();
            let running = tokio::spawn(async move { runner.run().await });
            if runs {
                wait_until("the job's container runs", || docker.join("again").exists()).await;
                std::fs::write(&hangs, "").unwrap();
            } else {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            }

            let begun = std::time::Instant::now();
            stop.send(true).unwrap();
            let ended = tokio::time::timeout(std::time::Duration::from_secs(20), running).await;
            let took = begun.elapsed();
            ended.expect("the runner goes on asking").unwrap().unwrap();
            assert!(
                took < CONTAINER_REMOVAL_TIMEOUT + std::time::Duration::from_millis(1500),
                "{took:?}"
            );
            assert!(record.exists(), "the next server does not know of them");
            let left = pipeline_ops::get_job(&db, job.id).await.unwrap().unwrap();
            assert_eq!(left.status, "running");
            let log = whole_log(&db, job.id).await;
            assert!(!log.contains("This job is waiting"), "{log}");
        }
    }

    /// W5B-R3: a container belongs to the daemon, so it outlives the server
    /// that started it. It is stopped before its job runs again.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_container_that_outlived_its_server_is_removed_before_the_job_runs_again() {
        let temp = tempfile::tempdir().unwrap();
        let (next, db, job, docker) =
            container_that_outlived_its_server(temp.path(), "outlived-container", "first-host")
                .await;
        next.run().await.unwrap();

        let calls = std::fs::read_to_string(docker.join("calls")).unwrap();
        let calls: Vec<&str> = calls.lines().collect();
        let first = calls[0].strip_prefix("start ").unwrap();
        let second = calls.last().unwrap().strip_prefix("start ").unwrap();
        assert_ne!(first, second);
        assert_eq!(
            calls,
            [
                format!("start {first}"),
                format!("rm {first}"),
                format!("start {second}")
            ]
        );
        let finished = rg_db::ops::pipeline_ops::get_job(&db, job.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(finished.status, "success", "{:?}", finished.log);
    }

    /// card_c81ec7f0461d: where jobs run on external runners, one that an embedded
    /// runner was interrupted in is put back in the queue by a runner that runs
    /// nothing, once nobody is at work on the pipeline. One of a registered
    /// runner is left to it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_job_left_by_an_embedded_runner_is_put_back_for_external_ones() {
        let temp = tempfile::tempdir().unwrap();
        let (runner, db, job) =
            runner_with_one_job(temp.path(), "for-external", "true", None, 60).await;
        let engine = crate::CiEngine::new();
        let resume = async || {
            let params = crate::ResumePipelineParams {
                db: &db,
                repo_root: &runner.storage_root,
                repo_id: runner.repo_id,
                pipeline_id: runner.pipeline_id,
                docker_enabled: false,
                external_runners: true,
                allow_host_runner: false,
                jwt_secret: None,
                encryption_key: None,
                external_url: None,
            };
            crate::resume_pipeline_with_engine(params, &engine)
                .await
                .unwrap();
        };
        let at_work = || rg_core::ci::embedded_runners::has_embedded_runner(runner.pipeline_id);
        let read = async || pipeline_ops::get_job(&db, job.id).await.unwrap().unwrap();

        resume().await;
        assert!(!at_work(), "nothing was left of an embedded runner");

        assert!(pipeline_ops::start_job_if_active(&db, job.id, None)
            .await
            .unwrap());
        let held = worked_on_elsewhere(&runner);
        // Nothing of this needs the repository, which may be gone or cannot be opened.
        std::fs::remove_dir_all(&runner.repo_path).unwrap();
        resume().await;
        assert!(at_work());
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(read().await.status, "running", "somebody is at work on it");
        drop(held);
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            while at_work() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the runner did not end");
        let left = read().await;
        assert_eq!((left.status.as_str(), left.log), ("pending", None));

        // card_3f98140a84c1: a container is no job, and a runner has to stop it
        // though the pipeline has ended and nothing of it runs.
        pipeline_ops::cancel_pipeline_chain(&db, runner.pipeline_id)
            .await
            .unwrap();
        resume().await;
        assert!(!at_work(), "nothing was left of an embedded runner");
        let record = runner.containers_record_path();
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        std::fs::write(&record, "{}").unwrap();
        resume().await;
        assert!(at_work(), "nobody stops the containers it left");
    }

    /// The database does not answer when the runner looks for the repository. That says
    /// nothing of the pipeline, which the recovery starts again. A repository that cannot
    /// be opened ends it, and its job says why.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_pipeline_waits_for_the_database_and_not_for_a_broken_repository() {
        use sea_orm::ConnectionTrait as _;

        let temp = tempfile::tempdir().unwrap();
        let (fixture, db, job) =
            runner_with_one_job(temp.path(), "looked-for", "true", None, 60).await;
        let start = || {
            let (root, pipeline) = (&fixture.storage_root, fixture.pipeline_id);
            let mut runner =
                PipelineRunner::with_job_timeout(db.clone(), root, pipeline, false, 60);
            runner.set_repo_id(fixture.repo_id);
            runner.set_allow_host_runner(true);
            runner.rename_patience = std::time::Duration::ZERO;
            runner.repository_retry = std::time::Duration::ZERO;
            runner
        };
        let read = async || {
            let pipeline = pipeline_ops::get_pipeline(&db, fixture.pipeline_id).await;
            let job = pipeline_ops::get_job(&db, job.id).await.unwrap().unwrap();
            let status = pipeline.unwrap().unwrap().status;
            (status, job.status, job.log.unwrap_or_default())
        };
        let users = async |from: &str, to: &str| {
            let rename = format!("ALTER TABLE {from} RENAME TO {to}");
            db.execute_unprepared(&rename).await.unwrap();
        };

        users("users", "users_away").await;
        let error = start().run().await.unwrap_err();
        assert!(rg_db::is_database_error(&error), "{error:#}");
        let pending = ("pending".to_string(), "pending".to_string(), String::new());
        assert_eq!(read().await, pending);
        users("users_away", "users").await;

        let away = temp.path().join("away");
        std::fs::rename(&fixture.repo_path, &away).unwrap();
        start().run().await.unwrap_err();
        let (pipeline, job, log) = read().await;
        assert_eq!((&*pipeline, &*job), ("failed", "failed"));
        assert!(
            log.contains("could not open the repository") && log.contains("renamed or moved"),
            "{log}"
        );
        assert!(!fixture.workspace_path().exists());
    }

    /// Every warning, one line each, as an operator sees them.
    #[cfg(unix)]
    #[derive(Clone, Default)]
    struct Warnings(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

    #[cfg(unix)]
    impl Warnings {
        /// Those of a runner about its repository.
        fn of_the_wait(&self) -> Vec<String> {
            let mut lines = self.0.lock().unwrap().clone();
            lines.retain(|line| line.contains("repository") || line.contains("waits"));
            lines
        }

        async fn wait_begins(&self) {
            while self.of_the_wait().is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        }
    }

    #[cfg(unix)]
    impl tracing::Subscriber for Warnings {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            *metadata.level() <= tracing::Level::WARN
        }

        fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            struct Line(String);
            impl tracing::field::Visit for Line {
                fn record_debug(
                    &mut self,
                    field: &tracing::field::Field,
                    value: &dyn std::fmt::Debug,
                ) {
                    self.0.push_str(&format!("{field}={value:?} "));
                }
            }
            let mut line = Line(String::new());
            event.record(&mut line);
            self.0.lock().unwrap().push(line.0);
        }

        fn enter(&self, _span: &tracing::span::Id) {}

        fn exit(&self, _span: &tracing::span::Id) {}
    }

    /// The runner of `fixture` as a server starts it: it looks for the repository itself.
    /// It asks again at once, and has all the time there is.
    #[cfg(unix)]
    fn runner_that_waits(fixture: &PipelineRunner) -> PipelineRunner {
        let (db, root) = (fixture.db.clone(), &fixture.storage_root);
        let mut runner = PipelineRunner::with_job_timeout(db, root, fixture.pipeline_id, false, 60);
        runner.set_repo_id(fixture.repo_id);
        runner.set_allow_host_runner(true);
        runner.repository_retry = std::time::Duration::from_millis(1);
        runner
    }

    /// `runner` until it ends, and `meanwhile` once it waits for its repository.
    #[cfg(unix)]
    async fn run_and_meanwhile(
        runner: &PipelineRunner,
        warnings: &Warnings,
        meanwhile: impl std::future::Future<Output = ()>,
    ) -> Result<()> {
        let both = async {
            tokio::join!(runner.run(), async {
                warnings.wait_begins().await;
                meanwhile.await;
            })
        };
        let patience = std::time::Duration::from_secs(30);
        let (ended, ()) = tokio::time::timeout(patience, both)
            .await
            .expect("the runner goes on waiting");
        ended
    }

    /// The repository is not where its row says, for ten minutes maybe. A pipeline that is
    /// canceled meanwhile ends there: whoever comes next has its lock at once, and finds
    /// nothing in its workspace.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_pipeline_canceled_while_its_repository_is_moved_waits_no_longer() {
        let temp = tempfile::tempdir().unwrap();
        let (fixture, db, _) =
            runner_with_one_job(temp.path(), "canceled-in-a-move", "true", None, 60).await;
        std::fs::rename(&fixture.repo_path, temp.path().join("away")).unwrap();
        std::fs::create_dir_all(fixture.workspace_path()).unwrap();
        let warnings = Warnings::default();
        let _logged = tracing::subscriber::set_default(warnings.clone());

        let runner = runner_that_waits(&fixture);
        let cancel = async {
            let canceled = pipeline_ops::cancel_pipeline_chain(&db, fixture.pipeline_id);
            canceled.await.unwrap();
        };
        run_and_meanwhile(&runner, &warnings, cancel).await.unwrap();

        let (root, id) = (&fixture.storage_root, fixture.pipeline_id);
        let pipeline = pipeline_ops::get_pipeline(&db, id).await.unwrap().unwrap();
        assert_eq!(pipeline.status, "canceled");
        let lock = rg_core::ci::embedded_runners::take_to_execute(root, id).await;
        assert!(lock.unwrap().is_some(), "its lock is still taken");
        assert!(!fixture.workspace_path().exists());
    }

    /// A server that stops does not wait for a rename, and leaves the pipeline to the next.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_server_stops_while_a_pipeline_waits_for_its_repository() {
        let temp = tempfile::tempdir().unwrap();
        let (fixture, db, job) =
            runner_with_one_job(temp.path(), "stopped-in-a-move", "true", None, 60).await;
        std::fs::rename(&fixture.repo_path, temp.path().join("away")).unwrap();
        let warnings = Warnings::default();
        let _logged = tracing::subscriber::set_default(warnings.clone());

        let (stop, stopping) = tokio::sync::watch::channel(false);
        let mut runner = runner_that_waits(&fixture);
        runner.set_shutdown(Some(stopping));
        let stop = async { stop.send(true).unwrap() };
        run_and_meanwhile(&runner, &warnings, stop).await.unwrap();

        let pipeline = pipeline_ops::get_pipeline(&db, fixture.pipeline_id).await;
        let job = pipeline_ops::get_job(&db, job.id).await.unwrap().unwrap();
        assert_eq!(pipeline.unwrap().unwrap().status, "pending");
        assert_eq!((&*job.status, job.log), ("pending", None));
    }

    /// The log has the beginning of the wait and its end, however often the runner asks.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_wait_for_a_repository_is_logged_when_it_begins_and_when_it_ends() {
        let temp = tempfile::tempdir().unwrap();
        let (fixture, _db, _) =
            runner_with_one_job(temp.path(), "logged-move", "true", None, 60).await;
        std::fs::rename(&fixture.repo_path, temp.path().join("away")).unwrap();
        let warnings = Warnings::default();
        let _logged = tracing::subscriber::set_default(warnings.clone());

        let mut runner = runner_that_waits(&fixture);
        runner.rename_patience = std::time::Duration::from_millis(300);
        let failed = runner.wait_for_the_repository().await.err().unwrap();

        assert!(failed.is::<rg_core::error::TryAgain>(), "{failed:#}");
        let lines = warnings.of_the_wait();
        let [begins, ends] = &lines[..] else {
            panic!("{lines:#?}");
        };
        assert!(begins.contains("waits for its repository"), "{begins}");
        assert!(ends.contains("waits no longer"), "{ends}");
        for line in lines {
            assert!(line.contains("logged-move.git"), "{line}");
        }
    }

    /// A database that is back in a moment does not cost the pipeline the ten minutes
    /// until the recovery looks for it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_pipeline_outlasts_a_moment_without_the_database() {
        let temp = tempfile::tempdir().unwrap();
        let (fixture, db, _) =
            runner_with_one_job(temp.path(), "short-outage", "true", None, 60).await;
        let warnings = Warnings::default();
        let _logged = tracing::subscriber::set_default(warnings.clone());
        let rename = "ALTER TABLE users RENAME TO users_away";
        db.execute_unprepared(rename).await.unwrap();

        let mut runner = runner_that_waits(&fixture);
        runner.repository_retry = std::time::Duration::from_millis(500);
        let back = async {
            let rename = "ALTER TABLE users_away RENAME TO users";
            db.execute_unprepared(rename).await.unwrap();
        };
        run_and_meanwhile(&runner, &warnings, back).await.unwrap();

        let pipeline = pipeline_ops::get_pipeline(&db, fixture.pipeline_id).await;
        assert_eq!(pipeline.unwrap().unwrap().status, "success");
    }

    /// The container may run under a daemon this server does not talk to — the
    /// other of two hosts on one storage. Nothing here can say it has stopped,
    /// so its job is not run again and its workspace stays.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_container_of_another_daemon_keeps_its_job_from_running_again() {
        let temp = tempfile::tempdir().unwrap();
        let (next, db, job, docker) =
            container_that_outlived_its_server(temp.path(), "other-daemon", "first-host").await;
        std::fs::write(docker.join("daemon"), "second-host").unwrap();
        let workspace = next.workspace_path();
        assert!(workspace.exists());

        let refused = next.run().await;

        let calls = std::fs::read_to_string(docker.join("calls")).unwrap();
        assert_eq!(calls.lines().count(), 1, "the job ran again: {calls}");
        let refused = format!("{:#}", refused.expect_err("the pipeline did not go on"));
        assert!(refused.contains("first-host"), "{refused}");
        assert!(workspace.exists());
        let waiting = rg_db::ops::pipeline_ops::get_job(&db, job.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(waiting.status, "running");
        let pipeline = rg_db::ops::pipeline_ops::get_pipeline(&db, next.pipeline_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(pipeline.status, "running");
    }

    /// W5B-RR3: a daemon that gives no ID is known by its address alone. Another
    /// one, asked for the container, says that there is none, and that was taken
    /// for its end.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_container_of_a_nameless_daemon_elsewhere_keeps_its_job_from_running_again() {
        let temp = tempfile::tempdir().unwrap();
        let (next, db, job, docker) =
            container_that_outlived_its_server(temp.path(), "nameless-daemon", "").await;
        let workspace = next.workspace_path();
        let calls = || std::fs::read_to_string(docker.join("calls")).unwrap();

        std::fs::write(docker.join("address"), "unix:///run/second.sock").unwrap();
        let refused = next.run().await;
        assert_eq!(calls().lines().count(), 1, "the job ran again: {}", calls());
        let refused = format!("{:#}", refused.expect_err("the pipeline did not go on"));
        assert!(refused.contains("/run/first.sock"), "{refused}");
        assert!(workspace.exists());

        // The daemon that has the container is asked, and it goes on.
        std::fs::write(docker.join("address"), "unix:///run/first.sock").unwrap();
        next.run().await.unwrap();
        assert_eq!(calls().lines().count(), 3, "{}", calls());
        let finished = rg_db::ops::pipeline_ops::get_job(&db, job.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(finished.status, "success", "{:?}", finished.log);
    }

    /// card_cd74bd66e2ab: two hosts of one name reach their own Podman at the same
    /// socket path. The one that does not have the container took it for removed.
    /// This machine is told by its ID, or by its boot; what an earlier version
    /// wrote down names neither.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_nameless_daemon_of_another_machine_with_the_same_name_is_another_one() {
        const ANOTHER_ID: &str = "0123456789abcdef0123456789abcdef";
        const ANOTHER_BOOT: &str = "01234567-89ab-cdef-0123-456789abcdef";
        let temp = tempfile::tempdir().unwrap();
        let (next, _db, _job, docker) =
            container_that_outlived_its_server(temp.path(), "same-host-name", "").await;
        let path = next.containers_record_path();
        let record: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let written_by = |machine: serde_json::Value| {
            let mut record = record.clone();
            record["daemon"]["machine"] = machine;
            std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        };
        let calls = || std::fs::read_to_string(docker.join("calls")).unwrap();
        let read = |path: &str| std::fs::read_to_string(path).unwrap_or_default();
        let host = read("/proc/sys/kernel/hostname").trim().to_string();
        let id = Some(read("/etc/machine-id").trim().to_string()).filter(|id| id.len() == 32);

        let elsewhere = [
            serde_json::json!({ "host": host, "id": ANOTHER_ID, "boot": ANOTHER_BOOT }),
            serde_json::json!({ "host": host, "id": null, "boot": ANOTHER_BOOT }),
        ];
        for machine in elsewhere {
            written_by(machine.clone());
            let refused = next.run().await;
            assert_eq!(calls().lines().count(), 1, "{machine}: {}", calls());
            let refused = format!("{:#}", refused.expect_err("the pipeline did not go on"));
            assert!(refused.contains("/run/first.sock"), "{refused}");
            assert!(!refused.contains(ANOTHER_ID), "{refused}");
        }

        let mut earlier_version = record.clone();
        earlier_version["daemon"] = serde_json::json!({ "id": null, "address": format!("unix:///run/first.sock on {host}") });
        std::fs::write(&path, serde_json::to_vec(&earlier_version).unwrap()).unwrap();
        next.run()
            .await
            .expect_err("a record that names no machine proves nothing");
        assert_eq!(calls().lines().count(), 1, "{}", calls());

        // This very machine, before it was started again. Without an ID it
        // cannot be told from its neighbour, and only the same boot shows it.
        if id.is_some() {
            written_by(serde_json::json!({ "host": host, "id": id, "boot": ANOTHER_BOOT }));
        } else {
            std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        }
        next.run().await.unwrap();
        assert_eq!(calls().lines().count(), 3, "{}", calls());
    }

    /// W5B-RR3: when a container starts, its ID is written down already, and
    /// the client that starts it holds the pipeline's lock. The record used to
    /// hold a name, and a client that outlived its server could start the
    /// container after the next one had found none.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_container_starts_written_down_and_under_the_pipelines_lock() {
        let temp = tempfile::tempdir().unwrap();
        let (next, _db, _job, docker) =
            container_that_outlived_its_server(temp.path(), "written-down", "first-host").await;

        let record = std::fs::read_to_string(docker.join("record")).unwrap();
        assert!(record.contains(&format!("{:064}", 1)), "{record}");
        assert!(record.contains("first-host"), "{record}");
        let descriptors = std::fs::read_to_string(docker.join("descriptors")).unwrap();
        let lock = format!("pipeline-{}.lock", next.pipeline_id);
        assert!(descriptors.contains(&lock), "{descriptors}");
    }

    /// W5B-RR3: a daemon that would not say who it is had its container started
    /// all the same, with nothing written down for the next server.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_container_nobody_could_find_again_is_not_started() {
        let temp = tempfile::tempdir().unwrap();
        let docker = temp.path().join("fake-docker");
        let program = daemon_that_keeps_containers(&docker);
        std::fs::write(docker.join("silent"), "").unwrap();
        std::fs::write(docker.join("again"), "").unwrap();
        let (mut runner, db, job) = runner_with_one_job(
            temp.path(),
            "silent-daemon",
            "make",
            Some("fixture:success"),
            60,
        )
        .await;
        runner.set_docker_program(&program);

        runner.run().await.unwrap();

        let calls = std::fs::read_to_string(docker.join("calls")).unwrap_or_default();
        assert!(!calls.contains("start "), "{calls}");
        let failed = rg_db::ops::pipeline_ops::get_job(&db, job.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(failed.status, "failed");
        let log = failed.log.unwrap_or_default();
        assert!(log.contains("which Docker daemon"), "{log}");
    }

    /// One more pipeline of one job, in the repository `other` works in, and the
    /// runner it gets.
    #[cfg(unix)]
    async fn another_pipeline(
        db: &rg_db::DatabaseConnection,
        other: &PipelineRunner,
        script: &str,
        image: Option<&str>,
    ) -> (PipelineRunner, rg_db::entities::pipeline_job::Model) {
        let commit = pipeline_ops::get_pipeline(db, other.pipeline_id)
            .await
            .unwrap()
            .unwrap()
            .commit_sha;
        let pipeline = pipeline_ops::create_pipeline(
            db,
            other.repo_id,
            &commit,
            "refs/heads/main",
            "manual",
            None,
        )
        .await
        .unwrap();
        let stage = pipeline_ops::create_stage(db, pipeline.id, "test", 0)
            .await
            .unwrap();
        let job = pipeline_ops::create_job(
            db,
            stage.id,
            "next-in-group",
            script,
            image,
            None,
            None,
            None,
            None,
            None,
            false,
            Some(300),
            None,
            None,
        )
        .await
        .unwrap();
        let mut runner = PipelineRunner::new(
            db.clone(),
            &other.storage_root,
            &other.repo_path,
            pipeline.id,
        );
        runner.set_repo_id(other.repo_id);
        runner.set_allow_host_runner(image.is_none());
        runner.set_docker_program(&other.docker_program);
        (runner, job)
    }

    /// Put every pipeline of the database into the `concurrency.group` `deploy`.
    #[cfg(unix)]
    async fn all_in_one_group(db: &rg_db::DatabaseConnection) {
        let key = rg_db::concurrency_key::concurrency_key("deploy");
        db.execute_unprepared(&format!(
            "UPDATE pipelines SET concurrency_group = 'deploy', concurrency_key = '{key}'"
        ))
        .await
        .unwrap();
    }

    #[cfg(unix)]
    async fn pipeline_status(db: &rg_db::DatabaseConnection, pipeline_id: i64) -> String {
        pipeline_ops::get_pipeline(db, pipeline_id)
            .await
            .unwrap()
            .unwrap()
            .status
    }

    /// What the log of `job_id` says it waits for, as soon as it says it.
    #[cfg(unix)]
    async fn what_it_waits_for(db: &rg_db::DatabaseConnection, job_id: i64) -> String {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            let job = pipeline_ops::get_job(db, job_id).await.unwrap().unwrap();
            assert_eq!(
                job.status, "pending",
                "the job started beside what is left of the pipeline before it"
            );
            let log = job.log.unwrap_or_default();
            if log.contains("This job is waiting") {
                return log;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the job waits and does not say for what: {log:?}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    #[cfg(unix)]
    async fn ended(run: tokio::task::JoinHandle<Result<()>>) {
        tokio::time::timeout(std::time::Duration::from_secs(60), run)
            .await
            .expect("the runner did not end")
            .unwrap()
            .unwrap();
    }

    /// W5I-R1: a pipeline waited for its `concurrency.group` without its lock,
    /// so after ten minutes another server took it for abandoned and gave it a
    /// second runner. The lock does not outlive the wait when the server stops.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_pipeline_that_waits_for_its_group_is_locked() {
        use rg_core::ci::embedded_runners::take_left_over;

        let temp = tempfile::tempdir().unwrap();
        let (ahead, db, _job) =
            runner_with_one_job(temp.path(), "locked-in-group", "true", None, 60).await;
        let (mut waiting, job) = another_pipeline(&db, &ahead, "true", None).await;
        all_in_one_group(&db).await;
        let (stop, stopped) = tokio::sync::watch::channel(false);
        waiting.set_shutdown(Some(stopped));
        let waiting = std::sync::Arc::new(waiting);
        let root = waiting.storage_root.clone();
        let id = waiting.pipeline_id;

        let runner = std::sync::Arc::clone(&waiting);
        let run = tokio::spawn(async move { runner.run().await });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while take_left_over(&root, id).await.unwrap().is_some() {
            assert!(
                std::time::Instant::now() < deadline,
                "another server may take the pipeline while it waits for its group"
            );
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }

        stop.send(true).unwrap();
        ended(run).await;
        assert_eq!(pipeline_status(&db, id).await, "pending");
        assert!(
            take_left_over(&root, id).await.unwrap().is_some(),
            "the server has stopped, and the pipeline is still locked"
        );
        let job = pipeline_ops::get_job(&db, job.id).await.unwrap().unwrap();
        assert_eq!(job.status, "pending");
    }

    /// W5I-R1: pipelines of one group each wait under their own lock, and none
    /// of them for a later one, so whatever order they begin in they all run.
    #[cfg(unix)]
    #[tokio::test]
    async fn pipelines_of_one_group_run_one_after_another() {
        let temp = tempfile::tempdir().unwrap();
        let journal = temp.path().join("journal");
        let script = |number: usize| {
            format!(
                "echo start {number} >> '{0}'; sleep 0.2; echo end {number} >> '{0}'",
                journal.display()
            )
        };
        let (first, db, _job) =
            runner_with_one_job(temp.path(), "one-by-one", &script(1), None, 60).await;
        let (second, _job) = another_pipeline(&db, &first, &script(2), None).await;
        let (third, _job) = another_pipeline(&db, &first, &script(3), None).await;
        all_in_one_group(&db).await;

        let mut runs = Vec::new();
        for runner in [third, second, first] {
            runs.push(tokio::spawn(async move { runner.run().await }));
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        for run in runs {
            ended(run).await;
        }
        assert_eq!(
            std::fs::read_to_string(&journal).unwrap(),
            "start 1\nend 1\nstart 2\nend 2\nstart 3\nend 3\n"
        );
    }

    /// W5I-R1: the container of an interrupted pipeline went on for as long as
    /// the pipeline waited for its group, which a pipeline that waits for a
    /// person may hold for days.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_container_is_removed_before_its_pipeline_waits_for_the_group() {
        let temp = tempfile::tempdir().unwrap();
        let (next, db, job, docker) =
            container_that_outlived_its_server(temp.path(), "waits-in-group", "first-host").await;
        let ahead = pipeline_ops::create_pipeline(
            &db,
            next.repo_id,
            &"0".repeat(40),
            "refs/heads/main",
            "push",
            None,
        )
        .await
        .unwrap();
        // An older pipeline than the interrupted one.
        db.execute_unprepared(&format!(
            "UPDATE pipelines SET id = 0, status = 'manual' WHERE id = {}",
            ahead.id
        ))
        .await
        .unwrap();
        all_in_one_group(&db).await;
        let calls = || std::fs::read_to_string(docker.join("calls")).unwrap();

        let run = tokio::spawn(async move { next.run().await });
        wait_until(
            "the container goes on while its pipeline waits for the group",
            || calls().contains("rm "),
        )
        .await;
        assert_eq!(calls().lines().count(), 2, "{}", calls());

        assert!(pipeline_ops::cancel_pipeline_chain(&db, 0).await.unwrap());
        ended(run).await;
        let finished = pipeline_ops::get_job(&db, job.id).await.unwrap().unwrap();
        assert_eq!(finished.status, "success", "{:?}", finished.log);
    }

    /// W5I-R1: a second runner that had waited for the lock went on with a
    /// pipeline the first had left to a person: `manual` turned into `running`,
    /// and whoever came to start the job or to approve it was refused.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_pipeline_that_waits_for_a_person_is_not_woken_by_a_second_runner() {
        for status in ["manual", "waiting_approval"] {
            let temp = tempfile::tempdir().unwrap();
            let (runner, db, job) =
                runner_with_one_job(temp.path(), "left-to-a-person", "true", None, 60).await;
            let id = runner.pipeline_id;
            let runner = std::sync::Arc::new(runner);
            pipeline_ops::update_pipeline_status(&db, id, status, None, None)
                .await
                .unwrap();

            let first = worked_on_elsewhere(&runner);
            let second = std::sync::Arc::clone(&runner);
            let run = tokio::spawn(async move { second.run().await });
            wait_until(
                "a second runner waits for a pipeline that waits for a person",
                || run.is_finished(),
            )
            .await;
            ended(run).await;
            drop(first);
            // The first may give the lock back at the very moment it is asked for.
            runner.run().await.unwrap();

            assert_eq!(pipeline_status(&db, id).await, status);
            let job = pipeline_ops::get_job(&db, job.id).await.unwrap().unwrap();
            assert_eq!(job.status, "pending", "{status}");
        }
    }

    /// W5I-R2: a canceled pipeline no longer held its `concurrency.group`, even
    /// with its container still at work, and the next deploy began beside it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_group_is_busy_while_a_container_of_a_canceled_pipeline_is() {
        let temp = tempfile::tempdir().unwrap();
        let (canceled, db, _job, docker) =
            container_that_outlived_its_server(temp.path(), "canceled-container", "first-host")
                .await;
        let (next, job) = another_pipeline(&db, &canceled, "make", Some("fixture:success")).await;
        all_in_one_group(&db).await;
        assert!(
            pipeline_ops::cancel_pipeline_chain(&db, canceled.pipeline_id)
                .await
                .unwrap()
        );
        // The daemon that has the container is out of reach for now.
        std::fs::write(docker.join("daemon"), "second-host").unwrap();

        let run = tokio::spawn(async move { next.run().await });
        let reason = what_it_waits_for(&db, job.id).await;
        assert!(
            reason.contains(&format!("#{}", canceled.pipeline_id)) && reason.contains("first-host"),
            "{reason}"
        );
        assert!(canceled.containers_record_path().exists());

        std::fs::write(docker.join("daemon"), "first-host").unwrap();
        ended(run).await;
        let calls = std::fs::read_to_string(docker.join("calls")).unwrap();
        let kinds: Vec<&str> = calls
            .lines()
            .map(|call| call.split(' ').next().unwrap())
            .collect();
        assert_eq!(kinds, ["start", "rm", "start"], "{calls}");
        assert!(!canceled.containers_record_path().exists());
        assert!(!canceled.workspace_path().exists());
        let finished = pipeline_ops::get_job(&db, job.id).await.unwrap().unwrap();
        assert_eq!(finished.status, "success", "{:?}", finished.log);
    }

    /// W5I-R2, for a job without a container: its shell outlived the server and
    /// holds the lock of the canceled pipeline.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_group_is_busy_while_a_process_of_a_canceled_pipeline_is() {
        let temp = tempfile::tempdir().unwrap();
        let (canceled, db, _job) =
            runner_with_one_job(temp.path(), "canceled-process", "true", None, 60).await;
        let (next, job) = another_pipeline(&db, &canceled, "true", None).await;
        all_in_one_group(&db).await;
        canceled.prepare_workspace().await.unwrap();
        let shell = worked_on_elsewhere(&canceled);
        assert!(
            pipeline_ops::cancel_pipeline_chain(&db, canceled.pipeline_id)
                .await
                .unwrap()
        );

        let run = tokio::spawn(async move { next.run().await });
        let reason = what_it_waits_for(&db, job.id).await;
        assert!(
            reason.contains(&format!("#{}", canceled.pipeline_id)),
            "{reason}"
        );
        assert!(canceled.workspace_path().exists());

        drop(shell);
        ended(run).await;
        let finished = pipeline_ops::get_job(&db, job.id).await.unwrap().unwrap();
        assert_eq!(finished.status, "success", "{:?}", finished.log);
    }

    /// W5I-R2: the runner the recovery starts for a finished pipeline removes
    /// what is left of it, and runs none of its jobs.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_runner_of_a_canceled_pipeline_only_removes_what_is_left_of_it() {
        let temp = tempfile::tempdir().unwrap();
        let (next, db, job, docker) =
            container_that_outlived_its_server(temp.path(), "canceled-leftover", "first-host")
                .await;
        assert!(pipeline_ops::cancel_pipeline_chain(&db, next.pipeline_id)
            .await
            .unwrap());

        next.run().await.unwrap();

        let calls = std::fs::read_to_string(docker.join("calls")).unwrap();
        assert_eq!(calls.lines().count(), 2, "{calls}");
        assert!(calls.contains("\nrm "), "{calls}");
        assert!(!next.containers_record_path().exists());
        assert!(!next.workspace_path().exists());
        assert_eq!(pipeline_status(&db, next.pipeline_id).await, "canceled");
        let job = pipeline_ops::get_job(&db, job.id).await.unwrap().unwrap();
        assert_eq!(job.status, "canceled");
    }

    /// card_e29c8d4274af: a run that cannot lay down its workspace settles the
    /// whole graph, not only its root.
    ///
    /// `prepare_workspace` fails here for the most ordinary reason there is —
    /// the repository path is a directory, not a git repository, so
    /// `git worktree add` refuses. Before the fix `run` wrote the pipeline row
    /// and returned, leaving the stage and both jobs `pending` under a `failed`
    /// pipeline: work nothing will ever schedule, advertised as waiting, with
    /// no reason recorded anywhere a person looks.
    #[tokio::test]
    async fn a_workspace_that_cannot_be_prepared_settles_the_whole_graph() {
        let temp = tempfile::tempdir().unwrap();
        let db = rg_db::connect_with_pool(
            &format!("sqlite://{}?mode=rwc", temp.path().join("ci.db").display()),
            rg_db::TEST_CONNECT_TIMEOUT_SECS,
            rg_db::DEFAULT_IDLE_TIMEOUT_SECS,
            rg_db::DEFAULT_MAX_CONNECTIONS,
        )
        .await
        .unwrap();
        rg_db::run_migrations(&db).await.unwrap();
        let user = rg_db::ops::user_ops::create_user(
            &db,
            "workspace-owner",
            "workspace-owner@example.invalid",
            "unused",
            "Workspace Owner",
        )
        .await
        .unwrap();
        let now = chrono::Utc::now();
        let repository = rg_db::ops::repo_ops::create(
            &db,
            rg_db::entities::repository::ActiveModel {
                id: NotSet,
                owner_id: Set(user.id),
                name: Set("repo".into()),
                description: Set(None),
                is_private: Set(true),
                default_branch: Set("main".into()),
                fork_id: Set(None),
                stars_count: Set(0),
                forks_count: Set(0),
                org_id: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
                deleted_at: Set(None),
                origin_repo_id: Set(None),
            },
        )
        .await
        .unwrap();
        let pipeline = pipeline_ops::create_pipeline(
            &db,
            repository.id,
            "1234567890123456789012345678901234567890",
            "refs/heads/main",
            "push",
            Some(user.id),
        )
        .await
        .unwrap();
        let stage = pipeline_ops::create_stage(&db, pipeline.id, "test", 0)
            .await
            .unwrap();
        let mut job_ids = Vec::new();
        for name in ["build", "lint"] {
            job_ids.push(
                pipeline_ops::create_job(
                    &db, stage.id, name, "true", None, None, None, None, None, None, false, None,
                    None, None,
                )
                .await
                .unwrap()
                .id,
            );
        }

        // A directory, not a git repository: `git worktree add` refuses, which
        // is the shape of every real workspace failure — a repo that was
        // deleted, a bind mount that is not there, a path the server cannot
        // read.
        let repo_path = temp.path().join("repos/workspace-owner/repo.git");
        std::fs::create_dir_all(&repo_path).unwrap();
        let mut runner = PipelineRunner::new_local_only(
            db.clone(),
            &temp.path().join("repos"),
            &repo_path,
            pipeline.id,
        );
        runner.set_repo_id(repository.id);

        let error = runner
            .run()
            .await
            .expect_err("a workspace that cannot be prepared is not a successful run");
        assert!(
            format!("{error:#}").contains("worktree"),
            "the failure under test is the worktree one: {error:#}"
        );

        assert_eq!(
            pipeline_ops::get_pipeline(&db, pipeline.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "failed"
        );
        assert_eq!(
            pipeline_ops::get_stage_by_id(&db, stage.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "failed",
            "the stage was left waiting under a pipeline that had already failed"
        );
        for job_id in job_ids {
            let job = pipeline_ops::get_job(&db, job_id).await.unwrap().unwrap();
            assert_eq!(
                job.status, "failed",
                "job {job_id} was left pending under a failed pipeline"
            );
            assert!(
                job.log
                    .as_deref()
                    .is_some_and(|log| log.contains("could not prepare the workspace")),
                "job {job_id} settled without saying why: {:?}",
                job.log
            );
        }
    }

    #[allow(dead_code)]
    mod repeated_tree {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/support/repeated_tree.rs"
        ));
    }

    /// card_8650ef30723b: 100 000 files are three objects. A commit that is more
    /// than the operator allows fails its jobs with the reason, and none of its
    /// files gets to the disk; one that is exactly as much is laid out.
    #[tokio::test]
    async fn a_commit_past_the_workspace_limits_is_not_laid_out() {
        use gix::objs::tree::EntryKind;

        let temp = tempfile::tempdir().unwrap();
        let mut runner = cache_runner(temp.path()).await;
        let gateway = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
        gateway
            .run_or_bail(&["init", "-q", "--bare"], Some(&runner.repo_path))
            .unwrap();
        let commit = {
            let repo = rg_git::repository::open(&runner.repo_path).unwrap();
            let blob = repo.write_blob("twelve bytes").unwrap().detach();
            let files = repeated_tree::tree_of(&repo, EntryKind::Blob, blob, 3);
            let small = repeated_tree::tree_of(&repo, EntryKind::Tree, files, 2);
            let base = repo
                .write_object(gix::objs::Tree::empty())
                .unwrap()
                .detach();
            move |large: bool| {
                let more = if large {
                    repeated_tree::large_tree(&repo, blob)
                } else {
                    small
                };
                repeated_tree::commit_with(&repo, base, more, true)
            }
        };
        let (small, large) = (commit(false), commit(true));
        let limits = |files, bytes| rg_core::storage_quota::StorageLimits {
            ci_workspace_max_files: files,
            ci_workspace_max_bytes: bytes,
            ..Default::default()
        };
        // `~more`, two directories in it and three files in each.
        for (sha, limits, refusal) in [
            (&small, limits(Some(9), Some(72)), None),
            (
                &small,
                limits(Some(8), None),
                Some("9 files and directories, and `[ci].workspace_max_files` allows 8"),
            ),
            (
                &small,
                limits(None, Some(71)),
                Some("72 bytes of files, and `[ci].workspace_max_mb` allows 0 MiB (71 bytes)"),
            ),
            (
                &large,
                limits(Some(100_100), None),
                Some("100101 files and directories, and `[ci].workspace_max_files` allows 100100"),
            ),
        ] {
            let pipeline = pipeline_ops::create_pipeline(
                &runner.db,
                runner.repo_id,
                sha,
                "refs/heads/main",
                "push",
                None,
            )
            .await
            .unwrap();
            runner.pipeline_id = pipeline.id;
            runner.set_storage_limits(limits);
            let prepared = runner.prepare_workspace().await;
            let workspace = runner.workspace_path();
            let Some(refusal) = refusal else {
                prepared.unwrap();
                assert!(workspace.join("~more/0001/0002").is_file());
                continue;
            };
            let error = format!("{:#}", prepared.expect_err(refusal));
            assert!(error.contains(refusal), "{error}");
            assert!(!workspace.exists(), "{}", workspace.display());
        }
    }

    #[tokio::test]
    async fn repository_scoped_cache_round_trips_workspace_paths() {
        let temp = tempfile::tempdir().unwrap();
        let runner = cache_runner(temp.path()).await;
        let workspace = runner.workspace_path();
        std::fs::create_dir_all(workspace.join("target")).unwrap();
        std::fs::write(workspace.join("target/cache.txt"), "cached").unwrap();
        runner
            .save_cache("build-main", &["target".into()])
            .await
            .unwrap();
        std::fs::remove_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        runner
            .restore_cache("build-main", &Default::default())
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(workspace.join("target/cache.txt")).unwrap(),
            "cached"
        );
    }

    #[test]
    fn a_packing_that_is_stopped_reads_no_more_of_its_archive() {
        let temp = tempfile::tempdir().unwrap();
        let archive = temp.path().join("archive.tar");
        std::fs::write(&archive, "packed").unwrap();
        let packing = StopOnDrop::default();
        let stop = packing.stop();
        assert_eq!(hash_archive(&archive, &stop).unwrap().len(), 64);
        drop(packing);
        hash_archive(&archive, &stop).unwrap_err();
    }

    /// The server unpacks a cache for its own runner, and a separate runner may
    /// have sent it.
    #[tokio::test]
    async fn a_cache_with_a_name_of_megabytes_is_not_unpacked() {
        use sea_orm::EntityTrait as _;
        let temp = tempfile::tempdir().unwrap();
        let runner = cache_runner(temp.path()).await;
        save_workspace_cache(&runner, "deps", "cached")
            .await
            .unwrap();
        let mut said = tar::Header::new_gnu();
        said.set_entry_type(tar::EntryType::GNULongName);
        said.set_size(32 * 1024 * 1024);
        said.set_cksum();
        let mut archive = said.as_bytes().to_vec();
        archive.resize(archive.len() + 32 * 1024 * 1024, b'a');
        let stored = std::fs::read_dir(runner.cache_archive_dir())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|extension| extension == "tar"))
            .unwrap();
        std::fs::write(&stored, archive).unwrap();
        // As if it had come that way.
        let digest = hash_archive(&stored, &Stop::default()).unwrap();
        rg_db::entities::ci_cache_entry::Entity::update_many()
            .col_expr(
                rg_db::entities::ci_cache_entry::Column::Sha256,
                sea_orm::sea_query::Expr::value(digest),
            )
            .exec(&runner.db)
            .await
            .unwrap();

        let error = runner
            .restore_cache("deps", &Default::default())
            .await
            .unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("before its content"), "{error}");
    }

    /// The embedded runner publishes without a route in front of it, so the
    /// repository budget has to hold here as it does on the runner routes: a
    /// cache or an artifact past it is refused and leaves no row behind, and
    /// the same runner without a budget stores both.
    #[tokio::test]
    async fn caches_and_artifacts_past_the_repository_budget_are_refused() {
        let temp = tempfile::tempdir().unwrap();
        let mut runner = cache_runner(temp.path()).await;
        runner.set_storage_limits(rg_core::storage_quota::StorageLimits {
            repo_quota_bytes: Some(1),
            ..Default::default()
        });
        let refused = |error: anyhow::Error| {
            assert!(
                error
                    .downcast_ref::<rg_core::error::PayloadTooLarge>()
                    .is_some(),
                "a budget refusal must stay a typed 413, got {error:#}"
            );
        };

        refused(
            save_workspace_cache(&runner, "build-main", "more than one byte")
                .await
                .expect_err("a cache past the budget must be refused"),
        );
        assert_eq!(
            rg_db::ops::ci_retention_ops::repo_cache_usage(&runner.db, runner.repo_id)
                .await
                .unwrap(),
            (0, 0)
        );

        let stage = pipeline_ops::create_stage(&runner.db, runner.pipeline_id, "build", 0)
            .await
            .unwrap();
        let job = pipeline_ops::create_job(
            &runner.db, stage.id, "build", "true", None, None, None, None, None, None, false, None,
            None, None,
        )
        .await
        .unwrap();
        let workspace = runner.workspace_path();
        std::fs::create_dir_all(workspace.join("dist")).unwrap();
        std::fs::write(workspace.join("dist/app.bin"), "built").unwrap();
        refused(
            runner
                .publish_artifact(job.id, "dist", &["dist".into()])
                .await
                .expect_err("an artifact past the budget must be refused"),
        );
        assert_eq!(
            rg_db::ops::artifact_ops::repo_usage(&runner.db, runner.repo_id)
                .await
                .unwrap(),
            (0, 0)
        );

        runner.set_storage_limits(rg_core::storage_quota::StorageLimits::default());
        save_workspace_cache(&runner, "build-main", "more than one byte")
            .await
            .expect("no budget, no refusal");
        runner
            .publish_artifact(job.id, "dist", &["dist".into()])
            .await
            .expect("no budget, no refusal");
        assert_eq!(
            rg_db::ops::artifact_ops::repo_usage(&runner.db, runner.repo_id)
                .await
                .unwrap()
                .0,
            1
        );
    }

    /// The archive lives in a directory derived from the repository storage
    /// root — nothing an operator can guess. A save failure that only says
    /// `Permission denied (os error 13)` names neither the file nor the
    /// directory to fix, which is exactly what a bind-mounted repo root owned by
    /// another uid produces.
    #[tokio::test]
    async fn cache_save_failure_names_the_archive_directory_and_the_remedy() {
        let temp = tempfile::tempdir().unwrap();
        let runner = cache_runner(temp.path()).await;
        let archive_dir = runner.cache_archive_dir();
        // A regular file where `_ci_cache/` belongs fails the directory
        // creation deterministically, independent of the uid the tests run as.
        std::fs::write(archive_dir.parent().unwrap(), "not a directory").unwrap();

        let error = runner
            .save_cache("build-main", &["target".into()])
            .await
            .expect_err("save must fail when the cache directory cannot be created");
        let rendered = format!("{error:#}");

        assert!(
            rendered.contains(&archive_dir.display().to_string()),
            "{rendered}"
        );
        assert!(rendered.contains("CI cache directory"), "{rendered}");
        assert!(rendered.contains("_ci_cache/<repo_id>/"), "{rendered}");
    }

    /// Everything left lying in the repository's cache directory, sorted.
    impl PipelineRunner {
        async fn save_cache(&self, key: &str, paths: &[String]) -> Result<()> {
            let packed = self.pack_cache(paths, &Default::default()).await?;
            self.publish_cache(key, packed, None).await
        }

        async fn publish_artifact(&self, job_id: i64, name: &str, paths: &[String]) -> Result<()> {
            let packed = self.pack_artifact(job_id, name, paths, true).await?;
            self.store_artifact(job_id, None, name, &packed.0)
                .await
                .map(|_| ())
        }
    }

    fn cache_dir_leftovers(directory: &std::path::Path) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(directory) else {
            return Vec::new();
        };
        let mut names: Vec<String> = entries
            .filter_map(|entry| Some(entry.ok()?.file_name().to_string_lossy().into_owned()))
            .collect();
        names.sort();
        names
    }

    /// Put `content` in the workspace and save it under `key`.
    async fn save_workspace_cache(runner: &PipelineRunner, key: &str, content: &str) -> Result<()> {
        let workspace = runner.workspace_path();
        std::fs::create_dir_all(workspace.join("target")).unwrap();
        std::fs::write(workspace.join("target/cache.txt"), content).unwrap();
        runner.save_cache(key, &["target".into()]).await
    }

    /// What a restore into an emptied workspace produces.
    async fn restored_cache_content(runner: &PipelineRunner, key: &str) -> Option<String> {
        let workspace = runner.workspace_path();
        if workspace.exists() {
            std::fs::remove_dir_all(&workspace).unwrap();
        }
        std::fs::create_dir_all(&workspace).unwrap();
        runner
            .restore_cache(key, &Default::default())
            .await
            .unwrap();
        std::fs::read_to_string(workspace.join("target/cache.txt")).ok()
    }

    /// A save that fails after packing must leave the previous run's cache
    /// exactly where it was.
    ///
    /// This is the retry case: a repeat of a key that already has an archive.
    /// Packing over the stable `<hash>.tar` destroyed it before anything had
    /// confirmed the new one, and the compensation then deleted that same path
    /// as if the failed save owned it — so one failed retry turned a working
    /// cache into a row pointing at bytes that no longer exist.
    #[tokio::test]
    async fn a_failed_second_save_keeps_the_previous_cache_restorable() {
        let temp = tempfile::tempdir().unwrap();
        let runner = cache_runner(temp.path()).await;
        save_workspace_cache(&runner, "build-main", "first")
            .await
            .unwrap();
        let published = cache_dir_leftovers(&runner.cache_archive_dir());

        // The row exists now, so the second save updates it — and that update is
        // the last step before the new archive would become the live one.
        runner
            .db
            .execute_unprepared(
                "CREATE TRIGGER fk_fault_cache_update BEFORE UPDATE ON ci_cache_entries \
                 BEGIN SELECT RAISE(ABORT, 'injected failure: UPDATE on ci_cache_entries'); END;",
            )
            .await
            .unwrap();
        save_workspace_cache(&runner, "build-main", "second")
            .await
            .expect_err("save must fail when the cache entry cannot be recorded");
        runner
            .db
            .execute_unprepared("DROP TRIGGER fk_fault_cache_update")
            .await
            .unwrap();

        assert_eq!(
            restored_cache_content(&runner, "build-main")
                .await
                .as_deref(),
            Some("first"),
            "the failed retry destroyed the cache the live entry still names"
        );
        assert_eq!(
            cache_dir_leftovers(&runner.cache_archive_dir()),
            published,
            "the failed retry kept an archive no row points at"
        );
    }

    /// A save that succeeds owns the archive it replaced, and takes it with it.
    ///
    /// The other half of the same rule: only a save that got its row through may
    /// remove the previous one's bytes. Skipping that leaves one dead archive
    /// per run — retention walks rows, so nothing else would ever collect them.
    #[tokio::test]
    async fn a_successful_save_retires_the_archive_it_replaced() {
        let temp = tempfile::tempdir().unwrap();
        let runner = cache_runner(temp.path()).await;
        save_workspace_cache(&runner, "build-main", "first")
            .await
            .unwrap();
        save_workspace_cache(&runner, "build-main", "second")
            .await
            .unwrap();

        assert_eq!(
            cache_dir_leftovers(&runner.cache_archive_dir()).len(),
            1,
            "the superseded archive stayed on disk with nothing naming it"
        );
        assert_eq!(
            restored_cache_content(&runner, "build-main")
                .await
                .as_deref(),
            Some("second"),
        );
    }

    /// An archive whose entry was never recorded must not stay on disk.
    ///
    /// A first save has no previous archive to fall back on, so its own bytes
    /// are the only thing on disk — and until the row lands they are invisible
    /// to retention (which walks rows) and unreachable through `download_cache`
    /// (which resolves through the database).
    #[tokio::test]
    async fn a_cache_archive_whose_entry_was_not_recorded_is_removed() {
        let temp = tempfile::tempdir().unwrap();
        let runner = cache_runner(temp.path()).await;

        // Take the retention policy away: `get_policy` sits after the archive is
        // packed and before the row, which is exactly the stretch that had no
        // cleanup.
        runner
            .db
            .execute_unprepared("DROP TABLE ci_retention_policies")
            .await
            .unwrap();

        save_workspace_cache(&runner, "build-main", "cached")
            .await
            .expect_err("save must fail when the retention policy cannot be read");

        assert_eq!(
            cache_dir_leftovers(&runner.cache_archive_dir()),
            Vec::<String>::new(),
            "the failed save kept an archive no row points at"
        );
    }

    /// The embedded writer must refuse before the final archive rename when it
    /// cannot make the recovery intent durable. Removing its call to the shared
    /// publication boundary makes this save succeed and leaves an unjournalled
    /// final archive, so the assertion is mutation-sensitive to this producer.
    #[tokio::test]
    async fn embedded_cache_publication_refuses_an_unwritable_journal() {
        let temp = tempfile::tempdir().unwrap();
        let runner = cache_runner(temp.path()).await;
        std::fs::create_dir_all(runner.storage_root().join("_deleted")).unwrap();
        std::fs::write(
            runner.storage_root().join("_deleted/journal"),
            b"not a directory",
        )
        .unwrap();

        let error = save_workspace_cache(&runner, "build-main", "cached")
            .await
            .expect_err("save must refuse an unjournalled final publication");

        assert!(
            format!("{error:#}").contains("deletion journal entry"),
            "the save failed outside the durable publication boundary: {error:#}"
        );
        assert!(
            rg_db::ops::ci_retention_ops::find_cache_entry(
                &runner.db,
                runner.repo_id,
                &rg_core::ci_cache::scope_of_pipeline(&runner.db, runner.pipeline_id)
                    .await
                    .unwrap()
                    .save_hash("build-main")
            )
            .await
            .unwrap()
            .is_none(),
            "the embedded runner recorded a cache row without durable recovery intent"
        );
        assert_eq!(
            cache_dir_leftovers(&runner.cache_archive_dir()),
            Vec::<String>::new(),
            "the embedded runner published final cache bytes without durable recovery intent"
        );
    }

    /// A cache failure never fails the job, so the job log is the only place
    /// its author will ever see it — the server log belongs to the operator.
    #[test]
    fn job_notices_are_appended_to_the_log_line_by_line() {
        let log = append_job_notices(
            "building".into(),
            &["CI cache save failed: /srv/_ci_cache/1/ab.tar\n  hint: chown it".into()],
        );

        assert_eq!(
            log,
            "building\n\
             [plombir-git] CI cache save failed: /srv/_ci_cache/1/ab.tar\n\
             [plombir-git]   hint: chown it\n"
        );
        assert_eq!(append_job_notices("kept".into(), &[]), "kept");
    }

    /// A repository with one commit, plus the migrated database behind it.
    ///
    /// The same shape `persisted_job_variables_reach_the_local_runner` builds
    /// inline; factored out because the shutdown test needs an identical one and
    /// two copies of a git fixture drift.
    async fn repo_with_one_commit(
        temp: &std::path::Path,
        slug: &str,
    ) -> (
        rg_db::DatabaseConnection,
        rg_db::entities::repository::Model,
        std::path::PathBuf,
        String,
        i64,
    ) {
        let db = rg_db::connect_with_pool(
            &format!("sqlite://{}?mode=rwc", temp.join("ci.db").display()),
            rg_db::TEST_CONNECT_TIMEOUT_SECS,
            rg_db::DEFAULT_IDLE_TIMEOUT_SECS,
            rg_db::DEFAULT_MAX_CONNECTIONS,
        )
        .await
        .unwrap();
        rg_db::run_migrations(&db).await.unwrap();
        let user = rg_db::ops::user_ops::create_user(
            &db,
            slug,
            &format!("{slug}@example.com"),
            "unused",
            "CI Owner",
        )
        .await
        .unwrap();
        let now = chrono::Utc::now();
        let repo = rg_db::ops::repo_ops::create(
            &db,
            rg_db::entities::repository::ActiveModel {
                id: NotSet,
                owner_id: Set(user.id),
                name: Set(slug.into()),
                description: Set(None),
                is_private: Set(true),
                default_branch: Set("main".into()),
                fork_id: Set(None),
                stars_count: Set(0),
                forks_count: Set(0),
                org_id: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
                deleted_at: Set(None),
                origin_repo_id: Set(None),
            },
        )
        .await
        .unwrap();
        let repo_path = temp.join(format!("repos/{slug}/{slug}.git"));
        std::fs::create_dir_all(&repo_path).unwrap();
        let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
        assert!(git.run(&["init"], Some(&repo_path)).unwrap().success());
        assert!(git
            .run(&["config", "user.name", "CI Test"], Some(&repo_path))
            .unwrap()
            .success());
        assert!(git
            .run(
                &["config", "user.email", "ci@example.com"],
                Some(&repo_path)
            )
            .unwrap()
            .success());
        std::fs::write(repo_path.join("README.md"), "workspace").unwrap();
        assert!(git
            .run(&["add", "README.md"], Some(&repo_path))
            .unwrap()
            .success());
        assert!(git
            .run(&["commit", "-m", "initial"], Some(&repo_path))
            .unwrap()
            .success());
        let commit_sha = git
            .run(&["rev-parse", "HEAD"], Some(&repo_path))
            .unwrap()
            .stdout_str()
            .trim()
            .to_owned();
        (db, repo, repo_path, commit_sha, user.id)
    }

    #[tokio::test]
    async fn embedded_hand_back_frees_artifact_quota_before_another_attempt() {
        for recovering in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let (runner, db, job) =
                runner_with_one_job(temp.path(), "freequota", "echo ok", None, 60).await;
            assert!(pipeline_ops::start_job_if_active(&db, job.id, None)
                .await
                .unwrap());
            let job = pipeline_ops::get_job(&db, job.id).await.unwrap().unwrap();
            let root = runner.storage_root().join("_artifacts");
            std::fs::create_dir_all(&root).unwrap();
            let path = root.join("old.tar");
            std::fs::write(&path, b"old").unwrap();
            rg_db::ops::artifact_ops::create_artifact(
                &db,
                job.id,
                "old",
                path.to_str().unwrap(),
                3,
                None,
                None,
            )
            .await
            .unwrap();
            if recovering {
                assert!(runner.take_back_interrupted_jobs().await.unwrap());
            } else {
                runner.hand_job_back(&job).await;
            }
            assert_eq!(
                pipeline_ops::get_job(&db, job.id)
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
                "pending"
            );
            assert_eq!(
                rg_db::ops::artifact_ops::repo_usage(&db, runner.repo_id)
                    .await
                    .unwrap(),
                (0, 0)
            );
            assert!(!path.exists());
        }
    }

    /// A one-job pipeline plus the embedded runner that will execute it.
    async fn runner_with_one_job(
        temp: &std::path::Path,
        slug: &str,
        script: &str,
        image: Option<&str>,
        timeout_seconds: i64,
    ) -> (
        PipelineRunner,
        rg_db::DatabaseConnection,
        rg_db::entities::pipeline_job::Model,
    ) {
        let (db, repo, repo_path, commit_sha, user_id) = repo_with_one_commit(temp, slug).await;
        let pipeline = rg_db::ops::pipeline_ops::create_pipeline(
            &db,
            repo.id,
            &commit_sha,
            "refs/heads/main",
            "manual",
            Some(user_id),
        )
        .await
        .unwrap();
        let stage = rg_db::ops::pipeline_ops::create_stage(&db, pipeline.id, "test", 0)
            .await
            .unwrap();
        let job = rg_db::ops::pipeline_ops::create_job(
            &db,
            stage.id,
            "timeout-contract",
            script,
            image,
            None,
            None,
            None,
            None,
            None,
            false,
            Some(timeout_seconds),
            None,
            None,
        )
        .await
        .unwrap();
        let mut runner = if image.is_some() {
            PipelineRunner::new(db.clone(), &temp.join("repos"), &repo_path, pipeline.id)
        } else {
            PipelineRunner::new_local_only(db.clone(), &temp.join("repos"), &repo_path, pipeline.id)
        };
        runner.set_repo_id(repo.id);
        if image.is_none() {
            runner.set_allow_host_runner(true);
        }
        (runner, db, job)
    }

    #[cfg(unix)]
    struct DockerFixture {
        root: std::path::PathBuf,
        program: std::path::PathBuf,
    }

    #[cfg(unix)]
    impl DockerFixture {
        fn new(root: &std::path::Path) -> Self {
            use std::os::unix::fs::PermissionsExt;

            std::fs::create_dir_all(root).unwrap();
            let program = root.join("docker-fixture");
            std::fs::write(
                &program,
                r#"#!/bin/sh
state=$(dirname "$0")
case "$1" in
  info)
    exit 0
    ;;
  version)
    # A daemon an agent run's network may sit on (`rg_process::egress`).
    echo 29.10.1
    exit 0
    ;;
  image)
    # `image inspect --format {{.Id}} -- <image>`: the ID names the image, so
    # `create` below can tell which one it was handed.
    for arg in "$@"; do image=$arg; done
    case "$image" in
      fixture:success) echo sha256:5555555555555555555555555555555555555555555555555555555555555555 ;;
      *) echo sha256:7777777777777777777777777777777777777777777777777777777777777777 ;;
    esac
    exit 0
    ;;
  rm)
    printf '%s\n' "$*" > "$state/rm.args"
    rm -f "$state/container.live"
    exit 0
    ;;
  network)
    # An agent run's internal network (`rg_process::egress`): created,
    # joined by its proxy, listed as gone.
    printf '%s\n' "$*" >> "$state/network.args"
    exit 0
    ;;
  ps)
    # By the name of a job: its container, while it is there.
    case "$*" in *name=^*) [ -e "$state/container.live" ] && printf '7%063d\n' 0 ;; esac
    exit 0
    ;;
  logs)
    echo "plombir-git egress proxy: listening on 0.0.0.0:3128"
    exit 0
    ;;
  inspect)
    echo "running 0"
    exit 0
    ;;
  create)
    # What the container's ID begins with says what it does.
    kind=7
    for arg in "$@"; do
      case "$arg" in
        sha256:5555555555555555555555555555555555555555555555555555555555555555) kind=5 ;;
        egress-proxy) kind=e ;;
      esac
    done
    [ "$kind" = e ] && args=egress.args || args=run.args
    printf '%s\n' "$@" > "$state/$args"
    printf '%s%063d\n' "$kind" 0
    exit 0
    ;;
  start)
    for id in "$@"; do :; done
    case "$id" in e*) echo "$id"; exit 0 ;; esac
    printf '%s\n' "$$" > "$state/client.pid"
    case "$id" in 5*) printf 'docker success\n'; exit 0 ;; esac
    : > "$state/client.live"
    : > "$state/container.live"
    (
      while [ -e "$state/container.live" ]; do
        sleep 0.02
      done
    ) &
    container_pid=$!
    printf '%s\n' "$container_pid" > "$state/container.pid"
    wait "$container_pid"
    while [ -e "$state/client.live" ]; do
      sleep 0.02
    done
    ;;
  *)
    exit 64
    ;;
esac
"#,
            )
            .unwrap();
            let mut permissions = std::fs::metadata(&program).unwrap().permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&program, permissions).unwrap();
            Self {
                root: root.to_path_buf(),
                program,
            }
        }

        fn pid(&self, name: &str) -> u32 {
            std::fs::read_to_string(self.root.join(name))
                .unwrap_or_else(|error| panic!("fixture did not record {name}: {error}"))
                .trim()
                .parse()
                .unwrap_or_else(|error| panic!("fixture recorded an invalid {name}: {error}"))
        }
    }

    #[cfg(unix)]
    impl Drop for DockerFixture {
        fn drop(&mut self) {
            for marker in ["container.live", "client.live"] {
                drop(std::fs::remove_file(self.root.join(marker)));
            }
            for pid_file in ["container.pid", "client.pid"] {
                let Ok(pid) = std::fs::read_to_string(self.root.join(pid_file)) else {
                    continue;
                };
                drop(
                    std::process::Command::new("kill")
                        .args(["-KILL", pid.trim()])
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .status(),
                );
            }
        }
    }

    #[cfg(unix)]
    fn process_is_alive(pid: u32) -> bool {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    #[cfg(unix)]
    fn recorded_pid(path: &std::path::Path) -> u32 {
        std::fs::read_to_string(path)
            .unwrap_or_else(|error| panic!("fixture did not record {}: {error}", path.display()))
            .trim()
            .parse()
            .unwrap_or_else(|error| {
                panic!("fixture recorded an invalid {}: {error}", path.display())
            })
    }

    #[cfg(unix)]
    struct RecordedPidCleanup(Vec<std::path::PathBuf>);

    #[cfg(unix)]
    impl Drop for RecordedPidCleanup {
        fn drop(&mut self) {
            for path in &self.0 {
                let Ok(pid) = std::fs::read_to_string(path) else {
                    continue;
                };
                drop(
                    std::process::Command::new("kill")
                        .args(["-KILL", pid.trim()])
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .status(),
                );
            }
        }
    }

    #[cfg(unix)]
    async fn assert_process_stops(pid: u32, description: &str) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while process_is_alive(pid) {
            assert!(
                std::time::Instant::now() < deadline,
                "{description} process {pid} survived job cleanup"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    /// Two in-process runners can receive the same local job ID while sharing
    /// one daemon. Removing either one's container must leave the other alive.
    #[cfg(unix)]
    #[tokio::test]
    async fn embedded_runners_with_the_same_job_id_remove_only_their_own_container() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let (mut first, db, job) = runner_with_one_job(
            temp.path(),
            "shared-daemon",
            "echo ready",
            Some("fixture:success"),
            60,
        )
        .await;
        let mut second =
            PipelineRunner::new(db, &first.storage_root, &first.repo_path, first.pipeline_id);
        let first_name = first.job_container_name(job.id);
        let second_name = second.job_container_name(job.id);
        assert_ne!(first_name, second_name);

        let program = temp.path().join("docker-remove-fixture");
        std::fs::write(
            &program,
            "#!/bin/sh\nstate=$(dirname \"$0\")\n[ \"$1\" = rm ] && [ \"$2 $3\" = '-f -v' ] || exit 64\nrm -f \"$state/$4\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        first.set_docker_program(&program);
        second.set_docker_program(&program);
        let first_marker = temp.path().join(&first_name);
        let second_marker = temp.path().join(&second_name);
        std::fs::write(&first_marker, b"").unwrap();
        std::fs::write(&second_marker, b"").unwrap();

        first.remove_job_container(job.id).await;
        assert!(!first_marker.exists());
        assert!(second_marker.exists());
        second.remove_job_container(job.id).await;
        assert!(!second_marker.exists());
    }

    /// A timed-out container job has two owners to stop: the Docker CLI child and
    /// the daemon-owned named container. The fixture deliberately keeps its
    /// client alive even after `rm` stops the simulated container, so removing
    /// either `kill_on_drop` or the timeout cleanup makes a different PID stay
    /// live and turns this test red (card_17e323af43fa).
    #[cfg(unix)]
    #[tokio::test]
    async fn a_timed_out_docker_job_kills_the_client_and_named_container() {
        let temp = tempfile::tempdir().unwrap();
        let fixture = DockerFixture::new(&temp.path().join("fake-docker"));
        let (mut runner, db, job) = runner_with_one_job(
            temp.path(),
            "docker-timeout",
            "sleep forever",
            Some("fixture:hang"),
            // Long enough for the clients that come before the container.
            5,
        )
        .await;
        runner.set_docker_program(&fixture.program);
        let container_name = runner.job_container_name(job.id);

        tokio::time::timeout(std::time::Duration::from_secs(30), runner.run())
            .await
            .expect("the embedded runner must return after its own timeout")
            .expect("a timed-out job is a recorded failure, not a runner error");

        let completed = rg_db::ops::pipeline_ops::get_job(&db, job.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(completed.status, "failed", "{:?}", completed.log);
        assert_eq!(completed.exit_code, Some(-1));
        assert!(
            completed
                .log
                .as_deref()
                .is_some_and(|log| log.contains("Job timed out after 5 seconds")),
            "{:?}",
            completed.log
        );
        assert_process_stops(fixture.pid("client.pid"), "docker client").await;
        assert_process_stops(fixture.pid("container.pid"), "docker container").await;
        assert_eq!(
            std::fs::read_to_string(fixture.root.join("rm.args"))
                .unwrap()
                .trim(),
            format!("rm -f -v {container_name}")
        );
        assert!(!fixture.root.join("container.live").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stopping_an_embedded_docker_job_removes_its_named_container() {
        let temp = tempfile::tempdir().unwrap();
        let fixture = DockerFixture::new(&temp.path().join("fake-docker"));
        let (mut runner, db, job) = runner_with_one_job(
            temp.path(),
            "docker-shutdown",
            "sleep forever",
            Some("fixture:hang"),
            60,
        )
        .await;
        runner.set_docker_program(&fixture.program);
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        runner.set_shutdown(Some(shutdown_rx));
        let execution = tokio::spawn(async move { runner.run().await });

        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !fixture.root.join("container.pid").exists() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the Docker job never started");
        shutdown_tx.send(true).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(15), execution)
            .await
            .expect("the runner did not stop")
            .expect("runner task panicked")
            .expect("a stopped runner is not a job failure");

        let handed_back = rg_db::ops::pipeline_ops::get_job(&db, job.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(handed_back.status, "pending");
        assert_eq!(
            std::fs::read_to_string(fixture.root.join("rm.args"))
                .unwrap()
                .trim(),
            format!("rm -f -v 7{:063}", 0)
        );
        assert_process_stops(fixture.pid("client.pid"), "docker client").await;
        assert_process_stops(fixture.pid("container.pid"), "docker container").await;
        assert!(!fixture.root.join("container.live").exists());
    }

    /// W18L-R3: a job that prints many short lines writes its row once for each
    /// piece of its live log, and those are few.
    #[cfg(unix)]
    #[tokio::test]
    async fn twenty_thousand_lines_are_few_writes_to_the_jobs_row() {
        use sea_orm::ConnectionTrait as _;

        let temp = tempfile::tempdir().unwrap();
        let script = "seq 20000 | while read -r n; do echo \"line $n\"; done";
        let (runner, db, job) =
            runner_with_one_job(temp.path(), "many-lines", script, None, 120).await;
        db.execute_unprepared(
            "CREATE TABLE written (was BIGINT, goes_on BIGINT, length BIGINT); \
             CREATE TRIGGER count_writes AFTER UPDATE ON pipeline_jobs \
             WHEN OLD.log_length <> NEW.log_length OR OLD.live_log_next <> NEW.live_log_next \
             BEGIN INSERT INTO written VALUES \
               (OLD.live_log_next, NEW.live_log_next, NEW.log_length); END;",
        )
        .await
        .unwrap();
        runner.run().await.unwrap();

        let writes: Vec<(i64, i64, i64)> = db
            .query_all_raw(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                "SELECT was, goes_on, length FROM written ORDER BY rowid",
            ))
            .await
            .unwrap()
            .iter()
            .map(|row| {
                let column = |name: &str| row.try_get::<i64>("", name).unwrap();
                (column("was"), column("goes_on"), column("length"))
            })
            .collect();
        let pieces = writes.len() - 1;
        assert!((1..=60).contains(&pieces), "{pieces} pieces: {writes:?}");
        for (number, (was, goes_on, _)) in (0_i64..).zip(&writes[..pieces]) {
            assert_eq!((*was, *goes_on), (number, number + 1), "{writes:?}");
        }
        let printed: usize = (1..=20_000).map(|n| format!("line {n}\n").len()).sum();
        let printed = i64::try_from(printed).unwrap();
        assert_eq!(writes[pieces - 1].2, printed, "all of it was shown live");
        assert_eq!(
            writes[pieces],
            (i64::try_from(pieces).unwrap(), -1, printed)
        );
        let job = rg_db::ops::pipeline_ops::get_job(&db, job.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!((job.status.as_str(), job.live_log_next), ("success", -1));
    }

    /// The services of a job that runs on the host are removed when the server
    /// stops. A daemon that refuses holds the stop up only so long, and a job whose
    /// services may still run is not given to another runner (W18L-R4).
    #[cfg(unix)]
    #[tokio::test]
    async fn stopping_hands_a_job_back_only_once_its_services_are_gone() {
        use std::os::unix::fs::PermissionsExt as _;

        for (rm, status) in [("exit 1", "running"), (": > \"$0.gone\"", "pending")] {
            let temp = tempfile::tempdir().unwrap();
            let (mut runner, db, mut job) =
                runner_with_one_job(temp.path(), "service-shutdown", "sleep 600", None, 60).await;
            assert!(
                rg_db::ops::pipeline_ops::start_job_if_active(&db, job.id, None)
                    .await
                    .unwrap()
            );
            job.job_context = Some(
                serde_json::json!({"services": [{"key": "db", "image": "fixture:db"}]}).to_string(),
            );
            let program = temp.path().join("docker-fixture");
            std::fs::write(
                &program,
                format!(
                    "#!/bin/sh\necho \"$*\" >> \"$0.calls\"\n\
                     case \"$1\" in ps) [ -e \"$0.gone\" ] || echo 0123456789ab ;; rm) {rm} ;; esac\n"
                ),
            )
            .unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
            runner.set_docker_program(&program);

            let begun = std::time::Instant::now();
            runner.hand_job_back(&job).await;
            let took = begun.elapsed();
            assert!(
                took < CONTAINER_REMOVAL_TIMEOUT + std::time::Duration::from_millis(1500),
                "{took:?}"
            );
            let calls = std::fs::read_to_string(temp.path().join("docker-fixture.calls")).unwrap();
            assert!(calls.contains("rm -f -v 0123456789ab"), "{calls}");
            assert!(!calls.contains("rm -f -v plombir-git-job"), "{calls}");
            let job = rg_db::ops::pipeline_ops::get_job(&db, job.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(job.status, status, "rm) {rm}");
        }
    }

    /// card_86454d687dcf: an agent run is not started over, so its pipeline ends when
    /// the server stops, or when the next one finds what a killed one left. Either
    /// way whoever waits for the pipeline is told, once.
    #[tokio::test]
    async fn an_agent_run_that_ends_with_its_server_is_announced_once() {
        use sea_orm::{ColumnTrait as _, EntityTrait as _, QueryFilter as _};

        if crate::isolated_observer_test(
            "runner::tests::an_agent_run_that_ends_with_its_server_is_announced_once",
        ) {
            return;
        }
        rg_core::metrics_hook::set_ci_job_finished_observer(observe_job_outcome);
        rg_core::metrics_hook::set_ci_pipeline_finished_observer(observe_pipeline_outcome);
        // Somebody else ended the pipeline, and its job was left as it was.
        for (slug, killed, over) in [
            ("agent-stopped", false, false),
            ("agent-killed", true, false),
            ("agent-over-stopped", false, true),
            ("agent-over-killed", true, true),
        ] {
            JOB_OUTCOMES.lock().unwrap().clear();
            PIPELINE_OUTCOMES.lock().unwrap().clear();
            let temp = tempfile::tempdir().unwrap();
            let (runner, db, job) =
                runner_with_one_job(temp.path(), slug, "sleep 600", None, 60).await;
            rg_db::entities::pipeline::Entity::update_many()
                .col_expr(
                    rg_db::entities::pipeline::Column::TriggerType,
                    sea_orm::sea_query::Expr::value(rg_core::ci::AGENT_RUN_EVENT),
                )
                .filter(rg_db::entities::pipeline::Column::Id.eq(runner.pipeline_id))
                .exec(&db)
                .await
                .unwrap();
            let webhook = rg_core::webhook::service::create_webhook(
                &db,
                None,
                runner.repo_id,
                &rg_core::webhook::service::CreateWebhookRequest {
                    url: "https://hooks.example.invalid/ci".to_string(),
                    content_type: None,
                    secret: None,
                    active: Some(true),
                    events: vec!["ci.status".to_string()],
                },
                "test-encryption-key",
                rg_core::webhook::transport::WebhookTransportPolicy::default(),
            )
            .await
            .unwrap();
            assert!(
                rg_db::ops::pipeline_ops::start_job_if_active(&db, job.id, None)
                    .await
                    .unwrap()
            );
            if over {
                rg_db::entities::pipeline::Entity::update_many()
                    .col_expr(
                        rg_db::entities::pipeline::Column::Status,
                        sea_orm::sea_query::Expr::value("failed"),
                    )
                    .filter(rg_db::entities::pipeline::Column::Id.eq(runner.pipeline_id))
                    .exec(&db)
                    .await
                    .unwrap();
            }
            if killed {
                runner.take_back().await.unwrap();
                runner.take_back().await.unwrap();
            } else {
                runner.hand_job_back(&job).await;
                runner.hand_job_back(&job).await;
            }

            let tracker = rg_core::task_tracker::delivery_tracker();
            tokio::time::timeout(std::time::Duration::from_secs(120), async {
                while !tracker.is_empty() {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("the webhook was sent");
            let told = rg_core::webhook::service::list_deliveries(&db, webhook.id)
                .await
                .unwrap();
            let once = usize::from(!over);
            assert_eq!(told.len(), once, "{slug}");
            assert_eq!(
                *JOB_OUTCOMES.lock().unwrap(),
                vec![("failed".to_string(), None); once],
                "{slug}"
            );
            assert_eq!(
                *PIPELINE_OUTCOMES.lock().unwrap(),
                vec!["failed"; once],
                "{slug}"
            );
            let after = rg_db::ops::pipeline_ops::get_job(&db, job.id)
                .await
                .unwrap()
                .unwrap();
            let status = if over { "running" } else { "failed" };
            assert_eq!(after.status, status, "{slug}");
            assert_eq!(after.log_length > 0, !over, "{slug}");
        }
    }

    /// card_f42b96e48e66: the embedded runner hands an agent run the result
    /// of the pipeline that carried it. A job that exited 0 without the run
    /// opening a pull request ends the run `failed`, says why, and takes the
    /// attempt's token with it.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_embedded_runner_hands_an_agent_run_its_outcome() {
        use sea_orm::{
            ActiveModelTrait as _, ColumnTrait as _, EntityTrait as _, QueryFilter as _,
        };

        let temp = tempfile::tempdir().unwrap();
        let fixture = DockerFixture::new(&temp.path().join("fake-docker"));
        let (mut runner, db, _job) = runner_with_one_job(
            temp.path(),
            "agent-outcome",
            "true",
            Some("fixture:success"),
            60,
        )
        .await;
        runner.set_docker_program(&fixture.program);
        let encryption_key = "runner-at-rest-encryption-key";
        runner.set_encryption_key(encryption_key.into());
        runner.set_oidc_token_url("https://forge.example/api/v1/ci/oidc/token".into());
        runner.set_agents_enabled(true);
        let pipeline = rg_db::entities::pipeline::Entity::find_by_id(runner.pipeline_id)
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let owner = rg_db::ops::repo_ops::find_by_id(&db, runner.repo_id)
            .await
            .unwrap()
            .unwrap()
            .owner_id;
        let bot = rg_core::user::bots::create_bot(
            &db,
            rg_core::user::service::LdapDirectories {
                encryption_key: "test-encryption-key",
                transport_policy: &Default::default(),
            },
            owner,
            "outcome-agent",
            None,
        )
        .await
        .unwrap();
        rg_db::ops::repo_collaborator_ops::create(
            &db,
            rg_db::entities::repo_collaborator::ActiveModel {
                repo_id: Set(runner.repo_id),
                user_id: Set(bot.id),
                permission: Set("write".to_string()),
                created_at: Set(chrono::Utc::now()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        rg_core::agent::profile::save(
            &db,
            &rg_core::auth::encryption::derive_key(encryption_key),
            &bot,
            rg_core::agent::profile::ProfileUpdate {
                enabled: true,
                preset: "custom".into(),
                image: Some("fixture:success".into()),
                command: Some("true".into()),
                runner_tags: None,
                model_key: rg_core::agent::profile::ModelKey::Keep,
                timeout_secs: Some(600),
                max_runs_per_day: None,
                max_iterations: None,
                can_create_issues: false,
                max_issues_per_run: None,
                egress_allow: Vec::new(),
                repository_ids: vec![runner.repo_id],
            },
        )
        .await
        .unwrap();
        let mut agent_run: rg_db::entities::pipeline::ActiveModel = pipeline.clone().into();
        agent_run.trigger_type = Set(rg_core::ci::AGENT_RUN_EVENT.to_string());
        agent_run.update(&db).await.unwrap();
        let run = rg_db::entities::agent_run::ActiveModel {
            bot_id: Set(bot.id),
            repository_id: Set(runner.repo_id),
            iteration: Set(1),
            triggered_by: Set(owner),
            trigger_key: Set("test:outcome-agent".into()),
            status: Set("queued".into()),
            active: Set(Some(true)),
            write_ref_prefix: Set(Some("refs/heads/agent/outcome-agent/".into())),
            commit_sha: Set(Some(pipeline.commit_sha.clone())),
            created_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();
        let attempt = rg_db::entities::agent_run_attempt::ActiveModel {
            run_id: Set(run.id),
            attempt: Set(1),
            pipeline_id: Set(Some(runner.pipeline_id)),
            created_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();

        runner.run().await.unwrap();

        let ended = rg_db::entities::agent_run::Entity::find_by_id(run.id)
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!((ended.status.as_str(), ended.active), ("failed", None));
        assert_eq!(
            ended.failure_reason.as_deref(),
            Some("the agent finished without opening a pull request")
        );
        assert!(
            rg_db::entities::access_token::Entity::find()
                .filter(rg_db::entities::access_token::Column::AgentRunAttemptId.eq(attempt.id))
                .one(&db)
                .await
                .unwrap()
                .is_none(),
            "the attempt's token outlived the run"
        );
        let run_args = std::fs::read_to_string(fixture.root.join("run.args")).unwrap();
        assert!(
            run_args.lines().any(|arg| arg == "PLOMBIR_AGENT_TOKEN"),
            "{run_args}"
        );
        assert!(
            !run_args.contains("ifp_"),
            "the token's value is on docker's command line: {run_args}"
        );
        // Behind its egress proxy (ADR-0001 D8): the job joined the internal
        // network the proxy is on, named the proxy in its proxy variables, and
        // the proxy was held to the run's allowlist.
        let network = run_args
            .lines()
            .skip_while(|arg| *arg != "--network")
            .nth(1)
            .unwrap_or_else(|| panic!("the agent's job joined no network: {run_args}"));
        assert!(network.ends_with("-net"), "{network}");
        assert!(
            run_args
                .lines()
                .any(|arg| arg == "HTTPS_PROXY=http://plombir-egress:3128"),
            "{run_args}"
        );
        let networks = std::fs::read_to_string(fixture.root.join("network.args")).unwrap();
        assert!(
            networks.lines().any(
                |line| line.starts_with("network create --internal --ipv6=false")
                    && line.ends_with(network)
            ),
            "{networks}"
        );
        let egress = std::fs::read_to_string(fixture.root.join("egress.args")).unwrap();
        assert!(
            egress.lines().any(|arg| arg == "--allow"),
            "the proxy was started with no allowlist: {egress}"
        );
        assert!(
            egress.lines().any(|arg| arg == "registry.npmjs.org"),
            "{egress}"
        );
    }

    /// card_a84b25c9efbe: everything the embedded runner writes about the job
    /// it holds — `running`, the heartbeat, the result, the stage and pipeline
    /// roll-up — goes through the write pool, and nothing it writes about the
    /// graph lands on the shared pool. The write pool here is one connection
    /// that gives up after two seconds, so a transaction that reached for the
    /// pool again from inside itself would fail this run instead of hanging.
    #[tokio::test]
    async fn the_embedded_runner_writes_the_graph_through_the_write_pool() {
        use std::sync::{Arc, Mutex};

        let temp = tempfile::tempdir().unwrap();
        let (mut runner, db, job) =
            runner_with_one_job(temp.path(), "write-pool", "sleep 1; echo built", None, 60).await;
        let url = format!("sqlite://{}?mode=rwc", temp.path().join("ci.db").display());
        let mut shared = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
            .await
            .unwrap();
        let mut write = rg_db::open_write_pool(&url, 2, 60, &shared).await.unwrap();
        let record = |pool: &mut rg_db::DatabaseConnection| {
            let sent: Arc<Mutex<Vec<String>>> = Arc::default();
            let sink = Arc::clone(&sent);
            pool.set_metric_callback(move |info| {
                let sql = info.statement.sql.clone();
                if sql.trim_start().to_ascii_uppercase().starts_with("UPDATE") {
                    sink.lock().unwrap().push(sql);
                }
            });
            sent
        };
        let on_shared = record(&mut shared);
        let on_write = record(&mut write);
        runner.db = shared.clone();
        runner.set_write_pool(write.clone());
        runner.set_job_heartbeat_interval(std::time::Duration::from_millis(100));

        tokio::time::timeout(std::time::Duration::from_secs(60), runner.run())
            .await
            .expect("the runner hung on its own write pool")
            .expect("the pipeline ran");

        let finished = rg_db::ops::pipeline_ops::get_job(&db, job.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(finished.status, "success", "{:?}", finished.log);
        let graph_tables = ["\"pipeline_jobs\"", "\"pipeline_stages\"", "\"pipelines\""];
        let written = on_write.lock().unwrap().clone();
        for table in graph_tables {
            assert!(
                written.iter().any(|sql| sql.contains(table)),
                "no {table} write went through the write pool: {written:?}"
            );
        }
        let heartbeats = written
            .iter()
            .filter(|sql| sql.contains("SET \"updated_at\" = ? WHERE \"pipeline_jobs\""))
            .count();
        assert!(
            heartbeats >= 2,
            "the heartbeat did not write through the write pool: {written:?}"
        );
        let leaked: Vec<String> = on_shared
            .lock()
            .unwrap()
            .iter()
            .filter(|sql| graph_tables.iter().any(|table| sql.contains(table)))
            .cloned()
            .collect();
        assert_eq!(
            leaked,
            Vec::<String>::new(),
            "graph writes on the shared pool"
        );
    }

    /// The timeout cleanup is exceptional: a normal Docker completion must
    /// still return its output and must not race a successful container with a
    /// force-remove.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_successful_docker_job_is_not_force_removed() {
        let temp = tempfile::tempdir().unwrap();
        let fixture = DockerFixture::new(&temp.path().join("fake-docker"));
        let (mut runner, db, job) = runner_with_one_job(
            temp.path(),
            "docker-success",
            "echo accepted",
            Some("fixture:success"),
            30,
        )
        .await;
        runner.set_docker_program(&fixture.program);

        runner.run().await.unwrap();

        let completed = rg_db::ops::pipeline_ops::get_job(&db, job.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(completed.status, "success", "{:?}", completed.log);
        assert_eq!(completed.exit_code, Some(0));
        assert!(completed.log.unwrap_or_default().contains("docker success"));
        assert!(
            !fixture.root.join("rm.args").exists(),
            "a successful container was force-removed"
        );
        // Container root under `--cap-drop ALL` cannot read an owner-only
        // workspace, and what it creates outlives the workspace cleanup.
        let run_args = std::fs::read_to_string(fixture.root.join("run.args")).unwrap();
        let run_args: Vec<&str> = run_args.lines().collect();
        let owner = rg_process::container_user().expect("a unix process has a uid");
        assert!(
            run_args
                .windows(2)
                .any(|pair| pair[0] == "--user" && pair[1] == owner),
            "the job container does not run as the workspace owner {owner}: {run_args:?}"
        );
        assert_process_stops(fixture.pid("client.pid"), "successful docker client").await;
    }

    /// `[ci]` job limits are what the job's real `docker create` carries — read
    /// back from the argv the Docker CLI received, not from `run_args`.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_operator_job_limits_reach_the_docker_run_of_an_embedded_job() {
        let temp = tempfile::tempdir().unwrap();
        let fixture = DockerFixture::new(&temp.path().join("fake-docker"));
        let (mut runner, db, job) = runner_with_one_job(
            temp.path(),
            "docker-limits",
            "echo accepted",
            Some("fixture:success"),
            30,
        )
        .await;
        runner.set_docker_program(&fixture.program);
        runner.set_job_limits(
            rg_process::docker_job::JobLimits::default()
                .with_memory("ci.job_memory", "12g")
                .and_then(|limits| limits.with_cpus("ci.job_cpus", "8"))
                .and_then(|limits| limits.with_pids("ci.job_pids", 4096))
                .unwrap(),
        );

        runner.run().await.unwrap();

        let completed = rg_db::ops::pipeline_ops::get_job(&db, job.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(completed.status, "success", "{:?}", completed.log);
        let run_args = std::fs::read_to_string(fixture.root.join("run.args")).unwrap();
        let run_args: Vec<&str> = run_args.lines().collect();
        for (flag, value) in [
            ("--memory", "12g"),
            ("--cpus", "8"),
            ("--pids-limit", "4096"),
        ] {
            assert!(
                run_args
                    .windows(2)
                    .any(|pair| pair[0] == flag && pair[1] == value),
                "the job container did not start with {flag} {value}: {run_args:?}"
            );
        }
    }

    fn label_images(images: &[(&str, &str)]) -> rg_process::label_images::LabelImages {
        let images = images.iter();
        let images = images
            .map(|(label, image)| (label.to_string(), image.to_string()))
            .collect();
        rg_process::label_images::LabelImages::read("ci.label_images", &images).unwrap()
    }

    async fn give_tags(db: &rg_db::DatabaseConnection, job_id: i64, tags: &[&str]) {
        let tags = serde_json::json!(tags);
        db.execute_unprepared(&format!(
            "UPDATE pipeline_jobs SET tags = '{tags}' WHERE id = {job_id}"
        ))
        .await
        .unwrap();
    }

    /// card_281ac9c66bdf: a job that names no image and asks for a label with one
    /// runs in a container of it, whether or not the host may run jobs, and its log
    /// says where the image is from. The image a job names itself comes first.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_job_without_an_image_runs_in_that_of_its_label() {
        const LABELLED: &str = "7777777777777777";
        const OWN: &str = "5555555555555555";
        for (own, host, tags, started) in [
            (None, false, &["ubuntu-latest"][..], Some(LABELLED)),
            (
                None,
                true,
                &["Self-Hosted", "UBUNTU-latest"],
                Some(LABELLED),
            ),
            (
                Some("fixture:success"),
                false,
                &["ubuntu-latest"],
                Some(OWN),
            ),
            (None, false, &["self-hosted"], None),
            (None, false, &[], None),
        ] {
            let case = format!("own {own:?}, host {host}, tags {tags:?}");
            let temp = tempfile::tempdir().unwrap();
            let fixture = DockerFixture::new(&temp.path().join("fake-docker"));
            let ran_here = temp.path().join("ran-here");
            let script = format!("touch '{}'", ran_here.display());
            let (mut runner, db, job) =
                runner_with_one_job(temp.path(), "of-a-label", &script, own, 30).await;
            give_tags(&db, job.id, tags).await;
            runner.docker_enabled = true;
            runner.set_docker_program(&fixture.program);
            runner.set_allow_host_runner(host);
            runner.set_label_images(label_images(&[("Ubuntu-Latest", "fixture:label")]));

            runner.run().await.unwrap();

            let ended = pipeline_ops::get_job(&db, job.id).await.unwrap().unwrap();
            let log = whole_log(&db, job.id).await;
            let run = std::fs::read_to_string(fixture.root.join("run.args")).unwrap_or_default();
            assert!(!ran_here.exists(), "{case}: it ran on the host");
            let said = "[plombir-git] This job names no image and runs in `fixture:label`, the \
                        image of its label `Ubuntu-Latest` (ci.label_images).\n";
            assert_eq!(
                log.starts_with(said),
                started == Some(LABELLED),
                "{case}: {log}"
            );
            match started {
                Some(image) => assert!(run.contains(image), "{case}: {run} {log}"),
                None => {
                    assert_eq!(
                        (run.as_str(), ended.status.as_str()),
                        ("", "failed"),
                        "{case}"
                    );
                    assert!(log.contains("(ci.label_images)"), "{case}: {log}");
                }
            }
        }
    }

    /// Without Docker such a job is refused, and is not run on the host instead: the
    /// refusal names the label and the image, which are not in the workflow.
    #[tokio::test]
    async fn a_job_with_an_image_of_its_label_is_refused_without_docker() {
        let temp = tempfile::tempdir().unwrap();
        let ran_here = temp.path().join("ran-here");
        let script = format!("touch '{}'", ran_here.display());
        let (mut runner, db, job) =
            runner_with_one_job(temp.path(), "no-docker", &script, None, 30).await;
        give_tags(&db, job.id, &["ubuntu-latest"]).await;
        runner.set_label_images(label_images(&[("ubuntu-latest", "node:22-bookworm")]));

        runner.run().await.unwrap();

        let ended = pipeline_ops::get_job(&db, job.id).await.unwrap().unwrap();
        let log = whole_log(&db, job.id).await;
        assert_eq!(ended.status, "failed", "{log}");
        assert!(!ran_here.exists(), "it ran on the host");
        for named in [
            "Docker is disabled",
            "`node:22-bookworm`",
            "`ubuntu-latest`",
        ] {
            assert!(log.contains(named), "{named}: {log}");
        }
    }

    /// Its containers are looked for when it is stopped, as those of a job that
    /// names an image are.
    #[tokio::test]
    async fn a_job_with_an_image_of_its_label_works_in_containers() {
        let temp = tempfile::tempdir().unwrap();
        let (mut runner, db, job) =
            runner_with_one_job(temp.path(), "stops", "true", None, 30).await;
        give_tags(&db, job.id, &["ubuntu-latest"]).await;
        let job = pipeline_ops::get_job(&db, job.id).await.unwrap().unwrap();
        assert!(!runner.works_in_containers(&job));
        runner.set_label_images(label_images(&[("ubuntu-latest", "node:22-bookworm")]));
        assert!(runner.works_in_containers(&job));
    }

    /// The embedded timeout owns the shell's whole process tree. Recording both
    /// PIDs before the wait makes the regression specific: direct-child cleanup
    /// alone kills the shell but leaves `sleep` alive (card_3d7ed7a5adee).
    #[cfg(unix)]
    #[tokio::test]
    async fn a_local_job_timeout_kills_the_shell_and_its_descendant() {
        let temp = tempfile::tempdir().unwrap();
        let shell_pid_file = temp.path().join("local-shell.pid");
        let child_pid_file = temp.path().join("local-child.pid");
        let _pid_cleanup = RecordedPidCleanup(vec![shell_pid_file.clone(), child_pid_file.clone()]);
        let script = format!(
            "printf '%s\\n' \"$$\" > '{}'; sleep 30 & child=$!; \
             printf '%s\\n' \"$child\" > '{}'; wait \"$child\"",
            shell_pid_file.display(),
            child_pid_file.display()
        );
        let (runner, db, job) =
            runner_with_one_job(temp.path(), "local-timeout", &script, None, 1).await;

        tokio::time::timeout(std::time::Duration::from_secs(15), runner.run())
            .await
            .expect("the local job must return after its timeout")
            .unwrap();

        let completed = rg_db::ops::pipeline_ops::get_job(&db, job.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(completed.status, "failed", "{:?}", completed.log);
        assert_eq!(completed.exit_code, Some(-1));
        assert!(completed
            .log
            .unwrap_or_default()
            .contains("Job timed out after 1 seconds"));
        assert_process_stops(recorded_pid(&shell_pid_file), "local shell").await;
        assert_process_stops(recorded_pid(&child_pid_file), "local shell descendant").await;
    }

    /// card_5d7e93c6948a: what a job printed before its time ran out stays in its
    /// log, and the reason is the last line of it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_job_out_of_time_keeps_what_it_printed() {
        let temp = tempfile::tempdir().unwrap();
        let script = "echo 'first line said this'; printf 'no newline'; sleep 60";
        let (runner, db, job) =
            runner_with_one_job(temp.path(), "timeout-log", script, None, 2).await;
        tokio::time::timeout(std::time::Duration::from_secs(30), runner.run())
            .await
            .expect("the job returns after its timeout")
            .unwrap();
        let job = rg_db::ops::pipeline_ops::get_job(&db, job.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(job.status, "failed");
        assert_eq!(
            job.log.as_deref(),
            Some("first line said this\nno newline\nJob timed out after 2 seconds\n")
        );
    }

    /// The same for a job of steps: the steps that ended, and the one that did
    /// not, whose own log has its output too.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_job_of_steps_out_of_time_keeps_what_they_printed() {
        let temp = tempfile::tempdir().unwrap();
        let (runner, db, job) =
            runner_with_one_job(temp.path(), "timeout-steps", "true", None, 3).await;
        let names = ["First".to_string(), "Second".to_string()];
        let steps = serde_json::json!([
            {"name": names[0], "run": "echo first step said this", "shell": "sh"},
            {"name": names[1], "run": "echo second step begins; sleep 60", "shell": "sh"},
        ]);
        rg_db::ops::pipeline_step_ops::create_job_steps(&db, job.id, &steps.to_string(), &names)
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(30), runner.run())
            .await
            .expect("the job returns after its timeout")
            .unwrap();
        let job = rg_db::ops::pipeline_ops::get_job(&db, job.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(job.status, "failed");
        assert_eq!(
            job.log.as_deref(),
            Some(
                "▶ step 1/2: First — success\nfirst step said this\n\
                 ▶ step 2/2: Second — cancelled\nsecond step begins\n\
                 Job timed out after 3 seconds\n"
            )
        );
        let second = rg_db::ops::pipeline_step_ops::find_job_step(&db, job.id, 2)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(second.status, "cancelled");
        assert_eq!(second.log.as_deref(), Some("second step begins\n"));
    }

    /// card_55ccc94b2628: what a step prints is in the job's log while the step
    /// runs, and stays there when the job is canceled.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_output_of_a_step_is_shown_while_it_runs_and_outlives_a_cancel() {
        let temp = tempfile::tempdir().unwrap();
        let (mut runner, db, job) =
            runner_with_one_job(temp.path(), "live-steps", "true", None, 300).await;
        runner.set_job_heartbeat_interval(std::time::Duration::from_millis(200));
        let pipeline_id = runner.pipeline_id;
        let names = ["First".to_string(), "Second".to_string()];
        let steps = serde_json::json!([
            {"name": names[0], "run": "echo '::add-mask::flamingo'; echo first saw flamingo", "shell": "sh"},
            {"name": names[1], "run": "echo second sees flamingo; sleep 60", "shell": "sh"},
        ]);
        rg_db::ops::pipeline_step_ops::create_job_steps(&db, job.id, &steps.to_string(), &names)
            .await
            .unwrap();
        let log = || async {
            rg_db::ops::pipeline_ops::get_job_log_slice(&db, job.id, 0, 10_000)
                .await
                .unwrap()
                .unwrap()
                .content
                .unwrap_or_default()
        };
        let execution = tokio::spawn(async move { runner.run().await });
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
        while !log().await.contains("second sees") {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the running step shows nothing: {:?}",
                log().await
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let shown = "▶ step 1/2: First\n::add-mask::***\nfirst saw ***\n\
                     ▶ step 2/2: Second\nsecond sees ***\n";
        assert_eq!(log().await, shown);

        assert!(
            rg_db::ops::pipeline_ops::cancel_pipeline_chain(&db, pipeline_id)
                .await
                .unwrap()
        );
        tokio::time::timeout(std::time::Duration::from_secs(30), execution)
            .await
            .expect("a canceled job is stopped")
            .unwrap()
            .unwrap();
        let log = log().await;
        assert!(log.starts_with(shown), "{log:?}");
    }

    /// card_944be22fcd3c: the runner's job result and the stage roll-up it
    /// makes due are one write or none.
    ///
    /// The trigger refuses only the *terminal* stage update, so the run gets as
    /// far as executing its job — the start writes land, the completion does
    /// not. Before the fix the job result was committed on its own and its
    /// database error was logged as best-effort, leaving a `success` job under a
    /// stage still calling itself `running`, which no later pass of this runner
    /// walks again.
    #[tokio::test]
    async fn a_job_result_the_stage_cannot_follow_leaves_the_graph_untouched() {
        use sea_orm::ConnectionTrait;

        let temp = tempfile::tempdir().unwrap();
        let (runner, db, job) =
            runner_with_one_job(temp.path(), "atomic-graph", "true", None, 60).await;
        let stage = rg_db::ops::pipeline_ops::get_stage_by_id(&db, job.stage_id)
            .await
            .unwrap()
            .unwrap();
        db.execute_unprepared(
            "CREATE TRIGGER fk_fault_terminal_stage BEFORE UPDATE ON pipeline_stages \
             WHEN NEW.status IN ('success', 'failed', 'skipped') \
             BEGIN SELECT RAISE(ABORT, 'injected failure: terminal stage update'); END;",
        )
        .await
        .expect("arm the terminal-stage fault");

        let error = runner
            .run()
            .await
            .expect_err("a completion the database refuses must not be reported as a finished run");
        assert!(
            format!("{error:#}").contains("injected failure"),
            "the failure that surfaced is not the injected one: {error:#}"
        );

        let recorded = rg_db::ops::pipeline_ops::get_job(&db, job.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            recorded.status, "running",
            "the job result was published even though its stage could not follow"
        );
        assert_eq!(
            recorded.log, None,
            "the job log was published even though the transition rolled back"
        );
        assert_eq!(
            rg_db::ops::pipeline_ops::get_stage_by_id(&db, stage.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "running"
        );
        assert_eq!(
            rg_db::ops::pipeline_ops::get_pipeline(&db, stage.pipeline_id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "running"
        );
    }

    /// Poll one job row until it reads `status`, or give up.
    ///
    /// A hang-guard, not a deadline (the same reasoning as `log_write_queue`,
    /// card_2b890485c8d8): the state either arrives in milliseconds or the code
    /// under test is broken, so a generous bound fails just as loudly as a tight
    /// one without turning machine load into a red suite.
    async fn await_job_status(
        db: &rg_db::DatabaseConnection,
        job_id: i64,
        status: &str,
    ) -> rg_db::entities::pipeline_job::Model {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            let job = rg_db::ops::pipeline_ops::get_job(db, job_id)
                .await
                .unwrap()
                .unwrap();
            if job.status == status {
                return job;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "job {job_id} never reached `{status}` (stuck at `{}`)",
                job.status
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    /// card_e925c7cedd46: the embedded runner writes a job's output into its
    /// log while the job runs, tells the job's subscribers, and settles with
    /// the whole log once — the live text is replaced, not doubled.
    #[tokio::test]
    async fn an_embedded_jobs_log_is_written_while_it_runs_and_replaced_once_at_the_end() {
        #[derive(Default)]
        struct Heard(std::sync::Mutex<Vec<(String, bool)>>);
        impl rg_core::push_hooks::PushNotifier for Heard {
            fn notify(&self, _user_id: i64, _event_type: &str, _data: serde_json::Value) {}
            fn job_log(&self, _job_id: i64, log: &str, replaced: bool) {
                self.0.lock().unwrap().push((log.to_string(), replaced));
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let (db, repo, repo_path, commit_sha, user_id) =
            repo_with_one_commit(temp.path(), "livelog").await;
        let pipeline = rg_db::ops::pipeline_ops::create_pipeline(
            &db,
            repo.id,
            &commit_sha,
            "refs/heads/main",
            "manual",
            Some(user_id),
        )
        .await
        .unwrap();
        let stage = rg_db::ops::pipeline_ops::create_stage(&db, pipeline.id, "test", 0)
            .await
            .unwrap();
        let marker = temp.path().join("let-the-job-end");
        let job = rg_db::ops::pipeline_ops::create_job(
            &db,
            stage.id,
            "live",
            &format!(
                "echo first-line; while [ ! -e '{}' ]; do sleep 0.05; done; echo last-line",
                marker.display()
            ),
            None,
            None,
            None,
            None,
            None,
            None,
            false,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        let heard = std::sync::Arc::new(Heard::default());
        let mut runner = PipelineRunner::new_local_only(
            db.clone(),
            &temp.path().join("repos"),
            &repo_path,
            pipeline.id,
        );
        runner.set_repo_id(repo.id);
        runner.set_allow_host_runner(true);
        runner.set_notifications(crate::CiNotifications {
            notifier: Some(heard.clone()),
            smtp_config: None,
        });
        let execution = tokio::spawn(async move { runner.run().await });

        let stored = |db: rg_db::DatabaseConnection| async move {
            rg_db::ops::pipeline_ops::get_job_log_slice(&db, job.id, 0, 1 << 20)
                .await
                .unwrap()
                .and_then(|slice| slice.content)
                .unwrap_or_default()
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !stored(db.clone()).await.contains("first-line") {
            assert!(
                std::time::Instant::now() < deadline,
                "the job's first line never reached its log while it ran"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        // They are told right after it is stored.
        let told = || {
            let heard = heard.0.lock().unwrap();
            heard
                .iter()
                .any(|(log, replaced)| !replaced && log.contains("first-line"))
        };
        while !told() {
            assert!(
                std::time::Instant::now() < deadline,
                "the job's subscribers were not told while it ran"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let running = rg_db::ops::pipeline_ops::get_job(&db, job.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            running.status, "running",
            "the line arrived before the job ended"
        );

        std::fs::write(&marker, b"").unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(60), execution)
            .await
            .expect("the job ends once its marker exists")
            .expect("runner task panicked")
            .expect("the pipeline ran");
        let settled = await_job_status(&db, job.id, "success").await;
        assert_eq!(settled.log.as_deref(), Some("first-line\nlast-line\n"));
        assert_eq!(
            stored(db.clone()).await,
            "first-line\nlast-line\n",
            "the live text was replaced by the settled log, not kept beside it"
        );
        assert!(
            heard
                .0
                .lock()
                .unwrap()
                .iter()
                .any(|(log, replaced)| *replaced && log == "first-line\nlast-line\n"),
            "the subscribers were told the log was replaced"
        );
    }

    /// card_34368880dc20: a planned restart must not cost the pipeline ten
    /// minutes.
    ///
    /// `spawn_internal_runner` used a bare `tokio::spawn` and the runner had no
    /// signal to observe, so `SIGTERM` severed the pipeline wherever it stood
    /// and left the `pipeline_jobs` row `running` until the stuck-job sweep
    /// reclaimed it. This test never runs that sweep, so the only thing that can turn the row `pending` is
    /// the stop path itself.
    #[tokio::test]
    async fn a_stopping_server_hands_the_running_ci_job_straight_back() {
        let temp = tempfile::tempdir().unwrap();
        let (db, repo, repo_path, commit_sha, user_id) =
            repo_with_one_commit(temp.path(), "shutdown").await;

        let pipeline = rg_db::ops::pipeline_ops::create_pipeline(
            &db,
            repo.id,
            &commit_sha,
            "refs/heads/main",
            "manual",
            Some(user_id),
        )
        .await
        .unwrap();
        let stage = rg_db::ops::pipeline_ops::create_stage(&db, pipeline.id, "test", 0)
            .await
            .unwrap();
        // Long enough that the stop lands squarely inside it — the case the
        // whole path exists for. A job that finished on its own would prove
        // nothing about being interrupted.
        let running = rg_db::ops::pipeline_ops::create_job(
            &db,
            stage.id,
            "long",
            "sleep 600",
            None,
            None,
            None,
            None,
            None,
            None,
            false,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        let next = rg_db::ops::pipeline_ops::create_job(
            &db,
            stage.id,
            "next",
            "echo second",
            None,
            None,
            None,
            None,
            None,
            None,
            false,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let mut runner = PipelineRunner::new_local_only(
            db.clone(),
            &temp.path().join("repos"),
            &repo_path,
            pipeline.id,
        );
        runner.set_repo_id(repo.id);
        runner.set_allow_host_runner(true);
        runner.set_shutdown(Some(shutdown_rx));
        let execution = tokio::spawn(async move { runner.run().await });

        // Baseline: the runner really did start the job. Without this the
        // assertions below are satisfied by a runner that never ran at all.
        let started = await_job_status(&db, running.id, "running").await;
        assert_eq!(started.status, "running");

        shutdown_tx.send(true).expect("the runner is listening");
        tokio::time::timeout(std::time::Duration::from_secs(60), execution)
            .await
            .expect("the runner must unwind, not sit through the whole `sleep 600`")
            .expect("runner task panicked")
            .expect("an interrupted pipeline is not an error");

        let handed_back = rg_db::ops::pipeline_ops::get_job(&db, running.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            handed_back.status, "pending",
            "the interrupted job stayed `{}` — that is the ten-minute wait this path removes",
            handed_back.status
        );
        assert_eq!(
            handed_back.runner_id, None,
            "a job handed back to the pool must not still name an executor"
        );

        let untouched = rg_db::ops::pipeline_ops::get_job(&db, next.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            untouched.status, "pending",
            "a stopping runner started the next job instead of stopping"
        );

        // Unfinished, not failed: blaming a restart on the code being built is
        // the other way to get this wrong.
        let pipeline = rg_db::ops::pipeline_ops::get_pipeline(&db, pipeline.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            pipeline.status, "running",
            "the restart failed the pipeline"
        );

        // And nothing was left behind for the sweep to find.
        assert!(
            rg_db::ops::pipeline_ops::last_words_of_jobs(&db)
                .await
                .unwrap()
                .is_empty(),
            "an `assigned`/`running` row survived the stop path"
        );
    }

    /// A one-job pipeline whose job declares both a cache and an artifact over
    /// `out/`, so a run that publishes anything leaves a trace in both places.
    async fn publishing_job(
        temp: &std::path::Path,
        slug: &str,
        script: &str,
    ) -> (
        PipelineRunner,
        rg_db::DatabaseConnection,
        rg_db::entities::pipeline_job::Model,
        i64,
    ) {
        let (db, repo, repo_path, commit_sha, user_id) = repo_with_one_commit(temp, slug).await;
        let pipeline = rg_db::ops::pipeline_ops::create_pipeline(
            &db,
            repo.id,
            &commit_sha,
            "refs/heads/main",
            "manual",
            Some(user_id),
        )
        .await
        .unwrap();
        let stage = rg_db::ops::pipeline_ops::create_stage(&db, pipeline.id, "deploy", 0)
            .await
            .unwrap();
        let job = rg_db::ops::pipeline_ops::create_job(
            &db,
            stage.id,
            "deploy",
            script,
            None,
            None,
            None,
            Some("deploy-cache"),
            Some(r#"["out"]"#),
            Some(r#"{"name":"bundle","paths":["out"]}"#),
            false,
            Some(600),
            None,
            None,
        )
        .await
        .unwrap();
        let mut runner = PipelineRunner::new_local_only(
            db.clone(),
            &temp.join("repos"),
            &repo_path,
            pipeline.id,
        );
        runner.set_repo_id(repo.id);
        runner.set_allow_host_runner(true);
        (runner, db, job, pipeline.id)
    }

    /// Neither half of a canceled job's output reached the places a real run's
    /// output is found: no cache archive for the next run to restore, no
    /// artifact row under the name a green run publishes.
    async fn assert_nothing_published(
        db: &rg_db::DatabaseConnection,
        pipeline_id: i64,
        cache_dir: &std::path::Path,
    ) {
        assert_eq!(
            cache_dir_leftovers(cache_dir),
            Vec::<String>::new(),
            "a canceled job saved its cache"
        );
        assert!(
            rg_db::ops::artifact_ops::list_by_pipeline(db, pipeline_id)
                .await
                .unwrap()
                .is_empty(),
            "a canceled job published its artifact"
        );
    }

    /// card_a0377b61860e: a cancel has to stop the work, not only the row.
    ///
    /// The cancellation used to be a database write the executor never read:
    /// the heartbeat logged "no longer running" at debug and kept polling, so a
    /// canceled deploy ran to its timeout (a day by default) and then saved its
    /// cache and published its artifact. The job here sleeps a minute and the
    /// liveness period is shortened to a fifth of a second, so a runner that
    /// stops on cancellation is done long before the bound below and one that
    /// does not is caught by it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_canceled_job_stops_within_a_heartbeat_and_publishes_nothing() {
        let temp = tempfile::tempdir().unwrap();
        let shell_pid_file = temp.path().join("deploy-shell.pid");
        let child_pid_file = temp.path().join("deploy-child.pid");
        let _pid_cleanup = RecordedPidCleanup(vec![shell_pid_file.clone(), child_pid_file.clone()]);
        let script = format!(
            "mkdir -p out && echo built > out/bundle.txt; \
             printf '%s\\n' \"$$\" > '{}'; sleep 60 & child=$!; \
             printf '%s\\n' \"$child\" > '{}'; wait \"$child\"",
            shell_pid_file.display(),
            child_pid_file.display()
        );
        let (mut runner, db, job, pipeline_id) =
            publishing_job(temp.path(), "cancel-running", &script).await;
        runner.set_job_heartbeat_interval(std::time::Duration::from_millis(200));
        let cache_dir = runner.cache_archive_dir();
        let execution = tokio::spawn(async move { runner.run().await });

        await_job_status(&db, job.id, "running").await;
        // Both PIDs are on disk before the cancel, so "the process stopped"
        // below is about this run and not about a script that never started.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !child_pid_file.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "the job never started its sleep"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        assert!(
            rg_db::ops::pipeline_ops::cancel_pipeline_chain(&db, pipeline_id)
                .await
                .unwrap()
        );
        tokio::time::timeout(std::time::Duration::from_secs(20), execution)
            .await
            .expect("the runner sat through the canceled job's `sleep 60`")
            .expect("runner task panicked")
            .expect("a canceled pipeline is not a runner error");

        assert_process_stops(recorded_pid(&shell_pid_file), "canceled job shell").await;
        assert_process_stops(recorded_pid(&child_pid_file), "canceled job descendant").await;
        let canceled = rg_db::ops::pipeline_ops::get_job(&db, job.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            canceled.status, "canceled",
            "the runner rewrote the cancellation"
        );
        assert_nothing_published(&db, pipeline_id, &cache_dir).await;
    }

    /// The other half of the same defect: a job whose script finishes `0` after
    /// the cancel landed but before any heartbeat asked. Execution is over, so
    /// there is nothing left to kill — but saving its cache and publishing its
    /// artifact would still ship a canceled run's output. The heartbeat is set
    /// to an hour so only the check before publication can see the cancel.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_job_canceled_while_it_ran_publishes_nothing_even_when_it_exits_zero() {
        let temp = tempfile::tempdir().unwrap();
        let release = temp.path().join("release");
        let script = format!(
            "mkdir -p out && echo built > out/bundle.txt; \
             while [ ! -e '{}' ]; do sleep 0.02; done",
            release.display()
        );
        let (mut runner, db, job, pipeline_id) =
            publishing_job(temp.path(), "cancel-then-exit", &script).await;
        runner.set_job_heartbeat_interval(std::time::Duration::from_secs(3600));
        let cache_dir = runner.cache_archive_dir();
        let execution = tokio::spawn(async move { runner.run().await });

        await_job_status(&db, job.id, "running").await;
        assert!(
            rg_db::ops::pipeline_ops::cancel_pipeline_chain(&db, pipeline_id)
                .await
                .unwrap()
        );
        std::fs::write(&release, b"go").unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(60), execution)
            .await
            .expect("the runner must return once the script exits")
            .expect("runner task panicked")
            .expect("a canceled pipeline is not a runner error");

        assert_eq!(
            rg_db::ops::pipeline_ops::get_job(&db, job.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "canceled"
        );
        assert_nothing_published(&db, pipeline_id, &cache_dir).await;
    }

    /// Baseline for the two tests above: the same job, left alone, does publish
    /// both. Without it, "nothing was published" would also be satisfied by a
    /// fixture whose cache or artifact declaration never worked.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_publishing_fixture_publishes_when_nobody_cancels() {
        let temp = tempfile::tempdir().unwrap();
        let (mut runner, db, job, pipeline_id) = publishing_job(
            temp.path(),
            "uncanceled",
            "mkdir -p out && echo built > out/bundle.txt",
        )
        .await;
        runner.set_job_heartbeat_interval(std::time::Duration::from_millis(200));
        let cache_dir = runner.cache_archive_dir();
        runner.run().await.unwrap();

        let finished = rg_db::ops::pipeline_ops::get_job(&db, job.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(finished.status, "success", "{:?}", finished.log);
        assert!(
            !cache_dir_leftovers(&cache_dir).is_empty(),
            "the fixture's cache declaration saved nothing"
        );
        assert_eq!(
            rg_db::ops::artifact_ops::list_by_pipeline(&db, pipeline_id)
                .await
                .unwrap()
                .len(),
            1,
            "the fixture's artifact declaration published nothing"
        );
    }

    /// card_0f9690135caf: with no quota there was no limit to what a job could
    /// write to the disk of the server. An artifact past the limit fails the job,
    /// which then saves no cache either; a cache past it is a line in the log
    /// (card_5bd8b452f677).
    #[cfg(unix)]
    #[tokio::test]
    async fn an_artifact_past_the_limit_fails_the_job_and_a_cache_does_not() {
        use sea_orm::{ActiveModelTrait as _, IntoActiveModel as _};
        let script = "mkdir -p small large && echo built > small/a && \
                      head -c 1000000 /dev/zero > large/a";
        let past = "is larger than `[ci].archive_max_mb` of the server allows: 0 MiB (65536 bytes)";
        let cache_past = format!(
            "CI cache 'deploy-cache' was not saved; job remains successful: its archive {past}"
        );
        let artifact_past = format!("The job failed: the archive of its artifact 'bundle' {past}");
        for (slug, cache, artifact, said, cached, published) in [
            ("neither-too-large", "small", "small", None, 1, 1),
            ("cache-too-large", "large", "small", Some(&cache_past), 0, 1),
            (
                "artifact-too-large",
                "small",
                "large",
                Some(&artifact_past),
                0,
                0,
            ),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let (mut runner, db, job, pipeline_id) =
                publishing_job(temp.path(), slug, script).await;
            let job_id = job.id;
            let mut job = job.into_active_model();
            job.cache_paths = Set(Some(format!(r#"["{cache}"]"#)));
            let artifact = format!(r#"{{"name":"bundle","paths":["{artifact}"]}}"#);
            job.artifacts = Set(Some(artifact));
            job.update(&db).await.unwrap();
            runner.set_storage_limits(rg_core::storage_quota::StorageLimits {
                ci_archive_max_bytes: Some(64 * 1024),
                ..Default::default()
            });
            let cache_dir = runner.cache_archive_dir();
            let staging = rg_core::artifact::staging_directory(runner.storage_root(), job_id);
            runner.run().await.unwrap();

            let job = rg_db::ops::pipeline_ops::get_job(&db, job_id);
            let job = job.await.unwrap().unwrap();
            let log = job.log.unwrap_or_default();
            assert_eq!(cache_dir_leftovers(&staging), Vec::<String>::new());
            let end = if published == 0 {
                ("failed", Some(1))
            } else {
                ("success", Some(0))
            };
            assert_eq!((&*job.status, job.exit_code), end, "{slug}: {log}");
            assert_eq!(log.contains(past), said.is_some(), "{slug}: {log}");
            if let Some(said) = said {
                assert!(log.contains(said), "{slug}: {log}");
            }
            assert_eq!(cache_dir_leftovers(&cache_dir).len(), cached, "{slug}");
            let artifacts = rg_db::ops::artifact_ops::list_by_pipeline(&db, pipeline_id);
            assert_eq!(artifacts.await.unwrap().len(), published, "{slug}");
        }
    }

    /// What a test build matches for ten seconds: `slow` files, each held against the
    /// `slow` paths. They keep nothing.
    #[cfg(unix)]
    async fn job_that_packs_for_long(
        temp: &std::path::Path,
        slow: &str,
        timeout: i64,
    ) -> (
        PipelineRunner,
        rg_db::DatabaseConnection,
        rg_db::entities::pipeline_job::Model,
        i64,
    ) {
        use sea_orm::{ActiveModelTrait as _, IntoActiveModel as _};

        let script = format!(
            "mkdir small slow && echo built > small/a && cd slow && \
             seq -f '{}%04g' 4000 | xargs touch",
            "a".repeat(250)
        );
        let paths = vec![format!("slow/{}b", "a*".repeat(400)); 64];
        let paths_of = |what: &str| {
            let paths = if what == slow {
                paths.clone()
            } else {
                vec!["small".to_string()]
            };
            serde_json::json!(paths)
        };
        let (runner, db, job, pipeline_id) = publishing_job(temp, slow, &script).await;
        let mut job = job.into_active_model();
        job.cache_paths = Set(Some(paths_of("cache").to_string()));
        let artifact = serde_json::json!({ "name": "bundle", "paths": paths_of("artifact") });
        job.artifacts = Set(Some(artifact.to_string()));
        job.timeout_seconds = Set(Some(timeout));
        let job = job.update(&db).await.unwrap();
        (runner, db, job, pipeline_id)
    }

    /// The packing is on a thread that nobody waits for any more. It lets go of its
    /// archive long before it would be done.
    #[cfg(unix)]
    async fn assert_packings_stop(directories: &[&std::path::Path]) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
        for directory in directories {
            while !cache_dir_leftovers(directory).is_empty() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "still packing in {}",
                    directory.display()
                );
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        }
    }

    /// What a job keeps is packed in the time of the job: an artifact that takes
    /// longer fails it, and a cache is not saved.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_packing_ends_with_the_time_of_its_job() {
        for (slow, status, published, said) in [
            (
                "artifact",
                "failed",
                0,
                "The job failed: its artifact 'bundle' was not packed within the 3 seconds",
            ),
            (
                "cache",
                "success",
                1,
                "was not saved; job remains successful: its archive was not packed within the 3",
            ),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let (runner, db, job, pipeline_id) =
                job_that_packs_for_long(temp.path(), slow, 3).await;
            let cache_dir = runner.cache_archive_dir();
            let staging = rg_core::artifact::staging_directory(runner.storage_root(), job.id);
            runner.run().await.unwrap();

            assert_packings_stop(&[&cache_dir, &staging]).await;
            let job = rg_db::ops::pipeline_ops::get_job(&db, job.id);
            let job = job.await.unwrap().unwrap();
            let log = job.log.unwrap_or_default();
            assert_eq!(job.status, status, "{slow}: {log}");
            assert!(log.contains(said), "{slow}: {log}");
            assert_eq!(cache_dir_leftovers(&cache_dir).len(), 0, "{slow}");
            let artifacts = rg_db::ops::artifact_ops::list_by_pipeline(&db, pipeline_id);
            assert_eq!(artifacts.await.unwrap().len(), published, "{slow}");
        }
    }

    /// A cancellation stops the packing too, and the runner is free at once.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_packing_ends_when_its_job_is_canceled() {
        for slow in ["artifact", "cache"] {
            let temp = tempfile::tempdir().unwrap();
            let (mut runner, db, job, pipeline_id) =
                job_that_packs_for_long(temp.path(), slow, 600).await;
            runner.set_job_heartbeat_interval(std::time::Duration::from_millis(200));
            let cache_dir = runner.cache_archive_dir();
            let staging = rg_core::artifact::staging_directory(runner.storage_root(), job.id);
            let packed_in = if slow == "cache" {
                &cache_dir
            } else {
                &staging
            };
            let execution = tokio::spawn(async move { runner.run().await });
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
            while cache_dir_leftovers(packed_in).is_empty() {
                assert!(std::time::Instant::now() < deadline, "{slow}: never packed");
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }

            let canceled = rg_db::ops::pipeline_ops::cancel_pipeline_chain(&db, pipeline_id);
            assert!(canceled.await.unwrap(), "{slow}");
            tokio::time::timeout(std::time::Duration::from_secs(4), execution)
                .await
                .expect("the runner went on packing for a canceled job")
                .unwrap()
                .unwrap();
            assert_packings_stop(&[&cache_dir, &staging]).await;
            let job = rg_db::ops::pipeline_ops::get_job(&db, job.id);
            assert_eq!(job.await.unwrap().unwrap().status, "canceled", "{slow}");
            assert_eq!(cache_dir_leftovers(&cache_dir).len(), 0, "{slow}");
        }
    }

    /// The limit is on the writing: what does not fit is never on the disk.
    #[test]
    fn an_archive_past_its_limit_is_not_written_to_its_end() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("out")).unwrap();
        std::fs::write(temp.path().join("out/large"), vec![0; 4 * 1024 * 1024]).unwrap();
        let archive = temp.path().join("archive.tar");
        let most = 64 * 1024;
        let error = pack_archive_from(
            temp.path(),
            &["out".into()],
            &archive,
            Some(most),
            &Stop::default(),
            true,
        )
        .expect_err("it does not fit");
        assert!(archive_limit::refusal(&error).is_some(), "{error:#}");
        assert!(std::fs::metadata(&archive).unwrap().len() <= most);
        pack_archive_from(
            temp.path(),
            &["out".into()],
            &archive,
            None,
            &Stop::default(),
            true,
        )
        .unwrap();
        assert!(std::fs::metadata(&archive).unwrap().len() > 4 * 1024 * 1024);
    }

    /// A job canceled between the stage snapshot and its start is not run at
    /// all. `start_job_if_active` already answered `false` for it; the runner
    /// used to carry on regardless.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_job_canceled_before_it_started_is_not_run() {
        let temp = tempfile::tempdir().unwrap();
        let marker = temp.path().join("ran");
        let (runner, db, job, pipeline_id) = publishing_job(
            temp.path(),
            "cancel-before-start",
            &format!("touch '{}'", marker.display()),
        )
        .await;
        assert!(
            rg_db::ops::pipeline_ops::cancel_pipeline_chain(&db, pipeline_id)
                .await
                .unwrap()
        );

        let outcome = runner
            .run_job(
                job.id,
                job.environment_id,
                &job.script,
                None,
                None,
                job.cache_key.as_deref(),
                job.cache_paths.as_deref(),
                job.artifacts.as_deref(),
                job.timeout_seconds,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(outcome, None, "a canceled job was executed");
        assert!(!marker.exists(), "a canceled job's script ran");
    }

    /// card_bc6676ec0ae3: a service is a container. With Docker off, the job is
    /// refused naming its services — not run against a `postgres` nothing
    /// started — and none of its steps runs.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_job_with_services_is_refused_by_name_without_docker() {
        let temp = tempfile::tempdir().unwrap();
        let marker = temp.path().join("ran");
        let (runner, _db, job, _pipeline_id) =
            publishing_job(temp.path(), "services-without-docker", "true").await;
        let steps = serde_json::json!([{
            "name": "Query",
            "run": format!("touch '{}'", marker.display()),
        }])
        .to_string();
        let context = serde_json::json!({
            "services": [
                {"key": "postgres", "image": "postgres:16"},
                {"key": "redis", "image": "redis:7"},
            ],
        })
        .to_string();

        let error = runner
            .run_job(
                job.id,
                job.environment_id,
                &job.script,
                None,
                None,
                None,
                None,
                None,
                job.timeout_seconds,
                None,
                Some(&steps),
                Some(&context),
            )
            .await
            .expect_err("a job with services cannot run without Docker");
        let message = format!("{error:#}");
        assert!(
            message.contains("services: (postgres, redis)")
                && message.contains("ci.docker_enabled"),
            "the refusal names the services and the setting: {message}"
        );
        assert!(!message.contains("  "), "a gap in the refusal: {message}");
        assert!(!marker.exists(), "a step ran without its services");
    }

    #[tokio::test]
    async fn persisted_job_variables_reach_the_local_runner() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("ci.db");
        let db = rg_db::connect_with_pool(
            &format!("sqlite://{}?mode=rwc", db_path.display()),
            rg_db::TEST_CONNECT_TIMEOUT_SECS,
            rg_db::DEFAULT_IDLE_TIMEOUT_SECS,
            rg_db::DEFAULT_MAX_CONNECTIONS,
        )
        .await
        .unwrap();
        rg_db::run_migrations(&db).await.unwrap();
        let user = rg_db::ops::user_ops::create_user(
            &db,
            "ci-vars",
            "ci-vars@example.com",
            "unused",
            "CI Vars",
        )
        .await
        .unwrap();
        let now = chrono::Utc::now();
        let repo = rg_db::ops::repo_ops::create(
            &db,
            rg_db::entities::repository::ActiveModel {
                id: NotSet,
                owner_id: Set(user.id),
                name: Set("variables".into()),
                description: Set(None),
                is_private: Set(true),
                default_branch: Set("main".into()),
                fork_id: Set(None),
                stars_count: Set(0),
                forks_count: Set(0),
                org_id: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
                deleted_at: Set(None),
                origin_repo_id: Set(None),
            },
        )
        .await
        .unwrap();
        let repo_path = temp.path().join("repos/ci-vars/variables.git");
        std::fs::create_dir_all(&repo_path).unwrap();
        let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
        assert!(git.run(&["init"], Some(&repo_path)).unwrap().success());
        assert!(git
            .run(&["config", "user.name", "CI Test"], Some(&repo_path))
            .unwrap()
            .success());
        assert!(git
            .run(
                &["config", "user.email", "ci@example.com"],
                Some(&repo_path)
            )
            .unwrap()
            .success());
        std::fs::write(repo_path.join("README.md"), "workspace").unwrap();
        assert!(git
            .run(&["add", "README.md"], Some(&repo_path))
            .unwrap()
            .success());
        assert!(git
            .run(&["commit", "-m", "initial"], Some(&repo_path))
            .unwrap()
            .success());
        let commit_sha = git
            .run(&["rev-parse", "HEAD"], Some(&repo_path))
            .unwrap()
            .stdout_str()
            .trim()
            .to_owned();
        let pipeline = rg_db::ops::pipeline_ops::create_pipeline(
            &db,
            repo.id,
            &commit_sha,
            "refs/heads/main",
            "manual",
            Some(user.id),
        )
        .await
        .unwrap();
        let stage = rg_db::ops::pipeline_ops::create_stage(&db, pipeline.id, "test", 0)
            .await
            .unwrap();
        let job = rg_db::ops::pipeline_ops::create_job(
            &db,
            stage.id,
            "variables",
            &format!("test \"$MESSAGE\" = hello && test \"$CI_SHA\" = {commit_sha} && test \"$CI_REPOSITORY\" = ci-vars/variables && test \"$CI_REPOSITORY_OWNER\" = ci-vars && test -f README.md && yes \"$DEPLOY_SECRET\" | head -n 150000 && echo \"secret=$DEPLOY_SECRET\""),
            None,
            None,
            Some(r#"{"MESSAGE":"hello","CI_JOB_TOKEN":"must-not-override"}"#),
            None,
            None,
            None,
            false,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        let allowed_failure = rg_db::ops::pipeline_ops::create_job(
            &db,
            stage.id,
            "allowed-failure",
            "exit 7",
            None,
            None,
            None,
            None,
            None,
            None,
            true,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        let allowed_timeout = rg_db::ops::pipeline_ops::create_job(
            &db,
            stage.id,
            "allowed-timeout",
            "sleep 2",
            None,
            None,
            None,
            None,
            None,
            None,
            true,
            Some(1),
            None,
            None,
        )
        .await
        .unwrap();

        // Deliberately different strings: the CI secret is keyed with the
        // *encryption* key, and a runner handed only a signing secret must not
        // be able to open it. Keeping the two equal here would let the two
        // fields silently collapse back into one (card_d740512de0a8).
        let jwt_secret = "runner-token-signing-secret";
        let encryption_key = "runner-at-rest-encryption-key";
        let encrypted = rg_core::auth::encryption::encrypt(
            "super-secret-value",
            &rg_core::auth::encryption::derive_key(encryption_key),
        )
        .unwrap();
        rg_db::ops::ci_secret_ops::upsert(&db, repo.id, None, "DEPLOY_SECRET", &encrypted, user.id)
            .await
            .unwrap();

        let mut runner = PipelineRunner::new_local_only(
            db.clone(),
            &temp.path().join("repos"),
            &repo_path,
            pipeline.id,
        );
        runner.set_repo_id(repo.id);
        runner.set_jwt_secret(jwt_secret.into());
        runner.set_encryption_key(encryption_key.into());
        runner.set_allow_host_runner(true);
        runner.run().await.unwrap();

        let completed = rg_db::ops::pipeline_ops::get_job(&db, job.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(completed.status, "success", "{:?}", completed.log);
        let log = completed.log.unwrap_or_default();
        let at_the_ends = || {
            let begin: String = log.chars().take(400).collect();
            let end: String = log
                .chars()
                .skip(log.chars().count().saturating_sub(1200))
                .collect();
            format!("{} bytes: {begin:?} … {end:?}", log.len())
        };
        assert!(log.contains("secret=***"), "{}", at_the_ends());
        // Nor a part of it where the middle of the log was left out.
        assert!(log.contains(" omitted here"));
        assert!(!log.contains("super") && !log.contains("value"));
        let allowed_failure = rg_db::ops::pipeline_ops::get_job(&db, allowed_failure.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(allowed_failure.status, "failed");
        let allowed_timeout = rg_db::ops::pipeline_ops::get_job(&db, allowed_timeout.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(allowed_timeout.status, "failed");
        assert!(allowed_timeout
            .log
            .unwrap_or_default()
            .contains("timed out"));
        assert_eq!(
            rg_db::ops::pipeline_ops::get_pipeline(&db, pipeline.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "success"
        );

        let manual_pipeline = rg_db::ops::pipeline_ops::create_pipeline(
            &db,
            repo.id,
            &commit_sha,
            "refs/heads/main",
            "manual-resume-test",
            Some(user.id),
        )
        .await
        .unwrap();
        let manual_stage =
            rg_db::ops::pipeline_ops::create_stage(&db, manual_pipeline.id, "deploy", 0)
                .await
                .unwrap();
        let automatic_job = rg_db::ops::pipeline_ops::create_job(
            &db,
            manual_stage.id,
            "prepare",
            "echo prepared",
            None,
            None,
            None,
            None,
            None,
            None,
            false,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        let manual_job = rg_db::ops::pipeline_ops::create_job(
            &db,
            manual_stage.id,
            "deploy",
            "echo deployed",
            None,
            None,
            None,
            None,
            None,
            None,
            false,
            None,
            Some("manual"),
            None,
        )
        .await
        .unwrap();

        let mut runner = PipelineRunner::new_local_only(
            db.clone(),
            &temp.path().join("repos"),
            &repo_path,
            manual_pipeline.id,
        );
        runner.set_allow_host_runner(true);
        runner.run().await.unwrap();
        assert_eq!(
            rg_db::ops::pipeline_ops::get_pipeline(&db, manual_pipeline.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "manual"
        );
        assert_eq!(
            rg_db::ops::pipeline_ops::get_job(&db, manual_job.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "manual"
        );

        assert!(
            rg_db::ops::pipeline_ops::play_manual_job_and_resume_pipeline_chain(
                &db,
                manual_pipeline.id,
                manual_stage.id,
                manual_job.id,
            )
            .await
            .unwrap()
        );
        assert!(
            !rg_db::ops::pipeline_ops::play_manual_job_and_resume_pipeline_chain(
                &db,
                manual_pipeline.id,
                manual_stage.id,
                manual_job.id,
            )
            .await
            .unwrap()
        );
        let mut runner = PipelineRunner::new_local_only(
            db.clone(),
            &temp.path().join("repos"),
            &repo_path,
            manual_pipeline.id,
        );
        runner.set_allow_host_runner(true);
        runner.run().await.unwrap();
        assert_eq!(
            rg_db::ops::pipeline_ops::get_pipeline(&db, manual_pipeline.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "success"
        );
        assert_eq!(
            rg_db::ops::pipeline_ops::get_job(&db, automatic_job.id)
                .await
                .unwrap()
                .unwrap()
                .log
                .unwrap_or_default()
                .matches("prepared")
                .count(),
            1
        );
    }

    /// card_9430b5af79cd (F54): a gate holds the stages after it and nothing
    /// beside it. The in-process runner stopped at the first gate it met, and
    /// the automatic jobs behind it stayed `pending` under a pipeline that says
    /// it waits for a person — where a polling runner would have taken them.
    #[tokio::test]
    async fn a_gate_does_not_hold_the_automatic_jobs_of_its_stage() {
        let temp = tempfile::tempdir().unwrap();
        let db = rg_db::connect_with_pool(
            &format!(
                "sqlite://{}?mode=rwc",
                temp.path().join("gates.db").display()
            ),
            rg_db::TEST_CONNECT_TIMEOUT_SECS,
            rg_db::DEFAULT_IDLE_TIMEOUT_SECS,
            rg_db::DEFAULT_MAX_CONNECTIONS,
        )
        .await
        .unwrap();
        rg_db::run_migrations(&db).await.unwrap();
        let user = rg_db::ops::user_ops::create_user(
            &db,
            "gate-owner",
            "gate-owner@example.com",
            "unused",
            "Gate Owner",
        )
        .await
        .unwrap();
        let now = chrono::Utc::now();
        let repo = rg_db::ops::repo_ops::create(
            &db,
            rg_db::entities::repository::ActiveModel {
                id: NotSet,
                owner_id: Set(user.id),
                name: Set("gates".into()),
                description: Set(None),
                is_private: Set(true),
                default_branch: Set("main".into()),
                fork_id: Set(None),
                stars_count: Set(0),
                forks_count: Set(0),
                org_id: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
                deleted_at: Set(None),
                origin_repo_id: Set(None),
            },
        )
        .await
        .unwrap();
        let repo_path = temp.path().join("repos/gate-owner/gates.git");
        std::fs::create_dir_all(&repo_path).unwrap();
        let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
        assert!(git.run(&["init"], Some(&repo_path)).unwrap().success());
        assert!(git
            .run(&["config", "user.name", "CI"], Some(&repo_path))
            .unwrap()
            .success());
        assert!(git
            .run(
                &["config", "user.email", "ci@example.com"],
                Some(&repo_path)
            )
            .unwrap()
            .success());
        std::fs::write(repo_path.join("README.md"), "hi").unwrap();
        assert!(git
            .run(&["add", "README.md"], Some(&repo_path))
            .unwrap()
            .success());
        assert!(git
            .run(&["commit", "-m", "init"], Some(&repo_path))
            .unwrap()
            .success());
        let commit_sha = git
            .run(&["rev-parse", "HEAD"], Some(&repo_path))
            .unwrap()
            .stdout_str()
            .trim()
            .to_owned();

        for gate in ["manual", "waiting_approval"] {
            let pipeline = rg_db::ops::pipeline_ops::create_pipeline(
                &db,
                repo.id,
                &commit_sha,
                "refs/heads/main",
                "gates",
                Some(user.id),
            )
            .await
            .unwrap();
            let mut jobs = Vec::new();
            for (order, names) in [["gate", "beside"], ["gate2", "later"]].iter().enumerate() {
                let stage = rg_db::ops::pipeline_ops::create_stage(
                    &db,
                    pipeline.id,
                    &format!("s{order}"),
                    order as i32,
                )
                .await
                .unwrap();
                for name in names {
                    let job = rg_db::ops::pipeline_ops::create_job(
                        &db,
                        stage.id,
                        name,
                        "echo ran",
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        false,
                        None,
                        name.starts_with("gate").then_some("manual"),
                        None,
                    )
                    .await
                    .unwrap();
                    jobs.push((stage.id, job.id));
                }
            }
            if gate == "waiting_approval" {
                rg_db::ops::pipeline_ops::update_job_result(
                    &db, jobs[0].1, gate, None, None, None, None,
                )
                .await
                .unwrap();
            }
            let mut runner = PipelineRunner::new_local_only(
                db.clone(),
                &temp.path().join("repos"),
                &repo_path,
                pipeline.id,
            );
            runner.set_repo_id(repo.id);
            runner.set_allow_host_runner(true);
            runner.run().await.unwrap();

            let mut statuses = Vec::new();
            for (_, job) in &jobs {
                statuses.push(
                    rg_db::ops::pipeline_ops::get_job(&db, *job)
                        .await
                        .unwrap()
                        .unwrap()
                        .status,
                );
            }
            assert_eq!(statuses, [gate, "success", "manual", "pending"], "{gate}");
            let stage = rg_db::ops::pipeline_ops::get_stage_by_id(&db, jobs[0].0)
                .await
                .unwrap()
                .unwrap();
            let pipeline = rg_db::ops::pipeline_ops::get_pipeline(&db, pipeline.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!((stage.status, pipeline.status), (gate.into(), gate.into()));
        }
    }

    /// A job that named a machine other than this one ran on this one.
    ///
    /// `tags:` / `runs-on:` reaches `pipeline_jobs.tags`, and the only code that
    /// ever read that column is `find_pending_job_matching_labels` — the
    /// external scheduler's question, asked from the poll route and nowhere
    /// else. The embedded runner takes every job of its stage straight out of
    /// the database, so `runs-on: my-gpu-box` executed here with nothing said
    /// (card_4f7703a8b575).
    ///
    /// `set_allow_host_runner(true)` is what makes the test non-vacuous: with
    /// host execution off, an imageless job is refused for a completely
    /// different reason and the assertion below would pass over a runner that
    /// never looked at a label in its life.
    #[tokio::test]
    async fn a_job_labelled_for_another_machine_is_refused_by_the_runner() {
        let temp = tempfile::tempdir().unwrap();
        let db = rg_db::connect_with_pool(
            &format!(
                "sqlite://{}?mode=rwc",
                temp.path().join("labels.db").display()
            ),
            rg_db::TEST_CONNECT_TIMEOUT_SECS,
            rg_db::DEFAULT_IDLE_TIMEOUT_SECS,
            rg_db::DEFAULT_MAX_CONNECTIONS,
        )
        .await
        .unwrap();
        rg_db::run_migrations(&db).await.unwrap();
        let user = rg_db::ops::user_ops::create_user(
            &db,
            "label-owner",
            "label-owner@example.com",
            "unused",
            "Label Owner",
        )
        .await
        .unwrap();
        let now = chrono::Utc::now();
        let repo = rg_db::ops::repo_ops::create(
            &db,
            rg_db::entities::repository::ActiveModel {
                id: NotSet,
                owner_id: Set(user.id),
                name: Set("labels".into()),
                description: Set(None),
                is_private: Set(true),
                default_branch: Set("main".into()),
                fork_id: Set(None),
                stars_count: Set(0),
                forks_count: Set(0),
                org_id: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
                deleted_at: Set(None),
                origin_repo_id: Set(None),
            },
        )
        .await
        .unwrap();
        let repo_path = temp.path().join("repos/label-owner/labels.git");
        std::fs::create_dir_all(&repo_path).unwrap();
        let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
        assert!(git.run(&["init"], Some(&repo_path)).unwrap().success());
        assert!(git
            .run(&["config", "user.name", "CI"], Some(&repo_path))
            .unwrap()
            .success());
        assert!(git
            .run(
                &["config", "user.email", "ci@example.com"],
                Some(&repo_path)
            )
            .unwrap()
            .success());
        std::fs::write(repo_path.join("README.md"), "hi").unwrap();
        assert!(git
            .run(&["add", "README.md"], Some(&repo_path))
            .unwrap()
            .success());
        assert!(git
            .run(&["commit", "-m", "init"], Some(&repo_path))
            .unwrap()
            .success());
        let commit_sha = git
            .run(&["rev-parse", "HEAD"], Some(&repo_path))
            .unwrap()
            .stdout_str()
            .trim()
            .to_owned();

        let queue_job = |script: &'static str| {
            let db = db.clone();
            let commit_sha = commit_sha.clone();
            async move {
                let pipeline = rg_db::ops::pipeline_ops::create_pipeline(
                    &db,
                    repo.id,
                    &commit_sha,
                    "refs/heads/main",
                    "manual",
                    Some(user.id),
                )
                .await
                .unwrap();
                let stage = rg_db::ops::pipeline_ops::create_stage(&db, pipeline.id, "test", 0)
                    .await
                    .unwrap();
                let job = rg_db::ops::pipeline_ops::create_job(
                    &db,
                    stage.id,
                    "gpujob",
                    script,
                    None,
                    Some(r#"["my-gpu-box"]"#),
                    None,
                    None,
                    None,
                    None,
                    false,
                    None,
                    None,
                    None,
                )
                .await
                .unwrap();
                (pipeline.id, job.id)
            }
        };

        // Host execution is ON, so nothing but the routing rule can stop this.
        let (pipeline_id, job_id) = queue_job("echo should-not-run").await;
        let mut runner = PipelineRunner::new_local_only(
            db.clone(),
            &temp.path().join("repos"),
            &repo_path,
            pipeline_id,
        );
        runner.set_repo_id(repo.id);
        runner.set_allow_host_runner(true);
        runner.run().await.unwrap();

        let completed = rg_db::ops::pipeline_ops::get_job(&db, job_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            completed.status, "failed",
            "a job routed at another machine must not be reported as this machine's success"
        );
        let log = completed.log.unwrap_or_default();
        assert!(
            log.contains("my-gpu-box"),
            "the refusal must name the label the job asked for: {log}"
        );
        assert!(
            log.contains("ci.runner_labels") && log.contains("ci.external_runners"),
            "the refusal must name what to change: {log}"
        );
        assert!(
            !log.contains("should-not-run"),
            "the job body ran on the machine it asked to be routed away from: {log}"
        );

        // And the other half of the same rule: an instance that declares it IS
        // that machine runs the job. Without this, deleting the labels would
        // leave the assertions above green over a runner that refuses
        // everything.
        let (covered_pipeline, covered_job) = queue_job("echo did-run").await;
        let mut runner = PipelineRunner::new_local_only(
            db.clone(),
            &temp.path().join("repos"),
            &repo_path,
            covered_pipeline,
        );
        runner.set_repo_id(repo.id);
        runner.set_allow_host_runner(true);
        runner.set_runner_labels(vec!["MY-GPU-BOX".into()]);
        runner.run().await.unwrap();

        let completed = rg_db::ops::pipeline_ops::get_job(&db, covered_job)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            completed.status, "success",
            "a label this instance declares it carries is honoured by running the job: {:?}",
            completed.log
        );
        assert!(
            completed.log.unwrap_or_default().contains("did-run"),
            "the job that matched this runner's labels never ran its script"
        );
    }

    #[tokio::test]
    async fn host_runner_disabled_by_default_refuses_imageless_jobs() {
        let temp = tempfile::tempdir().unwrap();
        let db = rg_db::connect_with_pool(
            &format!(
                "sqlite://{}?mode=rwc",
                temp.path().join("host.db").display()
            ),
            rg_db::TEST_CONNECT_TIMEOUT_SECS,
            rg_db::DEFAULT_IDLE_TIMEOUT_SECS,
            rg_db::DEFAULT_MAX_CONNECTIONS,
        )
        .await
        .unwrap();
        rg_db::run_migrations(&db).await.unwrap();
        let user = rg_db::ops::user_ops::create_user(
            &db,
            "host-owner",
            "host-owner@example.com",
            "unused",
            "Host Owner",
        )
        .await
        .unwrap();
        let now = chrono::Utc::now();
        let repo = rg_db::ops::repo_ops::create(
            &db,
            rg_db::entities::repository::ActiveModel {
                id: NotSet,
                owner_id: Set(user.id),
                name: Set("host".into()),
                description: Set(None),
                is_private: Set(true),
                default_branch: Set("main".into()),
                fork_id: Set(None),
                stars_count: Set(0),
                forks_count: Set(0),
                org_id: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
                deleted_at: Set(None),
                origin_repo_id: Set(None),
            },
        )
        .await
        .unwrap();
        let repo_path = temp.path().join("repos/host-owner/host.git");
        std::fs::create_dir_all(&repo_path).unwrap();
        let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
        assert!(git.run(&["init"], Some(&repo_path)).unwrap().success());
        assert!(git
            .run(&["config", "user.name", "CI"], Some(&repo_path))
            .unwrap()
            .success());
        assert!(git
            .run(
                &["config", "user.email", "ci@example.com"],
                Some(&repo_path)
            )
            .unwrap()
            .success());
        std::fs::write(repo_path.join("README.md"), "hi").unwrap();
        assert!(git
            .run(&["add", "README.md"], Some(&repo_path))
            .unwrap()
            .success());
        assert!(git
            .run(&["commit", "-m", "init"], Some(&repo_path))
            .unwrap()
            .success());
        let commit_sha = git
            .run(&["rev-parse", "HEAD"], Some(&repo_path))
            .unwrap()
            .stdout_str()
            .trim()
            .to_owned();
        let pipeline = rg_db::ops::pipeline_ops::create_pipeline(
            &db,
            repo.id,
            &commit_sha,
            "refs/heads/main",
            "manual",
            Some(user.id),
        )
        .await
        .unwrap();
        let stage = rg_db::ops::pipeline_ops::create_stage(&db, pipeline.id, "test", 0)
            .await
            .unwrap();
        let job = rg_db::ops::pipeline_ops::create_job(
            &db,
            stage.id,
            "hostjob",
            "echo should-not-run",
            None,
            None,
            None,
            None,
            None,
            None,
            false,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        // Default runner: host shell execution is NOT allowed, so an imageless
        // job must be refused and its script must never run.
        let mut runner = PipelineRunner::new_local_only(
            db.clone(),
            &temp.path().join("repos"),
            &repo_path,
            pipeline.id,
        );
        runner.set_repo_id(repo.id);
        runner.run().await.unwrap();

        let completed = rg_db::ops::pipeline_ops::get_job(&db, job.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(completed.status, "failed");
        let log = completed.log.unwrap_or_default();
        assert!(
            log.contains("host-shell CI execution is disabled"),
            "expected host-runner refusal, got: {log}"
        );
        assert!(
            !log.contains("should-not-run"),
            "job body executed despite host runner being disabled: {log}"
        );

        // With host execution explicitly enabled, the same job now runs.
        let allow_pipeline = rg_db::ops::pipeline_ops::create_pipeline(
            &db,
            repo.id,
            &commit_sha,
            "refs/heads/main",
            "manual",
            Some(user.id),
        )
        .await
        .unwrap();
        let allow_stage = rg_db::ops::pipeline_ops::create_stage(&db, allow_pipeline.id, "test", 0)
            .await
            .unwrap();
        let allow_job = rg_db::ops::pipeline_ops::create_job(
            &db,
            allow_stage.id,
            "hostjob",
            "echo did-run",
            None,
            None,
            None,
            None,
            None,
            None,
            false,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        let mut runner = PipelineRunner::new_local_only(
            db.clone(),
            &temp.path().join("repos"),
            &repo_path,
            allow_pipeline.id,
        );
        runner.set_repo_id(repo.id);
        runner.set_allow_host_runner(true);
        runner.run().await.unwrap();
        let completed = rg_db::ops::pipeline_ops::get_job(&db, allow_job.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(completed.status, "success", "{:?}", completed.log);
        assert!(completed.log.unwrap_or_default().contains("did-run"));
    }

    // ── The metrics hook the embedded runner reports through ──────────

    static JOB_OUTCOMES: std::sync::Mutex<Vec<(String, Option<std::time::Duration>)>> =
        std::sync::Mutex::new(Vec::new());
    static PIPELINE_OUTCOMES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

    fn observe_job_outcome(status: &str, duration: Option<std::time::Duration>) {
        JOB_OUTCOMES
            .lock()
            .expect("job outcome sink")
            .push((status.to_string(), duration));
    }

    fn observe_pipeline_outcome(status: &str) {
        PIPELINE_OUTCOMES
            .lock()
            .expect("pipeline outcome sink")
            .push(status.to_string());
    }

    /// How long the observed job runs. The sink is process-global and every
    /// other test in this binary that finishes a pipeline appends to it too, so
    /// the assertion identifies its own job by an execution time no `echo` can
    /// reach rather than by a status string four tests share.
    const OBSERVED_JOB_SECS: u64 = 3;

    /// `ci_jobs_total` and `ci_job_duration_seconds` had one producer, and it
    /// sat in the external runner's `finish` handler. The embedded runner —
    /// the only executor on a default instance — settles its own jobs down
    /// here, below the recorder, so neither series was produced at all while a
    /// default instance built (card_e309fbb5a3fd). Same for
    /// `ci_pipelines_total`, which `HighPipelineFailureRate` divides by.
    #[tokio::test]
    async fn a_finished_job_and_pipeline_reach_the_metrics_hook_with_their_outcome() {
        if crate::isolated_observer_test(
            "runner::tests::a_finished_job_and_pipeline_reach_the_metrics_hook_with_their_outcome",
        ) {
            return;
        }
        rg_core::metrics_hook::set_ci_job_finished_observer(observe_job_outcome);
        rg_core::metrics_hook::set_ci_pipeline_finished_observer(observe_pipeline_outcome);

        let temp = tempfile::tempdir().unwrap();
        let (db, repo, repo_path, commit_sha, user_id) =
            repo_with_one_commit(temp.path(), "metrics").await;
        let pipeline = rg_db::ops::pipeline_ops::create_pipeline(
            &db,
            repo.id,
            &commit_sha,
            "refs/heads/main",
            "manual",
            Some(user_id),
        )
        .await
        .unwrap();
        let stage = rg_db::ops::pipeline_ops::create_stage(&db, pipeline.id, "test", 0)
            .await
            .unwrap();
        let job = rg_db::ops::pipeline_ops::create_job(
            &db,
            stage.id,
            "observed",
            &format!("sleep {OBSERVED_JOB_SECS}"),
            None,
            None,
            None,
            None,
            None,
            None,
            false,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        let pipelines_before = PIPELINE_OUTCOMES.lock().expect("pipeline sink").len();

        let mut runner = PipelineRunner::new_local_only(
            db.clone(),
            &temp.path().join("repos"),
            &repo_path,
            pipeline.id,
        );
        runner.set_repo_id(repo.id);
        runner.set_allow_host_runner(true);
        runner.run().await.unwrap();

        let completed = rg_db::ops::pipeline_ops::get_job(&db, job.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(completed.status, "success", "{:?}", completed.log);

        let observed = JOB_OUTCOMES.lock().expect("job outcome sink").clone();
        let slow_success = observed.iter().find(|(status, duration)| {
            status == "success"
                && duration.is_some_and(|measured| {
                    measured >= std::time::Duration::from_secs(OBSERVED_JOB_SECS)
                })
        });
        assert!(
            slow_success.is_some(),
            "no job outcome carried this job's execution time — the embedded runner reported              none of {observed:?}"
        );

        let pipelines = PIPELINE_OUTCOMES.lock().expect("pipeline sink").clone();
        assert!(
            pipelines.len() > pipelines_before,
            "the pipeline reached a terminal status without reporting one: {pipelines:?}"
        );
        assert!(
            pipelines[pipelines_before..].contains(&"success".to_string()),
            "the pipeline succeeded but reported {:?}",
            &pipelines[pipelines_before..]
        );
    }

    /// The embedded runner settled its jobs with `finished_at = None`, so a job
    /// that ran for a second kept no end time: the pipeline page measured it
    /// from `started_at` to the viewer's clock and showed hours. Both outcomes,
    /// because success and failure are separate arms of the settle.
    #[tokio::test]
    async fn an_embedded_job_records_when_it_finished() {
        let temp = tempfile::tempdir().unwrap();
        let (db, repo, repo_path, commit_sha, user_id) =
            repo_with_one_commit(temp.path(), "finished-at").await;
        let pipeline = rg_db::ops::pipeline_ops::create_pipeline(
            &db,
            repo.id,
            &commit_sha,
            "refs/heads/main",
            "manual",
            Some(user_id),
        )
        .await
        .unwrap();
        let stage = rg_db::ops::pipeline_ops::create_stage(&db, pipeline.id, "test", 0)
            .await
            .unwrap();
        let mut jobs = Vec::new();
        for (name, script, allow_failure) in [("passes", "true", false), ("fails", "false", true)] {
            let job = rg_db::ops::pipeline_ops::create_job(
                &db,
                stage.id,
                name,
                script,
                None,
                None,
                None,
                None,
                None,
                None,
                allow_failure,
                None,
                None,
                None,
            )
            .await
            .unwrap();
            jobs.push(job.id);
        }

        let before = chrono::Utc::now().naive_utc();
        let mut runner = PipelineRunner::new_local_only(
            db.clone(),
            &temp.path().join("repos"),
            &repo_path,
            pipeline.id,
        );
        runner.set_repo_id(repo.id);
        runner.set_allow_host_runner(true);
        runner.run().await.unwrap();
        let after = chrono::Utc::now().naive_utc();

        for (job_id, expected) in jobs.into_iter().zip(["success", "failed"]) {
            let job = rg_db::ops::pipeline_ops::get_job(&db, job_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(job.status, expected, "{:?}", job.log);
            let finished = job
                .finished_at
                .unwrap_or_else(|| panic!("{expected} job {} kept no finished_at", job.name));
            let started = job.started_at.expect("a job that ran has a start time");
            assert!(
                started <= finished && before <= finished && finished <= after,
                "{expected} job: started {started}, finished {finished}, run window {before}..{after}"
            );
        }
    }
}
