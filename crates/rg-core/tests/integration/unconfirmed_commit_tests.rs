//! card_b1014cf8b6a1, card_8e7d85f9d48c: a `COMMIT` that is answered with an
//! error may have gone through all the same.
//!
//! Bytes are published before the row that names them. When the answer to the
//! `COMMIT` of that row is lost, nobody knows whether the row is there, so the
//! bytes stay, together with the journal entry by which the next start asks the
//! database. Both answers are tried on every publication: the row is there and
//! keeps its bytes, or it is not and they go.
//!
//! A deferred constraint makes the `COMMIT` itself fail. That one did not go
//! through, so where the row has to be there it is written afterwards, as the
//! lost answer would have left it.

use std::path::{Path, PathBuf};

use rg_core::blob_storage::{BlobKey, BlobStorage as _, LocalBlobStorage};
use rg_core::deletion_recovery::{self, RecoveryReport};
use rg_core::storage_quota::StorageLimits;
use rg_db::entities::{attachment, ci_cache_entry, issue, release_asset, repository};
use sea_orm::{ActiveModelTrait as _, ConnectionTrait as _, DatabaseConnection, NotSet, Set};

/// The line of an operation whose audit log no test here looks at.
fn unlogged() -> rg_core::audit::AuditEvent {
    let nobody = rg_core::audit::AuditActor::none();
    rg_core::audit::AuditEvent::new(&nobody, "test", None, None, None, None, None)
}

const OWNER: &str = "publisher";
const REPO: &str = "assets";
const BYTES: &[u8] = b"published before anybody could name them";
const REPLACED_KEY: &str = "60303ae22b998861bce3b28f33eec1be758a213c86c93c076dbe9f558c11c752";

struct Instance {
    db: DatabaseConnection,
    root: PathBuf,
    storage: LocalBlobStorage,
    owner_id: i64,
    repo_id: i64,
    directory: tempfile::TempDir,
}

