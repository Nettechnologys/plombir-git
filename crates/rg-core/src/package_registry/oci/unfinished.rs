//! Taking away image uploads that nobody is going to finish, before their time is up.

use std::path::Path;
use std::time::Duration;

use anyhow::Context as _;
use rg_db::entities::{oci_upload, repository};
use rg_db::DatabaseConnection;

use super::OciStorage;
use crate::operation_lock::{share_if_free, Subject};

/// Take `upload` away with what has arrived of it, if nothing has for `idle_for`, and
/// answer whether that was done. One that a request is at stays, and so does one in a
/// repository that is being moved or deleted.
pub async fn discard_if_idle(
    db: &DatabaseConnection,
    repo_root: &Path,
    storage: &OciStorage,
    upload: &oci_upload::Model,
    idle_for: Duration,
) -> anyhow::Result<bool> {
    let image = rg_db::ops::oci_ops::find_repo_row_by_id(db, upload.oci_repository_id).await?;
    let Some(image) = image else {
        return Ok(false);
    };
    let Some(lock) = share_if_free(repo_root, Subject::Repository(image.repo_id)).await? else {
        return Ok(false);
    };
    // The process that held the lock before may have died with the commit of a rename
    // under way: wait for the address it leaves.
    let repository = rg_db::read_decided::<repository::Entity>(db, image.repo_id).await?;
    if repository.is_none_or(|repository| repository.deleted_at.is_some()) {
        return Ok(false);
    }
    let image = rg_db::ops::oci_ops::find_repo_row_by_id(db, image.id).await?;
    let Some(image) = image else {
        return Ok(false);
    };
    let (owner, repo) = image
        .namespace
        .split_once('/')
        .with_context(|| format!("the image repository {} is not owner/repo", image.namespace))?;

    // Whoever writes to the file has it locked, from before looking at the session until
    // after recording what came. So nothing arrives between the look at it here and its
    // end, and who waits for it finds the session gone.
    let path = storage.upload_file(owner, repo, &upload.uuid);
    let looked = tokio::task::spawn_blocking(move || lock_if_idle(&path, idle_for));
    let _file = match looked.await?? {
        Found::Idle(file) => Some(file),
        // It was taken for a finished layer, or the last attempt here got this far.
        Found::Missing => None,
        Found::InUse => return Ok(false),
    };
    // The file first: a session that stays is tried again, a file without one is not.
    lock.scope(storage.delete_upload(owner, repo, &upload.uuid))
        .await?;
    rg_db::ops::oci_ops::delete_upload(db, upload.oci_repository_id, &upload.uuid).await?;
    Ok(true)
}

enum Found {
    Idle(std::fs::File),
    InUse,
    Missing,
}

fn lock_if_idle(path: &Path, idle_for: Duration) -> anyhow::Result<Found> {
    let failed = || format!("look whether the upload {} is in use", path.display());
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
    {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Found::Missing),
        file => file.with_context(failed)?,
    };
    match file.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Ok(Found::InUse),
        Err(std::fs::TryLockError::Error(error)) => return Err(error).with_context(failed),
    }
    let changed = file.metadata().and_then(|file| file.modified());
    // A time in the future is no silence.
    let silent = changed.with_context(failed)?.elapsed().unwrap_or_default();
    Ok(if silent >= idle_for {
        Found::Idle(file)
    } else {
        Found::InUse
    })
}

/// Take the uploads of an account that is being deleted away. What cannot go now, or is
/// still being written to, goes when its time is up.
pub(crate) async fn discard_of_account(
    db: &DatabaseConnection,
    repo_root: &Path,
    storage: &OciStorage,
    account: i64,
) {
    let uploads = match rg_db::ops::oci_ops::list_account_uploads(db, account).await {
        Ok(uploads) => uploads,
        Err(error) => {
            tracing::warn!(account, %error, "the image uploads of a deleted account stay for now");
            return;
        }
    };
    for upload in uploads {
        let done = discard_if_idle(db, repo_root, storage, &upload, Duration::ZERO).await;
        if let Err(error) = done {
            tracing::warn!(
                account,
                upload = %upload.uuid,
                error = %format!("{error:#}"),
                "an image upload of a deleted account stays for now"
            );
        }
    }
}
