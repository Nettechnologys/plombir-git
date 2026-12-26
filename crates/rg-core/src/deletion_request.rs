//! Who asked for the account or organization that is being deleted.
//!
//! Such a deletion goes on after its request is gone, and after its server is:
//! the claim in the row says that it has to be finished
//! ([`crate::deletion_recovery`]). It does not say who wanted it, and that is
//! what the audit log is for (card_e5e18fb75e4b). So the line that the deletion
//! will write when the row goes is kept here from before the claim until the
//! deletion is over either way.
//!
//! One small file for each, beside the journal, written and read under the lock
//! of the account or organization. A process that dies right before the claim, or
//! right after the end, leaves a file that no claim belongs to; the next pass
//! removes it, as it does the one of a refused deletion. It holds the address and
//! the browser of whoever asked, which are not to stay for longer than needed.
//!
//! The deletion of a repository needs none of this. It ends with one
//! transaction, which writes the line too, and one that did not come so far is
//! taken back.

use std::path::Path;

use anyhow::{bail, Context, Result};

use crate::audit::AuditEvent;
use crate::blob_storage::{BlobKey, BlobStorage, BlobStorageError};
use crate::deletion_recovery::{journal_at, DELETED};
use crate::operation_lock::Subject;

/// Where the requests are, below [`DELETED`].
pub(crate) const REQUESTS: &str = "requests";

const ACCOUNT: &str = "account-";
const ORGANIZATION: &str = "organization-";

fn key(subject: Subject) -> Result<BlobKey> {
    let name = match subject {
        Subject::Account(id) => format!("{ACCOUNT}{id}"),
        Subject::Organization(id) => format!("{ORGANIZATION}{id}"),
        other => bail!("{other:?} is not deleted under a claim"),
    };
    Ok(BlobKey::from_segments([DELETED, REQUESTS, name.as_str()])?)
}

/// Keep `event` until the deletion of `subject` is over.
pub(crate) async fn keep(repo_root: &Path, subject: Subject, event: &AuditEvent) -> Result<()> {
    let bytes = serde_json::to_vec(event).context("spell out who asked for a deletion")?;
    journal_at(repo_root)
        .put(&key(subject)?, &bytes)
        .await
        .context("could not write down who asked for the deletion; nothing was deleted")?;
    Ok(())
}

/// What the deletion of `subject` that a dead process began is to write.
///
/// `nameless` is for one that was begun by a version that kept no requests, and
/// for a file that says nothing. An error means that there may be a request and
/// it cannot be read now.
pub(crate) async fn read_after_restart(
    repo_root: &Path,
    subject: Subject,
    nameless: AuditEvent,
) -> Result<AuditEvent> {
    let event = match journal_at(repo_root).get(&key(subject)?).await {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|error| {
            tracing::warn!(
                ?subject,
                %error,
                "the file that says who asked for an interrupted deletion is not readable as one; \
                 the audit log will name nobody"
            );
            nameless
        }),
        Err(BlobStorageError::NotFound(_)) => nameless,
        Err(error) => {
            return Err(error).context("read who asked for an interrupted deletion");
        }
    };
    Ok(event.finished_after_restart())
}

/// The deletion of `subject` is over. A file that cannot be removed is left to
/// the next pass.
pub(crate) async fn forget(repo_root: &Path, subject: Subject) {
    let removed = async {
        journal_at(repo_root).delete(&key(subject)?).await?;
        anyhow::Ok(())
    }
    .await;
    if let Err(error) = removed {
        tracing::warn!(
            ?subject,
            error = %format!("{error:#}"),
            "could not remove the file that says who asked for a deletion that is over"
        );
    }
}

/// Every account and organization a request is kept for.
pub(crate) async fn kept(repo_root: &Path) -> Result<Vec<Subject>> {
    let prefix = BlobKey::from_segments([DELETED, REQUESTS])?;
    let files = journal_at(repo_root)
        .list(Some(&prefix))
        .await
        .context("list who asked for deletions")?;
    Ok(files
        .iter()
        .filter_map(|file| {
            let name = file.key.as_str().rsplit('/').next()?;
            if let Some(id) = name.strip_prefix(ACCOUNT) {
                return Some(Subject::Account(id.parse().ok()?));
            }
            let id = name.strip_prefix(ORGANIZATION)?;
            Some(Subject::Organization(id.parse().ok()?))
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::AuditActor;

    fn event(action: &str) -> AuditEvent {
        AuditEvent::new(
            &AuditActor::none(),
            action,
            Some("user"),
            Some(7),
            Some("alice"),
            None,
            Some(serde_json::json!({ "deleted_user_id": 7 })),
        )
    }

    #[tokio::test]
    async fn a_request_is_kept_until_it_is_forgotten() {
        let root = tempfile::tempdir().unwrap();
        let (account, organization) = (Subject::Account(7), Subject::Organization(7));
        assert!(kept(root.path()).await.unwrap().is_empty());
        keep(root.path(), account, &event("admin.delete_user"))
            .await
            .unwrap();
        keep(root.path(), organization, &event("org.delete"))
            .await
            .unwrap();

        let mut subjects = kept(root.path()).await.unwrap();
        subjects.sort_by_key(|subject| format!("{subject:?}"));
        assert_eq!(subjects, [account, organization]);
        assert_eq!(
            read_after_restart(root.path(), account, event("nobody"))
                .await
                .unwrap(),
            event("admin.delete_user").finished_after_restart()
        );

        forget(root.path(), account).await;
        assert_eq!(kept(root.path()).await.unwrap(), [organization]);
        assert_eq!(
            read_after_restart(root.path(), account, event("nobody"))
                .await
                .unwrap(),
            event("nobody").finished_after_restart(),
            "a deletion without a request has to be finished as well"
        );
    }

    /// `list-tombstones` is a list of files a person deletes by hand.
    #[tokio::test]
    async fn a_request_is_not_listed_as_a_tombstone() {
        let root = tempfile::tempdir().unwrap();
        keep(root.path(), Subject::Account(7), &event("org.delete"))
            .await
            .unwrap();

        let found = crate::deletion_inventory::inventory(root.path())
            .await
            .unwrap();

        assert_eq!(found, crate::deletion_inventory::Inventory::default());
    }
}
