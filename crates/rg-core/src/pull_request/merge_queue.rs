//! Repository-scoped FIFO merge queue.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use chrono::{Duration, Utc};
use sea_orm::{DatabaseConnection, EntityTrait, Set, TransactionTrait};

use rg_db::entities::{merge_queue_entry, pipeline, pull_request, repository};
use rg_db::ops::{merge_queue_ops, pull_request_ops, repo_ops};

use super::ci::PipelineCi;
use super::service::{self, MergeStrategy};
use crate::operation_lock::{self, Subject};
use crate::repo::service::{keep_storage_for_upload, keep_storage_in_place, StorageInPlace};

#[derive(Debug, serde::Serialize)]
pub struct MergeQueueProcessResult {
    pub merged: Vec<i64>,
    pub failed: Vec<i64>,
    pub waiting_reason: Option<String>,
    /// The base-branch moves this run produced, one per merge, for the caller's
    /// post-push hooks — see [`super::service::MergeResult::base_ref_update`].
    /// `#[serde(skip)]`: this is plumbing, not part of the queue's API payload.
    #[serde(skip)]
    pub merged_ref_updates: Vec<service::MergedRef>,
}

/// A merge-queue pass and, when it stopped part-way, the failure that stopped
/// it.
///
/// A pass merges the queue head over and over, and each merge is finished
/// before the next one starts: the entry is `merged` in the database and the
/// merge commit is already the tip of the base branch. The post-push hooks for
/// those moves — a pipeline on the merge commit, the `push` webhook, the watch
/// notifications — are the caller's to run, and it runs them from
/// [`MergeQueueProcessResult::merged_ref_updates`].
///
/// So a pass that answered a bare `Err` on its third entry threw away the two
/// merges it had already made: the branch moved for real and nothing was ever
/// told, while the caller answered `5xx` about a pull request further down the
/// queue (card_94dbd5fd4bce). The failure and the work are two separate facts,
/// and this carries both.
#[derive(Debug)]
pub struct MergeQueueRun<T> {
    /// What the pass did before it stopped — complete when `error` is `None`,
    /// and everything up to the failure when it is not.
    pub done: T,
    /// Why the pass stopped early, if it did.
    pub error: Option<anyhow::Error>,
}

/// Put `pr`, as the request found it, into the merge queue. `seen_head` is the
/// commit `actor_id` looked at ([`service::check_same_head`]).
pub async fn enqueue(
    db: &DatabaseConnection,
    repository: &repository::Model,
    pr: &pull_request::Model,
    actor_id: i64,
    strategy: MergeStrategy,
    seen_head: Option<&str>,
) -> Result<merge_queue_entry::Model> {
    let handoff = rg_db::contention::retry_transaction(
        "handoff PR from auto-merge to merge queue",
        || async {
            let transaction = db
                .begin()
                .await
                .context("db: begin auto-merge to merge-queue handoff")?;
            // The entry names the repository. Taken after the pull request, it would
            // meet the deletion of that pull request coming the other way.
            rg_db::ops::administration_ops::lock_repository(&transaction, repository.id).await?;
            let current = pull_request_ops::lock_by_id_for_update(&transaction, pr.id)
                .await?
                .ok_or_else(|| crate::error::not_found("pull request"))?;

            // These checks use the locked row rather than the caller's snapshot:
            // a close/draft transition that won the lock must be the state this
            // request reports. SQLite's read-to-write upgrade can lose to a
            // concurrent handoff; the retry loop then re-reads a fresh snapshot.
            if current.repo_id != repository.id {
                return Err(crate::error::not_found("pull request"));
            }
            if current.was_merged() {
                return Err(crate::error::conflict(
                    "this pull request was merged already",
                ));
            }
            if current.state != "open" {
                return Err(crate::error::conflict(format!(
                    "only an open pull request can enter the merge queue (current: {})",
                    current.state
                )));
            }
            if current.is_draft {
                return Err(crate::error::conflict(
                    "a draft pull request cannot enter the merge queue",
                ));
            }
            service::check_same_head(&current, pr, seen_head)?;

            let auto_merge_disabled =
                pull_request_ops::disable_auto_merge_for_queue(&transaction, current.id).await?;
            let entry = match merge_queue_ops::enqueue(
                &transaction,
                repository.id,
                current.id,
                actor_id,
                strategy.as_str(),
            )
            .await?
            {
                Some(entry) => entry,
                None => {
                    // A trigger-backed SQLite test models the parent cascade
                    // that a server database can commit on another connection.
                    // Here that cascade belongs to our transaction, so preserve
                    // it explicitly. If only the repository disappeared, first
                    // restore the still-live PR's original auto-merge owner.
                    let repository_exists = repository::Entity::find_by_id(repository.id)
                        .one(&transaction)
                        .await
                        .context("db: resolve repository after vanished queue handoff")?
                        .is_some();
                    let pull_request_exists =
                        pull_request_ops::lock_by_id_for_update(&transaction, current.id)
                            .await?
                            .is_some();
                    if !repository_exists {
                        if auto_merge_disabled && pull_request_exists {
                            let mut restore: pull_request::ActiveModel = current.clone().into();
                            restore.auto_merge_enabled = Set(current.auto_merge_enabled);
                            restore.auto_merge_strategy = Set(current.auto_merge_strategy.clone());
                            restore.auto_merge_enabled_by_id =
                                Set(current.auto_merge_enabled_by_id);
                            restore.auto_merge_enabled_at = Set(current.auto_merge_enabled_at);
                            restore.updated_at = Set(current.updated_at);
                            pull_request_ops::update_in_transaction(&transaction, restore)
                                .await
                                .context("db: restore auto-merge after repository cascade")?;
                        }
                        transaction
                            .commit()
                            .await
                            .context("db: commit repository cascade during queue handoff")?;
                        return Err(crate::error::not_found("repository"));
                    }
                    if !pull_request_exists {
                        transaction
                            .commit()
                            .await
                            .context("db: commit PR cascade during queue handoff")?;
                        return Err(crate::error::not_found("pull request"));
                    }
                    anyhow::bail!(
                        "db: merge-queue entry vanished inside ownership handoff for PR {}",
                        current.id
                    );
                }
            };

            transaction
                .commit()
                .await
                .context("db: commit auto-merge to merge-queue handoff")?;
            Ok((entry, auto_merge_disabled))
        },
    )
    .await;
    let (entry, auto_merge_disabled) = match handoff {
        Ok(done) => done,
        Err(error) => {
            // Server databases can surface a parent cascade as an FK or
            // serialization failure. The transaction has rolled back here, so
            // classify against committed parent state without losing the cause.
            if repo_ops::find_by_id(db, repository.id).await?.is_none() {
                return Err(crate::error::not_found("repository"));
            }
            if pull_request_ops::find_by_id(db, pr.id).await?.is_none() {
                return Err(crate::error::not_found("pull request"));
            }
            return Err(error);
        }
    };

    // Timeline rows describe the committed ownership handoff. They deliberately
    // stay outside its transaction and remain best-effort observability.
    if auto_merge_disabled {
        if let Err(error) = rg_db::ops::pr_event_ops::record(
            db,
            entry.repo_id,
            entry.pr_id,
            Some(actor_id),
            "auto_merge_disabled",
            None,
            serde_json::json!({"reason": "merge_queue_enqueued"}),
        )
        .await
        {
            tracing::error!(
                repo_id = entry.repo_id,
                pr_id = entry.pr_id,
                actor_id,
                error = %format!("{error:#}"),
                "auto-merge was disabled for merge-queue ownership, but its timeline event could not be recorded"
            );
        }
    }
    if let Err(error) = rg_db::ops::pr_event_ops::record(
        db,
        entry.repo_id,
        entry.pr_id,
        Some(actor_id),
        "merge_queue_enqueued",
        None,
        serde_json::json!({"entry_id": entry.id, "strategy": entry.strategy}),
    )
    .await
    {
        tracing::error!(
            repo_id = entry.repo_id,
            pr_id = entry.pr_id,
            entry_id = entry.id,
            actor_id,
            error = %format!("{error:#}"),
            "pull request is in the merge queue, but its timeline event could not be recorded"
        );
    }
    Ok(entry)
}

/// What a cancellation request found when it got there.
///
/// `merge_queue_ops::cancel` only moves an entry that is still `queued` — by
/// design, since a worker that already claimed the entry is mid-merge and
/// nothing here can call that back. But its `bool` collapsed two very different
/// refusals into one: "there is nothing of yours in this queue" and "there is,
/// and it is being merged right now". The caller answered `404 pull request is
/// not queued` to both, which tells the second caller the opposite of the truth
/// — its PR is in the queue, further along than it thought.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelOutcome {
    /// The entry was `queued` and is now `canceled`.
    Canceled,
    /// No entry for this PR, or one that has already finished — nothing to
    /// cancel, and nothing the caller can do about it.
    NotQueued,
    /// The entry exists but a worker holds it: the merge is under way and the
    /// window for cancelling it has closed. A later state change (the merge
    /// finishing or failing) is what unblocks the caller, so this is a conflict,
    /// not a missing resource.
    AlreadyMerging,
}

pub async fn cancel(
    db: &DatabaseConnection,
    repo_root: &Path,
    pr: &pull_request::Model,
    actor_id: i64,
) -> Result<CancelOutcome> {
    if let Some(canceled_entry) = merge_queue_ops::cancel(db, pr.id).await? {
        after_cancel(
            db,
            repo_root,
            pr,
            &canceled_entry,
            Some(actor_id),
            serde_json::json!({}),
        )
        .await;
        return Ok(CancelOutcome::Canceled);
    }

    // The conditional write refused. Reading the row afterwards is what tells
    // the two refusals apart — and both readings are honest whichever way the
    // race went: an entry claimed a moment ago really is being merged, and an
    // entry that finished a moment ago really is no longer cancellable.
    let outcome = match merge_queue_ops::find_by_pr(db, pr.id).await? {
        Some(entry) if entry.status == "running" => CancelOutcome::AlreadyMerging,
        _ => CancelOutcome::NotQueued,
    };
    Ok(outcome)
}

/// What follows once `entry` of `pr` has been moved to `canceled`: by a person, or
/// together with a head that was moved by someone the enqueue does not cover, an
/// agent run (ADR-0001 D4, card_07ec0cf0c06a) or a pusher without write access to
/// the base (card_103cc54294b1); see [`super::UnconsentedHeadMove`].
///
/// Enqueuing was a person's consent to merge the head they saw; that next push is
/// a version nobody consented to, so the entry goes and the person enqueues again
/// if they mean it. An entry a worker has already claimed merges the group it
/// built from the earlier head, or comes here from [`give_back`].
///
/// The conditional write has committed: this entry is `canceled` and no retry can
/// reach it again — a second `DELETE` reads the row as finished and answers
/// `NotQueued`, and `finish_entry` filters on `queued`/`running`. So this is the
/// only chance the compensations get, and the timeline write must not be able to
/// stand in front of them. Failing here used to leave the merge-group pipeline
/// handing jobs to real runners for a group nobody will merge, and
/// `refs/merge-queue/<id>` on disk forever (card_a0332b45eccd made the same call
/// for `finish_entry`).
pub(super) async fn after_cancel(
    db: &DatabaseConnection,
    repo_root: &Path,
    pr: &pull_request::Model,
    entry: &merge_queue_entry::Model,
    actor_id: Option<i64>,
    details: serde_json::Value,
) {
    if let Err(error) = rg_db::ops::pr_event_ops::record(
        db,
        pr.repo_id,
        pr.id,
        actor_id,
        "merge_queue_canceled",
        None,
        details,
    )
    .await
    {
        tracing::error!(
            entry_id = entry.id,
            pr_id = pr.id,
            repo_id = pr.repo_id,
            actor_id = ?actor_id,
            error = %format!("{error:#}"),
            "the queue entry was canceled, but its merge_queue_canceled timeline event could not be recorded"
        );
    }
    // The entry is the exact attempt read in the writer transaction of the status
    // change. A concurrent re-enqueue can therefore clear its row only after we
    // have retained the old pipeline and ref identity for cleanup.
    release_merge_group_pipeline(db, entry, "the queue entry was canceled").await;
    cleanup_merge_group_ref(db, repo_root, entry, None).await;
}

/// What follows once a pull request was deleted while it waited in the queue as
/// `entry`, which went with it: the pipeline and the ref of its merge group go too.
pub(crate) async fn after_deletion(
    db: &DatabaseConnection,
    repo_root: &Path,
    entry: &merge_queue_entry::Model,
) {
    release_merge_group_pipeline(db, entry, "the pull request was deleted").await;
    cleanup_merge_group_ref(db, repo_root, entry, None).await;
}

