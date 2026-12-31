//! Merge queue speculative merge-group CI regression coverage.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{Barrier, Notify};

use crate::common::{build_test_app_state, register_full, setup_test_db};

struct PendingMergeGroupCi;

impl rg_core::ci::CiTrigger for PendingMergeGroupCi {
    fn has_ci_config(&self, _repo_path: &std::path::Path, _commit_sha: &str) -> bool {
        true
    }

    /// Mirrors `has_ci_config`: this double has no workflow files to
    /// match an event against, so it answers the same for every event.
    fn has_workflow_for_event(&self, _query: rg_core::ci::WorkflowEventQuery<'_>) -> bool {
        true
    }

    fn trigger_pipeline<'a>(
        &'a self,
        params: rg_core::ci::TriggerPipelineParams<'a>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<i64>> + Send + 'a>> {
        Box::pin(async move {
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
        _params: rg_core::ci::ResumePipelineParams<'a>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
    }
}

/// Holds the first merge-group producer before it publishes a real graph. A
/// cancel and immediate re-enqueue can then complete in the gap, which proves
/// both halves of the ownership protocol without timing guesses.
struct DelayedMergeGroupCi {
    delay_first: AtomicBool,
    entered: Notify,
    release: Notify,
    graphs: Mutex<Vec<(String, i64, i64, i64)>>,
}

/// Holds both same-attempt producers after each has observed that no pipeline
/// exists. Releasing them together forces two complete graphs to be published;
/// the queue row's ownership CAS must elect one and retire the other.
struct ConcurrentMergeGroupCi {
    before_publication: Barrier,
    graphs: Mutex<Vec<(String, i64, i64, i64)>>,
}

impl ConcurrentMergeGroupCi {
    fn new() -> Self {
        Self {
            before_publication: Barrier::new(2),
            graphs: Mutex::new(Vec::new()),
        }
    }
}

impl rg_core::ci::CiTrigger for ConcurrentMergeGroupCi {
    fn has_ci_config(&self, _repo_path: &std::path::Path, _commit_sha: &str) -> bool {
        true
    }

    fn has_workflow_for_event(&self, _query: rg_core::ci::WorkflowEventQuery<'_>) -> bool {
        false
    }

    fn trigger_pipeline<'a>(
        &'a self,
        params: rg_core::ci::TriggerPipelineParams<'a>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<i64>> + Send + 'a>> {
        Box::pin(async move {
            self.before_publication.wait().await;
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
            self.graphs.lock().unwrap().push((
                params.commit_sha.to_string(),
                pipeline.id,
                stage.id,
                job.id,
            ));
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

impl DelayedMergeGroupCi {
    fn new() -> Self {
        Self {
            delay_first: AtomicBool::new(true),
            entered: Notify::new(),
            release: Notify::new(),
            graphs: Mutex::new(Vec::new()),
        }
    }
}

impl rg_core::ci::CiTrigger for DelayedMergeGroupCi {
    fn has_ci_config(&self, _repo_path: &std::path::Path, _commit_sha: &str) -> bool {
        true
    }

    fn has_workflow_for_event(&self, _query: rg_core::ci::WorkflowEventQuery<'_>) -> bool {
        // Keep PR-open CI out of this recorder: the barrier is specifically
        // between merge-group publication and queue-attempt ownership.
        false
    }

    fn trigger_pipeline<'a>(
        &'a self,
        params: rg_core::ci::TriggerPipelineParams<'a>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<i64>> + Send + 'a>> {
        let delay =
            params.trigger_type == "merge_group" && self.delay_first.swap(false, Ordering::SeqCst);
        Box::pin(async move {
            if delay {
                self.entered.notify_one();
                self.release.notified().await;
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
            self.graphs.lock().unwrap().push((
                params.commit_sha.to_string(),
                pipeline.id,
                stage.id,
                job.id,
            ));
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

/// What a merge of the pull request at `url`, its merge-queue or auto-merge
/// address, asks for: the head the server names now.
pub(super) async fn merge_of(url: &str, token: &str) -> serde_json::Value {
    let (pull, _) = url.rsplit_once('/').expect("a pull request route");
    let head = crate::common::head_of(pull, token).await;
    serde_json::json!({ "strategy": "merge", "head_sha": head })
}

/// A repository with `main`, a `feature` branch one commit ahead, and an open
/// PR between them — the state every merge-queue question starts from.
pub(crate) struct QueueFixture {
    pub(crate) db: rg_db::DatabaseConnection,
    pub(crate) base: String,
    pub(crate) token: String,
    pub(crate) repo_id: i64,
    pub(crate) pr_id: i64,
    pub(crate) bare: std::path::PathBuf,
    pub(crate) worktree: tempfile::TempDir,
    /// The state the server runs with, for what it does by itself.
    pub(crate) state: rg_http::AppState,
}

impl QueueFixture {
    async fn build(owner: &str, repo: &str) -> Self {
        Self::build_with_ci(owner, repo, Arc::new(PendingMergeGroupCi)).await
    }

    async fn build_with_ci(
        owner: &str,
        repo: &str,
        ci_engine: Arc<dyn rg_core::ci::CiTrigger>,
    ) -> Self {
        Self::build_on(owner, repo, &[], |state| state.ci_engine = ci_engine).await
    }

    /// The fixture with `files` on both branches, on a server that is set up
    /// some other way.
    pub(crate) async fn build_on(
        owner: &str,
        repo: &str,
        files: &[(&str, &str)],
        configure: impl FnOnce(&mut rg_http::AppState),
    ) -> Self {
        let (db, app_dir) = setup_test_db().await;
        let repo_root = app_dir.path().join("repos");
        std::fs::create_dir_all(&repo_root).unwrap();
        let mut state = build_test_app_state(db.clone(), repo_root.clone());
        configure(&mut state);
        let app = rg_http::create_router_for_test(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let base = format!("http://{addr}");
        tokio::spawn(async move {
            let _app_dir = app_dir;
            axum::serve(listener, app).await.unwrap();
        });
        crate::common::wait_for_listener(&addr).await;

        let (token, _) = register_full(&base, owner, &format!("{owner}@example.com")).await;
        let client = reqwest::Client::new();
        assert_eq!(
            client
                .post(format!("{base}/api/v1/repos"))
                .bearer_auth(&token)
                .json(&serde_json::json!({"name": repo, "is_private": true}))
                .send()
                .await
                .unwrap()
                .status(),
            201
        );

        let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
        let bare = repo_root.join(format!("{owner}/{repo}.git"));
        let worktree = tempfile::tempdir().unwrap();
        let worktree_path = worktree.path().to_path_buf();
        let worktree_arg = worktree_path.to_string_lossy().into_owned();
        git.run(&["init", "--initial-branch=main", &worktree_arg], None)
            .unwrap()
            .ensure_success()
            .unwrap();
        let bare_arg = bare.to_string_lossy().into_owned();
        std::fs::write(worktree_path.join("value.txt"), "base\n").unwrap();
        for (path, content) in files {
            let path = worktree_path.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        for args in [
            vec!["config", "user.name", "Queue Fixture"],
            vec!["config", "user.email", &format!("{owner}@example.com")],
            vec!["add", "."],
            vec!["commit", "-m", "base"],
            vec!["remote", "add", "origin", &bare_arg],
            vec!["push", "origin", "main"],
            vec!["checkout", "-b", "feature"],
        ] {
            git.run(&args, Some(&worktree_path))
                .unwrap()
                .ensure_success()
                .unwrap();
        }
        std::fs::write(worktree_path.join("value.txt"), "feature\n").unwrap();
        for args in [
            vec!["commit", "-am", "feature"],
            vec!["push", "origin", "feature"],
        ] {
            git.run(&args, Some(&worktree_path))
                .unwrap()
                .ensure_success()
                .unwrap();
        }

        let pr = client
            .post(format!("{base}/api/v1/repos/{owner}/{repo}/pulls"))
            .bearer_auth(&token)
            .json(&serde_json::json!({
                "title": "Queued change",
                "head": "feature",
                "base": "main"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(pr.status(), 201, "{}", pr.text().await.unwrap());
        let pr_id = pr.json::<serde_json::Value>().await.unwrap()["id"]
            .as_i64()
            .expect("the created pull request must carry its row id");

        let repo_id = rg_db::ops::repo_ops::find_personal_by_owner_and_name(
            &db,
            rg_db::ops::user_ops::find_by_username(&db, owner)
                .await
                .unwrap()
                .unwrap()
                .id,
            repo,
        )
        .await
        .unwrap()
        .unwrap()
        .id;

        Self {
            db,
            base,
            token,
            repo_id,
            pr_id,
            bare,
            worktree,
            state,
        }
    }

    pub(super) fn queue_url(&self, owner: &str, repo: &str) -> String {
        format!(
            "{}/api/v1/repos/{owner}/{repo}/pulls/1/merge-queue",
            self.base
        )
    }

    /// Looked up by PR rather than listed by repository: `list_by_repo` shows
    /// only `queued`/`running` rows, and half of what these tests assert is
    /// what a *finished* entry left behind.
    pub(crate) async fn entry(&self) -> rg_db::entities::merge_queue_entry::Model {
        rg_db::ops::merge_queue_ops::find_by_pr(&self.db, self.pr_id)
            .await
            .unwrap()
            .expect("the pull request must have a merge-queue entry")
    }

    async fn pipeline_status(&self, pipeline_id: i64) -> String {
        rg_db::ops::pipeline_ops::get_pipeline(&self.db, pipeline_id)
            .await
            .unwrap()
            .unwrap()
            .status
    }
}

/// card_47983926d756: the cancellation's compensations do not sit behind its
/// timeline write.
///
/// `merge_queue_ops::cancel` is a conditional write in its own transaction: by
/// the time it answers `Some`, the entry *is* `canceled` and nothing can reach
/// it again — a second `DELETE` reads a finished row and answers 404, and
/// `finish_entry` filters on `queued`/`running`. The two compensations that
/// follow are deliberately best-effort, but a `?` on the `pr_events` insert in
/// front of them made them conditional on bookkeeping: one locked database and
/// the merge-group pipeline kept handing jobs to real runners for a group
/// nobody will merge, with `refs/merge-queue/<id>` left on disk to fail every
/// later pass of a repository that declared `concurrency:` without
/// `cancel_in_progress`.
///
/// The table is dropped rather than the write mocked: the compensations under
/// test touch neither `pr_events` nor anything that reads it, so the fault
/// lands on exactly the statement this card is about.
#[tokio::test]
async fn a_cancellation_compensates_even_when_its_timeline_write_fails() {
    let fixture = QueueFixture::build("queue-compensate-owner", "compensated").await;
    let client = reqwest::Client::new();
    let queue_url = fixture.queue_url("queue-compensate-owner", "compensated");

    let queued = client
        .put(&queue_url)
        .bearer_auth(&fixture.token)
        .json(&merge_of(&queue_url, &fixture.token).await)
        .send()
        .await
        .unwrap();
    assert_eq!(queued.status(), 200, "{}", queued.text().await.unwrap());
    let entry = fixture.entry().await;
    let pipeline_id = entry
        .merge_group_pipeline_id
        .expect("the queue pass must own a merge-group pipeline for this test to mean anything");
    let group_ref = format!("refs/merge-queue/{}", entry.id);
    let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
    assert!(
        git.run(&["rev-parse", "--verify", &group_ref], Some(&fixture.bare))
            .unwrap()
            .success(),
        "non-vacuity: the queue pass must have published the ref whose cleanup is under test"
    );

    rg_db::sea_orm::ConnectionTrait::execute_unprepared(&fixture.db, "DROP TABLE pr_events;")
        .await
        .expect("break the timeline write the cancellation makes");

    let canceled = client
        .delete(&queue_url)
        .bearer_auth(&fixture.token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        canceled.status(),
        204,
        "a cancellation that has committed must not be reported as a failure because its \
         timeline row could not be written"
    );

    assert_eq!(fixture.entry().await.status, "canceled");
    assert_eq!(
        fixture.pipeline_status(pipeline_id).await,
        "canceled",
        "the merge-group pipeline is still handing jobs to runners for a group nobody will merge"
    );
    assert!(
        !git.run(&["rev-parse", "--verify", &group_ref], Some(&fixture.bare))
            .unwrap()
            .success(),
        "the merge-group ref outlived the entry that created it"
    );
}

/// Turning auto-merge on takes a pull request out of the queue, and that is a
/// cancellation like any other: its pipeline and its ref go, and it is told of.
#[tokio::test]
async fn auto_merge_cleans_up_after_the_queue_entry_it_takes_the_place_of() {
    let owner = "queue-to-auto-owner";
    let fixture = QueueFixture::build(owner, "to-auto").await;
    let queue_url = fixture.queue_url(owner, "to-auto");
    let queued = reqwest::Client::new()
        .put(&queue_url)
        .bearer_auth(&fixture.token)
        .json(&merge_of(&queue_url, &fixture.token).await)
        .send()
        .await
        .unwrap();
    assert_eq!(queued.status(), 200, "{}", queued.text().await.unwrap());
    let entry = fixture.entry().await;
    let pipeline_id = entry
        .merge_group_pipeline_id
        .expect("the queue pass must own a merge-group pipeline");
    let group_ref = format!("refs/merge-queue/{}", entry.id);
    let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
    let group_ref_is_there = || {
        git.run(&["rev-parse", "--verify", &group_ref], Some(&fixture.bare))
            .unwrap()
            .success()
    };
    assert!(group_ref_is_there(), "the queue pass publishes its group");

    let account = rg_db::ops::user_ops::find_by_username(&fixture.db, owner)
        .await
        .unwrap()
        .unwrap();
    let head = fixture.pull_request().await.head_sha;
    let enabled = rg_core::pull_request::enable_auto_merge(
        &fixture.db,
        &fixture.state.repo_root,
        fixture.repo_id,
        1,
        rg_core::pull_request::MergeStrategy::Merge,
        account.id,
        head.as_deref(),
    )
    .await
    .expect("enable auto-merge");
    assert!(enabled.auto_merge_enabled);

    assert_eq!(fixture.entry().await.status, "canceled");
    assert_eq!(fixture.pipeline_status(pipeline_id).await, "canceled");
    assert!(!group_ref_is_there(), "the ref outlived the entry");
    let told: Vec<_> = rg_db::ops::pr_event_ops::list_by_pr(&fixture.db, fixture.pr_id)
        .await
        .unwrap()
        .into_iter()
        .filter(|event| event.event_type == "merge_queue_canceled")
        .map(|event| event.actor_id)
        .collect();
    assert_eq!(told, [Some(account.id)]);
}

/// A merge-group pipeline outlives its reason when the PR's head moves under
/// it: the queue builds a new group commit and the old run keeps its jobs, which
/// real runners pick up and spend real minutes on for a merge nobody will make.
///
/// The count is the sharper half of the assertion. A cancel that fired but
/// triggered nothing new, or one that left both runs active, both satisfy "the
/// old one is canceled" — only "exactly one active pipeline on this entry" says
/// the queue is still doing its job (card_13d8ebde295b).
#[tokio::test]
async fn a_moved_head_cancels_the_merge_group_pipeline_it_left_behind() {
    let fixture = QueueFixture::build("queue-stale-owner", "stale").await;
    let client = reqwest::Client::new();
    let queue_url = fixture.queue_url("queue-stale-owner", "stale");

    let queued = client
        .put(&queue_url)
        .bearer_auth(&fixture.token)
        .json(&merge_of(&queue_url, &fixture.token).await)
        .send()
        .await
        .unwrap();
    assert_eq!(queued.status(), 200, "{}", queued.text().await.unwrap());
    let first = fixture.entry().await;
    let stale_pipeline = first
        .merge_group_pipeline_id
        .expect("the first pass must own a merge-group pipeline");

    // Move the PR's head the way a push to the branch would.
    let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
    let worktree_path = fixture.worktree.path();
    std::fs::write(worktree_path.join("value.txt"), "feature again\n").unwrap();
    for args in [
        vec!["commit", "-am", "feature again"],
        vec!["push", "origin", "feature"],
    ] {
        git.run(&args, Some(worktree_path))
            .unwrap()
            .ensure_success()
            .unwrap();
    }
    let moved_head = git
        .run(&["rev-parse", "refs/heads/feature"], Some(&fixture.bare))
        .unwrap()
        .stdout_str()
        .trim()
        .to_string();
    rg_core::pull_request::refresh_open_heads(
        &fixture.db,
        fixture.repo_id,
        "feature",
        Some(&moved_head),
        |_| std::future::ready(Ok(rg_core::pull_request::HeadConsent::Stands)),
    )
    .await
    .unwrap();

    let second = client
        .put(&queue_url)
        .bearer_auth(&fixture.token)
        .json(&merge_of(&queue_url, &fixture.token).await)
        .send()
        .await
        .unwrap();
    assert_eq!(second.status(), 200, "{}", second.text().await.unwrap());

    let rebuilt = fixture.entry().await;
    let fresh_pipeline = rebuilt
        .merge_group_pipeline_id
        .expect("the rebuilt group must own a pipeline");
    assert_ne!(
        fresh_pipeline, stale_pipeline,
        "the moved head must produce a new merge-group pipeline"
    );
    assert_eq!(
        fixture.pipeline_status(stale_pipeline).await,
        "canceled",
        "the merge-group pipeline for the head that moved is still burning runner time"
    );

    let active = rg_db::ops::pipeline_ops::find_active_pipelines_by_ref(
        &fixture.db,
        fixture.repo_id,
        &format!("refs/merge-queue/{}", rebuilt.id),
    )
    .await
    .unwrap();
    assert_eq!(
        active.iter().map(|p| p.id).collect::<Vec<_>>(),
        vec![fresh_pipeline],
        "the merge-group ref must carry exactly one active pipeline"
    );
}

/// Taking a PR out of the queue ends the question its merge-group pipeline was
/// asked. Before this, the entry went to `canceled` and the run it named kept
/// going — with nothing left in the system that would ever come back for it.
#[tokio::test]
async fn leaving_the_queue_cancels_the_merge_group_pipeline() {
    let fixture = QueueFixture::build("queue-leave-owner", "leave").await;
    let client = reqwest::Client::new();
    let queue_url = fixture.queue_url("queue-leave-owner", "leave");

    let queued = client
        .put(&queue_url)
        .bearer_auth(&fixture.token)
        .json(&merge_of(&queue_url, &fixture.token).await)
        .send()
        .await
        .unwrap();
    assert_eq!(queued.status(), 200, "{}", queued.text().await.unwrap());
    let pipeline_id = fixture
        .entry()
        .await
        .merge_group_pipeline_id
        .expect("the queued entry must own a merge-group pipeline");
    assert_eq!(
        fixture.pipeline_status(pipeline_id).await,
        "pending",
        "the fixture must leave a live pipeline for the cancel to act on"
    );

    let canceled = client
        .delete(&queue_url)
        .bearer_auth(&fixture.token)
        .send()
        .await
        .unwrap();
    assert!(
        canceled.status().is_success(),
        "{}",
        canceled.text().await.unwrap()
    );

    assert_eq!(fixture.entry().await.status, "canceled");
    assert_eq!(
        fixture.pipeline_status(pipeline_id).await,
        "canceled",
        "the merge-group pipeline outlived the queue entry that was waiting for it"
    );
}

/// Deleting a queued pull request ends its CI and its place in the queue, and only
/// deleting it does: whoever lost the right to while the request was under way has
/// changed nothing, and neither has a deletion that came after the queue took the pull
/// request for its merge.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_a_deletion_that_takes_place_ends_what_the_pull_request_has_running() {
    use rg_db::ops::{pipeline_ops, pr_event_ops, repo_collaborator_ops};
    use rg_db::sea_orm::{ConnectionTrait as _, NotSet, Set, TransactionTrait as _};

    let fixture = QueueFixture::build("queue-delete-owner", "deleted").await;
    let client = reqwest::Client::new();
    let queue_url = fixture.queue_url("queue-delete-owner", "deleted");
    let pull_url = queue_url.trim_end_matches("/merge-queue").to_string();
    let (eve, eve_id) = register_full(&fixture.base, "queue-eve", "queue-eve@example.com").await;
    let grant = rg_db::entities::repo_collaborator::ActiveModel {
        id: NotSet,
        repo_id: Set(fixture.repo_id),
        user_id: Set(eve_id),
        permission: Set("admin".to_string()),
        created_at: Set(chrono::Utc::now()),
    };
    repo_collaborator_ops::create(&fixture.db, grant)
        .await
        .unwrap();

    let queued = client
        .put(&queue_url)
        .bearer_auth(&fixture.token)
        .json(&merge_of(&queue_url, &fixture.token).await)
        .send()
        .await
        .unwrap();
    assert_eq!(queued.status(), 200, "{}", queued.text().await.unwrap());
    let entry = fixture.entry().await;
    let of_the_group = entry
        .merge_group_pipeline_id
        .expect("a merge-group pipeline");
    let of_the_pull = pipeline_ops::create_pipeline(
        &fixture.db,
        fixture.repo_id,
        &"a".repeat(40),
        "refs/pull/1/head",
        "pull_request",
        None,
    )
    .await
    .unwrap()
    .id;
    let group_ref = format!("refs/merge-queue/{}", entry.id);
    let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
    let has_ref = || {
        git.run(&["rev-parse", "--verify", &group_ref], Some(&fixture.bare))
            .unwrap()
            .success()
    };
    let events = async || {
        let events = pr_event_ops::list_by_pr(&fixture.db, fixture.pr_id).await;
        events.unwrap().len()
    };
    let told = events().await;
    let goes_on = async |status: &str, why: &str| {
        assert_eq!(fixture.entry().await.status, status, "{why}");
        for pipeline in [of_the_group, of_the_pull] {
            assert_eq!(fixture.pipeline_status(pipeline).await, "pending", "{why}");
        }
        assert!(has_ref(), "{why}");
        assert_eq!(events().await, told, "{why}");
    };
    let delete = |token: &str| client.delete(&pull_url).bearer_auth(token).send();

    // The request is past the gate when the right goes.
    let withdrawal = fixture.db.begin().await.unwrap();
    withdrawal
        .execute_unprepared(&format!(
            "UPDATE repo_collaborators SET permission = 'read' WHERE user_id = {eve_id}"
        ))
        .await
        .unwrap();
    let refused = tokio::spawn(delete(&eve));
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!refused.is_finished(), "it did not wait for its turn");
    withdrawal.commit().await.unwrap();
    let refused = refused.await.unwrap().unwrap();
    assert_eq!(refused.status(), 403, "{}", refused.text().await.unwrap());
    goes_on("queued", "after a refused deletion").await;

    let set_status = async |status: &str| {
        let update = format!("UPDATE merge_queue_entries SET status = '{status}'");
        fixture.db.execute_unprepared(&update).await.unwrap();
    };
    set_status("running").await;
    let late = delete(&fixture.token).await.unwrap();
    assert_eq!(late.status(), 409, "{}", late.text().await.unwrap());
    goes_on("running", "while the queue merges it").await;
    set_status("queued").await;

    let deleted = delete(&fixture.token).await.unwrap();
    assert_eq!(deleted.status(), 204, "{}", deleted.text().await.unwrap());
    for pipeline in [of_the_group, of_the_pull] {
        assert_eq!(fixture.pipeline_status(pipeline).await, "canceled");
    }
    assert!(!has_ref(), "the ref of its merge group is left");
}

/// The cancellation query cannot cancel a graph that has not been inserted
/// yet. The producer must therefore prove that the exact queue attempt it
/// started for still owns the result, and compensate only its own graph when a
/// cancel plus re-enqueue won the race.
#[tokio::test]
async fn a_delayed_merge_group_producer_cannot_publish_after_its_attempt_was_canceled() {
    let ci = Arc::new(DelayedMergeGroupCi::new());
    let fixture = QueueFixture::build_with_ci("queue-race-owner", "race", ci.clone()).await;
    let client = reqwest::Client::new();
    let queue_url = fixture.queue_url("queue-race-owner", "race");

    let old_request = tokio::spawn({
        let client = client.clone();
        let queue_url = queue_url.clone();
        let token = fixture.token.clone();
        async move {
            client
                .put(&queue_url)
                .bearer_auth(&token)
                .json(&merge_of(&queue_url, &token).await)
                .send()
                .await
                .unwrap()
        }
    });
    tokio::time::timeout(Duration::from_secs(30), ci.entered.notified())
        .await
        .expect("the first queue pass reached the CI publication barrier");

    let canceled = client
        .delete(&queue_url)
        .bearer_auth(&fixture.token)
        .send()
        .await
        .unwrap();
    assert!(
        canceled.status().is_success(),
        "{}",
        canceled.text().await.unwrap()
    );
    let canceled_entry = fixture.entry().await;
    assert_eq!(canceled_entry.status, "canceled");
    assert!(canceled_entry.merge_group_pipeline_id.is_none());
    let group_ref = format!("refs/merge-queue/{}", canceled_entry.id);
    let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
    assert!(
        !git.run(&["rev-parse", "--verify", &group_ref], Some(&fixture.bare))
            .unwrap()
            .success(),
        "the terminal attempt must own neither a pipeline nor a synthetic ref"
    );

    // Recycle the same row before the stale producer resumes. The attempt
    // number, not the row id, is what keeps its later write out of this run.
    let requeued = client
        .put(&queue_url)
        .bearer_auth(&fixture.token)
        .json(&merge_of(&queue_url, &fixture.token).await)
        .send()
        .await
        .unwrap();
    assert_eq!(requeued.status(), 200, "{}", requeued.text().await.unwrap());
    let current_entry = fixture.entry().await;
    assert_eq!(
        current_entry.attempt_number,
        canceled_entry.attempt_number + 1
    );
    let current_pipeline_id = current_entry
        .merge_group_pipeline_id
        .expect("the re-enqueued attempt must own its pipeline");
    let current_group_sha = current_entry
        .merge_group_sha
        .clone()
        .expect("the re-enqueued attempt must own its group commit");

    ci.release.notify_one();
    let old_response = tokio::time::timeout(Duration::from_secs(30), old_request)
        .await
        .expect("the delayed queue request drained")
        .expect("the delayed queue task did not panic");
    assert_eq!(
        old_response.status(),
        200,
        "{}",
        old_response.text().await.unwrap()
    );

    let graphs = ci.graphs.lock().unwrap().clone();
    assert_eq!(graphs.len(), 2, "one graph per queue attempt");
    let (_, stale_pipeline_id, stale_stage_id, stale_job_id) = graphs
        .iter()
        .find(|(_, pipeline_id, _, _)| *pipeline_id != current_pipeline_id)
        .cloned()
        .expect("the delayed producer's graph was recorded");
    assert_eq!(fixture.pipeline_status(stale_pipeline_id).await, "canceled");
    assert_eq!(
        rg_db::ops::pipeline_ops::get_stage_by_id(&fixture.db, stale_stage_id)
            .await
            .unwrap()
            .unwrap()
            .status,
        "canceled"
    );
    let stale_jobs =
        rg_db::ops::pipeline_ops::list_jobs_by_pipeline(&fixture.db, stale_pipeline_id)
            .await
            .unwrap();
    assert_eq!(stale_jobs.len(), 1);
    assert_eq!(stale_jobs[0].id, stale_job_id);
    assert_eq!(stale_jobs[0].status, "canceled");

    let final_entry = fixture.entry().await;
    assert_eq!(final_entry.attempt_number, current_entry.attempt_number);
    assert_eq!(
        final_entry.merge_group_pipeline_id,
        Some(current_pipeline_id)
    );
    assert_eq!(
        final_entry.merge_group_sha.as_deref(),
        Some(current_group_sha.as_str())
    );
    assert_eq!(
        fixture.pipeline_status(current_pipeline_id).await,
        "pending"
    );
    let ref_sha = git
        .run(&["rev-parse", "--verify", &group_ref], Some(&fixture.bare))
        .unwrap();
    ref_sha.ensure_success().unwrap();
    assert_eq!(ref_sha.stdout_str().trim(), current_group_sha);
    assert_eq!(
        rg_db::ops::pipeline_ops::find_active_pipelines_by_ref(
            &fixture.db,
            fixture.repo_id,
            &group_ref,
        )
        .await
        .unwrap()
        .into_iter()
        .map(|pipeline| pipeline.id)
        .collect::<Vec<_>>(),
        vec![current_pipeline_id],
        "stale cleanup must preserve the new attempt's ref and graph"
    );
}

/// Both requests cross the lookup boundary before either publishes its graph.
/// The queue entry must therefore act as the election point: one graph remains
/// pending and owned, while the other is canceled all the way through its job.
#[tokio::test]
async fn concurrent_queue_passes_keep_one_pipeline_for_the_same_attempt() {
    let ci = Arc::new(ConcurrentMergeGroupCi::new());
    let fixture = QueueFixture::build_with_ci("queue-dual-owner", "dual", ci.clone()).await;
    let client = reqwest::Client::new();
    let queue_url = fixture.queue_url("queue-dual-owner", "dual");

    let request = |client: reqwest::Client, token: String, queue_url: String| async move {
        client
            .put(&queue_url)
            .bearer_auth(&token)
            .json(&merge_of(&queue_url, &token).await)
            .send()
            .await
            .unwrap()
    };
    let (first, second) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(
            request(client.clone(), fixture.token.clone(), queue_url.clone()),
            request(client, fixture.token.clone(), queue_url)
        )
    })
    .await
    .expect("both same-attempt queue passes crossed and drained");
    assert_eq!(first.status(), 200, "{}", first.text().await.unwrap());
    assert_eq!(second.status(), 200, "{}", second.text().await.unwrap());

    let entry = fixture.entry().await;
    let winner_id = entry
        .merge_group_pipeline_id
        .expect("one pipeline must own the live queue attempt");
    let group_sha = entry
        .merge_group_sha
        .clone()
        .expect("the winning graph must own the deterministic merge commit");
    let graphs = ci.graphs.lock().unwrap().clone();
    assert_eq!(graphs.len(), 2, "the barrier must publish two full graphs");
    assert!(graphs.iter().all(|(sha, _, _, _)| sha == &group_sha));

    let (_, _, winner_stage_id, winner_job_id) = graphs
        .iter()
        .find(|(_, pipeline_id, _, _)| *pipeline_id == winner_id)
        .cloned()
        .expect("the queue row's pipeline must be one of the published graphs");
    let (_, loser_id, loser_stage_id, loser_job_id) = graphs
        .iter()
        .find(|(_, pipeline_id, _, _)| *pipeline_id != winner_id)
        .cloned()
        .expect("the other publication must be identifiable");

    for (kind, status) in [
        ("winning pipeline", fixture.pipeline_status(winner_id).await),
        (
            "winning stage",
            rg_db::ops::pipeline_ops::get_stage_by_id(&fixture.db, winner_stage_id)
                .await
                .unwrap()
                .unwrap()
                .status,
        ),
        (
            "winning job",
            rg_db::ops::pipeline_ops::get_job(&fixture.db, winner_job_id)
                .await
                .unwrap()
                .unwrap()
                .status,
        ),
    ] {
        assert_eq!(status, "pending", "{kind} must remain runnable");
    }
    for (kind, status) in [
        ("losing pipeline", fixture.pipeline_status(loser_id).await),
        (
            "losing stage",
            rg_db::ops::pipeline_ops::get_stage_by_id(&fixture.db, loser_stage_id)
                .await
                .unwrap()
                .unwrap()
                .status,
        ),
        (
            "losing job",
            rg_db::ops::pipeline_ops::get_job(&fixture.db, loser_job_id)
                .await
                .unwrap()
                .unwrap()
                .status,
        ),
    ] {
        assert_eq!(status, "canceled", "{kind} must be fully retired");
    }

    let group_ref = format!("refs/merge-queue/{}", entry.id);
    let active = rg_db::ops::pipeline_ops::find_active_pipelines_by_ref(
        &fixture.db,
        fixture.repo_id,
        &group_ref,
    )
    .await
    .unwrap();
    assert_eq!(
        active
            .iter()
            .map(|pipeline| pipeline.id)
            .collect::<Vec<_>>(),
        vec![winner_id],
        "the attempt must expose exactly its winning active graph"
    );
    let ref_sha = rg_git::cli_gateway::global_gateway()
        .as_ref()
        .unwrap()
        .run(&["rev-parse", "--verify", &group_ref], Some(&fixture.bare))
        .unwrap();
    ref_sha.ensure_success().unwrap();
    assert_eq!(ref_sha.stdout_str().trim(), group_sha);
}

#[tokio::test]
async fn queue_waits_for_speculative_merge_group_ci_before_updating_base() {
    let (db, app_dir) = setup_test_db().await;
    let repo_root = app_dir.path().join("repos");
    std::fs::create_dir_all(&repo_root).unwrap();
    let mut state = build_test_app_state(db.clone(), repo_root.clone());
    state.ci_engine = Arc::new(PendingMergeGroupCi);
    let app = rg_http::create_router_for_test(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let base = format!("http://{addr}");
    tokio::spawn(async move {
        let _app_dir = app_dir;
        axum::serve(listener, app).await.unwrap();
    });
    crate::common::wait_for_listener(&addr).await;

    let (token, _) = register_full(&base, "queue-ci-owner", "queue-ci@example.com").await;
    let created = reqwest::Client::new()
        .post(format!("{base}/api/v1/repos"))
        .bearer_auth(&token)
        .json(&serde_json::json!({"name": "speculative", "is_private": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 201);

    let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
    let bare = repo_root.join("queue-ci-owner/speculative.git");
    let worktree = tempfile::tempdir().unwrap();
    let worktree_path = worktree.path();
    let worktree_arg = worktree_path.to_string_lossy();
    git.run(&["init", "--initial-branch=main", &worktree_arg], None)
        .unwrap()
        .ensure_success()
        .unwrap();
    git.run(&["config", "user.name", "Queue CI"], Some(worktree_path))
        .unwrap()
        .ensure_success()
        .unwrap();
    git.run(
        &["config", "user.email", "queue-ci@example.com"],
        Some(worktree_path),
    )
    .unwrap()
    .ensure_success()
    .unwrap();
    std::fs::write(worktree_path.join("value.txt"), "base\n").unwrap();
    git.run(&["add", "."], Some(worktree_path))
        .unwrap()
        .ensure_success()
        .unwrap();
    git.run(&["commit", "-m", "base"], Some(worktree_path))
        .unwrap()
        .ensure_success()
        .unwrap();
    let bare_arg = bare.to_string_lossy();
    git.run(&["remote", "add", "origin", &bare_arg], Some(worktree_path))
        .unwrap()
        .ensure_success()
        .unwrap();
    git.run(&["push", "origin", "main"], Some(worktree_path))
        .unwrap()
        .ensure_success()
        .unwrap();
    git.run(&["checkout", "-b", "feature"], Some(worktree_path))
        .unwrap()
        .ensure_success()
        .unwrap();
    std::fs::write(worktree_path.join("value.txt"), "feature\n").unwrap();
    git.run(&["commit", "-am", "feature"], Some(worktree_path))
        .unwrap()
        .ensure_success()
        .unwrap();
    git.run(&["push", "origin", "feature"], Some(worktree_path))
        .unwrap()
        .ensure_success()
        .unwrap();
    let base_before = git
        .run(&["rev-parse", "refs/heads/main"], Some(&bare))
        .unwrap()
        .stdout_str()
        .trim()
        .to_string();

    let client = reqwest::Client::new();
    let pr = client
        .post(format!(
            "{base}/api/v1/repos/queue-ci-owner/speculative/pulls"
        ))
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "title": "Speculative merge",
            "head": "feature",
            "base": "main"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(pr.status(), 201, "{}", pr.text().await.unwrap());

    let queue_url = format!("{base}/api/v1/repos/queue-ci-owner/speculative/pulls/1/merge-queue");
    let queued = client
        .put(&queue_url)
        .bearer_auth(&token)
        .json(&merge_of(&queue_url, &token).await)
        .send()
        .await
        .unwrap();
    assert_eq!(queued.status(), 200, "{}", queued.text().await.unwrap());
    let queued = rg_db::ops::merge_queue_ops::list_by_repo(
        &db,
        rg_db::ops::repo_ops::find_personal_by_owner_and_name(
            &db,
            rg_db::ops::user_ops::find_by_username(&db, "queue-ci-owner")
                .await
                .unwrap()
                .unwrap()
                .id,
            "speculative",
        )
        .await
        .unwrap()
        .unwrap()
        .id,
    )
    .await
    .unwrap()
    .remove(0);
    assert!(queued.merge_group_sha.is_some());
    let pipeline_id = queued.merge_group_pipeline_id.unwrap();
    assert_eq!(
        git.run(&["rev-parse", "refs/heads/main"], Some(&bare))
            .unwrap()
            .stdout_str()
            .trim(),
        base_before
    );

    rg_db::ops::pipeline_ops::update_pipeline_status(
        &db,
        pipeline_id,
        "success",
        None,
        Some(chrono::Utc::now().naive_utc()),
    )
    .await
    .unwrap();
    let processed = client
        .put(&queue_url)
        .bearer_auth(&token)
        .json(&merge_of(&queue_url, &token).await)
        .send()
        .await
        .unwrap();
    assert_eq!(
        processed.status(),
        200,
        "{}",
        processed.text().await.unwrap()
    );
    let pr = client
        .get(format!(
            "{base}/api/v1/repos/queue-ci-owner/speculative/pulls/1"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    assert_eq!(pr["state"], "merged");
    assert_ne!(
        git.run(&["rev-parse", "refs/heads/main"], Some(&bare))
            .unwrap()
            .stdout_str()
            .trim(),
        base_before
    );
}

/// card_55282a865b8e: the merge-group pipeline is created before the row that
/// owns it, so a failed `set_merge_group` left the entry owning nothing — and
/// because the reuse branch recognises a group only by the SHAs on that row,
/// every later pass built another group commit and triggered another pipeline
/// while the PR waited forever. `clear_merge_group` reproduces exactly the state
/// the failed write leaves behind, and two passes must still leave one pipeline.
#[tokio::test]
async fn a_queue_pass_adopts_the_merge_group_pipeline_instead_of_triggering_another() {
    let (db, app_dir) = setup_test_db().await;
    let repo_root = app_dir.path().join("repos");
    std::fs::create_dir_all(&repo_root).unwrap();
    let mut state = build_test_app_state(db.clone(), repo_root.clone());
    state.ci_engine = Arc::new(PendingMergeGroupCi);
    let app = rg_http::create_router_for_test(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let base = format!("http://{addr}");
    tokio::spawn(async move {
        let _app_dir = app_dir;
        axum::serve(listener, app).await.unwrap();
    });
    crate::common::wait_for_listener(&addr).await;

    let (token, _) = register_full(&base, "queue-adopt-owner", "queue-adopt@example.com").await;
    let client = reqwest::Client::new();
    assert_eq!(
        client
            .post(format!("{base}/api/v1/repos"))
            .bearer_auth(&token)
            .json(&serde_json::json!({"name": "adopt", "is_private": true}))
            .send()
            .await
            .unwrap()
            .status(),
        201
    );

    let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
    let bare = repo_root.join("queue-adopt-owner/adopt.git");
    let worktree = tempfile::tempdir().unwrap();
    let worktree_path = worktree.path();
    let worktree_arg = worktree_path.to_string_lossy();
    for args in [
        vec!["init", "--initial-branch=main", &worktree_arg],
        vec!["-C", &worktree_arg, "config", "user.name", "Queue Adopt"],
        vec![
            "-C",
            &worktree_arg,
            "config",
            "user.email",
            "queue-adopt@example.com",
        ],
    ] {
        git.run(&args, None).unwrap().ensure_success().unwrap();
    }
    std::fs::write(worktree_path.join("value.txt"), "base\n").unwrap();
    let bare_arg = bare.to_string_lossy();
    for args in [
        vec!["add", "."],
        vec!["commit", "-m", "base"],
        vec!["remote", "add", "origin", &bare_arg],
        vec!["push", "origin", "main"],
        vec!["checkout", "-b", "feature"],
    ] {
        git.run(&args, Some(worktree_path))
            .unwrap()
            .ensure_success()
            .unwrap();
    }
    std::fs::write(worktree_path.join("value.txt"), "feature\n").unwrap();
    for args in [
        vec!["commit", "-am", "feature"],
        vec!["push", "origin", "feature"],
    ] {
        git.run(&args, Some(worktree_path))
            .unwrap()
            .ensure_success()
            .unwrap();
    }

    assert_eq!(
        client
            .post(format!("{base}/api/v1/repos/queue-adopt-owner/adopt/pulls"))
            .bearer_auth(&token)
            .json(&serde_json::json!({
                "title": "Adopted merge group",
                "head": "feature",
                "base": "main"
            }))
            .send()
            .await
            .unwrap()
            .status(),
        201
    );

    let repo_id = rg_db::ops::repo_ops::find_personal_by_owner_and_name(
        &db,
        rg_db::ops::user_ops::find_by_username(&db, "queue-adopt-owner")
            .await
            .unwrap()
            .unwrap()
            .id,
        "adopt",
    )
    .await
    .unwrap()
    .unwrap()
    .id;

    // Enqueue without running the queue, then move the entry an hour into the
    // past: the group commit's date is pinned to `created_at`, so a wall-clock
    // date is now distinguishable from the pinned one instead of landing in the
    // same second as it would if the entry were fresh.
    let pr_id = rg_db::ops::pull_request_ops::find_by_repo_and_number(&db, repo_id, 1)
        .await
        .unwrap()
        .unwrap()
        .id;
    let owner_id = rg_db::ops::user_ops::find_by_username(&db, "queue-adopt-owner")
        .await
        .unwrap()
        .unwrap()
        .id;
    let entry = rg_db::ops::merge_queue_ops::enqueue(&db, repo_id, pr_id, owner_id, "merge")
        .await
        .unwrap()
        .expect("the fixture repository and pull request remain live");
    let enqueued_at = chrono::Utc::now() - chrono::Duration::hours(1);
    let mut backdated: rg_db::entities::merge_queue_entry::ActiveModel = entry.into();
    backdated.created_at = sea_orm::Set(enqueued_at);
    sea_orm::ActiveModelTrait::update(backdated, &db)
        .await
        .unwrap();

    let queue_url = format!("{base}/api/v1/repos/queue-adopt-owner/adopt/pulls/1/merge-queue");
    assert_eq!(
        client
            .put(&queue_url)
            .bearer_auth(&token)
            .json(&merge_of(&queue_url, &token).await)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );

    let queued = rg_db::ops::merge_queue_ops::list_by_repo(&db, repo_id)
        .await
        .unwrap()
        .remove(0);
    let group_sha = queued
        .merge_group_sha
        .clone()
        .expect("the first pass must have built a merge group");
    let pipeline_id = queued
        .merge_group_pipeline_id
        .expect("the first pass must have triggered a merge-group pipeline");
    // Opening the PR triggers a `pull_request` pipeline of its own, so only the
    // merge-group ones are the queue's doing.
    let merge_group_pipelines = |db: sea_orm::DatabaseConnection| async move {
        rg_db::ops::pipeline_ops::list_pipelines_by_repo_paginated(&db, repo_id, 0, 100)
            .await
            .unwrap()
            .0
            .into_iter()
            .filter(|pipeline| pipeline.trigger_type == "merge_group")
            .map(|pipeline| pipeline.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(merge_group_pipelines(db.clone()).await, vec![pipeline_id]);

    // The commit date is what makes the group SHA reproducible, and it must come
    // from the entry, not from the clock.
    assert_eq!(
        git.run(&["show", "-s", "--format=%ct", &group_sha], Some(&bare))
            .unwrap()
            .stdout_str()
            .trim(),
        enqueued_at.timestamp().to_string(),
        "the group commit must be dated by the queue entry, or its SHA drifts on every pass"
    );

    // The state a failed `set_merge_group` leaves: the pipeline is running, the
    // row that pointed at it is gone.
    rg_db::ops::merge_queue_ops::clear_merge_group(&db, queued.id, queued.attempt_number)
        .await
        .unwrap();

    let second = client
        .put(&queue_url)
        .bearer_auth(&token)
        .json(&merge_of(&queue_url, &token).await)
        .send()
        .await
        .unwrap();
    assert_eq!(second.status(), 200);
    let second: serde_json::Value = second.json().await.unwrap();

    assert_eq!(
        merge_group_pipelines(db.clone()).await,
        vec![pipeline_id],
        "the second pass must adopt the merge-group pipeline, not trigger another one"
    );

    let entry = rg_db::ops::merge_queue_ops::find_by_pr(&db, queued.pr_id)
        .await
        .unwrap()
        .expect("the entry must still be there");
    assert_eq!(
        entry.merge_group_pipeline_id,
        Some(pipeline_id),
        "the entry must own the pipeline that already exists"
    );
    assert_eq!(
        entry.merge_group_sha.as_deref(),
        Some(group_sha.as_str()),
        "the group commit must be rebuilt byte-identically, or nothing can find its pipeline"
    );
    assert_eq!(
        entry.status, "queued",
        "the PR is still waiting for CI, not failed"
    );
    assert_eq!(
        second["process"]["waiting_reason"],
        serde_json::json!(format!("merge-group pipeline #{pipeline_id} is pending")),
        "the queue must name the pipeline it is actually waiting for"
    );
}

/// A merge-queue failure must persist the reason a PR can no longer merge.
/// A deleted head branch is now detected before the gix merge path, so the
/// stored answer must name that missing branch rather than a later git failure.
#[tokio::test]
async fn a_failed_merge_persists_the_missing_head_branch_reason() {
    let (db, app_dir) = setup_test_db().await;
    let repo_root = app_dir.path().join("repos");
    std::fs::create_dir_all(&repo_root).unwrap();
    let mut state = build_test_app_state(db.clone(), repo_root.clone());
    state.ci_engine = Arc::new(PendingMergeGroupCi);
    let app = rg_http::create_router_for_test(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let base = format!("http://{addr}");
    tokio::spawn(async move {
        let _app_dir = app_dir;
        axum::serve(listener, app).await.unwrap();
    });
    crate::common::wait_for_listener(&addr).await;

    let (token, _) = register_full(&base, "queue-fail-owner", "queue-fail@example.com").await;
    let client = reqwest::Client::new();
    assert_eq!(
        client
            .post(format!("{base}/api/v1/repos"))
            .bearer_auth(&token)
            .json(&serde_json::json!({"name": "flatten", "is_private": true}))
            .send()
            .await
            .unwrap()
            .status(),
        201
    );

    let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
    let bare = repo_root.join("queue-fail-owner/flatten.git");
    let worktree = tempfile::tempdir().unwrap();
    let worktree_path = worktree.path();
    let worktree_arg = worktree_path.to_string_lossy();
    for args in [
        vec!["init", "--initial-branch=main", &worktree_arg],
        vec!["-C", &worktree_arg, "config", "user.name", "Queue Fail"],
        vec![
            "-C",
            &worktree_arg,
            "config",
            "user.email",
            "queue-fail@example.com",
        ],
    ] {
        git.run(&args, None).unwrap().ensure_success().unwrap();
    }
    std::fs::write(worktree_path.join("value.txt"), "base\n").unwrap();
    let bare_arg = bare.to_string_lossy();
    for args in [
        vec!["add", "."],
        vec!["commit", "-m", "base"],
        vec!["remote", "add", "origin", &bare_arg],
        vec!["push", "origin", "main"],
        vec!["checkout", "-b", "feature"],
    ] {
        git.run(&args, Some(worktree_path))
            .unwrap()
            .ensure_success()
            .unwrap();
    }
    std::fs::write(worktree_path.join("value.txt"), "feature\n").unwrap();
    for args in [
        vec!["commit", "-am", "feature"],
        vec!["push", "origin", "feature"],
    ] {
        git.run(&args, Some(worktree_path))
            .unwrap()
            .ensure_success()
            .unwrap();
    }

    assert_eq!(
        client
            .post(format!(
                "{base}/api/v1/repos/queue-fail-owner/flatten/pulls"
            ))
            .bearer_auth(&token)
            .json(&serde_json::json!({
                "title": "Doomed merge",
                "head": "feature",
                "base": "main"
            }))
            .send()
            .await
            .unwrap()
            .status(),
        201
    );

    let queue_url = format!("{base}/api/v1/repos/queue-fail-owner/flatten/pulls/1/merge-queue");
    assert_eq!(
        client
            .put(&queue_url)
            .bearer_auth(&token)
            .json(&merge_of(&queue_url, &token).await)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );

    let repo_id = rg_db::ops::repo_ops::find_personal_by_owner_and_name(
        &db,
        rg_db::ops::user_ops::find_by_username(&db, "queue-fail-owner")
            .await
            .unwrap()
            .unwrap()
            .id,
        "flatten",
    )
    .await
    .unwrap()
    .unwrap()
    .id;
    let queued = rg_db::ops::merge_queue_ops::list_by_repo(&db, repo_id)
        .await
        .unwrap()
        .remove(0);
    rg_db::ops::pipeline_ops::update_pipeline_status(
        &db,
        queued.merge_group_pipeline_id.unwrap(),
        "success",
        None,
        Some(chrono::Utc::now().naive_utc()),
    )
    .await
    .unwrap();

    // Drop the branch the merge will need. The merge-group CI step only reads
    // the base ref and the stored head SHA, so it still reports Ready; the
    // merge itself must then persist the early head-branch validation failure.
    git.run(&["update-ref", "-d", "refs/heads/feature"], Some(&bare))
        .unwrap()
        .ensure_success()
        .unwrap();

    assert_eq!(
        client
            .put(&queue_url)
            .bearer_auth(&token)
            .json(&merge_of(&queue_url, &token).await)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );

    // `list_by_repo` only returns queued/running entries, so a finished one has
    // to be looked up by PR.
    let entry = rg_db::ops::merge_queue_ops::find_by_pr(&db, queued.pr_id)
        .await
        .unwrap()
        .expect("the queue entry must still be there");
    assert_eq!(entry.status, "failed", "the merge was expected to fail");
    let reason = entry
        .failure_reason
        .expect("a failed entry must carry a reason");
    assert!(
        reason.contains("pull request head branch 'feature' no longer exists"),
        "the persisted reason must name the deleted head branch: {reason}"
    );
}

mod fork_approval_at_enqueue_tests {
    use super::*;
    use sea_orm::{ActiveModelTrait, EntityTrait, Set};

    /// Only merge-group CI exists, so opening the fixture PR creates no pipeline.
    struct MergeGroupOnlyCi;

    impl rg_core::ci::CiTrigger for MergeGroupOnlyCi {
        fn has_ci_config(&self, _path: &std::path::Path, _sha: &str) -> bool {
            true
        }

        fn has_workflow_for_event(&self, query: rg_core::ci::WorkflowEventQuery<'_>) -> bool {
            query.event == "merge_group"
        }

        fn trigger_pipeline<'a>(
            &'a self,
            params: rg_core::ci::TriggerPipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<i64>> + Send + 'a>>
        {
            assert_eq!(params.trigger_type, "merge_group");
            PendingMergeGroupCi.trigger_pipeline(params)
        }

        fn resume_pipeline<'a>(
            &'a self,
            params: rg_core::ci::ResumePipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + 'a>>
        {
            PendingMergeGroupCi.resume_pipeline(params)
        }
    }

    #[tokio::test]
    async fn neither_a_human_nor_a_bot_token_approves_fork_ci_by_enqueueing() {
        use rg_db::entities::{pull_request, repo_collaborator};
        use rg_db::ops::{repo_ops, user_ops};

        for as_bot in [false, true] {
            let f =
                QueueFixture::build_with_ci("queueowner", "base", Arc::new(MergeGroupOnlyCi)).await;
            let repository = repo_ops::find_by_id(&f.db, f.repo_id)
                .await
                .unwrap()
                .unwrap();
            let forker = user_ops::create_user(
                &f.db,
                "forkauthor",
                "forkauthor@example.test",
                "unused",
                "Fork author",
            )
            .await
            .unwrap();
            let repo_root = f.bare.parent().unwrap().parent().unwrap();
            let fork = rg_core::repo::service::fork_repo(
                &f.db,
                forker.id,
                None,
                None,
                "queueowner",
                &repository,
                &rg_core::blob_storage::LocalBlobStorage::new(repo_root),
                repo_root,
                &Default::default(),
            )
            .await
            .unwrap();
            let mut pr: pull_request::ActiveModel = pull_request::Entity::find_by_id(f.pr_id)
                .one(&f.db)
                .await
                .unwrap()
                .unwrap()
                .into();
            pr.head_repo_id = Set(Some(fork.repo.id));
            pr.author_id = Set(forker.id);
            let pr = pr.update(&f.db).await.unwrap();
            assert!(pr.ci_approved_sha.is_none());

            let token = if as_bot {
                let bot = rg_core::user::bots::create_bot(
                    &f.db,
                    rg_core::user::service::LdapDirectories {
                        encryption_key: crate::common::TEST_ENCRYPTION_KEY,
                        transport_policy: &Default::default(),
                    },
                    repository.owner_id,
                    "queuebot",
                    None,
                )
                .await
                .unwrap();
                for repo_id in [f.repo_id, fork.repo.id] {
                    rg_db::ops::repo_collaborator_ops::create(
                        &f.db,
                        repo_collaborator::ActiveModel {
                            repo_id: Set(repo_id),
                            user_id: Set(bot.id),
                            permission: Set("write".to_string()),
                            created_at: Set(chrono::Utc::now()),
                            ..Default::default()
                        },
                    )
                    .await
                    .unwrap();
                }
                rg_core::auth::access_token::issue(
                    &f.db,
                    rg_core::auth::access_token::NewAccessToken {
                        user_id: bot.id,
                        name: "queue".to_string(),
                        scopes: "repo".to_string(),
                        expires_at: None,
                        repository_ids: Some(vec![f.repo_id, fork.repo.id]),
                        mcp_tools: None,
                        deny_protected_merge: false,
                        write_ref_prefix: None,
                        allow_git: false,
                        agent_run_attempt_id: None,
                    },
                )
                .await
                .unwrap()
                .raw
            } else {
                f.token.clone()
            };
            let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
            let before = git
                .run(&["rev-parse", "refs/heads/main"], Some(&f.bare))
                .unwrap();
            before.ensure_success().unwrap();
            let queue_url = f.queue_url("queueowner", "base");
            let response = reqwest::Client::new()
                .put(&queue_url)
                .bearer_auth(token)
                .json(&merge_of(&queue_url, &f.token).await)
                .send()
                .await
                .unwrap();
            let status = response.status();
            let body: serde_json::Value = response.json().await.unwrap();
            assert_eq!(status, 200, "bot={as_bot}: {body}");
            assert_eq!(body["process"]["failed"], serde_json::json!([f.pr_id]));
            let entry = f.entry().await;
            assert_eq!(entry.status, "failed");
            assert!(entry
                .failure_reason
                .as_deref()
                .unwrap()
                .contains("needs CI approval"));
            let (pipelines, _) =
                rg_db::ops::pipeline_ops::list_pipelines_by_repo_paginated(&f.db, f.repo_id, 0, 50)
                    .await
                    .unwrap();
            assert!(
                pipelines.is_empty(),
                "bot={as_bot}: unapproved fork launched base CI"
            );
            let after = git
                .run(&["rev-parse", "refs/heads/main"], Some(&f.bare))
                .unwrap();
            after.ensure_success().unwrap();
            assert_eq!(after.stdout_str(), before.stdout_str());
            let current = pull_request::Entity::find_by_id(f.pr_id)
                .one(&f.db)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(current.state, "open");
            assert!(current.ci_approved_sha.is_none());
        }
    }
}

#[tokio::test]
async fn rejected_auto_merge_enable_does_not_leave_an_armed_request() {
    use sea_orm::EntityTrait;
    let f = QueueFixture::build("autofailure", "base").await;
    let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
    let path = f.worktree.path();
    git.run(&["checkout", "main"], Some(path))
        .unwrap()
        .ensure_success()
        .unwrap();
    std::fs::write(path.join("value.txt"), "conflicting base\n").unwrap();
    for args in [
        vec!["commit", "-am", "base conflict"],
        vec!["push", "origin", "main"],
    ] {
        git.run(&args, Some(path))
            .unwrap()
            .ensure_success()
            .unwrap();
    }
    let url = format!(
        "{}/api/v1/repos/autofailure/base/pulls/1/auto-merge",
        f.base
    );
    let response = reqwest::Client::new()
        .put(&url)
        .bearer_auth(&f.token)
        .json(&merge_of(&url, &f.token).await)
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.text().await.unwrap();
    assert_eq!(status, 409, "{body}");
    let current = rg_db::entities::pull_request::Entity::find_by_id(f.pr_id)
        .one(&f.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.state, "open");
    assert!(!current.auto_merge_enabled);
    assert!(current.auto_merge_strategy.is_none());
    assert!(current.auto_merge_enabled_by_id.is_none());
    assert!(current.auto_merge_enabled_at.is_none());
    let events = rg_db::ops::pr_event_ops::list_by_pr(&f.db, f.pr_id)
        .await
        .unwrap();
    let canceled: Vec<_> = events
        .iter()
        .filter(|e| e.event_type == "auto_merge_disabled")
        .collect();
    assert_eq!(canceled.len(), 1);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&canceled[0].metadata).unwrap()["reason"],
        "enable_failed"
    );
}

/// card_8b3d6710eaa7: the queue is looked at when something happens to it. An
/// entry that is taken out is such a thing for the one behind it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_next_entry_moves_up_when_the_one_before_it_goes() {
    let queued = |id: i64, fixture: &QueueFixture| {
        let db = fixture.db.clone();
        async move {
            rg_db::ops::merge_queue_ops::find_by_pr(&db, id)
                .await
                .unwrap()
                .expect("the second entry")
        }
    };
    for (case, how) in ["canceled", "closed", "draft", "deleted"]
        .into_iter()
        .enumerate()
    {
        let owner = format!("queue-next-{case}");
        let fixture = QueueFixture::build(&owner, "next").await;
        let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
        let worktree = fixture.worktree.path();
        let run = |args: &[&str]| {
            git.run(args, Some(worktree))
                .unwrap()
                .ensure_success()
                .unwrap();
        };
        run(&["checkout", "-q", "-b", "second", "main"]);
        std::fs::write(worktree.join("second.txt"), "second\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-q", "-m", "second"]);
        run(&["push", "-q", "origin", "second"]);
        let client = reqwest::Client::new();
        let pulls = format!("{}/api/v1/repos/{owner}/next/pulls", fixture.base);
        let second: serde_json::Value = client
            .post(&pulls)
            .bearer_auth(&fixture.token)
            .json(&serde_json::json!({ "title": "Next", "head": "second", "base": "main" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let second = second["id"].as_i64().expect("the second pull request");
        for number in [1, 2] {
            let url = format!("{pulls}/{number}/merge-queue");
            let answer = client
                .put(&url)
                .bearer_auth(&fixture.token)
                .json(&merge_of(&url, &fixture.token).await)
                .send()
                .await
                .unwrap();
            assert_eq!(answer.status(), 200, "{}", answer.text().await.unwrap());
        }
        assert!(fixture.entry().await.merge_group_pipeline_id.is_some());
        assert_eq!(
            queued(second, &fixture).await.merge_group_pipeline_id,
            None,
            "{how}: the second one waits for its turn"
        );

        let first = format!("{pulls}/1");
        let request = match how {
            "canceled" => client.delete(format!("{first}/merge-queue")),
            "closed" => client
                .patch(&first)
                .json(&serde_json::json!({ "state": "closed" })),
            "draft" => client
                .patch(&first)
                .json(&serde_json::json!({ "draft": true })),
            _ => client.delete(&first),
        };
        let answer = request.bearer_auth(&fixture.token).send().await.unwrap();
        assert!(
            answer.status().is_success(),
            "{how}: {}",
            answer.text().await.unwrap()
        );

        tokio::time::timeout(Duration::from_secs(20), async {
            while queued(second, &fixture)
                .await
                .merge_group_pipeline_id
                .is_none()
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{how}: nobody looked at the queue"));
    }
}

/// card_06fdac5d9131: whoever cancels the pipeline of a merge group ends the
/// attempt, and the queue finds that out then, not on its next regular pass.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_canceled_merge_group_pipeline_wakes_its_queue() {
    let (owner, repo) = ("queue-pipe-cancel", "woken");
    let fixture = QueueFixture::build(owner, repo).await;
    let client = reqwest::Client::new();
    let url = fixture.queue_url(owner, repo);
    let queued = client
        .put(&url)
        .bearer_auth(&fixture.token)
        .json(&merge_of(&url, &fixture.token).await)
        .send()
        .await
        .unwrap();
    assert_eq!(queued.status(), 200, "{}", queued.text().await.unwrap());
    let pipeline_id = fixture
        .entry()
        .await
        .merge_group_pipeline_id
        .expect("the entry waits for its pipeline");

    let canceled = client
        .post(format!(
            "{}/api/v1/repos/{owner}/{repo}/pipelines/{pipeline_id}/cancel",
            fixture.base
        ))
        .bearer_auth(&fixture.token)
        .send()
        .await
        .unwrap();
    assert_eq!(canceled.status(), 200, "{}", canceled.text().await.unwrap());

    let entry = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let entry = fixture.entry().await;
            if entry.status != "queued" {
                break entry;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("nobody looked at the queue");
    assert_eq!(entry.status, "failed");
    assert_eq!(fixture.pipeline_status(pipeline_id).await, "canceled");
}

/// card_9c6e2b68b82e: a newer pipeline of the same concurrency group cancels the
/// one of a merge group, at work or waiting for its turn, and the queue hears of
/// it as it does when a person cancels it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_merge_group_pipeline_that_loses_its_place_wakes_its_queue() {
    for (case, cancel_in_progress) in [("at-work", true), ("waiting", false)] {
        let owner = format!("queue-place-{case}");
        let workflow = format!(
            "on: [merge_group, workflow_dispatch]\n\
             concurrency:\n  group: shared\n  cancel-in-progress: {cancel_in_progress}\n\
             jobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo tested\n"
        );
        // Nothing runs unless the test does it, so no pipeline ends by itself.
        let fixture = QueueFixture::build_on(
            &owner,
            "place",
            &[(".gitea/workflows/ci.yml", &workflow)],
            |state| {
                state.ci_engine = Arc::new(rg_ci::CiEngine::new());
                state.external_runners = true;
            },
        )
        .await;
        let client = reqwest::Client::new();
        let start = async || {
            let started = client
                .post(format!(
                    "{}/api/v1/repos/{owner}/place/pipelines",
                    fixture.base
                ))
                .bearer_auth(&fixture.token)
                .json(&serde_json::json!({ "ref": "main" }))
                .send()
                .await
                .unwrap();
            assert!(
                started.status().is_success(),
                "{case}: {}",
                started.text().await.unwrap()
            );
        };
        if !cancel_in_progress {
            // The one that holds the group.
            start().await;
        }
        let url = fixture.queue_url(&owner, "place");
        let queued = client
            .put(&url)
            .bearer_auth(&fixture.token)
            .json(&merge_of(&url, &fixture.token).await)
            .send()
            .await
            .unwrap();
        assert_eq!(queued.status(), 200, "{}", queued.text().await.unwrap());
        let entry = fixture.entry().await;
        assert_eq!(entry.status, "queued", "{case}");
        let pipeline_id = entry
            .merge_group_pipeline_id
            .expect("the entry waits for its pipeline");
        assert_eq!(fixture.pipeline_status(pipeline_id).await, "pending");

        start().await;

        assert_eq!(fixture.pipeline_status(pipeline_id).await, "canceled");
        let entry = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let entry = fixture.entry().await;
                if entry.status != "queued" {
                    break entry;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{case}: nobody looked at the queue"));
        assert_eq!(entry.status, "failed", "{case}");
    }
}

/// Not everything an entry waits for says when it is over, so the server goes
/// over the queues by itself too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_queue_nobody_wakes_is_looked_at_all_the_same() {
    let fixture = QueueFixture::build("queue-tick-owner", "tick").await;
    let owner = rg_db::ops::user_ops::find_by_username(&fixture.db, "queue-tick-owner")
        .await
        .unwrap()
        .unwrap();
    rg_db::ops::merge_queue_ops::enqueue(
        &fixture.db,
        fixture.repo_id,
        fixture.pr_id,
        owner.id,
        "merge",
    )
    .await
    .unwrap()
    .unwrap();
    let repo_root = fixture.bare.parent().unwrap().parent().unwrap();
    let mut state = build_test_app_state(fixture.db.clone(), repo_root.to_path_buf());
    state.ci_engine = Arc::new(PendingMergeGroupCi);

    state.run_merge_queues().await;

    assert!(fixture.entry().await.merge_group_pipeline_id.is_some());
}

/// The fixture's pull request with auto-merge on, and a server state for the
/// regular pass.
async fn waiting_auto_merge(owner: &str) -> (QueueFixture, rg_http::AppState) {
    let fixture = QueueFixture::build(owner, "auto").await;
    let account = rg_db::ops::user_ops::find_by_username(&fixture.db, owner)
        .await
        .unwrap()
        .unwrap();
    let head = fixture.pull_request().await.head_sha;
    rg_core::pull_request::enable_auto_merge(
        &fixture.db,
        &fixture.state.repo_root,
        fixture.repo_id,
        1,
        rg_core::pull_request::MergeStrategy::Merge,
        account.id,
        head.as_deref(),
    )
    .await
    .expect("enable auto-merge");
    let repo_root = fixture.bare.parent().unwrap().parent().unwrap();
    let state = build_test_app_state(fixture.db.clone(), repo_root.to_path_buf());
    (fixture, state)
}

impl QueueFixture {
    async fn pull_request(&self) -> rg_db::entities::pull_request::Model {
        rg_db::ops::pull_request_ops::find_by_id(&self.db, self.pr_id)
            .await
            .unwrap()
            .unwrap()
    }
}

/// card_c018b3dcdc44: the check that turned green wakes an auto-merge once. An
/// attempt that failed in the server is made again by the regular pass.
#[tokio::test]
async fn an_auto_merge_that_failed_in_the_server_is_tried_again() {
    use sea_orm::ConnectionTrait;

    let (fixture, state) = waiting_auto_merge("auto-again-owner").await;
    fixture
        .db
        .execute_unprepared(
            "CREATE TRIGGER no_merge BEFORE UPDATE OF state ON pull_requests \
             WHEN NEW.state = 'merging' \
             BEGIN SELECT RAISE(ABORT, 'the database is out of order'); END",
        )
        .await
        .unwrap();
    let head = fixture.pull_request().await.head_sha.unwrap();
    state
        .evaluate_merges_and_spawn_hooks(fixture.repo_id, &head, None)
        .await;
    let failed = fixture.pull_request().await;
    assert_eq!(failed.state, "open", "the attempt had to fail");
    assert!(failed.auto_merge_enabled, "it is still wanted");

    let mut refused = Default::default();
    state.run_auto_merges(&mut refused).await;
    assert_eq!(fixture.pull_request().await.state, "open");
    assert!(refused.is_empty(), "a failure of the server is no refusal");

    fixture
        .db
        .execute_unprepared("DROP TRIGGER no_merge")
        .await
        .unwrap();
    state.run_auto_merges(&mut refused).await;
    assert_eq!(fixture.pull_request().await.state, "merged");
}

/// A pull request that cannot be merged as it is stays where it is in the lists:
/// the regular pass leaves it alone until something about it changes.
#[tokio::test]
async fn a_refused_auto_merge_is_left_alone_until_the_pull_request_changes() {
    let (fixture, state) = waiting_auto_merge("auto-refused-owner").await;
    let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
    let run = |args: &[&str]| {
        git.run(args, Some(fixture.worktree.path()))
            .unwrap()
            .ensure_success()
            .unwrap();
    };
    run(&["checkout", "main"]);
    std::fs::write(fixture.worktree.path().join("value.txt"), "another\n").unwrap();
    run(&["commit", "-am", "another"]);
    run(&["push", "origin", "main"]);

    let mut refused = Default::default();
    state.run_auto_merges(&mut refused).await;
    let first = fixture.pull_request().await;
    assert_eq!(first.state, "open", "a conflict cannot be merged");
    assert!(first.auto_merge_enabled);
    assert_eq!(refused.get(&first.id), Some(&first.updated_at));

    state.run_auto_merges(&mut refused).await;
    assert_eq!(
        fixture.pull_request().await.updated_at,
        first.updated_at,
        "nothing changed, so nothing was tried"
    );

    // The branch that was in the way is put back, and the row is touched.
    run(&["push", "--force", "origin", "main~1:main"]);
    let mut touched: rg_db::entities::pull_request::ActiveModel = first.into();
    touched.updated_at = sea_orm::Set(chrono::Utc::now());
    sea_orm::ActiveModelTrait::update(touched, &fixture.db)
        .await
        .unwrap();
    state.run_auto_merges(&mut refused).await;
    assert_eq!(fixture.pull_request().await.state, "merged");
    assert!(refused.is_empty());
}

/// Two jobs that do not depend on each other, so they are in one stage: `test`,
/// and `deploy`, which waits for an approval.
const INDEPENDENT_DEPLOY: &str = "on: merge_group\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - run: exit 1\n  deploy:\n    runs-on: ubuntu-latest\n    environment: production\n    steps:\n      - run: echo deployed\n";

/// The same with a `deploy` that waits for Play.
const INDEPENDENT_MANUAL: &str = "stages: [build]\ntest:\n  stage: build\n  script:\n    - exit 1\ndeploy:\n  stage: build\n  script:\n    - echo deployed\n  when: manual\n";

/// A pull request in the queue of a server with the real engine, and what its
/// merge group's pipeline is made of.
struct GroupRun {
    fixture: QueueFixture,
    owner: String,
    pipeline_id: i64,
}

impl GroupRun {
    /// `workflow` is of the native format when it names its `stages`. On a server
    /// of external runners nothing runs unless the test does it.
    async fn start(owner: &str, workflow: &str, external: bool) -> Self {
        use sea_orm::ConnectionTrait;

        let file = if workflow.starts_with("stages:") {
            ".plombir-git-ci.yml"
        } else {
            ".gitea/workflows/ci.yml"
        };
        let fixture = QueueFixture::build_on(owner, "group", &[(file, workflow)], |state| {
            state.ci_engine = Arc::new(rg_ci::CiEngine::new());
            state.external_runners = external;
            state.allow_host_runner = !external;
        })
        .await;
        // A runner lays its workspaces out by job id, and every test database
        // starts at 1: these ids are no other test's.
        fixture
            .db
            .execute_unprepared(&format!(
                "UPDATE sqlite_sequence SET seq = {0} WHERE name = 'pipeline_jobs'; \
                 INSERT INTO sqlite_sequence (name, seq) SELECT 'pipeline_jobs', {0} \
                 WHERE NOT EXISTS (SELECT 1 FROM sqlite_sequence WHERE name = 'pipeline_jobs')",
                70_000_000 + i64::from(std::process::id()) * 100
            ))
            .await
            .unwrap();
        let now = chrono::Utc::now();
        rg_db::ops::ci_environment_ops::create_with_approvers(
            &fixture.db,
            None,
            rg_db::entities::ci_environment::ActiveModel {
                repo_id: sea_orm::Set(fixture.repo_id),
                name: sea_orm::Set("production".into()),
                protected: sea_orm::Set(true),
                required_approvals: sea_orm::Set(1),
                allowed_approver_ids: sea_orm::Set(None),
                created_at: sea_orm::Set(now),
                updated_at: sea_orm::Set(now),
                ..Default::default()
            },
            Vec::new(),
        )
        .await
        .unwrap();
        let queue_url = fixture.queue_url(owner, "group");
        let queued = reqwest::Client::new()
            .put(&queue_url)
            .bearer_auth(&fixture.token)
            .json(&merge_of(&queue_url, &fixture.token).await)
            .send()
            .await
            .unwrap();
        assert_eq!(queued.status(), 200, "{}", queued.text().await.unwrap());
        let pipeline_id = fixture
            .entry()
            .await
            .merge_group_pipeline_id
            .expect("the queued entry has a pipeline");
        Self {
            fixture,
            owner: owner.to_owned(),
            pipeline_id,
        }
    }

    async fn job(&self, name: &str) -> rg_db::entities::pipeline_job::Model {
        rg_db::ops::pipeline_ops::list_jobs_by_pipeline(&self.fixture.db, self.pipeline_id)
            .await
            .unwrap()
            .into_iter()
            .find(|job| job.name.rsplit('/').next() == Some(name))
            .unwrap_or_else(|| panic!("the pipeline has a job {name}"))
    }

    async fn status(&self) -> String {
        self.fixture.pipeline_status(self.pipeline_id).await
    }

    /// Give the job to a registered runner of its own.
    async fn assign(&self, name: &str) -> (rg_db::entities::pipeline_job::Model, i64, String) {
        let job = self.job(name).await;
        let (runner, token) = rg_db::ops::runner_ops::register_runner(
            &self.fixture.db,
            None,
            self.fixture.repo_id,
            &format!("runner-of-{name}"),
            "[]",
            None,
            None,
            None,
        )
        .await
        .unwrap();
        assert!(
            rg_db::ops::pipeline_ops::assign_job(&self.fixture.db, job.id, runner.id)
                .await
                .unwrap()
        );
        (self.job(name).await, runner.id, token)
    }

    /// End the job without a word to the server, as if it had stopped right
    /// after the write.
    async fn end_unheard(&self, name: &str, status: &str) {
        let (job, runner_id, _) = self.assign(name).await;
        let now = chrono::Utc::now().naive_utc();
        let db = &self.fixture.db;
        assert!(rg_db::ops::pipeline_ops::start_runner_job(db, &job, now)
            .await
            .unwrap());
        assert!(
            rg_db::ops::pipeline_ops::finish_runner_job(
                db,
                runner_id,
                &job,
                status,
                None,
                None,
                Some(now)
            )
            .await
            .unwrap()
            .job_settled
        );
    }

    /// End the job as its runner does.
    async fn end(&self, name: &str, status: &str) {
        let (job, runner_id, token) = self.assign(name).await;
        for (path, body) in [
            ("start", serde_json::json!({})),
            (
                "finish",
                serde_json::json!({ "status": status, "exit_code": i32::from(status != "success") }),
            ),
        ] {
            let answered = reqwest::Client::new()
                .post(format!(
                    "{}/api/v1/runners/{runner_id}/jobs/{}/{path}",
                    self.fixture.base, job.id
                ))
                .bearer_auth(&token)
                .json(&body)
                .send()
                .await
                .unwrap();
            let code = answered.status();
            let body = answered.text().await.unwrap();
            assert!(code.is_success(), "{name}: {path}: {code} {body}");
        }
    }

    /// What the server says of the gate `deploy` waits at, and what it answers
    /// to the request that would let it go.
    async fn ask(&self, action: &str) -> (serde_json::Value, u16, String) {
        let url = format!(
            "{}/api/v1/repos/{}/group/pipelines/{}/jobs/{}",
            self.fixture.base,
            self.owner,
            self.pipeline_id,
            self.job("deploy").await.id
        );
        let client = reqwest::Client::new();
        let shown = client
            .get(&url)
            .bearer_auth(&self.fixture.token)
            .send()
            .await
            .unwrap()
            .json::<serde_json::Value>()
            .await
            .unwrap();
        let answered = client
            .post(format!("{url}/{action}"))
            .bearer_auth(&self.fixture.token)
            .send()
            .await
            .unwrap();
        let status = answered.status().as_u16();
        (
            shown["gate"].clone(),
            status,
            answered.text().await.unwrap(),
        )
    }

    /// `deploy` is refused, by the page, by the request and by the transaction
    /// that would release it, and waits as before.
    async fn assert_shut(&self, action: &str) {
        let before = self.job("deploy").await;
        let (gate, status, body) = self.ask(action).await;
        assert_eq!(
            gate,
            serde_json::json!({ "action": action, "allowed": false, "reason": "group_over" })
        );
        assert_eq!(status, 409, "{action}: {body}");
        assert!(body.contains("merge group"), "{action}: {body}");

        use rg_db::ops::pipeline_ops;
        let db = &self.fixture.db;
        let released = if action == "play" {
            pipeline_ops::play_manual_job_and_resume_pipeline_chain(
                db,
                self.pipeline_id,
                before.stage_id,
                before.id,
            )
            .await
            .map(|_| ())
        } else {
            pipeline_ops::release_approved_job_and_resume_approval_chain(
                db,
                self.pipeline_id,
                before.stage_id,
                before.id,
            )
            .await
            .map(|_| ())
        };
        let refused = released.expect_err("the transaction asks too");
        assert!(refused.is::<pipeline_ops::MergeGroupOver>(), "{refused:#}");
        assert_eq!(self.job("deploy").await.status, before.status);
        assert_eq!(
            rg_db::ops::ci_environment_ops::live_approver_ids(db, before.id)
                .await
                .unwrap(),
            Vec::<i64>::new(),
            "no vote was kept"
        );
    }
}

const GATES: [(&str, &str, &str); 2] = [
    ("approve", "waiting_approval", INDEPENDENT_DEPLOY),
    ("play", "manual", INDEPENDENT_MANUAL),
];

/// W15S-R1 and W15S-R2: `test` has failed, and `deploy` of the same stage waits
/// for a person. The stage says only that it waits. Nobody lets `deploy` go on
/// before the queue has looked, and the queue ends the entry. It cancels the
/// pipeline first, and comes back while it cannot.
#[tokio::test]
async fn a_failed_merge_group_lets_no_waiting_job_go() {
    use sea_orm::ConnectionTrait;

    for (action, waits, workflow) in GATES {
        let run = GroupRun::start(&format!("group-failed-{action}"), workflow, true).await;
        assert_eq!(
            run.job("test").await.stage_id,
            run.job("deploy").await.stage_id,
            "{action}: the engine puts both in one stage"
        );
        run.end_unheard("test", "failed").await;
        assert_eq!(run.status().await, waits);

        run.assert_shut(action).await;

        run.fixture
            .db
            .execute_unprepared(
                "CREATE TRIGGER no_cancel BEFORE UPDATE OF status ON pipelines \
                 WHEN NEW.status = 'canceled' \
                 BEGIN SELECT RAISE(ABORT, 'the database is out of order'); END",
            )
            .await
            .unwrap();
        run.fixture.state.run_merge_queues().await;
        assert_eq!(
            run.fixture.entry().await.status,
            "queued",
            "{action}: the next pass has to find the pipeline"
        );
        assert_eq!(run.status().await, waits);
        run.fixture
            .db
            .execute_unprepared("DROP TRIGGER no_cancel")
            .await
            .unwrap();

        run.fixture.state.run_merge_queues().await;
        let entry = run.fixture.entry().await;
        assert_eq!(entry.status, "failed", "{action}");
        let reason = entry.failure_reason.unwrap_or_default();
        assert!(reason.contains("has failed"), "{action}: {reason}");
        assert_eq!(run.status().await, "canceled", "{action}");
        assert_eq!(run.job("deploy").await.status, "canceled", "{action}");
    }
}

/// A job that may fail does not end its group: the queue waits for the person,
/// and `deploy` goes on at their word.
#[tokio::test]
async fn a_merge_group_passes_with_a_job_that_may_fail() {
    for (action, waits, workflow) in GATES {
        let workflow = workflow
            .replace(
                "  test:\n    runs-on",
                "  test:\n    continue-on-error: true\n    runs-on",
            )
            .replace(
                "test:\n  stage: build\n",
                "test:\n  stage: build\n  allow_failure: true\n",
            );
        let run = GroupRun::start(&format!("group-allowed-{action}"), &workflow, true).await;
        assert!(run.job("test").await.allow_failure, "{action}");
        run.end("test", "failed").await;
        run.fixture.state.run_merge_queues().await;
        assert_eq!(run.fixture.entry().await.status, "queued", "{action}");
        assert_eq!(run.status().await, waits);

        let (gate, status, body) = run.ask(action).await;
        assert_eq!(gate["allowed"], true, "{action}: {gate}");
        assert_eq!(status, 200, "{action}: {body}");
        assert_eq!(run.job("deploy").await.status, "pending", "{action}");
    }
}

/// W15S-R2: the entry has left the queue and its pipeline still waits, as after a
/// cancellation that did not take place.
#[tokio::test]
async fn nobody_answers_for_a_merge_group_that_has_left_the_queue() {
    for (action, waits, workflow) in GATES {
        let run = GroupRun::start(&format!("group-left-{action}"), workflow, true).await;
        run.end_unheard("test", "success").await;
        assert_eq!(run.status().await, waits);
        let entry = run.fixture.entry().await;
        assert!(rg_db::ops::merge_queue_ops::finish(
            &run.fixture.db,
            entry.id,
            entry.attempt_number,
            "failed",
            None
        )
        .await
        .unwrap());

        run.assert_shut(action).await;
    }
}

/// W15S-R2: the queue learns at once that a group has failed, whether that ends
/// its pipeline or leaves it waiting for a person, and whoever runs its jobs.
/// Nothing else looks at the queue in this test.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_merge_group_wakes_its_queue() {
    let alone = "on: merge_group\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - run: exit 1\n";
    // `deploy` is a stage later, and is asked about only once `test` has failed.
    let later = "on: merge_group\njobs:\n  fine:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo fine\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - run: exit 1\n  deploy:\n    needs: fine\n    runs-on: ubuntu-latest\n    environment: production\n    steps:\n      - run: echo deployed\n";
    // The second variant, of no environment, waits for the group the first one holds, so
    // the pipeline shows no gate. Variants join in their order, jobs of a file in any.
    let behind = "on: merge_group\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - run: exit 1\n  deploy:\n    strategy:\n      matrix:\n        to: [production, '']\n    runs-on: ubuntu-latest\n    concurrency: production\n    environment: ${{ matrix.to }}\n    steps:\n      - run: echo deployed\n";
    for (name, workflow) in [
        ("alone", alone),
        ("behind", behind),
        ("beside", INDEPENDENT_DEPLOY),
        ("manual", INDEPENDENT_MANUAL),
        ("later", later),
    ] {
        for external in [true, false] {
            let kind = if external { "external" } else { "embedded" };
            let run = GroupRun::start(&format!("wake-{name}-{kind}"), workflow, external).await;
            if external {
                if name == "later" {
                    run.end("fine", "success").await;
                }
                run.end("test", "failed").await;
            }
            let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
            let entry = loop {
                let entry = run.fixture.entry().await;
                if entry.status != "queued" || tokio::time::Instant::now() > deadline {
                    break entry;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            };
            let jobs =
                rg_db::ops::pipeline_ops::list_jobs_by_pipeline(&run.fixture.db, run.pipeline_id)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|job| (job.name, job.status, job.log))
                    .collect::<Vec<_>>();
            assert_eq!(entry.status, "failed", "{name}, {kind}: {jobs:?}");
            assert_eq!(
                run.job("test").await.status,
                "failed",
                "{name}, {kind}: {jobs:?}"
            );
            let over = if name == "alone" {
                "failed"
            } else {
                "canceled"
            };
            assert_eq!(run.status().await, over, "{name}, {kind}: {jobs:?}");
        }
    }
}

/// `ship` has three variants of one group, or of a group each, and what is
/// published needs all of them.
const SHIPS: &str = "on:\n  merge_group:\n  workflow_dispatch:\n    inputs:\n      apart:\n        type: string\njobs:\n  ship:\n    strategy:\n      matrix:\n        n: [1, 2, 3]\n    concurrency: ship${{ inputs.apart && matrix.n }}\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ship\n  publish:\n    needs: ship\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo publish\n";

/// `ship` comes to its group once `test` has passed.
const TESTS_AND_SHIPS: &str = "on: push\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo test\n  ship:\n    needs: test\n    concurrency:\n      group: ship\n      cancel-in-progress: true\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ship\n";

/// One job, of a group.
const DEPLOYS: &str = "on: [merge_group, workflow_dispatch]\njobs:\n  deploy:\n    concurrency: deploy\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo deploy\n";

/// A fixture with the real engine and external runners.
async fn served_by_runners(owner: &str, workflow: &str) -> QueueFixture {
    let files = [(".gitea/workflows/ci.yml", workflow)];
    QueueFixture::build_on(owner, "group", &files, |state| {
        state.ci_engine = Arc::new(rg_ci::CiEngine::new());
        state.external_runners = true;
    })
    .await
}

impl QueueFixture {
    pub(crate) async fn runner(&self, name: &str) -> super::runner_lost_job_tests::Seeded {
        let (runner, token) = rg_db::ops::runner_ops::register_runner(
            &self.db,
            None,
            self.repo_id,
            name,
            r#"["ubuntu-latest"]"#,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        super::runner_lost_job_tests::Seeded {
            runner_id: runner.id,
            token,
            pipeline_id: 0,
            job_id: 0,
        }
    }

    /// Hand `runner` its next job and start that; what it is called, without its
    /// workflow.
    async fn hand_out(
        &self,
        runner: &mut super::runner_lost_job_tests::Seeded,
    ) -> Option<(String, i64)> {
        let polled = runner.poll(&self.base, "none").await?;
        runner.job_id = polled["job_id"].as_i64().unwrap();
        runner.pipeline_id = polled["pipeline_id"].as_i64().unwrap();
        let attempt = polled["attempt"].as_i64().unwrap();
        let started = runner
            .report(&self.base, "start", attempt, serde_json::json!({}))
            .await;
        assert_eq!(started, 200);
        let name = runner.job(&self.db).await.name;
        Some((name.split_once('/').unwrap().1.to_owned(), attempt))
    }

    async fn passes(&self, runner: &super::runner_lost_job_tests::Seeded, attempt: i64) {
        let body = serde_json::json!({ "status": "success", "exit_code": 0 });
        let finished = runner.report(&self.base, "finish", attempt, body).await;
        assert_eq!(finished, 200);
    }

    /// Start the workflow by hand on the pull request's branch.
    async fn dispatch(&self, owner: &str, inputs: serde_json::Value) -> i64 {
        let answered = reqwest::Client::new()
            .post(format!(
                "{}/api/v1/repos/{owner}/group/pipelines",
                self.base
            ))
            .bearer_auth(&self.token)
            .json(&serde_json::json!({ "ref": "feature", "inputs": inputs }))
            .send()
            .await
            .unwrap();
        assert!(answered.status().is_success(), "{}", answered.status());
        let body: serde_json::Value = answered.json().await.unwrap();
        body["id"]
            .as_i64()
            .unwrap_or_else(|| panic!("no pipeline in {body}"))
    }

    pub(crate) async fn enqueue(&self, owner: &str) -> i64 {
        let url = self.queue_url(owner, "group");
        let queued = reqwest::Client::new()
            .put(&url)
            .bearer_auth(&self.token)
            .json(&merge_of(&url, &self.token).await)
            .send()
            .await
            .unwrap();
        assert_eq!(queued.status(), 200, "{}", queued.text().await.unwrap());
        self.entry()
            .await
            .merge_group_pipeline_id
            .expect("the queued entry has a pipeline")
    }

    pub(super) async fn leaves_the_queue(&self) -> rg_db::entities::merge_queue_entry::Model {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let entry = self.entry().await;
                if entry.status != "queued" {
                    break entry;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("nobody looked at the queue")
    }

    pub(crate) async fn read(&self, path: &str) -> serde_json::Value {
        let answer = reqwest::Client::new()
            .get(format!("{}/api/v1/repos/{path}", self.base))
            .bearer_auth(&self.token)
            .send()
            .await
            .unwrap();
        answer.json().await.unwrap()
    }

    /// Each job of a pipeline as its page shows it: name, status, what it waits for.
    /// The job itself says the same (W24JG-N2).
    async fn shown(&self, owner: &str, id: i64) -> Vec<(String, String, Option<i64>)> {
        let path = format!("{owner}/group/pipelines/{id}");
        let page = self.read(&path).await;
        let stages = page["stages"].as_array().unwrap().iter();
        let jobs: Vec<_> = stages
            .flat_map(|stage| stage["jobs"].as_array().unwrap())
            .collect();
        for job in &jobs {
            let alone = self.read(&format!("{path}/jobs/{}", job["id"])).await;
            assert_eq!(alone["waits_for"], job["waits_for"], "{alone}");
        }
        jobs.into_iter()
            .map(|job| {
                let name = job["name"].as_str().unwrap();
                (
                    name.split_once('/').unwrap().1.to_owned(),
                    job["status"].as_str().unwrap().to_owned(),
                    job["waits_for"].as_i64(),
                )
            })
            .collect()
    }

    /// Run `ship` of a pipeline to its end with two runners: the variants of one
    /// group one by one, without the one the last of them replaced.
    async fn ship_one_by_one(&self, owner: &str, pipeline_id: i64) {
        let (mut one, mut two) = (self.runner("one").await, self.runner("two").await);
        let (first, attempt) = self.hand_out(&mut one).await.expect("the first variant");
        assert_eq!(first, "ship [n=1]");
        assert_eq!(self.hand_out(&mut two).await, None, "the group is busy");
        let of =
            |name: &str, status: &str, waits_for| (name.to_owned(), status.to_owned(), waits_for);
        assert_eq!(
            self.shown(owner, pipeline_id).await,
            [
                of("ship [n=1]", "running", None),
                of("ship [n=2]", "canceled", None),
                of("ship [n=3]", "pending", Some(pipeline_id)),
                of("publish", "pending", None),
            ]
        );
        self.passes(&one, attempt).await;
        let (last, attempt) = self.hand_out(&mut two).await.expect("the last variant");
        assert_eq!(last, "ship [n=3]");
        self.passes(&two, attempt).await;
        assert_eq!(self.hand_out(&mut one).await, None, "nothing is published");
        assert_eq!(
            self.shown(owner, pipeline_id).await,
            [
                of("ship [n=1]", "success", None),
                of("ship [n=2]", "canceled", None),
                of("ship [n=3]", "success", None),
                of("publish", "skipped", None),
            ]
        );
        assert_eq!(self.pipeline_status(pipeline_id).await, "canceled");
    }
}

/// card_5938062699b0: a pipeline that lost a job to its concurrency group passed
/// nothing. It opens no required check, merges nothing by itself, and publishes
/// nothing that needs the job; the same commit does once every job has passed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pipeline_with_a_job_its_group_canceled_is_no_success() {
    let owner = "group-lost-job";
    let fixture = served_by_runners(owner, SHIPS).await;
    let account = rg_db::ops::user_ops::find_by_username(&fixture.db, owner)
        .await
        .unwrap()
        .unwrap();
    rg_core::branch_protection::service::create_protection(
        &fixture.db,
        None,
        fixture.repo_id,
        "main".to_string(),
        true,
        true,
        None,
        false,
        None,
        true,
        false,
        None,
    )
    .await
    .expect("protect main");
    let pipeline_id = fixture.dispatch(owner, serde_json::json!({})).await;
    let head = fixture.pull_request().await.head_sha;
    rg_core::pull_request::enable_auto_merge(
        &fixture.db,
        &fixture.state.repo_root,
        fixture.repo_id,
        1,
        rg_core::pull_request::MergeStrategy::Merge,
        account.id,
        head.as_deref(),
    )
    .await
    .expect("enable auto-merge");

    fixture.ship_one_by_one(owner, pipeline_id).await;
    let repo_root = fixture.bare.parent().unwrap().parent().unwrap();
    let refused = rg_core::branch_protection::service::check_merge_allowed(
        &fixture.db,
        repo_root,
        fixture.repo_id,
        "main",
        fixture.pr_id,
    )
    .await
    .expect_err("a required check");
    assert!(
        format!("{refused}").contains(&format!("pipeline #{pipeline_id} is canceled")),
        "{refused:#}"
    );
    let mut refused = Default::default();
    fixture.state.run_auto_merges(&mut refused).await;
    let waits = fixture.pull_request().await;
    assert_eq!(
        (waits.state.as_str(), waits.auto_merge_enabled),
        ("open", true)
    );

    // Each variant in a group of its own.
    let apart = fixture
        .dispatch(owner, serde_json::json!({ "apart": "yes" }))
        .await;
    let mut runner = fixture.runner("three").await;
    for name in ["ship [n=1]", "ship [n=2]", "ship [n=3]", "publish"] {
        let (job, attempt) = fixture.hand_out(&mut runner).await.expect(name);
        assert_eq!(job, name);
        fixture.passes(&runner, attempt).await;
    }
    assert_eq!(fixture.pipeline_status(apart).await, "success");
    tokio::time::timeout(Duration::from_secs(20), async {
        while fixture.pull_request().await.state != "merged" {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the green pipeline merges it");
}

/// The same for the merge queue, which hears of it at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_merge_group_that_lost_a_job_to_a_concurrency_group_is_not_merged() {
    let owner = "group-lost-queue";
    let fixture = served_by_runners(owner, SHIPS).await;
    let pipeline_id = fixture.enqueue(owner).await;
    fixture.ship_one_by_one(owner, pipeline_id).await;
    assert_eq!(fixture.leaves_the_queue().await.status, "failed");
    assert_eq!(fixture.pull_request().await.state, "open");
}

/// The only job of a merge group waits for its concurrency group and is replaced:
/// nobody works on that pipeline, and whoever replaced the job ends it and wakes
/// the queue.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_merge_group_whose_waiting_job_is_replaced_wakes_its_queue() {
    let owner = "group-replaced";
    let fixture = served_by_runners(owner, DEPLOYS).await;
    let holder = fixture.dispatch(owner, serde_json::json!({})).await;
    let (mut one, mut two) = (fixture.runner("one").await, fixture.runner("two").await);
    let (_, attempt) = fixture.hand_out(&mut one).await.expect("the first deploy");
    assert_eq!(one.pipeline_id, holder);

    let group = fixture.enqueue(owner).await;
    assert_eq!(fixture.hand_out(&mut two).await, None);
    assert_eq!(
        fixture.shown(owner, group).await,
        [("deploy".to_owned(), "pending".to_owned(), Some(holder))]
    );
    assert_eq!(fixture.entry().await.status, "queued");

    let last = fixture.dispatch(owner, serde_json::json!({})).await;
    assert_eq!(fixture.hand_out(&mut two).await, None);
    assert_eq!(fixture.leaves_the_queue().await.status, "failed");
    assert_eq!(fixture.pipeline_status(group).await, "canceled");
    assert_eq!(fixture.pull_request().await.state, "open");

    fixture.passes(&one, attempt).await;
    let (_, attempt) = fixture.hand_out(&mut two).await.expect("the last deploy");
    assert_eq!(two.pipeline_id, last);
    fixture.passes(&two, attempt).await;
    for pipeline in [holder, last] {
        assert_eq!(fixture.pipeline_status(pipeline).await, "success");
    }
}

/// The tests of the first of two pushes take longer. Its job comes to the concurrency
/// group while that of the second is at work, and leaves it alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_of_an_older_push_leaves_the_one_of_a_newer_push_at_work() {
    let owner = "group-late-job";
    let fixture = served_by_runners(owner, TESTS_AND_SHIPS).await;
    let (mut one, mut two) = (fixture.runner("one").await, fixture.runner("two").await);
    let mut attempts = Vec::new();
    for (runner, path) in [(&mut one, "first"), (&mut two, "second")] {
        let written = reqwest::Client::new()
            .post(format!(
                "{}/api/v1/repos/{owner}/group/contents/{path}",
                fixture.base
            ))
            .bearer_auth(&fixture.token)
            .json(&serde_json::json!({ "branch": "feature", "content": path, "message": path }))
            .send()
            .await
            .unwrap();
        assert!(written.status().is_success(), "{}", written.status());
        let handed = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if let Some(handed) = fixture.hand_out(runner).await {
                    break handed;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        let (name, attempt) = handed.await.expect("the push has a pipeline");
        assert_eq!(name, "test");
        attempts.push(attempt);
    }
    let (first, second) = (one.pipeline_id, two.pipeline_id);
    assert!(first < second);

    fixture.passes(&two, attempts[1]).await;
    let (name, _) = fixture.hand_out(&mut two).await.expect("the newer job");
    assert_eq!((name.as_str(), two.pipeline_id), ("ship", second));
    fixture.passes(&one, attempts[0]).await;
    assert_eq!(
        fixture.hand_out(&mut one).await,
        None,
        "the older one is late"
    );

    let of = |name: &str, status: &str| (name.to_owned(), status.to_owned(), None);
    assert_eq!(
        fixture.shown(owner, first).await,
        [of("test", "success"), of("ship", "canceled")]
    );
    assert_eq!(fixture.pipeline_status(first).await, "canceled");
    assert_eq!(
        fixture.shown(owner, second).await,
        [of("test", "success"), of("ship", "running")]
    );
}
