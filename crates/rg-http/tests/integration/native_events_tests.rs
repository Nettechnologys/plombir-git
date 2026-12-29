//! card_d14d47db1b34: `.plombir-git-ci.yml` chooses with `on:` what starts it. With the
//! real engine, from the request to the pipelines there are after it.

use std::sync::Arc;

use crate::merge_queue_ci_tests::QueueFixture;
use crate::pull_request_ci_tests::drain_delivery_tracker;

const REPO: &str = "events";

struct Native {
    fixture: QueueFixture,
    owner: String,
}

impl Native {
    /// A repository with `yaml` as its native file on `main` and on `feature`, and an
    /// open pull request between them. Its jobs are for registered runners.
    async fn with(owner: &str, yaml: &str) -> Self {
        let files = [(".plombir-git-ci.yml", yaml)];
        let fixture = QueueFixture::build_on(owner, REPO, &files, |state| {
            state.ci_engine = Arc::new(rg_ci::CiEngine::new());
            state.external_runners = true;
        })
        .await;
        let native = Self {
            fixture,
            owner: owner.to_owned(),
        };
        native.settle().await;
        native
    }

    async fn settle(&self) {
        drain_delivery_tracker(&self.fixture.state.delivery_tracker, "the hooks").await;
    }

    async fn post(&self, path: &str, body: serde_json::Value) -> (u16, serde_json::Value) {
        let answer = reqwest::Client::new()
            .post(format!(
                "{}/api/v1/repos/{}/{REPO}/{path}",
                self.fixture.base, self.owner
            ))
            .bearer_auth(&self.fixture.token)
            .json(&body)
            .send()
            .await
            .unwrap();
        (answer.status().as_u16(), answer.json().await.unwrap())
    }

    /// Commit to `branch`, and wait for what that starts. The new commit.
    async fn commit(&self, branch: &str, path: &str, content: &str) -> String {
        let repo = self
            .fixture
            .state
            .repo_root
            .join(format!("{}/{REPO}.git", self.owner));
        let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
        let there = git
            .run(&["rev-parse", &format!("{branch}:{path}")], Some(&repo))
            .unwrap();
        let mut body = serde_json::json!({ "branch": branch, "content": content, "message": path });
        if there.success() {
            body["sha"] = there.stdout_str().trim().into();
        }
        let (status, answer) = self.post(&format!("contents/{path}"), body).await;
        assert_eq!(status, 200, "{answer}");
        self.settle().await;
        answer["commit_sha"].as_str().unwrap().to_owned()
    }

    /// The event, ref and commit of each pipeline, the first one first.
    async fn pipelines(&self) -> Vec<(String, String, String)> {
        let of_repo = rg_db::ops::pipeline_ops::list_pipelines_by_repo_paginated(
            &self.fixture.db,
            self.fixture.repo_id,
            0,
            100,
        );
        let (mut pipelines, _) = of_repo.await.unwrap();
        pipelines.sort_by_key(|pipeline| pipeline.id);
        let each = pipelines.into_iter();
        each.map(|pipeline| {
            (
                pipeline.trigger_type,
                pipeline.ref_name,
                pipeline.commit_sha,
            )
        })
        .collect()
    }

    async fn pull_request(&self) -> rg_db::entities::pull_request::Model {
        rg_db::ops::pull_request_ops::find_by_id(&self.fixture.db, self.fixture.pr_id)
            .await
            .unwrap()
            .unwrap()
    }

    async fn queue(&self) -> serde_json::Value {
        let queue = self
            .fixture
            .read(&format!("{}/{REPO}/merge-queue", self.owner))
            .await;
        assert_eq!(queue.as_array().unwrap().len(), 1, "{queue}");
        queue[0].clone()
    }
}

fn ran(event: &str, on: &str, sha: &str) -> (String, String, String) {
    (event.to_owned(), on.to_owned(), sha.to_owned())
}

