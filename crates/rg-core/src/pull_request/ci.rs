//! CI pipelines a pull request itself produces.
//!
//! A workflow that declares `on: pull_request` had no producer at all: every
//! path that reached `trigger_pipeline` named its event `push`, `merge_group`,
//! `manual` or `retry`, so `Workflow::matches_event` — which has handled
//! `pull_request` since the day it was written, with unit tests to prove it —
//! was never asked the question. A repository whose CI lives entirely in
//! `.gitea/workflows/pr.yml` got no pipeline when a PR was opened and none when
//! it was updated (card_074d93bfe327). This module is that missing producer.

use std::path::Path;

use anyhow::{Context, Result};
use sea_orm::{DatabaseConnection, EntityTrait};

use crate::ci::PushPipelines;
use rg_db::entities::{pull_request, repository};

/// This process's CI wiring, as a pipeline-triggering path needs it.
///
/// Shared by the merge queue and by the pull-request trigger below; both hand
/// the same six values to `trigger_pipeline` and neither owns them.
pub struct PipelineCi<'a> {
    pub trigger: &'a dyn crate::ci::CiTrigger,
    /// The pool for notification fan-out after a failed configuration run.
    pub write_pool: Option<&'a DatabaseConnection>,
    /// The hub the CI-failure notification of a failed configuration run is
    /// announced on. `None` = no WebSocket hub in this process.
    pub notifier: Option<std::sync::Arc<dyn crate::push_hooks::PushNotifier>>,
    pub docker_enabled: bool,
    pub external_runners: bool,
    /// See [`crate::ci::TriggerPipelineParams::allow_host_runner`].
    pub allow_host_runner: bool,
    pub jwt_secret: Option<&'a str>,
    /// See [`crate::ci::TriggerPipelineParams::encryption_key`].
    pub encryption_key: Option<&'a str>,
    pub external_url: Option<&'a str>,
    /// `[limits]`: a merge this wiring runs (the merge queue, auto-merge) is a
    /// write to the base repository — the LFS objects a fork pull request
    /// brings are adopted into it — and is held to its budget.
    pub storage_limits: crate::storage_quota::StorageLimits,
}

/// The event name a pull-request pipeline is created under.
///
/// It is not a label for the database: `Workflow::matches_event` selects
/// workflows by exactly this string, so a producer that invents its own name
/// (the applied-suggestion path once sent `suggestion`) matches nothing and
/// silently creates no pipeline.
pub const PULL_REQUEST_EVENT: &str = "pull_request";
/// `pull_request` activity type when a pull request is first created.
pub const PR_ACTION_OPENED: &str = "opened";
/// `pull_request` activity type when the head branch receives new commits.
pub const PR_ACTION_SYNCHRONIZE: &str = "synchronize";
/// `pull_request` activity type when a closed pull request is reopened.
pub const PR_ACTION_REOPENED: &str = "reopened";
/// `pull_request` activity type when a draft pull request is marked ready for review.
pub const PR_ACTION_READY_FOR_REVIEW: &str = "ready_for_review";

/// The ref a pull-request pipeline is recorded against.
///
/// Deliberately *not* the head branch: a push to that branch already gets its
/// own `push` pipeline, and sharing the ref would put both in the same
/// concurrency group, so `cancel_in_progress` would have them cancel each other.
pub(crate) fn pull_request_ref(pr: &pull_request::Model) -> String {
    format!("refs/pull/{}/head", pr.number)
}

/// The pull request number a [`pull_request_ref`] names, or `None` for any
/// other ref — a branch, a tag, or a spelling `pull_request_ref` never writes.
pub fn pull_request_number_of_ref(ref_name: &str) -> Option<i64> {
    let number: i64 = ref_name
        .strip_prefix("refs/pull/")?
        .strip_suffix("/head")?
        .parse()
        .ok()?;
    (number > 0 && format!("refs/pull/{number}/head") == ref_name).then_some(number)
}

