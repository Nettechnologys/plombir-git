//! Plombir Git HTTP server implementation using Axum.
//!
//! Provides:
//!  - Git Smart HTTP protocol endpoints (`/git/...`)
//!  - REST API (`/api/v1/...`)
//!  - Health check (`/health`)
//!  - TLS/HTTPS support (rustls)
//!  - API pagination
//!
//! The implementation is split across focused submodules:
//!  - [`routes`] — router assembly and the full route table
//!  - [`handlers`] — health, SPA fallback, OpenAPI/Swagger handlers
//!  - [`git_http`] — Git Smart HTTP endpoints + post-push hooks
//!  - [`pat_auth`] — PAT ⇄ JWT bridging and git actor extraction

// Handlers' helpers return `axum::response::Response` as their refusal: it is
// what the handler hands back unchanged, and it is at least 128 bytes. Clippy
// 1.99 started applying `result_large_err` to `async fn`, which turned twenty
// of these helpers red at once. Boxing the refusal would add an allocation to
// every refused request to move a value one frame up.
#![allow(clippy::result_large_err)]

pub mod api;
pub mod build_info;
pub mod client_ip;
pub mod error;
pub mod git_v2;
pub mod hearing;
pub mod instance;
pub mod layer_room;
pub mod live_job_log;
pub mod metrics;
pub mod middleware;
pub mod oci;
pub mod openapi;
pub mod pagination;
pub mod rate_limit;
pub mod route_table;
pub mod security;
pub mod upload_room;
pub mod ws;

mod agent_scope;
mod archive_lfs;
mod body_limit;
mod carried_out;
mod content_disposition;
mod failure_words;
mod git_http;
mod handlers;
mod html_url;
mod http_server;
mod http_stream;
mod instants;
mod issued_to;
mod log_redaction;
mod npm_errors;
mod nul;
mod public_url;
mod refusal;
mod registry_challenge;
mod repo_redirect;
mod same_origin;
mod static_files;
mod stored_file;
// Public for the same reason `route_table` is: `required_pat_scope` states
// which token family a route belongs to, and the only way to check that
// statement against the levels the route table declares is for a test to be
// able to call it. Everything else in the module stays `pub(crate)`.
pub mod pat_auth;
mod routes;

pub use http_server::HttpConnectionLimits;

// Public so a test can prove the per-route binding by itself: an HTTP client
// has no way to attach a request extension, which is the whole reason the
// marker is one, so only in-process code can ever hand the router this type.
// The binding has to be shown refusing a path no tool builds any more, and a
// test that went through the MCP endpoint would be stopped by the argument
// escaping first.
pub use agent_scope::McpToolCall;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
#[cfg(feature = "test-support")]
use axum::Router;
use rg_core::package_registry::oci::OciStorage;
use sea_orm::DatabaseConnection;

/// Default directory holding the built SPA bundle, relative to the server CWD.
pub const DEFAULT_SPA_BUILD_DIR: &str = handlers::WEB_BUILD_DIR;
/// Default maximum size of one decoded package artifact (512 MiB).
pub const DEFAULT_PACKAGE_UPLOAD_MAX_BYTES: usize = 512 * 1024 * 1024;

/// Shared application state injected into every Axum handler via `State<AppState>`.
#[derive(Clone)]
pub struct AppState {
    pub repo_root: Arc<PathBuf>,
    /// Maximum decoded package artifact size. Protocol envelopes receive only
    /// bounded encoding headroom; this remains the stored-file ceiling.
    pub package_upload_max_bytes: usize,
    /// `[limits]` — the opt-in per-repository storage budget and the session,
    /// release and cache entry ceilings, checked through
    /// [`rg_core::storage_quota`]. Every one unset by default.
    pub storage_limits: rg_core::storage_quota::StorageLimits,
    /// Directory holding the built SPA bundle. Production resolves it from
    /// `[server].web_root` or [`DEFAULT_SPA_BUILD_DIR`]; tests can inject a
    /// temp fixture without mutating process-global cwd or env.
    pub spa_build_dir: Arc<PathBuf>,
    pub db: DatabaseConnection,
    /// The pool steady background writers queue on (card_bb685235de6f): on a
    /// file-backed SQLite instance a separate pool of one connection, so the
    /// Background CI, notification and board writers wait for it in the pool's
    /// queue rather than in SQLite's busy handler on a connection a reader needs.
    /// Elsewhere it is `db` itself. See [`rg_db::open_write_pool`] for what
    /// may and may not be moved onto it.
    pub db_write: DatabaseConnection,
    /// Secret that signs and verifies session JWTs, PAT-derived tokens, CI job
    /// tokens and the short-lived sealed states (passkey ceremonies, SSO).
    pub jwt_secret: Arc<String>,
    /// Secret that encrypts data at rest: TOTP secrets, CI secrets, mirror and
    /// LDAP passwords, SSO client secrets, OAuth tokens.
    ///
    /// **Never reach for `jwt_secret` when you mean this one.** They were the
    /// same value until card_d740512de0a8, and that is exactly the bug: an
    /// operator told to rotate a leaked signing secret silently re-keyed the
    /// whole database, and found out one 500 at a time. `encryption_key`
    /// defaults to `jwt_secret` so existing data stays readable, but it is a
    /// separate knob and rotating either one alone is now a safe operation.
    pub encryption_key: Arc<String>,
    /// This instance's Ed25519 keys: the active one signs release provenance
    /// attestations and CI OIDC tokens; the JWKS and attestation verification
    /// read the whole ring.
    ///
    /// Re-read from the database at most `instance_key::CACHE_TTL` after a
    /// change, so a key rotated or revoked by the CLI stops signing here
    /// without a restart; see [`rg_core::auth::instance_key`].
    pub instance_keys: Arc<rg_core::auth::instance_key::InstanceKeys>,
    /// The bounded pool of git sessions the Smart-HTTP handlers draw on.
    /// Production passes [`rg_core::git_sessions::global`], which the SSH
    /// transport shares; a test can give its server a pool of its own.
    pub git_sessions: &'static rg_core::git_sessions::GitSessionLimiter,
    /// The room for git requests that are still arriving, likewise.
    pub git_bodies: &'static rg_core::git_sessions::GitBodyRoom,
    /// The places for files that are being uploaded, likewise.
    pub upload_rooms: &'static upload_room::UploadRooms,
    /// The limits to image layers that are being pushed, likewise.
    pub layer_room: &'static layer_room::LayerRoom,
    /// Optional shared secret for verifying HMAC-SHA256 signatures on *inbound*
    /// external webhooks (defense-in-depth on `/webhooks/external/*`). `None`
    /// (the default) disables signature checking; the endpoints then rely on
    /// JWT/PAT auth alone.
    pub external_webhook_secret: Option<Arc<String>>,
    pub docker_enabled: bool,
    pub external_runners: bool,
    /// Whether imageless CI jobs may run as a shell on the host (default false).
    pub allow_host_runner: bool,
    /// Whether `POST /users/register` accepts new accounts from outside.
    /// Defaults to [`rg_core::user::registration::RegistrationMode::Closed`]
    /// since security audit finding #13 — and is the *only* switch that opens
    /// or closes it: `[rate_limit].auth_max` throttles registration spam but
    /// never refuses it. LDAP/SSO auto-provision is a separate channel this
    /// does not touch; see [`rg_core::user::registration`].
    pub registration: rg_core::user::registration::RegistrationMode,
    /// The one-time secret the bootstrap registration on an empty instance has
    /// to present. `plombir-git serve` generates it at the first start; see
    /// [`rg_core::user::registration::SetupToken`].
    pub setup_token: rg_core::user::registration::SetupToken,
    /// Exact operator-approved private origins for repository imports. Empty
    /// keeps every user-supplied source behind the normal SSRF guard.
    pub trusted_import_origins: rg_core::import::trust::TrustedImportOrigins,
    /// Exact plaintext HTTP origins allowed to receive import credentials.
    /// Independent from private-origin SSRF trust.
    pub import_transport_policy: rg_core::import::trust::ImportTransportPolicy,
    /// Exact plaintext HTTP origins allowed for custom OIDC discovery, token,
    /// and userinfo endpoints.
    pub oidc_transport_policy: rg_core::auth::sso::OidcTransportPolicy,
    /// Exact plaintext LDAP endpoints allowed to receive the service bind and
    /// incoming user's password. Bare hosts remain LDAPS on every port.
    pub ldap_transport_policy: rg_core::auth::ldap::LdapTransportPolicy,
    /// Operator-owned exception for plaintext HTTP mirror transport.
    /// Create/update and every manual/background sync receive the same policy.
    pub mirror_transport_policy: rg_core::mirror::transport::MirrorTransportPolicy,
    /// Operator-owned exception for plaintext outbound webhook transport.
    /// Secure by default; create/update validate explicitly and detached
    /// delivery re-checks the process-wide published copy.
    pub webhook_transport_policy: rg_core::webhook::transport::WebhookTransportPolicy,
    /// Per-process cancellation edge for imports started by this server.
    pub import_workers: rg_core::import::service::ImportWorkerRegistry,
    /// Cancelled when the server is told to stop, for what a request began and
    /// would not end by itself in time ([`rg_core::blocking::stopped_by`]).
    pub stopping: tokio_util::sync::CancellationToken,
    pub notification_hub: ws::NotificationHub,
    pub smtp_config: Option<rg_core::email::SmtpConfig>,
    /// Backend-neutral durable object storage.
    pub blob_storage: Arc<dyn rg_core::blob_storage::BlobStorage>,
    pub oci_storage: Arc<OciStorage>,
    pub log_write_queue: rg_core::ci::log_write_queue::LogWriteQueue,
    /// Where the live logs external runners send stand (`live_job_log`).
    pub live_job_logs: Arc<live_job_log::LiveJobLogs>,
    /// Tracker for detached delivery/post-push work owned by this app state.
    pub delivery_tracker: rg_core::task_tracker::TaskTracker,
    /// Configured public base URL — `[server].external_url`. Read it through
    /// `public_url`, which owns the fallback to the request `Host` when this
    /// is `None`; a handler that formats its own fallback is how three features
    /// came to name three different addresses (card_f78054e9e98f).
    pub external_url: Option<String>,
    /// External SSH clone port; distinct from the SSH listener behind a proxy.
    pub ssh_clone_port: Option<std::num::NonZeroU16>,
    /// Whether this process terminates TLS on its own listener (`[tls]`).
    /// Without `external_url` it decides the scheme of every URL the server
    /// hands back, so it has to be the listener's truth, not a guess from the
    /// host name.
    pub tls_enabled: bool,
    /// Whether HSTS carries `preload` — see [`HttpServerConfig::hsts_preload`].
    pub hsts_preload: bool,
    /// CI job timeout in seconds.
    pub job_timeout_secs: u64,
    /// Wall-clock timeout (seconds) for streaming git operations
    /// (upload-pack / receive-pack). On elapse the `git` subprocess is killed
    /// (via `kill_on_drop`) and the handler returns 504. 0 disables the bound.
    pub git_stream_timeout_secs: u64,
    /// Idle timeout (seconds) of git's own protocol, whose request body is
    /// given up with a 504 and whose answer is broken off when the client keeps
    /// still for longer. This is the HTTP transport's slow-drip defense, layered
    /// on top of the wall-clock bound. 0 disables it. Default 30.
    pub git_idle_timeout_secs: u64,
    /// The same for the client of any other answer: a file, an archive, an LFS
    /// object, a package, an image layer. 0 disables it. Default 60.
    pub http_idle_timeout_secs: u64,
    /// CI engine (M-14: trait object decouples rg-http from rg-ci).
    pub ci_engine: Arc<dyn rg_core::ci::CiTrigger + Send + Sync>,
    /// Whether opt-in Ed25519 provenance attestation of release assets is
    /// enabled. Default `false`: the sign/verify endpoints return 404 until an
    /// operator turns the feature on.
    pub attestation_enabled: bool,
    /// `[agents].enabled`: whether assigning an issue to a bot with an agent
    /// profile may start an agent run (ADR-0001). Profiles are editable either
    /// way; this decides whether they ever run.
    pub agents_enabled: bool,
    /// `[agents]` ceilings over every profile (ADR-0001 D9).
    pub agent_limits: rg_core::agent::run::AgentLimits,
    /// Whether this process was started by `plombir-git trial`. Only shown —
    /// `GET /api/v1/instance` → `trial_mode` puts a banner on every page — and
    /// never consulted for an access decision.
    pub trial_mode: bool,
    /// The repository holding this instance's source, validated and without a
    /// trailing slash — `[server].source_url`. `GET /api/v1/instance` joins it
    /// with [`build_info::source_commit`] into the link the UI offers under
    /// AGPL §13.
    pub source_url: Arc<str>,
    /// How often an already-open WebSocket re-checks that it may still be open,
    /// in seconds — see [`ws::DEFAULT_WS_SESSION_RECHECK_SECS`], which is the
    /// value every production instance uses. A field rather than a constant so
    /// a test can drive the re-check without sleeping through a live interval.
    pub ws_session_recheck_secs: u64,
    /// This instance's admin-toggled switches (maintenance mode, banner),
    /// backed by the `instance_settings` row in `db`. Lazily loaded, so
    /// `Default::default()` is the correct value at every construction site.
    pub instance_settings: instance::InstanceSettingsCache,
    /// One request budget per bot account, spent by the PAT middleware —
    /// `[rate_limit].agent_max` per `agent_window_secs`. Unlike the per-IP
    /// limiters, which live on the router, this one is keyed by an identity the
    /// router never sees: only the middleware that resolved the token knows
    /// the request is an agent's.
    pub agent_rate_limiter: rate_limit::RateLimiter,
    /// The reads of git that walk a history: how many run at once, and the
    /// answers they gave. Empty at every construction site.
    pub history_reads: api::history_reads::HistoryReads,
    /// The stored files that were found to match their digests. Empty at every
    /// construction site.
    pub checked_files: stored_file::CheckedFiles,
    /// The router this state is mounted in, for the MCP endpoint to dispatch
    /// tool calls through in-process. Filled by `routes` once the router is
    /// built; `Default::default()` is correct at every construction site.
    pub mcp_router: api::mcp::McpRouterSlot,
    /// How the outermost layer works out a request's client address, against
    /// `[rate_limit].trusted_proxies`. The per-IP limiters are built from the
    /// same resolver, so the address a request was limited under is the one
    /// the audit log records. See [`client_ip`].
    pub client_ip: client_ip::ClientIpResolver,
    /// Who may read `GET /metrics` — `[observability].metrics_enabled` and
    /// `metrics_token`.
    pub metrics_access: metrics::MetricsAccess,
}