const HEAD: &str = "refs/pull/1/head";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_native_file_for_pull_requests_runs_for_each_head_and_for_no_push() {
    let yaml = "on: [pull_request]\ncheck:\n  script: [echo checked]\n";
    let native = Native::with("native-pulls", yaml).await;
    let opened = native.pull_request().await.head_sha.unwrap();
    let mut expected = vec![ran("pull_request", HEAD, &opened)];
    assert_eq!(native.pipelines().await, expected);

    let pushed = native.commit("feature", "more.txt", "more\n").await;
    expected.push(ran("pull_request", HEAD, &pushed));
    assert_eq!(native.pipelines().await, expected);

    // A branch that has no pull request.
    native.commit("main", "other.txt", "other\n").await;
    assert_eq!(native.pipelines().await, expected);

    // By hand: the form tells of it, and so does the refusal.
    let path = format!(
        "{}/{REPO}/pipelines/workflow-dispatch?ref=main",
        native.owner
    );
    let form = native.fixture.read(&path).await;
    assert_eq!(form["notes"][0]["path"], ".plombir-git-ci.yml", "{form}");
    let by_hand = serde_json::json!({ "ref": "feature" });
    let (status, answer) = native.post("pipelines", by_hand).await;
    assert_eq!(status, 400, "{answer}");
    for told in [&form["notes"][0]["reason"], &answer["error"]["message"]] {
        assert!(
            told.as_str().unwrap().contains("workflow_dispatch"),
            "{told}"
        );
    }
    assert_eq!(native.pipelines().await, expected);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_native_file_for_both_events_has_two_pipelines_at_a_commit() {
    let yaml = "on: [push, pull_request]\ncheck:\n  script: [echo checked]\n";
    let native = Native::with("native-both", yaml).await;
    let opened = native.pipelines().await;
    let pushed = native.commit("feature", "more.txt", "more\n").await;
    let mut at_it = native.pipelines().await.split_off(opened.len());
    at_it.sort();
    assert_eq!(
        at_it,
        [
            ran("pull_request", HEAD, &pushed),
            ran("push", "refs/heads/feature", &pushed),
        ]
    );
}

/// W27N-N1: with no job in the file the pull request had no pipeline, and nothing told
/// why. Now both events have a failed one that does.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_native_file_without_a_job_fails_the_pull_request_too() {
    use rg_db::ops::pipeline_ops;

    let yaml = "on: [push, pull_request]\ncheck:\n  script: [echo checked]\n";
    let native = Native::with("native-no-job", yaml).await;
    let empty = "on: [push, pull_request]\nstages: [test]\n";
    let head = native.commit("feature", ".plombir-git-ci.yml", empty).await;
    let (db, repo_id) = (&native.fixture.db, native.fixture.repo_id);
    let of_repo = pipeline_ops::list_pipelines_by_repo_paginated(db, repo_id, 0, 100).await;
    let (pipelines, _) = of_repo.unwrap();
    let mut told = Vec::new();
    for pipeline in pipelines.iter().filter(|run| run.commit_sha == head) {
        assert_eq!(pipeline.status, "failed", "{}", pipeline.trigger_type);
        let jobs = pipeline_ops::list_jobs_by_pipeline(db, pipeline.id).await;
        let logs = jobs.unwrap().into_iter().filter_map(|job| job.log);
        let log = logs.collect::<String>();
        assert!(log.contains("declares no jobs"), "{log}");
        told.push(pipeline.trigger_type.as_str());
    }
    told.sort_unstable();
    assert_eq!(told, ["pull_request", "push"]);
}

/// Without the key a pull request starts nothing, as ever.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_native_file_without_events_runs_for_a_push_alone() {
    let native = Native::with("native-unsaid", "check:\n  script: [echo checked]\n").await;
    assert_eq!(native.pipelines().await, []);
    let pushed = native.commit("feature", "more.txt", "more\n").await;
    let expected = [ran("push", "refs/heads/feature", &pushed)];
    assert_eq!(native.pipelines().await, expected);
}

