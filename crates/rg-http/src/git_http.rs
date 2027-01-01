//! Git Smart HTTP protocol endpoints (`/info/refs`, `git-upload-pack`,
//! `git-receive-pack`) plus post-push hooks (CI, webhooks, notifications) and
//! branch/tag protection enforcement.

use anyhow::{Context, Result};
use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio_util::task::AbortOnDropHandle;

use rg_core::repo::reading::hold_directory;

use crate::pat_auth::{extract_git_credential, GitCredential};
use crate::{git_v2, AppState};

/// RAII timer that records a Git transport operation into the Prometheus
/// metrics on drop — so every return path of the (branch-heavy) pack handlers
/// is covered by a single construction site. Created only *after* the access
/// check passes, so unauthorized / 404 attempts are not counted as operations;
/// a timed-out or errored transfer still records (a slow push is real signal).
struct GitOpTimer {
    operation: &'static str,
    start: std::time::Instant,
}

impl GitOpTimer {
    fn new(operation: &'static str) -> Self {
        Self {
            operation,
            start: std::time::Instant::now(),
        }
    }
}

impl Drop for GitOpTimer {
    fn drop(&mut self) {
        crate::metrics::recorder::git_operation(self.operation, self.start.elapsed());
    }
}

/// Wall-clock guard around a streaming git protocol handler.
///
/// The protocol handlers (`handle_upload_pack_http`, `handle_v2_http`,
/// `handle_receive_pack_http_with_rejections`) spawn a `git` subprocess via
/// [`rg_git::cli_gateway::GitCommandGateway::spawn_async`], which only sets
/// `kill_on_drop(true)` and asks the caller to bound the I/O loop. Without a
/// bound a hung or pathologically slow git process holds the connection +
/// subprocess forever.
///
/// On timeout the inner future is dropped, which drops the `git` child held
/// inside the handler → `kill_on_drop` kills the subprocess. Callers then map
/// `Err(Elapsed)` to a `504 Gateway Timeout`.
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

/// All of a git request, in memory or on the disk.
struct StagedGitBody {
    bytes: Box<dyn tokio::io::AsyncRead + Send + Unpin>,
    /// The file, if it is in one, and its place. Keep it until the request is done.
    kept: Option<(tempfile::TempPath, rg_core::git_sessions::GitSessionPermit)>,
}

/// Why a git request was not read.
#[derive(Debug)]
enum NotStaged {
    Refused(StatusCode, String),
    /// As many are on their way as may be.
    NoPlace(rg_core::git_sessions::GitSessionsSaturated),
    /// The disk is full. What the request begins with, up to what is kept in memory.
    NoRoom(Vec<u8>),
}

impl NotStaged {
    /// A failure to keep the request, which is for the log: the client hears no path of
    /// the server.
    fn failed(path: &std::path::Path, error: &std::io::Error) -> Self {
        let error = anyhow::anyhow!(rg_core::platform::fs::describe_path_error(
            "git request staging file",
            path,
            error,
            rg_core::platform::fs::BLOB_STORAGE_HINT,
        ));
        let said = git_failure_body("keep the request", &error);
        Self::Refused(StatusCode::INTERNAL_SERVER_ERROR, said)
    }

    async fn answer(self, is_push: bool) -> Response {
        let (status, said) = match self {
            Self::NoPlace(saturated) => return git_busy_response(&saturated),
            Self::Refused(status, said) => (status, said),
            Self::NoRoom(begun) => {
                if is_push {
                    let report = rg_git::protocol::receive_pack::report_no_room(&begun).await;
                    if let Ok(report) = report {
                        let kind = "application/x-git-receive-pack-result";
                        return (StatusCode::OK, [(header::CONTENT_TYPE, kind)], report)
                            .into_response();
                    }
                }
                let said = "the server has no space left for this request".to_string();
                (StatusCode::INSUFFICIENT_STORAGE, said)
            }
        };
        (status, [(header::CONTENT_TYPE, "text/plain")], said).into_response()
    }
}

/// Where the bodies of one kind of git request wait to be all there.
struct Staging<'a> {
    repo_root: &'a std::path::Path,
    /// Places on the disk, and whom one is charged to.
    room: &'a rg_core::git_sessions::GitSessionLimiter,
    source: Option<rg_core::git_sessions::SessionSource>,
    max_bytes: usize,
    /// How long nothing may come; 0 for as long as it likes.
    idle_secs: u64,
    /// Whether the client has nothing left to work out once it sends, so that all of it
    /// is held to a rate. One that pushes packs its objects first, with the commands
    /// already sent, and is held to it from when it has a place.
    is_ready: bool,
}

/// What there is of a body.
struct Arriving<'a> {
    staging: &'a Staging<'a>,
    /// All of it while it is small, and then its beginning.
    head: Vec<u8>,
    place: Option<rg_core::git_sessions::GitSessionPermit>,
    /// Runs once it has a place, or from the beginning if it [is ready](Staging::is_ready).
    pace: Option<rg_git::protocol::pace::Pace>,
    file: Option<(tokio::fs::File, tempfile::TempPath)>,
    is_disk_full: bool,
    written: usize,
}

impl<'a> Arriving<'a> {
    fn begin(staging: &'a Staging<'a>) -> Self {
        let mut arriving = Self {
            staging,
            head: Vec::new(),
            place: None,
            pace: None,
            file: None,
            is_disk_full: false,
            written: 0,
        };
        if staging.is_ready {
            arriving.start_the_clock();
        }
        arriving
    }

    fn start_the_clock(&mut self) {
        use rg_git::protocol::pace::Pace;
        let Staging {
            idle_secs,
            is_ready,
            ..
        } = *self.staging;
        self.pace.get_or_insert_with(|| match is_ready {
            true => Pace::of_what_is_ready(),
            false => Pace::from_now(idle_secs),
        });
    }

    fn take_place(&mut self) -> Result<(), NotStaged> {
        if self.place.is_none() {
            let place = self.staging.room.try_acquire(self.staging.source);
            self.place = Some(place.map_err(|saturated| {
                tracing::warn!(source = ?self.staging.source, %saturated, "git request refused: no place for it on the disk");
                NotStaged::NoPlace(saturated)
            })?);
            self.start_the_clock();
        }
        Ok(())
    }

    /// Keep `bytes` too, refusing the request once it is longer than it may be.
    async fn append(&mut self, bytes: &[u8]) -> Result<(), NotStaged> {
        let max_bytes = self.staging.max_bytes;
        self.written = self
            .written
            .checked_add(bytes.len())
            .filter(|size| *size <= max_bytes)
            .ok_or_else(|| {
                let said =
                    format!("git request body exceeds the configured {max_bytes}-byte limit");
                NotStaged::Refused(StatusCode::PAYLOAD_TOO_LARGE, said)
            })?;
        let room = rg_git::protocol::KEPT_IN_MEMORY_BYTES - self.head.len();
        let (first, rest) = bytes.split_at(room.min(bytes.len()));
        self.head.extend_from_slice(first);
        if rest.is_empty() || self.is_disk_full {
            return Ok(());
        }
        self.take_place()?;
        if self.file.is_none() {
            self.begin_file().await?;
        }
        let Some((file, path)) = &mut self.file else {
            return Ok(());
        };
        if let Err(error) = file.write_all(rest).await {
            let failed = NotStaged::failed(path, &error);
            return self.file_failed(&error, failed);
        }
        Ok(())
    }

    async fn begin_file(&mut self) -> Result<(), NotStaged> {
        let directory = rg_core::staging::StagingArea::GitRequests.path_in(self.staging.repo_root);
        let made = async {
            tokio::fs::create_dir_all(&directory).await?;
            let mut named = tempfile::Builder::new();
            let named = named.prefix("git-").suffix(".request");
            let (file, path) = named.tempfile_in(&directory)?.into_parts();
            let mut file = tokio::fs::File::from_std(file);
            file.write_all(&self.head).await?;
            std::io::Result::Ok((file, path))
        };
        match made.await {
            Ok(file) => {
                self.file = Some(file);
                Ok(())
            }
            Err(error) => {
                let failed = NotStaged::failed(&directory, &error);
                self.file_failed(&error, failed)
            }
        }
    }

    /// On a full disk the rest of the request is still read, for its client to listen to
    /// the answer. What there was of it makes room at once, and its place is for others.
    fn file_failed(&mut self, error: &std::io::Error, failed: NotStaged) -> Result<(), NotStaged> {
        use std::io::ErrorKind::{QuotaExceeded, StorageFull};

        self.file = None;
        self.is_disk_full = matches!(error.kind(), StorageFull | QuotaExceeded);
        if self.is_disk_full {
            self.place = None;
            Ok(())
        } else {
            Err(failed)
        }
    }

    async fn all(mut self) -> Result<StagedGitBody, NotStaged> {
        if let Some((file, path)) = &mut self.file {
            let ready = async {
                file.flush().await?;
                file.seek(std::io::SeekFrom::Start(0)).await
            };
            if let Err(error) = ready.await {
                let failed = NotStaged::failed(path, &error);
                self.file_failed(&error, failed)?;
            }
        }
        if self.is_disk_full {
            return Err(NotStaged::NoRoom(self.head));
        }
        Ok(match (self.file, self.place) {
            (Some((file, path)), Some(place)) => StagedGitBody {
                bytes: Box::new(file),
                kept: Some((path, place)),
            },
            _ => StagedGitBody {
                bytes: Box::new(std::io::Cursor::new(self.head)),
                kept: None,
            },
        })
    }
}

/// Read a git request body whole, with byte and per-frame **idle** ceilings: into
/// memory while it is small, and on the disk past that, where it needs a place first
/// ([`rg_core::git_sessions::GitBodyRoom`]).
///
/// This is the HTTP transport's slow-drip defense, and it lives *here* rather
/// than around the protocol handler on purpose. The network bytes arrive here,
/// frame by frame, before the staged body is handed to rg-git. A request may be
/// as large as a legitimate push without reserving the same amount of RAM.
///
/// If no body frame arrives within `idle_secs`, the buffer aborts with a
/// `504 Gateway Timeout` — the same status the wall-clock path returns, so a
/// stalled git upload classifies identically regardless of which watchdog fires.
/// `idle_secs == 0` disables the idle bound. One that has a place is held to
/// [`rg_git::protocol::pace`] besides, or a few clients would keep every place for good,
/// and so is all of a request to fetch.
///
/// Errors map to: a stall → 504; over-limit (upstream `LengthLimitError` or
/// the explicit `max_bytes` backstop) → 413; any other body error → 400; no place →
/// 503; a full disk → [`NotStaged::NoRoom`]; other local failures → 500.
///
/// NOTE: this guards the *request* body (push upload / clone negotiation). The
/// slow-drip *download* twin — a client that reads a buffered clone one byte at
/// a time to pin its memory — is handled on the response side by
/// [`git_response_body_with_idle`], which streams the finished pack through a
/// bounded channel so socket backpressure trips the same idle window.
async fn stage_git_body(
    mut body: axum::body::Body,
    coding: RequestCoding,
    staging: Staging<'_>,
) -> Result<StagedGitBody, NotStaged> {
    use axum::body::HttpBody as _;
    use http_body_util::BodyExt as _;
    use std::io::Write as _;
    use std::time::Duration;

    let mut arriving = Arriving::begin(&staging);
    // One that says how long it is hears of it before it is sent.
    if body.size_hint().lower() > rg_git::protocol::KEPT_IN_MEMORY_BYTES as u64 {
        arriving.take_place()?;
    }
    let idle = (staging.idle_secs > 0).then(|| Duration::from_secs(staging.idle_secs));
    // The ceiling counts what git will read — the decoded bytes — so a small
    // compressed body cannot expand past it.
    let mut decoder = match coding {
        RequestCoding::Identity => None,
        RequestCoding::Gzip => Some(flate2::write::GzDecoder::new(Vec::new())),
    };

    let stalled = |why: &str| {
        let said = format!("git request body idle timeout: {why}");
        NotStaged::Refused(StatusCode::GATEWAY_TIMEOUT, said)
    };

    loop {
        // Await the next frame, bounded by the idle window when enabled.
        let left = arriving.pace.as_ref().map(|pace| pace.left());
        let framed = match idle.into_iter().chain(left).min() {
            Some(most) => match tokio::time::timeout(most, body.frame()).await {
                Ok(framed) => framed,
                Err(_elapsed) if left == Some(most) => {
                    return Err(stalled("it arrives too slowly"))
                }
                Err(_elapsed) => return Err(stalled("no data within the idle window")),
            },
            None => body.frame().await,
        };

        match framed {
            Some(Ok(frame)) => {
                if let Ok(data) = frame.into_data() {
                    if let Some(pace) = &mut arriving.pace {
                        pace.arrived(data.len());
                    }
                    match decoder.as_mut() {
                        None => arriving.append(&data).await?,
                        // Fed a slice at a time, the decoded output on hand is
                        // bounded by one slice's worth of deflate expansion
                        // (~1 MiB), not by the frame the client chose to send.
                        Some(decoder) => {
                            for slice in data.chunks(GZIP_INPUT_SLICE) {
                                decoder.write_all(slice).map_err(malformed_gzip)?;
                                let decoded = std::mem::take(decoder.get_mut());
                                arriving.append(&decoded).await?;
                            }
                        }
                    }
                }
                // A trailers-only frame carries no data — nothing to stage.
            }
            // Clean end of stream.
            None => break,
            // Body error: distinguish an upstream size-limit trip (413) and the
            // listener's own idle bound, the same window as here (504), from any
            // other transport error (400). `axum::Error` *wraps* the underlying
            // cause (e.g. `LengthLimitError` from `RequestBodyLimitLayer`), so we
            // unwrap to its inner boxed error and walk the whole `source()` chain
            // — a direct downcast on the outer `axum::Error` would never match.
            Some(Err(err)) => {
                let inner = err.into_inner();
                if crate::body_limit::is_length_limit_error(&*inner) {
                    return Err(NotStaged::Refused(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "git request body exceeds the maximum allowed size".to_string(),
                    ));
                }
                if crate::body_limit::is_idle_error(&*inner) {
                    return Err(stalled("no data within the idle window"));
                }
                return Err(NotStaged::Refused(
                    StatusCode::BAD_REQUEST,
                    format!("failed to read git request body: {inner}"),
                ));
            }
        }
    }

    if let Some(mut decoder) = decoder {
        // A body that ends inside the gzip stream is a truncated request.
        decoder.try_finish().map_err(malformed_gzip)?;
        let decoded = std::mem::take(decoder.get_mut());
        arriving.append(&decoded).await?;
    }
    arriving.all().await
}

/// How a git request body is encoded on the wire.
///
/// Stock git compresses every stateless upload-pack request longer than 1 KiB
/// (`remote-curl.c`: `Content-Encoding: gzip`), which is any fetch with more
/// than a couple of dozen `have` lines — a clone that has commits of its own,
/// or many branches. The body went to the protocol parser as compressed bytes,
/// and the fetch died with `500 invalid utf-8 sequence`; whether one did
/// depended on how many haves the client's negotiator put in that round.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RequestCoding {
    Identity,
    Gzip,
}

/// The coding of a git request body, or a `415` for one this server does not
/// decode — never compressed bytes handed to the parser as if they were
/// pkt-lines.
fn request_coding(headers: &axum::http::HeaderMap) -> Result<RequestCoding, (StatusCode, String)> {
    let Some(value) = headers.get(header::CONTENT_ENCODING) else {
        return Ok(RequestCoding::Identity);
    };
    let coding = value
        .to_str()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    match coding.as_str() {
        "" | "identity" => Ok(RequestCoding::Identity),
        "gzip" | "x-gzip" => Ok(RequestCoding::Gzip),
        _ => Err((
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            format!("git request body uses Content-Encoding `{coding}`; only gzip is accepted"),
        )),
    }
}

