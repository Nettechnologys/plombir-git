//! A run that comes to its `concurrency.group` after a newer one
//! (card_3b276cf69985).
//!
//! What starts the pipeline of a push is detached from it, so the one of an
//! older commit may be last to get here. It would cancel the pipeline of the
//! newer commit, or take its place in the queue, and nothing would start that
//! one again. So under the group's lock it is asked whether the run is late, and
//! one that is leaves the others alone.
//!
//! Git is read before that ([`look`]): the lock is the write lock of the whole
//! database on SQLite. Under it ([`arrival`]) it only has to hold that nothing
//! was published meanwhile that was not looked at.

use std::path::Path;

use anyhow::{Context, Result};
use rg_core::ci::TriggerPipelineParams;
use rg_db::entities::pipeline;
use rg_db::ops::pipeline_concurrency_ops::{
    came_late, others_on_errand, Errand, Seen as GroupSeen, Standing,
};
use rg_db::ops::pull_request_ops;
use sea_orm::ConnectionTrait;

/// How often a run looks before it joins its group whatever comes in between.
pub(crate) const LOOKS: usize = 5;

/// What there was to see of a run and its group outside the group's lock.
#[derive(Default)]
pub(crate) struct Seen {
    /// The pipelines the run may be late for.
    group: GroupSeen,
    /// Whether the ref of the run is at its commit.
    is_current: bool,
}

/// What a run that is about to join its group finds.
pub(crate) enum Arrival {
    /// Nothing newer is there.
    InTime,
    /// A newer one is; the text says so to people.
    Late(String),
    /// Another request has started the run of this very merge group.
    Started(i64),
    /// A pipeline has come that was not there to be [looked](look) at.
    Unseen,
}

/// Whether anything is to be read of git for the run.
fn is_about_a_ref(params: &TriggerPipelineParams<'_>) -> bool {
    !params.by_hand && params.trigger_type != rg_core::pull_request::PULL_REQUEST_EVENT
}

/// Read what [`arrival`] needs of git.
pub(crate) async fn look(
    db: &impl ConnectionTrait,
    params: &TriggerPipelineParams<'_>,
    group: &str,
) -> Result<Seen> {
    if !is_about_a_ref(params) {
        return Ok(Seen::default());
    }
    // Before the ref, not after it: the pipeline of a commit that the ref is
    // moved to in between is not among them, and counts as unseen.
    let others = others_of_ref(db, params, group).await?;
    if others.is_empty() && params.trigger_type != rg_db::ops::pipeline_ops::MERGE_GROUP_TRIGGER {
        return Ok(Seen::default());
    }
    let ran_for = RanFor {
        repo_id: params.repo_id,
        repo_path: params.repo_path,
        ref_name: params.ref_name,
        commit_sha: params.commit_sha,
    };
    let now_at = ran_for.ids_now().await?;
    Ok(Seen {
        is_current: now_at.iter().any(|id| id == params.commit_sha),
        group: ran_for.see(others, &now_at).await,
    })
}

