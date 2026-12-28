//! Push mirrors — the repository sends its branches and tags to another forge.
//!
//! The opposite direction of [`crate::mirror::service`]: there the remote is
//! authoritative and this repository is a read-only copy; here this repository
//! is where people work and the remote is kept up to date with it.
//!
//! ## When a push happens
//!
//! Every ref move this server accepts — a push over HTTP or SSH, a web edit, a
//! merge — runs the post-push hooks, and those call
//! [`after_ref_move`](crate::mirror::push::after_ref_move): each
//! enabled push mirror of the repository is marked as behind
//! (`pending_since`), and the ones that sync on commit become due at once and
//! wake the scheduler. The push itself runs in the background
//! ([`crate::mirror::push_scheduler`]), never on the request that moved the ref: an
//! unreachable mirror must not fail or slow down the push into this server.
//! Mirrors that do not sync on commit go out on their interval, and "Sync now"
//! makes any mirror due.
//!
//! ## What is pushed
//!
//! `refs/heads/*` and `refs/tags/*` — never the server's own refs (fork
//! scratch refs, merge-queue groups, pull request heads). By default only
//! fast-forwards: a branch rewritten here, or one somebody moved on the remote,
//! is reported as a rejected update and left alone, and a branch deleted here
//! stays on the remote. `force` makes the remote an exact copy — rewritten
//! branches are overwritten and deleted ones removed — and is a switch the
//! owner turns on, never the default, because it destroys whatever the remote
//! held that this repository does not.
//!
//! ## LFS objects
//!
//! The pointers in the pushed history name objects the remote has to serve
//! too, and `git push` does not carry them (card_c5bd09ee37e9). Before the
//! refs go out, a pass asks the remote's LFS batch API for every object the
//! history it sends points at and uploads the ones it lacks
//! ([`crate::lfs::upload`]) — objects first, the way the git-lfs client's
//! pre-push hook orders it, so a client that sees the new refs finds what
//! they point at. Which history: the commits the pushed branches and tags
//! reach and the remote's branches and tags do not (`git ls-remote`), so a
//! pass after one new commit reads one commit. That shortcut trusts the
//! remote's refs to stand for objects it already has, which only a clean
//! pass earns: the first pass, and every pass after a failed one, reads the
//! whole history behind the pushed refs instead. So does the first pass of a
//! server that takes more files for pointers than the one before it did
//! (card_9cf91536748a); which reading the last clean pass was made with is
//! written beside the repository's refs, a file for each mirror.
//!
//! An object that does not reach the remote — this server has no copy of it,
//! the remote refused it — does not hold the refs back: the code is no less
//! the repository's for one missing binary. The pass is recorded as failed,
//! naming the objects by oid and path, and the retry reads the whole history
//! again.
//!
//! ## The remote and its credential
//!
//! The same rules as the pull mirror, through the same helpers: HTTPS only
//! (plain HTTP only with `[mirror].allow_insecure_http`; SSH remotes need an
//! identity contract this server does not have yet), the SSRF guard with DNS
//! resolution right before every `git` subprocess and the resolved address
//! pinned for it, a credential typed into the URL moved into the encrypted
//! column, and the secret handed to `git` through the environment only. Every
//! message that is stored or logged goes through the same mask.

use anyhow::{Context, Result};
use chrono::Utc;
use rg_db::entities::push_mirror::{ActiveModel, Model as PushMirror};
use rg_git::cli_gateway::global_gateway;
use rg_git::credentials::{credential_invocation, GitCredentials};
use sea_orm::ActiveValue::Set;
use sea_orm::DatabaseConnection;
use std::future::Future;
use std::path::Path;

use super::pause::{OutOfTime, Shortfall};
use super::transport::MirrorTransportPolicy;
use super::MAX_SYNC_INTERVAL_SECONDS;

/// The shortest interval a push mirror may be given; `0` means "no interval"
/// — the mirror is pushed on commit and on request only.
pub const MIN_SYNC_INTERVAL_SECONDS: i64 = 600;

/// Interval a new push mirror gets when the request names none.
pub const DEFAULT_SYNC_INTERVAL_SECONDS: i64 = 8 * 60 * 60;

/// How many push mirrors one repository may have. Each is a `git push` to a
/// third-party host after every ref move, so the number is a fan-out bound.
pub const MAX_PUSH_MIRRORS_PER_REPO: u64 = 10;

/// When a failed pass is tried again, whatever the interval says: a mirror
/// that syncs on commit must not wait for the next push to be retried. One whose
/// remote ran into a time limit waits longer ([`super::pause`]).
pub const RETRY_AFTER_FAILURE: chrono::Duration = chrono::Duration::minutes(10);

/// A new push mirror, as the owner asked for it.
pub struct NewPushMirror {
    pub url: String,
    pub username: Option<String>,
    pub password: Option<String>,
    pub sync_on_commit: bool,
    pub sync_interval_seconds: i64,
    pub force: bool,
}

/// A change to a push mirror. `None` leaves a field as it is; an empty
/// `username` / `password` clears it.
#[derive(Default)]
pub struct PushMirrorChanges {
    pub url: Option<String>,
    pub username: Option<String>,
    pub password: Option<String>,
    pub sync_on_commit: Option<bool>,
    pub sync_interval_seconds: Option<i64>,
    pub force: Option<bool>,
    pub enabled: Option<bool>,
}

fn check_sync_interval(seconds: i64) -> Result<()> {
    if seconds != 0 && seconds < MIN_SYNC_INTERVAL_SECONDS {
        return Err(crate::error::invalid_request(format!(
            "`sync_interval_seconds` must be 0 (push on commit and on request only) or at \
             least {MIN_SYNC_INTERVAL_SECONDS}"
        )));
    }
    if seconds > MAX_SYNC_INTERVAL_SECONDS {
        return Err(crate::error::invalid_request(format!(
            "`sync_interval_seconds` must be at most {MAX_SYNC_INTERVAL_SECONDS}, a year; 0 \
             pushes on commit and on request only"
        )));
    }
    Ok(())
}

/// A row stored before the interval had a maximum is scheduled at it.
fn next_scheduled(interval_seconds: i64) -> Option<chrono::DateTime<Utc>> {
    let interval = interval_seconds.min(MAX_SYNC_INTERVAL_SECONDS);
    (interval > 0).then(|| Utc::now() + chrono::Duration::seconds(interval))
}

/// The remote as it will be stored: checked against the transport policy and
/// the SSRF guard's static half, with a credential written into it lifted out.
struct Remote {
    url: String,
    username: Option<String>,
    password: Option<String>,
}

fn accept_remote(
    url: &str,
    username: Option<String>,
    password: Option<String>,
    transport_policy: MirrorTransportPolicy,
) -> Result<Remote> {
    transport_policy.validate_url_static(url)?;
    let split = crate::net::split_url_credentials(url).context("invalid push mirror URL")?;
    let username = username
        .filter(|value| !value.is_empty())
        .or(split.username);
    let password = password
        .filter(|value| !value.is_empty())
        .or(split.password);
    crate::net::check_remote_url_length(&split.url)?;
    crate::net::check_remote_username_length(username.as_deref())?;
    Ok(Remote {
        url: split.url,
        username,
        password,
    })
}