/// Compressed input fed to the gzip decoder per step. Deflate expands at most
/// ~1032:1, so this caps the decoded bytes held in memory at about 1 MiB.
const GZIP_INPUT_SLICE: usize = 1024;

fn malformed_gzip(error: std::io::Error) -> NotStaged {
    let said = format!("git request body is not a valid gzip stream: {error}");
    NotStaged::Refused(StatusCode::BAD_REQUEST, said)
}

/// What a git request is answered instead of being served.
type GitRefusal = (StatusCode, [(header::HeaderName, &'static str); 1], String);

/// The repository at `owner/repo`, if this request may use it: the one place
/// where a git request looks a repository up by its name. What follows goes by
/// the row handed out here, because by then the name can be another
/// repository's.
///
/// - upload-pack (clone/fetch): reading
/// - receive-pack (push): writing
///
/// When access is denied for an **anonymous** request (no valid credentials),
/// responds `401 Unauthorized` with a `WWW-Authenticate: Basic` challenge so
/// that `git` prompts for credentials (a username + PAT). A missing repository
/// gets that same challenge. With credentials, missing and unreadable repos
/// both get 404; a reader without write permission still gets 403 on push.
async fn check_git_access(
    state: &AppState,
    headers: &axum::http::HeaderMap,
    credential: Option<&GitCredential>,
    owner: &str,
    repo: &str,
    require_write: bool,
) -> Result<rg_db::entities::repository::Model, GitRefusal> {
    git_transport_refusal(credential, owner, repo, headers).await?;
    let found = crate::metrics::time_db(
        "repo.find_by_name",
        rg_core::repo::service::find_repo_by_owner_name(&state.db, owner, repo),
    )
    .await
    // The question could not be asked, so the answer is not "no such
    // repository". Saying 404 here tells git the repo is gone — a clone stops,
    // and CI / mirrors / cron pushes do not retry a 404. Status from
    // `git_db_status`, detail to the log only (H-05).
    .map_err(|e| {
        (
            git_db_status(&e),
            [(header::CONTENT_TYPE, "text/plain")],
            git_failure_body("load repository", &e),
        )
    })?
    .filter(|found| found.deleted_at.is_none());
    check_git_access_to(
        state,
        headers,
        credential,
        owner,
        repo,
        found,
        require_write,
    )
    .await
}

/// [`check_git_access`] about a repository that has been found already, or has
/// not: `owner/repo` is what the denial is recorded under.
async fn check_git_access_to(
    state: &AppState,
    headers: &axum::http::HeaderMap,
    credential: Option<&GitCredential>,
    owner: &str,
    repo: &str,
    found: Option<rg_db::entities::repository::Model>,
    require_write: bool,
) -> Result<rg_db::entities::repository::Model, GitRefusal> {
    git_allow_list_refusal(credential, owner, repo, found.as_ref(), headers).await?;
    let actor_id = credential.map(|credential| credential.user_id);
    let Some(found) = found else {
        return Err(missing_git_repository(actor_id));
    };
    // Hot path: every git clone/fetch/push runs an access check. Metered into
    // the db-query series (see `metrics::time_db` for the sampling boundary).
    let readable = crate::metrics::time_db(
        "repo.can_read",
        rg_core::repo::service::can_read_repo(&state.db, &found, actor_id),
    )
    .await;
    let can_read = matches!(&readable, Ok(true));
    let access = if can_read && require_write {
        crate::metrics::time_db(
            "repo.can_write",
            rg_core::repo::service::can_write_repo(&state.db, &found, actor_id),
        )
        .await
    } else {
        readable
    };

    match access {
        Ok(true) => Ok(found),
        // Anonymous + denied → 401 with a Basic challenge so git prompts for
        // credentials. The String body carries the default text/plain type.
        Ok(false) if actor_id.is_none() => Err((
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Basic realm=\"Plombir Git\"")],
            "authentication required".to_string(),
        )),
        // This is a write denial only if visibility was established first.
        Ok(false) if can_read && require_write => Err((
            StatusCode::FORBIDDEN,
            [(header::CONTENT_TYPE, "text/plain")],
            "access denied".to_string(),
        )),
        Ok(false) => Err(missing_git_repository(actor_id)),
        // Ours, as a failed lookup of the repository is.
        Err(e) => Err((
            git_db_status(&e),
            [(header::CONTENT_TYPE, "text/plain")],
            git_failure_body("git access check", &e),
        )),
    }
}

/// A staged request must retain the exact credential it started with. Basic
/// has two candidate fields: revoking the first must not select the second.
fn credential_identity(credential: Option<&GitCredential>) -> Option<(i64, Option<i64>)> {
    credential.map(|credential| {
        (
            credential.user_id,
            credential.grant.as_ref().map(|grant| grant.token_id()),
        )
    })
}

fn staged_credential_refusal() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, "Basic realm=\"Plombir Git\"")],
        "authentication is no longer valid",
    )
        .into_response()
}

fn missing_git_repository(actor_id: Option<i64>) -> GitRefusal {
    if actor_id.is_none() {
        (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Basic realm=\"Plombir Git\"")],
            "authentication required".to_string(),
        )
    } else {
        (
            StatusCode::NOT_FOUND,
            [(header::CONTENT_TYPE, "text/plain")],
            "repository not found".to_string(),
        )
    }
}

/// Re-read authority after untrusted bytes finish arriving, before Git starts.
/// This is deliberately independent of the initial middleware check: staging
/// has an idle timeout, but a slow sender can keep it open across revocation.
/// The same after a rename was waited for.
async fn authorize_staged_git_request(
    state: &AppState,
    headers: &axum::http::HeaderMap,
    owner: &str,
    repo: &str,
    initial_repository_id: i64,
    initial_credential: Option<&GitCredential>,
    require_write: bool,
) -> Result<(Option<GitCredential>, rg_db::entities::repository::Model), Response> {
    let credential = extract_git_credential(state, headers)
        .await
        .map_err(|error| git_credential_failure(&error).into_response())?;
    if credential_identity(credential.as_ref()) != credential_identity(initial_credential) {
        return Err(staged_credential_refusal());
    }
    // The resolver validates JWT signature/expiry, but only the standing gate
    // validates generation. Repeat it for every session presentation using the
    // same parser, including either Basic field. PAT owner/expiry/narrowing was
    // already reloaded by extract_git_credential above.
    for (user_id, version) in
        crate::api::auth::presented_session_versions(headers, &state.jwt_secret)
    {
        match rg_db::ops::user_ops::find_by_id(&state.db, user_id).await {
            Ok(Some(user)) if user.is_usable() && user.session_version == version => {}
            Ok(_) => return Err(staged_credential_refusal()),
            Err(error) => {
                return Err((
                    git_db_status(&error),
                    git_failure_body("verify git session", &error),
                )
                    .into_response())
            }
        }
    }
    let repository = check_git_access(
        state,
        headers,
        credential.as_ref(),
        owner,
        repo,
        require_write,
    )
    .await
    .map_err(IntoResponse::into_response)?;
    if repository.id != initial_repository_id {
        // Renaming/transferring/deleting and reusing the URL cannot redirect an
        // already admitted request into a different repository.
        let actor_id = credential.as_ref().map(|credential| credential.user_id);
        return Err(missing_git_repository(actor_id).into_response());
    }
    Ok((credential, repository))
}

async fn current_git_push_policy(
    state: &AppState,
    repo_id: i64,
    credential: Option<&GitCredential>,
) -> Result<rg_git::protocol::receive_pack::PushPolicy, Response> {
    let actor_id = credential.map(|credential| credential.user_id);
    let grant = credential.and_then(|credential| credential.grant.as_ref());
    let token_kept_off_protected = grant.is_some_and(|grant| grant.denies_protected_writes());
    rg_core::branch_protection::push_rules::load_receive_pack_policy(
        &state.db_pools(),
        repo_id,
        actor_id,
        None,
        token_kept_off_protected,
        grant.and_then(|grant| grant.write_ref_prefix()),
        grant.and_then(|grant| grant.agent_run_attempt_id()),
    )
    .await
    .map_err(|error| {
        (
            git_db_status(&error),
            [(
                header::CONTENT_TYPE,
                "application/x-git-receive-pack-result",
            )],
            Body::from(git_failure_body("load push policy", &error)),
        )
            .into_response()
    })
}

/// Refuse a token that has no business on the git transport.
///
/// Git is not behind the REST PAT middleware or the per-route layer, so the two
/// confinements a token can carry are applied here and in
/// [`git_allow_list_refusal`]. This is the first: a token confined to MCP tools
/// is refused unless it was issued with `allow_git` (a token for an agent run,
/// which clones and pushes its branch — ADR-0001 D3).
async fn git_transport_refusal(
    credential: Option<&GitCredential>,
    owner: &str,
    repo: &str,
    headers: &axum::http::HeaderMap,
) -> Result<(), GitRefusal> {
    let Some(grant) = credential.and_then(|credential| credential.grant.as_ref()) else {
        return Ok(());
    };
    if !grant.is_mcp_only() || grant.allows_git() {
        return Ok(());
    }
    grant
        .record_denial(
            headers,
            serde_json::json!({
                "reason": "mcp_only",
                "transport": "git",
                "repository": format!("{owner}/{repo}"),
            }),
        )
        .await;
    Err((
        StatusCode::FORBIDDEN,
        [(header::CONTENT_TYPE, "text/plain")],
        "this token may be used only through the MCP endpoint".to_string(),
    ))
}

/// Refuse a token confined to repositories the one it was not issued for.
///
/// An unknown repository and one outside the allow-list answer alike, so the
/// confinement is not an existence oracle.
async fn git_allow_list_refusal(
    credential: Option<&GitCredential>,
    owner: &str,
    repo: &str,
    found: Option<&rg_db::entities::repository::Model>,
    headers: &axum::http::HeaderMap,
) -> Result<(), GitRefusal> {
    let Some(grant) = credential.and_then(|credential| credential.grant.as_ref()) else {
        return Ok(());
    };
    if !grant.is_repo_restricted() || found.is_some_and(|found| grant.admits_repository(found.id)) {
        return Ok(());
    }
    grant
        .record_denial(
            headers,
            serde_json::json!({
                "reason": "repository_not_allowed",
                "transport": "git",
                "repository": format!("{owner}/{repo}"),
            }),
        )
        .await;
    Err((
        StatusCode::NOT_FOUND,
        [(header::CONTENT_TYPE, "text/plain")],
        "repository not found".to_string(),
    ))
}

/// The one sentence a git client is allowed to hear about a failure of ours,
/// with the whole `anyhow` chain going to the log instead.
///
/// The git transport has no JSON envelope for `AppError` to sanitize — every
/// return path writes its own body — so `{:#}` on an error puts the storage
/// path, the gix internals and the `db: <operation>` context straight in front
/// of whoever ran `git clone` (H-05). `operation` names the step for the log;
/// the client gets a fixed string chosen by the status.
fn git_failure_body(operation: &'static str, e: &anyhow::Error) -> String {
    let status = git_db_status(e);
    tracing::error!(
        error = %format!("{e:#}"),
        %operation,
        %status,
        "git transport request failed"
    );
    if status == StatusCode::SERVICE_UNAVAILABLE {
        "database temporarily unavailable".to_string()
    } else {
        "internal server error".to_string()
    }
}

/// Drain a finished Git protocol response without turning a failed reader into
/// a valid, empty protocol response.
fn spawn_git_response_reader<R>(reader: R) -> tokio::task::JoinHandle<std::io::Result<Vec<u8>>>
where
    R: tokio::io::AsyncRead + Send + Unpin + 'static,
{
    tokio::spawn(async move {
        let mut reader = reader;
        let mut output = Vec::new();
        reader.read_to_end(&mut output).await?;
        Ok(output)
    })
}

/// A join failure is a server failure too: the Git subprocess may have
/// completed, but we cannot honestly tell the client that its response was
/// delivered if the task that copied it failed or was cancelled.
///
/// Both failure modes collapse into one `anyhow::Error` here so every caller
/// classifies them identically — the `unwrap_or_default()` that used to sit at
/// these call sites is what turned a broken copy into a valid, empty protocol
/// response.
async fn collect_git_response_bytes(
    reader_task: tokio::task::JoinHandle<std::io::Result<Vec<u8>>>,
) -> Result<Vec<u8>> {
    reader_task
        .await
        .map_err(anyhow::Error::from)
        .and_then(|result| result.map_err(anyhow::Error::from))
}

/// Turn a drained receive-pack response into either its bytes or the sanitized
/// 5xx that says the drain failed.
///
/// `handle_git_receive_pack` returns the bare tuple shape (not `Response`) on
/// every branch, and its success branch also fires the post-push hooks — so it
/// needs the error as a value it can `return` *before* those side effects,
/// rather than an already-built `Response`.
///
/// Upload-pack has no twin of this any more: its response is streamed rather
/// than collected (`stream_upload_pack_response`), because a clone is sized by
/// the repository. A receive-pack response is a per-ref status report — bounded
/// by the push's own ref count — so draining it stays the simpler, honest
/// choice there.
async fn collect_receive_pack_response(
    reader_task: tokio::task::JoinHandle<std::io::Result<Vec<u8>>>,
    operation: &'static str,
) -> std::result::Result<Vec<u8>, ReceivePackResponse> {
    collect_git_response_bytes(reader_task)
        .await
        .map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                [(header::CONTENT_TYPE, "text/plain")],
                Body::from(git_failure_body(operation, &error)),
            )
        })
}