/// Close the producer side of the PR-lifecycle race after publishing a graph.
///
/// The close/merge side cancels every pipeline it can see, but a detached
/// producer can still be awaiting workflow discovery or the database insert
/// when that cancellation query runs. Re-read the PR after publication and
/// compensate only the graph this invocation created. The exact id matters:
/// [`pull_request_ref`] is stable across the PR's lifetime, so canceling by ref
/// here could kill a newer run created after a reopen or head update.
///
/// Returns whether the new pipeline remains a usable run. A failed PR re-read
/// is deliberately non-destructive: without a live state we cannot distinguish
/// stale work from a valid open-PR run, so the uncertainty is logged rather
/// than guessed.
async fn reconcile_published_pull_request_pipeline(
    db: &DatabaseConnection,
    pr: &pull_request::Model,
    produced_head_sha: &str,
    pipeline_id: i64,
) -> bool {
    let current = match rg_db::ops::pull_request_ops::find_by_id(db, pr.id).await {
        Ok(current) => current,
        Err(error) => {
            tracing::warn!(
                pr_id = pr.id,
                pr_number = pr.number,
                pipeline_id,
                produced_head_sha,
                error = %format!("{error:#}"),
                "pull_request CI freshness could not be verified after publication; the new pipeline was left running"
            );
            return true;
        }
    };

    let (current_state, current_head_sha) = match current {
        Some(current) => (Some(current.state), current.head_sha),
        None => (None, None),
    };
    if current_state.as_deref() == Some("open")
        && current_head_sha.as_deref() == Some(produced_head_sha)
    {
        return true;
    }

    match rg_db::ops::pipeline_ops::cancel_pipeline_chain(db, pipeline_id).await {
        Ok(true) => tracing::info!(
            pr_id = pr.id,
            pr_number = pr.number,
            pipeline_id,
            produced_head_sha,
            current_state = current_state.as_deref().unwrap_or("<deleted>"),
            current_head_sha = current_head_sha.as_deref().unwrap_or("<none>"),
            "canceled a pull_request pipeline published after its PR snapshot stopped being current"
        ),
        // A runner may have made the graph terminal between publication and
        // compensation. There is no active work left to orphan in that case.
        Ok(false) => {}
        Err(error) => {
            tracing::warn!(
                pr_id = pr.id,
                pr_number = pr.number,
                pipeline_id,
                produced_head_sha,
                current_state = current_state.as_deref().unwrap_or("<deleted>"),
                current_head_sha = current_head_sha.as_deref().unwrap_or("<none>"),
                error = %format!("{error:#}"),
                "pull_request pipeline left running after its published snapshot stopped being current"
            );
            return true;
        }
    }
    false
}

/// Whether the head of `pr` is a branch an agent run wrote, or may have.
///
/// Two ways to be one (ADR-0001 D4). The pull request a run opened, or the one
/// an iteration works on, is the run's for good. And a pull request anybody
/// opens from a branch under a run's write prefix carries what the agent
/// pushed there: a person who opens it from `agent/<bot>/…` vouches for the
/// title, not for the workflow files the agent left on the branch
/// (card_49c845088d31). The prefix is the run's, kept after its token is gone,
/// so the answer does not change when the attempt ends.
///
/// A fork pull request is not asked: its head is another repository's, which
/// no run of this one writes, and it is held as a fork already.
pub async fn holds_agent_writes(db: &DatabaseConnection, pr: &pull_request::Model) -> Result<bool> {
    if rg_db::ops::agent_run_ops::is_agent_pull_request(db, pr.id).await? {
        return Ok(true);
    }
    if pr.head_repo_id.is_some() {
        return Ok(false);
    }
    ref_under_agent_write_prefix(db, pr.repo_id, &format!("refs/heads/{}", pr.head_branch)).await
}

/// Whether `refname` in `repository_id` lies under the write prefix of any of
/// its agent runs, finished ones included: what sits there may be what an
/// agent pushed, workflow files and all.
///
/// The pull request gate above asks it for a head branch; the post-push hook
/// asks it for a ref a person moved (card_12f264c1f2d6). A person who adds one
/// line on top of `agent/<bot>/…` vouches for that line, not for the workflow
/// files under it, so that push starts no `push` pipeline either: CI for an
/// agent's branch goes through its pull request and a person's approval of
/// the head.
pub async fn ref_under_agent_write_prefix(
    db: &DatabaseConnection,
    repository_id: i64,
    refname: &str,
) -> Result<bool> {
    Ok(
        rg_db::ops::agent_run_ops::write_ref_prefixes(db, repository_id)
            .await?
            .iter()
            .any(|prefix| {
                rg_git::protocol::receive_pack::ref_write_admitted(prefix, refname, false)
            }),
    )
}

