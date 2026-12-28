//! WebSocket real-time notification push.
//!
//! Clients connect to `ws://host/api/v1/ws/notifications` and authenticate with
//! the HttpOnly session cookie (what a browser sends on a same-origin upgrade)
//! or a `Sec-WebSocket-Protocol: bearer.<jwt>` subprotocol. The legacy
//! `?token=<jwt>` query parameter is no longer accepted: a URL is copied into
//! access logs, proxy logs, browser history and `Referer` headers, and the
//! request span used to carry it into every log line the server wrote
//! (security audit finding #9).
//!
//! Reading a session out of a handshake is not this module's job — it belongs to
//! [`crate::api::auth::ws_session`], which owns the cookie's name and is shared
//! with the revocation gate. This module holds the socket loops.
//!
//! Security: per-user notification channels and per-job log channels ensure
//! clients only receive the streams they explicitly subscribed to.

use axum::{
    extract::{
        ws::{Message, WebSocket},
        Path, State, WebSocketUpgrade,
    },
    http::HeaderMap,
    response::{IntoResponse, Response},
};
use futures::stream::{SplitSink, SplitStream};
use futures::{Sink, SinkExt, StreamExt};
use serde::Serialize;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, watch, RwLock};

use crate::api::auth::{ws_session, WsSession, WsSessionUser};
use crate::AppState;

/// RAII guard for the `plombir_git_ws_connections` gauge: bumps it on
/// construction and decrements on drop, so every exit path of a socket loop
/// (normal close, welcome-send failure, lag/error break, task cancellation)
/// settles the gauge through a single construction site — the same pattern as
/// the git-transport `GitOpTimer`.
struct WsConnGuard;

impl WsConnGuard {
    fn new() -> Self {
        crate::metrics::recorder::ws_connected();
        Self
    }
}

impl Drop for WsConnGuard {
    fn drop(&mut self) {
        crate::metrics::recorder::ws_disconnected();
    }
}

/// The broadcast channel capacity for real-time notifications.
const NOTIFICATION_CHANNEL_CAPACITY: usize = 256;

/// How often a socket that is already open re-asks whether it may still be open.
///
/// The revocation gate ([`crate::api::auth::session_standing_middleware`]) is a
/// *request* middleware, and a WebSocket makes exactly one request — the
/// handshake. After that there is nothing for the middleware to intercept, so
/// neither a deactivation nor a revoked session reaches an open socket through
/// any path at all: the offboarded — or logged-out — user's tab keeps receiving
/// pushes until they close it. This is that same gate, asking both of its
/// questions, sampled, which bounds the window by an interval instead of by how
/// long someone leaves a browser open. Cost is one primary-key read per socket per
/// interval — the sockets are idle between pushes, so this is what they do.
///
/// What this server itself takes away it tells the sockets of at once
/// ([`NotificationHub::sessions_changed`], [`NotificationHub::access_changed`]).
/// The interval is for the rest: a change made by the command line or by
/// another server on the same database.
pub const DEFAULT_WS_SESSION_RECHECK_SECS: u64 = 30;

/// Does the session behind an open socket still stand?
///
/// Both halves of [`crate::api::auth::session_standing_middleware`]'s question
/// are asked, and for the same reason it asks both: an account can keep standing
/// while the *session* is revoked. A `POST /users/logout` and a password reset
/// leave `is_usable()` true and bump `users.session_version` instead, so a check
/// that reads only the first is blind to exactly the two acts a user performs to
/// end a session on purpose — and an open tab is not bounded by anything but how
/// long it stays open (card_7898025803a6).
///
/// Fails closed, deliberately: "disabled", "revoked" and "could not tell" all
/// end the socket, because the alternative is that a database hiccup becomes the
/// reason a revoked session keeps its stream. Closing is not a verdict the
/// client has to live with — it reconnects, and the handshake goes through the
/// same middleware every other request does, which answers `503` rather than
/// `401` when it is the database that is unwell.
async fn account_still_stands(db: &sea_orm::DatabaseConnection, session: WsSessionUser) -> bool {
    match rg_db::ops::user_ops::find_by_id(db, session.user_id).await {
        Ok(Some(user)) => user.is_usable() && user.session_version == session.session_version,
        Ok(None) => false,
        Err(error) => {
            tracing::error!(
                user_id = session.user_id,
                error = %format!("{error:#}"),
                "could not verify account standing for an open WebSocket"
            );
            false
        }
    }
}

