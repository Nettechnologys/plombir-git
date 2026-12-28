//! Deleting what an account's repositories leave behind them.
//!
//! The transaction that deletes an account names the repositories that went with
//! it ([`rg_db::ops::repository_purge_ops`]). From then on nobody can reach what
//! was in them, and there is nothing to take back: it is deleted in portions, so
//! that no transaction holds the database for long, and so are the files that may
//! have come late. The name goes last. A server that stops in between leaves it,
//! and the recovery pass goes on from there ([`crate::deletion_recovery`]).
//!
//! There can be hundreds of thousands of rows, and whoever deletes the account
//! does not wait for them.
//!
//! It comes after the account and not before: a deletion that fails opens the
//! account again, with every repository as it was.
//!
//! A repository that is there is never purged, whatever the list says. And while a
//! number is on the list, no new repository gets it: what is found under it is of
//! the deleted one from the first portion to the last.

use std::path::Path;
use std::sync::Arc;

use anyhow::Context as _;
use rg_db::ops::repository_purge_ops;
use rg_db::DatabaseConnection;

use crate::blob_storage::{BlobKey, BlobStorage};
use crate::operation_lock::{self, Subject};

/// Rows deleted by one statement.
const PORTION: u64 = 500;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Purged {
    Done,
    /// Somebody else is at it.
    Busy,
    /// There is a repository with this number. It is left alone, and off the list.
    NotGone,
}

/// Delete everything `repo_id` left.
pub(crate) async fn purge(
    db: &DatabaseConnection,
    repo_root: &Path,
    storage: &dyn BlobStorage,
    repo_id: i64,
) -> anyhow::Result<Purged> {
    let Some(lock) = operation_lock::take_if_free(repo_root, Subject::Repository(repo_id)).await?
    else {
        return Ok(Purged::Busy);
    };
    lock.scope(async {
        if repository_purge_ops::is_there(db, repo_id).await? {
            tracing::error!(
                repo_id,
                "a repository that is there was named as one to purge; nothing of it is deleted"
            );
            repository_purge_ops::finish(db, repo_id).await?;
            return Ok(Purged::NotGone);
        }
        // Before the rows of the jobs, through which they are found.
        delete_artifacts(db, storage, repo_id).await?;
        for left in repository_purge_ops::EVERYTHING {
            while repository_purge_ops::delete_portion(db, repo_id, left, PORTION).await? {}
        }
        // The deletion of the repository took the files already. This is for what
        // it could not see: a file whose upload was under way.
        let files = BlobKey::from_segments(["attachments", &repo_id.to_string()])?;
        storage
            .delete_prefix(&files)
            .await
            .with_context(|| format!("failed to delete the attachments at {files}"))?;
        repository_purge_ops::finish(db, repo_id).await?;
        Ok(Purged::Done)
    })
    .await
}

/// Where in the storage the file of an artifact is, if `file` says that. A version
/// of old wrote down the whole path, which can lead out of the storage; the one it
/// wrote on Windows does not begin with a slash.
fn key_of(file: &str) -> Option<BlobKey> {
    let on_a_drive = matches!(file.as_bytes(), [drive, b':', ..] if drive.is_ascii_alphabetic());
    BlobKey::new(file).ok().filter(|_| !on_a_drive)
}

