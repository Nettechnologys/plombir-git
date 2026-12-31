//! Plombir Git SSH server implementation using russh.
//!
//! Phase 2: auth_publickey queries the database for matching SSH keys.
//! auth_password queries the database and verifies via Argon2.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use russh::keys::ssh_key::LineEnding;
use russh::keys::{load_secret_key, Algorithm, PrivateKey};
use russh::server::{Auth, ChannelOpenHandle, Config, Handler, Msg, Session};
use russh::{Channel, ChannelId, ChannelStream};
use sea_orm::DatabaseConnection;
use tokio::io::AsyncWriteExt;

use rg_core::lfs::activity::UploadActivity;
use rg_git::io_timeout::{is_idle_timeout, IdleTimeout, PeerRest};
use rg_git::protocol::receive_pack::{
    AppliedRefUpdates, ArrivedPush, PushPolicy, ReceivePackOutcome, RefUpdate,
};
use rg_git::protocol::upload_pack::handle_upload_pack_stream;
use rg_git::protocol::v2::handle_v2_stream;
use rg_git::protocol::ServedRepository as _;

/// Wall-clock guard around a streaming git protocol handler.
///
/// The SSH stream handlers (`handle_upload_pack_stream`, `handle_v2_stream`,
/// [`ArrivedPush`]) each spawn a `git`
/// subprocess via [`rg_git::cli_gateway::GitCommandGateway::spawn_async`],
/// which only sets `kill_on_drop(true)` and asks the caller to bound the I/O
/// loop. Without a bound a hung or pathologically slow git process holds the
/// SSH connection + subprocess forever.
///
/// On timeout the inner future is dropped, which drops the `git` child held
/// inside the handler → `kill_on_drop` kills the subprocess. No explicit PID
/// management is needed. This mirrors the HTTP transport's identically-named
/// helper in `rg-http/src/git_http.rs`.
///
/// `secs == 0` disables the bound (the future runs unbounded).
async fn with_git_timeout<T>(
    secs: u64,
    fut: impl std::future::Future<Output = T>,
) -> Result<T, tokio::time::error::Elapsed> {
    if secs == 0 {
        return Ok(fut.await);
    }
    tokio::time::timeout(std::time::Duration::from_secs(secs), fut).await
}

/// Which part of a git session ran out of its wall-clock budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GitBudgetElapsed {
    /// A push whose client never sent its commands: the ref advertisement went
    /// out and the client stayed silent for the whole budget.
    AwaitingClient,
    /// The exchange itself — every other session, and a push once its client
    /// has spoken.
    Transfer,
}

/// Wall-clock guard around an SSH push, in two budgets of `secs` each.
///
/// After the ref advertisement a stock client runs its `pre-push` hook before
/// it sends a single command, and Git LFS uploads every new object from that
/// hook over connections of its own. The receive-pack channel is silent all
/// that time. [`with_git_timeout`] counted that silence against the transfer
/// budget, and the idle watchdog killed it outright after `git_idle_timeout_secs`
/// — 30 s by default — so a push carrying more LFS data than that failed after
/// its objects had landed (card_627912af0312).
///
/// The wait for the client's first byte (`spoke`, notified by
/// [`IdleTimeout::idle_after_first_read`]) gets its own `secs`, and the
/// exchange that follows gets a fresh `secs`. `secs == 0` leaves the exchange
/// unbounded, as it does for [`with_git_timeout`], but not the wait: see
/// [`PUSH_WAIT_WITHOUT_BUDGET_SECS`].
///
/// The upload may outlast any budget, so the wait is counted from the last byte
/// that `uploads` brought to the repository (card_31e71050f8de). No `git`
/// process runs during it.
async fn with_push_timeout<T>(
    secs: u64,
    uploads: &UploadActivity,
    spoke: Arc<tokio::sync::Notify>,
    fut: impl std::future::Future<Output = T>,
) -> Result<T, GitBudgetElapsed> {
    push_timeout_falling_back_to(
        std::time::Duration::from_secs(PUSH_WAIT_WITHOUT_BUDGET_SECS),
        secs,
        uploads,
        spoke,
        fut,
    )
    .await
}

/// How long a push waits for its client's first command when
/// `git_stream_secs` is 0.
///
/// The idle watchdog does not watch that wait
/// ([`IdleTimeout::idle_after_first_read`]); before it stopped, it was what
/// ended a silent push when the wall-clock budget was off. With nothing in its
/// place, a client holding a push channel open in silence would keep its place
/// among the [`OPEN_PUSHES`] for ever. 300 s is the default of `git_stream_secs`.
/// An LFS upload from the `pre-push` hook extends it, see [`with_push_timeout`].
const PUSH_WAIT_WITHOUT_BUDGET_SECS: u64 = 300;

/// [`with_push_timeout`] with the wait bound for `secs == 0` given, so a test
/// can observe it without waiting the production five minutes.
async fn push_timeout_falling_back_to<T>(
    wait_without_budget: std::time::Duration,
    secs: u64,
    uploads: &UploadActivity,
    spoke: Arc<tokio::sync::Notify>,
    fut: impl std::future::Future<Output = T>,
) -> Result<T, GitBudgetElapsed> {
    let wait = if secs == 0 {
        wait_without_budget
    } else {
        std::time::Duration::from_secs(secs)
    };
    tokio::pin!(fut);
    tokio::select! {
        biased;
        out = &mut fut => return Ok(out),
        () = spoke.notified() => {}
        () = uploads.quiet_for(wait) => return Err(GitBudgetElapsed::AwaitingClient),
    }
    if secs == 0 {
        return Ok(fut.await);
    }
    tokio::time::timeout(std::time::Duration::from_secs(secs), fut)
        .await
        .map_err(|_| GitBudgetElapsed::Transfer)
}

/// How long a `git-lfs-transfer` session may wait for the client's next
/// request, in place of `git_idle_timeout_secs`.
///
/// Stock git-lfs opens eight sessions for a push or a pull and asks for its
/// objects a hundred at a time, so while one of them carries a large object the
/// others are silent, and it does not reopen one that was closed: the push fails
/// with `broken pipe` (card_a257909bb053). The wait is as long as that object
/// takes. Twelve hours carry the largest one ([`LFS_OBJECT_MAX_BYTES`], 10 GiB)
/// at 2 Mbit/s. All the waits since the session last did something share it, so a
/// client that only says hello does not stay. A waiting session runs no process
/// and counts against the connection's channels and [`LFS_SESSIONS_PER_ACCOUNT`];
/// a client that is gone is found by [`KEEPALIVE`].
///
/// [`LFS_OBJECT_MAX_BYTES`]: rg_core::lfs::service::LFS_OBJECT_MAX_BYTES
const LFS_REST: std::time::Duration = std::time::Duration::from_secs(12 * 60 * 60);

/// `git-lfs-transfer` sessions one account may hold at once (a deploy key: one
/// address). Stock git-lfs runs eight workers for a push, so this is a dozen and
/// more pushes side by side. A worker refused in the middle of a push fails it,
/// so the bound is far from what people do and only ends what grows without one
/// (W9E-R1).
const LFS_SESSIONS_PER_ACCOUNT: usize = 128;

/// `git-lfs-transfer` sessions the server holds at once, for everybody. Where
/// clients cannot share a connection each is a socket, and a receiving one a
/// file besides.
const LFS_SESSIONS: usize = 512;

/// Pushes one account may have open at once (a deploy key: one address), those
/// that wait for their `pre-push` hook included. Such a wait runs no process but
/// holds a channel, for as long as the hook uploads (W10C-N1). Those that have
/// spoken are also held to [`rg_core::git_sessions::global`].
const OPEN_PUSHES_PER_ACCOUNT: usize = 64;

/// Pushes the server has open at once, for everybody.
const OPEN_PUSHES: usize = 256;

/// How often a silent client is asked whether it is still there.
///
/// russh closes a connection that has been silent for 600 s. Where OpenSSH
/// cannot share a connection, on Windows for one, each `git-lfs-transfer`
/// session has its own, and [`LFS_REST`] would end there. The answer counts as
/// activity, so a live client stays connected and a dead one is still dropped
/// after 600 s. A live client that runs nothing is dropped after that time as
/// well, see [`ConnectionUse`]. Longer than the authentication deadline
/// ([`ConnectionLimits::pre_auth`]), so nothing is asked before a client is in.
const KEEPALIVE: std::time::Duration = std::time::Duration::from_secs(120);

/// Split a finished git session into what the client hears and what the
/// post-push hooks are owed.
///
/// A push is applied inside rg-git — pack indexed, every accepted ref written
/// — *before* the report-status goes back down the channel, so
/// [`ReceivePackOutcome`] carries a delivery failure beside the updates instead
/// of in place of them. The client still gets exit 1 for such a session (it
/// genuinely does not know what happened to its push), but CI, the `push`
/// webhook, the watch fan-out and the open-PR head-SHA refresh are owed all the
/// same: the branch has moved, and a retry carries no objects and is answered
/// `Everything up-to-date`, so there is no second chance to run them
/// (card_abd7384eed60).
///
/// A session that produced no outcome at all is the harder half. Most of those
/// really did fail before the point of no return — but not the one this
/// transport manufactures for an elapsed `with_git_timeout`: that budget bounds
/// the whole handler, so it can just as well have dropped a push whose refs
/// were already written, mid-report-status. Which of the two happened is not
/// visible from the `Err`, so it is read off the sink instead
/// (card_ca431156e7df).
fn split_git_session(
    session: Result<Option<ReceivePackOutcome>>,
    applied: &AppliedRefUpdates,
) -> (Result<()>, Option<Vec<RefUpdate>>) {
    match session {
        Ok(Some(outcome)) => (outcome.report_status, Some(outcome.ref_updates)),
        // Fetch / ls-refs: nothing moved, nothing owed.
        Ok(None) => (Ok(()), None),
        // Failed or was cancelled with nothing to show for it. The sink says
        // whether any ref nevertheless landed.
        Err(error) => (Err(error), applied.take_landed()),
    }
}

/// Why an SSH connection ended early.
#[derive(Debug)]
enum HandlerError {
    /// russh gave up on the connection.
    Connection(russh::Error),
    /// This server could not do its part.
    Handler(anyhow::Error),
}

impl HandlerError {
    /// Whether the client ended the connection, by leaving or by what it sent.
    ///
    /// An SSH port on the internet is scanned all day, and a client that hangs
    /// up, offers algorithms from another century or sends nonsense is not an
    /// error of this server (card_bb8b4fad6bd1). Only what is known to be the
    /// client's doing is listed: anything else, a panic in the session
    /// included, stays an error.
    fn is_the_clients_doing(&self) -> bool {
        use russh::keys::ssh_key;
        use russh::Error;

        let HandlerError::Connection(error) = self else {
            return false;
        };
        matches!(
            error,
            // It left, or went silent.
            Error::IO(_)
                | Error::Disconnect
                | Error::HUP
                | Error::ConnectionTimeout
                | Error::KeepaliveTimeout
                | Error::InactivityTimeout
                | Error::Elapsed(_)
                // It is not an SSH client, or not one this server can talk to.
                | Error::Version
                | Error::NoCommonAlgo { .. }
                | Error::UnknownAlgo
                | Error::KexInit
                | Error::Kex
                | Error::StrictKeyExchangeViolation { .. }
                // It sent packets that mean nothing.
                | Error::PacketAuth
                | Error::PacketSize(_)
                | Error::DecryptionError
                | Error::Decompress(_)
                | Error::IndexOutOfBounds
                | Error::Inconsistent
                | Error::Pending
                | Error::WrongChannel
                | Error::NotAuthenticated
                | Error::UnsupportedAuthMethod
                | Error::Utf8(_)
                | Error::SshEncoding(_)
                | Error::SshKey(ssh_key::Error::Encoding(_))
        )
    }
}

impl std::fmt::Display for HandlerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HandlerError::Connection(error) => write!(f, "{error}"),
            HandlerError::Handler(error) => write!(f, "{error:#}"),
        }
    }
}

impl std::error::Error for HandlerError {}

impl From<russh::Error> for HandlerError {
    fn from(error: russh::Error) -> Self {
        HandlerError::Connection(error)
    }
}

impl From<anyhow::Error> for HandlerError {
    fn from(error: anyhow::Error) -> Self {
        HandlerError::Handler(error)
    }
}

/// A failed SSH git gate, classified before anything is written to the client.
///
/// Git-over-SSH has no HTTP status code or `AppError` envelope, so the error
/// class has to survive until `exec_request` can translate it into stderr +
/// exit-status. In particular, a failed storage lookup is not an access
/// decision and must never become "repository access denied".
#[derive(Debug)]
enum GitServiceError {
    AuthenticationRequired,
    RepositoryNotFound,
    AccessDenied(&'static str),
    /// The request is well-formed but asks for something this port does not
    /// serve: a command it does not implement, or LFS on an instance that has
    /// no public URL to send the client to. The text is the whole answer the
    /// client gets, so it says what to do instead.
    NotOffered(&'static str),
    ServerUnavailable(anyhow::Error),
    /// The repository is being renamed or transferred. It is served again in a moment.
    BeingMoved,
    /// No place in the process-wide git-session limiter the HTTP transport
    /// shares (card_b14a241b1e18). Nothing was started; trying again later is
    /// the whole answer.
    Busy(rg_core::git_sessions::GitSessionsSaturated),
}

impl GitServiceError {
    fn client_message(&self) -> &'static str {
        match self {
            Self::AuthenticationRequired => "authentication required",
            Self::RepositoryNotFound => "repository not found",
            // Keep the detailed reason in the server log, but do not let an
            // SSH/deploy key enumerate repositories it cannot open.
            Self::AccessDenied(_) => "repository not found",
            Self::NotOffered(reason) => reason,
            Self::ServerUnavailable(_) => "server temporarily unavailable; try again later",
            Self::BeingMoved => {
                "this repository is being renamed or moved right now; try again in a moment"
            }
            Self::Busy(saturated) => saturated.client_message(),
        }
    }

    fn class(&self) -> &'static str {
        match self {
            Self::AuthenticationRequired => "authentication_required",
            Self::RepositoryNotFound => "repository_not_found",
            Self::AccessDenied(_) => "access_denied",
            Self::NotOffered(_) => "not_offered",
            Self::ServerUnavailable(_) => "server_unavailable",
            Self::BeingMoved => "being_moved",
            Self::Busy(_) => "busy",
        }
    }

    fn log_detail(&self) -> String {
        match self {
            Self::AuthenticationRequired => "no authenticated SSH identity".to_string(),
            Self::RepositoryNotFound => "repository not found".to_string(),
            Self::AccessDenied(reason) | Self::NotOffered(reason) => (*reason).to_string(),
            Self::ServerUnavailable(error) => format!("{error:#}"),
            Self::BeingMoved => "the repository is being renamed or moved".to_string(),
            Self::Busy(saturated) => saturated.to_string(),
        }
    }

    fn is_server_failure(&self) -> bool {
        matches!(self, Self::ServerUnavailable(_))
    }
}

/// SSH server configuration.
pub struct SshServerConfig {
    /// Path to the SSH host key file (e.g., ed25519).
    pub host_key_path: PathBuf,
    /// Address to listen on (e.g., "0.0.0.0:2222").
    pub listen_addr: String,
    /// Root directory for git repositories.
    pub repo_root: PathBuf,
    /// Database connection.
    ///
    /// Not optional, and deliberately so: every gate on the SSH path — key and
    /// password authentication, the per-exec repository permission, maintenance
    /// mode, branch and tag protection — *is* a database read. An absent handle
    /// would therefore not mean "no database", it would mean "no gate". This
    /// used to be an `Option` whose `None` arm was labelled "Phase 1 compat"
    /// and accepted every key and every password (card_6cb7471a52b2); making
    /// the handle mandatory moves the guarantee from five hand-written
    /// `if let Some(db)` sites to the type.
    pub db: DatabaseConnection,
    /// The pool steady writers queue on — `rg_db::open_write_pool`. The key
    /// usage stamps that every accepted login writes go through it, so they
    /// wait in its queue rather than in SQLite's busy handler on a connection
    /// an authentication read needs (card_a84b25c9efbe). Without a separate
    /// write pool it is `db` itself — never optional, for the reason `db` is
    /// not.
    pub db_write: DatabaseConnection,
    /// Shared instance settings cache. In the normal HTTP+SSH process this is
    /// the same handle the HTTP admin API updates, so maintenance mode reaches
    /// SSH pushes without a restart.
    pub instance_settings: rg_core::instance::InstanceSettingsCache,
    /// Wall-clock timeout (seconds) for the streaming git transport
    /// (upload-pack / receive-pack / v2). Bounds a hung or pathologically slow
    /// `git` subprocess so a stalled-but-connected SSH client can't hold a
    /// connection + process indefinitely. 0 disables the bound (default: 300).
    /// Mirrors the HTTP transport's `git_stream_timeout_secs`.
    pub git_stream_timeout_secs: u64,
    /// Idle timeout (seconds) layered *on top of* the wall-clock bound: the
    /// git stream is killed if it makes no read/write progress for this long,
    /// even while still under the wall-clock budget. Catches a **slow-drip**
    /// push/fetch that dribbles a byte at a time to pin a `git` subprocess +
    /// connection. 0 disables the idle watchdog (default: 30). See
    /// [`rg_git::io_timeout::IdleTimeout`].
    pub git_idle_timeout_secs: u64,
    /// The process-wide graceful-shutdown signal, when the embedder has one.
    ///
    /// `plombir-git serve` fans a single `watch` channel out to the HTTP server
    /// and every background worker; this transport used to be the one consumer
    /// it never reached, so a `SIGTERM` cut an SSH push mid-objects while the
    /// same push over HTTP was drained (card_5317e172fd25). `None` for a
    /// standalone start or a test — the server then runs until its listener
    /// dies, exactly as before.
    pub shutdown: Option<tokio::sync::watch::Receiver<bool>>,
    /// How long a stopping server waits for its in-flight git sessions before
    /// disconnecting whoever is left. Mirrors the HTTP transport's
    /// `shutdown_grace_secs`, and for the same reason: the process is on a
    /// stopwatch, so the drain has to be bounded.
    pub shutdown_grace_secs: u64,
    /// Post-push automation (CI trigger, webhook fan-out, open-PR head-SHA
    /// refresh, auto-merge / merge-queue evaluation) run after an accepted
    /// `git-receive-pack`.
    ///
    /// The identical hooks the Smart-HTTP transport runs — they were private to
    /// `rg-http` until card_b4fefeee8abf, so a push over SSH silently ran none
    /// of them. `None` disables the hooks (no automation configured); the push
    /// itself still succeeds.
    pub post_push: Option<Arc<rg_core::push_hooks::PostPushContext>>,
    /// What `git-lfs-authenticate` needs to send an SSH remote's LFS traffic to
    /// the HTTP side. `None` turns the command into a refusal that says how to
    /// configure the instance; git itself is unaffected.
    pub lfs: Option<SshLfsConfig>,
    /// The repository storage budget `git-lfs-transfer` uploads are held to —
    /// the one the HTTP LFS API enforces, so the two doors refuse alike.
    pub storage_limits: rg_core::storage_quota::StorageLimits,
}

/// Git LFS for clones made from the SSH address.
///
/// LFS objects travel over HTTP whatever the remote is. git-lfs asks the SSH
/// remote, with `git-lfs-authenticate <path> <operation>`, where that HTTP
/// endpoint is and which header to present to it. Without an answer it guesses
/// `https://<ssh host>/<path>/info/lfs` — no port, always HTTPS — which on most
/// instances is nowhere (card_d8d274ed134d).
pub struct SshLfsConfig {
    /// The instance's public HTTP(S) URL (`[server].external_url`): the SSH
    /// port has no request `Host` to fall back on, so this is the only honest
    /// source for the endpoint the client is sent to.
    pub external_url: String,
    /// The secret LFS action URLs are signed with (the instance JWT secret).
    /// The HTTP side verifies the credential minted here with the same key.
    pub signing_secret: String,
}

