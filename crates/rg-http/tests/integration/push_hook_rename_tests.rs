//! What a push owes reaches the repository it was made to, whatever that one is
//! called by then (card_1e8e51a9cbe8).
//!
//! The hooks run after the client has its answer, and the repository may be
//! renamed before they are done, and its name taken by another one.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use tokio::sync::Notify;

use crate::common::{
    build_test_app_state_with, create_initialised_repo, insert_pull_request, register_full,
    setup_test_db, wait_for_listener, StateOverrides,
};

/// Notes for which ref and in which directory pipelines are asked for, and stands
/// still at the first of them until it is told to go on.
#[derive(Default)]
struct StandingCi {
    asked: Mutex<Vec<(String, PathBuf)>>,
    stood: AtomicBool,
    stands: Notify,
    go_on: Notify,
}

type Answer<'a, T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<T>> + Send + 'a>>;

impl rg_core::ci::CiTrigger for StandingCi {
    fn has_ci_config(&self, _repo_path: &Path, _commit_sha: &str) -> bool {
        true
    }

    fn has_workflow_for_event(&self, _query: rg_core::ci::WorkflowEventQuery<'_>) -> bool {
        true
    }

    fn trigger_pipeline<'a>(
        &'a self,
        params: rg_core::ci::TriggerPipelineParams<'a>,
    ) -> Answer<'a, i64> {
        let asked = (params.ref_name.to_string(), params.repo_path.to_path_buf());
        Box::pin(async move {
            self.asked.lock().unwrap().push(asked);
            if !self.stood.swap(true, Ordering::SeqCst) {
                self.stands.notify_one();
                self.go_on.notified().await;
            }
            Ok(1)
        })
    }

    fn resume_pipeline<'a>(
        &'a self,
        _params: rg_core::ci::ResumePipelineParams<'a>,
    ) -> Answer<'a, ()> {
        Box::pin(async { Ok(()) })
    }
}

fn git(args: &[&str], cwd: &Path) -> String {
    let gateway = rg_git::cli_gateway::global_gateway().as_ref().expect("git");
    let output = gateway.run(args, Some(cwd)).expect("git runs");
    assert!(output.success(), "git {args:?}: {}", output.stderr_str());
    output.stdout_str().trim().to_string()
}

/// `(ref, full_name)` of every push `hook` was sent, in the order of the refs.
async fn pushes_sent_to(db: &rg_db::DatabaseConnection, hook: i64) -> Vec<(String, String)> {
    let deliveries = rg_core::webhook::service::list_deliveries(db, hook)
        .await
        .expect("list the deliveries");
    let mut pushes: Vec<_> = deliveries
        .iter()
        .filter(|delivery| delivery.event == "push")
        .map(|delivery| {
            let body = delivery.request_payload.as_deref().expect("a body");
            let body: serde_json::Value = serde_json::from_str(body).expect("JSON");
            let said = |value: &serde_json::Value| value.as_str().expect("a string").to_string();
            (said(&body["ref"]), said(&body["repository"]["full_name"]))
        })
        .collect();
    pushes.sort();
    pushes
}

/// Two branches are pushed. While the pipeline of a pull request from the first is
/// started, the repository is renamed and another one takes its name.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_hooks_of_a_push_follow_a_repository_that_is_renamed() {
    let (db, dir) = setup_test_db().await;
    let repo_root = dir.path().join("repos");
    std::fs::create_dir_all(&repo_root).unwrap();
    let ci = Arc::new(StandingCi::default());
    let state = build_test_app_state_with(
        db.clone(),
        repo_root.clone(),
        StateOverrides {
            ci_engine: Some(ci.clone()),
            ..Default::default()
        },
    );
    let tracker = state.delivery_tracker.clone();
    let app = rg_http::create_router_for_test(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    wait_for_listener(&addr).await;
    let base = format!("http://{addr}");

    let (session, alice) = register_full(&base, "alice", "alice@example.com").await;
    let http = reqwest::Client::new();
    let ask = |method: reqwest::Method, path: &str, body: serde_json::Value| {
        let request = http
            .request(method, format!("{base}/api/v1/{path}"))
            .bearer_auth(&session)
            .json(&body);
        let path = path.to_string();
        async move {
            let answer = request.send().await.expect("an answer");
            let status = answer.status();
            let said = answer.text().await.expect("a body");
            assert!(status.is_success(), "{path}: {status} {said}");
            serde_json::from_str::<serde_json::Value>(&said).unwrap_or_default()
        }
    };
    let mut hooks = Vec::new();
    let mut ids = Vec::new();
    for repo in ["app", "other"] {
        ids.push(create_initialised_repo(&base, &session, repo).await);
        // Nobody is there to take it: the delivery is written down all the same.
        let hook = ask(
            reqwest::Method::POST,
            &format!("repos/alice/{repo}/hooks"),
            json!({ "url": "https://hooks.example.invalid/all", "events": ["push"] }),
        );
        hooks.push(hook.await["id"].as_i64().expect("a hook id"));
    }
    let pull = insert_pull_request(&db, ids[0], alice, 1).await;
    let token = ask(
        reqwest::Method::POST,
        "users/tokens",
        json!({ "name": "push" }),
    );
    let token = token.await["token"].as_str().expect("a token").to_string();

    let worktree = tempfile::tempdir().unwrap();
    let remote = format!("http://alice:{token}@{addr}/alice/app.git");
    git(&["clone", "-q", &remote, "."], worktree.path());
    let mut commit = vec!["-c", "user.name=A", "-c", "user.email=a@example.com"];
    commit.extend(["commit", "-q", "--allow-empty", "-m", "a change"]);
    git(&commit, worktree.path());
    let pushed = git(&["rev-parse", "HEAD"], worktree.path());
    git(
        &[
            "push",
            "-q",
            &remote,
            "HEAD:refs/heads/feature",
            "HEAD:refs/heads/later",
        ],
        worktree.path(),
    );

    tokio::time::timeout(Duration::from_secs(60), ci.stands.notified())
        .await
        .expect("a pipeline is asked for");
    for (from, to) in [("app", "renamed"), ("other", "app")] {
        ask(
            reqwest::Method::PATCH,
            &format!("repos/alice/{from}"),
            json!({ "name": to }),
        )
        .await;
    }
    ci.go_on.notify_one();
    tracker.close();
    tokio::time::timeout(Duration::from_secs(120), tracker.wait())
        .await
        .expect("the hooks come to their end");

    let asked = |name: &str, git_ref: &str| {
        let path = repo_root.join(format!("alice/{name}.git"));
        (git_ref.to_string(), path)
    };
    assert_eq!(
        *ci.asked.lock().unwrap(),
        [
            asked("app", "refs/pull/1/head"),
            asked("renamed", "refs/heads/feature"),
            asked("renamed", "refs/heads/later"),
        ]
    );
    let told = |git_ref: &str| (git_ref.to_string(), "alice/renamed".to_string());
    assert_eq!(
        pushes_sent_to(&db, hooks[0]).await,
        [told("refs/heads/feature"), told("refs/heads/later")]
    );
    assert_eq!(pushes_sent_to(&db, hooks[1]).await, []);
    let pull = rg_db::ops::pull_request_ops::find_by_id(&db, pull).await;
    let pull = pull.unwrap().expect("it is there");
    assert_eq!(pull.head_sha.as_deref(), Some(pushed.as_str()));
}
