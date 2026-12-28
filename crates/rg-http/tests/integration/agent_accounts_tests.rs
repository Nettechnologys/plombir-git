//! Agents as first-class participants (card_60a80311d512): a bot account of
//! its own, a token narrowed to repositories / MCP tools / unprotected
//! branches, a budget of its own, and an audit trail that says which tool did
//! what.
//!
//! Every test drives the real router over HTTP: the narrowing is enforced by
//! layers (the PAT middleware, the per-route gate, the MCP endpoint's in-process
//! dispatch), so a test that called a handler directly would be testing
//! nothing.

use std::path::Path;

use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, QueryOrder, Set, TransactionTrait,
};

use crate::common::{
    build_test_app_state_with, register_full, register_user, setup_test_db, wait_for_listener,
    StateOverrides,
};

fn git(args: &[&str], cwd: Option<&Path>) {
    let (success, stderr) = git_outcome(args, cwd);
    assert!(success, "git {args:?} failed: {}", stderr.trim());
}

/// Run git and report whether it succeeded, with what it printed to stderr.
fn git_outcome(args: &[&str], cwd: Option<&Path>) -> (bool, String) {
    let gateway = rg_git::cli_gateway::global_gateway()
        .as_ref()
        .expect("git gateway must initialize");
    let output = gateway.run(args, cwd).expect("git invocation failed");
    (output.success(), output.stderr_str().to_string())
}

struct Fixture {
    base: String,
    db: rg_db::DatabaseConnection,
    /// Instance administrator — registered first, so `alice` is not one.
    root: String,
    /// The human who owns the bot.
    alice: String,
    alice_id: i64,
    http: reqwest::Client,
    /// The router the server serves, for the one test that has to hand it a
    /// request extension no HTTP client can send.
    app: axum::Router,
    _dir: tempfile::TempDir,
}

/// A server with `alice/app` (main + feature, the bot is a writer on it) and
/// `alice/other` (the bot is a writer there too — so only the token's
/// confinement can keep it out).
async fn fixture(overrides: StateOverrides) -> Fixture {
    let (db, dir) = setup_test_db().await;
    let repo_root = dir.path().join("repos");
    std::fs::create_dir_all(&repo_root).unwrap();
    let state = build_test_app_state_with(db.clone(), repo_root.clone(), overrides);
    let app = rg_http::create_router_for_test(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let served = app.clone();
    tokio::spawn(async move {
        axum::serve(listener, served).await.unwrap();
    });
    wait_for_listener(&addr).await;
    let base = format!("http://{addr}");

    let root = register_user(&base, "root", "root@example.test", "Qz7$wRtm").await;
    let (alice, alice_id) = register_full(&base, "alice", "alice@example.test").await;
    let http = reqwest::Client::new();

    for name in ["app", "other"] {
        let repo =
            rg_core::repo::service::create_repo(&db, alice_id, name, None, true, &repo_root, None)
                .await
                .unwrap();
        let bare = repo_root.join(format!("alice/{name}.git"));
        let bare = bare.to_string_lossy().to_string();
        let worktree = tempfile::tempdir().unwrap();
        git(&["init", "--initial-branch=main"], Some(worktree.path()));
        git(&["config", "user.name", "Seed"], Some(worktree.path()));
        git(
            &["config", "user.email", "seed@example.test"],
            Some(worktree.path()),
        );
        std::fs::write(worktree.path().join("README.md"), "seed\n").unwrap();
        git(&["add", "."], Some(worktree.path()));
        git(&["commit", "-m", "seed"], Some(worktree.path()));
        git(&["push", &bare, "main"], Some(worktree.path()));
        git(&["checkout", "-b", "feature"], Some(worktree.path()));
        std::fs::write(worktree.path().join("feature.txt"), "feature\n").unwrap();
        git(&["add", "."], Some(worktree.path()));
        git(&["commit", "-m", "feature"], Some(worktree.path()));
        git(&["push", &bare, "feature"], Some(worktree.path()));
        rg_db::ops::repo_ops::set_default_branch(&db, repo.id, "main")
            .await
            .unwrap();
    }

    let response = http
        .post(format!("{base}/api/v1/users/bots"))
        .bearer_auth(&alice)
        .json(&serde_json::json!({ "username": "alice-agent", "display_name": "Alice's agent" }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201, "{}", response.text().await.unwrap());
    for name in ["app", "other"] {
        let response = http
            .post(format!("{base}/api/v1/repos/alice/{name}/collaborators"))
            .bearer_auth(&alice)
            .json(&serde_json::json!({ "username": "alice-agent", "permission": "write" }))
            .send()
            .await
            .unwrap();
        assert!(
            response.status().is_success(),
            "add the bot to {name}: {} {}",
            response.status(),
            response.text().await.unwrap()
        );
    }

    Fixture {
        base,
        db,
        root,
        alice,
        alice_id,
        http,
        app,
        _dir: dir,
    }
}

impl Fixture {
    /// Mint a token for the bot; returns the raw token.
    async fn bot_token(&self, body: serde_json::Value) -> String {
        let response = self
            .http
            .post(format!(
                "{}/api/v1/users/bots/alice-agent/tokens",
                self.base
            ))
            .bearer_auth(&self.alice)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 201, "{}", response.text().await.unwrap());
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["scopes"], "repo", "a bot's token carries `repo` only");
        body["token"].as_str().unwrap().to_string()
    }

    async fn get(&self, token: &str, path: &str) -> reqwest::StatusCode {
        self.http
            .get(format!("{}/api/v1{path}", self.base))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .status()
    }

    /// One JSON-RPC message to the MCP endpoint: the HTTP status and the body.
    async fn mcp(
        &self,
        token: &str,
        method: &str,
        params: serde_json::Value,
    ) -> (reqwest::StatusCode, serde_json::Value) {
        let response = self
            .http
            .post(format!("{}/api/v1/mcp", self.base))
            .bearer_auth(token)
            .json(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": method,
                "params": params,
            }))
            .send()
            .await
            .unwrap();
        let status = response.status();
        (status, response.json().await.unwrap_or_default())
    }

    /// `tools/call`: whether the tool failed, and the text it answered.
    async fn tool(&self, token: &str, name: &str, arguments: serde_json::Value) -> (bool, String) {
        let (status, body) = self
            .mcp(
                token,
                "tools/call",
                serde_json::json!({ "name": name, "arguments": arguments }),
            )
            .await;
        assert_eq!(status, 200, "{name}: {body}");
        (
            body["result"]["isError"].as_bool().unwrap(),
            body["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .to_string(),
        )
    }

    async fn audit(&self, action: &str) -> Vec<rg_db::entities::audit_log::Model> {
        rg_db::entities::audit_log::Entity::find()
            .filter(rg_db::entities::audit_log::Column::Action.eq(action))
            .order_by_asc(rg_db::entities::audit_log::Column::Id)
            .all(&self.db)
            .await
            .unwrap()
    }

    async fn denials(&self, reason: &str) -> Vec<serde_json::Value> {
        self.audit("agent.scope_denied")
            .await
            .into_iter()
            .filter_map(|row| row.details)
            .map(|details| serde_json::from_str::<serde_json::Value>(&details).unwrap())
            .filter(|details| details["reason"] == reason)
            .collect()
    }
}

/// The card's acceptance: an agent under a bot account opens an issue and a
/// pull request through MCP over HTTP, and an attempt outside its scope is a
/// `403` that the audit log records.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agent_opens_an_issue_and_a_pr_through_mcp_and_is_refused_outside_its_scope() {
    let f = fixture(StateOverrides::default()).await;
    let token = f
        .bot_token(serde_json::json!({ "name": "agent", "repositories": ["alice/app"] }))
        .await;

    let (_, init) = f
        .mcp(
            &token,
            "initialize",
            serde_json::json!({ "protocolVersion": "2025-03-26" }),
        )
        .await;
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");

    let (failed, issue) = f
        .tool(
            &token,
            "create_issue",
            serde_json::json!({ "owner": "alice", "repo": "app", "title": "Found by the agent" }),
        )
        .await;
    assert!(!failed, "create_issue failed: {issue}");
    let issue: serde_json::Value = serde_json::from_str(&issue).unwrap();
    let number = issue["number"].as_i64().unwrap();
    let issue: serde_json::Value = f
        .http
        .get(format!("{}/api/v1/repos/alice/app/issues/{number}", f.base))
        .bearer_auth(&f.alice)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        issue["author"], "alice-agent",
        "the issue is the bot's, not its owner's"
    );
    assert_eq!(
        issue["author_bot_owner"], "alice",
        "and it says on whose behalf the bot acts"
    );

    let (failed, pr) = f
        .tool(
            &token,
            "create_pr",
            serde_json::json!({
                "owner": "alice", "repo": "app",
                "title": "Agent change", "head": "feature", "base": "main",
            }),
        )
        .await;
    assert!(!failed, "create_pr failed: {pr}");

    // Outside its scope: the bot *account* may write to alice/other, the
    // token may not.
    let (failed, refused) = f
        .tool(
            &token,
            "create_issue",
            serde_json::json!({ "owner": "alice", "repo": "other", "title": "Out of scope" }),
        )
        .await;
    assert!(failed, "an out-of-scope tool call succeeded: {refused}");
    assert!(refused.contains("404"), "{refused}");
    assert_eq!(f.get(&token, "/repos/alice/other").await, 404);
    assert_eq!(f.get(&token, "/repos/alice/app").await, 200);
    // A route that is not about one repository answers from everything the
    // account can see — which is what the confinement cuts.
    assert_eq!(f.get(&token, "/repos/alice").await, 403);

    let denied = f.denials("repository_not_allowed").await;
    assert!(
        denied.len() >= 2,
        "both refusals are journalled: {denied:?}"
    );
    assert!(denied
        .iter()
        .all(|details| details["repository"] == "alice/other"));
    let via_mcp = denied
        .iter()
        .find(|details| details["credential"]["mcp_tool"] == "create_issue")
        .expect("the refusal behind the tool call names the tool");
    assert!(via_mcp["token_id"].is_i64());

    let calls = f.audit("agent.mcp_tool_call").await;
    let tools: Vec<String> = calls
        .iter()
        .map(|row| {
            let details: serde_json::Value =
                serde_json::from_str(row.details.as_deref().unwrap()).unwrap();
            assert_eq!(row.username.as_deref(), Some("alice-agent"));
            format!("{}:{}", details["tool"], details["is_error"])
        })
        .collect();
    assert_eq!(
        tools,
        vec![
            "\"create_issue\":false",
            "\"create_pr\":false",
            "\"create_issue\":true"
        ]
    );
}

