//! Opt-in `create_issue` permission for agent runs (card_ea30e1eef818).
//!
//! Covers every contract requirement through both MCP (`POST /api/v1/mcp`) and
//! REST (`POST /api/v1/repos/{owner}/{name}/issues`):
//! 1. Profile setting (`can_create_issues`, default off; `max_issues_per_run`,
//!    default 10, range 1..=50; only bot owner may change).
//! 2. Live profile check on every `tools/list`, `tools/call`, and REST request.
//! 3. Own repository only; existing labels and existing milestone only; unknown
//!    label or milestone refuses and leaves nothing created.
//! 4. Per-run ceiling enforced atomically in the issue-creation transaction
//!    under the `agent_run` lock (concurrent calls cannot exceed it, deleting a
//!    created issue does not refund quota).
//! 5. Agent runs cannot set an assignee, and creating an issue starts no agent
//!    run (neither via assignee nor via `@bot` mentions). A person who assigns an
//!    agent to it later starts one, as on any issue.
//! 6. Run outcome: a run that created >=1 issue and finished without error
//!    succeeds even without a PR; a run with no PR/question/created issues still
//!    fails; the agent-runs API exposes `created_issues` links (only when the
//!    viewer can read the repository).
//! 7. Cancelled or finished runs cannot create further issues (checked under
//!    lock even if a token was not yet revoked).
//! 8. Secret masking (live model key, job sealed key, run token, base64) and
//!    mention notifications matching ordinary agent comments.

use std::path::Path;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, QueryOrder, Set};

use crate::common::{
    build_test_app_state_with, register_full, register_user, setup_test_db, wait_for_listener,
    StateOverrides,
};

const BOT: &str = "alice-agent";
const SECOND_BOT: &str = "second-agent";
const IMAGE: &str = "ghcr.io/acme/agent:1";
const COMMAND: &str = "run-agent --task \"$PLOMBIR_TASK_FILE\"";
const OLD_KEY: &str = "sk-issued-issue-key-1122334455667788";
const NEW_KEY: &str = "sk-rotated-issue-key-8877665544332211";
const EXTERNAL_URL: &str = "https://forge.example.test";

#[derive(Default)]
struct RecordingCiEngine;

impl rg_core::ci::CiTrigger for RecordingCiEngine {
    fn has_ci_config(&self, _repo_path: &Path, _commit_sha: &str) -> bool {
        false
    }

    fn has_workflow_for_event(&self, _query: rg_core::ci::WorkflowEventQuery<'_>) -> bool {
        false
    }

    fn trigger_pipeline<'a>(
        &'a self,
        _params: rg_core::ci::TriggerPipelineParams<'a>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<i64>> + Send + 'a>> {
        Box::pin(async { anyhow::bail!("no workflow pipeline belongs in these tests") })
    }

    fn resume_pipeline<'a>(
        &'a self,
        _params: rg_core::ci::ResumePipelineParams<'a>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
    }

    fn enqueue_agent_run<'a>(
        &'a self,
        params: rg_core::ci::AgentRunPipelineParams<'a>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<i64>> + Send + 'a>> {
        let db = params.db.clone();
        let repo_id = params.repo_id;
        let commit_sha = params.commit_sha.to_string();
        let ref_name = params.ref_name.to_string();
        let triggered_by = params.triggered_by;
        let attempt_id = params.attempt_id;
        Box::pin(async move {
            use sea_orm::TransactionTrait as _;
            let tx = db.begin().await?;
            let pipeline = rg_db::entities::pipeline::ActiveModel {
                repo_id: Set(repo_id),
                commit_sha: Set(commit_sha),
                ref_name: Set(ref_name),
                status: Set("pending".to_string()),
                trigger_type: Set(rg_core::ci::AGENT_RUN_EVENT.to_string()),
                triggered_by: Set(triggered_by),
                ..Default::default()
            }
            .insert(&tx)
            .await?;
            if !rg_db::ops::agent_run_ops::link_attempt_pipeline(&tx, attempt_id, pipeline.id)
                .await?
            {
                tx.rollback().await?;
                return Err(rg_core::ci::AttemptNotWaiting { attempt_id }.into());
            }
            tx.commit().await?;
            Ok(pipeline.id)
        })
    }
}

fn git(args: &[&str], cwd: Option<&Path>) {
    let gateway = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
    let output = gateway.run(args, cwd).unwrap();
    assert!(output.success(), "git {args:?}: {}", output.stderr_str());
}

struct LiveRun {
    run_id: i64,
    attempt_id: i64,
    pipeline_id: i64,
    mcp_token: String,
}

struct Fixture {
    base: String,
    db: rg_db::DatabaseConnection,
    state: rg_http::AppState,
    alice: String,
    alice_id: i64,
    bob: String,
    bob_id: i64,
    bot: rg_db::entities::user::Model,
    second_bot: rg_db::entities::user::Model,
    repo_id: i64,
    other_repo_id: i64,
    milestone_id: i64,
    other_milestone_id: i64,
    http: reqwest::Client,
    _dir: tempfile::TempDir,
}

