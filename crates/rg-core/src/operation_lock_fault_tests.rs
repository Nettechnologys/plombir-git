//! Moving, deleting and recovering repositories where locking a file fails.
//!
//! A file system without locks and a system that could not lock this time are
//! two answers. The first leaves one server alone with its repositories, and it
//! has to keep its own requests apart. The second says nothing about who else is
//! at work, so nothing may begin on the strength of it.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use sea_orm::{ActiveValue::Set, ConnectionTrait as _, DatabaseConnection};

use crate::blob_storage::{BlobKey, BlobStorage as _, LocalBlobStorage};
use crate::deletion_recovery::{self, StagedBytes};
use crate::operation_lock::{self, faults, Subject};
use crate::package_registry::oci::storage::OciStorage;

/// What a file system without locks answers.
const NO_LOCKS: i32 = libc::EOPNOTSUPP;

/// What can go wrong with locking on a file system that has locks. `ENOLCK` is
/// Linux being out of memory for them.
const FAILURES: [i32; 4] = [libc::ENOLCK, libc::EIO, libc::EACCES, libc::EMFILE];

/// `alice/site`, with its directory and one stored package file.
struct Instance {
    _dir: tempfile::TempDir,
    root: PathBuf,
    db: DatabaseConnection,
    storage: LocalBlobStorage,
    oci: OciStorage,
    owner_id: i64,
    repo_id: i64,
}

fn package_key(name: &str) -> BlobKey {
    BlobKey::from_segments(["packages", "alice", name, "package.bin"]).unwrap()
}

