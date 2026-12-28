//! Live HTTP push coverage for the graceful-shutdown drain of post-push hooks.
//!
//! `handle_git_receive_pack` answers the client the moment the pack is stored
//! and leaves the rest — open-PR head-SHA refresh, CI trigger, webhook fan-out
//! — to a detached task. Detached is right; *unowned* is not. The client
//! already holds its `200 OK`, so a SIGTERM in the next few seconds severs that
//! task at its first await: no pipeline, no webhook, no trace that any of it
//! was owed. Routing it through `rg_core::task_tracker::delivery_tracker()`
//! puts it in the drain `rg_http::run` performs after the server stops
//! accepting (`close()` + `wait()`), which is what this test exercises against
//! a real `git push`: once the drain returns, the push's DB effect is there.

use std::path::Path;
use std::time::Duration;

use sea_orm::{ActiveValue::NotSet, ColumnTrait, EntityTrait, QueryFilter, Set};

use crate::common::{build_test_app_state, register_full, setup_test_db, wait_for_listener};

/// Run git through the sanctioned gateway (the `test_no_raw_git_command_in_crates`
/// regression guard forbids raw git process construction). Returns trimmed stdout.
fn git(args: &[&str], cwd: Option<&Path>) -> String {
    let gateway = rg_git::cli_gateway::global_gateway()
        .as_ref()
        .expect("git gateway must initialize");
    let output = gateway.run(args, cwd).expect("git invocation failed");
    assert!(
        output.success(),
        "git {args:?} failed: {}",
        output.stderr_str().trim()
    );
    output.stdout_str().trim().to_string()
}

async fn create_pat(base: &str, jwt: &str) -> String {
    create_token(base, jwt, serde_json::json!({ "name": "git-push" })).await
}

async fn create_token(base: &str, jwt: &str, asked: serde_json::Value) -> String {
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{}/api/v1/users/tokens", base))
        .bearer_auth(jwt)
        .json(&asked)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201, "create token failed");
    let body: serde_json::Value = resp.json().await.unwrap();
    body["token"].as_str().unwrap().to_string()
}