/// Put `entry` back whose merge did not take place and may be tried again.
/// `false` if it does not wait any more: `pr` got a head meanwhile that nobody
/// agreed to merge, or somebody else has settled the entry. `cut_short` is that
/// of [`merge_queue_ops::release`].
async fn give_back(
    db: &DatabaseConnection,
    repo_root: &Path,
    pr: &pull_request::Model,
    entry: &merge_queue_entry::Model,
    cut_short: bool,
) -> Result<bool> {
    let released = merge_queue_ops::release(db, entry.id, entry.attempt_number, cut_short);
    let canceled = match released.await? {
        merge_queue_ops::Released::Queued => return Ok(true),
        merge_queue_ops::Released::NotHeld => return Ok(false),
        merge_queue_ops::Released::Canceled(canceled) => canceled,
    };
    let details = canceled
        .failure_reason
        .as_deref()
        .and_then(|reason| serde_json::from_str(reason).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    after_cancel(db, repo_root, pr, &canceled, None, details).await;
    Ok(false)
}

async fn finish_entry(
    db: &DatabaseConnection,
    repo_root: &Path,
    entry: &merge_queue_entry::Model,
    status: &str,
    failure_reason: Option<String>,
) -> Result<bool> {
    // The pipeline goes first, and an error of that is the caller's. The next
    // pass comes back to an entry that is still in the queue, and to nothing
    // else: a pipeline left behind would wait for its approval for good. Not so
    // for a merge that took place, whose ref moves an error here would lose.
    if let Some(pipeline_id) = entry.merge_group_pipeline_id.filter(|_| status != "merged") {
        if !queue_attempt_is_current(db, entry).await? {
            return Ok(false);
        }
        rg_db::ops::pipeline_ops::cancel_pipeline_chain(db, pipeline_id).await?;
    }
    if !merge_queue_ops::finish(
        db,
        entry.id,
        entry.attempt_number,
        status,
        failure_reason.clone(),
    )
    .await?
    {
        return Ok(false);
    }
    after_finish(db, repo_root, entry, status, failure_reason).await;
    Ok(true)
}

/// What follows once `entry` has been moved to its terminal `status`.
async fn after_finish(
    db: &DatabaseConnection,
    repo_root: &Path,
    entry: &merge_queue_entry::Model,
    status: &str,
    failure_reason: Option<String>,
) {
    // For the paths that end the entry without `finish_entry`, or as merged. In
    // every other the pipeline is over by now, and this changes nothing.
    release_merge_group_pipeline(db, entry, &format!("the queue entry finished as {status}")).await;
    // The conditional write above already moved the entry to its terminal
    // status, and nothing below can take that back. So the timeline write is
    // bookkeeping *about* a settlement that has happened: reporting its failure
    // as this function's `Err` would tell the caller the entry was never
    // settled, and the queue pass would drop what it did with that entry —
    // including, on the merged path, the base branch's ref move, which is the
    // only channel the post-push hooks have (card_a0332b45eccd). The missing
    // row costs the timeline a line; it must not cost the branch its hooks.
    if let Err(error) = rg_db::ops::pr_event_ops::record(
        db,
        entry.repo_id,
        entry.pr_id,
        None,
        &format!("merge_queue_{status}"),
        failure_reason,
        serde_json::json!({"entry_id": entry.id, "strategy": entry.strategy}),
    )
    .await
    {
        tracing::error!(
            entry_id = entry.id,
            pr_id = entry.pr_id,
            repo_id = entry.repo_id,
            status,
            error = %format!("{error:#}"),
            "the queue entry finished, but its merge_queue_{status} timeline event could not be recorded"
        );
    }
    cleanup_merge_group_ref(db, repo_root, entry, None).await;
}

/// Where the commit of a merge group is kept, by the id of its queue entry.
pub(super) const GROUP_REF_PREFIX: &str = "refs/merge-queue/";

/// Opening of every log line the cleanup below emits, so an operator can grep
/// one phrase for the whole family instead of four different wordings.
const STALE_REF: &str = "merge-group ref left behind";

/// Cancel the merge-group pipeline an entry has stopped waiting for.
///
/// A merge-group pipeline exists to answer one question — "does this PR merge
/// cleanly into this base?" — for one group commit. Three things end that
/// question without ending the pipeline: the entry is cancelled, the entry
/// finishes for a reason that is not CI (a merge conflict, a lost worker lease,
/// a closed PR), and the group commit is rebuilt because the PR's head moved.
/// Left running, its jobs are handed to real runners and burn real minutes on a
/// group nobody will merge — and for a repository that declares `concurrency:`
/// without `cancel_in_progress`, the stale run makes every later queue pass fail
/// outright, because the group ref is stable and still has an active pipeline on
/// it (card_13d8ebde295b).
///
/// Best-effort, like the ref cleanup beside it: the state change the caller was
/// told about is already committed, and a pipeline that will not cancel must not
/// unwind it. Best-effort is not silent — a failure leaves a live pipeline, and
/// nothing else in the system will come back for it.
///
/// `cancel_pipeline_chain` is itself a no-op on a pipeline that already reached
/// a terminal status, so the common paths (the queue merged, or CI failed and
/// that is why the entry finished) cost one read and change nothing.
async fn release_merge_group_pipeline(
    db: &DatabaseConnection,
    entry: &merge_queue_entry::Model,
    reason: &str,
) {
    let Some(pipeline_id) = entry.merge_group_pipeline_id else {
        return;
    };
    cancel_merge_group_pipeline(db, entry.id, entry.pr_id, pipeline_id, reason).await;
}

async fn cancel_merge_group_pipeline(
    db: &DatabaseConnection,
    entry_id: i64,
    pr_id: i64,
    pipeline_id: i64,
    reason: &str,
) {
    match rg_db::ops::pipeline_ops::cancel_pipeline_chain(db, pipeline_id).await {
        Ok(true) => tracing::info!(
            entry_id,
            pr_id,
            pipeline_id,
            reason,
            "canceled the merge-group pipeline its queue entry no longer waits for"
        ),
        Ok(false) => {}
        Err(error) => tracing::warn!(
            entry_id,
            pr_id,
            pipeline_id,
            reason,
            error = %format!("{error:#}"),
            "merge-group pipeline left running: its queue entry no longer waits for it and nothing else will"
        ),
    }
}

/// Delete the merge-group ref the entry created, best-effort.
///
/// Best-effort is the right contract: `cancel` and `finish_entry` have already
/// committed the state change the caller was told about, and a ref that will not
/// go away must not unwind it. Best-effort is *not* the same as silent, though —
/// every failure below leaves a live `refs/merge-queue/{entry.id}` on disk, and
/// with nothing logged that accumulation is indistinguishable from a clean run
/// (card_75646d7b017b). Each failure therefore names the entry, the PR, the
/// repository and the full cause chain.
///
/// The repository is where it is now, and stays there meanwhile. A rename under
/// way is waited for: nobody comes back for the ref.
async fn cleanup_merge_group_ref(
    db: &DatabaseConnection,
    repo_root: &Path,
    entry: &merge_queue_entry::Model,
    expected_sha: Option<&str>,
) {
    match keep_storage_for_upload(db, repo_root, entry.repo_id).await {
        Ok(place) => {
            let deletion = delete_merge_group_ref(db, repo_root, &place, entry, expected_sha);
            place.lock.scope(deletion).await;
        }
        Err(error) => tracing::warn!(
            entry_id = entry.id,
            pr_id = entry.pr_id,
            repo_id = entry.repo_id,
            error = %format!("{error:#}"),
            "{STALE_REF}: its repository could not be kept in place"
        ),
    }
}

/// [`cleanup_merge_group_ref`], in the scope of the lock that `place` holds.
async fn delete_merge_group_ref(
    db: &DatabaseConnection,
    repo_root: &Path,
    place: &StorageInPlace,
    entry: &merge_queue_entry::Model,
    expected_sha: Option<&str>,
) {
    // No gate on `merge_group_sha`. That field used to mean "a merge-group ref
    // exists", because `update-ref` and `set_merge_group` were written next to
    // each other. `ensure_merge_group_ci` now creates the ref and then returns
    // `Ready` for a repository with no CI config — several statements before
    // `set_merge_group` — so the field stopped meaning that and the gate stopped
    // matching reality: the ref was written on every queue pass and deleted on
    // none, one per queue entry, forever (card_884d819fc51b). The partial-write
    // path of card_55282a865b8e lands in the same gap, with the ref created and
    // the row not owning it.
    //
    // The ref itself remains the source of truth. Cleanup observes its commit
    // and deletes with Git's old-value guard, so a missing ref is a no-op and a
    // recycled entry's newer attempt is never removed by stale cleanup.
    let repo_path = path_of(repo_root, place);
    let group_ref = format!("{GROUP_REF_PREFIX}{}", entry.id);
    let git = match rg_git::cli_gateway::global_gateway().as_ref() {
        Ok(git) => git,
        Err(error) => {
            tracing::warn!(
                entry_id = entry.id,
                pr_id = entry.pr_id,
                repo_id = entry.repo_id,
                repo = %place.name,
                git_ref = %group_ref,
                error = %format!("{error:#}"),
                "{STALE_REF}: the git gateway is unavailable"
            );
            return;
        }
    };
    // A recycled queue row keeps its primary key, and therefore its ref name.
    // Delete by the old commit id so cleanup for attempt N cannot remove the
    // ref that attempt N+1 has already published. When the row never recorded a
    // SHA (the partial-publication path), observe the ref first and then verify
    // that the database still describes this attempt before using that SHA as
    // the compare-and-delete token.
    let expected_sha = match expected_sha.or(entry.merge_group_sha.as_deref()) {
        Some(expected_sha) => expected_sha.to_string(),
        None => {
            let repo_path_for_read = repo_path.clone();
            let group_ref_for_read = group_ref.clone();
            let observed = match crate::blocking::run_blocking_git(
                "resolving a merge-group ref for cleanup",
                move || {
                    git.run(
                        &["rev-parse", "--verify", "--quiet", &group_ref_for_read],
                        Some(&repo_path_for_read),
                    )
                },
            )
            .await
            {
                Ok(output) if output.success() => output.stdout_str().trim().to_string(),
                Ok(output) if output.status.code() == Some(1) => return,
                Ok(output) => {
                    tracing::warn!(
                        entry_id = entry.id,
                        pr_id = entry.pr_id,
                        repo_id = entry.repo_id,
                        repo = %place.name,
                        git_ref = %group_ref,
                        exit_code = ?output.status.code(),
                        stderr = %output.stderr_str().trim(),
                        "{STALE_REF}: its current commit could not be resolved"
                    );
                    return;
                }
                Err(error) => {
                    tracing::warn!(
                        entry_id = entry.id,
                        pr_id = entry.pr_id,
                        repo_id = entry.repo_id,
                        repo = %place.name,
                        git_ref = %group_ref,
                        error = %format!("{error:#}"),
                        "{STALE_REF}: git rev-parse could not be run"
                    );
                    return;
                }
            };
            let still_same_attempt = match merge_queue_ops::find_by_pr(db, entry.pr_id).await {
                Ok(Some(current)) => {
                    current.id == entry.id && current.attempt_number == entry.attempt_number
                }
                // Deleted with its pull request. No attempt comes after that, and
                // the ref is named after an id that is not given out again.
                Ok(None) => true,
                Err(error) => {
                    tracing::warn!(
                        entry_id = entry.id,
                        pr_id = entry.pr_id,
                        repo_id = entry.repo_id,
                        repo = %place.name,
                        error = %format!("{error:#}"),
                        "{STALE_REF}: its queue attempt could not be verified"
                    );
                    return;
                }
            };
            if !still_same_attempt {
                return;
            }
            observed
        }
    };
    let repo_path_for_delete = repo_path.clone();
    let group_ref_for_delete = group_ref.clone();
    let expected_sha_for_delete = expected_sha.clone();
    let deleted = crate::blocking::run_blocking_git("deleting a merge-group ref", move || {
        let output = git.run(
            &[
                "update-ref",
                "-d",
                &group_ref_for_delete,
                &expected_sha_for_delete,
            ],
            Some(&repo_path_for_delete),
        )?;
        // A different SHA is a newer attempt, not a failed cleanup. Re-read
        // only to classify the compare-and-delete refusal; the deletion
        // itself remains the single atomic Git operation.
        let current = if output.success() {
            None
        } else {
            Some(git.run(
                &["rev-parse", "--verify", "--quiet", &group_ref_for_delete],
                Some(&repo_path_for_delete),
            ))
        };
        Ok((output, current))
    })
    .await;
    match deleted {
        Ok((output, _)) if output.success() => {}
        Ok((output, Some(current))) => match current {
            Ok(current) if current.status.code() == Some(1) => {}
            Ok(current) if current.success() && current.stdout_str().trim() != expected_sha => {
                tracing::debug!(
                    entry_id = entry.id,
                    pr_id = entry.pr_id,
                    git_ref = %group_ref,
                    "left a newer merge-group attempt's ref untouched"
                );
            }
            _ => tracing::warn!(
                entry_id = entry.id,
                pr_id = entry.pr_id,
                repo_id = entry.repo_id,
                repo = %place.name,
                git_ref = %group_ref,
                exit_code = ?output.status.code(),
                stderr = %output.stderr_str().trim(),
                "{STALE_REF}: git update-ref refused to delete it"
            ),
        },
        Ok((_, None)) => unreachable!("a successful ref deletion was handled above"),
        Err(error) => tracing::warn!(
            entry_id = entry.id,
            pr_id = entry.pr_id,
            repo_id = entry.repo_id,
            repo = %place.name,
            git_ref = %group_ref,
            error = %format!("{error:#}"),
            "{STALE_REF}: git update-ref could not be run"
        ),
    }
}

async fn queue_attempt_is_current(
    db: &DatabaseConnection,
    entry: &merge_queue_entry::Model,
) -> Result<bool> {
    Ok(matches!(
        merge_queue_ops::find_by_pr(db, entry.pr_id).await?,
        Some(current)
            if current.id == entry.id
                && current.attempt_number == entry.attempt_number
                && matches!(current.status.as_str(), "queued" | "running")
    ))
}

/// Compensate a pipeline that lost the conditional ownership write. Both
/// resources are addressed by values produced by this invocation, not by the
/// recycled queue row's current contents, so a later attempt remains intact.
async fn retire_unowned_merge_group_pipeline(
    db: &DatabaseConnection,
    repo_root: &Path,
    entry: &merge_queue_entry::Model,
    pipeline_id: i64,
    group_sha: &str,
    reason: &str,
) {
    cancel_merge_group_pipeline(db, entry.id, entry.pr_id, pipeline_id, reason).await;
    cleanup_merge_group_ref(db, repo_root, entry, Some(group_sha)).await;
}

/// A same-attempt producer that loses pipeline ownership must retire only its
/// graph. Both producers use the same stable ref name, and normally the same
/// deterministic group SHA, so the generic stale-attempt cleanup above would
/// delete the winner's ref along with the loser's graph.
///
/// If the base or head moved between the two snapshots, put the ref back on the
/// winner with Git's old-value guard. A later attempt may already have replaced
/// it; in that case the compare-and-swap deliberately leaves the newer ref
/// alone.
///
/// `repo_path` is kept in place by the caller.
async fn retire_losing_merge_group_pipeline(
    db: &DatabaseConnection,
    repo_path: &Path,
    entry: &merge_queue_entry::Model,
    winner: &merge_queue_entry::Model,
    pipeline_id: i64,
    losing_group_sha: &str,
) {
    cancel_merge_group_pipeline(
        db,
        entry.id,
        entry.pr_id,
        pipeline_id,
        "another producer of the same queue attempt published its pipeline first",
    )
    .await;

    let Some(winner_group_sha) = winner.merge_group_sha.clone() else {
        tracing::warn!(
            entry_id = entry.id,
            attempt_number = entry.attempt_number,
            pipeline_id,
            "the losing merge-group pipeline was retired, but the winning queue row has no group SHA to restore its synthetic ref"
        );
        return;
    };
    if winner_group_sha == losing_group_sha {
        return;
    }

    let group_ref = format!("{GROUP_REF_PREFIX}{}", entry.id);
    let gateway = match rg_git::cli_gateway::global_gateway().as_ref() {
        Ok(gateway) => gateway,
        Err(error) => {
            tracing::warn!(
                entry_id = entry.id,
                attempt_number = entry.attempt_number,
                pipeline_id,
                git_ref = %group_ref,
                error = %format!("{error:#}"),
                "the losing merge-group pipeline was retired, but the winner's synthetic ref could not be restored"
            );
            return;
        }
    };
    let repo_path_for_restore = repo_path.to_path_buf();
    let group_ref_for_restore = group_ref.clone();
    let winner_sha_for_restore = winner_group_sha.clone();
    let losing_sha_for_restore = losing_group_sha.to_string();
    let restored =
        crate::blocking::change_repository("restoring the winning merge-group ref", move || {
            let git = rg_git::invocation::local(gateway);
            let output = git.run(
                &[
                    "update-ref",
                    &group_ref_for_restore,
                    &winner_sha_for_restore,
                    &losing_sha_for_restore,
                ],
                Some(&repo_path_for_restore),
            )?;
            let current = if output.success() {
                None
            } else {
                Some(git.run(
                    &["rev-parse", "--verify", "--quiet", &group_ref_for_restore],
                    Some(&repo_path_for_restore),
                ))
            };
            Ok((output, current))
        })
        .await;
    match restored {
        Ok((output, _)) if output.success() => {}
        Ok((output, Some(current))) => match current {
            Ok(current) if current.success() && current.stdout_str().trim() == winner_group_sha => {
            }
            Ok(current)
                if current.status.code() == Some(1)
                    || (current.success() && current.stdout_str().trim() != losing_group_sha) =>
            {
                tracing::debug!(
                    entry_id = entry.id,
                    attempt_number = entry.attempt_number,
                    git_ref = %group_ref,
                    "left a newer merge-group attempt's ref untouched after a publication race"
                );
            }
            _ => tracing::warn!(
                entry_id = entry.id,
                attempt_number = entry.attempt_number,
                pipeline_id,
                git_ref = %group_ref,
                winner_group_sha,
                losing_group_sha,
                exit_code = ?output.status.code(),
                stderr = %output.stderr_str().trim(),
                "the losing merge-group pipeline was retired, but Git refused to restore the winner's synthetic ref"
            ),
        },
        Ok((_, None)) => unreachable!("a successful winner ref restoration was handled above"),
        Err(error) => tracing::warn!(
            entry_id = entry.id,
            attempt_number = entry.attempt_number,
            pipeline_id,
            git_ref = %group_ref,
            winner_group_sha,
            losing_group_sha,
            error = %format!("{error:#}"),
            "the losing merge-group pipeline was retired, but Git could not restore the winner's synthetic ref"
        ),
    }
}

pub async fn process_repository_with_ci(
    db: &DatabaseConnection,
    repo_root: &Path,
    repository: &repository::Model,
    ci: &PipelineCi<'_>,
) -> MergeQueueRun<MergeQueueProcessResult> {
    process_repository_inner(db, repo_root, repository, ci).await
}

async fn process_repository_inner(
    db: &DatabaseConnection,
    repo_root: &Path,
    repository: &repository::Model,
    ci: &PipelineCi<'_>,
) -> MergeQueueRun<MergeQueueProcessResult> {
    let mut done = MergeQueueProcessResult {
        merged: Vec::new(),
        failed: Vec::new(),
        waiting_reason: None,
        merged_ref_updates: Vec::new(),
    };
    let error = process_repository_into(db, repo_root, repository, ci, &mut done)
        .await
        .err();
    MergeQueueRun { done, error }
}

/// The pass itself, writing what it did into `result` as it goes.
///
/// Every `?` below leaves a queue that may already have merged: the entries
/// ahead of the failure are `merged` in the database and their merge commits
/// are the new tip of the base branch. Handing those back is the whole point of
/// the split — the failure travels as the `Err`, the work travels in `result`.
///
/// An entry that breaks is passed over and keeps its place, and the entries
/// behind it are served in their order. The first such failure is returned once
/// the pass is through.
async fn process_repository_into(
    db: &DatabaseConnection,
    repo_root: &Path,
    repository: &repository::Model,
    ci: &PipelineCi<'_>,
    result: &mut MergeQueueProcessResult,
) -> Result<()> {
    let mut tried = Tried::default();
    // The entry looked at last, as it was then.
    let mut before = None;

    // Entries that broke in this pass, or have to wait for a fork. Each is tried
    // once in it.
    let mut passed_over = HashSet::new();
    let mut first_error = None;

    while let Some(entry) = merge_queue_ops::list_by_repo(db, repository.id)
        .await?
        .into_iter()
        .find(|entry| !passed_over.contains(&entry.id))
    {
        // Read after the entry. What the pass finds out is about this head, and
        // is written below only if the pull request still has it.
        let pr = pull_request::Entity::find_by_id(entry.pr_id)
            .one(db)
            .await?;
        let head_sha = pr.as_ref().and_then(|pr| pr.head_sha.clone());
        // What should have moved it on wrote nothing, and would not do so now. A
        // merge that lost the base branch may leave the rows as they were too.
        let lost = tried.lost_the_base.get(&entry.id).copied();
        let now = Some((entry.clone(), pr.clone(), lost));
        if now == before {
            tracing::warn!(
                entry_id = entry.id,
                pr_id = entry.pr_id,
                repo_id = repository.id,
                status = %entry.status,
                "an entry of the merge queue stays as it was; the next pass comes back to it"
            );
            break;
        }
        before = now;
        let step = process_entry(
            db, repo_root, repository, &entry, pr, ci, &mut tried, result,
        )
        .await;
        let (error, reason) = match step {
            Ok(step @ (Step::Next | Step::Stop)) => {
                merge_queue_ops::forget_failure(db, &entry, head_sha.as_deref()).await?;
                if matches!(step, Step::Stop) {
                    break;
                }
                continue;
            }
            Ok(Step::PassOver) => {
                tracing::info!(
                    entry_id = entry.id,
                    pr_id = entry.pr_id,
                    repo_id = repository.id,
                    waiting_since = ?entry.failing_since,
                    "an entry of the merge queue waits for its fork and is passed over"
                );
                (None, BUSY_FORK_REASON)
            }
            // The database answers for every entry, so no other one is served
            // better, and this one is not to blame.
            Err(error) if rg_db::is_database_error(&error) => return Err(error),
            Err(error) => {
                tracing::error!(
                    entry_id = entry.id,
                    pr_id = entry.pr_id,
                    repo_id = repository.id,
                    failing_since = ?entry.failing_since,
                    error = %format!("{error:#}"),
                    "the merge queue could not process an entry and passes it over"
                );
                (Some(error), GIVEN_UP_REASON)
            }
        };
        passed_over.insert(entry.id);
        let give_up = entry
            .failing_since
            .is_some_and(|since| since < Utc::now() - GIVE_UP_AFTER);
        // Another pass, a push or a person may have changed the entry since it was
        // read. Then neither write below takes place.
        if give_up && merge_queue_ops::give_up(db, &entry, head_sha.as_deref(), reason).await? {
            after_finish(db, repo_root, &entry, "failed", Some(reason.to_string())).await;
            result.failed.push(entry.pr_id);
            continue;
        }
        merge_queue_ops::note_failure(db, &entry, head_sha.as_deref()).await?;
        first_error = first_error.or(error);
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// How long an entry may fail or wait for its fork, and do nothing else, before it
/// is given up.
const GIVE_UP_AFTER: Duration = Duration::hours(1);

/// What the queue tells the author about an entry it gave up. Fixed text, for
/// the same reason as [`MERGE_GROUP_CONFLICT_REASON`].
const GIVEN_UP_REASON: &str = "the server could not process this entry of the merge queue for an \
     hour; an operator has the details. Enqueue the pull request again to retry";

/// The same about an entry whose fork was busy all the time.
const BUSY_FORK_REASON: &str = "the repository this pull request comes from has been moved, \
     deleted or imported into for an hour. Enqueue the pull request again once that is over";

const UNSAVED_MERGE_REASON: &str =
    "the pull request was merged, but the server could not record that yet; it tries again";

/// How often one pass makes a merge again that lost the base branch to somebody
/// else. The other repositories wait for the pass.
const LOST_BASE_RETRIES: u32 = 5;

const BUSY_BASE_REASON: &str =
    "the base branch keeps moving while the pull request is merged; the server tries again";

/// What one pass has tried already.
#[derive(Default)]
struct Tried {
    /// Each interrupted merge is looked at once in a pass. One that is still, or
    /// again, `merging` after that is somebody else's or the next pass's.
    settled: HashSet<i64>,
    /// How often the merge of an entry lost the base branch.
    lost_the_base: HashMap<i64, u32>,
}

/// What the pass does after an entry it has looked at.
enum Step {
    /// The entry was settled or changed: look at the queue again.
    Next,
    /// The entry waits for something, and the ones behind it wait for the entry.
    Stop,
    /// The entry waits for its fork. The ones behind it do not: whose fork it is, and
    /// for how long it is busy, is not up to this repository.
    PassOver,
}

/// What the pass does after a merge that met something busy. A repository that is
/// moved stops its queue: it may be over before the next entry is looked at, and that
/// one would be merged first.
fn after_busy_merge(error: &anyhow::Error) -> Step {
    if error.is::<super::fork_source::ForkIsBusy>() {
        Step::PassOver
    } else {
        Step::Stop
    }
}

/// Bring `entry` as far as it goes now. An error is one that may pass: the entry
/// is as it was.
#[allow(clippy::too_many_arguments)]
async fn process_entry(
    db: &DatabaseConnection,
    repo_root: &Path,
    repository: &repository::Model,
    entry: &merge_queue_entry::Model,
    pr: Option<pull_request::Model>,
    ci: &PipelineCi<'_>,
    tried: &mut Tried,
    result: &mut MergeQueueProcessResult,
) -> Result<Step> {
    if entry.status == "running" {
        return settle_running_entry(db, repo_root, repository, entry, ci, result).await;
    }

    let Some(pr) = pr else {
        if finish_entry(
            db,
            repo_root,
            entry,
            "failed",
            Some("pull request not found".into()),
        )
        .await?
        {
            result.failed.push(entry.pr_id);
        }
        return Ok(Step::Next);
    };
    if pr.was_merged() && pr.state != "merging" {
        if finish_entry(db, repo_root, entry, "merged", None).await? {
            result.merged.push(pr.id);
        }
        return Ok(Step::Next);
    }
    if pr.state == "merging" {
        if !tried.settled.insert(pr.id) {
            result.waiting_reason = Some("another merge of the pull request is under way".into());
            return Ok(Step::Stop);
        }
        let pools = crate::db::Db::new(db.clone(), ci.write_pool.unwrap_or(db).clone());
        match service::settle_queued_merge(&pools, repo_root, pr.id).await? {
            service::QueuedMerge::AtWork => {
                result.waiting_reason =
                    Some("another merge of the pull request is under way".into());
                return Ok(Step::Stop);
            }
            service::QueuedMerge::InUse(reason) => {
                result.waiting_reason = reason;
                return Ok(Step::Stop);
            }
            service::QueuedMerge::Settled(moved) => result.merged_ref_updates.extend(moved),
            service::QueuedMerge::Unsaved => {
                result.waiting_reason = Some(UNSAVED_MERGE_REASON.into());
                return Ok(Step::Stop);
            }
            service::QueuedMerge::Unknown => {
                let reason = Some(service::UNKNOWN_MERGE.to_string());
                if finish_entry(db, repo_root, entry, "failed", reason).await? {
                    result.failed.push(pr.id);
                }
            }
        }
        return Ok(Step::Next);
    }
    if pr.state != "open" || pr.is_draft {
        if finish_entry(
            db,
            repo_root,
            entry,
            "failed",
            Some(format!("pull request is {} or draft", pr.state)),
        )
        .await?
        {
            result.failed.push(pr.id);
        }
        return Ok(Step::Next);
    }
    // Whoever queued it may not be allowed to merge it any more. The merge asks
    // again, but the merge group before it runs CI in their name.
    if let Err(error) =
        service::refuse_who_may_not_merge(db, repository.id, entry.enqueued_by_id).await
    {
        let Some(reason) = crate::error::client_facing_message(&error) else {
            return Err(error.context("merge queue: who queued the entry could not be checked"));
        };
        if finish_entry(db, repo_root, entry, "failed", Some(reason)).await? {
            result.failed.push(pr.id);
        }
        return Ok(Step::Next);
    }
    // What is asked of the repository until its merge group is judged is asked in
    // one place. While it is being moved the entry waits: under its old name there
    // may be another one, without the branch and the commits of this.
    let place = match keep_storage_in_place(db, repo_root, repository.id).await {
        Ok(place) => place,
        Err(error) if operation_lock::is_busy(&error) => {
            result.waiting_reason = crate::error::client_facing_message(&error);
            return Ok(Step::Stop);
        }
        Err(error) => return Err(error),
    };
    let judged = judge_entry(db, repo_root, repository, &place, entry, &pr, ci, result);
    let verified = match place.lock.scope(judged).await? {
        Judged::Ready(verified) => verified,
        Judged::Not(step) => return Ok(step),
    };
    // The merge keeps it in place anew, for its own time.
    drop(place);
    let strategy = MergeStrategy::parse(&entry.strategy)?;
    // Held from before the claim until the entry is settled or given back, so an
    // entry that is `running` while nobody holds this has lost its server.
    let lock = match operation_lock::take(repo_root, Subject::Merge(pr.id)).await {
        Ok(lock) => lock,
        // A merge by hand is under way, or the server cannot look at it yet.
        Err(error) if operation_lock::is_busy(&error) => {
            result.waiting_reason = crate::error::client_facing_message(&error);
            return Ok(Step::Stop);
        }
        Err(error) => return Err(error),
    };
    if !merge_queue_ops::claim(db, entry.id, entry.attempt_number).await? {
        result.waiting_reason = Some("merge-queue head was claimed concurrently".into());
        return Ok(Step::Stop);
    }

    // The queue worker is a background loop, not a request path: the merge
    // announcement goes to the process-global delivery tracker. The stored
    // enqueuer is durable provenance, not a durable grant: `merge_pr_holding`
    // revalidates that actor's standing and current write permission.
    match service::merge_pr_holding(
        &crate::db::Db::new(db.clone(), ci.write_pool.unwrap_or(db).clone()),
        repo_root,
        repository.id,
        pr.number,
        entry.enqueued_by_id,
        strategy,
        // The queue's promise is "CI was green on exactly this, then it was
        // merged". Merging the *branch* would break it whenever the author
        // pushes in the window that opens right here — and for a fork PR the
        // merge re-fetches the fork's current tip, so that window is a fetch
        // wide. Pinning the verified commit makes a moved head a `Conflict`
        // the next pass rebuilds the group on (card_758aa42d9d22).
        Some(&verified.head_sha),
        // And onto the tip the group was built on, for the same promise.
        Some(&verified.base_sha),
        None,
        &ci.storage_limits,
        &lock,
    )
    .await
    {
        Ok(merge) => {
            // The queue moved the base branch; the hooks for that move are
            // the caller's to run (card_87c4912c51ed). Recorded here rather
            // than beside `merged` below, because by now the merge commit is
            // the tip of `refs/heads/<base>` and this vector is the only way
            // the caller hears about it. Settling the entry is a separate
            // fact that can go two other ways — `Err` leaves through the `?`
            // and `Ok(false)` means another attempt closed the row first —
            // and under either the ref move used to die with `merge`, so the
            // branch moved and no pipeline, webhook or watcher was ever told
            // (card_a0332b45eccd).
            result.merged_ref_updates.extend(merge.base_ref_update);
            if finish_entry(db, repo_root, entry, "merged", None).await? {
                result.merged.push(pr.id);
            }
        }
        // Somebody else's change of the base branch came first. The group is
        // built again on the new tip.
        Err(error) if service::lost_the_base(&error) => {
            if give_back(db, repo_root, &pr, entry, false).await? {
                let lost = tried.lost_the_base.entry(entry.id).or_insert(0);
                *lost += 1;
                if *lost > LOST_BASE_RETRIES {
                    result.waiting_reason = Some(BUSY_BASE_REASON.into());
                    return Ok(Step::Stop);
                }
                tracing::info!(
                    entry_id = entry.id,
                    pr_id = pr.id,
                    repo_id = repository.id,
                    "the base branch moved under a queued merge; it is made again"
                );
            }
        }
        // The repository or the fork is being moved or deleted.
        Err(error) if operation_lock::is_busy(&error) => {
            if give_back(db, repo_root, &pr, entry, false).await? {
                result.waiting_reason = crate::error::client_facing_message(&error);
                return Ok(after_busy_merge(&error));
            }
        }
        Err(error) => {
            // Whatever `merge_pr` answered, only the half written for the
            // author may be persisted: `finish_entry` records this reason
            // as the body of the pull request's `merge_queue_failed` event.
            let reason = match merge_failure_reason(&error) {
                Some(reason) => reason,
                None => {
                    // The queue is the last caller this error reaches —
                    // nothing above it logs the chain, and the reason below
                    // deliberately keeps none of it.
                    tracing::error!(
                        entry_id = entry.id,
                        pr_id = pr.id,
                        repo_id = repository.id,
                        strategy = %entry.strategy,
                        error = %format!("{error:#}"),
                        "the merge queue could not merge the pull request"
                    );
                    MERGE_FAILED_REASON.to_string()
                }
            };
            if finish_entry(db, repo_root, entry, "failed", Some(reason)).await? {
                result.failed.push(pr.id);
            }
        }
    }
    Ok(Step::Next)
}

/// The merge a merge group stands for: of `head_sha` onto `base_sha`.
struct Verified {
    base_sha: String,
    head_sha: String,
}

/// What the repository says of an entry before it is claimed.
enum Judged {
    /// It may be merged. What the verdict is *about* is carried out of the check
    /// rather than read again before the merge: until then there is a claim, a
    /// permission re-check and a fork fetch, and any of them is long enough for
    /// somebody to push.
    Ready(Verified),
    Not(Step),
}

/// Whether the group of `entry` may be merged, in the scope of the lock that
/// `place` holds.
#[allow(clippy::too_many_arguments)]
async fn judge_entry(
    db: &DatabaseConnection,
    repo_root: &Path,
    repository: &repository::Model,
    place: &StorageInPlace,
    entry: &merge_queue_entry::Model,
    pr: &pull_request::Model,
    ci: &PipelineCi<'_>,
    result: &mut MergeQueueProcessResult,
) -> Result<Judged> {
    // Before anything is waited for: no approval and no check brings back what
    // the merge cannot do without, and the entries behind this one wait too.
    if let Some(reason) = missing_for_merge(db, &path_of(repo_root, place), pr).await? {
        if finish_entry(db, repo_root, entry, "failed", Some(reason)).await? {
            result.failed.push(pr.id);
        }
        return Ok(Judged::Not(Step::Next));
    }
    if let Err(error) = crate::branch_protection::service::check_merge_allowed(
        db,
        repo_root,
        repository.id,
        &pr.base_branch,
        pr.id,
    )
    .await
    {
        // Two different answers hide in this one `Err`. A rule that
        // *refused* — too few approvals, a required check that has not
        // passed — is a condition the author can watch, and its message was
        // written for them, so it is handed over whole (card_a997f30c142c).
        //
        // A rule the server could not *read* decided nothing. Reporting it
        // here would put the pull request behind a condition nobody
        // evaluated — the queue page says "waiting for", the entry stays
        // `queued`, and the next pass fails the same way — and it would
        // carry the `db: …` chain of the failed read to everyone who can
        // enqueue (card_af2abe7904bd, H-05). The queue run fails instead,
        // and its callers answer 5xx or log a warning.
        let Some(reason) = crate::error::client_facing_message(&error) else {
            return Err(error.context(format!(
                "merge queue: branch protection of '{}' could not be checked",
                pr.base_branch
            )));
        };
        result.waiting_reason = Some(reason);
        return Ok(Judged::Not(Step::Stop));
    }
    let group = merge_group_ci(db, repo_root, repository, place, entry, pr, ci);
    Ok(match group.await? {
        MergeGroupState::Ready(verified) => Judged::Ready(verified),
        MergeGroupState::Waiting(reason) => {
            result.waiting_reason = Some(reason);
            Judged::Not(Step::Stop)
        }
        MergeGroupState::ForkBusy(reason) => {
            result.waiting_reason = Some(reason);
            Judged::Not(Step::PassOver)
        }
        MergeGroupState::Failed => {
            result.failed.push(pr.id);
            Judged::Not(Step::Next)
        }
        MergeGroupState::Abandoned => Judged::Not(Step::Next),
    })
}

/// What the queue tells the author about an entry whose merge was cut short
/// twice. The merge itself may be what the server stopped for.
const CUT_SHORT_TWICE_REASON: &str = "the server stopped twice while it merged this pull request, \
     so the merge queue does not try again; enqueue it again to retry";

/// Bring an entry on that a pass has claimed: it is that pass's for as long as it
/// holds the lock of the merge, however long it takes. If nobody holds that, the
/// server of the pass is gone, and the pull request says how far it got. Where
/// there are no file locks the pass has half an hour instead.
async fn settle_running_entry(
    db: &DatabaseConnection,
    repo_root: &Path,
    repository: &repository::Model,
    entry: &merge_queue_entry::Model,
    ci: &PipelineCi<'_>,
    result: &mut MergeQueueProcessResult,
) -> Result<Step> {
    let lock = match operation_lock::take(repo_root, Subject::Merge(entry.pr_id)).await {
        Ok(lock) => lock,
        Err(error) if operation_lock::is_busy(&error) => {
            result.waiting_reason =
                Some("merge-queue worker is already processing the head".into());
            return Ok(Step::Stop);
        }
        Err(error) => return Err(error),
    };
    // It may have come to its end before the lock was free.
    let entry = match merge_queue_ops::find_by_pr(db, entry.pr_id).await? {
        Some(now) if now.status == "running" && now.attempt_number == entry.attempt_number => now,
        _ => return Ok(Step::Next),
    };
    // Without a file the lock says nothing of another server.
    let long_ago = Utc::now() - Duration::minutes(30);
    if lock.file().is_none() && entry.started_at.is_none_or(|started| started >= long_ago) {
        result.waiting_reason = Some("merge-queue worker is already processing the head".into());
        return Ok(Step::Stop);
    }
    let pools = crate::db::Db::new(db.clone(), ci.write_pool.unwrap_or(db).clone());
    let mut failure = None;
    match service::settle_queued_merge_under(&pools, repo_root, entry.pr_id, &lock).await? {
        service::QueuedMerge::Settled(moved) => result.merged_ref_updates.extend(moved),
        service::QueuedMerge::InUse(reason) => {
            result.waiting_reason = reason;
            return Ok(Step::Stop);
        }
        // Nobody is at work: the lock is held here.
        service::QueuedMerge::Unsaved | service::QueuedMerge::AtWork => {
            result.waiting_reason = Some(UNSAVED_MERGE_REASON.into());
            return Ok(Step::Stop);
        }
        service::QueuedMerge::Unknown => failure = Some(service::UNKNOWN_MERGE.to_string()),
    }
    let pr = pull_request::Entity::find_by_id(entry.pr_id)
        .one(db)
        .await?;
    let Some(pr) = pr else {
        let reason = Some("pull request not found".to_string());
        if finish_entry(db, repo_root, &entry, "failed", reason).await? {
            result.failed.push(entry.pr_id);
        }
        return Ok(Step::Next);
    };
    if pr.was_merged() {
        if finish_entry(db, repo_root, &entry, "merged", None).await? {
            result.merged.push(pr.id);
        }
        return Ok(Step::Next);
    }
    // Without the consent to merge it is canceled, whatever else became of it.
    if entry.failing_since.is_some() && entry.failure_reason.is_none() {
        failure.get_or_insert_with(|| CUT_SHORT_TWICE_REASON.to_string());
    }
    if let Some(reason) = failure {
        if finish_entry(db, repo_root, &entry, "failed", Some(reason)).await? {
            result.failed.push(pr.id);
        }
    } else if give_back(db, repo_root, &pr, &entry, true).await? {
        tracing::warn!(
            entry_id = entry.id,
            pr_id = pr.id,
            repo_id = repository.id,
            "the server that was merging a queued pull request is gone; the merge is made again"
        );
    }
    Ok(Step::Next)
}

enum MergeGroupState {
    /// CI is green for this entry — on the merge group built from these two
    /// commits, carried along because they, and not the branches, are what the
    /// verdict is about. `process_repository_into` hands them to `service::merge_pr`
    /// as the merge that may be made (card_758aa42d9d22).
    Ready(Verified),
    Waiting(String),
    /// The fork is being moved, deleted or imported into.
    ForkBusy(String),
    Failed,
    /// The row still exists, but this worker belongs to an older enqueue
    /// attempt. Its published resources have been compensated, so the queue
    /// loop should look at the current head rather than report a false wait.
    Abandoned,
}

/// Settle a queue attempt whose merge-group workflow the engine refuses.
///
/// card_1d7f511da1c8: this error used to leave `ensure_merge_group_ci` through
/// `?`, and by then the queue entry was already committed. What the author saw
/// then depended only on which producer happened to run the queue — a `5xx`
/// answering a successful enqueue, or, from a review or a post-push pass,
/// nothing at all. The entry stayed durable carrying no verdict, so the next
/// pass rebuilt the same group and re-refused the same configuration.
///
/// A workflow the engine cannot honour is the repository's own mistake and has
/// to *settle* the attempt: the entry finishes `failed` with the safe reason —
/// the same text `finish_entry` shows in the queue UI and records as a PR event
/// — and the refusal also becomes a terminal run on the pipelines page, which
/// is the record push and PR sync already publish for this class
/// (card_2cb963740aaa). Published before the entry finishes, because finishing
/// deletes the group ref this run is about.
///
/// Anything else is infrastructure — storage, Git, a lost connection. It goes
/// back to the caller untouched: it is retryable, it is not the author's typo,
/// and its text may name operator paths that must not cross into a repository.
async fn settle_refused_merge_group_config(
    pools: &impl crate::db::DbPools,
    repo_root: &Path,
    entry: &merge_queue_entry::Model,
    group_sha: &str,
    group_ref: &str,
    base_branch: &str,
    error: anyhow::Error,
) -> Result<MergeGroupState> {
    let db = pools.read();
    let Some(reason) = error
        .downcast_ref::<crate::error::InvalidRequest>()
        .map(|invalid| invalid.message.clone())
    else {
        return Err(error);
    };

    if let Err(publish_error) = crate::ci::publish_configuration_failure(
        crate::ci::ConfigurationFailureParams {
            db,
            write_pool: Some(pools.write()),
            notifier: pools.notifier(),
            repo_id: entry.repo_id,
            commit_sha: group_sha,
            ref_name: group_ref,
            trigger_type: "merge_group",
            by: Some(entry.enqueued_by_id).into(),
            // `merge_group` shares the `on: pull_request` filter and the ref
            // above is the synthetic group ref, so the branch the filter is
            // about is the one the queue merges into — the same value the
            // successful trigger passes. The group commit is built fresh, so
            // there is no previous revision, here or there.
            base_branch: Some(base_branch),
            head_branch: None,
            previous_sha: None,
            schedule: None,
        },
        &error,
    )
    .await
    {
        // The entry still settles below: a diagnostic run that could not be
        // written is worth less than a queue head that stays stuck behind a
        // configuration nobody can fix from the queue page.
        tracing::error!(
            entry_id = entry.id,
            pr_id = entry.pr_id,
            error = %format!("{publish_error:#}"),
            "merge-group CI configuration refusal could not be published as a failed run"
        );
    }

    if !finish_entry(db, repo_root, entry, "failed", Some(reason)).await? {
        return Ok(MergeGroupState::Abandoned);
    }
    Ok(MergeGroupState::Failed)
}

/// What the queue tells the author when the merge group will not build.
///
/// Fixed text, and deliberately not git's own: `finish_entry` stores this on the
/// entry and records it as a PR event, and the review timeline in `rg-http`
/// renders that event's reason as its body — so this string is shown to everyone
/// who can see the pull request. Git's own output names server-side repository
/// paths and object ids, and stays in the log (H-05).
const MERGE_GROUP_CONFLICT_REASON: &str =
    "merge group conflict: the pull request no longer merges cleanly into the base branch";

/// The object id `git merge-tree --write-tree` wrote as its first stdout line,
/// or `None` when it produced no tree at all.
///
/// This is the queue's discriminator between a merge that ran and conflicted and
/// a merge that never started, so it checks the shape rather than trusting
/// whatever line one happens to hold: a diagnostic printed on stdout must not be
/// read as a tree and settle somebody's pull request with a verdict git never
/// gave.
fn merge_tree_object_id(stdout: &str) -> Option<&str> {
    let first = stdout.lines().next()?.trim();
    (matches!(first.len(), 40 | 64) && first.chars().all(|c| c.is_ascii_hexdigit()))
        .then_some(first)
}

/// What the queue tells the author when the merge itself failed for a reason
/// only an operator can read.
///
/// Fixed text, and deliberately not the error's own, for the same reason as
/// [`MERGE_GROUP_CONFLICT_REASON`]: `finish_entry` stores this on the entry and
/// records it as a PR event whose body the review timeline renders, so the
/// string is shown to everyone who can see the pull request.
const MERGE_FAILED_REASON: &str =
    "merge failed: the server could not complete this merge; an operator has the details";

/// The part of a failed [`service::merge_pr`] that may be shown to everyone who
/// can see the pull request, or `None` when the failure is an operator's to read.
///
/// `merge_pr` answers with two kinds of error. The typed states of
/// [`crate::error`] carry a message written for the person who asked — a closed
/// or draft pull request, a merge that lost its race, a branch-protection rule
/// that refuses, an account that may no longer merge — and each of those types
/// documents that its message reaches a client verbatim, which is exactly what
/// `rg-http` does with them. Everything else is ours: a failed `git` invocation
/// carries the whole command line, `-C <server-side repository path>` included,
/// and the rebase strategy still bails with git's own stderr.
///
/// The queue is why that split has to be made here rather than at the edge.
/// `POST .../merge` funnels the untyped half through `AppError`, which answers
/// `500` and drops the body; the queue calls `merge_pr` past that funnel,
/// catches the `Err` itself, and hands whatever it holds to `finish_entry` —
/// which writes it into the pull request's timeline (card_ff19d8130b49, H-05).
///
/// The split itself is [`crate::error::client_facing_message`], which the branch
/// protection check above the merge now shares: `downcast_ref` sees through any
/// `.context(…)` a caller layered on the way up, and only the typed frame's own
/// message is taken, never the flattened chain.
fn merge_failure_reason(error: &anyhow::Error) -> Option<String> {
    crate::error::client_facing_message(error)
}

/// A synthetic ref published by a blocking task but not yet handed back to its
/// async owner.
///
/// `spawn_blocking` keeps running after its awaiting future is cancelled.  The
/// guard therefore travels in the task result: when cancellation drops that
/// result on the blocking thread, the exact ref this invocation published is
/// compare-deleted there.  A later attempt that already replaced it is left
/// untouched.
struct PendingMergeGroupRef {
    git: Arc<rg_git::invocation::LocalGitInvocation<'static>>,
    repo_path: PathBuf,
    group_ref: String,
    group_sha: String,
    armed: bool,
}

impl PendingMergeGroupRef {
    fn publish(
        git: Arc<rg_git::invocation::LocalGitInvocation<'static>>,
        repo_path: PathBuf,
        group_ref: String,
        group_sha: String,
    ) -> Result<Self> {
        git.run(&["update-ref", &group_ref, &group_sha], Some(&repo_path))?
            .ensure_success()?;
        Ok(Self {
            git,
            repo_path,
            group_ref,
            group_sha,
            armed: true,
        })
    }

    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for PendingMergeGroupRef {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        match self.git.run(
            &["update-ref", "-d", &self.group_ref, &self.group_sha],
            Some(&self.repo_path),
        ) {
            Ok(output) if output.success() => {}
            Ok(output) => {
                let current = self.git.run(
                    &["rev-parse", "--verify", "--quiet", &self.group_ref],
                    Some(&self.repo_path),
                );
                match current {
                    Ok(current) if current.status.code() == Some(1) => {}
                    Ok(current)
                        if current.success() && current.stdout_str().trim() != self.group_sha =>
                    {
                        tracing::debug!(
                            git_ref = %self.group_ref,
                            group_sha = %self.group_sha,
                            "a cancelled merge-group publication left a ref that another attempt already replaced"
                        );
                    }
                    _ => tracing::warn!(
                        git_ref = %self.group_ref,
                        group_sha = %self.group_sha,
                        exit_code = ?output.status.code(),
                        stderr = %output.stderr_str().trim(),
                        "a cancelled merge-group publication could not clean up its synthetic ref"
                    ),
                }
            }
            Err(error) => tracing::warn!(
                git_ref = %self.group_ref,
                group_sha = %self.group_sha,
                error = %format!("{error:#}"),
                "a cancelled merge-group publication could not clean up its synthetic ref"
            ),
        }
    }
}

enum MergeGroupConflict {
    Merge {
        exit_code: Option<i32>,
        stdout: String,
        stderr: String,
    },
    Rebase {
        details: String,
    },
    /// Git was not asked: see [`service::MERGE_TOO_LARGE`].
    TooLarge,
    /// The two have no commit in common, so git merges nothing.
    Unrelated {
        stderr: String,
    },
}

impl MergeGroupConflict {
    /// What the author is told ([`MERGE_GROUP_CONFLICT_REASON`]).
    fn reason(&self) -> &'static str {
        match self {
            Self::Merge { .. } | Self::Rebase { .. } => MERGE_GROUP_CONFLICT_REASON,
            Self::TooLarge => service::MERGE_TOO_LARGE,
            Self::Unrelated { .. } => {
                "the pull request and its base branch have no history in common, so they cannot be \
                 merged"
            }
        }
    }

    /// Emit diagnostics on the async owner thread. Test and request-local
    /// subscribers do not automatically follow work onto Tokio's blocking
    /// pool, while the conflict itself is plain owned data by this point.
    fn log(self, entry: &merge_queue_entry::Model) {
        match self {
            Self::Merge {
                exit_code,
                stdout,
                stderr,
            } => tracing::warn!(
                entry_id = entry.id,
                pr_id = entry.pr_id,
                repo_id = entry.repo_id,
                exit_code = ?exit_code,
                stdout = %stdout,
                stderr = %stderr,
                "merge group does not merge cleanly into its base branch"
            ),
            Self::Rebase { details } => tracing::warn!(
                entry_id = entry.id,
                pr_id = entry.pr_id,
                repo_id = entry.repo_id,
                %details,
                "merge group does not replay onto its base branch"
            ),
            Self::TooLarge => tracing::warn!(
                entry_id = entry.id,
                pr_id = entry.pr_id,
                repo_id = entry.repo_id,
                "merge group changes too many paths to be merged"
            ),
            Self::Unrelated { stderr } => tracing::warn!(
                entry_id = entry.id,
                pr_id = entry.pr_id,
                repo_id = entry.repo_id,
                stderr = %stderr,
                "merge group has no history in common with its base branch"
            ),
        }
    }
}

enum MergeGroupTree {
    Ready(String),
    Conflict(MergeGroupConflict),
}

enum MergeGroupBuild {
    Ready(String),
    Conflict(MergeGroupConflict),
}

/// The tree the merge group must carry, or the owned diagnostics for a conflict
/// when the operation that will merge this entry no longer applies to the base.
///
/// The queue's whole verdict rests on this tree: the commit CI runs on is built
/// out of it, and `Ready` means "this is what shipping looks like". So what is
/// rehearsed here has to be the operation the merge itself will perform, and
/// `entry.strategy` is where both sides read it from (card_1a416b30dc15).
///
/// `merge` and `squash` differ only in how many parents the commit they write
/// gets; both leave the merge of base and head as its tree, which is exactly
/// what `git merge-tree --write-tree` answers. `rebase` writes no merge at all:
/// it replays head's commits onto the base one at a time, and that replay has
/// its own tree and its own conflicts. A head that changes a line and takes it
/// back again merges cleanly into a base that changed the same line — the
/// summed diff is empty — and still stops the replay dead on its first commit.
fn merge_group_tree(
    git: &rg_git::cli_gateway::GitCommandGateway,
    repo_path: &Path,
    strategy: MergeStrategy,
    base_sha: &str,
    head_sha: &str,
) -> Result<MergeGroupTree> {
    match strategy {
        MergeStrategy::Merge | MergeStrategy::Squash => {
            merge_tree_candidate(git, repo_path, base_sha, head_sha)
        }
        MergeStrategy::Rebase => {
            // The caller owns the blocking boundary for the complete candidate
            // build.  Keeping the replay synchronous here avoids a nested task
            // and keeps merge/squash/rebase under the same liveness contract.
            let replayed = service::rebase_group_tree(repo_path, base_sha, head_sha)?;
            match replayed {
                service::MergeGroupRebase::Tree(tree) => Ok(MergeGroupTree::Ready(tree)),
                service::MergeGroupRebase::Conflict(details) => {
                    Ok(MergeGroupTree::Conflict(MergeGroupConflict::Rebase {
                        details,
                    }))
                }
                service::MergeGroupRebase::TooLarge => {
                    Ok(MergeGroupTree::Conflict(MergeGroupConflict::TooLarge))
                }
            }
        }
    }
}

/// The `merge`/`squash` half of [`merge_group_tree`].
fn merge_tree_output(
    git: &rg_git::cli_gateway::GitCommandGateway,
    repo_path: &Path,
    base_sha: &str,
    head_sha: &str,
) -> Result<rg_git::cli_gateway::GitOutput> {
    let invocation = rg_git::invocation::local(git);
    // Without a worktree git takes the attributes of the default branch or none,
    // depending on its version. One older than 2.41 does not know this variable.
    invocation.run_with_env(
        &["merge-tree", "--write-tree", base_sha, head_sha],
        Some(repo_path),
        &[("GIT_ATTR_SOURCE", base_sha)],
    )
}

fn merge_tree_candidate(
    git: &rg_git::cli_gateway::GitCommandGateway,
    repo_path: &Path,
    base_sha: &str,
    head_sha: &str,
) -> Result<MergeGroupTree> {
    let repo = rg_git::repository::open(repo_path)
        .with_context(|| format!("failed to open repository: {repo_path:?}"))?;
    let id = |sha: &str| gix::ObjectId::from_hex(sha.as_bytes()).context("not a commit id");
    let attributes =
        rg_git::merge_walk::attributes_within_limits(&repo, id(base_sha)?, id(head_sha)?)?;
    if attributes.is_none() {
        return Ok(MergeGroupTree::Conflict(MergeGroupConflict::TooLarge));
    }
    let tree_output = merge_tree_output(git, repo_path, base_sha, head_sha)?;
    // `git merge-tree --write-tree` does not separate "the merge ran and left
    // conflicts" from "the merge could not run at all" by exit code: both exit
    // 1. A missing object answers `merge-tree: <oid> - not something we can
    // merge`, also with 1. What separates them is whether a merge happened —
    // one that ran writes the merged tree's object id as its first stdout line
    // and lists the conflicted paths after it, one that never started writes
    // nothing there and puts its complaint on stderr. Asking for that tree is a
    // question about git's *state*; reading the message instead would make the
    // verdict a property of git's wording.
    let tree_sha = merge_tree_object_id(&tree_output.stdout_str()).map(str::to_string);
    if !tree_output.success() {
        if tree_sha.is_none() {
            // Exit code 1 is "no common commit". One that is not there at all
            // is 128.
            let common = rg_git::invocation::local(git)
                .run(&["merge-base", base_sha, head_sha], Some(repo_path))?;
            if common.status.code() == Some(1) {
                return Ok(MergeGroupTree::Conflict(MergeGroupConflict::Unrelated {
                    stderr: tree_output.stderr_str().trim().to_string(),
                }));
            }
            // Git merged nothing, so there is no conflict to report. This half
            // is infrastructure — a missing object, a broken store, a killed
            // process. It is retryable, it is not the author's mistake, and its
            // text names operator paths that must not cross into a repository,
            // so it goes back to the caller untouched exactly as
            // `settle_refused_merge_group_config` documents for its own.
            tree_output
                .ensure_success()
                .context("failed to build the merge-group tree")?;
        }
        // The conflict listing is on stdout and stderr is usually empty here;
        // both are carried to the async owner so an operator reading its log has
        // what git said, whichever stream it chose.
        return Ok(MergeGroupTree::Conflict(MergeGroupConflict::Merge {
            exit_code: tree_output.status.code(),
            stdout: tree_output.stdout_str().trim().to_string(),
            stderr: tree_output.stderr_str().trim().to_string(),
        }));
    }
    Ok(MergeGroupTree::Ready(
        tree_sha.context("git merge-tree did not return a tree id")?,
    ))
}

/// Finish `entry` as failed for a reason only a person can do something about.
async fn fail_entry(
    db: &DatabaseConnection,
    repo_root: &Path,
    entry: &merge_queue_entry::Model,
    reason: String,
) -> Result<MergeGroupState> {
    Ok(
        if finish_entry(db, repo_root, entry, "failed", Some(reason)).await? {
            MergeGroupState::Failed
        } else {
            MergeGroupState::Abandoned
        },
    )
}

/// The git directory of the repository that `place` keeps where it is.
fn path_of(repo_root: &Path, place: &StorageInPlace) -> PathBuf {
    repo_root.join(format!("{}/{}.git", place.owner, place.name))
}

/// What the merge of `pr` cannot do without and does not have, in words for the
/// person who has to do something about it. What could not be read is an error: it
/// says nothing about what is there.
async fn missing_for_merge(
    db: &DatabaseConnection,
    repo_path: &Path,
    pr: &pull_request::Model,
) -> Result<Option<String>> {
    if !super::fork_source::is_live(db, pr).await? {
        return Ok(Some(super::fork_source::UNAVAILABLE.to_string()));
    }
    if pr.head_sha.is_none() {
        return Ok(Some(NO_HEAD.to_string()));
    }
    let base = base_tip(repo_path, &pr.base_branch).await?;
    Ok(base.is_none().then(|| no_base(&pr.base_branch)))
}

const NO_HEAD: &str =
    "the pull request has no commit to merge; push to its branch and enqueue it again";

fn no_base(base_branch: &str) -> String {
    format!("the base branch '{base_branch}' does not exist")
}

/// The commit `base_branch` is at, or `None` when there is no such branch.
async fn base_tip(repo_path: &Path, base_branch: &str) -> Result<Option<String>> {
    let repo_path = repo_path.to_path_buf();
    let base_ref = format!("refs/heads/{base_branch}");
    crate::blocking::run_blocking_git("resolving the merge-group base", move || {
        let gateway = rg_git::cli_gateway::global_gateway()
            .as_ref()
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        // The gateway strips host configuration from the environment. The local
        // invocation also states Plombir Git's repository-local policy on the
        // command line, where it outranks `.git/config`.
        let output = rg_git::invocation::local(gateway).run(
            &["rev-parse", "--verify", "--quiet", &base_ref],
            Some(&repo_path),
        )?;
        // Exit code 1 is git's word that there is no such branch. A repository
        // it cannot read is 128, and says nothing about the branch.
        if output.status.code() == Some(1) {
            return Ok(None);
        }
        output.ensure_success()?;
        Ok(Some(output.stdout_str().trim().to_string()))
    })
    .await
}

/// [`ensure_merge_group_ci`], under the lock that keeps the objects of the
/// repository: a group is often made of trees that are there already. While some
/// are being deleted the group waits for the next pass.
async fn merge_group_ci(
    db: &DatabaseConnection,
    repo_root: &Path,
    repository: &repository::Model,
    place: &StorageInPlace,
    entry: &merge_queue_entry::Model,
    pr: &pull_request::Model,
    ci: &PipelineCi<'_>,
) -> Result<MergeGroupState> {
    let objects = match crate::repo::objects::keep(repo_root, repository.id).await {
        Err(error) if crate::operation_lock::is_busy(&error) => {
            return Ok(MergeGroupState::Waiting(
                crate::error::client_facing_message(&error).unwrap_or_default(),
            ))
        }
        kept => kept?,
    };
    let group = ensure_merge_group_ci(db, repo_root, repository, place, entry, pr, ci);
    objects.scope(group).await
}

async fn ensure_merge_group_ci(
    db: &DatabaseConnection,
    repo_root: &Path,
    repository: &repository::Model,
    place: &StorageInPlace,
    entry: &merge_queue_entry::Model,
    pr: &pull_request::Model,
    ci: &PipelineCi<'_>,
) -> Result<MergeGroupState> {
    let source = super::fork_source::resolve(db, pr).await?;
    if matches!(source, super::fork_source::Source::Unavailable) {
        return Ok(
            if finish_entry(
                db,
                repo_root,
                entry,
                "failed",
                Some(super::fork_source::UNAVAILABLE.to_string()),
            )
            .await?
            {
                MergeGroupState::Failed
            } else {
                MergeGroupState::Abandoned
            },
        );
    }
    let Some(head_sha) = pr.head_sha.clone() else {
        return fail_entry(db, repo_root, entry, NO_HEAD.to_string()).await;
    };
    if !super::ci::fork_head_ci_is_approved(db, repository, pr, &head_sha).await? {
        return Ok(if finish_entry(
            db,
            repo_root,
            entry,
            "failed",
            Some("this fork head needs CI approval from a current maintainer before it can enter the merge group".to_string()),
        )
        .await?
        {
            MergeGroupState::Failed
        } else {
            MergeGroupState::Abandoned
        });
    }
    let repo_path = path_of(repo_root, place);
    let gateway = rg_git::cli_gateway::global_gateway()
        .as_ref()
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    // One policy object is shared by every direct subprocess phase. It is
    // immutable and owned through `Arc`, so moving work between blocking tasks
    // cannot accidentally rebuild a weaker invocation.
    let git = Arc::new(rg_git::invocation::local(gateway));
    let Some(base_sha) = base_tip(&repo_path, &pr.base_branch).await? else {
        return fail_entry(db, repo_root, entry, no_base(&pr.base_branch)).await;
    };
    if let super::fork_source::Source::Available(head_repo) = source {
        // The fork stays where it is as well: a commit that another repository under
        // its old name does not have says nothing of the fork.
        let head_place = match keep_storage_in_place(db, repo_root, head_repo.id).await {
            Err(error) if operation_lock::is_busy(&error) => {
                return Ok(MergeGroupState::ForkBusy(
                    crate::error::client_facing_message(&error).unwrap_or_default(),
                ))
            }
            kept => kept?,
        };
        let head_repo_path = path_of(repo_root, &head_place);
        let repo_path_for_fetch = repo_path.clone();
        let head_sha_for_fetch = head_sha.clone();
        let git_for_fetch = Arc::clone(&git);
        let fetch =
            crate::blocking::change_repository("fetching a merge-group fork head", move || {
                let output = git_for_fetch.run(
                    &[
                        "fetch",
                        &head_repo_path.to_string_lossy(),
                        &head_sha_for_fetch,
                    ],
                    Some(&repo_path_for_fetch),
                )?;
                let Err(error) = output.ensure_success() else {
                    return Ok(None);
                };
                // Only a fork that can be read and does not hold the commit is an
                // answer. A full disk or a lock may be over in a minute.
                let head_id = gix::ObjectId::from_hex(head_sha_for_fetch.as_bytes())?;
                let missing = rg_git::repository::open(&head_repo_path)
                    .is_ok_and(|fork| matches!(fork.try_find_object(head_id), Ok(None)));
                if missing {
                    Ok(Some(error))
                } else {
                    Err(error.context("fetching a merge-group fork head"))
                }
            });
        let missing = head_place.lock.scope(fetch).await?;
        if let Some(error) = missing {
            tracing::warn!(
                entry_id = entry.id,
                pr_id = entry.pr_id,
                repo_id = entry.repo_id,
                head_repo_id = head_repo.id,
                error = %format!("{error:#}"),
                "the fork of a queued pull request does not have its head commit"
            );
            return fail_entry(
                db,
                repo_root,
                entry,
                "the head commit is not in the fork any more; push to its branch and enqueue the \
                 pull request again"
                    .to_string(),
            )
            .await;
        }
    }

    if entry.merge_group_base_sha.as_deref() == Some(&base_sha)
        && entry.merge_group_head_sha.as_deref() == Some(&head_sha)
    {
        if let Some(pipeline_id) = entry.merge_group_pipeline_id {
            let pipeline = rg_db::ops::pipeline_ops::get_pipeline(db, pipeline_id)
                .await?
                .context("merge-group pipeline not found")?;
            let group = Verified { base_sha, head_sha };
            return merge_group_state(db, repo_root, entry, &pipeline, group).await;
        }
    }

    // What CI is about to answer is "may this ship?", so the candidate it
    // answers about has to be built by the operation this entry will actually be
    // merged with: `entry.strategy`, the very value `process_repository_into`
    // reads a few lines later to call `service::merge_pr` (card_1a416b30dc15).
    let strategy = MergeStrategy::parse(&entry.strategy)?;
    // The row id is stable across re-enqueues. Include its monotonic attempt in
    // the commit itself so two attempts created within the same wall-clock
    // second still get different group SHAs; compare-and-delete cleanup can
    // then never mistake the newer attempt's ref for the older one.
    let message = format!(
        "Merge queue group for PR #{} (attempt {})",
        pr.number, entry.attempt_number
    );
    // `commit-tree` hashes the author/committer timestamps, so leaving them to
    // "now" gives a different `group_sha` on every pass — and the recovery below
    // is keyed on that SHA being stable. The entry's own `created_at` is the
    // natural pin: constant while the entry is queued. Re-enqueue resets it,
    // while the attempt number in the message above remains the definitive
    // discriminator even if two attempts land in the same second. Git's
    // internal date format (`<unix ts> <offset>`) is used rather than RFC 3339
    // because it is the one form git parses without a locale- or
    // precision-dependent guess.
    let commit_date = format!("{} +0000", entry.created_at.timestamp());
    let repo_path_for_build = repo_path.clone();
    let base_sha_for_build = base_sha.clone();
    let head_sha_for_build = head_sha.clone();
    let git_for_build = Arc::clone(&git);
    let group_sha =
        crate::blocking::change_repository("building the merge-group commit", move || {
            let tree_sha = match merge_group_tree(
                gateway,
                &repo_path_for_build,
                strategy,
                &base_sha_for_build,
                &head_sha_for_build,
            )? {
                MergeGroupTree::Ready(tree_sha) => tree_sha,
                MergeGroupTree::Conflict(conflict) => {
                    return Ok(MergeGroupBuild::Conflict(conflict));
                }
            };
            let output = git_for_build.run_with_env(
                &[
                    "commit-tree",
                    &tree_sha,
                    "-p",
                    &base_sha_for_build,
                    "-p",
                    &head_sha_for_build,
                    "-m",
                    &message,
                ],
                Some(&repo_path_for_build),
                &[
                    ("GIT_AUTHOR_NAME", "Plombir Git Merge Queue"),
                    ("GIT_AUTHOR_EMAIL", "merge-queue@plombir-git.local"),
                    ("GIT_AUTHOR_DATE", commit_date.as_str()),
                    ("GIT_COMMITTER_NAME", "Plombir Git Merge Queue"),
                    ("GIT_COMMITTER_EMAIL", "merge-queue@plombir-git.local"),
                    ("GIT_COMMITTER_DATE", commit_date.as_str()),
                ],
            )?;
            output.ensure_success()?;
            Ok(MergeGroupBuild::Ready(
                output.stdout_str().trim().to_string(),
            ))
        })
        .await?;
    let group_sha = match group_sha {
        MergeGroupBuild::Ready(group_sha) => group_sha,
        MergeGroupBuild::Conflict(conflict) => {
            let reason = conflict.reason();
            conflict.log(entry);
            return fail_entry(db, repo_root, entry, reason.to_string()).await;
        }
    };
    let group_ref = format!("{GROUP_REF_PREFIX}{}", entry.id);

    // Reaching here with a different group commit than the entry recorded means
    // the PR's head (or its base) moved while it sat in the queue: the pipeline
    // the entry still names was asked about a merge that no longer exists.
    // Release it before the ref moves out from under it — the ref is stable per
    // entry, so a moment later `refs/merge-queue/{id}` points at the new group
    // commit while the old run is still marked active on it.
    let rebuilt = entry.merge_group_sha.as_deref() != Some(group_sha.as_str());
    if rebuilt && entry.merge_group_pipeline_id.is_some() {
        release_merge_group_pipeline(db, entry, "the merge group was rebuilt on a newer head")
            .await;
        // Stop the row naming a pipeline that has just been canceled. If the
        // trigger below fails, the next pass rebuilds from nothing rather than
        // adopting a dead run.
        if !merge_queue_ops::clear_merge_group(db, entry.id, entry.attempt_number).await? {
            return Ok(MergeGroupState::Abandoned);
        }
    }

    let repo_path_for_publish = repo_path.clone();
    let group_ref_for_publish = group_ref.clone();
    let group_sha_for_publish = group_sha.clone();
    let git_for_publish = Arc::clone(&git);
    let pending_ref =
        crate::blocking::change_repository("publishing the merge-group ref", move || {
            PendingMergeGroupRef::publish(
                git_for_publish,
                repo_path_for_publish,
                group_ref_for_publish,
                group_sha_for_publish,
            )
        })
        .await?;
    // No await can observe cancellation between receiving the guard and
    // disarming it. From here the existing queue cleanup owns the ref again.
    pending_ref.disarm();

    // Every other caller of the CI-config gate answers a `false` by *declining*
    // to create a pipeline; this one answers it with `Ready`, which goes
    // straight on to `claim` and `service::merge_pr`. So the fail-open bool —
    // "the repository could not be opened, call it no CI" — reads here as "no
    // CI is required, merge it", and the queue's whole promise is broken by a
    // repository the server could not look at (card_64dd8532326d). Ask the
    // checked form and let the pass fail instead, exactly as it does above for
    // a branch-protection rule that could not be read.
    let has_ci_config = ci
        .trigger
        .has_ci_config_checked_async(&repo_path, &group_sha)
        .await
        .with_context(|| {
            format!("merge queue: cannot tell whether merge group {group_sha} carries a CI config")
        })?;
    if !has_ci_config {
        if !queue_attempt_is_current(db, entry).await? {
            cleanup_merge_group_ref(db, repo_root, entry, Some(&group_sha)).await;
            return Ok(MergeGroupState::Abandoned);
        }
        return Ok(MergeGroupState::Ready(Verified { base_sha, head_sha }));
    }
    // The pipeline is created before the row that owns it, so the two can
    // disagree: when `set_merge_group` below fails, the entry keeps no trace of
    // a pipeline that is already running, and the pass after it used to build
    // another merge group and trigger another pipeline — one more per tick,
    // forever, because the merge condition reads a `merge_group_pipeline_id`
    // that never got written. The group SHA is deterministic, so that pipeline
    // is still findable: adopt it instead of triggering a second one
    // (card_55282a865b8e).
    let pipeline = match rg_db::ops::pipeline_ops::find_merge_group_pipeline(
        db,
        repository.id,
        &group_sha,
    )
    .await?
    {
        Some(existing) => {
            tracing::warn!(
                entry_id = entry.id,
                pipeline_id = existing.id,
                "adopting the merge-group pipeline already triggered for this group commit: the queue entry lost the row that owned it"
            );
            existing
        }
        None => {
            let triggered = ci
                .trigger
                .trigger_pipeline(crate::ci::TriggerPipelineParams {
                    by_hand: false,
                    db,
                    repo_root,
                    repo_path: &repo_path,
                    repo_id: repository.id,
                    commit_sha: &group_sha,
                    ref_name: &group_ref,
                    trigger_type: "merge_group",
                    event_action: None,
                    // `merge_group` shares the `on: pull_request` filter, and the
                    // ref above is the synthetic group ref — the branch the filter
                    // is about is the one the queue is merging into.
                    base_branch: Some(&pr.base_branch),
                    head_branch: None,
                    // The group commit is built fresh for this run; its first
                    // parent is the base branch tip, which is exactly the diff a
                    // `paths:` filter is asking about.
                    previous_sha: None,
                    inputs: None,
                    triggered_by: Some(entry.enqueued_by_id),
                    docker_enabled: ci.docker_enabled,
                    external_runners: ci.external_runners,
                    allow_host_runner: ci.allow_host_runner,
                    jwt_secret: ci.jwt_secret,
                    encryption_key: ci.encryption_key,
                    external_url: ci.external_url,
                    schedule: None,
                })
                .await;
            let pipeline_id = match triggered {
                Ok(pipeline_id) => pipeline_id,
                Err(error)
                    if error
                        .downcast_ref::<crate::ci::NoMatchingCiJobs>()
                        .is_some() =>
                {
                    tracing::info!(
                        entry_id = entry.id,
                        ref_name = %group_ref,
                        "CI config selected no jobs for this merge group"
                    );
                    return Ok(MergeGroupState::Ready(Verified { base_sha, head_sha }));
                }
                // Another pass has built the group of this entry anew. The entry is
                // that one's.
                Err(error) if error.is::<crate::ci::MergeGroupOutdated>() => {
                    tracing::info!(
                        entry_id = entry.id,
                        ref_name = %group_ref,
                        error = %format!("{error:#}"),
                        "another pass over the merge queue has taken this entry on"
                    );
                    return Ok(MergeGroupState::Abandoned);
                }
                Err(error) => {
                    return settle_refused_merge_group_config(
                        &crate::db::Db::new(db.clone(), ci.write_pool.unwrap_or(db).clone()),
                        repo_root,
                        entry,
                        &group_sha,
                        &group_ref,
                        &pr.base_branch,
                        error,
                    )
                    .await
                }
            };
            rg_db::ops::pipeline_ops::get_pipeline(db, pipeline_id)
                .await?
                .context("merge-group pipeline vanished right after it was triggered")?
        }
    };

    let attached = merge_queue_ops::set_merge_group(
        db,
        entry.id,
        entry.attempt_number,
        &group_sha,
        &base_sha,
        &head_sha,
        pipeline.id,
    )
    .await;
    match attached {
        Ok(true) => {}
        Ok(false) => {
            // A refusal now has two meanings. A terminal/recycled attempt owns
            // nothing from this invocation, so both its graph and its exact ref
            // publication are stale. A live attempt may instead already own the
            // graph another same-attempt producer won; in that case deleting the
            // shared ref would damage the winner, and adopting the same pipeline
            // is already the desired outcome.
            match merge_queue_ops::find_by_pr(db, entry.pr_id).await {
                Ok(Some(winner))
                    if winner.id == entry.id
                        && winner.attempt_number == entry.attempt_number
                        && matches!(winner.status.as_str(), "queued" | "running")
                        && winner.merge_group_pipeline_id.is_some() =>
                {
                    if winner.merge_group_pipeline_id != Some(pipeline.id) {
                        retire_losing_merge_group_pipeline(
                            db,
                            &repo_path,
                            entry,
                            &winner,
                            pipeline.id,
                            &group_sha,
                        )
                        .await;
                    }
                }
                Ok(_) => {
                    retire_unowned_merge_group_pipeline(
                        db,
                        repo_root,
                        entry,
                        pipeline.id,
                        &group_sha,
                        "the queue attempt ended before it could own the pipeline",
                    )
                    .await;
                }
                Err(error) => {
                    // The graph may already be the live row's winner. Canceling
                    // it without being able to read ownership would turn a DB
                    // read failure into destructive compensation. Preserve it
                    // and surface the read error instead of guessing.
                    tracing::warn!(
                        entry_id = entry.id,
                        attempt_number = entry.attempt_number,
                        pipeline_id = pipeline.id,
                        error = %format!("{error:#}"),
                        "merge-group ownership was refused but its winner could not be read; the graph was left intact"
                    );
                    return Err(error);
                }
            }
            return Ok(MergeGroupState::Abandoned);
        }
        Err(error) => {
            // A transient write failure is deliberately recoverable: as long as
            // this exact attempt is still queued, the deterministic group SHA
            // lets the next pass adopt the already-paid-for pipeline. If the
            // owner ended while the write failed, preserving the graph would
            // instead create the orphan this protocol is meant to prevent.
            let preserved_for_adoption = match queue_attempt_is_current(db, entry).await {
                Ok(true) => true,
                Ok(false) => {
                    retire_unowned_merge_group_pipeline(
                        db,
                        repo_root,
                        entry,
                        pipeline.id,
                        &group_sha,
                        "the queue attempt ended while pipeline ownership could not be recorded",
                    )
                    .await;
                    false
                }
                Err(reconcile_error) => {
                    tracing::warn!(
                        entry_id = entry.id,
                        attempt_number = entry.attempt_number,
                        pipeline_id = pipeline.id,
                        error = %format!("{reconcile_error:#}"),
                        "merge-group pipeline ownership could not be reconciled after the write failed; the graph was left for deterministic adoption"
                    );
                    true
                }
            };
            if preserved_for_adoption {
                // Deliberately no cancel here: the group SHA is stable, so the
                // next pass finds this graph and re-attempts the write.
                tracing::warn!(
                    entry_id = entry.id,
                    pipeline_id = pipeline.id,
                    error = %format!("{error:#}"),
                    "merge-queue entry could not record its merge-group pipeline; the next queue pass will adopt it"
                );
            } else {
                tracing::warn!(
                    entry_id = entry.id,
                    pipeline_id = pipeline.id,
                    error = %format!("{error:#}"),
                    "merge-group pipeline ownership write failed after its queue attempt ended; the published graph was retired"
                );
            }
            return Err(error);
        }
    }

    // The audit event is a side note of a state change that is now committed —
    // losing it must not unwind the ownership just written, or the entry is back
    // to owning nothing.
    if let Err(error) = rg_db::ops::pr_event_ops::record(
        db,
        repository.id,
        pr.id,
        None,
        "merge_group_created",
        None,
        serde_json::json!({"commit_sha": group_sha, "pipeline_id": pipeline.id}),
    )
    .await
    {
        tracing::warn!(
            entry_id = entry.id,
            pipeline_id = pipeline.id,
            error = %format!("{error:#}"),
            "failed to record the merge_group_created event"
        );
    }

    let group = Verified { base_sha, head_sha };
    merge_group_state(db, repo_root, entry, &pipeline, group).await
}

/// The queue's verdict on a merge-group pipeline — shared by the entry that
/// already owns one and the pass that has just created or adopted it, so an
/// adopted pipeline that already finished is not reported as pending.
async fn merge_group_state(
    db: &DatabaseConnection,
    repo_root: &Path,
    entry: &merge_queue_entry::Model,
    pipeline: &pipeline::Model,
    group: Verified,
) -> Result<MergeGroupState> {
    // A pipeline of an older server is a `success` with every job of it skipped.
    let checked_nothing = pipeline.status == "skipped"
        || pipeline.status == "success"
            && rg_db::ops::pipeline_ops::every_job_was_skipped(db, pipeline.id).await?;
    if checked_nothing {
        let reason = format!(
            "every job of merge-group pipeline #{} was skipped, so nothing has checked the merge; \
             let a job run for the `merge_group` event, then enqueue the pull request again",
            pipeline.id
        );
        return fail_entry(db, repo_root, entry, reason).await;
    }
    Ok(match pipeline.status.as_str() {
        "success" => MergeGroupState::Ready(group),
        "failed" | "canceled" => {
            if !finish_entry(
                db,
                repo_root,
                entry,
                "failed",
                Some(format!(
                    "merge-group pipeline #{} is {}",
                    pipeline.id, pipeline.status
                )),
            )
            .await?
            {
                MergeGroupState::Abandoned
            } else {
                MergeGroupState::Failed
            }
        }
        status if rg_db::ops::pipeline_concurrency_ops::is_a_lost_group(db, pipeline).await? => {
            let reason = format!(
                "a job of merge-group pipeline #{} has failed, and the rest of it is {status}",
                pipeline.id
            );
            if finish_entry(db, repo_root, entry, "failed", Some(reason)).await? {
                MergeGroupState::Failed
            } else {
                MergeGroupState::Abandoned
            }
        }
        status => {
            MergeGroupState::Waiting(format!("merge-group pipeline #{} is {status}", pipeline.id))
        }
    })
}

pub async fn process_for_head_commit_with_ci(
    db: &DatabaseConnection,
    repo_root: &Path,
    source_repo_id: i64,
    commit_sha: &str,
    ci: &PipelineCi<'_>,
) -> MergeQueueRun<Vec<MergeQueueProcessResult>> {
    process_for_head_commit_inner(db, repo_root, source_repo_id, commit_sha, ci).await
}

async fn process_for_head_commit_inner(
    db: &DatabaseConnection,
    repo_root: &Path,
    source_repo_id: i64,
    commit_sha: &str,
    ci: &PipelineCi<'_>,
) -> MergeQueueRun<Vec<MergeQueueProcessResult>> {
    let mut done = Vec::new();
    let error =
        process_for_head_commit_into(db, repo_root, source_repo_id, commit_sha, ci, &mut done)
            .await
            .err();
    MergeQueueRun { done, error }
}

/// One commit can unblock queues in several repositories, and each pass merges.
/// A repository whose pass fails must not take the passes before it down with
/// it, so every pass — including the failing one's own partial result — is
/// pushed into `results` before the error travels on (card_94dbd5fd4bce).
async fn process_for_head_commit_into(
    db: &DatabaseConnection,
    repo_root: &Path,
    source_repo_id: i64,
    commit_sha: &str,
    ci: &PipelineCi<'_>,
    results: &mut Vec<MergeQueueProcessResult>,
) -> Result<()> {
    if let Some(entry) =
        merge_queue_ops::find_by_merge_group_sha(db, source_repo_id, commit_sha).await?
    {
        let repository = repository::Entity::find_by_id(entry.repo_id)
            .one(db)
            .await?
            .context("merge-group repository not found")?;
        let run = process_repository_with_ci(db, repo_root, &repository, ci).await;
        results.push(run.done);
        return match run.error {
            Some(error) => Err(error),
            None => Ok(()),
        };
    }
    let prs = pull_request_ops::list_open_for_head_commit(db, source_repo_id, commit_sha).await?;
    let mut seen = HashSet::new();
    for pr in prs {
        if !seen.insert(pr.repo_id) {
            continue;
        }
        let repository = repository::Entity::find_by_id(pr.repo_id)
            .one(db)
            .await?
            .context("merge-queue repository not found")?;
        let run = process_repository_with_ci(db, repo_root, &repository, ci).await;
        results.push(run.done);
        if let Some(error) = run.error {
            return Err(error);
        }
    }
    Ok(())
}

/// Deleting the merge-group ref is best-effort, so its failures never reach a
/// caller — the log line is the only channel an operator has, and these tests
/// hold every failure branch to producing one (card_75646d7b017b).
#[cfg(test)]
mod bounded {
    use super::*;

    /// A pass that must end: one that goes round in circles fails its test
    /// instead of keeping a processor busy until somebody looks.
    pub(super) async fn process_repository_with_ci(
        db: &DatabaseConnection,
        repo_root: &Path,
        repository: &repository::Model,
        ci: &PipelineCi<'_>,
    ) -> MergeQueueRun<MergeQueueProcessResult> {
        let pass = super::process_repository_with_ci(db, repo_root, repository, ci);
        tokio::time::timeout(std::time::Duration::from_secs(30), pass)
            .await
            .expect("the pass goes round in circles")
    }
}

#[cfg(test)]
mod merge_group_ref_cleanup_tests {
    use super::*;
    use sea_orm::{ActiveModelTrait, ConnectionTrait, NotSet};
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    pub(super) struct CapturedLogs(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for CapturedLogs {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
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

    impl CapturedLogs {
        pub(super) fn rendered(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
        }
    }

    /// `set_default` is thread-local and `#[tokio::test]` runs on the current
    /// thread, so the guard covers the awaits too.
    pub(super) fn capture_warnings() -> (CapturedLogs, tracing::subscriber::DefaultGuard) {
        let logs = CapturedLogs::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(logs.clone())
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .finish();
        let guard = tracing::subscriber::set_default(subscriber);
        (logs, guard)
    }

    pub(super) async fn setup_db() -> DatabaseConnection {
        let mut options = sea_orm::ConnectOptions::new("sqlite::memory:");
        options.max_connections(1);
        let db = sea_orm::Database::connect(options)
            .await
            .expect("connect in-memory database");
        rg_db::run_migrations(&db).await.expect("run migrations");
        db
    }

    pub(super) struct Fixture {
        pub(super) db: DatabaseConnection,
        pub(super) sandbox: tempfile::TempDir,
        pub(super) repo_root: std::path::PathBuf,
        pub(super) owner: rg_db::entities::user::Model,
        pub(super) repository: repository::Model,
        pub(super) pr: pull_request::Model,
        pub(super) entry: merge_queue_entry::Model,
    }

    /// A repository with a real bare git repo on disk, a PR, and a queued entry.
    /// Individual tests publish the ref so they can exercise the
    /// partial-publication cleanup path as well.
    pub(super) async fn fixture(name: &str) -> Fixture {
        let db = setup_db().await;
        let owner = rg_db::ops::user_ops::create_user(
            &db,
            &format!("{name}-owner"),
            &format!("{name}@example.invalid"),
            "unused",
            "Queue Owner",
        )
        .await
        .expect("create owner");
        let sandbox = tempfile::tempdir().expect("create sandbox");
        let repo_root = sandbox.path().join("repos");
        let repository =
            crate::repo::service::create_repo(&db, owner.id, name, None, false, &repo_root, None)
                .await
                .expect("create repository");
        let now = Utc::now();
        let pr = pull_request::ActiveModel {
            id: NotSet,
            repo_id: Set(repository.id),
            number: Set(1),
            title: Set("queued".into()),
            body: Set(None),
            state: Set("open".into()),
            is_draft: Set(false),
            auto_merge_enabled: Set(false),
            auto_merge_strategy: Set(None),
            auto_merge_enabled_by_id: Set(None),
            auto_merge_enabled_at: Set(None),
            author_id: Set(owner.id),
            reviewer_id: Set(None),
            head_branch: Set("feature".into()),
            base_branch: Set("main".into()),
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
            original_author: NotSet,
            original_author_id: NotSet,
            original_service: NotSet,
            closing_issues: sea_orm::NotSet,
        }
        .insert(&db)
        .await
        .expect("create pull request");
        let entry = merge_queue_ops::enqueue(&db, repository.id, pr.id, owner.id, "merge")
            .await
            .expect("enqueue")
            .expect("the fixture repository and pull request remain live");
        Fixture {
            db,
            sandbox,
            repo_root,
            owner,
            repository,
            pr,
            entry,
        }
    }

    /// The repository of the fixture, kept where it is.
    pub(super) async fn in_place(fixture: &Fixture) -> StorageInPlace {
        keep_storage_in_place(&fixture.db, &fixture.repo_root, fixture.repository.id)
            .await
            .expect("keep the repository in place")
    }

    /// A pass that must have reached its end. The queue reports the failure
    /// beside the work now, so "no failure" is asserted rather than assumed by
    /// an `.expect()` on a `Result` that no longer exists.
    pub(super) fn completed<T>(run: MergeQueueRun<T>, expectation: &str) -> T {
        match run.error {
            None => run.done,
            Some(error) => panic!("{expectation}: {error:#}"),
        }
    }

    pub(super) fn git() -> &'static rg_git::cli_gateway::GitCommandGateway {
        rg_git::cli_gateway::global_gateway()
            .as_ref()
            .expect("git gateway")
    }

    /// Point the entry's group ref at a real commit, so a successful delete is
    /// distinguishable from a delete that had nothing to do.
    fn create_group_ref(fixture: &Fixture) -> String {
        let repo_path = fixture.repo_root.join(format!(
            "{}/{}.git",
            fixture.owner.username, fixture.repository.name
        ));
        // `hash-object` over an empty file yields the empty tree without needing
        // a working copy or stdin; `commit-tree` then gives a real commit.
        let empty = fixture.sandbox.path().join("empty");
        std::fs::write(&empty, b"").expect("write empty file");
        let tree = git()
            .run(
                &["hash-object", "-w", "-t", "tree", &empty.to_string_lossy()],
                Some(&repo_path),
            )
            .expect("hash empty tree");
        tree.ensure_success().expect("hash empty tree");
        let tree = tree.stdout_str().trim().to_string();
        let commit = git()
            .run_with_env(
                &["commit-tree", &tree, "-m", "group"],
                Some(&repo_path),
                &[
                    ("GIT_AUTHOR_NAME", "Queue"),
                    ("GIT_AUTHOR_EMAIL", "queue@example.invalid"),
                    ("GIT_COMMITTER_NAME", "Queue"),
                    ("GIT_COMMITTER_EMAIL", "queue@example.invalid"),
                ],
            )
            .expect("commit-tree");
        commit.ensure_success().expect("commit-tree");
        let commit = commit.stdout_str().trim().to_string();
        let group_ref = format!("refs/merge-queue/{}", fixture.entry.id);
        git()
            .run(&["update-ref", &group_ref, &commit], Some(&repo_path))
            .expect("create group ref")
            .ensure_success()
            .expect("create group ref");
        group_ref
    }

    fn ref_exists(fixture: &Fixture, group_ref: &str) -> bool {
        let repo_path = fixture.repo_root.join(format!(
            "{}/{}.git",
            fixture.owner.username, fixture.repository.name
        ));
        git()
            .run(&["rev-parse", "--verify", group_ref], Some(&repo_path))
            .expect("rev-parse")
            .success()
    }

    fn ref_target(fixture: &Fixture, group_ref: &str) -> Option<String> {
        let repo_path = fixture.repo_root.join(format!(
            "{}/{}.git",
            fixture.owner.username, fixture.repository.name
        ));
        let output = git()
            .run(
                &["rev-parse", "--verify", "--quiet", group_ref],
                Some(&repo_path),
            )
            .expect("rev-parse");
        output
            .success()
            .then(|| output.stdout_str().trim().to_string())
    }

    /// Cancellation may drop the result of `spawn_blocking` after its closure
    /// published the ref. The returned guard must remove that exact publication
    /// without touching a later producer's replacement.
    #[tokio::test]
    async fn a_dropped_pending_publication_deletes_only_its_own_ref() {
        let fixture = fixture("cancelled-publication").await;
        let group_ref = create_group_ref(&fixture);
        let published_sha = ref_target(&fixture, &group_ref).expect("fixture ref exists");
        let repo_path = fixture.repo_root.join(format!(
            "{}/{}.git",
            fixture.owner.username, fixture.repository.name
        ));

        let pending = PendingMergeGroupRef::publish(
            Arc::new(rg_git::invocation::local(git())),
            repo_path.clone(),
            group_ref.clone(),
            published_sha.clone(),
        )
        .expect("publish guarded ref");
        drop(pending);
        assert_eq!(
            ref_target(&fixture, &group_ref),
            None,
            "a cancelled blocking result left its publication behind"
        );

        let tree = git()
            .run(
                &["rev-parse", &format!("{published_sha}^{{tree}}")],
                Some(&repo_path),
            )
            .expect("resolve tree");
        tree.ensure_success().expect("resolve tree");
        let tree = tree.stdout_str().trim().to_string();
        let newer = git()
            .run_with_env(
                &[
                    "commit-tree",
                    &tree,
                    "-p",
                    &published_sha,
                    "-m",
                    "newer publication",
                ],
                Some(&repo_path),
                &[
                    ("GIT_AUTHOR_NAME", "Queue"),
                    ("GIT_AUTHOR_EMAIL", "queue@example.invalid"),
                    ("GIT_COMMITTER_NAME", "Queue"),
                    ("GIT_COMMITTER_EMAIL", "queue@example.invalid"),
                ],
            )
            .expect("create newer commit");
        newer.ensure_success().expect("create newer commit");
        let newer_sha = newer.stdout_str().trim().to_string();

        let pending = PendingMergeGroupRef::publish(
            Arc::new(rg_git::invocation::local(git())),
            repo_path.clone(),
            group_ref.clone(),
            published_sha.clone(),
        )
        .expect("republish guarded ref");
        git()
            .run(
                &["update-ref", &group_ref, &newer_sha, &published_sha],
                Some(&repo_path),
            )
            .expect("replace guarded ref")
            .ensure_success()
            .expect("replace guarded ref");
        drop(pending);
        assert_eq!(
            ref_target(&fixture, &group_ref).as_deref(),
            Some(newer_sha.as_str()),
            "the cancelled producer deleted a later publication"
        );
    }

    #[tokio::test]
    async fn the_happy_path_deletes_the_ref_and_says_nothing() {
        let fixture = fixture("clean-delete").await;
        let group_ref = create_group_ref(&fixture);
        assert!(ref_exists(&fixture, &group_ref), "fixture ref was created");

        let (logs, _guard) = capture_warnings();
        cleanup_merge_group_ref(&fixture.db, &fixture.repo_root, &fixture.entry, None).await;

        assert!(!ref_exists(&fixture, &group_ref), "the ref is gone");
        assert!(logs.rendered().is_empty(), "{}", logs.rendered());
    }

    /// card_884d819fc51b: the cleanup used to skip on `merge_group_sha IS NULL`,
    /// and the ref is created several statements before that column is written.
    ///
    /// A repository with no CI config takes the `has_ci_config` early return in
    /// `ensure_merge_group_ci` — after `update-ref`, before `set_merge_group` —
    /// so the column stayed NULL on an entry that owned a ref, and the cleanup
    /// declined on every terminal path. One `refs/merge-queue/*` per queue
    /// entry, forever, each one advertised to every client and each one keeping
    /// its group commit alive against `gc`.
    ///
    /// Driven through `cancel`, not the helper: the point is that a real
    /// terminal path leaves nothing behind.
    #[tokio::test]
    async fn a_ref_whose_entry_never_recorded_a_group_sha_is_still_deleted() {
        let fixture = fixture("no-ci-config").await;
        let group_ref = create_group_ref(&fixture);
        // Put the entry back in the state `ensure_merge_group_ci` leaves it in
        // when the repository has no CI config: ref on disk, column unset.
        fixture
            .db
            .execute_unprepared(&format!(
                "UPDATE merge_queue_entries SET merge_group_sha = NULL WHERE id = {}",
                fixture.entry.id
            ))
            .await
            .expect("clear the recorded group sha");
        assert!(
            merge_queue_ops::find_by_pr(&fixture.db, fixture.pr.id)
                .await
                .expect("read entry")
                .expect("entry exists")
                .merge_group_sha
                .is_none(),
            "the fixture must reproduce the unset column"
        );

        let (logs, _guard) = capture_warnings();
        let outcome = cancel(
            &fixture.db,
            &fixture.repo_root,
            &fixture.pr,
            fixture.owner.id,
        )
        .await
        .expect("cancel succeeds");

        assert_eq!(outcome, CancelOutcome::Canceled);
        assert!(
            !ref_exists(&fixture, &group_ref),
            "the ref is deleted by its own existence, not by a column that no \
             longer means it exists"
        );
        assert!(logs.rendered().is_empty(), "{}", logs.rendered());
    }

    /// The other half: an entry that never created a ref must stay quiet.
    ///
    /// Dropping the column gate means `update-ref -d` now runs on every
    /// terminal path. It is idempotent and exits 0 on a ref that is not there,
    /// so the no-op must not turn into a warning an operator would chase.
    #[tokio::test]
    async fn an_entry_that_never_created_a_ref_deletes_nothing_and_warns_about_nothing() {
        let fixture = fixture("never-created").await;
        let group_ref = format!("refs/merge-queue/{}", fixture.entry.id);
        assert!(
            !ref_exists(&fixture, &group_ref),
            "the fixture must start with no ref"
        );

        let (logs, _guard) = capture_warnings();
        cleanup_merge_group_ref(&fixture.db, &fixture.repo_root, &fixture.entry, None).await;

        assert!(!ref_exists(&fixture, &group_ref));
        assert!(
            logs.rendered().is_empty(),
            "deleting an absent ref is a no-op, not something to report: {}",
            logs.rendered()
        );
    }

    #[tokio::test]
    async fn a_broken_queue_lookup_is_not_mistaken_for_an_absent_entry() {
        let fixture = fixture("broken-lookup").await;
        let group_ref = create_group_ref(&fixture);
        fixture
            .db
            .execute_unprepared("DROP TABLE merge_queue_entries")
            .await
            .expect("drop the queue table");

        let (logs, _guard) = capture_warnings();
        cleanup_merge_group_ref(&fixture.db, &fixture.repo_root, &fixture.entry, None).await;

        let rendered = logs.rendered();
        assert!(rendered.contains(STALE_REF), "{rendered}");
        assert!(
            rendered.contains(&format!("pr_id={}", fixture.pr.id)),
            "{rendered}"
        );
        // The cause chain, not just the outer context.
        assert!(rendered.contains("no such table"), "{rendered}");
        assert!(
            ref_exists(&fixture, &group_ref),
            "the ref really is the one left behind"
        );
    }

    /// The namespace failure is reached through the public entry point, because
    /// the point of best-effort cleanup is that the caller still hears success.
    #[tokio::test]
    async fn an_unresolvable_namespace_is_logged_without_failing_the_cancel() {
        let fixture = fixture("broken-namespace").await;
        // The namespace is derived from the owner account; an owner that cannot
        // be read is the failure, and pointing the row at a missing id gives
        // it without deleting rows the queue entry itself hangs off.
        fixture
            .db
            .execute_unprepared(&format!(
                "PRAGMA foreign_keys = OFF; UPDATE repositories SET owner_id = {}",
                i64::MAX
            ))
            .await
            .expect("point the repository at a missing owner");

        let (logs, _guard) = capture_warnings();
        let outcome = cancel(
            &fixture.db,
            &fixture.repo_root,
            &fixture.pr,
            fixture.owner.id,
        )
        .await
        .expect("cancel still succeeds");

        assert_eq!(
            outcome,
            CancelOutcome::Canceled,
            "the queue entry was canceled"
        );
        let rendered = logs.rendered();
        assert!(rendered.contains(STALE_REF), "{rendered}");
        assert!(
            rendered.contains(&format!("entry_id={}", fixture.entry.id)),
            "{rendered}"
        );
        assert!(
            rendered.contains("repository owner not found"),
            "{rendered}"
        );
    }

    #[tokio::test]
    async fn a_git_delete_that_fails_is_logged_with_its_stderr() {
        let fixture = fixture("broken-git").await;
        // A repo root that holds no repository: `git -C` cannot even enter it,
        // which is the shape of a storage mount that went away.
        let missing_root = fixture.sandbox.path().join("vanished");

        let (logs, _guard) = capture_warnings();
        cleanup_merge_group_ref(&fixture.db, &missing_root, &fixture.entry, None).await;

        let rendered = logs.rendered();
        assert!(rendered.contains(STALE_REF), "{rendered}");
        assert!(
            rendered.contains(&format!("refs/merge-queue/{}", fixture.entry.id)),
            "{rendered}"
        );
        assert!(rendered.contains("stderr="), "{rendered}");
    }

    /// A rename under way: the directory is where the row will say it is.
    #[tokio::test]
    async fn the_ref_is_deleted_where_a_rename_under_way_leaves_the_repository() {
        let mut fixture = fixture("moving-ref").await;
        let group_ref = create_group_ref(&fixture);
        let moving = Moving::begin(&fixture).await;

        let (logs, _guard) = capture_warnings();
        let canceled = cancel(
            &fixture.db,
            &fixture.repo_root,
            &fixture.pr,
            fixture.owner.id,
        );
        let (canceled, ()) = tokio::join!(canceled, async {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            moving.end(&fixture).await;
        });

        assert_eq!(canceled.expect("cancel succeeds"), CancelOutcome::Canceled);
        assert!(logs.rendered().is_empty(), "{}", logs.rendered());
        fixture.repository.name = Moving::TO.into();
        assert!(!ref_exists(&fixture, &group_ref), "the ref was left behind");
    }

    /// A rename of the fixture's repository that has moved the directory only.
    pub(super) struct Moving(operation_lock::OperationLock);

    impl Moving {
        pub(super) const TO: &'static str = "moved";

        pub(super) async fn begin(fixture: &Fixture) -> Self {
            let id = fixture.repository.id;
            let lock = operation_lock::take(&fixture.repo_root, Subject::Repository(id))
                .await
                .expect("have the repository alone");
            let namespace = fixture.repo_root.join(&fixture.owner.username);
            let from = namespace.join(format!("{}.git", fixture.repository.name));
            std::fs::rename(from, namespace.join(format!("{}.git", Self::TO)))
                .expect("move the directory");
            Self(lock)
        }

        pub(super) async fn end(self, fixture: &Fixture) {
            let renamed = repository::ActiveModel {
                id: Set(fixture.repository.id),
                name: Set(Self::TO.into()),
                ..Default::default()
            };
            renamed
                .update(&fixture.db)
                .await
                .expect("say so in the row");
            drop(self.0);
        }
    }

    /// `finish_entry` reads the repository itself, and that read used to be
    /// swallowed by the same `if let Ok(Some(..))` shape.
    #[tokio::test]
    async fn a_finish_whose_repository_row_vanished_still_reports_the_stale_ref() {
        let fixture = fixture("vanished-repo").await;
        // The row has to go without taking the queue entry and the event rows
        // with it, so the deletion is done with the constraint lifted — what is
        // being tested is the reader's reaction to a missing row, not sqlite's.
        // The pool holds a single connection, so the pragma covers the test.
        fixture
            .db
            .execute_unprepared("PRAGMA foreign_keys = OFF")
            .await
            .expect("lift the foreign keys");
        rg_db::entities::repository::Entity::delete_by_id(fixture.repository.id)
            .exec(&fixture.db)
            .await
            .expect("delete the repository row");

        let (logs, _guard) = capture_warnings();
        assert!(finish_entry(
            &fixture.db,
            &fixture.repo_root,
            &fixture.entry,
            "failed",
            Some("test".into()),
        )
        .await
        .expect("finish still succeeds"));

        let rendered = logs.rendered();
        assert!(rendered.contains(STALE_REF), "{rendered}");
        assert!(
            rendered.contains(&format!("entry_id={}", fixture.entry.id)),
            "{rendered}"
        );
    }
}

/// card_1d7f511da1c8: what happens to a committed queue entry when the
/// merge-group workflow is one the engine refuses.
///
/// Driven through `process_repository_with_ci` — the function every producer
/// calls (`pulls::enqueue_merge_queue`, `reviews`, the post-push pass) — rather
/// than through the helper, because the defect was precisely that those three
/// producers disagreed about what the refusal meant, and only the shared entry
/// point can show they no longer do.
#[cfg(test)]
mod merge_group_config_refusal_tests {
    use super::bounded::process_repository_with_ci;
    use super::merge_group_ref_cleanup_tests::{completed, fixture, git, in_place, Fixture};
    use super::*;
    use crate::ci::CiTrigger;
    use sea_orm::ActiveModelTrait;

    /// The refusal a real engine raises for an unsupported workflow key. It
    /// names the file and the key, and that text is what has to survive.
    const REFUSAL: &str = "unsupported key `branch` in .gitea/workflows/merge-group.yml";

    /// A CI engine that refuses the configuration it is handed.
    struct RefusingMergeGroupCi;

    impl CiTrigger for RefusingMergeGroupCi {
        fn has_ci_config(&self, _repo_path: &Path, _commit_sha: &str) -> bool {
            true
        }

        fn has_workflow_for_event(&self, _query: crate::ci::WorkflowEventQuery<'_>) -> bool {
            true
        }

        fn trigger_pipeline<'a>(
            &'a self,
            _params: crate::ci::TriggerPipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<i64>> + Send + 'a>> {
            Box::pin(async { Err(crate::error::invalid_request(REFUSAL)) })
        }

        fn resume_pipeline<'a>(
            &'a self,
            _params: crate::ci::ResumePipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
            unreachable!("the test never resumes a pipeline")
        }
    }

    /// The other half of the discrimination: storage or Git gave out. Untyped,
    /// retryable, and not the author's mistake.
    struct BrokenStorageCi;

    impl CiTrigger for BrokenStorageCi {
        fn has_ci_config(&self, _repo_path: &Path, _commit_sha: &str) -> bool {
            true
        }

        fn has_workflow_for_event(&self, _query: crate::ci::WorkflowEventQuery<'_>) -> bool {
            true
        }

        fn trigger_pipeline<'a>(
            &'a self,
            _params: crate::ci::TriggerPipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<i64>> + Send + 'a>> {
            Box::pin(async {
                Err(anyhow::anyhow!(
                    "db: pipeline insert failed at /var/lib/plombir-git/db.sqlite"
                ))
            })
        }

        fn resume_pipeline<'a>(
            &'a self,
            _params: crate::ci::ResumePipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
            unreachable!("the test never resumes a pipeline")
        }
    }

    /// A valid native config whose `only:` selectors exclude the synthetic
    /// merge-group ref. This is neither a failed configuration nor a retryable
    /// infrastructure error: the queue has no check to wait for.
    struct NoMatchingJobsCi;

    impl CiTrigger for NoMatchingJobsCi {
        fn has_ci_config(&self, _repo_path: &Path, _commit_sha: &str) -> bool {
            true
        }

        fn has_workflow_for_event(&self, _query: crate::ci::WorkflowEventQuery<'_>) -> bool {
            true
        }

        fn trigger_pipeline<'a>(
            &'a self,
            _params: crate::ci::TriggerPipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<i64>> + Send + 'a>> {
            Box::pin(async {
                Err(anyhow::Error::new(crate::ci::NoMatchingCiJobs::new(
                    "refs/merge-queue/1",
                )))
            })
        }

        fn resume_pipeline<'a>(
            &'a self,
            _params: crate::ci::ResumePipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
            unreachable!("the test never resumes a pipeline")
        }
    }

    pub(super) fn ci(trigger: &dyn CiTrigger) -> PipelineCi<'_> {
        PipelineCi {
            trigger,
            write_pool: None,
            notifier: None,
            docker_enabled: false,
            external_runners: false,
            allow_host_runner: false,
            jwt_secret: None,
            encryption_key: None,
            external_url: None,
            storage_limits: Default::default(),
        }
    }

    pub(super) fn repo_path(fixture: &Fixture) -> std::path::PathBuf {
        fixture.repo_root.join(format!(
            "{}/{}.git",
            fixture.owner.username, fixture.repository.name
        ))
    }

    /// Give the fixture a real base branch and a head commit on top of it, so
    /// `ensure_merge_group_ci` gets as far as asking the engine for a pipeline.
    pub(super) async fn make_mergeable(fixture: &Fixture) {
        let repo_path = repo_path(fixture);
        let empty = fixture.sandbox.path().join("empty-tree-src");
        std::fs::write(&empty, b"").expect("write empty file");
        let tree = git()
            .run(
                &["hash-object", "-w", "-t", "tree", &empty.to_string_lossy()],
                Some(&repo_path),
            )
            .expect("hash empty tree");
        tree.ensure_success().expect("hash empty tree");
        let tree = tree.stdout_str().trim().to_string();

        let commit = |args: &[&str]| {
            let out = git()
                .run_with_env(
                    args,
                    Some(&repo_path),
                    &[
                        ("GIT_AUTHOR_NAME", "Queue"),
                        ("GIT_AUTHOR_EMAIL", "queue@example.invalid"),
                        ("GIT_AUTHOR_DATE", "1700000000 +0000"),
                        ("GIT_COMMITTER_NAME", "Queue"),
                        ("GIT_COMMITTER_EMAIL", "queue@example.invalid"),
                        ("GIT_COMMITTER_DATE", "1700000000 +0000"),
                    ],
                )
                .expect("commit-tree");
            out.ensure_success().expect("commit-tree");
            out.stdout_str().trim().to_string()
        };

        let base = commit(&["commit-tree", &tree, "-m", "base"]);
        git()
            .run(&["update-ref", "refs/heads/main", &base], Some(&repo_path))
            .expect("set base branch")
            .ensure_success()
            .expect("set base branch");
        let head = commit(&["commit-tree", &tree, "-p", &base, "-m", "head"]);

        let mut active: pull_request::ActiveModel = fixture.pr.clone().into();
        active.head_sha = Set(Some(head));
        active.update(&fixture.db).await.expect("set head sha");
    }

    /// The queue entry is already committed when the engine refuses, so the
    /// refusal has to settle it rather than escape. It used to leave through
    /// `?`: an enqueue answered `5xx` after a successful enqueue, a review or a
    /// post-push pass logged a warning and nothing else, and the entry sat
    /// there with no verdict for the next pass to rebuild and re-refuse.
    #[tokio::test]
    async fn a_refused_merge_group_workflow_settles_the_queue_entry_with_its_reason() {
        let fixture = fixture("refused-config").await;
        make_mergeable(&fixture).await;

        let result = completed(
            process_repository_with_ci(
                &fixture.db,
                &fixture.repo_root,
                &fixture.repository,
                &ci(&RefusingMergeGroupCi),
            )
            .await,
            "a configuration the repository owns is not a queue-run failure",
        );

        assert_eq!(
            result.failed,
            vec![fixture.pr.id],
            "the pass reports the PR as failed rather than propagating: {result:?}"
        );

        let entry = merge_queue_ops::find_by_pr(&fixture.db, fixture.pr.id)
            .await
            .expect("read entry")
            .expect("the entry is still there");
        assert_eq!(
            entry.status, "failed",
            "the attempt is settled, not waiting"
        );
        assert_eq!(
            entry.failure_reason.as_deref(),
            Some(REFUSAL),
            "the safe reason is durable on the entry the user is looking at"
        );

        // And the same record push and PR sync publish: a terminal run whose
        // job log names the workflow and the key.
        let (pipelines, _) = rg_db::ops::pipeline_ops::list_pipelines_by_repo_paginated(
            &fixture.db,
            fixture.repository.id,
            0,
            50,
        )
        .await
        .expect("list pipelines");
        let refused = pipelines
            .iter()
            .find(|pipeline| pipeline.trigger_type == "merge_group")
            .unwrap_or_else(|| panic!("no merge_group pipeline was published: {pipelines:?}"));
        assert_eq!(refused.status, "failed");
        // card_32422b3fdab1: the row carries the event context the producer was
        // holding, because `retry` takes it like any other and a merge-group run
        // shares the `on: pull_request` filter — retried without the branch the
        // queue merges into, it is judged against the default branch instead.
        assert_eq!(
            refused.base_branch.as_deref(),
            Some(fixture.pr.base_branch.as_str()),
            "the diagnostic row did not record the branch the queue was merging into"
        );
        assert_eq!(
            refused.previous_sha, None,
            "the group commit is built fresh for the run, so there is no previous revision to claim"
        );
        let jobs = rg_db::ops::pipeline_ops::list_jobs_by_pipeline(&fixture.db, refused.id)
            .await
            .expect("list jobs");
        let log = jobs
            .first()
            .and_then(|job| job.log.clone())
            .unwrap_or_default();
        assert!(
            log.contains(REFUSAL),
            "the run must carry the reason: {log}"
        );
    }

    /// Storage giving out is not a repository mistake: it stays retryable, it
    /// does not settle the entry, and its text — which names an operator path —
    /// never reaches the queue page.
    #[tokio::test]
    async fn an_infrastructure_failure_is_not_reported_as_a_configuration_mistake() {
        let fixture = fixture("broken-storage").await;
        make_mergeable(&fixture).await;

        let error = process_repository_with_ci(
            &fixture.db,
            &fixture.repo_root,
            &fixture.repository,
            &ci(&BrokenStorageCi),
        )
        .await
        .error
        .expect("an infrastructure failure is still the caller's to handle");
        assert!(
            format!("{error:#}").contains("pipeline insert failed"),
            "the operator keeps the real cause: {error:#}"
        );

        let entry = merge_queue_ops::find_by_pr(&fixture.db, fixture.pr.id)
            .await
            .expect("read entry")
            .expect("the entry is still there");
        assert_eq!(
            entry.status, "queued",
            "a retryable failure must not settle the attempt"
        );
        assert_eq!(
            entry.failure_reason, None,
            "an operator path must not be published as the author's mistake"
        );
    }

    #[tokio::test]
    async fn a_merge_group_with_no_selected_jobs_is_ready_without_a_pipeline() {
        let fixture = fixture("no-matching-jobs").await;
        make_mergeable(&fixture).await;

        let entry = merge_queue_ops::find_by_pr(&fixture.db, fixture.pr.id)
            .await
            .expect("read entry")
            .expect("entry exists");
        let pr = pull_request_ops::find_by_id(&fixture.db, fixture.pr.id)
            .await
            .expect("read pull request")
            .expect("pull request exists");
        let state = ensure_merge_group_ci(
            &fixture.db,
            &fixture.repo_root,
            &fixture.repository,
            &in_place(&fixture).await,
            &entry,
            &pr,
            &ci(&NoMatchingJobsCi),
        )
        .await
        .expect("a valid no-match outcome is not a queue-run failure");

        assert!(
            matches!(state, MergeGroupState::Ready(_)),
            "the queue must not wait for a pipeline the config deliberately omitted"
        );
        let (_, total) = rg_db::ops::pipeline_ops::list_pipelines_by_repo_paginated(
            &fixture.db,
            fixture.repository.id,
            0,
            50,
        )
        .await
        .expect("list pipelines");
        assert_eq!(total, 0, "no-match published a merge-group pipeline");
    }
}