/// Shared state passed to every SshHandler.
struct SharedState {
    repo_root: Arc<PathBuf>,
    db: Arc<DatabaseConnection>,
    /// See [`SshServerConfig::db_write`].
    db_write: Arc<DatabaseConnection>,
    instance_settings: rg_core::instance::InstanceSettingsCache,
    /// Wall-clock bound (seconds) applied around each git streaming handler.
    /// 0 = disabled. See [`SshServerConfig::git_stream_timeout_secs`].
    git_stream_timeout_secs: u64,
    /// Idle bound (seconds) applied to the git stream itself via
    /// [`IdleTimeout`]. 0 = disabled. See
    /// [`SshServerConfig::git_idle_timeout_secs`].
    git_idle_timeout_secs: u64,
    /// Post-push hooks shared with the HTTP transport. See
    /// [`SshServerConfig::post_push`].
    post_push: Option<Arc<rg_core::push_hooks::PostPushContext>>,
    /// See [`SshServerConfig::lfs`].
    lfs: Option<SshLfsConfig>,
    /// Where `git-lfs-transfer` reads and writes objects: the instance blob
    /// store the HTTP LFS API uses, built from the same repository root.
    blob_storage: Arc<dyn rg_core::blob_storage::BlobStorage>,
    /// See [`SshServerConfig::storage_limits`].
    storage_limits: rg_core::storage_quota::StorageLimits,
    /// The `git-lfs-transfer` sessions, counted like the sessions that run a git
    /// process and apart from them.
    lfs_sessions: rg_core::git_sessions::GitSessionLimiter,
    /// The open pushes, from their `exec` on. See [`PlaceForPush`].
    open_pushes: rg_core::git_sessions::GitSessionLimiter,
    /// Every git session this server is currently streaming.
    ///
    /// The session runs detached — `exec_request` returns as soon as it is
    /// started, because russh needs the handler back — so without a tracker it
    /// is owned by nobody, and a `SIGTERM` severs a `git-receive-pack` in the
    /// middle of writing objects. This is what the shutdown path waits on
    /// before it lets russh disconnect anybody (card_5317e172fd25).
    ///
    /// Its own tracker rather than `rg_core::task_tracker::delivery_tracker()`:
    /// that one is process-global and holds the *aftermath* of a push (webhook,
    /// CI trigger), which has to outlive this transport and is drained once, by
    /// the supervisor, after both transports have stopped.
    git_sessions: rg_core::task_tracker::TaskTracker,
}

/// The Plombir Git SSH server — implements `russh::server::Server`.
struct SshServer {
    config: Arc<Config>,
    shared: Arc<SharedState>,
    id: usize,
    /// The process-wide stop signal, when the embedder fans one out.
    /// `None` for a standalone start or a test, which is why the wait goes
    /// through [`rg_core::task_tracker::wait_optional_shutdown`].
    shutdown: Option<tokio::sync::watch::Receiver<bool>>,
    /// How long a stopping server waits for its in-flight git sessions.
    shutdown_grace: std::time::Duration,
    /// What one client may hold of this listener.
    limits: ConnectionLimits,
    /// Open connections per source, for `limits.per_source`.
    connections: ConnectionsBySource,
}

/// Wait for the git sessions this server is streaming, bounded by `grace`.
///
/// `true` when they all finished, `false` when the window ran out with work
/// still in flight — which is the moment the caller stops being polite and lets
/// russh disconnect whoever is left.
///
/// Closing first is what makes the wait terminate: `TaskTracker::wait` resolves
/// once the tracker is closed *and* empty, so an open tracker would sit there
/// until the timeout even with nothing running. A tracker that is already empty
/// is not waited on at all, so an idle server stops immediately instead of
/// pausing for the grace window on every restart.
async fn drain_git_sessions(
    sessions: &rg_core::task_tracker::TaskTracker,
    grace: std::time::Duration,
) -> bool {
    sessions.close();
    if sessions.is_empty() {
        return true;
    }
    tokio::time::timeout(grace, sessions.wait()).await.is_ok()
}

/// Ensure an SSH host key exists at `path`, generating a fresh ed25519 key
/// (written as a PKCS#8 PEM, mode 0600) on first start when the file is
/// missing. This makes zero-config startup possible, mirroring Gitea.
fn ensure_host_key(path: &std::path::Path) -> Result<()> {
    if path.exists() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            // Owner-only: this runs on a first start, so the directory is one
            // the server is making rather than one an operator chose, and what
            // it is being made for is the instance's SSH host private key.
            rg_core::platform::fs::create_dir_all_owner_only(parent).map_err(|e| {
                anyhow::anyhow!(rg_core::platform::fs::describe_path_error(
                    "SSH host key directory",
                    parent,
                    &e,
                    "point `--host-key` / `[server].host_key` at a directory the server can write to",
                ))
            })?;
        }
    }
    let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)
        .context("failed to generate ed25519 host key")?;
    let pem = key
        .to_openssh(LineEnding::LF)
        .context("failed to encode generated host key")?;
    let created = write_new_host_key(path, pem.as_bytes()).map_err(|e| {
        anyhow::anyhow!(rg_core::platform::fs::describe_path_error(
            "SSH host key",
            path,
            &e,
            "the server generates the key on first start and needs write access to its directory",
        ))
    })?;
    if created {
        tracing::info!(path = ?path, "generated new SSH host key (ed25519)");
    } else {
        // The `path.exists()` above and the creation below cannot be one step,
        // so a second start of the same instance can appear in between. It has
        // generated a key of its own by now; keeping the one already on disk is
        // what makes both processes agree on a single host identity.
        tracing::info!(
            path = ?path,
            "another start generated the SSH host key first; keeping the key already on disk"
        );
    }
    Ok(())
}

/// Persist a freshly generated host key, reporting whether this call is the one
/// that created it.
///
/// Owner-only from its first byte, and never an overwrite. A plain
/// `std::fs::write` gets both wrong for this file in particular: it creates
/// under the ambient `umask` (`0644` on a stock host) and leaves narrowing to a
/// separate `chmod`, and the key that would be exposed is the instance's SSH
/// identity — anyone who can read it can answer as this host to every client
/// that has already accepted its fingerprint. The `chmod` is also the step a
/// crash, a `SIGKILL` or a full disk gets to skip, and nothing later takes that
/// back: `ensure_host_key` returns early once the file exists, so a key born
/// `0644` stays `0644` for the life of the instance.
///
/// See [`rg_core::platform::fs::create_new_owner_only`] for why the mode
/// belongs to the `open(2)` and why an existing file is refused rather than
/// replaced.
fn write_new_host_key(path: &std::path::Path, pem: &[u8]) -> std::io::Result<bool> {
    use std::io::Write;

    let mut file = match rg_core::platform::fs::create_new_owner_only(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
        Err(error) => return Err(error),
    };
    file.write_all(pem)?;
    // A host key that reached the page cache but not the disk is a key the next
    // boot does not have, while every client that connected in between has
    // accepted its fingerprint.
    file.sync_all()?;
    Ok(true)
}

/// Fail loudly *before* handing the path to russh when the host key is not a
/// readable regular file.
///
/// Both failure modes are one-way tickets to an unhelpful message otherwise:
/// a bind-mount whose source file was missing leaves a **directory** behind
/// (russh then reports a parse failure), and a key owned by a different uid —
/// the norm for a container, whose `plombir-git` user is not the host's
/// `plombir-git` user — surfaces as a bare `Permission denied (os error 13)`
/// with no clue which uid to chown to.
fn check_host_key_readable(path: &std::path::Path) -> Result<()> {
    let metadata = std::fs::metadata(path).map_err(|e| {
        anyhow::anyhow!(rg_core::platform::fs::describe_path_error(
            "SSH host key",
            path,
            &e,
            "point `--host-key` / `[server].host_key` at an existing OpenSSH private key",
        ))
    })?;
    if metadata.is_dir() {
        anyhow::bail!(
            "SSH host key path `{}` is a directory, not a file — a Docker bind-mount \
             likely auto-created it because the source file was missing; remove the directory \
             and let the server generate a key there, or bind-mount an existing key file",
            path.display()
        );
    }
    // `File::open` on a directory succeeds on Linux, so this check must come
    // after the is_dir() one to be meaningful.
    std::fs::File::open(path).map_err(|e| {
        anyhow::anyhow!(rg_core::platform::fs::describe_path_error(
            "SSH host key",
            path,
            &e,
            "the host key must be readable by the server process (mode 0600, owned by it)",
        ))
    })?;
    // "this process can read it" was as far as the promise in the name went,
    // and the two are not the same question: a host key another local account
    // can read lets that account impersonate this server to every git client
    // that has already trusted its fingerprint. `ensure_host_key` generates the
    // key `0600`, so only a key supplied from outside — a bind-mount, a restore,
    // a hand-copied file — can arrive wider than that. OpenSSH refuses the same
    // file for the same reason.
    rg_core::platform::fs::ensure_owner_only(path, "SSH host key")?;
    Ok(())
}

/// What one client may hold of this listener (card_b14a241b1e18).
///
/// Before these, russh's defaults were the only bounds: a connection that
/// never authenticated held its slot for the 600 s inactivity timeout, one
/// address could open as many as it liked, and one authenticated connection
/// could multiplex any number of session channels, each with an `exec` behind
/// it.
#[derive(Debug, Clone, Copy)]
struct ConnectionLimits {
    /// From accept to a successful authentication, SSH version exchange and
    /// key exchange included. Long enough for a person to type a key
    /// passphrase; far shorter than russh's 600 s.
    pre_auth: std::time::Duration,
    /// Connections one source ([`rg_core::net::abuse_source`]) may hold open at
    /// once, authenticated or not. A CI farm behind one NAT fits; a single host
    /// opening connection after connection does not.
    per_source: usize,
    /// Session channels one connection may hold open at once, waiting for an
    /// `exec` or running one. `ssh` multiplexing and git use a handful.
    channels: usize,
}

const CONNECTION_LIMITS: ConnectionLimits = ConnectionLimits {
    pre_auth: std::time::Duration::from_secs(60),
    per_source: 32,
    channels: 16,
};

/// Open connections per source, for [`ConnectionLimits::per_source`].
#[derive(Clone, Default)]
struct ConnectionsBySource(Arc<std::sync::Mutex<HashMap<std::net::IpAddr, usize>>>);

impl ConnectionsBySource {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<std::net::IpAddr, usize>> {
        // Only additions and subtractions happen under it; a poisoned lock
        // still holds the truth.
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A place for one more connection from `peer`, or `None` when its
    /// source already holds `max`.
    fn try_open(&self, peer: std::net::IpAddr, max: usize) -> Option<ConnectionSlot> {
        let source = rg_core::net::abuse_source(peer);
        let mut open = self.lock();
        let held = open.entry(source).or_insert(0);
        if *held >= max {
            return None;
        }
        *held += 1;
        Some(ConnectionSlot {
            sources: self.clone(),
            source,
        })
    }
}

/// The pause after a failed `accept()`: this at first, doubled by every failure
/// in a row up to [`ACCEPT_PAUSE_MAX`].
const ACCEPT_PAUSE: std::time::Duration = std::time::Duration::from_millis(100);
const ACCEPT_PAUSE_MAX: std::time::Duration = std::time::Duration::from_secs(5);
/// A listener that has failed works again once `accept()` has waited this long
/// for a client without failing.
const ACCEPT_RECOVERED: std::time::Duration = std::time::Duration::from_secs(1);

/// A connection that sends what is written to it at once: an answer over SSH is
/// many small writes, and TCP would hold each back until the one before it is
/// acknowledged.
///
/// russh does this for the sockets it accepts itself, if its `nodelay` is set. These
/// are accepted here.
async fn accept(
    listener: &tokio::net::TcpListener,
) -> std::io::Result<(tokio::net::TcpStream, std::net::SocketAddr)> {
    let (socket, peer) = listener.accept().await?;
    if let Err(error) = socket.set_nodelay(true) {
        tracing::debug!(%peer, %error, "cannot turn off the delay of small writes");
    }
    Ok((socket, peer))
}

/// The next connection from `accept`, through the failures that pass.
///
/// `accept()` fails for reasons that are not the listener's: the client hung up
/// while it was queued, or the process or the machine is out of descriptors or
/// memory. Each of them used to end the SSH server until the next restart
/// (card_fe9146a4f067). A client that hung up is passed over; after anything
/// else the listener is tried again, ever more rarely, and
/// [`rg_core::ssh_state`] says that SSH is down until it works. Only a socket
/// that no longer listens ends the server.
async fn next_connection<T, F>(mut accept: impl FnMut() -> F) -> std::io::Result<T>
where
    F: std::future::Future<Output = std::io::Result<T>>,
{
    use std::io::ErrorKind;

    let mut pause = ACCEPT_PAUSE;
    let mut failing = false;
    let recovered = || {
        tracing::info!("the SSH server accepts connections again");
        rg_core::ssh_state::listening();
    };
    loop {
        let accepted = if failing {
            match tokio::time::timeout(ACCEPT_RECOVERED, accept()).await {
                Ok(accepted) => accepted,
                Err(_nobody_came) => {
                    recovered();
                    failing = false;
                    pause = ACCEPT_PAUSE;
                    continue;
                }
            }
        } else {
            accept().await
        };
        let error = match accepted {
            Ok(connection) => {
                if failing {
                    recovered();
                }
                return Ok(connection);
            }
            Err(error) => error,
        };
        match error.kind() {
            ErrorKind::ConnectionAborted | ErrorKind::ConnectionReset | ErrorKind::Interrupted => {
                tracing::debug!(%error, "an SSH client left before it was accepted");
                continue;
            }
            // What `accept()` says of a socket that is not listening.
            ErrorKind::InvalidInput => return Err(error),
            _ => {}
        }
        if !failing {
            tracing::error!(%error, "the SSH server cannot accept connections; trying again");
            rg_core::ssh_state::down(format!("cannot accept connections: {error}"));
            failing = true;
        }
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(ACCEPT_PAUSE_MAX);
    }
}

/// One open connection. Dropping it gives the place back.
struct ConnectionSlot {
    sources: ConnectionsBySource,
    source: std::net::IpAddr,
}

impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        let mut open = self.sources.lock();
        if let std::collections::hash_map::Entry::Occupied(mut held) = open.entry(self.source) {
            *held.get_mut() -= 1;
            if *held.get() == 0 {
                held.remove();
            }
        }
    }
}

/// What a connection is held open for.
///
/// A client that answers [`KEEPALIVE`] never goes silent, so russh's inactivity
/// timeout no longer ends the connection of one that wants nothing: a forgotten
/// `ControlMaster`, a bare `ssh -N`. Such a connection held one of its source's
/// places ([`ConnectionLimits::per_source`]) for ever (W9E-R1).
struct ConnectionUse(std::sync::Mutex<InUse>);

struct InUse {
    /// `exec`s whose git session is still running.
    running: usize,
    /// When the last `exec` was asked for or ended; at first, when the client
    /// connected.
    last: tokio::time::Instant,
}

impl Default for ConnectionUse {
    fn default() -> Self {
        Self(std::sync::Mutex::new(InUse {
            running: 0,
            last: tokio::time::Instant::now(),
        }))
    }
}

impl ConnectionUse {
    fn lock(&self) -> std::sync::MutexGuard<'_, InUse> {
        // Only plain assignments happen under it; a poisoned lock still holds
        // the truth.
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn running(&self) -> usize {
        self.lock().running
    }

    fn touch(&self) {
        self.lock().last = tokio::time::Instant::now();
    }

    /// Returns once nothing has run on the connection for `window`.
    async fn unused_for(&self, window: std::time::Duration) {
        loop {
            let now = tokio::time::Instant::now();
            let until = {
                let in_use = self.lock();
                if in_use.running > 0 {
                    // Whenever that ends, it is after now.
                    now + window
                } else {
                    in_use.last + window
                }
            };
            if until <= now {
                return;
            }
            tokio::time::sleep_until(until).await;
        }
    }
}

/// The client of a fetch closed its channel, or its connection ended.
#[derive(Debug)]
struct ClientGone;

impl std::fmt::Display for ClientGone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the client went away")
    }
}

impl std::error::Error for ClientGone {}

/// Counts a running `exec` against its connection's channel budget until the
/// git session behind it ends.
struct LiveExec(Arc<ConnectionUse>);

impl LiveExec {
    fn start(connection: &Arc<ConnectionUse>) -> Self {
        connection.lock().running += 1;
        Self(Arc::clone(connection))
    }
}

impl Drop for LiveExec {
    fn drop(&mut self) {
        let mut in_use = self.0.lock();
        in_use.running -= 1;
        in_use.last = tokio::time::Instant::now();
    }
}

impl SshServer {
    /// Create a new SSH server from configuration.
    /// Loads the host key and validates the key file permissions.
    pub fn new(ssh_config: SshServerConfig) -> Result<Self> {
        ensure_host_key(&ssh_config.host_key_path)?;
        check_host_key_readable(&ssh_config.host_key_path)?;
        let host_key = load_secret_key(&ssh_config.host_key_path, None).with_context(|| {
            format!(
                "failed to load SSH host key {}",
                ssh_config.host_key_path.display()
            )
        })?;

        // No blanket delay on a rejected authentication request. russh applies
        // `auth_rejection_time` to *every* `Auth::Reject`, and OpenSSH offers
        // each key in the agent and `~/.ssh/id_*` in turn: a client whose own
        // key came sixth waited six seconds before every connection — and an
        // LFS push over SSH opens several (card_3bd390bcff70). An unknown key is
        // not a guess anybody can improve on, so it costs nothing; the password
        // door, where a delay does slow guessing, keeps its second explicitly
        // (`PASSWORD_REJECTION_FLOOR`).
        let config = Config {
            auth_rejection_time: std::time::Duration::ZERO,
            auth_rejection_time_initial: Some(std::time::Duration::ZERO),
            keys: vec![host_key],
            keepalive_interval: Some(KEEPALIVE),
            // An unanswered question closes nothing by itself: that is left to
            // russh's inactivity timeout.
            keepalive_max: 0,
            ..Default::default()
        };

        let blob_storage: Arc<dyn rg_core::blob_storage::BlobStorage> = Arc::new(
            rg_core::blob_storage::instance_blob_storage(&ssh_config.repo_root),
        );
        let shared = Arc::new(SharedState {
            blob_storage,
            storage_limits: ssh_config.storage_limits,
            lfs_sessions: rg_core::git_sessions::GitSessionLimiter::new(
                LFS_SESSIONS,
                LFS_SESSIONS_PER_ACCOUNT,
            ),
            open_pushes: rg_core::git_sessions::GitSessionLimiter::new(
                OPEN_PUSHES,
                OPEN_PUSHES_PER_ACCOUNT,
            ),
            repo_root: Arc::new(ssh_config.repo_root),
            db_write: Arc::new(ssh_config.db_write),
            db: Arc::new(ssh_config.db),
            instance_settings: ssh_config.instance_settings,
            git_stream_timeout_secs: ssh_config.git_stream_timeout_secs,
            git_idle_timeout_secs: ssh_config.git_idle_timeout_secs,
            post_push: ssh_config.post_push,
            lfs: ssh_config.lfs,
            git_sessions: rg_core::task_tracker::TaskTracker::new(),
        });

        Ok(Self {
            config: Arc::new(config),
            shared,
            id: 0,
            limits: CONNECTION_LIMITS,
            connections: ConnectionsBySource::default(),
            shutdown: ssh_config.shutdown,
            shutdown_grace: std::time::Duration::from_secs(ssh_config.shutdown_grace_secs),
        })
    }

    /// Run the SSH server on the given address. Blocks until the server stops.
    pub async fn run(&mut self, listen_addr: &str) -> Result<()> {
        let addr: std::net::SocketAddr = listen_addr
            .parse()
            .with_context(|| format!("invalid listen address: {}", listen_addr))?;

        // Keep address-based production startup and the pre-bound harness on
        // one lifecycle path. Calling russh's `run_on_address` directly here
        // used to bypass the only shutdown select and session drain below.
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .with_context(|| format!("failed to bind SSH listener at {listen_addr}"))?;
        self.run_on_listener(&listener).await
    }

    /// Run on a listener that the caller has already bound.
    ///
    /// Returns when the listener dies or when the embedder asks the process to
    /// stop — and in the second case only after the in-flight git sessions have
    /// been given the grace window. The caller is expected to *await* this, so
    /// the answer means "this transport has stopped touching the database".
    async fn run_on_listener(&mut self, listener: &tokio::net::TcpListener) -> Result<()> {
        let listen_addr = listener
            .local_addr()
            .context("failed to read bound SSH listener address")?;

        tracing::info!(%listen_addr, "Starting SSH server");
        rg_core::ssh_state::listening();

        // Read out before the accept loop borrows `self` for the server's
        // lifetime.
        let config = self.config.clone();
        let sessions = self.shared.git_sessions.clone();
        let grace = self.shutdown_grace;
        let mut shutdown = self.shutdown.clone();
        let (disconnect_all, _) = tokio::sync::broadcast::channel::<String>(1);

        let server = self.accept_connections(config, listener, disconnect_all.clone());
        tokio::pin!(server);

        tokio::select! {
            result = &mut server => return result.context("SSH server error"),
            () = rg_core::task_tracker::wait_optional_shutdown(&mut shutdown) => {}
        }

        // The order matters. russh's own shutdown stops the accept loop *and*
        // disconnects every live session at once, so asking for it first would
        // cut exactly the push this drain exists to protect. Drain first, then
        // disconnect whatever outlasted the window.
        tracing::info!(
            grace_secs = grace.as_secs(),
            "shutdown signal received — draining in-flight git SSH sessions"
        );
        if drain_git_sessions(&sessions, grace).await {
            tracing::info!("in-flight git SSH sessions drained on shutdown");
        } else {
            tracing::warn!(
                grace_secs = grace.as_secs(),
                "git SSH sessions did not finish within the grace window — disconnecting"
            );
        }
        if disconnect_all
            .send("server is shutting down".to_string())
            .is_err()
        {
            // Nobody listening: the accept loop and every session are gone.
            tracing::debug!("no SSH connection left to disconnect");
        }
        // Bounded too: the accept loop returns once it sees the broadcast, but
        // a wedged peer must not hold the process open past the window the
        // operator configured.
        match tokio::time::timeout(grace, server).await {
            Ok(result) => result.context("SSH server error")?,
            Err(_) => tracing::warn!("SSH server did not stop within the grace window"),
        }
        Ok(())
    }

