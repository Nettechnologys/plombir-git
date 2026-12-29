//! A CI artifact or a cache archive whose deletion failed, and which could not
//! be put back at once.
//!
//! card_75fc14888eb1: the row is live and its bytes are aside. The journal entry
//! of the deletion is all that knows where, so it stays until they are home, and
//! a second deletion of the row does not begin before that.

use std::path::{Path, PathBuf};
use std::time::Duration;

use rg_core::deletion_recovery::RecoveryWatch;
use rg_http::api::ci_retention::cleanup_expired_storage;
use sea_orm::{ActiveModelTrait as _, ConnectionTrait as _, Set, TransactionTrait as _};

use crate::artifact_deletion_storage_tests::{download, upload_artifact};
use crate::common::{
    build_test_app_state, create_repo,
    fault::{fail_db_writes, spawn_test_app_for_fault_sweep, DbWrite, FaultSweepApp},
    register_full, setup_test_db_with_connections,
};

const ARCHIVE: &[u8] = b"a cache somebody can still use";

async fn delete_artifact(app: &FaultSweepApp, token: &str, artifact_id: i64) -> u16 {
    reqwest::Client::new()
        .delete(format!("{}/api/v1/artifacts/{artifact_id}", app.base))
        .bearer_auth(token)
        .send()
        .await
        .expect("delete artifact")
        .status()
        .as_u16()
}

/// Every file under `root`, whatever it is called. Nothing when it is not there.
fn files_under(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut directories = vec![root.to_path_buf()];
    while let Some(directory) = directories.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            assert!(!directory.exists(), "cannot read {}", directory.display());
            continue;
        };
        for entry in entries {
            let path = entry.expect("read a directory entry").path();
            if path.is_dir() {
                directories.push(path);
            } else {
                files.push(path);
            }
        }
    }
    files
}

/// An artifact of `owner` whose deletion the database refused and whose bytes
/// the store did not take back.
async fn unrestored_artifact(owner: &str) -> (FaultSweepApp, String, i64, PathBuf) {
    let app = spawn_test_app_for_fault_sweep().await;
    rg_core::lease::announce_server(&app.repo_root).await;
    let (token, _) = register_full(&app.base, owner, &format!("{owner}@example.com")).await;
    let repo_id = create_repo(&app.base, &token, "ci").await;
    let (artifact_id, live) = upload_artifact(&app, repo_id, "report.txt").await;

    let refused = fail_db_writes(&app.db, "artifacts", DbWrite::Delete).await;
    app.blob_faults.fail_restore();
    assert_eq!(delete_artifact(&app, &token, artifact_id).await, 500);
    refused.clear().await;
    assert!(!live.exists(), "fixture: the bytes are aside");
    (app, token, artifact_id, live)
}

#[tokio::test]
async fn an_artifact_that_could_not_be_put_back_is_put_back_later() {
    let (app, token, artifact_id, live) = unrestored_artifact("artifact-later").await;

    let report = RecoveryWatch::default().pass(&app.db, &app.repo_root).await;

    assert!(
        live.exists(),
        "the row is live, and nothing knows any more where its bytes are: {report:?}"
    );
    assert_eq!((report.restored, report.failed), (1, 0), "{report:?}");
    let response = download(&app, &token, artifact_id).await;
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.bytes().await.unwrap().as_ref(),
        b"bytes of report.txt"
    );
}

#[tokio::test]
async fn a_repeated_artifact_deletion_waits_for_the_bytes_of_the_first() {
    let (app, token, artifact_id, _live) = unrestored_artifact("artifact-again").await;

    assert_eq!(
        delete_artifact(&app, &token, artifact_id).await,
        409,
        "the row went while its bytes were still aside"
    );
    assert!(
        rg_db::ops::artifact_ops::get_by_id(&app.db, artifact_id)
            .await
            .unwrap()
            .is_some(),
        "a refused deletion took the row"
    );

    app.blob_faults.heal();
    assert_eq!(delete_artifact(&app, &token, artifact_id).await, 204);
    let left: Vec<_> = files_under(&app.repo_root.join("_deleted"))
        .into_iter()
        .chain(files_under(&app.repo_root.join("artifacts")))
        .collect();
    assert_eq!(
        left,
        Vec::<PathBuf>::new(),
        "bytes nothing names were left behind"
    );
}