/// Whether this exact fork head may run with the base repository's CI authority.
/// Both ordinary PR CI and merge-group CI must use this gate, including when
/// reusing an existing pipeline. An enqueue is not a fork-CI approval.
pub(super) async fn fork_head_ci_is_approved(
    db: &DatabaseConnection,
    repository: &repository::Model,
    pr: &pull_request::Model,
    head_sha: &str,
) -> Result<bool> {
    if !super::fork_source::is_live(db, pr).await? {
        tracing::info!(
            pr_id = pr.id,
            "pull_request CI held: private head source is unavailable"
        );
        return Ok(false);
    }
    // A fork PR's head is code the base repository's owner has not accepted, and
    // a pipeline carries that repository's CI secrets (`ci_secret_ops` are keyed
    // by `repo_id` and injected into every job). Running it automatically would
    // hand every one of them to anyone who can open a PR.
    //
    // So it waits for a maintainer to say yes — [`approve_pull_request_ci`] —
    // and the permission is recorded against the head commit rather than against
    // the PR. That is the whole safety of the gate: `approve`, then push
    // something else, and `ci_approved_sha` no longer equals `head_sha`, so this
    // returns to refusing until the new head is approved in turn
    // (card_94834ecee708).
    //
    // Before that gate existed the refusal was unconditional, which meant the
    // one contribution shape that most needs a check — code from someone without
    // write access — was the only one that never got one.
    //
    // An agent's pull request waits the same way (ADR-0001 D4). Its head lives
    // in the base repository, but the code on it — workflow files included —
    // was written by a run whose instructions came from an issue anyone may
    // have filed. The run row says so for good: it outlives the run's token
    // and the bot, so the gate holds after both are gone.
    let held_as = if pr.head_repo_id.is_some() {
        Some("fork")
    } else if pr.head_is_external {
        // An import brought it from a fork, or from who knows where, into a
        // branch of this repository ([`super::external_head`]).
        Some("external")
    } else if holds_agent_writes(db, pr).await? {
        Some("agent")
    } else {
        None
    };
    if let Some(held_as) = held_as {
        if pr.ci_approved_sha.as_deref() != Some(head_sha) {
            tracing::info!(
                pr_id = pr.id,
                held_as,
                head_repo_id = ?pr.head_repo_id,
                approved_sha = pr.ci_approved_sha.as_deref().unwrap_or("<none>"),
                head_sha,
                "pull_request CI held: this head is not approved to run with this repository's CI secrets"
            );
            return Ok(false);
        }
        // Old approvals remain on the PR row. Refusing bot accounts only at
        // the HTTP endpoint would leave an already-stamped bot approval able
        // to release this head on the next push/retry.
        let human_approver = match pr.ci_approved_by {
            Some(id) => rg_db::ops::user_ops::find_by_id(db, id)
                .await?
                .is_some_and(|user| user.is_usable() && !user.is_bot()),
            None => false,
        };
        if !human_approver {
            tracing::info!(
                pr_id = pr.id,
                held_as,
                "pull_request CI held: approval has no active human approver"
            );
            return Ok(false);
        }
        if !crate::repo::service::can_write_repo(db, repository, pr.ci_approved_by).await? {
            tracing::info!(
                pr_id = pr.id,
                held_as,
                approved_by = pr.ci_approved_by,
                "pull_request CI held: approver no longer has write access to the base repository"
            );
            return Ok(false);
        }
        tracing::info!(
            pr_id = pr.id,
            held_as,
            head_sha,
            approved_by = pr.ci_approved_by,
            "pull_request CI released: a maintainer approved this head"
        );
    }

    Ok(true)
}

/// Trigger the `pull_request` pipeline for a PR whose head is current.
///
/// Returns the new pipeline's id, or `None` when there is nothing to run — the
/// ordinary outcome, since most repositories have no CI file that names
/// `pull_request`.
///
/// The gate is [`CiTrigger::has_workflow_for_event`](crate::ci::CiTrigger::has_workflow_for_event)
/// rather than `has_ci_config`, and that distinction is the whole safety of this
/// path: `has_ci_config` answers "is there any pipeline definition here", which
/// is a yes for every repository using the native `.plombir-git-ci.yml`. Those
/// repositories would get a second copy of their push pipeline on every PR open
/// and every PR sync, forever, though only an `on:` that names `pull_request` asks
/// for one.
///
/// `pipelines` are those of the push that brought the head, if one did. When it may start
/// no more, the pull request gets a failed pipeline that says so, for a merge not to go by
/// another run at its commit.
pub async fn trigger_pull_request_ci(
    db: &DatabaseConnection,
    repo_root: &Path,
    pr: &pull_request::Model,
    by: impl Into<crate::ci::StartedBy>,
    ci: &PipelineCi<'_>,
    pipelines: Option<&mut PushPipelines>,
) -> Result<Option<i64>> {
    trigger_pull_request_ci_for_action(db, repo_root, pr, None, by, ci, pipelines).await
}

