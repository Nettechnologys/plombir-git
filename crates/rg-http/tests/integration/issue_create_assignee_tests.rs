//! `assignee` and `assignee_id` on `POST …/issues` (card_c6b7204b2737).
//!
//! Same rules as `PATCH …/issues/{number}`:
//! - naming either field (even as `null`) requires write access to the
//!   repository, refused with `403` before any lookup and before creating an
//!   issue;
//! - sending both is refused with `400` before creating an issue;
//! - an unknown user or one who cannot read a private repository is refused
//!   before creating an issue;
//! - assigning an enabled bot launches an agent run with the real allocated
//!   issue number in its task, and MCP `create_issue` carries the same fields.

use std::path::Path;
use std::sync::{Arc, Mutex};

use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
use serde_json::{json, Value};

use crate::common::{
    build_test_app_state_with, register_full, register_user, setup_test_db, wait_for_listener,
    StateOverrides,
};

const BOT: &str = "creator-agent";
const IMAGE: &str = "ghcr.io/acme/agent:1";
const COMMAND: &str = "run-agent --task \"$PLOMBIR_TASK_FILE\"";

#[derive(Default)]
struct RecordingCiEngine {
    enqueued: Mutex<Vec<i64>>,
}

impl RecordingCiEngine {
    fn take(&self) -> Vec<i64> {
        std::mem::take(&mut *self.enqueued.lock().unwrap())
    }
}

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
        Box::pin(async { anyhow::bail!("unexpected workflow pipeline") })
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
            self.enqueued.lock().unwrap().push(pipeline.id);
            Ok(pipeline.id)
        })
    }
}

fn git(args: &[&str], cwd: Option<&Path>) {
    let gateway = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
    let output = gateway.run(args, cwd).unwrap();
    assert!(output.success(), "git {args:?}: {}", output.stderr_str());
}

struct Fixture {
    base: String,
    state: rg_http::AppState,
    db: rg_db::DatabaseConnection,
    ci: Arc<RecordingCiEngine>,
    owner: String,
    owner_id: i64,
    private_repo_id: i64,
    /// Collaborator with read-only access to the private repo, and a reader of
    /// the public repo.
    reader: String,
    reader_id: i64,
    /// Account with no access to the private repo.
    stranger_id: i64,
    bot: rg_db::entities::user::Model,
    http: reqwest::Client,
    _dir: tempfile::TempDir,
}

