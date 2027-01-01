//! Merging a pull request must run the same post-push automation a `git push`
//! runs (card_87c4912c51ed).
//!
//! A merge advances `refs/heads/<base>` exactly like a push does, but until this
//! card the only thing it fired was the `pull_request.merged` webhook: no CI
//! pipeline on the merge commit, no `push` webhook, nothing for anything
//! subscribed to the branch. "Run CI on every push to main" therefore did not
//! hold for the way most merges happen — through the UI — and the only
//! workaround was to push to main by hand.
//!
//! The second test pins the bound that comes with the fix: the hooks themselves
//! run auto-merge, so a hook-triggered merge feeds its own ref move back into
//! the hooks. That has to converge.
//!
//! The third covers the half card_87c4912c51ed left behind (card_73a1ec5b32f3):
//! a merge started by something other than a push or a REST merge. "CI went
//! green, so the PR goes in" is the flow auto-merge exists for, and it ran the
//! merge and dropped the ref move — so precisely there, the merge commit on
//! `main` got no pipeline, no `push` webhook and no watch notification.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sea_orm::{ActiveValue::NotSet, ConnectionTrait, Set};

use crate::common::{build_test_app_state, register_full, setup_test_db, wait_for_listener};

/// A CI engine that always claims a config is present and records what it was
/// asked to run. The harness default (`NoopCiEngine`) answers
/// `has_ci_config = false`, which would make "no pipeline" indistinguishable
/// from the bug.
#[derive(Default)]
struct RecordingCiEngine {
    triggered: Mutex<Vec<(String, String, String)>>,
}

impl rg_core::ci::CiTrigger for RecordingCiEngine {
    fn has_ci_config(&self, _repo_path: &Path, _commit_sha: &str) -> bool {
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
        let entry = (
            params.commit_sha.to_string(),
            params.ref_name.to_string(),
            params.trigger_type.to_string(),
        );
        Box::pin(async move {
            self.triggered.lock().unwrap().push(entry);
            Ok(1)
        })
    }

    fn resume_pipeline<'a>(
        &'a self,
        _params: rg_core::ci::ResumePipelineParams<'a>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
    }
}

fn git(args: &[&str], cwd: Option<&Path>) -> String {
    let gateway = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
    let output = gateway.run(args, cwd).unwrap();
    output.ensure_success().unwrap();
    output.stdout_str().trim().to_string()
}

fn commit(worktree: &Path, file: &str, message: &str) {
    std::fs::write(worktree.join(file), format!("{message}\n")).unwrap();
    git(&["add", "."], Some(worktree));
    git(&["commit", "-m", message], Some(worktree));
}

/// Seed `main` + `feature` (and optionally `release`) in the bare repository the
/// API just created, by pushing from a throwaway worktree.
fn seed_branches(bare_path: &Path, extra_branch: Option<&str>) -> tempfile::TempDir {
    let worktree = tempfile::tempdir().unwrap();
    let path = worktree.path();
    git(
        &["init", "--initial-branch=main", &path.to_string_lossy()],
        None,
    );
    git(&["config", "user.name", "Merge Hook Test"], Some(path));
    git(
        &["config", "user.email", "merge-hook@example.invalid"],
        Some(path),
    );

    commit(path, "README.md", "base");
    git(
        &["remote", "add", "origin", &bare_path.to_string_lossy()],
        Some(path),
    );
    git(&["push", "origin", "main"], Some(path));

    if let Some(branch) = extra_branch {
        git(&["checkout", "-b", branch], Some(path));
        git(&["push", "origin", branch], Some(path));
        git(&["checkout", "main"], Some(path));
    }

    git(&["checkout", "-b", "feature"], Some(path));
    commit(path, "feature.txt", "feature work");
    git(&["push", "origin", "feature"], Some(path));
    git(&["checkout", "main"], Some(path));

    worktree
}

/// Drain the detached hook tasks exactly as `rg_http::run` does on shutdown —
/// this is what makes the assertions deterministic instead of a sleep-and-hope,
/// and in the cascade test it is also the "it terminates" assertion.
async fn drain_delivery_tracker(tracker: &rg_core::task_tracker::TaskTracker) {
    tracker.close();
    tokio::time::timeout(Duration::from_secs(120), tracker.wait())
        .await
        .expect("post-push hooks drained within timeout — a cascade that never ends hangs here");
    tracker.reopen();
}

