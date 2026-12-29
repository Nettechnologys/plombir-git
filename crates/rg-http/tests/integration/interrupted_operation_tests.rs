//! Deleting and moving a repository, and deleting the account or organization
//! it belongs to, cut at every point they can be cut at.
//!
//! Both change two stores that share no transaction: the bytes are renamed, the
//! row is written, the rest is cleaned up. Whatever stops in between leaves a
//! repository that answers `500`, or bytes under a name they no longer own
//! (F48, F49, F72); an account that stops in between is claimed for good, with a
//! name nobody can use again (F41). Two things stop it, and each has its own answer:
//!
//! - *the client hangs up* — the operation is not the request's to lose, so it
//!   runs to its end all the same;
//! - *the process dies* — a recovery pass finishes what the journal recorded,
//!   and it is the database that says which way.
//!
//! And a third does not stop it at all: an operation that only takes long is not
//! a dead one, and recovery on another server must not touch it.
//!
//! The cut is not raced for. Every step of these operations that leaves the
//! process goes through the blob store, so [`HeldStorage`] stops the operation
//! right before its N-th storage call, and a sweep over N covers every state an
//! interruption can leave.

use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Request};
use futures::future::BoxFuture;
use rg_core::blob_storage::{
    BlobKey, BlobMetadata, BlobStorage, BlobStorageError, LocalBlobStorage, Result,
};
use rg_core::deletion_recovery::{self, RecoveryReport, StagedBytes};
use sea_orm::{
    ActiveModelTrait as _, ColumnTrait as _, ConnectionTrait as _, EntityTrait as _,
    PaginatorTrait as _, QueryFilter as _, Set, Statement, TransactionTrait as _,
};
use tokio::sync::Notify;
use tower::ServiceExt as _;

use crate::common::{
    build_test_app_state_with, create_initialised_repo, register_full, setup_test_db,
    wait_for_listener, StateOverrides,
};

/// How long any one step may take before the test says which one did not happen.
const STEP: Duration = Duration::from_secs(60);

/// The first call is the journal entry, before which nothing has moved.
const FIRST_CALL_AFTER_THE_JOURNAL: usize = 2;

/// Fewer calls than this and the sweep is not looking at the operation it was
/// written for.
const FEWEST_CALLS: usize = 6;

const OWNER: &str = "cutter";

/// One planned stop: right before the `remaining`-th call, counted from here.
struct Hold {
    remaining: usize,
    reached: Arc<Notify>,
    released: Arc<Notify>,
    /// The call the operation was stopped at, for the failure message.
    call: Arc<Mutex<String>>,
}

/// A blob store that stops its caller right before a chosen changing call.
struct HeldStorage {
    inner: LocalBlobStorage,
    hold: Mutex<Option<Hold>>,
    /// Stop right after answering whether this key exists.
    hold_after_look: Mutex<Option<(BlobKey, Hold)>>,
    /// Fail every move whose destination begins with this.
    refused_destination: Mutex<Option<&'static str>>,
    /// Fail to delete every key that begins with this.
    refused_deletion: Mutex<Option<&'static str>>,
}

/// The test's end of an armed [`Hold`].
struct Held {
    reached: Arc<Notify>,
    released: Arc<Notify>,
    call: Arc<Mutex<String>>,
}

impl Held {
    fn call(&self) -> String {
        self.call.lock().unwrap().clone()
    }
}

/// The two ends of one planned stop.
fn plan_a_stop(nth_call: usize) -> (Hold, Held) {
    let held = Held {
        reached: Arc::new(Notify::new()),
        released: Arc::new(Notify::new()),
        call: Arc::new(Mutex::new(String::new())),
    };
    let hold = Hold {
        remaining: nth_call,
        reached: held.reached.clone(),
        released: held.released.clone(),
        call: held.call.clone(),
    };
    (hold, held)
}

impl HeldStorage {
    fn arm(&self, nth_call: usize) -> Held {
        let (hold, held) = plan_a_stop(nth_call);
        *self.hold.lock().unwrap() = Some(hold);
        held
    }

    fn arm_after_look(&self, key: BlobKey) -> Held {
        let (hold, held) = plan_a_stop(1);
        *self.hold_after_look.lock().unwrap() = Some((key, hold));
        held
    }

    fn refuse_moves_to(&self, destination: Option<&'static str>) {
        *self.refused_destination.lock().unwrap() = destination;
    }

    fn refuse_deletions_of(&self, key: Option<&'static str>) {
        *self.refused_deletion.lock().unwrap() = key;
    }

    fn refuse_if_told_to(&self, key: &BlobKey) -> Result<()> {
        let refused = *self.refused_deletion.lock().unwrap();
        if refused.is_some_and(|refused| key.as_str().starts_with(refused)) {
            return Err(BlobStorageError::io(
                "blob",
                key.as_str(),
                std::io::Error::other("injected deletion failure"),
            ));
        }
        Ok(())
    }

    fn disarm(&self) {
        *self.hold.lock().unwrap() = None;
    }

    async fn before(&self, call: &str, key: &BlobKey) {
        let released = {
            let mut hold = self.hold.lock().unwrap();
            let Some(armed) = hold.as_mut() else {
                return;
            };
            armed.remaining -= 1;
            if armed.remaining > 0 {
                return;
            }
            *armed.call.lock().unwrap() = format!("{call} {key}");
            armed.reached.notify_one();
            let released = armed.released.clone();
            *hold = None;
            released
        };
        released.notified().await;
    }
}

impl BlobStorage for HeldStorage {
    fn backend_name(&self) -> &'static str {
        self.inner.backend_name()
    }

    fn put<'a>(&'a self, key: &'a BlobKey, data: &'a [u8]) -> BoxFuture<'a, Result<BlobMetadata>> {
        Box::pin(async move {
            self.before("put", key).await;
            self.inner.put(key, data).await
        })
    }

    fn put_file<'a>(
        &'a self,
        key: &'a BlobKey,
        source: &'a std::path::Path,
    ) -> BoxFuture<'a, Result<BlobMetadata>> {
        self.inner.put_file(key, source)
    }

    fn get<'a>(&'a self, key: &'a BlobKey) -> BoxFuture<'a, Result<Vec<u8>>> {
        self.inner.get(key)
    }

    fn metadata<'a>(&'a self, key: &'a BlobKey) -> BoxFuture<'a, Result<BlobMetadata>> {
        self.inner.metadata(key)
    }

    fn exists<'a>(&'a self, key: &'a BlobKey) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async move {
            let found = self.inner.exists(key).await;
            let hold = self
                .hold_after_look
                .lock()
                .unwrap()
                .take_if(|(awaited, _)| *awaited == *key);
            if let Some((_, hold)) = hold {
                hold.reached.notify_one();
                hold.released.notified().await;
            }
            found
        })
    }

    fn delete<'a>(&'a self, key: &'a BlobKey) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async move {
            self.before("delete", key).await;
            self.refuse_if_told_to(key)?;
            self.inner.delete(key).await
        })
    }

    fn list<'a>(&'a self, prefix: Option<&'a BlobKey>) -> BoxFuture<'a, Result<Vec<BlobMetadata>>> {
        self.inner.list(prefix)
    }

    fn move_prefix<'a>(
        &'a self,
        source: &'a BlobKey,
        destination: &'a BlobKey,
    ) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async move {
            self.before("move", source).await;
            let refused = *self.refused_destination.lock().unwrap();
            if refused.is_some_and(|refused| destination.as_str().starts_with(refused)) {
                return Err(BlobStorageError::io(
                    "blob prefix",
                    destination.as_str(),
                    std::io::Error::other("injected move failure"),
                ));
            }
            self.inner.move_prefix(source, destination).await
        })
    }

    fn delete_prefix<'a>(&'a self, prefix: &'a BlobKey) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async move {
            self.before("delete prefix", prefix).await;
            self.refuse_if_told_to(prefix)?;
            self.inner.delete_prefix(prefix).await
        })
    }

    fn local_path(&self, key: &BlobKey) -> Option<PathBuf> {
        self.inner.local_path(key)
    }
}

struct Fixture {
    state: rg_http::AppState,
    storage: Arc<HeldStorage>,
    base: String,
    token: String,
}

