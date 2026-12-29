//! CI waits for a person on what an agent run wrote (ADR-0001 D4,
//! card_f573f8f39585).
//!
//! A run's token writes as its bot. The run never sees the repository's CI
//! secrets, but a pipeline its write started would, and the workflow files on
//! the agent's branch are the agent's to write. So:
//!
//! - none of the three doors an agent writes through — `git push`, a commit
//!   through the contents editor (MCP `write_file` is that route), a review
//!   suggestion it applies — starts a pipeline, while the pull request's head
//!   SHA still follows the write;
//! - the pull request the run opens is that run's for good, and its CI runs
//!   only for the head a person with write access approved — after the token
//!   is gone too;
//! - one run opens one pull request.
//!
//! Each test drives the bot with a plain token first, through the same door:
//! that one must start a pipeline, so a door that starts none for everybody
//! cannot pass for a gate. It does so while no pull request of a run comes from
//! the branch: from then on the branch is the agent's, and a push to it waits
//! for the approval whoever makes it.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sea_orm::{ActiveModelTrait, EntityTrait, Set};

use crate::common::{
    build_test_app_state_with, register_full, register_user, setup_test_db, wait_for_listener,
    StateOverrides,
};

const BOT: &str = "alice-agent";
const PREFIX: &str = "refs/heads/agent/alice-agent/";
const BRANCH: &str = "agent/alice-agent/1-fix";

#[derive(Default)]
struct RecordingCiEngine {
    /// `(trigger_type, ref_name, commit_sha)` of every pipeline asked for.
    triggered: Mutex<Vec<(String, String, String)>>,
}

impl RecordingCiEngine {
    fn take(&self) -> Vec<(String, String, String)> {
        std::mem::take(&mut *self.triggered.lock().unwrap())
    }
}

impl rg_core::ci::CiTrigger for RecordingCiEngine {
    fn has_ci_config(&self, _repo_path: &Path, _commit_sha: &str) -> bool {
        true
    }

    fn has_workflow_for_event(&self, _query: rg_core::ci::WorkflowEventQuery<'_>) -> bool {
        true
    }

    fn trigger_pipeline<'a>(
        &'a self,
        params: rg_core::ci::TriggerPipelineParams<'a>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<i64>> + Send + 'a>> {
        let entry = (
            params.trigger_type.to_string(),
            params.ref_name.to_string(),
            params.commit_sha.to_string(),
        );
        Box::pin(async move {
            let mut triggered = self.triggered.lock().unwrap();
            triggered.push(entry);
            Ok(i64::try_from(triggered.len()).unwrap())
        })
    }

