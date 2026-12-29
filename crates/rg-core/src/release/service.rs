//! Release service — business logic for releases.

use anyhow::{Context, Result};
use chrono::Utc;
use sea_orm::{
    ActiveValue::Set, ColumnTrait as _, DatabaseConnection, EntityTrait as _, QueryFilter as _,
    TransactionTrait as _,
};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use tokio::io::AsyncReadExt;

use rg_db::{
    entities::release::{self, ActiveModel as ReleaseActiveModel, Model as Release},
    entities::release_asset::{self, ActiveModel as AssetActiveModel, Model as Asset},
};

use crate::audit::AuditEvent;
use crate::blob_storage::{BlobKey, BlobStorage};
use crate::db::DbPools;
use crate::deletion_recovery::{self, row_deletion, RowDeletion};
use crate::repo::service::keep_storage_in_place;

/// Refuse release fields the database would not hold the same way on every
/// backend: the one-line ones are `VARCHAR(255)` on MySQL.
fn check_release_lengths(
    tag_name: &str,
    title: &str,
    body: Option<&str>,
    target_commitish: &str,
) -> Result<()> {
    use crate::text_limits::{check, check_optional, MAX_BODY_CHARS, MAX_LINE_CHARS};
    check("tag_name", tag_name, MAX_LINE_CHARS)?;
    check("title", title, MAX_LINE_CHARS)?;
    check("target_commitish", target_commitish, MAX_LINE_CHARS)?;
    check_optional("body", body, MAX_BODY_CHARS)
}

/// Create a new release.
#[allow(clippy::too_many_arguments)]
pub async fn create_release(
    db: &impl crate::db::DbPools,
    repo_id: i64,
    author_id: i64,
    tag_name: &str,
    title: &str,
    body: Option<&str>,
    target_commitish: &str,
    is_draft: bool,
    is_prerelease: bool,
    _repo_path: &std::path::Path,
) -> Result<Release> {
    let pools = db.owned();
    let db = pools.read();
    let row = release_row(
        repo_id,
        author_id,
        tag_name,
        title,
        body,
        target_commitish,
        is_draft,
        is_prerelease,
        Utc::now(),
    )?;

    // Check for duplicate tag. This read is the fast path only — the row can
    // still appear between here and the insert below, which is why the insert
    // classifies its own failure rather than trusting this answer.
    if rg_db::ops::release_ops::find_by_repo_and_tag(db, repo_id, tag_name)
        .await?
        .is_some()
    {
        return Err(tag_already_released(tag_name));
    }
    let release = insert_release(db, row)
        .await?
        .ok_or_else(|| tag_already_released(tag_name))?;
    announce_created(&pools, &release, Some(author_id)).await;
    Ok(release)
}

