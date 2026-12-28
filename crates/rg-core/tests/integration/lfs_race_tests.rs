//! card_a4d189b0974c: removing unused LFS objects, committing a pointer and
//! forking, each while another of them is under way.
//!
//! What has to hold whichever comes first: a file on a branch that names an
//! object the repository stored still has that object, and a fork that was
//! reported as made has every object its history names.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use futures::future::BoxFuture;
use rg_core::blob_storage::{
    BlobKey, BlobMetadata, BlobStorage, BlobStorageError, LocalBlobStorage, Result as Stored,
};
use rg_core::lfs::service::{lfs_object_key, LfsRepository};
use rg_db::entities::{lfs_object, repository, user};
use rg_db::ops::lfs_object_ops;
use sea_orm::{ConnectionTrait, DatabaseConnection, Set};
use sha2::{Digest, Sha256};

const REPO: &str = "assets";

fn oid_of(payload: &[u8]) -> String {
    hex::encode(Sha256::digest(payload))
}

fn pointer_to(payload: &[u8]) -> String {
    format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize {}\n",
        oid_of(payload),
        payload.len()
    )
}

type Hook = Box<dyn FnOnce() -> BoxFuture<'static, ()> + Send>;

/// The instance's storage, with something else happening right before the first
/// object is deleted or shared with another repository.
struct Interrupted {
    inner: LocalBlobStorage,
    before_delete: Mutex<Option<Hook>>,
    before_share: Mutex<Option<Hook>>,
    refuses_to_delete: AtomicBool,
    /// How long every deletion takes.
    deletes_in: std::time::Duration,
}

impl Interrupted {
    fn new(repo_root: &Path) -> Self {
        Self {
            inner: LocalBlobStorage::new(repo_root),
            before_delete: Mutex::new(None),
            before_share: Mutex::new(None),
            refuses_to_delete: AtomicBool::new(false),
            deletes_in: std::time::Duration::ZERO,
        }
    }

    async fn run(hook: &Mutex<Option<Hook>>) {
        let hook = hook.lock().unwrap().take();
        if let Some(hook) = hook {
            hook().await;
        }
    }
}

impl BlobStorage for Interrupted {
    fn backend_name(&self) -> &'static str {
        "interrupted"
    }

    fn put<'a>(&'a self, key: &'a BlobKey, data: &'a [u8]) -> BoxFuture<'a, Stored<BlobMetadata>> {
        self.inner.put(key, data)
    }

    fn put_file<'a>(
        &'a self,
        key: &'a BlobKey,
        source: &'a Path,
    ) -> BoxFuture<'a, Stored<BlobMetadata>> {
        self.inner.put_file(key, source)
    }

    fn put_file_shared<'a>(
        &'a self,
        key: &'a BlobKey,
        source: &'a Path,
    ) -> BoxFuture<'a, Stored<BlobMetadata>> {
        Box::pin(async move {
            Self::run(&self.before_share).await;
            self.inner.put_file_shared(key, source).await
        })
    }

    fn get<'a>(&'a self, key: &'a BlobKey) -> BoxFuture<'a, Stored<Vec<u8>>> {
        self.inner.get(key)
    }

    fn metadata<'a>(&'a self, key: &'a BlobKey) -> BoxFuture<'a, Stored<BlobMetadata>> {
        self.inner.metadata(key)
    }

    fn exists<'a>(&'a self, key: &'a BlobKey) -> BoxFuture<'a, Stored<bool>> {
        self.inner.exists(key)
    }

    fn delete<'a>(&'a self, key: &'a BlobKey) -> BoxFuture<'a, Stored<bool>> {
        Box::pin(async move {
            Self::run(&self.before_delete).await;
            tokio::time::sleep(self.deletes_in).await;
            if self.refuses_to_delete.load(Ordering::SeqCst) {
                return Err(BlobStorageError::io(
                    "blob file",
                    key.as_str(),
                    std::io::Error::other("injected refusal to delete"),
                ));
            }
            self.inner.delete(key).await
        })
    }

    fn list<'a>(&'a self, prefix: Option<&'a BlobKey>) -> BoxFuture<'a, Stored<Vec<BlobMetadata>>> {
        self.inner.list(prefix)
    }

    fn local_path(&self, key: &BlobKey) -> Option<PathBuf> {
        self.inner.local_path(key)
    }
}

#[derive(Clone)]
struct Fixture {
    db: DatabaseConnection,
    repo_root: PathBuf,
    owner: user::Model,
    repo: repository::Model,
}

async fn person(db: &DatabaseConnection, name: &str) -> user::Model {
    rg_db::ops::user_ops::create_user(db, name, &format!("{name}@example.invalid"), "", name)
        .await
        .expect("create a user")
}