impl Fixture {
    async fn create() -> Self {
        let (db, dir) = setup_test_db().await;
        let repo_root = dir.path().join("repos");
        std::fs::create_dir_all(&repo_root).unwrap();
        let ci = Arc::new(RecordingCiEngine::default());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let mut state = build_test_app_state_with(
            db.clone(),
            repo_root.clone(),
            StateOverrides {
                ci_engine: Some(ci.clone()),
                external_url: Some(format!("http://{addr}")),
                ..StateOverrides::default()
            },
        );
        state.agents_enabled = true;
        state.docker_enabled = true;
        let app = rg_http::create_router_for_test(state.clone());
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        wait_for_listener(&addr).await;
        let base = format!("http://{addr}");

        register_user(&base, "root", "root@example.test", "Qz7$wRtm").await;
        let (owner, owner_id) = register_full(&base, "alice", "alice@example.test").await;
        let (reader, reader_id) = register_full(&base, "bob", "bob@example.test").await;
        let (_, stranger_id) = register_full(&base, "mallory", "mallory@example.test").await;
        let http = reqwest::Client::new();

        let private_repo = rg_core::repo::service::create_repo(
            &db, owner_id, "secret", None, true, &repo_root, None,
        )
        .await
        .unwrap();
        let public_repo = rg_core::repo::service::create_repo(
            &db, owner_id, "public", None, false, &repo_root, None,
        )
        .await
        .unwrap();

        let worktree = tempfile::tempdir().unwrap();
        let seed = |args: &[&str]| git(args, Some(worktree.path()));
        seed(&["init", "--initial-branch=main"]);
        seed(&["config", "user.name", "Seed"]);
        seed(&["config", "user.email", "seed@example.test"]);
        std::fs::write(worktree.path().join("README.md"), "seed\n").unwrap();
        seed(&["add", "."]);
        seed(&["commit", "-m", "seed"]);
        for name in ["secret", "public"] {
            let bare = repo_root.join(format!("alice/{name}.git"));
            seed(&["push", bare.to_str().unwrap(), "main"]);
        }
        for id in [private_repo.id, public_repo.id] {
            rg_db::ops::repo_ops::set_default_branch(&db, id, "main")
                .await
                .unwrap();
        }

        let response = http
            .post(format!("{base}/api/v1/users/bots"))
            .bearer_auth(&owner)
            .json(&json!({ "username": BOT, "display_name": "Creator agent" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 201, "{}", response.text().await.unwrap());
        let bot = rg_db::ops::user_ops::find_by_username(&db, BOT)
            .await
            .unwrap()
            .expect("bot exists");

        for (repo, username, permission) in [
            ("secret", BOT, "write"),
            ("secret", "bob", "read"),
            ("public", BOT, "write"),
        ] {
            let response = http
                .post(format!("{base}/api/v1/repos/alice/{repo}/collaborators"))
                .bearer_auth(&owner)
                .json(&json!({ "username": username, "permission": permission }))
                .send()
                .await
                .unwrap();
            assert!(
                response.status().is_success(),
                "add {username} to {repo}: {}",
                response.text().await.unwrap()
            );
        }

        let key = rg_core::auth::encryption::derive_key(&state.encryption_key);
        rg_core::agent::profile::save(
            &db,
            &key,
            &bot,
            rg_core::agent::profile::ProfileUpdate {
                enabled: true,
                preset: "custom".to_string(),
                image: Some(IMAGE.to_string()),
                command: Some(COMMAND.to_string()),
                runner_tags: None,
                model_key: rg_core::agent::profile::ModelKey::Keep,
                timeout_secs: Some(1200),
                max_runs_per_day: None,
                max_iterations: None,
                can_create_issues: false,
                max_issues_per_run: None,
                egress_allow: Vec::new(),
                repository_ids: vec![private_repo.id, public_repo.id],
            },
        )
        .await
        .expect("save bot profile");

        Self {
            base,
            state,
            db,
            ci,
            owner,
            owner_id,
            private_repo_id: private_repo.id,
            reader,
            reader_id,
            stranger_id,
            bot,
            http,
            _dir: dir,
        }
    }

    async fn post_issue(&self, repo: &str, token: &str, body: Value) -> (u16, Value) {
        let response = self
            .http
            .post(format!("{}/api/v1/repos/alice/{repo}/issues", self.base))
            .bearer_auth(token)
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = response.status().as_u16();
        let text = response.text().await.unwrap();
        let mut parsed: Value = serde_json::from_str(&text).unwrap_or(json!(text));
        if let Some(error) = parsed.get_mut("error").and_then(Value::as_object_mut) {
            error.remove("request_id");
        }
        (status, parsed)
    }

    async fn issue_count(&self) -> usize {
        rg_db::entities::issue::Entity::find()
            .all(&self.db)
            .await
            .unwrap()
            .len()
    }

    async fn runs(&self) -> Vec<rg_db::entities::agent_run::Model> {
        rg_db::entities::agent_run::Entity::find()
            .all(&self.db)
            .await
            .unwrap()
    }

    async fn bot_comments(&self) -> Vec<String> {
        rg_db::entities::issue_comment::Entity::find()
            .filter(rg_db::entities::issue_comment::Column::AuthorId.eq(self.bot.id))
            .all(&self.db)
            .await
            .unwrap()
            .into_iter()
            .map(|c| c.body)
            .collect()
    }

    async fn audited(&self, action: &str) -> Vec<Value> {
        use sea_orm::QueryOrder as _;
        rg_db::entities::audit_log::Entity::find()
            .filter(rg_db::entities::audit_log::Column::Action.eq(action))
            .order_by_asc(rg_db::entities::audit_log::Column::Id)
            .all(&self.db)
            .await
            .unwrap()
            .into_iter()
            .filter_map(|row| row.details)
            .map(|details| serde_json::from_str::<Value>(&details).unwrap())
            .collect()
    }
}

/// A reader without write access can open an issue, but cannot set `assignee`
/// or `assignee_id` (not even `null`, not even a bot or an unknown account).
/// Every rejected request fails with `403` BEFORE creating an issue and starts
/// no bot run.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn non_writer_cannot_assign_on_create_and_no_issue_or_run_is_created() {
    let f = Fixture::create().await;

    let payloads = [
        json!({ "title": "by name", "assignee": "alice" }),
        json!({ "title": "by id", "assignee_id": f.owner_id }),
        json!({ "title": "by bot name", "assignee": BOT }),
        json!({ "title": "by bot id", "assignee_id": f.bot.id }),
        json!({ "title": "null name", "assignee": null }),
        json!({ "title": "null id", "assignee_id": null }),
        json!({ "title": "unknown name", "assignee": "nobody-here" }),
        json!({ "title": "unknown id", "assignee_id": 9_999_999 }),
        json!({ "title": "both", "assignee": "alice", "assignee_id": f.owner_id }),
    ];

    let mut answers = Vec::new();
    for repo in ["public", "secret"] {
        for payload in &payloads {
            answers.push(f.post_issue(repo, &f.reader, payload.clone()).await);
        }
    }

    for answer in &answers {
        assert_eq!(answer.0, 403, "{answer:?}");
        assert_eq!(
            answer, &answers[0],
            "forbidden answers must not leak whether the target exists"
        );
    }
    assert_eq!(
        f.issue_count().await,
        0,
        "refusal must happen before creating any issue"
    );
    assert!(f.runs().await.is_empty(), "no agent run may be recorded");
    assert!(f.ci.take().is_empty(), "no agent pipeline may be enqueued");

    // Without either assignee field the same reader still opens an issue.
    let (status, body) = f
        .post_issue("public", &f.reader, json!({ "title": "plain issue" }))
        .await;
    assert_eq!(status, 201, "{body}");
    assert!(body["assignee_id"].is_null(), "{body}");
    assert!(body["assignee"].is_null(), "{body}");
    assert_eq!(f.issue_count().await, 1);
}

/// A writer gets the exact validation rules of `PATCH`: `assignee` or
/// `assignee_id` works, explicit `null` leaves it unassigned, sending both is
/// `400`, an email or unknown username is `400`, and a user who cannot read a
/// private repository or does not exist by id is `404` — all before creating
/// any issue.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn writer_create_validates_assignee_before_inserting() {
    let f = Fixture::create().await;

