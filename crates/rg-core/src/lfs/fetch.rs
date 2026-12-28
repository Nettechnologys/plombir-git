//! Fetching LFS objects from the server a repository came from.
//!
//! `git clone --bare` copies pointer files and nothing they point at: the
//! content lives in the source's LFS store, outside Git. A repository that
//! arrives that way looks complete and is not — every LFS file in it answers
//! `404` to `git lfs pull` (card_bc7c8ddbf9b7). An import fetches once, after
//! its clone; a pull mirror after every pass that moved its refs
//! (card_f4bc7fe93859). This module asks the source's
//! batch API for each object the arrived history names, downloads it, checks it
//! against its oid and publishes it the way an upload is published.
//!
//! The endpoint is the one the git-lfs client derives from a remote URL:
//! `<remote>.git/info/lfs/objects/batch`. A committed `.lfsconfig` that names
//! another `lfs.url` is deliberately not honoured — that would let the content
//! of the repository choose where this server sends the import's credential.
//!
//! ## Where requests go
//!
//! Two addresses are involved and the source chooses one of them. The batch
//! endpoint is derived from the clone URL, which the caller has already
//! admitted. The download `href` comes from the source's answer, and is
//! treated as what it is — a URL someone else wrote: each one goes through the
//! caller's [`LfsSourceGuard`] — for an import the static check and
//! connector-owned DNS guard its API clients use (card_f958a838ef80), for a
//! mirror the same guard under the mirror's transport policy — so an `href`
//! aimed at a private address is refused before anything connects to it. One
//! on another origin must also be `https`: the plaintext opt-in an operator
//! gave the source's origin is not an opt-in for wherever it points.
//! Redirects are followed only within the origin of the request that got them.
//!
//! ## The credential
//!
//! The source's credential goes to the batch endpoint as HTTP Basic, the way `git`
//! sends it. An `href` gets it only when it is on that same origin and the
//! source did not name an `Authorization` of its own — the per-host rule the
//! git-lfs client follows. The headers the source attaches to an action go to
//! that action's `href` and nowhere else.
//!
//! ## What a failure is
//!
//! An object the source will not or cannot give is a [`LfsFetchFailure`] — the
//! oid, a path it is committed under, and a reason written here rather than
//! quoted from the source — and the remaining objects are still fetched. An
//! error returned from [`LfsFetcher::fetch`] is this server's own: a database,
//! a spool or a blob store that failed, which no other object would fare better
//! against.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use crate::blob_storage::BlobStorage;
use crate::import::patience::Patience;
use crate::lfs::pointer::PointerInHistory;
use crate::lfs::service::{LfsRepository, LFS_OBJECT_MAX_BYTES};
use crate::net::HttpOrigin;
use rg_git::credentials::GitCredentials;
use sea_orm::DatabaseConnection;

/// Objects per batch request — the git-lfs client's own default
/// (`lfs.transfer.batchSize`), which every server accepts.
pub const BATCH_SIZE: usize = 100;

/// Ceiling on one batch answer. A hundred download actions with signed
/// `href`s and their headers come to well under a megabyte; anything near
/// this is not a batch answer.
pub(crate) const BATCH_RESPONSE_MAX_BYTES: usize = 4 * 1024 * 1024;

pub(crate) const LFS_MEDIA_TYPE: &str = "application/vnd.git-lfs+json";

/// How long one object may take to arrive in total. The size of an object is
/// the source's to choose up to [`LFS_OBJECT_MAX_BYTES`], so the request-wide
/// outbound timeout cannot apply; [`DOWNLOAD_IDLE_TIMEOUT`] is what catches a
/// source that has stopped sending.
pub(crate) const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(6 * 60 * 60);

/// How long a transfer may go without a byte of it moving.
pub(crate) const DOWNLOAD_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// Tries per request before a transient refusal — a connection that failed,
/// `429`, `5xx` — counts as the object's failure.
pub(crate) const ATTEMPTS: u32 = 3;
pub(crate) const RETRY_BACKOFF: Duration = Duration::from_millis(500);

/// Where a fetch may connect, and the only client that may connect there.
///
/// The batch endpoint and every download `href` go through it before a
/// request is built. A guard answers with a client builder rather than a
/// verdict so the address it checked and the connector that dials are one
/// value: a separate yes/no would leave the DNS answer free to change between
/// the check and the connection.
pub trait LfsSourceGuard: Sync {
    /// A client builder bound to `url`'s destination, or why `url` may not be
    /// reached from this server.
    fn client_for(&self, url: &str) -> Result<reqwest::ClientBuilder>;
}

impl LfsSourceGuard for crate::import::trust::TrustedImportOrigins {
    fn client_for(&self, url: &str) -> Result<reqwest::ClientBuilder> {
        let (_, builder) = self.api_destination(url)?.into_parts();
        Ok(builder)
    }
}

/// One object the destination still does not have, and why.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct LfsFetchFailure {
    pub oid: String,
    /// A path the object's pointer is committed under.
    pub path: String,
    /// Written here, never quoted from the source: it is stored in a row the
    /// person who started the import, or who owns the mirror, reads.
    pub reason: String,
}

/// What one [`LfsFetcher::fetch`] did.
#[derive(Debug, Default)]
pub struct LfsFetchOutcome {
    /// Objects downloaded, verified and published.
    pub fetched: usize,
    /// Objects the destination already served, left alone.
    pub already_present: usize,
    pub failed: Vec<LfsFetchFailure>,
}

impl LfsFetchOutcome {
    pub fn absorb(&mut self, other: LfsFetchOutcome) {
        self.fetched += other.fetched;
        self.already_present += other.already_present;
        self.failed.extend(other.failed);
    }
}

/// Downloads LFS objects from one source into one destination repository.
pub struct LfsFetcher<'a> {
    db: &'a DatabaseConnection,
    storage: &'a dyn BlobStorage,
    repo_root: &'a std::path::Path,
    destination: LfsRepository<'a>,
    batch: LfsBatchClient<'a>,
    /// The destination's `[limits]` budget, checked for each object before it
    /// is downloaded.
    limits: crate::storage_quota::StorageLimits,
    /// What the pass this fetch belongs to may still write — its share of the
    /// mirror's or the import's clone budget. Unlimited unless the caller
    /// hands one over ([`Self::with_pass_allowance`]).
    pass_allowance: crate::clone_budget::PassAllowance,
    /// What waits for a source that refuses requests for a while. Without it
    /// such a refusal is the reason an object did not arrive.
    patience: Option<&'a Patience>,
    /// How many objects it has downloaded and published.
    stored: usize,
}

/// The batch endpoint the git-lfs client derives from `remote_url`.
pub(crate) fn batch_endpoint(remote_url: &str) -> Result<reqwest::Url> {
    let mut url = reqwest::Url::parse(remote_url.trim()).with_context(|| {
        let shown = crate::net::mask_url_credentials(remote_url);
        format!("the remote URL `{shown}` is not a URL")
    })?;
    if !matches!(url.scheme(), "http" | "https") {
        anyhow::bail!("LFS objects can only be fetched over HTTP(S)");
    }
    // The login rides in the Authorization header, never in the URL, and the
    // API guard refuses a URL that carries one.
    if url.set_username("").is_err() || url.set_password(None).is_err() {
        anyhow::bail!("the remote URL cannot carry an LFS endpoint");
    }
    url.set_query(None);
    url.set_fragment(None);
    let path = url.path().trim_end_matches('/');
    let repository = if path.ends_with(".git") {
        path.to_string()
    } else {
        format!("{path}.git")
    };
    url.set_path(&format!("{repository}/info/lfs/objects/batch"));
    Ok(url)
}