/// The body of [`AppState::tracked_ref_operation`], which holds the contract.
///
/// Not an `async fn`, whose future would hold the operation: it is all that a
/// handler may still have to do, and the future of the handler, which holds this
/// one, is moved across the stack by every layer it goes through.
fn run_tracked_ref_operation<'a, T, F>(
    tracker: &'a rg_core::task_tracker::TaskTracker,
    operation: F,
) -> impl std::future::Future<Output = Result<T>> + Send + 'a
where
    T: Send + 'static,
    F: std::future::Future<Output = Result<T>> + Send + 'static,
{
    let operation = Box::pin(operation);
    async move {
        spawn_in_request_context(tracker, operation)
            .await
            .context("tracked operation task failed")?
    }
}

/// Start `operation` as a task of its own on `tracker`, with everything the
/// request it is started by has published for the code below it.
fn spawn_in_request_context<F>(
    tracker: &rg_core::task_tracker::TaskTracker,
    operation: F,
) -> tokio::task::JoinHandle<F::Output>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    use tracing::Instrument as _;

    // Task-locals do not cross a spawn, so each one the request published is
    // read here, on the request's side of it.
    let credential = rg_core::auth::credential_context::current();
    let operation = rg_db::notification::scope(
        rg_db::notification::current_actor_id(),
        rg_db::notification::current_metadata(),
        operation,
    );
    tracker.spawn(
        async move {
            match credential {
                Some(context) => rg_core::auth::credential_context::scope(context, operation).await,
                None => operation.await,
            }
        }
        .in_current_span(),
    )
}

#[cfg(test)]
mod tracked_ref_operation_tests {
    /// A request holds what it waits for in its own future, and every layer the
    /// future goes through moves it across the stack.
    #[test]
    fn an_operation_is_not_carried_in_the_future_that_waits_for_it() {
        let tracker = rg_core::task_tracker::TaskTracker::new();
        let state = [7u8; 64 * 1024];
        let waiting = super::run_tracked_ref_operation(&tracker, async move {
            tokio::task::yield_now().await;
            Ok(state[0])
        });
        let size = std::mem::size_of_val(&waiting);
        assert!(
            size < 4096,
            "{size} bytes to wait for an operation of 64 KiB"
        );
    }

    #[tokio::test]
    async fn tracked_ref_operation_preserves_the_request_credential_for_policy_checks() {
        let tracker = rg_core::task_tracker::TaskTracker::new();
        let context = rg_core::auth::credential_context::CredentialContext {
            user_id: 7,
            token_id: Some(11),
            mcp_tool: Some("create_branch".into()),
            deny_protected_writes: true,
            write_ref_prefix: Some("refs/heads/agent/bot/".into()),
            agent_run_attempt_id: Some(13),
        };
        let observed = rg_core::auth::credential_context::scope(context.clone(), async {
            super::run_tracked_ref_operation(&tracker, async {
                Ok(rg_core::auth::credential_context::current())
            })
            .await
            .unwrap()
        })
        .await;
        assert_eq!(observed, Some(context));
    }

    /// The account behind the request is a task-local too, and the writes of a
    /// composite operation read it: whose action a notification reports, and
    /// whether its recipient is the person who acted.
    #[tokio::test]
    async fn tracked_ref_operation_preserves_who_the_notifications_are_about() {
        let tracker = rg_core::task_tracker::TaskTracker::new();
        let metadata = rg_db::notification::Metadata {
            actor: Some("alice".into()),
            ..Default::default()
        };
        let observed = rg_db::notification::scope(Some(7), metadata.clone(), async {
            super::run_tracked_ref_operation(&tracker, async {
                Ok((
                    rg_db::notification::current_actor_id(),
                    rg_db::notification::current_metadata(),
                ))
            })
            .await
            .unwrap()
        })
        .await;
        assert_eq!(observed, (Some(7), metadata));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancelled_waiter_still_hands_a_landed_ref_to_tracked_hooks() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };

        let tracker = rg_core::task_tracker::TaskTracker::new();
        let waiter_tracker = tracker.clone();
        let hook_tracker = tracker.clone();
        let delivered = Arc::new(AtomicBool::new(false));
        let delivered_by_hook = delivered.clone();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let waiter = tokio::spawn(async move {
            super::run_tracked_ref_operation(&waiter_tracker, async move {
                tokio::task::spawn_blocking(move || {
                    entered_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                })
                .await?;
                hook_tracker.spawn(async move {
                    delivered_by_hook.store(true, Ordering::SeqCst);
                });
                Ok(())
            })
            .await
        });
        entered_rx.await.unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            tokio::time::sleep(std::time::Duration::from_millis(30)),
        )
        .await
        .expect("blocking ref publication occupied the current-thread runtime");
        waiter.abort();
        tracker.close();
        release_tx.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), tracker.wait())
            .await
            .expect("tracked ref publication and hooks did not drain");
        assert!(delivered.load(Ordering::SeqCst));
    }
}

impl AppState {
    /// Carry both pools into services that enqueue writes after the request,
    /// together with this server's hub: the notification rows those services
    /// write are announced on it (card_6abf2e3c4287).
    pub fn db_pools(&self) -> rg_core::db::Db {
        rg_core::db::Db::new(self.db.clone(), self.db_write.clone())
            .with_notifier(Some(self.notifier()))
    }

    /// This server's WebSocket hub, in the form `rg-core` announces through.
    pub(crate) fn notifier(&self) -> Arc<dyn rg_core::push_hooks::PushNotifier> {
        Arc::new(self.notification_hub.clone())
    }

    /// Run every post-push hook for refs this process just moved, detached
    /// through the delivery tracker.
    ///
    /// **Every path that advances a ref must call this**, not just the git
    /// transports. A commit is a commit regardless of what wrote it: the web
    /// editor's `POST /contents/*` moves `refs/heads/<branch>` exactly like a
    /// `git push` does, and until card_13202be354ac it ran none of the
    /// automation — no CI pipeline, no `push` webhook, no open-PR head-SHA
    /// refresh, so merge-queue and auto-merge kept deciding on a commit that
    /// was no longer the head. The same defect had already been fixed twice for
    /// the two git transports (card_b4fefeee8abf); this helper exists so the
    /// next caller inherits the wiring instead of hand-rolling a fourth copy.
    ///
    /// Detached because the client already holds its response, but **tracked**:
    /// `delivery_tracker()` is what the shutdown drain in [`run`] awaits, so a
    /// SIGTERM in the next few seconds cannot sever the work silently
    /// (card_8d4148774f32).
    ///
    /// `origin` says whether an agent run made the moves (ADR-0001 D4), and
    /// it is a parameter rather than something this helper reads because the
    /// hooks run detached: decide it where the write was made — from the
    /// credential that made it, or [`rg_core::push_hooks::PushOrigin::of_current_credential`]
    /// inside the request — and an agent's write never becomes a person's on
    /// the way here.
    pub fn spawn_post_push_hooks(
        &self,
        repo_id: i64,
        pusher_id: Option<i64>,
        origin: rg_core::push_hooks::PushOrigin,
        ref_updates: Vec<rg_git::protocol::receive_pack::RefUpdate>,
    ) {
        if ref_updates.is_empty() {
            return;
        }

        let db = self.db.clone();
        let context = self.post_push_context();

        self.delivery_tracker.spawn(async move {
            context
                .run_with_origin(&db, repo_id, pusher_id, origin, &ref_updates)
                .await;
        });
    }

