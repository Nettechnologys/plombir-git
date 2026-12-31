//! Unified gateway for all `git` CLI invocations.
//!
//! Replaces ad-hoc `Command::new("git")` calls across the codebase with a
//! single entry point that provides:
//!
//! - **Version check** — validates `git --version` at construction time
//! - **Timeout** — all synchronous calls enforce a configurable deadline
//! - **Structured errors** — `GitCliError` distinguishes I/O, non-zero exit,
//!   timeout, and missing git
//! - **Tracing** — every invocation is wrapped in a `tracing::span`
//! - **Convenience** — automatic `-C <repo_path>` when a repo path is given
//! - **Async pipe support** — `spawn()` for pack-objects / index-pack streaming
//! - **Host configuration** — every child, on both paths, starts from the
//!   disarmed environment described at `DISARMED_ENV`

use std::ffi::{OsStr, OsString};
use std::io::{Seek, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{bail, Context, Result};

// ── Errors ──────────────────────────────────────────────────────

/// Categorized error from a git CLI invocation.
#[derive(Debug, thiserror::Error)]
pub enum GitCliError {
    #[error("git not found or not executable: {0}")]
    NotFound(String),

    /// The installed git is below [`MIN_GIT_VERSION`]. Refused at construction
    /// rather than tolerated, because the missing feature is the DNS pin on
    /// outbound clones — see the constant for why that is a security boundary.
    #[error(
        "git {found} is too old: Plombir Git needs git {minimum} or newer. Outbound clones \
         (imports, mirror sync) pin the remote's checked address with `http.curloptResolve`, \
         which git before 2.38 silently ignores — the clone would resolve the host itself, \
         bypassing the SSRF guard with the stored credential attached"
    )]
    UnsupportedVersion { found: String, minimum: String },

    /// `git --version` printed something no known git prints. Refused for the
    /// same reason as [`Self::UnsupportedVersion`]: a version that cannot be
    /// read cannot be shown to satisfy the floor.
    #[error(
        "could not read a version out of `git --version` output {output:?}; \
         Plombir Git needs git {minimum} or newer"
    )]
    UnrecognizedVersion { output: String, minimum: String },

    #[error("git command timed out after {timeout:?}: {command}")]
    Timeout { command: String, timeout: Duration },

    /// A transfer with a remote stopped moving ([`GitTimeouts::transfer_idle`]).
    #[error(
        "the remote sent and took nothing for {idle:?}, and the transfer was stopped: {command}"
    )]
    WentQuiet { command: String, idle: Duration },

    /// Whoever asked for a transfer waits for it no more: the import was
    /// cancelled, or the server is stopping.
    #[error("nobody waits for this transfer any more, and it was stopped: {command}")]
    Abandoned { command: String },

    /// The command wrote past the disk budget its caller attached, and its
    /// process tree was killed. `bytes` is what the directory held when the
    /// poll saw the overrun.
    #[error(
        "git command wrote {bytes} bytes under {path}, past its {limit_bytes}-byte disk budget, \
         and was stopped: {command}",
        path = path.display()
    )]
    DiskBudgetExceeded {
        command: String,
        path: std::path::PathBuf,
        bytes: u64,
        limit_bytes: u64,
    },

    #[error("git command failed (exit {exit_code}): {command}")]
    Failed { command: String, exit_code: String },

    /// The child wrote past a caller-declared ceiling and was cut off before
    /// the run could hand that memory back. Reported as `InvalidRequest` by
    /// design: the size of what `git` was asked to print is a property of the
    /// repository, which is chosen by whoever can push.
    #[error(
        "git command produced too much output ({stream} passed the {limit_bytes}-byte limit \
         at {bytes_read} bytes): {command}"
    )]
    OutputTooLarge {
        command: String,
        stream: rg_process::LimitedStream,
        limit_bytes: u64,
        bytes_read: u64,
    },

    /// The sink of [`GitCommandGateway::run_into`] had enough, and git was
    /// stopped for that. It is an answer there and leaves this module nowhere.
    #[error("git command was stopped by the reader of its output: {command}")]
    StoppedByReader { command: String },

    #[error("I/O error running git: {0}")]
    Io(#[from] std::io::Error),
}

// ── Version floor ───────────────────────────────────────────────

/// The oldest git this workspace runs against, as `(major, minor, patch)`.
///
/// 2.38 is the release that added `http.curloptResolve`. Outbound clones of a
/// user-selected remote — imports and mirror sync, through
/// `OutboundGitInvocation::lock_http_destination` in `credentials.rs` — pin
/// the DNS answer the SSRF guard checked by passing it through that key, and
/// git treats an `http.*` key it does not know as a no-op: an older binary
/// resolves the name itself at connect time, after the guard looked, with the
/// stored credential attached as Basic auth. That is the DNS rebinding the
/// guard exists to stop, so the floor is a security boundary rather than a
/// convenience, and every constructor refuses a git below it instead of
/// letting the server come up and clone through an unpinned resolver.
pub const MIN_GIT_VERSION: (u64, u64, u64) = (2, 38, 0);

/// Render a `(major, minor, patch)` triple the way git prints one.
fn format_version((major, minor, patch): (u64, u64, u64)) -> String {
    format!("{major}.{minor}.{patch}")
}

/// The leading run of ASCII digits of one dotted component, if there is one.
///
/// `0-rc1` reads as 0 and `windows` as nothing: suffixes carry no ordering
/// this floor cares about.
fn leading_number(part: &str) -> Option<u64> {
    let end = part
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(part.len());
    if end == 0 {
        return None;
    }
    part[..end].parse().ok()
}

/// Parse the `(major, minor, patch)` out of `git --version` output.
///
/// Accepts the shapes real binaries print — `git version 2.39.2`,
/// `git version 2.45.0.windows.1`, `git version 2.50.0-rc1`,
/// `git version 2.39.5 (Apple Git-154)` — and returns `None` for anything that
/// does not start with `git version` followed by at least `major.minor`. A
/// missing patch component reads as 0.
pub fn parse_git_version(output: &str) -> Option<(u64, u64, u64)> {
    let rest = output.trim_start().strip_prefix("git version")?;
    let token = rest.split_whitespace().next()?;
    let mut parts = token.split('.');
    let major = leading_number(parts.next()?)?;
    let minor = leading_number(parts.next()?)?;
    let patch = parts.next().and_then(leading_number).unwrap_or(0);
    Some((major, minor, patch))
}

/// Check `git --version` output against [`MIN_GIT_VERSION`].
///
/// Returns the parsed version on success so the caller can log it. The error
/// names the version found, the floor and the reason, because the person
/// reading it is an operator deciding whether to upgrade a host package.
pub fn check_git_version(output: &str) -> Result<(u64, u64, u64), GitCliError> {
    let first_line = output.lines().next().unwrap_or_default().trim();
    let version =
        parse_git_version(first_line).ok_or_else(|| GitCliError::UnrecognizedVersion {
            output: first_line.to_string(),
            minimum: format_version(MIN_GIT_VERSION),
        })?;
    if version < MIN_GIT_VERSION {
        return Err(GitCliError::UnsupportedVersion {
            found: format_version(version),
            minimum: format_version(MIN_GIT_VERSION),
        });
    }
    Ok(version)
}

// ── Output ceilings ─────────────────────────────────────────────

/// Default upper bound `run` accepts on captured stdout, in bytes.
///
/// A command written to `run` with no explicit ceiling still gets one — this
/// one — so a caller who never thought about output size cannot silently pay
/// for the size of what git chose to print. 16 MiB matches the largest budget
/// this workspace holds for a single read of committed data
/// (`MAX_TEMPLATE_TOTAL_BYTES`, `MAX_WORKFLOW_TOTAL_BYTES`,
/// `MAX_WIKI_TOTAL_BYTES`), so anything a legitimate reader here holds fits;
/// a call that legitimately needs more must ask for it with
/// [`GitCommandGateway::run_bounded`], and the ceiling becomes visible.
pub const DEFAULT_STDOUT_LIMIT_BYTES: u64 = 16 * 1024 * 1024;

/// Default upper bound on captured stderr, in bytes.
///
/// `stderr` funnels into the text of an error message rather than into any
/// reader's parsing loop, so its ceiling is separate — a legitimate git error
/// message never approaches this size, and a stream that does is the same
/// class of pathology as an oversized `stdout`.
pub const DEFAULT_STDERR_LIMIT_BYTES: u64 = 1024 * 1024;

