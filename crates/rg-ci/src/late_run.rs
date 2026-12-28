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
use sea_orm::ConnectionTrait;

/// How often a run looks before it joins its group whatever comes in between.
pub(crate) const LOOKS: usize = 5;

/// What there was to see of a run and its group outside the group's lock.
#[derive(Default)]
pub(crate) struct Seen {
    /// The pipelines the run may be late for.
    others: Vec<i64>,
    /// Those of them that are for a newer commit.
    newer: Vec<i64>,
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
    let now_at = ids_at(params).await?;
    let is_current = now_at.iter().any(|id| id == params.commit_sha);
    let mut newer = Vec::new();
    if !is_current {
        for (id, commit_sha) in &others {
            if now_at.contains(commit_sha) || comes_before(params, commit_sha).await {
                newer.push(*id);
            }
        }
    }
    Ok(Seen {
        others: others.into_iter().map(|(id, _)| id).collect(),
        newer,
        is_current,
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
    if let Some((id, _)) = others.iter().rev().find(|(id, _)| seen.newer.contains(id)) {
        return Ok(Arrival::Late(format!(
            "pipeline #{id} is for a newer commit of {}",
            params.ref_name
        )));
    }
    if others.iter().any(|(id, _)| !seen.others.contains(id)) {
        return Ok(Arrival::Unseen);
    }
    Ok(Arrival::InTime)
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

/// The active pipelines of the group that do the same work as the run for
/// another commit of its ref, with that commit.
///
/// Another event starts other workflows, and so does another entry of the
/// schedule: such a pipeline does not make up for the run, however new it is.
async fn others_of_ref(
    db: &impl ConnectionTrait,
    params: &TriggerPipelineParams<'_>,
    group: &str,
) -> Result<Vec<(i64, String)>> {
    let active =
        rg_db::ops::pipeline_ops::find_active_pipelines_by_group(db, params.repo_id, group).await?;
    Ok(active
        .into_iter()
        .filter(|other| {
            other.ref_name == params.ref_name
                && other.commit_sha != params.commit_sha
                && other.trigger_type == params.trigger_type
                && other.schedule_workflow.as_deref() == params.schedule.map(|run| run.workflow)
                && other.schedule_cron.as_deref() == params.schedule.map(|run| run.cron)
        })
        .map(|other| (other.id, other.commit_sha))
        .collect())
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
