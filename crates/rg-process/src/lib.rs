//! Scoped child-process trees for commands bounded by cancellation or a deadline.
//!
//! `tokio::process::Command::kill_on_drop(true)` owns only the direct child.
//! Shells are different: a job can already have forked work by the time its
//! deadline elapses, and killing `sh` / PowerShell alone leaves that work alive.
//! This module makes the command and everything it starts one owned resource.

#[cfg(not(any(unix, windows)))]
compile_error!("rg-process supports Unix and Windows process trees only");

use std::process::{Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub mod archive_limit;
pub mod artifact_files;
pub mod cache_key;
pub mod ci_condition;
pub mod ci_services;
pub mod ci_steps;
pub mod claimed_job;
pub mod client_policy;
mod config_syntax;
pub mod container_start;
pub mod directory_name;
pub mod docker_job;
pub mod egress;
mod env_flag;
pub mod event_context;
pub mod hash_files;
pub mod held_directory;
#[cfg(all(test, unix))]
mod image_entrypoint_tests;
pub mod image_reference;
#[cfg(all(test, unix))]
mod job_container_tests;
pub mod job_directory;
#[cfg(all(test, unix))]
mod job_directory_tests;
pub mod job_environment;
mod job_masks;
pub mod kept_files;
// On Windows only the pattern-matching subset used by `hash_files` is called.
#[cfg_attr(not(unix), allow(dead_code))]
pub mod kept_paths;
pub mod label_images;
pub mod leftover;
pub mod live_log;
pub mod log_cut;
pub mod log_mask;
#[cfg(all(test, unix))]
mod node_step_tests;
pub mod packing;
pub mod printed;
mod retired_environment;
mod shell_text;
pub mod spawn_error;
pub mod step_text;
pub mod tar_headers;
pub mod tool_cache;
pub mod tool_cache_limit;
#[cfg(unix)]
mod tool_cache_seed;
pub mod volume;
pub mod work_lock;
pub mod workspace_archive;

pub use config_syntax::describe_config_error;
pub use env_flag::{env_flag, parse_flag, UnreadableFlag};
pub use retired_environment::{refuse_retired_environment, RetiredEnvironment};

/// Unix permissions for state created by a Plombir Git process.
///
/// This is a process policy rather than a file helper on purpose. Git, gix,
/// SQLite, package registries and CI job scripts all create persistent files,
/// and several of those writers are outside our code. Installing one `umask`
/// before the first write is the only boundary they all inherit.
///
/// The default is owner-only. The two group modes are explicit escape hatches
/// for deployments where a backup agent or another operator-owned account
/// reaches the state through a shared group; no supported mode grants access to
/// every local account.
#[derive(Debug, Default, Copy, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum StateCreationPermissions {
    #[default]
    OwnerOnly,
    GroupReadable,
    GroupWritable,
}

impl StateCreationPermissions {
    /// Install the policy for this process and every child it starts.
    ///
    /// Call this after reading configuration but before the first filesystem
    /// creation. `umask` is process-wide, so changing it after workers start
    /// would race with their opens; Plombir Git installs it once during each
    /// state-writing entrypoint's linear startup.
    pub fn install(self) {
        #[cfg(unix)]
        {
            // SAFETY: `umask` is an always-succeeding libc call that swaps a
            // value in this process's credentials and touches no memory. The
            // caller contract above keeps it out of concurrent write paths.
            unsafe { libc::umask(self.umask() as libc::mode_t) };
        }

        #[cfg(not(unix))]
        {
            let _ = self;
        }
    }

    pub const fn umask(self) -> u32 {
        match self {
            Self::OwnerOnly => 0o077,
            Self::GroupReadable => 0o027,
            Self::GroupWritable => 0o007,
        }
    }

    pub const fn regular_file_mode(self) -> u32 {
        0o666 & !self.umask()
    }

    pub const fn directory_mode(self) -> u32 {
        0o777 & !self.umask()
    }
}

impl std::fmt::Display for StateCreationPermissions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self {
            Self::OwnerOnly => "owner-only",
            Self::GroupReadable => "group-readable",
            Self::GroupWritable => "group-writable",
        };
        formatter.write_str(name)
    }
}

/// `uid:gid` of this process, for `docker run --user`, or `None` where the
/// platform has no such identity (Windows).
///
/// A job container bind-mounts a workspace this process created under
/// [`StateCreationPermissions`]: owner-only by default, at most group access,
/// never world. The container's root runs with `--cap-drop ALL`, so it has no
/// `CAP_DAC_OVERRIDE` and is just another uid to the kernel — it can neither
/// read the checkout nor write next to it. Running the job as the owner of the
/// workspace is what makes the mount usable, and it keeps everything the job
/// creates removable by the process that cleans the workspace up afterwards;
/// a root-owned `node_modules` or `target/` would outlive every cleanup.
pub fn container_user() -> Option<String> {
    #[cfg(unix)]
    {
        // SAFETY: getuid/getgid always succeed and touch no memory.
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        Some(format!("{uid}:{gid}"))
    }

    #[cfg(not(unix))]
    {
        None
    }
}

#[cfg(all(test, unix))]
mod container_user_tests {
    #[test]
    fn the_container_user_is_this_process_as_id_reports_it() {
        let id = |flag: &str| {
            let output = std::process::Command::new("id").arg(flag).output().unwrap();
            assert!(output.status.success());
            String::from_utf8(output.stdout).unwrap().trim().to_string()
        };

        assert_eq!(
            super::container_user().as_deref(),
            Some(format!("{}:{}", id("-u"), id("-g")).as_str())
        );
    }
}

#[cfg(test)]
mod state_creation_permission_tests {
    use super::StateCreationPermissions;

    #[test]
    fn every_supported_policy_keeps_world_access_closed() {
        let policies = [
            StateCreationPermissions::OwnerOnly,
            StateCreationPermissions::GroupReadable,
            StateCreationPermissions::GroupWritable,
        ];

        for policy in policies {
            assert_eq!(policy.regular_file_mode() & 0o007, 0, "{policy}");
            assert_eq!(policy.directory_mode() & 0o007, 0, "{policy}");
        }
        assert_eq!(StateCreationPermissions::OwnerOnly.umask(), 0o077);
        assert_eq!(StateCreationPermissions::GroupReadable.umask(), 0o027);
        assert_eq!(StateCreationPermissions::GroupWritable.umask(), 0o007);
    }
}

/// Result of waiting for a blocking command with a deadline.
#[derive(Debug)]
pub enum TimedOutput {
    Completed(Output),
    TimedOut,
    /// The child wrote more than the caller was willing to hold. The refused
    /// stream stopped being read the moment it would have crossed `limit`, so
    /// what the child wrote after that never entered this process's heap — the
    /// count reported here is the pipe's own read, not the size of any buffer.
    OutputTooLarge {
        stream: LimitedStream,
        limit: u64,
        bytes_read: u64,
    },
    /// The tree was killed because what it had written beneath
    /// [`DiskBudget::path`] passed [`DiskBudget::max_bytes`] before the
    /// deadline did. `bytes` is what the poll measured; the tree may have
    /// written a little more between that poll and the kill.
    DiskBudgetExceeded {
        path: std::path::PathBuf,
        bytes: u64,
        limit_bytes: u64,
    },
    /// The tree was killed because it had said nothing on stderr for
    /// [`Patience::idle`].
    WentQuiet {
        idle: Duration,
    },
    /// The tree was killed because nobody waits for it ([`until_abandoned`]).
    Abandoned,
    /// The [`StdoutSink`] had enough while the command was still running, or
    /// nobody waited for it any more, and the tree was killed for that reason
    /// alone. A command that ended by itself is [`Self::Completed`] with its own
    /// status, whatever the sink said.
    StoppedByReader,
}

/// How long a command may take.
///
/// `total` bounds it whatever it does. `idle` is for one whose length somebody
/// else decides, and which says on stderr that it is getting on, like a transfer
/// of git with `--progress`: it may take up to `total` as long as it is never
/// silent for `idle`. One that is `abandonable` changes nothing here that has to
/// be finished, and is stopped once nobody waits for it ([`until_abandoned`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Patience {
    pub total: Duration,
    pub idle: Option<Duration>,
    pub abandonable: bool,
}

impl From<Duration> for Patience {
    fn from(total: Duration) -> Self {
        Self {
            total,
            idle: None,
            abandonable: false,
        }
    }
}

/// A ceiling on what a command may write beneath one directory.
///
/// The deadline bounds time, not bytes: a `git clone` of a repository somebody
/// else controls can fill a volume well inside two minutes. The directory is
/// measured while the command runs, so this bounds the download — it is not an
/// atomic quota, and the child can overshoot by what it writes between two
/// polls. A directory that does not exist yet (a clone destination before git
/// creates it) measures as empty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskBudget {
    pub path: std::path::PathBuf,
    pub max_bytes: u64,
}

impl DiskBudget {
    pub fn new(path: impl Into<std::path::PathBuf>, max_bytes: u64) -> Self {
        Self {
            path: path.into(),
            max_bytes,
        }
    }

    /// What the directory holds now, or `None` when it cannot be read at all.
    pub fn measure(&self) -> Option<u64> {
        directory_size(&self.path)
    }

    /// `Some(bytes)` once the directory holds more than the ceiling.
    fn overrun(&self) -> Option<u64> {
        self.measure().filter(|&bytes| bytes > self.max_bytes)
    }
}

/// How often a [`DiskBudget`] is measured: often enough that a fast local
/// clone stops within a second of crossing it, rarely enough that the walk is
/// noise next to the clone itself.
const DISK_BUDGET_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// How often a wait for a command looks whether the answer is still wanted.
const STOP_POLL_INTERVAL: Duration = Duration::from_millis(100);

tokio::task_local! {
    /// Set once nobody waits for the running step any more.
    static ABANDONED: std::sync::Arc<std::sync::atomic::AtomicBool>;
}

/// Run a step that blocks. Once `abandoned` is set, a command it runs that is
/// [`Patience::abandonable`] is stopped: what somebody else decides the length of
/// is worth it only as long as it is waited for.
pub fn until_abandoned<T>(
    abandoned: std::sync::Arc<std::sync::atomic::AtomicBool>,
    step: impl FnOnce() -> T,
) -> T {
    ABANDONED.sync_scope(abandoned, step)
}

/// How long a tree killed over its [`DiskBudget`], or because its reader had
/// enough, is given to be reaped before the answer is returned anyway.
const KILL_GRACE: Duration = Duration::from_secs(5);

/// The bytes of the regular files beneath `root`. Symlinks are neither followed
/// nor counted, so the walk cannot leave the measured directory.
///
/// `None` only when `root` itself exists and cannot be read. A missing root is
/// empty, and an entry that vanishes mid-walk counts as nothing: git renames
/// its temporary pack and index files as it goes, and failing the whole walk on
/// one of them would skip the very poll that should have stopped the clone.
fn directory_size(root: &std::path::Path) -> Option<u64> {
    let metadata = match std::fs::symlink_metadata(root) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(0),
        Err(_) => return None,
    };
    if !metadata.is_dir() {
        return Some(if metadata.is_file() {
            metadata.len()
        } else {
            0
        });
    }
    let mut total = 0u64;
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) if dir != root => continue,
            Err(_) => return None,
        };
        for entry in entries.flatten() {
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if metadata.is_dir() {
                pending.push(entry.path());
            } else if metadata.is_file() {
                total = total.saturating_add(metadata.len());
            }
        }
    }
    Some(total)
}

