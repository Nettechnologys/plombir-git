//! Whose the bytes of an unfinished publication or deletion are, and until when.
//!
//! card_dce72e707736: recovery used to judge an upload by the age of its journal
//! entry. One that took longer than the bound lost its file to another server
//! that was starting, and got its row a moment later. One that was given up, on
//! the other hand, kept its file until somebody restarted a server.
//!
//! card_75fc14888eb1: a deletion that failed and could not put its bytes back
//! closed its journal entry all the same, and nothing knew any more where the
//! bytes of a live row were.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use rg_core::attachment::{create_attachment_from_file, AttachmentTarget};
use rg_core::blob_storage::{
    BlobKey, BlobMetadata, BlobStorage, BlobStorageError, LocalBlobStorage, Result,
};
use rg_core::deletion_recovery::{self, RecoveryReport, RecoveryWatch};
use rg_core::release::service::{create_release, delete_asset, delete_release};
use rg_core::storage_quota::StorageLimits;
use rg_db::entities::{attachment, issue, release, release_asset};
use sea_orm::{ActiveModelTrait as _, ConnectionTrait as _, DatabaseConnection, Set};
use sea_orm::{EntityTrait as _, PaginatorTrait as _};
use tokio::sync::Notify;

/// The line of an operation whose audit log no test here looks at.
fn unlogged() -> rg_core::audit::AuditEvent {
    let nobody = rg_core::audit::AuditActor::none();
    rg_core::audit::AuditEvent::new(&nobody, "test", None, None, None, None, None)
}

const OWNER: &str = "holder";
const REPO: &str = "files";
const BYTES: &[u8] = b"named by nobody yet";

/// How long any one step may take before the test says which one did not happen.
const STEP: Duration = Duration::from_secs(60);

/// A store that can stop a publication between its bytes and its row, and can
/// refuse to take back what a deletion set aside.
struct Store {
    inner: LocalBlobStorage,
    stops_before_a_file: AtomicBool,
    stops_after_a_file: AtomicBool,
    stopped: Notify,
    released: Notify,
    refuses_to_restore: AtomicBool,
    stops_after_setting_aside: AtomicBool,
    refuses_to_empty: AtomicBool,
}

impl Store {
    fn new(root: &Path) -> Arc<Self> {
        Arc::new(Self {
            inner: LocalBlobStorage::new(root),
            stops_before_a_file: AtomicBool::new(false),
            stops_after_a_file: AtomicBool::new(false),
            stopped: Notify::new(),
            released: Notify::new(),
            refuses_to_restore: AtomicBool::new(false),
            stops_after_setting_aside: AtomicBool::new(false),
            refuses_to_empty: AtomicBool::new(false),
        })
    }
}

impl BlobStorage for Store {
    fn backend_name(&self) -> &'static str {
        self.inner.backend_name()
    }

    fn put<'a>(&'a self, key: &'a BlobKey, data: &'a [u8]) -> BoxFuture<'a, Result<BlobMetadata>> {
        self.inner.put(key, data)
    }

    fn put_file<'a>(
        &'a self,
        key: &'a BlobKey,
        source: &'a Path,
    ) -> BoxFuture<'a, Result<BlobMetadata>> {
        Box::pin(async move {
            if self.stops_before_a_file.swap(false, Ordering::SeqCst) {
                self.stopped.notify_one();
                self.released.notified().await;
            }
            let stored = self.inner.put_file(key, source).await;
            if self.stops_after_a_file.swap(false, Ordering::SeqCst) {
                self.stopped.notify_one();
                self.released.notified().await;
            }
            stored
        })
    }

    fn get<'a>(&'a self, key: &'a BlobKey) -> BoxFuture<'a, Result<Vec<u8>>> {
        self.inner.get(key)
    }

    fn metadata<'a>(&'a self, key: &'a BlobKey) -> BoxFuture<'a, Result<BlobMetadata>> {
        self.inner.metadata(key)
    }

    fn exists<'a>(&'a self, key: &'a BlobKey) -> BoxFuture<'a, Result<bool>> {
        self.inner.exists(key)
    }

    fn delete<'a>(&'a self, key: &'a BlobKey) -> BoxFuture<'a, Result<bool>> {
        self.inner.delete(key)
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
            if self.refuses_to_restore.load(Ordering::SeqCst)
                && source.as_str().starts_with("_deleted/")
            {
                return Err(BlobStorageError::io(
                    "blob prefix",
                    source.as_str(),
                    std::io::Error::other("injected refusal to put bytes back"),
                ));
            }
            let moved = self.inner.move_prefix(source, destination).await;
            if self.stops_after_setting_aside.swap(false, Ordering::SeqCst) {
                self.stopped.notify_one();
                self.released.notified().await;
            }
            moved
        })
    }

    fn delete_prefix<'a>(&'a self, prefix: &'a BlobKey) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async move {
            if self.refuses_to_empty.load(Ordering::SeqCst)
                && prefix.as_str().starts_with("releases/")
            {
                return Err(BlobStorageError::io(
                    "blob prefix",
                    prefix.as_str(),
                    std::io::Error::other("injected refusal to delete"),
                ));
            }
            self.inner.delete_prefix(prefix).await
        })
    }

    fn local_path(&self, key: &BlobKey) -> Option<PathBuf> {
        self.inner.local_path(key)
    }
}