/// Say, under the lock of `group`, whether the run of `params` is late.
pub(crate) async fn arrival(
    tx: &impl ConnectionTrait,
    params: &TriggerPipelineParams<'_>,
    group: &str,
    seen: &Seen,
) -> Result<Arrival> {
    if params.by_hand {
        return Ok(Arrival::InTime);
    }
    if !is_about_a_ref(params) {
        return of_pull_request(tx, params).await;
    }
    let others = others_of_ref(tx, params, group).await?;
    if params.trigger_type == rg_db::ops::pipeline_ops::MERGE_GROUP_TRIGGER {
        // Two passes over the queue may build one entry at once. The ref of the
        // entry is at the group built last.
        if !seen.is_current {
            return Ok(Arrival::Late("the merge group was built anew".to_string()));
        }
        let started = rg_db::ops::pipeline_ops::find_merge_group_pipeline(
            tx,
            params.repo_id,
            params.commit_sha,
        )
        .await?;
        if let Some(pipeline) = started {
            return Ok(Arrival::Started(pipeline.id));
        }
    }
    // That a branch or a tag has moved on does not make the run of a push late:
    // the push that moved it may have nothing to run, and this one is all there
    // is then. It is late if the pipeline of a newer commit is there already.
    Ok(match seen.group.compare(&others) {
        Standing::InTime => Arrival::InTime,
        Standing::Late(newer) => Arrival::Late(for_a_newer_commit(newer, params.ref_name)),
        Standing::Unseen => Arrival::Unseen,
    })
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

/// The pipelines in the group, themselves or with a job, that do the same work as the
/// run for another commit of its ref, with that commit.
async fn others_of_ref(
    db: &impl ConnectionTrait,
    params: &TriggerPipelineParams<'_>,
    group: &str,
) -> Result<Vec<(i64, String)>> {
    let errand = Errand {
        commit_sha: params.commit_sha,
        ref_name: params.ref_name,
        trigger_type: params.trigger_type,
        schedule_workflow: params.schedule.map(|run| run.workflow),
        schedule_cron: params.schedule.map(|run| run.cron),
    };
    others_on_errand(db, params.repo_id, group, errand).await
}

/// Read of git whom a job of `pipeline` that is about to join `group` comes late for.
///
/// A job comes to its group when its stage is reached, so that of an older commit may
/// be last though its pipeline was first. The run of a pull request is no exception:
/// its pipeline is there and goes on, and the head has a job to leave alone or not.
pub(crate) async fn look_for_job(
    db: &impl ConnectionTrait,
    repo_path: &Path,
    pipeline: &pipeline::Model,
    group: &str,
) -> Result<GroupSeen> {
    let others = others_on_errand(db, pipeline.repo_id, group, Errand::from(pipeline)).await?;
    if others.is_empty() {
        return Ok(GroupSeen::default());
    }
    let ran_for = RanFor {
        repo_id: pipeline.repo_id,
        repo_path,
        ref_name: &pipeline.ref_name,
        commit_sha: &pipeline.commit_sha,
    };
    let number = if pipeline.trigger_type == rg_core::pull_request::PULL_REQUEST_EVENT {
        rg_core::pull_request::pull_request_number_of_ref(&pipeline.ref_name)
    } else {
        None
    };
    let now_at = match number {
        Some(number) => pull_request_ops::find_by_repo_and_number(db, pipeline.repo_id, number)
            .await
            .context("look for the head of the pull request a job is for")?
            .and_then(|pr| pr.head_sha)
            .into_iter()
            .collect(),
        None => ran_for.ids_now().await?,
    };
    Ok(ran_for.see(others, &now_at).await)
}

/// The log of a job that `newer` was in `group` before.
pub(crate) fn job_came_late(group: &str, newer: i64, ref_name: &str) -> String {
    format!(
        "{}\n",
        came_late(group, &for_a_newer_commit(newer, ref_name))
    )
}

fn for_a_newer_commit(pipeline_id: i64, ref_name: &str) -> String {
    format!("pipeline #{pipeline_id} is for a newer commit of {ref_name}")
}

/// The commit of a ref that something is run for.
struct RanFor<'a> {
    repo_id: i64,
    repo_path: &'a Path,
    ref_name: &'a str,
    commit_sha: &'a str,
}

impl RanFor<'_> {
    /// What the ref is at now: its own target, which for an annotated tag is the tag,
    /// and the commit. Empty when it is gone.
    async fn ids_now(&self) -> Result<Vec<String>> {
        let (repo_path, ref_name) = (self.repo_path.to_path_buf(), self.ref_name.to_string());
        rg_core::blocking::run_blocking_git("read the ref a run is for", move || {
            read_ids(&repo_path, &ref_name)
        })
        .await
    }

    /// Which of `others` are for a newer commit, when the ref is at `now_at`.
    async fn see(&self, others: Vec<(i64, String)>, now_at: &[String]) -> GroupSeen {
        let mut newer = Vec::new();
        if !now_at.iter().any(|id| id == self.commit_sha) {
            for (id, commit_sha) in &others {
                if now_at.contains(commit_sha) || self.comes_before(commit_sha).await {
                    newer.push(*id);
                }
            }
        }
        GroupSeen {
            others: others.into_iter().map(|(id, _)| id).collect(),
            newer,
        }
    }

    /// Whether the commit is part of the history of `other`. One that cannot be
    /// compared was pushed over and cleaned up, and is not newer.
    async fn comes_before(&self, other: &str) -> bool {
        match rg_git::kept_refs::is_ancestor(self.repo_path, self.commit_sha, other).await {
            Ok(is_before) => is_before,
            Err(error) => {
                tracing::warn!(
                    repo_id = self.repo_id,
                    ref_name = self.ref_name,
                    commit_sha = self.commit_sha,
                    other,
                    error = %format!("{error:#}"),
                    "two commits of one concurrency group could not be compared"
                );
                false
            }
        }
    }
}