/// A bot has no password, no session and no way to manage credentials of its
/// own: the account-management API is out of its token's scope.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_bot_cannot_log_in_or_mint_credentials_for_itself() {
    let f = fixture(StateOverrides::default()).await;
    let token = f.bot_token(serde_json::json!({ "name": "agent" })).await;

    for password in ["", "x", "Qz7$wRtm"] {
        let response = f
            .http
            .post(format!("{}/api/v1/users/login", f.base))
            .json(&serde_json::json!({ "login": "alice-agent", "password": password }))
            .send()
            .await
            .unwrap();
        assert!(
            response.status().is_client_error(),
            "a bot logged in with {password:?}: {}",
            response.status()
        );
    }

    let response = f
        .http
        .post(format!("{}/api/v1/users/tokens", f.base))
        .bearer_auth(&token)
        .json(&serde_json::json!({ "name": "escalate", "scopes": "repo,user,admin" }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 403);
    assert_eq!(f.get(&token, "/users/bots").await, 403);
    assert!(!f.denials("scope").await.is_empty());

    // Another person cannot see, mint for, or delete alice's bot.
    let (mallory, _) = register_full(&f.base, "mallory", "mallory@example.test").await;
    let response = f
        .http
        .post(format!("{}/api/v1/users/bots/alice-agent/tokens", f.base))
        .bearer_auth(&mallory)
        .json(&serde_json::json!({ "name": "stolen" }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 404);
    let response = f
        .http
        .delete(format!("{}/api/v1/users/bots/alice-agent", f.base))
        .bearer_auth(&mallory)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 404);
}

/// A token confined to MCP tools works only through the MCP endpoint, sees
/// only its tools, and is refused the others with a `403` the audit log keeps.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tool_confined_token_works_only_through_mcp_and_only_for_its_tools() {
    let f = fixture(StateOverrides::default()).await;
    let token = f
        .bot_token(
            serde_json::json!({ "name": "reader", "mcp_tools": ["get_issue", "create_issue"] }),
        )
        .await;

    assert_eq!(f.get(&token, "/repos/alice/app").await, 403);
    assert!(!f.denials("mcp_only").await.is_empty());

    let git = f
        .http
        .get(format!(
            "{}/git/alice/app/info/refs?service=git-upload-pack",
            f.base
        ))
        .basic_auth("alice-agent", Some(&token))
        .send()
        .await
        .unwrap();
    assert_eq!(git.status(), 403, "git is not an MCP tool");

    let (status, listed) = f.mcp(&token, "tools/list", serde_json::json!({})).await;
    assert_eq!(status, 200);
    let mut names: Vec<&str> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    assert_eq!(names, vec!["create_issue", "get_issue"]);
    // card_fffb0abdbf40: the annotations `docs/mcp.md` calls part of the
    // contract reach a client of `POST /api/v1/mcp`, not only the stdio server.
    let annotations = |name: &str| {
        listed["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == name)
            .map(|tool| tool["annotations"].clone())
            .unwrap_or_default()
    };
    assert_eq!(
        annotations("get_issue"),
        serde_json::json!({
            "readOnlyHint": true,
            "destructiveHint": false,
            "idempotentHint": true,
            "openWorldHint": false,
        }),
        "{listed}"
    );
    assert_eq!(
        annotations("create_issue")["readOnlyHint"],
        false,
        "{listed}"
    );
    assert_eq!(
        annotations("create_issue")["destructiveHint"],
        false,
        "{listed}"
    );

    let (status, refused) = f
        .mcp(
            &token,
            "tools/call",
            serde_json::json!({
                "name": "create_pr",
                "arguments": { "owner": "alice", "repo": "app", "title": "t", "head": "feature", "base": "main" },
            }),
        )
        .await;
    assert_eq!(status, 403, "{refused}");
    assert_eq!(refused["error"]["code"], -32003);
    assert!(f
        .denials("mcp_tool")
        .await
        .iter()
        .any(|details| details["tool"] == "create_pr"));

    let (failed, created) = f
        .tool(
            &token,
            "create_issue",
            serde_json::json!({ "owner": "alice", "repo": "app", "title": "Through a tool" }),
        )
        .await;
    assert!(!failed, "{created}");
}

/// A status a protection rule waits for opens a protected branch, so a token
/// kept off those branches may not report one. Any other status it may.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_token_kept_off_protected_branches_cannot_report_a_required_check() {
    let f = fixture(StateOverrides::default()).await;
    let (status, answer) = f
        .post(
            &f.alice,
            "/repos/alice/app/branches/protection",
            serde_json::json!({
                "branch_name": "main", "require_pr": true,
                "require_status_check": true, "required_status_checks": ["ci/build"],
            }),
        )
        .await;
    assert!(status.is_success(), "{status} {answer}");
    let kept_off = f.bot_token(serde_json::json!({ "name": "kept-off" })).await;
    let trusted = f
        .bot_token(serde_json::json!({ "name": "trusted", "deny_protected_merge": false }))
        .await;
    let head = crate::common::latest_commit(&f.base, &f.alice, "alice/app").await;

    let direct = format!("/repos/alice/app/statuses/{head}");
    let webhook = "/repos/alice/app/webhooks/external/ci".to_string();
    let report = |context: &str, state: &str| serde_json::json!({ "context": context, "state": state, "sha": head });
    for path in [&direct, &webhook] {
        for state in ["success", "failure"] {
            let (status, answer) = f.post(&kept_off, path, report("ci/build", state)).await;
            assert_eq!(status, 403, "{path} {state}: {answer}");
        }
        let (status, answer) = f.post(&kept_off, path, report("ci/lint", "success")).await;
        assert!(status.is_success(), "{path}: {status} {answer}");
        let (status, answer) = f.post(&trusted, path, report("ci/build", "success")).await;
        assert!(status.is_success(), "{path}: {status} {answer}");
    }
    let denied = f.denials("required_status_check").await;
    assert_eq!(denied.len(), 4, "{denied:?}");
    assert_eq!(denied[0]["context"], "ci/build", "{denied:?}");
}

/// MySQL compares names in a collation that takes no notice of an invisible
/// character, of how an accent is composed, or (MariaDB) of a space at the end.
/// There a report on such a double of a required check took the one row the check
/// has on the commit, and the CI that runs it was refused from then on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_double_of_a_required_check_is_not_a_name_of_a_check() {
    let f = fixture(StateOverrides::default()).await;
    let protection = "/repos/alice/app/branches/protection";
    let rule = |branch: &str, checks: &[&str]| {
        serde_json::json!({
            "branch_name": branch, "require_pr": true,
            "require_status_check": true, "required_status_checks": checks,
        })
    };
    let required = ["ci/build", "ci/caf\u{e9}", "\u{2699}\u{fe0f} Build"];
    let (status, answer) = f.post(&f.alice, protection, rule("main", &required)).await;
    assert!(status.is_success(), "{status} {answer}");
    let kept_off = f.bot_token(serde_json::json!({ "name": "kept-off" })).await;
    let trusted = f
        .bot_token(serde_json::json!({ "name": "trusted", "deny_protected_merge": false }))
        .await;
    let head = crate::common::latest_commit(&f.base, &f.alice, "alice/app").await;
    let direct = format!("/repos/alice/app/statuses/{head}");
    let webhook = "/repos/alice/app/webhooks/external/ci".to_string();
    let report =
        |context: &str| serde_json::json!({ "context": context, "state": "success", "sha": head });

    for double in [
        "ci/build\u{200b}",
        "ci/\u{ad}build",
        "ci/build\u{1}",
        "ci/build\u{fe0f}",
        "ci/build ",
        "ci/cafe\u{301}",
    ] {
        for path in [&direct, &webhook] {
            for token in [&kept_off, &trusted] {
                let (status, answer) = f.post(token, path, report(double)).await;
                assert_eq!(status, 400, "{path} {double:?}: {answer}");
            }
        }
        let (status, answer) = f.post(&f.alice, protection, rule("other", &[double])).await;
        assert_eq!(status, 400, "a rule on {double:?}: {answer}");
    }
    // An emoji is written with such characters, and names a job all the same.
    // Without them it is still that check.
    for path in [&direct, &webhook] {
        for context in ["\u{2699}\u{fe0f} Build", "\u{2699} Build"] {
            let (status, answer) = f.post(&kept_off, path, report(context)).await;
            assert_eq!(status, 403, "{path} {context:?}: {answer}");
        }
        for context in required {
            let (status, answer) = f.post(&trusted, path, report(context)).await;
            assert!(status.is_success(), "{path} {context:?}: {status} {answer}");
        }
    }
}

/// A commit id in upper case names the same commit, when a report is read as
/// when it is written.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_reports_on_a_commit_are_found_by_its_id_in_any_case() {
    let f = fixture(StateOverrides::default()).await;
    let head = crate::common::latest_commit(&f.base, &f.alice, "alice/app")
        .await
        .to_uppercase();
    let (status, answer) = f
        .post(
            &f.alice,
            &format!("/repos/alice/app/statuses/{head}"),
            serde_json::json!({ "context": "ci/build", "state": "success" }),
        )
        .await;
    assert_eq!(status, 201, "{answer}");
    let read = |what: &'static str| {
        let url = format!("{}/api/v1/repos/alice/app/commits/{head}/{what}", f.base);
        let request = f.http.get(url).bearer_auth(&f.alice);
        async move {
            let answer = request.send().await.unwrap();
            answer.json::<serde_json::Value>().await.unwrap()
        }
    };
    let statuses = read("statuses").await;
    assert_eq!(statuses[0]["context"], "ci/build", "{statuses}");
    let combined = read("status").await;
    assert_eq!(combined["state"], "success", "{combined}");
}