/// [`trigger_pull_request_ci`] carrying the specific `pull_request` activity
/// type (`opened`, `synchronize`, `reopened`) so workflows declaring a narrow
/// `pull_request.types:` subset only fire on the actions they asked for.
pub async fn trigger_pull_request_ci_for_action(
    db: &DatabaseConnection,
    repo_root: &Path,
    pr: &pull_request::Model,
    action: Option<&str>,
    by: impl Into<crate::ci::StartedBy>,
    ci: &PipelineCi<'_>,
    mut pipelines: Option<&mut PushPipelines>,
) -> Result<Option<i64>> {
    let by = by.into();
    if pr.state != "open" {
        return Ok(None);
    }
    let Some(head_sha) = pr.head_sha.as_deref() else {
        tracing::debug!(pr_id = pr.id, "pull_request CI skipped: PR has no head SHA");
        return Ok(None);
    };
    let repository = repository::Entity::find_by_id(pr.repo_id)
        .one(db)
        .await?
        .context("pull request repository not found")?;
    if !fork_head_ci_is_approved(db, &repository, pr, head_sha).await? {
        return Ok(None);
    }

    let namespace = super::service::repository_namespace(db, &repository).await?;
    let repo_path = repo_root.join(format!("{namespace}/{}.git", repository.name));

    // What a push to an agent's branch would have run waited for the same
    // approval. The pull request's own CI does not depend on how it went.
    if let Err(error) = crate::agent::branch_ci::start_withheld_push(
        db,
        repo_root,
        &repository,
        &repo_path,
        pr,
        head_sha,
        by.triggered_by,
        ci,
    )
    .await
    {
        tracing::warn!(
            pr_id = pr.id,
            head_sha,
            error = %format!("{error:#}"),
            "the push pipeline of an agent's branch could not be started"
        );
    }

    // A push that is still at it says so itself.
    if pipelines.is_none() {
        fail_branch_left_out_best_effort(db, &repo_path, pr, head_sha, by, ci).await;
    }

    let ref_name = pull_request_ref(pr);
    let full = pipelines.as_deref_mut().filter(|started| started.is_full());
    let has_workflow = ci
        .trigger
        .has_workflow_for_event_async(crate::ci::WorkflowEventQuery {
            repo_path: &repo_path,
            commit_sha: head_sha,
            event: PULL_REQUEST_EVENT,
            event_action: action,
            ref_name: &ref_name,
            base_branch: Some(&pr.base_branch),
            // A PR trigger has no "previous revision of this ref" to hand over:
            // the event is about the PR's head, and a path filter falls back to
            // that commit's own diff.
            previous_sha: None,
        })
        .await?;
    if !has_workflow {
        return Ok(None);
    }
    if let Some(full) = full {
        full.fail(failure_params(db, pr, head_sha, &ref_name, by, ci))
            .await
            .context("record that a pull request got no pipeline")?;
        tracing::warn!(
            pr_id = pr.id,
            "pull_request CI not started: its push has started as many pipelines as one push may"
        );
        return Ok(None);
    }

    let started = ci.trigger.trigger_pipeline_sent_by(
        crate::ci::TriggerPipelineParams {
            by_hand: false,
            db,
            repo_root,
            repo_path: &repo_path,
            repo_id: repository.id,
            commit_sha: head_sha,
            ref_name: &ref_name,
            trigger_type: PULL_REQUEST_EVENT,
            event_action: action,
            // The `branches:` filter of `on: pull_request` applies to the branch
            // the PR targets, which nothing but this call knows.
            base_branch: Some(&pr.base_branch),
            // `github.head_ref`: the branch the PR comes from, which the ref
            // (`refs/pull/<n>/head`) does not name.
            head_branch: Some(&pr.head_branch),
            previous_sha: None,
            inputs: None,
            triggered_by: by.triggered_by,
            docker_enabled: ci.docker_enabled,
            external_runners: ci.external_runners,
            allow_host_runner: ci.allow_host_runner,
            jwt_secret: ci.jwt_secret,
            encryption_key: ci.encryption_key,
            external_url: ci.external_url,
            schedule: None,
        },
        by.sender_id,
    );
    let pipeline_id = match started.await {
        Ok(pipeline_id) => {
            if let Some(pipelines) = pipelines {
                pipelines.count_started();
            }
            pipeline_id
        }
        Err(error)
            if error
                .downcast_ref::<crate::ci::NoMatchingCiJobs>()
                .is_some() =>
        {
            tracing::debug!(
                pr_id = pr.id,
                ref_name = %ref_name,
                "CI config selected no jobs for this pull request"
            );
            return Ok(None);
        }
        Err(error) => return Err(error),
    };

    if !reconcile_published_pull_request_pipeline(db, pr, head_sha, pipeline_id).await {
        return Ok(None);
    }

    tracing::info!(
        pipeline_id,
        pr_id = pr.id,
        pr_number = pr.number,
        base_branch = %pr.base_branch,
        "pull_request CI pipeline triggered"
    );
    Ok(Some(pipeline_id))
}