/// `source/assets` with one ordinary commit on `main`.
async fn fixture(directory: &Path) -> Fixture {
    let db = crate::common::migrated_sqlite(&directory.join("test.db"), 4).await;
    let repo_root = directory.join("repos");
    let owner = person(&db, "source").await;
    let repo =
        rg_core::repo::service::create_repo(&db, owner.id, REPO, None, false, &repo_root, None)
            .await
            .expect("create the source repository");
    let fixture = Fixture {
        db,
        repo_root,
        owner,
        repo,
    };
    fixture
        .commit("README.md", "nothing large here\n")
        .await
        .expect("the first commit");
    fixture
}

impl Fixture {
    /// Commit a new file to `main` the way the Contents API does.
    async fn commit(&self, path: &str, content: &str) -> anyhow::Result<String> {
        rg_core::repo::service::create_or_update_file(
            &self.db,
            self.repo.id,
            self.owner.id,
            &self.owner.username,
            REPO,
            path,
            content,
            &format!("add {path}"),
            "main",
            None,
            None,
            &self.owner.username,
            &self.owner.email,
            &self.repo_root,
        )
        .await
        .map(|outcome| outcome.commit_sha)
    }

    fn head(&self) -> Option<String> {
        rg_core::repo::service::try_get_branch_sha(
            &self.repo_root.join(format!("source/{REPO}.git")),
            "main",
        )
        .expect("read main")
    }

    /// Store `payload` in the source, two days ago.
    async fn store(&self, payload: &[u8]) -> lfs_object::Model {
        let oid = oid_of(payload);
        let key = lfs_object_key("source", REPO, &oid, false).unwrap();
        LocalBlobStorage::new(&self.repo_root)
            .put(&key, payload)
            .await
            .expect("store the bytes");
        lfs_object_ops::create(
            &self.db,
            lfs_object::ActiveModel {
                id: sea_orm::NotSet,
                repo_id: Set(self.repo.id),
                oid: Set(oid),
                size: Set(payload.len() as i64),
                uploaded: Set(true),
                created_at: Set(chrono::Utc::now() - chrono::Duration::days(2)),
                publisher_token: Set(None),
                publisher_since: Set(None),
                last_claimed_at: Set(None),
            },
        )
        .await
        .expect("record the object")
    }

    async fn fork(
        &self,
        source_owner: &str,
        source: &repository::Model,
        forker: &user::Model,
        storage: &dyn BlobStorage,
    ) -> anyhow::Result<repository::Model> {
        rg_core::repo::service::fork_repo(
            &self.db,
            forker.id,
            None,
            None,
            source_owner,
            source,
            storage,
            &self.repo_root,
            &Default::default(),
        )
        .await
        .map(|forked| forked.repo)
    }

    /// Whether `owner/assets`, repository `repo_id`, would serve `payload`.
    async fn serves(&self, owner: &str, repo_id: i64, payload: &[u8]) -> bool {
        let oid = oid_of(payload);
        let row = lfs_object_ops::find_by_repo_and_oid(&self.db, repo_id, &oid)
            .await
            .expect("look the object up");
        let key = lfs_object_key(owner, REPO, &oid, false).unwrap();
        let bytes = LocalBlobStorage::new(&self.repo_root).get(&key).await;
        row.is_some_and(|row| row.uploaded) && bytes.is_ok_and(|bytes| bytes == payload)
    }
}

/// The refs were read once, before the first object went. A pointer committed
/// after that, to an object whose turn was still to come, lost its object.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pointer_committed_while_objects_are_removed_keeps_its_object() {
    let directory = tempfile::tempdir().unwrap();
    let fixture = fixture(directory.path()).await;
    let mut payloads = [
        b"an object nobody needs".as_slice(),
        b"an object nobody needed until a moment ago".as_slice(),
    ];
    // Objects are removed in the order of their ids: the second is the one
    // whose turn comes after the interruption.
    payloads.sort_by_key(|payload| oid_of(payload));
    let [_, wanted] = payloads;
    for payload in payloads {
        fixture.store(payload).await;
    }
    let storage = Interrupted::new(&fixture.repo_root);
    let committing = fixture.clone();
    let (commit, committed) = tokio::sync::oneshot::channel();
    *storage.before_delete.lock().unwrap() = Some(Box::new(move || {
        Box::pin(async move {
            let mut work =
                tokio::spawn(
                    async move { committing.commit("wanted.bin", &pointer_to(wanted)).await },
                );
            // It is done by now, or waits for the clean-up.
            let soon = std::time::Duration::from_secs(2);
            drop(tokio::time::timeout(soon, &mut work).await);
            commit.send(work).ok();
        })
    }));

    let before = fixture.head();
    rg_core::lfs::gc::prune(
        &fixture.db,
        &storage,
        &fixture.repo_root,
        LfsRepository {
            id: fixture.repo.id,
            owner: "source",
            name: REPO,
        },
        &fixture.repo_root.join(format!("source/{REPO}.git")),
        &payloads.map(oid_of),
        chrono::Utc::now(),
    )
    .await
    .expect("remove what nothing needs");

    assert!(
        storage.before_delete.lock().unwrap().is_none(),
        "nothing was removed, so nothing was interrupted"
    );
    // Refused or not, whichever the server likes better.
    let committed = committed.await.unwrap();
    if !committed.is_finished() {
        drop(committed.await.unwrap());
    }
    let committed = fixture.head() != before;
    assert!(
        !committed || fixture.serves("source", fixture.repo.id, wanted).await,
        "main names an object that was removed after the commit"
    );
}