/// A repository of a server that has said that it runs.
struct Instance {
    db: DatabaseConnection,
    root: PathBuf,
    store: Arc<Store>,
    owner_id: i64,
    repo_id: i64,
    issue_id: i64,
    directory: tempfile::TempDir,
}

impl Instance {
    async fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let db = crate::common::migrated_sqlite(&directory.path().join("work.db"), 4).await;
        let root = directory.path().join("repos");
        std::fs::create_dir_all(&root).unwrap();
        rg_core::lease::announce_server(&root).await;
        let owner =
            rg_db::ops::user_ops::create_user(&db, OWNER, "holder@example.invalid", "", "Holder")
                .await
                .expect("create the owner");
        let repo =
            rg_core::repo::service::create_repo(&db, owner.id, REPO, None, false, &root, None)
                .await
                .expect("create the repository");
        let now = chrono::Utc::now();
        let issue = issue::ActiveModel {
            repo_id: Set(repo.id),
            number: Set(1),
            title: Set("with a file".to_string()),
            body: Set(None),
            state: Set("open".to_string()),
            author_id: Set(owner.id),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&db)
        .await
        .expect("create the issue");
        Self {
            store: Store::new(&root),
            db,
            root,
            owner_id: owner.id,
            repo_id: repo.id,
            issue_id: issue.id,
            directory,
        }
    }

    /// Begin to attach a file, and stop once its bytes are stored and before its
    /// row is written.
    async fn attach_halfway(&self) -> tokio::task::JoinHandle<anyhow::Result<attachment::Model>> {
        let source = self.directory.path().join("upload.bin");
        std::fs::write(&source, BYTES).expect("write the upload");
        self.store.stops_after_a_file.store(true, Ordering::SeqCst);
        let (db, store) = (self.db.clone(), self.store.clone());
        let (repo_id, owner_id, issue_id) = (self.repo_id, self.owner_id, self.issue_id);
        let upload = tokio::spawn(async move {
            create_attachment_from_file(
                &db,
                store.as_ref(),
                repo_id,
                owner_id,
                AttachmentTarget::Issue(issue_id),
                "notes.txt",
                "text/plain",
                &source,
                BYTES.len() as u64,
                &StorageLimits::default(),
            )
            .await
        });
        tokio::time::timeout(STEP, self.store.stopped.notified())
            .await
            .expect("the upload never stored its bytes");
        assert_eq!(self.files_under("attachments").await, 1);
        upload
    }

    /// Another server starts beside this one, and by its rule for what it cannot
    /// ask about everything here is old enough to be over.
    async fn a_neighbour_starts(&self) -> RecoveryReport {
        tokio::time::sleep(Duration::from_millis(20)).await;
        deletion_recovery::recover_interrupted_storage_at(
            &self.db,
            &self.root,
            Duration::from_millis(1),
        )
        .await
    }

    async fn files_under(&self, prefix: &str) -> usize {
        self.store
            .list(Some(&BlobKey::new(prefix).unwrap()))
            .await
            .expect("list the bytes")
            .len()
    }

    async fn open_entries(&self) -> usize {
        deletion_recovery::journalled_deletion_ids(&self.store.inner)
            .await
            .expect("read the journal")
            .len()
    }

    /// Refuse every deletion from `table` until the trigger is dropped.
    async fn refuse_deletions_from(&self, table: &str) {
        self.db
            .execute_unprepared(&format!(
                "CREATE TRIGGER refused_{table} BEFORE DELETE ON {table} \
                 BEGIN SELECT RAISE(ABORT, 'injected refusal'); END;"
            ))
            .await
            .expect("install the fault");
    }

    async fn allow_deletions_from(&self, table: &str) {
        self.db
            .execute_unprepared(&format!("DROP TRIGGER refused_{table}"))
            .await
            .expect("remove the fault");
    }

    /// A release with one stored asset.
    async fn release(&self) -> (i64, i64) {
        let release = create_release(
            &self.db,
            self.repo_id,
            self.owner_id,
            "v1",
            "First",
            None,
            "main",
            false,
            false,
            &self.root.join(format!("{OWNER}/{REPO}.git")),
        )
        .await
        .expect("create the release");
        self.upload_to(release.id, "tool.bin")
            .await
            .expect("the upload ran")
            .expect("upload the asset");
        let asset = release_asset::Entity::find()
            .one(&self.db)
            .await
            .expect("read the asset")
            .expect("the asset is recorded");
        (release.id, asset.id)
    }

    /// Upload `filename` to a release, as a request of its own that can be
    /// given up.
    fn upload_to(
        &self,
        release_id: i64,
        filename: &'static str,
    ) -> tokio::task::JoinHandle<anyhow::Result<release_asset::Model>> {
        let source = self.directory.path().join(filename);
        std::fs::write(&source, BYTES).expect("write the asset");
        let (db, store, owner_id) = (self.db.clone(), self.store.clone(), self.owner_id);
        let root = self.root.clone();
        tokio::spawn(async move {
            rg_core::release::service::upload_asset_from_file(
                &db,
                release_id,
                store.as_ref(),
                &root,
                filename,
                "application/octet-stream",
                owner_id,
                &source,
                BYTES.len() as u64,
            )
            .await
        })
    }

    async fn delete(&self, what: Deleted) -> anyhow::Result<()> {
        let store = self.store.as_ref();
        match what {
            Deleted::Release(id) => {
                delete_release(&self.db, id, store, &self.root, &unlogged()).await
            }
            Deleted::Asset(id) => delete_asset(&self.db, id, store, &self.root, &unlogged()).await,
        }
    }

    /// Give the repository another name.
    async fn rename(&self) {
        rg_core::repo::service::rename_repo(
            &self.db,
            OWNER,
            REPO,
            "renamed",
            Default::default(),
            &self.root,
            self.store.as_ref(),
            &rg_core::package_registry::oci::storage::OciStorage::from_backend(
                self.store.clone(),
                self.root.join("_oci-uploads"),
                None,
            ),
            &unlogged(),
        )
        .await
        .expect("rename the repository");
    }

    async fn rows(&self, what: Deleted) -> u64 {
        match what {
            Deleted::Release(_) => release::Entity::find().count(&self.db).await,
            Deleted::Asset(_) => release_asset::Entity::find().count(&self.db).await,
        }
        .expect("count the rows")
    }
}