    /// Run a composite operation to its end whether or not the client stays to
    /// hear the answer.
    ///
    /// hyper drops a request's future when its connection goes away, at
    /// whichever `.await` it is parked on. A handler that makes one durable
    /// change and returns loses nothing by that; one that has more to do after
    /// the change — hand a moved ref to the hooks, mark a merged row, clean up
    /// what the change retired — leaves the first half standing without the
    /// second, and usually with no retry that would redo it.
    ///
    /// The routes of the API that change something are carried out whole by the
    /// table they are registered in ([`carried_out`]) and need nothing more for
    /// that. This is for whatever has no such route around it: git over HTTP, a
    /// `GET` that finds something to finish, a scheduler.
    ///
    /// **What it gives.**
    /// - `operation` is a task of its own on `delivery_tracker`. The caller
    ///   only waits for its result; dropping the caller stops the wait and not
    ///   the task.
    /// - A graceful stop waits for it in the drain of [`run`], bounded by the
    ///   shutdown grace window, together with the hooks it spawned.
    /// - The request's task-local context goes along: the credential, which
    ///   write policy and the audit log read, the acting account behind a
    ///   notification, and the tracing span with the request id.
    /// - The operation's own error comes back untouched, so typed refusals
    ///   keep their status. A panic comes back as an error of ours.
    ///
    /// **What the caller owes.**
    /// - Put the first durable write *and everything it obliges* inside. An
    ///   obligation left after this call is lost exactly as before.
    /// - Decide authorization before the call, or inside it, but never after:
    ///   once started, the operation is not taken back by a disconnect.
    /// - Move in whatever has to live as long as the work: permits, staged
    ///   files, leases. One that stays in the handler is released by the
    ///   disconnect while the work still runs.
    /// - Bound the work itself where it can hang. Nothing here times it out,
    ///   and the client that used to cut it short by leaving no longer does.
    ///
    /// **What it does not give.** It is a task in this process: `SIGKILL`, a
    /// crash or a stop past the grace window ends it wherever it stands, and
    /// nothing resumes it. State that must be repaired after that needs a
    /// recovery pass of its own (`rg_core::deletion_recovery` is one), and
    /// effects outside this process are not exactly-once.
    pub(crate) fn tracked_ref_operation<'a, T, F>(
        &'a self,
        operation: F,
    ) -> impl std::future::Future<Output = Result<T>> + Send + 'a
    where
        T: Send + 'static,
        F: std::future::Future<Output = Result<T>> + Send + 'static,
    {
        run_tracked_ref_operation(&self.delivery_tracker, operation)
    }

    pub(crate) async fn run_ref_change<F>(
        &self,
        repo_id: i64,
        pusher_id: i64,
        operation: F,
    ) -> Result<rg_git::protocol::receive_pack::RefUpdate>
    where
        F: std::future::Future<Output = Result<rg_git::protocol::receive_pack::RefUpdate>>
            + Send
            + 'static,
    {
        let state = self.clone();
        // Decided here, in the request, before the operation is detached.
        let origin = rg_core::push_hooks::PushOrigin::of_current_credential();
        self.tracked_ref_operation(async move {
            let update = operation.await?;
            state.spawn_post_push_hooks(repo_id, Some(pusher_id), origin, vec![update.clone()]);
            Ok(update)
        })
        .await
    }

    /// This process's post-push wiring, in the owned form the hook runs take.
    pub fn post_push_context(&self) -> rg_core::push_hooks::PostPushContext {
        rg_core::push_hooks::PostPushContext {
            repo_root: self.repo_root.to_path_buf(),
            docker_enabled: self.docker_enabled,
            external_runners: self.external_runners,
            allow_host_runner: self.allow_host_runner,
            jwt_secret: Some(self.jwt_secret.to_string()),
            encryption_key: Some(self.encryption_key.to_string()),
            smtp_config: self.smtp_config.clone(),
            ci_engine: self.ci_engine.clone(),
            external_url: self.external_url.clone(),
            notifier: Some(self.notifier()),
            delivery_tracker: self.delivery_tracker.clone(),
            write_pool: Some(self.db_write.clone()),
            storage_limits: self.storage_limits,
        }
    }

    /// Run the post-push hooks for the base-branch moves merges just made.
    ///
    /// A merge advances `refs/heads/<base>` exactly like a `git push` does, so
    /// it owes the same automation — a pipeline on the merge commit, the `push`
    /// webhook, the watch fan-out. `rg-core` performs the merge and *reports*
    /// the move (it has no CI engine or hub of its own); running it is this
    /// layer's job, and every path here that can merge — REST merge, enabling
    /// auto-merge, the merge queue, a review approval, a finished CI job —
    /// hands its moves to this one seam.
    pub fn spawn_merge_push_hooks(
        &self,
        actor_id: Option<i64>,
        merged: Vec<rg_core::pull_request::MergedRef>,
    ) {
        self.post_push_context()
            .spawn_for_merged_refs(&self.db, actor_id, merged);
    }

    /// Look at the merge queue of a repository after something was taken out of
    /// it: the next entry may have waited for nothing else. In the background, and
    /// in nobody's name but that of whoever enqueued what it merges.
    pub(crate) async fn wake_merge_queue(&self, repository: rg_db::entities::repository::Model) {
        match rg_db::ops::merge_queue_ops::list_by_repo(&self.db, repository.id).await {
            Ok(waiting) if waiting.is_empty() => return,
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(
                    repo_id = repository.id,
                    error = %format!("{error:#}"),
                    "could not look at the merge queue; the next regular pass will"
                );
                return;
            }
        }
        self.spawn_merge_queue_pass(repository);
    }

    fn spawn_merge_queue_pass(&self, repository: rg_db::entities::repository::Model) {
        let state = self.clone();
        self.delivery_tracker
            .spawn(async move { state.run_merge_queue(&repository).await });
    }

    /// Look at the merge queues that may have met `repo_id` while it was being moved:
    /// its own, and those that one of its branches is in. They waited for that, and
    /// nothing else says when it is over.
    pub(crate) async fn wake_merge_queues_waiting_for(&self, repo_id: i64) {
        let looked = async {
            let waiting =
                rg_db::ops::merge_queue_ops::repositories_waiting_for(&self.db, repo_id).await?;
            for waiting in waiting {
                if let Some(repository) =
                    rg_db::ops::repo_ops::find_by_id(&self.db, waiting).await?
                {
                    self.spawn_merge_queue_pass(repository);
                }
            }
            anyhow::Ok(())
        };
        if let Err(error) = looked.await {
            tracing::warn!(
                repo_id,
                error = %format!("{error:#}"),
                "could not look at the merge queues that wait for a repository; the next regular \
                 pass will"
            );
        }
    }

    async fn run_merge_queue(&self, repository: &rg_db::entities::repository::Model) {
        let run = rg_core::pull_request::process_repository_with_ci(
            &self.db,
            &self.repo_root,
            repository,
            &self.pipeline_ci(),
        )
        .await;
        self.spawn_merge_push_hooks(None, run.done.merged_ref_updates);
        if let Some(error) = run.error {
            tracing::warn!(
                repo_id = repository.id,
                error = %format!("{error:#}"),
                "merge queue evaluation failed"
            );
        }
    }

    /// Look at every merge queue somebody waits in. What an entry waits for does
    /// not always say when it is over, and one that broke is tried again here.
    pub async fn run_merge_queues(&self) {
        let waiting = match rg_db::ops::merge_queue_ops::repositories_in_use(&self.db).await {
            Ok(waiting) => waiting,
            Err(error) => {
                tracing::error!(error = %format!("{error:#}"), "could not look for merge queues");
                return;
            }
        };
        for repo_id in waiting {
            match rg_db::ops::repo_ops::find_by_id(&self.db, repo_id).await {
                // A task of its own: a merge is not cut short because the
                // server stops waiting for it.
                Ok(Some(repository)) => {
                    let state = self.clone();
                    let pass = self.tracked_ref_operation(async move {
                        state.run_merge_queue(&repository).await;
                        Ok(())
                    });
                    if let Err(error) = pass.await {
                        tracing::error!(
                            repo_id,
                            error = %format!("{error:#}"),
                            "a merge queue pass did not end"
                        );
                    }
                }
                Ok(None) => {}
                Err(error) => tracing::warn!(
                    repo_id,
                    error = %format!("{error:#}"),
                    "could not read a repository with a merge queue"
                ),
            }
        }
    }

    /// Attempt every auto-merge that waits, for an attempt that failed in the
    /// server is not woken again by what it waited for.
    ///
    /// `refused` is what the pass before learned: a pull request that cannot be
    /// merged as it is — a conflict, a head that moved — is left alone until its
    /// row changes. Each attempt writes to that row, and would put the pull
    /// request on top of every list each time.
    pub async fn run_auto_merges(&self, refused: &mut RefusedAutoMerges) {
        let waiting = match rg_db::ops::pull_request_ops::list_waiting_auto_merges(&self.db).await {
            Ok(waiting) => waiting,
            Err(error) => {
                tracing::error!(error = %format!("{error:#}"), "could not look for auto-merges that wait");
                return;
            }
        };
        let before = std::mem::take(refused);
        for (pr_id, updated_at) in waiting {
            if before.get(&pr_id) == Some(&updated_at) {
                refused.insert(pr_id, updated_at);
                continue;
            }
            let state = self.clone();
            // A task of its own, as for the merge queues below.
            let attempt = self.tracked_ref_operation(async move {
                let outcome = rg_core::pull_request::try_waiting_auto_merge(
                    &state.db_pools(),
                    &state.repo_root,
                    pr_id,
                    &state.storage_limits,
                )
                .await?;
                let moved = outcome.merge.and_then(|merge| merge.base_ref_update);
                state.spawn_merge_push_hooks(None, moved.into_iter().collect());
                Ok(())
            });
            let Err(error) = attempt.await else {
                continue;
            };
            if rg_core::error::client_facing_message(&error).is_none() {
                tracing::warn!(
                    pr_id,
                    error = %format!("{error:#}"),
                    "an auto-merge failed; the next regular pass tries it again"
                );
                continue;
            }
            tracing::info!(pr_id, reason = %format!("{error:#}"), "an auto-merge was refused");
            match rg_db::ops::pull_request_ops::find_by_id(&self.db, pr_id).await {
                Ok(Some(pr)) => {
                    refused.insert(pr_id, pr.updated_at);
                }
                Ok(None) => {}
                Err(error) => tracing::warn!(
                    pr_id,
                    error = %format!("{error:#}"),
                    "could not read a pull request whose auto-merge was refused"
                ),
            }
        }
    }

    /// Evaluate the merges a commit that just became a head unblocks, and run
    /// the hooks for whatever branches they moved.
    ///
    /// The pair belongs together: until card_73a1ec5b32f3 the callers that ran
    /// the evaluation (a finished pipeline, an applied suggestion) threw the ref
    /// moves away, so the most common auto-merge of all — "CI went green, the PR
    /// went in" — landed a merge commit on `main` that no automation ever saw.
    pub async fn evaluate_merges_and_spawn_hooks(
        &self,
        source_repo_id: i64,
        commit_sha: &str,
        actor_id: Option<i64>,
    ) {
        self.post_push_context()
            .evaluate_merges_and_spawn_hooks(&self.db, source_repo_id, commit_sha, actor_id)
            .await;
    }

    /// Try the merges a green commit status releases, detached through the
    /// delivery tracker: whoever reported it waits for no merge.
    pub fn spawn_merges_a_status_releases(&self, status: &rg_db::entities::commit_status::Model) {
        if status.state != "success" {
            return;
        }
        let (state, repo_id, sha) = (self.clone(), status.repo_id, status.sha.clone());
        self.delivery_tracker.spawn(async move {
            state
                .evaluate_merges_and_spawn_hooks(repo_id, &sha, None)
                .await;
        });
    }

    /// Trigger the `pull_request` pipeline for a PR that just opened or was
    /// reopened, detached through the delivery tracker.
    ///
    /// The push transports reach the same producer through the post-push hooks
    /// (a pushed head branch synchronises its PRs); this is the other half —
    /// the PR itself appearing is an event too, and it is the one an
    /// `on: pull_request` workflow is written for.
    pub fn spawn_pull_request_ci(
        &self,
        pr: rg_db::entities::pull_request::Model,
        actor_id: Option<i64>,
    ) {
        self.post_push_context()
            .spawn_pull_request_ci(&self.db, pr, actor_id);
    }

    /// This process's CI wiring, in the borrowed form a pipeline-triggering
    /// path takes (the merge queue, the pull-request trigger).
    /// What an assignment to a bot needs to start an agent run
    /// (`rg_core::agent::run`).
    pub fn agent_run_launcher(&self) -> rg_core::agent::run::AgentRunLauncher<'_> {
        rg_core::agent::run::AgentRunLauncher {
            enabled: self.agents_enabled,
            limits: self.agent_limits,
            repo_root: &self.repo_root,
            ci: self.pipeline_ci(),
        }
    }

    pub fn pipeline_ci(&self) -> rg_core::pull_request::ci::PipelineCi<'_> {
        rg_core::pull_request::ci::PipelineCi {
            trigger: &*self.ci_engine,
            write_pool: Some(&self.db_write),
            docker_enabled: self.docker_enabled,
            external_runners: self.external_runners,
            allow_host_runner: self.allow_host_runner,
            jwt_secret: Some(&self.jwt_secret),
            encryption_key: Some(&self.encryption_key),
            external_url: self.external_url.as_deref(),
            notifier: Some(self.notifier()),
            storage_limits: self.storage_limits,
        }
    }
}

/// How much longer than its grace window a stopping server may take: for the
/// CI-log queue, the webhook deliveries and the job hand-backs of what was
/// running. A supervisor that kills has to wait longer than the two together.
pub const SHUTDOWN_DRAIN: std::time::Duration = std::time::Duration::from_secs(5);

/// HTTP server configuration.
pub struct HttpServerConfig {
    /// Address to listen on (e.g., "0.0.0.0:8080").
    pub listen_addr: String,
    /// Root directory for git repositories.
    pub repo_root: PathBuf,
    /// Directory holding the built SvelteKit SPA. Relative paths use the
    /// server working directory.
    pub spa_build_dir: PathBuf,
    /// Database connection.
    pub db: DatabaseConnection,
    /// The pool steady background writers queue on — see
    /// [`rg_db::open_write_pool`]. `None` writes through `db`.
    pub db_write: Option<DatabaseConnection>,
    /// JWT secret key. Signing only — see [`AppState::encryption_key`] for the
    /// key that opens data at rest.
    pub jwt_secret: String,
    /// At-rest encryption key. See [`AppState::encryption_key`].
    pub encryption_key: String,
    /// This instance's Ed25519 keys. See [`AppState::instance_keys`].
    pub instance_keys: Arc<rg_core::auth::instance_key::InstanceKeys>,
    /// Optional shared secret for verifying HMAC-SHA256 signatures on inbound
    /// external webhooks. `None` disables signature checking (auth-only).
    pub external_webhook_secret: Option<String>,
    /// Whether Docker runner is enabled for CI jobs.
    pub docker_enabled: bool,
    /// Whether to use external runners instead of embedded runner for CI.
    pub external_runners: bool,
    /// Whether imageless CI jobs may run as a shell on the host. Defaults to
    /// `false`: on shared/public instances every job must use a Docker sandbox
    /// or a dedicated runner so pushed CI config cannot execute on the server.
    pub allow_host_runner: bool,
    /// Whether self-service registration is accepted. See
    /// [`AppState::registration`].
    pub registration: rg_core::user::registration::RegistrationMode,
    /// The bootstrap setup token. See [`AppState::setup_token`].
    pub setup_token: rg_core::user::registration::SetupToken,
    /// Exact operator-approved private origins for repository imports.
    pub trusted_import_origins: rg_core::import::trust::TrustedImportOrigins,
    /// Import credential transport policy. Plain HTTP remains disabled unless
    /// its exact origin was separately named by the instance operator.
    pub import_transport_policy: rg_core::import::trust::ImportTransportPolicy,
    /// Custom OIDC transport policy. Plain HTTP remains disabled unless its
    /// exact origin was named under `[auth].allow_insecure_oidc_origins`.
    pub oidc_transport_policy: rg_core::auth::sso::OidcTransportPolicy,
    /// LDAP transport policy. Plain LDAP remains disabled unless its exact
    /// endpoint was named under `[auth].allow_insecure_ldap_endpoints`.
    pub ldap_transport_policy: rg_core::auth::ldap::LdapTransportPolicy,
    /// Outbound mirror transport policy. Plain HTTP remains disabled unless
    /// `[mirror].allow_insecure_http` was explicitly enabled.
    pub mirror_transport_policy: rg_core::mirror::transport::MirrorTransportPolicy,
    /// Outbound webhook transport policy. Plain HTTP remains disabled unless
    /// `[webhooks].allow_insecure_http` was explicitly enabled.
    pub webhook_transport_policy: rg_core::webhook::transport::WebhookTransportPolicy,
    /// Maximum decoded package artifact size in bytes.
    pub package_upload_max_bytes: usize,
    /// `[limits]` — the opt-in per-repository storage budget and the session,
    /// release and cache entry ceilings, checked through
    /// [`rg_core::storage_quota`]. Every one unset by default.
    pub storage_limits: rg_core::storage_quota::StorageLimits,
    /// Rate limit: max requests per window (0 = disabled).
    pub rate_limit_max: u32,
    /// Rate limit: window duration in seconds.
    pub rate_limit_window_secs: u64,
    /// Proxies — addresses or CIDR networks — whose forwarding headers are
    /// trusted to name the client.
    pub rate_limit_trusted_proxies: Vec<client_ip::TrustedProxy>,
    /// Hard cap on the number of distinct client keys the rate limiter tracks
    /// at once (memory-exhaustion guard). 0 = use the built-in default (100k).
    pub rate_limit_max_keys: usize,
    /// Stricter per-IP request cap applied only to the credential endpoints
    /// (register, login, forgot/reset password, MFA verify, passkey login).
    /// 0 disables the auth limiter.
    pub rate_limit_auth_max: u32,
    /// Window duration (seconds) for the credential-endpoint limiter.
    pub rate_limit_auth_window_secs: u64,
    /// Per-account request cap for bot accounts. 0 disables it.
    pub rate_limit_agent_max: u32,
    /// Window duration (seconds) for the bot-account limiter.
    pub rate_limit_agent_window_secs: u64,
    /// Requests one client may make to global search without a session or
    /// token, per `rate_limit_search_window_secs`. `0` disables the limiter.
    pub rate_limit_search_max: u32,
    pub rate_limit_search_window_secs: u64,
    /// Tokens one client may ask the container registry for, per
    /// `rate_limit_registry_token_window_secs`. `0` disables the limiter.
    pub rate_limit_registry_token_max: u32,
    pub rate_limit_registry_token_window_secs: u64,
    /// SMTP configuration for email notifications (None = disabled).
    pub smtp_config: Option<rg_core::email::SmtpConfig>,
    /// TLS configuration: (cert_path, key_path). None = HTTP only.
    pub tls_config: Option<(PathBuf, PathBuf)>,
    /// External-facing base URL (e.g., "<https://git.example.com>").
    /// The base of every URL the server hands a client to follow (LFS actions,
    /// OCI realm, OIDC issuer, package indexes, SSO callbacks, reset links) and
    /// the stable WebAuthn relying party. Unset, those fall back to the request
    /// `Host` with the scheme of the listener — see `tls_config`. Set, its
    /// scheme also decides whether the session cookie is `Secure` and whether
    /// HSTS is sent.
    pub external_url: Option<String>,
    /// External SSH clone port advertised to browsers.
    pub ssh_clone_port: Option<std::num::NonZeroU16>,
    /// Whether HSTS advertises `preload` (`[server].hsts_preload`, default
    /// false): a promise that the domain and every subdomain are https-only,
    /// which only the domain's owner can make.
    pub hsts_preload: bool,
    /// CI job timeout in seconds (default: 3600).
    pub job_timeout_secs: u64,
    /// Wall-clock timeout (seconds) for the streaming git transport
    /// (upload-pack / receive-pack). Bounds a hung or pathologically slow `git`
    /// subprocess so it can't hold a connection + process indefinitely. 0
    /// disables the bound (default: 300).
    pub git_stream_timeout_secs: u64,
    /// See [`AppState::git_idle_timeout_secs`].
    pub git_idle_timeout_secs: u64,
    /// CI engine implementation (M-14: injected from rg-cli, decouples rg-http from rg-ci).
    pub ci_engine: Arc<dyn rg_core::ci::CiTrigger + Send + Sync>,
    /// Graceful-shutdown signal. Flips to `true` on SIGTERM/ctrl_c; the server
    /// then stops accepting connections, drains in-flight requests, and lets the
    /// background workers exit cleanly.
    pub shutdown_rx: tokio::sync::watch::Receiver<bool>,
    /// Grace window (seconds) for the requests in flight when the shutdown
    /// signal fires. What they leave behind has [`SHUTDOWN_DRAIN`] more.
    pub shutdown_grace_secs: u64,
    /// How many connections to keep and how long to wait for a quiet one.
    pub connection_limits: HttpConnectionLimits,
    /// Enable opt-in Ed25519 provenance attestation of release assets. Default
    /// `false` (feature off; endpoints 404).
    pub attestation_enabled: bool,
    /// See [`AppState::agents_enabled`].
    pub agents_enabled: bool,
    /// See [`AppState::agent_limits`].
    pub agent_limits: rg_core::agent::run::AgentLimits,
    /// Started by `plombir-git trial` — see [`AppState::trial_mode`].
    pub trial_mode: bool,
    /// Repository the UI links as this instance's source, validated by the
    /// caller and without a trailing slash. See [`AppState::source_url`].
    pub source_url: String,
    /// WebSocket notification hub to serve clients from. Pass an existing hub
    /// when another transport in the same process must reach the same clients —
    /// the SSH server's post-push hooks push `ci_triggered` / `push` events
    /// through it, and a hub of their own would fan out to nobody. `None`
    /// creates a private hub (the standalone-HTTP default).
    pub notification_hub: Option<ws::NotificationHub>,
    /// Shared instance settings cache. Pass the same handle to the SSH server
    /// when both transports run in one process, so admin updates take effect on
    /// every write path immediately.
    pub instance_settings: rg_core::instance::InstanceSettingsCache,
    /// Who may read `GET /metrics`. See [`metrics::MetricsAccess`].
    pub metrics_access: metrics::MetricsAccess,
}