/// A server with one expired cache whose deletion the database refused, and
/// whose archive could not take its name back. The name is free again.
struct UnrestoredCache {
    state: rg_http::AppState,
    root: PathBuf,
    archive: PathBuf,
    _directory: tempfile::TempDir,
}

impl UnrestoredCache {
    /// The archive is an ordinary file, so what keeps it from going back is a
    /// directory that has taken its name in the meantime.
    async fn new() -> Self {
        let (db, directory) = setup_test_db_with_connections(4).await;
        let root = directory.path().join("repos");
        std::fs::create_dir_all(&root).unwrap();
        rg_core::lease::announce_server(&root).await;
        let state = build_test_app_state(db.clone(), root.clone());
        let archive = expired_cache(&db, &root).await;

        // Nobody else can write while this transaction lasts, so the sweep
        // stands between setting the archive aside and deleting its row.
        let refused = fail_db_writes(&db, "ci_cache_entries", DbWrite::Delete).await;
        let writer = db.begin().await.unwrap();
        writer
            .execute_unprepared("UPDATE repositories SET updated_at = updated_at WHERE 1 = 0")
            .await
            .unwrap();
        let sweep = tokio::spawn({
            let state = state.clone();
            async move { cleanup_expired_storage(&state, None).await }
        });
        tokio::time::timeout(Duration::from_secs(60), async {
            while archive.exists() {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("the sweep sets the archive aside");
        std::fs::create_dir(&archive).expect("take the name of the archive");
        writer.rollback().await.unwrap();
        let summary = sweep.await.unwrap().expect("the sweep ends");
        assert_eq!((summary.caches_deleted, summary.failures), (0, 1));
        refused.clear().await;
        std::fs::remove_dir(&archive).expect("give the name back");
        Self {
            state,
            root,
            archive,
            _directory: directory,
        }
    }
}

/// Publish a cache whose lifetime is over, and answer where its archive is.
async fn expired_cache(db: &rg_db::DatabaseConnection, root: &Path) -> PathBuf {
    let owner =
        rg_db::ops::user_ops::create_user(db, "cacher", "cacher@example.invalid", "", "Cacher")
            .await
            .expect("create the owner");
    let repo = rg_core::repo::service::create_repo(db, owner.id, "ci", None, false, root, None)
        .await
        .expect("create the repository");
    let mut spool = tempfile::NamedTempFile::new_in(root).expect("spool");
    std::io::Write::write_all(&mut spool, ARCHIVE).expect("fill the spool");
    let (entry, _) = rg_core::ci_cache::publish_cache_for_job(
        db,
        root,
        repo.id,
        "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08",
        spool.into_temp_path(),
        ARCHIVE.len() as i64,
        "digest",
        &rg_core::storage_quota::StorageLimits::default(),
        None,
        None,
    )
    .await
    .expect("publish the cache");
    let archive = PathBuf::from(&entry.file_path);
    let mut expired: rg_db::entities::ci_cache_entry::ActiveModel = entry.into();
    expired.expires_at = Set((chrono::Utc::now() - chrono::Duration::days(1)).into());
    expired.update(db).await.expect("expire the cache");
    archive
}

#[tokio::test]
async fn a_cache_archive_that_could_not_be_put_back_is_put_back_later() {
    let cache = UnrestoredCache::new().await;

    let report = RecoveryWatch::default()
        .pass(&cache.state.db, &cache.root)
        .await;

    assert_eq!(
        std::fs::read(&cache.archive).ok().as_deref(),
        Some(ARCHIVE),
        "the row is live, and nothing knows any more where its archive is: {report:?}"
    );
    assert_eq!((report.restored, report.failed), (1, 0), "{report:?}");
}

#[tokio::test]
async fn a_repeated_cache_sweep_takes_along_what_the_first_one_left_aside() {
    let cache = UnrestoredCache::new().await;

    let summary = cleanup_expired_storage(&cache.state, None).await.unwrap();

    assert_eq!((summary.caches_deleted, summary.failures), (1, 0));
    assert_eq!(
        files_under(&cache.root.join("_ci_cache")),
        Vec::<PathBuf>::new(),
        "an archive nothing names was left behind"
    );
}