/// A token kept off protected branches cannot merge into one, schedule a merge
/// into one, or commit to one through the contents API — while a token of the
/// same bot without that narrowing can, which is what proves each refusal is
/// the token's and not the branch rule's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_token_kept_off_protected_branches_cannot_write_there() {
    let f = fixture(StateOverrides::default()).await;
    // Protected, but open to direct pushes by writers: the rule itself refuses
    // nothing the bot account may do, so only the token can.
    let response = f
        .http
        .post(format!(
            "{}/api/v1/repos/alice/app/branches/protection",
            f.base
        ))
        .bearer_auth(&f.alice)
        .json(&serde_json::json!({
            "branch_name": "main", "require_pr": false, "allow_force_push": true,
        }))
        .send()
        .await
        .unwrap();
    assert!(
        response.status().is_success(),
        "{}",
        response.text().await.unwrap()
    );

    let kept_off = f.bot_token(serde_json::json!({ "name": "kept-off" })).await;
    let trusted = f
        .bot_token(serde_json::json!({ "name": "trusted", "deny_protected_merge": false }))
        .await;

    let response = f
        .http
        .post(format!("{}/api/v1/repos/alice/app/pulls", f.base))
        .bearer_auth(&kept_off)
        .json(&serde_json::json!({ "title": "change", "head": "feature", "base": "main" }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201, "{}", response.text().await.unwrap());
    let created: serde_json::Value = response.json().await.unwrap();
    assert_eq!(created["author"], "alice-agent");
    assert_eq!(created["author_bot_owner"], "alice");
    let number = created["number"].as_i64().unwrap();

    let commit = |token: &str, branch: &str, path: &str| {
        f.http
            .post(format!("{}/api/v1/repos/alice/app/contents/{path}", f.base))
            .bearer_auth(token.to_string())
            .json(&serde_json::json!({
                "branch": branch, "content": "agent\n", "message": "agent commit",
            }))
            .send()
    };
    assert_eq!(
        commit(&kept_off, "main", "kept-off.txt")
            .await
            .unwrap()
            .status(),
        403
    );

    // Both ways of scheduling a merge for later are refused up front: nothing
    // will ask the token again when the merge finally happens.
    for schedule in ["auto-merge", "merge-queue"] {
        let response = f
            .http
            .put(format!(
                "{}/api/v1/repos/alice/app/pulls/{number}/{schedule}",
                f.base
            ))
            .bearer_auth(&kept_off)
            .json(&serde_json::json!({ "strategy": "merge" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 403, "{schedule}");
    }

    let head = crate::common::head_of(
        &format!("{}/api/v1/repos/alice/app/pulls/{number}", f.base),
        &f.alice,
    )
    .await;
    let merge = |token: &str| {
        f.http
            .post(format!(
                "{}/api/v1/repos/alice/app/pulls/{number}/merge",
                f.base
            ))
            .bearer_auth(token.to_string())
            .json(&serde_json::json!({ "strategy": "merge", "head_sha": head }))
            .send()
    };
    assert_eq!(merge(&kept_off).await.unwrap().status(), 403);
    let denied = f.denials("protected_branch").await;
    assert_eq!(
        denied.len(),
        4,
        "commit, auto-merge, merge queue and merge are each journalled: {denied:?}"
    );

    // The same writes through an unnarrowed token of the same bot.
    let merged = merge(&trusted).await.unwrap();
    assert!(
        merged.status().is_success(),
        "{} {}",
        merged.status(),
        merged.text().await.unwrap()
    );
    let committed = commit(&trusted, "main", "trusted.txt").await.unwrap();
    assert!(
        committed.status().is_success(),
        "{} {}",
        committed.status(),
        committed.text().await.unwrap()
    );
    // And an unprotected branch stays open to the narrowed one.
    let committed = commit(&kept_off, "feature", "kept-off.txt").await.unwrap();
    assert!(
        committed.status().is_success(),
        "{} {}",
        committed.status(),
        committed.text().await.unwrap()
    );

    // `git push` is the same write by another door.
    let host = f.base.trim_start_matches("http://");
    let remote = |token: &str| format!("http://alice-agent:{token}@{host}/alice/app.git");
    let worktree = tempfile::tempdir().unwrap();
    let checkout = worktree.path().join("app");
    git(
        &["clone", &remote(&trusted), checkout.to_str().unwrap()],
        None,
    );
    git(&["config", "user.name", "Agent"], Some(&checkout));
    git(
        &["config", "user.email", "agent@example.test"],
        Some(&checkout),
    );
    std::fs::write(checkout.join("pushed.txt"), "pushed\n").unwrap();
    git(&["add", "."], Some(&checkout));
    git(&["commit", "-m", "pushed by the agent"], Some(&checkout));
    let (pushed, stderr) = git_outcome(&["push", &remote(&kept_off), "HEAD:main"], Some(&checkout));
    assert!(
        !pushed,
        "a token kept off protected branches pushed to main"
    );
    assert!(
        stderr.contains("this token may not write to protected branch 'main'"),
        "{stderr}"
    );
    // And journalled like the other four (card_270b42fd0297): exactly one row
    // for the one refused ref, naming the branch and the token. The REST rows
    // carry the token in the request's credential stamp; it is the same token.
    let denied = f.denials("protected_branch").await;
    assert_eq!(
        denied.len(),
        5,
        "the refused push is journalled: {denied:?}"
    );
    let pushed_denial = &denied[4];
    assert_eq!(pushed_denial["transport"], "git", "{pushed_denial}");
    assert_eq!(pushed_denial["branch"], "main", "{pushed_denial}");
    let kept_off_id = &denied[0]["credential"]["token_id"];
    assert!(kept_off_id.is_i64(), "{:?}", denied[0]);
    assert_eq!(&pushed_denial["token_id"], kept_off_id, "{pushed_denial}");

    let (pushed, stderr) = git_outcome(&["push", &remote(&trusted), "HEAD:main"], Some(&checkout));
    assert!(pushed, "the unnarrowed token's push: {stderr}");
    assert_eq!(
        f.denials("protected_branch").await.len(),
        5,
        "an accepted push wrote a denial"
    );
}

/// The README's "One person and their agent" recipe, call for call
/// (card_a68e722c5ed4): with no second person to approve, an approval count
/// leaves the bot's pull request unmergeable for its owner too, and the recipe
/// — `require_pr` with the owner on the push list, the bot's token kept off
/// protected branches — lets the owner merge while the bot cannot land
/// anything on `main`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lone_owner_merges_the_bots_pull_request_and_the_bot_cannot() {
    let f = fixture(StateOverrides::default()).await;
    let protect = |body: serde_json::Value| {
        f.http
            .post(format!(
                "{}/api/v1/repos/alice/app/branches/protection",
                f.base
            ))
            .bearer_auth(&f.alice)
            .json(&body)
            .send()
    };
    let response = protect(serde_json::json!({
        "branch_name": "main", "require_pr": true, "allowed_push_users": ["alice"],
        "require_approval": true, "required_approvals": 1,
    }))
    .await
    .unwrap();
    assert!(
        response.status().is_success(),
        "{}",
        response.text().await.unwrap()
    );
    let rule: serde_json::Value = response.json().await.unwrap();
    let rule_id = rule["id"].as_i64().expect("rule id");

    let agent = f
        .bot_token(serde_json::json!({
            "name": "agent", "repositories": ["alice/app"], "deny_protected_merge": true,
        }))
        .await;
    let response = f
        .http
        .post(format!("{}/api/v1/repos/alice/app/pulls", f.base))
        .bearer_auth(&agent)
        .json(&serde_json::json!({ "title": "change", "head": "feature", "base": "main" }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201, "{}", response.text().await.unwrap());
    let number = response.json::<serde_json::Value>().await.unwrap()["number"]
        .as_i64()
        .unwrap();
    let head = crate::common::head_of(
        &format!("{}/api/v1/repos/alice/app/pulls/{number}", f.base),
        &f.alice,
    )
    .await;
    let merge = |token: &str| {
        f.http
            .post(format!(
                "{}/api/v1/repos/alice/app/pulls/{number}/merge",
                f.base
            ))
            .bearer_auth(token.to_string())
            .json(&serde_json::json!({ "strategy": "merge", "head_sha": head }))
            .send()
    };

    // The team setting: the owner's approval of their bot's pull request is
    // recorded, does not count, and the refusal says so.
    let response = f
        .http
        .post(format!(
            "{}/api/v1/repos/alice/app/pulls/{number}/reviews",
            f.base
        ))
        .bearer_auth(&f.alice)
        .json(&serde_json::json!({ "action": "approve", "commit_id": head }))
        .send()
        .await
        .unwrap();
    assert!(
        response.status().is_success(),
        "{}",
        response.text().await.unwrap()
    );
    let refused = merge(&f.alice).await.unwrap();
    assert_eq!(refused.status(), 403);
    let text = refused.text().await.unwrap();
    assert!(text.contains("do not count"), "{text}");

    // The recipe: no approval count.
    let response = f
        .http
        .patch(format!(
            "{}/api/v1/repos/alice/app/branches/protection/{rule_id}",
            f.base
        ))
        .bearer_auth(&f.alice)
        .json(&serde_json::json!({ "require_approval": false }))
        .send()
        .await
        .unwrap();
    assert!(
        response.status().is_success(),
        "{}",
        response.text().await.unwrap()
    );

    // The bot can land nothing on main: not the merge, not a push.
    assert_eq!(merge(&agent).await.unwrap().status(), 403);
    let host = f.base.trim_start_matches("http://");
    let remote = format!("http://alice-agent:{agent}@{host}/alice/app.git");
    let worktree = tempfile::tempdir().unwrap();
    let checkout = worktree.path().join("app");
    git(&["clone", &remote, checkout.to_str().unwrap()], None);
    git(&["config", "user.name", "Agent"], Some(&checkout));
    git(
        &["config", "user.email", "agent@example.test"],
        Some(&checkout),
    );
    std::fs::write(checkout.join("pushed.txt"), "pushed\n").unwrap();
    git(&["add", "."], Some(&checkout));
    git(&["commit", "-m", "pushed by the agent"], Some(&checkout));
    let (pushed, stderr) = git_outcome(&["push", &remote, "HEAD:main"], Some(&checkout));
    assert!(!pushed, "the bot pushed to main: {stderr}");

    // The owner merges.
    let merged = merge(&f.alice).await.unwrap();
    assert!(
        merged.status().is_success(),
        "{} {}",
        merged.status(),
        merged.text().await.unwrap()
    );
}

/// A token confined to repositories reaches only those over git, too — and a
/// person's own token can carry the same confinement.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn repository_confinement_holds_over_git_and_for_a_persons_own_token() {
    let f = fixture(StateOverrides::default()).await;
    let token = f
        .bot_token(serde_json::json!({ "name": "agent", "repositories": ["alice/app"] }))
        .await;
    let info_refs = |repo: &str| {
        f.http
            .get(format!(
                "{}/git/alice/{repo}/info/refs?service=git-upload-pack",
                f.base
            ))
            .basic_auth("alice-agent", Some(token.clone()))
            .send()
    };
    assert_eq!(info_refs("app").await.unwrap().status(), 200);
    assert_eq!(info_refs("other").await.unwrap().status(), 404);

    // LFS is declared by its credential mechanism, not by a repository level,
    // and is still about the repository its path names.
    let lfs_batch = |repo: &str| {
        f.http
            .post(format!(
                "{}/api/v1/repos/alice/{repo}/lfs/objects/batch",
                f.base
            ))
            .basic_auth("alice-agent", Some(token.clone()))
            .header("Content-Type", "application/vnd.git-lfs+json")
            .header("Accept", "application/vnd.git-lfs+json")
            .json(&serde_json::json!({
                "operation": "download",
                "objects": [{ "oid": "0".repeat(64), "size": 1 }],
            }))
            .send()
    };
    let allowed = lfs_batch("app").await.unwrap();
    assert_eq!(allowed.status(), 200, "{}", allowed.text().await.unwrap());
    assert_eq!(lfs_batch("other").await.unwrap().status(), 404);

    // The registry's own token names repositories by scope string, not by this
    // allow-list, so a confined token is refused `docker login` outright — while
    // an unconfined token of the same bot gets one.
    let registry_login = |token: String| {
        f.http
            .get(format!(
                "{}/v2/auth/token?service=plombir-git-registry&scope=repository:alice/app:pull",
                f.base
            ))
            .basic_auth("alice-agent", Some(token))
            .send()
    };
    assert_eq!(registry_login(token.clone()).await.unwrap().status(), 401);
    assert!(f
        .denials("registry")
        .await
        .iter()
        .any(|details| details["transport"] == "oci"));
    let unconfined = f.bot_token(serde_json::json!({ "name": "registry" })).await;
    assert_eq!(registry_login(unconfined).await.unwrap().status(), 200);

    let response = f
        .http
        .post(format!("{}/api/v1/users/tokens", f.base))
        .bearer_auth(&f.alice)
        .json(&serde_json::json!({
            "name": "laptop-agent", "scopes": "repo,user", "repositories": ["alice/app"],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201);
    let own: serde_json::Value = response.json().await.unwrap();
    assert_eq!(own["repositories"], serde_json::json!(["alice/app"]));
    assert_eq!(own["deny_protected_merge"], false);
    let own = own["token"].as_str().unwrap();
    assert_eq!(f.get(own, "/repos/alice/app").await, 200);
    assert_eq!(f.get(own, "/repos/alice/other").await, 404);
    assert_eq!(
        f.get(own, "/users/me").await,
        403,
        "a confined token is kept off account-wide routes even with the `user` scope"
    );

    // A repository the person cannot see is refused exactly like one that
    // does not exist.
    let (mallory, _) = register_full(&f.base, "mallory", "mallory@example.test").await;
    for name in ["alice/app", "alice/nope"] {
        let response = f
            .http
            .post(format!("{}/api/v1/users/tokens", f.base))
            .bearer_auth(&mallory)
            .json(&serde_json::json!({ "name": "probe", "repositories": [name] }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400);
        assert_eq!(
            response.json::<serde_json::Value>().await.unwrap()["error"]["message"],
            format!("repository '{name}' does not exist or is not visible to you")
        );
    }
}

/// The bot answers to its owner: disabling the owner stops the agent, and the
/// owner cannot be deleted from under a bot.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_bot_stops_with_its_owner_and_holds_the_owner_back_from_deletion() {
    let f = fixture(StateOverrides::default()).await;
    let token = f.bot_token(serde_json::json!({ "name": "agent" })).await;
    assert_eq!(f.get(&token, "/repos/alice/app").await, 200);

    let delete = f
        .http
        .delete(format!("{}/api/v1/admin/users/{}", f.base, f.alice_id))
        .bearer_auth(&f.root)
        .send()
        .await
        .unwrap();
    assert_eq!(delete.status(), 409);
    assert!(delete.text().await.unwrap().contains("alice-agent"));

    rg_db::ops::user_ops::update_by_id(&f.db, f.alice_id, None, None, None, Some(false))
        .await
        .unwrap();
    // The bot's token is dead with its owner, and says so rather than read as
    // an anonymous request (card_a4af86811bd9).
    assert_eq!(f.get(&token, "/repos/alice/app").await, 401);
}

/// What a bot was handed before its owner was disabled stops with the owner
/// too: an upload address signed for hours, a registry token good for minutes
/// (card_9a450a31eb2d).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_a_bot_was_handed_stops_with_its_owner() {
    use sha2::{Digest as _, Sha256};

    let f = fixture(StateOverrides::default()).await;
    let token = f.bot_token(serde_json::json!({ "name": "agent" })).await;

    let signed_upload = |payload: &'static [u8]| {
        f.http
            .post(format!(
                "{}/api/v1/repos/alice/app/lfs/objects/batch",
                f.base
            ))
            .bearer_auth(&token)
            .json(&serde_json::json!({
                "operation": "upload",
                "objects": [{ "oid": hex::encode(Sha256::digest(payload)), "size": payload.len() }],
                "transfers": ["basic"],
            }))
            .send()
    };
    let mut addresses = Vec::new();
    for payload in [b"before".as_slice(), b"after".as_slice()] {
        let batch = signed_upload(payload).await.unwrap();
        assert_eq!(batch.status(), 200);
        let batch: serde_json::Value = batch.json().await.unwrap();
        let address = batch["objects"][0]["actions"]["upload"]["href"]
            .as_str()
            .expect("an address to upload to")
            .to_string();
        addresses.push((address, payload));
    }
    let upload = |(address, payload): (String, &'static [u8])| {
        f.http.put(address).body(payload.to_vec()).send()
    };

    let login: serde_json::Value = f
        .http
        .get(format!(
            "{}/v2/auth/token?service=plombir-git-registry&scope=repository:alice/app:pull",
            f.base
        ))
        .basic_auth("alice-agent", Some(&token))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let registry_token = login["token"].as_str().expect("a registry token");
    let tags = || {
        f.http
            .get(format!("{}/v2/alice/app/tags/list", f.base))
            .bearer_auth(registry_token)
            .send()
    };

    let after = addresses.pop().unwrap();
    let before = addresses.pop().unwrap();
    assert_eq!(upload(before).await.unwrap().status(), 200);
    assert_ne!(
        tags().await.unwrap().status(),
        401,
        "the registry admits the bot while its owner stands"
    );

    rg_db::ops::user_ops::update_by_id(&f.db, f.alice_id, None, None, None, Some(false))
        .await
        .unwrap();

    assert_eq!(
        (
            upload(after).await.unwrap().status().as_u16(),
            tags().await.unwrap().status().as_u16(),
        ),
        (401, 401),
        "(signed upload, registry token) of a bot whose owner is disabled"
    );
}

/// The budget of a bot is one for the account, so git and the registry spend it
/// as the REST API does, once for each request (card_9a450a31eb2d).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_bot_spends_its_one_budget_over_git_and_the_registry_too() {
    let f = fixture(StateOverrides {
        agent_rate_limiter: Some(rg_http::rate_limit::RateLimiter::new(4, 60)),
        ..Default::default()
    })
    .await;
    let token = f.bot_token(serde_json::json!({ "name": "agent" })).await;
    let info_refs = |repo: &str| {
        f.http
            .get(format!(
                "{}/git/alice/{repo}/info/refs?service=git-upload-pack",
                f.base
            ))
            .basic_auth("alice-agent", Some(&token))
            .send()
    };
    let registry_login = || {
        f.http
            .get(format!(
                "{}/v2/auth/token?service=plombir-git-registry&scope=repository:alice/app:pull",
                f.base
            ))
            .basic_auth("alice-agent", Some(&token))
            .send()
    };

    assert_eq!(info_refs("app").await.unwrap().status(), 200);
    // A name that is not there is looked up a second time, as one that moved.
    // It is still one request.
    assert_eq!(info_refs("missing").await.unwrap().status(), 404);
    assert_eq!(registry_login().await.unwrap().status(), 200);
    assert_eq!(f.get(&token, "/repos/alice/app").await, 200);

    let git = info_refs("app").await.unwrap();
    let registry = registry_login().await.unwrap();
    assert_eq!(
        (
            git.status().as_u16(),
            registry.status().as_u16(),
            f.get(&token, "/repos/alice/app").await.as_u16(),
        ),
        (429, 429, 429),
        "(git, registry, REST) once the budget is spent"
    );
    for refused in [git, registry] {
        let wait: u64 = refused.headers()["retry-after"]
            .to_str()
            .unwrap()
            .parse()
            .expect("the refusal says when to come back");
        assert!((1..=60).contains(&wait), "{wait}");
    }

    // A person's requests are nobody's agent budget.
    let person = f
        .http
        .get(format!(
            "{}/git/alice/app/info/refs?service=git-upload-pack",
            f.base
        ))
        .bearer_auth(&f.alice)
        .send()
        .await
        .unwrap();
    assert_eq!(person.status(), 200);
}