/// Start the HTTP server and run forever.
pub async fn run(config: HttpServerConfig) -> Result<()> {
    run_with_listener(config, None).await
}

/// Start the plain-HTTP server on a listener that is already bound.
///
/// Callers that bind an ephemeral port can publish the listener's actual
/// address without releasing ownership and asking this function to rebind it.
/// The address they publish is a plain-HTTP one, so TLS is refused here.
pub async fn run_on_listener(
    config: HttpServerConfig,
    listener: tokio::net::TcpListener,
) -> Result<()> {
    if config.tls_config.is_some() {
        anyhow::bail!("a pre-bound HTTP listener cannot be used with TLS");
    }
    run_with_listener(config, Some(listener)).await
}

async fn run_with_listener(
    config: HttpServerConfig,
    prebound_listener: Option<tokio::net::TcpListener>,
) -> Result<()> {
    let client_ip = client_ip::ClientIpResolver::new(config.rate_limit_trusted_proxies);
    let rate_limiter = rate_limit::RateLimiter::with_resolver(
        config.rate_limit_max,
        config.rate_limit_window_secs,
        client_ip.clone(),
    )
    .with_max_keys(config.rate_limit_max_keys);
    // Separate, stricter limiter for the unauthenticated credential endpoints
    // (register, login, password reset, MFA verify, passkey login).
    // It shares the trusted-proxy set and the same memory cap, but is always
    // active by default so registration spam / password guessing is throttled
    // even when the global limiter is disabled.
    let auth_rate_limiter = rate_limit::RateLimiter::with_resolver(
        config.rate_limit_auth_max,
        config.rate_limit_auth_window_secs,
        client_ip.clone(),
    )
    .with_max_keys(config.rate_limit_max_keys);
    let shutdown_rx = config.shutdown_rx.clone();
    let shutdown_grace = std::time::Duration::from_secs(config.shutdown_grace_secs.max(1));

    // Keyed by bot account rather than address, so neither the trusted-proxy
    // list nor the address cap applies to it.
    let agent_rate_limiter = rate_limit::RateLimiter::new(
        config.rate_limit_agent_max,
        config.rate_limit_agent_window_secs,
    );
    // Anonymous global search: keyed by client address like the credential
    // limiter, on by default while the global limiter is not.
    let search_rate_limiter = rate_limit::RateLimiter::with_resolver(
        config.rate_limit_search_max,
        config.rate_limit_search_window_secs,
        client_ip.clone(),
    )
    .with_max_keys(config.rate_limit_max_keys);
    // The registry's token endpoint, which a client asks at every pull. The
    // passwords it checks draw on `auth_rate_limiter`.
    let registry_token_rate_limiter = rate_limit::RateLimiter::with_resolver(
        config.rate_limit_registry_token_max,
        config.rate_limit_registry_token_window_secs,
        client_ip.clone(),
    )
    .with_max_keys(config.rate_limit_max_keys);

    rate_limiter.spawn_cleanup_task_with_shutdown(Some(shutdown_rx.clone()));
    auth_rate_limiter.spawn_cleanup_task_with_shutdown(Some(shutdown_rx.clone()));
    agent_rate_limiter.spawn_cleanup_task_with_shutdown(Some(shutdown_rx.clone()));
    search_rate_limiter.spawn_cleanup_task_with_shutdown(Some(shutdown_rx.clone()));
    registry_token_rate_limiter.spawn_cleanup_task_with_shutdown(Some(shutdown_rx.clone()));

    // Detached webhook delivery is triggered below rg-http from many domains,
    // so publish the one-instance-per-process policy before any route or
    // background worker can dispatch. Request-time validation also carries the
    // same value in AppState.
    rg_core::webhook::transport::publish(config.webhook_transport_policy);

    if let Err(error) =
        api::passkeys::warn_about_rp_configuration(&config.db, config.external_url.as_deref()).await
    {
        tracing::warn!(error = %format!("{error:#}"), "could not inspect passkey relying-party configuration at startup");
    }

    let notification_hub = config.notification_hub.unwrap_or_default();

    // ── Initialize Prometheus metrics registry ──────────────────
    metrics::init_registry().expect("Failed to initialize Prometheus metrics registry");

    // Forward core-crate events (webhook deliveries fire from a background task,
    // PR merges funnel through the core service across three paths) into
    // Prometheus via the observer hooks, since `rg-core` sits below the recorder.
    rg_core::metrics_hook::set_webhook_delivery_observer(metrics::recorder::webhook_delivery);

    // Same reason, for the one secret a detached task has to open rather than
    // report: a webhook delivery signs with `webhooks.secret_encrypted`, and it
    // is dispatched from too many call sites to be handed the at-rest key as a
    // parameter. `plombir-git serve` publishes it too; this covers a state built
    // without the full boot.
    rg_core::auth::at_rest_key::publish(&config.encryption_key);

    rg_core::metrics_hook::set_pr_merged_observer(metrics::recorder::pr_merged);
    // Issues and pull requests are counted on their repository-local number
    // allocators, which is the only thing the REST create and the import
    // subsystem have in common — the import owns no handler to be metered in,
    // so a migrated tracker used to move none of these four series
    // (card_4f2a72c62d95).
    rg_core::metrics_hook::set_issue_opened_observer(metrics::recorder::issue_opened);
    rg_core::metrics_hook::set_issue_closed_observer(metrics::recorder::issue_closed);
    rg_core::metrics_hook::set_pr_opened_observer(metrics::recorder::pr_opened);
    rg_core::metrics_hook::set_repo_created_observer(metrics::recorder::repo_created);
    rg_core::metrics_hook::set_repo_deleted_observer(metrics::recorder::repo_deleted);
    rg_core::metrics_hook::set_user_provisioned_observer(metrics::recorder::user_provisioned);
    rg_core::metrics_hook::set_db_backup_observer(metrics::recorder::db_backup);

    // The embedded runner settles its own jobs and pipelines inside `rg-ci`,
    // below the recorder. Without these two the whole CI metric family had a
    // single producer sitting on the external-runner path, so a default
    // instance — `ci.external_runners = false` — emitted none of it while its
    // builds ran (card_e309fbb5a3fd).
    rg_core::metrics_hook::set_ci_job_finished_observer(metrics::recorder::ci_job_finished);
    rg_core::metrics_hook::set_ci_pipeline_finished_observer(
        metrics::recorder::ci_pipeline_finished,
    );

    let blob_storage: Arc<dyn rg_core::blob_storage::BlobStorage> = Arc::new(
        rg_core::blob_storage::instance_blob_storage(&config.repo_root),
    );
    // One registry shape, not two. The branch that used to stand here was
    // selected by a `[server]` key inherited from upstream that reached
    // neither `ServerConfig` nor `plombir-git.example.toml`, so `serve` wrote a
    // `None` literal into it and only a test fixture ever produced anything
    // else — while an OCI error told operators to configure it, which
    // `deny_unknown_fields` would have turned into a refused start
    // (card_04cc26cbe976). `repo_root` is the legacy root because that is
    // where a pre-`BlobStorage` instance keeps `<owner>/<repo>/oci/`, next to
    // `<owner>/<repo>.releases`.
    let oci_storage = Arc::new(OciStorage::from_backend(
        blob_storage.clone(),
        config.repo_root.join("_oci_uploads"),
        Some(config.repo_root.clone()),
    ));
    // Before the registry serves anything: layers and manifests written under
    // another spelling of a repository's namespace — on a collation that
    // equates `alice/myrepo` with `Alice/MyRepo` — move to the row's own, where
    // deletion and transfer look for them (card_7e82c1b1f642). A no-op on a
    // database that matches names exactly; never fails the start.
    let folded = rg_core::package_registry::oci::namespace::fold_variant_namespaces(
        &config.db,
        &oci_storage,
        &config.repo_root,
    )
    .await;
    if folded != rg_core::package_registry::oci::namespace::FoldReport::default() {
        tracing::info!(
            namespaces = folded.namespaces,
            objects = folded.objects,
            rows = folded.rows,
            failed = folded.failed,
            "moved OCI objects stored under another spelling of their repository's namespace"
        );
    }
    // Same place, same reason: package files whose rows an earlier rename or
    // transfer pointed at keys that do not exist (F66). Never fails the start.
    let repointed = rg_core::package_registry::namespace::repoint_moved_files(
        &config.db,
        blob_storage.as_ref(),
        &config.repo_root,
    )
    .await;
    if repointed != rg_core::package_registry::namespace::RepointReport::default() {
        tracing::info!(
            rows = repointed.rows,
            failed = repointed.failed,
            "pointed package files at the namespace their repository moved to"
        );
    }

    let db_write = config.db_write.clone().unwrap_or_else(|| config.db.clone());
    // The log queue serializes appends and full-log replacements, and each
    // request receives its result after the database transaction commits.
    let log_queue_db = db_write.clone();

    let (log_write_queue, log_consumer_handle) =
        rg_core::ci::log_write_queue::LogWriteQueue::spawn_with_shutdown(
            log_queue_db,
            shutdown_rx.clone(),
        );

    let state = AppState {
        repo_root: Arc::new(config.repo_root),
        spa_build_dir: Arc::new(config.spa_build_dir),
        db: config.db,
        db_write,
        jwt_secret: Arc::new(config.jwt_secret),
        encryption_key: Arc::new(config.encryption_key),
        instance_keys: config.instance_keys,
        git_sessions: rg_core::git_sessions::global(),
        git_bodies: rg_core::git_sessions::GitBodyRoom::global(),
        upload_rooms: upload_room::UploadRooms::global(),
        layer_room: layer_room::LayerRoom::global(),
        external_webhook_secret: config.external_webhook_secret.map(Arc::new),
        docker_enabled: config.docker_enabled,
        external_runners: config.external_runners,
        allow_host_runner: config.allow_host_runner,
        registration: config.registration,
        setup_token: config.setup_token,
        trusted_import_origins: config.trusted_import_origins,
        import_transport_policy: config.import_transport_policy,
        oidc_transport_policy: config.oidc_transport_policy,
        ldap_transport_policy: config.ldap_transport_policy,
        mirror_transport_policy: config.mirror_transport_policy,
        webhook_transport_policy: config.webhook_transport_policy,
        import_workers: Default::default(),
        stopping: Default::default(),
        package_upload_max_bytes: config.package_upload_max_bytes,
        storage_limits: config.storage_limits,
        notification_hub: notification_hub.clone(),
        smtp_config: config.smtp_config,
        blob_storage,
        oci_storage,
        log_write_queue,
        live_job_logs: Default::default(),
        delivery_tracker: rg_core::task_tracker::delivery_tracker().clone(),
        external_url: config.external_url,
        ssh_clone_port: config.ssh_clone_port,
        tls_enabled: config.tls_config.is_some(),
        hsts_preload: config.hsts_preload,
        job_timeout_secs: config.job_timeout_secs,
        git_stream_timeout_secs: config.git_stream_timeout_secs,
        git_idle_timeout_secs: config.git_idle_timeout_secs,
        http_idle_timeout_secs: config.connection_limits.idle_timeout_secs,
        ci_engine: config.ci_engine,
        attestation_enabled: config.attestation_enabled,
        agents_enabled: config.agents_enabled,
        agent_limits: config.agent_limits,
        trial_mode: config.trial_mode,
        source_url: Arc::from(config.source_url),
        ws_session_recheck_secs: ws::DEFAULT_WS_SESSION_RECHECK_SECS,
        instance_settings: config.instance_settings,
        agent_rate_limiter,
        history_reads: Default::default(),
        checked_files: Default::default(),
        mcp_router: Default::default(),
        client_ip,
        metrics_access: config.metrics_access,
    };

    // The per-IP limiters go to the router and nowhere else. `AppState` used to carry a
    // third clone of the global one that nothing ever read — a handler reaching
    // for "the limiter in the state" would have taken an object whose budget
    // nobody spends, i.e. a limit that limits nothing (card_11cba7708615).
    let app = routes::create_router(
        state.clone(),
        rate_limiter,
        auth_rate_limiter,
        search_rate_limiter,
        registry_token_rate_limiter,
    );

    tokio::spawn(api::ci_retention::run_cleanup_loop(
        state.clone(),
        shutdown_rx.clone(),
    ));

    // What may be at a remote for hours is told to stop by the signal itself: a
    // wait for it would use up the grace window, and the database would close
    // under it.
    let long_work = {
        let (stopping, workers) = (state.stopping.clone(), state.import_workers.clone());
        let asked = shutdown_signal(shutdown_rx.clone());
        tokio::spawn(async move {
            asked.await;
            stopping.cancel();
            workers.stop().await;
        })
    };

    // Spawn runner watchdog background task
    {
        let watchdog_state = state.clone();
        let watchdog_shutdown = shutdown_rx.clone();
        tokio::spawn(async move {
            run_runner_watchdog(watchdog_state, watchdog_shutdown).await;
        });
    }

    // Agent runs whose assignment committed but whose pipeline was never
    // created, and runs their profile no longer allows (card_b391e92474a0).
    {
        let recovery_state = state.clone();
        let recovery_shutdown = shutdown_rx.clone();
        tokio::spawn(async move {
            run_agent_run_recovery(recovery_state, recovery_shutdown).await;
        });
    }

    // Merges and pull request heads an earlier process, or a full disk, left
    // half recorded (card_67ac65da9504).
    {
        let upkeep_state = state.clone();
        let upkeep_shutdown = shutdown_rx.clone();
        tokio::spawn(async move {
            run_pull_request_upkeep(upkeep_state, upkeep_shutdown).await;
        });
    }

    // Restart the pipelines the previous process left unfinished. The cutoff is
    // taken *here*, before anything of this process can create a pipeline, so
    // the sweep can never reach a run this server is itself executing — see
    // `recover_interrupted_pipelines`.
    {
        let recovery_state = state.clone();
        let created_before = chrono::Utc::now().naive_utc();
        tokio::spawn(async move {
            recover_interrupted_pipelines(&recovery_state, created_before).await;
        });
    }

    // Spawn the metrics gauge sink (refreshes entity-count gauges + keeps the
    // db-query series warm at idle).
    {
        let sink_db = state.db.clone();
        let sink_shutdown = shutdown_rx.clone();
        tokio::spawn(async move {
            run_metrics_gauge_sink(sink_db, sink_shutdown).await;
        });
    }

    let tls: Option<tokio_rustls::TlsAcceptor> = match &config.tls_config {
        Some((cert_path, key_path)) => Some(load_tls_config(cert_path, key_path).await?.into()),
        None => None,
    };
    let listener = match prebound_listener {
        Some(listener) => listener,
        None => tokio::net::TcpListener::bind(&config.listen_addr)
            .await
            .with_context(|| format!("failed to bind to {}", config.listen_addr))?,
    };
    let bound_addr = listener
        .local_addr()
        .context("failed to read bound HTTP listener address")?;
    if tls.is_some() {
        tracing::info!(addr = %bound_addr, "HTTPS server listening (TLS)");
    } else {
        tracing::info!(addr = %bound_addr, "HTTP server listening");
    }
    let asked_at = http_server::serve(
        listener,
        tls,
        app,
        config.connection_limits,
        config.git_idle_timeout_secs,
        shutdown_rx.clone(),
        shutdown_grace,
    )
    .await;
    // Everything below started to wind down at the same signal, so the waits
    // share one deadline instead of each getting a window of its own.
    let stop_by = asked_at + shutdown_grace + SHUTDOWN_DRAIN;

    // ── Drain the CI-log queue ─────────────────────────────────────────
    // The server has stopped accepting work; give the log-write consumer what
    // is left of the time to flush its buffered writes before we return (and
    // the runtime is torn down).
    match tokio::time::timeout_at(stop_by, log_consumer_handle).await {
        Ok(Ok(())) => tracing::info!("CI-log queue drained on shutdown"),
        Ok(Err(join_err)) => tracing::warn!(%join_err, "CI-log queue consumer join failed"),
        Err(_) => tracing::warn!("CI-log queue did not drain before the shutdown deadline"),
    }

    // ── Wait for the imports to be over ────────────────────────────────
    match tokio::time::timeout_at(stop_by, long_work).await {
        Ok(Ok(())) => {}
        Ok(Err(join_error)) => tracing::warn!(%join_error, "could not stop the running imports"),
        Err(_) => tracing::warn!("a running import did not stop before the shutdown deadline"),
    }

    // ── Drain detached delivery tasks ──────────────────────────────────
    // Webhook deliveries (`webhook::service::trigger_event`), WS notifications
    // (`ws::push_notification`) and the post-push hooks of a `receive-pack`
    // (`git_http`) are spawned detached so handlers don't block on them. The
    // shared tracker lets us await the outstanding
    // ones — bounded by the same deadline — so a SIGTERM under load doesn't
    // sever an in-flight delivery or leave a half-written `webhook_delivery`
    // row. Each delivery already carries its own outbound-HTTP timeout, so a
    // wedged remote can't hold the drain past that bound either.
    let delivery_tracker = rg_core::task_tracker::delivery_tracker();
    delivery_tracker.close();
    if !delivery_tracker.is_empty() {
        match tokio::time::timeout_at(stop_by, delivery_tracker.wait()).await {
            Ok(()) => tracing::info!("detached delivery tasks drained on shutdown"),
            Err(_) => {
                tracing::warn!(
                    "detached delivery tasks did not finish before the shutdown deadline"
                )
            }
        }
    }

    Ok(())
}

