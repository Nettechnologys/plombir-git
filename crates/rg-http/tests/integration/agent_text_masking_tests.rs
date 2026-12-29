//! Masking secrets in text published by an agent run (card_048494b497e6).
//!
//! An agent container holds its bot profile's model key and its attempt's run
//! token in its environment. Every text-publishing write authenticated with an
//! agent run token — through MCP or the HTTP API — must pass through one
//! central masking layer that hides both the secrets the job was launched with
//! (`pipeline_jobs.mask_secrets_encrypted`) and the bot profile's current model
//! key (`agent_profiles.model_key_encrypted`), including base64 across all
//! three alignments, using the same `LogMask` as job logs.

use std::path::Path;
use std::sync::{Arc, Mutex};

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use sea_orm::{ActiveModelTrait, ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, Set};

use crate::common::{
    build_test_app_state_with, register_full, register_user, setup_test_db, wait_for_listener,
    StateOverrides,
};

const BOT: &str = "alice-agent";
const IMAGE: &str = "ghcr.io/acme/agent:1";
const COMMAND: &str = "run-agent --task \"$PLOMBIR_TASK_FILE\"";
const OLD_KEY: &str = "sk-issued-model-key-9876543210abcdef";
const NEW_KEY: &str = "sk-rotated-model-key-fedcba0123456789";
const PLAIN_CONTEXT: &str = "keep-plain-context";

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

fn git(args: &[&str], cwd: Option<&Path>) -> String {
    let gateway = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
    let output = gateway.run(args, cwd).unwrap();
    assert!(output.success(), "git {args:?}: {}", output.stderr_str());
    output.stdout_str().trim().to_string()
}

struct StartedRun {
    attempt_id: i64,
    job_id: i64,
    token: String,
}

struct Fixture {
    base: String,
    db: rg_db::DatabaseConnection,
    state: rg_http::AppState,
    alice: String,
    alice_id: i64,
    bot: rg_db::entities::user::Model,
    repo_id: i64,
    fix_head_sha: String,
    http: reqwest::Client,
    sql_log: Arc<Mutex<Vec<String>>>,
    _dir: tempfile::TempDir,
}