/// The card's headline: a PR merged through the REST API must trigger a
/// pipeline on the merge commit and send the `push` webhook for the base
/// branch. Both used to be missing entirely.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_merged_pull_request_runs_the_post_push_hooks() {
    let (db, dir) = setup_test_db().await;
    let repo_root = dir.path().join("repos");
    std::fs::create_dir_all(&repo_root).unwrap();

    let ci_engine = Arc::new(RecordingCiEngine::default());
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

    let (jwt, _user_id) = register_full(&base, "mergehook", "mergehook@example.com").await;
    let repo_id = crate::common::create_repo(&base, &jwt, "hook-repo").await;
    let bare_path = repo_root.join("mergehook/hook-repo.git");
    let _worktree = seed_branches(&bare_path, Some("develop"));
    let main_before = git(&["rev-parse", "refs/heads/main"], Some(&bare_path));

    // A subscriber to `push`. The delivery target is unresolvable on purpose:
    // what is under test is that the fan-out ran at all, and a failed POST is
    // still recorded as a delivery row carrying the payload we care about.
    let hook = rg_core::webhook::service::create_webhook(
        &db,
        None,
        repo_id,
        &rg_core::webhook::service::CreateWebhookRequest {
            url: "https://hooks.example.invalid/plombir-git".to_string(),
            content_type: None,
            secret: None,
            active: Some(true),
            events: vec!["push".to_string()],
        },
        crate::common::TEST_ENCRYPTION_KEY,
        rg_core::webhook::transport::WebhookTransportPolicy::default(),
    )
    .await
    .expect("register push webhook");

    let client = reqwest::Client::new();
    let opened = client
        .post(format!("{base}/api/v1/repos/mergehook/hook-repo/pulls"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({
            "title": "merge me",
            "head": "feature",
            "base": "develop",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(opened.status(), 201, "{}", opened.text().await.unwrap());

    // Opening a PR is a CI event of its own since card_074d93bfe327. Drain and
    // clear it, so what the merge assertion sees is the merge's own automation.
    drain_delivery_tracker(&delivery_tracker).await;
    ci_engine.triggered.lock().unwrap().clear();

    let pull = format!("{base}/api/v1/repos/mergehook/hook-repo/pulls/1");
    let head = crate::common::head_of(&pull, &jwt).await;
    let merged = client
        .post(format!("{pull}/merge"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({"strategy": "merge", "head_sha": head}))
        .send()
        .await
        .unwrap();
    assert_eq!(merged.status(), 200, "{}", merged.text().await.unwrap());
    let merged: serde_json::Value = merged.json().await.unwrap();
    let merge_sha = merged["merge_commit_sha"].as_str().unwrap().to_string();
    assert_eq!(
        git(&["rev-parse", "refs/heads/develop"], Some(&bare_path)),
        merge_sha,
        "the merge must actually be the new tip of the base branch"
    );
    assert_eq!(
        git(&["rev-parse", "refs/heads/main"], Some(&bare_path)),
        main_before,
        "a merge into develop must leave the repository's HEAD branch alone"
    );

    drain_delivery_tracker(&delivery_tracker).await;

    let triggered = ci_engine.triggered.lock().unwrap().clone();
    assert_eq!(
        triggered,
        vec![(
            merge_sha.clone(),
            "refs/heads/develop".to_string(),
            "push".to_string()
        )],
        "merging a PR must trigger exactly one pipeline, on the merge commit of \
         the selected base branch"
    );

    let deliveries = rg_core::webhook::service::list_deliveries(&db, hook.id)
        .await
        .expect("list webhook deliveries");
    let push_delivery = deliveries
        .iter()
        .find(|delivery| delivery.event == "push")
        .expect("a merge must send the `push` webhook for the base branch");
    let payload: serde_json::Value =
        serde_json::from_str(push_delivery.request_payload.as_deref().unwrap_or("null"))
            .expect("delivery payload is JSON");
    assert_eq!(payload["ref"], "refs/heads/develop");
    assert_eq!(payload["after"], merge_sha);
    assert_ne!(
        payload["before"],
        serde_json::Value::Null,
        "the payload must carry the pre-merge tip, not a fabricated zero SHA \
         (zeros read as `branch.created` for a branch that is alive)"
    );

    server.abort();
}

/// The card's headline (card_73a1ec5b32f3): a pipeline reported green by an
/// external runner auto-merges the PR whose head it built, and *that* merge owes
/// the post-push hooks just like any other. Before the fix `finish_job` ran the
/// merge and threw the ref move away, so the merge commit on `main` got no
/// pipeline and no `push` webhook — in the one flow auto-merge is for.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pipeline_going_green_runs_the_hooks_for_the_merge_it_triggers() {
    let (db, dir) = setup_test_db().await;
    let repo_root = dir.path().join("repos");
    std::fs::create_dir_all(&repo_root).unwrap();

    let ci_engine = Arc::new(RecordingCiEngine::default());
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

    let (jwt, user_id) = register_full(&base, "cimerge", "cimerge@example.com").await;
    let repo_id = crate::common::create_repo(&base, &jwt, "ci-repo").await;
    let bare_path = repo_root.join("cimerge/ci-repo.git");
    let _worktree = seed_branches(&bare_path, None);

    let hook = rg_core::webhook::service::create_webhook(
        &db,
        None,
        repo_id,
        &rg_core::webhook::service::CreateWebhookRequest {
            url: "https://hooks.example.invalid/plombir-git".to_string(),
            content_type: None,
            secret: None,
            active: Some(true),
            events: vec!["push".to_string()],
        },
        crate::common::TEST_ENCRYPTION_KEY,
        rg_core::webhook::transport::WebhookTransportPolicy::default(),
    )
    .await
    .expect("register push webhook");

    // Seeded rather than opened through the API with auto-merge switched on:
    // enabling auto-merge on a PR whose conditions are already met merges it on
    // the spot, through a path this card is not about. What is under test is the
    // PR that is only waiting for its pipeline.
    let now = chrono::Utc::now();
    let feature_sha = git(&["rev-parse", "refs/heads/feature"], Some(&bare_path));
    let waiting = rg_db::ops::pull_request_ops::create(
        &db,
        rg_db::entities::pull_request::ActiveModel {
            id: NotSet,
            repo_id: Set(repo_id),
            number: Set(1),
            title: Set("merge me once CI is green".to_string()),
            body: Set(None),
            state: Set("open".to_string()),
            is_draft: Set(false),
            auto_merge_enabled: Set(true),
            auto_merge_strategy: Set(Some("merge".to_string())),
            auto_merge_enabled_by_id: Set(Some(user_id)),
            auto_merge_enabled_at: Set(Some(now)),
            author_id: Set(user_id),
            reviewer_id: Set(None),
            head_branch: Set("feature".to_string()),
            base_branch: Set("main".to_string()),
            head_sha: Set(Some(feature_sha.clone())),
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
        },
    )
    .await
    .expect("seed the auto-merge PR");

    // One runner, one job on the PR head — the shape an external-runner CI run
    // has when its last job reports in.
    let (runner, runner_token) = rg_db::ops::runner_ops::register_runner(
        &db,
        None,
        repo_id,
        "ci-runner",
        "[]",
        None,
        None,
        None,
    )
    .await
    .expect("register runner");
    let pipeline = rg_db::ops::pipeline_ops::create_pipeline(
        &db,
        repo_id,
        &feature_sha,
        "refs/heads/feature",
        "push",
        None,
    )
    .await
    .expect("create pipeline");
    let stage = rg_db::ops::pipeline_ops::create_stage(&db, pipeline.id, "test", 0)
        .await
        .expect("create stage");
    let job = rg_db::ops::pipeline_ops::create_job(
        &db, stage.id, "test", "true", None, None, None, None, None, None, false, None, None, None,
    )
    .await
    .expect("create job");
    rg_db::ops::pipeline_ops::assign_job(&db, job.id, runner.id)
        .await
        .expect("assign the job to the runner");

    let client = reqwest::Client::new();
    let finished = client
        .post(format!(
            "{base}/api/v1/runners/{}/jobs/{}/finish",
            runner.id, job.id
        ))
        .bearer_auth(&runner_token)
        .json(&serde_json::json!({"status": "success", "exit_code": 0}))
        .send()
        .await
        .unwrap();
    assert_eq!(finished.status(), 200, "{}", finished.text().await.unwrap());

    drain_delivery_tracker(&delivery_tracker).await;

    let merged_pr = rg_db::ops::pull_request_ops::find_by_id(&db, waiting.id)
        .await
        .expect("reload the PR")
        .expect("PR still exists");
    assert_eq!(
        merged_pr.state, "merged",
        "a green pipeline on the PR head must trigger the auto-merge"
    );
    let merge_sha = merged_pr
        .merge_commit_sha
        .clone()
        .expect("the merged PR records its merge commit");
    assert_eq!(
        git(&["rev-parse", "refs/heads/main"], Some(&bare_path)),
        merge_sha,
        "the merge must actually be the new tip of the base branch"
    );

    let triggered = ci_engine.triggered.lock().unwrap().clone();
    assert_eq!(
        triggered,
        vec![(
            merge_sha.clone(),
            "refs/heads/main".to_string(),
            "push".to_string()
        )],
        "the merge commit the finished pipeline produced owes a pipeline of its \
         own — this is the half of the class that survived card_87c4912c51ed"
    );

    let deliveries = rg_core::webhook::service::list_deliveries(&db, hook.id)
        .await
        .expect("list webhook deliveries");
    let push_delivery = deliveries
        .iter()
        .find(|delivery| delivery.event == "push")
        .expect("the auto-merge must send the `push` webhook for the base branch");
    let payload: serde_json::Value =
        serde_json::from_str(push_delivery.request_payload.as_deref().unwrap_or("null"))
            .expect("delivery payload is JSON");
    assert_eq!(payload["ref"], "refs/heads/main");
    assert_eq!(payload["after"], merge_sha);

    server.abort();
}

/// An open pull request with auto-merge on, which nothing has evaluated yet: from
/// one branch into another, with `head_sha` for its head.
async fn seed_waiting_auto_merge(
    db: &rg_db::DatabaseConnection,
    repo_id: i64,
    user_id: i64,
    number: i64,
    (head, base): (&str, &str),
    head_sha: &str,
) -> rg_db::entities::pull_request::Model {
    let now = chrono::Utc::now();
    rg_db::ops::pull_request_ops::create(
        db,
        rg_db::entities::pull_request::ActiveModel {
            id: NotSet,
            repo_id: Set(repo_id),
            number: Set(number),
            title: Set(format!("{head} into {base}, automatically")),
            body: Set(None),
            state: Set("open".to_string()),
            is_draft: Set(false),
            auto_merge_enabled: Set(true),
            auto_merge_strategy: Set(Some("merge".to_string())),
            auto_merge_enabled_by_id: Set(Some(user_id)),
            auto_merge_enabled_at: Set(Some(now)),
            author_id: Set(user_id),
            reviewer_id: Set(None),
            head_branch: Set(head.to_string()),
            base_branch: Set(base.to_string()),
            head_sha: Set(Some(head_sha.to_string())),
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
        },
    )
    .await
    .expect("seed the auto-merge PR")
}

/// The hooks run auto-merge; auto-merge merges; that merge moves a branch and
/// owes the hooks again. This is the cycle the card asks to be proven finite:
/// merging PR #1 into `main` must cascade into the auto-merge of `main` →
/// `release` and then stop, rather than feed itself forever.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_merge_the_hooks_trigger_cascades_once_and_terminates() {
    let (db, dir) = setup_test_db().await;
    let repo_root = dir.path().join("repos");
    std::fs::create_dir_all(&repo_root).unwrap();

    let ci_engine = Arc::new(RecordingCiEngine::default());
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

    let (jwt, user_id) = register_full(&base, "cascade", "cascade@example.com").await;
    let repo_id = crate::common::create_repo(&base, &jwt, "cascade-repo").await;
    let bare_path = repo_root.join("cascade/cascade-repo.git");
    let _worktree = seed_branches(&bare_path, Some("release"));

    let client = reqwest::Client::new();
    let opened = client
        .post(format!("{base}/api/v1/repos/cascade/cascade-repo/pulls"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({
            "title": "feature into main",
            "head": "feature",
            "base": "main",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(opened.status(), 201, "{}", opened.text().await.unwrap());

    // Opening the PR triggers its own `pull_request` pipeline
    // (card_074d93bfe327); the cascade under test starts at the merge below.
    drain_delivery_tracker(&delivery_tracker).await;
    ci_engine.triggered.lock().unwrap().clear();

    // The second PR is seeded directly: opening it through the API and enabling
    // auto-merge would merge it immediately (its conditions are already met),
    // and then there would be no cascade left to observe. Its head SHA is
    // whatever `main` currently points at — the hooks rewrite it to the merge
    // commit, which is what makes auto-merge pick it up.
    let main_sha = git(&["rev-parse", "refs/heads/main"], Some(&bare_path));
    let branches = ("main", "release");
    let waiting = seed_waiting_auto_merge(&db, repo_id, user_id, 2, branches, &main_sha).await;

    let pull = format!("{base}/api/v1/repos/cascade/cascade-repo/pulls/1");
    let head = crate::common::head_of(&pull, &jwt).await;
    let merged = client
        .post(format!("{pull}/merge"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({"strategy": "merge", "head_sha": head}))
        .send()
        .await
        .unwrap();
    assert_eq!(merged.status(), 200, "{}", merged.text().await.unwrap());
    let merged: serde_json::Value = merged.json().await.unwrap();
    let first_merge_sha = merged["merge_commit_sha"].as_str().unwrap().to_string();

    // If the cascade did not terminate, this never returns.
    drain_delivery_tracker(&delivery_tracker).await;

    let auto_merged = rg_db::ops::pull_request_ops::find_by_id(&db, waiting.id)
        .await
        .expect("reload the auto-merge PR")
        .expect("PR still exists");
    assert_eq!(
        auto_merged.state, "merged",
        "the merge of PR #1 must run the hooks, and the hooks must auto-merge \
         the PR whose head branch just moved"
    );
    let second_merge_sha = auto_merged
        .merge_commit_sha
        .clone()
        .expect("the auto-merged PR records its merge commit");

    let triggered = ci_engine.triggered.lock().unwrap().clone();
    assert_eq!(
        triggered,
        vec![
            // `main` is the head branch of the waiting PR #2, so the first merge
            // synchronises it — one `pull_request` pipeline, on its own ref.
            (
                first_merge_sha.clone(),
                "refs/pull/2/head".to_string(),
                "pull_request".to_string()
            ),
            (
                first_merge_sha,
                "refs/heads/main".to_string(),
                "push".to_string()
            ),
            // `release` is nobody's head branch, so its move is a push and
            // nothing else.
            (
                second_merge_sha,
                "refs/heads/release".to_string(),
                "push".to_string()
            ),
        ],
        "each branch the chain moved gets exactly one pipeline per event it \
         raises, and the chain stops there — a repeat would mean the work list \
         re-ran a ref move"
    );

    server.abort();
}

/// Ten merges, each of which allows the next one: more than one hook run makes. It
/// leaves the last one unmade, and each of the others has its `push` pipeline. The
/// next regular pass makes the last one, with its pipeline.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_chain_of_merges_longer_than_the_limit_leaves_no_merge_without_its_hooks() {
    let (db, dir) = setup_test_db().await;
    let repo_root = dir.path().join("repos");
    std::fs::create_dir_all(&repo_root).unwrap();
    let ci_engine = Arc::new(RecordingCiEngine::default());
    let mut state = build_test_app_state(db.clone(), repo_root.clone());
    state.ci_engine = ci_engine.clone();
    let app = rg_http::create_router_for_test(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let server = tokio::spawn(async move {
        let _dir = dir;
        axum::serve(listener, app).await.unwrap();
    });
    wait_for_listener(&addr).await;
    let base = format!("http://{addr}");

    let (jwt, user_id) = register_full(&base, "chain", "chain@example.com").await;
    let repo_id = crate::common::create_repo(&base, &jwt, "chain-repo").await;
    let bare_path = repo_root.join("chain/chain-repo.git");
    let _worktree = seed_branches(&bare_path, None);
    let client = reqwest::Client::new();
    let opened = client
        .post(format!("{base}/api/v1/repos/chain/chain-repo/pulls"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({ "title": "first", "head": "feature", "base": "main" }))
        .send()
        .await
        .unwrap();
    assert_eq!(opened.status(), 201, "{}", opened.text().await.unwrap());
    drain_delivery_tracker(&state.delivery_tracker).await;

    let main_sha = git(&["rev-parse", "refs/heads/main"], Some(&bare_path));
    let mut head = "main".to_string();
    for number in 2..=10 {
        let next = format!("step-{number}");
        git(&["branch", &next, "main"], Some(&bare_path));
        let branches = (head.as_str(), next.as_str());
        seed_waiting_auto_merge(&db, repo_id, user_id, number, branches, &main_sha).await;
        head = next;
    }

    let pull = format!("{base}/api/v1/repos/chain/chain-repo/pulls/1");
    let seen = crate::common::head_of(&pull, &jwt).await;
    let merged = client
        .post(format!("{pull}/merge"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({ "strategy": "merge", "head_sha": seen }))
        .send()
        .await
        .unwrap();
    assert_eq!(merged.status(), 200, "{}", merged.text().await.unwrap());
    drain_delivery_tracker(&state.delivery_tracker).await;

    // The pull requests merged by now, each of which must have had its pipeline.
    let merged_with_hooks = || async {
        let ran = ci_engine.triggered.lock().unwrap().clone();
        let mut merged = Vec::new();
        for number in 1..=10 {
            let pr = rg_db::ops::pull_request_ops::find_by_repo_and_number(&db, repo_id, number)
                .await
                .unwrap()
                .unwrap();
            if pr.state != "merged" {
                continue;
            }
            let push = (
                pr.merge_commit_sha.expect("the commit of a merge"),
                format!("refs/heads/{}", pr.base_branch),
                "push".to_string(),
            );
            assert!(ran.contains(&push), "no pipeline for {push:?} in {ran:?}");
            merged.push(number);
        }
        merged
    };
    assert_eq!(merged_with_hooks().await, (1..=9).collect::<Vec<_>>());

    state.run_auto_merges(&mut Default::default()).await;
    drain_delivery_tracker(&state.delivery_tracker).await;
    assert_eq!(merged_with_hooks().await, (1..=10).collect::<Vec<_>>());

    server.abort();
}

/// The half card_87c4912c51ed and card_73a1ec5b32f3 both left behind
/// (card_94dbd5fd4bce): the *error* path of a merge-queue pass.
///
/// A pass merges the queue head over and over, finishing each entry before it
/// looks at the next. Its result — including the base-branch moves whose hooks
/// the caller runs — used to leave the pass only through `Ok`, so a failure on
/// a later entry threw away the merges already made. The branch moved for real,
/// the merge commit got no pipeline, no `push` webhook and no watch
/// notification, and the request answered `5xx` about a *different* pull
/// request, so nothing anywhere recorded that the automation was owed. Now the
/// request answers for its own pull request.
///
/// The second entry is failed with a strategy string no `MergeStrategy` parses:
/// it is one of the `?`s inside the loop, and it fires only on the entry that
/// carries it — which is what makes "the first entry already merged" observable
/// at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_queue_pass_that_fails_later_still_runs_the_hooks_for_what_it_merged() {
    let (db, dir) = setup_test_db().await;
    let repo_root = dir.path().join("repos");
    std::fs::create_dir_all(&repo_root).unwrap();

    let state = build_test_app_state(db.clone(), repo_root.clone());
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

    let (jwt, user_id) = register_full(&base, "queuepart", "queuepart@example.com").await;
    let repo_id = crate::common::create_repo(&base, &jwt, "queue-repo").await;
    let bare_path = repo_root.join("queuepart/queue-repo.git");
    let _worktree = seed_branches(&bare_path, Some("second"));

    let hook = rg_core::webhook::service::create_webhook(
        &db,
        None,
        repo_id,
        &rg_core::webhook::service::CreateWebhookRequest {
            url: "https://hooks.example.invalid/plombir-git".to_string(),
            content_type: None,
            secret: None,
            active: Some(true),
            events: vec!["push".to_string()],
        },
        crate::common::TEST_ENCRYPTION_KEY,
        rg_core::webhook::transport::WebhookTransportPolicy::default(),
    )
    .await
    .expect("register push webhook");

    let client = reqwest::Client::new();
    let opened = client
        .post(format!("{base}/api/v1/repos/queuepart/queue-repo/pulls"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({
            "title": "first in the queue",
            "head": "feature",
            "base": "main",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(opened.status(), 201, "{}", opened.text().await.unwrap());

    // The second pull request only has to reach the failing statement, so it is
    // seeded rather than opened: what it merges is never evaluated.
    let now = chrono::Utc::now();
    let second = rg_db::ops::pull_request_ops::create(
        &db,
        rg_db::entities::pull_request::ActiveModel {
            id: NotSet,
            repo_id: Set(repo_id),
            number: Set(2),
            title: Set("second in the queue".to_string()),
            body: Set(None),
            state: Set("open".to_string()),
            is_draft: Set(false),
            auto_merge_enabled: Set(false),
            auto_merge_strategy: Set(None),
            auto_merge_enabled_by_id: Set(None),
            auto_merge_enabled_at: Set(None),
            author_id: Set(user_id),
            reviewer_id: Set(None),
            head_branch: Set("second".to_string()),
            base_branch: Set("main".to_string()),
            head_sha: Set(Some(git(
                &["rev-parse", "refs/heads/second"],
                Some(&bare_path),
            ))),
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
        },
    )
    .await
    .expect("seed the second pull request");

    // Both entries are queued before anything runs the pass, and their
    // `created_at` is written explicitly: FIFO order is what puts the merge
    // ahead of the failure, and two rows minted in the same millisecond would
    // leave that order to the database.
    let first_entry = rg_db::ops::merge_queue_ops::enqueue(&db, repo_id, 1, user_id, "merge")
        .await
        .expect("enqueue the first pull request")
        .expect("the fixture rows are live");
    let second_entry =
        rg_db::ops::merge_queue_ops::enqueue(&db, repo_id, second.id, user_id, "merge")
            .await
            .expect("enqueue the second pull request")
            .expect("the fixture rows are live");
    let mut ordered: rg_db::entities::merge_queue_entry::ActiveModel = first_entry.clone().into();
    ordered.created_at = Set(now - chrono::Duration::seconds(60));
    sea_orm::ActiveModelTrait::update(ordered, &db)
        .await
        .expect("put the first entry at the head of the queue");
    let mut broken: rg_db::entities::merge_queue_entry::ActiveModel = second_entry.clone().into();
    broken.created_at = Set(now - chrono::Duration::seconds(30));
    // The injection: a strategy nothing parses, reached only after the entry
    // ahead of it has merged.
    broken.strategy = Set("no-such-strategy".to_string());
    sea_orm::ActiveModelTrait::update(broken, &db)
        .await
        .expect("break the second entry");

    // Enqueueing an already-queued pull request adopts its entry untouched and
    // runs the pass — the production producer of this failure.
    let pull = format!("{base}/api/v1/repos/queuepart/queue-repo/pulls/1");
    let head = crate::common::head_of(&pull, &jwt).await;
    let response = client
        .put(format!("{pull}/merge-queue"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({"strategy": "merge", "head_sha": head}))
        .send()
        .await
        .unwrap();
    // The request is about the first pull request, and that one is merged. What
    // broke belongs to the second.
    assert_eq!(response.status(), 200);
    let answer: serde_json::Value = response.json().await.unwrap();
    assert_eq!(answer["entry"]["status"], "merged", "{answer}");
    assert_eq!(answer["process"]["merged"], serde_json::json!([1]));
    let broken = rg_db::ops::merge_queue_ops::find_by_pr(&db, second.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(broken.status, "queued");
    assert!(broken.failing_since.is_some());

    // Its own request says that it is queued and not getting on.
    let pull = format!("{base}/api/v1/repos/queuepart/queue-repo/pulls/2");
    let response = client
        .put(format!("{pull}/merge-queue"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({"strategy": "merge", "head_sha": second.head_sha}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let answer: serde_json::Value = response.json().await.unwrap();
    assert_eq!(answer["entry"]["status"], "queued", "{answer}");
    assert!(answer["process"]["waiting_reason"].is_string(), "{answer}");

    drain_delivery_tracker(&delivery_tracker).await;

    let merged_pr = rg_db::ops::pull_request_ops::find_by_id(&db, 1)
        .await
        .expect("reload the first PR")
        .expect("PR still exists");
    assert_eq!(
        merged_pr.state, "merged",
        "the entry ahead of the failure merged: without that there is no \
         lost hook to observe"
    );
    let merge_sha = merged_pr
        .merge_commit_sha
        .clone()
        .expect("the merged PR records its merge commit");
    assert_eq!(
        git(&["rev-parse", "refs/heads/main"], Some(&bare_path)),
        merge_sha,
        "the merge is the new tip of the base branch, whatever the request answered"
    );

    let deliveries = rg_core::webhook::service::list_deliveries(&db, hook.id)
        .await
        .expect("list webhook deliveries");
    let push_delivery = deliveries
        .iter()
        .find(|delivery| delivery.event == "push")
        .expect(
            "the merge that did happen owes the `push` webhook — a failure on a \
             later queue entry must not silently cancel it",
        );
    let payload: serde_json::Value =
        serde_json::from_str(push_delivery.request_payload.as_deref().unwrap_or("null"))
            .expect("delivery payload is JSON");
    assert_eq!(payload["ref"], "refs/heads/main");
    assert_eq!(payload["after"], merge_sha);

    server.abort();
}

async fn assert_broken_enqueue_event_is_best_effort(event_type: &str, auto_merge_enabled: bool) {
    let (db, dir) = setup_test_db().await;
    let repo_root = dir.path().join("repos");
    std::fs::create_dir_all(&repo_root).unwrap();

    let state = build_test_app_state(db.clone(), repo_root.clone());
    let app = rg_http::create_router_for_test(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let server = tokio::spawn(async move {
        let _dir = dir;
        axum::serve(listener, app).await.unwrap();
    });
    wait_for_listener(&addr).await;
    let base = format!("http://{addr}");

    let owner = if auto_merge_enabled {
        "queueautotimeline"
    } else {
        "queuetimeline"
    };
    let (jwt, user_id) = register_full(&base, owner, &format!("{owner}@example.com")).await;
    let repo_id = crate::common::create_repo(&base, &jwt, "queue-repo").await;
    let bare_path = repo_root.join(format!("{owner}/queue-repo.git"));
    let _worktree = seed_branches(&bare_path, None);

    let client = reqwest::Client::new();
    let opened = client
        .post(format!("{base}/api/v1/repos/{owner}/queue-repo/pulls"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({
            "title": "merge despite a missing timeline row",
            "head": "feature",
            "base": "main",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(opened.status(), 201, "{}", opened.text().await.unwrap());
    let pr = rg_db::ops::pull_request_ops::find_by_repo_and_number(&db, repo_id, 1)
        .await
        .expect("reload the opened pull request")
        .expect("the pull request was created");

    if auto_merge_enabled {
        rg_core::pull_request::enable_auto_merge(
            &db,
            &repo_root,
            repo_id,
            1,
            rg_core::pull_request::MergeStrategy::Merge,
            user_id,
            pr.head_sha.as_deref(),
        )
        .await
        .expect("enable auto-merge before handing ownership to the queue");
    }

    // Break only the event under test. The queue pass writes its own terminal
    // events, and those must stay available so the fixture proves the pass ran.
    db.execute_unprepared(&format!(
        "CREATE TRIGGER pr_events_enqueue_outage BEFORE INSERT ON pr_events \
         WHEN new.event_type = '{event_type}' \
         BEGIN SELECT RAISE(ABORT, 'storage is unavailable'); END;"
    ))
    .await
    .expect("install the enqueue-event write fault");

    let response = client
        .put(format!(
            "{base}/api/v1/repos/{owner}/queue-repo/pulls/1/merge-queue"
        ))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({"strategy": "merge", "head_sha": pr.head_sha}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        200,
        "a missing timeline row cannot undo enqueue or skip its queue pass: {}",
        response.text().await.unwrap()
    );
    let response: serde_json::Value = response.json().await.unwrap();
    assert_eq!(
        response["process"]["merged"],
        serde_json::json!([pr.id]),
        "the successful response must report the queue work this request performed"
    );

    let entry = rg_db::ops::merge_queue_ops::find_by_pr(&db, pr.id)
        .await
        .expect("reload the queue entry")
        .expect("enqueue committed before the event failed");
    assert_eq!(
        entry.status, "merged",
        "the queue pass must have claimed and finished the entry in this request"
    );
    let merged_pr = rg_db::ops::pull_request_ops::find_by_id(&db, pr.id)
        .await
        .expect("reload the pull request")
        .expect("the pull request still exists");
    assert_eq!(merged_pr.state, "merged");

    let events = rg_db::ops::pr_event_ops::list_by_pr(&db, pr.id)
        .await
        .expect("read the surviving timeline events");
    assert!(
        !events.iter().any(|event| event.event_type == event_type),
        "the injected {event_type} write really failed; a vacuous green would hide the defect"
    );
    assert!(
        events
            .iter()
            .any(|event| event.event_type == "merge_queue_merged"),
        "the queue's terminal event proves the processor ran after the injected failure"
    );

    server.abort();
}

/// card_978212cfc268: inserting the queue row is the requested mutation; the
/// timeline row only describes it. A failure in that secondary write must not
/// answer 5xx for a PR that is already queued, and especially must not skip the
/// queue pass that this endpoint promises to run.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_broken_enqueue_timeline_write_still_runs_the_queue() {
    assert_broken_enqueue_event_is_best_effort("merge_queue_enqueued", false).await;
}

/// Queue ownership has already disabled auto-merge before it records why. The
/// missing explanation is a degraded timeline, not permission to leave the PR
/// out of both automatic paths and answer 5xx.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_broken_auto_merge_disabled_timeline_write_still_runs_the_queue() {
    assert_broken_enqueue_event_is_best_effort("auto_merge_disabled", true).await;
}

async fn assert_auto_merge_toggle_survives_broken_timeline(enable: bool) {
    let (db, dir) = setup_test_db().await;
    let repo_root = dir.path().join("repos");
    std::fs::create_dir_all(&repo_root).unwrap();

    let state = build_test_app_state(db.clone(), repo_root.clone());
    let app = rg_http::create_router_for_test(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let server = tokio::spawn(async move {
        let _dir = dir;
        axum::serve(listener, app).await.unwrap();
    });
    wait_for_listener(&addr).await;
    let base = format!("http://{addr}");

    let owner = if enable {
        "enableautotimeline"
    } else {
        "disableautotimeline"
    };
    let (jwt, user_id) = register_full(&base, owner, &format!("{owner}@example.com")).await;
    let repo_id = crate::common::create_repo(&base, &jwt, "auto-repo").await;
    let bare_path = repo_root.join(format!("{owner}/auto-repo.git"));
    let _worktree = seed_branches(&bare_path, None);

    let client = reqwest::Client::new();
    let opened = client
        .post(format!("{base}/api/v1/repos/{owner}/auto-repo/pulls"))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({
            "title": "toggle despite a missing timeline row",
            "head": "feature",
            "base": "main",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(opened.status(), 201, "{}", opened.text().await.unwrap());

    // Keep an enable request in `pending` instead of letting it merge, so the
    // response and the persisted toggle can be inspected independently of git.
    let protection = client
        .post(format!(
            "{base}/api/v1/repos/{owner}/auto-repo/branches/protection"
        ))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({
            "branch_name": "main",
            "require_pr": true,
            "require_approval": true,
            "required_approvals": 1,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        protection.status(),
        201,
        "{}",
        protection.text().await.unwrap()
    );

    if !enable {
        let pull = format!("{base}/api/v1/repos/{owner}/auto-repo/pulls/1");
        let head = crate::common::head_of(&pull, &jwt).await;
        rg_core::pull_request::enable_auto_merge(
            &db,
            &repo_root,
            repo_id,
            1,
            rg_core::pull_request::MergeStrategy::Merge,
            user_id,
            Some(&head),
        )
        .await
        .expect("enable auto-merge before exercising the disable endpoint");
    }

    let event_type = if enable {
        "auto_merge_enabled"
    } else {
        "auto_merge_disabled"
    };
    db.execute_unprepared(&format!(
        "CREATE TRIGGER pr_events_auto_merge_toggle_outage BEFORE INSERT ON pr_events \
         WHEN new.event_type = '{event_type}' \
         BEGIN SELECT RAISE(ABORT, 'storage is unavailable'); END;"
    ))
    .await
    .expect("install the auto-merge timeline write fault");

    let pull = format!("{base}/api/v1/repos/{owner}/auto-repo/pulls/1");
    let head = crate::common::head_of(&pull, &jwt).await;
    let url = format!("{pull}/auto-merge");
    let response = if enable {
        client
            .put(url)
            .bearer_auth(&jwt)
            .json(&serde_json::json!({"strategy": "merge", "head_sha": head}))
            .send()
            .await
            .unwrap()
    } else {
        client.delete(url).bearer_auth(&jwt).send().await.unwrap()
    };
    let status = response.status();
    let body = response.text().await.unwrap();
    assert_eq!(
        status, 200,
        "a missing {event_type} timeline row cannot reject a persisted toggle: {}",
        body
    );
    let response: serde_json::Value = serde_json::from_str(&body).unwrap();
    if enable {
        assert_eq!(response["status"], "pending");
    } else {
        assert_eq!(response["auto_merge_enabled"], false);
    }

    let pr = rg_db::ops::pull_request_ops::find_by_repo_and_number(&db, repo_id, 1)
        .await
        .expect("reload the toggled pull request")
        .expect("the pull request still exists");
    assert_eq!(pr.auto_merge_enabled, enable);
    assert_eq!(pr.auto_merge_strategy.as_deref(), enable.then_some("merge"));
    assert_eq!(pr.auto_merge_enabled_by_id, enable.then_some(user_id));
    assert_eq!(pr.auto_merge_enabled_at.is_some(), enable);

    let events = rg_db::ops::pr_event_ops::list_by_pr(&db, pr.id)
        .await
        .expect("read the surviving timeline events");
    assert!(
        !events.iter().any(|event| event.event_type == event_type),
        "the injected {event_type} write really failed; a vacuous green would hide the defect"
    );

    server.abort();
}

/// card_5d488037d38f: the PR row is the requested mutation and the timeline row
/// describes it. Losing that description must not turn a persisted enable into
/// a 5xx that invites the caller to repeat a request which already took effect.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn enabling_auto_merge_survives_a_broken_timeline_write() {
    assert_auto_merge_toggle_survives_broken_timeline(true).await;
}

/// The inverse transition has the same boundary: once all auto-merge ownership
/// fields are cleared, an unavailable timeline must not claim the disable failed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn disabling_auto_merge_survives_a_broken_timeline_write() {
    assert_auto_merge_toggle_survives_broken_timeline(false).await;
}