/// card_1dc8db5f5eb3: the two state refusals at the top of [`enqueue`] used to
/// be bare `bail!`s, so `PUT .../merge-queue` answered `500` to a closed PR, to
/// a draft, and to a pull request addressed through the wrong repository —
/// while `/merge`, the other entrance to the same merge, already answered `409`
/// to the very same draft.
///
/// These assert the error *type* rather than a status code, because the type is
/// what the HTTP funnel classifies on: a message that happens to read right but
/// travels as a plain `anyhow::Error` is exactly the defect.
#[cfg(test)]
mod enqueue_state_refusal_tests {
    use super::merge_group_ref_cleanup_tests::fixture;
    use super::*;
    use sea_orm::ActiveModelTrait;

    async fn enqueued_events(db: &DatabaseConnection, pr_id: i64) -> u64 {
        use sea_orm::{ColumnTrait, PaginatorTrait, QueryFilter};
        rg_db::entities::pr_event::Entity::find()
            .filter(rg_db::entities::pr_event::Column::PrId.eq(pr_id))
            .filter(rg_db::entities::pr_event::Column::EventType.eq("merge_queue_enqueued"))
            .count(db)
            .await
            .expect("count merge-queue enqueue events")
    }

    #[tokio::test]
    async fn a_closed_pull_request_is_a_conflict_not_a_server_failure() {
        let fixture = fixture("queue-closed-state").await;
        let mut active: pull_request::ActiveModel = fixture.pr.clone().into();
        active.state = Set("closed".into());
        let pr = active.update(&fixture.db).await.expect("close the PR");

        let error = enqueue(
            &fixture.db,
            &fixture.repository,
            &pr,
            fixture.owner.id,
            MergeStrategy::Merge,
            pr.head_sha.as_deref(),
        )
        .await
        .expect_err("a closed pull request must not enter the queue");

        let conflict = error
            .downcast_ref::<crate::error::Conflict>()
            .unwrap_or_else(|| panic!("a closed PR must travel as Conflict, got: {error:#}"));
        assert!(
            conflict.message.contains("open pull request"),
            "the 409 body must name the state, got: {}",
            conflict.message
        );
        assert_eq!(
            enqueued_events(&fixture.db, pr.id).await,
            0,
            "the refused enqueue published merge_queue_enqueued anyway"
        );
    }