/// Every token of one bot spends one budget; people are not counted against it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_token_of_a_bot_spends_one_budget() {
    let f = fixture(StateOverrides {
        agent_rate_limiter: Some(rg_http::rate_limit::RateLimiter::new(3, 60)),
        ..Default::default()
    })
    .await;
    let first = f.bot_token(serde_json::json!({ "name": "one" })).await;
    let second = f.bot_token(serde_json::json!({ "name": "two" })).await;

    assert_eq!(f.get(&first, "/repos/alice/app").await, 200);
    assert_eq!(f.get(&second, "/repos/alice/app").await, 200);
    // One tool call is one request, however many API calls the tool makes.
    let (failed, _) = f
        .tool(
            &first,
            "list_pipelines",
            serde_json::json!({ "owner": "alice", "repo": "app" }),
        )
        .await;
    assert!(!failed);
    let refused = f
        .http
        .get(format!("{}/api/v1/repos/alice/app", f.base))
        .bearer_auth(&second)
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), 429);
    let wait: u64 = refused.headers()["retry-after"]
        .to_str()
        .unwrap()
        .parse()
        .expect("the refusal says when to come back");
    assert!((1..=60).contains(&wait), "{wait}");
    assert_eq!(f.get(&f.alice, "/repos/alice/app").await, 200);
}