/// Resolve when the graceful-shutdown signal fires (or the coordinator is
/// dropped).
async fn shutdown_signal(mut shutdown_rx: tokio::sync::watch::Receiver<bool>) {
    // Already signalled? return immediately.
    if *shutdown_rx.borrow() {
        return;
    }
    if shutdown_rx.changed().await.is_err() {
        // Coordinator dropped: graceful shutdown should still proceed.
    }
}

/// Load TLS certificate and private key, return a rustls ServerConfig.
async fn load_tls_config(
    cert_path: &std::path::Path,
    key_path: &std::path::Path,
) -> Result<Arc<tokio_rustls::rustls::ServerConfig>> {
    use std::io::BufReader;
    use tokio_rustls::rustls::pki_types::pem::PemObject;
    use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
    use tokio_rustls::rustls::ServerConfig;

    let cert_file = std::fs::File::open(cert_path)
        .with_context(|| format!("failed to open TLS cert: {}", cert_path.display()))?;
    let mut cert_reader = BufReader::new(cert_file);
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_reader_iter(&mut cert_reader)
        .collect::<Result<Vec<_>, _>>()
        .context("failed to parse TLS certificates")?;

    let key_file = std::fs::File::open(key_path)
        .with_context(|| format!("failed to open TLS key: {}", key_path.display()))?;
    let mut key_reader = BufReader::new(key_file);

    let key = PrivateKeyDer::from_pem_reader(&mut key_reader)
        .with_context(|| format!("failed to parse TLS private key in {}", key_path.display()))?;

    // Both rustls providers are in the tree; the builder below needs one chosen.
    rg_core::platform::tls::install_crypto_provider();
    let server_config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("failed to build TLS server config")?;

    Ok(Arc::new(server_config))
}

/// Create the Axum router for testing: the production route set, stack and
/// fallback, minus the two rate limiters.
///
/// This and the other `create_router_for_test*` builders exist only under the
/// `test-support` feature: a router without the per-client limiters is not
/// something a binary linking this library should be able to serve.
#[cfg(feature = "test-support")]
pub fn create_router_for_test(state: AppState) -> Router {
    routes::build_test_router(state)
}

/// Create the production router in tests, rate limiters and all.
///
/// Most integration tests use [`create_router_for_test`], which differs from
/// this one only by those limiters. Serve this one with
/// `into_make_service_with_connect_info`: the limiter layer extracts
/// `ConnectInfo`, which a plain `axum::serve` does not supply.
#[cfg(feature = "test-support")]
pub fn create_router_for_test_with_static_files(state: AppState) -> Router {
    // Both limiters disabled (`max_requests = 0`), so the layers are mounted —
    // the `ConnectInfo` extractor with them — but never reject anything.
    create_router_for_test_with_rate_limits(
        state,
        rate_limit::RateLimiter::new(0, 60),
        rate_limit::RateLimiter::new(0, 60),
    )
}

/// Create the production router in tests with both rate limiters supplied.
///
/// The per-client limiters are the only thing production's stack carries that the test
/// router does not (see `routes::apply_middleware`), which makes them the only
/// thing no ordinary integration test can notice going missing. A test that
/// wants to prove they are mounted builds the router here with a budget small
/// enough to spend, and serves it with
/// `into_make_service_with_connect_info::<SocketAddr>()` — the limiter
/// middleware extracts `ConnectInfo`, which the plain harness does not supply.
#[cfg(feature = "test-support")]
pub fn create_router_for_test_with_rate_limits(
    state: AppState,
    rate_limiter: rate_limit::RateLimiter,
    auth_rate_limiter: rate_limit::RateLimiter,
) -> Router {
    create_router_for_test_with_all_rate_limits(
        state,
        rate_limiter,
        auth_rate_limiter,
        rate_limit::RateLimiter::new(0, 60),
        rate_limit::RateLimiter::new(0, 60),
    )
}

/// [`create_router_for_test_with_rate_limits`] with the anonymous-search and
/// registry-token limiters too, for the tests that prove they are mounted.
#[cfg(feature = "test-support")]
pub fn create_router_for_test_with_all_rate_limits(
    state: AppState,
    rate_limiter: rate_limit::RateLimiter,
    auth_rate_limiter: rate_limit::RateLimiter,
    search_rate_limiter: rate_limit::RateLimiter,
    registry_token_rate_limiter: rate_limit::RateLimiter,
) -> Router {
    routes::create_router(
        state,
        rate_limiter,
        auth_rate_limiter,
        search_rate_limiter,
        registry_token_rate_limiter,
    )
}

/// The test router plus the declared access level of every route in it.
///
/// The route-access sweep needs both, and needs them to come from one build —
/// a table assembled separately from the router is a table that can drift.
#[cfg(feature = "test-support")]
pub fn create_router_for_test_with_routes(
    state: AppState,
) -> (Router, Vec<route_table::RouteFact>) {
    routes::build_test_router_with_facts(state)
}

/// Serve `app` the way [`run`] does, for as long as this is polled.
///
/// `axum::serve`, which most tests use, has none of what the server does to a
/// connection: its limits, and what becomes of a body that nobody read.
#[cfg(feature = "test-support")]
pub async fn serve_for_test(listener: tokio::net::TcpListener, app: Router) {
    let limits = HttpConnectionLimits {
        max_connections: 0,
        header_timeout_secs: 75,
        idle_timeout_secs: 60,
    };
    let (_stop, stopped) = tokio::sync::watch::channel(false);
    http_server::serve(listener, None, app, limits, 600, stopped, SHUTDOWN_DRAIN).await;
}

// ── Metrics gauge sink ────────────────────────────────────

