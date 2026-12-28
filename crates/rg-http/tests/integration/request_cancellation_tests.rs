//! A client that hangs up must not take the rest of a started operation along.
//!
//! hyper drops a request's future when its connection goes away. A merge and an
//! HTTP push both write refs on a blocking thread, which nothing can drop, and
//! used to run everything they owe that write — the pull request row, the
//! pipeline, the webhooks, the watch notifications — back in the future that is
//! gone. The branch had moved, and no retry would ever run the rest: the merge
//! is no longer open, and `git push` is told `Everything up-to-date` (F76, F77).
//!
//! The cut is made at a known point, not raced for, and nothing in the server
//! knows about it. [`Fixture::cut_once_moved`] holds the operation twice, both
//! times with something the test owns:
//!
//! 1. *At the ref move.* A FIFO stands where the branch's reflog would. gix
//!    writes a ref in the order `<ref>.lock`, reflog, rename, so the operation
//!    stops inside opening the FIFO, with the lock taken and the branch not yet
//!    moved. The lock file is what tells the test it is there.
//! 2. *Right after it.* The test then takes every connection of the database
//!    pool and lets go of the FIFO. The branch moves, and whatever follows
//!    needs a connection: the pull request row and every hook.
//!
//! The request is destroyed while the second hold is on, and only then is the
//! operation let go.
//!
//! A comment, an issue or a grant moves no ref, and what follows it — the
//! webhook, the people it mentions, the row of the audit log — was lost just the
//! same (card_1087254d08d2). [`Fixture::cut_once_written`] is for those: it takes
//! the request forward one step at a time and drops it at the first one after
//! which the database holds what was asked for.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Request};
use sea_orm::{ColumnTrait as _, EntityTrait as _, QueryFilter as _, TransactionTrait as _};
use tower::ServiceExt as _;

use crate::common::{
    build_test_app_state, register_full, setup_test_db_with_connections, wait_for_listener,
};

/// The size of the pool, which [`Fixture::hold_database`] has to take whole.
const DATABASE_CONNECTIONS: u32 = 2;

/// How long any one step may take before the test says which one did not happen.
const STEP: Duration = Duration::from_secs(60);

type Triggered = (String, String, String);

/// Claims every commit has a config and records what it was asked to run.
#[derive(Default)]
struct RecordingCiEngine {
    triggered: Mutex<Vec<Triggered>>,
    /// Set for the merge queue: without a config it merges an entry on the pass
    /// that enqueued it, instead of waiting for a merge-group pipeline.
    no_config: AtomicBool,
}

impl rg_core::ci::CiTrigger for RecordingCiEngine {
    fn has_ci_config(&self, _repo_path: &Path, _commit_sha: &str) -> bool {
        !self.no_config.load(Ordering::SeqCst)
    }

    fn has_workflow_for_event(&self, _query: rg_core::ci::WorkflowEventQuery<'_>) -> bool {
        true
    }

    fn trigger_pipeline<'a>(
        &'a self,
        params: rg_core::ci::TriggerPipelineParams<'a>,
    ) -> std::pin::Pin<Box<dyn Future<Output = anyhow::Result<i64>> + Send + 'a>> {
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
    ) -> std::pin::Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>> {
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

/// A branch whose next move stops just before it happens.
struct HeldBranch {
    reflog: PathBuf,
    lock: PathBuf,
    /// The end that lets the writer through. Kept open for the writer's sake: a
    /// FIFO without a reader answers its write with `EPIPE`.
    released: Option<std::fs::File>,
}

impl HeldBranch {
    fn new(bare: &Path, branch: &str) -> Self {
        // A bare repository keeps no reflog unless told to, and gix writes none
        // without somebody to sign it.
        git(&["config", "core.logAllRefUpdates", "true"], Some(bare));
        git(&["config", "user.name", "Cancellation Test"], Some(bare));
        git(
            &["config", "user.email", "cancellation@example.invalid"],
            Some(bare),
        );
        let heads = bare.join("logs/refs/heads");
        std::fs::create_dir_all(&heads).unwrap();
        let reflog = heads.join(branch);
        let made = std::process::Command::new("mkfifo")
            .arg(&reflog)
            .status()
            .expect("run mkfifo");
        assert!(made.success(), "mkfifo {}", reflog.display());
        Self {
            reflog,
            lock: bare.join("refs/heads").join(format!("{branch}.lock")),
            released: None,
        }
    }

    /// Whether the operation has the ref locked, which with the FIFO in place is
    /// as far as it gets.
    fn is_reached(&self) -> bool {
        self.lock.exists()
    }

    /// Let the branch move.
    fn release(&mut self) {
        if self.released.is_some() {
            return;
        }
        // Read *and* write: opening only the read end would wait for a writer.
        self.released = Some(
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&self.reflog)
                .expect("open the reflog FIFO"),
        );
        // Gone at once, so that nobody who opens the reflog later waits on it. A
        // writer already in `open` has its end; one that is not finds no file
        // and creates an ordinary one.
        std::fs::remove_file(&self.reflog).expect("remove the reflog FIFO");
    }
}

impl Drop for HeldBranch {
    /// A failed test must not leave a blocking thread in `open`: the runtime
    /// waits for it forever, and the failure would read as a hang.
    fn drop(&mut self) {
        if !std::thread::panicking() {
            return;
        }
        if self.released.is_none() {
            if let Ok(reader) = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&self.reflog)
            {
                drop(std::fs::remove_file(&self.reflog));
                self.released = Some(reader);
            }
        }
        // The writer may still be on its way to the write.
        std::mem::forget(self.released.take());
    }
}

struct Fixture {
    db: rg_db::DatabaseConnection,
    state: rg_http::AppState,
    ci: Arc<RecordingCiEngine>,
    base: String,
    owner_token: String,
    watcher_id: i64,
    bare: PathBuf,
    webhook_id: i64,
    server: tokio::task::JoinHandle<()>,
}