    #[tokio::test]
    async fn a_draft_pull_request_is_a_conflict_not_a_server_failure() {
        let fixture = fixture("queue-draft-state").await;
        let mut active: pull_request::ActiveModel = fixture.pr.clone().into();
        active.is_draft = Set(true);
        let pr = active.update(&fixture.db).await.expect("draft the PR");

        let error = enqueue(
            &fixture.db,
            &fixture.repository,
            &pr,
            fixture.owner.id,
            MergeStrategy::Merge,
            pr.head_sha.as_deref(),
        )
        .await
        .expect_err("a draft pull request must not enter the queue");

        let conflict = error
            .downcast_ref::<crate::error::Conflict>()
            .unwrap_or_else(|| panic!("a draft PR must travel as Conflict, got: {error:#}"));
        assert!(
            conflict.message.contains("draft"),
            "the 409 body must name the state, got: {}",
            conflict.message
        );
        assert_eq!(
            enqueued_events(&fixture.db, pr.id).await,
            0,
            "the refused enqueue published merge_queue_enqueued anyway"
        );
    }

    /// The third refusal is a different answer on purpose: the request is not
    /// waiting on a state change, the pull request just does not live in the
    /// repository it was addressed through. `404`, like the cascade branch
    /// further down the same function.
    #[tokio::test]
    async fn a_pull_request_from_another_repository_is_typed_absence() {
        let fixture = fixture("queue-foreign-repo").await;
        let other = crate::repo::service::create_repo(
            &fixture.db,
            fixture.owner.id,
            "queue-foreign-repo-other",
            None,
            false,
            &fixture.repo_root,
            None,
        )
        .await
        .expect("create the second repository");

        let error = enqueue(
            &fixture.db,
            &other,
            &fixture.pr,
            fixture.owner.id,
            MergeStrategy::Merge,
            fixture.pr.head_sha.as_deref(),
        )
        .await
        .expect_err("a foreign pull request must not enter this repository's queue");

        let not_found = error
            .downcast_ref::<crate::error::NotFound>()
            .unwrap_or_else(|| {
                panic!("a foreign pull request must travel as NotFound, got: {error:#}")
            });
        assert_eq!(not_found.resource, "pull request");
        assert!(
            error.downcast_ref::<crate::error::Conflict>().is_none(),
            "a foreign pull request is absence, not a state to wait out"
        );
    }
}

/// The queue's verdict on a merge group is shown to everyone who can see the
/// pull request: `finish_entry` stores it on the entry and records it as a PR
/// event, and the review timeline renders that event's body verbatim. These
/// tests hold the two halves apart — a conflict settles the attempt with fixed
/// text, a merge git could not run stays the caller's retryable error — and hold
/// git's own account of either to the operator log (card_3b467917ce10, H-05).
#[cfg(test)]
mod merge_group_conflict_reason_tests {
    use super::bounded::process_repository_with_ci;
    use super::merge_group_ref_cleanup_tests::{
        capture_warnings, completed, fixture, git, Fixture,
    };
    use super::*;
    use crate::ci::CiTrigger;
    use sea_orm::ActiveModelTrait;
    use std::io::Write;

    #[allow(dead_code)]
    mod rust_source {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/support/rust_source.rs"
        ));
    }

    /// The merge-tree gate runs before the queue asks about CI, so nothing here
    /// is ever reached — being asked at all would mean the group was built.
    struct UnusedCi;

    impl CiTrigger for UnusedCi {
        fn has_ci_config(&self, _repo_path: &Path, _commit_sha: &str) -> bool {
            unreachable!("the merge group never builds, so CI is never consulted")
        }

        fn has_workflow_for_event(&self, _query: crate::ci::WorkflowEventQuery<'_>) -> bool {
            unreachable!("the merge group never builds, so CI is never consulted")
        }

        fn trigger_pipeline<'a>(
            &'a self,
            _params: crate::ci::TriggerPipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<i64>> + Send + 'a>> {
            unreachable!("the merge group never builds, so CI is never consulted")
        }

        fn resume_pipeline<'a>(
            &'a self,
            _params: crate::ci::ResumePipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
            unreachable!("the merge group never builds, so CI is never consulted")
        }
    }

    fn ci(trigger: &dyn CiTrigger) -> PipelineCi<'_> {
        PipelineCi {
            trigger,
            write_pool: None,
            notifier: None,
            docker_enabled: false,
            external_runners: false,
            allow_host_runner: false,
            jwt_secret: None,
            encryption_key: None,
            external_url: None,
            storage_limits: Default::default(),
        }
    }

    fn repo_path(fixture: &Fixture) -> std::path::PathBuf {
        fixture.repo_root.join(format!(
            "{}/{}.git",
            fixture.owner.username, fixture.repository.name
        ))
    }

    /// A base branch and a PR head that changed the same line of the same file
    /// since their common ancestor — the shape `git merge-tree` answers with a
    /// content conflict.
    async fn make_conflicting(fixture: &Fixture) -> (String, String) {
        let repo_path = repo_path(fixture);
        let index = fixture.sandbox.path().join("conflict-index");
        let index_env = index.to_string_lossy().to_string();

        // A bare repository has no worktree to stage from, so each tree is built
        // by hand: hash the blob into the object store, place it in a scratch
        // index by object id, and write the tree out of that index.
        let tree_with = |content: &str, name: &str| {
            let source = fixture.sandbox.path().join(name);
            std::fs::write(&source, content).expect("write blob source");
            let blob = git()
                .run(
                    &["hash-object", "-w", &source.to_string_lossy()],
                    Some(&repo_path),
                )
                .expect("hash blob");
            blob.ensure_success().expect("hash blob");
            let blob = blob.stdout_str().trim().to_string();

            if let Err(error) = std::fs::remove_file(&index) {
                assert_eq!(
                    error.kind(),
                    std::io::ErrorKind::NotFound,
                    "clear the scratch index between trees: {error}"
                );
            }
            let cacheinfo = format!("100644,{blob},conflicted.txt");
            git()
                .run_with_env(
                    &["update-index", "--add", "--cacheinfo", &cacheinfo],
                    Some(&repo_path),
                    &[("GIT_INDEX_FILE", index_env.as_str())],
                )
                .expect("stage blob")
                .ensure_success()
                .expect("stage blob");
            let tree = git()
                .run_with_env(
                    &["write-tree"],
                    Some(&repo_path),
                    &[("GIT_INDEX_FILE", index_env.as_str())],
                )
                .expect("write tree");
            tree.ensure_success().expect("write tree");
            tree.stdout_str().trim().to_string()
        };

        let commit = |args: &[&str]| {
            let out = git()
                .run_with_env(
                    args,
                    Some(&repo_path),
                    &[
                        ("GIT_AUTHOR_NAME", "Queue"),
                        ("GIT_AUTHOR_EMAIL", "queue@example.invalid"),
                        ("GIT_AUTHOR_DATE", "1700000000 +0000"),
                        ("GIT_COMMITTER_NAME", "Queue"),
                        ("GIT_COMMITTER_EMAIL", "queue@example.invalid"),
                        ("GIT_COMMITTER_DATE", "1700000000 +0000"),
                    ],
                )
                .expect("commit-tree");
            out.ensure_success().expect("commit-tree");
            out.stdout_str().trim().to_string()
        };

        let root_tree = tree_with("one\ntwo\nthree\n", "root-blob");
        let base_tree = tree_with("one\nbase\nthree\n", "base-blob");
        let head_tree = tree_with("one\nhead\nthree\n", "head-blob");

        let root = commit(&["commit-tree", &root_tree, "-m", "root"]);
        let base = commit(&["commit-tree", &base_tree, "-p", &root, "-m", "base"]);
        let head = commit(&["commit-tree", &head_tree, "-p", &root, "-m", "head"]);

        git()
            .run(&["update-ref", "refs/heads/main", &base], Some(&repo_path))
            .expect("set base branch")
            .ensure_success()
            .expect("set base branch");

        let mut active: pull_request::ActiveModel = fixture.pr.clone().into();
        active.head_sha = Set(Some(head.clone()));
        active.update(&fixture.db).await.expect("set head sha");

        (base, head)
    }

    #[allow(dead_code)]
    mod repeated_tree {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/support/repeated_tree.rs"
        ));
    }

    /// card_827c94afd43c: git holds every path that both sides change. A merge of
    /// too many settles the attempt with the reason; an error would be tried
    /// again on every pass of the queue.
    #[tokio::test]
    async fn a_merge_group_of_too_many_paths_settles_with_the_reason() {
        let fixture = fixture("merge-group-many-paths").await;
        let sides = make_conflicting(&fixture).await;
        let repo_path = repo_path(&fixture);
        let [base, head] = [(sides.0, "ours"), (sides.1, "theirs")].map(|(side, text)| {
            let repo = rg_git::repository::open(&repo_path).expect("open the fixture");
            let blob = repo.write_blob(text).expect("a blob").detach();
            let tree = repeated_tree::large_tree(&repo, blob);
            let side = gix::ObjectId::from_hex(side.as_bytes()).expect("a commit");
            repeated_tree::commit_with(&repo, side, tree, false)
        });
        git()
            .run_or_bail(&["update-ref", "refs/heads/main", &base], Some(&repo_path))
            .expect("move the base branch");
        let mut active: pull_request::ActiveModel = fixture.pr.clone().into();
        active.head_sha = Set(Some(head));
        active.update(&fixture.db).await.expect("set head sha");

        let result = completed(
            process_repository_with_ci(
                &fixture.db,
                &fixture.repo_root,
                &fixture.repository,
                &ci(&UnusedCi),
            )
            .await,
            "a merge past the limit settles the attempt, it is not a queue-run failure",
        );
        assert_eq!(result.failed, vec![fixture.pr.id], "{result:?}");
        let entry = merge_queue_ops::find_by_pr(&fixture.db, fixture.pr.id)
            .await
            .expect("read entry")
            .expect("the entry is still there");
        assert_eq!(entry.status, "failed");
        let reason = entry.failure_reason.expect("a reason");
        assert!(reason.contains("too many files"), "{reason}");
    }

    /// Repository-local configuration is the placement the gateway's clean
    /// environment cannot remove. The queue must state its conflict-marker
    /// policy on the command line, or the same pair of commits produces a
    /// different candidate tree in two otherwise-identical repositories.
    #[tokio::test]
    async fn merge_tree_uses_plombir_git_conflict_style_not_the_repositorys() {
        let fixture = fixture("merge-group-owned-conflict-style").await;
        let (base, head) = make_conflicting(&fixture).await;
        let repo_path = repo_path(&fixture);

        let baseline = merge_tree_output(git(), &repo_path, &base, &head)
            .expect("build the baseline merge tree");
        assert!(
            !baseline.success(),
            "the fixture stopped producing the conflict whose marker style makes the probe bite"
        );
        let baseline_tree = merge_tree_object_id(&baseline.stdout_str())
            .expect("a conflicting merge still writes its candidate tree")
            .to_string();

        let mut config = std::fs::OpenOptions::new()
            .append(true)
            .open(repo_path.join("config"))
            .expect("open the served repository config");
        writeln!(config, "\n[merge]\n\tconflictStyle = diff3")
            .expect("plant the hostile repository setting");
        drop(config);

        let controlled = merge_tree_output(git(), &repo_path, &base, &head)
            .expect("build the merge tree under Plombir Git's policy");
        let controlled_stdout = controlled.stdout_str();
        let controlled_tree = merge_tree_object_id(&controlled_stdout)
            .expect("the controlled conflicting merge writes a candidate tree");
        assert_eq!(
            controlled_tree, baseline_tree,
            "repository-local `merge.conflictStyle` changed the tree rehearsed by the queue"
        );

        let repository_control = git()
            .run(
                &["merge-tree", "--write-tree", &base, &head],
                Some(&repo_path),
            )
            .expect("run the control without Plombir Git's local policy");
        let repository_stdout = repository_control.stdout_str();
        let repository_tree = merge_tree_object_id(&repository_stdout)
            .expect("the raw conflicting merge writes a candidate tree");
        assert_ne!(
            repository_tree, baseline_tree,
            "the planted `merge.conflictStyle = diff3` did not reach the raw control, so the probe would stay green with the bug"
        );
    }

    /// The queue tries a merge out with git, and the merge itself goes by the
    /// attributes of the branch it is made into, not by those of the default one.
    #[tokio::test]
    async fn merge_tree_goes_by_the_attributes_of_the_base_branch() {
        for on_target in [true, false] {
            let fixture = fixture("merge-group-attributes").await;
            let (base, head) = make_conflicting(&fixture).await;
            let repo_path = repo_path(&fixture);
            let repo = rg_git::repository::open(&repo_path).expect("open the fixture");
            // `*` whatever the file is called.
            let union = repo.write_blob("* merge=union\n").expect("a blob").detach();
            let with_union = |commit: &str| {
                let id = gix::ObjectId::from_hex(commit.as_bytes()).expect("a commit");
                let tree = repo
                    .find_commit(id)
                    .expect("a commit")
                    .tree()
                    .expect("a tree");
                let mut tree = gix::objs::Tree::from(tree.decode().expect("a tree"));
                tree.entries.push(gix::objs::tree::Entry {
                    mode: gix::objs::tree::EntryKind::Blob.into(),
                    filename: ".gitattributes".into(),
                    oid: union,
                });
                tree.entries.sort();
                let tree = repo.write_object(tree).expect("a tree").to_string();
                let args = ["commit-tree", &tree, "-p", commit, "-m", "union"];
                let who = [
                    ("GIT_AUTHOR_NAME", "Queue"),
                    ("GIT_AUTHOR_EMAIL", "queue@example.invalid"),
                    ("GIT_COMMITTER_NAME", "Queue"),
                    ("GIT_COMMITTER_EMAIL", "queue@example.invalid"),
                ];
                let made = git().run_with_env(&args, Some(&repo_path), &who);
                let made = made.expect("commit-tree");
                made.ensure_success().expect("commit-tree");
                made.stdout_str().trim().to_string()
            };
            let changed = with_union(&base);
            let (target, default) = if on_target {
                (&changed, &base)
            } else {
                (&base, &changed)
            };
            for args in [
                ["update-ref", "refs/heads/default", default],
                ["symbolic-ref", "HEAD", "refs/heads/default"],
            ] {
                git().run_or_bail(&args, Some(&repo_path)).expect("a ref");
            }

            let tree = merge_tree_candidate(git(), &repo_path, target, &head).expect("an answer");
            let is_ready = matches!(tree, MergeGroupTree::Ready(_));
            assert_eq!(is_ready, on_target);
        }
    }

    /// The behavioural probe above covers the invocation policy itself. This
    /// guard owns the production wiring: it reads only the non-test view, so the
    /// deliberately raw control in the test cannot satisfy it.
    #[test]
    fn merge_group_git_runs_under_plombir_git_repository_policy() {
        let source = include_str!("merge_queue.rs");

        assert_eq!(
            rust_source::production_function_call_sites(
                source,
                "merge_tree_candidate",
                &["merge_tree_output"]
            )
            .len(),
            1,
            "`merge_tree_candidate` no longer goes through the policy-owned merge-tree helper"
        );
        assert_eq!(
            rust_source::production_function_call_sites(
                source,
                "merge_tree_output",
                &["rg_git::invocation::local"]
            )
            .len(),
            1,
            "the merge-tree helper no longer states Plombir Git's repository policy"
        );
        assert!(
            rust_source::production_function_call_sites(
                source,
                "merge_tree_output",
                &["git.run", "git.run_with_env", "git.run_or_bail"]
            )
            .is_empty(),
            "the merge-tree helper runs straight off the gateway and reads `.git/config` again"
        );
        assert_eq!(
            rust_source::production_function_call_sites(
                source,
                "ensure_merge_group_ci",
                &["rg_git::invocation::local"]
            )
            .len(),
            1,
            "the direct merge-group ref steps no longer share Plombir Git's repository policy"
        );
        assert!(
            rust_source::production_function_call_sites(
                source,
                "ensure_merge_group_ci",
                &["gateway.run", "gateway.run_with_env", "gateway.run_or_bail"]
            )
            .is_empty(),
            "a direct merge-group ref step bypasses Plombir Git's repository policy"
        );
    }

    /// What the author is shown has to describe the state, not quote the
    /// command — this reason is the body of the `merge_queue_failed` event in
    /// the pull request's timeline.
    #[tokio::test]
    async fn a_conflicting_merge_group_settles_with_a_reason_carrying_no_git_output() {
        let fixture = fixture("merge-group-conflict").await;
        make_conflicting(&fixture).await;

        let (logs, guard) = capture_warnings();
        let result = completed(
            process_repository_with_ci(
                &fixture.db,
                &fixture.repo_root,
                &fixture.repository,
                &ci(&UnusedCi),
            )
            .await,
            "a conflicting merge group settles the attempt, it is not a queue-run failure",
        );
        drop(guard);

        assert_eq!(
            result.failed,
            vec![fixture.pr.id],
            "the pass reports the PR as failed: {result:?}"
        );

        let entry = merge_queue_ops::find_by_pr(&fixture.db, fixture.pr.id)
            .await
            .expect("read entry")
            .expect("the entry is still there");
        assert_eq!(
            entry.status, "failed",
            "the attempt is settled, not waiting"
        );
        let reason = entry
            .failure_reason
            .clone()
            .expect("the settled attempt carries a reason");
        assert_eq!(reason, MERGE_GROUP_CONFLICT_REASON);

        // Asserted again where the reader actually meets it: the timeline builds
        // its event body out of this record.
        let events = rg_db::ops::pr_event_ops::list_by_pr(&fixture.db, fixture.pr.id)
            .await
            .expect("list pull-request events");
        let failed = events
            .iter()
            .find(|event| event.event_type == "merge_queue_failed")
            .expect("the settled attempt was recorded as a pull-request event");
        assert_eq!(
            failed.body.as_deref(),
            Some(MERGE_GROUP_CONFLICT_REASON),
            "the timeline event body is git's output, not the queue's verdict"
        );

        for leak in [
            "CONFLICT (",
            "Auto-merging",
            "error:",
            "fatal:",
            "merge-tree:",
            "conflicted.txt",
            "100644",
        ] {
            assert!(
                !reason.contains(leak),
                "git's own output reached the pull request timeline through {leak:?}: {reason}"
            );
        }
        assert!(
            !reason.contains(&*fixture.repo_root.to_string_lossy()),
            "a server-side path reached the pull request timeline: {reason}"
        );

        // And the diagnostic is not lost — it is where an operator can read it.
        let rendered = logs.rendered();
        assert!(
            rendered.contains("CONFLICT (content)") && rendered.contains("conflicted.txt"),
            "git's account of the conflict must survive in the operator log: {rendered}"
        );
    }

    /// The other half. `git merge-tree` exits 1 for an argument it cannot merge
    /// exactly as it does for a real conflict, so a queue that reads the exit
    /// code alone tells the author their pull request conflicts when git in fact
    /// never merged anything.
    #[tokio::test]
    async fn a_merge_tree_that_never_ran_is_not_reported_as_a_conflict() {
        let fixture = fixture("merge-group-unmergeable").await;
        make_conflicting(&fixture).await;

        // A well-formed object id the repository does not have: git refuses it,
        // writes no tree, and still exits 1.
        let mut active: pull_request::ActiveModel = fixture.pr.clone().into();
        active.head_sha = Set(Some("0".repeat(40)));
        active
            .update(&fixture.db)
            .await
            .expect("point the PR at an absent head");

        let error = process_repository_with_ci(
            &fixture.db,
            &fixture.repo_root,
            &fixture.repository,
            &ci(&UnusedCi),
        )
        .await
        .error
        .expect("a merge git could not run is still the caller's to handle");
        assert!(
            format!("{error:#}").contains("not something we can merge"),
            "the operator keeps the real cause: {error:#}"
        );

        let entry = merge_queue_ops::find_by_pr(&fixture.db, fixture.pr.id)
            .await
            .expect("read entry")
            .expect("the entry is still there");
        assert_eq!(
            entry.status, "queued",
            "a merge that never ran is retryable and must not settle the attempt"
        );
        assert_eq!(
            entry.failure_reason, None,
            "the author must not be told their pull request conflicts when git never merged it"
        );
    }
}

