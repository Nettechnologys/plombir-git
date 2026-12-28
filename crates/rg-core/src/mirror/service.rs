//! Mirror service — business logic for repository mirroring.
//!
//! Supports creating a mirror of an external Git repository, periodic
//! sync via cron-like scheduling, and manual sync triggers.
//!
//! ## The remote's credential
//!
//! `mirrors.password_encrypted` holds the password/token for the upstream
//! remote. It is AES-256-GCM ciphertext, keyed the same way as every other
//! secret at rest in Plombir Git (`derive_key(encryption_key)` — see
//! `crate::auth::encryption`), and it is decrypted for exactly the duration of
//! one sync. That is why every entry point here takes `encryption_key`.
//!
//! On the way to `git` the plaintext travels through the **environment**, never
//! through argv and never through the remote URL: argv is world-readable on a
//! shared box (`ps`), and a URL with credentials in it is what git writes
//! verbatim into `.git/config` on disk. See
//! [`rg_git::credentials::credential_invocation`], which the import pipeline
//! shares — both carry a secret to a user-supplied remote.
//!
//! ## A credential typed into the URL
//!
//! `https://user:token@host/repo.git` puts the same secret in `mirrors.url`,
//! which is a plaintext column — past the encryption `password_encrypted`
//! provides, and back out through `MirrorResponse.url` and
//! `last_sync_error`. So the credential is taken out of the URL on the way in
//! ([`crate::net::split_url_credentials`]) and put where it belongs: the login
//! in `username`, the secret in `password_encrypted`. Rows written before that
//! are converted at startup by
//! [`crate::mirror::service::lift_legacy_url_credentials`], and
//! `mask_credential` is the last net in front of anything persisted or logged.
//!
//! ## What clients see
//!
//! A pass fetches into a private clone (`<repo_root>/<repo_id>.mirror`), and
//! nothing serves that directory. The repository clients clone, browse and
//! pull is `<owner>/<name>.git`, so a pass ends by publishing the clone's
//! branches and tags into it (`publish_mirrored_refs`). Until that existed a
//! mirror reported `status=active` with a fresh `last_sync_at` while every
//! clone of it got whatever the repository held before the mirror was set up
//! — usually nothing (card_df2f1f187e5a).
//!
//! The upstream is authoritative for `refs/heads/*` and `refs/tags/*`. Like a
//! pull mirror on GitHub or Gitea, the repository is not a place to push to:
//! the next pass force-updates every branch and tag to the upstream's, and
//! removes the ones the upstream does not have — so nothing else may write
//! them while the mirror is on: pushes, web edits and merges are refused
//! (`write_guard`, card_97a2c0209056). The server's own refs (fork scratch
//! refs, merge-queue groups) are outside both and are left alone. The branches
//! a pass moves get the hooks that keep derived data in step — open pull
//! requests' head SHAs, auto-merge and the merge queue — but not the ones a
//! push announces (`PostPushContext::spawn_for_mirror_pass`, card_dbc5a1debb0a).

use super::transport::MirrorTransportPolicy;
use super::MAX_SYNC_INTERVAL_SECONDS;
use crate::operation_lock::{self, OperationLock, Subject};
use crate::push_hooks::PostPushContext;
use anyhow::{Context, Result};
use chrono::Utc;
use rg_db::entities::mirror::{
    ActiveModel, Model as Mirror, STATUS_ACTIVE, STATUS_ERROR, STATUS_INACTIVE,
};
use rg_db::entities::repository;
use rg_git::cli_gateway::global_gateway;
use rg_git::credentials::{credential_invocation, GitCredentials};
use rg_git::maintenance::discard_unfinished_objects;
use rg_git::protocol::receive_pack::RefUpdate;
use sea_orm::ActiveValue::Set;
use sea_orm::{DatabaseConnection, EntityTrait};
use std::path::Path;
use std::time::Duration;

/// The shortest sync interval a mirror may be given.
///
/// Chosen to match the scheduler's own polling granularity rather than the
/// hour the settings form offers: a mirror cannot be refreshed more often than
/// the sweep runs, so anything below this is a number the server could not
/// honour anyway — while an hour-long floor in the API would forbid legitimate
/// frequent mirroring that the form simply does not offer.
pub const MIN_SYNC_INTERVAL_SECONDS: i64 = 60;

/// The plaintext credential limit. Its sealed form fits MySQL `TEXT`.
pub const MAX_MIRROR_PASSWORD_BYTES: usize = 4_096;

/// Reject an interval the scheduler cannot turn into a schedule.
///
/// `next_sync_at` is written as `now + sync_interval_seconds` and
/// [`rg_db::ops::mirror_ops::list_due_sync`] selects on `next_sync_at <= now`,
/// so a zero or negative interval makes the row *permanently* due: every tick
/// of the sweep picks it up, every tick spawns a `git fetch` against a
/// third-party host, and the pass moves the schedule forward by nothing at all.
/// A handful of such rows also fills the sweep's batch, so correctly configured
/// mirrors never reach the queue behind them (card_3d4c7b8b27c8).
///
/// `MirrorSyncConfig::validate` already refuses `poll_interval_secs = 0` for
/// exactly this reason — but that guards the knob an instance admin edits in a
/// config file, while this one is set over HTTP by any repository owner.
fn check_sync_interval(seconds: i64) -> Result<()> {
    if seconds < MIN_SYNC_INTERVAL_SECONDS {
        return Err(crate::error::invalid_request(format!(
            "`sync_interval_seconds` must be at least {MIN_SYNC_INTERVAL_SECONDS} (a zero or \
             negative interval is a busy loop, not a schedule, and the sweep cannot refresh a \
             mirror more often than it runs); set `status` to `{STATUS_INACTIVE}` to switch this \
             mirror off"
        )));
    }
    if seconds > MAX_SYNC_INTERVAL_SECONDS {
        return Err(crate::error::invalid_request(format!(
            "`sync_interval_seconds` must be at most {MAX_SYNC_INTERVAL_SECONDS}, a year; set \
             `status` to `{STATUS_INACTIVE}` to switch this mirror off"
        )));
    }
    Ok(())
}

/// The interval a pass actually schedules by — the limits again, on the way out.
///
/// [`check_sync_interval`] stops a bad interval from being *written*, but a row
/// stored before that check existed — or written by any future path that
/// forgets it — would still compute `now + 0` and stay permanently due, which
/// is the whole failure. One too long has no date to be due at. The pass is
/// where the schedule is set, so this is the last place that can guarantee a
/// mirror leaves its own selection.
fn effective_sync_interval(mirror: &Mirror) -> i64 {
    let interval = mirror
        .sync_interval_seconds
        .clamp(MIN_SYNC_INTERVAL_SECONDS, MAX_SYNC_INTERVAL_SECONDS);
    if interval != mirror.sync_interval_seconds {
        tracing::warn!(
            repo_id = mirror.repo_id,
            mirror_id = mirror.id,
            stored = mirror.sync_interval_seconds,
            used = interval,
            "this mirror's stored sync interval is outside the limits; scheduling the next pass \
             at the nearest interval allowed"
        );
    }
    interval
}

/// Create a new mirror for a repository.
///
/// `password` is the plaintext credential as the operator typed it; it is
/// encrypted here and never stored as given. An empty string means "no
/// credential", the same as `None`.
///
/// A credential written into `url` itself is lifted out into the same two
/// fields, so it is stored the same way wherever it was typed. An explicit
/// `username` / `password` wins over the URL's — the form is the place the
/// operator meant it, and the URL is the place they pasted it.
#[allow(clippy::too_many_arguments)]
pub async fn create_mirror(
    db: &DatabaseConnection,
    by: Option<i64>,
    repo_id: i64,
    url: String,
    username: Option<String>,
    password: Option<String>,
    sync_interval_seconds: i64,
    transport_policy: MirrorTransportPolicy,
    encryption_key: &str,
) -> Result<Mirror> {
    // Ensure the repository exists
    let repo = repository::Entity::find_by_id(repo_id)
        .one(db)
        .await
        .context("check repo exists")?;
    if repo.is_none() {
        return Err(crate::error::not_found("repository"));
    }

    check_sync_interval(sync_interval_seconds)?;

    // Reject an obviously-internal / non-git-transport remote at registration
    // for immediate operator feedback; sync re-checks with DNS resolution.
    transport_policy.validate_url_static(&url)?;

    // Take a credential out of the URL before anything stores it. `url` is a
    // plaintext column; `password_encrypted` is not.
    let remote = crate::net::split_url_credentials(&url).context("invalid mirror URL")?;
    let url = remote.url;
    let username = username
        .filter(|value| !value.is_empty())
        .or(remote.username);
    let password = password
        .filter(|value| !value.is_empty())
        .or(remote.password);
    crate::net::check_remote_url_length(&url)?;
    crate::net::check_remote_username_length(username.as_deref())?;

    // Check for existing mirror. This read is the fast path only — the row can
    // still appear between here and the insert below, which is why the insert
    // classifies its own failure rather than trusting this answer.
    if rg_db::ops::mirror_ops::find_by_repo_id(db, repo_id)
        .await?
        .is_some()
    {
        return Err(mirror_already_exists());
    }

    let now = Utc::now();
    let next_sync = now + chrono::Duration::seconds(sync_interval_seconds);

    let model = ActiveModel {
        repo_id: Set(repo_id),
        url: Set(url),
        username: Set(username),
        password_encrypted: Set(encrypt_password(password.as_deref(), encryption_key)?),
        sync_interval_seconds: Set(sync_interval_seconds),
        next_sync_at: Set(Some(next_sync.into())),
        last_sync_at: Set(None),
        last_sync_error: Set(None),
        timed_out_passes: Set(0),
        status: Set(STATUS_ACTIVE.to_string()),
        created_by_id: Set(by),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    };

    // Losing the `UNIQUE(mirrors.repo_id)` race is the same outcome the read
    // above reports, reached a moment later: someone else registered the mirror
    // first. That is the caller's answer, not a server fault. Only that one
    // loss is folded — a foreign-key failure or a database outage stays an
    // error, because telling a client to fix a request that was never the
    // problem is exactly the misattribution this costs.
    match rg_db::ops::mirror_ops::create(db, model).await {
        Err(error) if rg_db::is_unique_violation_anyhow(&error) => Err(mirror_already_exists()),
        created => created,
    }
}

/// The one answer both the pre-read and the losing insert give, so a caller
/// cannot tell which of the two noticed. Carries no constraint or `db:` text —
/// this message reaches the client verbatim.
///
/// A `Conflict`, not an `InvalidRequest`: the request named a real repository
/// and a valid remote, and the only thing wrong with it is that this repository
/// already has a mirror. Nothing the caller can edit fixes that — deleting the
/// existing mirror does — which is what separates 409 from 400 here.
fn mirror_already_exists() -> anyhow::Error {
    crate::error::conflict("mirror already exists for this repository")
}

/// Get mirror for a repository.
pub async fn get_mirror(db: &DatabaseConnection, repo_id: i64) -> Result<Option<Mirror>> {
    rg_db::ops::mirror_ops::find_by_repo_id(db, repo_id).await
}

/// Whether a pass is at the mirror of a repository.
///
/// A pass writes its outcome and then gives its lease back. So whoever wants both
/// asks this first: a mirror read after a `false` has the outcome on it.
pub async fn is_syncing(db: &DatabaseConnection, repo_id: i64) -> Result<bool> {
    let stale_before = Utc::now() - rg_db::ops::mirror_ops::SYNC_LEASE_STALE_AFTER;
    let lease = rg_db::ops::mirror_ops::sync_lease_in_flight(db, repo_id, stale_before).await?;
    Ok(lease.is_some())
}

/// Update mirror settings.
///
/// `password` follows the same rule as on create: plaintext in, ciphertext
/// stored. An explicit empty string clears the stored credential — without it
/// there would be no way to take a credential back off a mirror short of
/// deleting the whole row.
#[allow(clippy::too_many_arguments)]
pub async fn update_mirror(
    db: &DatabaseConnection,
    by: Option<i64>,
    repo_id: i64,
    url: Option<String>,
    username: Option<String>,
    password: Option<String>,
    sync_interval_seconds: Option<i64>,
    status: Option<String>,
    transport_policy: MirrorTransportPolicy,
    encryption_key: &str,
) -> Result<Mirror> {
    update_mirror_after_read(
        db,
        by,
        repo_id,
        url,
        username,
        password,
        sync_interval_seconds,
        status,
        transport_policy,
        encryption_key,
        || std::future::ready(Ok(())),
    )
    .await
}

/// Testable boundary between the repository-scoped read and conditional write.
#[allow(clippy::too_many_arguments)]
async fn update_mirror_after_read<F, Fut>(
    db: &DatabaseConnection,
    by: Option<i64>,
    repo_id: i64,
    url: Option<String>,
    username: Option<String>,
    password: Option<String>,
    sync_interval_seconds: Option<i64>,
    status: Option<String>,
    transport_policy: MirrorTransportPolicy,
    encryption_key: &str,
    after_read: F,
) -> Result<Mirror>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    if let Some(seconds) = sync_interval_seconds {
        check_sync_interval(seconds)?;
    }

    let existing = rg_db::ops::mirror_ops::find_by_repo_id(db, repo_id)
        .await?
        .ok_or_else(|| crate::error::not_found("mirror"))?;

    // Validate the effective remote on every PATCH, not only when `url` is in
    // the body. A row written before this policy may still be `http://`; letting
    // an interval-only or credential-only update succeed would preserve that
    // unsafe configuration and, in the credential case, attach a fresh secret
    // to it. The sync boundary also refuses the row, but request-time feedback
    // is what tells the operator how to repair it.
    transport_policy.validate_url_static(url.as_deref().unwrap_or(&existing.url))?;

    let mut updated_url = None;
    let mut updated_username = None;
    let mut updated_password_plain = None;
    if let Some(v) = url {
        // …and the same split, for the same reason. Whatever the URL carried is
        // written to the credential fields first, so an explicit `username` /
        // `password` in this same request still overwrites it below.
        let remote = crate::net::split_url_credentials(&v).context("invalid mirror URL")?;
        crate::net::check_remote_url_length(&remote.url)?;
        updated_url = Some(remote.url);
        if let Some(lifted) = remote.username {
            updated_username = Some(Some(lifted));
        }
        if let Some(lifted) = remote.password {
            updated_password_plain = Some(lifted);
        }
    }
    if let Some(v) = username {
        // Empty means none, the same way it does for the password: the settings
        // form sends every field it displays on every save, so a username the
        // operator deleted arrives as `""` and has to reach the column as NULL
        // rather than as an empty name nothing can tell apart from one.
        updated_username = Some(Some(v).filter(|v| !v.is_empty()));
    }
    if let Some(v) = password {
        updated_password_plain = Some(v);
    }
    // The stored credential was given for one remote, and the next pass hands
    // it to whatever `url` names. Changing the URL is a writer's right while
    // the credential may be an admin's token, so a move to another origin has
    // to bring its own credential — or say, with an empty `password`, that it
    // needs none. The same rule push mirrors keep (`push::update_push_mirror`).
    if let Some(new_url) = updated_url.as_deref() {
        if existing.password_encrypted.is_some()
            && updated_password_plain.is_none()
            && !super::same_origin(&existing.url, new_url)
        {
            return Err(crate::error::invalid_request(
                "the new URL points at another host, and the stored credential was given for \
                 the old one; send `password` (and `username`) for the new remote, or an \
                 empty `password` to sync without one",
            ));
        }
    }
    crate::net::check_remote_username_length(updated_username.as_ref().and_then(Option::as_deref))?;
    let updated_password = updated_password_plain
        .as_deref()
        .map(|value| encrypt_password(Some(value), encryption_key))
        .transpose()?;
    let updated_status = if let Some(v) = status {
        // The half of `status` a caller owns is the switch, and a switch has
        // two positions. `error` is the sweep's to write and `last_sync_error`
        // is where the reason lives, so accepting it here would let a caller
        // describe a pass that never happened; anything else is a typo that
        // would otherwise be stored verbatim and silently read as "switched
        // on" by every later sweep.
        if v != STATUS_ACTIVE && v != STATUS_INACTIVE {
            return Err(crate::error::invalid_request(format!(
                "`status` is the mirror's on/off switch and accepts \
                 `{STATUS_ACTIVE}` or `{STATUS_INACTIVE}`; the outcome of the \
                 last sync is reported in `status`/`last_sync_error` and is not \
                 settable"
            )));
        }
        Some(v)
    } else {
        None
    };

    after_read().await?;
    rg_db::ops::mirror_ops::update_settings(
        db,
        by,
        existing.id,
        updated_url,
        updated_username,
        updated_password,
        sync_interval_seconds,
        updated_status,
        Utc::now(),
    )
    .await?
    .ok_or_else(|| crate::error::not_found("mirror"))
}