/// Between its lease and its row's end an object is still recorded as stored
/// while its bytes go. A pointer to it must not reach a branch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pointer_to_an_object_being_removed_is_refused() {
    let directory = tempfile::tempdir().unwrap();
    let fixture = fixture(directory.path()).await;
    let payload = b"on its way out";
    let row = fixture.store(payload).await;
    assert!(lfs_object_ops::lease_unused_for_removal(
        &fixture.db,
        fixture.repo.id,
        row.id,
        "removal",
        chrono::Utc::now() - rg_core::lfs::gc::ORPHAN_GRACE,
    )
    .await
    .unwrap());

    let before = fixture.head();
    // The second is no pointer to git-lfs until a checkout reads it: padded
    // past the size it scans.
    for (path, content) in [
        ("plain.bin", pointer_to(payload)),
        (
            "padded.bin",
            format!("{}{}", pointer_to(payload), " ".repeat(2000)),
        ),
    ] {
        let error = fixture
            .commit(path, &content)
            .await
            .expect_err("the object is being removed");
        assert!(error.is::<rg_core::error::Conflict>(), "{path}: {error:#}");
        assert_eq!(fixture.head(), before, "{path}: main moved");
    }

    // An object that was never here is nobody's to protect: such a pointer is
    // what a commit made before its upload looks like.
    fixture
        .commit("never.bin", &pointer_to(b"never uploaded"))
        .await
        .expect("a pointer to an object that was never stored");
}

/// A clean-up whose server is told to stop, or whose task panics, right where the
/// bytes go. Nobody can tell whether they did, so the row must stop promising
/// them, and the object must be free for its next upload.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_removal_cut_short_at_the_bytes_leaves_a_row_that_promises_nothing() {
    let directory = tempfile::tempdir().unwrap();
    let fixture = fixture(directory.path()).await;
    let payload = b"half removed";
    let row = fixture.store(payload).await;
    let storage = Interrupted::new(&fixture.repo_root);
    let (reached, at_the_bytes) = tokio::sync::oneshot::channel();
    *storage.before_delete.lock().unwrap() = Some(Box::new(move || {
        Box::pin(async move {
            reached.send(()).ok();
            std::future::pending().await
        })
    }));
    let object = || async {
        lfs_object_ops::find_by_repo_and_oid(&fixture.db, fixture.repo.id, &row.oid)
            .await
            .unwrap()
            .expect("the object's row")
    };

    let repo_path = fixture.repo_root.join(format!("source/{REPO}.git"));
    tokio::select! {
        pruned = rg_core::lfs::gc::prune(
            &fixture.db,
            &storage,
            &fixture.repo_root,
            LfsRepository {
                id: fixture.repo.id,
                owner: "source",
                name: REPO,
            },
            &repo_path,
            std::slice::from_ref(&row.oid),
            chrono::Utc::now(),
        ) => panic!("the clean-up went past the bytes: {pruned:?}"),
        reached = at_the_bytes => reached.unwrap(),
    }

    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        while object().await.publisher_token.is_some() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the lease of the removal is never given back");
    assert!(
        !object().await.uploaded,
        "the row still promises bytes that may be gone"
    );
}