    /// Accept connections until `disconnect_all` fires, serving each one with
    /// russh's [`russh::server::run_stream`] under [`ConnectionLimits`].
    ///
    /// russh's own `run_on_socket` loop offers no hook between accept and
    /// authentication, which is exactly where the per-source connection bound
    /// and the pre-authentication deadline have to sit. This is that loop with
    /// those two added; the disconnect-on-shutdown half is unchanged.
    async fn accept_connections(
        &mut self,
        config: Arc<Config>,
        listener: &tokio::net::TcpListener,
        disconnect_all: tokio::sync::broadcast::Sender<String>,
    ) -> std::io::Result<()> {
        let mut stop = disconnect_all.subscribe();
        loop {
            let (socket, peer) = tokio::select! {
                _ = stop.recv() => return Ok(()),
                accepted = next_connection(|| accept(listener)) => accepted?,
            };
            let Some(slot) = self.connections.try_open(peer.ip(), self.limits.per_source) else {
                tracing::warn!(
                    %peer,
                    max = self.limits.per_source,
                    "SSH connection refused: this source already holds as many as it may"
                );
                drop(socket);
                continue;
            };
            let handler = russh::server::Server::new_client(self, Some(peer));
            let authenticated = Arc::clone(&handler.authenticated);
            let connection_use = Arc::clone(&handler.connection_use);
            let unused_limit = config.inactivity_timeout;
            let config = Arc::clone(&config);
            let mut disconnect = disconnect_all.subscribe();
            let pre_auth = self.limits.pre_auth;

            tokio::spawn(async move {
                let _slot = slot;
                let deadline = tokio::time::Instant::now() + pre_auth;
                // The version and key exchange run inside the deadline too: a
                // peer that never sends its version line holds a slot just the
                // same.
                let mut session = match tokio::time::timeout_at(
                    deadline,
                    russh::server::run_stream(config, socket, handler),
                )
                .await
                {
                    Ok(Ok(session)) => session,
                    Ok(Err(error)) => {
                        tracing::debug!(%peer, ?error, "SSH connection setup failed");
                        return;
                    }
                    Err(_) => {
                        tracing::info!(%peer, "SSH connection dropped: no handshake before the deadline");
                        return;
                    }
                };
                let handle = session.handle();
                let unauthenticated_at_deadline = async {
                    tokio::time::sleep_until(deadline).await;
                    if authenticated.load(std::sync::atomic::Ordering::SeqCst) {
                        std::future::pending::<()>().await;
                    }
                };

                let unused = async {
                    match unused_limit {
                        Some(window) => connection_use.unused_for(window).await,
                        None => std::future::pending().await,
                    }
                };

                tokio::select! {
                    reason = disconnect.recv() => {
                        if handle
                            .disconnect(
                                russh::Disconnect::ByApplication,
                                reason.unwrap_or_default(),
                                String::new(),
                            )
                            .await
                            .is_err()
                        {
                            tracing::debug!(%peer, "failed to send the SSH disconnect message");
                        }
                    }
                    result = &mut session => {
                        if let Err(error) = result {
                            if error.is_the_clients_doing() {
                                tracing::debug!(%peer, %error, "SSH connection ended early");
                            } else {
                                tracing::error!(%peer, %error, "SSH session error");
                            }
                        }
                    }
                    () = unused => {
                        tracing::debug!(%peer, "SSH connection closed: nothing has run on it");
                        if handle
                            .disconnect(
                                russh::Disconnect::ByApplication,
                                "nothing has run on this connection for a while".to_string(),
                                String::new(),
                            )
                            .await
                            .is_err()
                        {
                            tracing::debug!(%peer, "failed to send the SSH disconnect message");
                        }
                        // Its place is given back with its socket.
                        if let Err(error) = session.await {
                            tracing::debug!(%peer, %error, "SSH connection ended early");
                        }
                    }
                    () = unauthenticated_at_deadline => {
                        tracing::info!(
                            %peer,
                            secs = pre_auth.as_secs(),
                            "SSH connection dropped: not authenticated before the deadline"
                        );
                        if handle
                            .disconnect(
                                russh::Disconnect::ByApplication,
                                "authentication timed out".to_string(),
                                String::new(),
                            )
                            .await
                            .is_err()
                        {
                            tracing::debug!(%peer, "failed to send the SSH disconnect message");
                        }
                    }
                }
            });
        }
    }
}

impl russh::server::Server for SshServer {
    type Handler = SshHandler;

    fn new_client(&mut self, peer: Option<std::net::SocketAddr>) -> Self::Handler {
        let handler = SshHandler {
            shared: self.shared.clone(),
            id: self.id,
            peer,
            channels: HashMap::new(),
            fetches: HashMap::new(),
            limits: self.limits,
            authenticated: Arc::default(),
            connection_use: Arc::default(),
            authenticated_identity: None,
            git_protocol_version: "1".to_string(),
            auth_attempts: 0,
            rejected_publickeys: 0,
            password_attempts: 0,
            unsigned_key_offers: 0,
        };
        self.id += 1;
        handler
    }
}

/// russh Handler implementation for Plombir Git.
/// One SshHandler per client connection.
struct SshHandler {
    shared: Arc<SharedState>,
    id: usize,
    /// Client address, recorded against rejected password attempts so a run of
    /// failures in `login_log` names where it came from.
    peer: Option<std::net::SocketAddr>,
    /// Session channels the client has opened and not yet handed to a git
    /// process, keyed by id. One connection may carry several (`ssh`
    /// multiplexing does exactly that), and the exec on a channel has to stream
    /// over THAT channel — a single slot would hand an exec the channel opened
    /// last, and the next exec none at all.
    channels: HashMap<ChannelId, Channel<Msg>>,
    /// The fetches of this connection, by channel. Dropping one, or the handler
    /// with all of them, tells its session that nobody waits for it any more.
    fetches: HashMap<ChannelId, tokio::sync::oneshot::Sender<()>>,
    /// The listener's bounds; this handler enforces the channel budget.
    limits: ConnectionLimits,
    /// Set once authentication succeeds; the accept loop's pre-auth deadline
    /// reads it.
    authenticated: Arc<std::sync::atomic::AtomicBool>,
    /// The `exec`s on this connection whose git session is still running — they
    /// count against the channel budget once their channel has left
    /// `channels` — and since when there is none.
    connection_use: Arc<ConnectionUse>,
    /// Repository-scoped identity resolved during authentication.
    authenticated_identity: Option<AuthenticatedIdentity>,
    /// Git protocol version requested by the client (default: "1").
    /// Set to "2" when the client sends GIT_PROTOCOL=version=2 via env_request.
    git_protocol_version: String,
    /// Authentication requests this connection has made so far, of any method.
    /// A rejected password costs [`PASSWORD_REJECTION_FLOOR`] unless it was the
    /// connection's first request — the contract russh's own
    /// `auth_rejection_time_initial` gave it before the delay moved here.
    auth_attempts: u32,
    /// Public keys this connection offered that no account or deploy key holds.
    /// Logged once — on the accept, or when the connection ends without one —
    /// rather than once per key, so a client with a full agent leaves one line.
    rejected_publickeys: u32,
    /// Passwords this connection tried.
    password_attempts: u32,
    /// Registered public keys it asked about and gave no valid signature for. The
    /// answer tells whoever asks that the key opens something here.
    unsigned_key_offers: u32,
}

/// What a rejected SSH password costs from a connection's second
/// authentication request on: the brute-force brake that used to be russh's
/// `auth_rejection_time`, kept on the one door where guessing is possible.
const PASSWORD_REJECTION_FLOOR: std::time::Duration = std::time::Duration::from_secs(1);

impl Drop for SshHandler {
    fn drop(&mut self) {
        if self.authenticated_identity.is_some() {
            return;
        }
        // One line however many attempts, and none for a scanner that made none.
        // The names tried are not in it: nobody here may have them, and a
        // password typed as a name would be. The login history has them.
        if self.rejected_publickeys + self.password_attempts + self.unsigned_key_offers > 0 {
            tracing::warn!(
                peer = ?self.peer,
                password_attempts = self.password_attempts,
                rejected_publickeys = self.rejected_publickeys,
                unsigned_key_offers = self.unsigned_key_offers,
                "SSH connection ended without authenticating"
            );
        }
    }
}

/// What a push into a server under maintenance is told.
const PUSH_UNDER_MAINTENANCE: &str =
    "Instance is in maintenance mode. SSH push is disabled; read-only access only.";

const PUSH_TO_A_FORMER_ADDRESS: &str =
    "The repository was renamed or moved while the push was under way. Nothing was written; \
     push to its present address.";

/// Where the refs of a push are written, and what it may do there.
struct PlaceOfPush {
    directory: PathBuf,
    /// The repository stays there for as long as this is held.
    lock: rg_core::operation_lock::OperationLock,
    policy: PushPolicy,
}

/// A push whose channel is open: the questions its `exec` was admitted by, asked
/// again when all of it has been read (card_d0cf6b7ec459).
///
/// Between the two the client runs its `pre-push` hook and sends its pack, which
/// takes hours when Git LFS uploads from the hook. The HTTP transport asks twice
/// for the same reason, around the arrival of the body.
struct OpenPush {
    shared: Arc<SharedState>,
    identity: AuthenticatedIdentity,
    repo_path: String,
    /// The repository the push was opened on. Its path may come to name another
    /// one.
    repo_id: i64,
}

impl std::fmt::Debug for OpenPush {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenPush")
            .field("identity", &self.identity)
            .field("repo_path", &self.repo_path)
            .field("repo_id", &self.repo_id)
            .finish_non_exhaustive()
    }
}

impl OpenPush {
    /// Keep the repository of the push where it is, and answer what the push may do
    /// there now, or why nothing any more, in words for the pusher. An error is the
    /// server's failure.
    ///
    /// Nobody renames, moves or deletes the repository while the lock is held, so its
    /// directory stays its own.
    async fn kept_in_place(&self) -> Result<std::result::Result<PlaceOfPush, String>> {
        let kept = rg_core::repo::service::keep_storage_for_upload(
            &self.shared.db,
            &self.shared.repo_root,
            self.repo_id,
        );
        let place = match kept.await {
            Ok(place) => place,
            Err(error) => {
                let told = rg_core::error::client_facing_message(&error);
                let Some(told) = told else {
                    return Err(error.context("the repository could not be kept in place"));
                };
                tracing::warn!(
                    error = %format!("{error:#}"),
                    repo_path = %self.repo_path,
                    "SSH push refused: its repository could not be kept in place"
                );
                return Ok(Err(told));
            }
        };
        match self.policy(&place.owner, &place.name).await {
            Ok(policy) => Ok(Ok(PlaceOfPush {
                directory: self
                    .shared
                    .repo_root
                    .join(&place.owner)
                    .join(format!("{}.git", place.name)),
                lock: place.lock,
                policy,
            })),
            Err(GitServiceError::ServerUnavailable(error)) => {
                Err(error.context("the push could not be authorized again"))
            }
            Err(error) => {
                tracing::warn!(
                    error = %error.log_detail(),
                    class = %error.class(),
                    identity = ?self.identity,
                    repo_path = %self.repo_path,
                    "SSH push refused: what let it in is gone since it began"
                );
                Ok(Err(error.client_message().to_string()))
            }
        }
    }

    /// What the push may do in its repository, which is `owner`/`name` now.
    async fn policy(
        &self,
        owner: &str,
        name: &str,
    ) -> std::result::Result<PushPolicy, GitServiceError> {
        let db = &*self.shared.db;
        let service = "git-receive-pack";
        let address = format!("{owner}/{name}.git");
        let repo = authorize_git_service(db, service, &address, Some(&self.identity)).await?;
        if repo.id != self.repo_id {
            return Err(GitServiceError::RepositoryNotFound);
        }
        let opened = parse_repo_owner_name(&self.repo_path).ok();
        if opened != Some((owner.to_owned(), name.to_owned())) {
            return Err(GitServiceError::NotOffered(PUSH_TO_A_FORMER_ADDRESS));
        }
        if self.shared.instance_settings.get(db).await.maintenance_mode {
            return Err(GitServiceError::NotOffered(PUSH_UNDER_MAINTENANCE));
        }
        load_push_policy(&self.shared, repo.id, &self.identity).await
    }
}

/// Receive a push and write it to its repository, whose directory was `opened` when it
/// was let in.
///
/// It arrives in its client's time, and nothing of it is in the repository meanwhile,
/// which can be renamed. Then the repository is kept in place until the refs are
/// written, not until the client has heard of it. If the time of the push is up before
/// that, the step that still writes keeps it.
async fn receive_push(
    served: &rg_core::repo::reading::ServedDirectory,
    stream: &mut IdleTimeout<ChannelStream<Msg>>,
    policy: PushPolicy,
    push: &OpenPush,
    applied: &AppliedRefUpdates,
    session: &PlaceForPush,
) -> Result<ReceivePackOutcome> {
    let staging = rg_core::staging::StagingArea::GitRequests.path_in(&push.shared.repo_root);
    let find_room = || {
        let room = &rg_core::git_sessions::GitBodyRoom::global().pushes;
        let place = room.try_acquire(session.source);
        place.map_err(|saturated| saturated.client_message().to_string())
    };
    let idle_secs = push.shared.git_idle_timeout_secs;
    let mut arrived =
        ArrivedPush::receive(served, stream, &staging, &policy, idle_secs, find_room).await?;
    if arrived.is_pending() {
        if let Err(saturated) = session.take() {
            arrived.refuse(saturated.client_message().to_string());
        }
    }
    let place = if arrived.is_pending() {
        push.kept_in_place().await?.map(Some)
    } else {
        Ok(None)
    };
    let published = match place {
        Ok(Some(place)) => {
            let publish = arrived.publish(&place.directory, &place.policy, applied);
            place.lock.scope_with_steps(publish).await?
        }
        Ok(None) => arrived.publish(served.path(), &policy, applied).await?,
        Err(reason) => {
            arrived.refuse(reason);
            arrived.publish(served.path(), &policy, applied).await?
        }
    };
    Ok(published.report(stream).await)
}

/// The place of a push among the git sessions, taken when all of it is there: before
/// that no `git` runs for it, and it arrives in its client's time. The session holds it
/// to its end, past a handler that ran out of time, for its refs may still be moving.
struct PlaceForPush {
    source: Option<rg_core::git_sessions::SessionSource>,
    taken: std::sync::Mutex<Option<rg_core::git_sessions::GitSessionPermit>>,
}

impl PlaceForPush {
    fn of(source: Option<rg_core::git_sessions::SessionSource>) -> Self {
        Self {
            source,
            taken: std::sync::Mutex::default(),
        }
    }

    fn take(&self) -> std::result::Result<(), rg_core::git_sessions::GitSessionsSaturated> {
        let permit = rg_core::git_sessions::global().try_acquire(self.source)?;
        *self
            .taken
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(permit);
        Ok(())
    }
}

/// Per-push state the `git-receive-pack` branch needs beyond the byte stream:
/// the policy enforced before the refs move, and the repository the post-push
/// hooks are for.
struct ReceivePackContext {
    /// Loaded by the same function the HTTP transport calls — mirror, branch
    /// and tag protection, other people's LFS locks. The one that counts is loaded
    /// again when the push is all there.
    policy: PushPolicy,
    open: OpenPush,
    /// Pusher's user id, or `None` for a deploy key (protection rules treat an
    /// unidentified actor as "not on any allow-list").
    actor_id: Option<i64>,
    /// The LFS uploads into the repository: the push's own `pre-push` hook
    /// makes them, and the push is waited for as long as they go on.
    uploads: Arc<UploadActivity>,
    repo_id: i64,
}

/// What spoke for an account on this connection — and therefore what can take
/// the connection back.
///
/// The two arms are revoked by different acts, and that is the whole reason
/// they are told apart rather than folded into one nullable key id: a key is a
/// durable credential of its own, a password is what a session generation is
/// counted from.
#[derive(Clone, Debug)]
enum UserCredential {
    /// The SSH key row that matched. Revoked by deleting the key — and
    /// deliberately *not* by a password change: a registered key is a standing
    /// credential in its own right, the same way a personal access token is
    /// (see `rg_db::ops::user_ops::invalidate_sessions`).
    SshKey { key_id: i64 },
    /// A password, together with the `users.session_version` it was accepted
    /// under. A password reset or a `POST /users/logout` bumps that column, and
    /// a connection carrying the older generation stops being served.
    Password { session_version: i64 },
}

/// Who a session speaks for — and, just as importantly, *what row* said so.
///
/// The credential is carried rather than dropped because authentication
/// happens once and a connection carries any number of execs: without it the
/// only thing a later exec could re-read is the account, and a revoked key —
/// or a session the owner has since ended — would keep working for as long as
/// the connection stayed open.
#[derive(Clone, Debug)]
enum AuthenticatedIdentity {
    User {
        user_id: i64,
        credential: UserCredential,
    },
    /// A deploy key, named by its row alone: the repository it opens and
    /// whether it may write are re-read on every exec, so caching them here
    /// would only be a second, staler copy.
    DeployKey { key_id: i64 },
}

impl AuthenticatedIdentity {
    fn user_id(&self) -> Option<i64> {
        match self {
            Self::User { user_id, .. } => Some(*user_id),
            Self::DeployKey { .. } => None,
        }
    }

    fn deploy_key_id(&self) -> Option<i64> {
        match self {
            Self::User { .. } => None,
            Self::DeployKey { key_id } => Some(*key_id),
        }
    }
}

/// Reject an accepted SSH exec with a useful, sanitized git-facing failure.
///
/// `channel_failure` only says that the exec request itself was rejected; git
/// gets no stderr and normally reports an opaque SSH failure. Accepting the
/// exec and then sending stderr + exit-status 1 mirrors a short-lived command
/// that failed normally, which is both observable by humans and retryable by
/// automation. The internal error chain remains in the operator log only.
fn reject_git_exec(
    session: &mut Session,
    channel_id: ChannelId,
    error: &GitServiceError,
    identity: Option<&AuthenticatedIdentity>,
    service: &str,
    repo_path: &str,
) -> Result<(), HandlerError> {
    let detail = error.log_detail();
    let class = error.class();
    if error.is_server_failure() {
        tracing::error!(
            error = %detail,
            %class,
            ?identity,
            %service,
            %repo_path,
            "SSH git request failed before the git process could start"
        );
    } else {
        tracing::warn!(
            error = %detail,
            %class,
            ?identity,
            %service,
            %repo_path,
            "SSH git request rejected"
        );
    }

    session.channel_success(channel_id)?;
    session.extended_data(channel_id, 1, format!("{}\n", error.client_message()))?;
    session.exit_status_request(channel_id, 1)?;
    session.close(channel_id)?;
    Ok(())
}

impl Handler for SshHandler {
    type Error = HandlerError;

    // CRITICAL: Auth::Reject must include `partial_success: false` (pitfall #5)
    //
    // russh's `Auth::Reject` has a field `partial_success: bool`.
    // If this is `true`, the server tells the client "you partially succeeded,
    // try other methods". This can cause:
    //   - Infinite auth loops
    //   - Clients reporting "partial success" errors
    //   - Unexpected behavior where auth should have been a clear reject
    //
    // Always use `partial_success: false` unless you specifically implement
    // multi-method partial auth (which we don't).
    //
    // Also: `fingerprint()` REQUIRES `HashAlg::Sha256` argument.
    // Without it, the method signature doesn't match (it requires the alg).
    // The returned Fingerprint displays as "SHA256:<base64>" which is
    // the standard format for authorized_keys.

