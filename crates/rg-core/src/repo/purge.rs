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

use std::path::Path;

use anyhow::Context as _;
use rg_db::ops::repository_purge_ops;
use rg_db::DatabaseConnection;

use crate::blob_storage::{BlobKey, BlobStorage};
use crate::operation_lock::{self, Subject};

/// Rows deleted by one statement.
const PORTION: u64 = 500;

/// Delete everything `repo_id` left. `false` when somebody else is at it.
pub(crate) async fn purge(
    db: &DatabaseConnection,
    repo_root: &Path,
    storage: &dyn BlobStorage,
    repo_id: i64,
) -> anyhow::Result<bool> {
    let Some(lock) = operation_lock::take_if_free(repo_root, Subject::Repository(repo_id)).await?
    else {
        return Ok(false);
    };
    lock.scope(async {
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
        Ok(true)
    })
    .await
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
            match BlobKey::new(file.as_str()) {
                Ok(key) => {
                    storage
                        .delete(&key)
                        .await
                        .with_context(|| format!("failed to delete the artifact at {key}"))?;
                }
                // A path of an old version, which can lead out of the storage.
                Err(_) if tokio::fs::try_exists(&file).await.unwrap_or(true) => {
                    tracing::warn!(
                        repo_id,
                        artifact_id = id,
                        file,
                        "kept the row of an artifact of a deleted repository: its file is still there"
                    );
                    continue;
                }
                Err(_) => {}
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
pub(crate) fn purge_in_background(db: &DatabaseConnection, repo_root: &Path) {
    let (db, repo_root) = (db.clone(), repo_root.to_path_buf());
    tokio::spawn(async move {
        let storage = crate::blob_storage::instance_blob_storage(&repo_root);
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
            if let Err(error) = purge(&db, &repo_root, &storage, repo_id).await {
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

        assert!(purge(&db, root.path(), &storage, 7).await.unwrap());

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