/// Which pipe grew past its caller-declared ceiling.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum LimitedStream {
    Stdout,
    Stderr,
}

impl LimitedStream {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
        }
    }
}

impl std::fmt::Display for LimitedStream {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Stage at which a blocking process-tree execution failed.
#[derive(Debug)]
pub enum ProcessOutputError {
    Spawn(std::io::Error),
    Wait(std::io::Error),
}

impl std::fmt::Display for ProcessOutputError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spawn(error) => write!(formatter, "failed to spawn process tree: {error}"),
            Self::Wait(error) => {
                write!(formatter, "failed while waiting for process tree: {error}")
            }
        }
    }
}

impl std::error::Error for ProcessOutputError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Spawn(error) | Self::Wait(error) => Some(error),
        }
    }
}

/// How long the captured pipes may stay open after the direct child exited and
/// its process group was killed.
///
/// Killing the group closes every pipe end its members held, so the readers see
/// EOF almost at once. Only a process that left the group (`setsid`, `nohup
/// setsid`, a double-forking daemon) survives the kill with the pipe still
/// open; for that one the run ends with whatever output arrived in time rather
/// than waiting for a process the job no longer owns.
const ORPHANED_PIPE_GRACE: Duration = Duration::from_secs(5);

/// How the last line of the log of a job that outran its time limit begins: both
/// runners put [`job_timed_out_message`] after what the job had printed.
pub const JOB_TIMED_OUT_PREFIX: &str = "Job timed out after ";

/// What the log of a job stopped at its `timeout_secs` ends with.
pub fn job_timed_out_message(timeout_secs: u64) -> String {
    format!("{JOB_TIMED_OUT_PREFIX}{timeout_secs} seconds")
}

/// The total captured stdout and stderr of one CI job. Both streams get half
/// the budget. Even if every captured byte becomes a three-byte UTF-8
/// replacement character, the resulting log fits the runner upload's 8 MiB
/// request limit with room for notices.
pub const MAX_JOB_LOG_BYTES: usize = 2 * 1024 * 1024;

/// How much of each stream's half of [`MAX_JOB_LOG_BYTES`] is kept from its
/// beginning. The rest is a ring buffer over its end.
///
/// The tail is where a failing command says why, so it gets most of the
/// budget. The head is what says what the job was doing in the first place —
/// the toolchain it found, the dependency it resolved, the first warning — and
/// a log that keeps only the last megabyte of a chatty build has none of it.
const JOB_LOG_HEAD_BYTES: usize = MAX_JOB_LOG_BYTES / 2 / 4;

/// One output stream of a job: its first bytes, its last bytes, and how many
/// fell between them.
///
/// The pipe is drained to the end whatever it says, so a chatty job still
/// finishes with its real exit status; only the middle is not kept.
#[derive(Clone, Default)]
pub struct CapturedStream {
    head: Vec<u8>,
    tail: std::collections::VecDeque<u8>,
    head_limit: usize,
    tail_limit: usize,
    dropped: u64,
}

impl CapturedStream {
    fn new(limit: usize) -> Self {
        let head_limit = JOB_LOG_HEAD_BYTES.min(limit / 2);
        Self {
            head: Vec::new(),
            tail: std::collections::VecDeque::new(),
            head_limit,
            tail_limit: limit - head_limit,
            dropped: 0,
        }
    }

    fn push(&mut self, mut bytes: &[u8]) {
        let into_head = self
            .head_limit
            .saturating_sub(self.head.len())
            .min(bytes.len());
        self.head.extend_from_slice(&bytes[..into_head]);
        bytes = &bytes[into_head..];

        let overflow = (self.tail.len() + bytes.len()).saturating_sub(self.tail_limit);
        let from_tail = overflow.min(self.tail.len());
        self.tail.drain(..from_tail);
        let from_chunk = bytes.len().saturating_sub(self.tail_limit);
        self.tail.extend(&bytes[from_chunk..]);
        self.dropped += (from_tail + from_chunk) as u64;
    }

    /// Whether anything between the head and the tail was dropped.
    pub fn truncated(&self) -> bool {
        self.dropped > 0
    }

    /// Every byte of the stream, when nothing was dropped.
    pub fn bytes(&self) -> Option<Vec<u8>> {
        (!self.truncated()).then(|| self.head.iter().chain(&self.tail).copied().collect())
    }

    /// The stream as the job log shows it, with the omitted middle marked
    /// where it was. Neither end of it is inside of anything in `uncut`: who
    /// masks the log may know more secrets than this runner does.
    fn visible(&self, stream: &str, uncut: &log_cut::Uncut) -> String {
        let Some(whole) = self.bytes() else {
            let head_end = uncut.end_of_head(&self.head);
            let tail: Vec<u8> = self.tail.iter().copied().collect();
            let tail_start = uncut.start_of_tail(&tail);
            let omitted = self.dropped + (self.head.len() - head_end + tail_start) as u64;
            let kept = if head_end == 0 && tail_start == tail.len() {
                ""
            } else {
                "; the first and the last part of it are kept"
            };
            return format!(
                "{}\n[plombir-git-runner] {omitted} bytes of {stream} omitted here{kept}\n{}",
                String::from_utf8_lossy(&self.head[..head_end]),
                String::from_utf8_lossy(&tail[tail_start..]),
            );
        };
        String::from_utf8_lossy(&whole).into_owned()
    }
}

/// What a CI job left behind: its exit status and both captured streams.
pub struct CappedJobOutput {
    pub status: std::process::ExitStatus,
    pub stdout: CapturedStream,
    pub stderr: CapturedStream,
    /// What no cut in them may go through.
    uncut: log_cut::Uncut,
}

impl CappedJobOutput {
    pub fn log(&self) -> String {
        log_of(&self.stdout, &self.stderr, &self.uncut)
    }

    /// The log of a Docker command that runs nothing of the job's. What it prints
    /// may hold a login or a variable of the job all the same, and none is known
    /// here, so of a stream that was cut nothing is shown.
    pub(crate) fn docker_log(&self) -> String {
        log_of(&self.stdout, &self.stderr, &log_cut::Uncut::of_unknown())
    }
}

fn log_of(stdout: &CapturedStream, stderr: &CapturedStream, uncut: &log_cut::Uncut) -> String {
    let mut log = stdout.visible("stdout", uncut);
    let stderr = stderr.visible("stderr", uncut);
    if !stderr.is_empty() {
        if !log.is_empty() {
            log.push('\n');
        }
        log.push_str(&stderr);
    }
    log
}

tokio::task_local! {
    /// The files the processes started now are to keep open.
    static HELD_OPEN: Vec<std::sync::Arc<std::fs::File>>;
}

/// The files that a process started now would keep open, to be handed on to a
/// thread or a task of its own.
pub fn files_held_by_children() -> Vec<std::sync::Arc<std::fs::File>> {
    HELD_OPEN.try_with(Clone::clone).unwrap_or_default()
}

/// What is held open already, and `files`.
fn held_open_with(
    files: impl IntoIterator<Item = std::sync::Arc<std::fs::File>>,
) -> Vec<std::sync::Arc<std::fs::File>> {
    let mut held = files_held_by_children();
    for file in files {
        if !held
            .iter()
            .any(|other| std::sync::Arc::ptr_eq(other, &file))
        {
            held.push(file);
        }
    }
    held
}

/// Run `operation`; every job process it starts has `files` open too, and so do
/// the processes those start. That is on top of what they would have open
/// anyway: work under two locks leaves nobody at work without either.
///
/// For the lock of what the job works on. A server killed outright kills none
/// of them, and the next one must not take their workspace: the lock stays
/// taken until the last of them is gone. On Windows they are killed with the
/// server (a job object), and inherit nothing.
pub async fn with_file_held_by_children<F: std::future::Future>(
    files: impl IntoIterator<Item = std::sync::Arc<std::fs::File>>,
    operation: F,
) -> F::Output {
    let held = held_open_with(files);
    HELD_OPEN.scope(held, operation).await
}

/// [`with_file_held_by_children`] for a step that blocks.
pub fn with_file_held_by_children_of<T>(
    files: impl IntoIterator<Item = std::sync::Arc<std::fs::File>>,
    step: impl FnOnce() -> T,
) -> T {
    HELD_OPEN.sync_scope(held_open_with(files), step)
}

/// Have `command` keep the files open that the processes started now are to keep
/// open, for a caller that spawns it itself.
pub fn keep_held_files_open(command: &mut std::process::Command) {
    for file in files_held_by_children() {
        platform::keep_open_in_child(command, file);
    }
}

/// What a command has to read.
pub enum CommandInput {
    /// Nothing: `/dev/null`.
    Nothing,
    /// Nothing, and whatever of the command writes keeps its standard input open
    /// until it is done. So that can be the file the command is to keep open, if
    /// it is a single one.
    ///
    /// That is the cheap way to hand it over. A file kept open beside the three
    /// standard ones takes a step between `fork` and `exec`, and with one the
    /// standard library copies the page tables of this process for every command:
    /// 2 ms in a server that has just started, 24 ms in one that uses 500 MB.
    NothingAndKept,
    From(Stdio),
}

/// Give `command` its input, and the files it is to keep open.
fn give_input_and_held_files(
    command: &mut std::process::Command,
    input: CommandInput,
) -> std::io::Result<()> {
    let stdin = match input {
        #[cfg(unix)]
        CommandInput::NothingAndKept => {
            if let [held] = files_held_by_children().as_slice() {
                command.stdin(held.try_clone()?);
                return Ok(());
            }
            Stdio::null()
        }
        #[cfg(not(unix))]
        CommandInput::NothingAndKept => Stdio::null(),
        CommandInput::Nothing => Stdio::null(),
        CommandInput::From(stdin) => stdin,
    };
    command.stdin(stdin);
    keep_held_files_open(command);
    Ok(())
}

/// Read CI process output incrementally with a fixed memory ceiling. This is
/// used for the Docker commands of both runner binaries that run nothing of the
/// job's: a cut in the output keeps off none of its values, so what goes into the
/// job's log is [`CappedJobOutput::docker_log`].
/// Dropping this future kills the direct child and its process tree.
/// Completion is the direct child's exit, not pipe EOF: background processes
/// in its group are killed, then pipes are drained for at most
/// [`ORPHANED_PIPE_GRACE`]. Output from a process that escaped the group may
/// therefore be omitted after that grace period.
pub async fn output_ci_job_in_process_tree(
    command: &mut tokio::process::Command,
) -> std::io::Result<CappedJobOutput> {
    let printed = printed::Printed::default();
    output_in_process_tree_with_capture_limit(command, MAX_JOB_LOG_BYTES / 2, &printed, None).await
}