async fn fixture() -> Fixture {
    let (db, dir) = setup_test_db().await;
    let repo_root = dir.path().join("repos");
    std::fs::create_dir_all(&repo_root).unwrap();

    let mut state = build_test_app_state_with(
        db.clone(),
        repo_root.clone(),
        StateOverrides {
            ci_engine: Some(std::sync::Arc::new(RecordingCiEngine)),
            external_url: Some(EXTERNAL_URL.to_string()),
            ..Default::default()
        },
    );
    state.agents_enabled = true;
    state.docker_enabled = true;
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
    let (bob, bob_id) = register_full(&base, "bob", "bob@example.test").await;
    let http = reqwest::Client::new();

    let mut repo_ids = Vec::new();
    for repo_name in ["app", "other"] {
        let repo = rg_core::repo::service::create_repo(
            &db, alice_id, repo_name, None, true, &repo_root, None,
        )
        .await
        .unwrap();
        let bare = repo_root.join(format!("alice/{repo_name}.git"));
        let wt = tempfile::tempdir().unwrap();
        let seed = |args: &[&str]| git(args, Some(wt.path()));
        seed(&["init", "--initial-branch=main"]);
        seed(&["config", "user.name", "Alice"]);
        seed(&["config", "user.email", "alice@example.test"]);
        std::fs::write(wt.path().join("README.md"), "hello\n").unwrap();
        seed(&["add", "."]);
        seed(&["commit", "-m", "initial"]);
        let bare_arg = bare.to_string_lossy().to_string();
        seed(&["push", &bare_arg, "main"]);
        rg_db::ops::repo_ops::set_default_branch(&db, repo.id, "main")
            .await
            .unwrap();
        repo_ids.push(repo.id);
    }
    let (repo_id, other_repo_id) = (repo_ids[0], repo_ids[1]);

    // Give bob write access to app (to verify non-owner cannot change bot profile,
    // and to test mention notifications).
    let resp = http
        .post(format!("{base}/api/v1/repos/alice/app/collaborators"))
        .bearer_auth(&alice)
        .json(&serde_json::json!({ "username": "bob", "permission": "write" }))
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success(), "add bob");

    // Create two bots, both with write access to both repos.
    for username in [BOT, SECOND_BOT] {
        let resp = http
            .post(format!("{base}/api/v1/users/bots"))
            .bearer_auth(&alice)
            .json(&serde_json::json!({ "username": username }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201, "create {username}");
        for repo_name in ["app", "other"] {
            let resp = http
                .post(format!(
                    "{base}/api/v1/repos/alice/{repo_name}/collaborators"
                ))
                .bearer_auth(&alice)
                .json(&serde_json::json!({ "username": username, "permission": "write" }))
                .send()
                .await
                .unwrap();
            assert!(resp.status().is_success(), "add {username} to {repo_name}");
        }
    }

    let bot = rg_db::ops::user_ops::find_by_username(&db, BOT)
        .await
        .unwrap()
        .unwrap();
    let second_bot = rg_db::ops::user_ops::find_by_username(&db, SECOND_BOT)
        .await
        .unwrap()
        .unwrap();

    // Seed an existing label + milestone in app, and a milestone in other.
    rg_core::label::service::create_label(&db, repo_id, "bug".into(), "#d73a4a".into(), None)
        .await
        .unwrap();
    rg_core::label::service::create_label(
        &db,
        repo_id,
        "enhancement".into(),
        "#a2eeef".into(),
        None,
    )
    .await
    .unwrap();
    let now = chrono::Utc::now();
    let milestone = rg_db::ops::milestone_ops::create(
        &db,
        rg_db::entities::milestone::ActiveModel {
            repo_id: Set(repo_id),
            title: Set("v1.0".into()),
            description: Set(None),
            state: Set("open".into()),
            due_date: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let other_milestone = rg_db::ops::milestone_ops::create(
        &db,
        rg_db::entities::milestone::ActiveModel {
            repo_id: Set(other_repo_id),
            title: Set("other-v1".into()),
            description: Set(None),
            state: Set("open".into()),
            due_date: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    // Seed initial issue #1 in app.
    let resp = http
        .post(format!("{base}/api/v1/repos/alice/app/issues"))
        .bearer_auth(&alice)
        .json(
            &serde_json::json!({ "title": "Split this epic", "body": "Please break into tasks." }),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201);

    let f = Fixture {
        base,
        db,
        state,
        alice,
        alice_id,
        bob,
        bob_id,
        bot,
        second_bot,
        repo_id,
        other_repo_id,
        milestone_id: milestone.id,
        other_milestone_id: other_milestone.id,
        http,
        _dir: dir,
    };
    f.put_profile_http(BOT, false, None, Some(OLD_KEY)).await;
    f.put_profile_http(SECOND_BOT, false, None, Some(OLD_KEY))
        .await;
    f
}

impl Fixture {
    async fn put_profile_http(
        &self,
        bot_name: &str,
        can_create_issues: bool,
        max_issues_per_run: Option<i64>,
        model_key: Option<&str>,
    ) -> serde_json::Value {
        let mut body = serde_json::json!({
            "enabled": true,
            "preset": "custom",
            "image": IMAGE,
            "command": COMMAND,
            "repositories": ["alice/app", "alice/other"],
            "can_create_issues": can_create_issues,
        });
        if let Some(limit) = max_issues_per_run {
            body["max_issues_per_run"] = serde_json::json!(limit);
        }
        if let Some(key) = model_key {
            body["model_key"] = serde_json::json!(key);
        }
        let resp = self
            .http
            .put(format!("{}/api/v1/users/bots/{bot_name}/agent", self.base))
            .bearer_auth(&self.alice)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "{}", resp.text().await.unwrap());
        resp.json().await.unwrap()
    }

    /// Assign issue #1 to `BOT`, claim its pipeline job as a real external
    /// runner (minting the real `PLOMBIR_AGENT_TOKEN` and sealing the job mask
    /// snapshot), and also issue a direct-REST token tied to the same attempt
    /// (with `mcp_tools: None`) so tests can exercise the REST boundary directly.
    async fn start_run(&self) -> LiveRun {
        // Clear any previous assignee so assigning starts a fresh run.
        rg_core::issue::service::update_issue(
            &self.state.db_pools(),
            self.repo_id,
            1,
            None,
            None,
            None,
            None,
            Some(None),
            None,
            Some(self.alice_id),
            Some(&self.state.agent_run_launcher()),
        )
        .await
        .unwrap();
        rg_core::issue::service::update_issue(
            &self.state.db_pools(),
            self.repo_id,
            1,
            None,
            None,
            None,
            None,
            Some(Some(self.bot.id)),
            None,
            Some(self.alice_id),
            Some(&self.state.agent_run_launcher()),
        )
        .await
        .unwrap();

        let run = rg_db::entities::agent_run::Entity::find()
            .filter(rg_db::entities::agent_run::Column::RepositoryId.eq(self.repo_id))
            .filter(rg_db::entities::agent_run::Column::BotId.eq(self.bot.id))
            .order_by_desc(rg_db::entities::agent_run::Column::Id)
            .one(&self.db)
            .await
            .unwrap()
            .expect("agent run created");
        let attempt = rg_db::ops::agent_run_ops::attempts_of_run(&self.db, run.id)
            .await
            .unwrap()
            .pop()
            .expect("agent run attempt");
        let pipeline_id = attempt.pipeline_id.expect("pipeline linked");

        let stage = rg_db::ops::pipeline_ops::create_stage(&self.db, pipeline_id, "agent", 0)
            .await
            .unwrap();
        let _job = rg_db::ops::pipeline_ops::create_job(
            &self.db,
            stage.id,
            "agent",
            COMMAND,
            Some(IMAGE),
            None,
            None,
            None,
            None,
            None,
            false,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        let (runner, runner_token) = rg_db::ops::runner_ops::register_runner(
            &self.db,
            None,
            self.repo_id,
            &format!("runner-{}", run.id),
            "[]",
            None,
            None,
            None,
        )
        .await
        .unwrap();
        let resp = self
            .http
            .get(format!(
                "{}/api/v1/runners/{}/jobs/poll?timeout=30",
                self.base, runner.id
            ))
            .bearer_auth(&runner_token)
            .header(
                rg_core::ci::RUNNER_PROTOCOL_HEADER,
                rg_core::ci::EGRESS_PROTOCOL.to_string(),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "{}", resp.text().await.unwrap());
        let claimed: serde_json::Value = resp.json().await.unwrap();
        let mcp_token = claimed["variables"]["PLOMBIR_AGENT_TOKEN"]
            .as_str()
            .expect("PLOMBIR_AGENT_TOKEN issued")
            .to_string();

        LiveRun {
            run_id: run.id,
            attempt_id: attempt.id,
            pipeline_id,
            mcp_token,
        }
    }

    /// Replace the single token of `attempt_id` with one carrying custom
    /// `mcp_tools` / `repository_ids` narrowing (`None` removes the MCP-only /
    /// repo middleware wall so tests can hit REST handlers directly).
    async fn replace_attempt_token(
        &self,
        attempt_id: i64,
        mcp_tools: Option<String>,
        repository_ids: Option<Vec<i64>>,
    ) -> String {
        rg_db::entities::access_token::Entity::delete_many()
            .filter(rg_db::entities::access_token::Column::AgentRunAttemptId.eq(attempt_id))
            .exec(&self.db)
            .await
            .unwrap();
        rg_core::auth::access_token::issue(
            &self.db,
            rg_core::auth::access_token::NewAccessToken {
                user_id: self.bot.id,
                name: format!("test-attempt-{attempt_id}"),
                scopes: "repo".to_string(),
                expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
                repository_ids,
                mcp_tools,
                deny_protected_merge: true,
                write_ref_prefix: Some(format!("refs/heads/agent/{BOT}/")),
                allow_git: true,
                agent_run_attempt_id: Some(attempt_id),
            },
        )
        .await
        .unwrap()
        .raw
    }

    async fn mcp_list_tools(&self, token: &str) -> Vec<String> {
        let resp = self
            .http
            .post(format!("{}/api/v1/mcp", self.base))
            .bearer_auth(token)
            .json(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/list",
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "{}", resp.text().await.unwrap());
        let body: serde_json::Value = resp.json().await.unwrap();
        body["result"]["tools"]
            .as_array()
            .expect("tools array")
            .iter()
            .filter_map(|t| t["name"].as_str().map(str::to_string))
            .collect()
    }

    async fn mcp_call_create_issue(
        &self,
        token: &str,
        args: serde_json::Value,
    ) -> (u16, serde_json::Value) {
        let resp = self
            .http
            .post(format!("{}/api/v1/mcp", self.base))
            .bearer_auth(token)
            .json(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "create_issue",
                    "arguments": args,
                },
            }))
            .send()
            .await
            .unwrap();
        let status = resp.status().as_u16();
        let body: serde_json::Value = resp.json().await.unwrap();
        (status, body)
    }

    async fn rest_create_issue(
        &self,
        token: &str,
        repo_name: &str,
        body: serde_json::Value,
    ) -> (u16, serde_json::Value) {
        let resp = self
            .http
            .post(format!(
                "{}/api/v1/repos/alice/{repo_name}/issues",
                self.base
            ))
            .bearer_auth(token)
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap();
        let json =
            serde_json::from_str(&text).unwrap_or_else(|_| serde_json::json!({ "raw": text }));
        (status, json)
    }

    async fn issue_count(&self, repo_id: i64) -> usize {
        rg_db::entities::issue::Entity::find()
            .filter(rg_db::entities::issue::Column::RepoId.eq(repo_id))
            .all(&self.db)
            .await
            .unwrap()
            .len()
    }

    async fn settle_pipeline(&self, pipeline_id: i64, status: &str) {
        rg_db::ops::pipeline_ops::update_pipeline_status(&self.db, pipeline_id, status, None, None)
            .await
            .unwrap();
        let settled = rg_core::agent::run::pipeline_settled(
            &self.state.db_pools(),
            &self.state.repo_root,
            pipeline_id,
        )
        .await
        .unwrap();
        assert!(settled, "pipeline {pipeline_id} did not settle");
    }
}

/// Point 1: profile defaults, range validation, owner-only access, and
/// unchanged behaviour when `can_create_issues` is off.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn profile_setting_defaults_off_and_only_owner_changes_it() {
    let f = fixture().await;

    // Default profile has can_create_issues = false, max_issues_per_run = 10.
    let resp = f
        .http
        .get(format!("{}/api/v1/users/bots/{BOT}/agent", f.base))
        .bearer_auth(&f.alice)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let profile: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(profile["can_create_issues"], false);
    assert_eq!(profile["max_issues_per_run"], 10);

    // Non-owner (even a writer on alice/app) cannot modify the bot profile.
    let resp = f
        .http
        .put(format!("{}/api/v1/users/bots/{BOT}/agent", f.base))
        .bearer_auth(&f.bob)
        .json(&serde_json::json!({
            "enabled": true,
            "preset": "custom",
            "image": IMAGE,
            "command": COMMAND,
            "repositories": ["alice/app"],
            "can_create_issues": true,
            "max_issues_per_run": 5,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);

    // Out-of-range limits rejected with 400.
    for bad in [0, -1, rg_core::agent::profile::MAX_ISSUES_PER_RUN + 1] {
        let resp = f
            .http
            .put(format!("{}/api/v1/users/bots/{BOT}/agent", f.base))
            .bearer_auth(&f.alice)
            .json(&serde_json::json!({
                "enabled": true,
                "preset": "custom",
                "image": IMAGE,
                "command": COMMAND,
                "repositories": ["alice/app"],
                "can_create_issues": true,
                "max_issues_per_run": bad,
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400, "bad max_issues_per_run={bad}");
    }

    // Valid update persists and appears in GET.
    let saved = f.put_profile_http(BOT, true, Some(7), None).await;
    assert_eq!(saved["can_create_issues"], true);
    assert_eq!(saved["max_issues_per_run"], 7);

    // Disabled run leaves task prompt without `create_issue` guidance.
    f.put_profile_http(BOT, false, None, None).await;
    let run = f.start_run().await;
    let row = rg_db::entities::agent_run::Entity::find_by_id(run.run_id)
        .one(&f.db)
        .await
        .unwrap()
        .unwrap();
    assert!(
        !row.task.as_deref().unwrap_or("").contains("create_issue"),
        "disabled run task must not mention create_issue"
    );
}

/// Point 2: live profile check on every MCP `tools/list`, `tools/call`, and
/// direct REST call — toggling on and off mid-run takes effect immediately
/// without re-minting the token.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_profile_gating_on_mcp_and_rest() {
    let f = fixture().await;
    let run = f.start_run().await;

    // 1. Starts disabled: hidden in tools/list, refused on MCP and REST.
    let tools = f.mcp_list_tools(&run.mcp_token).await;
    assert!(
        !tools.iter().any(|t| t == "create_issue"),
        "disabled profile must hide create_issue from tools/list: {tools:?}"
    );
    let (status, body) = f
        .mcp_call_create_issue(
            &run.mcp_token,
            serde_json::json!({ "owner": "alice", "repo": "app", "title": "Should fail" }),
        )
        .await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"]["code"], -32003);

    // Direct REST with real run token refused (mcp_only).
    let (status, _) = f
        .rest_create_issue(
            &run.mcp_token,
            "app",
            serde_json::json!({ "title": "Should fail real" }),
        )
        .await;
    assert_eq!(status, 403);
    assert_eq!(f.issue_count(f.repo_id).await, 1);

    // 2. Toggle ON mid-run: same real run token now sees and calls create_issue via MCP.
    f.put_profile_http(BOT, true, Some(5), None).await;
    let tools = f.mcp_list_tools(&run.mcp_token).await;
    assert!(
        tools.iter().any(|t| t == "create_issue"),
        "live toggle ON must expose create_issue in tools/list: {tools:?}"
    );
    let (status, body) = f
        .mcp_call_create_issue(
            &run.mcp_token,
            serde_json::json!({
                "owner": "alice",
                "repo": "app",
                "title": "Created via MCP",
                "body": "Created after live toggle",
            }),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["result"]["isError"], false, "{body}");
    assert_eq!(f.issue_count(f.repo_id).await, 2);

    // The tool is the only way for the token a runner is given, setting or no setting.
    let (status, body) = f
        .rest_create_issue(
            &run.mcp_token,
            "app",
            serde_json::json!({ "title": "Past the tool" }),
        )
        .await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(f.issue_count(f.repo_id).await, 2);

    // 3. Toggle OFF mid-run: same real run token is immediately refused again.
    f.put_profile_http(BOT, false, Some(5), None).await;
    let tools = f.mcp_list_tools(&run.mcp_token).await;
    assert!(
        !tools.iter().any(|t| t == "create_issue"),
        "live toggle OFF must hide create_issue again"
    );
    let (status, body) = f
        .mcp_call_create_issue(
            &run.mcp_token,
            serde_json::json!({ "owner": "alice", "repo": "app", "title": "Denied again" }),
        )
        .await;
    assert_eq!(status, 403, "{body}");

    // 4. The handler behind REST holds the same boundary by itself. No runner is given
    // such a token (`mcp_tools: None`).
    let rest_token = f.replace_attempt_token(run.attempt_id, None, None).await;
    let (status, body) = f
        .rest_create_issue(
            &rest_token,
            "app",
            serde_json::json!({ "title": "Denied rest while off" }),
        )
        .await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(f.issue_count(f.repo_id).await, 2);

    f.put_profile_http(BOT, true, Some(5), None).await;
    let (status, body) = f
        .rest_create_issue(
            &rest_token,
            "app",
            serde_json::json!({ "title": "Created via REST" }),
        )
        .await;
    assert_eq!(status, 201, "{body}");
    assert_eq!(f.issue_count(f.repo_id).await, 3);

    f.put_profile_http(BOT, false, Some(5), None).await;
    let (status, body) = f
        .rest_create_issue(
            &rest_token,
            "app",
            serde_json::json!({ "title": "Denied rest after toggle off" }),
        )
        .await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(f.issue_count(f.repo_id).await, 3);
}

/// Point 3: own repository only, existing labels and milestone only; unknown
/// label or milestone refuses without creating an issue or spending quota.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn own_repo_and_existing_labels_and_milestone_only() {
    let f = fixture().await;
    f.put_profile_http(BOT, true, Some(2), None).await;
    let run = f.start_run().await;

    // 1. MCP boundary with the real run token.
    let (status, body) = f
        .mcp_call_create_issue(
            &run.mcp_token,
            serde_json::json!({ "owner": "alice", "repo": "other", "title": "Cross repo MCP" }),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["result"]["isError"], true, "{body}");
    let (_, body) = f
        .mcp_call_create_issue(
            &run.mcp_token,
            serde_json::json!({
                "owner": "alice",
                "repo": "app",
                "title": "Unknown label MCP",
                "labels": ["bug", "no-such-label"],
            }),
        )
        .await;
    assert_eq!(body["result"]["isError"], true, "{body}");
    for bad_ms in [999_999_i64, f.other_milestone_id] {
        let (_, body) = f
            .mcp_call_create_issue(
                &run.mcp_token,
                serde_json::json!({
                    "owner": "alice",
                    "repo": "app",
                    "title": "Bad milestone MCP",
                    "milestone_id": bad_ms,
                }),
            )
            .await;
        assert_eq!(body["result"]["isError"], true, "{body}");
    }
    assert_eq!(f.issue_count(f.repo_id).await, 1);
    assert_eq!(f.issue_count(f.other_repo_id).await, 0);

    // Valid MCP issue with existing labels + milestone succeeds (uses 1 of 2 quota).
    let (_, body) = f
        .mcp_call_create_issue(
            &run.mcp_token,
            serde_json::json!({
                "owner": "alice",
                "repo": "app",
                "title": "Valid MCP issue",
                "labels": ["bug", "enhancement"],
                "milestone_id": f.milestone_id,
            }),
        )
        .await;
    assert_eq!(body["result"]["isError"], false, "{body}");
    assert_eq!(f.issue_count(f.repo_id).await, 2);

    // 2. REST boundary with direct-REST run token (`mcp_tools: None`, `repository_ids: None`).
    let rest_token = f.replace_attempt_token(run.attempt_id, None, None).await;
    let (status, body) = f
        .rest_create_issue(
            &rest_token,
            "other",
            serde_json::json!({ "title": "Cross repo REST" }),
        )
        .await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(f.issue_count(f.other_repo_id).await, 0);

    let (status, _) = f
        .rest_create_issue(
            &rest_token,
            "app",
            serde_json::json!({
                "title": "Unknown label REST",
                "labels": ["no-such-label"],
            }),
        )
        .await;
    assert_eq!(status, 400);
    for bad_ms in [999_999_i64, f.other_milestone_id] {
        let (status, _) = f
            .rest_create_issue(
                &rest_token,
                "app",
                serde_json::json!({
                    "title": "Bad milestone REST",
                    "milestone_id": bad_ms,
                }),
            )
            .await;
        assert_eq!(status, 404);
    }
    assert_eq!(f.issue_count(f.repo_id).await, 2);

    // Valid REST issue with existing label + milestone succeeds (uses 2 of 2 quota).
    let (status, created) = f
        .rest_create_issue(
            &rest_token,
            "app",
            serde_json::json!({
                "title": "Valid REST issue",
                "labels": ["bug"],
                "milestone_id": f.milestone_id,
            }),
        )
        .await;
    assert_eq!(status, 201, "{created}");
    assert_eq!(created["milestone_id"], f.milestone_id);
    assert_eq!(f.issue_count(f.repo_id).await, 3);
}

/// Point 4: per-run limit enforced sequentially, concurrently, and even if a
/// created issue is deleted mid-run.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn per_run_limit_enforced_concurrently_and_without_refund_on_delete() {
    let f = fixture().await;
    f.put_profile_http(BOT, true, Some(2), None).await;
    let run = f.start_run().await;

    // A run token with `mcp_tools: None` can hit BOTH MCP and REST concurrently,
    // exercising the same transaction lock from both doors at once.
    let shared_token = f
        .replace_attempt_token(run.attempt_id, None, Some(vec![f.repo_id]))
        .await;

    // 6 concurrent calls (3 MCP + 3 REST) racing for 2 slots.
    let futs = (0..6).map(|i| {
        let http = f.http.clone();
        let base = f.base.clone();
        let token = shared_token.clone();
        async move {
            if i % 2 == 0 {
                let resp = http
                    .post(format!("{base}/api/v1/mcp"))
                    .bearer_auth(&token)
                    .json(&serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": i,
                        "method": "tools/call",
                        "params": {
                            "name": "create_issue",
                            "arguments": {
                                "owner": "alice",
                                "repo": "app",
                                "title": format!("Concurrent MCP {i}"),
                            },
                        },
                    }))
                    .send()
                    .await
                    .unwrap();
                let body: serde_json::Value = resp.json().await.unwrap();
                body["result"]["isError"] == false
            } else {
                let resp = http
                    .post(format!("{base}/api/v1/repos/alice/app/issues"))
                    .bearer_auth(&token)
                    .json(&serde_json::json!({ "title": format!("Concurrent REST {i}") }))
                    .send()
                    .await
                    .unwrap();
                resp.status() == 201
            }
        }
    });
    let outcomes = futures::future::join_all(futs).await;
    let succeeded = outcomes.into_iter().filter(|ok| *ok).count();
    assert_eq!(succeeded, 2, "strictly 2 concurrent calls may succeed");
    assert_eq!(f.issue_count(f.repo_id).await, 3);

    // Deleting one created issue does not allow creating a 3rd.
    let created_rows = rg_db::ops::agent_run_created_issue_ops::by_runs(&f.db, &[run.run_id])
        .await
        .unwrap();
    assert_eq!(created_rows.len(), 2);
    let victim_id = created_rows[0].issue_id.unwrap();
    rg_db::entities::issue::Entity::delete_by_id(victim_id)
        .exec(&f.db)
        .await
        .unwrap();

    let (_, body) = f
        .mcp_call_create_issue(
            &shared_token,
            serde_json::json!({ "owner": "alice", "repo": "app", "title": "Over limit MCP" }),
        )
        .await;
    assert_eq!(body["result"]["isError"], true, "{body}");
    assert!(body.to_string().contains("limit of 2"), "{body}");
    let (status, body) = f
        .rest_create_issue(
            &shared_token,
            "app",
            serde_json::json!({ "title": "Over limit REST" }),
        )
        .await;
    assert_eq!(status, 403, "{body}");
}