impl<'a> LfsFetcher<'a> {
    /// A fetcher for the source cloned from `remote_url`.
    ///
    /// Network-free: the endpoint's address is resolved by the client's guarded
    /// connector when the first batch is sent, never ahead of it.
    ///
    /// `limits` is the destination's budget. An object it has no room for is
    /// one of the [`LfsFetchOutcome::failed`], named with the budget as its
    /// reason, and is never downloaded: a mirror or an import is a write to
    /// the repository like an upload is, and was the way around every ceiling
    /// an upload is held to.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        db: &'a DatabaseConnection,
        storage: &'a dyn BlobStorage,
        repo_root: &'a std::path::Path,
        destination: LfsRepository<'a>,
        remote_url: &str,
        credentials: Option<GitCredentials>,
        guard: &'a dyn LfsSourceGuard,
        limits: crate::storage_quota::StorageLimits,
    ) -> Result<Self> {
        Ok(Self {
            db,
            storage,
            repo_root,
            destination,
            batch: LfsBatchClient::new("the source", remote_url, credentials, guard)?,
            limits,
            pass_allowance: crate::clone_budget::PassAllowance::unlimited(),
            patience: None,
            stored: 0,
        })
    }

    /// Wait no longer than `idle` for a source that has stopped sending, if that
    /// is less than usual.
    pub(crate) fn wait_at_most(mut self, idle: Duration) -> Self {
        self.batch.wait_at_most(idle);
        self
    }

    /// Whether the source ran into a time limit with anything asked of it.
    pub(crate) fn ran_out_of_time(&self) -> bool {
        self.batch.ran_out_of_time()
    }

    /// How many objects it has downloaded and published, also in a
    /// [`Self::fetch`] that was dropped.
    pub(crate) fn stored(&self) -> usize {
        self.stored
    }

    /// Wait for a source that refuses requests for a while, as `patience` has it
    /// (card_5f2b3cbff5f9). A mirror does not: its next pass asks again.
    pub(crate) fn waiting(mut self, patience: &'a Patience) -> Self {
        self.patience = Some(patience);
        self
    }

    /// Pay for every object out of `allowance`: an object it has no room for
    /// is one of the [`LfsFetchOutcome::failed`], with the budget's key as its
    /// reason, and is never downloaded (card_798531f99932).
    pub fn with_pass_allowance(mut self, allowance: crate::clone_budget::PassAllowance) -> Self {
        self.pass_allowance = allowance;
        self
    }

    /// Give the destination every object of `pointers` it does not have yet.
    pub async fn fetch(&mut self, pointers: &[PointerInHistory]) -> Result<LfsFetchOutcome> {
        let mut outcome = LfsFetchOutcome::default();
        let mut wanted = Vec::new();
        for entry in pointers {
            let oid = &entry.pointer.oid;
            if crate::lfs::service::claim_stored_object(self.db, self.destination.id, oid).await? {
                outcome.already_present += 1;
            } else if entry.pointer.size > LFS_OBJECT_MAX_BYTES as u64 {
                outcome.failed.push(failure(
                    entry,
                    format!(
                        "the pointer declares {} bytes, above this server's {LFS_OBJECT_MAX_BYTES}-byte \
                         LFS object limit",
                        entry.pointer.size
                    ),
                ));
            } else {
                wanted.push(entry);
            }
        }

        for chunk in wanted.chunks(BATCH_SIZE) {
            self.fetch_batch(chunk, &mut outcome).await?;
        }
        Ok(outcome)
    }

    /// Fetch what one batch request may ask for.
    async fn fetch_batch(
        &mut self,
        mut left: &[&PointerInHistory],
        outcome: &mut LfsFetchOutcome,
    ) -> Result<()> {
        // How often in a row the source refused the download of the first one.
        let mut refused = 0;
        'batch: while !left.is_empty() {
            let batch = self.batch.request("download", left, self.patience);
            let answer = match batch.await? {
                Ok(answer) => answer,
                Err(reason) => {
                    let lost = left.iter().map(|entry| failure(entry, reason.clone()));
                    outcome.failed.extend(lost);
                    return Ok(());
                }
            };
            while let Some((entry, later)) = left.split_first() {
                let answer = answer.get(&entry.pointer.oid);
                match self.fetch_one(entry, answer, refused).await? {
                    Ok(Fetched::Stored) => outcome.fetched += 1,
                    // The addresses of the answer may have run out meanwhile.
                    Ok(Fetched::Waited) => {
                        refused += 1;
                        continue 'batch;
                    }
                    Err(reason) => {
                        tracing::warn!(
                            oid = %entry.pointer.oid,
                            path = %entry.path,
                            repo_id = self.destination.id,
                            reason,
                            "an LFS object could not be fetched from its source"
                        );
                        outcome.failed.push(failure(entry, reason));
                    }
                }
                refused = 0;
                left = later;
            }
        }
        Ok(())
    }

    /// Download and publish one object, whose download the source has refused
    /// `refused` times in a row for being one too many. The outer `Err` is this
    /// server's; the inner one is the object's reason for not arriving.
    async fn fetch_one(
        &mut self,
        entry: &PointerInHistory,
        answer: Option<&BatchObject>,
        refused: u32,
    ) -> Result<std::result::Result<Fetched, String>> {
        let Some(answer) = answer else {
            return Ok(Err(
                "the source's batch answer did not mention this object".to_string()
            ));
        };
        if let Some(error) = &answer.error {
            return Ok(Err(match error.code {
                404 => "the source does not have this object (404)".to_string(),
                410 => "the source has removed this object (410)".to_string(),
                422 => "the source considers this object's pointer invalid (422)".to_string(),
                code => format!("the source refused to give this object ({code})"),
            }));
        }
        if answer.size.is_some_and(|size| size != entry.pointer.size) {
            return Ok(Err(
                "the source knows this object under a different size than its pointer declares"
                    .to_string(),
            ));
        }
        let Some(action) = answer
            .actions
            .as_ref()
            .and_then(|actions| actions.download.as_ref())
        else {
            return Ok(Err(
                "the source offered no download for this object".to_string()
            ));
        };
        // Checked per object rather than once per batch: each object stored
        // before this one is already in the sum, so the answer is the one an
        // upload of this object would get right now. A database that cannot
        // answer is this server's failure, not the object's.
        match crate::storage_quota::check_room(
            self.db,
            self.destination.id,
            entry.pointer.size,
            &self.limits,
        )
        .await
        {
            Ok(()) => {}
            Err(crate::storage_quota::QuotaError::Exceeded(exceeded)) => {
                return Ok(Err(exceeded.message));
            }
            Err(crate::storage_quota::QuotaError::Db(error)) => return Err(error),
        }
        if let Err(reason) = self.pass_allowance.admit(entry.pointer.size) {
            return Ok(Err(reason));
        }

        let request = match self.batch.prepare(action, "download") {
            Ok(request) => request,
            Err(reason) => return Ok(Err(reason)),
        };
        // Another host the source sends the download to has limits of its own.
        let patience = self.patience.filter(|_| request.same_origin);
        let waited_for = |response: &reqwest::Response| {
            patience.is_some() && crate::import::names_its_time(response)
        };
        let sent = send_with_retry_unless(waited_for, || {
            request.build(reqwest::Method::GET, self.batch.credentials())
        });
        let response = match sent.await {
            Ok(response) => response,
            Err(error) => {
                self.batch.note(&error);
                tracing::warn!(
                    oid = %entry.pointer.oid,
                    error = %format!("{error:#}"),
                    "an LFS download from the source could not be started"
                );
                return Ok(Err(
                    "the source's download address could not be reached".to_string()
                ));
            }
        };
        let status = response.status();
        if status != reqwest::StatusCode::OK {
            if let Some(patience) = patience {
                let refusal = crate::import::refused_answer("the source", response).await;
                if patience.wait_out(refusal.back, refused).await? {
                    return Ok(Ok(Fetched::Waited));
                }
            }
            return Ok(Err(format!("the source answered {status} to the download")));
        }
        if response
            .content_length()
            .is_some_and(|length| length != entry.pointer.size)
        {
            return Ok(Err(format!(
                "the source announced {} bytes; the pointer declares {}",
                response.content_length().unwrap_or_default(),
                entry.pointer.size
            )));
        }

        let spool = self.spool_path(&entry.pointer.oid);
        let staged =
            match stream_to_spool(response, &spool, entry.pointer.size, &self.batch).await? {
                Ok(staged) => staged,
                Err(reason) => return Ok(Err(reason)),
            };
        if staged.sha256 != entry.pointer.oid {
            return Ok(Err(
                "the content the source sent does not match the object's oid".to_string(),
            ));
        }

        // The spool is the publication's from here: it retires the file
        // whichever way it ends.
        let path = staged.disarm();
        crate::lfs::service::store_object_from_file(
            self.db,
            self.destination.id,
            self.storage,
            self.repo_root,
            &entry.pointer.oid,
            &path,
            entry.pointer.size as i64,
        )
        .await
        .with_context(|| {
            format!(
                "failed to store LFS object {} fetched for {}/{}",
                entry.pointer.oid, self.destination.owner, self.destination.name
            )
        })?;
        self.pass_allowance.charge(entry.pointer.size);
        self.stored += 1;
        Ok(Ok(Fetched::Stored))
    }

    fn spool_path(&self, oid: &str) -> std::path::PathBuf {
        crate::staging::StagingArea::LfsObjects
            .path_in(self.repo_root)
            .join(crate::staging::lfs_object_fetch_spool_name(
                oid,
                uuid::Uuid::new_v4(),
            ))
    }
}