    async fn auth_none(&mut self, _user: &str) -> Result<Auth, Self::Error> {
        // OpenSSH's opening probe for the method list.
        self.auth_attempts += 1;
        Ok(Auth::reject())
    }

    /// Refuse a key no account or deploy key holds before the client signs.
    ///
    /// The default accepts every offer, so the client went on to sign with each
    /// key it holds before hearing "no": one agent confirmation, or one touch of
    /// a FIDO key, per key that was never registered here. The verdict on a key
    /// that *is* held — its owner's standing included — stays in
    /// [`Handler::auth_publickey`], after the signature proves possession.
    async fn auth_publickey_offered(
        &mut self,
        _user: &str,
        public_key: russh::server::PublicKeyOffer<'_>,
    ) -> Result<Auth, Self::Error> {
        self.auth_attempts += 1;
        use russh::keys::ssh_key;
        let fingerprint = public_key
            .public_key
            .fingerprint(ssh_key::HashAlg::Sha256)
            .to_string();
        let db = &*self.shared.db;
        let held = match rg_db::ops::ssh_key_ops::find_by_fingerprint(db, &fingerprint).await {
            Ok(Some(_)) => Ok(true),
            Ok(None) => rg_db::ops::deploy_key_ops::find_by_fingerprint(db, &fingerprint)
                .await
                .map(|key| key.is_some()),
            Err(error) => Err(error),
        };
        match held {
            Ok(true) => {
                self.unsigned_key_offers += 1;
                Ok(Auth::Accept)
            }
            Ok(false) => {
                self.rejected_publickeys += 1;
                tracing::debug!(%fingerprint, "SSH public key offered that nobody holds");
                Ok(Auth::reject())
            }
            Err(error) => {
                tracing::error!(error = %format!("{error:#}"), "DB error while checking an offered SSH key");
                Ok(Auth::reject())
            }
        }
    }

    async fn auth_publickey(
        &mut self,
        _user: &str,
        public_key: russh::server::VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        self.unsigned_key_offers = self.unsigned_key_offers.saturating_sub(1);
        let db = &*self.shared.db;

        // Compute SHA-256 fingerprint. ssh_key is a transitive dep of russh via
        // internal-russh-forked-ssh-key. The fingerprint() method returns a
        // Fingerprint that implements Display as "SHA256:<base64>".
        use russh::keys::ssh_key;
        let fp = public_key.public_key.fingerprint(ssh_key::HashAlg::Sha256);
        let fp_str = fp.to_string();
        tracing::debug!(fingerprint = %fp_str, "SSH pubkey auth attempt");

        match rg_db::ops::ssh_key_ops::find_by_fingerprint(db, &fp_str).await {
            Ok(Some(key)) => {
                // The key alone says nothing about its owner. Without this the
                // longest-lived door into a deactivated account stays wide
                // open: the offboarded developer keeps pushing over SSH until
                // somebody remembers to delete the key by hand.
                match rg_db::ops::user_ops::finalize_standing_credential_owner(db, key.user_id)
                    .await
                {
                    Ok(Some(owner)) if owner.is_usable() => {}
                    Ok(_) => {
                        tracing::warn!(
                            peer = ?self.peer,
                            user_id = key.user_id,
                            "SSH pubkey auth rejected: account is disabled or gone"
                        );
                        return Ok(Auth::Reject {
                            proceed_with_methods: None,
                            partial_success: false,
                        });
                    }
                    Err(error) => {
                        tracing::error!(
                            user_id = key.user_id,
                            key_id = key.id,
                            error = %format!("{error:#}"),
                            "DB error during SSH key-owner finalization"
                        );
                        return Ok(Auth::Reject {
                            proceed_with_methods: None,
                            partial_success: false,
                        });
                    }
                }
                self.authenticated_identity = Some(AuthenticatedIdentity::User {
                    user_id: key.user_id,
                    credential: UserCredential::SshKey { key_id: key.id },
                });
                if let Err(error) = rg_db::ops::ssh_key_ops::touch_last_used(
                    &self.shared.db_write,
                    key.id,
                    key.last_used_at,
                )
                .await
                {
                    tracing::warn!(
                        key_id = key.id,
                        error = %format!("{error:#}"),
                        "failed to update SSH key usage time"
                    );
                }
                tracing::info!(
                    user_id = key.user_id,
                    rejected_publickeys = self.rejected_publickeys,
                    "SSH pubkey auth accepted"
                );
                Ok(Auth::Accept)
            }
            Ok(None) => match rg_db::ops::deploy_key_ops::find_by_fingerprint(db, &fp_str).await {
                Ok(Some(key)) => {
                    self.authenticated_identity =
                        Some(AuthenticatedIdentity::DeployKey { key_id: key.id });
                    if let Err(error) = rg_db::ops::deploy_key_ops::touch_last_used(
                        &self.shared.db_write,
                        key.id,
                        key.last_used_at,
                    )
                    .await
                    {
                        tracing::warn!(
                            key_id = key.id,
                            error = %format!("{error:#}"),
                            "failed to update deploy key usage time"
                        );
                    }
                    tracing::info!(
                        repo_id = key.repo_id,
                        read_only = key.read_only,
                        rejected_publickeys = self.rejected_publickeys,
                        "SSH deploy key auth accepted"
                    );
                    Ok(Auth::Accept)
                }
                Ok(None) => {
                    tracing::warn!(fingerprint = %fp_str, "SSH pubkey not found");
                    Ok(Auth::Reject {
                        proceed_with_methods: None,
                        partial_success: false,
                    })
                }
                Err(error) => {
                    tracing::error!(error = %format!("{error:#}"), "DB error during deploy-key lookup");
                    Ok(Auth::Reject {
                        proceed_with_methods: None,
                        partial_success: false,
                    })
                }
            },
            Err(e) => {
                tracing::error!(error = %format!("{e:#}"), "DB error during pubkey lookup");
                Ok(Auth::Reject {
                    proceed_with_methods: None,
                    partial_success: false,
                })
            }
        }
    }

    async fn auth_password(&mut self, username: &str, password: &str) -> Result<Auth, Self::Error> {
        let started = tokio::time::Instant::now();
        let first_request = self.auth_attempts == 0;
        self.auth_attempts += 1;
        self.password_attempts += 1;
        let verdict = self.password_verdict(username, password).await?;
        if matches!(verdict, Auth::Reject { .. }) && !first_request {
            tokio::time::sleep_until(started + PASSWORD_REJECTION_FLOOR).await;
        }
        Ok(verdict)
    }

    async fn auth_keyboard_interactive(
        &mut self,
        _user: &str,
        _submethods: &str,
        _response: Option<russh::server::Response<'_>>,
    ) -> Result<Auth, Self::Error> {
        // Never offered and never accepted, so nothing here can be guessed.
        self.auth_attempts += 1;
        Ok(Auth::Reject {
            proceed_with_methods: None,
            partial_success: false,
        })
    }

    async fn env_request(
        &mut self,
        _channel_id: ChannelId,
        name: &str,
        value: &str,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        if name == "GIT_PROTOCOL" && value.contains("version=2") {
            tracing::info!(%value, "SSH client requested Git Protocol V2");
            self.git_protocol_version = "2".to_string();
        }
        // Accept env request (git needs GIT_PROTOCOL)
        Ok(())
    }

    /// The pre-authentication deadline stops here: russh calls this once, on
    /// the accept that ends authentication, whichever method it was.
    async fn auth_succeeded(&mut self, _session: &mut Session) -> Result<(), Self::Error> {
        self.authenticated
            .store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        tracing::debug!(id = self.id, channel_id = ?channel.id(), "channel_open_session");
        let open = self.channels.len() + self.connection_use.running();
        if open >= self.limits.channels {
            tracing::warn!(
                id = self.id,
                peer = ?self.peer,
                max = self.limits.channels,
                "SSH channel refused: this connection already holds as many as it may"
            );
            reply
                .reject(russh::ChannelOpenFailure::ResourceShortage)
                .await;
            return Ok(());
        }
        self.channels.insert(channel.id(), channel);
        reply.accept().await;
        Ok(())
    }

    async fn channel_close(
        &mut self,
        channel_id: ChannelId,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.channels.remove(&channel_id);
        self.fetches.remove(&channel_id);
        Ok(())
    }

    // russh answers none of the requests below on its own: a handler that
    // leaves them at the default never replies, and a client that asked for a
    // reply waits on it forever. `ssh -T git@host` — the usual way to check
    // that a key works — sits on exactly that.

    /// No terminal is offered; the client says so and carries on without one.
    async fn pty_request(
        &mut self,
        channel_id: ChannelId,
        _term: &str,
        _col_width: u32,
        _row_height: u32,
        _pix_width: u32,
        _pix_height: u32,
        _modes: &[(russh::Pty, u32)],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        session.channel_failure(channel_id)?;
        Ok(())
    }

    /// `ssh -X`: no display is forwarded. OpenSSH matches replies to its
    /// requests in order, so an unanswered one would take the next reply.
    async fn x11_request(
        &mut self,
        channel_id: ChannelId,
        _single_connection: bool,
        _x11_auth_protocol: &str,
        _x11_auth_cookie: &str,
        _x11_screen_number: u32,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        session.channel_failure(channel_id)?;
        Ok(())
    }

    async fn shell_request(
        &mut self,
        channel_id: ChannelId,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.refuse_unserved(channel_id, "shell", session)
    }

    async fn subsystem_request(
        &mut self,
        channel_id: ChannelId,
        name: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.refuse_unserved(channel_id, &format!("subsystem {name}"), session)
    }

    async fn exec_request(
        &mut self,
        channel_id: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let command = String::from_utf8_lossy(data).to_string();
        tracing::info!(%command, id = self.id, "SSH exec request");
        self.connection_use.touch();

        if self.refuse_if_busy(channel_id, &command, session)? {
            return Ok(());
        }

        // A command this port does not serve is answered like a failed command
        // — stderr plus a non-zero exit — rather than with an error out of the
        // handler, which russh turns into a dropped connection. git-lfs probes
        // `git-lfs-transfer` first and falls back only on a clean failure; a
        // torn-down connection read to it as `Broken pipe`.
        let (service, repo_path) = match parse_exec_command(&command) {
            Ok(ExecCommand::Git { service, repo_path }) => (service, repo_path),
            Ok(ExecCommand::LfsAuthenticate {
                repo_path,
                operation,
            }) => {
                return self
                    .lfs_authenticate(channel_id, &repo_path, operation, session)
                    .await
            }
            Ok(ExecCommand::LfsTransfer {
                repo_path,
                operation,
            }) => {
                return self
                    .lfs_transfer(channel_id, repo_path, operation, session)
                    .await
            }
            Err(error) => {
                reject_git_exec(
                    session,
                    channel_id,
                    &error,
                    self.authenticated_identity.as_ref(),
                    &command,
                    "",
                )?;
                return Ok(());
            }
        };

        // H-02: Validate repo_path before joining with repo_root
        if let Err(error) = rg_core::platform::validate_repo_path(&repo_path) {
            tracing::warn!(error = %format!("{error:#}"), %repo_path, "invalid SSH repository path");
            reject_git_exec(
                session,
                channel_id,
                &GitServiceError::RepositoryNotFound,
                self.authenticated_identity.as_ref(),
                &service,
                &repo_path,
            )?;
            return Ok(());
        }

        let db = &*self.shared.db;
        // A clone URL from before a rename or a transfer keeps working: the
        // exec runs against the repository the old address leads to, and every
        // check below is asked about *that* repository (card_e83bf21a5e5b).
        let repo_path = follow_renamed_repo_path(db, repo_path).await;

        let repo = match authorize_git_service(
            db,
            &service,
            &repo_path,
            self.authenticated_identity.as_ref(),
        )
        .await
        {
            Ok(repo) => repo,
            Err(error) => {
                reject_git_exec(
                    session,
                    channel_id,
                    &error,
                    self.authenticated_identity.as_ref(),
                    &service,
                    &repo_path,
                )?;
                return Ok(());
            }
        };

        if service == "git-receive-pack" {
            let settings = self.shared.instance_settings.get(db).await;
            if settings.maintenance_mode {
                tracing::warn!(
                    identity = ?self.authenticated_identity,
                    %repo_path,
                    "SSH git receive-pack rejected by maintenance mode"
                );
                session.channel_success(channel_id)?;
                session.extended_data(channel_id, 1, format!("{PUSH_UNDER_MAINTENANCE}\n"))?;
                session.exit_status_request(channel_id, 1)?;
                session.close(channel_id)?;
                return Ok(());
            }
        }

        let receive_pack_context = if service == "git-receive-pack" {
            match load_receive_pack_context(
                &self.shared,
                repo.id,
                &repo_path,
                self.authenticated_identity.as_ref(),
            )
            .await
            {
                Ok(context) => Some(context),
                Err(error) => {
                    reject_git_exec(
                        session,
                        channel_id,
                        &error,
                        self.authenticated_identity.as_ref(),
                        &service,
                        &repo_path,
                    )?;
                    return Ok(());
                }
            }
        } else {
            None
        };

        // The address is as the client wrote it, with `.git` or without.
        let address = repo_path.trim_matches('/');
        let address = address.strip_suffix(".git").unwrap_or(address);
        let named = self.shared.repo_root.join(format!("{address}.git"));
        let root = &self.shared.repo_root;
        let directory = rg_core::repo::reading::hold_directory(db, root, &named, &repo);
        let directory = match directory.await {
            Ok(directory) => directory,
            Err(error) => {
                // A row without a directory is the server's storage out of step with its
                // database, not the client's mistake, and no reason to drop the
                // connection.
                let error = if error.is::<rg_core::error::NotFound>() {
                    GitServiceError::RepositoryNotFound
                } else if error.is::<rg_core::error::TryAgain>() {
                    GitServiceError::BeingMoved
                } else {
                    GitServiceError::ServerUnavailable(error)
                };
                reject_git_exec(
                    session,
                    channel_id,
                    &error,
                    self.authenticated_identity.as_ref(),
                    &service,
                    &repo_path,
                )?;
                return Ok(());
            }
        };
        let served = rg_core::repo::reading::ServedDirectory {
            db: db.clone(),
            repo_root: root.to_path_buf(),
            repo_id: repo.id,
            held: directory,
        };

        // A place in the git-session limiter the HTTP transport shares,
        // charged to the account (or, for a deploy key, to the address):
        // without it one connection multiplexing channels ran a git process
        // per channel, with no ceiling (card_b14a241b1e18). A push takes it when
        // all of it is there, and until then only a place among the open ones.
        let source = rg_core::git_sessions::SessionSource::of(
            self.authenticated_identity
                .as_ref()
                .and_then(AuthenticatedIdentity::user_id),
            self.peer.map(|peer| peer.ip()),
        );
        let limiter = if receive_pack_context.is_some() {
            &self.shared.open_pushes
        } else {
            rg_core::git_sessions::global()
        };
        let place = match limiter.try_acquire(source) {
            Ok(place) => place,
            Err(saturated) => {
                reject_git_exec(
                    session,
                    channel_id,
                    &GitServiceError::Busy(saturated),
                    self.authenticated_identity.as_ref(),
                    &service,
                    &repo_path,
                )?;
                return Ok(());
            }
        };
        let live_exec = LiveExec::start(&self.connection_use);

        let ch = self
            .channels
            .remove(&channel_id)
            .context("exec channel vanished between its check and its use")?;

        session.channel_success(channel_id)?;

        // A fetch ends with its client, also while it neither reads nor writes: a
        // git that checks what was asked for, or counts what to send, may be at it
        // for a minute. A push is finished without one.
        let client_gone = receive_pack_context.is_none().then(|| {
            let (here, gone) = tokio::sync::oneshot::channel();
            self.fetches.insert(channel_id, here);
            gone
        });

        let handle = session.handle();
        let service_name = service.clone();
        let git_protocol_version = self.git_protocol_version.clone();
        let git_stream_timeout_secs = self.shared.git_stream_timeout_secs;
        let git_idle_timeout_secs = self.shared.git_idle_timeout_secs;

        // Post-push hook inputs, captured before `receive_pack_context` moves
        // into the streaming future below.
        let post_push = self.shared.post_push.clone();
        let hook_db = self.shared.db.clone();
        let hook_repo_id = receive_pack_context.as_ref().map(|context| context.repo_id);
        // The pushing account, for the watch fan-out inside the hooks. `None`
        // for a deploy key, which speaks for a repository rather than a person.
        let hook_pusher_id = receive_pack_context
            .as_ref()
            .and_then(|context| context.actor_id);
        let uploads = receive_pack_context
            .as_ref()
            .map(|context| context.uploads.clone());

        // Tracked, not bare: `exec_request` has to hand the handler back to
        // russh, so this future is detached — and a detached `git-receive-pack`
        // is severed mid-objects by a `SIGTERM` unless the shutdown path can
        // find it. See `SharedState::git_sessions`.
        self.shared.git_sessions.spawn(async move {
            // All live exactly as long as the git session.
            let _place = place;
            let session_of_push = PlaceForPush::of(source);
            let _live_exec = live_exec;
            tracing::info!(%service_name, path = %named.display(), "Starting git SSH session");

            // Two watchdogs guard the streaming git session:
            //   1. Idle timeout — wrapped *around the network stream itself* via
            //      `IdleTimeout`, so a slow-drip peer that dribbles bytes to stay
            //      under the wall-clock budget still trips as soon as a single
            //      read/write goes quiet for `git_idle_timeout_secs`. The trip is
            //      an `io::Error(TimedOut)` bubbling out of the handler, dropping
            //      the `git` child → `kill_on_drop` reaps it.
            //   2. Wall-clock bound — `with_git_timeout` around the whole handler
            //      (below), capping *total* time.
            // A push differs in one place: after the ref advertisement the
            // client is silent while its `pre-push` hook runs (Git LFS uploads
            // from there), so neither watchdog may count that wait as the
            // transfer — `idle_after_first_read` + `with_push_timeout`
            // (card_627912af0312).
            // `stream` stays wrapped throughout; the wrapper forwards
            // `shutdown()` to the channel, so exit-status + close still work.
            let client_spoke = Arc::new(tokio::sync::Notify::new());
            let mut stream: IdleTimeout<ChannelStream<Msg>> =
                IdleTimeout::from_secs(ch.into_stream(), git_idle_timeout_secs);
            if uploads.is_some() {
                stream = stream.idle_after_first_read(client_spoke.clone());
            }

            // The `git` child lives *inside* this future (spawned via
            // `spawn_async`'s `kill_on_drop(true)`), so an elapsed wall-clock
            // timeout drops the future → drops the child → kills git. We still
            // own `stream` afterwards (the borrow ends when the future is
            // dropped), so we can report the exit status + shut the channel down
            // cleanly below.
            //
            // It resolves to `Ok(Some(outcome))` only for an accepted push —
            // that is what feeds the post-push hooks; fetch / ls-refs give
            // `Ok(None)`.
            // Created outside `handler_fut` on purpose: the wall-clock budget
            // below drops that future instead of letting it report anything, so
            // a sink living inside it would go down with the ref updates it
            // holds. See [`AppliedRefUpdates`].
            let applied = AppliedRefUpdates::new();

            let handler_fut = async {
                match service_name.as_str() {
                    // Protocol V2 defines no `receive-pack` command — git itself
                    // downgrades a push to v0 — so a push always takes the V1
                    // path, `GIT_PROTOCOL=version=2` env request or not. Routing
                    // it into the V2 handler would answer a send-pack client with
                    // a capability advertisement and drop the ref updates on the
                    // floor, taking every post-push hook with them.
                    "git-receive-pack" => {
                        // Loaded above for exactly this service, so a `None`
                        // here is an internal inconsistency and not a mode.
                        // The fallback this used to take ran the push through
                        // the plain receive-pack handler — that is, with no
                        // branch and no tag protection at all — which is not a
                        // safe way to be wrong. The HTTP transport has no such
                        // arm either (card_6cb7471a52b2).
                        let context = receive_pack_context
                            .context("receive-pack accepted without its protection context")?;
                        let outcome = receive_push(
                            &served,
                            &mut stream,
                            context.policy,
                            &context.open,
                            &applied,
                            &session_of_push,
                        )
                        .await?;
                        Ok(Some(outcome))
                    }
                    "git-upload-pack" if git_protocol_version == "2" => {
                        tracing::info!(%service_name, "Using Protocol V2");
                        handle_v2_stream(&served, &mut stream).await.map(|_| None)
                    }
                    "git-upload-pack" => handle_upload_pack_stream(&served, &mut stream)
                        .await
                        .map(|_| None),
                    _ => Err(anyhow::anyhow!("Unknown git service: {}", service_name)),
                }
            };

            let session = match if let Some(uploads) = &uploads {
                with_push_timeout(git_stream_timeout_secs, uploads, client_spoke, handler_fut).await
            } else {
                let client_gone = async {
                    match client_gone {
                        Some(gone) => drop(gone.await),
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    // A client that has all it wanted leaves too.
                    biased;
                    session = with_git_timeout(git_stream_timeout_secs, handler_fut) => {
                        session.map_err(|_| GitBudgetElapsed::Transfer)
                    }
                    () = client_gone => Ok(Err(ClientGone.into())),
                }
            } {
                Ok(session) => session,
                Err(GitBudgetElapsed::AwaitingClient) => {
                    tracing::warn!(
                        %service_name,
                        timeout_secs = git_stream_timeout_secs,
                        "git SSH push: client sent no commands and uploaded no LFS objects within the wall-clock budget — closing channel"
                    );
                    Err(anyhow::anyhow!("git operation timed out"))
                }
                Err(GitBudgetElapsed::Transfer) => {
                    tracing::warn!(
                        %service_name,
                        timeout_secs = git_stream_timeout_secs,
                        "git SSH session exceeded wall-clock timeout — killed git, closing channel"
                    );
                    Err(anyhow::anyhow!("git operation timed out"))
                }
            };
            // The refs of a push that was cut short may be on their way right
            // now: that step is not cancelled with the handler
            // (card_bad1d1a2ca97). One that finished has nothing to wait for.
            applied.settled().await;
            let (result, applied_ref_updates) = split_git_session(session, &applied);

            // ── Post-push hooks: CI, webhooks, PR head-SHA ─────────
            //
            // The same hooks the Smart-HTTP transport runs, from the same
            // `rg-core` entry point. Detached so the client isn't held while CI
            // is triggered and the webhooks fan out — but *tracked*: the client
            // is about to get its exit status, so a bare `tokio::spawn` would
            // be severed by a SIGTERM in the next few seconds with no pipeline,
            // no webhook and no trace that any of it was owed.
            // `delivery_tracker()` is drained by `rg_http::run` after it stops
            // accepting, the same contract the HTTP push path relies on.
            //
            // Outside the `result` branch by design — see `split_git_session`:
            // a push that landed owes these hooks even when the client is about
            // to get exit 1 for a report-status that never reached it.
            if let (Some(ref_updates), Some(hooks), Some(repo_id)) =
                (applied_ref_updates, post_push, hook_repo_id)
            {
                let delivery_tracker = hooks.delivery_tracker.clone();
                delivery_tracker.spawn(async move {
                    hooks
                        .run(
                            &hook_db,
                            repo_id,
                            hook_pusher_id,
                            &ref_updates,
                        )
                        .await;
                });
            }

            let exit_code: u32 = if result.is_ok() { 0 } else { 1 };

            match &result {
                Ok(_) => tracing::info!(%service_name, "Git SSH session complete"),
                // An idle-timeout trip surfaces as an `io::Error(TimedOut)` from
                // the stream wrapper; log it distinctly from an ordinary handler
                // failure (git was already killed via `kill_on_drop` when the
                // handler future returned Err). Exit code is 1 either way.
                Err(e) if is_idle_timeout(e) => tracing::warn!(
                    %service_name,
                    idle_timeout_secs = git_idle_timeout_secs,
                    "git SSH session idle (no read/write progress within idle window) — killed git, closing channel"
                ),
                // Refused on the client's account and told so in an `ERR`
                // packet: exit 1 like stock git, but not a server failure.
                Err(e) if rg_git::protocol::client_refusal(e).is_some() => tracing::warn!(
                    refusal = %format!("{e:#}"),
                    %service_name,
                    "Git SSH request refused"
                ),
                Err(e) if e.is::<ClientGone>() => {
                    tracing::info!(%service_name, "Git SSH client went away, stopped its session")
                }
                Err(e) => {
                    tracing::error!(error = %format!("{e:#}"), %service_name, "Git SSH session failed")
                }
            }

            // CRITICAL: SSH stream shutdown order (pitfall)
            //
            // Must send exit_status BEFORE shutting down the stream.
            // The russh client expects to receive the exit-status message before
            // the channel is closed. If we shutdown the stream first, the
            // exit_status message may be lost, causing the client to report
            // "connection closed unexpectedly" or exit code 255.
            //
            // Correct order:
            //   1. Send exit_status to client
            //   2. Shutdown the stream (which sends SSH_MSG_CHANNEL_CLOSE)
            //   3. Drop the channel (happens automatically when tokio::spawn future completes)
            if let Err(e) = handle.exit_status_request(channel_id, exit_code).await {
                tracing::warn!(error = ?e, "failed to send exit_status to client");
            }

            // Now safe to shutdown the stream - client has received exit_status
            if let Err(e) = stream.shutdown().await {
                tracing::warn!(error = ?e, "failed to shutdown SSH stream");
            }
        });

        Ok(())
    }
}

impl SshHandler {
    /// The password door's verdict, before [`PASSWORD_REJECTION_FLOOR`] is
    /// applied to a rejection.
    async fn password_verdict(
        &mut self,
        username: &str,
        password: &str,
    ) -> Result<Auth, HandlerError> {
        let db = &*self.shared.db;

        let found = match rg_db::ops::user_ops::find_by_username(db, username).await {
            Ok(user) => user,
            Err(e) => {
                tracing::error!(error = %format!("{e:#}"), "DB error during password auth");
                None
            }
        };
        // Verified even when there is no such user, so that a rejection always
        // costs one Argon2 hash — an early return here would let an attacker
        // enumerate accounts by how fast the server says no.
        //
        // The hash runs off this worker, under the process-wide password
        // limiter, and the TCP peer is the source it is shared by: one address
        // opening connection after connection cannot take every slot for
        // itself. The peer is the one address no client can write for itself.
        let peer_ip = self.peer.map(|peer| peer.ip());
        let password_ok = match rg_core::auth::password::verify_password_or_dummy(
            password,
            found.as_ref().map(|user| user.password_hash.as_str()),
            peer_ip,
        )
        .await
        {
            Ok(verdict) => verdict,
            Err(error)
                if error
                    .downcast_ref::<rg_core::auth::password::PasswordWorkSaturated>()
                    .is_some() =>
            {
                // Nothing was checked, so nothing is settled: no strike, no
                // failed-login row. During a flood the owner's *correct*
                // password lands here too, and a strike for it would let the
                // flood lock them out.
                tracing::warn!(
                    user_id = ?found.as_ref().map(|user| user.id),
                    peer = ?self.peer,
                    error = %format!("{error:#}"),
                    "SSH password auth shed: password verification is at capacity"
                );
                return Ok(Auth::Reject {
                    proceed_with_methods: None,
                    partial_success: false,
                });
            }
            Err(error) => {
                // SSH has no way to say "this is our fault, retry later" — the
                // client only ever learns accept or reject. So the log line is
                // the whole remedy, and it has to name the account: without it a
                // hash broken by a migration is indistinguishable from a user
                // who keeps mistyping their password. By its id: the name a
                // client sent may be a token.
                tracing::error!(
                    user_id = ?found.as_ref().map(|user| user.id),
                    error = %format!("{error:#}"),
                    "cannot verify SSH password"
                );
                false
            }
        };

        // The lockout is applied after the hash, never before: an early exit
        // for a locked account would answer "is this account locked?" — and so
        // "does it exist?" — through the response time. The same helper runs on
        // the registry's `docker login`, so the SSH port can no longer be used
        // to walk past a threshold the web login enforces.
        let peer_address = peer_ip.map(|ip| ip.to_string());
        let attempt = rg_core::auth::lockout::settle_password_attempt(
            db,
            found.as_ref(),
            password_ok,
            rg_core::auth::lockout::AttemptOrigin {
                login: username,
                channel: "ssh",
                ip_address: peer_address.as_deref(),
                user_agent: None,
            },
        )
        .await;

        match attempt {
            Ok(rg_core::auth::lockout::PasswordAttempt::Accepted(account)) => {
                // The generation of the row this password was checked against:
                // had it changed since, the finalizer would have refused, so a
                // password reset ends this session like every other.
                self.authenticated_identity = Some(AuthenticatedIdentity::User {
                    user_id: account.id,
                    credential: UserCredential::Password {
                        session_version: account.session_version,
                    },
                });
                tracing::info!(username, "SSH password auth accepted");
                Ok(Auth::Accept)
            }
            Ok(rg_core::auth::lockout::PasswordAttempt::SecondFactorRequired) => {
                // The password was right. SSH has no way to prompt for a TOTP
                // code — `auth_password` may only accept or reject — so the
                // account authenticates here with the credential that is a
                // standing second factor already: its SSH key. The log line is
                // the whole explanation the owner can be given, since the
                // client is told nothing but "no".
                tracing::warn!(
                    username,
                    "SSH password auth refused: the account requires a second factor, \
                     which this door cannot ask for — authenticate with an SSH key"
                );
                Ok(Auth::Reject {
                    proceed_with_methods: None,
                    partial_success: false,
                })
            }
            Ok(rg_core::auth::lockout::PasswordAttempt::PasswordChangeRequired) => {
                // An administrator chose this password, and it opens nothing
                // until its holder has replaced it — which only the web login
                // can ask for.
                tracing::warn!(
                    username,
                    "SSH password auth refused: the password was set by an administrator and \
                     must be changed through the web login first"
                );
                Ok(Auth::Reject {
                    proceed_with_methods: None,
                    partial_success: false,
                })
            }
            Ok(rg_core::auth::lockout::PasswordAttempt::Rejected { locked }) => {
                // Names nobody has are tried all day on a public port: the
                // connection counts them in its one line, and each is in the
                // login history.
                if found.is_some() {
                    tracing::warn!(
                        peer = ?self.peer,
                        username,
                        locked,
                        "SSH password auth rejected"
                    );
                } else {
                    tracing::debug!(peer = ?self.peer, "SSH password auth rejected: no such account");
                }
                Ok(Auth::Reject {
                    proceed_with_methods: None,
                    partial_success: false,
                })
            }
            Err(error) => {
                tracing::error!(
                    username,
                    error = %format!("{error:#}"),
                    "SSH password verified but its account lifecycle could not be finalized"
                );
                Ok(Auth::Reject {
                    proceed_with_methods: None,
                    partial_success: false,
                })
            }
        }
    }

