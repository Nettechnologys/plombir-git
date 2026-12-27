//! The git objects of a repository, and who may count on their staying.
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
//! - **Whoever deletes objects** has to hold it alone, only if nobody is in the
//!   way at that moment (`operation_lock::attempt`), and never waits for it: that
//!   is what makes it safe to share inside every other lock. Nobody deletes any
//!   so far. Every git of ours has `gc.pruneExpire=never`, and a repack only
//!   moves objects from one pack to another, which git finds again by itself.
//! - **Whoever only reads** takes no lock. A deletion has to leave alone what a
//!   read may have begun with.
//!
//! A repository being created or imported into has no need of the lock: it has no
//! row yet, or the import has [`Subject::Repository`] to itself.

use std::future::Future;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use rg_git::protocol::receive_pack::{KeepObjects, KeptObjects};
use rg_git::protocol::ClientRefusal;
use rg_process::work_lock::WorkLock;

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

/// [`keep`] for a push into the repository with this id.
#[derive(Debug)]
pub(crate) struct ObjectsOf(pub(crate) i64);

impl KeepObjects for ObjectsOf {
    fn keep_objects<'a>(&'a self, repo_path: &'a Path) -> KeptObjects<'a> {
        Box::pin(async move {
            // `<root>/<namespace>/<name>.git`.
            let repo_root = repo_path
                .parent()
                .and_then(Path::parent)
                .context("the repository is under no repository root")?;
            let lock = keep(repo_root, self.0).await.map_err(for_its_sender)?;
            Ok(WorkLock::new(lock.file(), lock))
        })
    }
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