impl Instance {
    async fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let db = crate::common::migrated_sqlite(&directory.path().join("unconfirmed.db"), 4).await;
        let root = directory.path().join("repos");
        let owner = rg_db::ops::user_ops::create_user(
            &db,
            OWNER,
            "publisher@example.invalid",
            "",
            "Publisher",
        )
        .await
        .expect("create the owner");
        let repo =
            rg_core::repo::service::create_repo(&db, owner.id, REPO, None, false, &root, None)
                .await
                .expect("create the repository");
        Self {
            storage: LocalBlobStorage::new(root.clone()),
            db,
            root,
            owner_id: owner.id,
            repo_id: repo.id,
            directory,
        }
    }

    /// From here on a transaction that inserts into `table` cannot commit.
    async fn lose_commits_of(&self, table: &str) {
        self.lose_commits_after("INSERT", table).await;
    }

    async fn lose_commits_after(&self, change: &str, table: &str) {
        self.db
            .execute_unprepared(&format!(
                "CREATE TABLE IF NOT EXISTS commit_outage_parent (id INTEGER PRIMARY KEY); \
                 CREATE TABLE IF NOT EXISTS commit_outage (parent_id INTEGER \
                     REFERENCES commit_outage_parent (id) DEFERRABLE INITIALLY DEFERRED); \
                 CREATE TRIGGER commit_outage_of_{table} AFTER {change} ON {table} \
                 BEGIN INSERT INTO commit_outage VALUES (1); END;"
            ))
            .await
            .expect("install the fault");
    }

    async fn mend(&self, table: &str) {
        self.db
            .execute_unprepared(&format!("DROP TRIGGER commit_outage_of_{table}"))
            .await
            .expect("remove the fault");
    }

    /// A file outside the storage, as an upload leaves one.
    fn upload(&self) -> PathBuf {
        let path = self.directory.path().join("upload.bin");
        std::fs::write(&path, BYTES).expect("write the upload");
        path
    }

    /// What the one open journal entry says about its bytes: the entry has to
    /// be there, or nobody would ever ask about them.
    async fn recorded(&self, what: &str, field: &str) -> String {
        let open = deletion_recovery::journalled_deletion_ids(&self.storage)
            .await
            .expect("read the journal");
        assert_eq!(
            open.len(),
            1,
            "{what}: the journal entry was closed while nobody knew whether the row is there"
        );
        let id = open.first().expect("one entry");
        let key = BlobKey::from_segments(["_deleted", "journal", id.as_str()]).unwrap();
        let entry: serde_json::Value =
            serde_json::from_slice(&self.storage.get(&key).await.expect("read the entry"))
                .expect("parse the entry");
        entry["staged"][0][field]
            .as_str()
            .expect("the entry names its bytes")
            .to_string()
    }

    async fn recover(&self) -> RecoveryReport {
        deletion_recovery::recover_interrupted_storage_at(
            &self.db,
            &self.root,
            std::time::Duration::ZERO,
        )
        .await
    }

    /// The next start, with the row there or not: `bytes` go where it says.
    async fn settle(&self, what: &str, row_is_there: bool, bytes: &Path) {
        let report = self.recover().await;
        if row_is_there {
            assert_eq!(report.kept, 1, "{what}: {report:?}");
        } else {
            assert_eq!(
                report.discarded_publications + report.discarded_creations,
                1,
                "{what}: {report:?}"
            );
        }
        assert_eq!(report.failed, 0, "{what}: {report:?}");
        assert_eq!(
            bytes.exists(),
            row_is_there,
            "{what}: the bytes and the row do not agree"
        );
        let open = deletion_recovery::journalled_deletion_ids(&self.storage)
            .await
            .expect("read the journal");
        assert!(open.is_empty(), "{what}: the journal still holds {open:?}");
    }

    /// How many files are kept under `prefix`, and that no deletion is open.
    async fn files_under(&self, prefix: &str, what: &str) -> usize {
        let open = deletion_recovery::journalled_deletion_ids(&self.storage)
            .await
            .expect("read the journal");
        assert!(open.is_empty(), "{what}: the journal still holds {open:?}");
        self.storage
            .list(Some(&BlobKey::new(prefix).unwrap()))
            .await
            .expect("list the bytes")
            .len()
    }

    /// The path of the blob `key`.
    /// Store an archive under the one key the tests of a replacement use.
    async fn publish_cache(&self) -> anyhow::Result<ci_cache_entry::Model> {
        let mut spool = tempfile::NamedTempFile::new_in(&self.root).expect("spool");
        std::io::Write::write_all(&mut spool, BYTES).expect("fill the spool");
        rg_core::ci_cache::publish_cache_for_job(
            &self.db,
            &self.root,
            self.repo_id,
            REPLACED_KEY,
            spool.into_temp_path(),
            BYTES.len() as i64,
            "digest",
            &StorageLimits::default(),
            None,
            None,
        )
        .await
        .map(|(entry, _)| entry)
    }

    /// Have the row of that key name `archive`.
    async fn name_archive(&self, archive: &str) {
        let before =
            rg_db::ops::ci_retention_ops::find_cache_entry(&self.db, self.repo_id, REPLACED_KEY)
                .await
                .expect("read the row of the cache")
                .map(|entry| entry.file_path);
        rg_db::ops::ci_retention_ops::replace_cache_entry_for_job(
            &self.db,
            self.repo_id,
            REPLACED_KEY,
            before.as_deref(),
            archive,
            BYTES.len() as i64,
            Some("digest"),
            7,
            None,
            None,
        )
        .await
        .expect("write the row of the cache");
    }

    fn cache_archives(&self) -> Vec<PathBuf> {
        std::fs::read_dir(rg_core::ci_cache::archive_dir(&self.root, self.repo_id))
            .expect("list the archives")
            .map(|entry| entry.unwrap().path())
            .collect()
    }

    fn blob(&self, key: &str) -> PathBuf {
        self.storage
            .local_path(&BlobKey::new(key).expect("a blob key"))
            .unwrap_or_else(|| self.root.join(key))
    }
}