#[derive(Clone, Copy, Debug)]
enum Deleted {
    Release(i64),
    Asset(i64),
}

impl Deleted {
    fn table(self) -> &'static str {
        match self {
            Self::Release(_) => "releases",
            Self::Asset(_) => "release_assets",
        }
    }
}

/// However long an upload takes, its file is its own while somebody works on it.
#[tokio::test]
async fn an_upload_under_way_keeps_its_file_when_a_server_starts() {
    let instance = Instance::new().await;
    let upload = instance.attach_halfway().await;

    let started = instance.a_neighbour_starts().await;
    let watched = RecoveryWatch::default()
        .pass(&instance.db, &instance.root)
        .await;

    instance.store.released.notify_one();
    let attachment = upload
        .await
        .expect("the upload does not panic")
        .expect("the upload goes through");
    let key = BlobKey::new(attachment.blob_key).unwrap();
    assert!(
        instance.store.exists(&key).await.unwrap(),
        "the row is there, and its file was deleted while the upload was still under way: \
         {started:?}, then {watched:?}"
    );
    assert_eq!((started.discarded_publications, started.failed), (0, 0));
    assert_eq!((watched.discarded_publications, watched.failed), (0, 0));
    assert_eq!(instance.open_entries().await, 0);
}

/// An upload whose client is gone is over at once, and it does not take a
/// restart to find that out.
#[tokio::test]
async fn an_upload_that_was_given_up_is_cleaned_up_by_the_running_server() {
    let instance = Instance::new().await;
    let upload = instance.attach_halfway().await;
    upload.abort();
    assert!(upload.await.unwrap_err().is_cancelled());

    let report = RecoveryWatch::default()
        .pass(&instance.db, &instance.root)
        .await;

    assert_eq!(
        instance.files_under("attachments").await,
        0,
        "the file of an upload nobody is working on stayed: {report:?}"
    );
    assert_eq!((report.discarded_publications, report.failed), (1, 0));
    assert_eq!(instance.open_entries().await, 0);
}