/// The bare tuple shape `handle_git_receive_pack` answers with on every branch.
type ReceivePackResponse = (StatusCode, [(header::HeaderName, &'static str); 1], Body);

/// A receive-pack run that came back without a `ReceivePackOutcome`.
///
/// The two arms answer the client differently (500 vs 504) but owe the push the
/// same thing: neither of them proves the refs stayed put. `TimedOut` in
/// particular *cannot* prove it — the budget bounds the whole handler, so it
/// elapses over a push that is already written just as readily as over one that
/// never started. Collapsing both into one `Err` is what puts the
/// applied-updates check on a single path (card_ca431156e7df).
enum ReceivePackFailure {
    Handler(anyhow::Error),
    TimedOut,
}

/// The failure twin of [`finish_landed_receive_pack`]: what a receive-pack run
/// that came back without an outcome still owes, and what the client hears.
///
/// "No outcome" is not "nothing happened". `with_git_timeout` bounds the whole
/// push handler, so an elapsed budget drops the future — including a future
/// whose `update_ref` calls have already run, since the report-status write and
/// the response drain are the last things in it. The client is told the truth
/// (504: it does not know what became of its push), but the branch has moved,
/// and its retry will carry no objects and be answered `Everything
/// up-to-date` — so this is the only chance the pipeline, the `push` webhook,
/// the watch fan-out and the open-PR head-SHA refresh will get. The sink was
/// created outside the timeout for exactly this reason (card_ca431156e7df).
fn split_failed_receive_pack(
    failure: ReceivePackFailure,
    applied: &rg_git::protocol::receive_pack::AppliedRefUpdates,
) -> (
    Option<Vec<rg_git::protocol::receive_pack::RefUpdate>>,
    ReceivePackResponse,
) {
    let landed = applied.take_landed();

    let response = match failure {
        ReceivePackFailure::Handler(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            [(header::CONTENT_TYPE, "text/plain")],
            Body::from(git_failure_body("receive-pack", &error)),
        ),
        ReceivePackFailure::TimedOut => (
            StatusCode::GATEWAY_TIMEOUT,
            [(header::CONTENT_TYPE, "text/plain")],
            Body::from("git operation timed out"),
        ),
    };

    (landed, response)
}

/// Finish a push that has already landed: hand back the ref updates the
/// post-push hooks are owed, together with what the client hears.
///
/// Everything that can fail here fails *after* rg-git's point of no return —
/// the refs are in `refs/*`, and the pusher's retry carries no objects and gets
/// `Everything up-to-date`. So the client is still told the truth (it did not
/// get its report-status, so it hears a 5xx), but the CI pipeline, the `push`
/// webhook, the watch fan-out and the open-PR head-SHA refresh are owed either
/// way. Handing the updates back instead of `return`ing a response is what
/// keeps that true: no branch remains from which a landed push can leave
/// without its hooks (card_abd7384eed60 — the mirror image of
/// card_9c1d563ece91, which answered `200` for a response we never read).
async fn finish_landed_receive_pack(
    outcome: rg_git::protocol::receive_pack::ReceivePackOutcome,
    buf_writer: tokio::io::DuplexStream,
    reader_task: tokio::task::JoinHandle<std::io::Result<Vec<u8>>>,
) -> (
    Vec<rg_git::protocol::receive_pack::RefUpdate>,
    ReceivePackResponse,
) {
    let rg_git::protocol::receive_pack::ReceivePackOutcome {
        ref_updates,
        report_status,
    } = outcome;

    let response =
        match drain_landed_receive_pack_response(report_status, buf_writer, reader_task).await {
            Ok(output) => (
                StatusCode::OK,
                [(
                    header::CONTENT_TYPE,
                    "application/x-git-receive-pack-result",
                )],
                Body::from(output),
            ),
            Err(response) => response,
        };

    (ref_updates, response)
}

/// The response half of [`finish_landed_receive_pack`]: the report-status
/// bytes the client is owed, or the 5xx naming the step that failed.
async fn drain_landed_receive_pack_response(
    report_status: Result<()>,
    mut buf_writer: tokio::io::DuplexStream,
    reader_task: tokio::task::JoinHandle<std::io::Result<Vec<u8>>>,
) -> std::result::Result<Vec<u8>, ReceivePackResponse> {
    if let Err(error) = report_status {
        drop(buf_writer);
        reader_task.abort();
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            [(header::CONTENT_TYPE, "text/plain")],
            Body::from(git_failure_body("send receive-pack response", &error)),
        ));
    }

    if let Err(error) = buf_writer.flush().await {
        drop(buf_writer);
        reader_task.abort();
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            [(header::CONTENT_TYPE, "text/plain")],
            Body::from(format!(
                "failed to flush git receive-pack response: {error}"
            )),
        ));
    }
    drop(buf_writer);

    // A copy that failed, panicked, or was cancelled cannot be reported as a
    // delivered push: the partial (or empty) buffer would go out as
    // `200 …-receive-pack-result`, telling the client its refs landed with
    // nothing to say which of them actually did (card_9c1d563ece91 — the
    // receive-pack twin of the upload-pack fix in card_2bfc8c1d8648).
    collect_receive_pack_response(reader_task, "read receive-pack response").await
}

/// Working window between the protocol handler and the response stream.
///
/// This is now the *whole* server-side cost of a clone's body: rg-git streams
/// `git pack-objects` a chunk at a time into this duplex, and the response
/// stream drains it a chunk at a time into the socket. Nothing on the path
/// holds a pack any more.
const UPLOAD_PACK_WINDOW_BYTES: usize = 64 * 1024;

/// Which upload-pack dialect a POST asked for.
///
/// The two differ only in the handler called; every resource bound, status
/// mapping and log line below is shared, so they cannot drift apart the way two
/// copies of the same match arm did.
#[derive(Clone, Copy)]
enum UploadPackProtocol {
    V1,
    V2,
}

impl UploadPackProtocol {
    /// The operation name used in the operator log and the sanitized 5xx body.
    fn operation(self) -> &'static str {
        match self {
            Self::V1 => "upload-pack",
            Self::V2 => "upload-pack (v2)",
        }
    }
}

/// How the protocol handler ended, as seen from outside its task.
enum UploadPackOutcome {
    Completed,
    Failed(anyhow::Error),
    TimedOut,
}

/// Serve a clone/fetch by streaming the protocol handler's output, never
/// collecting it.
///
/// **Why the first chunk is read here.** Streaming and honest status codes pull
/// in opposite directions: once a byte of body is on the wire the status is
/// spent, but a clone is exactly the response that must not be buffered to
/// learn its outcome. The split is the first read. Until it returns, nothing
/// has been sent and every failure is still answerable as `500` / `504` — which
/// covers the failures that matter, because a repository that will not open, a
/// malformed request or an immediate `pack-objects` spawn failure all happen
/// before the handler writes anything. After it returns, the failures left are
/// mid-pack ones, and those are reported the way the git protocol reports them:
/// a band-3 error from rg-git plus a broken body here, never a tidy short
/// response that reads as a complete clone (`card_2bfc8c1d8648`).
///
/// **When the client goes away** the handler goes with it, whether it has begun
/// to answer or not: nobody else can use what it computes. Its `git` is killed
/// and its place is free again. A push is not served here, and runs to its end.
#[allow(clippy::too_many_arguments)]
async fn stream_upload_pack_response(
    protocol: UploadPackProtocol,
    repository: impl rg_git::protocol::ServedRepository + Send + 'static,
    staged: StagedGitBody,
    session: rg_core::git_sessions::GitSessionPermit,
    stream_timeout_secs: u64,
    idle_timeout_secs: u64,
    owner: &str,
    repo: &str,
) -> Response {
    let (mut buf_reader, mut buf_writer) = tokio::io::duplex(UPLOAD_PACK_WINDOW_BYTES);
    let operation = protocol.operation();

    // Aborted when it is dropped: with this future until the answer begins, and
    // with the body of the response from then on.
    let handler = AbortOnDropHandle::new(tokio::spawn(async move {
        // The place in the git-session limiter lives exactly as long as the
        // task that owns the `git` child, however the response ends.
        let _session = session;
        // The spool file travels with its handler: dropped here rather than in the
        // request scope, it is gone as soon as the pack that reads it is done.
        let StagedGitBody { bytes, kept: _kept } = staged;

        let outcome = with_git_timeout(stream_timeout_secs, async {
            match protocol {
                UploadPackProtocol::V1 => {
                    rg_git::protocol::upload_pack::handle_upload_pack_http(
                        &repository,
                        bytes,
                        &mut buf_writer,
                    )
                    .await
                }
                UploadPackProtocol::V2 => {
                    rg_git::protocol::v2::handle_v2_http(&repository, bytes, &mut buf_writer).await
                }
            }
        })
        .await;

        // Flush, then close the write half: end-of-stream on the reader is what
        // tells the response body the answer is complete.
        let flushed = buf_writer.flush().await;
        drop(buf_writer);

        match outcome {
            Ok(Ok(())) => match flushed {
                Ok(()) => UploadPackOutcome::Completed,
                Err(error) => UploadPackOutcome::Failed(
                    anyhow::Error::from(error).context("failed to flush git upload-pack response"),
                ),
            },
            // The client asked for what it may not have and was told so in an
            // `ERR` packet: that is the whole protocol answer, delivered, not a
            // failure of ours to report as `500` (card_bd1b7010d482).
            Ok(Err(error))
                if rg_git::protocol::client_refusal(&error).is_some() && flushed.is_ok() =>
            {
                tracing::warn!(
                    refusal = %format!("{error:#}"),
                    %operation,
                    "git {operation} request refused"
                );
                UploadPackOutcome::Completed
            }
            Ok(Err(error)) => UploadPackOutcome::Failed(error),
            Err(_elapsed) => UploadPackOutcome::TimedOut,
        }
    }));

    let mut head = vec![0u8; UPLOAD_PACK_WINDOW_BYTES];
    let first = match buf_reader.read(&mut head).await {
        Ok(read) => read,
        Err(error) => {
            let error = anyhow::Error::from(error).context("read git upload-pack response");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                [(header::CONTENT_TYPE, "text/plain")],
                Body::from(git_failure_body(operation, &error)),
            )
                .into_response();
        }
    };

    if first == 0 {
        // End of stream with nothing written: the handler is already finished
        // (that is what closed the write half), so its verdict is the whole
        // answer and no bytes have committed us to a status yet.
        return match handler.await {
            Ok(UploadPackOutcome::Completed) => (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "application/x-git-upload-pack-result")],
                Body::empty(),
            )
                .into_response(),
            Ok(UploadPackOutcome::Failed(error)) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                [(header::CONTENT_TYPE, "text/plain")],
                Body::from(git_failure_body(operation, &error)),
            )
                .into_response(),
            Ok(UploadPackOutcome::TimedOut) => {
                tracing::warn!(
                    %owner, %repo, timeout_secs = stream_timeout_secs,
                    "git {operation} exceeded wall-clock timeout — killed git, returning 504"
                );
                (
                    StatusCode::GATEWAY_TIMEOUT,
                    [(header::CONTENT_TYPE, "text/plain")],
                    Body::from("git operation timed out"),
                )
                    .into_response()
            }
            // A panicked or cancelled handler task is a server failure like any
            // other: it must not become a valid, empty protocol response.
            Err(join_error) => {
                let error = anyhow::Error::from(join_error).context("git upload-pack handler task");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    [(header::CONTENT_TYPE, "text/plain")],
                    Body::from(git_failure_body(operation, &error)),
                )
                    .into_response()
            }
        };
    }

    head.truncate(first);
    let owner = owner.to_string();
    let repo = repo.to_string();
    let completion = async move {
        match handler.await {
            Ok(UploadPackOutcome::Completed) => Ok(()),
            Ok(UploadPackOutcome::Failed(error)) => {
                tracing::error!(
                    error = %format!("{error:#}"),
                    %operation, %owner, %repo,
                    "git upload-pack failed after the response had begun — breaking the body so \
                     the client cannot read a partial pack as a complete clone"
                );
                Err(std::io::Error::other("git upload-pack failed mid-response"))
            }
            Ok(UploadPackOutcome::TimedOut) => {
                tracing::warn!(
                    %owner, %repo, timeout_secs = stream_timeout_secs,
                    "git {operation} exceeded wall-clock timeout mid-response — killed git, \
                     breaking the body"
                );
                Err(std::io::Error::other(
                    "git operation timed out mid-response",
                ))
            }
            Err(join_error) => {
                tracing::error!(
                    error = %join_error,
                    %operation, %owner, %repo,
                    "git upload-pack handler task did not finish — breaking the body"
                );
                Err(std::io::Error::other(
                    "git upload-pack handler task did not finish",
                ))
            }
        }
    };

    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/x-git-upload-pack-result")],
        crate::http_stream::reader_body_with_idle(
            axum::body::Bytes::from(head),
            buf_reader,
            completion,
            idle_timeout_secs,
        ),
    )
        .into_response()
}

/// Classify a DB-touching error into an HTTP status while preserving the git
/// smart-HTTP response envelope.
///
/// The git client reads the status line and body in the protocol's own framing
/// (`application/x-git-*-result` / `text/plain`), so — unlike the JSON API — we
/// can't route these errors through `AppError` without breaking the
/// content-type git expects. Instead we classify only the *status*: a
/// `sea_orm::DbErr` the caller should come back for — the database was
/// unreachable, or the transaction lost to a concurrent writer — seen through
/// any `anyhow` `.context()` layers, is a transient failure → 503; everything
/// else stays 500. The predicate is shared with the JSON API
/// (`From<DbErr> for AppError`) and the OCI registry (`oci::oci_status_for`)
/// via `AppError::is_db_retryable`, so a database that is down or contended
/// classifies identically on every transport.
/// The answer when the caller's credential could not be resolved.
///
/// A credential of this server that names nothing live — a revoked or expired
/// token, an expired session — is the client's to fix, and is answered `401`
/// with the challenge that makes `git` ask its credential helper again,
/// rather than served as anonymous (card_a4af86811bd9). A live token that may
/// not touch repositories is answered `403` with the reason and no challenge:
/// a `401` would have `git` forget a token that is good. Anything else is a
/// failure to look the credential up, and keeps its 5xx.
fn git_credential_failure(
    e: &anyhow::Error,
) -> (StatusCode, [(header::HeaderName, &'static str); 1], String) {
    if e.downcast_ref::<crate::pat_auth::DeadCredential>()
        .is_some()
    {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Basic realm=\"Plombir Git\"")],
            crate::pat_auth::DeadCredential.to_string(),
        );
    }
    if let Some(refused) = e.downcast_ref::<crate::pat_auth::RepoScopeMissing>() {
        return (
            StatusCode::FORBIDDEN,
            [(header::CONTENT_TYPE, "text/plain")],
            refused.to_string(),
        );
    }
    (
        git_db_status(e),
        [(header::CONTENT_TYPE, "text/plain")],
        git_failure_body("resolve git credential", e),
    )
}

/// The refusal of a bot which has spent its request budget, `None` for anybody
/// else.
///
/// Counts one request, so each handler asks once, when it first reads the
/// credential. Reading it again, after a body has arrived or for a repository
/// that moved, is the same request.
fn agent_budget_refusal(state: &AppState, credential: Option<&GitCredential>) -> Option<Response> {
    let grant = credential?.grant.as_ref()?;
    let wait = crate::pat_auth::spend_agent_request(state, grant.owner()).err()?;
    let refusal = (
        StatusCode::TOO_MANY_REQUESTS,
        [(header::CONTENT_TYPE, "text/plain")],
        crate::pat_auth::AGENT_BUDGET_SPENT,
    )
        .into_response();
    Some(crate::rate_limit::blocked(refusal, wait))
}