impl Fixture {
    /// `POST` as `token` and return the status with the JSON body.
    async fn post(
        &self,
        token: &str,
        path: &str,
        body: serde_json::Value,
    ) -> (reqwest::StatusCode, serde_json::Value) {
        let response = self
            .http
            .post(format!("{}/api/v1{path}", self.base))
            .bearer_auth(token)
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = response.status();
        (status, response.json().await.unwrap_or_default())
    }

    async fn get_json(&self, token: &str, path: &str) -> serde_json::Value {
        let response = self
            .http
            .get(format!("{}/api/v1{path}", self.base))
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "GET {path}");
        response.json().await.unwrap()
    }

    /// Wait until the pull request's head is `sha`. The row is moved by the
    /// detached post-push hook, so it lags the commit that answered.
    async fn await_pr_head(&self, number: i64, sha: &str) {
        let path = format!("/repos/alice/app/pulls/{number}");
        for _ in 0..300 {
            if self.get_json(&self.alice, &path).await["head_sha"] == sha {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("pull request #{number} never moved its head to {sha}");
    }

    /// Approve `alice/app#number` as `token`.
    async fn approve(&self, token: &str, number: i64) {
        let pull = format!("{}/api/v1/repos/alice/app/pulls/{number}", self.base);
        let head = crate::common::head_of(&pull, &self.alice).await;
        let (status, body) = self
            .post(
                token,
                &format!("/repos/alice/app/pulls/{number}/reviews"),
                serde_json::json!({ "action": "approve", "commit_id": head }),
            )
            .await;
        assert_eq!(status, 201, "{body}");
    }

    /// `tools/call` whose answer is JSON; panics with the text if it failed.
    async fn tool_json(
        &self,
        token: &str,
        name: &str,
        arguments: serde_json::Value,
    ) -> serde_json::Value {
        let (failed, text) = self.tool(token, name, arguments).await;
        assert!(!failed, "{name} failed: {text}");
        serde_json::from_str(&text).unwrap_or_else(|error| panic!("{name}: {error}: {text}"))
    }
}

/// The scenario the agent accounts exist for (card_25220b69c295): an agent
/// starts a branch, commits and opens a pull request through MCP; CODEOWNERS
/// puts a person on it; the agent reads that person's inline comment, fixes the
/// code, answers in the thread and reads CI — and the change reaches the
/// protected branch only once that person approves.
///
/// Three approvals are given on the way that must not open the gate, and each
/// is the only thing standing between its own rule and a green merge: the
/// owner's second bot (two agents of one person would otherwise approve each
/// other), the bot's owner (the bot acts for them, so that is the author
/// approving themselves), and a collaborator who may only read. Remove any one
/// of the three exclusions in `tally_approvals` and the merge attempted before
/// the code owner's approval goes through.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agents_pull_request_merges_only_after_a_code_owner_approves() {
    let f = fixture(StateOverrides::default()).await;
    let (bob, _) = register_full(&f.base, "bob", "bob@example.test").await;
    let (carol, _) = register_full(&f.base, "carol", "carol@example.test").await;
    for (username, permission) in [("bob", "write"), ("carol", "read")] {
        let (status, body) = f
            .post(
                &f.alice,
                "/repos/alice/app/collaborators",
                serde_json::json!({ "username": username, "permission": permission }),
            )
            .await;
        assert!(status.is_success(), "add {username}: {status} {body}");
    }
    // A second agent of the same owner, a writer like the first.
    let (status, body) = f
        .post(
            &f.alice,
            "/users/bots",
            serde_json::json!({ "username": "alice-reviewer" }),
        )
        .await;
    assert_eq!(status, 201, "{body}");
    let (status, body) = f
        .post(
            &f.alice,
            "/repos/alice/app/collaborators",
            serde_json::json!({ "username": "alice-reviewer", "permission": "write" }),
        )
        .await;
    assert!(status.is_success(), "{status} {body}");
    let (status, body) = f
        .post(
            &f.alice,
            "/users/bots/alice-reviewer/tokens",
            serde_json::json!({ "name": "review" }),
        )
        .await;
    assert_eq!(status, 201, "{body}");
    let reviewer_bot = body["token"].as_str().unwrap().to_string();

    let (status, body) = f
        .post(
            &f.alice,
            "/repos/alice/app/contents/.github/CODEOWNERS",
            serde_json::json!({ "branch": "main", "content": "* @bob\n", "message": "owners" }),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = f
        .post(
            &f.alice,
            "/repos/alice/app/branches/protection",
            serde_json::json!({
                "branch_name": "main", "require_pr": true,
                "require_approval": true, "required_approvals": 1,
            }),
        )
        .await;
    assert_eq!(status, 201, "{body}");

    let agent = f
        .bot_token(serde_json::json!({ "name": "agent", "repositories": ["alice/app"] }))
        .await;

    // ── The agent starts a branch with its first commit and opens a PR. ──
    let written = f
        .tool_json(
            &agent,
            "write_file",
            serde_json::json!({
                "owner": "alice", "repo": "app", "path": "src/agent.rs",
                "branch": "agent/answer", "from": "main", "message": "Add the answer",
                "content": "pub fn answer() -> i32 { 41 }\n",
            }),
        )
        .await;
    let first_commit = written["commit_sha"].as_str().unwrap().to_string();
    let file = f
        .tool_json(
            &agent,
            "read_file",
            serde_json::json!({
                "owner": "alice", "repo": "app", "path": "README.md", "ref": "agent/answer",
            }),
        )
        .await;
    assert_eq!(
        file["content"], "seed\n",
        "the new branch starts from the default branch, the rest of the tree intact"
    );
    let pr = f
        .tool_json(
            &agent,
            "create_pr",
            serde_json::json!({
                "owner": "alice", "repo": "app", "title": "Add the answer",
                "head": "agent/answer", "base": "main",
            }),
        )
        .await;
    let number = pr["number"].as_i64().unwrap();
    assert_eq!(pr["author"], "alice-agent");
    f.await_pr_head(number, &first_commit).await;

    let reviewers = f
        .get_json(
            &f.alice,
            &format!("/repos/alice/app/pulls/{number}/reviewers"),
        )
        .await;
    let reviewers: Vec<&str> = reviewers
        .as_array()
        .unwrap()
        .iter()
        .map(|reviewer| reviewer["username"].as_str().unwrap())
        .collect();
    assert_eq!(reviewers, ["bob"], "CODEOWNERS put the person on the PR");

    // ── The code owner comments inline; the agent reads it and fixes. ──
    let (status, comment) = f
        .post(
            &bob,
            &format!("/repos/alice/app/pulls/{number}/comments"),
            serde_json::json!({
                "path": "src/agent.rs", "line": 1, "side": "RIGHT",
                "body": "The answer is 42.",
            }),
        )
        .await;
    assert_eq!(status, 201, "{comment}");
    let comments = f
        .tool_json(
            &agent,
            "list_review_comments",
            serde_json::json!({ "owner": "alice", "repo": "app", "number": number }),
        )
        .await;
    let seen = comments
        .as_array()
        .unwrap()
        .iter()
        .find(|seen| seen["body"] == "The answer is 42.")
        .unwrap_or_else(|| panic!("the agent does not see the comment: {comments}"));
    assert_eq!(seen["id"], comment["id"]);

    let current = f
        .tool_json(
            &agent,
            "read_file",
            serde_json::json!({
                "owner": "alice", "repo": "app", "path": "src/agent.rs", "ref": "agent/answer",
            }),
        )
        .await;
    let fixed = f
        .tool_json(
            &agent,
            "write_file",
            serde_json::json!({
                "owner": "alice", "repo": "app", "path": "src/agent.rs",
                "branch": "agent/answer", "message": "Make it 42",
                "content": "pub fn answer() -> i32 { 42 }\n", "sha": current["sha"],
            }),
        )
        .await;
    let head = fixed["commit_sha"].as_str().unwrap().to_string();
    assert_ne!(head, first_commit);
    let reply = f
        .tool_json(
            &agent,
            "create_review_comment",
            serde_json::json!({
                "owner": "alice", "repo": "app", "number": number, "path": "src/agent.rs",
                "body": "Fixed.", "reply_to_id": comment["id"],
            }),
        )
        .await;
    assert_eq!(
        reply["reply_to_id"], comment["id"],
        "the answer is in the thread"
    );
    f.await_pr_head(number, &head).await;

    // ── CI reports on the new head, and the agent sees it. ──
    let (status, body) = f
        .post(
            &f.alice,
            &format!("/repos/alice/app/statuses/{head}"),
            serde_json::json!({ "state": "success", "context": "ci/build" }),
        )
        .await;
    assert!(status.is_success(), "{status} {body}");
    let ci = f
        .tool_json(
            &agent,
            "get_commit_status",
            serde_json::json!({ "owner": "alice", "repo": "app", "sha": head }),
        )
        .await;
    assert_eq!(ci["state"], "success", "{ci}");

    // ── Approvals that must not count. ──
    f.approve(&reviewer_bot, number).await;
    f.approve(&f.alice, number).await;
    f.approve(&carol, number).await;
    let merge_path = format!("/repos/alice/app/pulls/{number}/merge");
    let (status, refused) = f
        .post(
            &f.alice,
            &merge_path,
            serde_json::json!({ "strategy": "merge", "head_sha": head }),
        )
        .await;
    assert_eq!(status, 403, "a merge with no counted approval: {refused}");
    assert!(
        refused
            .to_string()
            .contains("requires at least 1 approval(s), got 0 (3 more approval(s) do not count"),
        "{refused}"
    );

    // ── The code owner approves; the agent sees it and still cannot merge. ──
    f.approve(&bob, number).await;
    let reviews = f
        .tool_json(
            &agent,
            "list_reviews",
            serde_json::json!({ "owner": "alice", "repo": "app", "number": number }),
        )
        .await;
    assert!(
        reviews
            .as_array()
            .unwrap()
            .iter()
            .any(|review| review["action"] == "approve" && review["commit_id"] == head.as_str()),
        "{reviews}"
    );
    let (failed, refused) = f
        .tool(
            &agent,
            "merge_pr",
            serde_json::json!({
                "owner": "alice", "repo": "app", "number": number,
                "strategy": "merge", "head_sha": head,
            }),
        )
        .await;
    assert!(
        failed,
        "the agent merged into a protected branch: {refused}"
    );
    assert!(refused.contains("403"), "{refused}");

    let (status, merged) = f
        .post(
            &f.alice,
            &merge_path,
            serde_json::json!({ "strategy": "merge", "head_sha": head }),
        )
        .await;
    assert_eq!(
        status, 200,
        "the person merges once a code owner approved: {merged}"
    );
    let landed = f
        .get_json(&f.alice, "/repos/alice/app/blob/src/agent.rs?ref=main")
        .await;
    assert_eq!(landed["content"], "pub fn answer() -> i32 { 42 }\n");

    let tools: Vec<String> = f
        .audit("agent.mcp_tool_call")
        .await
        .iter()
        .map(|row| {
            let details: serde_json::Value =
                serde_json::from_str(row.details.as_deref().unwrap()).unwrap();
            details["tool"].as_str().unwrap().to_string()
        })
        .collect();
    assert_eq!(
        tools,
        [
            "write_file",
            "read_file",
            "create_pr",
            "list_review_comments",
            "read_file",
            "write_file",
            "create_review_comment",
            "get_commit_status",
            "list_reviews",
            "merge_pr",
        ],
        "every step the agent took is in the audit log under its tool"
    );

    // And each row says where: the repository as the Resource column shows it,
    // the pull request's number and the file, never a file's content
    // (card_e07434639f8e).
    let app = rg_core::repo::service::find_repo_by_owner_name(&f.db, "alice", "app")
        .await
        .unwrap()
        .expect("alice/app");
    let rows = f.audit("agent.mcp_tool_call").await;
    for row in &rows {
        assert_eq!(row.resource_type.as_deref(), Some("repo"), "{row:?}");
        assert_eq!(row.resource_name.as_deref(), Some("alice/app"), "{row:?}");
        assert_eq!(row.resource_id, Some(app.id), "{row:?}");
        assert!(
            !row.details.as_deref().unwrap().contains("fn answer"),
            "a written file's content reached the audit log: {row:?}"
        );
    }
    let details = |tool: &str| -> Vec<serde_json::Value> {
        rows.iter()
            .map(|row| {
                serde_json::from_str::<serde_json::Value>(row.details.as_deref().unwrap()).unwrap()
            })
            .filter(|details| details["tool"] == tool)
            .collect()
    };
    let read = &details("read_file")[0];
    assert_eq!(read["path"], "README.md", "a read names its file: {read}");
    let written = &details("write_file")[0];
    assert_eq!(
        written["path"], "src/agent.rs",
        "a write names its file: {written}"
    );
    let merged = &details("merge_pr")[0];
    assert_eq!(
        merged["number"], number,
        "a merge names its pull request: {merged}"
    );
}

impl Fixture {
    async fn comment_count(&self) -> usize {
        rg_db::entities::issue_comment::Entity::find()
            .all(&self.db)
            .await
            .unwrap()
            .len()
    }

    async fn issue_count(&self) -> usize {
        rg_db::entities::issue::Entity::find()
            .all(&self.db)
            .await
            .unwrap()
            .len()
    }

    /// Send one request straight into the router, carrying the marker the MCP
    /// endpoint puts on the calls it dispatches — the one thing no HTTP client
    /// can attach.
    async fn inner_call(
        &self,
        marker: rg_http::McpToolCall,
        bearer: &str,
        method: &str,
        path: &str,
        body: serde_json::Value,
    ) -> (axum::http::StatusCode, String) {
        use tower::ServiceExt;
        let mut request = axum::http::Request::builder()
            .method(method)
            .uri(path)
            .header(
                axum::http::header::AUTHORIZATION,
                format!("Bearer {bearer}"),
            )
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        request.extensions_mut().insert(marker);
        request
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                [127, 0, 0, 1],
                40_000,
            ))));
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    /// `resources/read`: the HTTP status and the JSON-RPC body.
    async fn resource(&self, token: &str, uri: &str) -> (reqwest::StatusCode, serde_json::Value) {
        self.mcp(token, "resources/read", serde_json::json!({ "uri": uri }))
            .await
    }
}