/// May this user still read this repository's job logs?
///
/// Both halves are re-asked, not just the account: the handshake's answer came
/// from `check_read_for`, and that answer can stop being true without the
/// account going anywhere — the repository flips to private, a collaborator is
/// removed. The repository row is re-read for the same reason.
///
/// Account standing is finalized *after* that independent repository proof.
/// A snapshot before it is not a final verdict: retirement or physical deletion
/// can win while `check_read_for` is in flight, and the socket must not publish
/// a stale `true` afterwards.
async fn job_log_access_still_stands(
    state: &AppState,
    repo_id: i64,
    session: WsSessionUser,
) -> bool {
    let repository_still_stands = match rg_db::ops::repo_ops::find_by_id(&state.db, repo_id).await {
        Ok(Some(repository)) => {
            crate::api::repo_access::check_read_for(state, &repository, Some(session.user_id))
                .await
                .is_ok()
        }
        Ok(None) => false,
        Err(error) => {
            tracing::error!(
                repo_id,
                user_id = session.user_id,
                error = %format!("{error:#}"),
                "could not verify repository access for an open job-log WebSocket"
            );
            false
        }
    };
    if !repository_still_stands {
        return false;
    }

    match rg_db::ops::user_ops::finalize_standing_credential_owner(&state.db, session.user_id).await
    {
        Ok(Some(user)) => user.is_usable() && user.session_version == session.session_version,
        Ok(None) => false,
        Err(error) => {
            // An open socket has no HTTP response left on which to preserve a
            // 503. Close fail-closed, but keep the server failure distinct from
            // a revocation in the operator log.
            tracing::error!(
                repo_id,
                user_id = session.user_id,
                error = %format!("{error:#}"),
                "could not finalize account standing for an open job-log WebSocket"
            );
            false
        }
    }
}

/// Wait until the sessions of `user_id` may have ended.
///
/// A receiver that fell behind has lost names, and any of them may have been
/// this one.
async fn sessions_may_have_ended(accounts: &mut broadcast::Receiver<i64>, user_id: i64) {
    loop {
        match accounts.recv().await {
            Ok(changed) if changed != user_id => {}
            Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => return,
            // Needs the hub gone, and the task that waits holds it.
            Err(broadcast::error::RecvError::Closed) => std::future::pending().await,
        }
    }
}

/// The re-check cadence for one socket, floored at a second so a misconfigured
/// zero cannot turn the arm into a busy loop against the database.
fn session_recheck_period(state: &AppState) -> Duration {
    Duration::from_secs(state.ws_session_recheck_secs.max(1))
}

/// Hand `message` to the client, and say whether it was taken within `limit`.
///
/// A client that is gone takes nothing once the buffers of the connection are
/// full, and a send without an end would keep the socket from its own checks.
async fn deliver<S: Sink<Message> + Unpin>(
    sink: &mut S,
    message: Message,
    limit: Duration,
) -> bool {
    matches!(
        tokio::time::timeout(limit, sink.send(message)).await,
        Ok(Ok(()))
    )
}

/// An open socket, and what is known of the client at the other end.
///
/// A laptop that was closed or a network that went away sends no goodbye, and
/// with nothing to push the server would hold the connection, and its place
/// under `[server].max_http_connections`, until a restart. So each re-check
/// also asks the client for a sign of life, and the next one looks for it
/// (card_b0625a3899b4).
struct Client {
    sender: SplitSink<WebSocket, Message>,
    receiver: SplitStream<WebSocket>,
    recheck: tokio::time::Interval,
    /// Whether anything came from the client since the last ping.
    heard: bool,
}

impl Client {
    fn new(socket: WebSocket, state: &AppState) -> Self {
        let (sender, receiver) = socket.split();
        let period = session_recheck_period(state);
        // `interval_at` rather than `interval`: the first tick of the latter
        // fires immediately, and the handshake checked standing microseconds
        // ago.
        let mut recheck = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        // After a slow check the ticks it covered would come at once, and leave
        // the client no time to answer between two of them.
        recheck.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        Self {
            sender,
            receiver,
            recheck,
            heard: true,
        }
    }

    async fn send(&mut self, message: Message) -> bool {
        deliver(&mut self.sender, message, self.recheck.period()).await
    }