/// A merge the queue could not perform ends up in the pull request's timeline:
/// `finish_entry` records the reason as the body of the `merge_queue_failed`
/// event, and the review timeline renders that body verbatim. These tests hold
/// the two halves of a failed `merge_pr` apart — a state the author can act on
/// keeps its own words, everything else settles with fixed text and leaves the
/// chain in the operator log (card_ff19d8130b49, H-05).
#[cfg(test)]
mod merge_failure_reason_tests {
    use super::bounded::process_repository_with_ci;
    use super::merge_group_config_refusal_tests::{ci, make_mergeable, repo_path};
    use super::merge_group_ref_cleanup_tests::{capture_warnings, completed, fixture};
    use super::*;
    use crate::ci::CiTrigger;
    use sea_orm::ActiveModelTrait;

    /// The merge group builds and needs no pipeline, so the queue goes straight
    /// on to the merge.
    struct NoCi;

    impl CiTrigger for NoCi {
        fn has_ci_config(&self, _repo_path: &Path, _commit_sha: &str) -> bool {
            false
        }

        fn has_workflow_for_event(&self, _query: crate::ci::WorkflowEventQuery<'_>) -> bool {
            unreachable!("a repository with no CI config is never asked about an event")
        }

        fn trigger_pipeline<'a>(
            &'a self,
            _params: crate::ci::TriggerPipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<i64>> + Send + 'a>> {
            unreachable!("a repository with no CI config triggers no pipeline")
        }

        fn resume_pipeline<'a>(
            &'a self,
            _params: crate::ci::ResumePipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
            unreachable!("the test never resumes a pipeline")
        }
    }

    /// Nothing is wrong with the merge group; the repository stops being
    /// readable between the group check and the merge itself.
    ///
    /// `has_ci_config` is the last question the queue asks before it claims the
    /// entry and calls `merge_pr`, which makes it the seam where a failure that
    /// belongs to the *merge* can be injected. Any of the class would do — a
    /// killed process, an unreadable object store, a volume that went away — and
    /// a repository directory that is gone is the one whose message carries a
    /// server-side absolute path.
    struct RepositoryVanishesBeforeTheMerge {
        repo_path: std::path::PathBuf,
    }

    impl CiTrigger for RepositoryVanishesBeforeTheMerge {
        fn has_ci_config(&self, _repo_path: &Path, _commit_sha: &str) -> bool {
            std::fs::remove_dir_all(&self.repo_path).expect("take the repository away");
            false
        }

        fn has_workflow_for_event(&self, _query: crate::ci::WorkflowEventQuery<'_>) -> bool {
            unreachable!("a repository with no CI config is never asked about an event")
        }

        fn trigger_pipeline<'a>(
            &'a self,
            _params: crate::ci::TriggerPipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<i64>> + Send + 'a>> {
            unreachable!("a repository with no CI config triggers no pipeline")
        }

        fn resume_pipeline<'a>(
            &'a self,
            _params: crate::ci::ResumePipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
            unreachable!("the test never resumes a pipeline")
        }
    }

    fn timeline_body(events: &[rg_db::entities::pr_event::Model]) -> Option<&str> {
        events
            .iter()
            .find(|event| event.event_type == "merge_queue_failed")
            .expect("the settled attempt was recorded as a pull-request event")
            .body
            .as_deref()
    }

    /// The failure is the server's, so what the author is shown must describe
    /// that and nothing else — this reason is the body of the
    /// `merge_queue_failed` event in the pull request's timeline.
    #[tokio::test]
    async fn a_merge_that_failed_inside_the_server_settles_with_a_reason_carrying_no_operator_detail(
    ) {
        let fixture = fixture("merge-failed-internally").await;
        make_mergeable(&fixture).await;
        let repo_path = repo_path(&fixture);

        let (logs, guard) = capture_warnings();
        let result = completed(
            process_repository_with_ci(
                &fixture.db,
                &fixture.repo_root,
                &fixture.repository,
                &ci(&RepositoryVanishesBeforeTheMerge {
                    repo_path: repo_path.clone(),
                }),
            )
            .await,
            "a merge that failed settles the attempt, it is not a queue-run failure",
        );
        drop(guard);

        assert_eq!(
            result.failed,
            vec![fixture.pr.id],
            "the pass reports the PR as failed: {result:?}"
        );

        let entry = merge_queue_ops::find_by_pr(&fixture.db, fixture.pr.id)
            .await
            .expect("read entry")
            .expect("the entry is still there");
        assert_eq!(
            entry.status, "failed",
            "the attempt is settled, not waiting"
        );
        let reason = entry
            .failure_reason
            .clone()
            .expect("the settled attempt carries a reason");
        assert_eq!(reason, MERGE_FAILED_REASON);

        // Asserted again where the reader actually meets it: the timeline builds
        // its event body out of this record.
        let events = rg_db::ops::pr_event_ops::list_by_pr(&fixture.db, fixture.pr.id)
            .await
            .expect("list pull-request events");
        assert_eq!(
            timeline_body(&events),
            Some(MERGE_FAILED_REASON),
            "the timeline event body is the merge's own error, not the queue's verdict"
        );

        assert!(
            !reason.contains('/'),
            "a server-side path reached the pull request timeline: {reason}"
        );
        for leak in ["does not exist", "git ", ".git", "fatal:", "error:"] {
            assert!(
                !reason.contains(leak),
                "the merge's internal error reached the pull request timeline through {leak:?}: {reason}"
            );
        }

        // And the diagnostic is not lost — it is where an operator can read it.
        // Asked of the merge's own line: the best-effort ref cleanup that runs
        // right after names the same directory, so a check for the path alone
        // would pass with this log line gone.
        let rendered = logs.rendered();
        let logged = rendered
            .lines()
            .find(|line| line.contains("the merge queue could not merge the pull request"))
            .unwrap_or_else(|| panic!("the failed merge is not in the operator log: {rendered}"));
        let cause = format!("failed to open repository: {}", repo_path.display());
        assert!(
            logged.contains(&cause),
            "the merge's own error must survive in the operator log as {cause:?}: {logged}"
        );
    }

    /// The other half. A state the author can do something about was written for
    /// them — dropping it for the fixed text above would leave the queue page
    /// and the timeline saying "ask an operator" about a pull request whose
    /// merge only ever needed an account that is still allowed to merge.
    #[tokio::test]
    async fn a_state_the_author_can_act_on_keeps_its_own_words() {
        let fixture = fixture("merge-refused-by-state").await;
        make_mergeable(&fixture).await;

        // Enqueued while the account could merge, run after it was deactivated:
        // `merge_pr` revalidates the enqueuer and answers with a typed refusal.
        let mut owner: rg_db::entities::user::ActiveModel = fixture.owner.clone().into();
        owner.is_active = Set(false);
        owner
            .update(&fixture.db)
            .await
            .expect("deactivate the enqueuer");

        let result = completed(
            process_repository_with_ci(
                &fixture.db,
                &fixture.repo_root,
                &fixture.repository,
                &ci(&NoCi),
            )
            .await,
            "a refused merge settles the attempt, it is not a queue-run failure",
        );

        assert_eq!(
            result.failed,
            vec![fixture.pr.id],
            "the pass reports the PR as failed: {result:?}"
        );

        const REFUSAL: &str = "pull request merge requires an active account";
        let entry = merge_queue_ops::find_by_pr(&fixture.db, fixture.pr.id)
            .await
            .expect("read entry")
            .expect("the entry is still there");
        assert_eq!(
            entry.failure_reason.as_deref(),
            Some(REFUSAL),
            "the state the merge refused on is what the author is told"
        );

        let events = rg_db::ops::pr_event_ops::list_by_pr(&fixture.db, fixture.pr.id)
            .await
            .expect("list pull-request events");
        assert_eq!(
            timeline_body(&events),
            Some(REFUSAL),
            "the timeline carries the same refusal the entry does"
        );
    }

    /// A bot answers to a person: what it queued is not merged once that person
    /// is disabled (card_9a450a31eb2d).
    #[tokio::test]
    async fn what_a_bot_queued_is_not_merged_after_its_owner_is_disabled() {
        let fixture = fixture("merge-queued-by-a-bot").await;
        make_mergeable(&fixture).await;

        let keeper = rg_db::ops::user_ops::create_user(
            &fixture.db,
            "bot-keeper",
            "bot-keeper@example.test",
            "unused",
            "Bot Keeper",
        )
        .await
        .expect("create the person behind the bot");
        rg_db::ops::user_ops::update_by_id(&fixture.db, keeper.id, None, None, None, Some(false))
            .await
            .expect("disable that person");
        let mut enqueuer: rg_db::entities::user::ActiveModel = fixture.owner.clone().into();
        enqueuer.bot_owner_id = Set(Some(keeper.id));
        enqueuer
            .update(&fixture.db)
            .await
            .expect("make the enqueuer a bot");

        let result = completed(
            process_repository_with_ci(
                &fixture.db,
                &fixture.repo_root,
                &fixture.repository,
                &ci(&NoCi),
            )
            .await,
            "a refused merge settles the attempt, it is not a queue-run failure",
        );

        assert_eq!(
            (result.merged.clone(), result.failed.clone()),
            (Vec::new(), vec![fixture.pr.id]),
            "{result:?}"
        );
        let entry = merge_queue_ops::find_by_pr(&fixture.db, fixture.pr.id)
            .await
            .expect("read entry")
            .expect("the entry is still there");
        assert_eq!(
            entry.failure_reason.as_deref(),
            Some("pull request merge requires an active account")
        );
    }
}

/// The queue asks branch protection whether the head may merge, and that one
/// `Err` carries two unrelated answers: a rule that *refused*, which the author
/// can act on, and a rule the server could not *read*, which decided nothing.
/// Only the first is a reason to wait, and only the first was written for
/// anybody who can see the pull request (card_af2abe7904bd, H-05).
#[cfg(test)]
mod branch_protection_check_failure_tests {
    use super::bounded::process_repository_with_ci;
    use super::merge_group_config_refusal_tests::{ci, make_mergeable};
    use super::merge_group_ref_cleanup_tests::{completed, fixture};
    use super::*;
    use crate::ci::CiTrigger;
    use sea_orm::{ActiveModelTrait, ConnectionTrait, Set};

    /// The head is settled — waiting or failing — before the queue builds a
    /// merge group, so any question asked of CI here is a break in that order.
    struct NeverAskedCi;

    impl CiTrigger for NeverAskedCi {
        fn has_ci_config(&self, _repo_path: &Path, _commit_sha: &str) -> bool {
            unreachable!("the head never got past branch protection")
        }

        fn has_workflow_for_event(&self, _query: crate::ci::WorkflowEventQuery<'_>) -> bool {
            unreachable!("the head never got past branch protection")
        }

        fn trigger_pipeline<'a>(
            &'a self,
            _params: crate::ci::TriggerPipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<i64>> + Send + 'a>> {
            unreachable!("the head never got past branch protection")
        }

        fn resume_pipeline<'a>(
            &'a self,
            _params: crate::ci::ResumePipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
            unreachable!("the head never got past branch protection")
        }
    }

    /// The defect: a failed read of the protection rule used to become the
    /// queue's answer to "why is my pull request stuck".
    #[tokio::test]
    async fn a_protection_rule_that_could_not_be_read_fails_the_queue_run() {
        let fixture = fixture("protection-unreadable").await;
        make_mergeable(&fixture).await;

        // Any failure of the read would do — an unreachable database, a dropped
        // pool. The table going away is the one whose message is unmistakably
        // internal, and it is where the rule-list lookup puts its context.
        fixture
            .db
            .execute_unprepared("DROP TABLE protected_branches")
            .await
            .expect("take branch-protection storage away");

        let error = process_repository_with_ci(
            &fixture.db,
            &fixture.repo_root,
            &fixture.repository,
            &ci(&NeverAskedCi),
        )
        .await
        .error
        .expect("a check that never ran is not a queue run that succeeded");

        // The chain survives to the caller, which is what logs it: `AppError`'s
        // `{:#}` funnel on the enqueue route, a `tracing::warn!` on the review
        // hook. Nothing of it was handed to the author on the way.
        let rendered = format!("{error:#}");
        assert!(
            rendered.contains("branch protection of 'main' could not be checked"),
            "the queue must name what it could not check: {rendered}"
        );
        assert!(
            rendered.contains("db: list protected branches by repo"),
            "the failed read must reach the operator whole: {rendered}"
        );

        let entry = merge_queue_ops::find_by_pr(&fixture.db, fixture.pr.id)
            .await
            .expect("read entry")
            .expect("the entry is still there");
        assert_eq!(
            entry.status, "queued",
            "a check that never ran settles nothing: {entry:?}"
        );
        assert_eq!(
            entry.failure_reason, None,
            "the entry must carry no verdict: {entry:?}"
        );
    }

    /// The merge group runs CI, secrets included, as whoever queued the pull
    /// request. Somebody who may no longer merge it is refused before there is
    /// one, and not by the merge at its end (card_108f6865e91b).
    #[tokio::test]
    async fn no_merge_group_is_built_for_somebody_who_may_not_merge() {
        for lost in ["account", "owner of the bot"] {
            let fixture = fixture(&format!("queued-by-{}", &lost[..5])).await;
            make_mergeable(&fixture).await;
            let mut enqueuer: rg_db::entities::user::ActiveModel = fixture.owner.clone().into();
            if lost == "account" {
                enqueuer.is_active = Set(false);
            } else {
                let keeper = rg_db::ops::user_ops::create_user(
                    &fixture.db,
                    "bot-keeper",
                    "bot-keeper@example.test",
                    "unused",
                    "Bot Keeper",
                )
                .await
                .expect("create the person behind the bot");
                rg_db::ops::user_ops::update_by_id(
                    &fixture.db,
                    keeper.id,
                    None,
                    None,
                    None,
                    Some(false),
                )
                .await
                .expect("disable that person");
                enqueuer.bot_owner_id = Set(Some(keeper.id));
            }
            enqueuer.update(&fixture.db).await.expect("disable");

            let result = completed(
                process_repository_with_ci(
                    &fixture.db,
                    &fixture.repo_root,
                    &fixture.repository,
                    &ci(&NeverAskedCi),
                )
                .await,
                "a refused merge settles the attempt, it is not a queue-run failure",
            );

            assert_eq!(result.failed, vec![fixture.pr.id], "{lost}: {result:?}");
            let entry = merge_queue_ops::find_by_pr(&fixture.db, fixture.pr.id)
                .await
                .expect("read entry")
                .expect("the entry is still there");
            assert_eq!(
                entry.failure_reason.as_deref(),
                Some("pull request merge requires an active account"),
                "{lost}"
            );
        }
    }

    /// The other half, and the regression card_a997f30c142c left behind: a rule
    /// that genuinely refuses is the answer the author is waiting for, and it
    /// reaches them in the words branch protection wrote.
    #[tokio::test]
    async fn a_rule_that_refused_still_answers_in_its_own_words() {
        let fixture = fixture("protection-refuses").await;
        make_mergeable(&fixture).await;
        crate::branch_protection::service::create_protection(
            &fixture.db,
            None,
            fixture.repository.id,
            "main".to_string(),
            true,
            false,
            None,
            true,
            Some(2),
            false,
            false,
            None,
        )
        .await
        .expect("protect the base branch");

        let result = completed(
            process_repository_with_ci(
                &fixture.db,
                &fixture.repo_root,
                &fixture.repository,
                &ci(&NeverAskedCi),
            )
            .await,
            "a rule that refused is not a queue-run failure",
        );

        assert_eq!(
            result.waiting_reason.as_deref(),
            Some("merging into protected branch 'main' requires at least 2 approval(s), got 0"),
            "the refusal reaches the author naming the rule and the count: {result:?}"
        );
        assert!(
            result.failed.is_empty() && result.merged.is_empty(),
            "an unmet condition settles nothing: {result:?}"
        );

        let entry = merge_queue_ops::find_by_pr(&fixture.db, fixture.pr.id)
            .await
            .expect("read entry")
            .expect("the entry is still there");
        assert_eq!(
            entry.status, "queued",
            "the pull request waits for the approvals: {entry:?}"
        );
    }
}

/// card_a0332b45eccd: a merge the queue has already made must reach the caller,
/// whatever settling its entry does.
///
/// When `service::merge_pr` answers `Ok`, the merge commit is the tip of
/// `refs/heads/<base>` and no `?` can take that back.
/// [`MergeQueueProcessResult::merged_ref_updates`] is the only place the caller
/// hears about that move — `pulls::enqueue_merge_queue`, the review path and the
/// post-push pass all feed it to `push_hooks::post_push_hooks`. Recording it
/// used to sit *inside* `if finish_entry(..).await?`, so both ways settlement
/// can go wrong took the ref move with it: a failed write left through the `?`
/// before the `extend`, and a `false` skipped it outright. The branch had moved
/// either way, and no pipeline, webhook or watcher was ever told.
#[cfg(test)]
mod merged_ref_survives_entry_settlement_tests {
    use super::bounded::process_repository_with_ci;
    use super::merge_group_config_refusal_tests::ci;
    use super::merge_group_ref_cleanup_tests::{fixture, git, Fixture};
    use super::*;
    use crate::ci::CiTrigger;
    use sea_orm::{ActiveModelTrait, ConnectionTrait};

    /// A repository that declares no workflows: `ensure_merge_group_ci` answers
    /// `Ready` without building a pipeline, which puts the pass straight on the
    /// merge — the only part of it this module is about.
    pub(super) struct NoCiConfig;

    impl CiTrigger for NoCiConfig {
        fn has_ci_config(&self, _repo_path: &Path, _commit_sha: &str) -> bool {
            false
        }

        fn has_workflow_for_event(&self, _query: crate::ci::WorkflowEventQuery<'_>) -> bool {
            false
        }

        fn trigger_pipeline<'a>(
            &'a self,
            _params: crate::ci::TriggerPipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<i64>> + Send + 'a>> {
            unreachable!("a repository with no CI config never triggers a pipeline")
        }

        fn resume_pipeline<'a>(
            &'a self,
            _params: crate::ci::ResumePipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
            unreachable!("the test never resumes a pipeline")
        }
    }

    pub(super) fn repo_path(fixture: &Fixture) -> std::path::PathBuf {
        fixture.repo_root.join(format!(
            "{}/{}.git",
            fixture.owner.username, fixture.repository.name
        ))
    }

    pub(super) fn rev_parse(fixture: &Fixture, revision: &str) -> String {
        let output = git()
            .run(&["rev-parse", revision], Some(&repo_path(fixture)))
            .expect("run git rev-parse");
        output.ensure_success().expect("git rev-parse succeeded");
        output.stdout_str().trim().to_string()
    }

    /// Give the fixture's pull request two real branches — `main` and a
    /// `feature` one commit ahead of it — so the queue reaches a merge that
    /// actually moves `refs/heads/main`. Answers with the base tip as it stood
    /// before, the `before` half of the ref move under test.
    pub(super) async fn make_mergeable(fixture: &Fixture) -> String {
        let repo_path = repo_path(fixture);
        let empty = fixture.sandbox.path().join("empty-tree-src");
        std::fs::write(&empty, b"").expect("write empty file");
        let tree = git()
            .run(
                &["hash-object", "-w", "-t", "tree", &empty.to_string_lossy()],
                Some(&repo_path),
            )
            .expect("hash empty tree");
        tree.ensure_success().expect("hash empty tree");
        let tree = tree.stdout_str().trim().to_string();

        let commit = |args: &[&str]| {
            let out = git()
                .run_with_env(
                    args,
                    Some(&repo_path),
                    &[
                        ("GIT_AUTHOR_NAME", "Queue"),
                        ("GIT_AUTHOR_EMAIL", "queue@example.invalid"),
                        ("GIT_AUTHOR_DATE", "1700000000 +0000"),
                        ("GIT_COMMITTER_NAME", "Queue"),
                        ("GIT_COMMITTER_EMAIL", "queue@example.invalid"),
                        ("GIT_COMMITTER_DATE", "1700000000 +0000"),
                    ],
                )
                .expect("commit-tree");
            out.ensure_success().expect("commit-tree");
            out.stdout_str().trim().to_string()
        };

        let base = commit(&["commit-tree", &tree, "-m", "base"]);
        let head = commit(&["commit-tree", &tree, "-p", &base, "-m", "head"]);
        for (name, sha) in [("refs/heads/main", &base), ("refs/heads/feature", &head)] {
            git()
                .run(&["update-ref", name, sha], Some(&repo_path))
                .expect("publish branch")
                .ensure_success()
                .expect("publish branch");
        }

        let mut active: pull_request::ActiveModel = fixture.pr.clone().into();
        active.head_sha = Set(Some(head));
        active.update(&fixture.db).await.expect("set head sha");
        base
    }

    /// The whole point of `merged_ref_updates`: the caller must be handed the
    /// base branch's move, and that move must describe the repository as it now
    /// is.
    fn assert_hooks_can_run(
        result: &MergeQueueProcessResult,
        fixture: &Fixture,
        base_before: &str,
    ) {
        let [moved] = result.merged_ref_updates.as_slice() else {
            panic!(
                "the queue merged one pull request, so one ref move is owed to the hooks: {:?}",
                result.merged_ref_updates
            );
        };
        assert_eq!(
            moved.repo_id, fixture.repository.id,
            "the move belongs to the repository whose queue ran"
        );
        assert_eq!(
            moved.update.refname, "refs/heads/main",
            "the hooks are owed the base branch's own ref"
        );
        assert_eq!(
            moved.update.old_sha, base_before,
            "the `before` half must be the tip read before the merge"
        );
        assert_eq!(
            moved.update.new_sha,
            rev_parse(fixture, "refs/heads/main"),
            "the ref update must describe a move the repository really made"
        );
        assert_ne!(
            moved.update.new_sha, base_before,
            "the base branch really did move, which is why the hooks are owed it"
        );
    }

    /// The timeline write is the last thing between settling the entry and the
    /// pass carrying on. A missing `merge_queue_merged` event costs the timeline
    /// a row; it must not cost the branch its post-push hooks.
    #[tokio::test]
    async fn a_broken_timeline_write_still_hands_back_the_queue_merge() {
        let fixture = fixture("queue-merged-ref-timeline").await;
        let base_before = make_mergeable(&fixture).await;

        // Both timeline writes on this path go through `pr_events`: the one
        // `update_pr_merged` makes for the merge itself, already best-effort
        // (card_1cf8a3004b6d), and `finish_entry`'s, which is the subject here.
        fixture
            .db
            .execute_unprepared("DROP TABLE pr_events;")
            .await
            .expect("break the timeline table");

        let run = process_repository_with_ci(
            &fixture.db,
            &fixture.repo_root,
            &fixture.repository,
            &ci(&NoCiConfig),
        )
        .await;

        assert!(
            run.error.is_none(),
            "the entry was settled and only its timeline row was lost: {:?}",
            run.error.map(|error| format!("{error:#}"))
        );
        assert_hooks_can_run(&run.done, &fixture, &base_before);
        assert_eq!(
            run.done.merged,
            vec![fixture.pr.id],
            "the entry itself finished, so the pass reports the merge: {:?}",
            run.done
        );

        let entry = merge_queue_ops::find_by_pr(&fixture.db, fixture.pr.id)
            .await
            .expect("read the queue entry back");
        assert!(
            entry.is_none_or(|entry| entry.status == "merged"),
            "the entry is settled, whatever its timeline lost"
        );
    }

    /// The other way settlement goes wrong, and the quiet one: `finish` matches
    /// no row and answers `false`. The attempt this worker was holding is no
    /// longer the row's — a re-enqueue, another worker — so somebody else owns
    /// the entry now. But this worker is the one that made the merge, and
    /// nobody else holds its ref move.
    ///
    /// This half never raised anything: the pass carried on and reported a
    /// clean run with an empty `merged_ref_updates`, so the base branch moved
    /// and every caller was told there was nothing to run hooks for.
    #[tokio::test]
    async fn an_entry_settled_by_someone_else_still_hands_back_the_queue_merge() {
        let fixture = fixture("queue-merged-ref-lost-race").await;
        let base_before = make_mergeable(&fixture).await;

        // `RAISE(IGNORE)` in a `BEFORE UPDATE` trigger skips the row and leaves
        // the statement reporting no rows changed — which is exactly what
        // `merge_queue_ops::finish` reads as "this attempt no longer owns the
        // entry". The claim taken on the way in writes `running` and is left
        // alone, or the merge would never be reached.
        fixture
            .db
            .execute_unprepared(
                "CREATE TRIGGER merge_queue_finish_lost_race BEFORE UPDATE ON merge_queue_entries \
                 WHEN new.status = 'merged' \
                 BEGIN SELECT RAISE(IGNORE); END;",
            )
            .await
            .expect("install the settlement fault");

        let run = process_repository_with_ci(
            &fixture.db,
            &fixture.repo_root,
            &fixture.repository,
            &ci(&NoCiConfig),
        )
        .await;

        assert!(
            run.error.is_none(),
            "losing the entry to another attempt is not a failed pass: {:?}",
            run.error.map(|error| format!("{error:#}"))
        );
        assert_hooks_can_run(&run.done, &fixture, &base_before);
        assert!(
            run.done.merged.is_empty(),
            "this pass did not settle the entry, so it does not claim to have: {:?}",
            run.done
        );
    }
}

/// A merge that reached the base branch and whose pull request could not be marked
/// merged, found by the queue while the row still cannot be written
/// (card_bf23c7da81e9).
#[cfg(test)]
mod unsaved_merge_tests {
    use super::bounded::process_repository_with_ci;
    use super::merge_group_config_refusal_tests::ci;
    use super::merge_group_ref_cleanup_tests::{fixture, git, Fixture};
    use super::merged_ref_survives_entry_settlement_tests::{
        make_mergeable, repo_path, rev_parse, NoCiConfig,
    };
    use super::*;
    use sea_orm::{ActiveModelTrait, ConnectionTrait, NotSet};

    /// Only this write fails: reads go through, and so does every other update.
    async fn refuse_to_mark_merged(fixture: &Fixture, pr_id: i64) {
        fixture
            .db
            .execute_unprepared(&format!(
                "CREATE TRIGGER merged_row_fault BEFORE UPDATE ON pull_requests \
                 WHEN new.state = 'merged' AND new.id = {pr_id} \
                 BEGIN SELECT RAISE(ABORT, 'the row cannot be written'); END;"
            ))
            .await
            .expect("install the row fault");
    }

    /// Merge by hand: the branch moves, and the row stays `merging`.
    async fn merge_unsaved(fixture: &Fixture, pr: &pull_request::Model) {
        refuse_to_mark_merged(fixture, pr.id).await;
        service::merge_pr(
            &fixture.db,
            &fixture.repo_root,
            fixture.repository.id,
            pr.number,
            fixture.owner.id,
            MergeStrategy::Merge,
            None,
            None,
            &Default::default(),
        )
        .await
        .expect("the merge itself takes place");
        assert_eq!(state(fixture, pr.id).await, "merging");
    }