fn git_db_status(e: &anyhow::Error) -> StatusCode {
    match e.downcast_ref::<sea_orm::DbErr>() {
        Some(db_err) if crate::error::AppError::is_db_retryable(db_err) => {
            StatusCode::SERVICE_UNAVAILABLE
        }
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// Git Smart HTTP `/info/refs` endpoint.
///
/// CRITICAL: Content-Type handling (pitfall #6)
///
/// The Git Smart HTTP protocol is VERY sensitive to Content-Type headers.
/// Incorrect Content-Type will cause `git` client to silently fail or
/// report "fatal: protocol error: bad line length character".
///
/// Correct Content-Types:
/// - info/refs response:
///   - upload-pack: `application/x-git-upload-pack-advertisement`
///   - receive-pack: `application/x-git-receive-pack-advertisement`
/// - request body (POST):
///   - upload-pack: `application/x-git-upload-pack-request`
///   - receive-pack: `application/x-git-receive-pack-request`
/// - response body (POST):
///   - upload-pack: `application/x-git-upload-pack-result`
///   - receive-pack: `application/x-git-receive-pack-result`
///
/// Common mistake: Using `text/plain` or wrong subtype will break git clients.
/// Always verify Content-Type matches the Git Smart HTTP spec exactly.
///
/// Strip `.git` suffix from repo name so both `owner/repo.git` and
/// `owner/repo` path formats resolve to the same bare repository.
fn strip_git_suffix(repo: &str) -> String {
    repo.strip_suffix(".git")
        .map(|s| s.to_string())
        .unwrap_or_else(|| repo.to_string())
}

/// `GET …/{owner}/{repo}/info/refs` at an address a rename or a transfer left
/// (card_e83bf21a5e5b): the first request of every clone, fetch and push.
///
/// Answered by [`handle_info_refs`] first; a missing-name 404 or anonymous
/// credential challenge is looked at again.
/// If the address leads to a repository, the caller is checked against *that*
/// repository exactly as the live name would check them — so an anonymous
/// clone of a private one gets the `401` challenge and comes back with
/// credentials — and then redirected (`308`) to the same URL under the new
/// name. git follows the redirect of this initial request and talks to the new
/// address for the rest of the operation.
pub(crate) async fn handle_info_refs_following_renames(
    state: State<AppState>,
    headers: axum::http::HeaderMap,
    axum::extract::OriginalUri(original): axum::extract::OriginalUri,
    axum::extract::Path((owner, repo)): axum::extract::Path<(String, String)>,
    query: Query<std::collections::HashMap<String, String>>,
) -> Response {
    let service = query.get("service").cloned().unwrap_or_default();
    let response = handle_info_refs(
        State(state.0.clone()),
        headers.clone(),
        axum::extract::Path((owner.clone(), repo.clone())),
        query,
    )
    .await;
    if !matches!(
        response.status(),
        StatusCode::NOT_FOUND | StatusCode::UNAUTHORIZED
    ) {
        return response;
    }
    let name = strip_git_suffix(&repo);
    let (target, new_owner) = match rg_core::repo::service::find_renamed_repo(
        &state.db, &owner, &name,
    )
    .await
    {
        Ok(Some(found)) => found,
        Ok(None) => return response,
        Err(error) => {
            tracing::warn!(owner, name = %name, error = %format!("{error:#}"), "renamed-repository lookup failed");
            return response;
        }
    };
    let credential = match extract_git_credential(&state, &headers).await {
        Ok(credential) => credential,
        Err(_) => return response,
    };
    if let Err(refusal) =
        git_transport_refusal(credential.as_ref(), &new_owner, &target.name, &headers).await
    {
        return refusal.into_response();
    }
    let target_name = target.name.clone();
    if let Err(refusal) = check_git_access_to(
        &state,
        &headers,
        credential.as_ref(),
        &new_owner,
        &target_name,
        Some(target),
        service == "git-receive-pack",
    )
    .await
    {
        return refusal.into_response();
    }
    // Same prefix (`/git` or none), same `.git` spelling, same query.
    let path = original.path();
    let old_segment = format!("/{owner}/{repo}/info/refs");
    let Some(prefix) = path.strip_suffix(old_segment.as_str()) else {
        return response;
    };
    let suffix = if repo.ends_with(".git") { ".git" } else { "" };
    let location = format!(
        "{prefix}/{new_owner}/{target_name}{suffix}/info/refs{}",
        original
            .query()
            .map(|query| format!("?{query}"))
            .unwrap_or_default()
    );
    (
        StatusCode::PERMANENT_REDIRECT,
        [(header::LOCATION, location)],
    )
        .into_response()
}

pub(crate) async fn handle_info_refs(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    axum::extract::Path((owner, repo)): axum::extract::Path<(String, String)>,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> Response {
    // Strip .git suffix so both `owner/repo.git` and `owner/repo` work
    let repo = strip_git_suffix(&repo);
    let service = params.get("service").map(|s| s.as_str()).unwrap_or("");

    // H-02: Validate owner/repo before constructing repository path
    if let Err(e) = rg_core::platform::validate_repo_path(&owner) {
        return (
            StatusCode::BAD_REQUEST,
            [(header::CONTENT_TYPE, "text/plain")],
            e.to_string(),
        )
            .into_response();
    }
    if let Err(e) = rg_core::platform::validate_repo_path(&repo) {
        return (
            StatusCode::BAD_REQUEST,
            [(header::CONTENT_TYPE, "text/plain")],
            e.to_string(),
        )
            .into_response();
    }

    let repo_path = state.repo_root.join(format!("{}/{}.git", owner, repo));

    // Extract actor from auth header
    let credential = match extract_git_credential(&state, &headers).await {
        Ok(credential) => credential,
        Err(e) => return git_credential_failure(&e).into_response(),
    };
    if let Some(refusal) = agent_budget_refusal(&state, credential.as_ref()) {
        return refusal;
    }
    let require_write = service == "git-receive-pack";
    let repository = match check_git_access(
        &state,
        &headers,
        credential.as_ref(),
        &owner,
        &repo,
        require_write,
    )
    .await
    {
        Ok(repository) => repository,
        Err(refusal) => return refusal.into_response(),
    };
    // A push begins here, and waits for a rename under way as its pack does.
    let actor_id = credential.as_ref().map(|credential| credential.user_id);
    let _in_place = if require_write {
        match rg_core::repo::service::keep_storage_for_upload(
            &state.db,
            &state.repo_root,
            repository.id,
        )
        .await
        {
            Ok(place) if (&place.owner, &place.name) == (&owner, &repo) => {
                // Whoever pushes may have lost their access while this waited.
                let allowed = authorize_staged_git_request(
                    &state,
                    &headers,
                    &owner,
                    &repo,
                    repository.id,
                    credential.as_ref(),
                    require_write,
                );
                if let Err(refusal) = allowed.await {
                    return refusal;
                }
                Some(place)
            }
            // It has another name now.
            Ok(_) => return missing_git_repository(actor_id).into_response(),
            Err(error) => return refused_storage(&error, actor_id),
        }
    } else {
        None
    };
    let directory = match hold_directory(&state.db, &state.repo_root, &repo_path, &repository).await
    {
        Ok(directory) => directory,
        Err(error) => return refused_storage(&error, actor_id),
    };

    // Check if client wants Protocol V2
    let wants_v2 = git_v2::wants_protocol_v2(&headers);

    match service {
        "git-upload-pack" | "git-receive-pack" => {
            if wants_v2 {
                // Protocol V2: send capability advertisement (refs sent via ls-refs command)
                return match build_v2_capability_advertisement() {
                    Ok(data) => {
                        let content_type = if service == "git-upload-pack" {
                            "application/x-git-upload-pack-advertisement"
                        } else {
                            "application/x-git-receive-pack-advertisement"
                        };
                        (StatusCode::OK, [(header::CONTENT_TYPE, content_type)], data)
                    }
                    Err(e) => (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        [(header::CONTENT_TYPE, "text/plain")],
                        git_failure_body("v2 capability advertisement", &e),
                    ),
                }
                .into_response();
            }

            // Protocol V1: send full ref advertisement
            let content_type = if service == "git-upload-pack" {
                "application/x-git-upload-pack-advertisement"
            } else {
                "application/x-git-receive-pack-advertisement"
            };

            let service_for_refs = service.to_string();
            let directory = std::sync::Arc::new(directory);
            let read = std::sync::Arc::clone(&directory);
            let info_refs = rg_core::blocking::run_blocking_git(
                "building HTTP Git ref advertisement",
                move || build_info_refs(read.path(), &service_for_refs),
            )
            .await;
            let in_place = rg_core::repo::reading::is_still_its_own(
                &state.db,
                &state.repo_root,
                &directory,
                repository.id,
            );
            match in_place.await {
                Ok(true) => {}
                Ok(false) => {
                    let moved = rg_core::repo::reading::is_moving();
                    return refused_storage(&moved, actor_id);
                }
                Err(error) => return refused_storage(&error, actor_id),
            }
            match info_refs {
                Ok(data) => (StatusCode::OK, [(header::CONTENT_TYPE, content_type)], data),
                Err(e) => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    [(header::CONTENT_TYPE, "text/plain")],
                    // `build_info_refs` opens the bare repository, and its
                    // context carries the server-side path.
                    git_failure_body("ref advertisement", &e),
                ),
            }
        }
        _ => (
            StatusCode::BAD_REQUEST,
            [(header::CONTENT_TYPE, "text/plain")],
            "invalid or missing service parameter".to_string(),
        ),
    }
    .into_response()
}

fn build_info_refs(repo_path: &std::path::Path, service: &str) -> Result<String> {
    let mut buf = String::new();
    // Pitfall #1: the "# service=" line must be wrapped in a pkt-line, not written raw
    let svc_line = format!("# service={}\n", service);
    buf.push_str(&format!("{:04x}", svc_line.len() + 4));
    buf.push_str(&svc_line);
    buf.push_str("0000");

    let advertisement = rg_git::ref_advertisement::collect_for_clients(repo_path)
        .context("failed to collect repository refs")?;
    let mut ref_list = advertisement.refs;

    if let Some(head_oid) = advertisement.head_oid {
        ref_list.insert(0, (head_oid, "HEAD".to_string()));
    }

    let caps = if service == "git-upload-pack" {
        rg_git::protocol::upload_pack::HTTP_UPLOAD_PACK_CAPABILITIES
    } else {
        rg_git::protocol::receive_pack::CAPABILITIES
    };

    if let Some((sha, refname)) = ref_list.first() {
        // First ref line carries capabilities after NUL separator
        // Format: <SHA> <refname>\0<capabilities>\n
        let payload = format!("{} {}\0{}\n", sha, refname, caps);
        let line = format!("{:04x}", payload.len() + 4);
        buf.push_str(&line);
        buf.push_str(&payload);
    } else {
        // Empty repository: send a dummy HEAD line with capabilities
        // Format: <null SHA> HEAD\0<capabilities>\n
        let null_sha = "0000000000000000000000000000000000000000";
        let payload = format!("{} HEAD\0{}\n", null_sha, caps);
        let line = format!("{:04x}", payload.len() + 4);
        buf.push_str(&line);
        buf.push_str(&payload);
    }

    for (sha, refname) in ref_list.iter().skip(1) {
        let payload = format!("{} {}\n", sha, refname);
        let line = format!("{:04x}", payload.len() + 4);
        buf.push_str(&line);
        buf.push_str(&payload);
    }

    buf.push_str("0000");
    Ok(buf)
}

/// Build Protocol V2 capability advertisement.
/// Format: version 2 + capabilities + flush
/// Manual pkt-line construction to avoid async in sync context.
fn build_v2_capability_advertisement() -> Result<String> {
    use std::io::Write;

    let mut buf = Vec::new();

    // Pitfall: Smart HTTP requires the "# service=" line to be wrapped in a pkt-line + flush
    let svc_line = "# service=git-upload-pack\n".to_string();
    let len = svc_line.len() + 4;
    write!(buf, "{:04x}", len)?;
    buf.extend_from_slice(svc_line.as_bytes());
    buf.extend_from_slice(b"0000");

    // Helper to write pkt-line data (pitfall: the pkt-line payload ends with \n,
    // length header = payload.len() + 4 (header) + 1 (\n); writeln! supplies the \n)
    let write_pkt = |buf: &mut Vec<u8>, text: &str| {
        let payload = text.as_bytes();
        let len = payload.len() + 4 + 1; // +4 for hex header, +1 for trailing \n
        writeln!(buf, "{:04x}{}", len, text)?;
        Ok::<(), std::io::Error>(())
    };

    // Protocol version line
    write_pkt(&mut buf, "version 2")?;
    for capability in rg_git::protocol::v2::ADVERTISED_CAPABILITIES {
        write_pkt(&mut buf, capability)?;
    }

    // Flush packet
    buf.extend_from_slice(b"0000");

    Ok(String::from_utf8(buf)?)
}

pub(crate) async fn handle_git_upload_pack(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    axum::extract::Path((owner, repo)): axum::extract::Path<(String, String)>,
    body: axum::body::Body,
) -> Response {
    // Strip .git suffix so both `owner/repo.git` and `owner/repo` work
    let repo = strip_git_suffix(&repo);
    // H-02: Validate owner/repo before constructing repository path
    if let Err(e) = rg_core::platform::validate_repo_path(&owner) {
        return (
            StatusCode::BAD_REQUEST,
            [(header::CONTENT_TYPE, "text/plain")],
            Body::from(e.to_string()),
        )
            .into_response();
    }
    if let Err(e) = rg_core::platform::validate_repo_path(&repo) {
        return (
            StatusCode::BAD_REQUEST,
            [(header::CONTENT_TYPE, "text/plain")],
            Body::from(e.to_string()),
        )
            .into_response();
    }

    let repo_path = state.repo_root.join(format!("{}/{}.git", owner, repo));

    // Check read access
    let credential = match extract_git_credential(&state, &headers).await {
        Ok(credential) => credential,
        Err(e) => return git_credential_failure(&e).into_response(),
    };
    if let Some(refusal) = agent_budget_refusal(&state, credential.as_ref()) {
        return refusal;
    }
    let actor_id = credential.as_ref().map(|credential| credential.user_id);
    let initial_repository =
        match check_git_access(&state, &headers, credential.as_ref(), &owner, &repo, false).await {
            Ok(repository) => repository,
            Err(refusal) => return refusal.into_response(),
        };

    // Before the body is taken: there may be nothing to answer it from.
    let there = hold_directory(&state.db, &state.repo_root, &repo_path, &initial_repository);
    if let Err(error) = there.await {
        return refused_storage(&error, actor_id);
    }

    // Record fetch/clone/pull duration + count across every return path below.
    let _op_timer = GitOpTimer::new("fetch");

    // Authenticate and resolve repository storage before reading attacker-owned
    // bytes. The request is then spooled under the negotiation ceiling, keeping
    // both unauthenticated work and per-request RAM bounded.
    let coding = match request_coding(&headers) {
        Ok(coding) => coding,
        Err((status, msg)) => {
            return (
                status,
                [(header::CONTENT_TYPE, "text/plain")],
                Body::from(msg),
            )
                .into_response();
        }
    };
    let staging = Staging {
        repo_root: &state.repo_root,
        room: &state.git_bodies.fetches,
        source: git_session_source(credential.as_ref().map(|it| it.user_id), &headers),
        max_bytes: rg_git::protocol::MAX_NEGOTIATION_INPUT_BYTES,
        idle_secs: state.git_idle_timeout_secs,
        is_ready: true,
    };
    let staged = match stage_git_body(body, coding, staging).await {
        Ok(staged) => staged,
        Err(not_staged) => return not_staged.answer(false).await,
    };
    let repository = match authorize_staged_git_request(
        &state,
        &headers,
        &owner,
        &repo,
        initial_repository.id,
        credential.as_ref(),
        false,
    )
    .await
    {
        Ok((_, repository)) => repository,
        Err(response) => return response,
    };
    let directory = hold_directory(&state.db, &state.repo_root, &repo_path, &repository);
    let directory = match directory.await {
        Ok(directory) => directory,
        Err(error) => return refused_storage(&error, actor_id),
    };
    // Check if client wants Protocol V2
    let protocol = if git_v2::wants_protocol_v2(&headers) {
        UploadPackProtocol::V2
    } else {
        UploadPackProtocol::V1
    };

    let session = match acquire_git_session(state.git_sessions, actor_id, &headers, "upload-pack") {
        Ok(permit) => permit,
        Err(saturated) => return git_busy_response(&saturated),
    };

    let served = rg_core::repo::reading::ServedDirectory {
        db: state.db.clone(),
        repo_root: state.repo_root.to_path_buf(),
        repo_id: repository.id,
        held: directory,
    };
    stream_upload_pack_response(
        protocol,
        served,
        staged,
        session,
        state.git_stream_timeout_secs,
        state.git_idle_timeout_secs,
        &owner,
        &repo,
    )
    .await
}

/// Whom a git request is charged to: its account, or where it comes from.
fn git_session_source(
    actor_id: Option<i64>,
    headers: &axum::http::HeaderMap,
) -> Option<rg_core::git_sessions::SessionSource> {
    rg_core::git_sessions::SessionSource::of(actor_id, crate::client_ip::from_headers(headers))
}

/// A place for one git session in `limiter` — in production the process-wide
/// one both transports share — charged to the account or, anonymous, to the
/// client address the server resolved (card_444288887c81).
///
/// Taken after the request is authorized and staged and before any `git` is
/// spawned, so a refusal starts nothing. No place is a `503` with
/// `Retry-After`: the server is busy, which is neither the client's fault nor
/// a lasting state.
pub(crate) fn acquire_git_session(
    limiter: &rg_core::git_sessions::GitSessionLimiter,
    actor_id: Option<i64>,
    headers: &axum::http::HeaderMap,
    operation: &'static str,
) -> Result<rg_core::git_sessions::GitSessionPermit, rg_core::git_sessions::GitSessionsSaturated> {
    let source = git_session_source(actor_id, headers);
    limiter
        .try_acquire(source)
        .inspect_err(|saturated| {
            tracing::warn!(?source, %operation, %saturated, "git session refused: no place in the limiter");
        })
}

/// The answer to a push whose repository could not be kept where it is: it is gone,
/// or somebody has it to themselves for longer than a push waits.
fn refused_storage(error: &anyhow::Error, actor_id: Option<i64>) -> Response {
    if error.is::<rg_core::error::NotFound>() {
        return missing_git_repository(actor_id).into_response();
    }
    if error.is::<rg_core::operation_lock::RepositoryInUse>()
        || error.is::<rg_core::error::TryAgain>()
    {
        if let Some(message) = rg_core::error::client_facing_message(error) {
            return git_busy_response(&message);
        }
    }
    (
        git_db_status(error),
        [(header::CONTENT_TYPE, "text/plain")],
        Body::from(git_failure_body("keep the repository in place", error)),
    )
        .into_response()
}

/// The answer to a request that can be repeated as it is in a moment, one that
/// [`acquire_git_session`] found no place for among them.
fn git_busy_response(reason: &dyn std::fmt::Display) -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [
            (header::CONTENT_TYPE, "text/plain"),
            (header::RETRY_AFTER, GIT_SESSION_RETRY_AFTER_SECS),
        ],
        Body::from(format!("{reason}\n")),
    )
        .into_response()
}