/// card_033274aa098f: a pass of a mirror that began right after the clean-up had
/// asked for one went on beside it.
#[tokio::test]
async fn no_pass_of_a_mirror_begins_while_objects_are_removed() {
    use rg_core::operation_lock::{take_if_free, Subject};

    let directory = tempfile::tempdir().unwrap();
    let fixture = fixture(directory.path()).await;
    let row = fixture.store(b"an object nobody needs").await;
    let storage = Interrupted::new(&fixture.repo_root);
    let (tell, could_begin) = tokio::sync::oneshot::channel();
    let clone = Subject::MirrorClone(fixture.repo.id);
    let repo_root = fixture.repo_root.clone();
    *storage.before_delete.lock().unwrap() = Some(Box::new(move || {
        Box::pin(async move {
            let pass = take_if_free(&repo_root, clone).await.unwrap();
            tell.send(pass.is_some()).ok();
        })
    }));
    let pruned = rg_core::lfs::gc::prune(
        &fixture.db,
        &storage,
        &fixture.repo_root,
        LfsRepository {
            id: fixture.repo.id,
            owner: "source",
            name: REPO,
        },
        &fixture.repo_root.join(format!("source/{REPO}.git")),
        std::slice::from_ref(&row.oid),
        chrono::Utc::now(),
    )
    .await
    .unwrap();
    assert_eq!(pruned.deleted, [row.oid]);
    assert!(!could_begin.await.unwrap(), "a pass could begin meanwhile");
    let after = take_if_free(&fixture.repo_root, clone).await.unwrap();
    assert!(after.is_some(), "the clone is not given back");
}

/// card_033274aa098f: a store that is slow to delete kept everybody out until a
/// hundred objects had gone, longer than anybody waits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_clean_up_lets_others_in_between() {
    let directory = tempfile::tempdir().unwrap();
    let fixture = fixture(directory.path()).await;
    let mut oids = Vec::new();
    for payload in [b"one".as_slice(), b"two", b"three", b"four"] {
        oids.push(fixture.store(payload).await.oid);
    }
    let mut storage = Interrupted::new(&fixture.repo_root);
    // Two keys an object: more than a second for each of them.
    storage.deletes_in = std::time::Duration::from_millis(600);
    let committing = fixture.clone();
    let (commit, committed) = tokio::sync::oneshot::channel();
    *storage.before_delete.lock().unwrap() = Some(Box::new(move || {
        Box::pin(async move {
            let work = async move {
                committing.commit("notes.md", "written meanwhile\n").await?;
                let left = lfs_object_ops::list_by_repo(&committing.db, committing.repo.id);
                Ok::<_, anyhow::Error>(left.await?.len())
            };
            commit.send(tokio::spawn(work)).ok();
        })
    }));
    let pruned = rg_core::lfs::gc::prune(
        &fixture.db,
        &storage,
        &fixture.repo_root,
        LfsRepository {
            id: fixture.repo.id,
            owner: "source",
            name: REPO,
        },
        &fixture.repo_root.join(format!("source/{REPO}.git")),
        &oids,
        chrono::Utc::now(),
    )
    .await
    .unwrap();
    let left = committed.await.unwrap().await.unwrap().unwrap();
    assert!(left > 0, "the commit waited for the whole clean-up");
    // What was left goes in the end, or hears why not.
    assert_eq!(pruned.deleted.len() + pruned.kept.len(), oids.len());
    assert!(!pruned.deleted.is_empty(), "{pruned:?}");
}

/// Where the process of the test below that cleans up finds the instance.
const CLEANS_UP_IN: &str = "PLOMBIR_TEST_LFS_CLEANS_UP_IN";