    pub(super) async fn state(fixture: &Fixture, pr_id: i64) -> String {
        pull_request::Entity::find_by_id(pr_id)
            .one(&fixture.db)
            .await
            .expect("read the pull request")
            .expect("the pull request is there")
            .state
    }

    /// Whose merge each of the events says it was.
    async fn merged_by(fixture: &Fixture, pr_id: i64) -> Vec<Option<i64>> {
        rg_db::ops::pr_event_ops::list_by_pr(&fixture.db, pr_id)
            .await
            .expect("read the events")
            .into_iter()
            .filter(|event| event.event_type == "pull_request_merged")
            .map(|event| event.actor_id)
            .collect()
    }

    /// Another pull request into `main`, whose tip is `base`, behind the first.
    pub(super) async fn queue_a_second(fixture: &Fixture, base: &str) -> pull_request::Model {
        let commit = git()
            .run_with_env(
                &["commit-tree", "main^{tree}", "-p", base, "-m", "second"],
                Some(&repo_path(fixture)),
                &[
                    ("GIT_AUTHOR_NAME", "Queue"),
                    ("GIT_AUTHOR_EMAIL", "queue@example.invalid"),
                    ("GIT_COMMITTER_NAME", "Queue"),
                    ("GIT_COMMITTER_EMAIL", "queue@example.invalid"),
                ],
            )
            .expect("commit-tree");
        commit.ensure_success().expect("commit-tree");
        let head = commit.stdout_str().trim().to_string();
        git()
            .run(
                &["update-ref", "refs/heads/second", &head],
                Some(&repo_path(fixture)),
            )
            .expect("publish the second branch")
            .ensure_success()
            .expect("publish the second branch");
        let mut second: pull_request::ActiveModel = fixture.pr.clone().into();
        second.id = NotSet;
        second.number = Set(2);
        second.head_branch = Set("second".into());
        second.head_sha = Set(Some(head));
        second.head_repo_id = Set(None);
        second.author_id = Set(fixture.owner.id);
        let second = second.insert(&fixture.db).await.expect("open a second one");
        merge_queue_ops::enqueue(
            &fixture.db,
            fixture.repository.id,
            second.id,
            fixture.owner.id,
            "merge",
        )
        .await
        .expect("enqueue")
        .expect("the pull request is there");
        second
    }

    /// One pass, which has to come to an end by itself.
    pub(super) async fn pass(fixture: &Fixture) -> MergeQueueProcessResult {
        let run = process_repository_with_ci(
            &fixture.db,
            &fixture.repo_root,
            &fixture.repository,
            &ci(&NoCiConfig),
        )
        .await;
        if let Some(error) = run.error {
            panic!("the pass failed: {error:#}");
        }
        run.done
    }

    #[tokio::test]
    async fn a_merge_whose_row_cannot_be_written_waits_for_the_next_pass() {
        let fixture = fixture("queue-unsaved-merge").await;
        let base_before = make_mergeable(&fixture).await;
        merge_unsaved(&fixture, &fixture.pr).await;
        let tip = rev_parse(&fixture, "refs/heads/main");
        assert_ne!(tip, base_before);
        let owner = Some(fixture.owner.id);
        assert_eq!(merged_by(&fixture, fixture.pr.id).await, [owner]);

        let done = pass(&fixture).await;
        assert!(done.waiting_reason.is_some(), "{done:?}");
        assert!(
            done.merged.is_empty() && done.failed.is_empty(),
            "nothing was settled: {done:?}"
        );
        assert_eq!(state(&fixture, fixture.pr.id).await, "merging");
        assert_eq!(merged_by(&fixture, fixture.pr.id).await, [owner]);
        let entry = merge_queue_ops::find_by_pr(&fixture.db, fixture.pr.id)
            .await
            .expect("read the entry")
            .expect("the entry stays");
        assert_eq!(entry.status, "queued");

        fixture
            .db
            .execute_unprepared("DROP TRIGGER merged_row_fault;")
            .await
            .expect("lift the row fault");
        let done = pass(&fixture).await;
        assert_eq!(done.merged, vec![fixture.pr.id], "{done:?}");
        assert_eq!(state(&fixture, fixture.pr.id).await, "merged");
        // The pass finished a merge it did not begin, and cannot say whose it was.
        assert_eq!(merged_by(&fixture, fixture.pr.id).await, [owner, None]);
        // The hooks of the move are owed once, now that it is written down.
        let [moved] = done.merged_ref_updates.as_slice() else {
            panic!("one move is owed to the hooks: {done:?}");
        };
        assert_eq!(moved.update.old_sha, base_before);
        assert_eq!(moved.update.new_sha, tip);
        assert_eq!(
            rev_parse(&fixture, "refs/heads/main"),
            tip,
            "it is not merged a second time"
        );
    }

    #[tokio::test]
    async fn what_the_pass_merged_before_it_is_handed_back() {
        let fixture = fixture("queue-unsaved-after-merged").await;
        let base = make_mergeable(&fixture).await;
        let second = queue_a_second(&fixture, &base).await;
        merge_unsaved(&fixture, &second).await;
        let before = rev_parse(&fixture, "refs/heads/main");

        let done = pass(&fixture).await;
        assert_eq!(done.merged, vec![fixture.pr.id], "{done:?}");
        assert!(done.waiting_reason.is_some(), "{done:?}");
        let [moved] = done.merged_ref_updates.as_slice() else {
            panic!("the first merge is owed its hooks, and only it: {done:?}");
        };
        assert_eq!(moved.update.old_sha, before);
        assert_eq!(moved.update.new_sha, rev_parse(&fixture, "refs/heads/main"));
        assert_eq!(state(&fixture, second.id).await, "merging");
    }
}

/// The CI-config gate is fail-open by construction: a repository the server
/// cannot open answers `false`, "no CI here". Three of its four callers spend
/// that `false` on *not creating* something — no pipeline on push, no pipeline
/// on a manual trigger. The queue spends it on `MergeGroupState::Ready`, which
/// is a **permissive** verdict: `claim`, then `service::merge_pr`, then the
/// base branch has moved. So a repository gix refuses to open — an unknown
/// extension, a repo-format-version it does not know, a corrupt config, while
/// the rest of the pass goes through the git CLI and works fine — used to merge
/// the pull request precisely because nobody could check whether it had CI at
/// all, with one WARN line and nothing at all on the pull request
/// (card_64dd8532326d).
#[cfg(test)]
mod merge_group_unreadable_repository_tests {
    use super::bounded::process_repository_with_ci;
    use super::merge_group_config_refusal_tests::ci;
    use super::merge_group_ref_cleanup_tests::fixture;
    use super::merged_ref_survives_entry_settlement_tests::{make_mergeable, rev_parse};
    use super::*;
    use crate::ci::CiTrigger;

    /// The production shape of an unopenable repository, both halves of it: the
    /// checked probe reports why, and the fail-open bool below it flattens that
    /// into "no CI config". A double whose bool answered `true` would pass the
    /// gate for a reason production never has and would hide the verdict under
    /// test.
    struct UnreadableRepositoryCi;

    impl CiTrigger for UnreadableRepositoryCi {
        fn has_ci_config(&self, _repo_path: &Path, _commit_sha: &str) -> bool {
            false
        }

        fn has_ci_config_checked(&self, _repo_path: &Path, _commit_sha: &str) -> Result<bool> {
            anyhow::bail!("failed to open repository: unknown repository extension")
        }

        fn has_workflow_for_event(&self, _query: crate::ci::WorkflowEventQuery<'_>) -> bool {
            false
        }

        fn trigger_pipeline<'a>(
            &'a self,
            _params: crate::ci::TriggerPipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<i64>> + Send + 'a>> {
            unreachable!("the gate never answered, so nothing below it may run")
        }

        fn resume_pipeline<'a>(
            &'a self,
            _params: crate::ci::ResumePipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
            unreachable!("the gate never answered, so nothing below it may run")
        }
    }

    #[tokio::test]
    async fn an_unreadable_repository_does_not_merge_the_pull_request() {
        let fixture = fixture("queue-ci-config-unreadable").await;
        let base_before = make_mergeable(&fixture).await;

        let run = process_repository_with_ci(
            &fixture.db,
            &fixture.repo_root,
            &fixture.repository,
            &ci(&UnreadableRepositoryCi),
        )
        .await;

        let error = run
            .error
            .map(|error| format!("{error:#}"))
            .expect("a gate that could not be evaluated fails the pass, it does not pass it");
        assert!(
            error.contains("carries a CI config"),
            "the pass must fail on the unevaluated CI gate, not somewhere else: {error}"
        );

        // The three ways `service::merge_pr` leaves a trace, none of which may
        // exist: the pass reports no merge, the caller is owed no ref move, and
        // above all the base branch itself is where it was.
        assert!(
            run.done.merged.is_empty(),
            "nothing was merged, so the pass claims nothing: {:?}",
            run.done
        );
        assert!(
            run.done.merged_ref_updates.is_empty(),
            "no merge means no base-branch move to hand to the post-push hooks: {:?}",
            run.done.merged_ref_updates
        );
        assert_eq!(
            rev_parse(&fixture, "refs/heads/main"),
            base_before,
            "the base branch must not have moved: `service::merge_pr` was never reached"
        );

        let entry = merge_queue_ops::find_by_pr(&fixture.db, fixture.pr.id)
            .await
            .expect("read the queue entry back")
            .expect("the entry is still in the queue, waiting for a repository that can be read");
        assert_ne!(
            entry.status, "merged",
            "the entry stays queued until the gate can actually answer"
        );
    }
}

/// The queue merges with `entry.strategy`, so that is the operation its CI gate
/// has to rehearse. These hold the two apart on the shape where they disagree
/// most: a head that changes a line and takes it back merges into a base that
/// changed the same line with no conflict at all — the summed diff is empty —
/// while replaying that head onto the base stops dead on its first commit
/// (card_1a416b30dc15).
#[cfg(test)]
mod merge_group_strategy_fidelity_tests {
    use super::bounded::process_repository_with_ci;
    use super::merge_group_ref_cleanup_tests::{fixture, git, in_place, Fixture};
    use super::*;
    use crate::ci::CiTrigger;
    use sea_orm::ActiveModelTrait;

    /// A repository with no workflow files: `ensure_merge_group_ci` answers
    /// `Ready` the moment it has built a group, which is exactly the verdict
    /// under test. Nothing below it is ever reached.
    struct NoCiConfig;

    impl CiTrigger for NoCiConfig {
        fn has_ci_config(&self, _repo_path: &Path, _commit_sha: &str) -> bool {
            false
        }

        fn has_workflow_for_event(&self, _query: crate::ci::WorkflowEventQuery<'_>) -> bool {
            false
        }

        fn trigger_pipeline<'a>(
            &'a self,
            _params: crate::ci::TriggerPipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<i64>> + Send + 'a>> {
            unreachable!("the repository has no CI config, so no pipeline is ever triggered")
        }

        fn resume_pipeline<'a>(
            &'a self,
            _params: crate::ci::ResumePipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
            unreachable!("the repository has no CI config, so no pipeline is ever resumed")
        }
    }

    fn ci(trigger: &dyn CiTrigger) -> PipelineCi<'_> {
        PipelineCi {
            trigger,
            write_pool: None,
            notifier: None,
            docker_enabled: false,
            external_runners: false,
            allow_host_runner: false,
            jwt_secret: None,
            encryption_key: None,
            external_url: None,
            storage_limits: Default::default(),
        }
    }

    /// Writes trees and commits straight into the bare repository: there is no
    /// worktree to stage from, so each tree is built by hashing its blobs into
    /// the object store and writing a scratch index out as a tree.
    struct History<'a> {
        fixture: &'a Fixture,
        repo_path: std::path::PathBuf,
        index: std::path::PathBuf,
    }

    impl<'a> History<'a> {
        fn new(fixture: &'a Fixture) -> Self {
            Self {
                repo_path: fixture.repo_root.join(format!(
                    "{}/{}.git",
                    fixture.owner.username, fixture.repository.name
                )),
                index: fixture.sandbox.path().join("fidelity-index"),
                fixture,
            }
        }

        fn tree(&self, files: &[(&str, &str)]) -> String {
            if let Err(error) = std::fs::remove_file(&self.index) {
                assert_eq!(
                    error.kind(),
                    std::io::ErrorKind::NotFound,
                    "clear the scratch index between trees: {error}"
                );
            }
            let index_env = self.index.to_string_lossy().to_string();
            for (name, content) in files {
                let source = self.fixture.sandbox.path().join(format!("blob-{name}"));
                std::fs::write(&source, content).expect("write blob source");
                let blob = git()
                    .run(
                        &["hash-object", "-w", &source.to_string_lossy()],
                        Some(&self.repo_path),
                    )
                    .expect("hash blob");
                blob.ensure_success().expect("hash blob");
                let cacheinfo = format!("100644,{},{name}", blob.stdout_str().trim());
                git()
                    .run_with_env(
                        &["update-index", "--add", "--cacheinfo", &cacheinfo],
                        Some(&self.repo_path),
                        &[("GIT_INDEX_FILE", index_env.as_str())],
                    )
                    .expect("stage blob")
                    .ensure_success()
                    .expect("stage blob");
            }
            let tree = git()
                .run_with_env(
                    &["write-tree"],
                    Some(&self.repo_path),
                    &[("GIT_INDEX_FILE", index_env.as_str())],
                )
                .expect("write tree");
            tree.ensure_success().expect("write tree");
            tree.stdout_str().trim().to_string()
        }

        fn commit(&self, tree: &str, parent: Option<&str>, message: &str) -> String {
            let mut args = vec!["commit-tree", tree];
            if let Some(parent) = parent {
                args.push("-p");
                args.push(parent);
            }
            args.push("-m");
            args.push(message);
            let out = git()
                .run_with_env(
                    &args,
                    Some(&self.repo_path),
                    &[
                        ("GIT_AUTHOR_NAME", "Queue"),
                        ("GIT_AUTHOR_EMAIL", "queue@example.invalid"),
                        ("GIT_AUTHOR_DATE", "1700000000 +0000"),
                        ("GIT_COMMITTER_NAME", "Queue"),
                        ("GIT_COMMITTER_EMAIL", "queue@example.invalid"),
                        ("GIT_COMMITTER_DATE", "1700000000 +0000"),
                    ],
                )
                .expect("commit-tree");
            out.ensure_success().expect("commit-tree");
            out.stdout_str().trim().to_string()
        }

        fn set_ref(&self, name: &str, sha: &str) {
            git()
                .run(&["update-ref", name, sha], Some(&self.repo_path))
                .expect("update-ref")
                .ensure_success()
                .expect("update-ref");
        }
    }

    /// Re-read the entry and the pull request the way the queue pass does, with
    /// the entry switched to the strategy under test.
    async fn queued_with_strategy(
        fixture: &Fixture,
        strategy: &str,
    ) -> (merge_queue_entry::Model, pull_request::Model) {
        let mut active: merge_queue_entry::ActiveModel = fixture.entry.clone().into();
        active.strategy = Set(strategy.into());
        let entry = active.update(&fixture.db).await.expect("set strategy");
        let pr = pull_request_ops::find_by_id(&fixture.db, fixture.pr.id)
            .await
            .expect("read pull request")
            .expect("pull request exists");
        (entry, pr)
    }

    /// Base and head both touch the same line, but head's second commit puts it
    /// back: `git merge-tree` has nothing to reconcile and answers cleanly,
    /// while the replay hits the first commit and stops.
    async fn make_rebase_only_conflict(fixture: &Fixture) -> History<'_> {
        let history = History::new(fixture);
        let root = history.commit(
            &history.tree(&[("f.txt", "one\ntwo\nthree\n")]),
            None,
            "root",
        );
        let base = history.commit(
            &history.tree(&[("f.txt", "one\nbase\nthree\n")]),
            Some(&root),
            "base moves the line",
        );
        let head_first = history.commit(
            &history.tree(&[("f.txt", "one\nhead\nthree\n")]),
            Some(&root),
            "head moves the same line",
        );
        let head = history.commit(
            &history.tree(&[("f.txt", "one\ntwo\nthree\n")]),
            Some(&head_first),
            "head puts it back",
        );

        history.set_ref("refs/heads/main", &base);
        history.set_ref("refs/heads/feature", &head);
        let mut active: pull_request::ActiveModel = fixture.pr.clone().into();
        active.head_sha = Set(Some(head));
        active.update(&fixture.db).await.expect("set head sha");
        history
    }

    /// The defect itself. The queue would merge this pull request by replaying
    /// it, and the replay does not apply — so the gate must not hand CI a
    /// two-parent merge that does, call it green, and leave the merge to fail
    /// afterwards with a `409` nobody was warned about.
    #[tokio::test]
    async fn a_head_that_only_conflicts_on_replay_does_not_become_a_rebase_merge_group() {
        // The paired half first, on a repository of its own: the same history
        // under the strategy `git merge-tree` really is the rehearsal of. It
        // merges cleanly, which is what makes the rebase verdict below a
        // statement about the strategy rather than about a fixture that no
        // strategy could build.
        let clean = fixture("merge-group-rebase-conflict-merged").await;
        make_rebase_only_conflict(&clean).await;
        let (merge_entry, merge_pr) = queued_with_strategy(&clean, "merge").await;
        let merged = ensure_merge_group_ci(
            &clean.db,
            &clean.repo_root,
            &clean.repository,
            &in_place(&clean).await,
            &merge_entry,
            &merge_pr,
            &ci(&NoCiConfig),
        )
        .await
        .expect("a two-parent merge of this fixture is clean");
        assert!(
            matches!(merged, MergeGroupState::Ready(_)),
            "the fixture must merge cleanly, or the rebase verdict proves nothing"
        );

        let fixture = fixture("merge-group-rebase-conflict").await;
        let history = make_rebase_only_conflict(&fixture).await;
        let (entry, pr) = queued_with_strategy(&fixture, "rebase").await;

        let state = ensure_merge_group_ci(
            &fixture.db,
            &fixture.repo_root,
            &fixture.repository,
            &in_place(&fixture).await,
            &entry,
            &pr,
            &ci(&NoCiConfig),
        )
        .await
        .expect("a replay that does not apply settles the attempt, it is not a run failure");

        assert!(
            matches!(state, MergeGroupState::Failed),
            "the queue accepted a merge group for a replay that will not apply"
        );

        let settled = merge_queue_ops::find_by_pr(&fixture.db, fixture.pr.id)
            .await
            .expect("read entry")
            .expect("the entry is still there");
        assert_eq!(
            settled.status, "failed",
            "the attempt is settled, not waiting"
        );
        assert_eq!(
            settled.failure_reason.as_deref(),
            Some(MERGE_GROUP_CONFLICT_REASON),
            "the author is told the group does not build, in the queue's own words"
        );
        assert!(
            settled.merge_group_sha.is_none(),
            "a group commit was published for a replay that never ran"
        );

        // Nothing was published either: a replay that never ran leaves no
        // commit for CI to be pointed at.
        assert!(
            !git()
                .run(
                    &[
                        "rev-parse",
                        "--verify",
                        &format!("refs/merge-queue/{}", entry.id)
                    ],
                    Some(&history.repo_path),
                )
                .expect("ask for the group ref")
                .success(),
            "the merge-group ref was published for a replay that never ran"
        );
    }

    #[allow(dead_code)]
    mod repeated_tree {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/support/repeated_tree.rs"
        ));
    }

    /// The pipeline of the first merge group is green, and `main` is at `moved` by the
    /// time that is known. The ones after it stay pending.
    struct BaseMovesUnderGreenCi {
        moved: String,
    }

    impl CiTrigger for BaseMovesUnderGreenCi {
        fn has_ci_config(&self, _repo_path: &Path, _commit_sha: &str) -> bool {
            true
        }

        fn has_workflow_for_event(&self, _query: crate::ci::WorkflowEventQuery<'_>) -> bool {
            true
        }

        fn trigger_pipeline<'a>(
            &'a self,
            params: crate::ci::TriggerPipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<i64>> + Send + 'a>> {
            use rg_db::ops::pipeline_ops;

            Box::pin(async move {
                let pipeline = pipeline_ops::create_pipeline(
                    params.db,
                    params.repo_id,
                    params.commit_sha,
                    params.ref_name,
                    params.trigger_type,
                    params.triggered_by,
                )
                .await?;
                let main = ["rev-parse", "refs/heads/main"];
                let main = git().run(&main, Some(params.repo_path))?;
                if main.stdout_str().trim() != self.moved {
                    let (db, id) = (params.db, pipeline.id);
                    pipeline_ops::update_pipeline_status(db, id, "success", None, None).await?;
                    let moves = ["update-ref", "refs/heads/main", &self.moved];
                    git()
                        .run(&moves, Some(params.repo_path))?
                        .ensure_success()?;
                }
                Ok(pipeline.id)
            })
        }

        fn resume_pipeline<'a>(
            &'a self,
            _params: crate::ci::ResumePipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
            unreachable!("the test never resumes a pipeline")
        }
    }

    /// CI has checked the merge onto one tip of the base branch. On another tip it is a
    /// merge nobody has checked, by whichever strategy: the group is built again there.
    #[tokio::test]
    async fn a_base_that_moved_after_a_green_pipeline_is_merged_into_once_that_is_checked() {
        for strategy in ["merge", "squash", "rebase"] {
            let fixture = fixture(&format!("merge-group-base-moved-{strategy}")).await;
            let history = History::new(&fixture);
            let commit = |files: &[(&str, &str)], parent: Option<&str>, message: &str| {
                history.commit(&history.tree(files), parent, message)
            };
            let base = commit(&[("f.txt", "root\n")], None, "root");
            let head = [("f.txt", "root\n"), ("from-head.txt", "head\n")];
            let head = commit(&head, Some(&base), "head adds its own file");
            let moved = [("f.txt", "root\n"), ("from-base.txt", "base\n")];
            let moved = commit(&moved, Some(&base), "base adds its own file");
            history.set_ref("refs/heads/main", &base);
            history.set_ref("refs/heads/feature", &head);
            let mut active: pull_request::ActiveModel = fixture.pr.clone().into();
            active.head_sha = Set(Some(head));
            active.update(&fixture.db).await.expect("set head sha");
            queued_with_strategy(&fixture, strategy).await;
            let rev = |name: &str| {
                let read = git().run(&["rev-parse", "--verify", name], Some(&history.repo_path));
                let read = read.expect("rev-parse");
                read.ensure_success().expect("rev-parse");
                read.stdout_str().trim().to_string()
            };

            let trigger = BaseMovesUnderGreenCi {
                moved: moved.clone(),
            };
            let pass = || async {
                let run = process_repository_with_ci(
                    &fixture.db,
                    &fixture.repo_root,
                    &fixture.repository,
                    &ci(&trigger),
                )
                .await;
                assert!(run.error.is_none(), "{strategy}: {:?}", run.error);
                run.done
            };
            let entry = || async {
                merge_queue_ops::find_by_pr(&fixture.db, fixture.pr.id)
                    .await
                    .expect("read the entry")
                    .expect("the entry is there")
            };

            let done = pass().await;
            assert_eq!(
                rev("refs/heads/main"),
                moved,
                "{strategy}: merged unchecked"
            );
            assert!(
                done.merged.is_empty() && done.failed.is_empty(),
                "{strategy}: {done:?}"
            );
            assert!(done.waiting_reason.is_some(), "{strategy}: {done:?}");
            let waiting = entry().await;
            assert_eq!(waiting.status, "queued", "{strategy}");
            assert_eq!(waiting.merge_group_base_sha.as_deref(), Some(&*moved));
            let group = waiting.merge_group_sha.expect("a merge group");
            assert_eq!(rev(&format!("{group}^1")), moved, "{strategy}");

            // Checked there as well, it is merged.
            let pipeline = waiting.merge_group_pipeline_id.expect("a pipeline");
            rg_db::ops::pipeline_ops::update_pipeline_status(
                &fixture.db,
                pipeline,
                "success",
                None,
                None,
            )
            .await
            .expect("the pipeline is green");
            let done = pass().await;
            assert_eq!(done.merged, [fixture.pr.id], "{strategy}: {done:?}");
            assert_eq!(
                rev("refs/heads/main^{tree}"),
                rev(&format!("{group}^{{tree}}")),
                "{strategy}: what is merged is what was checked"
            );
        }
    }

    /// card_4f3cc56605bf: the size of a merge is looked at for a replay as well.
    #[tokio::test]
    async fn a_rebase_group_of_too_many_paths_settles_with_the_reason() {
        let fixture = fixture("merge-group-rebase-many-paths").await;
        let history = History::new(&fixture);
        let root = history.commit(&history.tree(&[("f.txt", "root\n")]), None, "root");
        let root = gix::ObjectId::from_hex(root.as_bytes()).expect("a commit");
        let [base, head] = ["ours", "theirs"].map(|text| {
            let repo = rg_git::repository::open(&history.repo_path).expect("open the fixture");
            let blob = repo.write_blob(text).expect("a blob").detach();
            let tree = repeated_tree::large_tree(&repo, blob);
            repeated_tree::commit_with(&repo, root, tree, false)
        });
        history.set_ref("refs/heads/main", &base);
        history.set_ref("refs/heads/feature", &head);
        let mut active: pull_request::ActiveModel = fixture.pr.clone().into();
        active.head_sha = Set(Some(head));
        active.update(&fixture.db).await.expect("set head sha");

        queued_with_strategy(&fixture, "rebase").await;
        let trigger = ci(&NoCiConfig);
        let pass = || {
            process_repository_with_ci(
                &fixture.db,
                &fixture.repo_root,
                &fixture.repository,
                &trigger,
            )
        };
        let run = pass().await;
        assert!(run.error.is_none(), "{:?}", run.error);
        assert_eq!(run.done.failed, vec![fixture.pr.id]);
        let read = || merge_queue_ops::find_by_pr(&fixture.db, fixture.pr.id);
        let settled = read().await.expect("read entry").expect("an entry");
        assert_eq!(settled.status, "failed");
        assert_eq!(
            settled.failure_reason.as_deref(),
            Some(service::MERGE_TOO_LARGE)
        );

        // The next pass leaves it alone.
        let run = pass().await;
        assert!(run.error.is_none(), "{:?}", run.error);
        assert!(run.done.failed.is_empty(), "{:?}", run.done);
        assert_eq!(read().await.expect("read entry"), Some(settled));
    }

    /// The other half: a replay that does apply still builds a group, so the
    /// fix is a fidelity change and not a blanket refusal of the strategy.
    #[tokio::test]
    async fn a_replayable_head_still_builds_its_rebase_merge_group() {
        let fixture = fixture("merge-group-rebase-clean").await;
        let history = History::new(&fixture);
        let root = history.commit(&history.tree(&[("f.txt", "root\n")]), None, "root");
        let base = history.commit(
            &history.tree(&[("f.txt", "root\n"), ("from-base.txt", "base\n")]),
            Some(&root),
            "base adds its own file",
        );
        let head = history.commit(
            &history.tree(&[("f.txt", "root\n"), ("from-head.txt", "head\n")]),
            Some(&root),
            "head adds its own file",
        );
        history.set_ref("refs/heads/main", &base);
        history.set_ref("refs/heads/feature", &head);
        let mut active: pull_request::ActiveModel = fixture.pr.clone().into();
        active.head_sha = Set(Some(head));
        active.update(&fixture.db).await.expect("set head sha");

        let (entry, pr) = queued_with_strategy(&fixture, "rebase").await;
        let state = ensure_merge_group_ci(
            &fixture.db,
            &fixture.repo_root,
            &fixture.repository,
            &in_place(&fixture).await,
            &entry,
            &pr,
            &ci(&NoCiConfig),
        )
        .await
        .expect("a clean replay builds its merge group");
        assert!(
            matches!(state, MergeGroupState::Ready(_)),
            "a replayable head must still reach CI"
        );

        let group = git()
            .run(
                &[
                    "rev-parse",
                    "--verify",
                    &format!("refs/merge-queue/{}", entry.id),
                ],
                Some(&history.repo_path),
            )
            .expect("resolve the group ref");
        group.ensure_success().expect("the group ref was published");
        let group = group.stdout_str().trim().to_string();

        // The group carries the replayed result: both sides' files, and the
        // commit CI runs on is reachable from the ref the trigger names.
        for file in ["from-base.txt", "from-head.txt"] {
            let shown = git()
                .run(
                    &["show", &format!("{group}:{file}")],
                    Some(&history.repo_path),
                )
                .expect("read the group tree");
            assert!(
                shown.success(),
                "the merge group CI would run on is missing {file}: {}",
                shown.stderr_str()
            );
        }
    }
}

/// The queue's verdict names one commit; the merge has to be about that same
/// commit. It used to be about a *branch*: the group was built from the head the
/// pass read, CI answered about that content, and the merge then took whatever
/// `refs/heads/<head>` pointed at by the time it ran — a fork PR's merge even
/// re-fetched the fork's current tip (card_758aa42d9d22).
#[cfg(test)]
mod merge_group_head_pinning_tests {
    use super::bounded::process_repository_with_ci;
    use super::merge_group_config_refusal_tests::ci;
    use super::merge_group_ref_cleanup_tests::{fixture, git, Fixture};
    use super::merged_ref_survives_entry_settlement_tests::{
        make_mergeable, repo_path, rev_parse, NoCiConfig,
    };
    use super::*;

    /// Put one more commit on `refs/heads/feature` and leave the pull request
    /// row — and with it the merge group and the verdict about it — on the head
    /// it was built from. This is the push an author makes while their pull
    /// request sits at the front of the queue.
    fn move_the_head_branch(fixture: &Fixture) -> String {
        let repo_path = repo_path(fixture);
        let head = rev_parse(fixture, "refs/heads/feature");
        let tree = rev_parse(fixture, "refs/heads/feature^{tree}");
        let moved = git()
            .run_with_env(
                &[
                    "commit-tree",
                    &tree,
                    "-p",
                    &head,
                    "-m",
                    "pushed while queued",
                ],
                Some(&repo_path),
                &[
                    ("GIT_AUTHOR_NAME", "Author"),
                    ("GIT_AUTHOR_EMAIL", "author@example.invalid"),
                    ("GIT_AUTHOR_DATE", "1700000100 +0000"),
                    ("GIT_COMMITTER_NAME", "Author"),
                    ("GIT_COMMITTER_EMAIL", "author@example.invalid"),
                    ("GIT_COMMITTER_DATE", "1700000100 +0000"),
                ],
            )
            .expect("commit-tree");
        moved.ensure_success().expect("commit-tree");
        let moved = moved.stdout_str().trim().to_string();
        assert_ne!(moved, head, "the head branch has to actually move");
        git()
            .run(
                &["update-ref", "refs/heads/feature", &moved],
                Some(&repo_path),
            )
            .expect("move the head branch")
            .ensure_success()
            .expect("move the head branch");
        moved
    }

    /// A repository whose merge-group pipeline is green the moment it is asked
    /// for: the verdict then comes out of `merge_group_state` rather than out of
    /// the "no CI configured" shortcut, which is the route a real queue takes
    /// and the one that carries `head_sha` through an argument.
    struct GreenMergeGroupCi;

    impl crate::ci::CiTrigger for GreenMergeGroupCi {
        fn has_ci_config(&self, _repo_path: &Path, _commit_sha: &str) -> bool {
            true
        }

        fn has_workflow_for_event(&self, _query: crate::ci::WorkflowEventQuery<'_>) -> bool {
            true
        }

        fn trigger_pipeline<'a>(
            &'a self,
            params: crate::ci::TriggerPipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<i64>> + Send + 'a>> {
            Box::pin(async move {
                let pipeline = rg_db::ops::pipeline_ops::create_pipeline(
                    params.db,
                    params.repo_id,
                    params.commit_sha,
                    params.ref_name,
                    params.trigger_type,
                    params.triggered_by,
                )
                .await?;
                // Green on arrival: this module is about what the queue does
                // *after* a verdict, so the run itself is not the subject.
                rg_db::ops::pipeline_ops::update_pipeline_status(
                    params.db,
                    pipeline.id,
                    "success",
                    None,
                    None,
                )
                .await?;
                Ok(pipeline.id)
            })
        }

        fn resume_pipeline<'a>(
            &'a self,
            _params: crate::ci::ResumePipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
            unreachable!("the test never resumes a pipeline")
        }
    }

    /// The merge-group pipelines this repository ran, with their statuses.
    async fn merge_group_pipelines(fixture: &Fixture) -> Vec<(i64, String)> {
        let (pipelines, _) = rg_db::ops::pipeline_ops::list_pipelines_by_repo_paginated(
            &fixture.db,
            fixture.repository.id,
            0,
            50,
        )
        .await
        .expect("list the repository's pipelines");
        pipelines
            .into_iter()
            .filter(|pipeline| pipeline.trigger_type == "merge_group")
            .map(|pipeline| (pipeline.id, pipeline.status))
            .collect()
    }

    /// The defect. The pass builds its group from the head the pull request
    /// names, CI is green for it, and the branch is then a commit further along
    /// — so the merge must not happen at all.
    ///
    /// Before the pin, this pass merged the moved head: `refs/heads/main` came
    /// out as a merge of a commit no pipeline had ever seen, under a queue entry
    /// that reported success.
    #[tokio::test]
    async fn a_head_that_moved_after_the_verdict_is_not_merged() {
        let fixture = fixture("queue-head-pin-moved").await;
        let base_before = make_mergeable(&fixture).await;
        let moved = move_the_head_branch(&fixture);

        let run = process_repository_with_ci(
            &fixture.db,
            &fixture.repo_root,
            &fixture.repository,
            &ci(&NoCiConfig),
        )
        .await;

        assert!(
            run.error.is_none(),
            "a head that moved is the entry's own state, not a failed pass: {:?}",
            run.error.map(|error| format!("{error:#}"))
        );
        assert_eq!(
            rev_parse(&fixture, "refs/heads/main"),
            base_before,
            "the base branch must not have moved: the only content CI approved \
             is no longer what the head branch names"
        );
        assert!(
            run.done.merged.is_empty(),
            "nothing was merged, so nothing may be reported as merged: {:?}",
            run.done
        );
        assert!(
            run.done.merged_ref_updates.is_empty(),
            "no ref moved, so the caller is owed no post-push hooks: {:?}",
            run.done.merged_ref_updates
        );
        assert_eq!(
            run.done.failed,
            vec![fixture.pr.id],
            "the attempt is settled rather than left for the next pass to repeat: {:?}",
            run.done
        );

        let entry = merge_queue_ops::find_by_pr(&fixture.db, fixture.pr.id)
            .await
            .expect("read the queue entry back");
        let reason = entry.and_then(|entry| entry.failure_reason);
        assert_eq!(
            reason.as_deref(),
            Some("the pull request head moved after it was verified; retry the merge"),
            "the author is told what actually stopped the merge"
        );
        assert_ne!(
            rev_parse(&fixture, "refs/heads/feature"),
            base_before,
            "the moved head is still where the author left it: {moved}"
        );
    }

    /// The other half, and the one a pin that refuses everything would break:
    /// a head that stayed put is the head the verdict was about, so it merges.
    #[tokio::test]
    async fn a_head_that_stayed_put_still_merges() {
        let fixture = fixture("queue-head-pin-still").await;
        let base_before = make_mergeable(&fixture).await;

        let run = process_repository_with_ci(
            &fixture.db,
            &fixture.repo_root,
            &fixture.repository,
            &ci(&NoCiConfig),
        )
        .await;

        assert!(
            run.error.is_none(),
            "the pass had nothing to fail on: {:?}",
            run.error.map(|error| format!("{error:#}"))
        );
        assert_eq!(
            run.done.merged,
            vec![fixture.pr.id],
            "the pull request the queue verified is the one it merged: {:?}",
            run.done
        );
        assert_ne!(
            rev_parse(&fixture, "refs/heads/main"),
            base_before,
            "the base branch really did move"
        );
    }

    /// The same defect on the route a configured repository actually takes: the
    /// merge group gets a pipeline, the pipeline is green, and `Ready` comes out
    /// of `merge_group_state`. The pin has to survive that hop too — the head it
    /// carries is passed in there rather than read from a local.
    #[tokio::test]
    async fn a_head_that_moved_after_a_green_pipeline_is_not_merged() {
        let fixture = fixture("queue-head-pin-green").await;
        let base_before = make_mergeable(&fixture).await;
        move_the_head_branch(&fixture);

        let run = process_repository_with_ci(
            &fixture.db,
            &fixture.repo_root,
            &fixture.repository,
            &ci(&GreenMergeGroupCi),
        )
        .await;

        assert!(
            run.error.is_none(),
            "a head that moved is the entry's own state, not a failed pass: {:?}",
            run.error.map(|error| format!("{error:#}"))
        );
        // Without this the test would silently degrade into the no-CI one above:
        // a stub that never ran leaves the same `Ready`, by a different route.
        assert_eq!(
            merge_group_pipelines(&fixture).await.len(),
            1,
            "the queue must have built and run one merge-group pipeline"
        );
        assert_eq!(
            merge_group_pipelines(&fixture).await[0].1,
            "success",
            "the verdict under test is a GREEN pipeline"
        );
        assert_eq!(
            rev_parse(&fixture, "refs/heads/main"),
            base_before,
            "the pipeline was green for the group built on the old head; the branch \
             now names another commit, so nothing may be merged"
        );
        assert_eq!(
            run.done.failed,
            vec![fixture.pr.id],
            "the attempt is settled with the reason instead of merging: {:?}",
            run.done
        );
    }
}