/// card_5b6ce4ccc0a7, end to end: a token confined to `create_issue` used to
/// comment on an issue — a different tool's write — by naming its repository
/// `app/issues/1/comments?`. The tool spliced that into
/// `POST /repos/alice/{repo}/issues`, and the server routed what it got.
///
/// Both layers of the fix stand behind this test, so it cannot tell which one
/// held; `an_inner_call_is_held_to_its_tools_routes_without_the_escaping` and
/// `rg-mcp`'s `every_tool_keeps_owner_and_repo_inside_their_own_segments`
/// prove each one alone. What it asserts is the trace: no comment exists
/// afterwards, and no issue appeared anywhere.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tool_confined_token_cannot_reach_another_route_through_its_arguments() {
    let f = fixture(StateOverrides::default()).await;
    let token = f
        .bot_token(serde_json::json!({ "name": "filer", "mcp_tools": ["create_issue"] }))
        .await;

    let (failed, created) = f
        .tool(
            &token,
            "create_issue",
            serde_json::json!({ "owner": "alice", "repo": "app", "title": "Target" }),
        )
        .await;
    assert!(!failed, "the confined tool itself works: {created}");
    let number = serde_json::from_str::<serde_json::Value>(&created).unwrap()["number"]
        .as_i64()
        .unwrap();
    assert_eq!(f.issue_count().await, 1);
    assert_eq!(f.comment_count().await, 0);

    for repo in [
        format!("app/issues/{number}/comments?"),
        format!("app/issues/{number}/comments#"),
        format!("app/issues/{number}/comments%3F"),
    ] {
        let (failed, answer) = f
            .tool(
                &token,
                "create_issue",
                serde_json::json!({
                    "owner": "alice", "repo": repo,
                    "title": "Injected", "body": "written through create_issue",
                }),
            )
            .await;
        assert!(failed, "repo={repo:?} was accepted: {answer}");
        assert_eq!(
            f.comment_count().await,
            0,
            "repo={repo:?} commented through create_issue: {answer}"
        );
        assert_eq!(
            f.issue_count().await,
            1,
            "repo={repo:?} created an issue somewhere: {answer}"
        );
    }

    // `..` is refused before a request exists, rather than escaped into one.
    let (failed, answer) = f
        .tool(
            &token,
            "create_issue",
            serde_json::json!({ "owner": "alice", "repo": "..", "title": "Dots" }),
        )
        .await;
    assert!(failed && answer.contains("'.' or '..'"), "{answer}");
    assert_eq!(f.issue_count().await, 1);
}

/// The second layer by itself: a request the MCP endpoint could have sent
/// before card_5b6ce4ccc0a7 — a tool's marker on another route's path — handed
/// straight to the router, where no argument escaping exists to stop it. The
/// per-route layer refuses it on the route it matched, journals the refusal,
/// and the handler never runs. A positive control on the tool's own route
/// proves the harness can succeed, so the `403` is the binding's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_inner_call_is_held_to_its_tools_routes_without_the_escaping() {
    let f = fixture(StateOverrides::default()).await;
    let token = f
        .bot_token(serde_json::json!({ "name": "filer", "mcp_tools": ["create_issue"] }))
        .await;
    let marker = || rg_http::McpToolCall::for_tool("create_issue").expect("a known tool");

    let (status, body) = f
        .inner_call(
            marker(),
            &token,
            "POST",
            "/api/v1/repos/alice/app/issues",
            serde_json::json!({ "title": "Control" }),
        )
        .await;
    assert_eq!(status, 201, "the tool's own route answers: {body}");
    let number = serde_json::from_str::<serde_json::Value>(&body).unwrap()["number"]
        .as_i64()
        .unwrap();
    assert_eq!(f.issue_count().await, 1);

    let comments = format!("/api/v1/repos/alice/app/issues/{number}/comments");
    let (status, body) = f
        .inner_call(
            marker(),
            &token,
            "POST",
            &comments,
            serde_json::json!({ "body": "not create_issue's route" }),
        )
        .await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(f.comment_count().await, 0, "the handler ran: {body}");

    let refused = f.denials("mcp_route").await;
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert_eq!(refused[0]["tool"], "create_issue");
    assert_eq!(refused[0]["method"], "POST");
    assert_eq!(
        refused[0]["route"],
        "/api/v1/repos/{owner}/{name}/issues/{number}/comments"
    );

    // The binding is about the tool, not the token: a person's own session,
    // which carries no narrowing at all, is held to the same routes when the
    // call comes through a tool.
    let (status, body) = f
        .inner_call(
            marker(),
            &f.alice,
            "POST",
            &comments,
            serde_json::json!({ "body": "through a person's session" }),
        )
        .await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(f.comment_count().await, 0, "the handler ran: {body}");

    // Same method, same repository, a route the router ranks differently:
    // `PATCH /issues/{number}` belongs to update_issue, never to create_issue.
    let (status, body) = f
        .inner_call(
            marker(),
            &token,
            "PATCH",
            &format!("/api/v1/repos/alice/app/issues/{number}"),
            serde_json::json!({ "title": "Renamed through create_issue" }),
        )
        .await;
    assert_eq!(status, 403, "{body}");
    let issue = rg_db::entities::issue::Entity::find()
        .one(&f.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(issue.title, "Control");
}

