//! Deleting what an account's repositories leave behind them.
//!
//! The transaction that deletes an account names the repositories that went with
//! it ([`rg_db::ops::repository_purge_ops`]). From then on nobody can reach their
//! issues and pull requests, and there is nothing to take back: they are deleted
//! in portions, so that no transaction holds the database for long, and so are
//! the files of their attachments. The name goes last. A server that stops in
//! between leaves it, and the recovery pass goes on from there
//! ([`crate::deletion_recovery`]).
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
        while repository_purge_ops::delete_portion(db, repo_id, PORTION).await? {}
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

/// [`purge`] what is there to purge, right after an account is gone. What fails
/// is left to recovery: the account is deleted all the same.
pub(crate) async fn purge_pending(
    db: &DatabaseConnection,
    repo_root: &Path,
    storage: &dyn BlobStorage,
) {
    let purged = async {
        for repo_id in repository_purge_ops::pending(db).await? {
            purge(db, repo_root, storage, repo_id)
                .await
                .with_context(|| format!("repository {repo_id}"))?;
        }
        anyhow::Ok(())
    };
    if let Err(error) = purged.await {
        tracing::warn!(
            error = %format!("{error:#}"),
            "could not delete all that the repositories of a deleted account left; recovery goes on \
             with it"
        );
    }
}