/// Delete a mirror, and with it the clone it owns on disk.
///
/// The lookup and the `DELETE` are two statements, so a concurrent delete can
/// empty the row out from under this one; zero rows reports `not_found` rather
/// than confirming a deletion this call did not perform.
///
/// ## The bytes
///
/// The row is metadata *for* `<repo_root>/<repo_id>.mirror` — a full clone of a
/// third-party upstream, the largest thing a repository owns after its own Git
/// tree. Deleting the row alone left it on disk forever: no sweep anywhere walks
/// the filesystem, and the directory is named after a `repo_id` no later
/// namespace ever collides with, so nothing would find it again. Worse, the next
/// mirror configured on this repository inherited it: `run_sync_pass` branches
/// on whether `HEAD` exists, found the orphan, and ran `git fetch` — which
/// takes its remote from the inherited clone's own config, not from the new
/// `mirrors.url`. The new remote was never contacted, while the row reported
/// `status=active` with a fresh `last_sync_at`, and the SSRF guard cleared a URL
/// `git` never dialled (`card_8ee32201d626`).
///
/// So the same cross-store shape the repository's deletion uses: rename the
/// directory aside, mutate the row, remove the tombstone only once the row is
/// gone, and move the directory back if the row will not move. A tombstone that
/// cannot be removed is reported as an error rather than folded into the `204` —
/// bytes still on disk are not a completed deletion.
///
/// ## The pass in flight
///
/// A mirror pass owns that directory by absolute path for as long as its `git`
/// subprocess runs, so this refuses while the sync lease is held, exactly as
/// `ensure_repository_deletion_is_quiescent` does for the repository. The early
/// read is the cheap half — it costs no staging;
/// [`rg_db::ops::mirror_ops::delete_by_id_unless_syncing`] is the load-bearing
/// one, repeating the read inside the transaction that removes the row.
///
/// The lease says nothing of a git whose server was killed: the next server gives
/// it away. So the clone is taken as well ([`take_clone`]), until it is gone.
pub async fn delete_mirror(
    db: &DatabaseConnection,
    by: Option<i64>,
    repo_id: i64,
    repo_root: &Path,
) -> Result<()> {
    use rg_db::ops::mirror_ops::{MirrorRetirement, SYNC_LEASE_STALE_AFTER};

    let mirror = rg_db::ops::mirror_ops::find_by_repo_id(db, repo_id)
        .await?
        .ok_or_else(|| crate::error::not_found("mirror"))?;

    if rg_db::ops::mirror_ops::sync_lease_in_flight(
        db,
        repo_id,
        Utc::now() - SYNC_LEASE_STALE_AFTER,
    )
    .await
    .context("failed to check for a mirror sync in flight before deleting the mirror")?
    .is_some()
    {
        return Err(mirror_sync_in_flight());
    }

    let clone = take_clone(repo_root, repo_id, mirror_sync_in_flight).await?;
    let deletion = crate::storage_work::recorded(async {
        let deletion_id = uuid::Uuid::new_v4().simple().to_string();
        // The clone directory leaves the live namespace by rename, and a rename is
        // only reversible by a process that lives to reverse it. The journal is what
        // makes it reversible by the *next* process instead: declared before the
        // move, marked when the row is gone, and dropped by whichever ending this
        // call reaches. Without it a `SIGKILL` here leaves a live mirror row whose
        // clone is sitting one name away.
        let journal = crate::deletion_recovery::journal_at(repo_root);
        let planned = crate::repo::service::plan_repository_filesystem_directories(
            vec![crate::repo::service::RepositoryFilesystemDirectory {
                live: mirror_clone_path(repo_root, repo_id),
                kind: "mirror clone directory",
                hint: crate::platform::fs::REPO_ROOT_HINT,
            }],
            repo_id,
            &deletion_id,
        )?;
        crate::deletion_recovery::open(
            &journal,
            &deletion_id,
            "mirror clone directory",
            crate::repo::service::planned_filesystem_journal(&planned)?,
        )
        .await?;

        let staged =
            match crate::repo::service::stage_repository_filesystem_directories(planned, repo_id) {
                Ok(staged) => staged,
                Err(error) => {
                    if !crate::deletion_recovery::left_bytes_behind(&error) {
                        crate::deletion_recovery::close(&journal, &deletion_id).await;
                    }
                    return Err(error);
                }
            };

        let retirement = rg_db::ops::mirror_ops::delete_by_id_unless_syncing(
            db,
            by,
            mirror.id,
            repo_id,
            Utc::now() - SYNC_LEASE_STALE_AFTER,
        )
        .await;
        let abandon =
            async |staged: &[crate::repo::service::StagedRepositoryFilesystemDirectory]| {
                if crate::repo::service::restore_repository_filesystem_directories(staged, repo_id)
                {
                    crate::deletion_recovery::close(&journal, &deletion_id).await;
                }
            };
        let retirement = match retirement {
            Ok(retirement) => retirement,
            Err(error) => {
                abandon(&staged).await;
                return Err(error);
            }
        };
        match retirement {
            MirrorRetirement::Deleted => {}
            MirrorRetirement::NotFound => {
                abandon(&staged).await;
                return Err(crate::error::not_found("mirror"));
            }
            MirrorRetirement::MirrorSyncInFlight => {
                abandon(&staged).await;
                return Err(mirror_sync_in_flight());
            }
        }

        // The row is gone, so the tombstone may be destroyed rather than put back.
        // Reported but not fatal for the same reason as everywhere else this marker
        // is written: see `StagedPackageVersion::retire`.
        let mut cleanup_error =
            match crate::deletion_recovery::mark_committed(&journal, &deletion_id).await {
                Ok(()) => None,
                Err(error) => {
                    tracing::warn!(
                        repo_id,
                        error = %format!("{error:#}"),
                        "mirror row is deleted, but the deletion could not be marked committed"
                    );
                    Some(error)
                }
            };
        if let Err(error) =
            crate::repo::service::retire_repository_filesystem_directories(staged, repo_id)
        {
            cleanup_error.get_or_insert(error);
        }
        // Closed only when the clone directory is actually gone — see
        // `StagedPackageVersion::retire`.
        if cleanup_error.is_none() {
            crate::deletion_recovery::close(&journal, &deletion_id).await;
        }
        cleanup_error.map_or(Ok(()), Err)
    });
    clone.scope(deletion).await
}

/// The refusal both sync-in-flight checks give, so a caller cannot tell which of
/// the two noticed — the early one that costs no staging, or the one inside the
/// transaction that removes the row.
fn mirror_sync_in_flight() -> anyhow::Error {
    crate::error::conflict(
        "this mirror is syncing right now; wait for that pass to finish before deleting it",
    )
}

/// The full clone a mirror keeps on disk, under the repository root.
///
/// Keyed by `repo_id` rather than by `<namespace>/<name>`, so it survives a
/// rename and a transfer without moving. Exported because it is repository-owned
/// storage exactly like the LFS and legacy release-asset roots: whoever retires
/// a repository has to retire this directory with it
/// ([`crate::repo::service::delete_repo`]), and a copy of the `format!` string
/// in the deletion path is a copy that can drift.
pub fn mirror_clone_path(repo_root: &Path, repo_id: i64) -> std::path::PathBuf {
    repo_root.join(format!("{repo_id}.mirror"))
}

/// The repository whose [`mirror_clone_path`] `path` is.
pub(crate) fn repository_of_clone(path: &Path) -> Option<i64> {
    let name = path.file_name()?.to_str()?;
    name.strip_suffix(".mirror")?.parse().ok()
}

/// Take the clone of the mirror of `repo_id`, in order to move or delete it, or
/// refuse with `in_flight` while somebody is at it.
///
/// That can be a git that nobody waits for any more: it holds the lock on after
/// its server was killed. Were the clone taken from under it, it would write to
/// what is being deleted, or make the clone anew when the deletion is over.
pub(crate) async fn take_clone(
    repo_root: &Path,
    repo_id: i64,
    in_flight: impl FnOnce() -> anyhow::Error,
) -> Result<operation_lock::OperationLock> {
    operation_lock::take(repo_root, Subject::MirrorClone(repo_id))
        .await
        .map_err(|error| operation_lock::refused_as(error, in_flight))
}

/// Why a call to [`sync_mirror`] did or did not spend a `git` subprocess.
///
/// A `bool` used to carry this, and it stopped being enough once a refusal could
/// mean three different things — "switched off", "its repository is gone" and
/// "another pass holds it" are three different answers for the operator and only
/// one of them is repaired by touching the mirror.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncOutcome {
    /// A pass ran. Whether it succeeded is recorded on the row.
    Ran,
    /// The operator has this mirror switched off.
    SwitchedOff,
    /// The mirror is of a personal repository whose owner is disabled.
    OwnerDisabled,
    /// The repository that owns the mirror has been deleted.
    RepositoryGone,
    /// The mirror itself has been deleted since this pass was selected.
    MirrorGone,
    /// Another pass holds this mirror's sync lease right now.
    AlreadySyncing,
}

/// Sync a single mirror: clone (first time) or fetch (subsequent).
///
/// The guard tests for *switched off* and nothing else. It used to require
/// `status == "active"`, which made it refuse exactly the mirrors this function
/// had itself marked [`STATUS_ERROR`] on the previous pass — a broken mirror
/// could then never be repaired by a later sync, because no later sync would
/// run (card_770723efaa96). A failed pass is a reason to retry, not a reason to
/// stop.
///
/// ## The lease
///
/// A pass selected before `delete_repo` may still hold the old mirror model
/// after its row and repository have retired. A pass that ran anyway would
/// `git clone` the whole upstream straight back into the directory the deletion
/// just retired — bytes nothing owns, with no sweep that walks the filesystem
/// to find them again (card_374998ffebc1). `list_due_sync` keeps rows for
/// already-deleted repositories out of the sweep's selection as a defensive
/// fallback; this function also checks the repository before `git`.
///
/// Re-reading is not enough, because the pass does not end at the check. `git
/// clone --mirror` runs for minutes, writing to the absolute path it was handed,
/// and a deletion that starts in that window retires the directory *underneath*
/// a live subprocess which then re-creates it (card_a1f2a20281af). No column of
/// `mirrors` distinguishes "a pass is running" from "a pass finished an hour
/// ago" — `last_sync_at` is written after the fact — so the pass declares itself
/// instead: [`rg_db::ops::mirror_ops::bid_for_sync_lease`] takes a lease that
/// covers the whole subprocess and verifies the repository's lifecycle under the
/// same transaction, and `delete_repo` reads it and backs off retryably.
pub async fn sync_mirror(
    db: &DatabaseConnection,
    mirror: &Mirror,
    repo_root: &Path,
    transport_policy: MirrorTransportPolicy,
    encryption_key: &str,
    storage_limits: &crate::storage_quota::StorageLimits,
    hooks: Option<&PostPushContext>,
) -> Result<SyncOutcome> {
    match admit(db, mirror, repo_root).await? {
        Admission::Granted(pass) => {
            pass.run(
                db,
                mirror,
                repo_root,
                transport_policy,
                encryption_key,
                storage_limits,
                hooks,
            )
            .await
        }
        Admission::Refused(outcome) => Ok(outcome),
    }
}

/// Whether a pass may begin.
enum Admission {
    Granted(AdmittedPass),
    Refused(SyncOutcome),
}

/// A pass that nothing stands in the way of. Dropped, it gives everything back.
struct AdmittedPass {
    token: String,
    hold: crate::lease::LeaseHold,
    /// The clone, for this pass alone. An error is recorded as the outcome.
    clone: Result<OperationLock>,
}

/// Take the clone of `mirror` and its lease, or say why there is no pass.
async fn admit(db: &DatabaseConnection, mirror: &Mirror, repo_root: &Path) -> Result<Admission> {
    use rg_db::ops::mirror_ops::SyncLeaseBid;

    if mirror.status == STATUS_INACTIVE {
        return Ok(Admission::Refused(SyncOutcome::SwitchedOff));
    }
    // Asked here too: a sweep reaches its last mirror long after it listed it,
    // and "Sync now" lists nothing.
    if owner_is_disabled(db, mirror).await? {
        return Ok(Admission::Refused(SyncOutcome::OwnerDisabled));
    }

    // Before the lease: one that ran out while the database was away may be of a
    // pass that goes on, and that has the clone. The git of a pass whose server was
    // killed has it too, while the next server gives the lease away.
    let clone = operation_lock::take(repo_root, Subject::MirrorClone(mirror.repo_id)).await;
    if clone.as_ref().is_err_and(operation_lock::is_busy) {
        tracing::info!(
            repo_id = mirror.repo_id,
            mirror_id = mirror.id,
            "skipping mirror sync: a pass or the git of an earlier one is at its clone, or the \
             clone is being deleted"
        );
        return Ok(Admission::Refused(SyncOutcome::AlreadySyncing));
    }

    let token = crate::lease::new_token();
    let hold = crate::lease::LeaseHold::new("the sync lease of a mirror", {
        let (db, repo_id, token) = (db.clone(), mirror.repo_id, token.clone());
        async move { rg_db::ops::mirror_ops::release_sync_lease(&db, repo_id, &token).await }
    });
    let bid = rg_db::ops::mirror_ops::bid_for_sync_lease(
        db,
        mirror.repo_id,
        &token,
        Utc::now() - rg_db::ops::mirror_ops::SYNC_LEASE_STALE_AFTER,
    )
    .await
    .context("bid for this mirror's sync lease")?;
    if !matches!(bid, SyncLeaseBid::Granted | SyncLeaseBid::TakenOver) {
        hold.forget();
    }
    match bid {
        SyncLeaseBid::Granted | SyncLeaseBid::TakenOver => {}
        SyncLeaseBid::Busy => {
            tracing::debug!(
                repo_id = mirror.repo_id,
                mirror_id = mirror.id,
                "skipping mirror sync: another pass is already syncing this mirror"
            );
            return Ok(Admission::Refused(SyncOutcome::AlreadySyncing));
        }
        SyncLeaseBid::RepositoryGone => {
            tracing::debug!(
                repo_id = mirror.repo_id,
                mirror_id = mirror.id,
                "skipping mirror sync: the repository that owns it is deleted"
            );
            return Ok(Admission::Refused(SyncOutcome::RepositoryGone));
        }
        SyncLeaseBid::MirrorGone => {
            tracing::debug!(
                repo_id = mirror.repo_id,
                mirror_id = mirror.id,
                "skipping mirror sync: the mirror was deleted and its clone directory retired \
                 with it"
            );
            return Ok(Admission::Refused(SyncOutcome::MirrorGone));
        }
    }

    Ok(Admission::Granted(AdmittedPass { token, hold, clone }))
}

impl AdmittedPass {
    /// From here to the end the lease is this pass's: it is renewed while the pass
    /// runs, since an upstream may take longer than the lease of a server that is
    /// gone lasts.
    ///
    /// It is released however the pass went: holding it any longer would keep the
    /// repository undeletable for the whole staleness horizon. A pass that is
    /// dropped, with the server or by a panic, does not get there: `hold` gives the
    /// lease back then, once the `git` it started is done.
    #[allow(clippy::too_many_arguments)]
    async fn run(
        self,
        db: &DatabaseConnection,
        mirror: &Mirror,
        repo_root: &Path,
        transport_policy: MirrorTransportPolicy,
        encryption_key: &str,
        storage_limits: &crate::storage_quota::StorageLimits,
        hooks: Option<&PostPushContext>,
    ) -> Result<SyncOutcome> {
        let Self { token, hold, clone } = self;
        let work = run_sync_pass(
            db,
            mirror,
            repo_root,
            clone,
            transport_policy,
            encryption_key,
            storage_limits,
            hooks,
        );
        let renew = || rg_db::ops::mirror_ops::renew_sync_lease(db, mirror.repo_id, &token);
        let pass = hold.scope_renewed(renew, work).await;
        give_back_lease(db, mirror, &token, &hold).await;
        pass
    }
}

/// A release that fails is logged rather than propagated: the pass itself is what
/// the caller asked about, and the lease expires by itself.
async fn give_back_lease(
    db: &DatabaseConnection,
    mirror: &Mirror,
    token: &str,
    hold: &crate::lease::LeaseHold,
) {
    let released = rg_db::ops::mirror_ops::release_sync_lease(db, mirror.repo_id, token).await;
    if released.is_ok() {
        hold.forget();
    }
    match released {
        Ok(true) => {}
        Ok(false) => tracing::warn!(
            repo_id = mirror.repo_id,
            mirror_id = mirror.id,
            "this mirror's sync lease was taken over while its pass was still running"
        ),
        Err(error) => tracing::warn!(
            repo_id = mirror.repo_id,
            mirror_id = mirror.id,
            error = %format!("{error:#}"),
            "the mirror sync lease could not be released and will block this repository's \
             deletion until it goes stale"
        ),
    }
}

/// Whether the mirror is of a personal repository whose owner is disabled. A
/// repository that is gone is for the lease to tell.
async fn owner_is_disabled(db: &DatabaseConnection, mirror: &Mirror) -> Result<bool> {
    let Some(repository) = rg_db::ops::repo_ops::find_by_id(db, mirror.repo_id).await? else {
        return Ok(false);
    };
    Ok(!rg_db::ops::repo_ops::may_act_by_itself(db, &repository).await?)
}

