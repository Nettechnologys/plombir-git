//! A server that dies with its last `COMMIT` on the way to the database.
//!
//! Its file locks are free at once. Its transaction is not over: the database
//! still has the commit to carry out, or the lost connection to notice. Until
//! one of the two has happened an ordinary `SELECT` answers with the row as it
//! was, and whoever moves bytes by that answer can find the row somewhere else a
//! moment later, with the journal entry already gone.
//!
//! The dead server is played by a second session that holds the change of the
//! row uncommitted while another server works on what is left. The bodies are
//! here because three databases have to pass them: SQLite in the ordinary run,
//! PostgreSQL and MySQL from `multi_backend_smoke`.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use rg_core::blob_storage::{BlobKey, BlobStorage as _, LocalBlobStorage};
use rg_core::deletion_recovery::{self, RecoveryReport, StagedBytes};
use rg_core::operation_lock::{self, Subject};
use rg_core::package_registry::oci::storage::OciStorage;
use rg_db::entities::repository;
use rg_db::DatabaseConnection;
use sea_orm::sea_query::Expr;
use sea_orm::{ActiveModelTrait as _, ActiveValue::Set};
use sea_orm::{ColumnTrait as _, EntityTrait as _, QueryFilter as _};
use sea_orm::{DatabaseTransaction, TransactionTrait as _};

/// How long the other server is watched with the outcome still open. Without a
/// barrier it needs a few milliseconds to act on the old row.
const UNDECIDED: Duration = Duration::from_secs(1);

/// Longer than any database here waits for a row lock by default, which is 50
/// seconds on MySQL.
const STEP: Duration = Duration::from_secs(120);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
    Commit,
    Rollback,
}

impl End {
    async fn come(self, in_flight: DatabaseTransaction) {
        match self {
            Self::Commit => in_flight.commit().await.expect("commit"),
            Self::Rollback => in_flight.rollback().await.expect("roll back"),
        }
    }
}

/// An account of its own with a storage root of its own, so that a database
/// other tests use as well does not matter.
struct Instance {
    db: DatabaseConnection,
    root: tempfile::TempDir,
    storage: LocalBlobStorage,
    owner_id: i64,
    owner: String,
}

impl Instance {
    async fn new(db: &DatabaseConnection) -> Self {
        let suffix = uuid::Uuid::new_v4().simple().to_string();
        let owner = format!("flight{}", &suffix[..10]);
        let account = rg_db::ops::user_ops::create_user(
            db,
            &owner,
            &format!("{owner}@example.invalid"),
            "",
            "In Flight",
        )
        .await
        .expect("create the owner");
        let root = tempfile::tempdir().expect("create the storage root");
        Self {
            db: db.clone(),
            storage: LocalBlobStorage::new(root.path().to_path_buf()),
            root,
            owner_id: account.id,
            owner,
        }
    }

    /// `<owner>/<name>` with its directory and one stored package file.
    async fn repository(&self, name: &str) -> i64 {
        let now = chrono::Utc::now();
        let repo = rg_db::ops::repo_ops::create(
            &self.db,
            repository::ActiveModel {
                owner_id: Set(self.owner_id),
                name: Set(name.to_string()),
                is_private: Set(false),
                default_branch: Set("main".to_string()),
                stars_count: Set(0),
                forks_count: Set(0),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            },
        )
        .await
        .expect("create the repository");
        std::fs::create_dir_all(self.git_dir(name)).expect("create its directory");
        self.store_package(name).await;
        repo.id
    }

    async fn store_package(&self, name: &str) {
        self.storage
            .put(&self.package_key(name), b"package bytes")
            .await
            .expect("store a package file");
    }

    fn git_dir(&self, name: &str) -> PathBuf {
        self.root.path().join(format!("{}/{name}.git", self.owner))
    }

    fn packages(&self, name: &str) -> BlobKey {
        BlobKey::from_segments(["packages", self.owner.as_str(), name]).unwrap()
    }

    fn package_key(&self, name: &str) -> BlobKey {
        BlobKey::new(format!("{}/package.bin", self.packages(name))).unwrap()
    }

    async fn is_whole_at(&self, name: &str) -> bool {
        self.git_dir(name).is_dir() && self.has_package_at(name).await
    }