    /// Claims the push as the real engine does, and publishes nothing.
    fn trigger_withheld_push<'a>(
        &'a self,
        params: rg_core::ci::TriggerPipelineParams<'a>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<i64>> + Send + 'a>> {
        Box::pin(async move {
            rg_core::ci::WithheldPushTaken::unless_claimed(
                params.db,
                params.repo_id,
                params.ref_name,
                params.commit_sha,
            )
            .await?;
            self.trigger_pipeline(params).await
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
    assert!(output.success(), "git {args:?}: {}", output.stderr_str());
    output.stdout_str().trim().to_string()
}

struct Fixture {
    base: String,
    db: rg_db::DatabaseConnection,
    state: rg_http::AppState,
    ci: Arc<RecordingCiEngine>,
    alice: String,
    bot_id: i64,
    repo_id: i64,
    repo_root: PathBuf,
    bare: PathBuf,
    http: reqwest::Client,
    _dir: tempfile::TempDir,
}

/// `alice/app` with `main` and the bot's `agent/alice-agent/1-fix`; the bot is
/// a writer, and an agent run of it is in progress with one attempt.
async fn fixture() -> Fixture {
    let (db, dir) = setup_test_db().await;
    let repo_root = dir.path().join("repos");
    std::fs::create_dir_all(&repo_root).unwrap();
    let ci = Arc::new(RecordingCiEngine::default());
    let mut state = build_test_app_state_with(
        db.clone(),
        repo_root.clone(),
        StateOverrides {
            ci_engine: Some(ci.clone()),
            ..StateOverrides::default()
        },
    );
    // The token of an agent run opens nothing on a server without agents.
    state.agents_enabled = true;
    let app = rg_http::create_router_for_test(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    wait_for_listener(&addr).await;
    let base = format!("http://{addr}");

    register_user(&base, "root", "root@example.test", "Qz7$wRtm").await;
    let (alice, alice_id) = register_full(&base, "alice", "alice@example.test").await;
    let http = reqwest::Client::new();

    let repo =
        rg_core::repo::service::create_repo(&db, alice_id, "app", None, true, &repo_root, None)
            .await
            .unwrap();
    let bare = repo_root.join("alice/app.git");
    let worktree = tempfile::tempdir().unwrap();
    let seed = |args: &[&str]| git(args, Some(worktree.path()));
    seed(&["init", "--initial-branch=main"]);
    seed(&["config", "user.name", "Seed"]);
    seed(&["config", "user.email", "seed@example.test"]);
    std::fs::write(worktree.path().join("README.md"), "seed\n").unwrap();
    seed(&["add", "."]);
    seed(&["commit", "-m", "seed"]);
    let bare_arg = bare.to_string_lossy().to_string();
    for refspec in ["main", &format!("main:{BRANCH}")] {
        seed(&["push", &bare_arg, refspec]);
    }
    rg_db::ops::repo_ops::set_default_branch(&db, repo.id, "main")
        .await
        .unwrap();

    let response = http
        .post(format!("{base}/api/v1/users/bots"))
        .bearer_auth(&alice)
        .json(&serde_json::json!({ "username": BOT, "display_name": "Alice's agent" }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201, "{}", response.text().await.unwrap());
    let response = http
        .post(format!("{base}/api/v1/repos/alice/app/collaborators"))
        .bearer_auth(&alice)
        .json(&serde_json::json!({ "username": BOT, "permission": "write" }))
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success(), "add the bot");
    let bot_id = rg_db::ops::user_ops::find_by_username(&db, BOT)
        .await
        .unwrap()
        .expect("the bot exists")
        .id;

    let f = Fixture {
        base,
        db,
        state,
        ci,
        alice,
        bot_id,
        repo_id: repo.id,
        repo_root,
        bare,
        http,
        _dir: dir,
    };
    f.settle().await;
    f.ci.take();
    f
}

impl Fixture {
    /// An agent run of the bot in `alice/app` with one attempt; the attempt's id.
    async fn run_attempt(&self, trigger_key: &str) -> (i64, i64) {
        self.run_attempt_under(trigger_key, None).await
    }

    /// [`Self::run_attempt`] for a run given `write_ref_prefix`, as a run the
    /// server starts always is.
    async fn run_attempt_under(
        &self,
        trigger_key: &str,
        write_ref_prefix: Option<&str>,
    ) -> (i64, i64) {
        let now = chrono::Utc::now();
        let run = rg_db::entities::agent_run::ActiveModel {
            bot_id: Set(self.bot_id),
            repository_id: Set(self.repo_id),
            issue_id: Set(None),
            pull_request_id: Set(None),
            iteration: Set(1),
            triggered_by: Set(1),
            trigger_key: Set(trigger_key.to_string()),
            status: Set("running".to_string()),
            active: Set(Some(true)),
            result_pull_request_id: Set(None),
            failure_reason: Set(None),
            write_ref_prefix: Set(write_ref_prefix.map(str::to_string)),
            created_at: Set(now),
            finished_at: Set(None),
            ..Default::default()
        }
        .insert(&self.db)
        .await
        .expect("record the run");
        let attempt = rg_db::entities::agent_run_attempt::ActiveModel {
            run_id: Set(run.id),
            attempt: Set(1),
            pipeline_id: Set(None),
            created_at: Set(now),
            finished_at: Set(None),
            ..Default::default()
        }
        .insert(&self.db)
        .await
        .expect("record the attempt");
        (run.id, attempt.id)
    }

    /// A token of the bot confined to its prefix — the attempt's when
    /// `attempt` is given, a plain one of the same bot otherwise.
    async fn token(&self, attempt: Option<i64>) -> (i64, String) {
        let issued = rg_core::auth::access_token::issue(
            &self.db,
            rg_core::auth::access_token::NewAccessToken {
                user_id: self.bot_id,
                name: "agent".to_string(),
                scopes: "repo".to_string(),
                expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
                repository_ids: Some(vec![self.repo_id]),
                mcp_tools: None,
                deny_protected_merge: true,
                write_ref_prefix: Some(PREFIX.to_string()),
                allow_git: false,
                agent_run_attempt_id: attempt,
            },
        )
        .await
        .expect("issue the token");
        (issued.token.id, issued.raw)
    }

    /// Wait until every detached post-push hook has finished.
    async fn settle(&self) {
        let tracker = &self.state.delivery_tracker;
        tracker.close();
        tokio::time::timeout(Duration::from_secs(120), tracker.wait())
            .await
            .expect("the post-push hooks drained");
        tracker.reopen();
    }

    fn head(&self, refname: &str) -> String {
        git(
            &[
                "--git-dir",
                self.bare.to_str().unwrap(),
                "rev-parse",
                "--verify",
                refname,
            ],
            None,
        )
    }

    /// Push one new commit onto the bot's branch with `token`; its sha.
    fn push_commit(&self, token: &str, file: &str) -> String {
        self.push_commit_as(BOT, token, BRANCH, file)
    }

    /// Push one new commit onto `branch` as `user` with `token`; its sha.
    fn push_commit_as(&self, user: &str, token: &str, branch: &str, file: &str) -> String {
        let host = self.base.trim_start_matches("http://");
        let remote = format!("http://{user}:{token}@{host}/alice/app.git");
        let dir = tempfile::tempdir().unwrap();
        let checkout = dir.path().join("app");
        git(
            &[
                "clone",
                "--branch",
                branch,
                &remote,
                checkout.to_str().unwrap(),
            ],
            None,
        );
        git(&["config", "user.name", "Agent"], Some(&checkout));
        git(
            &["config", "user.email", "agent@example.test"],
            Some(&checkout),
        );
        std::fs::write(checkout.join(file), format!("{file}\n")).unwrap();
        git(&["add", "."], Some(&checkout));
        git(&["commit", "-m", file], Some(&checkout));
        git(
            &["push", &remote, &format!("HEAD:{branch}")],
            Some(&checkout),
        );
        git(&["rev-parse", "HEAD"], Some(&checkout))
    }

    async fn commit_file(&self, token: &str, path: &str) -> String {
        let response = self
            .http
            .post(format!(
                "{}/api/v1/repos/alice/app/contents/{path}",
                self.base
            ))
            .bearer_auth(token)
            .json(&serde_json::json!({
                "branch": BRANCH, "content": format!("{path}\n"), "message": path,
            }))
            .send()
            .await
            .unwrap();
        assert!(
            response.status().is_success(),
            "{}",
            response.text().await.unwrap()
        );
        self.head(&format!("refs/heads/{BRANCH}"))
    }

    async fn open_pr(&self, token: &str, title: &str) -> reqwest::Response {
        self.http
            .post(format!("{}/api/v1/repos/alice/app/pulls", self.base))
            .bearer_auth(token)
            .json(&serde_json::json!({ "title": title, "head": BRANCH, "base": "main" }))
            .send()
            .await
            .unwrap()
    }

    async fn pr(&self, number: i64) -> rg_db::entities::pull_request::Model {
        rg_db::ops::pull_request_ops::find_by_repo_and_number(&self.db, self.repo_id, number)
            .await
            .unwrap()
            .expect("the pull request exists")
    }

    /// Ask for the pull request's CI the way every trigger does; `true` when a
    /// pipeline was started.
    async fn pull_request_ci_runs(&self, number: i64) -> bool {
        let pr = self.pr(number).await;
        rg_core::pull_request::trigger_pull_request_ci_for_action(
            &self.db,
            &self.repo_root,
            &pr,
            None,
            None,
            &self.state.pipeline_ci(),
            None,
        )
        .await
        .expect("the gate answers")
        .is_some()
    }

    /// Approve the head the pull request has now.
    async fn approve(&self, number: i64) {
        let head = self.pr(number).await.head_sha;
        let response = self
            .http
            .post(format!(
                "{}/api/v1/repos/alice/app/pulls/{number}/ci-approval",
                self.base
            ))
            .bearer_auth(&self.alice)
            .json(&serde_json::json!({ "head_sha": head }))
            .send()
            .await
            .unwrap();
        assert!(
            response.status().is_success(),
            "{}",
            response.text().await.unwrap()
        );
    }

    /// Alice suggests `text` for the first line of `notes.txt` on PR #1.
    async fn suggest(&self, text: &str) -> i64 {
        let head = self.pr(1).await.head_sha;
        let response = self
            .http
            .post(format!(
                "{}/api/v1/repos/alice/app/pulls/1/comments",
                self.base
            ))
            .bearer_auth(&self.alice)
            .json(&serde_json::json!({
                "path": "notes.txt", "line": 1, "side": "RIGHT",
                "body": "Change it", "suggestion": text, "commit_id": head,
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 201, "{}", response.text().await.unwrap());
        response.json::<serde_json::Value>().await.unwrap()["id"]
            .as_i64()
            .unwrap()
    }

    async fn apply_suggestion(&self, token: &str, comment: i64) {
        let response = self
            .http
            .post(format!(
                "{}/api/v1/repos/alice/app/pulls/1/comments/{comment}/suggestion/apply",
                self.base
            ))
            .bearer_auth(token)
            .json(&serde_json::json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    }

    async fn set_auto_merge(&self, number: i64) -> serde_json::Value {
        let head = self.pr(number).await.head_sha;
        let response = self
            .http
            .put(format!(
                "{}/api/v1/repos/alice/app/pulls/{number}/auto-merge",
                self.base
            ))
            .bearer_auth(&self.alice)
            .json(&serde_json::json!({ "strategy": "merge", "head_sha": head }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
        response.json().await.unwrap()
    }

    /// The timeline events of PR #1 named `event_type`, with their metadata.
    async fn pr_events(&self, event_type: &str) -> Vec<serde_json::Value> {
        use sea_orm::{ColumnTrait, QueryFilter};
        let pr = self.pr(1).await;
        rg_db::entities::pr_event::Entity::find()
            .filter(rg_db::entities::pr_event::Column::PrId.eq(pr.id))
            .filter(rg_db::entities::pr_event::Column::EventType.eq(event_type))
            .all(&self.db)
            .await
            .unwrap()
            .into_iter()
            .map(|event| serde_json::from_str(&event.metadata).unwrap())
            .collect()
    }

    fn events(entries: &[(String, String, String)]) -> Vec<&str> {
        entries.iter().map(|(event, _, _)| event.as_str()).collect()
    }
}

/// `git push`: the agent's push starts nothing, and its pull request's head
/// follows it. The same push with a plain token of the bot is a `push`
/// pipeline, until the branch is that of a run's pull request.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agent_push_starts_no_pipeline_and_still_moves_the_head() {
    let f = fixture().await;
    let (_, attempt) = f.run_attempt("push").await;
    let (_, agent) = f.token(Some(attempt)).await;
    let (_, plain) = f.token(None).await;

    let control = f.push_commit(&plain, "plain.txt");
    f.settle().await;
    assert!(
        f.ci.take()
            .iter()
            .any(|(event, _, sha)| event == "push" && *sha == control),
        "the control push with a plain token started no push pipeline"
    );
    f.push_commit(&agent, "first.txt");
    f.settle().await;
    let triggered = f.ci.take();
    assert!(
        triggered.is_empty(),
        "an agent's push started CI: {triggered:?}"
    );

    let response = f.open_pr(&agent, "agent work").await;
    assert_eq!(response.status(), 201, "{}", response.text().await.unwrap());
    f.settle().await;
    assert!(
        f.ci.take().is_empty(),
        "opening the agent's pull request ran CI"
    );

    for (who, token) in [("an agent", &agent), ("a plain token", &plain)] {
        let sha = f.push_commit(token, &format!("{who}.txt"));
        f.settle().await;
        let triggered = f.ci.take();
        assert!(
            triggered.is_empty(),
            "the push of {who} to an agent's branch started CI: {triggered:?}"
        );
        assert_eq!(
            f.pr(1).await.head_sha.as_deref(),
            Some(sha.as_str()),
            "the push of {who} did not move the pull request's head"
        );
    }
}

/// The contents editor — the route MCP `write_file` calls.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agent_editor_commit_starts_no_pipeline_and_still_moves_the_head() {
    let f = fixture().await;
    let (_, attempt) = f.run_attempt("write-file").await;
    let (_, agent) = f.token(Some(attempt)).await;
    let (_, plain) = f.token(None).await;

    let control = f.commit_file(&plain, "plain.txt").await;
    f.settle().await;
    assert!(
        f.ci.take()
            .iter()
            .any(|(event, _, sha)| event == "push" && *sha == control),
        "the control commit with a plain token started no push pipeline"
    );
    f.commit_file(&agent, "first.txt").await;
    f.settle().await;
    let triggered = f.ci.take();
    assert!(
        triggered.is_empty(),
        "an agent's editor commit started CI: {triggered:?}"
    );

    assert_eq!(f.open_pr(&agent, "agent work").await.status(), 201);
    f.settle().await;
    f.ci.take();
    let sha = f.commit_file(&agent, "agent.txt").await;
    f.settle().await;
    let triggered = f.ci.take();
    assert!(
        triggered.is_empty(),
        "an agent's editor commit started CI: {triggered:?}"
    );
    assert_eq!(f.pr(1).await.head_sha.as_deref(), Some(sha.as_str()));
}

/// A review suggestion the agent applies to the pull request its run iterates
/// on. The control comes before the run takes that pull request up: afterwards
/// nobody's commit there starts a pipeline.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agent_applied_suggestion_starts_no_pipeline_and_still_moves_the_head() {
    let f = fixture().await;
    let (run_id, attempt) = f.run_attempt("suggestion").await;
    let (_, agent) = f.token(Some(attempt)).await;
    let (_, plain) = f.token(None).await;
    // Something on the branch to suggest against.
    f.commit_file(&plain, "notes.txt").await;
    assert_eq!(f.open_pr(&f.alice, "a person's").await.status(), 201);
    f.settle().await;
    f.ci.take();

    let first = f.suggest("first\n").await;
    f.apply_suggestion(&plain, first).await;
    f.settle().await;
    let control = f.head(&format!("refs/heads/{BRANCH}"));
    assert!(
        f.ci.take()
            .iter()
            .any(|(event, _, sha)| event == "push" && *sha == control),
        "the control suggestion with a plain token started no push pipeline"
    );

    rg_db::entities::agent_run::ActiveModel {
        id: Set(run_id),
        pull_request_id: Set(Some(f.pr(1).await.id)),
        ..Default::default()
    }
    .update(&f.db)
    .await
    .expect("the run takes the pull request up");

    let second = f.suggest("second\n").await;
    f.apply_suggestion(&agent, second).await;
    f.settle().await;
    let triggered = f.ci.take();
    assert!(
        triggered.is_empty(),
        "an agent's applied suggestion started CI: {triggered:?}"
    );
    let head = f.head(&format!("refs/heads/{BRANCH}"));
    assert_ne!(head, control, "the suggestion was not committed");
    assert_eq!(f.pr(1).await.head_sha.as_deref(), Some(head.as_str()));
}

/// The pull request the run opened waits for a person's approval of exactly
/// its head, every head, and after the run's token is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_agents_pull_request_runs_ci_only_for_an_approved_head() {
    let f = fixture().await;
    let (run_id, attempt) = f.run_attempt("gate").await;
    let (token_id, agent) = f.token(Some(attempt)).await;
    assert_eq!(f.open_pr(&agent, "agent work").await.status(), 201);
    f.settle().await;
    assert!(f.ci.take().is_empty(), "CI ran on the agent's opened head");

    let pr = f.pr(1).await;
    let run = rg_db::entities::agent_run::Entity::find_by_id(run_id)
        .one(&f.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        run.result_pull_request_id,
        Some(pr.id),
        "the run does not name its pull request"
    );
    assert!(
        !f.pull_request_ci_runs(1).await,
        "an unapproved agent head ran"
    );

    f.approve(1).await;
    f.settle().await;
    let released = f.ci.take();
    assert_eq!(
        Fixture::events(&released),
        ["push", "pull_request"],
        "approving the agent's head did not run its CI"
    );
    let head = pr.head_sha.clone().unwrap();
    assert_eq!(released[0].1, format!("refs/heads/{BRANCH}"));
    assert!(
        released.iter().all(|(_, _, sha)| *sha == head),
        "{released:?}"
    );

    // A new head is a new question.
    f.push_commit(&agent, "more.txt");
    f.settle().await;
    assert!(f.ci.take().is_empty());
    assert!(
        !f.pull_request_ci_runs(1).await,
        "the approval of the old head released the new one"
    );

    // The token goes when the run ends; the gate stays.
    rg_db::entities::access_token::Entity::delete_by_id(token_id)
        .exec(&f.db)
        .await
        .unwrap();
    assert!(
        !f.pull_request_ci_runs(1).await,
        "the gate went with the token"
    );
    f.approve(1).await;
    f.settle().await;
    assert_eq!(Fixture::events(&f.ci.take()), ["push", "pull_request"]);

    // The branch's own pipeline runs once for a commit, whatever asks for the
    // pull request's again.
    assert!(f.pull_request_ci_runs(1).await);
    assert_eq!(Fixture::events(&f.ci.take()), ["pull_request"]);

    // So it does for a commit whose push had its pipeline before the branch was
    // an agent's.
    f.push_commit_as("alice", &f.alice, BRANCH, "last.txt");
    f.settle().await;
    rg_db::entities::pipeline::ActiveModel {
        repo_id: Set(f.repo_id),
        commit_sha: Set(f.pr(1).await.head_sha.unwrap()),
        ref_name: Set(format!("refs/heads/{BRANCH}")),
        status: Set("success".to_string()),
        trigger_type: Set("push".to_string()),
        ..Default::default()
    }
    .insert(&f.db)
    .await
    .unwrap();
    f.approve(1).await;
    f.settle().await;
    assert_eq!(Fixture::events(&f.ci.take()), ["pull_request"]);
}

/// One run, one pull request: a second one would carry the same agent's code
/// past the gate the first is held by.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_run_opens_one_pull_request() {
    let f = fixture().await;
    let (run_id, attempt) = f.run_attempt("one-pr").await;
    let (_, agent) = f.token(Some(attempt)).await;
    assert_eq!(f.open_pr(&agent, "first").await.status(), 201);
    let first = f.pr(1).await;

    git(
        &[
            "--git-dir",
            f.bare.to_str().unwrap(),
            "branch",
            "agent/alice-agent/2-more",
            "main",
        ],
        None,
    );
    let second = f
        .http
        .post(format!("{}/api/v1/repos/alice/app/pulls", f.base))
        .bearer_auth(&agent)
        .json(&serde_json::json!({
            "title": "second", "head": "agent/alice-agent/2-more", "base": "main",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(second.status(), 409, "{}", second.text().await.unwrap());
    assert!(
        rg_db::ops::pull_request_ops::find_by_repo_and_number(&f.db, f.repo_id, 2)
            .await
            .unwrap()
            .is_none(),
        "the refused pull request was stored"
    );

    // The refusal above is the up-front check. Behind it the link itself is
    // conditional, which is what holds when two pull requests race out of
    // one run past that check: the second link is refused, the first kept.
    assert!(
        !rg_db::ops::agent_run_ops::record_opened_pull_request(&f.db, run_id, first.id + 1000)
            .await
            .unwrap(),
        "a run's pull request was replaced"
    );
    let run = rg_db::entities::agent_run::Entity::find_by_id(run_id)
        .one(&f.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(run.result_pull_request_id, Some(first.id));
}

/// A pull request that could neither be linked to its run nor taken back is
/// still there, so its head stays on a ref (card_67ac65da9504). One that was
/// taken back leaves none.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pull_request_that_could_not_be_taken_back_keeps_its_head() {
    use sea_orm::ConnectionTrait;

    let f = fixture().await;
    let (_, attempt) = f.run_attempt("unlinked").await;
    let (_, agent) = f.token(Some(attempt)).await;
    let head = f.head(&format!("refs/heads/{BRANCH}"));
    let held = || {
        git(
            &["for-each-ref", "--format=%(objectname)", "refs/plombir/"],
            Some(&f.bare),
        )
    };
    f.db.execute_unprepared(
        "CREATE TRIGGER agent_run_link_outage BEFORE UPDATE ON agent_runs \
         WHEN new.result_pull_request_id IS NOT NULL \
         BEGIN SELECT RAISE(ABORT, 'storage is unavailable'); END;",
    )
    .await
    .unwrap();

    let refused = f.open_pr(&agent, "taken back").await.status();
    assert!(refused.is_server_error(), "{refused}");
    let pull_requests = || rg_db::entities::pull_request::Entity::find().all(&f.db);
    assert!(pull_requests().await.unwrap().is_empty());
    assert_eq!(held(), "", "the control: nobody needs this head");

    f.db.execute_unprepared(
        "CREATE TRIGGER pull_request_delete_outage BEFORE DELETE ON pull_requests \
         BEGIN SELECT RAISE(ABORT, 'storage is unavailable'); END;",
    )
    .await
    .unwrap();

    let refused = f.open_pr(&agent, "left behind").await.status();
    assert!(refused.is_server_error(), "{refused}");
    let left = pull_requests().await.unwrap();
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(left[0].head_sha.as_deref(), Some(head.as_str()));
    assert_eq!(held(), head, "the row names a commit no ref keeps");
}

/// A person's merge consent is for the head they saw (card_07ec0cf0c06a).
///
/// Alice turns auto-merge on for the agent's pull request; the gate keeps it
/// pending, since nobody has approved the head's CI. Then the agent pushes a
/// new head and Alice releases that head's CI. Had the consent survived the
/// push, the next merge evaluation — what a green pipeline runs — would merge
/// a version she never agreed to merge. The same push with a plain token of
/// the bot leaves the consent alone, so the withdrawal is the agent's move,
/// not any push.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agent_push_withdraws_the_auto_merge_a_person_enabled() {
    let f = fixture().await;
    let (_, attempt) = f.run_attempt("auto-merge").await;
    let (_, agent) = f.token(Some(attempt)).await;
    let (_, plain) = f.token(None).await;
    assert_eq!(f.open_pr(&agent, "agent work").await.status(), 201);
    f.settle().await;

    let enabled = f.set_auto_merge(1).await;
    assert_eq!(enabled["status"], "pending", "{enabled}");
    assert!(f.pr(1).await.auto_merge_enabled);

    // Control: the bot's plain token is not an agent run.
    f.push_commit(&plain, "plain.txt");
    f.settle().await;
    assert!(
        f.pr(1).await.auto_merge_enabled,
        "a push that was not an agent run's withdrew the consent"
    );

    let head = f.push_commit(&agent, "agent.txt");
    f.settle().await;
    let pr = f.pr(1).await;
    assert_eq!(pr.head_sha.as_deref(), Some(head.as_str()));
    assert!(
        !pr.auto_merge_enabled,
        "auto-merge outlived the agent's push"
    );
    let disabled = f.pr_events("auto_merge_disabled").await;
    assert_eq!(disabled.len(), 1, "{disabled:?}");
    assert_eq!(disabled[0]["reason"], "agent_push");
    assert_eq!(disabled[0]["agent_run_attempt_id"], attempt);

    // Alice releases the new head's CI; whatever evaluates merges next must
    // not merge it.
    f.approve(1).await;
    f.settle().await;
    f.state
        .evaluate_merges_and_spawn_hooks(f.repo_id, &head, None)
        .await;
    f.settle().await;
    let pr = f.pr(1).await;
    assert_eq!(pr.state, "open", "the agent's new head was merged");
    assert_ne!(
        f.head("refs/heads/main"),
        head,
        "main moved to the agent's head"
    );
}

/// The merge queue is the other merge consent, and goes the same way.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agent_push_takes_its_pull_request_out_of_the_merge_queue() {
    let f = fixture().await;
    let (_, attempt) = f.run_attempt("merge-queue").await;
    let (_, agent) = f.token(Some(attempt)).await;
    assert_eq!(f.open_pr(&agent, "agent work").await.status(), 201);
    f.settle().await;

    let repository = rg_db::ops::repo_ops::find_by_id(&f.db, f.repo_id)
        .await
        .unwrap()
        .unwrap();
    let alice_id = rg_db::ops::user_ops::find_by_username(&f.db, "alice")
        .await
        .unwrap()
        .unwrap()
        .id;
    let pr = f.pr(1).await;
    let entry = rg_core::pull_request::merge_queue::enqueue(
        &f.db,
        &repository,
        &pr,
        alice_id,
        rg_core::pull_request::MergeStrategy::Merge,
        pr.head_sha.as_deref(),
    )
    .await
    .expect("enqueue the agent's pull request");
    assert_eq!(entry.status, "queued");

    f.push_commit(&agent, "agent.txt");
    f.settle().await;
    let entry = rg_db::ops::merge_queue_ops::find_by_pr(&f.db, f.pr(1).await.id)
        .await
        .unwrap()
        .expect("the entry is kept on record");
    assert_eq!(
        entry.status, "canceled",
        "the queue kept a head nobody enqueued"
    );
    let canceled = f.pr_events("merge_queue_canceled").await;
    assert_eq!(canceled.len(), 1, "{canceled:?}");
    assert_eq!(canceled[0]["reason"], "agent_push");
}

/// A pull request a person opens from a branch the agent pushed to is held
/// like the agent's own (card_49c845088d31): the person vouches for opening
/// it, not for the workflow files the agent left on the branch. The run's
/// write prefix is what says so, after its token is gone. A person's pull
/// request from a branch no run could write runs CI as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pull_request_a_person_opens_from_an_agents_branch_waits_for_approval() {
    let f = fixture().await;
    let (_, attempt) = f.run_attempt_under("human-pr", Some(PREFIX)).await;
    let (_, agent) = f.token(Some(attempt)).await;
    f.push_commit(&agent, "agent.txt");
    f.settle().await;
    assert!(f.ci.take().is_empty());
    // The attempt ends; its token goes with it.
    assert!(
        rg_core::auth::access_token::revoke_for_agent_run_attempt(&f.db, attempt)
            .await
            .unwrap()
    );

    git(
        &[
            "--git-dir",
            f.bare.to_str().unwrap(),
            "branch",
            "feature",
            "main",
        ],
        None,
    );
    let control = f
        .http
        .post(format!("{}/api/v1/repos/alice/app/pulls", f.base))
        .bearer_auth(&f.alice)
        .json(&serde_json::json!({ "title": "mine", "head": "feature", "base": "main" }))
        .send()
        .await
        .unwrap();
    assert_eq!(control.status(), 201, "{}", control.text().await.unwrap());
    f.settle().await;
    assert_eq!(
        Fixture::events(&f.ci.take()),
        ["pull_request"],
        "a person's own pull request did not run CI"
    );

    assert_eq!(
        f.open_pr(&f.alice, "from the agent's branch")
            .await
            .status(),
        201
    );
    f.settle().await;
    let triggered = f.ci.take();
    assert!(
        triggered.is_empty(),
        "opening a pull request from the agent's branch ran CI: {triggered:?}"
    );
    assert!(
        !f.pull_request_ci_runs(2).await,
        "an unapproved head of the agent's branch ran"
    );

    f.approve(2).await;
    f.settle().await;
    assert_eq!(Fixture::events(&f.ci.take()), ["push", "pull_request"]);
}

/// A person's push onto a branch an agent run writes starts no `push`
/// pipeline (card_12f264c1f2d6). The person who adds one line on top of
/// `agent/<bot>/…` vouches for that line, not for the workflow files the agent
/// left under it; CI for that branch goes through its pull request, the way
/// the pull request gate above holds it. The same person's push onto a branch
/// no run writes is a `push` pipeline as before, so a hook that starts none for
/// anybody cannot pass for the gate.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_persons_push_onto_an_agents_branch_starts_no_push_pipeline() {
    let f = fixture().await;
    let (_, attempt) = f.run_attempt_under("human-push", Some(PREFIX)).await;
    let (_, agent) = f.token(Some(attempt)).await;
    f.push_commit(&agent, "agent.txt");
    f.settle().await;
    assert!(f.ci.take().is_empty());
    // The run ends; what it pushed stays on the branch.
    assert!(
        rg_core::auth::access_token::revoke_for_agent_run_attempt(&f.db, attempt)
            .await
            .unwrap()
    );

    git(
        &[
            "--git-dir",
            f.bare.to_str().unwrap(),
            "branch",
            "feature",
            "main",
        ],
        None,
    );
    let control = f.push_commit_as("alice", &f.alice, "feature", "mine.txt");
    f.settle().await;
    assert!(
        f.ci.take()
            .iter()
            .any(|(event, refname, sha)| event == "push"
                && refname == "refs/heads/feature"
                && *sha == control),
        "a person's push onto their own branch started no push pipeline"
    );

    let sha = f.push_commit_as("alice", &f.alice, BRANCH, "on-top.txt");
    f.settle().await;
    let triggered = f.ci.take();
    assert!(
        triggered.is_empty(),
        "a person's push onto the agent's branch ran CI: {triggered:?}"
    );
    assert_eq!(
        f.head(&format!("refs/heads/{BRANCH}")),
        sha,
        "the person's push did not land"
    );
}

/// All first runs of a bot write under one prefix, so a later run's token
/// reached the branch of a pull request an earlier run opened. The head of an
/// open pull request that is not the run's own is held from it — by `git push`
/// and by the server's own doors alike — while the run that opened it keeps
/// pushing to it, and the later run keeps every other branch under the prefix.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_later_run_may_not_move_the_branch_of_an_earlier_runs_pull_request() {
    let f = fixture().await;
    let (first_run, first) = f.run_attempt_under("first", Some(PREFIX)).await;
    let (_, first_token) = f.token(Some(first)).await;
    f.push_commit(&first_token, "first.txt");
    assert_eq!(f.open_pr(&first_token, "first run").await.status(), 201);
    f.push_commit(&first_token, "again.txt");
    f.settle().await;
    assert!(rg_db::ops::agent_run_ops::finish_run(
        &f.db,
        first_run,
        "succeeded",
        None,
        chrono::Utc::now()
    )
    .await
    .unwrap());
    let head = format!("refs/heads/{BRANCH}");
    let reviewed = f.head(&head);

    let (_, second) = f.run_attempt_under("second", Some(PREFIX)).await;
    let (_, second_token) = f.token(Some(second)).await;
    let gateway = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
    let host = f.base.trim_start_matches("http://");
    let remote = format!("http://{BOT}:{second_token}@{host}/alice/app.git");
    let dir = tempfile::tempdir().unwrap();
    let checkout = dir.path().join("app");
    git(
        &[
            "clone",
            "--branch",
            "main",
            &remote,
            checkout.to_str().unwrap(),
        ],
        None,
    );
    git(&["config", "user.name", "Second"], Some(&checkout));
    git(
        &["config", "user.email", "second@example.test"],
        Some(&checkout),
    );
    std::fs::write(checkout.join("replaced.txt"), "replaced\n").unwrap();
    git(&["add", "."], Some(&checkout));
    git(&["commit", "-m", "replace"], Some(&checkout));
    let forced = gateway
        .run(
            &["push", "--force", &remote, &format!("HEAD:{head}")],
            Some(&checkout),
        )
        .unwrap();
    assert!(
        !forced.success(),
        "a later run force-pushed an earlier run's pull request branch"
    );
    let deleted = gateway
        .run(&["push", &remote, &format!(":{head}")], Some(&checkout))
        .unwrap();
    assert!(
        !deleted.success(),
        "a later run deleted an earlier run's pull request branch"
    );
    let encoded = BRANCH.replace('/', "%2F");
    let removed = f
        .http
        .delete(format!(
            "{}/api/v1/repos/alice/app/branches/{encoded}",
            f.base
        ))
        .bearer_auth(&second_token)
        .send()
        .await
        .unwrap();
    assert_eq!(removed.status(), 403, "{}", removed.text().await.unwrap());
    let committed = f
        .http
        .post(format!(
            "{}/api/v1/repos/alice/app/contents/injected.txt",
            f.base
        ))
        .bearer_auth(&second_token)
        .json(&serde_json::json!({
            "branch": BRANCH, "content": "injected\n", "message": "injected",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        committed.status(),
        403,
        "{}",
        committed.text().await.unwrap()
    );
    f.settle().await;
    assert_eq!(f.head(&head), reviewed, "the reviewed head moved");

    let own_branch = gateway
        .run(
            &["push", &remote, "HEAD:refs/heads/agent/alice-agent/2-fix"],
            Some(&checkout),
        )
        .unwrap();
    assert!(own_branch.success(), "{}", own_branch.stderr_str());
    f.settle().await;
}

/// A CI approval names the head the person reviewed: a push that lands while
/// they read the diff is answered `409` and nothing is approved, and the head
/// they did read is approved as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_ci_approval_of_a_head_that_moved_approves_nothing() {
    let f = fixture().await;
    let (_, attempt) = f.run_attempt_under("approve", Some(PREFIX)).await;
    let (_, token) = f.token(Some(attempt)).await;
    let reviewed = f.push_commit(&token, "reviewed.txt");
    assert_eq!(f.open_pr(&token, "agent").await.status(), 201);
    f.settle().await;
    let moved = f.push_commit(&token, "moved.txt");
    f.settle().await;
    assert_eq!(f.pr(1).await.head_sha.as_deref(), Some(moved.as_str()));

    let approve = |head: String| {
        f.http
            .post(format!(
                "{}/api/v1/repos/alice/app/pulls/1/ci-approval",
                f.base
            ))
            .bearer_auth(&f.alice)
            .json(&serde_json::json!({ "head_sha": head }))
            .send()
    };
    let stale = approve(reviewed).await.unwrap();
    assert_eq!(stale.status(), 409, "{}", stale.text().await.unwrap());
    assert_eq!(
        f.pr(1).await.ci_approved_sha,
        None,
        "a head the person did not review was approved"
    );
    let current = approve(moved.clone()).await.unwrap();
    assert_eq!(current.status(), 200, "{}", current.text().await.unwrap());
    assert_eq!(
        f.pr(1).await.ci_approved_sha.as_deref(),
        Some(moved.as_str())
    );
    f.settle().await;
}

/// People beside `alice/app` for the tests of who may approve, and the rule
/// that asks one of them (F24, card_1b189c69b5ec).
struct Reviewers<'a> {
    f: &'a Fixture,
    bob: String,
    carol: String,
    /// Reads the repository and nothing more.
    eve: String,
}

/// `bob` and `carol` write, `eve` reads, and `main` takes pull requests only,
/// each with one approval.
async fn reviewers(f: &Fixture) -> Reviewers<'_> {
    let mut tokens = Vec::new();
    for (name, permission) in [("bob", "write"), ("carol", "write"), ("eve", "read")] {
        let (token, _) = register_full(&f.base, name, &format!("{name}@example.test")).await;
        f.api(
            &f.alice,
            reqwest::Method::POST,
            "/collaborators",
            serde_json::json!({ "username": name, "permission": permission }),
        )
        .await;
        tokens.push(token);
    }
    let [bob, carol, eve] = tokens.try_into().unwrap();
    let rule = f
        .api(
            &f.alice,
            reqwest::Method::POST,
            "/branches/protection",
            serde_json::json!({
                "branch_name": "main", "require_pr": true,
                "require_approval": true, "required_approvals": 1,
            }),
        )
        .await;
    assert_eq!(rule.0, 201, "{}", rule.1);
    Reviewers { f, bob, carol, eve }
}

impl Fixture {
    /// One request to `alice/app`: the status and the body.
    async fn api(
        &self,
        token: &str,
        method: reqwest::Method,
        path: &str,
        body: serde_json::Value,
    ) -> (u16, serde_json::Value) {
        let response = self
            .http
            .request(
                method,
                format!("{}/api/v1/repos/alice/app{path}", self.base),
            )
            .bearer_auth(token)
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = response.status().as_u16();
        (status, response.json().await.unwrap_or_default())
    }

