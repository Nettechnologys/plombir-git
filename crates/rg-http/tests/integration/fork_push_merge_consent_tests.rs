//! card_103cc54294b1: a maintainer's merge consent on a fork pull request is
//! for the head they saw.
//!
//! Alice turns auto-merge on for Mallory's fork pull request, or puts it in the
//! merge queue. Mallory cannot write to `alice/app`, and pushes a new version
//! to her fork. The CI gate holds that head until Alice approves its CI — but
//! approving a head's CI is not approving its merge, and had the consent
//! survived the push, the next merge evaluation would merge a version Alice
//! never agreed to. GitHub: "auto-merge is disabled when someone without write
//! access pushes new changes to the head branch".
//!
//! The pushes go over smart HTTP with Mallory's own token, into her fork: the
//! door the post-push hooks see in production. Each test first makes the same
//! push with Mallory holding write access to the base, which must keep the
//! consent, so a hook that withdraws it on every push cannot pass.

use std::path::{Path, PathBuf};
use std::time::Duration;

use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

use crate::common::{
    build_test_app_state_with, register_full, register_user, setup_test_db, wait_for_listener,
    StateOverrides,
};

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
    alice: String,
    alice_id: i64,
    mallory_id: i64,
    /// Mallory's personal access token, for git over HTTP.
    mallory_pat: String,
    repo_id: i64,
    bare: PathBuf,
    http: reqwest::Client,
    _dir: tempfile::TempDir,
}

/// `alice/app` with `main`; Mallory's fork `mallory/app` with `feature` one
/// commit ahead, and the fork pull request `mallory:feature` → `main` as #1.
async fn fixture() -> Fixture {
    fixture_with(StateOverrides::default()).await
}