/// card_033274aa098f: a clean-up that stands still where the bytes go outlives
/// its lease. An upload on another server took the lease over, stored the object
/// again, and lost it when the clean-up went on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_object_stored_again_outlives_a_stalled_clean_up_of_another_server() {
    const PAYLOAD: &[u8] = b"needed again after all";
    const SOON: std::time::Duration = std::time::Duration::from_secs(60);
    async fn appears(file: PathBuf) {
        while !file.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    if let Some(directory) = std::env::var_os(CLEANS_UP_IN) {
        let directory = PathBuf::from(directory);
        let db = rg_db::connect_with_pool(
            &format!("sqlite://{}", directory.join("test.db").display()),
            rg_db::TEST_CONNECT_TIMEOUT_SECS,
            60,
            4,
        )
        .await
        .unwrap();
        let repo_root = directory.join("repos");
        let repo = rg_core::repo::service::find_repo_by_owner_name(&db, "source", REPO)
            .await
            .unwrap()
            .unwrap();
        let storage = Interrupted::new(&repo_root);
        *storage.before_delete.lock().unwrap() = Some(Box::new(move || {
            Box::pin(async move {
                std::fs::write(directory.join("started"), "").unwrap();
                tokio::time::timeout(SOON, appears(directory.join("finish")))
                    .await
                    .expect("the test is over");
            })
        }));
        let pruned = rg_core::lfs::gc::prune(
            &db,
            &storage,
            &repo_root,
            LfsRepository {
                id: repo.id,
                owner: "source",
                name: REPO,
            },
            &repo_root.join(format!("source/{REPO}.git")),
            &[oid_of(PAYLOAD)],
            chrono::Utc::now(),
        )
        .await;
        pruned.unwrap();
        return;
    }

    let directory = tempfile::tempdir().unwrap();
    let fixture = fixture(directory.path()).await;
    fixture.store(PAYLOAD).await;
    let mut server = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "lfs_race_tests::an_object_stored_again_outlives_a_stalled_clean_up_of_another_server",
        ])
        .env(CLEANS_UP_IN, directory.path())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    tokio::time::timeout(SOON, appears(directory.path().join("started")))
        .await
        .expect("the other server never got to the bytes");
    fixture
        .db
        .execute_unprepared("UPDATE lfs_objects SET publisher_since = '2020-01-01T00:00:00Z'")
        .await
        .unwrap();

    let spool = fixture.repo_root.join("upload.tmp");
    std::fs::write(&spool, PAYLOAD).unwrap();
    let uploading = fixture.clone();
    let mut upload = tokio::spawn(async move {
        rg_core::lfs::service::store_object_from_file(
            &uploading.db,
            uploading.repo.id,
            &LocalBlobStorage::new(&uploading.repo_root),
            &uploading.repo_root,
            &oid_of(PAYLOAD),
            &spool,
            PAYLOAD.len() as i64,
        )
        .await
    });
    // It waits for the clean-up, or is done before that goes on.
    let early = tokio::time::timeout(std::time::Duration::from_secs(2), &mut upload).await;
    std::fs::write(directory.path().join("finish"), "").unwrap();
    assert!(server.wait().unwrap().success(), "the clean-up failed");
    match early {
        Ok(stored) => stored,
        Err(_) => upload.await,
    }
    .unwrap()
    .expect("the upload is taken");

    let row = lfs_object_ops::find_by_repo_and_oid(&fixture.db, fixture.repo.id, &oid_of(PAYLOAD))
        .await
        .unwrap()
        .expect("the upload recorded the object");
    assert!(row.uploaded);
    let key = lfs_object_key("source", REPO, &oid_of(PAYLOAD), true).unwrap();
    let stored = LocalBlobStorage::new(&fixture.repo_root).exists(&key).await;
    assert!(
        stored.unwrap(),
        "the row promises an object that the clean-up deleted after it was stored again"
    );
}

/// What a force-push and a clean-up between the clone and the copy of its LFS
/// objects leave: the clone names an object its source has let go. The trigger
/// stands in for the clean-up, on the statement that used to come first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fork_that_was_made_has_what_its_source_removed_meanwhile() {
    let directory = tempfile::tempdir().unwrap();
    let fixture = fixture(directory.path()).await;
    let payload = b"in the clone, and gone from the source";
    fixture.store(payload).await;
    fixture
        .commit("large.bin", &pointer_to(payload))
        .await
        .expect("commit the pointer");
    fixture
        .db
        .execute_unprepared(
            "CREATE TRIGGER clean_up_the_source AFTER INSERT ON repositories \
             WHEN NEW.origin_repo_id IS NOT NULL \
             BEGIN DELETE FROM lfs_objects WHERE repo_id = NEW.origin_repo_id; END",
        )
        .await
        .expect("install the trigger");

    let forker = person(&fixture.db, "forker").await;
    let storage = LocalBlobStorage::new(&fixture.repo_root);
    let forked = fixture
        .fork("source", &fixture.repo, &forker, &storage)
        .await;

    if let Ok(forked) = forked {
        assert!(
            fixture.serves("forker", forked.id, payload).await,
            "the fork was reported as made without an object its history names"
        );
    }
}