/// Give the branch of `pr` the failed pipeline it would have had, had the pull request
/// been open already when the branch was pushed: its push was to start one and had
/// started as many as one push may ([`crate::ci::PushPipelines::fail`]). Without it a
/// merge would go by the run of another ref at the same commit (card_4011711ebdfd).
///
/// Whether the repository has workflows for pull requests does not matter: a rule may
/// require a check that only the push of the branch has.
async fn fail_branch_left_out(
    db: &DatabaseConnection,
    repo_path: &Path,
    pr: &pull_request::Model,
    head_sha: &str,
    by: crate::ci::StartedBy,
    ci: &PipelineCi<'_>,
) -> Result<Option<i64>> {
    // The branch of a fork is pushed there. The two others start no pipeline by a push.
    if pr.head_repo_id.is_some() || pr.head_is_external || holds_agent_writes(db, pr).await? {
        return Ok(None);
    }
    let ref_name = format!("refs/heads/{}", pr.head_branch);
    if !crate::ci::may_be_left_out(db, pr.repo_id, &ref_name, head_sha).await? {
        return Ok(None);
    }
    // Where the branch stood before is not written down. As a new one it is judged by
    // all it has that the default branch does not, which leaves no path out.
    let previous_sha = Some(crate::ci::NO_COMMIT);
    let was_to_start = ci
        .trigger
        .would_start_pipeline_async(crate::ci::WorkflowEventQuery {
            repo_path,
            commit_sha: head_sha,
            event: "push",
            event_action: None,
            ref_name: &ref_name,
            base_branch: None,
            previous_sha,
        })
        .await;
    match was_to_start {
        Ok(false) => return Ok(None),
        Ok(true) => {}
        Err(error) => tracing::warn!(
            pr_id = pr.id,
            error = %format!("{error:#}"),
            "it cannot be told whether the push of a branch was to start a pipeline"
        ),
    }
    crate::ci::fail_left_out(crate::ci::ConfigurationFailureParams {
        db,
        write_pool: ci.write_pool,
        notifier: ci.notifier.as_ref(),
        repo_id: pr.repo_id,
        commit_sha: head_sha,
        ref_name: &ref_name,
        trigger_type: "push",
        by,
        base_branch: None,
        head_branch: None,
        previous_sha,
        schedule: None,
    })
    .await
}

async fn fail_branch_left_out_best_effort(
    db: &DatabaseConnection,
    repo_path: &Path,
    pr: &pull_request::Model,
    head_sha: &str,
    by: crate::ci::StartedBy,
    ci: &PipelineCi<'_>,
) {
    match fail_branch_left_out(db, repo_path, pr, head_sha, by, ci).await {
        Ok(None) => {}
        Ok(Some(pipeline_id)) => tracing::warn!(
            pr_id = pr.id,
            pipeline_id,
            "the branch of a pull request got no pipeline by its push; recorded a failed one"
        ),
        Err(error) => tracing::error!(
            pr_id = pr.id,
            error = %format!("{error:#}"),
            "it could not be recorded that the branch of a pull request got no pipeline"
        ),
    }
}

/// [`trigger_pull_request_ci`] had nothing to go by for a pull request that was opened
/// while its branch's push, which began at `began`, was still starting pipelines: that
/// the push left some out is recorded last. Look at those once more.
pub(crate) async fn fail_branches_left_out_meanwhile(
    db: &DatabaseConnection,
    repo_path: &Path,
    repo_id: i64,
    began: chrono::DateTime<chrono::Utc>,
    actor_id: Option<i64>,
    ci: &PipelineCi<'_>,
) -> Result<()> {
    // Some databases keep whole seconds.
    let since = began - chrono::Duration::seconds(1);
    let changed = rg_db::ops::pull_request_ops::list_open_changed_since(db, repo_id, since).await?;
    for pr in &changed {
        if let Some(head_sha) = pr.head_sha.as_deref() {
            fail_branch_left_out_best_effort(db, repo_path, pr, head_sha, actor_id.into(), ci)
                .await;
        }
    }
    Ok(())
}

