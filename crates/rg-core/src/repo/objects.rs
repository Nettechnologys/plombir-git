//! The objects of a repository, git's, those of Git LFS and the layers of its
//! images, and who may count on their staying.
//!
//! Git writes no object twice. A commit, a push or a merge may find a tree or a
//! file that has been in the repository for months without a ref, and build on
//! it. Deleted between that look and the write of the ref, it leaves a branch
//! with a hole in it.
//!
//! - **Whoever puts a ref on objects that may have been there already** shares
//!   [`Subject::Objects`] from the first look until the ref is written:
//!   [`while_kept`], or [`keep`] where the lock has to be handed on. For a push,
//!   to a branch or a tag, over any door, that is [`ObjectsOf`] in its policy. A
//!   fork shares that of its source. `server-side-ref-policy-contract-check`
//!   goes over everything that moves a ref and asks who holds the lock.
//! - **Whoever stores an LFS object or a layer** shares it as well, until the row
//!   says that it is there ([`crate::repo::service::keep_objects_for_upload`]):
//!   the bytes may be found in place, about to go as unused.
//! - **Whoever deletes objects**, as the clean-ups of LFS objects
//!   ([`crate::lfs::gc`]) and of layers do, has to hold it alone, only if nobody is
//!   in the way at that moment (`operation_lock::take_if_free`), and never waits
//!   for it: that is what makes it safe to share inside every other lock. Of git's
//!   objects nobody deletes any so far, only what never became one
//!   ([`discard_unfinished_objects`]). Every git of ours has
//!   `gc.pruneExpire=never`, and a repack only moves objects from one pack to
//!   another, which git finds again by itself.
//! - **Whoever only reads** takes no lock. A deletion has to leave alone what a
//!   read may have begun with.
//!
//! A repository being created or imported into has no need of the lock: it has no
//! row yet, or the import has [`Subject::Repository`] to itself.

use std::future::Future;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use rg_git::maintenance::{self, unfinished_objects};
use rg_git::protocol::receive_pack::{KeepObjects, KeptObjects};
use rg_git::protocol::ClientRefusal;
use rg_process::work_lock::WorkLock;
use sea_orm::DatabaseConnection;

use crate::operation_lock::{self, OperationLock, Subject};

/// How long somebody who writes waits for a deletion to end.
const PATIENCE: Duration = Duration::from_secs(30);

/// Keep every object of the repository until what comes back is dropped. Waits
/// for a deletion under way, and answers [`crate::error::TryAgain`] if it takes
/// longer than somebody can be made to wait.
///
/// The thread that writes has to hold it, and the git it starts: whatever runs in
/// the scope of the lock, if it blocks then through
/// [`crate::blocking::change_repository`].
pub(crate) async fn keep(repo_root: &Path, repo_id: i64) -> Result<OperationLock> {
    operation_lock::wait_to_share(repo_root, Subject::Objects(repo_id), PATIENCE).await
}

/// Run `operation`, which puts refs on objects of the repository, while none of
/// them is deleted.
pub(crate) async fn while_kept<T>(
    repo_root: &Path,
    repo_id: i64,
    operation: impl Future<Output = Result<T>>,
) -> Result<T> {
    keep(repo_root, repo_id).await?.scope(operation).await
}

/// The repository root over `<root>/<namespace>/<name>.git`.
pub(crate) fn root_of(repo_path: &Path) -> Result<&Path> {
    repo_path
        .parent()
        .and_then(Path::parent)
        .context("the repository is under no repository root")
}

/// [`keep`] for a push into the repository with this id.
#[derive(Debug)]
pub(crate) struct ObjectsOf(pub(crate) i64);

impl KeepObjects for ObjectsOf {
    fn keep_objects<'a>(&'a self, repo_path: &'a Path) -> KeptObjects<'a> {
        Box::pin(async move {
            // The server moves a ref of its own under a lock it has already.
            let lock = match operation_lock::held_on(Subject::Objects(self.0)) {
                Some(lock) => lock,
                None => keep(root_of(repo_path)?, self.0)
                    .await
                    .map_err(for_its_sender)?,
            };
            Ok(WorkLock::new(lock.file(), lock))
        })
    }
}

