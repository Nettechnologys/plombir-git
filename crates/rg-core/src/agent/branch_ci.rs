//! The `push` pipeline of an agent's branch, once a person let it run.
//!
//! A push to a branch an agent run writes starts no pipeline, whoever makes it
//! ([`crate::pull_request::ci::ref_under_agent_write_prefix`]): the workflow
//! files on it are the agent's. What the push would have run waits, with the
//! pull request's own CI, for a person to approve the head. The approval lets
//! both run. With `on: pull_request` alone, a repository whose workflows say
//! `on: push` had no CI for an agent's work at all, and a rule that requires a
//! check of theirs held it for good (card_6a3d63af7ea7).

use std::path::Path;

use anyhow::{Context, Result};
use sea_orm::DatabaseConnection;

use rg_db::entities::{pull_request, repository};
use rg_db::ops::withheld_push_ops;

use crate::pull_request::ci::PipelineCi;

/// Start the `push` pipeline that was withheld from the head of `pr`, and
/// answer its id; `None` when there is none to start: the head is a fork's or
/// no agent's, a person's push has run that commit of that branch before it was
/// an agent's, or no workflow runs on it.
///
/// It is started once for a commit of a branch. The question is answered in the
/// transaction that publishes the answer ([`withheld_push_ops`]), so of any
/// number of approvals, at once or later, on one server or several, one starts
/// it and the others get what that one got: the pipeline, the failed pipeline of
/// a broken configuration, or that there is nothing to run. What failed on the
/// server's side is no answer, and the next approval tries again; so does one
/// after a server that stopped in between.
///
/// The caller has made sure that `head_sha` may run with the repository's
/// secrets. This is not a second gate.
#[allow(clippy::too_many_arguments)]
pub async fn start_withheld_push(
    db: &DatabaseConnection,
    repo_root: &Path,
    repository: &repository::Model,
    repo_path: &Path,
    pr: &pull_request::Model,
    head_sha: &str,
    actor_id: Option<i64>,
    ci: &PipelineCi<'_>,
) -> Result<Option<i64>> {
    // A fork's push ran in the fork, with the fork's own workflows.
    if pr.head_repo_id.is_some() || !crate::pull_request::ci::holds_agent_writes(db, pr).await? {
        return Ok(None);
    }
    let ref_name = format!("refs/heads/{}", pr.head_branch);
    if let Some(answered) = withheld_push_ops::find(db, repository.id, &ref_name, head_sha).await? {
        return Ok(answered.pipeline_id);
    }
    if rg_db::ops::pipeline_ops::push_pipeline_exists(db, repository.id, &ref_name, head_sha)
        .await?
    {
        return Ok(None);
    }
    if !ci
        .trigger
        .has_ci_config_checked_async(repo_path, head_sha)
        .await?
    {
        return nothing_to_run(db, repository.id, &ref_name, head_sha).await;
    }

    // Where the branch stood before the push is where it left the base: every
    // push since was withheld too, and a `paths:` filter is to see all of it.
    let branched_at = {
        let repo_path = repo_path.to_path_buf();
        let base = format!("refs/heads/{}", pr.base_branch);
        let head = head_sha.to_string();
        crate::blocking::run_blocking_git("find where an agent's branch began", move || {
            merge_base(&repo_path, &base, &head)
        })
        .await?
    };
    let started = ci
        .trigger
        .trigger_withheld_push(crate::ci::TriggerPipelineParams {
            by_hand: false,
            db,
            repo_root,
            repo_path,
            repo_id: repository.id,
            commit_sha: head_sha,
            ref_name: &ref_name,
            trigger_type: "push",
            event_action: None,
            base_branch: None,
            head_branch: None,
            previous_sha: branched_at.as_deref(),
            inputs: None,
            triggered_by: actor_id,
            docker_enabled: ci.docker_enabled,
            external_runners: ci.external_runners,
            allow_host_runner: ci.allow_host_runner,
            jwt_secret: ci.jwt_secret,
            encryption_key: ci.encryption_key,
            external_url: ci.external_url,
            schedule: None,
        })
        .await;
    let error = match started {
        Ok(pipeline_id) => {
            tracing::info!(
                pipeline_id,
                pr_id = pr.id,
                ref_name = %ref_name,
                "the push pipeline withheld from an agent's branch was started"
            );
            return Ok(Some(pipeline_id));
        }
        Err(error) => error,
    };
    if error
        .downcast_ref::<crate::ci::NoMatchingCiJobs>()
        .is_some()
    {
        return nothing_to_run(db, repository.id, &ref_name, head_sha).await;
    }
    if is_taken(&error) {
        return answered(db, repository.id, &ref_name, head_sha).await;
    }
    // A workflow file that is wrong shows as a failed pipeline, as after any
    // push.
    let recorded = crate::ci::publish_withheld_push_failure(
        crate::ci::ConfigurationFailureParams {
            db,
            write_pool: ci.write_pool,
            notifier: ci.notifier.as_ref(),
            repo_id: repository.id,
            commit_sha: head_sha,
            ref_name: &ref_name,
            trigger_type: "push",
            by: actor_id.into(),
            base_branch: None,
            head_branch: None,
            previous_sha: branched_at.as_deref(),
            schedule: None,
        },
        &error,
    )
    .await;
    let recorded = match recorded {
        Err(error) if is_taken(&error) => {
            return answered(db, repository.id, &ref_name, head_sha).await;
        }
        recorded => recorded.context("record the failed push pipeline of an agent's branch")?,
    };
    match recorded {
        Some(pipeline_id) => {
            tracing::warn!(
                pipeline_id,
                pr_id = pr.id,
                error = %format!("{error:#}"),
                "the CI configuration on an agent's branch was rejected; recorded a failed pipeline"
            );
            Ok(Some(pipeline_id))
        }
        None => Err(error),
    }
}

fn is_taken(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<crate::ci::WithheldPushTaken>()
        .is_some()
}

/// The pipeline another approval of the same commit started.
async fn answered(
    db: &DatabaseConnection,
    repo_id: i64,
    ref_name: &str,
    commit_sha: &str,
) -> Result<Option<i64>> {
    Ok(withheld_push_ops::find(db, repo_id, ref_name, commit_sha)
        .await?
        .and_then(|answered| answered.pipeline_id))
}

/// Write down that no workflow runs on the push, unless another approval of the
/// same commit has found something else.
async fn nothing_to_run(
    db: &DatabaseConnection,
    repo_id: i64,
    ref_name: &str,
    commit_sha: &str,
) -> Result<Option<i64>> {
    if withheld_push_ops::claim(db, repo_id, ref_name, commit_sha).await? {
        return Ok(None);
    }
    answered(db, repo_id, ref_name, commit_sha).await
}

/// The commit both `base` and `head` come from; `None` when they share none.
fn merge_base(repo_path: &Path, base: &str, head: &str) -> Result<Option<String>> {
    let git = rg_git::cli_gateway::global_gateway()
        .as_ref()
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let output = git.run(&["merge-base", base, head], Some(repo_path))?;
    if output.status.code() == Some(1) {
        return Ok(None);
    }
    output
        .ensure_success()
        .context("git could not tell where an agent's branch began")?;
    Ok(output.stdout_str().lines().next().map(str::to_owned))
}