/// Everything `run_inner` bounds besides time: the two captured pipes, and —
/// for a command that fills a directory with content somebody else chose —
/// the bytes it may write there. A `stdout_sink` takes the output instead.
/// `input` is what the command reads; without it there is nothing to read.
/// A `transfer` moves objects between here and a remote, and is given the time
/// of one instead of the time of a command. For anything else `timeout` stands in
/// for that of the gateway.
struct Capture<'a> {
    input: Option<std::fs::File>,
    timeout: Option<Duration>,
    stdout_limit_bytes: u64,
    stderr_limit_bytes: u64,
    disk_budget: Option<&'a rg_process::DiskBudget>,
    stdout_sink: Option<rg_process::StdoutSink>,
    transfer: bool,
    /// Somebody else's answer, not worth waiting for once nobody here does.
    asks_a_remote: bool,
    /// Set once nobody waits for the answer any more.
    stop: Option<&'a AtomicBool>,
}

impl Capture<'_> {
    const DEFAULT: Capture<'static> = Capture {
        input: None,
        timeout: None,
        stdout_limit_bytes: DEFAULT_STDOUT_LIMIT_BYTES,
        stderr_limit_bytes: DEFAULT_STDERR_LIMIT_BYTES,
        disk_budget: None,
        stdout_sink: None,
        transfer: false,
        asks_a_remote: false,
        stop: None,
    };
}

/// What git is to read, as a file rather than a pipe: git may answer before it
/// has read all of it, and then somebody would have to write and read at the same
/// time.
fn input_file(input: &[u8]) -> Result<std::fs::File> {
    let mut file = tempfile::tempfile().context("failed to create the input of git")?;
    file.write_all(input)
        .and_then(|()| file.rewind())
        .context("failed to write the input of git")?;
    Ok(file)
}

// ── Output ──────────────────────────────────────────────────────

/// Wrapper around `std::process::Output` with extra helpers.
#[derive(Debug)]
pub struct GitOutput {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub status: std::process::ExitStatus,
    pub command: String,
}

impl GitOutput {
    /// Check if the command exited successfully.
    pub fn success(&self) -> bool {
        self.status.success()
    }

    /// Get stdout as a string lossily.
    pub fn stdout_str(&self) -> String {
        String::from_utf8_lossy(&self.stdout).to_string()
    }

    /// Get stderr as a string lossily.
    pub fn stderr_str(&self) -> String {
        String::from_utf8_lossy(&self.stderr).to_string()
    }

    /// Ensure success; return `Err` with stderr if the command failed.
    pub fn ensure_success(&self) -> Result<()> {
        if self.status.success() {
            Ok(())
        } else {
            bail!(
                "git {} failed ({}): {}",
                self.command,
                how_it_ended(self.status),
                self.stderr_str().trim()
            )
        }
    }
}

/// How a git ended, for a message: its exit code, or the signal that stopped it.
pub fn how_it_ended(status: std::process::ExitStatus) -> String {
    match status.code() {
        Some(code) => code.to_string(),
        None => status.to_string(),
    }
}

// ── Host configuration ──────────────────────────────────────────

/// A path which cannot contain user configuration or credential files.
///
/// `/dev/null` is stable, root-owned, and makes every attempted child path fail
/// closed with `ENOTDIR`, which a real empty directory under `/tmp` would not.
const DISARMED_HOME: &str = "/dev/null";

/// The environment every `git` this gateway starts is given, before anything a
/// caller adds on top.
///
/// This is the gateway's own answer to "whose configuration is this?", and it is
/// applied on **both** paths — [`GitCommandGateway::run`] and
/// [`GitCommandGateway::spawn_async`] — rather than when a call site remembers
/// to ask for it. A policy a caller has to opt into is a policy the next call
/// site added beside it does not have.
///
/// Without it every invocation reads `/etc/gitconfig` and the `~/.gitconfig` of
/// whichever account the server process happens to run under, and the host
/// decides what this instance does with somebody else's repository:
/// `transfer.fsckObjects` decides which pushes it accepts, `pack.window` and
/// `pack.threads` decide what `pack-objects` streams, `core.autocrlf` and
/// `tar.umask` decide the bytes — and therefore the checksum — of a release
/// tarball, `core.hooksPath` runs the operator's scripts inside a server-side
/// replay, and `url.<base>.insteadOf` rewrites a remote *after* the SSRF guard
/// has already approved the URL. Two instances configured differently answer
/// the same request differently, and neither of them says so.
///
/// What this deliberately does **not** state is which values git should use:
/// that is a policy question, it differs between a repository Plombir Git owns
/// and a remote the user named, and it lives in [`crate::invocation`] and
/// [`crate::credentials`] respectively. The gateway only takes the decision
/// away from the machine.
const DISARMED_ENV: &[(&str, &str)] = &[
    // `~/.netrc`, `~/.ssh`, `~/.config/git/*` — everything git reaches through
    // a home directory rather than through a configuration variable.
    ("HOME", DISARMED_HOME),
    ("XDG_CONFIG_HOME", DISARMED_HOME),
    // GPG has a separate home lookup. A Git child verifying a commit must
    // never discover the server account's personal keyring by inheritance.
    ("GNUPGHOME", DISARMED_HOME),
    // `/etc/gitconfig` and `~/.gitconfig`, which is where the settings above are
    // actually written.
    ("GIT_CONFIG_NOSYSTEM", "1"),
    ("GIT_CONFIG_GLOBAL", DISARMED_HOME),
    // The words of git are read for what they say: a full disk, a limit. They are
    // English then; `LANGUAGE` could ask for another one. Every system has this locale,
    // where a shell that git starts would complain of a missing `C.UTF-8` in the
    // middle of what git says. Names and messages are bytes to git, whatever it is.
    ("LC_ALL", "C"),
    ("LANGUAGE", ""),
    // Nothing the server runs has a terminal behind it, so a prompt is a hang
    // until the timeout rather than a question.
    ("GIT_TERMINAL_PROMPT", "0"),
    // A `refs/replace/<X>` makes every read of `X` return another object. The
    // server reads a commit to decide whether it may land — its signature, the
    // paths it changes against LFS locks — and the branch receives `X` itself,
    // so a replacement in the repository would answer those checks for a
    // commit that is not the one being admitted (card_03ed757463d4). The
    // in-process half is `crate::repository::open`.
    ("GIT_NO_REPLACE_OBJECTS", "1"),
];

/// No `git` child of this server deletes an unreachable object.
///
/// The head of a pull request is on no ref of ours once its branch is deleted
/// or force-pushed, and git's own answer to such a commit is to delete it two
/// weeks later. Stated for every command rather than on the scheduled `gc`
/// alone, because that is not the only one that collects: `fetch`, `commit`,
/// `merge` and `rebase` each end in `git maintenance run --auto`, which prunes
/// with the same expiry. A command line outranks the repository's own
/// configuration, and git hands it on to the processes it starts.
///
/// The objects go to a cruft pack, not to loose files: git before 2.41 would
/// otherwise unpack every one of them on each pass.
///
/// Nor does any of those commands start that maintenance. It goes on behind the
/// command with the files it was given, and with them the locks of an operation
/// that is over; told not to (`gc.autoDetach=false`), it makes whoever asked for
/// the command wait for a whole `gc`. The server collects by itself, after a push
/// and once a day ([`crate::maintenance`]), and asks for `gc` by name.
const RETENTION_SETTINGS: &[&str] = &[
    "gc.pruneExpire=never",
    "gc.cruftPacks=true",
    "maintenance.auto=false",
];

/// Whether an inherited variable can steer git's configuration or redirect the
/// operation.
///
/// Handled as a namespace rather than a frozen list: besides the obvious
/// `GIT_DIR` / `GIT_WORK_TREE` / `GIT_INDEX_FILE` redirections it covers the
/// indexed `GIT_CONFIG_KEY_<n>` injection — which `GIT_CONFIG_NOSYSTEM` does
/// *not* suppress, so this is a second mechanism and not a duplicate of the
/// explicit values above — as well as `GIT_TEMPLATE_DIR` and the editor and
/// pager variables a replay would otherwise be able to execute.
fn is_host_git_env(key: &OsStr) -> bool {
    key.to_str()
        .is_some_and(|key| key.to_ascii_uppercase().starts_with("GIT_"))
}

/// The environment side of a `git` invocation, for the two builder types this
/// gateway spawns children with.
///
/// Both paths disarm through one function rather than through two similar
/// blocks: a mutation that drops the call is what the guards in this file look
/// for, and there is no third spelling for it to hide behind.
trait GitChildEnvironment {
    fn unset(&mut self, key: &OsStr);
    fn set(&mut self, key: &str, value: &str);
    fn working_directory(&mut self, dir: &Path);
}

impl GitChildEnvironment for Command {
    fn unset(&mut self, key: &OsStr) {
        self.env_remove(key);
    }

    fn set(&mut self, key: &str, value: &str) {
        self.env(key, value);
    }

    fn working_directory(&mut self, dir: &Path) {
        self.current_dir(dir);
    }
}