    /// Refuse a request on a channel whose git process is already running —
    /// a second exec, a shell, a subsystem. Declining the request is all it
    /// takes; answering it with stderr and an exit status would write into that
    /// git session's stream. `true` when the request was refused here.
    fn refuse_if_busy(
        &self,
        channel_id: ChannelId,
        request: &str,
        session: &mut Session,
    ) -> Result<bool, HandlerError> {
        if self.channels.contains_key(&channel_id) {
            return Ok(false);
        }
        tracing::warn!(?channel_id, %request, "SSH request on a channel that already runs a command");
        session.channel_failure(channel_id)?;
        Ok(true)
    }

    /// A shell or a subsystem: answered like a command that failed, with the
    /// reason on stderr, so the connection stays up for the git that follows.
    fn refuse_unserved(
        &self,
        channel_id: ChannelId,
        request: &str,
        session: &mut Session,
    ) -> Result<(), HandlerError> {
        if self.refuse_if_busy(channel_id, request, session)? {
            return Ok(());
        }
        reject_git_exec(
            session,
            channel_id,
            &GitServiceError::NotOffered(NO_SHELL),
            self.authenticated_identity.as_ref(),
            request,
            "",
        )
    }

    /// Answer `git-lfs-authenticate <path> <operation>`.
    ///
    /// The decision is the one `git-upload-pack` (download) or
    /// `git-receive-pack` (upload) would get on the same connection — same
    /// gate, same refusals — so an SSH key that cannot clone a repository
    /// cannot fetch its LFS objects either. A granted request is answered with
    /// the JSON git-lfs expects on stdout: the HTTP endpoint built from the
    /// instance's public URL, and a short-lived credential for it.
    async fn lfs_authenticate(
        &mut self,
        channel_id: ChannelId,
        repo_path: &str,
        operation: rg_core::lfs::service::LfsActionKind,
        session: &mut Session,
    ) -> Result<(), HandlerError> {
        match self.lfs_grant(repo_path, operation).await {
            Ok(answer) => {
                tracing::info!(
                    identity = ?self.authenticated_identity,
                    %repo_path,
                    ?operation,
                    "SSH git-lfs-authenticate granted"
                );
                session.channel_success(channel_id)?;
                session.data(channel_id, format!("{answer}\n"))?;
                session.exit_status_request(channel_id, 0)?;
                session.close(channel_id)?;
                Ok(())
            }
            Err(error) => reject_git_exec(
                session,
                channel_id,
                &error,
                self.authenticated_identity.as_ref(),
                "git-lfs-authenticate",
                repo_path,
            ),
        }
    }

    /// Serve `git-lfs-transfer <path> <operation>`: Git LFS over this session
    /// itself (card_f11136311b12).
    ///
    /// Admitted exactly as `git-upload-pack` (download) or `git-receive-pack`
    /// (upload) would be on the same connection — same gate, same refusals,
    /// maintenance mode closing the upload half — and drained on shutdown and
    /// guarded by the idle watchdog like a git session, except between requests
    /// ([`LFS_REST`]). No wall-clock bound: an object of gigabytes is a
    /// legitimate long transfer, and the idle watchdog is what catches a stalled
    /// one.
    async fn lfs_transfer(
        &mut self,
        channel_id: ChannelId,
        repo_path: String,
        operation: rg_core::lfs::service::LfsActionKind,
        session: &mut Session,
    ) -> Result<(), HandlerError> {
        use rg_core::lfs::service::LfsActionKind;
        use rg_core::lfs::transfer::TransferActor;

        const COMMAND: &str = "git-lfs-transfer";
        let identity = self.authenticated_identity.clone();
        let refuse = |session: &mut Session, error: &GitServiceError, path: &str| {
            reject_git_exec(session, channel_id, error, identity.as_ref(), COMMAND, path)
        };

        if rg_core::platform::validate_repo_path(&repo_path).is_err() {
            return refuse(session, &GitServiceError::RepositoryNotFound, &repo_path);
        }
        let db = &*self.shared.db;
        let repo_path = follow_renamed_repo_path(db, repo_path).await;
        let service = match operation {
            LfsActionKind::Download => "git-upload-pack",
            LfsActionKind::Upload => "git-receive-pack",
        };
        let repo = match authorize_git_service(db, service, &repo_path, identity.as_ref()).await {
            Ok(repo) => repo,
            Err(error) => return refuse(session, &error, &repo_path),
        };
        if operation == LfsActionKind::Upload
            && self.shared.instance_settings.get(db).await.maintenance_mode
        {
            return refuse(
                session,
                &GitServiceError::NotOffered(
                    "Instance is in maintenance mode. LFS uploads are disabled; read-only access only.",
                ),
                &repo_path,
            );
        }
        let actor = match identity.as_ref() {
            Some(AuthenticatedIdentity::User { user_id, .. }) => {
                TransferActor::User { user_id: *user_id }
            }
            Some(AuthenticatedIdentity::DeployKey { .. }) => TransferActor::DeployKey,
            None => {
                return refuse(
                    session,
                    &GitServiceError::AuthenticationRequired,
                    &repo_path,
                )
            }
        };
        // No place in the git transports' limiter: that one bounds `git` child
        // processes, and this runs none — it is the HTTP LFS API's work on
        // another socket, which that limiter does not count either. Charging
        // it would break the stock client: with `ControlMaster` available,
        // git-lfs opens one channel per transfer worker (eight by default) on
        // top of the push's own `git-receive-pack`, more than one account's
        // share on a small host, and a worker whose channel is refused fails
        // the whole push ("could not get connection for transfer"). A session
        // that rests for hours is bounded all the same, by a count of its own
        // with room for several such pushes.
        let place =
            match self
                .shared
                .lfs_sessions
                .try_acquire(rg_core::git_sessions::SessionSource::of(
                    identity.as_ref().and_then(AuthenticatedIdentity::user_id),
                    self.peer.map(|peer| peer.ip()),
                )) {
                Ok(place) => place,
                Err(saturated) => {
                    return refuse(session, &GitServiceError::Busy(saturated), &repo_path)
                }
            };
        let live_exec = LiveExec::start(&self.connection_use);
        let ch = self
            .channels
            .remove(&channel_id)
            .context("exec channel vanished between its check and its use")?;
        session.channel_success(channel_id)?;
        tracing::info!(identity = ?identity, %repo_path, ?operation, "SSH git-lfs-transfer started");

        let handle = session.handle();
        let shared = self.shared.clone();
        self.shared.git_sessions.spawn(async move {
            let _live_exec = live_exec;
            let _place = place;
            let rest = PeerRest::default();
            let mut stream: IdleTimeout<ChannelStream<Msg>> =
                IdleTimeout::from_secs(ch.into_stream(), shared.git_idle_timeout_secs)
                    .rest_between_requests(rest.clone(), LFS_REST);
            let context = rg_core::lfs::transfer::TransferContext {
                db: &shared.db,
                storage: shared.blob_storage.as_ref(),
                repo_root: &shared.repo_root,
                limits: &shared.storage_limits,
                repo_id: repo.id,
                operation,
                actor,
                gate: &OpenTransfer {
                    db: &shared.db,
                    service,
                    repo_id: repo.id,
                    identity: identity.as_ref(),
                },
                rest,
            };
            let result = rg_core::lfs::transfer::serve(&mut stream, &context).await;
            match &result {
                Ok(()) => tracing::info!(%repo_path, ?operation, "SSH git-lfs-transfer complete"),
                Err(error) if is_idle_timeout(error) => tracing::warn!(
                    %repo_path,
                    idle_timeout_secs = shared.git_idle_timeout_secs,
                    "SSH git-lfs-transfer idle — closing channel"
                ),
                Err(error) if rg_git::protocol::client_refusal(error).is_some() => tracing::warn!(
                    refusal = %format!("{error:#}"),
                    %repo_path,
                    "SSH git-lfs-transfer request refused"
                ),
                Err(error) => tracing::error!(
                    error = %format!("{error:#}"),
                    %repo_path,
                    "SSH git-lfs-transfer failed"
                ),
            }
            // Exit status before the close, as for every git session here: a
            // client that sees the channel close first reports exit 255.
            let exit_code: u32 = if result.is_ok() { 0 } else { 1 };
            if let Err(error) = handle.exit_status_request(channel_id, exit_code).await {
                tracing::warn!(error = ?error, "failed to send exit_status to client");
            }
            if let Err(error) = stream.shutdown().await {
                tracing::warn!(error = ?error, "failed to shutdown SSH stream");
            }
        });
        Ok(())
    }

    async fn lfs_grant(
        &self,
        repo_path: &str,
        operation: rg_core::lfs::service::LfsActionKind,
    ) -> std::result::Result<String, GitServiceError> {
        use rg_core::lfs::service::{
            sign_ssh_grant, LfsActionKind, LfsActor, LfsCredential, SSH_GRANT_AUTH_SCHEME,
            SSH_GRANT_TTL_SECONDS,
        };

        let lfs = self.shared.lfs.as_ref().ok_or(GitServiceError::NotOffered(
            "Git LFS over SSH needs the server's public URL, and this server has none: set \
             [server].external_url, or point `git config lfs.url` at its HTTP address",
        ))?;
        rg_core::platform::validate_repo_path(repo_path)
            .map_err(|_| GitServiceError::RepositoryNotFound)?;
        // As for Git itself: a clone made before a rename keeps the old address.
        // The answer below names the present one.
        let repo_path = &follow_renamed_repo_path(&self.shared.db, repo_path.to_string()).await;
        let service = match operation {
            LfsActionKind::Download => "git-upload-pack",
            LfsActionKind::Upload => "git-receive-pack",
        };
        let identity = self.authenticated_identity.as_ref();
        let repo = authorize_git_service(&self.shared.db, service, repo_path, identity).await?;
        let actor = match identity.ok_or(GitServiceError::AuthenticationRequired)? {
            AuthenticatedIdentity::User {
                user_id,
                credential: UserCredential::SshKey { key_id },
            } => LfsActor::User {
                user_id: *user_id,
                credential: LfsCredential::SshKey { id: *key_id },
            },
            AuthenticatedIdentity::User {
                user_id,
                credential: UserCredential::Password { session_version },
            } => LfsActor::User {
                user_id: *user_id,
                credential: LfsCredential::Session {
                    version: *session_version,
                },
            },
            AuthenticatedIdentity::DeployKey { key_id } => LfsActor::DeployKey { key_id: *key_id },
        };
        let (owner, repo_name) =
            parse_repo_owner_name(repo_path).map_err(|_| GitServiceError::RepositoryNotFound)?;

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|error| GitServiceError::ServerUnavailable(error.into()))?
            .as_secs() as i64;
        let token = sign_ssh_grant(
            lfs.signing_secret.as_bytes(),
            operation,
            repo.id,
            now + SSH_GRANT_TTL_SECONDS,
            actor,
        )
        .map_err(GitServiceError::ServerUnavailable)?;