#[tokio::test]
async fn an_attachment_keeps_its_bytes_until_its_commit_is_known() {
    for row_is_there in [true, false] {
        let instance = Instance::new().await;
        let now = chrono::Utc::now();
        let issue = issue::ActiveModel {
            repo_id: Set(instance.repo_id),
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
        instance.lose_commits_of("attachments").await;

        rg_core::attachment::create_attachment_from_file(
            &instance.db,
            &instance.storage,
            instance.repo_id,
            instance.owner_id,
            rg_core::attachment::AttachmentTarget::Issue(issue.id),
            "notes.txt",
            "text/plain",
            &instance.upload(),
            BYTES.len() as u64,
            &StorageLimits::default(),
        )
        .await
        .expect_err("the commit failed");

        let key = instance.recorded("attachment", "blob_key").await;
        assert!(
            instance.blob(&key).exists(),
            "an attachment lost its bytes before its commit was known"
        );
        instance.mend("attachments").await;
        if row_is_there {
            rg_db::ops::attachment_ops::create(
                &instance.db,
                attachment::ActiveModel {
                    id: NotSet,
                    uuid: Set(uuid::Uuid::new_v4().to_string()),
                    repo_id: Set(instance.repo_id),
                    uploader_id: Set(Some(instance.owner_id)),
                    issue_id: Set(Some(issue.id)),
                    filename: Set("notes.txt".to_string()),
                    blob_key: Set(key.clone()),
                    content_type: Set("text/plain".to_string()),
                    size: Set(BYTES.len() as i64),
                    download_count: Set(0),
                    created_at: Set(now),
                    ..Default::default()
                },
            )
            .await
            .expect("the row that had been committed");
        }
        instance
            .settle("attachment", row_is_there, &instance.blob(&key))
            .await;
    }
}

#[tokio::test]
async fn an_artifact_keeps_its_bytes_until_its_commit_is_known() {
    for row_is_there in [true, false] {
        let instance = Instance::new().await;
        instance.lose_commits_of("artifacts").await;

        rg_core::artifact::publish_from_file(
            &instance.db,
            &instance.storage,
            instance.repo_id,
            42,
            "report",
            &instance.upload(),
            BYTES.len() as i64,
            None,
            None,
            &StorageLimits::default(),
        )
        .await
        .expect_err("the commit failed");

        let key = instance.recorded("artifact", "blob_key").await;
        assert!(
            instance.blob(&key).exists(),
            "an artifact lost its bytes before its commit was known"
        );
        instance.mend("artifacts").await;
        if row_is_there {
            rg_db::ops::artifact_ops::create_artifact(
                &instance.db,
                42,
                "report",
                &key,
                BYTES.len() as i64,
                None,
                None,
            )
            .await
            .expect("the row that had been committed");
        }
        instance
            .settle("artifact", row_is_there, &instance.blob(&key))
            .await;
    }
}

#[tokio::test]
async fn a_cache_keeps_its_archive_until_its_commit_is_known() {
    const KEY: &str = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";
    for row_is_there in [true, false] {
        let instance = Instance::new().await;
        instance.lose_commits_of("ci_cache_entries").await;
        let mut spool = tempfile::NamedTempFile::new_in(&instance.root).expect("spool");
        std::io::Write::write_all(&mut spool, BYTES).expect("fill the spool");

        rg_core::ci_cache::publish_cache_for_job(
            &instance.db,
            &instance.root,
            instance.repo_id,
            KEY,
            spool.into_temp_path(),
            BYTES.len() as i64,
            "digest",
            &StorageLimits::default(),
            None,
            None,
        )
        .await
        .expect_err("the commit failed");

        let archive = instance.recorded("cache", "path").await;
        assert!(
            Path::new(&archive).exists(),
            "a cache lost its archive before its commit was known"
        );
        instance.mend("ci_cache_entries").await;
        if row_is_there {
            rg_db::ops::ci_retention_ops::replace_cache_entry_for_job(
                &instance.db,
                instance.repo_id,
                KEY,
                None,
                &archive,
                BYTES.len() as i64,
                Some("digest"),
                7,
                None,
                None,
            )
            .await
            .expect("the row that had been committed");
        }
        instance
            .settle("cache", row_is_there, Path::new(&archive))
            .await;
    }
}

/// card_fb2695fd780d: what a cache replaced has to go, and nobody asks for it
/// once the row names its successor. Whether it does is not known either when
/// the answer to the `COMMIT` is lost.
#[tokio::test]
async fn a_replaced_cache_archive_goes_once_its_successor_is_known() {
    for row_is_there in [true, false] {
        let instance = Instance::new().await;
        let first = instance
            .publish_cache()
            .await
            .expect("publish the first archive");
        let first = PathBuf::from(first.file_path);
        // A row keeps the path of its archive as whoever wrote it spelled it,
        // and the storage can have moved since. The file name is what counts.
        let elsewhere = format!("/moved/{}", first.file_name().unwrap().to_string_lossy());
        instance.name_archive(&elsewhere).await;
        instance
            .lose_commits_after("UPDATE", "ci_cache_entries")
            .await;
        instance
            .publish_cache()
            .await
            .expect_err("the commit failed");
        let second = instance
            .cache_archives()
            .into_iter()
            .find(|archive| *archive != first)
            .expect("the second archive stays until its commit is known");
        assert!(first.exists(), "the row may still name the first archive");
        instance.mend("ci_cache_entries").await;
        if row_is_there {
            instance.name_archive(&second.to_string_lossy()).await;
        }

        let report = instance.recover().await;
        assert_eq!(report.failed, 0, "{report:?}");
        let named = if row_is_there { second } else { first };
        assert_eq!(
            instance.cache_archives(),
            [named],
            "the row of the second archive is there: {row_is_there}; only what a row names stays"
        );
        assert!(
            deletion_recovery::journalled_deletion_ids(&instance.storage)
                .await
                .unwrap()
                .is_empty()
        );
    }
}

/// And when it cannot be deleted at that moment, it is deleted later.
#[tokio::test]
async fn a_replaced_cache_archive_that_would_not_go_goes_later() {
    let instance = Instance::new().await;
    let first = instance
        .publish_cache()
        .await
        .expect("publish the first archive");
    let first = PathBuf::from(first.file_path);
    // A directory is what no deletion of a file removes.
    std::fs::remove_file(&first).unwrap();
    std::fs::create_dir(&first).unwrap();
    let second = instance
        .publish_cache()
        .await
        .expect("the new archive is published all the same");
    std::fs::remove_dir(&first).unwrap();
    std::fs::write(&first, BYTES).unwrap();

    let report = instance.recover().await;
    assert_eq!(report.failed, 0, "{report:?}");
    assert_eq!(
        instance.cache_archives(),
        [PathBuf::from(second.file_path)],
        "a replaced archive that could not be deleted at once stays for good"
    );
}

/// card_fb2695fd780d: a file of a release, like everything else that is
/// published.
#[tokio::test]
async fn a_release_file_keeps_its_bytes_until_its_commit_is_known() {
    use rg_core::release::service::{create_release, upload_asset_from_file};

    for row_is_there in [true, false] {
        let instance = Instance::new().await;
        let release = create_release(
            &instance.db,
            instance.repo_id,
            instance.owner_id,
            "v1",
            "First",
            None,
            "main",
            false,
            false,
            &instance.root.join(format!("{OWNER}/{REPO}.git")),
        )
        .await
        .expect("create the release");
        instance.lose_commits_of("release_assets").await;
        // Its id is reserved by a row that is written and deleted again, which is
        // not the write this is about.
        instance
            .db
            .execute_unprepared(
                "CREATE TRIGGER commit_outage_undone AFTER DELETE ON release_assets \
                 BEGIN DELETE FROM commit_outage; END;",
            )
            .await
            .expect("spare the reservation");

        upload_asset_from_file(
            &instance.db,
            release.id,
            &instance.storage,
            &instance.root,
            "tool.bin",
            "application/octet-stream",
            instance.owner_id,
            &instance.upload(),
            BYTES.len() as u64,
        )
        .await
        .expect_err("the commit failed");

        // `releases/<owner>/<repo>/<release>/<asset>/<file>`
        let key = instance.recorded("release file", "blob_key").await;
        let file = instance.blob(&key);
        assert!(
            file.exists(),
            "a release file lost its bytes before its commit was known"
        );
        instance.mend("release_assets").await;
        if row_is_there {
            let asset_id = key.rsplit('/').nth(1).unwrap().parse().unwrap();
            release_asset::ActiveModel {
                id: Set(asset_id),
                release_id: Set(release.id),
                filename: Set("tool.bin".to_string()),
                size: Set(BYTES.len() as i64),
                content_type: Set("application/octet-stream".to_string()),
                download_count: Set(0),
                uploader_id: Set(Some(instance.owner_id)),
                created_at: Set(chrono::Utc::now()),
                ..Default::default()
            }
            .insert(&instance.db)
            .await
            .expect("the row that had been committed");
        }
        instance.settle("release file", row_is_there, &file).await;
    }
}

/// Both transactions that publish package files: the one of a new version and
/// the one that adds a file to a version already there.
#[tokio::test]
async fn a_package_keeps_its_files_until_its_commit_is_known() {
    use rg_core::package_registry::artifact::PackageArtifact;
    use rg_core::package_registry::service::{publish, PublishInfo};
    use rg_core::package_registry::storage::PackageStorage;

    let info = |repo_id: i64, author_id: i64, filename: &str| PublishInfo {
        repo_id,
        package_type: "generic".to_string(),
        name: "tool".to_string(),
        version: "1.0.0".to_string(),
        semver: None,
        metadata: None,
        description: None,
        homepage: None,
        repository_url: None,
        npm_dist_tag: None,
        author_id,
        files: vec![(filename.to_string(), PackageArtifact::Bytes(BYTES.to_vec()))],
    };
    for (version_is_there, row_is_there) in [(false, false), (true, false), (true, true)] {
        let instance = Instance::new().await;
        let packages = PackageStorage::new(&instance.root);
        let limits = StorageLimits::default();
        let version_id = if version_is_there {
            let first = publish(
                &instance.db,
                &packages,
                &instance.root,
                info(instance.repo_id, instance.owner_id, "first.bin"),
                &limits,
            )
            .await
            .expect("publish the version");
            Some(first.version_id)
        } else {
            None
        };
        instance.lose_commits_of("package_files").await;

        publish(
            &instance.db,
            &packages,
            &instance.root,
            info(instance.repo_id, instance.owner_id, "tool.bin"),
            &limits,
        )
        .await
        .expect_err("the commit failed");

        let key = instance.recorded("package", "blob_key").await;
        assert!(
            instance.blob(&key).exists(),
            "a package lost its file before its commit was known"
        );
        instance.mend("package_files").await;
        if let (Some(version_id), true) = (version_id, row_is_there) {
            rg_db::ops::package_file_ops::create(
                &instance.db,
                version_id,
                "tool.bin",
                BYTES.len() as i64,
                Default::default(),
                &key,
            )
            .await
            .expect("the row that had been committed");
        }
        instance
            .settle("package", row_is_there, &instance.blob(&key))
            .await;
    }
}

#[tokio::test]
async fn a_new_repository_keeps_its_directory_until_its_commit_is_known() {
    for row_is_there in [true, false] {
        let instance = Instance::new().await;
        instance.lose_commits_of("repositories").await;

        let error = rg_core::repo::service::create_repo(
            &instance.db,
            instance.owner_id,
            "unconfirmed",
            None,
            false,
            &instance.root,
            None,
        )
        .await
        .expect_err("the commit failed");
        assert!(!error.is::<rg_core::error::Conflict>(), "{error:#}");

        let directory = PathBuf::from(instance.recorded("repository", "path").await);
        assert!(
            directory.join("HEAD").exists(),
            "a repository lost its directory before its commit was known"
        );
        instance.mend("repositories").await;
        if row_is_there {
            let now = chrono::Utc::now();
            rg_db::ops::repo_ops::create(
                &instance.db,
                repository::ActiveModel {
                    owner_id: Set(instance.owner_id),
                    name: Set("unconfirmed".to_string()),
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
            .expect("the row that had been committed");
        }
        instance
            .settle("repository", row_is_there, &directory)
            .await;
    }
}

/// The other direction. A deletion sets its bytes aside before it deletes the
/// row, and an error from the `COMMIT` does not say which of the two is left, so
/// the row is asked for. Here it is still there and gets its bytes back.
#[tokio::test]
async fn a_deletion_that_did_not_commit_puts_the_bytes_back() {
    use rg_core::package_registry::artifact::PackageArtifact;
    use rg_core::package_registry::service::{delete_version, publish, PublishInfo};
    use rg_core::package_registry::storage::PackageStorage;
    use rg_core::release::service::{create_release, delete_release, upload_asset_from_file};

    let instance = Instance::new().await;
    let repo_path = instance.root.join(format!("{OWNER}/{REPO}.git"));
    let release = create_release(
        &instance.db,
        instance.repo_id,
        instance.owner_id,
        "v1",
        "First",
        None,
        "main",
        false,
        false,
        &repo_path,
    )
    .await
    .expect("create the release");
    upload_asset_from_file(
        &instance.db,
        release.id,
        &instance.storage,
        &instance.root,
        "tool.bin",
        "application/octet-stream",
        instance.owner_id,
        &instance.upload(),
        BYTES.len() as u64,
    )
    .await
    .expect("upload the asset");
    let packages = PackageStorage::new(&instance.root);
    publish(
        &instance.db,
        &packages,
        &instance.root,
        PublishInfo {
            repo_id: instance.repo_id,
            package_type: "generic".to_string(),
            name: "tool".to_string(),
            version: "1.0.0".to_string(),
            semver: None,
            metadata: None,
            description: None,
            homepage: None,
            repository_url: None,
            npm_dist_tag: None,
            author_id: instance.owner_id,
            files: vec![(
                "tool.bin".to_string(),
                PackageArtifact::Bytes(BYTES.to_vec()),
            )],
        },
        &StorageLimits::default(),
    )
    .await
    .expect("publish the package");

    for fails in [true, false] {
        for table in ["releases", "package_versions"] {
            if fails {
                instance.lose_commits_after("DELETE", table).await;
            } else {
                instance.mend(table).await;
            }
        }
        let release = delete_release(
            &instance.db,
            release.id,
            &instance.storage,
            &instance.root,
            &unlogged(),
        )
        .await;
        let package = delete_version(
            &instance.db,
            &packages,
            &instance.root,
            instance.repo_id,
            "generic",
            "tool",
            "1.0.0".into(),
            &unlogged(),
        )
        .await;

        for (what, answer, prefix) in [
            ("release", release, "releases"),
            ("package", package, "packages"),
        ] {
            assert_eq!(answer.is_err(), fails, "{what}: {answer:?}");
            assert_eq!(
                instance.files_under(prefix, what).await,
                usize::from(fails),
                "{what}: the bytes and the row do not agree after {answer:?}"
            );
        }
    }
}

/// What the answer to a deletion says, and what has to be asked. Nobody asks
/// after an error from before the `COMMIT`, and an answer that cannot be had
/// decides nothing.
#[tokio::test]
async fn the_error_of_a_commit_is_followed_by_the_question() {
    use rg_core::deletion_recovery::{row_deletion, RowDeletion};

    let lost = || anyhow::anyhow!("connection reset").context(rg_db::CommitOutcomeUnknown);
    let instance = Instance::new().await;
    let (db, there, gone) = (&instance.db, instance.repo_id, i64::MAX);

    let answer = row_deletion::<repository::Entity>(db, gone, Err(lost())).await;
    assert!(matches!(answer, RowDeletion::Deleted(true)));
    let answer = row_deletion::<repository::Entity>(db, there, Err(lost())).await;
    assert!(matches!(answer, RowDeletion::Refused(_)));
    let answer =
        row_deletion::<repository::Entity>(db, gone, Err(anyhow::anyhow!("refused"))).await;
    assert!(matches!(answer, RowDeletion::Refused(_)));

    db.clone().close().await.expect("close the database");
    for id in [there, gone] {
        let answer = row_deletion::<repository::Entity>(db, id, Err(lost())).await;
        assert!(matches!(answer, RowDeletion::Undecided(_)));
    }
}

/// Neither `COMMIT` of a publication has to be confirmed for the same request to
/// be able to finish it: not the one that writes the release, and not the one
/// that publishes it once its tag is there.
#[tokio::test]
async fn a_release_whose_commit_was_lost_is_finished_by_its_repetition() {
    for change in ["INSERT", "UPDATE"] {
        let instance = Instance::new().await;
        let commit = rg_core::repo::service::create_or_update_file(
            &instance.db,
            instance.repo_id,
            instance.owner_id,
            OWNER,
            REPO,
            "README.md",
            "to be released",
            "add README.md",
            "main",
            None,
            None,
            OWNER,
            "publisher@example.invalid",
            &instance.root,
        )
        .await
        .expect("commit a file")
        .commit_sha;
        let repo_path = instance.root.join(format!("{OWNER}/{REPO}.git"));
        let publish = || {
            rg_core::release::service::publish_release(
                &instance.db,
                &repo_path,
                instance.repo_id,
                instance.owner_id,
                "v1",
                "First",
                None,
                &commit,
                false,
                false,
                |_| {},
            )
        };
        instance.lose_commits_after(change, "releases").await;
        publish().await.expect_err("the commit failed");
        instance.mend("releases").await;

        let release = *publish()
            .await
            .unwrap_or_else(|error| panic!("{change}: the repetition was refused: {error:#}"))
            .release;

        assert!(!release.is_draft, "{change}");
        assert_eq!(
            rg_core::repo::refs::resolve_commit(&repo_path, "refs/tags/v1").expect(change),
            commit
        );
    }
}

/// Whoever published the bytes is done with them, and the database can be asked
/// a moment later. A server that says that it runs need not be started again for
/// that: its own passes settle what it left (card_dce72e707736).
#[tokio::test]
async fn a_running_server_settles_what_a_lost_commit_left() {
    use rg_core::package_registry::artifact::PackageArtifact;
    use rg_core::package_registry::service::{publish, PublishInfo};
    use rg_core::package_registry::storage::PackageStorage;

    for table in [
        "attachments",
        "artifacts",
        "ci_cache_entries",
        "package_files",
        "repositories",
    ] {
        let instance = Instance::new().await;
        rg_core::lease::announce_server(&instance.root).await;
        let now = chrono::Utc::now();
        let issue = issue::ActiveModel {
            repo_id: Set(instance.repo_id),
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
        let limits = StorageLimits::default();
        instance.lose_commits_of(table).await;

        let (failed, field) = match table {
            "attachments" => (
                rg_core::attachment::create_attachment_from_file(
                    &instance.db,
                    &instance.storage,
                    instance.repo_id,
                    instance.owner_id,
                    rg_core::attachment::AttachmentTarget::Issue(issue.id),
                    "notes.txt",
                    "text/plain",
                    &instance.upload(),
                    BYTES.len() as u64,
                    &limits,
                )
                .await
                .is_err(),
                "blob_key",
            ),
            "artifacts" => (
                rg_core::artifact::publish_from_file(
                    &instance.db,
                    &instance.storage,
                    instance.repo_id,
                    42,
                    "report",
                    &instance.upload(),
                    BYTES.len() as i64,
                    None,
                    None,
                    &limits,
                )
                .await
                .is_err(),
                "blob_key",
            ),
            "ci_cache_entries" => {
                let mut spool = tempfile::NamedTempFile::new_in(&instance.root).expect("spool");
                std::io::Write::write_all(&mut spool, BYTES).expect("fill the spool");
                (
                    rg_core::ci_cache::publish_cache_for_job(
                        &instance.db,
                        &instance.root,
                        instance.repo_id,
                        "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08",
                        spool.into_temp_path(),
                        BYTES.len() as i64,
                        "digest",
                        &limits,
                        None,
                        None,
                    )
                    .await
                    .is_err(),
                    "path",
                )
            }
            "package_files" => (
                publish(
                    &instance.db,
                    &PackageStorage::new(&instance.root),
                    &instance.root,
                    PublishInfo {
                        repo_id: instance.repo_id,
                        package_type: "generic".to_string(),
                        name: "tool".to_string(),
                        version: "1.0.0".to_string(),
                        semver: None,
                        metadata: None,
                        description: None,
                        homepage: None,
                        repository_url: None,
                        npm_dist_tag: None,
                        author_id: instance.owner_id,
                        files: vec![(
                            "tool.bin".to_string(),
                            PackageArtifact::Bytes(BYTES.to_vec()),
                        )],
                    },
                    &limits,
                )
                .await
                .is_err(),
                "blob_key",
            ),
            _ => (
                rg_core::repo::service::create_repo(
                    &instance.db,
                    instance.owner_id,
                    "unconfirmed",
                    None,
                    false,
                    &instance.root,
                    None,
                )
                .await
                .is_err(),
                "path",
            ),
        };
        assert!(failed, "{table}: the commit went through");
        let bytes = match field {
            "blob_key" => instance.blob(&instance.recorded(table, field).await),
            _ => PathBuf::from(instance.recorded(table, field).await),
        };
        assert!(bytes.exists(), "{table}: the bytes were not kept");
        instance.mend(table).await;

        let report = deletion_recovery::RecoveryWatch::default()
            .pass(&instance.db, &instance.root)
            .await;

        assert!(
            !bytes.exists(),
            "{table}: bytes nobody is working on wait for a restart: {report:?}"
        );
        assert_eq!(
            (
                report.discarded_publications + report.discarded_creations,
                report.failed
            ),
            (1, 0),
            "{table}: {report:?}"
        );
        let open = deletion_recovery::journalled_deletion_ids(&instance.storage)
            .await
            .expect("read the journal");
        assert!(open.is_empty(), "{table}: the journal still holds {open:?}");
    }
}
