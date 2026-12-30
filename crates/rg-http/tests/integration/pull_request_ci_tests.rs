//! A pull request is a CI event, and until card_074d93bfe327 nobody emitted it.
//!
//! `Workflow::matches_event` has handled `pull_request` since it was written,
//! with unit tests covering the branch. What it never had was a caller: every
//! producer in the tree named its event `push`, `merge_group`, `manual` or
//! `retry`, so a repository whose CI is one `.gitea/workflows/pr.yml` with
//! `on: pull_request` got a green test suite and no pipeline — not when a PR was
//! opened, not when its head branch moved.
//!
//! These tests hold both halves of the fix: the event is now produced, and it is
//! produced *only* where a workflow actually asked for it. The second half is
//! not a detail — the gate is what keeps every repository driving CI from the
//! native `.plombir-git-ci.yml` from getting a duplicate of its push pipeline on
//! every PR open and every PR sync, forever.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sea_orm::ConnectionTrait;
use tokio::sync::Notify;

use crate::common::{
    build_test_app_state, create_repo, register_full, setup_test_db, wait_for_listener,
};

/// What the trigger asked CI to run. `base_branch` is in here because it is the
/// value an `on: pull_request` `branches:` filter is matched against — a
/// pipeline triggered without it is judged against the repository's default
/// branch instead of the branch the PR targets.
type TriggeredPipeline = (String, String, String, Option<i64>, Option<String>);

/// A CI engine that records what it was asked to run.
///
/// `workflow_for_event` is the answer of the gate the producer consults, and it
/// is settable per test: `true` stands for a repository with a matching
/// `on: pull_request` workflow, `false` for one whose only CI is a native
/// `.plombir-git-ci.yml` — which `has_ci_config` reports as "CI present" either
/// way.
struct RecordingCiEngine {
    triggered: Mutex<Vec<TriggeredPipeline>>,
    /// `(pipeline_id, job_id)` of every row this engine actually wrote.
    ///
    /// The rows are real because half of what this file asserts is what happens
    /// to a pipeline *after* it exists — a stub returning a made-up id can be
    /// asked whether a pipeline was requested, but not whether the one that was
    /// left running ever got cancelled.
    created: Mutex<Vec<(i64, i64)>>,
    workflow_for_event: bool,
    refuse_next_pull_request: AtomicBool,
    delay_next: AtomicBool,
    entered_delay: Notify,
    release_delay: Notify,
    graph_created: Notify,
}

impl RecordingCiEngine {
    fn new(workflow_for_event: bool) -> Self {
        Self {
            triggered: Mutex::new(Vec::new()),
            created: Mutex::new(Vec::new()),
            workflow_for_event,
            refuse_next_pull_request: AtomicBool::new(false),
            delay_next: AtomicBool::new(false),
            entered_delay: Notify::new(),
            release_delay: Notify::new(),
            graph_created: Notify::new(),
        }
    }
}

impl rg_core::ci::CiTrigger for RecordingCiEngine {
    fn has_ci_config(&self, _repo_path: &Path, _commit_sha: &str) -> bool {
        true
    }

    fn has_workflow_for_event(&self, _query: rg_core::ci::WorkflowEventQuery<'_>) -> bool {
        self.workflow_for_event
    }

    fn trigger_pipeline<'a>(
        &'a self,
        params: rg_core::ci::TriggerPipelineParams<'a>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<i64>> + Send + 'a>> {
        let entry = (
            params.commit_sha.to_string(),
            params.ref_name.to_string(),
            params.trigger_type.to_string(),
            params.triggered_by,
            params.base_branch.map(str::to_string),
        );
        Box::pin(async move {
            if self.delay_next.swap(false, Ordering::SeqCst) {
                self.entered_delay.notify_one();
                self.release_delay.notified().await;
            }
            if params.trigger_type == "pull_request"
                && self.refuse_next_pull_request.swap(false, Ordering::SeqCst)
            {
                return Err(rg_core::error::invalid_request(
                    "unsupported key `types` in .gitea/workflows/pr.yml",
                ));
            }
            let pipeline = rg_db::ops::pipeline_ops::create_pipeline(
                params.db,
                params.repo_id,
                params.commit_sha,
                params.ref_name,
                params.trigger_type,
                params.triggered_by,
            )
            .await?;
            let stage =
                rg_db::ops::pipeline_ops::create_stage(params.db, pipeline.id, "test", 0).await?;
            let job = rg_db::ops::pipeline_ops::create_job(
                params.db, stage.id, "test", "true", None, None, None, None, None, None, false,
                None, None, None,
            )
            .await?;
            self.triggered.lock().unwrap().push(entry);
            self.created.lock().unwrap().push((pipeline.id, job.id));
            self.graph_created.notify_waiters();
            Ok(pipeline.id)
        })
    }

    fn resume_pipeline<'a>(
        &'a self,
        _params: rg_core::ci::ResumePipelineParams<'a>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
    }
}

/// Drain the detached hook tasks the way `rg_http::run` drains them on shutdown,
/// so the assertions are deterministic instead of sleep-and-hope.
pub(crate) async fn drain_delivery_tracker(
    tracker: &rg_core::task_tracker::TaskTracker,
    what: &str,
) {
    tracker.close();
    tokio::time::timeout(Duration::from_secs(120), tracker.wait())
        .await
        .unwrap_or_else(|_| panic!("{what} drained within timeout"));
    tracker.reopen();
}

/// A repository with a seeded commit on `main` and a `feature` branch pointing
/// at it, plus the running server. Returns the pieces the tests assert on.
struct Fixture {
    base: String,
    jwt: String,
    user_id: i64,
    repo_id: i64,
    head_sha: String,
    ci_engine: Arc<RecordingCiEngine>,
    delivery_tracker: rg_core::task_tracker::TaskTracker,
    db: rg_db::DatabaseConnection,
    /// Kept so a test can drive `trigger_pull_request_ci` directly — the fork
    /// gate below has a "nothing happens" outcome, and the only honest way to
    /// assert it is to call the producer and read its `Ok(None)`.
    repo_root: std::path::PathBuf,
    server: tokio::task::JoinHandle<()>,
}