    /// A token `session`'s account pushes with.
    async fn push_token(&self, session: &str) -> String {
        let response = self
            .http
            .post(format!("{}/api/v1/users/tokens", self.base))
            .bearer_auth(session)
            .json(&serde_json::json!({ "name": "push" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 201, "{}", response.text().await.unwrap());
        response.json::<serde_json::Value>().await.unwrap()["token"]
            .as_str()
            .unwrap()
            .to_string()
    }

    /// Commit `file` on top of `from` as `email` and push it to `to` with
    /// `git push <remote>` of `user`, or straight into the bare repository —
    /// a push the server saw nothing of — without one. `message` is the
    /// commit's whole message.
    fn commit_and_push(
        &self,
        user: Option<(&str, &str)>,
        from: &str,
        to: &str,
        email: &str,
        file: &str,
        message: &str,
    ) -> String {
        let remote = match user {
            Some((name, token)) => self.remote("alice/app", name, token),
            None => self.bare.to_string_lossy().to_string(),
        };
        self.commit_and_push_to(&remote, from, to, email, file, message)
    }

    /// `repo` over HTTP as `user`.
    fn remote(&self, repo: &str, user: &str, token: &str) -> String {
        let host = self.base.trim_start_matches("http://");
        format!("http://{user}:{token}@{host}/{repo}.git")
    }

    /// [`Self::commit_and_push`] in the repository at `remote`.
    fn commit_and_push_to(
        &self,
        remote: &str,
        from: &str,
        to: &str,
        email: &str,
        file: &str,
        message: &str,
    ) -> String {
        let dir = tempfile::tempdir().unwrap();
        let checkout = dir.path().join("app");
        git(
            &[
                "clone",
                "--quiet",
                "--branch",
                from,
                remote,
                checkout.to_str().unwrap(),
            ],
            None,
        );
        let run = |args: &[&str]| git(args, Some(&checkout));
        run(&["config", "user.name", "Somebody"]);
        run(&["config", "user.email", email]);
        std::fs::write(checkout.join(file), format!("{file}\n")).unwrap();
        run(&["add", "."]);
        run(&["commit", "--quiet", "-m", message]);
        run(&["push", "--quiet", "--force", remote, &format!("HEAD:{to}")]);
        run(&["rev-parse", "HEAD"])
    }
}

impl Reviewers<'_> {
    /// One more account that may write; its session.
    async fn another_writer(&self, name: &str) -> String {
        let f = self.f;
        let (token, _) = register_full(&f.base, name, &format!("{name}@example.test")).await;
        let (status, body) = f
            .api(
                &f.alice,
                reqwest::Method::POST,
                "/collaborators",
                serde_json::json!({ "username": name, "permission": "write" }),
            )
            .await;
        assert!(status < 300, "{status}: {body}");
        token
    }

    /// Open a pull request of `head` into `main` as `token`.
    async fn open(&self, token: &str, head: &str) -> i64 {
        self.f.settle().await;
        let (status, body) = self
            .f
            .api(
                token,
                reqwest::Method::POST,
                "/pulls",
                serde_json::json!({ "title": head, "head": head, "base": "main" }),
            )
            .await;
        assert_eq!(status, 201, "{body}");
        body["number"].as_i64().unwrap()
    }

    async fn review(&self, token: &str, number: i64, action: &str) -> serde_json::Value {
        self.f.settle().await;
        let (status, body) = self
            .f
            .api(
                token,
                reqwest::Method::POST,
                &format!("/pulls/{number}/reviews"),
                serde_json::json!({ "action": action, "body": "seen" }),
            )
            .await;
        assert_eq!(status, 201, "{body}");
        body
    }

    async fn merge(&self, number: i64) -> (u16, String) {
        self.f.settle().await;
        let (status, body) = self
            .f
            .api(
                &self.f.alice,
                reqwest::Method::POST,
                &format!("/pulls/{number}/merge"),
                serde_json::json!({ "strategy": "merge" }),
            )
            .await;
        (status, body.to_string())
    }

    /// The approvals recorded so far do not open the gate, and the refusal
    /// says `why` one of them does not.
    async fn assert_held(&self, number: i64, why: &str) {
        let (status, body) = self.merge(number).await;
        assert_eq!(status, 403, "an approval that must not count did: {body}");
        assert!(
            body.contains("got 0") && body.contains(why),
            "expected {why:?} in {body}"
        );
    }

    async fn assert_merges(&self, number: i64) {
        let (status, body) = self.merge(number).await;
        assert_eq!(status, 200, "{body}");
    }
}

/// F24: the person whose commits a pull request carries approved them, because
/// somebody else had opened it — any account that can read the repository may.
/// The commits name nobody the server knows, so only the push tells.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn whoever_pushed_the_commits_does_not_approve_them() {
    let f = fixture().await;
    let people = reviewers(&f).await;
    let push = f.push_token(&people.bob).await;
    f.commit_and_push(
        Some(("bob", &push)),
        "main",
        "feature",
        "somebody@elsewhere.test",
        "bob.txt",
        "bob's change",
    );
    let number = people.open(&people.eve, "feature").await;
    people.review(&people.bob, number, "approve").await;
    people.assert_held(number, "bob pushed").await;