/// A fork could be forked while its own objects were still on their way, and
/// the second one was then made, for good, without them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fork_of_a_fork_that_is_still_being_made_is_not_left_without_objects() {
    let directory = tempfile::tempdir().unwrap();
    let fixture = fixture(directory.path()).await;
    let payload = b"passed on twice";
    fixture.store(payload).await;
    fixture
        .commit("large.bin", &pointer_to(payload))
        .await
        .expect("commit the pointer");
    let first_forker = person(&fixture.db, "first").await;
    let second_forker = person(&fixture.db, "second").await;

    let storage = Interrupted::new(&fixture.repo_root);
    let early = std::sync::Arc::new(Mutex::new(None));
    let (nested, seen, forker) = (fixture.clone(), early.clone(), second_forker.clone());
    *storage.before_share.lock().unwrap() = Some(Box::new(move || {
        Box::pin(async move {
            let found = rg_core::repo::service::find_repo_by_owner_name(&nested.db, "first", REPO)
                .await
                .expect("look the first fork up");
            if let Some(first) = found {
                let storage = LocalBlobStorage::new(&nested.repo_root);
                let forked = nested.fork("first", &first, &forker, &storage).await;
                *seen.lock().unwrap() = forked.ok();
            }
        })
    }));

    let first = fixture
        .fork("source", &fixture.repo, &first_forker, &storage)
        .await
        .expect("the first fork");
    assert!(
        storage.before_share.lock().unwrap().is_none(),
        "the first fork received no object, so nothing was interrupted"
    );
    assert!(fixture.serves("first", first.id, payload).await);

    // Refused while the first was being made: it is possible now.
    let early = early.lock().unwrap().take();
    let second = match early {
        Some(second) => second,
        None => fixture
            .fork(
                "first",
                &first,
                &second_forker,
                &LocalBlobStorage::new(&fixture.repo_root),
            )
            .await
            .expect("the second fork"),
    };
    assert!(
        fixture.serves("second", second.id, payload).await,
        "the fork of a fork was made without an object its history names"
    );
}

/// The source says it stores an object whose bytes are gone. A fork would
/// answer `404` for it from its first day, so there is none, and nothing of the
/// attempt stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fork_that_would_lack_an_object_is_refused_and_leaves_nothing() {
    let directory = tempfile::tempdir().unwrap();
    let fixture = fixture(directory.path()).await;
    let storage = LocalBlobStorage::new(&fixture.repo_root);
    let mut payloads = [b"still here".as_slice(), b"lost by its storage".as_slice()];
    // The one that is there is copied first.
    payloads.sort_by_key(|payload| oid_of(payload));
    let [present, lost] = payloads;
    for (path, payload) in [("a.bin", present), ("b.bin", lost)] {
        fixture.store(payload).await;
        fixture
            .commit(path, &pointer_to(payload))
            .await
            .expect("commit the pointer");
    }
    let key = lfs_object_key("source", REPO, &oid_of(lost), false).unwrap();
    assert!(storage.delete(&key).await.unwrap());

    let forker = person(&fixture.db, "forker").await;
    let error = fixture
        .fork("source", &fixture.repo, &forker, &storage)
        .await
        .expect_err("the fork would lack an object");

    let conflict = error
        .downcast_ref::<rg_core::error::Conflict>()
        .unwrap_or_else(|| panic!("not a conflict: {error:#}"));
    assert!(conflict.to_string().contains(&oid_of(lost)), "{conflict}");
    let copied = lfs_object_key("forker", REPO, &oid_of(present), false).unwrap();
    assert!(!storage.exists(&copied).await.unwrap(), "a copy was left");
    assert!(!fixture
        .repo_root
        .join(format!("forker/{REPO}.git"))
        .exists());
    assert!(
        rg_core::repo::service::find_repo_by_owner_name(&fixture.db, "forker", REPO)
            .await
            .unwrap()
            .is_none()
    );
}

/// Whoever took the name while the objects were copied has the same keys. What
/// is under them may be theirs by now and is not the loser's to delete.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fork_that_loses_its_name_leaves_the_winner_s_objects() {
    let directory = tempfile::tempdir().unwrap();
    let fixture = fixture(directory.path()).await;
    let payload = b"wanted by both";
    fixture.store(payload).await;
    fixture
        .commit("large.bin", &pointer_to(payload))
        .await
        .expect("commit the pointer");
    crate::create_unique_race_tests::plant_namespace_conflict(
        &fixture.db,
        "lfs_fork_race",
        "NEW.origin_repo_id IS NOT NULL",
    )
    .await;

    let forker = person(&fixture.db, "forker").await;
    let storage = LocalBlobStorage::new(&fixture.repo_root);
    let error = fixture
        .fork("source", &fixture.repo, &forker, &storage)
        .await
        .expect_err("the name was taken");

    assert!(error.is::<rg_core::error::Conflict>(), "{error:#}");
    let key = lfs_object_key("forker", REPO, &oid_of(payload), false).unwrap();
    assert!(
        storage.exists(&key).await.unwrap(),
        "the loser deleted an object the winner may be serving"
    );
}