/// How long a refused git client is told to wait — about one fetch.
pub(crate) const GIT_SESSION_RETRY_AFTER_SECS: &str = "5";

pub(crate) async fn handle_git_receive_pack(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    axum::extract::Path((owner, repo)): axum::extract::Path<(String, String)>,
    body: axum::body::Body,
) -> Response {
    // Strip .git suffix so both `owner/repo.git` and `owner/repo` work
    let repo = strip_git_suffix(&repo);
    // H-02: Validate owner/repo before constructing repository path
    if let Err(e) = rg_core::platform::validate_repo_path(&owner) {
        return (
            StatusCode::BAD_REQUEST,
            [(header::CONTENT_TYPE, "text/plain")],
            Body::from(e.to_string()),
        )
            .into_response();
    }
    if let Err(e) = rg_core::platform::validate_repo_path(&repo) {
        return (
            StatusCode::BAD_REQUEST,
            [(header::CONTENT_TYPE, "text/plain")],
            Body::from(e.to_string()),
        )
            .into_response();
    }

    let repo_path = state.repo_root.join(format!("{}/{}.git", owner, repo));

    // Check write access
    let credential = match extract_git_credential(&state, &headers).await {
        Ok(credential) => credential,
        Err(e) => return git_credential_failure(&e).into_response(),
    };
    if let Some(refusal) = agent_budget_refusal(&state, credential.as_ref()) {
        return refusal;
    }
    let repo_model =
        match check_git_access(&state, &headers, credential.as_ref(), &owner, &repo, true).await {
            Ok(repository) => repository,
            Err(refusal) => return refusal.into_response(),
        };

    // Record push duration + count across every return path below.
    let op_timer = GitOpTimer::new("push");

    // Decided before anything is spawned, in the one loader SSH calls too: the
    // repository's pull mirror, branch and tag protection, the token's own
    // narrowing and the LFS locks other people hold. A rule whose stored
    // allow-list does not decode is a fault of ours, and the client has to
    // hear that rather than "push to protected branch … is not allowed" —
    // which would blame the pusher for a broken row and, for a pusher who *is*
    // on the list, be a lie.
    if let Err(response) = current_git_push_policy(&state, repo_model.id, credential.as_ref()).await
    {
        return response;
    }

    // Initial checks bound unauthenticated work. Staging may outlive those
    // decisions, so authority and the complete push policy are reloaded below.
    let coding = match request_coding(&headers) {
        Ok(coding) => coding,
        Err((status, msg)) => {
            return (
                status,
                [(header::CONTENT_TYPE, "text/plain")],
                Body::from(msg),
            )
                .into_response();
        }
    };
    let staging = Staging {
        repo_root: &state.repo_root,
        room: &state.git_bodies.pushes,
        source: git_session_source(credential.as_ref().map(|it| it.user_id), &headers),
        max_bytes: rg_git::protocol::receive_pack::MAX_PACK_INPUT_BYTES,
        idle_secs: state.git_idle_timeout_secs,
        is_ready: false,
    };
    let staged = match stage_git_body(body, coding, staging).await {
        Ok(staged) => staged,
        Err(not_staged) => return not_staged.answer(true).await,
    };
    // Nobody renames the repository from here until its refs are written. The name
    // of the request is looked up once more under the lock, so `repo_path` is the
    // directory of the repository whose access is checked.
    let in_place = match rg_core::repo::service::keep_storage_for_upload(
        &state.db,
        &state.repo_root,
        repo_model.id,
    )
    .await
    {
        Ok(place) => place.lock,
        Err(error) => {
            let actor_id = credential.as_ref().map(|credential| credential.user_id);
            return refused_storage(&error, actor_id);
        }
    };
    let (credential, repo_model) = match authorize_staged_git_request(
        &state,
        &headers,
        &owner,
        &repo,
        repo_model.id,
        credential.as_ref(),
        true,
    )
    .await
    {
        Ok(current) => current,
        Err(response) => return response,
    };
    // Not before: a rename moves the directory first and says so in the row last.
    if let Err(e) = crate::error::ensure_repository_storage(&repo_path) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            [(
                header::CONTENT_TYPE,
                "application/x-git-receive-pack-result",
            )],
            Body::from(git_failure_body("open repository", &e)),
        )
            .into_response();
    }

    let actor_id = credential.as_ref().map(|credential| credential.user_id);
    // Whether an agent run's token is pushing (ADR-0001 D4): its push starts
    // no pipeline of its own. Read off the credential this request resolved,
    // not the task-local context, which the post-push task does not see.
    let push_origin = rg_core::push_hooks::PushOrigin {
        agent_run_attempt_id: credential
            .as_ref()
            .and_then(|credential| credential.grant.as_ref())
            .and_then(|grant| grant.agent_run_attempt_id()),
        merge: None,
    };
    let push_policy =
        match current_git_push_policy(&state, repo_model.id, credential.as_ref()).await {
            Ok(policy) => policy,
            Err(response) => return response,
        };
    // Goes into the operation below and is given back when it ends, which is
    // when the `git` children of the push are gone.
    let session = match acquire_git_session(state.git_sessions, actor_id, &headers, "receive-pack")
    {
        Ok(permit) => permit,
        Err(saturated) => return git_busy_response(&saturated),
    };

    // One operation from the first Git process to the hook hand-off. The refs
    // are published on a thread nothing can cancel, so a client that hangs up
    // while they are being written used to leave moved branches behind and no
    // one to run their hooks — and its retry is told `Everything up-to-date`
    // (F77). The staged body, the session place and the timer go in with the
    // work: a push whose client left still occupies them until it is done.
    let operation_state = state.clone();
    let finished = state
        .tracked_ref_operation(async move {
            let state = operation_state;
            let _held = (session, op_timer);
            let StagedGitBody { bytes, kept: _kept } = staged;

            let (buf_reader, mut buf_writer) = tokio::io::duplex(64 * 1024);
            // Spawn concurrent reader to prevent duplex deadlock when response > 64KB
            let reader_task = spawn_git_response_reader(buf_reader);

            // Created out here on purpose: `with_git_timeout` bounds the *whole* push
            // handler, and an elapsed budget drops that future rather than letting it
            // report anything — so a sink living inside it would be dropped along with
            // the ref updates it holds. See [`AppliedRefUpdates`].
            let applied = rg_git::protocol::receive_pack::AppliedRefUpdates::new();

            let received = match with_git_timeout(
                state.git_stream_timeout_secs,
                in_place.scope_with_steps(
                    rg_git::protocol::receive_pack::handle_receive_pack_http_with_rejections(
                        &repo_path,
                        bytes,
                        &mut buf_writer,
                        push_policy,
                        &applied,
                    ),
                ),
            )
            .await
            {
                Ok(Ok(outcome)) => Ok(outcome),
                Ok(Err(error)) => Err(ReceivePackFailure::Handler(error)),
                Err(_elapsed) => Err(ReceivePackFailure::TimedOut),
            };

            match received {
                // The push has landed — the pack is indexed and the refs are written.
                // What is left is the client's report-status, and whether that reaches
                // it decides the status code, *not* whether the hooks run.
                Ok(outcome) => {
                    drop(in_place);
                    let (ref_updates, response) =
                        finish_landed_receive_pack(outcome, buf_writer, reader_task).await;
                    record_token_push_denials(
                        credential.as_ref(),
                        &headers,
                        &owner,
                        &repo,
                        repo_model.id,
                        &ref_updates,
                    )
                    .await;

                    // ── Post-push hooks: trigger CI + Webhook ───────────────
                    //
                    // Shared with every other path that moves a ref (SSH's
                    // `receive-pack`, the web editor's `POST /contents/*`) through
                    // `AppState::spawn_post_push_hooks`, which owns the detach: the
                    // work is tracked by `delivery_tracker()`, not a bare
                    // `tokio::spawn`, so the shutdown drain in `rg_http::run` awaits it
                    // instead of a SIGTERM severing the pipeline / webhook / PR
                    // head-SHA refresh the client was already told it got.
                    //
                    // Unconditional on the response above by design: a push whose
                    // report-status died on the wire still moved the branch, and a
                    // retry would only be told `Everything up-to-date`.
                    state.spawn_post_push_hooks(
                        repo_model.id,
                        actor_id,
                        push_origin,
                        ref_updates,
                    );

                    Ok(response.into_response())
                }
                // No outcome came back — but "no outcome" does not mean "nothing
                // happened". A wall-clock budget that elapses after `update_ref` drops
                // the handler mid-report-status, leaving a branch that has moved and a
                // client that will be told nothing landed; its retry carries no objects
                // and is answered `Everything up-to-date`, so this is the only chance
                // the pipeline, the `push` webhook, the watch fan-out and the open-PR
                // head-SHA refresh get (card_ca431156e7df). The sink outlived the drop
                // and knows what actually landed.
                Err(failure) => {
                    // Neither arm will read the drained response, so the duplex goes and
                    // the collector is cancelled for both — the timeout arm always did
                    // this, and the handler-error arm was only relying on the writer's
                    // scope end to reach the same place.
                    drop(buf_writer);
                    reader_task.abort();
                    if matches!(failure, ReceivePackFailure::TimedOut) {
                        tracing::warn!(
                            %owner, %repo, timeout_secs = state.git_stream_timeout_secs,
                            "git receive-pack exceeded wall-clock timeout — killed git, returning 504"
                        );
                    }

                    // The refs may be on their way right now: that step is not
                    // cancelled with the handler (card_bad1d1a2ca97).
                    applied.settled().await;
                    drop(in_place);
                    let (landed, response) = split_failed_receive_pack(failure, &applied);
                    if let Some(ref_updates) = landed {
                        tracing::warn!(
                            %owner, %repo, refs = ref_updates.len(),
                            "git receive-pack came back empty-handed after its refs landed — running the post-push hooks anyway"
                        );
                        // What the same push was refused is as settled as what
                        // landed, and the client was told of neither
                        // (card_ed95e4c333e3).
                        record_token_push_denials(
                            credential.as_ref(),
                            &headers,
                            &owner,
                            &repo,
                            repo_model.id,
                            &ref_updates,
                        )
                        .await;
                        state.spawn_post_push_hooks(
                            repo_model.id,
                            actor_id,
                            push_origin,
                            ref_updates,
                        );
                    }

                    Ok(response.into_response())
                }
            }
        })
        .await;
    match finished {
        Ok(response) => response,
        // The operation itself always answers; this is its task dying.
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            [(header::CONTENT_TYPE, "text/plain")],
            Body::from(git_failure_body("receive-pack", &error)),
        )
            .into_response(),
    }
}

