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
use rg_db::ops::artifact_ops::Publication;
use rg_process::artifact_files::MAX_ARTIFACTS_PER_JOB;
use uuid::Uuid;

use crate::blob_storage::{BlobKey, BlobStorage};

/// Returned by [`publish_from_file_for_running_job`] when the job was canceled,
/// settled, or superseded by a newer attempt before the artifact row committed.
/// The newly written blob has already been cleaned up (or left in recovery).
#[derive(Debug)]
pub struct JobNotRunning;

impl std::fmt::Display for JobNotRunning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("job is no longer running (canceled or superseded by a newer attempt)")
    }
}

impl std::error::Error for JobNotRunning {}

/// Returned by [`publish_from_file_for_running_job`] when the job has
/// [`MAX_ARTIFACTS_PER_JOB`] artifacts already. Its blob is dealt with as for
/// [`JobNotRunning`].
#[derive(Debug)]
pub struct TooManyArtifacts;

impl std::fmt::Display for TooManyArtifacts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "job has reached the limit of {MAX_ARTIFACTS_PER_JOB} artifacts"
        )
    }
}

impl std::error::Error for TooManyArtifacts {}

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
    publish_from_file_inner(
        db, storage, repo_id, job_id, None, name, source, size, sha256, expires_at, limits,
    )
    .await
}