    async fn has_package_at(&self, name: &str) -> bool {
        self.storage.exists(&self.package_key(name)).await.unwrap()
    }

    async fn assert_journal_is_empty(&self, at: &str) {
        let open = deletion_recovery::journalled_deletion_ids(&self.storage)
            .await
            .expect("read the journal");
        assert!(open.is_empty(), "{at}: the journal still holds {open:?}");
    }

    /// Everything a rename moves is moved, and its journal entry has no marker.
    async fn leave_a_rename(&self, repo_id: i64, from: &str, to: &str) {
        let lock = self.lock(Subject::Repository(repo_id)).await;
        lock.scope(async {
            deletion_recovery::open_repository_move(
                &self.storage,
                &uuid::Uuid::new_v4().simple().to_string(),
                repo_id,
                vec![
                    StagedBytes::path(&self.git_dir(from), &self.git_dir(to)).unwrap(),
                    StagedBytes::blob_prefix(&self.packages(from), &self.packages(to)),
                ],
            )
            .await
            .expect("open the journal entry");
            std::fs::rename(self.git_dir(from), self.git_dir(to)).expect("move the directory");
            assert!(self
                .storage
                .move_prefix(&self.packages(from), &self.packages(to))
                .await
                .expect("move the packages"));
        })
        .await;
    }

    /// The same for a deletion. Answers where its directory is now.
    async fn leave_a_deletion(&self, repo_id: i64, name: &str) -> PathBuf {
        let deletion_id = uuid::Uuid::new_v4().simple().to_string();
        let live = self.git_dir(name);
        let staged = live.with_file_name(format!("{name}.git.deleted-{repo_id}-{deletion_id}"));
        let staged_packages =
            BlobKey::from_segments(["_deleted", "packages", deletion_id.as_str()]).unwrap();
        let lock = self.lock(Subject::Repository(repo_id)).await;
        lock.scope(async {
            deletion_recovery::open_repository_deletion(
                &self.storage,
                &deletion_id,
                repo_id,
                vec![
                    StagedBytes::path(&live, &staged).unwrap(),
                    StagedBytes::blob_prefix(&self.packages(name), &staged_packages),
                ],
            )
            .await
            .expect("open the journal entry");
            std::fs::rename(&live, &staged).expect("move the directory aside");
            assert!(self
                .storage
                .move_prefix(&self.packages(name), &staged_packages)
                .await
                .expect("move the packages aside"));
        })
        .await;
        staged
    }

    /// The key under which `what` was published, one for each instance.
    fn published_key(&self, what: &str) -> BlobKey {
        BlobKey::from_segments(["published", self.owner.as_str(), what]).unwrap()
    }

    /// Make every entry one of a server that died long ago: a pass beside
    /// other servers leaves a publication alone that may still be under way.
    async fn age_the_journal(&self) {
        let ids = deletion_recovery::journalled_deletion_ids(&self.storage)
            .await
            .expect("read the journal");
        let long_ago = chrono::Utc::now()
            - chrono::Duration::from_std(2 * deletion_recovery::INTERRUPTED_DELETION_AGE).unwrap();
        for id in ids {
            let key = BlobKey::from_segments(["_deleted", "journal", id.as_str()]).unwrap();
            let body = self.storage.get(&key).await.expect("read the entry");
            let mut entry: serde_json::Value = serde_json::from_slice(&body).unwrap();
            entry["staged_at"] = serde_json::to_value(long_ago).unwrap();
            let body = serde_json::to_vec(&entry).unwrap();
            self.storage
                .put(&key, &body)
                .await
                .expect("rewrite the entry");
        }
    }

    async fn lock(&self, subject: Subject) -> operation_lock::OperationLock {
        operation_lock::take(self.root.path(), subject)
            .await
            .expect("lock")
    }

    /// The dead server's transaction, which has given `repo_id` another name.
    async fn renaming(&self, repo_id: i64, name: &str) -> DatabaseTransaction {
        self.changing(repo_id, repository::Column::Name, Expr::value(name))
            .await
    }