/// One mirror pass, from the credential to the row that records how it went.
///
/// Split out of [`AdmittedPass::run`] so there is exactly one acquire and one
/// release of the sync lease however this returns — the same shape
/// `move_repository_storage_and_commit` gives the transfer lease.
#[allow(clippy::too_many_arguments)]
async fn run_sync_pass(
    db: &DatabaseConnection,
    mirror: &Mirror,
    repo_root: &Path,
    clone: Result<OperationLock>,
    transport_policy: MirrorTransportPolicy,
    encryption_key: &str,
    storage_limits: &crate::storage_quota::StorageLimits,
    hooks: Option<&PostPushContext>,
) -> Result<SyncOutcome> {
    let repo_path = mirror_clone_path(repo_root, mirror.repo_id);
    let clone_path = repo_path.clone();

    // Decrypt before the guard so a credential that can no longer be read is
    // reported as such, rather than as a plain authentication failure from the
    // remote. Like every other failure here it lands in `last_sync_error`.
    let credentials = load_credentials(mirror, encryption_key);

    // SSRF guard (with DNS resolution) immediately before the git subprocess.
    // Re-checked here — not only at create/update — so a URL that resolved
    // public earlier, an old mirror predating this guard, or a DNS-rebind to an
    // internal address is caught right before the network call. A failure is
    // recorded as a normal sync error below (status=error), not propagated.
    let (clone, not_locked) = match clone {
        Ok(lock) => (Some(lock), Ok(())),
        Err(error) => (None, Err(error)),
    };
    let destination = async {
        not_locked?;
        transport_policy
            .destination(&mirror.url)
            .await
            .context("mirror remote URL failed transport/SSRF validation")
    };
    let (credentials, result) = match credentials {
        Ok(credentials) => match destination.await {
            Ok(remote) => {
                let fetch =
                    crate::blocking::change_repository("mirror repository sync", move || {
                        let result = clone_or_fetch(
                            transport_policy,
                            &repo_path,
                            &remote,
                            credentials.as_ref(),
                        );
                        Ok((credentials, result))
                    });
                match &clone {
                    Some(lock) => lock.scope(fetch).await?,
                    None => fetch.await?,
                }
            }
            Err(e) => (credentials, Err(e)),
        },
        // `anyhow::Error` is not `Clone`, and the borrow above needs the
        // credentials to stay put, so re-word the failure instead of moving it.
        Err(_) => (
            None,
            Err(anyhow::anyhow!(
                "the stored credential for this mirror could not be decrypted \
                 (it predates encryption at rest, or the server's secret changed) — \
                 re-enter it in the mirror settings"
            )),
        ),
    };

    let rest = finish_pass(
        db,
        mirror,
        repo_root,
        &clone_path,
        credentials,
        result,
        transport_policy,
        storage_limits,
        hooks,
    );
    // The git that publishes the refs reads the clone.
    match &clone {
        Some(lock) => lock.scope(rest).await,
        None => rest.await,
    }
}

/// Everything a pass does once the upstream has been dialled: bring the LFS
/// objects, publish the refs, record on the row how it went, and hand the
/// branches it moved to the hooks that keep the database in step with them.
///
/// Apart from [`run_sync_pass`] because the dialling half is the one a test
/// cannot reach — the transport policy refuses every loopback upstream — and
/// everything that decides what clients see is here.
///
/// A pass the server stopped is an error, and not one of the mirror: nothing is
/// recorded, so the mirror stays due and the next start goes on with it.
#[allow(clippy::too_many_arguments)]
async fn finish_pass(
    db: &DatabaseConnection,
    mirror: &Mirror,
    repo_root: &Path,
    clone_path: &Path,
    credentials: Option<GitCredentials>,
    // The bytes the pass's git half wrote, when it succeeded.
    result: Result<u64>,
    transport_policy: MirrorTransportPolicy,
    storage_limits: &crate::storage_quota::StorageLimits,
    hooks: Option<&PostPushContext>,
) -> Result<SyncOutcome> {
    // The upstream may have been hours about it.
    if result.is_ok() && owner_is_disabled(db, mirror).await? {
        return Ok(SyncOutcome::OwnerDisabled);
    }
    let mut pause = result
        .as_ref()
        .err()
        .and_then(|error| super::pause::after(error, mirror.timed_out_passes));
    let mut published = None;
    let mut arrived = None;
    // `{e}` printed the outermost `.context(...)` only, both in the persisted
    // field the UI shows and in the log — under it sits the `git clone
    // --mirror` failure that actually explains the outage (card_a997f30c142c).
    let failure = match result {
        Err(e) => Some(format!("{e:#}")),
        // The refs arrived, so the pointers in them name objects this server
        // has to serve too (card_f4bc7fe93859). A fetch that falls short does
        // not undo the refs — the history is no less the upstream's for one
        // missing binary — but the pass is not reported as a clean one either:
        // the row says which objects are missing, and the sweep retries a
        // mirror in `error` on its next tick.
        Ok(git_written) => {
            let lfs = match super::lfs::fetch_new_objects(
                db,
                repo_root,
                mirror.repo_id,
                clone_path,
                &mirror.url,
                credentials.as_ref().map(|credentials| {
                    GitCredentials::new(
                        credentials.username().map(str::to_string),
                        credentials.password().to_string(),
                    )
                }),
                &transport_policy,
                *storage_limits,
                transport_policy.clone_budget().remaining_after(git_written),
            )
            .await
            {
                Ok(pass) => match pass.shortfall() {
                    None => {
                        if pass.fetched > 0 {
                            tracing::info!(
                                repo_id = mirror.repo_id,
                                fetched = pass.fetched,
                                "fetched the LFS objects a mirror pass brought pointers for"
                            );
                        }
                        arrived = Some(pass);
                        None
                    }
                    Some(shortfall) => {
                        pause = shortfall.out_of_time.map(|out_of_time| {
                            super::pause::after_objects(out_of_time, mirror.timed_out_passes)
                        });
                        Some(shortfall.text)
                    }
                },
                Err(e) => Some(format!(
                "the refs are up to date, but the LFS objects their history points at could not \
                 be fetched: {e:#}"
            )),
            };
            if crate::blocking::is_stopping() {
                return Err(crate::blocking::stopping());
            }
            // After the LFS objects, so that a client which sees the new refs
            // finds the objects they point at already here. A shortfall still
            // publishes: the history is no less the upstream's for one missing
            // binary, and the row names what is missing.
            match publish_mirrored_refs(db, repo_root, mirror.repo_id, clone_path).await {
                Ok(moved) => {
                    published = Some(moved);
                    let remembered = match arrived {
                        Some(pass) => pass.remember(clone_path).await,
                        None => Ok(()),
                    };
                    if let Err(error) = remembered {
                        tracing::warn!(
                            repo_id = mirror.repo_id,
                            error = %format!("{error:#}"),
                            "the next pass of a mirror reads the same history for LFS objects again"
                        );
                    }
                    lfs
                }
                Err(e) => Some(match lfs {
                    None => format!(
                        "the upstream was fetched, but its branches and tags could not be \
                         published to the repository: {e:#}"
                    ),
                    Some(lfs) => format!(
                        "the upstream was fetched, but its branches and tags could not be \
                         published to the repository: {e:#}; and {lfs}"
                    ),
                }),
            }
        }
    };

    if failure.is_some() && crate::blocking::is_stopping() {
        return Err(crate::blocking::stopping());
    }

    let now = Utc::now();
    let interval = chrono::Duration::seconds(effective_sync_interval(mirror));
    let next_sync = now + pause.map_or(interval, |pause| pause.lasts.max(interval));

    let mut model: ActiveModel = mirror.clone().into();
    model.last_sync_at = Set(Some(now));
    model.next_sync_at = Set(Some(next_sync.into()));
    model.timed_out_passes = Set(pause.map_or(0, |pause| pause.timed_out));
    model.updated_at = Set(now);

    match failure {
        None => {
            model.last_sync_error = Set(None);
            model.status = Set(STATUS_ACTIVE.to_string());
        }
        Some(reason) => {
            // Belt and braces on the way out: the credential is kept out of
            // argv and out of the URL, so git has nothing to echo — but this
            // string is persisted and rendered in the settings UI, which is
            // the last place a secret should surface if that ever stops
            // holding.
            let reason = mask_credential(&reason, Some(&credentials));
            model.last_sync_error = Set(Some(reason.clone()));
            model.status = Set(STATUS_ERROR.to_string());
            tracing::error!(repo_id = mirror.repo_id, error = %reason, "mirror sync failed");
        }
    }

    if !rg_db::ops::mirror_ops::finish_pass(db, mirror.id, model).await? {
        tracing::info!(
            repo_id = mirror.repo_id,
            mirror_id = mirror.id,
            "a mirror was switched off or deleted while its last pass ran"
        );
    }

    // A branch the pass moved moves for the open pull requests on it too: a
    // head SHA left on a commit the branch no longer has is what review, the
    // merge gate and a pinned merge all compare against (card_dbc5a1debb0a).
    // Detached through the tracker, like a push's hooks, so the lease is not
    // held across them.
    if let (Some(hooks), Some(moved)) = (hooks, published) {
        hooks.spawn_for_mirror_pass(db, moved.owner, moved.name, moved.updates);
    }
    Ok(SyncOutcome::Ran)
}

/// What one publication changed in the served repository.
struct PublishedRefs {
    owner: String,
    name: String,
    /// Every branch and tag whose value differs from before the fetch — one
    /// entry per ref, the old or new side all zeros for a ref created or
    /// pruned, `status = "ok"` because each of them did happen.
    updates: Vec<RefUpdate>,
}

/// Make the repository clients read carry the branches and tags the mirror's
/// clone just fetched.
///
/// Runs under the pass's sync lease, so a repository deletion — which backs off
/// while the lease is held — cannot retire the directory underneath it. The
/// identity is read now rather than when the mirror was selected, because a
/// rename during the pass moves the directory.
///
/// `--prune` with explicit `refs/heads/*` and `refs/tags/*` destinations
/// removes only branches and tags; the server's own refs live elsewhere.
///
/// The two namespaces are read before and after the fetch, so the caller can
/// tell the hooks which refs moved. Nothing else writes them meanwhile: the
/// repository refuses pushes, web edits and merges while its mirror is on
/// (`super::write_guard`).
async fn publish_mirrored_refs(
    db: &DatabaseConnection,
    repo_root: &Path,
    repo_id: i64,
    clone: &Path,
) -> Result<PublishedRefs> {
    let (owner, name) = crate::repo::service::repository_identity(db, repo_id).await?;
    let served = repo_root.join(&owner).join(format!("{name}.git"));
    let clone = clone.to_path_buf();
    let adoption_clone = clone.clone();
    let objects = crate::repo::objects::keep(repo_root, repo_id).await?;
    let fetch = crate::blocking::change_repository("mirror ref publication", move || {
        let git = global_gateway()
            .as_ref()
            .map_err(|e| anyhow::anyhow!("{}", e))?;
        let before = published_refs(git, &served)?;
        git.run_local_transfer(
            &[
                "fetch",
                "--prune",
                "--progress",
                "--no-write-fetch-head",
                &clone.to_string_lossy(),
                "+refs/heads/*:refs/heads/*",
                "+refs/tags/*:refs/tags/*",
            ],
            &served,
        )?
        .ensure_success()
        .with_context(|| format!("git fetch from the mirror clone into {}", served.display()))?;
        let after = published_refs(git, &served)?;
        Ok(moved_refs(&before, &after))
    });
    let updates = objects.scope(fetch).await?;
    drop(objects);

    if let Some(branch) =
        crate::repo::service::adopt_unborn_default_branch(db, repo_root, repo_id, move |path| {
            adoptable_head(path, &adoption_clone)
        })
        .await?
    {
        tracing::info!(repo_id, branch = %branch, "a mirror pass adopted the upstream default branch");
    }
    Ok(PublishedRefs {
        owner,
        name,
        updates,
    })
}

/// The branches and tags of `repository`, by name.
fn published_refs(
    git: &rg_git::cli_gateway::GitCommandGateway,
    repository: &Path,
) -> Result<std::collections::BTreeMap<String, String>> {
    let output = git.run(
        &[
            "for-each-ref",
            "--format=%(objectname) %(refname)",
            "refs/heads/",
            "refs/tags/",
        ],
        Some(repository),
    )?;
    output
        .ensure_success()
        .with_context(|| format!("read the branches and tags of {}", repository.display()))?;
    Ok(output
        .stdout_str()
        .lines()
        .filter_map(|line| line.split_once(' '))
        .map(|(sha, name)| (name.to_string(), sha.to_string()))
        .collect())
}

/// One [`RefUpdate`] per ref whose value differs between the two snapshots.
fn moved_refs(
    before: &std::collections::BTreeMap<String, String>,
    after: &std::collections::BTreeMap<String, String>,
) -> Vec<RefUpdate> {
    const ABSENT: &str = "0000000000000000000000000000000000000000";
    before
        .keys()
        .chain(after.keys())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .filter_map(|refname| {
            let old_sha = before.get(refname).map_or(ABSENT, String::as_str);
            let new_sha = after.get(refname).map_or(ABSENT, String::as_str);
            (old_sha != new_sha).then(|| RefUpdate {
                old_sha: old_sha.to_string(),
                new_sha: new_sha.to_string(),
                refname: refname.clone(),
                status: "ok".to_string(),
                message: String::new(),
            })
        })
        .collect()
}

/// The upstream's default branch, when the repository's own `HEAD` names a
/// branch that does not exist and the upstream's does — the state of every
/// repository right after its first pass, which was created with a default
/// branch of its own choosing. The caller moves `HEAD` and the row under the
/// shared default-branch lock.
///
/// A `HEAD` that resolves is left alone: someone chose that branch, and it is
/// one the upstream has.
fn adoptable_head(served: &Path, clone: &Path) -> Result<Option<String>> {
    let served_refs = rg_git::ref_advertisement::collect(served)
        .with_context(|| format!("read the refs of {}", served.display()))?;
    if served_refs.head_oid.is_some() {
        return Ok(None);
    }
    let upstream = rg_git::ref_advertisement::collect(clone)
        .with_context(|| format!("read the refs of {}", clone.display()))?;
    let Some(target) = upstream
        .head_target
        .filter(|target| target.starts_with("refs/heads/"))
    else {
        return Ok(None);
    };
    if !served_refs.refs.iter().any(|(_, name)| *name == target) {
        return Ok(None);
    }
    Ok(target.strip_prefix("refs/heads/").map(str::to_string))
}

/// Sync all due mirrors (called by background task / cron).
pub async fn sync_due_mirrors(
    db: &DatabaseConnection,
    repo_root: &Path,
    limit: u64,
    transport_policy: MirrorTransportPolicy,
    encryption_key: &str,
    storage_limits: &crate::storage_quota::StorageLimits,
    hooks: Option<&PostPushContext>,
) -> Result<usize> {
    let mirrors = rg_db::ops::mirror_ops::list_due_sync(db, limit).await?;
    let mut count = 0;
    for listed in &mirrors {
        if crate::blocking::is_stopping() {
            break;
        }
        // An earlier one may have taken hours: another pass has been here since,
        // or somebody has changed or switched off the mirror.
        let Some(mirror) = rg_db::ops::mirror_ops::still_due(db, listed.id).await? else {
            continue;
        };
        match sync_mirror(
            db,
            &mirror,
            repo_root,
            transport_policy,
            encryption_key,
            storage_limits,
            hooks,
        )
        .await
        {
            Ok(SyncOutcome::Ran) => count += 1,
            // Switched off, repository gone, or already being synced by someone
            // else — none of the three is this sweep's to report.
            Ok(_) => {}
            Err(error) => report_unrecorded(&mirror, &error),
        }
    }
    Ok(count)
}

/// Say why a pass ended that has nothing on its row.
fn report_unrecorded(mirror: &Mirror, error: &anyhow::Error) {
    if crate::blocking::is_stopping() {
        tracing::info!(
            mirror_id = mirror.id,
            "the server is stopping, and a mirror pass with it; the next start goes on"
        );
    } else {
        tracing::error!(
            mirror_id = mirror.id,
            error = %format!("{error:#}"),
            "mirror sync failed"
        );
    }
}

/// Begin a pass for a mirror and leave it to itself: it can take hours. How it
/// went is on the row then, as after a pass of the scheduler.
///
/// A mirror the operator has switched off is a refusal, not a quiet no-op: this
/// is the "Sync now" button, and answering it with the same success the real
/// thing gets is how a mirror that never moves looks like one that just synced
/// (card_770723efaa96). `409`, because nothing about the request is malformed —
/// the mirror's own state is what makes it unanswerable, and flipping `status`
/// back is what fixes it.
pub async fn trigger_sync(
    db: &DatabaseConnection,
    repo_id: i64,
    repo_root: &Path,
    transport_policy: MirrorTransportPolicy,
    encryption_key: &str,
    storage_limits: &crate::storage_quota::StorageLimits,
    hooks: Option<&PostPushContext>,
) -> Result<()> {
    // A pass that ends with the server at once is none.
    if crate::blocking::is_stopping() {
        return Err(crate::blocking::stopping());
    }
    let mirror = rg_db::ops::mirror_ops::find_by_repo_id(db, repo_id)
        .await?
        .ok_or_else(|| crate::error::not_found("mirror"))?;
    // Three reasons now decline a pass, and the operator has to be told which
    // one: a deleted repository is not something flipping `status` repairs, and
    // a pass already running is not something to repair at all.
    // (Reaching this with a deleted repository takes the row outliving its
    // repository *and* a caller that resolved it some other way — every HTTP
    // route here resolves the repository first.)
    let refused = match admit(db, &mirror, repo_root).await? {
        Admission::Granted(pass) => {
            let (db, repo_root) = (db.clone(), repo_root.to_path_buf());
            let (encryption_key, storage_limits) = (encryption_key.to_owned(), *storage_limits);
            let hooks = hooks.cloned();
            crate::blocking::go_on_with(async move {
                let ran = pass.run(
                    &db,
                    &mirror,
                    &repo_root,
                    transport_policy,
                    &encryption_key,
                    &storage_limits,
                    hooks.as_ref(),
                );
                if let Err(error) = ran.await {
                    report_unrecorded(&mirror, &error);
                }
            });
            return Ok(());
        }
        Admission::Refused(outcome) => outcome,
    };
    match refused {
        SyncOutcome::Ran => Ok(()),
        SyncOutcome::SwitchedOff => Err(crate::error::conflict(
            "this mirror is switched off — set its status to `active` before syncing it",
        )),
        SyncOutcome::OwnerDisabled => Err(crate::error::conflict(
            "the account this repository belongs to is disabled; its mirror is not synced until \
             the account is enabled again",
        )),
        SyncOutcome::RepositoryGone => Err(crate::error::conflict(
            "the repository this mirror belongs to has been deleted; the mirror can no longer be \
             synced",
        )),
        // Between the lookup above and the bid, `DELETE /mirror` removed the row
        // and retired its clone. There is nothing left to sync, and the honest
        // answer is the one the next request would get anyway.
        SyncOutcome::MirrorGone => Err(crate::error::not_found("mirror")),
        SyncOutcome::AlreadySyncing => Err(crate::error::conflict(
            "this mirror is already syncing; wait for the pass in flight to finish before \
             starting another",
        )),
    }
}