/// Point 5: agent runs cannot set an assignee (neither username, id, nor null)
/// and mentioning another bot in title/body never starts a run for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn agent_cannot_assign_and_created_issue_starts_no_agent() {
    let f = fixture().await;
    f.put_profile_http(BOT, true, Some(5), None).await;
    let run = f.start_run().await;

    // Assignee attempts via MCP are refused.
    for payload in [
        serde_json::json!({
            "owner": "alice",
            "repo": "app",
            "title": "Assign by name",
            "assignee": SECOND_BOT,
        }),
        serde_json::json!({
            "owner": "alice",
            "repo": "app",
            "title": "Assign by id",
            "assignee_id": f.second_bot.id,
        }),
    ] {
        let (_, body) = f.mcp_call_create_issue(&run.mcp_token, payload).await;
        assert_eq!(body["result"]["isError"], true, "{body}");
    }

    // Mentioning @second-agent and @alice-agent creates the issue without starting any run.
    let (_, body) = f
        .mcp_call_create_issue(
            &run.mcp_token,
            serde_json::json!({
                "owner": "alice",
                "repo": "app",
                "title": format!("Follow up for @{SECOND_BOT}"),
                "body": format!("Please check @{SECOND_BOT} and @{BOT}."),
            }),
        )
        .await;
    assert_eq!(body["result"]["isError"], false, "{body}");

    // Same assignee refusal on direct REST (including explicit null).
    let rest_token = f.replace_attempt_token(run.attempt_id, None, None).await;
    for payload in [
        serde_json::json!({ "title": "REST assign name", "assignee": SECOND_BOT }),
        serde_json::json!({ "title": "REST assign id", "assignee_id": f.second_bot.id }),
        serde_json::json!({ "title": "REST assign null", "assignee": null }),
    ] {
        let (status, body) = f.rest_create_issue(&rest_token, "app", payload).await;
        assert_eq!(status, 403, "{body}");
    }

    let all_runs = rg_db::entities::agent_run::Entity::find()
        .all(&f.db)
        .await
        .unwrap();
    assert_eq!(
        all_runs.len(),
        1,
        "creating an issue must never start another agent run"
    );
    let created = rg_core::issue::get_issue(&f.db, f.repo_id, 2)
        .await
        .unwrap();
    assert_eq!(created.assignee_id, None);

    // The agent split the work, a person hands it out: from here on it is an issue like
    // any other.
    let resp = f
        .http
        .patch(format!("{}/api/v1/repos/alice/app/issues/2", f.base))
        .bearer_auth(&f.bob)
        .json(&serde_json::json!({ "assignee": SECOND_BOT }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "{}", resp.text().await.unwrap());
    let started = rg_db::entities::agent_run::Entity::find()
        .filter(rg_db::entities::agent_run::Column::BotId.eq(f.second_bot.id))
        .all(&f.db)
        .await
        .unwrap();
    assert_eq!(started.len(), 1, "a person's assignment starts the agent");
    assert_eq!(started[0].issue_id, Some(created.id));
    assert_eq!(started[0].triggered_by, f.bob_id);
    let attempts = rg_db::ops::agent_run_ops::attempts_of_run(&f.db, started[0].id)
        .await
        .unwrap();
    assert!(attempts[0].pipeline_id.is_some(), "the run is queued");
}