/// An open pull request from `main` that still names a commit from before the
/// push.
async fn open_pr_on_main(
    db: &rg_db::DatabaseConnection,
    repo_id: i64,
    user_id: i64,
) -> rg_db::entities::pull_request::Model {
    let now = chrono::Utc::now();
    let stale_sha = "1111111111111111111111111111111111111111";
    rg_db::ops::pull_request_ops::create(
        db,
        rg_db::entities::pull_request::ActiveModel {
            id: NotSet,
            repo_id: Set(repo_id),
            number: Set(1),
            title: Set("the pushed branch".to_string()),
            body: Set(None),
            state: Set("open".to_string()),
            is_draft: Set(false),
            auto_merge_enabled: Set(false),
            auto_merge_strategy: Set(None),
            auto_merge_enabled_by_id: Set(None),
            auto_merge_enabled_at: Set(None),
            author_id: Set(user_id),
            reviewer_id: Set(None),
            head_branch: Set("main".to_string()),
            base_branch: Set("release".to_string()),
            head_sha: Set(Some(stale_sha.to_string())),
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
    .expect("seed open PR")
}

/// A push whose hooks are still in flight must survive the shutdown drain: the
/// open PR on the pushed branch carries the new head SHA by the time
/// `close()` + `wait()` returns, exactly as `task_tracker`'s own
/// `close_then_wait_drains_a_spawned_task` promises for a tracked task.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn post_push_hooks_are_drained_by_the_delivery_tracker() {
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

    let (jwt, user_id) = register_full(&base, "pushdrain", "pushdrain@example.com").await;
    let repo_id = crate::common::create_repo(&base, &jwt, "drain-repo").await;
    let pat = create_pat(&base, &jwt).await;

    // An open PR whose head branch is the one about to be pushed. Refreshing
    // its head SHA is the first thing the detached hook task does, and it is a
    // pure DB write — no CI engine, no outbound HTTP, so what the assertion
    // below observes is the hook task itself finishing, nothing else.
    let pr = open_pr_on_main(&db, repo_id, user_id).await;

    // ── A real commit pushed over the live smart-HTTP transport. ──
    let worktree = tempfile::tempdir().unwrap();
    git(&["init", "--initial-branch=main"], Some(worktree.path()));
    git(
        &["config", "user.name", "Push Drain"],
        Some(worktree.path()),
    );
    git(
        &["config", "user.email", "pushdrain@example.com"],
        Some(worktree.path()),
    );
    std::fs::write(worktree.path().join("README.md"), "pushed over HTTP\n").unwrap();
    git(&["add", "."], Some(worktree.path()));
    git(&["commit", "-m", "seed content"], Some(worktree.path()));
    let pushed_sha = git(&["rev-parse", "HEAD"], Some(worktree.path()));

    // PAT in the password field — the same Basic-auth shape `git push` builds
    // from a credential-carrying remote URL.
    let url = format!("http://pushdrain:{pat}@{addr}/pushdrain/drain-repo.git");
    git(&["push", &url, "main"], Some(worktree.path()));

    // ── The shutdown drain, as `rg_http::run` performs it. ──
    let tracker = &delivery_tracker;
    tracker.close();
    // Hang-guard, not a deadline: an untracked hook task makes `wait()` return
    // instantly (the assertion below is what fails), while a tight bound would
    // just turn machine load into a red suite — same reasoning as
    // `task_tracker`'s own drain test.
    tokio::time::timeout(Duration::from_secs(120), tracker.wait())
        .await
        .expect("delivery tracker drained within timeout");

    let refreshed = rg_db::ops::pull_request_ops::find_by_id(&db, pr.id)
        .await
        .expect("reload PR")
        .expect("PR still exists");
    assert_eq!(
        refreshed.head_sha.as_deref(),
        Some(pushed_sha.as_str()),
        "the detached post-push hooks must have run to completion before the \
         delivery-tracker drain returned — head SHA is still the pre-push value"
    );

    server.abort();
}

/// A branch of a repository on the server whose update cannot finish: the lock
/// file git itself would leave there is held. A push is then stuck in the
/// publication of its refs, past the point of no return.
///
/// The server waits five seconds for the lock. A push of this branch and another
/// waits twice: for both of them, and then for this one alone. So there are ten
/// seconds to release it in, which is more than the budget of the push.
struct HeldBranch {
    lock: std::path::PathBuf,
    packs: std::path::PathBuf,
}

impl HeldBranch {
    fn hold(repo: &Path, branch: &str) -> Self {
        let lock = repo.join(format!("refs/heads/{branch}.lock"));
        std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
        std::fs::write(&lock, "").unwrap();
        Self {
            lock,
            packs: repo.join("objects/pack"),
        }
    }

    /// Wait until a push is publishing: its pack has left the quarantine, which
    /// is the step right before the refs.
    async fn reached(&self) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        while !std::fs::read_dir(&self.packs)
            .unwrap()
            .any(|entry| entry.unwrap().path().extension() == Some("idx".as_ref()))
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the push never reached its refs"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn release(self) {
        std::fs::remove_file(self.lock).unwrap();
    }
}