    /// Ask for a sign of life; `false` when the last question had no answer.
    async fn ping(&mut self) -> bool {
        std::mem::take(&mut self.heard) && self.send(Message::Ping(Default::default())).await
    }

    /// Take in what the client sent; `false` when it is leaving.
    async fn hear(&mut self, incoming: Option<Result<Message, axum::Error>>) -> bool {
        self.heard = true;
        match incoming {
            Some(Ok(Message::Close(_))) | None | Some(Err(_)) => false,
            Some(Ok(Message::Ping(payload))) => self.send(Message::Pong(payload)).await,
            Some(Ok(_)) => true,
        }
    }

    /// Tell the client why, and close.
    async fn dismiss(&mut self, reason: &str) {
        let message = serde_json::json!({ "error": reason }).to_string();
        if self.send(Message::Text(message.into())).await {
            let closing = tokio::time::timeout(self.recheck.period(), self.sender.close());
            if !matches!(closing.await, Ok(Ok(()))) {
                // The client is gone; dropping the socket ends it all the same.
            }
        }
    }
}

/// A notification event sent over WebSocket.
#[derive(Debug, Clone, Serialize)]
pub struct NotificationEvent {
    pub event_type: String,
    pub data: serde_json::Value,
}

/// Internal state for the notification hub.
#[derive(Debug)]
struct NotificationHubInner {
    /// Per-user notification channels. Only the owning user receives
    /// messages pushed via `push_notification`.
    user_channels: RwLock<HashMap<i64, broadcast::Sender<NotificationEvent>>>,
    /// Per-job channels prevent logs from unrelated jobs from being fanned
    /// out to every connected client.
    job_channels: RwLock<HashMap<i64, broadcast::Sender<NotificationEvent>>>,
    /// Counts the times somebody's access was taken away, so that an open
    /// socket asks again at once instead of at its next interval.
    access: watch::Sender<u64>,
    /// The accounts whose sessions may have ended, for the same reason. Named,
    /// so that one person signing out sends only their own sockets to the
    /// database.
    accounts: broadcast::Sender<i64>,
}

/// Global notification hub with per-user isolation.
///
/// Wrapped in `Arc` so it can be cheaply cloned into `AppState`.
#[derive(Debug, Clone)]
pub struct NotificationHub {
    inner: Arc<NotificationHubInner>,
}

impl Default for NotificationHub {
    fn default() -> Self {
        Self::new()
    }
}