/// Write the row of a release, or `None` when its tag has one.
///
/// Losing the `idx_releases_repo_tag_unique` race is the same outcome a read
/// beforehand reports, reached a moment later: someone else published the tag
/// first. Only that one loss is folded — any other write failure stays an error.
async fn insert_release(
    db: &DatabaseConnection,
    row: ReleaseActiveModel,
) -> Result<Option<Release>> {
    match rg_db::ops::release_ops::create(db, row).await {
        Ok(release) => Ok(Some(release)),
        Err(error) if rg_db::is_unique_violation_anyhow(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

/// The row of a new release dated `published_at` — now, or for one an import
/// brings over the date its source published it on (card_68e006f5a39c). The
/// release list is ordered by this date, so a release dated by when the import
/// ran would sort by the order the source listed them in, which is newest
/// first: the latest release at the bottom.
#[allow(clippy::too_many_arguments)]
pub(crate) fn release_row(
    repo_id: i64,
    author_id: i64,
    tag_name: &str,
    title: &str,
    body: Option<&str>,
    target_commitish: &str,
    is_draft: bool,
    is_prerelease: bool,
    published_at: chrono::DateTime<Utc>,
) -> Result<ReleaseActiveModel> {
    if tag_name.is_empty() {
        return Err(crate::error::invalid_request("tag_name cannot be empty"));
    }
    if title.is_empty() {
        return Err(crate::error::invalid_request("title cannot be empty"));
    }
    check_release_lengths(tag_name, title, body, target_commitish)?;
    Ok(ReleaseActiveModel {
        repo_id: Set(repo_id),
        author_id: Set(Some(author_id)),
        tag_name: Set(tag_name.to_string()),
        title: Set(title.to_string()),
        body: Set(body.map(str::to_string)),
        target_commitish: Set(target_commitish.to_string()),
        is_draft: Set(is_draft),
        is_prerelease: Set(is_prerelease),
        created_at: Set(published_at),
        updated_at: Set(published_at),
        ..Default::default()
    })
}

/// The one answer to a tag that has a release, whether a read or a losing
/// insert noticed — so a caller cannot tell which, and no constraint text
/// leaks.
///
/// `Conflict`, not `InvalidRequest`: the tag is well-formed (an empty one is
/// the request's own fault and stays a 400) and an existing release refuses it.
/// Editing the request cannot help; publishing under another tag, or deleting
/// that release, can.
pub(crate) fn tag_already_released(tag_name: &str) -> anyhow::Error {
    crate::error::conflict(format!("release with tag '{tag_name}' already exists"))
}

/// Tell the repository's webhooks about a release that has just become public.
///
/// A draft is shown to those who may write to the repository, and a webhook
/// carries it to whoever listens. So one is announced when it is published and
/// not when it is saved, wherever it comes from (card_dc822f3f0575). Its sender is
/// whoever published it, who need not be the draft's author.
pub(crate) async fn announce_created(
    pools: &crate::db::Db,
    release: &Release,
    published_by: Option<i64>,
) {
    if release.is_draft {
        return;
    }
    let payload = serde_json::json!({
        "id": release.id,
        "repo_id": release.repo_id,
        "tag_name": release.tag_name,
        "title": release.title,
        "body": release.body,
        "is_draft": release.is_draft,
        "is_prerelease": release.is_prerelease,
        "author_id": release.author_id,
    });
    if let Err(e) = crate::webhook::service::trigger_release_created(
        pools,
        release.repo_id,
        published_by,
        &payload,
    )
    .await
    {
        tracing::warn!(error = %format!("{e:#}"), "failed to trigger release.created webhook");
    }
}

/// Make sure the tag a release names exists in git, creating it at
/// `target_commitish` when it does not (card_4d406b01b722).
///
/// An existing tag is the release's tag, whatever the target says — the
/// target only says where a *new* tag goes. A new one is a lightweight tag
/// moved under the same rules a `git push` of it meets
/// ([`crate::repo::refs::create_tag`]): tag protection, the token's narrowing,
/// the server's own namespaces. A target that names no commit is the
/// caller's mistake ([`crate::error::InvalidRequest`]).
///
/// Returns the ref update when a tag was created, for the post-push hooks.
pub async fn ensure_release_tag(
    db: &DatabaseConnection,
    repo_path: &Path,
    repo_id: i64,
    actor_id: i64,
    tag_name: &str,
    target_commitish: &str,
) -> Result<Option<rg_git::protocol::receive_pack::RefUpdate>> {
    let refname = format!("refs/tags/{tag_name}");
    if rg_git::refname::validate_refname(&refname).is_err() {
        return Err(crate::error::invalid_request(format!(
            "'{tag_name}' is not a valid tag name"
        )));
    }
    // Enforce the same tag-protection, pull-mirror, and token-scope rules as
    // pushing this tag — even when the tag already exists in git — so a user
    // barred from pushing a protected tag cannot publish a release on it and
    // trigger `on: release` CI with tag-level secrets.
    crate::repo::refs::check_ref_push_allowed(db, repo_id, Some(actor_id), &refname).await?;
    let exists = || {
        let refname = refname.clone();
        crate::repo::refs::run_ref_read(repo_path, "check release tag", move |path| {
            Ok(crate::repo::refs::ref_value(path, &refname)?.is_some())
        })
    };
    if exists().await? {
        return Ok(None);
    }
    let created = crate::repo::refs::create_tag(
        db,
        repo_path,
        repo_id,
        Some(actor_id),
        tag_name,
        target_commitish,
    )
    .await;
    match created {
        Ok(tag) => Ok(Some(tag)),
        // Somebody else created it in between, and it is the release's tag.
        Err(_) if exists().await.unwrap_or(false) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Create a release the way a person does: its tag exists in git when the
/// release is published, or the release is refused (card_4d406b01b722).
///
/// * The tag already exists → the release is recorded against it.
/// * It does not → a non-draft release creates it at `target_commitish`; a
///   draft only checks that the target names a commit and creates the tag when
///   it is published ([`ensure_release_tag`] from the update path), as forges
///   do, so an abandoned draft leaves no tag behind.
///
/// The row comes before the tag, as a draft, and is published once the tag is
/// there. So of several requests for one tag the row picks one, no reader sees a
/// release without its tag, and nobody ever has to take a tag back that another
/// release may have been given (card_ae9e3de4fe5b). A tag that is refused takes
/// the draft with it. Whatever else stops halfway leaves the draft, and the same
/// request sent again finds it, says exactly what it says, and finishes it.
///
/// `tag_created` hears of the tag if this call is the one that created it, for
/// the caller's post-push hooks (`tag.created`, CI on tags). That is said even
/// if the release then goes to another request.
#[allow(clippy::too_many_arguments)]
pub async fn publish_release(
    db: &impl crate::db::DbPools,
    repo_path: &Path,
    repo_id: i64,
    author_id: i64,
    tag_name: &str,
    title: &str,
    body: Option<&str>,
    target_commitish: &str,
    is_draft: bool,
    is_prerelease: bool,
    tag_created: impl FnOnce(rg_git::protocol::receive_pack::RefUpdate) + Send,
) -> Result<ReleaseChanges> {
    publish_release_with_hook(
        db,
        repo_path,
        repo_id,
        author_id,
        tag_name,
        title,
        body,
        target_commitish,
        is_draft,
        is_prerelease,
        tag_created,
        || std::future::ready(Ok(())),
    )
    .await
}

/// [`publish_release`] with a test seam invoked right after [`ensure_release_tag`]
/// and before the shared locked publication transaction begins.
#[allow(clippy::too_many_arguments)]
async fn publish_release_with_hook<F, Fut>(
    db: &impl crate::db::DbPools,
    repo_path: &Path,
    repo_id: i64,
    author_id: i64,
    tag_name: &str,
    title: &str,
    body: Option<&str>,
    target_commitish: &str,
    is_draft: bool,
    is_prerelease: bool,
    tag_created: impl FnOnce(rg_git::protocol::receive_pack::RefUpdate) + Send,
    after_tag_check: F,
) -> Result<ReleaseChanges>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    let pools = db.owned();
    let read_db = pools.read();
    let write_db = pools.write();
    let row = release_row(
        repo_id,
        author_id,
        tag_name,
        title,
        body,
        target_commitish,
        true,
        is_prerelease,
        Utc::now(),
    )?;
    if is_draft {
        check_release_target(repo_path, tag_name, target_commitish).await?;
        let draft = create_release(
            &pools,
            repo_id,
            author_id,
            tag_name,
            title,
            body,
            target_commitish,
            true,
            is_prerelease,
            repo_path,
        )
        .await?;
        return Ok(ReleaseChanges {
            release: Box::new(draft),
            published: false,
            draft_changed: None,
            prerelease_changed: None,
        });
    }
    let expectation = ResumeDraftExpectation {
        author_id,
        tag_name: tag_name.to_owned(),
        title: title.to_owned(),
        body: body.map(str::to_owned),
        target_commitish: target_commitish.to_owned(),
        is_prerelease,
    };
    let find = || rg_db::ops::release_ops::find_by_repo_and_tag(read_db, repo_id, tag_name);
    let found = find().await?;
    if found
        .as_ref()
        .is_some_and(|found| !expectation.matches(found))
    {
        return Err(tag_already_released(tag_name));
    }
    check_release_target(repo_path, tag_name, target_commitish).await?;

    let (release, inserted) = match found {
        Some(found) => (found, false),
        None => match insert_release(write_db, row).await? {
            Some(release) => (release, true),
            None => match find().await?.filter(|found| expectation.matches(found)) {
                Some(found) => (found, false),
                None => return Err(tag_already_released(tag_name)),
            },
        },
    };

    let tag = ensure_release_tag(
        read_db,
        repo_path,
        repo_id,
        author_id,
        tag_name,
        target_commitish,
    )
    .await;
    match tag {
        Ok(Some(tag)) => tag_created(tag),
        Ok(None) => {}
        Err(error) => {
            if inserted {
                if let Err(undo) = rg_db::ops::release_ops::delete_draft(write_db, release.id).await
                {
                    tracing::warn!(
                        release_id = release.id,
                        error = %format!("{undo:#}"),
                        "a release whose tag was refused stays behind as a draft"
                    );
                }
            }
            return Err(error);
        }
    }

    match commit_release_mutation(
        &pools,
        repo_id,
        release.id,
        None,
        None,
        Some(false),
        None,
        author_id,
        true,
        Some(expectation),
        after_tag_check,
    )
    .await?
    {
        ReleaseUpdate::Updated(changes) => {
            if !changes.published {
                return Err(tag_already_released(tag_name));
            }
            Ok(changes)
        }
        ReleaseUpdate::NeedsPublishCheck => {
            unreachable!("publish_release always passes allow_publish = true")
        }
    }
}

/// Refuse a tag name git would not take, and a target that names no commit where
/// the tag is still to be created, before anything is written.
async fn check_release_target(
    repo_path: &Path,
    tag_name: &str,
    target_commitish: &str,
) -> Result<()> {
    let refname = format!("refs/tags/{tag_name}");
    if rg_git::refname::validate_refname(&refname).is_err() {
        return Err(crate::error::invalid_request(format!(
            "'{tag_name}' is not a valid tag name"
        )));
    }
    let target_commitish = target_commitish.to_owned();
    crate::repo::refs::run_ref_read(repo_path, "check release tag and target", move |path| {
        if crate::repo::refs::ref_value(path, &refname)?.is_none() {
            crate::repo::refs::resolve_commit(path, &target_commitish)?;
        }
        Ok(())
    })
    .await
}

/// List releases for a repository.
pub async fn list_releases(
    db: &DatabaseConnection,
    repo_id: i64,
    include_drafts: bool,
    offset: u64,
    limit: u64,
) -> Result<(Vec<Release>, i64)> {
    rg_db::ops::release_ops::list_by_repo(db, repo_id, include_drafts, offset, limit).await
}

/// Get a release by ID.
///
/// The miss is typed (`rg_core::error::NotFound`) so the HTTP layer can tell it
/// apart from a failed lookup: a database outage here must not be reported to
/// the client as "the release was deleted".
pub async fn get_release(db: &DatabaseConnection, id: i64) -> Result<Release> {
    rg_db::ops::release_ops::find_by_id(db, id)
        .await?
        .ok_or_else(|| crate::error::not_found("release"))
}

/// Committed release row together with the exact field transitions performed
/// by this update request (used for CI dispatch, notifications, and audit).
#[derive(Debug)]
pub struct ReleaseChanges {
    pub release: Box<Release>,
    /// `true` iff this call atomically transitioned `is_draft` from `true` to `false`.
    pub published: bool,
    /// `Some(next)` iff this call changed `is_draft` to `next`.
    pub draft_changed: Option<bool>,
    /// `Some(next)` iff this call changed `is_prerelease` to `next`.
    pub prerelease_changed: Option<bool>,
}

/// Outcome of [`update_release_guarded`].
#[derive(Debug)]
pub enum ReleaseUpdate {
    /// The release was updated with its exact committed field transitions.
    Updated(ReleaseChanges),
    /// The caller passed `allow_publish = false` (its pre-read snapshot saw an
    /// already-published release and skipped tag checks), but the row in the
    /// database is currently a draft and `is_draft == Some(false)` was
    /// requested. The write was aborted; the caller must re-read and run tag
    /// checks before retrying.
    NeedsPublishCheck,
}

/// Expected draft fields when `POST /releases` resumes and publishes an
/// existing draft through the shared locked transaction.
#[derive(Clone, Debug)]
struct ResumeDraftExpectation {
    author_id: i64,
    tag_name: String,
    title: String,
    body: Option<String>,
    target_commitish: String,
    is_prerelease: bool,
}

impl ResumeDraftExpectation {
    fn matches(&self, current: &Release) -> bool {
        current.is_draft
            && current.author_id == Some(self.author_id)
            && current.title == self.title
            && current.body.as_deref() == self.body.as_deref()
            && current.target_commitish == self.target_commitish
            && current.is_prerelease == self.is_prerelease
    }
}

/// Re-verify under the already-held repository lock that `repo_id` is still
/// live (not soft-deleted) and `actor_id` is still an active user with write
/// permission on it.
async fn require_live_repo_write(
    tx: &sea_orm::DatabaseTransaction,
    repo_id: i64,
    actor_id: i64,
) -> Result<()> {
    let Some(repo) = rg_db::entities::repository::Entity::find_by_id(repo_id)
        .filter(rg_db::entities::repository::Column::DeletedAt.is_null())
        .one(tx)
        .await
        .context("db: read locked repository")?
    else {
        return Err(crate::error::not_found("repository"));
    };
    let usable = rg_db::ops::user_ops::find_by_id(tx, actor_id)
        .await?
        .is_some_and(|user| user.is_usable());
    if !usable || !crate::repo::service::can_write_repo_uncached(tx, &repo, Some(actor_id)).await? {
        return Err(crate::error::forbidden("write access denied"));
    }
    Ok(())
}

/// Re-check the DB-side tag-publication policy (valid tag name, token
/// `write_ref_prefix`, pull-mirror read-only state, and protected-tag rules for
/// `actor_id`) inside the locked release-update transaction (already holding
/// the repository row lock), without touching Git under locks. Returns the
/// same refusal kinds and messages as [`ensure_release_tag`] /
/// [`crate::repo::refs::check_ref_push_allowed`].
async fn check_release_tag_publish_policy_in_tx(
    tx: &sea_orm::DatabaseTransaction,
    repo_id: i64,
    actor_id: i64,
    tag_name: &str,
) -> Result<()> {
    let refname = format!("refs/tags/{tag_name}");
    if rg_git::refname::validate_refname(&refname).is_err() {
        return Err(crate::error::invalid_request(format!(
            "'{tag_name}' is not a valid tag name"
        )));
    }
    if let Some(credential) = crate::auth::credential_context::current() {
        if let Some(scope) = credential.write_ref_prefix.as_deref() {
            if !rg_git::protocol::receive_pack::ref_write_admitted(scope, &refname, false) {
                return Err(crate::error::forbidden(
                    rg_git::protocol::receive_pack::write_scope_refusal(&refname),
                ));
            }
        }
    }
    if let Some(reason) = crate::mirror::write_guard::read_only_reason(tx, repo_id).await? {
        return Err(crate::error::conflict(reason));
    }
    let tag_rules = rg_db::ops::protected_tag_ops::list_rules_by_repo(tx, repo_id)
        .await
        .context("load tag protections")?;
    let rejected = crate::branch_protection::push_rules::tag_protection_rejected_refs(
        tag_rules,
        Some(actor_id),
    )?;
    for (pattern, reason) in rejected {
        if rg_git::protocol::receive_pack::ref_matches_rejection_pattern(&refname, &pattern) {
            return Err(crate::error::conflict(reason));
        }
    }
    Ok(())
}

/// Update a release and announce it if this call atomically transitioned a
/// draft to published.
///
/// Shares [`commit_release_mutation`] with [`publish_release`]: locks the
/// repository row first (before any plain SELECT), re-verifies live repository
/// and write access, locks the release row, computes transitions once, refuses
/// to publish unless `allow_publish` is `true`, and re-verifies tag-protection,
/// pull-mirror, and token-scope rules under the repository lock.
#[allow(clippy::too_many_arguments)]
pub async fn update_release_guarded(
    db: &impl crate::db::DbPools,
    repo_id: i64,
    id: i64,
    title: Option<&str>,
    body: Option<&str>,
    is_draft: Option<bool>,
    is_prerelease: Option<bool>,
    actor_id: i64,
    allow_publish: bool,
) -> Result<ReleaseUpdate> {
    crate::text_limits::check_optional("title", title, crate::text_limits::MAX_LINE_CHARS)?;
    crate::text_limits::check_optional("body", body, crate::text_limits::MAX_BODY_CHARS)?;
    let pools = db.owned();
    commit_release_mutation(
        &pools,
        repo_id,
        id,
        title,
        body,
        is_draft,
        is_prerelease,
        actor_id,
        allow_publish,
        None,
        || std::future::ready(Ok(())),
    )
    .await
}

/// Single transactional release-mutation path shared by `PATCH`
/// ([`update_release_guarded`]) and `POST` draft publication
/// ([`publish_release`]).
#[allow(clippy::too_many_arguments)]
async fn commit_release_mutation<F, Fut>(
    pools: &crate::db::Db,
    repo_id: i64,
    id: i64,
    title: Option<&str>,
    body: Option<&str>,
    is_draft: Option<bool>,
    is_prerelease: Option<bool>,
    actor_id: i64,
    allow_publish: bool,
    resume_draft: Option<ResumeDraftExpectation>,
    before_tx: F,
) -> Result<ReleaseUpdate>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    commit_release_mutation_with_hooks(
        pools,
        repo_id,
        id,
        title,
        body,
        is_draft,
        is_prerelease,
        actor_id,
        allow_publish,
        resume_draft,
        before_tx,
        |_| std::future::ready(Ok(())),
    )
    .await
}

/// [`commit_release_mutation`] with a test hook invoked right before
/// `read_decided` when `COMMIT` ended with `CommitOutcomeUnknown`.
#[allow(clippy::too_many_arguments)]
async fn commit_release_mutation_with_hooks<F, Fut, R, RFut>(
    pools: &crate::db::Db,
    repo_id: i64,
    id: i64,
    title: Option<&str>,
    body: Option<&str>,
    is_draft: Option<bool>,
    is_prerelease: Option<bool>,
    actor_id: i64,
    allow_publish: bool,
    resume_draft: Option<ResumeDraftExpectation>,
    before_tx: F,
    before_read_decided: R,
) -> Result<ReleaseUpdate>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
    R: FnOnce(&Release) -> RFut,
    RFut: std::future::Future<Output = Result<()>>,
{
    before_tx().await?;
    let write_db = pools.write();
    let resume_for_check = resume_draft;

    let updated = rg_db::ops::release_ops::update_guarded_checked(
        write_db,
        repo_id,
        id,
        title.map(str::to_string),
        body.map(str::to_string),
        is_draft,
        is_prerelease,
        Utc::now(),
        allow_publish,
        move |tx| Box::pin(require_live_repo_write(tx, repo_id, actor_id)),
        move |tx, current, publishing| {
            Box::pin(async move {
                if let Some(expected) = resume_for_check {
                    if !expected.matches(current) {
                        return Err(tag_already_released(&expected.tag_name));
                    }
                }
                if publishing {
                    check_release_tag_publish_policy_in_tx(
                        tx,
                        current.repo_id,
                        actor_id,
                        &current.tag_name,
                    )
                    .await?;
                }
                Ok(())
            })
        },
    )
    .await;

    let outcome = match updated {
        // When `COMMIT` finishes with `CommitOutcomeUnknown`, use ONLY the
        // row and transitions computed under lock before `COMMIT` was sent:
        // - if `transitions.published == false`, this request never moved the
        //   release from draft to published, so we must NOT announce, run CI,
        //   or claim audit transitions.
        // - if `transitions.published == true`, compare the re-read row in full
        //   against the exact row read back before `COMMIT` (`expected`). Only
        //   when every field matches is the outcome confirmed as our write;
        //   otherwise preserve the uncertain error without emitting any events.
        Err(error) => match error.downcast::<rg_db::ops::release_ops::ReleaseCommitUnknown>() {
            Ok(unknown) => {
                if unknown.transitions.published {
                    if let Some(expected) = unknown.expected {
                        before_read_decided(&expected).await?;
                        match rg_db::read_decided::<release::Entity>(write_db, id).await {
                            Ok(Some(row)) if row == *expected => {
                                ReleaseUpdate::Updated(ReleaseChanges {
                                    release: expected,
                                    published: true,
                                    draft_changed: unknown.transitions.draft_changed,
                                    prerelease_changed: unknown.transitions.prerelease_changed,
                                })
                            }
                            _ => return Err(unknown.source),
                        }
                    } else {
                        return Err(unknown.source);
                    }
                } else {
                    return Err(unknown.source);
                }
            }
            Err(other) => return Err(other),
        },
        Ok(rg_db::ops::release_ops::ReleaseUpdateOutcome::Updated(record)) => {
            ReleaseUpdate::Updated(ReleaseChanges {
                release: record.release,
                published: record.published,
                draft_changed: record.draft_changed,
                prerelease_changed: record.prerelease_changed,
            })
        }
        Ok(rg_db::ops::release_ops::ReleaseUpdateOutcome::NeedsPublishCheck) => {
            ReleaseUpdate::NeedsPublishCheck
        }
        Ok(rg_db::ops::release_ops::ReleaseUpdateOutcome::NotFound) => {
            return Err(crate::error::not_found("release"));
        }
    };

    if let ReleaseUpdate::Updated(changes) = &outcome {
        if changes.published {
            announce_created(pools, &changes.release, Some(actor_id)).await;
        }
    }
    Ok(outcome)
}

#[derive(Debug)]
struct StagedReleaseBlob {
    live: BlobKey,
    staged: BlobKey,
}

#[derive(Debug)]
struct StagedLegacyAsset {
    asset_id: i64,
    live: PathBuf,
    staged: PathBuf,
}

#[derive(Debug, Default)]
struct ReleaseDeletionStaging {
    blob: Option<StagedReleaseBlob>,
    /// Where the bytes were. A file added while they were moved aside is there
    /// again, see [`Self::retire`].
    live: Option<BlobKey>,
    legacy: Vec<StagedLegacyAsset>,
    /// The id the journal entry of this deletion is filed under. Empty only for
    /// the default value nothing ever stages through.
    deletion_id: String,
}

impl ReleaseDeletionStaging {
    #[allow(clippy::too_many_arguments)]
    async fn prepare(
        db: &DatabaseConnection,
        storage: &dyn BlobStorage,
        repo_id: i64,
        row: deletion_recovery::DeletedRow,
        blob: StagedReleaseBlob,
        legacy: Vec<StagedLegacyAsset>,
        deletion_kind: &'static str,
        item_id: i64,
        deletion_id: &str,
    ) -> Result<Self> {
        // Declared before the first move, and complete: both halves of what
        // this deletion is about to take out of the live namespace are already
        // named by the caller, so a stop between any two renames leaves a
        // record of every one of them rather than of the ones that got far
        // enough to be pushed onto a vector.
        let mut journal = vec![deletion_recovery::StagedBytes::blob_prefix(
            &blob.live,
            &blob.staged,
        )];
        for asset in &legacy {
            journal.push(deletion_recovery::StagedBytes::path(
                &asset.live,
                &asset.staged,
            )?);
        }
        deletion_recovery::open_row_deletion(
            storage,
            db,
            deletion_id,
            deletion_kind,
            Some(repo_id),
            row,
            journal,
        )
        .await?;

        let mut staging = Self {
            deletion_id: deletion_id.to_string(),
            live: Some(blob.live.clone()),
            ..Self::default()
        };
        match storage.move_prefix(&blob.live, &blob.staged).await {
            Ok(true) => staging.blob = Some(blob),
            Ok(false) => {}
            // It may have moved for all we know, so the entry stays for recovery
            // or the next deletion to settle.
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "failed to stage {deletion_kind} blob prefix {} at {}",
                        blob.live, blob.staged
                    )
                });
            }
        }

        for path in legacy {
            let exists = match tokio::fs::try_exists(&path.live).await {
                Ok(exists) => exists,
                Err(error) => {
                    staging.restore(storage, deletion_kind, item_id).await;
                    return Err(crate::platform::fs::path_error(
                        "legacy release asset directory",
                        &path.live,
                        &error,
                        crate::platform::fs::BLOB_STORAGE_HINT,
                    ));
                }
            };
            if !exists {
                continue;
            }
            if let Err(error) = crate::operation_lock::rename(&path.live, &path.staged).await {
                staging.restore(storage, deletion_kind, item_id).await;
                return Err(crate::platform::fs::path_error(
                    "legacy release asset directory",
                    &path.live,
                    &error,
                    crate::platform::fs::BLOB_STORAGE_HINT,
                ))
                .with_context(|| {
                    format!(
                        "failed to stage legacy release asset {} at {}",
                        path.asset_id,
                        path.staged.display()
                    )
                });
            }
            staging.legacy.push(path);
        }

        Ok(staging)
    }

    /// Put everything back where the surviving row expects it. What does not go
    /// back stays in the journal, for recovery or the next deletion to settle.
    async fn restore(&self, storage: &dyn BlobStorage, deletion_kind: &'static str, item_id: i64) {
        if self
            .restore_representations(storage, deletion_kind, item_id)
            .await
        {
            deletion_recovery::close(storage, &self.deletion_id).await;
        }
    }

    /// Whether nothing is left aside.
    async fn restore_representations(
        &self,
        storage: &dyn BlobStorage,
        deletion_kind: &'static str,
        item_id: i64,
    ) -> bool {
        let mut complete = true;
        for path in self.legacy.iter().rev() {
            if let Err(error) = crate::operation_lock::rename(&path.staged, &path.live).await {
                tracing::warn!(
                    deletion_kind,
                    item_id,
                    asset_id = path.asset_id,
                    staged_at = %path.staged.display(),
                    belongs_at = %path.live.display(),
                    %error,
                    "failed to restore a legacy release asset after deletion aborted — live metadata may point at missing bytes until recovery puts the directory back"
                );
                complete &= matches!(tokio::fs::try_exists(&path.staged).await, Ok(false));
            }
        }
        if let Some(blob) = &self.blob {
            match storage.move_prefix(&blob.staged, &blob.live).await {
                Ok(true) => {}
                Ok(false) => tracing::warn!(
                    deletion_kind,
                    item_id,
                    staged_prefix = %blob.staged,
                    live_prefix = %blob.live,
                    "failed to restore release blobs after deletion aborted — the staged prefix disappeared and live metadata may now point at missing bytes"
                ),
                Err(error) => {
                    tracing::warn!(
                        deletion_kind,
                        item_id,
                        staged_prefix = %blob.staged,
                        live_prefix = %blob.live,
                        %error,
                        "failed to restore release blobs after deletion aborted — live metadata cannot reach them until recovery puts the prefix back"
                    );
                    complete = false;
                }
            }
        }
        complete
    }

    /// Delete the bytes, now that the row is gone.
    ///
    /// An upload does not wait for a deletion: a file stored after the bytes had
    /// been moved aside, and listed before the row went, lost its row with the
    /// release and is still where files live. Nobody else can own anything there,
    /// for the name is made of the row's id, and an upload that has not got its
    /// row by now gets none and takes its file back.
    async fn retire(
        self,
        storage: &dyn BlobStorage,
        deletion_kind: &'static str,
        item_id: i64,
    ) -> Result<()> {
        let mut cleanup_error = None;
        let mut is_over = true;

        // Before the first removal: this marker is what stops a startup pass
        // from putting these bytes back into a namespace whose metadata is
        // already gone. See `StagedPackageVersion::retire` for why a failure
        // here is reported but does not hold up the retirement.
        if let Err(error) = deletion_recovery::mark_committed(storage, &self.deletion_id).await {
            tracing::warn!(
                deletion_kind,
                item_id,
                error = %format!("{error:#}"),
                "release metadata is deleted, but the deletion could not be marked committed"
            );
            cleanup_error = Some(error);
        }

        for path in self.legacy {
            match crate::operation_lock::remove_dir_all(&path.staged).await {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    tracing::warn!(
                        deletion_kind,
                        item_id,
                        asset_id = path.asset_id,
                        staged_at = %path.staged.display(),
                        %error,
                        "release metadata is deleted, but staged legacy asset bytes remain until recovery removes them"
                    );
                    if cleanup_error.is_none() {
                        cleanup_error = Some(
                            crate::platform::fs::path_error(
                                "staged legacy release asset directory",
                                &path.staged,
                                &error,
                                crate::platform::fs::BLOB_STORAGE_HINT,
                            )
                            .context("failed to retire deleted legacy release asset"),
                        );
                    }
                }
            }
        }

        if let Some(blob) = self.blob {
            if let Err(error) = storage.delete_prefix(&blob.staged).await {
                tracing::warn!(
                    deletion_kind,
                    item_id,
                    staged_prefix = %blob.staged,
                    live_prefix = %blob.live,
                    %error,
                    "release metadata is deleted and its live blob namespace is free, but staged blobs remain until recovery removes them"
                );
                if cleanup_error.is_none() {
                    cleanup_error = Some(anyhow::Error::new(error).context(format!(
                        "failed to retire staged release blobs at {}",
                        blob.staged
                    )));
                }
            }
        }

        if let Some(live) = &self.live {
            if let Err(error) = storage.delete_prefix(live).await {
                // An upload that is just taking its own file back can be the
                // reason, so the deletion is not called a failure for it.
                tracing::warn!(
                    deletion_kind,
                    item_id,
                    live_prefix = %live,
                    %error,
                    "release metadata is deleted, but a file added meanwhile remains until recovery removes it"
                );
                is_over = false;
            }
        }

        // Closed only when nothing is left — see
        // `StagedPackageVersion::retire` for why a failed removal keeps the
        // entry rather than dropping it.
        if cleanup_error.is_none() && is_over {
            deletion_recovery::close(storage, &self.deletion_id).await;
        }

        cleanup_error.map_or(Ok(()), Err)
    }
}