/// A `COMMIT` that answers with an error may have gone through all the same.
/// What the fork's row and its LFS rows would then name stays, with the journal
/// entry by which the next start finds out. The deferred constraint makes the
/// `COMMIT` itself fail, and the row written afterwards is the one a lost
/// answer had left behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fork_whose_commit_was_not_confirmed_keeps_what_it_may_need() {
    let directory = tempfile::tempdir().unwrap();
    let fixture = fixture(directory.path()).await;
    let payload = b"named by a row nobody confirmed";
    fixture.store(payload).await;
    fixture
        .commit("large.bin", &pointer_to(payload))
        .await
        .expect("commit the pointer");
    fixture
        .db
        .execute_unprepared(
            "CREATE TABLE commit_outage_parent (id INTEGER PRIMARY KEY); \
             CREATE TABLE commit_outage (parent_id INTEGER \
                 REFERENCES commit_outage_parent (id) DEFERRABLE INITIALLY DEFERRED); \
             CREATE TRIGGER fork_commit_outage AFTER INSERT ON repositories \
             WHEN NEW.origin_repo_id IS NOT NULL \
             BEGIN INSERT INTO commit_outage VALUES (1); END;",
        )
        .await
        .expect("install the fault");

    let forker = person(&fixture.db, "forker").await;
    let storage = LocalBlobStorage::new(&fixture.repo_root);
    let error = fixture
        .fork("source", &fixture.repo, &forker, &storage)
        .await
        .expect_err("the commit failed");
    assert!(!error.is::<rg_core::error::Conflict>(), "{error:#}");

    fixture
        .db
        .execute_unprepared("DROP TRIGGER fork_commit_outage")
        .await
        .expect("remove the fault");
    let now = chrono::Utc::now();
    let forked = rg_db::ops::repo_ops::create_with_lfs_objects(
        &fixture.db,
        None,
        repository::ActiveModel {
            owner_id: Set(forker.id),
            name: Set(REPO.to_string()),
            is_private: Set(false),
            default_branch: Set("main".to_string()),
            stars_count: Set(0),
            forks_count: Set(0),
            origin_repo_id: Set(Some(fixture.repo.id)),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
        vec![(oid_of(payload), payload.len() as i64)],
    )
    .await
    .expect("the row that had been committed");
    let report = rg_core::deletion_recovery::recover_interrupted_storage_at(
        &fixture.db,
        &fixture.repo_root,
        std::time::Duration::ZERO,
    )
    .await;

    assert_eq!(report.kept, 1, "no journal entry was left: {report:?}");
    assert!(
        fixture.serves("forker", forked.id, payload).await,
        "the fork that exists lost an object it names"
    );
    let clone = fixture.repo_root.join(format!("forker/{REPO}.git"));
    let head = rg_core::repo::service::try_get_branch_sha(&clone, "main").expect("read the fork");
    assert_eq!(
        head,
        fixture.head(),
        "the fork that exists lost its history"
    );
}

/// And when the row turns out not to be there, all of the fork goes: the copies
/// of its LFS objects have no row to be found by, so nothing else would ever
/// take them away (card_8e7d85f9d48c).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fork_that_was_not_committed_is_taken_away_with_its_objects() {
    let directory = tempfile::tempdir().unwrap();
    let fixture = fixture(directory.path()).await;
    let payload = b"copied for a row that never came";
    fixture.store(payload).await;
    fixture
        .commit("large.bin", &pointer_to(payload))
        .await
        .expect("commit the pointer");
    fixture
        .db
        .execute_unprepared(
            "CREATE TABLE commit_outage_parent (id INTEGER PRIMARY KEY); \
             CREATE TABLE commit_outage (parent_id INTEGER \
                 REFERENCES commit_outage_parent (id) DEFERRABLE INITIALLY DEFERRED); \
             CREATE TRIGGER fork_commit_outage AFTER INSERT ON repositories \
             WHEN NEW.origin_repo_id IS NOT NULL \
             BEGIN INSERT INTO commit_outage VALUES (1); END;",
        )
        .await
        .expect("install the fault");

    let forker = person(&fixture.db, "forker").await;
    let storage = LocalBlobStorage::new(&fixture.repo_root);
    fixture
        .fork("source", &fixture.repo, &forker, &storage)
        .await
        .expect_err("the commit failed");
    let copy = lfs_object_key("forker", REPO, &oid_of(payload), false).unwrap();
    assert!(
        storage.exists(&copy).await.unwrap(),
        "nobody knew yet whether the fork is there, and its object was gone"
    );

    fixture
        .db
        .execute_unprepared("DROP TRIGGER fork_commit_outage")
        .await
        .expect("remove the fault");
    let report = rg_core::deletion_recovery::recover_interrupted_storage_at(
        &fixture.db,
        &fixture.repo_root,
        std::time::Duration::ZERO,
    )
    .await;

    assert_eq!(report.discarded_creations, 1, "{report:?}");
    assert!(
        !storage.exists(&copy).await.unwrap(),
        "the fork is not there, and the copy of its object stayed"
    );
    let clone = fixture.repo_root.join(format!("forker/{REPO}.git"));
    assert!(!clone.exists(), "the directory of the fork stayed");
    let source = lfs_object_key("source", REPO, &oid_of(payload), false).unwrap();
    assert!(
        storage.exists(&source).await.unwrap(),
        "the source lost an object of its own"
    );
    let forked = fixture
        .fork("source", &fixture.repo, &forker, &storage)
        .await
        .expect("the fork can be made again");
    assert!(fixture.serves("forker", forked.id, payload).await);
}

