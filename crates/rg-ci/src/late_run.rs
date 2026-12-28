//! A run that comes to its `concurrency.group` after a newer one
//! (card_3b276cf69985).
//!
//! What starts the pipeline of a push is detached from it, so the one of an
//! older commit may be last to get here. It would cancel the pipeline of the
//! newer commit, or take its place in the queue, and nothing would start that
//! one again. So under the group's lock it is asked whether the run is late, and
//! one that is leaves the others alone.

use std::path::Path;

use anyhow::{Context, Result};
use rg_core::ci::TriggerPipelineParams;
use sea_orm::ConnectionTrait;

/// What a run that is about to join its group finds.
pub(crate) enum Arrival {
    /// Nothing newer is there.
    InTime,
    /// A newer one is; the text says so to people.
    Late(String),
    /// Another request has started the run of this very merge group.
    Started(i64),
}

/// Look, under the lock of `group`, whether the run of `params` is late.
pub(crate) async fn arrival(
    tx: &impl ConnectionTrait,
    params: &TriggerPipelineParams<'_>,
    group: &str,
) -> Result<Arrival> {
    if params.by_hand {
        return Ok(Arrival::InTime);
    }
    match params.trigger_type {
        rg_core::pull_request::PULL_REQUEST_EVENT => of_pull_request(tx, params).await,
        rg_db::ops::pipeline_ops::MERGE_GROUP_TRIGGER => of_merge_group(tx, params).await,
        _ => of_ref(tx, params, group).await,
    }
}

/// The run of a pull request is about its head, and about nothing once that has
/// moved on: whoever moved it starts the next one.
async fn of_pull_request(
    tx: &impl ConnectionTrait,
    params: &TriggerPipelineParams<'_>,
) -> Result<Arrival> {
    let Some(number) = rg_core::pull_request::pull_request_number_of_ref(params.ref_name) else {
        return Ok(Arrival::InTime);
    };
    let pr = rg_db::ops::pull_request_ops::find_by_repo_and_number(tx, params.repo_id, number)
        .await
        .context("look for the head of the pull request a run is for")?;
    Ok(match pr {
        Some(pr) if pr.head_sha.as_deref() != Some(params.commit_sha) => Arrival::Late(format!(
            "pull request #{number} was at another commit by then"
        )),
        _ => Arrival::InTime,
    })
}

/// Two passes over the queue may build one entry at once. The ref of the entry
/// is at the group built last.
async fn of_merge_group(
    tx: &impl ConnectionTrait,
    params: &TriggerPipelineParams<'_>,
) -> Result<Arrival> {
    if !ids_at(params)
        .await?
        .iter()
        .any(|id| id == params.commit_sha)
    {
        return Ok(Arrival::Late("the merge group was built anew".to_string()));
    }
    let started =
        rg_db::ops::pipeline_ops::find_merge_group_pipeline(tx, params.repo_id, params.commit_sha)
            .await?;
    Ok(started.map_or(Arrival::InTime, |pipeline| Arrival::Started(pipeline.id)))
}

/// That a branch or a tag has moved on does not make the run of a push late: the
/// push that moved it may have nothing to run, and this one is all there is
/// then. It is late if the pipeline of a newer commit is there already.
async fn of_ref(
    tx: &impl ConnectionTrait,
    params: &TriggerPipelineParams<'_>,
    group: &str,
) -> Result<Arrival> {
    let others: Vec<_> =
        rg_db::ops::pipeline_ops::find_active_pipelines_by_group(tx, params.repo_id, group)
            .await?
            .into_iter()
            .filter(|other| {
                other.ref_name == params.ref_name && other.commit_sha != params.commit_sha
            })
            .collect();
    if others.is_empty() {
        return Ok(Arrival::InTime);
    }
    let now_at = ids_at(params).await?;
    if now_at.iter().any(|id| id == params.commit_sha) {
        return Ok(Arrival::InTime);
    }
    for other in others.iter().rev() {
        if now_at.contains(&other.commit_sha) || comes_before(params, &other.commit_sha).await {
            return Ok(Arrival::Late(format!(
                "pipeline #{} is for a newer commit of {}",
                other.id, params.ref_name
            )));
        }
    }
    Ok(Arrival::InTime)
}

/// What the ref of the run is at now: its own target, which for an annotated tag
/// is the tag, and the commit. Empty when it is gone.
async fn ids_at(params: &TriggerPipelineParams<'_>) -> Result<Vec<String>> {
    let (repo_path, ref_name) = (params.repo_path.to_path_buf(), params.ref_name.to_string());
    rg_core::blocking::run_blocking_git("read the ref a run is for", move || {
        read_ids(&repo_path, &ref_name)
    })
    .await
}