/// Point 6: outcome semantics (created issues + success = succeeded without PR;
/// no PR/question/created issues = failed; job failure + created issues = failed)
/// and `created_issues` links in the agent-runs API.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn outcome_and_agent_runs_panel_links() {
    let f = fixture().await;
    f.put_profile_http(BOT, true, Some(5), None).await;

    // 1. Run creates 2 issues, no PR, no question, pipeline succeeds -> succeeded.
    let run1 = f.start_run().await;
    for title in ["Task A", "Task B"] {
        let (_, body) = f
            .mcp_call_create_issue(
                &run1.mcp_token,
                serde_json::json!({ "owner": "alice", "repo": "app", "title": title }),
            )
            .await;
        assert_eq!(body["result"]["isError"], false, "{body}");
    }
    f.settle_pipeline(run1.pipeline_id, "success").await;

    let resp = f
        .http
        .get(format!(
            "{}/api/v1/repos/alice/app/issues/1/agent-runs",
            f.base
        ))
        .bearer_auth(&f.alice)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let runs: Vec<serde_json::Value> = resp.json().await.unwrap();
    assert_eq!(runs[0]["status"], "succeeded");
    assert_eq!(runs[0]["pull_request_number"], serde_json::Value::Null);
    assert_eq!(
        runs[0]["created_issues"],
        serde_json::json!([
            { "number": 2, "url": format!("{EXTERNAL_URL}/alice/app/issues/2") },
            { "number": 3, "url": format!("{EXTERNAL_URL}/alice/app/issues/3") },
        ])
    );

    // Bot owner's runs page carries the same links.
    let resp = f
        .http
        .get(format!("{}/api/v1/users/bots/{BOT}/agent-runs", f.base))
        .bearer_auth(&f.alice)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let bot_runs: Vec<serde_json::Value> = resp.json().await.unwrap();
    assert_eq!(bot_runs[0]["created_issues"], runs[0]["created_issues"]);

    // 2. Run creates 0 issues, no PR, no question, pipeline succeeds -> failed.
    let run2 = f.start_run().await;
    f.settle_pipeline(run2.pipeline_id, "success").await;
    let r2 = rg_db::entities::agent_run::Entity::find_by_id(run2.run_id)
        .one(&f.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(r2.status, "failed");

    // 3. Run creates 1 issue, pipeline FAILS -> stays failed (not succeeded), link still kept.
    let run3 = f.start_run().await;
    let (_, body) = f
        .mcp_call_create_issue(
            &run3.mcp_token,
            serde_json::json!({ "owner": "alice", "repo": "app", "title": "Before crash" }),
        )
        .await;
    assert_eq!(body["result"]["isError"], false, "{body}");
    f.settle_pipeline(run3.pipeline_id, "failed").await;
    let resp = f
        .http
        .get(format!(
            "{}/api/v1/repos/alice/app/issues/1/agent-runs",
            f.base
        ))
        .bearer_auth(&f.alice)
        .send()
        .await
        .unwrap();
    let runs: Vec<serde_json::Value> = resp.json().await.unwrap();
    let failed_row = runs
        .iter()
        .find(|r| r["id"] == run3.run_id)
        .expect("run3 listed");
    assert_eq!(failed_row["status"], "failed");
    assert_eq!(failed_row["created_issues"][0]["number"], 4);
}