fn release_blob_prefix(owner: &str, repo_name: &str, release_id: i64) -> Result<BlobKey> {
    let release_id = release_id.to_string();
    BlobKey::from_segments(["releases", owner, repo_name, release_id.as_str()]).map_err(Into::into)
}

fn asset_blob_prefix(owner: &str, repo_name: &str, asset: &Asset) -> Result<BlobKey> {
    let release_id = asset.release_id.to_string();
    let asset_id = asset.id.to_string();
    BlobKey::from_segments([
        "releases",
        owner,
        repo_name,
        release_id.as_str(),
        asset_id.as_str(),
    ])
    .map_err(Into::into)
}

fn staged_release_blob_prefix(
    deletion_kind: &str,
    item_id: i64,
    deletion_id: &str,
) -> Result<BlobKey> {
    let item_id = item_id.to_string();
    BlobKey::from_segments([
        "_deleted",
        "release-deletions",
        deletion_kind,
        item_id.as_str(),
        deletion_id,
    ])
    .map_err(Into::into)
}

fn legacy_asset_staging(
    repo_root: &Path,
    owner: &str,
    repo_name: &str,
    assets: &[Asset],
    deletion_id: &str,
) -> Vec<StagedLegacyAsset> {
    assets
        .iter()
        .map(|asset| {
            let live = asset_storage_dir(repo_root, owner, repo_name).join(asset.id.to_string());
            let staged = live.with_file_name(format!("{}.deleted-{deletion_id}", asset.id));
            StagedLegacyAsset {
                asset_id: asset.id,
                live,
                staged,
            }
        })
        .collect()
}

/// Delete a release and every asset representation it owns.
///
/// The repository stays where it is meanwhile, and a move or deletion of it under
/// way refuses this one as a conflict ([`keep_storage_in_place`]).
///
/// `audit` is the line about it in the audit log, to which the assets that go with
/// the release are added. It is written with the end of the row, so it is there
/// also when removing the bytes fails after that.
pub async fn delete_release(
    db: &impl crate::db::DbPools,
    id: i64,
    storage: &dyn BlobStorage,
    repo_root: &Path,
    audit: &AuditEvent,
) -> Result<()> {
    let pools = db.owned();
    let db = pools.read();
    // Get release info for webhook before deleting
    let release = rg_db::ops::release_ops::find_by_id(db, id)
        .await?
        .ok_or_else(|| crate::error::not_found("release"))?;
    let repo_id = release.repo_id;

    let place = keep_storage_in_place(db, repo_root, repo_id).await?;
    let (owner, repo_name) = (place.owner.as_str(), place.name.as_str());
    let assets = rg_db::ops::release_ops::list_assets(db, release.id).await?;
    let deletion = crate::storage_work::recorded(async {
        let deletion_id = uuid::Uuid::new_v4().simple().to_string();
        let staging = ReleaseDeletionStaging::prepare(
            db,
            storage,
            repo_id,
            deletion_recovery::DeletedRow::Release(release.id),
            StagedReleaseBlob {
                live: release_blob_prefix(owner, repo_name, release.id)?,
                staged: staged_release_blob_prefix("release", release.id, &deletion_id)?,
            },
            legacy_asset_staging(repo_root, owner, repo_name, &assets, &deletion_id),
            "release",
            release.id,
            &deletion_id,
        )
        .await?;

        let deleted = delete_release_metadata(db, id, audit).await;
        match row_deletion::<release::Entity>(db, id, deleted).await {
            RowDeletion::Deleted(true) => {}
            // The lookup and this statement are separate, so a concurrent delete can
            // take the row in between. That request owns the deletion — it fires the
            // webhook and retires its own staging — so this one must not report a
            // success it did not perform. The staged blobs are still retired rather
            // than restored: the release row is gone either way, and putting the
            // bytes back would leave them with nothing pointing at them.
            RowDeletion::Deleted(false) => {
                staging.retire(storage, "release", release.id).await?;
                return Err(crate::error::not_found("release"));
            }
            RowDeletion::Refused(error) => {
                staging.restore(storage, "release", release.id).await;
                return Err(error).context("failed to delete release metadata");
            }
            RowDeletion::Undecided(error) => return Err(error),
        }

        // A draft goes the way it came, see `announce_created`.
        if !release.is_draft {
            let payload = serde_json::json!({
                "id": release.id,
                "repo_id": release.repo_id,
                "tag_name": release.tag_name,
                "title": release.title,
            });
            if let Err(e) = crate::webhook::service::trigger_release_deleted(
                &pools,
                repo_id,
                audit.actor_id(),
                &payload,
            )
            .await
            {
                tracing::warn!(error = %format!("{e:#}"), "failed to trigger release.deleted webhook");
            }
        }

        staging.retire(storage, "release", release.id).await
    });
    place.lock.scope(deletion).await
}

/// Remove the row of a release, and the rows of its assets with it, and write
/// `audit` with the name of each, as one transaction. Returns whether the release
/// was still there.
///
/// The assets are read here and not where their bytes are set aside: one may be
/// added in between, and it goes as well, its bytes with
/// [`ReleaseDeletionStaging::retire`].
async fn delete_release_metadata(
    db: &DatabaseConnection,
    id: i64,
    audit: &AuditEvent,
) -> Result<bool> {
    let transaction = db.begin().await.context("db: begin release delete")?;
    rg_db::ops::release_ops::lock(&transaction, id).await?;
    let assets: Vec<_> = rg_db::ops::release_ops::list_assets(&transaction, id)
        .await?
        .iter()
        .map(|asset| serde_json::json!({ "filename": asset.filename, "sha256": asset.sha256 }))
        .collect();
    let deleted = rg_db::ops::release_ops::delete_by_id(&transaction, id).await?;
    if deleted {
        let audit = audit.with_details([("assets", assets.into())]);
        rg_db::ops::audit_log_ops::insert_with(&transaction, Some(&audit.entry())).await?;
    }
    rg_db::commit_transaction(transaction, "db: commit release delete").await?;
    Ok(deleted)
}

/// Upload a release asset from a bounded staging file without materialising
/// the complete body in application memory.
///
/// The row does not say where the bytes are: a download looks under the name the
/// repository has by then. So they are stored where it is now, which need not be
/// where the request found it, and it stays there until the row is written
/// ([`keep_storage_in_place`]).
#[allow(clippy::too_many_arguments)]
pub async fn upload_asset_from_file(
    db: &DatabaseConnection,
    release_id: i64,
    storage: &dyn crate::blob_storage::BlobStorage,
    repo_root: &Path,
    filename: &str,
    content_type: &str,
    uploader_id: i64,
    source: &Path,
    size: u64,
) -> Result<Asset> {
    let upload = AssetUpload::new(filename, content_type, uploader_id, source, size).await?;
    let repo_id = get_release(db, release_id).await?.repo_id;
    let place = keep_storage_in_place(db, repo_root, repo_id).await?;
    let stored = store_asset(
        db,
        repo_id,
        release_id,
        storage,
        &place.owner,
        &place.name,
        upload,
    );
    place.lock.scope(stored).await
}

/// A checked file on its way to a release.
struct AssetUpload<'a> {
    filename: &'a str,
    content_type: &'a str,
    uploader_id: i64,
    source: &'a Path,
    size: i64,
    sha256: String,
}

impl<'a> AssetUpload<'a> {
    async fn new(
        filename: &'a str,
        content_type: &'a str,
        uploader_id: i64,
        source: &'a Path,
        size: u64,
    ) -> Result<Self> {
        let actual_size = tokio::fs::metadata(source)
            .await
            .with_context(|| {
                format!(
                    "failed to inspect release asset upload {}",
                    source.display()
                )
            })?
            .len();
        if actual_size != size {
            anyhow::bail!(
                "release asset upload size changed before storage: expected {size}, got \
                 {actual_size}"
            );
        }
        let recorded_size =
            i64::try_from(size).context("release asset size exceeds database range")?;
        let sha256 = hash_release_asset_file(source)
            .await
            .context("failed to hash release asset upload")?;
        // Refused before the row exists. The name becomes a path twice — the blob
        // key, and for a row the blob store cannot answer for, the pre-migration
        // layout under `repo_root` — and the handler used to check nothing but
        // non-emptiness, so `/data/encryption_key` was stored as given (security
        // audit finding #1). Typed as the uploader's mistake: a `400`, not a 5xx.
        crate::platform::path::validate_upload_filename("release asset", filename)?;
        Ok(Self {
            filename,
            content_type,
            uploader_id,
            source,
            size: recorded_size,
            sha256,
        })
    }
}

/// Store `upload` and list it. The caller sees to it that repository `repo_id`
/// stays at `<owner>/<repo_name>` meanwhile.
async fn store_asset(
    db: &DatabaseConnection,
    repo_id: i64,
    release_id: i64,
    storage: &dyn BlobStorage,
    owner: &str,
    repo_name: &str,
    upload: AssetUpload<'_>,
) -> Result<Asset> {
    let AssetUpload {
        filename, source, ..
    } = upload;
    let model = AssetActiveModel {
        release_id: Set(release_id),
        filename: Set(filename.to_string()),
        size: Set(upload.size),
        content_type: Set(upload.content_type.to_string()),
        download_count: Set(0),
        uploader_id: Set(Some(upload.uploader_id)),
        created_at: Set(Utc::now()),
        sha256: Set(Some(upload.sha256)),
        ..Default::default()
    };
    crate::storage_work::recorded(async {
        // The bytes are named by the id of their row, and still come first: a
        // listed file is one that can be downloaded.
        let asset_id = rg_db::ops::release_ops::reserve_asset_id(db, model.clone()).await?;
        let key = asset_key(owner, repo_name, release_id, asset_id, filename)?;
        let publication_id = uuid::Uuid::new_v4().simple().to_string();
        deletion_recovery::open_release_asset_creation(
            storage,
            &publication_id,
            repo_id,
            asset_id,
            &key,
        )
        .await?;
        if let Err(error) = storage.put_file(&key, source).await {
            discard_unrecorded_asset(storage, &key, &publication_id).await;
            // A deletion of the release takes the directory away under the file.
            get_release(db, release_id).await?;
            return Err(error).context("failed to write release asset");
        }
        let model = AssetActiveModel {
            id: Set(asset_id),
            ..model
        };
        match rg_db::ops::release_ops::create_asset(db, model).await {
            Ok(asset) => {
                deletion_recovery::close(storage, &publication_id).await;
                Ok(asset)
            }
            Err(error)
                if deletion_recovery::left_for_recovery(
                    &error,
                    "release asset",
                    &publication_id,
                ) =>
            {
                Err(error)
            }
            Err(error) => {
                discard_unrecorded_asset(storage, &key, &publication_id).await;
                // The release can have been deleted since it was looked up.
                get_release(db, release_id).await?;
                Err(error)
            }
        }
    })
    .await
}