/// A queue entry cannot substitute for approval to run foreign code with the
/// base repository's secrets. Exercise the real queue and real fork refs;
/// only execution of the pipeline itself is replaced with a pending fixture.
#[cfg(test)]
mod fork_merge_group_approval_tests {
    use super::bounded::process_repository_with_ci;
    use super::merge_group_config_refusal_tests::ci;
    use super::merge_group_ref_cleanup_tests::{fixture, git, Fixture};
    use super::merged_ref_survives_entry_settlement_tests::{
        make_mergeable, rev_parse, NoCiConfig,
    };
    use super::stuck_entry_tests::queue_a_second;
    use super::*;
    use sea_orm::{ActiveModelTrait, ConnectionTrait};

    pub(super) struct PendingCi;

    impl crate::ci::CiTrigger for PendingCi {
        fn has_ci_config(&self, _path: &Path, _sha: &str) -> bool {
            true
        }
        fn has_workflow_for_event(&self, _query: crate::ci::WorkflowEventQuery<'_>) -> bool {
            true
        }
        fn trigger_pipeline<'a>(
            &'a self,
            params: crate::ci::TriggerPipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<i64>> + Send + 'a>> {
            Box::pin(async move {
                assert_eq!(params.trigger_type, "merge_group");
                Ok(rg_db::ops::pipeline_ops::create_pipeline(
                    params.db,
                    params.repo_id,
                    params.commit_sha,
                    params.ref_name,
                    params.trigger_type,
                    params.triggered_by,
                )
                .await?
                .id)
            })
        }
        fn resume_pipeline<'a>(
            &'a self,
            _params: crate::ci::ResumePipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
            unreachable!("queue fixture does not resume pipelines")
        }
    }

    async fn fork_fixture(name: &str) -> (Fixture, String, PathBuf) {
        let mut f = fixture(name).await;
        let base = make_mergeable(&f).await;
        let forker = rg_db::ops::user_ops::create_user(
            &f.db,
            &format!("{name}-forker"),
            &format!("{name}-forker@example.test"),
            "unused",
            "Fork author",
        )
        .await
        .unwrap();
        let fork = crate::repo::service::fork_repo(
            &f.db,
            forker.id,
            None,
            None,
            &f.owner.username,
            &f.repository,
            &crate::blob_storage::LocalBlobStorage::new(&f.repo_root),
            &f.repo_root,
            &Default::default(),
        )
        .await
        .unwrap();
        let fork_path = f
            .repo_root
            .join(format!("{}/{}.git", forker.username, fork.repo.name));
        let mut pr: pull_request::ActiveModel = pull_request::Entity::find_by_id(f.pr.id)
            .one(&f.db)
            .await
            .unwrap()
            .unwrap()
            .into();
        pr.head_repo_id = Set(Some(fork.repo.id));
        pr.author_id = Set(forker.id);
        f.pr = pr.update(&f.db).await.unwrap();
        (f, base, fork_path)
    }

    async fn approve(f: &Fixture, approver: i64) {
        let pr = pull_request::Entity::find_by_id(f.pr.id)
            .one(&f.db)
            .await
            .unwrap()
            .unwrap();
        assert!(pull_request_ops::approve_ci_for_head(
            &f.db,
            pr.id,
            pr.head_sha.as_deref().unwrap(),
            approver,
        )
        .await
        .unwrap());
    }

    async fn pipelines(f: &Fixture) -> Vec<pipeline::Model> {
        rg_db::ops::pipeline_ops::list_pipelines_by_repo_paginated(&f.db, f.repository.id, 0, 50)
            .await
            .unwrap()
            .0
    }

    async fn run(f: &Fixture) -> MergeQueueProcessResult {
        let result =
            process_repository_with_ci(&f.db, &f.repo_root, &f.repository, &ci(&PendingCi)).await;
        assert!(result.error.is_none(), "{:?}", result.error);
        result.done
    }

    #[tokio::test]
    async fn enqueue_does_not_approve_a_fork_head_to_run_ci() {
        let (f, base, _) = fork_fixture("q-fork-first").await;
        let done = run(&f).await;
        assert_eq!(done.failed, vec![f.pr.id]);
        assert!(done.merged.is_empty());
        assert!(
            pipelines(&f).await.is_empty(),
            "unapproved code acquired base CI authority"
        );
        assert_eq!(rev_parse(&f, "refs/heads/main"), base);
    }

    #[tokio::test]
    async fn an_approved_unchanged_fork_head_can_run_and_merge() {
        let (f, base, _) = fork_fixture("q-fork-approved").await;
        approve(&f, f.owner.id).await;
        assert!(run(&f).await.waiting_reason.is_some());
        let created = pipelines(&f).await;
        assert_eq!(created.len(), 1);
        assert_eq!(created[0].repo_id, f.repository.id);
        rg_db::ops::pipeline_ops::update_pipeline_status(
            &f.db,
            created[0].id,
            "success",
            None,
            None,
        )
        .await
        .unwrap();
        let done = run(&f).await;
        assert_eq!(done.merged, vec![f.pr.id]);
        assert_ne!(rev_parse(&f, "refs/heads/main"), base);
        assert_eq!(pipelines(&f).await.len(), 1);
    }

    async fn queue_entry(f: &Fixture) -> merge_queue_entry::Model {
        merge_queue_ops::find_by_pr(&f.db, f.pr.id)
            .await
            .unwrap()
            .unwrap()
    }

    #[tokio::test]
    async fn a_commit_the_fork_does_not_have_fails_the_entry() {
        let (f, base, _) = fork_fixture("q-fork-gone").await;
        let gone = "1".repeat(40);
        assert!(pull_request_ops::compare_and_swap_open_head_sha(
            &f.db,
            f.pr.id,
            f.pr.head_sha.as_deref(),
            Some(&gone),
        )
        .await
        .unwrap()
        .is_some());
        approve(&f, f.owner.id).await;
        let done = run(&f).await;
        assert_eq!(done.failed, vec![f.pr.id]);
        let reason = queue_entry(&f).await.failure_reason.unwrap_or_default();
        assert!(reason.contains("fork"), "{reason}");
        assert!(
            !reason.contains(&*f.repo_root.to_string_lossy()),
            "{reason}"
        );
        assert_eq!(rev_parse(&f, "refs/heads/main"), base);
    }

    /// The database says the fork is there, so its files may be back in a minute.
    #[tokio::test]
    async fn a_fork_that_cannot_be_read_is_tried_again() {
        let (f, base, fork_path) = fork_fixture("q-fork-unread").await;
        approve(&f, f.owner.id).await;
        let away = fork_path.with_extension("away");
        std::fs::rename(&fork_path, &away).unwrap();
        let pass =
            process_repository_with_ci(&f.db, &f.repo_root, &f.repository, &ci(&PendingCi)).await;
        assert!(pass.error.is_some());
        assert!(pass.done.failed.is_empty());
        let entry = queue_entry(&f).await;
        assert_eq!(entry.status, "queued");
        assert!(entry.failing_since.is_some());

        std::fs::rename(&away, &fork_path).unwrap();
        assert!(run(&f).await.waiting_reason.is_some());
        let entry = queue_entry(&f).await;
        assert!(entry.merge_group_pipeline_id.is_some());
        assert_eq!(entry.failing_since, None);
        assert_eq!(rev_parse(&f, "refs/heads/main"), base);
    }

    /// Under its old name there may be another repository, without the commit.
    #[tokio::test]
    async fn an_entry_waits_while_its_fork_is_being_moved() {
        let (f, base, fork_path) = fork_fixture("q-fork-moving").await;
        approve(&f, f.owner.id).await;
        let fork = Subject::Repository(f.pr.head_repo_id.unwrap());
        let moving = operation_lock::take(&f.repo_root, fork).await.unwrap();
        let away = fork_path.with_extension("away");
        std::fs::rename(&fork_path, &away).unwrap();
        assert!(run(&f).await.waiting_reason.is_some());
        let entry = queue_entry(&f).await;
        assert_eq!(entry.status, "queued");
        assert!(entry.failing_since.is_some(), "it does not wait for ever");
        assert_eq!(entry.merge_group_pipeline_id, None);

        std::fs::rename(&away, &fork_path).unwrap();
        drop(moving);
        assert!(run(&f).await.waiting_reason.is_some());
        let entry = queue_entry(&f).await;
        assert!(entry.merge_group_pipeline_id.is_some());
        assert_eq!(entry.failing_since, None);
        assert_eq!(rev_parse(&f, "refs/heads/main"), base);
    }

    /// Otherwise a pull request behind it could be merged first.
    #[tokio::test]
    async fn a_merge_that_meets_its_own_repository_busy_stops_the_queue() {
        let (f, base, _) = fork_fixture("q-busy-merge").await;
        let fork = f.pr.head_repo_id.unwrap();
        for (busy, is_passed_over) in [(f.repository.id, false), (fork, true)] {
            let busy = Subject::Repository(busy);
            let _busy = operation_lock::take(&f.repo_root, busy).await.unwrap();
            let merge = Subject::Merge(f.pr.id);
            let lock = operation_lock::take(&f.repo_root, merge).await.unwrap();
            let error = service::merge_pr_holding(
                &crate::db::Db::new(f.db.clone(), f.db.clone()),
                &f.repo_root,
                f.repository.id,
                f.pr.number,
                f.owner.id,
                MergeStrategy::Merge,
                None,
                None,
                None,
                &Default::default(),
                &lock,
            )
            .await
            .expect_err("it is not there to be merged");
            assert!(operation_lock::is_busy(&error), "{error:#}");
            assert!(crate::error::client_facing_message(&error).is_some());
            let step = after_busy_merge(&error);
            assert_eq!(matches!(step, Step::PassOver), is_passed_over, "{error:#}");
        }
        assert_eq!(rev_parse(&f, "refs/heads/main"), base);
    }

    /// Whose fork is busy, and for how long, is not up to the repository.
    #[tokio::test]
    async fn a_busy_fork_keeps_only_its_own_entry_waiting() {
        let (f, _, _) = fork_fixture("q-fork-busy").await;
        approve(&f, f.owner.id).await;
        let second = queue_a_second(&f).await;
        let fork = Subject::Repository(f.pr.head_repo_id.unwrap());
        let _busy = operation_lock::take(&f.repo_root, fork).await.unwrap();
        let pass = || async {
            let ci = ci(&NoCiConfig);
            process_repository_with_ci(&f.db, &f.repo_root, &f.repository, &ci).await
        };

        let first = pass().await;
        assert!(first.error.is_none(), "{:?}", first.error);
        assert_eq!(first.done.merged, [second], "{:?}", first.done);
        assert!(first.done.waiting_reason.is_some());
        let since = queue_entry(&f).await.failing_since;
        assert!(since.is_some());
        assert!(pass().await.done.failed.is_empty());
        assert_eq!(queue_entry(&f).await.failing_since, since);

        f.db.execute_unprepared(
            "UPDATE merge_queue_entries SET failing_since = '2026-01-01T00:00:00+00:00' \
             WHERE failing_since IS NOT NULL",
        )
        .await
        .unwrap();
        assert_eq!(pass().await.done.failed, [f.pr.id]);
        let entry = queue_entry(&f).await;
        assert_eq!(entry.status, "failed");
        assert_eq!(entry.failure_reason.as_deref(), Some(BUSY_FORK_REASON));
    }

    #[tokio::test]
    async fn a_new_fork_head_cannot_rebuild_ci_under_an_old_approval() {
        let (f, base, fork_path) = fork_fixture("q-fork-moved").await;
        approve(&f, f.owner.id).await;
        assert!(run(&f).await.waiting_reason.is_some());
        let old_pipeline = pipelines(&f).await.remove(0);
        let old = f.pr.head_sha.as_deref().unwrap();
        let tree = git()
            .run(&["rev-parse", &format!("{old}^{{tree}}")], Some(&fork_path))
            .unwrap();
        tree.ensure_success().unwrap();
        let tree = tree.stdout_str().trim().to_string();
        let moved = git()
            .run_with_env(
                &["commit-tree", &tree, "-p", old, "-m", "unapproved head"],
                Some(&fork_path),
                &[
                    ("GIT_AUTHOR_NAME", "Fork"),
                    ("GIT_AUTHOR_EMAIL", "fork@example.test"),
                    ("GIT_COMMITTER_NAME", "Fork"),
                    ("GIT_COMMITTER_EMAIL", "fork@example.test"),
                ],
            )
            .unwrap();
        moved.ensure_success().unwrap();
        let moved = moved.stdout_str().trim().to_string();
        git()
            .run(
                &["update-ref", "refs/heads/feature", &moved],
                Some(&fork_path),
            )
            .unwrap()
            .ensure_success()
            .unwrap();
        assert!(pull_request_ops::compare_and_swap_open_head_sha(
            &f.db,
            f.pr.id,
            Some(old),
            Some(&moved),
        )
        .await
        .unwrap()
        .is_some());
        let done = run(&f).await;
        assert_eq!(done.failed, vec![f.pr.id]);
        assert!(done.merged.is_empty());
        let remaining = pipelines(&f).await;
        assert_eq!(
            remaining.len(),
            1,
            "unapproved replacement head created another pipeline"
        );
        assert_eq!(remaining[0].id, old_pipeline.id);
        assert_eq!(remaining[0].status, "canceled");
        assert_eq!(rev_parse(&f, "refs/heads/main"), base);
    }

    #[tokio::test]
    async fn a_green_group_still_requires_a_current_human_approver_with_write_access() {
        for change in ["permission", "disabled", "bot"] {
            let (f, base, _) = fork_fixture(&format!("q-fork-{change}")).await;
            let approver = rg_db::ops::user_ops::create_user(
                &f.db,
                "reviewer",
                "reviewer@example.test",
                "unused",
                "Reviewer",
            )
            .await
            .unwrap();
            rg_db::ops::repo_collaborator_ops::create(
                &f.db,
                rg_db::entities::repo_collaborator::ActiveModel {
                    repo_id: Set(f.repository.id),
                    user_id: Set(approver.id),
                    permission: Set("write".to_string()),
                    created_at: Set(Utc::now()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            approve(&f, approver.id).await;
            assert!(run(&f).await.waiting_reason.is_some());
            let created = pipelines(&f).await;
            assert_eq!(created.len(), 1);
            rg_db::ops::pipeline_ops::update_pipeline_status(
                &f.db,
                created[0].id,
                "success",
                None,
                None,
            )
            .await
            .unwrap();
            if change == "permission" {
                rg_db::ops::repo_collaborator_ops::delete_by_repo_and_user(
                    &f.db,
                    None,
                    f.repository.id,
                    approver.id,
                )
                .await
                .unwrap();
                crate::repo::service::invalidate_perm_cache_user(
                    &f.db,
                    f.repository.id,
                    approver.id,
                );
            } else {
                let mut changed: rg_db::entities::user::ActiveModel = approver.into();
                if change == "disabled" {
                    changed.is_active = Set(false);
                } else {
                    changed.bot_owner_id = Set(Some(f.owner.id));
                }
                changed.update(&f.db).await.unwrap();
            }
            let done = run(&f).await;
            assert_eq!(done.failed, vec![f.pr.id], "{change}");
            assert!(done.merged.is_empty(), "{change}");
            assert_eq!(rev_parse(&f, "refs/heads/main"), base, "{change}");
            assert_eq!(pipelines(&f).await.len(), 1, "{change}");
        }
    }

    async fn private_contributor_fixture(name: &str) -> (Fixture, String, PathBuf, i64) {
        let (mut f, base, path) = fork_fixture(name).await;
        let source_id = f.pr.head_repo_id.unwrap();
        let source = repository::Entity::find_by_id(source_id)
            .one(&f.db)
            .await
            .unwrap()
            .unwrap();
        let mut source: repository::ActiveModel = source.into();
        source.is_private = Set(true);
        source.update(&f.db).await.unwrap();
        let author = rg_db::ops::user_ops::create_user(
            &f.db,
            "contributor",
            "contributor@example.test",
            "unused",
            "Contributor",
        )
        .await
        .unwrap();
        let mut pr: pull_request::ActiveModel = f.pr.into();
        pr.author_id = Set(author.id);
        f.pr = pr.update(&f.db).await.unwrap();
        set_source_role(&f, author.id, Some("write")).await;
        (f, base, path, author.id)
    }

    async fn set_source_role(f: &Fixture, user_id: i64, role: Option<&str>) {
        let source_id = f.pr.head_repo_id.unwrap();
        rg_db::ops::repo_collaborator_ops::delete_by_repo_and_user(&f.db, None, source_id, user_id)
            .await
            .unwrap();
        if let Some(role) = role {
            rg_db::ops::repo_collaborator_ops::create(
                &f.db,
                rg_db::entities::repo_collaborator::ActiveModel {
                    repo_id: Set(source_id),
                    user_id: Set(user_id),
                    permission: Set(role.into()),
                    created_at: Set(Utc::now()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        }
        // Clear a cached refusal when granting write. Revocation deliberately
        // gets no invalidation: source publication must re-read the grant.
        if role == Some("write") {
            crate::repo::service::invalidate_perm_cache_user(&f.db, source_id, user_id);
        }
    }

    fn advance_private_branch(path: &Path, parent: &str, label: &str) -> String {
        let tree = git()
            .run(&["rev-parse", &format!("{parent}^{{tree}}")], Some(path))
            .unwrap();
        tree.ensure_success().unwrap();
        let tree = tree.stdout_str().trim().to_string();
        let output = git()
            .run_with_env(
                &["commit-tree", &tree, "-p", parent, "-m", label],
                Some(path),
                &[
                    ("GIT_AUTHOR_NAME", "Private source"),
                    ("GIT_AUTHOR_EMAIL", "source@example.test"),
                    ("GIT_COMMITTER_NAME", "Private source"),
                    ("GIT_COMMITTER_EMAIL", "source@example.test"),
                ],
            )
            .unwrap();
        output.ensure_success().unwrap();
        let head = output.stdout_str().trim().to_string();
        git()
            .run(&["update-ref", "refs/heads/feature", &head], Some(path))
            .unwrap()
            .ensure_success()
            .unwrap();
        head
    }

    fn base_holds(f: &Fixture, sha: &str) -> bool {
        let base_path = f
            .repo_root
            .join(format!("{}/{}.git", f.owner.username, f.repository.name));
        git()
            .run(
                &["cat-file", "-e", &format!("{sha}^{{commit}}")],
                Some(&base_path),
            )
            .unwrap()
            .success()
    }

    #[tokio::test]
    async fn a_private_fork_requires_write_to_start_and_keep_publishing() {
        let (f, base, source_path, author) = private_contributor_fixture("source-withdrawn").await;
        let source_id = f.pr.head_repo_id.unwrap();
        let h2 =
            advance_private_branch(&source_path, f.pr.head_sha.as_deref().unwrap(), "legal H2");
        let refreshed =
            crate::pull_request::refresh_open_heads(&f.db, source_id, "feature", Some(&h2), |_| {
                std::future::ready(Ok(crate::pull_request::HeadConsent::Stands))
            })
            .await
            .unwrap();
        assert_eq!(refreshed.open_prs.len(), 1);
        assert_eq!(refreshed.open_prs[0].head_sha.as_deref(), Some(h2.as_str()));
        let before = service::compute_diff(&f.db, &f.repo_root, f.repository.id, f.pr.number)
            .await
            .unwrap();
        assert!(!before.head_source_unavailable);
        assert!(base_holds(&f, &h2));
        approve(&f, f.owner.id).await;

        set_source_role(&f, author, Some("read")).await;
        let refusal = service::create_pr(
            &f.db,
            &f.repo_root,
            f.repository.id,
            author,
            "reader channel".into(),
            None,
            "feature".into(),
            "main".into(),
            Some(source_id),
            false,
            None,
            None,
            None,
        )
        .await
        .unwrap_err();
        assert!(refusal.is::<crate::error::Forbidden>());
        let h3 = advance_private_branch(&source_path, &h2, "private H3 after downgrade");
        assert!(!base_holds(&f, &h3));
        let refreshed =
            crate::pull_request::refresh_open_heads(&f.db, source_id, "feature", Some(&h3), |_| {
                std::future::ready(Ok(crate::pull_request::HeadConsent::Stands))
            })
            .await
            .unwrap();
        assert!(refreshed.open_prs.is_empty());
        assert_eq!(
            super::super::fork_source::advance_open_heads(
                &f.db,
                source_id,
                "feature",
                &h2,
                &h3,
                |_| std::future::ready(Ok(crate::pull_request::HeadConsent::Stands))
            )
            .await
            .unwrap(),
            0,
            "a different PR's suggestion must not advance this channel"
        );
        let frozen = pull_request::Entity::find_by_id(f.pr.id)
            .one(&f.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(frozen.head_sha.as_deref(), Some(h2.as_str()));
        let diff = service::compute_diff(&f.db, &f.repo_root, f.repository.id, f.pr.number)
            .await
            .unwrap();
        assert!(diff.head_source_unavailable);
        assert_eq!(
            serde_json::to_value(&diff.files_changed).unwrap(),
            serde_json::to_value(&before.files_changed).unwrap()
        );
        let merge = service::merge_pr(
            &f.db,
            &f.repo_root,
            f.repository.id,
            f.pr.number,
            f.owner.id,
            MergeStrategy::Merge,
            Some(&h2),
            None,
            &Default::default(),
        )
        .await
        .unwrap_err();
        assert!(merge.is::<crate::error::HeadSourceUnavailable>());
        let done = run(&f).await;
        assert_eq!(done.failed, vec![f.pr.id]);
        assert!(pipelines(&f).await.is_empty());
        assert_eq!(rev_parse(&f, "refs/heads/main"), base);
        assert!(
            !base_holds(&f, &h3),
            "a blocked diff/merge/queue imported the private commit"
        );

        set_source_role(&f, author, Some("write")).await;
        let refreshed =
            crate::pull_request::refresh_open_heads(&f.db, source_id, "feature", Some(&h3), |_| {
                std::future::ready(Ok(crate::pull_request::HeadConsent::Stands))
            })
            .await
            .unwrap();
        assert_eq!(refreshed.open_prs[0].head_sha.as_deref(), Some(h3.as_str()));
        assert!(
            !service::compute_diff(&f.db, &f.repo_root, f.repository.id, f.pr.number)
                .await
                .unwrap()
                .head_source_unavailable
        );
        assert!(base_holds(&f, &h3));
    }

    #[tokio::test]
    async fn an_unfetched_frozen_head_is_a_conflict_without_reading_the_source() {
        for change in ["revoked", "inactive", "ownerless", "deleted"] {
            let (f, _, source_path, author) =
                private_contributor_fixture(&format!("unfetched-{change}")).await;
            let head = advance_private_branch(
                &source_path,
                f.pr.head_sha.as_deref().unwrap(),
                "unfetched legal head",
            );
            crate::pull_request::refresh_open_heads(
                &f.db,
                f.pr.head_repo_id.unwrap(),
                "feature",
                Some(&head),
                |_| std::future::ready(Ok(crate::pull_request::HeadConsent::Stands)),
            )
            .await
            .unwrap();
            assert!(!base_holds(&f, &head));
            match change {
                "revoked" => set_source_role(&f, author, None).await,
                "inactive" => {
                    let user = rg_db::ops::user_ops::find_by_id(&f.db, author)
                        .await
                        .unwrap()
                        .unwrap();
                    let mut user: rg_db::entities::user::ActiveModel = user.into();
                    user.is_active = Set(false);
                    user.update(&f.db).await.unwrap();
                }
                // A bot, and the person it answers to is disabled.
                "ownerless" => {
                    let keeper = rg_db::ops::user_ops::create_user(
                        &f.db,
                        "bot-keeper",
                        "bot-keeper@example.test",
                        "unused",
                        "Bot Keeper",
                    )
                    .await
                    .unwrap();
                    let user = rg_db::ops::user_ops::find_by_id(&f.db, author)
                        .await
                        .unwrap()
                        .unwrap();
                    let mut user: rg_db::entities::user::ActiveModel = user.into();
                    user.bot_owner_id = Set(Some(keeper.id));
                    user.update(&f.db).await.unwrap();
                    let mut keeper: rg_db::entities::user::ActiveModel = keeper.into();
                    keeper.is_active = Set(false);
                    keeper.update(&f.db).await.unwrap();
                }
                _ => {
                    let source = repository::Entity::find_by_id(f.pr.head_repo_id.unwrap())
                        .one(&f.db)
                        .await
                        .unwrap()
                        .unwrap();
                    let mut source: repository::ActiveModel = source.into();
                    source.deleted_at = Set(Some(Utc::now()));
                    source.update(&f.db).await.unwrap();
                }
            }
            // Even a broken/missing source directory must not be accessed here.
            std::fs::rename(&source_path, source_path.with_extension("withdrawn")).unwrap();
            let error = service::compute_diff(&f.db, &f.repo_root, f.repository.id, f.pr.number)
                .await
                .unwrap_err();
            assert!(
                error.is::<crate::error::HeadSourceUnavailable>(),
                "{change}: {error:#}"
            );
            assert!(!base_holds(&f, &head));
        }
    }
}

/// card_8b3d6710eaa7: a repository has one queue, and an entry nobody can merge
/// used to stand at the head of it until a person took it out.
#[cfg(test)]
mod stuck_entry_tests {
    use super::bounded::process_repository_with_ci;
    use super::fork_merge_group_approval_tests::PendingCi;
    use super::merge_group_config_refusal_tests::ci;
    use super::merge_group_ref_cleanup_tests::{completed, fixture, git, Fixture, Moving};
    use super::merged_ref_survives_entry_settlement_tests::{
        make_mergeable, repo_path, rev_parse, NoCiConfig,
    };
    use super::*;
    use sea_orm::{ActiveModelTrait, ColumnTrait, ConnectionTrait, NotSet, QueryFilter, Statement};

    fn commit(fixture: &Fixture, args: &[&str]) -> String {
        let output = git()
            .run_with_env(
                &[&["commit-tree", "main^{tree}"][..], args].concat(),
                Some(&repo_path(fixture)),
                &[
                    ("GIT_AUTHOR_NAME", "Queue"),
                    ("GIT_AUTHOR_EMAIL", "queue@example.invalid"),
                    ("GIT_COMMITTER_NAME", "Queue"),
                    ("GIT_COMMITTER_EMAIL", "queue@example.invalid"),
                ],
            )
            .expect("commit-tree");
        output.ensure_success().expect("commit-tree");
        output.stdout_str().trim().to_string()
    }

    /// The fixture's pull request at the head of the queue, and a sound one right
    /// behind it, whose id is returned.
    async fn two_queued(name: &str) -> (Fixture, i64) {
        let fixture = fixture(name).await;
        make_mergeable(&fixture).await;
        let second = queue_a_second(&fixture).await;
        (fixture, second)
    }

    /// Queue a sound pull request of the repository itself, whose id is returned.
    pub(super) async fn queue_a_second(fixture: &Fixture) -> i64 {
        let head = commit(fixture, &["-p", "main", "-m", "second"]);
        git()
            .run(
                &["update-ref", "refs/heads/second", &head],
                Some(&repo_path(fixture)),
            )
            .expect("publish the second branch")
            .ensure_success()
            .expect("publish the second branch");
        let mut second: pull_request::ActiveModel = fixture.pr.clone().into();
        second.id = NotSet;
        second.number = Set(2);
        second.head_branch = Set("second".into());
        second.head_sha = Set(Some(head));
        // The first may come from a fork.
        second.head_repo_id = Set(None);
        second.author_id = Set(fixture.owner.id);
        let second = second.insert(&fixture.db).await.expect("open a second one");
        merge_queue_ops::enqueue(
            &fixture.db,
            fixture.repository.id,
            second.id,
            fixture.owner.id,
            "merge",
        )
        .await
        .expect("enqueue")
        .expect("the pull request is there");
        second.id
    }

    async fn pass(fixture: &Fixture) -> MergeQueueRun<MergeQueueProcessResult> {
        process_repository_with_ci(
            &fixture.db,
            &fixture.repo_root,
            &fixture.repository,
            &ci(&NoCiConfig),
        )
        .await
    }

    async fn execute(fixture: &Fixture, sql: &str) {
        fixture.db.execute_unprepared(sql).await.expect(sql);
    }

    async fn first_entry(fixture: &Fixture) -> merge_queue_entry::Model {
        merge_queue_ops::find_by_pr(&fixture.db, fixture.pr.id)
            .await
            .expect("read the entry")
            .expect("the entry stays")
    }

    async fn failing_since(fixture: &Fixture) -> Option<String> {
        fixture
            .db
            .query_one_raw(Statement::from_string(
                fixture.db.get_database_backend(),
                format!(
                    "SELECT failing_since FROM merge_queue_entries WHERE pr_id = {}",
                    fixture.pr.id
                ),
            ))
            .await
            .expect("read since when it fails")
            .expect("the entry stays")
            .try_get("", "failing_since")
            .expect("a time or nothing")
    }

    /// The pass was asked for with the row as it was before.
    #[tokio::test]
    async fn an_entry_is_served_where_its_repository_is_now() {
        let mut fixture = fixture("queue-renamed").await;
        let base = make_mergeable(&fixture).await;
        Moving::begin(&fixture).await.end(&fixture).await;
        // The next one to take the name has no branch to merge into.
        let other = repo_path(&fixture);
        std::fs::create_dir_all(&other).expect("make a directory");
        git()
            .run(&["init", "-q", "--bare", "."], Some(&other))
            .expect("make another repository")
            .ensure_success()
            .expect("make another repository");

        let done = completed(pass(&fixture).await, "the pass is served");
        assert!(done.failed.is_empty(), "{:?}", done.failed);
        assert_eq!(done.merged, [fixture.pr.id]);
        let refs = git().run(&["for-each-ref"], Some(&other)).expect("refs");
        assert_eq!(refs.stdout_str(), "", "the other one was written to");
        fixture.repository.name = Moving::TO.into();
        assert_ne!(rev_parse(&fixture, "refs/heads/main"), base);
    }

    #[tokio::test]
    async fn an_entry_waits_while_its_repository_is_being_moved() {
        let fixture = fixture("queue-moving").await;
        make_mergeable(&fixture).await;
        let moving = Moving::begin(&fixture).await;

        let done = completed(pass(&fixture).await, "to wait is not to fail");
        assert!(done.waiting_reason.is_some());
        assert_eq!((&done.merged, &done.failed), (&vec![], &vec![]));
        let entry = first_entry(&fixture).await;
        assert_eq!(
            (entry.status.as_str(), entry.failing_since),
            ("queued", None)
        );

        moving.end(&fixture).await;
        let done = completed(pass(&fixture).await, "the pass is served");
        assert_eq!(done.merged, [fixture.pr.id]);
    }

    /// What will not become better by itself ends the entry, in words for the
    /// person who has to do something about it.
    #[tokio::test]
    async fn an_entry_that_cannot_be_merged_fails_and_the_next_one_is_merged() {
        for (name, says) in [
            ("queue-no-base", "'gone'"),
            ("queue-no-head", "no commit"),
            ("queue-unrelated", "no history in common"),
        ] {
            let (fixture, second) = two_queued(name).await;
            let broken = match name {
                "queue-no-base" => "base_branch = 'gone'".to_string(),
                "queue-no-head" => "head_sha = NULL".to_string(),
                _ => format!("head_sha = '{}'", commit(&fixture, &["-m", "alone"])),
            };
            execute(
                &fixture,
                &format!(
                    "UPDATE pull_requests SET {broken} WHERE id = {}",
                    fixture.pr.id
                ),
            )
            .await;

            let run = pass(&fixture).await;

            assert!(run.error.is_none(), "{name}: {:?}", run.error);
            assert_eq!(run.done.failed, vec![fixture.pr.id], "{name}");
            assert_eq!(run.done.merged, vec![second], "{name}");
            let entry = first_entry(&fixture).await;
            assert_eq!(entry.status, "failed", "{name}");
            let reason = entry.failure_reason.unwrap_or_default();
            assert!(reason.contains(says), "{name}: {reason}");
        }
    }

    /// card_c454ed1bcbee: a group that has failed cannot pass any more, whatever
    /// comes of a job that waits for an approval beside the failure. One still at
    /// work is left to finish.
    #[tokio::test]
    async fn a_failed_group_does_not_wait_for_an_approval() {
        use rg_db::ops::pipeline_ops;

        for waits in ["waiting_approval", "manual"] {
            let (fixture, second) = two_queued(&format!("queue-failed-{waits}")).await;
            let pass = || async {
                process_repository_with_ci(
                    &fixture.db,
                    &fixture.repo_root,
                    &fixture.repository,
                    &ci(&PendingCi),
                )
                .await
            };
            assert!(pass().await.error.is_none());
            let pipeline = first_entry(&fixture)
                .await
                .merge_group_pipeline_id
                .expect("the group has a pipeline");
            let mut stages = Vec::new();
            for (order, name) in [(0, "test"), (1, "deploy")] {
                let stage = pipeline_ops::create_stage(&fixture.db, pipeline, name, order)
                    .await
                    .unwrap();
                stages.push(stage.id);
            }
            let set_pipeline = |status: &'static str| {
                pipeline_ops::update_pipeline_status(&fixture.db, pipeline, status, None, None)
            };
            let set_stage = |id: i64, status: &'static str| {
                pipeline_ops::update_stage_status(&fixture.db, id, status, None, None)
            };

            set_stage(stages[1], waits).await.unwrap();
            set_pipeline(waits).await.unwrap();
            let run = pass().await;
            assert!(run.error.is_none(), "{waits}: {:?}", run.error);
            assert!(run.done.failed.is_empty(), "{waits}: nothing has failed");

            set_stage(stages[0], "failed").await.unwrap();
            set_pipeline("running").await.unwrap();
            assert!(
                pass().await.done.failed.is_empty(),
                "{waits}: still at work"
            );

            set_pipeline(waits).await.unwrap();
            let run = pass().await;
            assert!(run.error.is_none(), "{waits}: {:?}", run.error);
            assert_eq!(run.done.failed, vec![fixture.pr.id], "{waits}");
            let entry = first_entry(&fixture).await;
            assert_eq!(entry.status, "failed", "{waits}");
            let reason = entry.failure_reason.unwrap_or_default();
            assert!(reason.contains("has failed"), "{waits}: {reason}");
            let next = merge_queue_ops::find_by_pr(&fixture.db, second)
                .await
                .unwrap()
                .unwrap();
            assert!(
                next.merge_group_pipeline_id.is_some(),
                "{waits}: the next pull request is verified"
            );
        }
    }

    /// W24JG-R1: nor when the pipeline shows no gate, because a job beside the one to
    /// be approved waits for the concurrency group that one holds. Nobody may approve
    /// a job of a failed group, so neither would ever go on.
    #[tokio::test]
    async fn a_failed_group_does_not_wait_for_a_job_behind_an_approval() {
        use rg_db::ops::{pipeline_concurrency_ops, pipeline_condition_ops, pipeline_ops};

        let (fixture, _) = two_queued("queue-failed-group").await;
        let pass = || async {
            process_repository_with_ci(
                &fixture.db,
                &fixture.repo_root,
                &fixture.repository,
                &ci(&PendingCi),
            )
            .await
        };
        assert!(pass().await.error.is_none());
        let pipeline = first_entry(&fixture)
            .await
            .merge_group_pipeline_id
            .expect("the group has a pipeline");
        let stage = pipeline_ops::create_stage(&fixture.db, pipeline, "build", 0)
            .await
            .unwrap()
            .id;
        let mut jobs = Vec::new();
        for name in ["test", "prod", "staging"] {
            let job = pipeline_ops::create_job(
                &fixture.db,
                stage,
                name,
                "true",
                None,
                None,
                None,
                None,
                None,
                None,
                false,
                None,
                None,
                None,
            )
            .await
            .unwrap();
            jobs.push(job.id);
        }
        let set_job = |id: i64, status: &'static str| {
            pipeline_ops::update_job_result(&fixture.db, id, status, None, None, None, None)
        };
        for id in &jobs[1..] {
            pipeline_condition_ops::set_deferred_condition(&fixture.db, *id, "{}")
                .await
                .unwrap();
            let held = pipeline_ops::get_job(&fixture.db, *id)
                .await
                .unwrap()
                .unwrap();
            let joining = pipeline_concurrency_ops::JobJoining {
                joining: pipeline_concurrency_ops::Joining {
                    group: "deploy",
                    cancel_in_progress: false,
                    roll_up: true,
                },
                seen: None,
                looks_again: false,
            };
            let released = pipeline_condition_ops::release_deferred_job(
                &fixture.db,
                &held,
                Some(joining),
                |tx| async move { (tx, Ok(())) },
            )
            .await
            .unwrap();
            assert!(matches!(
                released,
                pipeline_condition_ops::Release::Released(_)
            ));
        }
        set_job(jobs[1], "waiting_approval").await.unwrap();
        pipeline_ops::update_pipeline_status(&fixture.db, pipeline, "running", None, None)
            .await
            .unwrap();

        set_job(jobs[0], "running").await.unwrap();
        assert!(pass().await.done.failed.is_empty(), "nothing has failed");
        set_job(jobs[0], "failed").await.unwrap();
        // The one at the head of the group is at work.
        set_job(jobs[1], "running").await.unwrap();
        assert!(pass().await.done.failed.is_empty(), "still at work");
        set_job(jobs[1], "waiting_approval").await.unwrap();
        let run = pass().await;
        assert!(run.error.is_none(), "{:?}", run.error);
        assert_eq!(run.done.failed, vec![fixture.pr.id]);
        assert_eq!(first_entry(&fixture).await.status, "failed");
    }

    /// card_b08d0e7e64a8: no approval brings back a branch, so what cannot be
    /// merged is not left at the head of the queue to wait for one.
    #[tokio::test]
    async fn an_entry_that_cannot_be_merged_does_not_wait_for_approvals() {
        for (name, broken, says) in [
            ("queue-gone-protected", "", "'protected'"),
            ("queue-headless-protected", ", head_sha = NULL", "no commit"),
        ] {
            let (fixture, second) = two_queued(name).await;
            let main = rev_parse(&fixture, "refs/heads/main");
            let path = repo_path(&fixture);
            git()
                .run(
                    &["update-ref", "refs/heads/protected", &main],
                    Some(path.as_path()),
                )
                .expect("make the protected branch")
                .ensure_success()
                .expect("make the protected branch");
            crate::branch_protection::service::create_protection(
                &fixture.db,
                None,
                fixture.repository.id,
                "protected".to_string(),
                true,
                false,
                None,
                true,
                Some(2),
                false,
                false,
                None,
            )
            .await
            .expect("protect the base branch");
            execute(
                &fixture,
                &format!(
                    "UPDATE pull_requests SET base_branch = 'protected'{broken} WHERE id = {}",
                    fixture.pr.id
                ),
            )
            .await;
            if broken.is_empty() {
                // While the branch is there, the entry does wait for approvals.
                let run = pass(&fixture).await;
                assert!(run.done.waiting_reason.is_some(), "{:?}", run.done);
                assert_eq!(first_entry(&fixture).await.status, "queued");
                git()
                    .run(
                        &["update-ref", "-d", "refs/heads/protected"],
                        Some(path.as_path()),
                    )
                    .expect("delete the protected branch")
                    .ensure_success()
                    .expect("delete the protected branch");
            }

            let run = pass(&fixture).await;

            assert!(run.error.is_none(), "{name}: {:?}", run.error);
            assert_eq!(run.done.failed, vec![fixture.pr.id], "{name}");
            assert_eq!(run.done.merged, vec![second], "{name}");
            let reason = first_entry(&fixture)
                .await
                .failure_reason
                .unwrap_or_default();
            assert!(reason.contains(says), "{name}: {reason}");
        }
    }

    /// Anything else may pass: the entry keeps its place, the ones behind it do
    /// not wait for it, and after an hour of nothing else it fails too.
    #[tokio::test]
    async fn an_entry_that_keeps_breaking_is_passed_over_and_given_up_after_an_hour() {
        let (fixture, second) = two_queued("queue-breaking").await;
        execute(
            &fixture,
            &format!(
                "UPDATE merge_queue_entries SET strategy = 'no-such-strategy' WHERE pr_id = {}",
                fixture.pr.id
            ),
        )
        .await;

        let run = pass(&fixture).await;
        assert!(run.error.is_some(), "whoever runs the pass hears of it");
        assert_eq!(run.done.merged, vec![second], "{:?}", run.done);
        assert!(run.done.failed.is_empty(), "{:?}", run.done);
        assert_eq!(first_entry(&fixture).await.status, "queued");
        let since = failing_since(&fixture).await;
        assert!(since.is_some());

        assert!(pass(&fixture).await.error.is_some());
        assert_eq!(first_entry(&fixture).await.status, "queued");
        assert_eq!(
            failing_since(&fixture).await,
            since,
            "the first time counts"
        );

        execute(
            &fixture,
            "UPDATE merge_queue_entries SET failing_since = '2026-01-01T00:00:00+00:00'",
        )
        .await;
        let run = pass(&fixture).await;
        assert!(run.error.is_none(), "{:?}", run.error);
        assert_eq!(run.done.failed, vec![fixture.pr.id]);
        let entry = first_entry(&fixture).await;
        assert_eq!(entry.status, "failed");
        let reason = entry.failure_reason.expect("a reason for the page");
        assert!(!reason.contains("no-such-strategy"), "{reason}");
        let events = rg_db::ops::pr_event_ops::list_by_pr(&fixture.db, fixture.pr.id)
            .await
            .expect("list the events");
        assert!(
            events
                .iter()
                .any(|event| event.event_type == "merge_queue_failed"
                    && event.body.as_deref() == Some(reason.as_str())),
            "{events:?}"
        );
    }

    /// The hour is one of failures without a break, about one head and one
    /// request.
    #[tokio::test]
    async fn an_old_failure_is_not_held_against_a_new_attempt() {
        let (fixture, _) = two_queued("queue-forgets").await;
        let long_ago = "UPDATE merge_queue_entries SET failing_since = '2026-01-01T00:00:00+00:00'";
        crate::branch_protection::service::create_protection(
            &fixture.db,
            None,
            fixture.repository.id,
            "main".to_string(),
            true,
            false,
            None,
            true,
            Some(2),
            false,
            false,
            None,
        )
        .await
        .expect("protect the base branch");

        execute(&fixture, long_ago).await;
        assert!(pass(&fixture).await.done.waiting_reason.is_some());
        assert_eq!(
            failing_since(&fixture).await,
            None,
            "it waits for approvals"
        );

        execute(&fixture, long_ago).await;
        let head = rev_parse(&fixture, "refs/heads/feature");
        let moved = rev_parse(&fixture, "refs/heads/second");
        assert!(pull_request_ops::compare_and_swap_open_head_sha(
            &fixture.db,
            fixture.pr.id,
            Some(&head),
            Some(&moved),
        )
        .await
        .expect("move the head")
        .is_some());
        assert_eq!(failing_since(&fixture).await, None, "another head");

        execute(&fixture, long_ago).await;
        let entry = first_entry(&fixture).await;
        assert!(merge_queue_ops::finish(
            &fixture.db,
            entry.id,
            entry.attempt_number,
            "failed",
            None
        )
        .await
        .expect("finish"));
        merge_queue_ops::enqueue(
            &fixture.db,
            fixture.repository.id,
            fixture.pr.id,
            fixture.owner.id,
            "merge",
        )
        .await
        .expect("enqueue again")
        .expect("the pull request is there");
        assert_eq!(failing_since(&fixture).await, None, "another request");
    }

    /// CI that tells the pass its merge group was built anew by another one.
    struct Outdated;

    impl crate::ci::CiTrigger for Outdated {
        fn has_ci_config(&self, _path: &Path, _sha: &str) -> bool {
            true
        }

        fn has_workflow_for_event(&self, _query: crate::ci::WorkflowEventQuery<'_>) -> bool {
            true
        }

        fn trigger_pipeline<'a>(
            &'a self,
            params: crate::ci::TriggerPipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<i64>> + Send + 'a>> {
            Box::pin(async move {
                Err(anyhow::Error::new(crate::ci::MergeGroupOutdated {
                    commit_sha: params.commit_sha.to_string(),
                    reason: "the merge group was built anew".to_string(),
                }))
            })
        }

        fn resume_pipeline<'a>(
            &'a self,
            _params: crate::ci::ResumePipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
            unreachable!("nothing is resumed")
        }
    }

    /// The entry is the other pass's then: it stays queued, and nobody is told that it
    /// failed.
    #[tokio::test]
    async fn an_entry_whose_merge_group_another_pass_built_anew_stays_in_the_queue() {
        let fixture = fixture("queue-outdated-group").await;
        make_mergeable(&fixture).await;
        let run = process_repository_with_ci(
            &fixture.db,
            &fixture.repo_root,
            &fixture.repository,
            &ci(&Outdated),
        )
        .await;
        assert!(run.error.is_none(), "{:?}", run.error);
        assert!(run.done.failed.is_empty(), "{:?}", run.done);
        let entry = first_entry(&fixture).await;
        assert_eq!(
            (entry.status.as_str(), entry.merge_group_pipeline_id),
            ("queued", None)
        );
    }

    type Meanwhile<'a> = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>;

    /// CI that a pass asks after it has read the entry, and that answers once
    /// `meanwhile` is over. Asked again, it breaks.
    struct Overtaken<'a> {
        fixture: &'a Fixture,
        meanwhile: tokio::sync::Mutex<Option<Meanwhile<'a>>>,
        breaks: bool,
        /// The entry as `meanwhile` left it.
        left: std::sync::OnceLock<merge_queue_entry::Model>,
    }

    impl crate::ci::CiTrigger for Overtaken<'_> {
        fn has_ci_config(&self, _path: &Path, _sha: &str) -> bool {
            unreachable!("the queue asks the checked form")
        }

        fn has_ci_config_checked_async<'a>(
            &'a self,
            _path: &'a Path,
            _sha: &'a str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<bool>> + Send + 'a>>
        {
            Box::pin(async move {
                let Some(meanwhile) = self.meanwhile.lock().await.take() else {
                    anyhow::bail!("the disk went away");
                };
                meanwhile.await;
                self.left
                    .set(first_entry(self.fixture).await)
                    .expect("it is overtaken once");
                anyhow::ensure!(!self.breaks, "the disk went away");
                Ok(false)
            })
        }

        fn has_workflow_for_event(&self, _query: crate::ci::WorkflowEventQuery<'_>) -> bool {
            unreachable!("there is no CI config")
        }

        fn trigger_pipeline<'a>(
            &'a self,
            _params: crate::ci::TriggerPipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<i64>> + Send + 'a>> {
            unreachable!("there is no CI config")
        }

        fn resume_pipeline<'a>(
            &'a self,
            _params: crate::ci::ResumePipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
            unreachable!("there is no CI config")
        }
    }

    /// A pass that has read the entry and is overtaken by `meanwhile`. Answers
    /// with what it did and with the entry as `meanwhile` left it.
    async fn overtaken_pass<'a>(
        fixture: &'a Fixture,
        breaks: bool,
        meanwhile: Meanwhile<'a>,
    ) -> (
        MergeQueueRun<MergeQueueProcessResult>,
        merge_queue_entry::Model,
    ) {
        let trigger = Overtaken {
            fixture,
            meanwhile: tokio::sync::Mutex::new(Some(meanwhile)),
            breaks,
            left: std::sync::OnceLock::new(),
        };
        let run = process_repository_with_ci(
            &fixture.db,
            &fixture.repo_root,
            &fixture.repository,
            &ci(&trigger),
        )
        .await;
        let left = trigger.left.into_inner().expect("the pass got to CI");
        (run, left)
    }

    async fn fails_since(fixture: &Fixture, since: chrono::DateTime<Utc>) {
        merge_queue_entry::Entity::update_many()
            .col_expr(
                merge_queue_entry::Column::FailingSince,
                sea_orm::sea_query::Expr::value(Some(since)),
            )
            .filter(merge_queue_entry::Column::PrId.eq(fixture.pr.id))
            .exec(&fixture.db)
            .await
            .expect("set since when it fails");
    }

    async fn move_the_head(fixture: &Fixture) {
        let old = rev_parse(fixture, "refs/heads/feature");
        let new = commit(fixture, &["-p", &old, "-m", "another head"]);
        assert!(pull_request_ops::compare_and_swap_open_head_sha(
            &fixture.db,
            fixture.pr.id,
            Some(&old),
            Some(&new),
        )
        .await
        .expect("move the head")
        .is_some());
    }

    async fn request_it_again(fixture: &Fixture) {
        merge_queue_ops::cancel(&fixture.db, fixture.pr.id)
            .await
            .expect("cancel")
            .expect("it was queued");
        merge_queue_ops::enqueue(
            &fixture.db,
            fixture.repository.id,
            fixture.pr.id,
            fixture.owner.id,
            "merge",
        )
        .await
        .expect("enqueue again")
        .expect("the pull request is there");
    }

    async fn claim_it(fixture: &Fixture) {
        assert!(merge_queue_ops::claim(
            &fixture.db,
            fixture.entry.id,
            fixture.entry.attempt_number
        )
        .await
        .expect("claim"));
    }

    /// Two passes run at once. The slower one breaks and knows the entry only as
    /// it was: failing for more than an hour. That is not true any more, so the
    /// entry is left as the other one, or a person, made it.
    #[tokio::test]
    async fn an_entry_is_not_given_up_over_failures_that_ended_meanwhile() {
        for what in ["waits", "head", "request", "claim", "fails anew"] {
            let fixture = fixture(&format!("queue-late-{}", what.replace(' ', "-"))).await;
            make_mergeable(&fixture).await;
            fails_since(&fixture, Utc::now() - Duration::hours(2)).await;

            let (run, left) = overtaken_pass(
                &fixture,
                true,
                Box::pin(async {
                    match what {
                        "waits" => {
                            let run = process_repository_with_ci(
                                &fixture.db,
                                &fixture.repo_root,
                                &fixture.repository,
                                &ci(&PendingCi),
                            )
                            .await;
                            assert!(run.error.is_none(), "{:?}", run.error);
                            assert!(run.done.waiting_reason.is_some(), "{:?}", run.done);
                        }
                        "head" => move_the_head(&fixture).await,
                        "request" => request_it_again(&fixture).await,
                        "claim" => claim_it(&fixture).await,
                        _ => fails_since(&fixture, Utc::now() - Duration::minutes(90)).await,
                    }
                }),
            )
            .await;

            assert!(run.error.is_some(), "{what}: whoever runs it hears of it");
            assert!(run.done.failed.is_empty(), "{what}: {:?}", run.done);
            assert_eq!(first_entry(&fixture).await.status, left.status, "{what}");
            assert_ne!(left.status, "failed", "{what}");
            if let Some(pipeline) = left.merge_group_pipeline_id {
                let pipeline = rg_db::ops::pipeline_ops::get_pipeline(&fixture.db, pipeline)
                    .await
                    .expect("read the pipeline")
                    .expect("the pipeline stays");
                assert_ne!(pipeline.status, "canceled", "{what}");
            }
            let events = rg_db::ops::pr_event_ops::list_by_pr(&fixture.db, fixture.pr.id)
                .await
                .expect("list the events");
            assert!(
                events
                    .iter()
                    .all(|event| event.event_type != "merge_queue_failed"),
                "{what}: {events:?}"
            );
        }
    }

    /// Nor does such a pass start the hour of a head, a request or a merge that it
    /// did not look at.
    #[tokio::test]
    async fn a_late_failure_does_not_count_against_what_came_after() {
        for what in ["head", "request", "claim"] {
            let fixture = fixture(&format!("queue-note-{what}")).await;
            make_mergeable(&fixture).await;
            let (run, _) = overtaken_pass(
                &fixture,
                true,
                Box::pin(async {
                    match what {
                        "head" => move_the_head(&fixture).await,
                        "request" => request_it_again(&fixture).await,
                        _ => claim_it(&fixture).await,
                    }
                }),
            )
            .await;
            assert!(run.error.is_some(), "{what}");
            assert_eq!(failing_since(&fixture).await, None, "{what}");
        }
    }

    /// And one that ended well does not make a later request look sound.
    #[tokio::test]
    async fn a_late_success_does_not_forget_the_failures_of_a_later_request() {
        let fixture = fixture("queue-late-success").await;
        make_mergeable(&fixture).await;
        fails_since(&fixture, Utc::now() - Duration::minutes(20)).await;
        let (run, left) = overtaken_pass(
            &fixture,
            false,
            Box::pin(async {
                request_it_again(&fixture).await;
                fails_since(&fixture, Utc::now() - Duration::minutes(10)).await;
            }),
        )
        .await;
        assert!(run.done.failed.is_empty(), "{:?}", run.done);
        assert!(left.failing_since.is_some());
        assert_eq!(
            first_entry(&fixture).await.failing_since,
            left.failing_since
        );
    }
}