/// The other side of it: an error before the `COMMIT` leaves no row, so the
/// fork is taken back at once and can be made again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fork_that_failed_before_its_commit_leaves_nothing() {
    let directory = tempfile::tempdir().unwrap();
    let fixture = fixture(directory.path()).await;
    let payload = b"copied for nothing";
    fixture.store(payload).await;
    fixture
        .commit("large.bin", &pointer_to(payload))
        .await
        .expect("commit the pointer");
    fixture
        .db
        .execute_unprepared(
            "CREATE TRIGGER fork_insert_outage BEFORE INSERT ON repositories \
             WHEN NEW.origin_repo_id IS NOT NULL \
             BEGIN SELECT RAISE(ABORT, 'storage is unavailable'); END;",
        )
        .await
        .expect("install the fault");

    let forker = person(&fixture.db, "forker").await;
    let storage = LocalBlobStorage::new(&fixture.repo_root);
    fixture
        .fork("source", &fixture.repo, &forker, &storage)
        .await
        .expect_err("the insert failed");
    let key = lfs_object_key("forker", REPO, &oid_of(payload), false).unwrap();
    assert!(!storage.exists(&key).await.unwrap(), "a copy was left");

    fixture
        .db
        .execute_unprepared("DROP TRIGGER fork_insert_outage")
        .await
        .expect("remove the fault");
    let forked = fixture
        .fork("source", &fixture.repo, &forker, &storage)
        .await
        .expect("nothing stands in the way of the next attempt");
    assert!(fixture.serves("forker", forked.id, payload).await);
}

/// card_fb2695fd780d: a copy that cannot be deleted at that moment is deleted
/// later. No row will ever name it, so the entry of the fork has to stay, and
/// with it the directory that keeps the name of the copy from everybody else.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_objects_of_a_fork_that_failed_go_even_if_not_at_once() {
    for its_row_was_refused in [true, false] {
        let directory = tempfile::tempdir().unwrap();
        let fixture = fixture(directory.path()).await;
        let mut payloads = [
            b"copied before the fork failed".as_slice(),
            b"another object of the same fork".as_slice(),
        ];
        // They are copied in the order of their ids.
        payloads.sort_by_key(|payload| oid_of(payload));
        for (number, payload) in payloads.into_iter().enumerate() {
            fixture.store(payload).await;
            fixture
                .commit(&format!("large-{number}.bin"), &pointer_to(payload))
                .await
                .expect("commit a pointer");
        }
        let storage = Interrupted::new(&fixture.repo_root);
        let lost = lfs_object_key("source", REPO, &oid_of(payloads[1]), false).unwrap();
        if its_row_was_refused {
            fixture
                .db
                .execute_unprepared(
                    "CREATE TRIGGER fork_insert_outage BEFORE INSERT ON repositories \
                     WHEN NEW.origin_repo_id IS NOT NULL \
                     BEGIN SELECT RAISE(ABORT, 'storage is unavailable'); END;",
                )
                .await
                .expect("install the fault");
        } else {
            storage.delete(&lost).await.expect("lose the second object");
        }
        storage.refuses_to_delete.store(true, Ordering::SeqCst);

        let forker = person(&fixture.db, "forker").await;
        fixture
            .fork("source", &fixture.repo, &forker, &storage)
            .await
            .expect_err("the fork cannot be made");
        let copy = lfs_object_key("forker", REPO, &oid_of(payloads[0]), false).unwrap();
        assert!(
            storage.exists(&copy).await.unwrap(),
            "the test needs a copy that stayed"
        );

        let report = rg_core::deletion_recovery::recover_interrupted_storage_at(
            &fixture.db,
            &fixture.repo_root,
            std::time::Duration::ZERO,
        )
        .await;
        assert!(
            !storage.exists(&copy).await.unwrap(),
            "its row was refused: {its_row_was_refused}; a copy made for a fork that failed stays \
             for good: {report:?}"
        );
        assert_eq!(report.failed, 0, "{report:?}");
        assert!(!fixture
            .repo_root
            .join(format!("forker/{REPO}.git"))
            .exists());
    }
}