/// [`output_ci_job_in_process_tree`], also offering every read to `live`
/// while the job runs ([`live_log`]) and keeping it in `live`'s
/// [`printed`](live_log::LiveOutput::printed). The captured output is the same
/// either way; dropping `live` when this returns is what ends the live view.
///
/// The log is masked by the server, which finds a secret only whole: a cut in it
/// goes through nothing of `uncut`.
pub async fn output_ci_job_in_process_tree_live(
    command: &mut tokio::process::Command,
    live: live_log::LiveOutput,
    uncut: log_cut::Uncut,
) -> std::io::Result<CappedJobOutput> {
    let printed = live.printed();
    printed.job_begins(uncut);
    output_in_process_tree_with_capture_limit(command, MAX_JOB_LOG_BYTES / 2, &printed, Some(&live))
        .await
}

/// [`output_ci_job_in_process_tree`] for one step of a job of steps: half the
/// budget, so a step's log travels to the server in one report and a job of
/// several steps does not hold several job logs' worth in memory at once. What
/// the step prints is offered to `live` and kept in its `printed`, as with
/// [`output_ci_job_in_process_tree_live`].
pub async fn output_ci_step_in_process_tree(
    command: &mut tokio::process::Command,
    live: &live_log::LiveOutput,
) -> std::io::Result<CappedJobOutput> {
    output_in_process_tree_with_capture_limit(
        command,
        MAX_JOB_LOG_BYTES / 4,
        &live.printed(),
        Some(live),
    )
    .await
}

async fn read_to_capture_limit<R: tokio::io::AsyncRead + Unpin>(
    pipe: &mut R,
    stream: live_log::Stream,
    printed: &printed::Printed,
    live: Option<&live_log::LiveOutput>,
) -> std::io::Result<()> {
    use tokio::io::AsyncReadExt as _;

    // An inline 8 KiB array in each async reader becomes part of every caller's
    // future. The embedded runner has deep async call chains and small worker
    // stacks; keep these read windows on the heap.
    let mut chunk = Box::new([0u8; 8192]);
    loop {
        let read = pipe.read(&mut chunk[..]).await?;
        if read == 0 {
            return Ok(());
        }
        match live {
            Some(live) => live.offer(stream, &chunk[..read]),
            None => printed.push(stream, &chunk[..read]),
        }
    }
}

async fn output_in_process_tree_with_capture_limit(
    command: &mut tokio::process::Command,
    limit: usize,
    printed: &printed::Printed,
    live: Option<&live_log::LiveOutput>,
) -> std::io::Result<CappedJobOutput> {
    printed.process_begins(limit);
    // Match `Command::output`: no inherited stdin, captured stdout/stderr. The
    // direct-child guard remains defense in depth if platform setup fails after
    // spawn but before the tree owner is returned.
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    keep_held_files_open(command.as_std_mut());

    let (mut child, tree) = platform::spawn_async(command)?;
    let mut stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("stdout was not piped"))?;
    let mut stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| std::io::Error::other("stderr was not piped"))?;

    let status = {
        // The pipes are read while the child runs: a child that fills a pipe
        // buffer nobody drains blocks forever on its next write.
        let drain = async {
            tokio::try_join!(
                read_to_capture_limit(&mut stdout_pipe, live_log::Stream::Stdout, printed, live,),
                read_to_capture_limit(&mut stderr_pipe, live_log::Stream::Stderr, printed, live,),
            )
            .map(drop)
        };
        let mut drain = std::pin::pin!(drain);

        enum First {
            Exited(std::io::Result<std::process::ExitStatus>),
            Drained(std::io::Result<()>),
        }
        let first = tokio::select! {
            status = child.wait() => First::Exited(status),
            drained = &mut drain => First::Drained(drained),
        };
        let (status, drained) = match first {
            First::Exited(status) => (status?, None),
            First::Drained(drained) => (child.wait().await?, Some(drained)),
        };

        // The child is gone; anything left in its group is a background job
        // the script started. Kill it before waiting on the pipes it holds.
        drop(tree);
        match drained {
            Some(drained) => drained?,
            None => match tokio::time::timeout(ORPHANED_PIPE_GRACE, &mut drain).await {
                Ok(drained) => drained?,
                Err(_) => tracing::warn!(
                    grace_secs = ORPHANED_PIPE_GRACE.as_secs(),
                    "a process outside the job's process group still holds its output pipe; \
                     returning the output captured so far"
                ),
            },
        }
        status
    };

    let (stdout, stderr, uncut) = printed.process_ended();
    Ok(CappedJobOutput {
        status,
        stdout,
        stderr,
        uncut,
    })
}

/// Run a blocking command under a deadline *and* under caller-declared stdout /
/// stderr ceilings, while owning its whole descendant tree.
///
/// The waiter thread owns the `Child`; this thread owns the process-group / Job
/// Object guard. On timeout the guard is dropped first, terminating the tree,
/// and only then is the waiter joined if it has already finished. A descendant
/// outside the process group can keep a pipe open after teardown; on timeout the
/// waiter and its reader threads are detached so they cannot extend the deadline.
///
/// The deadline used to be the *only* bound: a `git ls-tree` over a repository
/// with a huge fan-out could answer with a listing hundreds of megabytes long —
/// and did, entirely in this process's memory, before the caller had a chance to
/// look at any of it. The unbounded twin this variant replaced is gone rather
/// than deprecated: a public entry point that drains a pipe into `Vec<u8>` with
/// no ceiling is the defect, and leaving it callable only moves the next
/// occurrence one caller along.
///
/// The reader stops the moment one more byte would cross the limit, then drops
/// its pipe end: on the next write the child sees `EPIPE` (or `SIGPIPE`) and
/// exits shortly after. The count returned is what actually left the kernel
/// into user space, not the size of any buffer allocated on top of it.
pub fn output_in_process_tree_with_timeout_and_limit(
    command: &mut std::process::Command,
    patience: impl Into<Patience>,
    stdout_limit_bytes: u64,
    stderr_limit_bytes: u64,
) -> Result<TimedOutput, ProcessOutputError> {
    output_in_process_tree_with_timeout_limit_and_disk_budget(
        command,
        patience,
        stdout_limit_bytes,
        stderr_limit_bytes,
        None,
        None,
    )
}

/// Takes the stdout of a command as it arrives, instead of having it kept. After
/// a `Break` nothing more is read, and a command that still runs is stopped.
pub type StdoutSink = Box<dyn FnMut(&[u8]) -> std::ops::ControlFlow<()> + Send>;

/// [`output_in_process_tree_with_timeout_and_limit`], plus an optional ceiling
/// on what the tree writes beneath one directory.
///
/// With a budget the wait is cut into one-second slices and the directory is
/// measured between them; the moment it holds more than the ceiling the tree is
/// killed and the answer is [`TimedOutput::DiskBudgetExceeded`], without
/// waiting out the deadline. A run that exits on its own is measured once more,
/// so one that crossed the ceiling between two polls is refused too. Nothing
/// removes what the tree wrote: the caller named the directory and decides
/// whether it survives.
///
/// With a `stdout_sink` the output goes there and none of it is kept, so the
/// ceiling on stdout does not apply and the answer has an empty one. When the
/// sink breaks off, a command that has already ended is answered for as ever;
/// one that runs is killed, and the answer is [`TimedOutput::StoppedByReader`].
/// Our end of the pipe stays open until then, so that no failure to write to it
/// can pass for the command's own.
pub fn output_in_process_tree_with_timeout_limit_and_disk_budget(
    command: &mut std::process::Command,
    patience: impl Into<Patience>,
    stdout_limit_bytes: u64,
    stderr_limit_bytes: u64,
    disk_budget: Option<&DiskBudget>,
    stdout_sink: Option<StdoutSink>,
) -> Result<TimedOutput, ProcessOutputError> {
    output_in_process_tree_with_input(
        command,
        CommandInput::Nothing,
        patience.into(),
        stdout_limit_bytes,
        stderr_limit_bytes,
        disk_budget,
        stdout_sink,
        None,
    )
}