fn read_ids(repo_path: &Path, ref_name: &str) -> Result<Vec<String>> {
    let repo = rg_git::repository::open(repo_path)?;
    let Some(mut reference) = repo
        .try_find_reference(ref_name)
        .with_context(|| format!("failed to look up {ref_name}"))?
    else {
        return Ok(Vec::new());
    };
    let mut ids: Vec<String> = reference
        .target()
        .try_id()
        .map(|id| id.to_string())
        .into_iter()
        .collect();
    let commit = reference
        .peel_to_id()
        .with_context(|| format!("failed to resolve {ref_name}"))?;
    ids.push(commit.to_string());
    Ok(ids)
}

/// Whether the commit of the run is part of the history of `other`. One that
/// cannot be compared was pushed over and cleaned up, and is not newer.
async fn comes_before(params: &TriggerPipelineParams<'_>, other: &str) -> bool {
    match rg_git::kept_refs::is_ancestor(params.repo_path, params.commit_sha, other).await {
        Ok(is_before) => is_before,
        Err(error) => {
            tracing::warn!(
                repo_id = params.repo_id,
                ref_name = params.ref_name,
                commit_sha = params.commit_sha,
                other,
                error = %format!("{error:#}"),
                "two commits of one concurrency group could not be compared"
            );
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::matrix_tests::{concurrency_trigger, trigger_fixture};
    use rg_db::entities::{pipeline, pull_request, repository, user};
    use sea_orm::{ActiveModelTrait, ActiveValue::Set, EntityTrait};

    const CANCELS: &[u8] =
        b"concurrency:\n  group: deploy\n  cancel_in_progress: true\nbuild:\n  script: [echo one]\n";
    const WAITS: &[u8] = b"concurrency:\n  group: deploy\nbuild:\n  script: [echo one]\n";

    struct Repo {
        temp: tempfile::TempDir,
        db: rg_db::DatabaseConnection,
        user: user::Model,
        repo: repository::Model,
        old: String,
        new: String,
    }

    impl Repo {
        /// `new` is a commit on top of `old`.
        async fn new(config: &'static [u8]) -> Self {
            let (temp, old, db, user, repo) =
                trigger_fixture(&[(".plombir-git-ci.yml", config)], "late.db").await;
            let mut repo = Self {
                temp,
                db,
                user,
                repo,
                new: String::new(),
                old,
            };
            repo.git(&["commit", "-q", "--allow-empty", "-m", "newer"]);
            repo.new = repo.git(&["rev-parse", "HEAD"]);
            repo
        }

        fn git(&self, args: &[&str]) -> String {
            let output = rg_git::cli_gateway::global_gateway()
                .as_ref()
                .unwrap()
                .run(args, Some(self.temp.path()))
                .unwrap();
            assert!(output.success(), "git {args:?}");
            output.stdout_str().trim().to_owned()
        }

        async fn pull_request_at(&self, head: &str) {
            let now = chrono::Utc::now();
            pull_request::ActiveModel {
                repo_id: Set(self.repo.id),
                number: Set(7),
                title: Set("late".to_string()),
                state: Set("open".to_string()),
                author_id: Set(self.user.id),
                head_branch: Set("feature".to_string()),
                base_branch: Set("main".to_string()),
                head_sha: Set(Some(head.to_string())),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            }
            .insert(&self.db)
            .await
            .expect("open a pull request");
        }

        async fn run(&self, event: &str, ref_name: &str, sha: &str, by_hand: bool) -> Result<i64> {
            crate::trigger_pipeline(
                TriggerPipelineParams {
                    ref_name,
                    by_hand,
                    ..concurrency_trigger(
                        &self.db,
                        self.temp.path(),
                        self.repo.id,
                        sha,
                        self.user.id,
                        event,
                    )
                },
                &Default::default(),
            )
            .await
        }

        async fn statuses(&self, pipelines: &[i64]) -> Vec<String> {
            let mut statuses = Vec::new();
            for id in pipelines {
                let row = pipeline::Entity::find_by_id(*id).one(&self.db).await;
                statuses.push(row.unwrap().expect("the pipeline is there").status);
            }
            statuses
        }

        async fn log(&self, pipeline: i64) -> String {
            rg_db::ops::pipeline_ops::list_jobs_by_pipeline(&self.db, pipeline)
                .await
                .unwrap()
                .into_iter()
                .filter_map(|job| job.log)
                .collect()
        }
    }

    /// The run of the older commit comes last. The pipeline of the newer one goes on, or
    /// keeps its place in the queue, and the late one says why it did not run. When a
    /// person asks for the older commit, it is run, as ever.
    #[tokio::test]
    async fn a_late_run_leaves_the_pipeline_of_a_newer_commit_alone() {
        for config in [CANCELS, WAITS] {
            for (event, ref_name, is_rewritten) in [
                ("push", "refs/heads/work", false),
                ("push", "refs/heads/work", true),
                ("push", "refs/tags/v1", false),
                ("pull_request", "refs/pull/7/head", false),
            ] {
                let waits = config == WAITS;
                let case = format!("{ref_name}, waits: {waits}, rewritten: {is_rewritten}");
                let mut repo = Repo::new(config).await;
                if is_rewritten {
                    repo.git(&["commit", "-q", "--amend", "--allow-empty", "-m", "other"]);
                    let tree = repo.git(&["rev-parse", "HEAD^{tree}"]);
                    repo.new = repo.git(&["commit-tree", &tree, "-m", "no parent"]);
                }
                if event == "push" {
                    repo.git(&["update-ref", ref_name, &repo.new]);
                } else {
                    repo.pull_request_at(&repo.new).await;
                }
                let mut ahead = Vec::new();
                if waits {
                    let holder = repo.run("push", "refs/heads/other", &repo.old, false).await;
                    ahead.push(holder.expect("the group is free"));
                }
                let newer = repo.run(event, ref_name, &repo.new, false).await;
                ahead.push(newer.expect("the newer commit"));

                let late = repo.run(event, ref_name, &repo.old, false).await;
                let late = late.expect("the late one is written down");
                assert_eq!(
                    repo.statuses(&ahead).await,
                    vec!["pending"; ahead.len()],
                    "{case}"
                );
                assert_eq!(repo.statuses(&[late]).await, ["canceled"], "{case}");
                let log = repo.log(late).await;
                assert!(log.contains("came late"), "{case}: {log}");

                let again = repo.run(event, ref_name, &repo.old, true).await;
                let again = again.expect("a person asked for it");
                assert_eq!(repo.statuses(&[again]).await, ["pending"], "{case}");
                let newer = *ahead.last().unwrap();
                assert_eq!(repo.statuses(&[newer]).await, ["canceled"], "{case}");
            }
        }
    }

    /// The branch has moved on, but no pipeline of a newer commit is there: the push that
    /// moved it may have nothing to run. The run in between is no longer wanted either
    /// way, as with runs that come in order.
    #[tokio::test]
    async fn a_run_is_not_late_for_a_branch_that_has_only_moved_on() {
        let mut repo = Repo::new(CANCELS).await;
        let between = std::mem::take(&mut repo.new);
        repo.git(&["commit", "-q", "--allow-empty", "-m", "docs"]);
        repo.git(&["update-ref", "refs/heads/work", "HEAD"]);

        let run = |sha: String| {
            let repo = &repo;
            async move { repo.run("push", "refs/heads/work", &sha, false).await }
        };
        let first = run(repo.old.clone()).await.expect("the first");
        assert_eq!(repo.statuses(&[first]).await, ["pending"]);
        let second = run(between).await.expect("the second");
        assert_eq!(
            repo.statuses(&[first, second]).await,
            ["canceled", "pending"]
        );
        // The one in between is newer than the first all the same.
        let late = run(repo.old.clone()).await.expect("the first again");
        assert_eq!(
            repo.statuses(&[second, late]).await,
            ["pending", "canceled"]
        );
    }

    /// The branch was taken back to a commit it had been at before. That one is the
    /// newest again.
    #[tokio::test]
    async fn a_run_is_not_late_for_a_branch_taken_back_to_its_commit() {
        let repo = Repo::new(CANCELS).await;
        repo.git(&["update-ref", "refs/heads/work", &repo.old]);
        let undone = repo.run("push", "refs/heads/work", &repo.new, false).await;
        let undone = undone.expect("what was undone");
        let current = repo.run("push", "refs/heads/work", &repo.old, false).await;
        let current = current.expect("what the branch is at");
        assert_eq!(
            repo.statuses(&[undone, current]).await,
            ["canceled", "pending"]
        );
    }

    /// Two passes over the merge queue build one entry at once. The slower one starts
    /// nothing for a group that was built anew, and gets the pipeline that is there for
    /// one that was not.
    #[tokio::test]
    async fn a_merge_group_keeps_its_pipeline_when_another_pass_comes_late() {
        for config in [CANCELS, WAITS] {
            let repo = Repo::new(config).await;
            let group = "refs/merge-queue/1";
            repo.git(&["update-ref", group, &repo.new]);
            let current = repo.run("merge_group", group, &repo.new, false).await;
            let current = current.expect("the group the entry stands at");

            let outdated = repo.run("merge_group", group, &repo.old, false).await;
            let error = outdated.expect_err("the group was built anew");
            assert!(error.is::<rg_core::ci::MergeGroupOutdated>(), "{error:#}");
            let same = repo.run("merge_group", group, &repo.new, false).await;
            assert_eq!(same.expect("the same group"), current);

            let all = pipeline::Entity::find().all(&repo.db).await.unwrap();
            assert_eq!(all.len(), 1, "{all:?}");
            assert_eq!(repo.statuses(&[current]).await, ["pending"]);

            let again = repo.run("merge_group", group, &repo.new, true).await;
            assert_ne!(again.expect("a retry by a person"), current);
        }
    }
}
