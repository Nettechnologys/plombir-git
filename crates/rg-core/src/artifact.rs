//! CI artifact publication across blob storage and its metadata row.
//!
//! Both the runner-facing HTTP route and the embedded runner publish through
//! this module. The recovery intent must exist before the final blob does:
//! graceful compensation cannot run after `SIGKILL`, and the artifact row is
//! otherwise the only durable handle by which retention can find the bytes.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::blob_storage::{BlobKey, BlobStorage};

/// Publish a staged artifact file and create the row that owns its blob.
///
/// The generated blob key is request-private, so recovery can safely use an
/// exact row lookup as the ownership proof. A failed cleanup deliberately
/// keeps the journal entry: recovery can try it again instead of
/// losing the only name of the orphan. Ownership of `source` transfers once
/// its final blob write succeeds; before that point the caller keeps the staged
/// file and can retry or let its own spool sweep reclaim it.
///
/// `repo_id` is the repository the job's pipeline belongs to, and `limits` its
/// budget: checked before the blob is written, so a refused artifact leaves
/// nothing behind but the caller's staged file. Both publishers — the runner
/// route and the embedded runner — come through here, so neither can store an
/// artifact the other would have refused.
#[allow(clippy::too_many_arguments)]
pub async fn publish_from_file(
    db: &rg_db::DatabaseConnection,
    storage: &dyn BlobStorage,
    repo_id: i64,
    job_id: i64,
    name: &str,
    source: &Path,
    size: i64,
    sha256: Option<String>,
    expires_at: Option<DateTime<Utc>>,
    limits: &crate::storage_quota::StorageLimits,
) -> Result<rg_db::entities::artifact::Model> {
    crate::storage_quota::check_room(db, repo_id, u64::try_from(size).unwrap_or(0), limits)
        .await
        .map_err(crate::storage_quota::QuotaError::into_service_error)?;
    let job_segment = job_id.to_string();
    let object = format!("{}-{name}", Uuid::new_v4());
    let key = BlobKey::from_segments(["artifacts", "jobs", &job_segment, &object])?;
    let publication_id = Uuid::new_v4().simple().to_string();

    crate::storage_work::recorded(async {
        crate::deletion_recovery::open_artifact_creation(storage, &publication_id, &key).await?;
        if let Err(error) = storage.put_file(&key, source).await {
            cleanup_uncommitted_artifact(storage, &key, &publication_id, "blob write").await;
            return Err(error).context("failed to store CI artifact blob");
        }
        crate::platform::fs::discard_file_async("staged CI artifact archive", source).await;

        match rg_db::ops::artifact_ops::create_artifact(
            db,
            job_id,
            name,
            key.as_str(),
            size,
            sha256,
            expires_at,
        )
        .await
        {
            Ok(artifact) => {
                if let Err(error) =
                    crate::deletion_recovery::mark_committed(storage, &publication_id).await
                {
                    tracing::warn!(
                        artifact_id = artifact.id,
                        job_id,
                        blob_key = %key,
                        error = %format!("{error:#}"),
                        "CI artifact publication committed, but its recovery entry could not be \
                         marked committed"
                    );
                }
                crate::deletion_recovery::close(storage, &publication_id).await;
                Ok(artifact)
            }
            Err(error) => {
                if !crate::deletion_recovery::left_for_recovery(
                    &error,
                    "CI artifact",
                    &publication_id,
                ) {
                    cleanup_uncommitted_artifact(storage, &key, &publication_id, "metadata insert")
                        .await;
                }
                Err(error).context("failed to persist CI artifact metadata")
            }
        }
    })
    .await
}

/// Where the archives of a job wait to be published.
pub fn staging_directory(repo_root: &Path, job_id: i64) -> PathBuf {
    staging_root(repo_root).join(job_id.to_string())
}

fn staging_root(repo_root: &Path) -> PathBuf {
    repo_root.join("_artifacts").join("jobs")
}