/// [`output_in_process_tree_with_timeout_limit_and_disk_budget`], with something
/// to read for the command: a file, which needs nobody to feed it.
///
/// With [`Patience::idle`] a line of stderr that the command wrote over, as a
/// progress line is, is not kept.
///
/// Once `stop` is set nobody waits for the answer any more: a command that runs
/// is killed as if the sink had broken off, within [`STOP_POLL_INTERVAL`].
// Wide by design: every bound of the command, each optional but the first three.
#[allow(clippy::too_many_arguments)]
pub fn output_in_process_tree_with_input(
    command: &mut std::process::Command,
    input: CommandInput,
    patience: Patience,
    stdout_limit_bytes: u64,
    stderr_limit_bytes: u64,
    disk_budget: Option<&DiskBudget>,
    stdout_sink: Option<StdoutSink>,
    stop: Option<&AtomicBool>,
) -> Result<TimedOutput, ProcessOutputError> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    give_input_and_held_files(command, input).map_err(ProcessOutputError::Spawn)?;

    let (mut child, tree) = platform::spawn_sync(command).map_err(ProcessOutputError::Spawn)?;
    let stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| ProcessOutputError::Spawn(std::io::Error::other("stdout was not piped")))?;
    let stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| ProcessOutputError::Spawn(std::io::Error::other("stderr was not piped")))?;

    let started = std::time::Instant::now();
    let mut deadline = started + patience.total;
    let last_heard = patience
        .idle
        .map(|_| std::sync::Arc::new(std::sync::Mutex::new(started)));
    let heard = last_heard.clone();
    // Room for every event, so no sender ever blocks on a slow receiver.
    let (sender, receiver) = std::sync::mpsc::sync_channel(3);
    let waiter = std::thread::Builder::new()
        .name("rg-process-wait-bounded".into())
        .spawn(move || {
            let exited = sender.clone();
            let has_enough = sender.clone();
            let result = wait_with_capped_output(
                child,
                stdout_pipe,
                stderr_pipe,
                stdout_limit_bytes,
                stderr_limit_bytes,
                stdout_sink,
                heard,
                move || drop(has_enough.send(WaiterEvent::ReaderHasEnough)),
                move |status| drop(exited.send(WaiterEvent::ChildExited(status))),
            );
            drop(sender.send(WaiterEvent::Finished(result)));
        })
        .map_err(ProcessOutputError::Wait)?;

    let abandoned = patience
        .abandonable
        .then(|| ABANDONED.try_with(std::sync::Arc::clone).ok())
        .flatten();
    let mut tree = Some(tree);
    let mut stopped_by_reader = false;
    loop {
        // No tree: the child has ended or is being killed already.
        if tree.is_some() && stop.is_some_and(|stop| stop.load(Ordering::Relaxed)) {
            drop(tree.take());
            stopped_by_reader = true;
            deadline = deadline.min(std::time::Instant::now() + KILL_GRACE);
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let mut slice = match (stop, disk_budget) {
            (Some(_), _) => remaining.min(STOP_POLL_INTERVAL),
            (None, Some(_)) => remaining.min(DISK_BUDGET_POLL_INTERVAL),
            (None, None) => remaining,
        };
        // Until it is over: what is left then is to read its last words.
        let quiet = match (&tree, patience.idle, &last_heard) {
            (Some(_), Some(idle), Some(last_heard)) => {
                Some((idle, idle.saturating_sub(lock(last_heard).elapsed())))
            }
            _ => None,
        };
        if let Some((idle, left)) = quiet {
            if left.is_zero() {
                end(tree, &receiver, waiter)?;
                return Ok(TimedOutput::WentQuiet { idle });
            }
            slice = slice.min(left);
        }
        if let (Some(_), Some(abandoned)) = (&tree, &abandoned) {
            if abandoned.load(Ordering::Relaxed) {
                end(tree, &receiver, waiter)?;
                return Ok(TimedOutput::Abandoned);
            }
            slice = slice.min(STOP_POLL_INTERVAL);
        }
        match receiver.recv_timeout(slice) {
            Ok(WaiterEvent::ReaderHasEnough) => {
                // No tree: the child is gone already, and by itself.
                if let Some(tree) = tree.take() {
                    drop(tree);
                    stopped_by_reader = true;
                    deadline = deadline.min(std::time::Instant::now() + KILL_GRACE);
                }
            }
            Ok(WaiterEvent::ChildExited(status)) => {
                // It may have ended by itself in the moment before the kill.
                stopped_by_reader &= platform::may_have_been_killed(&status);
                // The direct child is reaped while the readers may still be
                // blocked on a pipe a background descendant inherited. Killing
                // the group now is what lets them reach EOF; waiting for EOF
                // first would wait out the whole deadline instead.
                drop(tree.take());
            }
            Ok(WaiterEvent::Finished(result)) => {
                // Even a bounded reader that overflowed leaves the tree owning
                // whatever descendants the direct child had spawned; drop first
                // so the guard SIGKILLs anything still holding a captured pipe.
                drop(tree.take());
                join_waiter(waiter).map_err(ProcessOutputError::Wait)?;
                // One last measure once nothing writes any more: a run fast
                // enough to finish between two polls wrote just as much, and
                // the bytes are on disk all the same.
                if let Some(budget) = disk_budget {
                    if let Some(bytes) = budget.overrun() {
                        return Ok(TimedOutput::DiskBudgetExceeded {
                            path: budget.path.clone(),
                            bytes,
                            limit_bytes: budget.max_bytes,
                        });
                    }
                }
                let output = result.map_err(ProcessOutputError::Wait)?;
                return Ok(if stopped_by_reader {
                    TimedOutput::StoppedByReader
                } else {
                    output
                });
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                let overrun =
                    disk_budget.and_then(|budget| budget.overrun().map(|bytes| (budget, bytes)));
                if let Some((budget, bytes)) = overrun {
                    // Killed before anything else, so a descendant writing
                    // into the measured directory stops here, not at the
                    // deadline. The caller usually removes that directory
                    // next, so the direct child is given a moment to be
                    // reaped first; past that the waiter is detached like on
                    // a timeout, so an escaped pipe holder cannot stretch the
                    // refusal.
                    drop(tree.take());
                    let_it_be_reaped(&receiver, waiter)?;
                    return Ok(TimedOutput::DiskBudgetExceeded {
                        path: budget.path.clone(),
                        bytes,
                        limit_bytes: budget.max_bytes,
                    });
                }
                if slice < remaining {
                    continue;
                }
                drop(tree.take());
                // A process that called setsid may still own a pipe end. Its
                // reader cannot be joined without losing the deadline. The
                // waiter retains and eventually reaps the direct child; its
                // threads exit when the escaped process closes the pipe.
                drop(waiter);
                return Ok(if stopped_by_reader {
                    TimedOutput::StoppedByReader
                } else {
                    TimedOutput::TimedOut
                });
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                drop(tree.take());
                join_waiter(waiter).map_err(ProcessOutputError::Wait)?;
                return Err(ProcessOutputError::Wait(std::io::Error::other(
                    "process wait thread disconnected before reporting an output",
                )));
            }
        }
    }
}

/// What the waiter thread reports to the thread that owns the process tree.
enum WaiterEvent {
    /// The [`StdoutSink`] wants no more; the pipe is still open.
    ReaderHasEnough,
    /// The direct child has been reaped; the readers may still be draining.
    ChildExited(std::process::ExitStatus),
    Finished(std::io::Result<TimedOutput>),
}

/// What one reader thread returns after draining (or refusing) its pipe.
enum ReaderOutcome {
    Full(Vec<u8>),
    /// The [`StdoutSink`] broke off. The pipe is open for as long as this is kept.
    HasEnough(std::process::ChildStdout),
    Exceeded {
        limit: u64,
        bytes_read: u64,
    },
}

impl ReaderOutcome {
    /// What was kept of the output. Called once the child is reaped, when nobody
    /// is left to miss the pipe of a reader that had enough.
    fn kept(self) -> Vec<u8> {
        match self {
            Self::Full(bytes) => bytes,
            Self::HasEnough(pipe) => {
                drop(pipe);
                Vec::new()
            }
            Self::Exceeded { .. } => Vec::new(),
        }
    }
}

