//! Imports whose worker is gone.
//!
//! An import runs in the memory of one server, or of the `import` command, and
//! nothing continues it once that process has ended. Its row then says for good
//! that it is in progress, which the import page shows and which keeps its
//! repository from being deleted. So somebody has to declare it over, and never
//! one that is still being worked on: the time since its last progress does not
//! tell the two apart, because a clone says nothing for as long as it takes, and
//! neither does the start of a server, which may be the second one on this
//! database.
//!
//! The file lock of the import does ([`crate::operation_lock`]). Its worker holds
//! it from its first step to its last, and it is free once that worker, or the
//! process it was in, is gone.

use std::path::Path;

use anyhow::Result;
use rg_db::ops::import_task_ops;
use sea_orm::DatabaseConnection;

use super::patience::before_the_wait;
use crate::operation_lock::{self, OperationLock, Subject};

/// How long an import has to be silent before anybody asks after it. It covers
/// the moment between its row and its lock.
const GRACE_SECONDS: i64 = 30;

/// What an abandoned import ends with.
const INTERRUPTED: &str =
    "the server or command that ran this import stopped before it was done; start it again to go \
     on where it stopped";

/// The lock the worker of import `task_id` holds for as long as it works.
pub(super) async fn take_to_work(repo_root: &Path, task_id: i64) -> Result<OperationLock> {
    operation_lock::take(repo_root, Subject::Import(task_id)).await
}

/// Declare the imports over that nobody is working on.
///
/// Where the file system has no locks only one server may run, and this process
/// knows its own workers: an import that is not theirs is nobody's.
pub async fn fail_abandoned(db: &DatabaseConnection, repo_root: &Path) -> Result<()> {
    for task in import_task_ops::find_stuck(db, GRACE_SECONDS).await? {
        let lock = match operation_lock::take(repo_root, Subject::Import(task.id)).await {
            Ok(lock) => lock,
            Err(error) if operation_lock::is_busy(&error) => continue,
            Err(error) => {
                tracing::error!(
                    import_task_id = task.id,
                    error = %format!("{error:#}"),
                    "could not find out whether somebody is still working on an import; it stays \
                     as it is"
                );
                continue;
            }
        };
        // One that waited for its source does not wait any more.
        let stage = task.stage.as_deref().and_then(before_the_wait);
        // It may have ended between the listing and the lock.
        match import_task_ops::fail_stuck(db, task.id, GRACE_SECONDS, INTERRUPTED, stage).await {
            Ok(true) => tracing::warn!(
                import_task_id = task.id,
                status = %task.status,
                "an import was declared failed: nobody is working on it any more"
            ),
            Ok(false) => {}
            Err(error) => tracing::error!(
                import_task_id = task.id,
                error = %format!("{error:#}"),
                "could not declare an abandoned import failed"
            ),
        }
        drop(lock);
    }
    Ok(())
}

/// What an import ends with that somebody else stopped.
const STOPPED: &str =
    "an administrator of the target repository or of this server stopped this import; what was \
     imported before that stays";

/// Declare the import `task_id` over, whose worker somebody other than its
/// importer has cancelled. `false` if it had ended by itself. Its row stays, for
/// the importer to see what became of it.
pub async fn declare_stopped(db: &DatabaseConnection, task_id: i64) -> Result<bool> {
    let Some(task) = import_task_ops::find_by_id(db, task_id).await? else {
        return Ok(false);
    };
    let stage = task.stage.as_deref().and_then(before_the_wait);
    import_task_ops::mark_stopped(db, task_id, STOPPED, stage).await
}
