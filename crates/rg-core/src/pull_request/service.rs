//! Pull request service — PR creation, diff, merge strategies.

use anyhow::{bail, Context, Result};
use chrono::Utc;
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DatabaseTransaction, EntityTrait, Set,
    TransactionTrait,
};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use crate::db::DbPools;
use crate::error::NotFound;
use crate::issue::service::hold_milestone;
use crate::lfs::service::LfsRepository;
use crate::operation_lock::{self, OperationLock, Subject};
use crate::repo::service::{
    keep_storage_in_place, lock_repo_and_require_write, RepoOrgChanged, StorageInPlace,
};
use rg_git::attribute_files::AttributeFiles;
use rg_git::protocol::receive_pack::RefUpdate;
use rg_git::tree_walk::{changed_entries, for_each_changed_file, is_submodule_change};

use rg_db::entities::pull_request::{self, Model as PullRequest};
use rg_db::entities::repository as repo_entity;
use rg_db::ops::merge_completion_ops::{self, Completed};
use rg_db::ops::{pr_label_ops, pull_request_ops};

use super::diff_limits::{
    json_len, DiffCompleteness, DiffLimits, DiffTruncation, PatchReader, DIFF_LIMITS,
};
use super::held_commits::{LandedMerge, MergeMarks, MergeOutcome};
use super::replay::{replay_commits, Replayed};
use super::scratch_ref::ScratchRef;

// ── PR CRUD ─────────────────────────────────────────────────────────────

/// Public pull request view: the row itself plus canonical label names read
/// from `pr_labels` → `labels`.
///
/// `labels` keeps the JSON-string wire shape shared with [`crate::issue::IssueWithLabels`]
/// and pre-`pr_labels` pull request responses so existing API consumers do not
/// break while the retired `pull_requests.labels` column is no longer read or
/// written.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PullRequestWithLabels {
    #[serde(flatten)]
    pub pr: PullRequest,
    pub labels: Option<String>,
}

fn serialize_pr_label_names(names: Vec<String>) -> Result<Option<String>> {
    if names.is_empty() {
        return Ok(None);
    }
    serde_json::to_string(&names)
        .map(Some)
        .context("serialize canonical pull request label names")
}

/// Attach canonical label names from `pr_labels` to a batch of pull requests
/// in a single query.
pub async fn prs_with_labels(
    db: &DatabaseConnection,
    prs: Vec<PullRequest>,
) -> Result<Vec<PullRequestWithLabels>> {
    let pr_ids: Vec<i64> = prs.iter().map(|pr| pr.id).collect();
    let mut names_by_pr = pr_label_ops::get_label_names_by_pr_ids(db, &pr_ids).await?;
    prs.into_iter()
        .map(|pr| {
            let names = names_by_pr.remove(&pr.id).unwrap_or_default();
            Ok(PullRequestWithLabels {
                pr,
                labels: serialize_pr_label_names(names)?,
            })
        })
        .collect()
}

/// Create a new pull request.
///
/// If `head_repo_id` is provided, this is a fork PR (cross-repository).
/// The `head_branch` should contain just the branch name (not `owner:branch` format).
///
/// `delivery_tracker` carries the watch fan-out off this call's critical path —
/// see [`announce_pr_to_watchers`] for what `None` means.
#[allow(clippy::too_many_arguments)]
pub async fn create_pr(
    db: &impl crate::db::DbPools,
    repo_root: &std::path::Path,
    repo_id: i64,
    author_id: i64,
    title: String,
    body: Option<String>,
    head_branch: String,
    base_branch: String,
    head_repo_id: Option<i64>,
    is_draft: bool,
    milestone_id: Option<i64>,
    labels: Option<Vec<String>>,
    delivery_tracker: Option<&crate::task_tracker::TaskTracker>,
) -> Result<PullRequest> {
    let pools = db.owned();
    let db = pools.read();
    // The two things the caller can get wrong here carry `InvalidRequest`;
    // everything after them is a query or a git read of ours, and a failure
    // there must not be reported as a malformed request.
    if title.trim().is_empty() {
        return Err(crate::error::invalid_request("PR title cannot be empty"));
    }
    crate::text_limits::check("title", &title, crate::text_limits::MAX_LINE_CHARS)?;
    crate::text_limits::check_optional(
        "body",
        body.as_deref(),
        crate::text_limits::MAX_BODY_CHARS,
    )?;
    // A fork has a branch of that name too, and it is another one.
    if head_branch == base_branch && head_repo_id.is_none_or(|head| head == repo_id) {
        return Err(crate::error::invalid_request(
            "head and base branches cannot be the same",
        ));
    }
    // Both branch names are caller input and both outlive this call: the head is
    // handed to `try_get_branch_sha`, where a spelling gix rejects used to
    // surface as an operational 500, and the base is only ever written to the
    // row — where it is not read again until a merge, a diff or a CI trigger
    // fails on it far from the request that stored it. Checked before the first
    // query so neither can be persisted.
    //
    // Distinct from the "not found" answers further down: this says the name
    // cannot exist, those say no such branch exists here.
    for (label, branch) in [("head", &head_branch), ("base", &base_branch)] {
        crate::text_limits::check(
            &format!("{label} branch name"),
            branch,
            crate::text_limits::MAX_LINE_CHARS,
        )?;
        rg_git::refname::validate_branch_name(branch)
            .map_err(|_| crate::error::invalid_request(format!("invalid {label} branch name")))?;
    }

    // Validate requested labels before touching git refs: an unknown or
    // foreign label is refused with 404 without creating a PR or holding refs.
    if let Some(ref names) = labels {
        crate::label::service::resolve_label_ids_not_found(db, repo_id, names).await?;
    }

    // A pull request an agent run opens is that run's for good (ADR-0001 D4):
    // the CI gate holds every head of it for a person. One run opens one pull
    // request — a second would carry the same agent's code past the gate the
    // first one is held by.
    let agent_run = match crate::auth::credential_context::current()
        .and_then(|credential| credential.agent_run_attempt_id)
    {
        Some(attempt_id) => {
            let run = rg_db::ops::agent_run_ops::run_of_attempt(db, attempt_id)
                .await?
                .ok_or_else(|| {
                    crate::error::forbidden("the agent run this token was issued for is gone")
                })?;
            // A round of review works on the one it was started for.
            if run.result_pull_request_id.or(run.pull_request_id).is_some() {
                return Err(crate::error::conflict(
                    "this agent run already has its pull request",
                ));
            }
            Some(run.id)
        }
        None => None,
    };

    let target_repo = repo_entity::Entity::find_by_id(repo_id)
        .one(db)
        .await?
        .context("target repository not found")?;
    let target_namespace = repository_namespace(db, &target_repo).await?;
    let target_path = repo_root.join(format!("{target_namespace}/{}.git", target_repo.name));

    // Resolve head SHA (for same-repo PRs, look up branch; for fork PRs, use the head repo).
    // A missing branch is a caller error, but an unreadable repository or ref store
    // is ours: `try_get_branch_sha` preserves that distinction instead of turning both
    // into a nullable `head_sha` on a newly-created PR.
    let fork = if let Some(head_repo_id) = head_repo_id {
        // For fork PRs, resolve from the fork repo's git data
        let head_repo = repo_entity::Entity::find_by_id(head_repo_id)
            .one(db)
            .await?
            .ok_or_else(super::fork_source::unavailable)?;
        if head_repo.deleted_at.is_some() {
            return Err(super::fork_source::unavailable());
        }
        if !super::fork_source::may_publish(db, &head_repo, author_id).await? {
            return Err(crate::error::forbidden(
                "write access to a private head repository is required to open a pull request",
            ));
        }
        let held = super::fork_source::open(db, repo_root, &head_repo).await?;
        Some(std::sync::Arc::new(held))
    } else {
        None
    };
    let head_from = fork.clone();
    let branch_for_read = head_branch.clone();
    let base_for_read = base_branch.clone();
    let base_path = target_path.clone();
    let read = crate::blocking::run_blocking_git("read pull request branches", move || {
        let head_path = head_from.as_ref().map_or(&*base_path, |fork| fork.path());
        Ok((
            crate::repo::service::try_get_branch_sha(head_path, &branch_for_read)?,
            crate::repo::service::try_get_branch_sha(&base_path, &base_for_read)?,
        ))
    })
    .await;
    if let Some(fork) = &fork {
        fork.still_in_place(db, repo_root).await?;
    }
    let (head_sha, base_sha) = read?;
    let head_sha = head_sha.ok_or_else(|| {
        crate::error::invalid_request(format!("head branch '{head_branch}' not found"))
    })?;
    // Nothing merges into a branch that is not there, and no protection rule
    // was asked about it: the pull request would sit open until somebody
    // created the branch (F25, card_1b189c69b5ec).
    if base_sha.is_none() {
        return Err(crate::error::invalid_request(format!(
            "base branch '{base_branch}' not found"
        )));
    }
    // Held in the target repository before the row that needs it exists: from
    // then on neither a force-push nor deleting the branch or the whole fork
    // takes the head away. A fork may have moved since it was read; what was
    // brought over is the head.
    let held = crate::repo::objects::while_kept(repo_root, repo_id, async {
        match fork {
            Some(fork) => {
                super::held_commits::bring_from_fork(
                    db,
                    repo_root,
                    &target_path,
                    fork,
                    &head_branch,
                    None,
                )
                .await
            }
            None => super::held_commits::PendingCommit::local(&target_path, head_sha).await,
        }
    });
    let head = held.await.context("hold the head of a new pull request")?;

    let head_is_external = head_repo_id.is_none()
        && super::external_head::is_external(db, repo_id, &head_branch).await?;

    let base_of_model = base_branch.clone();
    let model = pull_request::ActiveModel {
        id: sea_orm::NotSet,
        repo_id: Set(repo_id),
        // Allocated against the UNIQUE key by the insert below, not here: the
        // number is only free until someone else's insert takes it.
        number: sea_orm::NotSet,
        title: Set(title),
        body: Set(body),
        state: Set("open".to_string()),
        is_draft: Set(is_draft),
        auto_merge_enabled: Set(false),
        auto_merge_strategy: Set(None),
        auto_merge_enabled_by_id: Set(None),
        auto_merge_enabled_at: Set(None),
        author_id: Set(author_id),
        reviewer_id: sea_orm::NotSet,
        head_branch: Set(head_branch),
        base_branch: Set(base_branch),
        head_sha: Set(Some(head.sha.clone())),
        merge_strategy: Set(None),
        merge_commit_sha: Set(None),
        base_sha: Set(None),
        head_repo_id: Set(head_repo_id),
        head_is_external: Set(head_is_external),
        ci_approved_sha: Set(None),
        ci_approved_by: Set(None),
        ci_approved_at: Set(None),
        milestone_id: Set(milestone_id),
        labels: sea_orm::NotSet,
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        closed_at: Set(None),
        merged_at: Set(None),
        original_author: sea_orm::NotSet,
        original_author_id: sea_orm::NotSet,
        original_service: sea_orm::NotSet,
        closing_issues: sea_orm::NotSet,
    };

    // The base was read before the head was brought over, which takes a while.
    let base = match hold_base(db, repo_root, repo_id, &base_of_model).await {
        Ok(base) => base,
        Err(error) => {
            head.discard().await;
            return Err(error);
        }
    };
    let inserted =
        insert_with_repo_number_with_labels(db, repo_id, author_id, model, labels.as_deref()).await;
    drop(base);
    let pr = match inserted {
        Ok(pr) => pr,
        Err(error) => {
            // The database may have committed the row and lost the answer. Then
            // the ref is all that keeps its head.
            if insert_was_refused(&error) {
                head.discard().await;
            } else {
                head.leave();
            }
            return Err(error);
        }
    };
    if let Some(run_id) = agent_run {
        if let Err(refused) = link_to_agent_run(db, run_id, &pr).await {
            if refused.row_is_gone {
                head.discard().await;
            } else {
                head.leave();
            }
            return Err(refused.error);
        }
    }
    head.settle(pr.id).await;
    if let Err(error) = rg_db::ops::pr_event_ops::record(
        db,
        pr.repo_id,
        pr.id,
        Some(author_id),
        "pull_request_opened",
        pr.body.clone(),
        serde_json::json!({
            "title": pr.title,
            "head_sha": pr.head_sha,
            "head_branch": pr.head_branch,
            "base_branch": pr.base_branch,
            "draft": pr.is_draft
        }),
    )
    .await
    {
        tracing::error!(
            repo_id = pr.repo_id,
            pr_id = pr.id,
            actor_id = author_id,
            event_type = "pull_request_opened",
            error = %format!("{error:#}"),
            "pull request was created, but its timeline event could not be recorded"
        );
    }

    // Trigger pull_request.opened webhook
    let payload = serde_json::json!({
        "id": pr.id,
        "repo_id": pr.repo_id,
        "number": pr.number,
        "title": pr.title,
        "state": pr.state,
        "head_branch": pr.head_branch,
        "base_branch": pr.base_branch,
        "head_repo_id": pr.head_repo_id,
        "author_id": pr.author_id,
    });
    if let Err(e) =
        crate::webhook::service::trigger_pr_opened(&pools, repo_id, Some(author_id), &payload).await
    {
        tracing::warn!(error = %format!("{e:#}"), "failed to trigger PR opened webhook");
    }

    announce_pr_to_watchers(
        &pools,
        delivery_tracker,
        repo_id,
        Some(Actor::Present(author_id)),
        pr.number,
        &pr.title,
        "opened",
    );
    // The author follows their pull request; whoever its text mentions is told.
    crate::notification::thread::spawn(
        &pools,
        crate::notification::thread::ThreadEvent::new(
            pr_subject(&pr),
            Some(author_id),
            "opened this pull request",
        )
        .mentions_in(format!(
            "{}\n{}",
            pr.title,
            pr.body.as_deref().unwrap_or_default()
        ))
        .actor_subscribes("author"),
    );

    Ok(pr)
}

/// The pull request as a notification subject.
pub(crate) fn pr_subject(pr: &PullRequest) -> crate::notification::thread::Subject {
    crate::notification::thread::Subject {
        kind: crate::notification::thread::SubjectKind::PullRequest,
        id: pr.id,
        number: pr.number,
        repo_id: pr.repo_id,
        title: pr.title.clone(),
    }
}

/// Insert one pull request under a freshly allocated repository-local number.
///
/// [`pull_request_ops::next_number`] answers `MAX(number) + 1` in a statement of
/// its own, so two creates in the same repository can read the same answer and
/// the UNIQUE index on `(repo_id, number)` refuses the second insert. That
/// collision is a race this server opened between its own read and its own
/// write, not a malformed request: the loser re-reads the maximum and takes the
/// next free number instead of handing a correct caller a 500 to retry by hand.
///
/// Only a backend-confirmed UNIQUE violation (plus the backend's own
/// retryable-transaction outcomes) is retried. A foreign key, a check
/// constraint or a dead connection stays an error — otherwise the loop would
/// spin on a failure that re-reading cannot fix.
///
/// The two retryable outcomes are not retried the same way. A UNIQUE violation
/// means someone committed and `MAX(number) + 1` has moved, so the next attempt
/// starts immediately; a busy backend means nothing has moved yet, and
/// [`crate::db_retry`] makes that attempt wait — without which concurrent
/// creates on SQLite spend the whole attempt budget busy-spinning on a lock
/// that is still held and answer correct callers with a 5xx (card_f0fd0aaa87b5).
///
/// # Why the budget is a deadline and not an attempt count
///
/// Same reason as the issue allocator it mirrors, and the same measurement: on
/// SQLite a read-then-write transaction is refused instantly, so thirty-two
/// attempts were about a third of a second however long the writer ahead
/// actually needed — and the writer ahead is often the code-index refresh
/// holding the database-wide writer lock for a whole repository snapshot
/// (card_d5612b049af6). The deadline is
/// [`rg_db::contention::ContentionBudget::for_request_write`], sized against a
/// holder's runtime rather than against a number of tries, and short enough
/// that the request behind this create has not been abandoned.
///
/// `model.number` is set here; whatever the caller left in it is overwritten.
///
/// This is also where a pull request is *counted* ([`count_opened`]), for the
/// same reason the issue allocator counts issues. The import, which writes a
/// pull request under the number it already has, counts it by the same function.
///
/// A pull request that arrives already merged is counted as merged as well.
/// [`merge_pr`] records the merges *it* performs, and it is never reached by an
/// import: the imported row is written with `state = "merged"` in one insert,
/// so without this the merged half of somebody's migrated history is invisible
/// to `plombir_git_prs_merged_total` while the opened half is not. A PR created
/// through `create_pr` is always born open, so the two producers cannot both
/// count the same merge.
#[cfg(test)]
pub(crate) async fn insert_with_repo_number(
    db: &DatabaseConnection,
    repo_id: i64,
    model: pull_request::ActiveModel,
) -> Result<PullRequest> {
    let author_id = model.author_id.try_as_ref().copied().unwrap_or_default();
    insert_with_repo_number_with_labels(db, repo_id, author_id, model, None).await
}

async fn insert_with_repo_number_with_labels(
    db: &DatabaseConnection,
    repo_id: i64,
    actor_id: i64,
    model: pull_request::ActiveModel,
    label_names: Option<&[String]>,
) -> Result<PullRequest> {
    let pr = insert_with_repo_number_gated(db, repo_id, actor_id, model, label_names, |_| {
        std::future::ready(())
    })
    .await?;
    count_opened(&pr);
    Ok(pr)
}

/// Insert one pull request under exactly `number` — the number it had on the
/// platform it is imported from, so `#45` in a commit message or another
/// issue still means the pull request it meant there.
///
/// A number someone already holds is final, not a race to re-read past: the
/// insert fails with the UNIQUE violation ([`rg_db::is_unique_violation_anyhow`]
/// tells it apart) instead of taking another number. Renumbering it quietly is
/// exactly what sends every reference to the wrong object.
///
/// One statement of the transaction the import writes the whole pull request
/// in. The import retries that as a whole, and calls [`count_opened`] once it
/// is committed.
pub(crate) async fn insert_with_source_number(
    db: &impl ConnectionTrait,
    number: i64,
    mut model: pull_request::ActiveModel,
) -> Result<PullRequest> {
    use sea_orm::ActiveModelTrait as _;

    model.number = Set(number);
    model.insert(db).await.map_err(|error| {
        let taken = rg_db::is_unique_violation(&error);
        let error = anyhow::Error::new(error).context("db: create PR");
        if taken {
            error.context(format!(
                "pull request #{number} already exists in this repository"
            ))
        } else {
            error
        }
    })
}

/// Count a pull request that was just created.
pub(crate) fn count_opened(pr: &PullRequest) {
    crate::metrics_hook::record_pr_opened();
    if pr.state == "merged" {
        crate::metrics_hook::record_pr_merged();
    }
}

/// The bounded allocate-then-insert loop behind [`insert_with_repo_number`].
///
/// `after_allocate` is a private test seam, called with the attempt number once
/// the number has been read but before it is written: production supplies a
/// ready future, while the regression test can hold two creates on the same
/// read without depending on scheduler timing.
async fn insert_with_repo_number_gated<F, Fut>(
    db: &DatabaseConnection,
    repo_id: i64,
    actor_id: i64,
    model: pull_request::ActiveModel,
    label_names: Option<&[String]>,
    after_allocate: F,
) -> Result<PullRequest>
where
    F: Fn(usize) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let mut budget = rg_db::contention::ContentionBudget::for_request_write();

    loop {
        let attempt = budget.begin_attempt();

        // The read is classified with the write: a backend that refuses the
        // lookup because someone else is mid-write has said "ask again", not
        // "this create is impossible".
        let milestone = model.milestone_id.try_as_ref().copied().flatten();
        let numbered = if milestone.is_some() || label_names.is_some() {
            insert_with_milestone_and_labels(
                db,
                repo_id,
                actor_id,
                milestone,
                label_names,
                model.clone(),
                || after_allocate(attempt),
            )
            .await
        } else {
            insert_with_next_number(db, repo_id, model.clone(), || after_allocate(attempt)).await
        };

        match numbered {
            Ok(pr) => return Ok(pr),
            Err(error) => {
                if error.downcast_ref::<RepoOrgChanged>().is_some() && budget.may_retry() {
                    continue;
                }
                let retry = crate::db_retry::classify_anyhow(&error);
                if retry.is_worthwhile() && budget.may_retry() {
                    retry.wait(attempt).await;
                    continue;
                }
                if retry.is_worthwhile() {
                    return Err(error).context(budget.exhausted("allocate a PR number"));
                }
                return Err(error);
            }
        }
    }
}

/// One attempt of [`insert_with_repo_number_gated`]: read the next number, and
/// write the row under it.
async fn insert_with_next_number<Fut>(
    db: &impl ConnectionTrait,
    repo_id: i64,
    mut model: pull_request::ActiveModel,
    after_allocate: impl FnOnce() -> Fut,
) -> Result<PullRequest>
where
    Fut: std::future::Future<Output = ()>,
{
    let number = pull_request_ops::next_number(db, repo_id).await?;
    after_allocate().await;
    model.number = Set(number);
    pull_request_ops::create(db, model).await
}

/// The same attempt for a pull request created with a milestone and/or labels:
/// locking the repository and re-checking write access, holding the milestone,
/// inserting the row, locking label rows in ascending `id` order, and writing
/// `pr_labels` commit together or roll back together.
async fn insert_with_milestone_and_labels<Fut>(
    db: &DatabaseConnection,
    repo_id: i64,
    actor_id: i64,
    milestone: Option<i64>,
    label_names: Option<&[String]>,
    model: pull_request::ActiveModel,
    after_allocate: impl FnOnce() -> Fut,
) -> Result<PullRequest>
where
    Fut: std::future::Future<Output = ()>,
{
    let org_id = rg_db::ops::administration_ops::organization_of(db, repo_id).await?;
    let write_reason = if milestone.is_some() {
        "write access to the base repository is required to set a milestone"
    } else {
        "write access to the base repository is required to set labels"
    };
    let txn = db
        .begin()
        .await
        .context("db: begin pull request create transaction")?;
    let written = async {
        lock_repo_and_require_write(&txn, repo_id, org_id, actor_id, write_reason).await?;
        hold_milestone(&txn, milestone).await?;
        let pr = insert_with_next_number(&txn, repo_id, model, after_allocate).await?;
        if let Some(names) = label_names {
            let label_ids =
                crate::label::service::resolve_and_lock_label_ids_not_found(&txn, repo_id, names)
                    .await?;
            pr_label_ops::set_labels(&txn, pr.id, label_ids).await?;
        }
        Ok(pr)
    }
    .await;
    end_transaction(txn, written, "pull request create").await
}

/// Commit `txn` when what was done in it succeeded, and roll it back when not.
async fn end_transaction<T>(txn: DatabaseTransaction, done: Result<T>, what: &str) -> Result<T> {
    match done {
        Ok(value) => {
            txn.commit()
                .await
                .with_context(|| format!("db: commit {what} transaction"))?;
            Ok(value)
        }
        Err(error) => {
            if let Err(rollback_error) = txn.rollback().await {
                return Err(error).context(format!(
                    "{what} failed and its transaction could not be rolled back: {rollback_error}"
                ));
            }
            Err(error)
        }
    }
}

/// Record that agent run `run_id` opened `pr`, or take `pr` back.
///
/// Fail-closed: a pull request of an agent that the run does not name would
/// pass the CI gate as anyone's. Take back a refused pull request before
/// its pipeline or webhook sees it. An undecided link keeps the row and its head.
async fn link_to_agent_run(
    db: &DatabaseConnection,
    run_id: i64,
    pr: &PullRequest,
) -> std::result::Result<(), UnlinkedPullRequest> {
    let recorded = rg_db::ops::agent_run_ops::record_opened_pull_request(db, run_id, pr.id).await;
    finish_link(db, run_id, pr, recorded).await
}

async fn finish_link(
    db: &DatabaseConnection,
    run_id: i64,
    pr: &PullRequest,
    recorded: Result<bool>,
) -> std::result::Result<(), UnlinkedPullRequest> {
    let error = match recorded {
        Ok(true) => return Ok(()),
        Ok(false) => crate::error::conflict(
            "this agent run already has its pull request, or has ended with a question",
        ),
        Err(error) if error.is::<rg_db::CommitOutcomeUnknown>() => {
            // A broken connection says nothing about the link. Wait for the
            // writer before deciding whether it is safe to remove this PR.
            match rg_db::read_decided::<rg_db::entities::agent_run::Entity>(db, run_id).await {
                Ok(Some(run)) if run.result_pull_request_id == Some(pr.id) => return Ok(()),
                Ok(_) => error.context("the agent run did not record its pull request"),
                Err(check) => {
                    return Err(UnlinkedPullRequest {
                        error: check.context("could not decide the agent run link"),
                        row_is_gone: false,
                    })
                }
            }
        }
        Err(error) => error.context("record the pull request an agent run opened"),
    };
    use rg_db::ops::pull_request_ops::PrDeletion;

    let deleted = pull_request_ops::delete_with_dependents(db, None, pr.repo_id, pr.id).await;
    if let Err(error) = &deleted {
        tracing::error!(
            pr_id = pr.id,
            run_id,
            error = %format!("{error:#}"),
            "an agent run's pull request could not be linked to its run nor deleted; \
             its CI is not held for a person — delete it"
        );
    }
    Err(UnlinkedPullRequest {
        error,
        row_is_gone: matches!(deleted, Ok(PrDeletion::Deleted { .. } | PrDeletion::Gone)),
    })
}

/// A pull request that could not be linked to the agent run that opened it.
struct UnlinkedPullRequest {
    error: anyhow::Error,
    /// `false` when taking the row back failed as well: it may be there still.
    row_is_gone: bool,
}

/// Whether a failed insert certainly left no row: a constraint refused it, or
/// write access / milestone / label check refused it inside the transaction
/// before commit. Any other failure may be of the answer, or of the read that
/// follows an insert on a backend without `RETURNING`.
fn insert_was_refused(error: &anyhow::Error) -> bool {
    if error.downcast_ref::<NotFound>().is_some()
        || error.downcast_ref::<crate::error::Forbidden>().is_some()
    {
        return true;
    }
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<sea_orm::DbErr>())
        .any(|error| error.sql_err().is_some())
}

/// Resolve a head reference in `owner:branch` format to (head_branch, head_repo_id).
///
/// Returns `(branch_name, Some(head_repo_id))` when the prefix names a different
/// repository — a fork PR — and `(branch_name, None)` when it names the target
/// repository itself, which is a plain same-repo PR written the long way.
///
/// The prefix is a **namespace**, and the only thing that knows how to read one
/// is [`crate::repo::service::find_repo_by_owner_name`]. Resolving it through
/// `users` instead had both failure modes of that shortcut at once
/// (card_2e84eeed4ff4): an organization is not a row in `users`, so `acme:feature`
/// could never be a head ref at all; and an organization's repositories carry
/// `owner_id = org.owner_id`, so comparing that column against the target's
/// treated a user's personal repository and their organization's repository of
/// the same name as one namespace. Identity is compared between *repositories*
/// here, which is the thing the answer is about.
pub async fn resolve_head_ref(
    db: &DatabaseConnection,
    target_repo_id: i64,
    head_ref: &str,
) -> Result<(String, Option<i64>)> {
    let Some((head_owner, head_branch)) = head_ref.split_once(':') else {
        // Simple branch name — same-repo PR.
        return Ok((head_ref.to_string(), None));
    };
    let head_branch = head_branch.to_string();

    let target_repo = repo_entity::Entity::find_by_id(target_repo_id)
        .one(db)
        .await?
        .context("target repository not found")?;

    // The head ref is client input, so a namespace that holds no such repository
    // is the caller's mistake — `InvalidRequest` keeps it a 400, while a failed
    // lookup behind it stays a 5xx. The two cases the caller could tell apart —
    // no such namespace, or a namespace without this repository — read the same
    // on purpose: neither gives them a next step the other does not.
    let head_repo =
        crate::repo::service::find_repo_by_owner_name(db, head_owner, &target_repo.name)
            .await?
            .ok_or_else(|| {
                crate::error::invalid_request(format!(
                    "no repository '{}/{}' found for head owner",
                    head_owner, target_repo.name
                ))
            })?;

    // The target repository named through its own namespace prefix.
    if head_repo.id == target_repo_id {
        return Ok((head_branch, None));
    }

    if head_repo.origin_repo_id != Some(target_repo_id) {
        return Err(crate::error::invalid_request(format!(
            "'{}/{}' is not a fork of the target repository",
            head_owner, target_repo.name
        )));
    }

    Ok((head_branch, Some(head_repo.id)))
}

/// The namespace of a repository, taking the row instead of its two id columns.
///
/// One rule, one implementation: this used to be its own copy of the org-then-user
/// lookup, next to an identical private copy in `repo::service` that the create
/// and delete paths use to build the on-disk directory. Two copies of "what is
/// this repository called" is how the disk and the API start disagreeing.
pub(super) async fn repository_namespace(
    db: &DatabaseConnection,
    repository: &repo_entity::Model,
) -> Result<String> {
    crate::repo::service::repository_namespace_name(db, repository.owner_id, repository.org_id)
        .await
}

/// Whose doing a change of a pull request is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Actor {
    /// Somebody who sees what comes of it, and is not told of it as well.
    Present(i64),
    /// Somebody who asked for it earlier, with auto-merge or the merge queue,
    /// and has yet to hear that it happened.
    Away(i64),
}

impl Actor {
    fn id(self) -> i64 {
        match self {
            Self::Present(id) | Self::Away(id) => id,
        }
    }
}

/// An account that is only named by its id is the one that is here.
impl From<i64> for Actor {
    fn from(id: i64) -> Self {
        Self::Present(id)
    }
}

/// Notify watchers of a PR event (`opened` / `closed` / `reopened` / `merged`).
///
/// `actor_name` is the account that caused the transition, and is `None` when
/// nobody can be named: the account is gone, or the server finished a merge
/// that was interrupted. The body then states the action without an actor
/// instead of rendering a leading blank, and no recipient is excluded from the
/// fan-out. `tell_actor` leaves the one who is named among the recipients.
#[allow(clippy::too_many_arguments)]
async fn notify_watchers_pr(
    db: &impl crate::db::DbPools,
    repo_id: i64,
    actor_name: Option<&str>,
    tell_actor: bool,
    pr_number: i64,
    pr_title: &str,
    action: &str,
) -> Result<()> {
    // As it is called now: this runs after whoever asked for the change was answered.
    let Some((_, repo_name)) =
        crate::repo::service::current_address(db.owned().read(), repo_id).await?
    else {
        return Ok(());
    };
    let body = match actor_name {
        Some(actor) => format!("{} {}: {}", actor, action, pr_title),
        None => format!("PR #{} {}: {}", pr_number, action, pr_title),
    };
    crate::notification::notify_watchers(
        db,
        &crate::notification::WatchEvent {
            repo_id,
            author_name: actor_name
                .filter(|_| !tell_actor)
                .unwrap_or_default()
                .to_string(),
            title: format!("PR #{} {} in {}", pr_number, action, repo_name),
            notification_type: "pull_request".to_string(),
            body: Some(body),
        },
    )
    .await
}

/// Resolve a username for the watch fan-out, or `None` when the account is
/// gone. A failed lookup is logged by the shared notification policy before it
/// degrades to an actor-less event.
async fn watch_actor_name(db: &DatabaseConnection, repo_id: i64, actor_id: i64) -> Option<String> {
    crate::notification::best_effort_user_by_id(db, actor_id, repo_id, "pull_request", "actor")
        .await
        .map(|user| user.username)
}

/// Fan a PR transition out to the repository's watchers, logging rather than
/// propagating a failure: the transition itself has already been committed.
///
/// Detached, never awaited. The walk costs a read check and an insert per
/// subscriber, and all three transitions that reach here — open, close/reopen,
/// merge — are answered to a waiting HTTP client, so awaiting it priced opening
/// a pull request on a popular repository at `O(watchers)` round-trips of
/// latency (card_3b4275a366ab). The actor lookup goes inside the task for the
/// same reason.
///
/// `tracker` is the caller's, when it has one: an HTTP handler passes its
/// `AppState`'s, so a test can drain exactly the work its own request produced.
/// `None` falls back to the process-global delivery tracker — the same one
/// `rg_http::run` closes on shutdown — for callers that are already off a
/// request path (the merge queue, auto-merge).
#[allow(clippy::too_many_arguments)]
fn announce_pr_to_watchers(
    db: &impl crate::db::DbPools,
    tracker: Option<&crate::task_tracker::TaskTracker>,
    repo_id: i64,
    actor: Option<Actor>,
    pr_number: i64,
    pr_title: &str,
    action: &str,
) {
    let tracker = tracker.unwrap_or_else(|| crate::task_tracker::delivery_tracker());
    let db = db.owned();
    let pr_title = pr_title.to_string();
    let action = action.to_string();
    tracker.spawn(async move {
        let actor_name = match actor {
            Some(actor) => watch_actor_name(db.read(), repo_id, actor.id()).await,
            None => None,
        };
        let announced = notify_watchers_pr(
            &db,
            repo_id,
            actor_name.as_deref(),
            matches!(actor, Some(Actor::Away(_))),
            pr_number,
            &pr_title,
            &action,
        );
        if let Err(e) = announced.await {
            tracing::warn!(error = %format!("{e:#}"), action, "failed to notify watchers about PR");
        }
    });
}

/// Paginated list of PRs. Returns (prs, total).
///
/// The unbounded `list_prs` that used to sit here is gone for the reason given
/// on `issue::service::list_issues_paginated`: it selected every pull request
/// of the repository, and its only caller was a listing with a documented
/// maximum (card_c386beea2fe0).
pub async fn list_prs_paginated(
    db: &DatabaseConnection,
    repo_id: i64,
    state: Option<&str>,
    milestone_id: Option<i64>,
    offset: u64,
    limit: u64,
) -> Result<(Vec<PullRequest>, i64)> {
    pull_request_ops::list_by_repo_paginated(db, repo_id, state, milestone_id, offset, limit).await
}

/// Paginated list of pull requests filtered by labels (AND across all names),
/// matching [`crate::issue::service::list_issues_filtered_by_labels`].
pub async fn list_prs_filtered_by_labels(
    db: &DatabaseConnection,
    repo_id: i64,
    state: Option<&str>,
    milestone_id: Option<i64>,
    label_names: &[String],
    offset: u64,
    limit: u64,
) -> Result<(Vec<PullRequest>, i64)> {
    let required_label_ids =
        crate::label::service::resolve_label_ids(db, repo_id, label_names).await?;

    if required_label_ids.is_empty() {
        return Ok((Vec::new(), 0));
    }

    let (matching_pr_ids, total) = pr_label_ops::find_prs_with_all_labels(
        db,
        repo_id,
        &required_label_ids,
        state,
        milestone_id,
        offset,
        limit,
    )
    .await?;

    if matching_pr_ids.is_empty() {
        return Ok((Vec::new(), total));
    }

    let mut by_id: HashMap<i64, PullRequest> = pull_request_ops::find_by_ids(db, &matching_pr_ids)
        .await?
        .into_iter()
        .map(|pr| (pr.id, pr))
        .collect();
    let ordered = matching_pr_ids
        .into_iter()
        .filter_map(|id| by_id.remove(&id))
        .collect();

    Ok((ordered, total))
}

/// Get a single PR.
///
/// One that is not there is reported as [`NotFound`], so a caller can tell it
/// apart from a failed query. Every HTTP handler on this path used to answer
/// `404` to *any* error here, which made a database outage indistinguishable
/// from a deleted PR; see the type's docs.
pub async fn get_pr(db: &DatabaseConnection, repo_id: i64, number: i64) -> Result<PullRequest> {
    pull_request_ops::find_by_repo_and_number(db, repo_id, number)
        .await?
        .ok_or_else(|| NotFound::new("pull request").into())
}

/// Make sure that `branch` of `repo_id` is there for a pull request that is
/// about to be open into it, and keep it there until what comes back is
/// dropped: after the pull request was written, its being open does.
///
/// The other side is a deletion, which looks for open pull requests under the
/// same lock (card_5364c569f431).
async fn hold_base(
    db: &DatabaseConnection,
    repo_root: &std::path::Path,
    repo_id: i64,
    branch: &str,
) -> Result<OperationLock> {
    let repo = repo_entity::Entity::find_by_id(repo_id)
        .one(db)
        .await?
        .context("target repository not found")?;
    let namespace = repository_namespace(db, &repo).await?;
    let path = repo_root.join(format!("{namespace}/{}.git", repo.name));
    let lock = operation_lock::wait(repo_root, Subject::Bases(repo_id)).await?;
    let name = branch.to_owned();
    let there = crate::blocking::run_blocking_git("read the base of a pull request", move || {
        crate::repo::service::try_get_branch_sha(&path, &name)
    })
    .await?;
    if there.is_none() {
        return Err(crate::error::conflict(format!(
            "base branch '{branch}' not found"
        )));
    }
    Ok(lock)
}

/// Outcome of [`update_pr`], recording the exact transitions this request
/// itself performed while holding the pull request row lock.
#[derive(Clone, Debug)]
pub struct PullRequestUpdate {
    pub pull_request: PullRequest,
    /// `true` only when this request itself moved `state` into `"open"`.
    pub reopened: bool,
    /// `true` only when this request itself moved `state` into `"closed"`.
    pub closed: bool,
    /// `Some(true)` if this request converted the PR to draft, `Some(false)` if
    /// this request marked it ready for review.
    pub draft_changed: Option<bool>,
    /// Label IDs newly added by this request (the exact diff used for
    /// `pull_request.labeled`).
    pub added_label_ids: Vec<i64>,
}

struct UpdateTxResult {
    written: bool,
    snapshot: PullRequest,
    reopened: bool,
    closed: bool,
    draft_changed: Option<bool>,
    before_state: String,
    added_label_ids: Vec<i64>,
}

/// Update PR metadata (title, body, state, draft, milestone, labels).
///
/// `milestone_id` is `None` to leave the milestone as it is and `Some(None)` to
/// take the pull request out of it. `labels` is `None` to leave labels alone
/// and `Some(vec![])` to clear all labels. Unknown or foreign label names are
/// refused with `NotFound` (`404`) before modifying the pull request.
///
/// `delivery_tracker` carries the watch fan-out off this call's critical path —
/// see [`announce_pr_to_watchers`] for what `None` means.
#[allow(clippy::too_many_arguments)]
pub async fn update_pr(
    db: &impl crate::db::DbPools,
    repo_root: &std::path::Path,
    repo_id: i64,
    number: i64,
    title: Option<String>,
    body: Option<String>,
    state: Option<String>,
    is_draft: Option<bool>,
    milestone_id: Option<Option<i64>>,
    labels: Option<Vec<String>>,
    actor_id: i64,
    delivery_tracker: Option<&crate::task_tracker::TaskTracker>,
) -> Result<PullRequestUpdate> {
    update_pr_gated(
        db,
        repo_root,
        repo_id,
        number,
        title,
        body,
        state,
        is_draft,
        milestone_id,
        labels,
        actor_id,
        delivery_tracker,
        || std::future::ready(()),
    )
    .await
}

/// Testable boundary of [`update_pr`]: `before_write_tx` runs after all early
/// reads and validations and immediately before entering the write transaction.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn update_pr_gated<F, Fut>(
    db: &impl crate::db::DbPools,
    repo_root: &std::path::Path,
    repo_id: i64,
    number: i64,
    title: Option<String>,
    body: Option<String>,
    state: Option<String>,
    is_draft: Option<bool>,
    milestone_id: Option<Option<i64>>,
    labels: Option<Vec<String>>,
    actor_id: i64,
    delivery_tracker: Option<&crate::task_tracker::TaskTracker>,
    before_write_tx: F,
) -> Result<PullRequestUpdate>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    crate::text_limits::check_optional(
        "title",
        title.as_deref(),
        crate::text_limits::MAX_LINE_CHARS,
    )?;
    crate::text_limits::check_optional(
        "body",
        body.as_deref(),
        crate::text_limits::MAX_BODY_CHARS,
    )?;
    let pools = db.owned();
    let db = pools.read();
    let pr = get_pr(db, repo_id, number).await?;
    if let Some(ref names) = labels {
        crate::label::service::resolve_label_ids_not_found(db, repo_id, names).await?;
    }
    // Only what was asked for: everything else may have changed since.
    let mut changes = pull_request::ActiveModel {
        updated_at: Set(Utc::now()),
        ..Default::default()
    };
    if let Some(title) = title {
        if title.trim().is_empty() {
            return Err(crate::error::invalid_request("PR title cannot be empty"));
        }
        changes.title = Set(title);
    }
    if let Some(body) = body {
        changes.body = Set(Some(body));
    }
    if let Some(milestone_id) = milestone_id {
        changes.milestone_id = Set(milestone_id);
    }
    if let Some(draft) = is_draft {
        // The PR's state, not the request's shape: reopen it and this same
        // call goes through. `Conflict` (409) is what the merge, auto-merge,
        // merge-queue and review gates next door already answer to the very
        // same predicate; a 400 told the client to stop retrying a request
        // that was never wrong.
        if pr.state != "open" || pr.was_merged() {
            return Err(crate::error::conflict(format!(
                "only an open pull request can change draft status (current: {})",
                if pr.was_merged() {
                    "merged"
                } else {
                    pr.state.as_str()
                }
            )));
        }
        changes.is_draft = Set(draft);
    }
    match state.as_deref() {
        None => {}
        Some("open" | "closed") if pr.was_merged() => {
            return Err(crate::error::conflict(
                "this pull request was merged; it can be neither opened nor closed any more",
            ));
        }
        Some("open") => changes.state = Set("open".to_string()),
        Some("closed") => {
            changes.state = Set("closed".to_string());
            changes.auto_merge_enabled = Set(false);
        }
        // Not by hand: a merged pull request names the commit it became.
        Some(other) => {
            return Err(crate::error::invalid_request(format!(
                "invalid PR state: {other}"
            )));
        }
    }
    if state.is_some() {
        // A merge that nobody can tell the end of closes nothing any more.
        changes.closing_issues = Set(None);
    }
    // Closed, it kept nobody from deleting the branch it goes into.
    let base = if pr.state == "closed" && state.as_deref() == Some("open") {
        Some(hold_base(db, repo_root, pr.repo_id, &pr.base_branch).await?)
    } else {
        None
    };

    before_write_tx().await;

    // What is allowed was judged by the state read above, so it is written only
    // while that is still the state. Lock the PR row first so `reopened`,
    // `closed`, and `draft_changed` reflect the exact transition made by this
    // request rather than a stale pre-read snapshot.
    let judged_by = (state.is_some() || is_draft.is_some()).then_some(pr.state.as_str());
    let needs_write_check = milestone_id.is_some() || labels.is_some();
    let write_reason = if milestone_id.is_some() {
        "write access to the base repository is required to set a milestone"
    } else {
        "write access to the base repository is required to set labels"
    };
    let milestone_to_hold = milestone_id.flatten();
    let state_ref = state.as_deref();
    let label_names = labels.clone();
    let write_db = pools.write();

    let tx_outcome = {
        let mut org_retries = 0u8;
        loop {
            let result =
                rg_db::contention::retry_transaction("update pull request metadata", || {
                    let changes = changes.clone();
                    let label_names = label_names.clone();
                    async move {
                        let org_id = if needs_write_check {
                            rg_db::ops::administration_ops::organization_of(db, repo_id).await?
                        } else {
                            None
                        };
                        let txn = write_db.begin().await.context("db: begin transaction")?;
                        let written = async {
                            // Lock order: organization → repository → grant →
                            // milestone → pull request → labels (asc id) → pr_labels.
                            if needs_write_check {
                                lock_repo_and_require_write(
                                    &txn,
                                    repo_id,
                                    org_id,
                                    actor_id,
                                    write_reason,
                                )
                                .await?;
                            }
                            hold_milestone(&txn, milestone_to_hold).await?;
                            let Some(current) =
                                pull_request_ops::lock_by_id_for_update(&txn, pr.id).await?
                            else {
                                return Err(NotFound::new("pull request").into());
                            };
                            if judged_by.is_some_and(|expected| current.state != expected) {
                                let before_state = current.state.clone();
                                return Ok(UpdateTxResult {
                                    written: false,
                                    snapshot: current,
                                    reopened: false,
                                    closed: false,
                                    draft_changed: None,
                                    before_state,
                                    added_label_ids: Vec::new(),
                                });
                            }
                            let mut changes = changes;
                            if state_ref == Some("closed") && current.closed_at.is_none() {
                                changes.closed_at = Set(Some(Utc::now()));
                            }
                            let before_state = current.state.clone();
                            let before_is_draft = current.is_draft;
                            let changed =
                                pull_request_ops::change(&txn, pr.id, judged_by, changes).await?;
                            if !changed {
                                return Ok(UpdateTxResult {
                                    written: false,
                                    snapshot: current,
                                    reopened: false,
                                    closed: false,
                                    draft_changed: None,
                                    before_state,
                                    added_label_ids: Vec::new(),
                                });
                            }
                            let reopened = state_ref == Some("open") && before_state != "open";
                            let closed = state_ref == Some("closed") && before_state != "closed";
                            let draft_changed = is_draft.filter(|&d| d != before_is_draft);

                            let mut added = Vec::new();
                            if let Some(names) = label_names {
                                // Lock label rows in ascending id order before touching
                                // `pr_labels` (aligned with `label::service::delete_label`).
                                let next_ids =
                                    crate::label::service::resolve_and_lock_label_ids_not_found(
                                        &txn, repo_id, &names,
                                    )
                                    .await?;
                                // Current read after holding the PR row lock: avoids stale
                                // InnoDB REPEATABLE READ snapshots from earlier reads.
                                let prior =
                                    pr_label_ops::get_label_ids_for_update(&txn, pr.id).await?;
                                added = next_ids
                                    .iter()
                                    .copied()
                                    .filter(|id| !prior.contains(id))
                                    .collect();
                                pr_label_ops::set_labels(&txn, pr.id, next_ids).await?;
                            }
                            // Capture the exact committed PR row inside `txn`
                            // using a locking read (the row lock is already
                            // held): under MySQL/MariaDB REPEATABLE READ, a
                            // plain SELECT after `can_write_repo_in` returns
                            // the pre-lock snapshot whenever `change` wrote
                            // identical column values (e.g. labels-only edit
                            // in the same second as a concurrent title update).
                            let snapshot = pull_request_ops::lock_by_id_for_update(&txn, pr.id)
                                .await?
                                .ok_or_else(|| NotFound::new("pull request"))?;
                            Ok(UpdateTxResult {
                                written: true,
                                snapshot,
                                reopened,
                                closed,
                                draft_changed,
                                before_state,
                                added_label_ids: added,
                            })
                        }
                        .await;
                        end_transaction(txn, written, "pull request update").await
                    }
                })
                .await;
            match result {
                Ok(outcome) => break outcome,
                Err(error)
                    if error.downcast_ref::<RepoOrgChanged>().is_some() && org_retries < 2 =>
                {
                    org_retries += 1;
                    continue;
                }
                Err(error) => return Err(error),
            }
        }
    };
    drop(base);
    #[cfg(test)]
    pr_labels_round1_tests::run_after_update_commit_hook().await;
    let mut updated = tx_outcome.snapshot;
    if !tx_outcome.written {
        return Err(crate::error::conflict(format!(
            "the pull request became `{}` while it was being changed; look at it and try again",
            updated.state
        )));
    }
    if tx_outcome.reopened {
        match super::held_commits::follow_opened(db, repo_root, updated.id).await {
            // Pull request was closed/deleted, or its head source/branch is
            // unavailable: keep the snapshot committed by this request.
            Ok(super::held_commits::FollowOpened::Unavailable) => {}
            // Already open at its verified readable branch tip (e.g. a delayed
            // push hook advanced it right after reopen committed). Adopt only
            // the verified head SHA so `reopened` CI runs against it while
            // keeping this request's committed metadata intact and without
            // emitting a duplicate `synchronize` webhook.
            Ok(super::held_commits::FollowOpened::AlreadyAtTip { head_sha }) => {
                updated.head_sha = Some(head_sha);
            }
            Ok(super::held_commits::FollowOpened::Moved(moved)) => {
                // Adopt only the head movement (and any co-committed auto-merge
                // disarmament) performed by `follow_opened`, keeping this
                // request's committed title/body/metadata intact without
                // re-reading the PR row after COMMIT.
                updated.head_sha = moved.head_sha;
                updated.updated_at = moved.updated_at;
                if moved.auto_merge_disarmed {
                    updated.auto_merge_enabled = false;
                    updated.auto_merge_strategy = None;
                    updated.auto_merge_enabled_by_id = None;
                    updated.auto_merge_enabled_at = None;
                }
                if let Some(head) = updated.head_sha.as_deref() {
                    if let Err(error) = crate::webhook::service::trigger_pr_synchronize(
                        &pools,
                        &updated,
                        head,
                        Some(actor_id),
                    )
                    .await
                    {
                        tracing::warn!(error = %format!("{error:#}"), "failed to trigger PR synchronize webhook");
                    }
                }
            }
            // It is open, and the daily pass looks for heads that lag behind.
            Err(error) => tracing::error!(
                pr_id = pr.id,
                error = %format!("{error:#}"),
                "a pull request was opened again, but could not be brought to the tip of its branch"
            ),
        }
    }
    if let Some(is_draft) = tx_outcome.draft_changed {
        let event_type = if is_draft {
            "pull_request_converted_to_draft"
        } else {
            "pull_request_marked_ready"
        };
        if let Err(error) = rg_db::ops::pr_event_ops::record(
            db,
            updated.repo_id,
            updated.id,
            Some(actor_id),
            event_type,
            None,
            serde_json::json!({}),
        )
        .await
        {
            tracing::error!(
                repo_id = updated.repo_id,
                pr_id = updated.id,
                actor_id,
                event_type,
                error = %format!("{error:#}"),
                "pull request draft state changed, but its timeline event could not be recorded"
            );
        }
    }
    if tx_outcome.closed || tx_outcome.reopened {
        let closed = tx_outcome.closed;
        let new_state = if closed { "closed" } else { "open" };
        // Everything from here on tells of a transition that is persisted: a
        // failed write must not announce a close, nor cancel its CI.
        if closed {
            let payload = serde_json::json!({
                "id": updated.id,
                "repo_id": updated.repo_id,
                "number": updated.number,
                "title": updated.title,
                "state": new_state,
            });
            if let Err(e) = crate::webhook::service::trigger_pr_closed(
                &pools,
                updated.repo_id,
                Some(actor_id),
                &payload,
            )
            .await
            {
                tracing::warn!(error = %format!("{e:#}"), "failed to trigger PR closed webhook");
            }
        }
        let event_type = if closed {
            "pull_request_closed"
        } else {
            "pull_request_reopened"
        };
        if let Err(error) = rg_db::ops::pr_event_ops::record(
            db,
            updated.repo_id,
            updated.id,
            Some(actor_id),
            event_type,
            None,
            serde_json::json!({"from": tx_outcome.before_state, "to": new_state}),
        )
        .await
        {
            tracing::error!(
                repo_id = updated.repo_id,
                pr_id = updated.id,
                actor_id,
                event_type,
                error = %format!("{error:#}"),
                "pull request state changed, but its timeline event could not be recorded"
            );
        }
        announce_pr_to_watchers(
            &pools,
            delivery_tracker,
            updated.repo_id,
            Some(Actor::Present(actor_id)),
            updated.number,
            &updated.title,
            if closed { "closed" } else { "reopened" },
        );
        if closed {
            super::ci::cancel_pull_request_ci(db, &updated, "pull request left `open`").await;
        }
    }
    if !tx_outcome.added_label_ids.is_empty() {
        let payload = serde_json::json!({
            "event": "pull_request.labeled",
            "pull_request": {
                "id": updated.id,
                "number": updated.number,
                "title": updated.title,
            },
            "label_ids": tx_outcome.added_label_ids,
        });
        if let Err(error) = crate::webhook::service::trigger_event(
            &pools,
            updated.repo_id,
            "pull_request.labeled",
            Some(actor_id),
            &payload,
        )
        .await
        {
            tracing::warn!(
                pr_id = updated.id,
                error = %format!("{error:#}"),
                "failed to trigger pull_request.labeled webhook"
            );
        }
    }
    Ok(PullRequestUpdate {
        pull_request: updated,
        reopened: tx_outcome.reopened,
        closed: tx_outcome.closed,
        draft_changed: tx_outcome.draft_changed,
        added_label_ids: tx_outcome.added_label_ids,
    })
}

// ── Diff ────────────────────────────────────────────────────────────────

/// Diff result for a PR.
#[derive(Clone, Debug, serde::Serialize)]
pub struct PrDiff {
    pub base_branch: String,
    pub head_branch: String,
    /// The commit the changes are read against: where the head left the base.
    pub base_sha: String,
    /// The commit the changes are read from: what a reader of this diff has
    /// seen, and names when approving or merging ([`check_seen_head`]).
    pub head_sha: String,
    /// The first files by path; see [`DiffCompleteness::files_complete`].
    pub files_changed: Vec<FileDiff>,
    pub stats: DiffStats,
    #[serde(flatten)]
    pub completeness: DiffCompleteness,
    /// The source no longer permits publication; this is only a held snapshot.
    pub head_source_unavailable: bool,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct FileDiff {
    pub path: String,
    pub status: String, // added / modified / deleted / renamed
    /// Both are zero for a binary file, and for one that was too large to be read.
    pub additions: i64,
    pub deletions: i64,
    pub patch: Option<String>,
    /// Why there is no `patch` and there are no `lines`, if they were left out.
    pub patch_omitted: Option<DiffTruncation>,
    pub lines: Vec<DiffLine>,
}

#[derive(Clone, Debug, serde::Serialize, PartialEq, Eq)]
pub struct DiffLine {
    /// meta / context / addition / deletion
    pub kind: String,
    pub content: String,
    pub old_line: Option<i64>,
    pub new_line: Option<i64>,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct DiffStats {
    /// Lines of the listed files that were read.
    pub total_additions: i64,
    pub total_deletions: i64,
    /// All of them, listed or not.
    pub files_changed: i64,
    /// `files_changed` counts only those the server looked at: there are more, and
    /// the listed ones are not the first.
    pub at_least: bool,
    /// The `.gitattributes` were too much to be read, so the lines are counted of
    /// files, too, that are marked as binary.
    pub attributes_ignored: bool,
}

// A diff can contain megabytes of patches. Bound both count and total wire
// size. The cache is shared
// by requests in one server process; a restart simply starts cold.
const PR_DIFF_CACHE_BYTES: usize = 64 * 1024 * 1024;
const PR_DIFF_CACHE_ENTRIES: usize = 128;

#[derive(Clone, Hash, PartialEq, Eq)]
struct DiffCacheKey {
    base_repo: PathBuf,
    head_repo: PathBuf,
    base_branch: String,
    head_branch: String,
    base_sha: String,
    head_sha: String,
    reviewed_head_sha: Option<String>,
}

struct BoundedGitReadCache<T> {
    entries: HashMap<DiffCacheKey, (T, usize)>,
    lru: VecDeque<DiffCacheKey>,
    bytes: usize,
}

impl<T> Default for BoundedGitReadCache<T> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            lru: VecDeque::new(),
            bytes: 0,
        }
    }
}

impl<T: Clone + serde::Serialize> BoundedGitReadCache<T> {
    fn get(&mut self, key: &DiffCacheKey) -> Option<T> {
        let diff = self.entries.get(key)?.0.clone();
        self.lru.retain(|old| old != key);
        self.lru.push_back(key.clone());
        Some(diff)
    }

    fn insert(&mut self, key: DiffCacheKey, value: T) {
        let Ok(bytes) = json_len(&value) else {
            return;
        };
        if bytes > PR_DIFF_CACHE_BYTES {
            return;
        }
        if let Some((_, old_bytes)) = self.entries.remove(&key) {
            self.bytes -= old_bytes;
            self.lru.retain(|old| old != &key);
        }
        while self.entries.len() >= PR_DIFF_CACHE_ENTRIES
            || self.bytes + bytes > PR_DIFF_CACHE_BYTES
        {
            let Some(oldest) = self.lru.pop_front() else {
                break;
            };
            if let Some((_, old_bytes)) = self.entries.remove(&oldest) {
                self.bytes -= old_bytes;
            }
        }
        self.bytes += bytes;
        self.lru.push_back(key.clone());
        self.entries.insert(key, (value, bytes));
    }
}

fn pr_diff_cache() -> &'static Mutex<BoundedGitReadCache<PrDiff>> {
    static CACHE: OnceLock<Mutex<BoundedGitReadCache<PrDiff>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(BoundedGitReadCache::default()))
}

/// Compute the diff between base and head branches using `git diff`.
/// Supports cross-repository (fork) PRs.
///
/// Gix tree-diff operations are offloaded to `spawn_blocking` to avoid
/// blocking the tokio async runtime.
pub async fn compute_diff(
    db: &DatabaseConnection,
    repo_root: &std::path::Path,
    repo_id: i64,
    number: i64,
) -> Result<PrDiff> {
    let pr = get_pr(db, repo_id, number).await?;
    let (owner, repo_name) = crate::repo::service::current_address(db, repo_id)
        .await?
        .ok_or_else(|| NotFound::new("repository"))?;
    let base_repo_path = repo_root.join(format!("{owner}/{repo_name}.git"));
    let source = super::fork_source::resolve(db, &pr).await?;
    let frozen = matches!(source, super::fork_source::Source::Unavailable);
    let (head_repo_path, head_namespace, fork) =
        if let super::fork_source::Source::Available(head_repo) = source {
            // `repository_namespace`, not the owner's username: an organization's
            // repository lives on disk under the organization's name while its row
            // carries `owner_id = org.owner_id`, so building the path from that user
            // pointed at a directory that does not exist. `merge_claimed_pr` and
            // `create_pr` already resolved the namespace; this one did not, and it
            // became reachable the moment an organization could be a fork head
            // (card_2e84eeed4ff4) — the diff would have failed where the merge
            // succeeded.
            let head_namespace = repository_namespace(db, &head_repo).await?;
            let head_repo_path = repo_root.join(format!("{head_namespace}/{}.git", head_repo.name));
            (head_repo_path, Some(head_namespace), Some(head_repo))
        } else {
            (base_repo_path.clone(), None, None)
        };

    // The commits of a fork are brought over for the length of the diff, unless
    // the pull request is over and they are here.
    if head_namespace.is_some() && pr.state != "open" {
        let (base, pr) = (base_repo_path.clone(), pr.clone());
        let settled =
            crate::blocking::run_blocking_git("diffing a settled pull request", move || {
                settled_diff(&base, &pr)
            });
        // Whatever is wrong with the repository is told below.
        if let Ok(Some(diff)) = settled.await {
            return Ok(diff);
        }
    }
    let objects = match &head_namespace {
        Some(_) => Some(crate::repo::objects::keep(repo_root, pr.repo_id).await?),
        None => None,
    };
    let fork = match &fork {
        Some(fork) => Some(super::fork_source::open(db, repo_root, fork).await?),
        None => None,
    };
    let fork = fork.map(std::sync::Arc::new);
    let read_from = fork.clone();
    let diff = crate::blocking::change_repository("diffing a pull request", move || {
        if !base_repo_path.exists() {
            bail!("repository path does not exist: {:?}", base_repo_path);
        }
        // Do not even resolve a ref in a withdrawn private source. A legal head
        // may never have been fetched (or may have been collected); absence is
        // a conflict, never permission to fall back to the source's live tip.
        if frozen {
            let (base_sha, head_sha) = recorded_diff_revs(&base_repo_path, &pr)?
                .ok_or_else(super::fork_source::unavailable)?;
            let mut diff = diff_between(&base_repo_path, &pr, &base_sha, &head_sha)?;
            diff.head_source_unavailable = true;
            return Ok((diff, None));
        }
        if let Some(diff) = settled_diff(&base_repo_path, &pr)? {
            return Ok((diff, None));
        }
        // The name of a fork is for the key alone.
        let head_from = fork.as_ref().map_or(&*head_repo_path, |fork| fork.path());
        require_pull_request_branch(&base_repo_path, "base", &pr.base_branch)?;
        require_pull_request_branch(head_from, "head", &pr.head_branch)?;
        // Resolve the current refs even when the review is pinned to an older
        // head SHA. A deleted or rewritten branch must never reuse old output.
        let key = DiffCacheKey {
            base_repo: base_repo_path.clone(),
            head_repo: head_repo_path.clone(),
            base_branch: pr.base_branch.clone(),
            head_branch: pr.head_branch.clone(),
            base_sha: get_ref_sha(&base_repo_path, &pr.base_branch)?,
            head_sha: get_ref_sha(head_from, &pr.head_branch)?,
            reviewed_head_sha: pr.head_sha.clone(),
        };
        if let Some(diff) = pr_diff_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
        {
            return Ok((diff, None));
        }

        let diff = if let Some(head_namespace) = head_namespace {
            let fetch_ref = format!("refs/heads/{}", pr.head_branch);
            let scratch = ScratchRef::new(&base_repo_path);
            let legacy_ref = legacy_fork_ref(&head_namespace, &pr.head_branch);
            let diffed = (|| {
                let git = rg_git::cli_gateway::global_gateway()
                    .as_ref()
                    .map_err(|e| anyhow::anyhow!("{}", e))?;
                run_fork_fetch(git, head_from, &fetch_ref, scratch.name(), &base_repo_path)?
                    .ensure_success()
                    .context("failed to fetch pull request head branch")?;
                compute_cross_repo_diff(&base_repo_path, &pr.base_branch, scratch.name(), &pr)
            })();
            drop(scratch);
            discard_legacy_fork_ref(&base_repo_path, &legacy_ref);
            diffed?
        } else {
            compute_same_repo_diff(&base_repo_path, &pr)?
        };

        // A push during the cold computation must not publish a diff under a
        // key for the earlier tips. It can still serve this one response, as
        // the uncached implementation always could.
        let stands = get_ref_sha(&base_repo_path, &pr.base_branch).ok().as_ref()
            == Some(&key.base_sha)
            && get_ref_sha(head_from, &pr.head_branch).ok().as_ref() == Some(&key.head_sha);
        Ok((diff, stands.then_some(key)))
    });
    let read = match objects {
        Some(objects) => objects.scope(diff).await,
        None => diff.await,
    };
    if let Some(fork) = read_from {
        fork.still_in_place(db, repo_root).await?;
    }
    let (diff, key) = read?;
    if let Some(key) = key {
        pr_diff_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, diff.clone());
    }
    Ok(diff)
}

/// The diff of a pull request that is no longer open.
///
/// It is read from the commits the pull request recorded, not from its branches:
/// deleting the branch is how a pull request ordinarily ends, and after a merge
/// the base's tip already holds the head, so `base...head` measured now is empty
/// (card_95b947a371fc). `None` leaves it to the branches.
fn settled_diff(base_repo_path: &std::path::Path, pr: &PullRequest) -> Result<Option<PrDiff>> {
    if let Some((base_sha, head_sha)) = settled_diff_revs(base_repo_path, pr)? {
        let key = DiffCacheKey {
            base_repo: base_repo_path.to_path_buf(),
            head_repo: base_repo_path.to_path_buf(),
            base_branch: pr.base_branch.clone(),
            head_branch: pr.head_branch.clone(),
            base_sha: base_sha.clone(),
            head_sha: head_sha.clone(),
            reviewed_head_sha: pr.head_sha.clone(),
        };
        if let Some(diff) = pr_diff_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
        {
            return Ok(Some(diff));
        }
        // Two commits, both immutable: nothing can move under this entry.
        let diff = diff_between(base_repo_path, pr, &base_sha, &head_sha)?;
        pr_diff_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, diff.clone());
        return Ok(Some(diff));
    }
    Ok(None)
}

/// The two commits a pull request that is no longer open is diffed between,
/// when `repo_path` holds them; `None` leaves it to the branches, as before.
///
/// * The head is `pr.head_sha`, the commit the pull request ended on. It must
///   be in this repository: a merge brought it here, and so does an import
///   (`refs/imported-pulls/`). A fork head that neither did is read from the
///   fork, as before.
/// * The base of a merged pull request is the first parent of its merge
///   commit — the base's tip just before the merge, for each strategy:
///   [`gix_merge_no_ff`]'s commit lists the base first, a squash
///   has the base as its only parent, and a rebase's last commit sits on the
///   one before it, whose merge base with the original head is the branch
///   point. Measured from the base's tip *now*, the head of a merge is an
///   ancestor and the diff is empty.
/// * Without a merge commit to ask — a rebase that rewrote nothing, whose
///   merge commit is the head itself, or a row that names none — the base is
///   `pr.base_sha` when it was recorded and this repository holds it: the tip
///   the merge moved, or the merge base an import's source named.
/// * Otherwise, and for a pull request closed unmerged, the base branch's
///   current tip, which does not hold the head. Without the base branch there
///   is no base to read, and the caller says so.
fn settled_diff_revs(
    repo_path: &std::path::Path,
    pr: &PullRequest,
) -> Result<Option<(String, String)>> {
    if pr.state == "open" {
        return Ok(None);
    }
    recorded_diff_revs(repo_path, pr)
}

/// Resolve only immutable commits already held by the base repository. Also
/// used for an open PR whose private source has withdrawn publication rights.
fn recorded_diff_revs(
    repo_path: &std::path::Path,
    pr: &PullRequest,
) -> Result<Option<(String, String)>> {
    let Some(recorded_head) = pr.head_sha.as_deref().filter(|sha| !sha.is_empty()) else {
        return Ok(None);
    };
    let repo = rg_git::repository::open(repo_path)
        .with_context(|| format!("failed to open repository: {:?}", repo_path))?;
    let Some(head) = held_commit(&repo, recorded_head)? else {
        return Ok(None);
    };
    let merge_parent = match pr.merge_commit_sha.as_deref().filter(|sha| !sha.is_empty()) {
        Some(merge) => match held_commit(&repo, merge)? {
            Some(merge) if merge != head => repo
                .find_commit(merge)
                .with_context(|| format!("failed to read merge commit {merge}"))?
                .parent_ids()
                .next()
                .map(|parent| parent.detach()),
            _ => None,
        },
        None => None,
    };
    let recorded_base = match pr.base_sha.as_deref().filter(|sha| !sha.is_empty()) {
        Some(base) => held_commit(&repo, base)?,
        None => None,
    };
    // The merge commit's parent first: it comes out of the history itself,
    // while a recorded base is only as good as whoever recorded it — Gitea's
    // `base.sha` is its base branch's tip now. The record still decides when
    // there is no merge commit to ask, above all a rebase that rewrote nothing.
    let base = match merge_parent.or(recorded_base) {
        Some(base) => base.to_string(),
        None => match crate::repo::service::try_get_branch_sha(repo_path, &pr.base_branch)? {
            Some(tip) => tip,
            None => return Ok(None),
        },
    };
    Ok(Some((base, head.to_string())))
}

/// `sha` as a commit `repo` holds. `None` for a value that names no object
/// here — a fork head never fetched, a commit the source no longer had —
/// which is a fact about the row, not a failed read; a store that cannot
/// answer stays an error.
fn held_commit(repo: &gix::Repository, sha: &str) -> Result<Option<gix::ObjectId>> {
    let Ok(id) = gix::ObjectId::from_hex(sha.as_bytes()) else {
        return Ok(None);
    };
    let header = repo
        .try_find_header(id)
        .with_context(|| format!("failed to look up commit {sha}"))?;
    Ok(header
        .filter(|header| header.kind() == gix::object::Kind::Commit)
        .map(|_| id))
}

/// The head revision a pull request's diff is about.
///
/// Not `refs/heads/<head>`, and not the fork ref just fetched: both name the
/// branch tip *now*, while everything the reviewer's verdict attaches to names
/// `pr.head_sha` — approvals are counted for it
/// (`pr_review_ops::current_approvers`), branch protection judges it, and
/// the merge is pinned to it. The row is moved by the detached post-push hook,
/// so it lags the branch by design; a diff taken from the branch shows content
/// that the approval about to be recorded will not cover (card_9ff26bb95dc9).
///
/// Falls back to the ref when the row names no commit, or names one this
/// repository does not hold — a pull request created before the column existed,
/// or a fork head that was never fetched here. Showing the branch is what this
/// function did for every pull request until now, so the fallback is the old
/// behaviour rather than a new failure mode.
fn diff_head_rev(repo_path: &std::path::Path, pr: &PullRequest, head_ref: &str) -> String {
    let Some(head_sha) = pr.head_sha.as_deref().filter(|sha| !sha.is_empty()) else {
        return head_ref.to_string();
    };
    let Ok(git) = rg_git::cli_gateway::global_gateway().as_ref() else {
        return head_ref.to_string();
    };
    let resolved = git.run(
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{head_sha}^{{commit}}"),
        ],
        Some(repo_path),
    );
    match resolved {
        Ok(output) if output.success() => head_sha.to_string(),
        _ => {
            tracing::warn!(
                pr_id = pr.id,
                head_branch = %pr.head_branch,
                head_sha = %head_sha,
                "the pull request head commit is not in this repository; diffing the branch tip instead"
            );
            head_ref.to_string()
        }
    }
}

/// The two commits BOTH halves of a pull-request diff are read between,
/// resolved once so the halves cannot answer about different ranges.
///
/// A pull request is about what its head ADDS to the base, which is why the
/// patch half has always been read as `base...head`: git resolves three dots to
/// `merge-base(base, head)` against the head, and the merge itself
/// ([`gix_merge_commits_to_tree`]) works from that same merge base. The numstat
/// half, however, was handed `refs/heads/<base>` — and a tree-diff against the
/// base TIP is two-dot `git diff base head`.
///
/// The two agree only while the base has not moved since the branch point, and
/// a base that moves is the normal life of an open pull request. As soon as it
/// does, the numstat half reports every file the base gained in the meantime as
/// a change the head never made: measured on a live repository, a file
/// committed to `main` after branching is published in `files_changed` as
/// `deleted` with `patch: null`, and its lines are added to `stats`
/// (card_dd105a36fc64).
///
/// So the merge base is resolved here, once, and both halves are handed the
/// same pair of commits — the patch half as two explicit revisions rather than
/// a `...` range, so there is no second engine left to interpret it.
fn plombir_git_diff_revs(
    repo_path: &std::path::Path,
    base_ref: &str,
    head_rev: &str,
) -> Result<(String, String)> {
    let repo = rg_git::repository::open(repo_path)
        .with_context(|| format!("failed to open repository: {:?}", repo_path))?;

    let commit_id = |spec: &str| -> Result<gix::ObjectId> {
        Ok(repo
            .rev_parse_single(spec)
            .with_context(|| format!("ref not found: {}", spec))?
            .object()?
            .peel_to_commit()
            .with_context(|| format!("{} is not a commit", spec))?
            .id)
    };

    let base_id = commit_id(base_ref)?;
    let head_id = commit_id(head_rev)?;

    let merge_base = repo
        .merge_base(base_id, head_id)
        .with_context(|| format!("failed to compare {} with {}", base_ref, head_rev))?
        .with_context(|| format!("no merge base between {} and {}", base_ref, head_rev))?
        .detach();

    Ok((merge_base.to_string(), head_id.to_string()))
}

/// The argv the unified-diff half of a pull-request diff is read with, stated
/// in one place for both call sites.
///
/// `git diff` detects renames on its own — `diff.renames` has defaulted to true
/// since git 2.9, and the repository's own `.git/config` can turn it on at any
/// permission level — and it prints a renamed file as ONE entry, keyed by the
/// new path. [`gix_diff_numstat`], which is what builds `files_changed`, walks
/// the tree with `track_rewrites(None)` and reports the same rename as a
/// deletion plus an addition. [`PatchReader`] joins the two halves by path,
/// so a rename made the answer disagree with itself twice over: the old path
/// was listed with no patch at all, and the new path carried a whole-file
/// numstat above a patch in which one line had changed.
///
/// `--no-renames` states the model the numstat half already uses, so both
/// halves name the same entries and count the same lines — see
/// card_283b386e7091.
///
/// The two revisions arrive already resolved, from [`plombir_git_diff_revs`],
/// instead of being spelled here as a `base...head` range: the range is the
/// other thing the two halves used to choose independently, and a `...` range
/// is git's own reading of it rather than the one the numstat half walked —
/// see card_dd105a36fc64.
///
/// Everything else here states, at git's own default, a decision the
/// repository's own `.git/config` would otherwise make — and repository-local
/// configuration is the placement no amount of environment disarming reaches,
/// because git loads it at every permission level. Each entry is a knob
/// measured to change what this half says about a pull request (git 2.43.0):
///
/// * `diff.algorithm` decides *how many* lines changed, and the numstat half no
///   longer asks anybody: it states [`plombir_git_diff_algorithm`]. Left
///   unstated here, the same six-line fixture is `2 2` to the numstat half and
///   four added lines in the patch under it — one answer, counted twice, by two
///   different algorithms (card_4a21d30afb9a). `-c` beats a configuration file
///   and the later `-c` wins, so this one outranks the same setting
///   [`rg_git::invocation::local`] states for every local git command.
/// * `diff.noprefix`, `diff.mnemonicPrefix` and (git 2.45+) `diff.srcPrefix` /
///   `diff.dstPrefix` decide what [`split_unified_diff`] parses: it reads the
///   `a/` / `b/` pair, and a repository that dropped the prefixes hands a
///   top-level file named `b` a header the reader silently truncates.
/// * `diff.context`, `diff.interHunkContext` and `diff.indentHeuristic` decide
///   how much of the file a reviewer is shown around a change and where the
///   hunk boundaries fall.
/// * `diff.ignoreSubmodules` can drop a changed submodule out of this half
///   entirely, while the tree-walking half keeps reporting it as an entry.
/// * a `diff.<driver>.textconv` renders the patch through a program instead of
///   the bytes — the numstat half counts the bytes, so the two would describe
///   different content. `--no-ext-diff` denies `diff.external`, which is the
///   other half of that.
fn plombir_git_patch_argv<'a>(old_rev: &'a str, new_rev: &'a str) -> [&'a str; 16] {
    [
        "-c",
        "core.quotePath=false",
        "-c",
        plombir_git_diff_algorithm_setting(),
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--no-renames",
        "--ignore-submodules=none",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        "--unified=3",
        "--inter-hunk-context=0",
        "--indent-heuristic",
        old_rev,
        new_rev,
    ]
}

/// The unified diff the patch half of a pull-request diff is built from, read
/// in one place for all call sites and handed to `read` as git prints it: the
/// whole of it may be larger than the server's memory. When `read` breaks off, git
/// is stopped. `left_out` are pathspecs git is not to look at.
///
/// Run through [`rg_git::invocation::local`] rather than on a bare gateway: the
/// gateway disarms the host's environment for every child it spawns, which is
/// what puts `/etc/gitconfig` and `~/.gitconfig` out of reach, but it says
/// nothing about which values Plombir Git wants when nobody configured any. That
/// list is `invocation::local`'s, and reading the patch under it is what makes
/// this half of the answer Plombir Git's own decision rather than a property of
/// the git binary that happens to be installed.
fn plombir_git_patch_text<S: Send + 'static>(
    repo_path: &std::path::Path,
    old_rev: &str,
    new_rev: &str,
    left_out: &[String],
    sink: S,
    read: fn(&mut S, &[u8]) -> ControlFlow<()>,
) -> Result<S> {
    let gateway = rg_git::cli_gateway::global_gateway()
        .as_ref()
        .map_err(|e| anyhow::anyhow!("{}", e))?;
    let git = rg_git::invocation::local(gateway);
    let mut args = plombir_git_patch_argv(old_rev, new_rev).to_vec();
    args.push("--");
    args.extend(left_out.iter().map(String::as_str));
    // The output is read on a thread of its own.
    let reading = Arc::new(Mutex::new(sink));
    let output = git.run_into(
        &args,
        Some(repo_path),
        Box::new({
            let reading = Arc::clone(&reading);
            move |bytes: &[u8]| {
                let mut sink = reading.lock().unwrap_or_else(|e| e.into_inner());
                read(&mut sink, bytes)
            }
        }),
    )?;
    // `None` is git stopped because `read` has enough, and no error. Git that
    // ended by itself is held to its status all the same.
    if let Some(output) = output {
        output.ensure_success()?;
    }
    Ok(Arc::into_inner(reading)
        .context("the output of git is still being read")?
        .into_inner()
        .unwrap_or_else(|e| e.into_inner()))
}

/// Compute diff for same-repo PR.
fn compute_same_repo_diff(repo_path: &std::path::Path, pr: &PullRequest) -> Result<PrDiff> {
    let head_rev = diff_head_rev(repo_path, pr, &format!("refs/heads/{}", pr.head_branch));
    diff_between(
        repo_path,
        pr,
        &format!("refs/heads/{}", pr.base_branch),
        &head_rev,
    )
}

/// What `head_rev` adds to `base_rev`, read in `repo_path`: the one reader of a
/// pull request's diff for both the branches of an open pull request and the
/// recorded commits of a settled one ([`settled_diff_revs`]).
fn diff_between(
    repo_path: &std::path::Path,
    pr: &PullRequest,
    base_rev: &str,
    head_rev: &str,
) -> Result<PrDiff> {
    // Both halves below read the same two commits — see `plombir_git_diff_revs`.
    let (old_rev, new_rev) = plombir_git_diff_revs(repo_path, base_rev, head_rev)?;

    // Use gix tree-diff for numstat (files_changed + per-file additions/deletions)
    let (files_changed, stats) = gix_diff_numstat(repo_path, old_rev.clone(), new_rev.clone())?;

    // Get unified diff patch via gateway (TODO(gix): replace with gix blob-diff
    // when byte-identical output is achievable — see plan.md Phase 3)
    let reader = PatchReader::new(files_changed, &stats, DIFF_LIMITS);
    // git holds every changed file in memory before it prints the first.
    let files = if stats.at_least {
        reader.finish()
    } else {
        plombir_git_patch_text(
            repo_path,
            &old_rev,
            &new_rev,
            &reader.left_out(),
            reader,
            PatchReader::read,
        )?
        .finish()
    };

    Ok(PrDiff {
        base_branch: pr.base_branch.clone(),
        head_branch: pr.head_branch.clone(),
        base_sha: old_rev,
        head_sha: new_rev,
        completeness: DiffCompleteness::of(&files, &stats),
        stats,
        files_changed: files,
        head_source_unavailable: false,
    })
}

/// Compute diff for cross-repo (fork) PR using a fetched ref.
fn compute_cross_repo_diff(
    repo_path: &std::path::Path,
    base_branch: &str,
    fork_ref: &str,
    pr: &PullRequest,
) -> Result<PrDiff> {
    // The fetch above brought the fork's tip; the pull request's own head is
    // what the review and the merge are about — see `diff_head_rev`.
    let head_rev = diff_head_rev(repo_path, pr, fork_ref);

    // Both halves below read the same two commits — see `plombir_git_diff_revs`.
    let (old_rev, new_rev) =
        plombir_git_diff_revs(repo_path, &format!("refs/heads/{}", base_branch), &head_rev)?;

    // Use gix tree-diff for numstat (files_changed + per-file additions/deletions)
    let (files_changed, stats) = gix_diff_numstat(repo_path, old_rev.clone(), new_rev.clone())?;

    // Get unified diff patch via gateway (TODO(gix): replace with gix blob-diff when feasible)
    let reader = PatchReader::new(files_changed, &stats, DIFF_LIMITS);
    // git holds every changed file in memory before it prints the first.
    let files = if stats.at_least {
        reader.finish()
    } else {
        plombir_git_patch_text(
            repo_path,
            &old_rev,
            &new_rev,
            &reader.left_out(),
            reader,
            PatchReader::read,
        )?
        .finish()
    };

    Ok(PrDiff {
        base_branch: pr.base_branch.clone(),
        head_branch: pr.head_branch.clone(),
        base_sha: old_rev,
        head_sha: new_rev,
        completeness: DiffCompleteness::of(&files, &stats),
        stats,
        files_changed: files,
        head_source_unavailable: false,
    })
}

/// One commit of a comparison, in the shape the commit log answers with.
#[derive(Clone, Debug, serde::Serialize)]
pub struct ComparedCommit {
    pub sha: String,
    pub message: String,
    pub author: String,
    /// RFC 3339.
    pub date: String,
}

/// What a pull request from a head branch into `base` would bring, before it
/// exists: the commits the head adds since the merge base, and the diff the
/// pull request would show (card_87f9b1c97489).
#[derive(Clone, Debug, serde::Serialize)]
pub struct Comparison {
    #[serde(flatten)]
    pub diff: PrDiff,
    pub merge_base_sha: String,
    /// Oldest first, the newest [`MAX_COMPARED_COMMITS`] at most, and fewer if
    /// their messages are long. A very long message is cut and ends in `…`.
    pub commits: Vec<ComparedCommit>,
    /// Every commit the head adds, including those past the cap.
    pub total_commits: usize,
}

/// How many commits a comparison lists. The count is reported in full.
pub const MAX_COMPARED_COMMITS: usize = 250;

/// The part of a comparison that its commits may take.
const COMPARED_COMMITS_JSON_BYTES: usize = 1024 * 1024;

/// How much of a commit message a comparison shows.
const COMPARED_MESSAGE_BYTES: usize = 64 * 1024;

fn compared_message(raw: &gix::bstr::BStr) -> String {
    let shown = &raw[..raw.len().min(COMPARED_MESSAGE_BYTES)];
    let message = String::from_utf8_lossy(shown);
    if shown.len() == raw.len() {
        return message.trim_end().to_string();
    }
    // The cut may have gone through a character.
    format!("{}…", message.trim_end_matches('\u{fffd}').trim_end())
}

// A comparison includes patches and commits, so share the PR diff cache's
// bounded eviction policy. The two answer types keep separate budgets.
fn comparison_cache() -> &'static Mutex<BoundedGitReadCache<Comparison>> {
    static CACHE: OnceLock<Mutex<BoundedGitReadCache<Comparison>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(BoundedGitReadCache::default()))
}

/// Compare `base` of `base_repo` with `head_branch` of `head_repo` — the base
/// repository itself when `None`, or a fork of it, as [`resolve_head_ref`]
/// resolves a pull request's `<owner>:<branch>` head.
///
/// Within one repository either side may also be a tag or a commit id, full or
/// abbreviated: a branch of that name wins, then a tag, then a commit
/// (card_d2812a16f34e). A fork head stays a branch: it is fetched by refname.
///
/// The caller has already decided the head repository is readable: a fork is
/// a repository of its own, and read access to the base says nothing about
/// it. Nothing here re-checks that.
pub async fn compare_branches(
    db: &DatabaseConnection,
    repo_root: &std::path::Path,
    base_repo: &repo_entity::Model,
    base: &str,
    head_repo: Option<&repo_entity::Model>,
    head_branch: &str,
) -> Result<Comparison> {
    let base_namespace = repository_namespace(db, base_repo).await?;
    let base_path = repo_root.join(format!("{base_namespace}/{}.git", base_repo.name));
    let head_branch = head_branch.to_string();
    let missing_branch = |side: &str, branch: &str| {
        crate::error::invalid_request(format!(
            "{side} branch, tag or commit '{branch}' does not exist"
        ))
    };
    for (side, branch) in [("base", base), ("head", head_branch.as_str())] {
        if rg_git::refname::validate_refname(&format!("refs/heads/{branch}")).is_err() {
            return Err(missing_branch(side, branch));
        }
    }
    let fork = head_repo.filter(|head_repo| head_repo.id != base_repo.id);
    let head_path = if let Some(fork) = fork {
        let head_namespace = repository_namespace(db, fork).await?;
        repo_root.join(format!("{head_namespace}/{}.git", fork.name))
    } else {
        base_path.clone()
    };
    let base = base.to_string();
    let same_repo = fork.is_none();
    // The commits of a fork are brought over for the length of the comparison.
    let objects = match same_repo {
        true => None,
        false => Some(crate::repo::objects::keep(repo_root, base_repo.id).await?),
    };
    let fork = match fork {
        Some(fork) => Some(super::fork_source::open(db, repo_root, fork).await?),
        None => None,
    };
    let fork = fork.map(std::sync::Arc::new);
    let read_from = fork.clone();
    let comparison = crate::blocking::change_repository("comparing branches", move || {
        // The name of a fork is for the key alone.
        let head_from = fork.as_ref().map_or(&*head_path, |fork| fork.path());
        let resolve_head = |name: &str| {
            if same_repo {
                resolve_compared_rev(head_from, name)
            } else {
                crate::repo::service::try_get_branch_sha(head_from, name)
            }
        };
        let base_sha = resolve_compared_rev(&base_path, &base)?
            .ok_or_else(|| missing_branch("base", &base))?;
        let head_sha =
            resolve_head(&head_branch)?.ok_or_else(|| missing_branch("head", &head_branch))?;
        let key = DiffCacheKey {
            base_repo: base_path.clone(),
            head_repo: head_path.clone(),
            base_branch: base.clone(),
            head_branch: head_branch.clone(),
            base_sha,
            head_sha,
            reviewed_head_sha: None,
        };
        if let Some(comparison) = comparison_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
        {
            return Ok((comparison, None));
        }

        // Both sides are read at the ids resolved above, so the answer is the
        // one the cache key names even if a branch moves in between.
        let comparison = if same_repo {
            compare_in(
                &base_path,
                &base,
                &key.base_sha,
                &head_branch,
                &key.head_sha,
            )?
        } else {
            let scratch = ScratchRef::new(&base_path);
            let compared = (|| {
                let git = rg_git::cli_gateway::global_gateway()
                    .as_ref()
                    .map_err(|e| anyhow::anyhow!("{}", e))?;
                run_fork_fetch(
                    git,
                    head_from,
                    &format!("refs/heads/{head_branch}"),
                    scratch.name(),
                    &base_path,
                )?
                .ensure_success()
                .context("failed to fetch the head branch to compare")?;
                compare_in(
                    &base_path,
                    &base,
                    &key.base_sha,
                    &head_branch,
                    scratch.name(),
                )
            })();
            // In the same phase as the fetch, however the comparison went.
            drop(scratch);
            compared?
        };
        let stands = resolve_compared_rev(&base_path, &base)
            .ok()
            .flatten()
            .as_ref()
            == Some(&key.base_sha)
            && resolve_head(&head_branch).ok().flatten().as_ref() == Some(&key.head_sha);
        Ok((comparison, stands.then_some(key)))
    });
    let read = match objects {
        Some(objects) => objects.scope(comparison).await,
        None => comparison.await,
    };
    if let Some(fork) = read_from {
        fork.still_in_place(db, repo_root).await?;
    }
    let (comparison, key) = read?;
    if let Some(key) = key {
        comparison_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, comparison.clone());
    }
    Ok(comparison)
}

/// The commit id `name` stands for on one side of a comparison: the commit with
/// that full id, else the branch of that name, else the tag, else a commit whose
/// id starts with it. `None` when none of them exists.
///
/// A branch comes before the start of an id, so that a hex-looking branch name
/// keeps meaning the branch, as it did when only branches were accepted.
fn resolve_compared_rev(repo_path: &std::path::Path, name: &str) -> Result<Option<String>> {
    if gix::ObjectId::from_hex(name.as_bytes()).is_ok() {
        if let Some(commit) = resolve_commit_id(repo_path, name)? {
            return Ok(Some(commit));
        }
    }
    if let Some(sha) = crate::repo::service::try_get_branch_sha(repo_path, name)? {
        return Ok(Some(sha));
    }
    let repo = rg_git::repository::open(repo_path)
        .with_context(|| format!("failed to open repository: {repo_path:?}"))?;
    let tag_ref = format!("refs/tags/{name}");
    if let Some(mut reference) = repo
        .try_find_reference(tag_ref.as_str())
        .with_context(|| format!("failed to look up {tag_ref} in {repo_path:?}"))?
    {
        let commit = reference
            .peel_to_commit()
            .with_context(|| format!("tag '{name}' does not point at a commit"))?;
        return Ok(Some(commit.id.to_string()));
    }
    resolve_commit_id(repo_path, name)
}

/// The commit whose id is `name` or starts with it, if clients may read it.
fn resolve_commit_id(repo_path: &std::path::Path, name: &str) -> Result<Option<String>> {
    let repo = rg_git::repository::open(repo_path)
        .with_context(|| format!("failed to open repository: {repo_path:?}"))?;
    // Shorter than four characters is not an id `git` would accept either.
    if name.len() < 4 || !name.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(None);
    }
    let Ok(prefix) = gix::hash::Prefix::from_hex(name) else {
        return Ok(None);
    };
    let object_id = match repo
        .objects
        .lookup_prefix(prefix, None)
        .with_context(|| format!("looking up commit '{name}' in {repo_path:?}"))?
    {
        None => return Ok(None),
        Some(Err(())) => {
            return Err(crate::error::invalid_request(format!(
                "commit SHA '{name}' is ambiguous"
            )));
        }
        Some(Ok(id)) => id,
    };
    let object = repo
        .find_object(object_id)
        .with_context(|| format!("reading object {object_id}"))?;
    if object.kind != gix::object::Kind::Commit {
        return Ok(None);
    }
    // A commit named by id is compared only when the repository's refs reach
    // it, as a fetch requires; the object database also holds fork heads
    // fetched in to diff them (card_7443e2b0ba2c).
    let commit = object_id.to_string();
    drop(object);
    drop(repo);
    Ok(
        rg_git::ref_advertisement::commit_visible_to_clients(repo_path, &commit)
            .with_context(|| {
                format!("checking that commit '{name}' is reachable in {repo_path:?}")
            })?
            .then_some(commit),
    )
}

/// The comparison of `base_rev` with `head_rev`, both in `repo_path`: the
/// same merge base, numstat and patch a pull request's diff reads, plus the
/// commits between. `base` and `head_branch` are the names the caller asked
/// for, echoed back.
fn compare_in(
    repo_path: &std::path::Path,
    base: &str,
    base_rev: &str,
    head_branch: &str,
    head_rev: &str,
) -> Result<Comparison> {
    let (old_rev, new_rev) = plombir_git_diff_revs(repo_path, base_rev, head_rev)?;
    let (files, stats) = gix_diff_numstat(repo_path, old_rev.clone(), new_rev.clone())?;
    let reader = PatchReader::new(
        files,
        &stats,
        DiffLimits {
            json_bytes: DIFF_LIMITS.json_bytes - COMPARED_COMMITS_JSON_BYTES,
            ..DIFF_LIMITS
        },
    );
    // git holds every changed file in memory before it prints the first.
    let files = if stats.at_least {
        reader.finish()
    } else {
        plombir_git_patch_text(
            repo_path,
            &old_rev,
            &new_rev,
            &reader.left_out(),
            reader,
            PatchReader::read,
        )?
        .finish()
    };

    let repo = rg_git::repository::open(repo_path)
        .with_context(|| format!("failed to open repository: {repo_path:?}"))?;
    let head_id = gix::ObjectId::from_hex(new_rev.as_bytes())?;
    let base_id = gix::ObjectId::from_hex(old_rev.as_bytes())?;
    let walk = repo
        .rev_walk([head_id])
        .with_hidden([base_id])
        .sorting(gix::revision::walk::Sorting::ByCommitTime(
            gix::traverse::commit::simple::CommitTimeOrder::NewestFirst,
        ))
        .all()
        .context("starting the comparison walk")?;
    let mut commits = Vec::new();
    let mut total_commits = 0_usize;
    let mut json_left = COMPARED_COMMITS_JSON_BYTES;
    let mut commits_are_full = false;
    for info in walk {
        let info = info.context("walking the compared commits")?;
        total_commits += 1;
        if commits.len() >= MAX_COMPARED_COMMITS || commits_are_full {
            continue;
        }
        let commit = info.object().context("reading a compared commit")?;
        let author = commit
            .author()
            .context("reading a compared commit's author")?;
        let date = chrono::DateTime::from_timestamp(author.seconds(), 0)
            .map(|date| date.to_rfc3339())
            .unwrap_or_default();
        let compared = ComparedCommit {
            sha: info.id.to_string(),
            message: compared_message(commit.message_raw_sloppy()),
            author: author.name.to_string(),
            date,
        };
        match json_left.checked_sub(json_len(&compared)? + 1) {
            Some(left) => {
                json_left = left;
                commits.push(compared);
            }
            None => commits_are_full = true,
        }
    }
    // The walk is newest first; a comparison reads oldest first, like the
    // pull request it previews.
    commits.reverse();

    Ok(Comparison {
        diff: PrDiff {
            base_branch: base.to_string(),
            head_branch: head_branch.to_string(),
            base_sha: old_rev.clone(),
            head_sha: new_rev,
            completeness: DiffCompleteness::of(&files, &stats),
            files_changed: files,
            stats,
            head_source_unavailable: false,
        },
        merge_base_sha: old_rev,
        commits,
        total_commits,
    })
}

/// What one commit changed: the same per-file numstat and patch a pull
/// request's diff carries, read between the commit and its first parent.
///
/// The commit page used to show a commit's message, author and checks, and
/// nothing of its content — there was no route that answered "which files did
/// this commit touch" at all, and `compare` only takes branch names
/// (card_8c46bad6d61e).
#[derive(Clone, Debug, serde::Serialize)]
pub struct CommitDiff {
    /// The full id the requested (possibly abbreviated) SHA resolved to.
    pub sha: String,
    /// The commit the diff is read against: the first parent, as `git show`
    /// does for a merge. `None` for a root commit, which is read against the
    /// empty tree, so every file it holds is `added`.
    pub parent_sha: Option<String>,
    pub files_changed: Vec<FileDiff>,
    pub stats: DiffStats,
    #[serde(flatten)]
    pub completeness: DiffCompleteness,
}

// A commit's diff never changes — the key names both commits by id — so the
// answer is shared under the same bounded eviction policy as the other two.
fn commit_diff_cache() -> &'static Mutex<BoundedGitReadCache<CommitDiff>> {
    static CACHE: OnceLock<Mutex<BoundedGitReadCache<CommitDiff>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(BoundedGitReadCache::default()))
}

/// The diff of commit `sha` (a full or abbreviated hex id) of `repo`.
///
/// An id that is not hex, or a prefix shared by several objects, is the
/// client's mistake; an id no object answers to, or one naming something other
/// than a commit, is a missing commit.
pub async fn commit_diff(
    db: &DatabaseConnection,
    repo_root: &std::path::Path,
    repo: &repo_entity::Model,
    sha: &str,
) -> Result<CommitDiff> {
    let namespace = repository_namespace(db, repo).await?;
    let repo_path = repo_root.join(format!("{namespace}/{}.git", repo.name));
    let sha = sha.to_string();
    crate::blocking::run_blocking_git("diffing a commit", move || {
        let prefix = gix::hash::Prefix::from_hex(&sha)
            .map_err(|_| crate::error::invalid_request("invalid commit SHA format"))?;
        let git_repo = rg_git::repository::open(&repo_path)
            .with_context(|| format!("failed to open repository: {repo_path:?}"))?;
        let object_id = match git_repo
            .objects
            .lookup_prefix(prefix, None)
            .with_context(|| format!("looking up commit '{sha}' in {repo_path:?}"))?
        {
            None => return Err(anyhow::Error::new(NotFound::new("commit"))),
            Some(Err(())) => return Err(crate::error::invalid_request("commit SHA is ambiguous")),
            Some(Ok(id)) => id,
        };
        let object = git_repo
            .find_object(object_id)
            .with_context(|| format!("reading object {object_id}"))?;
        if object.kind != gix::object::Kind::Commit {
            return Err(anyhow::Error::new(NotFound::new("commit")));
        }
        // Only a commit the repository's refs reach: the object database also
        // holds fork pull request heads fetched in to diff them, which a
        // reader of this repository is not a reader of (card_7443e2b0ba2c).
        if !rg_git::ref_advertisement::commit_visible_to_clients(&repo_path, &object_id.to_string())
            .with_context(|| {
                format!("checking that commit '{sha}' is reachable in {repo_path:?}")
            })?
        {
            return Err(anyhow::Error::new(NotFound::new("commit")));
        }
        let commit = object.into_commit();
        let parent_id = commit.parent_ids().next().map(|id| id.detach());

        let key = DiffCacheKey {
            base_repo: repo_path.clone(),
            head_repo: repo_path.clone(),
            base_branch: String::new(),
            head_branch: String::new(),
            base_sha: parent_id.map(|id| id.to_string()).unwrap_or_default(),
            head_sha: object_id.to_string(),
            reviewed_head_sha: None,
        };
        if let Some(diff) = commit_diff_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
        {
            return Ok(diff);
        }

        let new_tree = commit
            .tree()
            .with_context(|| format!("reading the tree of commit {object_id}"))?;
        let old_tree = match parent_id {
            Some(parent_id) => git_repo
                .find_commit(parent_id)
                .with_context(|| format!("reading parent commit {parent_id}"))?
                .tree()
                .with_context(|| format!("reading the tree of commit {parent_id}"))?,
            None => git_repo.empty_tree(),
        };
        let (files, stats) = gix_tree_numstat(&git_repo, &old_tree, &new_tree, &DIFF_LIMITS)?;
        // git knows the empty tree's id without it being stored, so the patch
        // half reads a root commit against the same empty tree as the numstat
        // half above.
        let old_rev = parent_id
            .unwrap_or_else(|| gix::ObjectId::empty_tree(git_repo.object_hash()))
            .to_string();
        let reader = PatchReader::new(files, &stats, DIFF_LIMITS);
        // git holds every changed file in memory before it prints the first.
        let files = if stats.at_least {
            reader.finish()
        } else {
            plombir_git_patch_text(
                &repo_path,
                &old_rev,
                &object_id.to_string(),
                &reader.left_out(),
                reader,
                PatchReader::read,
            )?
            .finish()
        };

        let diff = CommitDiff {
            sha: object_id.to_string(),
            parent_sha: parent_id.map(|id| id.to_string()),
            completeness: DiffCompleteness::of(&files, &stats),
            files_changed: files,
            stats,
        };
        commit_diff_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, diff.clone());
        Ok(diff)
    })
    .await
}

/// What [`PatchReader`] makes of a whole patch, with nothing left out.
#[cfg(test)]
fn attach_patches(files: &mut Vec<FileDiff>, unified_diff: &str) {
    let stats = DiffStats {
        total_additions: 0,
        total_deletions: 0,
        files_changed: files.len() as i64,
        at_least: false,
        attributes_ignored: false,
    };
    let mut reader = PatchReader::new(std::mem::take(files), &stats, DIFF_LIMITS);
    assert!(reader.read(unified_diff.as_bytes()).is_continue());
    *files = reader.finish();
}

/// The line without its terminator.
///
/// Not `trim_end`: a committed path may end in a space, and only a `+++ `
/// label carries the TAB git appends to a name that contains one.
fn diff_line_body(line: &str) -> &str {
    let line = line.strip_suffix('\n').unwrap_or(line);
    line.strip_suffix('\r').unwrap_or(line)
}

/// Drop the `a/` or `b/` git puts in front of a diff pathspec.
fn strip_pathspec_prefix(pathspec: &str) -> &str {
    pathspec
        .strip_prefix("a/")
        .or_else(|| pathspec.strip_prefix("b/"))
        .unwrap_or(pathspec)
}

/// Decode git's C-style quoting of a path (`"a/we\"ird.txt"` → `a/we"ird.txt`),
/// answering the decoded path together with the byte offset just past the
/// closing quote. `None` for input that does not open with a quote, or whose
/// quoting never closes.
///
/// The `core.quotePath=false` both diff call sites pass only stops git from
/// escaping bytes >= 0x80; `"`, `\` and control characters are escaped
/// unconditionally, so a reader that does not decode them keeps a key no file
/// is stored under.
fn unquote_c_style_path(quoted: &str) -> Option<(String, usize)> {
    let bytes = quoted.as_bytes();
    if bytes.first() != Some(&b'"') {
        return None;
    }
    let mut decoded: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut at = 1;
    while at < bytes.len() {
        match bytes[at] {
            b'"' => return Some((String::from_utf8_lossy(&decoded).into_owned(), at + 1)),
            b'\\' => {
                at += 1;
                let escape = *bytes.get(at)?;
                at += 1;
                match escape {
                    b'a' => decoded.push(0x07),
                    b'b' => decoded.push(0x08),
                    b'f' => decoded.push(0x0c),
                    b'n' => decoded.push(b'\n'),
                    b'r' => decoded.push(b'\r'),
                    b't' => decoded.push(b'\t'),
                    b'v' => decoded.push(0x0b),
                    b'0'..=b'7' => {
                        // git spells a raw byte as three octal digits.
                        let mut value = u32::from(escape - b'0');
                        for _ in 0..2 {
                            match bytes.get(at).copied() {
                                Some(digit @ b'0'..=b'7') => {
                                    value = value * 8 + u32::from(digit - b'0');
                                    at += 1;
                                }
                                _ => break,
                            }
                        }
                        decoded.push(u8::try_from(value).ok()?);
                    }
                    other => decoded.push(other),
                }
            }
            byte => {
                decoded.push(byte);
                at += 1;
            }
        }
    }
    None
}

/// Split the pathspec pair of a `diff --git ` header into its two halves, each
/// still carrying its `a/` / `b/` prefix.
///
/// Git quotes each half on its own and only when that name needs escaping, and
/// it never escapes the space that separates the pair — so an unquoted pair
/// whose names contain spaces is genuinely ambiguous. Git's own patch reader
/// resolves that the only way it can be: by accepting a split whose two halves
/// name the same file. A rename that stays ambiguous is left to the `+++ ` and
/// `rename to ` lines below, which spell one path per line.
fn split_pathspec_pair(pair: &str) -> Option<(String, String)> {
    if let Some((first, end)) = unquote_c_style_path(pair) {
        let rest = pair.get(end..)?.strip_prefix(' ')?;
        let second = match unquote_c_style_path(rest) {
            Some((second, _)) => second,
            None => rest.to_string(),
        };
        return Some((first, second));
    }
    // An unquoted first half carries no `"` of its own, so the first quote on
    // the line is the one that opens the second half.
    if let Some(quote_at) = pair.find('"') {
        let first = pair.get(..quote_at)?.strip_suffix(' ')?;
        let (second, _) = unquote_c_style_path(pair.get(quote_at..)?)?;
        return Some((first.to_string(), second));
    }
    let separators: Vec<usize> = pair.match_indices(' ').map(|(at, _)| at).collect();
    if let [only] = separators[..] {
        return Some((pair[..only].to_string(), pair[only + 1..].to_string()));
    }
    separators.into_iter().find_map(|at| {
        let (first, second) = (&pair[..at], &pair[at + 1..]);
        (strip_pathspec_prefix(first) == strip_pathspec_prefix(second))
            .then(|| (first.to_string(), second.to_string()))
    })
}

/// The path a `diff --git ` header names on its `b/` side — the spelling
/// [`gix_diff_numstat`] keys its [`FileDiff`] under.
fn diff_git_header_path(header: &str) -> Option<String> {
    let (_, second) = split_pathspec_pair(header.strip_prefix("diff --git ")?)?;
    Some(strip_pathspec_prefix(&second).to_string())
}

/// The path a `+++ ` or `rename to ` line names, or `None` for the `/dev/null`
/// half of a deletion.
///
/// The caller strips the `a/` / `b/` prefix where there is one: `rename to`
/// prints the path bare, and a repository may well hold a directory named `b`.
fn diff_label_path(label: &str) -> Option<String> {
    // Git appends a TAB to a `+++ ` label that contains a space. Strip exactly
    // one, so a name that itself ends in a space keeps it.
    let label = diff_line_body(label);
    let label = label.strip_suffix('\t').unwrap_or(label);
    if label == "/dev/null" {
        return None;
    }
    Some(match unquote_c_style_path(label) {
        Some((path, _)) => path,
        None => label.to_string(),
    })
}

pub(super) fn split_unified_diff(unified_diff: &str) -> HashMap<String, String> {
    let mut patches = HashMap::new();
    let mut current_path: Option<String> = None;
    let mut current_patch = String::new();
    // Only a file entry's header names paths. Inside a hunk a `+++ ` line is
    // content — adding the line `++ x` prints `+++ x`, and a committed patch
    // file adds exactly that — so a reader that keeps looking for headers there
    // re-keys the rest of the patch under whatever that content happens to say.
    let mut in_file_header = false;

    let flush =
        |path: &mut Option<String>, patch: &mut String, patches: &mut HashMap<String, String>| {
            let patch = std::mem::take(patch);
            if let Some(path) = path.take() {
                patches.insert(path, patch);
            }
        };

    for line in unified_diff.split_inclusive('\n') {
        if line.starts_with("diff --git ") {
            flush(&mut current_path, &mut current_patch, &mut patches);
            in_file_header = true;
            current_path = diff_git_header_path(diff_line_body(line));
        } else if line.starts_with("@@ ") {
            in_file_header = false;
        } else if in_file_header {
            // `+++` names the file numstat keys this entry under, one path to
            // the line, so it wins over the header wherever it is printed at
            // all. A pure rename prints no `---`/`+++` pair — and its header is
            // the ambiguous kind whenever a name carries a space — so `rename
            // to` is what answers for that one.
            if let Some(label) = line.strip_prefix("+++ ") {
                if let Some(path) = diff_label_path(label) {
                    current_path = Some(strip_pathspec_prefix(&path).to_string());
                }
            } else if let Some(label) = line.strip_prefix("rename to ") {
                current_path = diff_label_path(label).or(current_path);
            }
        }
        // A header whose pair could not be split leaves the path to a line
        // further down, so the entry is buffered on `in_file_header` too — and
        // dropped by `flush` if no line ever names it.
        if current_path.is_some() || in_file_header {
            current_patch.push_str(line);
        }
    }
    flush(&mut current_path, &mut current_patch, &mut patches);
    patches
}

/// Read one file's patch into numbered lines.
///
/// The only thing that says whether a line is content or structure is where it
/// sits: `old_line` is `None` until the first `@@`, and every `---` / `+++`
/// label a file entry carries is printed above that. So a `-` or `+` seen after
/// a hunk header is content, whatever it spells — and content that spells a
/// label is ordinary: `--` opens a comment in SQL, Lua and Haskell, `++`
/// increments in every C-shaped language, and a committed `.patch` file is made
/// of such lines. Excluding them here dropped the line out of its own hunk and
/// shifted every number after it by one, which is what a review comment is
/// anchored to — see card_aab572c59c7b.
pub(super) fn parse_diff_lines(patch: &str) -> Vec<DiffLine> {
    let mut lines = Vec::new();
    let mut old_line = None;
    let mut new_line = None;

    for raw_line in patch.lines() {
        if raw_line.starts_with("@@ ") {
            if let Some((old, new)) = parse_hunk_header(raw_line) {
                old_line = Some(old);
                new_line = Some(new);
            }
            lines.push(DiffLine {
                kind: "meta".into(),
                content: raw_line.into(),
                old_line: None,
                new_line: None,
            });
        } else if old_line.is_some() && raw_line.starts_with('+') {
            let line_number = new_line;
            new_line = new_line.map(|line| line + 1);
            lines.push(DiffLine {
                kind: "addition".into(),
                content: raw_line[1..].into(),
                old_line: None,
                new_line: line_number,
            });
        } else if old_line.is_some() && raw_line.starts_with('-') {
            let line_number = old_line;
            old_line = old_line.map(|line| line + 1);
            lines.push(DiffLine {
                kind: "deletion".into(),
                content: raw_line[1..].into(),
                old_line: line_number,
                new_line: None,
            });
        } else if old_line.is_some() && raw_line.starts_with(' ') {
            let previous_old = old_line;
            let previous_new = new_line;
            old_line = old_line.map(|line| line + 1);
            new_line = new_line.map(|line| line + 1);
            lines.push(DiffLine {
                kind: "context".into(),
                content: raw_line[1..].into(),
                old_line: previous_old,
                new_line: previous_new,
            });
        } else {
            lines.push(DiffLine {
                kind: "meta".into(),
                content: raw_line.into(),
                old_line: None,
                new_line: None,
            });
        }
    }
    lines
}

fn parse_hunk_header(header: &str) -> Option<(i64, i64)> {
    let mut fields = header.split_whitespace();
    (fields.next()? == "@@").then_some(())?;
    let old = fields.next()?.strip_prefix('-')?;
    let new = fields.next()?.strip_prefix('+')?;
    Some((parse_range_start(old)?, parse_range_start(new)?))
}

fn parse_range_start(range: &str) -> Option<i64> {
    range.split(',').next()?.parse().ok()
}

/// The diff algorithm Plombir Git counts pull-request lines with, stated instead
/// of looked up.
///
/// `Repository::diff_resource_cache` fills the blob platform's options from
/// `diff.algorithm` of the repository it was opened with, and `line_counts()`
/// then runs whatever came back. Opening through [`rg_git::repository::open`]
/// already puts the host's `/etc/gitconfig`, `~/.gitconfig` and `GIT_*` out of
/// reach, but the answer to "how many lines does this pull request add" would
/// still be a property of a config file — the repository's own `.git/config` is
/// loaded at every permission level — rather than of Plombir Git. Two instances
/// must report the same numbers for the same pull request, and a diff algorithm
/// is not a rendering preference here: Myers and Histogram genuinely disagree
/// on how many lines changed.
///
/// `Myers` is what an unconfigured host produced before, because that is the
/// value `gix` falls back to when `diff.algorithm` is unset, so no existing
/// instance sees its numbers move.
///
/// The resource cache below also declines configuration-backed diff drivers.
/// An in-tree `.gitattributes` file is repository content and remains
/// authoritative, but a `diff=<name>` assignment cannot make a server execute
/// or trust a matching `diff.<name>` section from `.git/config`.
///
/// [`plombir_git_merge_options`] states the same algorithm for the *merge* text
/// driver and keeps its own copy on purpose: that function spells out every
/// field of a `gix` options struct so a knob added later breaks the build
/// instead of defaulting silently.
fn plombir_git_diff_algorithm() -> gix::diff::blob::Algorithm {
    gix::diff::blob::Algorithm::Myers
}

/// The same decision, spelled the way `git`'s own `diff.algorithm` spells it,
/// for the half of a pull-request diff that is read from the `git` binary.
///
/// Derived from [`plombir_git_diff_algorithm`] rather than written out a second
/// time: the two halves of one answer disagreeing about how many lines changed
/// is the whole defect this exists to deny (card_4a21d30afb9a), and a second
/// literal is how that comes back. The match is exhaustive on purpose — a
/// `gix` release that adds an algorithm breaks the build here instead of
/// quietly leaving the CLI half on the old one.
fn plombir_git_diff_algorithm_setting() -> &'static str {
    match plombir_git_diff_algorithm() {
        gix::diff::blob::Algorithm::Histogram => "diff.algorithm=histogram",
        gix::diff::blob::Algorithm::Myers => "diff.algorithm=myers",
        gix::diff::blob::Algorithm::MyersMinimal => "diff.algorithm=minimal",
    }
}

const PLOMBIR_GIT_LARGE_FILE_THRESHOLD_BYTES: u64 = 512 * 1024 * 1024;

/// Build the attribute view shared by Plombir Git's native diff and merge paths.
///
/// Only attributes committed in the repository participate. In particular,
/// `core.attributesFile` and `$GIT_DIR/info/attributes` are deployment state,
/// not repository content, so neither is admitted into a server-owned answer.
///
/// `files` are the ones there are, found by whoever counted the changes: an index
/// of the tree they are in would have every path of the repository in memory.
fn plombir_git_committed_attribute_stack(
    repo: &gix::Repository,
    files: AttributeFiles,
) -> Result<gix::worktree::Stack> {
    let mut attribute_buffer = Vec::new();
    let mut attribute_collection = gix::attrs::search::MetadataCollection::default();
    let attribute_globals = gix::attrs::Search::new_globals(
        std::iter::empty::<std::path::PathBuf>(),
        &mut attribute_buffer,
        &mut attribute_collection,
    )?;
    let attributes = gix::worktree::stack::state::Attributes::new(
        attribute_globals,
        None,
        gix::worktree::stack::state::attributes::Source::IdMapping,
        attribute_collection,
    );
    Ok(gix::worktree::Stack::new(
        repo.workdir().unwrap_or_else(|| repo.git_dir()),
        gix::worktree::stack::State::AttributesStack(attributes),
        gix::glob::pattern::Case::Sensitive,
        Vec::with_capacity(512),
        files.into_files(),
    ))
}

/// The tree whose `.gitattributes` a diff goes by: the one of `HEAD`, which is the
/// default branch.
fn attributes_tree(repo: &gix::Repository) -> Result<gix::ObjectId> {
    let tree = repo
        .head_tree_id_or_empty()
        .context("failed to resolve the tree of HEAD")?;
    Ok(tree.detach())
}

/// Build the blob-diff platform from the parts Plombir Git owns.
///
/// `Repository::diff_resource_cache` is deliberately Git-compatible: besides
/// in-tree `.gitattributes`, it reads `core.attributesFile`, `$GIT_DIR/info`,
/// `diff.<name>` drivers and `core.bigFileThreshold` from configuration. That is
/// the wrong ownership boundary for a server answer. Repository-local config is
/// deployment state rather than committed repository content, and an isolated
/// open still loads it.
///
/// Keep the built-in `binary` macro and the `.gitattributes` that `HEAD` has
/// ([`AttributeFiles`]), matching gix's tree-diff convention, but admit no external
/// attribute files or configured drivers. The explicit 512 MiB threshold is
/// gix's unconfigured default, so ordinary instances retain their old boundary
/// without allowing `.git/config` to turn an arbitrary text blob into a binary
/// zero-count.
fn plombir_git_diff_resource_cache(
    repo: &gix::Repository,
    attributes: AttributeFiles,
) -> Result<gix::diff::blob::Platform> {
    let attribute_stack = plombir_git_committed_attribute_stack(repo, attributes)?;

    let worktree_filter = gix::filter::plumbing::Pipeline::new(
        Default::default(),
        repo.object_hash(),
        Default::default(),
    );
    let filter = gix::diff::blob::Pipeline::new(
        gix::diff::blob::pipeline::WorktreeRoots::default(),
        worktree_filter,
        Vec::new(),
        gix::diff::blob::pipeline::Options {
            large_file_threshold_bytes: PLOMBIR_GIT_LARGE_FILE_THRESHOLD_BYTES,
            fs: Default::default(),
        },
    );

    Ok(gix::diff::blob::Platform::new(
        gix::diff::blob::platform::Options {
            algorithm: Some(plombir_git_diff_algorithm()),
            skip_internal_diff_if_external_is_configured: false,
        },
        filter,
        gix::diff::blob::pipeline::Mode::ToGit,
        attribute_stack,
    ))
}

/// Compute per-file diff statistics using gix tree-to-tree diff.
///
/// Replaces `git diff --numstat` with native gix tree-diff + per-blob line counting.
/// Returns file-level additions/deletions/status + aggregated totals.
///
/// Every failure is propagated: a ref that does not resolve, a tree-diff that
/// blows up, and a blob we cannot read or line-count all become an `Err`. The
/// one case that legitimately has no line count — a binary blob — is reported
/// as a zero numstat entry, the way `git diff --numstat` prints `-` for it.
fn gix_diff_numstat(
    repo_path: &std::path::Path,
    old_ref: String,
    new_ref: String,
) -> Result<(Vec<FileDiff>, DiffStats)> {
    let repo = rg_git::repository::open(repo_path)
        .with_context(|| format!("failed to open repository: {:?}", repo_path))?;

    let old_id = repo
        .rev_parse_single(old_ref.as_str())
        .with_context(|| format!("ref not found: {}", old_ref))?;
    let new_id = repo
        .rev_parse_single(new_ref.as_str())
        .with_context(|| format!("ref not found: {}", new_ref))?;

    // If refs point to the same tree, there are no changes
    if old_id == new_id {
        return Ok((
            vec![],
            DiffStats {
                total_additions: 0,
                total_deletions: 0,
                files_changed: 0,
                at_least: false,
                attributes_ignored: false,
            },
        ));
    }

    let old_tree = old_id
        .object()?
        .peel_to_tree()
        .map_err(|_| anyhow::anyhow!("{} is not a tree-ish", old_ref))?;
    let new_tree = new_id
        .object()?
        .peel_to_tree()
        .map_err(|_| anyhow::anyhow!("{} is not a tree-ish", new_ref))?;

    gix_tree_numstat(&repo, &old_tree, &new_tree, &DIFF_LIMITS)
}

/// The paths a change touches, for a reader that goes by all of them: a [`PrDiff`]
/// lists only so many.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangedPaths {
    pub paths: Vec<String>,
    /// `false` when there are more than were looked at. Who decides by `paths` then
    /// has to decide as if any other path had changed too.
    pub complete: bool,
}

/// What differs between two commits of `repo_path`.
pub async fn changed_paths(
    repo_path: &std::path::Path,
    base_sha: &str,
    head_sha: &str,
) -> Result<ChangedPaths> {
    let repo_path = repo_path.to_path_buf();
    let revs = [base_sha.to_string(), head_sha.to_string()];
    crate::blocking::run_blocking_git("listing the changed files", move || {
        let repo = rg_git::repository::open(&repo_path)
            .with_context(|| format!("failed to open repository: {repo_path:?}"))?;
        let tree_of = |rev: &str| -> Result<gix::Tree<'_>> {
            repo.rev_parse_single(rev)
                .with_context(|| format!("ref not found: {rev}"))?
                .object()?
                .peel_to_tree()
                .map_err(|_| anyhow::anyhow!("{rev} is not a tree-ish"))
        };
        let mut paths = Vec::new();
        let complete = for_each_changed_file(&tree_of(&revs[0])?, &tree_of(&revs[1])?, |change| {
            paths.push(change.location().to_string());
        })?;
        Ok(ChangedPaths { paths, complete })
    })
    .await
}

/// The numstat half of [`gix_diff_numstat`], between two trees already in
/// hand — which is what lets a root commit be read against the empty tree,
/// a tree no ref names.
///
/// Lists the first files by path, the order git prints them in, and as many as
/// `limits` allow: `stats.files_changed` counts the others too. A listed file that
/// is too large to be read has no line counts and says so in `patch_omitted`.
fn gix_tree_numstat(
    repo: &gix::Repository,
    old_tree: &gix::Tree<'_>,
    new_tree: &gix::Tree<'_>,
    limits: &DiffLimits,
) -> Result<(Vec<FileDiff>, DiffStats)> {
    use gix::bstr::ByteSlice;
    use gix::object::tree::diff::{Change, ChangeDetached};
    use gix::prelude::TreeDiffChangeExt;

    // Only the first ones are kept while the trees are walked. A number behind the
    // path keeps two changes of one path apart.
    let mut changes: BTreeMap<(Vec<u8>, i64), ChangeDetached> = BTreeMap::new();
    let mut files_changed = 0i64;
    let is_whole = for_each_changed_file(old_tree, new_tree, |change| {
        files_changed += 1;
        let location: &[u8] = change.location();
        if changes.len() >= limits.files
            && changes
                .last_key_value()
                .is_none_or(|((last, _), _)| last.as_slice() <= location)
        {
            return;
        }
        changes.insert((location.to_vec(), files_changed), change.detach());
        if changes.len() > limits.files {
            changes.pop_last();
        }
    })?;

    let mut files: Vec<FileDiff> = Vec::with_capacity(changes.len());
    let mut total_additions = 0i64;
    let mut total_deletions = 0i64;
    // Half of the answer may be paths, so that some of it is left for patches.
    let mut listed_json = limits.json_bytes / 2;
    let mut readable_bytes = limits.read_bytes;
    // Trees with too many differences are not worth reading files for: these are
    // only some of the changes, and not the first ones either.
    let mut is_full = !is_whole;
    let paths: Vec<&[u8]> = changes.keys().map(|(path, _)| path.as_slice()).collect();
    let attributes = AttributeFiles::of_paths(repo, attributes_tree(repo)?, &paths)?;
    let attributes_ignored = attributes.is_none();
    let mut resource_cache = plombir_git_diff_resource_cache(repo, attributes.unwrap_or_default())?;

    for change in changes.values() {
        let change = change.attach(repo, repo);
        let location = change.location().to_str_lossy().into_owned();
        let status = match &change {
            Change::Addition { .. } => "added",
            Change::Deletion { .. } => "deleted",
            _ => "modified",
        };
        let mut file = FileDiff {
            path: location.clone(),
            status: status.to_string(),
            additions: 0,
            deletions: 0,
            patch: None,
            patch_omitted: None,
            lines: Vec::new(),
        };
        match listed_json.checked_sub(json_len(&file)? + 1) {
            Some(left) => listed_json = left,
            None => break,
        }

        if is_submodule_change(&change) {
            // git renders a gitlink as a one-line text file holding
            // `Subproject commit <sha>`, and `git diff --numstat` counts that
            // line: `1 0` for an added submodule, `0 1` for a removed one, `1 1`
            // for a moved pointer. This function stands in for that command, and
            // the patch attached to this very entry carries exactly that one line
            // — a zero numstat would contradict it.
            //
            // The approximation is a path that swaps shape. For a three-line file
            // replacing a gitlink git prints `3 1`, while this reports `1 1`: the
            // blob side cannot be line-counted without the very diff gix refuses
            // to run for the gitlink side, so only the pointer line is counted. An
            // entry with an approximate count still beats the whole diff failing,
            // and the patch attached to it is git's own, so the reader sees every
            // line.
            (file.additions, file.deletions) = match &change {
                Change::Addition { .. } => (1, 0),
                Change::Deletion { .. } => (0, 1),
                _ => (1, 1),
            };
            if is_full {
                file.patch_omitted = Some(DiffTruncation::DiffTooLarge);
            }
        } else {
            let (old, new) = changed_entries(&change);
            let mut largest = 0u64;
            let mut both = 0u64;
            for (_, id) in std::iter::once(new).chain(old) {
                let size = repo
                    .find_header(id)
                    .with_context(|| format!("failed to look up changed blob: {location}"))?
                    .size();
                largest = largest.max(size);
                both = both.saturating_add(size);
            }
            if largest > limits.blob_bytes {
                file.patch_omitted = Some(DiffTruncation::FileTooLarge);
            } else if is_full || both > readable_bytes {
                // Nor is any later file read, however small: git prints the
                // patches in this order, and reading it ends here too.
                is_full = true;
                file.patch_omitted = Some(DiffTruncation::DiffTooLarge);
            } else {
                readable_bytes -= both;
                // Only `Ok(None)` means "this file has no line count" — gix
                // answers that for a binary blob, and a zero numstat is the right
                // report for it. An `Err` from either step means we could not read
                // or diff the blob at all; swallowing it here would publish an
                // unreadable file as an unchanged one.
                let counted = change
                    .diff(&mut resource_cache)
                    .with_context(|| format!("failed to diff changed blob: {location}"))
                    .and_then(|mut diff| {
                        diff.line_counts().with_context(|| {
                            format!("failed to count changed lines of blob: {location}")
                        })
                    })?;
                if let Some(counts) = counted {
                    file.additions = counts.insertions as i64;
                    file.deletions = counts.removals as i64;
                    // All of a new or deleted text is in its patch.
                    if old.is_none() && largest > limits.file_patch_bytes as u64 {
                        file.patch_omitted = Some(DiffTruncation::FileTooLarge);
                    }
                }
                resource_cache.clear_resource_cache_keep_allocation();
            }
        }

        total_additions += file.additions;
        total_deletions += file.deletions;
        files.push(file);
    }

    Ok((
        files,
        DiffStats {
            total_additions,
            total_deletions,
            files_changed,
            at_least: !is_whole,
            attributes_ignored,
        },
    ))
}

#[cfg(test)]
mod diff_tests {
    use super::*;

    /// `main` → `feature`, where the feature commit touches a nested text file
    /// and a nested binary file. Returns the work tree, which is also the repo
    /// path we hand to [`gix_diff_numstat`].
    fn repo_with_a_text_and_a_binary_change() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();

        git.run_or_bail(&["init", "-q", "-b", "main", work.to_str().unwrap()], None)
            .unwrap();
        for args in [
            ["config", "user.name", "PR diff test"],
            ["config", "user.email", "prdiff@example.com"],
            ["config", "commit.gpgsign", "false"],
        ] {
            git.run_or_bail(&args, Some(&work)).unwrap();
        }

        std::fs::create_dir_all(work.join("src")).unwrap();
        std::fs::create_dir_all(work.join("assets")).unwrap();
        std::fs::write(work.join("src/lib.rs"), "one\ntwo\n").unwrap();
        std::fs::write(work.join("assets/blob.bin"), [0u8, 1, 2, 0, 3]).unwrap();
        git.run_or_bail(&["add", "."], Some(&work)).unwrap();
        git.run_or_bail(&["commit", "-qm", "base"], Some(&work))
            .unwrap();

        git.run_or_bail(&["checkout", "-q", "-b", "feature"], Some(&work))
            .unwrap();
        std::fs::write(work.join("src/lib.rs"), "one\ntwo\nthree\n").unwrap();
        std::fs::write(work.join("assets/blob.bin"), [0u8, 9, 9, 0, 7, 7]).unwrap();
        git.run_or_bail(&["add", "."], Some(&work)).unwrap();
        git.run_or_bail(&["commit", "-qm", "change"], Some(&work))
            .unwrap();

        (dir, work)
    }

    fn numstat(work: &std::path::Path) -> Result<(Vec<FileDiff>, DiffStats)> {
        gix_diff_numstat(
            work,
            "refs/heads/main".to_string(),
            "refs/heads/feature".to_string(),
        )
    }

    /// The legitimate half of the old `.ok().flatten()`: gix answers `Ok(None)`
    /// for a binary blob, and a zero numstat is the correct report for it —
    /// exactly what `git diff --numstat` prints as `-`.
    #[test]
    fn a_binary_blob_stays_a_zero_numstat_entry() {
        let (_dir, work) = repo_with_a_text_and_a_binary_change();

        let (files, stats) = numstat(&work).expect("a readable repository must diff");

        assert_eq!(stats.files_changed, 2, "both files changed: {files:?}");
        let binary = files
            .iter()
            .find(|f| f.path == "assets/blob.bin")
            .expect("the binary file must still be listed as changed");
        assert_eq!(
            (binary.additions, binary.deletions),
            (0, 0),
            "a binary blob has no line count — that is a zero numstat, not an error"
        );
        let text = files.iter().find(|f| f.path == "src/lib.rs").unwrap();
        assert_eq!((text.additions, text.deletions), (1, 0));
        assert_eq!((stats.total_additions, stats.total_deletions), (1, 0));
    }

    /// `main` → `feature`, where the feature commit adds `files`.
    fn repo_that_adds(files: &[(&str, &str)]) -> (tempfile::TempDir, std::path::PathBuf) {
        let (dir, work) = repo_with_a_text_and_a_binary_change();
        let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
        git.run_or_bail(&["checkout", "-q", "-B", "feature", "main"], Some(&work))
            .unwrap();
        for (path, content) in files {
            let path = work.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        git.run_or_bail(&["add", "."], Some(&work)).unwrap();
        git.run_or_bail(&["commit", "-qm", "add"], Some(&work))
            .unwrap();
        (dir, work)
    }

    fn numstat_within(
        work: &std::path::Path,
        limits: DiffLimits,
    ) -> Result<(Vec<FileDiff>, DiffStats)> {
        let repo = rg_git::repository::open(work)?;
        let tree = |branch: &str| {
            repo.rev_parse_single(branch)
                .unwrap()
                .object()
                .unwrap()
                .peel_to_tree()
                .unwrap()
        };
        let (base, head) = (tree("refs/heads/main"), tree("refs/heads/feature"));
        gix_tree_numstat(&repo, &base, &head, &limits)
    }

    fn forget_blob(work: &std::path::Path, path: &str) {
        let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
        let output = git
            .run(&["rev-parse", &format!("feature:{path}")], Some(work))
            .unwrap();
        let oid = output.stdout_str().trim().to_string();
        std::fs::remove_file(work.join(".git/objects").join(&oid[..2]).join(&oid[2..])).unwrap();
    }

    /// card_519ef64ed404: for the attributes of the changed files the whole tree of
    /// `HEAD` was laid out in memory, and a few objects are any number of paths.
    #[test]
    fn only_the_directories_of_the_changed_files_are_read_for_attributes() {
        let (_dir, work) = repo_that_adds(&[
            ("src/.gitattributes", "*.dat -diff\n"),
            ("src/deep/data.dat", "one\ntwo\n"),
        ]);
        std::fs::remove_file(work.join(".git/index")).unwrap();
        // Both sides have the same `assets`, so nobody has to look into it.
        forget_blob(&work, "assets");

        let (files, _) = numstat(&work).expect("the diff of two other files");
        let counted: Vec<_> = files
            .iter()
            .map(|file| (file.path.as_str(), file.additions))
            .collect();
        assert_eq!(
            counted,
            [("src/.gitattributes", 1), ("src/deep/data.dat", 0)],
            "a file marked `-diff` has no lines to count"
        );
    }

    /// Past the limit the diff is shown all the same, and says what it lacks.
    #[test]
    fn a_diff_without_its_attributes_says_so() {
        let attributes = format!("*.dat -diff\n#{}\n", "x".repeat(5 << 20));
        for (attributes, is_ignored) in [("*.dat -diff\n", false), (attributes.as_str(), true)] {
            let (_dir, work) =
                repo_that_adds(&[(".gitattributes", attributes), ("data.dat", "one\ntwo\n")]);
            let (files, stats) = numstat(&work).expect("the diff");
            assert_eq!(files[1].path, "data.dat");
            assert_eq!(files[1].additions, if is_ignored { 2 } else { 0 });
            let stats = serde_json::to_value(&stats).unwrap();
            assert_eq!(stats["attributes_ignored"], is_ignored, "{stats}");
        }
    }

    /// Listed are the first files in the order git prints them, `a-b` before
    /// `a/x`; the others are counted, and nothing of theirs is read.
    #[test]
    fn the_first_files_are_listed_and_all_are_counted() {
        let (_dir, work) = repo_that_adds(&[
            ("b.txt", "b\n"),
            ("a/x.txt", "x\n"),
            ("a-b.txt", "ab\n"),
            ("a/y.txt", "y\n"),
        ]);
        forget_blob(&work, "a/y.txt");
        forget_blob(&work, "b.txt");

        let (files, stats) = numstat_within(
            &work,
            DiffLimits {
                files: 2,
                ..DIFF_LIMITS
            },
        )
        .unwrap();

        let listed: Vec<&str> = files.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(listed, ["a-b.txt", "a/x.txt"]);
        assert_eq!(stats.files_changed, 4);
        assert_eq!(stats.total_additions, 2);
        let whole = DiffCompleteness::of(&files, &stats);
        assert!(!whole.files_complete);
        assert_eq!(whole.truncation_reason, Some(DiffTruncation::TooManyFiles));
    }

    #[tokio::test]
    async fn every_changed_path_can_be_had() {
        let (_dir, work) = repo_that_adds(&[("b.txt", "b\n"), ("a/x.txt", "x\n")]);
        let mut paths = changed_paths(&work, "refs/heads/main", "refs/heads/feature")
            .await
            .unwrap();
        paths.paths.sort_unstable();
        assert_eq!(paths.paths, ["a/x.txt", "b.txt"]);
        assert!(paths.complete);
    }

    #[test]
    fn a_file_past_the_limits_has_no_counts_and_says_why() {
        let large = "line\n".repeat(100);
        let files = [
            ("a.txt", "a\n"),
            ("b.txt", large.as_str()),
            ("c.txt", "c\n"),
            ("d.txt", ""),
        ];
        let (_dir, work) = repo_that_adds(&files);
        let reasons = |limits: DiffLimits| {
            let (files, _) = numstat_within(&work, limits).unwrap();
            files
                .into_iter()
                .map(|file| (file.additions, file.patch_omitted))
                .collect::<Vec<_>>()
        };
        let too_large = Some(DiffTruncation::FileTooLarge);
        let full = Some(DiffTruncation::DiffTooLarge);

        assert_eq!(
            reasons(DIFF_LIMITS),
            [(1, None), (100, None), (1, None), (0, None)]
        );
        // Not read at all.
        assert_eq!(
            reasons(DiffLimits {
                blob_bytes: 499,
                ..DIFF_LIMITS
            }),
            [(1, None), (0, too_large), (1, None), (0, None)]
        );
        // Read and counted; its patch could only be longer.
        assert_eq!(
            reasons(DiffLimits {
                file_patch_bytes: 499,
                ..DIFF_LIMITS
            }),
            [(1, None), (100, too_large), (1, None), (0, None)]
        );
        // `c.txt` would fit by itself, but git gets to it after `b.txt`.
        assert_eq!(
            reasons(DiffLimits {
                read_bytes: 499,
                ..DIFF_LIMITS
            }),
            [(1, None), (0, full), (0, full), (0, full)]
        );
        // Paths alone may fill the answer too.
        let (files, stats) = numstat_within(
            &work,
            DiffLimits {
                json_bytes: 400,
                ..DIFF_LIMITS
            },
        )
        .unwrap();
        assert!((1..4).contains(&files.len()), "{files:?}");
        assert_eq!(stats.files_changed, 4);
    }

    /// The defect half: with `.diff(..).ok()` / `.line_counts().ok().flatten()`
    /// a blob we cannot read was indistinguishable from a binary one, so the PR
    /// diff answered `200` with a plausible zero numstat for a file that had in
    /// fact changed. Deleting the loose object of the new-side blob reproduces
    /// it; the whole call must now fail, naming the file.
    #[test]
    fn an_unreadable_blob_fails_the_whole_numstat() {
        let (_dir, work) = repo_with_a_text_and_a_binary_change();
        let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();

        // Sanity: the same repository diffs cleanly while every object is readable.
        numstat(&work).expect("the fixture must diff before we break it");

        let oid = git
            .run(&["rev-parse", "feature:src/lib.rs"], Some(&work))
            .unwrap()
            .stdout_str()
            .trim()
            .to_string();
        let object = work
            .join(".git")
            .join("objects")
            .join(&oid[..2])
            .join(&oid[2..]);
        std::fs::remove_file(&object)
            .unwrap_or_else(|e| panic!("loose object {object:?} must exist: {e}"));

        let err =
            numstat(&work).expect_err("an unreadable blob must not be reported as zero changes");
        let rendered = format!("{err:#}");
        assert!(
            rendered.contains("src/lib.rs"),
            "the error must name the file it failed on, got: {rendered}"
        );
    }

    /// `main` → `feature`, where the feature commit adds a submodule next to an
    /// ordinary source change. Returns the work tree, which is also the repo
    /// path we hand to [`gix_diff_numstat`].
    fn repo_with_a_submodule_added() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let inner = dir.path().join("inner");
        let work = dir.path().join("work");
        let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();

        for repo in [&inner, &work] {
            git.run_or_bail(&["init", "-q", "-b", "main", repo.to_str().unwrap()], None)
                .unwrap();
            for args in [
                ["config", "user.name", "PR diff test"],
                ["config", "user.email", "prdiff@example.com"],
                ["config", "commit.gpgsign", "false"],
            ] {
                git.run_or_bail(&args, Some(repo)).unwrap();
            }
        }

        std::fs::write(inner.join("inner.txt"), "vendored\n").unwrap();
        git.run_or_bail(&["add", "."], Some(&inner)).unwrap();
        git.run_or_bail(&["commit", "-qm", "vendored base"], Some(&inner))
            .unwrap();

        std::fs::create_dir_all(work.join("src")).unwrap();
        std::fs::write(work.join("src/lib.rs"), "one\ntwo\n").unwrap();
        git.run_or_bail(&["add", "."], Some(&work)).unwrap();
        git.run_or_bail(&["commit", "-qm", "base"], Some(&work))
            .unwrap();

        git.run_or_bail(&["checkout", "-q", "-b", "feature"], Some(&work))
            .unwrap();
        std::fs::write(work.join("src/lib.rs"), "one\ntwo\nthree\n").unwrap();
        // git refuses the file transport for submodules by default since 2.38,
        // and a fixture cloning a sibling directory is exactly the case that
        // switch guards — so it is granted for this one command.
        git.run_or_bail(
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                inner.to_str().unwrap(),
                "vendor",
            ],
            Some(&work),
        )
        .unwrap();
        git.run_or_bail(&["add", "."], Some(&work)).unwrap();
        git.run_or_bail(&["commit", "-qm", "add a submodule"], Some(&work))
            .unwrap();

        (dir, work)
    }

    /// `card_7360e65022ec` — a submodule is a gitlink (mode `160000`), and
    /// `Change::diff` rejects it the same way it rejects a directory: "Can only
    /// diff blobs and links, not Commit". Before the fix that error was not
    /// confined to the submodule — it failed the WHOLE diff, so a pull request
    /// touching a submodule showed no files at all and, because CODEOWNERS is
    /// advisory on the create path, silently got no reviewer.
    #[test]
    fn a_submodule_is_a_changed_entry_not_a_failed_diff() {
        let (_dir, work) = repo_with_a_submodule_added();

        let (files, stats) = numstat(&work).expect("a submodule must not fail the whole diff");

        let submodule = files
            .iter()
            .find(|file| file.path == "vendor")
            .unwrap_or_else(|| panic!("the submodule must be listed as changed: {files:?}"));
        assert_eq!(submodule.status, "added");
        // `git diff --numstat` prints `1 0` here: the gitlink renders as the one
        // line `Subproject commit <sha>`.
        assert_eq!((submodule.additions, submodule.deletions), (1, 0));

        let text = files
            .iter()
            .find(|file| file.path == "src/lib.rs")
            .unwrap_or_else(|| {
                panic!("the ordinary file of the same commit must survive the submodule: {files:?}")
            });
        assert_eq!((text.additions, text.deletions), (1, 0));

        // `.gitmodules` is written by `submodule add` and is an ordinary file.
        assert!(
            files.iter().any(|file| file.path == ".gitmodules"),
            "the submodule registration file is an ordinary changed file: {files:?}"
        );
        assert_eq!(stats.files_changed, 3, "{files:?}");
    }

    /// The two-sided half of the classification. A path that stops being a
    /// submodule keeps its gitlink on the OLD side only, so a check that looked
    /// at the new entry mode alone would hand it to the blob diff and fail the
    /// whole diff again — the same defect wearing the other shape.
    #[test]
    fn a_path_that_stops_being_a_submodule_is_still_a_changed_entry() {
        let (dir, work) = repo_with_a_submodule_added();
        let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
        let _ = dir;

        // `main` gains the submodule, so the shape change is what `feature`
        // does to it: a gitlink on the old side, an ordinary file on the new.
        git.run_or_bail(&["checkout", "-q", "main"], Some(&work))
            .unwrap();
        git.run_or_bail(&["merge", "-q", "--ff-only", "feature"], Some(&work))
            .unwrap();
        git.run_or_bail(&["checkout", "-q", "-B", "feature"], Some(&work))
            .unwrap();
        git.run_or_bail(&["rm", "-q", "--cached", "vendor"], Some(&work))
            .unwrap();
        std::fs::remove_dir_all(work.join("vendor")).unwrap();
        std::fs::write(work.join("vendor"), "a\nb\nc\n").unwrap();
        git.run_or_bail(&["add", "-A"], Some(&work)).unwrap();
        git.run_or_bail(
            &["commit", "-qm", "the submodule becomes a file"],
            Some(&work),
        )
        .unwrap();

        let (files, _stats) =
            numstat(&work).expect("a path that stops being a submodule must not fail the diff");

        let swapped = files
            .iter()
            .find(|file| file.path == "vendor")
            .unwrap_or_else(|| panic!("the changed path must be listed: {files:?}"));
        assert_eq!(swapped.status, "modified");
        // git prints `3 1` here; the blob side is not line-counted — see the
        // gitlink branch of `gix_diff_numstat`.
        assert_eq!((swapped.additions, swapped.deletions), (1, 1));
    }

    /// The same repository through the bare clone a server actually serves, and
    /// through the whole `compute_diff` path rather than the numstat helper —
    /// the patch text comes from git there, so the submodule entry must survive
    /// the join between the two.
    #[test]
    fn a_submodule_survives_the_full_diff_of_a_bare_repo() {
        let (dir, work) = repo_with_a_submodule_added();
        let bare = dir.path().join("repo.git");
        let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
        git.run_or_bail(
            &[
                "clone",
                "--bare",
                work.to_str().unwrap(),
                bare.to_str().unwrap(),
            ],
            None,
        )
        .unwrap();

        let pr = pull_request_row("main", "feature");
        let diff = compute_same_repo_diff(&bare, &pr).expect("a bare repository must diff");

        let submodule = diff
            .files_changed
            .iter()
            .find(|file| file.path == "vendor")
            .unwrap_or_else(|| panic!("the submodule must reach the PR diff: {diff:?}"));
        assert_eq!((submodule.additions, submodule.deletions), (1, 0));
        assert!(
            submodule
                .patch
                .as_deref()
                .is_some_and(|patch| patch.contains("Subproject commit")),
            "the gitlink patch git printed must be attached to it: {submodule:?}"
        );
        assert!(
            diff.files_changed
                .iter()
                .any(|file| file.path == "src/lib.rs"),
            "the ordinary file of the same commit must be listed too: {diff:?}"
        );
    }

    #[test]
    fn a_nested_file_change_in_a_bare_repo_has_a_file_numstat() {
        let (dir, work) = repo_with_a_text_and_a_binary_change();
        let bare = dir.path().join("repo.git");
        let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
        git.run_or_bail(
            &[
                "clone",
                "--bare",
                work.to_str().unwrap(),
                bare.to_str().unwrap(),
            ],
            None,
        )
        .unwrap();

        let (files, stats) = numstat(&bare).expect("a bare repository must diff nested files");
        assert_eq!(stats.files_changed, 2, "both leaf files changed: {files:?}");
        let text = files
            .iter()
            .find(|file| file.path == "src/lib.rs")
            .expect("the nested source file must be reported, not its src directory");
        assert_eq!((text.additions, text.deletions), (1, 0));
    }

    #[test]
    fn splits_patch_by_file_and_parses_line_numbers() {
        let diff = concat!(
            "diff --git a/src/a.rs b/src/a.rs\n",
            "index 111..222 100644\n",
            "--- a/src/a.rs\n",
            "+++ b/src/a.rs\n",
            "@@ -2,2 +2,3 @@\n",
            " same\n",
            "-old\n",
            "+new\n",
            "+extra\n",
            "diff --git a/README.md b/README.md\n",
            "--- a/README.md\n",
            "+++ b/README.md\n",
            "@@ -1 +1 @@\n",
            "-before\n",
            "+after\n",
        );
        let patches = split_unified_diff(diff);
        assert_eq!(patches.len(), 2);
        let lines = parse_diff_lines(&patches["src/a.rs"]);
        assert!(lines.iter().any(|line| {
            line.kind == "deletion" && line.old_line == Some(3) && line.content == "old"
        }));
        assert!(lines.iter().any(|line| {
            line.kind == "addition" && line.new_line == Some(4) && line.content == "extra"
        }));
    }

    /// `card_c9ecf8644e12` — the key a patch is filed under has to be the path
    /// numstat named, in every spelling git prints.
    ///
    /// The header line is the ambiguous one: `a/…` and `b/…` are separated by a
    /// space that a committed path is allowed to contain, and git escapes `"`
    /// and `\` there whatever `core.quotePath` says. The fixture below is
    /// `git diff` output captured verbatim from git 2.x, not a hand-written
    /// approximation.
    #[test]
    fn a_patch_is_keyed_by_the_path_git_named_however_git_spelled_it() {
        let diff = concat!(
            "diff --git \"a/back\\\\slash.txt\" \"b/back\\\\slash.txt\"\n",
            "index 1a9cc2b..e563bc2 100644\n",
            "--- \"a/back\\\\slash.txt\"\n",
            "+++ \"b/back\\\\slash.txt\"\n",
            "@@ -1 +1,2 @@\n",
            " p\n",
            "+q\n",
            "diff --git a/migr.sql b/migr.sql\n",
            "index 7d2e37d..2fa992c 100644\n",
            "--- a/migr.sql\n",
            "+++ b/migr.sql\n",
            "@@ -1,2 +1,2 @@\n",
            "--- sql comment\n",
            " keep\n",
            "+++ plus line\n",
            "diff --git a/my file.txt b/my file.txt\n",
            "deleted file mode 100644\n",
            "index 422c2b7..0000000\n",
            "--- a/my file.txt\t\n",
            "+++ /dev/null\n",
            "@@ -1,2 +0,0 @@\n",
            "-a\n",
            "-b\n",
            "diff --git \"a/we\\\"ird.txt\" \"b/we\\\"ird2.txt\"\n",
            "similarity index 50%\n",
            "rename from \"we\\\"ird.txt\"\n",
            "rename to \"we\\\"ird2.txt\"\n",
            "index 587be6b..b77b4eb 100644\n",
            "--- \"a/we\\\"ird.txt\"\n",
            "+++ \"b/we\\\"ird2.txt\"\n",
            "@@ -1 +1,2 @@\n",
            " x\n",
            "+y\n",
        );

        let patches = split_unified_diff(diff);

        let mut keys: Vec<&str> = patches.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec!["back\\slash.txt", "migr.sql", "my file.txt", "we\"ird2.txt",],
            "every entry must be filed under the raw path, not under a fragment \
             of the header or a still-escaped spelling"
        );

        // A deletion is the case the header line alone has to answer: its `+++`
        // half is `/dev/null`, so nothing below the header repeats the name.
        let deleted = &patches["my file.txt"];
        assert!(
            deleted.contains("-a\n") && deleted.contains("-b\n"),
            "the deleted file must carry its own hunk, got: {deleted}"
        );
        assert!(
            patches["we\"ird2.txt"].contains("+y\n"),
            "a quoted path keeps its hunk: {:?}",
            patches["we\"ird2.txt"]
        );
        // `--- sql comment` and `+++ plus line` are a deleted and an added
        // line, not the two halves of a header: `-- sql comment` and
        // `++ plus line` are what a reviewer wrote.
        assert!(
            patches["migr.sql"].contains("--- sql comment\n")
                && patches["migr.sql"].contains("+++ plus line\n"),
            "content that looks like a header must stay with its own file: {:?}",
            patches["migr.sql"]
        );
    }

    /// A rename that changes nothing prints no `---`/`+++` pair at all, and its
    /// header is the ambiguous kind when either name carries a space. The
    /// `rename to` line is the only unambiguous spelling left.
    #[test]
    fn a_pure_rename_is_keyed_by_its_rename_to_line() {
        let diff = concat!(
            "diff --git a/my file.txt b/my other file.txt\n",
            "similarity index 100%\n",
            "rename from my file.txt\n",
            "rename to my other file.txt\n",
        );

        let patches = split_unified_diff(diff);

        assert_eq!(
            patches.keys().map(String::as_str).collect::<Vec<_>>(),
            vec!["my other file.txt"],
            "got {patches:?}"
        );
    }

    /// One entry of the numstat half, as `gix_diff_numstat` leaves it before
    /// the patch half is joined onto it.
    fn listed_file(path: &str) -> FileDiff {
        FileDiff {
            path: path.to_string(),
            status: "modified".to_string(),
            additions: 0,
            deletions: 0,
            patch: None,
            patch_omitted: None,
            lines: Vec::new(),
        }
    }

    /// `card_3645e5c278da` — the join of the two halves has to have a voice.
    ///
    /// A key that does not match leaves `patch: null`, which reads exactly like
    /// a file that has nothing to show, so the two causes found so far were
    /// both caught by hand on a live repository. The fixture below disagrees in
    /// both directions at once: `ghost.txt` is listed and never patched, and
    /// `stray.txt` is patched and on nobody's list — the second one does not
    /// even reach the answer.
    #[test]
    fn halves_that_do_not_meet_are_named_in_one_warning() {
        let diff = concat!(
            "diff --git a/src/a.rs b/src/a.rs\n",
            "--- a/src/a.rs\n",
            "+++ b/src/a.rs\n",
            "@@ -1 +1,2 @@\n",
            " same\n",
            "+new\n",
            "diff --git a/stray.txt b/stray.txt\n",
            "--- a/stray.txt\n",
            "+++ b/stray.txt\n",
            "@@ -1 +1 @@\n",
            "-before\n",
            "+after\n",
        );
        let mut files = vec![listed_file("src/a.rs"), listed_file("ghost.txt")];

        let rendered = {
            let (logs, _guard) = crate::test_support::CapturedLogs::capture();
            attach_patches(&mut files, diff);
            logs.rendered()
        };

        assert!(
            files[0].patch.is_some(),
            "the file both halves named still gets its patch: {files:?}"
        );
        assert!(
            files[1].patch.is_none(),
            "nothing invents a patch for a file the diff never printed: {files:?}"
        );
        assert_eq!(
            rendered.matches("do not name the same files").count(),
            1,
            "one join, one warning: {rendered}"
        );
        assert!(
            rendered.contains("ghost.txt"),
            "a listed file no patch claimed must be named: {rendered}"
        );
        assert!(
            rendered.contains("stray.txt"),
            "a patched entry on nobody's list must be named — it is dropped \
             from the answer entirely: {rendered}"
        );
        assert!(
            rendered.contains("listed_files=2") && rendered.contains("patch_entries=2"),
            "both halves report how much they counted, so the log says who \
             undercounted: {rendered}"
        );
    }

    /// The other half of the detector: a join that meets is silent, so the
    /// warning above means something when it appears.
    #[test]
    fn halves_that_meet_say_nothing() {
        let diff = concat!(
            "diff --git a/src/a.rs b/src/a.rs\n",
            "--- a/src/a.rs\n",
            "+++ b/src/a.rs\n",
            "@@ -1 +1,2 @@\n",
            " same\n",
            "+new\n",
        );
        let mut files = vec![listed_file("src/a.rs")];

        let rendered = {
            let (logs, _guard) = crate::test_support::CapturedLogs::capture();
            attach_patches(&mut files, diff);
            logs.rendered()
        };

        assert!(files[0].patch.is_some(), "got {files:?}");
        assert!(
            rendered.is_empty(),
            "a join that meets must not warn: {rendered}"
        );
    }

    /// `main` → `feature`, where the feature commit deletes a file whose name
    /// contains a space, edits one whose name git quotes unconditionally, and
    /// touches a binary file whose name contains a space. Neither spelling is
    /// switched off by the `core.quotePath=false` the diff call sites pass.
    ///
    /// The binary file is the entry that pins the `diff --git` header itself:
    /// git prints `Binary files … differ` and no `---`/`+++` pair, so the
    /// header line is the only place that entry names its path.
    fn repo_with_awkwardly_named_changes() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();

        git.run_or_bail(&["init", "-q", "-b", "main", work.to_str().unwrap()], None)
            .unwrap();
        for args in [
            ["config", "user.name", "PR diff test"],
            ["config", "user.email", "prdiff@example.com"],
            ["config", "commit.gpgsign", "false"],
        ] {
            git.run_or_bail(&args, Some(&work)).unwrap();
        }

        std::fs::write(work.join("my file.txt"), "a\nb\n").unwrap();
        std::fs::write(work.join("we\"ird.txt"), "x\n").unwrap();
        std::fs::write(work.join("my blob.bin"), [0u8, 1, 2, 0]).unwrap();
        git.run_or_bail(&["add", "-A"], Some(&work)).unwrap();
        git.run_or_bail(&["commit", "-qm", "base"], Some(&work))
            .unwrap();

        git.run_or_bail(&["checkout", "-q", "-b", "feature"], Some(&work))
            .unwrap();
        std::fs::remove_file(work.join("my file.txt")).unwrap();
        std::fs::write(work.join("we\"ird.txt"), "x\ny\n").unwrap();
        std::fs::write(work.join("my blob.bin"), [0u8, 9, 9, 0, 7]).unwrap();
        git.run_or_bail(&["add", "-A"], Some(&work)).unwrap();
        git.run_or_bail(&["commit", "-qm", "change"], Some(&work))
            .unwrap();

        (dir, work)
    }

    /// The row `compute_same_repo_diff` is handed. Only the two branch names
    /// and the absent head SHA matter here — with no `head_sha` the diff is
    /// taken from `refs/heads/<head>`, which is what the fixture builds.
    fn pull_request_row(base: &str, head: &str) -> PullRequest {
        let now = chrono::Utc::now();
        PullRequest {
            id: 1,
            repo_id: 1,
            number: 1,
            title: "awkward names".to_string(),
            body: None,
            state: "open".to_string(),
            is_draft: false,
            auto_merge_enabled: false,
            auto_merge_strategy: None,
            auto_merge_enabled_by_id: None,
            auto_merge_enabled_at: None,
            author_id: 1,
            reviewer_id: None,
            head_branch: head.to_string(),
            base_branch: base.to_string(),
            head_sha: None,
            merge_strategy: None,
            merge_commit_sha: None,
            base_sha: None,
            head_repo_id: None,
            head_is_external: false,
            ci_approved_sha: None,
            ci_approved_by: None,
            ci_approved_at: None,
            milestone_id: None,
            labels: None,
            created_at: now,
            updated_at: now,
            closed_at: None,
            merged_at: None,
            original_author: None,
            original_author_id: None,
            original_service: None,
            closing_issues: None,
        }
    }

    /// `card_c9ecf8644e12` — the defect as the reviewer meets it: the whole
    /// same-repo diff, numstat and patch text together, not the helper alone.
    ///
    /// Both files are listed either way; what the old reader lost was the
    /// patch, so the page showed a changed file with no line in it and nothing
    /// saying the diff had not been read to the end.
    #[test]
    fn every_changed_file_carries_its_patch_whatever_its_name() {
        let (_dir, work) = repo_with_awkwardly_named_changes();

        let diff = compute_same_repo_diff(&work, &pull_request_row("main", "feature"))
            .expect("the fixture repository must diff");

        let listed: Vec<&str> = diff
            .files_changed
            .iter()
            .map(|file| file.path.as_str())
            .collect();
        assert_eq!(diff.files_changed.len(), 3, "listed: {listed:?}");

        for file in &diff.files_changed {
            assert!(
                file.patch.is_some() && !file.lines.is_empty(),
                "'{}' is listed as changed but carries no patch: {file:?}",
                file.path
            );
        }

        let deleted = diff
            .files_changed
            .iter()
            .find(|file| file.path == "my file.txt")
            .unwrap_or_else(|| panic!("the deleted file must be listed, got {listed:?}"));
        assert!(
            deleted
                .lines
                .iter()
                .any(|line| line.kind == "deletion" && line.content == "a"),
            "the deleted file's own lines must be there: {:?}",
            deleted.lines
        );

        let quoted = diff
            .files_changed
            .iter()
            .find(|file| file.path == "we\"ird.txt")
            .unwrap_or_else(|| panic!("the quoted file must be listed, got {listed:?}"));
        assert!(
            quoted
                .lines
                .iter()
                .any(|line| line.kind == "addition" && line.content == "y"),
            "the quoted file's added line must be there: {:?}",
            quoted.lines
        );

        let binary = diff
            .files_changed
            .iter()
            .find(|file| file.path == "my blob.bin")
            .unwrap_or_else(|| panic!("the binary file must be listed, got {listed:?}"));
        assert!(
            binary
                .patch
                .as_deref()
                .is_some_and(|patch| patch.contains("Binary files")),
            "a binary entry names no path below its header, so the header is \
             the only thing that can key it: {binary:?}"
        );
    }

    #[allow(dead_code)]
    mod rust_source {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/support/rust_source.rs"
        ));
    }

    /// `main` → `feature`, where the feature commit renames a file and adds a
    /// line to it.
    ///
    /// This is the one change on which the two halves of the answer do not even
    /// agree about how many entries it has: the numstat walks the tree with
    /// `track_rewrites(None)` and sees a deletion plus an addition, while
    /// `git diff` used to be asked for rename detection and printed a single
    /// entry keyed by the new path.
    fn repo_with_a_renamed_and_edited_file() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();

        git.run_or_bail(&["init", "-q", "-b", "main", work.to_str().unwrap()], None)
            .unwrap();
        for args in [
            ["config", "user.name", "PR diff test"],
            ["config", "user.email", "prdiff@example.com"],
            ["config", "commit.gpgsign", "false"],
        ] {
            git.run_or_bail(&args, Some(&work)).unwrap();
        }

        std::fs::write(work.join("old.txt"), "one\ntwo\nthree\nfour\n").unwrap();
        git.run_or_bail(&["add", "-A"], Some(&work)).unwrap();
        git.run_or_bail(&["commit", "-qm", "base"], Some(&work))
            .unwrap();

        git.run_or_bail(&["checkout", "-q", "-b", "feature"], Some(&work))
            .unwrap();
        std::fs::rename(work.join("old.txt"), work.join("new.txt")).unwrap();
        std::fs::write(work.join("new.txt"), "one\ntwo\nthree\nfour\nfive\n").unwrap();
        git.run_or_bail(&["add", "-A"], Some(&work)).unwrap();
        git.run_or_bail(&["commit", "-qm", "rename and edit"], Some(&work))
            .unwrap();

        (dir, work)
    }

    /// `card_283b386e7091` — a renamed file made the answer disagree with
    /// itself, and neither half said so.
    ///
    /// The numstat listed both paths; the patch, read with rename detection on,
    /// carried a single entry under the new path. So the old path was published
    /// as a changed file with no patch and no lines, and the new path published
    /// a whole-file `+5` above a patch in which one line had been added.
    ///
    /// Both halves of the assertion matter and fail on different flags: the
    /// first catches the entry that lost its patch, the second the entry whose
    /// numbers stopped describing its own patch.
    #[test]
    fn a_renamed_file_is_counted_and_patched_by_one_model() {
        let (_dir, work) = repo_with_a_renamed_and_edited_file();

        let diff = compute_same_repo_diff(&work, &pull_request_row("main", "feature"))
            .expect("the fixture repository must diff");

        let listed: Vec<&str> = diff
            .files_changed
            .iter()
            .map(|file| file.path.as_str())
            .collect();
        assert_eq!(
            listed
                .iter()
                .copied()
                .collect::<std::collections::BTreeSet<_>>(),
            ["new.txt", "old.txt"].into_iter().collect(),
            "a rename counted without rewrite tracking is a deletion plus an addition"
        );

        // Every entry is judged before anything is reported, so one run names
        // both halves of the contradiction: the entry that lost its patch, and
        // the entry whose numbers stopped describing its own patch. An
        // assertion per entry would stop at whichever came first.
        let mut disagreements = Vec::new();
        for file in &diff.files_changed {
            if file.patch.is_none() || file.lines.is_empty() {
                disagreements.push(format!(
                    "'{}' is listed as changed but carries no patch",
                    file.path
                ));
                continue;
            }
            let counted =
                |kind: &str| file.lines.iter().filter(|line| line.kind == kind).count() as i64;
            let shown = (counted("addition"), counted("deletion"));
            if shown != (file.additions, file.deletions) {
                disagreements.push(format!(
                    "'{}' reports +{} -{} over a patch showing +{} -{}",
                    file.path, file.additions, file.deletions, shown.0, shown.1
                ));
            }
        }
        assert!(
            disagreements.is_empty(),
            "the two halves of the diff describe different changes: {disagreements:?}"
        );
    }

    /// `main` → `feature`, where the feature commit deletes a line that opens
    /// with `--` and adds one that opens with `++`.
    ///
    /// A `.sql` migration is the least contrived carrier there is: `--` opens a
    /// comment in SQL, and this repository ships `.sql` files. Git prints the
    /// deletion as `--- sql comment` and the addition as `+++ counter`, which
    /// is what a reader looking for `---` / `+++` labels mistakes for
    /// structure.
    fn repo_with_a_dash_dash_line(root: &std::path::Path) -> std::path::PathBuf {
        let work = root.join("work");
        let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();

        git.run_or_bail(&["init", "-q", "-b", "main", work.to_str().unwrap()], None)
            .unwrap();
        for args in [
            ["config", "user.name", "PR diff test"],
            ["config", "user.email", "prdiff@example.com"],
            ["config", "commit.gpgsign", "false"],
        ] {
            git.run_or_bail(&args, Some(&work)).unwrap();
        }

        std::fs::write(work.join("migr.sql"), "-- sql comment\nkeep\ntail\n").unwrap();
        git.run_or_bail(&["add", "-A"], Some(&work)).unwrap();
        git.run_or_bail(&["commit", "-qm", "base"], Some(&work))
            .unwrap();

        git.run_or_bail(&["checkout", "-q", "-b", "feature"], Some(&work))
            .unwrap();
        std::fs::write(work.join("migr.sql"), "keep\n++ counter\ntail\n").unwrap();
        git.run_or_bail(&["add", "-A"], Some(&work)).unwrap();
        git.run_or_bail(&["commit", "-qm", "drop the comment"], Some(&work))
            .unwrap();

        work
    }

    /// `card_aab572c59c7b` — a changed line that spells a diff label is still a
    /// changed line, and the numbers after it belong to the lines that carry
    /// them.
    ///
    /// The number is not cosmetic: a review comment is stored against
    /// `old_line` / `new_line`, so a hunk shifted by one files every comment
    /// below it against the wrong line.
    #[test]
    fn a_changed_line_that_spells_a_diff_label_is_still_a_changed_line() {
        let dir = tempfile::tempdir().unwrap();
        let work = repo_with_a_dash_dash_line(dir.path());

        let diff = compute_same_repo_diff(&work, &pull_request_row("main", "feature"))
            .expect("the fixture repository must diff");
        let file = diff
            .files_changed
            .iter()
            .find(|file| file.path == "migr.sql")
            .expect("the changed file must be listed");
        let at = |kind: &str, content: &str| {
            file.lines
                .iter()
                .find(|line| line.kind == kind && line.content == content)
                .unwrap_or_else(|| panic!("no {kind} '{content}' in {:?}", file.lines))
        };

        let deleted = at("deletion", "-- sql comment");
        assert_eq!(deleted.old_line, Some(1), "{deleted:?}");
        let added = at("addition", "++ counter");
        assert_eq!(added.new_line, Some(2), "{added:?}");

        // The line after both of them is where a lost `-`/`+` shows up as a
        // wrong number rather than as a missing line.
        let tail = at("context", "tail");
        assert_eq!(
            (tail.old_line, tail.new_line),
            (Some(3), Some(3)),
            "the numbers after a label-shaped change are off: {:?}",
            file.lines
        );

        let counted =
            |kind: &str| file.lines.iter().filter(|line| line.kind == kind).count() as i64;
        assert_eq!(
            (counted("addition"), counted("deletion")),
            (file.additions, file.deletions),
            "a line read as structure drops out of its own file's count: {:?}",
            file.lines
        );
    }

    /// `main` → `feature`, where the base moves on AFTER the branch point.
    ///
    /// That is the ordinary life of an open pull request: while the branch sits
    /// under review, someone else lands a commit on `main`. `base_only.txt` is
    /// that commit — a file this pull request never touched, and one the head
    /// does not have, so a diff taken against the base TIP reports it as a
    /// deletion the head is innocent of.
    fn repo_whose_base_moved_on(root: &std::path::Path) -> std::path::PathBuf {
        let work = root.join("work");
        let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();

        git.run_or_bail(&["init", "-q", "-b", "main", work.to_str().unwrap()], None)
            .unwrap();
        for args in [
            ["config", "user.name", "PR diff test"],
            ["config", "user.email", "prdiff@example.com"],
            ["config", "commit.gpgsign", "false"],
        ] {
            git.run_or_bail(&args, Some(&work)).unwrap();
        }

        std::fs::write(work.join("shared.txt"), "one\ntwo\n").unwrap();
        git.run_or_bail(&["add", "-A"], Some(&work)).unwrap();
        git.run_or_bail(&["commit", "-qm", "base"], Some(&work))
            .unwrap();

        git.run_or_bail(&["checkout", "-q", "-b", "feature"], Some(&work))
            .unwrap();
        std::fs::write(work.join("shared.txt"), "one\ntwo\nthree\n").unwrap();
        git.run_or_bail(&["add", "-A"], Some(&work)).unwrap();
        git.run_or_bail(
            &["commit", "-qm", "the change this pull request is"],
            Some(&work),
        )
        .unwrap();

        git.run_or_bail(&["checkout", "-q", "main"], Some(&work))
            .unwrap();
        std::fs::write(work.join("base_only.txt"), "landed on main meanwhile\n").unwrap();
        git.run_or_bail(&["add", "-A"], Some(&work)).unwrap();
        git.run_or_bail(&["commit", "-qm", "somebody else's work"], Some(&work))
            .unwrap();

        work
    }

    /// `card_dd105a36fc64` — a pull request answers for what it changes, not
    /// for what the base did after it branched off.
    ///
    /// The numstat half used to be walked from the base TIP (two-dot) while the
    /// patch half was read as `base...head` (three-dot, from the merge base),
    /// so `base_only.txt` was published as a `deleted` file with `patch: null`
    /// and its line counted into `stats` — a file the reviewer is being shown
    /// as part of a pull request that never touched it.
    #[test]
    fn a_base_that_moved_on_is_not_part_of_the_pull_request() {
        let dir = tempfile::tempdir().unwrap();
        let work = repo_whose_base_moved_on(dir.path());

        // The detector from `card_3645e5c278da` is the second half of this
        // test: on the defect the two halves name different files, so a run
        // that is right must also be a run that is silent.
        let (diff, rendered) = {
            let (logs, _guard) = crate::test_support::CapturedLogs::capture();
            let diff = compute_same_repo_diff(&work, &pull_request_row("main", "feature"))
                .expect("the fixture repository must diff");
            (diff, logs.rendered())
        };

        let listed: Vec<&str> = diff
            .files_changed
            .iter()
            .map(|file| file.path.as_str())
            .collect();
        assert_eq!(
            listed,
            vec!["shared.txt"],
            "only the file the pull request changed belongs in its diff"
        );
        assert_eq!(
            (
                diff.stats.total_additions,
                diff.stats.total_deletions,
                diff.stats.files_changed
            ),
            (1, 0, 1),
            "the totals count the pull request's own lines: {:?}",
            diff.stats
        );

        let file = &diff.files_changed[0];
        assert!(
            file.patch.is_some()
                && file
                    .lines
                    .iter()
                    .any(|line| line.kind == "addition" && line.content == "three"),
            "the one changed file still carries its own patch: {file:?}"
        );
        assert!(
            rendered.is_empty(),
            "the two halves must name the same files, so nothing warns: {rendered}"
        );
    }

    /// `card_dd105a36fc64` — the census beside the behavioural test above, and
    /// the fork path's only cover: both diff paths take the two revisions they
    /// read from ONE resolver, instead of each spelling a range of its own.
    #[test]
    fn both_diff_paths_take_their_two_revisions_from_one_place() {
        let source = include_str!("service.rs");

        for function in ["diff_between", "compute_cross_repo_diff"] {
            assert_eq!(
                rust_source::production_function_call_sites(
                    source,
                    function,
                    &["plombir_git_diff_revs"]
                )
                .len(),
                1,
                "`{function}` no longer resolves its revisions through \
                 `plombir_git_diff_revs`, so the range of its numstat half is chosen \
                 independently of its patch half's again — see card_dd105a36fc64"
            );
        }
    }

    /// The census the behavioural test above cannot carry: it exercises the
    /// same-repo path only, and a fork pull request takes the other one.
    ///
    /// What it pins is that there is ONE reader, and that the reader builds ONE
    /// argv. The flags inside it are the behavioural tests' job — and because
    /// both paths read through that same function, pinning it once covers the
    /// fork path too. Each half asserts a presence, not only an absence, so a
    /// census that stopped finding the functions would not report success about
    /// code it never read.
    #[test]
    fn both_diff_paths_read_their_patch_under_one_rename_model() {
        let source = include_str!("service.rs");

        for function in ["diff_between", "compute_cross_repo_diff"] {
            assert_eq!(
                rust_source::production_function_call_sites(
                    source,
                    function,
                    &["plombir_git_patch_text"]
                )
                .len(),
                1,
                "`{function}` no longer reads its patch through `plombir_git_patch_text`, \
                 so the rename model of its patch half is chosen independently of the \
                 numstat's again — see card_283b386e7091"
            );
        }

        assert_eq!(
            rust_source::production_function_call_sites(
                source,
                "plombir_git_patch_text",
                &["plombir_git_patch_argv"]
            )
            .len(),
            1,
            "`plombir_git_patch_text` no longer builds its argv through \
             `plombir_git_patch_argv` — either it was reverted, or this census has \
             stopped reading the function"
        );
    }

    /// The patch half of a pull-request diff must be a decision of Plombir Git's,
    /// the same way the numstat half already is.
    ///
    /// The behavioural cover is
    /// `diff_configuration_ownership_tests::the_patch_half_is_counted_the_way_the_numstat_half_is`,
    /// which drives `plombir_git_patch_text` itself. What this adds is naming the
    /// two decisions behind it: running under Plombir Git's git configuration
    /// instead of a bare gateway, and deriving the stated algorithm from
    /// `plombir_git_diff_algorithm` instead of spelling `myers` a second time.
    #[test]
    fn the_patch_half_states_the_configuration_it_is_read_under() {
        let source = include_str!("service.rs");

        assert_eq!(
            rust_source::production_function_call_sites(
                source,
                "plombir_git_patch_text",
                &["rg_git::invocation::local"]
            )
            .len(),
            1,
            "`plombir_git_patch_text` no longer states the configuration it reads the patch \
             under — either it was reverted, or this census has stopped reading the function"
        );
        assert!(
            rust_source::production_function_call_sites(
                source,
                "plombir_git_patch_text",
                &["gateway.run", "gateway.run_with_env", "gateway.run_bounded"]
            )
            .is_empty(),
            "`plombir_git_patch_text` runs git straight off the gateway again, so the patch \
             half is read under whatever the installed git defaults to — see card_4a21d30afb9a"
        );
        assert_eq!(
            rust_source::production_function_call_sites(
                source,
                "plombir_git_patch_argv",
                &["plombir_git_diff_algorithm_setting"]
            )
            .len(),
            1,
            "the patch argv no longer states its diff algorithm, so the patch under the \
             numbers is counted with a different algorithm than the numbers — see \
             card_4a21d30afb9a"
        );
        assert_eq!(
            rust_source::production_function_call_sites(
                source,
                "plombir_git_diff_algorithm_setting",
                &["plombir_git_diff_algorithm"]
            )
            .len(),
            1,
            "the CLI half's diff algorithm is no longer derived from \
             `plombir_git_diff_algorithm`, so the two halves of one answer can drift apart \
             again — see card_4a21d30afb9a"
        );
    }
}

/// `card_25afc5bcc044` — the number of lines a pull request adds and removes
/// must be a property of Plombir Git, not of the machine the instance runs on.
///
/// A diff algorithm looks like a rendering preference and is not one here:
/// Myers and Histogram genuinely disagree about *how many* lines changed, and
/// that count is what a reviewer reads on the pull request page and what the
/// API answers. Two instances of Plombir Git must not report different numbers
/// for the same pull request, and neither must say so.
///
/// Two placements reach the algorithm, and a different mechanism denies each,
/// so each gets its own test:
///
/// * the host's `/etc/gitconfig`, `~/.gitconfig` and `GIT_*` are denied by
///   opening through `rg_git::repository::open`;
/// * `diff.algorithm` written into the repository's own `.git/config` — which
///   is loaded at every permission level, so an isolated open cannot filter it
///   out — is denied by [`super::plombir_git_diff_algorithm`] stating the answer.
///
/// Each test counts its fixture twice: once the way Plombir Git counts now,
/// through [`super::gix_diff_numstat`] itself, and once the way it counted
/// before the fix ([`numstat_before_the_fix`], which asks the opened repository
/// for its algorithm the way `diff_resource_cache` used to be left to). That
/// second half is what proves the planted configuration genuinely reaches a
/// line count — without it, "the numbers did not move" would be just as true
/// of a probe that missed its target.
#[cfg(test)]
mod diff_configuration_ownership_tests {
    use super::merge_configuration_ownership_tests::{git, init_fixture, plant_repository_config};
    use std::path::{Path, PathBuf};

    #[allow(dead_code)]
    mod rust_source {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/support/rust_source.rs"
        ));
    }

    /// Marks the child process spawned by
    /// [`the_numstat_ignores_the_hosts_git_configuration`]; also its only input.
    const HOSTILE_HOST_CONFIG_CHILD: &str = "PLOMBIR_GIT_TEST_HOSTILE_DIFF_CONFIG";

    /// The knob the card names, in whichever file it is planted. `histogram` is
    /// a real answer an operator might prefer for their own reading — it is
    /// git's own recommendation for readable hunks — which is exactly why it
    /// must not follow them into other people's pull requests.
    const HOSTILE_DIFF_CONFIG: &str = "[diff]\n\talgorithm = histogram\n";

    /// The driver name the host-configuration test binds `counts.txt` to
    /// through a global attributes file.
    const HOSTILE_DRIVER: &str = "plombir-git-host-probe";

    /// What the repository's own configuration decides about the *patch* half if
    /// nobody states otherwise: the algorithm its hunks are computed with, and
    /// whether the `a/` / `b/` pair the reader parses is printed at all.
    const HOSTILE_PATCH_CONFIG: &str = "[diff]\n\talgorithm = histogram\n\tnoprefix = true\n";

    /// The two branches every test here reads between.
    const BASE_REV: &str = "refs/heads/main";
    const HEAD_REV: &str = "refs/heads/feature";

    /// What the fixture below counts as under Myers, i.e. what Plombir Git must
    /// answer whatever the host or the repository prefers: two lines added, two
    /// removed.
    const MYERS_NUMSTAT: (i64, i64) = (2, 2);

    /// And under Histogram, which is not a rounding difference: twice as many
    /// lines on both sides of the same six-line file.
    const HISTOGRAM_NUMSTAT: (i64, i64) = (4, 4);

    /// And what the host's `diff.<name>.binary` driver turns the same change
    /// into: a pull request that changed nothing. `gix` answers `None` for a
    /// blob a driver declared binary, and a zero numstat is the honest report
    /// for that — which is what makes this the quietest way for a host to
    /// rewrite what a reviewer sees.
    const SILENCED_NUMSTAT: (i64, i64) = (0, 0);

    /// A repository whose single changed file makes the two algorithms
    /// disagree.
    ///
    /// Six lines drawn from three repeated tokens. Myers minimises the edit
    /// script and finds the two-line change; Histogram optimises for
    /// human-readable hunks instead and reports four lines on each side.
    /// Measured on `gix-imara-diff 0.2.2`, and reproduced by `git 2.43.0`'s own
    /// `git diff --numstat --diff-algorithm=…`, which agrees with both.
    fn algorithm_sensitive_fixture(root: &Path) -> PathBuf {
        algorithm_sensitive_fixture_with_attributes(root, None)
    }

    fn algorithm_sensitive_fixture_with_attributes(
        root: &Path,
        attributes: Option<&str>,
    ) -> PathBuf {
        let worktree = init_fixture(root);
        let file = worktree.join("counts.txt");

        std::fs::write(&file, "alpha\nalpha\nbeta\nalpha\nbeta\ngamma\n").expect("base blob");
        if let Some(attributes) = attributes {
            std::fs::write(worktree.join(".gitattributes"), attributes)
                .expect("repository attributes");
        }
        git(&worktree, &["add", "-A"]);
        git(&worktree, &["commit", "-q", "-m", "base"]);

        git(&worktree, &["checkout", "-q", "-b", "feature"]);
        std::fs::write(&file, "alpha\ngamma\nalpha\nalpha\ngamma\nbeta\n").expect("head blob");
        git(&worktree, &["commit", "-q", "-am", "rearrange the lines"]);
        git(&worktree, &["checkout", "-q", "main"]);

        worktree
    }

    /// The count as Plombir Git produces it: the production function, opening the
    /// repository and stating its algorithm for itself.
    fn numstat_plombir_git_way(worktree: &Path) -> (i64, i64) {
        let (_files, stats) = super::gix_diff_numstat(
            worktree,
            "refs/heads/main".to_string(),
            "refs/heads/feature".to_string(),
        )
        .expect("Plombir Git counts this fixture");
        (stats.total_additions, stats.total_deletions)
    }

    /// The count as Plombir Git produced it before `card_25afc5bcc044`: the same
    /// walk, with the blob platform left holding the algorithm
    /// `diff_resource_cache` read out of the repository's configuration.
    ///
    /// Which configuration that is depends on how the caller opened the
    /// repository, and that is the point — the two tests below hand this the
    /// same function opened two different ways.
    fn numstat_before_the_fix(repo: &gix::Repository) -> anyhow::Result<(i64, i64)> {
        let old_tree = repo
            .rev_parse_single("refs/heads/main")?
            .object()?
            .peel_to_tree()?;
        let new_tree = repo
            .rev_parse_single("refs/heads/feature")?
            .object()?
            .peel_to_tree()?;

        let mut resource_cache = repo.diff_resource_cache(
            gix::diff::blob::pipeline::Mode::ToGit,
            gix::diff::blob::pipeline::WorktreeRoots::default(),
        )?;
        let mut platform = old_tree.changes()?;
        platform.options(|options| {
            options.track_rewrites(None);
        });

        let mut counts = (0i64, 0i64);
        {
            let sink = &mut counts;
            platform
                .for_each_to_obtain_tree(
                    &new_tree,
                    |change| -> gix::Result<std::ops::ControlFlow<()>> {
                        // The fixture keeps its one file at the repository root,
                        // so no directory entry ever reaches this closure.
                        if let Some(stats) = change.diff(&mut resource_cache)?.line_counts()? {
                            sink.0 += stats.insertions as i64;
                            sink.1 += stats.removals as i64;
                        }
                        Ok(std::ops::ControlFlow::Continue(()))
                    },
                )
                .map_err(anyhow::Error::from)?;
        }
        Ok(counts)
    }

    /// The patch as Plombir Git reads it now, split back into the per-file
    /// entries `attach_patches` keys by path and counted line by line — the same
    /// two readers the API answer is built from, so what this measures is what a
    /// reviewer is shown above and below the numbers.
    fn patch_numstat(patch: &str) -> (i64, i64) {
        let entries = super::split_unified_diff(patch);
        let entry = entries.get("counts.txt").unwrap_or_else(|| {
            panic!("the patch names no `counts.txt` entry; it names {:?}", {
                let mut named: Vec<&String> = entries.keys().collect();
                named.sort();
                named
            })
        });
        let lines = super::parse_diff_lines(entry);
        let counted = |kind: &str| lines.iter().filter(|line| line.kind == kind).count() as i64;
        (counted("addition"), counted("deletion"))
    }

    /// The whole of the patch a pull request is built from.
    fn published_patch(worktree: &Path) -> anyhow::Result<String> {
        let patch = super::plombir_git_patch_text(
            worktree,
            BASE_REV,
            HEAD_REV,
            &[],
            Vec::new(),
            |patch: &mut Vec<u8>, bytes| {
                patch.extend_from_slice(bytes);
                std::ops::ControlFlow::Continue(())
            },
        )?;
        Ok(String::from_utf8_lossy(&patch).into_owned())
    }

    /// The reader has enough of a patch that git, on its own, failed to finish:
    /// the failure is git's and is told, whatever the reader had in mind.
    #[test]
    fn git_that_failed_is_an_error_even_to_a_reader_that_has_enough() {
        let dir = tempfile::tempdir().expect("fixture directory");
        let worktree = init_fixture(dir.path());
        for (branch, content) in [("main", "before\n"), ("feature", "after\n")] {
            if branch != "main" {
                git(&worktree, &["checkout", "-q", "-b", branch]);
            }
            for file in ["a.txt", "b.txt"] {
                std::fs::write(worktree.join(file), format!("{file} {content}")).expect("a blob");
            }
            git(&worktree, &["add", "-A"]);
            git(&worktree, &["commit", "-q", "-m", branch]);
        }
        let lost = rg_git::cli_gateway::global_gateway()
            .as_ref()
            .expect("git gateway must initialize")
            .run(&["rev-parse", "feature:b.txt"], Some(&worktree))
            .expect("git must run")
            .stdout_str();
        let (directory, file) = lost.trim().split_at(2);
        std::fs::remove_file(worktree.join(".git/objects").join(directory).join(file))
            .expect("the blob is a loose object");

        let error = super::plombir_git_patch_text(
            &worktree,
            "main",
            "feature",
            &[],
            Vec::new(),
            |patch: &mut Vec<u8>, bytes| {
                patch.extend_from_slice(bytes);
                // Git writes what it has as it fails; let it get there.
                std::thread::sleep(std::time::Duration::from_secs(1));
                std::ops::ControlFlow::Break(())
            },
        )
        .map(|patch| String::from_utf8_lossy(&patch).into_owned())
        .expect_err("git could not read a blob");
        assert!(format!("{error:#}").contains("unable to read"), "{error:#}");
    }

    /// Run one patch argv straight off the gateway, with nothing else stated.
    ///
    /// The gateway disarms the host's environment whatever it is handed, which
    /// is why every probe here plants its configuration in the repository
    /// instead: that is the placement neither half of the disarming reaches.
    fn patch_off_the_bare_gateway(worktree: &Path, argv: &[&str]) -> String {
        let git = rg_git::cli_gateway::global_gateway()
            .as_ref()
            .expect("git gateway must initialize");
        let output = git.run(argv, Some(worktree)).expect("git diff must run");
        assert!(
            output.success(),
            "git {argv:?} could not read the fixture: {}",
            output.stderr_str()
        );
        output.stdout_str()
    }

    /// The patch as Plombir Git read it before the fix: the argv as it was, run
    /// straight off the gateway.
    fn patch_the_old_way(worktree: &Path) -> String {
        patch_off_the_bare_gateway(
            worktree,
            &[
                "-c",
                "core.quotePath=false",
                "diff",
                "--no-ext-diff",
                "--no-renames",
                BASE_REV,
                HEAD_REV,
            ],
        )
    }

    /// The patch as [`super::plombir_git_patch_argv`] states it and *nothing else*
    /// does: the same argv, run without the invocation policy wrapped around it
    /// in production.
    ///
    /// A fixture where the second layer is absent by construction. Production
    /// states its diff algorithm twice — once in the argv, once through
    /// `rg_git::invocation::local`'s owned settings — and two layers of one fix
    /// cover for each other: dropping either one on its own leaves the answer
    /// right, so a probe that only drives the production reader reports a
    /// working fix about a half that no longer works.
    fn patch_from_the_argv_alone(worktree: &Path) -> String {
        patch_off_the_bare_gateway(worktree, &super::plombir_git_patch_argv(BASE_REV, HEAD_REV))
    }

    /// `card_4a21d30afb9a` — the numbers and the patch under them are two halves
    /// of ONE answer, and they must be computed by the same algorithm.
    ///
    /// The numstat half states its own since `card_25afc5bcc044`; the patch half
    /// is read from the `git` binary, and `git diff` asks `diff.algorithm` too.
    /// On the fixture where Myers and Histogram disagree, that made a pull
    /// request report "+2 −2" above a patch holding four added lines — one
    /// answer contradicting itself, which is worse than the two halves having
    /// been wrong together.
    ///
    /// Both halves of the pair are asserted: the planted configuration has to
    /// reach the old reader, or "the numbers did not move" would be just as true
    /// of a probe that missed. The `a/` / `b/` pair is checked alongside the
    /// counts because `diff.noprefix` is planted with the algorithm: it is what
    /// [`super::split_unified_diff`] parses, and a top-level file named `b`
    /// would lose its patch entirely without it.
    #[test]
    fn the_patch_half_is_counted_the_way_the_numstat_half_is() {
        let dir = tempfile::tempdir().expect("fixture directory");
        let worktree = algorithm_sensitive_fixture(dir.path());
        plant_repository_config(&worktree, HOSTILE_PATCH_CONFIG);

        let control = patch_the_old_way(&worktree);
        assert_eq!(
            patch_numstat(&control),
            HISTOGRAM_NUMSTAT,
            "the planted repository configuration never reached the patch, so this test \
             would stay green with the bug in place"
        );
        assert!(
            !control.contains("diff --git a/counts.txt b/counts.txt"),
            "the planted `diff.noprefix` never reached the patch header, so the prefix \
             half of this test proves nothing:\n{control}"
        );

        let stated = patch_from_the_argv_alone(&worktree);
        assert_eq!(
            patch_numstat(&stated),
            MYERS_NUMSTAT,
            "the patch argv does not state its diff algorithm on its own — it is riding on \
             `rg_git::invocation::local`'s copy, and the two halves of this answer are one \
             edit in another crate away from disagreeing again:\n{stated}"
        );
        assert!(
            stated.contains("diff --git a/counts.txt b/counts.txt"),
            "the patch argv does not state its path prefixes on its own:\n{stated}"
        );

        let patch = published_patch(&worktree).expect("Plombir Git reads this fixture");
        assert_eq!(
            patch_numstat(&patch),
            MYERS_NUMSTAT,
            "`diff.algorithm` written into the repository configuration changed the patch a \
             pull request publishes:\n{patch}"
        );
        assert_eq!(
            patch_numstat(&patch),
            numstat_plombir_git_way(&worktree),
            "the two halves of one pull-request diff disagree: the numbers say one thing and \
             the patch printed under them says another:\n{patch}"
        );
        assert!(
            patch.contains("diff --git a/counts.txt b/counts.txt"),
            "the patch header lost its `a/` / `b/` pair, which is what the reader that keys \
             a patch to its file parses:\n{patch}"
        );
    }

    /// The other half of the patch reader's policy, and the one the stated argv
    /// cannot carry: the settings [`rg_git::invocation::local`] owns.
    ///
    /// `core.attributesFile` names an attributes file outside the repository's
    /// content, and the repository's own `.git/config` can point it anywhere. An
    /// attributes line declaring the changed file `-diff` turns the whole patch
    /// into `Binary files … differ`: a pull request that changed four lines,
    /// published as a patch showing nothing. `invocation::local` denies it by
    /// stating `core.attributesFile=/dev/null`, and the in-tree
    /// `.gitattributes` — which is the user's own content, and which both halves
    /// read — is left alone.
    ///
    /// Planted in the repository rather than the environment on purpose — the
    /// gateway disarms the environment for every child it spawns, so the
    /// control half of this pair would not bite there.
    #[test]
    fn the_patch_half_is_read_under_plombir_git_own_git_configuration() {
        let dir = tempfile::tempdir().expect("fixture directory");
        let worktree = algorithm_sensitive_fixture(dir.path());
        let attributes = dir.path().join("repository-gitattributes");
        std::fs::write(&attributes, "counts.txt -diff\n").expect("attributes file");
        plant_repository_config(
            &worktree,
            &format!("[core]\n\tattributesFile = {}\n", attributes.display()),
        );

        let control = patch_the_old_way(&worktree);
        assert!(
            control.contains("Binary files"),
            "the attributes file the repository configuration names never reached the patch, \
             so this test would stay green with the bug in place:\n{control}"
        );

        let patch = published_patch(&worktree).expect("Plombir Git reads this fixture");
        assert!(
            !patch.contains("Binary files"),
            "a `core.attributesFile` written into the repository configuration silenced the \
             patch a pull request publishes:\n{patch}"
        );
        assert_eq!(
            patch_numstat(&patch),
            MYERS_NUMSTAT,
            "the patch Plombir Git publishes stopped counting the lines the change really \
             has:\n{patch}"
        );

        assert_eq!(
            numstat_plombir_git_way(&worktree),
            MYERS_NUMSTAT,
            "a `core.attributesFile` named by repository configuration silenced the numstat \
             half of a pull request"
        );
    }

    #[test]
    fn in_tree_attributes_remain_part_of_the_numstat_contract() {
        let dir = tempfile::tempdir().expect("fixture directory");
        let worktree =
            algorithm_sensitive_fixture_with_attributes(dir.path(), Some("counts.txt -diff\n"));

        assert_eq!(
            numstat_plombir_git_way(&worktree),
            SILENCED_NUMSTAT,
            "the owned resource cache stopped reading committed `.gitattributes`"
        );
    }

    #[test]
    fn repository_diff_drivers_cannot_silence_numstat() {
        const REPOSITORY_DRIVER: &str = "plombir-git-repository-probe";

        let dir = tempfile::tempdir().expect("fixture directory");
        let worktree = algorithm_sensitive_fixture_with_attributes(
            dir.path(),
            Some("counts.txt diff=plombir-git-repository-probe\n"),
        );
        plant_repository_config(
            &worktree,
            &format!("[diff \"{REPOSITORY_DRIVER}\"]\n\tbinary = true\n"),
        );

        let repo = rg_git::repository::open(&worktree).expect("open the fixture");
        assert_eq!(
            numstat_before_the_fix(&repo).expect("the old way reads the driver"),
            SILENCED_NUMSTAT,
            "the repository driver never reached the old resource cache, so this test has no \
             teeth"
        );
        assert_eq!(
            numstat_plombir_git_way(&worktree),
            MYERS_NUMSTAT,
            "a `diff.<name>.binary` driver from repository configuration silenced numstat"
        );
    }

    #[test]
    fn repository_big_file_threshold_cannot_silence_numstat() {
        let dir = tempfile::tempdir().expect("fixture directory");
        let worktree = algorithm_sensitive_fixture(dir.path());
        plant_repository_config(&worktree, "[core]\n\tbigFileThreshold = 1\n");

        let repo = rg_git::repository::open(&worktree).expect("open the fixture");
        assert_eq!(
            numstat_before_the_fix(&repo).expect("the old way reads the threshold"),
            SILENCED_NUMSTAT,
            "the repository threshold never reached the old resource cache, so this test has \
             no teeth"
        );
        assert_eq!(
            numstat_plombir_git_way(&worktree),
            MYERS_NUMSTAT,
            "a `core.bigFileThreshold` from repository configuration silenced numstat"
        );
    }

    /// Configuration inside the repository Plombir Git opened is the placement an
    /// isolated open does *not* cover — repository-local config is loaded at
    /// every permission level — so here the stated algorithm, and only the
    /// stated algorithm, has to hold.
    #[test]
    fn the_numstat_algorithm_comes_from_plombir_git_not_from_the_repository_configuration() {
        let dir = tempfile::tempdir().expect("fixture directory");
        let worktree = algorithm_sensitive_fixture(dir.path());
        plant_repository_config(&worktree, HOSTILE_DIFF_CONFIG);

        let repo = rg_git::repository::open(&worktree).expect("open the fixture");
        assert_eq!(
            numstat_before_the_fix(&repo).expect("the old way still counts"),
            HISTOGRAM_NUMSTAT,
            "the planted `diff.algorithm = histogram` never reached the line count, so this \
             test would stay green with the bug in place"
        );
        assert_eq!(
            numstat_plombir_git_way(&worktree),
            MYERS_NUMSTAT,
            "diff.algorithm written into the repository configuration changed the numbers a \
             pull request reports"
        );
    }

    /// The half the isolated open is responsible for, and it still has its own
    /// teeth after the pin: a `diff` driver reaches *past*
    /// [`super::plombir_git_diff_algorithm`], because `gix` lets a driver named by
    /// an attribute override the platform's algorithm — and `diff.<name>.binary`
    /// overrides the line count altogether. The host can name one through
    /// `core.attributesFile`, which is a global attributes file and therefore a
    /// source only an isolated open drops. Planted here, it turns a six-line
    /// file that gained and lost two lines into a pull request that reports no
    /// changed lines at all.
    ///
    /// The plain `diff.algorithm` the card names is planted alongside it, so
    /// this test answers the card's own question — a host preferring `histogram`
    /// must not move the numbers — in the placement the card names.
    ///
    /// `/etc/gitconfig` and `~/.gitconfig` reach the process only through
    /// environment variables, and a test may not mutate those in place —
    /// `rust_sources_do_not_mutate_process_environment` forbids it, and a shared
    /// thread pool is why. So the count runs in a child process that inherits
    /// the planted variables honestly.
    #[test]
    fn the_numstat_ignores_the_hosts_git_configuration() {
        let dir = tempfile::tempdir().expect("host config directory");
        let attributes = dir.path().join("host-gitattributes");
        std::fs::write(&attributes, format!("counts.txt diff={HOSTILE_DRIVER}\n"))
            .expect("host attributes file");

        let hostile = format!(
            "{HOSTILE_DIFF_CONFIG}[core]\n\tattributesFile = {}\n[diff \"{HOSTILE_DRIVER}\"]\n\tbinary = true\n",
            attributes.display()
        );
        let system = dir.path().join("system-gitconfig");
        let global = dir.path().join("global-gitconfig");
        std::fs::write(&system, &hostile).expect("system config");
        std::fs::write(&global, &hostile).expect("global config");

        let executable = std::env::current_exe().expect("current test executable");
        let output = std::process::Command::new(executable)
            .env(HOSTILE_HOST_CONFIG_CHILD, "1")
            // `GIT_CONFIG_SYSTEM` stands in for `/etc/gitconfig`, which a test
            // cannot write; `GIT_CONFIG_NOSYSTEM=0` keeps that level switched on.
            .env("GIT_CONFIG_SYSTEM", &system)
            .env("GIT_CONFIG_NOSYSTEM", "0")
            .env("GIT_CONFIG_GLOBAL", &global)
            .args([
                "--exact",
                "pull_request::service::diff_configuration_ownership_tests::\
                 numstat_under_a_hostile_host_config_child",
                "--ignored",
                "--nocapture",
            ])
            .output()
            .expect("spawn the host-config child");

        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(
            output.status.success(),
            "host-config child failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );

        let reported = |key: &str| {
            stdout
                .lines()
                .find_map(|line| line.strip_prefix(key))
                .unwrap_or_else(|| {
                    panic!("child printed no `{key}` line:\nstdout:\n{stdout}\nstderr:\n{stderr}")
                })
                .trim()
                .to_owned()
        };
        let rendered = |counts: (i64, i64)| format!("{},{}", counts.0, counts.1);

        assert_eq!(
            reported("old-way="),
            rendered(SILENCED_NUMSTAT),
            "the planted host configuration never reached the line count, so this test would \
             stay green with the bug in place:\nstdout:\n{stdout}"
        );
        assert_eq!(
            reported("plombir-git="),
            rendered(MYERS_NUMSTAT),
            "the host's git configuration changed the numbers a pull request reports:\nstdout:\n\
             {stdout}"
        );
    }

    /// Driven only by [`the_numstat_ignores_the_hosts_git_configuration`], which
    /// is what supplies the planted environment. The early return keeps
    /// `--run-ignored all` honest instead of failing on a bare invocation.
    #[test]
    #[ignore = "spawned by the_numstat_ignores_the_hosts_git_configuration"]
    fn numstat_under_a_hostile_host_config_child() {
        if std::env::var_os(HOSTILE_HOST_CONFIG_CHILD).is_none() {
            return;
        }

        let dir = tempfile::tempdir().expect("child fixture directory");
        let worktree = algorithm_sensitive_fixture(dir.path());

        // A bare `gix::open` is what reaches the planted host configuration.
        match gix::open(&worktree)
            .map_err(anyhow::Error::from)
            .and_then(|repo| numstat_before_the_fix(&repo))
        {
            Ok((additions, deletions)) => println!("old-way={additions},{deletions}"),
            Err(error) => println!("old-way=failed: {error}"),
        }

        let (additions, deletions) = numstat_plombir_git_way(&worktree);
        println!("plombir-git={additions},{deletions}");
    }

    /// The behavioural tests drive the production function and redden for each
    /// imported configuration source, so this census is not what carries them.
    /// What it adds is naming the ownership chain: the numstat function opens
    /// through the isolated wrapper and constructs exactly one owned resource
    /// cache, while the helper — not the caller — states the algorithm.
    ///
    /// Read from the production view, so the `gix::open` that
    /// [`numstat_under_a_hostile_host_config_child`] deliberately keeps alive a
    /// few lines up cannot satisfy the census. Each half asserts a presence as
    /// well as an absence: a census that has stopped finding the function at all
    /// would otherwise report "no bare open here" about a function it never
    /// read.
    #[test]
    fn the_pull_request_numstat_opens_and_builds_one_owned_resource_cache() {
        let source = include_str!("service.rs");

        assert_eq!(
            rust_source::production_function_call_sites(
                source,
                "gix_diff_numstat",
                &["rg_git::repository::open"]
            )
            .len(),
            1,
            "`gix_diff_numstat` no longer opens the repository through \
             `rg_git::repository::open` — either it was reverted, or this census has stopped \
             reading the function"
        );
        assert!(
            rust_source::production_function_call_sites(source, "gix_diff_numstat", &["gix::open"])
                .is_empty(),
            "`gix_diff_numstat` opens the repository with a bare `gix::open`, which reads the \
             host's /etc/gitconfig, ~/.gitconfig and GIT_* — see card_25afc5bcc044"
        );
        // The tree-to-tree half builds the cache; the ref-taking wrapper and
        // the commit diff both reach it rather than building their own
        // (card_8c46bad6d61e).
        assert_eq!(
            rust_source::production_function_call_sites(
                source,
                "gix_tree_numstat",
                &["plombir_git_diff_resource_cache"]
            )
            .len(),
            1,
            "`gix_tree_numstat` no longer builds exactly one resource cache from Plombir Git's \
             own policy"
        );
        for caller in ["gix_diff_numstat", "commit_diff"] {
            assert!(
                rust_source::production_function_call_sites(
                    source,
                    caller,
                    &["plombir_git_diff_resource_cache", "diff_resource_cache"]
                )
                .is_empty(),
                "`{caller}` builds a resource cache of its own instead of going through \
                 `gix_tree_numstat`"
            );
            assert_eq!(
                rust_source::production_function_call_sites(source, caller, &["gix_tree_numstat"])
                    .len(),
                1,
                "`{caller}` no longer counts lines through `gix_tree_numstat`"
            );
        }
        assert_eq!(
            rust_source::production_function_call_sites(
                source,
                "commit_diff",
                &["rg_git::repository::open"]
            )
            .len(),
            1,
            "`commit_diff` no longer opens the repository through `rg_git::repository::open`"
        );
        assert!(
            rust_source::production_function_call_sites(source, "commit_diff", &["gix::open"])
                .is_empty(),
            "`commit_diff` opens the repository with a bare `gix::open`, which reads the host's \
             /etc/gitconfig, ~/.gitconfig and GIT_* — see card_25afc5bcc044"
        );
        assert_eq!(
            rust_source::production_function_call_sites(
                source,
                "plombir_git_diff_resource_cache",
                &["plombir_git_diff_algorithm"]
            )
            .len(),
            1,
            "the owned resource cache no longer states the algorithm its line counts are \
             computed with — see card_25afc5bcc044"
        );
        assert!(
            rust_source::production_function_call_sites(
                source,
                "plombir_git_diff_resource_cache",
                &["diff_resource_cache"]
            )
            .is_empty(),
            "the owned resource-cache helper delegates back to Repository::diff_resource_cache, \
             which imports repository configuration — see card_e9cd8e932a91"
        );
    }
}

// ── Merge ───────────────────────────────────────────────────────────────

/// Merge strategy for a PR.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MergeStrategy {
    Merge,
    Squash,
    Rebase,
}

impl MergeStrategy {
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "merge" => Ok(Self::Merge),
            "squash" => Ok(Self::Squash),
            "rebase" => Ok(Self::Rebase),
            _ => bail!("invalid merge strategy, use: merge, squash, rebase"),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Merge => "merge",
            Self::Squash => "squash",
            Self::Rebase => "rebase",
        }
    }
}

#[derive(Debug, serde::Serialize)]
pub struct AutoMergeOutcome {
    /// disabled / pending / merged
    pub status: String,
    pub reason: Option<String>,
    pub merge: Option<MergeResult>,
}

/// Refuse `seen`, the commit somebody says they looked at, unless it is a full
/// commit id: an abbreviation is not compared with anything.
fn require_full_commit_id(seen: &str) -> Result<()> {
    let hex = |byte: u8| matches!(byte, b'0'..=b'9' | b'a'..=b'f');
    if matches!(seen.len(), 40 | 64) && seen.bytes().all(hex) {
        return Ok(());
    }
    Err(crate::error::invalid_request(
        "the commit you have seen must be a full commit id in lower case",
    ))
}

/// The commit somebody consents to, where the current head is no substitute for
/// saying which.
pub(super) fn require_named_head(seen_head: Option<&str>) -> Result<&str> {
    let seen = seen_head.ok_or_else(|| {
        crate::error::invalid_request(
            "say which commit you have reviewed: send the `head_sha` of the pull request or of \
             its diff as `head_sha`",
        )
    })?;
    require_full_commit_id(seen)?;
    Ok(seen)
}

/// Refuse to act on `pr` for somebody who looked at `seen_head` when that is not
/// its head any more.
///
/// Who does not say what they looked at means the head there is, as on GitHub
/// and Gitea, whose clients leave it out. The caller has read that head by now,
/// and has to stay with it ([`check_same_head`]).
pub fn check_seen_head(pr: &PullRequest, seen_head: Option<&str>) -> Result<()> {
    let Some(seen) = seen_head else {
        return Ok(());
    };
    require_full_commit_id(seen)?;
    match pr.head_sha.as_deref() {
        Some(head) if head == seen => Ok(()),
        Some(_) => Err(crate::error::head_moved(
            "the pull request has new commits since the one you have seen; look at them and try \
             again",
        )),
        None => Err(crate::error::conflict(
            "the server has not recorded the head commit of this pull request yet",
        )),
    }
}

/// [`check_seen_head`] of a row read again on the way: `current` is the pull
/// request now, `asked` as the request found it. Without `seen_head` the request
/// is about the head of `asked`, however often its transaction starts again.
pub(super) fn check_same_head(
    current: &PullRequest,
    asked: &PullRequest,
    seen_head: Option<&str>,
) -> Result<()> {
    check_seen_head(current, seen_head)?;
    if seen_head.is_none() && current.head_sha != asked.head_sha {
        return Err(crate::error::head_moved(
            "the pull request got new commits in the meantime; look at them and try again",
        ));
    }
    Ok(())
}

/// Merge the pull request once its rules allow it. `seen_head` is the commit
/// `actor_id` looked at ([`check_same_head`]). It leaves the merge queue for that.
pub async fn enable_auto_merge(
    db: &DatabaseConnection,
    repo_root: &std::path::Path,
    repo_id: i64,
    number: i64,
    strategy: MergeStrategy,
    actor_id: i64,
    seen_head: Option<&str>,
) -> Result<PullRequest> {
    let pr = get_pr(db, repo_id, number).await?;
    let (updated, left_queue) = rg_db::contention::retry_transaction(
        "handoff PR from merge queue to auto-merge",
        || async {
            let transaction = db
                .begin()
                .await
                .context("db: begin merge-queue to auto-merge handoff")?;
            let sqlite = transaction.get_database_backend() == DatabaseBackend::Sqlite;

            // On SQLite this conditional UPDATE is intentionally first: even a
            // zero-row cancellation takes the writer slot before we inspect the
            // PR. PostgreSQL/MySQL instead lock the PR row first, which orders
            // this handoff against the enqueue direction without a global lock.
            let canceled_on_sqlite = if sqlite {
                rg_db::ops::merge_queue_ops::cancel_in_transaction(&transaction, pr.id).await?
            } else {
                None
            };
            let current = pull_request_ops::lock_by_id_for_update(&transaction, pr.id)
                .await?
                .ok_or_else(|| crate::error::not_found("pull request"))?;

            if current.state != "open" || current.was_merged() {
                return Err(crate::error::conflict(
                    "auto-merge can only be enabled for an open pull request",
                ));
            }
            if current.is_draft {
                return Err(crate::error::conflict(
                    "auto-merge cannot be enabled for a draft pull request",
                ));
            }
            check_same_head(&current, &pr, seen_head)?;

            let canceled = if sqlite {
                canceled_on_sqlite
            } else {
                rg_db::ops::merge_queue_ops::cancel_in_transaction(&transaction, current.id).await?
            };
            if canceled.is_none() {
                if let Some(entry) =
                    rg_db::ops::merge_queue_ops::find_by_pr_in_transaction(&transaction, current.id)
                        .await?
                {
                    if entry.status == "running" {
                        return Err(crate::error::conflict(
                            "cannot enable auto-merge while the merge queue is processing this PR",
                        ));
                    }
                    if entry.status == "queued" {
                        anyhow::bail!(
                            "db: queued merge-queue entry {} resisted ownership handoff for PR {}",
                            entry.id,
                            current.id
                        );
                    }
                }
            }

            let mut active: pull_request::ActiveModel = current.into();
            active.auto_merge_enabled = Set(true);
            active.auto_merge_strategy = Set(Some(strategy.as_str().to_string()));
            active.auto_merge_enabled_by_id = Set(Some(actor_id));
            active.auto_merge_enabled_at = Set(Some(Utc::now()));
            active.updated_at = Set(Utc::now());
            let updated = pull_request_ops::update_in_transaction(&transaction, active).await?;

            transaction
                .commit()
                .await
                .context("db: commit merge-queue to auto-merge handoff")?;
            Ok((updated, canceled))
        },
    )
    .await?;
    if let Some(entry) = left_queue {
        let details = serde_json::json!({});
        super::merge_queue::after_cancel(db, repo_root, &updated, &entry, Some(actor_id), details)
            .await;
    }
    if let Err(error) = rg_db::ops::pr_event_ops::record(
        db,
        updated.repo_id,
        updated.id,
        Some(actor_id),
        "auto_merge_enabled",
        None,
        serde_json::json!({"strategy": strategy.as_str()}),
    )
    .await
    {
        tracing::error!(
            repo_id = updated.repo_id,
            pr_id = updated.id,
            actor_id,
            event_type = "auto_merge_enabled",
            error = %format!("{error:#}"),
            "auto-merge was enabled, but its timeline event could not be recorded"
        );
    }
    Ok(updated)
}

pub async fn disable_auto_merge(
    db: &DatabaseConnection,
    repo_id: i64,
    number: i64,
    actor_id: i64,
) -> Result<PullRequest> {
    let pr = get_pr(db, repo_id, number).await?;
    let was_enabled = pr.auto_merge_enabled;
    let mut active: pull_request::ActiveModel = pr.into();
    active.auto_merge_enabled = Set(false);
    active.auto_merge_strategy = Set(None);
    active.auto_merge_enabled_by_id = Set(None);
    active.auto_merge_enabled_at = Set(None);
    active.updated_at = Set(Utc::now());
    let updated = pull_request_ops::update(db, active).await?;
    if was_enabled {
        if let Err(error) = rg_db::ops::pr_event_ops::record(
            db,
            updated.repo_id,
            updated.id,
            Some(actor_id),
            "auto_merge_disabled",
            None,
            serde_json::json!({}),
        )
        .await
        {
            tracing::error!(
                repo_id = updated.repo_id,
                pr_id = updated.id,
                actor_id,
                event_type = "auto_merge_disabled",
                error = %format!("{error:#}"),
                "auto-merge was disabled, but its timeline event could not be recorded"
            );
        }
    }
    Ok(updated)
}

/// Why a move of a pull request's head withdraws the merge consent people gave
/// it: the consent was for the head they saw, and this move was not made by
/// someone that consent can stand behind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnconsentedHeadMove {
    /// An agent run moved it (ADR-0001 D4, card_07ec0cf0c06a). A run's bot has
    /// write access, so the rule is keyed on the run.
    AgentRun { attempt_id: i64 },
    /// Someone who cannot write to the pull request's base repository moved
    /// it — a fork author pushing their own branch (card_103cc54294b1).
    /// `None` is a move no account is attributed to.
    WithoutBaseWriteAccess { pusher_id: Option<i64> },
}

impl UnconsentedHeadMove {
    /// The `reason` the timeline events carry, and what identifies the mover.
    pub fn details(self) -> serde_json::Value {
        match self {
            Self::AgentRun { attempt_id } => serde_json::json!({
                "reason": "agent_push",
                "agent_run_attempt_id": attempt_id,
            }),
            Self::WithoutBaseWriteAccess { pusher_id } => serde_json::json!({
                "reason": "push_without_write_access",
                "pusher_id": pusher_id,
            }),
        }
    }
}

/// What follows once the merge consent a person gave `pr` was withdrawn because
/// its head was moved by someone that consent does not cover
/// ([`UnconsentedHeadMove`]): the timeline event of each half, and the pipeline
/// and the ref of the merge group a canceled queue entry had.
///
/// The CI gate already refuses such a head until a person approves it — but
/// approving a head's CI is not approving its merge, and with the consent left
/// the old auto-merge would merge the new head the moment its CI is released.
/// GitHub's rule is the same: "auto-merge is disabled when someone without write
/// access pushes new changes to the head branch".
///
/// Best-effort: the withdrawal has committed together with the head.
pub(super) async fn after_consent_withdrawn(
    db: &DatabaseConnection,
    repo_root: &std::path::Path,
    pr: &PullRequest,
    cause: UnconsentedHeadMove,
    withdrawn: pull_request_ops::WithdrawnConsent,
) {
    if withdrawn.auto_merge {
        if let Err(error) = rg_db::ops::pr_event_ops::record(
            db,
            pr.repo_id,
            pr.id,
            None,
            "auto_merge_disabled",
            None,
            cause.details(),
        )
        .await
        {
            tracing::error!(
                pr_id = pr.id,
                error = %format!("{error:#}"),
                "auto-merge was disarmed with a head move, but its timeline event could not be recorded"
            );
        }
        tracing::info!(
            pr_id = pr.id,
            ?cause,
            "auto-merge disarmed: the head it was enabled for was moved without consent"
        );
    }
    if let Some(entry) = withdrawn.queue_entry {
        super::merge_queue::after_cancel(db, repo_root, pr, &entry, None, cause.details()).await;
    }
}

/// Why a move of `pr`'s head withdraws the merge consent given for the old head,
/// or `None` when it does not. `head_repo_id` is the repository whose branch moved.
///
/// - An agent run made the move (card_07ec0cf0c06a).
/// - A fork pull request (the move landed in a repository other than its base)
///   moved by an account that cannot write to the base — the fork author
///   pushing their own branch (card_103cc54294b1). A maintainer who can write
///   to the base keeps the consent, as on GitHub. A same-repository pull
///   request is never asked: whoever moved its head wrote to the base itself.
pub(crate) async fn unconsented_head_move(
    db: &DatabaseConnection,
    pr: &PullRequest,
    head_repo_id: i64,
    pusher_id: Option<i64>,
    agent_run_attempt_id: Option<i64>,
) -> Option<UnconsentedHeadMove> {
    if let Some(attempt_id) = agent_run_attempt_id {
        return Some(UnconsentedHeadMove::AgentRun { attempt_id });
    }
    if pr.repo_id == head_repo_id || head_mover_keeps_merge_consent(db, pr, pusher_id).await {
        return None;
    }
    Some(UnconsentedHeadMove::WithoutBaseWriteAccess { pusher_id })
}

/// [`unconsented_head_move`] for a move that is told of by the record of the pushes
/// alone: `ref_name` of `head_repo_id` is at `new_head`. What has no record is a
/// merge of this server's or a mirror's pass, unless it is `in_doubt` that somebody
/// else made it; a move in doubt leaves no consent standing.
pub(crate) async fn recorded_head_move(
    db: &DatabaseConnection,
    pr: &PullRequest,
    head_repo_id: i64,
    ref_name: &str,
    new_head: &str,
    in_doubt: bool,
) -> Option<UnconsentedHeadMove> {
    const UNKNOWN: UnconsentedHeadMove =
        UnconsentedHeadMove::WithoutBaseWriteAccess { pusher_id: None };
    match rg_db::ops::branch_push_ops::latest_of_branch_at(db, head_repo_id, ref_name, new_head)
        .await
    {
        Ok(None) if in_doubt => Some(UNKNOWN),
        Ok(push) => {
            let (pusher_id, attempt) = push.map_or((None, None), |push| {
                (push.pusher_id, push.agent_run_attempt_id)
            });
            unconsented_head_move(db, pr, head_repo_id, pusher_id, attempt).await
        }
        Err(error) => {
            tracing::error!(
                pr_id = pr.id,
                new_head,
                error = %format!("{error:#}"),
                "who moved a pull request's head could not be read; withdrawing its merge consent"
            );
            Some(UNKNOWN)
        }
    }
}

/// Whether the account that moved fork pull request `pr`'s head keeps the
/// merge consent given for the old head: only someone who could have pushed
/// to the base repository does. A permission that cannot be read keeps
/// nothing — withdrawn consent costs a click, kept consent may merge code
/// nobody agreed to.
async fn head_mover_keeps_merge_consent(
    db: &DatabaseConnection,
    pr: &PullRequest,
    pusher_id: Option<i64>,
) -> bool {
    let Some(pusher_id) = pusher_id else {
        return false;
    };
    let repository = match rg_db::ops::repo_ops::find_by_id(db, pr.repo_id).await {
        Ok(Some(repository)) => repository,
        Ok(None) => return false,
        Err(error) => {
            tracing::error!(
                pr_id = pr.id,
                error = %format!("{error:#}"),
                "the base repository of a fork pull request whose head moved could not be read; withdrawing its merge consent"
            );
            return false;
        }
    };
    match crate::repo::service::can_write_repo(db, &repository, Some(pusher_id)).await {
        Ok(can_write) => can_write,
        Err(error) => {
            tracing::error!(
                pr_id = pr.id,
                pusher_id,
                error = %format!("{error:#}"),
                "the pusher's write access to a fork pull request's base could not be read; withdrawing its merge consent"
            );
            false
        }
    }
}

/// Call off the auto-merge of `pr` when whoever enabled it is disabled or gone,
/// or is a bot whose owner is; `None` when they stand.
async fn call_off_without_account(
    db: &DatabaseConnection,
    pr: &PullRequest,
) -> Result<Option<AutoMergeOutcome>> {
    let Some(actor_id) = pr.auto_merge_enabled_by_id else {
        return Ok(None);
    };
    let actor = rg_db::ops::user_ops::finalize_standing_credential_owner(db, actor_id).await?;
    if actor.is_some_and(|actor| actor.is_usable()) {
        return Ok(None);
    }
    pull_request_ops::call_off_auto_merge(db, pr).await?;
    tracing::info!(
        pr_id = pr.id,
        actor_id,
        "auto-merge called off: whoever enabled it has no active account"
    );
    Ok(Some(AutoMergeOutcome {
        status: "disabled".into(),
        reason: Some(NEEDS_ACTIVE_ACCOUNT.into()),
        merge: None,
    }))
}

/// Why nothing is merged for somebody who is disabled or gone.
const NEEDS_ACTIVE_ACCOUNT: &str = "pull request merge requires an active account";

/// How often an auto-merge goes for a base branch that others keep moving.
const AUTO_MERGE_ATTEMPTS: u32 = 5;

/// Attempt an enabled auto-merge. A protection rule that refused is returned as
/// a pending outcome, while a rule that could not be *checked* — and every other
/// Git/DB failure — remains an error: "not yet" and "unknown" are different
/// answers, and only the first is something the caller can wait out.
pub async fn try_auto_merge(
    db: &impl crate::db::DbPools,
    repo_root: &std::path::Path,
    repo_id: i64,
    number: i64,
    storage_limits: &crate::storage_quota::StorageLimits,
) -> Result<AutoMergeOutcome> {
    let pools = db.owned();
    let db = pools.read();
    let pr = get_pr(db, repo_id, number).await?;
    if !pr.auto_merge_enabled {
        return Ok(AutoMergeOutcome {
            status: "disabled".into(),
            reason: None,
            merge: None,
        });
    }
    if pr.state != "open" || pr.was_merged() || pr.is_draft {
        return Ok(AutoMergeOutcome {
            status: "pending".into(),
            reason: Some("pull request is not open and ready for review".into()),
            merge: None,
        });
    }
    // Before anything is waited for: no approval and no check brings the account
    // back, and every one of them would come here to be refused again.
    if let Some(called_off) = call_off_without_account(db, &pr).await? {
        return Ok(called_off);
    }
    if let Err(error) = crate::branch_protection::service::check_merge_allowed(
        db,
        repo_root,
        pr.repo_id,
        &pr.base_branch,
        pr.id,
    )
    .await
    {
        // A rule that refused is a condition the caller can wait out, and its
        // message was written for them (card_a997f30c142c). A rule the server
        // could not read refused nothing: `pending` would tell the caller — and
        // `PUT .../auto-merge`, which serialises this outcome into its `200` —
        // that the merge is waiting on a condition nobody evaluated, with the
        // failed read's chain as the explanation (card_af2abe7904bd, H-05).
        let Some(reason) = crate::error::client_facing_message(&error) else {
            return Err(error.context(format!(
                "auto-merge: branch protection of '{}' could not be checked",
                pr.base_branch
            )));
        };
        return Ok(AutoMergeOutcome {
            status: "pending".into(),
            reason: Some(reason),
            merge: None,
        });
    }

    let strategy = MergeStrategy::parse(
        pr.auto_merge_strategy
            .as_deref()
            .context("auto-merge strategy is missing")?,
    )?;
    let actor_id = pr.auto_merge_enabled_by_id.ok_or_else(|| {
        crate::error::forbidden("auto-merge has no authorizing actor with write access")
    })?;
    let repository = rg_db::ops::repo_ops::find_by_id(db, pr.repo_id)
        .await?
        .ok_or_else(|| crate::error::not_found("repository"))?;
    if !super::fork_source::is_live(db, &pr).await? {
        return Ok(AutoMergeOutcome {
            status: "pending".into(),
            reason: Some(super::fork_source::UNAVAILABLE.into()),
            merge: None,
        });
    }
    if !super::ci::fork_head_ci_is_approved(
        db,
        &repository,
        &pr,
        pr.head_sha.as_deref().unwrap_or_default(),
    )
    .await?
    {
        return Ok(AutoMergeOutcome {
            status: "pending".into(),
            reason: Some("this fork head needs CI approval from a current maintainer".into()),
            merge: None,
        });
    }
    // The lock of the merge is what keeps two attempts apart, and the row goes
    // on saying that the auto-merge is wanted until it has taken place: a server
    // that dies in between leaves it on, for the regular pass to try again.
    let lock = match operation_lock::take(repo_root, Subject::Merge(pr.id)).await {
        Ok(lock) => lock,
        Err(error) if operation_lock::is_busy(&error) => {
            return Ok(AutoMergeOutcome {
                status: "pending".into(),
                reason: crate::error::client_facing_message(&error),
                merge: None,
            });
        }
        Err(error) => return Err(error),
    };
    // Whoever had the lock before may have merged it, and whoever enabled it may
    // have called it off while the rules were read.
    if !pull_request_ops::auto_merge_stands(db, &pr).await? {
        return Ok(AutoMergeOutcome {
            status: "pending".into(),
            reason: Some("the pull request changed while its automatic merge began".into()),
            merge: None,
        });
    }
    // No tracker to hand down: auto-merge runs from the post-push hooks and the
    // CI-completion paths, which are already detached, so the merge announcement
    // takes the process-global delivery tracker.
    // The head is pinned to `pr.head_sha`: this path is woken by a green
    // pipeline for one specific commit (`try_auto_merges_for_head_commit`
    // selects pull requests *by* it), and the protection rules just checked
    // above counted their approvals and status checks for that same commit. The
    // branch may already point somewhere else — `pr.head_sha` is moved by the
    // detached post-push hook, so the row lags the ref by design — and merging
    // that tip would merge a commit nothing above ever looked at
    // (card_9ff26bb95dc9).
    let mut attempts = 1;
    let merge = loop {
        let error = match merge_pr_holding(
            &pools,
            repo_root,
            repo_id,
            number,
            actor_id,
            strategy,
            pr.head_sha.as_deref(),
            None,
            Some(&pr),
            storage_limits,
            &lock,
        )
        .await
        {
            Ok(merge) => break merge,
            Err(error) => error,
        };
        // Disabled since it was asked above, perhaps. If that cannot be found out
        // the next attempt asks again.
        match call_off_without_account(db, &pr).await {
            Ok(Some(called_off)) => return Ok(called_off),
            Ok(None) => {}
            Err(unread) => tracing::warn!(
                pr_id = pr.id,
                error = %format!("{unread:#}"),
                "could not find out whether an auto-merge still has an account behind it"
            ),
        }
        // Whatever woke this up does so once, so nobody else would try again
        // soon. It may have been called off by now.
        if lost_the_base(&error)
            && attempts < AUTO_MERGE_ATTEMPTS
            && pull_request_ops::auto_merge_stands(db, &pr).await?
        {
            attempts += 1;
            continue;
        }
        if operation_lock::is_busy(&error) {
            return Ok(AutoMergeOutcome {
                status: "pending".into(),
                reason: crate::error::client_facing_message(&error),
                merge: None,
            });
        }
        return Err(error);
    };
    Ok(AutoMergeOutcome {
        status: "merged".into(),
        reason: None,
        merge: Some(merge),
    })
}

/// Attempt every enabled PR whose source now points at this commit. Used by
/// push and CI-completion hooks for same-repository and fork pull requests.
pub async fn try_auto_merges_for_head_commit(
    db: &impl crate::db::DbPools,
    repo_root: &std::path::Path,
    source_repo_id: i64,
    commit_sha: &str,
    storage_limits: &crate::storage_quota::StorageLimits,
) -> Result<Vec<AutoMergeOutcome>> {
    let pools = db.owned();
    let db = pools.read();
    let prs =
        pull_request_ops::list_auto_merge_for_head_commit(db, source_repo_id, commit_sha).await?;
    let mut outcomes = Vec::with_capacity(prs.len());
    for pr in prs {
        // Each pull request is attempted on its own. A `?` here would abandon
        // the outcomes already collected, and those carry the base-branch moves
        // of merges that have *happened* — the caller runs their post-push
        // hooks from exactly this vector, so throwing it away leaves a merge
        // commit on the branch that no pipeline, webhook or watcher ever hears
        // about (card_94dbd5fd4bce). One unreadable row costs its own pull
        // request an attempt, nothing more: the regular pass makes the next one
        // ([`try_waiting_auto_merge`]).
        match attempt_auto_merge_of(&pools, repo_root, &pr, storage_limits).await {
            Ok(outcome) => outcomes.push(outcome),
            Err(error) => tracing::warn!(
                pr_id = pr.id,
                repo_id = pr.repo_id,
                error = %format!("{error:#}"),
                "automatic merge attempt failed"
            ),
        }
    }
    Ok(outcomes)
}

/// Attempt the auto-merge of one pull request again, if it is still wanted.
///
/// What wakes an auto-merge — a check that turned green, a review, a push —
/// does so once. An attempt the server could not finish then has nobody else to
/// come back for it, so a regular pass does.
pub async fn try_waiting_auto_merge(
    db: &impl crate::db::DbPools,
    repo_root: &std::path::Path,
    pr_id: i64,
    storage_limits: &crate::storage_quota::StorageLimits,
) -> Result<AutoMergeOutcome> {
    let pools = db.owned();
    let pr = pull_request_ops::find_by_id(pools.read(), pr_id)
        .await?
        .ok_or_else(|| NotFound::new("pull request"))?;
    attempt_auto_merge_of(&pools, repo_root, &pr, storage_limits).await
}

/// [`try_auto_merge`] of a pull request known by its row.
async fn attempt_auto_merge_of(
    pools: &crate::db::Db,
    repo_root: &std::path::Path,
    pr: &PullRequest,
    storage_limits: &crate::storage_quota::StorageLimits,
) -> Result<AutoMergeOutcome> {
    try_auto_merge(pools, repo_root, pr.repo_id, pr.number, storage_limits).await
}

/// A base-branch move a merge made, named together with the repository whose
/// branch actually moved.
///
/// The repository is not decoration. Merges are evaluated *by head commit*
/// ([`try_auto_merges_for_head_commit`],
/// [`super::merge_queue::process_for_head_commit_with_ci`]),
/// and a fork PR's head lives in one repository while its base lives in
/// another — so the caller that asked "what does this commit merge?" cannot
/// assume the answer moved a branch of the repository it named. Running the
/// hooks against the wrong one would post the merge to another repository's
/// webhooks and hunt for the merge commit in a git dir that never had it.
#[derive(Debug, Clone)]
pub struct MergedRef {
    /// The repository whose base branch moved (the PR's *base* repository).
    pub repo_id: i64,
    pub update: RefUpdate,
    /// Whose merge it is, as in the `pull_request.merged` webhook: who asked for
    /// it, not who pushed the commit it was waiting for.
    pub merged_by: Option<i64>,
}

/// Result of a merge operation.
#[derive(Debug, serde::Serialize)]
pub struct MergeResult {
    pub merge_commit_sha: String,
    pub strategy: String,
    /// How this merge moved `refs/heads/<base>`, for the caller's post-push
    /// hooks. `None` = nothing observably moved (see [`base_ref_update`]).
    ///
    /// A merge advances the base branch exactly like a `git push` does, so it
    /// owes the same automation: a CI pipeline on the merge commit, the `push`
    /// webhook, the watch fan-out. Until card_87c4912c51ed a merge fired only
    /// `pull_request.merged`, so "run CI on every push to main" silently did
    /// not hold for the way most merges happen — through the UI.
    ///
    /// `rg-core` cannot run the hooks itself: they need the process's CI engine
    /// and notification hub, which live in the transport layer. So the merge
    /// reports the ref move and every caller holding that wiring feeds it into
    /// [`crate::push_hooks::post_push_hooks`].
    ///
    /// `#[serde(skip)]`: `MergeResult` is a REST response body and this is
    /// internal plumbing, not part of the API contract.
    #[serde(skip)]
    pub base_ref_update: Option<MergedRef>,
}

/// The ref move a merge made to its base branch, or `None` when the hooks must
/// not run for it.
///
/// Both guards are correctness, not defensive noise: an empty/zero `after` reads
/// to [`crate::push_hooks::trigger_push_webhooks`] as a *deleted* branch and
/// would fire `branch.deleted` for a branch that is alive, and an empty/zero
/// `before` reads as a *created* one. `before` is only ever unknown when the
/// pre-merge read of the base tip failed, and inventing zeros there would turn a
/// missing pipeline into a wrong webhook.
fn base_ref_update(base_branch: &str, before: &str, after: &str) -> Option<RefUpdate> {
    const ZERO_SHA: &str = "0000000000000000000000000000000000000000";
    if before.is_empty() || before == ZERO_SHA || after.is_empty() || after == ZERO_SHA {
        return None;
    }
    if before == after {
        return None;
    }
    Some(RefUpdate {
        old_sha: before.to_string(),
        new_sha: after.to_string(),
        refname: format!("refs/heads/{base_branch}"),
        status: "ok".to_string(),
        message: String::new(),
    })
}

/// Refuse a merge `actor_id` asked for and may not make, now.
///
/// Nobody may be at the other end any more: a merge that was queued, or waited
/// for its checks, runs long after it was asked for. A bot stands while its
/// owner does, which the read of the account asks too.
pub(super) async fn refuse_who_may_not_merge(
    db: &DatabaseConnection,
    repo_id: i64,
    actor_id: i64,
) -> Result<()> {
    let actor = rg_db::ops::user_ops::finalize_standing_credential_owner(db, actor_id).await?;
    if actor.is_none_or(|actor| !actor.is_usable()) {
        return Err(crate::error::forbidden(NEEDS_ACTIVE_ACCOUNT));
    }
    let repository = rg_db::ops::repo_ops::find_by_id(db, repo_id)
        .await?
        .filter(|repository| repository.deleted_at.is_none())
        .ok_or_else(|| NotFound::new("repository"))?;
    if !crate::repo::service::can_write_repo(db, &repository, Some(actor_id)).await? {
        return Err(crate::error::forbidden(
            "write access denied for pull request merge",
        ));
    }
    Ok(())
}

/// Merge a pull request using the specified strategy.
/// Supports cross-repository (fork) PRs by fetching the head branch first.
/// `actor_id` is revalidated here for account standing and current repository
/// write access; every caller, including delayed auto-merge and queue workers,
/// must also pass through the target branch's protection rules below.
///
/// `expected_head_sha` pins *which commit* may be merged. A caller that has
/// already verified something about the head — the merge queue, whose CI run is
/// about a group commit built from one specific `pr.head_sha`; auto-merge, woken
/// by a green pipeline for one commit — passes it, and a head that has moved
/// since then answers `Conflict` instead of merging whatever the branch points
/// at now.
///
/// `None` does not mean "unpinned". The branch-protection check below returns
/// the head it judged, and when a rule counted approvals or status checks for a
/// commit, that commit pins the merge on its own: permission was granted to it
/// and to no other. Only when nobody judged a head — an unprotected base branch
/// — is the current tip merged, which is all a caller that names no commit can
/// ask for. The branch is read once: what lands on it later is not merged.
///
/// Gix merge operations (tree merge, commit creation) are offloaded to
/// `spawn_blocking` to avoid blocking the tokio async runtime.
#[allow(clippy::too_many_arguments)]
pub async fn merge_pr(
    db: &impl crate::db::DbPools,
    repo_root: &std::path::Path,
    repo_id: i64,
    number: i64,
    merger: impl Into<Actor>,
    strategy: MergeStrategy,
    expected_head_sha: Option<&str>,
    delivery_tracker: Option<&crate::task_tracker::TaskTracker>,
    storage_limits: &crate::storage_quota::StorageLimits,
) -> Result<MergeResult> {
    let merger = merger.into();
    let db = db.owned();
    let pr = get_pr(db.read(), repo_id, number).await?;

    refuse_who_may_not_merge(db.read(), repo_id, merger.id()).await?;

    // Held from before the claim until the row is settled, by the thread that
    // moves the branch too: a merge is somebody else's to look after only when
    // nobody holds this.
    let lock = operation_lock::take(repo_root, Subject::Merge(pr.id)).await?;
    lock.scope(merge_in_place(
        &db,
        repo_root,
        repo_id,
        number,
        merger,
        strategy,
        expected_head_sha,
        None,
        None,
        delivery_tracker,
        storage_limits,
        &lock,
    ))
    .await
}

/// [`merge_pr`] for whoever holds `lock`, the one of this merge, already: the
/// merge queue for as long as it has the entry, an auto-merge for its attempts.
///
/// `expected_base_sha` is the tip of the base branch the merge was checked on. On any
/// other one it is not made ([`lost_the_base`]).
///
/// `auto_merge` is the row an auto-merge was read from. One that is called off
/// before the merge is claimed does not take place.
#[allow(clippy::too_many_arguments)]
pub(super) async fn merge_pr_holding(
    db: &crate::db::Db,
    repo_root: &std::path::Path,
    repo_id: i64,
    number: i64,
    actor_id: i64,
    strategy: MergeStrategy,
    expected_head_sha: Option<&str>,
    expected_base_sha: Option<&str>,
    auto_merge: Option<&PullRequest>,
    storage_limits: &crate::storage_quota::StorageLimits,
    lock: &OperationLock,
) -> Result<MergeResult> {
    refuse_who_may_not_merge(db.read(), repo_id, actor_id).await?;
    lock.scope(merge_in_place(
        db,
        repo_root,
        repo_id,
        number,
        Actor::Away(actor_id),
        strategy,
        expected_head_sha,
        expected_base_sha,
        auto_merge,
        None,
        storage_limits,
        lock,
    ))
    .await
}

/// [`merge_pr`] for somebody who may merge, in the scope of `lock`. The repository
/// is not moved or deleted meanwhile, and a merge is refused as a conflict while it
/// is: the path of its directory would lead to another one that got its name.
#[allow(clippy::too_many_arguments)]
async fn merge_in_place(
    pools: &crate::db::Db,
    repo_root: &std::path::Path,
    repo_id: i64,
    number: i64,
    merger: Actor,
    strategy: MergeStrategy,
    expected_head_sha: Option<&str>,
    expected_base_sha: Option<&str>,
    auto_merge: Option<&PullRequest>,
    delivery_tracker: Option<&crate::task_tracker::TaskTracker>,
    storage_limits: &crate::storage_quota::StorageLimits,
    lock: &OperationLock,
) -> Result<MergeResult> {
    let place = keep_storage_in_place(pools.read(), repo_root, repo_id).await?;
    let merge = merge_under_lock(
        pools,
        repo_root,
        repo_id,
        &place,
        number,
        merger,
        strategy,
        expected_head_sha,
        expected_base_sha,
        auto_merge,
        delivery_tracker,
        storage_limits,
        lock,
    );
    place.lock.scope(merge).await
}

/// The merge itself, in the scope of `lock` and of the one that `place` holds.
#[allow(clippy::too_many_arguments)]
async fn merge_under_lock(
    pools: &crate::db::Db,
    repo_root: &std::path::Path,
    repo_id: i64,
    place: &StorageInPlace,
    number: i64,
    merger: Actor,
    strategy: MergeStrategy,
    expected_head_sha: Option<&str>,
    expected_base_sha: Option<&str>,
    auto_merge: Option<&PullRequest>,
    delivery_tracker: Option<&crate::task_tracker::TaskTracker>,
    storage_limits: &crate::storage_quota::StorageLimits,
    lock: &OperationLock,
) -> Result<MergeResult> {
    let db = pools.read();
    let repo_path = repo_root.join(format!("{}/{}.git", place.owner, place.name));
    // Whoever held the lock before may have changed the row.
    let mut pr = get_pr(db, repo_id, number).await?;
    if pr.state == "merging" {
        match settle_interrupted_merge(pools, &repo_path, &pr, delivery_tracker, lock).await? {
            Interrupted::Merged(merged) => return Ok(*merged),
            Interrupted::Unsaved(error) => return Err(error),
            Interrupted::Unknown => return Err(crate::error::conflict(UNKNOWN_MERGE)),
            Interrupted::Reopened => pr = get_pr(db, repo_id, number).await?,
        }
    }
    if restore_merged(db, &pr).await? {
        pr = get_pr(db, repo_id, number).await?;
    }

    // These three are states, not bad requests: the caller asked for a merge
    // that is correct in form and may well succeed once the PR reopens, leaves
    // draft, or the other attempt finishes. `Conflict` carries that distinction
    // to the HTTP layer, which would otherwise have to guess it from the
    // message — and guessed "400" for the storage failures alongside them.
    if pr.state != "open" {
        return Err(crate::error::conflict(format!(
            "cannot merge a PR that is not in 'open' state (current: {})",
            pr.state
        )));
    }
    if pr.is_draft {
        return Err(crate::error::conflict(
            "draft pull requests cannot be merged",
        ));
    }
    if !super::fork_source::is_live(db, &pr).await? {
        return Err(super::fork_source::unavailable());
    }

    let verdict = crate::branch_protection::service::check_merge_allowed(
        db,
        repo_root,
        pr.repo_id,
        &pr.base_branch,
        pr.id,
    )
    .await?;
    let pinned_head =
        reconcile_pinned_head(&pr, expected_head_sha, verdict.judged_head_sha.as_deref())?;

    super::held_commits::forget_merge_attempts(&repo_path, pr.id)
        .await
        .context("forget what an earlier attempt to merge left")?;
    // A merge finds much of what it writes in the repository already, a tree
    // that nothing reached until now among it.
    let objects = crate::repo::objects::keep(repo_root, pr.repo_id).await?;
    let claimed = pull_request_ops::claim_merge(
        db,
        pr.id,
        strategy.as_str(),
        auto_merge,
        super::closing_issues::named,
    )
    .await?;
    if !claimed {
        return Err(crate::error::conflict(
            "the pull request changed while its merge began; retry the merge",
        ));
    }

    let marks = MergeMarks::of(&repo_path, pr.id);
    let merge = merge_claimed_pr(
        pools,
        repo_root,
        place,
        pr.clone(),
        &marks,
        merger,
        strategy,
        pinned_head.as_deref(),
        expected_base_sha,
        delivery_tracker,
        storage_limits,
    );
    let attempt = objects.scope(merge).await;
    drop(objects);
    let result = match attempt {
        Ok(merged) => merged,
        // Not asked of the refs, where a mark may stand that could not be removed.
        Err(error) if !marks.may_have_moved_the_branch() => {
            reopen_unmerged(db, pr.id).await;
            return Err(error);
        }
        // An error does not say that the base branch did not move: a push may
        // land and its answer be lost.
        Err(error) => match super::held_commits::merge_outcome(&repo_path, &pr).await {
            Ok(MergeOutcome::NotPublished) => {
                reopen_unmerged(db, pr.id).await;
                return Err(error);
            }
            Ok(MergeOutcome::Unknown) => {
                tracing::error!(
                    pr_id = pr.id,
                    "a failed merge may have reached the base branch, which has changed since; \
                     the pull request stays 'merging' until somebody closes or opens it"
                );
                return Err(error);
            }
            Ok(MergeOutcome::Landed(landed)) => {
                tracing::error!(
                    pr_id = pr.id,
                    merge_commit_sha = %landed.merge,
                    error = %format!("{error:#}"),
                    "a merge failed after its commit had reached the base branch; finishing it"
                );
                update_pr_merged(pools, pr, merger, landed, strategy, delivery_tracker).await?
            }
            Err(unknown) => {
                tracing::error!(
                    pr_id = pr.id,
                    error = %format!("{unknown:#}"),
                    "could not tell whether a failed merge moved the base branch; \
                     the pull request stays 'merging' until the server can"
                );
                return Err(error);
            }
        },
    };
    // Count the merge here (not in the HTTP handler) so the REST path,
    // auto-merge, and the merge queue all funnel through one recording site.
    crate::metrics_hook::record_pr_merged();
    Ok(result)
}

/// What is said of a merge that only a person can settle.
pub(super) const UNKNOWN_MERGE: &str =
    "an earlier merge of this pull request was interrupted, and the server cannot tell whether it \
     reached the base branch; look at the branch, then set the state of the pull request to \
     closed, or to open to merge it again";

/// What became of a merge that nobody is at work on any more.
enum Interrupted {
    Merged(Box<MergeResult>),
    /// It took place, but the row still cannot be written and stays `merging`.
    /// Nobody was told anything: whoever writes the row does that, and gets the
    /// move of the base branch.
    Unsaved(anyhow::Error),
    /// It never reached the base branch, and the pull request is open again.
    Reopened,
    /// The row stays `merging`; see [`MergeOutcome::Unknown`].
    Unknown,
}

/// Settle the merge of a `merging` pull request, left by a server that died or
/// by a row that could not be written.
///
/// Holding `_lock` is what says that nobody is at work on it. `repo_path` is where
/// the caller keeps the repository: in another one the merge would seem not to have
/// taken place. If the merge took
/// place, only its row is missing and is written now: merging again would put the
/// same work on the branch twice.
async fn settle_interrupted_merge(
    pools: &crate::db::Db,
    repo_path: &std::path::Path,
    pr: &PullRequest,
    delivery_tracker: Option<&crate::task_tracker::TaskTracker>,
    _lock: &OperationLock,
) -> Result<Interrupted> {
    let landed = match claimed_merge_outcome(repo_path, pr).await? {
        MergeOutcome::Landed(landed) => landed,
        MergeOutcome::NotPublished => {
            pull_request_ops::restore_merge_claim(pools.read(), pr.id).await?;
            return Ok(Interrupted::Reopened);
        }
        MergeOutcome::Unknown => {
            tracing::warn!(
                pr_id = pr.id,
                repo_id = pr.repo_id,
                number = pr.number,
                "an interrupted merge may or may not have reached the base branch; the pull \
                 request stays 'merging' until somebody closes or opens it"
            );
            return Ok(Interrupted::Unknown);
        }
    };
    let strategy = pr
        .merge_strategy
        .as_deref()
        .and_then(|strategy| MergeStrategy::parse(strategy).ok())
        .unwrap_or(MergeStrategy::Merge);
    // Unlike the merge itself, this is tried again and again, so it says nothing
    // to anybody before the row stands: each attempt would say it once more.
    let row = merged_row(pr.clone(), &landed, strategy);
    let completed = match save_merged_row(pools.read(), &row).await {
        Ok(completed) => completed,
        Err(error) => {
            return Ok(Interrupted::Unsaved(error.context(
                "a merge reached the base branch, but its pull request cannot be marked merged",
            )))
        }
    };
    let mut merged = announce_merged(
        pools,
        completed,
        // Nothing written down says whose merge it was.
        None,
        landed.merge,
        strategy,
        landed.base,
        delivery_tracker,
    )
    .await;
    if !landed.on_branch {
        // Whatever took the merge off the branch had its own hooks; to run them
        // for a commit the branch does not hold would test and announce that.
        merged.base_ref_update = None;
    }
    crate::metrics_hook::record_pr_merged();
    Ok(Interrupted::Merged(Box::new(merged)))
}

/// What became of the merge that `pr` is `merging` for, if nobody is at work on
/// it any more.
async fn claimed_merge_outcome(
    repo_path: &std::path::Path,
    pr: &PullRequest,
) -> Result<MergeOutcome> {
    // Versions up to v0.4.6 put neither the strategy into their claim nor a word
    // about the merge anywhere else.
    if pr.merge_strategy.is_none() {
        return Ok(MergeOutcome::Unknown);
    }
    super::held_commits::merge_outcome(repo_path, pr)
        .await
        .context("find out whether an interrupted merge took place")
}

/// Whether `pr` stays `merging` until a person closes or opens it
/// ([`UNKNOWN_MERGE`]). Every other merge ends by itself: somebody is at work on
/// it, or the server finds out what became of it.
pub async fn merge_is_undecided(
    db: &DatabaseConnection,
    repo_root: &std::path::Path,
    repository: &repo_entity::Model,
    pr: &PullRequest,
) -> Result<bool> {
    if pr.state != "merging" {
        return Ok(false);
    }
    let namespace = repository_namespace(db, repository).await?;
    let repo_path = repo_root.join(format!("{namespace}/{}.git", repository.name));
    // A merge under way looks undecided for the moment in which it moves the
    // branch. The lock is asked for only then: while it is held here, whoever
    // wants to settle the merge is refused.
    if !matches!(
        claimed_merge_outcome(&repo_path, pr).await?,
        MergeOutcome::Unknown
    ) {
        return Ok(false);
    }
    let _lock = match operation_lock::take(repo_root, Subject::Merge(pr.id)).await {
        Ok(lock) => lock,
        Err(error) if operation_lock::is_busy(&error) => return Ok(false),
        Err(error) => return Err(error),
    };
    // It may have ended between the two questions.
    let Some(pr) = pull_request_ops::find_by_id(db, pr.id).await? else {
        return Ok(false);
    };
    Ok(pr.state == "merging"
        && matches!(
            claimed_merge_outcome(&repo_path, &pr).await?,
            MergeOutcome::Unknown
        ))
}

/// Settle the merges on the instance that nobody is at work on any more, and
/// return the base-branch moves whose hooks may never have run. Pull requests
/// that were merged and say something else are put right too, and the issues a merge
/// could not close with it are closed.
pub async fn settle_stale_merges(
    db: &impl crate::db::DbPools,
    repo_root: &std::path::Path,
    delivery_tracker: Option<&crate::task_tracker::TaskTracker>,
) -> Result<Vec<MergedRef>> {
    let pools = db.owned();
    let mut moved = Vec::new();
    let mut unsettled: Vec<i64> = pull_request_ops::list_merging(pools.read())
        .await?
        .into_iter()
        .map(|pr| pr.id)
        .collect();
    unsettled.extend(pull_request_ops::list_merged_in_another_state(pools.read()).await?);
    unsettled.extend(pull_request_ops::list_merged_with_issues_to_close(pools.read()).await?);
    for pr_id in unsettled {
        let settled: Result<Option<MergedRef>> = async {
            let Some(lock) = operation_lock::attempt(repo_root, Subject::Merge(pr_id)).await?
            else {
                return Ok(None);
            };
            let settled = lock
                .scope(settle_under_lock(
                    &pools,
                    repo_root,
                    pr_id,
                    delivery_tracker,
                    &lock,
                ))
                .await?;
            Ok(match settled {
                Some(Interrupted::Merged(merged)) => merged.base_ref_update,
                Some(Interrupted::Unsaved(error)) => return Err(error),
                Some(Interrupted::Reopened | Interrupted::Unknown) | None => None,
            })
        }
        .await;
        match settled {
            Ok(update) => moved.extend(update),
            Err(error) if operation_lock::is_busy(&error) => tracing::debug!(
                pr_id,
                "the repository of an interrupted merge is in use; the merge is settled later"
            ),
            Err(error) => tracing::error!(
                pr_id,
                error = %format!("{error:#}"),
                "could not settle an interrupted merge; it is tried again"
            ),
        }
    }
    Ok(moved)
}

/// Make the state of `pr` say that it was merged, if it was and an earlier
/// version wrote another one over it. Nothing is announced: that was done when it
/// was merged. The caller holds the lock of its merge. Returns whether the row was
/// changed.
async fn restore_merged(db: &DatabaseConnection, pr: &PullRequest) -> Result<bool> {
    if pr.state == "merged" || !pr.was_merged() {
        return Ok(false);
    }
    let restored = pull_request_ops::restore_merged(db, pr.id).await?;
    if restored {
        tracing::info!(
            pr_id = pr.id,
            repo_id = pr.repo_id,
            state = %pr.state,
            "a pull request was merged and its state said something else; it is `merged` again"
        );
    }
    Ok(restored)
}

/// Close the issues that the merge of `pr` could not close with it. What fails is
/// tried again by the next pass.
async fn close_left_issues(pools: &crate::db::Db, pr: &PullRequest) {
    match merge_completion_ops::close_left_issues(pools.read(), pr.id).await {
        Ok(closed) => {
            for issue in &closed {
                // Nothing written down says whose merge it was.
                crate::issue::service::announce_closed(pools, issue, None).await;
            }
        }
        Err(error) => tracing::error!(
            pr_id = pr.id,
            repo_id = pr.repo_id,
            error = %format!("{error:#}"),
            "could not close the issues of a merged pull request; it is tried again"
        ),
    }
}

/// [`settle_interrupted_merge`] of a pull request read again in the scope of `lock`.
/// Nothing if it is not `merging` any more. One that was merged before, whatever
/// state it is in, is `merged` afterwards.
async fn settle_under_lock(
    pools: &crate::db::Db,
    repo_root: &std::path::Path,
    pr_id: i64,
    delivery_tracker: Option<&crate::task_tracker::TaskTracker>,
    lock: &OperationLock,
) -> Result<Option<Interrupted>> {
    let db = pools.read();
    let Some(pr) = pull_request_ops::find_by_id(db, pr_id).await? else {
        return Ok(None);
    };
    if pr.state != "merging" {
        restore_merged(db, &pr).await?;
        if pr.state == "merged" && pr.closing_issues.is_some() {
            close_left_issues(pools, &pr).await;
        }
        return Ok(None);
    }
    let place = match keep_storage_in_place(db, repo_root, pr.repo_id).await {
        Ok(place) => place,
        // Deleted: its refs are not where they were.
        Err(error) if error.is::<NotFound>() => return Ok(Some(Interrupted::Unknown)),
        Err(error) => return Err(error),
    };
    let repo_path = repo_root.join(format!("{}/{}.git", place.owner, place.name));
    let settle = settle_interrupted_merge(pools, &repo_path, &pr, delivery_tracker, lock);
    let settled = place.lock.scope(settle).await?;
    if matches!(settled, Interrupted::Reopened | Interrupted::Unknown)
        && restore_merged(db, &pr).await?
    {
        return Ok(None);
    }
    Ok(Some(settled))
}

/// A `merging` pull request as the merge queue finds it.
pub(super) enum QueuedMerge {
    /// Somebody else is merging it.
    AtWork,
    /// Its repository is being moved or deleted; what is said of that.
    InUse(Option<String>),
    /// The row says by now what became of it.
    Settled(Option<MergedRef>),
    /// It is merged, and the row cannot be made to say so for now.
    Unsaved,
    /// See [`UNKNOWN_MERGE`].
    Unknown,
}

/// Settle the merge of a queued pull request unless somebody is at work on it.
pub(super) async fn settle_queued_merge(
    pools: &crate::db::Db,
    repo_root: &std::path::Path,
    pr_id: i64,
) -> Result<QueuedMerge> {
    let lock = match operation_lock::take(repo_root, Subject::Merge(pr_id)).await {
        Ok(lock) => lock,
        Err(error) if operation_lock::is_busy(&error) => return Ok(QueuedMerge::AtWork),
        Err(error) => return Err(error),
    };
    settle_queued_merge_under(pools, repo_root, pr_id, &lock).await
}

/// [`settle_queued_merge`] for the holder of `lock`, the one of its merge.
pub(super) async fn settle_queued_merge_under(
    pools: &crate::db::Db,
    repo_root: &std::path::Path,
    pr_id: i64,
    lock: &OperationLock,
) -> Result<QueuedMerge> {
    let settled = lock
        .scope(settle_under_lock(pools, repo_root, pr_id, None, lock))
        .await;
    let settled = match settled {
        Err(error) if operation_lock::is_busy(&error) => {
            return Ok(QueuedMerge::InUse(crate::error::client_facing_message(
                &error,
            )));
        }
        settled => settled?,
    };
    Ok(match settled {
        Some(Interrupted::Merged(merged)) => QueuedMerge::Settled(merged.base_ref_update),
        Some(Interrupted::Unsaved(error)) => {
            tracing::error!(
                pr_id,
                error = %format!("{error:#}"),
                "the merge queue could not settle an interrupted merge; it is tried again"
            );
            QueuedMerge::Unsaved
        }
        Some(Interrupted::Unknown) => QueuedMerge::Unknown,
        Some(Interrupted::Reopened) | None => QueuedMerge::Settled(None),
    })
}

/// Whether the state of a pull request may be changed by hand.
pub enum StateChange {
    /// While this is held no merge of it begins. An earlier one that was
    /// interrupted did not take place, or nobody can tell and the change is the
    /// answer ([`UNKNOWN_MERGE`]).
    Allowed(OperationLock),
    /// It was merged after all, and its row says so now.
    Merged(Box<MergeResult>),
}

/// Make sure that no merge is under way before somebody closes or opens a pull
/// request, and settle one that was interrupted. One under way is a `Conflict`.
pub async fn begin_state_change(
    db: &impl crate::db::DbPools,
    repo_root: &std::path::Path,
    pr_id: i64,
    delivery_tracker: Option<&crate::task_tracker::TaskTracker>,
) -> Result<StateChange> {
    let lock = operation_lock::take(repo_root, Subject::Merge(pr_id)).await?;
    let pools = db.owned();
    let settled = lock
        .scope(settle_under_lock(
            &pools,
            repo_root,
            pr_id,
            delivery_tracker,
            &lock,
        ))
        .await?;
    Ok(match settled {
        Some(Interrupted::Merged(merged)) => StateChange::Merged(merged),
        Some(Interrupted::Unsaved(error)) => return Err(error),
        Some(Interrupted::Reopened | Interrupted::Unknown) | None => StateChange::Allowed(lock),
    })
}

async fn reopen_unmerged(db: &DatabaseConnection, pr_id: i64) {
    if let Err(error) = pull_request_ops::restore_merge_claim(db, pr_id).await {
        tracing::error!(
            pr_id,
            error = %format!("{error:#}"),
            "failed to restore PR merge state"
        );
    }
}

/// Runs in the scope of the lock of its merge. Nothing stops a thread that writes
/// refs, whatever becomes of who waits for it, so every one of them is started by
/// [`change_repository`](crate::blocking::change_repository), which gives it the
/// lock.
#[allow(clippy::too_many_arguments)]
async fn merge_claimed_pr(
    db: &impl crate::db::DbPools,
    repo_root: &std::path::Path,
    place: &StorageInPlace,
    pr: PullRequest,
    marks: &MergeMarks,
    merger: Actor,
    strategy: MergeStrategy,
    expected_head_sha: Option<&str>,
    expected_base_sha: Option<&str>,
    delivery_tracker: Option<&crate::task_tracker::TaskTracker>,
    storage_limits: &crate::storage_quota::StorageLimits,
) -> Result<MergeResult> {
    let pools = db.owned();
    let db = pools.read();
    let repo_path = repo_root.join(format!("{}/{}.git", place.owner, place.name));
    let source = super::fork_source::resolve(db, &pr).await?;
    if matches!(source, super::fork_source::Source::Unavailable) {
        return Err(super::fork_source::unavailable());
    }
    if !repo_path.exists() {
        bail!("repository path does not exist: {:?}", repo_path);
    }
    require_pull_request_branch(&repo_path, "base", &pr.base_branch)?;
    let foreign_locks = crate::lfs::locks::held_by_others(db, pr.repo_id, Some(merger.id()))
        .await
        .context("load the LFS locks other people hold")?;
    let identity = merge_identity(db, &pr, merger.id()).await?;
    let expected_base_sha = expected_base_sha.map(str::to_owned);

    // For fork PRs, fetch head branch into target repo
    if let super::fork_source::Source::Available(head_repo) = source {
        // The fork stays where it is as well: whatever is fetched here is merged.
        let head = keep_storage_in_place(db, repo_root, head_repo.id)
            .await
            .map_err(|error| {
                if operation_lock::is_busy(&error) {
                    error.context(super::fork_source::ForkIsBusy)
                } else {
                    error
                }
            })?;
        let head_repo_path = repo_root.join(format!("{}/{}.git", head.owner, head.name));

        let fetch_ref = format!("refs/heads/{}", pr.head_branch);
        let legacy_ref = legacy_fork_ref(&head.owner, &pr.head_branch);
        let expected_head_sha = expected_head_sha.map(str::to_owned);
        let repo_path_for_git = repo_path.clone();
        let pr_for_git = pr.clone();
        let fetch = crate::blocking::change_repository(
            "fetching a fork pull request",
            move || -> Result<(String, Vec<String>)> {
                // A deleted head is stale PR state, while an unreadable fork
                // repository is a server failure. Checking before fetch also
                // prevents reuse of an old local fork ref.
                require_pull_request_branch(&head_repo_path, "head", &pr_for_git.head_branch)?;
                let git = rg_git::cli_gateway::global_gateway()
                    .as_ref()
                    .map_err(|e| anyhow::anyhow!("{}", e))?;
                let scratch = ScratchRef::new(&repo_path_for_git);
                let fetch_output = run_fork_fetch(
                    git,
                    &head_repo_path,
                    &fetch_ref,
                    scratch.name(),
                    &repo_path_for_git,
                )?;
                if !fetch_output.success() {
                    bail!(
                        "failed to fetch fork branch: {}",
                        String::from_utf8_lossy(&fetch_output.stderr)
                    );
                }

                // The fetch brought whatever the fork branch points at now.
                // Everything below — the pin, the LFS objects, the merge —
                // is about that one commit, never the branch again.
                let head_sha = resolve_ref_sha(&repo_path_for_git, scratch.name())?;
                require_pinned_head(&pr_for_git, expected_head_sha.as_deref(), &head_sha)?;
                let lfs_oids = crate::lfs::pointer::objects_introduced(
                    &repo_path_for_git,
                    &head_sha,
                    &format!("refs/heads/{}", pr_for_git.base_branch),
                )?;
                super::held_commits::replace_head_blocking(
                    &repo_path_for_git,
                    pr_for_git.id,
                    pr_for_git.head_sha.as_deref(),
                    &head_sha,
                )
                .context("hold the head that is about to be merged")?;
                Ok((head_sha, lfs_oids))
            },
        );
        let (head_sha, lfs_oids) = head.lock.scope(fetch).await?;

        // The fork's commits were held to the fork's locks when they were
        // pushed, if to any; landing in the base they are new there, and the
        // base's locks are what they answer to now — the same check
        // receive-pack makes of a push carrying them (card_e486e8e09406).
        refuse_locked_paths(&repo_path, &head_sha, &foreign_locks).await?;

        // Before the merge, not after it: once the base branch moves, its
        // pointers are public, and an object still missing then is a `404` for
        // the next `git lfs pull` rather than a refusal the author can act on.
        adopt_fork_lfs_objects(
            db,
            repo_root,
            &pr,
            LfsRepository {
                id: head_repo.id,
                owner: &head.owner,
                name: &head.name,
            },
            LfsRepository {
                id: pr.repo_id,
                owner: &place.owner,
                name: &place.name,
            },
            &lfs_oids,
            storage_limits,
        )
        .await?;

        let repo_path_for_git = repo_path.clone();
        let pr_for_git = pr.clone();
        let identity = identity.clone();
        let marks = marks.clone();
        let merged = crate::blocking::change_repository("merging a pull request", move || {
            let merged = merge_and_hold(
                &repo_path_for_git,
                &pr_for_git,
                &head_sha,
                expected_base_sha.as_deref(),
                strategy,
                &identity,
                &marks,
            );
            discard_legacy_fork_ref(&repo_path_for_git, &legacy_ref);
            merged
        })
        .await?;

        return update_pr_merged(&pools, pr, merger, merged, strategy, delivery_tracker).await;
    }

    require_pull_request_branch(&repo_path, "head", &pr.head_branch)?;
    let head_sha = get_ref_sha(&repo_path, &pr.head_branch)?;
    require_pinned_head(&pr, expected_head_sha, &head_sha)?;
    // A same-repository head is a branch: every commit it brings was held to
    // this repository's locks by receive-pack when it was pushed, and none of
    // them is new to the branches, so there is nothing for
    // `refuse_locked_paths` to read here.

    // The branch may be deleted or rewritten while the merge below reads the
    // commit it named, and the objects and LFS files only it reaches with it.
    super::held_commits::replace_head(&repo_path, pr.id, pr.head_sha.as_deref(), &head_sha)
        .await
        .context("hold the head that is about to be merged")?;

    let merged = {
        let (pr, marks) = (pr.clone(), marks.clone());
        crate::blocking::change_repository("merging a pull request", move || {
            merge_and_hold(
                &repo_path,
                &pr,
                &head_sha,
                expected_base_sha.as_deref(),
                strategy,
                &identity,
                &marks,
            )
        })
        .await?
    };

    update_pr_merged(&pools, pr, merger, merged, strategy, delivery_tracker).await
}

/// Refuse a merge whose head brings the base repository a change to a path
/// someone other than the merger has locked (card_e486e8e09406).
///
/// "Brings" is what receive-pack means by it: commits reachable from
/// `head_sha` that no branch or tag of the base holds yet. `409`, as for a web
/// edit: the merger may write, and the lock is what refuses.
async fn refuse_locked_paths(
    repo_path: &std::path::Path,
    head_sha: &str,
    foreign_locks: &[rg_git::protocol::receive_pack::ForeignLock],
) -> Result<()> {
    let checked = rg_git::protocol::receive_pack::first_foreign_lock_changed(
        repo_path,
        head_sha,
        foreign_locks,
    )
    .await;
    crate::lfs::locks::refuse_changed_lock(checked, || {
        "failed to check the pull request against LFS locks".to_string()
    })
}

/// [`merge_head_rev`], with the commits the merge is shown from on refs that
/// keep them before the base branch moves.
///
/// Each strategy reads the tip it merges onto by itself, and moves the branch from that
/// one alone. So that tip is what `expected_base` is compared with.
fn merge_and_hold(
    repo_path: &std::path::Path,
    pr: &PullRequest,
    head_rev: &str,
    expected_base: Option<&str>,
    strategy: MergeStrategy,
    identity: &MergeIdentity,
    marks: &MergeMarks,
) -> Result<LandedMerge> {
    let held = std::cell::OnceCell::new();
    let hold = |base: &str, merge: &str| -> Result<()> {
        if expected_base.is_some_and(|expected| expected != base) {
            return Err(base_moved(BASE_MOVED));
        }
        super::held_commits::hold_merge(repo_path, pr.id, base, head_rev, merge)?;
        held.get_or_init(|| base.to_string());
        Ok(())
    };
    let merge = merge_head_rev(repo_path, pr, head_rev, strategy, identity, &hold, marks)?;
    let base = held
        .into_inner()
        .context("a merge was published without its commits being held")?;
    Ok(LandedMerge {
        base: Some(base),
        head: Some(head_rev.to_string()),
        merge,
        on_branch: true,
    })
}

/// Merge one named revision of the head into the base branch.
///
/// `head_rev` is a resolved commit id, not a branch name, and that is the point:
/// the tip is read once in [`merge_claimed_pr`], checked against the caller's
/// pin there, and the merge below then operates on that exact object. Resolving
/// the branch again here would reopen the window the pin exists to close — a
/// push landing between the check and the merge would be merged unverified.
///
/// Uses gix merge APIs for Merge and Squash strategies; Rebase still uses git CLI.
///
/// `hold` is called with the tip the merge is made onto and the commit it
/// becomes, once that commit is in the repository and before the base branch
/// moves to it. Its error is the merge's, and leaves the branch where it was.
/// `marks` are written around that move.
fn merge_head_rev(
    repo_path: &std::path::Path,
    pr: &PullRequest,
    head_rev: &str,
    strategy: MergeStrategy,
    identity: &MergeIdentity,
    hold: HoldMerge<'_>,
    marks: &MergeMarks,
) -> Result<String> {
    match strategy {
        MergeStrategy::Merge => {
            let merge_msg = merge_commit_message(pr);
            gix_merge_no_ff(
                repo_path,
                &pr.base_branch,
                head_rev,
                &merge_msg,
                &identity.committer,
                hold,
                marks,
            )
        }
        MergeStrategy::Squash => gix_squash_merge(repo_path, pr, head_rev, identity, hold, marks),
        MergeStrategy::Rebase => git_rebase_merge(
            repo_path,
            &pr.base_branch,
            head_rev,
            &identity.committer,
            hold,
            marks,
        ),
    }
}

/// See [`merge_head_rev`].
type HoldMerge<'a> = &'a dyn Fn(&str, &str) -> Result<()>;

/// Who a merge writes into the commits it produces.
///
/// Resolved from the database before the blocking phase that writes them, so
/// the merge itself never looks an identity up — and never falls back to the
/// host's git configuration or to a server-wide name. GitHub and Gitea agree on
/// the shape, and so does this:
///
/// - `committer` is whoever merged: the account that pressed the button, or —
///   for auto-merge and the merge queue — the account that asked for it.
/// - `author` is whose work landed. For a squash that is the pull request's
///   author, because the one commit replaces theirs; a merge commit is the
///   merger's own act and names them twice; a rebase keeps every replayed
///   commit's original author and only takes the committer from here.
///
/// Before this, all three strategies signed as `Plombir Git
/// <noreply@plombir-git.local>`, so a squash erased the author from the base
/// branch's history (card_422fc7bcac73).
#[derive(Debug, Clone, PartialEq, Eq)]
struct MergeIdentity {
    author: GitPerson,
    committer: GitPerson,
}

/// One name/email pair as git writes it into a commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct GitPerson {
    name: String,
    email: String,
}

impl GitPerson {
    /// The account as the web editor's commits already name it: username and
    /// account email (see `repo::service::create_or_update_file`).
    fn of(user: &rg_db::entities::user::Model) -> Self {
        Self {
            name: user.username.clone(),
            email: user.email.clone(),
        }
    }

    /// Plombir Git itself, for commits no person asked for: the merge queue's
    /// rehearsal replay, whose commits never reach a branch.
    fn server() -> Self {
        Self {
            name: MERGE_SIGNATURE_NAME.to_string(),
            email: MERGE_SIGNATURE_EMAIL.to_string(),
        }
    }

    /// Stamped at `time`, the raw `<seconds> <offset>` form gix borrows.
    pub(super) fn signature<'a>(&'a self, time: &'a str) -> gix::actor::SignatureRef<'a> {
        gix::actor::SignatureRef {
            name: self.name.as_str().into(),
            email: self.email.as_str().into(),
            time,
        }
    }
}

/// Resolve [`MergeIdentity`] for `actor_id` merging `pr`.
///
/// The actor was checked to be an active account by [`merge_pr`]; reading it
/// again here is what supplies the name. A pull request whose author account no
/// longer exists is squashed under the merger's name rather than refused: the
/// work is still mergeable, and there is nobody else to credit.
async fn merge_identity(
    db: &DatabaseConnection,
    pr: &PullRequest,
    actor_id: i64,
) -> Result<MergeIdentity> {
    let committer = rg_db::ops::user_ops::find_by_id(db, actor_id)
        .await
        .context("load the merging account")?
        .map(|user| GitPerson::of(&user))
        .ok_or_else(|| crate::error::forbidden("pull request merge requires an active account"))?;
    let author = if pr.author_id == actor_id {
        committer.clone()
    } else {
        rg_db::ops::user_ops::find_by_id(db, pr.author_id)
            .await
            .context("load the pull request author")?
            .map(|user| GitPerson::of(&user))
            .unwrap_or_else(|| committer.clone())
    };
    Ok(MergeIdentity { author, committer })
}

/// The message of a `merge`-strategy commit: GitHub's form, the pull request's
/// title under the generated subject so `git log` says what was merged.
fn merge_commit_message(pr: &PullRequest) -> String {
    let subject = format!("Merge pull request #{} from {}", pr.number, pr.head_branch);
    let title = pr.title.trim();
    if title.is_empty() {
        subject
    } else {
        format!("{subject}\n\n{title}")
    }
}

/// How many squashed commit subjects a squash message lists before it stops.
const SQUASH_MESSAGE_SUBJECTS: usize = 100;

/// The message of a squash commit: `<title> (#N)`, then the pull request's
/// description — or, when it has none, the subjects of the commits the squash
/// replaces, oldest first, the way GitHub fills an empty one.
///
/// The commits are what the author wrote down about the change; a squash that
/// drops both them and the description leaves `git log` a generated line that
/// says nothing (card_422fc7bcac73).
///
/// Then one `Co-authored-by:` trailer for every other person who wrote one of
/// those commits, which is what GitHub and GitLab write: the squash names one
/// author, and without the trailers everyone else's work lands in the base
/// branch under that one name (card_fbdf6fe490e9). People are told apart by
/// email, case-insensitively, as git and GitHub tell them apart; `author`
/// gets none, and neither does anyone the description already credits.
fn squash_commit_message(
    pr: &PullRequest,
    squashed: &SquashedCommits,
    author: &GitPerson,
) -> String {
    let title = pr.title.trim();
    let subject = if title.is_empty() {
        format!(
            "Squash merge pull request #{} from {}",
            pr.number, pr.head_branch
        )
    } else {
        format!("{title} (#{})", pr.number)
    };
    let description = pr.body.as_deref().map(str::trim).unwrap_or_default();
    let body = if !description.is_empty() {
        description.to_string()
    } else {
        let mut listed: Vec<String> = squashed
            .subjects
            .iter()
            .take(SQUASH_MESSAGE_SUBJECTS)
            .map(|subject| format!("* {subject}"))
            .collect();
        if squashed.subjects.len() > SQUASH_MESSAGE_SUBJECTS {
            listed.push(format!(
                "* … and {} more",
                squashed.subjects.len() - SQUASH_MESSAGE_SUBJECTS
            ));
        }
        listed.join("\n")
    };

    let mut credited: HashSet<String> = description
        .lines()
        .filter_map(co_author_trailer)
        .map(|person| person.email.to_lowercase())
        .collect();
    credited.insert(author.email.to_lowercase());
    let trailers: Vec<String> = squashed
        .authors
        .iter()
        .filter(|person| credited.insert(person.email.to_lowercase()))
        .map(|person| format!("Co-authored-by: {} <{}>", person.name, person.email))
        .collect();

    let mut message = subject;
    for section in [body, trailers.join("\n")] {
        if !section.is_empty() {
            message.push_str("\n\n");
            message.push_str(&section);
        }
    }
    message
}

/// The person a `Co-authored-by: Name <email>` line credits, if `line` is one.
fn co_author_trailer(line: &str) -> Option<GitPerson> {
    let (token, value) = line.split_once(':')?;
    if !token.trim().eq_ignore_ascii_case("Co-authored-by") {
        return None;
    }
    trailer_person(value)
}

/// `Name <email>` as a trailer writes a person; `None` without an email.
fn trailer_person(value: &str) -> Option<GitPerson> {
    let value = value.trim().strip_suffix('>')?;
    let (name, email) = value.rsplit_once('<')?;
    let email = email.trim();
    if email.is_empty() {
        return None;
    }
    Some(GitPerson {
        name: name.trim().to_string(),
        email: email.to_string(),
    })
}

/// What a squash of `head` onto `base` replaces, read from the commits
/// themselves.
#[derive(Debug, Default)]
struct SquashedCommits {
    /// Subjects, oldest first.
    subjects: Vec<String>,
    /// Everyone who wrote one of the commits — its author, then whoever its
    /// own `Co-authored-by:` trailers credit — once per email, in order of
    /// first appearance. Taken from the commit objects, not from accounts: a
    /// commit from a fork or a rebase is often by someone with no account here.
    authors: Vec<GitPerson>,
}

/// The commits `head` brings that `base` does not have, oldest first — what a
/// squash of `head` onto `base` replaces.
fn squashed_commits(
    repo: &gix::Repository,
    base: gix::ObjectId,
    head: gix::ObjectId,
) -> Result<SquashedCommits> {
    let walk = repo
        .rev_walk([head])
        .with_hidden([base])
        .sorting(gix::revision::walk::Sorting::ByCommitTime(
            gix::traverse::commit::simple::CommitTimeOrder::NewestFirst,
        ))
        .all()
        .context("failed to walk the commits a squash replaces")?;
    // The walk is newest first; each commit's people are kept together so
    // that reversing the commits keeps an author ahead of their co-authors.
    let mut commits = Vec::new();
    for info in walk {
        let info = info.context("failed to walk the commits a squash replaces")?;
        let commit = info
            .object()
            .context("failed to read a commit a squash replaces")?;
        let signature = commit
            .author()
            .context("failed to read the author of a commit a squash replaces")?;
        let mut people = vec![GitPerson {
            name: signature.name.to_string(),
            email: signature.email.to_string(),
        }];
        let message = commit
            .message()
            .context("failed to read the message of a commit a squash replaces")?;
        if let Some(body) = message.body() {
            people.extend(
                body.trailers()
                    .filter(|trailer| trailer.is_co_authored_by())
                    .filter_map(|trailer| trailer_person(&trailer.value.to_string())),
            );
        }
        commits.push((message.summary().to_string(), people));
    }
    commits.reverse();

    let mut squashed = SquashedCommits::default();
    let mut seen = HashSet::new();
    for (subject, people) in commits {
        squashed.subjects.push(subject);
        for person in people {
            if !person.email.is_empty() && seen.insert(person.email.to_lowercase()) {
                squashed.authors.push(person);
            }
        }
    }
    Ok(squashed)
}

/// The row of `pr` as it ought to be once it is merged.
fn merged_row(mut pr: PullRequest, landed: &LandedMerge, strategy: MergeStrategy) -> PullRequest {
    pr.state = "merged".to_string();
    pr.merge_strategy = Some(format!("{:?}", strategy).to_lowercase());
    pr.merge_commit_sha = Some(landed.merge.clone());
    // What the merged pull request's diff is measured from from now on: the
    // tip it merged onto (card_95b947a371fc).
    pr.base_sha = landed.base.clone();
    // The branch may have been ahead of the row, which follows it only after a
    // while and only as long as the pull request is open.
    if landed.head.is_some() {
        pr.head_sha = landed.head.clone();
    }
    pr.merged_at = Some(Utc::now());
    pr.closed_at = Some(Utc::now());
    pr.updated_at = Utc::now();
    pr.auto_merge_enabled = false;
    pr
}

/// Write `merged`, the [`merged_row`] of a claimed pull request, and close the
/// issues its merge closes.
async fn save_merged_row(db: &DatabaseConnection, merged: &PullRequest) -> Result<Completed> {
    let changes = pull_request::ActiveModel {
        state: Set(merged.state.clone()),
        merge_strategy: Set(merged.merge_strategy.clone()),
        merge_commit_sha: Set(merged.merge_commit_sha.clone()),
        base_sha: Set(merged.base_sha.clone()),
        head_sha: Set(merged.head_sha.clone()),
        auto_merge_enabled: Set(false),
        merged_at: Set(merged.merged_at),
        closed_at: Set(merged.closed_at),
        updated_at: Set(merged.updated_at),
        ..Default::default()
    };
    merge_completion_ops::complete(db, merged.id, changes).await
}

/// Update PR state after a merge this call has just made.
#[allow(clippy::too_many_arguments)]
async fn update_pr_merged(
    db: &impl crate::db::DbPools,
    pr: PullRequest,
    merged_by: Actor,
    landed: LandedMerge,
    strategy: MergeStrategy,
    delivery_tracker: Option<&crate::task_tracker::TaskTracker>,
) -> Result<MergeResult> {
    let pools = db.owned();
    let merged = merged_row(pr, &landed, strategy);
    // Everything from here on is bookkeeping *about* a merge that has already
    // happened: `merge_claimed_pr` wrote the merge commit and moved
    // `refs/heads/<base>` before calling this function, and no `?` can take that
    // back. So a failure below costs its own row and a log line — never the
    // `MergeResult`. That value carries `base_ref_update`, and every caller
    // feeds it to `crate::push_hooks::post_push_hooks`; losing it leaves a merge
    // commit on the branch that no pipeline, webhook or watcher ever hears
    // about, while the caller is told the merge did not happen and, over REST,
    // answers 5xx for a branch that did move (card_1cf8a3004b6d).
    let completed = match save_merged_row(pools.read(), &merged).await {
        Ok(completed) => completed,
        Err(error) => {
            tracing::error!(
                pr_id = merged.id,
                repo_id = merged.repo_id,
                merge_commit_sha = %landed.merge,
                error = %format!("{error:#}"),
                "the merge commit is already on the base branch, but the pull request row could not be marked merged — it stays 'merging' until the server looks for interrupted merges"
            );
            Completed {
                pull_request: merged,
                closed: Vec::new(),
            }
        }
    };
    Ok(announce_merged(
        &pools,
        completed,
        Some(merged_by),
        landed.merge,
        strategy,
        landed.base,
        delivery_tracker,
    )
    .await)
}

/// Tell everybody who has to know that a pull request was merged, and that its
/// merge closed issues. None of it can fail the merge.
///
/// `merged_by` is whose merge everybody is told it was: who pressed the button,
/// turned auto-merge on or put the pull request into the queue. It is `None` for
/// a merge that was interrupted and is only finished here.
#[allow(clippy::too_many_arguments)]
async fn announce_merged(
    pools: &crate::db::Db,
    completed: Completed,
    merged_by: Option<Actor>,
    merge_commit_sha: String,
    strategy: MergeStrategy,
    base_sha_before: Option<String>,
    delivery_tracker: Option<&crate::task_tracker::TaskTracker>,
) -> MergeResult {
    let db = pools.read();
    let Completed {
        pull_request: merged_pr,
        closed: closed_issues,
    } = completed;
    if let Err(error) = rg_db::ops::pr_event_ops::record(
        db,
        merged_pr.repo_id,
        merged_pr.id,
        merged_by.map(Actor::id),
        "pull_request_merged",
        None,
        serde_json::json!({
            "strategy": merged_pr.merge_strategy,
            "commit_sha": merge_commit_sha
        }),
    )
    .await
    {
        tracing::error!(
            pr_id = merged_pr.id,
            repo_id = merged_pr.repo_id,
            merge_commit_sha = %merge_commit_sha,
            error = %format!("{error:#}"),
            "failed to record the pull_request_merged timeline event for a merge that happened"
        );
    }

    // Trigger pull_request.merged webhook
    let merger = match merged_by {
        Some(actor) => {
            crate::notification::best_effort_user_by_id(
                db,
                actor.id(),
                merged_pr.repo_id,
                "pull_request",
                "merger",
            )
            .await
        }
        None => None,
    };
    let merge_payload = serde_json::json!({
        "id": merged_pr.id,
        "repo_id": merged_pr.repo_id,
        "number": merged_pr.number,
        "title": merged_pr.title,
        "merge_commit_sha": merge_commit_sha,
        "strategy": format!("{:?}", strategy).to_lowercase(),
        // Named as GitHub names it, and `null` when there is nobody to name.
        "merged_by": merger.map(|user| serde_json::json!({
            "id": user.id,
            "login": user.username,
        })),
    });
    if let Err(e) = crate::webhook::service::trigger_pr_merged(
        pools,
        merged_pr.repo_id,
        merged_by.map(Actor::id),
        &merge_payload,
    )
    .await
    {
        tracing::warn!(error = %format!("{e:#}"), "failed to trigger PR merged webhook");
    }
    for issue in &closed_issues {
        crate::issue::service::announce_closed(pools, issue, merged_by.map(Actor::id)).await;
    }

    announce_pr_to_watchers(
        pools,
        delivery_tracker,
        merged_pr.repo_id,
        merged_by,
        merged_pr.number,
        &merged_pr.title,
        "merged",
    );

    // A merge does not have to wait for the PR's own pipeline — see
    // `cancel_pull_request_ci` for why `merged` cancels just like `closed`.
    super::ci::cancel_pull_request_ci(db, &merged_pr, "pull request merged").await;

    MergeResult {
        base_ref_update: base_sha_before
            .as_deref()
            .and_then(|before| base_ref_update(&merged_pr.base_branch, before, &merge_commit_sha))
            .map(|update| MergedRef {
                repo_id: merged_pr.repo_id,
                update,
                merged_by: merged_by.map(Actor::id),
            }),
        merge_commit_sha,
        strategy: format!("{:?}", strategy).to_lowercase(),
    }
}

/// Settle which commit this merge is allowed to be about.
///
/// Two independent parties can name one: the caller, which verified something
/// itself (the merge queue's CI ran on a group commit built from one head;
/// auto-merge was woken by a green pipeline for one commit), and branch
/// protection, whose approvals and status checks were counted for one head.
/// Either alone is enough to pin, and the merge is then performed on that
/// object rather than on whatever `refs/heads/<head>` names by the time it runs.
///
/// When both name a commit they must name the *same* one. A caller verifying
/// commit A while the protection rules were satisfied by commit B means neither
/// commit has both halves of the permission to merge, so there is nothing to
/// merge — a `Conflict`, like every other "the state moved under you" answer
/// here, rather than a silent choice between the two.
///
/// `None` from both is the honest unpinned case: nobody judged a commit — an
/// unprotected branch merged by a person pressing the button — and the branch
/// tip is exactly what they asked for.
fn reconcile_pinned_head(
    pr: &PullRequest,
    expected: Option<&str>,
    judged: Option<&str>,
) -> Result<Option<String>> {
    match (expected, judged) {
        (Some(expected), Some(judged)) if expected != judged => {
            // Neither sha reaches the client: which commits a repository holds
            // is not something an error string owes them (H-05), same as
            // `require_pinned_head`.
            tracing::warn!(
                pr_id = pr.id,
                head_branch = %pr.head_branch,
                verified_head_sha = %expected,
                judged_head_sha = %judged,
                "refusing to merge: the verified head and the head branch protection judged are different commits"
            );
            Err(crate::error::head_moved(
                "the pull request head moved after it was verified; retry the merge",
            ))
        }
        (Some(expected), _) => Ok(Some(expected.to_string())),
        (None, judged) => Ok(judged.map(str::to_string)),
    }
}

/// Refuse a merge whose head is no longer the commit the caller verified.
///
/// The queue's guarantee is "CI was green on exactly this content, then it was
/// merged". Between the pass that built the merge group from `pr.head_sha` and
/// this merge, the author can push: the branch — and, for a fork PR, the fetch
/// that re-reads the fork's tip — then names a commit no pipeline ever saw. That
/// is a `Conflict`, the same state answer a moved base branch gets: nothing is
/// wrong with the request, the queue simply rebuilds its group on the new head
/// next pass and asks CI again.
///
/// The message stays free of both shas. It renders verbatim to whoever asked for
/// the merge, and which commits a repository holds is not theirs to learn from
/// an error string (H-05); the pair goes to the log instead.
fn require_pinned_head(pr: &PullRequest, expected: Option<&str>, actual: &str) -> Result<()> {
    let Some(expected) = expected else {
        return Ok(());
    };
    if expected == actual {
        return Ok(());
    }
    tracing::warn!(
        pr_id = pr.id,
        head_branch = %pr.head_branch,
        expected_head_sha = %expected,
        actual_head_sha = %actual,
        "refusing to merge: the pull request head moved after it was verified"
    );
    Err(crate::error::head_moved(
        "the pull request head moved after it was verified; retry the merge",
    ))
}

/// Resolve a full ref name — `refs/forks/<ns>/<branch>` and friends — to its
/// commit id. [`get_ref_sha`] is the `refs/heads/` half of the same job.
pub(super) fn resolve_ref_sha(repo_path: &std::path::Path, ref_name: &str) -> Result<String> {
    let repo = rg_git::repository::open(repo_path)
        .with_context(|| format!("failed to open repository: {:?}", repo_path))?;
    let mut reference = repo
        .try_find_reference(ref_name)
        .with_context(|| format!("failed to look up {ref_name} in repository: {repo_path:?}"))?
        .with_context(|| format!("{ref_name} does not exist in repository: {repo_path:?}"))?;
    let id = reference
        .peel_to_id()
        .with_context(|| format!("failed to resolve {ref_name} in repository: {repo_path:?}"))?;
    Ok(id.to_string())
}

/// Rebase a PR head in an isolated worktree and fast-forward the bare repository's base ref.
///
/// The final push moves the base branch from the tip the head was replayed onto, and from no
/// other: one that advanced, was put back to an older commit or was deleted meanwhile is left
/// alone. It is a push for the hooks of the bare repository, which it runs. Everything before it
/// is [`replay_rebase`], which the merge queue also runs to build the artifact it puts under CI —
/// the rehearsal and the merge are the same replay or the queue's verdict is about a different
/// operation (card_1a416b30dc15).
fn git_rebase_merge(
    repo_path: &std::path::Path,
    base_branch: &str,
    head_ref: &str,
    committer: &GitPerson,
    hold: HoldMerge<'_>,
    marks: &MergeMarks,
) -> Result<String> {
    let canonical_repo = std::fs::canonicalize(repo_path)
        .with_context(|| format!("failed to canonicalize repository: {:?}", repo_path))?;
    let gateway = rg_git::cli_gateway::global_gateway()
        .as_ref()
        .map_err(|e| anyhow::anyhow!("{}", e))?;
    let git = rg_git::invocation::local(gateway);
    let head_sha = resolve_commit(&git, repo_path, head_ref)
        .with_context(|| format!("failed to resolve rebase head: {head_ref}"))?;

    let worktree = RebaseWorktree::new(repo_path, crate::staging::WorktreePurpose::Rebase)?;
    let upstream = format!("origin/{base_branch}");
    // `upstream_sha` is the base the replay was built on, read before the rebase
    // ran: a rejected push below is only the caller's conflict if that moved
    // underneath us.
    let upstream_before = match replay_rebase(
        &git,
        &canonical_repo,
        worktree.path(),
        &upstream,
        &head_sha,
        committer,
    )? {
        RebaseReplay::Replayed { upstream_sha } => upstream_sha,
        // A rebase that stopped is the same *state* outcome the merge and
        // squash strategies already report as a `409`: the request was
        // correct, the server understood it, and the author has something to
        // do about it. Only the strategy differed, so the status must not.
        // What it stopped on stays in the log.
        RebaseReplay::Conflicted { details } => {
            tracing::warn!(
                base_branch,
                head_ref,
                %details,
                "rebase merge stopped on a conflict"
            );
            return Err(crate::error::conflict(
                "rebase conflict: the pull request no longer applies onto the base branch",
            ));
        }
        RebaseReplay::TooLarge => return Err(crate::error::conflict(MERGE_TOO_LARGE)),
    };

    let rebased = bring_replay_home(&git, &canonical_repo, worktree.path())?;
    hold(&upstream_before, &rebased)?;

    let target_ref = format!("{rebased}:refs/heads/{base_branch}");
    // Not a leave to overwrite anything: the replay is on top of that tip.
    let lease = format!("--force-with-lease=refs/heads/{base_branch}:{upstream_before}");
    let receive_pack = rg_git::invocation::receive_pack_option();
    marks.begin(&rebased)?;
    let push = git.run_with_env(
        &[
            "push",
            "--porcelain",
            &receive_pack,
            &lease,
            "origin",
            &target_ref,
        ],
        Some(worktree.path()),
        &[rg_git::kept_refs::SKIP_GONE_REFS],
    )?;
    if !push.success() {
        if push_was_refused(&push.stdout_str()) {
            marks.refused();
        }
        // Split the lost race from our own failures the way
        // `repo::service::push_branch_with_lease` does: ask the repository
        // what the base branch says now, rather than reading the rejection
        // text. A base that moved (or was deleted) while the replay ran is a
        // retriable `409`; a push that failed with the base still where we
        // found it is ours.
        let upstream_now = remote_branch_sha(&git, worktree.path(), base_branch)
            .context("failed to re-read the base branch after a rejected push")?;
        if upstream_now.as_deref() != Some(upstream_before.as_str()) {
            tracing::warn!(
                base_branch,
                head_ref,
                stderr = %push.stderr_str(),
                "base branch advanced while rebasing"
            );
            return Err(base_moved(
                "base branch advanced while rebasing; retry the merge",
            ));
        }
        bail!(
            "rebase merge push failed: {}{}",
            push.stdout_str(),
            push.stderr_str()
        );
    }
    marks.land(&rebased);
    Ok(rebased)
}

/// Whether `git push --porcelain` of one ref says that the ref stayed where it
/// was: this side did not send it, or the other side answered that it refused.
/// A push that ended before that answer (`[remote failure]`, or no line at all)
/// may have moved it.
fn push_was_refused(porcelain: &str) -> bool {
    porcelain.lines().any(|line| {
        line.starts_with("!\t")
            && (line.contains("\t[rejected] ") || line.contains("\t[remote rejected] "))
    })
}

/// Copy what a replay wrote into its clone, which is about to be removed, into
/// the served repository, and answer with the commit it ended on. No ref names
/// it there yet.
fn bring_replay_home(
    git: &rg_git::invocation::LocalGitInvocation<'_>,
    canonical_repo: &std::path::Path,
    worktree: &std::path::Path,
) -> Result<String> {
    git.run(
        &["fetch", "--no-tags", &worktree.to_string_lossy(), "HEAD"],
        Some(canonical_repo),
    )?
    .ensure_success()
    .context("failed to bring the replayed objects into the repository")?;
    let head = git.run(&["rev-parse", "HEAD"], Some(worktree))?;
    head.ensure_success()
        .context("failed to resolve the replayed HEAD")?;
    Ok(head.stdout_str().trim().to_string())
}

/// What the merge queue's rehearsal of the `rebase` strategy produced.
pub(super) enum MergeGroupRebase {
    /// The replay finished: this is the tree it left behind, and the group
    /// commit the queue puts under CI carries it.
    Tree(String),
    /// The replay stopped on something a human has to resolve. The text says
    /// where, for the operator log only.
    Conflict(String),
    /// See [`MERGE_TOO_LARGE`].
    TooLarge,
}

/// Replay `head_sha` onto `base_sha` the way the `rebase` strategy will, and
/// answer with the tree that replay produced.
///
/// This is the queue's rehearsal, so nothing is pushed and no ref moves: the
/// merge group is built out of the returned tree, CI runs on it, and the merge
/// that follows runs [`git_rebase_merge`] over the same [`replay_rebase`].
///
/// `base_sha` is passed as the upstream rather than `origin/<branch>` because
/// the queue has already pinned the base it built the group from; resolving the
/// branch again inside the clone would let the two disagree.
pub(super) fn rebase_group_tree(
    repo_path: &std::path::Path,
    base_sha: &str,
    head_sha: &str,
) -> Result<MergeGroupRebase> {
    let canonical_repo = std::fs::canonicalize(repo_path)
        .with_context(|| format!("failed to canonicalize repository: {:?}", repo_path))?;
    let gateway = rg_git::cli_gateway::global_gateway()
        .as_ref()
        .map_err(|e| anyhow::anyhow!("{}", e))?;
    let git = rg_git::invocation::local(gateway);

    let worktree = RebaseWorktree::new(repo_path, crate::staging::WorktreePurpose::MergeGroup)?;
    // The rehearsal's commits never reach a branch — only their tree does — so
    // nobody's name belongs on them.
    match replay_rebase(
        &git,
        &canonical_repo,
        worktree.path(),
        base_sha,
        head_sha,
        &GitPerson::server(),
    )? {
        RebaseReplay::Conflicted { details } => Ok(MergeGroupRebase::Conflict(details)),
        RebaseReplay::TooLarge => Ok(MergeGroupRebase::TooLarge),
        RebaseReplay::Replayed { .. } => {
            // The caller builds the group commit inside the served repository,
            // so the objects have to be there. They are unreferenced until that
            // commit's ref is published, as the group commit itself is.
            bring_replay_home(&git, &canonical_repo, worktree.path())?;

            let tree = git.run(&["rev-parse", "HEAD^{tree}"], Some(worktree.path()))?;
            tree.ensure_success()
                .context("failed to resolve the replayed tree")?;
            Ok(MergeGroupRebase::Tree(tree.stdout_str().trim().to_string()))
        }
    }
}

/// How a replay ended.
enum RebaseReplay {
    /// Every commit was replayed. The clone's detached `HEAD` is the result, and
    /// `upstream_sha` is where the replay was built from.
    Replayed { upstream_sha: String },
    /// It stopped on something only a human can resolve; the string says where,
    /// for an operator log.
    Conflicted { details: String },
    /// It was not made, or not to its end: see [`MERGE_TOO_LARGE`].
    TooLarge,
}

/// Clone the served repository into `worktree` and replay `head_sha` onto
/// `upstream` there.
///
/// The clone keeps what an interrupted or conflicting replay wrote out of the
/// served repository. Nothing is checked out in it: [`replay_commits`] merges
/// trees, however many files they are.
///
/// The clone borrows the objects of the served repository. Copied, they are read
/// file by file from a directory others write to, and git gives up on the first
/// temporary object that is gone before its turn: another merge at the same
/// moment made this one a server failure.
///
/// The head is addressed by object id rather than by ref because every object is
/// within reach that way: the merge queue rehearses a fork head it fetched by
/// object id, which no ref in this repository names.
///
/// Every step runs through [`rg_git::invocation::local`], the subprocess twin of the isolated
/// open the replay itself uses: what it produces has to be a property of Plombir Git and
/// not of `/etc/gitconfig`, of the `~/.gitconfig` of the account the server runs under, or of
/// the server process's own `GIT_*` (card_dfee2b7016b9).
///
/// `committer` is whoever merged ([`MergeIdentity`]); each replayed commit keeps
/// its own author.
fn replay_rebase(
    git: &rg_git::invocation::LocalGitInvocation<'_>,
    canonical_repo: &std::path::Path,
    worktree: &std::path::Path,
    upstream: &str,
    head_sha: &str,
    committer: &GitPerson,
) -> Result<RebaseReplay> {
    let repo_arg = canonical_repo.to_string_lossy();
    let worktree_arg = worktree.to_string_lossy();
    git.run(
        &[
            "clone",
            "--shared",
            "--no-checkout",
            &repo_arg,
            &worktree_arg,
        ],
        None,
    )?
    .ensure_success()
    .context("failed to create temporary rebase worktree")?;

    let upstream_sha =
        resolve_commit(git, worktree, upstream).context("failed to resolve the rebase upstream")?;
    let id = |sha: &str| gix::ObjectId::from_hex(sha.as_bytes()).context("not a commit id");
    let head = match replay_commits(git, worktree, id(&upstream_sha)?, id(head_sha)?, committer)? {
        Replayed::At(head) => head.to_string(),
        Replayed::Conflicted(details) => return Ok(RebaseReplay::Conflicted { details }),
        Replayed::TooLarge => return Ok(RebaseReplay::TooLarge),
    };
    git.run(&["update-ref", "--no-deref", "HEAD", &head], Some(worktree))?
        .ensure_success()
        .context("failed to detach the clone at the replayed head")?;
    Ok(RebaseReplay::Replayed { upstream_sha })
}

/// The commit `rev` names inside `repo`, as a full object id.
fn resolve_commit(
    git: &rg_git::invocation::LocalGitInvocation<'_>,
    repo: &std::path::Path,
    rev: &str,
) -> Result<String> {
    let output = git.run(
        &["rev-parse", "--verify", &format!("{rev}^{{commit}}")],
        Some(repo),
    )?;
    output.ensure_success()?;
    Ok(output.stdout_str().trim().to_string())
}

/// A throwaway clone that is removed however the replay ends — including the
/// early returns a conflict takes.
///
/// Staged beside the bare repository it replays against rather than in the
/// system temp directory, which is where it used to go. `Drop` covers every
/// outcome this process survives and none of the ones it does not, and a
/// `TMPDIR` nobody sweeps turned a killed rebase into a permanent full clone of
/// the repository. Beside the repository it is inside the tree
/// [`rg_core::staging::sweep_stale_sibling_spools`](crate::staging::sweep_stale_sibling_spools)
/// walks, under a name [`SiblingSpoolTree::Worktree`](crate::staging::SiblingSpoolTree)
/// recognises.
struct RebaseWorktree(std::path::PathBuf);

impl RebaseWorktree {
    fn new(bare_repo: &std::path::Path, purpose: crate::staging::WorktreePurpose) -> Result<Self> {
        let path = crate::staging::worktree_staging_path(bare_repo, purpose, uuid::Uuid::new_v4())
            .with_context(|| {
                format!(
                    "cannot stage a rebase worktree beside {}: the repository path is not \
                     `<owner>/<name>.git`",
                    bare_repo.display()
                )
            })?;
        Ok(Self(path))
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for RebaseWorktree {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.0) {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(path = ?self.0, %error, "failed to remove temporary rebase worktree");
            }
        }
    }
}

/// The commit `origin` currently has for `branch`, or `None` if it has no such
/// branch any more. An unreadable remote is an error, not an absent branch.
fn remote_branch_sha(
    git: &rg_git::invocation::LocalGitInvocation<'_>,
    worktree: &std::path::Path,
    branch: &str,
) -> Result<Option<String>> {
    let refname = format!("refs/heads/{branch}");
    let output = git.run(&["ls-remote", "origin", &refname], Some(worktree))?;
    output
        .ensure_success()
        .context("failed to list the base branch on the served repository")?;
    Ok(output
        .stdout_str()
        .split_whitespace()
        .next()
        .map(str::to_string))
}

/// Require the branch recorded on a pull request to still exist.
///
/// The branch is not request input at this point: it was accepted when the PR
/// was created and may legitimately have been deleted afterwards. Keep that
/// stale resource state separate from a failed repository read so API callers
/// can refresh on 409 and retry on 5xx.
fn require_pull_request_branch(
    repo_path: &std::path::Path,
    kind: &str,
    branch: &str,
) -> Result<()> {
    crate::repo::service::try_get_branch_sha(repo_path, branch)?.ok_or_else(|| {
        crate::error::conflict(format!(
            "pull request {kind} branch '{branch}' no longer exists"
        ))
    })?;
    Ok(())
}

/// Resolve a branch reference to its SHA using gix.
fn get_ref_sha(repo_path: &std::path::Path, branch: &str) -> Result<String> {
    crate::repo::service::try_get_branch_sha(repo_path, branch)?.ok_or_else(|| {
        anyhow::anyhow!(
            "failed to resolve refs/heads/{}: reference does not exist",
            branch
        )
    })
}

// ── Gix merge helpers ───────────────────────────────────────────────────

/// The identity Plombir Git signs the commits nobody asked for with — today
/// only the merge queue's rehearsal replay ([`rebase_group_tree`]).
///
/// Every commit that lands on a branch names people instead
/// ([`MergeIdentity`]). Either way the identity is stated, never looked up:
/// `gix`'s plain `Repository::commit` resolves the author and committer from
/// the host's git configuration, and refused with "Author identity is not
/// configured" in a container while signing with whoever ran `git config
/// --global` on a developer's box.
const MERGE_SIGNATURE_NAME: &str = "Plombir Git";
const MERGE_SIGNATURE_EMAIL: &str = "noreply@plombir-git.local";

/// The `<seconds> +0000` stamp [`GitPerson::signature`] borrows.
///
/// `SignatureRef::time` is the raw git wire form, so it is rendered here rather
/// than borrowed from a config file. UTC, because the server's local zone is an
/// operator's deployment choice and must not end up inside the object a merge
/// produces. Kept separate so the caller owns the string the signature borrows.
pub(super) fn merge_signature_time() -> String {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    format!("{seconds} +0000")
}

/// The refspec that copies a fork's head branch into the base repository's
/// scratch ref.
///
/// Forced, because that ref is a copy of the fork branch and not history the
/// base repository owns. When the ref was shared per branch and outlived the
/// diff, a plain `<src>:<dst>` refspec made the first rewrite of the fork
/// branch — a rebase, an amended commit — a non-fast-forward update git
/// refused, and every diff and merge of that pull request answered `500`.
fn fork_fetch_refspec(fetch_ref: &str, local_ref: &str) -> String {
    format!("+{fetch_ref}:{local_ref}")
}

/// The whole `git fetch` that copies a fork's head branch into the base
/// repository's scratch ref, for the diff and the merge alike.
///
/// `--no-tags`, because a refspec with a destination makes git follow tags by
/// default: every fork tag pointing into the fetched history used to land in
/// the *base* repository's `refs/tags/*` — past tag protection, past the
/// post-push hooks, and left behind by [`ScratchRef`], which removes
/// itself only. A diff of a fork pull request published its tags.
pub(super) fn run_fork_fetch(
    git: &rg_git::cli_gateway::GitCommandGateway,
    head_repo_path: &std::path::Path,
    fetch_ref: &str,
    local_ref: &str,
    base_repo_path: &std::path::Path,
) -> Result<rg_git::cli_gateway::GitOutput> {
    git.run(
        &[
            "fetch",
            "--no-tags",
            &head_repo_path.to_string_lossy(),
            &fork_fetch_refspec(fetch_ref, local_ref),
        ],
        Some(base_repo_path),
    )
}

/// The per-pull-request scratch ref earlier versions left behind.
fn legacy_fork_ref(head_namespace: &str, head_branch: &str) -> String {
    format!("refs/forks/{head_namespace}/{head_branch}")
}

/// Remove the per-pull-request scratch ref an earlier version left in the
/// base repository, if there is one. Quiet when there is not: that is every
/// pull request opened since.
fn discard_legacy_fork_ref(repo_path: &std::path::Path, ref_name: &str) {
    let exists = rg_git::repository::open(repo_path).is_ok_and(|repo| {
        repo.try_find_reference(ref_name)
            .is_ok_and(|reference| reference.is_some())
    });
    if exists {
        if let Err(error) = rg_git::kept_refs::release_blocking(repo_path, &[ref_name.to_string()])
        {
            tracing::warn!(
                ref_name,
                error = %format!("{error:#}"),
                "failed to clean up a pull request's scratch fork ref"
            );
        }
    }
}

/// Refuse a fork pull request whose LFS objects would not fit the base
/// repository's `[limits]` budget, before anything is adopted.
///
/// Only what the base would gain is charged: an object it already stores adds
/// nothing, and one the fork does not store either is left to the "neither
/// repository has it" refusal below. Before the merge, like that refusal, so
/// the author is told while the base branch has not moved.
async fn refuse_adoption_past_budget(
    db: &DatabaseConnection,
    fork: LfsRepository<'_>,
    base: LfsRepository<'_>,
    oids: &[String],
    storage_limits: &crate::storage_quota::StorageLimits,
) -> Result<()> {
    if storage_limits.repo_quota_bytes.is_none() {
        return Ok(());
    }
    let mut incoming = 0_u64;
    for oid in oids {
        let in_base = rg_db::ops::lfs_object_ops::find_by_repo_and_oid(db, base.id, oid).await?;
        if in_base.is_some_and(|row| row.uploaded) {
            continue;
        }
        if let Some(row) = rg_db::ops::lfs_object_ops::find_by_repo_and_oid(db, fork.id, oid)
            .await?
            .filter(|row| row.uploaded)
        {
            incoming = incoming.saturating_add(u64::try_from(row.size).unwrap_or(0));
        }
    }
    crate::storage_quota::check_room(db, base.id, incoming, storage_limits)
        .await
        .map_err(crate::storage_quota::QuotaError::into_service_error)
}

/// Give the base repository of a fork pull request every LFS object in
/// `oids` it does not store yet, taking them from the fork.
///
/// Refused as a `Conflict` when an object is in neither repository: the author
/// committed a pointer and never ran `git lfs push`, so merging would publish a
/// pointer to nothing. That is the author's to fix and retry, not a server
/// failure, and the message names the objects so they can.
async fn adopt_fork_lfs_objects(
    db: &DatabaseConnection,
    repo_root: &std::path::Path,
    pr: &PullRequest,
    fork: LfsRepository<'_>,
    base: LfsRepository<'_>,
    oids: &[String],
    storage_limits: &crate::storage_quota::StorageLimits,
) -> Result<()> {
    if oids.is_empty() {
        return Ok(());
    }
    refuse_adoption_past_budget(db, fork, base, oids, storage_limits).await?;
    let adopted = crate::lfs::service::adopt_objects(
        db,
        &crate::blob_storage::instance_blob_storage(repo_root),
        repo_root,
        fork,
        base,
        oids,
    )
    .await?;
    if adopted.adopted > 0 {
        tracing::info!(
            pr_id = pr.id,
            repo_id = base.id,
            fork_repo_id = fork.id,
            adopted = adopted.adopted,
            "gave the base repository the LFS objects a fork pull request brings"
        );
    }
    if adopted.missing.is_empty() {
        return Ok(());
    }

    const LISTED: usize = 20;
    let mut listed = adopted.missing[..adopted.missing.len().min(LISTED)].join(", ");
    if adopted.missing.len() > LISTED {
        listed.push_str(&format!(" and {} more", adopted.missing.len() - LISTED));
    }
    Err(crate::error::conflict(format!(
        "this pull request points at {} Git LFS object(s) that neither {}/{} nor the fork \
         {}/{} stores: {listed}. Upload them to the fork (`git lfs push --all <fork remote> \
         {}`) and merge again.",
        adopted.missing.len(),
        base.owner,
        base.name,
        fork.owner,
        fork.name,
        pr.head_branch,
    )))
}

/// Perform a `--no-ff` merge using gix merge_commits API.
/// Creates a merge commit with two parents (the selected base + `head_ref`).
fn gix_merge_no_ff(
    repo_path: &std::path::Path,
    base_branch: &str,
    head_ref: &str,
    message: &str,
    merger: &GitPerson,
    hold: HoldMerge<'_>,
    marks: &MergeMarks,
) -> Result<String> {
    // `rg_git::repository::open`, not `gix::open`: the bytes of a merge must not
    // depend on the machine — see [`plombir_git_merge_options`].
    let repo = rg_git::repository::open(repo_path)
        .with_context(|| format!("failed to open repository: {:?}", repo_path))?;

    let base_ref = format!("refs/heads/{base_branch}");
    let our_commit = repo
        .rev_parse_single(base_ref.as_str())
        .map_err(|e| anyhow::anyhow!("failed to resolve {base_ref}: {e}"))?;
    let their_commit = repo
        .rev_parse_single(head_ref)
        .with_context(|| format!("failed to resolve merge ref '{}'", head_ref))?;

    let merged_tree_id = gix_merge_commits_to_tree(&repo, our_commit, their_commit, head_ref)?;

    // Create merge commit (two parents).
    //
    // `new_commit_as`, not `new_commit`: the latter reads the identity out of the
    // host's git configuration — see [`MERGE_SIGNATURE_NAME`].
    let stamp = merge_signature_time();
    let merged = repo
        .new_commit_as(
            merger.signature(&stamp),
            merger.signature(&stamp),
            message,
            merged_tree_id.detach(),
            [our_commit.detach(), their_commit.detach()],
        )
        .map_err(|e| anyhow::anyhow!("failed to create merge commit: {}", e))?
        .id;

    let ours = our_commit.detach();
    hold(&ours.to_string(), &merged.to_string())?;
    advance_base_branch(
        &repo,
        &base_ref,
        ours,
        merged,
        merger.signature(&stamp),
        marks,
    )?;
    Ok(merged.to_string())
}

/// Marks a merge that somebody else's change of the base branch came before. It
/// was not made, and may be made again on the new tip.
#[derive(Debug, thiserror::Error)]
#[error("the base branch moved while a merge into it was made")]
struct BaseMoved;

/// The refusal of a merge whose base branch is not where it was made onto.
fn base_moved(message: &str) -> anyhow::Error {
    crate::error::conflict(message).context(BaseMoved)
}

/// Whether `error` is of a merge that lost the base branch to somebody else, and
/// the same request may well succeed now.
pub(super) fn lost_the_base(error: &anyhow::Error) -> bool {
    error.downcast_ref::<BaseMoved>().is_some()
}

/// Move `base_ref` from the tip a merge was made onto to the merge, or fail if
/// it is no longer there.
///
/// One transaction with the marks of the merge: all of its refs are locked and
/// the old tip compared before the first is written, and they are written in the
/// order given here. So the branch does not move without its marks, and a crash
/// between two of the writes leaves `publishing` without `landed`.
fn advance_base_branch(
    repo: &gix::Repository,
    base_ref: &str,
    from: gix::ObjectId,
    to: gix::ObjectId,
    committer: gix::actor::SignatureRef<'_>,
    marks: &MergeMarks,
) -> Result<()> {
    use rg_git::ref_transaction::{change_refs, RefChange, Was};

    // The edit of what a symbolic name stands for would be put behind the others,
    // and `landed` has to be the last.
    let mut branch = repo
        .try_find_reference(base_ref)
        .map_err(|e| anyhow::anyhow!("failed to find {base_ref}: {e}"))?
        .ok_or_else(|| base_moved(BASE_MOVED))?;
    while let Some(next) = branch.follow() {
        branch = next.map_err(|e| anyhow::anyhow!("failed to follow {base_ref}: {e}"))?;
    }
    let (branch, old, new) = (
        branch.name().as_bstr().to_string(),
        from.to_string(),
        to.to_string(),
    );
    let change = |name, was| RefChange {
        name,
        to: Some(&new),
        was,
    };
    let changes = [
        change(&marks.publishing, Was::Anything),
        change(&branch, Was::At(&old)),
        change(&marks.landed, Was::Anything),
    ];
    marks.moves_the_branch();
    let moved = change_refs(
        repo.git_dir(),
        &changes,
        "merge pull request",
        Some(committer),
    );
    if let Err(error) = moved {
        // Asked of the repository, not of the error: whoever held the lock may
        // have been the one to move the branch.
        let tip = branch_commit(repo, base_ref)?;
        if tip != Some(from) && tip != Some(to) {
            tracing::warn!(base_ref, error = %format!("{error:#}"),
                "the base branch moved under a merge");
            return Err(base_moved(BASE_MOVED));
        }
        return Err(error.context(format!("failed to move {base_ref} to the merge")));
    }
    marks.clear();
    Ok(())
}

const BASE_MOVED: &str = "the base branch moved while this was being merged; retry the merge";

/// The commit `branch_ref` is at now, or nothing if it is gone.
fn branch_commit(repo: &gix::Repository, branch_ref: &str) -> Result<Option<gix::ObjectId>> {
    let Some(mut reference) = repo
        .try_find_reference(branch_ref)
        .map_err(|e| anyhow::anyhow!("failed to look up {branch_ref}: {e}"))?
    else {
        return Ok(None);
    };
    let id = reference
        .peel_to_id()
        .map_err(|e| anyhow::anyhow!("failed to resolve {branch_ref}: {e}"))?;
    Ok(Some(id.detach()))
}

/// Perform a squash merge: merge commits, then create a single-parent commit.
fn gix_squash_merge(
    repo_path: &std::path::Path,
    pr: &PullRequest,
    head_ref: &str,
    identity: &MergeIdentity,
    hold: HoldMerge<'_>,
    marks: &MergeMarks,
) -> Result<String> {
    let base_branch = pr.base_branch.as_str();
    // Opened the same way `gix_merge_no_ff` is, and for the same reason.
    let repo = rg_git::repository::open(repo_path)
        .with_context(|| format!("failed to open repository: {:?}", repo_path))?;

    let base_ref = format!("refs/heads/{base_branch}");
    let our_commit = repo
        .rev_parse_single(base_ref.as_str())
        .map_err(|e| anyhow::anyhow!("failed to resolve {base_ref}: {e}"))?;
    let their_commit = repo
        .rev_parse_single(head_ref)
        .with_context(|| format!("failed to resolve merge ref '{}'", head_ref))?;

    let merged_tree_id = gix_merge_commits_to_tree(&repo, our_commit, their_commit, head_ref)?;

    let squashed = squashed_commits(&repo, our_commit.detach(), their_commit.detach())?;
    let message = squash_commit_message(pr, &squashed, &identity.author);

    // Squash merge: single-parent commit, authored by the pull request's author
    // and committed by the merger — see [`MergeIdentity`], and
    // [`MERGE_SIGNATURE_NAME`] for why not `repo.new_commit`.
    let stamp = merge_signature_time();
    let merged = repo
        .new_commit_as(
            identity.committer.signature(&stamp),
            identity.author.signature(&stamp),
            message.as_str(),
            merged_tree_id.detach(),
            [our_commit.detach()],
        )
        .map_err(|e| anyhow::anyhow!("failed to create squash commit: {}", e))?
        .id;

    let ours = our_commit.detach();
    hold(&ours.to_string(), &merged.to_string())?;
    advance_base_branch(
        &repo,
        &base_ref,
        ours,
        merged,
        identity.committer.signature(&stamp),
        marks,
    )?;
    Ok(merged.to_string())
}

/// The merge semantics Plombir Git guarantees, written down instead of looked up.
///
/// `repo.tree_merge_options()` is the natural-looking call and the wrong one:
/// it *reads* `merge.renames`, `merge.renameLimit`, `diff.renames`,
/// `merge.conflictStyle` and `diff.algorithm` out of whatever configuration the
/// repository was opened with. Opening through [`rg_git::repository::open`]
/// already puts the host's `/etc/gitconfig`, `~/.gitconfig` and `GIT_*` out of
/// reach, but a lookup would still leave the answer to "what tree does this
/// pull request merge to" as a property of a config file rather than of
/// Plombir Git — and that answer has to be identical on every instance.
///
/// The values below are git's own defaults, i.e. exactly what an unconfigured
/// host produced before: rename tracking on at 50% similarity with a
/// 1000-entry limit, Myers diff, conflicts kept in `merge` style with
/// 7-character markers. The struct is spelled out field by field on purpose —
/// a knob gix adds later then breaks the build here instead of quietly
/// defaulting to whatever the upstream default happens to be.
///
/// This owns the tree options; [`plombir_git_merge_resource_cache`] separately
/// owns the blob platform that applies them. Both halves are required because
/// gix's convenience `Repository::merge_commits` constructs that platform from
/// repository configuration internally.
fn plombir_git_merge_options() -> gix::merge::commit::Options {
    use gix::merge::blob::builtin_driver::text;

    gix::merge::plumbing::tree::Options {
        rewrites: Some(gix::diff::Rewrites::default()),
        blob_merge: gix::merge::blob::platform::merge::Options {
            is_virtual_ancestor: false,
            resolve_binary_with: None,
            text: text::Options {
                diff_algorithm: gix::diff::blob::Algorithm::Myers,
                conflict: text::Conflict::Keep {
                    style: text::ConflictStyle::Merge,
                    marker_size: text::Conflict::DEFAULT_MARKER_SIZE
                        .try_into()
                        .expect("git's default conflict marker size is not zero"),
                },
            },
        },
        blob_merge_command_ctx: Default::default(),
        fail_on_conflict: None,
        marker_size_multiplier: 0,
        symlink_conflicts: None,
        tree_conflicts: None,
    }
    .into()
}

/// Build the blob-merge platform from Plombir Git-owned policy.
///
/// `Repository::merge_resource_cache` deliberately follows Git configuration:
/// repository-local `merge.default`, `merge.renormalize`, custom
/// `merge.<name>` drivers and `core.bigFileThreshold` all affect it even when
/// the repository was opened with isolated host permissions. A server merge
/// must instead depend only on committed attributes and the explicit options
/// below. Named attributes still select gix's built-in `text`, `binary` and
/// `union` drivers; no command from `.git/config` is admitted.
fn plombir_git_merge_resource_cache(
    repo: &gix::Repository,
    attributes: AttributeFiles,
) -> Result<gix::merge::blob::Platform> {
    let worktree_filter = gix::filter::plumbing::Pipeline::new(
        Default::default(),
        repo.object_hash(),
        Default::default(),
    );
    let filter = gix::merge::blob::Pipeline::new(
        Default::default(),
        worktree_filter,
        gix::merge::blob::pipeline::Options {
            large_file_threshold_bytes: PLOMBIR_GIT_LARGE_FILE_THRESHOLD_BYTES,
        },
    );

    Ok(gix::merge::blob::Platform::new(
        filter,
        gix::merge::blob::pipeline::Mode::ToGit,
        plombir_git_committed_attribute_stack(repo, attributes)?,
        Vec::new(),
        Default::default(),
    ))
}

/// Merge two commits through gix plumbing while owning both resource caches.
fn plombir_git_merge_commits<'repo>(
    repo: &'repo gix::Repository,
    our_commit: gix::Id<'repo>,
    their_commit: gix::Id<'repo>,
    labels: gix::merge::blob::builtin_driver::text::Labels<'_>,
    attributes: AttributeFiles,
) -> Result<gix::merge::plumbing::commit::Outcome<'repo>> {
    use gix::prelude::ObjectIdExt as _;

    let mut diff_cache = plombir_git_diff_resource_cache(repo, attributes.clone())?;
    let mut blob_merge = plombir_git_merge_resource_cache(repo, attributes)?;
    let commit_graph = repo.commit_graph_if_enabled()?;
    let mut graph = repo.revision_graph(commit_graph.as_ref());

    Ok(gix::merge::plumbing::commit(
        our_commit.detach(),
        their_commit.detach(),
        labels,
        &mut graph,
        &mut diff_cache,
        &mut blob_merge,
        repo,
        &mut |id| id.to_owned().attach(repo).shorten_or_id().to_string(),
        plombir_git_merge_options().into(),
    )?)
}

/// What [`plombir_git_merge_trees`] made.
pub(super) enum TreeMerge {
    /// The merged tree, written.
    Clean(gix::ObjectId),
    /// Nothing to be written: so many conflicts need a person.
    Conflicted(usize),
}

/// Merge two trees by what each changes in `base`, the way
/// [`plombir_git_merge_commits`] merges two commits.
pub(super) fn plombir_git_merge_trees(
    repo: &gix::Repository,
    base: gix::ObjectId,
    ours: gix::ObjectId,
    theirs: gix::ObjectId,
    attributes: AttributeFiles,
) -> Result<TreeMerge> {
    let options: gix::merge::plumbing::commit::Options = plombir_git_merge_options().into();
    let mut diff_cache = plombir_git_diff_resource_cache(repo, attributes.clone())?;
    let mut blob_merge = plombir_git_merge_resource_cache(repo, attributes)?;
    let outcome = gix::merge::plumbing::tree(
        &base,
        &ours,
        &theirs,
        // Only a conflict would show them, and none is written.
        Default::default(),
        repo,
        |blob| gix::objs::Write::write_buf(repo, gix::objs::Kind::Blob, blob),
        &mut Default::default(),
        &mut diff_cache,
        &mut blob_merge,
        options.tree_merge,
    )
    .map_err(|e| anyhow::anyhow!("merge failed: {}", e))?;
    write_merged_tree(repo, outcome)
}

/// Write the tree of a merge that left nothing to a person.
///
/// What git would leave to one is asked for by name: gix lists the conflicts it
/// has resolved, too (see [`gix_merge_commits_to_tree`]).
fn write_merged_tree(
    repo: &gix::Repository,
    mut outcome: gix::merge::plumbing::tree::Outcome<'_>,
) -> Result<TreeMerge> {
    let unresolved = gix::merge::tree::TreatAsUnresolved::git();
    let conflicts = outcome.conflicts.iter();
    let count = conflicts.filter(|it| it.is_unresolved(unresolved)).count();
    if count > 0 {
        return Ok(TreeMerge::Conflicted(count));
    }
    let tree = outcome
        .tree
        .write(|tree| repo.write_object(tree).map(|id| id.detach()))
        .map_err(|e| anyhow::anyhow!("failed to write merged tree: {}", e))?;
    Ok(TreeMerge::Clean(tree))
}

/// Why a merge past [`rg_git::merge_walk::attributes_within_limits`] was not made.
pub(super) const MERGE_TOO_LARGE: &str =
    "the merge could not be checked: the pull request and its base branch change too many files \
     for the server to merge them, or the attributes of these files are too large; merge them in \
     a clone and push the result";

/// Core merge logic: merge two commits and write the merged tree.
///
/// The conflict gate here is `has_unresolved_conflicts`, not the length of
/// `outcome.tree_merge.conflicts`, and the difference is the whole behaviour of
/// the merge endpoint. `gix` documents that list as "conflicts might have been
/// auto-resolved, but they are listed here for completeness": two branches that
/// edited *different lines of the same file* produce an entry there whose
/// resolution is `Ok(…)` and whose merged blob is already computed. Rejecting on
/// a non-empty list therefore rejected every pull request whose two sides
/// touched one file — most of them — with a `409` telling the author to resolve
/// a conflict that does not exist, and accepted only the merges where no content
/// was merged at all. `TreatAsUnresolved::git()` is git's own definition of
/// "still needs a human", which is the question this gate meant to ask.
fn gix_merge_commits_to_tree<'repo>(
    repo: &'repo gix::Repository,
    our_commit: gix::Id<'repo>,
    their_commit: gix::Id<'repo>,
    their_label: &str,
) -> Result<gix::Id<'repo>> {
    use gix::prelude::ObjectIdExt as _;

    let Some(attributes) = rg_git::merge_walk::attributes_within_limits(
        repo,
        our_commit.detach(),
        their_commit.detach(),
    )?
    else {
        return Err(crate::error::conflict(MERGE_TOO_LARGE));
    };

    let labels = gix::merge::blob::builtin_driver::text::Labels {
        current: Some("HEAD".into()),
        other: Some(their_label.into()),
        ancestor: None, // auto-determined from merge-base
    };

    let outcome = plombir_git_merge_commits(repo, our_commit, their_commit, labels, attributes)
        .map_err(|e| anyhow::anyhow!("merge failed: {}", e))?;
    match write_merged_tree(repo, outcome.tree_merge)? {
        TreeMerge::Clean(tree) => Ok(tree.attach(repo)),
        TreeMerge::Conflicted(count) => {
            tracing::warn!("merge has {} unresolved conflict(s)", count);
            Err(crate::error::conflict(format!(
                "merge conflict detected: {} files with conflicts",
                count
            )))
        }
    }
}

#[cfg(test)]
mod number_allocation_tests {
    use super::*;

    /// A file-backed database with a pool: two creates have to be able to reach
    /// their inserts at the same time, which one shared in-memory connection
    /// cannot do.
    async fn repo_fixture(name: &str) -> (tempfile::TempDir, DatabaseConnection, i64, i64) {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = rg_db::connect_with_pool(
            &format!("sqlite://{}?mode=rwc", dir.path().join("t.db").display()),
            rg_db::TEST_CONNECT_TIMEOUT_SECS,
            60,
            4,
        )
        .await
        .expect("connect sqlite");
        rg_db::run_migrations(&db).await.expect("run migrations");

        let user = rg_db::ops::user_ops::create_user(
            &db,
            name,
            &format!("{name}@example.invalid"),
            "",
            name,
        )
        .await
        .expect("create user");
        let now = Utc::now();
        let repo = rg_db::ops::repo_ops::create(
            &db,
            rg_db::entities::repository::ActiveModel {
                id: sea_orm::NotSet,
                owner_id: Set(user.id),
                name: Set(name.to_string()),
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
        .expect("create repo row");

        (dir, db, user.id, repo.id)
    }

    #[tokio::test]
    async fn an_unknown_commit_of_the_link_keeps_the_recorded_pull_request() {
        use sea_orm::ActiveModelTrait as _;
        let (_dir, db, bot, repo) = repo_fixture("prcommit").await;
        let mut model = pr_model(repo, bot, "work");
        model.number = Set(1);
        let pr = model.insert(&db).await.unwrap();
        let run = rg_db::entities::agent_run::ActiveModel {
            bot_id: Set(bot),
            repository_id: Set(repo),
            triggered_by: Set(bot),
            trigger_key: Set("one".into()),
            iteration: Set(1),
            active: Set(Some(true)),
            status: Set("running".into()),
            created_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();
        assert!(
            rg_db::ops::agent_run_ops::record_opened_pull_request(&db, run.id, pr.id)
                .await
                .unwrap()
        );
        // The database committed the pair. Only its acknowledgement was lost.
        let lost = anyhow::anyhow!("lost acknowledgement").context(rg_db::CommitOutcomeUnknown);
        let answer = finish_link(&db, run.id, &pr, Err(lost)).await;
        assert!(pull_request_ops::find_by_id(&db, pr.id)
            .await
            .unwrap()
            .is_some());
        assert!(answer.is_ok());
    }

    fn pr_model(repo_id: i64, author_id: i64, title: &str) -> pull_request::ActiveModel {
        let now = Utc::now();
        pull_request::ActiveModel {
            id: sea_orm::NotSet,
            repo_id: Set(repo_id),
            number: sea_orm::NotSet,
            title: Set(title.to_string()),
            body: Set(None),
            state: Set("open".to_string()),
            is_draft: Set(false),
            auto_merge_enabled: Set(false),
            auto_merge_strategy: Set(None),
            auto_merge_enabled_by_id: Set(None),
            auto_merge_enabled_at: Set(None),
            author_id: Set(author_id),
            reviewer_id: Set(None),
            head_branch: Set(format!("{title}-head")),
            base_branch: Set("main".to_string()),
            head_sha: Set(None),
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
            original_author: sea_orm::NotSet,
            original_author_id: sea_orm::NotSet,
            original_service: sea_orm::NotSet,
            closing_issues: sea_orm::NotSet,
        }
    }

    /// Both creates read the same `MAX(number) + 1` before either writes — the
    /// exact interleaving the UNIQUE index used to turn into a 500 for whoever
    /// was second. Held open by a barrier rather than by timing, so the window
    /// is opened on every run.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_creates_on_one_read_take_two_numbers() {
        let (_dir, db, user_id, repo_id) = repo_fixture("prrace").await;

        let same_read = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let gate = |barrier: std::sync::Arc<tokio::sync::Barrier>| {
            move |attempt: usize| {
                let barrier = barrier.clone();
                async move {
                    if attempt == 1 {
                        barrier.wait().await;
                    }
                }
            }
        };

        let first = insert_with_repo_number_gated(
            &db,
            repo_id,
            user_id,
            pr_model(repo_id, user_id, "first"),
            None,
            gate(same_read.clone()),
        );
        let second = insert_with_repo_number_gated(
            &db,
            repo_id,
            user_id,
            pr_model(repo_id, user_id, "second"),
            None,
            gate(same_read.clone()),
        );

        let (first, second) = tokio::join!(first, second);
        let first = first.expect("the first create of a same-read pair succeeds");
        let second = second.expect("losing the number is not the caller's failure");

        let mut numbers = [first.number, second.number];
        numbers.sort_unstable();
        assert_eq!(
            numbers,
            [1, 2],
            "both correct creates keep a number, and the numbers are consecutive"
        );
    }

    /// An imported pull request keeps the number it had at its source, gaps
    /// and all, and one whose number is already held here is refused rather
    /// than moved to the next free one: a moved number is a `#45` that now
    /// means somebody else's pull request.
    #[tokio::test]
    async fn a_source_number_is_written_as_is_and_never_moved() {
        let (_dir, db, user_id, repo_id) = repo_fixture("prsource").await;

        let imported =
            insert_with_source_number(&db, 61, pr_model(repo_id, user_id, "from GitHub"))
                .await
                .expect("a free source number is written");
        assert_eq!(imported.number, 61);

        let error =
            insert_with_source_number(&db, 61, pr_model(repo_id, user_id, "imported twice"))
                .await
                .expect_err("a held source number is not renumbered");
        assert!(rg_db::is_unique_violation_anyhow(&error), "{error:#}");
        assert!(
            format!("{error:#}").contains("pull request #61 already exists"),
            "{error:#}"
        );

        let next = insert_with_repo_number(&db, repo_id, pr_model(repo_id, user_id, "native"))
            .await
            .unwrap();
        assert_eq!(
            next.number, 62,
            "a native create continues after the import"
        );
    }

    /// The loss itself, on every run rather than only when the scheduler
    /// arranges it: the seam commits a competing row under the number this
    /// create just read, before the create writes. The insert is not inside a
    /// transaction here, so what meets it is the UNIQUE index itself on every
    /// backend.
    #[tokio::test]
    async fn a_number_taken_between_read_and_write_is_re_read() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let (_dir, db, user_id, repo_id) = repo_fixture("prthief").await;
        let planted = std::sync::Arc::new(AtomicBool::new(false));

        let pr = insert_with_repo_number_gated(
            &db,
            repo_id,
            user_id,
            pr_model(repo_id, user_id, "mine"),
            None,
            |attempt| {
                let db = db.clone();
                let planted = planted.clone();
                async move {
                    // Once: the second attempt must find the number gone and
                    // settle on the next one, not lose it again forever.
                    if attempt == 1 && !planted.swap(true, Ordering::SeqCst) {
                        sea_orm::ConnectionTrait::execute_unprepared(
                            &db,
                            "INSERT INTO pull_requests (repo_id, number, title, state, is_draft, \
                             auto_merge_enabled, author_id, head_branch, base_branch, created_at, \
                             updated_at) VALUES (1, 1, 'taken first', 'open', 0, 0, 1, 'thief', \
                             'main', '2026-01-01 00:00:00+00:00', '2026-01-01 00:00:00+00:00')",
                        )
                        .await
                        .expect("someone else takes the number");
                    }
                }
            },
        )
        .await
        .expect("losing the number is not the caller's failure");

        assert_eq!(
            pr.number, 2,
            "the loser re-reads the maximum instead of reporting a failed create"
        );
        assert_eq!(pr.title, "mine", "and it is this call's row that survives");
    }

    /// The retry is for one specific loss. A create that fails for a reason
    /// re-reading cannot fix must come back as an error on the first attempt,
    /// not be spun on until the attempt budget runs out.
    #[tokio::test]
    async fn a_broken_pull_requests_table_is_still_an_error() {
        let (_dir, db, user_id, repo_id) = repo_fixture("prbroken").await;
        sea_orm::ConnectionTrait::execute_unprepared(&db, "DROP TABLE pull_requests")
            .await
            .expect("take the pull_requests table away");

        let error = insert_with_repo_number(&db, repo_id, pr_model(repo_id, user_id, "x"))
            .await
            .expect_err("an unusable pull_requests table is a failed create");
        let chain = format!("{error:#}");
        assert!(
            chain.contains("no such table: pull_requests"),
            "the backend's own reason must survive, got: {chain}"
        );
        assert!(
            !chain.contains("stayed contended"),
            "a missing table is not a lost race, got: {chain}"
        );
    }

    /// Round 2 #6: concurrent PR PATCHes decide `reopened`, `closed`, and
    /// `draft_changed` from the locked row inside the write transaction, so
    /// parallel updates neither miss nor duplicate `ready_for_review` / `reopened`.
    #[tokio::test]
    async fn update_pr_locked_transitions_prevent_duplicate_and_missed_draft_and_reopen() {
        let (dir, db, user_id, repo_id) = repo_fixture("prlocktrans").await;
        let mut model = pr_model(repo_id, user_id, "feat");
        model.is_draft = Set(false);
        let pr = insert_with_repo_number(&db, repo_id, model)
            .await
            .expect("insert PR");
        let root = dir.path().to_path_buf();

        // 1. A sees ready PR (`is_draft = false`) and sends `draft: false`.
        // Before A enters the write tx, B converts it to draft (`is_draft = true`).
        // A's locked write actually flips `true -> false` and must report `Some(false)`.
        let db_b = db.clone();
        let root_b = root.clone();
        let out_a = update_pr_gated(
            &db,
            &root,
            repo_id,
            pr.number,
            None,
            None,
            None,
            Some(false),
            None,
            None,
            user_id,
            None,
            || async move {
                let b = update_pr(
                    &db_b,
                    &root_b,
                    repo_id,
                    pr.number,
                    None,
                    None,
                    None,
                    Some(true),
                    None,
                    None,
                    user_id,
                    None,
                )
                .await
                .unwrap();
                assert_eq!(b.draft_changed, Some(true));
            },
        )
        .await
        .unwrap();
        assert_eq!(
            out_a.draft_changed,
            Some(false),
            "ready_for_review transition must not be missed when B converted PR to draft in between"
        );
        assert!(!out_a.pull_request.is_draft);

        // 2. Convert back to draft; A edits title only (`is_draft: None`) while
        // B marks ready (`is_draft: Some(false)`). A must NOT report `draft_changed`.
        update_pr(
            &db,
            &root,
            repo_id,
            pr.number,
            None,
            None,
            None,
            Some(true),
            None,
            None,
            user_id,
            None,
        )
        .await
        .unwrap();
        let db_b = db.clone();
        let root_b = root.clone();
        let title_out = update_pr_gated(
            &db,
            &root,
            repo_id,
            pr.number,
            Some("Updated title".to_string()),
            None,
            None,
            None,
            None,
            None,
            user_id,
            None,
            || async move {
                let b = update_pr(
                    &db_b,
                    &root_b,
                    repo_id,
                    pr.number,
                    None,
                    None,
                    None,
                    Some(false),
                    None,
                    None,
                    user_id,
                    None,
                )
                .await
                .unwrap();
                assert_eq!(b.draft_changed, Some(false));
            },
        )
        .await
        .unwrap();
        assert_eq!(
            title_out.draft_changed, None,
            "title-only edit must not duplicate ready_for_review"
        );
        assert!(!title_out.pull_request.is_draft);

        // 3. Two simultaneous undrafts on a draft PR: B commits first (`Some(false)`),
        // then A enters the lock and sees `before_is_draft == false`, reporting `None`.
        update_pr(
            &db,
            &root,
            repo_id,
            pr.number,
            None,
            None,
            None,
            Some(true),
            None,
            None,
            user_id,
            None,
        )
        .await
        .unwrap();
        let db_b = db.clone();
        let root_b = root.clone();
        let second_undraft = update_pr_gated(
            &db,
            &root,
            repo_id,
            pr.number,
            None,
            None,
            None,
            Some(false),
            None,
            None,
            user_id,
            None,
            || async move {
                let b = update_pr(
                    &db_b,
                    &root_b,
                    repo_id,
                    pr.number,
                    None,
                    None,
                    None,
                    Some(false),
                    None,
                    None,
                    user_id,
                    None,
                )
                .await
                .unwrap();
                assert_eq!(b.draft_changed, Some(false));
            },
        )
        .await
        .unwrap();
        assert_eq!(
            second_undraft.draft_changed, None,
            "second concurrent undraft must not duplicate ready_for_review"
        );

        // 4. Reopen race: close PR, then A edits title only (`state: None`) while
        // B reopens it (`reopened: true`). A must report `reopened == false`.
        let closed = update_pr(
            &db,
            &root,
            repo_id,
            pr.number,
            None,
            None,
            Some("closed".to_string()),
            None,
            None,
            None,
            user_id,
            None,
        )
        .await
        .unwrap();
        assert!(closed.closed);
        let db_b = db.clone();
        let root_b = root.clone();
        let title_while_reopen = update_pr_gated(
            &db,
            &root,
            repo_id,
            pr.number,
            Some("Title during reopen".to_string()),
            None,
            None,
            None,
            None,
            None,
            user_id,
            None,
            || async move {
                // Reopen directly in DB so `hold_base` does not need a bare git repo here.
                let updated = pull_request_ops::change(
                    &db_b,
                    pr.id,
                    Some("closed"),
                    pull_request::ActiveModel {
                        state: Set("open".to_string()),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
                assert!(updated);
                let _ = root_b;
            },
        )
        .await
        .unwrap();
        assert!(
            !title_while_reopen.reopened,
            "title-only edit must not claim another request's reopen"
        );
        assert!(!title_while_reopen.closed);
    }
}

/// `card_318ec3e56901` — the tree a pull request merges to must be a property of
/// Plombir Git, not of the machine the instance was deployed on.
///
/// The three ownership boundaries use different probes:
///
/// * the merge *options* (`merge.renames`, `merge.conflictStyle`,
///   `diff.algorithm`) are Plombir Git's own values now, so they hold even against
///   configuration written inside the repository — the one placement an isolated
///   open cannot filter out;
/// * the blob-merge platform ignores repository-local `merge.default`,
///   `merge.renormalize`, `merge.<name>.driver` and `core.bigFileThreshold`;
/// * committed `.gitattributes` remains authoritative, including its built-in
///   merge-driver selection.
///
/// Each test merges its fixture twice: once the way Plombir Git merges now, and
/// once the way it merged before (`gix::open` + `repo.tree_merge_options()`,
/// kept alive as [`merged_tree_the_old_way`]). That second half is what proves
/// the planted configuration genuinely reaches a merge — without it, "the tree
/// did not change" would be just as true of a probe that missed its target.
///
/// The production half runs through [`super::gix_merge_commits_to_tree`]. The
/// controls call `Repository::merge_commits` directly so a test can prove the
/// planted setting reaches gix's default cache without letting it leak back into
/// production.
///
/// The conflict gate those entry points apply is covered next door, in
/// [`super::merge_conflict_gate_tests`].
#[cfg(test)]
mod merge_configuration_ownership_tests {
    use std::path::{Path, PathBuf};

    #[allow(dead_code)]
    mod rust_source {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/support/rust_source.rs"
        ));
    }

    /// Marks the child process spawned by
    /// [`merge_ignores_the_hosts_git_configuration`]; also its only input.
    const HOSTILE_HOST_CONFIG_CHILD: &str = "PLOMBIR_GIT_TEST_HOSTILE_HOST_CONFIG";

    /// What an operator might have in `~/.gitconfig` for their own convenience.
    /// `merge.default` is the half that only an isolated open can deny —
    /// Plombir Git's explicit options never see it, because `gix` reads it while
    /// building the blob-merge platform inside `merge_commits`.
    const HOSTILE_HOST_CONFIG: &str =
        "[merge]\n\trenames = false\n\tconflictStyle = diff3\n\tdefault = binary\n";

    /// The two knobs the card names, in the placement that survives an isolated
    /// open. Only Plombir Git owning its options can answer these.
    const HOSTILE_REPOSITORY_CONFIG: &str = "[merge]\n\trenames = false\n\tconflictStyle = diff3\n";
    const HOSTILE_REPOSITORY_MERGE_DEFAULT: &str = "[merge]\n\tdefault = binary\n";
    const HOSTILE_REPOSITORY_DRIVER: &str = "[merge \"operator-owned\"]\n\tdriver = plombir-git-test-command-that-does-not-exist %O %A %B\n";

    pub(super) fn git(worktree: &Path, args: &[&str]) {
        let output = rg_git::cli_gateway::global_gateway()
            .as_ref()
            .expect("git gateway must initialize")
            .run(args, Some(worktree))
            .expect("git must run");
        assert!(
            output.success(),
            "git {args:?} failed: {}",
            output.stderr_str()
        );
    }

    /// A repository on `main` with a `feature` branch to merge into it.
    ///
    /// `user.*`, `commit.gpgsign` and `core.autocrlf` are pinned in the
    /// repository so the *fixture* is byte-identical in this process and in the
    /// child that runs with a planted host configuration. Nothing pins `merge.*`
    /// — that is what each test plants.
    pub(super) fn init_fixture(root: &Path) -> PathBuf {
        let worktree = root.join("repo");
        std::fs::create_dir_all(&worktree).expect("fixture directory");
        git(&worktree, &["init", "-q", "-b", "main"]);
        git(&worktree, &["config", "user.name", "Plombir Git Test"]);
        git(
            &worktree,
            &["config", "user.email", "plombir-git@example.test"],
        );
        git(&worktree, &["config", "commit.gpgsign", "false"]);
        git(&worktree, &["config", "core.autocrlf", "false"]);
        worktree
    }

    /// Both branches edit the same file, far enough apart to merge cleanly.
    ///
    /// This is the shape `merge.default = binary` changes: with the text driver
    /// the two edits combine into one blob, with the binary driver one side is
    /// simply chosen and the other is lost.
    pub(super) fn content_merge_fixture(root: &Path) -> PathBuf {
        let worktree = init_fixture(root);
        let file = worktree.join("file.txt");

        std::fs::write(&file, "one\ntwo\nthree\nfour\nfive\nsix\n").expect("base blob");
        git(&worktree, &["add", "-A"]);
        git(&worktree, &["commit", "-q", "-m", "base"]);
        git(&worktree, &["branch", "feature"]);

        std::fs::write(&file, "ONE\ntwo\nthree\nfour\nfive\nsix\n").expect("our blob");
        git(&worktree, &["commit", "-q", "-am", "edit the first line"]);

        git(&worktree, &["checkout", "-q", "feature"]);
        std::fs::write(&file, "one\ntwo\nthree\nfour\nfive\nSIX\n").expect("their blob");
        git(&worktree, &["commit", "-q", "-am", "edit the last line"]);
        git(&worktree, &["checkout", "-q", "main"]);

        worktree
    }

    fn attributed_content_merge_fixture(root: &Path, merge_driver: &str) -> PathBuf {
        let worktree = init_fixture(root);
        let file = worktree.join("file.txt");

        std::fs::write(
            worktree.join(".gitattributes"),
            format!("file.txt merge={merge_driver}\n"),
        )
        .expect("merge attributes");
        std::fs::write(&file, "one\ntwo\nthree\nfour\nfive\nsix\n").expect("base blob");
        git(&worktree, &["add", "-A"]);
        git(
            &worktree,
            &["commit", "-q", "-m", "base with merge attributes"],
        );
        git(&worktree, &["branch", "feature"]);

        std::fs::write(&file, "ONE\ntwo\nthree\nfour\nfive\nsix\n").expect("our blob");
        git(&worktree, &["commit", "-q", "-am", "edit the first line"]);

        git(&worktree, &["checkout", "-q", "feature"]);
        std::fs::write(&file, "one\ntwo\nthree\nfour\nfive\nSIX\n").expect("their blob");
        git(&worktree, &["commit", "-q", "-am", "edit the last line"]);
        git(&worktree, &["checkout", "-q", "main"]);

        worktree
    }

    /// `main` renames a file that `feature` edits in place.
    ///
    /// This is the shape `merge.renames` decides: with rename tracking the two
    /// reconcile into the renamed file, without it they are a modify/delete pair
    /// and the edit is dropped on the floor.
    fn rename_fixture(root: &Path) -> PathBuf {
        let worktree = init_fixture(root);
        std::fs::create_dir_all(worktree.join("docs")).expect("fixture directory");
        let guide = worktree.join("docs/guide.md");

        std::fs::write(&guide, "line one\nline two\nline three\n").expect("base blob");
        git(&worktree, &["add", "-A"]);
        git(&worktree, &["commit", "-q", "-m", "base"]);
        git(&worktree, &["branch", "feature"]);

        git(&worktree, &["mv", "docs/guide.md", "docs/handbook.md"]);
        git(&worktree, &["commit", "-q", "-am", "rename the guide"]);

        git(&worktree, &["checkout", "-q", "feature"]);
        std::fs::write(&guide, "line one\nline two, edited\nline three\n").expect("their blob");
        git(&worktree, &["commit", "-q", "-am", "edit the guide"]);
        git(&worktree, &["checkout", "-q", "main"]);

        worktree
    }

    pub(super) fn plant_repository_config(worktree: &Path, text: &str) {
        let config = worktree.join(".git/config");
        let mut existing = std::fs::read_to_string(&config).expect("repository config");
        existing.push_str(text);
        std::fs::write(&config, existing).expect("planted repository config");
    }

    fn merge_tree(
        repo: &gix::Repository,
        options: gix::merge::commit::Options,
    ) -> anyhow::Result<String> {
        let our = repo.rev_parse_single("HEAD")?;
        let theirs = repo.rev_parse_single("refs/heads/feature")?;
        let mut outcome = repo.merge_commits(
            our,
            theirs,
            gix::merge::blob::builtin_driver::text::Labels {
                current: Some("HEAD".into()),
                other: Some("refs/heads/feature".into()),
                ancestor: None,
            },
            options,
        )?;
        let tree = outcome.tree_merge.tree.write()?.to_string();
        Ok(tree)
    }

    /// The merge as Plombir Git performs it: the repository opened through
    /// `rg_git::repository::open`, the options stated by
    /// [`super::plombir_git_merge_options`].
    fn merged_tree_plombir_git_way(worktree: &Path) -> String {
        let repo = rg_git::repository::open(worktree).expect("open the fixture");
        let our = repo.rev_parse_single("HEAD").expect("our commit");
        let theirs = repo
            .rev_parse_single("refs/heads/feature")
            .expect("their commit");
        super::gix_merge_commits_to_tree(&repo, our, theirs, "refs/heads/feature")
            .expect("Plombir Git merges this fixture")
            .to_string()
    }

    /// The merge as Plombir Git performed it before `card_318ec3e56901`: an open
    /// that reaches the host, and options read back out of the configuration.
    /// Only the "this probe has teeth" half of each test calls it.
    fn merged_tree_the_old_way(worktree: &Path) -> anyhow::Result<String> {
        let repo = gix::open(worktree)?;
        let options: gix::merge::commit::Options = repo.tree_merge_options()?.into();
        merge_tree(&repo, options)
    }

    /// Configuration inside the repository Plombir Git opened is the placement an
    /// isolated open does *not* cover — repository-local config is loaded at
    /// every permission level — so here the merge options, and only the merge
    /// options, have to hold.
    #[test]
    fn merge_options_come_from_plombir_git_not_from_the_repository_configuration() {
        let clean_dir = tempfile::tempdir().expect("baseline fixture directory");
        let baseline = merged_tree_plombir_git_way(&rename_fixture(clean_dir.path()));

        let dir = tempfile::tempdir().expect("fixture directory");
        let worktree = rename_fixture(dir.path());
        plant_repository_config(&worktree, HOSTILE_REPOSITORY_CONFIG);

        assert_ne!(
            merged_tree_the_old_way(&worktree).expect("the old way still merges"),
            baseline,
            "the planted `merge.renames = false` never reached the merge, so this test \
             would stay green with the bug in place"
        );
        assert_eq!(
            merged_tree_plombir_git_way(&worktree),
            baseline,
            "merge.* written into the repository configuration changed the merged tree"
        );
    }

    /// `Options::isolated()` cannot remove `.git/config`. The control therefore
    /// opens through the same wrapper and differs only in using gix's
    /// repository-owned resource cache.
    #[test]
    fn merge_resource_cache_ignores_repository_merge_default() {
        let clean_dir = tempfile::tempdir().expect("baseline fixture directory");
        let baseline = merged_tree_plombir_git_way(&content_merge_fixture(clean_dir.path()));

        let dir = tempfile::tempdir().expect("fixture directory");
        let worktree = content_merge_fixture(dir.path());
        plant_repository_config(&worktree, HOSTILE_REPOSITORY_MERGE_DEFAULT);
        let repo = rg_git::repository::open(&worktree).expect("open the fixture");

        assert_ne!(
            merge_tree(&repo, super::plombir_git_merge_options())
                .expect("the repository-owned cache still merges"),
            baseline,
            "the planted `merge.default = binary` never reached gix's repository cache, so \
             this test would stay green with the bug in place"
        );
        assert_eq!(
            merged_tree_plombir_git_way(&worktree),
            baseline,
            "repository-local `merge.default` changed the pull-request merge tree"
        );
    }

    #[test]
    fn committed_builtin_merge_attributes_remain_authoritative() {
        let dir = tempfile::tempdir().expect("fixture directory");
        let worktree = attributed_content_merge_fixture(dir.path(), "union");
        let repo = rg_git::repository::open(&worktree).expect("open the fixture");
        let expected = merge_tree(&repo, super::plombir_git_merge_options())
            .expect("gix's repository cache honours the committed union driver");

        assert_eq!(
            merged_tree_plombir_git_way(&worktree),
            expected,
            "Plombir Git's owned cache dropped the committed `merge=union` attribute"
        );
    }

    #[test]
    fn repository_configured_merge_drivers_are_not_executed() {
        let clean_dir = tempfile::tempdir().expect("baseline fixture directory");
        let baseline = merged_tree_plombir_git_way(&attributed_content_merge_fixture(
            clean_dir.path(),
            "operator-owned",
        ));

        let dir = tempfile::tempdir().expect("fixture directory");
        let worktree = attributed_content_merge_fixture(dir.path(), "operator-owned");
        plant_repository_config(&worktree, HOSTILE_REPOSITORY_DRIVER);
        let repo = rg_git::repository::open(&worktree).expect("open the fixture");

        assert!(
            merge_tree(&repo, super::plombir_git_merge_options()).is_err(),
            "the configured driver command never reached gix's repository cache, so this \
             test would stay green if Plombir Git imported configured drivers again"
        );
        assert_eq!(
            merged_tree_plombir_git_way(&worktree),
            baseline,
            "a merge driver from repository configuration changed the pull-request tree"
        );
    }

    /// The half the isolated open is responsible for: `/etc/gitconfig` and
    /// `~/.gitconfig` reach the process only through environment variables, and
    /// a test may not mutate those in place — `rust_sources_do_not_mutate_process_environment`
    /// forbids it, and a shared thread pool is why. So the merge runs in a child
    /// process that inherits the planted variables honestly.
    #[test]
    fn merge_ignores_the_hosts_git_configuration() {
        let clean_dir = tempfile::tempdir().expect("baseline fixture directory");
        let baseline = merged_tree_plombir_git_way(&content_merge_fixture(clean_dir.path()));

        let dir = tempfile::tempdir().expect("host config directory");
        let system = dir.path().join("system-gitconfig");
        let global = dir.path().join("global-gitconfig");
        std::fs::write(&system, HOSTILE_HOST_CONFIG).expect("system config");
        std::fs::write(&global, HOSTILE_HOST_CONFIG).expect("global config");

        let executable = std::env::current_exe().expect("current test executable");
        let output = std::process::Command::new(executable)
            .env(HOSTILE_HOST_CONFIG_CHILD, "1")
            // `GIT_CONFIG_SYSTEM` stands in for `/etc/gitconfig`, which a test
            // cannot write; `GIT_CONFIG_NOSYSTEM=0` keeps that level switched on.
            .env("GIT_CONFIG_SYSTEM", &system)
            .env("GIT_CONFIG_NOSYSTEM", "0")
            .env("GIT_CONFIG_GLOBAL", &global)
            .args([
                "--exact",
                "pull_request::service::merge_configuration_ownership_tests::\
                 merge_under_a_hostile_host_config_child",
                "--ignored",
                "--nocapture",
            ])
            .output()
            .expect("spawn the host-config child");

        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(
            output.status.success(),
            "host-config child failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );

        let reported = |key: &str| {
            stdout
                .lines()
                .find_map(|line| line.strip_prefix(key))
                .unwrap_or_else(|| {
                    panic!("child printed no `{key}` line:\nstdout:\n{stdout}\nstderr:\n{stderr}")
                })
                .trim()
                .to_owned()
        };

        assert_ne!(
            reported("old-way="),
            baseline,
            "the planted host configuration never reached the merge, so this test would \
             stay green with the bug in place:\nstdout:\n{stdout}"
        );
        assert_eq!(
            reported("plombir-git="),
            baseline,
            "the host's merge.* changed the merged tree:\nstdout:\n{stdout}"
        );
    }

    /// Driven only by [`merge_ignores_the_hosts_git_configuration`], which is
    /// what supplies the planted environment. The early return keeps
    /// `--run-ignored all` honest instead of failing on a bare invocation.
    #[test]
    #[ignore = "spawned by merge_ignores_the_hosts_git_configuration"]
    fn merge_under_a_hostile_host_config_child() {
        if std::env::var_os(HOSTILE_HOST_CONFIG_CHILD).is_none() {
            return;
        }

        let dir = tempfile::tempdir().expect("child fixture directory");
        let worktree = content_merge_fixture(dir.path());

        match merged_tree_the_old_way(&worktree) {
            Ok(tree) => println!("old-way={tree}"),
            Err(error) => println!("old-way=failed: {error}"),
        }
        println!("plombir-git={}", merged_tree_plombir_git_way(&worktree));
    }

    /// The behavioural tests above drive `plombir_git_merge_options` and
    /// `rg_git::repository::open` directly, because only a tree id is
    /// comparable against the old way. That leaves the two production call
    /// sites uncovered — reverting either of them to a bare `gix::open` would
    /// keep those tests green — so they are pinned here instead.
    ///
    /// Read from the production view, so the `gix::open` that
    /// [`merged_tree_the_old_way`] deliberately keeps alive a few lines up
    /// cannot satisfy the census. Each half asserts a presence as well as an
    /// absence: a census that has stopped finding the function at all would
    /// otherwise report "no bare open here" about a function it never read.
    #[test]
    fn the_merge_path_opens_and_configures_through_plombir_git() {
        let source = include_str!("service.rs");

        for opener in ["gix_merge_no_ff", "gix_squash_merge"] {
            assert_eq!(
                rust_source::production_function_call_sites(
                    source,
                    opener,
                    &["rg_git::repository::open"]
                )
                .len(),
                1,
                "`{opener}` no longer opens the repository through \
                 `rg_git::repository::open` — either it was reverted, or this census has \
                 stopped reading the function"
            );
            assert!(
                rust_source::production_function_call_sites(source, opener, &["gix::open"])
                    .is_empty(),
                "`{opener}` opens the repository with a bare `gix::open`, which reads the \
                 host's /etc/gitconfig, ~/.gitconfig and GIT_* — see card_318ec3e56901"
            );
        }

        assert_eq!(
            rust_source::production_function_call_sites(
                source,
                "gix_merge_commits_to_tree",
                &["plombir_git_merge_commits"]
            )
            .len(),
            1,
            "`gix_merge_commits_to_tree` no longer uses Plombir Git's owned merge path, or \
             this census has stopped reading the function"
        );
        assert!(
            rust_source::production_function_call_sites(
                source,
                "gix_merge_commits_to_tree",
                &["merge_commits"]
            )
            .is_empty(),
            "`gix_merge_commits_to_tree` delegates to Repository::merge_commits, which \
             rebuilds the blob platform from repository configuration — see \
             card_4dd02123ac76"
        );
        assert_eq!(
            rust_source::production_function_call_sites(
                source,
                "plombir_git_merge_commits",
                &["plombir_git_merge_resource_cache"]
            )
            .len(),
            1,
            "the plumbing merge no longer constructs exactly one Plombir Git-owned blob cache"
        );
        assert!(
            rust_source::production_function_call_sites(
                source,
                "plombir_git_merge_commits",
                &["merge_resource_cache"]
            )
            .is_empty(),
            "the plumbing merge imports repository-local merge configuration again — see \
             card_4dd02123ac76"
        );
    }
}

/// `card_dfee2b7016b9` — a rebase merge must produce the same commit on every
/// machine an instance is deployed on.
///
/// The module above answers that question for the `gix` strategies. This is the
/// subprocess half: the replay was a `git rebase`, and git still clones, compares
/// the commits and pushes. A child process reads `/etc/gitconfig`, the
/// `~/.gitconfig` of the account the server runs under, and the server's own
/// `GIT_*`. The identity that signs the replay was already Plombir Git's; what the
/// replay *is* was the host's.
///
/// The two knobs the card proposed — `merge.conflictStyle = diff3` and
/// `core.autocrlf = true` — were measured on git 2.43.0 and change nothing
/// about a replay that applies cleanly: the conflict style only renders markers
/// into files a *stopped* rebase leaves behind, and the CRLF round trip puts
/// the same blob back. A probe built on them would have been green with the bug
/// in place. What bites is `rebase.backend = apply` together with
/// `apply.whitespace = fix`: trailing whitespace is stripped out of somebody
/// else's commit, and the base branch ends up with bytes its author never
/// wrote. Planted with it is `core.hooksPath`, which runs the operator's own
/// scripts three times during one merge.
///
/// `commit.gpgsign = true` bites too — it turns every rebase merge into a `500`
/// on a server with no key — and is deliberately *not* planted: failing
/// outright would mask the content difference this test measures.
///
/// Unix-only for the same reason as `rg-git/tests/ambient_authority.rs`: the
/// planted hook has to be executable, and an executable bit is a Unix fact.
#[cfg(all(test, unix))]
mod rebase_configuration_ownership_tests {
    use std::path::{Path, PathBuf};

    #[allow(dead_code)]
    mod rust_source {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/support/rust_source.rs"
        ));
    }

    /// Marks the child process spawned by
    /// [`rebase_ignores_the_hosts_git_configuration`], and carries the one path
    /// it cannot work out for itself.
    const HOSTILE_HOST_CONFIG_CHILD: &str = "PLOMBIR_GIT_TEST_HOSTILE_REBASE_HOST_CONFIG";
    const HOOK_MARKER: &str = "PLOMBIR_GIT_TEST_REBASE_HOOK_MARKER";

    /// A setting nothing reads, so planting it changes no behaviour — what it
    /// measures is whether the host could have set one at all.
    const HOST_PROBE_KEY: &str = "plombir-git.hostprobe";
    const HOST_PROBE_VALUE: &str = "the-host-decided-this";

    fn hostile_host_config(hooks: &Path) -> String {
        format!(
            "[rebase]\n\tbackend = apply\n[apply]\n\twhitespace = fix\n\
             [core]\n\thooksPath = {}\n",
            hooks.display()
        )
    }

    /// A `git` the policy under test does *not* apply to — the fixture builder,
    /// and the reader that looks at what a replay produced.
    fn gateway() -> &'static rg_git::cli_gateway::GitCommandGateway {
        rg_git::cli_gateway::global_gateway()
            .as_ref()
            .expect("git gateway must initialize")
    }

    fn git_stdout(repo: &Path, args: &[&str]) -> String {
        let output = gateway().run(args, Some(repo)).expect("git must run");
        assert!(
            output.success(),
            "git {args:?} failed: {}",
            output.stderr_str()
        );
        output.stdout_str().trim().to_string()
    }

    /// A served bare repository whose `feature` branch replays cleanly onto
    /// `main` — and whose replayed commit carries trailing whitespace, which is
    /// what `apply.whitespace = fix` silently removes.
    ///
    /// The two branches edit opposite ends of one file, so the replay applies
    /// without a conflict on any rename or diff setting.
    fn whitespace_fixture(root: &Path) -> PathBuf {
        let git = super::merge_configuration_ownership_tests::git;
        let worktree = super::merge_configuration_ownership_tests::init_fixture(root);
        let file = worktree.join("file.txt");

        std::fs::write(&file, "one\ntwo\nthree\nfour\nfive\nsix\n").expect("base blob");
        git(&worktree, &["add", "-A"]);
        git(&worktree, &["commit", "-q", "-m", "base"]);
        git(&worktree, &["branch", "feature"]);

        std::fs::write(&file, "ONE\ntwo\nthree\nfour\nfive\nsix\n").expect("base branch blob");
        git(
            &worktree,
            &["commit", "-q", "-am", "the base branch moves on"],
        );

        git(&worktree, &["checkout", "-q", "feature"]);
        std::fs::write(&file, "one\ntwo\nthree\nfour\nfive\nsix   \n").expect("head branch blob");
        git(
            &worktree,
            &["commit", "-q", "-am", "a line with trailing whitespace"],
        );
        git(&worktree, &["checkout", "-q", "main"]);

        let served = root.join("served.git");
        git(
            root,
            &[
                "clone",
                "--bare",
                worktree.to_string_lossy().as_ref(),
                served.to_string_lossy().as_ref(),
            ],
        );
        served
    }

    /// The rebase merge as Plombir Git performs it, reported as the tree it wrote.
    ///
    /// The tree rather than the commit because a commit id also carries the
    /// times the replay happened to run at, which differ between two runs of the
    /// same correct code.
    fn rebased_tree_plombir_git_way(served: &Path) -> String {
        let head = super::git_rebase_merge(
            served,
            "main",
            "refs/heads/feature",
            &super::GitPerson::server(),
            &|_, _| Ok(()),
            &super::MergeMarks::of(served, 1),
        )
        .expect("Plombir Git rebases this fixture");
        git_stdout(served, &["rev-parse", &format!("{head}^{{tree}}")])
    }

    /// The inherited variables through which a host reaches a git subprocess,
    /// and which the gateway now removes from every child it starts.
    ///
    /// The controls below restate them as explicit values, which the gateway
    /// applies *after* its disarming — so the control is the same git an
    /// undisarmed child would have been, and it stays inside the one entry point
    /// the production callers live under.
    fn host_environment() -> Vec<(String, String)> {
        std::env::vars()
            .filter(|(key, _)| key.starts_with("GIT_") || key == "HOME" || key == "XDG_CONFIG_HOME")
            .collect()
    }

    /// The same replay as Plombir Git performed it before `card_dfee2b7016b9`: the
    /// gateway, with an identity and the host's configuration in reach. Only the
    /// "this probe has teeth" half of the test calls it.
    ///
    /// It stops before the push, so the fixture is left exactly as the real path
    /// below expects to find it.
    fn rebased_tree_the_old_way(served: &Path) -> anyhow::Result<String> {
        let git = gateway();
        let replay = tempfile::tempdir()?;
        let worktree = replay.path().join("replay");

        let host = host_environment();
        let mut host: Vec<(&str, &str)> = host
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect();

        git.run_with_env(
            &[
                "clone",
                "--no-checkout",
                served.to_string_lossy().as_ref(),
                worktree.to_string_lossy().as_ref(),
            ],
            None,
            &host,
        )?
        .ensure_success()?;
        git.run_with_env(
            &["fetch", "origin", "refs/heads/feature"],
            Some(&worktree),
            &host,
        )?
        .ensure_success()?;
        git.run_with_env(
            &["checkout", "--detach", "FETCH_HEAD"],
            Some(&worktree),
            &host,
        )?
        .ensure_success()?;

        host.extend_from_slice(&[
            ("GIT_AUTHOR_NAME", super::MERGE_SIGNATURE_NAME),
            ("GIT_AUTHOR_EMAIL", super::MERGE_SIGNATURE_EMAIL),
            ("GIT_COMMITTER_NAME", super::MERGE_SIGNATURE_NAME),
            ("GIT_COMMITTER_EMAIL", super::MERGE_SIGNATURE_EMAIL),
        ]);
        git.run_with_env(&["rebase", "origin/main"], Some(&worktree), &host)?
            .ensure_success()?;

        let tree = git.run(&["rev-parse", "HEAD^{tree}"], Some(&worktree))?;
        tree.ensure_success()?;
        Ok(tree.stdout_str().trim().to_string())
    }

    /// A hooks directory whose scripts record that they ran.
    fn planted_hooks(root: &Path) -> (PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;

        let hooks = root.join("hooks");
        std::fs::create_dir_all(&hooks).expect("hooks directory");
        let marker = root.join("hook-ran");
        // `post-checkout` fires on the detached checkout of the head, and
        // `post-rewrite` on the finished replay: between them they cover both
        // ends of the operation.
        for hook in ["post-checkout", "post-rewrite"] {
            let script = hooks.join(hook);
            std::fs::write(
                &script,
                format!("#!/bin/sh\necho {hook} >> {}\n", marker.display()),
            )
            .expect("write hook");
            let mut permissions = std::fs::metadata(&script)
                .expect("hook metadata")
                .permissions();
            permissions.set_mode(0o700);
            std::fs::set_permissions(&script, permissions).expect("make the hook executable");
        }
        (hooks, marker)
    }

    /// The host's configuration reaches the process only through environment
    /// variables, and a test may not mutate those in place —
    /// `rust_sources_do_not_mutate_process_environment` forbids it, and a shared
    /// thread pool is why. So the replay runs in a child process that inherits
    /// the planted variables honestly.
    #[test]
    fn rebase_ignores_the_hosts_git_configuration() {
        let clean_dir = tempfile::tempdir().expect("baseline fixture directory");
        let baseline = rebased_tree_plombir_git_way(&whitespace_fixture(clean_dir.path()));

        let dir = tempfile::tempdir().expect("host config directory");
        let (hooks, marker) = planted_hooks(dir.path());
        let system = dir.path().join("system-gitconfig");
        let global = dir.path().join("global-gitconfig");
        let planted = hostile_host_config(&hooks);
        std::fs::write(&system, &planted).expect("system config");
        std::fs::write(&global, &planted).expect("global config");

        let executable = std::env::current_exe().expect("current test executable");
        let output = std::process::Command::new(executable)
            .env(HOSTILE_HOST_CONFIG_CHILD, "1")
            .env(HOOK_MARKER, &marker)
            // `GIT_CONFIG_SYSTEM` stands in for `/etc/gitconfig`, which a test
            // cannot write; `GIT_CONFIG_NOSYSTEM=0` keeps that level switched on.
            .env("GIT_CONFIG_SYSTEM", &system)
            .env("GIT_CONFIG_NOSYSTEM", "0")
            .env("GIT_CONFIG_GLOBAL", &global)
            // The placement neither `GIT_CONFIG_NOSYSTEM` nor `GIT_CONFIG_GLOBAL`
            // answers: indexed configuration injected straight into the
            // environment. Only removing the inherited `GIT_*` closes it, so the
            // key is one Plombir Git deliberately does not pin — a pinned key would
            // be answered by the command line and prove nothing about removal.
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", HOST_PROBE_KEY)
            .env("GIT_CONFIG_VALUE_0", HOST_PROBE_VALUE)
            .args([
                "--exact",
                "pull_request::service::rebase_configuration_ownership_tests::\
                 rebase_under_a_hostile_host_config_child",
                "--ignored",
                "--nocapture",
            ])
            .output()
            .expect("spawn the host-config child");

        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(
            output.status.success(),
            "host-config child failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );

        let reported = |key: &str| {
            stdout
                .lines()
                .find_map(|line| line.strip_prefix(key))
                .unwrap_or_else(|| {
                    panic!("child printed no `{key}` line:\nstdout:\n{stdout}\nstderr:\n{stderr}")
                })
                .trim()
                .to_owned()
        };

        assert_ne!(
            reported("old-way="),
            baseline,
            "the planted host configuration never reached the replay, so this test would \
             stay green with the bug in place:\nstdout:\n{stdout}"
        );
        assert_eq!(
            reported("old-way-hooks="),
            "true",
            "the planted `core.hooksPath` never ran either, so neither half of this test \
             proves anything:\nstdout:\n{stdout}"
        );
        assert_eq!(
            reported("plombir-git="),
            baseline,
            "the host's rebase configuration changed what the pull request merged to:\
             \nstdout:\n{stdout}"
        );
        assert_eq!(
            reported("plombir-git-hooks="),
            "false",
            "the host's `core.hooksPath` ran the operator's scripts inside a server-side \
             rebase merge:\nstdout:\n{stdout}"
        );
        assert_eq!(
            reported("injected-old-way="),
            HOST_PROBE_VALUE,
            "`GIT_CONFIG_COUNT` never reached git, so the half below proves nothing about \
             the inherited environment:\nstdout:\n{stdout}"
        );
        assert_eq!(
            reported("injected-plombir-git="),
            "",
            "configuration injected through the server process's own `GIT_*` still reaches \
             a repository-local git subprocess:\nstdout:\n{stdout}"
        );
    }

    /// Driven only by [`rebase_ignores_the_hosts_git_configuration`], which is
    /// what supplies the planted environment. The early return keeps
    /// `--run-ignored all` honest instead of failing on a bare invocation.
    #[test]
    #[ignore = "spawned by rebase_ignores_the_hosts_git_configuration"]
    fn rebase_under_a_hostile_host_config_child() {
        let Some(marker) = std::env::var_os(HOOK_MARKER) else {
            return;
        };
        if std::env::var_os(HOSTILE_HOST_CONFIG_CHILD).is_none() {
            return;
        }
        let marker = PathBuf::from(marker);
        let hooks_ran = |marker: &Path| marker.exists();
        let clear = |marker: &Path| match std::fs::remove_file(marker) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => panic!("could not clear the hook marker: {error}"),
        };

        let dir = tempfile::tempdir().expect("child fixture directory");
        let served = whitespace_fixture(dir.path());

        clear(&marker);
        match rebased_tree_the_old_way(&served) {
            Ok(tree) => println!("old-way={tree}"),
            Err(error) => println!("old-way=failed: {error}"),
        }
        println!("old-way-hooks={}", hooks_ran(&marker));

        clear(&marker);
        println!("plombir-git={}", rebased_tree_plombir_git_way(&served));
        println!("plombir-git-hooks={}", hooks_ran(&marker));

        let probe = ["config", "--get", HOST_PROBE_KEY];
        let host = host_environment();
        let host: Vec<(&str, &str)> = host
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect();
        println!(
            "injected-old-way={}",
            gateway()
                .run_with_env(&probe, Some(&served), &host)
                .expect("git must run")
                .stdout_str()
                .trim()
        );
        println!(
            "injected-plombir-git={}",
            rg_git::invocation::local(gateway())
                .run(&probe, Some(&served))
                .expect("git must run")
                .stdout_str()
                .trim()
        );
    }

    /// The behavioural test drives `git_rebase_merge` itself, so it covers the
    /// replay — but not the two helpers the same function hands its gateway to,
    /// and not a future step added beside them. Both are pinned here instead.
    ///
    /// Read from the production view, so the raw gateway calls
    /// [`rebased_tree_the_old_way`] deliberately keeps alive a few lines up
    /// cannot satisfy the census. The presence half matters as much as the
    /// absence: a census that has stopped finding the function at all would
    /// otherwise report "no raw gateway call here" about a function it never
    /// read.
    #[test]
    fn the_rebase_path_runs_git_under_plombir_git_configuration() {
        let source = include_str!("service.rs");

        assert_eq!(
            rust_source::production_function_call_sites(
                source,
                "git_rebase_merge",
                &["rg_git::invocation::local"]
            )
            .len(),
            1,
            "`git_rebase_merge` no longer states the configuration it runs git under — \
             either it was reverted, or this census has stopped reading the function"
        );
        assert!(
            rust_source::production_function_call_sites(
                source,
                "git_rebase_merge",
                &["gateway.run", "gateway.run_with_env", "gateway.run_or_bail"]
            )
            .is_empty(),
            "`git_rebase_merge` runs git straight off the gateway again, which reads the \
             host's /etc/gitconfig, ~/.gitconfig and GIT_* — see card_dfee2b7016b9"
        );
    }
}

/// The conflict gate of [`super::gix_merge_commits_to_tree`], from both sides.
///
/// `gix` keeps auto-resolved content merges in `outcome.tree_merge.conflicts`
/// "for completeness", so "the list is non-empty" is true of a merge git
/// finished cleanly. Gating on the length of that list rejected every pull
/// request whose two branches touched one file — `MergeStrategy::Merge` and
/// `MergeStrategy::Squash` both go through here — with a `409` about a conflict
/// nobody had (`card_928f32287e37`).
///
/// So the gate needs pinning in both directions, and these tests drive the two
/// production entry points end to end rather than the helper underneath: a
/// merge git resolves has to produce a commit whose blob carries *both* edits,
/// and a merge git cannot resolve has to stay a `Conflict`, i.e. a `409` and
/// not a `500`.
#[cfg(test)]
mod merge_conflict_gate_tests {
    use super::merge_configuration_ownership_tests::{content_merge_fixture, git, init_fixture};
    use std::path::{Path, PathBuf};

    /// Both branches rewrite the *same* line — the one shape git genuinely
    /// cannot decide on its own.
    pub(super) fn line_conflict_fixture(root: &Path) -> PathBuf {
        let worktree = init_fixture(root);
        let file = worktree.join("file.txt");

        std::fs::write(&file, "one\ntwo\nthree\n").expect("base blob");
        git(&worktree, &["add", "-A"]);
        git(&worktree, &["commit", "-q", "-m", "base"]);
        git(&worktree, &["branch", "feature"]);

        std::fs::write(&file, "one\nours\nthree\n").expect("our blob");
        git(&worktree, &["commit", "-q", "-am", "our take on line two"]);

        git(&worktree, &["checkout", "-q", "feature"]);
        std::fs::write(&file, "one\ntheirs\nthree\n").expect("their blob");
        git(
            &worktree,
            &["commit", "-q", "-am", "their take on line two"],
        );
        git(&worktree, &["checkout", "-q", "main"]);

        worktree
    }

    /// Read a path out of a commit with git itself, so what is asserted is what
    /// a client cloning this repository would get — not gix's view of its own
    /// output.
    /// The `merge` strategy's entry point, with the arguments the gate cares
    /// about; who signs is beside the point here.
    fn merge_no_ff(
        worktree: &Path,
        base: &str,
        head: &str,
        message: &str,
    ) -> anyhow::Result<String> {
        merge_no_ff_holding(worktree, base, head, message, &|_, _| Ok(()))
    }

    /// [`merge_no_ff`], with something done just before the base branch moves.
    fn merge_no_ff_holding(
        worktree: &Path,
        base: &str,
        head: &str,
        message: &str,
        hold: super::HoldMerge<'_>,
    ) -> anyhow::Result<String> {
        super::gix_merge_no_ff(
            worktree,
            base,
            head,
            message,
            &super::GitPerson::server(),
            hold,
            &super::MergeMarks::of(worktree, 1),
        )
    }

    /// The `squash` strategy's entry point, shaped like [`merge_no_ff`].
    fn squash(worktree: &Path, base: &str, head: &str, message: &str) -> anyhow::Result<String> {
        squash_holding(worktree, base, head, message, &|_, _| Ok(()))
    }

    /// [`squash`], with something done just before the base branch moves.
    fn squash_holding(
        worktree: &Path,
        base: &str,
        head: &str,
        message: &str,
        hold: super::HoldMerge<'_>,
    ) -> anyhow::Result<String> {
        let now = chrono::Utc::now();
        let pr = super::PullRequest {
            id: 1,
            repo_id: 1,
            number: 1,
            title: message.to_string(),
            body: None,
            state: "open".to_string(),
            is_draft: false,
            auto_merge_enabled: false,
            auto_merge_strategy: None,
            auto_merge_enabled_by_id: None,
            auto_merge_enabled_at: None,
            author_id: 1,
            reviewer_id: None,
            head_branch: "feature".to_string(),
            base_branch: base.to_string(),
            head_sha: None,
            merge_strategy: None,
            merge_commit_sha: None,
            base_sha: None,
            head_repo_id: None,
            head_is_external: false,
            ci_approved_sha: None,
            ci_approved_by: None,
            ci_approved_at: None,
            milestone_id: None,
            labels: None,
            created_at: now,
            updated_at: now,
            closed_at: None,
            merged_at: None,
            original_author: None,
            original_author_id: None,
            original_service: None,
            closing_issues: None,
        };
        let server = super::GitPerson::server();
        let identity = super::MergeIdentity {
            author: server.clone(),
            committer: server,
        };
        super::gix_squash_merge(
            worktree,
            &pr,
            head,
            &identity,
            hold,
            &super::MergeMarks::of(worktree, pr.id),
        )
    }

    type MergeHolding = fn(&Path, &str, &str, &str, super::HoldMerge<'_>) -> anyhow::Result<String>;

    const BOTH: [(&str, MergeHolding); 2] =
        [("merge", merge_no_ff_holding), ("squash", squash_holding)];

    #[allow(dead_code)]
    mod repeated_tree {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/support/repeated_tree.rs"
        ));
    }

    /// card_827c94afd43c: a hundred thousand paths are a few objects, and a merge
    /// of two sides that both change them holds every one. It is refused as what
    /// the person can do something about, and the base branch stays.
    #[test]
    fn a_merge_of_too_many_paths_is_refused_before_it_begins() {
        let dir = tempfile::tempdir().expect("fixture directory");
        let worktree = init_fixture(dir.path());
        git(&worktree, &["commit", "-q", "--allow-empty", "-m", "base"]);
        let repo = rg_git::repository::open(&worktree).expect("open the fixture");
        let base = repo.head_id().expect("a head").detach();
        for (branch, text) in [("main", "ours"), ("feature", "theirs")] {
            let blob = repo.write_blob(text).expect("a blob").detach();
            let tree = repeated_tree::large_tree(&repo, blob);
            let commit = repeated_tree::commit_with(&repo, base, tree, false);
            let branch = format!("refs/heads/{branch}");
            git(&worktree, &["update-ref", &branch, &commit]);
        }
        let before = main_of(&worktree);
        for (strategy, merge) in BOTH {
            let error = merge(&worktree, "main", "feature", "many", &|_, _| Ok(()))
                .expect_err("neither side is the merge of both");
            let refusal = error
                .downcast_ref::<crate::error::Conflict>()
                .unwrap_or_else(|| panic!("{strategy}: {error:#}"));
            assert!(
                refusal.to_string().contains("too many files"),
                "{strategy}: {refusal}"
            );
            assert_eq!(main_of(&worktree), before, "{strategy}");
        }
    }

    /// Both branches append to `lists/deep/log`, with `attributes` for the files of
    /// `lists`, and neither touches `other`.
    fn appended_list_fixture(root: &Path, attributes: &str) -> PathBuf {
        let worktree = init_fixture(root);
        for directory in ["lists/deep", "other"] {
            std::fs::create_dir_all(worktree.join(directory)).expect("a directory");
        }
        let log = worktree.join("lists/deep/log");
        std::fs::write(worktree.join("lists/.gitattributes"), attributes).expect("attributes");
        std::fs::write(worktree.join("other/file"), "other\n").expect("a file");
        std::fs::write(&log, "start\n").expect("the list");
        git(&worktree, &["add", "-A"]);
        git(&worktree, &["commit", "-q", "-m", "base"]);
        git(&worktree, &["branch", "feature"]);
        for (branch, line) in [("feature", "theirs"), ("main", "ours")] {
            git(&worktree, &["checkout", "-q", branch]);
            std::fs::write(&log, format!("start\n{line}\n")).expect("the list");
            git(&worktree, &["commit", "-q", "-am", line]);
        }
        worktree
    }

    /// card_519ef64ed404: for the attributes of the merged files the whole tree of
    /// `HEAD` was laid out in memory, and a few objects are any number of paths.
    #[test]
    fn only_the_directories_of_the_merged_files_are_read_for_attributes() {
        for (strategy, merge) in BOTH {
            let dir = tempfile::tempdir().expect("fixture directory");
            let worktree = appended_list_fixture(dir.path(), "log merge=union\n");
            let repo = rg_git::repository::open(&worktree).expect("open the fixture");
            let other = repo
                .rev_parse_single("main:other")
                .expect("the directory that stays")
                .to_string();
            let objects = worktree.join(".git/objects");
            std::fs::remove_file(objects.join(&other[..2]).join(&other[2..])).expect("forget it");
            std::fs::remove_file(worktree.join(".git/index")).expect("the index");

            merge(&worktree, "main", "feature", "both lines", &|_, _| Ok(()))
                .unwrap_or_else(|error| panic!("{strategy}: {error:#}"));
            assert_eq!(
                file_at(&worktree, "main", "lists/deep/log"),
                "start\nours\ntheirs\n",
                "{strategy}"
            );
        }
    }

    /// A `merge=` that was passed over makes a wrong merge, so there is none.
    #[test]
    fn a_merge_goes_by_the_attributes_of_the_branch_it_is_made_into() {
        for (strategy, merge) in BOTH {
            for on_target in [true, false] {
                let dir = tempfile::tempdir().expect("fixture directory");
                let union = "log merge=union\n";
                let worktree =
                    appended_list_fixture(dir.path(), if on_target { union } else { "" });
                // The default branch says the opposite of the one merged into.
                git(&worktree, &["checkout", "-q", "-b", "default"]);
                let attributes = worktree.join("lists/.gitattributes");
                std::fs::write(attributes, if on_target { "" } else { union }).expect("attributes");
                git(&worktree, &["commit", "-q", "-am", "other attributes"]);

                let merged = merge(&worktree, "main", "feature", "both lines", &|_, _| Ok(()));
                assert_eq!(merged.is_ok(), on_target, "{strategy}: {merged:?}");
                if on_target {
                    assert_eq!(
                        file_at(&worktree, "main", "lists/deep/log"),
                        "start\nours\ntheirs\n",
                        "{strategy}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_merge_without_its_attributes_is_refused() {
        let attributes = format!("log merge=union\n#{}\n", "x".repeat(5 << 20));
        for (strategy, merge) in BOTH {
            let dir = tempfile::tempdir().expect("fixture directory");
            let worktree = appended_list_fixture(dir.path(), &attributes);
            let before = main_of(&worktree);
            let error = merge(&worktree, "main", "feature", "both lines", &|_, _| Ok(()))
                .expect_err("the attributes are too large to be read");
            let refusal = error
                .downcast_ref::<crate::error::Conflict>()
                .unwrap_or_else(|| panic!("{strategy}: {error:#}"));
            assert!(
                refusal.to_string().contains("attributes"),
                "{strategy}: {refusal}"
            );
            assert_eq!(main_of(&worktree), before, "{strategy}");
        }
    }

    fn main_of(worktree: &Path) -> String {
        rg_git::cli_gateway::global_gateway()
            .as_ref()
            .expect("git gateway must initialize")
            .run(
                &["for-each-ref", "--format=%(objectname)", "refs/heads/main"],
                Some(worktree),
            )
            .expect("git must run")
            .stdout_str()
            .trim()
            .to_string()
    }

    /// card_a4705474e77b: a head branch with a merge of its own in it was
    /// walked one commit from each side in turn, so the squash message and the
    /// comparison listed its commits out of the order they were made in.
    #[test]
    fn the_commits_of_a_head_with_a_merge_in_it_are_in_the_order_they_were_made() {
        let dir = tempfile::tempdir().expect("fixture directory");
        let worktree = init_fixture(dir.path());
        let gateway = rg_git::cli_gateway::global_gateway()
            .as_ref()
            .expect("git gateway must initialize");
        let mut clock = 1_700_000_000;
        let mut dated = |args: &[&str]| {
            clock += 60;
            let date = format!("{clock} +0000");
            gateway
                .run_with_env(
                    args,
                    Some(&worktree),
                    &[
                        ("GIT_AUTHOR_DATE", date.as_str()),
                        ("GIT_COMMITTER_DATE", date.as_str()),
                    ],
                )
                .and_then(|output| output.ensure_success())
                .expect("git commits");
        };
        let commit = |name| ["commit", "-q", "--allow-empty", "-m", name];
        dated(&commit("base"));
        git(&worktree, &["checkout", "-q", "-b", "feature"]);
        git(&worktree, &["branch", "side"]);
        git(&worktree, &["checkout", "-q", "side"]);
        dated(&commit("side 1"));
        dated(&commit("side 2"));
        git(&worktree, &["checkout", "-q", "feature"]);
        dated(&commit("feature 1"));
        dated(&commit("feature 2"));
        dated(&["merge", "-q", "--no-ff", "-m", "merge side", "side"]);
        let made = ["side 1", "side 2", "feature 1", "feature 2", "merge side"];

        let repo = gix::open(&worktree).expect("open the fixture");
        let id = |branch: &str| {
            repo.rev_parse_single(branch)
                .expect("the branch is there")
                .detach()
        };
        let (base, head) = (id("main"), id("feature"));
        let squashed = super::squashed_commits(&repo, base, head).expect("read the head");
        assert_eq!(squashed.subjects, made);

        let compared = super::compare_in(
            &worktree,
            "main",
            &base.to_string(),
            "feature",
            &head.to_string(),
        )
        .expect("compare");
        let messages: Vec<&str> = compared
            .commits
            .iter()
            .map(|commit| commit.message.trim_end())
            .collect();
        assert_eq!(messages, made);
    }

    /// Of two merges into one branch the later finds a tip it was not made onto.
    /// That is nobody's failure, and the branch keeps what the first put there.
    #[test]
    fn a_merge_that_lost_the_base_branch_is_a_conflict() {
        for (label, merge) in BOTH {
            for deleted in [false, true] {
                let dir = tempfile::tempdir().expect("fixture directory");
                let worktree = content_merge_fixture(dir.path());
                let taken = std::cell::RefCell::new(String::new());

                let error = merge(&worktree, "main", "feature", "lost", &|_, _| {
                    let change: &[&str] = if deleted {
                        &["update-ref", "-d", "refs/heads/main"]
                    } else {
                        &["update-ref", "refs/heads/main", "refs/heads/main^"]
                    };
                    git(&worktree, change);
                    *taken.borrow_mut() = main_of(&worktree);
                    Ok(())
                })
                .expect_err("the tip it was made onto is gone");

                let conflict = error
                    .downcast_ref::<crate::error::Conflict>()
                    .unwrap_or_else(|| panic!("{label}, deleted: {deleted}: {error:?}"));
                assert!(
                    conflict.message.contains("base branch"),
                    "{label}: {}",
                    conflict.message
                );
                assert_eq!(main_of(&worktree), *taken.borrow(), "{label}");
            }
        }
    }

    /// Whoever moves a ref holds its lock file meanwhile. Until that is let go
    /// nothing is lost yet.
    #[test]
    fn a_merge_waits_for_whoever_is_at_the_base_branch() {
        for (label, merge) in BOTH {
            let dir = tempfile::tempdir().expect("fixture directory");
            let worktree = content_merge_fixture(dir.path());
            let lock = worktree.join(".git/refs/heads/main.lock");

            let merged = merge(&worktree, "main", "feature", "waited", &|_, _| {
                std::fs::write(&lock, "").expect("lock the base branch");
                let lock = lock.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(700));
                    std::fs::remove_file(lock).expect("let the base branch go");
                });
                Ok(())
            })
            .unwrap_or_else(|error| panic!("{label}: {error:?}"));

            assert_eq!(main_of(&worktree), merged, "{label}");
        }
    }

    fn file_at(worktree: &Path, commit_sha: &str, path: &str) -> String {
        let spec = format!("{commit_sha}:{path}");
        let output = rg_git::cli_gateway::global_gateway()
            .as_ref()
            .expect("git gateway must initialize")
            .run(&["show", &spec], Some(worktree))
            .expect("git must run");
        assert!(
            output.success(),
            "git show {spec} failed: {}",
            output.stderr_str()
        );
        output.stdout_str()
    }

    /// The regression itself: first line against last line of one file is a
    /// clean merge, and both entry points have to commit it with both edits in
    /// the blob.
    #[test]
    fn a_content_merge_git_resolves_is_not_a_conflict() {
        for (label, merge) in [
            (
                "merge",
                merge_no_ff as fn(&Path, &str, &str, &str) -> anyhow::Result<String>,
            ),
            ("squash", squash),
        ] {
            let dir = tempfile::tempdir().expect("fixture directory");
            let worktree = content_merge_fixture(dir.path());

            let sha = merge(&worktree, "main", "refs/heads/feature", "merge #1").unwrap_or_else(
                |error| {
                    panic!(
                        "`{label}` rejected a merge git resolves cleanly: {error} — \
                         gix lists auto-resolved content merges in `conflicts` too, \
                         see card_928f32287e37"
                    )
                },
            );

            assert_eq!(
                file_at(&worktree, &sha, "file.txt"),
                "ONE\ntwo\nthree\nfour\nfive\nSIX\n",
                "`{label}` committed a tree that lost one side of a clean content merge"
            );
        }
    }

    /// The other side of the gate: loosening it must not start accepting the
    /// merges git really cannot make, and the refusal has to stay a `409`
    /// rather than becoming an internal error.
    #[test]
    fn a_merge_git_cannot_resolve_is_still_refused_as_a_conflict() {
        for (label, merge) in [
            (
                "merge",
                merge_no_ff as fn(&Path, &str, &str, &str) -> anyhow::Result<String>,
            ),
            ("squash", squash),
        ] {
            let dir = tempfile::tempdir().expect("fixture directory");
            let worktree = line_conflict_fixture(dir.path());

            let error = match merge(&worktree, "main", "refs/heads/feature", "merge #1") {
                Ok(sha) => {
                    panic!("`{label}` accepted two rewrites of the same line as commit {sha}")
                }
                Err(error) => error,
            };

            let conflict = error
                .downcast_ref::<crate::error::Conflict>()
                .unwrap_or_else(|| {
                    panic!(
                        "`{label}` refused the conflict with {error:?}, which is not a \
                         `Conflict` — the client is told to fix the request, or to \
                         retry a server failure, instead of resolving the conflict"
                    )
                });
            assert!(
                conflict.message.contains("merge conflict detected"),
                "`{label}` reported a conflict as {:?}",
                conflict.message
            );
        }
    }
}

/// How [`super::git_rebase_merge`] reports the two outcomes that belong to the
/// caller rather than to the server.
///
/// `MergeStrategy::Merge` and `MergeStrategy::Squash` already answer a merge
/// conflict with a `409` (`merge_conflict_gate_tests`), but the rebase strategy
/// declared both its state outcomes with `bail!` — an anonymous `anyhow::Error`
/// the HTTP funnel can only classify as a `500`. The same endpoint, on the same
/// conflicting pull request, therefore answered differently depending on the
/// strategy: "the server is broken" about a situation the server understood
/// perfectly and the author can act on (`card_592138c542be`).
///
/// Both directions are pinned, because typing the conflict is only half of it:
/// a rebase that failed for our own reasons must stay a `500`, or the split has
/// simply moved the lie to the other side.
#[cfg(test)]
#[cfg(unix)]
mod rebase_merge_status_tests {
    use super::merge_configuration_ownership_tests::{content_merge_fixture, git};
    use super::merge_conflict_gate_tests::line_conflict_fixture;
    use std::path::Path;

    /// Publish a fixture worktree as the bare repository the merge path serves.
    fn serve_bare(worktree: &Path, bare: &Path) {
        let source = worktree.to_string_lossy().to_string();
        let target = bare.to_string_lossy().to_string();
        git(worktree, &["clone", "--bare", "-q", &source, &target]);
    }

    /// Plant a `pre-receive` hook in the served repository.
    ///
    /// This is the only way to act *inside* the window the race lives in: the
    /// rebase clones, replays and pushes within one call, so the base branch has
    /// to move while that push is being served. The hook reads its stdin so git
    /// never sees a broken pipe instead of the exit status under test.
    fn plant_pre_receive(bare: &Path, body: &str) {
        plant_hook(bare, "pre-receive", &format!("cat >/dev/null\n{body}"));
    }

    fn plant_hook(bare: &Path, name: &str, body: &str) {
        use std::os::unix::fs::PermissionsExt;

        let hook = bare.join("hooks").join(name);
        std::fs::create_dir_all(hook.parent().expect("hooks directory")).expect("hooks directory");
        std::fs::write(&hook, format!("#!/bin/sh\n{body}")).expect("hook script");
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))
            .expect("hook must be executable");
    }

    fn expect_conflict(error: &anyhow::Error, what: &str) -> String {
        let conflict = error
            .downcast_ref::<crate::error::Conflict>()
            .unwrap_or_else(|| {
                panic!(
                    "{what} was reported as {error:?}, which is not a `Conflict` — the client \
                     is told the server failed, and retries (and alerts) on an incident that \
                     never happened"
                )
            });
        conflict.message.clone()
    }

    /// The message of a `Conflict` reaches the client verbatim, so it must
    /// describe the state and carry nothing git said or where the server keeps
    /// its files (H-05).
    fn assert_no_internals(message: &str, bare: &Path) {
        for leak in [
            "CONFLICT",
            "Merge conflict",
            "hint:",
            "error:",
            "fatal:",
            "plombir-git-rebase",
            ".git",
        ] {
            assert!(
                !message.contains(leak),
                "the conflict message carries {leak:?} from git's own output: {message:?}"
            );
        }
        assert!(
            !message.contains(&*bare.to_string_lossy()),
            "the conflict message carries the server's repository path: {message:?}"
        );
    }

    /// Both branches rewrite the same line: git stops the replay and leaves it
    /// to a human. That is a `409`, exactly as it is for `merge` and `squash`.
    #[test]
    fn a_rebase_git_cannot_replay_is_a_conflict_not_a_server_failure() {
        let dir = tempfile::tempdir().expect("fixture directory");
        let worktree = line_conflict_fixture(dir.path());
        let bare = dir.path().join("served.git");
        serve_bare(&worktree, &bare);

        let error = match super::git_rebase_merge(
            &bare,
            "main",
            "refs/heads/feature",
            &super::GitPerson::server(),
            &|_, _| Ok(()),
            &super::MergeMarks::of(&bare, 1),
        ) {
            Ok(sha) => panic!("rebase accepted two rewrites of one line as commit {sha}"),
            Err(error) => error,
        };

        let message = expect_conflict(&error, "a rebase conflict");
        assert!(
            message.contains("rebase conflict"),
            "a rebase conflict was reported as {message:?}"
        );
        assert_no_internals(&message, &bare);

        assert_eq!(
            git_stdout(&bare, &["rev-parse", "refs/heads/main"]),
            git_stdout(&worktree, &["rev-parse", "refs/heads/main"]),
            "the refused rebase moved the base branch anyway"
        );
    }

    /// Others write to the served repository while a replay clones it, and a clone
    /// that copies the objects fails on a temporary one that is gone before its
    /// turn. This one has none of its own to begin with.
    #[test]
    fn a_replay_borrows_the_objects_of_the_repository() {
        let dir = tempfile::tempdir().expect("fixture directory");
        let worktree = content_merge_fixture(dir.path());
        let bare = dir.path().join("served.git");
        serve_bare(&worktree, &bare);
        let bare = std::fs::canonicalize(&bare).expect("served repository");
        let replay = dir.path().join("replay");
        let gateway = rg_git::cli_gateway::global_gateway()
            .as_ref()
            .expect("git gateway must initialize");

        super::replay_rebase(
            &rg_git::invocation::local(gateway),
            &bare,
            &replay,
            "origin/main",
            &git_stdout(&bare, &["rev-parse", "refs/heads/feature"]),
            &super::GitPerson::server(),
        )
        .expect("the replay");

        let borrowed = std::fs::read_to_string(replay.join(".git/objects/info/alternates"))
            .expect("the clone copied the objects");
        assert_eq!(Path::new(borrowed.trim()), bare.join("objects"));
        let base = git_stdout(&bare, &["rev-parse", "refs/heads/main"]);
        let (folder, file) = base.split_at(2);
        assert!(!replay.join(".git/objects").join(folder).join(file).exists());
    }

    #[allow(dead_code)]
    mod repeated_tree {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/support/repeated_tree.rs"
        ));
    }

    fn replay(bare: &Path, scratch: &Path) -> anyhow::Result<super::RebaseReplay> {
        let gateway = rg_git::cli_gateway::global_gateway()
            .as_ref()
            .expect("git gateway must initialize");
        super::replay_rebase(
            &rg_git::invocation::local(gateway),
            &std::fs::canonicalize(bare).expect("served repository"),
            scratch,
            "origin/main",
            &git_stdout(bare, &["rev-parse", "refs/heads/feature"]),
            &super::GitPerson::server(),
        )
    }

    /// card_4f3cc56605bf: a rebase wrote the whole tree of the head to the disk,
    /// and a few objects are any number of files.
    #[test]
    fn a_replay_lays_no_file_out() {
        let dir = tempfile::tempdir().expect("fixture directory");
        let worktree = content_merge_fixture(dir.path());
        let bare = dir.path().join("served.git");
        serve_bare(&worktree, &bare);
        let scratch = dir.path().join("replay");

        let replayed = replay(&bare, &scratch).expect("the replay");
        assert!(matches!(replayed, super::RebaseReplay::Replayed { .. }));
        let laid_out: Vec<_> = std::fs::read_dir(&scratch)
            .expect("the clone")
            .map(|entry| entry.expect("an entry").file_name())
            .filter(|name| name != ".git")
            .collect();
        assert!(laid_out.is_empty(), "{laid_out:?}");
        assert_eq!(
            git_stdout(&scratch, &["show", "HEAD:file.txt"]),
            "ONE\ntwo\nthree\nfour\nfive\nSIX"
        );
    }

    /// The limit of a merge holds for each commit that is replayed: what one of
    /// them does and a later one takes back is not to be seen at the ends.
    #[test]
    fn a_rebase_of_too_many_paths_is_refused_whichever_commit_has_them() {
        for taken_back in [false, true] {
            let dir = tempfile::tempdir().expect("fixture directory");
            let worktree = content_merge_fixture(dir.path());
            let bare = dir.path().join("served.git");
            serve_bare(&worktree, &bare);
            let repo = rg_git::repository::open(&bare).expect("open the fixture");
            for (branch, text) in [("main", "ours"), ("feature", "theirs")] {
                let branch = format!("refs/heads/{branch}");
                let tip = git_stdout(&bare, &["rev-parse", &branch]);
                let id = gix::ObjectId::from_hex(tip.as_bytes()).expect("a commit");
                let blob = repo.write_blob(text).expect("a blob").detach();
                let many = repeated_tree::large_tree(&repo, blob);
                let mut tip_now = repeated_tree::commit_with(&repo, id, many, false);
                if taken_back && text == "theirs" {
                    let tree = format!("{tip}^{{tree}}");
                    tip_now = git_stdout(
                        &bare,
                        &[
                            "-c",
                            "user.name=Fixture",
                            "-c",
                            "user.email=fixture@example.invalid",
                            "commit-tree",
                            "-p",
                            &tip_now,
                            "-m",
                            "take them back",
                            &tree,
                        ],
                    );
                }
                git(&bare, &["update-ref", &branch, &tip_now]);
            }
            let before = git_stdout(&bare, &["rev-parse", "refs/heads/main"]);

            let error = super::git_rebase_merge(
                &bare,
                "main",
                "refs/heads/feature",
                &super::GitPerson::server(),
                &|_, _| Ok(()),
                &super::MergeMarks::of(&bare, 1),
            )
            .expect_err("both sides change a hundred thousand files");
            let message = expect_conflict(&error, "a rebase of too many paths");
            assert_eq!(message, super::MERGE_TOO_LARGE);
            assert_no_internals(&message, &bare);
            assert_eq!(git_stdout(&bare, &["rev-parse", "refs/heads/main"]), before);
            let beside: Vec<_> = std::fs::read_dir(dir.path())
                .expect("the directory of the repository")
                .map(|entry| entry.expect("an entry").file_name())
                .filter(|name| name != "served.git" && *name != *worktree.file_name().unwrap())
                .collect();
            assert!(beside.is_empty(), "left behind: {beside:?}");
        }
    }

    /// What `git rebase` makes of a history, this replay makes of it: which
    /// commits are left out, whose they are, what they say, and their files.
    #[test]
    fn a_replay_ends_as_git_rebase_does() {
        let dir = tempfile::tempdir().expect("fixture directory");
        let worktree = content_merge_fixture(dir.path());
        let commit = |files: &[(&str, &str)], message: &str| {
            for (name, content) in files {
                std::fs::write(worktree.join(name), content).expect("a file");
            }
            git(&worktree, &["add", "-A"]);
            git(
                &worktree,
                &[
                    "commit",
                    "-q",
                    "--allow-empty",
                    "--cleanup=verbatim",
                    "--author=Somebody Else <else@example.invalid>",
                    "--date=2020-02-02T02:02:02+0200",
                    "-m",
                    message,
                ],
            );
        };
        let checkout = |branch: &str| git(&worktree, &["checkout", "-q", branch]);
        let lines = |change: &str| format!("a\nb\nc\nd\n{change}\n");

        // Where both start: a list that both sides append to, and a file each.
        checkout("feature");
        git(&worktree, &["reset", "-q", "--hard", "main~1"]);
        let moved = lines("e");
        let start = [
            (".gitattributes", "list merge=union\n"),
            ("list", "start\n"),
            ("moved", moved.as_str()),
            ("same", "old\n"),
        ];
        commit(&start, "start");
        git(&worktree, &["branch", "-f", "side"]);
        checkout("main");
        git(&worktree, &["reset", "-q", "--hard", "feature"]);
        commit(&[("picked", "picked\n")], "picked on main");
        commit(&[("list", "start\nmain\n")], "list on main");
        commit(
            &[("same", "new\n"), ("more", "x\n")],
            "same end, other patch",
        );
        commit(&[("moved", lines("E").as_str())], "edit what is moved");

        checkout("side");
        commit(&[("side", "side\n")], "on a side branch");
        checkout("feature");
        commit(&[("picked", "picked\n")], "the patch that main has");
        commit(&[], "empty from the start");
        commit(
            &[("list", "start\nfeature\n")],
            "  list on feature  \n\n# not a comment\n\n\ntrailer: yes\n\n",
        );
        git(&worktree, &["merge", "-q", "--no-edit", "side"]);
        commit(&[("same", "new\n")], "nothing left of it");
        std::fs::rename(worktree.join("moved"), worktree.join("renamed")).expect("rename");
        commit(&[], "rename");

        let bare = dir.path().join("served.git");
        serve_bare(&worktree, &bare);
        let scratch = dir.path().join("replay");
        let replayed = replay(&bare, &scratch).expect("the replay");
        assert!(matches!(replayed, super::RebaseReplay::Replayed { .. }));

        git(&worktree, &["rebase", "-q", "main"]);
        let of = |repo: &Path, range: &str| {
            let format = "--format=%T%n%an <%ae> %ad%n%B%n--";
            git_stdout(repo, &["log", "--reverse", format, range])
        };
        let by_git = of(&worktree, "main..feature");
        assert_eq!(of(&scratch, "origin/main..HEAD"), by_git);
        assert!(by_git.contains("empty from the start"), "{by_git}");
        assert!(by_git.contains("on a side branch"), "{by_git}");
        for left_out in ["the patch that main has", "nothing left of it", "Merge"] {
            assert!(!by_git.contains(left_out), "{by_git}");
        }
        assert_eq!(
            git_stdout(&scratch, &["log", "-1", "--format=%cn", "HEAD"]),
            super::GitPerson::server().name
        );

        // On top of the base already, the commits stay what they are.
        let feature = git_stdout(&worktree, &["rev-parse", "feature"]);
        let source = worktree.to_string_lossy();
        git(&bare, &["fetch", "-q", &source, "+feature:feature"]);
        let scratch = dir.path().join("again");
        replay(&bare, &scratch).expect("the replay");
        assert_eq!(git_stdout(&scratch, &["rev-parse", "HEAD"]), feature);
    }

    /// A commit in the middle that does not apply ends the replay where it ends
    /// `git rebase`, although a later one takes the change back and a merge of the
    /// two branches would be clean.
    #[test]
    fn a_replay_stops_at_the_commit_that_git_rebase_stops_at() {
        for deleted in [false, true] {
            let dir = tempfile::tempdir().expect("fixture directory");
            let worktree = content_merge_fixture(dir.path());
            if deleted {
                git(&worktree, &["rm", "-q", "file.txt"]);
                git(&worktree, &["commit", "-q", "-m", "delete the file"]);
            }
            git(&worktree, &["checkout", "-q", "feature"]);
            git(&worktree, &["reset", "-q", "--hard", "main~1"]);
            if deleted {
                git(&worktree, &["reset", "-q", "--hard", "main~2"]);
            }
            let before = std::fs::read_to_string(worktree.join("file.txt")).expect("the file");
            let commit = |name: &str, content: &str| {
                std::fs::write(worktree.join(name), content).expect("a file");
                git(&worktree, &["add", "-A"]);
                git(&worktree, &["commit", "-q", "-m", "one of three"]);
                git_stdout(&worktree, &["rev-parse", "HEAD"])
            };
            commit("first.txt", "applies\n");
            let stops = commit("file.txt", &before.replace("one", "1"));
            commit("file.txt", &before);

            let bare = dir.path().join("served.git");
            serve_bare(&worktree, &bare);
            let main = git_stdout(&bare, &["rev-parse", "refs/heads/main"]);
            let replayed = replay(&bare, &dir.path().join("replay")).expect("the replay");
            let super::RebaseReplay::Conflicted { details } = replayed else {
                panic!("the commit in the middle was taken, deleted: {deleted}");
            };
            assert!(details.contains(&stops), "{details}");

            let by_git = rg_git::cli_gateway::global_gateway()
                .as_ref()
                .expect("git gateway must initialize")
                .run(&["rebase", "main"], Some(&worktree))
                .expect("git must run");
            assert!(!by_git.success(), "deleted: {deleted}");
            assert_eq!(git_stdout(&worktree, &["rev-parse", "REBASE_HEAD"]), stops);

            let error = super::git_rebase_merge(
                &bare,
                "main",
                "refs/heads/feature",
                &super::GitPerson::server(),
                &|_, _| Ok(()),
                &super::MergeMarks::of(&bare, 1),
            )
            .expect_err("a commit in the middle does not apply");
            let message = expect_conflict(&error, "a conflict in the middle");
            assert!(message.contains("rebase conflict"), "{message}");
            assert_no_internals(&message, &bare);
            assert_eq!(git_stdout(&bare, &["rev-parse", "refs/heads/main"]), main);
        }
    }

    /// Whoever moves a ref holds its lock file for a moment. A merge that meets it
    /// there waits, whichever its strategy; git by itself gives up after 100 ms.
    #[test]
    fn a_rebase_waits_for_the_lock_of_the_base_branch() {
        let dir = tempfile::tempdir().expect("fixture directory");
        let worktree = content_merge_fixture(dir.path());
        let bare = dir.path().join("served.git");
        serve_bare(&worktree, &bare);
        let lock = bare.join("refs/heads/main.lock");
        let released = std::cell::OnceCell::new();

        // Called between the replay and the push, so the push is what meets it.
        let merged = super::git_rebase_merge(
            &bare,
            "main",
            "refs/heads/feature",
            &super::GitPerson::server(),
            &|_, _| {
                std::fs::write(&lock, "").expect("lock the base branch");
                let lock = lock.clone();
                let release = std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_secs(1));
                    std::fs::remove_file(lock).expect("the lock was not respected");
                });
                assert!(released.set(release).is_ok(), "held twice");
                Ok(())
            },
            &super::MergeMarks::of(&bare, 1),
        )
        .expect("the lock was gone after a second");

        released.into_inner().expect("held").join().expect("unlock");
        assert_eq!(git_stdout(&bare, &["rev-parse", "refs/heads/main"]), merged);
    }

    /// No `gc` of git's own goes on behind the push: it would delete unreachable
    /// objects, and have the locks of the refs that the merge writes next.
    #[test]
    fn a_rebase_starts_no_collection() {
        let dir = tempfile::tempdir().expect("fixture directory");
        let worktree = content_merge_fixture(dir.path());
        let bare = dir.path().join("served.git");
        serve_bare(&worktree, &bare);
        // One pack is too many already, and git asks this hook before it begins.
        for branch in ["main", "feature"] {
            let pack = bare.join("objects/pack").join(branch);
            let commit = git_stdout(&bare, &["rev-parse", branch]);
            let list = dir.path().join("commit");
            std::fs::write(&list, commit).expect("list the commit");
            let script = format!("git pack-objects -q {pack:?} <{list:?}");
            let status = std::process::Command::new("sh")
                .args(["-c", &script])
                .current_dir(&bare)
                .stdout(std::process::Stdio::null())
                .status();
            assert!(status.expect("pack the commit").success());
        }
        git(&bare, &["config", "gc.autoPackLimit", "1"]);
        git(&bare, &["config", "gc.autoDetach", "false"]);
        let asked = dir.path().join("asked");
        plant_hook(&bare, "pre-auto-gc", &format!("touch {asked:?}\nexit 1\n"));
        let push = |option: Option<&str>| {
            let bare = bare.to_str().expect("a path");
            let mut args = vec!["push", "-q"];
            args.extend(option);
            let refspec = format!("main:refs/heads/copy-{}", option.is_some());
            args.extend([bare, &refspec]);
            git(&worktree, &args);
        };
        push(None);
        assert!(asked.exists(), "the control: git collects by itself");
        std::fs::remove_file(&asked).expect("forget it");

        super::git_rebase_merge(
            &bare,
            "main",
            "refs/heads/feature",
            &super::GitPerson::server(),
            &|_, _| Ok(()),
            &super::MergeMarks::of(&bare, 1),
        )
        .expect("the merge");
        push(Some(&rg_git::invocation::receive_pack_option()));

        assert!(!asked.exists(), "a collection was to begin");
    }

    /// The base branch moves while the replay is running and the fast-forward is
    /// rejected. The request was correct and is worth retrying — a `409`, not an
    /// incident.
    #[test]
    fn a_base_branch_that_moved_under_the_rebase_is_a_conflict() {
        let dir = tempfile::tempdir().expect("fixture directory");
        let worktree = content_merge_fixture(dir.path());
        let bare = dir.path().join("served.git");
        serve_bare(&worktree, &bare);
        plant_pre_receive(
            &bare,
            // Written as a loose ref rather than with `git update-ref`, which a
            // hook cannot use: git serves a push inside a quarantine
            // environment where ref updates are forbidden.
            "git rev-parse refs/heads/main^ > \"${GIT_DIR:-.}/refs/heads/main\"\nexit 1\n",
        );

        let error = match super::git_rebase_merge(
            &bare,
            "main",
            "refs/heads/feature",
            &super::GitPerson::server(),
            &|_, _| Ok(()),
            &super::MergeMarks::of(&bare, 1),
        ) {
            Ok(sha) => panic!("the rejected push was reported as merge commit {sha}"),
            Err(error) => error,
        };

        let message = expect_conflict(&error, "a base branch that advanced mid-rebase");
        assert!(
            message.contains("base branch advanced"),
            "a lost race for the base branch was reported as {message:?}"
        );
        assert_no_internals(&message, &bare);
    }

    /// What was replayed belongs on the tip it was replayed onto. Put back to an
    /// older commit, or deleted, in the meantime, the branch would take it as a
    /// fast-forward or as a new branch, and with it the commits its owner had
    /// just removed.
    #[test]
    fn a_rebase_does_not_bring_back_what_was_taken_off_the_base_branch() {
        for deleted in [false, true] {
            let dir = tempfile::tempdir().expect("fixture directory");
            let worktree = content_merge_fixture(dir.path());
            let bare = dir.path().join("served.git");
            serve_bare(&worktree, &bare);
            let older = git_stdout(&bare, &["rev-parse", "refs/heads/main^"]);

            let merged = super::git_rebase_merge(
                &bare,
                "main",
                "refs/heads/feature",
                &super::GitPerson::server(),
                &|_, _| {
                    if deleted {
                        git(&bare, &["update-ref", "-d", "refs/heads/main"]);
                    } else {
                        git(&bare, &["update-ref", "refs/heads/main", &older]);
                    }
                    Ok(())
                },
                &super::MergeMarks::of(&bare, 1),
            );

            let heads = git_stdout(
                &bare,
                &["for-each-ref", "--format=%(objectname)", "refs/heads/main"],
            );
            assert_eq!(heads, if deleted { "" } else { older.as_str() });
            let error = merged.expect_err("the tip it was replayed onto is gone");
            let message = expect_conflict(&error, "a base branch that was put back");
            assert_no_internals(&message, &bare);
        }
    }

    /// The other direction: the push is rejected with the base branch still
    /// exactly where the rebase found it. Nothing about the caller's request
    /// explains that, so it has to stay a server failure — otherwise the split
    /// only moved the lie, and a broken repository would answer "retry later"
    /// forever.
    #[test]
    fn a_push_that_failed_on_its_own_stays_a_server_failure() {
        let dir = tempfile::tempdir().expect("fixture directory");
        let worktree = content_merge_fixture(dir.path());
        let bare = dir.path().join("served.git");
        serve_bare(&worktree, &bare);
        plant_pre_receive(&bare, "exit 1\n");

        let error = match super::git_rebase_merge(
            &bare,
            "main",
            "refs/heads/feature",
            &super::GitPerson::server(),
            &|_, _| Ok(()),
            &super::MergeMarks::of(&bare, 1),
        ) {
            Ok(sha) => panic!("the rejected push was reported as merge commit {sha}"),
            Err(error) => error,
        };

        assert!(
            error.downcast_ref::<crate::error::Conflict>().is_none(),
            "a push the base branch does not explain was reported as a `Conflict`: {error:?}"
        );
    }

    fn git_stdout(repo: &Path, args: &[&str]) -> String {
        let output = rg_git::cli_gateway::global_gateway()
            .as_ref()
            .expect("git gateway must initialize")
            .run(args, Some(repo))
            .expect("git must run");
        assert!(
            output.success(),
            "git {args:?} failed: {}",
            output.stderr_str()
        );
        output.stdout_str().trim().to_string()
    }
}

/// A fork pull request's fetch brings its head branch and nothing else
/// (card_e62ac71c4768's sideways sweep).
#[cfg(test)]
mod fork_fetch_tests {
    use super::merge_configuration_ownership_tests::{git, init_fixture};
    use super::{run_fork_fetch, ScratchRef};

    fn refs_in(repo: &std::path::Path) -> Vec<String> {
        rg_git::cli_gateway::global_gateway()
            .as_ref()
            .unwrap()
            .run(&["for-each-ref", "--format=%(refname)"], Some(repo))
            .unwrap()
            .stdout_str()
            .lines()
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn a_fork_fetch_leaves_the_fork_s_tags_in_the_fork() {
        let root = tempfile::tempdir().unwrap();
        let fork = init_fixture(root.path());
        git(&fork, &["commit", "-q", "--allow-empty", "-m", "tagged"]);
        git(&fork, &["tag", "v-from-the-fork"]);
        git(&fork, &["commit", "-q", "--allow-empty", "-m", "head"]);
        let base = root.path().join("base.git");
        git(root.path(), &["init", "-q", "--bare", "base.git"]);

        let scratch = ScratchRef::new(&base);
        let output = run_fork_fetch(
            rg_git::cli_gateway::global_gateway().as_ref().unwrap(),
            &fork,
            "refs/heads/main",
            scratch.name(),
            &base,
        )
        .unwrap();
        assert!(output.success(), "{}", output.stderr_str());

        assert_eq!(
            refs_in(&base),
            vec![scratch.name()],
            "the fetch wrote more than its scratch ref into the base repository"
        );
    }
}

#[cfg(test)]
mod merge_message_tests {
    use super::{
        co_author_trailer, merge_commit_message, squash_commit_message, GitPerson, PullRequest,
        SquashedCommits,
    };

    fn pull_request(title: &str, body: Option<&str>) -> PullRequest {
        let now = chrono::Utc::now();
        PullRequest {
            id: 1,
            repo_id: 1,
            number: 7,
            title: title.to_string(),
            body: body.map(str::to_string),
            state: "open".to_string(),
            is_draft: false,
            auto_merge_enabled: false,
            auto_merge_strategy: None,
            auto_merge_enabled_by_id: None,
            auto_merge_enabled_at: None,
            author_id: 1,
            reviewer_id: None,
            head_branch: "feature".to_string(),
            base_branch: "main".to_string(),
            head_sha: None,
            merge_strategy: None,
            merge_commit_sha: None,
            base_sha: None,
            head_repo_id: None,
            head_is_external: false,
            ci_approved_sha: None,
            ci_approved_by: None,
            ci_approved_at: None,
            milestone_id: None,
            labels: None,
            created_at: now,
            updated_at: now,
            closed_at: None,
            merged_at: None,
            original_author: None,
            original_author_id: None,
            original_service: None,
            closing_issues: None,
        }
    }

    fn subjects(names: &[&str]) -> SquashedCommits {
        SquashedCommits {
            subjects: names.iter().map(|name| name.to_string()).collect(),
            authors: Vec::new(),
        }
    }

    fn person(name: &str, email: &str) -> GitPerson {
        GitPerson {
            name: name.to_string(),
            email: email.to_string(),
        }
    }

    fn pr_author() -> GitPerson {
        person("pr-author", "pr-author@example.com")
    }

    /// card_422fc7bcac73: the squash commit is the only trace the pull request
    /// leaves on the base branch, so its subject is the title and its body the
    /// description.
    #[test]
    fn a_squash_is_titled_after_the_pull_request_and_carries_its_description() {
        let pr = pull_request("Add the parser", Some("  Why: the old one leaked.\n"));
        assert_eq!(
            squash_commit_message(&pr, &subjects(&["wip", "fix"]), &pr_author()),
            "Add the parser (#7)\n\nWhy: the old one leaked."
        );
    }

    #[test]
    fn a_squash_without_a_description_lists_the_commits_it_replaces() {
        let pr = pull_request("Add the parser", Some("   "));
        assert_eq!(
            squash_commit_message(&pr, &subjects(&["first", "second"]), &pr_author()),
            "Add the parser (#7)\n\n* first\n* second"
        );
    }

    #[test]
    fn a_long_squash_list_stops_and_says_how_many_it_left_out() {
        let pr = pull_request("Big", None);
        let many = SquashedCommits {
            subjects: (0..super::SQUASH_MESSAGE_SUBJECTS + 3)
                .map(|index| format!("c{index}"))
                .collect(),
            authors: Vec::new(),
        };
        let message = squash_commit_message(&pr, &many, &pr_author());
        assert_eq!(
            message
                .lines()
                .filter(|line| line.starts_with("* c"))
                .count(),
            super::SQUASH_MESSAGE_SUBJECTS
        );
        assert!(message.ends_with("* … and 3 more"), "{message}");
    }

    #[test]
    fn a_squash_with_nothing_to_say_falls_back_to_the_generated_subject() {
        let pr = pull_request("  ", None);
        assert_eq!(
            squash_commit_message(&pr, &SquashedCommits::default(), &pr_author()),
            "Squash merge pull request #7 from feature"
        );
    }

    /// card_fbdf6fe490e9: everyone else who wrote one of the squashed commits
    /// is credited once, in the order they first appear; the squash's own
    /// author is not, whatever case their email was written in.
    #[test]
    fn a_squash_credits_every_other_commit_author_once() {
        let pr = pull_request("Add the parser", Some("Why: the old one leaked."));
        let squashed = SquashedCommits {
            subjects: subjects(&["a", "b", "c", "d"]).subjects,
            authors: vec![
                person("PR Author (laptop)", "PR-Author@Example.com"),
                person("Second Dev", "second@example.com"),
                person("Third Dev", "third@example.com"),
            ],
        };
        assert_eq!(
            squash_commit_message(&pr, &squashed, &pr_author()),
            "Add the parser (#7)\n\nWhy: the old one leaked.\n\n\
             Co-authored-by: Second Dev <second@example.com>\n\
             Co-authored-by: Third Dev <third@example.com>"
        );
        // And the other way round: an account email in capitals is still the
        // same person as a commit that wrote it in lower case.
        let shouting = person("pr-author", "PR-AUTHOR@EXAMPLE.COM");
        let squashed = SquashedCommits {
            subjects: subjects(&["a"]).subjects,
            authors: vec![pr_author()],
        };
        assert_eq!(
            squash_commit_message(&pr, &squashed, &shouting),
            "Add the parser (#7)\n\nWhy: the old one leaked."
        );
    }

    #[test]
    fn a_squash_of_one_authors_commits_has_no_trailers() {
        let pr = pull_request("Add the parser", None);
        let squashed = SquashedCommits {
            subjects: subjects(&["first", "second"]).subjects,
            authors: vec![pr_author()],
        };
        assert_eq!(
            squash_commit_message(&pr, &squashed, &pr_author()),
            "Add the parser (#7)\n\n* first\n* second"
        );
    }

    /// A description that already ends in the trailer — written by hand, or
    /// copied from a commit — keeps its own line and gains no second one.
    #[test]
    fn a_squash_does_not_repeat_a_co_author_the_description_credits() {
        let pr = pull_request(
            "Add the parser",
            Some("Pairing.\n\nco-authored-by: Second <SECOND@example.com>"),
        );
        let squashed = SquashedCommits {
            subjects: subjects(&["first"]).subjects,
            authors: vec![person("Second Dev", "second@example.com")],
        };
        assert_eq!(
            squash_commit_message(&pr, &squashed, &pr_author()),
            "Add the parser (#7)\n\nPairing.\n\nco-authored-by: Second <SECOND@example.com>"
        );
    }

    #[test]
    fn a_squash_with_only_co_authors_to_say_puts_them_under_the_subject() {
        let pr = pull_request("  ", None);
        let squashed = SquashedCommits {
            subjects: Vec::new(),
            authors: vec![person("Second Dev", "second@example.com")],
        };
        assert_eq!(
            squash_commit_message(&pr, &squashed, &pr_author()),
            "Squash merge pull request #7 from feature\n\n\
             Co-authored-by: Second Dev <second@example.com>"
        );
    }

    #[test]
    fn a_co_author_line_needs_the_token_and_an_email() {
        assert_eq!(
            co_author_trailer("Co-Authored-By:  Ann Lee <ann@example.com> "),
            Some(person("Ann Lee", "ann@example.com"))
        );
        assert_eq!(
            co_author_trailer("Signed-off-by: Ann <ann@example.com>"),
            None
        );
        assert_eq!(co_author_trailer("Co-authored-by: Ann"), None);
        assert_eq!(co_author_trailer("Co-authored-by: Ann <>"), None);
    }

    #[test]
    fn a_merge_commit_carries_the_title_under_the_generated_subject() {
        assert_eq!(
            merge_commit_message(&pull_request("Add the parser", None)),
            "Merge pull request #7 from feature\n\nAdd the parser"
        );
    }
}

#[cfg(test)]
mod pr_labels_round1_tests {
    use super::*;
    use rg_db::entities::{label, pr_event, repo_collaborator};
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, Set};

    struct PrFixture {
        _dir: tempfile::TempDir,
        repo_root: PathBuf,
        db: DatabaseConnection,
        owner: rg_db::entities::user::Model,
        writer: rg_db::entities::user::Model,
        repo: repo_entity::Model,
        collab: repo_collaborator::Model,
        bug_id: i64,
    }

    fn seed_bare_branches(bare: &std::path::Path) {
        let work = bare.parent().unwrap().join("work");
        let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
        for (cwd, args) in [
            (
                bare.parent().unwrap(),
                vec![
                    "clone",
                    "-q",
                    bare.to_str().unwrap(),
                    work.to_str().unwrap(),
                ],
            ),
            (&work, vec!["config", "user.name", "Tester"]),
            (
                &work,
                vec!["config", "user.email", "tester@example.invalid"],
            ),
            (&work, vec!["checkout", "-q", "-b", "main"]),
            (&work, vec!["commit", "-q", "--allow-empty", "-m", "init"]),
            (&work, vec!["push", "-q", "origin", "main"]),
            (&work, vec!["checkout", "-q", "-b", "feature"]),
            (&work, vec!["commit", "-q", "--allow-empty", "-m", "feat"]),
            (&work, vec!["push", "-q", "origin", "feature"]),
            (&work, vec!["checkout", "-q", "-b", "feature2", "main"]),
            (&work, vec!["commit", "-q", "--allow-empty", "-m", "feat2"]),
            (&work, vec!["push", "-q", "origin", "feature2"]),
        ] {
            let out = git.run(&args, Some(cwd)).expect("git command");
            assert!(out.success(), "git {args:?}: {}", out.stderr_str());
        }
    }

    impl PrFixture {
        async fn create() -> Self {
            let dir = tempfile::tempdir().expect("tempdir");
            let db = rg_db::connect_with_pool(
                &format!("sqlite://{}?mode=rwc", dir.path().join("t.db").display()),
                rg_db::TEST_CONNECT_TIMEOUT_SECS,
                60,
                4,
            )
            .await
            .expect("connect sqlite");
            rg_db::run_migrations(&db).await.expect("run migrations");
            let repo_root = dir.path().join("repos");
            std::fs::create_dir_all(&repo_root).unwrap();

            let owner = rg_db::ops::user_ops::create_user(
                &db,
                "prl_owner",
                "prl_owner@example.invalid",
                "x",
                "Owner",
            )
            .await
            .unwrap();
            let writer = rg_db::ops::user_ops::create_user(
                &db,
                "prl_writer",
                "prl_writer@example.invalid",
                "x",
                "Writer",
            )
            .await
            .unwrap();
            let repo = crate::repo::service::create_repo(
                &db, owner.id, "app", None, false, &repo_root, None,
            )
            .await
            .unwrap();
            seed_bare_branches(&repo_root.join(format!("{}/{}.git", owner.username, repo.name)));

            let now = Utc::now();
            let collab = rg_db::ops::repo_collaborator_ops::create(
                &db,
                repo_collaborator::ActiveModel {
                    id: sea_orm::NotSet,
                    repo_id: Set(repo.id),
                    user_id: Set(writer.id),
                    permission: Set("write".to_string()),
                    created_at: Set(now),
                },
            )
            .await
            .unwrap();
            let bug_id = rg_db::ops::label_ops::create(
                &db,
                label::ActiveModel {
                    id: sea_orm::NotSet,
                    repo_id: Set(repo.id),
                    name: Set("bug".to_string()),
                    color: Set("#d73a4a".to_string()),
                    description: Set(None),
                    created_at: Set(now),
                    updated_at: Set(now),
                },
            )
            .await
            .unwrap()
            .id;
            let _docs = rg_db::ops::label_ops::create(
                &db,
                label::ActiveModel {
                    id: sea_orm::NotSet,
                    repo_id: Set(repo.id),
                    name: Set("docs".to_string()),
                    color: Set("#0075ca".to_string()),
                    description: Set(None),
                    created_at: Set(now),
                    updated_at: Set(now),
                },
            )
            .await
            .unwrap();

            Self {
                _dir: dir,
                repo_root,
                db,
                owner,
                writer,
                repo,
                collab,
                bug_id,
            }
        }

        fn held_refs(&self) -> String {
            let bare = self
                .repo_root
                .join(format!("{}/{}.git", self.owner.username, self.repo.name));
            rg_git::cli_gateway::global_gateway()
                .as_ref()
                .unwrap()
                .run(&["for-each-ref", "refs/plombir"], Some(&bare))
                .unwrap()
                .stdout_str()
                .to_string()
        }
    }

    /// Finding 2: writer passes early write check, is downgraded to read by
    /// owner who then adds a label; writer's delayed `PATCH {"labels": []}`
    /// must fail with `Forbidden` (403) and keep the owner's label. Same for
    /// `POST` with labels: `Forbidden` (403) with no PR row and no held ref.
    #[tokio::test]
    async fn revoked_write_access_blocks_pr_label_clear_and_create() {
        let f = PrFixture::create().await;
        let pr = create_pr(
            &f.db,
            &f.repo_root,
            f.repo.id,
            f.writer.id,
            "Writer PR".to_string(),
            None,
            "feature".to_string(),
            "main".to_string(),
            None,
            false,
            None,
            None,
            None,
        )
        .await
        .expect("open PR");
        assert!(
            crate::repo::service::can_write_repo(&f.db, &f.repo, Some(f.writer.id))
                .await
                .unwrap(),
            "writer passes early check"
        );

        let db = f.db.clone();
        let repo_root = f.repo_root.clone();
        let owner_id = f.owner.id;
        let owner_name = f.owner.username.clone();
        let repo = f.repo.clone();
        let collab_id = f.collab.id;

        let err = update_pr_gated(
            &f.db,
            &f.repo_root,
            f.repo.id,
            pr.number,
            None,
            None,
            None,
            None,
            None,
            Some(vec![]),
            f.writer.id,
            None,
            || async move {
                // Owner revokes write access and adds `bug` after confirmation.
                crate::left_access::lower_permission(
                    &db,
                    owner_id,
                    &owner_name,
                    &repo,
                    collab_id,
                    "read",
                )
                .await
                .expect("lower permission to read");
                update_pr(
                    &db,
                    &repo_root,
                    repo.id,
                    pr.number,
                    None,
                    None,
                    None,
                    None,
                    None,
                    Some(vec!["bug".to_string()]),
                    owner_id,
                    None,
                )
                .await
                .expect("owner attaches bug");
            },
        )
        .await
        .expect_err("revoked writer must be refused with Forbidden");

        assert!(
            err.downcast_ref::<crate::error::Forbidden>().is_some(),
            "expected Forbidden (403), got {err:#}"
        );
        assert_eq!(
            pr_label_ops::get_label_names_by_pr_ids(&f.db, &[pr.id])
                .await
                .unwrap()
                .remove(&pr.id)
                .unwrap_or_default(),
            vec!["bug".to_string()],
            "owner's newly attached label must remain intact"
        );

        // Same window on `create_pr` with labels: must fail with Forbidden and
        // leave neither a PR row nor a held git ref.
        let refs_before = f.held_refs();
        let create_err = create_pr(
            &f.db,
            &f.repo_root,
            f.repo.id,
            f.writer.id,
            "Unauthorized labeled PR".to_string(),
            None,
            "feature2".to_string(),
            "main".to_string(),
            None,
            false,
            None,
            Some(vec!["bug".to_string()]),
            None,
        )
        .await
        .expect_err("revoked writer cannot create PR with labels");
        assert!(
            create_err
                .downcast_ref::<crate::error::Forbidden>()
                .is_some(),
            "expected Forbidden (403), got {create_err:#}"
        );
        assert_eq!(
            pull_request::Entity::find()
                .filter(pull_request::Column::RepoId.eq(f.repo.id))
                .all(&f.db)
                .await
                .unwrap()
                .len(),
            1,
            "no second PR row may be left behind"
        );
        assert_eq!(
            f.held_refs(),
            refs_before,
            "refused create_pr must discard its temporary held ref"
        );
    }

    /// Finding 4: label deleted after early check returns `NotFound` (404) and
    /// preserves the PR's existing labels on PATCH.
    #[tokio::test]
    async fn label_deleted_before_write_tx_returns_not_found_and_preserves_prior_labels() {
        let f = PrFixture::create().await;
        let pr = create_pr(
            &f.db,
            &f.repo_root,
            f.repo.id,
            f.owner.id,
            "Initial PR".to_string(),
            None,
            "feature".to_string(),
            "main".to_string(),
            None,
            false,
            None,
            Some(vec!["docs".to_string()]),
            None,
        )
        .await
        .expect("create PR with docs");

        let db = f.db.clone();
        let repo_id = f.repo.id;
        let bug_id = f.bug_id;
        let err = update_pr_gated(
            &f.db,
            &f.repo_root,
            f.repo.id,
            pr.number,
            Some("Should roll back".to_string()),
            None,
            None,
            None,
            None,
            Some(vec!["bug".to_string()]),
            f.owner.id,
            None,
            || async move {
                crate::label::service::delete_label(&db, repo_id, bug_id)
                    .await
                    .expect("delete bug label");
            },
        )
        .await
        .expect_err("deleted label must fail with NotFound");

        assert!(
            err.downcast_ref::<crate::error::NotFound>().is_some(),
            "expected NotFound (404), got {err:#}"
        );
        assert_eq!(
            pr_label_ops::get_label_names_by_pr_ids(&f.db, &[pr.id])
                .await
                .unwrap()
                .remove(&pr.id)
                .unwrap_or_default(),
            vec!["docs".to_string()],
            "prior label set must be preserved"
        );
        let reloaded = pull_request_ops::find_by_id(&f.db, pr.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            reloaded.title, "Initial PR",
            "PR title change must roll back with the failed label update"
        );
    }

    /// Finding 6: a label-only PATCH that read a closed PR before another
    /// request reopened it must report `reopened == false` even though the
    /// returned PR is `open`. Also verifies concurrent undraft emits a single
    /// `pull_request_marked_ready` event and concurrent close rejects the
    /// second writer with `Conflict` (409).
    #[tokio::test]
    async fn transition_flags_reflect_only_this_requests_locked_write() {
        let f = PrFixture::create().await;
        let pr = create_pr(
            &f.db,
            &f.repo_root,
            f.repo.id,
            f.owner.id,
            "Draft PR".to_string(),
            None,
            "feature".to_string(),
            "main".to_string(),
            None,
            true,
            None,
            None,
            None,
        )
        .await
        .expect("create draft PR");

        // Concurrent undraft: both read `is_draft = true`; only the first write
        // reports `draft_changed = Some(false)` and records one timeline event.
        let db = f.db.clone();
        let repo_root = f.repo_root.clone();
        let repo_id = f.repo.id;
        let owner_id = f.owner.id;
        let second_undraft = update_pr_gated(
            &f.db,
            &f.repo_root,
            f.repo.id,
            pr.number,
            None,
            None,
            None,
            Some(false),
            None,
            None,
            f.owner.id,
            None,
            || async move {
                let first_undraft = update_pr(
                    &db,
                    &repo_root,
                    repo_id,
                    pr.number,
                    None,
                    None,
                    None,
                    Some(false),
                    None,
                    None,
                    owner_id,
                    None,
                )
                .await
                .expect("first undraft succeeds");
                assert_eq!(first_undraft.draft_changed, Some(false));
            },
        )
        .await
        .expect("second undraft succeeds as idempotent no-op");
        assert_eq!(second_undraft.draft_changed, None);
        let ready_events = pr_event::Entity::find()
            .filter(pr_event::Column::PrId.eq(pr.id))
            .filter(pr_event::Column::EventType.eq("pull_request_marked_ready"))
            .all(&f.db)
            .await
            .unwrap();
        assert_eq!(
            ready_events.len(),
            1,
            "concurrent undraft must record exactly one pull_request_marked_ready event"
        );

        // Concurrent close: both read `state = open`; second write gets 409 Conflict.
        let db = f.db.clone();
        let repo_root = f.repo_root.clone();
        let close_conflict = update_pr_gated(
            &f.db,
            &f.repo_root,
            f.repo.id,
            pr.number,
            None,
            None,
            Some("closed".to_string()),
            None,
            None,
            None,
            f.owner.id,
            None,
            || async move {
                let first_close = update_pr(
                    &db,
                    &repo_root,
                    repo_id,
                    pr.number,
                    None,
                    None,
                    Some("closed".to_string()),
                    None,
                    None,
                    None,
                    owner_id,
                    None,
                )
                .await
                .expect("first close succeeds");
                assert!(first_close.closed);
            },
        )
        .await
        .expect_err("second concurrent close must fail with Conflict");
        assert!(
            close_conflict
                .downcast_ref::<crate::error::Conflict>()
                .is_some(),
            "expected Conflict (409), got {close_conflict:#}"
        );

        // Label-only PATCH that started while PR was closed, while another
        // request reopens it before the label write transaction begins:
        // `reopened` MUST be `false` even though `pull_request.state == "open"`.
        let db = f.db.clone();
        let repo_root = f.repo_root.clone();
        let label_outcome = update_pr_gated(
            &f.db,
            &f.repo_root,
            f.repo.id,
            pr.number,
            None,
            None,
            None,
            None,
            None,
            Some(vec!["bug".to_string()]),
            f.owner.id,
            None,
            || async move {
                let reopened = update_pr(
                    &db,
                    &repo_root,
                    repo_id,
                    pr.number,
                    None,
                    None,
                    Some("open".to_string()),
                    None,
                    None,
                    None,
                    owner_id,
                    None,
                )
                .await
                .expect("concurrent reopen succeeds");
                assert!(reopened.reopened);
            },
        )
        .await
        .expect("label-only update succeeds");
        assert_eq!(label_outcome.pull_request.state, "open");
        assert!(
            !label_outcome.reopened,
            "label-only PATCH must NOT report reopened=true for another request's reopen"
        );
        assert!(!label_outcome.closed);
        assert_eq!(label_outcome.draft_changed, None);
    }

    struct ServerPrFixture {
        _dir: tempfile::TempDir,
        repo_root: PathBuf,
        db: DatabaseConnection,
        owner: rg_db::entities::user::Model,
        writer: rg_db::entities::user::Model,
        repo: repo_entity::Model,
        bug_id: i64,
    }

    impl ServerPrFixture {
        async fn connect() -> Self {
            let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
                .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
            let db =
                rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 8)
                    .await
                    .expect("connect to disposable server database");
            rg_db::run_migrations(&db).await.expect("run migrations");

            let suffix = uuid::Uuid::new_v4().simple().to_string();
            let suffix = &suffix[..10];
            let dir = tempfile::tempdir().expect("tempdir");
            let repo_root = dir.path().join("repos");
            std::fs::create_dir_all(&repo_root).unwrap();

            let owner = rg_db::ops::user_ops::create_user(
                &db,
                &format!("srv_prl_own_{suffix}"),
                &format!("srv_prl_own_{suffix}@example.invalid"),
                "x",
                "Server PR Labels Owner",
            )
            .await
            .expect("create owner");
            let writer = rg_db::ops::user_ops::create_user(
                &db,
                &format!("srv_prl_wrt_{suffix}"),
                &format!("srv_prl_wrt_{suffix}@example.invalid"),
                "x",
                "Server PR Labels Writer",
            )
            .await
            .expect("create direct write collaborator");
            let repo = crate::repo::service::create_repo(
                &db,
                owner.id,
                &format!("srv_prl_app_{suffix}"),
                None,
                false,
                &repo_root,
                None,
            )
            .await
            .expect("create repo");
            assert_ne!(
                writer.id, repo.owner_id,
                "collaborator must not be personal owner so can_write_repo_in executes plain SELECT"
            );
            seed_bare_branches(&repo_root.join(format!("{}/{}.git", owner.username, repo.name)));

            let now = Utc::now();
            rg_db::ops::repo_collaborator_ops::create(
                &db,
                repo_collaborator::ActiveModel {
                    id: sea_orm::NotSet,
                    repo_id: Set(repo.id),
                    user_id: Set(writer.id),
                    permission: Set("write".to_string()),
                    created_at: Set(now),
                },
            )
            .await
            .expect("grant direct write permission");

            let bug_id = rg_db::ops::label_ops::create(
                &db,
                label::ActiveModel {
                    id: sea_orm::NotSet,
                    repo_id: Set(repo.id),
                    name: Set("bug".to_string()),
                    color: Set("#d73a4a".to_string()),
                    description: Set(None),
                    created_at: Set(now),
                    updated_at: Set(now),
                },
            )
            .await
            .expect("create bug label")
            .id;

            Self {
                _dir: dir,
                repo_root,
                db,
                owner,
                writer,
                repo,
                bug_id,
            }
        }

        async fn new_milestone(&self, title: &str) -> i64 {
            let now = Utc::now();
            rg_db::ops::milestone_ops::create(
                &self.db,
                rg_db::entities::milestone::ActiveModel {
                    repo_id: Set(self.repo.id),
                    title: Set(title.to_string()),
                    state: Set("open".to_string()),
                    created_at: Set(now),
                    updated_at: Set(now),
                    ..Default::default()
                },
            )
            .await
            .expect("create milestone")
            .id
        }

        fn held_refs(&self) -> String {
            let bare = self
                .repo_root
                .join(format!("{}/{}.git", self.owner.username, self.repo.name));
            rg_git::cli_gateway::global_gateway()
                .as_ref()
                .unwrap()
                .run(&["for-each-ref", "refs/plombir"], Some(&bare))
                .unwrap()
                .stdout_str()
                .to_string()
        }
    }

    tokio::task_local! {
        static AFTER_UPDATE_COMMIT_HOOK: crate::repo::service::AfterWriteCheckHook;
    }

    pub(super) async fn run_after_update_commit_hook() {
        let hook = AFTER_UPDATE_COMMIT_HOOK.try_with(Arc::clone).ok();
        if let Some(hook) = hook {
            hook().await;
        }
    }

    /// Two-step barrier placed immediately after `lock_repo_and_require_write`
    /// returns (so `can_write_repo_in`'s plain collaborator `SELECT` has
    /// finished and opened InnoDB's REPEATABLE READ snapshot) and before the
    /// competitor transaction commits. Zero `sleep`.
    fn write_check_barrier() -> (
        crate::repo::service::AfterWriteCheckHook,
        Arc<tokio::sync::Notify>,
        Arc<tokio::sync::Notify>,
    ) {
        let write_check_done = Arc::new(tokio::sync::Notify::new());
        let allow_proceed = Arc::new(tokio::sync::Notify::new());
        let once = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hook: crate::repo::service::AfterWriteCheckHook = Arc::new({
            let done = Arc::clone(&write_check_done);
            let proceed = Arc::clone(&allow_proceed);
            let once = Arc::clone(&once);
            move || -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
                let done = Arc::clone(&done);
                let proceed = Arc::clone(&proceed);
                let once = Arc::clone(&once);
                Box::pin(async move {
                    if !once.swap(true, std::sync::atomic::Ordering::SeqCst) {
                        done.notify_one();
                        proceed.notified().await;
                    }
                })
            }
        });
        (hook, write_check_done, allow_proceed)
    }

    /// Under InnoDB REPEATABLE READ, a direct `write` collaborator's
    /// `can_write_repo_in` runs a plain `SELECT` on `repo_collaborators` before
    /// `milestone_ops::hold`. With a true barrier between that `SELECT` and
    /// the concurrent milestone deletion's `COMMIT`, `hold` must still perform
    /// a current locking read (not a stale-snapshot `COUNT(*)`) and refuse both
    /// `create_pr` and `update_pr` with `NotFound` (404).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
    async fn server_collaborator_milestone_delete_sees_current_state_after_write_check() {
        use rg_db::entities::milestone;

        const BARRIER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
        let f = ServerPrFixture::connect().await;
        let pr = create_pr(
            &f.db,
            &f.repo_root,
            f.repo.id,
            f.writer.id,
            "Base PR".to_string(),
            None,
            "feature".to_string(),
            "main".to_string(),
            None,
            false,
            None,
            None,
            None,
        )
        .await
        .expect("open base PR as collaborator");
        let kept_refs = f.held_refs();

        // 1) `create_pr` with milestone as direct `write` collaborator vs delete.
        let gone_open = f.new_milestone("gone-open").await;
        let ahead = f.db.begin().await.expect("begin milestone delete");
        milestone::Entity::delete_by_id(gone_open)
            .exec(&ahead)
            .await
            .expect("delete milestone uncommitted");

        let (hook, write_check_done, allow_proceed) = write_check_barrier();
        let (db, root, repo_id, writer_id) =
            (f.db.clone(), f.repo_root.clone(), f.repo.id, f.writer.id);
        let opening = tokio::spawn(crate::repo::service::with_after_write_check_hook(
            hook,
            async move {
                create_pr(
                    &db,
                    &root,
                    repo_id,
                    writer_id,
                    "Planned open".to_string(),
                    None,
                    "feature2".to_string(),
                    "main".to_string(),
                    None,
                    false,
                    Some(gone_open),
                    None,
                    None,
                )
                .await
            },
        ));

        tokio::time::timeout(BARRIER_TIMEOUT, write_check_done.notified())
            .await
            .expect("create_pr must finish collaborator write check before delete commits");
        ahead.commit().await.expect("commit milestone deletion");
        allow_proceed.notify_one();

        let refused_open = opening
            .await
            .expect("join create_pr")
            .expect_err("create_pr must refuse deleted milestone");
        assert!(
            refused_open.is::<crate::error::NotFound>(),
            "create_pr expected NotFound (404), got {refused_open:#}"
        );
        assert!(
            pull_request_ops::find_by_repo_and_number(&f.db, f.repo.id, pr.number + 1)
                .await
                .unwrap()
                .is_none(),
            "refused create_pr must leave no PR row"
        );
        assert_eq!(
            f.held_refs(),
            kept_refs,
            "refused create_pr must leave no held ref"
        );

        // 2) `update_pr` with milestone as direct `write` collaborator vs delete.
        let gone_put = f.new_milestone("gone-put").await;
        let ahead = f.db.begin().await.expect("begin milestone delete");
        milestone::Entity::delete_by_id(gone_put)
            .exec(&ahead)
            .await
            .expect("delete milestone uncommitted");

        let (hook, write_check_done, allow_proceed) = write_check_barrier();
        let (db, root, repo_id, writer_id) =
            (f.db.clone(), f.repo_root.clone(), f.repo.id, f.writer.id);
        let putting = tokio::spawn(crate::repo::service::with_after_write_check_hook(
            hook,
            async move {
                update_pr(
                    &db,
                    &root,
                    repo_id,
                    pr.number,
                    None,
                    None,
                    None,
                    None,
                    Some(Some(gone_put)),
                    None,
                    writer_id,
                    None,
                )
                .await
            },
        ));

        tokio::time::timeout(BARRIER_TIMEOUT, write_check_done.notified())
            .await
            .expect("update_pr must finish collaborator write check before delete commits");
        ahead.commit().await.expect("commit milestone deletion");
        allow_proceed.notify_one();

        let refused_put = putting
            .await
            .expect("join update_pr")
            .expect_err("update_pr must refuse deleted milestone");
        assert!(
            refused_put.is::<crate::error::NotFound>(),
            "update_pr expected NotFound (404), got {refused_put:#}"
        );
        let reloaded = pull_request_ops::find_by_id(&f.db, pr.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            reloaded.milestone_id, None,
            "PR must not point to deleted milestone"
        );
    }

    /// Under InnoDB REPEATABLE READ, a direct `write` collaborator's
    /// `can_write_repo_in` runs a plain `SELECT` on `repo_collaborators` before
    /// `pr_label_ops::get_label_ids_for_update`. With a true barrier between
    /// that `SELECT` and the competitor's `COMMIT`, `update_pr` must still read
    /// the current `pr_labels` rows for both interleavings:
    ///   (a) competitor adds `bug` -> `added_label_ids` is empty;
    ///   (b) competitor removes `bug` -> `added_label_ids == [bug_id]`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
    async fn server_collaborator_pr_labels_diff_sees_current_state_after_write_check() {
        use sea_orm::ActiveModelTrait;
        const BARRIER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
        let f = ServerPrFixture::connect().await;
        let pr = create_pr(
            &f.db,
            &f.repo_root,
            f.repo.id,
            f.writer.id,
            "Labels PR".to_string(),
            None,
            "feature".to_string(),
            "main".to_string(),
            None,
            false,
            None,
            None,
            None,
        )
        .await
        .expect("open PR as collaborator");

        // Interleaving (a): PR starts without `bug`. Competitor locks PR row
        // and adds `bug` (uncommitted). Collaborator finishes `can_write_repo_in`
        // (opening its snapshot), barrier holds collaborator until competitor
        // commits `bug`, then collaborator sets milestone + `["bug"]`.
        let ms_a = f.new_milestone("ms-a").await;
        let tx_a = f.db.begin().await.expect("begin tx_a");
        tx_a.execute_unprepared(&format!(
            "UPDATE pull_requests SET title = 'A adds bug' WHERE id = {}",
            pr.id
        ))
        .await
        .expect("lock PR row in tx_a");
        pr_label_ops::set_labels(&tx_a, pr.id, vec![f.bug_id])
            .await
            .expect("tx_a attaches bug");

        let (hook, write_check_done, allow_proceed) = write_check_barrier();
        let (db, root, repo_id, writer_id) =
            (f.db.clone(), f.repo_root.clone(), f.repo.id, f.writer.id);
        let task_b = tokio::spawn(crate::repo::service::with_after_write_check_hook(
            hook,
            async move {
                update_pr(
                    &db,
                    &root,
                    repo_id,
                    pr.number,
                    None,
                    None,
                    None,
                    None,
                    Some(Some(ms_a)),
                    Some(vec!["bug".to_string()]),
                    writer_id,
                    None,
                )
                .await
            },
        ));

        tokio::time::timeout(BARRIER_TIMEOUT, write_check_done.notified())
            .await
            .expect("interleaving (a): collaborator must finish write check before tx_a commits");
        tx_a.commit().await.expect("commit tx_a");
        allow_proceed.notify_one();

        let outcome_b = task_b
            .await
            .expect("join interleaving (a)")
            .expect("interleaving (a) succeeds");
        assert!(
            outcome_b.added_label_ids.is_empty(),
            "interleaving (a): collaborator must see bug added by tx_a and report no new labels, got {:?}",
            outcome_b.added_label_ids
        );

        // Interleaving (b): PR currently has `bug`. Competitor locks PR row and
        // removes `bug` (uncommitted). Collaborator finishes `can_write_repo_in`
        // (opening its snapshot while `bug` is still present), barrier holds
        // collaborator until competitor commits removal, then collaborator sets
        // milestone + `["bug"]`.
        let ms_b = f.new_milestone("ms-b").await;
        let tx_a2 = f.db.begin().await.expect("begin tx_a2");
        tx_a2
            .execute_unprepared(&format!(
                "UPDATE pull_requests SET title = 'A removes bug' WHERE id = {}",
                pr.id
            ))
            .await
            .expect("lock PR row in tx_a2");
        pr_label_ops::set_labels(&tx_a2, pr.id, vec![])
            .await
            .expect("tx_a2 clears bug");

        let (hook, write_check_done, allow_proceed) = write_check_barrier();
        let (db, root, repo_id, writer_id) =
            (f.db.clone(), f.repo_root.clone(), f.repo.id, f.writer.id);
        let task_b2 = tokio::spawn(crate::repo::service::with_after_write_check_hook(
            hook,
            async move {
                update_pr(
                    &db,
                    &root,
                    repo_id,
                    pr.number,
                    None,
                    None,
                    None,
                    None,
                    Some(Some(ms_b)),
                    Some(vec!["bug".to_string()]),
                    writer_id,
                    None,
                )
                .await
            },
        ));

        tokio::time::timeout(BARRIER_TIMEOUT, write_check_done.notified())
            .await
            .expect("interleaving (b): collaborator must finish write check before tx_a2 commits");
        tx_a2.commit().await.expect("commit tx_a2");
        allow_proceed.notify_one();

        let outcome_b2 = task_b2
            .await
            .expect("join interleaving (b)")
            .expect("interleaving (b) succeeds");
        assert_eq!(
            outcome_b2.added_label_ids,
            vec![f.bug_id],
            "interleaving (b): collaborator must see bug removed by tx_a2 and report bug as newly added"
        );

        // Interleaving (c) — Review #1: collaborator with direct `write` adds a
        // label only (no title/milestone change). `can_write_repo_in` opens the
        // InnoDB REPEATABLE READ snapshot with the old title. Before
        // `lock_by_id_for_update`, the PR author commits a new title within the
        // same TIMESTAMP second so the collaborator's `UPDATE pull_requests`
        // writes identical column values. Both the returned PR and the
        // `pull_request.labeled` webhook must carry the fresh title.
        let now = Utc::now();
        let docs_id = rg_db::ops::label_ops::create(
            &f.db,
            label::ActiveModel {
                id: sea_orm::NotSet,
                repo_id: Set(f.repo.id),
                name: Set("docs".to_string()),
                color: Set("#0075ca".to_string()),
                description: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
            },
        )
        .await
        .expect("create docs label")
        .id;
        let label_hook = rg_db::entities::webhook::ActiveModel {
            id: sea_orm::NotSet,
            repo_id: Set(f.repo.id),
            scope_kind: Set("repo".to_string()),
            scope_id: Set(f.repo.id),
            url: Set("https://hooks.example.invalid/srv-pr-labeled-title".to_string()),
            content_type: Set("json".to_string()),
            secret_encrypted: Set(None),
            active: Set(true),
            events: Set("pull_request.labeled".to_string()),
            created_by_id: Set(Some(f.owner.id)),
            created_at: Set(now),
            updated_at: Set(now),
        }
        .insert(&f.db)
        .await
        .expect("insert pull_request.labeled webhook");

        let title_pr = create_pr(
            &f.db,
            &f.repo_root,
            f.repo.id,
            f.owner.id,
            "Stale PR Title Before Race".to_string(),
            None,
            "feature2".to_string(),
            "main".to_string(),
            None,
            false,
            None,
            None,
            None,
        )
        .await
        .expect("create PR for title race");
        let fresh_pr_title = "Fresh Author PR Title In Same Second";
        let mut same_second_checked = false;
        let mut last_outcome = None;
        for attempt in 0..3 {
            let subsec_ms = Utc::now().timestamp_subsec_millis();
            if subsec_ms > 300 {
                tokio::time::sleep(std::time::Duration::from_millis((1050 - subsec_ms) as u64))
                    .await;
            }
            if attempt > 0 {
                update_pr(
                    &f.db,
                    &f.repo_root,
                    f.repo.id,
                    title_pr.number,
                    Some("Stale PR Title Before Race".to_string()),
                    None,
                    None,
                    None,
                    None,
                    Some(vec![]),
                    f.owner.id,
                    None,
                )
                .await
                .expect("reset PR before retry");
            }
            let start_sec = Utc::now().timestamp();
            let (hook, write_check_done, allow_proceed) = write_check_barrier();
            let (db, root, repo_id, writer_id) =
                (f.db.clone(), f.repo_root.clone(), f.repo.id, f.writer.id);
            let labeling = tokio::spawn(crate::repo::service::with_after_write_check_hook(
                hook,
                async move {
                    update_pr(
                        &db,
                        &root,
                        repo_id,
                        title_pr.number,
                        None,
                        None,
                        None,
                        None,
                        None,
                        Some(vec!["docs".to_string()]),
                        writer_id,
                        None,
                    )
                    .await
                },
            ));
            tokio::time::timeout(BARRIER_TIMEOUT, write_check_done.notified())
                .await
                .expect("interleaving (c): collaborator must finish write check before author renames PR");
            let author_updated = update_pr(
                &f.db,
                &f.repo_root,
                f.repo.id,
                title_pr.number,
                Some(fresh_pr_title.to_string()),
                None,
                None,
                None,
                None,
                None,
                f.owner.id,
                None,
            )
            .await
            .expect("author title edit commits without repo lock");
            allow_proceed.notify_one();
            let outcome = labeling
                .await
                .expect("join interleaving (c)")
                .expect("interleaving (c) succeeds");
            last_outcome = Some(outcome);
            if author_updated.pull_request.updated_at.timestamp() == start_sec {
                same_second_checked = true;
                break;
            }
        }
        assert!(
            same_second_checked,
            "author title edit and collaborator label edit must share the same TIMESTAMP second"
        );
        let outcome_c = last_outcome.expect("outcome_c");
        assert_eq!(
            outcome_c.pull_request.title, fresh_pr_title,
            "returned PR snapshot must carry the concurrent author's title"
        );
        assert_eq!(outcome_c.added_label_ids, vec![docs_id]);

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        let delivery = loop {
            let rows = crate::webhook::service::list_deliveries(&f.db, label_hook.id)
                .await
                .expect("list pull_request.labeled deliveries");
            if let Some(found) = rows.into_iter().find(|d| {
                d.request_payload
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
                    .is_some_and(|v| v["pull_request"]["id"] == title_pr.id)
            }) {
                break found;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "expected pull_request.labeled webhook delivery for title_pr"
            );
            tokio::task::yield_now().await;
        };
        let payload: serde_json::Value =
            serde_json::from_str(delivery.request_payload.as_deref().unwrap()).unwrap();
        assert_eq!(
            payload["pull_request"]["title"], fresh_pr_title,
            "pull_request.labeled webhook must carry the fresh title committed before lock_by_id_for_update"
        );
        assert_eq!(payload["label_ids"], serde_json::json!([docs_id]));
    }

    /// card_348681d33a7d: post-commit webhooks, timeline events, and watcher
    /// notifications of `update_pr` must use the snapshot captured inside the
    /// write transaction rather than re-reading after `COMMIT`. Neither a
    /// concurrent title overwrite nor deleting the PR between `COMMIT` and
    /// event dispatch may replace or drop them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn update_pr_events_use_committed_snapshot_despite_concurrent_delete_or_edit() {
        use rg_db::entities::{notification, repo_watch, webhook};
        use sea_orm::ActiveModelTrait;

        let f = PrFixture::create().await;
        let now = Utc::now();
        let hook = webhook::ActiveModel {
            id: sea_orm::NotSet,
            repo_id: Set(f.repo.id),
            scope_kind: Set("repo".to_string()),
            scope_id: Set(f.repo.id),
            url: Set("https://hooks.example.invalid/pr-snapshot".to_string()),
            content_type: Set("json".to_string()),
            secret_encrypted: Set(None),
            active: Set(true),
            events: Set("pull_request.closed,pull_request.labeled".to_string()),
            created_by_id: Set(Some(f.owner.id)),
            created_at: Set(now),
            updated_at: Set(now),
        }
        .insert(&f.db)
        .await
        .expect("insert webhook");

        // Writer watches the repo so owner's PR transitions create notifications.
        repo_watch::ActiveModel {
            id: sea_orm::NotSet,
            user_id: Set(f.writer.id),
            repo_id: Set(f.repo.id),
            watch_state: Set("watching".to_string()),
            created_at: Set(now),
            updated_at: Set(now),
        }
        .insert(&f.db)
        .await
        .expect("watch repo");

        let wait_deliveries = |expected: usize| {
            let db = f.db.clone();
            let hook_id = hook.id;
            async move {
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
                loop {
                    let rows = crate::webhook::service::list_deliveries(&db, hook_id)
                        .await
                        .expect("list deliveries");
                    if rows.len() >= expected {
                        return rows;
                    }
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "expected {expected} webhook deliveries, got {}",
                        rows.len()
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
            }
        };

        // 1) Concurrent title overwrite immediately after COMMIT must not leak
        // into `pull_request.closed`, `pull_request.labeled`, watcher
        // notifications, or the returned `PullRequestUpdate`.
        let pr1 = create_pr(
            &f.db,
            &f.repo_root,
            f.repo.id,
            f.owner.id,
            "Initial PR 1".to_string(),
            None,
            "feature".to_string(),
            "main".to_string(),
            None,
            false,
            None,
            None,
            None,
        )
        .await
        .expect("create PR 1");

        let tracker = crate::task_tracker::TaskTracker::new();
        let db_hook = f.db.clone();
        let pr1_id = pr1.id;
        let overwrite_hook: crate::repo::service::AfterWriteCheckHook = Arc::new(move || {
            let db = db_hook.clone();
            Box::pin(async move {
                db.execute_unprepared(&format!(
                    "UPDATE pull_requests SET title = 'Foreign Overwrite' WHERE id = {pr1_id}"
                ))
                .await
                .expect("concurrent title overwrite after COMMIT");
            })
        });

        let updated1 = AFTER_UPDATE_COMMIT_HOOK
            .scope(
                overwrite_hook,
                update_pr(
                    &f.db,
                    &f.repo_root,
                    f.repo.id,
                    pr1.number,
                    Some("Committed Close Title".to_string()),
                    None,
                    Some("closed".to_string()),
                    None,
                    None,
                    Some(vec!["bug".to_string()]),
                    f.owner.id,
                    Some(&tracker),
                ),
            )
            .await
            .expect("update_pr succeeds despite concurrent title overwrite");
        tracker.close();
        tracker.wait().await;

        assert_eq!(updated1.pull_request.title, "Committed Close Title");
        assert!(updated1.closed);
        assert_eq!(updated1.added_label_ids, vec![f.bug_id]);

        let deliveries = wait_deliveries(2).await;
        let closed_payload: serde_json::Value = deliveries
            .iter()
            .find(|d| d.event == "pull_request.closed")
            .map(|d| serde_json::from_str(d.request_payload.as_deref().unwrap()).unwrap())
            .expect("pull_request.closed delivery");
        let labeled_payload: serde_json::Value = deliveries
            .iter()
            .find(|d| d.event == "pull_request.labeled")
            .map(|d| serde_json::from_str(d.request_payload.as_deref().unwrap()).unwrap())
            .expect("pull_request.labeled delivery");
        assert_eq!(
            closed_payload["pull_request"]["title"], "Committed Close Title",
            "pull_request.closed must carry the committed snapshot title, not the foreign overwrite"
        );
        assert_eq!(
            labeled_payload["pull_request"]["title"], "Committed Close Title",
            "pull_request.labeled must carry the committed snapshot title, not the foreign overwrite"
        );
        assert_eq!(labeled_payload["label_ids"], serde_json::json!([f.bug_id]));

        let watch_notifs = notification::Entity::find()
            .filter(notification::Column::UserId.eq(f.writer.id))
            .all(&f.db)
            .await
            .unwrap();
        assert!(
            watch_notifs.iter().any(|n| n
                .body
                .as_deref()
                .unwrap_or("")
                .contains("Committed Close Title")
                && !n
                    .body
                    .as_deref()
                    .unwrap_or("")
                    .contains("Foreign Overwrite")),
            "watcher notification must use committed snapshot title: {watch_notifs:?}"
        );

        // 2) Concurrent PR deletion immediately after COMMIT must neither turn
        // the committed update into 404 nor drop `pull_request.closed` /
        // `pull_request.labeled` webhooks.
        let pr2 = create_pr(
            &f.db,
            &f.repo_root,
            f.repo.id,
            f.owner.id,
            "Initial PR 2".to_string(),
            None,
            "feature2".to_string(),
            "main".to_string(),
            None,
            false,
            None,
            None,
            None,
        )
        .await
        .expect("create PR 2");

        let db_hook = f.db.clone();
        let repo_id = f.repo.id;
        let pr2_id = pr2.id;
        let delete_hook: crate::repo::service::AfterWriteCheckHook = Arc::new(move || {
            let db = db_hook.clone();
            Box::pin(async move {
                pull_request_ops::delete_with_dependents(&db, None, repo_id, pr2_id)
                    .await
                    .expect("concurrent PR deletion after COMMIT");
            })
        });

        let updated2 = AFTER_UPDATE_COMMIT_HOOK
            .scope(
                delete_hook,
                update_pr(
                    &f.db,
                    &f.repo_root,
                    f.repo.id,
                    pr2.number,
                    Some("Deleted After Commit".to_string()),
                    None,
                    Some("closed".to_string()),
                    None,
                    None,
                    Some(vec!["bug".to_string()]),
                    f.owner.id,
                    None,
                ),
            )
            .await
            .expect("update_pr must not return 404 when PR is deleted after COMMIT");
        assert_eq!(updated2.pull_request.title, "Deleted After Commit");
        assert!(updated2.closed);

        let deliveries_after_delete = wait_deliveries(4).await;
        assert!(
            deliveries_after_delete.iter().any(|d| {
                d.event == "pull_request.closed"
                    && d.request_payload
                        .as_deref()
                        .unwrap_or("")
                        .contains("Deleted After Commit")
            }),
            "pull_request.closed webhook must still be emitted after post-COMMIT delete"
        );
        assert!(
            deliveries_after_delete.iter().any(|d| {
                d.event == "pull_request.labeled"
                    && d.request_payload
                        .as_deref()
                        .unwrap_or("")
                        .contains("Deleted After Commit")
            }),
            "pull_request.labeled webhook must still be emitted after post-COMMIT delete"
        );

        // 3) Reopen + label followed by PR deletion before `follow_opened`:
        // must not fail with 404 and must emit `pull_request.labeled` with our
        // committed snapshot title.
        let pr3 = create_pr(
            &f.db,
            &f.repo_root,
            f.repo.id,
            f.owner.id,
            "Initial PR 3".to_string(),
            None,
            "feature".to_string(),
            "main".to_string(),
            None,
            false,
            None,
            None,
            None,
        )
        .await
        .expect("create PR 3");
        update_pr(
            &f.db,
            &f.repo_root,
            f.repo.id,
            pr3.number,
            None,
            None,
            Some("closed".to_string()),
            None,
            None,
            None,
            f.owner.id,
            None,
        )
        .await
        .expect("close PR 3");
        let _ = wait_deliveries(5).await;

        let db_hook = f.db.clone();
        let pr3_id = pr3.id;
        let delete_reopen_hook: crate::repo::service::AfterWriteCheckHook = Arc::new(move || {
            let db = db_hook.clone();
            Box::pin(async move {
                pull_request_ops::delete_with_dependents(&db, None, repo_id, pr3_id)
                    .await
                    .expect("delete PR 3 after reopen COMMIT");
            })
        });

        let updated3 = AFTER_UPDATE_COMMIT_HOOK
            .scope(
                delete_reopen_hook,
                update_pr(
                    &f.db,
                    &f.repo_root,
                    f.repo.id,
                    pr3.number,
                    Some("Reopened Before Delete".to_string()),
                    None,
                    Some("open".to_string()),
                    None,
                    None,
                    Some(vec!["bug".to_string()]),
                    f.owner.id,
                    None,
                ),
            )
            .await
            .expect("reopen must not fail with 404 when PR is deleted before follow_opened");
        assert!(updated3.reopened);
        assert_eq!(updated3.pull_request.title, "Reopened Before Delete");

        let deliveries_after_reopen = wait_deliveries(6).await;
        assert!(
            deliveries_after_reopen.iter().any(|d| {
                d.event == "pull_request.labeled"
                    && d.request_payload
                        .as_deref()
                        .unwrap_or("")
                        .contains("Reopened Before Delete")
            }),
            "pull_request.labeled must be emitted after reopen even if PR is deleted before follow_opened"
        );
    }

    fn push_empty_commit_to_bare(bare: &std::path::Path, branch: &str, message: &str) -> String {
        let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
        let refname = format!("refs/heads/{branch}");
        let parent = git
            .run(&["rev-parse", &refname], Some(bare))
            .expect("rev-parse parent");
        parent.ensure_success().unwrap();
        let parent = parent.stdout_str().trim().to_string();
        let tree = git
            .run(&["rev-parse", &format!("{parent}^{{tree}}")], Some(bare))
            .expect("rev-parse tree");
        tree.ensure_success().unwrap();
        let tree = tree.stdout_str().trim().to_string();
        let commit = git
            .run_with_env(
                &["commit-tree", &tree, "-p", &parent, "-m", message],
                Some(bare),
                &[
                    ("GIT_AUTHOR_NAME", "Tester"),
                    ("GIT_AUTHOR_EMAIL", "tester@example.invalid"),
                    ("GIT_COMMITTER_NAME", "Tester"),
                    ("GIT_COMMITTER_EMAIL", "tester@example.invalid"),
                ],
            )
            .expect("commit-tree");
        commit.ensure_success().unwrap();
        let sha = commit.stdout_str().trim().to_string();
        let upd = git
            .run(&["update-ref", &refname, &sha], Some(bare))
            .expect("update-ref");
        upd.ensure_success().unwrap();
        sha
    }

    fn create_child_commit_object(bare: &std::path::Path, parent: &str, message: &str) -> String {
        let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
        let tree = git
            .run(&["rev-parse", &format!("{parent}^{{tree}}")], Some(bare))
            .expect("rev-parse tree");
        tree.ensure_success().unwrap();
        let tree = tree.stdout_str().trim().to_string();
        let commit = git
            .run_with_env(
                &["commit-tree", &tree, "-p", parent, "-m", message],
                Some(bare),
                &[
                    ("GIT_AUTHOR_NAME", "Tester"),
                    ("GIT_AUTHOR_EMAIL", "tester@example.invalid"),
                    ("GIT_COMMITTER_NAME", "Tester"),
                    ("GIT_COMMITTER_EMAIL", "tester@example.invalid"),
                ],
            )
            .expect("commit-tree");
        commit.ensure_success().unwrap();
        commit.stdout_str().trim().to_string()
    }

    /// Review #2 (Medium): when a closed PR's branch moves H0 -> H1 and a
    /// delayed push hook advances the reopened PR row to H1 right after COMMIT
    /// (before `follow_opened` runs), `follow_opened` must distinguish
    /// `AlreadyAtTip { head_sha: H1 }` from `Unavailable`. `update_pr` must
    /// hand the verified H1 to `reopened` CI while preserving the reopen
    /// transaction's committed metadata and emitting no second `synchronize`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn reopen_pr_runs_ci_on_already_synced_tip_without_duplicate_synchronize() {
        use rg_db::entities::webhook;
        use sea_orm::ActiveModelTrait;

        let f = PrFixture::create().await;
        let bare = f
            .repo_root
            .join(format!("{}/{}.git", f.owner.username, f.repo.name));
        let now = Utc::now();
        let sync_hook = webhook::ActiveModel {
            id: sea_orm::NotSet,
            repo_id: Set(f.repo.id),
            scope_kind: Set("repo".to_string()),
            scope_id: Set(f.repo.id),
            url: Set("https://hooks.example.invalid/pr-reopen-already-synced".to_string()),
            content_type: Set("json".to_string()),
            secret_encrypted: Set(None),
            active: Set(true),
            events: Set("pull_request.synchronize".to_string()),
            created_by_id: Set(Some(f.owner.id)),
            created_at: Set(now),
            updated_at: Set(now),
        }
        .insert(&f.db)
        .await
        .expect("insert synchronize webhook");

        let pr = create_pr(
            &f.db,
            &f.repo_root,
            f.repo.id,
            f.owner.id,
            "Initial PR".to_string(),
            None,
            "feature".to_string(),
            "main".to_string(),
            None,
            false,
            None,
            None,
            None,
        )
        .await
        .expect("create PR at H0");
        let h0 = pr.head_sha.clone().expect("initial head_sha H0");

        update_pr(
            &f.db,
            &f.repo_root,
            f.repo.id,
            pr.number,
            None,
            None,
            Some("closed".to_string()),
            None,
            None,
            None,
            f.owner.id,
            None,
        )
        .await
        .expect("close PR");

        // While PR is closed, the head branch advances H0 -> H1.
        let h1 = push_empty_commit_to_bare(&bare, "feature", "advance while closed to H1");
        assert_ne!(h0, h1);

        // Immediately after reopen COMMIT and before `follow_opened`, simulate
        // the delayed push hook advancing the PR row to H1 (and another caller
        // concurrently editing the title).
        let db_hook = f.db.clone();
        let root_hook = f.repo_root.clone();
        let pr_id = pr.id;
        let h0_hook = h0.clone();
        let h1_hook = h1.clone();
        let delayed_push_hook: crate::repo::service::AfterWriteCheckHook = Arc::new(move || {
            let db = db_hook.clone();
            let root = root_hook.clone();
            let h0 = h0_hook.clone();
            let h1 = h1_hook.clone();
            Box::pin(async move {
                let open_pr = pull_request_ops::find_by_id(&db, pr_id)
                    .await
                    .expect("read reopened PR")
                    .expect("reopened PR exists");
                crate::pull_request::held_commits::follow_with(&db, &root, &open_pr, &h1)
                    .await
                    .expect("hold H1 ref");
                assert!(
                    pull_request_ops::compare_and_swap_open_head_sha(
                        &db,
                        pr_id,
                        Some(&h0),
                        Some(&h1),
                    )
                    .await
                    .expect("delayed push CAS H0->H1")
                    .is_some(),
                    "delayed push hook must advance PR row to H1"
                );
                db.execute_unprepared(&format!(
                    "UPDATE pull_requests SET title = 'Foreign Title After Reopen' WHERE id = {pr_id}"
                ))
                .await
                .expect("concurrent title change after COMMIT");
            })
        });

        let updated = AFTER_UPDATE_COMMIT_HOOK
            .scope(
                delayed_push_hook,
                update_pr(
                    &f.db,
                    &f.repo_root,
                    f.repo.id,
                    pr.number,
                    Some("Reopened Snapshot Title".to_string()),
                    None,
                    Some("open".to_string()),
                    None,
                    None,
                    None,
                    f.owner.id,
                    None,
                ),
            )
            .await
            .expect("reopen succeeds");

        assert!(updated.reopened);
        assert_eq!(
            updated.pull_request.head_sha.as_deref(),
            Some(h1.as_str()),
            "reopen must adopt the verified tip H1 for CI when already synced"
        );
        assert_eq!(
            updated.pull_request.title, "Reopened Snapshot Title",
            "reopen must keep metadata from its own committed transaction"
        );

        // No duplicate `pull_request.synchronize` webhook may be emitted by `update_pr`.
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        let deliveries = crate::webhook::service::list_deliveries(&f.db, sync_hook.id)
            .await
            .expect("list synchronize deliveries");
        assert!(
            deliveries.is_empty(),
            "update_pr must not emit a second synchronize webhook when already at H1, got {deliveries:?}"
        );

        // Real CI trigger boundary: a workflow with `types: [reopened]` that
        // only exists on H1 must be discovered, triggered at H1, and survive
        // `reconcile_published_pull_request_pipeline`.
        struct ReopenedOnlyOnH1Ci {
            expected_h1: String,
            triggered: std::sync::Mutex<Vec<(String, Option<String>)>>,
        }
        impl crate::ci::CiTrigger for ReopenedOnlyOnH1Ci {
            fn has_ci_config(&self, _repo_path: &std::path::Path, commit_sha: &str) -> bool {
                commit_sha == self.expected_h1
            }
            fn has_workflow_for_event(&self, query: crate::ci::WorkflowEventQuery<'_>) -> bool {
                query.commit_sha == self.expected_h1
                    && query.event == crate::pull_request::ci::PULL_REQUEST_EVENT
                    && query.event_action == Some(crate::pull_request::ci::PR_ACTION_REOPENED)
            }
            fn trigger_pipeline<'a>(
                &'a self,
                params: crate::ci::TriggerPipelineParams<'a>,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<i64>> + Send + 'a>>
            {
                self.triggered.lock().unwrap().push((
                    params.commit_sha.to_string(),
                    params.event_action.map(str::to_string),
                ));
                Box::pin(async move {
                    let row = rg_db::ops::pipeline_ops::create_pipeline(
                        params.db,
                        params.repo_id,
                        params.commit_sha,
                        params.ref_name,
                        params.trigger_type,
                        params.triggered_by,
                    )
                    .await?;
                    Ok(row.id)
                })
            }
            fn resume_pipeline<'a>(
                &'a self,
                _params: crate::ci::ResumePipelineParams<'a>,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + 'a>>
            {
                unreachable!("never resumes")
            }
        }

        let ci_engine = ReopenedOnlyOnH1Ci {
            expected_h1: h1.clone(),
            triggered: std::sync::Mutex::new(Vec::new()),
        };
        let pipeline_ci = crate::pull_request::ci::PipelineCi {
            trigger: &ci_engine,
            write_pool: Some(&f.db),
            notifier: None,
            docker_enabled: false,
            external_runners: false,
            allow_host_runner: false,
            jwt_secret: None,
            encryption_key: None,
            external_url: None,
            storage_limits: Default::default(),
        };
        let pipeline_id = crate::pull_request::ci::trigger_pull_request_ci_for_action(
            &f.db,
            &f.repo_root,
            &updated.pull_request,
            Some(crate::pull_request::ci::PR_ACTION_REOPENED),
            Some(f.owner.id),
            &pipeline_ci,
            None,
        )
        .await
        .expect("trigger reopened CI")
        .expect("reopened workflow on H1 must start and survive reconciliation");

        assert_eq!(
            *ci_engine.triggered.lock().unwrap(),
            vec![(
                h1.clone(),
                Some(crate::pull_request::ci::PR_ACTION_REOPENED.to_string())
            )]
        );
        let pipeline = rg_db::ops::pipeline_ops::get_pipeline(&f.db, pipeline_id)
            .await
            .expect("load pipeline")
            .expect("pipeline exists");
        assert_eq!(pipeline.commit_sha, h1);
        assert_ne!(
            pipeline.status, "canceled",
            "reconcile_published_pull_request_pipeline must keep the H1 run active"
        );
    }

    /// Review #3 (Medium): after `follow_opened` commits H0 -> H1, a
    /// concurrent push to H2 or PR deletion before `follow_opened` returns
    /// must NOT hijack or drop the `pull_request.synchronize` event for H1.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn reopen_pr_synchronize_uses_committed_head_move_without_post_commit_read() {
        use rg_db::entities::webhook;
        use sea_orm::ActiveModelTrait;

        let f = PrFixture::create().await;
        let bare = f
            .repo_root
            .join(format!("{}/{}.git", f.owner.username, f.repo.name));
        let now = Utc::now();
        let sync_hook = webhook::ActiveModel {
            id: sea_orm::NotSet,
            repo_id: Set(f.repo.id),
            scope_kind: Set("repo".to_string()),
            scope_id: Set(f.repo.id),
            url: Set("https://hooks.example.invalid/pr-reopen-sync-committed".to_string()),
            content_type: Set("json".to_string()),
            secret_encrypted: Set(None),
            active: Set(true),
            events: Set("pull_request.synchronize".to_string()),
            created_by_id: Set(Some(f.owner.id)),
            created_at: Set(now),
            updated_at: Set(now),
        }
        .insert(&f.db)
        .await
        .expect("insert synchronize webhook");

        let wait_deliveries = |expected: usize| {
            let db = f.db.clone();
            let hook_id = sync_hook.id;
            async move {
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
                loop {
                    let rows = crate::webhook::service::list_deliveries(&db, hook_id)
                        .await
                        .expect("list deliveries");
                    if rows.len() >= expected {
                        return rows;
                    }
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "expected {expected} synchronize webhook deliveries, got {}",
                        rows.len()
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
            }
        };

        // (a) Concurrent push commits H2 (and edits title) in the pause between
        // `move_head` committing H0 -> H1 and `follow_opened` returning.
        let pr1 = create_pr(
            &f.db,
            &f.repo_root,
            f.repo.id,
            f.owner.id,
            "PR 1 at H0".to_string(),
            None,
            "feature".to_string(),
            "main".to_string(),
            None,
            false,
            None,
            None,
            None,
        )
        .await
        .expect("create PR 1");
        update_pr(
            &f.db,
            &f.repo_root,
            f.repo.id,
            pr1.number,
            None,
            None,
            Some("closed".to_string()),
            None,
            None,
            None,
            f.owner.id,
            None,
        )
        .await
        .expect("close PR 1");

        let h1 = push_empty_commit_to_bare(&bare, "feature", "H1 while closed");
        let h2 = create_child_commit_object(&bare, &h1, "H2 concurrent push");

        let db_hook = f.db.clone();
        let bare_hook = bare.clone();
        let pr1_id = pr1.id;
        let h1_hook = h1.clone();
        let h2_hook = h2.clone();
        let push_h2_hook: crate::repo::service::AfterWriteCheckHook = Arc::new(move || {
            let db = db_hook.clone();
            let bare = bare_hook.clone();
            let h1 = h1_hook.clone();
            let h2 = h2_hook.clone();
            Box::pin(async move {
                let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
                git.run(&["update-ref", "refs/heads/feature", &h2], Some(&bare))
                    .expect("advance branch to H2")
                    .ensure_success()
                    .unwrap();
                assert!(
                    pull_request_ops::compare_and_swap_open_head_sha(
                        &db,
                        pr1_id,
                        Some(&h1),
                        Some(&h2),
                    )
                    .await
                    .expect("concurrent CAS H1->H2")
                    .is_some(),
                    "concurrent push must advance PR 1 from H1 to H2"
                );
                db.execute_unprepared(&format!(
                    "UPDATE pull_requests SET title = 'Foreign Title At H2' WHERE id = {pr1_id}"
                ))
                .await
                .expect("concurrent title edit at H2");
            })
        });

        let updated1 = crate::pull_request::held_commits::with_after_follow_opened_move_hook(
            push_h2_hook,
            update_pr(
                &f.db,
                &f.repo_root,
                f.repo.id,
                pr1.number,
                Some("Reopen To H1".to_string()),
                None,
                Some("open".to_string()),
                None,
                None,
                None,
                f.owner.id,
                None,
            ),
        )
        .await
        .expect("reopen PR 1 succeeds");
        assert_eq!(
            updated1.pull_request.head_sha.as_deref(),
            Some(h1.as_str()),
            "reopen must report H1 that it committed, not H2 from a later post-COMMIT read"
        );
        assert_eq!(updated1.pull_request.title, "Reopen To H1");

        let deliveries1 = wait_deliveries(1).await;
        let payload1: serde_json::Value =
            serde_json::from_str(deliveries1[0].request_payload.as_deref().unwrap()).unwrap();
        assert_eq!(
            payload1["head_sha"], h1,
            "synchronize webhook must announce H1 committed by follow_opened, not H2"
        );
        assert_eq!(payload1["pull_request"]["id"], pr1.id);

        // (b) Concurrent PR deletion in the pause between `move_head`
        // committing H0 -> H1 and `follow_opened` returning must NOT lose the
        // `pull_request.synchronize` webhook for H1.
        let pr2 = create_pr(
            &f.db,
            &f.repo_root,
            f.repo.id,
            f.owner.id,
            "PR 2 at H0".to_string(),
            None,
            "feature2".to_string(),
            "main".to_string(),
            None,
            false,
            None,
            None,
            None,
        )
        .await
        .expect("create PR 2");
        update_pr(
            &f.db,
            &f.repo_root,
            f.repo.id,
            pr2.number,
            None,
            None,
            Some("closed".to_string()),
            None,
            None,
            None,
            f.owner.id,
            None,
        )
        .await
        .expect("close PR 2");

        let h1_2 = push_empty_commit_to_bare(&bare, "feature2", "H1 on feature2 while closed");
        let db_hook = f.db.clone();
        let repo_id = f.repo.id;
        let pr2_id = pr2.id;
        let delete_after_move_hook: crate::repo::service::AfterWriteCheckHook =
            Arc::new(move || {
                let db = db_hook.clone();
                Box::pin(async move {
                    pull_request_ops::delete_with_dependents(&db, None, repo_id, pr2_id)
                        .await
                        .expect("concurrent delete after H1 move");
                })
            });

        let updated2 = crate::pull_request::held_commits::with_after_follow_opened_move_hook(
            delete_after_move_hook,
            update_pr(
                &f.db,
                &f.repo_root,
                f.repo.id,
                pr2.number,
                Some("Reopen Then Delete".to_string()),
                None,
                Some("open".to_string()),
                None,
                None,
                None,
                f.owner.id,
                None,
            ),
        )
        .await
        .expect("reopen PR 2 must succeed despite deletion after H1 move");
        assert_eq!(
            updated2.pull_request.head_sha.as_deref(),
            Some(h1_2.as_str())
        );
        assert_eq!(updated2.pull_request.title, "Reopen Then Delete");

        let deliveries2 = wait_deliveries(2).await;
        let sync2 = deliveries2
            .iter()
            .filter_map(|d| serde_json::from_str::<serde_json::Value>(d.request_payload.as_deref()?).ok())
            .find(|v| v["pull_request"]["id"] == pr2.id)
            .expect("synchronize webhook for PR 2 must not be dropped when PR is deleted after H1 commit");
        assert_eq!(sync2["head_sha"], h1_2);
    }
}