fn read_capped<R: std::io::Read>(mut reader: R, limit: u64) -> std::io::Result<ReaderOutcome> {
    let mut buf: Vec<u8> = Vec::new();
    let mut total: u64 = 0;
    let mut chunk = [0u8; 8192];
    loop {
        let n = match reader.read(&mut chunk) {
            Ok(0) => return Ok(ReaderOutcome::Full(buf)),
            Ok(n) => n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        let new_total = total.saturating_add(n as u64);
        if new_total > limit {
            // Do NOT append the overflow chunk — the point of the ceiling is
            // that these bytes never enter this process's memory. Dropping
            // `reader` on return closes our end of the pipe, and the child
            // sees SIGPIPE / EPIPE on the next write.
            return Ok(ReaderOutcome::Exceeded {
                limit,
                bytes_read: new_total,
            });
        }
        buf.extend_from_slice(&chunk[..n]);
        total = new_total;
    }
}

/// When a command last said anything.
type LastHeard = std::sync::Arc<std::sync::Mutex<std::time::Instant>>;

fn lock(last_heard: &LastHeard) -> std::sync::MutexGuard<'_, std::time::Instant> {
    last_heard
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// [`read_capped`] for a pipe that carries progress: each read is noted in
/// `last_heard`, and of a line written over again and again only the last text
/// is kept, so that hours of progress neither fill the limit nor hide the error
/// at the end.
fn read_progress<R: std::io::Read>(
    mut reader: R,
    limit: u64,
    last_heard: &LastHeard,
) -> std::io::Result<ReaderOutcome> {
    let mut kept: Vec<u8> = Vec::new();
    let mut line_start = 0;
    let mut returned = false;
    let mut chunk = [0u8; 8192];
    loop {
        let n = match reader.read(&mut chunk) {
            Ok(0) => return Ok(ReaderOutcome::Full(kept)),
            Ok(n) => n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        *lock(last_heard) = std::time::Instant::now();
        for &byte in &chunk[..n] {
            if std::mem::take(&mut returned) && byte != b'\n' {
                kept.truncate(line_start);
            }
            match byte {
                b'\r' => returned = true,
                _ => kept.push(byte),
            }
            if byte == b'\n' {
                line_start = kept.len();
            }
            if kept.len() as u64 > limit {
                return Ok(ReaderOutcome::Exceeded {
                    limit,
                    bytes_read: kept.len() as u64,
                });
            }
        }
    }
}

/// Hand a pipe to `sink` as it is read. When `sink` breaks off, `on_enough` says
/// so to the owner of the process, and the pipe is given back still open.
fn read_into(
    mut reader: std::process::ChildStdout,
    mut sink: StdoutSink,
    on_enough: impl FnOnce(),
) -> std::io::Result<ReaderOutcome> {
    use std::io::Read as _;
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let n = match reader.read(&mut chunk) {
            Ok(0) => return Ok(ReaderOutcome::Full(Vec::new())),
            Ok(n) => n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        if sink(&chunk[..n]).is_break() {
            on_enough();
            return Ok(ReaderOutcome::HasEnough(reader));
        }
    }
}

// Wide by design: both pipes with their ceilings, and the two events of the wait.
#[allow(clippy::too_many_arguments)]
fn wait_with_capped_output(
    mut child: std::process::Child,
    stdout_pipe: std::process::ChildStdout,
    stderr_pipe: std::process::ChildStderr,
    stdout_limit: u64,
    stderr_limit: u64,
    stdout_sink: Option<StdoutSink>,
    heard: Option<LastHeard>,
    on_enough: impl FnOnce() + Send + 'static,
    on_child_exit: impl FnOnce(std::process::ExitStatus),
) -> std::io::Result<TimedOutput> {
    let stdout_handle = std::thread::Builder::new()
        .name("rg-process-read-stdout".into())
        .spawn(move || match stdout_sink {
            Some(sink) => read_into(stdout_pipe, sink, on_enough),
            None => read_capped(stdout_pipe, stdout_limit),
        })?;
    let stderr_handle = std::thread::Builder::new()
        .name("rg-process-read-stderr".into())
        .spawn(move || match heard {
            Some(heard) => read_progress(stderr_pipe, stderr_limit, &heard),
            None => read_capped(stderr_pipe, stderr_limit),
        })?;

    // Reap the child before joining the readers: a background descendant that
    // inherited stdout keeps the pipe open after the child is gone, and only
    // the tree owner killing the group (told by `on_child_exit`) ends it. On
    // overflow the reader has already closed its pipe end, so the child's
    // next write returns EPIPE and it exits; a child that ignores SIGPIPE
    // hits the outer deadline instead, which is what the tree guard is for.
    let status = child.wait()?;
    on_child_exit(status);

    let stdout_result = stdout_handle
        .join()
        .map_err(|_| std::io::Error::other("stdout reader thread panicked"))??;
    let stderr_result = stderr_handle
        .join()
        .map_err(|_| std::io::Error::other("stderr reader thread panicked"))??;

    match (stdout_result, stderr_result) {
        (ReaderOutcome::Exceeded { limit, bytes_read }, _) => Ok(TimedOutput::OutputTooLarge {
            stream: LimitedStream::Stdout,
            limit,
            bytes_read,
        }),
        (_, ReaderOutcome::Exceeded { limit, bytes_read }) => Ok(TimedOutput::OutputTooLarge {
            stream: LimitedStream::Stderr,
            limit,
            bytes_read,
        }),
        (stdout, stderr) => Ok(TimedOutput::Completed(Output {
            status,
            stdout: stdout.kept(),
            stderr: stderr.kept(),
        })),
    }
}

/// End a command that is in the middle of something: ask it to first, and kill
/// what is left of its tree. Git takes back the locks it holds on refs when it is
/// asked to end, and one that is killed leaves them to refuse every later change.
fn end(
    tree: Option<platform::ProcessTree>,
    receiver: &std::sync::mpsc::Receiver<WaiterEvent>,
    waiter: std::thread::JoinHandle<()>,
) -> Result<(), ProcessOutputError> {
    if tree.as_ref().is_some_and(platform::ProcessTree::ask_to_end) {
        let end = std::time::Instant::now() + KILL_GRACE;
        loop {
            let left = end.saturating_duration_since(std::time::Instant::now());
            match receiver.recv_timeout(left) {
                Ok(WaiterEvent::ReaderHasEnough) => {}
                Ok(WaiterEvent::Finished(_)) => {
                    drop(tree);
                    return join_waiter(waiter).map_err(ProcessOutputError::Wait);
                }
                Ok(WaiterEvent::ChildExited(_)) | Err(_) => break,
            }
        }
    }
    drop(tree);
    let_it_be_reaped(receiver, waiter)
}

/// Give a tree that was just killed a moment to be reaped, because its caller
/// usually removes what it wrote next. An escaped holder of a pipe gets no more
/// than that.
fn let_it_be_reaped(
    receiver: &std::sync::mpsc::Receiver<WaiterEvent>,
    waiter: std::thread::JoinHandle<()>,
) -> Result<(), ProcessOutputError> {
    let end = std::time::Instant::now() + KILL_GRACE;
    loop {
        let left = end.saturating_duration_since(std::time::Instant::now());
        match receiver.recv_timeout(left) {
            Ok(WaiterEvent::Finished(_)) => {
                return join_waiter(waiter).map_err(ProcessOutputError::Wait)
            }
            Ok(_) => {}
            Err(_) => return Ok(()),
        }
    }
}

fn join_waiter(waiter: std::thread::JoinHandle<()>) -> std::io::Result<()> {
    waiter
        .join()
        .map_err(|_| std::io::Error::other("process wait thread panicked"))
}

#[cfg(all(test, unix))]
mod bounded_tests {
    use super::*;

    fn patiently(script: &str, idle_ms: u64, total_ms: u64) -> TimedOutput {
        output_in_process_tree_with_input(
            std::process::Command::new("sh").args(["-c", script]),
            CommandInput::Nothing,
            Patience {
                total: Duration::from_millis(total_ms),
                idle: Some(Duration::from_millis(idle_ms)),
                abandonable: true,
            },
            1024,
            1024,
            None,
            None,
            None,
        )
        .expect("run sh")
    }

    /// The length of a command that says it is getting on is not bounded by how
    /// long it may be silent.
    #[test]
    fn a_command_that_keeps_talking_may_go_on() {
        let script = "for i in 1 2 3 4 5 6 7 8; do printf '%s%%\\r' $i >&2; sleep 0.2; done; \
                      printf 'error: at the end\\n' >&2; echo out";
        let started = std::time::Instant::now();
        let TimedOutput::Completed(output) = patiently(script, 1000, 30_000) else {
            panic!("the command was stopped");
        };
        assert!(started.elapsed() > Duration::from_millis(1500));
        assert_eq!(output.stdout, b"out\n");
        assert_eq!(output.stderr, b"error: at the end\n");
    }

    #[test]
    fn a_command_that_went_quiet_is_stopped() {
        let started = std::time::Instant::now();
        let stopped = patiently("echo begun >&2; sleep 60", 300, 30_000);
        assert!(
            matches!(stopped, TimedOutput::WentQuiet { idle } if idle.as_millis() == 300),
            "{stopped:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_command_that_never_stops_talking_is_stopped_in_the_end() {
        let stopped = patiently("while :; do echo more >&2; sleep 0.1; done", 5000, 700);
        assert!(matches!(stopped, TimedOutput::TimedOut), "{stopped:?}");
    }

    #[test]
    fn a_command_nobody_waits_for_is_stopped() {
        let abandoned = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let started = std::time::Instant::now();
        let setter = std::thread::spawn({
            let abandoned = abandoned.clone();
            move || {
                std::thread::sleep(Duration::from_millis(300));
                abandoned.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        });
        let stopped = until_abandoned(abandoned, || patiently("sleep 60", 30_000, 30_000));
        assert!(matches!(stopped, TimedOutput::Abandoned), "{stopped:?}");
        assert!(started.elapsed() < Duration::from_secs(5));
        setter.join().unwrap();
    }

    /// Hours of progress are one line, and no reason to stop the command.
    #[test]
    fn progress_does_not_fill_the_limit_of_stderr() {
        let script = "i=0; while [ $i -lt 2000 ]; do i=$((i+1)); \
                      printf 'Receiving objects: %s\\r' $i >&2; done; \
                      printf 'done\\r\\nlast' >&2";
        let TimedOutput::Completed(output) = patiently(script, 5000, 30_000) else {
            panic!("the command was stopped");
        };
        assert_eq!(output.stderr, b"done\nlast");
    }

    /// Peak resident-set size of this test process so far, in bytes.
    ///
    /// The *peak*, not the current one: an allocation freed by the time the
    /// test finishes is back off the books, and a snapshot taken afterwards
    /// cannot tell "buffered 400 MiB and released it" from "streamed 8 KiB at
    /// a time". `VmHWM` is the high-water mark, which is the number a broken
    /// ceiling would move — and nextest runs every test in its own process, so
    /// the mark belongs to this test alone.
    fn peak_resident_bytes() -> Option<u64> {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        let line = status
            .lines()
            .find(|line| line.starts_with("VmHWM:"))?
            .strip_prefix("VmHWM:")?;
        let kib: u64 = line.split_whitespace().next()?.parse().ok()?;
        Some(kib * 1024)
    }

    #[test]
    fn a_stream_under_the_ceiling_reads_normally() {
        let mut command = std::process::Command::new("sh");
        command.args(["-c", "printf 'hello, plombir-git\\n'"]);

        let result = output_in_process_tree_with_timeout_and_limit(
            &mut command,
            Duration::from_secs(5),
            1024,
            1024,
        )
        .expect("bounded run failed");

        match result {
            TimedOutput::Completed(output) => {
                assert!(output.status.success(), "child exited non-zero");
                assert_eq!(output.stdout, b"hello, plombir-git\n");
                assert!(output.stderr.is_empty(), "unexpected stderr");
            }
            other => panic!("expected Completed, got {other:?}"),
        }
    }

    #[test]
    fn a_stdout_stream_past_the_ceiling_reports_output_too_large() {
        let mut command = std::process::Command::new("sh");
        // Emit 1 MiB of `a`s, more than the ceiling.
        command.args(["-c", "head -c 1048576 /dev/zero | tr '\\0' 'a'"]);

        let result = output_in_process_tree_with_timeout_and_limit(
            &mut command,
            Duration::from_secs(10),
            65_536,
            1024,
        )
        .expect("bounded run failed");

        match result {
            TimedOutput::OutputTooLarge {
                stream,
                limit,
                bytes_read,
            } => {
                assert_eq!(stream, LimitedStream::Stdout, "wrong stream flagged");
                assert_eq!(limit, 65_536, "wrong limit echoed back");
                assert!(
                    bytes_read > limit,
                    "bytes_read {bytes_read} should exceed limit {limit}"
                );
                // The reader stops the moment ONE chunk crosses the ceiling,
                // so bytes_read is bounded by limit + one chunk (~8 KiB) —
                // never the whole 1 MiB the child tried to emit.
                assert!(
                    bytes_read < limit + 64 * 1024,
                    "bytes_read {bytes_read} suggests the reader kept going past the ceiling"
                );
            }
            other => panic!("expected OutputTooLarge, got {other:?}"),
        }
    }

    #[test]
    fn a_stderr_stream_past_the_ceiling_reports_output_too_large_on_stderr() {
        let mut command = std::process::Command::new("sh");
        command.args(["-c", "head -c 1048576 /dev/zero | tr '\\0' 'e' 1>&2"]);

        let result = output_in_process_tree_with_timeout_and_limit(
            &mut command,
            Duration::from_secs(10),
            1024,
            65_536,
        )
        .expect("bounded run failed");

        match result {
            TimedOutput::OutputTooLarge { stream, limit, .. } => {
                assert_eq!(stream, LimitedStream::Stderr);
                assert_eq!(limit, 65_536);
            }
            other => panic!("expected OutputTooLarge on stderr, got {other:?}"),
        }
    }

    #[test]
    fn a_sink_is_given_the_whole_output_and_none_of_it_is_kept() {
        let (sender, received) = std::sync::mpsc::channel();
        let mut command = std::process::Command::new("sh");
        command.args(["-c", "head -c 300000 /dev/zero; exit 3"]);
        let result = output_in_process_tree_with_timeout_limit_and_disk_budget(
            &mut command,
            Duration::from_secs(30),
            1024,
            1024,
            None,
            Some(Box::new(move |chunk: &[u8]| {
                sender.send(chunk.len()).expect("the test is listening");
                std::ops::ControlFlow::Continue(())
            })),
        )
        .expect("the run failed");
        let output = match result {
            TimedOutput::Completed(output) => output,
            other => panic!("expected Completed, got {other:?}"),
        };
        assert_eq!(output.status.code(), Some(3));
        assert!(output.stdout.is_empty());
        assert_eq!(received.iter().sum::<usize>(), 300_000);
    }

    #[test]
    fn a_sink_that_has_enough_ends_an_endless_command() {
        let mut command = std::process::Command::new("yes");
        let result = output_in_process_tree_with_timeout_limit_and_disk_budget(
            &mut command,
            Duration::from_secs(30),
            1024,
            1024,
            None,
            Some(Box::new(|_: &[u8]| std::ops::ControlFlow::Break(()))),
        )
        .expect("the run failed");
        assert!(matches!(result, TimedOutput::StoppedByReader), "{result:?}");
    }

    #[test]
    fn a_command_that_ended_by_itself_keeps_its_status_whatever_the_sink_says() {
        let mut command = std::process::Command::new("sh");
        command.args(["-c", "printf enough; echo why >&2; exit 3"]);
        let result = output_in_process_tree_with_timeout_limit_and_disk_budget(
            &mut command,
            Duration::from_secs(30),
            1024,
            1024,
            None,
            Some(Box::new(|_: &[u8]| {
                // Let it get to its exit.
                std::thread::sleep(Duration::from_secs(1));
                std::ops::ControlFlow::Break(())
            })),
        )
        .expect("the run failed");
        let output = match result {
            TimedOutput::Completed(output) => output,
            other => panic!("expected Completed, got {other:?}"),
        };
        assert_eq!(output.status.code(), Some(3));
        assert_eq!(output.stderr, b"why\n");
    }

    /// Nobody waits for the answer of a command any more, and it has not said a
    /// word yet.
    #[test]
    fn a_command_told_to_stop_is_killed() {
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let teller = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                stop.store(true, Ordering::Relaxed);
            })
        };
        let started = std::time::Instant::now();
        let result = output_in_process_tree_with_input(
            std::process::Command::new("sleep").arg("60"),
            CommandInput::Nothing,
            Duration::from_secs(30).into(),
            1024,
            1024,
            None,
            None,
            Some(&stop),
        )
        .expect("the run failed");
        teller.join().unwrap();
        assert!(matches!(result, TimedOutput::StoppedByReader), "{result:?}");
        assert!(started.elapsed() >= Duration::from_millis(300));
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
    }

    /// A command that has said enough and computes on without a word is not
    /// waited for: its next write, or the deadline, may be minutes away.
    #[test]
    fn a_sink_that_has_enough_ends_a_command_that_writes_no_more() {
        let started = std::time::Instant::now();
        let mut command = std::process::Command::new("sh");
        command.args(["-c", "printf enough; sleep 60"]);
        let result = output_in_process_tree_with_timeout_limit_and_disk_budget(
            &mut command,
            Duration::from_secs(30),
            1024,
            1024,
            None,
            Some(Box::new(|_: &[u8]| std::ops::ControlFlow::Break(()))),
        )
        .expect("the run failed");
        assert!(matches!(result, TimedOutput::StoppedByReader), "{result:?}");
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "{:?}",
            started.elapsed()
        );
    }

    /// The measurement the whole ceiling exists for.
    ///
    /// A subprocess emits 128 MiB of zeros to stdout; the bounded reader
    /// refuses at 4 MiB. If the ceiling is removed (a mutation of
    /// `read_capped` that never returns `Exceeded`), the whole 128 MiB flows
    /// into `Vec<u8>` and this test's process high-water mark grows by
    /// approximately that amount — the number no exit-code or status
    /// assertion can see.
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "reads VmHWM from /proc/self/status"
    )]
    #[test]
    fn bounded_reads_do_not_grow_the_process_by_the_size_of_a_refused_stream() {
        // 128 MiB of `/dev/zero` — well above the 4 MiB ceiling and orders
        // above the ~10 MiB of measurement noise this process holds anyway.
        const REFUSED_BYTES: u64 = 128 * 1024 * 1024;
        const CEILING: u64 = 4 * 1024 * 1024;

        let before = peak_resident_bytes().expect("no /proc/self/status to measure against");

        let mut command = std::process::Command::new("sh");
        command.args(["-c", &format!("head -c {REFUSED_BYTES} /dev/zero")]);

        let result = output_in_process_tree_with_timeout_and_limit(
            &mut command,
            Duration::from_secs(30),
            CEILING,
            1024,
        )
        .expect("bounded run failed");

        assert!(
            matches!(result, TimedOutput::OutputTooLarge { .. }),
            "expected OutputTooLarge, got {result:?}"
        );

        let after = peak_resident_bytes().expect("no /proc/self/status to measure against");
        let grew = after.saturating_sub(before);
        // Generous: the reader keeps at most one chunk beyond the ceiling and
        // the heap has a bit of Vec headroom, but 32 MiB is still four orders
        // of magnitude below the 128 MiB an unbounded reader would swallow.
        let ceiling_for_growth = 32 * 1024 * 1024;
        assert!(
            grew < ceiling_for_growth,
            "refused-stream ceiling did not bind: a {REFUSED_BYTES}-byte stream grew the \
             process by {} MiB — the reader is buffering past the ceiling",
            grew / (1024 * 1024)
        );
    }

    #[test]
    fn the_deadline_still_bites_even_under_a_ceiling() {
        let mut command = std::process::Command::new("sh");
        // A cooperative sleeper: emits nothing, so no ceiling ever triggers;
        // the deadline is what must return.
        command.args(["-c", "sleep 5"]);

        let result = output_in_process_tree_with_timeout_and_limit(
            &mut command,
            Duration::from_millis(200),
            1024,
            1024,
        )
        .expect("bounded run failed");

        assert!(
            matches!(result, TimedOutput::TimedOut),
            "expected TimedOut, got {result:?}"
        );
    }

    #[test]
    fn a_background_descendant_holding_stdout_does_not_hold_the_run() {
        let started = std::time::Instant::now();
        let mut command = std::process::Command::new("sh");
        command.args(["-c", "sleep 1000 & echo done"]);

        let result = output_in_process_tree_with_timeout_and_limit(
            &mut command,
            Duration::from_secs(30),
            1024,
            1024,
        )
        .expect("bounded run failed");

        match result {
            TimedOutput::Completed(output) => {
                assert!(output.status.success(), "child exited non-zero");
                assert_eq!(output.stdout, b"done\n");
            }
            other => panic!("expected Completed, got {other:?}"),
        }
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the run waited {:?} for a background `sleep` that held stdout",
            started.elapsed()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_escaped_descendant_holding_stdout_cannot_extend_the_deadline() {
        let started = std::time::Instant::now();
        let marker_root = tempfile::tempdir().unwrap();
        let marker = marker_root.path().join("escaped-child-ready");
        let mut command = std::process::Command::new("sh");
        // `setsid` leaves the group owned by the tree guard. A short-lived
        // sleeper keeps the pipe open long enough to expose a blocking join,
        // without leaving a long-lived orphan behind after the test. Wait for
        // its marker before the shell exits, so the group kill cannot win the
        // race against `setsid` and turn this into a false Completed result.
        command.env("RG_PROCESS_MARKER", &marker).args([
            "-c",
            "setsid sh -c 'touch \"$RG_PROCESS_MARKER\"; sleep 4' & \
             while [ ! -f \"$RG_PROCESS_MARKER\" ]; do sleep 0.01; done; echo done",
        ]);

        let result = output_in_process_tree_with_timeout_and_limit(
            &mut command,
            Duration::from_millis(200),
            1024,
            1024,
        )
        .expect("bounded run failed");

        assert!(matches!(result, TimedOutput::TimedOut), "{result:?}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "escaped descendant held the caller for {:?}",
            started.elapsed()
        );
    }
}