/// What a fork brings is not even read before somebody approves it: the file of this
/// head could not be, and nobody hears of that.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_native_file_of_a_fork_is_read_once_its_head_is_approved() {
    use sea_orm::{ActiveModelTrait as _, Set};

    let yaml = "on: pull_request\ncheck:\n  script: [echo checked]\n";
    let native = Native::with("native-fork", yaml).await;
    let fork = crate::common::create_repo(&native.fixture.base, &native.fixture.token, "fork");
    let fork = fork.await;
    let mut pull_request: rg_db::entities::pull_request::ActiveModel =
        native.pull_request().await.into();
    pull_request.head_repo_id = Set(Some(fork));
    pull_request.update(&native.fixture.db).await.unwrap();
    let before = native.pipelines().await;

    let broken = "on: pull_requst\ncheck:\n  script: [echo checked]\n";
    let path = ".plombir-git-ci.yml";
    let head = native.commit("feature", path, broken).await;
    let mut pull_request: rg_db::entities::pull_request::ActiveModel =
        native.pull_request().await.into();
    pull_request.head_sha = Set(Some(head.clone()));
    let pull_request = pull_request.update(&native.fixture.db).await.unwrap();
    native
        .fixture
        .state
        .spawn_pull_request_ci(pull_request, None);
    native.settle().await;
    let of_pull_request = |pipelines: Vec<(String, String, String)>| {
        let each = pipelines.into_iter().skip(before.len());
        each.filter(|(event, ..)| event == "pull_request")
            .collect::<Vec<_>>()
    };
    assert_eq!(of_pull_request(native.pipelines().await), []);

    let approval = serde_json::json!({ "head_sha": head });
    let (status, answer) = native.post("pulls/1/ci-approval", approval).await;
    assert_eq!(status, 200, "{answer}");
    native.settle().await;
    assert_eq!(
        of_pull_request(native.pipelines().await),
        [ran("pull_request", HEAD, &head)]
    );
}

/// A registered runner gets the same names of the event as for a workflow.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_registered_runner_is_told_what_a_native_job_runs_for() {
    let yaml = "on: pull_request\ncheck:\n  if: github.event_name == 'pull_request'\n  \
                script: [echo checked]\n";
    let native = Native::with("native-runner", yaml).await;
    let runner = native.fixture.runner("one").await;
    let job = runner.poll(&native.fixture.base, "none").await;
    let job = job.expect("the job of the pull request");
    for (name, value) in [
        ("CI_EVENT", "pull_request"),
        ("CI_HEAD_REF", "feature"),
        ("CI_BASE_REF", "main"),
        ("CI_REF", HEAD),
    ] {
        assert_eq!(job["variables"][name], value, "{name}");
    }
}

/// The queue says that nothing checks its merge, unless a file names the event.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_merge_queue_tells_of_a_native_file_that_does_not_run_for_it() {
    let jobs = "check:\n  script: [echo checked]\n";
    for (owner, on, is_checked) in [
        ("queue-none", "on: pull_request\n", false),
        ("queue-named", "on: [pull_request, merge_group]\n", true),
        ("queue-unsaid", "", true),
    ] {
        let native = Native::with(owner, &format!("{on}{jobs}")).await;
        // What stays in the queue without a pipeline: nobody reports this check.
        if !is_checked {
            let rule = serde_json::json!({
                "branch_name": "main", "require_pr": true,
                "require_status_check": true, "required_status_checks": ["elsewhere"],
            });
            let (status, answer) = native.post("branches/protection", rule).await;
            assert!((200..300).contains(&status), "{answer}");
        }
        let url = format!(
            "{}/api/v1/repos/{owner}/{REPO}/pulls/1/merge-queue",
            native.fixture.base
        );
        let head = native.pull_request().await.head_sha;
        let queued = reqwest::Client::new()
            .put(&url)
            .bearer_auth(&native.fixture.token)
            .json(&serde_json::json!({ "strategy": "merge", "head_sha": head }))
            .send()
            .await
            .unwrap();
        assert_eq!(queued.status(), 200, "{}", queued.text().await.unwrap());
        native.settle().await;

        let entry = native.queue().await;
        let pipelines = native.pipelines().await;
        let of_group = pipelines
            .iter()
            .filter(|(event, ..)| event == "merge_group");
        assert_eq!(of_group.count(), usize::from(is_checked), "{owner}");
        if is_checked {
            assert!(entry.get("no_pipeline").is_none(), "{entry}");
        } else {
            let why = entry["no_pipeline"].as_str().unwrap();
            assert!(why.contains("merge_group"), "{why}");
            assert!(why.contains(".plombir-git-ci.yml"), "{why}");
        }
    }
}