impl GitChildEnvironment for tokio::process::Command {
    fn unset(&mut self, key: &OsStr) {
        self.env_remove(key);
    }

    fn set(&mut self, key: &str, value: &str) {
        self.env(key, value);
    }

    fn working_directory(&mut self, dir: &Path) {
        self.current_dir(dir);
    }
}

/// A directory that exists on every host and is never a work tree.
const NEUTRAL_WORKING_DIRECTORY: &str = "/";

/// Subcommands that take a path relative to the caller's working directory and
/// do not look for a repository around it: they create one.
const PATH_CREATING_SUBCOMMANDS: &[&str] = &["clone", "init"];

/// The subcommand of a git argument vector, past the global options.
fn git_subcommand<'a>(args: &[&'a str]) -> Option<&'a str> {
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match *arg {
            // Global options whose value is the next argument.
            "-c" | "-C" | "--config-env" | "--exec-path" | "--git-dir" | "--work-tree"
            | "--namespace" => {
                args.next();
            }
            option if option.starts_with('-') => {}
            subcommand => return Some(subcommand),
        }
    }
    None
}

/// Subcommands that read nothing unless they are told to, and that write what
/// they write themselves.
///
/// Not one that leaves the writing to a git of its own. That one reads from a
/// pipe, or may, so it has nothing of the lock, and it can go on when the other is
/// gone: the `receive-pack` of a `push`, the `index-pack` of a `fetch`, the
/// `pack-objects` of a `repack` or `gc`, the `reset` of a `worktree add`.
const SUBCOMMANDS_THAT_KEEP_THEIR_INPUT: &[&str] = &[
    "add",
    "cat-file",
    "commit",
    "diff",
    "for-each-ref",
    "merge-base",
    "merge-tree",
    "reset",
    "rev-list",
    "rev-parse",
    "rm",
    "update-ref",
];

/// Whether the lock a `git` child is to hold can be its standard input
/// ([`rg_process::CommandInput::NothingAndKept`]).
fn keeps_its_input(args: &[&str], capture: &Capture<'_>) -> bool {
    match git_subcommand(args) {
        // What a remote says, and how a transfer gets on, is passed on while the
        // other git is still at work.
        _ if capture.asks_a_remote || capture.transfer || args.contains(&"--progress") => false,
        // It copies nothing and checks nothing out, so there is no other git that
        // writes. From an address it would copy after all.
        Some("clone") => {
            args.contains(&"--shared")
                && args.contains(&"--no-checkout")
                && !args.iter().any(|arg| arg.contains("://"))
        }
        Some(name) => SUBCOMMANDS_THAT_KEEP_THEIR_INPUT.contains(&name),
        None => false,
    }
}

/// Take the repository around the server's working directory away from a `git`
/// child that was given none.
///
/// Without `-C`, a command such as `ls-remote` discovers a repository upward
/// from the process's working directory and reads *its* `.git/config`. A server
/// started from a git checkout (`WorkingDirectory=` a source tree, a worktree in
/// a developer's shell) had that checkout's `url.<base>.insteadOf`,
/// `http.proxy` and `core.*` steer an outbound request after the SSRF guard had
/// approved its URL, and a broken `.git` in that directory failed the command
/// outright (`fatal: not a git repository`). The disarmed environment above does
/// not cover it: repository-local configuration is not the system or global
/// file. `GIT_CEILING_DIRECTORIES` does not either — it stops the walk upward
/// but the working directory itself is always examined.
///
/// `clone` and `init` keep the caller's directory: they take a destination path
/// that may be relative to it (the default repository root is), and they make a
/// repository rather than look for one.
fn disarm_enclosing_repository<C: GitChildEnvironment>(
    builder: &mut C,
    args: &[&str],
    repo_path: Option<&Path>,
) {
    if repo_path.is_some() {
        return;
    }
    if git_subcommand(args)
        .is_some_and(|subcommand| PATH_CREATING_SUBCOMMANDS.contains(&subcommand))
    {
        return;
    }
    builder.working_directory(Path::new(NEUTRAL_WORKING_DIRECTORY));
}

/// Take the host's configuration away from a `git` child.
///
/// Removal comes first and the explicit values second, because the two overlap:
/// `GIT_CONFIG_NOSYSTEM` is both a variable the server process may have
/// inherited and one this gateway states, and applying them the other way round
/// would delete the answer it had just written.
///
/// `also_remove` is the extra removal an invocation policy asks for — the
/// transport environment of an outbound remote, say — and it is applied in the
/// same phase for the same reason.
fn disarm_host_configuration<C: GitChildEnvironment>(builder: &mut C, also_remove: &[OsString]) {
    for (key, _) in std::env::vars_os().filter(|(key, _)| is_host_git_env(key)) {
        builder.unset(&key);
    }
    for key in also_remove {
        builder.unset(key);
    }
    for (key, value) in DISARMED_ENV {
        builder.set(key, value);
    }
}

// ── Gateway ─────────────────────────────────────────────────────

/// Unified gateway for git CLI invocations.
///
/// ```ignore
/// let git = GitCommandGateway::new()?;
/// let out = git.run(&["clone", "--bare", url], Some(repo_path))?;
/// out.ensure_success()?;
/// ```
#[derive(Debug, Clone, Default)]
pub struct GitCommandGateway {
    timeouts: GitTimeouts,
}

/// How long the synchronous commands may take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GitTimeouts {
    /// Any command that is not a transfer.
    pub command: Duration,
    /// How long a transfer with a remote may go without moving anything. The
    /// remote may think for a while before it sends the first object.
    pub transfer_idle: Duration,
    /// How long a transfer may take that keeps moving. Below the time after
    /// which the lease of a mirror is taken for abandoned; the server refuses a
    /// configured one that is not.
    pub transfer_total: Duration,
}

impl Default for GitTimeouts {
    fn default() -> Self {
        Self {
            command: Duration::from_secs(120),
            transfer_idle: Duration::from_secs(5 * 60),
            transfer_total: Duration::from_secs(5 * 60 * 60),
        }
    }
}

impl GitCommandGateway {
    /// The limits its commands are held to.
    pub fn timeouts(&self) -> GitTimeouts {
        self.timeouts
    }

    /// Create a new gateway, validating that `git` is available and at least
    /// [`MIN_GIT_VERSION`].
    pub fn new() -> Result<Self> {
        Self::default().verified()
    }

    /// Create a new gateway with a custom timeout.
    pub fn with_timeout(timeout: Duration) -> Result<Self> {
        Self::with_timeouts(GitTimeouts {
            command: timeout,
            ..GitTimeouts::default()
        })
    }

    fn with_timeouts(timeouts: GitTimeouts) -> Result<Self> {
        Self { timeouts }.verified()
    }

    /// Run `git --version` and refuse a git that is missing, broken or below
    /// [`MIN_GIT_VERSION`] (cheap call, once per gateway).
    fn verified(self) -> Result<Self> {
        let output = self.run(&["--version"], None)?;
        output.ensure_success()?;
        let version = check_git_version(&output.stdout_str())?;
        tracing::debug!(
            timeout = ?self.timeouts.command,
            git_version = %format_version(version),
            "GitCommandGateway initialized"
        );
        Ok(self)
    }

    /// Run a git command synchronously and capture its output.
    ///
    /// - `repo_path` — if `Some`, prepends `["-C", repo_path]` to `args`.
    /// - Enforces the configured timeout; kills the child on timeout.
    /// - Stdout / stderr are capped at [`DEFAULT_STDOUT_LIMIT_BYTES`] /
    ///   [`DEFAULT_STDERR_LIMIT_BYTES`]; a run that would grow past either
    ///   fails with [`GitCliError::OutputTooLarge`] rather than reading it
    ///   all. A caller that legitimately needs more calls [`Self::run_bounded`]
    ///   with an explicit ceiling — the size becomes visible in the source.
    /// - Returns `GitOutput` with the captured stdout, stderr, and status.
    pub fn run(&self, args: &[&str], repo_path: Option<&Path>) -> Result<GitOutput> {
        self.run_inner(args, repo_path, None, &[], Capture::DEFAULT)
    }

    /// Run a git command with an explicit stdout ceiling.
    ///
    /// The declared limit is the entire point: any caller reading the output
    /// of a git command whose size scales with a repository's content — a
    /// listing, a blob, an author-set — chooses here how many bytes it is
    /// willing to hold. Beyond it the call returns [`GitCliError::OutputTooLarge`]
    /// naming the stream and the ceiling, and the child sees `EPIPE` on its
    /// next write. Stderr keeps [`DEFAULT_STDERR_LIMIT_BYTES`] — the error
    /// message is not what any caller reads as data.
    pub fn run_bounded(
        &self,
        args: &[&str],
        repo_path: Option<&Path>,
        stdout_limit_bytes: u64,
    ) -> Result<GitOutput> {
        self.run_inner(
            args,
            repo_path,
            None,
            &[],
            Capture {
                stdout_limit_bytes,
                ..Capture::DEFAULT
            },
        )
    }