    // Both fields -> 400 before creating.
    for payload in [
        json!({ "title": "both", "assignee": "bob", "assignee_id": f.reader_id }),
        json!({ "title": "both null", "assignee": null, "assignee_id": null }),
        json!({ "title": "mixed", "assignee": "bob", "assignee_id": null }),
    ] {
        let (status, body) = f.post_issue("secret", &f.owner, payload).await;
        assert_eq!(status, 400, "{body}");
    }

    // Unknown username / e-mail -> 400 before creating.
    for bad_name in ["nobody-here", "bob@example.test", ""] {
        let (status, body) = f
            .post_issue(
                "secret",
                &f.owner,
                json!({ "title": "bad", "assignee": bad_name }),
            )
            .await;
        assert_eq!(status, 400, "{bad_name}: {body}");
    }

    // Nonexistent id or user who cannot read private repo -> 404 before creating.
    for payload in [
        json!({ "title": "missing id", "assignee_id": 9_999_999 }),
        json!({ "title": "stranger id", "assignee_id": f.stranger_id }),
        json!({ "title": "stranger name", "assignee": "mallory" }),
    ] {
        let (status, body) = f.post_issue("secret", &f.owner, payload).await;
        assert_eq!(status, 404, "{body}");
    }

    assert_eq!(
        f.issue_count().await,
        0,
        "every rejected request must fail before inserting an issue"
    );

    // Valid creates: by username, by id, explicit null.
    let (status, by_name) = f
        .post_issue(
            "secret",
            &f.owner,
            json!({ "title": "for bob", "assignee": "bob" }),
        )
        .await;
    assert_eq!(status, 201, "{by_name}");
    assert_eq!(by_name["assignee_id"], f.reader_id);
    assert_eq!(by_name["assignee"], "bob");