/// What came of an object that nothing speaks against.
enum Fetched {
    Stored,
    /// The source refused the download for a while, and that is over now.
    Waited,
}

/// One remote's LFS batch API and the clients its actions are sent through —
/// what a fetch from a source and a push mirror's upload have in common.
///
/// `party` names the remote in every reason this writes ("the source", "the
/// push mirror"): those reasons are stored in a row its owner reads, so they
/// say who refused, never quote what the remote said.
pub(crate) struct LfsBatchClient<'a> {
    party: &'static str,
    guard: &'a dyn LfsSourceGuard,
    credentials: Option<GitCredentials>,
    endpoint: reqwest::Url,
    endpoint_origin: HttpOrigin,
    batch_client: reqwest::Client,
    /// One client per action origin and direction, each built through the guard
    /// for that origin. A remote typically serves every object from one or two
    /// hosts.
    action_clients: HashMap<(HttpOrigin, Direction), reqwest::Client>,
    /// How long a transfer may go without a byte of it moving.
    idle: Duration,
    /// Whether the remote ran into a time limit with anything asked of it.
    out_of_time: AtomicBool,
}

/// Which way the bytes of an action go.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Direction {
    /// To the remote. The client's own limit on silence counts from the request
    /// to the answer, however much of the body is moving meanwhile, so whoever
    /// sends the body has to watch it.
    Out,
    In,
}

impl<'a> LfsBatchClient<'a> {
    /// A client for the batch API of the repository at `remote_url`.
    ///
    /// Network-free: the endpoint's address is resolved by the client's guarded
    /// connector when the first batch is sent, never ahead of it.
    pub(crate) fn new(
        party: &'static str,
        remote_url: &str,
        credentials: Option<GitCredentials>,
        guard: &'a dyn LfsSourceGuard,
    ) -> Result<Self> {
        let endpoint = batch_endpoint(remote_url)?;
        let endpoint_origin = HttpOrigin::from_url(&endpoint)
            .context("the LFS batch endpoint has no HTTP(S) origin")?;
        let batch_client = guard
            .client_for(endpoint.as_str())?
            .redirect(crate::net::same_origin_redirect_policy())
            .user_agent("PlombirGit/0.1")
            .build()
            .context("failed to build the LFS batch client")?;
        Ok(Self {
            party,
            guard,
            credentials,
            endpoint,
            endpoint_origin,
            batch_client,
            action_clients: HashMap::new(),
            idle: DOWNLOAD_IDLE_TIMEOUT,
            out_of_time: AtomicBool::new(false),
        })
    }

    /// Wait no longer than `idle` for a transfer that has stopped moving, if that
    /// is less than usual.
    pub(crate) fn wait_at_most(&mut self, idle: Duration) {
        self.idle = self.idle.min(idle);
    }

    pub(crate) fn idle(&self) -> Duration {
        self.idle
    }

    /// Whether the remote ran into a time limit with anything asked of it.
    pub(crate) fn ran_out_of_time(&self) -> bool {
        self.out_of_time.load(Ordering::Relaxed)
    }

    /// The remote did not get done in time.
    pub(crate) fn note_out_of_time(&self) {
        self.out_of_time.store(true, Ordering::Relaxed);
    }

    /// Remember it if `error` says that the remote did not get done in time.
    pub(crate) fn note(&self, error: &reqwest::Error) {
        if error.is_timeout() {
            self.note_out_of_time();
        }
    }

    /// The remote's credential — for the batch endpoint, and for an action
    /// only through [`ActionRequest::build`], which knows whether it may go
    /// there.
    pub(crate) fn credentials(&self) -> Option<&GitCredentials> {
        self.credentials.as_ref()
    }

    /// Ask the remote for `operation` (`download` or `upload`) actions for
    /// `chunk`, and again once it does not refuse for a while, as far as
    /// `patience` goes. The inner `Err` is the reason the whole batch failed, for
    /// every object in it; the outer one ends the work of whoever waits.
    pub(crate) async fn request(
        &self,
        operation: &str,
        chunk: &[&PointerInHistory],
        patience: Option<&Patience>,
    ) -> Result<std::result::Result<HashMap<String, BatchObject>, String>> {
        let mut refused = 0;
        loop {
            let response = match self.send_batch(operation, chunk, patience.is_some()).await {
                Ok(response) => response,
                Err(reason) => return Ok(Err(reason)),
            };
            let status = response.status();
            if status.is_success() {
                return Ok(self.read_batch(response).await);
            }
            if let Some(patience) = patience {
                let refusal = crate::import::refused_answer(self.party, response).await;
                if patience.wait_out(refusal.back, refused).await? {
                    refused += 1;
                    continue;
                }
            }
            return Ok(Err(self.batch_refused(status)));
        }
    }

    /// Send one batch request. A refusal that names its time is not asked again
    /// at once if somebody `waits` for that.
    async fn send_batch(
        &self,
        operation: &str,
        chunk: &[&PointerInHistory],
        waits: bool,
    ) -> std::result::Result<reqwest::Response, String> {
        let party = self.party;
        let body = serde_json::json!({
            "operation": operation,
            "transfers": ["basic"],
            "objects": chunk
                .iter()
                .map(|entry| serde_json::json!({
                    "oid": entry.pointer.oid,
                    "size": entry.pointer.size,
                }))
                .collect::<Vec<_>>(),
        })
        .to_string();

        let waited_for =
            |response: &reqwest::Response| waits && crate::import::names_its_time(response);
        send_with_retry_unless(waited_for, || {
            let request = self
                .batch_client
                .post(self.endpoint.clone())
                .header(reqwest::header::ACCEPT, LFS_MEDIA_TYPE)
                .header(reqwest::header::CONTENT_TYPE, LFS_MEDIA_TYPE)
                .body(body.clone());
            match &self.credentials {
                Some(credentials) => request.basic_auth(
                    credentials.username().unwrap_or_default(),
                    Some(credentials.password()),
                ),
                None => request,
            }
        })
        .await
        .map_err(|error| {
            self.note(&error);
            tracing::warn!(
                endpoint = %self.endpoint_origin_label(),
                error = %format!("{error:#}"),
                "{party}'s LFS batch API could not be reached"
            );
            format!("{party}'s LFS batch API could not be reached")
        })
    }