    people.review(&people.carol, number, "approve").await;
    people.assert_merges(number).await;
}

/// Everybody who brought a commit that is in the pull request now, not only
/// the last one to push, and whichever branch they brought it on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_earlier_pusher_does_not_approve_what_a_later_one_pushed_on_top() {
    let f = fixture().await;
    let people = reviewers(&f).await;
    let bob = f.push_token(&people.bob).await;
    let carol = f.push_token(&people.carol).await;
    f.commit_and_push(
        Some(("bob", &bob)),
        "main",
        "bobs-own",
        "somebody@elsewhere.test",
        "bob.txt",
        "bob's change",
    );
    f.commit_and_push(
        Some(("carol", &carol)),
        "bobs-own",
        "feature",
        "somebody@elsewhere.test",
        "carol.txt",
        "carol's change on top",
    );
    let number = people.open(&people.eve, "feature").await;
    people.review(&people.bob, number, "approve").await;
    people.assert_held(number, "bob pushed").await;
    people.review(&people.carol, number, "approve").await;
    people.assert_held(number, "carol pushed").await;
    people.review(&f.alice, number, "approve").await;
    people.assert_merges(number).await;
}

/// A push the server has no record of, made before it kept one, leaves the
/// commits to say whose they are: their author's and their committer's e-mail,
/// in any case of letters.
///
/// A `Co-authored-by:` line does not: anyone writes it about anyone, and the
/// server itself writes the reviewer's name there when their suggestion is
/// applied.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_author_of_an_unrecorded_push_does_not_approve_and_a_co_author_does() {
    let f = fixture().await;
    let people = reviewers(&f).await;
    f.commit_and_push(
        None,
        "main",
        "feature",
        "Bob@Example.TEST",
        "bob.txt",
        "bob's change\n\nCo-authored-by: Carol <carol@example.test>",
    );
    let number = people.open(&people.eve, "feature").await;
    people.review(&people.bob, number, "approve").await;
    people.assert_held(number, "bob").await;
    people.review(&people.carol, number, "approve").await;
    people.assert_merges(number).await;
}