/// Delete the artifacts of the CI jobs, each with its file.
///
/// The deletion of the repository took the files. Should one be there all the
/// same, only its row says so, and so does it to the hourly clean-up.
async fn delete_artifacts(
    db: &DatabaseConnection,
    storage: &dyn BlobStorage,
    repo_id: i64,
) -> anyhow::Result<()> {
    let mut after = 0;
    loop {
        let artifacts = repository_purge_ops::artifacts(db, repo_id, after, PORTION).await?;
        let Some((last, _)) = artifacts.last() else {
            return Ok(());
        };
        after = *last;
        let mut gone = Vec::new();
        for (id, file) in artifacts {
            match key_of(&file) {
                Some(key) => {
                    storage
                        .delete(&key)
                        .await
                        .with_context(|| format!("failed to delete the artifact at {key}"))?;
                }
                None if tokio::fs::try_exists(&file).await.unwrap_or(true) => {
                    tracing::warn!(
                        repo_id,
                        artifact_id = id,
                        file,
                        "kept the row of an artifact of a deleted repository: its file is still there"
                    );
                    continue;
                }
                None => {}
            }
            gone.push(id);
        }
        repository_purge_ops::delete_artifacts(db, &gone).await?;
    }
}

/// [`purge`] what is there to purge, right after an account is gone, without
/// keeping the caller. What fails is left to recovery: the account is deleted all
/// the same.
///
/// It belongs to no tracker that a stop of the server waits for. It can take
/// minutes, and may be dropped anywhere: recovery goes on with it.
pub(crate) fn purge_in_background(
    db: &DatabaseConnection,
    repo_root: &Path,
    storage: &Arc<dyn BlobStorage>,
) {
    let (db, repo_root, storage) = (db.clone(), repo_root.to_path_buf(), storage.clone());
    tokio::spawn(async move {
        let repositories = match repository_purge_ops::pending(&db).await {
            Ok(repositories) => repositories,
            Err(error) => {
                tracing::warn!(
                    error = %format!("{error:#}"),
                    "could not list what the repositories of a deleted account left; recovery \
                     deletes it"
                );
                return;
            }
        };
        for repo_id in repositories {
            if let Err(error) = purge(&db, &repo_root, storage.as_ref(), repo_id).await {
                tracing::warn!(
                    repo_id,
                    error = %format!("{error:#}"),
                    "could not delete all that a repository of a deleted account left; recovery \
                     goes on with it"
                );
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blob_storage::LocalBlobStorage;
    use rg_db::entities::{artifact, pipeline, pipeline_job, pipeline_stage};
    use sea_orm::{ActiveModelTrait, EntityTrait, QueryOrder, Set};

    /// W23S-N3: a path is not a key because it has no slash in front.
    #[test]
    fn a_path_on_a_drive_is_no_key() {
        for path in [
            "C:/data/artifacts/7/site",
            "d:/site",
            "C:site",
            "/data/7",
            "C:\\data",
        ] {
            assert!(key_of(path).is_none(), "{path}");
        }
        for key in ["artifacts/jobs/7/site", "artifacts/jobs/7/a:b"] {
            assert_eq!(key_of(key).map(|key| key.to_string()).as_deref(), Some(key));
        }
    }

    /// W23S-N2: a number on the list that a repository has is a mistake of the list.
    #[tokio::test]
    async fn a_repository_that_is_there_is_not_purged() {
        let db = crate::test_support::migrated_memory_database().await;
        let root = tempfile::tempdir().unwrap();
        let storage = LocalBlobStorage::new(root.path());
        let now = chrono::Utc::now();
        let owner = rg_db::ops::user_ops::create_user(&db, "alice", "a@example.com", "", "Alice")
            .await
            .unwrap();
        for (name, deleted_at) in [("live", None), ("deleted", Some(now))] {
            let repo = rg_db::entities::repository::ActiveModel {
                owner_id: Set(owner.id),
                name: Set(name.to_string()),
                is_private: Set(false),
                default_branch: Set("main".to_string()),
                stars_count: Set(0),
                forks_count: Set(0),
                created_at: Set(now),
                updated_at: Set(now),
                deleted_at: Set(deleted_at),
                ..Default::default()
            }
            .insert(&db)
            .await
            .unwrap();
            rg_db::entities::milestone::ActiveModel {
                repo_id: Set(repo.id),
                title: Set("1.0".to_string()),
                state: Set("open".to_string()),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            }
            .insert(&db)
            .await
            .unwrap();
            let file = root.path().join(format!("attachments/{}/a/notes", repo.id));
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, b"words").unwrap();
            rg_db::entities::repository_purge::ActiveModel {
                repo_id: Set(repo.id),
                created_at: Set(now),
            }
            .insert(&db)
            .await
            .unwrap();

            let purged = purge(&db, root.path(), &storage, repo.id).await.unwrap();

            assert_eq!(purged, Purged::NotGone, "{name}");
            assert!(file.exists(), "{name}: its file is deleted");
            let milestones = rg_db::entities::milestone::Entity::find().all(&db).await;
            assert!(
                milestones.unwrap().iter().any(|row| row.repo_id == repo.id),
                "{name}: its rows are deleted"
            );
            assert_eq!(
                repository_purge_ops::pending(&db).await.unwrap(),
                Vec::<i64>::new(),
                "{name}: it is tried again and again"
            );
        }
    }

    /// card_91da6ffb60ad: only its row says where the file of an artifact is. The row
    /// goes with the file, and stays with one that is not to be deleted here.
    #[tokio::test]
    async fn the_row_of_an_artifact_goes_after_its_file_and_not_without_it() {
        let db = crate::test_support::migrated_memory_database().await;
        let root = tempfile::tempdir().unwrap();
        let storage = LocalBlobStorage::new(root.path());
        let now = chrono::Utc::now();
        let pipeline = pipeline::ActiveModel {
            repo_id: Set(7),
            commit_sha: Set("abc".to_string()),
            ref_name: Set("refs/heads/main".to_string()),
            status: Set("success".to_string()),
            trigger_type: Set("push".to_string()),
            created_at: Set(now.naive_utc()),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();
        let stage = pipeline_stage::ActiveModel {
            pipeline_id: Set(pipeline.id),
            name: Set("build".to_string()),
            stage_order: Set(0),
            status: Set("success".to_string()),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();
        let job = pipeline_job::ActiveModel {
            stage_id: Set(stage.id),
            repo_id: Set(Some(7)),
            name: Set("build".to_string()),
            script: Set("true".to_string()),
            allow_failure: Set(false),
            when_condition: Set("on_success".to_string()),
            status: Set("success".to_string()),
            log_length: Set(0),
            log_kept: Set(0),
            log_kept_bytes: Set(0),
            attempt: Set(1),
            live_log_next: Set(0),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();

        let blob = format!("artifacts/jobs/{}/late", job.id);
        let blob_file = root.path().join(&blob);
        std::fs::create_dir_all(blob_file.parent().unwrap()).unwrap();
        // Where old versions put it, and wrote the whole path into the row.
        let of_old = root.path().join("of-old");
        for file in [&blob_file, &of_old] {
            std::fs::write(file, b"words").unwrap();
        }
        let of_old = of_old.display().to_string();
        let gone = root.path().join("gone").display().to_string();
        for file_path in [&blob, "artifacts/jobs/0/gone", &of_old, &gone] {
            artifact::ActiveModel {
                job_id: Set(job.id),
                name: Set("site".to_string()),
                file_path: Set(file_path.to_string()),
                size: Set(5),
                created_at: Set(now),
                ..Default::default()
            }
            .insert(&db)
            .await
            .unwrap();
        }

        let purged = purge(&db, root.path(), &storage, 7).await.unwrap();
        assert_eq!(purged, Purged::Done);

        assert!(!blob_file.exists(), "nothing names this file any more");
        assert!(Path::new(&of_old).exists());
        let left = artifact::Entity::find()
            .order_by_asc(artifact::Column::Id)
            .all(&db)
            .await
            .unwrap();
        let left: Vec<_> = left.into_iter().map(|row| row.file_path).collect();
        assert_eq!(left, [of_old]);
        let jobs = pipeline_job::Entity::find().all(&db).await.unwrap();
        assert!(jobs.is_empty(), "{jobs:?}");
    }
}