    /// Why the batch request answered with `status` gave nothing.
    fn batch_refused(&self, status: reqwest::StatusCode) -> String {
        let party = self.party;
        match status {
            reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN => {
                format!("{party} refused this server's credential for its LFS API ({status})")
            }
            reqwest::StatusCode::NOT_FOUND => {
                format!("{party} has no LFS batch API for this repository ({status})")
            }
            reqwest::StatusCode::TOO_MANY_REQUESTS => {
                format!("{party} rate-limited the LFS batch request ({status})")
            }
            _ => format!("{party}'s LFS batch API answered {status}"),
        }
    }

    /// The actions a batch answer gives, by oid.
    async fn read_batch(
        &self,
        response: reqwest::Response,
    ) -> std::result::Result<HashMap<String, BatchObject>, String> {
        let party = self.party;
        let bytes = read_bounded(response, BATCH_RESPONSE_MAX_BYTES)
            .await
            .map_err(|error| {
                if let Some(error) = error.downcast_ref() {
                    self.note(error);
                }
                tracing::warn!(
                    error = %format!("{error:#}"),
                    "{party}'s LFS batch answer could not be read"
                );
                format!("{party}'s LFS batch answer could not be read")
            })?;
        let answer: BatchResponse = serde_json::from_slice(&bytes)
            .map_err(|_| format!("{party}'s LFS batch answer is not a batch answer"))?;
        if let Some(transfer) = answer.transfer.as_deref() {
            if transfer != "basic" {
                return Err(format!(
                    "{party} answered with the `{transfer}` transfer adapter, which this server \
                     does not speak"
                ));
            }
        }
        Ok(answer
            .objects
            .into_iter()
            .map(|object| (object.oid.clone(), object))
            .collect())
    }

    /// Prepare the request for `action` — a `download`, `upload` or `verify`,
    /// named by `what` in the reasons — or say why it may not be sent.
    pub(crate) fn prepare(
        &mut self,
        action: &BatchAction,
        what: &str,
    ) -> std::result::Result<ActionRequest, String> {
        let party = self.party;
        let href = reqwest::Url::parse(&action.href)
            .map_err(|_| format!("{party}'s {what} address is not a URL"))?;
        let origin = HttpOrigin::from_url(&href)
            .ok_or_else(|| format!("{party}'s {what} address is not an HTTP(S) URL"))?;
        let same_origin = origin == self.endpoint_origin;
        if !same_origin && href.scheme() != "https" {
            return Err(format!(
                "{party} sent a plaintext {what} address on another origin"
            ));
        }

        let direction = match what {
            "upload" => Direction::Out,
            _ => Direction::In,
        };
        let served_by = (origin, direction);
        let client = match self.action_clients.get(&served_by) {
            Some(client) => client.clone(),
            None => {
                let client = self
                    .guard
                    .client_for(href.as_str())
                    .and_then(|builder| {
                        let builder = match direction {
                            Direction::Out => builder,
                            Direction::In => builder.read_timeout(self.idle),
                        };
                        builder
                            .redirect(crate::net::same_origin_redirect_policy())
                            .timeout(DOWNLOAD_TIMEOUT)
                            .user_agent("PlombirGit/0.1")
                            .build()
                            .context("failed to build the LFS transfer client")
                    })
                    .map_err(|error| {
                        tracing::warn!(
                            host = href.host_str().unwrap_or_default(),
                            error = %format!("{error:#}"),
                            "refused an LFS {what} address {party} chose"
                        );
                        format!("{party}'s {what} address points where this server may not connect")
                    })?;
                self.action_clients.insert(served_by, client.clone());
                client
            }
        };

        let mut headers = reqwest::header::HeaderMap::new();
        for (name, value) in &action.header {
            let invalid = || format!("{party} attached an invalid header to the {what}");
            let name =
                reqwest::header::HeaderName::from_bytes(name.as_bytes()).map_err(|_| invalid())?;
            let value = reqwest::header::HeaderValue::from_str(value).map_err(|_| invalid())?;
            headers.insert(name, value);
        }
        let names_authorization = headers.contains_key(reqwest::header::AUTHORIZATION);
        Ok(ActionRequest {
            client,
            href,
            headers,
            same_origin,
            may_carry_credentials: same_origin && !names_authorization,
        })
    }

    /// The endpoint's origin, for log lines — never the URL, whose path names
    /// the remote repository and whose query a remote may sign.
    fn endpoint_origin_label(&self) -> String {
        self.endpoint.origin().ascii_serialization()
    }
}

/// One action's request, rebuilt for every try.
pub(crate) struct ActionRequest {
    client: reqwest::Client,
    href: reqwest::Url,
    headers: reqwest::header::HeaderMap,
    /// Whether the batch endpoint is where it goes to, too.
    same_origin: bool,
    /// Whether the remote's credential may go to this `href`.
    may_carry_credentials: bool,
}

impl ActionRequest {
    /// The request, with the action's own headers, and with `credentials`
    /// only when the `href` is on the batch endpoint's origin and the action
    /// did not name an `Authorization` of its own.
    pub(crate) fn build(
        &self,
        method: reqwest::Method,
        credentials: Option<&GitCredentials>,
    ) -> reqwest::RequestBuilder {
        let request = self
            .client
            .request(method, self.href.clone())
            .headers(self.headers.clone());
        match credentials.filter(|_| self.may_carry_credentials) {
            Some(credentials) => request.basic_auth(
                credentials.username().unwrap_or_default(),
                Some(credentials.password()),
            ),
            None => request,
        }
    }
}

pub(crate) fn failure(entry: &PointerInHistory, reason: String) -> LfsFetchFailure {
    LfsFetchFailure {
        oid: entry.pointer.oid.clone(),
        path: entry.path.clone(),
        reason,
    }
}

/// Send what `build` makes, again after a pause when the answer is one a
/// later try may not repeat.
///
/// A transport error comes back without its URL. Every caller logs it with
/// `{error:#}`, and the URLs sent here are a source's download `href`s and the
/// address a release asset redirects to — routinely pre-signed object-store
/// URLs whose signature is in the query (`X-Amz-Signature=…`), a bearer
/// credential for as long as it is valid. The callers already name the host
/// they were talking to (card_0c749c62f7ab, sideways from webhook delivery).
pub(crate) async fn send_with_retry(
    build: impl Fn() -> reqwest::RequestBuilder,
) -> reqwest::Result<reqwest::Response> {
    send_with_retry_unless(|_| false, build).await
}

/// [`send_with_retry`], except that an answer `for_caller` picks is the
/// caller's to deal with, and is not asked for again here.
pub(crate) async fn send_with_retry_unless(
    for_caller: impl Fn(&reqwest::Response) -> bool,
    build: impl Fn() -> reqwest::RequestBuilder,
) -> reqwest::Result<reqwest::Response> {
    let mut backoff = RETRY_BACKOFF;
    let mut attempt = 1;
    loop {
        let result = build().send().await.map_err(reqwest::Error::without_url);
        let transient = match &result {
            Ok(response) => {
                let status = response.status();
                (status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error())
                    && !for_caller(response)
            }
            Err(error) => error.is_connect() || error.is_timeout(),
        };
        if !transient || attempt >= ATTEMPTS {
            return result;
        }
        tokio::time::sleep(backoff).await;
        backoff *= 2;
        attempt += 1;
    }
}