impl NotificationHub {
    /// Create a new notification hub.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(NotificationHubInner {
                user_channels: RwLock::new(HashMap::new()),
                job_channels: RwLock::new(HashMap::new()),
                access: watch::channel(0).0,
                accounts: broadcast::channel(NOTIFICATION_CHANNEL_CAPACITY).0,
            }),
        }
    }

    /// Push a notification to a **specific user's** channel.
    /// Creates the channel if it doesn't exist yet.
    pub async fn push_notification(&self, user_id: i64, event_type: &str, data: serde_json::Value) {
        let event = NotificationEvent {
            event_type: event_type.to_string(),
            data: serde_json::json!({
                "user_id": user_id,
                "payload": data,
            }),
        };

        let channels = self.inner.user_channels.read().await;
        if let Some(sender) = channels.get(&user_id) {
            if sender.send(event).is_err() {
                // The channel exists but currently has no receivers.
            }
        }
        // If the user has no active channel, the notification is silently
        // dropped. The REST API /notifications endpoint will still serve
        // persisted notifications when the user comes online.
    }

    /// Subscribe to a specific user's notification channel.
    /// Creates the channel if it doesn't exist.
    async fn subscribe_user(&self, user_id: i64) -> broadcast::Receiver<NotificationEvent> {
        let mut channels = self.inner.user_channels.write().await;
        let sender = channels
            .entry(user_id)
            .or_insert_with(|| broadcast::channel(NOTIFICATION_CHANNEL_CAPACITY).0);
        sender.subscribe()
    }

    async fn cleanup_user_channel(&self, user_id: i64) {
        let mut channels = self.inner.user_channels.write().await;
        if channels
            .get(&user_id)
            .is_some_and(|sender| sender.receiver_count() == 0)
        {
            channels.remove(&user_id);
        }
    }

    /// Somebody may have lost access to something. Whoever holds a stream open
    /// on the strength of it looks again; everybody else is left alone.
    pub fn access_changed(&self) {
        self.inner.access.send_modify(|times| *times += 1);
    }

    /// The sessions of this account, or the account itself, may have ended.
    /// Its open sockets look again; everybody else's are left alone.
    pub fn sessions_changed(&self, user_id: i64) {
        if self.inner.accounts.send(user_id).is_err() {
            // Nobody has a socket open.
        }
    }

    /// Subscribe to one job's log stream, creating its channel on demand.
    async fn subscribe_job(&self, job_id: i64) -> broadcast::Receiver<NotificationEvent> {
        let mut channels = self.inner.job_channels.write().await;
        let sender = channels
            .entry(job_id)
            .or_insert_with(|| broadcast::channel(NOTIFICATION_CHANNEL_CAPACITY).0);
        sender.subscribe()
    }

    async fn cleanup_job_channel(&self, job_id: i64) {
        let mut channels = self.inner.job_channels.write().await;
        if channels
            .get(&job_id)
            .is_some_and(|sender| sender.receiver_count() == 0)
        {
            channels.remove(&job_id);
        }
    }

    /// Broadcast a job log update only to subscribers of that job.
    pub async fn push_job_log(&self, job_id: i64, log: &str) {
        self.push_job_log_event(job_id, log, false).await;
    }

    /// Broadcast a job log update. `replaced` says the log was written whole
    /// again — the final log after a live one (card_e925c7cedd46) — so a
    /// subscriber reads it from the start instead of from where it was.
    pub async fn push_job_log_event(&self, job_id: i64, log: &str, replaced: bool) {
        let event = NotificationEvent {
            event_type: "job_log".to_string(),
            data: serde_json::json!({
                "job_id": job_id,
                "log": log,
                "replaced": replaced,
            }),
        };
        let channels = self.inner.job_channels.read().await;
        if let Some(sender) = channels.get(&job_id) {
            if sender.send(event).is_err() {
                // The channel exists but currently has no receivers.
            }
        }
    }
}

/// GET /api/v1/ws/notifications — WebSocket upgrade handler.
pub async fn ws_notifications_handler(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    // M-4/M-5: the cookie is the browser's only shape here, so the reading of
    // it belongs with the constant that names it — see `api::auth::ws_session`.
    let WsSession {
        protocol_echo,
        user,
    } = ws_session(&headers, &state.jwt_secret);

    let Some(session) = user else {
        return crate::error::AppError::unauthorized("authentication required").into_response();
    };

    let upgrade = if let Some(proto) = protocol_echo {
        ws.protocols([proto])
    } else {
        ws
    };

    upgrade
        .on_upgrade(move |socket| handle_ws_connection(socket, state, session))
        .into_response()
}