/// A deletion was refused by the database, and the store did not take the bytes
/// back. The row is live, so somebody still has to bring them home.
#[tokio::test]
async fn bytes_that_could_not_be_put_back_are_put_back_later() {
    for of_the_release in [true, false] {
        let instance = Instance::new().await;
        let (release_id, asset_id) = instance.release().await;
        let what = if of_the_release {
            Deleted::Release(release_id)
        } else {
            Deleted::Asset(asset_id)
        };
        instance.refuse_deletions_from(what.table()).await;
        instance
            .store
            .refuses_to_restore
            .store(true, Ordering::SeqCst);

        instance
            .delete(what)
            .await
            .expect_err("the database refused the deletion");
        assert_eq!(
            instance.files_under("releases").await,
            0,
            "{what:?}: the fault did not take"
        );

        let report = RecoveryWatch::default()
            .pass(&instance.db, &instance.root)
            .await;
        assert_eq!(
            instance.files_under("releases").await,
            1,
            "{what:?}: the row is live, and nothing knows any more where its bytes are: {report:?}"
        );
        assert_eq!((report.restored, report.failed), (1, 0), "{what:?}");
        assert_eq!(instance.open_entries().await, 0, "{what:?}");
    }
}

/// card_66a58e1ed10f: a file is added to a release whose bytes are set aside
/// already, and its row goes with the release. So do its bytes, at once or, when
/// the store refuses, with the next pass of recovery.
#[tokio::test]
async fn a_file_added_while_its_release_is_deleted_leaves_no_bytes() {
    for store_refuses in [false, true] {
        let instance = Instance::new().await;
        let (release_id, _) = instance.release().await;
        let store = &instance.store;
        store
            .stops_after_setting_aside
            .store(true, Ordering::SeqCst);
        let deletion = tokio::spawn({
            let (db, store, root) = (
                instance.db.clone(),
                instance.store.clone(),
                instance.root.clone(),
            );
            async move { delete_release(&db, release_id, store.as_ref(), &root, &unlogged()).await }
        });
        tokio::time::timeout(STEP, store.stopped.notified())
            .await
            .expect("the deletion never set the bytes aside");
        instance
            .upload_to(release_id, "late.bin")
            .await
            .expect("the upload ran")
            .expect("the release is still there");
        assert_eq!(instance.files_under("releases").await, 1);
        store
            .refuses_to_empty
            .store(store_refuses, Ordering::SeqCst);
        store.released.notify_one();
        deletion
            .await
            .expect("the deletion does not panic")
            .expect("the release is deleted");

        assert_eq!(instance.rows(Deleted::Release(release_id)).await, 0);
        assert_eq!(instance.rows(Deleted::Asset(0)).await, 0);
        if store_refuses {
            assert_eq!(instance.files_under("releases").await, 1);
            assert_eq!(instance.open_entries().await, 1, "nobody knows of the file");
            let report = RecoveryWatch::default()
                .pass(&instance.db, &instance.root)
                .await;
            assert_eq!((report.destroyed, report.failed), (1, 0), "{report:?}");
        }
        assert_eq!(
            instance.files_under("releases").await,
            0,
            "the file stayed without a row, the store refused first: {store_refuses}"
        );
        assert_eq!(instance.open_entries().await, 0);
    }
}