/// Read a whole response body, refusing one larger than `max_bytes`.
pub(crate) async fn read_bounded(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes as u64)
    {
        anyhow::bail!("the response announces more than {max_bytes} bytes");
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if bytes.len() + chunk.len() > max_bytes {
            anyhow::bail!("the response is longer than {max_bytes} bytes");
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// A spool that holds a complete download, and is removed unless it is handed
/// on.
struct StagedDownload {
    path: std::path::PathBuf,
    sha256: String,
    armed: bool,
}

impl StagedDownload {
    fn disarm(mut self) -> std::path::PathBuf {
        self.armed = false;
        std::mem::take(&mut self.path)
    }
}

impl Drop for StagedDownload {
    fn drop(&mut self) {
        if self.armed {
            crate::platform::fs::discard_file("fetched LFS object", &self.path);
        }
    }
}

/// Stream `response` into a new file at `path`, hashing as it goes and never
/// accepting more than `expected` bytes. The outer `Err` is the local disk's;
/// the inner one the source's.
async fn stream_to_spool(
    mut response: reqwest::Response,
    path: &std::path::Path,
    expected: u64,
    source: &LfsBatchClient<'_>,
) -> Result<std::result::Result<StagedDownload, String>> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(|error| {
            crate::platform::fs::path_error(
                "LFS object directory",
                parent,
                &error,
                crate::platform::fs::LFS_STORAGE_HINT,
            )
        })?;
    }
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .await
        .map_err(|error| {
            crate::platform::fs::path_error(
                "fetched LFS object spool",
                path,
                &error,
                crate::platform::fs::LFS_STORAGE_HINT,
            )
        })?;
    // Armed from the moment the file exists, so a cancelled fetch or a
    // refused download leaves nothing behind.
    let mut staged = StagedDownload {
        path: path.to_path_buf(),
        sha256: String::new(),
        armed: true,
    };

    let mut hasher = Sha256::new();
    let mut written: u64 = 0;
    loop {
        let chunk = match response.chunk().await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            Err(error) => {
                source.note(&error);
                tracing::warn!(
                    error = %format!("{error:#}"),
                    "an LFS download from the source broke off"
                );
                return Ok(Err("the download from the source broke off".to_string()));
            }
        };
        written += chunk.len() as u64;
        if written > expected {
            return Ok(Err(format!(
                "the source sent more than the {expected} bytes the pointer declares"
            )));
        }
        file.write_all(&chunk).await.map_err(|error| {
            crate::platform::fs::path_error(
                "fetched LFS object spool",
                path,
                &error,
                crate::platform::fs::LFS_STORAGE_HINT,
            )
        })?;
        hasher.update(&chunk);
    }
    // `tokio::fs::File` hands writes to the blocking pool; without the flush
    // the publication could compress a file still missing its tail.
    file.flush().await.map_err(|error| {
        crate::platform::fs::path_error(
            "fetched LFS object spool",
            path,
            &error,
            crate::platform::fs::LFS_STORAGE_HINT,
        )
    })?;
    drop(file);

    if written != expected {
        return Ok(Err(format!(
            "the source sent {written} bytes; the pointer declares {expected}"
        )));
    }
    staged.sha256 = hex::encode(hasher.finalize());
    Ok(Ok(staged))
}

#[derive(Deserialize)]
struct BatchResponse {
    #[serde(default)]
    transfer: Option<String>,
    #[serde(default)]
    objects: Vec<BatchObject>,
}

/// One object of a batch answer.
#[derive(Deserialize)]
pub(crate) struct BatchObject {
    pub(crate) oid: String,
    #[serde(default)]
    pub(crate) size: Option<u64>,
    #[serde(default)]
    pub(crate) actions: Option<BatchActions>,
    #[serde(default)]
    pub(crate) error: Option<BatchObjectError>,
}

/// What the remote asks the client to do with an object. A download answer
/// carries `download`; an upload answer carries `upload` (and may add
/// `verify`) for an object the remote does not have yet, and nothing for one
/// it already has.
#[derive(Deserialize)]
pub(crate) struct BatchActions {
    #[serde(default)]
    pub(crate) download: Option<BatchAction>,
    #[serde(default)]
    pub(crate) upload: Option<BatchAction>,
    #[serde(default)]
    pub(crate) verify: Option<BatchAction>,
}

#[derive(Deserialize)]
pub(crate) struct BatchAction {
    href: String,
    #[serde(default)]
    header: HashMap<String, String>,
}

#[derive(Deserialize)]
pub(crate) struct BatchObjectError {
    pub(crate) code: i64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::import::trust::TrustedImportOrigins;
    use crate::lfs::pointer::LfsPointer;
    use sea_orm::{ConnectOptions, Database, Set};
    use std::sync::{Arc, Mutex};
    use tokio::io::AsyncReadExt;
    use tokio::net::{TcpListener, TcpStream};

    const OWNER: &str = "importer";
    const REPO: &str = "assets";
    const TOKEN: &str = "private-import-token";

    /// card_0c749c62f7ab (sideways): a pre-signed download URL carries its
    /// signature in the query, and every caller of `send_with_retry` logs the
    /// error it returns with `{error:#}`.
    #[tokio::test]
    async fn a_failed_send_does_not_carry_the_signed_url() {
        let client = reqwest::Client::new();
        let error = send_with_retry(|| {
            client.get("ftp://objects.example.com/blob?X-Amz-Signature=SIGNED_SECRET")
        })
        .await
        .expect_err("reqwest refuses an ftp URL");
        let shown = format!("{error:#}");
        assert!(!shown.contains("SIGNED_SECRET"), "{shown}");
        assert!(error.url().is_none(), "{shown}");
    }

    type Handler = Arc<dyn Fn(&Request) -> Vec<u8> + Send + Sync>;

    #[derive(Clone, Debug)]
    struct Request {
        head: String,
        body: Vec<u8>,
    }

    impl Request {
        fn path(&self) -> &str {
            self.head.split(' ').nth(1).unwrap_or_default()
        }