/// Delete the file of an upload that got no row. What cannot be deleted now
/// keeps its journal entry, and recovery tries again.
async fn discard_unrecorded_asset(storage: &dyn BlobStorage, key: &BlobKey, publication_id: &str) {
    match storage.delete(key).await {
        Ok(_) => deletion_recovery::close(storage, publication_id).await,
        Err(error) => tracing::warn!(
            blob_key = %key,
            %error,
            "the file of a release asset that was not recorded could not be deleted; recovery \
             tries again"
        ),
    }
}

/// [`upload_asset_from_file`] for the importer, storing the files of a release it
/// has just created. It has the repository to itself for as long as it runs, and
/// runs this under that lock ([`OperationLock::scope`]): asking for another one
/// here would refuse it because of itself.
///
/// The release must belong to `repo_id`, and that is checked here, not left to
/// the caller: an id taken on its own could name any repository's release
/// (`global_id_anchor_guard`). A release of another repository answers the
/// same `NotFound` a missing one does.
///
/// [`OperationLock::scope`]: crate::operation_lock::OperationLock::scope
#[allow(clippy::too_many_arguments)]
pub(crate) async fn upload_asset_to_repository_release(
    db: &DatabaseConnection,
    repo_id: i64,
    release_id: i64,
    storage: &dyn crate::blob_storage::BlobStorage,
    owner: &str,
    repo_name: &str,
    filename: &str,
    content_type: &str,
    uploader_id: i64,
    source: &Path,
    size: u64,
) -> Result<Asset> {
    if get_release(db, release_id).await?.repo_id != repo_id {
        return Err(crate::error::not_found("release"));
    }
    let upload = AssetUpload::new(filename, content_type, uploader_id, source, size).await?;
    store_asset(db, repo_id, release_id, storage, owner, repo_name, upload).await
}