    /// The dead server's transaction, which has deleted `repo_id`.
    async fn deleting(&self, repo_id: i64) -> DatabaseTransaction {
        let now = Some(chrono::Utc::now());
        self.changing(repo_id, repository::Column::DeletedAt, Expr::value(now))
            .await
    }

    async fn changing(
        &self,
        repo_id: i64,
        column: repository::Column,
        value: sea_orm::sea_query::SimpleExpr,
    ) -> DatabaseTransaction {
        let in_flight = self.db.begin().await.expect("begin");
        let changed = repository::Entity::update_many()
            .col_expr(column, value)
            .filter(repository::Column::Id.eq(repo_id))
            .exec(&in_flight)
            .await
            .expect("change the row");
        assert_eq!(changed.rows_affected, 1);
        in_flight
    }

    /// The pass of a server that starts beside others: what holds no lock file
    /// here, such as another test's account, is not its own to touch.
    fn recover(&self) -> tokio::task::JoinHandle<RecoveryReport> {
        let (db, root) = (self.db.clone(), self.root.path().to_path_buf());
        tokio::spawn(async move {
            deletion_recovery::recover_interrupted_storage_at(
                &db,
                &root,
                deletion_recovery::INTERRUPTED_DELETION_AGE,
            )
            .await
        })
    }

    /// Let `end` come over the pass, and make another in case that one gave up.
    async fn finish(
        &self,
        end: End,
        in_flight: DatabaseTransaction,
        pass: tokio::task::JoinHandle<RecoveryReport>,
    ) -> String {
        end.come(in_flight).await;
        let first = ended(pass).await;
        let second = ended(self.recover()).await;
        format!("{end:?}, first {first:?}, then {second:?}")
    }
}

async fn ended<T>(pass: tokio::task::JoinHandle<T>) -> T {
    tokio::time::timeout(STEP, pass)
        .await
        .expect("the pass ends")
        .expect("the pass does not panic")
}

pub async fn a_rename_is_not_undone(db: &DatabaseConnection) {
    for end in [End::Commit, End::Rollback] {
        let instance = Instance::new(db).await;
        let repo_id = instance.repository("before").await;
        instance.leave_a_rename(repo_id, "before", "after").await;
        let in_flight = instance.renaming(repo_id, "after").await;

        let pass = instance.recover();
        tokio::time::sleep(UNDECIDED).await;
        assert!(
            instance.is_whole_at("after").await,
            "{end:?}: bytes moved back while the rename could still commit"
        );

        let at = instance.finish(end, in_flight, pass).await;
        let (here, not_there) = match end {
            End::Commit => ("after", "before"),
            End::Rollback => ("before", "after"),
        };
        assert!(instance.is_whole_at(here).await, "{at}");
        assert!(!instance.git_dir(not_there).exists(), "{at}");
        instance.assert_journal_is_empty(&at).await;
    }
}

pub async fn a_deletion_is_not_undone(db: &DatabaseConnection) {
    for end in [End::Commit, End::Rollback] {
        let instance = Instance::new(db).await;
        let repo_id = instance.repository("doomed").await;
        let staged = instance.leave_a_deletion(repo_id, "doomed").await;
        let in_flight = instance.deleting(repo_id).await;

        let pass = instance.recover();
        tokio::time::sleep(UNDECIDED).await;
        assert!(
            staged.is_dir() && !instance.has_package_at("doomed").await,
            "{end:?}: bytes came back while the deletion could still commit"
        );

        let at = instance.finish(end, in_flight, pass).await;
        match end {
            // No marker says that nobody needs them, so they stay aside.
            End::Commit => assert!(staged.is_dir(), "{at}"),
            End::Rollback => assert!(instance.is_whole_at("doomed").await, "{at}"),
        }
        assert_ne!(staged.exists(), instance.git_dir("doomed").exists(), "{at}");
        instance.assert_journal_is_empty(&at).await;
    }
}