    let (status, by_id) = f
        .post_issue(
            "secret",
            &f.owner,
            json!({ "title": "for alice", "assignee_id": f.owner_id }),
        )
        .await;
    assert_eq!(status, 201, "{by_id}");
    assert_eq!(by_id["assignee_id"], f.owner_id);
    assert_eq!(by_id["assignee"], "alice");

    let (status, explicit_null) = f
        .post_issue(
            "secret",
            &f.owner,
            json!({ "title": "unassigned", "assignee": null }),
        )
        .await;
    assert_eq!(status, 201, "{explicit_null}");
    assert!(explicit_null["assignee_id"].is_null());
    assert!(explicit_null["assignee"].is_null());

    assert_eq!(f.issue_count().await, 3);
}

/// Assigning a bot on `POST …/issues` starts its agent run with the real
/// allocated issue number in the task file, enqueues its pipeline, and posts
/// the bot's start comment — and a second concurrent assignment in the same
/// repo is refused just like `PATCH`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn assigning_a_bot_on_create_launches_its_run_and_mcp_forwards_it() {
    let f = Fixture::create().await;

    // Create an ordinary issue first so the bot's issue gets #2 (proving the
    // allocated number, not a placeholder or hardcoded 1, lands in the task).
    let (status, first) = f
        .post_issue("secret", &f.owner, json!({ "title": "first" }))
        .await;
    assert_eq!(status, 201, "{first}");
    assert_eq!(first["number"], 1);

    let (status, created) = f
        .post_issue(
            "secret",
            &f.owner,
            json!({
                "title": "Fix bug on create",
                "body": "Repro steps",
                "assignee": BOT,
            }),
        )
        .await;
    assert_eq!(status, 201, "{created}");
    assert_eq!(created["number"], 2);
    assert_eq!(created["assignee_id"], f.bot.id);
    assert_eq!(created["assignee"], BOT);

    let runs = f.runs().await;
    assert_eq!(runs.len(), 1, "one agent run recorded: {runs:?}");
    assert_eq!(runs[0].issue_id, Some(created["id"].as_i64().unwrap()));
    assert_eq!(runs[0].bot_id, f.bot.id);
    let task = runs[0].task.as_deref().expect("task text recorded");
    assert!(
        task.contains("assigned you issue #2."),
        "task must name the real allocated issue number: {task}"
    );
    assert!(
        task.contains(&format!("agent/{BOT}/2-fix-bug-on-create")),
        "task branch must use the real issue number: {task}"
    );
    assert!(task.contains("Repro steps"), "{task}");

    assert_eq!(f.ci.take().len(), 1, "one agent pipeline enqueued");
    let comments = f.bot_comments().await;
    assert_eq!(comments.len(), 1, "{comments:?}");
    assert!(comments[0].starts_with("I'm on it."), "{comments:?}");

    // A second create assigned to the same busy bot in the same repo still
    // creates the issue, refuses the second run, and posts the refusal comment.
    let (status, second) = f
        .post_issue(
            "secret",
            &f.owner,
            json!({ "title": "Second for bot", "assignee_id": f.bot.id }),
        )
        .await;
    assert_eq!(status, 201, "{second}");
    assert_eq!(second["assignee_id"], f.bot.id);
    assert_eq!(
        f.runs().await.len(),
        1,
        "busy bot must not start a second run"
    );
    assert!(f.ci.take().is_empty());
    let comments = f.bot_comments().await;
    assert_eq!(
        comments.len(),
        2,
        "busy refusal comment expected: {comments:?}"
    );
    assert!(
        comments.iter().any(|c| c.contains("already working")),
        "{comments:?}"
    );

    // MCP `create_issue` forwards `assignee` and starts the bot on `public`.
    let mcp_answer: Value = f
        .http
        .post(format!("{}/api/v1/mcp", f.base))
        .bearer_auth(&f.owner)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "create_issue",
                "arguments": {
                    "owner": "alice",
                    "repo": "public",
                    "title": "Opened via MCP",
                    "assignee": BOT,
                }
            }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(mcp_answer["result"]["isError"], false, "{mcp_answer}");
    let created_via_mcp: Value =
        serde_json::from_str(mcp_answer["result"]["content"][0]["text"].as_str().unwrap())
            .expect("MCP text is JSON issue");
    assert_eq!(created_via_mcp["assignee_id"], f.bot.id);
    assert_eq!(created_via_mcp["assignee"], BOT);
    assert_eq!(f.runs().await.len(), 2, "MCP create_issue launched the bot");
    assert_eq!(f.ci.take().len(), 1);
}