    /// Run a git command and hand its stdout to `stdout_sink` as it arrives, for
    /// output of any size of which the caller keeps only a part. The answer has
    /// no stdout, and is `None` when git was stopped because the sink broke off.
    /// Git that ended by itself is answered for, even if the sink had enough: a
    /// failure in it is git's own.
    ///
    /// Crate-private like [`Self::run_with_env_removed`]: `invocation` states
    /// the policy it runs under.
    pub(crate) fn run_into(
        &self,
        args: &[&str],
        repo_path: Option<&Path>,
        stdout_sink: rg_process::StdoutSink,
    ) -> Result<Option<GitOutput>> {
        self.run_into_sink(
            args,
            repo_path,
            None,
            Capture {
                stdout_sink: Some(stdout_sink),
                ..Capture::DEFAULT
            },
        )
    }

    /// [`Self::run_into`] with an environment, for a command that reads `input`
    /// and has `timeout` for all of it.
    pub(crate) fn run_with_input_into(
        &self,
        args: &[&str],
        repo_path: Option<&Path>,
        env: &[(&str, &str)],
        input: &[u8],
        timeout: Option<Duration>,
        stdout_sink: rg_process::StdoutSink,
    ) -> Result<Option<GitOutput>> {
        self.run_into_sink(
            args,
            repo_path,
            Some(env),
            Capture {
                input: Some(input_file(input)?),
                timeout,
                stdout_sink: Some(stdout_sink),
                ..Capture::DEFAULT
            },
        )
    }