impl Fixture {
    async fn new() -> Self {
        let (db, dir) = setup_test_db().await;
        let repo_root = dir.path().join("repos");
        std::fs::create_dir_all(&repo_root).unwrap();
        let storage = Arc::new(HeldStorage {
            inner: LocalBlobStorage::new(repo_root.clone()),
            hold: Mutex::new(None),
            hold_after_look: Mutex::new(None),
            refused_destination: Mutex::new(None),
            refused_deletion: Mutex::new(None),
        });
        let state = build_test_app_state_with(
            db,
            repo_root,
            StateOverrides {
                blob_storage: Some(storage.clone()),
                ..Default::default()
            },
        );
        let app = rg_http::create_router_for_test(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            let _dir = dir;
            axum::serve(listener, app).await.unwrap();
        });
        wait_for_listener(&addr).await;
        let base = format!("http://{addr}");
        let (token, _) = register_full(&base, OWNER, "cutter@example.com").await;
        Self {
            state,
            storage,
            base,
            token,
        }
    }

    /// `cutter/<name>` with a commit and one stored package file.
    async fn repository(&self, name: &str) -> i64 {
        let id = create_initialised_repo(&self.base, &self.token, name).await;
        self.state
            .blob_storage
            .put(&package_key(OWNER, name), b"package bytes")
            .await
            .expect("store a package file");
        id
    }

    fn git_dir(&self, owner: &str, name: &str) -> PathBuf {
        self.state.repo_root.join(format!("{owner}/{name}.git"))
    }

    async fn is_live(&self, repo_id: i64) -> bool {
        rg_db::ops::repo_ops::find_by_id(&self.state.db, repo_id)
            .await
            .expect("read the repository row")
            .is_some()
    }

    /// Wait for the server to have purged the repositories of a deleted account.
    async fn purged_in_background(&self) {
        let purged = async {
            while !rg_db::ops::repository_purge_ops::pending(&self.state.db)
                .await
                .expect("list the repositories to purge")
                .is_empty()
            {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(30), purged)
            .await
            .expect("the repositories of a deleted account are still to be purged");
    }

    async fn package_is_at(&self, owner: &str, name: &str) -> bool {
        self.state
            .blob_storage
            .exists(&package_key(owner, name))
            .await
            .expect("look the package file up")
    }

    async fn status(&self, method: reqwest::Method, path: &str, body: serde_json::Value) -> u16 {
        reqwest::Client::new()
            .request(method, format!("{}/api/v1/{path}", self.base))
            .bearer_auth(&self.token)
            .json(&body)
            .send()
            .await
            .expect("send the request")
            .status()
            .as_u16()
    }

    async fn branches(&self, owner: &str, name: &str) -> u16 {
        reqwest::Client::new()
            .get(format!(
                "{}/api/v1/repos/{owner}/{name}/branches",
                self.base
            ))
            .bearer_auth(&self.token)
            .send()
            .await
            .expect("list the branches")
            .status()
            .as_u16()
    }

    fn request(&self, method: &str, path: &str, body: serde_json::Value) -> Request<Body> {
        self.request_as(&self.token, method, path, body)
    }

    fn request_as(
        &self,
        token: &str,
        method: &str,
        path: &str,
        body: serde_json::Value,
    ) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(format!("/api/v1/{path}"))
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    /// Send `request`, hang up right before its `nth_call`, and let whatever is
    /// left of the operation run out. Names the call it was cut at, or nothing
    /// once the operation makes fewer calls than that.
    async fn cut(&self, request: Request<Body>, nth_call: usize) -> Option<String> {
        let held = self.storage.arm(nth_call);
        // What hyper does to the request of a connection that is gone is drop
        // its future, which is what leaving this block does.
        let answered = {
            let response = rg_http::create_router_for_test(self.state.clone()).oneshot(request);
            tokio::select! {
                answer = response => Some(answer.unwrap().status()),
                () = held.reached.notified() => None,
                () = tokio::time::sleep(STEP) => panic!("the operation neither answered nor came to call {nth_call}"),
            }
        };
        held.released.notify_one();
        self.drain().await;
        self.storage.disarm();
        match answered {
            None => Some(held.call()),
            Some(status) => {
                assert!(status.is_success(), "the uncut operation answered {status}");
                None
            }
        }
    }

    /// Run `operation` and stop it dead right before its `nth_call`, the way a
    /// `SIGKILL` does: nothing after that point runs. Then start up again.
    async fn kill<T: Send + 'static>(
        &self,
        operation: impl Future<Output = anyhow::Result<T>> + Send + 'static,
        nth_call: usize,
    ) -> Option<(String, RecoveryReport)> {
        let call = self.kill_only(operation, nth_call).await?;
        Some((call, self.recover().await))
    }

    async fn kill_only<T: Send + 'static>(
        &self,
        operation: impl Future<Output = anyhow::Result<T>> + Send + 'static,
        nth_call: usize,
    ) -> Option<String> {
        let held = self.storage.arm(nth_call);
        let mut task = tokio::spawn(operation);
        let finished = tokio::select! {
            result = &mut task => {
                result.expect("the operation panicked").expect("the uncut operation failed");
                true
            }
            () = held.reached.notified() => false,
            () = tokio::time::sleep(STEP) => panic!("the operation neither finished nor came to call {nth_call}"),
        };
        self.storage.disarm();
        if finished {
            return None;
        }
        task.abort();
        assert!(task.await.is_err_and(|error| error.is_cancelled()));
        Some(held.call())
    }

    /// The startup pass, over entries that need not age first.
    async fn recover(&self) -> RecoveryReport {
        deletion_recovery::recover_interrupted_storage_at(
            &self.state.db,
            &self.state.repo_root,
            Duration::ZERO,
        )
        .await
    }

    /// The shutdown drain of `rg_http::run`: what is not on the tracker is what
    /// a stop would sever, so it is not waited for here either.
    async fn drain(&self) {
        let tracker = &self.state.delivery_tracker;
        tracker.close();
        tokio::time::timeout(STEP, tracker.wait())
            .await
            .expect("the delivery tracker drains");
        tracker.reopen();
    }

    async fn assert_journal_is_empty(&self, at: &str) {
        let open = deletion_recovery::journalled_deletion_ids(&deletion_recovery::journal_at(
            &self.state.repo_root,
        ))
        .await
        .expect("read the journal");
        assert!(open.is_empty(), "{at}: the journal still holds {open:?}");
    }

    /// What `plombir-git list-tombstones` prints for this instance.
    async fn tombstones(&self) -> Vec<String> {
        rg_core::deletion_inventory::inventory(&self.state.repo_root)
            .await
            .expect("inventory the storage root")
            .tombstones
            .into_iter()
            .map(|tombstone| tombstone.staged_at.display().to_string())
            .collect()
    }

    /// The operation behind the route that deletes `repo`.
    fn deletion(
        &self,
        repo: rg_db::entities::repository::Model,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static {
        let state = self.state.clone();
        async move {
            let audit = asked_for_by(&state, OWNER, "repo.delete", "repo", repo.id).await;
            rg_core::repo::service::delete_repo_with_audit(
                &state.db,
                &state.repo_root,
                state.blob_storage.as_ref(),
                state.oci_storage.as_ref(),
                &repo,
                &audit,
                None,
            )
            .await
        }
    }

    /// Who the audit log says did `action` to `resource_id`, once for each time
    /// it says so.
    async fn audited(&self, action: &str, resource_id: i64) -> Vec<Option<String>> {
        use rg_db::entities::audit_log;
        use sea_orm::{ColumnTrait as _, EntityTrait as _, QueryFilter as _};
        audit_log::Entity::find()
            .filter(audit_log::Column::Action.eq(action))
            .filter(audit_log::Column::ResourceId.eq(resource_id))
            .all(&self.state.db)
            .await
            .expect("read the audit log")
            .into_iter()
            .map(|event| event.username)
            .collect()
    }

    /// The accounts and organizations it is kept for who asked to delete them.
    fn requests_kept(&self) -> Vec<String> {
        let Ok(files) = std::fs::read_dir(self.state.repo_root.join("_deleted/requests")) else {
            return Vec::new();
        };
        files
            .map(|file| file.unwrap().file_name().into_string().unwrap())
            .collect()
    }

    /// Send `request` and answer with its status.
    async fn answer(&self, request: Request<Body>) -> axum::http::StatusCode {
        rg_http::create_router_for_test(self.state.clone())
            .oneshot(request)
            .await
            .unwrap()
            .status()
    }

    async fn row(&self, repo_id: i64) -> rg_db::entities::repository::Model {
        rg_db::ops::repo_ops::find_by_id(&self.state.db, repo_id)
            .await
            .expect("read the repository row")
            .expect("the repository row")
    }

    /// Deleted means deleted: nothing under the live names, and the name can be
    /// taken again.
    async fn assert_deleted(&self, repo_id: i64, name: &str, at: &str) {
        assert!(
            !self.is_live(repo_id).await,
            "{at}: the deletion stopped half way and the repository is still listed, with its \
             directory {}",
            if self.git_dir(OWNER, name).exists() {
                "in place"
            } else {
                "moved aside, so every read of it answers 500"
            }
        );
        assert!(
            !self.git_dir(OWNER, name).exists(),
            "{at}: the deleted repository's directory is back at its live path"
        );
        assert!(
            !self.package_is_at(OWNER, name).await,
            "{at}: the deleted repository's packages are back in the live namespace"
        );
        assert_eq!(
            self.status(
                reqwest::Method::POST,
                "repos",
                serde_json::json!({ "name": name })
            )
            .await,
            201,
            "{at}: the name of a deleted repository cannot be used again"
        );
    }
}

/// What a route passes on for the audit log when `login` asks it for a deletion.
async fn asked_for_by(
    state: &rg_http::AppState,
    login: &str,
    action: &str,
    resource_type: &str,
    resource_id: i64,
) -> rg_core::audit::AuditEvent {
    let account = rg_db::ops::user_ops::find_by_username(&state.db, login)
        .await
        .unwrap()
        .expect("the account that asks");
    let actor = rg_core::audit::AuditActor::resolve(&state.db, account.id)
        .await
        .expect("name the account that asks");
    rg_core::audit::AuditEvent::new(
        &actor,
        action,
        Some(resource_type),
        Some(resource_id),
        None,
        None,
        None,
    )
}

fn package_key(owner: &str, name: &str) -> BlobKey {
    BlobKey::from_segments([
        "packages",
        owner,
        name,
        "generic",
        "demo",
        "1.0.0",
        "objects",
        "one",
        "package.bin",
    ])
    .unwrap()
}

/// F49, the half a client causes: whatever call the deletion had come to, it
/// ends deleted.
#[tokio::test]
async fn a_repository_deletion_outlives_its_client() {
    let fixture = Fixture::new().await;
    for nth_call in FIRST_CALL_AFTER_THE_JOURNAL.. {
        let name = format!("r{nth_call}");
        let repo_id = fixture.repository(&name).await;
        let request = fixture.request(
            "DELETE",
            &format!("repos/{OWNER}/{name}"),
            serde_json::json!({}),
        );
        let Some(call) = fixture.cut(request, nth_call).await else {
            assert!(nth_call > FEWEST_CALLS, "only {nth_call} calls were seen");
            break;
        };
        let at = format!("cut before call {nth_call} ({call})");
        fixture.assert_deleted(repo_id, &name, &at).await;
        fixture.assert_journal_is_empty(&at).await;
        assert_eq!(fixture.tombstones().await, Vec::<String>::new(), "{at}");
    }
}

/// F49, the half only a dead process causes. The row decides: while it lives
/// the repository comes back whole, and once it is gone nothing of the
/// repository returns to a live path.
#[tokio::test]
async fn a_repository_deletion_killed_at_any_call_is_settled_by_the_next_start() {
    let fixture = Fixture::new().await;
    let (mut undone, mut finished) = (0, 0);
    for nth_call in FIRST_CALL_AFTER_THE_JOURNAL.. {
        let name = format!("r{nth_call}");
        let repo_id = fixture.repository(&name).await;
        let deletion = fixture.deletion(fixture.row(repo_id).await);
        let Some((call, report)) = fixture.kill(deletion, nth_call).await else {
            assert!(nth_call > FEWEST_CALLS, "only {nth_call} calls were seen");
            assert_eq!(
                fixture.audited("repo.delete", repo_id).await,
                [Some(OWNER.to_string())],
                "a process that died right after the deletion left no trace of it"
            );
            break;
        };
        let at = format!("killed before call {nth_call} ({call}), recovered as {report:?}");
        let is_live = fixture.is_live(repo_id).await;
        let expected = if is_live {
            vec![]
        } else {
            vec![Some(OWNER.to_string())]
        };
        assert_eq!(
            fixture.audited("repo.delete", repo_id).await,
            expected,
            "{at}: the audit log and the repository (listed: {is_live}) tell two stories"
        );
        if is_live {
            undone += 1;
            assert_eq!(fixture.branches(OWNER, &name).await, 200, "{at}");
            assert!(fixture.package_is_at(OWNER, &name).await, "{at}");
        } else {
            finished += 1;
            fixture.assert_deleted(repo_id, &name, &at).await;
        }
        fixture.assert_journal_is_empty(&at).await;
    }
    assert!(
        undone > 0 && finished > 0,
        "the sweep has to see both sides of the commit: {undone} undone, {finished} finished"
    );
}

/// The kill between the commit and the marker that records it. The bytes of the
/// deleted repository are kept, out of the way and where an operator is told to
/// look: a row that is absent is weaker evidence than a marker that says the
/// deletion committed, and what it is evidence for cannot be taken back.
#[tokio::test]
async fn a_deletion_killed_before_its_marker_leaves_its_bytes_as_a_listed_tombstone() {
    let fixture = Fixture::new().await;
    let (repo_id, name) = fixture.kill_before_the_marker().await;

    let report = fixture.recover().await;

    let tombstones = fixture.tombstones().await;
    assert!(
        tombstones
            .iter()
            .any(|path| path.contains(&format!("{name}.git.deleted-{repo_id}-"))),
        "list-tombstones does not show the deleted repository ({report:?}): {tombstones:?}"
    );
    assert_eq!(
        report,
        RecoveryReport {
            tombstoned: 1,
            ..RecoveryReport::default()
        }
    );
    fixture
        .assert_deleted(repo_id, &name, "killed before the marker")
        .await;
    assert_eq!(
        fixture.recover().await,
        RecoveryReport::default(),
        "the next start found the same deletion again"
    );
}