async fn hash_release_asset_file(path: &Path) -> Result<String> {
    let mut file = tokio::fs::File::open(path).await?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; 128 * 1024];
    loop {
        let read = file.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Where a release asset's bytes come from, resolved before the handler
/// decides how to serve them.
///
/// `LocalFile` is the case a local backend (or a legacy pre-migration file)
/// produces: the handler can hash and stream the payload straight off disk,
/// and the asset size sets a disk bound instead of a heap one. `Buffered` is
/// the remote-backend fallback — a blob store that exposes no local path has
/// to travel through memory once, and `LocalBlobStorage` never falls here.
pub enum AssetSource {
    LocalFile { path: PathBuf, size: u64 },
    Buffered(Vec<u8>),
}

/// Download a release asset: increments the download count and locates the
/// bytes without pulling them through memory when they already live on disk.
///
/// Integrity verification is the caller's — the handler hashes the returned
/// [`AssetSource`] itself, streaming for `LocalFile` and in-memory for the
/// `Buffered` fallback. Reading the whole payload into a `Vec` here just to
/// hash it (card_7e762d2c19b0) made every download cost the server the
/// asset's own size in heap, on the local backend that ships as the default.
pub async fn download_asset(
    db: &DatabaseConnection,
    asset_id: i64,
    storage: &dyn crate::blob_storage::BlobStorage,
    repo_root: &Path,
    owner: &str,
    repo_name: &str,
) -> Result<(Asset, AssetSource)> {
    let asset = rg_db::ops::release_ops::find_asset_by_id(db, asset_id)
        .await?
        .ok_or_else(|| crate::error::not_found("asset"))?;

    // Increment before locating the bytes, but only if the row still exists.
    // A DELETE that won after the read above is an ordinary missing asset, not
    // a backend-shaped update failure.
    if !rg_db::ops::release_ops::increment_download_count(db, asset_id).await? {
        return Err(crate::error::not_found("asset"));
    }

    let source = resolve_asset_source(storage, repo_root, owner, repo_name, &asset).await?;
    Ok((asset, source))
}

/// Locate an asset's bytes, preferring a zero-copy path off disk over pulling
/// the whole payload through memory.
///
/// The blob-storage backend answers first: a local backend exposes a
/// [`local_path`](crate::blob_storage::BlobStorage::local_path) the handler
/// can hash and stream straight off disk, and a remote backend falls back to
/// [`get`](crate::blob_storage::BlobStorage::get), which pulls the payload
/// through memory once. Assets uploaded before the blob-storage migration
/// live under `repo_root` in the historical layout — always local, always
/// returned as `LocalFile`.
pub async fn resolve_asset_source(
    storage: &dyn crate::blob_storage::BlobStorage,
    repo_root: &Path,
    owner: &str,
    repo_name: &str,
    asset: &Asset,
) -> Result<AssetSource> {
    let key = asset_blob_key(owner, repo_name, asset)?;
    if let Some(path) = storage.local_path(&key) {
        match tokio::fs::metadata(&path).await {
            Ok(meta) => {
                return Ok(AssetSource::LocalFile {
                    path,
                    size: meta.len(),
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // Blob not there — try the legacy on-disk fallback below.
            }
            Err(error) => {
                return Err(crate::platform::fs::path_error(
                    "release asset",
                    &path,
                    &error,
                    crate::platform::fs::BLOB_STORAGE_HINT,
                ));
            }
        }
    } else {
        match storage.get(&key).await {
            Ok(data) => return Ok(AssetSource::Buffered(data)),
            Err(crate::blob_storage::BlobStorageError::NotFound(_)) => {
                // Blob not there — try the legacy on-disk fallback below.
            }
            Err(error) => return Err(error).context("failed to read release asset"),
        }
    }

    // Only a row that predates digest tracking can have a legacy copy. Uploads
    // already went through the blob store when the digest column arrived
    // (`m20260723_000002_add_release_asset_sha256`), so every row carrying one
    // was written there and nowhere else. Falling back for one whose bytes are
    // missing would resolve the uploader's name under `repo_root` (security
    // audit finding #1). A typed `NotFound`, not a storage-path 5xx.
    if asset.sha256.is_some() {
        return Err(crate::error::not_found("release asset"));
    }

    // `asset_file_path` refuses a stored name that is not a plain file name,
    // and builds the path from `repo_root` without handing it back, so a bare
    // io error names an asset file the operator cannot locate.
    let file_path = asset_file_path(repo_root, owner, repo_name, asset)?;
    let meta = tokio::fs::metadata(&file_path).await.map_err(|error| {
        crate::platform::fs::path_error(
            "legacy release asset",
            &file_path,
            &error,
            crate::platform::fs::BLOB_STORAGE_HINT,
        )
    })?;
    Ok(AssetSource::LocalFile {
        path: file_path,
        size: meta.len(),
    })
}

/// Result of verifying a stored asset attestation.
///
/// There is deliberately no `verified: bool` here. A boolean has room for two
/// answers and this check has four: it held, it is contradicted, it rests on a
/// revoked key, or this instance could not reach a verdict at all. Collapsing
/// the last into `false` tells a reader that an asset's bytes no longer match
/// what was signed —
/// the loudest thing this feature can say — because of a predicate type the
/// server does not happen to know (card_4579598691ce).
#[derive(Debug, Clone, serde::Serialize)]
pub struct AttestationReport {
    /// Whether the attestation verified, is contradicted by the asset's current
    /// bytes, or could not be checked by this instance.
    pub status: crate::attestation::VerificationStatus,
    /// Detail behind a non-verified `status`; `None` when it verified.
    pub reason: Option<String>,
    /// Predicate type of the verified statement.
    pub predicate_type: Option<String>,
    /// `kid` of the signature that verified (also set for `revoked`).
    pub keyid: Option<String>,
    /// Status of that key: an `active` key still signs; a `retired` one only
    /// verifies here and may be gone from the JWKS, so external verification
    /// needs a re-signed attestation.
    pub key_status: Option<crate::auth::instance_key::KeyStatus>,
    /// Origin of that key: `legacy_derived` keys were computable from the JWT
    /// secret of the day they were adopted.
    pub key_origin: Option<crate::auth::instance_key::KeyOrigin>,
    /// SHA-256 recomputed from the stored bytes at verification time.
    pub asset_sha256: String,
}

/// Sign a detached provenance attestation for an asset with the instance key
/// and store the DSSE envelope alongside the asset row (opt-in).
///
/// `builder_id` attributes the build to the issuing instance (its external URL).
/// Fails if the asset has no recorded SHA-256 (legacy upload) — there is nothing
/// to bind the attestation to.
pub async fn sign_asset_attestation(
    db: &DatabaseConnection,
    asset_id: i64,
    key: &crate::auth::instance_key::InstanceKey,
    builder_id: &str,
) -> Result<(Asset, crate::attestation::Envelope)> {
    let asset = get_asset(db, asset_id).await?;
    let sha256 = asset.sha256.as_deref().ok_or_else(|| {
        crate::error::invalid_request(
            "asset has no recorded sha256 digest; re-upload to enable attestation",
        )
    })?;

    let predicate_extra = serde_json::json!({
        "release_id": asset.release_id,
        "uploader_id": asset.uploader_id,
        "created_at": asset.created_at.to_rfc3339(),
    });
    let envelope = crate::attestation::sign_asset_provenance(
        key,
        &asset.filename,
        sha256,
        builder_id,
        predicate_extra,
    )?;

    let json = serde_json::to_string(&envelope).context("serialize attestation envelope")?;
    let updated = rg_db::ops::release_ops::set_asset_attestation(db, asset_id, Some(json))
        .await?
        .ok_or_else(|| crate::error::not_found("asset"))?;
    Ok((updated, envelope))
}

/// Fetch the stored attestation envelope (parsed) for an asset, if any.
pub async fn get_asset_attestation(
    db: &DatabaseConnection,
    asset_id: i64,
) -> Result<Option<crate::attestation::Envelope>> {
    let asset = get_asset(db, asset_id).await?;
    match asset.attestation.as_deref() {
        Some(json) => {
            let env = serde_json::from_str(json).context("parse stored attestation envelope")?;
            Ok(Some(env))
        }
        None => Ok(None),
    }
}

/// Verify an asset's stored attestation against the keys this instance has held
/// and the asset's *current* bytes.
///
/// A tampered asset (bytes no longer matching the signed subject digest) or a
/// signature that fails under this instance's own key yields
/// [`VerificationStatus::Mismatch`](crate::attestation::VerificationStatus::Mismatch);
/// an envelope this instance cannot interpret — unknown predicate type,
/// unreadable payload, a key this instance never held — yields `Undeterminable`,
/// because none of that observes the asset's bytes. A signature under a revoked
/// key yields `Revoked`. Infra errors (missing asset/attestation,
/// unreadable bytes) are returned as `Err`.
pub async fn verify_asset_attestation(
    db: &DatabaseConnection,
    asset_id: i64,
    storage: &dyn crate::blob_storage::BlobStorage,
    repo_root: &Path,
    owner: &str,
    repo_name: &str,
    keys: &crate::auth::instance_key::KeyRing,
) -> Result<AttestationReport> {
    let asset = get_asset(db, asset_id).await?;
    let json = asset
        .attestation
        .as_deref()
        .ok_or_else(|| crate::error::not_found("attestation"))?;
    let envelope: crate::attestation::Envelope =
        serde_json::from_str(json).context("parse stored attestation envelope")?;

    // Hash the stored bytes without pulling them through memory when they
    // already live on disk (card_7e762d2c19b0): the local backend streams the
    // file through the hasher, and only the remote-backend fallback still
    // buffers.
    let source = resolve_asset_source(storage, repo_root, owner, repo_name, &asset).await?;
    let actual_sha = match &source {
        AssetSource::LocalFile { path, .. } => hash_release_asset_file(path)
            .await
            .with_context(|| format!("failed to hash release asset {}", path.display()))?,
        AssetSource::Buffered(data) => hex::encode(Sha256::digest(data)),
    };

    let registry = crate::attestation::VerifierRegistry::with_defaults();
    let key = |kid: Option<&str>| kid.and_then(|kid| keys.find(kid));
    match crate::attestation::verify_envelope(keys, &envelope, &actual_sha, &registry) {
        Ok(v) => Ok(AttestationReport {
            status: crate::attestation::VerificationStatus::Verified,
            reason: None,
            predicate_type: Some(v.statement.predicate_type),
            key_status: key(Some(&v.keyid)).map(|k| k.status),
            key_origin: key(Some(&v.keyid)).map(|k| k.origin),
            keyid: Some(v.keyid),
            asset_sha256: actual_sha,
        }),
        // The status comes from the verifier, never from re-reading its
        // message: "could not check" and "checked, and it does not hold" are
        // different answers to the caller, and a caller must not have to
        // recover which one it got by matching on prose.
        Err(e) => Ok(AttestationReport {
            status: e.status(),
            reason: Some(format!("{e:#}")),
            predicate_type: None,
            key_status: key(e.keyid()).map(|k| k.status),
            key_origin: key(e.keyid()).map(|k| k.origin),
            keyid: e.keyid().map(str::to_owned),
            asset_sha256: actual_sha,
        }),
    }
}

/// Get a release asset by ID (without incrementing download count).
pub async fn get_asset(db: &DatabaseConnection, asset_id: i64) -> Result<Asset> {
    rg_db::ops::release_ops::find_asset_by_id(db, asset_id)
        .await?
        .ok_or_else(|| crate::error::not_found("asset"))
}

/// List assets for a release.
pub async fn list_assets(db: &DatabaseConnection, release_id: i64) -> Result<Vec<Asset>> {
    rg_db::ops::release_ops::list_assets(db, release_id).await
}

/// Delete a release asset from both backend-neutral/legacy storage and the DB.
/// `audit` is its line in the audit log, as for [`delete_release`].
pub async fn delete_asset(
    db: &DatabaseConnection,
    asset_id: i64,
    storage: &dyn crate::blob_storage::BlobStorage,
    repo_root: &Path,
    audit: &AuditEvent,
) -> Result<()> {
    let asset = get_asset(db, asset_id).await?;
    let repo_id = get_release(db, asset.release_id).await?.repo_id;
    let place = keep_storage_in_place(db, repo_root, repo_id).await?;
    let (owner, repo_name) = (place.owner.as_str(), place.name.as_str());
    let deletion = crate::storage_work::recorded(async {
        let deletion_id = uuid::Uuid::new_v4().simple().to_string();
        let staging = ReleaseDeletionStaging::prepare(
            db,
            storage,
            repo_id,
            deletion_recovery::DeletedRow::ReleaseAsset(asset.id),
            StagedReleaseBlob {
                live: asset_blob_prefix(owner, repo_name, &asset)?,
                staged: staged_release_blob_prefix("asset", asset.id, &deletion_id)?,
            },
            legacy_asset_staging(
                repo_root,
                owner,
                repo_name,
                std::slice::from_ref(&asset),
                &deletion_id,
            ),
            "release asset",
            asset.id,
            &deletion_id,
        )
        .await?;

        let deleted =
            rg_db::ops::release_ops::delete_asset_by_id(db, asset_id, Some(&audit.entry())).await;
        match row_deletion::<release_asset::Entity>(db, asset_id, deleted).await {
            RowDeletion::Deleted(true) => {}
            // Same split as `delete_release`: a concurrent delete that took the row
            // between the lookup and this statement owns the deletion, so this call
            // reports `not_found` instead of a 204 it did not earn. The staged bytes
            // are retired anyway — the row they belonged to is gone.
            RowDeletion::Deleted(false) => {
                staging.retire(storage, "release asset", asset.id).await?;
                return Err(crate::error::not_found("release asset"));
            }
            RowDeletion::Refused(error) => {
                staging.restore(storage, "release asset", asset.id).await;
                return Err(error).context("failed to delete release asset metadata");
            }
            RowDeletion::Undecided(error) => return Err(error),
        }

        staging.retire(storage, "release asset", asset.id).await
    });
    place.lock.scope(deletion).await
}

/// The historical on-disk root of one repository's release assets.
///
/// Backend-neutral keys replaced this layout, but installations that predate
/// the migration still serve from it — [`resolve_asset_source`] falls back to it
/// whenever the blob store reports the key missing. That makes it
/// repository-owned storage bound to the `<owner>/<repo>` pair, so it has to
/// move with a transfer and be staged by a deletion like every other
/// namespace-bound directory. Both of those callers live in `repo::service`;
/// the path is spelled here once so a third copy cannot drift away from the
/// one the reader actually uses.
pub(crate) fn legacy_asset_root(repo_root: &Path, owner: &str, repo_name: &str) -> PathBuf {
    repo_root.join(format!("{owner}/{repo_name}.releases"))
}

/// Get the storage directory for release assets.
fn asset_storage_dir(repo_root: &Path, owner: &str, repo_name: &str) -> PathBuf {
    legacy_asset_root(repo_root, owner, repo_name).join("assets")
}

/// The pre-migration on-disk path of one asset, or an error if its stored
/// name cannot be joined safely.
///
/// `Path::join` replaces the whole path when the name is absolute and keeps a
/// `..` component as it is, so a stored name that is a path would resolve to
/// whatever file it names — `/data/encryption_key`, the database — and the
/// fallback would serve it (security audit finding #1). Uploads refuse such a
/// name at the door (`validate_upload_filename`); this is the second lock, for
/// a row that reached the table some other way, and it holds both before the
/// join (one ordinary component) and after it (the result stays under the
/// asset's own directory). The error names the row, never the name: it is
/// the operator's to read, and the name is the hostile part.
fn asset_file_path(
    repo_root: &Path,
    owner: &str,
    repo_name: &str,
    asset: &Asset,
) -> Result<PathBuf> {
    let asset_dir = asset_storage_dir(repo_root, owner, repo_name).join(asset.id.to_string());
    if !crate::platform::path::is_single_path_component(&asset.filename) {
        anyhow::bail!(
            "release asset {} has a stored name that is not a plain file name; refusing to resolve it on disk",
            asset.id
        );
    }
    let path = asset_dir.join(&asset.filename);
    if !path.starts_with(&asset_dir) {
        anyhow::bail!(
            "release asset {} resolved outside its own directory; refusing to serve it",
            asset.id
        );
    }
    Ok(path)
}

fn asset_blob_key(
    owner: &str,
    repo_name: &str,
    asset: &Asset,
) -> Result<crate::blob_storage::BlobKey> {
    asset_key(
        owner,
        repo_name,
        asset.release_id,
        asset.id,
        &asset.filename,
    )
}

fn asset_key(
    owner: &str,
    repo_name: &str,
    release_id: i64,
    asset_id: i64,
    filename: &str,
) -> Result<BlobKey> {
    BlobKey::from_segments([
        "releases",
        owner,
        repo_name,
        &release_id.to_string(),
        &asset_id.to_string(),
        filename,
    ])
    .map_err(Into::into)
}

#[cfg(test)]
mod update_delete_tests {
    use super::*;
    use sea_orm::NotSet;

    async fn fixture() -> (tempfile::TempDir, DatabaseConnection, i64, i64, i64) {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = rg_db::connect_with_pool(
            &format!(
                "sqlite://{}?mode=rwc",
                dir.path().join("release.db").display()
            ),
            rg_db::TEST_CONNECT_TIMEOUT_SECS,
            60,
            4,
        )
        .await
        .expect("connect sqlite");
        rg_db::run_migrations(&db).await.expect("run migrations");

        let owner = rg_db::ops::user_ops::create_user(
            &db,
            "release-race-owner",
            "release-race-owner@example.invalid",
            "",
            "Owner",
        )
        .await
        .expect("create owner");
        let now = Utc::now();
        let repo = rg_db::ops::repo_ops::create(
            &db,
            rg_db::entities::repository::ActiveModel {
                id: NotSet,
                owner_id: Set(owner.id),
                name: Set("release-race-repo".to_string()),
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
        let release = rg_db::ops::release_ops::create(
            &db,
            ReleaseActiveModel {
                id: NotSet,
                repo_id: Set(repo.id),
                tag_name: Set("v1.0.0".to_string()),
                target_commitish: Set("main".to_string()),
                title: Set("One".to_string()),
                body: Set(None),
                is_draft: Set(false),
                is_prerelease: Set(false),
                author_id: Set(Some(owner.id)),
                created_at: Set(now),
                updated_at: Set(now),
                original_author: NotSet,
                original_author_id: NotSet,
                original_service: NotSet,
            },
        )
        .await
        .expect("create release");

        (dir, db, repo.id, owner.id, release.id)
    }

    #[tokio::test]
    async fn delete_after_the_service_read_is_typed_not_found() {
        let (_dir, db, repo_id, owner_id, release_id) = fixture().await;
        let pools = db.owned();

        let error = commit_release_mutation(
            &pools,
            repo_id,
            release_id,
            Some("Too late"),
            Some("gone"),
            Some(true),
            Some(true),
            owner_id,
            true,
            None,
            || async {
                assert!(rg_db::ops::release_ops::delete_by_id(&db, release_id)
                    .await
                    .expect("the competing release delete succeeds"));
                Ok(())
            },
        )
        .await
        .expect_err("a winning delete must not become a successful release update");

        let typed = error
            .downcast_ref::<crate::error::NotFound>()
            .expect("the lost race must stay classifiable as HTTP 404");
        assert_eq!(typed.resource, "release");
    }

    /// Test helper: update a release row directly via `update_guarded_checked`
    /// without an in-transaction publish-policy callback.
    async fn release_row_update(
        db: &DatabaseConnection,
        repo_id: i64,
        id: i64,
        is_draft: Option<bool>,
        is_prerelease: Option<bool>,
    ) -> (Release, bool) {
        match rg_db::ops::release_ops::update_guarded_checked(
            db,
            repo_id,
            id,
            None,
            None,
            is_draft,
            is_prerelease,
            Utc::now(),
            true,
            |_| Box::pin(std::future::ready(Ok(()))),
            |_, _, _| Box::pin(std::future::ready(Ok(()))),
        )
        .await
        .unwrap()
        {
            rg_db::ops::release_ops::ReleaseUpdateOutcome::Updated(rec) => {
                (*rec.release, rec.published)
            }
            other => panic!("expected Updated, got {other:?}"),
        }
    }

    /// Round 3 #3: when B published the draft before A entered the locked
    /// transaction, A observed `current.is_draft == false` under lock and
    /// computed `transitions.published == false`. Even if A's `COMMIT` then
    /// fails with `CommitOutcomeUnknown` (including when A requested
    /// `is_draft: Some(false)` and `is_prerelease: Some(true)`), A must NOT
    /// attribute B's publish or prerelease change to itself and must return
    /// `CommitOutcomeUnknown` without announcing.
    ///
    /// Conversely, when A itself computed `transitions.published == true` under
    /// lock and `COMMIT` failed with `CommitOutcomeUnknown`:
    /// - if the transaction rolled back (row is still draft), A returns
    ///   `CommitOutcomeUnknown` and announces nothing;
    /// - only when `transitions.published == true` AND the row is public does
    ///   A recover using the exact locked transitions.
    #[tokio::test]
    async fn a_lost_answer_announces_a_release_only_for_who_publishes_it() {
        use sea_orm::ConnectionTrait as _;

        // Part A: B publishes and toggles prerelease before A enters the locked tx.
        // For every `is_draft` A might ask for — including `Some(false)` — A's
        // locked transaction sees `!current.is_draft` (`published == false`), so
        // a lost COMMIT answer must stay an error and never announce again.
        for (is_draft, is_prerelease) in
            [(None, None), (Some(true), None), (Some(false), Some(true))]
        {
            let (_dir, db, repo_id, owner_id, release_id) = fixture().await;
            let pools = db.owned();
            let write =
                async |d, pre| release_row_update(&db, repo_id, release_id, Some(d), pre).await;
            write(true, Some(false)).await;
            let answer = commit_release_mutation(
                &pools,
                repo_id,
                release_id,
                Some("Two"),
                None,
                is_draft,
                is_prerelease,
                owner_id,
                true,
                None,
                || async {
                    let (_, published) = write(false, Some(true)).await;
                    assert!(published, "somebody else has published it");
                    // From here on no change of a release can be committed.
                    db.execute_unprepared(
                        "CREATE TABLE outage_parent (id INTEGER PRIMARY KEY); \
                         CREATE TABLE outage (parent_id INTEGER REFERENCES outage_parent (id) \
                             DEFERRABLE INITIALLY DEFERRED); \
                         CREATE TRIGGER outage_of_releases AFTER UPDATE ON releases \
                         BEGIN INSERT INTO outage VALUES (1); END;",
                    )
                    .await?;
                    Ok(())
                },
            )
            .await;
            let error = answer.expect_err(&format!(
                "request ({is_draft:?}, {is_prerelease:?}) did not publish the draft and must not claim B's publish"
            ));
            assert!(error.is::<rg_db::CommitOutcomeUnknown>(), "{error:#}");
        }

        // Part B: A itself performs the draft -> published transition under lock,
        // `COMMIT` fails with `CommitOutcomeUnknown`, and the transaction rolled
        // back (row stays draft): A must NOT recover or announce.
        {
            let (_dir, db, repo_id, owner_id, release_id) = fixture().await;
            let pools = db.owned();
            release_row_update(&db, repo_id, release_id, Some(true), Some(false)).await;
            let error = commit_release_mutation(
                &pools,
                repo_id,
                release_id,
                Some("Rolled back publish"),
                None,
                Some(false),
                Some(true),
                owner_id,
                true,
                None,
                || async {
                    db.execute_unprepared(
                        "CREATE TABLE outage_parent (id INTEGER PRIMARY KEY); \
                         CREATE TABLE outage (parent_id INTEGER REFERENCES outage_parent (id) \
                             DEFERRABLE INITIALLY DEFERRED); \
                         CREATE TRIGGER outage_of_releases AFTER UPDATE ON releases \
                         BEGIN INSERT INTO outage VALUES (1); END;",
                    )
                    .await?;
                    Ok(())
                },
            )
            .await
            .expect_err("rolled-back publish must stay an error");
            assert!(error.is::<rg_db::CommitOutcomeUnknown>(), "{error:#}");
            let row = rg_db::ops::release_ops::find_by_id(&db, release_id)
                .await
                .unwrap()
                .unwrap();
            assert!(row.is_draft, "rolled-back publish must remain draft");
        }
    }

    /// Controlled race test for H2: if a caller saw an already-published
    /// release (so it skipped `ensure_release_tag` and passed
    /// `allow_publish = false`), and a competing request unpublishes it to a
    /// draft before the write commits, the guarded update aborts with
    /// `NeedsPublishCheck` and leaves the row as a draft instead of silently
    /// publishing without tag verification.
    #[tokio::test]
    async fn guarded_update_aborts_when_concurrent_unpublish_turns_release_into_draft() {
        let (_dir, db, repo_id, owner_id, release_id) = fixture().await;
        let pools = db.owned();
        // Start with an already-published release (`is_draft = false`).
        let initial = rg_db::ops::release_ops::find_by_id(&db, release_id)
            .await
            .unwrap()
            .unwrap();
        assert!(!initial.is_draft);

        let outcome = commit_release_mutation(
            &pools,
            repo_id,
            release_id,
            Some("Edited title"),
            Some("Edited body"),
            Some(false),
            None,
            owner_id,
            false, // caller saw is_draft == false and did NOT run ensure_release_tag
            None,
            || async {
                // Competing request unpublishes the release between read and write.
                let (unpublished, published) =
                    release_row_update(&db, repo_id, release_id, Some(true), None).await;
                assert!(unpublished.is_draft);
                assert!(!published);
                Ok(())
            },
        )
        .await
        .expect("guarded update returns NeedsPublishCheck rather than error");

        assert!(
            matches!(outcome, ReleaseUpdate::NeedsPublishCheck),
            "expected NeedsPublishCheck, got {outcome:?}"
        );
        // The row must still be a draft with its original title untouched.
        let after = rg_db::ops::release_ops::find_by_id(&db, release_id)
            .await
            .unwrap()
            .unwrap();
        assert!(
            after.is_draft,
            "release must not be published without tag check"
        );
        assert_ne!(after.title, "Edited title");
    }

    /// Round 2 #1: even after actor A passed `ensure_release_tag` (`allow_publish = true`),
    /// if B publishes, an admin revokes A from the protected-tag allow-list, and
    /// B unpublishes back to draft before A's transaction commits, A's locked
    /// transaction re-checks tag protection inside the transaction and refuses
    /// with Conflict — while editing an already-published release still succeeds
    /// without tag rights.
    #[tokio::test]
    async fn guarded_update_rechecks_tag_protection_inside_transaction_after_revocation() {
        let (_dir, db, repo_id, owner_id, release_id) = fixture().await;
        let pools = db.owned();
        let actor_a = rg_db::ops::user_ops::create_user(
            &db,
            "rel-revoked-a",
            "rel-revoked-a@example.invalid",
            "",
            "Actor A",
        )
        .await
        .unwrap();
        // Grant actor_a write access to the repository (kept throughout the test).
        rg_db::ops::repo_collaborator_ops::create(
            &db,
            rg_db::entities::repo_collaborator::ActiveModel {
                repo_id: Set(repo_id),
                user_id: Set(actor_a.id),
                permission: Set("write".to_string()),
                created_at: Set(Utc::now()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        // Start from a draft release and a protected-tag rule initially allowing both owner and A.
        release_row_update(&db, repo_id, release_id, Some(true), None).await;
        let now = Utc::now();
        let rule = rg_db::ops::protected_tag_ops::create_with_push_grants(
            &db,
            Some(owner_id),
            rg_db::entities::protected_tag::ActiveModel {
                id: NotSet,
                repo_id: Set(repo_id),
                pattern: Set("v*".to_string()),
                allowed_user_ids: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
            },
            Some(vec![owner_id, actor_a.id]),
        )
        .await
        .unwrap();

        // A passed `ensure_release_tag` (`allow_publish = true`), then before A enters the write
        // transaction: B publishes, admin removes A from the tag rule, and B unpublishes to draft.
        let err = commit_release_mutation(
            &pools,
            repo_id,
            release_id,
            Some("Published by revoked A"),
            None,
            Some(false),
            None,
            actor_a.id,
            true,
            None,
            || async {
                release_row_update(&db, repo_id, release_id, Some(false), None).await;
                let updated_rule = rg_db::entities::protected_tag::Model {
                    updated_at: Utc::now(),
                    ..rule.clone()
                };
                rg_db::ops::protected_tag_ops::update_with_push_grants(
                    &db,
                    Some(owner_id),
                    updated_rule,
                    vec![owner_id],
                )
                .await
                .unwrap()
                .unwrap();
                release_row_update(&db, repo_id, release_id, Some(true), None).await;
                Ok(())
            },
        )
        .await
        .expect_err("revoked actor must be refused inside the locked publish transaction");
        assert!(
            err.is::<crate::error::Conflict>(),
            "expected Conflict (same refusal as ensure_release_tag), got: {err:#}"
        );
        assert!(
            err.to_string().contains("protected tag pattern 'v*'"),
            "{err:#}"
        );

        // Release stays a draft and A's title edit was rolled back.
        let still_draft = rg_db::ops::release_ops::find_by_id(&db, release_id)
            .await
            .unwrap()
            .unwrap();
        assert!(still_draft.is_draft);
        assert_ne!(still_draft.title, "Published by revoked A");

        // Once B publishes again, A (still without tag rights) can edit the published text.
        release_row_update(&db, repo_id, release_id, Some(false), None).await;
        let edit = commit_release_mutation(
            &pools,
            repo_id,
            release_id,
            Some("Published text edit"),
            None,
            Some(false),
            None,
            actor_a.id,
            false,
            None,
            || std::future::ready(Ok(())),
        )
        .await
        .expect("editing already-published release does not require tag permission");
        match edit {
            ReleaseUpdate::Updated(changes) => {
                assert!(!changes.published);
                assert_eq!(changes.draft_changed, None);
                assert_eq!(changes.release.title, "Published text edit");
            }
            ReleaseUpdate::NeedsPublishCheck => panic!("expected Updated"),
        }
    }

    /// Round 2 #2 and #3:
    /// - When B publishes and unpublishes between A's read and A's locked write,
    ///   both transitions report `published == true` and `draft_changed == Some(false)`
    ///   (no lost CI/notification), while a subsequent no-op publish reports
    ///   `published == false` and `draft_changed == None`.
    /// - A title-only edit that raced with B's publish and prerelease toggle
    ///   reports `draft_changed == None` and `prerelease_changed == None` so
    ///   audit never attributes B's transitions to A.
    #[tokio::test]
    async fn republish_and_title_edit_report_exact_per_request_transitions() {
        let (_dir, db, repo_id, owner_id, release_id) = fixture().await;
        let pools = db.owned();
        // Start from a draft.
        release_row_update(&db, repo_id, release_id, Some(true), None).await;

        let mut publish_count = 0usize;
        let outcome = commit_release_mutation(
            &pools,
            repo_id,
            release_id,
            Some("Republished by A"),
            None,
            Some(false),
            None,
            owner_id,
            true,
            None,
            || async {
                let (_, b_published) =
                    release_row_update(&db, repo_id, release_id, Some(false), None).await;
                assert!(b_published, "B's first transition must count as published");
                release_row_update(&db, repo_id, release_id, Some(true), None).await;
                Ok(())
            },
        )
        .await
        .unwrap();
        publish_count += 1; // B's transition
        match outcome {
            ReleaseUpdate::Updated(changes) => {
                assert!(
                    changes.published,
                    "A's second transition must count as published"
                );
                assert_eq!(changes.draft_changed, Some(false));
                assert_eq!(changes.prerelease_changed, None);
                publish_count += 1;
            }
            ReleaseUpdate::NeedsPublishCheck => panic!("expected Updated"),
        }
        assert_eq!(
            publish_count, 2,
            "two draft->published transitions must yield two publishes"
        );

        // Now reset to draft and test title-only edit racing with B's publish + prerelease toggle.
        release_row_update(&db, repo_id, release_id, Some(true), Some(false)).await;

        let title_edit = commit_release_mutation(
            &pools,
            repo_id,
            release_id,
            Some("Title only by A"),
            None,
            None,
            None,
            owner_id,
            false,
            None,
            || async {
                release_row_update(&db, repo_id, release_id, Some(false), Some(true)).await;
                Ok(())
            },
        )
        .await
        .unwrap();
        match title_edit {
            ReleaseUpdate::Updated(changes) => {
                assert!(!changes.published);
                assert_eq!(
                    changes.draft_changed, None,
                    "title-only edit must not claim B's publish in audit"
                );
                assert_eq!(
                    changes.prerelease_changed, None,
                    "title-only edit must not claim B's prerelease toggle in audit"
                );
                assert!(!changes.release.is_draft);
                assert!(changes.release.is_prerelease);
                assert_eq!(changes.release.title, "Title only by A");
            }
            ReleaseUpdate::NeedsPublishCheck => panic!("expected Updated"),
        }
    }

    /// Round 3 #1: both `POST /releases` draft-resume interleavings stopped
    /// immediately after Git verification (`ensure_release_tag`):
    /// 1. B publishes, admin revokes A from the protected-tag allow-list (A
    ///    retains repository write access), B unpublishes back to draft → A's
    ///    `POST` re-checks tag protection under the repository lock and refuses
    ///    with `Conflict`.
    /// 2. B mutates `is_prerelease` on the draft after `ensure_release_tag` →
    ///    A's `POST` re-checks the resumed draft fields under lock and refuses
    ///    with `Conflict` instead of publishing with stale `is_prerelease`.
    /// 3. Without interference, `POST` publishes once, returns the persisted
    ///    row with `published == true`, and a second `POST` refuses with
    ///    `Conflict`.
    #[tokio::test]
    async fn post_publish_resume_rechecks_tag_policy_and_draft_fields_under_lock() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = rg_db::connect_with_pool(
            &format!(
                "sqlite://{}?mode=rwc",
                dir.path().join("post-resume.db").display()
            ),
            rg_db::TEST_CONNECT_TIMEOUT_SECS,
            60,
            4,
        )
        .await
        .expect("connect sqlite");
        rg_db::run_migrations(&db).await.expect("run migrations");
        let root = dir.path().join("repos");

        let owner = rg_db::ops::user_ops::create_user(
            &db,
            "post-rel-owner",
            "post-rel-owner@example.invalid",
            "",
            "Owner",
        )
        .await
        .unwrap();
        let actor_a = rg_db::ops::user_ops::create_user(
            &db,
            "post-rel-a",
            "post-rel-a@example.invalid",
            "",
            "Actor A",
        )
        .await
        .unwrap();
        let repo = crate::repo::service::create_repo(
            &db,
            owner.id,
            "post-rel-repo",
            None,
            false,
            &root,
            None,
        )
        .await
        .unwrap();
        let commit = crate::repo::service::create_or_update_file(
            &db,
            repo.id,
            owner.id,
            "post-rel-owner",
            "post-rel-repo",
            "README.md",
            "hello",
            "init",
            "main",
            None,
            None,
            "post-rel-owner",
            "post-rel-owner@example.invalid",
            &root,
        )
        .await
        .unwrap()
        .commit_sha;
        let repo_path = root.join("post-rel-owner/post-rel-repo.git");

        rg_db::ops::repo_collaborator_ops::create(
            &db,
            rg_db::entities::repo_collaborator::ActiveModel {
                repo_id: Set(repo.id),
                user_id: Set(actor_a.id),
                permission: Set("write".to_string()),
                created_at: Set(Utc::now()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        // Protect `v*` initially allowing owner + actor_a.
        let now = Utc::now();
        let rule = rg_db::ops::protected_tag_ops::create_with_push_grants(
            &db,
            Some(owner.id),
            rg_db::entities::protected_tag::ActiveModel {
                id: NotSet,
                repo_id: Set(repo.id),
                pattern: Set("v*".to_string()),
                allowed_user_ids: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
            },
            Some(vec![owner.id, actor_a.id]),
        )
        .await
        .unwrap();

        // Seed A's existing draft for v1.0.0.
        let draft = publish_release(
            &db,
            &repo_path,
            repo.id,
            actor_a.id,
            "v1.0.0",
            "Release 1.0",
            Some("Notes"),
            &commit,
            true,
            false,
            |_| {},
        )
        .await
        .unwrap();
        assert!(!draft.published && draft.release.is_draft);
        let draft_id = draft.release.id;

        // Interleaving 1: A passes `ensure_release_tag`, then B publishes, admin
        // removes A from the tag allow-list, and B unpublishes back to draft.
        let err_revoked = publish_release_with_hook(
            &db,
            &repo_path,
            repo.id,
            actor_a.id,
            "v1.0.0",
            "Release 1.0",
            Some("Notes"),
            &commit,
            false,
            false,
            |_| {},
            || async {
                release_row_update(&db, repo.id, draft_id, Some(false), None).await;
                let updated_rule = rg_db::entities::protected_tag::Model {
                    updated_at: Utc::now(),
                    ..rule.clone()
                };
                rg_db::ops::protected_tag_ops::update_with_push_grants(
                    &db,
                    Some(owner.id),
                    updated_rule,
                    vec![owner.id],
                )
                .await
                .unwrap()
                .unwrap();
                release_row_update(&db, repo.id, draft_id, Some(true), None).await;
                Ok(())
            },
        )
        .await
        .expect_err("POST draft resume must refuse revoked tag policy inside locked transaction");
        assert!(
            err_revoked.is::<crate::error::Conflict>(),
            "expected Conflict, got: {err_revoked:#}"
        );
        assert!(
            err_revoked
                .to_string()
                .contains("protected tag pattern 'v*'"),
            "{err_revoked:#}"
        );
        let after_revoked = rg_db::ops::release_ops::find_by_id(&db, draft_id)
            .await
            .unwrap()
            .unwrap();
        assert!(
            after_revoked.is_draft,
            "draft must remain unpublished after revoked POST"
        );

        // Restore A to the tag allow-list to test Interleaving 2.
        let restored_rule = rg_db::ops::protected_tag_ops::find_by_id(&db, rule.id)
            .await
            .unwrap()
            .unwrap();
        rg_db::ops::protected_tag_ops::update_with_push_grants(
            &db,
            Some(owner.id),
            rg_db::entities::protected_tag::Model {
                updated_at: Utc::now(),
                ..restored_rule
            },
            vec![owner.id, actor_a.id],
        )
        .await
        .unwrap()
        .unwrap();

        // Interleaving 2: A passes `ensure_release_tag` expecting `is_prerelease = false`,
        // then B toggles `is_prerelease = true` before A enters the locked transaction.
        let err_drift = publish_release_with_hook(
            &db,
            &repo_path,
            repo.id,
            actor_a.id,
            "v1.0.0",
            "Release 1.0",
            Some("Notes"),
            &commit,
            false,
            false,
            |_| {},
            || async {
                release_row_update(&db, repo.id, draft_id, None, Some(true)).await;
                Ok(())
            },
        )
        .await
        .expect_err("POST draft resume must refuse when is_prerelease changed concurrently");
        assert!(
            err_drift.is::<crate::error::Conflict>(),
            "expected Conflict on draft drift, got: {err_drift:#}"
        );
        let after_drift = rg_db::ops::release_ops::find_by_id(&db, draft_id)
            .await
            .unwrap()
            .unwrap();
        assert!(
            after_drift.is_draft && after_drift.is_prerelease,
            "draft must stay unpublished with B's prerelease flag"
        );

        // Now POST with matching `is_prerelease = true` succeeds, returns the
        // persisted row with `published == true`, and a second POST refuses.
        let published = publish_release(
            &db,
            &repo_path,
            repo.id,
            actor_a.id,
            "v1.0.0",
            "Release 1.0",
            Some("Notes"),
            &commit,
            false,
            true,
            |_| {},
        )
        .await
        .expect("matching draft resume publishes once");
        assert!(published.published);
        assert_eq!(published.draft_changed, Some(false));
        assert!(!published.release.is_draft);
        assert!(published.release.is_prerelease);

        let repeat = publish_release(
            &db,
            &repo_path,
            repo.id,
            actor_a.id,
            "v1.0.0",
            "Release 1.0",
            Some("Notes"),
            &commit,
            false,
            true,
            |_| {},
        )
        .await
        .expect_err("already-published release must still be refused by POST");
        assert!(repeat.is::<crate::error::Conflict>(), "{repeat:#}");
    }

    /// Round 3 #2: repository lock and live/write re-verification inside the
    /// release update transaction:
    /// - If the repository is soft-deleted before the locked transaction begins,
    ///   the update is refused with `NotFound("repository")` and the release
    ///   row stays untouched.
    /// - If the actor's repository write permission is revoked before the locked
    ///   transaction begins, the update is refused with `Forbidden`.
    /// - If an administrator holds the repository lock for an uncommitted tag
    ///   rule revocation on another connection, the release publication waits
    ///   until that transaction commits and then refuses with `Conflict`.
    #[tokio::test]
    async fn release_update_refuses_soft_deleted_repo_revoked_writer_and_serializes_with_tag_rule()
    {
        // Case 1: soft-deleted repository -> NotFound("repository").
        {
            let (_dir, db, repo_id, owner_id, release_id) = fixture().await;
            let pools = db.owned();
            release_row_update(&db, repo_id, release_id, Some(true), None).await;

            let err = commit_release_mutation(
                &pools,
                repo_id,
                release_id,
                Some("Published into deleted repo"),
                None,
                Some(false),
                None,
                owner_id,
                true,
                None,
                || async {
                    rg_db::entities::repository::Entity::update_many()
                        .col_expr(
                            rg_db::entities::repository::Column::DeletedAt,
                            sea_orm::sea_query::Expr::value(Some(Utc::now())),
                        )
                        .filter(rg_db::entities::repository::Column::Id.eq(repo_id))
                        .exec(&db)
                        .await?;
                    Ok(())
                },
            )
            .await
            .expect_err("soft-deleted repository must refuse release publication");
            let nf = err
                .downcast_ref::<crate::error::NotFound>()
                .expect("expected NotFound for soft-deleted repo");
            assert_eq!(nf.resource, "repository");
            let row = rg_db::ops::release_ops::find_by_id(&db, release_id)
                .await
                .unwrap()
                .unwrap();
            assert!(
                row.is_draft,
                "release must stay draft when repo is soft-deleted"
            );
        }

        // Case 2: revoked repository write access -> Forbidden.
        {
            let (_dir, db, repo_id, _owner_id, release_id) = fixture().await;
            let pools = db.owned();
            let collab = rg_db::ops::user_ops::create_user(
                &db,
                "revoked-writer",
                "revoked-writer@example.invalid",
                "",
                "Collab",
            )
            .await
            .unwrap();
            rg_db::ops::repo_collaborator_ops::create(
                &db,
                rg_db::entities::repo_collaborator::ActiveModel {
                    repo_id: Set(repo_id),
                    user_id: Set(collab.id),
                    permission: Set("write".to_string()),
                    created_at: Set(Utc::now()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            release_row_update(&db, repo_id, release_id, Some(true), None).await;

            let err = commit_release_mutation(
                &pools,
                repo_id,
                release_id,
                Some("After write revoke"),
                None,
                Some(false),
                None,
                collab.id,
                true,
                None,
                || async {
                    rg_db::ops::repo_collaborator_ops::delete_in(&db, repo_id, collab.id).await?;
                    Ok(())
                },
            )
            .await
            .expect_err("revoked writer must be refused inside the locked transaction");
            assert!(
                err.is::<crate::error::Forbidden>(),
                "expected Forbidden, got: {err:#}"
            );
            let row = rg_db::ops::release_ops::find_by_id(&db, release_id)
                .await
                .unwrap()
                .unwrap();
            assert!(
                row.is_draft,
                "release must stay draft after write revocation"
            );
        }

        // Case 3: uncommitted repository-locked tag rule revocation blocks
        // publication until commit, then publication observes the revocation.
        {
            let (_dir, db, repo_id, owner_id, release_id) = fixture().await;
            let collab = rg_db::ops::user_ops::create_user(
                &db,
                "wait-writer",
                "wait-writer@example.invalid",
                "",
                "Writer",
            )
            .await
            .unwrap();
            rg_db::ops::repo_collaborator_ops::create(
                &db,
                rg_db::entities::repo_collaborator::ActiveModel {
                    repo_id: Set(repo_id),
                    user_id: Set(collab.id),
                    permission: Set("write".to_string()),
                    created_at: Set(Utc::now()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            release_row_update(&db, repo_id, release_id, Some(true), None).await;
            let now = Utc::now();
            let rule = rg_db::ops::protected_tag_ops::create_with_push_grants(
                &db,
                Some(owner_id),
                rg_db::entities::protected_tag::ActiveModel {
                    id: NotSet,
                    repo_id: Set(repo_id),
                    pattern: Set("v*".to_string()),
                    allowed_user_ids: Set(None),
                    created_at: Set(now),
                    updated_at: Set(now),
                },
                Some(vec![owner_id, collab.id]),
            )
            .await
            .unwrap();

            // Admin holds repository lock + writes revocation without committing yet.
            let admin_tx = db.begin().await.unwrap();
            rg_db::ops::administration_ops::lock_repository(&admin_tx, repo_id)
                .await
                .unwrap();
            let held = rg_db::user_grants::lock_principals(&admin_tx, &[owner_id])
                .await
                .unwrap();
            rg_db::user_grants::replace(
                &admin_tx,
                &held,
                rg_db::user_grants::Target::ProtectedTag(rule.id),
                Some(&[owner_id]),
            )
            .await
            .unwrap();

            let db_for_pub = db.clone();
            let collab_id = collab.id;
            let pub_task = tokio::spawn(async move {
                update_release_guarded(
                    &db_for_pub,
                    repo_id,
                    release_id,
                    Some("Raced publish"),
                    None,
                    Some(false),
                    None,
                    collab_id,
                    true,
                )
                .await
            });
            // Yield several times: pub_task must stay blocked behind admin_tx's lock.
            for _ in 0..32 {
                tokio::task::yield_now().await;
            }
            assert!(
                !pub_task.is_finished(),
                "release publication must wait while admin holds the repository lock"
            );

            admin_tx.commit().await.unwrap();

            let err = pub_task
                .await
                .unwrap()
                .expect_err("publication must observe the committed tag-rule revocation");
            assert!(
                err.is::<crate::error::Conflict>(),
                "expected Conflict after admin committed revocation, got: {err:#}"
            );
            let row = rg_db::ops::release_ops::find_by_id(&db, release_id)
                .await
                .unwrap()
                .unwrap();
            assert!(row.is_draft, "release must remain draft");
        }
    }

    /// Round 4 #2: when `COMMIT` ends with `CommitOutcomeUnknown`, the row
    /// re-read by `read_decided` must match the exact row saved before `COMMIT`
    /// in full:
    /// 1. A publishes with `is_prerelease = true` and loses the `COMMIT`
    ///    answer; before `read_decided`, B changes the title and resets
    ///    `is_prerelease = false`. Because the re-read row differs from A's
    ///    saved row, A must keep `CommitOutcomeUnknown` instead of mixing B's
    ///    row with A's transitions.
    /// 2. A's `COMMIT` rolls back with `CommitOutcomeUnknown`; before
    ///    `read_decided`, B independently publishes the draft. Because the
    ///    re-read row differs from A's saved row, A must keep
    ///    `CommitOutcomeUnknown` instead of announcing a second time.
    /// 3. When the re-read row matches A's saved row in full, A recovers its
    ///    saved row and exact locked transitions.
    #[tokio::test]
    async fn lost_commit_recovers_only_when_reread_row_matches_saved_row_in_full() {
        use sea_orm::ConnectionTrait as _;

        let install_commit_outage = |db: DatabaseConnection| async move {
            db.execute_unprepared(
                "CREATE TABLE outage_parent (id INTEGER PRIMARY KEY); \
                 CREATE TABLE outage (parent_id INTEGER REFERENCES outage_parent (id) \
                     DEFERRABLE INITIALLY DEFERRED); \
                 CREATE TRIGGER outage_of_releases AFTER UPDATE ON releases \
                 BEGIN INSERT INTO outage VALUES (1); END;",
            )
            .await
            .unwrap();
        };
        let clear_commit_outage = |db: DatabaseConnection| async move {
            db.execute_unprepared("DROP TRIGGER outage_of_releases;")
                .await
                .unwrap();
        };

        // Case 1: A published (`title = "By A"`, `is_prerelease = true`), lost
        // the COMMIT reply, and before `read_decided` B edited the published
        // release (`title = "By B"`, `is_prerelease = false`).
        {
            let (_dir, db, repo_id, owner_id, release_id) = fixture().await;
            let pools = db.owned();
            release_row_update(&db, repo_id, release_id, Some(true), Some(false)).await;
            let db_before_tx = db.clone();
            let db_before_read = db.clone();

            let err = commit_release_mutation_with_hooks(
                &pools,
                repo_id,
                release_id,
                Some("By A"),
                None,
                Some(false),
                Some(true),
                owner_id,
                true,
                None,
                || async move {
                    install_commit_outage(db_before_tx).await;
                    Ok(())
                },
                |_expected| async move {
                    clear_commit_outage(db_before_read.clone()).await;
                    // State after A committed and B subsequently edited title + cleared prerelease.
                    rg_db::ops::release_ops::update_guarded_checked(
                        &db_before_read,
                        repo_id,
                        release_id,
                        Some("By B".to_string()),
                        None,
                        Some(false),
                        Some(false),
                        Utc::now() + chrono::Duration::seconds(1),
                        true,
                        |_| Box::pin(std::future::ready(Ok(()))),
                        |_, _, _| Box::pin(std::future::ready(Ok(()))),
                    )
                    .await
                    .unwrap();
                    Ok(())
                },
            )
            .await
            .expect_err("row mutated by B before read_decided must not recover as A's publish");
            assert!(err.is::<rg_db::CommitOutcomeUnknown>(), "{err:#}");
        }

        // Case 2: A's COMMIT rolled back with CommitOutcomeUnknown, and before
        // `read_decided` B independently published the draft (even with the
        // same title, its `updated_at` differs).
        {
            let (_dir, db, repo_id, owner_id, release_id) = fixture().await;
            let pools = db.owned();
            release_row_update(&db, repo_id, release_id, Some(true), Some(false)).await;
            let db_before_tx = db.clone();
            let db_before_read = db.clone();

            let err = commit_release_mutation_with_hooks(
                &pools,
                repo_id,
                release_id,
                Some("Same title"),
                None,
                Some(false),
                None,
                owner_id,
                true,
                None,
                || async move {
                    install_commit_outage(db_before_tx).await;
                    Ok(())
                },
                |expected| {
                    let b_time = expected.updated_at + chrono::Duration::seconds(1);
                    async move {
                        clear_commit_outage(db_before_read.clone()).await;
                        rg_db::ops::release_ops::update_guarded_checked(
                            &db_before_read,
                            repo_id,
                            release_id,
                            Some("Same title".to_string()),
                            None,
                            Some(false),
                            None,
                            b_time,
                            true,
                            |_| Box::pin(std::future::ready(Ok(()))),
                            |_, _, _| Box::pin(std::future::ready(Ok(()))),
                        )
                        .await
                        .unwrap();
                        Ok(())
                    }
                },
            )
            .await
            .expect_err("draft published by B after A rolled back must not be announced by A");
            assert!(err.is::<rg_db::CommitOutcomeUnknown>(), "{err:#}");
        }

        // Case 3 (positive): A's exact persisted row is present when
        // `read_decided` runs → A recovers its saved row and exact transitions.
        {
            let (_dir, db, repo_id, owner_id, release_id) = fixture().await;
            let pools = db.owned();
            release_row_update(&db, repo_id, release_id, Some(true), Some(false)).await;
            let db_before_tx = db.clone();
            let db_before_read = db.clone();

            let outcome = commit_release_mutation_with_hooks(
                &pools,
                repo_id,
                release_id,
                Some("Exact A"),
                None,
                Some(false),
                Some(true),
                owner_id,
                true,
                None,
                || async move {
                    install_commit_outage(db_before_tx).await;
                    Ok(())
                },
                |expected| {
                    let expected = expected.clone();
                    async move {
                        clear_commit_outage(db_before_read.clone()).await;
                        // Persist the exact row A produced before COMMIT.
                        rg_db::ops::release_ops::update_guarded_checked(
                            &db_before_read,
                            repo_id,
                            release_id,
                            Some(expected.title.clone()),
                            expected.body.clone(),
                            Some(expected.is_draft),
                            Some(expected.is_prerelease),
                            expected.updated_at,
                            true,
                            |_| Box::pin(std::future::ready(Ok(()))),
                            |_, _, _| Box::pin(std::future::ready(Ok(()))),
                        )
                        .await
                        .unwrap();
                        Ok(())
                    }
                },
            )
            .await
            .expect("exact matching row on read_decided must confirm A's publication");
            match outcome {
                ReleaseUpdate::Updated(changes) => {
                    assert!(changes.published);
                    assert_eq!(changes.draft_changed, Some(false));
                    assert_eq!(changes.prerelease_changed, Some(true));
                    assert_eq!(changes.release.title, "Exact A");
                    assert!(!changes.release.is_draft);
                    assert!(changes.release.is_prerelease);
                }
                ReleaseUpdate::NeedsPublishCheck => panic!("expected Updated"),
            }
        }
    }
}

/// Guards for the download-path resolver — the release-asset half of the
/// hash-first-then-stream refactor (card_7e762d2c19b0).
///
/// The handler's own memory cost is measured through the primitive it composes
/// (`http_stream::hash_local_file` + `file_body_with_idle`), which already has
/// its own VmHWM regression in `crates/rg-http/src/http_stream.rs`. What lives
/// here is the composition: an asset uploaded via the default local backend
/// has to come back as [`AssetSource::LocalFile`] (so the handler picks the
/// zero-copy path) and never as `Buffered`, because the buffered branch is the
/// remote-backend fallback and would put the asset back in heap.
#[cfg(test)]
mod download_source_tests {
    use super::*;
    use crate::blob_storage::LocalBlobStorage;
    use sea_orm::NotSet;

    async fn fixture() -> (
        tempfile::TempDir,
        DatabaseConnection,
        LocalBlobStorage,
        String,
        String,
        Asset,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = rg_db::connect_with_pool(
            &format!(
                "sqlite://{}?mode=rwc",
                dir.path().join("release.db").display()
            ),
            rg_db::TEST_CONNECT_TIMEOUT_SECS,
            60,
            4,
        )
        .await
        .expect("connect sqlite");
        rg_db::run_migrations(&db).await.expect("run migrations");

        let owner_row = rg_db::ops::user_ops::create_user(
            &db,
            "asset-download-owner",
            "asset-download-owner@example.invalid",
            "",
            "Owner",
        )
        .await
        .expect("create owner");
        let now = Utc::now();
        let repo = rg_db::ops::repo_ops::create(
            &db,
            rg_db::entities::repository::ActiveModel {
                id: NotSet,
                owner_id: Set(owner_row.id),
                name: Set("asset-download-repo".to_string()),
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
        let release = rg_db::ops::release_ops::create(
            &db,
            ReleaseActiveModel {
                id: NotSet,
                repo_id: Set(repo.id),
                tag_name: Set("v1.0.0".to_string()),
                target_commitish: Set("main".to_string()),
                title: Set("One".to_string()),
                body: Set(None),
                is_draft: Set(false),
                is_prerelease: Set(false),
                author_id: Set(Some(owner_row.id)),
                created_at: Set(now),
                updated_at: Set(now),
                original_author: NotSet,
                original_author_id: NotSet,
                original_service: NotSet,
            },
        )
        .await
        .expect("create release");
        let asset = rg_db::ops::release_ops::create_asset(
            &db,
            AssetActiveModel {
                id: NotSet,
                release_id: Set(release.id),
                filename: Set("payload.bin".to_string()),
                size: Set(0),
                content_type: Set("application/octet-stream".to_string()),
                download_count: Set(0),
                uploader_id: Set(Some(owner_row.id)),
                created_at: Set(now),
                sha256: Set(None),
                attestation: Set(None),
            },
        )
        .await
        .expect("create asset row");

        let repo_root = dir.path().join("repos");
        tokio::fs::create_dir_all(&repo_root)
            .await
            .expect("create repo_root");
        let storage = LocalBlobStorage::new(&repo_root);

        let owner = owner_row.username.clone();
        let repo_name = repo.name.clone();
        (dir, db, storage, owner, repo_name, asset)
    }

    async fn seed_asset_bytes(
        storage: &LocalBlobStorage,
        owner: &str,
        repo_name: &str,
        asset: &Asset,
        bytes: &[u8],
    ) {
        let key = asset_blob_key(owner, repo_name, asset).expect("build asset key");
        let path = storage
            .local_path(&key)
            .expect("local backend must expose a path");
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .expect("create asset dir");
        }
        tokio::fs::write(&path, bytes)
            .await
            .expect("write asset bytes");
    }

    /// The local backend has to come back as `LocalFile` so the handler can
    /// stream and hash off disk. A mutation that always returns
    /// `AssetSource::Buffered(storage.get(&key).await?)` would put the asset
    /// back in heap — this test reads it before the VmHWM one ever runs.
    #[tokio::test]
    async fn resolve_asset_source_returns_local_file_for_the_local_backend() {
        let (_dir, _db, storage, owner, repo_name, asset) = fixture().await;
        seed_asset_bytes(&storage, &owner, &repo_name, &asset, b"payload").await;

        let source = resolve_asset_source(
            &storage,
            std::path::Path::new("does-not-matter"),
            &owner,
            &repo_name,
            &asset,
        )
        .await
        .expect("resolve local asset");

        match source {
            AssetSource::LocalFile { path, size } => {
                assert_eq!(
                    size, 7,
                    "the resolver's size must match the on-disk metadata"
                );
                assert!(
                    path.starts_with(storage.root()),
                    "local backend asset must live under the storage root, got {}",
                    path.display()
                );
            }
            AssetSource::Buffered(_) => panic!(
                "the local backend returned Buffered — a mutation put the asset back in heap"
            ),
        }
    }

    /// An asset whose key is missing in blob storage but present in the
    /// pre-migration `<owner>/<repo>.releases/assets/…` layout must still come
    /// back as `LocalFile`, so legacy installations keep the same disk-bound
    /// download path as the current one.
    #[tokio::test]
    async fn resolve_asset_source_falls_back_to_the_legacy_on_disk_layout() {
        let (dir, _db, storage, owner, repo_name, asset) = fixture().await;
        // Blob storage stays empty — force the fallback branch.
        let repo_root = dir.path().join("repos");
        let legacy =
            asset_file_path(&repo_root, &owner, &repo_name, &asset).expect("a plain file name");
        tokio::fs::create_dir_all(legacy.parent().unwrap())
            .await
            .expect("create legacy dir");
        tokio::fs::write(&legacy, b"legacy asset bytes")
            .await
            .expect("write legacy asset");

        let source = resolve_asset_source(&storage, &repo_root, &owner, &repo_name, &asset)
            .await
            .expect("resolve legacy asset");

        match source {
            AssetSource::LocalFile { path, size } => {
                assert_eq!(path, legacy, "legacy fallback must return the legacy path");
                assert_eq!(size, b"legacy asset bytes".len() as u64);
            }
            AssetSource::Buffered(_) => {
                panic!("legacy fallback must return LocalFile, not Buffered")
            }
        }
    }

    /// A second row in the fixture's release, with the name and digest the
    /// test chooses.
    async fn asset_row(
        db: &DatabaseConnection,
        template: &Asset,
        filename: &str,
        sha256: Option<&str>,
    ) -> Asset {
        rg_db::ops::release_ops::create_asset(
            db,
            AssetActiveModel {
                id: NotSet,
                release_id: Set(template.release_id),
                filename: Set(filename.to_string()),
                size: Set(0),
                content_type: Set("application/octet-stream".to_string()),
                download_count: Set(0),
                uploader_id: Set(template.uploader_id),
                created_at: Set(Utc::now()),
                sha256: Set(sha256.map(str::to_string)),
                attestation: Set(None),
            },
        )
        .await
        .expect("create asset row")
    }

    /// Security audit finding #1, the fallback half. A stored name that is a
    /// path — absolute, or climbing out with `..` — must be refused by the
    /// legacy lookup, not resolved: `Path::join` would otherwise hand back the
    /// file the name points at, and the fallback would serve it.
    #[tokio::test]
    async fn the_legacy_fallback_refuses_a_stored_name_that_is_a_path() {
        let (dir, db, storage, owner, repo_name, asset) = fixture().await;
        let repo_root = dir.path().join("repos");
        // The file the hostile names point at: outside the asset root, inside
        // the state directory — where the encryption key lives.
        let secret = dir.path().join("encryption_key");
        tokio::fs::write(&secret, b"the key")
            .await
            .expect("write the secret");
        let absolute = secret.to_string_lossy().into_owned();
        // `<dir>/repos/<owner>/<repo>.releases/assets/<id>` is five levels
        // below `<dir>`.
        let climbing = "../../../../../encryption_key";

        for hostile in [absolute.as_str(), climbing] {
            let row = asset_row(&db, &asset, hostile, None).await;
            // The naive join reaches the secret — this is what the lookup
            // used to do. The directory has to exist for `..` to resolve
            // through it; an absolute name needs nothing.
            let asset_dir =
                asset_storage_dir(&repo_root, &owner, &repo_name).join(row.id.to_string());
            tokio::fs::create_dir_all(&asset_dir)
                .await
                .expect("create the asset directory");
            assert_eq!(
                tokio::fs::read(asset_dir.join(&row.filename)).await.expect(
                    "the unchecked join must reach the secret, or this test proves nothing"
                ),
                b"the key",
                "{hostile:?}"
            );

            let Err(error) =
                resolve_asset_source(&storage, &repo_root, &owner, &repo_name, &row).await
            else {
                panic!("a stored name that is a path must be refused, not served: {hostile:?}");
            };
            let rendered = format!("{error:#}");
            assert!(
                !rendered.contains("encryption_key"),
                "the error must not spell the hostile name back: {rendered}"
            );
        }
    }

    /// Security audit finding #1, the race half. A row that carries a digest
    /// was written through the blob store — digests arrived after that move —
    /// so the pre-migration layout has nothing of it, and the fallback must
    /// not look there. A download of such a row whose bytes are missing must
    /// be told the asset is not there, not handed a path under `repo_root`.
    #[tokio::test]
    async fn the_legacy_fallback_is_closed_to_a_row_written_through_the_blob_store() {
        let (dir, db, storage, owner, repo_name, asset) = fixture().await;
        let repo_root = dir.path().join("repos");
        let fresh = asset_row(
            &db,
            &asset,
            "payload.bin",
            Some("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"),
        )
        .await;
        // Bytes where the legacy lookup would find them, and none in the
        // blob store.
        let legacy =
            asset_file_path(&repo_root, &owner, &repo_name, &fresh).expect("a plain file name");
        tokio::fs::create_dir_all(legacy.parent().unwrap())
            .await
            .expect("create legacy dir");
        tokio::fs::write(&legacy, b"not the asset")
            .await
            .expect("write legacy bytes");

        let Err(error) =
            resolve_asset_source(&storage, &repo_root, &owner, &repo_name, &fresh).await
        else {
            panic!("a row with a digest has no legacy copy; the fallback must not serve one");
        };
        assert!(
            error.downcast_ref::<crate::error::NotFound>().is_some(),
            "an asset whose bytes are not stored yet is a typed not-found, got {error:#}"
        );
    }

    /// The door itself: a name that is a path is refused before a row or a
    /// blob exists, and refused as the uploader's mistake.
    #[tokio::test]
    async fn an_upload_whose_name_is_a_path_writes_neither_a_row_nor_a_blob() {
        let (dir, db, storage, _, _, asset) = fixture().await;
        let source = dir.path().join("staged-upload");
        tokio::fs::write(&source, b"payload")
            .await
            .expect("stage the upload");
        let uploader = asset.uploader_id.expect("the fixture sets an uploader");

        for hostile in [
            "/data/encryption_key",
            "../../x",
            "..",
            "..\\..\\x",
            "a/b",
            "",
        ] {
            let Err(error) = upload_asset_from_file(
                &db,
                asset.release_id,
                &storage,
                dir.path(),
                hostile,
                "application/octet-stream",
                uploader,
                &source,
                7,
            )
            .await
            else {
                panic!("a name that is a path must be refused: {hostile:?}");
            };
            assert!(
                error
                    .downcast_ref::<crate::error::InvalidRequest>()
                    .is_some(),
                "the refusal is the uploader's to fix: {hostile:?} -> {error:#}"
            );
        }

        let rows = rg_db::ops::release_ops::list_assets(&db, asset.release_id)
            .await
            .expect("list assets");
        assert_eq!(
            rows.len(),
            1,
            "only the fixture's own row may exist: {:?}",
            rows.iter().map(|row| &row.filename).collect::<Vec<_>>()
        );
        let stored = storage.list(None).await.expect("blob inventory");
        assert!(
            stored.is_empty(),
            "a refused upload must write nothing: {stored:?}"
        );
    }

    /// The path builder on its own: a plain name lands under the asset's
    /// directory, anything else is an error rather than a different directory.
    #[test]
    fn asset_file_path_stays_under_the_asset_directory_or_refuses() {
        let root = Path::new("/srv/plombir-git/repos");
        let row = |filename: &str| Asset {
            id: 7,
            release_id: 1,
            filename: filename.to_string(),
            size: 0,
            content_type: "application/octet-stream".to_string(),
            download_count: 0,
            uploader_id: None,
            created_at: Utc::now(),
            sha256: None,
            attestation: None,
        };
        let asset_dir = root.join("alice/app.releases/assets/7");

        for plain in ["payload.bin", "пакет 1.0 (final).tgz", "release;notes.txt"] {
            let path = asset_file_path(root, "alice", "app", &row(plain)).expect("a plain name");
            assert_eq!(path, asset_dir.join(plain));
        }
        for hostile in [
            "/data/encryption_key",
            "../../../plombir-git.db",
            "..",
            ".",
            "a/b",
            "",
        ] {
            assert!(
                asset_file_path(root, "alice", "app", &row(hostile)).is_err(),
                "a stored name that is a path must be refused: {hostile:?}"
            );
        }
    }

    /// Peak resident set size, in bytes — the same probe every VmHWM
    /// regression in this workspace uses.
    ///
    /// The *peak* (`VmHWM`), not the current RSS: a `Vec` collected and then
    /// dropped is back off the books by the time the reading is taken. The
    /// high-water mark is the number a `.get() -> Vec<u8>` mutation moves.
    fn peak_resident_bytes() -> Option<u64> {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        let line = status
            .lines()
            .find(|line| line.starts_with("VmHWM:"))?
            .strip_prefix("VmHWM:")?;
        let kib: u64 = line.split_whitespace().next()?.parse().ok()?;
        Some(kib * 1024)
    }

    /// The measurement the fix exists for: downloading a large asset through
    /// the service pipeline (resolve → hash → open) must not grow the process
    /// by the asset's own size.
    ///
    /// Mutating `resolve_asset_source` to always return
    /// `AssetSource::Buffered(storage.get(&key).await?)` on the local backend
    /// would put the whole asset back in heap and turn this red.
    #[cfg_attr(not(target_os = "linux"), ignore = "reads /proc/self/status")]
    #[tokio::test]
    async fn downloading_a_large_asset_does_not_grow_the_process_by_its_size() {
        const CHUNK: usize = 1024 * 1024;
        const CHUNKS: usize = 256;
        const TOTAL: usize = CHUNK * CHUNKS;

        let (_dir, db, storage, owner, repo_name, asset) = fixture().await;

        // Seed the asset on disk in bounded chunks — allocating one `Vec` of
        // TOTAL would already grow VmHWM by TOTAL and hide what the download
        // pipeline costs.
        let key = asset_blob_key(&owner, &repo_name, &asset).expect("build asset key");
        let path = storage
            .local_path(&key)
            .expect("local backend must expose a path");
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .expect("create asset dir");
        }
        {
            use tokio::io::AsyncWriteExt as _;
            let mut file = tokio::fs::File::create(&path).await.unwrap();
            let chunk = vec![b'r'; CHUNK];
            for _ in 0..CHUNKS {
                file.write_all(&chunk).await.unwrap();
            }
            file.flush().await.unwrap();
        }

        let before = peak_resident_bytes().expect("no /proc/self/status to measure against");

        let (_asset, source) = download_asset(
            &db,
            asset.id,
            &storage,
            std::path::Path::new("does-not-matter"),
            &owner,
            &repo_name,
        )
        .await
        .expect("download the large asset");

        let (path, size) = match source {
            AssetSource::LocalFile { path, size } => (path, size),
            AssetSource::Buffered(bytes) => panic!(
                "the local backend must return LocalFile — Buffered {} bytes indicates \
                 the resolver was mutated to `.get()`",
                bytes.len()
            ),
        };
        assert_eq!(size as usize, TOTAL);
        // Hash-first-then-stream: the pipeline the handler runs. Both halves
        // are streaming primitives; a mutation that reverts either to
        // `tokio::fs::read` puts the asset back in heap.
        let sha = hash_release_asset_file(&path).await.expect("hash asset");
        assert_eq!(sha.len(), 64);
        // The handler follows the streaming hash with `File::open` +
        // `metadata().len()` — spelt out here so a mutation that reintroduces a
        // whole-file read on the way to `Content-Length` (`tokio::fs::read`,
        // `read_to_end`) shows up in the VmHWM assertion below.
        let file = tokio::fs::File::open(&path)
            .await
            .expect("open asset for stream");
        let on_disk_size = file.metadata().await.expect("stat asset for stream").len();
        assert_eq!(on_disk_size as usize, TOTAL);
        drop(file);

        let after = peak_resident_bytes().expect("no /proc/self/status to measure against");
        let grew = after.saturating_sub(before);
        let ceiling = (TOTAL / 4) as u64;
        assert!(
            grew < ceiling,
            "a {} MiB asset grew the process by {} MiB — the resolver returned \
             Buffered instead of streaming from disk",
            TOTAL / (1024 * 1024),
            grew / (1024 * 1024)
        );
    }
}