/// Same as [`publish_from_file`], but atomically verifies under an exclusive
/// `pipeline_jobs` row lock that `job_id` is still running at `expected_attempt`
/// in the same transaction as the artifact insert. On mismatch, rolls back and
/// removes the just-written blob, returning [`JobNotRunning`]. A job that has all
/// the artifacts it may have gets [`TooManyArtifacts`] the same way.
#[allow(clippy::too_many_arguments)]
pub async fn publish_from_file_for_running_job(
    db: &rg_db::DatabaseConnection,
    storage: &dyn BlobStorage,
    repo_id: i64,
    job_id: i64,
    expected_attempt: i64,
    name: &str,
    source: &Path,
    size: i64,
    sha256: Option<String>,
    expires_at: Option<DateTime<Utc>>,
    limits: &crate::storage_quota::StorageLimits,
) -> Result<rg_db::entities::artifact::Model> {
    publish_from_file_inner(
        db,
        storage,
        repo_id,
        job_id,
        Some(expected_attempt),
        name,
        source,
        size,
        sha256,
        expires_at,
        limits,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn publish_from_file_inner(
    db: &rg_db::DatabaseConnection,
    storage: &dyn BlobStorage,
    repo_id: i64,
    job_id: i64,
    expected_attempt: Option<i64>,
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

        let inserted = if let Some(expected_attempt) = expected_attempt {
            rg_db::ops::artifact_ops::create_artifact_if_job_running(
                db,
                job_id,
                expected_attempt,
                name,
                key.as_str(),
                size,
                sha256,
                expires_at,
                MAX_ARTIFACTS_PER_JOB as u64,
            )
            .await
        } else {
            rg_db::ops::artifact_ops::create_artifact(
                db,
                job_id,
                name,
                key.as_str(),
                size,
                sha256,
                expires_at,
            )
            .await
            .map(Publication::Created)
        };

        match inserted {
            Ok(Publication::Created(artifact)) => {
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
            Ok(Publication::NotRunning) => {
                cleanup_uncommitted_artifact(
                    storage,
                    &key,
                    &publication_id,
                    "job no longer active",
                )
                .await;
                Err(JobNotRunning.into())
            }
            Ok(Publication::TooMany) => {
                cleanup_uncommitted_artifact(storage, &key, &publication_id, "too many artifacts")
                    .await;
                Err(TooManyArtifacts.into())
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

/// Immediately retire blobs and rows of expired artifacts belonging to `job_id`
/// (typically stamped `FarDate::LOST` when an interrupted attempt was handed
/// back to the queue) so `[limits].repo_quota_mb` is freed before the next
/// attempt runs.
///
/// Failures are logged and never propagated so a transient storage error cannot
/// block requeue or the next attempt's startup; any remaining expired rows are
/// still picked up by the periodic retention sweep.
pub async fn purge_expired_job_artifacts(
    db: &rg_db::DatabaseConnection,
    storage: &dyn BlobStorage,
    repo_root: &Path,
    job_id: i64,
) {
    let expired = match rg_db::ops::artifact_ops::list_expired_by_job(db, job_id).await {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(
                job_id,
                error = %format!("{error:#}"),
                "could not list expired artifacts of requeued job; retention sweep will clean them"
            );
            return;
        }
    };
    for artifact in expired {
        if let Err(error) = delete(db, storage, repo_root, &artifact).await {
            tracing::warn!(job_id, artifact_id = artifact.id, error = %format!("{error:#}"),
                "could not retire expired CI artifact; leaving cleanup to recovery and retention");
        }
    }
}

/// Remove a single artifact. Keep the staged bytes recoverable until the row's
/// fate is known. A concurrent deletion can win the race for the same row.
pub async fn delete(
    db: &rg_db::DatabaseConnection,
    storage: &dyn BlobStorage,
    repo_root: &Path,
    artifact: &rg_db::entities::artifact::Model,
) -> Result<bool> {
    use crate::deletion_recovery::{row_deletion, RowDeletion};
    use rg_db::entities::artifact::Entity as ArtifactRow;

    crate::storage_work::recorded(async {
        let staging = ArtifactDeletionStaging::prepare(
            db,
            storage,
            repo_root,
            artifact.id,
            &artifact.file_path,
        )
        .await?;
        let answer = rg_db::ops::artifact_ops::delete_by_id(db, artifact).await;
        match row_deletion::<ArtifactRow>(db, artifact.id, answer).await {
            RowDeletion::Deleted(deleted) => {
                staging.retire(storage).await?;
                Ok(deleted)
            }
            RowDeletion::Refused(error) => {
                staging.restore(storage).await;
                Err(error)
            }
            RowDeletion::Undecided(error) => Err(error),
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
/// many could not be settled and stay for the next time.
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
                     stay there for the next time"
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

/// One actionable line for a filesystem failure on a legacy artifact file.
///
/// Artifacts uploaded before the blob-storage migration keep an absolute path
/// in `artifacts.file_path`, so these branches bypass the storage backend and
/// touch the file directly. The path comes out of the database and is never
/// echoed back, so a bare `io::Error` reaching the download response — or the
/// retention loop's `refused to clean expired artifact` log line — is an errno
/// against a file under `_artifacts/` that only the server can name.
pub fn artifact_path_error(what: &str, path: &Path, error: &std::io::Error) -> String {
    crate::platform::fs::describe_path_error(
        what,
        path,
        error,
        crate::platform::fs::BLOB_STORAGE_HINT,
    )
}

/// True when `path` is a legacy artifact whose file is already gone but whose
/// directory is still inside the artifact root.
///
/// [`is_path_under`] canonicalizes both sides, so it answers `false` for a file
/// that no longer exists — indistinguishable from a genuine traversal attempt.
/// That turned a deleted legacy artifact into "outside artifact storage": a 403
/// on download, and a permanently undeletable row in the retention sweep, which
/// re-reported the same refusal on every pass. Resolving containment against
/// the parent directory keeps the check authoritative — a foreign path is still
/// refused — while letting a vanished file be reported as missing.
pub fn legacy_artifact_is_gone(path: &Path, root: &Path) -> bool {
    path.parent()
        .is_some_and(|parent| is_path_under(parent, root))
        && matches!(path.try_exists(), Ok(false))
}

pub fn is_path_under(path: &Path, root: &Path) -> bool {
    match (path.canonicalize(), root.canonicalize()) {
        (Ok(path), Ok(root)) => path.starts_with(root),
        _ => false,
    }
}

/// A portable artifact object, parked under a private key.
#[derive(Debug)]
struct StagedArtifactBlob {
    live: crate::blob_storage::BlobKey,
    staged: crate::blob_storage::BlobKey,
}

/// A pre-migration artifact file, renamed beside itself.
#[derive(Debug)]
struct StagedLegacyArtifact {
    live: PathBuf,
    staged: PathBuf,
}

/// An artifact's bytes, taken out of the live namespace but not yet destroyed.
///
/// Deleting the object first and the row second is not compensable: a database
/// failure after a successful unlink leaves a live row advertising a download
/// whose bytes are gone for good, and the `5xx` the caller sees says nothing
/// about which of the two halves already happened. The reversible order is the
/// one repository, release and OCI deletion already use — move the bytes to a
/// request-private name, delete the metadata, and only then destroy the
/// tombstone. Every stage is recoverable up to the commit, and after it the
/// remaining debt is physical cleanup, which is reported rather than assumed.
#[derive(Debug)]
struct ArtifactDeletionStaging {
    artifact_id: i64,
    blob: Option<StagedArtifactBlob>,
    legacy: Option<StagedLegacyArtifact>,
    /// The id this deletion's journal entry is filed under, once one has been
    /// opened. `None` is the staging that moved nothing and therefore declared
    /// nothing — a row whose bytes an operator already removed by hand.
    deletion_id: Option<String>,
}

impl ArtifactDeletionStaging {
    /// Move the artifact's bytes out of the live namespace.
    ///
    /// Bytes that are already gone are the end state this call is asked for, so
    /// they stage nothing and succeed — otherwise a row whose file an operator
    /// removed by hand could never be deleted at all. Anything else fails here,
    /// before the metadata is touched.
    async fn prepare(
        db: &rg_db::DatabaseConnection,
        storage: &dyn BlobStorage,
        repo_root: &Path,
        artifact_id: i64,
        storage_path: &str,
    ) -> anyhow::Result<Self> {
        let deletion_id = Uuid::new_v4().simple().to_string();
        let row = crate::deletion_recovery::DeletedRow::Artifact(artifact_id);
        let mut staging = Self {
            artifact_id,
            blob: None,
            legacy: None,
            deletion_id: None,
        };

        match crate::blob_storage::BlobKey::new(storage_path) {
            Ok(live) => {
                let staged = crate::blob_storage::BlobKey::from_segments([
                    "_deleted",
                    "artifact-deletions",
                    artifact_id.to_string().as_str(),
                    deletion_id.as_str(),
                ])?;
                // Declared before the move, so a stop between the two is a
                // recoverable state rather than a row pointing at a key nothing
                // holds. See `crate::deletion_recovery`.
                crate::deletion_recovery::open_row_deletion(
                    storage,
                    db,
                    &deletion_id,
                    "CI artifact",
                    None,
                    row,
                    vec![crate::deletion_recovery::StagedBytes::blob_prefix(
                        &live, &staged,
                    )],
                )
                .await?;
                staging.deletion_id = Some(deletion_id.clone());
                match storage.move_prefix(&live, &staged).await {
                    Ok(true) => staging.blob = Some(StagedArtifactBlob { live, staged }),
                    Ok(false) => {}
                    Err(error) => {
                        return Err(anyhow::Error::new(error).context(format!(
                            "failed to stage CI artifact blob {live} at {staged}"
                        )));
                    }
                }
            }
            Err(_) => {
                let live = PathBuf::from(storage_path);
                // An earlier deletion that could not put the file back is why it
                // may look gone.
                crate::deletion_recovery::settle_row_deletions(storage, db, &row).await?;
                if !is_path_under(&live, &repo_root.join("_artifacts")) {
                    // Nothing to unlink is a success, not a refusal — otherwise
                    // the row outlives its file and every retention sweep fails
                    // on it.
                    if legacy_artifact_is_gone(&live, &repo_root.join("_artifacts")) {
                        return Ok(staging);
                    }
                    anyhow::bail!(
                        "stored path {} is outside managed artifact storage",
                        live.display()
                    );
                }
                let staged = match live.file_name() {
                    Some(name) => live.with_file_name(format!(
                        "{}.deleted-{deletion_id}",
                        name.to_string_lossy()
                    )),
                    None => anyhow::bail!(
                        "stored path {} does not name a legacy artifact file",
                        live.display()
                    ),
                };
                crate::deletion_recovery::open_row_deletion(
                    storage,
                    db,
                    &deletion_id,
                    "legacy CI artifact",
                    None,
                    row,
                    vec![crate::deletion_recovery::StagedBytes::path(&live, &staged)?],
                )
                .await?;
                staging.deletion_id = Some(deletion_id.clone());
                match crate::operation_lock::rename(&live, &staged).await {
                    Ok(()) => staging.legacy = Some(StagedLegacyArtifact { live, staged }),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(anyhow::anyhow!(artifact_path_error(
                            "legacy CI artifact",
                            &live,
                            &error
                        ))
                        .context(format!(
                            "failed to stage legacy CI artifact at {}",
                            staged.display()
                        )));
                    }
                }
            }
        }

        Ok(staging)
    }

    /// Put the bytes back where the surviving row expects them.
    ///
    /// Compensation on an error path: the caller must still see the original
    /// failure, so a failed restore can only be reported. When it fails the row
    /// is live again while its bytes sit under a name only the journal records,
    /// so the entry stays, for recovery or the next deletion to settle.
    async fn restore(&self, storage: &dyn BlobStorage) {
        let mut complete = true;
        if let Some(legacy) = &self.legacy {
            if let Err(error) = crate::operation_lock::rename(&legacy.staged, &legacy.live).await {
                tracing::warn!(
                    artifact_id = self.artifact_id,
                    staged_at = %legacy.staged.display(),
                    belongs_at = %legacy.live.display(),
                    %error,
                    "failed to restore a legacy CI artifact after deletion aborted — the surviving row points at missing bytes until recovery puts the file back"
                );
                complete &= matches!(tokio::fs::try_exists(&legacy.staged).await, Ok(false));
            }
        }
        if let Some(blob) = &self.blob {
            match storage.move_prefix(&blob.staged, &blob.live).await {
                Ok(true) => {}
                Ok(false) => tracing::warn!(
                    artifact_id = self.artifact_id,
                    staged_key = %blob.staged,
                    live_key = %blob.live,
                    "failed to restore a CI artifact blob after deletion aborted — the staged object disappeared and the surviving row now points at missing bytes"
                ),
                Err(error) => {
                    tracing::warn!(
                        artifact_id = self.artifact_id,
                        staged_key = %blob.staged,
                        live_key = %blob.live,
                        %error,
                        "failed to restore a CI artifact blob after deletion aborted — the surviving row cannot reach it until recovery puts the object back"
                    );
                    complete = false;
                }
            }
        }
        if let Some(deletion_id) = self.deletion_id.as_ref().filter(|_| complete) {
            crate::deletion_recovery::close(storage, deletion_id).await;
        }
    }

    /// Destroy the tombstone, once the metadata row is gone.
    ///
    /// After the commit there is nothing left to roll back — the live name is
    /// already free — so a failure here is cleanup debt, not a lost deletion. It
    /// is still returned: answering `204` while bytes remain parked under a
    /// private key is the silent half of the same failure.
    async fn retire(self, storage: &dyn BlobStorage) -> anyhow::Result<()> {
        let mut cleanup_error = None;

        // Before the first unlink: this marker is the only thing that tells a
        // startup pass these bytes belong to a row that is already gone, rather
        // than to one still pointing at the live name. A failure to write it is
        // reported but does not hold up the retirement — see
        // `StagedPackageVersion::retire`.
        if let Some(deletion_id) = &self.deletion_id {
            if let Err(error) = crate::deletion_recovery::mark_committed(storage, deletion_id).await
            {
                tracing::warn!(
                    artifact_id = self.artifact_id,
                    error = %format!("{error:#}"),
                    "CI artifact metadata is deleted, but the deletion could not be marked committed"
                );
                cleanup_error = Some(error);
            }
        }

        if let Some(legacy) = self.legacy {
            match crate::operation_lock::remove_file(&legacy.staged).await {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    tracing::warn!(
                        artifact_id = self.artifact_id,
                        staged_at = %legacy.staged.display(),
                        %error,
                        "CI artifact metadata is deleted, but its staged legacy file remains until recovery removes it"
                    );
                    cleanup_error = Some(
                        anyhow::anyhow!(artifact_path_error(
                            "staged legacy CI artifact",
                            &legacy.staged,
                            &error
                        ))
                        .context("failed to retire a deleted legacy CI artifact"),
                    );
                }
            }
        }

        if let Some(blob) = self.blob {
            if let Err(error) = storage.delete_prefix(&blob.staged).await {
                tracing::warn!(
                    artifact_id = self.artifact_id,
                    staged_key = %blob.staged,
                    live_key = %blob.live,
                    %error,
                    "CI artifact metadata is deleted and its live key is free, but the staged object remains until recovery removes it"
                );
                if cleanup_error.is_none() {
                    cleanup_error = Some(anyhow::Error::new(error).context(format!(
                        "failed to retire a staged CI artifact blob at {}",
                        blob.staged
                    )));
                }
            }
        }

        // Closed only when nothing is left staged: with the marker already
        // down, an entry that outlives a failed unlink is what lets the next
        // startup pass finish the retirement instead of leaving it to an
        // operator. See `crate::deletion_recovery`.
        if cleanup_error.is_none() {
            if let Some(deletion_id) = &self.deletion_id {
                crate::deletion_recovery::close(storage, deletion_id).await;
            }
        }

        cleanup_error.map_or(Ok(()), Err)
    }
}