// ── Credentials ─────────────────────────────────────────────────────────

/// Encrypt an operator-supplied password for storage.
///
/// `None` and `Some("")` both mean "no credential" — the empty string is how
/// the API clears one.
pub(super) fn encrypt_password(
    password: Option<&str>,
    encryption_key: &str,
) -> Result<Option<String>> {
    let Some(password) = password.filter(|p| !p.is_empty()) else {
        return Ok(None);
    };
    if password.len() > MAX_MIRROR_PASSWORD_BYTES {
        return Err(crate::error::invalid_request(format!(
            "mirror password must contain at most {MAX_MIRROR_PASSWORD_BYTES} bytes"
        )));
    }
    let key = crate::auth::encryption::derive_key(encryption_key);
    crate::auth::encryption::encrypt(password, &key)
        .context("failed to encrypt the mirror credential")
        .map(Some)
}

/// Read the stored credential back for a sync.
///
/// A mirror with a username but no password is *not* a credential: git would
/// be handed half an answer, be refused, and (with prompting disabled) fail
/// with a confusing error instead of the honest anonymous-access one.
fn load_credentials(mirror: &Mirror, encryption_key: &str) -> Result<Option<GitCredentials>> {
    decrypt_credentials(
        mirror.username.as_deref(),
        mirror.password_encrypted.as_deref(),
        encryption_key,
    )
}

/// [`load_credentials`] for any row that stores a remote's login and sealed
/// secret the same way — the push mirror's too.
pub(super) fn decrypt_credentials(
    username: Option<&str>,
    password_encrypted: Option<&str>,
    encryption_key: &str,
) -> Result<Option<GitCredentials>> {
    let Some(ciphertext) = password_encrypted else {
        return Ok(None);
    };
    let key = crate::auth::encryption::derive_key(encryption_key);
    let password = crate::auth::encryption::decrypt(ciphertext, &key)
        .context("mirror credential could not be decrypted")?;
    Ok(Some(GitCredentials::new(
        username.map(str::to_string),
        password,
    )))
}

/// Replace the credential in a message that is about to be persisted or logged.
///
/// Two sources, because a mirror has two places a credential can come from: the
/// one this sync loaded out of `password_encrypted`, and one still written into
/// a URL that the message quotes — git echoes the remote it failed to reach,
/// and a row predating the create-time split still carries it.
pub(super) fn mask_credential(
    message: &str,
    credentials: Option<&Option<GitCredentials>>,
) -> String {
    let message = crate::net::mask_url_credentials(message);
    match credentials.and_then(Option::as_ref) {
        Some(credentials) => {
            crate::auth::encryption::mask_values(&message, &[credentials.password().to_string()])
        }
        None => message,
    }
}

/// Move a credential typed into `mirrors.url` into the columns that protect it.
///
/// The create/update path splits every URL it is handed, but a row written
/// before it did still holds `https://user:token@host/repo.git` in a plaintext
/// column. Run by `plombir-git serve` right after the key preflight — the first
/// point in the boot where the schema and the at-rest key both exist, and
/// before any sync can quote such a URL into `last_sync_error`. Returns how
/// many rows it rewrote.
///
/// Idempotent: a URL with no userinfo is left alone, so a restart costs one
/// query and rewrites nothing.
///
/// Two cases are converted rather than kept:
///
/// * `user:token@` — the login goes to `username`, the secret to
///   `password_encrypted`, unless the row already has one of its own (an
///   operator's explicit entry outranks a pasted URL, and dropping the URL copy
///   is the point).
/// * a lone `user@` on `http(s)` — dropped. Git was never given a password to
///   pair it with and prompting is off, so it authenticated nothing; promoting
///   it into `username` would only move a possible token from one plaintext
///   column to another.
pub async fn lift_legacy_url_credentials(
    db: &DatabaseConnection,
    encryption_key: &str,
) -> Result<usize> {
    use rg_db::entities::mirror;
    use sea_orm::{ActiveModelTrait, ColumnTrait, PaginatorTrait, QueryFilter, QueryOrder};

    let mut pages = mirror::Entity::find()
        .filter(mirror::Column::Url.contains("@"))
        .order_by_asc(mirror::Column::Id)
        .paginate(db, 500);

    let mut lifted_rows = 0_usize;
    while let Some(mirrors) = pages
        .fetch_and_next()
        .await
        .context("read mirror remote URLs")?
    {
        for mirror in mirrors {
            let lifted = crate::net::strip_url_credentials(&mirror.url);
            if !lifted.is_present() {
                // An `@` elsewhere in the URL — a scoped path, an scp-like
                // `git@host:path` remote. Nothing to take out.
                continue;
            }

            let id = mirror.id;
            let had_password = mirror.password_encrypted.is_some();
            let had_username = mirror.username.is_some();
            let mut model: mirror::ActiveModel = mirror.into();
            model.url = Set(lifted.url);

            match lifted.password {
                Some(password) if !had_password => {
                    model.password_encrypted =
                        Set(encrypt_password(Some(&password), encryption_key)?);
                    if let (false, Some(username)) = (had_username, lifted.username) {
                        model.username = Set(Some(username));
                    }
                }
                Some(_) => tracing::warn!(
                    mirror_id = id,
                    "mirror {id} had a credential in its URL and one of its own; the URL copy \
                     was dropped and the stored credential kept"
                ),
                None => tracing::warn!(
                    mirror_id = id,
                    "mirror {id} had a credential in its URL with no password half; it could \
                     not have authenticated anything and was dropped — re-enter it in the \
                     mirror settings if the remote needs one"
                ),
            }

            model
                .update(db)
                .await
                .with_context(|| format!("rewrite the remote URL of mirror {id}"))?;
            lifted_rows += 1;
        }
    }

    if lifted_rows > 0 {
        tracing::info!(
            count = lifted_rows,
            "moved credentials out of mirror remote URLs"
        );
    }
    Ok(lifted_rows)
}

// ── Git helpers ─────────────────────────────────────────────────────────

fn run_git_clone_mirror(
    transport_policy: MirrorTransportPolicy,
    remote: &crate::net::GuardedGitRemote,
    path: &Path,
    credentials: Option<&GitCredentials>,
) -> Result<()> {
    transport_policy.require_confidential_transport(remote.url())?;
    // `create mirror dir` named the operation but never the directory, and the
    // directory — `repo_root` — is the only thing an operator can act on when
    // the mirror row shows nothing but `Permission denied (os error 13)`.
    let parent = path
        .parent()
        .context("mirror path has no parent directory")?;
    std::fs::create_dir_all(parent).map_err(|error| {
        crate::platform::fs::path_error(
            "mirror directory",
            parent,
            &error,
            crate::platform::fs::REPO_ROOT_HINT,
        )
    })?;

    let git = global_gateway()
        .as_ref()
        .map_err(|e| anyhow::anyhow!("{}", e))?;
    let invocation = remote.bind_invocation(credential_invocation(credentials))?;
    let destination = path.to_string_lossy();
    let budget = transport_policy.clone_budget();
    let cloned = invocation
        .transfer(
            git,
            &[
                "clone",
                "--mirror",
                "--progress",
                remote.url(),
                &destination,
            ],
            None,
            budget.for_clone(path).as_ref(),
        )
        .and_then(|output| output.ensure_success().context("git clone --mirror"));
    if let Err(error) = cloned {
        // git removes its own destination when it fails on its own, but not
        // when the deadline or the disk budget kills it: then the directory
        // stays, `HEAD` already in it, and the next pass reads that as an
        // existing mirror and fetches into the partial copy instead of
        // cloning. Whatever is there now is what this attempt left.
        discard_mirror_clone(path);
        return Err(budget.explain(error));
    }
    Ok(())
}

/// Bring the clone at `path` up to its upstream, or make it. Answers with the
/// bytes that took: the LFS half of the pass is paid for out of what the git half
/// left of the budget.
///
/// A server that was killed cleared nothing away, so what its git left goes
/// before anything is measured. The caller has the lock of the clone, so no other
/// git is at it.
fn clone_or_fetch(
    transport_policy: MirrorTransportPolicy,
    path: &Path,
    remote: &crate::net::GuardedGitRemote,
    credentials: Option<&GitCredentials>,
) -> Result<u64> {
    discard_unfinished_objects(path, Duration::ZERO);
    let held_before = crate::clone_budget::CloneBudget::measure(path);
    if path.join("HEAD").exists() {
        run_git_remote_update(transport_policy, path, remote, credentials)?;
    } else {
        run_git_clone_mirror(transport_policy, remote, path, credentials)?;
    }
    Ok(crate::clone_budget::CloneBudget::measure(path).saturating_sub(held_before))
}

/// Remove a mirror's clone after a pass that cannot leave it usable.
///
/// The clone is a working copy, not what the repository serves — the served
/// refs are published from it only after a pass succeeds — so dropping it costs
/// one fresh clone on the next pass, under the clone budget again. A failure to
/// remove is logged, not propagated: the pass already failed for a reason the
/// row is about to record, and that reason is the one worth reading.
fn discard_mirror_clone(path: &Path) {
    match std::fs::remove_dir_all(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => tracing::warn!(
            path = %path.display(),
            error = %error,
            "the partial mirror clone could not be removed; the next pass may fetch into it"
        ),
    }
}