/// An agent's change is as little reviewed by the person who asked for it as
/// by the bot's owner.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn whoever_started_the_agent_run_does_not_approve_its_pull_request() {
    let f = fixture().await;
    let people = reviewers(&f).await;
    let carol = rg_db::ops::user_ops::find_by_username(&f.db, "carol")
        .await
        .unwrap()
        .unwrap();
    let (run, attempt) = f.run_attempt_under("asked-by-carol", Some(PREFIX)).await;
    rg_db::entities::agent_run::ActiveModel {
        id: Set(run),
        triggered_by: Set(carol.id),
        ..Default::default()
    }
    .update(&f.db)
    .await
    .unwrap();
    let (_, token) = f.token(Some(attempt)).await;
    f.push_commit(&token, "agent.txt");
    f.settle().await;
    let opened = f.open_pr(&token, "agent").await;
    assert_eq!(opened.status(), 201, "{}", opened.text().await.unwrap());

    people.review(&people.carol, 1, "approve").await;
    people.assert_held(1, "carol started").await;
    people.review(&f.alice, 1, "approve").await;
    people.assert_held(1, "alice owns").await;
    people.review(&people.bob, 1, "approve").await;
    people.assert_merges(1).await;
}

/// Deleting an account does not launder what it pushed: a deleted bot is still
/// its owner's, and a person who left stands in nobody else's way.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_deleted_pusher_neither_frees_the_owner_nor_blocks_anybody_else() {
    let f = fixture().await;
    let people = reviewers(&f).await;
    let (_, bot) = f.token(None).await;
    f.push_commit(&bot, "bot.txt");
    let bots = people.open(&people.eve, BRANCH).await;
    let bob = f.push_token(&people.bob).await;
    f.commit_and_push(
        Some(("bob", &bob)),
        "main",
        "feature",
        "somebody@elsewhere.test",
        "bob.txt",
        "bob's change",
    );
    let bobs = people.open(&people.eve, "feature").await;
    f.settle().await;
    for account in [BOT, "bob"] {
        let id = rg_db::ops::user_ops::find_by_username(&f.db, account)
            .await
            .unwrap()
            .unwrap()
            .id;
        assert!(rg_db::ops::user_ops::delete_by_id(&f.db, id)
            .await
            .expect("an account that pushed is deletable"));
    }

    people.review(&f.alice, bots, "approve").await;
    people.assert_held(bots, "alice owns").await;
    people.review(&people.carol, bots, "approve").await;
    people.assert_merges(bots).await;
    people.review(&f.alice, bobs, "approve").await;
    people.assert_merges(bobs).await;
}

/// F25, first and second points: a rule that would hold nothing back is not
/// saved, and the answer says what is missing. A change that leaves such a
/// rule behind is refused like one that creates it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rule_that_requires_nothing_it_names_is_not_saved() {
    let f = fixture().await;
    let create = |body: serde_json::Value| {
        let f = &f;
        async move {
            f.api(
                &f.alice,
                reqwest::Method::POST,
                "/branches/protection",
                body,
            )
            .await
        }
    };
    for required in [0, -1, i64::MIN, i64::MAX] {
        let (status, body) = create(serde_json::json!({
            "branch_name": "main", "require_pr": true,
            "require_approval": true, "required_approvals": required,
        }))
        .await;
        assert_eq!(status, 400, "{required} approvals: {body}");
        assert!(body.to_string().contains("required_approvals"), "{body}");
    }
    for requirement in ["require_approval", "require_status_check"] {
        let (status, body) = create(serde_json::json!({
            "branch_name": "main", "require_pr": false, requirement: true,
        }))
        .await;
        assert_eq!(status, 400, "{requirement} without require_pr: {body}");
        let body = body.to_string();
        assert!(
            body.contains(requirement) && body.contains("require_pr"),
            "{body}"
        );
    }
    let (_, rules) = f
        .api(
            &f.alice,
            reqwest::Method::GET,
            "/branches/protection",
            serde_json::Value::Null,
        )
        .await;
    assert_eq!(rules, serde_json::json!([]), "a refused rule was saved");

    let (status, rule) = create(serde_json::json!({
        "branch_name": "main", "require_pr": true, "require_status_check": true,
        "require_approval": true, "required_approvals": 2,
    }))
    .await;
    assert_eq!(status, 201, "{rule}");
    let path = format!("/branches/protection/{}", rule["id"]);
    for change in [
        serde_json::json!({ "require_pr": false }),
        serde_json::json!({ "required_approvals": 0 }),
        serde_json::json!({ "require_pr": false, "require_approval": false }),
    ] {
        let (status, body) = f
            .api(&f.alice, reqwest::Method::PATCH, &path, change.clone())
            .await;
        assert_eq!(status, 400, "{change}: {body}");
    }
    let (_, kept) = f
        .api(
            &f.alice,
            reqwest::Method::GET,
            &path,
            serde_json::Value::Null,
        )
        .await;
    assert_eq!(kept["require_pr"], true, "{kept}");
    assert_eq!(kept["required_approvals"], 2, "{kept}");
    // Dropping every requirement together is a rule that says what it does.
    let (status, body) = f
        .api(
            &f.alice,
            reqwest::Method::PATCH,
            &path,
            serde_json::json!({
                "require_pr": false, "require_approval": false, "require_status_check": false,
            }),
        )
        .await;
    assert_eq!(status, 200, "{body}");
}

/// A rule an earlier version saved with zero approvals: the author merged
/// their own pull request, while the settings page showed "1 approval(s)".
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stored_rule_of_zero_approvals_asks_for_one() {
    use sea_orm::ConnectionTrait;

    let f = fixture().await;
    let people = reviewers(&f).await;
    f.db.execute_unprepared("UPDATE protected_branches SET required_approvals = 0")
        .await
        .unwrap();
    f.commit_and_push(
        None,
        "main",
        "feature",
        "alice@example.test",
        "alice.txt",
        "alice's change",
    );
    let number = people.open(&f.alice, "feature").await;
    let (status, body) = people.merge(number).await;
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("at least 1 approval(s), got 0"), "{body}");
    people.review(&people.bob, number, "approve").await;
    people.assert_merges(number).await;
}

/// F25, third point: a writer's request for changes holds the merge however
/// many others approve, until that person approves or the review is dismissed.
/// A reader's does not, and neither does a bot's: neither could approve.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn requested_changes_hold_a_merge_others_approved() {
    let f = fixture().await;
    let people = reviewers(&f).await;
    for (branch, resolved_by_approval) in [("first", true), ("second", false)] {
        f.commit_and_push(
            None,
            "main",
            branch,
            "somebody@elsewhere.test",
            &format!("{branch}.txt"),
            "a change",
        );
        let number = people.open(&f.alice, branch).await;
        people.review(&people.eve, number, "request_changes").await;
        let review = people
            .review(&people.carol, number, "request_changes")
            .await;
        people.review(&people.bob, number, "approve").await;
        let (status, body) = people.merge(number).await;
        assert_eq!(status, 403, "carol asked for changes: {body}");
        assert!(
            body.contains("carol") && body.contains("requested changes") && !body.contains("eve"),
            "{body}"
        );
        // An approval on any commit lifts it, so none is asked for by name.
        assert!(
            body.contains("until each of them approves the pull request")
                && !body.contains("current commit"),
            "{body}"
        );
        if resolved_by_approval {
            people.review(&people.carol, number, "approve").await;
        } else {
            let (status, body) = f
                .api(
                    &f.alice,
                    reqwest::Method::POST,
                    &format!("/pulls/{number}/reviews/{}/dismiss", review["id"]),
                    serde_json::json!({ "message": "settled" }),
                )
                .await;
            assert_eq!(status, 200, "{body}");
        }
        people.assert_merges(number).await;
    }
}

/// F25, third point: a pull request into a branch that is not there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pull_request_into_a_missing_branch_is_not_opened() {
    let f = fixture().await;
    let (status, body) = f
        .api(
            &f.alice,
            reqwest::Method::POST,
            "/pulls",
            serde_json::json!({ "title": "nowhere", "head": BRANCH, "base": "no-such-branch" }),
        )
        .await;
    assert_eq!(status, 400, "{body}");
    assert!(
        body.to_string()
            .contains("base branch 'no-such-branch' not found"),
        "{body}"
    );
}

/// A fork's commits are pushed to the fork, and the base has moved on since.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn whoever_pushed_to_the_fork_does_not_approve_its_pull_request() {
    let f = fixture().await;
    let people = reviewers(&f).await;
    let forked = f
        .http
        .post(format!("{}/api/v1/repos/alice/app/fork", f.base))
        .bearer_auth(&people.eve)
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap();
    assert!(
        forked.status().is_success(),
        "{}",
        forked.text().await.unwrap()
    );
    let shared = f
        .http
        .post(format!("{}/api/v1/repos/eve/app/collaborators", f.base))
        .bearer_auth(&people.eve)
        .json(&serde_json::json!({ "username": "bob", "permission": "write" }))
        .send()
        .await
        .unwrap();
    assert!(
        shared.status().is_success(),
        "{}",
        shared.text().await.unwrap()
    );
    let bob = f.push_token(&people.bob).await;
    f.commit_and_push_to(
        &f.remote("eve/app", "bob", &bob),
        "main",
        "feature",
        "somebody@elsewhere.test",
        "bob.txt",
        "bob's change",
    );
    f.commit_and_push(
        None,
        "main",
        "main",
        "carol@example.test",
        "later.txt",
        "already in the base, so no part of the pull request",
    );
    let number = people.open(&people.eve, "eve:feature").await;
    people.review(&people.bob, number, "approve").await;
    people.assert_held(number, "bob pushed").await;
    people.review(&people.carol, number, "approve").await;
    people.assert_merges(number).await;
}