async fn fixture_with(overrides: StateOverrides) -> Fixture {
    let (db, dir) = setup_test_db().await;
    let repo_root = dir.path().join("repos");
    std::fs::create_dir_all(&repo_root).unwrap();
    let mut state = build_test_app_state_with(db.clone(), repo_root.clone(), overrides);
    // A job waits for a runner to ask for it; the server runs none itself.
    state.external_runners = true;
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
    let (mallory, mallory_id) = register_full(&base, "mallory", "mallory@example.test").await;
    let http = reqwest::Client::new();

    let repo =
        rg_core::repo::service::create_repo(&db, alice_id, "app", None, false, &repo_root, None)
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
    seed(&["push", bare.to_str().unwrap(), "main"]);
    rg_db::ops::repo_ops::set_default_branch(&db, repo.id, "main")
        .await
        .unwrap();

    let forked = http
        .post(format!("{base}/api/v1/repos/alice/app/fork"))
        .bearer_auth(&mallory)
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap();
    assert!(
        forked.status().is_success(),
        "fork: {}",
        forked.text().await.unwrap()
    );

    let mallory_pat = rg_core::auth::access_token::issue(
        &db,
        rg_core::auth::access_token::NewAccessToken {
            user_id: mallory_id,
            name: "git".to_string(),
            scopes: "repo".to_string(),
            expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
            repository_ids: None,
            mcp_tools: None,
            deny_protected_merge: false,
            write_ref_prefix: None,
            allow_git: true,
            agent_run_attempt_id: None,
        },
    )
    .await
    .expect("issue Mallory's token")
    .raw;

    let f = Fixture {
        base,
        db,
        state,
        alice,
        alice_id,
        mallory_id,
        mallory_pat,
        repo_id: repo.id,
        bare,
        http,
        _dir: dir,
    };
    f.push_to_fork("main", "feature.txt");
    let opened = f
        .http
        .post(format!("{}/api/v1/repos/alice/app/pulls", f.base))
        .bearer_auth(&mallory)
        .json(&serde_json::json!({
            "title": "feature", "head": "mallory:feature", "base": "main",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(opened.status(), 201, "{}", opened.text().await.unwrap());
    assert!(f.pr().await.head_repo_id.is_some(), "#1 is a fork PR");
    f.settle().await;
    f
}

impl Fixture {
    /// Wait until every detached post-push hook has finished.
    async fn settle(&self) {
        let tracker = &self.state.delivery_tracker;
        tracker.close();
        tokio::time::timeout(Duration::from_secs(120), tracker.wait())
            .await
            .expect("the post-push hooks drained");
        tracker.reopen();
    }

    /// Mallory pushes one new commit onto `feature` of her fork, starting
    /// from `from`, over smart HTTP; its sha.
    fn push_to_fork(&self, from: &str, file: &str) -> String {
        self.push_files_to_fork(from, &[(file, &format!("{file}\n"))])
    }

    /// [`Self::push_to_fork`] with these files and what is in them.
    fn push_files_to_fork(&self, from: &str, files: &[(&str, &str)]) -> String {
        let host = self.base.trim_start_matches("http://");
        let remote = format!("http://mallory:{}@{host}/mallory/app.git", self.mallory_pat);
        let dir = tempfile::tempdir().unwrap();
        let checkout = dir.path().join("app");
        git(
            &[
                "clone",
                "--branch",
                from,
                &remote,
                checkout.to_str().unwrap(),
            ],
            None,
        );
        git(&["config", "user.name", "Mallory"], Some(&checkout));
        git(
            &["config", "user.email", "mallory@example.test"],
            Some(&checkout),
        );
        for (file, content) in files {
            let file = checkout.join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, content).unwrap();
        }
        git(&["add", "."], Some(&checkout));
        git(&["commit", "-m", files[0].0], Some(&checkout));
        git(
            &["push", &remote, "HEAD:refs/heads/feature"],
            Some(&checkout),
        );
        git(&["rev-parse", "HEAD"], Some(&checkout))
    }

    async fn pr(&self) -> rg_db::entities::pull_request::Model {
        rg_db::ops::pull_request_ops::find_by_repo_and_number(&self.db, self.repo_id, 1)
            .await
            .unwrap()
            .expect("the pull request exists")
    }

    async fn set_auto_merge(&self) -> serde_json::Value {
        let head = self.pr().await.head_sha;
        let response = self
            .http
            .put(format!(
                "{}/api/v1/repos/alice/app/pulls/1/auto-merge",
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

    async fn approve_ci(&self) {
        let head = self.pr().await.head_sha;
        let response = self
            .http
            .post(format!(
                "{}/api/v1/repos/alice/app/pulls/1/ci-approval",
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

    /// Give Mallory `permission` on `alice/app`, or take her off it.
    async fn base_access(&self, permission: Option<&str>) {
        let response = match permission {
            Some(permission) => {
                self.http
                    .post(format!(
                        "{}/api/v1/repos/alice/app/collaborators",
                        self.base
                    ))
                    .bearer_auth(&self.alice)
                    .json(&serde_json::json!({ "username": "mallory", "permission": permission }))
                    .send()
                    .await
            }
            None => {
                self.http
                    .delete(format!(
                        "{}/api/v1/repos/alice/app/collaborators/{}",
                        self.base, self.mallory_id
                    ))
                    .bearer_auth(&self.alice)
                    .send()
                    .await
            }
        }
        .unwrap();
        assert!(
            response.status().is_success(),
            "{permission:?}: {}",
            response.text().await.unwrap()
        );
    }

    /// The timeline events of PR #1 named `event_type`, with their metadata.
    async fn pr_events(&self, event_type: &str) -> Vec<serde_json::Value> {
        let pr = self.pr().await;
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

    fn base_head(&self) -> String {
        git(
            &[
                "--git-dir",
                self.bare.to_str().unwrap(),
                "rev-parse",
                "--verify",
                "refs/heads/main",
            ],
            None,
        )
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fork_authors_push_withdraws_the_auto_merge_a_maintainer_enabled() {
    let f = fixture().await;
    let enabled = f.set_auto_merge().await;
    assert_eq!(enabled["status"], "pending", "{enabled}");

    // Control: with write access to the base, Mallory's push is a
    // maintainer's, and the consent stays.
    f.base_access(Some("write")).await;
    f.push_to_fork("feature", "maintainer.txt");
    f.settle().await;
    assert!(
        f.pr().await.auto_merge_enabled,
        "a push by someone who can write to the base withdrew the consent: {:?}",
        f.pr_events("auto_merge_disabled").await
    );
    assert!(f.pr_events("auto_merge_disabled").await.is_empty());

    f.base_access(None).await;
    let head = f.push_to_fork("feature", "payload.txt");
    f.settle().await;
    let pr = f.pr().await;
    assert_eq!(pr.head_sha.as_deref(), Some(head.as_str()));
    assert!(
        !pr.auto_merge_enabled,
        "auto-merge outlived a push by someone without write access to the base"
    );
    let disabled = f.pr_events("auto_merge_disabled").await;
    assert_eq!(disabled.len(), 1, "{disabled:?}");
    assert_eq!(disabled[0]["reason"], "push_without_write_access");
    assert_eq!(disabled[0]["pusher_id"], f.mallory_id);

    // Alice releases the new head's CI to look at it; whatever evaluates
    // merges next must not merge it.
    let before = f.base_head();
    f.approve_ci().await;
    f.settle().await;
    f.state
        .evaluate_merges_and_spawn_hooks(f.repo_id, &head, None)
        .await;
    f.settle().await;
    assert_eq!(f.pr().await.state, "open", "the fork's new head was merged");
    assert_eq!(f.base_head(), before, "main moved to the fork's new head");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fork_authors_push_takes_the_pull_request_out_of_the_merge_queue() {
    let f = fixture().await;
    let repository = rg_db::ops::repo_ops::find_by_id(&f.db, f.repo_id)
        .await
        .unwrap()
        .unwrap();
    let enqueue = || async {
        let pr = f.pr().await;
        rg_core::pull_request::merge_queue::enqueue(
            &f.db,
            &repository,
            &pr,
            f.alice_id,
            rg_core::pull_request::MergeStrategy::Merge,
            pr.head_sha.as_deref(),
        )
        .await
        .expect("enqueue the fork pull request")
    };
    // Control: with write access to the base, Mallory's push keeps the
    // entry. The queue pass that push wakes still fails it — the new fork
    // head has no CI approval — so the control reads the cancellation, not
    // the final status.
    f.base_access(Some("write")).await;
    assert_eq!(enqueue().await.status, "queued");
    f.push_to_fork("feature", "maintainer.txt");
    f.settle().await;
    let entry = rg_db::ops::merge_queue_ops::find_by_pr(&f.db, f.pr().await.id)
        .await
        .unwrap()
        .expect("the entry exists");
    assert_ne!(
        entry.status, "canceled",
        "a push by someone who can write to the base dequeued the pull request"
    );
    assert!(f.pr_events("merge_queue_canceled").await.is_empty());

    assert_eq!(enqueue().await.status, "queued");
    f.base_access(None).await;
    f.push_to_fork("feature", "payload.txt");
    f.settle().await;
    let entry = rg_db::ops::merge_queue_ops::find_by_pr(&f.db, f.pr().await.id)
        .await
        .unwrap()
        .expect("the entry is kept on record");
    assert_eq!(
        entry.status, "canceled",
        "the queue kept a head nobody enqueued"
    );
    let canceled = f.pr_events("merge_queue_canceled").await;
    assert_eq!(canceled.len(), 1, "{canceled:?}");
    assert_eq!(canceled[0]["reason"], "push_without_write_access");
    assert_eq!(canceled[0]["pusher_id"], f.mallory_id);
}

/// card_fdbe6b410c3e: the consent goes together with the head it was given for.
/// Where it cannot be withdrawn the pull request stays at the head somebody
/// agreed to, which the branch no longer is, so nothing merges.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_auto_merge_that_cannot_be_withdrawn_never_meets_the_new_head() {
    use sea_orm::ConnectionTrait;

    let f = fixture().await;
    f.set_auto_merge().await;
    let agreed_to = f.pr().await.head_sha;
    // An attempt to merge lowers the flag too, and leaves who raised it.
    f.db.execute_unprepared(
        "CREATE TRIGGER consent_outage BEFORE UPDATE ON pull_requests \
         WHEN OLD.auto_merge_enabled_by_id IS NOT NULL \
         AND NEW.auto_merge_enabled_by_id IS NULL \
         BEGIN SELECT RAISE(ABORT, 'storage is unavailable'); END",
    )
    .await
    .unwrap();

    f.push_to_fork("feature", "payload.txt");
    f.settle().await;
    let pr = f.pr().await;
    assert!(pr.auto_merge_enabled, "the fixture withdrew it after all");
    assert_eq!(
        pr.head_sha, agreed_to,
        "the consent given to one head stands beside another"
    );

    f.db.execute_unprepared("DROP TRIGGER consent_outage")
        .await
        .unwrap();
    let head = f.push_to_fork("feature", "more.txt");
    f.settle().await;
    let pr = f.pr().await;
    assert_eq!(pr.head_sha.as_deref(), Some(head.as_str()));
    assert!(!pr.auto_merge_enabled);
    assert_eq!(f.pr_events("auto_merge_disabled").await.len(), 1);
}

/// The same of a place in the merge queue.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_queue_entry_that_cannot_be_canceled_never_meets_the_new_head() {
    use sea_orm::ConnectionTrait;

    let f = fixture().await;
    let repository = rg_db::ops::repo_ops::find_by_id(&f.db, f.repo_id)
        .await
        .unwrap()
        .unwrap();
    let pr = f.pr().await;
    rg_core::pull_request::merge_queue::enqueue(
        &f.db,
        &repository,
        &pr,
        f.alice_id,
        rg_core::pull_request::MergeStrategy::Merge,
        pr.head_sha.as_deref(),
    )
    .await
    .expect("enqueue the fork pull request");
    f.db.execute_unprepared(
        "CREATE TRIGGER consent_outage BEFORE UPDATE ON merge_queue_entries \
         WHEN NEW.status = 'canceled' \
         BEGIN SELECT RAISE(ABORT, 'storage is unavailable'); END",
    )
    .await
    .unwrap();

    f.push_to_fork("feature", "payload.txt");
    f.settle().await;
    assert_eq!(
        f.pr().await.head_sha,
        pr.head_sha,
        "the entry made for one head stands beside another"
    );
}

/// The hooks of a push may come to a branch that somebody else has moved since.
/// Whose head the pull request gets is told by who pushed that commit, not by
/// whose hooks happen to bring it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_late_hook_does_not_vouch_for_the_push_that_came_after_its_own() {
    let f = fixture().await;
    f.set_auto_merge().await;
    let fork_id = f.pr().await.head_repo_id.unwrap();
    let fork = f.bare.parent().unwrap().parent().unwrap();
    let fork = fork.join("mallory/app.git");
    let fork_arg = fork.to_str().unwrap();
    let on_fork = |args: &[&str]| git(&[&["--git-dir", fork_arg], args].concat(), None);
    let old = on_fork(&["rev-parse", "refs/heads/feature"]);
    let next = |parent: &str, message: &str| {
        let tree = on_fork(&["rev-parse", &format!("{parent}^{{tree}}")]);
        let args = [
            "-c",
            "user.name=P",
            "-c",
            "user.email=p@example.test",
            "commit-tree",
            &tree,
            "-p",
            parent,
            "-m",
            message,
        ];
        git(&args, Some(&fork))
    };
    // Alice, who can write to the base, pushes; Mallory right after her.
    let hers = next(&old, "by the maintainer");
    let after = next(&hers, "by the author");
    for (sha, pusher) in [(&hers, f.alice_id), (&after, f.mallory_id)] {
        rg_db::ops::branch_push_ops::record(
            &f.db,
            fork_id,
            "refs/heads/feature",
            sha,
            Some(pusher),
            None,
            None,
        )
        .await
        .unwrap();
        on_fork(&["update-ref", "refs/heads/feature", sha]);
    }

    let update = rg_git::protocol::receive_pack::RefUpdate {
        old_sha: old,
        new_sha: hers,
        refname: "refs/heads/feature".to_string(),
        status: "ok".to_string(),
        message: String::new(),
    };
    f.state
        .post_push_context()
        .run(&f.db, &fork, "mallory", "app", Some(f.alice_id), &[update])
        .await;
    f.settle().await;

    let pr = f.pr().await;
    assert_eq!(pr.head_sha.as_deref(), Some(after.as_str()));
    assert!(
        !pr.auto_merge_enabled,
        "the author's commit is armed on the word of the maintainer's push"
    );
}

/// F33: a push to a fork's branch is an event of the repository its pull
/// request is in. The base's hook hears of it and learns nothing of the fork;
/// the fork's hook is not told about a pull request of another repository.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_push_to_a_fork_is_announced_to_the_repository_of_the_pull_request() {
    use sea_orm::{ActiveModelTrait, Set};

    let f = fixture().await;
    let fork_id = f.pr().await.head_repo_id.unwrap();
    let hook = |repo_id: i64| {
        let now = chrono::Utc::now();
        rg_db::entities::webhook::ActiveModel {
            repo_id: Set(repo_id),
            scope_kind: Set("repo".to_string()),
            scope_id: Set(repo_id),
            // Plain HTTP is refused before anything is sent, and the refusal is
            // recorded with the payload.
            url: Set("http://hooks.example.invalid/".to_string()),
            content_type: Set("json".to_string()),
            secret_encrypted: Set(None),
            active: Set(true),
            events: Set("push,pull_request.synchronize".to_string()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&f.db)
    };
    let base_hook = hook(f.repo_id).await.unwrap().id;
    let fork_hook = hook(fork_id).await.unwrap().id;

    let head = f.push_to_fork("feature", "more.txt");
    f.settle().await;

    // Deliveries run on a tracker of the whole process, which this test may
    // not close. Both hooks have exactly one coming.
    let mut told: Vec<rg_db::entities::webhook_delivery::Model> = Vec::new();
    for _ in 0..600 {
        told = rg_db::entities::webhook_delivery::Entity::find()
            .all(&f.db)
            .await
            .unwrap();
        if told.len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let events = |hook: i64| -> Vec<&str> {
        told.iter()
            .filter(|delivery| delivery.webhook_id == hook)
            .map(|delivery| delivery.event.as_str())
            .collect()
    };
    assert_eq!(events(fork_hook), ["push"], "the fork's hook");
    assert_eq!(
        events(base_hook),
        ["pull_request.synchronize"],
        "the base repository's hook"
    );
    let payload: serde_json::Value = told
        .iter()
        .find(|delivery| delivery.webhook_id == base_hook)
        .and_then(|delivery| delivery.request_payload.as_deref())
        .map(|payload| serde_json::from_str(payload).unwrap())
        .unwrap();
    assert_eq!(
        payload,
        serde_json::json!({
            "event": "pull_request.synchronize",
            "repository": "alice/app",
            "pull_request": { "id": f.pr().await.id, "number": 1 },
            "head_sha": head,
            "branch": "feature",
            "sender": { "id": f.mallory_id, "login": "mallory" },
        }),
        "what the base repository is told about a fork"
    );
}

/// F34: what an external CI reports on the head of a fork's pull request
/// satisfies the rule that names it, and the merge that waited for it happens.
/// It has to be reported to the repository the pull request is in.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_external_ci_report_releases_a_forks_pull_request() {
    let f = fixture().await;
    let protected = f
        .http
        .post(format!(
            "{}/api/v1/repos/alice/app/branches/protection",
            f.base
        ))
        .bearer_auth(&f.alice)
        .json(&serde_json::json!({
            "branch_name": "main", "require_pr": true,
            "require_status_check": true, "required_status_checks": ["jenkins/pipe"],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(protected.status(), 201);
    f.approve_ci().await;
    f.settle().await;
    let enabled = f.set_auto_merge().await;
    assert_eq!(enabled["status"], "pending", "{enabled}");
    let head = f.pr().await.head_sha.unwrap();

    let report = |repo: &str, token: &str, state: &str| {
        let request = f
            .http
            .post(format!(
                "{}/api/v1/repos/{repo}/webhooks/external/ci",
                f.base
            ))
            .bearer_auth(token)
            .json(&serde_json::json!({
                "context": "jenkins/pipe", "state": state, "sha": head,
            }))
            .send();
        async move { request.await.unwrap().status() }
    };

    // Mallory's word in her own fork, and in a repository she cannot write to.
    assert_eq!(report("mallory/app", &f.mallory_pat, "success").await, 200);
    assert_eq!(report("alice/app", &f.mallory_pat, "success").await, 403);
    assert_eq!(report("alice/app", &f.alice, "failure").await, 200);
    f.settle().await;
    f.state
        .evaluate_merges_and_spawn_hooks(f.pr().await.head_repo_id.unwrap(), &head, None)
        .await;
    assert_eq!(f.pr().await.state, "open", "merged without the report");

    assert_eq!(report("alice/app", &f.alice, "success").await, 200);
    f.settle().await;
    assert_eq!(
        f.pr().await.state,
        "merged",
        "the report did not release the merge that waited for it"
    );
}

/// A workflow of a fork runs nothing in the base repository before a maintainer
/// approves the head, also when it only calls another workflow file: there is no
/// job to give a secret to, and none to publish an artifact.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_called_workflow_of_a_fork_waits_for_approval() {
    let f = fixture_with(StateOverrides {
        ci_engine: Some(std::sync::Arc::new(rg_ci::CiEngine::new())),
        ..StateOverrides::default()
    })
    .await;
    let secret = f
        .http
        .put(format!(
            "{}/api/v1/repos/alice/app/actions/secrets/DEPLOY_TOKEN",
            f.base
        ))
        .bearer_auth(&f.alice)
        .json(&serde_json::json!({ "value": "kept-by-alice" }))
        .send()
        .await
        .unwrap();
    assert_eq!(secret.status(), 201);
    let (runner, runner_token) = rg_db::ops::runner_ops::register_runner(
        &f.db, None, f.repo_id, "waiting", "[]", None, None, None,
    )
    .await
    .unwrap();
    let poll = async |seconds: u8| {
        f.http
            .get(format!(
                "{}/api/v1/runners/{}/jobs/poll?timeout={seconds}",
                f.base, runner.id
            ))
            .bearer_auth(&runner_token)
            .header(
                rg_core::ci::RUNNER_PROTOCOL_HEADER,
                rg_core::ci::BUILT_IN_CONDITIONS_PROTOCOL.to_string(),
            )
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
    };
    f.push_files_to_fork(
        "feature",
        &[
            (
                ".gitea/workflows/pr.yml",
                "on: pull_request\njobs:\n  call:\n    uses: ./.gitea/workflows/shared.yml\n",
            ),
            (
                ".gitea/workflows/shared.yml",
                "on: workflow_call\njobs:\n  build:\n    steps:\n      - run: echo building\n        \
                 env:\n          TOKEN: ${{ secrets.DEPLOY_TOKEN }}\n",
            ),
        ],
    );
    f.settle().await;

    let jobs = async || {
        rg_db::ops::pipeline_ops::list_job_ids_by_repo(&f.db, f.repo_id)
            .await
            .unwrap()
    };
    assert_eq!(jobs().await, Vec::<i64>::new());
    let nothing = poll(1).await;
    assert!(!nothing.contains("building"), "{nothing}");

    f.approve_ci().await;
    f.settle().await;
    assert_eq!(jobs().await.len(), 1);
    let job = poll(30).await;
    assert!(job.contains("building"), "{job}");
    assert!(job.contains("kept-by-alice"), "{job}");
}