/// The deletion that was cut is one of an account's.
pub async fn a_retirement_goes_on_from_the_outcome(db: &DatabaseConnection) {
    use rg_db::ops::user_ops;
    for end in [End::Commit, End::Rollback] {
        let instance = Instance::new(db).await;
        let repo_id = instance.repository("doomed").await;
        let account = instance.lock(Subject::Account(instance.owner_id)).await;
        assert!(user_ops::begin_user_retirement(db, instance.owner_id)
            .await
            .expect("claim the account"));
        let staged = account
            .scope(instance.leave_a_deletion(repo_id, "doomed"))
            .await;
        drop(account);
        let in_flight = instance.deleting(repo_id).await;

        let pass = instance.recover();
        tokio::time::sleep(UNDECIDED).await;
        assert!(
            staged.is_dir() && !instance.git_dir("doomed").exists(),
            "{end:?}: bytes came back while the deletion could still commit"
        );

        let at = instance.finish(end, in_flight, pass).await;
        assert!(!instance.git_dir("doomed").exists(), "{at}");
        assert!(!instance.has_package_at("doomed").await, "{at}");
        assert!(
            user_ops::find_by_id(db, instance.owner_id)
                .await
                .unwrap()
                .is_none(),
            "{at}: the account is still there"
        );
        instance.assert_journal_is_empty(&at).await;
    }
}

/// The pass over package file rows writes the address the repository has once
/// its rename is decided, never the one it might be about to leave.
pub async fn package_rows_wait_for_the_address(db: &DatabaseConnection) {
    for end in [End::Commit, End::Rollback] {
        let instance = Instance::new(db).await;
        let repo_id = instance.repository("before").await;
        instance.store_package("after").await;
        let file_id = package_file_row(&instance, repo_id, "older").await;
        let in_flight = instance.renaming(repo_id, "after").await;

        let (pass_db, root) = (db.clone(), instance.root.path().to_path_buf());
        let repoint = move || {
            let (db, root) = (pass_db.clone(), root.clone());
            tokio::spawn(async move {
                let storage = LocalBlobStorage::new(root.clone());
                rg_core::package_registry::namespace::repoint_moved_files(&db, &storage, &root)
                    .await
            })
        };
        let pass = repoint();
        tokio::time::sleep(UNDECIDED).await;
        end.come(in_flight).await;
        let first = ended(pass).await;

        let (address, never) = match end {
            End::Commit => ("after", "before"),
            End::Rollback => ("before", "after"),
        };
        let recorded = recorded_key(db, file_id).await;
        assert_ne!(
            recorded,
            instance.package_key(never).to_string(),
            "{end:?}, {first:?}: the row names an address its repository does not have"
        );
        let second = ended(repoint()).await;
        assert_eq!(
            recorded_key(db, file_id).await,
            instance.package_key(address).to_string(),
            "{end:?}, first {first:?}, then {second:?}"
        );
    }
}

/// The pass over images moves none on the strength of a name that a rename is
/// about to take away.
pub async fn images_wait_for_the_address(db: &DatabaseConnection) {
    use sha2::Digest as _;
    let layer = b"layer";
    let digest = format!("sha256:{}", hex::encode(sha2::Sha256::digest(layer)));
    for end in [End::Commit, End::Rollback] {
        let instance = Instance::new(db).await;
        let owner = instance.owner.as_str();
        let repo_id = instance.repository("Images").await;
        let root = instance.root.path().to_path_buf();
        let storage = Arc::new(OciStorage::from_backend(
            Arc::new(LocalBlobStorage::new(root.clone())),
            root.join("_oci_uploads"),
            Some(root.clone()),
        ));
        let registry = rg_db::ops::oci_ops::find_or_create_repo(
            db,
            repo_id,
            &format!("{owner}/Images"),
            instance.owner_id,
        )
        .await
        .expect("create the image repository");
        let key = storage
            .store_blob(owner, "images", &digest, layer)
            .await
            .expect("store a layer under another case");
        rg_db::ops::oci_ops::insert_blob(
            db,
            registry.id,
            &digest,
            "application/octet-stream",
            layer.len() as i64,
            &key,
        )
        .await
        .expect("create the layer row");
        let in_flight = instance.renaming(repo_id, "pictures").await;

        let fold = || {
            let (db, storage, root) = (db.clone(), storage.clone(), root.clone());
            tokio::spawn(async move {
                rg_core::package_registry::oci::namespace::fold_variant_namespaces(
                    &db, &storage, &root,
                )
                .await
            })
        };
        let pass = fold();
        tokio::time::sleep(UNDECIDED).await;
        assert!(
            storage.blob_exists(owner, "images", &digest).await.unwrap(),
            "{end:?}: a layer moved while the rename could still commit"
        );
        end.come(in_flight).await;
        let first = ended(pass).await;
        let second = ended(fold()).await;

        // `images` is no spelling of `pictures`, and there the row still finds it.
        let kept_in = match end {
            End::Commit => "images",
            End::Rollback => "Images",
        };
        let at = format!("{end:?}, first {first:?}, then {second:?}");
        assert!(
            storage.blob_exists(owner, kept_in, &digest).await.unwrap(),
            "{at}"
        );
        let row = rg_db::ops::oci_ops::find_blob(db, registry.id, &digest)
            .await
            .unwrap()
            .expect("the layer row");
        assert_eq!(
            row.storage_path,
            storage.blob_storage_key(owner, kept_in, &digest).unwrap(),
            "{at}"
        );
    }
}