/// Wait until `branch` of the server's `repo` is at `sha`.
async fn branch_reaches(repo: &Path, branch: &str, sha: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    let refname = format!("refs/heads/{branch}");
    while git(
        &["for-each-ref", "--format=%(objectname)", &refname],
        Some(repo),
    ) != sha
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the branch never moved"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// card_bad1d1a2ca97: `git_stream_timeout` may run out while the refs are being
/// written. That step cannot be cancelled, so the branch moves all the same;
/// the hooks were decided on before it had, and never ran. Nothing runs them
/// later either: the pusher's retry is told `Everything up-to-date`.
///
/// card_ed95e4c333e3: the same push offers a protected branch its token may not
/// write to. That refusal goes to the audit log whether or not the pusher was
/// still there to be told of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_push_that_times_out_while_its_refs_are_written_still_runs_the_hooks() {
    const BUDGET_SECS: u64 = 5;

    let (db, dir) = setup_test_db().await;
    let repo_root = dir.path().join("repos");
    std::fs::create_dir_all(&repo_root).unwrap();
    let mut state = build_test_app_state(db.clone(), repo_root.clone());
    state.git_stream_timeout_secs = BUDGET_SECS;
    let tracker = state.delivery_tracker.clone();
    let app = rg_http::create_router_for_test(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    wait_for_listener(&addr).await;
    let base = format!("http://{addr}");
    let (jwt, user_id) = register_full(&base, "slowrefs", "slowrefs@example.com").await;
    let repo_id = crate::common::create_repo(&base, &jwt, "slow-refs").await;
    let protected = reqwest::Client::new()
        .post(format!(
            "{base}/api/v1/repos/slowrefs/slow-refs/branches/protection"
        ))
        .bearer_auth(&jwt)
        .json(&serde_json::json!({
            "branch_name": "release", "require_pr": false, "allow_force_push": true,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(protected.status(), 201);
    let pat = create_token(
        &base,
        &jwt,
        serde_json::json!({ "name": "kept-off", "deny_protected_merge": true }),
    )
    .await;
    let pr = open_pr_on_main(&db, repo_id, user_id).await;

    let worktree = tempfile::tempdir().unwrap();
    let identity = ["-c", "user.name=Slow", "-c", "user.email=slow@example.com"];
    git(&["init", "--initial-branch=main"], Some(worktree.path()));
    git(
        &[&identity[..], &["commit", "--allow-empty", "-m", "slow"]].concat(),
        Some(worktree.path()),
    );
    let pushed_sha = git(&["rev-parse", "HEAD"], Some(worktree.path()));

    let bare = repo_root.join("slowrefs/slow-refs.git");
    let held = HeldBranch::hold(&bare, "main");
    let url = format!("http://slowrefs:{pat}@{addr}/slowrefs/slow-refs.git");
    let push = tokio::task::spawn_blocking(move || {
        rg_git::cli_gateway::global_gateway()
            .as_ref()
            .expect("git gateway must initialize")
            .run(
                &["push", &url, "main", "main:other", "main:release"],
                Some(worktree.path()),
            )
            .expect("run git push")
            .stderr_str()
            .to_string()
    });
    held.reached().await;
    tokio::time::sleep(Duration::from_secs(BUDGET_SECS + 1)).await;
    held.release();
    branch_reaches(&bare, "main", &pushed_sha).await;
    let told = push.await.unwrap();
    assert!(
        told.contains("504"),
        "the budget did not run out, nothing was tested: {told}"
    );

    tracker.close();
    tokio::time::timeout(Duration::from_secs(120), tracker.wait())
        .await
        .expect("delivery tracker drained within timeout");
    let refreshed = rg_db::ops::pull_request_ops::find_by_id(&db, pr.id)
        .await
        .expect("reload PR")
        .expect("PR still exists");
    assert_eq!(
        refreshed.head_sha.as_deref(),
        Some(pushed_sha.as_str()),
        "the branch moved after the timeout and its hooks never ran"
    );
    let denied: Vec<serde_json::Value> = rg_db::entities::audit_log::Entity::find()
        .filter(rg_db::entities::audit_log::Column::Action.eq("agent.scope_denied"))
        .all(&db)
        .await
        .unwrap()
        .into_iter()
        .map(|row| serde_json::from_str(&row.details.expect("details")).unwrap())
        .collect();
    assert_eq!(denied.len(), 1, "one refused branch, one row: {denied:?}");
    assert_eq!(denied[0]["reason"], "protected_branch");
    assert_eq!(denied[0]["transport"], "git");
    assert_eq!(denied[0]["branch"], "release");
    server.abort();
}