/// Refresh the entity-count gauges once. The count queries run through
/// [`metrics::time_db`], so a slow count also feeds the `db_query_*` series.
async fn refresh_entity_gauges(db: &DatabaseConnection) {
    match metrics::time_db("user.count_active", rg_db::ops::user_ops::count_active(db)).await {
        Ok(n) => metrics::recorder::set_users_total(n as i64),
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "metrics gauge sink: count_active failed")
        }
    }
    match metrics::time_db(
        "repo.count_non_deleted",
        rg_db::ops::repo_ops::count_non_deleted(db),
    )
    .await
    {
        Ok(n) => metrics::recorder::set_repos_total(n as i64),
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "metrics gauge sink: count_non_deleted failed")
        }
    }
    // `ci_jobs_running` is sampled here rather than summed from start/finish
    // events, so it is right whichever executor the instance runs — see
    // `recorder::set_ci_jobs_running`.
    match metrics::time_db(
        "pipeline.count_running_jobs",
        rg_db::ops::pipeline_ops::count_running_jobs(db),
    )
    .await
    {
        Ok(n) => metrics::recorder::set_ci_jobs_running(n as i64),
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "metrics gauge sink: count_running_jobs failed")
        }
    }
    match metrics::time_db(
        "push_mirror.health",
        rg_db::ops::push_mirror_ops::health(db),
    )
    .await
    {
        Ok((failing, oldest_pending)) => {
            let lag = oldest_pending
                .map(|since| (chrono::Utc::now() - since).num_seconds().max(0))
                .unwrap_or(0);
            metrics::recorder::set_push_mirror_health(failing as i64, lag)
        }
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "metrics gauge sink: push mirror health failed")
        }
    }
}

/// Background task that periodically refreshes the entity-count gauges
/// (`plombir_git_users`, `plombir_git_repositories`) so the business dashboard shows
/// live totals without every create/delete handler having to recompute them.
/// Runs once immediately at startup, then every 60s until shutdown.
async fn run_metrics_gauge_sink(
    db: DatabaseConnection,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) {
    loop {
        refresh_entity_gauges(&db).await;
        tokio::select! {
            _ = tokio::time::sleep(std::time::Duration::from_secs(60)) => {}
            _ = shutdown_rx.changed() => {
                tracing::info!("metrics gauge sink received shutdown, stopping");
                break;
            }
        }
    }
}

// ── Runner Watchdog ───────────────────────────────────────

/// Bring agent runs back to what their rows say, once at startup and then
/// every minute ([`rg_core::agent::run::recover`]).
///
/// The first pass queues every unqueued run at once: no request of this
/// process can have written one yet. Later passes leave a run alone for
/// [`rg_core::agent::run::UNQUEUED_RUN_GRACE`], since the request that wrote
/// it may still be queueing it — and if both try, the attempt is carried by
/// one pipeline all the same.
async fn run_agent_run_recovery(
    state: AppState,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) {
    let mut min_age = std::time::Duration::ZERO;
    loop {
        let pools = state.db_pools();
        match rg_core::agent::run::recover(&pools, &state.agent_run_launcher(), min_age).await {
            Ok(recovered) if recovered != rg_core::agent::run::Recovered::default() => {
                tracing::info!(
                    queued = recovered.queued,
                    ended = recovered.ended,
                    "agent run recovery"
                );
            }
            Ok(_) => {}
            Err(error) => {
                tracing::error!(error = %format!("{error:#}"), "agent run recovery failed");
            }
        }
        min_age = rg_core::agent::run::UNQUEUED_RUN_GRACE;
        tokio::select! {
            _ = tokio::time::sleep(std::time::Duration::from_secs(60)) => {}
            _ = shutdown_rx.changed() => return,
        }
    }
}

/// Between two looks for merges that nobody is at work on any more.
const STALE_MERGE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10 * 60);
/// Between two passes over the commits of every pull request.
const PULL_REQUEST_PASS_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(24 * 60 * 60);
/// The first such pass waits until the server has settled.
const FIRST_PULL_REQUEST_PASS: std::time::Duration = std::time::Duration::from_secs(60 * 60);
/// Repositories read from the database at a time.
const PULL_REQUEST_PASS_PAGE: u64 = 200;

/// Pull requests whose auto-merge was refused, by their id, with the
/// `updated_at` they had then.
pub type RefusedAutoMerges = std::collections::HashMap<i64, chrono::DateTime<chrono::Utc>>;

/// Finish what a pull request's own operations could not: every few minutes the
/// interrupted merges, the auto-merges and the merge queues, and once a day the commits that are
/// on no ref of their pull request and the heads that lag behind their branch.
async fn run_pull_request_upkeep(
    state: AppState,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) {
    let mut next_pass = tokio::time::Instant::now() + FIRST_PULL_REQUEST_PASS;
    let mut refused_auto_merges = RefusedAutoMerges::new();
    loop {
        match rg_core::pull_request::settle_stale_merges(
            &state.db_pools(),
            &state.repo_root,
            Some(&state.delivery_tracker),
        )
        .await
        {
            Ok(moved) => state.spawn_merge_push_hooks(None, moved),
            Err(error) => {
                tracing::error!(error = %format!("{error:#}"), "could not look for interrupted merges");
            }
        }
        tokio::select! {
            _ = state.run_auto_merges(&mut refused_auto_merges) => {}
            _ = shutdown_rx.changed() => return,
        }
        tokio::select! {
            _ = state.run_merge_queues() => {}
            _ = shutdown_rx.changed() => return,
        }
        if tokio::time::Instant::now() >= next_pass {
            tokio::select! {
                _ = keep_pull_request_commits(&state) => {}
                _ = shutdown_rx.changed() => return,
            }
            // What refused a merge may have been elsewhere: a protected branch,
            // or the rights of whoever asked for it.
            refused_auto_merges.clear();
            next_pass = tokio::time::Instant::now() + PULL_REQUEST_PASS_INTERVAL;
        }
        tokio::select! {
            _ = tokio::time::sleep(STALE_MERGE_INTERVAL) => {}
            _ = shutdown_rx.changed() => return,
        }
    }
}

/// One pass over every live repository, one at a time. A repository that fails
/// is logged and costs the others nothing.
async fn keep_pull_request_commits(state: &AppState) {
    let context = state.post_push_context();
    let mut after = 0;
    loop {
        let page =
            match rg_db::ops::repo_ops::list_live_after(&state.db, after, PULL_REQUEST_PASS_PAGE)
                .await
            {
                Ok(page) => page,
                Err(error) => {
                    tracing::error!(
                        error = %format!("{error:#}"),
                        "could not list the repositories whose pull requests are to be gone over"
                    );
                    return;
                }
            };
        let Some(last) = page.last() else {
            return;
        };
        after = last.id;
        for repository in &page {
            let done = async {
                rg_core::pull_request::held_commits::reconcile(
                    &state.db,
                    &state.repo_root,
                    repository,
                )
                .await?;
                context
                    .catch_up_pull_request_heads(&state.db, repository)
                    .await
            };
            if let Err(error) = done.await {
                tracing::error!(
                    repo_id = repository.id,
                    error = %format!("{error:#}"),
                    "could not go over the commits of a repository's pull requests"
                );
            }
        }
    }
}

/// Put the jobs nothing was heard of for ten minutes back in the queue, or, when
/// an external runner had started one, end it: that runner may have run it.
///
/// This converges on its own: a job whose reset fails keeps both the status and
/// its last word, which `heard` goes by, so the next tick picks it up again sixty
/// seconds later.
///
/// The concurrency groups that waited for a runner to stop its job, longer than
/// they do, are forgotten on the way, and so are the places of ended jobs in the
/// groups of their own.
///
/// A job the embedded runner had begun may have a container that is still at
/// work, so it is a runner that puts it back, once there is none
/// ([`recover_one_pipeline`]). Where jobs run on the embedded runner,
/// [`recover_abandoned_pipelines`] asks for that anyway.
///
/// Ten minutes in which something could be `heard` of the job, that is.
pub async fn sweep_stuck_jobs(state: &AppState, heard: &hearing::Hearing) {
    live_job_log::forget_ended(state).await;
    if let Err(e) = rg_db::ops::pipeline_concurrency_ops::forget_overdue_stops(&state.db).await {
        tracing::warn!(error = %format!("{e:#}"), "Runner watchdog: overdue holds of concurrency groups stay for the next tick");
    }
    // As many places in a tick as a pipeline has jobs at most.
    if let Err(e) = rg_db::ops::pipeline_concurrency_ops::forget_ended_jobs(&state.db, 1024).await {
        tracing::warn!(error = %format!("{e:#}"), "Runner watchdog: the places of ended jobs in concurrency groups stay for the next tick");
    }
    let mut stuck = Vec::new();
    for (job_id, word) in heard.silent_jobs(hearing::JOB_SILENCE) {
        match rg_db::ops::pipeline_ops::get_job_without_log(&state.db, job_id).await {
            // Something may have been said since.
            Ok(job) => stuck.extend(job.filter(|job| {
                matches!(job.status.as_str(), "assigned" | "running")
                    && job.updated_at.map(|at| (job.attempt, at)) == Some(word)
            })),
            Err(error) => {
                tracing::error!(job_id, error = %format!("{error:#}"), "Runner watchdog: failed to read a stuck job");
            }
        }
    }
    let mut left_by_an_embedded_runner = std::collections::BTreeSet::new();
    for job in &stuck {
        let job_id = job.id;
        if rg_db::ops::pipeline_ops::is_of_the_embedded_runner(job) {
            left_by_an_embedded_runner.insert(job.stage_id);
            continue;
        }
        if job.status == "running" {
            crate::api::runners::end_stuck_runner_job(state, job).await;
            continue;
        }
        tracing::warn!(
            job_id,
            status = %job.status,
            "Runner watchdog: resetting stuck job"
        );
        // A runner may have started the job since it was listed: then it
        // is left alone, or it would run twice.
        let reset = if job.runner_id.is_some() {
            rg_db::ops::pipeline_ops::hand_back_unstarted_job(&state.db, job).await
        } else {
            rg_db::ops::pipeline_ops::reset_stuck_job(&state.db, job).await
        };
        match reset {
            Ok(handed_back) => {
                crate::api::runners::after_hand_back(state, job_id, handed_back).await;
            }
            Err(e) => {
                tracing::error!(job_id, error = %format!("{e:#}"), "Failed to reset stuck job");
            }
        }
    }
    if !stuck.is_empty() {
        tracing::info!(
            count = stuck.len(),
            "Runner watchdog: dealt with {} stuck jobs",
            stuck.len()
        );
    }
    if state.external_runners {
        for stage_id in left_by_an_embedded_runner {
            if let Err(error) = take_back_jobs_of_an_embedded_runner(state, stage_id).await {
                tracing::error!(
                    stage_id,
                    error = %format!("{error:#}"),
                    "Runner watchdog: could not put the jobs of an embedded runner that is gone \
                     back in the queue; they stay as they are"
                );
            }
        }
    }
}

/// Have the jobs of the pipeline of `stage_id` that an embedded runner began and
/// left put back in the queue, for the external runners this server hands its
/// jobs to now.
async fn take_back_jobs_of_an_embedded_runner(state: &AppState, stage_id: i64) -> Result<()> {
    let Some(stage) = rg_db::ops::pipeline_ops::get_stage_by_id(&state.db, stage_id).await? else {
        return Ok(());
    };
    let Some(pipeline) =
        rg_db::ops::pipeline_ops::get_pipeline(&state.db, stage.pipeline_id).await?
    else {
        return Ok(());
    };
    if !rg_core::ci::embedded_runners::has_embedded_runner(pipeline.id) {
        recover_one_pipeline(state, &pipeline).await?;
    }
    Ok(())
}

/// Take the runners without a heartbeat for 90 seconds out of rotation: what they
/// had started ends with the reason, what they had not goes back to the queue.
/// Those are 90 seconds in which one could be `heard`.
pub async fn retire_silent_runners(state: &AppState, heard: &hearing::Hearing) {
    let mut offline = Vec::new();
    for (runner_id, word) in heard.silent_runners(hearing::RUNNER_SILENCE) {
        match rg_db::ops::runner_ops::find_by_id(&state.db, runner_id).await {
            // It may have said something since.
            Ok(runner) => offline.extend(
                runner.filter(|runner| runner.status != "offline" && runner.last_seen_at == word),
            ),
            Err(error) => {
                tracing::error!(runner_id, error = %format!("{error:#}"), "Runner watchdog: failed to read a silent runner");
            }
        }
    }
    let mut retired = 0usize;
    for runner in &offline {
        tracing::warn!(
            runner_id = runner.id,
            name = %runner.name,
            "Runner watchdog: marking runner as offline"
        );
        // First what it had started. A job that could not be ended, or a word of
        // the job or the runner since, leaves the runner to the next tick.
        if !crate::api::runners::end_jobs_of_silent_runner(state, runner.id, runner.last_seen_at)
            .await
        {
            continue;
        }
        // Releasing the jobs and marking the runner offline are one
        // write, not two. Done separately — status first — a failed
        // reset left the jobs pinned to a runner that the watchdog no longer
        // looks at, so this branch never retried it and the rows waited on
        // the ten-minute stuck-job sweep above instead (card_4d1d8b9fba56).
        // Now either both land or neither does, and a runner whose
        // retirement failed is still `online`/`busy` for the next tick,
        // sixty seconds later.
        match rg_db::ops::runner_ops::retire_unreachable_runner(
            &state.db,
            runner.id,
            runner.last_seen_at,
        )
        .await
        {
            Ok(Some(settled)) => {
                retired += 1;
                crate::api::runners::settle_ended_jobs(state, settled.ended).await;
            }
            Ok(None) => tracing::info!(
                runner_id = runner.id,
                "Runner watchdog: the runner was heard of again and stays"
            ),
            Err(e) => tracing::error!(
                runner_id = runner.id,
                error = %format!("{e:#}"),
                "Failed to retire an unreachable runner — it keeps its status and \
                 its jobs, and the next watchdog tick will try again"
            ),
        }
    }
    // The runners actually retired, not the ones the query offered:
    // the whole point of the pair above is that a failure leaves the
    // runner where it was, and a summary counting the candidates
    // would report that as work done.
    if retired > 0 {
        tracing::info!(
            count = retired,
            candidates = offline.len(),
            "Runner watchdog: marked {retired} runners offline"
        );
    }
}