/// Journal each ref a token's narrowing refused, as `agent.scope_denied` — one
/// row per refused ref: a protected branch (card_270b42fd0297), or a ref
/// outside the token's write scope (ADR-0001 D3). A ref refused only because
/// another in the same push was out of scope gets no row of its own.
///
/// The refusal itself happens inside `receive-pack`, which answers the client
/// with an `ng` line and knows nothing of tokens. The REST and MCP doors write
/// this row where they refuse; without it, the push — the most direct attempt
/// on a protected branch an agent can make — was the one refusal its owner
/// could not see in the audit log.
async fn record_token_push_denials(
    credential: Option<&GitCredential>,
    headers: &axum::http::HeaderMap,
    owner: &str,
    repo: &str,
    repo_id: i64,
    ref_updates: &[rg_git::protocol::receive_pack::RefUpdate],
) {
    let Some(grant) = credential.and_then(|credential| credential.grant.as_ref()) else {
        return;
    };
    for update in ref_updates {
        if let Some(refname) = rg_git::protocol::receive_pack::write_scope_refused_ref(update) {
            grant
                .record_denial(
                    headers,
                    serde_json::json!({
                        "reason": "write_ref_prefix",
                        "transport": "git",
                        "repository": format!("{owner}/{repo}"),
                        "repo_id": repo_id,
                        "ref": refname,
                        "deletes": update.new_sha.bytes().all(|byte| byte == b'0'),
                        "write_ref_prefix": grant.write_ref_prefix(),
                    }),
                )
                .await;
            continue;
        }
        if let Some(refname) = rg_core::branch_protection::push_rules::held_head_refused(update) {
            grant
                .record_denial(
                    headers,
                    serde_json::json!({
                        "reason": "pull_request_head",
                        "transport": "git",
                        "repository": format!("{owner}/{repo}"),
                        "repo_id": repo_id,
                        "ref": refname,
                        "deletes": update.new_sha.bytes().all(|byte| byte == b'0'),
                        "write_ref_prefix": grant.write_ref_prefix(),
                    }),
                )
                .await;
            continue;
        }
        let Some(rule) = rg_core::branch_protection::push_rules::token_narrowing_refusal(update)
        else {
            continue;
        };
        grant
            .record_denial(
                headers,
                serde_json::json!({
                    "reason": "protected_branch",
                    "transport": "git",
                    "repository": format!("{owner}/{repo}"),
                    "repo_id": repo_id,
                    "branch": update
                        .refname
                        .strip_prefix("refs/heads/")
                        .unwrap_or(&update.refname),
                    "rule": rule,
                }),
            )
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::{
        build_info_refs, collect_receive_pack_response, finish_landed_receive_pack,
        git_failure_body, spawn_git_response_reader, split_failed_receive_pack, with_git_timeout,
        ReceivePackFailure,
    };
    use axum::body::{Body, Bytes};
    use axum::http::StatusCode;
    use futures::StreamExt as _;
    use http_body_util::BodyExt;
    use rg_git::protocol::receive_pack::{AppliedRefUpdates, ReceivePackOutcome, RefUpdate};
    use rg_git::protocol::KeptInPlace;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[allow(dead_code)]
    mod rust_source {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/support/rust_source.rs"
        ));
    }
    // NOTE: a second `use axum::http::StatusCode` further down in this module
    // (pre-existing) was removed in favor of this single top-level import.

    #[test]
    fn legacy_info_refs_keeps_the_protocol_null_head_for_an_unborn_repository() {
        let dir = tempfile::tempdir().unwrap();
        let repo_path = dir.path().join("unborn.git");
        gix::init_bare(&repo_path).unwrap();

        let advertisement = build_info_refs(&repo_path, "git-upload-pack").unwrap();

        assert!(advertisement.contains("0000000000000000000000000000000000000000 HEAD\0"));
    }

    #[test]
    fn legacy_info_refs_rejects_an_unreadable_ref_instead_of_omitting_it() {
        let dir = tempfile::tempdir().unwrap();
        let repo_path = dir.path().join("broken-ref.git");
        gix::init_bare(&repo_path).unwrap();
        std::fs::create_dir_all(repo_path.join("refs/heads")).unwrap();
        std::fs::write(repo_path.join("refs/heads/broken"), "not-an-object-id\n").unwrap();

        let error = build_info_refs(&repo_path, "git-upload-pack").unwrap_err();

        assert!(
            format!("{error:#}").contains("failed to read a reference"),
            "{error:#}"
        );
    }

    #[derive(Clone, Default)]
    struct CapturedLogs(Arc<Mutex<Vec<u8>>>);

    impl CapturedLogs {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().expect("log lock").clone()).expect("logs are UTF-8")
        }
    }

    impl std::io::Write for CapturedLogs {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("log lock").extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl tracing_subscriber::fmt::MakeWriter<'_> for CapturedLogs {
        type Writer = CapturedLogs;

        fn make_writer(&self) -> Self::Writer {
            self.clone()
        }
    }

    async fn stage(
        body: Body,
        coding: super::RequestCoding,
        repo_root: &std::path::Path,
        max_bytes: usize,
        idle_secs: u64,
    ) -> Result<super::StagedGitBody, super::NotStaged> {
        let staging = super::Staging {
            repo_root,
            room: &rg_core::git_sessions::GitSessionLimiter::new(1, 1),
            source: None,
            max_bytes,
            idle_secs,
            is_ready: false,
        };
        super::stage_git_body(body, coding, staging).await
    }

    /// The status a request that was not kept is answered with.
    fn refused(staged: Result<super::StagedGitBody, super::NotStaged>) -> StatusCode {
        match staged {
            Err(super::NotStaged::Refused(status, _)) => status,
            Err(other) => panic!("{other:?}"),
            Ok(_) => panic!("the request was kept"),
        }
    }

    /// One that has a place is held to a rate, though it is never idle; a small one is not.
    #[tokio::test(start_paused = true)]
    async fn a_large_body_may_not_trickle_in() {
        let root = tempfile::tempdir().unwrap();
        for (first, arrives) in [(1, true), (100 * 1024, false)] {
            let body = Body::from_stream(futures::stream::unfold(0, move |i| async move {
                if i == 300 {
                    return None;
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
                let size = if i == 0 { first } else { 1 };
                Some((Ok::<_, std::io::Error>(Bytes::from(vec![0; size])), i + 1))
            }));
            let started = tokio::time::Instant::now();
            let coding = super::RequestCoding::Identity;
            let staged = stage(body, coding, root.path(), 1 << 20, 10).await;
            assert_eq!(staged.is_ok(), arrives, "{first}");
            if !arrives {
                assert_eq!(refused(staged), StatusCode::GATEWAY_TIMEOUT);
                // The place came with the first second, and one silence of ten is allowed.
                assert_eq!(started.elapsed().as_secs(), 1 + 60 + 10);
                let area = rg_core::staging::StagingArea::GitRequests.path_in(root.path());
                assert_eq!(std::fs::read_dir(area).unwrap().count(), 0);
            }
        }
    }

    /// What git sends of a push that it packs as it goes: the commands, and the pack
    /// after `silences`, `at` which of its pieces they begin.
    fn packed_as_it_goes(silences: &'static [(usize, u64)]) -> Body {
        Body::from_stream(futures::stream::unfold(0, move |piece| async move {
            if piece == 20 {
                return None;
            }
            if let Some((_, secs)) = silences.iter().find(|(at, _)| *at == piece) {
                tokio::time::sleep(Duration::from_secs(*secs)).await;
            }
            // For the reader to wait for each.
            tokio::time::sleep(Duration::from_millis(1)).await;
            let size = if piece == 0 { 150 } else { 8 * 1024 };
            Some((
                Ok::<_, std::io::Error>(Bytes::from(vec![0; size])),
                piece + 1,
            ))
        }))
    }

    /// The rate is asked of what comes from when there is a place for it. Before that
    /// git may be packing for as long as it may be idle, and within the pack it may be
    /// silent as long again.
    #[tokio::test(start_paused = true)]
    async fn a_push_may_be_packed_for_as_long_as_it_may_be_idle() {
        let root = tempfile::tempdir().unwrap();
        for (idle_secs, silences) in [
            // Before the pack, by one long silence and by several.
            (0, &[(1, 70)][..]),
            (120, &[(1, 119)]),
            (30, &[(1, 25), (2, 25), (3, 25)]),
            // Within it.
            (120, &[(1, 119), (15, 119)]),
            (0, &[(15, 30 * 60)]),
        ] {
            let body = packed_as_it_goes(silences);
            let coding = super::RequestCoding::Identity;
            let staged = stage(body, coding, root.path(), 1 << 20, idle_secs).await;
            let staged = staged.unwrap_or_else(|not| panic!("{idle_secs} {silences:?}: {not:?}"));
            assert!(staged.kept.is_some());
        }
        let body = packed_as_it_goes(&[(15, 121)]);
        let coding = super::RequestCoding::Identity;
        let staged = stage(body, coding, root.path(), 1 << 20, 120).await;
        assert_eq!(refused(staged), StatusCode::GATEWAY_TIMEOUT);
    }

    /// A request to fetch is all there before its client sends it, so a small one may
    /// not trickle in either.
    #[tokio::test(start_paused = true)]
    async fn a_small_request_to_fetch_has_an_end() {
        let root = tempfile::tempdir().unwrap();
        let staging = super::Staging {
            repo_root: root.path(),
            room: &rg_core::git_sessions::GitSessionLimiter::new(1, 1),
            source: None,
            max_bytes: 1 << 20,
            idle_secs: 30,
            is_ready: true,
        };
        let body = Body::from_stream(futures::stream::repeat(()).then(|()| async {
            tokio::time::sleep(Duration::from_secs(25)).await;
            Ok::<_, std::io::Error>(Bytes::from_static(b"0"))
        }));
        let started = tokio::time::Instant::now();
        let coding = super::RequestCoding::Identity;
        let staged = super::stage_git_body(body, coding, staging).await;
        assert_eq!(refused(staged), StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(started.elapsed().as_secs(), 60);
    }

    /// The log has the path that failed; the client does not.
    #[tokio::test]
    async fn a_failure_to_keep_a_body_names_no_path() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join(".tmp"), "in the way").unwrap();
        let body = Body::from(vec![0; 100 * 1024]);
        let coding = super::RequestCoding::Identity;
        let failed = stage(body, coding, root.path(), 1 << 20, 0).await;
        let Err(failed) = failed else {
            panic!("there is no directory for it")
        };
        let response = failed.answer(true).await;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let said = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(said, "internal server error");
    }

    /// A body that says it is large, and never comes.
    struct Announced;

    impl http_body::Body for Announced {
        type Data = Bytes;
        type Error = std::io::Error;

        fn poll_frame(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context,
        ) -> std::task::Poll<Option<Result<http_body::Frame<Bytes>, Self::Error>>> {
            std::task::Poll::Pending
        }

        fn size_hint(&self) -> http_body::SizeHint {
            http_body::SizeHint::with_exact(100 * 1024)
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_body_that_says_it_is_large_needs_its_place_before_it_comes() {
        let root = tempfile::tempdir().unwrap();
        let room = rg_core::git_sessions::GitSessionLimiter::new(1, 1);
        let _taken = room.try_acquire(None).unwrap();
        let staging = super::Staging {
            repo_root: root.path(),
            room: &room,
            source: None,
            max_bytes: 1 << 20,
            idle_secs: 30,
            is_ready: false,
        };
        let coding = super::RequestCoding::Identity;
        let staged = super::stage_git_body(Body::new(Announced), coding, staging).await;
        assert!(matches!(staged, Err(super::NotStaged::NoPlace(_))));
    }

    /// The rest of a request that found the disk full is read and not kept.
    #[tokio::test]
    async fn a_body_that_finds_the_disk_full_is_read_to_its_end() {
        use std::io::ErrorKind::{PermissionDenied, QuotaExceeded, StorageFull};

        let root = tempfile::tempdir().unwrap();
        let area = rg_core::staging::StagingArea::GitRequests.path_in(root.path());
        let staging = super::Staging {
            repo_root: root.path(),
            room: &rg_core::git_sessions::GitSessionLimiter::new(1, 1),
            source: None,
            max_bytes: 1 << 20,
            idle_secs: 0,
            is_ready: false,
        };
        for (kind, is_full) in [
            (StorageFull, true),
            (QuotaExceeded, true),
            (PermissionDenied, false),
        ] {
            let mut arriving = super::Arriving::begin(&staging);
            arriving.append(&[7; 100 * 1024]).await.unwrap();
            assert_eq!(std::fs::read_dir(&area).unwrap().count(), 1);
            let error = std::io::Error::from(kind);
            let failed = super::NotStaged::failed(&area, &error);
            let told = arriving.file_failed(&error, failed);
            assert_eq!(told.is_ok(), is_full, "{kind}");
            if is_full {
                assert!(staging.room.try_acquire(None).is_ok(), "nothing is kept");
                arriving.append(&[8; 100 * 1024]).await.unwrap();
                assert_eq!(std::fs::read_dir(&area).unwrap().count(), 0);
                match arriving.all().await {
                    Err(super::NotStaged::NoRoom(begun)) => assert_eq!(begun, [7; 64 * 1024]),
                    _ => panic!("{kind}: there was room"),
                }
            }
        }
    }

    #[tokio::test]
    async fn a_full_disk_is_told_in_the_report_of_a_push() {
        let zero = "0".repeat(40);
        let line = format!("{zero} {zero} refs/heads/gone\0report-status\n");
        let begun = format!("{:04x}{line}0000PACK", line.len() + 4).into_bytes();
        for (is_push, begun, status) in [
            (true, begun.clone(), StatusCode::OK),
            (true, begun[..40].to_vec(), StatusCode::INSUFFICIENT_STORAGE),
            (false, begun, StatusCode::INSUFFICIENT_STORAGE),
        ] {
            let response = super::NotStaged::NoRoom(begun).answer(is_push).await;
            assert_eq!(response.status(), status);
            let said = response.into_body().collect().await.unwrap().to_bytes();
            let said = String::from_utf8(said.to_vec()).unwrap();
            assert!(said.contains("the server has no space left"), "{said}");
            assert_eq!(
                said.contains("ng refs/heads/gone"),
                status == StatusCode::OK
            );
        }
    }

    /// A slow-drip request body (a chunk, then a long stall) trips the idle
    /// buffer at ~the idle window and returns 504 — not after the whole stall.
    #[tokio::test(start_paused = true)]
    async fn stage_git_body_trips_on_idle_drip() {
        // Chunk 0 arrives immediately; chunk 1 is 10s away (>> 1s idle).
        let body = Body::from_stream(futures::stream::unfold(0u8, |i| async move {
            match i {
                0 => Some((Ok::<_, std::io::Error>(Bytes::from_static(b"AAAA")), 1)),
                1 => {
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    Some((Ok(Bytes::from_static(b"BBBB")), 2))
                }
                _ => None,
            }
        }));

        let root = tempfile::tempdir().unwrap();
        let staged = stage(body, super::RequestCoding::Identity, root.path(), 1024, 1).await;
        assert_eq!(refused(staged), StatusCode::GATEWAY_TIMEOUT);
    }

    /// The listener watches the same body, and may be the one to notice.
    #[tokio::test]
    async fn a_stall_the_listener_noticed_is_a_504_as_well() {
        let stalled = Body::from_stream(futures::stream::iter([Err::<Bytes, _>(
            std::io::Error::new(std::io::ErrorKind::TimedOut, "idle for too long"),
        )]));
        let body = Body::new(http_body_util::Limited::new(stalled, 1024));
        let root = tempfile::tempdir().unwrap();
        let staged = stage(body, super::RequestCoding::Identity, root.path(), 1024, 0).await;
        assert_eq!(refused(staged), StatusCode::GATEWAY_TIMEOUT);
    }

    /// Continuous-but-slow chunks (each gap under the idle window) buffer fully:
    /// a legit slow-link push must not false-trip.
    #[tokio::test(start_paused = true)]
    async fn stage_git_body_allows_continuous_slow_traffic() {
        let body = Body::from_stream(futures::stream::unfold(0u8, |i| async move {
            if i >= 5 {
                return None;
            }
            // 300ms between chunks, under the 1s idle window every time.
            tokio::time::sleep(Duration::from_millis(300)).await;
            Some((Ok::<_, std::io::Error>(Bytes::from_static(b"pack")), i + 1))
        }));

        let root = tempfile::tempdir().unwrap();
        let mut staged = stage(body, super::RequestCoding::Identity, root.path(), 1024, 1)
            .await
            .expect("continuous traffic must not trip");
        let mut bytes = Vec::new();
        staged.bytes.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(bytes, b"packpackpackpackpack");
    }

    /// `idle_secs == 0` disables the idle bound: even a long stall is tolerated.
    #[tokio::test(start_paused = true)]
    async fn stage_git_body_disabled_never_trips() {
        let body = Body::from_stream(futures::stream::unfold(0u8, |i| async move {
            match i {
                0 => {
                    tokio::time::sleep(Duration::from_secs(3600)).await;
                    Some((Ok::<_, std::io::Error>(Bytes::from_static(b"late")), 1))
                }
                _ => None,
            }
        }));

        let root = tempfile::tempdir().unwrap();
        let mut staged = stage(body, super::RequestCoding::Identity, root.path(), 1024, 0)
            .await
            .expect("disabled window must not trip");
        let mut bytes = Vec::new();
        staged.bytes.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(bytes, b"late");
    }

    #[tokio::test]
    async fn stage_git_body_rejects_overflow_and_removes_the_spool() {
        let root = tempfile::tempdir().unwrap();
        let staging_dir = root.path().join(".tmp/git-requests");
        let body = Body::from_stream(futures::stream::iter([
            Ok::<_, std::io::Error>(Bytes::from(vec![0; 100 * 1024])),
            Ok::<_, std::io::Error>(Bytes::from_static(b"1")),
        ]));

        let coding = super::RequestCoding::Identity;
        let staged = stage(body, coding, root.path(), 100 * 1024, 0).await;

        assert_eq!(refused(staged), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(std::fs::read_dir(staging_dir).unwrap().count(), 0);
    }

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        use std::io::Write as _;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    /// Stock git gzips every upload-pack request over 1 KiB; the staged file
    /// must hold what git wrote, not what went over the wire.
    #[tokio::test]
    async fn stage_git_body_decodes_a_gzip_request() {
        let request: Vec<u8> = (0..200)
            .flat_map(|n| format!("0032have {n:040}\n").into_bytes())
            .collect();
        let compressed = gzip(&request);
        // Split mid-stream, the way the transport may deliver it.
        let (head, tail) = compressed.split_at(compressed.len() / 2);
        let body = Body::from_stream(futures::stream::iter([
            Ok::<_, std::io::Error>(Bytes::copy_from_slice(head)),
            Ok::<_, std::io::Error>(Bytes::copy_from_slice(tail)),
        ]));
        let root = tempfile::tempdir().unwrap();
        let mut staged = stage(body, super::RequestCoding::Gzip, root.path(), 1 << 20, 0)
            .await
            .expect("a gzip request is staged decoded");
        let mut bytes = Vec::new();
        staged.bytes.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(bytes, request);
    }

    /// The ceiling is on the decoded size: a few KiB of gzip that expands past
    /// it is refused, however small it was on the wire.
    #[tokio::test]
    async fn stage_git_body_holds_a_gzip_bomb_to_the_decoded_ceiling() {
        let bomb = gzip(&vec![0u8; 8 << 20]);
        assert!(
            bomb.len() < 64 << 10,
            "the fixture must be small on the wire"
        );
        let root = tempfile::tempdir().unwrap();
        let staged = stage(
            Body::from(bomb),
            super::RequestCoding::Gzip,
            root.path(),
            1 << 20,
            0,
        )
        .await;
        assert_eq!(refused(staged), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn stage_git_body_refuses_a_body_that_is_not_gzip() {
        let root = tempfile::tempdir().unwrap();
        let mut truncated = gzip(b"0009done\n0000");
        truncated.truncate(truncated.len() - 6);
        for body in [b"0009done\n".to_vec(), truncated] {
            let staged = stage(
                Body::from(body),
                super::RequestCoding::Gzip,
                root.path(),
                1 << 20,
                0,
            )
            .await;
            assert_eq!(refused(staged), StatusCode::BAD_REQUEST);
        }
    }

    #[test]
    fn request_coding_accepts_gzip_and_refuses_what_it_cannot_decode() {
        let with = |value: &str| {
            let mut headers = axum::http::HeaderMap::new();
            headers.insert(axum::http::header::CONTENT_ENCODING, value.parse().unwrap());
            super::request_coding(&headers)
        };
        assert_eq!(
            super::request_coding(&axum::http::HeaderMap::new()),
            Ok(super::RequestCoding::Identity)
        );
        assert_eq!(with("gzip"), Ok(super::RequestCoding::Gzip));
        assert_eq!(with(" GZIP "), Ok(super::RequestCoding::Gzip));
        assert_eq!(with("identity"), Ok(super::RequestCoding::Identity));
        assert_eq!(
            with("br").map_err(|(status, _)| status),
            Err(StatusCode::UNSUPPORTED_MEDIA_TYPE)
        );
    }

    #[test]
    fn git_http_authenticates_before_staging_request_bytes() {
        let source = include_str!("git_http.rs");
        assert_eq!(
            rust_source::production_call_sites(source, &["stage_git_body"]).len(),
            2,
            "a new staging entrance needs its own post-body authorization contract"
        );

        for function in ["handle_git_upload_pack", "handle_git_receive_pack"] {
            let calls = rust_source::production_function_call_sites(
                source,
                function,
                &[
                    "check_git_access",
                    "stage_git_body",
                    "authorize_staged_git_request",
                    "acquire_git_session",
                    "current_git_push_policy",
                ],
            );
            let auth = calls
                .iter()
                .find(|call| {
                    rust_source::source_line(source, call.line).contains("check_git_access")
                })
                .unwrap_or_else(|| panic!("{function} no longer calls check_git_access"));
            let staging = calls
                .iter()
                .find(|call| rust_source::source_line(source, call.line).contains("stage_git_body"))
                .unwrap_or_else(|| panic!("{function} no longer stages its request body"));

            let recheck = calls
                .iter()
                .find(|call| {
                    rust_source::source_line(source, call.line)
                        .contains("authorize_staged_git_request")
                })
                .expect("staged authority recheck");
            let acquire = calls
                .iter()
                .find(|call| {
                    rust_source::source_line(source, call.line).contains("acquire_git_session")
                })
                .expect("Git session admission");
            assert!(
                staging.open_paren < recheck.open_paren && recheck.open_paren < acquire.open_paren,
                "{function} must reauthorize after staging and before Git work"
            );
            if function == "handle_git_receive_pack" {
                assert!(
                    calls
                        .iter()
                        .any(|call| rust_source::source_line(source, call.line)
                            .contains("current_git_push_policy")
                            && recheck.open_paren < call.open_paren
                            && call.open_paren < acquire.open_paren),
                    "push policy must be reloaded with current authority"
                );
            }
            assert!(
                auth.open_paren < staging.open_paren,
                "{function} consumes attacker-owned request bytes before repository access is \
                 decided"
            );
        }
    }

    #[tokio::test]
    async fn with_git_timeout_elapses_on_slow_future() {
        // A streaming handler slower than the wall-clock bound must elapse so
        // the caller can kill git + return 504.
        let res = with_git_timeout(1, async {
            tokio::time::sleep(Duration::from_secs(30)).await;
            42
        })
        .await;
        assert!(res.is_err(), "slow future should elapse");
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

    /// The post-push hooks must stay on the *tracked* spawn path.
    ///
    /// The live-push drain test (`push_hook_drain_tests`) asserts the effect,
    /// but it cannot fail reliably: an untracked task usually still finishes
    /// before the assertion reads the row, so the regression it guards is
    /// timing-dependent by nature. This one is not — the drain in
    /// `rg_http::run` can only await what the tracker owns, so a bare
    /// `tokio::spawn` here is the bug regardless of how the race lands.
    #[test]
    fn post_push_hooks_are_detached_through_the_delivery_tracker() {
        fn one_call(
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

        // Two paths through the push handler owe the hooks, and the guard
        // holds both: the run that came back with its outcome (whatever became
        // of the report-status), and the run that came back with nothing at all
        // because the wall-clock budget dropped the handler after `update_ref`
        // (card_ca431156e7df). A handoff that goes missing from either one
        // silently costs a landed push its pipeline, webhook and PR refresh.
        fn receive_pack_handoffs(source: &str) -> Result<Vec<rust_source::CallSite>, String> {
            let calls = rust_source::production_function_call_sites(
                source,
                "handle_git_receive_pack",
                &["state.spawn_post_push_hooks"],
            );
            if calls.len() != 2 {
                return Err(format!(
                    "expected both `state.spawn_post_push_hooks` handoffs in production \
                     `handle_git_receive_pack` (landed-with-outcome and landed-without-one), found {}",
                    calls.len()
                ));
            }
            Ok(calls)
        }

        fn contract(git_http_source: &str, app_source: &str) -> Result<(), String> {
            receive_pack_handoffs(git_http_source)?;

            let spawn = one_call(
                app_source,
                "spawn_post_push_hooks",
                "self.delivery_tracker.spawn",
            )?;
            // `run_with_origin`: the hand-off carries whether an agent run made
            // the moves (ADR-0001 D4).
            let run = one_call(app_source, "spawn_post_push_hooks", "run_with_origin")?;
            if !rust_source::call_site_contains(app_source, spawn, run) {
                return Err(format!(
                    "post-push run at lib.rs:{} is outside the tracked spawn at lib.rs:{}",
                    run.line, spawn.line
                ));
            }

            let shared_tracker_calls = rust_source::production_function_call_sites(
                app_source,
                "run_with_listener",
                &["rg_core::task_tracker::delivery_tracker"],
            );
            let app_state_initializers: Vec<_> = shared_tracker_calls
                .into_iter()
                .filter(|call| {
                    rust_source::source_line(app_source, call.line).contains("delivery_tracker:")
                })
                .collect();
            let [shared_tracker] = app_state_initializers.as_slice() else {
                return Err(format!(
                    "expected one shared tracker initializer for AppState, found {}",
                    app_state_initializers.len()
                ));
            };
            let tracker_line = rust_source::source_line(app_source, shared_tracker.line);
            if !tracker_line.contains("delivery_tracker:") {
                return Err(format!(
                    "shared tracker call at lib.rs:{} does not initialize AppState::delivery_tracker: `{}`",
                    shared_tracker.line,
                    tracker_line.trim()
                ));
            }
            Ok(())
        }

        fn without_call(source: &str, function: &str, name: &str) -> String {
            let call = one_call(source, function, name).expect("mutation target must exist");
            without_call_site(source, call, name)
        }

        /// Every one-handoff-short mutation of the handler, paired with the
        /// line it silenced. A free function so the guard reads the file
        /// through `receive_pack_handoffs` and never hands raw `.rs` bytes
        /// around itself — the same shape `without_call` already has.
        fn without_each_handoff(source: &str) -> Vec<(usize, String)> {
            receive_pack_handoffs(source)
                .expect("mutation targets must exist")
                .into_iter()
                .map(|handoff| {
                    (
                        handoff.line,
                        without_call_site(source, handoff, "state.spawn_post_push_hooks"),
                    )
                })
                .collect()
        }

        fn without_call_site(source: &str, call: rust_source::CallSite, name: &str) -> String {
            let name_at = source[..call.open_paren]
                .rfind(name)
                .expect("call name must precede its opening parenthesis");
            let mut mutated = source.to_owned();
            mutated.replace_range(name_at..name_at + name.len(), &" ".repeat(name.len()));
            mutated
        }

        let git_http_source = include_str!("git_http.rs");
        let app_source = include_str!("lib.rs");
        contract(git_http_source, app_source).unwrap_or_else(|error| panic!("{error}"));

        for (line, without_handoff) in without_each_handoff(git_http_source) {
            assert!(
                contract(&without_handoff, app_source).is_err(),
                "removing the receive-pack handoff at git_http.rs:{line} must fail this guard"
            );
        }

        for (function, name) in [
            ("spawn_post_push_hooks", "self.delivery_tracker.spawn"),
            ("spawn_post_push_hooks", "run_with_origin"),
        ] {
            let mutated = without_call(app_source, function, name);
            assert!(
                contract(git_http_source, &mutated).is_err(),
                "removing `{name}` from production `{function}` must fail this guard"
            );
        }

        let tracker_name = "rg_core::task_tracker::delivery_tracker";
        let tracker_call = rust_source::production_function_call_sites(
            app_source,
            "run_with_listener",
            &[tracker_name],
        )
        .into_iter()
        .find(|call| rust_source::source_line(app_source, call.line).contains("delivery_tracker:"))
        .expect("AppState shared tracker initializer must exist");
        let without_shared_tracker = without_call_site(app_source, tracker_call, tracker_name);
        assert!(
            contract(git_http_source, &without_shared_tracker).is_err(),
            "removing the AppState shared tracker initializer must fail this guard"
        );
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

    /// The core anti-zombie guarantee: the subprocess lives *inside* the future,
    /// so when `with_git_timeout` drops that future on elapse, `kill_on_drop`
    /// reaps it — it must not keep running. Emulated here with a long `sleep`
    /// child (the git handlers spawn their child the same `kill_on_drop` way).
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn with_git_timeout_kills_child_on_elapse() {
        use tokio::process::Command;

        let holder = std::sync::Arc::new(std::sync::Mutex::new(None));
        let captured = holder.clone();
        let res = with_git_timeout(1, async move {
            let mut child = Command::new("sleep")
                .arg("60")
                .kill_on_drop(true)
                .spawn()
                .expect("spawn sleep child");
            *captured.lock().unwrap() = child.id();
            drop(child.wait().await); // hang until the future is dropped
        })
        .await;
        assert!(res.is_err(), "the hanging future should elapse");

        let pid = holder.lock().unwrap().expect("child pid captured");
        // Poll for the kill + reap to land. The loop exits the moment it does,
        // so a generous ceiling costs nothing when the code is correct and only
        // buys tolerance for a loaded machine — the same wall-clock-as-assertion
        // trap as card_2b890485c8d8. ~30s.
        let mut killed = false;
        for _ in 0..300 {
            match proc_state(pid) {
                None | Some('Z') => {
                    killed = true;
                    break;
                }
                _ => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        }
        assert!(
            killed,
            "sleep child (pid {pid}) must be killed on timeout, not left running"
        );
    }

    // --- card_8f1b9713fd2e: git smart-HTTP DB-outage classification ---------
    //
    // The git handlers can't route DB errors through `AppError` (that would
    // swap in JSON and break the `application/x-git-*-result` content-type the
    // client parses), so `git_db_status` classifies only the *status*. These
    // assert a connection-level outage → 503 while genuine bugs / non-DB errors
    // stay 500 — the same split `error.rs` guarantees for the JSON API, proven
    // here directly on the git predicate.
    use super::git_db_status;
    use sea_orm::{ConnAcquireErr, DbErr, RuntimeErr};

    #[test]
    fn git_failure_logs_the_full_cause_and_returns_only_the_safe_body() {
        let logs = CapturedLogs::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(logs.clone())
            .with_max_level(tracing::Level::ERROR)
            .with_ansi(false)
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        let error =
            anyhow::Error::from(DbErr::Conn(RuntimeErr::Internal("connection reset".into())))
                .context("lookup personal access token");

        let body = git_failure_body("resolve git credential", &error);

        assert_eq!(body, "database temporarily unavailable");
        let rendered = logs.text();
        assert!(rendered.contains("resolve git credential"), "{rendered}");
        assert!(
            rendered.contains("lookup personal access token"),
            "{rendered}"
        );
        assert!(rendered.contains("connection reset"), "{rendered}");
    }

    #[test]
    fn git_db_status_connection_outage_is_503() {
        let e = anyhow::Error::from(DbErr::Conn(RuntimeErr::Internal("connection reset".into())));
        assert_eq!(git_db_status(&e), StatusCode::SERVICE_UNAVAILABLE);
        let e = anyhow::Error::from(DbErr::ConnectionAcquire(ConnAcquireErr::ConnectionClosed));
        assert_eq!(git_db_status(&e), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[test]
    fn git_db_status_sees_outage_through_context() {
        // `rg_db::ops::protected_branch_ops::list_by_repo` (and the repo lookup)
        // return `anyhow::Result`, wrapping the `DbErr` via `.context()`. The
        // downcast must see through that layer, or the push path would 500.
        let e = anyhow::Error::from(DbErr::ConnectionAcquire(ConnAcquireErr::ConnectionClosed))
            .context("db: list protected branches by repo");
        assert_eq!(git_db_status(&e), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[test]
    fn git_db_status_statement_error_stays_500() {
        // A statement-level DbErr with no backend contention code under it is a
        // bug: the variant alone does not decide the status, the backend's own
        // error code does — see `AppError::is_db_retryable`.
        let e = anyhow::Error::from(DbErr::Exec(RuntimeErr::Internal(
            "UNIQUE constraint failed".into(),
        )));
        assert_eq!(git_db_status(&e), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[test]
    fn git_db_status_non_db_error_stays_500() {
        // A plain error with no DbErr underneath (e.g. a gix / IO failure while
        // building the pack) must not be misclassified as a DB outage.
        let e = anyhow::anyhow!("failed to open repository");
        assert_eq!(git_db_status(&e), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[derive(Default)]
    struct PartialThenFailReader {
        sent_partial: bool,
    }

    impl tokio::io::AsyncRead for PartialThenFailReader {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            if self.sent_partial {
                return std::task::Poll::Ready(Err(std::io::Error::other(
                    "injected reader failure",
                )));
            }

            self.sent_partial = true;
            buf.put_slice(b"partial git protocol response");
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// One pkt-line, the way a git client frames it.
    fn pkt(payload: &str) -> Vec<u8> {
        let mut encoded = format!("{:04x}", payload.len() + 4).into_bytes();
        encoded.extend_from_slice(payload.as_bytes());
        encoded
    }

    /// A small request body, the way `stage_git_body` leaves it.
    async fn staged_request(bytes: &[u8]) -> super::StagedGitBody {
        super::StagedGitBody {
            bytes: Box::new(std::io::Cursor::new(bytes.to_vec())),
            kept: None,
        }
    }

    /// Before the first byte of the response, the status is still the server's
    /// to choose — and a handler that fails there must still answer with the
    /// sanitized 500, exactly as the fully-buffered version did.
    ///
    /// The failure is injected as a frame cut off mid-payload — the request
    /// ends where the server still has bytes to read, which no client can be
    /// told about. (A malformed frame is the client's mistake and answered as a
    /// delivered refusal since card_9e8736a9de16.)
    #[tokio::test]
    async fn upload_pack_failing_before_any_output_is_a_sanitized_500() {
        let response = super::stream_upload_pack_response(
            super::UploadPackProtocol::V1,
            KeptInPlace("/nonexistent-repo.git"),
            staged_request(b"0010short").await,
            rg_core::git_sessions::global().try_acquire(None).unwrap(),
            30,
            30,
            "owner",
            "repo",
        )
        .await;

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = response
            .into_body()
            .collect()
            .await
            .expect("failure body")
            .to_bytes();
        assert_eq!(body.as_ref(), b"internal server error");
    }

    /// The streaming counterpart of the same guarantee, and the reason the
    /// response is not simply handed a graceful end-of-stream: once the pack has
    /// begun there is no status code left, so a failed generation must break the
    /// body instead. A clean end here would hand the client a well-formed,
    /// truncated clone that looks complete (`card_2bfc8c1d8648`).
    ///
    /// The repository advertises `main` at a commit whose tree is missing: the
    /// want is an advertised tip, so it passes every check that runs before
    /// NAK, and `git pack-objects` fails only *after* `handle_upload_pack_http`
    /// has written it.
    #[tokio::test]
    async fn upload_pack_failing_mid_response_breaks_the_body() {
        let Ok(gateway) = rg_git::cli_gateway::global_gateway() else {
            eprintln!("skipping mid-response failure test: git not available");
            return;
        };

        let scratch = tempfile::tempdir().expect("scratch dir");
        let repo = scratch.path().join("hollow.git");
        gix::init_bare(&repo).expect("init bare");
        let body = scratch.path().join("hollow-commit");
        std::fs::write(
            &body,
            "tree 1111111111111111111111111111111111111111\n\
             author a <a@example.invalid> 0 +0000\n\
             committer a <a@example.invalid> 0 +0000\n\nhollow\n",
        )
        .unwrap();
        let written = gateway
            .run(
                &[
                    "hash-object",
                    "-w",
                    "--literally",
                    "-t",
                    "commit",
                    &body.to_string_lossy(),
                ],
                Some(&repo),
            )
            .unwrap();
        written.ensure_success().unwrap();
        let hollow = written.stdout_str().trim().to_string();
        gateway
            .run(&["update-ref", "refs/heads/main", &hollow], Some(&repo))
            .unwrap()
            .ensure_success()
            .unwrap();

        let mut request = pkt(&format!("want {hollow}\0side-band-64k\n"));
        request.extend_from_slice(b"0000");
        request.extend_from_slice(&pkt("done\n"));

        let response = super::stream_upload_pack_response(
            super::UploadPackProtocol::V1,
            KeptInPlace(repo),
            staged_request(&request).await,
            rg_core::git_sessions::global().try_acquire(None).unwrap(),
            30,
            30,
            "owner",
            "repo",
        )
        .await;

        // NAK is already on the wire, so the transport is committed to 200 …
        assert_eq!(response.status(), StatusCode::OK);
        // … and the only honest way left to say "this is not a whole clone" is
        // to end the body with an error rather than a terminating chunk.
        assert!(
            response.into_body().collect().await.is_err(),
            "a failure after the response began must break the body"
        );
    }

    /// card_bd1b7010d482: a want the advertisement did not offer is the
    /// client's mistake, not a failure of ours. Both dialects answer it the
    /// way stock `upload-pack` does — a delivered `ERR` packet the client
    /// prints as `remote error: upload-pack: not our ref …` — and never the
    /// `500` that reads to the client as a broken server and to the
    /// operator's 5xx alert as an incident.
    #[tokio::test]
    async fn a_refused_want_is_a_delivered_err_packet_not_a_500() {
        let scratch = tempfile::tempdir().expect("scratch dir");
        let repo = scratch.path().join("empty.git");
        gix::init_bare(&repo).expect("init bare");
        let absent = "1111111111111111111111111111111111111111";

        let mut v1 = pkt(&format!("want {absent}\0side-band-64k\n"));
        v1.extend_from_slice(b"0000");
        v1.extend_from_slice(&pkt("done\n"));
        let mut v2 = pkt("command=fetch\n");
        v2.extend_from_slice(b"0001");
        v2.extend_from_slice(&pkt(&format!("want {absent}\n")));
        v2.extend_from_slice(&pkt("done\n"));
        v2.extend_from_slice(b"0000");

        for (protocol, request) in [
            (super::UploadPackProtocol::V1, v1),
            (super::UploadPackProtocol::V2, v2),
        ] {
            let label = protocol.operation();
            let response = super::stream_upload_pack_response(
                protocol,
                KeptInPlace(repo.clone()),
                staged_request(&request).await,
                rg_core::git_sessions::global().try_acquire(None).unwrap(),
                30,
                30,
                "owner",
                "repo",
            )
            .await;

            assert_eq!(response.status(), StatusCode::OK, "{label}");
            let body = response
                .into_body()
                .collect()
                .await
                .unwrap_or_else(|error| panic!("{label}: refusal body broke: {error}"))
                .to_bytes();
            let expected = pkt(&format!("ERR upload-pack: not our ref {absent}\n"));
            assert_eq!(body.as_ref(), expected.as_slice(), "{label}");
        }
    }

    /// card_9e8736a9de16, the sideways half: a frame the pkt-line grammar does
    /// not allow is the client's mistake on upload-pack too — a delivered
    /// `ERR`, never a `500`.
    #[tokio::test]
    async fn a_malformed_upload_pack_frame_is_a_delivered_err_packet() {
        let scratch = tempfile::tempdir().expect("scratch dir");
        let repo = scratch.path().join("empty.git");
        gix::init_bare(&repo).expect("init bare");

        for protocol in [super::UploadPackProtocol::V1, super::UploadPackProtocol::V2] {
            let label = protocol.operation();
            let response = super::stream_upload_pack_response(
                protocol,
                KeptInPlace(repo.clone()),
                staged_request(b"zzzz").await,
                rg_core::git_sessions::global().try_acquire(None).unwrap(),
                30,
                30,
                "owner",
                "repo",
            )
            .await;

            assert_eq!(response.status(), StatusCode::OK, "{label}");
            let body = response
                .into_body()
                .collect()
                .await
                .unwrap_or_else(|error| panic!("{label}: refusal body broke: {error}"))
                .to_bytes();
            let body = String::from_utf8_lossy(&body);
            assert!(
                body.contains("ERR protocol error: invalid pkt-line header"),
                "{label}: {body}"
            );
        }
    }

    /// card_9e8736a9de16: a push whose command is not UTF-8 is the pusher's
    /// mistake. The transport delivers the refusal in the report-status the
    /// client asked for — `200`, the reason readable as `unpack <reason>` —
    /// and logs it at warn, never the `ERROR` and `500` of a broken server.
    #[tokio::test]
    async fn a_refused_push_is_a_delivered_report_not_a_500() {
        let logs = CapturedLogs::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(logs.clone())
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);

        let scratch = tempfile::tempdir().expect("scratch dir");
        let repo = scratch.path().join("served.git");
        gix::init_bare(&repo).expect("init bare");
        let mut command = format!("{} {} refs/heads/", "0".repeat(40), "a".repeat(40)).into_bytes();
        command.extend_from_slice(&[0xff, 0, b'r']);
        command.extend_from_slice(b"eport-status side-band-64k\n");
        let mut request = format!("{:04x}", command.len() + 4).into_bytes();
        request.extend_from_slice(&command);
        request.extend_from_slice(b"0000");

        let (buf_reader, mut buf_writer) = tokio::io::duplex(64 * 1024);
        let reader_task = spawn_git_response_reader(buf_reader);
        let outcome = rg_git::protocol::receive_pack::handle_receive_pack_http_with_rejections(
            &repo,
            std::io::Cursor::new(request),
            &mut buf_writer,
            rg_git::protocol::receive_pack::PushPolicy::default(),
            &AppliedRefUpdates::new(),
        )
        .await
        .expect("a refused push is a delivered response");
        let (updates, (status, _, body)) =
            finish_landed_receive_pack(outcome, buf_writer, reader_task).await;

        assert_eq!(status, StatusCode::OK);
        assert!(updates.iter().all(|update| update.status != "ok"));
        let body = body.collect().await.expect("report body").to_bytes();
        let body = String::from_utf8_lossy(&body);
        assert!(
            body.contains("unpack receive-pack update command must be valid UTF-8"),
            "{body}"
        );
        let rendered = logs.text();
        assert!(!rendered.contains("ERROR"), "{rendered}");
        assert!(
            rendered.contains("git receive-pack request refused"),
            "{rendered}"
        );
    }

    /// A handler that legitimately produces nothing still answers 200 with an
    /// empty body — the `first == 0` arm must not be mistaken for a failure.
    /// A V2 POST carrying only a flush is exactly that request.
    #[tokio::test]
    async fn upload_pack_producing_no_output_is_an_empty_200() {
        let response = super::stream_upload_pack_response(
            super::UploadPackProtocol::V2,
            KeptInPlace("/nonexistent-repo.git"),
            staged_request(b"0000").await,
            rg_core::git_sessions::global().try_acquire(None).unwrap(),
            30,
            30,
            "owner",
            "repo",
        )
        .await;

        assert_eq!(response.status(), StatusCode::OK);
        let body = response
            .into_body()
            .collect()
            .await
            .expect("empty body")
            .to_bytes();
        assert!(body.is_empty(), "flush-only request has nothing to answer");
    }

    async fn assert_receive_pack_reader_failure(
        reader_task: tokio::task::JoinHandle<std::io::Result<Vec<u8>>>,
        label: &'static str,
    ) {
        let (status, headers, body) =
            collect_receive_pack_response(reader_task, "read receive-pack response")
                .await
                .expect_err(label);

        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{label}");
        assert_eq!(headers[0].1, "text/plain", "{label}");
        let body = body
            .collect()
            .await
            .expect("reader failure body")
            .to_bytes();
        assert_eq!(body.as_ref(), b"internal server error", "{label}");
    }

    /// `handle_git_receive_pack` may only answer `200
    /// application/x-git-receive-pack-result` — and only fire the post-push
    /// hooks — for a response it actually managed to read. A reader that failed
    /// mid-copy, panicked, or was cancelled must surface as a sanitized 5xx
    /// instead of a successful empty push confirmation (card_9c1d563ece91).
    #[tokio::test]
    async fn receive_pack_reader_failures_are_sanitized_5xx() {
        assert_receive_pack_reader_failure(
            spawn_git_response_reader(PartialThenFailReader::default()),
            "partial read then I/O error",
        )
        .await;

        let panic_task: tokio::task::JoinHandle<std::io::Result<Vec<u8>>> =
            tokio::spawn(async { panic!("injected reader task panic") });
        assert_receive_pack_reader_failure(panic_task, "reader task panic").await;

        let cancelled_task = tokio::spawn(async {
            tokio::time::sleep(Duration::from_secs(60)).await;
            Ok::<Vec<u8>, std::io::Error>(Vec::new())
        });
        cancelled_task.abort();
        assert_receive_pack_reader_failure(cancelled_task, "cancelled reader task").await;
    }

    /// The guard must not cost a healthy push its response body: a reader that
    /// completes normally still hands the full protocol response to the 200
    /// path.
    #[tokio::test]
    async fn receive_pack_collects_a_complete_response_unchanged() {
        let payload = b"0032unpack ok\n0000".to_vec();
        let reader_task = spawn_git_response_reader(std::io::Cursor::new(payload.clone()));

        let output = collect_receive_pack_response(reader_task, "read receive-pack response")
            .await
            .expect("healthy reader");

        assert_eq!(output, payload);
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

    /// The branch has moved; the client just never heard about it. It must get
    /// the 5xx it is owed — and the post-push hooks must get the update anyway,
    /// because the pusher's retry carries no objects and would be answered
    /// `Everything up-to-date` (card_abd7384eed60).
    #[tokio::test]
    async fn a_push_whose_report_status_died_still_yields_its_ref_updates() {
        let (buf_reader, buf_writer) = tokio::io::duplex(1024);
        let reader_task = spawn_git_response_reader(buf_reader);

        let (ref_updates, (status, _headers, _body)) = finish_landed_receive_pack(
            ReceivePackOutcome {
                ref_updates: vec![landed_update()],
                report_status: Err(anyhow::anyhow!("client hung up")),
            },
            buf_writer,
            reader_task,
        )
        .await;

        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            ref_updates
                .iter()
                .map(|update| update.refname.as_str())
                .collect::<Vec<_>>(),
            ["refs/heads/main"],
            "the hooks are owed the ref updates of a push that already landed"
        );
    }

    /// The healthy push is unchanged: its report-status is what the client
    /// gets, under `200 …-receive-pack-result`.
    #[tokio::test]
    async fn a_delivered_report_status_answers_200_with_its_own_bytes() {
        let payload = b"0032unpack ok\n0000".to_vec();
        let (buf_reader, mut buf_writer) = tokio::io::duplex(1024);
        let reader_task = spawn_git_response_reader(buf_reader);
        buf_writer.write_all(&payload).await.unwrap();

        let (ref_updates, (status, _headers, body)) = finish_landed_receive_pack(
            ReceivePackOutcome {
                ref_updates: vec![landed_update()],
                report_status: Ok(()),
            },
            buf_writer,
            reader_task,
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(ref_updates.len(), 1);
        assert_eq!(
            body.collect().await.unwrap().to_bytes(),
            Bytes::from(payload)
        );
    }

    /// The push landed and then the wall-clock budget elapsed over the response
    /// write, so no `ReceivePackOutcome` was ever produced. The client is told
    /// `504` — it really does not know what became of its push — but the branch
    /// has moved, its retry would be answered `Everything up-to-date`, and the
    /// hooks are owed the update all the same (card_ca431156e7df).
    #[test]
    fn a_push_timed_out_after_its_refs_landed_still_yields_them() {
        let applied = AppliedRefUpdates::new();
        applied.record(&[landed_update()]);

        let (landed, (status, _headers, _body)) =
            split_failed_receive_pack(ReceivePackFailure::TimedOut, &applied);

        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(
            landed
                .as_deref()
                .map(|updates| updates.iter().map(|u| u.refname.as_str()).collect()),
            Some(vec!["refs/heads/main"]),
            "an elapsed budget drops the handler, so the sink is the only place these survive"
        );
    }

    /// A run that never reached its refs owes nothing — the sink is what tells
    /// the two apart, because the failure itself cannot.
    #[test]
    fn a_receive_pack_that_never_reached_its_refs_owes_no_hooks() {
        let applied = AppliedRefUpdates::new();

        let (landed, (status, _headers, _body)) =
            split_failed_receive_pack(ReceivePackFailure::TimedOut, &applied);
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
        assert!(landed.is_none(), "no ref was written, so no hook is owed");

        let (landed, (status, _headers, _body)) = split_failed_receive_pack(
            ReceivePackFailure::Handler(anyhow::anyhow!("pack indexing failed")),
            &applied,
        );
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(landed.is_none(), "no ref was written, so no hook is owed");
    }
}