        /// The values of `name`, compared case-insensitively.
        ///
        /// Every value, not the first: a request may carry a header twice,
        /// and the second one is sent all the same.
        fn headers(&self, name: &str) -> Vec<&str> {
            self.head
                .lines()
                .skip(1)
                .filter_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    key.trim().eq_ignore_ascii_case(name).then(|| value.trim())
                })
                .collect()
        }
    }

    /// A raw-socket stand-in for a source's LFS server: one request per
    /// connection, answered by `handler`, every request recorded.
    async fn serve(handler: Handler) -> (std::net::SocketAddr, Arc<Mutex<Vec<Request>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind source");
        let address = listener.local_addr().expect("source address");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&seen);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let request = read_request(&mut stream).await;
                let response = handler(&request);
                recorded.lock().expect("requests lock").push(request);
                stream.write_all(&response).await.expect("write response");
                stream.shutdown().await.expect("close connection");
            }
        });
        (address, seen)
    }

    async fn read_request(stream: &mut TcpStream) -> Request {
        let mut bytes = Vec::new();
        let mut buffer = [0_u8; 4096];
        let head_end = loop {
            let read = stream.read(&mut buffer).await.expect("read request");
            assert!(read > 0, "the client closed before finishing its request");
            bytes.extend_from_slice(&buffer[..read]);
            if let Some(end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                break end + 4;
            }
        };
        let head = String::from_utf8_lossy(&bytes[..head_end]).into_owned();
        let length = head
            .lines()
            .find_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.trim()
                    .eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())?
            })
            .unwrap_or(0);
        while bytes.len() < head_end + length {
            let read = stream.read(&mut buffer).await.expect("read body");
            assert!(read > 0, "the client closed before sending its body");
            bytes.extend_from_slice(&buffer[..read]);
        }
        Request {
            head,
            body: bytes[head_end..].to_vec(),
        }
    }

    fn respond(status: &str, content_type: &str, body: &[u8]) -> Vec<u8> {
        let mut out = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        out.extend_from_slice(body);
        out
    }

    fn oid_of(payload: &[u8]) -> String {
        hex::encode(Sha256::digest(payload))
    }

    fn pointer(oid: &str, size: usize, path: &str) -> PointerInHistory {
        PointerInHistory {
            pointer: LfsPointer {
                oid: oid.to_string(),
                size: size as u64,
            },
            path: path.to_string(),
        }
    }

    fn basic(username: &str, password: &str) -> String {
        use base64::Engine;
        format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("{username}:{password}"))
        )
    }

    async fn setup_db() -> DatabaseConnection {
        let mut options = ConnectOptions::new("sqlite::memory:");
        options.max_connections(1);
        let db = Database::connect(options).await.expect("connect");
        rg_db::run_migrations(&db).await.expect("migrate");
        let owner = rg_db::ops::user_ops::create_user(&db, OWNER, "importer@x.invalid", "", OWNER)
            .await
            .expect("create the owner");
        let now = chrono::Utc::now();
        let repository = rg_db::entities::repository::ActiveModel {
            owner_id: Set(owner.id),
            name: Set(REPO.to_string()),
            is_private: Set(false),
            default_branch: Set("main".to_string()),
            stars_count: Set(0),
            forks_count: Set(0),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        };
        let repository = rg_db::ops::repo_ops::create(&db, repository)
            .await
            .expect("create the repository");
        assert_eq!(repository.id, 1, "what the fetches below name");
        db
    }

    fn trusting(address: std::net::SocketAddr) -> TrustedImportOrigins {
        TrustedImportOrigins::parse(&[format!("http://{address}")]).expect("trusted origin")
    }

    async fn stored_content(repo_root: &std::path::Path, oid: &str) -> Option<Vec<u8>> {
        let storage = crate::blob_storage::instance_blob_storage(repo_root);
        let legacy = crate::lfs::service::lfs_root(repo_root, OWNER, REPO);
        match crate::lfs::service::read_object_source(&storage, &legacy, OWNER, REPO, oid).await {
            Ok(crate::lfs::service::LfsObjectSource::Local { path, compressed }) => {
                let bytes = std::fs::read(path).expect("read stored object");
                Some(if compressed {
                    zstd::decode_all(bytes.as_slice()).expect("decompress stored object")
                } else {
                    bytes
                })
            }
            Ok(crate::lfs::service::LfsObjectSource::Bytes { .. }) => {
                panic!("local storage answered with bytes")
            }
            Err(_) => None,
        }
    }

    /// A fetch that finished, however it finished, leaves none of its spools.
    fn leftover_spools(repo_root: &std::path::Path) -> Vec<String> {
        let root = crate::staging::StagingArea::LfsObjects.path_in(repo_root);
        let Ok(entries) = std::fs::read_dir(&root) else {
            return Vec::new();
        };
        entries
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect()
    }

    async fn fetch_with(
        db: &DatabaseConnection,
        repo_root: &std::path::Path,
        remote_url: &str,
        trusted: &TrustedImportOrigins,
        pointers: &[PointerInHistory],
    ) -> LfsFetchOutcome {
        fetch_within(
            db,
            repo_root,
            remote_url,
            trusted,
            pointers,
            crate::storage_quota::StorageLimits::default(),
        )
        .await
    }

    async fn fetch_within(
        db: &DatabaseConnection,
        repo_root: &std::path::Path,
        remote_url: &str,
        trusted: &TrustedImportOrigins,
        pointers: &[PointerInHistory],
        limits: crate::storage_quota::StorageLimits,
    ) -> LfsFetchOutcome {
        let storage = crate::blob_storage::instance_blob_storage(repo_root);
        let mut fetcher = LfsFetcher::new(
            db,
            &storage,
            repo_root,
            LfsRepository {
                id: 1,
                owner: OWNER,
                name: REPO,
            },
            remote_url,
            Some(GitCredentials::token("x-access-token", TOKEN)),
            trusted,
            limits,
        )
        .expect("build fetcher");
        fetcher
            .fetch(pointers)
            .await
            .expect("a source's refusals are not this server's error")
    }

    /// card_b9a2561073e5: whoever asked learns that it was time that ran out, and
    /// what arrived before that. A refusal is not one of time.
    #[tokio::test]
    async fn a_source_that_falls_silent_has_run_out_of_time() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = setup_db().await;
        let payloads = [&b"an object that arrives"[..], b"one that never does"];
        let oids = payloads.map(oid_of);
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind source");
        let source = listener.local_addr().expect("source address");
        tokio::spawn({
            let oids = oids.clone();
            async move {
                let mut silent = Vec::new();
                while let Ok((mut stream, _)) = listener.accept().await {
                    let request = read_request(&mut stream).await;
                    if request.path().ends_with("/batch") {
                        let objects: Vec<_> = (0..2)
                            .map(|index| {
                                let href = format!("http://{source}/media/{index}");
                                serde_json::json!({
                                    "oid": oids[index],
                                    "size": payloads[index].len(),
                                    "actions": {"download": {"href": href}},
                                })
                            })
                            .collect();
                        let answer = serde_json::json!({ "objects": objects }).to_string();
                        let answer = respond("200 OK", LFS_MEDIA_TYPE, answer.as_bytes());
                        stream.write_all(&answer).await.expect("answer the batch");
                        continue;
                    }
                    let first = request.path() == "/media/0";
                    let payload = payloads[usize::from(!first)];
                    let answer = respond("200 OK", "application/octet-stream", payload);
                    let sent = answer.len() - if first { 0 } else { payload.len() / 2 };
                    stream.write_all(&answer[..sent]).await.expect("answer");
                    if !first {
                        // Half of it, on a connection that stays open.
                        silent.push(stream);
                    }
                }
            }
        });

        // The port of the other one is taken, by a socket that does not listen: it
        // refuses at once.
        let taken = tokio::net::TcpSocket::new_v4().expect("a socket");
        taken
            .bind("127.0.0.1:0".parse().unwrap())
            .expect("take a port");
        let gone = taken.local_addr().expect("the port");
        let trusted = [source, gone].map(trusting);
        let storage = crate::blob_storage::instance_blob_storage(dir.path());
        let mut fetchers = [(source, &trusted[0]), (gone, &trusted[1])].map(|(at, trusted)| {
            LfsFetcher::new(
                &db,
                &storage,
                dir.path(),
                LfsRepository {
                    id: 1,
                    owner: OWNER,
                    name: REPO,
                },
                &format!("http://{at}/team/assets.git"),
                None,
                trusted,
                crate::storage_quota::StorageLimits::default(),
            )
            .expect("build fetcher")
            .wait_at_most(Duration::from_millis(300))
        });
        let pointers = [0, 1].map(|index| pointer(&oids[index], payloads[index].len(), "a.bin"));
        let [silent, refusing] = &mut fetchers;
        let outcome = silent.fetch(&pointers).await.expect("fetch");
        assert_eq!((outcome.fetched, outcome.failed.len()), (1, 1));
        assert_eq!(outcome.failed[0].oid, oids[1]);
        assert_eq!((silent.stored(), silent.ran_out_of_time()), (1, true));
        assert!(leftover_spools(dir.path()).is_empty());

        let outcome = refusing.fetch(&pointers).await.expect("fetch");
        assert_eq!(outcome.failed.len(), 1);
        assert_eq!((refusing.stored(), refusing.ran_out_of_time()), (0, false));
    }

    /// A mirror or an import writes to the repository the way an upload does,
    /// and is held to the same budget: objects are stored while they fit, the
    /// first one that does not is named with the budget as its reason, and its
    /// bytes are never asked for.
    #[tokio::test]
    async fn an_object_past_the_destination_budget_is_named_and_never_downloaded() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo_root = dir.path();
        let db = setup_db().await;

        let first = b"the object that fits the budget".to_vec();
        let second = b"the object that does not fit any more".to_vec();
        let (first_oid, second_oid) = (oid_of(&first), oid_of(&second));

        let address = Arc::new(Mutex::new(None::<std::net::SocketAddr>));
        let handler: Handler = {
            let address = Arc::clone(&address);
            let (first, second) = (first.clone(), second.clone());
            let (first_oid, second_oid) = (first_oid.clone(), second_oid.clone());
            Arc::new(move |request: &Request| {
                let origin = format!("http://{}", address.lock().unwrap().expect("address"));
                match request.path() {
                    "/team/assets.git/info/lfs/objects/batch" => {
                        let answer = serde_json::json!({
                            "transfer": "basic",
                            "objects": [
                                {"oid": first_oid, "size": first.len(), "actions": {"download": {
                                    "href": format!("{origin}/media/{first_oid}"),
                                }}},
                                {"oid": second_oid, "size": second.len(), "actions": {"download": {
                                    "href": format!("{origin}/media/{second_oid}"),
                                }}},
                            ],
                        });
                        respond("200 OK", LFS_MEDIA_TYPE, answer.to_string().as_bytes())
                    }
                    path if path == format!("/media/{first_oid}") => {
                        respond("200 OK", "application/octet-stream", &first)
                    }
                    path if path == format!("/media/{second_oid}") => {
                        respond("200 OK", "application/octet-stream", &second)
                    }
                    other => panic!("unexpected request for {other}"),
                }
            })
        };
        let (source, requests) = serve(handler).await;
        *address.lock().unwrap() = Some(source);

        // Room for the first object and not for both.
        let limits = crate::storage_quota::StorageLimits {
            repo_quota_bytes: Some((first.len() + second.len() - 1) as u64),
            ..Default::default()
        };
        let outcome = fetch_within(
            &db,
            repo_root,
            &format!("http://{source}/team/assets.git"),
            &trusting(source),
            &[
                pointer(&first_oid, first.len(), "a/first.bin"),
                pointer(&second_oid, second.len(), "b/second.bin"),
            ],
            limits,
        )
        .await;

        assert_eq!(outcome.fetched, 1, "failed: {:?}", outcome.failed);
        assert_eq!(outcome.failed.len(), 1, "{:?}", outcome.failed);
        let refused = &outcome.failed[0];
        assert_eq!(
            (refused.oid.as_str(), refused.path.as_str()),
            (second_oid.as_str(), "b/second.bin")
        );
        assert!(
            refused.reason.contains("repo_quota_mb"),
            "the reason must name the budget: {}",
            refused.reason
        );
        assert_eq!(stored_content(repo_root, &first_oid).await, Some(first));
        assert_eq!(stored_content(repo_root, &second_oid).await, None);
        assert!(
            !requests
                .lock()
                .unwrap()
                .iter()
                .any(|request| request.path() == format!("/media/{second_oid}")),
            "an object the budget refuses must not be downloaded"
        );
    }

    /// card_ba653ce89a35: a mirror pass goes on for as long as its objects take,
    /// and the repository can have another name by the time one is there.
    #[tokio::test]
    async fn an_object_goes_where_its_repository_is_once_it_has_arrived() {
        use sea_orm::ConnectionTrait as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let db = setup_db().await;
        let payload = b"an object of a mirror".to_vec();
        let oid = oid_of(&payload);
        let address = Arc::new(Mutex::new(None::<std::net::SocketAddr>));
        let handler: Handler = {
            let (address, payload, oid) = (Arc::clone(&address), payload.clone(), oid.clone());
            Arc::new(move |request: &Request| {
                let origin = format!("http://{}", address.lock().unwrap().expect("address"));
                if request.path() == format!("/media/{oid}") {
                    return respond("200 OK", "application/octet-stream", &payload);
                }
                let answer = serde_json::json!({
                    "transfer": "basic",
                    "objects": [{"oid": oid, "size": payload.len(), "actions": {"download": {
                        "href": format!("{origin}/media/{oid}"),
                    }}}],
                });
                respond("200 OK", LFS_MEDIA_TYPE, answer.to_string().as_bytes())
            })
        };
        let (source, _) = serve(handler).await;
        *address.lock().unwrap() = Some(source);
        db.execute_unprepared("UPDATE repositories SET name = 'renamed' WHERE id = 1")
            .await
            .expect("rename the repository");

        let outcome = fetch_with(
            &db,
            dir.path(),
            &format!("http://{source}/team/assets.git"),
            &trusting(source),
            &[pointer(&oid, payload.len(), "first.bin")],
        )
        .await;
        assert_eq!(outcome.fetched, 1, "failed: {:?}", outcome.failed);
        let here = crate::lfs::service::lfs_object_key(OWNER, "renamed", &oid, true).unwrap();
        assert!(
            crate::blob_storage::instance_blob_storage(dir.path())
                .exists(&here)
                .await
                .unwrap(),
            "the object is listed, and its bytes are under a name the repository no longer has"
        );
        // card_cd66e248dc01: nor was it received there. The next repository can
        // have that directory.
        let old_place = crate::lfs::service::lfs_root(dir.path(), OWNER, REPO);
        assert!(!old_place.exists(), "a directory under the name it had");
    }

    #[test]
    fn the_batch_endpoint_is_the_one_git_lfs_derives_from_the_remote() {
        for (remote, endpoint) in [
            (
                "https://github.com/team/widgets",
                "https://github.com/team/widgets.git/info/lfs/objects/batch",
            ),
            (
                "https://github.com/team/widgets.git",
                "https://github.com/team/widgets.git/info/lfs/objects/batch",
            ),
            (
                "https://gitlab.example/group/sub/widgets.git/",
                "https://gitlab.example/group/sub/widgets.git/info/lfs/objects/batch",
            ),
            // The login travels in the Authorization header, never the URL.
            (
                "https://alice@git.example:8443/widgets.git?ref=main#readme",
                "https://git.example:8443/widgets.git/info/lfs/objects/batch",
            ),
        ] {
            assert_eq!(batch_endpoint(remote).expect(remote).as_str(), endpoint);
        }
        assert!(batch_endpoint("ssh://git@git.example/widgets.git").is_err());
    }

    /// The acceptance of card_bc7c8ddbf9b7 at the protocol level: objects the
    /// source gives arrive, verified and served; one it refuses and one whose
    /// bytes do not match their oid are named by oid and path, and neither
    /// stops the other objects.
    #[tokio::test]
    async fn every_object_the_source_gives_is_stored_and_every_refusal_is_named() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo_root = dir.path();
        let db = setup_db().await;

        let plain = b"texture bytes the source serves with its own grant".to_vec();
        let granted = b"model bytes the source serves behind its own Authorization".to_vec();
        let corrupt = b"what the pointer promised".to_vec();
        let (plain_oid, granted_oid, corrupt_oid) =
            (oid_of(&plain), oid_of(&granted), oid_of(&corrupt));
        let missing_oid = "d".repeat(64);

        let address = Arc::new(Mutex::new(None::<std::net::SocketAddr>));
        let handler: Handler = {
            let address = Arc::clone(&address);
            let (plain, granted) = (plain.clone(), granted.clone());
            let (plain_oid, granted_oid, corrupt_oid, missing_oid) = (
                plain_oid.clone(),
                granted_oid.clone(),
                corrupt_oid.clone(),
                missing_oid.clone(),
            );
            Arc::new(move |request: &Request| {
                let origin = format!("http://{}", address.lock().unwrap().expect("address"));
                match request.path() {
                    "/team/assets.git/info/lfs/objects/batch" => {
                        let answer = serde_json::json!({
                            "transfer": "basic",
                            "objects": [
                                {"oid": plain_oid, "size": plain.len(), "actions": {"download": {
                                    "href": format!("{origin}/media/{plain_oid}"),
                                    "header": {"X-Source-Grant": "grant-for-plain"},
                                }}},
                                {"oid": granted_oid, "size": granted.len(), "actions": {"download": {
                                    "href": format!("{origin}/media/{granted_oid}"),
                                    "header": {"Authorization": "RemoteToken source-chosen"},
                                }}},
                                {"oid": corrupt_oid, "size": 25, "actions": {"download": {
                                    "href": format!("{origin}/media/{corrupt_oid}"),
                                }}},
                                {"oid": missing_oid, "size": 7, "error": {
                                    "code": 404, "message": "Object does not exist on the server",
                                }},
                            ],
                        });
                        respond("200 OK", LFS_MEDIA_TYPE, answer.to_string().as_bytes())
                    }
                    path if path == format!("/media/{plain_oid}") => {
                        respond("200 OK", "application/octet-stream", &plain)
                    }
                    path if path == format!("/media/{granted_oid}") => {
                        respond("200 OK", "application/octet-stream", &granted)
                    }
                    // Same length as the pointer declares, different bytes.
                    path if path == format!("/media/{corrupt_oid}") => respond(
                        "200 OK",
                        "application/octet-stream",
                        b"what the source sent inst",
                    ),
                    other => panic!("unexpected request for {other}"),
                }
            })
        };
        let (source, requests) = serve(handler).await;
        *address.lock().unwrap() = Some(source);

        let pointers = vec![
            pointer(&plain_oid, plain.len(), "textures/plain.png"),
            pointer(&granted_oid, granted.len(), "models/granted.fbx"),
            pointer(&corrupt_oid, corrupt.len(), "audio/corrupt.wav"),
            pointer(&missing_oid, 7, "video/missing.mp4"),
        ];
        let outcome = fetch_with(
            &db,
            repo_root,
            &format!("http://{source}/team/assets.git"),
            &trusting(source),
            &pointers,
        )
        .await;

        assert_eq!(outcome.fetched, 2, "failed: {:?}", outcome.failed);
        let failed: HashMap<_, _> = outcome
            .failed
            .iter()
            .map(|failure| (failure.oid.as_str(), failure))
            .collect();
        assert_eq!(failed.len(), 2, "{:?}", outcome.failed);
        assert_eq!(failed[missing_oid.as_str()].path, "video/missing.mp4");
        assert!(failed[missing_oid.as_str()].reason.contains("404"));
        assert!(
            !failed[missing_oid.as_str()]
                .reason
                .contains("does not exist on the server"),
            "the source's own text must not reach the task row"
        );
        assert_eq!(failed[corrupt_oid.as_str()].path, "audio/corrupt.wav");
        assert!(failed[corrupt_oid.as_str()]
            .reason
            .contains("does not match"));

        assert_eq!(stored_content(repo_root, &plain_oid).await, Some(plain));
        assert_eq!(stored_content(repo_root, &granted_oid).await, Some(granted));
        assert_eq!(stored_content(repo_root, &corrupt_oid).await, None);
        for (oid, uploaded) in [
            (&plain_oid, true),
            (&granted_oid, true),
            (&corrupt_oid, false),
            (&missing_oid, false),
        ] {
            assert_eq!(
                crate::lfs::service::object_claims_upload(&db, 1, oid)
                    .await
                    .unwrap(),
                uploaded,
                "row of {oid}"
            );
        }
        assert!(
            leftover_spools(repo_root).is_empty(),
            "spools left behind: {:?}",
            leftover_spools(repo_root)
        );

        let requests = requests.lock().unwrap().clone();
        let batch = requests
            .iter()
            .find(|request| request.path().ends_with("/objects/batch"))
            .expect("one batch request");
        assert_eq!(
            batch.headers("authorization"),
            vec![basic("x-access-token", TOKEN).as_str()]
        );
        assert_eq!(batch.headers("accept"), vec![LFS_MEDIA_TYPE]);
        let asked: serde_json::Value = serde_json::from_slice(&batch.body).expect("batch body");
        assert_eq!(asked["operation"], "download");
        assert_eq!(asked["objects"].as_array().map(Vec::len), Some(4));

        let download = |oid: &str| {
            requests
                .iter()
                .find(|request| request.path() == format!("/media/{oid}"))
                .unwrap_or_else(|| panic!("no download of {oid}"))
                .clone()
        };
        let plain_download = download(&plain_oid);
        assert_eq!(
            plain_download.headers("x-source-grant"),
            vec!["grant-for-plain"]
        );
        assert_eq!(
            plain_download.headers("authorization"),
            vec![basic("x-access-token", TOKEN).as_str()],
            "a same-origin href with no Authorization of its own gets the import's credential"
        );
        assert_eq!(
            download(&granted_oid).headers("authorization"),
            vec!["RemoteToken source-chosen"],
            "the source's own Authorization replaces the import's credential, not joins it"
        );
    }

    /// The `href` is the source's choice. One aimed at a private address is
    /// refused by the guard before any connection is made, and a plaintext
    /// one on another origin is refused outright; the object is named and the
    /// fetch carries on.
    #[tokio::test]
    async fn an_href_the_server_may_not_reach_is_refused_before_anything_connects() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo_root = dir.path();
        let db = setup_db().await;

        let sink = TcpListener::bind("127.0.0.1:0").await.expect("bind sink");
        let sink_address = sink.local_addr().expect("sink address");
        let (private_oid, plaintext_oid) = ("a".repeat(64), "b".repeat(64));
        let handler: Handler = {
            let (private_oid, plaintext_oid) = (private_oid.clone(), plaintext_oid.clone());
            Arc::new(move |request: &Request| {
                assert!(
                    request.path().ends_with("/objects/batch"),
                    "{}",
                    request.path()
                );
                let answer = serde_json::json!({"objects": [
                    {"oid": private_oid, "size": 3, "actions": {"download": {
                        "href": format!("https://{sink_address}/latest/meta-data"),
                    }}},
                    {"oid": plaintext_oid, "size": 3, "actions": {"download": {
                        "href": format!("http://{sink_address}/object"),
                    }}},
                ]});
                respond("200 OK", LFS_MEDIA_TYPE, answer.to_string().as_bytes())
            })
        };
        let (source, requests) = serve(handler).await;

        let outcome = fetch_with(
            &db,
            repo_root,
            &format!("http://{source}/team/assets"),
            &trusting(source),
            &[
                pointer(&private_oid, 3, "a.bin"),
                pointer(&plaintext_oid, 3, "b.bin"),
            ],
        )
        .await;

        assert_eq!(outcome.fetched, 0);
        let reasons: HashMap<_, _> = outcome
            .failed
            .iter()
            .map(|failure| (failure.oid.clone(), failure.reason.clone()))
            .collect();
        assert!(
            reasons[&private_oid].contains("may not connect"),
            "{}",
            reasons[&private_oid]
        );
        assert!(
            reasons[&plaintext_oid].contains("plaintext"),
            "{}",
            reasons[&plaintext_oid]
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(200), sink.accept())
                .await
                .is_err(),
            "the server connected to an address the source chose and the guard forbids"
        );
        assert_eq!(requests.lock().unwrap().len(), 1, "only the batch request");
        assert!(leftover_spools(repo_root).is_empty());
    }

    /// A batch the source refuses as a whole fails each of its objects, by
    /// name, rather than the import.
    #[tokio::test]
    async fn a_refused_batch_names_every_object_in_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = setup_db().await;
        let handler: Handler =
            Arc::new(|_: &Request| respond("401 Unauthorized", "application/json", b"{}"));
        let (source, _) = serve(handler).await;

        let pointers = vec![
            pointer(&"1".repeat(64), 5, "one.bin"),
            pointer(&"2".repeat(64), 5, "two.bin"),
        ];
        let outcome = fetch_with(
            &db,
            dir.path(),
            &format!("http://{source}/team/assets.git"),
            &trusting(source),
            &pointers,
        )
        .await;

        assert_eq!(outcome.fetched, 0);
        assert_eq!(
            outcome
                .failed
                .iter()
                .map(|failure| failure.path.as_str())
                .collect::<Vec<_>>(),
            vec!["one.bin", "two.bin"]
        );
        assert!(outcome
            .failed
            .iter()
            .all(|failure| failure.reason.contains("refused this server's credential")));
    }
}