impl Fixture {
    /// `cutter/work` with `main` and `feature`, a `push` webhook, and a second
    /// account watching the repository.
    async fn new() -> Self {
        let (db, dir) = setup_test_db_with_connections(DATABASE_CONNECTIONS).await;
        let repo_root = dir.path().join("repos");
        std::fs::create_dir_all(&repo_root).unwrap();
        let ci = Arc::new(RecordingCiEngine::default());
        let mut state = build_test_app_state(db.clone(), repo_root.clone());
        state.ci_engine = ci.clone();

        let app = rg_http::create_router_for_test(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let server = tokio::spawn(async move {
            let _dir = dir;
            axum::serve(listener, app).await.unwrap();
        });
        wait_for_listener(&addr).await;
        let base = format!("http://{addr}");

        let (owner_token, _) = register_full(&base, "cutter", "cutter@example.com").await;
        let repo_id = crate::common::create_repo(&base, &owner_token, "work").await;
        let (watcher_token, watcher_id) =
            register_full(&base, "onlooker", "onlooker@example.com").await;
        let watched = reqwest::Client::new()
            .put(format!("{base}/api/v1/repos/cutter/work/watch"))
            .bearer_auth(&watcher_token)
            .json(&serde_json::json!({"state": "watching"}))
            .send()
            .await
            .unwrap();
        assert_eq!(watched.status(), 200, "{}", watched.text().await.unwrap());

        let bare = repo_root.join("cutter/work.git");
        seed_branches(&bare);

        // Unresolvable on purpose: a failed POST is still a delivery row, and
        // the row is what says the fan-out ran.
        let webhook = rg_core::webhook::service::create_webhook(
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

        Self {
            db,
            state,
            ci,
            base,
            owner_token,
            watcher_id,
            bare,
            webhook_id: webhook.id,
            server,
        }
    }

    fn tip(&self, branch: &str) -> String {
        git(
            &["rev-parse", &format!("refs/heads/{branch}")],
            Some(&self.bare),
        )
    }

    async fn open_pull_request(&self) {
        let opened = reqwest::Client::new()
            .post(format!("{}/api/v1/repos/cutter/work/pulls", self.base))
            .bearer_auth(&self.owner_token)
            .json(&serde_json::json!({"title": "cut me", "head": "feature", "base": "main"}))
            .send()
            .await
            .unwrap();
        assert_eq!(opened.status(), 201, "{}", opened.text().await.unwrap());
        self.drain().await;
        self.ci.triggered.lock().unwrap().clear();
    }

    fn api_request(&self, method: &str, path: &str, body: serde_json::Value) -> Request<Body> {
        self.api_request_of(&self.owner_token, method, path, body)
    }

    fn api_request_of(
        &self,
        token: &str,
        method: &str,
        path: &str,
        body: serde_json::Value,
    ) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(format!("/api/v1/repos/cutter/work/{path}"))
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    /// Send a request of the owner that has to succeed, and return its answer.
    async fn done(&self, method: &str, path: &str, body: serde_json::Value) -> serde_json::Value {
        let answer = rg_http::create_router_for_test(self.state.clone())
            .oneshot(self.api_request(method, path, body))
            .await
            .unwrap();
        let status = answer.status();
        let answer = axum::body::to_bytes(answer.into_body(), 1024 * 1024)
            .await
            .unwrap();
        assert!(
            status.is_success(),
            "{method} {path}: {status} {}",
            String::from_utf8_lossy(&answer)
        );
        serde_json::from_slice(&answer).unwrap_or_default()
    }

    /// Take the whole connection pool: until the result is dropped, nobody else
    /// reads or writes the database.
    async fn hold_database(&self) -> Vec<sea_orm::DatabaseTransaction> {
        let mut held = Vec::new();
        for _ in 0..DATABASE_CONNECTIONS {
            held.push(
                tokio::time::timeout(STEP, self.db.begin())
                    .await
                    .expect("the operation holds a connection across the ref move")
                    .expect("take a database connection"),
            );
        }
        held
    }

    /// Send `request` and hang up when `branch` has moved off `before` and
    /// nothing that follows from it has happened yet. See the module comment for
    /// the two holds that make this a point rather than a race.
    async fn cut_once_moved(&self, request: Request<Body>, branch: &str, before: &str) {
        let mut held = HeldBranch::new(&self.bare, branch);
        let mut response =
            Box::pin(rg_http::create_router_for_test(self.state.clone()).oneshot(request));

        // The request is polled up to here and never again, so whatever happens
        // after this point is not its doing. It cannot answer earlier either:
        // the operation it waits for is held.
        let mut tick = tokio::time::interval(Duration::from_millis(1));
        tokio::time::timeout(
            STEP,
            std::future::poll_fn(|context| {
                if held.is_reached() {
                    return Poll::Ready(());
                }
                if let Poll::Ready(answer) = response.as_mut().poll(context) {
                    panic!(
                        "answered {} without moving {branch}",
                        answer.unwrap().status()
                    );
                }
                while tick.poll_tick(context).is_ready() {}
                Poll::Pending
            }),
        )
        .await
        .expect("the request never came to move the branch");
        assert_eq!(self.tip(branch), before, "the branch moved past its hold");

        let database = self.hold_database().await;
        held.release();
        tokio::time::timeout(STEP, async {
            while self.tip(branch) == before {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the released branch did not move");

        // What hyper does to the request of a connection that is gone.
        drop(response);
        assert!(
            self.ci.triggered.lock().unwrap().is_empty(),
            "a hook ran before the client was gone, so the cut proves nothing"
        );
        // Only now may the operation go on.
        for connection in database {
            connection
                .rollback()
                .await
                .expect("give the connection back");
        }
    }

    /// Send `request` and hang up as soon as `written` says that what it asks for
    /// is in the database.
    async fn cut_once_written(&self, request: Request<Body>, written: impl AsyncFn() -> bool) {
        let mut response =
            Box::pin(rg_http::create_router_for_test(self.state.clone()).oneshot(request));
        let cut = async {
            loop {
                // Nobody else polls the request, so it stands still while the
                // database is looked at.
                let step =
                    std::future::poll_fn(|context| Poll::Ready(response.as_mut().poll(context)));
                if let Poll::Ready(answer) = step.await {
                    let status = answer.unwrap().status();
                    assert!(status.is_success(), "the request was refused: {status}");
                    return;
                }
                if written().await {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        tokio::time::timeout(STEP, cut)
            .await
            .expect("the request never wrote what it was asked for");
        drop(response);
    }

    /// Why `onlooker` was told of something, of every notification that says so.
    async fn reasons_the_watcher_was_told(&self) -> Vec<String> {
        self.reasons_told(self.watcher_id).await
    }

    async fn reasons_told(&self, user_id: i64) -> Vec<String> {
        rg_db::ops::notification_ops::list_notifications_paginated(&self.db, user_id, false, 0, 100)
            .await
            .expect("list the watcher's notifications")
            .0
            .into_iter()
            .filter_map(|notification| notification.reason)
            .collect()
    }

    /// How many rows of the audit log say `action`.
    async fn audited(&self, action: &str) -> usize {
        rg_db::entities::audit_log::Entity::find()
            .filter(rg_db::entities::audit_log::Column::Action.eq(action))
            .all(&self.db)
            .await
            .expect("read the audit log")
            .len()
    }

    /// Subscribe a webhook to `event`.
    async fn webhook_on(&self, event: &str) -> i64 {
        let repo_id = self.repo_id().await;
        rg_core::webhook::service::create_webhook(
            &self.db,
            None,
            repo_id,
            &rg_core::webhook::service::CreateWebhookRequest {
                url: "https://hooks.example.invalid/plombir-git".to_string(),
                content_type: None,
                secret: None,
                active: Some(true),
                events: vec![event.to_string()],
            },
            crate::common::TEST_ENCRYPTION_KEY,
            rg_core::webhook::transport::WebhookTransportPolicy::default(),
        )
        .await
        .expect("register a webhook")
        .id
    }

    async fn deliveries(&self, webhook_id: i64) -> usize {
        rg_core::webhook::service::list_deliveries(&self.db, webhook_id)
            .await
            .expect("list webhook deliveries")
            .len()
    }

    async fn repo_id(&self) -> i64 {
        rg_core::repo::service::find_repo_by_owner_name(&self.db, "cutter", "work")
            .await
            .expect("look the repository up")
            .expect("the repository exists")
            .id
    }

    async fn owner_id(&self) -> i64 {
        rg_db::entities::user::Entity::find()
            .filter(rg_db::entities::user::Column::Username.eq("cutter"))
            .one(&self.db)
            .await
            .expect("read the owner")
            .expect("the owner is there")
            .id
    }

    /// A runner that is about to leave, and a pipeline of the pull request's branch
    /// for it: its id, its token, the pipeline and the one stage of that.
    async fn leaving_runner(&self) -> (i64, String, i64, i64) {
        use rg_db::ops::pipeline_ops;

        let repo_id = self.repo_id().await;
        let (runner, token) = rg_db::ops::runner_ops::register_runner(
            &self.db, None, repo_id, "leaving", "[]", None, None, None,
        )
        .await
        .expect("register a runner");
        let pipeline = pipeline_ops::create_pipeline(
            &self.db,
            repo_id,
            &self.tip("feature"),
            "refs/heads/feature",
            "push",
            None,
        )
        .await
        .expect("create a pipeline");
        let stage = pipeline_ops::create_stage(&self.db, pipeline.id, "test", 0)
            .await
            .expect("create a stage");
        (runner.id, token, pipeline.id, stage.id)
    }

    async fn job(&self, stage_id: i64, name: &str) -> i64 {
        rg_db::ops::pipeline_ops::create_job(
            &self.db, stage_id, name, "true", None, None, None, None, None, None, false, None,
            None, None,
        )
        .await
        .expect("create a job")
        .id
    }

    /// A job that `runner_id` was given and has begun.
    async fn begun_job(&self, stage_id: i64, runner_id: i64) -> i64 {
        use rg_db::ops::pipeline_ops;

        let id = self.job(stage_id, "deploy").await;
        assert!(pipeline_ops::assign_job(&self.db, id, runner_id)
            .await
            .unwrap());
        let assigned = pipeline_ops::get_job(&self.db, id).await.unwrap().unwrap();
        let now = chrono::Utc::now().naive_utc();
        assert!(pipeline_ops::start_runner_job(&self.db, &assigned, now)
            .await
            .unwrap());
        id
    }

    /// The pipeline has failed: the webhook was told once, and so was the author of
    /// the pull request.
    async fn assert_failure_announced(&self, what: &str, pipeline_id: i64, webhook: i64) {
        self.drain().await;
        let pipeline = rg_db::ops::pipeline_ops::get_pipeline(&self.db, pipeline_id)
            .await
            .expect("read the pipeline")
            .expect("the pipeline is there");
        assert_eq!(pipeline.status, "failed", "{what}");
        assert_eq!(self.deliveries(webhook).await, 1, "{what}");
        let author = self.owner_id().await;
        assert_eq!(self.reasons_told(author).await, ["ci_failed"], "{what}");
    }

    /// The shutdown drain of `rg_http::run`: whatever is not on the tracker is
    /// what a stop would sever, so it is not waited for here either.
    async fn drain(&self) {
        let tracker = &self.state.delivery_tracker;
        tracker.close();
        tokio::time::timeout(Duration::from_secs(120), tracker.wait())
            .await
            .expect("the delivery tracker drains");
        tracker.reopen();
        // Notifications and most webhooks go through the tracker of the process,
        // which in the server is the same one. Another test of this binary may
        // be using it, so it is watched and not closed.
        let process = rg_core::task_tracker::delivery_tracker();
        tokio::time::timeout(Duration::from_secs(120), async {
            while !process.is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the delivery tracker of the process drains");
    }

    /// The pipeline a moved `main` owes, and everything
    /// [`Self::assert_followers_were_told`] looks for.
    async fn assert_push_automation_ran(&self, before: &str, after: &str) {
        let triggered: Vec<Triggered> = self
            .ci
            .triggered
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, ref_name, _)| ref_name == "refs/heads/main")
            .cloned()
            .collect();
        assert_eq!(
            triggered,
            vec![(
                after.to_string(),
                "refs/heads/main".to_string(),
                "push".to_string()
            )],
            "the moved branch owes exactly one pipeline"
        );
        self.assert_followers_were_told(before, after).await;
    }

    /// The webhook and the watch notification a moved `main` owes.
    async fn assert_followers_were_told(&self, before: &str, after: &str) {
        self.assert_followers_of_branch_were_told("refs/heads/main", before, after)
            .await;
    }

    async fn assert_followers_of_branch_were_told(
        &self,
        ref_name: &str,
        before: &str,
        after: &str,
    ) {
        let deliveries = rg_core::webhook::service::list_deliveries(&self.db, self.webhook_id)
            .await
            .expect("list webhook deliveries");
        let payloads: Vec<serde_json::Value> = deliveries
            .iter()
            .filter(|delivery| delivery.event == "push")
            .map(|delivery| {
                serde_json::from_str::<serde_json::Value>(
                    delivery.request_payload.as_deref().unwrap_or("null"),
                )
                .expect("delivery payload is JSON")
            })
            .filter(|payload| payload["ref"] == ref_name)
            .collect();
        assert_eq!(payloads.len(), 1, "the moved branch owes one push webhook");
        assert_eq!(payloads[0]["before"], before);
        assert_eq!(payloads[0]["after"], after);
        let notified = rg_db::ops::notification_ops::list_notifications_paginated(
            &self.db,
            self.watcher_id,
            false,
            0,
            100,
        )
        .await
        .expect("list the watcher's notifications")
        .0;
        assert!(
            notified
                .iter()
                .any(|notification| notification.event_type == "push"),
            "the watcher was not told of the push: {:?}",
            notified
                .iter()
                .map(|notification| notification.event_type.as_str())
                .collect::<Vec<_>>()
        );
    }

    async fn pull_request(&self) -> rg_db::entities::pull_request::Model {
        rg_core::pull_request::get_pr(&self.db, self.repo_id().await, 1)
            .await
            .expect("load the pull request")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

fn seed_branches(bare: &Path) {
    let worktree = tempfile::tempdir().unwrap();
    let path = worktree.path();
    git(
        &["init", "--initial-branch=main", &path.to_string_lossy()],
        None,
    );
    git(&["config", "user.name", "Cancellation Test"], Some(path));
    git(
        &["config", "user.email", "cancellation@example.invalid"],
        Some(path),
    );
    commit(path, "README.md", "base");
    git(
        &["remote", "add", "origin", &bare.to_string_lossy()],
        Some(path),
    );
    git(&["push", "origin", "main"], Some(path));
    git(&["checkout", "-b", "feature"], Some(path));
    commit(path, "feature.txt", "feature work");
    git(&["push", "origin", "feature"], Some(path));
}

/// A push of `old..new` to `main` whose objects are already in the repository,
/// so the pack is the empty one.
fn push_body(old: &str, new: &str) -> Vec<u8> {
    let command = format!("{old} {new} refs/heads/main\0report-status\n");
    // So much of it that it is not kept in memory.
    let padding = format!("0035shallow {old}\n").repeat(2000);
    let mut body = format!("{padding}{:04x}{command}0000", command.len() + 4).into_bytes();
    body.extend_from_slice(b"PACK\0\0\0\x02\0\0\0\0");
    body.extend_from_slice(
        gix::ObjectId::from_hex(b"029d08823bd8a8eab510ad6ac75c823cfd3ed31e")
            .unwrap()
            .as_slice(),
    );
    body
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_merge_outlives_the_client_that_asked_for_it() {
    let fixture = Fixture::new().await;
    fixture.open_pull_request().await;
    let before = fixture.tip("main");

    let request = fixture.api_request(
        "POST",
        "pulls/1/merge",
        serde_json::json!({"strategy": "merge", "delete_head_branch": true}),
    );
    fixture.cut_once_moved(request, "main", &before).await;
    fixture.drain().await;

    let after = fixture.tip("main");
    let pull_request = fixture.pull_request().await;
    assert_eq!(
        pull_request.state, "merged",
        "the branch holds the merge and the pull request does not say so"
    );
    assert_eq!(
        pull_request.merge_commit_sha.as_deref(),
        Some(after.as_str())
    );
    fixture.assert_push_automation_ran(&before, &after).await;
    assert!(
        git(&["for-each-ref", "refs/heads/feature"], Some(&fixture.bare)).is_empty(),
        "the head branch the client asked to delete with the merge is still there"
    );
}

/// Switching auto-merge on for a pull request that already meets its conditions
/// is a merge, and owes the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_merge_made_by_enabling_auto_merge_outlives_its_client() {
    let fixture = Fixture::new().await;
    fixture.open_pull_request().await;
    let before = fixture.tip("main");

    let request = fixture.api_request(
        "PUT",
        "pulls/1/auto-merge",
        serde_json::json!({"strategy": "merge"}),
    );
    fixture.cut_once_moved(request, "main", &before).await;
    fixture.drain().await;

    let after = fixture.tip("main");
    assert_eq!(fixture.pull_request().await.state, "merged");
    fixture.assert_push_automation_ran(&before, &after).await;
}

/// The approval a pull request waited for merges it, and owes the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_merge_made_by_an_approval_outlives_the_reviewer() {
    let fixture = Fixture::new().await;
    let (reviewer, reviewer_id) =
        register_full(&fixture.base, "approver", "approver@example.com").await;
    fixture
        .done(
            "POST",
            "collaborators",
            serde_json::json!({"username": "approver", "permission": "write"}),
        )
        .await;
    fixture
        .done(
            "POST",
            "branches/protection",
            serde_json::json!({
                "branch_name": "main",
                "require_pr": true,
                "require_approval": true,
                "require_status_check": false,
                "allow_force_push": false,
            }),
        )
        .await;
    fixture.open_pull_request().await;
    let waiting = fixture
        .done(
            "PUT",
            "pulls/1/auto-merge",
            serde_json::json!({"strategy": "merge"}),
        )
        .await;
    fixture.drain().await;
    fixture.ci.triggered.lock().unwrap().clear();
    let pull_request = fixture.pull_request().await;
    assert_eq!(
        pull_request.state, "open",
        "fixture: the approval must be what is missing: {waiting}"
    );
    let before = fixture.tip("main");

    let request = fixture.api_request_of(
        &reviewer,
        "POST",
        "pulls/1/reviews",
        serde_json::json!({
            "action": "approve",
            "body": "fine",
            "commit_id": pull_request.head_sha,
        }),
    );
    fixture.cut_once_moved(request, "main", &before).await;
    fixture.drain().await;

    let after = fixture.tip("main");
    let pull_request = fixture.pull_request().await;
    assert_eq!(pull_request.state, "merged");
    assert_eq!(
        pull_request.merge_commit_sha.as_deref(),
        Some(after.as_str())
    );
    fixture.assert_push_automation_ran(&before, &after).await;
    let reviews = rg_db::ops::pr_review_ops::list_by_pr(&fixture.db, pull_request.id)
        .await
        .expect("list the reviews");
    assert_eq!(
        reviews
            .iter()
            .map(|review| (review.reviewer_id, review.action.as_str()))
            .collect::<Vec<_>>(),
        vec![(reviewer_id, "approve")]
    );
}

/// An applied suggestion is a commit on the head branch, and owes what a push of
/// it would. Both ways to apply one are the same operation.
async fn assert_applied_suggestion_outlives_its_client(together: bool) {
    let fixture = Fixture::new().await;
    fixture.open_pull_request().await;
    let before = fixture.tip("feature");
    let comment = fixture
        .done(
            "POST",
            "pulls/1/comments",
            serde_json::json!({
                "path": "feature.txt", "line": 1, "side": "RIGHT",
                "body": "like this", "suggestion": "feature, but better",
                "commit_id": before,
            }),
        )
        .await;
    fixture.drain().await;
    fixture.ci.triggered.lock().unwrap().clear();
    let comment_id = comment["id"].as_i64().expect("a comment");

    let request = if together {
        fixture.api_request(
            "POST",
            "pulls/1/suggestions/apply",
            serde_json::json!({"comment_ids": [comment_id]}),
        )
    } else {
        fixture.api_request(
            "POST",
            &format!("pulls/1/comments/{comment_id}/suggestion/apply"),
            serde_json::json!({}),
        )
    };
    fixture.cut_once_moved(request, "feature", &before).await;
    fixture.drain().await;

    let after = fixture.tip("feature");
    assert_eq!(
        fixture.pull_request().await.head_sha.as_deref(),
        Some(after.as_str()),
        "the branch holds the commit and the pull request does not know it"
    );
    let comment = rg_db::ops::review_comment_ops::find_by_id(&fixture.db, comment_id)
        .await
        .expect("read the comment")
        .expect("the comment is there");
    assert!(
        comment.suggestion_applied_at.is_some(),
        "the suggestion is applied and the page still offers to apply it"
    );
    let pipelines = fixture
        .ci
        .triggered
        .lock()
        .unwrap()
        .iter()
        .filter(|(sha, ref_name, trigger)| {
            *sha == after && ref_name == "refs/heads/feature" && trigger == "push"
        })
        .count();
    assert_eq!(pipelines, 1, "the new commit owes exactly one pipeline");
    fixture
        .assert_followers_of_branch_were_told("refs/heads/feature", &before, &after)
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_applied_suggestion_outlives_the_client_that_applied_it() {
    assert_applied_suggestion_outlives_its_client(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn suggestions_applied_together_outlive_the_client_that_applied_them() {
    assert_applied_suggestion_outlives_its_client(true).await;
}

/// Enqueueing runs the queue, so it merges as well.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_merge_made_by_enqueueing_outlives_its_client() {
    let fixture = Fixture::new().await;
    fixture.open_pull_request().await;
    fixture.ci.no_config.store(true, Ordering::SeqCst);
    let before = fixture.tip("main");

    let request = fixture.api_request(
        "PUT",
        "pulls/1/merge-queue",
        serde_json::json!({"strategy": "merge"}),
    );
    fixture.cut_once_moved(request, "main", &before).await;
    fixture.drain().await;

    let after = fixture.tip("main");
    assert_eq!(fixture.pull_request().await.state, "merged");
    fixture.assert_followers_were_told(&before, &after).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_http_push_outlives_the_client_that_sent_it() {
    let fixture = Fixture::new().await;
    let before = fixture.tip("main");
    // `feature` is one commit ahead of `main`: a fast-forward whose objects the
    // repository already has.
    let after = fixture.tip("feature");
    assert_eq!(
        git(&["rev-parse", &format!("{after}^")], Some(&fixture.bare)),
        before,
        "fixture: the push must be a fast-forward"
    );

    let request = Request::builder()
        .method("POST")
        .uri("/git/cutter/work.git/git-receive-pack")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {}", fixture.owner_token),
        )
        .header(
            header::CONTENT_TYPE,
            "application/x-git-receive-pack-request",
        )
        .body(Body::from(push_body(&before, &after)))
        .unwrap();
    fixture.cut_once_moved(request, "main", &before).await;
    fixture.drain().await;

    assert_eq!(fixture.tip("main"), after);
    fixture.assert_push_automation_ran(&before, &after).await;
    let staging = rg_core::staging::StagingArea::GitRequests.path_in(&fixture.state.repo_root);
    assert_eq!(
        std::fs::read_dir(staging).unwrap().count(),
        0,
        "the finished push left its staged body behind"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_mention_in_an_issue_comment_outlives_the_client_that_wrote_it() {
    let fixture = Fixture::new().await;
    fixture
        .done("POST", "issues", serde_json::json!({"title": "cut me"}))
        .await;
    fixture.drain().await;

    let request = fixture.api_request(
        "POST",
        "issues/1/comments",
        serde_json::json!({"body": "@onlooker have a look"}),
    );
    fixture
        .cut_once_written(request, async || {
            !rg_db::entities::issue_comment::Entity::find()
                .all(&fixture.db)
                .await
                .expect("read the comments")
                .is_empty()
        })
        .await;
    fixture.drain().await;

    assert_eq!(fixture.reasons_the_watcher_was_told().await, ["mention"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_an_opened_or_changed_issue_owes_outlives_its_client() {
    let fixture = Fixture::new().await;
    let title = async || {
        rg_db::entities::issue::Entity::find()
            .one(&fixture.db)
            .await
            .expect("read the issue")
            .map(|issue| issue.title)
    };

    let request = fixture.api_request(
        "POST",
        "issues",
        serde_json::json!({"title": "cut me", "body": "@onlooker have a look"}),
    );
    fixture
        .cut_once_written(request, async || title().await.is_some())
        .await;
    fixture.drain().await;
    assert_eq!(fixture.reasons_the_watcher_was_told().await, ["mention"]);

    // One row per thread: being assigned rewrites the one that is there.
    let request = fixture.api_request(
        "PATCH",
        "issues/1",
        serde_json::json!({"title": "cut me again", "assignee": "onlooker"}),
    );
    fixture
        .cut_once_written(request, async || {
            title().await.as_deref() == Some("cut me again")
        })
        .await;
    fixture.drain().await;
    assert_eq!(fixture.reasons_the_watcher_was_told().await, ["assigned"]);
}

/// The bot of a pull request is asked for its next round by a line comment too.
/// It has no profile here, so what it does is refuse — and say so in the audit
/// log, which is where the test looks.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_bot_mentioned_in_a_line_comment_hears_of_it_without_the_client() {
    let mut fixture = Fixture::new().await;
    fixture.state.agents_enabled = true;
    let created = reqwest::Client::new()
        .post(format!("{}/api/v1/users/bots", fixture.base))
        .bearer_auth(&fixture.owner_token)
        .json(&serde_json::json!({"username": "helper", "display_name": "Helper"}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 201, "{}", created.text().await.unwrap());
    fixture
        .done(
            "POST",
            "collaborators",
            serde_json::json!({"username": "helper", "permission": "write"}),
        )
        .await;
    git(
        &["branch", "agent/helper/1-fix", "feature"],
        Some(&fixture.bare),
    );
    fixture
        .done(
            "POST",
            "pulls",
            serde_json::json!({"title": "cut me", "head": "agent/helper/1-fix", "base": "main"}),
        )
        .await;
    let bot = rg_db::ops::user_ops::find_by_username(&fixture.db, "helper")
        .await
        .expect("look the bot up")
        .expect("the bot exists");
    rg_db::entities::pull_request::Entity::update_many()
        .col_expr(
            rg_db::entities::pull_request::Column::AuthorId,
            sea_orm::sea_query::Expr::value(bot.id),
        )
        .exec(&fixture.db)
        .await
        .expect("make the pull request the bot's");
    fixture.drain().await;

    let request = fixture.api_request(
        "POST",
        "pulls/1/comments",
        serde_json::json!({
            "path": "feature.txt", "line": 1, "side": "RIGHT",
            "body": "@helper this line is wrong",
        }),
    );
    fixture
        .cut_once_written(request, async || {
            !rg_db::entities::review_comment::Entity::find()
                .all(&fixture.db)
                .await
                .expect("read the comments")
                .is_empty()
        })
        .await;
    fixture.drain().await;

    assert_eq!(fixture.audited("agent.run_refused").await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn closing_a_pull_request_is_on_its_timeline_whether_or_not_the_client_stays() {
    let fixture = Fixture::new().await;
    fixture.open_pull_request().await;

    let request = fixture.api_request("PATCH", "pulls/1", serde_json::json!({"state": "closed"}));
    fixture
        .cut_once_written(request, async || {
            fixture.pull_request().await.state == "closed"
        })
        .await;
    fixture.drain().await;

    let pull_request = fixture.pull_request().await;
    let events = rg_db::ops::pr_event_ops::list_by_pr(&fixture.db, pull_request.id)
        .await
        .expect("read the timeline");
    assert!(
        events
            .iter()
            .any(|event| event.event_type == "pull_request_closed"),
        "{events:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wiki_page_is_announced_after_its_author_has_left() {
    let fixture = Fixture::new().await;
    let webhook = fixture.webhook_on("wiki.created").await;

    let request = fixture.api_request(
        "POST",
        "wiki",
        serde_json::json!({"title": "Home", "content": "hello"}),
    );
    fixture
        .cut_once_written(request, async || {
            !rg_db::entities::wiki_page::Entity::find()
                .all(&fixture.db)
                .await
                .expect("read the wiki")
                .is_empty()
        })
        .await;
    fixture.drain().await;

    assert_eq!(fixture.deliveries(webhook).await, 1);
}

/// A runner that is restarted right after its last job reported it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_finished_pipeline_is_announced_after_its_runner_has_left() {
    use rg_db::ops::pipeline_ops;

    let fixture = Fixture::new().await;
    let webhook = fixture.webhook_on("ci.status").await;
    let repo_id = fixture.repo_id().await;
    let (runner, runner_token) = rg_db::ops::runner_ops::register_runner(
        &fixture.db,
        None,
        repo_id,
        "leaving",
        "[]",
        None,
        None,
        None,
    )
    .await
    .expect("register a runner");
    let pipeline = pipeline_ops::create_pipeline(
        &fixture.db,
        repo_id,
        &fixture.tip("feature"),
        "refs/heads/feature",
        "push",
        None,
    )
    .await
    .expect("create a pipeline");
    let stage = pipeline_ops::create_stage(&fixture.db, pipeline.id, "test", 0)
        .await
        .expect("create a stage");
    let job = pipeline_ops::create_job(
        &fixture.db,
        stage.id,
        "test",
        "true",
        None,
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
    .expect("create a job");
    pipeline_ops::assign_job(&fixture.db, job.id, runner.id)
        .await
        .expect("assign the job");

    let request = Request::builder()
        .method("POST")
        .uri(format!(
            "/api/v1/runners/{}/jobs/{}/finish",
            runner.id, job.id
        ))
        .header(header::AUTHORIZATION, format!("Bearer {runner_token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"status":"success","exit_code":0}"#))
        .unwrap();
    fixture
        .cut_once_written(request, async || {
            pipeline_ops::get_pipeline(&fixture.db, pipeline.id)
                .await
                .expect("read the pipeline")
                .is_some_and(|pipeline| pipeline.status == "success")
        })
        .await;
    fixture.drain().await;

    assert_eq!(fixture.deliveries(webhook).await, 1);
}

/// What the poll of a runner ends by itself.
#[derive(Clone, Copy, Debug)]
enum EndedByAPoll {
    /// A job that would put more of another one's outputs into a step than a runner
    /// of this protocol can say no to.
    ReadsTooMuch,
    /// A job the runner began and does not have any more.
    Lost,
}

impl EndedByAPoll {
    const ALL: [Self; 2] = [Self::ReadsTooMuch, Self::Lost];

    /// A pipeline of the open pull request that the next poll will end, and that poll.
    async fn waits_in(self, fixture: &Fixture) -> (i64, impl Fn() -> Request<Body>) {
        use rg_db::entities::pipeline_job;
        use sea_orm::sea_query::Expr;

        let db = &fixture.db;
        let (runner_id, token, pipeline_id, stage_id) = fixture.leaving_runner().await;
        let change = async |id: i64, columns: &[(pipeline_job::Column, sea_orm::Value)]| {
            let mut update = pipeline_job::Entity::update_many();
            for (column, value) in columns {
                update = update.col_expr(*column, Expr::value(value.clone()));
            }
            update
                .filter(pipeline_job::Column::Id.eq(id))
                .exec(db)
                .await
                .expect("change a job");
        };
        let protocol = match self {
            Self::ReadsTooMuch => {
                let outputs = serde_json::json!({ "big": "x".repeat(1_000_000) });
                change(
                    fixture.job(stage_id, "first").await,
                    &[
                        (pipeline_job::Column::Status, "success".into()),
                        (pipeline_job::Column::Outputs, outputs.to_string().into()),
                    ],
                )
                .await;
                let script = format!(": {}", "${{ needs.first.outputs.big }}".repeat(20));
                let steps = serde_json::json!([{ "name": "Use", "run": script }]);
                let context = serde_json::json!({ "secrets": [], "needs": { "first": "first" } });
                change(
                    fixture.job(stage_id, "second").await,
                    &[
                        (pipeline_job::Column::Steps, steps.to_string().into()),
                        (pipeline_job::Column::JobContext, context.to_string().into()),
                    ],
                )
                .await;
                "9"
            }
            Self::Lost => {
                let id = fixture.begun_job(stage_id, runner_id).await;
                let then = chrono::Utc::now().naive_utc() - chrono::Duration::minutes(5);
                change(id, &[(pipeline_job::Column::UpdatedAt, then.into())]).await;
                "10"
            }
        };
        let poll = move || {
            Request::builder()
                .uri(format!("/api/v1/runners/{runner_id}/jobs/poll?timeout=5"))
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header("x-plombir-git-runner-protocol", protocol)
                .header("x-plombir-git-runner-jobs", "none")
                .body(Body::empty())
                .unwrap()
        };
        (pipeline_id, poll)
    }
}

/// card_86454d687dcf: a poll is a read, and no other request of the runner tells
/// anybody of a job that a poll has ended.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pipeline_ended_by_a_poll_is_announced_after_its_runner_has_left() {
    for case in EndedByAPoll::ALL {
        let fixture = Fixture::new().await;
        fixture.open_pull_request().await;
        let webhook = fixture.webhook_on("ci.status").await;
        let (pipeline_id, poll) = case.waits_in(&fixture).await;
        fixture
            .cut_once_written(poll(), async || {
                rg_db::ops::pipeline_ops::get_pipeline(&fixture.db, pipeline_id)
                    .await
                    .expect("read the pipeline")
                    .is_some_and(|pipeline| pipeline.status == "failed")
            })
            .await;
        fixture
            .assert_failure_announced(&format!("{case:?}"), pipeline_id, webhook)
            .await;
    }
}

/// A runner that stops, or is removed, takes its running job with it, and the
/// request that says so is the only one that will be made about it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pipeline_that_ended_with_its_runner_is_announced_after_the_client_has_left() {
    for (method, path) in [
        ("POST", "/api/v1/runners/{id}/deregister"),
        ("DELETE", "/api/v1/admin/runners/{id}"),
    ] {
        let fixture = Fixture::new().await;
        fixture.open_pull_request().await;
        let webhook = fixture.webhook_on("ci.status").await;
        let (runner_id, runner_token, pipeline_id, stage_id) = fixture.leaving_runner().await;
        fixture.begun_job(stage_id, runner_id).await;
        let token = if method == "DELETE" {
            let owner = fixture.owner_id().await;
            rg_db::ops::user_ops::update_by_id(&fixture.db, owner, None, None, Some(true), None)
                .await
                .unwrap()
                .unwrap();
            &fixture.owner_token
        } else {
            &runner_token
        };
        let request = Request::builder()
            .method(method)
            .uri(path.replace("{id}", &runner_id.to_string()))
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        fixture
            .cut_once_written(request, async || {
                rg_db::ops::pipeline_ops::get_pipeline(&fixture.db, pipeline_id)
                    .await
                    .expect("read the pipeline")
                    .is_some_and(|pipeline| pipeline.status == "failed")
            })
            .await;
        fixture
            .assert_failure_announced(path, pipeline_id, webhook)
            .await;
        if method == "DELETE" {
            assert_eq!(fixture.audited("admin.delete_runner").await, 1);
        }
    }
}

/// Both polls find the job, and one of them ends it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pipeline_two_polls_would_end_is_announced_once() {
    for case in EndedByAPoll::ALL {
        let fixture = Fixture::new().await;
        fixture.open_pull_request().await;
        let webhook = fixture.webhook_on("ci.status").await;
        let (pipeline_id, poll) = case.waits_in(&fixture).await;
        let ask = || rg_http::create_router_for_test(fixture.state.clone()).oneshot(poll());
        let (one, other) = tokio::join!(ask(), ask());
        for answer in [one.unwrap(), other.unwrap()] {
            assert_eq!(answer.status(), 204, "{case:?}");
        }
        fixture
            .assert_failure_announced(&format!("{case:?}"), pipeline_id, webhook)
            .await;
    }
}

/// Whoever hangs up in time must not change who may do what, or delete what
/// somebody wrote, without a trace.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_audit_log_does_not_depend_on_the_client_staying() {
    let fixture = Fixture::new().await;

    let request = fixture.api_request(
        "POST",
        "collaborators",
        serde_json::json!({"username": "onlooker", "permission": "write"}),
    );
    fixture
        .cut_once_written(request, async || {
            !rg_db::entities::repo_collaborator::Entity::find()
                .all(&fixture.db)
                .await
                .expect("read the collaborators")
                .is_empty()
        })
        .await;
    fixture.drain().await;
    assert_eq!(fixture.audited("repo.add_collaborator").await, 1);

    // This one names its actor only after the comment is gone.
    fixture
        .done("POST", "issues", serde_json::json!({"title": "cut me"}))
        .await;
    let comment = fixture
        .done(
            "POST",
            "issues/1/comments",
            serde_json::json!({"body": "gone in a moment"}),
        )
        .await;
    fixture.drain().await;
    let request = fixture.api_request(
        "DELETE",
        &format!("issues/comments/{}", comment["id"]),
        serde_json::json!({}),
    );
    fixture
        .cut_once_written(request, async || {
            rg_db::entities::issue_comment::Entity::find()
                .all(&fixture.db)
                .await
                .expect("read the comments")
                .is_empty()
        })
        .await;
    fixture.drain().await;
    let written = rg_db::entities::audit_log::Entity::find()
        .filter(rg_db::entities::audit_log::Column::Action.eq("issue_comment.delete"))
        .all(&fixture.db)
        .await
        .expect("read the audit log");
    assert_eq!(written.len(), 1);
    assert_eq!(written[0].username.as_deref(), Some("cutter"));
}

/// An upload that stops half way leaves nothing: neither the part that arrived
/// nor a record of the file.
#[tokio::test]
async fn a_file_whose_upload_was_cut_leaves_nothing_behind() {
    use rg_core::staging::StagingArea;
    use tokio::io::AsyncWriteExt as _;

    let (base, db, repo_root) = crate::common::spawn_test_app_with_db_and_repo_root().await;
    let (token, _) = register_full(&base, "cutter", "cutter@example.com").await;
    crate::common::create_initialised_repo(&base, &token, "work").await;
    let (_, issue) = crate::common::create_issue(&base, &token, "cutter", "work", "An issue").await;
    let release: serde_json::Value = reqwest::Client::new()
        .post(format!("{base}/api/v1/repos/cutter/work/releases"))
        .bearer_auth(&token)
        .json(&serde_json::json!({ "tag_name": "v1", "title": "First" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let release = release["id"].as_i64().expect("release id");
    let form = "--cut\r\nContent-Disposition: form-data; name=\"attachment\"; \
                filename=\"notes.txt\"\r\n\r\n";

    for (area, path, headers, before) in [
        (
            StagingArea::ReleaseUploads,
            format!("releases/{release}/assets"),
            "Content-Type: application/octet-stream\r\nX-Asset-Filename: tool.bin",
            "",
        ),
        (
            StagingArea::Attachments,
            format!("issues/{issue}/assets"),
            "Content-Type: multipart/form-data; boundary=cut",
            form,
        ),
    ] {
        let staging = area.path_in(&repo_root);
        let staged = || -> Vec<u64> {
            std::fs::read_dir(&staging).map_or_else(
                |_| Vec::new(),
                |files| {
                    files
                        .map(|file| file.unwrap().metadata().map_or(0, |file| file.len()))
                        .collect()
                },
            )
        };
        let until = async |what: &str, reached: &dyn Fn(&[u64]) -> bool| {
            let started = std::time::Instant::now();
            while !reached(&staged()) {
                assert!(started.elapsed() < STEP, "{path}: {what}: {:?}", staged());
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let mut client = tokio::net::TcpStream::connect(base.trim_start_matches("http://"))
            .await
            .unwrap();
        let head = format!(
            "POST /api/v1/repos/cutter/work/{path} HTTP/1.1\r\nHost: localhost\r\n\
             Authorization: Bearer {token}\r\n{headers}\r\nContent-Length: 1000000\r\n\r\n\
             {before}"
        );
        client.write_all(head.as_bytes()).await.unwrap();
        client.write_all(&[b'x'; 100_000]).await.unwrap();
        until("nothing of it was kept", &|files| {
            files.iter().any(|length| *length > 0)
        })
        .await;
        drop(client);
        until("the part that arrived stayed", &<[u64]>::is_empty).await;
    }
    assert_eq!(
        rg_db::ops::release_ops::count_assets(&db, release)
            .await
            .unwrap(),
        0
    );
}