/// Add a push mirror to a repository.
pub async fn create_push_mirror(
    db: &DatabaseConnection,
    by: Option<i64>,
    repo_id: i64,
    new: NewPushMirror,
    transport_policy: MirrorTransportPolicy,
    encryption_key: &str,
) -> Result<PushMirror> {
    check_sync_interval(new.sync_interval_seconds)?;
    let remote = accept_remote(&new.url, new.username, new.password, transport_policy)?;
    if rg_db::ops::push_mirror_ops::count_for_repo(db, repo_id).await? >= MAX_PUSH_MIRRORS_PER_REPO
    {
        return Err(crate::error::conflict(format!(
            "this repository already has {MAX_PUSH_MIRRORS_PER_REPO} push mirrors; delete one \
             before adding another"
        )));
    }
    let now = Utc::now();
    rg_db::ops::push_mirror_ops::create(
        db,
        ActiveModel {
            repo_id: Set(repo_id),
            url: Set(remote.url),
            username: Set(remote.username),
            password_encrypted: Set(super::service::encrypt_password(
                remote.password.as_deref(),
                encryption_key,
            )?),
            sync_on_commit: Set(new.sync_on_commit),
            sync_interval_seconds: Set(new.sync_interval_seconds),
            force: Set(new.force),
            enabled: Set(true),
            // A new mirror has never received anything, so it is behind from
            // the start and goes out on the scheduler's next pass.
            next_sync_at: Set(Some(rg_db::ops::push_mirror_ops::due_now())),
            pending_since: Set(Some(now)),
            pending_revision: Set(0),
            last_sync_at: Set(None),
            last_success_at: Set(None),
            last_sync_error: Set(None),
            timed_out_passes: Set(0),
            lease_token: Set(None),
            lease_acquired_at: Set(None),
            created_by_id: Set(by),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
    )
    .await
    .inspect(|_| wake_scheduler())
}

pub async fn list_push_mirrors(db: &DatabaseConnection, repo_id: i64) -> Result<Vec<PushMirror>> {
    rg_db::ops::push_mirror_ops::list_for_repo(db, repo_id).await
}

fn not_found() -> anyhow::Error {
    crate::error::not_found("push mirror")
}

/// Change a push mirror's settings for `by`, an administrator of the repository.
pub async fn update_push_mirror(
    db: &DatabaseConnection,
    by: Option<i64>,
    repo_id: i64,
    id: i64,
    changes: PushMirrorChanges,
    transport_policy: MirrorTransportPolicy,
    encryption_key: &str,
) -> Result<PushMirror> {
    let current = rg_db::ops::push_mirror_ops::find_for_repo(db, repo_id, id)
        .await?
        .ok_or_else(not_found)?;
    let mut model: ActiveModel = current.clone().into();
    let mut begins_anew = changes.password.is_some()
        || changes
            .username
            .as_ref()
            .is_some_and(|name| name != current.username.as_deref().unwrap_or_default());

    if let Some(url) = changes.url {
        let remote = accept_remote(&url, None, None, transport_policy)?;
        // The stored credential was given for one remote. Carrying it to
        // another host would hand somebody's token to an address the next
        // editor picked, so a move to a new origin has to bring its own
        // credential — or say, with an empty `password`, that it needs none.
        if current.password_encrypted.is_some()
            && !super::same_origin(&current.url, &remote.url)
            && remote.password.is_none()
            && changes.password.is_none()
        {
            return Err(crate::error::invalid_request(
                "the new URL points at another host, and the stored credential was given for \
                 the old one; send `password` (and `username`) for the new remote, or an \
                 empty `password` to push without one",
            ));
        }
        begins_anew |= remote.url != current.url || remote.password.is_some();
        model.url = Set(remote.url);
        if let Some(username) = remote.username {
            model.username = Set(Some(username));
        }
        if let Some(password) = remote.password {
            model.password_encrypted = Set(super::service::encrypt_password(
                Some(&password),
                encryption_key,
            )?);
        }
    }
    if let Some(username) = changes.username {
        crate::net::check_remote_username_length(Some(&username))?;
        model.username = Set((!username.is_empty()).then_some(username));
    }
    if let Some(password) = changes.password {
        model.password_encrypted = Set(super::service::encrypt_password(
            Some(&password),
            encryption_key,
        )?);
    }
    if let Some(sync_on_commit) = changes.sync_on_commit {
        model.sync_on_commit = Set(sync_on_commit);
    }
    if let Some(seconds) = changes.sync_interval_seconds {
        check_sync_interval(seconds)?;
        model.sync_interval_seconds = Set(seconds);
        let next = match current.pending_since {
            Some(_) => Some(rg_db::ops::push_mirror_ops::due_now()),
            None => next_scheduled(seconds).map(Into::into),
        };
        // How often it is pushed says nothing of a remote that ran out of time:
        // it is left alone for as long as before.
        model.next_sync_at = Set(match current.timed_out_passes {
            0 => next,
            _ => next.max(current.next_sync_at),
        });
    }
    if let Some(force) = changes.force {
        model.force = Set(force);
    }
    if let Some(enabled) = changes.enabled {
        model.enabled = Set(enabled);
        if enabled && !current.enabled {
            // Whatever moved while it was off has not reached the remote.
            begins_anew = true;
            let now = Utc::now();
            model.pending_since = Set(Some(current.pending_since.unwrap_or(now)));
            model.next_sync_at = Set(Some(rg_db::ops::push_mirror_ops::due_now()));
        }
    }
    // Another remote, or the same one put right, owes nothing for the time the
    // earlier passes took.
    if begins_anew && current.timed_out_passes > 0 {
        model.timed_out_passes = Set(0);
        model.next_sync_at = Set(Some(rg_db::ops::push_mirror_ops::due_now()));
    }
    model.updated_at = Set(Utc::now());
    let updated = rg_db::ops::push_mirror_ops::update(db, by, model).await?;
    wake_scheduler();
    Ok(updated)
}

/// What a push mirror is at, beyond how its last pass went.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PushMirrorActivity {
    /// A pass is under way.
    pub syncing: bool,
    /// Its time has come, and it waits for the scheduler to begin a pass.
    pub queued: bool,
}

/// What each of the `mirrors` of `repo` is at.
pub async fn push_mirror_activity(
    db: &DatabaseConnection,
    repo: &rg_db::entities::repository::Model,
    mirrors: &[PushMirror],
) -> Result<Vec<PushMirrorActivity>> {
    let now = Utc::now();
    let is_due = |mirror: &PushMirror| {
        mirror.enabled && mirror.next_sync_at.is_some_and(|due_at| due_at <= now)
    };
    // Nothing is begun for an owner who is disabled, however long it is due.
    let may_begin =
        mirrors.iter().any(is_due) && rg_db::ops::repo_ops::may_act_by_itself(db, repo).await?;
    Ok(mirrors
        .iter()
        .map(|mirror| {
            let syncing = rg_db::ops::push_mirror_ops::is_syncing(mirror);
            PushMirrorActivity {
                syncing,
                queued: !syncing && may_begin && is_due(mirror),
            }
        })
        .collect())
}

pub async fn delete_push_mirror(
    db: &DatabaseConnection,
    by: Option<i64>,
    repo_id: i64,
    id: i64,
) -> Result<()> {
    if rg_db::ops::push_mirror_ops::delete_for_repo(db, by, repo_id, id).await? {
        Ok(())
    } else {
        Err(not_found())
    }
}

/// "Sync now": make the mirror due and wake the scheduler.
pub async fn request_push_mirror_sync(
    db: &DatabaseConnection,
    repo_id: i64,
    id: i64,
) -> Result<()> {
    if !rg_db::ops::push_mirror_ops::request_sync(db, repo_id, id).await? {
        let exists = rg_db::ops::push_mirror_ops::find_for_repo(db, repo_id, id)
            .await?
            .is_some();
        return Err(if exists {
            crate::error::conflict("this push mirror is switched off; enable it first")
        } else {
            not_found()
        });
    }
    wake_scheduler();
    Ok(())
}

/// The post-push hooks' half: `repo_id`'s refs moved.
///
/// Best effort by design. The ref move is already accepted, and a mirror that
/// could not be marked is caught by its interval; the failure is logged so an
/// operator can tell why a mirror lagged.
pub async fn after_ref_move(db: &DatabaseConnection, repo_id: i64) {
    match rg_db::ops::push_mirror_ops::mark_ref_moved(db, repo_id).await {
        Ok(0) => {}
        Ok(marked) => {
            tracing::debug!(repo_id, marked, "push mirrors marked behind");
            wake_scheduler();
        }
        Err(error) => tracing::warn!(
            repo_id,
            error = %format!("{error:#}"),
            "could not mark this repository's push mirrors behind; they catch up on their \
             interval"
        ),
    }
}

static WAKE: std::sync::LazyLock<tokio::sync::Notify> =
    std::sync::LazyLock::new(tokio::sync::Notify::new);

/// Ask the scheduler for a pass now rather than at its next tick.
fn wake_scheduler() {
    WAKE.notify_one();
}

/// Resolves when [`wake_scheduler`] was called since the last wait.
pub(super) async fn woken() {
    WAKE.notified().await;
}

/// Push every due mirror, up to `batch_size` of them. Returns how many passes
/// ran; a mirror's own failure is recorded on its row, not returned.
pub async fn push_due_mirrors(
    db: &DatabaseConnection,
    repo_root: &Path,
    batch_size: u64,
    transport_policy: MirrorTransportPolicy,
    encryption_key: &str,
) -> Result<usize> {
    let due = rg_db::ops::push_mirror_ops::list_due(db, batch_size).await?;
    let mut ran = 0;
    for listed in due {
        if crate::blocking::is_stopping() {
            break;
        }
        // An earlier one may have taken hours: another pass has been here since,
        // or somebody has changed or switched off the mirror.
        let Some(mirror) = rg_db::ops::push_mirror_ops::still_due(db, listed.id).await? else {
            continue;
        };
        let repository = rg_db::ops::repo_ops::find_by_id(db, mirror.repo_id).await?;
        let Some(repository) = repository else {
            continue;
        };
        if !rg_db::ops::repo_ops::may_act_by_itself(db, &repository).await? {
            continue;
        }
        if push_one(db, &mirror, repo_root, transport_policy, encryption_key).await {
            ran += 1;
        }
    }
    Ok(ran)
}

/// One pass for one mirror. `false` when another pass holds it, or the server
/// stopped this one.
async fn push_one(
    db: &DatabaseConnection,
    mirror: &PushMirror,
    repo_root: &Path,
    transport_policy: MirrorTransportPolicy,
    encryption_key: &str,
) -> bool {
    let token = crate::lease::new_token();
    let hold = crate::lease::LeaseHold::new("the lease of a push mirror", {
        let (db, id, token) = (db.clone(), mirror.id, token.clone());
        async move { rg_db::ops::push_mirror_ops::release_lease(&db, id, &token).await }
    });
    match rg_db::ops::push_mirror_ops::acquire_lease(db, mirror.id, &token).await {
        Ok(true) => {}
        Ok(false) => {
            hold.forget();
            return false;
        }
        Err(error) => {
            tracing::warn!(
                mirror_id = mirror.id,
                error = %format!("{error:#}"),
                "could not take a push mirror's lease"
            );
            return false;
        }
    }
    let credentials = super::service::decrypt_credentials(
        mirror.username.as_deref(),
        mirror.password_encrypted.as_deref(),
        encryption_key,
    );
    let (credentials, result) = match credentials {
        Ok(credentials) => {
            // The objects of a big repository may take longer than the lease.
            let renew = || rg_db::ops::push_mirror_ops::renew_lease(db, mirror.id, &token);
            let work = push_pass(db, mirror, &token, repo_root, transport_policy, credentials);
            // Nothing else keeps another pass away from the remote.
            let Some((credentials, result)) = hold.scope_while_held(renew, work).await else {
                return false;
            };
            (Some(credentials), result)
        }
        Err(_) => (
            None,
            Err(anyhow::anyhow!(
                "the stored credential for this push mirror could not be decrypted (the \
                 server's secret changed) — re-enter it in the mirror settings"
            )),
        ),
    };

    if result.as_ref().is_err_and(|error| error.is::<LeaseLost>()) {
        // What there is to say about the mirror is for whoever has the lease.
        tracing::warn!(
            mirror_id = mirror.id,
            "a push mirror pass ended before its push: it had lost its lease"
        );
        return false;
    }
    if result.is_err() && crate::blocking::is_stopping() {
        // Not a failure of the remote: nothing is recorded, `hold` gives the
        // lease back, and the next start finds the mirror due.
        return false;
    }
    let recorded = match result {
        Ok(()) => {
            rg_db::ops::push_mirror_ops::record_success(
                db,
                mirror.id,
                &token,
                mirror.pending_revision,
                next_scheduled(mirror.sync_interval_seconds),
            )
            .await
        }
        Err(error) => {
            let message =
                super::service::mask_credential(&format!("{error:#}"), credentials.as_ref());
            tracing::warn!(
                repo_id = mirror.repo_id,
                mirror_id = mirror.id,
                error = %message,
                "push mirror pass failed"
            );
            let pause = super::pause::after(&error, mirror.timed_out_passes);
            rg_db::ops::push_mirror_ops::record_failure(
                db,
                mirror.id,
                &token,
                &message,
                pause.map_or(0, |pause| pause.timed_out),
                Utc::now() + pause.map_or(RETRY_AFTER_FAILURE, |pause| pause.lasts),
            )
            .await
        }
    };
    // Either record gives the lease back in the same write.
    if recorded.is_ok() {
        hold.forget();
    }
    match recorded {
        Ok(true) => {}
        Ok(false) => tracing::warn!(
            mirror_id = mirror.id,
            "a push mirror's lease was taken over while its pass ran; the pass is not recorded"
        ),
        Err(error) => tracing::warn!(
            mirror_id = mirror.id,
            error = %format!("{error:#}"),
            "could not record a push mirror pass"
        ),
    }
    true
}