/// card_9a9460eaaa32: what a confined token was refused is recorded, but not a
/// token that stood in the address.
#[tokio::test]
async fn a_token_in_the_address_of_a_refused_request_is_not_recorded() {
    let f = fixture(StateOverrides::default()).await;
    let to_a_repository = f
        .bot_token(serde_json::json!({ "name": "one", "repositories": ["alice/app"] }))
        .await;
    let to_a_tool = f
        .bot_token(serde_json::json!({ "name": "two", "mcp_tools": ["get_issue"] }))
        .await;

    for (token, reason) in [
        (&to_a_repository, "repository_not_allowed"),
        (&to_a_tool, "mcp_only"),
    ] {
        assert!(f
            .get(token, &format!("/repos/alice/{token}"))
            .await
            .is_client_error());
        let recorded = f.denials(reason).await;
        assert_eq!(recorded.len(), 1, "{recorded:?}");
        let path = recorded[0]["path"].as_str().unwrap();
        assert!(path.ends_with("/repos/alice/[redacted]"), "{path}");
        assert!(
            !recorded[0].to_string().contains(token.as_str()),
            "{recorded:?}"
        );
    }
}

/// A resource read reads what one tool reads, and is held to that tool. Before
/// card_5b6ce4ccc0a7 its inner calls carried no marker at all: the endpoint
/// checked a tool only for `tools/call`, so a token confined to `get_issue`
/// read files through `file://` and repository cards through `repo://`, and
/// `rg-core` never saw which credential was acting. The repository list still
/// held — the grant rode along as an extension — and still does here.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_resource_read_is_held_to_the_tokens_tools_and_repositories() {
    let f = fixture(StateOverrides::default()).await;
    let token = f
        .bot_token(serde_json::json!({
            "name": "reader",
            "mcp_tools": ["read_file"],
            "repositories": ["alice/app"],
        }))
        .await;

    let (status, body) = f.resource(&token, "file://alice/app/README.md").await;
    assert_eq!(status, 200, "{body}");
    assert!(
        body["result"]["contents"][0]["text"]
            .as_str()
            .is_some_and(|text| text.contains("seed")),
        "the admitted read works: {body}"
    );

    let (status, body) = f.resource(&token, "file://alice/other/README.md").await;
    assert_eq!(status, 200, "{body}");
    assert!(
        body["result"].is_null()
            && body["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("404")),
        "a repository outside the token's list was read through file://: {body}"
    );
    assert!(f
        .denials("repository_not_allowed")
        .await
        .iter()
        .any(|details| details["repository"] == "alice/other"
            && details["credential"]["mcp_tool"] == "read_file"));

    for uri in ["repo://alice/app", "issue://alice/app/1"] {
        let (status, body) = f.resource(&token, uri).await;
        assert_eq!(status, 403, "{uri}: {body}");
        assert_eq!(body["error"]["code"], -32003, "{uri}: {body}");
    }

    let (status, listed) = f.mcp(&token, "resources/list", serde_json::json!({})).await;
    assert_eq!(status, 200);
    let uris: Vec<&str> = listed["result"]["resources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|resource| resource["uri"].as_str().unwrap())
        .collect();
    assert_eq!(uris, ["file://{owner}/{name}/{path}"]);
}

/// An inline review thread names who wrote each comment, and says when that is
/// a bot acting for someone (card_691280137be7). The bookkeeping writes around
/// it — applying the suggestion, resolving the thread — do not mark the
/// reviewer's comment as edited; only an edit of its text does
/// (card_f58b8b128e57).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_review_thread_names_its_authors_and_only_an_edit_marks_one_edited() {
    let f = fixture(StateOverrides::default()).await;
    let agent = f.bot_token(serde_json::json!({ "name": "reviewer" })).await;
    let pulls = format!("{}/api/v1/repos/alice/app/pulls", f.base);
    let response = f
        .http
        .post(&pulls)
        .bearer_auth(&f.alice)
        .json(&serde_json::json!({ "title": "feature", "head": "feature", "base": "main" }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201, "{}", response.text().await.unwrap());
    let number = response.json::<serde_json::Value>().await.unwrap()["number"]
        .as_i64()
        .unwrap();
    let pr = format!("{pulls}/{number}");
    let send = |method: reqwest::Method, url: String, token: &str, body: serde_json::Value| {
        f.http
            .request(method, url)
            .bearer_auth(token.to_string())
            .json(&body)
            .send()
    };

    let head = crate::common::head_of(&pr, &f.alice).await;
    let response = send(
        reqwest::Method::POST,
        format!("{pr}/comments"),
        &f.alice,
        serde_json::json!({
            "path": "feature.txt", "line": 1, "side": "RIGHT",
            "body": "Shout it", "suggestion": "FEATURE\n", "commit_id": head,
        }),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), 201, "{}", response.text().await.unwrap());
    let root: serde_json::Value = response.json().await.unwrap();
    assert_eq!(root["author"], "alice", "{root}");
    assert!(root.get("author_bot_owner").is_none(), "{root}");
    let root_id = root["id"].as_i64().unwrap();

    let response = send(
        reqwest::Method::POST,
        format!("{pr}/comments/{root_id}/suggestion/apply"),
        &agent,
        serde_json::json!({}),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    let applied: serde_json::Value = response.json().await.unwrap();
    assert_eq!(applied["comment"]["author"], "alice", "{applied}");

    let response = send(
        reqwest::Method::POST,
        format!("{pr}/comments"),
        &agent,
        serde_json::json!({
            "path": "feature.txt", "line": 1, "side": "RIGHT",
            "body": "Applied in the latest commit", "reply_to_id": root_id,
        }),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), 201, "{}", response.text().await.unwrap());
    let reply: serde_json::Value = response.json().await.unwrap();
    assert_eq!(reply["author"], "alice-agent", "{reply}");
    assert_eq!(reply["author_bot_owner"], "alice", "{reply}");

    let response = send(
        reqwest::Method::PATCH,
        format!("{pr}/comments/{root_id}/resolution"),
        &f.alice,
        serde_json::json!({ "resolved": true }),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    let resolved: serde_json::Value = response.json().await.unwrap();
    assert_eq!(resolved["author"], "alice", "{resolved}");

    let thread = |token: String| {
        let url = format!("{pr}/comments");
        let http = f.http.clone();
        async move {
            let response = http.get(url).bearer_auth(token).send().await.unwrap();
            assert_eq!(response.status(), 200);
            response.json::<Vec<serde_json::Value>>().await.unwrap()
        }
    };
    let comments = thread(f.alice.clone()).await;
    let by_id = |comments: &[serde_json::Value], id: i64| {
        comments
            .iter()
            .find(|comment| comment["id"] == id)
            .cloned()
            .unwrap_or_else(|| panic!("comment {id} missing: {comments:?}"))
    };
    let root = by_id(&comments, root_id);
    assert_eq!(root["author"], "alice", "{root}");
    assert!(root["suggestion_applied_at"].is_string(), "{root}");
    assert!(root["resolved_at"].is_string(), "{root}");
    assert_eq!(
        root["updated_at"], root["created_at"],
        "applying and resolving are not edits: {root}"
    );
    let reply = by_id(&comments, reply["id"].as_i64().unwrap());
    assert_eq!(reply["author"], "alice-agent", "{reply}");
    assert_eq!(reply["author_bot_owner"], "alice", "{reply}");

    // The timeline says the same about who applied the suggestion.
    let response = f
        .http
        .get(format!("{pr}/timeline"))
        .bearer_auth(&f.alice)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let timeline: Vec<serde_json::Value> = response.json().await.unwrap();
    let applied = timeline
        .iter()
        .find(|event| event["kind"] == "suggestion_applied")
        .unwrap_or_else(|| panic!("no suggestion_applied: {timeline:?}"));
    assert_eq!(applied["actor"]["username"], "alice-agent", "{applied}");
    assert_eq!(applied["actor"]["bot_owner"], "alice", "{applied}");
    let opened = timeline
        .iter()
        .find(|event| event["kind"] == "pull_request_opened")
        .unwrap();
    assert!(opened["actor"].get("bot_owner").is_none(), "{opened}");

    let response = send(
        reqwest::Method::PATCH,
        format!("{pr}/comments/{root_id}"),
        &f.alice,
        serde_json::json!({ "body": "Shout it, please" }),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    let edited: serde_json::Value = response.json().await.unwrap();
    assert_eq!(edited["author"], "alice", "{edited}");
    let created = chrono::DateTime::parse_from_rfc3339(edited["created_at"].as_str().unwrap());
    let updated = chrono::DateTime::parse_from_rfc3339(edited["updated_at"].as_str().unwrap());
    assert!(
        updated.unwrap() > created.unwrap(),
        "an edit is an edit: {edited}"
    );
}

// ── The audit row of a tool call (card_e574bdc1b5c0) ────────────────────────

/// The most an `audit_log` row of a tool call may take in either text column.
const AUDIT_ROW_BYTES: usize = 8 * 1024;

fn assert_bounded(row: &rg_db::entities::audit_log::Model) -> serde_json::Value {
    let name = row.resource_name.as_deref().unwrap_or_default();
    assert!(
        name.chars().count() <= 255,
        "the Resource column is VARCHAR(255), got {} characters",
        name.chars().count()
    );
    assert!(
        !name.contains('\0'),
        "PostgreSQL refuses a NUL in a text column, and the row with it"
    );
    let details = row.details.as_deref().unwrap_or_default();
    assert!(
        details.len() <= AUDIT_ROW_BYTES,
        "the details of one tool call take {} bytes",
        details.len()
    );
    serde_json::from_str(details).expect("the details stay valid JSON")
}

/// Whatever a tool call names — a tool, a repository, a path — its audit row
/// is written and takes a bounded size: the text is the caller's, up to the
/// four megabytes of a request, and a column that refuses it loses the row.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tool_call_leaves_one_audit_row_of_a_bounded_size() {
    let f = fixture(StateOverrides::default()).await;
    let token = f.bot_token(serde_json::json!({ "name": "agent" })).await;
    let long = "x".repeat(1024 * 1024);

    let calls = [
        serde_json::json!({ "name": long, "arguments": {} }),
        serde_json::json!({
            "name": "read_file",
            "arguments": { "owner": long, "repo": long, "path": "README.md" },
        }),
        serde_json::json!({
            "name": "read_file",
            "arguments": { "owner": "alice", "repo": "app", "path": long },
        }),
        serde_json::json!({
            "name": "get_issue",
            "arguments": { "owner": "ali\0ce", "repo": "app", "number": 1 },
        }),
    ];
    for params in &calls {
        let (status, body) = f.mcp(&token, "tools/call", params.clone()).await;
        assert_eq!(status, 200, "{}", body["error"]);
    }

    let rows = f.audit("agent.mcp_tool_call").await;
    assert_eq!(rows.len(), calls.len(), "one row per tool call");
    let details: Vec<serde_json::Value> = rows.iter().map(assert_bounded).collect();
    assert!(
        details[0]["tool"].is_null(),
        "a tool this server does not have is not recorded as one: {}",
        details[0]
    );
    assert!(
        details[0]["unknown_tool"]
            .as_str()
            .is_some_and(|name| name.starts_with("xxx")),
        "the row still says what was asked for: {}",
        details[0]
    );
    assert_eq!(details[1]["tool"], "read_file");
    assert_eq!(details[2]["tool"], "read_file");
    assert_eq!(rows[2].resource_name.as_deref(), Some("alice/app"));
    assert!(rows[2].resource_id.is_some());
    assert!(details[2]["path"]
        .as_str()
        .is_some_and(|path| path.starts_with("xxx")));
}

/// The refusal of a narrowed token names the tool it asked for, and that name
/// is the caller's text as well.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_tool_call_leaves_an_audit_row_of_a_bounded_size() {
    let f = fixture(StateOverrides::default()).await;
    let token = f
        .bot_token(serde_json::json!({ "name": "agent", "mcp_tools": ["get_issue"] }))
        .await;
    let (status, _) = f
        .mcp(
            &token,
            "tools/call",
            serde_json::json!({ "name": "x".repeat(1024 * 1024), "arguments": {} }),
        )
        .await;
    assert_eq!(status, 403);

    let rows = f.audit("agent.scope_denied").await;
    assert_eq!(rows.len(), 1);
    let details = assert_bounded(&rows[0]);
    assert_eq!(details["reason"], "mcp_tool");
    assert!(details["token_id"].is_i64(), "{details}");
}