/// Refresh an existing mirror clone from `url`.
///
/// The remote is pinned to the row's URL before the fetch, and that is not
/// housekeeping. `git fetch origin` takes its address from the clone's own
/// `remote.origin.url`, written once by the `git clone --mirror` that created
/// the directory — so every later change to `mirrors.url` was silently ignored
/// for as long as the clone survived. Two ways in: an operator repointing a
/// mirror through `PATCH /mirror`, and a mirror re-created on a *different* URL
/// on top of a clone the previous mirror left behind. Both reported
/// `status=active` with a fresh `last_sync_at` while fetching from the old
/// upstream, and both made `guard_git_url`'s verdict describe a call that never
/// happened: the guard cleared the new URL, `git` dialled the old one
/// (`card_8ee32201d626`).
///
/// Pinning here rather than at the point the URL changes is deliberate — this is
/// the one place the row and the directory are both in hand, so the clone follows
/// the row no matter which path moved it, including rows that drifted before
/// this existed.
fn run_git_remote_update(
    transport_policy: MirrorTransportPolicy,
    path: &Path,
    remote: &crate::net::GuardedGitRemote,
    credentials: Option<&GitCredentials>,
) -> Result<()> {
    transport_policy.require_confidential_transport(remote.url())?;
    let git = global_gateway()
        .as_ref()
        .map_err(|e| anyhow::anyhow!("{}", e))?;
    let invocation = remote.bind_invocation(credential_invocation(credentials))?;
    invocation
        .run(
            git,
            &["remote", "set-url", "origin", remote.url()],
            Some(path),
        )?
        .ensure_success()
        .context("git remote set-url origin")?;
    // The budget is a growth allowance: what the mirror holds now plus the
    // ceiling. Only the first clone used to be bounded, so an upstream could
    // stay small for that one and grow without limit on every sync after it.
    let budget = transport_policy.clone_budget();
    invocation
        .transfer(
            git,
            &["fetch", "--prune", "--progress", "origin"],
            Some(path),
            budget.for_fetch(path)?.as_ref(),
        )
        .and_then(|output| output.ensure_success().context("git fetch --prune origin"))
        .map_err(|error| {
            // Every fetch that breaks off leaves its pack behind, and the next
            // pass would count it into its starting size.
            if crate::clone_budget::CloneBudget::refused(&error) {
                discard_mirror_clone(path);
            } else {
                discard_unfinished_objects(path, Duration::ZERO);
            }
            budget.explain(error)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        hurry_git, migrated_file_database, spawn_authenticating_remote,
        spawn_rebinding_git_remotes, spawn_redirecting_git_remotes, spawn_unhurried_git_remote,
        write_a_lot,
    };
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use sea_orm::{ConnectOptions, Database, NotSet};

    const SECRET: &str = "test-secret-key";

    fn credentials(username: Option<&str>, password: &str) -> GitCredentials {
        GitCredentials::new(username.map(str::to_string), password.to_string())
    }

    fn mirror_row(username: Option<&str>, password_encrypted: Option<String>) -> Mirror {
        Mirror {
            id: 1,
            repo_id: 7,
            url: "https://example.com/upstream.git".to_string(),
            username: username.map(str::to_string),
            password_encrypted,
            sync_interval_seconds: 3600,
            next_sync_at: None,
            last_sync_at: None,
            last_sync_error: None,
            status: "active".to_string(),
            timed_out_passes: 0,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            created_by_id: None,
        }
    }

    async fn update_fixture() -> (DatabaseConnection, i64, i64) {
        let mut options = ConnectOptions::new("sqlite::memory:");
        options.max_connections(1);
        let db = Database::connect(options).await.expect("connect test db");
        rg_db::run_migrations(&db).await.expect("migrate test db");
        update_fixture_in(db).await
    }

    async fn update_fixture_in(db: DatabaseConnection) -> (DatabaseConnection, i64, i64) {
        let owner = rg_db::ops::user_ops::create_user(
            &db,
            "mirror-race-owner",
            "mirror-race-owner@example.invalid",
            "",
            "Owner",
        )
        .await
        .expect("create owner");
        let now = Utc::now();
        let repo = rg_db::ops::repo_ops::create(
            &db,
            repository::ActiveModel {
                id: NotSet,
                owner_id: Set(owner.id),
                name: Set("mirror-race-repo".to_string()),
                description: Set(None),
                is_private: Set(false),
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
        .expect("create repository");
        let mirror = rg_db::ops::mirror_ops::create(
            &db,
            ActiveModel {
                id: NotSet,
                repo_id: Set(repo.id),
                url: Set("https://example.com/upstream.git".to_string()),
                username: Set(None),
                password_encrypted: Set(None),
                sync_interval_seconds: Set(3600),
                next_sync_at: Set(None),
                last_sync_at: Set(None),
                last_sync_error: Set(None),
                timed_out_passes: Set(0),
                status: Set(STATUS_ACTIVE.to_string()),
                created_at: Set(now),
                updated_at: Set(now),
                created_by_id: Set(None),
            },
        )
        .await
        .expect("create mirror");

        (db, repo.id, mirror.id)
    }

    fn git_out(dir: &Path, args: &[&str]) -> String {
        let output = global_gateway()
            .as_ref()
            .expect("git gateway")
            .run(args, Some(dir))
            .expect("run git");
        output
            .ensure_success()
            .unwrap_or_else(|error| panic!("git {args:?} failed: {error:#}"));
        output.stdout_str().trim().to_string()
    }

    fn commit(work: &Path, file: &str, message: &str) -> String {
        std::fs::write(work.join(file), message).expect("write upstream file");
        git_out(work, &["add", "."]);
        git_out(work, &["commit", "-qm", message]);
        git_out(work, &["rev-parse", "HEAD"])
    }

    /// An upstream of one commit, bare, and the work tree it is pushed from.
    fn small_upstream(directory: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
        let work = directory.join("work");
        let bare = directory.join("upstream.git");
        std::fs::create_dir_all(&work).expect("work tree");
        git_out(&work, &["init", "-q", "-b", "main"]);
        git_out(&work, &["config", "user.name", "Upstream"]);
        git_out(&work, &["config", "user.email", "upstream@example.invalid"]);
        commit(&work, "README.md", "first");
        let bare_arg = bare.to_str().unwrap();
        git_out(directory, &["init", "-q", "--bare", "-b", "main", bare_arg]);
        git_out(&work, &["push", "-q", bare_arg, "main"]);
        (bare, work)
    }

    /// card_4daf63cdfe5d: a big upstream could never be mirrored, because the
    /// clone got the time of any git command. Both halves: the first clone and
    /// what a later pass fetches.
    #[test]
    fn a_mirror_may_take_longer_than_a_command_as_long_as_it_moves() {
        hurry_git();
        let directory = tempfile::tempdir().expect("tempdir");
        let (upstream, work) = small_upstream(directory.path());
        let policy = MirrorTransportPolicy::new(true);
        let remote = crate::net::GuardedGitRemote::unbound_for_test(&spawn_unhurried_git_remote(
            &upstream, None,
        ));
        let updated = directory.path().join("7.mirror");
        run_git_clone_mirror(policy, &remote, &updated, None).expect("clone what is small");

        write_a_lot(&work);
        let second = commit(&work, "README.md", "second");
        git_out(&work, &["push", "-q", upstream.to_str().unwrap(), "main"]);
        let cloned = directory.path().join("8.mirror");
        let mut wrong = Vec::new();
        for (what, path, result) in [
            (
                "fetch",
                &updated,
                run_git_remote_update(policy, &updated, &remote, None),
            ),
            (
                "clone",
                &cloned,
                run_git_clone_mirror(policy, &remote, &cloned, None),
            ),
        ] {
            match result {
                Ok(()) => assert_eq!(git_out(path, &["rev-parse", "refs/heads/main"]), second),
                Err(error) => wrong.push(format!("{what}: {error:#}")),
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    #[test]
    fn a_mirror_whose_upstream_fell_silent_is_stopped() {
        hurry_git();
        let directory = tempfile::tempdir().expect("tempdir");
        let (upstream, work) = small_upstream(directory.path());
        write_a_lot(&work);
        commit(&work, "README.md", "second");
        git_out(&work, &["push", "-q", upstream.to_str().unwrap(), "main"]);
        let remote = crate::net::GuardedGitRemote::unbound_for_test(&spawn_unhurried_git_remote(
            &upstream,
            Some(64 * 1024),
        ));
        let mirror = directory.path().join("7.mirror");
        let started = std::time::Instant::now();
        let error = run_git_clone_mirror(MirrorTransportPolicy::new(true), &remote, &mirror, None)
            .expect_err("the upstream never sent the rest");
        assert!(
            format!("{error:#}").contains("sent and took nothing for 3s"),
            "{error:#}"
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(30));
        assert!(!mirror.exists(), "the partial clone was left");
    }

    /// card_bbd1165047c1: the pass of a silent upstream keeps a place of the
    /// scheduler until its time is up, and an interval of a minute gave it back
    /// that place at once.
    #[tokio::test]
    async fn a_mirror_that_runs_out_of_time_waits_longer_every_time() {
        let (db, repo_id, mirror_id) = update_fixture().await;
        let directory = tempfile::tempdir().expect("tempdir");
        let failed_with = |error: anyhow::Error| {
            let (db, root) = (db.clone(), directory.path().to_path_buf());
            async move {
                let mirror = rg_db::ops::mirror_ops::find_by_repo_id(&db, repo_id)
                    .await
                    .unwrap()
                    .unwrap();
                finish_pass(
                    &db,
                    &mirror,
                    &root,
                    &root.join("7.mirror"),
                    None,
                    Err(error),
                    MirrorTransportPolicy::default(),
                    &crate::storage_quota::StorageLimits::default(),
                    None,
                )
                .await
                .expect("record the pass");
                let row = rg_db::ops::mirror_ops::find_by_repo_id(&db, repo_id)
                    .await
                    .unwrap()
                    .unwrap();
                // The two are kept to different digits of a second.
                let waits = *row.next_sync_at.unwrap() - row.last_sync_at.unwrap();
                let waits = waits + chrono::Duration::seconds(1);
                (row.timed_out_passes, waits.num_minutes())
            }
        };
        let out_of_time = || {
            anyhow::Error::from(rg_git::cli_gateway::GitCliError::Timeout {
                command: "git fetch".to_string(),
                timeout: Duration::from_secs(5 * 60 * 60),
            })
        };
        let another = || anyhow::anyhow!("connection refused");

        // The interval is an hour.
        assert_eq!(failed_with(another()).await, (0, 60));
        assert_eq!(failed_with(out_of_time()).await, (1, 300));
        assert_eq!(failed_with(out_of_time()).await, (2, 600));
        assert_eq!(failed_with(another()).await, (0, 60));
        assert_eq!(failed_with(out_of_time()).await, (1, 300));

        let changed = |url: Option<String>, interval: Option<i64>| {
            let db = db.clone();
            async move {
                rg_db::ops::mirror_ops::update_settings(
                    &db,
                    None,
                    mirror_id,
                    url,
                    None,
                    None,
                    interval,
                    None,
                    Utc::now(),
                )
                .await
                .unwrap()
                .unwrap()
            }
        };
        let kept = changed(None, Some(120)).await;
        assert_eq!(kept.timed_out_passes, 1);
        assert!(kept.next_sync_at.is_some_and(|due| due > Utc::now()));
        let elsewhere = changed(Some("https://example.org/other.git".into()), None).await;
        assert_eq!(elsewhere.timed_out_passes, 0);
        assert!(elsewhere.next_sync_at.is_some_and(|due| due <= Utc::now()));
    }

    /// Every file below `objects` of the repository at `path`, links included.
    fn object_files(path: &Path) -> Vec<String> {
        fn list(directory: &Path, found: &mut Vec<String>) {
            for entry in std::fs::read_dir(directory).expect("list a directory") {
                let entry = entry.expect("an entry");
                if entry.file_type().expect("a file type").is_dir() {
                    list(&entry.path(), found);
                } else {
                    found.push(entry.path().to_str().expect("UTF-8 path").to_string());
                }
            }
        }
        let mut found = Vec::new();
        list(&path.join("objects"), &mut found);
        found.sort();
        found
    }

    /// card_0a443bb1a4eb: git keeps what it had of a pack when the rest does not
    /// come, up to hours of it, and nothing collects in the clone of a mirror.
    #[test]
    fn a_fetch_that_breaks_off_leaves_nothing_in_the_clone() {
        hurry_git();
        let policy = MirrorTransportPolicy::new(true);
        let directory = tempfile::tempdir().expect("tempdir");
        let (upstream, work) = small_upstream(directory.path());
        let whole = crate::net::GuardedGitRemote::unbound_for_test(&format!(
            "file://{}",
            upstream.display()
        ));
        let mirror = directory.path().join("7.mirror");
        clone_or_fetch(policy, &mirror, &whole, None).expect("the first clone");
        let before = object_files(&mirror);

        write_a_lot(&work);
        commit(&work, "README.md", "second");
        git_out(&work, &["push", "-q", upstream.to_str().unwrap(), "main"]);
        let silent = crate::net::GuardedGitRemote::unbound_for_test(&spawn_unhurried_git_remote(
            &upstream,
            Some(64 * 1024),
        ));
        // Whether git has begun its pack by the time it is stopped is a matter of
        // luck. This one is there in any case.
        let pack = mirror.join("objects").join("pack");
        std::fs::create_dir_all(&pack).unwrap();
        let writing = std::thread::spawn(move || {
            while !crate::test_support::a_remote_was_asked_for("/git-upload-pack") {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            std::fs::write(pack.join("tmp_pack_a1B2c3"), "half a pack").unwrap();
        });
        let error = clone_or_fetch(policy, &mirror, &silent, None)
            .expect_err("the upstream never sent the rest");
        assert!(
            format!("{error:#}").contains("sent and took nothing for 3s"),
            "{error:#}"
        );
        writing.join().unwrap();
        assert_eq!(object_files(&mirror), before);

        clone_or_fetch(policy, &mirror, &whole, None).expect("the next pass");
        assert_eq!(
            git_out(&mirror, &["rev-parse", "main"]),
            git_out(&work, &["rev-parse", "main"])
        );
    }

    /// card_0a443bb1a4eb: a server that is killed clears nothing away. The next
    /// pass does, and only what git was at: nothing a link leads to, and nothing
    /// that has another name.
    #[cfg(unix)]
    #[test]
    fn a_pass_clears_away_what_a_killed_one_left() {
        let policy = MirrorTransportPolicy::new(true);
        let directory = tempfile::tempdir().expect("tempdir");
        let (upstream, work) = small_upstream(directory.path());
        let remote = crate::net::GuardedGitRemote::unbound_for_test(&format!(
            "file://{}",
            upstream.display()
        ));
        let mirror = directory.path().join("7.mirror");
        clone_or_fetch(policy, &mirror, &remote, None).expect("the first clone");

        let elsewhere = directory.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("tmp_pack_theirs"), "theirs").unwrap();
        let objects = mirror.join("objects");
        let leftover = vec![b'x'; 1024 * 1024];
        for left in [
            "pack/tmp_pack_a1B2c3",
            "pack/tmp_idx_a1B2c3",
            "ab/tmp_obj_a1B2c3",
            "tmp_objdir-bulk-fsync-a1B2c3/ab/tmp_obj_d4E5f6",
        ] {
            let left = objects.join(left);
            std::fs::create_dir_all(left.parent().unwrap()).unwrap();
            std::fs::write(left, &leftover).unwrap();
        }
        let kept = [
            objects.join("info").join("tmp_note"),
            objects.join("pack").join("pack-of-mine.keep"),
            objects.join("pack").join("tmp_link"),
            objects.join("tmp_objdir-link"),
        ];
        std::fs::create_dir_all(objects.join("info")).unwrap();
        std::fs::write(&kept[0], "a note").unwrap();
        std::fs::write(&kept[1], "").unwrap();
        std::os::unix::fs::symlink(elsewhere.join("tmp_pack_theirs"), &kept[2]).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &kept[3]).unwrap();
        // A fan-out directory that is a link leads out of the clone.
        let away = objects.join("cd");
        if !away.exists() {
            std::os::unix::fs::symlink(&elsewhere, &away).unwrap();
        }

        write_a_lot(&work);
        commit(&work, "README.md", "second");
        git_out(&work, &["push", "-q", upstream.to_str().unwrap(), "main"]);
        let written = clone_or_fetch(policy, &mirror, &remote, None).expect("the next pass");

        let left: Vec<_> = object_files(&mirror)
            .into_iter()
            .filter(|path| path.contains("a1B2c3"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
        for path in &kept {
            assert!(
                path.symlink_metadata().is_ok(),
                "{} is gone",
                path.display()
            );
        }
        assert!(elsewhere.join("tmp_pack_theirs").exists());
        // The upstream sent 256 KiB that do not compress. Counted into what the
        // clone held before, the leftovers would hide them.
        assert!(
            written > 200 * 1024,
            "{written} bytes are said to have come"
        );
    }

    /// A mirror whose upstream begins to answer and never ends, with the pass of
    /// it under way.
    #[cfg(target_os = "linux")]
    async fn pass_under_way(
        repo_root: &Path,
        upstream: String,
    ) -> (
        DatabaseConnection,
        Mirror,
        tokio::task::JoinHandle<Result<SyncOutcome>>,
    ) {
        use sea_orm::sea_query::Expr;

        let (db, repo_id, _) = update_fixture().await;
        rg_db::entities::mirror::Entity::update_many()
            .col_expr(rg_db::entities::mirror::Column::Url, Expr::value(upstream))
            .exec(&db)
            .await
            .unwrap();
        let mirror = rg_db::ops::mirror_ops::find_by_repo_id(&db, repo_id)
            .await
            .unwrap()
            .unwrap();
        let pass = tokio::spawn({
            let (db, mirror, repo_root) = (db.clone(), mirror.clone(), repo_root.to_path_buf());
            async move { sync_once(&db, &mirror, &repo_root).await }
        });
        (db, mirror, pass)
    }

    #[cfg(target_os = "linux")]
    async fn sync_once(
        db: &DatabaseConnection,
        mirror: &Mirror,
        repo_root: &Path,
    ) -> Result<SyncOutcome> {
        sync_mirror(
            db,
            mirror,
            repo_root,
            MirrorTransportPolicy::new(true),
            SECRET,
            &Default::default(),
            None,
        )
        .await
    }

    /// W15M-N3: the lease of a pass can run out while the database is away, and the
    /// pass goes on. Whoever comes then finds the clone taken, and leaves the lease
    /// to the pass, which renews it.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_lease_that_ran_out_stays_with_the_pass_that_has_the_clone() {
        use rg_db::entities::mirror_sync_lease;

        let directory = tempfile::tempdir().expect("tempdir");
        let repo_root = directory.path().join("repos");
        let (db, repo_id, _) = update_fixture().await;
        let mirror = rg_db::ops::mirror_ops::find_by_repo_id(&db, repo_id)
            .await
            .unwrap()
            .unwrap();
        let _at_work = operation_lock::take(&repo_root, Subject::MirrorClone(repo_id))
            .await
            .unwrap();
        let hours_ago = |hours| Utc::now() - chrono::Duration::hours(hours);
        rg_db::ops::mirror_ops::bid_for_sync_lease(&db, repo_id, "a-pass", hours_ago(6))
            .await
            .unwrap();
        mirror_sync_lease::Entity::update_many()
            .col_expr(
                mirror_sync_lease::Column::Since,
                sea_orm::sea_query::Expr::value(hours_ago(7)),
            )
            .exec(&db)
            .await
            .unwrap();

        let outcome = sync_once(&db, &mirror, &repo_root).await.unwrap();
        assert!(
            matches!(outcome, SyncOutcome::AlreadySyncing),
            "{outcome:?}"
        );
        let leases = mirror_sync_lease::Entity::find().all(&db).await.unwrap();
        let tokens: Vec<_> = leases.iter().map(|lease| lease.token.as_str()).collect();
        assert_eq!(tokens, ["a-pass"], "the pass lost its lease");
    }

    /// card_0a443bb1a4eb: a server that is killed leaves its git at work, and the
    /// next one gives the lease away at once. The git itself says that the clone is
    /// taken, and a pass that finds it so changes nothing.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_pass_leaves_a_clone_alone_that_a_git_is_still_at() {
        let directory = tempfile::tempdir().expect("tempdir");
        let (upstream, work) = small_upstream(directory.path());
        write_a_lot(&work);
        commit(&work, "README.md", "second");
        git_out(&work, &["push", "-q", upstream.to_str().unwrap(), "main"]);
        let repo_root = directory.path().join("repos");
        let (db, mirror, pass) = pass_under_way(
            &repo_root,
            spawn_unhurried_git_remote(&upstream, Some(64 * 1024)),
        )
        .await;
        let clone = mirror_clone_path(&repo_root, mirror.repo_id);
        let lock = format!("mirror-clone-{}.lock", mirror.repo_id);
        // The processes with something of the clone or its path in hand, and
        // whether each has the lock too.
        let at_the_clone = || -> Vec<bool> {
            let clone = clone.to_str().unwrap();
            std::fs::read_dir("/proc")
                .unwrap()
                .flatten()
                .filter(|process| {
                    std::fs::read(process.path().join("cmdline"))
                        .is_ok_and(|line| String::from_utf8_lossy(&line).contains(clone))
                })
                .map(|process| {
                    std::fs::read_dir(process.path().join("fd")).is_ok_and(|files| {
                        files.flatten().any(|file| {
                            std::fs::read_link(file.path())
                                .is_ok_and(|open| open.to_string_lossy().ends_with(&lock))
                        })
                    })
                })
                .collect()
        };
        for _ in 0..400 {
            if clone.join("HEAD").exists() && !at_the_clone().is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let held = at_the_clone();
        assert!(!held.is_empty(), "the pass never began");
        assert!(held.iter().all(|held| *held), "{held:?}");

        // As the next server finds it: no lease, and the git at work.
        rg_db::entities::mirror_sync_lease::Entity::delete_many()
            .exec(&db)
            .await
            .unwrap();
        let left = clone.join("objects").join("pack").join("tmp_pack_a1B2c3");
        std::fs::create_dir_all(left.parent().unwrap()).unwrap();
        std::fs::write(&left, "half a pack").unwrap();
        let outcome = sync_once(&db, &mirror, &repo_root).await.unwrap();
        assert!(
            matches!(outcome, SyncOutcome::AlreadySyncing),
            "{outcome:?}"
        );
        assert!(left.exists(), "a file of the running git was taken away");
        let row = rg_db::ops::mirror_ops::find_by_repo_id(&db, mirror.repo_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.last_sync_error, None);
        assert_eq!(row.last_sync_at, None, "the mirror stays due");
        pass.abort();
    }

    /// An upstream with a pointer to an LFS object in its history.
    #[cfg(target_os = "linux")]
    fn upstream_with_an_object(directory: &Path) -> std::path::PathBuf {
        let (upstream, work) = small_upstream(directory);
        let pointer = format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 12\n",
            "ab".repeat(32)
        );
        std::fs::write(work.join("large.bin"), pointer).unwrap();
        git_out(&work, &["add", "large.bin"]);
        commit(&work, "README.md", "second");
        git_out(&work, &["push", "-q", upstream.to_str().unwrap(), "main"]);
        upstream
    }

    /// card_b9a2561073e5: an LFS server that says nothing takes the place of the
    /// pass for as long as a silent upstream does, and is waited for like one.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_mirror_whose_lfs_server_is_silent_waits_longer_every_time() {
        crate::test_support::hurry_transfers();
        let directory = tempfile::tempdir().expect("tempdir");
        let upstream = upstream_with_an_object(directory.path());
        let repo_root = directory.path().join("repos");
        let (db, mirror, pass) =
            pass_under_way(&repo_root, spawn_unhurried_git_remote(&upstream, None)).await;
        pass.await.unwrap().expect("the first pass");
        let row = || async {
            rg_db::ops::mirror_ops::find_by_repo_id(&db, mirror.repo_id)
                .await
                .unwrap()
                .unwrap()
        };
        for timed_out in [1, 2] {
            let row = row().await;
            let error = row.last_sync_error.as_deref().unwrap_or_default();
            assert!(
                error.contains("the LFS objects took longer than the 4 seconds they may"),
                "{error}"
            );
            assert_eq!(row.timed_out_passes, timed_out);
            sync_once(&db, &row, &repo_root)
                .await
                .expect("the next pass");
        }
        assert!(crate::test_support::a_remote_was_asked_for("/info/lfs/"));
    }

    /// W14L-R2: after the fetch a pass reads the clone, and its git writes to the
    /// repository. That git outlives its server too, so the clone is taken until
    /// the pass is over.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_pass_has_the_clone_until_its_end() {
        let directory = tempfile::tempdir().expect("tempdir");
        let upstream = upstream_with_an_object(directory.path());
        let repo_root = directory.path().join("repos");
        let (_db, mirror, pass) =
            pass_under_way(&repo_root, spawn_unhurried_git_remote(&upstream, None)).await;
        for _ in 0..400 {
            if crate::test_support::a_remote_was_asked_for("/info/lfs/") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(
            crate::test_support::a_remote_was_asked_for("/info/lfs/"),
            "the pass never came to the LFS objects"
        );

        let clone = Subject::MirrorClone(mirror.repo_id);
        let free = operation_lock::attempt(&repo_root, clone).await.unwrap();
        assert!(free.is_none(), "the clone is free while the pass reads it");
        pass.abort();
    }

    /// A pass may be hours about one mirror. Listed again meanwhile, it would
    /// take the place of one that waits.
    #[tokio::test]
    async fn a_mirror_that_is_being_synced_is_not_due() {
        use rg_db::entities::mirror_sync_lease;
        use rg_db::ops::mirror_ops;

        let (db, repo_id, mirror_id) = update_fixture().await;
        rg_db::entities::mirror::Entity::update_many()
            .col_expr(
                rg_db::entities::mirror::Column::NextSyncAt,
                sea_orm::sea_query::Expr::value(Utc::now() - chrono::Duration::hours(1)),
            )
            .exec(&db)
            .await
            .unwrap();
        let due = || async {
            let due = mirror_ops::list_due_sync(&db, 10).await.unwrap();
            due.iter().map(|mirror| mirror.id).collect::<Vec<_>>()
        };
        assert_eq!(due().await, [mirror_id]);
        let stale_before = Utc::now() - mirror_ops::SYNC_LEASE_STALE_AFTER;
        mirror_ops::bid_for_sync_lease(&db, repo_id, "a-pass", stale_before)
            .await
            .unwrap();
        assert!(due().await.is_empty(), "a pass is at it");

        // Whoever held it this long is gone, and the next pass takes over.
        mirror_sync_lease::Entity::update_many()
            .col_expr(
                mirror_sync_lease::Column::Since,
                sea_orm::sea_query::Expr::value(stale_before - chrono::Duration::minutes(1)),
            )
            .exec(&db)
            .await
            .unwrap();
        assert_eq!(due().await, [mirror_id]);
    }

    /// card_6fe91b46afe4: a pass may take hours, and the lease of a server that is
    /// gone runs out after six.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_pass_keeps_its_lease_for_as_long_as_it_takes() {
        use rg_db::entities::mirror_sync_lease;
        use rg_db::ops::mirror_ops;

        let directory = tempfile::tempdir().expect("tempdir");
        let (upstream, work) = small_upstream(directory.path());
        write_a_lot(&work);
        commit(&work, "README.md", "second");
        git_out(&work, &["push", "-q", upstream.to_str().unwrap(), "main"]);
        let repo_root = directory.path().join("repos");
        let (db, mirror, pass) = pass_under_way(
            &repo_root,
            spawn_unhurried_git_remote(&upstream, Some(64 * 1024)),
        )
        .await;
        let repo_id = mirror.repo_id;
        let is_kept = || async {
            let stale_before = Utc::now() - mirror_ops::SYNC_LEASE_STALE_AFTER;
            let lease = mirror_ops::sync_lease_in_flight(&db, repo_id, stale_before).await;
            lease.unwrap().is_some()
        };
        let becomes_kept = || async {
            for _ in 0..200 {
                if is_kept().await {
                    return true;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            false
        };
        assert!(becomes_kept().await, "the pass never began");

        // Seven hours later.
        for _ in 0..2 {
            let taken = Utc::now() - chrono::Duration::hours(7);
            let aged = mirror_sync_lease::Entity::update_many()
                .col_expr(
                    mirror_sync_lease::Column::Since,
                    sea_orm::sea_query::Expr::value(taken),
                )
                .exec(&db)
                .await
                .unwrap();
            assert_eq!(aged.rows_affected, 1);
            assert!(becomes_kept().await, "another pass could take the mirror");
        }
        assert!(!pass.is_finished());
        let outcome = sync_once(&db, &mirror, &repo_root).await.unwrap();
        assert!(
            matches!(outcome, SyncOutcome::AlreadySyncing),
            "{outcome:?}"
        );

        // Whoever is gone renews nothing.
        pass.abort();
        mirror_sync_lease::Entity::delete_many()
            .exec(&db)
            .await
            .unwrap();
        let stale_before = Utc::now() - mirror_ops::SYNC_LEASE_STALE_AFTER;
        mirror_ops::bid_for_sync_lease(&db, repo_id, "a-dead-pass", stale_before)
            .await
            .unwrap();
        mirror_sync_lease::Entity::update_many()
            .col_expr(
                mirror_sync_lease::Column::Since,
                sea_orm::sea_query::Expr::value(stale_before - chrono::Duration::hours(1)),
            )
            .exec(&db)
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        assert!(!is_kept().await, "somebody renews a lease of the dead");
    }

    /// card_6fe91b46afe4: whoever presses "Sync now" gets the answer now, and not
    /// after a pass that can take hours. What stands in the way of one they are
    /// still told, and the pass is as good as one of the scheduler.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn sync_now_does_not_wait_for_the_pass() {
        use sea_orm::sea_query::Expr;

        let directory = tempfile::tempdir().expect("tempdir");
        let (upstream, work) = small_upstream(directory.path());
        write_a_lot(&work);
        commit(&work, "README.md", "second");
        git_out(&work, &["push", "-q", upstream.to_str().unwrap(), "main"]);
        let repo_root = directory.path().join("repos");
        let (db, repo_id, _) =
            update_fixture_in(migrated_file_database(directory.path()).await).await;
        let url = spawn_unhurried_git_remote(&upstream, Some(64 * 1024));
        rg_db::entities::mirror::Entity::update_many()
            .col_expr(rg_db::entities::mirror::Column::Url, Expr::value(url))
            .exec(&db)
            .await
            .unwrap();
        let stop = tokio_util::sync::CancellationToken::new();
        let sync_now = || {
            let limits = crate::storage_quota::StorageLimits::default();
            let (db, repo_root, stop) = (&db, &repo_root, stop.clone());
            crate::blocking::stopped_by(stop, async move {
                trigger_sync(
                    db,
                    repo_id,
                    repo_root,
                    MirrorTransportPolicy::new(true),
                    SECRET,
                    &limits,
                    None,
                )
                .await
            })
        };
        let refusal = |error: anyhow::Error| {
            let refused = error.downcast_ref::<crate::error::Conflict>();
            refused.unwrap_or_else(|| panic!("{error:#}")).to_string()
        };

        // The git of a server that was killed, still at the clone.
        let at_work = operation_lock::take(&repo_root, Subject::MirrorClone(repo_id))
            .await
            .unwrap();
        let refused = refusal(sync_now().await.expect_err("the clone is taken"));
        assert!(refused.contains("already syncing"), "{refused}");
        drop(at_work);

        tokio::time::timeout(std::time::Duration::from_secs(10), sync_now())
            .await
            .expect("the answer waits for the upstream")
            .unwrap();
        // The pass is there already, before its git is.
        let refused = refusal(sync_now().await.expect_err("one is under way"));
        assert!(refused.contains("already syncing"), "{refused}");
        let clone = mirror_clone_path(&repo_root, repo_id);
        for _ in 0..400 {
            if clone.join("HEAD").exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(clone.join("HEAD").exists(), "the pass never began");

        stop.cancel();
        assert!(
            crate::test_support::background_work_is_over().await,
            "the server would close its database under a pass"
        );
        let leases = rg_db::entities::mirror_sync_lease::Entity::find()
            .all(&db)
            .await
            .unwrap();
        assert!(leases.is_empty(), "the lease was left: {leases:?}");
        let due = rg_db::ops::mirror_ops::list_due_sync(&db, 10)
            .await
            .unwrap();
        assert_eq!(due.len(), 1, "the next start goes on with it");
        sync_now().await.expect_err("the server is stopping");
    }

    /// The clone of [`update_fixture`]'s mirror from `upstream`, at the hands of
    /// the scheduler, stopped once it has begun.
    async fn stop_the_server_during_a_pass(
        repo_root: &Path,
        upstream: String,
    ) -> (DatabaseConnection, Mirror) {
        use sea_orm::sea_query::Expr;

        let (db, repo_id, _) =
            update_fixture_in(migrated_file_database(repo_root.parent().unwrap()).await).await;
        rg_db::entities::mirror::Entity::update_many()
            .col_expr(rg_db::entities::mirror::Column::Url, Expr::value(upstream))
            .exec(&db)
            .await
            .unwrap();
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let scheduler = crate::mirror::scheduler::spawn_mirror_sync_with_shutdown(
            db.clone(),
            repo_root.to_path_buf(),
            SECRET.to_string(),
            crate::mirror::scheduler::MirrorSyncConfig {
                poll_interval_secs: 1,
                transport_policy: MirrorTransportPolicy::new(true),
                ..Default::default()
            },
            None,
            Some(stopped),
        )
        .unwrap();
        let clone = mirror_clone_path(repo_root, repo_id);
        for _ in 0..400 {
            if clone.join("HEAD").exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(clone.join("HEAD").exists(), "the pass never began");
        stop.send(true).unwrap();
        scheduler.await.unwrap();
        assert!(
            crate::test_support::background_work_is_over().await,
            "the server would close its database under a pass"
        );
        let mirror = rg_db::ops::mirror_ops::find_by_repo_id(&db, repo_id)
            .await
            .unwrap()
            .unwrap();
        (db, mirror)
    }

    /// card_4daf63cdfe5d: a pass can take hours now. A server that is stopped
    /// does not wait for it, and leaves neither its git nor its lease behind.
    #[tokio::test]
    async fn a_stopped_server_ends_the_pass_of_a_mirror() {
        let directory = tempfile::tempdir().expect("tempdir");
        let (upstream, work) = small_upstream(directory.path());
        write_a_lot(&work);
        commit(&work, "README.md", "second");
        git_out(&work, &["push", "-q", upstream.to_str().unwrap(), "main"]);
        let repo_root = directory.path().join("repos");
        let (db, mirror) = stop_the_server_during_a_pass(
            &repo_root,
            spawn_unhurried_git_remote(&upstream, Some(64 * 1024)),
        )
        .await;

        assert!(
            !mirror_clone_path(&repo_root, mirror.repo_id).exists(),
            "the partial clone was left"
        );
        let leases = rg_db::entities::mirror_sync_lease::Entity::find()
            .all(&db)
            .await
            .unwrap();
        assert!(leases.is_empty(), "the lease was left: {leases:?}");
        assert_eq!(mirror.last_sync_error, None, "the upstream did nothing");
        let due = rg_db::ops::mirror_ops::list_due_sync(&db, 10)
            .await
            .unwrap();
        assert_eq!(due.len(), 1, "the next start goes on with it");
    }

    /// What a pass has in its clone, and a repository to publish it in where
    /// every change of refs runs `hook` first.
    async fn publish_through(hook: &str) -> (Result<PublishedRefs>, Vec<std::path::PathBuf>) {
        use std::os::unix::fs::PermissionsExt;

        hurry_git();
        let (db, repo_id, _) = update_fixture().await;
        let directory = tempfile::tempdir().expect("tempdir");
        let (upstream, _) = small_upstream(directory.path());
        let repo_root = directory.path().join("repos");
        let served = repo_root.join("mirror-race-owner/mirror-race-repo.git");
        std::fs::create_dir_all(&served).expect("served directory");
        git_out(&served, &["init", "-q", "--bare", "-b", "main"]);
        let script = served.join("hooks").join("reference-transaction");
        std::fs::create_dir_all(script.parent().unwrap()).unwrap();
        std::fs::write(
            &script,
            format!("#!/bin/sh\n[ \"$1\" = prepared ] || exit 0\n{hook}\n"),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let published = publish_mirrored_refs(&db, &repo_root, repo_id, &upstream).await;
        let mut locks = Vec::new();
        let mut directories = vec![served];
        while let Some(directory) = directories.pop() {
            for entry in std::fs::read_dir(directory).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    directories.push(path);
                } else if path.extension().is_some_and(|end| end == "lock") {
                    locks.push(path);
                }
            }
        }
        (published, locks)
    }

    /// card_4daf63cdfe5d: what took hours to fetch was then to be published in
    /// the time of any git command.
    #[tokio::test]
    async fn a_publication_may_take_longer_than_a_command_as_long_as_it_moves() {
        let started = std::time::Instant::now();
        let (published, _) = publish_through(
            "for step in 1 2 3 4 5 6 7 8 9; do echo step $step >&2; sleep 0.5; done",
        )
        .await;
        let published = published.expect("it was at work all the time");
        assert_eq!(published.updates.len(), 1);
        assert!(started.elapsed() > std::time::Duration::from_secs(4));
    }

    /// The locks of git on the refs of the served repository would refuse every
    /// later change of them.
    #[tokio::test]
    async fn a_publication_that_is_stopped_leaves_no_lock_behind() {
        let (published, locks) = publish_through("sleep 40").await;
        let error = published.err().expect("it said nothing");
        assert!(format!("{error:#}").contains("nothing for 3s"), "{error:#}");
        assert!(locks.is_empty(), "{locks:?}");
    }

    /// The upstream may have been hours about it, and the account was in order
    /// when the pass began.
    #[tokio::test]
    async fn a_pass_publishes_nothing_for_an_owner_disabled_meanwhile() {
        use rg_db::entities::user;

        let (db, repo_id, _) = update_fixture().await;
        let mirror = rg_db::ops::mirror_ops::find_by_repo_id(&db, repo_id)
            .await
            .unwrap()
            .unwrap();
        let directory = tempfile::tempdir().expect("tempdir");
        let (fetched, _) = small_upstream(directory.path());
        let repo_root = directory.path().join("repos");
        let served = repo_root.join("mirror-race-owner/mirror-race-repo.git");
        std::fs::create_dir_all(&served).expect("served directory");
        git_out(&served, &["init", "-q", "--bare", "-b", "main"]);
        user::Entity::update_many()
            .col_expr(
                user::Column::IsActive,
                sea_orm::sea_query::Expr::value(false),
            )
            .exec(&db)
            .await
            .unwrap();

        finish_pass(
            &db,
            &mirror,
            &repo_root,
            &fetched,
            None,
            Ok(0),
            MirrorTransportPolicy::default(),
            &crate::storage_quota::StorageLimits::default(),
            None,
        )
        .await
        .expect("finish the pass");
        assert_eq!(git_out(&served, &["for-each-ref"]), "");
    }

    /// The other pass would write to the same clone.
    #[test]
    fn a_transfer_ends_before_its_lease_does() {
        let total = rg_git::cli_gateway::GitTimeouts::default().transfer_total;
        let total = chrono::Duration::from_std(total).unwrap();
        assert!(total < rg_db::ops::mirror_ops::SYNC_LEASE_STALE_AFTER);
        assert!(total < rg_db::ops::push_mirror_ops::SYNC_LEASE_STALE_AFTER);
    }

    /// card_df2f1f187e5a: a pass used to update only the private clone, so a
    /// mirror said `active` while clients of the repository got nothing.
    #[tokio::test]
    async fn a_finished_pass_publishes_the_upstream_refs_to_the_served_repository() {
        let (db, repo_id, _) = update_fixture().await;
        let mirror = rg_db::ops::mirror_ops::find_by_repo_id(&db, repo_id)
            .await
            .unwrap()
            .unwrap();
        let directory = tempfile::tempdir().expect("tempdir");
        let repo_root = directory.path().join("repos");
        let served = repo_root.join("mirror-race-owner/mirror-race-repo.git");
        std::fs::create_dir_all(&served).expect("served directory");
        // As repository creation leaves it: bare, empty, HEAD on the column's
        // `main` — which this upstream does not have.
        git_out(&served, &["init", "-q", "--bare", "-b", "main"]);

        let upstream = directory.path().join("upstream");
        std::fs::create_dir_all(&upstream).expect("upstream directory");
        git_out(&upstream, &["init", "-q", "-b", "trunk"]);
        git_out(&upstream, &["config", "user.name", "mirror test"]);
        git_out(
            &upstream,
            &["config", "user.email", "mirror@example.invalid"],
        );
        let first = commit(&upstream, "a.txt", "first");
        git_out(&upstream, &["tag", "v1"]);
        git_out(&upstream, &["branch", "feature"]);

        // What `git clone --mirror` gives the pass.
        let clone = mirror_clone_path(&repo_root, repo_id);
        git_out(
            &repo_root,
            &[
                "clone",
                "--mirror",
                "-q",
                upstream.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        );
        let finish = |db: &DatabaseConnection, mirror: Mirror| {
            let (repo_root, clone) = (repo_root.clone(), clone.clone());
            let db = db.clone();
            async move {
                finish_pass(
                    &db,
                    &mirror,
                    &repo_root,
                    &clone,
                    None,
                    Ok(0),
                    MirrorTransportPolicy::default(),
                    &crate::storage_quota::StorageLimits::default(),
                    None,
                )
                .await
                .expect("finish the pass");
            }
        };
        finish(&db, mirror.clone()).await;

        let row = rg_db::ops::mirror_ops::find_by_repo_id(&db, repo_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.status, STATUS_ACTIVE, "{:?}", row.last_sync_error);
        assert_eq!(git_out(&served, &["rev-parse", "refs/heads/trunk"]), first);
        assert_eq!(
            git_out(&served, &["rev-parse", "refs/tags/v1^{commit}"]),
            first
        );
        assert_eq!(
            git_out(&served, &["rev-parse", "refs/heads/feature"]),
            first
        );
        assert_eq!(
            git_out(&served, &["symbolic-ref", "HEAD"]),
            "refs/heads/trunk",
            "an empty repository takes the upstream's default branch"
        );
        let repository = rg_db::ops::repo_ops::find_by_id(&db, repo_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(repository.default_branch, "trunk");

        // What a client cloning the repository gets.
        let checkout = directory.path().join("checkout");
        git_out(
            directory.path(),
            &[
                "clone",
                "-q",
                served.to_str().unwrap(),
                checkout.to_str().unwrap(),
            ],
        );
        assert_eq!(git_out(&checkout, &["rev-parse", "HEAD"]), first);

        // The upstream moves on and drops a branch; someone pushed a branch of
        // their own into the mirror, and the server keeps a ref of its own.
        let second = commit(&upstream, "b.txt", "second");
        git_out(&upstream, &["branch", "-D", "feature"]);
        git_out(&served, &["update-ref", "refs/heads/local-only", &first]);
        git_out(&served, &["update-ref", "refs/pull/1/head", &first]);
        git_out(&clone, &["remote", "update", "--prune"]);
        finish(&db, row).await;

        assert_eq!(git_out(&served, &["rev-parse", "refs/heads/trunk"]), second);
        let branches = git_out(
            &served,
            &["for-each-ref", "--format=%(refname)", "refs/heads"],
        );
        assert_eq!(
            branches, "refs/heads/trunk",
            "branches the upstream does not have are not kept"
        );
        assert_eq!(
            git_out(&served, &["rev-parse", "refs/pull/1/head"]),
            first,
            "the server's own refs are not the upstream's to prune"
        );
        git_out(&checkout, &["pull", "-q"]);
        assert_eq!(git_out(&checkout, &["rev-parse", "HEAD"]), second);
    }

    /// card_033274aa098f: the record that the objects of these refs had arrived was
    /// written before the refs were published. When that failed for a day, the
    /// clean-up took the objects no ref named, and no later pass asked for them.
    #[tokio::test]
    async fn objects_are_asked_for_again_until_their_refs_are_published() {
        let (db, repo_id, _) = update_fixture().await;
        let mirror = rg_db::ops::mirror_ops::find_by_repo_id(&db, repo_id)
            .await
            .unwrap()
            .unwrap();
        let directory = tempfile::tempdir().expect("tempdir");
        let repo_root = directory.path().join("repos");
        let served = repo_root.join("mirror-race-owner/mirror-race-repo.git");
        let (upstream, _) = small_upstream(directory.path());
        std::fs::create_dir_all(&repo_root).unwrap();
        let clone = mirror_clone_path(&repo_root, repo_id);
        let (from, to) = (upstream.to_str().unwrap(), clone.to_str().unwrap());
        git_out(&repo_root, &["clone", "--mirror", "-q", from, to]);
        let record = clone.join(super::super::lfs::SYNCED_TIPS_FILE);

        for (published, status) in [(false, STATUS_ERROR), (true, STATUS_ACTIVE)] {
            if published {
                std::fs::create_dir_all(&served).unwrap();
                git_out(&served, &["init", "-q", "--bare", "-b", "main"]);
            }
            finish_pass(
                &db,
                &mirror,
                &repo_root,
                &clone,
                None,
                Ok(0),
                MirrorTransportPolicy::default(),
                &crate::storage_quota::StorageLimits::default(),
                None,
            )
            .await
            .expect("finish the pass");
            let row = rg_db::ops::mirror_ops::find_by_repo_id(&db, repo_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(row.status, status, "{:?}", row.last_sync_error);
            assert_eq!(record.exists(), published);
        }
    }

    /// Counts every question the hooks put to CI, so a mirror pass can be
    /// held to asking none.
    #[derive(Default)]
    struct CountingCi {
        questions: std::sync::atomic::AtomicUsize,
    }

    impl crate::ci::CiTrigger for CountingCi {
        fn has_ci_config(&self, _repo_path: &Path, _commit_sha: &str) -> bool {
            self.questions
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            false
        }

        fn has_workflow_for_event(&self, _query: crate::ci::WorkflowEventQuery<'_>) -> bool {
            self.questions
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            false
        }

        fn trigger_pipeline<'a>(
            &'a self,
            _params: crate::ci::TriggerPipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<i64>> + Send + 'a>>
        {
            unreachable!("a mirror pass starts no pipeline")
        }

        fn resume_pipeline<'a>(
            &'a self,
            _params: crate::ci::ResumePipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + 'a>>
        {
            unreachable!("a mirror pass resumes no pipeline")
        }
    }

    /// card_dbc5a1debb0a: a pass moved the branches, and the pull requests on
    /// them kept the head SHA of a commit the branch no longer had — review,
    /// the merge gate and a pinned merge all compared against it.
    #[tokio::test]
    async fn a_pass_brings_the_head_of_an_open_pull_request_along_and_asks_ci_nothing() {
        let (db, repo_id, _) = update_fixture().await;
        let mirror = rg_db::ops::mirror_ops::find_by_repo_id(&db, repo_id)
            .await
            .unwrap()
            .unwrap();
        let directory = tempfile::tempdir().expect("tempdir");
        let repo_root = directory.path().join("repos");
        let served = repo_root.join("mirror-race-owner/mirror-race-repo.git");
        std::fs::create_dir_all(&served).expect("served directory");
        git_out(&served, &["init", "-q", "--bare", "-b", "trunk"]);

        let upstream = directory.path().join("upstream");
        std::fs::create_dir_all(&upstream).expect("upstream directory");
        git_out(&upstream, &["init", "-q", "-b", "trunk"]);
        git_out(&upstream, &["config", "user.name", "mirror test"]);
        git_out(
            &upstream,
            &["config", "user.email", "mirror@example.invalid"],
        );
        commit(&upstream, "a.txt", "first");
        git_out(&upstream, &["checkout", "-q", "-b", "feature"]);
        let reviewed = commit(&upstream, "b.txt", "reviewed");
        let clone = mirror_clone_path(&repo_root, repo_id);
        git_out(
            &repo_root,
            &[
                "clone",
                "--mirror",
                "-q",
                upstream.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        );

        let ci = std::sync::Arc::new(CountingCi::default());
        let tracker = crate::task_tracker::TaskTracker::new();
        let hooks = PostPushContext {
            repo_root: repo_root.clone(),
            docker_enabled: false,
            external_runners: false,
            allow_host_runner: false,
            jwt_secret: None,
            encryption_key: None,
            smtp_config: None,
            ci_engine: ci.clone(),
            external_url: None,
            notifier: None,
            delivery_tracker: tracker.clone(),
            write_pool: None,
            storage_limits: Default::default(),
        };
        let pass = |mirror: Mirror| {
            let (db, repo_root, clone, hooks) =
                (db.clone(), repo_root.clone(), clone.clone(), hooks.clone());
            async move {
                finish_pass(
                    &db,
                    &mirror,
                    &repo_root,
                    &clone,
                    None,
                    Ok(0),
                    MirrorTransportPolicy::default(),
                    &crate::storage_quota::StorageLimits::default(),
                    Some(&hooks),
                )
                .await
                .expect("finish the pass");
            }
        };
        pass(mirror).await;

        let owner = rg_db::ops::repo_ops::find_by_id(&db, repo_id)
            .await
            .unwrap()
            .unwrap()
            .owner_id;
        let now = Utc::now();
        let pr = rg_db::ops::pull_request_ops::create(
            &db,
            rg_db::entities::pull_request::ActiveModel {
                id: NotSet,
                repo_id: Set(repo_id),
                number: Set(1),
                title: Set("feature".to_string()),
                body: Set(None),
                state: Set("open".to_string()),
                is_draft: Set(false),
                auto_merge_enabled: Set(false),
                auto_merge_strategy: Set(None),
                auto_merge_enabled_by_id: Set(None),
                auto_merge_enabled_at: Set(None),
                author_id: Set(owner),
                reviewer_id: Set(None),
                head_branch: Set("feature".to_string()),
                base_branch: Set("trunk".to_string()),
                head_sha: Set(Some(reviewed.clone())),
                merge_strategy: Set(None),
                merge_commit_sha: Set(None),
                base_sha: Set(None),
                head_repo_id: Set(None),
                head_is_external: Set(false),
                ci_approved_sha: Set(None),
                ci_approved_by: Set(None),
                ci_approved_at: Set(None),
                milestone_id: Set(None),
                labels: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
                closed_at: Set(None),
                merged_at: Set(None),
                original_author: NotSet,
                original_author_id: NotSet,
                original_service: NotSet,
                closing_issues: sea_orm::NotSet,
            },
        )
        .await
        .expect("open a pull request between two mirrored branches");

        // The upstream moves the pull request's head branch on.
        let moved = commit(&upstream, "c.txt", "moved on");
        git_out(&clone, &["remote", "update", "--prune"]);
        let row = rg_db::ops::mirror_ops::find_by_repo_id(&db, repo_id)
            .await
            .unwrap()
            .unwrap();
        pass(row).await;
        tracker.close();
        tracker.wait().await;

        let pr = rg_db::ops::pull_request_ops::find_by_id(&db, pr.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            pr.head_sha.as_deref(),
            Some(moved.as_str()),
            "the pull request still names the head the branch had before the pass"
        );
        assert_eq!(
            ci.questions.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a mirror pass asked CI about a push or pull_request pipeline"
        );
    }

    #[tokio::test]
    async fn delete_after_the_service_read_is_typed_not_found() {
        let (db, repo_id, mirror_id) = update_fixture().await;

        let error = update_mirror_after_read(
            &db,
            None,
            repo_id,
            None,
            Some("sync-bot".to_string()),
            None,
            Some(7200),
            Some(STATUS_INACTIVE.to_string()),
            MirrorTransportPolicy::default(),
            SECRET,
            || async {
                assert_eq!(
                    rg_db::ops::mirror_ops::delete_by_id_unless_syncing(
                        &db,
                        None,
                        mirror_id,
                        repo_id,
                        Utc::now() - rg_db::ops::mirror_ops::SYNC_LEASE_STALE_AFTER,
                    )
                    .await
                    .expect("the competing mirror delete succeeds"),
                    rg_db::ops::mirror_ops::MirrorRetirement::Deleted
                );
                Ok(())
            },
        )
        .await
        .expect_err("a winning delete must not become a successful mirror update");

        let typed = error
            .downcast_ref::<crate::error::NotFound>()
            .expect("the lost race must stay classifiable as HTTP 404");
        assert_eq!(typed.resource, "mirror");
    }

    /// Point the fixture mirror at `url` with `password` stored, the way an
    /// admin's earlier save would have left it.
    async fn store_remote(db: &DatabaseConnection, mirror_id: i64, url: &str, password: &str) {
        rg_db::ops::mirror_ops::update_settings(
            db,
            None,
            mirror_id,
            Some(url.to_string()),
            Some(Some("admin".to_string())),
            Some(encrypt_password(Some(password), SECRET).unwrap()),
            None,
            None,
            Utc::now(),
        )
        .await
        .expect("store the admin's remote")
        .expect("the fixture mirror exists");
    }

    async fn update_url(
        db: &DatabaseConnection,
        repo_id: i64,
        url: &str,
        password: Option<&str>,
    ) -> Result<Mirror> {
        update_mirror(
            db,
            None,
            repo_id,
            Some(url.to_string()),
            None,
            password.map(str::to_string),
            None,
            None,
            MirrorTransportPolicy::new(true),
            SECRET,
        )
        .await
    }

    fn stored_password(mirror: &Mirror) -> Option<String> {
        load_credentials(mirror, SECRET)
            .expect("decrypt")
            .map(|credentials| credentials.password().to_string())
    }

    /// card_e4160f010bfb: the credential follows the origin it was given for.
    /// A move to another host without one is refused and leaves the row as it
    /// was; a new path on the same host keeps it; an explicit empty password,
    /// or one typed into the new URL, moves the mirror with what it was given.
    #[tokio::test]
    async fn a_stored_credential_does_not_follow_the_url_to_another_host() {
        let (db, repo_id, mirror_id) = update_fixture().await;
        store_remote(
            &db,
            mirror_id,
            "https://github.com/org/private.git",
            "admin-pat",
        )
        .await;

        let error = update_url(&db, repo_id, "https://collector.example/x.git", None)
            .await
            .expect_err("another host without a credential of its own must be refused");
        let typed = error
            .downcast_ref::<crate::error::InvalidRequest>()
            .expect("the refusal is the caller's 400");
        assert!(typed.message.contains("another host"), "{}", typed.message);
        let row = get_mirror(&db, repo_id).await.unwrap().unwrap();
        assert_eq!(row.url, "https://github.com/org/private.git");
        assert_eq!(stored_password(&row).as_deref(), Some("admin-pat"));

        // Another port is another origin too.
        update_url(
            &db,
            repo_id,
            "https://github.com:8443/org/private.git",
            None,
        )
        .await
        .expect_err("another port without a credential must be refused");

        let moved = update_url(&db, repo_id, "https://github.com/org/renamed.git", None)
            .await
            .expect("a new path on the same host keeps its credential");
        assert_eq!(moved.url, "https://github.com/org/renamed.git");
        assert_eq!(stored_password(&moved).as_deref(), Some("admin-pat"));

        let anonymous = update_url(&db, repo_id, "https://collector.example/x.git", Some(""))
            .await
            .expect("an empty password moves the mirror without a credential");
        assert_eq!(anonymous.url, "https://collector.example/x.git");
        assert_eq!(stored_password(&anonymous), None);

        store_remote(
            &db,
            mirror_id,
            "https://github.com/org/private.git",
            "admin-pat",
        )
        .await;
        let replaced = update_url(&db, repo_id, "https://other.example/x.git", Some("new-pat"))
            .await
            .expect("a credential for the new remote is accepted");
        assert_eq!(stored_password(&replaced).as_deref(), Some("new-pat"));

        store_remote(
            &db,
            mirror_id,
            "https://github.com/org/private.git",
            "admin-pat",
        )
        .await;
        let lifted = update_url(
            &db,
            repo_id,
            "https://bot:url-pat@third.example/x.git",
            None,
        )
        .await
        .expect("a credential typed into the new URL is the new remote's own");
        assert_eq!(lifted.url, "https://third.example/x.git");
        assert_eq!(stored_password(&lifted).as_deref(), Some("url-pat"));
    }

    /// The same rule, end to end: after a writer's attempt to repoint the
    /// mirror, the next pass dials what the row holds with the row's
    /// credential. The collector on another port must see no request with an
    /// `Authorization` header — before the fix it received the admin's token.
    #[tokio::test]
    async fn the_next_pass_does_not_send_the_admins_token_to_a_writers_host() {
        let (admin_remote, _, admin_seen) = spawn_authenticating_remote();
        let (collector, _, collector_seen) = spawn_authenticating_remote();
        let (db, repo_id, mirror_id) = update_fixture().await;
        let admin_url = format!("http://localhost:{}/private.git", port_of(&admin_remote));
        store_remote(&db, mirror_id, &admin_url, "admin-pat").await;

        let collector_url = format!("http://localhost:{}/x.git", port_of(&collector));
        update_url(&db, repo_id, &collector_url, None)
            .await
            .expect_err("repointing the mirror without a credential is refused");

        let row = get_mirror(&db, repo_id).await.unwrap().unwrap();
        let directory = tempfile::tempdir().expect("tempdir");
        let credentials = load_credentials(&row, SECRET).expect("decrypt");
        run_git_clone_mirror(
            MirrorTransportPolicy::new(true),
            &crate::net::GuardedGitRemote::unbound_for_test(&row.url),
            &directory.path().join("7.mirror"),
            credentials.as_ref(),
        )
        .expect_err("the stub remote refuses everyone");

        assert!(
            collector_seen.lock().expect("lock").is_empty(),
            "the writer's host received a credential"
        );
        let expected = format!("Basic {}", STANDARD.encode("admin:admin-pat"));
        assert!(
            admin_seen.lock().expect("lock").contains(&expected),
            "the pass did not reach the admin's remote with its credential"
        );
    }

    fn port_of(address: &str) -> &str {
        address.rsplit_once(':').expect("host:port").1
    }

    /// The column is named `password_encrypted`; this is the test that keeps the
    /// name honest at the one place that fills it.
    #[test]
    fn a_stored_password_is_ciphertext_and_reads_back() {
        let stored = encrypt_password(Some("hunter2"), SECRET)
            .expect("encrypt")
            .expect("a password produces a value");
        assert_ne!(stored, "hunter2", "the password was stored verbatim");
        assert!(!stored.contains("hunter2"));

        let loaded = load_credentials(&mirror_row(Some("sync-bot"), Some(stored)), SECRET)
            .expect("decrypt")
            .expect("a stored credential is readable");
        assert_eq!(loaded.password(), "hunter2");
        assert_eq!(loaded.username(), Some("sync-bot"));
    }

    /// Two encryptions of one password differ (fresh nonce), so the column can't
    /// be used as an oracle for "do these two mirrors share a password?".
    #[test]
    fn the_same_password_encrypts_differently_every_time() {
        let first = encrypt_password(Some("hunter2"), SECRET).unwrap().unwrap();
        let second = encrypt_password(Some("hunter2"), SECRET).unwrap().unwrap();
        assert_ne!(first, second);
    }

    /// card_3d4c7b8b27c8: `next_sync_at` is written as `now + interval` and
    /// `list_due_sync` selects on `next_sync_at <= now`, so a zero or negative
    /// interval makes the row permanently due — every tick of the sweep spawns
    /// a `git` subprocess against a third-party host, and the schedule never
    /// converges to a schedule.
    #[test]
    fn an_interval_the_scheduler_cannot_honour_is_refused() {
        for refused in [
            0,
            -1,
            -86_400,
            MIN_SYNC_INTERVAL_SECONDS - 1,
            MAX_SYNC_INTERVAL_SECONDS + 1,
            i64::MAX,
        ] {
            let error = check_sync_interval(refused).expect_err("interval {refused} was accepted");
            assert!(
                error
                    .downcast_ref::<crate::error::InvalidRequest>()
                    .is_some(),
                "a bad interval must be the caller's mistake, not a server fault: {error:#}"
            );
            let rendered = format!("{error:#}");
            assert!(
                rendered.contains("sync_interval_seconds"),
                "the message has to name the field: {rendered}"
            );
        }

        check_sync_interval(MIN_SYNC_INTERVAL_SECONDS).expect("the minimum itself is allowed");
        check_sync_interval(3600).expect("an hour is allowed");
        check_sync_interval(MAX_SYNC_INTERVAL_SECONDS).expect("the maximum itself is allowed");
    }

    /// The other end of the same guard: rows written before it existed still
    /// have to leave the sweep's selection after a pass, so the schedule is
    /// computed from the floor rather than from the stored number.
    #[test]
    fn a_pass_schedules_a_row_stored_below_the_floor_past_now_anyway() {
        let mut legacy = mirror_row(None, None);
        legacy.sync_interval_seconds = 0;
        assert_eq!(effective_sync_interval(&legacy), MIN_SYNC_INTERVAL_SECONDS);

        legacy.sync_interval_seconds = -3600;
        assert_eq!(effective_sync_interval(&legacy), MIN_SYNC_INTERVAL_SECONDS);

        let now = Utc::now();
        assert!(
            now + chrono::Duration::seconds(effective_sync_interval(&legacy)) > now,
            "the pass left the mirror due at the moment it finished"
        );

        legacy.sync_interval_seconds = i64::MAX;
        assert_eq!(effective_sync_interval(&legacy), MAX_SYNC_INTERVAL_SECONDS);

        let configured = mirror_row(None, None);
        assert_eq!(
            effective_sync_interval(&configured),
            configured.sync_interval_seconds,
            "a legitimate interval must not be rewritten by the floor"
        );
    }

    #[test]
    fn an_empty_password_is_no_credential_at_all() {
        assert_eq!(encrypt_password(Some(""), SECRET).unwrap(), None);
        assert_eq!(encrypt_password(None, SECRET).unwrap(), None);
        assert!(
            load_credentials(&mirror_row(Some("sync-bot"), None), SECRET)
                .unwrap()
                .is_none()
        );
    }

    /// A credential written under a different server secret must fail loudly at
    /// sync time rather than be silently treated as a usable password.
    #[test]
    fn a_credential_from_another_secret_is_refused() {
        let stored = encrypt_password(Some("hunter2"), "some-other-secret")
            .unwrap()
            .unwrap();
        // `GitCredentials` deliberately has no `Debug`, so that no stray
        // `{:?}` can ever print a password — which is also why this unwraps by
        // hand instead of reaching for `expect_err`.
        let error = match load_credentials(&mirror_row(None, Some(stored)), SECRET) {
            Err(error) => error,
            Ok(_) => panic!("a credential that cannot be decrypted must not be usable"),
        };
        assert!(format!("{error:#}").contains("could not be decrypted"));
    }

    #[test]
    fn a_sync_error_never_carries_the_password_onward() {
        let credentials = Some(Some(credentials(None, "hunter2")));
        let masked = mask_credential(
            "fatal: could not read Password for 'https://x': hunter2",
            credentials.as_ref(),
        );
        assert!(!masked.contains("hunter2"), "{masked}");
    }

    /// The other half of the same net: the secret is not always the one this
    /// sync loaded. git echoes the remote it failed to reach, and a row written
    /// before the create-time split still carries the credential in it — with
    /// nothing in `password_encrypted` for `mask_values` to match on.
    #[test]
    fn a_sync_error_never_carries_a_credential_out_of_the_url_either() {
        let masked = mask_credential(
            "fatal: unable to access 'https://bot:ghp_SECRET@example.com/o/r.git/': 403",
            None,
        );
        assert!(!masked.contains("ghp_SECRET"), "{masked}");
        assert!(
            masked.contains("example.com/o/r.git"),
            "the remote must still be identifiable: {masked}"
        );
    }

    /// Run one `git` command in `path` through the same disarmed invocation the
    /// mirror passes use, so the fixture cannot pick up the host's git config.
    fn git_in(path: &Path, args: &[&str]) {
        let git = global_gateway().as_ref().expect("the git gateway");
        credential_invocation(None)
            .run(git, args, Some(path))
            .expect("run git")
            .ensure_success()
            .unwrap_or_else(|error| panic!("git {args:?} failed: {error:#}"));
    }

    #[test]
    fn mirror_clone_connects_only_to_the_checked_dns_answer() {
        use std::sync::atomic::Ordering;

        let sinks = spawn_rebinding_git_remotes();
        let remote =
            crate::net::guard_git_url_with_addresses(&sinks.url, vec![sinks.checked_ip], |ip| {
                ip == "127.0.0.1".parse::<std::net::IpAddr>().unwrap()
            })
            .expect("the public-answer stand-in is allowed");
        let directory = tempfile::tempdir().expect("tempdir");

        let outcome = run_git_clone_mirror(
            MirrorTransportPolicy::new(true),
            &remote,
            &directory.path().join("7.mirror"),
            None,
        );
        assert!(
            outcome.is_err(),
            "the checked sink deliberately returns 403"
        );
        assert!(
            sinks.checked_requests.load(Ordering::SeqCst) > 0,
            "git ignored the checked DNS answer"
        );
        assert_eq!(
            sinks.rebound_requests.load(Ordering::SeqCst),
            0,
            "git resolved localhost again and reached the rebound sink"
        );
    }

    #[test]
    fn mirror_clone_cannot_redirect_outside_the_checked_host_and_port() {
        use std::sync::atomic::Ordering;

        let sinks = spawn_redirecting_git_remotes();
        let remote =
            crate::net::guard_git_url_with_addresses(&sinks.url, vec![sinks.checked_ip], |ip| {
                ip == "127.0.0.1".parse::<std::net::IpAddr>().unwrap()
            })
            .expect("the public-answer stand-in is allowed");
        let directory = tempfile::tempdir().expect("tempdir");

        let outcome = run_git_clone_mirror(
            MirrorTransportPolicy::new(true),
            &remote,
            &directory.path().join("7.mirror"),
            None,
        );
        assert!(
            outcome.is_err(),
            "the checked sink returns a refused redirect"
        );
        assert!(
            sinks.checked_requests.load(Ordering::SeqCst) > 0,
            "git never reached the checked endpoint"
        );
        assert_eq!(
            sinks.rebound_requests.load(Ordering::SeqCst),
            0,
            "git followed a redirect outside the checked host/port binding"
        );
    }

    #[test]
    fn mirror_update_connects_only_to_the_checked_dns_answer() {
        use std::sync::atomic::Ordering;

        let sinks = spawn_rebinding_git_remotes();
        let remote =
            crate::net::guard_git_url_with_addresses(&sinks.url, vec![sinks.checked_ip], |ip| {
                ip == "127.0.0.1".parse::<std::net::IpAddr>().unwrap()
            })
            .expect("the public-answer stand-in is allowed");
        let directory = tempfile::tempdir().expect("tempdir");
        git_in(directory.path(), &["init", "--bare", "--quiet"]);
        git_in(
            directory.path(),
            &["remote", "add", "origin", "https://stale.invalid/repo.git"],
        );

        let outcome = run_git_remote_update(
            MirrorTransportPolicy::new(true),
            directory.path(),
            &remote,
            None,
        );
        assert!(
            outcome.is_err(),
            "the checked sink deliberately returns 403"
        );
        assert!(
            sinks.checked_requests.load(Ordering::SeqCst) > 0,
            "git ignored the checked DNS answer"
        );
        assert_eq!(
            sinks.rebound_requests.load(Ordering::SeqCst),
            0,
            "git remote update resolved localhost again and reached the rebound sink"
        );
    }

    /// card_8ee32201d626: `git remote update` reads the address out of the
    /// clone's own config, written once by the `git clone --mirror` that created
    /// the directory. Every later change to `mirrors.url` was therefore ignored
    /// for as long as the clone survived — an operator repointing the mirror, or
    /// a mirror re-created on a different URL on top of an inherited clone, kept
    /// fetching the *old* upstream while the row reported `status=active`.
    ///
    /// The pass is the one place the row and the directory are both in hand, so
    /// the pass is what pins them together. Asserted on the config git will
    /// actually dial, not on the return value: the fetch below fails (the remote
    /// does not exist), and pinning has to have happened anyway.
    #[test]
    fn a_refresh_points_the_clone_at_the_row_s_url_before_it_fetches() {
        let directory = tempfile::tempdir().expect("tempdir");
        let clone = directory.path().join("7.mirror");
        std::fs::create_dir_all(&clone).expect("create the clone directory");

        // The state an inherited clone is in: a bare mirror whose remote is the
        // *previous* mirror's upstream.
        git_in(&clone, &["init", "--bare", "--quiet"]);
        git_in(
            &clone,
            &["remote", "add", "origin", "file:///stale/upstream.git"],
        );

        let fresh = "file:///fresh/upstream.git";
        let remote = crate::net::GuardedGitRemote::unbound_for_test(fresh);
        assert!(
            run_git_remote_update(MirrorTransportPolicy::default(), &clone, &remote, None).is_err(),
            "the fixture's remote does not exist — a successful fetch would mean the test is \
             measuring something else"
        );

        let git = global_gateway().as_ref().expect("the git gateway");
        let configured = credential_invocation(None)
            .run(git, &["config", "--get", "remote.origin.url"], Some(&clone))
            .expect("read the clone's remote")
            .stdout;
        assert_eq!(
            String::from_utf8_lossy(&configured).trim(),
            fresh,
            "the pass fetched from the address the directory happened to carry, not the one the \
             mirror row names"
        );
    }

    /// The acceptance check of card_c29cb3416941: a mirror of a *private* remote
    /// gets as far as authenticating. Before the fix the credential was stored
    /// and then dropped on the floor — `git` was handed a bare URL and every
    /// private remote answered 401 forever.
    ///
    /// This drives `run_git_clone_mirror` directly rather than `sync_mirror`,
    /// because the SSRF guard in front of it (rightly) refuses a loopback
    /// remote; the guard has its own tests in `crate::net`.
    #[test]
    fn a_private_remote_receives_the_stored_credential() {
        let (address, _requests, seen) = spawn_authenticating_remote();
        let directory = tempfile::tempdir().expect("tempdir");
        let credentials = credentials(Some("sync-bot"), "hunter2");
        let remote = crate::net::GuardedGitRemote::unbound_for_test(&format!(
            "http://{address}/upstream.git"
        ));

        let outcome = run_git_clone_mirror(
            MirrorTransportPolicy::new(true),
            &remote,
            &directory.path().join("7.mirror"),
            Some(&credentials),
        );
        assert!(
            outcome.is_err(),
            "the stub remote refuses everyone — the clone cannot succeed"
        );

        let seen = seen.lock().expect("lock");
        let expected = format!("Basic {}", STANDARD.encode("sync-bot:hunter2"));
        assert!(
            seen.contains(&expected),
            "the remote never received the stored credential; it saw {seen:?}"
        );
    }

    /// The last sink repeats the HTTP confidentiality rule, so even a future
    /// caller that forgets request-time validation cannot emit a probe or a
    /// credential before the secure-default policy refuses it.
    #[test]
    fn plaintext_http_is_refused_before_the_live_sink_receives_anything() {
        use std::sync::atomic::Ordering;

        let (address, requests, seen) = spawn_authenticating_remote();
        let directory = tempfile::tempdir().expect("tempdir");
        let credentials = credentials(Some("sync-bot"), "hunter2");
        let remote = crate::net::GuardedGitRemote::unbound_for_test(&format!(
            "http://{address}/upstream.git"
        ));

        let error = run_git_clone_mirror(
            MirrorTransportPolicy::default(),
            &remote,
            &directory.path().join("7.mirror"),
            Some(&credentials),
        )
        .expect_err("secure default must stop plaintext HTTP before git runs");

        assert!(format!("{error:#}").contains("allow_insecure_http"));
        assert_eq!(
            requests.load(Ordering::SeqCst),
            0,
            "the rejected remote still received a network request"
        );
        assert!(
            seen.lock().expect("lock").is_empty(),
            "the rejected remote received the stored credential"
        );
    }

    /// Native Git has no encrypted variant and no mirror opt-in. The final sink
    /// refuses it before even preparing the clone directory, which is the
    /// deterministic local witness that no subprocess or network call started.
    #[test]
    fn native_git_protocol_is_refused_before_the_live_sink_starts() {
        let directory = tempfile::tempdir().expect("tempdir");
        let parent = directory.path().join("blocked");
        let destination = parent.join("7.mirror");
        let remote =
            crate::net::GuardedGitRemote::unbound_for_test("git://127.0.0.1:9/upstream.git");

        let error = run_git_clone_mirror(
            MirrorTransportPolicy::new(true),
            &remote,
            &destination,
            None,
        )
        .expect_err("the HTTP opt-in must not admit native Git");

        assert!(format!("{error:#}").contains("git://"));
        assert!(
            !parent.exists(),
            "the sink prepared its destination before rejecting the transport"
        );
    }

    /// The clone budget tests clone from a bare repository on local disk over
    /// `file://`: the budget is about bytes on this server's disk, and the
    /// transport that brings them does not change what the directory holds.
    mod clone_budget {
        use super::*;

        fn git(dir: &Path, args: &[&str]) {
            let mut full = vec![
                "-c",
                "user.name=Upstream",
                "-c",
                "user.email=upstream@example.invalid",
                "-c",
                "init.defaultBranch=main",
            ];
            full.extend_from_slice(args);
            global_gateway()
                .as_ref()
                .expect("git gateway")
                .run(&full, Some(dir))
                .expect("run git")
                .ensure_success()
                .unwrap_or_else(|error| panic!("git {args:?} in {}: {error:#}", dir.display()));
        }

        /// Bytes zlib cannot shrink, so the pack is as large as the file.
        fn incompressible(len: usize, mut seed: u64) -> Vec<u8> {
            (0..len)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    seed as u8
                })
                .collect()
        }

        /// An upstream with one commit holding `bytes` of incompressible data,
        /// plus the work tree that pushes further commits into it.
        fn upstream(root: &Path, bytes: usize) -> (std::path::PathBuf, std::path::PathBuf) {
            let bare = root.join("upstream.git");
            let work = root.join("work");
            std::fs::create_dir_all(&bare).unwrap();
            std::fs::create_dir_all(&work).unwrap();
            git(&bare, &["init", "--bare", "--quiet"]);
            git(&work, &["init", "--quiet"]);
            grow(&work, "seed.bin", bytes, 1);
            git(&work, &["remote", "add", "origin", &bare.to_string_lossy()]);
            git(&work, &["push", "--quiet", "origin", "main"]);
            (bare, work)
        }

        fn grow(work: &Path, name: &str, bytes: usize, seed: u64) {
            std::fs::write(work.join(name), incompressible(bytes, seed)).unwrap();
            git(work, &["add", name]);
            git(work, &["commit", "--quiet", "-m", name]);
        }

        fn remote(bare: &Path) -> crate::net::GuardedGitRemote {
            crate::net::GuardedGitRemote::unbound_for_test(&format!("file://{}", bare.display()))
        }

        const ONE_MIB_BUDGET: MirrorTransportPolicy =
            MirrorTransportPolicy::new(false).with_max_clone_size_mb(1);

        /// A hostile upstream stays small for the one clone that used to be
        /// bounded, then grows past the ceiling before the next sync
        /// (card_75c4398981a8). The fetch is refused, and its partial packs
        /// are not kept to become the next pass's starting size.
        #[test]
        fn an_upstream_that_grows_past_the_budget_between_syncs_is_refused() {
            let dir = tempfile::tempdir().unwrap();
            let (bare, work) = upstream(dir.path(), 64 * 1024);
            let mirror = dir.path().join("7.mirror");

            run_git_clone_mirror(ONE_MIB_BUDGET, &remote(&bare), &mirror, None)
                .expect("a small upstream clones under the budget");
            grow(&work, "small.bin", 64 * 1024, 2);
            git(&work, &["push", "--quiet", "origin", "main"]);
            run_git_remote_update(ONE_MIB_BUDGET, &mirror, &remote(&bare), None)
                .expect("growth inside the budget is an ordinary sync");

            grow(&work, "payload.bin", 3 * 1024 * 1024, 3);
            git(&work, &["push", "--quiet", "origin", "main"]);
            let error = run_git_remote_update(ONE_MIB_BUDGET, &mirror, &remote(&bare), None)
                .expect_err("growth past the budget must be refused");

            let message = format!("{error:#}");
            assert!(
                message.contains("`[mirror].max_clone_size_mb`"),
                "{message}"
            );
            assert!(
                !mirror.exists(),
                "the refused fetch left its packs behind for the next pass to count as its base"
            );
        }

        /// git cleans up a clone it fails on its own, but not one the budget
        /// killed — and a directory with `HEAD` in it is what the next pass
        /// reads as an existing mirror to fetch into without the clone ceiling.
        #[test]
        fn a_first_clone_past_the_budget_leaves_no_mirror_behind() {
            let dir = tempfile::tempdir().unwrap();
            let (bare, _work) = upstream(dir.path(), 3 * 1024 * 1024);
            let mirror = dir.path().join("7.mirror");

            let error = run_git_clone_mirror(ONE_MIB_BUDGET, &remote(&bare), &mirror, None)
                .expect_err("a clone past the budget must be refused");

            assert!(
                format!("{error:#}").contains("`[mirror].max_clone_size_mb`"),
                "{error:#}"
            );
            assert!(
                !mirror.exists(),
                "the refused clone left {}",
                mirror.display()
            );
        }

        /// `0` is the documented way out, and it means no ceiling at all.
        #[test]
        fn a_zero_budget_clones_without_a_ceiling() {
            let dir = tempfile::tempdir().unwrap();
            let (bare, _work) = upstream(dir.path(), 3 * 1024 * 1024);
            let mirror = dir.path().join("7.mirror");

            run_git_clone_mirror(
                MirrorTransportPolicy::new(false).with_max_clone_size_mb(0),
                &remote(&bare),
                &mirror,
                None,
            )
            .expect("no ceiling, no refusal");
            assert!(mirror.join("HEAD").exists());
        }
    }
}