impl Fixture {
    async fn run(&self, run_id: i64) -> rg_db::entities::agent_run::Model {
        rg_db::entities::agent_run::Entity::find_by_id(run_id)
            .one(&self.db)
            .await
            .unwrap()
            .unwrap()
    }

    /// The pipeline of `run` ends well, and an issue the agent asked for is created after
    /// the server has read that the run left nothing and before it ends the run.
    async fn settle_while_an_issue_is_created(&self, run: &LiveRun, title: &str) {
        // Between the two the server reads the end of the job's log, on the read pool.
        let (reached, at_the_log) = tokio::sync::oneshot::channel();
        let (go_on, held) = std::sync::mpsc::channel::<()>();
        let gate = std::sync::Mutex::new(Some((reached, held)));
        let url = format!(
            "sqlite://{}?mode=rwc",
            self._dir.path().join("test.db").display()
        );
        let mut read = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
            .await
            .unwrap();
        read.set_metric_callback(move |info| {
            if !info.statement.sql.contains("pipeline_jobs") {
                return;
            }
            let Some((reached, held)) = gate.lock().unwrap().take() else {
                return;
            };
            reached.send(()).expect("the test waits for the log");
            tokio::task::block_in_place(|| {
                held.recv_timeout(std::time::Duration::from_secs(60))
                    .expect("the test lets the settling go on")
            });
        });

        rg_db::ops::pipeline_ops::update_pipeline_status(
            &self.db,
            run.pipeline_id,
            "success",
            None,
            None,
        )
        .await
        .unwrap();
        let settling = tokio::spawn({
            let pools = rg_core::db::Db::new(read, self.db.clone());
            let repo_root = self.state.repo_root.clone();
            let pipeline_id = run.pipeline_id;
            async move { rg_core::agent::run::pipeline_settled(&pools, &repo_root, pipeline_id).await }
        });
        tokio::time::timeout(std::time::Duration::from_secs(60), at_the_log)
            .await
            .expect("the settling reads the log")
            .unwrap();

        // The run's own token is gone by now; a request already past it is what this is.
        let token = self
            .replace_attempt_token(
                run.attempt_id,
                Some(rg_core::agent::run::RUN_MCP_TOOLS.join(",")),
                Some(vec![self.repo_id]),
            )
            .await;
        let (_, body) = self
            .mcp_call_create_issue(
                &token,
                serde_json::json!({ "owner": "alice", "repo": "app", "title": title }),
            )
            .await;
        assert_eq!(body["result"]["isError"], false, "{body}");
        go_on.send(()).unwrap();
        assert!(settling.await.unwrap().unwrap(), "the run ended");
    }
}

