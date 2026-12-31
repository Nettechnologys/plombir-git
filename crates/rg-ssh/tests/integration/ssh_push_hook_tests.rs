//! Live SSH coverage for the post-push hooks (card_b4fefeee8abf).
//!
//! The hooks — CI trigger, webhook fan-out, open-PR head-SHA refresh — used to
//! live inside `rg-http`'s Smart-HTTP handler and were reachable from nowhere
//! else, so a push over SSH ran *none* of them: no pipeline for a repo carrying
//! a `.plombir-git-ci.yml`, no `push` webhook, and an open PR left pointing at the
//! commit it was opened on. SSH is the default transport once a key is
//! registered, so half the users had no automation at all and nothing said so.
//!
//! This drives a real `git push` through a live sshd and asserts the effects on
//! the far side of the delivery-tracker drain, the same way the HTTP twin
//! (`rg-http::push_hook_drain_tests`) does.

use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sea_orm::{ActiveValue::NotSet, Set};

use crate::common;

/// One recorded `trigger_pipeline` call: the commit and ref it was fired for.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TriggeredPipeline {
    commit_sha: String,
    ref_name: String,
    trigger_type: String,
}

/// A `CiTrigger` that claims every commit carries CI config and records what it
/// was asked to run. Keeps the test free of `rg-ci` (not a dependency here) while
/// still proving the push path reaches the engine with the right commit.
#[derive(Default)]
struct RecordingCi {
    triggered: Arc<Mutex<Vec<TriggeredPipeline>>>,
}

impl rg_core::ci::CiTrigger for RecordingCi {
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
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<i64>> + Send + 'a>> {
        self.triggered.lock().unwrap().push(TriggeredPipeline {
            commit_sha: params.commit_sha.to_string(),
            ref_name: params.ref_name.to_string(),
            trigger_type: params.trigger_type.to_string(),
        });
        Box::pin(async { Ok(4242) })
    }

    fn resume_pipeline<'a>(
        &'a self,
        _params: rg_core::ci::ResumePipelineParams<'a>,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
    }
}

/// Stand-in for `rg_http::ws::NotificationHub` — the SSH crate can't depend on
/// the HTTP layer, and the seam under test is the `PushNotifier` trait anyway.
#[derive(Default)]
struct RecordingNotifier {
    events: Arc<Mutex<Vec<(i64, String)>>>,
}

impl rg_core::push_hooks::PushNotifier for RecordingNotifier {
    fn notify(&self, user_id: i64, event_type: &str, _data: serde_json::Value) {
        self.events
            .lock()
            .unwrap()
            .push((user_id, event_type.to_string()));
    }

    fn job_log(&self, _job_id: i64, _log: &str, _replaced: bool) {}
}