/// The commit owes the database two more things, and a run that died there paid
/// neither: the source of a deleted repository leaves the code index, and the
/// repository it was forked from stops counting it.
#[tokio::test]
async fn a_deletion_finished_by_the_next_start_clears_the_index_and_the_fork_count() {
    let fixture = Fixture::new().await;
    let origin_id = fixture.repository("origin").await;
    let (repo_id, _) = fixture.kill_before_the_marker().await;
    let db = &fixture.state.db;
    db.execute_unprepared(&format!(
        "UPDATE repositories SET origin_repo_id = {origin_id} WHERE id = {repo_id};
         UPDATE repositories SET forks_count = 1 WHERE id = {origin_id};
         INSERT INTO code_fts(repo_id, file_path, file_name, content, language)
         VALUES ({repo_id}, 'secret.rs', 'secret.rs', 'deleted source', 'Rust')"
    ))
    .await
    .expect("make the deleted repository an indexed fork");

    let report = fixture.recover().await;

    assert_eq!(
        fixture.row(origin_id).await.forks_count,
        0,
        "a deleted fork is still counted: {report:?}"
    );
    let indexed = db
        .query_one_raw(Statement::from_string(
            db.get_database_backend(),
            format!("SELECT COUNT(*) AS files FROM code_fts WHERE repo_id = {repo_id}"),
        ))
        .await
        .expect("read the code index")
        .expect("a count")
        .try_get::<i64>("", "files")
        .expect("a number");
    assert_eq!(
        indexed, 0,
        "the deleted source is still indexed: {report:?}"
    );
}

/// A database that cannot say whether the repository lives decides nothing: no
/// byte moves, and the entry waits for a start that can ask.
#[tokio::test]
async fn a_deletion_the_database_cannot_answer_for_is_left_as_it_is() {
    let fixture = Fixture::new().await;
    let (_, name) = fixture.kill_before_the_marker().await;
    let mute = sea_orm::Database::connect("sqlite::memory:")
        .await
        .expect("open a database without tables");

    let report = deletion_recovery::recover_interrupted_storage_at(
        &mute,
        &fixture.state.repo_root,
        Duration::ZERO,
    )
    .await;

    assert!(
        !fixture.git_dir(OWNER, &name).exists(),
        "bytes came back on a guess: {report:?}"
    );
    assert_eq!(report.restored, 0, "{report:?}");
    assert!(report.failed > 0, "{report:?}");
    let open = deletion_recovery::journalled_deletion_ids(&deletion_recovery::journal_at(
        &fixture.state.repo_root,
    ))
    .await
    .unwrap();
    assert_eq!(open.len(), 1, "the entry was forgotten without an answer");
}

/// Deleting again what a killed deletion left standing works, and the directory
/// the first attempt moved aside does not come back afterwards.
#[tokio::test]
async fn a_repeated_delete_leaves_nothing_of_the_first_attempt_to_restore() {
    let fixture = Fixture::new().await;
    let repo_id = fixture.repository("again").await;
    let deletion = fixture.deletion(fixture.row(repo_id).await);
    fixture
        .kill_only(deletion, FIRST_CALL_AFTER_THE_JOURNAL)
        .await
        .expect("the deletion moves its bytes");
    assert!(
        fixture.is_live(repo_id).await && !fixture.git_dir(OWNER, "again").exists(),
        "fixture: the row must be live with its directory moved aside"
    );

    assert_eq!(
        fixture
            .status(
                reqwest::Method::DELETE,
                &format!("repos/{OWNER}/again"),
                serde_json::json!({})
            )
            .await,
        200
    );
    let report = fixture.recover().await;

    fixture
        .assert_deleted(repo_id, "again", &format!("deleted twice, {report:?}"))
        .await;
}

/// An instance is upgraded with such entries already in its journal, and they
/// name no repository id of their own: only the staged directory's name does.
#[tokio::test]
async fn an_entry_written_before_the_upgrade_is_settled_by_the_same_rule() {
    let fixture = Fixture::new().await;
    let deletion_id = "0123456789abcdef0123456789abcdef";
    let repo_id = fixture.repository("old").await;
    let live = fixture.git_dir(OWNER, "old");
    let staged = live.with_file_name(format!("old.git.deleted-{repo_id}-{deletion_id}"));
    let journal = deletion_recovery::journal_at(&fixture.state.repo_root);
    deletion_recovery::open(
        &journal,
        deletion_id,
        "repository",
        vec![StagedBytes::path(&live, &staged).unwrap()],
    )
    .await
    .expect("write the entry the way the previous build did");
    std::fs::rename(&live, &staged).unwrap();
    rg_db::ops::repo_ops::delete_by_id(&fixture.state.db, repo_id)
        .await
        .expect("delete the row");

    let report = fixture.recover().await;

    assert!(
        !live.exists(),
        "the deleted repository's directory is back at its live path: {report:?}"
    );
    assert!(staged.is_dir(), "its bytes are kept: {report:?}");
}

impl Fixture {
    /// A deletion whose row is gone and whose marker was never written.
    async fn kill_before_the_marker(&self) -> (i64, String) {
        for nth_call in FIRST_CALL_AFTER_THE_JOURNAL.. {
            let name = format!("m{nth_call}");
            let repo_id = self.repository(&name).await;
            let deletion = self.deletion(self.row(repo_id).await);
            let call = self
                .kill_only(deletion, nth_call)
                .await
                .expect("the deletion never wrote its commit marker");
            if call.starts_with("put _deleted/committed/") {
                assert!(!self.is_live(repo_id).await, "fixture: the row is gone");
                return (repo_id, name);
            }
            self.recover().await;
        }
        unreachable!("the loop above has no end of its own")
    }
}

/// The two ways a repository changes its address. Underneath they are one
/// operation, and a repair that knows only one of them is half a repair.
#[derive(Clone, Copy, Debug)]
enum Move {
    Transfer,
    Rename,
}

const DESTINATION: &str = "harbour";

impl Move {
    /// Where `cutter/<name>` goes.
    fn destination(self, name: &str) -> (&'static str, String) {
        match self {
            Self::Transfer => (DESTINATION, name.to_string()),
            Self::Rename => (OWNER, format!("{name}-renamed")),
        }
    }

    fn audited_as(self) -> &'static str {
        match self {
            Self::Transfer => "repo.transfer",
            Self::Rename => "repo.rename",
        }
    }
}

impl Fixture {
    async fn new_with_destination() -> (Self, i64) {
        let fixture = Self::new().await;
        assert_eq!(
            fixture
                .status(
                    reqwest::Method::POST,
                    "orgs",
                    serde_json::json!({ "name": DESTINATION, "visibility": "public" })
                )
                .await,
            201
        );
        let owner = rg_db::ops::user_ops::find_by_username(&fixture.state.db, OWNER)
            .await
            .unwrap()
            .expect("the owner's account");
        (fixture, owner.id)
    }

    fn move_request(&self, how: Move, name: &str) -> Request<Body> {
        let (destination, new_name) = how.destination(name);
        match how {
            Move::Transfer => self.request(
                "POST",
                &format!("repos/{OWNER}/{name}/transfer"),
                serde_json::json!({ "new_owner": destination }),
            ),
            Move::Rename => self.request(
                "PATCH",
                &format!("repos/{OWNER}/{name}"),
                serde_json::json!({ "name": new_name }),
            ),
        }
    }

    fn moving(
        &self,
        how: Move,
        actor_id: i64,
        name: &str,
    ) -> impl Future<Output = anyhow::Result<rg_db::entities::repository::Model>> + Send + 'static
    {
        let state = self.state.clone();
        let name = name.to_string();
        async move {
            let (destination, new_name) = how.destination(&name);
            // One that is refused may be about a repository that is not there.
            let repo_id = rg_core::repo::service::find_repo_by_owner_name(&state.db, OWNER, &name)
                .await?
                .map_or(0, |repo| repo.id);
            let audit = asked_for_by(&state, OWNER, how.audited_as(), "repo", repo_id).await;
            match how {
                Move::Transfer => {
                    rg_core::repo::service::transfer_repo(
                        &state.db,
                        repo_id,
                        actor_id,
                        OWNER,
                        &name,
                        destination,
                        &state.repo_root,
                        state.blob_storage.as_ref(),
                        state.oci_storage.as_ref(),
                        &audit,
                    )
                    .await
                }
                Move::Rename => {
                    rg_core::repo::service::rename_repo(
                        &state.db,
                        repo_id,
                        OWNER,
                        &name,
                        &new_name,
                        Default::default(),
                        &state.repo_root,
                        state.blob_storage.as_ref(),
                        state.oci_storage.as_ref(),
                        &audit,
                    )
                    .await
                }
            }
        }
    }

    async fn leases(&self) -> Vec<rg_db::entities::repository_transfer_lease::Model> {
        use sea_orm::EntityTrait as _;
        rg_db::entities::repository_transfer_lease::Entity::find()
            .all(&self.state.db)
            .await
            .expect("read the transfer leases")
    }

    /// Whether the row of `repo_id` has left `cutter/<name>`.
    async fn has_moved(&self, repo_id: i64, name: &str) -> bool {
        let row = self.row(repo_id).await;
        row.org_id.is_some() || row.name != name
    }

    /// The bytes are where the row says and nowhere else, reads work, and
    /// nothing is left that would refuse the next move.
    async fn assert_whole_at(&self, here: (&str, &str), not_there: (&str, &str), at: &str) {
        let (owner, name) = here;
        let (other_owner, other_name) = not_there;
        assert!(
            self.git_dir(owner, name).is_dir(),
            "{at}: the row names {owner}/{name}, and its directory is {}",
            if self.git_dir(other_owner, other_name).is_dir() {
                "under the other name, so every read answers 500"
            } else {
                "nowhere"
            }
        );
        assert_eq!(self.branches(owner, name).await, 200, "{at}");
        assert!(
            self.package_is_at(owner, name).await,
            "{at}: {owner}/{name} lost its packages"
        );
        assert!(!self.git_dir(other_owner, other_name).exists(), "{at}");
        assert!(!self.package_is_at(other_owner, other_name).await, "{at}");
        let leases = self.leases().await;
        assert!(
            leases.is_empty(),
            "{at}: a lease nobody holds refuses the next move and the deletion: {leases:?}"
        );
        self.assert_journal_is_empty(at).await;
    }

    async fn sweep_cut_moves(&self, how: Move) {
        for nth_call in FIRST_CALL_AFTER_THE_JOURNAL.. {
            let name = format!("r{nth_call}");
            let (destination, new_name) = how.destination(&name);
            self.repository(&name).await;
            let request = self.move_request(how, &name);
            let Some(call) = self.cut(request, nth_call).await else {
                assert!(nth_call > FEWEST_CALLS, "only {nth_call} calls were seen");
                break;
            };
            let at = format!("{how:?} cut before call {nth_call} ({call})");
            let repo_id = self.id_of_either(&name, destination, &new_name).await;
            if self.has_moved(repo_id, &name).await {
                self.assert_whole_at((destination, &new_name), (OWNER, &name), &at)
                    .await;
            } else {
                self.assert_whole_at((OWNER, &name), (destination, &new_name), &at)
                    .await;
                panic!("{at}: the move was given up with its client");
            }
        }
    }

    async fn id_of_either(&self, name: &str, destination: &str, new_name: &str) -> i64 {
        for (owner, name) in [(OWNER, name), (destination, new_name)] {
            if let Some(repo) =
                rg_core::repo::service::find_repo_by_owner_name(&self.state.db, owner, name)
                    .await
                    .expect("look the repository up")
            {
                return repo.id;
            }
        }
        panic!("the repository is at neither address");
    }

    async fn sweep_killed_moves(&self, how: Move, actor_id: i64) {
        let (mut undone, mut finished) = (0, 0);
        // From the very first call: the lease is taken before the journal entry
        // is written, so a kill there leaves a lease and nothing else.
        for nth_call in 1.. {
            let name = format!("k{nth_call}");
            let (destination, new_name) = how.destination(&name);
            let repo_id = self.repository(&name).await;
            let operation = self.moving(how, actor_id, &name);
            let Some((call, report)) = self.kill(operation, nth_call).await else {
                assert!(nth_call > FEWEST_CALLS, "only {nth_call} calls were seen");
                break;
            };
            let at =
                format!("{how:?} killed before call {nth_call} ({call}), recovered as {report:?}");
            let moved = self.has_moved(repo_id, &name).await;
            // Whoever finished it, it is in the audit log if it happened.
            assert_eq!(
                self.audited(how.audited_as(), repo_id).await,
                vec![Some(OWNER.to_string()); usize::from(moved)],
                "{at}"
            );
            if moved {
                finished += 1;
                self.assert_whole_at((destination, &new_name), (OWNER, &name), &at)
                    .await;
            } else {
                undone += 1;
                self.assert_whole_at((OWNER, &name), (destination, &new_name), &at)
                    .await;
            }
        }
        assert!(
            undone > 0 && finished > 0,
            "the sweep has to see both sides of the commit: {undone} undone, {finished} finished"
        );
    }
}