/// The deletion is asked for again before anybody has brought the bytes home.
/// While they cannot be, it is refused; once they can, it takes them along.
#[tokio::test]
async fn a_repeated_deletion_takes_along_what_the_first_one_left_aside() {
    for of_the_release in [true, false] {
        let instance = Instance::new().await;
        let (release_id, asset_id) = instance.release().await;
        let what = if of_the_release {
            Deleted::Release(release_id)
        } else {
            Deleted::Asset(asset_id)
        };
        instance.refuse_deletions_from(what.table()).await;
        instance
            .store
            .refuses_to_restore
            .store(true, Ordering::SeqCst);
        instance
            .delete(what)
            .await
            .expect_err("the database refused the deletion");
        instance.allow_deletions_from(what.table()).await;

        let refused = instance.delete(what).await;
        assert_eq!(
            instance.rows(what).await,
            1,
            "{what:?}: the row went while its bytes were still aside: {refused:?}"
        );
        let refused = refused.expect_err("the bytes are still aside");
        assert!(
            refused.is::<rg_core::error::Conflict>(),
            "{what:?}: {refused:#}"
        );

        instance
            .store
            .refuses_to_restore
            .store(false, Ordering::SeqCst);
        instance
            .delete(what)
            .await
            .expect("the deletion goes through");
        assert_eq!(instance.rows(what).await, 0, "{what:?}");
        for prefix in ["releases", "_deleted"] {
            assert_eq!(
                instance.files_under(prefix).await,
                0,
                "{what:?}: bytes nothing names were left under {prefix}"
            );
        }
    }
}

/// card_fb2695fd780d: a release lists a file only when it can be downloaded. The
/// row came first here, so an upload that was given up in between, or one whose
/// server died, left a file that nobody could ever download.
#[tokio::test]
async fn a_release_file_is_listed_only_with_its_bytes() {
    for stored in [false, true] {
        let instance = Instance::new().await;
        let (release_id, asset_id) = instance.release().await;
        let stop = if stored {
            &instance.store.stops_after_a_file
        } else {
            &instance.store.stops_before_a_file
        };
        stop.store(true, Ordering::SeqCst);

        let upload = instance.upload_to(release_id, "late.bin");
        tokio::time::timeout(STEP, instance.store.stopped.notified())
            .await
            .expect("the upload never got to its bytes");
        if !stored {
            assert_eq!(
                instance.rows(Deleted::Asset(asset_id)).await,
                1,
                "the release lists a file whose bytes are not stored"
            );
        }
        upload.abort();
        upload.await.ok();

        let report = RecoveryWatch::default()
            .pass(&instance.db, &instance.root)
            .await;
        assert_eq!(report.failed, 0, "{report:?}");
        assert_eq!(
            instance.files_under("releases").await as u64,
            instance.rows(Deleted::Asset(asset_id)).await,
            "stored before it was given up: {stored}; the files and the rows of a release differ"
        );
        assert_eq!(instance.open_entries().await, 0);
    }
}

/// W8E-R1: the file of an upload that was given up before its row belongs to
/// nobody. A rename that takes it along hides it from the journal entry, which
/// names it where it was, and it stays for good.
#[tokio::test]
async fn a_rename_leaves_no_file_of_an_upload_that_was_given_up() {
    let instance = Instance::new().await;
    let (release_id, _) = instance.release().await;
    instance
        .store
        .stops_after_a_file
        .store(true, Ordering::SeqCst);
    let upload = instance.upload_to(release_id, "late.bin");
    tokio::time::timeout(STEP, instance.store.stopped.notified())
        .await
        .expect("the upload never stored its bytes");
    upload.abort();
    upload.await.ok();
    assert_eq!(instance.files_under("releases").await, 2);

    instance.rename().await;
    let report = RecoveryWatch::default()
        .pass(&instance.db, &instance.root)
        .await;

    assert_eq!(
        instance.files_under("releases").await,
        1,
        "a file no release lists moved along with the repository: {report:?}"
    );
    assert_eq!(instance.open_entries().await, 0, "{report:?}");
}