/// Who moves a branch is written down before the branch moves. When it cannot
/// be, no door moves it: nobody could be told apart from the people who made
/// the change.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_push_that_cannot_be_recorded_moves_no_branch() {
    use sea_orm::{ConnectionTrait, PaginatorTrait};

    let f = fixture().await;
    let alice = f.push_token(&f.alice).await;
    f.commit_file(&f.alice, "notes.txt").await;
    let opened = f.open_pr(&f.alice, "suggested on").await;
    assert_eq!(opened.status(), 201, "{}", opened.text().await.unwrap());
    let suggestion = f.suggest("changed\n").await;
    f.settle().await;
    f.ci.take();
    let recorded = || rg_db::entities::branch_push::Entity::find().count(&f.db);
    let (before, at) = (
        recorded().await.unwrap(),
        f.head(&format!("refs/heads/{BRANCH}")),
    );
    f.db.execute_unprepared(
        "CREATE TRIGGER no_push_record BEFORE INSERT ON branch_pushes \
         BEGIN SELECT RAISE(ABORT, 'the record is refused'); END",
    )
    .await
    .unwrap();

    let remote = f.remote("alice/app", "alice", &alice);
    let bare = f.bare.to_string_lossy().to_string();
    let pushed = rg_git::cli_gateway::global_gateway()
        .as_ref()
        .unwrap()
        .run(
            &["--git-dir", &bare, "push", &remote, "main:refs/heads/new"],
            None,
        )
        .unwrap();
    assert!(!pushed.success(), "git push went through unrecorded");
    let created = f
        .api(
            &f.alice,
            reqwest::Method::POST,
            "/branches",
            serde_json::json!({ "name": "made", "from": "main" }),
        )
        .await;
    let written = f
        .api(
            &f.alice,
            reqwest::Method::POST,
            "/contents/written.txt",
            serde_json::json!({ "branch": BRANCH, "content": "x\n", "message": "written" }),
        )
        .await;
    let applied = f
        .api(
            &f.alice,
            reqwest::Method::POST,
            &format!("/pulls/1/comments/{suggestion}/suggestion/apply"),
            serde_json::json!({}),
        )
        .await;
    for (door, (status, body)) in [
        ("the branches API", created),
        ("the contents editor", written),
        ("a suggestion", applied),
    ] {
        assert!(status >= 500, "{door} answered {status}: {body}");
    }
    f.settle().await;
    let branches = git(
        &[
            "--git-dir",
            &bare,
            "for-each-ref",
            "--format=%(refname)",
            "refs/heads",
        ],
        None,
    );
    assert!(
        !branches.contains("refs/heads/new") && !branches.contains("refs/heads/made"),
        "{branches}"
    );
    assert_eq!(f.head(&format!("refs/heads/{BRANCH}")), at);
    assert_eq!(recorded().await.unwrap(), before);
    let triggered = f.ci.take();
    assert!(
        triggered.is_empty(),
        "a push that did not happen ran its hooks: {triggered:?}"
    );

    f.db.execute_unprepared("DROP TRIGGER no_push_record")
        .await
        .unwrap();
    git(
        &["--git-dir", &bare, "push", &remote, "main:refs/heads/new"],
        None,
    );
    assert_eq!(recorded().await.unwrap(), before + 1);
}

impl Reviewers<'_> {
    /// The rule on `main` asks for `count` approvals from now on.
    async fn require(&self, count: i64) {
        let f = self.f;
        let path = "/branches/protection";
        let (_, rules) = f
            .api(&f.alice, reqwest::Method::GET, path, serde_json::json!({}))
            .await;
        let (status, body) = f
            .api(
                &f.alice,
                reqwest::Method::PATCH,
                &format!("{path}/{}", rules[0]["id"]),
                serde_json::json!({ "required_approvals": count }),
            )
            .await;
        assert_eq!(status, 200, "{body}");
    }

    /// Open a pull request of `head` into `develop` as `token` and have alice
    /// merge it by `strategy`; its number.
    async fn land_on_develop(&self, token: &str, head: &str, strategy: &str) -> i64 {
        let number = self.open_on_develop(token, head).await;
        self.merge_as(&self.f.alice, number, strategy).await;
        number
    }

    async fn open_on_develop(&self, token: &str, head: &str) -> i64 {
        self.f.settle().await;
        let (status, body) = self
            .f
            .api(
                token,
                reqwest::Method::POST,
                "/pulls",
                serde_json::json!({ "title": head, "head": head, "base": "develop" }),
            )
            .await;
        assert_eq!(status, 201, "{body}");
        body["number"].as_i64().unwrap()
    }

    /// Merge pull request `number` as `token`, whatever it goes into.
    async fn merge_as(&self, token: &str, number: i64, strategy: &str) {
        self.f.settle().await;
        let (status, body) = self
            .f
            .api(
                token,
                reqwest::Method::POST,
                &format!("/pulls/{number}/merge"),
                serde_json::json!({ "strategy": strategy }),
            )
            .await;
        assert_eq!(status, 200, "{strategy}: {body}");
    }
}

/// A release brings work that was accepted one pull request at a time. Whoever
/// wrote and pushed that work did not make the release.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_release_of_accepted_work_is_approved_by_those_who_did_it() {
    let f = fixture().await;
    let people = reviewers(&f).await;
    people.require(2).await;
    let bare = f.bare.to_string_lossy().to_string();
    git(&["--git-dir", &bare, "branch", "develop", "main"], None);
    let bob = f.push_token(&people.bob).await;
    let carol = f.push_token(&people.carol).await;
    for round in ["first", "second"] {
        let (bobs, carols) = (format!("bob-{round}"), format!("carol-{round}"));
        for (user, token, branch) in [("bob", &bob, &bobs), ("carol", &carol, &carols)] {
            f.commit_and_push(
                Some((user, token)),
                "develop",
                branch,
                &format!("{user}@example.test"),
                &format!("{branch}.txt"),
                "a change",
            );
        }
        people
            .land_on_develop(&people.carol, &carols, "merge")
            .await;
        people.land_on_develop(&people.bob, &bobs, "merge").await;

        let release = people.open(&f.alice, "develop").await;
        people.review(&people.bob, release, "approve").await;
        let (status, body) = people.merge(release).await;
        assert_eq!(status, 403, "{round}: {body}");
        assert!(
            body.contains("got 1") && !body.contains("bob"),
            "{round}: {body}"
        );
        people.review(&people.carol, release, "approve").await;
        people.assert_merges(release).await;
    }
}

/// What reached the branch past any pull request was accepted by nobody. Those
/// who pushed it do not approve it, whoever pushed on top and whatever was
/// merged around it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_release_is_not_approved_by_those_who_pushed_past_review() {
    let f = fixture().await;
    let people = reviewers(&f).await;
    let bare = f.bare.to_string_lossy().to_string();
    git(&["--git-dir", &bare, "branch", "develop", "main"], None);
    let bob = f.push_token(&people.bob).await;
    let carol = f.push_token(&people.carol).await;
    let push = |user: &'static str, token: &str, from: &str, to: &str| {
        f.commit_and_push(
            Some((user, token)),
            from,
            to,
            "somebody@elsewhere.test",
            &format!("{user}-{to}.txt"),
            "a change",
        )
    };
    push("carol", &carol, "develop", "develop");
    push("bob", &bob, "develop", "reviewed");
    people
        .land_on_develop(&people.bob, "reviewed", "merge")
        .await;
    let release = people.open(&people.eve, "develop").await;
    people.review(&people.carol, release, "approve").await;
    people.assert_held(release, "carol pushed").await;

    push("bob", &bob, "develop", "develop");
    people.review(&people.carol, release, "approve").await;
    people.assert_held(release, "carol pushed").await;
    people.review(&people.bob, release, "approve").await;
    people.assert_held(release, "bob pushed").await;
    people.review(&f.alice, release, "approve").await;
    people.assert_merges(release).await;
}

/// Merging one's own pull request is not somebody else's look at it. Where
/// `develop` asks for no approval, whoever merged their own work there is still
/// its author in the release that carries it, however they merged it and
/// whatever their commits say about who made them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_release_is_not_approved_by_whoever_merged_their_own_work_into_it() {
    let f = fixture().await;
    let people = reviewers(&f).await;
    let bare = f.bare.to_string_lossy().to_string();
    git(&["--git-dir", &bare, "branch", "develop", "main"], None);
    let bob = f.push_token(&people.bob).await;
    let push = |from: &str, to: &str, email: &str| {
        let file = format!("{to}-from-{from}.txt");
        f.commit_and_push(Some(("bob", &bob)), from, to, email, &file, "a change");
    };
    let nobody = "somebody@elsewhere.test";
    // Bob is the only one who touched any of it, whoever his commits name.
    for (strategy, email) in [
        ("merge", nobody),
        ("squash", nobody),
        ("rebase", "carol@example.test"),
    ] {
        let branch = format!("own-{strategy}");
        push("develop", &branch, email);
        let number = people.open_on_develop(&people.bob, &branch).await;
        // Nobody asked eve, who only reads.
        people.review(&people.eve, number, "approve").await;
        people.merge_as(&people.bob, number, strategy).await;

        let release = people.open(&people.eve, "develop").await;
        people.review(&people.bob, release, "approve").await;
        people.assert_held(release, "bob").await;
        people.review(&f.alice, release, "approve").await;
        people.assert_merges(release).await;
    }

    // Carol looked at what was there before bob's last push, and at nothing of
    // what he merged.
    push("develop", "late", nobody);
    let number = people.open_on_develop(&people.bob, "late").await;
    people.review(&people.carol, number, "approve").await;
    push("late", "late", nobody);
    people.merge_as(&people.bob, number, "merge").await;
    let release = people.open(&people.eve, "develop").await;
    people.review(&people.bob, release, "approve").await;
    people.assert_held(release, "bob").await;
    people.review(&f.alice, release, "approve").await;
    people.assert_merges(release).await;

    // What she did look at is accepted, whoever pressed the button: a merge
    // commit names the head it merged.
    push("develop", "looked-at", nobody);
    let number = people.open_on_develop(&people.bob, "looked-at").await;
    people.review(&people.carol, number, "approve").await;
    people.merge_as(&people.bob, number, "merge").await;
    let release = people.open(&people.eve, "develop").await;
    people.review(&people.bob, release, "approve").await;
    people.assert_merges(release).await;
}