/// What a failed pipeline of `pr` is written with: the same event as its successful
/// trigger, so that a retry of it is judged the same way. Without the branch it targets
/// the retry would go by the default branch, which for a pull request into any other
/// one selects a different graph.
fn failure_params<'a>(
    db: &'a DatabaseConnection,
    pr: &'a pull_request::Model,
    head_sha: &'a str,
    ref_name: &'a str,
    by: crate::ci::StartedBy,
    ci: &'a PipelineCi<'_>,
) -> crate::ci::ConfigurationFailureParams<'a> {
    crate::ci::ConfigurationFailureParams {
        db,
        write_pool: ci.write_pool,
        notifier: ci.notifier.as_ref(),
        repo_id: pr.repo_id,
        commit_sha: head_sha,
        ref_name,
        trigger_type: PULL_REQUEST_EVENT,
        by,
        base_branch: Some(&pr.base_branch),
        head_branch: Some(&pr.head_branch),
        previous_sha: None,
        schedule: None,
    }
}

/// [`trigger_pull_request_ci`], with the failure logged instead of propagated.
///
/// Every caller is a side-effect of something already committed — a PR row, a
/// pushed branch — so a pipeline that could not be created must not turn that
/// into an error the user sees.
pub async fn trigger_pull_request_ci_best_effort(
    db: &DatabaseConnection,
    repo_root: &Path,
    pr: &pull_request::Model,
    actor_id: Option<i64>,
    ci: &PipelineCi<'_>,
) {
    trigger_within_best_effort(db, repo_root, pr, None, actor_id.into(), ci, None).await;
}

/// [`trigger_pull_request_ci_best_effort`] for a specific `pull_request`
/// activity type (`opened`, `synchronize`, `reopened`).
pub async fn trigger_pull_request_ci_for_action_best_effort(
    db: &DatabaseConnection,
    repo_root: &Path,
    pr: &pull_request::Model,
    action: Option<&str>,
    actor_id: Option<i64>,
    ci: &PipelineCi<'_>,
) {
    trigger_within_best_effort(db, repo_root, pr, action, actor_id.into(), ci, None).await;
}

/// [`trigger_pull_request_ci_best_effort`] for a push that brought the head and has
/// started `pipelines`.
pub(crate) async fn trigger_within_best_effort(
    db: &DatabaseConnection,
    repo_root: &Path,
    pr: &pull_request::Model,
    action: Option<&str>,
    by: crate::ci::StartedBy,
    ci: &PipelineCi<'_>,
    mut pipelines: Option<&mut PushPipelines>,
) {
    let triggered = trigger_pull_request_ci_for_action(
        db,
        repo_root,
        pr,
        action,
        by,
        ci,
        pipelines.as_deref_mut(),
    )
    .await;
    if let Err(error) = triggered {
        let ref_name = pull_request_ref(pr);
        let recorded = match pr.head_sha.as_deref() {
            Some(head_sha) => {
                crate::ci::publish_configuration_failure(
                    failure_params(db, pr, head_sha, &ref_name, by, ci),
                    &error,
                )
                .await
            }
            None => Ok(None),
        };
        if let (Ok(Some(_)), Some(pipelines)) = (&recorded, pipelines) {
            pipelines.count_started();
        }
        match recorded {
            Ok(Some(pipeline_id)) => tracing::warn!(
                pr_id = pr.id,
                pipeline_id,
                error = %format!("{error:#}"),
                "pull_request CI configuration was rejected after the PR operation committed; recorded a failed pipeline"
            ),
            Ok(None) => tracing::warn!(
                pr_id = pr.id,
                error = %format!("{error:#}"),
                "failed to trigger the pull_request CI pipeline"
            ),
            Err(record_error) => tracing::warn!(
                pr_id = pr.id,
                trigger_error = %format!("{error:#}"),
                error = %format!("{record_error:#}"),
                "pull_request CI configuration was rejected, but its failed pipeline could not be recorded"
            ),
        }
    }
}

