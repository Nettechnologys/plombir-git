//! CI triggering for published releases (`on: release`).
//!
//! A release publication runs matching `on: release` workflows from the commit
//! that `refs/tags/<tag_name>` resolves to (peeling annotated tags to their
//! commit SHA), with `GITHUB_REF = refs/tags/<tag_name>` and the same
//! repository secrets as a push of that tag.

use std::path::Path;

use sea_orm::DatabaseConnection;

use crate::pull_request::ci::PipelineCi;

/// Trigger `on: release` CI for a newly published release, best-effort.
///
/// Called from a tracked background task once the release row has atomically
/// transitioned to published. Never propagates errors to the release response;
/// invalid repository CI configurations are persisted as a failed configuration
/// pipeline so the author sees the reason.
pub async fn trigger_release_ci_best_effort(
    db: &DatabaseConnection,
    repo_root: &Path,
    repo_id: i64,
    actor_id: i64,
    tag_name: &str,
    event_action: &str,
    ci: &PipelineCi<'_>,
) -> Option<i64> {
    let storage = match crate::repo::service::keep_storage_in_place(db, repo_root, repo_id).await {
        Ok(storage) => storage,
        Err(error) if error.is::<crate::error::NotFound>() => return None,
        Err(error) => {
            tracing::warn!(
                repo_id,
                tag_name,
                error = %format!("{error:#}"),
                "release CI skipped: repository storage is unavailable"
            );
            return None;
        }
    };
    let repo_path = repo_root.join(format!("{}/{}.git", storage.owner, storage.name));
    let ref_name = format!("refs/tags/{tag_name}");
    let lookup_ref = ref_name.clone();
    let commit_sha = match crate::repo::refs::run_ref_read(
        &repo_path,
        "resolve release tag commit for CI",
        move |path| crate::repo::refs::resolve_commit(path, &lookup_ref),
    )
    .await
    {
        Ok(sha) => sha,
        Err(error) => {
            tracing::warn!(
                repo_id,
                tag_name,
                error = %format!("{error:#}"),
                "release CI skipped: could not resolve tag commit"
            );
            return None;
        }
    };

    let matched = ci
        .trigger
        .has_workflow_for_event_async(crate::ci::WorkflowEventQuery {
            repo_path: &repo_path,
            commit_sha: &commit_sha,
            event: crate::ci::RELEASE_EVENT,
            event_action: Some(event_action),
            ref_name: &ref_name,
            base_branch: None,
            previous_sha: None,
        })
        .await;
    match matched {
        Ok(false) => return None,
        Ok(true) => {}
        Err(error) => {
            if let Err(pub_err) = crate::ci::publish_configuration_failure(
                crate::ci::ConfigurationFailureParams {
                    db,
                    write_pool: ci.write_pool,
                    notifier: ci.notifier.as_ref(),
                    repo_id,
                    commit_sha: &commit_sha,
                    ref_name: &ref_name,
                    trigger_type: crate::ci::RELEASE_EVENT,
                    by: Some(actor_id).into(),
                    base_branch: None,
                    head_branch: None,
                    previous_sha: None,
                    schedule: None,
                },
                &error,
            )
            .await
            {
                tracing::warn!(
                    repo_id,
                    tag_name,
                    error = %format!("{pub_err:#}"),
                    "failed to record release CI configuration failure"
                );
            }
            return None;
        }
    }

    match ci
        .trigger
        .trigger_pipeline(crate::ci::TriggerPipelineParams {
            by_hand: false,
            db,
            repo_root,
            repo_path: &repo_path,
            repo_id,
            commit_sha: &commit_sha,
            ref_name: &ref_name,
            trigger_type: crate::ci::RELEASE_EVENT,
            event_action: Some(event_action),
            base_branch: None,
            head_branch: None,
            previous_sha: None,
            inputs: None,
            triggered_by: Some(actor_id),
            docker_enabled: ci.docker_enabled,
            external_runners: ci.external_runners,
            allow_host_runner: ci.allow_host_runner,
            jwt_secret: ci.jwt_secret,
            encryption_key: ci.encryption_key,
            external_url: ci.external_url,
            schedule: None,
        })
        .await
    {
        Ok(pipeline_id) => Some(pipeline_id),
        Err(error) if error.is::<crate::ci::NoMatchingCiJobs>() => None,
        Err(error) => {
            if let Err(pub_err) = crate::ci::publish_configuration_failure(
                crate::ci::ConfigurationFailureParams {
                    db,
                    write_pool: ci.write_pool,
                    notifier: ci.notifier.as_ref(),
                    repo_id,
                    commit_sha: &commit_sha,
                    ref_name: &ref_name,
                    trigger_type: crate::ci::RELEASE_EVENT,
                    by: Some(actor_id).into(),
                    base_branch: None,
                    head_branch: None,
                    previous_sha: None,
                    schedule: None,
                },
                &error,
            )
            .await
            {
                tracing::warn!(
                    repo_id,
                    tag_name,
                    error = %format!("{pub_err:#}"),
                    "failed to record release CI configuration failure"
                );
            }
            None
        }
    }
}