        // The REST route itself rather than `<repo>.git/info/lfs`: the alias is
        // only a rewrite onto it, and the client uses whatever `href` it is
        // given verbatim.
        Ok(serde_json::json!({
            "href": format!(
                "{}/api/v1/repos/{owner}/{repo_name}/lfs",
                lfs.external_url.trim_end_matches('/')
            ),
            "header": { "Authorization": format!("{SSH_GRANT_AUTH_SCHEME} {token}") },
            "expires_in": SSH_GRANT_TTL_SECONDS,
        })
        .to_string())
    }
}

/// The answer to a shell or a subsystem (`sftp`, `scp`): this port runs Git
/// commands and nothing else. A client that got this far has authenticated, so
/// `ssh -T` also learns that its key works.
const NO_SHELL: &str = "authenticated, but this port serves only Git (git-upload-pack, \
                        git-receive-pack, git-lfs-transfer, git-lfs-authenticate); there is no \
                        shell";

/// What an SSH `exec` asked this server to do.
#[derive(Debug, PartialEq, Eq)]
enum ExecCommand {
    /// `git-upload-pack` / `git-receive-pack` on a repository.
    Git { service: String, repo_path: String },
    /// `git-lfs-authenticate <path> <operation>`: where to send this
    /// repository's LFS traffic, and with which credential.
    LfsAuthenticate {
        repo_path: String,
        operation: rg_core::lfs::service::LfsActionKind,
    },
    /// `git-lfs-transfer <path> <operation>`: LFS over this session itself.
    LfsTransfer {
        repo_path: String,
        operation: rg_core::lfs::service::LfsActionKind,
    },
}

/// Parse an SSH exec command string like:
///   `git-upload-pack '/owner/repo'`
///   `git-receive-pack '/owner/repo.git'`
///   `git-lfs-authenticate /owner/repo.git download`
///   `git-lfs-transfer /owner/repo.git upload`
///
/// Anything else is [`GitServiceError::NotOffered`].
fn parse_exec_command(command: &str) -> std::result::Result<ExecCommand, GitServiceError> {
    let (program, arguments) = command
        .trim()
        .split_once(' ')
        .unwrap_or((command.trim(), ""));
    match program {
        "git-upload-pack" | "git-receive-pack" => {
            let repo_path = unquote_repo_path(arguments.trim());
            if repo_path.is_empty() {
                return Err(GitServiceError::NotOffered(
                    "usage: <git command> '<owner>/<repo>'",
                ));
            }
            Ok(ExecCommand::Git {
                service: program.to_string(),
                repo_path,
            })
        }
        "git-lfs-authenticate" => {
            const USAGE: &str = "usage: git-lfs-authenticate <owner>/<repo> <download|upload>";
            // The path comes first and the operation last; git-lfs sends the
            // path bare, a hand-typed command may quote it.
            let (path, operation) = arguments
                .trim()
                .rsplit_once(' ')
                .ok_or(GitServiceError::NotOffered(USAGE))?;
            let operation = rg_core::lfs::service::LfsActionKind::from_operation(operation)
                .ok_or(GitServiceError::NotOffered(USAGE))?;
            let repo_path = unquote_repo_path(path.trim());
            if repo_path.is_empty() {
                return Err(GitServiceError::NotOffered(USAGE));
            }
            Ok(ExecCommand::LfsAuthenticate {
                repo_path,
                operation,
            })
        }
        "git-lfs-transfer" => {
            const USAGE: &str = "usage: git-lfs-transfer <owner>/<repo> <download|upload>";
            let (path, operation) = arguments
                .trim()
                .rsplit_once(' ')
                .ok_or(GitServiceError::NotOffered(USAGE))?;
            let operation = rg_core::lfs::service::LfsActionKind::from_operation(operation)
                .ok_or(GitServiceError::NotOffered(USAGE))?;
            let repo_path = unquote_repo_path(path.trim());
            if repo_path.is_empty() {
                return Err(GitServiceError::NotOffered(USAGE));
            }
            Ok(ExecCommand::LfsTransfer {
                repo_path,
                operation,
            })
        }
        _ => Err(GitServiceError::NotOffered(
            "this port serves only git-upload-pack, git-receive-pack, git-lfs-transfer and \
             git-lfs-authenticate",
        )),
    }
}

fn unquote_repo_path(raw_path: &str) -> String {
    raw_path
        .trim_start_matches('\'')
        .trim_end_matches('\'')
        .trim_start_matches('"')
        .trim_end_matches('"')
        .trim_start_matches('/')
        .to_string()
}

/// `repo_path` rewritten to the current `owner/name.git` of the repository a
/// rename or a transfer moved away from it; unchanged when a live repository
/// answers there, when nothing was moved out of it, or when the lookup failed
/// (the exec then fails on the original path, as before).
async fn follow_renamed_repo_path(db: &DatabaseConnection, repo_path: String) -> String {
    let Ok((owner, repo_name)) = parse_repo_owner_name(&repo_path) else {
        return repo_path;
    };
    match rg_core::repo::service::find_renamed_repo(db, &owner, &repo_name).await {
        Ok(Some((target, new_owner))) => format!("{new_owner}/{}.git", target.name),
        Ok(None) => repo_path,
        Err(error) => {
            tracing::warn!(%repo_path, error = %format!("{error:#}"), "renamed-repository lookup failed");
            repo_path
        }
    }
}

fn parse_repo_owner_name(repo_path: &str) -> Result<(String, String)> {
    let normalized = repo_path
        .trim_start_matches('/')
        .trim_end_matches('/')
        .strip_suffix(".git")
        .unwrap_or(repo_path.trim_start_matches('/').trim_end_matches('/'));

    let mut parts = normalized.split('/');
    let owner = parts.next().unwrap_or_default();
    let repo_name = parts.next().unwrap_or_default();

    if owner.is_empty() || repo_name.is_empty() || parts.next().is_some() {
        anyhow::bail!("repository path must be owner/repo: {}", repo_path);
    }

    Ok((owner.to_string(), repo_name.to_string()))
}

async fn authorize_git_service(
    db: &DatabaseConnection,
    service: &str,
    repo_path: &str,
    identity: Option<&AuthenticatedIdentity>,
) -> std::result::Result<rg_db::entities::repository::Model, GitServiceError> {
    let identity = identity.ok_or(GitServiceError::AuthenticationRequired)?;
    let (owner, repo_name) =
        parse_repo_owner_name(repo_path).map_err(|_| GitServiceError::RepositoryNotFound)?;
    let repo = rg_core::repo::service::find_repo_by_owner_name(db, &owner, &repo_name)
        .await
        .map_err(GitServiceError::ServerUnavailable)?
        .ok_or(GitServiceError::RepositoryNotFound)?;

    // "Who are you" is re-asked here, next to "what may you do", so the two
    // cannot drift apart: `can_read_repo` / `can_write_repo` re-read the
    // permission on every exec but know nothing about `is_active` /
    // `deleted_at`, and the identity itself was resolved once, at
    // authentication. One connection carries any number of execs — under
    // `ControlMaster`, or a held `ssh -N`, that once was the whole lifetime of
    // an offboarded developer's access.
    //
    // The owner check is deliberately the *last* proof in the user branch.
    // A snapshot before the key and repository reads leaves a gap in which
    // retirement can finish and this function can still publish `Ok(())` from
    // the stale actor. The conditional owner finalizer below is the ordering
    // boundary which closes that gap.
    let allowed = match identity {
        AuthenticatedIdentity::User {
            user_id,
            credential,
        } => {
            match credential {
                // Deleting the key is the other half of offboarding, and the
                // owner is re-checked with it: an id reused after a deletion
                // must not reopen the door on somebody else's behalf.
                UserCredential::SshKey { key_id } => {
                    if rg_db::ops::ssh_key_ops::find_by_id(db, *key_id)
                        .await
                        .map_err(GitServiceError::ServerUnavailable)?
                        .is_none_or(|key| key.user_id != *user_id)
                    {
                        return Err(GitServiceError::AccessDenied(
                            "the SSH key this session authenticated with is gone",
                        ));
                    }
                }
                // Password-session standing is checked against the fresh row
                // returned by the final owner boundary below.
                UserCredential::Password { .. } => {}
            }
            let repository_allowed = match service {
                "git-upload-pack" => {
                    rg_core::repo::service::can_read_repo(db, &repo, Some(*user_id))
                        .await
                        .map_err(GitServiceError::ServerUnavailable)?
                }
                "git-receive-pack" => {
                    rg_core::repo::service::can_write_repo(db, &repo, Some(*user_id))
                        .await
                        .map_err(GitServiceError::ServerUnavailable)?
                }
                _ => false,
            };
            if !repository_allowed {
                return Err(GitServiceError::AccessDenied(
                    "insufficient repository permission",
                ));
            }

            let account =
                match rg_db::ops::user_ops::finalize_standing_credential_owner(db, *user_id)
                    .await
                    .map_err(GitServiceError::ServerUnavailable)?
                {
                    Some(user) if user.is_usable() => user,
                    _ => return Err(GitServiceError::AccessDenied("account is disabled or gone")),
                };
            // Nothing is deleted when the owner resets their password or logs
            // out — the only record of it is that `session_version` moved.
            // Compare it on the same fresh row which finalized account standing.
            if let UserCredential::Password { session_version } = credential {
                if account.session_version != *session_version {
                    return Err(GitServiceError::AccessDenied(
                        "this session ended when the account's password was reset or it logged out",
                    ));
                }
            }
            true
        }
        AuthenticatedIdentity::DeployKey { key_id } => {
            // Re-read rather than trust the cached pair: a key that was
            // narrowed to read-only, or re-pointed, has to take effect on the
            // next exec and not on the next connection.
            let key = rg_db::ops::deploy_key_ops::find_by_id(db, *key_id)
                .await
                .map_err(GitServiceError::ServerUnavailable)?
                .ok_or(GitServiceError::AccessDenied(
                    "the deploy key this session authenticated with is gone",
                ))?;
            deploy_key_allows(&key, repo.id, service)
                && rg_db::ops::repo_ops::may_act_by_itself(db, &repo)
                    .await
                    .map_err(GitServiceError::ServerUnavailable)?
        }
    };

    if !allowed {
        return Err(GitServiceError::AccessDenied(
            "insufficient repository permission",
        ));
    }

    Ok(repo)
}

/// The gate of a `git-lfs-transfer` session that is already open: the question
/// its `exec` was admitted by, asked again.
struct OpenTransfer<'a> {
    db: &'a DatabaseConnection,
    service: &'static str,
    /// The repository the session was opened on. It may be renamed while that is
    /// open, and its path come to name another one.
    repo_id: i64,
    identity: Option<&'a AuthenticatedIdentity>,
}

impl rg_core::lfs::transfer::TransferGate for OpenTransfer<'_> {
    fn ask(&self) -> rg_core::lfs::transfer::Admission<'_> {
        Box::pin(async move {
            let address = rg_core::repo::service::current_address(self.db, self.repo_id);
            let Some((owner, name)) = address.await? else {
                return Ok(None);
            };
            let path = format!("{owner}/{name}.git");
            let repo =
                match authorize_git_service(self.db, self.service, &path, self.identity).await {
                    Ok(repo) if repo.id == self.repo_id => repo,
                    Ok(_) => return Ok(None),
                    Err(GitServiceError::ServerUnavailable(error)) => return Err(error),
                    Err(_) => return Ok(None),
                };
            // `git lfs unlock --force` takes someone else's lock away, which
            // the HTTP locking API reserves to an administrator.
            let administers = match self.identity {
                Some(AuthenticatedIdentity::User { user_id, .. })
                    if self.service == "git-receive-pack" =>
                {
                    rg_core::repo::service::can_admin_repo(self.db, &repo, Some(*user_id)).await?
                }
                _ => false,
            };
            Ok(Some(rg_core::lfs::transfer::Admitted { administers }))
        })
    }
}

/// Build the extra receive-pack policy context without letting a failed lookup
/// tear down the SSH connection as an opaque handler error.
///
/// `repo_id` is the repository [`authorize_git_service`] let the push in to;
/// `repo_path` is what it was asked for by.
async fn load_receive_pack_context(
    shared: &Arc<SharedState>,
    repo_id: i64,
    repo_path: &str,
    identity: Option<&AuthenticatedIdentity>,
) -> std::result::Result<ReceivePackContext, GitServiceError> {
    let identity = identity.ok_or(GitServiceError::AuthenticationRequired)?;
    let actor_id = identity.user_id();

    Ok(ReceivePackContext {
        policy: load_push_policy(shared, repo_id, identity).await?,
        open: OpenPush {
            shared: shared.clone(),
            identity: identity.clone(),
            repo_path: repo_path.to_string(),
            repo_id,
        },
        actor_id,
        uploads: UploadActivity::of(repo_id),
        repo_id,
    })
}

/// The policy a push of `identity` meets at this moment.
///
/// A rule whose stored allow-list does not decode refuses the push as a server
/// failure: rejecting the ref instead would blame the pusher for a broken row,
/// and would be flatly wrong for a pusher who is on that list. No SSH
/// credential carries a token's narrowing, hence `false` and no write scope.
async fn load_push_policy(
    shared: &SharedState,
    repo_id: i64,
    identity: &AuthenticatedIdentity,
) -> std::result::Result<PushPolicy, GitServiceError> {
    rg_core::branch_protection::push_rules::load_receive_pack_policy(
        &rg_core::db::Db::new(shared.db.as_ref().clone(), shared.db_write.as_ref().clone()),
        repo_id,
        identity.user_id(),
        identity.deploy_key_id(),
        false,
        None,
        None,
    )
    .await
    .map_err(GitServiceError::ServerUnavailable)
}

fn deploy_key_allows(
    key: &rg_db::entities::deploy_key::Model,
    requested_repo_id: i64,
    service: &str,
) -> bool {
    match service {
        "git-upload-pack" => {
            rg_core::repo::service::deploy_key_permits(key, requested_repo_id, false)
        }
        "git-receive-pack" => {
            rg_core::repo::service::deploy_key_permits(key, requested_repo_id, true)
        }
        _ => false,
    }
}

/// Public entry point to start the SSH server.
pub async fn start_ssh_server(config: SshServerConfig) -> Result<()> {
    rg_core::ssh_state::watched(async move {
        let addr = config.listen_addr.clone();
        let mut server = SshServer::new(config)?;
        server.run(&addr).await
    })
    .await
}