/// Record a maintainer's permission for this PR's current head to run CI.
///
/// The counterpart of the fork gate in [`trigger_pull_request_ci`]. Returns the
/// reloaded pull request, whose `ci_approved_sha` now names the head that was
/// approved — the caller triggers the pipeline from it.
///
/// `seen_head` is the head the approver read. Five refusals, and each is a
/// different thing having gone wrong:
///
/// - a PR that is not `open` has nothing left to check. That is a **conflict**
///   rather than a bad request: the call is well-formed and the identical one
///   succeeds once the PR is reopened, which is the answer every other state
///   gate on a pull request already gives (`merge_pr`, `enable_auto_merge`,
///   the merge queue's `enqueue`, `submit_review`);
/// - a PR with no `head_sha` has no commit to approve, which is a repository
///   that has not been walked yet rather than a caller error;
/// - the caller does not say which head was read: a **bad request**. A merge
///   takes the current head then, but this hands the repository's secrets to
///   the commit, and no other forge's client has to be served here;
/// - the head is not `seen_head`: a push landed after the approver read the
///   diff, a **conflict** for the same reason as the next one;
/// - the head moved between the approver reading the PR and this write — also a
///   **conflict**: the maintainer approved a diff that is no longer there, and
///   silently stamping the new commit instead is precisely the bypass this gate
///   exists to prevent.
pub async fn approve_pull_request_ci(
    db: &DatabaseConnection,
    pr: &pull_request::Model,
    actor_id: i64,
    seen_head: Option<&str>,
) -> Result<pull_request::Model> {
    if pr.state != "open" {
        return Err(crate::error::conflict(format!(
            "only an open pull request can have its CI approved (current: {})",
            pr.state
        )));
    }
    let Some(head_sha) = pr.head_sha.as_deref() else {
        return Err(crate::error::invalid_request(
            "this pull request has no head commit to approve",
        ));
    };
    // `approve_ci_for_head` below stamps `head_sha` only while it is still the
    // head, so the commit approved is the one the approver saw.
    if super::service::require_named_head(seen_head)? != head_sha {
        return Err(crate::error::head_moved(
            "the pull request head is no longer the commit you reviewed; re-read it and approve the new head",
        ));
    }
    if !rg_db::ops::pull_request_ops::approve_ci_for_head(db, pr.id, head_sha, actor_id).await? {
        return Err(crate::error::head_moved(
            "the pull request head moved while the approval was being recorded; re-read it and approve the new head",
        ));
    }
    rg_db::ops::pull_request_ops::find_by_id(db, pr.id)
        .await?
        .context("approved pull request disappeared")
}

/// Cancel the `pull_request` pipelines a PR has stopped needing.
///
/// A `pull_request` pipeline exists to answer one question — "is this PR's head
/// fit to merge?" — and a PR that has left `open` has ended that question
/// without ending the run. Left going, its jobs are handed to real runners and
/// burn real minutes on a branch nobody will merge; and because
/// [`pull_request_ref`] is *stable* across the PR's whole life, a repository
/// that declares `concurrency:` without `cancel_in_progress` then has every
/// later trigger on that ref — a reopen, a push to the head branch — refused
/// outright for an active pipeline that answers a dead question
/// (card_f68eac170fa5).
///
/// Cancelled on the way to **both** terminal states, `closed` and `merged`, and
/// that is a deliberate answer rather than an oversight. A merge does not have
/// to wait for this pipeline — the merge queue builds its own merge-group run,
/// and a force-merge or a repository with no required checks does not wait for
/// anything — so a merge with the PR run still going is a real state, and once
/// the merge has happened nobody will act on that run's verdict either. The
/// common case where CI is what *caused* the merge costs one query and changes
/// nothing: the pipeline is already terminal, so
/// [`find_active_pipelines_by_ref`](rg_db::ops::pipeline_ops::find_active_pipelines_by_ref)
/// does not even return it.
///
/// Best-effort, like the merge queue's [`release_merge_group_pipeline`]: the
/// state change the caller was told about is already committed, and a pipeline
/// that will not cancel must not unwind it. Best-effort is not silent — a
/// failure leaves a live pipeline and nothing else in the system will come back
/// for it, so every failure names the PR, the ref and the full cause chain.
///
/// [`release_merge_group_pipeline`]: super::merge_queue
pub async fn cancel_pull_request_ci(
    db: &DatabaseConnection,
    pr: &pull_request::Model,
    reason: &str,
) {
    let ref_name = pull_request_ref(pr);
    let active = match rg_db::ops::pipeline_ops::find_active_pipelines_by_ref(
        db, pr.repo_id, &ref_name,
    )
    .await
    {
        Ok(pipelines) => pipelines,
        Err(error) => {
            tracing::warn!(
                pr_id = pr.id,
                pr_number = pr.number,
                ref_name = %ref_name,
                reason,
                error = %format!("{error:#}"),
                "pull_request pipelines left running: the PR left `open` and its active runs could not be read"
            );
            return;
        }
    };
    for pipeline in active {
        match rg_db::ops::pipeline_ops::cancel_pipeline_chain(db, pipeline.id).await {
            Ok(true) => tracing::info!(
                pr_id = pr.id,
                pr_number = pr.number,
                pipeline_id = pipeline.id,
                reason,
                "canceled the pull_request pipeline its PR no longer needs"
            ),
            // Already terminal by the time the transaction ran — the ordinary
            // outcome for a PR merged because its CI went green.
            Ok(false) => {}
            Err(error) => tracing::warn!(
                pr_id = pr.id,
                pr_number = pr.number,
                pipeline_id = pipeline.id,
                reason,
                error = %format!("{error:#}"),
                "pull_request pipeline left running: its PR left `open` and nothing else will come back for it"
            ),
        }
    }
}