/// F72: the client of a transfer hangs up, and the repository is served from
/// where its row says all the same.
#[tokio::test]
async fn a_transfer_outlives_its_client() {
    let (fixture, _) = Fixture::new_with_destination().await;
    fixture.sweep_cut_moves(Move::Transfer).await;
}

/// F48's operation, through the settings form that asks for it.
#[tokio::test]
async fn a_rename_outlives_its_client() {
    let (fixture, _) = Fixture::new_with_destination().await;
    fixture.sweep_cut_moves(Move::Rename).await;
}

/// F72 and F48 for a dead process: the startup pass brings the bytes to the
/// address the row names, whichever of the two it is, and frees the repository
/// for the next move.
#[tokio::test]
async fn a_transfer_killed_at_any_call_is_settled_by_the_next_start() {
    let (fixture, owner_id) = Fixture::new_with_destination().await;
    fixture.sweep_killed_moves(Move::Transfer, owner_id).await;
}

#[tokio::test]
async fn a_rename_killed_at_any_call_is_settled_by_the_next_start() {
    let (fixture, owner_id) = Fixture::new_with_destination().await;
    fixture.sweep_killed_moves(Move::Rename, owner_id).await;
}

/// The entry a previous build left for a rename that did commit. It names no
/// repository id, only the two addresses, and one of them has a live row.
#[tokio::test]
async fn a_move_entry_written_before_the_upgrade_follows_the_live_row() {
    let fixture = Fixture::new().await;
    let repo_id = fixture.repository("before").await;
    assert_eq!(
        fixture
            .status(
                reqwest::Method::PATCH,
                &format!("repos/{OWNER}/before"),
                serde_json::json!({ "name": "after" })
            )
            .await,
        200
    );
    let id = "0123456789abcdef0123456789abcdef";
    let entry = serde_json::json!({
        "deletion_id": id,
        "what": "repository transfer",
        "staged_at": chrono::Utc::now(),
        "staged": [
            {
                "kind": "path",
                "live": fixture.git_dir(OWNER, "before"),
                "staged": fixture.git_dir(OWNER, "after"),
            },
            {
                "kind": "blob_prefix",
                "live": format!("packages/{OWNER}/before"),
                "staged": format!("packages/{OWNER}/after"),
            },
        ],
        "disposition": "keep",
    });
    deletion_recovery::journal_at(&fixture.state.repo_root)
        .put(
            &BlobKey::from_segments(["_deleted", "journal", id]).unwrap(),
            entry.to_string().as_bytes(),
        )
        .await
        .expect("write the entry the way the previous build did");

    let report = fixture.recover().await;

    assert!(fixture.has_moved(repo_id, "before").await);
    fixture
        .assert_whole_at(
            (OWNER, "after"),
            (OWNER, "before"),
            &format!("recovered as {report:?}"),
        )
        .await;
}

/// Without an answer from the database a move is not undone either.
#[tokio::test]
async fn a_move_the_database_cannot_answer_for_is_left_as_it_is() {
    let (fixture, owner_id) = Fixture::new_with_destination().await;
    fixture.repository("mute").await;
    // The first storage call after the directory itself has moved.
    fixture
        .kill_only(
            fixture.moving(Move::Rename, owner_id, "mute"),
            FIRST_CALL_AFTER_THE_JOURNAL,
        )
        .await
        .expect("the rename moves its bytes");
    let mute = sea_orm::Database::connect("sqlite::memory:")
        .await
        .expect("open a database without tables");

    let report = deletion_recovery::recover_interrupted_storage_at(
        &mute,
        &fixture.state.repo_root,
        Duration::ZERO,
    )
    .await;

    assert!(
        fixture.git_dir(OWNER, "mute-renamed").is_dir(),
        "bytes moved on a guess: {report:?}"
    );
    assert!(report.failed > 0, "{report:?}");
}

/// The five routes that delete an account or an organization. Each is a handler
/// of its own over one of two operations.
#[derive(Clone, Copy, Debug)]
enum Retirement {
    OwnAccount,
    AccountByAdmin,
    Bot,
    OwnOrganization,
    OrganizationByAdmin,
}

/// An account or an organization about to be deleted, with one repository.
struct Doomed {
    how: Retirement,
    id: i64,
    name: String,
    /// The session its route is called with.
    token: String,
    repo_id: i64,
}

impl Doomed {
    /// The account whose request deletes it.
    fn asked_by(&self) -> &str {
        match self.how {
            Retirement::OwnAccount => &self.name,
            _ => OWNER,
        }
    }
}

impl Retirement {
    fn is_organization(self) -> bool {
        matches!(self, Self::OwnOrganization | Self::OrganizationByAdmin)
    }

    fn audited_as(self) -> &'static str {
        match self {
            Self::OwnAccount => "user.delete_account",
            Self::AccountByAdmin => "admin.delete_user",
            Self::Bot => "user.delete_bot",
            Self::OwnOrganization => "org.delete",
            Self::OrganizationByAdmin => "admin.delete_org",
        }
    }
}

impl Fixture {
    async fn owner_id(&self) -> i64 {
        rg_db::ops::user_ops::find_by_username(&self.state.db, OWNER)
            .await
            .unwrap()
            .expect("the owner's account")
            .id
    }

    /// Take `name` the way `how` would have it, and say whose session deletes
    /// it. Taking it a second time is how a test sees that the name is free.
    async fn take_name(&self, how: Retirement, name: &str) -> (i64, String) {
        let db = &self.state.db;
        let body = match how {
            Retirement::OwnAccount | Retirement::AccountByAdmin => {
                let email = format!("{name}@example.com");
                let (token, id) = register_full(&self.base, name, &email).await;
                return match how {
                    Retirement::OwnAccount => (id, token),
                    _ => (id, self.token.clone()),
                };
            }
            Retirement::Bot => ("users/bots", serde_json::json!({ "username": name })),
            Retirement::OwnOrganization | Retirement::OrganizationByAdmin => {
                ("orgs", serde_json::json!({ "name": name }))
            }
        };
        let status = self.status(reqwest::Method::POST, body.0, body.1).await;
        assert_eq!(status, 201, "the name {name} cannot be taken as {how:?}");
        let id = if how.is_organization() {
            rg_db::ops::org_ops::get_org_by_name(db, name)
                .await
                .unwrap()
                .expect("the organization")
                .id
        } else {
            rg_db::ops::user_ops::find_by_username(db, name)
                .await
                .unwrap()
                .expect("the account")
                .id
        };
        (id, self.token.clone())
    }

    async fn doomed(&self, how: Retirement, name: &str) -> Doomed {
        let (id, token) = self.take_name(how, name).await;
        let mut doomed = Doomed {
            how,
            id,
            name: name.to_string(),
            token,
            repo_id: 0,
        };
        doomed.repo_id = self.repository_of(&doomed, "site").await;
        doomed
    }

    async fn repository_of(&self, doomed: &Doomed, repo_name: &str) -> i64 {
        let (owner_id, org_id) = if doomed.how.is_organization() {
            (self.owner_id().await, Some(doomed.id))
        } else {
            (doomed.id, None)
        };
        let repo = rg_core::repo::service::create_repo(
            &self.state.db,
            owner_id,
            repo_name,
            None,
            false,
            &self.state.repo_root,
            org_id,
        )
        .await
        .expect("create a repository of the doomed namespace");
        self.state
            .blob_storage
            .put(&package_key(&doomed.name, repo_name), b"package bytes")
            .await
            .expect("store a package file");
        let now = chrono::Utc::now();
        rg_db::entities::issue::ActiveModel {
            repo_id: Set(repo.id),
            number: Set(1),
            title: Set("Something private".to_string()),
            state: Set("open".to_string()),
            author_id: Set(owner_id),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&self.state.db)
        .await
        .expect("open an issue");
        repo.id
    }

    async fn issues_in(&self, repo_id: i64) -> u64 {
        use rg_db::entities::issue;
        issue::Entity::find()
            .filter(issue::Column::RepoId.eq(repo_id))
            .count(&self.state.db)
            .await
            .expect("count the issues")
    }

    fn retirement_request(&self, doomed: &Doomed) -> Request<Body> {
        let path = match doomed.how {
            Retirement::OwnAccount => "users/me".to_string(),
            Retirement::AccountByAdmin => format!("admin/users/{}", doomed.id),
            Retirement::Bot => format!("users/bots/{}", doomed.name),
            Retirement::OwnOrganization => format!("orgs/{}", doomed.name),
            Retirement::OrganizationByAdmin => format!("admin/orgs/{}", doomed.name),
        };
        self.request_as(
            &doomed.token,
            "DELETE",
            &path,
            serde_json::json!({ "password": "Qz7$wRtm" }),
        )
    }