async fn fixture(initial_key: Option<&str>) -> Fixture {
    let (mut db, dir) = setup_test_db().await;
    let sql_log: Arc<Mutex<Vec<String>>> = Arc::default();
    let sink = Arc::clone(&sql_log);
    db.set_metric_callback(move |info| {
        sink.lock().unwrap().push(info.statement.sql.clone());
    });

    let repo_root = dir.path().join("repos");
    std::fs::create_dir_all(&repo_root).unwrap();
    let ci = Arc::new(RecordingCiEngine);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let mut state = build_test_app_state_with(
        db.clone(),
        repo_root.clone(),
        StateOverrides {
            ci_engine: Some(ci),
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
    let (alice, alice_id) = register_full(&base, "alice", "alice@example.test").await;
    let http = reqwest::Client::new();

    let repo =
        rg_core::repo::service::create_repo(&db, alice_id, "app", None, true, &repo_root, None)
            .await
            .unwrap();
    let bare = repo_root.join("alice/app.git");
    let bare_arg = bare.to_string_lossy().to_string();

    let worktree = tempfile::tempdir().unwrap();
    let seed = |args: &[&str]| git(args, Some(worktree.path()));
    seed(&["init", "--initial-branch=main"]);
    seed(&["config", "user.name", "Seed"]);
    seed(&["config", "user.email", "seed@example.test"]);
    std::fs::write(worktree.path().join("README.md"), "line 1\nline 2\n").unwrap();
    seed(&["add", "."]);
    seed(&["commit", "-m", "seed"]);
    seed(&["push", &bare_arg, "main"]);

    // Branch for agent PR with a diff on README.md.
    seed(&["checkout", "-b", &format!("agent/{BOT}/1-fix")]);
    std::fs::write(
        worktree.path().join("README.md"),
        "line 1\nline 2 updated by agent\n",
    )
    .unwrap();
    seed(&["add", "."]);
    seed(&["commit", "-m", "agent fix"]);
    let fix_head_sha = seed(&["rev-parse", "HEAD"]);
    seed(&["push", &bare_arg, &format!("agent/{BOT}/1-fix")]);

    // Second branch for another PR (HTTP create_pr / Alice PR for review & dismiss).
    seed(&["checkout", "main"]);
    seed(&["checkout", "-b", "feature"]);
    std::fs::write(
        worktree.path().join("README.md"),
        "line 1\nline 2 updated by alice\n",
    )
    .unwrap();
    seed(&["add", "."]);
    seed(&["commit", "-m", "alice feature"]);
    seed(&["push", &bare_arg, "feature"]);

    // Third branch for HTTP create_pr by the agent run token.
    seed(&["checkout", "main"]);
    seed(&["checkout", "-b", &format!("agent/{BOT}/2-extra")]);
    std::fs::write(
        worktree.path().join("README.md"),
        "line 1\nline 2 extra branch\n",
    )
    .unwrap();
    seed(&["add", "."]);
    seed(&["commit", "-m", "extra fix"]);
    seed(&["push", &bare_arg, &format!("agent/{BOT}/2-extra")]);

    rg_db::ops::repo_ops::set_default_branch(&db, repo.id, "main")
        .await
        .unwrap();

    let resp = http
        .post(format!("{base}/api/v1/users/bots"))
        .bearer_auth(&alice)
        .json(&serde_json::json!({ "username": BOT, "display_name": "Alice's agent" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201, "{}", resp.text().await.unwrap());

    let resp = http
        .post(format!("{base}/api/v1/repos/alice/app/collaborators"))
        .bearer_auth(&alice)
        .json(&serde_json::json!({ "username": BOT, "permission": "write" }))
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success(), "add bot collaborator");

    let bot = rg_db::ops::user_ops::find_by_username(&db, BOT)
        .await
        .unwrap()
        .expect("bot exists");

    let resp = http
        .post(format!("{base}/api/v1/repos/alice/app/issues"))
        .bearer_auth(&alice)
        .json(&serde_json::json!({ "title": "Fix the thing", "body": "Initial issue." }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201, "{}", resp.text().await.unwrap());

    let f = Fixture {
        base,
        db,
        state,
        alice,
        alice_id,
        bot,
        repo_id: repo.id,
        fix_head_sha,
        http,
        sql_log,
        _dir: dir,
    };
    f.save_profile(match initial_key {
        Some(k) => rg_core::agent::profile::ModelKey::Set(k.to_string()),
        None => rg_core::agent::profile::ModelKey::Clear,
    })
    .await;
    f
}

impl Fixture {
    async fn save_profile(&self, model_key: rg_core::agent::profile::ModelKey) {
        let update = rg_core::agent::profile::ProfileUpdate {
            enabled: true,
            preset: "custom".to_string(),
            image: Some(IMAGE.to_string()),
            command: Some(COMMAND.to_string()),
            runner_tags: None,
            model_key,
            timeout_secs: Some(1200),
            max_runs_per_day: None,
            max_iterations: None,
            egress_allow: Vec::new(),
            repository_ids: vec![self.repo_id],
        };
        let key = rg_core::auth::encryption::derive_key(&self.state.encryption_key);
        rg_core::agent::profile::save(&self.db, &key, &self.bot, update)
            .await
            .expect("save bot profile");
    }

    /// Assign issue #1 to the bot and have an external runner claim the job via
    /// `poll_job`, so the real `PLOMBIR_AGENT_TOKEN` is minted and
    /// `pipeline_jobs.mask_secrets_encrypted` is sealed on the job row.
    async fn start_real_run(&self) -> StartedRun {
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
        .expect("assign issue #1 to bot");

        let runs = rg_db::entities::agent_run::Entity::find()
            .all(&self.db)
            .await
            .unwrap();
        let run = runs.into_iter().max_by_key(|r| r.id).expect("run created");
        let attempt = rg_db::ops::agent_run_ops::attempts_of_run(&self.db, run.id)
            .await
            .unwrap()
            .pop()
            .expect("attempt created");
        let pipeline_id = attempt.pipeline_id.expect("attempt linked to pipeline");
        let stage = rg_db::ops::pipeline_ops::create_stage(&self.db, pipeline_id, "agent", 0)
            .await
            .unwrap();
        let job = rg_db::ops::pipeline_ops::create_job(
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
            &format!("agent-runner-{}", job.id),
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
        let polled: serde_json::Value = resp.json().await.unwrap();
        let token = polled["variables"]["PLOMBIR_AGENT_TOKEN"]
            .as_str()
            .expect("runner receives PLOMBIR_AGENT_TOKEN")
            .to_string();

        StartedRun {
            attempt_id: attempt.id,
            job_id: job.id,
            token,
        }
    }

    /// Lift the token's MCP-only confinement so the same real run token
    /// (`agent_run_attempt_id = Some(attempt_id)`) can also call direct HTTP
    /// API endpoints that have no MCP tool wrapper.
    async fn allow_direct_http(&self, attempt_id: i64) {
        self.db
            .execute_unprepared(&format!(
                "UPDATE access_tokens SET mcp_tools = NULL WHERE agent_run_attempt_id = {attempt_id}"
            ))
            .await
            .expect("lift mcp_tools confinement for direct HTTP test");
    }

    async fn mcp_call(
        &self,
        token: &str,
        tool: &str,
        arguments: serde_json::Value,
    ) -> serde_json::Value {
        let resp = self
            .http
            .post(format!("{}/api/v1/mcp", self.base))
            .bearer_auth(token)
            .json(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": tool, "arguments": arguments },
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "MCP HTTP status for {tool}");
        resp.json().await.unwrap()
    }

    fn take_sql(&self) -> Vec<String> {
        std::mem::take(&mut *self.sql_log.lock().unwrap())
    }
}

/// Build a payload carrying both keys in raw form and base64 at all 3 mod-3
/// alignments, alongside ordinary text that must survive masking.
fn full_leak_payload(keys: &[&str]) -> String {
    let mut parts = vec![PLAIN_CONTEXT.to_string()];
    for &key in keys {
        parts.push(format!("raw={key}"));
        parts.push(format!("b64_0={}", STANDARD.encode(key)));
        parts.push(format!("b64_1={}", STANDARD.encode(format!("A{key}"))));
        parts.push(format!("b64_2={}", STANDARD.encode(format!("AB{key}"))));
    }
    parts.join(" | ")
}

/// Shorter payload that fits inside `MAX_LINE_CHARS` (255) for titles while
/// still carrying raw and base64-shifted forms of both keys.
fn title_leak_payload(old_key: &str, new_key: &str) -> String {
    let shifted = STANDARD.encode(format!("A{old_key}"));
    format!("{PLAIN_CONTEXT} {old_key} {new_key} {shifted}")
}

/// Assert that none of `keys` — neither raw nor the inner base64 core at any
/// alignment — remain in `stored`, while `PLAIN_CONTEXT` is still intact.
fn assert_masked(label: &str, stored: &str, keys: &[&str]) {
    assert!(
        stored.contains(PLAIN_CONTEXT),
        "{label}: ordinary text was corrupted: {stored}"
    );
    assert!(
        stored.contains("***"),
        "{label}: expected replacement marker '***': {stored}"
    );
    for &key in keys {
        assert!(
            !stored.contains(key),
            "{label}: raw secret leaked in stored text: {stored}"
        );
        for prefix in ["", "A", "AB"] {
            let encoded = STANDARD.encode(format!("{prefix}{key}"));
            // Strip the 4 boundary base64 chars on each side: the inner core is
            // invariant to prefix/suffix bytes and must be masked at every
            // alignment.
            let core = &encoded[4..encoded.len() - 4];
            assert!(
                !stored.contains(core),
                "{label}: base64 (prefix={prefix:?}) leaked core '{core}' in: {stored}"
            );
        }
    }
}

/// Every write path available to an agent run token — through MCP and through
/// the HTTP API — masks the key the container was launched with, the bot
/// profile's rotated current key, and base64 across all three alignments.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_agent_run_write_masks_issued_and_current_model_keys_and_base64() {
    let f = fixture(Some(OLD_KEY)).await;
    let run = f.start_real_run().await;

    // Rotate the profile's model key mid-run: both OLD_KEY (from the job's
    // sealed snapshot) and NEW_KEY (from the profile row) must be masked.
    f.save_profile(rg_core::agent::profile::ModelKey::Set(NEW_KEY.to_string()))
        .await;

    let both = [OLD_KEY, NEW_KEY];
    let leak_body = full_leak_payload(&both);
    let leak_title = title_leak_payload(OLD_KEY, NEW_KEY);

    // 1. MCP ask_question (`POST .../issues/{number}/agent-question`) — must
    //    happen before create_pr, which records the run's result PR.
    let res = f
        .mcp_call(
            &run.token,
            "ask_question",
            serde_json::json!({
                "owner": "alice", "repo": "app", "number": 1, "body": leak_body,
            }),
        )
        .await;
    assert_eq!(res["result"]["isError"], false, "ask_question: {res}");
    let question = rg_db::ops::agent_run_question_ops::of_attempt(&f.db, run.attempt_id)
        .await
        .unwrap()
        .expect("question stored");
    assert_masked("mcp ask_question", &question.body, &both);

    // 2. MCP comment_issue (`POST .../issues/{number}/comments`).
    let res = f
        .mcp_call(
            &run.token,
            "comment_issue",
            serde_json::json!({
                "owner": "alice", "repo": "app", "number": 1, "body": leak_body,
            }),
        )
        .await;
    assert_eq!(res["result"]["isError"], false, "comment_issue: {res}");
    let comments = rg_db::entities::issue_comment::Entity::find()
        .filter(rg_db::entities::issue_comment::Column::AuthorId.eq(f.bot.id))
        .all(&f.db)
        .await
        .unwrap();
    let comment = comments
        .iter()
        .find(|c| c.body.contains(PLAIN_CONTEXT))
        .expect("issue comment stored");
    assert_masked("mcp comment_issue", &comment.body, &both);

    // 3. MCP create_pr (`POST .../pulls`) — title + body.
    let res = f
        .mcp_call(
            &run.token,
            "create_pr",
            serde_json::json!({
                "owner": "alice",
                "repo": "app",
                "title": leak_title,
                "body": leak_body,
                "head": format!("agent/{BOT}/1-fix"),
                "base": "main",
            }),
        )
        .await;
    assert_eq!(res["result"]["isError"], false, "create_pr: {res}");
    let pr = rg_core::pull_request::get_pr(&f.db, f.repo_id, 1)
        .await
        .expect("PR #1 created");
    assert_masked("mcp create_pr title", &pr.title, &both);
    assert_masked(
        "mcp create_pr body",
        pr.body.as_deref().unwrap_or(""),
        &both,
    );

    // 4. MCP create_review_comment (`POST .../pulls/{number}/comments`) —
    //    inline comment on real file with leaked body and leaked suggestion
    //    (demoted to quoted remark with `suggestion = None`).
    let res = f
        .mcp_call(
            &run.token,
            "create_review_comment",
            serde_json::json!({
                "owner": "alice",
                "repo": "app",
                "number": 1,
                "path": "README.md",
                "line": 2,
                "side": "RIGHT",
                "commit_id": f.fix_head_sha,
                "body": leak_body,
                "suggestion": leak_body,
            }),
        )
        .await;
    assert_eq!(
        res["result"]["isError"], false,
        "create_review_comment inline: {res}"
    );
    let review_comments = rg_db::entities::review_comment::Entity::find()
        .filter(rg_db::entities::review_comment::Column::PrId.eq(pr.id))
        .all(&f.db)
        .await
        .unwrap();
    assert_eq!(review_comments.len(), 1);
    let inline = &review_comments[0];
    assert_eq!(inline.path, "README.md");
    assert_eq!(
        inline.suggestion, None,
        "masked suggestion must be demoted to quoted remark without Apply"
    );
    assert!(
        inline.body.contains("```suggestion"),
        "masked suggestion must be quoted in body: {}",
        inline.body
    );
    assert_masked(
        "mcp review_comment body+quoted suggestion",
        &inline.body,
        &both,
    );

    // 5. MCP create_review_comment thread reply (`reply_to_id`).
    let res = f
        .mcp_call(
            &run.token,
            "create_review_comment",
            serde_json::json!({
                "owner": "alice",
                "repo": "app",
                "number": 1,
                "path": inline.path,
                "reply_to_id": inline.id,
                "body": format!("reply {leak_body}"),
            }),
        )
        .await;
    assert_eq!(
        res["result"]["isError"], false,
        "create_review_comment reply: {res}"
    );
    let review_comments = rg_db::entities::review_comment::Entity::find()
        .filter(rg_db::entities::review_comment::Column::PrId.eq(pr.id))
        .all(&f.db)
        .await
        .unwrap();
    let reply = review_comments
        .iter()
        .find(|c| c.reply_to_id == Some(inline.id))
        .expect("thread reply stored");
    assert_masked("mcp review_comment reply", &reply.body, &both);

    // Lift MCP-only restriction on the same run token to drive every direct
    // HTTP API write path too.
    f.allow_direct_http(run.attempt_id).await;

    // 6. HTTP PATCH issue comment (`PATCH .../issues/comments/{comment_id}`).
    let resp = f
        .http
        .patch(format!(
            "{}/api/v1/repos/alice/app/issues/comments/{}",
            f.base, comment.id
        ))
        .bearer_auth(&run.token)
        .json(&serde_json::json!({ "body": format!("edited {leak_body}") }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "{}", resp.text().await.unwrap());
    let edited = rg_db::entities::issue_comment::Entity::find_by_id(comment.id)
        .one(&f.db)
        .await
        .unwrap()
        .unwrap();
    assert_masked("http edit_comment", &edited.body, &both);

    // 7. HTTP PATCH PR (`PATCH .../pulls/{number}`) — title + body.
    let resp = f
        .http
        .patch(format!("{}/api/v1/repos/alice/app/pulls/1", f.base))
        .bearer_auth(&run.token)
        .json(&serde_json::json!({
            "title": format!("upd {leak_title}"),
            "body": format!("upd {leak_body}"),
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "{}", resp.text().await.unwrap());
    let pr = rg_core::pull_request::get_pr(&f.db, f.repo_id, 1)
        .await
        .unwrap();
    assert_masked("http update_pr title", &pr.title, &both);
    assert_masked(
        "http update_pr body",
        pr.body.as_deref().unwrap_or(""),
        &both,
    );

    // 8. HTTP PATCH review comment (`PATCH .../pulls/{number}/comments/{id}`).
    let resp = f
        .http
        .patch(format!(
            "{}/api/v1/repos/alice/app/pulls/1/comments/{}",
            f.base, reply.id
        ))
        .bearer_auth(&run.token)
        .json(&serde_json::json!({ "body": format!("edited-reply {leak_body}") }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "{}", resp.text().await.unwrap());
    let edited_reply = rg_db::entities::review_comment::Entity::find_by_id(reply.id)
        .one(&f.db)
        .await
        .unwrap()
        .unwrap();
    assert_masked("http edit_review_comment", &edited_reply.body, &both);

    // 9 & 10. HTTP submit review (`POST .../pulls/{number}/reviews`) and
    //         dismiss review (`POST .../pulls/{number}/reviews/{id}/dismiss`)
    //         on a PR authored by Alice so `request_changes` + dismiss both work.
    let resp = f
        .http
        .post(format!("{}/api/v1/repos/alice/app/pulls", f.base))
        .bearer_auth(&f.alice)
        .json(&serde_json::json!({
            "title": "Alice PR",
            "body": "For review",
            "head": "feature",
            "base": "main",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201, "{}", resp.text().await.unwrap());
    let alice_pr: serde_json::Value = resp.json().await.unwrap();
    let alice_pr_num = alice_pr["number"].as_i64().unwrap();

    let resp = f
        .http
        .post(format!(
            "{}/api/v1/repos/alice/app/pulls/{alice_pr_num}/reviews",
            f.base
        ))
        .bearer_auth(&run.token)
        .json(&serde_json::json!({
            "action": "request_changes",
            "body": leak_body,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201, "{}", resp.text().await.unwrap());
    let review_json: serde_json::Value = resp.json().await.unwrap();
    let review_id = review_json["id"].as_i64().unwrap();
    assert_masked(
        "http submit_review",
        review_json["body"].as_str().unwrap_or(""),
        &both,
    );

    let resp = f
        .http
        .post(format!(
            "{}/api/v1/repos/alice/app/pulls/{alice_pr_num}/reviews/{review_id}/dismiss",
            f.base
        ))
        .bearer_auth(&run.token)
        .json(&serde_json::json!({ "message": format!("dismiss {leak_body}") }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "{}", resp.text().await.unwrap());
    let timeline: Vec<serde_json::Value> = f
        .http
        .get(format!(
            "{}/api/v1/repos/alice/app/pulls/{alice_pr_num}/timeline",
            f.base
        ))
        .bearer_auth(&f.alice)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let dismiss_event = timeline
        .iter()
        .find(|ev| ev["kind"] == "review_dismiss")
        .expect("dismiss event recorded");
    assert_masked(
        "http dismiss_review",
        dismiss_event["body"].as_str().unwrap_or(""),
        &both,
    );

    // 11. HTTP POST issue & PATCH issue (`POST .../issues`, `PATCH .../issues/{number}`).
    let resp = f
        .http
        .post(format!("{}/api/v1/repos/alice/app/issues", f.base))
        .bearer_auth(&run.token)
        .json(&serde_json::json!({
            "title": leak_title,
            "body": leak_body,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201, "{}", resp.text().await.unwrap());
    let issue_json: serde_json::Value = resp.json().await.unwrap();
    let created_num = issue_json["number"].as_i64().unwrap();
    assert_masked(
        "http create_issue title",
        issue_json["title"].as_str().unwrap_or(""),
        &both,
    );
    assert_masked(
        "http create_issue body",
        issue_json["body"].as_str().unwrap_or(""),
        &both,
    );

    let resp = f
        .http
        .patch(format!(
            "{}/api/v1/repos/alice/app/issues/{created_num}",
            f.base
        ))
        .bearer_auth(&run.token)
        .json(&serde_json::json!({
            "title": format!("patch {leak_title}"),
            "body": format!("patch {leak_body}"),
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "{}", resp.text().await.unwrap());
    let patched_issue: serde_json::Value = resp.json().await.unwrap();
    assert_masked(
        "http update_issue title",
        patched_issue["title"].as_str().unwrap_or(""),
        &both,
    );
    assert_masked(
        "http update_issue body",
        patched_issue["body"].as_str().unwrap_or(""),
        &both,
    );

    // 11b. HTTP POST issue time entry (`POST .../issues/{number}/time`).
    let resp = f
        .http
        .post(format!("{}/api/v1/repos/alice/app/issues/1/time", f.base))
        .bearer_auth(&run.token)
        .json(&serde_json::json!({
            "duration_minutes": 15,
            "description": format!("time {leak_body}"),
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201, "{}", resp.text().await.unwrap());
    let time_json: serde_json::Value = resp.json().await.unwrap();
    assert_masked(
        "http add_time description",
        time_json["description"].as_str().unwrap_or(""),
        &both,
    );

    // 12. Deleting the profile's model key mid-run must still mask OLD_KEY
    //     from the job's sealed snapshot.
    f.save_profile(rg_core::agent::profile::ModelKey::Clear)
        .await;
    let old_only_leak = full_leak_payload(&[OLD_KEY]);
    let res = f
        .mcp_call(
            &run.token,
            "comment_issue",
            serde_json::json!({
                "owner": "alice",
                "repo": "app",
                "number": 1,
                "body": format!("after-clear {old_only_leak}"),
            }),
        )
        .await;
    assert_eq!(
        res["result"]["isError"], false,
        "comment_issue after clearing profile key: {res}"
    );
    let comments = rg_db::entities::issue_comment::Entity::find()
        .filter(rg_db::entities::issue_comment::Column::AuthorId.eq(f.bot.id))
        .all(&f.db)
        .await
        .unwrap();
    let after_clear = comments
        .iter()
        .find(|c| c.body.starts_with("after-clear "))
        .expect("after-clear comment stored");
    assert_masked(
        "mcp comment_issue after profile key cleared",
        &after_clear.body,
        &[OLD_KEY],
    );
}

/// Ordinary users (JWT session) and non-run PATs (`agent_run_attempt_id = None`)
/// must leave text completely untouched and execute zero extra DB queries
/// against `agent_run_attempts`, `agent_profiles`, or `pipeline_jobs`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ordinary_user_and_non_run_pat_are_untouched_and_add_no_db_queries() {
    let f = fixture(Some(OLD_KEY)).await;

    // Mint an ordinary (non-run) PAT for the bot itself — even when the bot has
    // a model key configured, a PAT without `agent_run_attempt_id` is not an
    // agent run and must neither modify text nor query agent mask tables.
    let plain_pat = rg_core::auth::access_token::issue(
        &f.db,
        rg_core::auth::access_token::NewAccessToken {
            user_id: f.bot.id,
            name: "ordinary-bot-pat".to_string(),
            scopes: "repo".to_string(),
            expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
            repository_ids: None,
            mcp_tools: None,
            deny_protected_merge: false,
            write_ref_prefix: None,
            allow_git: false,
            agent_run_attempt_id: None,
        },
    )
    .await
    .unwrap()
    .raw;

    let body = format!("{PLAIN_CONTEXT} {OLD_KEY}");

    for (label, auth) in [("jwt_user", f.alice.as_str()), ("plain_pat", &plain_pat)] {
        f.take_sql();
        let resp = f
            .http
            .post(format!(
                "{}/api/v1/repos/alice/app/issues/1/comments",
                f.base
            ))
            .bearer_auth(auth)
            .json(&serde_json::json!({ "body": body }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            201,
            "{label}: {}",
            resp.text().await.unwrap()
        );
        let created: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(
            created["body"].as_str(),
            Some(body.as_str()),
            "{label}: text must not be modified"
        );

        let sql = f.take_sql();
        for forbidden_table in ["agent_run_attempts", "agent_profiles", "pipeline_jobs"] {
            let hits: Vec<&String> = sql
                .iter()
                .filter(|stmt| stmt.contains(forbidden_table))
                .collect();
            assert!(
                hits.is_empty(),
                "{label}: unexpected DB query touching {forbidden_table}: {hits:?}"
            );
        }
    }
}

/// Fail-closed: if the bot's model key or the job's sealed mask snapshot cannot
/// be read or decrypted (or is missing on a started job), the write is refused
/// with a clear error and nothing is stored. A profile with no model key
/// (`None`) writes normally.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn corrupt_key_or_missing_snapshot_refuses_write_while_keyless_profile_passes() {
    let f = fixture(Some(OLD_KEY)).await;
    let run = f.start_real_run().await;

    let count_bot_comments = || async {
        rg_db::entities::issue_comment::Entity::find()
            .filter(rg_db::entities::issue_comment::Column::AuthorId.eq(f.bot.id))
            .all(&f.db)
            .await
            .unwrap()
            .len()
    };
    let baseline = count_bot_comments().await;

    // A. Corrupt `agent_profiles.model_key_encrypted`.
    f.db.execute_unprepared(&format!(
        "UPDATE agent_profiles SET model_key_encrypted = 'not-valid-ciphertext' WHERE bot_id = {}",
        f.bot.id
    ))
    .await
    .unwrap();
    let mcp_res = f
        .mcp_call(
            &run.token,
            "comment_issue",
            serde_json::json!({
                "owner": "alice", "repo": "app", "number": 1, "body": format!("leak {OLD_KEY}"),
            }),
        )
        .await;
    assert_eq!(
        mcp_res["result"]["isError"], true,
        "MCP comment_issue must fail closed on corrupt profile key: {mcp_res}"
    );
    f.allow_direct_http(run.attempt_id).await;
    let resp = f
        .http
        .post(format!(
            "{}/api/v1/repos/alice/app/issues/1/comments",
            f.base
        ))
        .bearer_auth(&run.token)
        .json(&serde_json::json!({ "body": format!("leak {OLD_KEY}") }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 500, "corrupt model_key must fail closed");
    let err_text = resp.text().await.unwrap();
    assert!(
        err_text.to_ascii_lowercase().contains("mask"),
        "refusal should clearly explain the mask failure, got: {err_text}"
    );
    assert!(
        !err_text.contains(OLD_KEY),
        "error response must not echo secret"
    );
    assert_eq!(
        count_bot_comments().await,
        baseline,
        "no comment may be persisted when profile key fails to decrypt"
    );

    // Restore valid profile key for next two checks.
    f.save_profile(rg_core::agent::profile::ModelKey::Set(OLD_KEY.to_string()))
        .await;
    let valid_snapshot = rg_db::ops::pipeline_ops::get_job_without_log(&f.db, run.job_id)
        .await
        .unwrap()
        .unwrap()
        .mask_secrets_encrypted
        .expect("poll_job sealed snapshot");

    // B. Corrupt `pipeline_jobs.mask_secrets_encrypted`.
    f.db.execute_unprepared(&format!(
        "UPDATE pipeline_jobs SET mask_secrets_encrypted = 'corrupt-snapshot' WHERE id = {}",
        run.job_id
    ))
    .await
    .unwrap();
    let resp = f
        .http
        .post(format!(
            "{}/api/v1/repos/alice/app/issues/1/comments",
            f.base
        ))
        .bearer_auth(&run.token)
        .json(&serde_json::json!({ "body": format!("leak {OLD_KEY}") }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 500, "corrupt job snapshot must fail closed");
    assert_eq!(
        count_bot_comments().await,
        baseline,
        "no comment may be persisted when job snapshot fails to decrypt"
    );

    // C. Missing (`NULL`) `pipeline_jobs.mask_secrets_encrypted` on a started job.
    f.db.execute_unprepared(&format!(
        "UPDATE pipeline_jobs SET mask_secrets_encrypted = NULL, status = 'running' WHERE id = {}",
        run.job_id
    ))
    .await
    .unwrap();
    let resp = f
        .http
        .post(format!(
            "{}/api/v1/repos/alice/app/issues/1/comments",
            f.base
        ))
        .bearer_auth(&run.token)
        .json(&serde_json::json!({ "body": format!("leak {OLD_KEY}") }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        500,
        "missing snapshot on started job must fail closed"
    );
    assert_eq!(
        count_bot_comments().await,
        baseline,
        "no comment may be persisted when started job has NULL snapshot"
    );

    // Restore snapshot so sanity check passes if needed.
    let mut job_am: rg_db::entities::pipeline_job::ActiveModel =
        rg_db::ops::pipeline_ops::get_job_without_log(&f.db, run.job_id)
            .await
            .unwrap()
            .unwrap()
            .into();
    job_am.mask_secrets_encrypted = Set(Some(valid_snapshot));
    job_am.update(&f.db).await.unwrap();

    // D. Keyless profile (`model_key_encrypted = None`): write succeeds cleanly.
    let keyless = fixture(None).await;
    let keyless_run = keyless.start_real_run().await;
    let res = keyless
        .mcp_call(
            &keyless_run.token,
            "comment_issue",
            serde_json::json!({
                "owner": "alice",
                "repo": "app",
                "number": 1,
                "body": format!("{PLAIN_CONTEXT} token={}", keyless_run.token),
            }),
        )
        .await;
    assert_eq!(
        res["result"]["isError"], false,
        "keyless profile must be allowed to publish: {res}"
    );
    let comments = rg_db::entities::issue_comment::Entity::find()
        .filter(rg_db::entities::issue_comment::Column::AuthorId.eq(keyless.bot.id))
        .all(&keyless.db)
        .await
        .unwrap();
    let posted = comments
        .iter()
        .find(|c| c.body.contains(PLAIN_CONTEXT))
        .expect("keyless comment persisted");
    assert!(
        !posted.body.contains(&keyless_run.token),
        "run token from snapshot is still masked on keyless profile: {}",
        posted.body
    );
}

/// Text length limits (`MAX_LINE_CHARS`, `MAX_QUESTION_CHARS`) are evaluated
/// *after* masking: a string that only exceeds the limit before replacing a
/// long key with `***` succeeds, while one that still exceeds the limit after
/// masking is rejected with `400`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn length_limits_are_checked_after_masking() {
    let f = fixture(Some(OLD_KEY)).await;
    let run = f.start_real_run().await;
    f.allow_direct_http(run.attempt_id).await;

    // `OLD_KEY` is 36 chars; masked to `***` (3 chars) -> saves 33 chars.
    // Check `ask_question` (`MAX_QUESTION_CHARS`) before creating a PR, since
    // opening a PR records the run's result PR and closes further questions.
    let max_q = rg_core::agent::question::MAX_QUESTION_CHARS;
    let q_fits = format!("{}{OLD_KEY}", "q".repeat(max_q - 5));
    assert!(q_fits.chars().count() > max_q);
    let resp = f
        .http
        .post(format!(
            "{}/api/v1/repos/alice/app/issues/1/agent-question",
            f.base
        ))
        .bearer_auth(&run.token)
        .json(&serde_json::json!({ "body": q_fits }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        202,
        "question fitting after masking must succeed: {}",
        resp.text().await.unwrap()
    );

    let q_too_long = format!("{}{OLD_KEY}", "q".repeat(max_q - 2));
    let resp = f
        .http
        .post(format!(
            "{}/api/v1/repos/alice/app/issues/1/agent-question",
            f.base
        ))
        .bearer_auth(&run.token)
        .json(&serde_json::json!({ "body": q_too_long }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        400,
        "question still over MAX_QUESTION_CHARS after masking must be 400"
    );

    // Same for PR title (`MAX_LINE_CHARS`).
    let max_line = rg_core::text_limits::MAX_LINE_CHARS;
    let fits_after_mask = format!("{}{OLD_KEY}", "a".repeat(max_line - 5));
    assert!(fits_after_mask.chars().count() > max_line);

    let resp = f
        .http
        .post(format!("{}/api/v1/repos/alice/app/pulls", f.base))
        .bearer_auth(&run.token)
        .json(&serde_json::json!({
            "title": fits_after_mask,
            "body": "ok",
            "head": format!("agent/{BOT}/2-extra"),
            "base": "main",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        201,
        "PR title fitting after masking must succeed: {}",
        resp.text().await.unwrap()
    );
    let pr: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(
        pr["title"].as_str(),
        Some(format!("{}***", "a".repeat(max_line - 5)).as_str())
    );

    // Still 1 char over the limit *after* masking -> rejected with 400.
    let still_too_long = format!("{}{OLD_KEY}", "b".repeat(max_line - 2));
    let resp = f
        .http
        .patch(format!(
            "{}/api/v1/repos/alice/app/pulls/{}",
            f.base,
            pr["number"].as_i64().unwrap()
        ))
        .bearer_auth(&run.token)
        .json(&serde_json::json!({ "title": still_too_long }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        400,
        "PR title still over MAX_LINE_CHARS after masking must be 400"
    );
}

/// The embedded runner persists `pipeline_jobs.mask_secrets_encrypted`
/// atomically with its run token via `store_token_with_mask`, so rotating or
/// clearing the bot profile's key mid-run still masks the key the container
/// was launched with.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn embedded_runner_handout_seals_snapshot_and_masks_rotated_key() {
    let f = fixture(Some(OLD_KEY)).await;
    rg_core::issue::service::update_issue(
        &f.state.db_pools(),
        f.repo_id,
        1,
        None,
        None,
        None,
        None,
        Some(Some(f.bot.id)),
        None,
        Some(f.alice_id),
        Some(&f.state.agent_run_launcher()),
    )
    .await
    .unwrap();
    let run = rg_db::entities::agent_run::Entity::find()
        .all(&f.db)
        .await
        .unwrap()
        .into_iter()
        .max_by_key(|r| r.id)
        .unwrap();
    let attempt = rg_db::ops::agent_run_ops::attempts_of_run(&f.db, run.id)
        .await
        .unwrap()
        .pop()
        .unwrap();
    let pipeline_id = attempt.pipeline_id.unwrap();
    let stage = rg_db::ops::pipeline_ops::create_stage(&f.db, pipeline_id, "agent", 0)
        .await
        .unwrap();
    let job = rg_db::ops::pipeline_ops::create_job(
        &f.db,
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
    // `set_job_mask_snapshot` must also refuse a `pending` job (only `running`
    // jobs accept a snapshot).
    let pending_write =
        rg_db::ops::pipeline_ops::set_job_mask_snapshot(&f.db, job.id, &sealed).await;
    assert!(
        pending_write.is_err(),
        "set_job_mask_snapshot must fail while job is still pending"
    );
    rg_db::ops::pipeline_ops::start_job_if_active(&f.db, job.id, None)
        .await
        .unwrap();

    let pipeline = rg_db::ops::pipeline_ops::get_pipeline(&f.db, pipeline_id)
        .await
        .unwrap()
        .unwrap();
    let creds = rg_core::agent::job::job_credentials(
        &f.db,
        true,
        &f.state.encryption_key,
        Some(&f.base),
        &pipeline,
    )
    .await
    .unwrap()
    .unwrap()
    .unwrap();
    let raw_token = creds
        .variables
        .iter()
        .find(|(k, _)| k == rg_core::agent::job::TOKEN_VARIABLE)
        .map(|(_, v)| v.clone())
        .unwrap();
    let sealed =
        rg_core::agent::job::seal_mask_snapshot(&creds.masked, &f.state.encryption_key).unwrap();
    rg_core::agent::job::store_token_with_mask(&f.db, job.id, &sealed, &creds.token)
        .await
        .unwrap();

    // Rotate the profile key after the embedded runner stored the snapshot.
    f.save_profile(rg_core::agent::profile::ModelKey::Set(NEW_KEY.to_string()))
        .await;

    let payload = full_leak_payload(&[OLD_KEY, NEW_KEY]);
    let res = f
        .mcp_call(
            &raw_token,
            "comment_issue",
            serde_json::json!({
                "owner": "alice", "repo": "app", "number": 1, "body": payload,
            }),
        )
        .await;
    assert_eq!(res["result"]["isError"], false, "{res}");
    let comments = rg_db::entities::issue_comment::Entity::find()
        .filter(rg_db::entities::issue_comment::Column::AuthorId.eq(f.bot.id))
        .all(&f.db)
        .await
        .unwrap();
    let posted = comments
        .iter()
        .find(|c| c.body.contains(PLAIN_CONTEXT))
        .expect("embedded-runner comment stored");
    assert_masked("embedded runner comment", &posted.body, &[OLD_KEY, NEW_KEY]);
}

/// Write routes under issues/pulls or exposed through MCP that carry no
/// agent-published text at all.
///
/// `POST /api/v1/repos/{owner}/{name}/contents/{*path}` (`write_file`) is NOT
/// exempted here: it lives in `rg_http::agent_mask::MASKED_ROUTES` with
/// explicit per-field rules (`message` masked, `path`/`branch` refused if
/// matched, `content` kept untouched).
///
/// Every entry is checked bidirectionally: it must exist on the router and must
/// not overlap with `rg_http::agent_mask::MASKED_ROUTES`.
const NON_TEXT_WRITE_ROUTES: &[(&str, &str)] = &[
    // Binary attachment uploads.
    (
        "POST",
        "/api/v1/repos/{owner}/{name}/issues/{number}/assets",
    ),
    (
        "POST",
        "/api/v1/repos/{owner}/{name}/issues/comments/{comment_id}/assets",
    ),
    ("POST", "/api/v1/repos/{owner}/{name}/pulls/{number}/assets"),
    (
        "POST",
        "/api/v1/repos/{owner}/{name}/pulls/comments/{comment_id}/assets",
    ),
    // Reactions (fixed emoji tokens, not free text).
    (
        "POST",
        "/api/v1/repos/{owner}/{name}/issues/comments/{comment_id}/reactions",
    ),
    (
        "POST",
        "/api/v1/repos/{owner}/{name}/pulls/comments/{comment_id}/reactions",
    ),
    // Thread subscriptions (no body / boolean follow state).
    (
        "PUT",
        "/api/v1/repos/{owner}/{name}/issues/{number}/subscription",
    ),
    (
        "PUT",
        "/api/v1/repos/{owner}/{name}/pulls/{number}/subscription",
    ),
    // PR state/control endpoints without free-text bodies.
    ("POST", "/api/v1/repos/{owner}/{name}/pulls/{number}/merge"),
    (
        "POST",
        "/api/v1/repos/{owner}/{name}/pulls/{number}/ci-approval",
    ),
    (
        "PUT",
        "/api/v1/repos/{owner}/{name}/pulls/{number}/auto-merge",
    ),
    (
        "PUT",
        "/api/v1/repos/{owner}/{name}/pulls/{number}/merge-queue",
    ),
    (
        "PATCH",
        "/api/v1/repos/{owner}/{name}/pulls/{number}/comments/{id}/resolution",
    ),
    (
        "POST",
        "/api/v1/repos/{owner}/{name}/pulls/{number}/comments/{id}/suggestion/apply",
    ),
    (
        "POST",
        "/api/v1/repos/{owner}/{name}/pulls/{number}/suggestions/apply",
    ),
    (
        "POST",
        "/api/v1/repos/{owner}/{name}/pulls/{number}/reviewers",
    ),
    // CI pipeline control tools (no free text).
    ("POST", "/api/v1/repos/{owner}/{name}/pipelines/{id}/retry"),
    ("POST", "/api/v1/repos/{owner}/{name}/pipelines/{id}/cancel"),
];

/// Request-struct `String` fields on masked routes that are structured
/// lookups, enums, or Git object IDs rather than published free text.
/// Adding any new `String` field to a masked request struct without either
/// adding a `FieldRule` in `MASKED_ROUTES` or signing it off here fails the
/// contract test.
const NON_TEXT_REQUEST_FIELDS: &[(&str, &str, &str)] = &[
    // CreateIssueRequest
    ("POST", "/api/v1/repos/{owner}/{name}/issues", "labels"),
    ("POST", "/api/v1/repos/{owner}/{name}/issues", "assignee"),
    ("POST", "/api/v1/repos/{owner}/{name}/issues", "template"),
    // UpdateIssueRequest
    (
        "PATCH",
        "/api/v1/repos/{owner}/{name}/issues/{number}",
        "state",
    ),
    (
        "PATCH",
        "/api/v1/repos/{owner}/{name}/issues/{number}",
        "labels",
    ),
    (
        "PATCH",
        "/api/v1/repos/{owner}/{name}/issues/{number}",
        "assignee",
    ),
    // CreatePrRequest
    ("POST", "/api/v1/repos/{owner}/{name}/pulls", "head"),
    ("POST", "/api/v1/repos/{owner}/{name}/pulls", "base"),
    // UpdatePrRequest
    (
        "PATCH",
        "/api/v1/repos/{owner}/{name}/pulls/{number}",
        "state",
    ),
    // SubmitReviewRequest
    (
        "POST",
        "/api/v1/repos/{owner}/{name}/pulls/{number}/reviews",
        "action",
    ),
    (
        "POST",
        "/api/v1/repos/{owner}/{name}/pulls/{number}/reviews",
        "commit_id",
    ),
    // CreateReviewCommentRequest
    (
        "POST",
        "/api/v1/repos/{owner}/{name}/pulls/{number}/comments",
        "side",
    ),
    (
        "POST",
        "/api/v1/repos/{owner}/{name}/pulls/{number}/comments",
        "start_side",
    ),
    (
        "POST",
        "/api/v1/repos/{owner}/{name}/pulls/{number}/comments",
        "commit_id",
    ),
    // CreateOrUpdateFileRequest (`write_file`): existing start ref + blob OID
    (
        "POST",
        "/api/v1/repos/{owner}/{name}/contents/{*path}",
        "from",
    ),
    (
        "POST",
        "/api/v1/repos/{owner}/{name}/contents/{*path}",
        "sha",
    ),
    // DeleteFileQuery: blob OID
    (
        "DELETE",
        "/api/v1/repos/{owner}/{name}/contents/{*path}",
        "sha",
    ),
];

/// Extract every field (public or private) whose type mentions `String` from
/// `pub struct <struct_name> { ... }` in `source`, honoring `#[serde(rename = "...")]`.
fn extract_string_fields(source: &str, struct_name: &str) -> Vec<String> {
    let header = format!("pub struct {struct_name}");
    let start = source
        .find(&header)
        .unwrap_or_else(|| panic!("struct `{struct_name}` not found"));
    let body_start = source[start..]
        .find('{')
        .map(|i| start + i + 1)
        .unwrap_or_else(|| panic!("struct `{struct_name}` has no body"));
    let mut depth = 1usize;
    let mut body_end = body_start;
    for (idx, ch) in source[body_start..].char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    body_end = body_start + idx;
                    break;
                }
            }
            _ => {}
        }
    }
    let body = &source[body_start..body_end];
    let mut fields = Vec::new();
    let mut pending_rename: Option<String> = None;
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("//") {
            continue;
        }
        if trimmed.starts_with('#') {
            if let Some(rest) = trimmed.split("rename = \"").nth(1) {
                if let Some(renamed) = rest.split('"').next() {
                    pending_rename = Some(renamed.to_string());
                }
            }
            continue;
        }
        let rest = trimmed
            .strip_prefix("pub(crate) ")
            .or_else(|| trimmed.strip_prefix("pub(super) "))
            .or_else(|| trimmed.strip_prefix("pub "))
            .unwrap_or(trimmed);
        if let Some((name, ty)) = rest.split_once(':') {
            let name = name.trim();
            let ty = ty.trim();
            let is_ident =
                !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            let wire_name = pending_rename.take().unwrap_or_else(|| name.to_string());
            if is_ident && ty.contains("String") {
                fields.push(wire_name);
            }
        }
    }
    fields
}

/// Guard test: adding a new issue/PR write route, a new non-read MCP tool, or
/// a new `String` field to any masked request struct (including `write_file`'s
/// `CreateOrUpdateFileRequest`) without wiring its rule into
/// `rg_http::agent_mask::MASKED_ROUTES` (or signing it off as non-text) fails
/// immediately.
#[tokio::test]
async fn every_agent_write_route_is_masked_or_signed_off() {
    use std::collections::BTreeSet;

    use rg_http::agent_mask::{FieldRule, MaskExecution};

    let (db, dir) = setup_test_db().await;
    let repo_root = dir.path().join("repos");
    std::fs::create_dir_all(&repo_root).unwrap();
    let state = build_test_app_state_with(db, repo_root, StateOverrides::default());
    let (_, facts) = rg_http::create_router_for_test_with_routes(state);

    let mounted: BTreeSet<(&str, &str)> = facts
        .iter()
        .map(|fact| (fact.method, fact.path.as_str()))
        .collect();

    // 1. Every entry in `MASKED_ROUTES` must be mounted, unique, and non-empty.
    let mut seen_masked = BTreeSet::new();
    for spec in rg_http::agent_mask::MASKED_ROUTES {
        assert!(
            mounted.contains(&(spec.method, spec.path)),
            "MASKED_ROUTES entry `{} {}` does not match any mounted route",
            spec.method,
            spec.path
        );
        assert!(
            !spec.fields.is_empty(),
            "MASKED_ROUTES entry `{} {}` must declare at least one field rule",
            spec.method,
            spec.path
        );
        assert!(
            seen_masked.insert((spec.method, spec.path)),
            "duplicate MASKED_ROUTES entry `{} {}`",
            spec.method,
            spec.path
        );
    }

    // 1b. Pin the multi-rule contracts for `write_file` and inline review comments.
    let write_file_spec =
        rg_http::agent_mask::route_spec("POST", "/api/v1/repos/{owner}/{name}/contents/{*path}")
            .expect("write_file must be governed in MASKED_ROUTES");
    assert_eq!(write_file_spec.execution, MaskExecution::HandlerBodyRoom);
    assert!(write_file_spec
        .fields
        .contains(&("message", FieldRule::Mask)));
    assert!(write_file_spec
        .fields
        .contains(&("path", FieldRule::RejectIfMatched)));
    assert!(write_file_spec
        .fields
        .contains(&("branch", FieldRule::RejectIfMatched)));
    assert!(write_file_spec
        .fields
        .contains(&("content", FieldRule::KeepContentUntouched)));

    let review_comment_spec = rg_http::agent_mask::route_spec(
        "POST",
        "/api/v1/repos/{owner}/{name}/pulls/{number}/comments",
    )
    .expect("create_review_comment must be governed in MASKED_ROUTES");
    assert!(review_comment_spec
        .fields
        .contains(&("path", FieldRule::RejectIfMatched)));
    assert!(review_comment_spec
        .fields
        .contains(&("body", FieldRule::Mask)));
    assert!(review_comment_spec
        .fields
        .contains(&("suggestion", FieldRule::QuoteSuggestionIfMatched)));

    // 2. Every entry in `NON_TEXT_WRITE_ROUTES` must be mounted, unique, and
    //    disjoint from `MASKED_ROUTES`.
    let mut signed_off = BTreeSet::new();
    for &(method, path) in NON_TEXT_WRITE_ROUTES {
        assert!(
            mounted.contains(&(method, path)),
            "NON_TEXT_WRITE_ROUTES entry `{method} {path}` does not match any mounted route"
        );
        assert!(
            rg_http::agent_mask::route_spec(method, path).is_none(),
            "`{method} {path}` is in both MASKED_ROUTES and NON_TEXT_WRITE_ROUTES"
        );
        assert!(
            signed_off.insert((method, path)),
            "duplicate NON_TEXT_WRITE_ROUTES entry `{method} {path}`"
        );
    }

    // 3. Every write route declared by any MCP tool must be masked or signed off.
    let mut missing = Vec::new();
    for tool in rg_mcp::tools::tool_names() {
        for route in rg_mcp::tools::tool_routes(tool).unwrap_or(&[]) {
            if matches!(route.method, "GET" | "HEAD") {
                continue;
            }
            let key = (route.method, route.path);
            if rg_http::agent_mask::route_spec(route.method, route.path).is_none()
                && !signed_off.contains(&key)
            {
                missing.push(format!(
                    "MCP tool `{tool}` -> {} {}",
                    route.method, route.path
                ));
            }
        }
    }

    // 4. Every POST/PATCH/PUT route under issues or pulls on the HTTP API must
    //    be masked or signed off.
    for fact in &facts {
        if !matches!(fact.method, "POST" | "PATCH" | "PUT") {
            continue;
        }
        let is_discussion_family = fact.path.starts_with("/api/v1/repos/{owner}/{name}/issues")
            || fact.path.starts_with("/api/v1/repos/{owner}/{name}/pulls");
        if !is_discussion_family {
            continue;
        }
        let key = (fact.method, fact.path.as_str());
        if rg_http::agent_mask::route_spec(fact.method, &fact.path).is_none()
            && !signed_off.contains(&key)
        {
            missing.push(format!("HTTP route {} {}", fact.method, fact.path));
        }
    }

    assert!(
        missing.is_empty(),
        "unmasked agent write routes found — add them to `rg_http::agent_mask::MASKED_ROUTES` \
         (or sign them off in `NON_TEXT_WRITE_ROUTES` if they carry no free text):\n{}",
        missing.join("\n")
    );

    // 5. Field-level contract: every `String` field of every masked route's
    //    request struct must either carry a `FieldRule` in `MASKED_ROUTES` or
    //    be signed off in `NON_TEXT_REQUEST_FIELDS`. Adding a new text field
    //    to `CreateOrUpdateFileRequest` or any other masked struct fails here.
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let read_src = |rel: &str| {
        std::fs::read_to_string(manifest_dir.join(rel))
            .unwrap_or_else(|e| panic!("read {rel}: {e}"))
    };
    let struct_sources: &[(&str, &str, &str, &str)] = &[
        (
            "POST",
            "/api/v1/repos/{owner}/{name}/issues",
            "src/api/issues.rs",
            "CreateIssueRequest",
        ),
        (
            "PATCH",
            "/api/v1/repos/{owner}/{name}/issues/{number}",
            "src/api/issues.rs",
            "UpdateIssueRequest",
        ),
        (
            "POST",
            "/api/v1/repos/{owner}/{name}/issues/{number}/comments",
            "src/api/issues.rs",
            "CreateCommentRequest",
        ),
        (
            "PATCH",
            "/api/v1/repos/{owner}/{name}/issues/comments/{comment_id}",
            "src/api/issues.rs",
            "EditCommentRequest",
        ),
        (
            "POST",
            "/api/v1/repos/{owner}/{name}/issues/{number}/agent-question",
            "src/api/agent_runs.rs",
            "AskQuestionRequest",
        ),
        (
            "POST",
            "/api/v1/repos/{owner}/{name}/issues/{number}/time",
            "src/api/time_tracking.rs",
            "AddTimeRequest",
        ),
        (
            "POST",
            "/api/v1/repos/{owner}/{name}/pulls",
            "src/api/pulls.rs",
            "CreatePrRequest",
        ),
        (
            "PATCH",
            "/api/v1/repos/{owner}/{name}/pulls/{number}",
            "src/api/pulls.rs",
            "UpdatePrRequest",
        ),
        (
            "POST",
            "/api/v1/repos/{owner}/{name}/pulls/{number}/reviews",
            "src/api/reviews.rs",
            "SubmitReviewRequest",
        ),
        (
            "POST",
            "/api/v1/repos/{owner}/{name}/pulls/{number}/reviews/{id}/dismiss",
            "src/api/reviews.rs",
            "DismissReviewRequest",
        ),
        (
            "POST",
            "/api/v1/repos/{owner}/{name}/pulls/{number}/comments",
            "src/api/reviews.rs",
            "CreateReviewCommentRequest",
        ),
        (
            "PATCH",
            "/api/v1/repos/{owner}/{name}/pulls/{number}/comments/{id}",
            "src/api/issues.rs",
            "EditCommentRequest",
        ),
        (
            "POST",
            "/api/v1/repos/{owner}/{name}/contents/{*path}",
            "src/api/repo_content.rs",
            "CreateOrUpdateFileRequest",
        ),
        (
            "DELETE",
            "/api/v1/repos/{owner}/{name}/contents/{*path}",
            "src/api/repo_content.rs",
            "DeleteFileQuery",
        ),
    ];

    assert_eq!(
        struct_sources.len(),
        rg_http::agent_mask::MASKED_ROUTES.len(),
        "every route in MASKED_ROUTES must declare its request struct in the field guard"
    );

    let non_text_fields: BTreeSet<(&str, &str, &str)> =
        NON_TEXT_REQUEST_FIELDS.iter().copied().collect();
    let mut unseen_non_text = non_text_fields.clone();
    let mut uncovered_fields = Vec::new();

    for &(method, path, rel_file, struct_name) in struct_sources {
        let spec = rg_http::agent_mask::route_spec(method, path)
            .unwrap_or_else(|| panic!("missing MASKED_ROUTES entry for {method} {path}"));
        let src = read_src(rel_file);
        let string_fields = extract_string_fields(&src, struct_name);
        for field in &string_fields {
            let governed = spec.fields.iter().any(|&(name, _)| name == field);
            let signed = non_text_fields.contains(&(method, path, field.as_str()));
            assert!(
                !(governed && signed),
                "{struct_name}.{field} is both in MASKED_ROUTES and NON_TEXT_REQUEST_FIELDS"
            );
            if signed {
                unseen_non_text.remove(&(method, path, field.as_str()));
            } else if !governed {
                uncovered_fields.push(format!("{method} {path} -> {struct_name}.{field}"));
            }
        }
    }
    assert!(
        uncovered_fields.is_empty(),
        "ungoverned String fields on masked routes — add a FieldRule in MASKED_ROUTES or sign \
         off in NON_TEXT_REQUEST_FIELDS:\n{}",
        uncovered_fields.join("\n")
    );
    assert!(
        unseen_non_text.is_empty(),
        "stale NON_TEXT_REQUEST_FIELDS entries not present on their struct: {unseen_non_text:?}"
    );

    // 6. Handler-executed routes (`HandlerBodyRoom`) must actually call
    //    `apply_file_edit_mask` inside their handlers.
    let repo_content_src = read_src("src/api/repo_content.rs");
    for handler_fn in [
        "pub async fn create_or_update_file(",
        "pub async fn delete_file(",
    ] {
        let start = repo_content_src
            .find(handler_fn)
            .unwrap_or_else(|| panic!("handler `{handler_fn}` not found"));
        let next_fn = repo_content_src[start + handler_fn.len()..]
            .find("\npub async fn ")
            .map(|i| start + handler_fn.len() + i)
            .unwrap_or(repo_content_src.len());
        let body = &repo_content_src[start..next_fn];
        assert!(
            body.contains("apply_file_edit_mask"),
            "handler `{handler_fn}` must invoke `crate::agent_mask::apply_file_edit_mask`"
        );
    }
}

/// Round 1 finding 1: `write_file` through standard MCP masks the commit
/// message, leaves file content untouched (verified directly in Git), rejects
/// secrets in the file path or branch name without echoing the value, and
/// handles bodies larger than 2 MiB through `body_room::read_edit`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn write_file_masks_commit_message_keeps_content_and_rejects_secret_in_path_or_branch() {
    let f = fixture(Some(OLD_KEY)).await;
    let run = f.start_real_run().await;
    f.save_profile(rg_core::agent::profile::ModelKey::Set(NEW_KEY.to_string()))
        .await;

    let bare = f.state.repo_root.join("alice/app.git");
    let bare_arg = bare.to_string_lossy().to_string();
    let branch = format!("agent/{BOT}/1-fix");
    let both = [OLD_KEY, NEW_KEY];
    let leak_msg = full_leak_payload(&both);

    // 1. Standard MCP `write_file`: file content keeps secrets untouched;
    //    commit message is masked (both OLD_KEY and NEW_KEY + base64).
    let raw_content = format!("let issued = \"{OLD_KEY}\";\nlet rotated = \"{NEW_KEY}\";\n");
    let res = f
        .mcp_call(
            &run.token,
            "write_file",
            serde_json::json!({
                "owner": "alice",
                "repo": "app",
                "branch": branch,
                "path": "notes/result.txt",
                "content": raw_content,
                "message": leak_msg,
            }),
        )
        .await;
    assert_eq!(res["result"]["isError"], false, "write_file: {res}");

    let commit_msg = git(
        &["--git-dir", &bare_arg, "log", "-1", "--format=%B", &branch],
        None,
    );
    assert_masked("mcp write_file git commit message", &commit_msg, &both);

    let git_content = git(
        &[
            "--git-dir",
            &bare_arg,
            "show",
            &format!("{branch}:notes/result.txt"),
        ],
        None,
    );
    assert_eq!(
        format!("{git_content}\n"),
        raw_content,
        "write_file must not alter file content"
    );

    let head_before_refusals = git(&["--git-dir", &bare_arg, "rev-parse", &branch], None);

    // 2. Secret (raw or base64) in file path -> refused with clear message
    //    without echoing the secret, and Git HEAD does not move.
    let b64_old = base64::engine::general_purpose::STANDARD_NO_PAD.encode(OLD_KEY);
    for bad_path in [
        format!("notes/leak-{OLD_KEY}.txt"),
        format!("notes/leak-b64-{b64_old}.txt"),
    ] {
        let res = f
            .mcp_call(
                &run.token,
                "write_file",
                serde_json::json!({
                    "owner": "alice",
                    "repo": "app",
                    "branch": branch,
                    "path": bad_path,
                    "content": "clean\n",
                    "message": "clean commit",
                }),
            )
            .await;
        assert_eq!(
            res["result"]["isError"], true,
            "write_file must refuse secret in path: {res}"
        );
        let err_text = res["result"]["content"][0]["text"].as_str().unwrap_or("");
        assert!(
            !err_text.contains(OLD_KEY)
                && !err_text.contains(&b64_old)
                && !err_text.contains(&bad_path),
            "path refusal must not echo the secret or path: {err_text}"
        );
        assert_eq!(
            git(&["--git-dir", &bare_arg, "rev-parse", &branch], None),
            head_before_refusals,
            "refused path write must not create a commit"
        );
    }

    // 3. Secret in branch name (creating a new branch under write_ref_prefix)
    //    -> refused without echoing the secret, and branch is not created.
    let bad_branch = format!("agent/{BOT}/leak-{NEW_KEY}");
    let res = f
        .mcp_call(
            &run.token,
            "write_file",
            serde_json::json!({
                "owner": "alice",
                "repo": "app",
                "branch": bad_branch,
                "from": "main",
                "path": "notes/branch-leak.txt",
                "content": "clean\n",
                "message": "clean commit",
            }),
        )
        .await;
    assert_eq!(
        res["result"]["isError"], true,
        "write_file must refuse secret in branch name: {res}"
    );
    let err_text = res["result"]["content"][0]["text"].as_str().unwrap_or("");
    assert!(
        !err_text.contains(NEW_KEY) && !err_text.contains(&bad_branch),
        "branch refusal must not echo the secret or branch: {err_text}"
    );
    let branch_exists = rg_git::cli_gateway::global_gateway()
        .as_ref()
        .unwrap()
        .run(
            &[
                "--git-dir",
                &bare_arg,
                "rev-parse",
                "--verify",
                &format!("refs/heads/{bad_branch}"),
            ],
            None,
        )
        .unwrap()
        .success();
    assert!(!branch_exists, "refused branch must not be created in Git");

    // 4. File larger than 2 MiB through standard MCP `write_file` still works
    //    via `body_room::read_edit`, masking the commit message and keeping
    //    the >2 MiB content intact.
    let big_content = format!("{}{OLD_KEY}\n", "x".repeat(2 * 1024 * 1024 + 4096));
    let res = f
        .mcp_call(
            &run.token,
            "write_file",
            serde_json::json!({
                "owner": "alice",
                "repo": "app",
                "branch": branch,
                "path": "notes/big.txt",
                "content": big_content,
                "message": format!("big {leak_msg}"),
            }),
        )
        .await;
    assert_eq!(
        res["result"]["isError"], false,
        "write_file >2 MiB must succeed via body_room::read_edit: {res}"
    );
    let big_commit_msg = git(
        &["--git-dir", &bare_arg, "log", "-1", "--format=%B", &branch],
        None,
    );
    assert_masked(
        "mcp write_file >2 MiB commit message",
        &big_commit_msg,
        &both,
    );
    let big_git_content = git(
        &[
            "--git-dir",
            &bare_arg,
            "show",
            &format!("{branch}:notes/big.txt"),
        ],
        None,
    );
    assert_eq!(
        format!("{big_git_content}\n"),
        big_content,
        "write_file >2 MiB must leave file content untouched in Git"
    );
}

/// Round 1 finding 2: inline review comments refuse secrets in `path`, keep
/// clean suggestions anchored to the real file and applicable, and demote a
/// suggestion whose code matches a secret into a masked quoted remark with no
/// Apply action (`suggestion = None`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn review_comment_rejects_secret_in_path_quotes_masked_suggestion_and_keeps_clean_suggestion()
{
    let f = fixture(Some(OLD_KEY)).await;
    let run = f.start_real_run().await;
    f.save_profile(rg_core::agent::profile::ModelKey::Set(NEW_KEY.to_string()))
        .await;

    let both = [OLD_KEY, NEW_KEY];
    let leak_body = full_leak_payload(&both);

    // Open PR #1 through standard MCP.
    let res = f
        .mcp_call(
            &run.token,
            "create_pr",
            serde_json::json!({
                "owner": "alice",
                "repo": "app",
                "title": "Agent PR",
                "body": "Body",
                "head": format!("agent/{BOT}/1-fix"),
                "base": "main",
            }),
        )
        .await;
    assert_eq!(res["result"]["isError"], false, "create_pr: {res}");
    let pr = rg_core::pull_request::get_pr(&f.db, f.repo_id, 1)
        .await
        .unwrap();

    // 1. Secret in `path` -> refused without echoing the secret or path, and
    //    no comment row is persisted.
    let bad_path = format!("README-{OLD_KEY}.md");
    let res = f
        .mcp_call(
            &run.token,
            "create_review_comment",
            serde_json::json!({
                "owner": "alice",
                "repo": "app",
                "number": 1,
                "path": bad_path,
                "line": 2,
                "side": "RIGHT",
                "commit_id": f.fix_head_sha,
                "body": "Comment with bad path",
            }),
        )
        .await;
    assert_eq!(
        res["result"]["isError"], true,
        "review comment with secret in path must be refused: {res}"
    );
    let err_text = res["result"]["content"][0]["text"].as_str().unwrap_or("");
    assert!(
        !err_text.contains(OLD_KEY) && !err_text.contains(&bad_path),
        "path refusal must not echo secret or path: {err_text}"
    );
    let count = rg_db::entities::review_comment::Entity::find()
        .filter(rg_db::entities::review_comment::Column::PrId.eq(pr.id))
        .all(&f.db)
        .await
        .unwrap()
        .len();
    assert_eq!(count, 0, "refused path comment must not be stored");

    // 2. Suggestion whose code matches a secret -> saved on real file as a
    //    masked quoted remark (`quote_suggestion`) with `suggestion = None`.
    let res = f
        .mcp_call(
            &run.token,
            "create_review_comment",
            serde_json::json!({
                "owner": "alice",
                "repo": "app",
                "number": 1,
                "path": "README.md",
                "line": 2,
                "side": "RIGHT",
                "commit_id": f.fix_head_sha,
                "body": format!("Suggested fix {PLAIN_CONTEXT}"),
                "suggestion": format!("let secret = \"{leak_body}\";"),
            }),
        )
        .await;
    assert_eq!(
        res["result"]["isError"], false,
        "masked suggestion should be saved as quoted remark: {res}"
    );
    let comments = rg_db::entities::review_comment::Entity::find()
        .filter(rg_db::entities::review_comment::Column::PrId.eq(pr.id))
        .all(&f.db)
        .await
        .unwrap();
    assert_eq!(comments.len(), 1);
    let quoted = &comments[0];
    assert_eq!(quoted.path, "README.md");
    assert_eq!(
        quoted.suggestion, None,
        "masked suggestion must not be stored as an applicable suggestion"
    );
    assert!(
        quoted.body.contains("```suggestion"),
        "masked suggestion must be quoted in body: {}",
        quoted.body
    );
    assert_masked("quoted masked suggestion", &quoted.body, &both);
    let apply_quoted = f
        .mcp_call(
            &run.token,
            "apply_suggestion",
            serde_json::json!({
                "owner": "alice",
                "repo": "app",
                "number": 1,
                "comment_id": quoted.id,
            }),
        )
        .await;
    assert_eq!(
        apply_quoted["result"]["isError"], true,
        "quoted masked suggestion must not be applicable: {apply_quoted}"
    );

    // 3. Clean ordinary suggestion on real file -> stays anchored to
    //    `README.md`, preserves exact code in `suggestion`, and applies cleanly
    //    into Git.
    let res = f
        .mcp_call(
            &run.token,
            "create_review_comment",
            serde_json::json!({
                "owner": "alice",
                "repo": "app",
                "number": 1,
                "path": "README.md",
                "line": 2,
                "side": "RIGHT",
                "commit_id": f.fix_head_sha,
                "body": "Clean wording tweak",
                "suggestion": "line 2 cleanly fixed",
            }),
        )
        .await;
    assert_eq!(
        res["result"]["isError"], false,
        "clean suggestion comment: {res}"
    );
    let comments = rg_db::entities::review_comment::Entity::find()
        .filter(rg_db::entities::review_comment::Column::PrId.eq(pr.id))
        .all(&f.db)
        .await
        .unwrap();
    let clean = comments
        .iter()
        .find(|c| c.body == "Clean wording tweak")
        .expect("clean comment stored");
    assert_eq!(clean.path, "README.md");
    assert_eq!(clean.suggestion.as_deref(), Some("line 2 cleanly fixed"));

    let apply = f
        .mcp_call(
            &run.token,
            "apply_suggestion",
            serde_json::json!({
                "owner": "alice",
                "repo": "app",
                "number": 1,
                "comment_id": clean.id,
            }),
        )
        .await;
    assert_eq!(
        apply["result"]["isError"], false,
        "clean suggestion must remain applicable: {apply}"
    );
    let bare = f.state.repo_root.join("alice/app.git");
    let updated_readme = git(
        &[
            "--git-dir",
            bare.to_string_lossy().as_ref(),
            "show",
            &format!("agent/{BOT}/1-fix:README.md"),
        ],
        None,
    );
    assert_eq!(updated_readme, "line 1\nline 2 cleanly fixed");
}

/// Round 1 finding 3: `pipeline_jobs.mask_secrets_encrypted` is cleared to
/// `NULL` in the same transaction that ends the job across every outcome
/// (success, failure, cancellation, lost runner) for both external and
/// embedded runners, and a late `store_token_with_mask` after cancellation is
/// rejected without restoring the snapshot or storing a token.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn job_mask_snapshot_is_cleared_on_every_terminal_outcome_and_refuses_late_write_after_cancel(
) {
    // Helper to spawn a fresh agent pipeline+job on a clean fixture.
    async fn setup_job(
        embedded: bool,
    ) -> (
        Fixture,
        i64,
        i64,
        i64,
        i64,
        Option<i64>,
        rg_core::agent::job::PreparedToken,
        String,
    ) {
        let f = fixture(Some(OLD_KEY)).await;
        rg_core::issue::service::update_issue(
            &f.state.db_pools(),
            f.repo_id,
            1,
            None,
            None,
            None,
            None,
            Some(Some(f.bot.id)),
            None,
            Some(f.alice_id),
            Some(&f.state.agent_run_launcher()),
        )
        .await
        .unwrap();
        let run = rg_db::entities::agent_run::Entity::find()
            .all(&f.db)
            .await
            .unwrap()
            .into_iter()
            .max_by_key(|r| r.id)
            .unwrap();
        let attempt = rg_db::ops::agent_run_ops::attempts_of_run(&f.db, run.id)
            .await
            .unwrap()
            .pop()
            .unwrap();
        let pipeline_id = attempt.pipeline_id.unwrap();
        let stage = rg_db::ops::pipeline_ops::create_stage(&f.db, pipeline_id, "agent", 0)
            .await
            .unwrap();
        let job = rg_db::ops::pipeline_ops::create_job(
            &f.db,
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
        let pipeline = rg_db::ops::pipeline_ops::get_pipeline(&f.db, pipeline_id)
            .await
            .unwrap()
            .unwrap();
        let creds = rg_core::agent::job::job_credentials(
            &f.db,
            true,
            &f.state.encryption_key,
            Some(&f.base),
            &pipeline,
        )
        .await
        .unwrap()
        .unwrap()
        .unwrap();
        let sealed =
            rg_core::agent::job::seal_mask_snapshot(&creds.masked, &f.state.encryption_key)
                .unwrap();

        let runner_id = if embedded {
            rg_db::ops::pipeline_ops::start_job_if_active(&f.db, job.id, None)
                .await
                .unwrap();
            rg_core::agent::job::store_token_with_mask(&f.db, job.id, &sealed, &creds.token)
                .await
                .unwrap();
            None
        } else {
            let (runner, _) = rg_db::ops::runner_ops::register_runner(
                &f.db,
                None,
                f.repo_id,
                "ext-runner",
                "[]",
                None,
                None,
                None,
            )
            .await
            .unwrap();
            rg_db::ops::runner_ops::mark_polling_runner_online(&f.db, runner.id)
                .await
                .unwrap();
            let hand_out = rg_core::agent::job::hand_out(creds.token.clone());
            let claimed = rg_db::ops::pipeline_ops::assign_job_with_mask_snapshot(
                &f.db,
                &job,
                runner.id,
                &sealed,
                Some(&*hand_out),
            )
            .await
            .unwrap();
            assert!(claimed);
            let assigned = rg_db::ops::pipeline_ops::get_job_without_log(&f.db, job.id)
                .await
                .unwrap()
                .unwrap();
            let started = rg_db::ops::pipeline_ops::start_runner_job(
                &f.db,
                &assigned,
                chrono::Utc::now().naive_utc(),
            )
            .await
            .unwrap();
            assert!(started);
            Some(runner.id)
        };

        let active_job = rg_db::ops::pipeline_ops::get_job_without_log(&f.db, job.id)
            .await
            .unwrap()
            .unwrap();
        assert!(
            active_job.mask_secrets_encrypted.is_some(),
            "snapshot must be present while running (embedded={embedded})"
        );
        (
            f,
            pipeline_id,
            stage.id,
            job.id,
            attempt.id,
            runner_id,
            creds.token,
            sealed,
        )
    }

    // 1. Embedded runner outcomes: success, failed, canceled, lost, hand_back.
    for outcome in ["success", "failed", "canceled", "lost", "hand_back"] {
        let (f, pipeline_id, stage_id, job_id, _, _, _, _) = setup_job(true).await;
        let now = Some(chrono::Utc::now().naive_utc());
        match outcome {
            "success" => {
                let t = rg_db::ops::pipeline_ops::finish_embedded_job(
                    &f.db,
                    pipeline_id,
                    stage_id,
                    job_id,
                    "success",
                    Some(0),
                    Some("ok"),
                    now,
                )
                .await
                .unwrap();
                assert!(t.job_settled);
            }
            "failed" => {
                let t = rg_db::ops::pipeline_ops::finish_embedded_job(
                    &f.db,
                    pipeline_id,
                    stage_id,
                    job_id,
                    "failed",
                    Some(1),
                    Some("boom"),
                    now,
                )
                .await
                .unwrap();
                assert!(t.job_settled);
            }
            "canceled" => {
                assert!(
                    rg_db::ops::pipeline_ops::cancel_pipeline_chain(&f.db, pipeline_id)
                        .await
                        .unwrap()
                );
            }
            "lost" => {
                let job = rg_db::ops::pipeline_ops::get_job_without_log(&f.db, job_id)
                    .await
                    .unwrap()
                    .unwrap();
                let res = rg_db::ops::pipeline_ops::fail_lost_job(&f.db, &job, "runner gone")
                    .await
                    .unwrap();
                assert!(res.is_some());
            }
            "hand_back" => {
                let res = rg_db::ops::pipeline_ops::hand_back_active_job(&f.db, job_id)
                    .await
                    .unwrap();
                assert!(matches!(res, rg_db::ops::pipeline_ops::HandBack::Ended(_)));
            }
            _ => unreachable!(),
        }
        let finished = rg_db::ops::pipeline_ops::get_job_without_log(&f.db, job_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            finished.mask_secrets_encrypted, None,
            "embedded runner must clear mask_secrets_encrypted on {outcome}"
        );
    }

    // 2. External runner outcomes: success, failed, canceled, lost, hand_back.
    for outcome in ["success", "failed", "canceled", "lost", "hand_back"] {
        let (f, pipeline_id, _, job_id, _, runner_id, _, _) = setup_job(false).await;
        let runner_id = runner_id.unwrap();
        let now = Some(chrono::Utc::now().naive_utc());
        let job = rg_db::ops::pipeline_ops::get_job_without_log(&f.db, job_id)
            .await
            .unwrap()
            .unwrap();
        match outcome {
            "success" => {
                let t = rg_db::ops::pipeline_ops::finish_runner_job(
                    &f.db,
                    runner_id,
                    &job,
                    "success",
                    Some(0),
                    None,
                    now,
                )
                .await
                .unwrap();
                assert!(t.job_settled);
            }
            "failed" => {
                let t = rg_db::ops::pipeline_ops::finish_runner_job(
                    &f.db,
                    runner_id,
                    &job,
                    "failed",
                    Some(1),
                    None,
                    now,
                )
                .await
                .unwrap();
                assert!(t.job_settled);
            }
            "canceled" => {
                assert!(
                    rg_db::ops::pipeline_ops::cancel_pipeline_chain(&f.db, pipeline_id)
                        .await
                        .unwrap()
                );
            }
            "lost" => {
                let res = rg_db::ops::pipeline_ops::fail_lost_job(&f.db, &job, "runner gone")
                    .await
                    .unwrap();
                assert!(res.is_some());
            }
            "hand_back" => {
                let res = rg_db::ops::pipeline_ops::hand_back_active_job(&f.db, job_id)
                    .await
                    .unwrap();
                assert!(matches!(res, rg_db::ops::pipeline_ops::HandBack::Ended(_)));
            }
            _ => unreachable!(),
        }
        let finished = rg_db::ops::pipeline_ops::get_job_without_log(&f.db, job_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            finished.mask_secrets_encrypted, None,
            "external runner must clear mask_secrets_encrypted on {outcome}"
        );
    }

    // 3. Late `store_token_with_mask` after pipeline cancellation (while
    //    `agent_run` itself has not been settled yet) must fail and leave
    //    `mask_secrets_encrypted = NULL` and zero tokens in DB.
    let f = fixture(Some(OLD_KEY)).await;
    rg_core::issue::service::update_issue(
        &f.state.db_pools(),
        f.repo_id,
        1,
        None,
        None,
        None,
        None,
        Some(Some(f.bot.id)),
        None,
        Some(f.alice_id),
        Some(&f.state.agent_run_launcher()),
    )
    .await
    .unwrap();
    let run = rg_db::entities::agent_run::Entity::find()
        .all(&f.db)
        .await
        .unwrap()
        .into_iter()
        .max_by_key(|r| r.id)
        .unwrap();
    let attempt = rg_db::ops::agent_run_ops::attempts_of_run(&f.db, run.id)
        .await
        .unwrap()
        .pop()
        .unwrap();
    let pipeline_id = attempt.pipeline_id.unwrap();
    let stage = rg_db::ops::pipeline_ops::create_stage(&f.db, pipeline_id, "agent", 0)
        .await
        .unwrap();
    let job = rg_db::ops::pipeline_ops::create_job(
        &f.db,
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
    let pipeline = rg_db::ops::pipeline_ops::get_pipeline(&f.db, pipeline_id)
        .await
        .unwrap()
        .unwrap();
    let creds = rg_core::agent::job::job_credentials(
        &f.db,
        true,
        &f.state.encryption_key,
        Some(&f.base),
        &pipeline,
    )
    .await
    .unwrap()
    .unwrap()
    .unwrap();
    let sealed =
        rg_core::agent::job::seal_mask_snapshot(&creds.masked, &f.state.encryption_key).unwrap();

    // `set_job_mask_snapshot` must refuse a `pending` job (only `running` jobs
    // accept a snapshot).
    let pending_write =
        rg_db::ops::pipeline_ops::set_job_mask_snapshot(&f.db, job.id, &sealed).await;
    assert!(
        pending_write.is_err(),
        "set_job_mask_snapshot must fail while job is still pending"
    );
    rg_db::ops::pipeline_ops::start_job_if_active(&f.db, job.id, None)
        .await
        .unwrap();

    // Cancel the pipeline before the embedded runner commits its token+snapshot.
    assert!(
        rg_db::ops::pipeline_ops::cancel_pipeline_chain(&f.db, pipeline_id)
            .await
            .unwrap()
    );

    let late =
        rg_core::agent::job::store_token_with_mask(&f.db, job.id, &sealed, &creds.token).await;
    assert!(
        late.is_err(),
        "late store_token_with_mask after cancellation must fail"
    );
    let canceled_job = rg_db::ops::pipeline_ops::get_job_without_log(&f.db, job.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        canceled_job.mask_secrets_encrypted, None,
        "late hand-out must not restore mask_secrets_encrypted on canceled job"
    );
    let tokens = rg_db::entities::access_token::Entity::find()
        .filter(rg_db::entities::access_token::Column::AgentRunAttemptId.eq(attempt.id))
        .all(&f.db)
        .await
        .unwrap();
    assert!(
        tokens.is_empty(),
        "failed late store_token_with_mask must roll back token creation too"
    );
}