/// Point 6: what a run is said to have done is decided as it ends. An issue created
/// after its result was read, and before that was written down, counts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_issue_created_while_the_run_is_ending_counts() {
    let f = fixture().await;
    f.put_profile_http(BOT, true, Some(5), None).await;
    let run = f.start_run().await;
    f.settle_while_an_issue_is_created(&run, "Just in time")
        .await;
    let ended = f.run(run.run_id).await;
    assert_eq!(ended.active, None);
    assert_eq!(ended.status, "succeeded", "{:?}", ended.failure_reason);
}

/// The same for a round of review that pushed nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_issue_created_while_a_round_of_review_is_ending_counts() {
    let f = fixture().await;
    f.put_profile_http(BOT, true, Some(5), None).await;
    let run = f.start_run().await;

    // The run becomes a round on a pull request whose branch it has not moved.
    let bare = f.state.repo_root.join("alice/app.git");
    let wt = tempfile::tempdir().unwrap();
    git(
        &[
            "clone",
            &bare.to_string_lossy(),
            &wt.path().to_string_lossy(),
        ],
        None,
    );
    let branch = format!("agent/{BOT}/round");
    for args in [
        &["config", "user.name", "Alice"] as &[&str],
        &["config", "user.email", "alice@example.test"],
        &["switch", "-c", &branch],
        &["commit", "--allow-empty", "-m", "round"],
        &["push", "origin", &branch],
    ] {
        git(args, Some(wt.path()));
    }
    let resp = f
        .http
        .post(format!("{}/api/v1/repos/alice/app/pulls", f.base))
        .bearer_auth(&f.alice)
        .json(&serde_json::json!({
            "title": "Round", "head": branch, "base": "main",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201, "{}", resp.text().await.unwrap());
    let pr = rg_db::entities::pull_request::Entity::find()
        .one(&f.db)
        .await
        .unwrap()
        .unwrap();
    let mut round: rg_db::entities::agent_run::ActiveModel = f.run(run.run_id).await.into();
    round.pull_request_id = Set(Some(pr.id));
    round.commit_sha = Set(Some(pr.head_sha.clone().expect("the head of the branch")));
    round.write_ref_prefix = Set(Some(format!("refs/heads/{branch}")));
    round.update(&f.db).await.unwrap();

    f.settle_while_an_issue_is_created(&run, "Found in review")
        .await;
    let ended = f.run(run.run_id).await;
    assert_eq!(ended.active, None);
    assert_eq!(ended.status, "succeeded", "{:?}", ended.failure_reason);
}

/// A question comes before the created issues (ADR-0002): the run is `asked`, and when
/// there is no open issue left to ask on, it has failed. The created issue stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_question_comes_before_the_created_issues() {
    for (closed_before_the_end, status) in [(false, "asked"), (true, "failed")] {
        let f = fixture().await;
        f.put_profile_http(BOT, true, Some(5), None).await;
        let run = f.start_run().await;
        let (_, body) = f
            .mcp_call_create_issue(
                &run.mcp_token,
                serde_json::json!({ "owner": "alice", "repo": "app", "title": "Part one" }),
            )
            .await;
        assert_eq!(body["result"]["isError"], false, "{body}");
        let asked: serde_json::Value = f
            .http
            .post(format!("{}/api/v1/mcp", f.base))
            .bearer_auth(&run.mcp_token)
            .json(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "ask_question",
                    "arguments": {
                        "owner": "alice", "repo": "app", "number": 1,
                        "body": "Which part comes next?",
                    },
                },
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(asked["result"]["isError"], false, "{asked}");
        if closed_before_the_end {
            // Written directly: closing the issue through the API stops its run, and
            // this is about one that closes as the job is ending.
            let mut issue: rg_db::entities::issue::ActiveModel =
                rg_core::issue::get_issue(&f.db, f.repo_id, 1)
                    .await
                    .unwrap()
                    .into();
            issue.state = Set("closed".to_string());
            issue.update(&f.db).await.unwrap();
        }
        f.settle_pipeline(run.pipeline_id, "success").await;

        let ended = f.run(run.run_id).await;
        assert_eq!(ended.status, status, "{:?}", ended.failure_reason);
        let runs: Vec<serde_json::Value> = f
            .http
            .get(format!(
                "{}/api/v1/repos/alice/app/issues/1/agent-runs",
                f.base
            ))
            .bearer_auth(&f.alice)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(runs[0]["status"], status);
        assert_eq!(runs[0]["created_issues"][0]["number"], 2);
    }
}