#[cfg(all(test, unix))]
mod ci_job_output_tests {
    use super::*;

    /// card_e925c7cedd46: a line the job prints is in the live view while the
    /// job is still running, not only in the log it leaves behind.
    #[tokio::test]
    async fn a_line_is_live_before_the_job_ends() {
        let marker = std::env::temp_dir().join(format!(
            "rg-live-log-{}-{}",
            std::process::id(),
            uuid_like()
        ));
        let mut command = tokio::process::Command::new("sh");
        command.args([
            "-c",
            &format!(
                "echo first-line; while [ ! -e '{}' ]; do sleep 0.05; done; echo last-line >&2",
                marker.display()
            ),
        ]);
        let (live, mut receiver) = live_log::LiveOutput::channel();
        let job = tokio::spawn(async move {
            output_ci_job_in_process_tree_live(&mut command, live, log_cut::Uncut::of_secrets(&[]))
                .await
                .expect("job completed")
        });
        let first = tokio::time::timeout(Duration::from_secs(10), receiver.recv())
            .await
            .expect("the first line arrives while the job waits")
            .expect("the live view is open");
        let read = |stream, bytes: &[u8]| live_log::LivePiece::Read {
            stream,
            bytes: bytes.to_vec(),
        };
        assert_eq!(first, read(live_log::Stream::Stdout, b"first-line\n"));
        assert!(!job.is_finished(), "the job is still running");
        std::fs::write(&marker, b"").unwrap();
        let output = job.await.unwrap();
        std::fs::remove_file(&marker).expect("remove the marker");
        let last = receiver.recv().await.expect("the stderr line");
        assert_eq!(last, read(live_log::Stream::Stderr, b"last-line\n"));
        assert!(
            receiver.recv().await.is_none(),
            "the view ends with the job"
        );
        assert_eq!(output.log(), "first-line\n\nlast-line\n");
    }

    fn uuid_like() -> u128 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    }

    #[tokio::test]
    async fn both_streams_are_capped_and_each_cut_is_marked() {
        let mut command = tokio::process::Command::new("sh");
        command.args([
            "-c",
            "head -c 1048584 /dev/zero; head -c 1048584 /dev/zero >&2; exit 7",
        ]);
        let output = output_ci_job_in_process_tree(&mut command)
            .await
            .expect("job completed");
        assert_eq!(output.status.code(), Some(7));
        assert!(output.stdout.truncated());
        assert!(output.stderr.truncated());
        let log = output.log();
        assert!(
            log.contains("bytes of stdout omitted here"),
            "{}",
            log.len()
        );
        assert!(
            log.contains("bytes of stderr omitted here"),
            "{}",
            log.len()
        );
        assert!(log.len() < 8 * 1024 * 1024);
    }

    /// card_857c0d4ab7a6: the capture used to keep only each stream's last
    /// window, so a chatty build lost the lines that said what it was doing;
    /// the error at the end of stdout and on stderr has to survive as well.
    #[tokio::test]
    async fn a_flooded_job_keeps_its_first_lines_and_its_final_error() {
        let mut command = tokio::process::Command::new("sh");
        command.args([
            "-c",
            "printf 'HEAD_LINE\\n'; head -c 5000000 /dev/zero; printf 'STDOUT_LAST\\n'; \
             echo 'fatal: build failed' >&2; exit 3",
        ]);
        let output = output_ci_job_in_process_tree(&mut command)
            .await
            .expect("job completed");
        assert_eq!(output.status.code(), Some(3));
        assert!(output.stdout.truncated());
        assert_eq!(
            output.stderr.bytes().as_deref(),
            Some(&b"fatal: build failed\n"[..])
        );
        let log = output.log();
        let at = |needle: &str| {
            log.find(needle)
                .unwrap_or_else(|| panic!("`{needle}` is missing from the log"))
        };
        assert!(at("HEAD_LINE") < at("bytes of stdout omitted here"));
        assert!(at("bytes of stdout omitted here") < at("STDOUT_LAST"));
        assert!(at("STDOUT_LAST") < at("fatal: build failed"));
        assert!(log.ends_with("fatal: build failed\n"));
    }

    /// W18L-R6: the server masks what this runner sends and finds a secret only
    /// whole, so neither the end of the head nor the start of the tail may have a
    /// part of one, wherever it stands. What a cut costs is no more than that.
    #[test]
    fn neither_side_of_the_cut_exposes_a_split_secret() {
        let secret = log_mask::long_secret(log_mask::MAX_SECRET_BYTES);
        let limit = MAX_JOB_LOG_BYTES / 2;
        let of_the_job = [("SECRET".to_string(), secret.clone())];
        // Where in the secret the head ends, and the tail begins.
        for part in [1, 100, 40_000, secret.len() - 1] {
            let printed = printed::Printed::default();
            printed.job_begins(log_cut::Uncut::of_variables(&of_the_job));
            printed.process_begins(limit);
            let mut output = b"HEAD_START\n".to_vec();
            output.resize(JOB_LOG_HEAD_BYTES - part, b'x');
            output.extend_from_slice(secret.as_bytes());
            output.resize(3 * limit, b'x');
            output.extend_from_slice(secret.as_bytes());
            output.resize(output.len() + limit - JOB_LOG_HEAD_BYTES - part - 12, b'x');
            output.extend_from_slice(b"\nFINAL_ERROR");
            // In small writes, the way a pipe delivers it.
            for chunk in output.chunks(8192) {
                printed.push(live_log::Stream::Stdout, chunk);
            }
            let (stdout, stderr, uncut) = printed.process_ended();
            let log = log_of(&stdout, &stderr, &uncut);
            assert!(log.starts_with("HEAD_START"));
            assert!(log.ends_with("FINAL_ERROR"));
            for (n, _) in secret.bytes().enumerate().step_by(64) {
                let end = secret.len().min(n + 12);
                assert!(!log.contains(&secret[n..end]), "{part}: byte {n} is shown");
            }
            let notice = log.lines().nth(2).unwrap();
            let omitted: usize = notice.split(' ').nth(1).unwrap().parse().unwrap();
            let shown = log.len() - notice.len() - 2;
            assert_eq!(omitted + shown, output.len(), "{notice}");
            assert!(
                omitted < output.len() - limit + 5 * secret.len(),
                "{notice}"
            );
        }
    }

    #[test]
    fn a_stream_inside_its_budget_is_kept_whole() {
        let mut stream = CapturedStream::new(MAX_JOB_LOG_BYTES / 2);
        let whole: Vec<u8> = (0..MAX_JOB_LOG_BYTES / 2)
            .map(|i| (i % 251) as u8)
            .collect();
        for chunk in whole.chunks(8192) {
            stream.push(chunk);
        }
        assert!(!stream.truncated());
        assert_eq!(stream.bytes(), Some(whole));
        stream.push(b"!");
        assert!(stream.truncated());
        assert_eq!(stream.bytes(), None);
    }

    /// Removing the capture ceiling makes this process's VmHWM grow with the
    /// full 500 MiB stream; the 64 MiB allowance covers allocator overhead.
    #[cfg_attr(not(target_os = "linux"), ignore = "requires /proc/self/status")]
    #[tokio::test]
    async fn five_hundred_mib_of_job_output_does_not_become_runner_rss() {
        fn peak_resident_bytes() -> u64 {
            let status = std::fs::read_to_string("/proc/self/status").expect("proc status");
            let line = status
                .lines()
                .find(|line| line.starts_with("VmHWM:"))
                .expect("VmHWM line");
            line.split_whitespace()
                .nth(1)
                .expect("VmHWM value")
                .parse::<u64>()
                .expect("VmHWM number")
                * 1024
        }

        let before = peak_resident_bytes();
        let mut command = tokio::process::Command::new("sh");
        command.args(["-c", "head -c 524288000 /dev/zero; printf FINAL_ERROR"]);
        let output = output_ci_job_in_process_tree(&mut command)
            .await
            .expect("job completed");
        let growth = peak_resident_bytes().saturating_sub(before);
        assert!(
            growth < 64 * 1024 * 1024,
            "500 MiB job output raised runner VmHWM by {} MiB",
            growth / (1024 * 1024)
        );
        assert!(output.status.success());
        assert!(output.stdout.truncated());
        let log = output.log();
        assert!(log.contains("FINAL_ERROR"));
        assert!(log.contains("bytes of stdout omitted here"));
    }
}