    /// The operation behind the route, for a test that kills it.
    fn retirement(
        &self,
        doomed: &Doomed,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static {
        let state = self.state.clone();
        let (how, id) = (doomed.how, doomed.id);
        let login = doomed.asked_by().to_string();
        async move {
            let what = if how.is_organization() { "org" } else { "user" };
            let audit = asked_for_by(&state, &login, how.audited_as(), what, id).await;
            if how.is_organization() {
                let asks = rg_db::ops::user_ops::find_by_username(&state.db, &login);
                let asks = asks.await?.expect("the account that asks").id;
                let asks = match how {
                    Retirement::OrganizationByAdmin => {
                        rg_core::org::OrgDeleteActor::InstanceAdmin(asks)
                    }
                    _ => rg_core::org::OrgDeleteActor::Owner(asks),
                };
                rg_core::org::delete_org(
                    &state.db,
                    &state.repo_root,
                    state.blob_storage.as_ref(),
                    state.oci_storage.as_ref(),
                    id,
                    asks,
                    &audit,
                )
                .await
            } else {
                rg_core::user::service::delete_user(
                    &state.db,
                    None,
                    &state.repo_root,
                    &state.blob_storage,
                    state.oci_storage.as_ref(),
                    id,
                    &audit,
                )
                .await
            }
        }
    }

    /// The row of a doomed namespace: none once it is deleted, and otherwise
    /// whether a deletion still claims it.
    async fn claimed(&self, doomed: &Doomed) -> Option<bool> {
        let db = &self.state.db;
        if doomed.how.is_organization() {
            let org = rg_db::ops::org_ops::get_org(db, doomed.id).await.unwrap();
            org.map(|org| org.deleted_at.is_some())
        } else {
            let user = rg_db::ops::user_ops::find_by_id(db, doomed.id)
                .await
                .unwrap();
            user.map(|user| user.deleted_at.is_some())
        }
    }

    /// Deleted entirely, or open and whole; which of the two is the answer.
    async fn assert_deleted_or_open(&self, doomed: &Doomed, at: &str) -> bool {
        let git_dir = self.git_dir(&doomed.name, "site");
        match self.claimed(doomed).await {
            Some(true) => panic!(
                "{at}: {} is neither deleted nor usable: every route answers 404 for it, and its \
                 name and address stay taken",
                doomed.name
            ),
            Some(false) => {
                if self.is_live(doomed.repo_id).await {
                    assert!(
                        git_dir.is_dir(),
                        "{at}: a listed repository has no directory"
                    );
                }
                false
            }
            None => {
                assert!(
                    !git_dir.exists(),
                    "{at}: the directory outlived the account"
                );
                assert!(!self.package_is_at(&doomed.name, "site").await, "{at}");
                self.assert_journal_is_empty(at).await;
                // The deleted repository of an organization keeps its row, which
                // names whoever owned the organization, and what is in it.
                let kept = u64::from(doomed.how.is_organization());
                // It goes after the answer.
                for _ in 0..3000 {
                    if self.issues_in(doomed.repo_id).await == kept {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                assert_eq!(self.issues_in(doomed.repo_id).await, kept, "{at}");
                self.take_name(doomed.how, &doomed.name).await;
                true
            }
        }
    }

    /// The deletion is in the audit log once, in the name of who asked for it.
    async fn assert_audited_once(&self, doomed: &Doomed, at: &str) {
        assert_eq!(
            self.audited(doomed.how.audited_as(), doomed.id).await,
            [Some(doomed.asked_by().to_string())],
            "{at}: what the audit log says about the deletion of {}",
            doomed.name
        );
    }

    async fn assert_outlives_its_client(&self, how: Retirement, nth_call: usize) -> bool {
        let doomed = self.doomed(how, &format!("gone{nth_call}")).await;
        let request = self.retirement_request(&doomed);
        let Some(call) = self.cut(request, nth_call).await else {
            return false;
        };
        let at = format!("{how:?} cut before call {nth_call} ({call})");
        assert!(
            self.assert_deleted_or_open(&doomed, &at).await,
            "{at}: the deletion was given up with its client"
        );
        self.assert_audited_once(&doomed, &at).await;
        true
    }

    async fn sweep_killed_retirements(&self, how: Retirement) {
        // From the first call: the namespace is claimed before it.
        for nth_call in 1.. {
            let doomed = self.doomed(how, &format!("gone{nth_call}")).await;
            let Some((call, report)) = self.kill(self.retirement(&doomed), nth_call).await else {
                assert!(nth_call > FEWEST_CALLS, "only {nth_call} calls were seen");
                self.assert_audited_once(&doomed, "killed right after it")
                    .await;
                break;
            };
            let at =
                format!("{how:?} killed before call {nth_call} ({call}), recovered as {report:?}");
            if self.assert_deleted_or_open(&doomed, &at).await {
                self.assert_audited_once(&doomed, &at).await;
            }
        }
    }
}

/// F41: whatever call the deletion of an account had come to when the browser
/// gave up on it, the account ends deleted, with its name free.
#[tokio::test]
async fn an_account_deletion_outlives_its_client() {
    let fixture = Fixture::new().await;
    for nth_call in 1.. {
        if !fixture
            .assert_outlives_its_client(Retirement::OwnAccount, nth_call)
            .await
        {
            assert!(nth_call > FEWEST_CALLS, "only {nth_call} calls were seen");
            break;
        }
    }
}

#[tokio::test]
async fn an_organization_deletion_outlives_its_client() {
    let fixture = Fixture::new().await;
    for nth_call in 1.. {
        if !fixture
            .assert_outlives_its_client(Retirement::OwnOrganization, nth_call)
            .await
        {
            assert!(nth_call > FEWEST_CALLS, "only {nth_call} calls were seen");
            break;
        }
    }
}

/// The other three routes run the same two operations, so one cut is enough to
/// see that theirs is not the request's to lose either.
#[tokio::test]
async fn every_route_that_deletes_an_account_or_organization_outlives_its_client() {
    let fixture = Fixture::new().await;
    for (nth_call, how) in [
        (2, Retirement::AccountByAdmin),
        (3, Retirement::Bot),
        (4, Retirement::OrganizationByAdmin),
    ] {
        assert!(fixture.assert_outlives_its_client(how, nth_call).await);
    }
}

/// F41 for a dead process: the next start leaves no account behind that is
/// neither deleted nor usable.
#[tokio::test]
async fn an_account_deletion_killed_at_any_call_is_settled_by_the_next_start() {
    let fixture = Fixture::new().await;
    fixture
        .sweep_killed_retirements(Retirement::OwnAccount)
        .await;
}

#[tokio::test]
async fn an_organization_deletion_killed_at_any_call_is_settled_by_the_next_start() {
    let fixture = Fixture::new().await;
    fixture
        .sweep_killed_retirements(Retirement::OwnOrganization)
        .await;
}

/// Between two repositories nothing is in the journal: the claim is all that
/// says a deletion was under way, and the repositories still to go are live.
#[tokio::test]
async fn a_retirement_killed_between_two_repositories_is_settled_by_the_next_start() {
    let fixture = Fixture::new().await;
    for (name, how) in [
        ("half-account", Retirement::OwnAccount),
        ("half-org", Retirement::OwnOrganization),
    ] {
        let doomed = fixture.doomed(how, name).await;
        let first = fixture.repository_of(&doomed, "first").await;
        let db = &fixture.state.db;
        assert!(if how.is_organization() {
            rg_db::ops::org_ops::begin_org_retirement(db, doomed.id, None).await
        } else {
            rg_db::ops::user_ops::begin_user_retirement(db, doomed.id).await
        }
        .unwrap());
        fixture
            .deletion(fixture.row(first).await)
            .await
            .expect("delete the first of the two");

        let report = fixture.recover().await;

        fixture
            .assert_deleted_or_open(&doomed, &format!("{name} recovered as {report:?}"))
            .await;
    }
}

/// A deletion that may not be finished is taken back, the way the request
/// itself takes it back: here the account owns an organization by now.
#[tokio::test]
async fn an_account_whose_deletion_is_refused_at_the_next_start_is_usable_again() {
    let fixture = Fixture::new().await;
    let doomed = fixture.doomed(Retirement::OwnAccount, "keeper").await;
    let organization = reqwest::Client::new()
        .post(format!("{}/api/v1/orgs", fixture.base))
        .bearer_auth(&doomed.token)
        .json(&serde_json::json!({ "name": "kept-org" }))
        .send()
        .await
        .unwrap();
    assert_eq!(organization.status(), 201);
    assert!(
        rg_db::ops::user_ops::begin_user_retirement(&fixture.state.db, doomed.id)
            .await
            .unwrap()
    );

    let report = fixture.recover().await;

    assert_eq!(
        fixture.claimed(&doomed).await,
        Some(false),
        "the account stays locked for good: {report:?}"
    );
    assert!(fixture.is_live(doomed.repo_id).await, "{report:?}");
    assert_eq!(fixture.branches("keeper", "site").await, 200, "{report:?}");
}

/// The start that finishes a deletion writes it down in the name of whoever
/// asked for it, although that request is long gone (card_e5e18fb75e4b).
#[tokio::test]
async fn a_retirement_finished_by_the_next_start_is_in_the_audit_log() {
    let fixture = Fixture::new().await;
    for (name, how) in [
        ("late-account", Retirement::OwnAccount),
        ("late-org", Retirement::OwnOrganization),
    ] {
        let doomed = fixture.doomed(how, name).await;
        fixture
            .kill_only(fixture.retirement(&doomed), FIRST_CALL_AFTER_THE_JOURNAL)
            .await
            .expect("the deletion moves its bytes");

        let report = fixture.recover().await;

        assert_eq!(
            report,
            RecoveryReport {
                restored: 1,
                finished_retirements: 1,
                purged_repositories: usize::from(!how.is_organization()),
                ..RecoveryReport::default()
            },
            "{name}"
        );
        fixture.assert_audited_once(&doomed, name).await;
        assert_eq!(fixture.requests_kept(), Vec::<String>::new(), "{name}");
        assert_eq!(
            fixture.recover().await,
            RecoveryReport::default(),
            "{name}: the next start found it again"
        );
    }
}

/// What is kept about who asked holds an address and a browser, so it goes with
/// the deletion, and with one that never began too.
#[tokio::test]
async fn who_asked_for_a_deletion_is_kept_no_longer_than_it_takes() {
    let fixture = Fixture::new().await;
    let doomed = fixture.doomed(Retirement::OwnAccount, "brief").await;
    let status = fixture.answer(fixture.retirement_request(&doomed)).await;
    assert_eq!(status, 200);
    assert_eq!(fixture.requests_kept(), Vec::<String>::new());
    // Or the pass below finds it at work, and counts what it has not done yet.
    fixture.purged_in_background().await;

    // The only administrator, whose account cannot be claimed.
    let administrator = Doomed {
        how: Retirement::OwnAccount,
        id: fixture.owner_id().await,
        name: OWNER.to_string(),
        token: fixture.token.clone(),
        repo_id: 0,
    };
    fixture
        .retirement(&administrator)
        .await
        .expect_err("the last administrator was deleted");
    assert_eq!(fixture.requests_kept().len(), 1);

    let report = fixture.watch().await;

    assert_eq!(report, RecoveryReport::default());
    assert_eq!(fixture.requests_kept(), Vec::<String>::new());
    assert_eq!(fixture.claimed(&administrator).await, Some(false));
}

/// card_cb354009d3a6: the repository is gone, and only the bytes it left are
/// still to be removed. The request fails, and the audit log says who deleted it
/// all the same.
#[tokio::test]
async fn a_repository_deletion_whose_cleanup_failed_is_in_the_audit_log() {
    let fixture = Fixture::new().await;
    let repo_id = fixture.repository("leftovers").await;
    fixture
        .storage
        .refuse_deletions_of(Some("_deleted/repositories/"));
    let request = fixture.request(
        "DELETE",
        &format!("repos/{OWNER}/leftovers"),
        serde_json::json!({}),
    );

    let status = fixture.answer(request).await;

    assert_eq!(status, 500, "the cleanup was not refused");
    assert!(!fixture.is_live(repo_id).await);
    assert_eq!(
        fixture.audited("repo.delete", repo_id).await,
        [Some(OWNER.to_string())],
        "the repository is gone, and the audit log does not say who deleted it"
    );

    fixture.storage.refuse_deletions_of(None);
    let report = fixture.recover().await;
    assert_eq!(
        fixture.audited("repo.delete", repo_id).await.len(),
        1,
        "removing the bytes was written down as another deletion: {report:?}"
    );
}

/// card_e5e18fb75e4b: a deletion and the line about it are one change. A process
/// that dies between the two would leave the one without the other, and so does
/// a database that takes the first and refuses the second.
#[tokio::test]
async fn nothing_is_deleted_without_a_line_in_the_audit_log() {
    let fixture = Fixture::new().await;
    let repo_id = fixture.repository("unlogged").await;
    let mut all_doomed = Vec::new();
    for (name, how) in [
        ("unlogged-account", Retirement::OwnAccount),
        ("unlogged-by-admin", Retirement::AccountByAdmin),
        ("unlogged-bot", Retirement::Bot),
        ("unlogged-org", Retirement::OwnOrganization),
        ("unlogged-org-by-admin", Retirement::OrganizationByAdmin),
    ] {
        all_doomed.push(fixture.doomed(how, name).await);
    }
    let delete_repository = || {
        fixture.request(
            "DELETE",
            &format!("repos/{OWNER}/unlogged"),
            serde_json::json!({}),
        )
    };
    fixture
        .sql(
            "CREATE TRIGGER refuse_the_line BEFORE INSERT ON audit_log \
             WHEN NEW.action LIKE '%delete%' \
             BEGIN SELECT RAISE(ABORT, 'injected audit failure'); END",
        )
        .await;

    let status = fixture.answer(delete_repository()).await;
    assert!(
        fixture.is_live(repo_id).await,
        "a repository was deleted without a line in the audit log (answered {status})"
    );
    assert_eq!(status, 500);
    assert_eq!(fixture.branches(OWNER, "unlogged").await, 200);
    for doomed in &all_doomed {
        let status = fixture.answer(fixture.retirement_request(doomed)).await;
        assert_eq!(
            fixture.claimed(doomed).await,
            Some(false),
            "{:?}: deleted without a line in the audit log, or left claimed (answered {status})",
            doomed.how
        );
        assert_eq!(status, 500, "{:?}", doomed.how);
    }

    fixture.sql("DROP TRIGGER refuse_the_line").await;
    assert_eq!(fixture.answer(delete_repository()).await, 200);
    assert_eq!(
        fixture.audited("repo.delete", repo_id).await,
        [Some(OWNER.to_string())]
    );
    for doomed in &all_doomed {
        let status = fixture.answer(fixture.retirement_request(doomed)).await;
        assert!(status.is_success(), "{:?} answered {status}", doomed.how);
        fixture.assert_audited_once(doomed, "asked again").await;
    }
}

/// A version without operation locks claims an account and leaves nothing that
/// says whether it is still at it. Where one may be running, the claim stays.
#[tokio::test]
async fn a_retirement_an_older_version_claimed_is_left_as_it_is() {
    let fixture = Fixture::new().await;
    let account = fixture.doomed(Retirement::OwnAccount, "busy").await;
    let organization = fixture
        .doomed(Retirement::OwnOrganization, "busy-org")
        .await;
    let db = &fixture.state.db;
    assert!(rg_db::ops::user_ops::begin_user_retirement(db, account.id)
        .await
        .unwrap());
    assert!(
        rg_db::ops::org_ops::begin_org_retirement(db, organization.id, None)
            .await
            .unwrap()
    );

    let report = deletion_recovery::recover_interrupted_storage_at(
        db,
        &fixture.state.repo_root,
        deletion_recovery::INTERRUPTED_DELETION_AGE,
    )
    .await;

    assert_eq!(
        report,
        RecoveryReport {
            retained: 2,
            ..RecoveryReport::default()
        }
    );
    for doomed in [account, organization] {
        assert_eq!(fixture.claimed(&doomed).await, Some(true));
        assert!(fixture.is_live(doomed.repo_id).await);
    }
}

/// What a second server does while the first one is still at work: two passes at
/// once, for which everything is old enough.
impl Fixture {
    /// Run `operation`, stop it before its `nth_call`, let the passes run, and
    /// let it go on to its end. Nothing once it makes fewer calls than that.
    async fn recover_meanwhile<T: Send + 'static>(
        &self,
        operation: impl Future<Output = anyhow::Result<T>> + Send + 'static,
        nth_call: usize,
    ) -> Option<(String, anyhow::Result<T>)> {
        let held = self.storage.arm(nth_call);
        let mut task = tokio::spawn(operation);
        let finished = tokio::select! {
            result = &mut task => {
                result.expect("the operation panicked").expect("the undisturbed operation failed");
                true
            }
            () = held.reached.notified() => false,
            () = tokio::time::sleep(STEP) => panic!("the operation neither finished nor came to call {nth_call}"),
        };
        if finished {
            self.storage.disarm();
            return None;
        }
        let call = held.call();
        let reports = tokio::join!(self.recover(), self.recover());
        for report in [reports.0, reports.1] {
            assert_eq!(
                RecoveryReport {
                    retained: 0,
                    ..report
                },
                RecoveryReport::default(),
                "a pass worked on an operation that was only waiting before call {nth_call} ({call})"
            );
        }
        held.released.notify_one();
        let ended = tokio::time::timeout(STEP, task)
            .await
            .expect("the operation goes on")
            .expect("the operation panicked");
        Some((call, ended))
    }

    async fn sweep_slow_moves(&self, how: Move, actor_id: i64) {
        for nth_call in 1.. {
            let name = format!("s{nth_call}");
            let (destination, new_name) = how.destination(&name);
            self.repository(&name).await;
            let operation = self.moving(how, actor_id, &name);
            let Some((call, ended)) = self.recover_meanwhile(operation, nth_call).await else {
                assert!(nth_call > FEWEST_CALLS, "only {nth_call} calls were seen");
                break;
            };
            let at = format!("{how:?} slow before call {nth_call} ({call})");
            ended.unwrap_or_else(|error| panic!("{at}: {error:#}"));
            self.assert_whole_at((destination, &new_name), (OWNER, &name), &at)
                .await;
        }
    }

    async fn sweep_slow_retirements(&self, how: Retirement) {
        for nth_call in 1.. {
            let doomed = self.doomed(how, &format!("slow{nth_call}")).await;
            let operation = self.retirement(&doomed);
            let Some((call, ended)) = self.recover_meanwhile(operation, nth_call).await else {
                assert!(nth_call > FEWEST_CALLS, "only {nth_call} calls were seen");
                break;
            };
            let at = format!("{how:?} slow before call {nth_call} ({call})");
            ended.unwrap_or_else(|error| panic!("{at}: {error:#}"));
            assert!(self.assert_deleted_or_open(&doomed, &at).await, "{at}");
        }
    }

    /// The row update of `columns` fails, as it does when the database is gone.
    async fn refuse_updates_of(&self, columns: &str) {
        self.sql(&format!(
            "CREATE TRIGGER refuse_the_row BEFORE UPDATE OF {columns} ON repositories \
             BEGIN SELECT RAISE(ABORT, 'injected row failure'); END"
        ))
        .await;
    }

    async fn sql(&self, statement: &str) {
        self.state
            .db
            .execute_unprepared(statement)
            .await
            .expect("prepare the fault");
    }

    /// `operation` fails at the row and then cannot put the packages back.
    async fn fail_without_restoring<T>(
        &self,
        name: &str,
        columns: &str,
        operation: impl Future<Output = anyhow::Result<T>>,
    ) {
        self.refuse_updates_of(columns).await;
        self.storage.refuse_moves_to(Some("packages/cutter/"));
        assert!(operation.await.is_err(), "fixture: the row was not refused");
        self.storage.refuse_moves_to(None);
        self.sql("DROP TRIGGER refuse_the_row").await;
        assert!(
            !self.package_is_at(OWNER, name).await,
            "fixture: the packages were put back"
        );
    }
}

/// A server that takes its time is not a dead one. Whatever call a move has come
/// to, and however long ago it began, recovery on another server leaves it alone.
#[tokio::test]
async fn a_transfer_still_running_is_not_recovered() {
    let (fixture, owner_id) = Fixture::new_with_destination().await;
    fixture.sweep_slow_moves(Move::Transfer, owner_id).await;
}

#[tokio::test]
async fn a_rename_still_running_is_not_recovered() {
    let (fixture, owner_id) = Fixture::new_with_destination().await;
    fixture.sweep_slow_moves(Move::Rename, owner_id).await;
}

#[tokio::test]
async fn a_repository_deletion_still_running_is_not_recovered() {
    let fixture = Fixture::new().await;
    for nth_call in 1.. {
        let name = format!("s{nth_call}");
        let repo_id = fixture.repository(&name).await;
        let deletion = fixture.deletion(fixture.row(repo_id).await);
        let Some((call, ended)) = fixture.recover_meanwhile(deletion, nth_call).await else {
            assert!(nth_call > FEWEST_CALLS, "only {nth_call} calls were seen");
            break;
        };
        let at = format!("slow before call {nth_call} ({call})");
        ended.unwrap_or_else(|error| panic!("{at}: {error:#}"));
        fixture.assert_deleted(repo_id, &name, &at).await;
        fixture.assert_journal_is_empty(&at).await;
        assert_eq!(fixture.tombstones().await, Vec::<String>::new(), "{at}");
    }
}

#[tokio::test]
async fn an_account_deletion_still_running_is_not_recovered() {
    let fixture = Fixture::new().await;
    fixture.sweep_slow_retirements(Retirement::OwnAccount).await;
}

#[tokio::test]
async fn an_organization_deletion_still_running_is_not_recovered() {
    let fixture = Fixture::new().await;
    fixture
        .sweep_slow_retirements(Retirement::OwnOrganization)
        .await;
}

/// The deletion fails after a pass has looked at it. It opens the namespace
/// again, and nobody goes on deleting what is in there.
#[tokio::test]
async fn a_deletion_that_fails_after_a_pass_leaves_an_open_namespace_whole() {
    let fixture = Fixture::new().await;
    for (name, how) in [
        ("kept-account", Retirement::OwnAccount),
        ("kept-org", Retirement::OwnOrganization),
    ] {
        let doomed = fixture.doomed(how, name).await;
        let second = fixture.repository_of(&doomed, "second").await;
        fixture.storage.refuse_moves_to(Some("_deleted/"));

        let (_, ended) = fixture
            .recover_meanwhile(fixture.retirement(&doomed), 1)
            .await
            .expect("the deletion comes to its first call");
        fixture.storage.refuse_moves_to(None);

        assert!(ended.is_err(), "{name}: fixture: the deletion went through");
        assert_eq!(fixture.claimed(&doomed).await, Some(false), "{name}");
        for (repo_id, repo_name) in [(doomed.repo_id, "site"), (second, "second")] {
            assert!(fixture.is_live(repo_id).await, "{name}/{repo_name}");
            assert!(
                fixture.git_dir(name, repo_name).is_dir(),
                "{name}/{repo_name}"
            );
            assert!(
                fixture.package_is_at(name, repo_name).await,
                "{name}/{repo_name}"
            );
        }
        fixture.assert_journal_is_empty(name).await;
    }
}

/// A failed operation that could not take everything back says so in the
/// journal, and the next pass does it.
#[tokio::test]
async fn bytes_a_failed_move_could_not_put_back_are_put_back_by_the_next_pass() {
    let (fixture, owner_id) = Fixture::new_with_destination().await;
    fixture.repository("stuck").await;
    let transfer = fixture.moving(Move::Transfer, owner_id, "stuck");
    fixture
        .fail_without_restoring("stuck", "owner_id, org_id", transfer)
        .await;

    let report = fixture.recover().await;

    fixture
        .assert_whole_at(
            (OWNER, "stuck"),
            (DESTINATION, "stuck"),
            &format!("recovered as {report:?}"),
        )
        .await;
}

#[tokio::test]
async fn bytes_a_failed_deletion_could_not_put_back_are_put_back_by_the_next_pass() {
    let fixture = Fixture::new().await;
    let repo_id = fixture.repository("stuck").await;
    let deletion = fixture.deletion(fixture.row(repo_id).await);
    fixture
        .fail_without_restoring("stuck", "deleted_at", deletion)
        .await;

    let report = fixture.recover().await;

    assert!(fixture.is_live(repo_id).await, "{report:?}");
    assert_eq!(fixture.branches(OWNER, "stuck").await, 200, "{report:?}");
    assert!(
        fixture.package_is_at(OWNER, "stuck").await,
        "a listed repository lost its packages: {report:?}"
    );
    fixture.assert_journal_is_empty("after the pass").await;
}

impl Fixture {
    async fn rename(&self, name: &str, new_name: &str) -> u16 {
        self.status(
            reqwest::Method::PATCH,
            &format!("repos/{OWNER}/{name}"),
            serde_json::json!({ "name": new_name }),
        )
        .await
    }

    /// The startup pass over package file rows.
    fn repoint(&self) -> tokio::task::JoinHandle<()> {
        let state = self.state.clone();
        tokio::spawn(async move {
            rg_core::package_registry::namespace::repoint_moved_files(
                &state.db,
                state.blob_storage.as_ref(),
                &state.repo_root,
            )
            .await;
        })
    }

    /// The startup pass over OCI namespaces.
    fn fold(&self) -> tokio::task::JoinHandle<()> {
        let state = self.state.clone();
        tokio::spawn(async move {
            rg_core::package_registry::oci::namespace::fold_variant_namespaces(
                &state.db,
                &state.oci_storage,
                &state.repo_root,
            )
            .await;
        })
    }

    /// The row of the file [`Self::repository`] stores, recording `recorded`.
    async fn package_file_row(&self, repo_id: i64, recorded: &str) -> i64 {
        use rg_db::ops;
        let db = &self.state.db;
        let owner_id = self.owner_id().await;
        let registry = ops::package_registry_ops::find_or_create(db, repo_id, "generic")
            .await
            .expect("create the registry");
        let package =
            ops::package_ops::find_or_create(db, registry.id, owner_id, "demo", None, None, None)
                .await
                .expect("create the package");
        let version = ops::package_version_ops::create(
            db,
            package.id,
            "1.0.0",
            None,
            None,
            None,
            13,
            None,
            Some(owner_id),
        )
        .await
        .expect("create the version");
        ops::package_file_ops::create(
            db,
            version.id,
            "package.bin",
            13,
            Default::default(),
            recorded,
        )
        .await
        .expect("create the file row")
        .id
    }

    /// An image layer of `cutter/<name>`, stored under `stored_as`.
    async fn layer(&self, repo_id: i64, name: &str, stored_as: &str) -> (i64, String) {
        use sha2::Digest as _;
        let payload = format!("layer of {name}");
        let digest = format!("sha256:{}", hex::encode(sha2::Sha256::digest(&payload)));
        let db = &self.state.db;
        let registry = rg_db::ops::oci_ops::find_or_create_repo(
            db,
            repo_id,
            &format!("{OWNER}/{name}"),
            self.owner_id().await,
        )
        .await
        .expect("create the image repository");
        let key = self
            .state
            .oci_storage
            .store_blob(OWNER, stored_as, &digest, payload.as_bytes())
            .await
            .expect("store the layer");
        rg_db::ops::oci_ops::insert_blob(
            db,
            registry.id,
            &digest,
            "application/octet-stream",
            payload.len() as i64,
            &key,
        )
        .await
        .expect("create the layer row");
        (registry.id, digest)
    }

    /// The layer is under the key of `cutter/<name>`, and its row says so.
    async fn assert_layer_is_at(&self, layer: &(i64, String), name: &str, at: &str) {
        let (registry_id, digest) = layer;
        let storage = &self.state.oci_storage;
        assert!(
            storage.blob_exists(OWNER, name, digest).await.unwrap(),
            "{at}: a layer has left {OWNER}/{name}, where its repository is"
        );
        let row = rg_db::ops::oci_ops::find_blob(&self.state.db, *registry_id, digest)
            .await
            .unwrap()
            .expect("the layer row");
        assert_eq!(
            row.storage_path,
            storage.blob_storage_key(OWNER, name, digest).unwrap(),
            "{at}"
        );
    }
}

/// Another server renames the repository while a starting one is correcting the
/// rows of its package files. They end up naming the address it has now.
#[tokio::test]
async fn package_rows_corrected_during_a_rename_follow_it() {
    let fixture = Fixture::new().await;
    let repo_id = fixture.repository(".github").await;
    let bytes = package_key(OWNER, ".github");
    let recorded = bytes.as_str().replace("%2Egithub", ".github");
    let file_id = fixture.package_file_row(repo_id, &recorded).await;
    let held = fixture.storage.arm_after_look(bytes);
    let pass = fixture.repoint();
    tokio::time::timeout(STEP, held.reached.notified())
        .await
        .expect("the pass looks for the bytes");

    let renamed = fixture.rename(".github", "gamma").await;
    held.released.notify_one();
    pass.await.expect("the pass ends");
    if renamed == 409 {
        assert_eq!(fixture.rename(".github", "gamma").await, 200);
    } else {
        assert_eq!(renamed, 200);
    }

    let row = <rg_db::entities::package_file::Entity as sea_orm::EntityTrait>::find_by_id(file_id)
        .one(&fixture.state.db)
        .await
        .unwrap()
        .expect("the file row");
    assert_eq!(
        row.storage_path,
        package_key(OWNER, "gamma").as_str(),
        "the file is not where its row says"
    );
    assert!(fixture.package_is_at(OWNER, "gamma").await);
}

/// Another server renames a repository after a starting one has read its name.
/// Its images stay where the rename took them, also when somebody has taken the
/// old name since.
#[tokio::test]
async fn images_renamed_during_a_fold_stay_where_they_are() {
    for name_is_taken_again in [false, true] {
        let fixture = Fixture::new().await;
        let at = format!("the old name taken again: {name_is_taken_again}");
        // The one the pass has something to do for, and is stopped at.
        let first = fixture.repository("First").await;
        let folded = fixture.layer(first, "First", "first").await;
        let second = fixture.repository("second").await;
        let renamed = fixture.layer(second, "second", "second").await;
        let held = fixture.storage.arm(1);
        let pass = fixture.fold();
        tokio::time::timeout(STEP, held.reached.notified())
            .await
            .expect("the pass moves the images of the first repository");

        assert_eq!(fixture.rename("second", "third").await, 200, "{at}");
        let newcomer = if name_is_taken_again {
            let id = fixture.repository("second").await;
            Some(fixture.layer(id, "second", "second").await)
        } else {
            None
        };
        held.released.notify_one();
        pass.await.expect("the pass ends");

        fixture.assert_layer_is_at(&folded, "First", &at).await;
        fixture.assert_layer_is_at(&renamed, "third", &at).await;
        if let Some(newcomer) = newcomer {
            fixture.assert_layer_is_at(&newcomer, "second", &at).await;
        }
        let digest = &renamed.1;
        let storage = &fixture.state.oci_storage;
        let left_behind = storage.blob_exists(OWNER, "second", digest).await.unwrap();
        // The newcomer's layer has the same content, and so the same digest.
        assert_eq!(left_behind, name_is_taken_again, "{at}");
    }
}

impl Fixture {
    /// The first pass a running server makes after its start.
    async fn watch(&self) -> RecoveryReport {
        deletion_recovery::RecoveryWatch::default()
            .pass(&self.state.db, &self.state.repo_root)
            .await
    }
}

/// Nobody has to restart a server, or wait an hour, for what a dead one left:
/// the ones still running notice that its locks are free.
#[tokio::test]
async fn a_running_server_finishes_what_a_dead_one_left() {
    let (fixture, owner_id) = Fixture::new_with_destination().await;

    fixture.repository("moved").await;
    fixture
        .kill_only(fixture.moving(Move::Transfer, owner_id, "moved"), 3)
        .await
        .expect("the transfer moves its bytes");
    let deleted = fixture.repository("deleted").await;
    fixture
        .kill_only(fixture.deletion(fixture.row(deleted).await), 3)
        .await
        .expect("the deletion moves its bytes");
    let account = fixture.doomed(Retirement::OwnAccount, "left").await;
    fixture
        .kill_only(fixture.retirement(&account), 3)
        .await
        .expect("the deletion moves its bytes");
    let organization = fixture
        .doomed(Retirement::OwnOrganization, "left-org")
        .await;
    fixture
        .kill_only(fixture.retirement(&organization), 3)
        .await
        .expect("the deletion moves its bytes");

    let report = fixture.watch().await;

    let at = format!("watched as {report:?}");
    fixture
        .assert_whole_at((OWNER, "moved"), (DESTINATION, "moved"), &at)
        .await;
    assert!(fixture.is_live(deleted).await, "{at}");
    assert_eq!(fixture.branches(OWNER, "deleted").await, 200, "{at}");
    assert!(fixture.assert_deleted_or_open(&account, &at).await, "{at}");
    assert!(
        fixture.assert_deleted_or_open(&organization, &at).await,
        "{at}"
    );
}

/// What an operation without a lock left can belong to a server that is still
/// running, so a pass between two starts leaves it, however old it is. A start
/// goes by its age.
#[tokio::test]
async fn an_unlocked_entry_waits_for_a_start() {
    let fixture = Fixture::new().await;
    let repo_id = fixture.repository("old").await;
    let live = fixture.git_dir(OWNER, "old");
    let deletion_id = "0123456789abcdef0123456789abcdef";
    let staged = live.with_file_name(format!("old.git.deleted-{repo_id}-{deletion_id}"));
    let entry = serde_json::json!({
        "deletion_id": deletion_id,
        "what": "repository",
        "staged_at": chrono::Utc::now() - chrono::Duration::hours(2),
        "staged": [{ "kind": "path", "live": live, "staged": staged }],
    });
    deletion_recovery::journal_at(&fixture.state.repo_root)
        .put(
            &BlobKey::from_segments(["_deleted", "journal", deletion_id]).unwrap(),
            entry.to_string().as_bytes(),
        )
        .await
        .expect("write the entry the way the previous build did");
    std::fs::rename(&live, &staged).unwrap();

    assert_eq!(fixture.watch().await, RecoveryReport::default());
    assert!(!live.exists(), "bytes moved on a guess");

    let report = deletion_recovery::recover_interrupted_storage_at(
        &fixture.state.db,
        &fixture.state.repo_root,
        deletion_recovery::INTERRUPTED_DELETION_AGE,
    )
    .await;
    assert_eq!(report.restored, 1, "{report:?}");
    assert_eq!(fixture.branches(OWNER, "old").await, 200);
}

/// The other operations on a repository that is being moved are told to come
/// back, and change nothing.
#[tokio::test]
async fn a_repository_being_moved_is_neither_moved_nor_deleted() {
    let (fixture, owner_id) = Fixture::new_with_destination().await;
    let repo_id = fixture.repository("busy").await;
    let held = fixture.storage.arm(FIRST_CALL_AFTER_THE_JOURNAL);
    let transfer = tokio::spawn(fixture.moving(Move::Transfer, owner_id, "busy"));
    tokio::time::timeout(STEP, held.reached.notified())
        .await
        .expect("the transfer moves its bytes");

    assert_eq!(fixture.rename("busy", "other").await, 409);
    assert_eq!(
        fixture
            .status(
                reqwest::Method::DELETE,
                &format!("repos/{OWNER}/busy"),
                serde_json::json!({})
            )
            .await,
        409
    );

    held.released.notify_one();
    transfer.await.unwrap().expect("the transfer goes on");
    assert!(fixture.is_live(repo_id).await);
    fixture
        .assert_whole_at((DESTINATION, "busy"), (OWNER, "busy"), "after the refusals")
        .await;
}

/// Finishing a dead deletion of an account meets one of its repositories in
/// somebody else's hands. The account stays claimed for the pass after that: to
/// open it would give up a deletion that has already taken other repositories.
#[tokio::test]
async fn a_retirement_waits_for_a_repository_somebody_is_working_on() {
    use rg_core::operation_lock::Subject;

    let fixture = Fixture::new().await;
    // The git of a mirror pass can have outlived the same server.
    let at_work = [Subject::Repository, Subject::MirrorClone];
    for (name, how, subject) in [
        ("patient", Retirement::OwnAccount, at_work[0]),
        ("patient-org", Retirement::OwnOrganization, at_work[0]),
        ("patient-git", Retirement::OwnAccount, at_work[1]),
        ("patient-git-org", Retirement::OwnOrganization, at_work[1]),
    ] {
        let doomed = fixture.doomed(how, name).await;
        fixture
            .kill_only(fixture.retirement(&doomed), 1)
            .await
            .expect("the namespace is claimed");
        let busy = rg_core::operation_lock::take(&fixture.state.repo_root, subject(doomed.repo_id))
            .await
            .expect("take the lock of its repository");

        let report = fixture.watch().await;
        assert_eq!(report.finished_retirements, 0, "{name}: {report:?}");
        assert_eq!(fixture.claimed(&doomed).await, Some(true), "{name}");
        assert!(fixture.is_live(doomed.repo_id).await, "{name}");

        drop(busy);
        let report = fixture.watch().await;
        assert_eq!(report.finished_retirements, 1, "{name}: {report:?}");
        assert!(fixture.assert_deleted_or_open(&doomed, name).await);
    }
}

/// The next operation on the repository does not wait for a pass: it first
/// brings home what the failed one left.
#[tokio::test]
async fn an_operation_first_settles_what_a_failed_one_left() {
    let (fixture, owner_id) = Fixture::new_with_destination().await;
    fixture.repository("again").await;
    let transfer = fixture.moving(Move::Transfer, owner_id, "again");
    fixture
        .fail_without_restoring("again", "owner_id, org_id", transfer)
        .await;

    fixture
        .moving(Move::Transfer, owner_id, "again")
        .await
        .expect("the second transfer goes through");

    fixture
        .assert_whole_at(
            (DESTINATION, "again"),
            (OWNER, "again"),
            "transferred at the second attempt",
        )
        .await;
}

/// While the bytes cannot be put back, no other move may start: the entry of the
/// first would take the bytes of the second away.
#[tokio::test]
async fn a_repository_with_bytes_astray_is_not_moved_again() {
    let (fixture, owner_id) = Fixture::new_with_destination().await;
    fixture.repository("astray").await;
    let transfer = fixture.moving(Move::Transfer, owner_id, "astray");
    fixture
        .fail_without_restoring("astray", "owner_id, org_id", transfer)
        .await;
    fixture.storage.refuse_moves_to(Some("packages/cutter/"));

    assert_eq!(fixture.rename("astray", "elsewhere").await, 409);

    fixture.storage.refuse_moves_to(None);
    assert_eq!(fixture.rename("astray", "elsewhere").await, 200);
    fixture
        .assert_whole_at(
            (OWNER, "elsewhere"),
            (OWNER, "astray"),
            "renamed once the bytes were back",
        )
        .await;
}

/// Neither may a deletion: it would drop the row, and with it the only sign that
/// the bytes the first attempt left aside still have an owner.
#[tokio::test]
async fn a_repository_with_bytes_astray_is_not_deleted() {
    let fixture = Fixture::new().await;
    let repo_id = fixture.repository("astray").await;
    let deletion = fixture.deletion(fixture.row(repo_id).await);
    fixture
        .fail_without_restoring("astray", "deleted_at", deletion)
        .await;
    fixture.storage.refuse_moves_to(Some("packages/cutter/"));

    assert_eq!(fixture.delete("astray").await, 409);
    assert!(fixture.is_live(repo_id).await);

    fixture.storage.refuse_moves_to(None);
    assert_eq!(fixture.delete("astray").await, 200);
    fixture
        .assert_deleted(repo_id, "astray", "deleted once the bytes were back")
        .await;
    fixture.assert_journal_is_empty("deleted").await;
}

/// Bytes that are home and an entry that still says otherwise are not the end of
/// an operation. Were another one to begin, a pass would later read the entry
/// against an address it was not written for.
#[tokio::test]
async fn an_operation_waits_until_the_entry_of_the_last_one_is_gone() {
    let (fixture, _) = Fixture::new_with_destination().await;
    let repo_id = fixture.repository("first").await;
    fixture
        .storage
        .refuse_deletions_of(Some("_deleted/journal/"));
    assert_eq!(fixture.rename("first", "second").await, 200);

    assert_eq!(fixture.rename("second", "third").await, 409);
    assert_eq!(fixture.delete("second").await, 409);
    assert!(fixture.is_live(repo_id).await);
    assert!(fixture.git_dir(OWNER, "second").is_dir());

    fixture.storage.refuse_deletions_of(None);
    assert_eq!(fixture.rename("second", "third").await, 200);
    fixture
        .assert_whole_at(
            (OWNER, "third"),
            (OWNER, "second"),
            "renamed once the entry was gone",
        )
        .await;
}

/// Which way the last transaction of an operation goes, when its own server
/// does not hear of it.
#[derive(Clone, Copy, Debug)]
enum Outcome {
    Commits,
    RollsBack,
}

impl Fixture {
    async fn delete(&self, name: &str) -> u16 {
        self.status(
            reqwest::Method::DELETE,
            &format!("repos/{OWNER}/{name}"),
            serde_json::json!({}),
        )
        .await
    }

    /// The statement that gives `repo_id` to the organization, or deletes it.
    async fn row_change(&self, deletes: bool, repo_id: i64) -> String {
        if deletes {
            return format!(
                "UPDATE repositories SET deleted_at = '2026-01-01 00:00:00' WHERE id = {repo_id}"
            );
        }
        let destination = rg_db::ops::org_ops::get_org_by_name(&self.state.db, DESTINATION)
            .await
            .unwrap()
            .expect("the destination")
            .id;
        format!("UPDATE repositories SET org_id = {destination} WHERE id = {repo_id}")
    }

    /// Run `operation` up to its first step after the journal entry, make its
    /// own change to the row there, and answer its transaction with an error:
    /// what a server sees whose connection was lost with the `COMMIT` on it.
    ///
    /// What the creation of a repository leaves running writes to the same
    /// database and the same store. It is over first, so that no other writer
    /// decides how long the operation waits, or takes the stop meant for it.
    async fn lose_the_answer<T: Send + 'static>(
        &self,
        operation: impl Future<Output = anyhow::Result<T>> + Send + 'static,
        row_change: &str,
        columns: &str,
    ) -> anyhow::Result<T> {
        self.drain().await;
        let held = self.storage.arm(FIRST_CALL_AFTER_THE_JOURNAL);
        let task = tokio::spawn(operation);
        tokio::time::timeout(STEP, held.reached.notified())
            .await
            .expect("the operation moves its bytes");
        self.sql(row_change).await;
        self.refuse_updates_of(columns).await;
        held.released.notify_one();
        let ended = tokio::time::timeout(STEP, task)
            .await
            .expect("the operation goes on")
            .expect("the operation panicked");
        self.sql("DROP TRIGGER refuse_the_row").await;
        ended
    }
}

/// An error from a `COMMIT` does not say that nothing was committed. The row
/// does, and a move or deletion it confirms is carried to its end.
#[tokio::test]
async fn an_operation_whose_commit_answer_was_lost_goes_by_the_row() {
    let (fixture, owner_id) = Fixture::new_with_destination().await;

    let moved = fixture.repository("moved").await;
    let ended = fixture
        .lose_the_answer(
            fixture.moving(Move::Transfer, owner_id, "moved"),
            &fixture.row_change(false, moved).await,
            "owner_id",
        )
        .await;
    fixture
        .assert_whole_at(
            (DESTINATION, "moved"),
            (OWNER, "moved"),
            &format!(
                "a transfer that ended with {:?}",
                ended.as_ref().map(|_| ())
            ),
        )
        .await;
    ended.expect("the transfer went through");

    let deleted = fixture.repository("deleted").await;
    let ended = fixture
        .lose_the_answer(
            fixture.deletion(fixture.row(deleted).await),
            &fixture.row_change(true, deleted).await,
            "deleted_at",
        )
        .await;
    let at = format!("a deletion that ended with {ended:?}");
    fixture.assert_deleted(deleted, "deleted", &at).await;
    fixture.assert_journal_is_empty(&at).await;
    assert_eq!(fixture.tombstones().await, Vec::<String>::new(), "{at}");
    ended.expect("the deletion went through");
}

/// As long as the database does not say what became of the row, a server that is
/// alive takes nothing back either. Its bytes, its journal entry and its lease
/// stay for the pass that gets an answer.
async fn an_unanswered_operation_is_left_to_recovery(deletes: bool, outcome: Outcome) {
    let (fixture, owner_id) = Fixture::new_with_destination().await;
    let repo_id = fixture.repository("open").await;
    let row_change = fixture.row_change(deletes, repo_id).await;
    fixture.drain().await;
    let held = fixture.storage.arm(FIRST_CALL_AFTER_THE_JOURNAL);
    let operation = if deletes {
        tokio::spawn(fixture.deletion(fixture.row(repo_id).await))
    } else {
        let transfer = fixture.moving(Move::Transfer, owner_id, "open");
        tokio::spawn(async move { transfer.await.map(|_| ()) })
    };
    tokio::time::timeout(STEP, held.reached.notified())
        .await
        .expect("the operation moves its bytes");
    // Whoever writes has the whole database on SQLite, so this stands both for
    // the transaction whose end is open and for the database that is busy.
    let in_flight = fixture.state.db.begin().await.unwrap();
    in_flight.execute_unprepared(&row_change).await.unwrap();
    held.released.notify_one();

    let at = format!("deletes: {deletes}, {outcome:?}");
    let ended = tokio::time::timeout(STEP, operation)
        .await
        .expect("the operation gives up")
        .expect("the operation panicked");
    assert!(ended.is_err(), "{at}: it was told nothing and said it knew");
    assert!(
        !fixture.git_dir(OWNER, "open").exists() && !fixture.package_is_at(OWNER, "open").await,
        "{at}: bytes were taken back on a guess"
    );
    let open = deletion_recovery::journalled_deletion_ids(&deletion_recovery::journal_at(
        &fixture.state.repo_root,
    ))
    .await
    .unwrap();
    assert_eq!(open.len(), 1, "{at}: only the entry knows where they are");
    assert_eq!(fixture.leases().await.len(), usize::from(!deletes), "{at}");

    match outcome {
        Outcome::Commits => in_flight.commit().await.unwrap(),
        Outcome::RollsBack => in_flight.rollback().await.unwrap(),
    }
    let report = fixture.watch().await;
    let at = format!("{at}, watched as {report:?}");
    match (outcome, deletes) {
        (Outcome::RollsBack, _) => {
            fixture
                .assert_whole_at((OWNER, "open"), (DESTINATION, "open"), &at)
                .await;
        }
        (Outcome::Commits, false) => {
            fixture
                .assert_whole_at((DESTINATION, "open"), (OWNER, "open"), &at)
                .await;
        }
        (Outcome::Commits, true) => {
            fixture.assert_deleted(repo_id, "open", &at).await;
            fixture.assert_journal_is_empty(&at).await;
        }
    }
}

#[tokio::test]
async fn an_unanswered_transfer_is_left_to_recovery() {
    tokio::join!(
        an_unanswered_operation_is_left_to_recovery(false, Outcome::Commits),
        an_unanswered_operation_is_left_to_recovery(false, Outcome::RollsBack),
    );
}

#[tokio::test]
async fn an_unanswered_deletion_is_left_to_recovery() {
    tokio::join!(
        an_unanswered_operation_is_left_to_recovery(true, Outcome::Commits),
        an_unanswered_operation_is_left_to_recovery(true, Outcome::RollsBack),
    );
}

/// The same repository the pass is working on is not renamed under its hands.
#[tokio::test]
async fn a_repository_whose_images_are_being_folded_is_not_renamed() {
    let fixture = Fixture::new().await;
    let repo_id = fixture.repository("Images").await;
    let layer = fixture.layer(repo_id, "Images", "images").await;
    let held = fixture.storage.arm(1);
    let pass = fixture.fold();
    tokio::time::timeout(STEP, held.reached.notified())
        .await
        .expect("the pass moves the images");

    assert_eq!(fixture.rename("Images", "pictures").await, 409);

    held.released.notify_one();
    pass.await.expect("the pass ends");
    fixture
        .assert_layer_is_at(&layer, "Images", "after the pass")
        .await;
    assert_eq!(fixture.rename("Images", "pictures").await, 200);
    fixture
        .assert_layer_is_at(&layer, "pictures", "after the rename")
        .await;
}