fn read_ids(repo_path: &Path, ref_name: &str) -> Result<Vec<String>> {
    // Git takes no empty name, and a run without a ref has none that moved on.
    if ref_name.is_empty() {
        return Ok(Vec::new());
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::matrix_tests::{concurrency_trigger, trigger_fixture};
    use rg_db::entities::{pull_request, repository, user};
    use sea_orm::{ActiveModelTrait, ActiveValue::Set, EntityTrait};

    const CANCELS: &[u8] =
        b"on: [push, pull_request, merge_group]\nconcurrency:\n  group: deploy\n  cancel_in_progress: true\nbuild:\n  script: [echo one]\n";
    const WAITS: &[u8] =
        b"on: [push, pull_request, merge_group]\nconcurrency:\n  group: deploy\nbuild:\n  script: [echo one]\n";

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
            Self::with(&[(".plombir-git-ci.yml", config)]).await
        }

        async fn with(files: &[(&str, &[u8])]) -> Self {
            let (temp, old, db, user, repo) = trigger_fixture(files, "late.db").await;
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

    /// A workflow with the same group of its one job, or of the whole of it.
    fn workflow(of_job: bool, cancels: bool) -> String {
        let group = format!("{{ group: production, cancel-in-progress: {cancels} }}");
        let (whole, job) = if of_job {
            (String::new(), format!("    concurrency: {group}\n"))
        } else {
            (format!("concurrency: {group}\n"), String::new())
        };
        format!(
            "on: [push, pull_request]\n{whole}jobs:\n  ship:\n{job}    steps:\n      - run: echo ship\n"
        )
    }

    impl Repo {
        /// Let the held jobs of a pipeline join their groups, as when their stage is
        /// reached.
        async fn join(&self, pipeline: i64) {
            let jobs = rg_db::ops::pipeline_ops::list_jobs_by_pipeline(&self.db, pipeline);
            for job in jobs.await.unwrap() {
                crate::decide_deferred_condition(&self.db, self.temp.path(), &job, true)
                    .await
                    .expect("decide a job");
            }
        }

        /// The one job of each of `pipelines`.
        async fn jobs(&self, pipelines: &[i64]) -> Vec<String> {
            let mut statuses = Vec::new();
            for id in pipelines {
                let jobs = rg_db::ops::pipeline_ops::list_jobs_by_pipeline(&self.db, *id);
                statuses.extend(jobs.await.unwrap().into_iter().map(|job| job.status));
            }
            statuses
        }
    }

    /// card_5938062699b0: a job joins its group when its stage is reached, and that of the
    /// older commit may be the last to get there, whichever pipeline was first. Whether the
    /// group is of the job or of its whole workflow, before or after, the newer one keeps
    /// its place. When a person asks for the older commit, its job takes it.
    #[tokio::test]
    async fn a_late_job_leaves_the_group_to_that_of_a_newer_commit() {
        const FILE: &str = ".gitea/workflows/ci.yml";
        for cancels in [true, false] {
            for (event, ref_name, is_rewritten, old_of_job, new_of_job) in [
                ("push", "refs/heads/work", false, true, true),
                ("push", "refs/heads/work", true, true, true),
                ("push", "refs/tags/v1", false, true, true),
                ("pull_request", "refs/pull/7/head", false, true, true),
                ("push", "refs/heads/work", false, true, false),
                ("push", "refs/heads/work", false, false, true),
            ] {
                let case = format!(
                    "{ref_name}, cancels: {cancels}, rewritten: {is_rewritten}, \
                     of a job: {old_of_job}, {new_of_job}"
                );
                let old = workflow(old_of_job, cancels);
                let mut repo = Repo::with(&[(FILE, old.as_bytes())]).await;
                std::fs::write(
                    repo.temp.path().join(FILE),
                    workflow(new_of_job, cancels) + "# newer\n",
                )
                .unwrap();
                repo.git(&["add", "."]);
                repo.git(&["commit", "-q", "-m", "newest"]);
                repo.new = repo.git(&["rev-parse", "HEAD"]);
                if is_rewritten {
                    let tree = repo.git(&["rev-parse", "HEAD^{tree}"]);
                    repo.new = repo.git(&["commit-tree", &tree, "-m", "no parent"]);
                }
                if event == "push" {
                    repo.git(&["update-ref", ref_name, &repo.new]);
                } else {
                    repo.pull_request_at(&repo.new).await;
                }
                let run = |ref_name, sha: String, by_hand| {
                    let repo = &repo;
                    async move { repo.run(event, ref_name, &sha, by_hand).await.unwrap() }
                };
                // Of another branch, so neither older nor newer.
                let mut ahead = Vec::new();
                if !cancels {
                    let holder = repo.run("push", "refs/heads/other", &repo.old, false).await;
                    ahead.push(holder.unwrap());
                    repo.join(ahead[0]).await;
                }

                // A pipeline whose job joins by itself may be there first.
                let mut late = None;
                if old_of_job && event == "push" {
                    late = Some(run(ref_name, repo.old.clone(), false).await);
                }
                ahead.push(run(ref_name, repo.new.clone(), false).await);
                repo.join(*ahead.last().unwrap()).await;
                let late = match late {
                    Some(late) => late,
                    None if event == "push" => run(ref_name, repo.old.clone(), false).await,
                    None => {
                        // Started while the older commit was the head.
                        let pr = pull_request::Entity::find().one(&repo.db).await;
                        let mut pr: pull_request::ActiveModel = pr.unwrap().unwrap().into();
                        pr.head_sha = Set(Some(repo.old.clone()));
                        let mut pr = pr.update(&repo.db).await.unwrap().into();
                        let late = run(ref_name, repo.old.clone(), false).await;
                        pull_request::ActiveModel::set(
                            &mut pr,
                            pull_request::Column::HeadSha,
                            Some(repo.new.clone()).into(),
                        );
                        pr.update(&repo.db).await.unwrap();
                        late
                    }
                };
                repo.join(late).await;

                let pending = vec!["pending"; ahead.len()];
                assert_eq!(repo.jobs(&ahead).await, pending, "{case}");
                assert_eq!(repo.statuses(&ahead).await, pending, "{case}");
                assert_eq!(repo.jobs(&[late]).await, ["canceled"], "{case}");
                assert_eq!(repo.statuses(&[late]).await, ["canceled"], "{case}");
                let newer = *ahead.last().unwrap();
                let log = repo.log(late).await;
                assert!(
                    log.contains("came late")
                        && log.contains(&format!("pipeline #{newer} is for a newer commit")),
                    "{case}: {log}"
                );

                let again = run(ref_name, repo.old.clone(), true).await;
                repo.join(again).await;
                assert_eq!(
                    repo.jobs(&[again, newer]).await,
                    ["pending", "canceled"],
                    "{case}"
                );
            }
        }
    }

    /// Jobs that come in order take each other's place, and so does one whose newer
    /// pipeline has not got to the group yet, or is of another event.
    #[tokio::test]
    async fn a_job_is_late_only_for_a_newer_one_in_its_group() {
        let file = workflow(true, true);
        let files: &[(&str, &[u8])] = &[(".gitea/workflows/ci.yml", file.as_bytes())];
        let repo = Repo::with(files).await;
        const REF: &str = "refs/heads/work";
        repo.git(&["update-ref", REF, &repo.new]);
        let older = repo.run("push", REF, &repo.old, false).await.unwrap();
        let newer = repo.run("push", REF, &repo.new, false).await.unwrap();
        repo.join(older).await;
        assert_eq!(repo.jobs(&[older, newer]).await, ["pending", "pending"]);
        repo.join(newer).await;
        assert_eq!(repo.jobs(&[older, newer]).await, ["canceled", "pending"]);

        let of_another = repo.run("pull_request", REF, &repo.old, false).await;
        let of_another = of_another.unwrap();
        repo.join(of_another).await;
        assert_eq!(
            repo.jobs(&[newer, of_another]).await,
            ["canceled", "pending"]
        );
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

    /// A pipeline of another event does not do the work of this one: the run of a
    /// schedule has other workflows than a push, and than another entry of the schedule.
    /// Its hour does not come again.
    #[tokio::test]
    async fn a_run_is_late_only_for_a_pipeline_of_its_own_kind() {
        const WORKFLOW: &[u8] = b"on:\n  push:\n  schedule:\n    - cron: '0 3 * * *'\n    - cron: '0 4 * * *'\nconcurrency:\n  group: deploy\njobs:\n  build:\n    steps:\n      - run: echo one\n";
        const REF: &str = "refs/heads/work";
        let cron = |cron| {
            let workflow = "ci.yml";
            Some(rg_core::ci::ScheduledRun { workflow, cron })
        };
        let (push, three, four) = (None, cron("0 3 * * *"), cron("0 4 * * *"));
        let mut found = Vec::new();
        for (newer, late) in [
            (push, three),
            (three, push),
            (four, three),
            (three, three),
            (push, push),
        ] {
            let files: &[(&str, &[u8])] = &[(".gitea/workflows/ci.yml", WORKFLOW)];
            let repo = Repo::with(files).await;
            repo.git(&["update-ref", REF, &repo.new]);
            let run = |schedule: Option<rg_core::ci::ScheduledRun<'static>>, sha: String| {
                let repo = &repo;
                async move {
                    let event = schedule.map_or("push", |_| rg_core::ci::SCHEDULE_EVENT);
                    let of_event = concurrency_trigger(
                        &repo.db,
                        repo.temp.path(),
                        repo.repo.id,
                        &sha,
                        repo.user.id,
                        event,
                    );
                    let params = TriggerPipelineParams {
                        ref_name: REF,
                        schedule,
                        ..of_event
                    };
                    let id = crate::trigger_pipeline(params, &Default::default()).await;
                    id.expect("a pipeline is written down")
                }
            };
            let newer = run(newer, repo.new.clone()).await;
            let late = run(late, repo.old.clone()).await;
            found.push(repo.statuses(&[newer, late]).await.join(", "));
        }
        assert_eq!(
            found,
            [
                "pending, pending",
                "pending, pending",
                "pending, pending",
                "pending, canceled",
                "pending, canceled",
            ]
        );
    }

    /// While git is read for a run, others publish theirs: the group is not locked, nor is
    /// the database. What came in between is looked at as well.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_run_reads_git_outside_the_lock_and_looks_again_at_what_came_meanwhile() {
        const REF: &str = "refs/heads/work";
        let repo = Repo::new(CANCELS).await;
        repo.git(&["commit", "-q", "--allow-empty", "-m", "newest"]);
        let newest = repo.git(&["rev-parse", "HEAD"]);
        repo.git(&["update-ref", REF, &repo.old]);
        let oldest = repo.run("push", REF, &repo.old, false).await.unwrap();

        // The branch is at the commit of the run, but takes its time to say so.
        let file = [".git", ""]
            .map(|dir| repo.temp.path().join(dir).join(REF))
            .into_iter()
            .find(|file| file.exists())
            .expect("the ref has a file");
        std::fs::remove_file(&file).unwrap();
        let made = std::process::Command::new("mkfifo").arg(&file).status();
        assert!(made.unwrap().success());
        let reader = {
            let file = file.clone();
            // Opens once somebody reads.
            tokio::task::spawn_blocking(move || std::fs::File::options().write(true).open(file))
        };
        let meanwhile = async {
            let mut slow = reader.await.unwrap().unwrap();
            let moved = file.with_extension("moved");
            std::fs::write(&moved, format!("{newest}\n")).unwrap();
            std::fs::rename(&moved, &file).unwrap();
            let published = repo.run("push", REF, &newest, false).await;
            std::io::Write::write_all(&mut slow, format!("{}\n", repo.new).as_bytes()).unwrap();
            published.expect("nobody holds the database")
        };
        let both = async { tokio::join!(repo.run("push", REF, &repo.new, false), meanwhile) };
        let (late, current) = tokio::time::timeout(std::time::Duration::from_secs(60), both)
            .await
            .expect("the ref is read");
        assert_eq!(
            repo.statuses(&[oldest, current, late.unwrap()]).await,
            ["canceled", "pending", "canceled"]
        );
    }

    /// A run that names no ref has none that could have moved on.
    #[tokio::test]
    async fn a_run_without_a_ref_is_published() {
        let repo = Repo::new(CANCELS).await;
        let first = repo.run("push", "", &repo.old, false).await.unwrap();
        let second = repo.run("push", "", &repo.new, false).await.unwrap();
        assert_eq!(
            repo.statuses(&[first, second]).await,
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