/// Bytes published before their row, whose row is on its way into the database.
/// No row is there to wait for, on a server that shows an insert to nobody
/// before its `COMMIT`: the pass has to find out all the same.
pub async fn a_publication_is_not_taken_back(db: &DatabaseConnection) {
    for end in [End::Commit, End::Rollback] {
        let instance = Instance::new(db).await;
        let repo_id = instance.repository("assets").await;
        let published = Published::by(&instance, repo_id).await;
        let in_flight = published.recording(&instance, repo_id).await;

        let pass = instance.recover();
        tokio::time::sleep(UNDECIDED).await;
        assert_eq!(
            published.missing(),
            Vec::<&str>::new(),
            "{end:?}: bytes were taken back while the row that names them could still commit"
        );

        let at = instance.finish(end, in_flight, pass).await;
        let missing = published.missing();
        match end {
            End::Commit => assert!(missing.is_empty(), "{at}: {missing:?} are gone"),
            End::Rollback => assert_eq!(
                missing.len(),
                published.bytes.len(),
                "{at}: only {missing:?} were taken back"
            ),
        }
        instance.assert_journal_is_empty(&at).await;
    }
}

/// One of everything that is published before its row is written.
struct Published {
    /// What it is, and where its bytes are.
    bytes: Vec<(&'static str, PathBuf)>,
    issue_id: i64,
    version_id: i64,
}

const NEW_REPOSITORY: &str = "fresh";

impl Published {
    async fn by(instance: &Instance, repo_id: i64) -> Self {
        let now = chrono::Utc::now();
        let issue = rg_db::entities::issue::ActiveModel {
            repo_id: Set(repo_id),
            number: Set(1),
            title: Set("with a file".to_string()),
            body: Set(None),
            state: Set("open".to_string()),
            author_id: Set(instance.owner_id),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&instance.db)
        .await
        .expect("create the issue");
        let version_id = package_version_row(instance, repo_id).await;
        let mut published = Self {
            bytes: Vec::new(),
            issue_id: issue.id,
            version_id,
        };

        let storage = &instance.storage;
        let directory = instance.git_dir(NEW_REPOSITORY);
        deletion_recovery::open_repository_creation(
            storage,
            &journal_id(),
            "repository creation",
            &directory,
            instance.owner_id,
            None,
            NEW_REPOSITORY,
        )
        .await
        .expect("declare the repository");
        std::fs::create_dir_all(&directory).expect("create its directory");
        published.bytes.push(("repository", directory));

        let archive = published.cache_archive(instance, repo_id);
        deletion_recovery::open_cache_creation(storage, &journal_id(), repo_id, &archive)
            .await
            .expect("declare the archive");
        std::fs::create_dir_all(archive.parent().expect("its directory")).unwrap();
        std::fs::write(&archive, b"archive").expect("store the archive");
        published.bytes.push(("cache", archive));

        for what in ["attachment", "artifact", "package"] {
            let key = instance.published_key(what);
            let id = journal_id();
            match what {
                "attachment" => {
                    deletion_recovery::open_attachment_creation(storage, &id, &key).await
                }
                "artifact" => deletion_recovery::open_artifact_creation(storage, &id, &key).await,
                _ => deletion_recovery::open_package_file_creation(storage, &id, &key).await,
            }
            .expect("declare the blob");
            storage.put(&key, b"bytes").await.expect("store the blob");
            let path = storage.local_path(&key).expect("a local blob");
            published.bytes.push((what, path));
        }
        instance.age_the_journal().await;
        published
    }