/// Handle an individual WebSocket connection.
async fn handle_ws_connection(socket: WebSocket, state: AppState, session: WsSessionUser) {
    let user_id = session.user_id;
    let hub = state.notification_hub.clone();
    let mut client = Client::new(socket, &state);

    tracing::info!(user_id, "WebSocket client connected for notifications");
    let _ws_guard = WsConnGuard::new();

    // General notifications never receive job logs. Those are isolated on
    // the dedicated /ws/job/:job_id endpoint.
    let mut user_rx = hub.subscribe_user(user_id).await;

    // Send initial connection confirmation
    let welcome = serde_json::json!({
        "type": "connected",
        "user_id": user_id,
    });
    if !client.send(Message::Text(welcome.to_string().into())).await {
        drop(user_rx);
        hub.cleanup_user_channel(user_id).await;
        return;
    }

    // A session that ended between the handshake's check and this subscription
    // would otherwise go unnoticed until the first tick.
    let mut accounts = hub.inner.accounts.subscribe();
    let mut unasked = true;

    loop {
        let recheck = &mut client.recheck;
        let due = async {
            if std::mem::take(&mut unasked) {
                return false;
            }
            tokio::select! {
                _ = recheck.tick() => true,
                () = sessions_may_have_ended(&mut accounts, user_id) => false,
            }
        };
        tokio::select! {
            ticked = due => {
                if !account_still_stands(&state.db, session).await {
                    tracing::warn!(
                        user_id,
                        "closing a notification WebSocket: its session no longer stands"
                    );
                    client.dismiss("session revoked").await;
                    break;
                }
                // Only a tick asks the client again: it needs the time between
                // two of them to answer.
                if ticked && !client.ping().await {
                    tracing::info!(user_id, "closing a notification WebSocket: its client is gone");
                    break;
                }
            },
            event = user_rx.recv() => match event {
                Ok(event) => {
                    let Ok(msg) = serde_json::to_string(&event) else {
                        continue;
                    };
                    if !client.send(Message::Text(msg.into())).await {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(user_id, skipped, "notification WebSocket lagged");
                }
                Err(broadcast::error::RecvError::Closed) => break,
            },
            incoming = client.receiver.next() => {
                if !client.hear(incoming).await {
                    break;
                }
            }
        }
    }

    drop(user_rx);
    hub.cleanup_user_channel(user_id).await;
    tracing::info!(user_id, "WebSocket client disconnected");
}

/// Push a notification to the WebSocket hub for real-time delivery.
///
/// Spawns an async task to send to the user's channel without blocking
/// the caller. The notification is also persisted in the database, so
/// offline users will see it via the REST API on next fetch.
///
/// The task is routed through the shared delivery tracker rather than a bare
/// `tokio::spawn` so graceful shutdown can await the persisted notification row
/// instead of severing it mid-write on SIGTERM.
pub fn push_notification(
    hub: &NotificationHub,
    user_id: i64,
    event_type: &str,
    data: serde_json::Value,
) {
    let hub = hub.clone();
    let event_type = event_type.to_string();
    rg_core::task_tracker::delivery_tracker().spawn(async move {
        hub.push_notification(user_id, &event_type, data).await;
    });
}

/// The hub is the concrete sink behind `rg-core`'s transport-neutral
/// [`rg_core::push_hooks::PushNotifier`] seam: the post-push hooks live in
/// `rg-core` (so the SSH transport runs them too) and cannot name an HTTP type,
/// but they still have to reach the WebSocket clients this hub owns.
impl rg_core::push_hooks::PushNotifier for NotificationHub {
    fn notify(&self, user_id: i64, event_type: &str, data: serde_json::Value) {
        push_notification(self, user_id, event_type, data);
    }

    fn job_log(&self, job_id: i64, log: &str, replaced: bool) {
        let hub = self.clone();
        let log = log.to_string();
        rg_core::task_tracker::delivery_tracker().spawn(async move {
            hub.push_job_log_event(job_id, &log, replaced).await;
        });
    }
}

/// Broadcast that a job's log was written whole again.
pub async fn push_job_log_replaced(hub: &NotificationHub, job_id: i64, log: &str) {
    hub.push_job_log_event(job_id, log, true).await;
}

/// Broadcast a job log update to subscribers of that job.
pub async fn push_job_log(hub: &NotificationHub, job_id: i64, log: &str) {
    hub.push_job_log(job_id, log).await;
}

/// The one answer for a job id the caller may not know the fate of: absent, or
/// living in a repository they cannot see.
///
/// `{job_id}` is an instance-wide primary key and this route's path names no
/// repository, so the two have to be the same reply — the rule
/// [`crate::api::repo_access::RepoAnchor::masked`] states for the REST routes of
/// exactly this shape, and the rule `api::boards` writes down in one line: "a
/// mismatch answers 404, not 403: a 403 would confirm the id exists".
///
/// It is a function rather than four literals because the masking is only worth
/// what the answers have in common: an outsider told `job not found` for one id
/// and `access denied` for another has learned precisely the thing the `404` was
/// there not to tell him — and so has one told `job not found` and `not found`.
fn job_not_found() -> crate::error::AppError {
    crate::error::AppError::not_found("job not found")
}

/// GET /api/v1/ws/job/:job_id — WebSocket for real-time job log streaming.
///
/// Authenticates via the HttpOnly cookie or a `Sec-WebSocket-Protocol:
/// bearer.<jwt>` subprotocol; a `?token=<jwt>` query parameter is not read.
/// Frontend subscribes to receive `job_log` events filtered by the specified job_id.
pub async fn ws_job_log_handler(
    ws: WebSocketUpgrade,
    Path(job_id): Path<i64>,
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    // The same reading of a handshake as the notification socket above, from the
    // same place — see `api::auth::ws_session`.
    let WsSession {
        protocol_echo,
        user,
    } = ws_session(&headers, &state.jwt_secret);

    let Some(session) = user else {
        return crate::error::AppError::unauthorized("authentication required").into_response();
    };
    let user_id = session.user_id;

    let job = match rg_db::ops::pipeline_ops::get_job_without_log(&state.db, job_id).await {
        Ok(Some(job)) => job,
        Ok(None) => return job_not_found().into_response(),
        Err(error) => return crate::error::AppError::from(error).into_response(),
    };
    let stage = match rg_db::ops::pipeline_ops::get_stage_by_id(&state.db, job.stage_id).await {
        Ok(Some(stage)) => stage,
        Ok(None) => return job_not_found().into_response(),
        Err(error) => return crate::error::AppError::from(error).into_response(),
    };
    let pipeline = match rg_db::ops::pipeline_ops::get_pipeline(&state.db, stage.pipeline_id).await
    {
        Ok(Some(pipeline)) => pipeline,
        Ok(None) => return job_not_found().into_response(),
        Err(error) => return crate::error::AppError::from(error).into_response(),
    };
    let repository = match rg_db::ops::repo_ops::find_by_id(&state.db, pipeline.repo_id).await {
        Ok(Some(repository)) => repository,
        Ok(None) => return job_not_found().into_response(),
        Err(error) => return crate::error::AppError::from(error).into_response(),
    };
    // The handshake resolved *who* is calling out of the cookie or the
    // subprotocol, because a browser cannot set `Authorization` on a WebSocket. What
    // that user may read is the shared repository gate's decision, exactly as
    // it would be on the REST route serving the same logs.
    //
    // A guessed job id, like a guessed repository name in the REST API,
    // reveals no existence information. Use the same job-shaped 404 for a
    // missing row and an inaccessible one, as `masked_denial` does for artifacts.
    //
    // Only a *denial* is folded. A check that could not run stays what it was,
    // or a database outage would answer `404` and send the caller off looking
    // for a job that is very much there.
    if let Err(error) =
        crate::api::repo_access::check_read_for(&state, &repository, Some(user_id)).await
    {
        return if crate::api::repo_access::is_access_denial(&error) {
            job_not_found().into_response()
        } else {
            error.into_response()
        };
    }

    let upgrade = if let Some(proto) = protocol_echo {
        ws.protocols([proto])
    } else {
        ws
    };

    let repo_id = repository.id;
    upgrade
        .on_upgrade(move |socket| {
            handle_job_log_connection(socket, state, job_id, repo_id, session)
        })
        .into_response()
}

/// Handle a job log WebSocket connection.
async fn handle_job_log_connection(
    socket: WebSocket,
    state: AppState,
    job_id: i64,
    repo_id: i64,
    session: WsSessionUser,
) {
    let user_id = session.user_id;
    let hub = state.notification_hub.clone();
    let mut client = Client::new(socket, &state);
    let _ws_guard = WsConnGuard::new();
    let mut rx = hub.subscribe_job(job_id).await;

    // Send confirmation
    let welcome = serde_json::json!({
        "type": "connected",
        "job_id": job_id,
    });
    if !client.send(Message::Text(welcome.to_string().into())).await {
        drop(rx);
        hub.cleanup_job_channel(job_id).await;
        return;
    }

    // Access taken away between the handshake's check and this subscription
    // would otherwise go unnoticed until the first tick.
    let mut accounts = hub.inner.accounts.subscribe();
    let mut access = hub.inner.access.subscribe();
    access.mark_changed();

    loop {
        let recheck = &mut client.recheck;
        let due = async {
            tokio::select! {
                _ = recheck.tick() => true,
                // `Err` needs the hub gone, and this task holds it.
                _ = access.changed() => false,
                () = sessions_may_have_ended(&mut accounts, user_id) => false,
            }
        };
        tokio::select! {
            ticked = due => {
                if !job_log_access_still_stands(&state, repo_id, session).await {
                    tracing::warn!(
                        job_id,
                        repo_id,
                        user_id,
                        "closing a job-log WebSocket: the reader may no longer read this repository"
                    );
                    client.dismiss("access revoked").await;
                    break;
                }
                // Only a tick asks the client again: it needs the time between
                // two of them to answer.
                if ticked && !client.ping().await {
                    tracing::info!(job_id, user_id, "closing a job-log WebSocket: its client is gone");
                    break;
                }
            },
            event = rx.recv() => match event {
                Ok(event) => {
                    let Ok(msg) = serde_json::to_string(&event) else {
                        continue;
                    };
                    if !client.send(Message::Text(msg.into())).await {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(job_id, user_id, skipped, "job log WebSocket lagged");
                }
                Err(broadcast::error::RecvError::Closed) => break,
            },
            incoming = client.receiver.next() => {
                if !client.hear(incoming).await {
                    break;
                }
            }
        }
    }

    drop(rx);
    hub.cleanup_job_channel(job_id).await;
    tracing::info!(job_id, user_id, "job log WebSocket client disconnected");
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::timeout;

    #[tokio::test]
    async fn a_client_that_takes_nothing_does_not_hold_the_sender() {
        let mut stuck = std::pin::pin!(futures::sink::unfold((), |(), _: Message| {
            std::future::pending::<Result<(), axum::Error>>()
        }));
        // The first message is on its way for good, and the second finds the
        // way taken.
        for _ in 0..2 {
            let sent = deliver(
                &mut stuck,
                Message::Text("event".into()),
                Duration::from_millis(20),
            );
            assert!(!timeout(Duration::from_secs(5), sent).await.unwrap());
        }
    }

    #[tokio::test]
    async fn job_log_channels_are_isolated_and_reclaimed() {
        let hub = NotificationHub::new();
        let mut job_one = hub.subscribe_job(101).await;
        let mut job_two = hub.subscribe_job(202).await;

        let producer_one = {
            let hub = hub.clone();
            tokio::spawn(async move { hub.push_job_log(101, "one").await })
        };
        let producer_two = {
            let hub = hub.clone();
            tokio::spawn(async move { hub.push_job_log(202, "two").await })
        };
        producer_one.await.unwrap();
        producer_two.await.unwrap();

        let event_one = timeout(Duration::from_secs(1), job_one.recv())
            .await
            .unwrap()
            .unwrap();
        let event_two = timeout(Duration::from_secs(1), job_two.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(event_one.data["job_id"], 101);
        assert_eq!(event_one.data["log"], "one");
        assert_eq!(event_two.data["job_id"], 202);
        assert_eq!(event_two.data["log"], "two");
        assert!(timeout(Duration::from_millis(25), job_one.recv())
            .await
            .is_err());
        assert!(timeout(Duration::from_millis(25), job_two.recv())
            .await
            .is_err());

        drop(job_one);
        hub.cleanup_job_channel(101).await;
        assert!(!hub.inner.job_channels.read().await.contains_key(&101));
        assert!(hub.inner.job_channels.read().await.contains_key(&202));

        drop(job_two);
        hub.cleanup_job_channel(202).await;
        assert!(hub.inner.job_channels.read().await.is_empty());
    }

    /// Somebody else signing out is not a reason to look; a queue that
    /// overflowed is, because the name may have been among the lost ones.
    #[tokio::test]
    async fn a_socket_looks_again_for_its_own_account_and_after_a_loss() {
        let hub = NotificationHub::new();
        let mut accounts = hub.inner.accounts.subscribe();
        async fn looks(accounts: &mut broadcast::Receiver<i64>) -> bool {
            let soon = Duration::from_millis(25);
            timeout(soon, sessions_may_have_ended(accounts, 7))
                .await
                .is_ok()
        }

        hub.sessions_changed(8);
        assert!(!looks(&mut accounts).await);
        hub.sessions_changed(7);
        assert!(looks(&mut accounts).await);

        for _ in 0..=NOTIFICATION_CHANNEL_CAPACITY {
            hub.sessions_changed(8);
        }
        assert!(looks(&mut accounts).await);
    }

    #[tokio::test]
    async fn pushes_without_subscribers_do_not_create_channels() {
        let hub = NotificationHub::new();
        hub.push_job_log(303, "offline").await;
        assert!(hub.inner.job_channels.read().await.is_empty());
    }

    #[tokio::test]
    async fn user_notification_channels_are_reclaimed() {
        let hub = NotificationHub::new();
        let receiver = hub.subscribe_user(7).await;
        assert!(hub.inner.user_channels.read().await.contains_key(&7));

        drop(receiver);
        hub.cleanup_user_channel(7).await;
        assert!(hub.inner.user_channels.read().await.is_empty());
    }
}