/// Start the SSH server on a listener that is already bound.
///
/// Binding before spawning the server removes the port-reservation race from
/// embedders and test harnesses. It is also the right entry point for callers
/// that must bind while they still hold elevated privileges.
pub async fn start_ssh_server_on_listener(
    config: SshServerConfig,
    listener: tokio::net::TcpListener,
) -> Result<()> {
    rg_core::ssh_state::watched(async move {
        let mut server = SshServer::new(config)?;
        server.run_on_listener(&listener).await
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::{
        check_host_key_readable, deploy_key_allows, drain_git_sessions, ensure_host_key,
        parse_exec_command, parse_repo_owner_name, push_timeout_falling_back_to, split_git_session,
        with_git_timeout, with_push_timeout, write_new_host_key, AppliedRefUpdates, ExecCommand,
        GitBudgetElapsed, GitServiceError, ReceivePackOutcome, RefUpdate, UploadActivity,
    };
    use std::sync::Arc;
    use std::time::Duration;

    #[allow(dead_code)]
    mod rust_source {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/support/rust_source.rs"
        ));
    }

    fn one_production_call(
        source: &str,
        function: &str,
        name: &str,
    ) -> Result<rust_source::CallSite, String> {
        let calls = rust_source::production_function_call_sites(source, function, &[name]);
        match calls.as_slice() {
            [call] => Ok(*call),
            _ => Err(format!(
                "expected one `{name}` call in production `{function}`, found {}",
                calls.len()
            )),
        }
    }

    fn ssh_post_push_tracking_contract(source: &str) -> Result<(), String> {
        let spawn = one_production_call(source, "exec_request", "delivery_tracker.spawn")?;
        let run = one_production_call(source, "exec_request", "run")?;
        if !rust_source::call_site_contains(source, spawn, run) {
            return Err(format!(
                "post-push run at lib.rs:{} is outside the tracked spawn at lib.rs:{}",
                run.line, spawn.line
            ));
        }
        Ok(())
    }

    fn without_production_call(source: &str, function: &str, name: &str) -> String {
        let call = one_production_call(source, function, name).expect("mutation target must exist");
        let name_at = source[..call.open_paren]
            .rfind(name)
            .expect("call name must precede its opening parenthesis");
        let mut mutated = source.to_owned();
        mutated.replace_range(name_at..name_at + name.len(), &" ".repeat(name.len()));
        mutated
    }

    /// The post-push hooks must stay on the *tracked* spawn path.
    ///
    /// `ssh_push_hook_tests` asserts the effect, but a bare `tokio::spawn`
    /// usually still finishes before that test reads the row, so the regression
    /// it guards is timing-dependent by nature. This one is not: only what the
    /// tracker owns can be drained on shutdown, so an untracked spawn here is
    /// the bug regardless of how the race lands. Mirrors the HTTP transport's
    /// `post_push_hooks_are_detached_through_the_delivery_tracker`.
    #[test]
    fn post_push_hooks_are_detached_through_the_delivery_tracker() {
        let source = include_str!("lib.rs");
        ssh_post_push_tracking_contract(source).unwrap_or_else(|error| panic!("{error}"));

        for name in ["delivery_tracker.spawn", "run"] {
            let mutated = without_production_call(source, "exec_request", name);
            assert!(
                ssh_post_push_tracking_contract(&mutated).is_err(),
                "removing `{name}` from production `exec_request` must fail this guard"
            );
        }
    }

    #[test]
    fn post_push_tracking_guard_ignores_non_code_decoys() {
        const SOURCE: &str = r####"
fn exec_request() {
    // delivery_tracker.spawn(hooks.run());
    let normal = "delivery_tracker.spawn(hooks.run())";
    let raw = r#"delivery_tracker.spawn(hooks.run())"#;
    let bytes = b"delivery_tracker.spawn(hooks.run())";
    let raw_bytes = br##"delivery_tracker.spawn(hooks.run())"##;
    delivery_tracker.spawn(async move {
        hooks.run();
    });
}

#[cfg(test)]
mod tests {
    fn decoy() {
        delivery_tracker.spawn(hooks.run());
    }
}
"####;

        ssh_post_push_tracking_contract(SOURCE).unwrap_or_else(|error| panic!("{error}"));
        let spawn = one_production_call(SOURCE, "exec_request", "delivery_tracker.spawn")
            .expect("live fixture spawn");
        let run = one_production_call(SOURCE, "exec_request", "run").expect("live fixture run");
        assert!(
            spawn.line < run.line,
            "fixture call lines must stay aligned to the original source"
        );

        for name in ["delivery_tracker.spawn", "run"] {
            let mutated = without_production_call(SOURCE, "exec_request", name);
            assert!(
                ssh_post_push_tracking_contract(&mutated).is_err(),
                "raw-source mutation must beat every retained non-code `{name}` decoy"
            );
        }
    }

    fn contains_identifier_bounded(haystack: &str, needle: &str) -> bool {
        haystack.match_indices(needle).any(|(at, _)| {
            let before = haystack[..at].chars().next_back();
            let after = haystack[at + needle.len()..].chars().next();
            !before.is_some_and(|ch| ch.is_alphanumeric() || ch == '_')
                && !after.is_some_and(|ch| ch.is_alphanumeric() || ch == '_')
        })
    }

    fn ssh_database_handle_contract(source: &str) -> Result<(), String> {
        let compact: String = rust_source::production_rust_code_only(source)
            .chars()
            .filter(|ch| !ch.is_whitespace())
            .collect();

        for forbidden in [
            "Option<DatabaseConnection>",
            "Option<Arc<DatabaseConnection>>",
        ] {
            if contains_identifier_bounded(&compact, forbidden) {
                return Err(format!(
                    "`{forbidden}` is back in the SSH server: an optional database handle turns \
                     every gate on this path into an `if let Some(db)` whose else-branch accepts \
                     everything (card_6cb7471a52b2)"
                ));
            }
        }
        Ok(())
    }

    /// The SSH database handle must stay mandatory.
    ///
    /// Every gate on this path is a database read — key auth, password auth,
    /// the per-exec repository permission, maintenance mode, branch and tag
    /// protection. So an optional handle here never described "a server
    /// without a database"; it described a server without authentication and
    /// without authorization, and that is what it did: the `None` arm was
    /// labelled "Phase 1 compat" and answered `Auth::Accept` to any key and
    /// any password (card_6cb7471a52b2).
    ///
    /// Nothing in the tree ever constructed that arm, which is precisely why
    /// no behavioural test can reach it — reintroducing the optionality is
    /// invisible until the day somebody writes the first `None`. The type is
    /// therefore the only place the guarantee can be checked, and this is that
    /// check.
    #[test]
    fn the_ssh_database_handle_cannot_be_made_optional_again() {
        let source = include_str!("lib.rs");
        ssh_database_handle_contract(source).unwrap_or_else(|error| panic!("{error}"));

        for forbidden in [
            "Option<DatabaseConnection>",
            "Option<Arc<DatabaseConnection>>",
        ] {
            let mutated = source.replacen(
                "pub db: DatabaseConnection,",
                &format!("pub db: {forbidden},"),
                1,
            );
            assert!(
                ssh_database_handle_contract(&mutated).is_err(),
                "returning the production database field to `{forbidden}` must fail the guard"
            );
        }
    }

    #[test]
    fn ssh_database_handle_guard_ignores_non_code_and_test_only_decoys() {
        const SOURCE: &str = r####"
// type LineComment = Option<DatabaseConnection>;
/* type BlockComment = Option<Arc<DatabaseConnection>>; */
const NORMAL: &str = "Option<DatabaseConnection>";
const RAW: &str = r#"Option<Arc<DatabaseConnection>>"#;
const BYTES: &[u8] = b"Option<DatabaseConnection>";
const RAW_BYTES: &[u8] = br##"Option<Arc<DatabaseConnection>>"##;
type NotOption = NotOption<DatabaseConnection>;

struct Config {
    pub db: DatabaseConnection,
}

#[cfg(test)]
mod tests {
    type Owned = Option<DatabaseConnection>;
    type Shared = Option<Arc<DatabaseConnection>>;
}
"####;

        ssh_database_handle_contract(SOURCE).unwrap_or_else(|error| panic!("{error}"));
    }

    /// The bind-mount trap: `docker compose up` with a missing `./ssh_host_key`
    /// leaves a *directory* at the mount point. `ensure_host_key` sees an
    /// existing path and steps aside, so the check must name the real cause
    /// instead of letting russh report a key-parse failure.
    #[test]
    fn host_key_directory_is_reported_as_a_bind_mount_mistake() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("ssh_host_key");
        std::fs::create_dir(&key_path).unwrap();

        let err = check_host_key_readable(&key_path).unwrap_err().to_string();

        assert!(err.contains("is a directory, not a file"), "{err}");
        assert!(err.contains("bind-mount"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_host_key_reports_the_uid_and_the_fix() {
        use std::os::unix::fs::PermissionsExt;

        // root ignores the permission bits, so this can only be observed as a
        // regular user.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("ssh_host_key");
        ensure_host_key(&key_path).unwrap();
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o000)).unwrap();

        let err = check_host_key_readable(&key_path).unwrap_err().to_string();

        assert!(err.contains("this process runs as uid="), "{err}");
        assert!(err.contains("chmod") || err.contains("chown"), "{err}");
    }

    /// A key the server can read is not the same as a key only the server can
    /// read. Anyone else who can read this file can answer as this host to
    /// every git client that has already accepted its fingerprint, so the check
    /// that carries "readable" in its name has to cover both halves.
    #[cfg(unix)]
    #[test]
    fn a_group_or_world_readable_host_key_is_refused_until_it_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("ssh_host_key");
        ensure_host_key(&key_path).unwrap();
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o644)).unwrap();

        let err = check_host_key_readable(&key_path).unwrap_err().to_string();

        assert!(err.contains(&key_path.display().to_string()), "{err}");
        assert!(err.contains("mode 0644"), "{err}");
        assert!(err.contains("chmod 600"), "{err}");

        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        check_host_key_readable(&key_path).expect("the same owner-only key must be accepted");
    }

    #[test]
    fn missing_host_key_is_generated_with_owner_only_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("nested").join("ssh_host_key");

        ensure_host_key(&key_path).unwrap();

        assert!(key_path.is_file());
        check_host_key_readable(&key_path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&key_path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    /// The key must be owner-only *as created*, not owner-only after a second
    /// step. Under a stock `umask` a `std::fs::write` lands on `0644`, and the
    /// `chmod` that used to follow is what a crash, a `SIGKILL` or a full disk
    /// gets to skip — after which nothing narrows it, because the generator
    /// only ever runs on a first start.
    #[cfg(unix)]
    #[test]
    fn a_generated_host_key_is_owner_only_from_its_first_byte() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("ssh_host_key");

        assert!(
            write_new_host_key(&key_path, b"PRIVATE KEY").unwrap(),
            "the first write is the one that creates the key"
        );

        let mode = std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "the host key was created {mode:04o}, so any other local account on this host can \
             answer as this server to every client that trusts its fingerprint"
        );
    }

    /// Two first starts of one instance race between `path.exists()` and the
    /// write. Both generate a key; the second must not replace the first, which
    /// by then may already have advertised its fingerprint to a client. A plain
    /// `std::fs::write` truncates instead, leaving the two processes serving
    /// different host identities from the same path.
    #[test]
    fn a_second_start_keeps_the_host_key_the_first_one_wrote() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("ssh_host_key");

        write_new_host_key(&key_path, b"the key clients already trust").unwrap();
        let created = write_new_host_key(&key_path, b"a second, competing host identity").unwrap();

        assert!(
            !created,
            "the second call must report that it created nothing"
        );
        assert_eq!(
            std::fs::read(&key_path).unwrap(),
            b"the key clients already trust",
            "the host identity on disk was replaced by a losing concurrent start"
        );
    }

    #[test]
    fn parses_git_command_with_quoted_repo_path() {
        assert_eq!(
            parse_exec_command("git-upload-pack '/alice/project.git'").unwrap(),
            ExecCommand::Git {
                service: "git-upload-pack".to_string(),
                repo_path: "alice/project.git".to_string(),
            }
        );
    }

    /// The shapes git-lfs actually sends: `ssh://` remotes pass `/owner/repo.git`,
    /// scp-style ones `owner/repo.git`, both bare; a hand-typed command may quote.
    #[test]
    fn parses_git_lfs_authenticate_in_every_shape_the_client_sends() {
        use rg_core::lfs::service::LfsActionKind;
        for (command, repo_path, operation) in [
            (
                "git-lfs-authenticate /alice/project.git download",
                "alice/project.git",
                LfsActionKind::Download,
            ),
            (
                "git-lfs-authenticate alice/project upload",
                "alice/project",
                LfsActionKind::Upload,
            ),
            (
                "git-lfs-authenticate '/alice/project.git' download",
                "alice/project.git",
                LfsActionKind::Download,
            ),
        ] {
            assert_eq!(
                parse_exec_command(command).unwrap(),
                ExecCommand::LfsAuthenticate {
                    repo_path: repo_path.to_string(),
                    operation,
                },
                "{command}"
            );
        }
    }

    /// `git-lfs-transfer` takes the same `<path> <operation>` shape as
    /// `git-lfs-authenticate`, the path bare or quoted.
    #[test]
    fn git_lfs_transfer_names_a_repository_and_an_operation() {
        use rg_core::lfs::service::LfsActionKind;
        for (command, repo_path, operation) in [
            (
                "git-lfs-transfer /alice/project.git upload",
                "alice/project.git",
                LfsActionKind::Upload,
            ),
            (
                "git-lfs-transfer 'alice/project.git' download",
                "alice/project.git",
                LfsActionKind::Download,
            ),
        ] {
            assert_eq!(
                parse_exec_command(command).unwrap(),
                ExecCommand::LfsTransfer {
                    repo_path: repo_path.to_string(),
                    operation,
                },
                "{command}"
            );
        }
    }

    /// Everything this port does not serve is a clean refusal with a message,
    /// never a handler error — russh turns that into a dropped connection.
    #[test]
    fn unsupported_and_malformed_commands_are_refusals_not_errors() {
        for command in [
            "git-lfs-transfer /alice/project.git verify",
            "git-lfs-transfer /alice/project.git",
            "git-upload-archive '/alice/project.git'",
            "git-lfs-authenticate /alice/project.git verify",
            "git-lfs-authenticate /alice/project.git",
            "git-lfs-authenticate",
            "git-upload-pack",
            "git-upload-pack ''",
            "",
            "ls -la",
        ] {
            assert!(
                matches!(
                    parse_exec_command(command),
                    Err(GitServiceError::NotOffered(_))
                ),
                "{command:?} must be refused as not offered"
            );
        }
    }

    #[test]
    fn parses_repo_owner_name_without_git_suffix() {
        let (owner, repo) = parse_repo_owner_name("alice/project").unwrap();

        assert_eq!(owner, "alice");
        assert_eq!(repo, "project");
    }

    #[test]
    fn parses_repo_owner_name_with_git_suffix() {
        let (owner, repo) = parse_repo_owner_name("alice/project.git").unwrap();

        assert_eq!(owner, "alice");
        assert_eq!(repo, "project");
    }

    #[test]
    fn rejects_nested_repo_paths_for_db_permission_lookup() {
        assert!(parse_repo_owner_name("alice/team/project").is_err());
    }

    #[test]
    fn deploy_keys_are_repository_scoped_and_respect_read_only() {
        let key = |read_only| rg_db::entities::deploy_key::Model {
            id: 1,
            repo_id: 7,
            created_by_id: None,
            title: "deploy".to_string(),
            public_key: String::new(),
            fingerprint: String::new(),
            read_only,
            created_at: chrono::Utc::now(),
            last_used_at: None,
        };
        assert!(deploy_key_allows(&key(true), 7, "git-upload-pack"));
        assert!(!deploy_key_allows(&key(true), 7, "git-receive-pack"));
        assert!(deploy_key_allows(&key(false), 7, "git-receive-pack"));
        assert!(!deploy_key_allows(&key(false), 8, "git-upload-pack"));
        assert!(!deploy_key_allows(&key(false), 8, "git-receive-pack"));
        assert!(!deploy_key_allows(&key(false), 7, "git-lfs-authenticate"));
    }

    /// The client speaks at 0.7 s of a 1 s budget and the exchange after it
    /// takes another 0.7 s: 1.4 s in all, which one shared budget would have
    /// killed. The wait for a `pre-push` hook is its own budget.
    #[tokio::test]
    async fn a_push_gets_a_fresh_budget_once_its_client_speaks() {
        let spoke = Arc::new(tokio::sync::Notify::new());
        let signal = spoke.clone();
        let res = with_push_timeout(1, &UploadActivity::of(1), spoke, async move {
            tokio::time::sleep(Duration::from_millis(700)).await;
            signal.notify_one();
            tokio::time::sleep(Duration::from_millis(700)).await;
            42
        })
        .await;
        assert_eq!(res, Ok(42));
    }

    /// A client that never sends its commands is still bounded, and the
    /// verdict says which wait ran out.
    #[tokio::test]
    async fn a_push_whose_client_never_speaks_elapses_awaiting_it() {
        let res = with_push_timeout(
            1,
            &UploadActivity::of(1),
            Arc::new(tokio::sync::Notify::new()),
            async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                42
            },
        )
        .await;
        assert_eq!(res, Err(GitBudgetElapsed::AwaitingClient));
    }

    /// Once the client has spoken, the exchange is held to the budget as before.
    #[tokio::test]
    async fn a_push_that_outruns_its_transfer_budget_elapses() {
        let spoke = Arc::new(tokio::sync::Notify::new());
        let signal = spoke.clone();
        let res = with_push_timeout(1, &UploadActivity::of(1), spoke, async move {
            signal.notify_one();
            tokio::time::sleep(Duration::from_secs(30)).await;
            42
        })
        .await;
        assert_eq!(res, Err(GitBudgetElapsed::Transfer));
    }

    /// With `git_stream_secs` off, a client that never sends its commands is
    /// still cut off: the idle watchdog no longer watches that wait, so without
    /// a bound of its own the push would hold its session for ever.
    #[tokio::test]
    async fn with_the_budget_off_a_silent_push_still_elapses_awaiting_it() {
        let res = push_timeout_falling_back_to(
            Duration::from_millis(300),
            0,
            &UploadActivity::of(1),
            Arc::new(tokio::sync::Notify::new()),
            async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                42
            },
        )
        .await;
        assert_eq!(res, Err(GitBudgetElapsed::AwaitingClient));
    }

    /// With `git_stream_secs` off, only the wait is bounded: once the client
    /// has spoken, the exchange may run past that bound, as an unbounded
    /// transfer always could.
    #[tokio::test]
    async fn with_the_budget_off_the_exchange_after_the_first_command_is_unbounded() {
        let spoke = Arc::new(tokio::sync::Notify::new());
        let signal = spoke.clone();
        let res = push_timeout_falling_back_to(
            Duration::from_millis(300),
            0,
            &UploadActivity::of(1),
            spoke,
            async move {
                signal.notify_one();
                tokio::time::sleep(Duration::from_millis(900)).await;
                42
            },
        )
        .await;
        assert_eq!(res, Ok(42));
    }

    #[tokio::test]
    async fn with_git_timeout_elapses_on_slow_future() {
        // An SSH git streaming handler slower than the wall-clock bound must
        // elapse so the caller kills git + closes the channel with exit != 0.
        let res = with_git_timeout(1, async {
            tokio::time::sleep(Duration::from_secs(30)).await;
            42
        })
        .await;
        assert!(res.is_err(), "slow future should elapse");
    }

    fn landed_update() -> RefUpdate {
        RefUpdate {
            old_sha: "0".repeat(40),
            new_sha: "a".repeat(40),
            refname: "refs/heads/main".to_string(),
            status: "ok".to_string(),
            message: "ok".to_string(),
        }
    }

    /// The branch has moved and only the report-status was lost. The client is
    /// still owed exit 1 — it does not know what happened to its push — but the
    /// hooks are owed the update, because the retry that would re-trigger them
    /// carries no objects and is answered `Everything up-to-date`
    /// (card_abd7384eed60).
    #[test]
    fn a_push_whose_report_status_died_still_yields_its_ref_updates() {
        let (result, applied) = split_git_session(
            Ok(Some(ReceivePackOutcome {
                ref_updates: vec![landed_update()],
                report_status: Err(anyhow::anyhow!("client hung up")),
            })),
            &AppliedRefUpdates::new(),
        );

        assert!(
            result.is_err(),
            "the client never got its report-status, so the session is a failure to it"
        );
        assert_eq!(
            applied
                .as_deref()
                .map(|updates| updates.iter().map(|u| u.refname.as_str()).collect()),
            Some(vec!["refs/heads/main"]),
            "the hooks are owed the ref updates of a push that already landed"
        );
    }

    /// The other three shapes a finished session takes.
    #[test]
    fn a_delivered_push_a_fetch_and_an_early_failure_split_the_expected_way() {
        let (result, applied) = split_git_session(
            Ok(Some(ReceivePackOutcome {
                ref_updates: vec![landed_update()],
                report_status: Ok(()),
            })),
            &AppliedRefUpdates::new(),
        );
        assert!(result.is_ok());
        assert_eq!(applied.map(|updates| updates.len()), Some(1));

        let (result, applied) = split_git_session(Ok(None), &AppliedRefUpdates::new());
        assert!(result.is_ok());
        assert!(applied.is_none(), "a fetch owes no post-push hooks");

        let (result, applied) = split_git_session(
            Err(anyhow::anyhow!("pack indexing failed")),
            &AppliedRefUpdates::new(),
        );
        assert!(result.is_err());
        assert!(
            applied.is_none(),
            "a session that failed before the point of no return wrote no ref"
        );
    }

    /// The wall-clock budget bounds the whole handler, so it elapses over a push
    /// whose refs are already written just as readily as over one that never
    /// started — and it drops the future, so no `ReceivePackOutcome` ever comes
    /// back to say which happened. The client still gets exit 1 (it does not
    /// know what became of its push), but the branch has moved and its retry
    /// carries no objects, so CI, the `push` webhook, the watch fan-out and the
    /// open-PR head-SHA refresh are owed the update (card_ca431156e7df).
    #[test]
    fn a_session_cancelled_after_its_refs_landed_still_yields_them() {
        let applied = AppliedRefUpdates::new();
        applied.record(&[landed_update()]);

        let (result, landed) =
            split_git_session(Err(anyhow::anyhow!("git operation timed out")), &applied);

        assert!(
            result.is_err(),
            "the client is owed exit 1: it never heard what became of its push"
        );
        assert_eq!(
            landed
                .as_deref()
                .map(|updates| updates.iter().map(|u| u.refname.as_str()).collect()),
            Some(vec!["refs/heads/main"]),
            "an elapsed budget drops the handler, so the sink is the only place these survive"
        );
    }

    #[tokio::test]
    async fn with_git_timeout_passes_fast_future() {
        let res = with_git_timeout(30, async { 7 }).await;
        assert_eq!(res.ok(), Some(7), "fast future should complete, not elapse");
    }

    #[tokio::test]
    async fn with_git_timeout_zero_disables_bound() {
        // 0 = opt out: the future runs unbounded and its value passes through.
        let res = with_git_timeout(0, async { 5 }).await;
        assert_eq!(res.ok(), Some(5));
    }

    /// Read a process's state char from `/proc/<pid>/stat`, or `None` if it no
    /// longer exists. `'Z'` = zombie (killed, awaiting reap). `comm` may contain
    /// spaces/parens, so split on the last `)`.
    #[cfg(target_os = "linux")]
    fn proc_state(pid: u32) -> Option<char> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let after = stat.rsplit_once(')')?.1;
        after
            .split_whitespace()
            .next()
            .and_then(|s| s.chars().next())
    }

    /// The core anti-zombie guarantee: the git subprocess lives *inside* the
    /// future, so when `with_git_timeout` drops that future on elapse,
    /// `kill_on_drop` reaps it — it must not keep running. Emulated here with a
    /// long `sleep` child (the SSH git handlers spawn their child the same
    /// `kill_on_drop` way via `spawn_async`).
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn with_git_timeout_kills_child_on_elapse() {
        use tokio::io::AsyncReadExt;

        let child = tokio::process::Command::new("sleep")
            .arg("60")
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn sleep");
        let pid = child.id().expect("child pid");
        assert!(
            proc_state(pid).is_some(),
            "child should be alive before timeout"
        );

        // The child is owned *inside* the future, mirroring the real handlers.
        let res = with_git_timeout(1, async move {
            let mut child = child;
            let mut buf = Vec::new();
            // This never completes within the bound — the child sleeps 60s.
            if let Some(mut out) = child.stdout.take() {
                drop(out.read_to_end(&mut buf).await);
            }
            buf
        })
        .await;
        assert!(res.is_err(), "slow child future should elapse");

        // After the future is dropped, kill_on_drop must have killed the child.
        // Poll briefly — reaping is asynchronous.
        let mut killed = false;
        for _ in 0..50 {
            match proc_state(pid) {
                None | Some('Z') => {
                    killed = true;
                    break;
                }
                _ => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
        assert!(
            killed,
            "child must be killed/zombie after timeout drop, not still running"
        );
    }

    /// The half of the stop path that decides whether a push survives a
    /// `SIGTERM`. Before it existed, the git session was a bare `tokio::spawn`
    /// nobody owned: the runtime went down and `git-receive-pack` was severed
    /// in the middle of writing objects, while the same push over HTTP was
    /// drained (card_5317e172fd25).
    #[tokio::test]
    async fn a_session_still_streaming_is_waited_for_within_the_grace_window() {
        let sessions = rg_core::task_tracker::TaskTracker::new();
        let finished = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = finished.clone();
        sessions.spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
        });

        assert!(
            drain_git_sessions(&sessions, Duration::from_secs(5)).await,
            "a session that finishes inside the window must be reported as drained"
        );
        assert!(
            finished.load(std::sync::atomic::Ordering::SeqCst),
            "the drain returned before the session it was waiting for had finished"
        );
    }

    /// The other half: the wait is bounded. A wedged peer must not hold the
    /// process open past the window the operator configured — the caller
    /// disconnects on `false`.
    #[tokio::test]
    async fn a_session_that_outlasts_the_window_ends_the_wait_rather_than_the_process() {
        let sessions = rg_core::task_tracker::TaskTracker::new();
        sessions.spawn(async { tokio::time::sleep(Duration::from_secs(30)).await });

        assert!(
            !drain_git_sessions(&sessions, Duration::from_millis(50)).await,
            "the drain must give up on a session that outlasts the grace window"
        );
    }

    /// An idle server stops at once. Closing is what makes `wait()` terminate at
    /// all, and skipping the wait on an empty tracker is what keeps every
    /// ordinary restart from pausing for the whole grace window.
    #[tokio::test]
    async fn an_idle_server_does_not_pause_for_the_grace_window() {
        let sessions = rg_core::task_tracker::TaskTracker::new();
        let started = tokio::time::Instant::now();

        assert!(drain_git_sessions(&sessions, Duration::from_secs(30)).await);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "an empty tracker was waited on: {:?}",
            started.elapsed()
        );
    }

    /// The public address-based entry point used by ordinary `plombir-git serve`
    /// must reach the same shutdown-aware accept loop as the pre-bound listener
    /// entry point used by the integration harness.
    ///
    /// A signal published before startup removes socket/readiness races from
    /// this regression: the production entry point still has to bind a real
    /// listener, then observe the pending signal and return. The old
    /// `SshServer::run` called russh's `run_on_address` directly, bypassing the
    /// only `tokio::select!` that listened for shutdown, so it timed out here.
    #[tokio::test]
    async fn production_start_entrypoint_observes_a_pending_shutdown() {
        let dir = tempfile::tempdir().expect("create SSH shutdown test directory");
        let db_path = dir.path().join("test.db");
        let db = rg_db::connect_with_pool(
            &format!("sqlite://{}?mode=rwc", db_path.display()),
            rg_db::TEST_CONNECT_TIMEOUT_SECS,
            60,
            2,
        )
        .await
        .expect("connect SSH shutdown test database");
        rg_db::run_migrations(&db)
            .await
            .expect("migrate SSH shutdown test database");

        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        shutdown_tx
            .send(true)
            .expect("publish shutdown before starting the SSH server");

        let result = tokio::time::timeout(
            Duration::from_secs(3),
            super::start_ssh_server(super::SshServerConfig {
                host_key_path: dir.path().join("host_ed25519"),
                listen_addr: "127.0.0.1:0".to_string(),
                repo_root: dir.path().join("repos"),
                db_write: db.clone(),
                db,
                instance_settings: Default::default(),
                git_stream_timeout_secs: 300,
                git_idle_timeout_secs: 30,
                shutdown: Some(shutdown_rx),
                shutdown_grace_secs: 1,
                post_push: None,
                lfs: None,
                storage_limits: Default::default(),
            }),
        )
        .await
        .expect("production SSH entry point ignored the pending shutdown signal");

        result.expect("production SSH entry point stopped cleanly");
    }

    /// A server over an empty database with `limits` in place of the shipped
    /// ones, listening on an ephemeral port.
    async fn limited_server(
        limits: super::ConnectionLimits,
    ) -> (
        tempfile::TempDir,
        std::net::SocketAddr,
        tokio::task::JoinHandle<()>,
    ) {
        let (dir, mut server) = test_server().await;
        server.limits = limits;
        let (addr, task) = serve(server).await;
        (dir, addr, task)
    }

    /// A server over an empty database, not listening yet.
    async fn test_server() -> (tempfile::TempDir, super::SshServer) {
        let dir = tempfile::tempdir().expect("create SSH limits test directory");
        let db = rg_db::connect_with_pool(
            &format!("sqlite://{}?mode=rwc", dir.path().join("test.db").display()),
            rg_db::TEST_CONNECT_TIMEOUT_SECS,
            60,
            2,
        )
        .await
        .expect("connect SSH limits test database");
        rg_db::run_migrations(&db)
            .await
            .expect("migrate SSH limits test database");
        let server = super::SshServer::new(super::SshServerConfig {
            host_key_path: dir.path().join("host_ed25519"),
            listen_addr: "127.0.0.1:0".to_string(),
            repo_root: dir.path().join("repos"),
            db_write: db.clone(),
            db,
            instance_settings: Default::default(),
            git_stream_timeout_secs: 300,
            git_idle_timeout_secs: 30,
            shutdown: None,
            shutdown_grace_secs: 1,
            post_push: None,
            lfs: None,
            storage_limits: Default::default(),
        })
        .expect("build SSH server");
        (dir, server)
    }

    /// Run `server` on an ephemeral port.
    async fn serve(
        mut server: super::SshServer,
    ) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind SSH limits listener");
        let addr = listener.local_addr().expect("read SSH limits address");
        let task = tokio::spawn(async move {
            server
                .run_on_listener(&listener)
                .await
                .expect("the SSH limits test server stopped with an error");
        });
        (addr, task)
    }

    /// card_bb8b4fad6bd1: a client that leaves or talks nonsense is not this
    /// server's error; a handler that failed is, whatever it failed on.
    #[test]
    fn only_the_clients_own_doing_is_kept_out_of_the_error_log() {
        use super::HandlerError;
        use std::io::ErrorKind;

        for error in [
            russh::Error::IO(ErrorKind::UnexpectedEof.into()),
            russh::Error::IO(ErrorKind::ConnectionReset.into()),
            russh::Error::Disconnect,
            russh::Error::InactivityTimeout,
            russh::Error::Version,
            russh::Error::NoCommonAlgo {
                kind: russh::AlgorithmKind::Kex,
                ours: Vec::new(),
                theirs: Vec::new(),
            },
            russh::Error::PacketSize(usize::MAX),
        ] {
            let error = HandlerError::from(error);
            assert!(error.is_the_clients_doing(), "{error}");
        }

        for error in [
            HandlerError::from(anyhow::anyhow!("database is locked")),
            // Also when what failed underneath was a read or a write.
            HandlerError::from(anyhow::Error::from(std::io::Error::from(
                ErrorKind::UnexpectedEof,
            ))),
            HandlerError::from(russh::Error::InvalidConfig("no host key".to_string())),
        ] {
            assert!(!error.is_the_clients_doing(), "{error}");
        }
    }

    #[tokio::test]
    async fn a_connection_sends_what_is_written_to_it_at_once() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let _client = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (socket, _peer) = super::accept(&listener).await.unwrap();
        assert!(socket.nodelay().unwrap());
    }

    /// card_fe9146a4f067: which failures of `accept()` pass, how long they are
    /// waited out, and what `/health` is told meanwhile.
    #[tokio::test(start_paused = true)]
    async fn a_failing_accept_is_waited_out_unless_the_socket_is_gone() {
        use rg_core::ssh_state::{current, listening, SshState};
        use std::io::{Error, ErrorKind};

        // Out of descriptors for a minute, and then nobody comes.
        listening();
        let start = tokio::time::Instant::now();
        let attempts = std::cell::RefCell::new(Vec::new());
        let quiet = super::next_connection(|| {
            attempts.borrow_mut().push(start.elapsed());
            async move {
                if start.elapsed() < Duration::from_secs(60) {
                    return Err::<(), _>(Error::other("too many open files"));
                }
                std::future::pending().await
            }
        });
        tokio::pin!(quiet);
        let wait = |secs| tokio::time::sleep(Duration::from_secs(secs));
        tokio::select! {
            _ = &mut quiet => panic!("nobody connected"),
            () = wait(30) => {}
        }
        assert!(matches!(current(), SshState::Down(reason) if reason.contains("too many")));
        tokio::select! {
            _ = &mut quiet => panic!("nobody connected"),
            () = wait(40) => {}
        }
        assert_eq!(current(), SshState::Listening, "it waits for clients again");
        let attempts = attempts.borrow().clone();
        assert!(attempts.len() < 25, "a busy loop: {}", attempts.len());
        assert!(
            attempts
                .windows(2)
                .all(|pair| pair[1] - pair[0] <= super::ACCEPT_PAUSE_MAX + Duration::from_millis(5)),
            "a pause above the ceiling: {attempts:?}"
        );

        // A client that hung up costs the next one nothing.
        let mut left = 3;
        let before = tokio::time::Instant::now();
        let next = super::next_connection(|| {
            left -= 1;
            std::future::ready(if left > 0 {
                Err(Error::from(ErrorKind::ConnectionAborted))
            } else {
                Ok("connected")
            })
        });
        assert_eq!(next.await.unwrap(), "connected");
        assert_eq!(before.elapsed(), Duration::ZERO);

        let gone = super::next_connection(|| {
            std::future::ready(Err::<(), _>(Error::from(ErrorKind::InvalidInput)))
        });
        assert!(gone.await.is_err(), "a socket that no longer listens");
    }

    /// Read from a raw connection until the server closes it; the bytes it
    /// sent first.
    async fn read_until_closed(stream: &mut tokio::net::TcpStream, within: Duration) -> Vec<u8> {
        use tokio::io::AsyncReadExt as _;
        let mut seen = Vec::new();
        let mut buf = [0u8; 1024];
        tokio::time::timeout(within, async {
            loop {
                match stream.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => seen.extend_from_slice(&buf[..n]),
                }
            }
        })
        .await
        .expect("the server did not close the connection in time");
        seen
    }

    /// card_b14a241b1e18: a connection that never authenticates — here, one
    /// that never even sends its version line — is closed at the deadline
    /// instead of holding its place for russh's 600 s.
    #[tokio::test]
    async fn an_unauthenticated_connection_is_closed_at_the_deadline() {
        let (_dir, addr, task) = limited_server(super::ConnectionLimits {
            pre_auth: Duration::from_millis(300),
            ..super::CONNECTION_LIMITS
        })
        .await;

        let mut silent = tokio::net::TcpStream::connect(addr).await.unwrap();
        let started = tokio::time::Instant::now();
        let banner = read_until_closed(&mut silent, Duration::from_secs(10)).await;
        assert!(
            banner.starts_with(b"SSH-2.0-"),
            "the server spoke first: {banner:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "closed after {:?}, not at the 300 ms deadline",
            started.elapsed()
        );
        task.abort();
    }

    /// The other half of the deadline: a client that completes the key
    /// exchange and then never authenticates is disconnected too.
    #[tokio::test]
    async fn a_handshaken_but_unauthenticated_connection_is_closed_at_the_deadline() {
        struct AnyHostKey;
        impl russh::client::Handler for AnyHostKey {
            type Error = russh::Error;
            async fn check_server_key(
                &mut self,
                _key: &russh::keys::PublicKeyOrCertificate,
            ) -> Result<bool, Self::Error> {
                Ok(true)
            }
        }

        let (_dir, addr, task) = limited_server(super::ConnectionLimits {
            pre_auth: Duration::from_millis(500),
            ..super::CONNECTION_LIMITS
        })
        .await;
        let client = russh::client::connect(
            std::sync::Arc::new(russh::client::Config::default()),
            addr,
            AnyHostKey,
        )
        .await
        .expect("the key exchange completes inside the deadline");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !client.is_closed() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "an unauthenticated connection outlived its deadline"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        task.abort();
    }

    /// A silent client is asked whether it is there, and an answer keeps its
    /// connection past the inactivity timeout: a `git-lfs-transfer` session may
    /// wait for hours (card_a257909bb053). A connection nothing runs on has no
    /// such claim: a forgotten `ControlMaster` answers for ever, and 32 of them
    /// kept everybody behind their address out (W9E-R1).
    #[tokio::test]
    async fn an_answering_client_is_kept_only_while_a_command_of_its_runs() {
        struct AnyHostKey;
        impl russh::client::Handler for AnyHostKey {
            type Error = russh::Error;
            async fn check_server_key(
                &mut self,
                _key: &russh::keys::PublicKeyOrCertificate,
            ) -> Result<bool, Self::Error> {
                Ok(true)
            }
        }

        let (_dir, mut server) = test_server().await;
        let config = Arc::get_mut(&mut server.config).expect("nobody else has the config yet");
        let inactivity = config.inactivity_timeout.expect("dead clients are dropped");
        assert_eq!(config.keepalive_interval, Some(super::KEEPALIVE));
        assert!(super::KEEPALIVE < inactivity);
        assert!(super::KEEPALIVE > super::CONNECTION_LIMITS.pre_auth);
        // The same proportion, sooner.
        config.inactivity_timeout = Some(Duration::from_secs(2));
        config.keepalive_interval = Some(Duration::from_millis(400));

        // Authenticated: before that a client answers no questions.
        let db = Arc::clone(&server.shared.db);
        let user = rg_db::ops::user_ops::create_user(&db, "quiet", "quiet@example.test", "", "Q")
            .await
            .expect("create a user");
        let repo_root = Arc::clone(&server.shared.repo_root);
        rg_core::repo::service::create_repo(&db, user.id, "repo", None, true, &repo_root, None)
            .await
            .expect("create a repository");
        let key = registered_key(&db, user.id).await;
        let (addr, task) = serve(server).await;
        #[expect(
            clippy::async_yields_async,
            reason = "a client is a future of its own end, and the test wants the client"
        )]
        let connect = || async {
            let mut client = russh::client::connect(
                Arc::new(russh::client::Config::default()),
                addr,
                AnyHostKey,
            )
            .await
            .expect("connect");
            let key = russh::keys::PrivateKeyWithHashAlg::new(Arc::clone(&key), None);
            assert!(client
                .authenticate_publickey("git", key)
                .await
                .expect("authenticate")
                .success());
            client
        };

        let unused = connect().await;
        // A channel nothing was started on is no use either.
        let opened = connect().await;
        let _channel = opened.channel_open_session().await.expect("a channel");
        let at_work = connect().await;
        let session = at_work.channel_open_session().await.expect("a channel");
        session
            .exec(true, "git-lfs-transfer '/quiet/repo.git' download")
            .await
            .expect("start git-lfs-transfer");

        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(
            !at_work.is_closed(),
            "a client with a running command was taken for a dead one"
        );
        assert!(
            unused.is_closed(),
            "a connection nothing runs on outlived the inactivity timeout"
        );
        assert!(
            opened.is_closed(),
            "a connection with an unused channel outlived the inactivity timeout"
        );

        // From the end of its last command on it is like the others.
        session.close().await.expect("end git-lfs-transfer");
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(
            at_work.is_closed(),
            "a connection whose command ended outlived the inactivity timeout"
        );
        task.abort();
    }

    /// Every warning and error, one line each, as an operator sees them.
    #[derive(Clone, Default)]
    struct Warnings(Arc<std::sync::Mutex<Vec<String>>>);

    impl Warnings {
        /// The lines about `peer`, once there is one.
        async fn about(&self, peer: std::net::SocketAddr) -> Vec<String> {
            let peer = peer.to_string();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            loop {
                let mut lines = self.0.lock().unwrap().clone();
                lines.retain(|line| line.contains(&peer));
                if !lines.is_empty() || tokio::time::Instant::now() >= deadline {
                    return lines;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }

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

    /// W9E-R2: guessing passwords for names nobody has, and asking which keys
    /// are registered here, left nothing in the log an operator or fail2ban
    /// reads. One line for each connection says it, and does not repeat a name
    /// that may be a password typed into the wrong field. A client that never
    /// tried to log in is no such thing.
    #[tokio::test]
    async fn a_connection_that_tried_to_log_in_and_did_not_leaves_one_warning() {
        struct AnyHostKey;
        impl russh::client::Handler for AnyHostKey {
            type Error = russh::Error;
            async fn check_server_key(
                &mut self,
                _key: &russh::keys::PublicKeyOrCertificate,
            ) -> Result<bool, Self::Error> {
                Ok(true)
            }
        }
        /// Asks whether a key is held, and keeps to itself that it has none.
        struct NoSignature;
        impl russh::Signer for NoSignature {
            type Error = anyhow::Error;
            async fn auth_sign(
                &mut self,
                _key: &russh::keys::agent::AgentIdentity,
                _hash: Option<russh::keys::HashAlg>,
                _data: Vec<u8>,
            ) -> Result<Vec<u8>, Self::Error> {
                Err(anyhow::anyhow!("no signature"))
            }
        }

        let warnings = Warnings::default();
        let _subscribed = tracing::subscriber::set_default(warnings.clone());
        let (_dir, server) = test_server().await;
        let db = Arc::clone(&server.shared.db);
        let user = rg_db::ops::user_ops::create_user(&db, "held", "held@example.test", "", "H")
            .await
            .expect("create a user");
        let key = registered_key(&db, user.id).await;
        let (addr, task) = serve(server).await;
        // Each connection is known in the log by its own address.
        let connect = || async {
            let stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
            let local = stream.local_addr().expect("the client's address");
            let client = russh::client::connect_stream(
                Arc::new(russh::client::Config::default()),
                stream,
                AnyHostKey,
            )
            .await
            .expect("the SSH handshake");
            (client, local)
        };

        let (mut guessing, guesser) = connect().await;
        for _ in 0..2 {
            let answer = guessing
                .authenticate_password("hunter2-typed-as-a-name", "guess")
                .await
                .expect("try a password");
            assert!(!answer.success());
        }
        drop(guessing);
        let said = warnings.about(guesser).await;
        assert_eq!(said.len(), 1, "one line for the connection: {said:?}");
        assert!(said[0].contains("password_attempts=2"), "{said:?}");
        assert!(!said[0].contains("hunter2"), "{said:?}");

        let (mut asking, asker) = connect().await;
        let answer = asking
            .authenticate_publickey_with("git", key.public_key().clone(), None, &mut NoSignature)
            .await;
        assert!(answer.is_err(), "the server asked for a signature");
        drop(asking);
        let said = warnings.about(asker).await;
        assert_eq!(said.len(), 1, "one line for the connection: {said:?}");
        assert!(said[0].contains("unsigned_key_offers=1"), "{said:?}");

        // One that logs in, and one that only looked at the server.
        let (mut own, owner) = connect().await;
        let signed = russh::keys::PrivateKeyWithHashAlg::new(Arc::clone(&key), None);
        assert!(own
            .authenticate_publickey("git", signed)
            .await
            .expect("authenticate")
            .success());
        drop(own);
        let (looking, scanner) = connect().await;
        drop(looking);
        tokio::time::sleep(Duration::from_secs(1)).await;
        let all = warnings.0.lock().unwrap().join("\n");
        for peer in [owner, scanner] {
            assert!(!all.contains(&peer.to_string()), "{all}");
        }
        task.abort();
    }

    /// A key `user_id` may log in with.
    async fn registered_key(
        db: &sea_orm::DatabaseConnection,
        user_id: i64,
    ) -> Arc<russh::keys::PrivateKey> {
        let key =
            russh::keys::PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519)
                .expect("generate a key");
        let public_key = key.public_key().to_openssh().expect("print the key");
        rg_db::ops::ssh_key_ops::create(
            db,
            rg_db::entities::ssh_key::ActiveModel {
                id: sea_orm::NotSet,
                user_id: sea_orm::Set(user_id),
                title: sea_orm::Set("laptop".to_string()),
                fingerprint: sea_orm::Set(
                    rg_core::auth::ssh_key::fingerprint_from_openssh(&public_key)
                        .expect("a fingerprint"),
                ),
                public_key: sea_orm::Set(public_key),
                created_at: sea_orm::Set(chrono::Utc::now()),
                last_used_at: sea_orm::Set(None),
            },
        )
        .await
        .expect("register the key");
        Arc::new(key)
    }

    /// card_b14a241b1e18: one source holds at most `per_source` connections;
    /// the next is closed before the server says anything, and the place comes
    /// back when one of the open ones ends.
    #[tokio::test]
    async fn one_source_holds_at_most_its_connections() {
        let (_dir, addr, task) = limited_server(super::ConnectionLimits {
            per_source: 2,
            ..super::CONNECTION_LIMITS
        })
        .await;

        async fn banner(stream: &mut tokio::net::TcpStream) -> [u8; 8] {
            use tokio::io::AsyncReadExt as _;
            let mut buf = [0u8; 8];
            tokio::time::timeout(Duration::from_secs(5), stream.read_exact(&mut buf))
                .await
                .expect("no banner")
                .expect("read banner");
            buf
        }
        let mut first = tokio::net::TcpStream::connect(addr).await.unwrap();
        assert_eq!(&banner(&mut first).await, b"SSH-2.0-");
        let mut second = tokio::net::TcpStream::connect(addr).await.unwrap();
        assert_eq!(&banner(&mut second).await, b"SSH-2.0-");

        let mut third = tokio::net::TcpStream::connect(addr).await.unwrap();
        assert!(
            read_until_closed(&mut third, Duration::from_secs(5))
                .await
                .is_empty(),
            "the third connection from one source must be closed unanswered"
        );

        drop(first);
        let mut admitted = false;
        for _ in 0..50 {
            let mut retry = tokio::net::TcpStream::connect(addr).await.unwrap();
            let mut buf = [0u8; 8];
            use tokio::io::AsyncReadExt as _;
            if let Ok(Ok(_)) =
                tokio::time::timeout(Duration::from_millis(200), retry.read_exact(&mut buf)).await
            {
                admitted = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(admitted, "a closed connection's place came back");
        drop(second);
        task.abort();
    }
}