/// Neither a bot account nor an agent run's token can trigger a bot run by
/// assigning a bot on issue creation: a bot's PAT creates the issue with the
/// assignee saved while the run is refused as `not_a_person`, and an agent run
/// token is refused outright when trying to set an assignee (it cannot assign
/// issues at all).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bot_and_agent_run_token_assigning_bot_on_create_start_no_run() {
    let f = Fixture::create().await;

    // 1. A second bot with write access creates an issue assigned to `BOT`.
    let helper_bot = "helper-creator-bot";
    let resp = f
        .http
        .post(format!("{}/api/v1/users/bots", f.base))
        .bearer_auth(&f.owner)
        .json(&json!({ "username": helper_bot, "display_name": "Helper bot" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201, "{}", resp.text().await.unwrap());

    let resp = f
        .http
        .post(format!(
            "{}/api/v1/repos/alice/secret/collaborators",
            f.base
        ))
        .bearer_auth(&f.owner)
        .json(&json!({ "username": helper_bot, "permission": "write" }))
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success(), "{}", resp.text().await.unwrap());

    let resp = f
        .http
        .post(format!("{}/api/v1/users/bots/{helper_bot}/tokens", f.base))
        .bearer_auth(&f.owner)
        .json(&json!({ "name": "helper-token" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201);
    let helper_token = resp.json::<Value>().await.unwrap()["token"]
        .as_str()
        .expect("bot token")
        .to_string();

    let (status, created_by_bot) = f
        .post_issue(
            "secret",
            &helper_token,
            json!({ "title": "From bot", "assignee": BOT }),
        )
        .await;
    assert_eq!(status, 201, "{created_by_bot}");
    assert_eq!(created_by_bot["assignee_id"], f.bot.id);
    assert_eq!(created_by_bot["assignee"], BOT);
    assert!(
        f.runs().await.is_empty(),
        "bot assignment must start no run"
    );
    assert!(
        f.ci.take().is_empty(),
        "bot assignment must queue no pipeline"
    );
    let refused = f.audited("agent.run_refused").await;
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert_eq!(refused[0]["reason"], "not_a_person", "{refused:?}");

    // 2. An agent run token — even carrying a human's `user_id` — cannot assign
    //    an issue at all, so the request is refused before creating any issue
    //    or starting any run.
    let run_context = rg_core::auth::credential_context::CredentialContext {
        user_id: f.owner_id,
        deny_protected_writes: true,
        write_ref_prefix: Some(format!("agent/{BOT}/")),
        agent_run_attempt_id: Some(1),
        ..Default::default()
    };
    let err = rg_core::auth::credential_context::scope(
        run_context,
        rg_core::issue::service::create_issue(
            &f.state.db_pools(),
            f.private_repo_id,
            f.owner_id,
            "From agent run token".to_string(),
            None,
            None,
            None,
            Some(f.bot.id),
            Some(&f.state.agent_run_launcher()),
        ),
    )
    .await
    .expect_err("agent run token must be refused when setting assignee");
    assert!(
        err.downcast_ref::<rg_core::error::Forbidden>().is_some(),
        "expected Forbidden, got {err:?}"
    );
    assert!(
        f.runs().await.is_empty(),
        "run-token assignment must start no run"
    );
    assert!(
        f.ci.take().is_empty(),
        "run-token assignment must queue no pipeline"
    );
    let numbers = rg_db::ops::issue_ops::numbers_in_repo(&f.state.db, f.private_repo_id)
        .await
        .unwrap();
    assert_eq!(
        numbers.len(),
        1,
        "refused agent run create must not insert an issue: {numbers:?}"
    );
}