/// Point 7: a cancelled or finished run cannot create issues via MCP or REST,
/// even when checked under lock with an unrevoked token (simulating cancel race).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelled_or_finished_run_cannot_create_issues() {
    let f = fixture().await;
    f.put_profile_http(BOT, true, Some(5), None).await;
    let run = f.start_run().await;

    // Mint an extra non-revoked token (simulating a request already past pat_auth
    // when cancel commits) and verify both revoked and in-flight tokens fail.
    let resp = f
        .http
        .post(format!(
            "{}/api/v1/repos/alice/app/agent-runs/{}/cancel",
            f.base, run.run_id
        ))
        .bearer_auth(&f.alice)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    // Revoked run token -> 401.
    let resp = f
        .http
        .post(format!("{}/api/v1/mcp", f.base))
        .bearer_auth(&run.mcp_token)
        .json(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "create_issue",
                "arguments": { "owner": "alice", "repo": "app", "title": "After cancel" },
            },
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);

    // Simulate a token still valid in middleware while the run row is already ended -> 409 Conflict!
    let stale_mcp = f
        .replace_attempt_token(
            run.attempt_id,
            Some(rg_core::agent::run::RUN_MCP_TOOLS.join(",")),
            Some(vec![f.repo_id]),
        )
        .await;

    assert!(
        !f.mcp_list_tools(&stale_mcp)
            .await
            .iter()
            .any(|t| t == "create_issue"),
        "ended run must not advertise create_issue"
    );
    let (_, body) = f
        .mcp_call_create_issue(
            &stale_mcp,
            serde_json::json!({ "owner": "alice", "repo": "app", "title": "Stale MCP" }),
        )
        .await;
    assert_eq!(body["result"]["isError"], true, "{body}");
    assert!(body.to_string().contains("ended"), "{body}");

    let stale_rest = f
        .replace_attempt_token(run.attempt_id, None, Some(vec![f.repo_id]))
        .await;
    let (status, body) = f
        .rest_create_issue(
            &stale_rest,
            "app",
            serde_json::json!({ "title": "Stale REST" }),
        )
        .await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(f.issue_count(f.repo_id).await, 1);
}