/// Nothing says where a rebase began. The branch may have moved after its tip was
/// read for the pull request, by a merge as well as by a push, and what moved it
/// then looks like more of the rebase. So none of it is accepted, nor of a squash:
/// those who made a change that was put onto `develop` in either way are its
/// authors in the release too, whoever approved it there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_release_with_rebased_work_is_approved_by_somebody_who_took_no_part_in_it() {
    use sea_orm::ConnectionTrait;

    let f = fixture().await;
    let people = reviewers(&f).await;
    let dave = people.another_writer("dave").await;
    let bare = f.bare.to_string_lossy().to_string();
    git(&["--git-dir", &bare, "branch", "develop", "main"], None);
    let start = f.head("refs/heads/develop");
    let bob = f.push_token(&people.bob).await;
    let carol = f.push_token(&people.carol).await;
    for (user, token, branch) in [("bob", &bob, "alone"), ("carol", &carol, "looked-at")] {
        f.commit_and_push(
            Some((user, token)),
            "develop",
            branch,
            "somebody@elsewhere.test",
            &format!("{branch}.txt"),
            "a change",
        );
    }
    // Eve opens carol's, so that only the push says whose it is.
    let alone = people.open_on_develop(&people.bob, "alone").await;
    let looked_at = people.open_on_develop(&people.eve, "looked-at").await;
    people.merge_as(&people.bob, alone, "rebase").await;
    people.merge_as(&f.alice, looked_at, "rebase").await;
    // As if the second had read the tip of develop before the first moved it.
    f.db.execute_unprepared(&format!(
        "UPDATE pull_requests SET base_sha = '{start}' WHERE number = {looked_at}"
    ))
    .await
    .unwrap();

    let release = people.open(&people.eve, "develop").await;
    people.review(&people.bob, release, "approve").await;
    people.assert_held(release, "bob").await;
    people.review(&people.carol, release, "approve").await;
    people.assert_held(release, "carol pushed").await;
    people.review(&dave, release, "approve").await;
    people.assert_merges(release).await;

    // Eve opens this one too, and dave approves it for develop.
    f.commit_and_push(
        Some(("carol", &carol)),
        "develop",
        "squashed",
        "somebody@elsewhere.test",
        "squashed.txt",
        "a change",
    );
    let squashed = people.open_on_develop(&people.eve, "squashed").await;
    people.review(&dave, squashed, "approve").await;
    people.merge_as(&f.alice, squashed, "squash").await;
    let release = people.open(&people.eve, "develop").await;
    people.review(&people.carol, release, "approve").await;
    people.assert_held(release, "carol pushed").await;
    people.review(&dave, release, "approve").await;
    people.assert_merges(release).await;
}

/// A squash names no head it was made of, and the row of a pull request may lag
/// behind the branch: the server moves one without anybody pushing. An approval
/// of what the row names is then no look at what was merged. So a squash accepts
/// nothing, like a rebase.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_approval_of_an_older_head_does_not_accept_what_was_squashed() {
    use sea_orm::ConnectionTrait;

    let f = fixture().await;
    let people = reviewers(&f).await;
    let bare = f.bare.to_string_lossy().to_string();
    git(&["--git-dir", &bare, "branch", "develop", "main"], None);
    let bob = f.push_token(&people.bob).await;
    let push = |from: &str, to: &str| {
        let file = format!("{to}.txt");
        let nobody = "somebody@elsewhere.test";
        f.commit_and_push(Some(("bob", &bob)), from, to, nobody, &file, "a change")
    };
    let looked_at = push("develop", "work");
    let number = people.open_on_develop(&people.bob, "work").await;
    people.review(&people.carol, number, "approve").await;

    // The server moves the branch by a merge of bob's into it. No push is on
    // record for that.
    push("work", "more");
    let (status, body) = f
        .api(
            &people.bob,
            reqwest::Method::POST,
            "/pulls",
            serde_json::json!({ "title": "more", "head": "more", "base": "work" }),
        )
        .await;
    assert_eq!(status, 201, "{body}");
    people
        .merge_as(&people.bob, body["number"].as_i64().unwrap(), "merge")
        .await;
    f.settle().await;
    assert_ne!(f.head("refs/heads/work"), looked_at);
    people.merge_as(&people.bob, number, "squash").await;
    // As if the row had yet to follow the branch when it was merged.
    f.db.execute_unprepared(&format!(
        "UPDATE pull_requests SET head_sha = '{looked_at}' WHERE number = {number}"
    ))
    .await
    .unwrap();

    let release = people.open(&people.eve, "develop").await;
    people.review(&people.bob, release, "approve").await;
    people.assert_held(release, "bob").await;
    people.review(&f.alice, release, "approve").await;
    people.assert_merges(release).await;
}

impl Reviewers<'_> {
    /// `count` more rows like that of the merged pull request `number`: the same
    /// commits from as many branches.
    async fn merged_again(&self, number: i64, count: i64) {
        use sea_orm::{ActiveModelTrait, IntoActiveModel, Set};
        let merged = self.f.pr(number).await;
        for nth in 1..=count {
            let mut again = merged.clone().into_active_model();
            again.id = sea_orm::NotSet;
            again.number = Set(10_000 + nth);
            again.head_branch = Set(format!("{}-{nth}", merged.head_branch));
            again.insert(&self.f.db).await.unwrap();
        }
    }
}

/// Several branches at one commit, each merged by a rebase that had nothing to
/// replay, leave pull requests with the same commits. Each is read once, and not
/// again for every order they can be asked about each other in.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn merged_pull_requests_with_the_same_commits_are_each_read_once() {
    let f = fixture().await;
    let people = reviewers(&f).await;
    let bare = f.bare.to_string_lossy().to_string();
    git(&["--git-dir", &bare, "branch", "develop", "main"], None);
    let bob = f.push_token(&people.bob).await;
    f.commit_and_push(
        Some(("bob", &bob)),
        "develop",
        "work",
        "somebody@elsewhere.test",
        "work.txt",
        "a change",
    );
    let number = people.land_on_develop(&people.bob, "work", "rebase").await;
    people.merged_again(number, 9).await;

    let release = people.open(&people.eve, "develop").await;
    people.review(&people.bob, release, "approve").await;
    tokio::time::timeout(
        std::time::Duration::from_secs(60),
        people.assert_held(release, "bob"),
    )
    .await
    .expect("ten merged pull requests are not read in every order");
    people.review(&people.carol, release, "approve").await;
    people.assert_merges(release).await;
}

/// A squash leaves a commit nobody pushed, also when it went into a branch that
/// was merged further. Those who pushed what it was made of have a part in every
/// pull request that carries it, and do not accept that one for the others.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn those_whose_work_was_squashed_on_the_way_do_not_accept_the_whole() {
    let f = fixture().await;
    let people = reviewers(&f).await;
    let dave = people.another_writer("dave").await;
    let bare = f.bare.to_string_lossy().to_string();
    git(&["--git-dir", &bare, "branch", "develop", "main"], None);
    let bob = f.push_token(&people.bob).await;
    let carol = f.push_token(&people.carol).await;
    let daves = f.push_token(&dave).await;
    for (round, merger) in [("held", &people.bob), ("accepted", &f.alice)] {
        let [work, feature, detail] =
            ["work", "feature", "detail"].map(|name| format!("{name}-{round}"));
        for (user, token, from, to) in [
            ("bob", &bob, "develop", &work),
            ("carol", &carol, work.as_str(), &feature),
            ("dave", &daves, feature.as_str(), &detail),
        ] {
            f.commit_and_push(
                Some((user, token)),
                from,
                to,
                "somebody@elsewhere.test",
                &format!("{to}.txt"),
                "a change",
            );
        }
        for (head, base) in [(&detail, &feature), (&feature, &work)] {
            f.settle().await;
            let (status, body) = f
                .api(
                    &people.eve,
                    reqwest::Method::POST,
                    "/pulls",
                    serde_json::json!({ "title": head, "head": head, "base": base }),
                )
                .await;
            assert_eq!(status, 201, "{body}");
            let number = body["number"].as_i64().unwrap();
            people.merge_as(&people.bob, number, "squash").await;
        }
        let number = people.open_on_develop(&people.eve, &work).await;
        people.review(&people.carol, number, "approve").await;
        people.review(&dave, number, "approve").await;
        people.merge_as(merger, number, "merge").await;

        let release = people.open(&people.eve, "develop").await;
        people.review(&people.bob, release, "approve").await;
        if round == "held" {
            people.assert_held(release, "bob pushed").await;
            people.review(&people.carol, release, "approve").await;
            people.assert_held(release, "carol pushed").await;
            people.review(&dave, release, "approve").await;
            people.assert_held(release, "dave pushed").await;
            people.review(&f.alice, release, "approve").await;
        }
        people.assert_merges(release).await;
    }
}

/// Bob pushed what carol wrote and squashed it: no push is hers, and the squash
/// does not name her as its author. She made the release as long as the server
/// can read that. Where it cannot, because there is too much of it or a commit is
/// gone, nobody's approval counts, hers no more than anybody's; an administrator
/// lets the release through.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_release_nobody_can_tell_the_authors_of_is_approved_by_nobody() {
    use sea_orm::ConnectionTrait;

    let f = fixture().await;
    let people = reviewers(&f).await;
    let bare = f.bare.to_string_lossy().to_string();
    git(&["--git-dir", &bare, "branch", "develop", "main"], None);
    let bob = f.push_token(&people.bob).await;
    f.commit_and_push(
        Some(("bob", &bob)),
        "develop",
        "work",
        "carol@example.test",
        "work.txt",
        "a change",
    );
    let number = people.land_on_develop(&people.bob, "work", "squash").await;
    let release = people.open(&people.eve, "develop").await;
    people.review(&people.carol, release, "approve").await;
    people.assert_held(release, "carol is the author").await;

    let untold = "cannot be told who made the change";
    people.merged_again(number, 200).await;
    people.assert_held(release, untold).await;
    f.db.execute_unprepared("DELETE FROM pull_requests WHERE number > 10000")
        .await
        .unwrap();
    f.db.execute_unprepared(&format!(
        "UPDATE pull_requests SET head_sha = '{}' WHERE number = {number}",
        "b".repeat(40)
    ))
    .await
    .unwrap();
    people.assert_held(release, untold).await;
    people.review(&f.alice, release, "approve").await;
    people.assert_held(release, untold).await;

    let path = "/branches/protection";
    let (_, rules) = f
        .api(&f.alice, reqwest::Method::GET, path, serde_json::json!({}))
        .await;
    let (status, body) = f
        .api(
            &f.alice,
            reqwest::Method::PATCH,
            &format!("{path}/{}", rules[0]["id"]),
            serde_json::json!({ "require_approval": false }),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    people.assert_merges(release).await;
}