/// Background task that periodically checks for:
/// 1. Stuck jobs (assigned/running for too long) → reset to pending, or ended
///    when an external runner had started them ([`sweep_stuck_jobs`])
/// 2. Offline runners (no heartbeat) → mark as offline ([`retire_silent_runners`])
async fn run_runner_watchdog(state: AppState, mut shutdown_rx: tokio::sync::watch::Receiver<bool>) {
    // What the server before this one was importing when it stopped.
    recover_abandoned_imports(&state).await;

    // Wait for server to fully start (abort early if shutdown fires first)
    tokio::select! {
        _ = tokio::time::sleep(std::time::Duration::from_secs(10)) => {}
        _ = shutdown_rx.changed() => return,
    }

    let mut unsettled = api::runners::UnsettledJobs::new();
    let mut heard = hearing::Hearing::default();
    let mut workspaces_asked = std::time::Instant::now();
    loop {
        // Check every 60 seconds
        for _ in 0..6 {
            tokio::select! {
                _ = tokio::time::sleep(hearing::LISTEN_EVERY) => {}
                _ = shutdown_rx.changed() => {
                    tracing::info!("runner watchdog received shutdown, stopping");
                    return;
                }
            }
            heard
                .listen(std::time::Instant::now(), &state.db, &state.db_write)
                .await;
        }

        // 1. Stuck jobs (assigned/running > 10 min), 2. silent runners (> 90 s).
        sweep_stuck_jobs(&state, &heard).await;
        retire_silent_runners(&state, &heard).await;

        // 2b. An agent run's job is never handed back: the two sweeps above
        // failed it instead, and the run ends now, its token with it
        // (card_4e61d764c20c).
        crate::api::runners::settle_lost_agent_runs(&state).await;

        // 2c. Jobs the server itself is to run or skip, which only the polls and
        // finishes of external runners did.
        api::runners::settle_jobs_without_a_poll(
            &state,
            &mut unsettled,
            api::runners::UNSETTLED_JOB_DEADLINE,
        )
        .await;

        // 3. Restart the pipelines whose embedded runner died in this process.
        //
        // The reset in step 1 only renames the row: `pending` means "waiting for an
        // executor", and on an instance with no external runner nobody is
        // waiting to take it. This is the step that produces one.
        recover_abandoned_pipelines(
            &state,
            chrono::Utc::now().naive_utc()
                - chrono::Duration::seconds(ABANDONED_PIPELINE_GRACE_SECS),
        )
        .await;

        // 4. Imports whose worker is gone: one that panicked here, or another
        // server's that has stopped since.
        recover_abandoned_imports(&state).await;

        // 5. Workspaces that could not be deleted. Not every minute: it reads
        // every one there is, and most of what is in the way stays there.
        if workspaces_asked.elapsed() >= WORKSPACES_ASKED_EVERY {
            remove_workspaces_of_finished_pipelines(&state).await;
            workspaces_asked = std::time::Instant::now();
        }
    }
}

/// Declare the imports failed that nobody is working on any more
/// ([`rg_core::import::abandoned`]). They are not started again: the token for
/// the source went with the worker, so that is for whoever asked for the import.
pub async fn recover_abandoned_imports(state: &AppState) {
    let abandoned = rg_core::import::abandoned::fail_abandoned(&state.db, &state.repo_root);
    if let Err(error) = abandoned.await {
        tracing::error!(
            error = %format!("{error:#}"),
            "could not look for abandoned imports"
        );
    }
}

/// Restart the pipelines a previous process left unfinished.
///
/// `pipeline_jobs.status = 'pending'` means "waiting for an executor". On an
/// instance with `ci.external_runners = false` the only executor is the
/// embedded runner, and it is not a poller: `spawn_internal_runner` walks one
/// pipeline's stages top to bottom and, once its task ends, nothing ever comes
/// back to that pipeline. So a stop mid-build — planned or not — left the
/// pipeline `running` and its job `pending` forever: the UI showed "building",
/// with no success, no failure and no deadline (card_706418977f45). Imports
/// already had this recovery ([`recover_abandoned_imports`]); pipelines did not.
///
/// Two things make re-spawning safe rather than a second execution:
///
/// - `created_before` is the instant this process started, so every pipeline
///   here predates this process and has no runner inside it. See
///   [`rg_db::ops::pipeline_ops::find_interrupted_pipelines`].
/// - The runner is written to resume: `run_pipeline` skips settled stages,
///   `run_stage` skips settled jobs, and every write goes through a
///   `settle_*_if_active` that refuses to move a row that already answered.
///
/// A job the dead process was executing is still `running`/`assigned` in the
/// database — its `hand_job_back` never ran, or never got the chance — and
/// `run_stage` refuses to resume from those statuses. So they are handed back
/// to `pending` first, which is the same write the watchdog would have made ten
/// minutes later.
///
/// This is a startup one-shot on purpose, and not a watchdog tick: mid-life
/// there is no way to tell a pipeline whose runner died from one whose runner
/// is still working, and re-spawning the second runs somebody's deploy twice.
///
/// A pipeline that has finished may have left something too: see
/// [`remove_containers_of_finished_pipelines`] and
/// [`remove_workspaces_of_finished_pipelines`].
pub async fn recover_interrupted_pipelines(
    state: &AppState,
    created_before: chrono::NaiveDateTime,
) {
    resume_interrupted_pipelines(state, created_before).await;
    remove_workspaces_of_finished_pipelines(state).await;
}

async fn resume_interrupted_pipelines(state: &AppState, created_before: chrono::NaiveDateTime) {
    remove_containers_of_finished_pipelines(state).await;
    if state.external_runners {
        // The producer exists here: a registered runner polls `pending` jobs and
        // will pick these up on its own. Re-spawning an embedded runner beside
        // it would be the double execution this sweep exists to avoid.
        return;
    }

    let pipelines =
        match rg_db::ops::pipeline_ops::find_interrupted_pipelines(&state.db, created_before).await
        {
            Ok(pipelines) => pipelines,
            Err(error) => {
                tracing::error!(
                    error = %format!("{error:#}"),
                    "CI recovery: failed to look for pipelines interrupted by a restart"
                );
                return;
            }
        };
    if pipelines.is_empty() {
        return;
    }

    let mut resumed = 0usize;
    for pipeline in &pipelines {
        match recover_one_pipeline(state, pipeline).await {
            Ok(true) => resumed += 1,
            Ok(false) => {}
            Err(error) => tracing::error!(
                pipeline_id = pipeline.id,
                repo_id = pipeline.repo_id,
                error = %format!("{error:#}"),
                "CI recovery: could not resume a pipeline interrupted by a restart — it keeps its \
                 status and no runner is holding it"
            ),
        }
    }

    // The pipelines actually handed to a runner, not the ones the query offered:
    // a resume that failed left the pipeline exactly where it was.
    tracing::info!(
        resumed,
        candidates = pipelines.len(),
        "CI recovery: resumed {resumed} pipelines interrupted by a restart"
    );
}

/// How long a pipeline must have existed before this process will conclude that
/// nothing is executing it.
///
/// The claim in [`recover_abandoned_pipelines`] rests on an in-memory lease, and
/// a pipeline row is committed a moment before its runner takes one. That window
/// is sub-second on every path that opens it — `trigger_pipeline` spawns the
/// runner in the same call that published the graph — so ten minutes is not a
/// measurement, it is refusing to be anywhere near the edge. It also keeps this
/// recovery on the same clock as the stuck-job deadline it follows.
pub const ABANDONED_PIPELINE_GRACE_SECS: i64 = 600;

/// Restart the pipelines whose embedded runner died inside this process.
///
/// [`recover_interrupted_pipelines`] covers a restart and nothing else: it is a
/// startup one-shot, and its safety comes from a cutoff — the instant the
/// process began — that has no mid-life equivalent. But the embedded runner can
/// also die *without* the process dying: a panic inside the spawned task, or the
/// error `runner.run()` only logs. The pipeline then keeps its `running` status
/// with nobody inside it, and on an instance with `ci.external_runners = false`
/// there is no second executor to notice — the build waits for the next restart
/// (card_111ac7923d7c).
///
/// The watchdog's stuck-job reset does not fix this. It renames the row to
/// `pending`, which means "waiting for an executor", and the instance this
/// applies to has none; worse, a runner that died *between* jobs leaves no
/// `running` job at all, so that sweep never even looks.
///
/// What makes re-spawning safe mid-life is
/// [`has_embedded_runner`](rg_core::ci::embedded_runners::has_embedded_runner):
/// a pipeline nothing in this process holds a lease on has no runner inside it,
/// whatever the database still shows. The database alone could not answer it —
/// a stale heartbeat is also what a live runner whose writes are failing
/// produces, and starting a second runner beside that one runs somebody's
/// deploy twice.
///
/// Only `pending` / `running` are considered, which is what excludes the one
/// other way a pipeline sits without a runner legitimately: pausing at a gate
/// sets the pipeline's own status to `manual` or `waiting_approval`
/// ([`try_pause_stage_at_manual`](rg_db::ops::pipeline_ops::try_pause_stage_at_manual)),
/// so a pipeline waiting for a person is never mistaken for an abandoned one.
pub async fn recover_abandoned_pipelines(
    state: &AppState,
    unclaimed_before: chrono::NaiveDateTime,
) {
    remove_containers_of_finished_pipelines(state).await;
    if state.external_runners {
        // A registered runner polls `pending` and takes the reclaimed job on its
        // own. Spawning an embedded runner beside it is the double execution
        // this recovery exists to avoid.
        return;
    }

    let pipelines =
        match rg_db::ops::pipeline_ops::find_interrupted_pipelines(&state.db, unclaimed_before)
            .await
        {
            Ok(pipelines) => pipelines,
            Err(error) => {
                tracing::error!(
                    error = %format!("{error:#}"),
                    "CI recovery: failed to look for pipelines whose runner died"
                );
                return;
            }
        };

    let mut resumed = 0usize;
    let mut abandoned = 0usize;
    for pipeline in &pipelines {
        if rg_core::ci::embedded_runners::has_embedded_runner(pipeline.id) {
            continue;
        }
        match recover_one_pipeline(state, pipeline).await {
            Ok(true) => {
                abandoned += 1;
                resumed += 1;
            }
            Ok(false) => {}
            Err(error) => {
                abandoned += 1;
                tracing::error!(
                    pipeline_id = pipeline.id,
                    repo_id = pipeline.repo_id,
                    error = %format!("{error:#}"),
                    "CI recovery: could not restart a pipeline whose runner died — it keeps its \
                     status and no runner is holding it"
                );
            }
        }
    }

    // The pipelines actually handed to a runner, not the ones the query offered:
    // a pipeline whose runner is alive was never abandoned, and a resume that
    // failed left the pipeline exactly where it was.
    if abandoned > 0 {
        tracing::warn!(
            resumed,
            abandoned,
            "CI recovery: restarted {resumed} of {abandoned} pipelines whose embedded runner had \
             died"
        );
    }
}