#[cfg(all(test, unix))]
mod background_job_tests {
    use super::*;

    /// `./server & cargo test` — the script is done, the server is not.
    #[tokio::test]
    async fn a_background_job_holding_stdout_does_not_hold_the_script() {
        let temp = tempfile::tempdir().unwrap();
        let pid_file = temp.path().join("background.pid");
        let mut command = tokio::process::Command::new("sh");
        command
            .args([
                "-c",
                "sleep 1000 & echo $! > \"$PID_FILE\"; echo done; true",
            ])
            .env("PID_FILE", &pid_file);

        // Below `ORPHANED_PIPE_GRACE`: a run that only gave up on the pipes
        // after the grace, instead of killing their holder, is the defect.
        let output = tokio::time::timeout(
            ORPHANED_PIPE_GRACE - Duration::from_secs(1),
            output_ci_job_in_process_tree(&mut command),
        )
        .await
        .expect("the script finished but the run waited for its background job")
        .expect("run failed");

        assert!(output.status.success(), "script exited non-zero");
        assert_eq!(output.stdout.bytes().as_deref(), Some(&b"done\n"[..]));

        // The background job is part of the tree the run owned, and it must
        // not outlive it either.
        let pid: i32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while process_is_running(pid) {
            assert!(
                std::time::Instant::now() < deadline,
                "background job {pid} survived the run"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// A killed orphan is reaped by whoever adopted it, and a container's
    /// PID 1 may never do that: a zombie still answers signal 0.
    fn process_is_running(pid: i32) -> bool {
        // SAFETY: signal 0 only probes whether the pid exists.
        if unsafe { libc::kill(pid, 0) } != 0 {
            return false;
        }
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            // The state follows the parenthesised command name.
            Ok(stat) => stat
                .rsplit_once(')')
                .and_then(|(_, rest)| rest.split_whitespace().next())
                .is_some_and(|state| state != "Z" && state != "X"),
            Err(_) => !std::path::Path::new("/proc/self/stat").exists(),
        }
    }

    #[tokio::test]
    async fn output_written_before_exit_is_kept() {
        let mut command = tokio::process::Command::new("sh");
        command.args([
            "-c",
            "head -c 200000 /dev/zero | tr '\\0' 'a'; echo err 1>&2; exit 3",
        ]);

        let output = output_ci_job_in_process_tree(&mut command).await.unwrap();

        assert_eq!(output.status.code(), Some(3));
        assert_eq!(
            output.stdout.bytes().map(|bytes| bytes.len()),
            Some(200_000)
        );
        assert_eq!(output.stderr.bytes().as_deref(), Some(&b"err\n"[..]));
    }
}

#[cfg(unix)]
mod platform {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::process::CommandExt as _;

    /// Leave `file` open in the process `command` starts. Everything else this
    /// process has open is closed there, as the standard library opens it.
    ///
    /// The flag is cleared in the child alone, between `fork` and `exec`: in
    /// this process every other child started meanwhile would inherit it.
    pub(super) fn keep_open_in_child(
        command: &mut std::process::Command,
        file: std::sync::Arc<std::fs::File>,
    ) {
        let keep = move || {
            let descriptor = file.as_raw_fd();
            // SAFETY: `fcntl` on a descriptor `file` keeps open, with no memory
            // passed either way.
            let flags = unsafe { libc::fcntl(descriptor, libc::F_GETFD) };
            // SAFETY: as above.
            let kept = flags != -1
                && unsafe { libc::fcntl(descriptor, libc::F_SETFD, flags & !libc::FD_CLOEXEC) }
                    != -1;
            if kept {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        };
        // SAFETY: between `fork` and `exec` the closure only calls `fcntl`,
        // which is async-signal-safe, and reads `errno`; it neither allocates
        // nor takes a lock.
        unsafe {
            command.pre_exec(keep);
        }
    }

    pub(super) struct ProcessTree {
        pgid: i32,
    }

    pub(super) fn spawn_async(
        command: &mut tokio::process::Command,
    ) -> std::io::Result<(tokio::process::Child, ProcessTree)> {
        // `0` means "make the child the leader of a new process group". This is
        // done in the child before exec, so there is no fork-before-ownership
        // race for a fast shell script.
        command.process_group(0);
        let child = command.spawn()?;
        let pid = child
            .id()
            .ok_or_else(|| std::io::Error::other("spawned process has no pid"))?;
        Ok((child, ProcessTree::from_pid(pid)?))
    }

    pub(super) fn spawn_sync(
        command: &mut std::process::Command,
    ) -> std::io::Result<(std::process::Child, ProcessTree)> {
        command.process_group(0);
        let child = command.spawn()?;
        let tree = ProcessTree::from_pid(child.id())?;
        Ok((child, tree))
    }

    /// Whether `status` is what dropping a [`ProcessTree`] leaves behind.
    pub(super) fn may_have_been_killed(status: &std::process::ExitStatus) -> bool {
        use std::os::unix::process::ExitStatusExt as _;
        status.signal() == Some(libc::SIGKILL)
    }

    impl ProcessTree {
        fn from_pid(pid: u32) -> std::io::Result<Self> {
            let pgid = i32::try_from(pid)
                .map_err(|_| std::io::Error::other("spawned process pid does not fit i32"))?;
            Ok(Self { pgid })
        }

        /// Ask every process of the tree to end, and say whether they were told.
        /// Dropping the tree is what makes sure of it.
        pub(super) fn ask_to_end(&self) -> bool {
            // SAFETY: as in `drop`.
            unsafe { libc::kill(-self.pgid, libc::SIGTERM) == 0 }
        }
    }

    impl Drop for ProcessTree {
        fn drop(&mut self) {
            // A negative pid addresses the whole process group. SIGKILL is
            // intentional: this guard runs after the job's execution boundary,
            // including timeout cancellation, where waiting for arbitrary
            // user-provided traps would let the job exceed its deadline again.
            //
            // SAFETY: `self.pgid` came from the successfully spawned child and
            // is positive; negating it targets only that child's new group.
            let result = unsafe { libc::kill(-self.pgid, libc::SIGKILL) };
            if result == -1 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::ESRCH) {
                    tracing::warn!(
                        process_group_id = self.pgid,
                        %error,
                        "failed to terminate child process group"
                    );
                }
            }
        }
    }
}

#[cfg(windows)]
mod platform {
    use std::mem::size_of;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
    use std::os::windows::process::CommandExt as _;

    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::System::Threading::{
        OpenThread, ResumeThread, CREATE_SUSPENDED, THREAD_SUSPEND_RESUME,
    };

    pub(super) struct ProcessTree {
        job: OwnedHandle,
    }

    /// Closing a job leaves no mark on the exit code that would tell it from the
    /// process's own.
    pub(super) fn may_have_been_killed(_status: &std::process::ExitStatus) -> bool {
        true
    }