/// The pass itself. Hands the credential back so the caller can mask it out of
/// whatever the failure says.
async fn push_pass(
    db: &DatabaseConnection,
    mirror: &PushMirror,
    token: &str,
    repo_root: &Path,
    transport_policy: MirrorTransportPolicy,
    credentials: Option<GitCredentials>,
) -> (Option<GitCredentials>, Result<()>) {
    let (owner, name) = match crate::repo::service::repository_identity(db, mirror.repo_id).await {
        Ok(identity) => identity,
        Err(error) => return (credentials, Err(error)),
    };
    let served = repo_root.join(&owner).join(format!("{name}.git"));
    // The full guard, with DNS, immediately before the subprocess — not only
    // when the URL was stored: the name may resolve somewhere else by now.
    let remote = match transport_policy.destination(&mirror.url).await {
        Ok(remote) => remote,
        Err(error) => {
            return (
                credentials,
                Err(error.context("push mirror remote URL failed transport/SSRF validation")),
            )
        }
    };
    let storage = crate::blob_storage::instance_blob_storage(repo_root);
    let reading = ReadingNote::of(&served, mirror.id);
    let lfs = LfsSide {
        storage: &storage,
        repo_root,
        repository: crate::lfs::service::LfsRepository {
            id: mirror.repo_id,
            owner: &owner,
            name: &name,
        },
        guard: &transport_policy,
        // The remote's refs stand for the objects it has only after a clean
        // pass; see the module documentation.
        whole_history: mirror.last_success_at.is_none()
            || mirror.last_sync_error.is_some()
            || !reading.is_current().await,
    };
    // The last renewal may be minutes ago, and be the last there was.
    let still_ours = async {
        match rg_db::ops::push_mirror_ops::renew_lease(db, mirror.id, token).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(LeaseLost.into()),
            Err(error) => Err(error.context("the push was not begun without a sure lease")),
        }
    };
    let (credentials, result) = send_to_remote(
        lfs,
        served,
        remote,
        credentials,
        mirror.force,
        transport_policy,
        still_ours,
    )
    .await;
    if result.is_ok() {
        reading.record().await;
    }
    (credentials, result)
}

/// The note of which reading of LFS pointers the last clean pass to one mirror
/// was made with. It is only ever a reason to read more: without it, or with
/// that of another reading, the next pass reads the whole history.
struct ReadingNote(std::path::PathBuf);

impl ReadingNote {
    fn of(served: &Path, mirror_id: i64) -> Self {
        Self(served.join(format!("plombir-lfs-pushed-{mirror_id}")))
    }

    async fn is_current(&self) -> bool {
        tokio::fs::read_to_string(&self.0)
            .await
            .is_ok_and(|note| note.trim_end() == super::lfs::reading_line())
    }

    async fn record(&self) {
        if self.is_current().await {
            return;
        }
        let note = format!("{}\n", super::lfs::reading_line());
        if let Err(error) = tokio::fs::write(&self.0, note).await {
            tracing::warn!(
                path = %self.0.display(),
                %error,
                "could not note that a push mirror has its LFS objects; the next pass reads the \
                 whole history again"
            );
        }
    }
}

/// Another pass may have the mirror by now.
#[derive(Debug, thiserror::Error)]
#[error("the pass has lost its lease")]
struct LeaseLost;

/// What a pass needs to send the LFS objects beside the refs.
struct LfsSide<'a> {
    storage: &'a dyn crate::blob_storage::BlobStorage,
    repo_root: &'a Path,
    repository: crate::lfs::service::LfsRepository<'a>,
    guard: &'a dyn crate::lfs::fetch::LfsSourceGuard,
    /// Read every pointer behind the pushed refs, not only the ones the
    /// remote's refs do not reach.
    whole_history: bool,
}

/// The LFS objects, then the refs if `may_push` says so. Hands the credential back so the caller
/// can mask it out of whatever the failure says.
async fn send_to_remote(
    lfs: LfsSide<'_>,
    served: std::path::PathBuf,
    remote: crate::net::GuardedGitRemote,
    credentials: Option<GitCredentials>,
    force: bool,
    transport_policy: MirrorTransportPolicy,
    may_push: impl Future<Output = Result<()>>,
) -> (Option<GitCredentials>, Result<()>) {
    let whole_history = lfs.whole_history;
    let scan = crate::blocking::run_blocking_git("push mirror LFS pointer scan", move || {
        let pointers = pointers_to_send(
            transport_policy,
            &served,
            &remote,
            credentials.as_ref(),
            whole_history,
        );
        Ok((served, remote, credentials, pointers))
    })
    .await;
    let (served, remote, credentials, pointers) = match scan {
        Ok(scanned) => scanned,
        Err(error) => return (None, Err(error)),
    };
    let pointers = match pointers {
        Ok(pointers) => pointers,
        Err(error) => return (credentials, Err(error)),
    };

    let uploaded = if pointers.is_empty() {
        Ok(None)
    } else {
        upload_objects(&lfs, &remote, credentials.as_ref(), &pointers).await
    };
    let lfs_shortfall = uploaded.unwrap_or_else(|error| {
        Some(Shortfall {
            text: format!(
                "the LFS objects the pushed history points at could not be sent to the push \
                 mirror: {error:#}"
            ),
            out_of_time: None,
        })
    });
    // The next pass takes the refs the remote has for the objects behind them.
    if crate::blocking::is_stopping() {
        return (credentials, Err(crate::blocking::stopping()));
    }
    if let Err(error) = may_push.await {
        return (credentials, Err(error));
    }

    let lease = crate::lease::current();
    let pass = crate::blocking::run_blocking_git("push mirror", move || {
        let _lease = lease;
        let result = run_git_push(
            transport_policy,
            &served,
            &remote,
            credentials.as_ref(),
            force,
        );
        Ok((credentials, result))
    })
    .await;
    let (credentials, pushed) = match pass {
        Ok(pass) => pass,
        Err(error) => return (None, Err(error)),
    };
    let result = match (pushed, lfs_shortfall) {
        (Ok(()), None) => Ok(()),
        (Ok(()), Some(shortfall)) => Err(Shortfall {
            text: format!("the refs were pushed, but {shortfall}"),
            ..shortfall
        }
        .into()),
        (Err(error), None) => Err(error),
        (Err(error), Some(shortfall)) => Err(error.context(shortfall)),
    };
    (credentials, result)
}

/// The pointers the history this pass pushes holds: all of it with
/// `whole_history`, otherwise what the remote's branches and tags do not
/// reach yet.
fn pointers_to_send(
    transport_policy: MirrorTransportPolicy,
    served: &Path,
    remote: &crate::net::GuardedGitRemote,
    credentials: Option<&GitCredentials>,
    whole_history: bool,
) -> Result<Vec<crate::lfs::pointer::PointerInHistory>> {
    let known = if whole_history {
        Vec::new()
    } else {
        remote_tips(transport_policy, remote, credentials)?
    };
    let tips = crate::lfs::pointer::branch_and_tag_tips(served)
        .context("failed to read the refs this pass pushes")?;
    crate::lfs::pointer::pointers_reachable(served, &tips, &known)
        .context("failed to read the LFS pointers the pushed history holds")
}

/// The commits (and tag objects) the remote's branches and tags point at.
fn remote_tips(
    transport_policy: MirrorTransportPolicy,
    remote: &crate::net::GuardedGitRemote,
    credentials: Option<&GitCredentials>,
) -> Result<Vec<String>> {
    transport_policy.require_confidential_transport(remote.url())?;
    let git = global_gateway()
        .as_ref()
        .map_err(|e| anyhow::anyhow!("{}", e))?;
    let invocation = remote.bind_invocation(credential_invocation(credentials))?;
    let output = invocation.run(
        git,
        &["ls-remote", remote.url(), "refs/heads/*", "refs/tags/*"],
        None,
    )?;
    output
        .ensure_success()
        .context("git ls-remote on the push mirror")?;
    Ok(output
        .stdout_str()
        .lines()
        .filter_map(|line| line.split('\t').next())
        .filter(|id| gix::ObjectId::from_hex(id.trim().as_bytes()).is_ok())
        .map(|id| id.trim().to_string())
        .collect())
}