/// Come back for the containers of pipelines that are not going on.
///
/// A container belongs to the Docker daemon and outlives the server. Its pipeline
/// may be canceled before anybody has stopped it, and then the pipeline is not an
/// unfinished one, so the recovery of those never reaches it. The record on disk
/// is there for as long as a container may be: whoever has one gets a runner,
/// which stops them and runs nothing. Docker may not answer yet, so the minute
/// tick asks again. So it is where jobs run on external runners by now: those
/// know nothing of the record.
async fn remove_containers_of_finished_pipelines(state: &AppState) {
    let storage_root = state.repo_root.clone();
    let found = tokio::task::spawn_blocking(move || {
        rg_core::ci::workspaces::pipelines_with_containers(&storage_root)
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|found| found.context("list the CI workspaces"));
    let found = match found {
        Ok(found) => found,
        Err(error) => {
            tracing::error!(
                error = %format!("{error:#}"),
                "CI recovery: failed to look for containers of finished pipelines"
            );
            return;
        }
    };
    for (repo_id, pipeline_id) in found {
        if rg_core::ci::embedded_runners::has_embedded_runner(pipeline_id) {
            continue;
        }
        if let Err(error) = remove_containers_of(state, repo_id, pipeline_id).await {
            tracing::error!(
                pipeline_id,
                repo_id,
                error = %format!("{error:#}"),
                "CI recovery: could not start a runner to remove the containers of a finished \
                 pipeline"
            );
        }
    }
}

/// Start a runner for `pipeline_id`, which has containers written down, unless
/// the pipeline is unfinished or somebody is still at work on it.
async fn remove_containers_of(state: &AppState, repo_id: i64, pipeline_id: i64) -> Result<()> {
    let unfinished = rg_db::ops::pipeline_ops::get_pipeline(&state.db, pipeline_id)
        .await
        .context("read a pipeline that has containers")?
        .is_some_and(|pipeline| rg_db::ops::pipeline_ops::is_runnable_pipeline(&pipeline.status));
    if unfinished {
        return Ok(());
    }
    let free = rg_core::ci::embedded_runners::take_left_over(&state.repo_root, pipeline_id)
        .await
        .context("ask whether somebody is still at work on the pipeline")?
        .is_some();
    if !free {
        return Ok(());
    }
    let repo_path = path_of_finished(state, repo_id).await?;
    resume(state, repo_id, pipeline_id, &repo_path)
        .await
        .context("start a runner for a finished pipeline")
}

/// Where the repository of a finished pipeline is.
async fn path_of_finished(state: &AppState, repo_id: i64) -> Result<std::path::PathBuf> {
    let repo = rg_db::ops::repo_ops::find_by_id(&state.db, repo_id)
        .await
        .context("load the repository of a finished pipeline")?;
    Ok(match &repo {
        Some(repo) => {
            let storage_owner = recovery_storage_owner(state, repo).await?;
            state
                .repo_root
                .join(format!("{storage_owner}/{}.git", repo.name))
        }
        // A repository can be deleted once its pipelines are canceled. There is
        // no worktree of it to take off a list, only the directory.
        None => rg_core::ci::workspaces::of_repository(&state.repo_root, repo_id),
    })
}

/// How often a running server tries again to delete the workspaces of finished
/// pipelines.
const WORKSPACES_ASKED_EVERY: std::time::Duration = std::time::Duration::from_secs(6 * 60 * 60);

/// The workspaces this process has said it cannot delete.
static UNDELETED_WORKSPACES: std::sync::Mutex<std::collections::BTreeSet<std::path::PathBuf>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

/// Delete the workspaces of pipelines that are not going on: those a killed
/// server left, and those a runner could not delete. How many could not be
/// deleted that this process has not spoken of yet.
///
/// The recovery reaches a finished pipeline by its containers, and a job on the
/// host has none. A workspace left behind costs disk space and nothing else, so
/// this is done at the start and every few hours, one after another. What could
/// not be deleted is one line in the log, and none when it has been said: where
/// containers write as root there can be many of those, the same ones each time.
pub async fn remove_workspaces_of_finished_pipelines(state: &AppState) -> usize {
    let storage_root = state.repo_root.clone();
    let found = tokio::task::spawn_blocking(move || {
        rg_core::ci::workspaces::pipelines_with_a_workspace_alone(&storage_root)
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|found| found.context("list the CI workspaces"));
    let found = match found {
        Ok(found) => found,
        Err(error) => {
            tracing::error!(
                error = %format!("{error:#}"),
                "CI recovery: failed to look for workspaces of finished pipelines"
            );
            return 0;
        }
    };
    let mut removed = 0usize;
    let mut left = std::collections::BTreeSet::new();
    let mut news = 0usize;
    let mut reason = String::new();
    let said = |workspace: &std::path::PathBuf| {
        UNDELETED_WORKSPACES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(workspace)
    };
    for (repo_id, pipeline_id) in found {
        match remove_workspace_of(state, repo_id, pipeline_id).await {
            Ok(true) => removed += 1,
            Ok(false) => {}
            Err(error) => {
                let workspace =
                    rg_core::ci::workspaces::workspace(&state.repo_root, repo_id, pipeline_id);
                if !said(&workspace) {
                    news += 1;
                    if news == 1 {
                        reason = format!("pipeline {pipeline_id}: {error:#}");
                    }
                }
                left.insert(workspace);
            }
        }
    }
    if removed > 0 {
        tracing::info!(
            removed,
            "CI recovery: deleted workspaces that were left of finished pipelines"
        );
    }
    if news > 0 {
        tracing::warn!(
            news,
            left = left.len(),
            first = %reason,
            "CI recovery: some workspaces of finished pipelines were not deleted; the server tries \
             again every few hours and says no more about these"
        );
    }
    let mut undeleted = UNDELETED_WORKSPACES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // One that is gone, and is there again later, is news.
    undeleted.retain(|workspace| !workspace.starts_with(state.repo_root.as_path()));
    undeleted.extend(left);
    news
}

/// Delete the workspace of `pipeline_id`. `false` when the pipeline is not over,
/// an error when somebody may be at work in the workspace.
async fn remove_workspace_of(state: &AppState, repo_id: i64, pipeline_id: i64) -> Result<bool> {
    let is_over = async || {
        let row = rg_db::ops::pipeline_ops::get_pipeline(&state.db, pipeline_id)
            .await
            .context("read a pipeline that has a workspace")?;
        anyhow::Ok(
            row.is_none_or(|row| rg_db::ops::pipeline_ops::is_finished_pipeline_work(&row.status))
                && !rg_core::ci::embedded_runners::has_embedded_runner(pipeline_id),
        )
    };
    if !is_over().await? {
        return Ok(false);
    }
    let lock = rg_core::ci::embedded_runners::take_left_over(&state.repo_root, pipeline_id)
        .await
        .context("ask whether somebody is still at work on the pipeline")?
        .context("somebody is still at work on it")?;
    // The answer is older than the lock.
    if !is_over().await? {
        return Ok(false);
    }
    let repo_path = path_of_finished(state, repo_id).await?;
    let storage_root = state.repo_root.clone();
    tokio::task::spawn_blocking(move || {
        rg_core::ci::workspaces::remove_left_over(
            lock,
            &storage_root,
            &repo_path,
            repo_id,
            pipeline_id,
        )
    })
    .await??;
    Ok(true)
}

/// Hand one interrupted pipeline back to the embedded runner. `false` when there
/// is nothing to hand back: somebody is executing it after all, or it ended.
///
/// Neither the age of the pipeline nor this process's leases know of another
/// server on the same database, or of a job whose shell outlived the server that
/// started it. The pipeline's file lock does: whoever is at work holds it, and
/// nothing of theirs is touched. The minute tick asks again.
///
/// The jobs that were interrupted stay as they are: a container is no process of
/// anybody's here and holds no lock, and a job in the queue may be taken by a
/// registered runner at once. The runner that is started puts them back when it
/// has shown that their containers are gone, or says in the log of one why not.
async fn recover_one_pipeline(
    state: &AppState,
    pipeline: &rg_db::entities::pipeline::Model,
) -> Result<bool> {
    let Some(lock) = rg_core::ci::embedded_runners::take_left_over(&state.repo_root, pipeline.id)
        .await
        .context("ask whether somebody is still executing the pipeline")?
    else {
        tracing::info!(
            pipeline_id = pipeline.id,
            "CI recovery: the pipeline is still being executed, by another server or by a job \
             that outlived one — left alone"
        );
        return Ok(false);
    };
    // The listing is older than the lock: whoever had it may have finished.
    let unfinished = rg_db::ops::pipeline_ops::get_pipeline(&state.db, pipeline.id)
        .await
        .context("read an interrupted pipeline again")?
        .is_some_and(|pipeline| rg_db::ops::pipeline_ops::is_runnable_pipeline(&pipeline.status));
    if !unfinished {
        return Ok(false);
    }
    // A registered runner may ask this server for work too, and what it has is its
    // own: the watchdog ends it, or puts it back, when the runner is silent. An
    // embedded runner cannot go past such a job, and is started after it.
    let held_by_a_registered_runner = !state.external_runners
        && rg_db::ops::pipeline_ops::list_jobs_by_pipeline_without_logs(&state.db, pipeline.id)
            .await
            .context("list the jobs of an interrupted pipeline")?
            .iter()
            .any(|job| {
                job.runner_id.is_some() && matches!(job.status.as_str(), "assigned" | "running")
            });
    if held_by_a_registered_runner {
        return Ok(false);
    }
    // The runner takes it again for itself.
    drop(lock);

    let repo = rg_db::ops::repo_ops::find_by_id(&state.db, pipeline.repo_id)
        .await
        .context("load the repository of an interrupted pipeline")?
        .context("repository of an interrupted pipeline no longer exists")?;
    let storage_owner = recovery_storage_owner(state, &repo).await?;
    let repo_path = state
        .repo_root
        .join(format!("{storage_owner}/{}.git", repo.name));

    resume(state, repo.id, pipeline.id, &repo_path)
        .await
        .context("resume an interrupted pipeline")?;
    Ok(true)
}

/// Give `pipeline_id` a runner.
async fn resume(
    state: &AppState,
    repo_id: i64,
    pipeline_id: i64,
    repo_path: &std::path::Path,
) -> Result<()> {
    state
        .ci_engine
        .resume_pipeline(rg_core::ci::ResumePipelineParams {
            db: &state.db,
            repo_root: &state.repo_root,
            repo_path,
            repo_id,
            pipeline_id,
            docker_enabled: state.docker_enabled,
            external_runners: state.external_runners,
            allow_host_runner: state.allow_host_runner,
            jwt_secret: Some(&state.jwt_secret),
            encryption_key: Some(&state.encryption_key),
            external_url: state.external_url.as_deref(),
        })
        .await
}

/// The on-disk owner directory of a repository, resolved without a route to
/// read it from: the organization's name for an org repository, otherwise the
/// owning user's username. The handler-side twin is `resolve_repo_storage_owner`
/// in `api::ci`, which takes the owner straight off the URL.
async fn recovery_storage_owner(
    state: &AppState,
    repo: &rg_db::entities::repository::Model,
) -> Result<String> {
    if let Some(org_id) = repo.org_id {
        return rg_db::ops::org_ops::get_org(&state.db, org_id)
            .await
            .context("load the organization owning an interrupted pipeline's repository")?
            .map(|org| org.name)
            .context("organization owning an interrupted pipeline's repository no longer exists");
    }
    rg_db::ops::user_ops::find_by_id(&state.db, repo.owner_id)
        .await
        .context("load the user owning an interrupted pipeline's repository")?
        .map(|user| user.username)
        .context("user owning an interrupted pipeline's repository no longer exists")
}

#[cfg(test)]
mod ci_jobs_running_gauge_tests {
    use sea_orm::{NotSet, Set};

    /// A migrated database holding one pipeline with one job, returned with the
    /// job's id. Enough to move a row in and out of `running`, which is all the
    /// gauge reads.
    async fn database_with_one_job() -> (sea_orm::DatabaseConnection, i64) {
        let db =
            rg_db::connect_with_pool("sqlite::memory:", rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 1)
                .await
                .expect("connect the gauge fixture database");
        rg_db::run_migrations(&db)
            .await
            .expect("migrate the gauge fixture database");
        let user = rg_db::ops::user_ops::create_user(
            &db,
            "gauge-owner",
            "gauge-owner@example.test",
            "unused",
            "Gauge Owner",
        )
        .await
        .expect("create the fixture owner");
        let now = chrono::Utc::now();
        let repo = rg_db::ops::repo_ops::create(
            &db,
            rg_db::entities::repository::ActiveModel {
                id: NotSet,
                owner_id: Set(user.id),
                name: Set("gauge".into()),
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
        .expect("create the fixture repository");
        let pipeline = rg_db::ops::pipeline_ops::create_pipeline(
            &db,
            repo.id,
            "0123456789abcdef0123456789abcdef01234567",
            "refs/heads/main",
            "manual",
            Some(user.id),
        )
        .await
        .expect("create the fixture pipeline");
        let stage = rg_db::ops::pipeline_ops::create_stage(&db, pipeline.id, "test", 0)
            .await
            .expect("create the fixture stage");
        let job = rg_db::ops::pipeline_ops::create_job(
            &db, stage.id, "build", "echo hi", None, None, None, None, None, None, false, None,
            None, None,
        )
        .await
        .expect("create the fixture job");
        (db, job.id)
    }

    fn gauge() -> i64 {
        crate::metrics::ci::JOBS_RUNNING
            .get()
            .expect("the CI gauge is registered")
            .get()
    }

    /// The gauge has to answer for the executor a default instance actually
    /// runs. It used to be summed by hand from the external-runner `start_job`
    /// handler, which meant zero while an embedded build ran — and the watchdog
    /// decremented for jobs nothing had counted, which walks an `IntGauge`
    /// below zero (card_e309fbb5a3fd). Sampling the rows answers for both
    /// executors, because both write the same `running` status.
    #[tokio::test]
    async fn the_gauge_follows_the_running_rows_and_never_goes_below_zero() {
        // The registry is process-global and installing it is idempotent. The
        // gauge below is process-global too, and this stays the only test in
        // this binary that samples or moves it — a second one would need the
        // two to take a lock, the way the registration-counter readers in
        // `api::sso` do (card_00b2bd65060e).
        crate::metrics::init_registry().expect("install the metrics registry");
        let (db, job_id) = database_with_one_job().await;

        super::refresh_entity_gauges(&db).await;
        assert_eq!(gauge(), 0, "no job is running yet");

        rg_db::ops::pipeline_ops::start_job_if_active(
            &db,
            job_id,
            Some(chrono::Utc::now().naive_utc()),
        )
        .await
        .expect("start the fixture job");
        super::refresh_entity_gauges(&db).await;
        assert_eq!(
            gauge(),
            1,
            "a job the embedded runner marked `running` must be visible in the gauge"
        );

        // What the watchdog does to a job whose runner went quiet: count the
        // attempt as a timeout, then hand the row back to `pending`. The count
        // is an event and the gauge is state, so the event must not move the
        // gauge at all — asserted here, BEFORE the next sample, because a
        // sample would paper over any amount of hand-summing in between.
        crate::metrics::recorder::ci_job_finished("timeout", None);
        assert_eq!(
            gauge(),
            1,
            "counting a job's outcome must not move the running gauge — that is \
             the hand-summing whose two halves never matched"
        );

        let stuck = rg_db::ops::pipeline_ops::get_job(&db, job_id)
            .await
            .expect("read the fixture job")
            .expect("the fixture job is there");
        assert!(rg_db::ops::pipeline_ops::reset_stuck_job(&db, &stuck)
            .await
            .expect("reset the fixture job the way the watchdog does")
            .is_queued());
        super::refresh_entity_gauges(&db).await;
        assert_eq!(
            gauge(),
            0,
            "a watchdog reset must return the gauge to zero, not past it"
        );

        // The asymmetry that walked an `IntGauge` negative: outcomes settled
        // for jobs nothing ever counted — every embedded one, and every job of
        // the un-itemised hand-back of a runner's jobs.
        crate::metrics::recorder::ci_job_finished("timeout", None);
        crate::metrics::recorder::ci_job_finished("timeout", None);
        assert_eq!(
            gauge(),
            0,
            "settling a job the gauge never counted must not walk it negative"
        );
        super::refresh_entity_gauges(&db).await;
        assert_eq!(gauge(), 0, "and the next sample must still read zero");
    }
}