/// The server writes a push down before it moves the branch, so a push it then
/// could not make is written down as well. That one brought nothing, and does
/// not stand in for whoever brought the same commits later.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_push_that_failed_does_not_clear_who_pushed_the_same_commits_later() {
    let f = fixture().await;
    let people = reviewers(&f).await;
    let dave = people.another_writer("dave").await;
    let bare = f.bare.to_string_lossy().to_string();
    git(&["--git-dir", &bare, "branch", "develop", "main"], None);
    let start = f.head("refs/heads/develop");
    let mut remotes = Vec::new();
    for (name, session) in [
        ("bob", &people.bob),
        ("carol", &people.carol),
        ("dave", &dave),
    ] {
        remotes.push(f.remote("alice/app", name, &f.push_token(session).await));
    }
    let [bob, carol, dave] = remotes.try_into().unwrap();

    let dir = tempfile::tempdir().unwrap();
    let checkout = dir.path().join("app");
    git(
        &[
            "clone",
            "--quiet",
            "--branch",
            "develop",
            &bare,
            checkout.to_str().unwrap(),
        ],
        None,
    );
    let run = |args: &[&str]| git(args, Some(&checkout));
    let commit = |file: &str| {
        std::fs::write(checkout.join(file), "x\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "--quiet", "-m", file]);
        run(&["rev-parse", "HEAD"])
    };
    run(&["config", "user.name", "Somebody"]);
    run(&["config", "user.email", "somebody@elsewhere.test"]);
    let lower = commit("lower.txt");

    // Somebody else holds the branch at the moment bob's push is published.
    let lock = f.bare.join("refs/heads/develop.lock");
    std::fs::write(&lock, "").unwrap();
    let to_develop = format!("{lower}:refs/heads/develop");
    let gateway = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
    let refused = gateway
        .run(&["push", "--quiet", &bob, &to_develop], Some(&checkout))
        .unwrap();
    std::fs::remove_file(&lock).unwrap();
    assert!(!refused.success(), "the branch was locked and moved");
    assert_eq!(f.head("refs/heads/develop"), start);
    let recorded = rg_db::entities::branch_push::Entity::find()
        .all(&f.db)
        .await
        .unwrap();
    assert_eq!(recorded.len(), 1, "{recorded:?}");
    assert_eq!(recorded[0].new_sha, lower);

    // Carol brings that commit with one of her own on top. It then reaches
    // develop past her pull request, which is left with the upper one.
    commit("upper.txt");
    run(&["push", "--quiet", &carol, "HEAD:refs/heads/work"]);
    run(&["push", "--quiet", &dave, &to_develop]);
    people.land_on_develop(&people.carol, "work", "merge").await;

    let release = people.open(&people.eve, "develop").await;
    people.review(&people.carol, release, "approve").await;
    people.assert_held(release, "carol pushed").await;
    people.review(&f.alice, release, "approve").await;
    people.assert_merges(release).await;
}

/// Accepted is what this server merged and can show the whole of. A merged pull
/// request an import wrote down proves nothing here, and one whose recorded
/// base is older than what its merge moved does not cover what was pushed in
/// between.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_merge_that_cannot_be_told_whole_accepts_nothing() {
    use sea_orm::ConnectionTrait;

    let f = fixture().await;
    let people = reviewers(&f).await;
    let bare = f.bare.to_string_lossy().to_string();
    let bob = f.push_token(&people.bob).await;
    let carol = f.push_token(&people.carol).await;
    git(&["--git-dir", &bare, "branch", "develop", "main"], None);
    let start = f.head("refs/heads/develop");
    let push = |user: &'static str, token: &str, from: &str, to: &str| {
        f.commit_and_push(
            Some((user, token)),
            from,
            to,
            "somebody@elsewhere.test",
            &format!("{user}-{to}.txt"),
            "a change",
        );
    };
    push("bob", &bob, "develop", "one");
    push("bob", &bob, "develop", "another");
    push("carol", &carol, "develop", "develop");
    let one = people.land_on_develop(&people.bob, "one", "merge").await;
    let another = people
        .land_on_develop(&people.bob, "another", "merge")
        .await;
    let release = people.open(&people.eve, "develop").await;
    people.review(&people.carol, release, "approve").await;
    people.assert_held(release, "carol pushed").await;

    let set = |column: &str, value: String, number: i64| {
        let statement =
            format!("UPDATE pull_requests SET {column} = {value} WHERE number = {number}");
        let db = f.db.clone();
        async move { db.execute_unprepared(&statement).await.unwrap() }
    };
    let bases = [
        f.pr(one).await.base_sha.unwrap(),
        f.pr(another).await.base_sha.unwrap(),
    ];
    // Both now claim to have begun before carol's push.
    for number in [one, another] {
        set("base_sha", format!("'{start}'"), number).await;
    }
    people.assert_held(release, "carol pushed").await;

    // An import records a merge without a strategy of this server's.
    for (number, base) in [one, another].into_iter().zip(&bases) {
        set("base_sha", format!("'{base}'"), number).await;
        set("merge_strategy", "NULL".to_string(), number).await;
    }
    people.review(&people.bob, release, "approve").await;
    people.assert_held(release, "bob pushed").await;

    // The same two rows as this server wrote them free bob, and only bob.
    for number in [one, another] {
        set("merge_strategy", "'merge'".to_string(), number).await;
    }
    people.assert_merges(release).await;
}

/// What the record holds: every push of a branch over the wire or the web, for
/// the commit it left the branch at, and neither a tag nor a deletion. It goes
/// with the repository.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_push_is_recorded_with_its_pusher_and_leaves_with_the_repository() {
    let f = fixture().await;
    let (_, attempt) = f.run_attempt_under("recorded", Some(PREFIX)).await;
    let (_, token) = f.token(Some(attempt)).await;
    let pushed = f.push_commit(&token, "pushed.txt");
    f.settle().await;
    let written = f.commit_file(&f.alice, "written.txt").await;
    f.settle().await;
    let alice = f.push_token(&f.alice).await;
    let remote = f.remote("alice/app", "alice", &alice);
    let bare = f.bare.to_string_lossy().to_string();
    let at_main = f.head("refs/heads/main");
    git(
        &["--git-dir", &bare, "push", &remote, "main:refs/tags/v1"],
        None,
    );
    git(
        &["--git-dir", &bare, "push", &remote, "main:refs/heads/gone"],
        None,
    );
    f.settle().await;
    git(
        &["--git-dir", &bare, "push", &remote, ":refs/heads/gone"],
        None,
    );
    f.settle().await;

    let alice_id = rg_db::ops::user_ops::find_by_username(&f.db, "alice")
        .await
        .unwrap()
        .unwrap()
        .id;
    let pushes = rg_db::entities::branch_push::Entity::find()
        .all(&f.db)
        .await
        .unwrap();
    let recorded: Vec<_> = pushes
        .iter()
        .map(|push| {
            assert_eq!(push.repository_id, f.repo_id);
            (
                push.ref_name.as_str(),
                push.new_sha.as_str(),
                push.pusher_id,
                push.pusher_owner_id,
                push.agent_run_attempt_id,
            )
        })
        .collect();
    let branch = format!("refs/heads/{BRANCH}");
    assert_eq!(
        recorded,
        [
            (
                branch.as_str(),
                pushed.as_str(),
                Some(f.bot_id),
                Some(alice_id),
                Some(attempt)
            ),
            (
                branch.as_str(),
                written.as_str(),
                Some(alice_id),
                None,
                None
            ),
            (
                "refs/heads/gone",
                at_main.as_str(),
                Some(alice_id),
                None,
                None
            ),
        ]
    );

    rg_db::ops::repo_ops::soft_delete_unless_mirror_syncing(&f.db, f.repo_id, chrono::Utc::now())
        .await
        .unwrap();
    assert!(rg_db::entities::branch_push::Entity::find()
        .one(&f.db)
        .await
        .unwrap()
        .is_none());
}

/// The approval that started an agent's withheld `push` pipeline has to stand
/// whenever that branch is built again: by a retry, by letting a manual job go
/// on, by a run started by hand. The branch is named in the pipeline, and no
/// pull request, so the branch has to say whose code it holds. One nobody
/// opened a pull request from has no approval at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agents_branch_is_built_again_only_while_its_commit_is_approved() {
    use rg_db::ops::pipeline_ops;

    let f = fixture().await;
    let (_, attempt) = f.run_attempt_under("built-again", Some(PREFIX)).await;
    let (_, agent) = f.token(Some(attempt)).await;
    let head = f.push_commit(&agent, "agent.txt");
    f.settle().await;
    assert!(
        rg_core::auth::access_token::revoke_for_agent_run_attempt(&f.db, attempt)
            .await
            .unwrap()
    );
    f.ci.take();

    let run = async || {
        pipeline_ops::create_pipeline(
            &f.db,
            f.repo_id,
            &head,
            &format!("refs/heads/{BRANCH}"),
            "push",
            None,
        )
        .await
        .unwrap()
        .id
    };
    let failed = run().await;
    let gated = run().await;
    let stage = pipeline_ops::create_stage(&f.db, gated, "deploy", 0)
        .await
        .unwrap();
    let manual_job = pipeline_ops::create_job(
        &f.db,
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
        Some("manual"),
        None,
    )
    .await
    .unwrap();
    assert!(pipeline_ops::try_pause_stage_at_manual(&f.db, stage.id)
        .await
        .unwrap());

    let post = async |token: &str, path: &str, body: serde_json::Value| {
        f.api(token, reqwest::Method::POST, path, body).await
    };
    let none = || serde_json::json!({});
    let ways = [
        ("a retry", format!("/pipelines/{failed}/retry"), none()),
        (
            "a run by hand",
            "/pipelines".to_string(),
            serde_json::json!({ "ref_name": BRANCH }),
        ),
        (
            "a manual job",
            format!("/pipelines/{gated}/jobs/{}/play", manual_job.id),
            none(),
        ),
    ];
    let refuses_all = async |when: &str| {
        for (what, path, body) in &ways {
            let (status, answer) = post(&f.alice, path, body.clone()).await;
            assert_eq!(status, 409, "{what} {when}: {answer}");
            assert!(
                answer.to_string().contains("approve CI"),
                "{what}: {answer}"
            );
        }
        let ran = f.ci.take();
        assert!(ran.is_empty(), "{when}: {ran:?}");
    };
    refuses_all("with no pull request").await;

    // The owner's own branch, for a gate that lets nothing through.
    let (status, body) = post(
        &f.alice,
        "/pipelines",
        serde_json::json!({ "ref_name": "main" }),
    )
    .await;
    assert_eq!(status, 201, "a run of main: {body}");

    assert_eq!(f.open_pr(&f.alice, "the agent's").await.status(), 201);
    f.settle().await;
    f.ci.take();
    refuses_all("before anybody approved the commit").await;

    let (writer, _) = register_full(&f.base, "bob", "bob@example.test").await;
    let (status, added) = post(
        &f.alice,
        "/collaborators",
        serde_json::json!({ "username": "bob", "permission": "write" }),
    )
    .await;
    assert_eq!(status, 201, "{added}");
    let approval = || serde_json::json!({ "head_sha": head });
    let (status, body) = post(&writer, "/pulls/1/ci-approval", approval()).await;
    assert_eq!(status, 200, "{body}");
    f.settle().await;
    // The pipelines above are the push's: the approval starts no other.
    assert_eq!(Fixture::events(&f.ci.take()), ["pull_request"]);
    let (status, body) = post(&f.alice, &ways[0].1, none()).await;
    assert_eq!(status, 201, "a retry of the approved commit: {body}");

    // Whoever approved it may no longer write here, so the approval is void;
    // that the owner asks makes no difference.
    let (status, body) = f
        .api(
            &f.alice,
            reqwest::Method::PATCH,
            &format!("/collaborators/{}", added["id"]),
            serde_json::json!({ "permission": "read" }),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    f.ci.take();
    refuses_all("after the approver lost write access").await;

    let (status, body) = post(&f.alice, "/pulls/1/ci-approval", approval()).await;
    assert_eq!(status, 200, "{body}");
    f.settle().await;
    for (what, path, body) in &ways {
        let (status, answer) = post(&f.alice, path, body.clone()).await;
        let expected = if path.ends_with("/play") { 200 } else { 201 };
        assert_eq!(status, expected, "{what} of the approved commit: {answer}");
    }
}