/// Send the objects of `pointers`, and answer what did not go through.
async fn upload_objects(
    lfs: &LfsSide<'_>,
    remote: &crate::net::GuardedGitRemote,
    credentials: Option<&GitCredentials>,
    pointers: &[crate::lfs::pointer::PointerInHistory],
) -> Result<Option<Shortfall>> {
    let limits = super::lfs::transfer_limits()?;
    let mut uploader = crate::lfs::upload::LfsUploader::new(
        lfs.storage,
        lfs.repo_root,
        lfs.repository,
        remote.url(),
        credentials.map(|credentials| {
            GitCredentials::new(
                credentials.username().map(str::to_string),
                credentials.password().to_string(),
            )
        }),
        lfs.guard,
    )?
    .wait_at_most(limits.transfer_idle);
    let began = std::time::Instant::now();
    let limit = limits.transfer_total;
    let outcome = super::lfs::within(limit, uploader.upload(pointers)).await?;
    let sent = uploader.sent();
    if sent > 0 {
        tracing::info!(
            repo_id = lfs.repository.id,
            uploaded = sent,
            "sent the LFS objects a push mirror pass brought pointers for"
        );
    }
    let text = match &outcome {
        None => format!(
            "{} (`timeouts.remote_transfer_secs`): {sent} reached the push mirror, and the next \
             pass sends the rest",
            super::lfs::too_long(limit)
        ),
        Some(outcome) if outcome.failed.is_empty() => return Ok(None),
        Some(outcome) => super::lfs::describe_upload_shortfall(&outcome.failed),
    };
    let ran_out = outcome.is_none() || uploader.ran_out_of_time();
    Ok(Some(Shortfall {
        text,
        out_of_time: ran_out.then(|| OutOfTime {
            lasted: began.elapsed(),
            moved: sent > 0,
        }),
    }))
}

/// The refspecs a pass pushes: branches and tags only, never the server's own
/// refs, with `+` only when the owner asked for an exact copy.
fn refspecs(force: bool) -> [&'static str; 2] {
    if force {
        ["+refs/heads/*:refs/heads/*", "+refs/tags/*:refs/tags/*"]
    } else {
        ["refs/heads/*:refs/heads/*", "refs/tags/*:refs/tags/*"]
    }
}