#[cfg(test)]
mod configuration_failure_tests {
    use super::*;
    use crate::test_support::migrated_memory_database;
    use rg_db::entities::{pull_request, repository};
    use sea_orm::{ActiveModelTrait, NotSet, Set};

    /// Refuses every trigger the way a repository-owned workflow this engine
    /// cannot honour does.
    struct RefusingPullRequestCi;

    impl crate::ci::CiTrigger for RefusingPullRequestCi {
        fn has_ci_config(&self, _repo_path: &Path, _commit_sha: &str) -> bool {
            true
        }

        fn has_workflow_for_event(&self, _query: crate::ci::WorkflowEventQuery<'_>) -> bool {
            true
        }

        fn trigger_pipeline<'a>(
            &'a self,
            _params: crate::ci::TriggerPipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<i64>> + Send + 'a>>
        {
            Box::pin(async {
                Err(crate::error::invalid_request(
                    "unsupported key `types` in .gitea/workflows/pr.yml",
                ))
            })
        }

        fn resume_pipeline<'a>(
            &'a self,
            _params: crate::ci::ResumePipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + 'a>>
        {
            unreachable!("the test never resumes a pipeline")
        }
    }

    /// card_32422b3fdab1: the diagnostic run a refused PR configuration leaves
    /// behind has to carry the branch the PR targets.
    ///
    /// `retry` accepts a pipeline whatever its status, and "run the failed one
    /// again" is the most likely retry of all. Recorded without `base_branch`,
    /// the retry of a PR into a non-default branch is matched against the
    /// default branch: its `branches:` workflow selects nothing and the run
    /// falls through to `.plombir-git-ci.yml`, so a run that honestly failed on
    /// "CI configuration rejected" comes back on a different graph.
    #[tokio::test]
    async fn a_refused_pull_request_configuration_records_the_branch_it_targeted() {
        let db = migrated_memory_database().await;
        let now = chrono::Utc::now();
        let user = rg_db::ops::user_ops::create_user(
            &db,
            "pr-config-owner",
            "pr-config@example.invalid",
            "",
            "PR Config",
        )
        .await
        .expect("create repository owner");
        let repository = rg_db::ops::repo_ops::create(
            &db,
            repository::ActiveModel {
                id: NotSet,
                owner_id: Set(user.id),
                name: Set("pr-config".into()),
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
        .expect("create repository");
        let head_sha = "0123456789012345678901234567890123456789";
        let pr = pull_request::ActiveModel {
            repo_id: Set(repository.id),
            number: Set(7),
            title: Set("a pull request into a branch that is not the default".into()),
            state: Set("open".into()),
            author_id: Set(user.id),
            head_branch: Set("feature".into()),
            base_branch: Set("develop".into()),
            head_sha: Set(Some(head_sha.into())),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&db)
        .await
        .expect("create pull request");

        let trigger = RefusingPullRequestCi;
        trigger_pull_request_ci_best_effort(
            &db,
            Path::new("/nonexistent-repo-root"),
            &pr,
            Some(user.id),
            &PipelineCi {
                trigger: &trigger,
                write_pool: None,
                notifier: None,
                docker_enabled: false,
                external_runners: false,
                allow_host_runner: false,
                jwt_secret: None,
                encryption_key: None,
                external_url: None,
                storage_limits: Default::default(),
            },
        )
        .await;

        let (pipelines, total) =
            rg_db::ops::pipeline_ops::list_pipelines_by_repo_paginated(&db, repository.id, 0, 10)
                .await
                .expect("list repository pipelines");
        assert_eq!(
            total, 1,
            "the refusal must leave exactly one diagnostic run"
        );
        assert_eq!(pipelines[0].status, "failed");
        assert_eq!(pipelines[0].trigger_type, PULL_REQUEST_EVENT);
        assert_eq!(
            pipelines[0].base_branch.as_deref(),
            Some("develop"),
            "the diagnostic row did not record the branch the PR targets, so its retry is \
             judged against whatever this repository defaults to today"
        );
        assert_eq!(
            pipelines[0].head_branch.as_deref(),
            Some("feature"),
            "the diagnostic row did not record the branch the PR comes from, so its retry \
             reads `github.head_ref` as ''"
        );
        assert_eq!(
            pipelines[0].previous_sha, None,
            "a PR trigger has no previous revision of its ref, and the row must not invent one"
        );
    }
}