    impl ProcessTree {
        fn new() -> std::io::Result<Self> {
            // SAFETY: null security/name pointers request the documented default
            // unnamed job object. A non-null handle is exclusively owned below.
            let raw_job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if raw_job.is_null() {
                return Err(std::io::Error::last_os_error());
            }
            // SAFETY: `raw_job` is a fresh owned Win32 handle and is converted
            // exactly once; `OwnedHandle` closes it on every exit path.
            let job = unsafe { OwnedHandle::from_raw_handle(raw_job.cast()) };
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            // SAFETY: the buffer is a live value of the information class's
            // documented type and the byte count matches it exactly.
            let configured = unsafe {
                SetInformationJobObject(
                    job.as_raw_handle().cast(),
                    JobObjectExtendedLimitInformation,
                    (&raw const limits).cast(),
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            if configured == 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(Self { job })
        }

        /// There is no asking without a console: dropping the tree ends it.
        pub(super) fn ask_to_end(&self) -> bool {
            false
        }

        fn assign_async(&self, child: &tokio::process::Child) -> std::io::Result<()> {
            let process = child
                .raw_handle()
                .ok_or_else(|| std::io::Error::other("spawned process has no live handle"))?;
            self.assign_handle(process)
        }

        fn assign_sync(&self, child: &std::process::Child) -> std::io::Result<()> {
            self.assign_handle(child.as_raw_handle())
        }

        fn assign_handle(&self, process: RawHandle) -> std::io::Result<()> {
            // SAFETY: both handles are live for this call. The child was created
            // suspended, so it cannot fork before assignment succeeds.
            let assigned = unsafe {
                AssignProcessToJobObject(self.job.as_raw_handle().cast(), process.cast())
            };
            if assigned == 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        }
    }

    /// The job object kills the children with this process.
    pub(super) fn keep_open_in_child(
        _command: &mut std::process::Command,
        _file: std::sync::Arc<std::fs::File>,
    ) {
    }

    pub(super) fn spawn_async(
        command: &mut tokio::process::Command,
    ) -> std::io::Result<(tokio::process::Child, ProcessTree)> {
        let tree = ProcessTree::new()?;
        // Assignment after a normally-running CreateProcess has a real race: a
        // short PowerShell command can start a child before the parent reaches
        // `AssignProcessToJobObject`. Start suspended, assign, then resume its
        // only thread so ownership exists before user code runs.
        command.creation_flags(CREATE_SUSPENDED);
        let child = command.spawn()?;
        tree.assign_async(&child)?;
        let pid = child
            .id()
            .ok_or_else(|| std::io::Error::other("spawned process has no pid"))?;
        resume_initial_thread(pid)?;
        Ok((child, tree))
    }

    pub(super) fn spawn_sync(
        command: &mut std::process::Command,
    ) -> std::io::Result<(std::process::Child, ProcessTree)> {
        let tree = ProcessTree::new()?;
        command.creation_flags(CREATE_SUSPENDED);
        let mut child = command.spawn()?;
        if let Err(error) = tree.assign_sync(&child) {
            drop(child.kill());
            drop(child.wait());
            return Err(error);
        }
        if let Err(error) = resume_initial_thread(child.id()) {
            drop(tree);
            drop(child.wait());
            return Err(error);
        }
        Ok((child, tree))
    }

    fn resume_initial_thread(pid: u32) -> std::io::Result<()> {
        // SAFETY: the snapshot handle is checked before being wrapped and every
        // THREADENTRY32 call receives the documented initialized byte size.
        let raw_snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if raw_snapshot == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `raw_snapshot` is a fresh owned handle and is converted once.
        let snapshot = unsafe { OwnedHandle::from_raw_handle(raw_snapshot.cast()) };
        let mut entry = THREADENTRY32 {
            dwSize: size_of::<THREADENTRY32>() as u32,
            ..THREADENTRY32::default()
        };
        // SAFETY: `snapshot` and `entry` stay live for the enumeration.
        let mut found = unsafe { Thread32First(snapshot.as_raw_handle().cast(), &mut entry) } != 0;
        while found {
            if entry.th32OwnerProcessID == pid {
                // SAFETY: the thread id came from the live system snapshot. The
                // returned handle, when non-null, is owned by this scope.
                let raw_thread =
                    unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) };
                if raw_thread.is_null() {
                    return Err(std::io::Error::last_os_error());
                }
                // SAFETY: `raw_thread` is a fresh owned handle and is converted once.
                let thread = unsafe { OwnedHandle::from_raw_handle(raw_thread.cast()) };
                // SAFETY: this is the initial thread of the process we created
                // with CREATE_SUSPENDED, and its handle grants suspend/resume.
                if unsafe { ResumeThread(thread.as_raw_handle().cast()) } == u32::MAX {
                    return Err(std::io::Error::last_os_error());
                }
                return Ok(());
            }
            // SAFETY: same live snapshot and initialized entry as Thread32First.
            found = unsafe { Thread32Next(snapshot.as_raw_handle().cast(), &mut entry) } != 0;
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("cannot find initial thread for suspended process {pid}"),
        ))
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
    };

    fn process_is_alive(pid: u32) -> bool {
        // SAFETY: querying a process by id does not transfer any borrowed state;
        // a non-null result is an owned handle wrapped immediately below.
        let raw = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
        if raw.is_null() {
            return false;
        }
        // SAFETY: `raw` is a fresh owned handle and is converted exactly once.
        let process = unsafe { OwnedHandle::from_raw_handle(raw.cast()) };
        // WAIT_TIMEOUT means the process handle is not signaled and is still live.
        (unsafe { WaitForSingleObject(process.as_raw_handle().cast(), 0) })
            == windows_sys::Win32::Foundation::WAIT_TIMEOUT
    }

    fn assert_process_stops(pid: u32) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while process_is_alive(pid) {
            assert!(
                std::time::Instant::now() < deadline,
                "process {pid} survived Job Object close"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    #[tokio::test]
    async fn dropping_execution_kills_a_powershell_descendant() {
        let temp = tempfile::tempdir().unwrap();
        let pid_file = temp.path().join("processes.pid");
        let mut command = tokio::process::Command::new("powershell.exe");
        command
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "$child = Start-Process powershell.exe -ArgumentList \
                 '-NoProfile','-NonInteractive','-Command','Start-Sleep -Seconds 30' \
                 -PassThru; Set-Content -LiteralPath $env:RG_PROCESS_PID_FILE \
                 -Value \"$PID`n$($child.Id)\"; Wait-Process -Id $child.Id",
            ])
            .env("RG_PROCESS_PID_FILE", &pid_file);

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            output_ci_job_in_process_tree(&mut command),
        )
        .await;
        assert!(
            result.is_err(),
            "fixture unexpectedly finished before timeout"
        );

        let pids: Vec<u32> = std::fs::read_to_string(&pid_file)
            .unwrap_or_else(|error| panic!("PowerShell did not record its process tree: {error}"))
            .lines()
            .map(|line| line.trim().parse().unwrap())
            .collect();
        assert_eq!(pids.len(), 2);
        for pid in pids {
            assert_process_stops(pid);
        }
    }

    #[test]
    fn blocking_timeout_kills_a_powershell_descendant() {
        let temp = tempfile::tempdir().unwrap();
        let pid_file = temp.path().join("blocking-processes.pid");
        let mut command = std::process::Command::new("powershell.exe");
        command
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "$child = Start-Process powershell.exe -ArgumentList \
                 '-NoProfile','-NonInteractive','-Command','Start-Sleep -Seconds 30' \
                 -PassThru; Set-Content -LiteralPath $env:RG_PROCESS_PID_FILE \
                 -Value \"$PID`n$($child.Id)\"; Wait-Process -Id $child.Id",
            ])
            .env("RG_PROCESS_PID_FILE", &pid_file);

        // No ceiling: what this test is about is the deadline tearing the tree
        // down, and a limit reached first would end the run for the other
        // reason. `bounded_tests` owns the ceilings.
        let result = output_in_process_tree_with_timeout_and_limit(
            &mut command,
            std::time::Duration::from_secs(2),
            u64::MAX,
            u64::MAX,
        )
        .unwrap();
        assert!(matches!(result, TimedOutput::TimedOut));

        let pids: Vec<u32> = std::fs::read_to_string(&pid_file)
            .unwrap_or_else(|error| panic!("PowerShell did not record its process tree: {error}"))
            .lines()
            .map(|line| line.trim().parse().unwrap())
            .collect();
        assert_eq!(pids.len(), 2);
        for pid in pids {
            assert_process_stops(pid);
        }
    }
}

#[cfg(all(test, unix))]
mod disk_budget_tests {
    use super::*;

    /// A command that writes a fresh 256 KiB file into `destination` per
    /// iteration until it is killed. Each iteration names its own file — one
    /// file overwritten in place would never cross any ceiling.
    fn filling_command(destination: &std::path::Path) -> std::process::Command {
        let script = format!(
            "mkdir -p '{dest}'; i=0; while :; do i=$((i + 1)); \
             dd if=/dev/zero of='{dest}'/blob-$i bs=65536 count=4 2>/dev/null; done",
            dest = destination.display()
        );
        let mut command = std::process::Command::new("sh");
        command.args(["-c", &script]);
        command
    }

    #[test]
    fn a_writing_tree_is_killed_once_its_directory_passes_the_budget() {
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("clone");
        let budget = DiskBudget::new(&destination, 1024 * 1024);

        let started = std::time::Instant::now();
        let result = output_in_process_tree_with_timeout_limit_and_disk_budget(
            &mut filling_command(&destination),
            Duration::from_secs(60),
            65_536,
            65_536,
            Some(&budget),
            None,
        )
        .unwrap();

        match result {
            TimedOutput::DiskBudgetExceeded {
                path,
                bytes,
                limit_bytes,
            } => {
                assert_eq!(path, destination);
                assert_eq!(limit_bytes, 1024 * 1024);
                assert!(bytes > limit_bytes, "killed below the ceiling: {bytes}");
            }
            other => panic!("expected DiskBudgetExceeded, got {other:?}"),
        }
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "the budget, not the 60-second deadline, must end the run"
        );

        // Killed means stopped: nothing grows the directory once the refusal
        // is back, which is what lets the caller remove it.
        let after_kill = budget.measure().unwrap();
        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!(
            budget.measure().unwrap(),
            after_kill,
            "the tree kept writing"
        );
    }

    #[test]
    fn a_tree_that_stays_under_its_budget_completes_normally() {
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("small");
        let mut command = std::process::Command::new("sh");
        command.args([
            "-c",
            &format!(
                "mkdir -p '{dest}' && sleep 1.5 && head -c 4096 /dev/zero > '{dest}/blob' && echo done",
                dest = destination.display()
            ),
        ]);

        let result = output_in_process_tree_with_timeout_limit_and_disk_budget(
            &mut command,
            Duration::from_secs(30),
            65_536,
            65_536,
            Some(&DiskBudget::new(&destination, 1024 * 1024)),
            None,
        )
        .unwrap();

        match result {
            TimedOutput::Completed(output) => {
                assert!(output.status.success());
                assert_eq!(output.stdout, b"done\n");
            }
            other => panic!("expected Completed, got {other:?}"),
        }
    }

    /// Faster than the poll: the run writes 2 MiB and exits well inside the
    /// first second, so only the measure after it exits can see the overrun.
    #[test]
    fn a_run_that_finishes_between_two_polls_is_still_held_to_the_budget() {
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("fast");
        let mut command = std::process::Command::new("sh");
        command.args([
            "-c",
            &format!(
                "mkdir -p '{dest}' && head -c 2097152 /dev/zero > '{dest}/blob'",
                dest = destination.display()
            ),
        ]);

        let result = output_in_process_tree_with_timeout_limit_and_disk_budget(
            &mut command,
            Duration::from_secs(30),
            65_536,
            65_536,
            Some(&DiskBudget::new(&destination, 1024 * 1024)),
            None,
        )
        .unwrap();

        assert!(
            matches!(
                result,
                TimedOutput::DiskBudgetExceeded {
                    bytes: 2_097_152,
                    ..
                }
            ),
            "{result:?}"
        );
    }

    #[test]
    fn the_deadline_still_ends_a_slow_tree_under_a_budget() {
        let dir = tempfile::tempdir().unwrap();
        let mut command = std::process::Command::new("sh");
        command.args(["-c", "sleep 30"]);

        let started = std::time::Instant::now();
        let result = output_in_process_tree_with_timeout_limit_and_disk_budget(
            &mut command,
            Duration::from_millis(2500),
            65_536,
            65_536,
            Some(&DiskBudget::new(dir.path().join("never"), 1024)),
            None,
        )
        .unwrap();

        assert!(matches!(result, TimedOutput::TimedOut), "{result:?}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn the_measure_counts_nested_files_and_skips_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("tree");
        std::fs::create_dir_all(root.join("objects/pack")).unwrap();
        std::fs::write(root.join("HEAD"), [0u8; 100]).unwrap();
        std::fs::write(root.join("objects/pack/a.pack"), [0u8; 4000]).unwrap();
        let outside = dir.path().join("outside");
        std::fs::write(&outside, [0u8; 50_000]).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        std::os::unix::fs::symlink(dir.path(), root.join("dirlink")).unwrap();

        assert_eq!(directory_size(&root), Some(4100));
        assert_eq!(
            directory_size(&dir.path().join("absent")),
            Some(0),
            "a destination git has not created yet is empty"
        );
    }
}