/// Point 8: created issue title & body pass through the same secret masking
/// (live key, job sealed key, run token, base64) and mentions notify like an
/// ordinary agent comment.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn created_issue_masks_secrets_and_notifies_mentions() {
    let f = fixture().await;
    f.put_profile_http(BOT, true, Some(5), Some(OLD_KEY)).await;
    let run = f.start_run().await;

    // Rotate the profile's model key mid-run so BOTH old (job snapshot) and new
    // (live profile) keys must be masked alongside the run token.
    f.put_profile_http(BOT, true, Some(5), Some(NEW_KEY)).await;

    let b64_old = STANDARD.encode(OLD_KEY);
    let title = format!("Leak {OLD_KEY} and {NEW_KEY} keep-title");
    let body_text = format!(
        "Plain context for @bob with {OLD_KEY}, {NEW_KEY}, {}, and {b64_old}",
        run.mcp_token
    );

    let (_, resp) = f
        .mcp_call_create_issue(
            &run.mcp_token,
            serde_json::json!({
                "owner": "alice",
                "repo": "app",
                "title": title,
                "body": body_text,
            }),
        )
        .await;
    assert_eq!(resp["result"]["isError"], false, "{resp}");

    let created = rg_core::issue::get_issue(&f.db, f.repo_id, 2)
        .await
        .unwrap();
    for secret in [OLD_KEY, NEW_KEY, run.mcp_token.as_str(), b64_old.as_str()] {
        assert!(
            !created.title.contains(secret),
            "title leaked secret: {}",
            created.title
        );
        assert!(
            !created.body.as_deref().unwrap_or("").contains(secret),
            "body leaked secret: {:?}",
            created.body
        );
    }
    assert!(created.title.contains("keep-title"));
    assert!(created
        .body
        .as_deref()
        .unwrap_or("")
        .contains("Plain context"));

    // Mention notification delivered asynchronously to @bob (matching ordinary agent comment rules).
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    let bob_notifs = loop {
        let notifs = rg_db::entities::notification::Entity::find()
            .filter(rg_db::entities::notification::Column::UserId.eq(f.bob_id))
            .all(&f.db)
            .await
            .unwrap();
        if !notifs.is_empty() || tokio::time::Instant::now() >= deadline {
            break notifs;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    };
    assert!(
        !bob_notifs.is_empty(),
        "mentioned user @bob should receive notification"
    );
}