async fn fixture(owner: &str, repo_name: &str, workflow_for_event: bool) -> Fixture {
    let (db, dir) = setup_test_db().await;
    let repo_root = dir.path().join("repos");
    std::fs::create_dir_all(&repo_root).unwrap();

    let ci_engine = Arc::new(RecordingCiEngine::new(workflow_for_event));
    let mut state = build_test_app_state(db.clone(), repo_root.clone());
    state.ci_engine = ci_engine.clone();
    let delivery_tracker = state.delivery_tracker.clone();

    let app = rg_http::create_router_for_test(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let server = tokio::spawn(async move {
        let _dir = dir;
        axum::serve(listener, app).await.unwrap();
    });
    wait_for_listener(&addr).await;
    let base = format!("http://{addr}");

    let (jwt, user_id) = register_full(&base, owner, &format!("{owner}@example.com")).await;
    let repo_id = create_repo(&base, &jwt, repo_name).await;

    // Seed a commit on the default branch through the web editor, then point a
    // second branch at it: `create_pr` reads the head branch's SHA out of git,
    // and a PR whose head and base are the same branch is rejected.
    let client = reqwest::Client::new();
    let seeded = client
        .post(format!(
            "{base}/api/v1/repos/{owner}/{repo_name}/contents/notes.md"
        ))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({
            "content": "the first line\n",
            "message": "add notes",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(seeded.status(), 200, "seed write must succeed");
    let seeded: serde_json::Value = seeded.json().await.unwrap();
    let head_sha = seeded["commit_sha"].as_str().unwrap().to_string();

    let repo_path = repo_root.join(format!("{owner}/{repo_name}.git"));
    let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
    assert!(git
        .run(
            &["update-ref", "refs/heads/feature", &head_sha],
            Some(&repo_path)
        )
        .unwrap()
        .success());

    // The seed write's own post-push hooks are detached; drain and clear them so
    // only the action under test is in the recorder.
    drain_delivery_tracker(&delivery_tracker, "the seed write's hooks").await;
    ci_engine.triggered.lock().unwrap().clear();
    ci_engine.created.lock().unwrap().clear();

    Fixture {
        base,
        jwt,
        user_id,
        repo_id,
        head_sha,
        ci_engine,
        delivery_tracker,
        db,
        repo_root,
        server,
    }
}

async fn open_pr(fixture: &Fixture, owner: &str, repo_name: &str) -> serde_json::Value {
    let created = reqwest::Client::new()
        .post(format!(
            "{}/api/v1/repos/{owner}/{repo_name}/pulls",
            fixture.base
        ))
        .bearer_auth(&fixture.jwt)
        .json(&serde_json::json!({
            "title": "review me",
            "head": "feature",
            "base": "main",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 201, "opening the PR must succeed");
    created.json().await.unwrap()
}

async fn reject_pr_event(fixture: &Fixture, event_type: &str) {
    fixture
        .db
        .execute_unprepared(&format!(
            "CREATE TRIGGER pr_event_outage BEFORE INSERT ON pr_events \
             WHEN new.event_type = '{event_type}' \
             BEGIN SELECT RAISE(ABORT, 'timeline storage is unavailable'); END;"
        ))
        .await
        .expect("install the timeline-event write fault");
}

/// The card's acceptance: a repository whose only CI is an `on: pull_request`
/// workflow gets a pipeline when a PR is opened — under that exact event name,
/// which is what `Workflow::matches_event` selects workflows by.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn opening_a_pull_request_triggers_the_pull_request_pipeline() {
    let fixture = fixture("prci", "pr-ci-repo", true).await;
    open_pr(&fixture, "prci", "pr-ci-repo").await;
    drain_delivery_tracker(&fixture.delivery_tracker, "the PR's CI trigger").await;

    let triggered = fixture.ci_engine.triggered.lock().unwrap().clone();
    assert_eq!(
        triggered,
        vec![(
            fixture.head_sha.clone(),
            "refs/pull/1/head".to_string(),
            "pull_request".to_string(),
            Some(fixture.user_id),
            Some("main".to_string()),
        )],
        "opening a PR must trigger exactly one pipeline, under the `pull_request` \
         event, on the PR's head commit, carrying the base branch its \
         `branches:` filter is matched against"
    );

    fixture.server.abort();
}

/// card_19696fe3d6f6: the PR row is committed before its opening timeline row.
/// Losing that secondary write must not answer 5xx or prevent the HTTP layer
/// from starting the `pull_request` automation promised by a successful open.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_broken_opened_timeline_write_still_creates_the_pr_and_its_pipeline() {
    let fixture = fixture("propenfault", "pr-open-fault-repo", true).await;
    reject_pr_event(&fixture, "pull_request_opened").await;

    let pr = open_pr(&fixture, "propenfault", "pr-open-fault-repo").await;
    drain_delivery_tracker(&fixture.delivery_tracker, "the PR's CI trigger").await;

    let pr_id = pr["id"].as_i64().expect("created PR carries its id");
    let persisted = rg_db::ops::pull_request_ops::find_by_id(&fixture.db, pr_id)
        .await
        .expect("reload the created pull request")
        .expect("the pull request row committed before its timeline write failed");
    assert_eq!(persisted.state, "open");
    assert_eq!(
        fixture.ci_engine.created.lock().unwrap().len(),
        1,
        "the successful response must still launch the pull_request pipeline"
    );

    let events = rg_db::ops::pr_event_ops::list_by_pr(&fixture.db, pr_id)
        .await
        .expect("read the degraded timeline");
    assert!(
        !events
            .iter()
            .any(|event| event.event_type == "pull_request_opened"),
        "the injected event write must really fail; otherwise this test is vacuous"
    );

    fixture.server.abort();
}

/// A head-branch push commits before its detached PR synchronisation reads the
/// workflow. The write and PR update must stay successful, while the repository
/// gets a terminal pull-request run carrying the safe path/key refusal.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn synchronising_a_pr_with_a_refused_ci_config_records_a_failed_pipeline() {
    let fixture = fixture("prbadci", "pr-bad-ci", true).await;
    let pr = open_pr(&fixture, "prbadci", "pr-bad-ci").await;
    drain_delivery_tracker(&fixture.delivery_tracker, "the PR's initial CI trigger").await;
    fixture
        .ci_engine
        .refuse_next_pull_request
        .store(true, Ordering::SeqCst);

    let written = reqwest::Client::new()
        .post(format!(
            "{}/api/v1/repos/prbadci/pr-bad-ci/contents/refusal.md",
            fixture.base
        ))
        .bearer_auth(&fixture.jwt)
        .json(&serde_json::json!({
            "content": "still committed\n",
            "message": "exercise refused PR CI",
            "branch": "feature",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(written.status(), 200, "the head-branch write must succeed");
    let written: serde_json::Value = written.json().await.unwrap();
    let new_sha = written["commit_sha"].as_str().unwrap().to_string();
    drain_delivery_tracker(&fixture.delivery_tracker, "the refused PR sync CI trigger").await;

    let (pipelines, _) = rg_db::ops::pipeline_ops::list_pipelines_by_repo_paginated(
        &fixture.db,
        fixture.repo_id,
        0,
        100,
    )
    .await
    .expect("list repository pipelines");
    let refused: Vec<_> = pipelines
        .into_iter()
        .filter(|pipeline| {
            pipeline.trigger_type == "pull_request" && pipeline.commit_sha == new_sha
        })
        .collect();
    assert_eq!(
        refused.len(),
        1,
        "one PR operation owes one visible refusal"
    );
    assert_eq!(refused[0].status, "failed");
    assert_eq!(refused[0].commit_sha, new_sha);
    let jobs = rg_db::ops::pipeline_ops::list_jobs_by_pipeline(&fixture.db, refused[0].id)
        .await
        .expect("list diagnostic jobs");
    let log = jobs[0].log.as_deref().expect("diagnostic log");
    assert!(log.contains(".gitea/workflows/pr.yml"), "{log}");
    assert!(log.contains("types"), "{log}");
    {
        let triggered = fixture.ci_engine.triggered.lock().unwrap();
        assert!(
            !triggered
                .iter()
                .any(|(sha, _, trigger, _, _)| { sha == &new_sha && trigger == "pull_request" }),
            "a refused PR config must not also create runnable PR work: {triggered:?}"
        );
    }

    let refreshed =
        rg_db::ops::pull_request_ops::find_by_id(&fixture.db, pr["id"].as_i64().unwrap())
            .await
            .expect("reload PR")
            .expect("PR still exists");
    assert_eq!(
        refreshed.head_sha.as_deref(),
        Some(new_sha.as_str()),
        "the PR sync must remain committed despite its CI refusal"
    );

    fixture.server.abort();
}

/// The other half of the fix. `has_ci_config` is true for every repository with
/// a native `.plombir-git-ci.yml`, so gating on it would give all of them a
/// second, identical pipeline on every PR open. The producer asks the
/// event-aware gate instead.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_repository_without_a_pull_request_workflow_gets_no_pipeline() {
    let fixture = fixture("nopr", "no-pr-workflow", false).await;
    open_pr(&fixture, "nopr", "no-pr-workflow").await;
    drain_delivery_tracker(&fixture.delivery_tracker, "the PR's CI trigger").await;

    assert!(
        fixture.ci_engine.triggered.lock().unwrap().is_empty(),
        "a repository with no workflow for this event must get no pipeline: {:?}",
        fixture.ci_engine.triggered.lock().unwrap()
    );

    fixture.server.abort();
}

/// Pushing the head branch synchronises the PR, and a synchronised PR owes a
/// pipeline of its own — the `pull_request` half of the pair a forge emits for
/// a branch that has an open PR on it. The `push` pipeline for the same commit
/// is the other half, and the two must not share a ref: they would land in one
/// concurrency group and `cancel_in_progress` would have them cancel each other.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pushing_the_head_branch_re_runs_the_pull_request_pipeline() {
    let fixture = fixture("prsync", "pr-sync-repo", true).await;
    let pr = open_pr(&fixture, "prsync", "pr-sync-repo").await;
    let pr_number = pr["number"].as_i64().expect("PR carries a number");
    drain_delivery_tracker(&fixture.delivery_tracker, "the PR's CI trigger").await;
    fixture.ci_engine.triggered.lock().unwrap().clear();

    // Move the head branch the way a push does — through the web editor, which
    // runs the same post-push hooks (card_13202be354ac).
    let written = reqwest::Client::new()
        .post(format!(
            "{}/api/v1/repos/prsync/pr-sync-repo/contents/review.md",
            fixture.base
        ))
        .bearer_auth(&fixture.jwt)
        .json(&serde_json::json!({
            "content": "addressed\n",
            "message": "address the review",
            "branch": "feature",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(written.status(), 200, "the head-branch write must succeed");
    let written: serde_json::Value = written.json().await.unwrap();
    let new_sha = written["commit_sha"].as_str().unwrap().to_string();
    assert_ne!(new_sha, fixture.head_sha, "the branch must have moved");

    drain_delivery_tracker(&fixture.delivery_tracker, "the head-branch push hooks").await;

    let triggered = fixture.ci_engine.triggered.lock().unwrap().clone();
    assert!(
        triggered.contains(&(
            new_sha.clone(),
            format!("refs/pull/{pr_number}/head"),
            "pull_request".to_string(),
            Some(fixture.user_id),
            Some("main".to_string()),
        )),
        "the synchronised PR must get a pull_request pipeline on the new head: {triggered:?}"
    );
    assert!(
        triggered.contains(&(
            new_sha.clone(),
            "refs/heads/feature".to_string(),
            "push".to_string(),
            Some(fixture.user_id),
            None,
        )),
        "the push pipeline must still be there, on its own ref: {triggered:?}"
    );

    let refreshed =
        rg_db::ops::pull_request_ops::find_by_id(&fixture.db, pr["id"].as_i64().unwrap())
            .await
            .expect("reload PR")
            .expect("PR still exists");
    assert_eq!(
        refreshed.head_sha.as_deref(),
        Some(new_sha.as_str()),
        "the PR must point at the commit its pipeline was triggered for"
    );

    fixture.server.abort();
}

// ── Closing the PR ends the run it started (card_f68eac170fa5) ───────────

impl Fixture {
    /// The single `pull_request` pipeline this fixture's PR produced.
    fn pull_request_pipeline(&self) -> (i64, i64) {
        let created = self.ci_engine.created.lock().unwrap();
        assert_eq!(
            created.len(),
            1,
            "these tests read one pull_request pipeline; got {created:?}"
        );
        created[0]
    }

    async fn pipeline_status(&self, pipeline_id: i64) -> String {
        rg_db::ops::pipeline_ops::get_pipeline(&self.db, pipeline_id)
            .await
            .expect("read the pipeline")
            .expect("the pipeline row must still be there")
            .status
    }

    async fn job_status(&self, job_id: i64) -> String {
        use sea_orm::EntityTrait;
        rg_db::entities::pipeline_job::Entity::find_by_id(job_id)
            .one(&self.db)
            .await
            .expect("read the job")
            .expect("the job row must still be there")
            .status
    }

    async fn set_pr_state(&self, owner: &str, repo_name: &str, state: &str) {
        let patched = reqwest::Client::new()
            .patch(format!(
                "{}/api/v1/repos/{owner}/{repo_name}/pulls/1",
                self.base
            ))
            .bearer_auth(&self.jwt)
            .json(&serde_json::json!({ "state": state }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            patched.status(),
            200,
            "setting the PR state to {state} must succeed: {}",
            patched.text().await.unwrap()
        );
    }
}

/// card_f68eac170fa5: a closed PR's pipeline used to keep going. Real runners
/// pick its jobs up and spend real minutes proving a branch nobody will merge —
/// and because `refs/pull/{n}/head` is stable for the PR's whole life, a
/// repository declaring `concurrency:` without `cancel_in_progress` then has
/// every later trigger on that ref refused for a run that answers a dead
/// question.
///
/// The job half of the assertion is the sharper one: `cancel_pipeline_chain`
/// is what makes the acknowledgement a claim about the whole graph, and a
/// cancel that stopped at the pipeline row would still leave the work for a
/// runner to pick up.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn closing_a_pull_request_cancels_the_pipeline_it_left_running() {
    let fixture = fixture("prclose", "pr-close-repo", true).await;
    open_pr(&fixture, "prclose", "pr-close-repo").await;
    drain_delivery_tracker(&fixture.delivery_tracker, "the PR's CI trigger").await;

    let (pipeline_id, job_id) = fixture.pull_request_pipeline();
    assert_eq!(
        fixture.pipeline_status(pipeline_id).await,
        "pending",
        "the fixture must leave a live pipeline for the close to act on"
    );

    fixture
        .set_pr_state("prclose", "pr-close-repo", "closed")
        .await;

    assert_eq!(
        fixture.pipeline_status(pipeline_id).await,
        "canceled",
        "the pull_request pipeline outlived the PR it was asked about"
    );
    assert_eq!(
        fixture.job_status(job_id).await,
        "canceled",
        "the pipeline was marked canceled but its job stayed schedulable"
    );

    fixture.server.abort();
}

async fn assert_broken_update_event_still_closes_and_cancels(
    owner: &str,
    repo_name: &str,
    event_type: &str,
    also_convert_to_draft: bool,
) {
    let fixture = fixture(owner, repo_name, true).await;
    let pr = open_pr(&fixture, owner, repo_name).await;
    drain_delivery_tracker(&fixture.delivery_tracker, "the PR's CI trigger").await;
    let pr_id = pr["id"].as_i64().expect("opened PR carries its id");
    let (pipeline_id, job_id) = fixture.pull_request_pipeline();
    reject_pr_event(&fixture, event_type).await;

    let patched = reqwest::Client::new()
        .patch(format!(
            "{}/api/v1/repos/{owner}/{repo_name}/pulls/1",
            fixture.base
        ))
        .bearer_auth(&fixture.jwt)
        .json(&serde_json::json!({
            "state": "closed",
            "draft": also_convert_to_draft,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        patched.status(),
        200,
        "a missing {event_type} timeline row cannot turn a committed close into a failure: {}",
        patched.text().await.unwrap()
    );

    let persisted = rg_db::ops::pull_request_ops::find_by_id(&fixture.db, pr_id)
        .await
        .expect("reload the updated pull request")
        .expect("the pull request still exists");
    assert_eq!(persisted.state, "closed");
    assert_eq!(persisted.is_draft, also_convert_to_draft);
    assert_eq!(
        fixture.pipeline_status(pipeline_id).await,
        "canceled",
        "the timeline outage must not skip cancellation after the committed close"
    );
    assert_eq!(
        fixture.job_status(job_id).await,
        "canceled",
        "the pipeline cancellation must still reach its schedulable job"
    );

    let events = rg_db::ops::pr_event_ops::list_by_pr(&fixture.db, pr_id)
        .await
        .expect("read the degraded timeline");
    assert!(
        !events.iter().any(|event| event.event_type == event_type),
        "the injected {event_type} write must really fail; otherwise this test is vacuous"
    );
    if event_type == "pull_request_converted_to_draft" {
        assert!(
            events
                .iter()
                .any(|event| event.event_type == "pull_request_closed"),
            "a failed draft event must not stop the later state event"
        );
    }

    fixture.server.abort();
}

/// The first event emitted by a combined draft+close update is already after
/// both fields were persisted. Its failure must not suppress the later close
/// event or the pipeline cancellation.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_broken_draft_timeline_write_still_finishes_the_close() {
    assert_broken_update_event_still_closes_and_cancels(
        "prdraftfault",
        "pr-draft-fault-repo",
        "pull_request_converted_to_draft",
        true,
    )
    .await;
}

/// The state transition has likewise committed before its timeline write. A
/// degraded timeline must not keep the old pull_request pipeline runnable.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_broken_closed_timeline_write_still_cancels_the_pipeline() {
    assert_broken_update_event_still_closes_and_cancels(
        "prclosefault",
        "pr-close-fault-repo",
        "pull_request_closed",
        false,
    )
    .await;
}

/// The other side of the same switch: cancellation must not rewrite a verdict
/// that already exists, and a PR with nothing running must close as it always
/// did. Both are the failure modes a blanket "cancel on close" would introduce.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn closing_a_pull_request_leaves_a_finished_pipeline_alone() {
    let fixture = fixture("prdone", "pr-done-repo", true).await;
    open_pr(&fixture, "prdone", "pr-done-repo").await;
    drain_delivery_tracker(&fixture.delivery_tracker, "the PR's CI trigger").await;

    let (pipeline_id, _) = fixture.pull_request_pipeline();
    rg_db::ops::pipeline_ops::update_pipeline_status(
        &fixture.db,
        pipeline_id,
        "success",
        None,
        Some(chrono::Utc::now().naive_utc()),
    )
    .await
    .expect("finish the pipeline");

    fixture
        .set_pr_state("prdone", "pr-done-repo", "closed")
        .await;

    assert_eq!(
        fixture.pipeline_status(pipeline_id).await,
        "success",
        "closing the PR rewrote a verdict its pipeline had already reached"
    );

    fixture.server.abort();
}

/// A repository with no `on: pull_request` workflow has no run to end, and the
/// close path must not have grown a way to fail on that.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn closing_a_pull_request_with_no_pipeline_still_closes() {
    let fixture = fixture("prbare", "pr-bare-repo", false).await;
    open_pr(&fixture, "prbare", "pr-bare-repo").await;
    drain_delivery_tracker(&fixture.delivery_tracker, "the PR's CI trigger").await;
    assert!(
        fixture.ci_engine.created.lock().unwrap().is_empty(),
        "this fixture must produce no pull_request pipeline"
    );

    fixture
        .set_pr_state("prbare", "pr-bare-repo", "closed")
        .await;

    fixture.server.abort();
}

/// card_4b114745571b: force the detached PR-open producer to publish only after
/// the close path has completed its (necessarily empty) cancellation query.
/// The producer-side recheck must cancel the graph it just created, while a
/// later reopen must still get a fresh live run.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_delayed_pr_open_cannot_publish_ci_after_the_pr_was_closed() {
    let fixture = fixture("prlate", "pr-late-repo", true).await;
    fixture.ci_engine.delay_next.store(true, Ordering::SeqCst);
    let entered_delay = fixture.ci_engine.entered_delay.notified();

    open_pr(&fixture, "prlate", "pr-late-repo").await;
    tokio::time::timeout(Duration::from_secs(10), entered_delay)
        .await
        .expect("the PR-open producer reached the pipeline barrier");

    fixture
        .set_pr_state("prlate", "pr-late-repo", "closed")
        .await;
    assert!(
        rg_db::ops::pipeline_ops::find_active_pipelines_by_ref(&fixture.db, 1, "refs/pull/1/head",)
            .await
            .expect("query before the delayed producer resumes")
            .is_empty(),
        "the close-side cancellation pass must finish before the delayed graph exists"
    );

    fixture.ci_engine.release_delay.notify_one();
    drain_delivery_tracker(
        &fixture.delivery_tracker,
        "the delayed PR-open producer after close",
    )
    .await;

    let (stale_pipeline_id, stale_job_id) = fixture.pull_request_pipeline();
    assert_eq!(
        fixture.pipeline_status(stale_pipeline_id).await,
        "canceled",
        "the delayed producer published active CI after the PR was closed"
    );
    assert_eq!(
        fixture.job_status(stale_job_id).await,
        "canceled",
        "producer compensation stopped at the pipeline row"
    );

    let fresh_graph_created = fixture.ci_engine.graph_created.notified();
    fixture.set_pr_state("prlate", "pr-late-repo", "open").await;
    tokio::time::timeout(Duration::from_secs(10), fresh_graph_created)
        .await
        .expect("reopening the PR created current CI");
    drain_delivery_tracker(&fixture.delivery_tracker, "the reopened PR's CI trigger").await;

    let created = fixture.ci_engine.created.lock().unwrap().clone();
    assert_eq!(
        created.len(),
        2,
        "reopen must create exactly one fresh graph"
    );
    assert_eq!(
        fixture.pipeline_status(created[1].0).await,
        "pending",
        "producer compensation suppressed the reopened PR's current run"
    );
    assert_eq!(
        fixture.pipeline_status(stale_pipeline_id).await,
        "canceled",
        "reopening the PR resurrected its stale graph"
    );

    fixture.server.abort();
}

/// The second producer reaches the same shared protocol through post-push head
/// synchronisation. While its old head is blocked, close the PR, advance the
/// branch, and reopen it so a current run is published first. Releasing
/// the stale producer must cancel only its own id, not that newer graph on the
/// same stable PR ref.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_delayed_pr_sync_cancels_only_its_stale_head_pipeline() {
    let fixture = fixture("prstale", "pr-stale-repo", true).await;
    open_pr(&fixture, "prstale", "pr-stale-repo").await;
    drain_delivery_tracker(&fixture.delivery_tracker, "the initial PR's CI trigger").await;

    fixture.ci_engine.delay_next.store(true, Ordering::SeqCst);
    let entered_delay = fixture.ci_engine.entered_delay.notified();
    let written = reqwest::Client::new()
        .post(format!(
            "{}/api/v1/repos/prstale/pr-stale-repo/contents/review.md",
            fixture.base
        ))
        .bearer_auth(&fixture.jwt)
        .json(&serde_json::json!({
            "content": "old delayed head\n",
            "message": "move the delayed head",
            "branch": "feature",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(written.status(), 200, "the head-branch write must succeed");
    let written: serde_json::Value = written.json().await.unwrap();
    let delayed_head = written["commit_sha"].as_str().unwrap().to_string();
    tokio::time::timeout(Duration::from_secs(10), entered_delay)
        .await
        .expect("the post-push PR producer reached the pipeline barrier");
    assert_eq!(
        fixture.pr().await.head_sha.as_deref(),
        Some(delayed_head.as_str()),
        "post-push must synchronise the snapshot before triggering its CI"
    );

    fixture
        .set_pr_state("prstale", "pr-stale-repo", "closed")
        .await;
    // The branch goes on, without hooks that would start CI of their own.
    let bare = fixture.repo_root.join("prstale/pr-stale-repo.git");
    let git = |args: &[&str]| {
        let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
        let output = git.run(args, Some(&bare)).unwrap();
        assert!(output.success(), "{args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    };
    let tree = format!("{delayed_head}^{{tree}}");
    let current_head = git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@example.com",
        "commit-tree",
        &tree,
        "-p",
        &delayed_head,
        "-m",
        "go on",
    ]);
    git(&["update-ref", "refs/heads/feature", &current_head]);

    let current_graph_created = fixture.ci_engine.graph_created.notified();
    fixture
        .set_pr_state("prstale", "pr-stale-repo", "open")
        .await;
    tokio::time::timeout(Duration::from_secs(10), current_graph_created)
        .await
        .expect("the reopened current head created CI");
    let current_pipeline_id = fixture.ci_engine.created.lock().unwrap()[1].0;

    fixture.ci_engine.release_delay.notify_one();
    drain_delivery_tracker(
        &fixture.delivery_tracker,
        "the delayed post-push producer after a newer reopen",
    )
    .await;

    let created = fixture.ci_engine.created.lock().unwrap().clone();
    assert_eq!(
        created.len(),
        4,
        "expected initial PR, reopened PR, delayed PR, and ordinary push graphs"
    );
    let stale_pipeline_id = created[2].0;
    assert_eq!(
        fixture.pipeline_status(stale_pipeline_id).await,
        "canceled",
        "the post-push producer kept CI for a head the PR no longer names"
    );
    assert_eq!(
        fixture.pipeline_status(current_pipeline_id).await,
        "pending",
        "stale-snapshot compensation canceled the newer current-head run"
    );
    assert!(
        fixture
            .ci_engine
            .triggered
            .lock()
            .unwrap()
            .iter()
            .any(|triggered| {
                triggered.0 == current_head
                    && triggered.1 == "refs/pull/1/head"
                    && triggered.2 == "pull_request"
            }),
        "the reopened current head never reached the pull_request producer"
    );

    fixture.server.abort();
}

// ── A fork PR's CI waits for a maintainer (card_94834ecee708) ────────────

impl Fixture {
    /// Turn this fixture's PR into a fork PR by pointing its head at another
    /// repository, the way `create_pr` does for a real fork.
    ///
    /// A real fork would need a second checkout and a cross-repository push;
    /// what the gate reads is `head_repo_id`, and the same shortcut is what
    /// `pr_permission_tests` uses for the fork half of its own assertions.
    async fn make_fork_pr(&self, head_repo_id: i64) -> rg_db::entities::pull_request::Model {
        use sea_orm::Set;
        let pr = self.pr().await;
        let mut active: rg_db::entities::pull_request::ActiveModel = pr.into();
        active.head_repo_id = Set(Some(head_repo_id));
        rg_db::ops::pull_request_ops::update(&self.db, active)
            .await
            .expect("point the PR head at the fork")
    }

    async fn pr(&self) -> rg_db::entities::pull_request::Model {
        rg_db::ops::pull_request_ops::find_by_id(&self.db, 1)
            .await
            .expect("read the PR")
            .expect("the fixture's PR must exist")
    }

    /// Ask the producer directly. The unapproved outcome is "no pipeline", and
    /// an HTTP-level assertion cannot tell that apart from "the request did
    /// something else"; `Ok(None)` from the producer can.
    async fn trigger_pr_ci(&self, pr: &rg_db::entities::pull_request::Model) -> Option<i64> {
        let ci = rg_core::pull_request::PipelineCi {
            trigger: self.ci_engine.as_ref(),
            write_pool: None,
            notifier: None,
            docker_enabled: false,
            external_runners: false,
            allow_host_runner: false,
            jwt_secret: None,
            encryption_key: None,
            external_url: None,
            storage_limits: Default::default(),
        };
        rg_core::pull_request::trigger_pull_request_ci_for_action(
            &self.db,
            &self.repo_root,
            pr,
            None,
            None,
            &ci,
            None,
        )
        .await
        .expect("the producer must not fail, it either runs or holds")
    }
}

/// card_94834ecee708. A pipeline is created under the *base* repository's id and
/// every job it produces is handed that repository's CI secrets, so an
/// unreviewed fork head must not start one on its own. The answer used to be
/// that a fork PR got no CI at all, ever — the one contribution shape that most
/// needs a check was the only one without one.
///
/// All four states in one test, because the defect this guards against is any
/// two of them collapsing: held before approval, released by it, held again once
/// the head moves past what was approved, and not grantable by the person whose
/// code it is.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fork_pr_runs_ci_only_for_a_head_a_maintainer_approved() {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, Set};

    let fixture = fixture("forkci", "fork-ci-repo", true).await;
    open_pr(&fixture, "forkci", "fork-ci-repo").await;
    drain_delivery_tracker(&fixture.delivery_tracker, "the PR's CI trigger").await;

    // A second account with a repository of its own — the "fork" the head lives
    // in, and the account that must not be able to approve its own code.
    let client = reqwest::Client::new();
    let (contributor, _) = register_full(&fixture.base, "forker", "forker@example.com").await;
    let fork_repo_id = create_repo(&fixture.base, &contributor, "fork-of-it").await;
    let pr = fixture.make_fork_pr(fork_repo_id).await;

    fixture.ci_engine.triggered.lock().unwrap().clear();
    fixture.ci_engine.created.lock().unwrap().clear();

    assert_eq!(
        fixture.trigger_pr_ci(&pr).await,
        None,
        "an unapproved fork head must not start a pipeline carrying this repository's CI secrets"
    );
    assert!(
        fixture.ci_engine.triggered.lock().unwrap().is_empty(),
        "the CI engine was asked to run something for an unapproved fork head"
    );

    // The contributor holds no write access to the base repository, so the
    // permission is not theirs to grant — which is the entire safety of the gate.
    let approval_url = format!(
        "{}/api/v1/repos/forkci/fork-ci-repo/pulls/1/ci-approval",
        fixture.base
    );
    let self_approved = client
        .post(&approval_url)
        .bearer_auth(&contributor)
        .send()
        .await
        .unwrap();
    assert_eq!(
        self_approved.status(),
        403,
        "the PR's own author approved their unreviewed head: {}",
        self_approved.text().await.unwrap()
    );
    assert_eq!(
        fixture.trigger_pr_ci(&pr).await,
        None,
        "a refused approval must leave the fork head held"
    );

    // A bot has real write access to the base repository, but its own verdict
    // is not the human review that permits fork code to see base CI secrets.
    let bot = client
        .post(format!("{}/api/v1/users/bots", fixture.base))
        .bearer_auth(&fixture.jwt)
        .json(&serde_json::json!({ "username": "fork-ci-bot" }))
        .send()
        .await
        .unwrap();
    assert_eq!(bot.status(), 201, "{}", bot.text().await.unwrap());
    let bot_id = bot.json::<serde_json::Value>().await.unwrap()["id"]
        .as_i64()
        .unwrap();
    let collaborator = client
        .post(format!(
            "{}/api/v1/repos/forkci/fork-ci-repo/collaborators",
            fixture.base
        ))
        .bearer_auth(&fixture.jwt)
        .json(&serde_json::json!({ "username": "fork-ci-bot", "permission": "write" }))
        .send()
        .await
        .unwrap();
    assert!(
        collaborator.status().is_success(),
        "{}",
        collaborator.text().await.unwrap()
    );
    let token = client
        .post(format!(
            "{}/api/v1/users/bots/fork-ci-bot/tokens",
            fixture.base
        ))
        .bearer_auth(&fixture.jwt)
        .json(&serde_json::json!({ "name": "ci-review" }))
        .send()
        .await
        .unwrap();
    assert_eq!(token.status(), 201, "{}", token.text().await.unwrap());
    let token = token.json::<serde_json::Value>().await.unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string();
    let denied = client
        .post(&approval_url)
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    let denied_status = denied.status();
    let denied_body: serde_json::Value = denied.json().await.unwrap();
    assert_eq!(denied_status, 403, "{denied_body}");
    assert_eq!(denied_body["error"]["code"], "FORBIDDEN");
    let denials = rg_db::entities::audit_log::Entity::find()
        .filter(rg_db::entities::audit_log::Column::Action.eq("agent.scope_denied"))
        .all(&fixture.db)
        .await
        .unwrap();
    assert!(denials.iter().any(|row| {
        row.user_id == Some(bot_id)
            && row.details.as_deref().is_some_and(|details| {
                let details: serde_json::Value = serde_json::from_str(details).unwrap();
                details["reason"] == "human_approval_required"
                    && details["action"] == "fork_pr_ci"
                    && details["token_id"].is_number()
            })
    }));
    // A previously stamped approval cannot release the fork after this fix.
    let mut historical: rg_db::entities::pull_request::ActiveModel = fixture.pr().await.into();
    historical.ci_approved_by = Set(Some(bot_id));
    historical.ci_approved_sha = Set(Some(fixture.head_sha.clone()));
    let historical = rg_db::ops::pull_request_ops::update(&fixture.db, historical)
        .await
        .unwrap();
    assert_eq!(fixture.trigger_pr_ci(&historical).await, None);

    let head = fixture.pr().await.head_sha;
    let approved = client
        .post(&approval_url)
        .bearer_auth(&fixture.jwt)
        .json(&serde_json::json!({ "head_sha": head }))
        .send()
        .await
        .unwrap();
    assert_eq!(approved.status(), 200, "{}", approved.text().await.unwrap());
    drain_delivery_tracker(&fixture.delivery_tracker, "the approval's CI trigger").await;

    let triggered = fixture.ci_engine.triggered.lock().unwrap().clone();
    assert_eq!(
        triggered,
        vec![(
            fixture.head_sha.clone(),
            "refs/pull/1/head".to_string(),
            "pull_request".to_string(),
            Some(fixture.user_id),
            Some("main".to_string()),
        )],
        "approving must start exactly the run the PR was waiting for: {triggered:?}"
    );

    // The head moves the way a contributor pushing again moves it. The approval
    // names a commit, so it does not follow — otherwise "approve, then push
    // whatever you like" would be the shortest path to the base repository's
    // secrets.
    let moved = "0123456789012345678901234567890123456789";
    let mut active: rg_db::entities::pull_request::ActiveModel = fixture.pr().await.into();
    active.head_sha = Set(Some(moved.to_string()));
    let moved_pr = rg_db::ops::pull_request_ops::update(&fixture.db, active)
        .await
        .unwrap();
    assert_eq!(
        moved_pr.ci_approved_sha.as_deref(),
        Some(fixture.head_sha.as_str()),
        "the approval must still name the commit it was given for"
    );

    fixture.ci_engine.triggered.lock().unwrap().clear();
    assert_eq!(
        fixture.trigger_pr_ci(&moved_pr).await,
        None,
        "a push after the approval must put the fork PR back behind the gate"
    );
    assert!(
        fixture.ci_engine.triggered.lock().unwrap().is_empty(),
        "the CI engine ran the new, unapproved head"
    );

    fixture.server.abort();
}

/// An import keeps the head of a fork's pull request in a branch of the base
/// repository. It is still code nobody with write access wrote, so whichever
/// way that branch is built — its pull request, a push, a run started by hand,
/// a retry — waits for a person to approve the exact commit
/// (card_e0da85bcaa76).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_branch_an_import_made_for_a_fork_is_built_only_once_approved() {
    use sea_orm::Set;

    let fixture = fixture("importci", "imported", true).await;
    open_pr(&fixture, "importci", "imported").await;
    drain_delivery_tracker(&fixture.delivery_tracker, "the PR's CI trigger").await;
    let mut imported: rg_db::entities::pull_request::ActiveModel = fixture.pr().await.into();
    imported.head_is_external = Set(true);
    let imported = rg_db::ops::pull_request_ops::update(&fixture.db, imported)
        .await
        .unwrap();
    // A run of the branch from before, as a retry finds it.
    let earlier = rg_db::ops::pipeline_ops::create_pipeline(
        &fixture.db,
        fixture.repo_id,
        &fixture.head_sha,
        "refs/heads/feature",
        "push",
        None,
    )
    .await
    .unwrap();
    fixture.ci_engine.triggered.lock().unwrap().clear();

    let client = reqwest::Client::new();
    let api = format!("{}/api/v1/repos/importci/imported", fixture.base);
    let post = async |path: String, body: serde_json::Value| {
        let response = client
            .post(format!("{api}{path}"))
            .bearer_auth(&fixture.jwt)
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = response.status().as_u16();
        let body: serde_json::Value = response.json().await.unwrap();
        (status, body)
    };
    let by_hand = || serde_json::json!({ "ref_name": "feature" });
    let retry = format!("/pipelines/{}/retry", earlier.id);

    assert_eq!(fixture.trigger_pr_ci(&imported).await, None);
    let (status, body) = post("/pipelines".to_string(), by_hand()).await;
    assert_eq!(status, 409, "a run by hand: {body}");
    assert!(body.to_string().contains("approve CI"), "{body}");
    let (status, body) = post(retry.clone(), serde_json::json!({})).await;
    assert_eq!(status, 409, "a retry: {body}");
    let ran = fixture.ci_engine.triggered.lock().unwrap().clone();
    assert!(ran.is_empty(), "nobody approved this commit: {ran:?}");

    // Another pull request from the same branch is of the same code.
    let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
    git.run(
        &["update-ref", "refs/heads/other", &fixture.head_sha],
        Some(&fixture.repo_root.join("importci/imported.git")),
    )
    .unwrap()
    .ensure_success()
    .unwrap();
    let (status, second) = post(
        "/pulls".to_string(),
        serde_json::json!({ "title": "again", "head": "feature", "base": "other" }),
    )
    .await;
    assert_eq!(status, 201, "{second}");
    assert_eq!(second["head_is_external"], true, "{second}");
    drain_delivery_tracker(&fixture.delivery_tracker, "the second PR's CI trigger").await;
    let ran = fixture.ci_engine.triggered.lock().unwrap().clone();
    assert!(ran.is_empty(), "nobody approved this commit: {ran:?}");

    let (status, body) = post(
        "/pulls/1/ci-approval".to_string(),
        serde_json::json!({ "head_sha": fixture.head_sha }),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    drain_delivery_tracker(&fixture.delivery_tracker, "the approval's CI trigger").await;
    let (status, body) = post("/pipelines".to_string(), by_hand()).await;
    assert_eq!(status, 201, "a run by hand of the approved commit: {body}");
    let (status, body) = post(retry, serde_json::json!({})).await;
    assert_eq!(status, 201, "a retry of the approved commit: {body}");
    let events: Vec<String> = fixture
        .ci_engine
        .triggered
        .lock()
        .unwrap()
        .drain(..)
        .map(|run| run.2)
        .collect();
    assert_eq!(events, ["pull_request", "workflow_dispatch", "push"]);

    // The approval was for that commit, not for the branch.
    let (status, body) = post(
        "/contents/more.md".to_string(),
        serde_json::json!({ "branch": "feature", "content": "more\n", "message": "more" }),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    drain_delivery_tracker(&fixture.delivery_tracker, "the push's hooks").await;
    let ran = fixture.ci_engine.triggered.lock().unwrap().clone();
    assert!(ran.is_empty(), "a push of a new commit: {ran:?}");
    let (status, body) = post("/pipelines".to_string(), by_hand()).await;
    assert_eq!(status, 409, "a run by hand of the new commit: {body}");

    fixture.server.abort();
}

/// A pipeline that exists already is started again, or let past a gate, by its
/// stored ref: the pull request's, or the merge group's. The approval has to
/// hold at that moment, for the commit in that pipeline. The person who presses
/// the button does not replace it, whatever they may do in the repository.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_existing_run_of_an_imported_head_goes_on_only_while_it_is_approved() {
    use rg_db::ops::{ci_environment_ops, merge_queue_ops, pipeline_ops};
    use sea_orm::Set;

    let fixture = fixture("repeatci", "imported", true).await;
    open_pr(&fixture, "repeatci", "imported").await;
    drain_delivery_tracker(&fixture.delivery_tracker, "the PR's CI trigger").await;
    let mut imported: rg_db::entities::pull_request::ActiveModel = fixture.pr().await.into();
    imported.head_is_external = Set(true);
    let imported = rg_db::ops::pull_request_ops::update(&fixture.db, imported)
        .await
        .unwrap();

    let client = reqwest::Client::new();
    let api = format!("{}/api/v1/repos/repeatci/imported", fixture.base);
    let post = async |token: &str, path: String, body: serde_json::Value| {
        let response = client
            .post(format!("{api}{path}"))
            .bearer_auth(token)
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = response.status().as_u16();
        let body: serde_json::Value = response.json().await.unwrap();
        (status, body)
    };
    let run = async |commit: &str, ref_name: &str, event: &str| {
        pipeline_ops::create_pipeline(&fixture.db, fixture.repo_id, commit, ref_name, event, None)
            .await
            .unwrap()
            .id
    };
    let waiting_job = async |pipeline_id: i64, when: Option<&str>| {
        let stage = pipeline_ops::create_stage(&fixture.db, pipeline_id, "deploy", 0)
            .await
            .unwrap();
        let job = pipeline_ops::create_job(
            &fixture.db,
            stage.id,
            "deploy",
            "true",
            None,
            None,
            None,
            None,
            None,
            None,
            false,
            None,
            when,
            None,
        )
        .await
        .unwrap();
        (stage.id, job.id)
    };
    let park = async |stage_id: i64| {
        assert!(
            pipeline_ops::try_pause_stage_at_manual(&fixture.db, stage_id)
                .await
                .unwrap()
        );
    };
    let pull = "refs/pull/1/head";

    let of_the_head = run(&fixture.head_sha, pull, "pull_request").await;
    let of_another_commit = run(&"1".repeat(40), pull, "pull_request").await;

    let gated = run(&fixture.head_sha, pull, "pull_request").await;
    let (stage, manual_job) = waiting_job(gated, Some("manual")).await;
    park(stage).await;

    let deployed = run(&fixture.head_sha, pull, "pull_request").await;
    let (stage, protected_job) = waiting_job(deployed, None).await;
    let now = chrono::Utc::now();
    let environment = ci_environment_ops::create_with_approvers(
        &fixture.db,
        None,
        rg_db::entities::ci_environment::ActiveModel {
            id: sea_orm::NotSet,
            repo_id: Set(fixture.repo_id),
            name: Set("production".to_string()),
            protected: Set(true),
            required_approvals: Set(1),
            allowed_approver_ids: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
        },
        Vec::new(),
    )
    .await
    .unwrap();
    ci_environment_ops::attach_job(&fixture.db, protected_job, Some(&environment), "production")
        .await
        .unwrap();
    park(stage).await;

    let entry = merge_queue_ops::enqueue(
        &fixture.db,
        fixture.repo_id,
        imported.id,
        fixture.user_id,
        "merge",
    )
    .await
    .unwrap()
    .unwrap();
    let group_ref = format!("refs/merge-queue/{}", entry.id);
    let group_sha = "2".repeat(40);
    let of_the_group = run(&group_sha, &group_ref, "merge_group").await;
    assert!(merge_queue_ops::set_merge_group(
        &fixture.db,
        entry.id,
        entry.attempt_number,
        &group_sha,
        &fixture.head_sha,
        &fixture.head_sha,
        of_the_group,
    )
    .await
    .unwrap());
    let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
    git.run(
        &["update-ref", &group_ref, &fixture.head_sha],
        Some(&fixture.repo_root.join("repeatci/imported.git")),
    )
    .unwrap()
    .ensure_success()
    .unwrap();

    let retry = |pipeline_id: i64| format!("/pipelines/{pipeline_id}/retry");
    let none = || serde_json::json!({});
    let approval = || serde_json::json!({ "head_sha": fixture.head_sha });
    let ways = [
        ("a retry", retry(of_the_head)),
        ("a retry of the merge group", retry(of_the_group)),
        (
            "a manual job",
            format!("/pipelines/{gated}/jobs/{manual_job}/play"),
        ),
        (
            "a deployment",
            format!("/pipelines/{deployed}/jobs/{protected_job}/approve"),
        ),
    ];
    let refuses_all = async |when: &str| {
        fixture.ci_engine.triggered.lock().unwrap().clear();
        for (what, path) in &ways {
            let (status, body) = post(&fixture.jwt, path.clone(), none()).await;
            assert_eq!(status, 409, "{what} {when}: {body}");
            assert!(body.to_string().contains("approve CI"), "{what}: {body}");
        }
        let ran = fixture.ci_engine.triggered.lock().unwrap().clone();
        assert!(ran.is_empty(), "{when}: {ran:?}");
    };
    refuses_all("before anybody approved the commit").await;

    let (writer, _) =
        register_full(&fixture.base, "repeatwriter", "repeatwriter@example.com").await;
    let (status, added) = post(
        &fixture.jwt,
        "/collaborators".to_string(),
        serde_json::json!({ "username": "repeatwriter", "permission": "write" }),
    )
    .await;
    assert_eq!(status, 201, "{added}");
    let (status, body) = post(&writer, "/pulls/1/ci-approval".to_string(), approval()).await;
    assert_eq!(status, 200, "{body}");
    drain_delivery_tracker(&fixture.delivery_tracker, "the approval's CI trigger").await;
    for path in [retry(of_the_head), retry(of_the_group)] {
        let (status, body) = post(&fixture.jwt, path.clone(), none()).await;
        assert_eq!(status, 201, "{path} of the approved commit: {body}");
    }
    let (status, body) = post(&fixture.jwt, retry(of_another_commit), none()).await;
    assert_eq!(status, 409, "nobody approved that commit: {body}");

    // Whoever approved it may no longer write here, so the approval is void;
    // that the owner asks makes no difference.
    let downgraded = client
        .patch(format!("{api}/collaborators/{}", added["id"]))
        .bearer_auth(&fixture.jwt)
        .json(&serde_json::json!({ "permission": "read" }))
        .send()
        .await
        .unwrap();
    assert_eq!(downgraded.status(), 200);
    refuses_all("after the approver lost write access").await;

    let (status, body) = post(&fixture.jwt, "/pulls/1/ci-approval".to_string(), approval()).await;
    assert_eq!(status, 200, "{body}");
    drain_delivery_tracker(&fixture.delivery_tracker, "the owner's CI approval").await;
    for (what, path) in &ways {
        let (status, body) = post(&fixture.jwt, path.clone(), none()).await;
        let expected = if path.ends_with("/retry") { 201 } else { 200 };
        assert_eq!(status, expected, "{what} of the approved commit: {body}");
    }

    fixture.server.abort();
}

/// A recorded approval is only valid while its human approver can still write
/// to the base repository. Reopening the same head exercises the normal HTTP
/// producer again, without changing the SHA that the old approval names.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_revoked_writer_cannot_release_the_same_fork_head_again() {
    let fixture = fixture("revokeci", "revoked-ci", true).await;
    open_pr(&fixture, "revokeci", "revoked-ci").await;
    drain_delivery_tracker(&fixture.delivery_tracker, "the initial PR trigger").await;

    let client = reqwest::Client::new();
    let (contributor, _) =
        register_full(&fixture.base, "revokefork", "revokefork@example.com").await;
    let fork_repo_id = create_repo(&fixture.base, &contributor, "revoked-fork").await;
    fixture.make_fork_pr(fork_repo_id).await;
    fixture.ci_engine.triggered.lock().unwrap().clear();
    fixture.ci_engine.created.lock().unwrap().clear();

    let (writer_token, writer_id) =
        register_full(&fixture.base, "ciwriter", "ciwriter@example.com").await;
    let collaborators_url = format!(
        "{}/api/v1/repos/revokeci/revoked-ci/collaborators",
        fixture.base
    );
    let added = client
        .post(&collaborators_url)
        .bearer_auth(&fixture.jwt)
        .json(&serde_json::json!({ "username": "ciwriter", "permission": "write" }))
        .send()
        .await
        .unwrap();
    assert_eq!(added.status(), 201, "{}", added.text().await.unwrap());
    let row_id = added.json::<serde_json::Value>().await.unwrap()["id"]
        .as_i64()
        .unwrap();

    let approval_url = format!(
        "{}/api/v1/repos/revokeci/revoked-ci/pulls/1/ci-approval",
        fixture.base
    );
    let head = fixture.pr().await.head_sha;
    let approved = client
        .post(&approval_url)
        .bearer_auth(&writer_token)
        .json(&serde_json::json!({ "head_sha": head }))
        .send()
        .await
        .unwrap();
    assert_eq!(approved.status(), 200, "{}", approved.text().await.unwrap());
    drain_delivery_tracker(&fixture.delivery_tracker, "the writer's CI approval").await;
    assert_eq!(fixture.ci_engine.created.lock().unwrap().len(), 1);
    assert_eq!(fixture.pr().await.ci_approved_by, Some(writer_id));

    let downgraded = client
        .patch(format!("{collaborators_url}/{row_id}"))
        .bearer_auth(&fixture.jwt)
        .json(&serde_json::json!({ "permission": "read" }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        downgraded.status(),
        200,
        "{}",
        downgraded.text().await.unwrap()
    );

    fixture
        .set_pr_state("revokeci", "revoked-ci", "closed")
        .await;
    fixture.set_pr_state("revokeci", "revoked-ci", "open").await;
    drain_delivery_tracker(
        &fixture.delivery_tracker,
        "the reopened fork PR's CI trigger",
    )
    .await;
    let historical = fixture.pr().await;
    assert_eq!(
        historical.head_sha.as_deref(),
        Some(fixture.head_sha.as_str())
    );
    assert_eq!(
        historical.ci_approved_sha.as_deref(),
        Some(fixture.head_sha.as_str())
    );
    assert_eq!(historical.ci_approved_by, Some(writer_id));
    assert_eq!(
        fixture.ci_engine.created.lock().unwrap().len(),
        1,
        "reopening the PR started CI from a revoked writer's historical approval"
    );
    assert_eq!(fixture.trigger_pr_ci(&historical).await, None);
    assert_eq!(fixture.ci_engine.created.lock().unwrap().len(), 1);

    let head = fixture.pr().await.head_sha;
    let approved = client
        .post(&approval_url)
        .bearer_auth(&fixture.jwt)
        .json(&serde_json::json!({ "head_sha": head }))
        .send()
        .await
        .unwrap();
    assert_eq!(approved.status(), 200, "{}", approved.text().await.unwrap());
    drain_delivery_tracker(&fixture.delivery_tracker, "the owner's new CI approval").await;
    assert_eq!(fixture.pr().await.ci_approved_by, Some(fixture.user_id));
    assert_eq!(fixture.ci_engine.created.lock().unwrap().len(), 2);

    fixture.server.abort();
}

/// The gate is for fork PRs only. A branch inside the repository is code its
/// writers already own, so making everyone approve their own pushes would be a
/// ceremony that protects nothing — and a check that never runs is what this
/// whole phase is about.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_same_repository_pr_needs_no_approval() {
    let fixture = fixture("ownci", "own-ci-repo", true).await;
    open_pr(&fixture, "ownci", "own-ci-repo").await;
    drain_delivery_tracker(&fixture.delivery_tracker, "the PR's CI trigger").await;

    let pr = fixture.pr().await;
    assert!(
        pr.head_repo_id.is_none(),
        "this fixture's PR must not be a fork PR"
    );
    assert!(
        pr.ci_approved_sha.is_none(),
        "nothing should have approved anything here"
    );

    fixture.ci_engine.triggered.lock().unwrap().clear();
    assert!(
        fixture.trigger_pr_ci(&pr).await.is_some(),
        "a PR whose head lives in this repository must run without an approval"
    );

    fixture.server.abort();
}

/// card_1bfccf149f49: the branch moved while the pull request was closed. Opening it
/// again runs CI for what the branch holds, and only for that.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn opening_again_runs_the_pipeline_of_the_tip_of_the_branch() {
    let fixture = fixture("prreopen", "pr-reopen-repo", true).await;
    let pr = open_pr(&fixture, "prreopen", "pr-reopen-repo").await;
    let repo = format!("{}/api/v1/repos/prreopen/pr-reopen-repo", fixture.base);
    let pull = format!("{repo}/pulls/{}", pr["number"]);
    let client = reqwest::Client::new();
    let set_state = |state: &'static str| {
        let request = client
            .patch(&pull)
            .bearer_auth(&fixture.jwt)
            .json(&serde_json::json!({ "state": state }));
        async move {
            let answer = request.send().await.unwrap();
            assert_eq!(answer.status(), 200, "{state}");
        }
    };
    set_state("closed").await;
    let written: serde_json::Value = client
        .post(format!("{repo}/contents/later.md"))
        .bearer_auth(&fixture.jwt)
        .json(&serde_json::json!({
            "content": "later\n", "message": "go on", "branch": "feature",
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let tip = written["commit_sha"].as_str().unwrap().to_string();
    drain_delivery_tracker(&fixture.delivery_tracker, "the hooks of the write").await;
    fixture.ci_engine.triggered.lock().unwrap().clear();

    set_state("open").await;
    drain_delivery_tracker(&fixture.delivery_tracker, "the reopened PR's CI").await;

    let triggered = fixture.ci_engine.triggered.lock().unwrap().clone();
    let commits: Vec<_> = triggered.iter().map(|(sha, ..)| sha.as_str()).collect();
    assert_eq!(commits, [tip.as_str()], "{triggered:?}");
    fixture.server.abort();
}

/// Finding 6: a label-only `PATCH` that reads a closed PR before another
/// request reopens it must NOT spawn a second `pull_request` CI pipeline when
/// its response observes `state == "open"`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn label_only_patch_does_not_spawn_ci_when_pr_is_reopened_concurrently() {
    use sea_orm::{ConnectionTrait as _, TransactionTrait as _};

    let fixture = fixture("prlabci", "pr-lab-ci-repo", true).await;
    let repo = format!("{}/api/v1/repos/prlabci/pr-lab-ci-repo", fixture.base);
    let client = reqwest::Client::new();

    let created_label = client
        .post(format!("{repo}/labels"))
        .bearer_auth(&fixture.jwt)
        .json(&serde_json::json!({ "name": "docs", "color": "#0075ca" }))
        .send()
        .await
        .unwrap();
    assert_eq!(created_label.status(), 201);

    let pr = open_pr(&fixture, "prlabci", "pr-lab-ci-repo").await;
    let pr_id = pr["id"].as_i64().unwrap();
    let pull_url = format!("{repo}/pulls/{}", pr["number"]);

    let closed = client
        .patch(&pull_url)
        .bearer_auth(&fixture.jwt)
        .json(&serde_json::json!({ "state": "closed" }))
        .send()
        .await
        .unwrap();
    assert_eq!(closed.status(), 200);
    drain_delivery_tracker(&fixture.delivery_tracker, "the close hooks").await;
    fixture.ci_engine.triggered.lock().unwrap().clear();

    // Hold a write transaction that transitions the PR back to `open` without
    // committing yet. In WAL mode, the HTTP handler's early `get_pr` reads the
    // committed `closed` state, then its write transaction blocks on SQLite's
    // writer lock until this transaction commits.
    let reopen_tx = fixture.db.begin().await.expect("begin reopen transaction");
    reopen_tx
        .execute_unprepared(&format!(
            "UPDATE pull_requests SET state = 'open' WHERE id = {pr_id}"
        ))
        .await
        .expect("hold PR row with state = open");

    let patch_client = client.clone();
    let patch_url = pull_url.clone();
    let patch_jwt = fixture.jwt.clone();
    let patch_task = tokio::spawn(async move {
        let resp = patch_client
            .patch(&patch_url)
            .bearer_auth(&patch_jwt)
            .json(&serde_json::json!({ "labels": ["docs"] }))
            .send()
            .await
            .expect("send label-only PATCH");
        let status = resp.status();
        let body: serde_json::Value = resp.json().await.expect("parse PATCH JSON");
        (status, body)
    });

    // Give the HTTP handler time to pass its early `get_pr` (`closed`) and
    // block on the write lock held by `reopen_tx`.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(
        !patch_task.is_finished(),
        "label-only PATCH must be waiting on the write lock held by reopen_tx"
    );

    reopen_tx.commit().await.expect("commit reopen");

    let (status, body) = patch_task.await.unwrap();
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["state"], "open");
    assert_eq!(body["labels"], r#"["docs"]"#);

    drain_delivery_tracker(&fixture.delivery_tracker, "label-only PATCH hooks").await;
    let triggered = fixture.ci_engine.triggered.lock().unwrap().clone();
    assert!(
        triggered.is_empty(),
        "label-only PATCH must not trigger pull_request CI for a concurrent reopen: {triggered:?}"
    );
    fixture.server.abort();
}

/// card_6192557f2471: a workflow with a narrower `pull_request.types:` subset
/// (`[opened, reopened]`) runs on PR open and reopen, and does NOT run when
/// new commits are pushed to the PR branch (`synchronize`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn narrow_pull_request_types_skips_synchronize_and_runs_opened_and_reopened() {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

    let (db, _db_dir) = setup_test_db().await;
    let repo_dir = tempfile::tempdir().unwrap();
    let ci_engine: Arc<dyn rg_core::ci::CiTrigger> = Arc::new(rg_ci::CiEngine::new());
    let mut state = build_test_app_state(db.clone(), repo_dir.path().to_path_buf());
    state.ci_engine = ci_engine;
    state.external_runners = true;
    let tracker = state.delivery_tracker.clone();

    let app = rg_http::create_router_for_test(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    wait_for_listener(&addr.to_string()).await;

    let (jwt, _) = register_full(&base, "prtypes", "prtypes@example.com").await;
    let repo_id = create_repo(&base, &jwt, "pr-types-repo").await;
    let repo_url = format!("{base}/api/v1/repos/prtypes/pr-types-repo");
    let client = reqwest::Client::new();

    // Seed main with a workflow listening only to opened + reopened.
    let workflow = "on:\n  pull_request:\n    types: [opened, reopened]\njobs:\n  check:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ok\n";
    let seed = client
        .post(format!("{repo_url}/contents/.github/workflows/pr.yml"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({
            "content": workflow,
            "message": "add pr workflow",
            "branch": "main",
        }))
        .send()
        .await
        .unwrap();
    assert!(seed.status().is_success(), "{}", seed.text().await.unwrap());

    // Create feature branch with a change.
    let br = client
        .post(format!("{repo_url}/branches"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({ "name": "feature", "from": "main" }))
        .send()
        .await
        .unwrap();
    assert!(br.status().is_success(), "{}", br.text().await.unwrap());
    let c1 = client
        .post(format!("{repo_url}/contents/f1.txt"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({
            "content": "v1\n",
            "message": "commit 1",
            "branch": "feature",
        }))
        .send()
        .await
        .unwrap();
    assert!(c1.status().is_success(), "{}", c1.text().await.unwrap());
    drain_delivery_tracker(&tracker, "seed push hooks").await;

    let count_pr_pipelines = || {
        let db = db.clone();
        async move {
            rg_db::entities::pipeline::Entity::find()
                .filter(rg_db::entities::pipeline::Column::RepoId.eq(repo_id))
                .filter(rg_db::entities::pipeline::Column::TriggerType.eq("pull_request"))
                .all(&db)
                .await
                .unwrap()
                .len()
        }
    };
    assert_eq!(count_pr_pipelines().await, 0);

    // 1. Open PR -> `opened` matches -> 1 pipeline.
    let pr_resp = client
        .post(format!("{repo_url}/pulls"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({
            "title": "Add f1",
            "head": "feature",
            "base": "main",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(pr_resp.status(), 201, "{}", pr_resp.text().await.unwrap());
    let pr: serde_json::Value = pr_resp.json().await.unwrap();
    let number = pr["number"].as_i64().unwrap();
    drain_delivery_tracker(&tracker, "opened PR CI").await;
    assert_eq!(
        count_pr_pipelines().await,
        1,
        "opening a PR must trigger types: [opened, reopened]"
    );

    // 2. Push new commit to PR branch -> `synchronize` must NOT trigger.
    let c2 = client
        .post(format!("{repo_url}/contents/f2.txt"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({
            "content": "v2\n",
            "message": "commit 2",
            "branch": "feature",
        }))
        .send()
        .await
        .unwrap();
    assert!(c2.status().is_success(), "{}", c2.text().await.unwrap());
    drain_delivery_tracker(&tracker, "synchronize PR CI").await;
    assert_eq!(
        count_pr_pipelines().await,
        1,
        "pushing to an open PR (synchronize) must not trigger types: [opened, reopened]"
    );

    // 3. Close and reopen PR -> `reopened` matches -> 2nd pipeline.
    let pull_url = format!("{repo_url}/pulls/{number}");
    assert_eq!(
        client
            .patch(&pull_url)
            .bearer_auth(&jwt)
            .json(&serde_json::json!({ "state": "closed" }))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        client
            .patch(&pull_url)
            .bearer_auth(&jwt)
            .json(&serde_json::json!({ "state": "open" }))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    drain_delivery_tracker(&tracker, "reopened PR CI").await;
    assert_eq!(
        count_pr_pipelines().await,
        2,
        "reopening a PR must trigger types: [opened, reopened]"
    );

    server.abort();
}

/// card_6192557f2471: `github.event.*` expressions and `$GITHUB_EVENT_PATH`
/// carry matching event data on both embedded and external runners, pass
/// untrusted PR titles/bodies/commit messages strictly as data (never executed
/// as shell code), evaluate typed booleans/numbers in `if:`, redact private
/// fork `head.repo` to `null`/empty, and still refuse unknown `github.event.*`
/// expressions by name.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn github_event_expressions_and_event_json_are_data_only_and_redact_private_forks() {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

    let (db, _db_dir) = setup_test_db().await;
    let repo_dir = tempfile::tempdir().unwrap();
    let pwn_dir = tempfile::tempdir().unwrap();
    let pwn_marker = pwn_dir.path().join("pwned");
    let malicious_title = format!("Fix $(touch {}); echo PWN", pwn_marker.display());
    let malicious_body = format!("Body `touch {}` ; $(id)", pwn_marker.display());

    let mut state = build_test_app_state(db.clone(), repo_dir.path().to_path_buf());
    state.ci_engine = Arc::new(rg_ci::CiEngine::new());
    state.allow_host_runner = true;
    state.external_runners = false;
    let tracker = state.delivery_tracker.clone();

    let app = rg_http::create_router_for_test(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    wait_for_listener(&addr.to_string()).await;

    let (jwt, user_id) = register_full(&base, "evowner", "evowner@example.com").await;
    rg_db::ops::user_ops::update_by_id(&db, user_id, None, None, Some(true), None)
        .await
        .unwrap();
    let repo_id = create_repo(&base, &jwt, "ev-repo").await;
    let repo_url = format!("{base}/api/v1/repos/evowner/ev-repo");
    let client = reqwest::Client::new();

    // Workflow reading PR event expressions + `$GITHUB_EVENT_PATH` + typed `if:`.
    let wf = r#"
on:
  pull_request:
  push:
    branches: [main]
jobs:
  check:
    runs-on: ubuntu-latest
    if: github.event_name == 'push' || (!github.event.pull_request.draft && github.event.pull_request.number > 0)
    steps:
      - name: Inspect event
        run: |
          echo "ACTION=${{ github.event.action }}"
          echo "REPO=${{ github.event.repository.full_name }}"
          echo "PR_NUM=${{ github.event.pull_request.number }}"
          echo "PR_TITLE=${{ github.event.pull_request.title }}"
          echo "PR_HEAD=${{ github.event.pull_request.head.ref }}"
          echo "PR_HEAD_REPO=${{ github.event.pull_request.head.repo.full_name }}"
          echo "PR_BASE_REPO=${{ github.event.pull_request.base.repo.full_name }}"
          echo "PR_USER=${{ github.event.pull_request.user.login }}"
          echo "PUSH_MSG=${{ github.event.head_commit.message }}"
          echo "EVENT_JSON=$(cat "$GITHUB_EVENT_PATH" | tr -d '\n')"
"#;
    let seed = client
        .post(format!("{repo_url}/contents/.github/workflows/ev.yml"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({
            "content": wf,
            "message": "seed workflow $(id)",
            "branch": "main",
        }))
        .send()
        .await
        .unwrap();
    assert!(seed.status().is_success(), "{}", seed.text().await.unwrap());
    drain_delivery_tracker(&tracker, "seed push").await;

    // Wait for the seed push pipeline to finish and verify push `github.event.*`.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    let push_pipeline = loop {
        let rows = rg_db::entities::pipeline::Entity::find()
            .filter(rg_db::entities::pipeline::Column::RepoId.eq(repo_id))
            .filter(rg_db::entities::pipeline::Column::TriggerType.eq("push"))
            .all(&db)
            .await
            .unwrap();
        if let Some(p) = rows.into_iter().find(|p| p.status == "success") {
            break p;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "push pipeline timed out"
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    };
    let push_jobs = rg_db::ops::pipeline_ops::list_jobs_by_pipeline(&db, push_pipeline.id)
        .await
        .unwrap();
    let push_log = push_jobs[0].log.as_deref().unwrap_or("");
    assert!(push_log.contains("REPO=evowner/ev-repo"), "{push_log}");
    assert!(
        push_log.contains("PUSH_MSG=seed workflow $(id)"),
        "{push_log}"
    );
    assert!(push_log.contains("\"head_commit\""), "{push_log}");

    // Create feature branch and open PR with shell-injection title & body.
    assert!(client
        .post(format!("{repo_url}/branches"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({ "name": "feat-ev", "from": "main" }))
        .send()
        .await
        .unwrap()
        .status()
        .is_success());
    assert!(client
        .post(format!("{repo_url}/contents/hello.txt"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({
            "content": "hi\n",
            "message": "feat commit",
            "branch": "feat-ev",
        }))
        .send()
        .await
        .unwrap()
        .status()
        .is_success());
    drain_delivery_tracker(&tracker, "feature commit").await;

    let pr_resp = client
        .post(format!("{repo_url}/pulls"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({
            "title": malicious_title,
            "body": malicious_body,
            "head": "feat-ev",
            "base": "main",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(pr_resp.status(), 201, "{}", pr_resp.text().await.unwrap());
    drain_delivery_tracker(&tracker, "PR opened CI").await;

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    let pr_pipeline = loop {
        let rows = rg_db::entities::pipeline::Entity::find()
            .filter(rg_db::entities::pipeline::Column::RepoId.eq(repo_id))
            .filter(rg_db::entities::pipeline::Column::TriggerType.eq("pull_request"))
            .all(&db)
            .await
            .unwrap();
        if let Some(p) = rows.into_iter().find(|p| p.status == "success") {
            break p;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "PR pipeline timed out"
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    };
    let pr_jobs = rg_db::ops::pipeline_ops::list_jobs_by_pipeline(&db, pr_pipeline.id)
        .await
        .unwrap();
    let pr_log = pr_jobs[0].log.as_deref().unwrap_or("");
    assert!(
        !pwn_marker.exists(),
        "shell injection in PR title/body MUST NEVER execute!"
    );
    assert!(pr_log.contains("ACTION=opened"), "{pr_log}");
    assert!(pr_log.contains("PR_NUM=1"), "{pr_log}");
    assert!(
        pr_log.contains(&format!("PR_TITLE={malicious_title}")),
        "{pr_log}"
    );
    assert!(pr_log.contains("PR_HEAD=feat-ev"), "{pr_log}");
    assert!(pr_log.contains("PR_HEAD_REPO=evowner/ev-repo"), "{pr_log}");
    assert!(pr_log.contains("PR_BASE_REPO=evowner/ev-repo"), "{pr_log}");
    assert!(pr_log.contains("PR_USER=evowner"), "{pr_log}");
    assert!(pr_log.contains("\"pull_request\""), "{pr_log}");

    // Verify private fork redaction directly through build_event_payload:
    // Create a private fork repository row, point PR #1's head_repo_id to it,
    // and assert `head.repo` is `null` and `CI_EVENT_PR_HEAD_REPO_FULL_NAME` is `""`.
    let (other_jwt, _) = register_full(&base, "secretforker", "sf@example.com").await;
    let private_fork_resp = client
        .post(format!("{base}/api/v1/repos"))
        .bearer_auth(&other_jwt)
        .json(&serde_json::json!({
            "name": "secret-private-fork",
            "is_private": true,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(private_fork_resp.status(), 201);
    let private_fork_id = private_fork_resp.json::<serde_json::Value>().await.unwrap()["id"]
        .as_i64()
        .unwrap();
    let pr_row = rg_db::ops::pull_request_ops::find_by_repo_and_number(&db, repo_id, 1)
        .await
        .unwrap()
        .unwrap();
    let mut pr_active: rg_db::entities::pull_request::ActiveModel = pr_row.into();
    pr_active.head_repo_id = sea_orm::ActiveValue::Set(Some(private_fork_id));
    rg_db::entities::pull_request::Entity::update(pr_active)
        .exec(&db)
        .await
        .unwrap();

    let bare = repo_dir.path().join("evowner/ev-repo.git");
    let fork_payload = rg_core::ci::event_payload::build_event_payload(
        &rg_core::ci::event_payload::EventPayloadParams {
            db: &db,
            repo_path: &bare,
            repo_id,
            repo_owner: "evowner",
            repo_name: "ev-repo",
            trigger_type: "pull_request",
            event_action: Some("opened"),
            ref_name: "refs/pull/1/head",
            commit_sha: &pr_pipeline.commit_sha,
            previous_sha: None,
            head_branch: Some("feat-ev"),
            base_branch: Some("main"),
            schedule_cron: None,
            dispatch_inputs: None,
        },
    )
    .await;
    assert!(
        fork_payload["pull_request"]["head"]["repo"].is_null(),
        "private fork head.repo must be null: {fork_payload}"
    );
    assert!(
        !fork_payload.to_string().contains("secret-private-fork")
            && !fork_payload.to_string().contains("secretforker"),
        "private fork owner/name leaked into event payload: {fork_payload}"
    );
    let env_map: std::collections::HashMap<_, _> =
        rg_core::ci::env_vars_from_event(Some(&fork_payload))
            .into_iter()
            .collect();
    assert_eq!(env_map["CI_EVENT_PR_HEAD_REPO_FULL_NAME"], "");

    // External runner poll check: verify `PollJobResponse` carries BOTH `CI_EVENT_*`
    // variables AND `event` JSON matching the embedded runner!
    server.abort();
    let mut ext_state = build_test_app_state(db.clone(), repo_dir.path().to_path_buf());
    ext_state.ci_engine = Arc::new(rg_ci::CiEngine::new());
    ext_state.allow_host_runner = false;
    ext_state.external_runners = true;
    let ext_tracker = ext_state.delivery_tracker.clone();
    let ext_app = rg_http::create_router_for_test(ext_state);
    let ext_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ext_addr = ext_listener.local_addr().unwrap();
    let ext_base = format!("http://{ext_addr}");
    let ext_server = tokio::spawn(async move {
        axum::serve(ext_listener, ext_app).await.unwrap();
    });
    wait_for_listener(&ext_addr.to_string()).await;

    let reg = client
        .post(format!("{ext_base}/api/v1/runners/register"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({
            "repository": "evowner/ev-repo",
            "name": "ext-event-runner",
            "labels": ["ubuntu-latest"],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(reg.status(), 201);
    let reg_json: serde_json::Value = reg.json().await.unwrap();
    let runner_id = reg_json["id"].as_i64().unwrap();
    let runner_token = reg_json["token"].as_str().unwrap().to_string();

    // Push a commit on main to trigger external runner job.
    let c3 = client
        .post(format!(
            "{ext_base}/api/v1/repos/evowner/ev-repo/contents/ext.txt"
        ))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({
            "content": "ext\n",
            "message": "external commit $(whoami)",
            "branch": "main",
        }))
        .send()
        .await
        .unwrap();
    assert!(c3.status().is_success(), "{}", c3.text().await.unwrap());
    drain_delivery_tracker(&ext_tracker, "ext push CI").await;

    let poll = client
        .get(format!(
            "{ext_base}/api/v1/runners/{runner_id}/jobs/poll?timeout=5"
        ))
        .bearer_auth(&runner_token)
        .header(
            rg_core::ci::RUNNER_PROTOCOL_HEADER,
            rg_core::ci::BUILT_IN_CONDITIONS_PROTOCOL.to_string(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(poll.status(), 200, "{}", poll.text().await.unwrap());
    let polled: serde_json::Value = poll.json().await.unwrap();
    assert_eq!(
        polled["variables"]["CI_EVENT_HEAD_COMMIT_MESSAGE"].as_str(),
        Some("external commit $(whoami)")
    );
    assert_eq!(
        polled["event"]["head_commit"]["message"].as_str(),
        Some("external commit $(whoami)")
    );
    assert_eq!(
        polled["event"]["repository"]["full_name"].as_str(),
        Some("evowner/ev-repo")
    );

    ext_server.abort();
}

/// M4 + M1 + L1:
/// - `pull_request.types: [ready_for_review]` fires when a draft PR is marked
///   ready for review (`draft: false`), while bare `on: pull_request` does not.
/// - Retrying an older `opened` PR pipeline after a newer commit was pushed
///   reruns only the `types: [opened]` workflow (not `types: [synchronize]`),
///   preserves `github.event.action == "opened"`, and keeps
///   `github.event.pull_request.head.sha` pinned to the retried commit SHA.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pull_request_ready_for_review_and_retry_preserve_action_and_commit_head_sha() {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

    let (db, _db_dir) = setup_test_db().await;
    let repo_dir = tempfile::tempdir().unwrap();
    let ci_engine: Arc<dyn rg_core::ci::CiTrigger> = Arc::new(rg_ci::CiEngine::new());
    let mut state = build_test_app_state(db.clone(), repo_dir.path().to_path_buf());
    state.ci_engine = ci_engine;
    state.external_runners = true;
    let tracker = state.delivery_tracker.clone();

    let app = rg_http::create_router_for_test(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    wait_for_listener(&addr.to_string()).await;

    let (jwt, _) = register_full(&base, "prrfr", "prrfr@example.com").await;
    let repo_id = create_repo(&base, &jwt, "pr-rfr-repo").await;
    let repo_url = format!("{base}/api/v1/repos/prrfr/pr-rfr-repo");
    let client = reqwest::Client::new();

    // Three workflows: bare `on: pull_request`, `types: [opened]`, `types: [synchronize]`,
    // and `types: [ready_for_review]`.
    let wf_bare = "on: pull_request\njobs:\n  bare_job:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo bare\n";
    let wf_opened = "on:\n  pull_request:\n    types: [opened]\njobs:\n  opened_job:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo opened\n";
    let wf_sync = "on:\n  pull_request:\n    types: [synchronize]\njobs:\n  sync_job:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo sync\n";
    let wf_rfr = "on:\n  pull_request:\n    types: [ready_for_review]\njobs:\n  rfr_job:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ready\n";

    for (path, content) in [
        (".github/workflows/bare.yml", wf_bare),
        (".github/workflows/opened.yml", wf_opened),
        (".github/workflows/sync.yml", wf_sync),
        (".github/workflows/rfr.yml", wf_rfr),
    ] {
        let resp = client
            .post(format!("{repo_url}/contents/{path}"))
            .bearer_auth(&jwt)
            .json(&serde_json::json!({
                "content": content,
                "message": format!("add {path}"),
                "branch": "main",
            }))
            .send()
            .await
            .unwrap();
        assert!(resp.status().is_success(), "{}", resp.text().await.unwrap());
    }
    drain_delivery_tracker(&tracker, "seed workflows").await;

    let br = client
        .post(format!("{repo_url}/branches"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({ "name": "feat", "from": "main" }))
        .send()
        .await
        .unwrap();
    assert!(br.status().is_success(), "{}", br.text().await.unwrap());

    let c1 = client
        .post(format!("{repo_url}/contents/f1.txt"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({
            "content": "one\n",
            "message": "commit one",
            "branch": "feat",
        }))
        .send()
        .await
        .unwrap();
    assert!(c1.status().is_success(), "{}", c1.text().await.unwrap());
    let c1_sha = c1.json::<serde_json::Value>().await.unwrap()["commit_sha"]
        .as_str()
        .unwrap()
        .to_owned();
    drain_delivery_tracker(&tracker, "push c1").await;

    let pr_pipelines = || {
        let db = db.clone();
        async move {
            let mut rows = rg_db::entities::pipeline::Entity::find()
                .filter(rg_db::entities::pipeline::Column::RepoId.eq(repo_id))
                .filter(rg_db::entities::pipeline::Column::TriggerType.eq("pull_request"))
                .all(&db)
                .await
                .unwrap();
            rows.sort_by_key(|p| p.id);
            rows
        }
    };

    // 1. Open as a draft PR -> triggers `bare` + `opened` (NOT `sync`, NOT `rfr`).
    let pr = client
        .post(format!("{repo_url}/pulls"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({
            "title": "Draft feature",
            "head": "feat",
            "base": "main",
            "draft": true,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(pr.status(), 201, "{}", pr.text().await.unwrap());
    let pr_number = pr.json::<serde_json::Value>().await.unwrap()["number"]
        .as_i64()
        .unwrap();
    drain_delivery_tracker(&tracker, "open draft PR").await;

    let pipes = pr_pipelines().await;
    assert_eq!(pipes.len(), 1);
    let opened_pipeline_id = pipes[0].id;
    let opened_jobs = rg_db::ops::pipeline_ops::list_jobs_by_pipeline(&db, opened_pipeline_id)
        .await
        .unwrap();
    let opened_names: Vec<&str> = opened_jobs.iter().map(|j| j.name.as_str()).collect();
    assert!(
        opened_names.iter().any(|n| n.contains("bare_job")),
        "{opened_names:?}"
    );
    assert!(
        opened_names.iter().any(|n| n.contains("opened_job")),
        "{opened_names:?}"
    );
    assert!(
        !opened_names.iter().any(|n| n.contains("sync_job")),
        "{opened_names:?}"
    );
    assert!(
        !opened_names.iter().any(|n| n.contains("rfr_job")),
        "{opened_names:?}"
    );

    // 2. Mark draft PR ready for review -> triggers ONLY `rfr_job` (NOT `bare_job`).
    let undraft = client
        .patch(format!("{repo_url}/pulls/{pr_number}"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({ "draft": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(undraft.status(), 200, "{}", undraft.text().await.unwrap());
    drain_delivery_tracker(&tracker, "ready_for_review").await;

    let pipes = pr_pipelines().await;
    assert_eq!(pipes.len(), 2, "ready_for_review must trigger a pipeline");
    let rfr_jobs = rg_db::ops::pipeline_ops::list_jobs_by_pipeline(&db, pipes[1].id)
        .await
        .unwrap();
    let rfr_names: Vec<&str> = rfr_jobs.iter().map(|j| j.name.as_str()).collect();
    assert_eq!(
        rfr_names,
        vec!["rfr/rfr_job"],
        "bare on: pull_request must NOT fire on ready_for_review"
    );
    let rfr_ctx: serde_json::Value =
        serde_json::from_str(rfr_jobs[0].job_context.as_deref().unwrap()).unwrap();
    assert_eq!(
        rfr_ctx["event"]["action"].as_str(),
        Some("ready_for_review")
    );
    assert_eq!(
        rfr_ctx["event"]["pull_request"]["draft"].as_bool(),
        Some(false)
    );

    // 3. Push a second commit C2 so PR's live head_sha moves past C1.
    let c2 = client
        .post(format!("{repo_url}/contents/f2.txt"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({
            "content": "two\n",
            "message": "commit two",
            "branch": "feat",
        }))
        .send()
        .await
        .unwrap();
    assert!(c2.status().is_success(), "{}", c2.text().await.unwrap());
    let c2_sha = c2.json::<serde_json::Value>().await.unwrap()["commit_sha"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(c1_sha, c2_sha);
    drain_delivery_tracker(&tracker, "push c2").await;

    // 4. Retry the original `opened` pipeline (on C1): must rerun ONLY `bare` + `opened`
    // (NOT `sync`, NOT `rfr`), preserve `action == "opened"`, and keep
    // `pull_request.head.sha == C1` (not the live C2).
    let retry = client
        .post(format!("{repo_url}/pipelines/{opened_pipeline_id}/retry"))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(retry.status(), 201, "{}", retry.text().await.unwrap());
    let retried_id = retry.json::<serde_json::Value>().await.unwrap()["id"]
        .as_i64()
        .unwrap();
    let retried_jobs = rg_db::ops::pipeline_ops::list_jobs_by_pipeline(&db, retried_id)
        .await
        .unwrap();
    let retried_names: Vec<&str> = retried_jobs.iter().map(|j| j.name.as_str()).collect();
    assert!(
        retried_names.iter().any(|n| n.contains("bare_job")),
        "{retried_names:?}"
    );
    assert!(
        retried_names.iter().any(|n| n.contains("opened_job")),
        "{retried_names:?}"
    );
    assert!(
        !retried_names.iter().any(|n| n.contains("sync_job")),
        "{retried_names:?}"
    );
    assert!(
        !retried_names.iter().any(|n| n.contains("rfr_job")),
        "{retried_names:?}"
    );
    let retried_ctx: serde_json::Value =
        serde_json::from_str(retried_jobs[0].job_context.as_deref().unwrap()).unwrap();
    assert_eq!(retried_ctx["event"]["action"].as_str(), Some("opened"));
    assert_eq!(
        retried_ctx["event"]["pull_request"]["head"]["sha"].as_str(),
        Some(c1_sha.as_str()),
        "retried pipeline must keep head.sha equal to the retried commit, not live PR head"
    );

    server.abort();
}

/// Review 7.8 + M4:
/// 1. With `required_status_checks: ["check"]`, a draft PR whose job has
///    `if: github.event.pull_request.draft == false` produces a skipped job and
///    stays blocked from merging; marking the PR ready for review fires
///    `ready_for_review`, creates a runnable job on the same `head_sha`, and
///    unblocks merge once that check passes.
/// 2. With a narrow `pull_request.types: [opened]` (omitting `synchronize`),
///    pushing a second commit C2 creates no pipeline and blocks merging — the
///    passing status from C1 never carries over to C2.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn required_status_checks_with_draft_if_and_narrow_pull_request_types() {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

    let (db, _db_dir) = setup_test_db().await;
    let repo_dir = tempfile::tempdir().unwrap();
    let ci_engine: Arc<dyn rg_core::ci::CiTrigger> = Arc::new(rg_ci::CiEngine::new());
    let mut state = build_test_app_state(db.clone(), repo_dir.path().to_path_buf());
    state.ci_engine = ci_engine;
    state.external_runners = true;
    let tracker = state.delivery_tracker.clone();

    let app = rg_http::create_router_for_test(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    wait_for_listener(&addr.to_string()).await;

    let (jwt, _) = register_full(&base, "prchecks", "prchecks@example.com").await;
    let client = reqwest::Client::new();

    // --- Part 1: draft `if: github.event.pull_request.draft == false` + ready_for_review ---
    let repo1_id = create_repo(&base, &jwt, "draft-checks").await;
    let repo1_url = format!("{base}/api/v1/repos/prchecks/draft-checks");
    let wf1 = "\
on:
  pull_request:
    types: [opened, synchronize, ready_for_review]
jobs:
  check:
    if: github.event.pull_request.draft == false
    runs-on: ubuntu-latest
    steps:
      - run: echo ok
";
    let resp = client
        .post(format!("{repo1_url}/contents/.github/workflows/ci.yml"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({
            "content": wf1,
            "message": "add ci workflow",
            "branch": "main",
        }))
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success(), "{}", resp.text().await.unwrap());
    drain_delivery_tracker(&tracker, "seed wf1").await;

    let prot1 = client
        .post(format!("{repo1_url}/branches/protection"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({
            "branch_name": "main",
            "require_pr": true,
            "require_status_check": true,
            "required_status_checks": ["ci/check"],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(prot1.status(), 201, "{}", prot1.text().await.unwrap());

    assert!(client
        .post(format!("{repo1_url}/branches"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({ "name": "feat", "from": "main" }))
        .send()
        .await
        .unwrap()
        .status()
        .is_success());
    let c1 = client
        .post(format!("{repo1_url}/contents/a.txt"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({
            "content": "a\n",
            "message": "add a",
            "branch": "feat",
        }))
        .send()
        .await
        .unwrap();
    assert!(c1.status().is_success(), "{}", c1.text().await.unwrap());
    let c1_sha = c1.json::<serde_json::Value>().await.unwrap()["commit_sha"]
        .as_str()
        .unwrap()
        .to_owned();
    drain_delivery_tracker(&tracker, "push repo1 c1").await;

    let pr1 = client
        .post(format!("{repo1_url}/pulls"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({
            "title": "Draft PR",
            "head": "feat",
            "base": "main",
            "draft": true,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(pr1.status(), 201, "{}", pr1.text().await.unwrap());
    let pr1_num = pr1.json::<serde_json::Value>().await.unwrap()["number"]
        .as_i64()
        .unwrap();
    drain_delivery_tracker(&tracker, "open draft pr1").await;

    let mut pipes1 = rg_db::entities::pipeline::Entity::find()
        .filter(rg_db::entities::pipeline::Column::RepoId.eq(repo1_id))
        .filter(rg_db::entities::pipeline::Column::TriggerType.eq("pull_request"))
        .all(&db)
        .await
        .unwrap();
    pipes1.sort_by_key(|p| p.id);
    assert_eq!(pipes1.len(), 1);
    let draft_jobs = rg_db::ops::pipeline_ops::list_jobs_by_pipeline(&db, pipes1[0].id)
        .await
        .unwrap();
    assert_eq!(draft_jobs.len(), 1);
    assert_eq!(draft_jobs[0].name, "ci/check");
    assert_eq!(draft_jobs[0].status, "skipped");

    // Merging while still draft is refused.
    let merge_draft = client
        .post(format!("{repo1_url}/pulls/{pr1_num}/merge"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({ "strategy": "merge", "head_sha": c1_sha }))
        .send()
        .await
        .unwrap();
    assert!(
        !merge_draft.status().is_success(),
        "draft PR with skipped check must not merge: {}",
        merge_draft.status()
    );

    // Mark ready for review -> `ready_for_review` creates a runnable pipeline on c1_sha.
    let undraft = client
        .patch(format!("{repo1_url}/pulls/{pr1_num}"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({ "draft": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(undraft.status(), 200, "{}", undraft.text().await.unwrap());
    drain_delivery_tracker(&tracker, "undraft pr1").await;

    let mut pipes1 = rg_db::entities::pipeline::Entity::find()
        .filter(rg_db::entities::pipeline::Column::RepoId.eq(repo1_id))
        .filter(rg_db::entities::pipeline::Column::TriggerType.eq("pull_request"))
        .all(&db)
        .await
        .unwrap();
    pipes1.sort_by_key(|p| p.id);
    assert_eq!(pipes1.len(), 2, "ready_for_review must trigger a pipeline");
    let rfr_jobs = rg_db::ops::pipeline_ops::list_jobs_by_pipeline(&db, pipes1[1].id)
        .await
        .unwrap();
    assert_eq!(rfr_jobs.len(), 1);
    assert_eq!(rfr_jobs[0].name, "ci/check");
    assert_eq!(rfr_jobs[0].status, "pending");

    // Before the check passes, merge is still blocked.
    let merge_pending = client
        .post(format!("{repo1_url}/pulls/{pr1_num}/merge"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({ "strategy": "merge", "head_sha": c1_sha }))
        .send()
        .await
        .unwrap();
    assert_eq!(merge_pending.status(), 403);

    // Complete the `ready_for_review` check -> merge now succeeds.
    assert!(
        rg_db::ops::pipeline_ops::start_job_if_active(&db, rfr_jobs[0].id, None)
            .await
            .unwrap()
    );
    rg_db::ops::pipeline_ops::finish_embedded_job(
        &db,
        pipes1[1].id,
        rfr_jobs[0].stage_id,
        rfr_jobs[0].id,
        "success",
        Some(0),
        None,
        Some(chrono::Utc::now().naive_utc()),
    )
    .await
    .unwrap();

    let merge_ok = client
        .post(format!("{repo1_url}/pulls/{pr1_num}/merge"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({ "strategy": "merge", "head_sha": c1_sha }))
        .send()
        .await
        .unwrap();
    assert!(
        merge_ok.status().is_success(),
        "PR must merge after ready_for_review check passes: {} {}",
        merge_ok.status(),
        merge_ok.text().await.unwrap()
    );

    // --- Part 2: narrow `types: [opened]` (no `synchronize`) does not carry C1 pass to C2 ---
    let repo2_id = create_repo(&base, &jwt, "narrow-types").await;
    let repo2_url = format!("{base}/api/v1/repos/prchecks/narrow-types");
    let wf2 = "\
on:
  pull_request:
    types: [opened]
jobs:
  check:
    runs-on: ubuntu-latest
    steps:
      - run: echo ok
";
    assert!(client
        .post(format!("{repo2_url}/contents/.github/workflows/ci.yml"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({
            "content": wf2,
            "message": "add narrow workflow",
            "branch": "main",
        }))
        .send()
        .await
        .unwrap()
        .status()
        .is_success());
    drain_delivery_tracker(&tracker, "seed wf2").await;

    assert_eq!(
        client
            .post(format!("{repo2_url}/branches/protection"))
            .bearer_auth(&jwt)
            .json(&serde_json::json!({
                "branch_name": "main",
                "require_pr": true,
                "require_status_check": true,
                "required_status_checks": ["ci/check"],
            }))
            .send()
            .await
            .unwrap()
            .status(),
        201
    );
    assert!(client
        .post(format!("{repo2_url}/branches"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({ "name": "feat", "from": "main" }))
        .send()
        .await
        .unwrap()
        .status()
        .is_success());
    assert!(client
        .post(format!("{repo2_url}/contents/b1.txt"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({
            "content": "one\n",
            "message": "c1",
            "branch": "feat",
        }))
        .send()
        .await
        .unwrap()
        .status()
        .is_success());
    drain_delivery_tracker(&tracker, "push repo2 c1").await;

    let pr2 = client
        .post(format!("{repo2_url}/pulls"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({
            "title": "Narrow PR",
            "head": "feat",
            "base": "main",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(pr2.status(), 201);
    let pr2_num = pr2.json::<serde_json::Value>().await.unwrap()["number"]
        .as_i64()
        .unwrap();
    drain_delivery_tracker(&tracker, "open pr2").await;

    let pipes2 = rg_db::entities::pipeline::Entity::find()
        .filter(rg_db::entities::pipeline::Column::RepoId.eq(repo2_id))
        .filter(rg_db::entities::pipeline::Column::TriggerType.eq("pull_request"))
        .all(&db)
        .await
        .unwrap();
    assert_eq!(pipes2.len(), 1);
    let p2_jobs = rg_db::ops::pipeline_ops::list_jobs_by_pipeline(&db, pipes2[0].id)
        .await
        .unwrap();
    assert!(
        rg_db::ops::pipeline_ops::start_job_if_active(&db, p2_jobs[0].id, None)
            .await
            .unwrap()
    );
    rg_db::ops::pipeline_ops::finish_embedded_job(
        &db,
        pipes2[0].id,
        p2_jobs[0].stage_id,
        p2_jobs[0].id,
        "success",
        Some(0),
        None,
        Some(chrono::Utc::now().naive_utc()),
    )
    .await
    .unwrap();

    // Push C2: `synchronize` is excluded by `types: [opened]`, so no new pipeline is created.
    let c2 = client
        .post(format!("{repo2_url}/contents/b2.txt"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({
            "content": "two\n",
            "message": "c2",
            "branch": "feat",
        }))
        .send()
        .await
        .unwrap();
    assert!(c2.status().is_success());
    let c2_sha = c2.json::<serde_json::Value>().await.unwrap()["commit_sha"]
        .as_str()
        .unwrap()
        .to_owned();
    drain_delivery_tracker(&tracker, "push repo2 c2").await;

    let pipes2_after = rg_db::entities::pipeline::Entity::find()
        .filter(rg_db::entities::pipeline::Column::RepoId.eq(repo2_id))
        .filter(rg_db::entities::pipeline::Column::TriggerType.eq("pull_request"))
        .all(&db)
        .await
        .unwrap();
    assert_eq!(
        pipes2_after.len(),
        1,
        "synchronize must not trigger a workflow with types: [opened]"
    );

    let merge_c2 = client
        .post(format!("{repo2_url}/pulls/{pr2_num}/merge"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({ "strategy": "merge", "head_sha": c2_sha }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        merge_c2.status(),
        403,
        "passing check on C1 must never allow merging C2 when synchronize produced no pipeline"
    );

    server.abort();
}

/// Round 2 #4 and #5:
/// - In a repo with both `.github/workflows/opened.yml` (`pull_request.types: [opened]`)
///   and `.plombir-git-ci.yml` (`on: pull_request`):
///   1. Opening a draft PR triggers `opened/opened_job`.
///   2. Marking the draft PR ready for review (`ready_for_review`) triggers
///      NEITHER `opened.yml` NOR `.plombir-git-ci.yml` (#5).
///   3. Pushing a second commit (`synchronize`) filters out `opened.yml` and runs
///      the native `.plombir-git-ci.yml` job (`native_check`) in flat-script
///      mode (`steps == None`) while persisting `event_action == "synchronize"`.
///   4. Retrying that native pipeline replays the exact same native job
///      (`["native_check"]`, still `steps == None`) rather than switching to
///      `opened/opened_job` (#4).
///   5. Legacy rows without `job_context` still retry as before (`event_action == None`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn native_pipeline_retry_preserves_event_action_and_ready_for_review_skips_native_config() {
    use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};

    let (db, _db_dir) = setup_test_db().await;
    let repo_dir = tempfile::tempdir().unwrap();
    let ci_engine: Arc<dyn rg_core::ci::CiTrigger> = Arc::new(rg_ci::CiEngine::new());
    let mut state = build_test_app_state(db.clone(), repo_dir.path().to_path_buf());
    state.ci_engine = ci_engine;
    state.external_runners = true;
    let tracker = state.delivery_tracker.clone();

    let app = rg_http::create_router_for_test(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    wait_for_listener(&addr.to_string()).await;

    let (jwt, _) = register_full(&base, "natretry", "natretry@example.com").await;
    let repo_id = create_repo(&base, &jwt, "native-pr-repo").await;
    let repo_url = format!("{base}/api/v1/repos/natretry/native-pr-repo");
    let client = reqwest::Client::new();

    let wf_opened = "on:\n  pull_request:\n    types: [opened]\njobs:\n  opened_job:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo opened\n";
    let native_yml = "on: pull_request\nnative_check:\n  script:\n    - echo native\n";
    for (path, content) in [
        (".github/workflows/opened.yml", wf_opened),
        (".plombir-git-ci.yml", native_yml),
    ] {
        let resp = client
            .post(format!("{repo_url}/contents/{path}"))
            .bearer_auth(&jwt)
            .json(&serde_json::json!({
                "content": content,
                "message": format!("add {path}"),
                "branch": "main",
            }))
            .send()
            .await
            .unwrap();
        assert!(resp.status().is_success(), "{}", resp.text().await.unwrap());
    }
    drain_delivery_tracker(&tracker, "seed workflows and native config").await;

    assert!(client
        .post(format!("{repo_url}/branches"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({ "name": "feat", "from": "main" }))
        .send()
        .await
        .unwrap()
        .status()
        .is_success());
    assert!(client
        .post(format!("{repo_url}/contents/f1.txt"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({
            "content": "one\n",
            "message": "c1",
            "branch": "feat",
        }))
        .send()
        .await
        .unwrap()
        .status()
        .is_success());
    drain_delivery_tracker(&tracker, "push c1").await;

    let pr_pipelines = || {
        let db = db.clone();
        async move {
            let mut rows = rg_db::entities::pipeline::Entity::find()
                .filter(rg_db::entities::pipeline::Column::RepoId.eq(repo_id))
                .filter(rg_db::entities::pipeline::Column::TriggerType.eq("pull_request"))
                .all(&db)
                .await
                .unwrap();
            rows.sort_by_key(|p| p.id);
            rows
        }
    };

    // 1. Open draft PR -> `opened.yml` matches.
    let pr = client
        .post(format!("{repo_url}/pulls"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({
            "title": "Native PR",
            "head": "feat",
            "base": "main",
            "draft": true,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(pr.status(), 201, "{}", pr.text().await.unwrap());
    let pr_num = pr.json::<serde_json::Value>().await.unwrap()["number"]
        .as_i64()
        .unwrap();
    drain_delivery_tracker(&tracker, "open draft PR").await;

    let pipes = pr_pipelines().await;
    assert_eq!(pipes.len(), 1);
    let opened_jobs = rg_db::ops::pipeline_ops::list_jobs_by_pipeline(&db, pipes[0].id)
        .await
        .unwrap();
    let opened_names: Vec<&str> = opened_jobs.iter().map(|j| j.name.as_str()).collect();
    assert_eq!(opened_names, vec!["opened/opened_job"]);

    // 2. Round 2 #5: mark ready for review -> `ready_for_review` must NOT fall
    // through and start `.plombir-git-ci.yml`.
    let undraft = client
        .patch(format!("{repo_url}/pulls/{pr_num}"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({ "draft": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(undraft.status(), 200, "{}", undraft.text().await.unwrap());
    drain_delivery_tracker(&tracker, "undraft PR").await;

    let pipes_after_undraft = pr_pipelines().await;
    assert_eq!(
        pipes_after_undraft.len(),
        1,
        "ready_for_review must not trigger native .plombir-git-ci.yml"
    );

    // 3. Push C2 (`synchronize`) -> `opened.yml` skips, native `.plombir-git-ci.yml` runs.
    assert!(client
        .post(format!("{repo_url}/contents/f2.txt"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({
            "content": "two\n",
            "message": "c2",
            "branch": "feat",
        }))
        .send()
        .await
        .unwrap()
        .status()
        .is_success());
    drain_delivery_tracker(&tracker, "push c2").await;

    let pipes = pr_pipelines().await;
    assert_eq!(pipes.len(), 2);
    let sync_pipe_id = pipes[1].id;
    let sync_jobs = rg_db::ops::pipeline_ops::list_jobs_by_pipeline(&db, sync_pipe_id)
        .await
        .unwrap();
    let sync_names: Vec<&str> = sync_jobs.iter().map(|j| j.name.as_str()).collect();
    assert_eq!(sync_names, vec!["native_check"]);
    assert!(
        sync_jobs[0].steps.is_none(),
        "native job must stay in flat-script mode (steps == None)"
    );
    let sync_ctx: serde_json::Value =
        serde_json::from_str(sync_jobs[0].job_context.as_deref().unwrap()).unwrap();
    assert_eq!(sync_ctx["event_action"].as_str(), Some("synchronize"));

    // 4. Round 2 #4: retrying the native pipeline must keep the exact same
    // job set (`["native_check"]`) instead of switching to `opened/opened_job`.
    let retry = client
        .post(format!("{repo_url}/pipelines/{sync_pipe_id}/retry"))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(retry.status(), 201, "{}", retry.text().await.unwrap());
    let retried_id = retry.json::<serde_json::Value>().await.unwrap()["id"]
        .as_i64()
        .unwrap();
    let retried_jobs = rg_db::ops::pipeline_ops::list_jobs_by_pipeline(&db, retried_id)
        .await
        .unwrap();
    let retried_names: Vec<&str> = retried_jobs.iter().map(|j| j.name.as_str()).collect();
    assert_eq!(
        retried_names, sync_names,
        "retrying native synchronize pipeline must run the same native job, not Actions opened.yml"
    );
    assert!(retried_jobs[0].steps.is_none());

    // 5. Legacy compatibility: clearing `job_context` (simulating a pre-W28 row
    // with unknown action) still retries cleanly using the legacy `None` action.
    let mut legacy_job: rg_db::entities::pipeline_job::ActiveModel = sync_jobs[0].clone().into();
    legacy_job.job_context = Set(None);
    legacy_job.update(&db).await.unwrap();
    let legacy_retry = client
        .post(format!("{repo_url}/pipelines/{sync_pipe_id}/retry"))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(
        legacy_retry.status(),
        201,
        "legacy row without job_context must still retry: {}",
        legacy_retry.text().await.unwrap()
    );

    server.abort();
}