    fn run_into_sink(
        &self,
        args: &[&str],
        repo_path: Option<&Path>,
        env: Option<&[(&str, &str)]>,
        capture: Capture<'_>,
    ) -> Result<Option<GitOutput>> {
        match self.run_inner(args, repo_path, env, &[], capture) {
            Ok(output) => Ok(Some(output)),
            Err(error)
                if matches!(
                    error.downcast_ref::<GitCliError>(),
                    Some(GitCliError::StoppedByReader { .. })
                ) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// Run a git command with extra environment variables.
    ///
    /// Like [`Self::run`], but additionally sets the provided environment
    /// variables on the spawned process. Used for commands that need git identity
    /// (`GIT_AUTHOR_NAME` / `GIT_COMMITTER_EMAIL` etc.) without polluting the
    /// caller's environment.
    pub fn run_with_env(
        &self,
        args: &[&str],
        repo_path: Option<&Path>,
        env: &[(&str, &str)],
    ) -> Result<GitOutput> {
        self.run_inner(args, repo_path, Some(env), &[], Capture::DEFAULT)
    }

    /// [`Self::run_with_env`] with the stdout ceiling of [`Self::run_bounded`].
    pub fn run_bounded_with_env(
        &self,
        args: &[&str],
        repo_path: Option<&Path>,
        env: &[(&str, &str)],
        stdout_limit_bytes: u64,
    ) -> Result<GitOutput> {
        let capture = Capture {
            stdout_limit_bytes,
            ..Capture::DEFAULT
        };
        self.run_inner(args, repo_path, Some(env), &[], capture)
    }

    /// [`Self::run_with_env`], for a command that reads what it is asked about:
    /// a list of any length, where arguments have a limit.
    pub(crate) fn run_with_input(
        &self,
        args: &[&str],
        repo_path: Option<&Path>,
        env: &[(&str, &str)],
        input: &[u8],
    ) -> Result<GitOutput> {
        self.run_bounded_with_input(
            args,
            repo_path,
            env,
            input,
            DEFAULT_STDOUT_LIMIT_BYTES,
            None,
        )
    }

    /// [`Self::run_with_input`] with an explicit stdout ceiling, as in
    /// [`Self::run_bounded`]. Git is stopped, and the answer is an error, once
    /// `stop` is set.
    pub(crate) fn run_bounded_with_input(
        &self,
        args: &[&str],
        repo_path: Option<&Path>,
        env: &[(&str, &str)],
        input: &[u8],
        stdout_limit_bytes: u64,
        stop: Option<&AtomicBool>,
    ) -> Result<GitOutput> {
        self.run_inner(
            args,
            repo_path,
            Some(env),
            &[],
            Capture {
                input: Some(input_file(input)?),
                stdout_limit_bytes,
                stop,
                ..Capture::DEFAULT
            },
        )
    }

    /// Run with explicit environment overrides after removing selected values
    /// inherited from the server process.
    ///
    /// The git configuration environment is removed from every child anyway
    /// (`DISARMED_ENV`); this widens that removal for a command whose threat
    /// model reaches past git's own variables — the proxy, TLS and ssh-agent
    /// settings an outbound remote would otherwise pick up.
    ///
    /// It is deliberately crate-private: how much further to go is a property
    /// of *what the command is for*, not of the call site, so the decision is
    /// made by one of the two invocation policies this crate exports and by
    /// nothing else. `credentials` states it for a remote the user named;
    /// `invocation` states it for Plombir Git's own repositories.
    pub(crate) fn run_with_env_removed(
        &self,
        args: &[&str],
        repo_path: Option<&Path>,
        env: &[(&str, &str)],
        inherited_env_to_remove: &[OsString],
    ) -> Result<GitOutput> {
        self.run_inner(
            args,
            repo_path,
            Some(env),
            inherited_env_to_remove,
            Capture {
                asks_a_remote: true,
                ..Capture::DEFAULT
            },
        )
    }

    /// [`Self::run_with_env_removed`], killed the moment what it has written
    /// beneath `disk_budget.path` passes `disk_budget.max_bytes`.
    ///
    /// The timeout bounds time, not bytes, and a clone of a repository somebody
    /// else controls can fill the volume well inside it. Crate-private for the
    /// same reason as `run_with_env_removed`: the outbound invocation policy is
    /// what decides a command needs it. The refusal is
    /// [`GitCliError::DiskBudgetExceeded`]; what the command wrote stays where
    /// it is for the caller to keep or remove.
    pub(crate) fn run_with_env_removed_under_disk_budget(
        &self,
        args: &[&str],
        repo_path: Option<&Path>,
        env: &[(&str, &str)],
        inherited_env_to_remove: &[OsString],
        disk_budget: &rg_process::DiskBudget,
    ) -> Result<GitOutput> {
        self.run_inner(
            args,
            repo_path,
            Some(env),
            inherited_env_to_remove,
            Capture {
                disk_budget: Some(disk_budget),
                asks_a_remote: true,
                ..Capture::DEFAULT
            },
        )
    }

    /// A `git fetch` from another repository of this server, which can be as big
    /// as one from a remote and gets the same time. It needs `--progress` as well.
    pub fn run_local_transfer(&self, args: &[&str], repo_path: &Path) -> Result<GitOutput> {
        self.run_transfer_with_env_removed(args, Some(repo_path), &[], &[], None)
    }

    /// [`Self::run_with_env_removed`] for a command that moves objects between
    /// here and a remote: it may take as long as it keeps moving. The command has
    /// to be given `--progress`, which is how that is known.
    pub(crate) fn run_transfer_with_env_removed(
        &self,
        args: &[&str],
        repo_path: Option<&Path>,
        env: &[(&str, &str)],
        inherited_env_to_remove: &[OsString],
        disk_budget: Option<&rg_process::DiskBudget>,
    ) -> Result<GitOutput> {
        anyhow::ensure!(
            args.contains(&"--progress"),
            "a transfer that does not say how it gets on would be stopped as a silent one: {args:?}"
        );
        self.run_inner(
            args,
            repo_path,
            Some(env),
            inherited_env_to_remove,
            Capture {
                disk_budget,
                transfer: true,
                ..Capture::DEFAULT
            },
        )
    }

    /// Core implementation shared by the synchronous invocation variants.
    fn run_inner(
        &self,
        args: &[&str],
        repo_path: Option<&Path>,
        env: Option<&[(&str, &str)]>,
        inherited_env_to_remove: &[OsString],
        capture: Capture<'_>,
    ) -> Result<GitOutput> {
        let full_cmd = self.build_command_line(args, repo_path);
        let command_str = full_cmd.join(" ");

        let _span = tracing::debug_span!("git_cli", cmd = %command_str).entered();
        #[cfg(test)]
        crate::test_support::usage::note_git(repo_path, args);

        let mut builder = Command::new("git");
        builder.args(&full_cmd);
        disarm_host_configuration(&mut builder, inherited_env_to_remove);
        disarm_enclosing_repository(&mut builder, args, repo_path);
        // Applied last, so a caller can still hand the child an identity
        // (`GIT_AUTHOR_NAME` and friends) or state one of the disarmed values
        // itself — the removal above would otherwise take it away again.
        if let Some(envs) = env {
            for (k, v) in envs {
                builder.env(k, v);
            }
        }
        // The ceiling is the invariant: `output_in_process_tree_with_timeout`
        // with no limit buffered the child's whole stdout under `wait_with_output`,
        // and the only bound on the way was the 120-second deadline — for a
        // command whose output size is chosen by a repository's content, this
        // is exactly no bound. `_and_limit` stops reading at the caller's
        // ceiling and reports the refusal by variant, not by exit code. The
        // disk budget, when the caller attached one, is the same bound in
        // bytes written to disk.
        let patience = if capture.transfer {
            rg_process::Patience {
                total: self.timeouts.transfer_total,
                idle: Some(self.timeouts.transfer_idle),
                abandonable: true,
            }
        } else {
            rg_process::Patience {
                abandonable: capture.asks_a_remote,
                ..capture.timeout.unwrap_or(self.timeouts.command).into()
            }
        };
        let may_hold_the_lock = keeps_its_input(args, &capture);
        let input = match capture.input {
            Some(input) => rg_process::CommandInput::From(input.into()),
            None if may_hold_the_lock => rg_process::CommandInput::NothingAndKept,
            None => rg_process::CommandInput::Nothing,
        };
        let output = match rg_process::output_in_process_tree_with_input(
            &mut builder,
            input,
            patience,
            capture.stdout_limit_bytes,
            capture.stderr_limit_bytes,
            capture.disk_budget,
            capture.stdout_sink,
            capture.stop,
        )
        .map_err(|error| match error {
            rg_process::ProcessOutputError::Spawn(error)
                if error.kind() == std::io::ErrorKind::NotFound =>
            {
                GitCliError::NotFound(format!("{command_str}: {error}"))
            }
            rg_process::ProcessOutputError::Spawn(error)
            | rg_process::ProcessOutputError::Wait(error) => GitCliError::Io(error),
        })? {
            rg_process::TimedOutput::Completed(output) => output,
            rg_process::TimedOutput::TimedOut => {
                return Err(GitCliError::Timeout {
                    command: command_str,
                    timeout: patience.total,
                }
                .into());
            }
            rg_process::TimedOutput::Abandoned => {
                return Err(GitCliError::Abandoned {
                    command: command_str,
                }
                .into());
            }
            rg_process::TimedOutput::WentQuiet { idle } => {
                return Err(GitCliError::WentQuiet {
                    command: command_str,
                    idle,
                }
                .into());
            }
            rg_process::TimedOutput::StoppedByReader => {
                return Err(GitCliError::StoppedByReader {
                    command: command_str,
                }
                .into());
            }
            rg_process::TimedOutput::OutputTooLarge {
                stream,
                limit,
                bytes_read,
            } => {
                return Err(GitCliError::OutputTooLarge {
                    command: command_str,
                    stream,
                    limit_bytes: limit,
                    bytes_read,
                }
                .into());
            }
            rg_process::TimedOutput::DiskBudgetExceeded {
                path,
                bytes,
                limit_bytes,
            } => {
                return Err(GitCliError::DiskBudgetExceeded {
                    command: command_str,
                    path,
                    bytes,
                    limit_bytes,
                }
                .into());
            }
        };

        // Its text is the remote's as much as git's, and a remote can repeat
        // the credential it was given.
        let password = env
            .into_iter()
            .flatten()
            .find(|(key, _)| *key == crate::credentials::PASSWORD_ENV);
        let stderr = match password {
            Some((_, password)) => rg_process::log_mask::LogMask::new(&[(*password).to_owned()])
                .mask(&String::from_utf8_lossy(&output.stderr))
                .into_bytes(),
            None => output.stderr,
        };

        let result = GitOutput {
            stdout: output.stdout,
            stderr,
            status: output.status,
            command: command_str,
        };

        if !result.success() {
            tracing::debug!(
                exit_code = ?result.status.code(),
                stderr = %result.stderr_str().trim(),
                "git command failed"
            );
        }

        Ok(result)
    }

    /// Run a git command, returning `()` on success or `bail!` with stderr.
    ///
    /// Convenience wrapper for the common pattern:
    /// `let out = git.run(...)?; out.ensure_success()?;`
    pub fn run_or_bail(&self, args: &[&str], repo_path: Option<&Path>) -> Result<()> {
        self.run(args, repo_path)?.ensure_success()
    }

    /// Spawn an async git command with piped stdin/stdout/stderr.
    ///
    /// Used for pack-objects, index-pack, etc. where data is streamed.
    /// Callers should use `tokio::time::timeout()` around the I/O loop.
    ///
    /// The child is disarmed exactly as the synchronous path's is — see
    /// `DISARMED_ENV`. This is the protocol hot path, so it is also the path
    /// where the host would have had the most to say: what `pack-objects`
    /// streams, which pushes `index-pack` accepts, and the bytes of every
    /// archive this server hands out.
    pub async fn spawn_async(
        &self,
        args: &[&str],
        repo_path: Option<&Path>,
    ) -> Result<tokio::process::Child> {
        self.spawn_async_with_env(args, repo_path, &[]).await
    }

    /// Spawn a streamed git command with request-scoped environment values.
    /// The overrides are applied after host configuration is disarmed, just as
    /// in `run_with_env`, and the child holds the locks of the work it is a part
    /// of as one of that does ([`rg_process::with_file_held_by_children`]).
    pub async fn spawn_async_with_env(
        &self,
        args: &[&str],
        repo_path: Option<&Path>,
        env: &[(&str, &str)],
    ) -> Result<tokio::process::Child> {
        let full_cmd = self.build_command_line(args, repo_path);
        let command_str = full_cmd.join(" ");

        let _span = tracing::debug_span!("git_cli_async", cmd = %command_str).entered();
        #[cfg(test)]
        crate::test_support::usage::note_git(repo_path, args);

        let mut builder = tokio::process::Command::new("git");
        builder
            .args(&full_cmd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        disarm_host_configuration(&mut builder, &[]);
        disarm_enclosing_repository(&mut builder, args, repo_path);
        for (key, value) in env {
            builder.env(key, value);
        }
        rg_process::keep_held_files_open(builder.as_std_mut());

        let child = builder
            .spawn()
            .map_err(|e| GitCliError::NotFound(format!("{command_str}: {e}")))?;

        Ok(child)
    }

    /// Build the full argument list (including optional `-C <repo_path>`).
    fn build_command_line(&self, args: &[&str], repo_path: Option<&Path>) -> Vec<String> {
        let mut full = Vec::new();
        for setting in RETENTION_SETTINGS {
            full.push("-c".to_string());
            full.push((*setting).to_string());
        }
        if let Some(path) = repo_path {
            full.push("-C".to_string());
            full.push(path.to_string_lossy().to_string());
        }
        full.extend(args.iter().map(|s| s.to_string()));
        full
    }
}

// ── Global singleton ────────────────────────────────────────────

static GLOBAL_GATEWAY: OnceLock<Result<GitCommandGateway>> = OnceLock::new();

/// Get (or lazily initialize) the global `GitCommandGateway`.
///
/// Validates `git --version` on first access.  Returns the cached
/// `Result` on subsequent calls, so there's no repeated startup check.
pub fn global_gateway() -> &'static Result<GitCommandGateway> {
    GLOBAL_GATEWAY.get_or_init(GitCommandGateway::new)
}

/// Seed the global gateway with configured timeouts.
///
/// Must be called **before** the first `global_gateway()` access to take
/// effect (e.g. at server startup). If the global gateway was already
/// initialized, this is a no-op and the previously configured timeouts stay.
/// Returns an error only if `git` itself is unavailable.
pub fn init_global_gateway(timeouts: GitTimeouts) -> Result<()> {
    GLOBAL_GATEWAY.get_or_init(|| GitCommandGateway::with_timeouts(timeouts));
    match global_gateway() {
        Ok(_) => Ok(()),
        Err(e) => bail!("failed to initialize git gateway: {e}"),
    }
}

// ── Tests ───────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[allow(dead_code)]
    mod rust_source {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/support/rust_source.rs"
        ));
    }

    fn raw_git_command_lines(source: &str) -> Vec<(usize, &str)> {
        rust_source::call_sites(source, &["Command::new"])
            .into_iter()
            .filter(|call| {
                rust_source::first_string_argument(source, *call).as_deref() == Some("git")
            })
            .map(|call| (call.line, rust_source::source_line(source, call.line)))
            .collect()
    }

    #[test]
    fn test_version_check() {
        let gateway = GitCommandGateway::new().expect("git should be installed");
        let out = gateway.run(&["--version"], None).unwrap();
        assert!(out.stdout_str().contains("git version"));
        assert!(out.success());
        // The gateway constructed, so the installed git passed the floor; the
        // parser must agree about what it saw.
        let version = check_git_version(&out.stdout_str()).expect("installed git parses");
        assert!(version >= MIN_GIT_VERSION);
    }

    #[test]
    fn parse_git_version_accepts_the_shapes_real_binaries_print() {
        let cases = [
            ("git version 2.39.2\n", (2, 39, 2)),
            ("git version 2.45.0.windows.1", (2, 45, 0)),
            ("git version 2.50.0-rc1", (2, 50, 0)),
            ("git version 2.39.5 (Apple Git-154)", (2, 39, 5)),
            ("git version 2.34.1", (2, 34, 1)),
            ("git version 2.38", (2, 38, 0)),
            ("git version 2.38.0.rc2", (2, 38, 0)),
            ("  git version 2.43.0  ", (2, 43, 0)),
        ];
        for (output, expected) in cases {
            assert_eq!(parse_git_version(output), Some(expected), "{output:?}");
        }
    }

    #[test]
    fn parse_git_version_rejects_output_without_a_version() {
        for output in [
            "",
            "git version",
            "git version x.y.z",
            "git version .38.0",
            "usage: git [-v | --version] [-h | --help]",
            "2.39.2",
            "hg version 6.0",
        ] {
            assert_eq!(parse_git_version(output), None, "{output:?}");
        }
    }

    #[test]
    fn check_git_version_compares_against_the_floor_in_order() {
        assert_eq!(MIN_GIT_VERSION, (2, 38, 0));
        for output in [
            "git version 2.38.0",
            "git version 2.38.1",
            "git version 2.39.2",
            "git version 2.45.0.windows.1",
            "git version 2.100.0",
            "git version 3.0.0",
        ] {
            assert!(check_git_version(output).is_ok(), "{output:?}");
        }
        // Highest versions below the floor on each axis: comparison must be
        // numeric and lexicographic by component, not textual.
        for output in [
            "git version 2.37.9",
            "git version 2.37.100",
            "git version 2.9.9",
            "git version 1.99.99",
        ] {
            let error = check_git_version(output).expect_err(output);
            assert!(
                matches!(error, GitCliError::UnsupportedVersion { .. }),
                "{output:?}: {error}"
            );
        }
    }

    #[test]
    fn an_old_git_is_rejected_naming_found_minimum_and_reason() {
        let error = check_git_version("git version 2.34.1\n").expect_err("2.34.1 is below 2.38.0");
        let message = error.to_string();
        assert!(
            matches!(
                &error,
                GitCliError::UnsupportedVersion { found, minimum }
                    if found == "2.34.1" && minimum == "2.38.0"
            ),
            "{error:?}"
        );
        assert!(message.contains("git 2.34.1 is too old"), "{message}");
        assert!(message.contains("git 2.38.0 or newer"), "{message}");
        assert!(message.contains("http.curloptResolve"), "{message}");
        assert!(message.contains("SSRF"), "{message}");
    }

    #[test]
    fn unparsable_version_output_is_rejected_quoting_it() {
        let error = check_git_version("usage: git [-v | --version]\nmore lines\n")
            .expect_err("usage text is not a version");
        let message = error.to_string();
        assert!(
            matches!(&error, GitCliError::UnrecognizedVersion { output, .. } if output == "usage: git [-v | --version]"),
            "{error:?}"
        );
        assert!(message.contains("usage: git [-v | --version]"), "{message}");
        assert!(message.contains("2.38.0 or newer"), "{message}");

        let empty = check_git_version("").expect_err("empty output is not a version");
        assert!(matches!(empty, GitCliError::UnrecognizedVersion { .. }));
    }

    #[test]
    fn test_successful_command() {
        let gateway = GitCommandGateway::new().unwrap();
        let out = gateway
            .run(&["rev-parse", "--git-dir"], Some(Path::new(".")))
            .unwrap();
        // In the project root, this should succeed or fail gracefully
        let _ = out.success();
    }

    #[test]
    fn test_failing_command() {
        let gateway = GitCommandGateway::new().unwrap();
        let out = gateway.run(&["this-command-does-not-exist"], None).unwrap();
        assert!(!out.success());
        assert!(out.ensure_success().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_git_stopped_by_a_signal_is_said_to_be() {
        let killed = "alias.killed=!echo out of memory >&2; kill -KILL $PPID";
        let out = global_gateway().as_ref().unwrap();
        let out = out.run(&["-c", killed, "killed"], None).unwrap();
        let error = out.ensure_success().unwrap_err().to_string();
        assert!(error.contains("(signal: 9"), "{error}");
        assert!(error.contains("out of memory"), "{error}");
    }

    #[test]
    fn test_build_command_line() {
        let gateway = GitCommandGateway::new().unwrap();
        let args = gateway.build_command_line(&["clone", "--bare", "url"], Some(Path::new("/tmp")));
        assert_eq!(
            args,
            vec![
                "-c",
                "gc.pruneExpire=never",
                "-c",
                "gc.cruftPacks=true",
                "-c",
                "maintenance.auto=false",
                "-C",
                "/tmp",
                "clone",
                "--bare",
                "url"
            ]
        );
    }

    #[test]
    fn test_gateway_cache() {
        let g1 = global_gateway();
        let g2 = global_gateway();
        assert!(std::ptr::eq(g1.as_ref().unwrap(), g2.as_ref().unwrap()));
    }

    /// A command filling a directory past its budget comes back as the typed
    /// refusal naming that directory and ceiling — not as whatever exit code
    /// the killed git happened to leave behind.
    #[cfg(unix)]
    #[test]
    fn a_command_writing_past_its_disk_budget_is_a_typed_refusal() {
        let gateway = GitCommandGateway::new().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("clone");
        let alias = format!(
            "alias.fill=!mkdir -p '{dest}'; i=0; while :; do i=$((i + 1)); \
             dd if=/dev/zero of='{dest}'/blob-$i bs=65536 count=4 2>/dev/null; done",
            dest = destination.display()
        );
        let budget = rg_process::DiskBudget::new(&destination, 1024 * 1024);

        let error = gateway
            .run_with_env_removed_under_disk_budget(
                &["-c", &alias, "fill"],
                None,
                &[],
                &[],
                &budget,
            )
            .expect_err("the disk budget must stop the writing command");

        match error.downcast_ref::<GitCliError>() {
            Some(GitCliError::DiskBudgetExceeded {
                path,
                bytes,
                limit_bytes,
                ..
            }) => {
                assert_eq!(path, &destination);
                assert_eq!(*limit_bytes, 1024 * 1024);
                assert!(bytes > limit_bytes);
            }
            other => panic!("expected DiskBudgetExceeded, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn run_bounded_refuses_output_that_would_exceed_the_ceiling() {
        // A repository with `printf` on `$PATH` is enough — no committed
        // objects are needed to prove that `run` refuses a stdout that would
        // grow past the ceiling. `git -c help.alias=...` runs a shell
        // command inline.
        let gateway = GitCommandGateway::new().unwrap();
        // 2 MiB of `x` characters, more than the 64 KiB ceiling.
        let alias = "alias.emit=!printf 'x%.0s' $(seq 1 2097152)";

        let result = gateway.run_bounded(&["-c", alias, "emit"], None, 65_536);
        let error = result.expect_err("emitting 2 MiB with a 64 KiB ceiling must fail");

        // Downcast through anyhow to the typed variant so the assertion
        // fails if the refusal is dressed up as a timeout or a non-zero exit.
        let cli_error = error
            .downcast_ref::<GitCliError>()
            .expect("run_bounded should surface a typed GitCliError");
        match cli_error {
            GitCliError::OutputTooLarge {
                command,
                stream,
                limit_bytes,
                bytes_read,
            } => {
                assert_eq!(*stream, rg_process::LimitedStream::Stdout);
                assert_eq!(*limit_bytes, 65_536);
                assert!(
                    *bytes_read > *limit_bytes,
                    "bytes_read {bytes_read} should exceed the declared limit {limit_bytes}"
                );
                assert!(
                    command.contains("emit"),
                    "refusal should name the command that produced the output; got {command}"
                );
            }
            other => panic!("expected OutputTooLarge, got {other:?}"),
        }

        // The Display message must carry both the ceiling and the command,
        // so an operator reading logs sees which cap bound where.
        let rendered = format!("{error:#}");
        assert!(
            rendered.contains("65536"),
            "error message should name the limit; got: {rendered}"
        );
        assert!(
            rendered.contains("emit"),
            "error message should name the command; got: {rendered}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_stays_bounded_by_the_default_stdout_ceiling() {
        // Same shape as the bounded probe, but goes through `run` — the
        // gateway's default ceiling is the one being asserted here. Emit
        // significantly more than the default, then check `run` refuses.
        let gateway = GitCommandGateway::new().unwrap();
        // (DEFAULT_STDOUT_LIMIT_BYTES + 1 MiB) worth of characters.
        let over_default = DEFAULT_STDOUT_LIMIT_BYTES + 1024 * 1024;
        let alias = format!("alias.emit=!printf 'y%.0s' $(seq 1 {over_default})");

        let error = gateway
            .run(&["-c", &alias, "emit"], None)
            .expect_err("a stream past the default ceiling must fail");

        let cli_error = error
            .downcast_ref::<GitCliError>()
            .expect("run should surface a typed GitCliError");
        assert!(
            matches!(
                cli_error,
                GitCliError::OutputTooLarge {
                    stream: rg_process::LimitedStream::Stdout,
                    limit_bytes,
                    ..
                } if *limit_bytes == DEFAULT_STDOUT_LIMIT_BYTES
            ),
            "expected OutputTooLarge with the default stdout limit, got {cli_error:?}"
        );
    }

    /// Source-order guard: `run_inner` must dispatch through the bounded
    /// entry point of `rg_process`.
    ///
    /// A mutation that drops the ceilings — reading the pipe whole again, under
    /// whatever name — restores the buffering the card was filed against, and
    /// the RSS-anchored guard in `rg-process::bounded_tests` would red for it,
    /// but that failure travels through a whole chain of tests. This assertion
    /// reddens in the file that owns the invariant.
    ///
    /// Read through the named views rather than off the raw bytes: a raw
    /// `find` is satisfied by the comment inside `run_inner` that names the
    /// unbounded twin, and by this test's own words.
    #[test]
    fn run_inner_dispatches_through_the_bounded_rg_process_entrypoint() {
        let source = include_str!("cli_gateway.rs");
        let bounded = rust_source::production_function_call_sites(
            source,
            "run_inner",
            &["output_in_process_tree_with_input"],
        );
        assert_eq!(
            bounded.len(),
            1,
            "`run_inner` must reach `rg_process` through the bounded entry point exactly once, \
             found {} call(s) — the ceiling `run` advertises is bypassed otherwise",
            bounded.len()
        );
        // The unbounded twin is deleted, so this half guards against it being
        // written back rather than against today's tree.
        let unbounded = rust_source::production_function_call_sites(
            source,
            "run_inner",
            &["output_in_process_tree_with_timeout"],
        );
        assert!(
            unbounded.is_empty(),
            "`run_inner` dispatches through an unbounded `rg_process` entry point at line(s) {:?}",
            unbounded.iter().map(|call| call.line).collect::<Vec<_>>()
        );
    }

    /// `GIT_CONFIG_NOSYSTEM` does not suppress `GIT_CONFIG_COUNT`, which is why
    /// the removal of inherited `GIT_*` is a separate mechanism and not a
    /// belt-and-braces duplicate of the explicit values in `DISARMED_ENV`.
    #[test]
    fn the_configuration_injection_variables_are_removed() {
        for key in [
            "GIT_CONFIG_COUNT",
            "GIT_CONFIG_KEY_0",
            "GIT_CONFIG_VALUE_0",
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_TEMPLATE_DIR",
        ] {
            assert!(
                is_host_git_env(OsStr::new(key)),
                "`{key}` would be inherited by a git subprocess"
            );
        }
        assert!(
            !is_host_git_env(OsStr::new("PATH")),
            "removing PATH would leave git unable to find its own helpers"
        );
    }

    /// The four config levels the environment can open, each named by the
    /// variable that closes it. A value dropped from the list is a level the
    /// host gets back, which is invisible on a developer's machine and
    /// invisible on a host that configured nothing.
    #[test]
    fn every_configuration_level_the_environment_opens_is_closed() {
        let disarmed: std::collections::HashMap<_, _> = DISARMED_ENV.iter().copied().collect();
        assert_eq!(disarmed.get("GIT_CONFIG_NOSYSTEM"), Some(&"1"));
        for key in ["HOME", "XDG_CONFIG_HOME", "GIT_CONFIG_GLOBAL"] {
            assert_eq!(
                disarmed.get(key),
                Some(&DISARMED_HOME),
                "`{key}` no longer points at a path that cannot hold configuration"
            );
        }
        assert_eq!(disarmed.get("GIT_TERMINAL_PROMPT"), Some(&"0"));
        assert_eq!(disarmed.get("LC_ALL"), Some(&"C"));
        assert_eq!(disarmed.get("LANGUAGE"), Some(&""));
        assert_eq!(
            disarmed.get("GIT_NO_REPLACE_OBJECTS"),
            Some(&"1"),
            "every read would follow the repository's refs/replace/ again"
        );
        assert_eq!(
            disarmed.len(),
            DISARMED_ENV.len(),
            "a key is stated twice, so which value wins depends on iteration order"
        );
    }

    /// Source-order guard: both child builders must disarm. The public
    /// `spawn_async` delegates to `spawn_async_with_env`.
    ///
    /// The behavioural halves live in `tests/host_configuration.rs`, which runs
    /// real `git` against a planted config. This one reddens in the file that
    /// owns the invariant, and it is what catches the asymmetric mutation — the
    /// synchronous path keeps its disarming, the streaming path quietly loses
    /// it, and every ordinary test goes on passing because none of them stream.
    #[test]
    fn both_spawn_paths_disarm_the_host_configuration() {
        let source = include_str!("cli_gateway.rs");
        for spawner in ["run_inner", "spawn_async_with_env"] {
            let disarmed = rust_source::production_function_call_sites(
                source,
                spawner,
                &["disarm_host_configuration"],
            );
            assert_eq!(
                disarmed.len(),
                1,
                "`{spawner}` must disarm the host's git configuration exactly once, found {} \
                 call(s) — every child it starts answers to the machine otherwise",
                disarmed.len()
            );
        }
        assert_eq!(
            rust_source::production_function_call_sites(
                source,
                "spawn_async",
                &["spawn_async_with_env"],
            )
            .len(),
            1,
            "spawn_async must delegate to the disarmed child builder"
        );
    }

    #[cfg(unix)]
    fn process_is_running(pid: u32) -> bool {
        // A killed orphan may briefly remain as a zombie until its new parent
        // reaps it. It is no longer executing work and counts as stopped.
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            return stat
                .split_once(") ")
                .and_then(|(_, fields)| fields.chars().next())
                != Some('Z');
        }
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    #[cfg(unix)]
    fn assert_process_stops(pid: u32, description: &str) {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while process_is_running(pid) {
            assert!(
                std::time::Instant::now() < deadline,
                "{description} process {pid} survived the git command timeout"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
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
                    Command::new("kill")
                        .args(["-KILL", pid.trim()])
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status(),
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn timeout_returns_near_deadline_and_kills_git_alias_descendants() {
        let temp = tempfile::tempdir().unwrap();
        let shell_pid_file = temp.path().join("git-alias-shell.pid");
        let child_pid_file = temp.path().join("git-alias-child.pid");
        let _pid_cleanup = RecordedPidCleanup(vec![shell_pid_file.clone(), child_pid_file.clone()]);
        let shell_pid_path = shell_pid_file.to_string_lossy().into_owned();
        let child_pid_path = child_pid_file.to_string_lossy().into_owned();
        let alias = "alias.timeout-probe=!exec sh -c 'echo $$ > \"$RG_GIT_SHELL_PID\"; \
                     sleep 5 & child=$!; echo $child > \"$RG_GIT_CHILD_PID\"; wait $child' \
                     </dev/null >/dev/null 2>&1";

        let gateway = GitCommandGateway::with_timeout(Duration::from_millis(200)).unwrap();
        let started = std::time::Instant::now();
        let error = gateway
            .run_with_env(
                &["-c", alias, "timeout-probe"],
                None,
                &[
                    ("RG_GIT_SHELL_PID", shell_pid_path.as_str()),
                    ("RG_GIT_CHILD_PID", child_pid_path.as_str()),
                ],
            )
            .expect_err("the long-running git alias must time out");
        let elapsed = started.elapsed();

        assert!(
            error.to_string().contains("timed out after 200ms"),
            "unexpected gateway error: {error:#}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "200ms timeout returned only after {elapsed:?}"
        );

        let recorded_pid = |path: &Path| {
            std::fs::read_to_string(path)
                .unwrap_or_else(|read_error| {
                    panic!("fixture did not record {}: {read_error}", path.display())
                })
                .trim()
                .parse::<u32>()
                .unwrap_or_else(|parse_error| {
                    panic!(
                        "fixture recorded an invalid {}: {parse_error}",
                        path.display()
                    )
                })
        };
        assert_process_stops(recorded_pid(&shell_pid_file), "git alias shell");
        assert_process_stops(recorded_pid(&child_pid_file), "git alias descendant");
    }

    #[test]
    fn raw_git_command_scan_ignores_rust_data_and_keeps_real_string_arguments() {
        let source = r####"
// Command::new("git");
/* process::Command::new("git"); */
let normal = "Command::new(\"git\")";
let raw = r#"process::Command::new("git")"#;
let bytes = b"Command::new(\"git\")";
let shell = Command::new("sh");
let git = std::process::Command::new(
    r#"git"#,
);
let typed = Command::new::<&str>("git");
"####;

        let hits = raw_git_command_lines(source);
        assert_eq!(
            hits.len(),
            2,
            "non-code decoys were treated as git calls: {hits:?}"
        );
        assert_eq!(hits[0].0, 8);
        assert_eq!(hits[0].1.trim(), "let git = std::process::Command::new(");
        assert_eq!(hits[1], (11, "let typed = Command::new::<&str>(\"git\");"));
    }

    #[test]
    fn the_subcommand_is_found_past_the_global_options() {
        assert_eq!(
            git_subcommand(&["ls-remote", "--heads", "u"]),
            Some("ls-remote")
        );
        assert_eq!(
            git_subcommand(&["-c", "http.extraHeader=x", "-c", "a=b", "clone", "--bare"]),
            Some("clone")
        );
        assert_eq!(
            git_subcommand(&["--git-dir", "init", "--no-pager", "fetch"]),
            Some("fetch")
        );
        assert_eq!(git_subcommand(&["--version"]), None);
    }

    /// The lock is the standard input only of a git that has it for as long as
    /// something of it writes.
    #[test]
    fn a_git_that_leaves_the_writing_to_another_does_not_hold_the_lock_by_its_input() {
        for args in [
            &["-c", "user.name=a", "commit", "-m", "clone"][..],
            &["clone", "--shared", "--no-checkout", "--", "/a", "/b"],
        ] {
            assert!(keeps_its_input(args, &Capture::DEFAULT), "{args:?}");
        }
        for args in [
            &["clone", "--bare", "a", "b"][..],
            &["clone", "--shared", "--", "/a", "/b"],
            &[
                "clone",
                "--shared",
                "--no-checkout",
                "--",
                "file:///a",
                "/b",
            ],
            &["push", "--", "a", "HEAD:refs/heads/main"],
            &["worktree", "add", "--detach", "a", "main"],
            &["fetch", "--no-tags", "a"],
            &["push", "--progress", "a", "main"],
            &["repack", "-ad"],
            &["gc"],
            &["-c", "alias.commit=!true", "unknown"],
            &["--version"],
        ] {
            assert!(!keeps_its_input(args, &Capture::DEFAULT), "{args:?}");
        }
        let asks_a_remote = Capture {
            asks_a_remote: true,
            ..Capture::DEFAULT
        };
        let transfer = Capture {
            transfer: true,
            ..Capture::DEFAULT
        };
        for capture in [asks_a_remote, transfer] {
            assert!(!keeps_its_input(&["rev-parse", "HEAD"], &capture));
        }
    }

    /// `clone` and `init` take a destination that may be relative to the
    /// caller's directory; everything else given no repository starts from
    /// the neutral one, and a command given a repository is left alone.
    #[test]
    fn only_a_repository_less_command_that_looks_for_a_repository_is_moved() {
        let moved = |args: &[&str], repo_path: Option<&Path>| {
            let mut command = Command::new("git");
            disarm_enclosing_repository(&mut command, args, repo_path);
            command.get_current_dir().map(Path::to_path_buf)
        };

        let neutral = Some(std::path::PathBuf::from(NEUTRAL_WORKING_DIRECTORY));
        assert_eq!(moved(&["ls-remote", "--heads", "u"], None), neutral);
        assert_eq!(moved(&["-c", "a=b", "ls-remote", "u"], None), neutral);
        assert_eq!(
            moved(&["-c", "a=b", "clone", "--bare", "u", "d"], None),
            None
        );
        assert_eq!(moved(&["init", "-q", "repos/x.git"], None), None);
        assert_eq!(
            moved(&["ls-remote", "origin"], Some(Path::new("/srv/repo.git"))),
            None
        );
    }

    const ENCLOSING_REPOSITORY_PROBE: &str =
        "cli_gateway::tests::ls_remote_probe_run_from_an_enclosing_repository";

    /// Re-executed by [`a_server_started_inside_a_repository_does_not_lend_it_to_git`]
    /// from a hostile working directory: changing the directory of this test
    /// process would change it for every test sharing the process.
    #[test]
    #[ignore = "a probe re-executed from a hostile working directory"]
    fn ls_remote_probe_run_from_an_enclosing_repository() {
        let url = std::env::var("RG_GIT_ENCLOSING_PROBE_URL").expect("probe URL");
        let output = GitCommandGateway::new()
            .unwrap()
            .run(&["ls-remote", "--heads", &url], None)
            .unwrap();
        assert!(
            output.success(),
            "ls-remote from {:?} failed: {}",
            std::env::current_dir(),
            output.stderr_str()
        );
        assert!(
            output.stdout_str().contains("refs/heads/main"),
            "ls-remote answered for another remote: {}",
            output.stdout_str()
        );
    }

    /// card_2fcb52e49eb3: a server started from a git checkout lent that
    /// checkout's `.git/config` to every git it ran without `-C` — a
    /// `url.<base>.insteadOf` there rewrote the remote of a wiki import, and a
    /// broken `.git` failed the command outright.
    #[test]
    fn a_server_started_inside_a_repository_does_not_lend_it_to_git() {
        let gateway = GitCommandGateway::new().unwrap();
        let temp = tempfile::tempdir().unwrap();
        let upstream = temp.path().join("upstream");
        let upstream_arg = upstream.to_string_lossy();
        gateway
            .run_or_bail(&["init", "-q", "-b", "main", &upstream_arg], None)
            .unwrap();
        gateway
            .run_or_bail(
                &[
                    "-c",
                    "user.name=Probe",
                    "-c",
                    "user.email=probe@example.invalid",
                    "commit",
                    "-q",
                    "--allow-empty",
                    "-m",
                    "page",
                ],
                Some(&upstream),
            )
            .unwrap();
        let url = format!("file://{}", upstream.display());

        // A checkout whose configuration sends that remote somewhere else.
        let steering = temp.path().join("steering-checkout");
        let steering_arg = steering.to_string_lossy();
        gateway
            .run_or_bail(&["init", "-q", &steering_arg], None)
            .unwrap();
        gateway
            .run_or_bail(
                &[
                    "config",
                    &format!("url.file://{}/nowhere/.insteadOf", temp.path().display()),
                    &url,
                ],
                Some(&steering),
            )
            .unwrap();

        // A worktree whose `.git` points at a directory that is gone.
        let broken = temp.path().join("broken-worktree");
        std::fs::create_dir(&broken).unwrap();
        std::fs::write(broken.join(".git"), "gitdir: /nonexistent/worktree\n").unwrap();

        let probe = std::env::current_exe().unwrap();
        for cwd in [&steering, &broken] {
            let output = std::process::Command::new(&probe)
                .args([
                    ENCLOSING_REPOSITORY_PROBE,
                    "--exact",
                    "--ignored",
                    "--nocapture",
                ])
                .env("RG_GIT_ENCLOSING_PROBE_URL", &url)
                .current_dir(cwd)
                .output()
                .unwrap();
            let report = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                output.status.success(),
                "git run from {} without a repository answered from it:\n{report}",
                cwd.display()
            );
            assert!(
                report.contains("1 passed"),
                "the probe did not run:\n{report}"
            );
        }
    }

    /// Regression guard: ensure no crates use raw `Command::new("git")` outside this file.
    #[test]
    fn test_no_raw_git_command_in_crates() {
        let workspace = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|p| p.parent())
            .unwrap();
        let mut violations = Vec::new();

        for entry in walkdir::WalkDir::new(workspace.join("crates"))
            .into_iter()
            .filter_map(|e| e.ok())
        {
            let path = entry.path();
            if path.extension().is_none_or(|x| x != "rs") {
                continue;
            }
            // Skip the gateway file itself (the only allowed location)
            if path.ends_with("cli_gateway.rs") {
                continue;
            }

            let content = match std::fs::read_to_string(path) {
                Ok(c) => c,
                Err(_) => continue,
            };

            for (line_no, line) in raw_git_command_lines(&content) {
                let relative = path.strip_prefix(workspace).unwrap_or(path);
                violations.push(format!(
                    "{}:{}  =>  {}",
                    relative.display(),
                    line_no,
                    line.trim()
                ));
            }
        }

        assert!(
            violations.is_empty(),
            "found {} raw git Command::new(\"git\") outside cli_gateway.rs:\n{}",
            violations.len(),
            violations.join("\n")
        );
    }
}