/// The same for the file of a package version that was never published.
#[tokio::test]
async fn a_rename_leaves_no_file_of_a_publish_that_was_given_up() {
    let instance = Instance::new().await;
    instance
        .store
        .stops_after_a_file
        .store(true, Ordering::SeqCst);
    let spool = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(spool.path(), BYTES).unwrap();
    let file = rg_core::package_registry::PackageArtifact::spooled(
        spool.into_temp_path(),
        BYTES.len() as u64,
    );
    let info = rg_core::package_registry::PublishInfo {
        owner: OWNER.to_string(),
        repo: REPO.to_string(),
        package_type: "generic".to_string(),
        name: "sample".to_string(),
        version: "1.0.0".to_string(),
        semver: None,
        metadata: None,
        description: None,
        homepage: None,
        repository_url: None,
        npm_dist_tag: None,
        author_id: instance.owner_id,
        files: vec![("sample.bin".to_string(), file)],
    };
    let (db, store) = (instance.db.clone(), instance.store.clone());
    let root = instance.root.clone();
    let publish = tokio::spawn(async move {
        let storage = rg_core::package_registry::PackageStorage::from_backend(store);
        let limits = StorageLimits::default();
        let published =
            rg_core::package_registry::service::publish(&db, &storage, &root, info, &limits).await;
        published.map(|_| ())
    });
    tokio::time::timeout(STEP, instance.store.stopped.notified())
        .await
        .expect("the publish never stored its bytes");
    publish.abort();
    publish.await.ok();
    assert_eq!(instance.files_under("packages").await, 1);

    instance.rename().await;
    let report = RecoveryWatch::default()
        .pass(&instance.db, &instance.root)
        .await;
    assert_eq!(
        instance.files_under("packages").await,
        0,
        "a file no version lists moved along with the repository: {report:?}"
    );
    assert_eq!(instance.open_entries().await, 0, "{report:?}");
}

/// A merge brings the LFS objects of a fork along. It read the names of both
/// repositories when it began, and either can have another one by now.
#[tokio::test]
async fn a_merge_puts_lfs_objects_where_the_base_repository_is_now() {
    use rg_core::lfs::service::{adopt_objects, lfs_object_key, LfsRepository};
    let instance = Instance::new().await;
    let (db, root, store) = (&instance.db, &instance.root, instance.store.as_ref());
    let owner_id = instance.owner_id;
    let fork =
        rg_core::repo::service::create_repo(db, owner_id, "fork", None, false, root, None).await;
    let fork = fork.expect("create the fork");
    let oid = "ab".repeat(32);
    let bytes = lfs_object_key(OWNER, "fork", &oid, true).unwrap();
    store.put(&bytes, BYTES).await.unwrap();
    rg_db::entities::lfs_object::ActiveModel {
        repo_id: Set(fork.id),
        oid: Set(oid.clone()),
        size: Set(BYTES.len() as i64),
        uploaded: Set(true),
        created_at: Set(chrono::Utc::now()),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("record the object of the fork");
    instance.rename().await;

    let named = |id, name| LfsRepository {
        id,
        owner: OWNER,
        name,
    };
    let (source, base) = (named(fork.id, "fork"), named(instance.repo_id, REPO));
    let oids = std::slice::from_ref(&oid);
    let adopted = adopt_objects(db, store, root, source, base, oids)
        .await
        .expect("bring the object along");
    assert_eq!(adopted.adopted, 1, "{adopted:?}");
    let here = lfs_object_key(OWNER, "renamed", &oid, true).unwrap();
    assert!(
        store.exists(&here).await.unwrap(),
        "the object is listed, and its bytes are under a name the repository no longer has"
    );
}