/// An agent that hangs up while its tool works does not get out of the audit
/// log: the tool goes on on the blocking pool whether or not anybody waits,
/// so the row it owes has to be written whether or not anybody waits.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tool_call_whose_client_left_is_still_in_the_audit_log() {
    use std::future::Future as _;
    use tower::ServiceExt as _;

    let f = fixture(StateOverrides::default()).await;
    let token = f.bot_token(serde_json::json!({ "name": "agent" })).await;
    let request = axum::http::Request::builder()
        .method("POST")
        .uri("/api/v1/mcp")
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(axum::body::Body::from(
            serde_json::json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {
                    "name": "create_issue",
                    "arguments": { "owner": "alice", "repo": "app", "title": "Left behind" },
                },
            })
            .to_string(),
        ))
        .unwrap();

    // hyper drops the future of a request whose connection is gone. This one
    // is polled by hand, so it stands still between two polls: once the issue
    // is there the tool has run, and the handler has not been asked again.
    let mut call = Box::pin(f.app.clone().oneshot(request));
    let mut left = false;
    for _ in 0..5_000 {
        let waker = std::task::Waker::noop();
        let mut context = std::task::Context::from_waker(waker);
        assert!(
            call.as_mut().poll(&mut context).is_pending(),
            "the call ended before its client could leave; the test proves nothing"
        );
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        let filed = rg_db::entities::issue::Entity::find()
            .filter(rg_db::entities::issue::Column::Title.eq("Left behind"))
            .one(&f.db)
            .await
            .unwrap();
        if filed.is_some() {
            left = true;
            break;
        }
    }
    assert!(left, "the tool never filed its issue");
    drop(call);

    for _ in 0..200 {
        if !f.audit("agent.mcp_tool_call").await.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let rows = f.audit("agent.mcp_tool_call").await;
    assert_eq!(rows.len(), 1, "the tool ran and left no row");
    let details = assert_bounded(&rows[0]);
    assert_eq!(details["tool"], "create_issue");
    assert_eq!(details["is_error"], false);
    assert!(
        details["credential"]["token_id"].is_i64(),
        "the row says which token it came through: {details}"
    );
}

/// A token that ended before it was made is refused, for a bot as for a person.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_token_cannot_be_created_already_expired() {
    let f = fixture(StateOverrides::default()).await;
    let a_minute_ago = (chrono::Utc::now() - chrono::Duration::minutes(1)).to_rfc3339();
    for path in ["/users/tokens", "/users/bots/alice-agent/tokens"] {
        for expires_at in ["2020-01-01T00:00:00Z", a_minute_ago.as_str()] {
            let (status, body) = f
                .post(
                    &f.alice,
                    path,
                    serde_json::json!({ "name": "stale", "expires_at": expires_at }),
                )
                .await;
            assert_eq!(status, 400, "{path} {expires_at}: {body}");
            assert!(body["token"].is_null(), "{path}: {body}");
            assert!(body.to_string().contains("expires_at"), "{path}: {body}");
        }
        let tomorrow = (chrono::Utc::now() + chrono::Duration::days(1)).to_rfc3339();
        let (status, body) = f
            .post(
                &f.alice,
                path,
                serde_json::json!({ "name": "fresh", "expires_at": tomorrow }),
            )
            .await;
        assert_eq!(status, 201, "{path}: {body}");
    }
}

/// The repositories `a` and `b` change names, over and over.
async fn swap_names(db: rg_db::DatabaseConnection, mut a: i64, mut b: i64) {
    let rename = |id: i64, name: &str| rg_db::entities::repository::ActiveModel {
        id: Set(id),
        name: Set(name.to_string()),
        ..Default::default()
    };
    loop {
        let swap = db.begin().await.unwrap();
        for (id, name) in [(a, "between"), (b, "app"), (a, "other")] {
            rename(id, name).update(&swap).await.unwrap();
        }
        swap.commit().await.unwrap();
        std::mem::swap(&mut a, &mut b);
        tokio::task::yield_now().await;
    }
}

/// card_ac5403574079: the allow-list of a token and the gate behind it are about
/// one repository. The name in the path passes from one to another all the time
/// here, and the person may read both, but the token was issued for the first.
///
/// Every request here goes to a handler that takes the repository from its gate.
/// One that hands the name on to a service is not covered (card_1e8e51a9cbe8).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_confined_token_never_reaches_the_repository_that_took_the_name() {
    const THEIRS: &str = "not-for-this-token";
    let f = fixture(StateOverrides::default()).await;
    let (status, own) = f
        .post(
            &f.alice,
            "/users/tokens",
            serde_json::json!({
                "name": "confined", "scopes": "repo", "repositories": ["alice/app"],
            }),
        )
        .await;
    assert_eq!(status, 201, "{own}");
    let token = own["token"].as_str().unwrap();

    let mut ids = Vec::new();
    for (repo, mark) in [("app", "for-this-token"), ("other", THEIRS)] {
        let at = format!("/repos/alice/{repo}");
        let described = f
            .http
            .patch(format!("{}/api/v1{at}", f.base))
            .bearer_auth(&f.alice)
            .json(&serde_json::json!({ "description": mark }))
            .send()
            .await
            .unwrap();
        assert_eq!(described.status(), 200);
        let (status, lock) = f
            .post(
                &f.alice,
                &format!("{at}/lfs/locks"),
                serde_json::json!({ "path": mark }),
            )
            .await;
        assert_eq!(status, 201, "{lock}");
        let published = f
            .http
            .post(format!(
                "{}/api/v1{at}/packages/generic/publish?name={mark}&version=1.0.0",
                f.base
            ))
            .bearer_auth(&f.alice)
            .header("Content-Disposition", "attachment; filename=\"file.bin\"")
            .body("the bytes")
            .send()
            .await
            .unwrap();
        assert_eq!(published.status(), 201);
        let id = f.get_json(&f.alice, &at).await["id"].as_i64().unwrap();
        rg_db::entities::pipeline::ActiveModel {
            repo_id: Set(id),
            commit_sha: Set("0".repeat(40)),
            ref_name: Set(format!("refs/heads/{mark}")),
            status: Set("success".to_string()),
            trigger_type: Set("push".to_string()),
            ..Default::default()
        }
        .insert(&f.db)
        .await
        .unwrap();
        ids.push(id);
    }

    let api = |method, path: &str| {
        f.http
            .request(method, format!("{}/api/v1{path}", f.base))
            .bearer_auth(token)
    };
    let (get, post) = (reqwest::Method::GET, reqwest::Method::POST);
    let requests = [
        ("REST", api(get.clone(), "/repos/alice/app")),
        (
            "packages",
            api(get.clone(), "/repos/alice/app/packages/generic/list"),
        ),
        ("LFS locks", api(get, "/repos/alice/app/lfs/locks")),
        (
            "LFS lock check",
            api(post.clone(), "/repos/alice/app/lfs/locks/verify").json(&serde_json::json!({})),
        ),
        (
            "MCP",
            api(post, "/mcp").json(&serde_json::json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {
                    "name": "list_pipelines",
                    "arguments": { "owner": "alice", "repo": "app" },
                },
            })),
        ),
    ];

    let swapping = tokio::spawn(swap_names(f.db.clone(), ids[0], ids[1]));
    let mut wrong = Vec::new();
    for (what, request) in requests {
        let (mut ours, mut refused, mut theirs) = (0, 0, 0);
        for _ in 0..40 {
            let answer = request.try_clone().unwrap().send().await.unwrap();
            let said = answer.text().await.unwrap();
            if said.contains(THEIRS) {
                theirs += 1;
            } else if said.contains("for-this-token") {
                ours += 1;
            } else {
                assert!(said.contains("not found"), "{what}: {said}");
                refused += 1;
            }
        }
        eprintln!("{what}: {ours} answered, {refused} refused, {theirs} wrong");
        assert!(ours > 0 && refused > 0, "{what}: the name never moved");
        if theirs > 0 {
            wrong.push((what, theirs));
        }
    }
    assert!(!swapping.is_finished(), "the names stopped moving");
    swapping.abort();
    assert!(
        wrong.is_empty(),
        "answered from the repository the token was not issued for: {wrong:?}"
    );
}