    fn cache_archive(&self, instance: &Instance, repo_id: i64) -> PathBuf {
        rg_core::ci_cache::archive_dir(instance.root.path(), repo_id).join("key.tar")
    }

    /// The dead server's transaction, which has written all the rows.
    async fn recording(&self, instance: &Instance, repo_id: i64) -> DatabaseTransaction {
        use rg_db::entities::{artifact, attachment, ci_cache_entry};
        let now = chrono::Utc::now();
        let in_flight = instance.db.begin().await.expect("begin");
        repository::ActiveModel {
            owner_id: Set(instance.owner_id),
            name: Set(NEW_REPOSITORY.to_string()),
            is_private: Set(false),
            default_branch: Set("main".to_string()),
            stars_count: Set(0),
            forks_count: Set(0),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&in_flight)
        .await
        .expect("write the repository");
        ci_cache_entry::ActiveModel {
            repo_id: Set(repo_id),
            key_hash: Set("key".to_string()),
            file_path: Set(self.cache_archive(instance, repo_id).display().to_string()),
            size: Set(7),
            created_at: Set(now),
            expires_at: Set((now + chrono::Duration::days(1)).into()),
            ..Default::default()
        }
        .insert(&in_flight)
        .await
        .expect("write the cache entry");
        attachment::ActiveModel {
            uuid: Set(uuid::Uuid::new_v4().to_string()),
            repo_id: Set(repo_id),
            uploader_id: Set(Some(instance.owner_id)),
            issue_id: Set(Some(self.issue_id)),
            filename: Set("notes.txt".to_string()),
            blob_key: Set(instance.published_key("attachment").to_string()),
            content_type: Set("text/plain".to_string()),
            size: Set(5),
            download_count: Set(0),
            created_at: Set(now),
            ..Default::default()
        }
        .insert(&in_flight)
        .await
        .expect("write the attachment");
        artifact::ActiveModel {
            job_id: Set(42),
            name: Set("report".to_string()),
            file_path: Set(instance.published_key("artifact").to_string()),
            size: Set(5),
            created_at: Set(now),
            ..Default::default()
        }
        .insert(&in_flight)
        .await
        .expect("write the artifact");
        rg_db::ops::package_file_ops::create(
            &in_flight,
            self.version_id,
            "tool.bin",
            5,
            Default::default(),
            instance.published_key("package").as_str(),
        )
        .await
        .expect("write the package file");
        in_flight
    }

    fn missing(&self) -> Vec<&'static str> {
        self.bytes
            .iter()
            .filter(|(_, path)| !path.exists())
            .map(|(what, _)| *what)
            .collect()
    }
}

fn journal_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

async fn package_version_row(instance: &Instance, repo_id: i64) -> i64 {
    use rg_db::ops;
    let (db, owner_id) = (&instance.db, instance.owner_id);
    let registry = ops::package_registry_ops::find_or_create(db, repo_id, "generic")
        .await
        .expect("create the registry");
    let package =
        ops::package_ops::find_or_create(db, registry.id, owner_id, "demo", None, None, None)
            .await
            .expect("create the package");
    ops::package_version_ops::create(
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
    .expect("create the version")
    .id
}

/// A package file of `repo_id` whose row still names `recorded_under`.
async fn package_file_row(instance: &Instance, repo_id: i64, recorded_under: &str) -> i64 {
    let version_id = package_version_row(instance, repo_id).await;
    rg_db::ops::package_file_ops::create(
        &instance.db,
        version_id,
        "package.bin",
        13,
        Default::default(),
        instance.package_key(recorded_under).as_str(),
    )
    .await
    .expect("create the file row")
    .id
}

async fn recorded_key(db: &DatabaseConnection, file_id: i64) -> String {
    rg_db::entities::package_file::Entity::find_by_id(file_id)
        .one(db)
        .await
        .unwrap()
        .expect("the file row")
        .storage_path
}