/// card_fdbe6b410c3e: an entry that a pass has taken is not canceled by a head
/// nobody agreed to merge, for its merge is under way. If that merge does not take
/// place, the entry must not wait beside the new head for the next one.
#[cfg(test)]
mod consent_of_a_running_entry_tests {
    use super::super::{fork_source, HeadConsent, UnconsentedHeadMove};
    use super::bounded::process_repository_with_ci;
    use super::merge_group_config_refusal_tests::ci;
    use super::merge_group_ref_cleanup_tests::{fixture, Fixture};
    use super::merged_ref_survives_entry_settlement_tests::{make_mergeable, NoCiConfig};
    use super::*;
    use sea_orm::ConnectionTrait;

    async fn entry(fixture: &Fixture) -> merge_queue_entry::Model {
        merge_queue_ops::find_by_pr(&fixture.db, fixture.pr.id)
            .await
            .expect("read the entry")
            .expect("the entry stays")
    }

    /// The status of an entry whose head was moved while a pass had it, once the
    /// pass has given it back.
    async fn given_back_after(name: &str, consent: HeadConsent<'_>) -> String {
        let fixture = fixture(name).await;
        make_mergeable(&fixture).await;
        let taken = entry(&fixture).await;
        assert!(
            merge_queue_ops::claim(&fixture.db, taken.id, taken.attempt_number)
                .await
                .expect("claim")
        );
        let consent = std::sync::Mutex::new(Some(consent));
        let moved = fork_source::refresh_open_heads(
            &fixture.db,
            fixture.repository.id,
            "feature",
            Some(&"1".repeat(40)),
            |_| std::future::ready(Ok(consent.lock().unwrap().take().expect("one head"))),
        )
        .await
        .expect("move the head");
        assert_eq!(moved.open_prs.len(), 1);
        assert_eq!(entry(&fixture).await.status, "running");

        merge_queue_ops::release(&fixture.db, taken.id, taken.attempt_number, false)
            .await
            .expect("release");
        entry(&fixture).await.status
    }

    #[tokio::test]
    async fn an_entry_is_given_back_only_with_the_consent_it_was_taken_with() {
        let nowhere = Path::new("/nonexistent");
        let withdrawn = HeadConsent::Withdrawn {
            cause: UnconsentedHeadMove::WithoutBaseWriteAccess { pusher_id: None },
            repo_root: nowhere,
        };
        assert_eq!(
            given_back_after("queue-withdrawn", withdrawn).await,
            "canceled"
        );
        assert_eq!(
            given_back_after("queue-stands", HeadConsent::Stands).await,
            "queued"
        );
    }

    /// A pass whose merge does not take place gives its entry back, unless the
    /// consent went meanwhile.
    #[tokio::test]
    async fn a_pass_tells_that_the_entry_it_gives_back_is_canceled() {
        let fixture = fixture("queue-told").await;
        make_mergeable(&fixture).await;
        // The withdrawal comes right after the claim, and the server that made it
        // is gone before the merge.
        fixture
            .db
            .execute_unprepared(
                "UPDATE merge_queue_entries SET status = 'running', \
                 failure_reason = '{\"reason\":\"agent_push\"}'",
            )
            .await
            .expect("take the entry");

        let run = process_repository_with_ci(
            &fixture.db,
            &fixture.repo_root,
            &fixture.repository,
            &ci(&NoCiConfig),
        )
        .await;

        assert!(run.error.is_none(), "{:?}", run.error);
        assert_eq!(run.done.waiting_reason, None, "nobody waits any more");
        assert_eq!(entry(&fixture).await.status, "canceled");
        let canceled: Vec<_> = rg_db::ops::pr_event_ops::list_by_pr(&fixture.db, fixture.pr.id)
            .await
            .expect("read the timeline")
            .into_iter()
            .filter(|event| event.event_type == "merge_queue_canceled")
            .collect();
        assert_eq!(canceled.len(), 1, "{canceled:?}");
        assert!(
            format!("{:?}", canceled[0]).contains("agent_push"),
            "{canceled:?}"
        );
    }
}

/// card_2078a701b329: a server that dies while it merges leaves its entry
/// `running`. Whether a merge is under way is what its file lock says: the kernel
/// takes that from a dead server at once, and leaves it to a slow one for as long
/// as it works.
#[cfg(test)]
mod cut_short_merge_tests {
    use super::bounded::process_repository_with_ci;
    use super::merge_group_config_refusal_tests::ci;
    use super::merge_group_ref_cleanup_tests::{fixture, Fixture};
    use super::merged_ref_survives_entry_settlement_tests::{
        make_mergeable, rev_parse, NoCiConfig,
    };
    use super::unsaved_merge_tests::{pass, queue_a_second, state};
    use super::*;
    use sea_orm::ConnectionTrait;

    /// What is left of a server that died after it had claimed the entry.
    async fn die_after_the_claim(fixture: &Fixture) {
        let entry = entry(fixture).await;
        let claimed = merge_queue_ops::claim(&fixture.db, entry.id, entry.attempt_number).await;
        assert!(claimed.expect("claim"), "{entry:?}");
    }

    async fn entry(fixture: &Fixture) -> merge_queue_entry::Model {
        merge_queue_ops::find_by_pr(&fixture.db, fixture.pr.id)
            .await
            .expect("read the entry")
            .expect("the entry stays")
    }

    async fn merge(fixture: &Fixture) {
        service::merge_pr(
            &fixture.db,
            &fixture.repo_root,
            fixture.repository.id,
            fixture.pr.number,
            fixture.owner.id,
            MergeStrategy::Merge,
            None,
            None,
            &Default::default(),
        )
        .await
        .expect("merge");
    }

    async fn queue_events(fixture: &Fixture) -> Vec<String> {
        rg_db::ops::pr_event_ops::list_by_pr(&fixture.db, fixture.pr.id)
            .await
            .expect("read the timeline")
            .into_iter()
            .map(|event| event.event_type)
            .filter(|event| event.starts_with("merge_queue_"))
            .collect()
    }

    #[tokio::test]
    async fn an_entry_whose_merge_took_place_is_merged_and_the_next_one_goes_on() {
        let fixture = fixture("queue-died-merged").await;
        let base = make_mergeable(&fixture).await;
        let second = queue_a_second(&fixture, &base).await;
        die_after_the_claim(&fixture).await;
        merge(&fixture).await;

        let done = pass(&fixture).await;
        assert_eq!(done.merged, vec![fixture.pr.id, second.id], "{done:?}");
        assert_eq!(entry(&fixture).await.status, "merged");
        assert_eq!(queue_events(&fixture).await, ["merge_queue_merged"]);
        assert_eq!(state(&fixture, second.id).await, "merged");
    }

    /// The branch moved, and the server died before it wrote that down.
    #[tokio::test]
    async fn an_entry_whose_merge_nobody_wrote_down_is_settled_with_its_hooks() {
        let fixture = fixture("queue-died-unsaved").await;
        let base = make_mergeable(&fixture).await;
        die_after_the_claim(&fixture).await;
        fixture
            .db
            .execute_unprepared(
                "CREATE TRIGGER merged_row_fault BEFORE UPDATE ON pull_requests \
                 WHEN new.state = 'merged' \
                 BEGIN SELECT RAISE(ABORT, 'the row cannot be written'); END;",
            )
            .await
            .expect("install the row fault");
        merge(&fixture).await;
        assert_eq!(state(&fixture, fixture.pr.id).await, "merging");

        let done = pass(&fixture).await;
        assert!(done.waiting_reason.is_some(), "{done:?}");
        assert_eq!(entry(&fixture).await.status, "running", "{done:?}");

        fixture
            .db
            .execute_unprepared("DROP TRIGGER merged_row_fault;")
            .await
            .expect("lift the row fault");
        let done = pass(&fixture).await;
        assert_eq!(done.merged, vec![fixture.pr.id], "{done:?}");
        let [moved] = done.merged_ref_updates.as_slice() else {
            panic!("one move is owed to the hooks: {done:?}");
        };
        assert_eq!(moved.update.old_sha, base);
        assert_eq!(moved.update.new_sha, rev_parse(&fixture, "refs/heads/main"));
        assert_eq!(queue_events(&fixture).await, ["merge_queue_merged"]);
    }

    #[tokio::test]
    async fn a_merge_that_did_not_take_place_is_made_again() {
        let fixture = fixture("queue-died-open").await;
        make_mergeable(&fixture).await;
        die_after_the_claim(&fixture).await;

        let done = pass(&fixture).await;
        assert_eq!(done.merged, vec![fixture.pr.id], "{done:?}");
        assert_eq!(state(&fixture, fixture.pr.id).await, "merged");
        assert_eq!(queue_events(&fixture).await, ["merge_queue_merged"]);
    }

    /// The merge itself may be what the server dies of. So it is not begun a third
    /// time, and what was built for the entry goes with it.
    #[tokio::test]
    async fn an_entry_a_server_died_of_twice_fails_and_says_why() {
        let fixture = fixture("queue-died-twice").await;
        make_mergeable(&fixture).await;
        die_after_the_claim(&fixture).await;

        // Its group is built again, and the server dies of that merge as well.
        let run = process_repository_with_ci(
            &fixture.db,
            &fixture.repo_root,
            &fixture.repository,
            &ci(&super::fork_merge_group_approval_tests::PendingCi),
        )
        .await;
        assert!(run.error.is_none(), "{:?}", run.error);
        let again = entry(&fixture).await;
        assert_eq!(again.status, "queued", "{:?}", run.done);
        let pipeline = again
            .merge_group_pipeline_id
            .expect("its group has a pipeline");
        die_after_the_claim(&fixture).await;

        let done = pass(&fixture).await;
        assert_eq!(done.failed, vec![fixture.pr.id], "{done:?}");
        assert_eq!(state(&fixture, fixture.pr.id).await, "open");
        let failed = entry(&fixture).await;
        assert_eq!(failed.status, "failed");
        let reason = failed.failure_reason.unwrap_or_default();
        assert!(reason.contains("stopped twice"), "{reason:?}");
        let pipeline = rg_db::ops::pipeline_ops::get_pipeline(&fixture.db, pipeline)
            .await
            .unwrap()
            .expect("the pipeline stays");
        assert_eq!(pipeline.status, "canceled");
        assert_eq!(queue_events(&fixture).await, ["merge_queue_failed"]);
    }

    /// The pass ends, whatever it wanted to write, and the next one that can
    /// write goes on from there.
    #[tokio::test]
    async fn an_entry_that_takes_no_write_is_left_to_the_next_pass() {
        for (name, status) in [
            ("merged", "merged"),
            ("open", "merged"),
            ("twice", "failed"),
            ("closed", "failed"),
        ] {
            let fixture = fixture(&format!("queue-no-write-{name}")).await;
            make_mergeable(&fixture).await;
            if name != "closed" {
                die_after_the_claim(&fixture).await;
            }
            let execute = async |sql: &str| fixture.db.execute_unprepared(sql).await.expect(sql);
            match name {
                "merged" => merge(&fixture).await,
                "twice" => {
                    execute("UPDATE merge_queue_entries SET failing_since = started_at").await;
                }
                "closed" => {
                    execute("UPDATE pull_requests SET state = 'closed'").await;
                }
                _ => {}
            }
            execute(
                "CREATE TRIGGER no_write BEFORE UPDATE ON merge_queue_entries \
                 BEGIN SELECT RAISE(IGNORE); END;",
            )
            .await;
            let before = entry(&fixture).await;

            let done = pass(&fixture).await;
            assert!(done.merged.is_empty(), "{name}: {done:?}");
            assert!(done.failed.is_empty(), "{name}: {done:?}");
            assert_eq!(entry(&fixture).await, before, "{name}");

            execute("DROP TRIGGER no_write").await;
            pass(&fixture).await;
            assert_eq!(entry(&fixture).await.status, status, "{name}");
        }
    }

    /// Where there are no file locks nobody can tell whether another server is at
    /// work, so its merge gets half an hour (review W16Q-R1).
    #[cfg(unix)]
    #[tokio::test]
    async fn without_file_locks_a_merge_under_way_has_half_an_hour() {
        let fixture = fixture("queue-no-locks").await;
        make_mergeable(&fixture).await;
        die_after_the_claim(&fixture).await;
        crate::operation_lock::faults::refuse(&fixture.repo_root, libc::EOPNOTSUPP);
        let begun = async |minutes: i64| {
            let begun = Utc::now() - Duration::minutes(minutes);
            merge_queue_entry::Entity::update_many()
                .col_expr(
                    merge_queue_entry::Column::StartedAt,
                    sea_orm::sea_query::Expr::value(begun),
                )
                .exec(&fixture.db)
                .await
                .unwrap();
        };
        begun(29).await;
        let before = entry(&fixture).await;
        let done = pass(&fixture).await;
        assert!(done.waiting_reason.is_some(), "{done:?}");
        assert_eq!(entry(&fixture).await, before, "{done:?}");
        assert_eq!(state(&fixture, fixture.pr.id).await, "open");

        begun(31).await;
        let done = pass(&fixture).await;
        crate::operation_lock::faults::clear(&fixture.repo_root);
        assert_eq!(done.merged, vec![fixture.pr.id], "{done:?}");
    }

    /// Another server merges, however long it takes. Its lock is on the open file,
    /// so one taken here stands for it.
    #[tokio::test]
    async fn a_merge_under_way_is_left_alone_for_as_long_as_it_takes() {
        let fixture = fixture("queue-slow-merge").await;
        make_mergeable(&fixture).await;
        die_after_the_claim(&fixture).await;
        fixture
            .db
            .execute_unprepared(
                "UPDATE merge_queue_entries SET started_at = '2024-01-01T00:00:00+00:00'",
            )
            .await
            .unwrap();
        let before = entry(&fixture).await;
        let subject = crate::operation_lock::Subject::Merge(fixture.pr.id);
        let merging = crate::operation_lock::take(&fixture.repo_root, subject)
            .await
            .expect("the other server merges");

        let done = pass(&fixture).await;
        assert!(done.waiting_reason.is_some(), "{done:?}");
        assert!(done.failed.is_empty() && done.merged.is_empty(), "{done:?}");
        assert_eq!(entry(&fixture).await, before);
        drop(merging);

        // A merge by hand keeps the queue from taking an entry at all.
        let queued = fixture.db.execute_unprepared(
            "UPDATE merge_queue_entries SET status = 'queued', started_at = NULL",
        );
        queued.await.unwrap();
        let before = entry(&fixture).await;
        let merging = crate::operation_lock::take(&fixture.repo_root, subject)
            .await
            .expect("merge by hand");
        let run = process_repository_with_ci(
            &fixture.db,
            &fixture.repo_root,
            &fixture.repository,
            &ci(&NoCiConfig),
        )
        .await;
        assert!(run.error.is_none(), "{:?}", run.error);
        assert!(run.done.waiting_reason.is_some(), "{:?}", run.done);
        assert_eq!(entry(&fixture).await.started_at, before.started_at);
        assert_eq!(entry(&fixture).await.status, "queued");
        drop(merging);
    }
}