fn git(args: &[&str], cwd: Option<&Path>) -> String {
    let gateway = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
    let output = gateway.run(args, cwd).unwrap();
    output.ensure_success().unwrap();
    output.stdout_str().trim().to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ssh_push_runs_the_post_push_hooks() {
    let app_dir = tempfile::tempdir().unwrap();
    let db_path = app_dir.path().join("test.db");
    let db = rg_db::connect_with_pool(
        &format!("sqlite://{}?mode=rwc", db_path.display()),
        rg_db::TEST_CONNECT_TIMEOUT_SECS,
        60,
        2,
    )
    .await
    .unwrap();
    rg_db::run_migrations(&db).await.unwrap();

    let user = rg_db::ops::user_ops::create_user(
        &db,
        "hook-owner",
        "hook-owner@example.com",
        "",
        "Hook Owner",
    )
    .await
    .unwrap();
    let repo_root = app_dir.path().join("repos");
    let repo = rg_core::repo::service::create_repo(
        &db,
        user.id,
        "hook-repo",
        None,
        true,
        &repo_root,
        None,
    )
    .await
    .unwrap();

    // An open PR on the branch about to be pushed. Refreshing its head SHA is a
    // pure DB write inside the hook task — no CI engine, no outbound HTTP — so
    // observing it proves the hooks ran, not that something else did.
    let now = chrono::Utc::now();
    let stale_sha = "1111111111111111111111111111111111111111";
    let pr = rg_db::ops::pull_request_ops::create(
        &db,
        rg_db::entities::pull_request::ActiveModel {
            id: NotSet,
            repo_id: Set(repo.id),
            number: Set(1),
            title: Set("hooks must fire over SSH too".to_string()),
            body: Set(None),
            state: Set("open".to_string()),
            is_draft: Set(false),
            auto_merge_enabled: Set(false),
            auto_merge_strategy: Set(None),
            auto_merge_enabled_by_id: Set(None),
            auto_merge_enabled_at: Set(None),
            author_id: Set(user.id),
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
    .expect("seed open PR");

    // ── Client key, registered for the repo owner. ──
    let client_key = app_dir.path().join("client_ed25519");
    let keygen = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&client_key)
        .status()
        .expect("ssh-keygen must be installed for SSH integration tests");
    assert!(keygen.success());
    let public_key = std::fs::read_to_string(client_key.with_extension("pub")).unwrap();
    let public_key = public_key.trim();
    let fingerprint = rg_core::auth::ssh_key::fingerprint_from_openssh(public_key).unwrap();
    rg_db::ops::ssh_key_ops::create(
        &db,
        rg_db::entities::ssh_key::ActiveModel {
            id: NotSet,
            user_id: Set(user.id),
            title: Set("post-push hook test".to_string()),
            public_key: Set(public_key.to_string()),
            fingerprint: Set(fingerprint),
            created_at: Set(chrono::Utc::now()),
            last_used_at: Set(None),
        },
    )
    .await
    .unwrap();

    // ── SSH server, wired with the same hooks the HTTP transport runs. ──
    let triggered = Arc::new(Mutex::new(Vec::new()));
    let events = Arc::new(Mutex::new(Vec::new()));
    let ci_engine = Arc::new(RecordingCi {
        triggered: triggered.clone(),
    });
    let notifier = Arc::new(RecordingNotifier {
        events: events.clone(),
    });
    let delivery_tracker = rg_core::task_tracker::TaskTracker::new();

    let server_config = rg_ssh::SshServerConfig {
        host_key_path: app_dir.path().join("host_ed25519"),
        listen_addr: "127.0.0.1:0".to_string(),
        repo_root: repo_root.clone(),
        db: db.clone(),
        db_write: db.clone(),
        instance_settings: Default::default(),
        git_stream_timeout_secs: 300,
        git_idle_timeout_secs: 30,
        shutdown: None,
        shutdown_grace_secs: 5,
        post_push: Some(Arc::new(rg_core::push_hooks::PostPushContext {
            repo_root: repo_root.clone(),
            docker_enabled: false,
            external_runners: false,
            allow_host_runner: false,
            jwt_secret: Some("test-secret".to_string()),
            encryption_key: Some("test-encryption-key".to_string()),
            smtp_config: None,
            ci_engine,
            external_url: None,
            notifier: Some(notifier),
            delivery_tracker: delivery_tracker.clone(),
            write_pool: None,
            storage_limits: Default::default(),
        })),
        lfs: None,
        storage_limits: Default::default(),
    };
    let server = common::spawn_ssh_server(server_config).await;
    let listen_addr = server.addr().to_string();

    // ── A real commit, pushed over the live SSH transport. ──
    let worktree = tempfile::tempdir().unwrap();
    let worktree_arg = worktree.path().to_string_lossy();
    git(&["init", "--initial-branch=main", &worktree_arg], None);
    git(&["config", "user.name", "SSH Hooks"], Some(worktree.path()));
    git(
        &["config", "user.email", "ssh-hooks@example.com"],
        Some(worktree.path()),
    );
    std::fs::write(worktree.path().join("README.md"), "pushed over SSH\n").unwrap();
    git(&["add", "."], Some(worktree.path()));
    git(
        &["commit", "-m", "commit that must trigger hooks"],
        Some(worktree.path()),
    );
    let pushed_sha = git(&["rev-parse", "HEAD"], Some(worktree.path()));

    let remote = format!("ssh://git@{}/hook-owner/hook-repo.git", listen_addr);
    git(&["remote", "add", "origin", &remote], Some(worktree.path()));
    let ssh_command = format!(
        "ssh -i {} -o IdentitiesOnly=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o BatchMode=yes",
        client_key.display()
    );
    let gateway = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
    let pushed = gateway
        .run_with_env(
            &["push", "origin", "main"],
            Some(worktree.path()),
            &[("GIT_SSH_COMMAND", ssh_command.as_str())],
        )
        .unwrap();
    assert!(pushed.success(), "SSH push failed: {}", pushed.stderr_str());

    // ── The shutdown drain, as `rg_http::run` performs it. ──
    //
    // The hooks are detached; the tracker is what makes "detached" survivable,
    // and awaiting it here is also what makes the assertions deterministic
    // instead of a sleep-and-hope.
    let tracker = &delivery_tracker;
    tracker.close();
    // Hang-guard, not a deadline: untracked work makes `wait()` return
    // instantly (the assertions below are what fail then), while a tight bound
    // would just turn machine load into a red suite.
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
        "a push over SSH must refresh the open PR's head SHA — it is still the \
         pre-push value, so the post-push hooks never ran"
    );

    let triggered = triggered.lock().unwrap().clone();
    assert_eq!(
        triggered,
        vec![
            // The pushed branch heads an open PR, so the push synchronises it
            // and raises the `pull_request` event too (card_074d93bfe327).
            TriggeredPipeline {
                commit_sha: pushed_sha.clone(),
                ref_name: "refs/pull/1/head".to_string(),
                trigger_type: "pull_request".to_string(),
            },
            TriggeredPipeline {
                commit_sha: pushed_sha.clone(),
                ref_name: "refs/heads/main".to_string(),
                trigger_type: "push".to_string(),
            },
        ],
        "a push over SSH into a repo with CI config must trigger exactly one \
         pipeline per event the pushed commit raises"
    );

    let events = events.lock().unwrap().clone();
    assert!(
        events.contains(&(user.id, "ci_triggered".to_string())),
        "the repo owner must get the ci_triggered notification; got {events:?}"
    );
    assert!(
        events.contains(&(user.id, "push".to_string())),
        "the repo owner must get the push notification; got {events:?}"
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

/// The SSH twin of
/// `a_push_that_times_out_while_its_refs_are_written_still_runs_the_hooks` in
/// `rg-http::push_hook_drain_tests` (card_bad1d1a2ca97).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_ssh_push_that_times_out_while_its_refs_are_written_still_runs_the_hooks() {
    const BUDGET_SECS: u64 = 5;

    let triggered = Arc::new(Mutex::new(Vec::new()));
    let ci_engine = Arc::new(RecordingCi {
        triggered: triggered.clone(),
    });
    let tracker = rg_core::task_tracker::TaskTracker::new();
    let delivery_tracker = tracker.clone();
    let fixture = crate::ssh_failure_semantics_tests::fixture_with(move |config| {
        config.git_stream_timeout_secs = BUDGET_SECS;
        config.post_push = Some(Arc::new(rg_core::push_hooks::PostPushContext {
            repo_root: config.repo_root.clone(),
            docker_enabled: false,
            external_runners: false,
            allow_host_runner: false,
            jwt_secret: Some("test-secret".to_string()),
            encryption_key: Some("test-encryption-key".to_string()),
            smtp_config: None,
            ci_engine,
            external_url: None,
            notifier: None,
            delivery_tracker,
            write_pool: None,
            storage_limits: Default::default(),
        }));
    })
    .await;

    let client = tempfile::tempdir().unwrap();
    let client_key = client.path().join("client_ed25519");
    fixture
        .owner_key
        .write_openssh_file(&client_key, russh::keys::ssh_key::LineEnding::LF)
        .unwrap();
    let worktree = client.path().join("worktree");
    std::fs::create_dir(&worktree).unwrap();
    let identity = ["-c", "user.name=Slow", "-c", "user.email=slow@example.com"];
    git(&["init", "--initial-branch=main"], Some(&worktree));
    git(
        &[&identity[..], &["commit", "--allow-empty", "-m", "slow"]].concat(),
        Some(&worktree),
    );
    let pushed_sha = git(&["rev-parse", "HEAD"], Some(&worktree));

    let bare = fixture.repo_root.join("ssh-failure-owner/private-repo.git");
    let held = HeldBranch::hold(&bare, "main");
    let remote = format!(
        "ssh://git@{}/ssh-failure-owner/private-repo.git",
        fixture.server.addr()
    );
    let ssh_command = format!(
        "ssh -F /dev/null -i {} -o IdentitiesOnly=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o BatchMode=yes",
        client_key.display()
    );
    let push = tokio::task::spawn_blocking(move || {
        rg_git::cli_gateway::global_gateway()
            .as_ref()
            .unwrap()
            .run_with_env(
                &["push", &remote, "main", "main:other"],
                Some(&worktree),
                &[("GIT_SSH_COMMAND", ssh_command.as_str())],
            )
            .unwrap()
            .success()
    });
    held.reached().await;
    tokio::time::sleep(Duration::from_secs(BUDGET_SECS + 1)).await;
    held.release();
    branch_reaches(&bare, "main", &pushed_sha).await;
    let told_ok = push.await.unwrap();
    assert!(!told_ok, "the budget did not run out: nothing was tested");

    tracker.close();
    tokio::time::timeout(Duration::from_secs(120), tracker.wait())
        .await
        .expect("delivery tracker drained within timeout");
    let mut triggered = triggered.lock().unwrap().clone();
    triggered.sort_by(|one, other| one.ref_name.cmp(&other.ref_name));
    let expected = ["main", "other"].map(|branch| TriggeredPipeline {
        commit_sha: pushed_sha.clone(),
        ref_name: format!("refs/heads/{branch}"),
        trigger_type: "push".to_string(),
    });
    assert_eq!(
        triggered, expected,
        "the branches moved after the timeout and their hooks never ran"
    );
    fixture.server.abort();
}

/// The `push` webhook names the account behind the key. A deploy key is the
/// repository's, whoever added it, and names nobody.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_push_webhook_names_the_account_behind_the_ssh_key() {
    use rg_core::webhook::service::{self, CreateWebhookRequest};
    use rg_db::entities::branch_push;
    use sea_orm::{ColumnTrait as _, EntityTrait as _, QueryFilter as _};

    let fixture = crate::ssh_failure_semantics_tests::fixture_with(|config| {
        config.post_push = Some(Arc::new(rg_core::push_hooks::PostPushContext {
            repo_root: config.repo_root.clone(),
            docker_enabled: false,
            external_runners: false,
            allow_host_runner: false,
            jwt_secret: Some("test-secret".to_string()),
            encryption_key: Some("test-encryption-key".to_string()),
            smtp_config: None,
            ci_engine: Arc::new(RecordingCi::default()),
            external_url: None,
            notifier: None,
            delivery_tracker: rg_core::task_tracker::TaskTracker::new(),
            write_pool: None,
            storage_limits: Default::default(),
        }));
    })
    .await;
    let db = &fixture.db;
    let repo =
        rg_core::repo::service::find_repo_by_owner_name(db, "ssh-failure-owner", "private-repo")
            .await
            .unwrap()
            .unwrap();

    let client = tempfile::tempdir().unwrap();
    let own_key = client.path().join("own_ed25519");
    fixture
        .owner_key
        .write_openssh_file(&own_key, russh::keys::ssh_key::LineEnding::LF)
        .unwrap();
    let deploy_key = client.path().join("deploy_ed25519");
    let keygen = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&deploy_key)
        .status()
        .expect("ssh-keygen must be installed for SSH integration tests");
    assert!(keygen.success());
    let public_key = std::fs::read_to_string(deploy_key.with_extension("pub")).unwrap();
    let public_key = public_key.trim();
    rg_db::ops::deploy_key_ops::create(
        db,
        rg_db::entities::deploy_key::ActiveModel {
            repo_id: Set(repo.id),
            created_by_id: Set(Some(repo.owner_id)),
            title: Set("robot".to_string()),
            public_key: Set(public_key.to_string()),
            fingerprint: Set(rg_core::auth::ssh_key::fingerprint_from_openssh(public_key).unwrap()),
            read_only: Set(false),
            created_at: Set(chrono::Utc::now()),
            last_used_at: Set(None),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    // Nobody is there to take it: the delivery is written down all the same.
    let hook = service::create_webhook(
        db,
        None,
        repo.id,
        &CreateWebhookRequest {
            url: "https://hooks.example.invalid/push".to_string(),
            content_type: None,
            secret: None,
            active: None,
            events: vec!["push".to_string()],
        },
        "test-encryption-key",
        Default::default(),
    )
    .await
    .unwrap();

    let worktree = client.path().join("worktree");
    std::fs::create_dir(&worktree).unwrap();
    git(&["init", "--initial-branch=main"], Some(&worktree));
    let remote = format!(
        "ssh://git@{}/ssh-failure-owner/private-repo.git",
        fixture.server.addr()
    );
    for (branch, key, sender) in [
        ("by-hand", &own_key, Some("ssh-failure-owner")),
        ("by-robot", &deploy_key, None),
    ] {
        let identity = ["-c", "user.name=Two", "-c", "user.email=two@example.com"];
        git(
            &[&identity[..], &["commit", "--allow-empty", "-m", branch]].concat(),
            Some(&worktree),
        );
        let ssh_command = format!(
            "ssh -F /dev/null -i {} -o IdentitiesOnly=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o BatchMode=yes",
            key.display()
        );
        let refspec = format!("HEAD:refs/heads/{branch}");
        let (cwd, remote) = (worktree.clone(), remote.clone());
        let pushed = tokio::task::spawn_blocking(move || {
            rg_git::cli_gateway::global_gateway()
                .as_ref()
                .unwrap()
                .run_with_env(
                    &["push", &remote, &refspec],
                    Some(&cwd),
                    &[("GIT_SSH_COMMAND", ssh_command.as_str())],
                )
                .unwrap()
        })
        .await
        .unwrap();
        assert!(pushed.success(), "{branch}: {}", pushed.stderr_str());

        let refname = format!("refs/heads/{branch}");
        let recorded = branch_push::Entity::find()
            .filter(branch_push::Column::RefName.eq(&refname))
            .one(db)
            .await
            .unwrap()
            .expect("the push is on record");
        // The key is no account's, and the record says who added it.
        let (pusher, owner) = match sender {
            Some(_) => (Some(repo.owner_id), None),
            None => (None, Some(repo.owner_id)),
        };
        assert_eq!(
            (recorded.pusher_id, recorded.pusher_owner_id),
            (pusher, owner)
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let sent = loop {
            let sent = service::list_deliveries(db, hook.id)
                .await
                .unwrap()
                .into_iter()
                .filter_map(|delivery| delivery.request_payload)
                .map(|body| serde_json::from_str::<serde_json::Value>(&body).unwrap())
                .find(|body| body["ref"] == refname.as_str());
            if let Some(sent) = sent {
                break sent;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "nothing was sent about {branch}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        assert!(sent.get("sender").is_some(), "{branch}: {sent}");
        match sender {
            Some(login) => assert_eq!(sent["sender"]["login"], login, "{branch}: {sent}"),
            None => assert!(sent["sender"].is_null(), "{branch}: {sent}"),
        }
    }
    fixture.server.abort();
}
