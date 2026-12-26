//! Package file rows point at the namespace of the repository that owns them.
//!
//! A move of a repository carries its package files to the prefix of the new
//! address and rewrites the keys their rows recorded. The rows used to get the
//! names as they are, while a key percent-encodes a leading dot: after
//! `.dotfiles` became `dotfiles` they still named the prefix that had been left,
//! and after `gamma` became `.github` they named one that is no key at all.
//! Every package answered an error with its bytes in place (F66).
//!
//! Files published while the server took the names from the request may lie
//! under another spelling of them: where the database ignores case,
//! `alice/myrepo` finds `Alice/MyRepo`. A move of the repository leaves those
//! behind, and its deletion keeps them for good (card_41c9b9bc7f38).
//!
//! [`repoint_moved_files`] finds both at startup. The rest of the key —
//! type, package, version, object id, file name — is what it always was, so the
//! right key is known exactly. Bytes that are still where the row says are
//! moved to it, unless another row names them too, and a row is rewritten only
//! when its bytes are there. The OCI registry has the same pass of its own
//! ([`super::oci::namespace::fold_variant_namespaces`]).

use std::path::Path;

use anyhow::Context as _;
use sea_orm::DatabaseConnection;

use crate::blob_storage::{BlobKey, BlobStorage};
use crate::operation_lock::{self, Subject};
use crate::package_registry::storage::object_root;
use rg_db::entities::repository::Entity as Repository;

/// What one [`repoint_moved_files`] pass did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RepointReport {
    /// File rows pointed at the key their bytes are under.
    pub rows: usize,
    /// Repositories whose files could not be settled; the next start tries them
    /// again.
    pub failed: usize,
}

/// The key a file recorded as `recorded` has in the namespace `canonical`
/// (`packages/<owner>/<repo>`), or nothing when the row is not one a move left
/// behind: it is in that namespace already, or holds the absolute path of an
/// installation older than blob storage.
fn key_in_namespace(recorded: &str, canonical: &BlobKey) -> Option<String> {
    let mut segments = recorded.splitn(4, '/');
    let (kind, owner, repo, rest) = (
        segments.next()?,
        segments.next()?,
        segments.next()?,
        segments.next()?,
    );
    if kind != "packages" || format!("{kind}/{owner}/{repo}") == canonical.as_str() {
        return None;
    }
    Some(format!("{canonical}/{rest}"))
}

/// A package file row that names another namespace than its repository's.
struct MisplacedFile {
    id: i64,
    recorded: String,
    key: String,
}

async fn misplaced_files(
    db: &DatabaseConnection,
    repo_id: i64,
) -> anyhow::Result<Vec<MisplacedFile>> {
    let (owner, name) = crate::repo::service::repository_identity(db, repo_id).await?;
    let canonical = BlobKey::from_segments(["packages", owner.as_str(), name.as_str()])?;
    let files =
        rg_db::ops::package_file_ops::list_storage_paths_with_ids_by_repo(db, repo_id).await?;
    Ok(files
        .into_iter()
        .filter_map(|(id, recorded)| {
            let key = key_in_namespace(&recorded, &canonical)?;
            Some(MisplacedFile { id, recorded, key })
        })
        .collect())
}

/// Bring every package file and its row to the namespace of the repository that
/// owns them. Run at startup, before the registry serves a request.
///
/// Another server may be moving a repository meanwhile, so the rows are written
/// under the repository's [`operation_lock`], for the address it has by then.
/// Taking it for each repository at every start would be a file for each, so one
/// look without it comes first.
///
/// Never fails the start: what it cannot settle is logged, counted and left as
/// it is.
pub async fn repoint_moved_files(
    db: &DatabaseConnection,
    storage: &dyn BlobStorage,
    repo_root: &Path,
) -> RepointReport {
    let mut report = RepointReport::default();
    let repositories = match rg_db::ops::package_registry_ops::list_repo_ids(db).await {
        Ok(repositories) => repositories,
        Err(error) => {
            tracing::warn!(error = %error, "could not list package registries to check where their files are");
            report.failed += 1;
            return report;
        }
    };

    for repo_id in repositories {
        let repointed = async {
            if misplaced_files(db, repo_id).await?.is_empty() {
                return anyhow::Ok(0);
            }
            let lock = operation_lock::attempt(repo_root, Subject::Repository(repo_id))
                .await?
                .context("another server is moving or deleting the repository")?;
            lock.scope(async {
                // The process that held the lock before may have died with the
                // commit of a rename under way: wait for the address it leaves.
                rg_db::read_decided::<Repository>(db, repo_id).await?;
                repoint_repository(db, storage, repo_id).await
            })
            .await
        }
        .await;
        match repointed {
            Ok(rows) => report.rows += rows,
            Err(error) => {
                tracing::warn!(
                    repo_id,
                    error = %format!("{error:#}"),
                    "could not check where the package files of a repository are; the next start \
                     tries again"
                );
                report.failed += 1;
            }
        }
    }
    report
}

/// The rows of one repository, whose lock the caller holds.
async fn repoint_repository(
    db: &DatabaseConnection,
    storage: &dyn BlobStorage,
    repo_id: i64,
) -> anyhow::Result<usize> {
    let mut rows = 0;
    for file in misplaced_files(db, repo_id).await? {
        let key = BlobKey::new(file.key.clone())?;
        // A stop between the two leaves bytes the next start finds there.
        if (storage.exists(&key).await? || bring_home(db, storage, &file, &key).await?)
            && rg_db::ops::package_file_ops::replace_storage_path(
                db,
                file.id,
                &file.recorded,
                key.as_str(),
            )
            .await?
        {
            rows += 1;
        }
    }
    Ok(rows)
}

/// Move the bytes `file` still names to `key`. Answers whether there were any,
/// and they are its alone.
async fn bring_home(
    db: &DatabaseConnection,
    storage: &dyn BlobStorage,
    file: &MisplacedFile,
    key: &BlobKey,
) -> anyhow::Result<bool> {
    // One that is no key, such as `packages/alice/.github`, holds nothing.
    let Ok(recorded) = BlobKey::new(file.recorded.clone()) else {
        return Ok(false);
    };
    if rg_db::ops::package_file_ops::ids_at_storage_path(db, &file.recorded).await? != [file.id] {
        return Ok(false);
    }
    Ok(storage
        .move_prefix(&object_root(&recorded), &object_root(key))
        .await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_key_of_another_namespace_is_rewritten() {
        let canonical = BlobKey::from_segments(["packages", "alice", ".github"]).unwrap();
        let rest = "generic/widget/1.0.0/objects/0123/widget.bin";
        for recorded in ["packages/alice/.github", "packages/bob/gamma"] {
            assert_eq!(
                key_in_namespace(&format!("{recorded}/{rest}"), &canonical),
                Some(format!("packages/alice/%2Egithub/{rest}")),
                "{recorded}"
            );
        }
        for kept in [
            format!("packages/alice/%2Egithub/{rest}"),
            format!("/srv/data/packages/alice/.github/{rest}"),
            "packages/alice/.github".to_string(),
        ] {
            assert_eq!(key_in_namespace(&kept, &canonical), None, "{kept}");
        }
    }
}