impl Instance {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let url = format!(
            "sqlite://{}?mode=rwc",
            dir.path().join("locks.db").display()
        );
        let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 4)
            .await
            .unwrap();
        rg_db::run_migrations(&db).await.unwrap();
        let owner_id = account(&db, "alice").await;
        let now = chrono::Utc::now();
        let repo = rg_db::ops::repo_ops::create(
            &db,
            rg_db::entities::repository::ActiveModel {
                owner_id: Set(owner_id),
                name: Set("site".to_string()),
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
        .unwrap();

        let root = dir.path().join("repos");
        std::fs::create_dir_all(root.join("alice/site.git")).unwrap();
        let storage = LocalBlobStorage::new(root.clone());
        storage
            .put(&package_key("site"), b"package bytes")
            .await
            .unwrap();
        let oci = OciStorage::from_backend(
            Arc::new(LocalBlobStorage::new(root.clone())),
            root.join("_oci_uploads"),
            Some(root.clone()),
        );
        Self {
            _dir: dir,
            root,
            db,
            storage,
            oci,
            owner_id,
            repo_id: repo.id,
        }
    }

    async fn rename(&self, new_name: &str) -> anyhow::Result<()> {
        crate::repo::service::rename_repo(
            &self.db,
            self.repo_id,
            "alice",
            "site",
            new_name,
            Default::default(),
            &self.root,
            &self.storage,
            &self.oci,
            &crate::audit::AuditEvent::of_a_test(),
        )
        .await
        .map(|_| ())
    }

    async fn delete(&self) -> anyhow::Result<()> {
        let repo = rg_db::ops::repo_ops::find_by_id(&self.db, self.repo_id)
            .await?
            .expect("the repository is live");
        crate::repo::service::delete_repo(&self.db, &self.root, &self.storage, &self.oci, &repo)
            .await
    }

    async fn delete_owner(&self) -> anyhow::Result<()> {
        crate::user::service::delete_user(
            &self.db,
            None,
            &self.root,
            &crate::blob_storage::shared_for_a_test(&self.root),
            &self.oci,
            self.owner_id,
            &crate::audit::AuditEvent::of_a_test(),
        )
        .await
    }

    /// Every operation that would take `alice/site` away from where it is.
    async fn attempts(&self) -> [(&'static str, anyhow::Result<()>); 3] {
        [
            ("rename", self.rename("moved").await),
            ("deletion", self.delete().await),
            ("deletion of the account", self.delete_owner().await),
        ]
    }

    /// What a process that died right before the ownership commit leaves of a
    /// rename to `alice/<new_name>`.
    async fn leave_a_dead_rename(&self, new_name: &str) {
        let lock = operation_lock::take(&self.root, Subject::Repository(self.repo_id))
            .await
            .unwrap();
        let (source, destination) = (self.git_dir("site"), self.git_dir(new_name));
        let prefix = |name| BlobKey::from_segments(["packages", "alice", name]).unwrap();
        let (live, moved) = (prefix("site"), prefix(new_name));
        lock.scope(async {
            deletion_recovery::open_repository_move(
                &self.storage,
                "0123456789abcdef0123456789abcdef",
                self.repo_id,
                vec![
                    StagedBytes::path(&source, &destination).unwrap(),
                    StagedBytes::blob_prefix(&live, &moved),
                ],
            )
            .await
            .unwrap();
            std::fs::rename(&source, &destination).unwrap();
            assert!(self.storage.move_prefix(&live, &moved).await.unwrap());
        })
        .await;
    }

    fn git_dir(&self, name: &str) -> PathBuf {
        self.root.join(format!("alice/{name}.git"))
    }

    async fn is_whole_at(&self, name: &str) -> bool {
        self.git_dir(name).is_dir() && self.storage.exists(&package_key(name)).await.unwrap()
    }

    async fn journal(&self) -> Vec<String> {
        deletion_recovery::journalled_deletion_ids(&self.storage)
            .await
            .unwrap()
            .into_iter()
            .collect()
    }

    async fn assert_untouched(&self, at: &str) {
        let repo = rg_db::ops::repo_ops::find_by_id(&self.db, self.repo_id)
            .await
            .unwrap();
        assert!(
            repo.is_some_and(|repo| repo.name == "site"),
            "{at}: the row"
        );
        assert!(self.is_whole_at("site").await, "{at}: the bytes");
        assert_eq!(self.journal().await, Vec::<String>::new(), "{at}");
        assert!(is_open(&self.db, self.owner_id).await, "{at}: the account");
    }

    async fn recover(&self) -> deletion_recovery::RecoveryReport {
        deletion_recovery::recover_interrupted_storage_at(&self.db, &self.root, Duration::ZERO)
            .await
    }
}

async fn account(db: &DatabaseConnection, name: &str) -> i64 {
    rg_db::ops::user_ops::create_user(db, name, &format!("{name}@example.invalid"), "", name)
        .await
        .unwrap()
        .id
}

async fn is_open(db: &DatabaseConnection, user_id: i64) -> bool {
    rg_db::ops::user_ops::user_namespace_is_open(db, user_id)
        .await
        .unwrap()
}

/// One server, no file locks, and a move that takes longer than a lease lasts.
/// The lease may be taken over by then, and so it is not what keeps the second
/// request away: were it let in, a third repository could take the old address
/// and be moved by the first request when that goes on.
#[tokio::test]
async fn a_second_operation_is_refused_where_there_are_no_file_locks() {
    let instance = Instance::new().await;
    faults::refuse(&instance.root, NO_LOCKS);
    let first = operation_lock::take(&instance.root, Subject::Repository(instance.repo_id))
        .await
        .expect("an operation works without file locks");
    instance
        .db
        .execute_unprepared(&format!(
            "INSERT INTO repository_transfer_lease \
             (repo_id, token, source_namespace, destination_namespace, since) \
             VALUES ({}, 'the-first', 'alice', 'alice', '2024-01-01 00:00:00')",
            instance.repo_id
        ))
        .await
        .unwrap();

    for (what, ended) in instance.attempts().await {
        let refused = ended.expect_err(what);
        assert!(
            refused.downcast_ref::<crate::error::Conflict>().is_some(),
            "{what}: {refused:#}"
        );
        instance.assert_untouched(what).await;
    }

    drop(first);
    instance
        .rename("moved")
        .await
        .expect("the repository is free");
    assert!(instance.is_whole_at("moved").await);
}

/// The repository was renamed after the request was let in, and another one has the
/// name the request came with.
#[tokio::test]
async fn a_rename_is_of_the_repository_it_was_asked_for() {
    let instance = Instance::new().await;
    instance.rename("elsewhere").await.expect("it is free");
    let next = crate::repo::service::create_repo(
        &instance.db,
        instance.owner_id,
        "site",
        None,
        false,
        &instance.root,
        None,
    )
    .await
    .expect("the name is free");

    let refused = instance.rename("moved").await.expect_err("it is not there");
    assert!(refused.is::<crate::error::NotFound>(), "{refused:#}");
    for (id, name) in [(instance.repo_id, "elsewhere"), (next.id, "site")] {
        let row = rg_db::ops::repo_ops::find_by_id(&instance.db, id).await;
        assert_eq!(row.unwrap().expect("it is live").name, name);
        assert!(instance.git_dir(name).is_dir(), "{name}");
    }
}

/// Not having managed to lock this time does not say that nobody ever can.
#[tokio::test]
async fn a_failure_to_lock_refuses_the_operation_before_it_begins() {
    let instance = Instance::new().await;
    for errno in FAILURES {
        for what in ["rename", "deletion", "deletion of the account"] {
            faults::refuse_once(&instance.root, errno);
            let ended = match what {
                "rename" => instance.rename("moved").await,
                "deletion" => instance.delete().await,
                _ => instance.delete_owner().await,
            };
            let at = format!("{what}, error {errno}");
            assert!(ended.is_err(), "{at}: it went on without a lock");
            instance.assert_untouched(&at).await;
        }
    }
}

/// card_9a9460eaaa32: an upload and a merge ask for one of these before anything
/// else, and were told that the server is broken.
#[tokio::test]
async fn an_upload_and_a_merge_come_back_when_the_lock_could_not_be_asked_for() {
    let root = tempfile::tempdir().unwrap();
    for errno in FAILURES {
        faults::refuse(root.path(), errno);
        let began = std::time::Instant::now();
        let upload = operation_lock::share_for_upload(root.path(), 7).await;
        let merge = operation_lock::take(root.path(), Subject::Merge(7)).await;
        let rename = operation_lock::take(root.path(), Subject::Repository(7)).await;
        faults::clear(root.path());
        // Nobody waits for a lock that fails.
        assert!(began.elapsed() < Duration::from_secs(5));
        for (what, ended) in [("upload", upload), ("merge", merge)] {
            let error = ended.err().expect("it went on without a lock");
            assert!(
                error.is::<crate::error::TryAgain>(),
                "{what}, error {errno}: {error:#}"
            );
            assert!(operation_lock::is_busy(&error), "{what}: {error:#}");
            let told = crate::error::client_facing_message(&error).unwrap();
            assert!(!told.contains(root.path().to_str().unwrap()), "{told}");
        }
        let error = rename.err().expect("it went on without a lock");
        assert!(!operation_lock::is_busy(&error), "{error:#}");
    }
}

/// Recovery works under a lock or not at all, also on the one server that a
/// SQLite database has.
#[tokio::test]
async fn recovery_changes_nothing_while_it_cannot_lock() {
    let instance = Instance::new().await;
    instance.leave_a_dead_rename("moved").await;
    let claimed = account(&instance.db, "bob").await;
    let lock = operation_lock::take(&instance.root, Subject::Account(claimed))
        .await
        .unwrap();
    assert!(
        rg_db::ops::user_ops::begin_user_retirement(&instance.db, claimed)
            .await
            .unwrap()
    );
    drop(lock);
    let claim_is_there = || async {
        rg_db::ops::user_ops::list_user_retirements(&instance.db)
            .await
            .unwrap()
            .iter()
            .any(|user| user.id == claimed)
    };

    for errno in FAILURES.into_iter().chain([NO_LOCKS]) {
        faults::refuse(&instance.root, errno);
        let report = instance.recover().await;
        assert!(
            instance.is_whole_at("moved").await,
            "error {errno}: bytes moved without a lock: {report:?}"
        );
        assert_eq!(instance.journal().await.len(), 1, "error {errno}");
        assert!(claim_is_there().await, "error {errno}: {report:?}");
        assert!(report.failed > 0, "error {errno}: {report:?}");
    }

    faults::clear(&instance.root);
    let report = instance.recover().await;
    assert!(instance.is_whole_at("site").await, "{report:?}");
    assert_eq!(instance.journal().await, Vec::<String>::new());
    assert!(!claim_is_there().await, "{report:?}");
}

/// Recovery stays away where there are no file locks, so the next request for
/// the repository is what brings its bytes home.
#[tokio::test]
async fn the_next_operation_settles_a_dead_one_where_there_are_no_file_locks() {
    let instance = Instance::new().await;
    faults::refuse(&instance.root, NO_LOCKS);
    instance.leave_a_dead_rename("elsewhere").await;

    instance.rename("moved").await.expect("the second rename");

    assert!(instance.is_whole_at("moved").await);
    assert!(!instance.is_whole_at("elsewhere").await);
    assert_eq!(instance.journal().await, Vec::<String>::new());
}

/// An older version takes no locks, so whether it is still at work cannot be
/// told: only a start of this server settles what it left, once that is an hour
/// old. Whoever is refused until then has no log to read, and is told so.
#[tokio::test]
async fn an_older_versions_unfinished_move_says_what_has_to_be_done() {
    let instance = Instance::new().await;
    instance.leave_a_dead_rename("moved").await;
    let key = deletion_recovery::journal_key("0123456789abcdef0123456789abcdef").unwrap();
    let mut entry: serde_json::Value =
        serde_json::from_slice(&instance.storage.get(&key).await.unwrap()).unwrap();
    entry["locked"] = false.into();
    entry["staged_at"] = serde_json::json!(chrono::Utc::now() - chrono::Duration::minutes(10));
    instance
        .storage
        .put(&key, &serde_json::to_vec(&entry).unwrap())
        .await
        .unwrap();

    for (what, ended) in [
        ("rename", instance.rename("elsewhere").await),
        ("deletion", instance.delete().await),
    ] {
        let refused = ended.expect_err(what);
        let told = refused
            .downcast_ref::<crate::error::Conflict>()
            .unwrap_or_else(|| panic!("{what}: {refused:#}"))
            .to_string();
        for needed in [
            "older version",
            "stop every server",
            "an hour old",
            "restart",
        ] {
            assert!(
                told.contains(needed),
                "{what} does not say `{needed}`: {told}"
            );
        }
    }
    assert!(
        instance.is_whole_at("moved").await,
        "the older version may still be moving these bytes"
    );
}

/// Every pass of every mirror asks for the clone. That the file system has no
/// locks is said at the start, and by what moves or deletes a repository.
#[tokio::test]
async fn a_mirror_pass_does_not_say_each_time_that_there_are_no_file_locks() {
    let root = tempfile::tempdir().unwrap();
    faults::refuse(root.path(), NO_LOCKS);
    let (logs, _guard) = crate::test_support::CapturedLogs::capture();

    let clone = operation_lock::take(root.path(), Subject::MirrorClone(5))
        .await
        .expect("a pass works without file locks");
    assert_eq!(logs.rendered(), "");
    let again = operation_lock::take(root.path(), Subject::MirrorClone(5)).await;
    assert!(
        again.is_err(),
        "within this server it is taken all the same"
    );
    drop(clone);

    operation_lock::take(root.path(), Subject::Repository(5))
        .await
        .unwrap();
    assert!(logs.rendered().contains("no file locks"));
}

/// The next move of a repository settles what a dead deletion of it left aside,
/// but not the clone of its mirror while a git is at it.
#[tokio::test]
async fn a_move_does_not_settle_a_clone_that_a_git_is_still_at() {
    let instance = Instance::new().await;
    let live = crate::mirror::service::mirror_clone_path(&instance.root, instance.repo_id);
    let staged = live.with_extension("mirror.deleted");
    std::fs::create_dir(&staged).unwrap();
    let repository = operation_lock::take(&instance.root, Subject::Repository(instance.repo_id))
        .await
        .unwrap();
    repository
        .scope(deletion_recovery::open_repository_deletion(
            &instance.storage,
            "0123456789abcdef0123456789abcdef",
            instance.repo_id,
            vec![StagedBytes::path(&live, &staged).unwrap()],
        ))
        .await
        .unwrap();
    drop(repository);
    let git = operation_lock::take(&instance.root, Subject::MirrorClone(instance.repo_id))
        .await
        .unwrap();

    let refused = instance.rename("moved").await.expect_err("it goes on");
    assert!(refused.is::<crate::error::Conflict>(), "{refused:#}");
    assert!(staged.exists() && !live.exists());
    assert_eq!(instance.journal().await.len(), 1);
    assert!(instance.is_whole_at("site").await);

    drop(git);
    instance.rename("moved").await.expect("the clone is free");
    assert!(live.exists() && !staged.exists());
    assert_eq!(instance.journal().await, Vec::<String>::new());
}

/// card_71f0f67008a8: a rename that changes the default branch too has moved `HEAD`
/// before it died, and the row names the old branch.
#[tokio::test]
async fn an_unfinished_rename_gives_head_back_along_with_the_directory() {
    let git = |args: &[&str]| {
        let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
        git.run(args, None).unwrap().ensure_success().unwrap();
    };
    for journaled in [true, false] {
        let instance = Instance::new().await;
        let source = instance.git_dir("site");
        std::fs::remove_dir(&source).unwrap();
        let at = source.to_str().unwrap();
        git(&["init", "-q", "--bare", "--initial-branch=main", at]);
        let tree = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
        git(&["-C", at, "hash-object", "-w", "-t", "tree", "/dev/null"]);
        let who = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
        for branch in ["main", "dev"] {
            let commit = [&["-C", at], &who[..], &["commit-tree", tree, "-m", branch]].concat();
            let gateway = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
            let commit = gateway.run(&commit, None).unwrap();
            commit.ensure_success().unwrap();
            let name = format!("refs/heads/{branch}");
            git(&["-C", at, "update-ref", &name, commit.stdout_str().trim()]);
        }
        git(&["-C", at, "symbolic-ref", "HEAD", "refs/heads/dev"]);
        if journaled {
            instance.leave_a_dead_rename("moved").await;
        } else {
            // It died between `HEAD` and its journal entry, and left its lease.
            let bid = rg_db::ops::repo_ops::bid_for_transfer_lease(
                &instance.db,
                instance.repo_id,
                instance.owner_id,
                None,
                "alice",
                "alice",
                &deletion_recovery::new_move_id(instance.repo_id),
                chrono::Utc::now() - rg_db::ops::repo_ops::TRANSFER_LEASE_STALE_AFTER,
            )
            .await
            .unwrap();
            assert!(matches!(
                bid,
                rg_db::ops::repo_ops::TransferLeaseBid::Granted
            ));
        }

        let report = instance.recover().await;

        assert!(instance.is_whole_at("site").await, "{report:?}");
        assert_eq!(instance.journal().await, Vec::<String>::new());
        let head = std::fs::read_to_string(source.join("HEAD")).unwrap();
        assert_eq!(
            head.trim(),
            "ref: refs/heads/main",
            "journaled: {journaled}, {report:?}"
        );
    }
}