/// How long nobody has written to an unfinished object before it is taken for
/// left behind. Longer than any git of ours may run: an import has a repository
/// to itself and does not share the lock.
const UNFINISHED_FOR: Duration = Duration::from_secs(24 * 60 * 60);

/// Remove from every repository what a git that was killed had begun to write
/// among its objects, a day after. Once a day, before the repack, which takes in
/// the packs of a killed one that still count.
///
/// A repository in which something is under way, or that is being moved, is left
/// for the next day, and so is one without a row, which somebody may be creating.
pub async fn discard_unfinished_objects(db: &DatabaseConnection, repo_root: &Path) {
    let root = repo_root.to_path_buf();
    let found = tokio::task::spawn_blocking(move || {
        let mut found = rg_git::maintenance::repositories_under(&root)?;
        // Only these need a lock and a look at the database.
        found.retain(|repository| !unfinished_objects(repository, UNFINISHED_FOR).is_empty());
        anyhow::Ok(found)
    });
    let found = match found.await.map_err(anyhow::Error::from) {
        Ok(Ok(found)) => found,
        Ok(Err(error)) | Err(error) => {
            tracing::warn!(
                error = %format!("{error:#}"),
                "could not look for what a killed git left in the repositories"
            );
            return;
        }
    };
    for path in found {
        match discard_unfinished_in(db, repo_root, &path).await {
            Ok(0) => {}
            Ok(removed) => tracing::info!(
                repo = %path.display(),
                removed,
                "removed what a git that was killed had begun to write"
            ),
            Err(error) => tracing::warn!(
                repo = %path.display(),
                error = %format!("{error:#}"),
                "could not remove what a git that was killed had begun to write; the next daily \
                 pass tries again"
            ),
        }
    }
}

async fn discard_unfinished_in(
    db: &DatabaseConnection,
    repo_root: &Path,
    path: &Path,
) -> Result<usize> {
    let owner = path.parent().and_then(Path::file_name);
    let name = path.file_stem();
    let (Some(owner), Some(name)) = (
        owner.and_then(|owner| owner.to_str()),
        name.and_then(|name| name.to_str()),
    ) else {
        return Ok(0);
    };
    let Some(repository) = crate::repo::service::find_repo_by_owner_name(db, owner, name).await?
    else {
        return Ok(0);
    };
    discard_unfinished_of(db, repo_root, repository.id, path).await
}

/// Clear `path` if it is where the repository `repo_id` is, and nobody is at work
/// in it or moves it meanwhile.
async fn discard_unfinished_of(
    db: &DatabaseConnection,
    repo_root: &Path,
    repo_id: i64,
    path: &Path,
) -> Result<usize> {
    let kept = crate::repo::service::keep_storage_in_place(db, repo_root, repo_id).await;
    let place = match kept {
        Ok(place) => place,
        Err(error) if operation_lock::is_busy(&error) => return Ok(0),
        Err(error) => return Err(error),
    };
    // Since its name was looked up it may have been moved, and the name be that of
    // another repository.
    let served = repo_root
        .join(&place.owner)
        .join(format!("{}.git", place.name));
    if served != path {
        return Ok(0);
    }
    let objects = operation_lock::attempt(repo_root, Subject::Objects(repo_id)).await?;
    let Some(objects) = objects else {
        return Ok(0);
    };
    let path = path.to_path_buf();
    let work = objects.scope(crate::blocking::change_repository(
        "removing unfinished objects",
        move || {
            Ok(maintenance::discard_unfinished_objects(
                &path,
                UNFINISHED_FOR,
            ))
        },
    ));
    place.lock.scope(work).await
}

/// Somebody who pushes hears why they have to wait. The API goes by the error.
fn for_its_sender(error: anyhow::Error) -> anyhow::Error {
    match crate::error::client_facing_message(&error) {
        Some(message) if operation_lock::is_busy(&error) => {
            error.context(ClientRefusal::new(message))
        }
        _ => error,
    }
}

#[cfg(test)]
#[path = "objects_tests.rs"]
mod tests;