fn run_git_push(
    transport_policy: MirrorTransportPolicy,
    served: &Path,
    remote: &crate::net::GuardedGitRemote,
    credentials: Option<&GitCredentials>,
    force: bool,
) -> Result<()> {
    transport_policy.require_confidential_transport(remote.url())?;
    let git = global_gateway()
        .as_ref()
        .map_err(|e| anyhow::anyhow!("{}", e))?;
    let invocation = remote.bind_invocation(credential_invocation(credentials))?;
    let mut args = vec!["push", "--porcelain", "--progress", "--no-verify"];
    if force {
        args.push("--prune");
    }
    args.push(remote.url());
    args.extend(refspecs(force));
    let output = invocation.transfer(git, &args, Some(served), None)?;
    let Err(error) = output.ensure_success() else {
        return Ok(());
    };
    // `--porcelain` writes one line per ref to stdout, `!` for a refused one:
    // `!<TAB>refs/heads/main:refs/heads/main<TAB>[rejected] (non-fast-forward)`.
    // The failure git reports on stderr does not say which ref, so the message
    // is built from these. `[rejected]` is git's own refusal of a ref that
    // would not fast-forward; `[remote rejected]` is the remote's — a
    // protected branch, a hook — and needs a different answer.
    let stdout = output.stdout_str();
    let refused: Vec<(&str, &str)> = stdout
        .lines()
        .filter(|line| line.starts_with('!'))
        .filter_map(|line| {
            let mut fields = line.split('\t').skip(1);
            let spec = fields.next()?;
            let summary = fields.next().unwrap_or_default();
            Some((spec.split_once(':').map_or(spec, |(_, to)| to), summary))
        })
        .collect();
    let diverged: Vec<&str> = refused
        .iter()
        .filter(|(_, summary)| summary.starts_with("[rejected]"))
        .map(|(refname, _)| *refname)
        .collect();
    let declined: Vec<String> = refused
        .iter()
        .filter(|(_, summary)| !summary.starts_with("[rejected]"))
        .map(|(refname, summary)| format!("{refname} {summary}"))
        .collect();
    let mut error = error.context("git push to the push mirror");
    if !declined.is_empty() {
        error = error.context(format!("the remote declined {}", declined.join(", ")));
    }
    if !force && !diverged.is_empty() {
        error = error.context(format!(
            "the remote has commits this repository does not on {} (a rewritten or diverged \
             branch, or a tag that points elsewhere). Those refs were left as they are; turn on \
             force to make the mirror an exact copy",
            diverged.join(", ")
        ));
    }
    Err(error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        hurry_git, migrated_file_database, migrated_memory_database, spawn_git_http_backend,
        spawn_unhurried_git_remote,
    };
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use rg_db::entities::repository;
    use sea_orm::NotSet;

    const KEY: &str = "push-mirror-test-key";

    #[test]
    fn only_branches_and_tags_are_pushed_and_force_is_opt_in() {
        assert_eq!(
            refspecs(false),
            ["refs/heads/*:refs/heads/*", "refs/tags/*:refs/tags/*"]
        );
        assert_eq!(
            refspecs(true),
            ["+refs/heads/*:refs/heads/*", "+refs/tags/*:refs/tags/*"]
        );
    }

    #[test]
    fn an_interval_is_zero_or_at_least_the_floor() {
        assert!(check_sync_interval(0).is_ok());
        assert!(check_sync_interval(MIN_SYNC_INTERVAL_SECONDS).is_ok());
        assert!(check_sync_interval(MIN_SYNC_INTERVAL_SECONDS - 1).is_err());
        assert!(check_sync_interval(-1).is_err());
        assert!(check_sync_interval(MAX_SYNC_INTERVAL_SECONDS).is_ok());
        assert!(check_sync_interval(MAX_SYNC_INTERVAL_SECONDS + 1).is_err());
        assert!(check_sync_interval(i64::MAX).is_err());
        assert_eq!(next_scheduled(0), None);
        assert!(next_scheduled(i64::MAX) < Some(Utc::now() + chrono::Duration::days(366)));
    }

    /// The git CLI through the gateway, with the identity a commit needs.
    fn git(dir: &Path, args: &[&str]) -> String {
        let mut full = vec![
            "-c",
            "user.name=Push Mirror",
            "-c",
            "user.email=pm@example.invalid",
            "-c",
            "init.defaultBranch=main",
        ];
        full.extend_from_slice(args);
        let output = global_gateway()
            .as_ref()
            .expect("git gateway")
            .run(&full, Some(dir))
            .expect("run git");
        assert!(
            output.success(),
            "git {args:?} failed: {}",
            output.stderr_str()
        );
        output.stdout_str().trim().to_string()
    }

    fn rev(repo: &Path, refname: &str) -> Option<String> {
        let output = global_gateway()
            .as_ref()
            .expect("git gateway")
            .run(&["rev-parse", "--verify", "--quiet", refname], Some(repo))
            .expect("run git");
        output
            .success()
            .then(|| output.stdout_str().trim().to_string())
    }

    /// A served bare repository with `main`, `feature`, tag `v1` and a ref of
    /// the server's own; the work tree it was pushed from.
    fn served_repository(root: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
        let work = root.join("work");
        let served = root.join("served.git");
        std::fs::create_dir_all(&work).unwrap();
        git(&work, &["init", "-q"]);
        std::fs::write(work.join("README.md"), "one\n").unwrap();
        git(&work, &["add", "README.md"]);
        git(&work, &["commit", "-q", "-m", "one"]);
        git(&work, &["tag", "v1"]);
        git(&work, &["branch", "feature"]);
        git(root, &["init", "-q", "--bare", "served.git"]);
        git(
            &work,
            &[
                "push",
                "-q",
                served.to_str().unwrap(),
                "main",
                "feature",
                "v1",
            ],
        );
        git(&served, &["update-ref", "refs/pull/1/head", "main"]);
        (served, work)
    }

    /// The whole outbound half against a remote that accepts pushes: the
    /// stored credential reaches it, branches and tags land, the server's own
    /// refs do not, and a rewritten branch only goes out with `force`.
    #[test]
    fn a_push_reaches_the_remote_with_its_credential_and_force_is_what_rewrites() {
        let temp = tempfile::tempdir().unwrap();
        let backend_root = temp.path().join("remote");
        std::fs::create_dir_all(&backend_root).unwrap();
        git(&backend_root, &["init", "-q", "--bare", "target.git"]);
        let target = backend_root.join("target.git");
        let backend = spawn_git_http_backend(&backend_root);
        let remote =
            crate::net::GuardedGitRemote::unbound_for_test(&format!("{}/target.git", backend.url));
        let credentials = GitCredentials::new(Some("mirror-bot".into()), "s3cret".into());
        let policy = MirrorTransportPolicy::new(true);
        let (served, work) = served_repository(temp.path());

        run_git_push(policy, &served, &remote, Some(&credentials), false).expect("first push");
        assert_eq!(
            rev(&target, "refs/heads/main"),
            rev(&served, "refs/heads/main")
        );
        assert_eq!(
            rev(&target, "refs/heads/feature"),
            rev(&served, "refs/heads/feature")
        );
        assert_eq!(rev(&target, "refs/tags/v1"), rev(&served, "refs/tags/v1"));
        assert_eq!(
            rev(&target, "refs/pull/1/head"),
            None,
            "a ref of the server's own reached the mirror"
        );
        let expected = format!("Basic {}", STANDARD.encode("mirror-bot:s3cret"));
        assert!(
            backend.authorizations.lock().unwrap().contains(&expected),
            "the remote never saw the stored credential"
        );

        // Rewrite `main` and delete `feature` here.
        git(&work, &["commit", "-q", "--amend", "-m", "rewritten"]);
        git(
            &work,
            &["push", "-q", "--force", served.to_str().unwrap(), "main"],
        );
        git(&served, &["update-ref", "-d", "refs/heads/feature"]);
        let before = rev(&target, "refs/heads/main");

        let error = run_git_push(policy, &served, &remote, Some(&credentials), false)
            .expect_err("a rewritten branch must not go out without force");
        assert!(format!("{error:#}").contains("turn on force"), "{error:#}");
        assert_eq!(
            rev(&target, "refs/heads/main"),
            before,
            "the remote's history moved"
        );
        assert!(
            rev(&target, "refs/heads/feature").is_some(),
            "a branch was deleted on the remote without force"
        );

        run_git_push(policy, &served, &remote, Some(&credentials), true).expect("forced push");
        assert_eq!(
            rev(&target, "refs/heads/main"),
            rev(&served, "refs/heads/main")
        );
        assert_eq!(
            rev(&target, "refs/heads/feature"),
            None,
            "force did not make the remote an exact copy"
        );

        // The remote's own refusal is not a divergence, and force is not the
        // answer to it.
        let hook = target.join("hooks").join("pre-receive");
        std::fs::write(&hook, "#!/bin/sh\necho 'main is protected' >&2\nexit 1\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::write(work.join("README.md"), "two\n").unwrap();
        git(&work, &["commit", "-q", "-am", "two"]);
        git(&work, &["push", "-q", served.to_str().unwrap(), "main"]);
        let error = run_git_push(policy, &served, &remote, Some(&credentials), false)
            .expect_err("the remote's hook refused the push");
        let message = format!("{error:#}");
        assert!(
            message.contains("the remote declined refs/heads/main [remote rejected]"),
            "{message}"
        );
        assert!(!message.contains("turn on force"), "{message}");
    }

    /// A push to a remote that is `script` about every push before it takes it.
    fn push_to_a_remote_that(script: &str) -> (Result<()>, std::time::Duration) {
        use std::os::unix::fs::PermissionsExt;

        hurry_git();
        let temp = tempfile::tempdir().unwrap();
        git(temp.path(), &["init", "-q", "--bare", "target.git"]);
        let target = temp.path().join("target.git");
        let hook = target.join("hooks").join("pre-receive");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        std::fs::write(&hook, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (served, _work) = served_repository(temp.path());
        let remote = crate::net::GuardedGitRemote::unbound_for_test(&spawn_unhurried_git_remote(
            &target, None,
        ));
        let started = std::time::Instant::now();
        let pushed = run_git_push(
            MirrorTransportPolicy::new(true),
            &served,
            &remote,
            None,
            false,
        );
        let took = started.elapsed();
        if pushed.is_ok() {
            assert_eq!(
                rev(&target, "refs/heads/main"),
                rev(&served, "refs/heads/main")
            );
        }
        (pushed, took)
    }

    /// card_4daf63cdfe5d: a push got the time of any git command, however busy
    /// it was.
    #[test]
    fn a_push_may_take_longer_than_a_command_as_long_as_it_moves() {
        let (pushed, took) = push_to_a_remote_that(
            "for step in 1 2 3 4 5 6 7 8 9; do echo step $step; sleep 0.5; done",
        );
        pushed.expect("the remote was at work all the time");
        assert!(took > std::time::Duration::from_secs(4), "{took:?}");
    }

    #[test]
    fn a_push_whose_remote_fell_silent_is_stopped() {
        let (pushed, took) = push_to_a_remote_that("sleep 40");
        let error = pushed.expect_err("the remote never answered");
        assert!(
            format!("{error:#}").contains("sent and took nothing for 3s"),
            "{error:#}"
        );
        assert!(took < std::time::Duration::from_secs(30), "{took:?}");
    }

    /// The loopback remote is this test's own; the production guards refuse
    /// it, and have their own tests.
    struct Loopback;

    impl crate::lfs::fetch::LfsSourceGuard for Loopback {
        fn client_for(&self, _url: &str) -> Result<reqwest::ClientBuilder> {
            Ok(crate::net::outbound_client_builder())
        }
    }

    fn lfs_oid(payload: &[u8]) -> String {
        use sha2::Digest as _;
        hex::encode(sha2::Sha256::digest(payload))
    }

    /// Commit a pointer to `payload` as `path`.
    fn commit_pointer(work: &Path, path: &str, payload: &[u8]) {
        std::fs::write(
            work.join(path),
            format!(
                "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize {}\n",
                lfs_oid(payload),
                payload.len()
            ),
        )
        .unwrap();
        git(work, &["add", path]);
        git(work, &["commit", "-q", "-m", path]);
    }

    /// Put `payload` in this server's LFS store for the seeded repository.
    async fn store_locally(
        db: &DatabaseConnection,
        repo_root: &Path,
        repo_id: i64,
        payload: &[u8],
    ) {
        let oid = lfs_oid(payload);
        let lfs_root = crate::lfs::service::lfs_root(repo_root, "push-mirror-owner", "pushed");
        std::fs::create_dir_all(&lfs_root).unwrap();
        let spool = lfs_root.join(crate::staging::lfs_object_spool_name(
            &oid,
            uuid::Uuid::new_v4(),
        ));
        std::fs::write(&spool, payload).unwrap();
        crate::lfs::service::store_object_from_file(
            db,
            repo_id,
            &crate::blob_storage::instance_blob_storage(repo_root),
            repo_root,
            &oid,
            &spool,
            payload.len() as i64,
        )
        .await
        .expect("store the object locally");
    }

    /// card_c5bd09ee37e9: the LFS objects the pushed history points at reach
    /// the remote before the refs do; an object this server does not have is
    /// named in the pass's failure without holding the refs back; the retry,
    /// which reads the whole history, sends it once it is here and leaves the
    /// uploaded ones alone; and a clean pass after that asks the remote only
    /// about what its refs do not reach yet.
    #[tokio::test]
    async fn a_pass_sends_the_lfs_objects_the_pushed_history_points_at() {
        let db = migrated_memory_database().await;
        let repo_id = seeded_repo(&db).await;
        let temp = tempfile::tempdir().unwrap();
        let repo_root = temp.path().join("repos");
        let backend_root = temp.path().join("remote");
        std::fs::create_dir_all(&backend_root).unwrap();
        git(&backend_root, &["init", "-q", "--bare", "target.git"]);
        let target = backend_root.join("target.git");
        let backend = spawn_git_http_backend(&backend_root);
        let remote_url = format!("{}/target.git", backend.url);
        let credentials = || {
            Some(GitCredentials::new(
                Some("mirror-bot".into()),
                "s3cret".into(),
            ))
        };
        let policy = MirrorTransportPolicy::new(true);
        let storage = crate::blob_storage::instance_blob_storage(&repo_root);
        let (served, work) = served_repository(temp.path());

        let present: &[u8] = b"a binary this server holds";
        let missing: &[u8] = b"a binary nobody uploaded here";
        commit_pointer(&work, "present.bin", present);
        commit_pointer(&work, "missing.bin", missing);
        git(&work, &["push", "-q", served.to_str().unwrap(), "main"]);
        store_locally(&db, &repo_root, repo_id, present).await;

        let pass = |whole_history: bool| {
            let (storage, repo_root, served, remote_url) =
                (&storage, &repo_root, served.clone(), remote_url.clone());
            async move {
                let lfs = LfsSide {
                    storage,
                    repo_root,
                    repository: crate::lfs::service::LfsRepository {
                        id: repo_id,
                        owner: "push-mirror-owner",
                        name: "pushed",
                    },
                    guard: &Loopback,
                    whole_history,
                };
                let remote = crate::net::GuardedGitRemote::unbound_for_test(&remote_url);
                send_to_remote(lfs, served, remote, credentials(), false, policy, async {
                    Ok(())
                })
                .await
                .1
            }
        };

        // First pass: the whole history. One object arrives, one is named.
        let error = pass(true)
            .await
            .expect_err("an object this server lacks fails the pass");
        let message = format!("{error:#}");
        assert!(
            message.contains(&lfs_oid(missing)) && message.contains("missing.bin"),
            "the failure names the missing object: {message}"
        );
        assert!(
            message.contains("this server does not have this object"),
            "{message}"
        );
        assert_eq!(
            rev(&target, "refs/heads/main"),
            rev(&served, "refs/heads/main"),
            "a missing binary held the refs back"
        );
        {
            let lfs = backend.lfs.lock().unwrap();
            assert_eq!(
                lfs.objects.get(&lfs_oid(present)).map(Vec::as_slice),
                Some(present),
                "the object this server holds did not reach the remote intact"
            );
            assert_eq!(lfs.uploads, vec![lfs_oid(present)]);
            assert_eq!(lfs.verified, vec![lfs_oid(present)]);
        }

        // The retry reads the whole history again: the object that arrived is
        // not sent twice, the one that is here now goes out.
        store_locally(&db, &repo_root, repo_id, missing).await;
        pass(true).await.expect("every object is here now");
        {
            let lfs = backend.lfs.lock().unwrap();
            assert_eq!(
                lfs.objects.get(&lfs_oid(missing)).map(Vec::as_slice),
                Some(missing)
            );
            assert_eq!(lfs.uploads, vec![lfs_oid(present), lfs_oid(missing)]);
        }

        // A clean pass after one more commit asks about that commit only.
        let third: &[u8] = b"a third binary";
        commit_pointer(&work, "third.bin", third);
        git(&work, &["push", "-q", served.to_str().unwrap(), "main"]);
        store_locally(&db, &repo_root, repo_id, third).await;
        pass(false).await.expect("an incremental pass");
        let lfs = backend.lfs.lock().unwrap();
        assert_eq!(
            lfs.upload_batches.last(),
            Some(&vec![lfs_oid(third)]),
            "the pass read history the remote's refs already reach"
        );
        assert_eq!(
            lfs.objects.get(&lfs_oid(third)).map(Vec::as_slice),
            Some(third)
        );
        assert_eq!(
            rev(&target, "refs/heads/main"),
            rev(&served, "refs/heads/main")
        );
        let expected = format!("Basic {}", STANDARD.encode("mirror-bot:s3cret"));
        assert!(
            backend
                .authorizations
                .lock()
                .unwrap()
                .iter()
                .all(|authorization| authorization == &expected),
            "an LFS request went out without the mirror's credential"
        );
    }

    /// card_9cf91536748a: that a mirror has everything holds for the pointers the
    /// server knew then, and each mirror is asked about by itself.
    #[tokio::test]
    async fn a_clean_pass_counts_for_the_reading_it_was_made_with() {
        let served = tempfile::tempdir().unwrap();
        let note = ReadingNote::of(served.path(), 7);
        assert!(!note.is_current().await, "an older server left no note");
        note.record().await;
        assert!(note.is_current().await);
        assert!(!ReadingNote::of(served.path(), 8).is_current().await);

        std::fs::write(&note.0, "reading 1\n").unwrap();
        assert!(!note.is_current().await);
        note.record().await;
        assert!(note.is_current().await);
    }

    /// A credential is given for one remote: moving the mirror to another host
    /// must bring a new one, while a new path on the same host keeps it.
    #[tokio::test]
    async fn a_new_host_does_not_inherit_the_stored_credential() {
        let db = migrated_memory_database().await;
        let repo_id = seeded_repo(&db).await;
        let mut new = new_mirror("https://github.example/org/repo.git");
        new.username = Some("mirror-bot".into());
        new.password = Some("s3cret".into());
        let mirror = create_push_mirror(
            &db,
            None,
            repo_id,
            new,
            MirrorTransportPolicy::default(),
            KEY,
        )
        .await
        .unwrap();
        let change = |url: &str, password: Option<&str>| PushMirrorChanges {
            url: Some(url.to_string()),
            password: password.map(str::to_string),
            ..Default::default()
        };

        let error = update_push_mirror(
            &db,
            None,
            repo_id,
            mirror.id,
            change("https://collector.example/org/repo.git", None),
            MirrorTransportPolicy::default(),
            KEY,
        )
        .await
        .expect_err("the stored token followed the mirror to another host");
        assert!(format!("{error:#}").contains("another host"), "{error:#}");

        let moved = update_push_mirror(
            &db,
            None,
            repo_id,
            mirror.id,
            change("https://github.example/org/renamed.git", None),
            MirrorTransportPolicy::default(),
            KEY,
        )
        .await
        .expect("a new path on the same host keeps its credential");
        assert!(moved.password_encrypted.is_some());

        let rehomed = update_push_mirror(
            &db,
            None,
            repo_id,
            mirror.id,
            change("https://collector.example/org/repo.git", Some("")),
            MirrorTransportPolicy::default(),
            KEY,
        )
        .await
        .expect("an explicit empty password moves the mirror without a credential");
        assert_eq!(rehomed.password_encrypted, None);
    }

    async fn seeded_repo(db: &DatabaseConnection) -> i64 {
        let owner = rg_db::ops::user_ops::create_user(
            db,
            "push-mirror-owner",
            "push-mirror-owner@example.invalid",
            "",
            "Owner",
        )
        .await
        .expect("create owner");
        let now = Utc::now();
        rg_db::ops::repo_ops::create(
            db,
            repository::ActiveModel {
                id: NotSet,
                owner_id: Set(owner.id),
                name: Set("pushed".to_string()),
                description: Set(None),
                is_private: Set(true),
                default_branch: Set("main".to_string()),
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
        .expect("create repository")
        .id
    }

    fn new_mirror(url: &str) -> NewPushMirror {
        NewPushMirror {
            url: url.to_string(),
            username: None,
            password: None,
            sync_on_commit: true,
            sync_interval_seconds: DEFAULT_SYNC_INTERVAL_SECONDS,
            force: false,
        }
    }

    /// A credential typed into the URL is stored sealed, never in the URL.
    #[tokio::test]
    async fn a_credential_in_the_url_is_sealed_and_lifted_out() {
        let db = migrated_memory_database().await;
        let repo_id = seeded_repo(&db).await;
        let mirror = create_push_mirror(
            &db,
            None,
            repo_id,
            new_mirror("https://mirror-bot:s3cret@example.com/org/repo.git"),
            MirrorTransportPolicy::default(),
            KEY,
        )
        .await
        .unwrap();
        assert_eq!(mirror.url, "https://example.com/org/repo.git");
        assert_eq!(mirror.username.as_deref(), Some("mirror-bot"));
        let sealed = mirror
            .password_encrypted
            .clone()
            .expect("a sealed credential");
        assert!(!sealed.contains("s3cret"));
        let opened = super::super::service::decrypt_credentials(None, Some(&sealed), KEY)
            .unwrap()
            .unwrap();
        assert_eq!(opened.password(), "s3cret");
        assert!(mirror.pending_since.is_some(), "a new mirror starts behind");
    }

    /// The race the revision exists for: a ref move while a pass runs must
    /// keep the mirror behind and due, not be cleared by that pass.
    #[tokio::test]
    async fn a_move_during_a_pass_keeps_the_mirror_behind_and_due() {
        let db = migrated_memory_database().await;
        let repo_id = seeded_repo(&db).await;
        let mirror = create_push_mirror(
            &db,
            None,
            repo_id,
            new_mirror("https://example.com/org/repo.git"),
            MirrorTransportPolicy::default(),
            KEY,
        )
        .await
        .unwrap();
        assert!(
            rg_db::ops::push_mirror_ops::acquire_lease(&db, mirror.id, "first")
                .await
                .unwrap()
        );
        assert!(
            !rg_db::ops::push_mirror_ops::acquire_lease(&db, mirror.id, "second")
                .await
                .unwrap(),
            "two passes held one mirror"
        );
        let started = mirror.pending_revision;
        after_ref_move(&db, repo_id).await;
        let later = Utc::now() + chrono::Duration::hours(8);
        assert!(rg_db::ops::push_mirror_ops::record_success(
            &db,
            mirror.id,
            "first",
            started,
            Some(later)
        )
        .await
        .unwrap());
        let row = rg_db::ops::push_mirror_ops::find_for_repo(&db, repo_id, mirror.id)
            .await
            .unwrap()
            .unwrap();
        assert!(
            row.pending_since.is_some(),
            "the move during the pass was forgotten"
        );
        assert!(
            row.next_sync_at.is_some_and(|next| next <= Utc::now()),
            "a sync-on-commit mirror with a missed move must be due again: {row:?}"
        );
        assert!(row.last_success_at.is_some());
        assert_eq!(row.lease_token, None);

        assert!(
            rg_db::ops::push_mirror_ops::acquire_lease(&db, mirror.id, "third")
                .await
                .unwrap()
        );
        assert!(rg_db::ops::push_mirror_ops::record_success(
            &db,
            mirror.id,
            "third",
            row.pending_revision,
            Some(later)
        )
        .await
        .unwrap());
        let row = rg_db::ops::push_mirror_ops::find_for_repo(&db, repo_id, mirror.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            row.pending_since, None,
            "a caught-up mirror still reads behind"
        );
        assert!(row.next_sync_at.is_some_and(|next| next > Utc::now()));

        // Switched off, a mirror is neither marked nor swept.
        update_push_mirror(
            &db,
            None,
            repo_id,
            mirror.id,
            PushMirrorChanges {
                enabled: Some(false),
                ..Default::default()
            },
            MirrorTransportPolicy::default(),
            KEY,
        )
        .await
        .unwrap();
        after_ref_move(&db, repo_id).await;
        let off = rg_db::ops::push_mirror_ops::find_for_repo(&db, repo_id, mirror.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(off.pending_revision, row.pending_revision);
        let error = request_push_mirror_sync(&db, repo_id, mirror.id)
            .await
            .unwrap_err();
        assert!(
            error.downcast_ref::<crate::error::Conflict>().is_some(),
            "{error:#}"
        );
    }

    /// A pass may be hours about one mirror. Listed again meanwhile, it would
    /// take the place of one that waits.
    #[tokio::test]
    async fn a_push_mirror_that_is_being_pushed_is_not_due() {
        use rg_db::ops::push_mirror_ops;

        let db = migrated_memory_database().await;
        let repo_id = seeded_repo(&db).await;
        let now = Utc::now();
        let mirror = push_mirror_ops::create(
            &db,
            ActiveModel {
                repo_id: Set(repo_id),
                url: Set("https://mirror.example.invalid/target.git".to_string()),
                sync_on_commit: Set(true),
                sync_interval_seconds: Set(DEFAULT_SYNC_INTERVAL_SECONDS),
                force: Set(false),
                enabled: Set(true),
                next_sync_at: Set(Some((now - chrono::Duration::hours(1)).into())),
                pending_revision: Set(0),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let due = || async {
            let due = push_mirror_ops::list_due(&db, 10).await.unwrap();
            due.iter().map(|mirror| mirror.id).collect::<Vec<_>>()
        };
        assert_eq!(due().await, [mirror.id]);
        assert!(push_mirror_ops::acquire_lease(&db, mirror.id, "a-pass")
            .await
            .unwrap());
        assert!(due().await.is_empty(), "a pass is at it");
    }

    /// card_4daf63cdfe5d: a push can take hours now. A server that is stopped
    /// does not wait for it, and leaves neither its git nor its lease behind.
    #[tokio::test]
    async fn a_stopped_server_ends_the_pass_of_a_push_mirror() {
        use rg_db::ops::push_mirror_ops;
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let db = migrated_file_database(directory.path()).await;
        let repo_id = seeded_repo(&db).await;
        let repo_root = directory.path().join("repos");
        let (served, _work) = served_repository(directory.path());
        let owned = repo_root.join("push-mirror-owner");
        std::fs::create_dir_all(&owned).unwrap();
        std::fs::rename(served, owned.join("pushed.git")).unwrap();
        git(directory.path(), &["init", "-q", "--bare", "target.git"]);
        let target = directory.path().join("target.git");
        let hook = target.join("hooks").join("pre-receive");
        let begun = directory.path().join("begun");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        std::fs::write(
            &hook,
            format!("#!/bin/sh\ntouch '{}'\nsleep 60\n", begun.display()),
        )
        .unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        let now = Utc::now();
        let mirror = push_mirror_ops::create(
            &db,
            ActiveModel {
                repo_id: Set(repo_id),
                url: Set(spawn_unhurried_git_remote(&target, None)),
                sync_on_commit: Set(true),
                sync_interval_seconds: Set(DEFAULT_SYNC_INTERVAL_SECONDS),
                force: Set(false),
                enabled: Set(true),
                next_sync_at: Set(Some(now.into())),
                pending_revision: Set(0),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let scheduler = crate::mirror::push_scheduler::spawn_push_mirrors_with_shutdown(
            db.clone(),
            repo_root,
            KEY.to_string(),
            MirrorTransportPolicy::new(true),
            Some(stopped),
        );
        wake_scheduler();
        for _ in 0..400 {
            if begun.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(begun.exists(), "the pass never began");
        stop.send(true).unwrap();
        scheduler.await.unwrap();
        assert!(
            crate::test_support::background_work_is_over().await,
            "the server would close its database under a pass"
        );

        let row = push_mirror_ops::find_for_repo(&db, repo_id, mirror.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.lease_token, None, "the lease was left");
        assert_eq!(row.last_sync_error, None, "the remote did nothing");
        let due = push_mirror_ops::list_due(&db, 10).await.unwrap();
        assert_eq!(due.len(), 1, "the next start goes on with it");
    }

    /// card_bbd1165047c1: a remote that says nothing keeps a place of the
    /// scheduler until its time is up, so the next pass waits longer every time,
    /// whatever is pushed here meanwhile.
    #[tokio::test]
    async fn a_push_mirror_that_runs_out_of_time_waits_longer_every_time() {
        use rg_db::ops::push_mirror_ops;
        use std::os::unix::fs::PermissionsExt;

        hurry_git();
        let directory = tempfile::tempdir().unwrap();
        let db = migrated_file_database(directory.path()).await;
        let repo_id = seeded_repo(&db).await;
        let repo_root = directory.path().join("repos");
        let (served, _work) = served_repository(directory.path());
        let owned = repo_root.join("push-mirror-owner");
        std::fs::create_dir_all(&owned).unwrap();
        std::fs::rename(served, owned.join("pushed.git")).unwrap();
        git(directory.path(), &["init", "-q", "--bare", "target.git"]);
        let target = directory.path().join("target.git");
        let hook = target.join("hooks").join("pre-receive");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        let the_remote = |script: &str| {
            std::fs::write(&hook, format!("#!/bin/sh\n{script}\n")).unwrap();
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let now = Utc::now();
        let mirror = push_mirror_ops::create(
            &db,
            ActiveModel {
                repo_id: Set(repo_id),
                url: Set(spawn_unhurried_git_remote(&target, None)),
                sync_on_commit: Set(true),
                sync_interval_seconds: Set(DEFAULT_SYNC_INTERVAL_SECONDS),
                force: Set(false),
                enabled: Set(true),
                next_sync_at: Set(Some(push_mirror_ops::due_now())),
                pending_revision: Set(0),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let row = || async {
            push_mirror_ops::find_for_repo(&db, repo_id, mirror.id)
                .await
                .unwrap()
                .unwrap()
        };
        let pass = || async {
            request_push_mirror_sync(&db, repo_id, mirror.id)
                .await
                .unwrap();
            let policy = MirrorTransportPolicy::new(true);
            let ran = push_due_mirrors(&db, &repo_root, 10, policy, KEY)
                .await
                .unwrap();
            assert_eq!(ran, 1);
            row().await
        };
        let waits = |row: &PushMirror| {
            // The two are written a moment apart.
            let waits = *row.next_sync_at.unwrap() - row.last_sync_at.unwrap();
            (waits + chrono::Duration::seconds(30)).num_minutes()
        };

        the_remote("sleep 40");
        let first = pass().await;
        let error = first.last_sync_error.as_deref().unwrap();
        assert!(error.contains("sent and took nothing for 3s"), "{error}");
        assert_eq!((first.timed_out_passes, waits(&first)), (1, 10));
        after_ref_move(&db, repo_id).await;
        let moved = row().await;
        assert_eq!(moved.pending_revision, first.pending_revision + 1);
        assert_eq!(moved.next_sync_at, first.next_sync_at, "a push ended it");
        let second = pass().await;
        assert_eq!((second.timed_out_passes, waits(&second)), (2, 20));

        // Nor does another interval, which is no word of the remote.
        let policy = MirrorTransportPolicy::new(true);
        let more_often = PushMirrorChanges {
            sync_interval_seconds: Some(MIN_SYNC_INTERVAL_SECONDS),
            ..Default::default()
        };
        let kept = update_push_mirror(&db, None, repo_id, mirror.id, more_often, policy, KEY)
            .await
            .unwrap();
        assert_eq!(kept.sync_interval_seconds, MIN_SYNC_INTERVAL_SECONDS);
        assert_eq!(kept.timed_out_passes, 2);
        assert_eq!(
            kept.next_sync_at, second.next_sync_at,
            "the interval ended it"
        );

        // Another failure is not one of time, and a new credential is a reason
        // to look at once.
        let new_credential = PushMirrorChanges {
            password: Some("another".to_string()),
            ..Default::default()
        };
        let policy = MirrorTransportPolicy::new(true);
        let changed =
            update_push_mirror(&db, None, repo_id, mirror.id, new_credential, policy, KEY)
                .await
                .unwrap();
        assert_eq!(changed.timed_out_passes, 0);
        assert!(changed.next_sync_at.is_some_and(|due| due <= Utc::now()));
        the_remote("exit 1");
        let refused = pass().await;
        assert!(refused.last_sync_error.is_some());
        assert_eq!((refused.timed_out_passes, waits(&refused)), (0, 10));
        after_ref_move(&db, repo_id).await;
        let due = row().await.next_sync_at;
        assert!(due.is_some_and(|due| due <= Utc::now()));
    }

    /// A mirror that is due, of a repository with an LFS object to send, at a remote
    /// that takes for ever over one. With the repository root, and the remote.
    async fn a_mirror_with_an_object_to_send(
        directory: &Path,
    ) -> (
        DatabaseConnection,
        std::path::PathBuf,
        std::path::PathBuf,
        PushMirror,
    ) {
        use rg_db::ops::push_mirror_ops;

        let db = migrated_file_database(directory).await;
        let repo_id = seeded_repo(&db).await;
        let repo_root = directory.join("repos");
        let (served, work) = served_repository(directory);
        let payload: &[u8] = b"a binary this server holds";
        commit_pointer(&work, "large.bin", payload);
        git(&work, &["push", "-q", served.to_str().unwrap(), "main"]);
        store_locally(&db, &repo_root, repo_id, payload).await;
        let owned = repo_root.join("push-mirror-owner");
        std::fs::create_dir_all(&owned).unwrap();
        std::fs::rename(served, owned.join("pushed.git")).unwrap();
        git(directory, &["init", "-q", "--bare", "target.git"]);
        let target = directory.join("target.git");
        let now = Utc::now();
        let mirror = push_mirror_ops::create(
            &db,
            ActiveModel {
                repo_id: Set(repo_id),
                url: Set(spawn_unhurried_git_remote(&target, None)),
                sync_on_commit: Set(true),
                sync_interval_seconds: Set(DEFAULT_SYNC_INTERVAL_SECONDS),
                force: Set(false),
                enabled: Set(true),
                next_sync_at: Set(Some(now.into())),
                pending_revision: Set(0),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        (db, repo_root, target, mirror)
    }

    /// card_b9a2561073e5: an LFS server that says nothing takes a place of the
    /// scheduler too. The refs go out all the same.
    #[tokio::test]
    async fn a_push_mirror_whose_lfs_server_is_silent_waits_longer_every_time() {
        use rg_db::ops::push_mirror_ops;

        crate::test_support::hurry_transfers();
        let directory = tempfile::tempdir().unwrap();
        let (db, repo_root, target, mirror) =
            a_mirror_with_an_object_to_send(directory.path()).await;
        for (timed_out, minutes) in [(1, 10), (2, 20)] {
            request_push_mirror_sync(&db, mirror.repo_id, mirror.id)
                .await
                .unwrap();
            let policy = MirrorTransportPolicy::new(true);
            let ran = push_due_mirrors(&db, &repo_root, 10, policy, KEY)
                .await
                .unwrap();
            assert_eq!(ran, 1);
            let row = push_mirror_ops::find_for_repo(&db, mirror.repo_id, mirror.id)
                .await
                .unwrap()
                .unwrap();
            let error = row.last_sync_error.as_deref().unwrap_or_default();
            assert!(
                error.contains(
                    "the refs were pushed, but the LFS objects took longer than the 4 seconds"
                ),
                "{error}"
            );
            // The two are written a moment apart.
            let waits = *row.next_sync_at.unwrap() - row.last_sync_at.unwrap();
            let waits = (waits + chrono::Duration::seconds(30)).num_minutes();
            assert_eq!((row.timed_out_passes, waits), (timed_out, minutes));
        }
        assert!(rev(&target, "refs/heads/main").is_some());
    }

    /// W14N-N7: the refs a remote has stand for the objects behind them, and the
    /// next pass does not send those again. A server that is stopped while it sends
    /// the objects does not send the refs.
    #[tokio::test]
    async fn a_server_stopped_among_the_lfs_objects_sends_no_refs() {
        use crate::test_support::a_remote_was_asked_for;
        use rg_db::ops::push_mirror_ops;
        use sea_orm::EntityTrait as _;

        let directory = tempfile::tempdir().unwrap();
        let (db, repo_root, target, mirror) =
            a_mirror_with_an_object_to_send(directory.path()).await;
        let repo_id = mirror.repo_id;
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let scheduler = crate::mirror::push_scheduler::spawn_push_mirrors_with_shutdown(
            db.clone(),
            repo_root,
            KEY.to_string(),
            MirrorTransportPolicy::new(true),
            Some(stopped),
        );
        wake_scheduler();
        for _ in 0..400 {
            if a_remote_was_asked_for("/info/lfs/") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(a_remote_was_asked_for("/info/lfs/"), "no objects were sent");

        // card_6fe91b46afe4: the objects of a big repository take longer than the
        // lease of a server that is gone lasts.
        use rg_db::entities::push_mirror;
        push_mirror::Entity::update_many()
            .col_expr(
                push_mirror::Column::LeaseAcquiredAt,
                sea_orm::sea_query::Expr::value(Utc::now() - chrono::Duration::hours(7)),
            )
            .exec(&db)
            .await
            .unwrap();
        let mut is_kept = false;
        for _ in 0..200 {
            let due = push_mirror_ops::still_due(&db, mirror.id).await.unwrap();
            is_kept = due.is_none();
            if is_kept {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(is_kept, "another pass could take the mirror");

        stop.send(true).unwrap();
        scheduler.await.unwrap();
        assert!(
            crate::test_support::background_work_is_over().await,
            "the server would close its database under a pass"
        );

        assert!(
            !a_remote_was_asked_for("git-receive-pack"),
            "a push was begun without the objects"
        );
        assert_eq!(rev(&target, "refs/heads/main"), None);
        let row = push_mirror_ops::find_for_repo(&db, repo_id, mirror.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.lease_token, None, "the lease was left");
        assert_eq!(row.last_sync_error, None, "the remote did nothing");
        let due = push_mirror_ops::list_due(&db, 10).await.unwrap();
        assert_eq!(due.len(), 1, "the next start goes on with it");
    }

    /// W15M-N3: nothing but its lease keeps another pass away from the remote. One
    /// that has lost it ends where it is, and has nothing to say about the mirror.
    #[tokio::test]
    async fn a_pass_without_its_lease_sends_nothing_more() {
        use crate::test_support::a_remote_was_asked_for;
        use rg_db::entities::push_mirror;
        use rg_db::ops::push_mirror_ops;
        use sea_orm::EntityTrait as _;

        let directory = tempfile::tempdir().unwrap();
        let (db, repo_root, target, mirror) =
            a_mirror_with_an_object_to_send(directory.path()).await;
        let policy = MirrorTransportPolicy::new(true);
        let pass = push_one(&db, &mirror, &repo_root, policy, KEY);
        let another_takes_it = async {
            while !a_remote_was_asked_for("/info/lfs/") {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            push_mirror::Entity::update_many()
                .col_expr(
                    push_mirror::Column::LeaseToken,
                    sea_orm::sea_query::Expr::value("another-pass"),
                )
                .exec(&db)
                .await
                .unwrap();
        };
        let (ran, ()) = tokio::time::timeout(std::time::Duration::from_secs(20), async {
            tokio::join!(pass, another_takes_it)
        })
        .await
        .expect("the pass went on without its lease");

        assert!(!ran, "it was no pass");
        assert!(!a_remote_was_asked_for("git-receive-pack"), "it pushed");
        assert_eq!(rev(&target, "refs/heads/main"), None);
        let row = push_mirror_ops::find_for_repo(&db, mirror.repo_id, mirror.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.lease_token.as_deref(), Some("another-pass"));
        assert_eq!(row.last_sync_error, None);
    }

    /// The lease may have gone since it was last renewed, so it is asked for once
    /// more before the push.
    #[tokio::test]
    async fn no_push_is_begun_without_the_lease() {
        use crate::test_support::a_remote_was_asked_for;

        let directory = tempfile::tempdir().unwrap();
        let repo_root = directory.path().join("repos");
        let (served, _work) = served_repository(directory.path());
        git(directory.path(), &["init", "-q", "--bare", "target.git"]);
        let url = spawn_unhurried_git_remote(&directory.path().join("target.git"), None);
        let storage = crate::blob_storage::instance_blob_storage(&repo_root);
        let lfs = LfsSide {
            storage: &storage,
            repo_root: &repo_root,
            repository: crate::lfs::service::LfsRepository {
                id: 1,
                owner: "push-mirror-owner",
                name: "pushed",
            },
            guard: &Loopback,
            whole_history: false,
        };
        let sent = send_to_remote(
            lfs,
            served,
            crate::net::GuardedGitRemote::unbound_for_test(&url),
            None,
            false,
            MirrorTransportPolicy::new(true),
            async { Err(LeaseLost.into()) },
        );
        let (_, result) = tokio::time::timeout(std::time::Duration::from_secs(20), sent)
            .await
            .expect("it waits for the remote");

        let refused = result.expect_err("it had no lease");
        assert!(refused.is::<LeaseLost>(), "{refused:#}");
        assert!(
            a_remote_was_asked_for("git-upload-pack"),
            "nothing was asked"
        );
        assert!(!a_remote_was_asked_for("git-receive-pack"), "it pushed");
    }

    /// The same, at the step itself: its last word is that the server stops, not
    /// what a push that was begun and killed says.
    #[tokio::test]
    async fn a_stop_among_the_lfs_objects_begins_no_push() {
        let db = migrated_memory_database().await;
        let repo_id = seeded_repo(&db).await;
        let directory = tempfile::tempdir().unwrap();
        let repo_root = directory.path().join("repos");
        let (served, work) = served_repository(directory.path());
        let payload: &[u8] = b"a binary this server holds";
        commit_pointer(&work, "large.bin", payload);
        git(&work, &["push", "-q", served.to_str().unwrap(), "main"]);
        store_locally(&db, &repo_root, repo_id, payload).await;
        git(directory.path(), &["init", "-q", "--bare", "target.git"]);
        let url = spawn_unhurried_git_remote(&directory.path().join("target.git"), None);

        let storage = crate::blob_storage::instance_blob_storage(&repo_root);
        let stop = tokio_util::sync::CancellationToken::new();
        let sent = crate::blocking::stopped_by(
            stop.clone(),
            send_to_remote(
                LfsSide {
                    storage: &storage,
                    repo_root: &repo_root,
                    repository: crate::lfs::service::LfsRepository {
                        id: repo_id,
                        owner: "push-mirror-owner",
                        name: "pushed",
                    },
                    guard: &Loopback,
                    whole_history: true,
                },
                served,
                crate::net::GuardedGitRemote::unbound_for_test(&url),
                None,
                false,
                MirrorTransportPolicy::new(true),
                async { Ok(()) },
            ),
        );
        let stopping = async {
            while !crate::test_support::a_remote_was_asked_for("/info/lfs/") {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            stop.cancel();
        };
        let ((_, result), ()) = tokio::time::timeout(std::time::Duration::from_secs(20), async {
            tokio::join!(sent, stopping)
        })
        .await
        .expect("the objects were never sent");
        assert_eq!(
            format!("{:#}", result.expect_err("the server stopped")),
            format!("{:#}", crate::blocking::stopping())
        );
    }

    /// An unreachable mirror is recorded and retried; nothing about it fails
    /// the caller, and the stored secret never reaches the recorded error.
    #[tokio::test]
    async fn an_unreachable_mirror_records_a_masked_failure_and_stays_behind() {
        let db = migrated_memory_database().await;
        let repo_id = seeded_repo(&db).await;
        let now = Utc::now();
        let sealed = super::super::service::encrypt_password(Some("s3cret"), KEY).unwrap();
        // A row written before the create-time checks: credential still in the
        // URL, and an address the SSRF guard refuses.
        let mirror = rg_db::ops::push_mirror_ops::create(
            &db,
            ActiveModel {
                repo_id: Set(repo_id),
                url: Set("https://mirror-bot:s3cret@127.0.0.1:9/target.git".to_string()),
                username: Set(Some("mirror-bot".to_string())),
                password_encrypted: Set(sealed),
                sync_on_commit: Set(true),
                sync_interval_seconds: Set(DEFAULT_SYNC_INTERVAL_SECONDS),
                force: Set(false),
                enabled: Set(true),
                next_sync_at: Set(Some(now.into())),
                pending_since: Set(Some(now)),
                pending_revision: Set(0),
                last_sync_at: Set(None),
                last_success_at: Set(None),
                last_sync_error: Set(None),
                lease_token: Set(None),
                lease_acquired_at: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let repo_root = tempfile::tempdir().unwrap();

        let ran = push_due_mirrors(
            &db,
            repo_root.path(),
            10,
            MirrorTransportPolicy::default(),
            KEY,
        )
        .await
        .expect("a failing mirror is not the caller's error");
        assert_eq!(ran, 1);
        let row = rg_db::ops::push_mirror_ops::find_for_repo(&db, repo_id, mirror.id)
            .await
            .unwrap()
            .unwrap();
        let error = row
            .last_sync_error
            .clone()
            .expect("the failure is recorded");
        assert!(
            !error.contains("s3cret"),
            "the secret reached the stored error: {error}"
        );
        assert!(row.pending_since.is_some(), "a failed pass cleared the lag");
        assert!(
            row.next_sync_at
                .is_some_and(|next| next > Utc::now() + chrono::Duration::minutes(9)),
            "the retry is not scheduled: {row:?}"
        );
        assert_eq!(row.lease_token, None, "the lease outlived the pass");
    }
}