/// Delete the archives that nobody has written to for `older_than` and no row
/// names: whoever staged them was killed before they were published. Returns how
/// many could not be settled and stay for the next start.
pub(crate) async fn discard_unpublished_archives(
    db: &rg_db::DatabaseConnection,
    repo_root: &Path,
    older_than: Duration,
) -> usize {
    let root = staging_root(repo_root);
    let found = tokio::task::spawn_blocking(move || stale_archives(&root, older_than)).await;
    let mut failed = 0;
    for (job_id, archives) in found.unwrap_or_default() {
        let named = match rg_db::ops::artifact_ops::list_file_paths(db, job_id).await {
            Ok(named) => named,
            Err(error) => {
                tracing::warn!(
                    job_id,
                    error = %format!("{error:#}"),
                    "could not find out whether the archives a CI job staged were published; they \
                     stay there for the next start"
                );
                failed += archives.len();
                continue;
            }
        };
        for archive in archives {
            // By the name alone: the root may have moved since the row was written.
            if named
                .iter()
                .any(|named| Path::new(named).file_name() == archive.file_name())
            {
                continue;
            }
            match tokio::fs::remove_file(&archive).await {
                Ok(()) => tracing::info!(
                    job_id,
                    path = %archive.display(),
                    "removed the archive of an artifact that was never published"
                ),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    tracing::warn!(
                        job_id,
                        path = %archive.display(),
                        %error,
                        "could not remove the archive of an artifact that was never published"
                    );
                    failed += 1;
                }
            }
        }
        // It holds nothing but staged archives. One with something left in it stays.
        let directory = staging_directory(repo_root, job_id);
        if let Err(error) = tokio::fs::remove_dir(&directory).await {
            use std::io::ErrorKind::{DirectoryNotEmpty, NotFound};
            if !matches!(error.kind(), DirectoryNotEmpty | NotFound) {
                tracing::warn!(
                    job_id,
                    path = %directory.display(),
                    %error,
                    "could not remove the empty directory of a CI job's staged archives"
                );
            }
        }
    }
    failed
}

/// The archives under `root` untouched for `older_than`, by job.
fn stale_archives(root: &Path, older_than: Duration) -> Vec<(i64, Vec<PathBuf>)> {
    let entries_of = |directory: &Path| match std::fs::read_dir(directory) {
        Ok(entries) => entries.flatten().collect(),
        Err(error) => {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(
                    path = %directory.display(),
                    %error,
                    "could not look for archives of CI artifacts that were never published"
                );
            }
            Vec::new()
        }
    };
    let is_stale = |entry: &std::fs::DirEntry| {
        // Of the entry itself, not of what a link leads to.
        let metadata = entry.metadata().ok()?;
        let age = metadata.modified().ok()?.elapsed().ok()?;
        Some(metadata.is_file() && age >= older_than)
    };
    let mut found = Vec::new();
    for job in entries_of(root) {
        let Some(job_id) = job.file_name().to_str().and_then(|id| id.parse().ok()) else {
            continue;
        };
        if !job.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let mut archives = entries_of(&job.path());
        archives.retain(|entry| {
            let name = entry.file_name();
            name.to_str()
                .is_some_and(crate::staging::is_artifact_archive_spool)
                && is_stale(entry) == Some(true)
        });
        if !archives.is_empty() {
            found.push((job_id, archives.iter().map(|entry| entry.path()).collect()));
        }
    }
    found
}

/// Finish the graceful failure path without weakening the crash path.
async fn cleanup_uncommitted_artifact(
    storage: &dyn BlobStorage,
    key: &BlobKey,
    publication_id: &str,
    failed_step: &'static str,
) {
    match storage.delete(key).await {
        Ok(_) => crate::deletion_recovery::close(storage, publication_id).await,
        Err(cleanup_error) => tracing::warn!(
            blob_key = %key,
            failed_step,
            error = %cleanup_error,
            "CI artifact publication failed and cleanup could not prove the blob absent; the \
             recovery entry remains"
        ),
    }
}
